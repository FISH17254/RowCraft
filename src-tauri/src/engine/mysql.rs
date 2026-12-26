use crate::engine::batch_writer::{compile_batch_plan, format_table_ref, DEFAULT_BATCH_CHUNK_SIZE};
use crate::engine::smart_search::{build_smart_where, escape_sql_str};
use crate::engine::sql_tools::split_sql_statements;
use crate::model::{
    BatchChangeSet, CellValue, ColumnInfo, CompiledBatchPlan, ConnectionConfig, DbKind,
    ForeignKeyInfo, IndexInfo, QueryResultSet, SearchChip, SearchMode, TableMeta,
    TableSchemaDetail, TlsMode,
};
use anyhow::{anyhow, bail, Result};
use futures_util::{pin_mut, StreamExt};
use sqlx::mysql::{MySqlConnectOptions, MySqlConnection, MySqlRow, MySqlSslMode};
use sqlx::{Column, Connection, Executor, Row, TypeInfo, ValueRef};
use std::time::{Duration, Instant};

pub struct MySqlSession {
    pub conn: MySqlConnection,
    pub database: String,
}

impl MySqlSession {
    pub async fn connect(cfg: &ConnectionConfig, db_override: Option<&str>) -> Result<Self> {
        let db = db_override
            .filter(|s| !s.is_empty())
            .unwrap_or(cfg.database.as_str());

        let ssl_mode = match cfg.tls_mode {
            TlsMode::Disable => MySqlSslMode::Disabled,
            TlsMode::Prefer => MySqlSslMode::Preferred,
            TlsMode::Require => MySqlSslMode::Required,
            TlsMode::VerifyCa => MySqlSslMode::VerifyCa,
            TlsMode::VerifyFull => MySqlSslMode::VerifyIdentity,
        };

        let mut opts = MySqlConnectOptions::new()
            .host(&cfg.host)
            .port(cfg.port)
            .ssl_mode(ssl_mode);
        let ca_path = cfg.tls_ca_cert.trim();
        if !ca_path.is_empty() {
            opts = opts.ssl_ca(ca_path);
        }
        if !cfg.username.is_empty() {
            opts = opts.username(&cfg.username);
        }
        if !cfg.password.is_empty() {
            opts = opts.password(&cfg.password);
        }
        if !db.is_empty() {
            opts = opts.database(db);
        }

        let conn = MySqlConnection::connect_with(&opts)
            .await
            .map_err(|e| anyhow!("MySQL 连接失败 ({}:{}): {}", cfg.host, cfg.port, e))?;

        Ok(Self {
            conn,
            database: db.to_string(),
        })
    }

    pub async fn test_connection(cfg: &ConnectionConfig) -> Result<String> {
        let mut sess = Self::connect(cfg, None).await?;
        let rs = sess.execute_single("SELECT VERSION();").await?;
        let ver = rs
            .rows
            .first()
            .and_then(|r| r.first())
            .map(|c| c.as_display().to_string())
            .unwrap_or_else(|| "MySQL connected".into());
        Ok(ver)
    }

    pub async fn execute_single(&mut self, sql: &str) -> Result<QueryResultSet> {
        self.execute_single_streaming(sql, 0, |_, _| {}).await
    }

