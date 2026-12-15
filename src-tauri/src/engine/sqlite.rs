use crate::engine::batch_writer::{compile_batch_plan, format_table_ref, DEFAULT_BATCH_CHUNK_SIZE};
use crate::engine::smart_search::{build_smart_where, escape_sql_str, quote_ident};
use crate::engine::sql_tools::split_sql_statements;
use crate::model::{
    BatchChangeSet, CellValue, ColumnInfo, CompiledBatchPlan, DbKind, ForeignKeyInfo, IndexInfo,
    QueryResultSet, SearchChip, SearchMode, TableMeta, TableSchemaDetail,
};
use anyhow::{anyhow, bail, Result};
use libloading::{Library, Symbol};
use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_double, c_int, c_void};
use std::path::Path;
use std::sync::OnceLock;
use std::time::Instant;

const SQLITE_OK: c_int = 0;
const SQLITE_ROW: c_int = 100;
const SQLITE_DONE: c_int = 101;
const SQLITE_OPEN_READWRITE: c_int = 0x0000_0002;
const SQLITE_OPEN_CREATE: c_int = 0x0000_0004;
const SQLITE_OPEN_FULLMUTEX: c_int = 0x0001_0000;

const SQLITE_INTEGER: c_int = 1;
const SQLITE_FLOAT: c_int = 2;
const SQLITE_TEXT: c_int = 3;
const SQLITE_BLOB: c_int = 4;
const SQLITE_NULL: c_int = 5;

#[repr(C)]
struct Sqlite3Raw {
    _private: [u8; 0],
}

#[repr(C)]
struct Sqlite3StmtRaw {
    _private: [u8; 0],
}

struct SqliteApi {
    _lib: Library,
    open_v2: unsafe extern "C" fn(*const c_char, *mut *mut Sqlite3Raw, c_int, *const c_char) -> c_int,
    close_v2: unsafe extern "C" fn(*mut Sqlite3Raw) -> c_int,
    prepare_v2: unsafe extern "C" fn(
        *mut Sqlite3Raw,
        *const c_char,
        c_int,
        *mut *mut Sqlite3StmtRaw,
        *mut *const c_char,
    ) -> c_int,
    step: unsafe extern "C" fn(*mut Sqlite3StmtRaw) -> c_int,
    finalize: unsafe extern "C" fn(*mut Sqlite3StmtRaw) -> c_int,
    column_count: unsafe extern "C" fn(*mut Sqlite3StmtRaw) -> c_int,
    column_name: unsafe extern "C" fn(*mut Sqlite3StmtRaw, c_int) -> *const c_char,
    column_decltype: unsafe extern "C" fn(*mut Sqlite3StmtRaw, c_int) -> *const c_char,
    column_type: unsafe extern "C" fn(*mut Sqlite3StmtRaw, c_int) -> c_int,
    column_int64: unsafe extern "C" fn(*mut Sqlite3StmtRaw, c_int) -> i64,
    column_double: unsafe extern "C" fn(*mut Sqlite3StmtRaw, c_int) -> c_double,
    column_text: unsafe extern "C" fn(*mut Sqlite3StmtRaw, c_int) -> *const u8,
    column_blob: unsafe extern "C" fn(*mut Sqlite3StmtRaw, c_int) -> *const c_void,
    column_bytes: unsafe extern "C" fn(*mut Sqlite3StmtRaw, c_int) -> c_int,
    changes: unsafe extern "C" fn(*mut Sqlite3Raw) -> c_int,
    errmsg: unsafe extern "C" fn(*mut Sqlite3Raw) -> *const c_char,
    libversion: unsafe extern "C" fn() -> *const c_char,
    busy_timeout: unsafe extern "C" fn(*mut Sqlite3Raw, c_int) -> c_int,
}

unsafe impl Send for SqliteApi {}
unsafe impl Sync for SqliteApi {}

static SQLITE_API: OnceLock<Result<SqliteApi, String>> = OnceLock::new();

