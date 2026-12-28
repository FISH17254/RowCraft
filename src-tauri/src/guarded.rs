use super::*;
use crate::engine::batch_writer::format_sql_literal;
use crate::model::ColumnInfo;
use anyhow::{bail, ensure, Result};
use std::collections::BTreeSet;
use std::time::Instant;

type Row = Vec<CellValue>;

struct ExpectedRow {
    locator_key: String,
    row_label: String,
    checked_cols: Vec<usize>,
    expected_values: Vec<CellValue>,
    is_delete: bool,
}

pub struct Check {
    sql: String,
    key_indices: Vec<usize>,
    col_names: Vec<String>,
    columns: Vec<ColumnInfo>,
    expected_rows: Vec<ExpectedRow>,
    readback: Option<String>,
}

/// Normalize driver-specific raw query outputs (e.g. PostgreSQL simple-query `bytea` `\x...` text)
/// so guarded `SELECT *` checks & readbacks match `fetch_table_page` cell representations 1:1.
pub(crate) fn normalize_driver_rows(kind: DbKind, columns: &[ColumnInfo], rows: &mut [Row]) {
    if !matches!(kind, DbKind::Postgres) {
        return;
    }
    for (ci, col) in columns.iter().enumerate() {
        if col.is_binary_type() {
            for row in rows.iter_mut() {
                if let Some(CellValue::Text(s)) = row.get(ci) {
                    if let Some(hex) = s.strip_prefix("\\x") {
                        row[ci] = CellValue::Bytes(hex.to_ascii_lowercase());
                    }
                }
            }
        }
    }
}

fn preview_cell(v: &CellValue) -> String {
    let raw = match v {
        CellValue::Null => return "NULL".to_string(),
        CellValue::Text(s) => s.as_str(),
        CellValue::Bytes(h) => return format!("0x{} ({} B)", &h[..h.len().min(16)], h.len() / 2),
    };
    let clean: String = raw
        .chars()
        .map(|ch| if ch == '\n' || ch == '\r' { ' ' } else { ch })
        .collect();
    if clean.chars().count() > 48 {
        let prefix: String = clean.chars().take(48).collect();
        format!("{prefix}…")
    } else {
        clean
    }
}

fn format_row_label(keys: &[(usize, &ColumnInfo)], row: &Row) -> String {
    if keys.is_empty() {
        return "记录".to_string();
    }
    let max_parts = if keys.len() > 3 { 3 } else { keys.len() };
    let mut parts: Vec<String> = keys
        .iter()
        .take(max_parts)
        .map(|(i, c)| format!("{}={}", c.name, preview_cell(&row[*i])))
        .collect();
    if keys.len() > max_parts {
        parts.push("…".to_string());
    }
    parts.join(", ")
}

fn locator_key_from_row(key_indices: &[usize], row: &Row) -> Result<String> {
    let vals: Vec<&CellValue> = key_indices
        .iter()
        .map(|&i| row.get(i).unwrap_or(&CellValue::Null))
        .collect();
    Ok(serde_json::to_string(&vals)?)
}

// A SELECT with multiple keys has no guaranteed order. Match the complete primary key,
// validate the entire patch, then publish it atomically under the tab cache lock.
pub fn patch_cache(
    cache: &mut CachedTabData,
    dirty: &[(usize, usize, CellValue)],
    rows: Vec<Row>,
) -> Option<Vec<(usize, Row)>> {
    let cols = &cache.detail.columns;
    let keys: Vec<_> = cols
        .iter()
        .enumerate()
        .filter(|(_, c)| c.is_primary_key)
        .map(|(i, _)| i)
        .collect();
    let identity = |row: &Row| -> Option<String> {
        if row.len() != cols.len() || keys.is_empty() {
            return None;
        }
        serde_json::to_string(&keys.iter().map(|&i| &row[i]).collect::<Vec<_>>()).ok()
    };
    let indices: BTreeSet<_> = dirty.iter().map(|d| d.0).collect();
    if rows.len() != indices.len() || rows.is_empty() {
        return None;
    }
    let mut locations = BTreeMap::new();
    for i in indices {
        let id = identity(cache.rows.get(i)?)?;
        if locations.insert(id, i).is_some() {
            return None;
        }
    }
    let mut patch = Vec::with_capacity(rows.len());
    for row in rows {
        let i = locations.remove(&identity(&row)?)?;
        // Also catches trigger-generated changes to the active sort key.
        if cache.rows[i].get(cache.sort_index)? != row.get(cache.sort_index)? {
            return None;
        }
        patch.push((i, row));
    }
    for (i, row) in &patch {
        cache.rows[*i].clone_from(row);
    }
    Some(patch)
}

