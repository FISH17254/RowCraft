use crate::engine::smart_search::{escape_sql_str, quote_ident};
use crate::model::{BatchChangeSet, CellValue, ColumnInfo, CompiledBatchPlan, DbKind, RowUpdateEntry};
use anyhow::{bail, Result};
use std::collections::{BTreeSet, HashMap};

pub const DEFAULT_BATCH_CHUNK_SIZE: usize = 500;

/// Format a qualified table reference `"schema"."table"` or `"table"`.
pub fn format_table_ref(schema: &str, table: &str, kind: DbKind) -> String {
    let t = quote_ident(table, kind);
    if schema.trim().is_empty() || matches!(kind, DbKind::Sqlite) {
        t
    } else {
        format!("{}.{}", quote_ident(schema, kind), t)
    }
}

/// Format a SQL literal safely according to column type & dialect.
pub fn format_sql_literal(val: &CellValue, col: Option<&ColumnInfo>, kind: DbKind) -> String {
    match val {
        CellValue::Null => "NULL".to_string(),
        CellValue::Bytes(hex) => {
            let clean: String = hex.chars().filter(|c| c.is_ascii_hexdigit()).collect();
            match kind {
                DbKind::Postgres => format!("decode('{}', 'hex')", clean),
                DbKind::MySql | DbKind::Sqlite => format!("X'{}'", clean),
                DbKind::Redis => format!("'0x{}'", clean),
            }
        }
        CellValue::Text(s) => {
            if let Some(c) = col {
                if c.is_boolean_type() {
                    let lower = s.trim().to_lowercase();
                    if lower == "true" || lower == "1" || lower == "t" || lower == "yes" {
                        return match kind {
                            DbKind::Sqlite => "1".to_string(),
                            _ => "TRUE".to_string(),
                        };
                    }
                    if lower == "false" || lower == "0" || lower == "f" || lower == "no" {
                        return match kind {
                            DbKind::Sqlite => "0".to_string(),
                            _ => "FALSE".to_string(),
                        };
                    }
                }
                if c.is_numeric_type() {
                    let trimmed = s.trim();
                    if !trimmed.is_empty() && trimmed.parse::<f64>().map(|n| n.is_finite()).unwrap_or(false) {
                        return trimmed.to_string();
                    }
                }
            }
            format!("'{}'", escape_sql_str(s, kind))
        }
    }
}

fn pg_typed_literal(val: &CellValue, col: Option<&ColumnInfo>) -> String {
    let cast = col.map(|c| c.pg_cast_type()).unwrap_or_else(|| "text".to_string());
    match val {
        CellValue::Null => format!("NULL::{}", cast),
        CellValue::Bytes(_) => format_sql_literal(val, col, DbKind::Postgres),
        _ => {
            let lit = format_sql_literal(val, col, DbKind::Postgres);
            format!("({})::{}", lit, cast)
        }
    }
}

