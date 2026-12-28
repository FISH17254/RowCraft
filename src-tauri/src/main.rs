#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

pub mod model;
pub mod engine;
mod state;
mod guarded;
mod workspace;
use workspace::{load_workspace, update_workspace};
#[cfg(windows)]
mod webview2_embedded;

use crate::engine::batch_writer::{
    compile_batch_plan, compile_rollback_sql, format_table_ref, DEFAULT_BATCH_CHUNK_SIZE,
};
use crate::engine::io_tools::{
    export_with_options, import_from_csv, import_from_json, ExportFormat, ExportHeaderMode,
    ExportOptions,
};
use crate::engine::mysql::MySqlSession;
use crate::engine::postgres::PgSession;
use crate::engine::redis_driver::RedisSession;
use crate::engine::smart_search::quote_ident;
use crate::engine::sql_tools::format_sql;
use crate::engine::sqlite::SqliteConn;
use crate::engine::ssh_tunnel::SshTunnel;
use crate::model::storage::{load_state, save_state_to, config_file};
use crate::model::{
    AppPersistedState, BatchChangeSet, CellValue, CompiledBatchPlan, ConnectionConfig, DbKind,
    QueryResultSet, RedisBatchOp, RedisKeyDetail, RedisKeyInfo, RollbackRowDiff, RowUpdateEntry,
    SearchChip, SearchMode, TableMeta, TableSchemaDetail,
};
use crate::state::{looks_like_conn_drop, AppBackendState, CachedTabData};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;
use tauri::{AppHandle, Emitter, State};

#[derive(Debug, Clone, Serialize)]
struct TableLoadProgressPayload {
    tab_id: String,
    loaded_rows: usize,
    target_rows: usize,
    stage: String,
}

#[derive(Debug, Clone, Serialize)]
struct FetchTablePageResponse {
    detail: TableSchemaDetail,
    /// Rows returned inline (all rows if <= 5000, or first 500 rows for huge pages; rest fetched via `get_table_rows_slice`)
    rows: Vec<Vec<CellValue>>,
    total_loaded: usize,
    total_count: i64,
    elapsed_ms: u128,
    where_sql: Option<String>,
    sql: String,
    streaming_paged: bool,
}

#[derive(Debug, Clone, Serialize)]
struct BatchApplyResponse {
    // None: membership/order may have changed; reload the current page.
    refreshed_rows: Option<Vec<(usize, Vec<CellValue>)>>,
    plan: CompiledBatchPlan,
    elapsed_ms: u128,
    rollback_sql: Vec<String>,
    diff_columns: Vec<String>,
    diff_pk_col: String,
    diff_rows: Vec<RollbackRowDiff>,
}

#[derive(Debug, Clone, Deserialize)]
struct FetchTablePageArgs {
    tab_id: String,
    cfg: ConnectionConfig,
    database: String,
    schema: String,
    table: String,
    chips: Vec<SearchChip>,
    live_field: String,
    live_keyword: String,
    mode: SearchMode,
    sort_col: Option<String>,
    sort_desc: bool,
    page: usize,
    page_size: usize,
    refresh_schema: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct ExportWizardArgs {
    tab_id: String,
    db_kind: DbKind,
    schema: String,
    table: String,
    format: String,          // "xlsx" | "csv" | "json" | "sql"
    header_mode: String,     // "name" | "comment" | "both" | "none"
    col_indices: Vec<usize>,
    row_indices: Option<Vec<usize>>, // None = all rows in cached page
    /// Pending edits overlay: "row:col" -> CellValue
    dirty_overlay: BTreeMap<String, CellValue>,
    inserted_rows: Vec<Vec<CellValue>>,
    csv_delimiter: String,
    csv_bom: bool,
    json_pretty: bool,
    include_null_as_empty: bool,
}

#[tauri::command]
fn load_app_state() -> AppPersistedState {
    load_state()
}

#[tauri::command]
fn save_app_state(state: AppPersistedState) -> Result<(), String> {
    static WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = WRITE.lock().map_err(|e| e.to_string())?;
    save_state_to(&config_file(), &state).map_err(|e|e.to_string())
}

#[tauri::command]
fn parse_connection_uri(uri: String) -> Result<ConnectionConfig, String> {
    ConnectionConfig::from_uri(&uri)
}

#[tauri::command]
async fn pick_sqlite_file() -> Option<String> {
    tokio::task::spawn_blocking(|| {
        rfd::FileDialog::new()
            .add_filter("SQLite DB", &["db", "sqlite", "sqlite3"])
            .pick_file()
            .map(|p| p.to_string_lossy().to_string())
    })
    .await
    .ok()
    .flatten()
}

#[tauri::command]
async fn pick_ssh_key_file() -> Option<String> {
    tokio::task::spawn_blocking(|| {
        rfd::FileDialog::new()
            .pick_file()
            .map(|p| p.to_string_lossy().to_string())
    })
    .await
    .ok()
    .flatten()
}

#[tauri::command]
async fn pick_tls_ca_file() -> Option<String> {
    tokio::task::spawn_blocking(|| {
        rfd::FileDialog::new()
            .add_filter("PEM / CRT Certificate", &["pem", "crt", "cer"])
            .pick_file()
            .map(|p| p.to_string_lossy().to_string())
    })
    .await
    .ok()
    .flatten()
}

#[tauri::command]
fn format_sql_text(sql: String) -> String {
    format_sql(&sql)
}

#[tauri::command]
async fn close_connection(
    conn_id: String,
    backend: State<'_, Arc<AppBackendState>>,
) -> Result<(), String> {
    backend.evict_all(&conn_id).await;
    Ok(())
}

#[tauri::command]
async fn close_table_tab(
    tab_id: String,
    backend: State<'_, Arc<AppBackendState>>,
) -> Result<(), String> {
    backend.tab_cache.lock().await.remove(&tab_id);
    Ok(())
}

#[tauri::command]
async fn test_connection(cfg: ConnectionConfig) -> Result<String, String> {
    let res = match cfg.kind {
        DbKind::Sqlite => {
            let path = cfg.file_path.clone();
            tokio::task::spawn_blocking(move || {
                let _c = SqliteConn::open(&path)?;
                let v = SqliteConn::version()?;
                Ok::<String, anyhow::Error>(format!("SQLite {} 连接成功", v))
            })
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("{}", e)))
        }
        DbKind::Postgres | DbKind::MySql | DbKind::Redis => {
            let temp_tun = if cfg.ssh_enabled {
                Some(SshTunnel::connect(&cfg).await.map_err(|e| e.to_string())?)
            } else {
                None
            };
            let eff = match &temp_tun {
                Some(t) => t.rewrite_cfg(&cfg),
                None => cfg.clone(),
            };
            let db_res = match cfg.kind {
                DbKind::Postgres => PgSession::test_connection(&eff).await,
                DbKind::MySql => MySqlSession::test_connection(&eff).await,
                DbKind::Redis => RedisSession::test_connection(&eff).await,
                DbKind::Sqlite => unreachable!(),
            };
            match (db_res, temp_tun.is_some()) {
                (Ok(msg), true) => Ok(format!("SSH 隧道已连通 · {}", msg)),
                (Ok(msg), false) => Ok(msg),
                (Err(e), true) => Err(anyhow::anyhow!("SSH 隧道已连通，但目标数据库失败: {}", e)),
                (Err(e), false) => Err(e),
            }
        }
    };
    res.map_err(|e| e.to_string())
}