fn api() -> Result<&'static SqliteApi> {
    let res = SQLITE_API.get_or_init(|| unsafe {
        let candidates = ["sqlite3.dll", "winsqlite3.dll", "libsqlite3.so", "libsqlite3.dylib"];
        let mut loaded: Option<Library> = None;
        let mut last_err = String::new();
        for name in candidates {
            match Library::new(name) {
                Ok(lib) => {
                    loaded = Some(lib);
                    break;
                }
                Err(e) => last_err = format!("{}: {}", name, e),
            }
        }
        let lib = loaded.ok_or_else(|| format!("无法加载 SQLite 动态库 (winsqlite3.dll / sqlite3.dll): {}", last_err))?;

        macro_rules! load_sym {
            ($name:literal, $ty:ty) => {{
                let sym: Symbol<$ty> = lib
                    .get($name)
                    .map_err(|e| format!("缺少 SQLite 符号 {:?}: {}", $name, e))?;
                *sym
            }};
        }

        let open_v2 = load_sym!(b"sqlite3_open_v2\0", unsafe extern "C" fn(*const c_char, *mut *mut Sqlite3Raw, c_int, *const c_char) -> c_int);
        let close_v2 = load_sym!(b"sqlite3_close_v2\0", unsafe extern "C" fn(*mut Sqlite3Raw) -> c_int);
        let prepare_v2 = load_sym!(b"sqlite3_prepare_v2\0", unsafe extern "C" fn(*mut Sqlite3Raw, *const c_char, c_int, *mut *mut Sqlite3StmtRaw, *mut *const c_char) -> c_int);
        let step = load_sym!(b"sqlite3_step\0", unsafe extern "C" fn(*mut Sqlite3StmtRaw) -> c_int);
        let finalize = load_sym!(b"sqlite3_finalize\0", unsafe extern "C" fn(*mut Sqlite3StmtRaw) -> c_int);
        let column_count = load_sym!(b"sqlite3_column_count\0", unsafe extern "C" fn(*mut Sqlite3StmtRaw) -> c_int);
        let column_name = load_sym!(b"sqlite3_column_name\0", unsafe extern "C" fn(*mut Sqlite3StmtRaw, c_int) -> *const c_char);
        let column_decltype = load_sym!(b"sqlite3_column_decltype\0", unsafe extern "C" fn(*mut Sqlite3StmtRaw, c_int) -> *const c_char);
        let column_type = load_sym!(b"sqlite3_column_type\0", unsafe extern "C" fn(*mut Sqlite3StmtRaw, c_int) -> c_int);
        let column_int64 = load_sym!(b"sqlite3_column_int64\0", unsafe extern "C" fn(*mut Sqlite3StmtRaw, c_int) -> i64);
        let column_double = load_sym!(b"sqlite3_column_double\0", unsafe extern "C" fn(*mut Sqlite3StmtRaw, c_int) -> c_double);
        let column_text = load_sym!(b"sqlite3_column_text\0", unsafe extern "C" fn(*mut Sqlite3StmtRaw, c_int) -> *const u8);
        let column_blob = load_sym!(b"sqlite3_column_blob\0", unsafe extern "C" fn(*mut Sqlite3StmtRaw, c_int) -> *const c_void);
        let column_bytes = load_sym!(b"sqlite3_column_bytes\0", unsafe extern "C" fn(*mut Sqlite3StmtRaw, c_int) -> c_int);
        let changes = load_sym!(b"sqlite3_changes\0", unsafe extern "C" fn(*mut Sqlite3Raw) -> c_int);
        let errmsg = load_sym!(b"sqlite3_errmsg\0", unsafe extern "C" fn(*mut Sqlite3Raw) -> *const c_char);
        let libversion = load_sym!(b"sqlite3_libversion\0", unsafe extern "C" fn() -> *const c_char);
        let busy_timeout = load_sym!(b"sqlite3_busy_timeout\0", unsafe extern "C" fn(*mut Sqlite3Raw, c_int) -> c_int);

        Ok(SqliteApi {
            _lib: lib,
            open_v2,
            close_v2,
            prepare_v2,
            step,
            finalize,
            column_count,
            column_name,
            column_decltype,
            column_type,
            column_int64,
            column_double,
            column_text,
            column_blob,
            column_bytes,
            changes,
            errmsg,
            libversion,
            busy_timeout,
        })
    });

    res.as_ref().map_err(|e| anyhow!("{}", e))
}

