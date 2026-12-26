export type DbKind = "Postgres" | "MySql" | "Sqlite" | "Redis";
export type TlsMode = "Disable" | "Prefer" | "Require" | "VerifyCa" | "VerifyFull";
export type ThemeMode = "Light" | "Dark";
export type SearchMode = "Exact" | "Fuzzy";
export type CellHAlign = "Auto" | "Left" | "Center" | "Right";

export type FilterOperator =
  | "Smart"
  | "Eq"
  | "Ne"
  | "Lt"
  | "Le"
  | "Gt"
  | "Ge"
  | "Contains"
  | "ContainsCI"
  | "NotContains"
  | "NotContainsCI"
  | "StartsWith"
  | "NotStartsWith"
  | "EndsWith"
  | "NotEndsWith"
  | "IsNull"
  | "IsNotNull"
  | "IsEmpty"
  | "IsNotEmpty"
  | "Between"
  | "NotBetween"
  | "InList"
  | "NotInList"
  | "Custom";

export const FILTER_OPERATORS: { id: FilterOperator; label: string; needsValue: boolean }[] = [
  { id: "Smart", label: "智能", needsValue: true },
  { id: "Eq", label: "等于 (=)", needsValue: true },
  { id: "Ne", label: "不等于 (!=)", needsValue: true },
  { id: "Contains", label: "包含 (LIKE)", needsValue: true },
  { id: "ContainsCI", label: "包含 (不区分大小写)", needsValue: true },
  { id: "NotContains", label: "不包含", needsValue: true },
  { id: "NotContainsCI", label: "不包含 (不区分大小写)", needsValue: true },
  { id: "StartsWith", label: "以…开头", needsValue: true },
  { id: "NotStartsWith", label: "不以…开头", needsValue: true },
  { id: "EndsWith", label: "以…结尾", needsValue: true },
  { id: "NotEndsWith", label: "不以…结尾", needsValue: true },
  { id: "Gt", label: "大于 (>)", needsValue: true },
  { id: "Ge", label: "大于等于 (>=)", needsValue: true },
  { id: "Lt", label: "小于 (<)", needsValue: true },
  { id: "Le", label: "小于等于 (<=)", needsValue: true },
  { id: "Between", label: "介于 (BETWEEN)", needsValue: true },
  { id: "NotBetween", label: "不介于", needsValue: true },
  { id: "InList", label: "在列表中 (IN)", needsValue: true },
  { id: "NotInList", label: "不在列表中", needsValue: true },
  { id: "IsNull", label: "是 NULL", needsValue: false },
  { id: "IsNotNull", label: "不是 NULL", needsValue: false },
  { id: "IsEmpty", label: "为空串", needsValue: false },
  { id: "IsNotEmpty", label: "不为空串", needsValue: false },
  { id: "Custom", label: "[自定义 SQL]", needsValue: true },
];

export interface SearchChip {
  field: string;
  field_label: string;
  op: FilterOperator;
  keyword: string;
}

export interface ConnectionConfig {
  id: string;
  name: string;
  kind: DbKind;
  host: string;
  port: number;
  username: string;
  password: string;
  database: string;
  file_path: string;
  redis_db: number;
  group: string;
  read_only: boolean;
  color_tag: string;
  tls_mode?: TlsMode;
  tls_ca_cert?: string;
  tls_accept_invalid_certs?: boolean;
  ssh_enabled: boolean;
  ssh_host: string;
  ssh_port: number;
  ssh_username: string;
  ssh_password: string;
  ssh_private_key: string;
  ssh_passphrase: string;
}

export interface SavedQuery {
  id: string;
  connection_id: string;
  title: string;
  sql: string;
  updated_at: string;
}

export interface SqlHistoryItem {
  timestamp: string;
  connection_name: string;
  database: string;
  sql: string;
  elapsed_ms: number;
  success: boolean;
  message: string;
}

export interface RollbackRowDiff {
  kind: "update" | "insert" | "delete" | string;
  pk: string;
  before: Record<string, string> | null;
  after: Record<string, string> | null;
  changed_cols: string[];
}