#[tauri::command]
async fn connect_and_load_databases(
    cfg: ConnectionConfig,
    backend: State<'_, Arc<AppBackendState>>,
) -> Result<Vec<String>, String> {
    backend.evict_all(&cfg.id).await;
    let res = match cfg.kind {
        DbKind::Sqlite => {
            let path = cfg.file_path.clone();
            tokio::task::spawn_blocking(move || {
                let _c = SqliteConn::open(&path)?;
                Ok::<Vec<String>, anyhow::Error>(vec!["main".to_string()])
            })
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("{}", e)))
        }
        DbKind::Postgres => async {
            let (sess, _) = backend.get_pg(&cfg, None).await?;
            sess.list_databases().await
        }
        .await,
        DbKind::MySql => async {
            let (sess_arc, _) = backend.get_mysql(&cfg, None).await?;
            let mut sess = sess_arc.lock().await;
            sess.list_databases().await
        }
        .await,
        DbKind::Redis => async {
            let (sess_arc, _) = backend.get_redis(&cfg, None).await?;
            let mut sess = sess_arc.lock().await;
            let _ = sess.server_info().await?;
            Ok((0..16).map(|i| format!("db{}", i)).collect())
        }
        .await,
    };
    res.map_err(|e| e.to_string())
}

#[tauri::command]
async fn load_tables(
    cfg: ConnectionConfig,
    database: String,
    backend: State<'_, Arc<AppBackendState>>,
) -> Result<Vec<TableMeta>, String> {
    let res = match cfg.kind {
        DbKind::Sqlite => {
            let path = cfg.file_path.clone();
            tokio::task::spawn_blocking(move || {
                let c = SqliteConn::open(&path)?;
                c.list_tables()
            })
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("{}", e)))
        }
        DbKind::Postgres => async {
            let (sess, reused) = backend.get_pg(&cfg, Some(&database)).await?;
            match sess.list_tables().await {
                Ok(v) => Ok(v),
                Err(e) if reused && (sess.client.is_closed() || looks_like_conn_drop(&e)) => {
                    backend.evict_pg(&cfg, Some(&database)).await;
                    let (fresh, _) = backend.get_pg(&cfg, Some(&database)).await?;
                    fresh.list_tables().await
                }
                Err(e) => Err(e),
            }
        }
        .await,
        DbKind::MySql => async {
            let (sess_arc, reused) = backend.get_mysql(&cfg, Some(&database)).await?;
            let first = {
                let mut sess = sess_arc.lock().await;
                sess.list_tables(&database).await
            };
            match first {
                Ok(v) => Ok(v),
                Err(e) if reused && looks_like_conn_drop(&e) => {
                    backend.evict_mysql(&cfg, Some(&database)).await;
                    let (fresh_arc, _) = backend.get_mysql(&cfg, Some(&database)).await?;
                    let mut fresh = fresh_arc.lock().await;
                    fresh.list_tables(&database).await
                }
                Err(e) => Err(e),
            }
        }
        .await,
        DbKind::Redis => Ok(Vec::new()),
    };
    res.map_err(|e| e.to_string())
}

#[tauri::command]
async fn load_table_schema(
    cfg: ConnectionConfig,
    database: String,
    schema: String,
    table: String,
    backend: State<'_, Arc<AppBackendState>>,
) -> Result<TableSchemaDetail, String> {
    let res = match cfg.kind {
        DbKind::Sqlite => {
            let path = cfg.file_path.clone();
            tokio::task::spawn_blocking(move || {
                let c = SqliteConn::open(&path)?;
                c.table_schema(&table)
            })
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("{}", e)))
        }
        DbKind::Postgres => async {
            let (sess, reused) = backend.get_pg(&cfg, Some(&database)).await?;
            match sess.table_schema(&schema, &table).await {
                Ok(v) => Ok(v),
                Err(e) if reused && (sess.client.is_closed() || looks_like_conn_drop(&e)) => {
                    backend.evict_pg(&cfg, Some(&database)).await;
                    let (fresh, _) = backend.get_pg(&cfg, Some(&database)).await?;
                    fresh.table_schema(&schema, &table).await
                }
                Err(e) => Err(e),
            }
        }
        .await,
        DbKind::MySql => async {
            let (sess_arc, reused) = backend.get_mysql(&cfg, Some(&database)).await?;
            let first = {
                let mut sess = sess_arc.lock().await;
                sess.table_schema(&database, &table).await
            };
            match first {
                Ok(v) => Ok(v),
                Err(e) if reused && looks_like_conn_drop(&e) => {
                    backend.evict_mysql(&cfg, Some(&database)).await;
                    let (fresh_arc, _) = backend.get_mysql(&cfg, Some(&database)).await?;
                    let mut fresh = fresh_arc.lock().await;
                    fresh.table_schema(&database, &table).await
                }
                Err(e) => Err(e),
            }
        }
        .await,
        DbKind::Redis => Err(anyhow::anyhow!("Redis 不支持表结构查询")),
    };
    res.map_err(|e| e.to_string())
}