    pub async fn execute_single_streaming<F>(
        &mut self,
        sql: &str,
        target_rows: usize,
        on_progress: F,
    ) -> Result<QueryResultSet>
    where
        F: Fn(usize, usize),
    {
        let start = Instant::now();
        let trimmed = sql.trim();
        let returns_rows = super::sql_tools::statement_returns_rows(trimmed);

        if returns_rows {
            let mut columns = Vec::new();
            let mut rows = Vec::with_capacity(target_rows.min(100_000));
            let mut last_emit = Instant::now();

            {
                // Use unprepared text protocol (`COM_QUERY`) via Executor::fetch(&str) so SHOW /
                // DESCRIBE / EXPLAIN / middleware proxies NEVER hit MySQL Error 1295!
                let stream = self.conn.fetch(trimmed);
                pin_mut!(stream);
                while let Some(item) = stream.next().await {
                    let r: MySqlRow = item.map_err(|e| anyhow!("MySQL 查询错误: {}", e))?;
                    if columns.is_empty() {
                        columns = r
                            .columns()
                            .iter()
                            .map(|c| ColumnInfo {
                                name: c.name().to_string(),
                                data_type: c.type_info().name().to_string(),
                                nullable: true,
                                default_value: None,
                                is_primary_key: false,
                                is_auto_increment: false,
                                comment: String::new(),
                            })
                            .collect();
                    }
                    let mut vals = Vec::with_capacity(r.len());
                    for i in 0..r.len() {
                        vals.push(decode_mysql_cell(&r, i));
                    }
                    rows.push(vals);
                    if target_rows > 0
                        && (rows.len() % 1_000 == 0
                            || last_emit.elapsed() >= Duration::from_millis(80))
                    {
                        on_progress(rows.len(), target_rows);
                        last_emit = Instant::now();
                    }
                }
            }
            if target_rows > 0 && !rows.is_empty() {
                on_progress(rows.len(), target_rows.max(rows.len()));
            }

            let elapsed = start.elapsed().as_millis();
            let row_cnt = rows.len();
            let msg = format!("返回 {} 行，耗时 {} ms", row_cnt, elapsed);
            Ok(QueryResultSet {
                columns,
                rows,
                affected_rows: row_cnt as u64,
                elapsed_ms: elapsed,
                sql: sql.to_string(),
                message: msg,
                total_count: None,
            })
        } else {
            let done = self
                .conn
                .execute(trimmed)
                .await
                .map_err(|e| anyhow!("MySQL 执行错误: {}", e))?;
            let affected = done.rows_affected();
            let elapsed = start.elapsed().as_millis();
            Ok(QueryResultSet::empty_msg(
                sql.to_string(),
                format!("执行成功，影响 {} 行，耗时 {} ms", affected, elapsed),
                elapsed,
                affected,
            ))
        }
    }

    pub async fn execute_script(&mut self, script: &str) -> Result<Vec<QueryResultSet>> {
        let stmts = split_sql_statements(script);
        let mut results = Vec::new();
        for s in stmts {
            results.push(self.execute_single(&s).await?);
        }
        Ok(results)
    }

    pub async fn list_databases(&mut self) -> Result<Vec<String>> {
        let rs = self.execute_single("SHOW DATABASES;").await?;
        Ok(rs
            .rows
            .into_iter()
            .filter_map(|r| r.into_iter().next().map(|c| c.as_display().to_string()))
            .filter(|d| !matches!(d.as_str(), "information_schema" | "performance_schema" | "sys"))
            .collect())
    }

    pub async fn list_tables(&mut self, database: &str) -> Result<Vec<TableMeta>> {
        let db = if database.is_empty() {
            self.database.clone()
        } else {
            database.to_string()
        };
        if db.is_empty() {
            return Ok(Vec::new());
        }
        let esc_db = escape_sql_str(&db, DbKind::MySql);
        let sql = format!(
            "SELECT TABLE_SCHEMA, TABLE_NAME, TABLE_TYPE, COALESCE(TABLE_ROWS, 0), \
             COALESCE(ENGINE, ''), COALESCE(TABLE_COMMENT, '') \
             FROM information_schema.TABLES WHERE TABLE_SCHEMA = '{}' \
             ORDER BY TABLE_TYPE, TABLE_NAME;",
            esc_db
        );
        let rs = self.execute_single(&sql).await?;
        let mut out = Vec::with_capacity(rs.rows.len());
        for r in rs.rows {
            let ttype = r.get(2).map(|c| c.as_display().to_string()).unwrap_or_default();
            out.push(TableMeta {
                schema: r.first().map(|c| c.as_display().to_string()).unwrap_or_else(|| db.to_string()),
                name: r.get(1).map(|c| c.as_display().to_string()).unwrap_or_default(),
                kind: if ttype.contains("VIEW") { "VIEW".into() } else { "TABLE".into() },
                row_estimate: r.get(3).and_then(|c| c.as_display().parse::<i64>().ok()),
                engine: r.get(4).map(|c| c.as_display().to_string()).unwrap_or_else(|| "InnoDB".into()),
                comment: r.get(5).map(|c| c.as_display().to_string()).unwrap_or_default(),
            });
        }
        Ok(out)
    }

