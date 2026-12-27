use crate::engine::batch_writer::{compile_batch_plan, format_table_ref, DEFAULT_BATCH_CHUNK_SIZE};
use crate::engine::smart_search::{build_smart_where, escape_sql_str, quote_ident};
use crate::engine::sql_tools::split_sql_statements;
use crate::model::{
    BatchChangeSet, CellValue, ColumnInfo, CompiledBatchPlan, ConnectionConfig, DbKind,
    ForeignKeyInfo, IndexInfo, QueryResultSet, SearchChip, SearchMode, TableMeta,
    TableSchemaDetail, TlsMode,
};
use anyhow::{anyhow, bail, Result};
use futures_util::{pin_mut, StreamExt};
use postgres_native_tls::MakeTlsConnector;
use std::time::{Duration, Instant};
use tokio_postgres::{Client, NoTls, SimpleQueryMessage};

fn build_pg_tls_connector(cfg: &ConnectionConfig) -> Result<MakeTlsConnector> {
    let mut builder = native_tls::TlsConnector::builder();
    let ca_path = cfg.tls_ca_cert.trim();
    if !ca_path.is_empty() {
        let pem = std::fs::read(ca_path)
            .map_err(|e| anyhow!("读取 TLS CA 证书失败 ({}): {}", ca_path, e))?;
        let cert = native_tls::Certificate::from_pem(&pem)
            .map_err(|e| anyhow!("解析 TLS CA PEM 证书失败 ({}): {}", ca_path, e))?;
        builder.add_root_certificate(cert);
    }
    match cfg.tls_mode {
        TlsMode::Require | TlsMode::Prefer => {
            // Standard libpq `require`/`prefer` encrypts transport without strict CA/hostname check
            // (and honours explicit `tls_accept_invalid_certs` for self-signed cloud/intranet certs)
            if cfg.tls_accept_invalid_certs || ca_path.is_empty() {
                builder.danger_accept_invalid_certs(true);
                builder.danger_accept_invalid_hostnames(true);
            }
        }
        TlsMode::VerifyCa => {
            builder.danger_accept_invalid_hostnames(true);
        }
        TlsMode::VerifyFull => {
            // Full CA + hostname verification
        }
        TlsMode::Disable => {}
    }
    let connector = builder
        .build()
        .map_err(|e| anyhow!("初始化 PostgreSQL TLS 客户端失败: {}", e))?;
    Ok(MakeTlsConnector::new(connector))
}

pub struct PgSession {
    pub client: Client,
    pub database: String,
}