#[tauri::command]
async fn fetch_table_page(
    args: FetchTablePageArgs,
    app: AppHandle,
    backend: State<'_, Arc<AppBackendState>>,
) -> Result<FetchTablePageResponse, String> {
    if args.chips.iter().any(|chip| matches!(chip.op, model::FilterOperator::Custom)) {
        workspace::authorize(&args.cfg, "自定义 SQL 筛选").await?;
    }
    let cached_schema = if args.refresh_schema {
        None
    } else {
        backend
            .tab_cache
            .lock()
            .await
            .get(&args.tab_id)
            .map(|c| c.detail.clone())
    };

    let tab_id_p = args.tab_id.clone();
    let app_p = app.clone();
    let emit_progress = move |loaded: usize, target: usize, stage: &str| {
        let _ = app_p.emit(
            "table-load-progress",
            TableLoadProgressPayload {
                tab_id: tab_id_p.clone(),
                loaded_rows: loaded,
                target_rows: target,
                stage: stage.to_string(),
            },
        );
    };

    let page_size = args.page_size.clamp(500, 500_000);
    let page = args.page.max(1);

    let res = match args.cfg.kind {
        DbKind::Sqlite => {
            let path = args.cfg.file_path.clone();
            let table = args.table.clone();
            let chips = args.chips.clone();
            let lf = args.live_field.clone();
            let lk = args.live_keyword.clone();
            let mode = args.mode;
            let sc = args.sort_col.clone();
            let sd = args.sort_desc;
            tokio::task::spawn_blocking(move || {
                let c = SqliteConn::open(&path)?;
                c.fetch_table_page_with_progress(
                    &table,
                    &chips,
                    &lf,
                    &lk,
                    mode,
                    sc.as_deref(),
                    sd,
                    page,
                    page_size,
                    cached_schema,
                    emit_progress,
                )
            })
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("{}", e)))
        }
        DbKind::Postgres => async {
            let (sess, reused) = backend.get_pg(&args.cfg, Some(&args.database)).await?;
            if !reused {
                emit_progress(0, page_size, "已建立 PostgreSQL 长连接...");
            }
            let first = sess
                .fetch_table_page_with_progress(
                    &args.schema,
                    &args.table,
                    &args.chips,
                    &args.live_field,
                    &args.live_keyword,
                    args.mode,
                    args.sort_col.as_deref(),
                    args.sort_desc,
                    page,
                    page_size,
                    cached_schema.clone(),
                    &emit_progress,
                )
                .await;
            match first {
                Ok(v) => Ok(v),
                Err(e) if reused && (sess.client.is_closed() || looks_like_conn_drop(&e)) => {
                    emit_progress(0, page_size, "连接已断开，正在自动重连...");
                    backend.evict_pg(&args.cfg, Some(&args.database)).await;
                    let (fresh, _) = backend.get_pg(&args.cfg, Some(&args.database)).await?;
                    fresh
                        .fetch_table_page_with_progress(
                            &args.schema,
                            &args.table,
                            &args.chips,
                            &args.live_field,
                            &args.live_keyword,
                            args.mode,
                            args.sort_col.as_deref(),
                            args.sort_desc,
                            page,
                            page_size,
                            cached_schema,
                            &emit_progress,
                        )
                        .await
                }
                Err(e) => Err(e),
            }
        }
        .await,
        DbKind::MySql => async {
            let (sess_arc, reused) = backend.get_mysql(&args.cfg, Some(&args.database)).await?;
            if !reused {
                emit_progress(0, page_size, "已建立 MySQL 长连接...");
            }
            let first = {
                let mut sess = sess_arc.lock().await;
                sess.fetch_table_page_with_progress(
                    &args.database,
                    &args.table,
                    &args.chips,
                    &args.live_field,
                    &args.live_keyword,
                    args.mode,
                    args.sort_col.as_deref(),
                    args.sort_desc,
                    page,
                    page_size,
                    cached_schema.clone(),
                    &emit_progress,
                )
                .await
            };
            match first {
                Ok(v) => Ok(v),
                Err(e) if reused && looks_like_conn_drop(&e) => {
                    emit_progress(0, page_size, "连接已断开，正在自动重连...");
                    backend.evict_mysql(&args.cfg, Some(&args.database)).await;
                    let (fresh_arc, _) = backend.get_mysql(&args.cfg, Some(&args.database)).await?;
                    let mut fresh = fresh_arc.lock().await;
                    fresh
                        .fetch_table_page_with_progress(
                            &args.database,
                            &args.table,
                            &args.chips,
                            &args.live_field,
                            &args.live_keyword,
                            args.mode,
                            args.sort_col.as_deref(),
                            args.sort_desc,
                            page,
                            page_size,
                            cached_schema,
                            &emit_progress,
                        )
                        .await
                }
                Err(e) => Err(e),
            }
        }
        .await,
        DbKind::Redis => Err(anyhow::anyhow!("请使用 Redis 键值浏览器")),
    };

    let (detail, rs, where_sql) = res.map_err(|e| e.to_string())?;
    let total_loaded = rs.rows.len();
    let total_count = rs.total_count.unwrap_or(total_loaded as i64);
    let elapsed_ms = rs.elapsed_ms;
    let sql = rs.sql;

    // For normal pages (<= 5,000 rows), send all rows directly; for massive pages (> 5,000 up to 500k),
    // keep rows in Rust RAM and send initial 500-row slice so JSON IPC stays sub-millisecond!
    let streaming_paged = total_loaded > 5_000;
    let initial_rows = if streaming_paged {
        rs.rows[..500.min(total_loaded)].to_vec()
    } else {
        rs.rows.clone()
    };

    let columns = &detail.columns;
    let sort_index = args.sort_col.as_ref().and_then(|name| columns.iter().position(|c| &c.name == name))
        .or_else(|| if matches!(args.cfg.kind, DbKind::Sqlite) { None } else {
            columns.iter().position(|c| c.is_primary_key)
        }).unwrap_or(0);
    backend.tab_cache.lock().await.insert(
        args.tab_id,
        CachedTabData {
            page_id: uuid::Uuid::new_v4(),
            sort_index,
            filter_sql: where_sql.clone(),
            custom_filter: args.chips.iter().any(|c| matches!(c.op, model::FilterOperator::Custom)),
            detail: detail.clone(),
            origin: (args.cfg.id.clone(), args.database.clone(), args.schema.clone(), args.table.clone()),
            rows: rs.rows,
        },
    );

    Ok(FetchTablePageResponse {
        detail,
        rows: initial_rows,
        total_loaded,
        total_count,
        elapsed_ms,
        where_sql,
        sql,
        streaming_paged,
    })
}

#[tauri::command]
async fn get_table_rows_slice(
    tab_id: String,
    start: usize,
    count: usize,
    backend: State<'_, Arc<AppBackendState>>,
) -> Result<Vec<Vec<CellValue>>, String> {
    let cache = backend.tab_cache.lock().await;
    let Some(entry) = cache.get(&tab_id) else {
        return Ok(Vec::new());
    };
    if start >= entry.rows.len() {
        return Ok(Vec::new());
    }
    let end = (start + count.min(2000)).min(entry.rows.len());
    Ok(entry.rows[start..end].to_vec())
}

// Grid writes need a complete original key. Matching every displayed value
// instead can affect multiple identical rows on a table without a key.
fn validate_grid_keys(changes: &BatchChangeSet, columns: &[crate::model::ColumnInfo]) -> Result<(), String> {
    let keys: Vec<_> = columns.iter().filter(|c| c.is_primary_key).collect();
    let locators = changes.updates.iter().map(|u| &u.pk_values).chain(changes.deletes.iter());
    for locator in locators {
        if keys.is_empty() || locator.len() != keys.len()
            || keys.iter().any(|key| !locator.iter().any(|(name, val)| {
                name == &key.name && !matches!(val, CellValue::Null)
            }))
        {
            return Err("缺少完整的非空主键，无法唯一定位记录".into());
        }
    }
    Ok(())
}

#[tauri::command]
fn preview_batch_sql(db_kind: DbKind, changes: BatchChangeSet) -> Result<CompiledBatchPlan, String> {
    validate_grid_keys(&changes, &changes.columns)?;
    compile_batch_plan(db_kind, &changes, DEFAULT_BATCH_CHUNK_SIZE).map_err(|e| e.to_string())
}