    pub async fn table_schema(&mut self, database: &str, table: &str) -> Result<TableSchemaDetail> {
        let db = if database.is_empty() {
            self.database.clone()
        } else {
            database.to_string()
        };
        let esc_db = escape_sql_str(&db, DbKind::MySql);
        let esc_tbl = escape_sql_str(table, DbKind::MySql);

        let col_sql = format!(
            "SELECT COLUMN_NAME, COLUMN_TYPE, IS_NULLABLE, COLUMN_DEFAULT, COLUMN_KEY, EXTRA, COALESCE(COLUMN_COMMENT, '') \
             FROM information_schema.COLUMNS \
             WHERE TABLE_SCHEMA = '{}' AND TABLE_NAME = '{}' \
             ORDER BY ORDINAL_POSITION;",
            esc_db, esc_tbl
        );
        let col_rs = self.execute_single(&col_sql).await?;
        let mut columns = Vec::new();
        for r in col_rs.rows {
            let name = r.first().map(|c| c.as_display().to_string()).unwrap_or_default();
            let data_type = r.get(1).map(|c| c.as_display().to_string()).unwrap_or_default();
            let nullable = r.get(2).map(|c| c.as_display().eq_ignore_ascii_case("YES")).unwrap_or(true);
            let default_value = r.get(3).and_then(|c| match c {
                CellValue::Null => None,
                CellValue::Text(s) => Some(s.clone()),
                CellValue::Bytes(h) => Some(format!("X'{}'", h)),
            });
            let col_key = r.get(4).map(|c| c.as_display().to_string()).unwrap_or_default();
            let extra = r.get(5).map(|c| c.as_display().to_string()).unwrap_or_default();
            let comment = r.get(6).map(|c| c.as_display().to_string()).unwrap_or_default();
            columns.push(ColumnInfo {
                name,
                data_type,
                nullable,
                default_value,
                is_primary_key: col_key == "PRI",
                is_auto_increment: extra.to_ascii_lowercase().contains("auto_increment"),
                comment,
            });
        }

        // Indexes
        let idx_sql = format!(
            "SELECT INDEX_NAME, NON_UNIQUE, COLUMN_NAME, INDEX_TYPE \
             FROM information_schema.STATISTICS \
             WHERE TABLE_SCHEMA = '{}' AND TABLE_NAME = '{}' \
             ORDER BY INDEX_NAME, SEQ_IN_INDEX;",
            esc_db, esc_tbl
        );
        let idx_rs = self.execute_single(&idx_sql).await.ok();
        let mut indexes: Vec<IndexInfo> = Vec::new();
        if let Some(irs) = idx_rs {
            for r in irs.rows {
                let iname = r.first().map(|c| c.as_display().to_string()).unwrap_or_default();
                let non_uniq = r.get(1).map(|c| c.as_display() == "1").unwrap_or(true);
                let cname = r.get(2).map(|c| c.as_display().to_string()).unwrap_or_default();
                let itype = r.get(3).map(|c| c.as_display().to_string()).unwrap_or_else(|| "BTREE".into());
                if let Some(existing) = indexes.iter_mut().find(|x| x.name == iname) {
                    existing.columns.push(cname);
                } else {
                    indexes.push(IndexInfo {
                        is_primary: iname == "PRIMARY",
                        is_unique: !non_uniq,
                        name: iname,
                        columns: vec![cname],
                        index_type: itype,
                    });
                }
            }
        }

        // Foreign keys
        let fk_sql = format!(
            "SELECT CONSTRAINT_NAME, COLUMN_NAME, REFERENCED_TABLE_NAME, REFERENCED_COLUMN_NAME \
             FROM information_schema.KEY_COLUMN_USAGE \
             WHERE TABLE_SCHEMA = '{}' AND TABLE_NAME = '{}' AND REFERENCED_TABLE_NAME IS NOT NULL;",
            esc_db, esc_tbl
        );
        let fk_rs = self.execute_single(&fk_sql).await.ok();
        let mut foreign_keys = Vec::new();
        if let Some(frs) = fk_rs {
            for r in frs.rows {
                foreign_keys.push(ForeignKeyInfo {
                    name: r.first().map(|c| c.as_display().to_string()).unwrap_or_default(),
                    from_table: table.to_string(),
                    from_column: r.get(1).map(|c| c.as_display().to_string()).unwrap_or_default(),
                    to_table: r.get(2).map(|c| c.as_display().to_string()).unwrap_or_default(),
                    to_column: r.get(3).map(|c| c.as_display().to_string()).unwrap_or_default(),
                    on_delete: "RESTRICT".into(),
                    on_update: "RESTRICT".into(),
                });
            }
        }

        let ddl_sql = format!("SHOW CREATE TABLE {};", format_table_ref(&db, table, DbKind::MySql));
        let ddl = self
            .execute_single(&ddl_sql)
            .await
            .ok()
            .and_then(|r| r.rows.first().and_then(|x| x.get(1)).map(|c| c.as_display().to_string()))
            .unwrap_or_default();

        // Read real MySQL AUTO_INCREMENT next value, step, and table comment
        let mut table_comment = String::new();
        let mut auto_inc_next: Option<i64> = None;
        let mut auto_inc_step: Option<i64> = None;
        let meta_sql = format!(
            "SELECT AUTO_INCREMENT, COALESCE(TABLE_COMMENT, ''), @@auto_increment_increment \
             FROM information_schema.TABLES WHERE TABLE_SCHEMA = '{}' AND TABLE_NAME = '{}' LIMIT 1;",
            esc_db, esc_tbl
        );
        if let Ok(mrs) = self.execute_single(&meta_sql).await {
            if let Some(mr) = mrs.rows.first() {
                auto_inc_next = mr.first().and_then(|c| c.as_display().parse::<i64>().ok());
                table_comment = mr.get(1).map(|c| c.as_display().to_string()).unwrap_or_default();
                auto_inc_step = mr.get(2).and_then(|c| c.as_display().parse::<i64>().ok());
            }
        }

        Ok(TableSchemaDetail {
            schema: db,
            table_name: table.to_string(),
            columns,
            indexes,
            foreign_keys,
            ddl,
            table_comment,
            auto_inc_sequence: None,
            auto_inc_next,
            auto_inc_step,
        })
    }