// Only copy touched rows. Each locked read checks a bounded group, not one round trip per cell.
// For keyed-table UPDATEs, verify PK existence + modified columns ONLY so background updates to
// unrelated columns (e.g. `update_time`, `process`, `remark`) never block unrelated edits.
// DELETEs and keyless tables keep strict full-row verification.
pub fn checks(
    kind: DbKind,
    batch: &BatchChangeSet,
    cache: &CachedTabData,
    dirty: &[(usize, usize, CellValue)],
    deleted: &[usize],
) -> Result<Vec<Check>> {
    let cols = &cache.detail.columns;
    let pk_keys: Vec<_> = cols
        .iter()
        .enumerate()
        .filter(|(_, c)| c.is_primary_key)
        .collect();
    let has_pk = !pk_keys.is_empty();
    // Fall back cleanly to all columns when a table has no primary key (never emit `WHERE (())`!)
    let keys: Vec<_> = if has_pk {
        pk_keys.clone()
    } else {
        cols.iter().enumerate().collect()
    };
    ensure!(!keys.is_empty(), "表缺少列定义，无法校验并发快照");
    let key_indices: Vec<usize> = keys.iter().map(|(i, _)| *i).collect();
    let col_names: Vec<String> = cols.iter().map(|c| c.name.clone()).collect();
    let col_index_by_name: BTreeMap<&str, usize> = cols
        .iter()
        .enumerate()
        .map(|(i, c)| (c.name.as_str(), i))
        .collect();

    let mut indices: BTreeSet<_> = dirty.iter().map(|v| v.0).collect();
    indices.extend(deleted.iter().copied());
    let mut original = BTreeMap::new();
    for i in indices {
        let row = cache
            .rows
            .get(i)
            .ok_or_else(|| anyhow::anyhow!("原始行缓存缺失，请刷新"))?;
        ensure!(row.len() == cols.len(), "原始记录不完整");
        let id: Vec<_> = keys
            .iter()
            .map(|(idx, c)| (c.name.clone(), row[*idx].clone()))
            .collect();
        original.insert(serde_json::to_string(&id)?, row);
    }
    let can_patch = has_pk
        && !cache.custom_filter
        && batch.inserts.is_empty()
        && batch.deletes.is_empty()
        && !batch.updates.is_empty()
        && batch.updates.iter().all(|u| {
            pk_keys.iter().all(|(_, c)| !u.changes.contains_key(&c.name))
                && cols
                    .get(cache.sort_index)
                    .is_some_and(|c| !u.changes.contains_key(&c.name))
        });

    let mut predicates = Vec::new();
    let mut expected_rows = Vec::new();
    let mut groups = Vec::new();
    let table = format_table_ref(&batch.schema, &batch.table, kind);
    let lock = if matches!(kind, DbKind::Sqlite) {
        ""
    } else {
        " FOR UPDATE"
    };

    enum OpRef<'a> {
        Update(&'a RowUpdateEntry),
        Delete(&'a Vec<(String, CellValue)>),
    }
    let ops = batch
        .updates
        .iter()
        .map(OpRef::Update)
        .chain(batch.deletes.iter().map(OpRef::Delete));

    for op in ops {
        let (pk, checked_cols, is_delete) = match op {
            OpRef::Update(u) => {
                let checked: Vec<usize> = if has_pk {
                    let mut set: BTreeSet<usize> = key_indices.iter().copied().collect();
                    for col_name in u.changes.keys() {
                        if let Some(&ci) = col_index_by_name.get(col_name.as_str()) {
                            set.insert(ci);
                        }
                    }
                    set.into_iter().collect()
                } else {
                    (0..cols.len()).collect()
                };
                (&u.pk_values, checked, false)
            }
            OpRef::Delete(pk) => (pk, (0..cols.len()).collect(), true),
        };

        let row = original
            .remove(&serde_json::to_string(pk)?)
            .ok_or_else(|| anyhow::anyhow!("原记录标识不匹配或重复，请刷新"))?;

        let expected_values: Vec<CellValue> =
            checked_cols.iter().map(|&ci| row[ci].clone()).collect();
        expected_rows.push(ExpectedRow {
            locator_key: locator_key_from_row(&key_indices, row)?,
            row_label: format_row_label(&keys, row),
            checked_cols,
            expected_values,
            is_delete,
        });

        let parts: Vec<_> = keys
            .iter()
            .map(|(i, c)| {
                let qcol = quote_ident(&c.name, kind);
                if row[*i].is_null() {
                    format!("{qcol} IS NULL")
                } else {
                    format!("{qcol} = {}", format_sql_literal(&row[*i], Some(c), kind))
                }
            })
            .collect();
        predicates.push(format!("({})", parts.join(" AND ")));

        if predicates.len() == 128 || original.is_empty() {
            let select = format!(
                "SELECT * FROM {} WHERE ({})",
                table,
                predicates.join(" OR ")
            );
            let sql = format!("{select}{lock}");
            let readback = can_patch.then(|| match &cache.filter_sql {
                Some(filter) => format!("{select} AND ({filter})"),
                None => select,
            });
            groups.push(Check {
                sql,
                key_indices: key_indices.clone(),
                col_names: col_names.clone(),
                columns: cols.clone(),
                expected_rows: std::mem::take(&mut expected_rows),
                readback,
            });
            predicates.clear();
        }
    }
    ensure!(original.is_empty(), "变更与行快照不一致");
    Ok(groups)
}

fn compare(check: &Check, rows: &[Row]) -> Result<()> {
    let mut actual_buckets: BTreeMap<String, Vec<&Row>> = BTreeMap::new();
    for row in rows {
        let key = locator_key_from_row(&check.key_indices, row)?;
        actual_buckets.entry(key).or_default().push(row);
    }

    let mut conflicts: Vec<String> = Vec::new();
    for exp in &check.expected_rows {
        let actual_opt = actual_buckets
            .get_mut(&exp.locator_key)
            .and_then(|bucket| bucket.pop());
        let Some(actual_row) = actual_opt else {
            let reason = if exp.is_delete {
                "记录已被其他会话修改或删除"
            } else {
                "记录已被其他会话删除（或主键已变化）"
            };
            conflicts.push(format!("• {}：{}", exp.row_label, reason));
            continue;
        };
        for (&ci, exp_val) in exp.checked_cols.iter().zip(exp.expected_values.iter()) {
            let actual_val = actual_row.get(ci).unwrap_or(&CellValue::Null);
            if actual_val != exp_val {
                let col_name = check
                    .col_names
                    .get(ci)
                    .map(|s| s.as_str())
                    .unwrap_or("未知字段");
                conflicts.push(format!(
                    "• {}：字段 {} 已由「{}」变为「{}」",
                    exp.row_label,
                    col_name,
                    preview_cell(exp_val),
                    preview_cell(actual_val)
                ));
            }
        }
    }

    if !conflicts.is_empty() {
        const MAX_ITEMS: usize = 12;
        let total = conflicts.len();
        let mut lines = Vec::with_capacity(MAX_ITEMS + 2);
        lines.push(format!(
            "并发冲突：检测到 {} 处变更，未提交本批次。",
            total
        ));
        for item in conflicts.iter().take(MAX_ITEMS) {
            lines.push(item.clone());
        }
        if total > MAX_ITEMS {
            lines.push(format!("… 其余 {} 处冲突已省略", total - MAX_ITEMS));
        }
        bail!("{}", lines.join("\n"));
    }
    Ok(())
}

enum Session {
    Local(SqliteConn),
    Pg(PgSession),
    My(MySqlSession),
}
impl Session {
    async fn run(&mut self, sql: &str) -> Result<QueryResultSet> {
        match self {
            Self::Local(c) => c.execute_single(sql),
            Self::Pg(c) => c.execute_single(sql).await,
            Self::My(c) => c.execute_single(sql).await,
        }
    }
}

pub async fn apply(
    cfg: &ConnectionConfig,
    db: &str,
    batch: &BatchChangeSet,
    checks: Vec<Check>,
) -> Result<(CompiledBatchPlan, u128, Option<Vec<Row>>)> {
    apply_with_options(cfg, db, batch, checks, false).await
}

// A dedicated connection prevents pooled editor commands from entering our transaction.
pub async fn apply_with_options(
    cfg: &ConnectionConfig,
    db: &str,
    batch: &BatchChangeSet,
    checks: Vec<Check>,
    force_overwrite: bool,
) -> Result<(CompiledBatchPlan, u128, Option<Vec<Row>>)> {
    let plan = compile_batch_plan(cfg.kind, batch, DEFAULT_BATCH_CHUNK_SIZE)?;
    let start = Instant::now();
    let (mut session, begin) = match cfg.kind {
        DbKind::Sqlite => (
            Session::Local(SqliteConn::open(&cfg.file_path)?),
            "BEGIN IMMEDIATE",
        ),
        DbKind::Postgres => (
            Session::Pg(PgSession::connect(cfg, Some(db)).await?),
            "BEGIN",
        ),
        DbKind::MySql => (
            Session::My(MySqlSession::connect(cfg, Some(db)).await?),
            "START TRANSACTION",
        ),
        _ => bail!("不支持此驱动"),
    };
    if matches!(cfg.kind, DbKind::MySql) {
        let sql = format!(
            "SELECT ENGINE FROM information_schema.TABLES WHERE TABLE_SCHEMA=DATABASE() AND TABLE_NAME={}",
            format_sql_literal(&CellValue::Text(batch.table.clone()), None, cfg.kind)
        );
        let meta = session.run(&sql).await?;
        ensure!(
            meta.rows
                .first()
                .and_then(|r| r.first())
                .is_some_and(|v| v.as_display().eq_ignore_ascii_case("InnoDB")),
            "批量保存需要 InnoDB 事务表"
        );
    }
    session.run(begin).await?;
    let mut readback = None;
    let result: Result<()> = async {
        if !force_overwrite {
            for check in &checks {
                let mut current = session.run(&check.sql).await?;
                normalize_driver_rows(cfg.kind, &check.columns, &mut current.rows);
                compare(check, &current.rows)?;
            }
        }
        for sql in &plan.statements {
            session.run(sql).await?;
        }
        // Read server-normalized values and trigger results inside the same transaction.
        // Never expose these rows until COMMIT succeeds.
        if !checks.is_empty() && checks.iter().all(|c| c.readback.is_some()) {
            let mut rows = Vec::with_capacity(batch.updates.len());
            for check in &checks {
                if let Some(query) = check.readback.as_deref() {
                    let mut fetched = session.run(query).await?;
                    normalize_driver_rows(cfg.kind, &check.columns, &mut fetched.rows);
                    rows.extend(fetched.rows);
                }
            }
            readback = Some(rows);
        }
        Ok(())
    }
    .await;
    if let Err(err) = result {
        session
            .run("ROLLBACK")
            .await
            .map_err(|e| anyhow::anyhow!("{}；回滚未确认：{}", err, e))?;
        return Err(err);
    }
    session
        .run("COMMIT")
        .await
        .map_err(|e| anyhow::anyhow!("提交结果未确认，请核对数据库后再操作：{}", e))?;
    Ok((plan, start.elapsed().as_millis(), readback))
}

#[cfg(test)]
#[path = "guarded_tests.rs"]
mod tests;