#[tauri::command]
async fn apply_table_batch(
    tab_id: String,
    cfg: ConnectionConfig,
    database: String,
    changes: BatchChangeSet,
    deleted_row_indices: Vec<usize>,
    dirty_cells_list: Vec<(usize, usize, CellValue)>,
    force_overwrite: Option<bool>,
    backend: State<'_, Arc<AppBackendState>>,
) -> Result<BatchApplyResponse, String> {
    let force = force_overwrite.unwrap_or(false);
    workspace::authorize(&cfg, &format!("{} / {}：更新 {}，删除 {}，新增 {}",database,changes.table,changes.updates.len(),changes.deletes.len(),changes.inserts.len())).await?;
    let mut checks = Vec::new();
    let page_id;
    // Build exact inverse rollback SQL + structured row diff snapshots from cached untouched original rows BEFORE committing!
    let (rollback_sql, diff_columns, diff_pk_col, diff_rows) = {
        let cache = backend.tab_cache.lock().await;
        let entry = cache.get(&tab_id).ok_or("表已关闭，请重新加载")?;
        page_id = entry.page_id;
        if entry.origin != (cfg.id.clone(), database.clone(), changes.schema.clone(), changes.table.clone())
            || entry.detail.columns.iter().map(|c| &c.name).ne(changes.columns.iter().map(|c| &c.name)) {
            return Err("表或字段已变化，请刷新后核对".into());
        }
        if !changes.updates.is_empty() || !changes.deletes.is_empty() {
            validate_grid_keys(&changes, &entry.detail.columns)?;
            checks = guarded::checks(cfg.kind, &changes, entry, &dirty_cells_list, &deleted_row_indices)
                .map_err(|e|e.to_string())?;
        }
        if let Some(entry) = cache.get(&tab_id) {
            let cols = &entry.detail.columns;
            let pk_indices: Vec<usize> = cols
                .iter()
                .enumerate()
                .filter(|(_, c)| c.is_primary_key)
                .map(|(i, _)| i)
                .collect();
            let locator: Vec<usize> = if !pk_indices.is_empty() {
                pk_indices.clone()
            } else {
                (0..cols.len()).collect()
            };
            let diff_columns: Vec<String> = cols.iter().map(|c| c.name.clone()).collect();
            let diff_pk_col = if pk_indices.is_empty() {
                cols.first().map(|c| c.name.clone()).unwrap_or_else(|| "id".to_string())
            } else {
                pk_indices
                    .iter()
                    .filter_map(|&i| cols.get(i).map(|c| c.name.clone()))
                    .collect::<Vec<_>>()
                    .join(", ")
            };

            let del_set: std::collections::BTreeSet<usize> = deleted_row_indices.iter().copied().collect();
            let dirty_map: BTreeMap<(usize, usize), CellValue> = dirty_cells_list
                .iter()
                .map(|(r, c, v)| ((*r, *c), v.clone()))
                .collect();

            let mut by_row: BTreeMap<usize, BTreeMap<String, CellValue>> = BTreeMap::new();
            let mut changed_cols_by_row: BTreeMap<usize, Vec<String>> = BTreeMap::new();
            for ((r, c), _) in &dirty_map {
                if del_set.contains(r) {
                    continue;
                }
                if let Some(col) = cols.get(*c) {
                    let old_v = entry
                        .rows
                        .get(*r)
                        .and_then(|row| row.get(*c))
                        .cloned()
                        .unwrap_or(CellValue::Null);
                    by_row.entry(*r).or_default().insert(col.name.clone(), old_v);
                    changed_cols_by_row.entry(*r).or_default().push(col.name.clone());
                }
            }

            let mut diff_rows: Vec<RollbackRowDiff> = Vec::new();
            const MAX_DIFF_ROWS: usize = 500;

            let format_pk_str = |row_vals: &[CellValue], row_idx_opt: Option<usize>| -> String {
                let idxs = if pk_indices.is_empty() {
                    if cols.is_empty() { vec![] } else { vec![0] }
                } else {
                    pk_indices.clone()
                };
                let parts: Vec<String> = idxs
                    .iter()
                    .map(|&ci| {
                        let v = row_idx_opt
                            .and_then(|r| dirty_map.get(&(r, ci)))
                            .or_else(|| row_vals.get(ci))
                            .map(|c| c.as_display().to_string())
                            .unwrap_or_else(|| "NULL".to_string());
                        if idxs.len() > 1 {
                            format!("{}={}", cols[ci].name, v)
                        } else {
                            v
                        }
                    })
                    .collect();
                if parts.is_empty() {
                    "—".to_string()
                } else {
                    parts.join(", ")
                }
            };

            let mut rb_updates: Vec<RowUpdateEntry> = Vec::new();
            for (r, old_changes) in by_row {
                if diff_rows.len() < MAX_DIFF_ROWS {
                    if let Some(orig_row) = entry.rows.get(r) {
                        let mut before_map = BTreeMap::new();
                        let mut after_map = BTreeMap::new();
                        for (ci, col) in cols.iter().enumerate() {
                            let orig_v = orig_row.get(ci).map(|v| v.as_display().to_string()).unwrap_or_else(|| "NULL".into());
                            let cur_v = dirty_map
                                .get(&(r, ci))
                                .map(|v| v.as_display().to_string())
                                .unwrap_or_else(|| orig_v.clone());
                            before_map.insert(col.name.clone(), cur_v);
                            after_map.insert(col.name.clone(), orig_v);
                        }
                        diff_rows.push(RollbackRowDiff {
                            kind: "update".to_string(),
                            pk: format_pk_str(orig_row, Some(r)),
                            before: Some(before_map),
                            after: Some(after_map),
                            changed_cols: changed_cols_by_row.remove(&r).unwrap_or_default(),
                        });
                    }
                }
                let post_pk = locator
                    .iter()
                    .filter_map(|&ci| {
                        let col = cols.get(ci)?;
                        let cur = dirty_map
                            .get(&(r, ci))
                            .cloned()
                            .or_else(|| entry.rows.get(r).and_then(|row| row.get(ci)).cloned())
                            .unwrap_or(CellValue::Null);
                        Some((col.name.clone(), cur))
                    })
                    .collect();
                rb_updates.push(RowUpdateEntry {
                    pk_values: post_pk,
                    changes: old_changes,
                });
            }

            for ins_row in &changes.inserts {
                if diff_rows.len() >= MAX_DIFF_ROWS {
                    break;
                }
                let mut before_map = BTreeMap::new();
                for (ci, col) in cols.iter().enumerate() {
                    before_map.insert(
                        col.name.clone(),
                        ins_row.get(ci).map(|v| v.as_display().to_string()).unwrap_or_else(|| "NULL".into()),
                    );
                }
                diff_rows.push(RollbackRowDiff {
                    kind: "insert".to_string(),
                    pk: format_pk_str(ins_row, None),
                    before: Some(before_map),
                    after: None,
                    changed_cols: diff_columns.clone(),
                });
            }

            let deleted_full: Vec<Vec<CellValue>> = deleted_row_indices
                .iter()
                .filter_map(|&r| entry.rows.get(r).cloned())
                .collect();
            for del_row in &deleted_full {
                if diff_rows.len() >= MAX_DIFF_ROWS {
                    break;
                }
                let mut after_map = BTreeMap::new();
                for (ci, col) in cols.iter().enumerate() {
                    after_map.insert(
                        col.name.clone(),
                        del_row.get(ci).map(|v| v.as_display().to_string()).unwrap_or_else(|| "NULL".into()),
                    );
                }
                diff_rows.push(RollbackRowDiff {
                    kind: "delete".to_string(),
                    pk: format_pk_str(del_row, None),
                    before: None,
                    after: Some(after_map),
                    changed_cols: diff_columns.clone(),
                });
            }

            let rb_sql = compile_rollback_sql(
                cfg.kind,
                &changes.schema,
                &changes.table,
                cols,
                &rb_updates,
                &deleted_full,
                &changes.inserts,
            )
            .unwrap_or_default();
            (rb_sql, diff_columns, diff_pk_col, diff_rows)
        } else {
            (Vec::new(), Vec::new(), String::new(), Vec::new())
        }
    };

    let resolved = backend.resolve_cfg(&cfg).await.map_err(|e|e.to_string())?;
    let res = if matches!(cfg.kind, DbKind::Sqlite) {
        tokio::task::spawn_blocking(move || {
            tauri::async_runtime::block_on(guarded::apply_with_options(&resolved, &database, &changes, checks, force))
        }).await.map_err(|e|e.to_string())?
    } else {
        guarded::apply_with_options(&resolved, &database, &changes, checks, force).await
    };
    let (plan, elapsed_ms, readback) = res.map_err(|e| e.to_string())?;
    let refreshed_rows = if let Some(rows) = readback {
        let mut cache = backend.tab_cache.lock().await;
        cache.get_mut(&tab_id).filter(|entry| entry.page_id == page_id)
            .and_then(|entry| guarded::patch_cache(entry, &dirty_cells_list, rows))
    } else { None };
    Ok(BatchApplyResponse {
        refreshed_rows,
        plan,
        elapsed_ms,
        rollback_sql,
        diff_columns,
        diff_pk_col,
        diff_rows,
    })
}