    pub async fn fetch_table_page(
        &mut self,
        database: &str,
        table: &str,
        chips: &[SearchChip],
        live_field: &str,
        live_keyword: &str,
        mode: SearchMode,
        sort_col: Option<&str>,
        sort_desc: bool,
        page: usize,
        page_size: usize,
    ) -> Result<(TableSchemaDetail, QueryResultSet, Option<String>)> {
        self.fetch_table_page_with_progress(
            database,
            table,
            chips,
            live_field,
            live_keyword,
            mode,
            sort_col,
            sort_desc,
            page,
            page_size,
            None,
            |_, _, _| {},
        )
        .await
    }

    pub async fn fetch_table_page_with_progress<F>(
        &mut self,
        database: &str,
        table: &str,
        chips: &[SearchChip],
        live_field: &str,
        live_keyword: &str,
        mode: SearchMode,
        sort_col: Option<&str>,
        sort_desc: bool,
        page: usize,
        page_size: usize,
        cached_schema: Option<TableSchemaDetail>,
        on_progress: F,
    ) -> Result<(TableSchemaDetail, QueryResultSet, Option<String>)>
    where
        F: Fn(usize, usize, &str),
    {
        let detail = if let Some(cached) = cached_schema {
            cached
        } else {
            on_progress(0, page_size, "正在读取表结构...");
            self.table_schema(database, table).await?
        };
        let where_clause = build_smart_where(
            DbKind::MySql,
            &detail.columns,
            chips,
            live_field,
            live_keyword,
            mode,
        );
        let tbl_ref = format_table_ref(&detail.schema, table, DbKind::MySql);
        let where_sql = where_clause
            .as_ref()
            .map(|w| format!(" WHERE {}", w))
            .unwrap_or_default();

        // Fast large-table row count via information_schema.TABLES.TABLE_ROWS (>50k skips full COUNT(*))
        let mut total = if where_clause.is_none() {
            on_progress(0, page_size, "正在获取总行数...");
            let est_sql = format!(
                "SELECT COALESCE(TABLE_ROWS, 0) FROM information_schema.TABLES \
                 WHERE TABLE_SCHEMA = '{}' AND TABLE_NAME = '{}' LIMIT 1;",
                escape_sql_str(&detail.schema, DbKind::MySql),
                escape_sql_str(table, DbKind::MySql),
            );
            let est = self
                .execute_single(&est_sql)
                .await
                .ok()
                .and_then(|r| {
                    r.rows
                        .first()
                        .and_then(|row| row.first())
                        .and_then(|c| c.as_display().parse::<i64>().ok())
                })
                .unwrap_or(0);
            if est > 50_000 {
                est
            } else {
                let count_sql = format!("SELECT COUNT(*) FROM {};", tbl_ref);
                self.execute_single(&count_sql)
                    .await?
                    .rows
                    .first()
                    .and_then(|r| r.first())
                    .and_then(|c| c.as_display().parse::<i64>().ok())
                    .unwrap_or(est)
            }
        } else {
            on_progress(0, page_size, "正在统计筛选结果行数...");
            let count_sql = format!("SELECT COUNT(*) FROM {}{};", tbl_ref, where_sql);
            self.execute_single(&count_sql)
                .await?
                .rows
                .first()
                .and_then(|r| r.first())
                .and_then(|c| c.as_display().parse::<i64>().ok())
                .unwrap_or(0)
        };

        // Default to primary key (or Column 1) ASC when no explicit sort column is specified!
        let effective_sort = sort_col
            .or_else(|| detail.columns.iter().find(|c| c.is_primary_key).map(|c| c.name.as_str()))
            .or_else(|| detail.columns.first().map(|c| c.name.as_str()));
        let order_sql = super::sql_tools::stable_order(&detail.columns, effective_sort, sort_desc, DbKind::MySql);
        let offset = page.saturating_sub(1).saturating_mul(page_size);
        let target_rows = ((total.max(0) as usize).saturating_sub(offset)).min(page_size);
        let data_sql = format!(
            "SELECT * FROM {}{}{} LIMIT {} OFFSET {};",
            tbl_ref, where_sql, order_sql, page_size.saturating_add(1), offset
        );
        on_progress(0, target_rows, "正在流式拉取数据...");
        let mut rs = self
            .execute_single_streaming(&data_sql, target_rows, |loaded, target| {
                on_progress(loaded, target, "正在流式拉取数据...");
            })
            .await?;
        // Statistics can underestimate large tables. Probe one extra row to keep Next usable.
        if rs.rows.len() > page_size {
            rs.rows.truncate(page_size);
            total = total.max(offset.saturating_add(page_size).saturating_add(1) as i64);
        } else if !rs.rows.is_empty() || page == 1 {
            total = offset.saturating_add(rs.rows.len()) as i64;
        }
        if rs.columns.len() == detail.columns.len() {
            rs.columns = detail.columns.clone();
        }
        rs.total_count = Some(total);
        Ok((detail, rs, where_clause))
    }