export interface OperationLogEntry {
  id: string;
  timestamp: string;
  conn_id: string;
  conn_name: string;
  db_kind: DbKind;
  database: string;
  schema: string;
  table: string;
  summary: string;
  forward_sql: string[];
  rollback_sql: string[];
  rolled_back: boolean;
  diff_columns?: string[];
  diff_pk_col?: string;
  diff_rows?: RollbackRowDiff[];
}

export interface AppPersistedState {
  connections: ConnectionConfig[];
  saved_queries: SavedQuery[];
  sql_history: SqlHistoryItem[];
  quick_jump_history: string[];
  theme: ThemeMode;
  search_mode: SearchMode;
  cell_h_align: CellHAlign;
  last_active_conn_id: string | null;
  last_active_database: string;
  op_history: OperationLogEntry[];
  hidden_columns_by_table: Record<string, string[]>;
}

export interface TableMeta {
  schema: string;
  name: string;
  kind: string;
  row_estimate: number | null;
  engine: string;
  comment: string;
}

export interface ColumnInfo {
  name: string;
  data_type: string;
  nullable: boolean;
  default_value: string | null;
  is_primary_key: boolean;
  is_auto_increment: boolean;
  comment: string;
}

export interface IndexInfo {
  name: string;
  columns: string[];
  is_unique: boolean;
  is_primary: boolean;
  index_type: string;
}

export interface ForeignKeyInfo {
  name: string;
  from_table: string;
  from_column: string;
  to_table: string;
  to_column: string;
  on_delete: string;
  on_update: string;
}

export interface TableSchemaDetail {
  schema: string;
  table_name: string;
  columns: ColumnInfo[];
  indexes: IndexInfo[];
  foreign_keys: ForeignKeyInfo[];
  ddl: string;
  table_comment: string;
  auto_inc_sequence: string | null;
  auto_inc_next: number | null;
  auto_inc_step: number | null;
}

/** Mirrors Rust `enum CellValue { Null, Text(String), Bytes(String) }` serde representation */
export type CellValue = "Null" | { Text: string } | { Bytes: string };

export function cellIsNull(v: CellValue | undefined): boolean {
  return v === undefined || v === "Null";
}

export function cellIsBytes(v: CellValue | undefined): boolean {
  return typeof v === "object" && v !== null && "Bytes" in v;
}

export function cellBytesHex(v: CellValue | undefined): string {
  if (typeof v === "object" && v !== null && "Bytes" in v) return v.Bytes;
  return "";
}

export function cellText(v: CellValue | undefined): string {
  if (!v || v === "Null") return "";
  if ("Bytes" in v) return `0x${v.Bytes}`;
  return v.Text;
}

export function cellDisplay(v: CellValue | undefined): string {
  if (!v || v === "Null") return "NULL";
  if ("Bytes" in v) {
    const byteLen = Math.floor(v.Bytes.length / 2);
    const preview = v.Bytes.slice(0, 24).toUpperCase();
    return `[BLOB ${byteLen}B] 0x${preview}${v.Bytes.length > 24 ? "…" : ""}`;
  }
  return v.Text;
}

export function cellEquals(a: CellValue | undefined, b: CellValue | undefined): boolean {
  if (cellIsNull(a) && cellIsNull(b)) return true;
  if (cellIsNull(a) || cellIsNull(b)) return false;
  if (cellIsBytes(a) !== cellIsBytes(b)) return false;
  return cellText(a) === cellText(b);
}

export function makeCellText(s: string): CellValue {
  return { Text: s };
}

export interface QueryResultSet {
  columns: ColumnInfo[];
  rows: CellValue[][];
  affected_rows: number;
  elapsed_ms: number;
  sql: string;
  message: string;
  total_count: number | null;
}

export interface RowUpdateEntry {
  pk_values: [string, CellValue][];
  changes: Record<string, CellValue>;
}