#[tauri::command]
async fn rollback_operation(
    cfg: ConnectionConfig,
    database: String,
    statements: Vec<String>,
    backend: State<'_, Arc<AppBackendState>>,
) -> Result<String, String> {
    workspace::authorize(&cfg, "回滚历史操作").await?;
    let stmt_count = statements.len();
    let res: anyhow::Result<String> = match cfg.kind {
        DbKind::Sqlite => {
            let path = cfg.file_path.clone();
            tokio::task::spawn_blocking(move || {
                let c = SqliteConn::open(&path)?;
                c.execute_single("BEGIN IMMEDIATE;")?;
                for s in &statements {
                    if let Err(e) = c.execute_single(s) {
                        let _ = c.execute_single("ROLLBACK;");
                        return Err(e);
                    }
                }
                c.execute_single("COMMIT;")?;
                Ok(format!("已成功回滚 {} 条 SQL（单事务原子恢复）", stmt_count))
            })
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("{}", e)))
        }
        // Use a dedicated connection (with SSH resolution) and explicit ROLLBACK on any error
        // so a failed rollback NEVER poisons the shared connection pool with 25P02 aborted state!
        DbKind::Postgres => async {
            let resolved = backend.resolve_cfg(&cfg).await?;
            let sess = PgSession::connect(&resolved, Some(&database)).await?;
            sess.execute_single("BEGIN;").await?;
            for s in &statements {
                if let Err(e) = sess.execute_single(s).await {
                    let _ = sess.execute_single("ROLLBACK;").await;
                    return Err(e);
                }
            }
            sess.execute_single("COMMIT;").await?;
            Ok(format!("已成功回滚 {} 条 SQL（单事务原子恢复）", stmt_count))
        }
        .await,
        DbKind::MySql => async {
            let resolved = backend.resolve_cfg(&cfg).await?;
            let mut sess = MySqlSession::connect(&resolved, Some(&database)).await?;
            sess.execute_single("START TRANSACTION;").await?;
            for s in &statements {
                if let Err(e) = sess.execute_single(s).await {
                    let _ = sess.execute_single("ROLLBACK;").await;
                    return Err(e);
                }
            }
            sess.execute_single("COMMIT;").await?;
            Ok(format!("已成功回滚 {} 条 SQL（单事务原子恢复）", stmt_count))
        }
        .await,
        DbKind::Redis => Err(anyhow::anyhow!("Redis 暂不支持 SQL 事务回滚")),
    };
    res.map_err(|e| e.to_string())
}

#[tauri::command]
async fn execute_sql_script(
    cfg: ConnectionConfig,
    database: String,
    sql: String,
    backend: State<'_, Arc<AppBackendState>>,
) -> Result<Vec<QueryResultSet>, String> {
    workspace::authorize(&cfg, "执行 SQL（包括文件脚本）").await?;
    let res = match cfg.kind {
        DbKind::Sqlite => {
            let path = cfg.file_path.clone();
            tokio::task::spawn_blocking(move || {
                let c = SqliteConn::open(&path)?;
                c.execute_script(&sql)
            })
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("{}", e)))
        }
        DbKind::Postgres => async {
            let (sess, _) = backend.get_pg(&cfg, Some(&database)).await?;
            sess.execute_script(&sql).await
        }.await,
        DbKind::MySql => async {
            let (arc, _) = backend.get_mysql(&cfg, Some(&database)).await?;
            let mut sess = arc.lock().await;
            sess.execute_script(&sql).await
        }.await,
        DbKind::Redis => Err(anyhow::anyhow!("Redis 请使用 Redis 控制台")),
    };
    res.map_err(|e| e.to_string())
}

#[tauri::command]
async fn execute_ddl(
    cfg: ConnectionConfig,
    database: String,
    sql: String,
    backend: State<'_, Arc<AppBackendState>>,
) -> Result<String, String> {
    workspace::authorize(&cfg, "修改表结构").await?;
    let res: anyhow::Result<String> = match cfg.kind {
        DbKind::Sqlite => {
            let path = cfg.file_path.clone();
            tokio::task::spawn_blocking(move || {
                let c = SqliteConn::open(&path)?;
                let rs = c.execute_script(&sql)?;
                Ok(format!("DDL 执行成功 ({} 条语句)", rs.len()))
            })
            .await
            .unwrap_or_else(|e| Err(anyhow::anyhow!("{}", e)))
        }
        DbKind::Postgres => async {
            let (sess, _) = backend.get_pg(&cfg, Some(&database)).await?;
            let rs = sess.execute_script(&sql).await?;
            Ok(format!("DDL 执行成功 ({} 条语句)", rs.len()))
        }
        .await,
        DbKind::MySql => async {
            let (sess_arc, _) = backend.get_mysql(&cfg, Some(&database)).await?;
            let mut sess = sess_arc.lock().await;
            let rs = sess.execute_script(&sql).await?;
            Ok(format!("DDL 执行成功 ({} 条语句)", rs.len()))
        }
        .await,
        DbKind::Redis => Err(anyhow::anyhow!("Redis 不支持 DDL")),
    };
    res.map_err(|e| e.to_string())
}

#[tauri::command]
async fn export_table_wizard(
    args: ExportWizardArgs,
    backend: State<'_, Arc<AppBackendState>>,
) -> Result<Option<String>, String> {
    let fmt = match args.format.as_str() {
        "xlsx" => ExportFormat::Xlsx,
        "csv" => ExportFormat::Csv,
        "json" => ExportFormat::Json,
        _ => ExportFormat::SqlInsert,
    };
    let include_headers = args.header_mode != "none";
    let hmode = match args.header_mode.as_str() {
        "comment" => ExportHeaderMode::CommentOrName,
        "both" => ExportHeaderMode::NameAndComment,
        _ => ExportHeaderMode::ColumnName,
    };
    let ext = fmt.ext();
    let default_name = format!("{}.{}", args.table, ext);
    let label = fmt.label().to_string();
    let ext_owned = ext.to_string();
    let Some(save_path) = tokio::task::spawn_blocking(move || {
        rfd::FileDialog::new()
            .set_file_name(&default_name)
            .add_filter(&label, &[ext_owned.as_str()])
            .save_file()
    })
    .await
    .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };

    let (cols, rows_to_export) = {
        let cache = backend.tab_cache.lock().await;
        let entry = cache
            .get(&args.tab_id)
            .ok_or_else(|| "当前表尚未加载数据".to_string())?;
        let cols = entry.detail.columns.clone();
        let total = entry.rows.len();
        let indices: Vec<usize> = match &args.row_indices {
            Some(list) => list.clone(),
            None => (0..(total + args.inserted_rows.len())).collect(),
        };
        let mut out_rows = Vec::with_capacity(indices.len());
        for r in indices {
            let mut row = if r < total {
                let mut row = entry.rows[r].clone();
                for (ci, slot) in row.iter_mut().enumerate() {
                    let key = format!("{}:{}", r, ci);
                    if let Some(ov) = args.dirty_overlay.get(&key) {
                        *slot = ov.clone();
                    }
                }
                row
            } else {
                let ins_idx = r - total;
                let Some(ins) = args.inserted_rows.get(ins_idx) else {
                    continue;
                };
                ins.clone()
            };
            if !args.include_null_as_empty && matches!(fmt, ExportFormat::Csv | ExportFormat::Xlsx) {
                for slot in &mut row {
                    if matches!(slot, CellValue::Null) {
                        *slot = CellValue::Text("NULL".to_string());
                    }
                }
            }
            out_rows.push(row);
        }
        (cols, out_rows)
    };

    let opts = ExportOptions {
        format: fmt,
        include_headers,
        header_mode: hmode,
        csv_delimiter: args.csv_delimiter.as_bytes().first().copied().unwrap_or(b','),
        json_pretty: args.json_pretty,
        sheet_name: args.table.clone(),
    };

    let (rc, cc) = export_with_options(
        args.db_kind,
        &args.schema,
        &args.table,
        &cols,
        &args.col_indices,
        &rows_to_export,
        &opts,
        &save_path,
    )
    .map_err(|e| e.to_string())?;

    if matches!(fmt, ExportFormat::Csv) && !args.csv_bom {
        if let Ok(bytes) = std::fs::read(&save_path) {
            if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
                let _ = std::fs::write(&save_path, &bytes[3..]);
            }
        }
    }

    Ok(Some(format!(
        "导出成功：{} 行 × {} 列 ({}) → {}",
        rc,
        cc,
        fmt.label(),
        save_path.display()
    )))
}