/// Compile a full `BatchChangeSet` into true bulk SQL statements (NO row-by-row UPDATE loop!).
///
/// Strategy:
/// - **PostgreSQL**:
///   - Updates -> Single `UPDATE tbl AS _t SET ... FROM (VALUES ...) AS _v(...) WHERE ...` per chunk!
///     If rows edit different subsets of columns, emits boolean presence masks inside `VALUES` so
///     even heterogeneous row edits merge into ONE single statement!
///   - Inserts -> Single multi-row `INSERT INTO tbl (...) VALUES (...), (...)` per chunk!
///   - Deletes -> Single `DELETE FROM tbl WHERE pk IN (...)` (or composite `(pk1, pk2) IN ((...), (...))`)!
/// - **MySQL / SQLite**:
///   - Updates -> Single `UPDATE tbl SET col = CASE WHEN pk = ... THEN ... ELSE col END WHERE pk IN (...)`!
///   - Inserts -> Single multi-row `INSERT INTO tbl (...) VALUES (...), (...)` per chunk!
///   - Deletes -> Single `DELETE FROM tbl WHERE pk IN (...)` (or composite OR predicate)!
pub fn compile_batch_plan(
    kind: DbKind,
    changes: &BatchChangeSet,
    chunk_size: usize,
) -> Result<CompiledBatchPlan> {
    if changes.is_empty() {
        return Ok(CompiledBatchPlan {
            statements: Vec::new(),
            update_rows: 0,
            insert_rows: 0,
            delete_rows: 0,
            naive_statement_count: 0,
            batch_statement_count: 0,
        });
    }

    let chunk = chunk_size.max(1);
    let col_map: HashMap<&str, &ColumnInfo> = changes
        .columns
        .iter()
        .map(|c| (c.name.as_str(), c))
        .collect();
    let table_ref = format_table_ref(&changes.schema, &changes.table, kind);
    let mut statements = Vec::new();

    // 1. Batch DELETE
    if !changes.deletes.is_empty() {
        for slice in changes.deletes.chunks(chunk) {
            statements.push(compile_batch_delete(kind, &table_ref, slice, &col_map)?);
        }
    }

    // 2. Batch UPDATE
    if !changes.updates.is_empty() {
        for slice in changes.updates.chunks(chunk) {
            match kind {
                DbKind::Postgres => {
                    statements.push(compile_pg_batch_update(&table_ref, slice, &col_map)?);
                }
                DbKind::MySql | DbKind::Sqlite => {
                    statements.push(compile_case_batch_update(kind, &table_ref, slice, &col_map)?);
                }
                DbKind::Redis => bail!("Redis uses pipeline batch operations, not SQL"),
            }
        }
    }

    // 3. Batch INSERT
    if !changes.inserts.is_empty() {
        for slice in changes.inserts.chunks(chunk) {
            statements.push(compile_batch_insert(kind, &table_ref, &changes.columns, slice)?);
        }
    }

    let naive_count = changes.total_row_ops();
    let batch_count = statements.len();
    Ok(CompiledBatchPlan {
        statements,
        update_rows: changes.updates.len(),
        insert_rows: changes.inserts.len(),
        delete_rows: changes.deletes.len(),
        naive_statement_count: naive_count,
        batch_statement_count: batch_count,
    })
}

fn compile_pg_batch_update(
    table_ref: &str,
    rows: &[RowUpdateEntry],
    col_map: &HashMap<&str, &ColumnInfo>,
) -> Result<String> {
    let first = rows.first().ok_or_else(|| anyhow::anyhow!("Empty update batch"))?;
    if first.pk_values.is_empty() {
        bail!("批量更新需要主键列来定位记录");
    }
    let pk_names: Vec<&str> = first.pk_values.iter().map(|(k, _)| k.as_str()).collect();

    // Collect union of all modified columns across rows
    let mut touched_cols_set = BTreeSet::new();
    for r in rows {
        for k in r.changes.keys() {
            touched_cols_set.insert(k.as_str());
        }
    }
    let touched_cols: Vec<&str> = touched_cols_set.into_iter().collect();
    if touched_cols.is_empty() {
        bail!("没有需要更新的列");
    }

    // Check if every row modifies the exact same column set (cleaner SQL without mask flags!)
    let uniform = rows
        .iter()
        .all(|r| touched_cols.iter().all(|c| r.changes.contains_key(*c)));

    // Build virtual alias column list
    let mut v_cols = Vec::new();
    for i in 0..pk_names.len() {
        v_cols.push(format!("\"__pk_{}\"", i));
    }
    for (ci, _) in touched_cols.iter().enumerate() {
        if !uniform {
            v_cols.push(format!("\"__m_{}\"", ci));
        }
        v_cols.push(format!("\"__c_{}\"", ci));
    }

    // Build VALUES rows
    let mut value_tuples = Vec::with_capacity(rows.len());
    for (ri, r) in rows.iter().enumerate() {
        let mut tuple_vals = Vec::new();
        for (pk_name, pk_val) in &r.pk_values {
            let cinfo = col_map.get(pk_name.as_str()).copied();
            if ri == 0 {
                tuple_vals.push(pg_typed_literal(pk_val, cinfo));
            } else {
                tuple_vals.push(format_sql_literal(pk_val, cinfo, DbKind::Postgres));
            }
        }
        for col_name in &touched_cols {
            let cinfo = col_map.get(*col_name).copied();
            if let Some(new_val) = r.changes.get(*col_name) {
                if !uniform {
                    tuple_vals.push("TRUE".to_string());
                }
                if ri == 0 {
                    tuple_vals.push(pg_typed_literal(new_val, cinfo));
                } else {
                    tuple_vals.push(format_sql_literal(new_val, cinfo, DbKind::Postgres));
                }
            } else {
                // Only happens when !uniform
                tuple_vals.push("FALSE".to_string());
                if ri == 0 {
                    tuple_vals.push(pg_typed_literal(&CellValue::Null, cinfo));
                } else {
                    tuple_vals.push("NULL".to_string());
                }
            }
        }
        value_tuples.push(format!("({})", tuple_vals.join(", ")));
    }

    // SET clauses
    let mut set_clauses = Vec::new();
    for (ci, col_name) in touched_cols.iter().enumerate() {
        let qcol = quote_ident(col_name, DbKind::Postgres);
        if uniform {
            set_clauses.push(format!("{} = _v.\"__c_{}\"", qcol, ci));
        } else {
            set_clauses.push(format!(
                "{} = CASE WHEN _v.\"__m_{}\" THEN _v.\"__c_{}\" ELSE _t.{} END",
                qcol, ci, ci, qcol
            ));
        }
    }

    // WHERE join clauses on PK (use IS NOT DISTINCT FROM if any row has NULL in that locator column)
    let where_clauses: Vec<String> = pk_names
        .iter()
        .enumerate()
        .map(|(i, pk)| {
            let has_null = rows.iter().any(|r| r.pk_values.get(i).is_some_and(|(_, v)| v.is_null()));
            let op = if has_null { "IS NOT DISTINCT FROM" } else { "=" };
            format!(
                "_t.{} {} _v.\"__pk_{}\"",
                quote_ident(pk, DbKind::Postgres),
                op,
                i
            )
        })
        .collect();

    Ok(format!(
        "UPDATE {} AS _t\nSET {}\nFROM (VALUES\n  {}\n) AS _v({})\nWHERE {};",
        table_ref,
        set_clauses.join(",\n    "),
        value_tuples.join(",\n  "),
        v_cols.join(", "),
        where_clauses.join(" AND ")
    ))
}