export interface BatchChangeSet {
  schema: string;
  table: string;
  columns: ColumnInfo[];
  updates: RowUpdateEntry[];
  inserts: CellValue[][];
  deletes: [string, CellValue][][];
}

export interface CompiledBatchPlan {
  statements: string[];
  update_rows: number;
  insert_rows: number;
  delete_rows: number;
  naive_statement_count: number;
  batch_statement_count: number;
}

export interface FetchTablePageResponse {
  detail: TableSchemaDetail;
  rows: CellValue[][];
  total_loaded: number;
  total_count: number;
  elapsed_ms: number;
  where_sql: string | null;
  sql: string;
  streaming_paged: boolean;
}

export interface BatchApplyResponse {
  refreshed_rows: [number, CellValue[]][] | null;
  plan: CompiledBatchPlan;
  elapsed_ms: number;
  rollback_sql: string[];
  diff_columns: string[];
  diff_pk_col: string;
  diff_rows: RollbackRowDiff[];
}

export interface TableLoadProgressPayload {
  tab_id: string;
  loaded_rows: number;
  target_rows: number;
  stage: string;
}

export interface RedisKeyInfo {
  key: string;
  key_type: string;
  ttl: number;
  size: number;
}

export type RedisValue =
  | { String: string }
  | { Hash: [string, string][] }
  | { List: string[] }
  | { Set: string[] }
  | { ZSet: [string, number][] }
  | { Unknown: string };

export interface RedisKeyDetail {
  key: string;
  key_type: string;
  ttl: number;
  value: RedisValue;
}

export type RedisBatchOpKind = "SetString" | "SetHashField" | "DeleteKey" | "ExpireKey";

export interface RedisBatchOp {
  op: RedisBatchOpKind;
  key: string;
  field: string;
  value: string;
  ttl: number | null;
}

export const TAG_COLORS: Record<string, string> = {
  red: "#EF4444",
  amber: "#F59E0B",
  yellow: "#EAB308",
  green: "#10B981",
  blue: "#3B82F6",
  purple: "#8B5CF6",
  cyan: "#06B6D4",
  gray: "#64748B",
};

export const COLOR_SWATCHES = [
  "#EF4444",
  "#F97316",
  "#EAB308",
  "#10B981",
  "#3B82F6",
  "#8B5CF6",
  "#06B6D4",
  "#64748B",
];

export function resolveTagColor(tag: string): string | null {
  if (!tag) return null;
  if (tag.startsWith("#") && (tag.length === 7 || tag.length === 4)) return tag;
  return TAG_COLORS[tag] ?? null;
}

export function dbShortTag(kind: DbKind): string {
  switch (kind) {
    case "Postgres": return "PG";
    case "MySql": return "MY";
    case "Sqlite": return "SQ";
    case "Redis": return "RD";
  }
}

export function dbLabel(kind: DbKind): string {
  switch (kind) {
    case "Postgres": return "PostgreSQL";
    case "MySql": return "MySQL";
    case "Sqlite": return "SQLite";
    case "Redis": return "Redis";
  }
}

export function newConnectionTemplate(kind: DbKind): ConnectionConfig {
  return {
    id: crypto.randomUUID(),
    name: `新建 ${dbLabel(kind)} 连接`,
    kind,
    host: "127.0.0.1",
    port: kind === "Postgres" ? 5432 : kind === "MySql" ? 3306 : kind === "Redis" ? 6379 : 0,
    username: kind === "Postgres" ? "postgres" : kind === "MySql" ? "root" : "",
    password: "",
    database: kind === "Postgres" ? "postgres" : kind === "Redis" ? "0" : "",
    file_path: "",
    redis_db: 0,
    group: "默认分组",
    read_only: false,
    color_tag: "",
    tls_mode: "Disable",
    tls_ca_cert: "",
    tls_accept_invalid_certs: false,
    ssh_enabled: false,
    ssh_host: "",
    ssh_port: 22,
    ssh_username: "root",
    ssh_password: "",
    ssh_private_key: "",
    ssh_passphrase: "",
  };
}