    pub async fn apply_batch(&mut self, changes: &BatchChangeSet) -> Result<(CompiledBatchPlan, u128)> {
        let plan = compile_batch_plan(DbKind::MySql, changes, DEFAULT_BATCH_CHUNK_SIZE)?;
        let start = Instant::now();
        if plan.statements.is_empty() {
            return Ok((plan, 0));
        }
        self.execute_single("START TRANSACTION;").await?;
        for stmt in &plan.statements {
            if let Err(e) = self.execute_single(stmt).await {
                let _ = self.execute_single("ROLLBACK;").await;
                bail!("MySQL 批量写入失败，已自动回滚事务: {}", e);
            }
        }
        self.execute_single("COMMIT;").await?;
        Ok((plan, start.elapsed().as_millis()))
    }
}

fn decode_mysql_cell(row: &MySqlRow, idx: usize) -> CellValue {
    if let Ok(raw) = row.try_get_raw(idx) {
        if raw.is_null() {
            return CellValue::Null;
        }
    }
    if let Ok(v) = row.try_get::<String, _>(idx) {
        return CellValue::Text(v);
    }
    if let Ok(v) = row.try_get::<i64, _>(idx) {
        return CellValue::Text(v.to_string());
    }
    if let Ok(v) = row.try_get::<u64, _>(idx) {
        return CellValue::Text(v.to_string());
    }
    if let Ok(v) = row.try_get::<f64, _>(idx) {
        return CellValue::Text(v.to_string());
    }
    if let Ok(v) = row.try_get::<bool, _>(idx) {
        return CellValue::Text(if v { "1" } else { "0" }.to_string());
    }
    if let Ok(v) = row.try_get::<chrono::NaiveDateTime, _>(idx) {
        return CellValue::Text(v.format("%Y-%m-%d %H:%M:%S").to_string());
    }
    if let Ok(v) = row.try_get::<chrono::DateTime<chrono::Utc>, _>(idx) {
        return CellValue::Text(v.format("%Y-%m-%d %H:%M:%S").to_string());
    }
    if let Ok(v) = row.try_get::<chrono::NaiveDate, _>(idx) {
        return CellValue::Text(v.format("%Y-%m-%d").to_string());
    }
    if let Ok(v) = row.try_get::<serde_json::Value, _>(idx) {
        return CellValue::Text(v.to_string());
    }
    if let Ok(bytes) = row.try_get::<Vec<u8>, _>(idx) {
        let type_name = row.column(idx).type_info().name().to_ascii_uppercase();
        let is_bin = type_name.contains("BLOB")
            || type_name.contains("BINARY")
            || type_name.contains("GEOMETRY");
        if !is_bin {
            if let Ok(s) = std::str::from_utf8(&bytes) {
                return CellValue::Text(s.to_string());
            }
        }
        let slice = &bytes[..bytes.len().min(524_288)];
        let mut hex = String::with_capacity(slice.len() * 2);
        for b in slice {
            use std::fmt::Write;
            let _ = write!(&mut hex, "{:02x}", b);
        }
        return CellValue::Bytes(hex);
    }
    CellValue::Null
}