pub struct SqliteConn {
    db: *mut Sqlite3Raw,
}

unsafe impl Send for SqliteConn {}

impl Drop for SqliteConn {
    fn drop(&mut self) {
        if !self.db.is_null() {
            if let Ok(a) = api() {
                unsafe {
                    (a.close_v2)(self.db);
                }
            }
            self.db = std::ptr::null_mut();
        }
    }
}

impl SqliteConn {
    pub fn open(path: &str) -> Result<Self> {
        let a = api()?;
        if path.trim().is_empty() {
            bail!("SQLite 文件路径不能为空");
        }
        if let Some(parent) = Path::new(path).parent() {
            if !parent.as_os_str().is_empty() && !parent.exists() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        let c_path = CString::new(path)?;
        let mut db: *mut Sqlite3Raw = std::ptr::null_mut();
        let rc = unsafe {
            (a.open_v2)(
                c_path.as_ptr(),
                &mut db,
                SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_FULLMUTEX,
                std::ptr::null(),
            )
        };
        if rc != SQLITE_OK {
            let msg = if !db.is_null() {
                let err = unsafe { CStr::from_ptr((a.errmsg)(db)).to_string_lossy().into_owned() };
                unsafe { (a.close_v2)(db) };
                err
            } else {
                format!("sqlite3_open_v2 failed with code {}", rc)
            };
            bail!("打开 SQLite 数据库失败: {}", msg);
        }
        unsafe {
            (a.busy_timeout)(db, 5000);
        }
        let conn = Self { db };
        let _ = conn.execute_single("PRAGMA foreign_keys = ON;");
        Ok(conn)
    }

    pub fn version() -> Result<String> {
        let a = api()?;
        let v = unsafe { CStr::from_ptr((a.libversion)()).to_string_lossy().into_owned() };
        Ok(v)
    }

    fn last_error(&self) -> String {
        if let Ok(a) = api() {
            unsafe { CStr::from_ptr((a.errmsg)(self.db)).to_string_lossy().into_owned() }
        } else {
            "SQLite error".to_string()
        }
    }

    pub fn execute_single(&self, sql: &str) -> Result<QueryResultSet> {
        self.execute_single_with_progress(sql, 0, |_, _| {})
    }

    pub fn execute_single_with_progress<F>(
        &self,
        sql: &str,
        target_rows: usize,
        on_progress: F,
    ) -> Result<QueryResultSet>
    where
        F: Fn(usize, usize),
    {
        let a = api()?;
        let start = Instant::now();
        let c_sql = CString::new(sql)?;
        let mut stmt: *mut Sqlite3StmtRaw = std::ptr::null_mut();
        let rc = unsafe {
            (a.prepare_v2)(
                self.db,
                c_sql.as_ptr(),
                -1,
                &mut stmt,
                std::ptr::null_mut(),
            )
        };
        if rc != SQLITE_OK {
            bail!("{}", self.last_error());
        }
        if stmt.is_null() {
            return Ok(QueryResultSet::empty_msg(
                sql.to_string(),
                "空语句".to_string(),
                start.elapsed().as_millis(),
                0,
            ));
        }

        let col_count = unsafe { (a.column_count)(stmt) };
        let mut columns = Vec::with_capacity(col_count.max(0) as usize);
        for i in 0..col_count {
            let name = unsafe {
                let p = (a.column_name)(stmt, i);
                if p.is_null() {
                    format!("col_{}", i)
                } else {
                    CStr::from_ptr(p).to_string_lossy().into_owned()
                }
            };
            let decl = unsafe {
                let p = (a.column_decltype)(stmt, i);
                if p.is_null() {
                    String::new()
                } else {
                    CStr::from_ptr(p).to_string_lossy().into_owned()
                }
            };
            columns.push(ColumnInfo {
                name,
                data_type: decl,
                nullable: true,
                default_value: None,
                is_primary_key: false,
                is_auto_increment: false,
                comment: String::new(),
            });
        }

        let mut rows = Vec::new();
        loop {
            let step_rc = unsafe { (a.step)(stmt) };
            if step_rc == SQLITE_ROW {
                let mut row = Vec::with_capacity(col_count as usize);
                for i in 0..col_count {
                    let ctype = unsafe { (a.column_type)(stmt, i) };
                    let val = match ctype {
                        SQLITE_NULL => CellValue::Null,
                        SQLITE_INTEGER => {
                            let v = unsafe { (a.column_int64)(stmt, i) };
                            CellValue::Text(v.to_string())
                        }
                        SQLITE_FLOAT => {
                            let v = unsafe { (a.column_double)(stmt, i) };
                            CellValue::Text(v.to_string())
                        }
                        SQLITE_TEXT => unsafe {
                            let p = (a.column_text)(stmt, i);
                            let n = (a.column_bytes)(stmt, i).max(0) as usize;
                            if p.is_null() {
                                CellValue::Null
                            } else {
                                let slice = std::slice::from_raw_parts(p, n);
                                CellValue::Text(String::from_utf8_lossy(slice).into_owned())
                            }
                        },
                        SQLITE_BLOB => unsafe {
                            let p = (a.column_blob)(stmt, i) as *const u8;
                            let n = (a.column_bytes)(stmt, i).max(0) as usize;
                            if p.is_null() {
                                CellValue::Null
                            } else {
                                let slice = std::slice::from_raw_parts(p, n.min(64));
                                let hex: String =
                                    slice.iter().map(|b| format!("{:02X}", b)).collect();
                                let suffix = if n > 64 {
                                    format!("... ({} bytes)", n)
                                } else {
                                    String::new()
                                };
                                CellValue::Text(format!("0x{}{}", hex, suffix))
                            }
                        },
                        _ => CellValue::Null,
                    };
                    row.push(val);
                }
                rows.push(row);
                if target_rows > 0 && rows.len() % 2_000 == 0 {
                    on_progress(rows.len(), target_rows);
                }
            } else if step_rc == SQLITE_DONE {
                break;
            } else {
                let err = self.last_error();
                unsafe { (a.finalize)(stmt) };
                bail!("{}", err);
            }
        }

        let affected = if col_count == 0 {
            unsafe { (a.changes)(self.db).max(0) as u64 }
        } else {
            rows.len() as u64
        };
        unsafe {
            (a.finalize)(stmt);
        }

        let elapsed = start.elapsed().as_millis();
        let message = if col_count > 0 {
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
            message,
            total_count: None,
        })
    }