impl PgSession {
    pub async fn connect(cfg: &ConnectionConfig, db_override: Option<&str>) -> Result<Self> {
        let db = db_override
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                if cfg.database.is_empty() {
                    "postgres"
                } else {
                    cfg.database.as_str()
                }
            });
        let mut pg_cfg = tokio_postgres::Config::new();
        pg_cfg.host(&cfg.host);
        pg_cfg.port(cfg.port);
        if !cfg.username.is_empty() {
            pg_cfg.user(&cfg.username);
        }
        if !cfg.password.is_empty() {
            pg_cfg.password(&cfg.password);
        }
        pg_cfg.dbname(db);
        pg_cfg.connect_timeout(std::time::Duration::from_secs(8));
        pg_cfg.keepalives(true);
        pg_cfg.keepalives_idle(std::time::Duration::from_secs(30));

        let map_pg_err = |e: tokio_postgres::Error| {
            if let Some(db_err) = e.as_db_error() {
                anyhow!(
                    "PostgreSQL 连接失败 ({}:{}/{}): [{}] {}",
                    cfg.host,
                    cfg.port,
                    db,
                    db_err.code().code(),
                    db_err.message()
                )
            } else {
                let cause = std::error::Error::source(&e)
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                if cause.to_ascii_lowercase().contains("password missing")
                    || (cfg.password.is_empty() && e.to_string().contains("invalid configuration"))
                {
                    anyhow!(
                        "PostgreSQL 需要数据库密码 ({}:{}/{})：请右键该连接 →「编辑连接」填写密码",
                        cfg.host,
                        cfg.port,
                        db
                    )
                } else if !cause.is_empty() {
                    anyhow!(
                        "PostgreSQL 连接失败 ({}:{}/{}): {} ({})",
                        cfg.host,
                        cfg.port,
                        db,
                        e,
                        cause
                    )
                } else {
                    anyhow!(
                        "PostgreSQL 连接失败 ({}:{}/{}): {}",
                        cfg.host,
                        cfg.port,
                        db,
                        e
                    )
                }
            }
        };

        let client = match cfg.tls_mode {
            TlsMode::Disable => {
                pg_cfg.ssl_mode(tokio_postgres::config::SslMode::Disable);
                let (c, connection) = pg_cfg.connect(NoTls).await.map_err(map_pg_err)?;
                tokio::spawn(async move {
                    let _ = connection.await;
                });
                c
            }
            TlsMode::Prefer => {
                pg_cfg.ssl_mode(tokio_postgres::config::SslMode::Prefer);
                let tls = build_pg_tls_connector(cfg)?;
                match pg_cfg.connect(tls).await {
                    Ok((c, connection)) => {
                        tokio::spawn(async move {
                            let _ = connection.await;
                        });
                        c
                    }
                    Err(e) if e.as_db_error().is_none() => {
                        pg_cfg.ssl_mode(tokio_postgres::config::SslMode::Disable);
                        let (c, connection) = pg_cfg.connect(NoTls).await.map_err(map_pg_err)?;
                        tokio::spawn(async move {
                            let _ = connection.await;
                        });
                        c
                    }
                    Err(e) => return Err(map_pg_err(e)),
                }
            }
            TlsMode::Require | TlsMode::VerifyCa | TlsMode::VerifyFull => {
                // Explicitly enforce SslMode::Require so tokio-postgres NEVER silently downgrades to plaintext!
                pg_cfg.ssl_mode(tokio_postgres::config::SslMode::Require);
                let tls = build_pg_tls_connector(cfg)?;
                let (c, connection) = pg_cfg.connect(tls).await.map_err(map_pg_err)?;
                tokio::spawn(async move {
                    let _ = connection.await;
                });
                c
            }
        };

        Ok(Self {
            client,
            database: db.to_string(),
        })
    }

    pub async fn test_connection(cfg: &ConnectionConfig) -> Result<String> {
        let sess = Self::connect(cfg, None).await?;
        let rs = sess.execute_single("SELECT version();").await?;
        let ver = rs
            .rows
            .first()
            .and_then(|r| r.first())
            .map(|c| c.as_display().to_string())
            .unwrap_or_else(|| "PostgreSQL connected".into());
        Ok(ver)
    }

    /// Execute SQL using PostgreSQL simple query protocol so ALL PG types (numeric, enum,
    /// timestamptz, jsonb, uuid, array, inet, custom types) decode losslessly as UTF-8 text!
    pub async fn execute_single(&self, sql: &str) -> Result<QueryResultSet> {
        self.execute_single_streaming(sql, 0, |_, _| {}).await
    }

    /// Single-query zero-RTT TCP streaming over `simple_query_raw`:
    /// streams rows at full TCP wire speed (no cursor / no extra round-trips) while emitting
    /// throttled live progress callbacks for large result sets!
    pub async fn execute_single_streaming<F>(
        &self,
        sql: &str,
        target_rows: usize,
        on_progress: F,
    ) -> Result<QueryResultSet>
    where
        F: Fn(usize, usize),
    {
        let start = Instant::now();
        let stream = self
            .client
            .simple_query_raw(sql)
            .await
            .map_err(format_pg_error)?;
        pin_mut!(stream);

        let mut columns: Vec<ColumnInfo> = Vec::new();
        let mut rows: Vec<Vec<CellValue>> = Vec::with_capacity(target_rows.min(100_000));
        let mut affected: u64 = 0;
        let mut last_emit = Instant::now();

        while let Some(item) = stream.next().await {
            let msg = item.map_err(format_pg_error)?;
            match msg {
                SimpleQueryMessage::RowDescription(desc) => {
                    if columns.is_empty() {
                        columns = desc
                            .iter()
                            .map(|c| ColumnInfo {
                                name: c.name().to_string(),
                                data_type: String::new(),
                                nullable: true,
                                default_value: None,
                                is_primary_key: false,
                                is_auto_increment: false,
                                comment: String::new(),
                            })
                            .collect();
                    }
                }
                SimpleQueryMessage::Row(row) => {
                    if columns.is_empty() {
                        columns = (0..row.len())
                            .map(|i| ColumnInfo {
                                name: row
                                    .columns()
                                    .get(i)
                                    .map(|c| c.name().to_string())
                                    .unwrap_or_else(|| format!("col_{}", i)),
                                data_type: String::new(),
                                nullable: true,
                                default_value: None,
                                is_primary_key: false,
                                is_auto_increment: false,
                                comment: String::new(),
                            })
                            .collect();
                    }
                    let mut vals = Vec::with_capacity(row.len());
                    for i in 0..row.len() {
                        match row.get(i) {
                            Some(s) => vals.push(CellValue::Text(s.to_string())),
                            None => vals.push(CellValue::Null),
                        }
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
                SimpleQueryMessage::CommandComplete(n) => {
                    affected = n;
                }
                _ => {}
            }
        }
        if target_rows > 0 && !rows.is_empty() {
            on_progress(rows.len(), target_rows.max(rows.len()));
        }

        let elapsed = start.elapsed().as_millis();
        let msg = if !columns.is_empty() {
            format!("返回 {} 行，耗时 {} ms", rows.len(), elapsed)
        } else {
            format!("执行成功，影响 {} 行，耗时 {} ms", affected, elapsed)
        };

        Ok(QueryResultSet {
            columns,
            rows,
            affected_rows: affected,
            elapsed_ms: elapsed,
            sql: sql.to_string(),
            message: msg,
            total_count: None,
        })
    }

    pub async fn execute_script(&self, script: &str) -> Result<Vec<QueryResultSet>> {
        let stmts = split_sql_statements(script);
        let mut results = Vec::new();
        for s in stmts {
            results.push(self.execute_single(&s).await?);
        }
        Ok(results)
    }

    pub async fn list_databases(&self) -> Result<Vec<String>> {
        let rs = self
            .execute_single(
                "SELECT datname FROM pg_database WHERE datistemplate = false ORDER BY datname;",
            )
            .await?;
        Ok(rs
            .rows
            .into_iter()
            .filter_map(|r| r.into_iter().next().map(|c| c.as_display().to_string()))
            .collect())
    }

    pub async fn list_tables(&self) -> Result<Vec<TableMeta>> {
        let sql = r#"
            SELECT
                n.nspname AS schema_name,
                c.relname AS table_name,
                CASE c.relkind
                    WHEN 'v' THEN 'VIEW'
                    WHEN 'm' THEN 'MATERIALIZED VIEW'
                    ELSE 'TABLE'
                END AS table_kind,
                GREATEST(c.reltuples::bigint, 0) AS row_est,
                COALESCE(obj_description(c.oid, 'pg_class'), '') AS comment
            FROM pg_class c
            JOIN pg_namespace n ON n.oid = c.relnamespace
            WHERE c.relkind IN ('r', 'p', 'v', 'm')
              AND n.nspname NOT IN ('pg_catalog', 'information_schema', 'pg_toast')
            ORDER BY
                CASE WHEN n.nspname = 'public' THEN 0 ELSE 1 END,
                n.nspname,
                CASE WHEN c.relkind IN ('r', 'p') THEN 0 ELSE 1 END,
                c.relname;
        "#;
        let rs = self.execute_single(sql).await?;
        let mut out = Vec::with_capacity(rs.rows.len());
        for r in rs.rows {
            out.push(TableMeta {
                schema: r.first().map(|c| c.as_display().to_string()).unwrap_or_else(|| "public".into()),
                name: r.get(1).map(|c| c.as_display().to_string()).unwrap_or_default(),
                kind: r.get(2).map(|c| c.as_display().to_string()).unwrap_or_else(|| "TABLE".into()),
                row_estimate: r.get(3).and_then(|c| c.as_display().parse::<i64>().ok()),
                engine: "PostgreSQL".to_string(),
                comment: r.get(4).map(|c| c.as_display().to_string()).unwrap_or_default(),
            });
        }
        Ok(out)
    }

    pub async fn table_schema(&self, schema: &str, table: &str) -> Result<TableSchemaDetail> {
        let sch = if schema.is_empty() { "public" } else { schema };
        let esc_sch = escape_sql_str(sch, DbKind::Postgres);
        let esc_tbl = escape_sql_str(table, DbKind::Postgres);

        // Columns + PK + comments + identity/serial sequence detection
        let col_sql = format!(
            r#"
            SELECT
                a.attname AS col_name,
                pg_catalog.format_type(a.atttypid, a.atttypmod) AS data_type,
                NOT a.attnotnull AS is_nullable,
                pg_get_expr(ad.adbin, ad.adrelid) AS default_val,
                COALESCE(pk.is_pk, false) AS is_pk,
                COALESCE(col_description(c.oid, a.attnum), '') AS comment,
                a.attidentity::text AS attidentity,
                COALESCE(pg_get_serial_sequence(format('%I.%I', n.nspname, c.relname), a.attname), '') AS serial_seq,
                COALESCE(obj_description(c.oid, 'pg_class'), '') AS tbl_comment
            FROM pg_attribute a
            JOIN pg_class c ON c.oid = a.attrelid
            JOIN pg_namespace n ON n.oid = c.relnamespace
            LEFT JOIN pg_attrdef ad ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum
            LEFT JOIN (
                SELECT kcu.column_name, true AS is_pk
                FROM information_schema.table_constraints tc
                JOIN information_schema.key_column_usage kcu
                  ON tc.constraint_name = kcu.constraint_name
                 AND tc.table_schema = kcu.table_schema
                WHERE tc.constraint_type = 'PRIMARY KEY'
                  AND tc.table_schema = '{}'
                  AND tc.table_name = '{}'
            ) pk ON pk.column_name = a.attname
            WHERE n.nspname = '{}'
              AND c.relname = '{}'
              AND a.attnum > 0
              AND NOT a.attisdropped
            ORDER BY a.attnum;
            "#,
            esc_sch, esc_tbl, esc_sch, esc_tbl
        );
        let col_rs = self.execute_single(&col_sql).await?;
        let mut columns = Vec::new();
        let mut table_comment = String::new();
        let mut auto_inc_sequence: Option<String> = None;
        for r in col_rs.rows {
            let name = r.first().map(|c| c.as_display().to_string()).unwrap_or_default();
            let data_type = r.get(1).map(|c| c.as_display().to_string()).unwrap_or_default();
            let nullable = r.get(2).map(|c| c.as_display() == "t" || c.as_display() == "true").unwrap_or(true);
            let default_value = r.get(3).and_then(|c| match c {
                CellValue::Null => None,
                CellValue::Text(s) => Some(s.clone()),
                CellValue::Bytes(h) => Some(format!("\\x{}", h)),
            });
            let is_primary_key = r.get(4).map(|c| c.as_display() == "t" || c.as_display() == "true").unwrap_or(false);
            let comment = r.get(5).map(|c| c.as_display().to_string()).unwrap_or_default();
            let attidentity = r.get(6).map(|c| c.as_display().trim().to_string()).unwrap_or_default();
            let serial_seq = r.get(7).map(|c| c.as_display().trim().to_string()).unwrap_or_default();
            if table_comment.is_empty() {
                if let Some(tc) = r.get(8).map(|c| c.as_display().to_string()) {
                    if !tc.is_empty() {
                        table_comment = tc;
                    }
                }
            }
            let is_auto_increment = !attidentity.is_empty()
                || !serial_seq.is_empty()
                || default_value
                    .as_deref()
                    .map(|d| d.contains("nextval("))
                    .unwrap_or(false);
            if auto_inc_sequence.is_none() {
                if !serial_seq.is_empty() {
                    auto_inc_sequence = Some(serial_seq);
                } else if let Some(d) = default_value.as_deref() {
                    if let Some(pos) = d.find("nextval('") {
                        let rest = &d[pos + 9..];
                        if let Some(end) = rest.find('\'') {
                            auto_inc_sequence = Some(rest[..end].to_string());
                        }
                    }
                }
            }
            columns.push(ColumnInfo {
                name,
                data_type,
                nullable,
                default_value,
                is_primary_key,
                is_auto_increment,
                comment,
            });
        }

        // Read real PostgreSQL sequence metadata (next value + increment step!)
        let mut auto_inc_next: Option<i64> = None;
        let mut auto_inc_step: Option<i64> = None;
        if let Some(ref seq_raw) = auto_inc_sequence {
            let (seq_sch, seq_name) = match seq_raw.split_once('.') {
                Some((s, n)) => (s.trim_matches('"'), n.trim_matches('"')),
                None => (sch, seq_raw.trim_matches('"')),
            };
            let seq_sql = format!(
                "SELECT start_value, increment_by, last_value FROM pg_sequences WHERE schemaname = '{}' AND sequencename = '{}' LIMIT 1;",
                escape_sql_str(seq_sch, DbKind::Postgres),
                escape_sql_str(seq_name, DbKind::Postgres),
            );
            if let Ok(srs) = self.execute_single(&seq_sql).await {
                if let Some(sr) = srs.rows.first() {
                    let start_v = sr.first().and_then(|c| c.as_display().parse::<i64>().ok());
                    let step_v = sr.get(1).and_then(|c| c.as_display().parse::<i64>().ok());
                    let last_v = sr.get(2).and_then(|c| match c {
                        CellValue::Null | CellValue::Bytes(_) => None,
                        CellValue::Text(s) => s.parse::<i64>().ok(),
                    });
                    auto_inc_step = step_v;
                    auto_inc_next = match (last_v, step_v, start_v) {
                        (Some(lv), Some(st), _) => Some(lv + st),
                        (Some(lv), None, _) => Some(lv + 1),
                        (None, _, Some(sv)) => Some(sv),
                        _ => None,
                    };
                }
            }
        }

        // Indexes
        let idx_sql = format!(
            "SELECT indexname, indexdef FROM pg_indexes WHERE schemaname = '{}' AND tablename = '{}' ORDER BY indexname;",
            esc_sch, esc_tbl
        );
        let idx_rs = self.execute_single(&idx_sql).await?;
        let mut indexes = Vec::new();
        for r in idx_rs.rows {
            let name = r.first().map(|c| c.as_display().to_string()).unwrap_or_default();
            let def = r.get(1).map(|c| c.as_display().to_string()).unwrap_or_default();
            let is_unique = def.to_ascii_uppercase().contains("UNIQUE INDEX");
            let is_primary = name.ends_with("_pkey");
            let cols = def
                .rfind('(')
                .and_then(|s| def.rfind(')').map(|e| &def[s + 1..e]))
                .map(|inner| inner.split(',').map(|x| x.trim().to_string()).collect())
                .unwrap_or_default();
            indexes.push(IndexInfo {
                name,
                columns: cols,
                is_unique,
                is_primary,
                index_type: if def.contains("USING gin") {
                    "GIN".into()
                } else if def.contains("USING hash") {
                    "HASH".into()
                } else {
                    "BTREE".into()
                },
            });
        }

        // Foreign keys
        let fk_sql = format!(
            r#"
            SELECT
                tc.constraint_name,
                kcu.column_name,
                ccu.table_name AS foreign_table,
                ccu.column_name AS foreign_column,
                rc.delete_rule,
                rc.update_rule
            FROM information_schema.table_constraints tc
            JOIN information_schema.key_column_usage kcu
              ON tc.constraint_name = kcu.constraint_name AND tc.table_schema = kcu.table_schema
            JOIN information_schema.constraint_column_usage ccu
              ON ccu.constraint_name = tc.constraint_name AND ccu.table_schema = tc.table_schema
            JOIN information_schema.referential_constraints rc
              ON rc.constraint_name = tc.constraint_name AND rc.constraint_schema = tc.table_schema
            WHERE tc.constraint_type = 'FOREIGN KEY'
              AND tc.table_schema = '{}'
              AND tc.table_name = '{}';
            "#,
            esc_sch, esc_tbl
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
                    on_delete: r.get(4).map(|c| c.as_display().to_string()).unwrap_or_default(),
                    on_update: r.get(5).map(|c| c.as_display().to_string()).unwrap_or_default(),
                });
            }
        }

        // Reconstruct readable DDL
        let mut ddl = format!(
            "CREATE TABLE {}.{} (\n",
            quote_ident(sch, DbKind::Postgres),
            quote_ident(table, DbKind::Postgres)
        );
        let mut lines = Vec::new();
        for c in &columns {
            let mut l = format!("  {} {}", quote_ident(&c.name, DbKind::Postgres), c.data_type);
            if !c.nullable {
                l.push_str(" NOT NULL");
            }
            if let Some(d) = &c.default_value {
                l.push_str(&format!(" DEFAULT {}", d));
            }
            lines.push(l);
        }
        let pks: Vec<String> = columns
            .iter()
            .filter(|c| c.is_primary_key)
            .map(|c| quote_ident(&c.name, DbKind::Postgres))
            .collect();
        if !pks.is_empty() {
            lines.push(format!("  PRIMARY KEY ({})", pks.join(", ")));
        }
        ddl.push_str(&lines.join(",\n"));
        ddl.push_str("\n);");

        Ok(TableSchemaDetail {
            schema: sch.to_string(),
            table_name: table.to_string(),
            columns,
            indexes,
            foreign_keys,
            ddl,
            table_comment,
            auto_inc_sequence,
            auto_inc_next,
            auto_inc_step,
        })
    }

    pub async fn fetch_table_page(
        &self,
        schema: &str,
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
            schema,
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
        &self,
        schema: &str,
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
            self.table_schema(schema, table).await?
        };
        let where_clause = build_smart_where(
            DbKind::Postgres,
            &detail.columns,
            chips,
            live_field,
            live_keyword,
            mode,
        );
        let tbl_ref = format_table_ref(&detail.schema, table, DbKind::Postgres);
        let where_sql = where_clause
            .as_ref()
            .map(|w| format!(" WHERE {}", w))
            .unwrap_or_default();

        // Fast large-table row count: check pg_class.reltuples (1ms) before risking a full-table
        // COUNT(*) scan on multi-million-row cloud tables!
        let mut total = if where_clause.is_none() {
            on_progress(0, page_size, "正在获取总行数...");
            let est_sql = format!(
                "SELECT GREATEST(c.reltuples::bigint, 0) \
                 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                 WHERE n.nspname = '{}' AND c.relname = '{}' LIMIT 1;",
                escape_sql_str(&detail.schema, DbKind::Postgres),
                escape_sql_str(table, DbKind::Postgres),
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
        let order_sql = super::sql_tools::stable_order(&detail.columns, effective_sort, sort_desc, DbKind::Postgres);
        let offset = page.saturating_sub(1).saturating_mul(page_size);
        let target_rows = ((total.max(0) as usize).saturating_sub(offset)).min(page_size);
        let data_sql = format!(
            "SELECT * FROM {}{}{} LIMIT {} OFFSET {};",
            tbl_ref, where_sql, order_sql, page_size.saturating_add(1), offset
        );
        on_progress(0, target_rows, "正在流式拉取数据...");

        // Single-query zero-RTT TCP streaming (replaces 25-RTT cursor loop!)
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
            // Protect PostgreSQL `bytea` binary columns from accidental text corruption
            for (ci, col) in detail.columns.iter().enumerate() {
                if col.is_binary_type() {
                    for row in &mut rs.rows {
                        if let Some(CellValue::Text(s)) = row.get(ci) {
                            if let Some(hex) = s.strip_prefix("\\x") {
                                row[ci] = CellValue::Bytes(hex.to_ascii_lowercase());
                            }
                        }
                    }
                }
            }
        }
        rs.total_count = Some(total);
        Ok((detail, rs, where_clause))
    }

    pub async fn apply_batch(&self, changes: &BatchChangeSet) -> Result<(CompiledBatchPlan, u128)> {
        let plan = compile_batch_plan(DbKind::Postgres, changes, DEFAULT_BATCH_CHUNK_SIZE)?;
        let start = Instant::now();
        if plan.statements.is_empty() {
            return Ok((plan, 0));
        }
        self.execute_single("BEGIN;").await?;
        for stmt in &plan.statements {
            if let Err(e) = self.execute_single(stmt).await {
                let _ = self.execute_single("ROLLBACK;").await;
                bail!("PostgreSQL 批量写入失败，已自动回滚事务: {}", e);
            }
        }
        self.execute_single("COMMIT;").await?;
        Ok((plan, start.elapsed().as_millis()))
    }
}

fn format_pg_error(e: tokio_postgres::Error) -> anyhow::Error {
    if let Some(db_err) = e.as_db_error() {
        let detail = db_err
            .detail()
            .map(|d| format!(" ({})", d))
            .unwrap_or_default();
        anyhow!(
            "PostgreSQL 错误 [{}]: {}{}",
            db_err.code().code(),
            db_err.message(),
            detail
        )
    } else {
        anyhow!("PostgreSQL 执行错误: {}", e)
    }
}