fn compile_case_batch_update(
    kind: DbKind,
    table_ref: &str,
    rows: &[RowUpdateEntry],
    col_map: &HashMap<&str, &ColumnInfo>,
) -> Result<String> {
    let first = rows.first().ok_or_else(|| anyhow::anyhow!("Empty update batch"))?;
    if first.pk_values.is_empty() {
        bail!("批量更新需要主键列来定位记录");
    }
    let pk_names: Vec<&str> = first.pk_values.iter().map(|(k, _)| k.as_str()).collect();
    let single_pk = pk_names.len() == 1;

    let mut touched_cols_set = BTreeSet::new();
    for r in rows {
        for k in r.changes.keys() {
            touched_cols_set.insert(k.as_str());
        }
    }
    let touched_cols: Vec<&str> = touched_cols_set.into_iter().collect();
    if touched_cols.is_empty() {
        bail!("没有需要更新的列");
    }

    let mut set_clauses = Vec::new();
    for col_name in &touched_cols {
        let qcol = quote_ident(col_name, kind);
        let cinfo = col_map.get(*col_name).copied();
        let mut branches = Vec::new();
        for r in rows {
            if let Some(new_val) = r.changes.get(*col_name) {
                let cond = pk_match_expr(&r.pk_values, col_map, kind);
                let val_sql = format_sql_literal(new_val, cinfo, kind);
                branches.push(format!("WHEN {} THEN {}", cond, val_sql));
            }
        }
        set_clauses.push(format!(
            "{} = CASE {} ELSE {} END",
            qcol,
            branches.join(" "),
            qcol
        ));
    }

    let any_pk_null = rows.iter().any(|r| r.pk_values.iter().any(|(_, v)| v.is_null()));
    let where_sql = if single_pk && !any_pk_null {
        let pk_col = pk_names[0];
        let pk_info = col_map.get(pk_col).copied();
        let pk_lits: Vec<String> = rows
            .iter()
            .map(|r| format_sql_literal(&r.pk_values[0].1, pk_info, kind))
            .collect();
        format!("{} IN ({})", quote_ident(pk_col, kind), pk_lits.join(", "))
    } else {
        rows.iter()
            .map(|r| format!("({})", pk_match_expr(&r.pk_values, col_map, kind)))
            .collect::<Vec<_>>()
            .join(" OR ")
    };

    Ok(format!(
        "UPDATE {}\nSET {}\nWHERE {};",
        table_ref,
        set_clauses.join(",\n    "),
        where_sql
    ))
}