    pub fn execute_script(&self, script: &str) -> Result<Vec<QueryResultSet>> {
        let stmts = split_sql_statements(script);
        let mut results = Vec::new();
        for s in stmts {
            results.push(self.execute_single(&s)?);
        }
        Ok(results)
    }

    pub fn list_tables(&self) -> Result<Vec<TableMeta>> {
        let rs = self.execute_single(
            "SELECT name, UPPER(type) FROM sqlite_master \
             WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%' \
             ORDER BY type, name;",
        )?;
        let mut out = Vec::with_capacity(rs.rows.len());
        for row in rs.rows {
            let name = row.first().map(|c| c.as_display().to_string()).unwrap_or_default();
            let kind = row.get(1).map(|c| c.as_display().to_string()).unwrap_or_else(|| "TABLE".into());
            let count_sql = format!("SELECT COUNT(*) FROM {};", quote_ident(&name, DbKind::Sqlite));
            let row_est = self
                .execute_single(&count_sql)
                .ok()
                .and_then(|r| r.rows.first().and_then(|x| x.first()).and_then(|c| c.as_display().parse::<i64>().ok()));
            out.push(TableMeta {
                schema: "main".to_string(),
                name,
                kind,
                row_estimate: row_est,
                engine: "SQLite".to_string(),
                comment: String::new(),
            });
        }
        Ok(out)
    }