#[tauri::command]
async fn export_sql_result(
    db_kind: DbKind,
    format: String,
    result_set: QueryResultSet,
) -> Result<Option<String>, String> {
    let fmt = match format.as_str() {
        "xlsx" => ExportFormat::Xlsx,
        "csv" => ExportFormat::Csv,
        "json" => ExportFormat::Json,
        _ => ExportFormat::SqlInsert,
    };
    let ext = fmt.ext();
    let default_name = format!("query_result.{}", ext);
    let label = fmt.label().to_string();
    let ext_owned = ext.to_string();
    let Some(save_path) = tokio::task::spawn_blocking(move || {
        rfd::FileDialog::new()
            .set_file_name(&default_name)
            .add_filter(&label, &[ext_owned.as_str()])
            .save_file()
    })
    .await
    .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    let col_indices: Vec<usize> = (0..result_set.columns.len()).collect();
    let mut opts = ExportOptions::default();
    opts.format = fmt;
    let (rc, cc) = export_with_options(
        db_kind,
        "public",
        "query_result",
        &result_set.columns,
        &col_indices,
        &result_set.rows,
        &opts,
        &save_path,
    )
    .map_err(|e| e.to_string())?;
    Ok(Some(format!(
        "已导出查询结果 {} 行 × {} 列 → {}",
        rc,
        cc,
        save_path.display()
    )))
}

#[tauri::command]
async fn import_table_file(columns: Vec<crate::model::ColumnInfo>) -> Result<Option<Vec<Vec<CellValue>>>, String> {
    let Some(path) = tokio::task::spawn_blocking(|| {
        rfd::FileDialog::new()
            .add_filter("CSV / JSON", &["csv", "json"])
            .pick_file()
    })
    .await
    .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let rows = if ext == "json" {
        import_from_json(&path, &columns).map_err(|e| e.to_string())?
    } else {
        import_from_csv(&path, &columns).map_err(|e| e.to_string())?
    };
    Ok(Some(rows))
}