fn compile_batch_insert(
    kind: DbKind,
    table_ref: &str,
    columns: &[ColumnInfo],
    rows: &[Vec<CellValue>],
) -> Result<String> {
    if columns.is_empty() {
        bail!("插入失败：未获取到表列信息");
    }
    // Skip auto-increment PK columns if ALL inserted rows leave them NULL/empty
    let included_indices: Vec<usize> = columns
        .iter()
        .enumerate()
        .filter(|(idx, col)| {
            if col.is_auto_increment {
                rows.iter().any(|r| {
                    r.get(*idx)
                        .map(|v| !v.is_null() && !v.as_display().trim().is_empty())
                        .unwrap_or(false)
                })
            } else {
                true
            }
        })
        .map(|(idx, _)| idx)
        .collect();

    if included_indices.is_empty() {
        bail!("插入行没有任何可写入的列");
    }

    let col_list: Vec<String> = included_indices
        .iter()
        .map(|&i| quote_ident(&columns[i].name, kind))
        .collect();

    let mut tuples = Vec::with_capacity(rows.len());
    for r in rows {
        let vals: Vec<String> = included_indices
            .iter()
            .map(|&i| {
                let v = r.get(i).unwrap_or(&CellValue::Null);
                format_sql_literal(v, Some(&columns[i]), kind)
            })
            .collect();
        tuples.push(format!("({})", vals.join(", ")));
    }

    Ok(format!(
        "INSERT INTO {} ({})\nVALUES\n  {};",
        table_ref,
        col_list.join(", "),
        tuples.join(",\n  ")
    ))
}

fn compile_batch_delete(
    kind: DbKind,
    table_ref: &str,
    pk_rows: &[Vec<(String, CellValue)>],
    col_map: &HashMap<&str, &ColumnInfo>,
) -> Result<String> {
    let first = pk_rows.first().ok_or_else(|| anyhow::anyhow!("Empty delete batch"))?;
    if first.is_empty() {
        bail!("批量删除需要主键列");
    }
    let any_null = pk_rows.iter().any(|r| r.iter().any(|(_, v)| v.is_null()));
    if first.len() == 1 && !any_null {
        let pk_name = &first[0].0;
        let pk_info = col_map.get(pk_name.as_str()).copied();
        let lits: Vec<String> = pk_rows
            .iter()
            .map(|r| format_sql_literal(&r[0].1, pk_info, kind))
            .collect();
        Ok(format!(
            "DELETE FROM {} WHERE {} IN ({});",
            table_ref,
            quote_ident(pk_name, kind),
            lits.join(", ")
        ))
    } else if !any_null && matches!(kind, DbKind::Postgres | DbKind::MySql) {
        let pk_cols: Vec<String> = first.iter().map(|(k, _)| quote_ident(k, kind)).collect();
        let tuples: Vec<String> = pk_rows
            .iter()
            .map(|r| {
                let vals: Vec<String> = r
                    .iter()
                    .map(|(k, v)| format_sql_literal(v, col_map.get(k.as_str()).copied(), kind))
                    .collect();
                format!("({})", vals.join(", "))
            })
            .collect();
        Ok(format!(
            "DELETE FROM {} WHERE ({}) IN ({});",
            table_ref,
            pk_cols.join(", "),
            tuples.join(", ")
        ))
    } else {
        let conds: Vec<String> = pk_rows
            .iter()
            .map(|r| format!("({})", pk_match_expr(r, col_map, kind)))
            .collect();
        Ok(format!(
            "DELETE FROM {} WHERE {};",
            table_ref,
            conds.join(" OR ")
        ))
    }
}

fn pk_match_expr(
    pk_values: &[(String, CellValue)],
    col_map: &HashMap<&str, &ColumnInfo>,
    kind: DbKind,
) -> String {
    pk_values
        .iter()
        .map(|(k, v)| {
            let qk = quote_ident(k, kind);
            if v.is_null() {
                format!("{} IS NULL", qk)
            } else {
                format!(
                    "{} = {}",
                    qk,
                    format_sql_literal(v, col_map.get(k.as_str()).copied(), kind)
                )
            }
        })
        .collect::<Vec<_>>()
        .join(" AND ")
}