    pub fn table_schema(&self, table: &str) -> Result<TableSchemaDetail> {
        let q = quote_ident(table, DbKind::Sqlite);
        let ddl_rs = self.execute_single(&format!(
            "SELECT sql FROM sqlite_master WHERE name = '{}' AND type IN ('table', 'view');",
            table.replace('\'', "''")
        ))?;
        let ddl = ddl_rs
            .rows
            .first()
            .and_then(|r| r.first())
            .map(|c| c.as_display().to_string())
            .unwrap_or_default();
        let has_autoinc = ddl.to_ascii_uppercase().contains("AUTOINCREMENT");

        let col_rs = self.execute_single(&format!("PRAGMA table_info({});", q))?;
        let mut columns = Vec::new();
        for r in col_rs.rows {
            let name = r.get(1).map(|c| c.as_display().to_string()).unwrap_or_default();
            let data_type = r.get(2).map(|c| c.as_display().to_string()).unwrap_or_default();
            let notnull = r.get(3).map(|c| c.as_display() == "1").unwrap_or(false);
            let default_value = r.get(4).and_then(|c| match c {
                CellValue::Null => None,
                CellValue::Text(s) => Some(s.clone()),
            });
            let pk = r.get(5).map(|c| c.as_display() != "0").unwrap_or(false);
            let is_int_pk = pk && data_type.eq_ignore_ascii_case("INTEGER");
            columns.push(ColumnInfo {
                name,
                data_type,
                nullable: !notnull && !pk,
                default_value,
                is_primary_key: pk,
                is_auto_increment: is_int_pk && (has_autoinc || true),
                comment: String::new(),
            });
        }

        let idx_rs = self.execute_single(&format!("PRAGMA index_list({});", q))?;
        let mut indexes = Vec::new();
        for r in idx_rs.rows {
            let idx_name = r.get(1).map(|c| c.as_display().to_string()).unwrap_or_default();
            let is_unique = r.get(2).map(|c| c.as_display() == "1").unwrap_or(false);
            let origin = r.get(3).map(|c| c.as_display().to_string()).unwrap_or_default();
            let info_rs = self
                .execute_single(&format!("PRAGMA index_info({});", quote_ident(&idx_name, DbKind::Sqlite)))
                .ok();
            let cols = info_rs
                .map(|irs| {
                    irs.rows
                        .iter()
                        .filter_map(|ir| ir.get(2).map(|c| c.as_display().to_string()))
                        .collect()
                })
                .unwrap_or_default();
            indexes.push(IndexInfo {
                name: idx_name,
                columns: cols,
                is_unique,
                is_primary: origin == "pk",
                index_type: "BTREE".to_string(),
            });
        }

        let fk_rs = self.execute_single(&format!("PRAGMA foreign_key_list({});", q))?;
        let mut foreign_keys = Vec::new();
        for r in fk_rs.rows {
            let id = r.first().map(|c| c.as_display().to_string()).unwrap_or_default();
            let to_table = r.get(2).map(|c| c.as_display().to_string()).unwrap_or_default();
            let from_col = r.get(3).map(|c| c.as_display().to_string()).unwrap_or_default();
            let to_col = r.get(4).map(|c| c.as_display().to_string()).unwrap_or_default();
            let on_update = r.get(5).map(|c| c.as_display().to_string()).unwrap_or_default();
            let on_delete = r.get(6).map(|c| c.as_display().to_string()).unwrap_or_default();
            foreign_keys.push(ForeignKeyInfo {
                name: format!("fk_{}_{}", table, id),
                from_table: table.to_string(),
                from_column: from_col,
                to_table,
                to_column: to_col,
                on_delete,
                on_update,
            });
        }

        let auto_inc_next = self
            .execute_single(&format!(
                "SELECT seq FROM sqlite_sequence WHERE name = '{}' LIMIT 1;",
                escape_sql_str(table, DbKind::Sqlite)
            ))
            .ok()
            .and_then(|rs| rs.rows.first().and_then(|r| r.first()).and_then(|c| c.as_display().parse::<i64>().ok()))
            .map(|seq| seq + 1);

        Ok(TableSchemaDetail {
            schema: "main".to_string(),
            table_name: table.to_string(),
            columns,
            indexes,
            foreign_keys,
            ddl,
            table_comment: String::new(),
            auto_inc_sequence: None,
            auto_inc_next,
            auto_inc_step: Some(1),
        })
    }