#[tauri::command]
async fn dump_table_sql(
    cfg: ConnectionConfig,
    database: String,
    schema: String,
    table: String,
    with_data: bool,
    backend: State<'_, Arc<AppBackendState>>,
) -> Result<Option<String>, String> {
    let default_name = format!(
        "{}_{}.sql",
        table,
        if with_data { "full" } else { "schema" }
    );
    let Some(save_path) = tokio::task::spawn_blocking(move || {
        rfd::FileDialog::new()
            .set_file_name(&default_name)
            .add_filter("SQL File", &["sql"])
            .save_file()
    })
    .await
    .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };

    let kind = cfg.kind;
    let (detail, rows) = match kind {
        DbKind::Sqlite => {
            let path = cfg.file_path.clone();
            let tbl = table.clone();
            tokio::task::spawn_blocking(move || {
                let c = SqliteConn::open(&path)?;
                let detail = c.table_schema(&tbl)?;
                let rows = if with_data {
                    let (_, rs, _) = c.fetch_table_page(&tbl, &[], "", "", SearchMode::Fuzzy, None, false, 1, 100_000)?;
                    rs.rows
                } else {
                    Vec::new()
                };
                Ok::<_, anyhow::Error>((detail, rows))
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?
        }
        DbKind::Postgres => {
            let (sess, _) = backend.get_pg(&cfg, Some(&database)).await.map_err(|e| e.to_string())?;
            let detail = sess.table_schema(&schema, &table).await.map_err(|e| e.to_string())?;
            let rows = if with_data {
                let (_, rs, _) = sess
                    .fetch_table_page(&schema, &table, &[], "", "", SearchMode::Fuzzy, None, false, 1, 100_000)
                    .await
                    .map_err(|e| e.to_string())?;
                rs.rows
            } else {
                Vec::new()
            };
            (detail, rows)
        }
        DbKind::MySql => {
            let (sess_arc, _) = backend.get_mysql(&cfg, Some(&database)).await.map_err(|e| e.to_string())?;
            let mut sess = sess_arc.lock().await;
            let detail = sess.table_schema(&database, &table).await.map_err(|e| e.to_string())?;
            let rows = if with_data {
                let (_, rs, _) = sess
                    .fetch_table_page(&database, &table, &[], "", "", SearchMode::Fuzzy, None, false, 1, 100_000)
                    .await
                    .map_err(|e| e.to_string())?;
                rs.rows
            } else {
                Vec::new()
            };
            (detail, rows)
        }
        DbKind::Redis => return Err("Redis 不支持 SQL 转储".into()),
    };

    let mut out = String::new();
    out.push_str(&format!("-- RowCraft SQL Dump: {}.{}\n", schema, table));
    out.push_str(&format!("-- Database: {} ({})\n\n", database, kind.label()));
    if !detail.ddl.trim().is_empty() {
        out.push_str(detail.ddl.trim());
        if !detail.ddl.trim().ends_with(';') {
            out.push(';');
        }
        out.push_str("\n\n");
    }
    let row_cnt = rows.len();
    if with_data && !rows.is_empty() {
        let tbl_ref = format_table_ref(&schema, &table, kind);
        let col_names: Vec<String> = detail
            .columns
            .iter()
            .map(|c| quote_ident(&c.name, kind))
            .collect();
        let cols_sql = col_names.join(", ");
        for chunk in rows.chunks(200) {
            out.push_str(&format!("INSERT INTO {} ({}) VALUES\n", tbl_ref, cols_sql));
            let tuples: Vec<String> = chunk
                .iter()
                .map(|row| {
                    let vals: Vec<String> = row
                        .iter()
                        .map(|v| match v {
                            CellValue::Null => "NULL".to_string(),
                            CellValue::Text(s) => format!("'{}'", s.replace('\'', "''")),
                            CellValue::Bytes(hex) => {
                                crate::engine::batch_writer::format_sql_literal(
                                    &CellValue::Bytes(hex.clone()),
                                    None,
                                    kind,
                                )
                            }
                        })
                        .collect();
                    format!("  ({})", vals.join(", "))
                })
                .collect();
            out.push_str(&tuples.join(",\n"));
            out.push_str(";\n");
        }
    }
    std::fs::write(&save_path, out).map_err(|e| e.to_string())?;
    Ok(Some(format!(
        "已转储 {}（{}）→ {}",
        table,
        if with_data {
            format!("结构 + {} 行数据", row_cnt)
        } else {
            "仅表结构".to_string()
        },
        save_path.display()
    )))
}

#[tauri::command]
async fn run_sql_file_dialog(
    cfg: ConnectionConfig,
    database: String,
    backend: State<'_, Arc<AppBackendState>>,
) -> Result<Option<String>, String> {
    let Some(path) = tokio::task::spawn_blocking(|| {
        rfd::FileDialog::new()
            .add_filter("SQL Script", &["sql"])
            .pick_file()
    })
    .await
    .map_err(|e| e.to_string())?
    else {
        return Ok(None);
    };
    let sql = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
    let started = std::time::Instant::now();
    let sets = execute_sql_script(cfg, database, sql, backend).await?;
    Ok(Some(format!(
        "已执行 {}（{} 条语句，耗时 {} ms）",
        path.file_name()
            .map(|x| x.to_string_lossy().to_string())
            .unwrap_or_default(),
        sets.len(),
        started.elapsed().as_millis()
    )))
}

#[tauri::command]
async fn redis_scan_keys(
    cfg: ConnectionConfig,
    db_index: i64,
    pattern: String,
    limit: usize,
    backend: State<'_, Arc<AppBackendState>>,
) -> Result<Vec<RedisKeyInfo>, String> {
    let (sess_arc, reused) = backend.get_redis(&cfg, Some(db_index)).await.map_err(|e| e.to_string())?;
    let first = {
        let mut sess = sess_arc.lock().await;
        sess.scan_keys(&pattern, limit).await
    };
    match first {
        Ok(v) => Ok(v),
        Err(e) if reused && looks_like_conn_drop(&e) => {
            backend.evict_redis(&cfg, Some(db_index)).await;
            let (fresh_arc, _) = backend.get_redis(&cfg, Some(db_index)).await.map_err(|e| e.to_string())?;
            let mut fresh = fresh_arc.lock().await;
            fresh.scan_keys(&pattern, limit).await.map_err(|e| e.to_string())
        }
        Err(e) => Err(e.to_string()),
    }
}

#[tauri::command]
async fn redis_get_key(
    cfg: ConnectionConfig,
    db_index: i64,
    key: String,
    backend: State<'_, Arc<AppBackendState>>,
) -> Result<RedisKeyDetail, String> {
    let (sess_arc, reused) = backend.get_redis(&cfg, Some(db_index)).await.map_err(|e| e.to_string())?;
    let first = {
        let mut sess = sess_arc.lock().await;
        sess.get_key_detail(&key).await
    };
    match first {
        Ok(v) => Ok(v),
        Err(e) if reused && looks_like_conn_drop(&e) => {
            backend.evict_redis(&cfg, Some(db_index)).await;
            let (fresh_arc, _) = backend.get_redis(&cfg, Some(db_index)).await.map_err(|e| e.to_string())?;
            let mut fresh = fresh_arc.lock().await;
            fresh.get_key_detail(&key).await.map_err(|e| e.to_string())
        }
        Err(e) => Err(e.to_string()),
    }
}

#[tauri::command]
async fn redis_apply_batch(
    cfg: ConnectionConfig,
    db_index: i64,
    ops: Vec<RedisBatchOp>,
    backend: State<'_, Arc<AppBackendState>>,
) -> Result<(usize, u128), String> {
    workspace::authorize(&cfg, "Redis 批量修改").await?;
    let (sess_arc, _) = backend.get_redis(&cfg, Some(db_index)).await.map_err(|e| e.to_string())?;
    let mut sess = sess_arc.lock().await;
    sess.apply_batch_pipeline(&ops).await.map_err(|e| e.to_string())
}

#[tauri::command]
async fn redis_cli_command(
    cfg: ConnectionConfig,
    db_index: i64,
    command: String,
    backend: State<'_, Arc<AppBackendState>>,
) -> Result<(String, u128), String> {
    workspace::authorize(&cfg, "执行 Redis 命令").await?;
    let (arc, _) = backend.get_redis(&cfg, Some(db_index)).await.map_err(|e|e.to_string())?;
    let mut sess = arc.lock().await;
    sess.run_cli_command(&command).await.map_err(|e|e.to_string())
}

#[tauri::command]
async fn redis_server_info(
    cfg: ConnectionConfig,
    db_index: i64,
    backend: State<'_, Arc<AppBackendState>>,
) -> Result<String, String> {
    let (sess_arc, reused) = backend.get_redis(&cfg, Some(db_index)).await.map_err(|e| e.to_string())?;
    let first = {
        let mut sess = sess_arc.lock().await;
        sess.server_info().await
    };
    match first {
        Ok(v) => Ok(v),
        Err(e) if reused && looks_like_conn_drop(&e) => {
            backend.evict_redis(&cfg, Some(db_index)).await;
            let (fresh_arc, _) = backend.get_redis(&cfg, Some(db_index)).await.map_err(|e| e.to_string())?;
            let mut fresh = fresh_arc.lock().await;
            fresh.server_info().await.map_err(|e| e.to_string())
        }
        Err(e) => Err(e.to_string()),
    }
}

/// Decode the largest uncompressed 32-bpp DIB frame from `icons/icon.ico` into top-down RGBA bytes
/// so the Tauri window titlebar and taskbar always render our crisp RowCraft icon!
fn load_window_icon() -> Option<tauri::image::Image<'static>> {
    let ico: &[u8] = include_bytes!("../icons/icon.ico");
    if ico.len() < 6 {
        return None;
    }
    let count = u16::from_le_bytes([ico[4], ico[5]]) as usize;
    let mut best: Option<(u32, usize, usize)> = None;
    for i in 0..count {
        let e = 6 + i * 16;
        if e + 16 > ico.len() {
            break;
        }
        let w = if ico[e] == 0 { 256 } else { ico[e] as u32 };
        let size = u32::from_le_bytes([ico[e + 8], ico[e + 9], ico[e + 10], ico[e + 11]]) as usize;
        let off = u32::from_le_bytes([ico[e + 12], ico[e + 13], ico[e + 14], ico[e + 15]]) as usize;
        if off + size <= ico.len() {
            if best.map(|(bw, _, _)| w > bw).unwrap_or(true) {
                best = Some((w, off, size));
            }
        }
    }
    let (_, off, size) = best?;
    let dib = &ico[off..off + size];
    if dib.len() < 40 {
        return None;
    }
    let hdr_sz = u32::from_le_bytes([dib[0], dib[1], dib[2], dib[3]]) as usize;
    let w = i32::from_le_bytes([dib[4], dib[5], dib[6], dib[7]]).unsigned_abs();
    let h_double = i32::from_le_bytes([dib[8], dib[9], dib[10], dib[11]]).unsigned_abs();
    let h = h_double / 2;
    let bpp = u16::from_le_bytes([dib[14], dib[15]]);
    if bpp != 32 || w == 0 || h == 0 {
        return None;
    }
    let pixel_bytes = (w as usize) * (h as usize) * 4;
    if hdr_sz + pixel_bytes > dib.len() {
        return None;
    }
    let src = &dib[hdr_sz..hdr_sz + pixel_bytes];
    let mut rgba = vec![0u8; pixel_bytes];
    // ICO DIB is stored bottom-up in BGRA order -> flip to top-down RGBA!
    let stride = (w as usize) * 4;
    for y in 0..(h as usize) {
        let src_row = (h as usize - 1 - y) * stride;
        let dst_row = y * stride;
        for x in 0..(w as usize) {
            let s = src_row + x * 4;
            let d = dst_row + x * 4;
            rgba[d] = src[s + 2];     // R
            rgba[d + 1] = src[s + 1]; // G
            rgba[d + 2] = src[s];     // B
            rgba[d + 3] = src[s + 3]; // A
        }
    }
    Some(tauri::image::Image::new_owned(rgba, w, h))
}