/// Compile exact inverse rollback SQL statements for a committed batch changeset:
/// - Restores original cell values for every updated row (single bulk UPDATE!)
/// - Re-inserts full original rows for every deleted row (single multi-row INSERT!)
/// - Deletes newly inserted rows using PK (or all non-null columns when PK was auto-generated)
pub fn compile_rollback_sql(
    kind: DbKind,
    schema: &str,
    table: &str,
    columns: &[ColumnInfo],
    rollback_updates: &[RowUpdateEntry],
    deleted_full_rows: &[Vec<CellValue>],
    inserted_rows: &[Vec<CellValue>],
) -> Result<Vec<String>> {
    if kind == DbKind::Redis {
        return Ok(Vec::new());
    }
    let col_map: HashMap<&str, &ColumnInfo> = columns.iter().map(|c| (c.name.as_str(), c)).collect();
    let table_ref = format_table_ref(schema, table, kind);
    let mut stmts = Vec::new();

    // 1. Inverse of INSERT -> DELETE matching rows
    if !inserted_rows.is_empty() {
        let pk_indices: Vec<usize> = columns
            .iter()
            .enumerate()
            .filter(|(_, c)| c.is_primary_key)
            .map(|(i, _)| i)
            .collect();
        for row in inserted_rows {
            let mut conds = Vec::new();
            let use_pks = !pk_indices.is_empty()
                && pk_indices
                    .iter()
                    .all(|&i| row.get(i).map(|v| !v.is_null() && !v.as_display().trim().is_empty()).unwrap_or(false));
            if use_pks {
                for &i in &pk_indices {
                    let c = &columns[i];
                    let v = &row[i];
                    conds.push(format!(
                        "{} = {}",
                        quote_ident(&c.name, kind),
                        format_sql_literal(v, Some(c), kind)
                    ));
                }
            } else {
                for (i, c) in columns.iter().enumerate() {
                    if c.is_auto_increment {
                        continue;
                    }
                    if let Some(v) = row.get(i) {
                        if !v.is_null() {
                            conds.push(format!(
                                "{} = {}",
                                quote_ident(&c.name, kind),
                                format_sql_literal(v, Some(c), kind)
                            ));
                        }
                    }
                }
            }
            if !conds.is_empty() {
                stmts.push(format!("DELETE FROM {} WHERE {};", table_ref, conds.join(" AND ")));
            }
        }
    }

    // 2. Inverse of UPDATE -> restore original values via true bulk UPDATE
    if !rollback_updates.is_empty() {
        for slice in rollback_updates.chunks(DEFAULT_BATCH_CHUNK_SIZE) {
            match kind {
                DbKind::Postgres => stmts.push(compile_pg_batch_update(&table_ref, slice, &col_map)?),
                DbKind::MySql | DbKind::Sqlite => stmts.push(compile_case_batch_update(kind, &table_ref, slice, &col_map)?),
                DbKind::Redis => {}
            }
        }
    }

    // 3. Inverse of DELETE -> re-INSERT full original rows (including original PK!)
    if !deleted_full_rows.is_empty() {
        let col_names: Vec<String> = columns.iter().map(|c| quote_ident(&c.name, kind)).collect();
        for slice in deleted_full_rows.chunks(DEFAULT_BATCH_CHUNK_SIZE) {
            let mut tuples = Vec::with_capacity(slice.len());
            for row in slice {
                let vals: Vec<String> = columns
                    .iter()
                    .enumerate()
                    .map(|(i, c)| {
                        let v = row.get(i).unwrap_or(&CellValue::Null);
                        format_sql_literal(v, Some(c), kind)
                    })
                    .collect();
                tuples.push(format!("({})", vals.join(", ")));
            }
            stmts.push(format!(
                "INSERT INTO {} ({}) VALUES\n  {};",
                table_ref,
                col_names.join(", "),
                tuples.join(",\n  ")
            ));
        }
    }

    Ok(stmts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn test_columns() -> Vec<ColumnInfo> {
        vec![
            ColumnInfo {
                name: "id".into(),
                data_type: "integer".into(),
                nullable: false,
                default_value: None,
                is_primary_key: true,
                is_auto_increment: true,
                comment: String::new(),
            },
            ColumnInfo {
                name: "name".into(),
                data_type: "varchar(64)".into(),
                nullable: false,
                default_value: None,
                is_primary_key: false,
                is_auto_increment: false,
                comment: String::new(),
            },
            ColumnInfo {
                name: "status".into(),
                data_type: "varchar(32)".into(),
                nullable: true,
                default_value: None,
                is_primary_key: false,
                is_auto_increment: false,
                comment: String::new(),
            },
        ]
    }

    #[test]
    fn test_pg_uniform_batch_update_compiles_to_single_values_sql() {
        let mut updates = Vec::new();
        for i in 1..=50 {
            let mut ch = BTreeMap::new();
            ch.insert("status".into(), CellValue::Text("completed".into()));
            updates.push(RowUpdateEntry {
                pk_values: vec![("id".into(), CellValue::Text(i.to_string()))],
                changes: ch,
            });
        }
        let batch = BatchChangeSet {
            schema: "public".into(),
            table: "orders".into(),
            columns: test_columns(),
            updates,
            inserts: vec![],
            deletes: vec![],
        };
        let plan = compile_batch_plan(DbKind::Postgres, &batch, 500).unwrap();
        assert_eq!(plan.naive_statement_count, 50);
        assert_eq!(plan.batch_statement_count, 1);
        assert_eq!(plan.saved_roundtrips(), 49);
        assert!(plan.statements[0].contains("FROM (VALUES"));
        assert!(plan.statements[0].contains("::int4"));
        assert!(!plan.statements[0].contains("__m_0"));
    }

    #[test]
    fn test_pg_heterogeneous_batch_update_uses_mask_columns() {
        let mut ch1 = BTreeMap::new();
        ch1.insert("name".into(), CellValue::Text("Alice".into()));
        let mut ch2 = BTreeMap::new();
        ch2.insert("status".into(), CellValue::Null);

        let batch = BatchChangeSet {
            schema: "public".into(),
            table: "users".into(),
            columns: test_columns(),
            updates: vec![
                RowUpdateEntry {
                    pk_values: vec![("id".into(), CellValue::Text("1".into()))],
                    changes: ch1,
                },
                RowUpdateEntry {
                    pk_values: vec![("id".into(), CellValue::Text("2".into()))],
                    changes: ch2,
                },
            ],
            inserts: vec![],
            deletes: vec![],
        };
        let plan = compile_batch_plan(DbKind::Postgres, &batch, 500).unwrap();
        assert_eq!(plan.batch_statement_count, 1);
        assert!(plan.statements[0].contains("__m_0"));
        assert!(plan.statements[0].contains("CASE WHEN _v.\"__m_0\""));
    }

    #[test]
    fn test_sqlite_and_mysql_batch_update_insert_delete() {
        let mut ch1 = BTreeMap::new();
        ch1.insert("name".into(), CellValue::Text("O'Brien".into()));
        let mut ch2 = BTreeMap::new();
        ch2.insert("name".into(), CellValue::Text("Bob".into()));

        let batch = BatchChangeSet {
            schema: "".into(),
            table: "users".into(),
            columns: test_columns(),
            updates: vec![
                RowUpdateEntry {
                    pk_values: vec![("id".into(), CellValue::Text("10".into()))],
                    changes: ch1,
                },
                RowUpdateEntry {
                    pk_values: vec![("id".into(), CellValue::Text("20".into()))],
                    changes: ch2,
                },
            ],
            inserts: vec![
                vec![
                    CellValue::Null,
                    CellValue::Text("New1".into()),
                    CellValue::Text("active".into()),
                ],
                vec![
                    CellValue::Null,
                    CellValue::Text("New2".into()),
                    CellValue::Null,
                ],
            ],
            deletes: vec![
                vec![("id".into(), CellValue::Text("99".into()))],
                vec![("id".into(), CellValue::Text("100".into()))],
            ],
        };

        let sqlite_plan = compile_batch_plan(DbKind::Sqlite, &batch, 500).unwrap();
        assert_eq!(sqlite_plan.naive_statement_count, 6);
        assert_eq!(sqlite_plan.batch_statement_count, 3); // 1 DELETE + 1 UPDATE + 1 INSERT
        assert!(sqlite_plan.statements[0].contains("DELETE FROM \"users\" WHERE \"id\" IN (99, 100);"));
        assert!(sqlite_plan.statements[1].contains("CASE WHEN \"id\" = 10 THEN 'O''Brien'"));
        assert!(sqlite_plan.statements[2].contains("INSERT INTO \"users\" (\"name\", \"status\")"));

        let mysql_plan = compile_batch_plan(DbKind::MySql, &batch, 500).unwrap();
        assert_eq!(mysql_plan.batch_statement_count, 3);
        assert!(mysql_plan.statements[0].contains("DELETE FROM `users` WHERE `id` IN (99, 100);"));
        assert!(mysql_plan.statements[1].contains("UPDATE `users`"));
    }
}