    pub fn fetch_table_page(
        &self,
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
    }

    pub fn fetch_table_page_with_progress<F>(
        &self,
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
        let schema = if let Some(cached) = cached_schema {
            cached
        } else {
            on_progress(0, page_size, "正在读取表结构...");
            self.table_schema(table)?
        };
        let where_clause = build_smart_where(
            DbKind::Sqlite,
            &schema.columns,
            chips,
            live_field,
            live_keyword,
            mode,
        );
        let tbl_ref = format_table_ref("main", table, DbKind::Sqlite);
        let where_sql = where_clause
            .as_ref()
            .map(|w| format!(" WHERE {}", w))
            .unwrap_or_default();

        on_progress(0, page_size, "正在统计总行数...");
        let count_sql = format!("SELECT COUNT(*) FROM {}{};", tbl_ref, where_sql);
        let total = self
            .execute_single(&count_sql)?
            .rows
            .first()
            .and_then(|r| r.first())
            .and_then(|c| c.as_display().parse::<i64>().ok())
            .unwrap_or(0);

        // Default to Column 1 ASC when no explicit sort column is specified!
        let effective_sort = sort_col.or_else(|| schema.columns.first().map(|c| c.name.as_str()));
        let order_sql = effective_sort
            .map(|c| {
                format!(
                    " ORDER BY {} {}",
                    quote_ident(c, DbKind::Sqlite),
                    if sort_desc { "DESC" } else { "ASC" }
                )
            })
            .unwrap_or_default();

        let offset = page.saturating_sub(1) * page_size;
        let target_rows = ((total.max(0) as usize).saturating_sub(offset)).min(page_size);
        on_progress(0, target_rows, "正在拉取数据...");
        let data_sql = format!(
            "SELECT * FROM {}{}{} LIMIT {} OFFSET {};",
            tbl_ref, where_sql, order_sql, page_size, offset
        );
        let mut rs = self.execute_single_with_progress(&data_sql, target_rows, |loaded, target| {
            on_progress(loaded, target, "正在拉取数据...");
        })?;
        // Attach rich column schema metadata (PK, nullable, types)
        if rs.columns.len() == schema.columns.len() {
            rs.columns = schema.columns.clone();
        }
        rs.total_count = Some(total);
        Ok((schema, rs, where_clause))
    }