/// Prepare an isolated per-process WebView2 user-data directory so multiple instances (or mixed
/// Explorer/Admin launches) NEVER hit Windows WebView2 `0x800700AA` ("请求的资源在使用中") crash!
fn prepare_webview_data_dir() -> std::path::PathBuf {
    // Isolated workspaces must not touch the WebView profiles of running desktop instances.
    if std::env::var_os("ROWCRAFT_CONFIG_DIR").is_some_and(|dir| !dir.is_empty()) {
        return model::storage::config_dir().join(format!("wv_{}", std::process::id()));
    }
    let base = dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("RowCraft");
    let _ = std::fs::create_dir_all(&base);
    // Opportunistically clean up stale directories left by exited instances (locked live dirs are skipped)
    if let Ok(entries) = std::fs::read_dir(&base) {
        for ent in entries.flatten() {
            let p = ent.path();
            if p.is_dir() {
                if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                    if name.starts_with("wv_") {
                        let _ = std::fs::remove_dir_all(&p);
                    }
                }
            }
        }
    }
    base.join(format!("wv_{}", std::process::id()))
}

fn main() {
    #[cfg(windows)]
    webview2_embedded::ensure_loaded();

    // Auto-create ~/.rowcraft/config.json on first startup if missing
    let _ = load_state();

    let backend = Arc::new(AppBackendState::new());
    tauri::Builder::default()
        .manage(backend)
        .setup(|app| {
            let wv_dir = prepare_webview_data_dir();
            let mut builder = tauri::WebviewWindowBuilder::new(
                app,
                "main",
                tauri::WebviewUrl::App("index.html".into()),
            )
            .title("RowCraft")
            .inner_size(1440.0, 860.0)
            .min_inner_size(980.0, 620.0)
            .center()
            .resizable(true)
            .data_directory(wv_dir);
            if let Some(icon) = load_window_icon() {
                builder = builder.icon(icon)?;
            }
            builder.build()?;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            load_workspace, update_workspace,
            load_app_state,
            save_app_state,
            parse_connection_uri,
            pick_sqlite_file,
            pick_ssh_key_file,
            pick_tls_ca_file,
            format_sql_text,
            close_connection,
            close_table_tab,
            test_connection,
            connect_and_load_databases,
            load_tables,
            load_table_schema,
            fetch_table_page,
            get_table_rows_slice,
            preview_batch_sql,
            apply_table_batch,
            rollback_operation,
            execute_sql_script,
            execute_ddl,
            export_table_wizard,
            export_sql_result,
            import_table_file,
            dump_table_sql,
            run_sql_file_dialog,
            redis_scan_keys,
            redis_get_key,
            redis_apply_batch,
            redis_cli_command,
            redis_server_info,
        ])
        .run(tauri::generate_context!())
        .expect("error while running RowCraft");
}

#[cfg(test)]
mod ipc_contract_tests {
    use super::*;
    use crate::model::{CellHAlign, FilterOperator, RedisValue};

    #[test]
    fn grid_requires_complete_original_key_but_allows_inserts() {
        let mut batch = BatchChangeSet {
            schema: String::new(), table: "t".into(), columns: vec![],
            inserts: vec![vec![CellValue::Null]], updates: vec![], deletes: vec![],
        };
        assert!(validate_grid_keys(&batch, &[]).is_ok());
        let key = |name: &str| crate::model::ColumnInfo {
            name: name.into(), data_type: "int".into(), nullable: false, default_value: None,
            is_primary_key: true, is_auto_increment: false, comment: String::new(),
        };
        let cols = [key("a"), key("b")];
        batch.deletes.push(vec![("a".into(), CellValue::Text("1".into()))]);
        assert!(validate_grid_keys(&batch, &[]).is_err());
        assert!(validate_grid_keys(&batch, &cols).is_err());
        batch.deletes[0].push(("b".into(), CellValue::Null));
        assert!(validate_grid_keys(&batch, &cols).is_err());
        batch.deletes[0][1].1 = CellValue::Text("2".into());
        assert!(validate_grid_keys(&batch, &cols).is_ok());
        batch.updates.push(RowUpdateEntry { pk_values: vec![], changes: BTreeMap::new() });
        assert!(validate_grid_keys(&batch, &cols).is_err());
    }

    #[test]
    fn test_fetch_table_page_all_24_operators_and_search_chip_schema() {
        let all_ops = [
            "Smart", "Eq", "Ne", "Lt", "Le", "Gt", "Ge",
            "Contains", "ContainsCI", "NotContains", "NotContainsCI",
            "StartsWith", "NotStartsWith", "EndsWith", "NotEndsWith",
            "IsNull", "IsNotNull", "IsEmpty", "IsNotEmpty",
            "Between", "NotBetween", "InList", "NotInList", "Custom",
        ];
        let chips_json: Vec<serde_json::Value> = all_ops
            .iter()
            .map(|op| {
                serde_json::json!({
                    "field": "all",
                    "field_label": "全部字段",
                    "op": op,
                    "keyword": "paid"
                })
            })
            .collect();

        let payload = serde_json::json!({
            "tab_id": "t-1",
            "cfg": ConnectionConfig::new_template(DbKind::Postgres),
            "database": "demo_shop",
            "schema": "public",
            "table": "orders",
            "chips": chips_json,
            "live_field": "all",
            "live_keyword": "paid",
            "mode": "Fuzzy",
            "sort_col": "id",
            "sort_desc": true,
            "page": 1,
            "page_size": 500,
            "refresh_schema": false
        });
        let args: FetchTablePageArgs =
            serde_json::from_value(payload).expect("FetchTablePageArgs must deserialize TS payload");
        assert_eq!(args.chips.len(), FilterOperator::ALL.len());
        assert_eq!(args.chips[0].field_label, "全部字段");
        assert_eq!(args.chips[0].keyword, "paid");
    }

    #[test]
    fn test_export_wizard_and_batch_and_redis_and_align_schemas() {
        let exp: ExportWizardArgs = serde_json::from_value(serde_json::json!({
            "tab_id": "t-1",
            "db_kind": "Postgres",
            "schema": "public",
            "table": "users",
            "format": "xlsx",
            "header_mode": "both",
            "col_indices": [0, 1],
            "row_indices": null,
            "dirty_overlay": { "0:1": { "Text": "24" } },
            "inserted_rows": [[ "Null", { "Text": "new" } ]],
            "csv_delimiter": ",",
            "csv_bom": true,
            "json_pretty": true,
            "include_null_as_empty": false
        }))
        .expect("ExportWizardArgs must deserialize TS payload");
        assert_eq!(exp.inserted_rows.len(), 1);
        assert!(!exp.include_null_as_empty);

        let rv: RedisValue = serde_json::from_value(serde_json::json!({ "Unknown": "raw" }))
            .expect("RedisValue::Unknown must match TS");
        assert!(matches!(rv, RedisValue::Unknown(_)));

        for al in ["Auto", "Left", "Center", "Right"] {
            let parsed: CellHAlign = serde_json::from_value(serde_json::json!(al)).unwrap();
            let _ = parsed.label();
        }
    }
}
