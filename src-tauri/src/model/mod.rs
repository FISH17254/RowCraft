pub mod storage;

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DbKind {
    Postgres,
    MySql,
    Sqlite,
    Redis,
}

impl DbKind {
    pub fn label(&self) -> &'static str {
        match self {
            DbKind::Postgres => "PostgreSQL",
            DbKind::MySql => "MySQL",
            DbKind::Sqlite => "SQLite",
            DbKind::Redis => "Redis",
        }
    }

    pub fn short_tag(&self) -> &'static str {
        match self {
            DbKind::Postgres => "PG",
            DbKind::MySql => "MY",
            DbKind::Sqlite => "SQ",
            DbKind::Redis => "RD",
        }
    }

    pub fn default_port(&self) -> u16 {
        match self {
            DbKind::Postgres => 5432,
            DbKind::MySql => 3306,
            DbKind::Sqlite => 0,
            DbKind::Redis => 6379,
        }
    }

    pub fn default_user(&self) -> &'static str {
        match self {
            DbKind::Postgres => "postgres",
            DbKind::MySql => "root",
            DbKind::Sqlite => "",
            DbKind::Redis => "",
        }
    }
}

fn default_ssh_port() -> u16 {
    22
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum TlsMode {
    Disable,
    Prefer,
    Require,
    VerifyCa,
    VerifyFull,
}

impl Default for TlsMode {
    fn default() -> Self {
        TlsMode::Disable
    }
}

impl TlsMode {
    pub fn is_enabled(&self) -> bool {
        !matches!(self, TlsMode::Disable)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectionConfig {
    pub id: String,
    pub name: String,
    pub kind: DbKind,
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub database: String,
    /// For SQLite: path to .db / .sqlite file
    pub file_path: String,
    /// For Redis: DB index (0..15)
    pub redis_db: i64,
    /// Optional group folder name
    pub group: String,
    pub read_only: bool,
    /// Optional color safety badge: "" | "red" | "amber" | "green" | "blue" | "purple" | "#RRGGBB"
    #[serde(default)]
    pub color_tag: String,
    /// TLS / SSL encryption mode (PostgreSQL / MySQL)
    #[serde(default)]
    pub tls_mode: TlsMode,
    /// Optional PEM CA certificate file path for VerifyCa / VerifyFull
    #[serde(default)]
    pub tls_ca_cert: String,
    /// Allow self-signed / untrusted server certificates under Require mode
    #[serde(default)]
    pub tls_accept_invalid_certs: bool,
    /// Optional built-in pure-Rust SSH Tunnel (for Postgres / MySQL / Redis)
    #[serde(default)]
    pub ssh_enabled: bool,
    #[serde(default)]
    pub ssh_host: String,
    #[serde(default = "default_ssh_port")]
    pub ssh_port: u16,
    #[serde(default)]
    pub ssh_username: String,
    #[serde(default)]
    pub ssh_password: String,
    /// Optional PEM private key file path (OpenSSH / PKCS#8 / RSA / Ed25519 / ECDSA)
    #[serde(default)]
    pub ssh_private_key: String,
    #[serde(default)]
    pub ssh_passphrase: String,
}

impl ConnectionConfig {
    pub fn new_template(kind: DbKind) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            name: format!("新建 {} 连接", kind.label()),
            kind,
            host: "127.0.0.1".to_string(),
            port: kind.default_port(),
            username: kind.default_user().to_string(),
            password: String::new(),
            database: match kind {
                DbKind::Postgres => "postgres".to_string(),
                DbKind::MySql => String::new(),
                DbKind::Sqlite => String::new(),
                DbKind::Redis => "0".to_string(),
            },
            file_path: String::new(),
            redis_db: 0,
            group: "默认分组".to_string(),
            read_only: false,
            color_tag: String::new(),
            tls_mode: TlsMode::Disable,
            tls_ca_cert: String::new(),
            tls_accept_invalid_certs: false,
            ssh_enabled: false,
            ssh_host: String::new(),
            ssh_port: 22,
            ssh_username: "root".to_string(),
            ssh_password: String::new(),
            ssh_private_key: String::new(),
            ssh_passphrase: String::new(),
        }
    }

    /// Parse standard database URIs such as:
    /// `postgres://user:pass@127.0.0.1:5432/mydb`
    /// `mysql://root:123456@127.0.0.1:3306/shop`
    /// `redis://:secret@127.0.0.1:6379/0`
    /// `sqlite:///C:/data/app.db`
    pub fn from_uri(uri: &str) -> Result<Self, String> {
        let s = uri.trim();
        let (kind, rest) = if let Some(r) = s.strip_prefix("postgresql://").or_else(|| s.strip_prefix("postgres://")) {
            (DbKind::Postgres, r)
        } else if let Some(r) = s.strip_prefix("mysql://").or_else(|| s.strip_prefix("mariadb://")) {
            (DbKind::MySql, r)
        } else if let Some(r) = s.strip_prefix("redis://").or_else(|| s.strip_prefix("rediss://")) {
            (DbKind::Redis, r)
        } else if let Some(r) = s.strip_prefix("sqlite://") {
            let mut cfg = Self::new_template(DbKind::Sqlite);
            let p = r.trim_start_matches('/');
            cfg.file_path = p.to_string();
            cfg.name = std::path::Path::new(p)
                .file_stem()
                .map(|x| x.to_string_lossy().to_string())
                .unwrap_or_else(|| "SQLite 连接".to_string());
            return Ok(cfg);
        } else {
            return Err("不支持的 URI 协议，请以 postgres://、mysql://、redis:// 或 sqlite:// 开头".into());
        };

        let mut cfg = Self::new_template(kind);
        let (without_query, query_str) = match rest.split_once('?') {
            Some((a, b)) => (a, Some(b)),
            None => (rest, None),
        };
        if let Some(qs) = query_str {
            for pair in qs.split('&') {
                if let Some((k, v)) = pair.split_once('=') {
                    let kl = k.to_ascii_lowercase();
                    let vl = v.to_ascii_lowercase();
                    if kl == "sslmode" || kl == "ssl-mode" {
                        cfg.tls_mode = match vl.as_str() {
                            "disable" | "disabled" => TlsMode::Disable,
                            "prefer" | "preferred" => TlsMode::Prefer,
                            "require" | "required" => TlsMode::Require,
                            "verify-ca" | "verify_ca" => TlsMode::VerifyCa,
                            "verify-full" | "verify_full" | "verify-identity" => TlsMode::VerifyFull,
                            _ => cfg.tls_mode,
                        };
                    } else if kl == "ssl" && (vl == "true" || vl == "1") {
                        cfg.tls_mode = TlsMode::Require;
                    }
                }
            }
        }
        let (auth_part, host_db_part) = match without_query.rsplit_once('@') {
            Some((a, b)) => (Some(a), b),
            None => (None, without_query),
        };
        if let Some(auth) = auth_part {
            if let Some((u, p)) = auth.split_once(':') {
                cfg.username = u.to_string();
                cfg.password = p.to_string();
            } else {
                cfg.username = auth.to_string();
            }
        }
        let (host_port, db_part) = match host_db_part.split_once('/') {
            Some((hp, d)) => (hp, d),
            None => (host_db_part, ""),
        };
        if let Some((h, p)) = host_port.rsplit_once(':') {
            cfg.host = h.to_string();
            if let Ok(port_num) = p.parse::<u16>() {
                cfg.port = port_num;
            }
        } else if !host_port.is_empty() {
            cfg.host = host_port.to_string();
        }
        if !db_part.is_empty() {
            if kind == DbKind::Redis {
                if let Ok(idx) = db_part.parse::<i64>() {
                    cfg.redis_db = idx.clamp(0, 15);
                    cfg.database = cfg.redis_db.to_string();
                }
            } else {
                cfg.database = db_part.to_string();
            }
        }
        cfg.name = if cfg.database.is_empty() {
            format!("{} ({})", kind.label(), cfg.host)
        } else {
            format!("{} @ {}", cfg.database, cfg.host)
        };
        Ok(cfg)
    }

    pub fn display_endpoint(&self) -> String {
        match self.kind {
            DbKind::Sqlite => {
                if self.file_path.is_empty() {
                    "(未选择文件)".to_string()
                } else {
                    self.file_path.clone()
                }
            }
            DbKind::Redis => format!("{}:{} / db{}", self.host, self.port, self.redis_db),
            _ => {
                if self.database.is_empty() {
                    format!("{}:{}", self.host, self.port)
                } else {
                    format!("{}:{}/{}", self.host, self.port, self.database)
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SearchMode {
    Fuzzy,
    Exact,
}

impl Default for SearchMode {
    fn default() -> Self {
        SearchMode::Fuzzy
    }
}

impl SearchMode {
    pub fn is_fuzzy(&self) -> bool {
        matches!(self, SearchMode::Fuzzy)
    }

    pub fn label(&self) -> &'static str {
        match self {
            SearchMode::Fuzzy => "模糊",
            SearchMode::Exact => "精确",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FilterOperator {
    Smart,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Contains,
    ContainsCI,
    NotContains,
    NotContainsCI,
    StartsWith,
    NotStartsWith,
    EndsWith,
    NotEndsWith,
    IsNull,
    IsNotNull,
    IsEmpty,
    IsNotEmpty,
    Between,
    NotBetween,
    InList,
    NotInList,
    Custom,
}

impl Default for FilterOperator {
    fn default() -> Self {
        FilterOperator::Smart
    }
}

impl FilterOperator {
    pub const ALL: &'static [FilterOperator] = &[
        FilterOperator::Smart,
        FilterOperator::Eq,
        FilterOperator::Ne,
        FilterOperator::Lt,
        FilterOperator::Le,
        FilterOperator::Gt,
        FilterOperator::Ge,
        FilterOperator::Contains,
        FilterOperator::ContainsCI,
        FilterOperator::NotContains,
        FilterOperator::NotContainsCI,
        FilterOperator::StartsWith,
        FilterOperator::NotStartsWith,
        FilterOperator::EndsWith,
        FilterOperator::NotEndsWith,
        FilterOperator::IsNull,
        FilterOperator::IsNotNull,
        FilterOperator::IsEmpty,
        FilterOperator::IsNotEmpty,
        FilterOperator::Between,
        FilterOperator::NotBetween,
        FilterOperator::InList,
        FilterOperator::NotInList,
        FilterOperator::Custom,
    ];

    pub fn label(&self) -> &'static str {
        match self {
            FilterOperator::Smart => "智能",
            FilterOperator::Eq => "=",
            FilterOperator::Ne => "!=",
            FilterOperator::Lt => "<",
            FilterOperator::Le => "<=",
            FilterOperator::Gt => ">",
            FilterOperator::Ge => ">=",
            FilterOperator::Contains => "包含",
            FilterOperator::ContainsCI => "包含 (不区分大小写)",
            FilterOperator::NotContains => "不包含",
            FilterOperator::NotContainsCI => "不包含 (不区分大小写)",
            FilterOperator::StartsWith => "开头是",
            FilterOperator::NotStartsWith => "开头不是",
            FilterOperator::EndsWith => "结尾是",
            FilterOperator::NotEndsWith => "结尾不是",
            FilterOperator::IsNull => "是 null",
            FilterOperator::IsNotNull => "不是 null",
            FilterOperator::IsEmpty => "是空的",
            FilterOperator::IsNotEmpty => "是非空的",
            FilterOperator::Between => "介于",
            FilterOperator::NotBetween => "不介于",
            FilterOperator::InList => "在列表",
            FilterOperator::NotInList => "不在列表",
            FilterOperator::Custom => "[自定义]",
        }
    }

    pub fn needs_value(&self) -> bool {
        !matches!(
            self,
            FilterOperator::IsNull
                | FilterOperator::IsNotNull
                | FilterOperator::IsEmpty
                | FilterOperator::IsNotEmpty
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CellHAlign {
    Auto,
    Left,
    Center,
    Right,
}

impl Default for CellHAlign {
    fn default() -> Self {
        CellHAlign::Auto
    }
}

impl CellHAlign {
    pub fn label(&self) -> &'static str {
        match self {
            CellHAlign::Auto => "自动",
            CellHAlign::Left => "居左",
            CellHAlign::Center => "居中",
            CellHAlign::Right => "居右",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchChip {
    /// Empty string or "all" means search across all columns
    pub field: String,
    #[serde(default)]
    pub field_label: String,
    #[serde(default)]
    pub op: FilterOperator,
    pub keyword: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ColumnInfo {
    pub name: String,
    pub data_type: String,
    pub nullable: bool,
    pub default_value: Option<String>,
    pub is_primary_key: bool,
    pub is_auto_increment: bool,
    pub comment: String,
}

impl ColumnInfo {
    pub fn is_boolean_type(&self) -> bool {
        let t = self.data_type.to_lowercase();
        t == "bool" || t == "boolean" || t == "tinyint(1)" || t == "bit(1)"
    }

    pub fn is_integer_type(&self) -> bool {
        let t = self.data_type.to_lowercase();
        t.contains("int") || t.contains("serial")
    }

    pub fn is_float_type(&self) -> bool {
        let t = self.data_type.to_lowercase();
        t.contains("numeric")
            || t.contains("decimal")
            || t.contains("float")
            || t.contains("double")
            || t.contains("real")
    }

    pub fn is_numeric_type(&self) -> bool {
        !self.is_boolean_type() && (self.is_integer_type() || self.is_float_type())
    }

    pub fn is_text_like(&self) -> bool {
        let t = self.data_type.to_lowercase();
        t.contains("char")
            || t.contains("text")
            || t.contains("clob")
            || t.contains("string")
            || t.contains("enum")
            || t.contains("citext")
            || t.is_empty()
    }

    pub fn is_binary_type(&self) -> bool {
        let t = self.data_type.to_lowercase();
        t == "bytea"
            || t.contains("blob")
            || t.contains("binary")
            || t == "geometry"
            || t == "geography"
    }

    pub fn pg_cast_type(&self) -> String {
        let t = self.data_type.trim().to_lowercase();
        if t.is_empty() {
            return "text".to_string();
        }
        if t == "integer" || t == "int" || t == "int4" || t == "serial" {
            "int4".to_string()
        } else if t == "bigint" || t == "int8" || t == "bigserial" {
            "int8".to_string()
        } else if t == "smallint" || t == "int2" || t == "smallserial" {
            "int2".to_string()
        } else if t == "boolean" || t == "bool" {
            "bool".to_string()
        } else if t.starts_with("numeric") || t.starts_with("decimal") {
            "numeric".to_string()
        } else if t.contains("double") || t == "float8" {
            "float8".to_string()
        } else if t == "real" || t == "float4" {
            "float4".to_string()
        } else if t.starts_with("timestamp with time zone") || t == "timestamptz" {
            "timestamptz".to_string()
        } else if t.starts_with("timestamp") {
            "timestamp".to_string()
        } else if t == "date" {
            "date".to_string()
        } else if t == "uuid" {
            "uuid".to_string()
        } else if t == "jsonb" {
            "jsonb".to_string()
        } else if t == "json" {
            "json".to_string()
        } else {
            "text".to_string()
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexInfo {
    pub name: String,
    pub columns: Vec<String>,
    pub is_unique: bool,
    pub is_primary: bool,
    pub index_type: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ForeignKeyInfo {
    pub name: String,
    pub from_table: String,
    pub from_column: String,
    pub to_table: String,
    pub to_column: String,
    pub on_delete: String,
    pub on_update: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TableMeta {
    pub schema: String,
    pub name: String,
    pub kind: String, // "TABLE" or "VIEW"
    pub row_estimate: Option<i64>,
    pub engine: String,
    pub comment: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TableSchemaDetail {
    pub schema: String,
    pub table_name: String,
    pub columns: Vec<ColumnInfo>,
    pub indexes: Vec<IndexInfo>,
    pub foreign_keys: Vec<ForeignKeyInfo>,
    pub ddl: String,
    #[serde(default)]
    pub table_comment: String,
    #[serde(default)]
    pub auto_inc_sequence: Option<String>,
    #[serde(default)]
    pub auto_inc_next: Option<i64>,
    #[serde(default)]
    pub auto_inc_step: Option<i64>,
}

/// Cell value represented cleanly for grid editing, lossless NULL distinction,
/// and binary/BLOB protection (canonical lowercase hex string without `0x` prefix).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CellValue {
    Null,
    Text(String),
    Bytes(String),
}

impl CellValue {
    pub fn as_display(&self) -> &str {
        match self {
            CellValue::Null => "NULL",
            CellValue::Text(s) => s.as_str(),
            CellValue::Bytes(hex) => hex.as_str(),
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, CellValue::Null)
    }

    pub fn is_bytes(&self) -> bool {
        matches!(self, CellValue::Bytes(_))
    }

    pub fn to_editable_string(&self) -> String {
        match self {
            CellValue::Null => String::new(),
            CellValue::Text(s) => s.clone(),
            CellValue::Bytes(hex) => format!("0x{}", hex),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryResultSet {
    pub columns: Vec<ColumnInfo>,
    pub rows: Vec<Vec<CellValue>>,
    pub affected_rows: u64,
    pub elapsed_ms: u128,
    pub sql: String,
    pub message: String,
    pub total_count: Option<i64>,
}

impl QueryResultSet {
    pub fn empty_msg(sql: String, message: String, elapsed_ms: u128, affected_rows: u64) -> Self {
        Self {
            columns: Vec::new(),
            rows: Vec::new(),
            affected_rows,
            elapsed_ms,
            sql,
            message,
            total_count: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RowUpdateEntry {
    /// Primary key (column_name -> original value)
    pub pk_values: Vec<(String, CellValue)>,
    /// Only changed columns (column_name -> new value)
    pub changes: BTreeMap<String, CellValue>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BatchChangeSet {
    pub schema: String,
    pub table: String,
    pub columns: Vec<ColumnInfo>,
    pub updates: Vec<RowUpdateEntry>,
    pub inserts: Vec<Vec<CellValue>>,
    pub deletes: Vec<Vec<(String, CellValue)>>,
}

impl BatchChangeSet {
    pub fn total_row_ops(&self) -> usize {
        self.updates.len() + self.inserts.len() + self.deletes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.total_row_ops() == 0
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompiledBatchPlan {
    pub statements: Vec<String>,
    pub update_rows: usize,
    pub insert_rows: usize,
    pub delete_rows: usize,
    pub naive_statement_count: usize,
    pub batch_statement_count: usize,
}

impl CompiledBatchPlan {
    pub fn saved_roundtrips(&self) -> usize {
        self.naive_statement_count
            .saturating_sub(self.batch_statement_count)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedQuery {
    pub id: String,
    pub connection_id: String,
    pub title: String,
    pub sql: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SqlHistoryItem {
    pub connection_name: String,
    pub database: String,
    pub sql: String,
    pub elapsed_ms: u128,
    pub success: bool,
    pub message: String,
    pub timestamp: String,
}

/// Snapshot of a single row's state before/after rollback for visual table comparison.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RollbackRowDiff {
    /// "update" | "insert" (rollback deletes) | "delete" (rollback restores)
    pub kind: String,
    pub pk: String,
    #[serde(default)]
    pub before: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub after: Option<BTreeMap<String, String>>,
    #[serde(default)]
    pub changed_cols: Vec<String>,
}

/// Persisted audit record of a committed table write operation with its exact inverse rollback SQL.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OperationLogEntry {
    pub id: String,
    pub timestamp: String,
    pub conn_id: String,
    pub conn_name: String,
    pub db_kind: DbKind,
    pub database: String,
    pub schema: String,
    pub table: String,
    pub summary: String,
    pub forward_sql: Vec<String>,
    pub rollback_sql: Vec<String>,
    #[serde(default)]
    pub rolled_back: bool,
    #[serde(default)]
    pub diff_columns: Vec<String>,
    #[serde(default)]
    pub diff_pk_col: String,
    #[serde(default)]
    pub diff_rows: Vec<RollbackRowDiff>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RedisKeyInfo {
    pub key: String,
    pub key_type: String,
    pub ttl: i64,
    pub size: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum RedisValue {
    String(String),
    Hash(Vec<(String, String)>),
    List(Vec<String>),
    Set(Vec<String>),
    ZSet(Vec<(String, f64)>),
    Unknown(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RedisKeyDetail {
    pub key: String,
    pub key_type: String,
    pub ttl: i64,
    pub value: RedisValue,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RedisBatchOp {
    pub op: RedisBatchOpKind,
    pub key: String,
    pub field: String,
    pub value: String,
    pub ttl: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RedisBatchOpKind {
    SetString,
    SetHashField,
    DeleteKey,
    ExpireKey,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ThemeMode {
    Dark,
    Light,
}

impl Default for ThemeMode {
    fn default() -> Self {
        ThemeMode::Light
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AppPersistedState {
    pub connections: Vec<ConnectionConfig>,
    pub theme: ThemeMode,
    pub search_mode: SearchMode,
    #[serde(default)]
    pub cell_h_align: CellHAlign,
    #[serde(default)]
    pub last_active_conn_id: Option<String>,
    #[serde(default)]
    pub last_active_database: String,
    pub saved_queries: Vec<SavedQuery>,
    pub sql_history: Vec<SqlHistoryItem>,
    #[serde(default)]
    pub op_history: Vec<OperationLogEntry>,
    #[serde(default)]
    pub hidden_columns_by_table: BTreeMap<String, Vec<String>>,
    pub quick_jump_history: Vec<String>,
}