    pub fn apply_batch(&self, changes: &BatchChangeSet) -> Result<(CompiledBatchPlan, u128)> {
        let plan = compile_batch_plan(DbKind::Sqlite, changes, DEFAULT_BATCH_CHUNK_SIZE)?;
        let start = Instant::now();
        if plan.statements.is_empty() {
            return Ok((plan, 0));
        }
        self.execute_single("BEGIN IMMEDIATE;")?;
        for stmt in &plan.statements {
            if let Err(e) = self.execute_single(stmt) {
                let _ = self.execute_single("ROLLBACK;");
                bail!("批量写入失败，已自动回滚事务: {}", e);
            }
        }
        self.execute_single("COMMIT;")?;
        Ok((plan, start.elapsed().as_millis()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::RowUpdateEntry;
    use std::collections::BTreeMap;

    #[test]
    fn test_sqlite_end_to_end_smart_search_and_batch_write() {
        let tmp_path = std::env::temp_dir().join(format!(
            "rowcraft_test_{}.db",
            uuid::Uuid::new_v4()
        ));
        let path_str = tmp_path.to_string_lossy().to_string();
        let conn = SqliteConn::open(&path_str).expect("open sqlite via winsqlite3");

        conn.execute_script(
            r#"
            CREATE TABLE users (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                name TEXT NOT NULL,
                role TEXT NOT NULL,
                active INTEGER NOT NULL DEFAULT 1,
                score REAL NOT NULL DEFAULT 0
            );
            INSERT INTO users (name, role, active, score) VALUES
                ('张三', 'admin', 1, 95.5),
                ('李四', 'user', 1, 82.0),
                ('王五', 'user', 0, 60.0),
                ('Alice', 'editor', 1, 88.0);
            "#,
        )
        .expect("init schema");

        // 1. Test smart search: comma = OR
        let (_, rs, where_sql) = conn
            .fetch_table_page(
                "users",
                &[SearchChip {
                    field: "name".into(),
                    field_label: "name".into(),
                    op: crate::model::FilterOperator::Smart,
                    keyword: "张三，Alice".into(),
                }],
                "all",
                "",
                SearchMode::Fuzzy,
                Some("id"),
                false,
                1,
                50,
            )
            .expect("smart search");
        assert_eq!(rs.rows.len(), 2);
        assert!(where_sql.unwrap().contains("OR"));

        // 2. Test batch update (3 rows in 1 SQL) + batch insert (2 rows in 1 SQL) + batch delete (1 row)
        let schema = conn.table_schema("users").unwrap();
        let mut ch1 = BTreeMap::new();
        ch1.insert("score".into(), CellValue::Text("100.0".into()));
        let mut ch2 = BTreeMap::new();
        ch2.insert("role".into(), CellValue::Text("vip".into()));
        ch2.insert("score".into(), CellValue::Text("91.5".into()));

        let batch = BatchChangeSet {
            schema: "main".into(),
            table: "users".into(),
            columns: schema.columns.clone(),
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
            inserts: vec![
                vec![
                    CellValue::Null,
                    CellValue::Text("赵六".into()),
                    CellValue::Text("qa".into()),
                    CellValue::Text("1".into()),
                    CellValue::Text("77.0".into()),
                ],
                vec![
                    CellValue::Null,
                    CellValue::Text("孙七".into()),
                    CellValue::Text("dev".into()),
                    CellValue::Text("1".into()),
                    CellValue::Text("89.0".into()),
                ],
            ],
            deletes: vec![vec![("id".into(), CellValue::Text("3".into()))]],
        };

        let (plan, _) = conn.apply_batch(&batch).expect("apply batch");
        assert_eq!(plan.naive_statement_count, 5);
        assert_eq!(plan.batch_statement_count, 3); // 1 DELETE + 1 UPDATE + 1 INSERT

        let verify = conn
            .execute_single("SELECT id, name, role, score FROM users ORDER BY id;")
            .unwrap();
        assert_eq!(verify.rows.len(), 5); // 4 - 1 + 2 = 5
        assert_eq!(verify.rows[0][3].as_display(), "100");
        assert_eq!(verify.rows[1][2].as_display(), "vip");
        assert_eq!(verify.rows[1][3].as_display(), "91.5");
        assert_eq!(verify.rows[3][1].as_display(), "赵六");

        drop(conn);
        let _ = std::fs::remove_file(&tmp_path);
    }
}
