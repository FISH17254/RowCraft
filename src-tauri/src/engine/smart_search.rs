use crate::model::{ColumnInfo, DbKind, FilterOperator, SearchChip, SearchMode};

pub const MAX_SEARCH_CHIPS: usize = 12;

/// Split user input into chip tokens — matching vue-pure-admin/new `keyword-search.vue`:
/// - If explicit ` AND ` or ` OR ` is present, keep as one combined expression chip.
/// - Otherwise split on whitespace into individual chips (each chip is ANDed together;
///   commas inside a token stay intact as OR conditions).
pub fn split_input_into_chip_tokens(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if has_explicit_bool_op(trimmed) {
        return vec![trimmed.to_string()];
    }
    trimmed
        .split_whitespace()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Add input tokens to chip list with operator support, deduplication, and cap.
/// Returns (added_count, truncated_by_limit).
pub fn push_search_chips_with_op(
    chips: &mut Vec<SearchChip>,
    field: &str,
    field_label: &str,
    op: FilterOperator,
    raw_input: &str,
) -> (usize, bool) {
    let normalized_field = if field.trim().is_empty() {
        "all".to_string()
    } else {
        field.trim().to_string()
    };

    // Unary operators like IS NULL / IS NOT NULL / IS EMPTY / IS NOT EMPTY need no value
    if !op.needs_value() {
        if chips.len() >= MAX_SEARCH_CHIPS {
            return (0, true);
        }
        let dup = chips
            .iter()
            .any(|c| c.field == normalized_field && c.op == op);
        if dup {
            return (0, false);
        }
        chips.push(SearchChip {
            field: normalized_field,
            field_label: field_label.to_string(),
            op,
            keyword: String::new(),
        });
        return (1, false);
    }

    let trimmed = raw_input.trim();
    if trimmed.is_empty() {
        return (0, false);
    }

    // For explicit operators (e.g. `>=`, `介于`, `在列表`, `[自定义]`), keep the entire value intact as one chip!
    let tokens = if op == FilterOperator::Smart {
        split_input_into_chip_tokens(trimmed)
    } else {
        vec![trimmed.to_string()]
    };

    let mut added = 0usize;
    let mut truncated = false;
    for kw in tokens {
        if chips.len() >= MAX_SEARCH_CHIPS {
            truncated = true;
            break;
        }
        let dup = chips
            .iter()
            .any(|c| c.field == normalized_field && c.op == op && c.keyword == kw);
        if dup {
            continue;
        }
        chips.push(SearchChip {
            field: normalized_field.clone(),
            field_label: field_label.to_string(),
            op,
            keyword: kw,
        });
        added += 1;
    }
    (added, truncated)
}

/// Backward-compatible Smart-mode chip helper.
pub fn push_search_chips(
    chips: &mut Vec<SearchChip>,
    field: &str,
    field_label: &str,
    raw_input: &str,
) -> (usize, bool) {
    push_search_chips_with_op(chips, field, field_label, FilterOperator::Smart, raw_input)
}

/// Build SQL WHERE clause (without leading `WHERE`) from stackable chips + optional live input.
pub fn build_smart_where(
    kind: DbKind,
    columns: &[ColumnInfo],
    chips: &[SearchChip],
    live_field: &str,
    live_keyword: &str,
    mode: SearchMode,
) -> Option<String> {
    build_smart_where_with_op(
        kind,
        columns,
        chips,
        live_field,
        FilterOperator::Smart,
        live_keyword,
        mode,
    )
}

pub fn build_smart_where_with_op(
    kind: DbKind,
    columns: &[ColumnInfo],
    chips: &[SearchChip],
    live_field: &str,
    live_op: FilterOperator,
    live_keyword: &str,
    mode: SearchMode,
) -> Option<String> {
    let mut effective_chips: Vec<SearchChip> = chips.to_vec();
    let live_kw = live_keyword.trim();
    if !live_kw.is_empty() {
        let f = if live_field.trim().is_empty() {
            "all"
        } else {
            live_field.trim()
        };
        let toks = if live_op == FilterOperator::Smart {
            split_input_into_chip_tokens(live_kw)
        } else {
            vec![live_kw.to_string()]
        };
        for tok in toks {
            if !effective_chips
                .iter()
                .any(|c| c.field == f && c.op == live_op && c.keyword == tok)
            {
                effective_chips.push(SearchChip {
                    field: f.to_string(),
                    field_label: f.to_string(),
                    op: live_op,
                    keyword: tok,
                });
            }
        }
    }

    if effective_chips.is_empty() {
        return None;
    }

    let mut chip_sqls = Vec::new();
    for chip in &effective_chips {
        let scoped: Vec<&ColumnInfo> = if chip.field.is_empty() || chip.field == "all" {
            columns.iter().collect()
        } else {
            columns
                .iter()
                .filter(|c| c.name.eq_ignore_ascii_case(&chip.field))
                .collect()
        };
        let expr = if chip.op == FilterOperator::Custom {
            let custom = chip.keyword.trim();
            if custom.is_empty() {
                None
            } else {
                Some(custom.to_string())
            }
        } else if chip.op == FilterOperator::Smart {
            parse_keyword_query(kind, &chip.keyword, &scoped, mode.is_fuzzy())
        } else {
            build_operator_expr(kind, chip.op, &chip.keyword, &scoped)
        };
        match expr {
            Some(sql) => chip_sqls.push(format!("({})", sql)),
            None => chip_sqls.push("1 = 0".to_string()),
        }
    }

    if chip_sqls.is_empty() {
        None
    } else if chip_sqls.len() == 1 {
        Some(chip_sqls.remove(0))
    } else {
        Some(chip_sqls.join(" AND "))
    }
}

fn col_as_text(col: &ColumnInfo, kind: DbKind) -> String {
    let q = quote_ident(&col.name, kind);
    if col.is_text_like() {
        q
    } else {
        match kind {
            DbKind::MySql => format!("CAST({} AS CHAR)", q),
            _ => format!("CAST({} AS TEXT)", q),
        }
    }
}

fn is_temporal_type(col: &ColumnInfo) -> bool {
    let t = col.data_type.to_ascii_lowercase();
    t.contains("timestamp") || t.contains("date") || t.contains("time") || t.contains("interval")
}

fn looks_like_temporal_literal(v: &str) -> bool {
    let s = v.trim();
    if s.len() < 4 {
        return false;
    }
    let first = s.as_bytes()[0];
    first.is_ascii_digit()
        && (s.contains('-') || s.contains(':') || s.contains('/'))
        && s.bytes().all(|b| {
            b.is_ascii_digit()
                || matches!(b, b'-' | b':' | b'/' | b' ' | b'T' | b't' | b'Z' | b'z' | b'+' | b'.')
        })
}

/// Returns `(lhs_sql, rhs_literal_sql)` safely typed for PostgreSQL / MySQL / SQLite.
/// Guarantees we NEVER emit invalid syntax like `"cid" = '学习通'` or `"addtime" = '学习通'` on PostgreSQL!
fn format_typed_cmp(col: &ColumnInfo, raw: &str, kind: DbKind) -> Option<(String, String)> {
    let v = raw.trim();
    let q = quote_ident(&col.name, kind);
    if col.is_boolean_type() {
        let b = parse_bool_alias(v)?;
        let lit = match kind {
            DbKind::Sqlite => if b { "1" } else { "0" }.to_string(),
            _ => if b { "TRUE" } else { "FALSE" }.to_string(),
        };
        return Some((q, lit));
    }
    if col.is_numeric_type() {
        if number_fits_column(col, v) {
            return Some((q, v.to_string()));
        }
        return None;
    }
    if is_temporal_type(col) {
        if looks_like_temporal_literal(v) {
            return Some((q, format!("'{}'", escape_sql_str(v, kind))));
        }
        return None;
    }
    if col.is_text_like() {
        return Some((q, format!("'{}'", escape_sql_str(v, kind))));
    }
    // Other PG/MySQL types (uuid, jsonb, inet, enum, array, etc.): safely cast LHS to text!
    Some((col_as_text(col, kind), format!("'{}'", escape_sql_str(v, kind))))
}

fn build_operator_expr(
    kind: DbKind,
    op: FilterOperator,
    raw: &str,
    cols: &[&ColumnInfo],
) -> Option<String> {
    if cols.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    for col in cols {
        let q = quote_ident(&col.name, kind);
        let qtxt = col_as_text(col, kind);
        match op {
            FilterOperator::IsNull => parts.push(format!("{} IS NULL", q)),
            FilterOperator::IsNotNull => parts.push(format!("{} IS NOT NULL", q)),
            FilterOperator::IsEmpty => parts.push(format!("{} = ''", qtxt)),
            FilterOperator::IsNotEmpty => parts.push(format!("({} IS NOT NULL AND {} <> '')", q, qtxt)),
            FilterOperator::Eq | FilterOperator::Ne | FilterOperator::Lt | FilterOperator::Le | FilterOperator::Gt | FilterOperator::Ge => {
                let sym = match op {
                    FilterOperator::Eq => "=",
                    FilterOperator::Ne => "!=",
                    FilterOperator::Lt => "<",
                    FilterOperator::Le => "<=",
                    FilterOperator::Gt => ">",
                    FilterOperator::Ge => ">=",
                    _ => "=",
                };
                if let Some((lhs, lit)) = format_typed_cmp(col, raw, kind) {
                    parts.push(format!("{} {} {}", lhs, sym, lit));
                }
            }
            FilterOperator::Contains | FilterOperator::NotContains => {
                let esc = escape_sql_str(&safe_like_token(raw.trim()), kind);
                if !esc.is_empty() {
                    let kw = if op == FilterOperator::Contains { "LIKE" } else { "NOT LIKE" };
                    let cmp = match kind {
                        DbKind::MySql => format!("BINARY {} {} '%{}%'", qtxt, kw, esc),
                        _ => format!("{} {} '%{}%'", qtxt, kw, esc),
                    };
                    parts.push(cmp);
                }
            }
            FilterOperator::ContainsCI | FilterOperator::NotContainsCI => {
                let esc = escape_sql_str(&safe_like_token(raw.trim()), kind);
                if !esc.is_empty() {
                    let neg = op == FilterOperator::NotContainsCI;
                    let cmp = match kind {
                        DbKind::Postgres => format!("{} {} '%{}%'", qtxt, if neg { "NOT ILIKE" } else { "ILIKE" }, esc),
                        _ => format!("LOWER({}) {} LOWER('%{}%')", qtxt, if neg { "NOT LIKE" } else { "LIKE" }, esc),
                    };
                    parts.push(cmp);
                }
            }
            FilterOperator::StartsWith | FilterOperator::NotStartsWith => {
                let esc = escape_sql_str(&safe_like_token(raw.trim()), kind);
                if !esc.is_empty() {
                    let neg = op == FilterOperator::NotStartsWith;
                    let cmp = match kind {
                        DbKind::Postgres => format!("{} {} '{}%'", qtxt, if neg { "NOT ILIKE" } else { "ILIKE" }, esc),
                        _ => format!("LOWER({}) {} LOWER('{}%')", qtxt, if neg { "NOT LIKE" } else { "LIKE" }, esc),
                    };
                    parts.push(cmp);
                }
            }
            FilterOperator::EndsWith | FilterOperator::NotEndsWith => {
                let esc = escape_sql_str(&safe_like_token(raw.trim()), kind);
                if !esc.is_empty() {
                    let neg = op == FilterOperator::NotEndsWith;
                    let cmp = match kind {
                        DbKind::Postgres => format!("{} {} '%{}'", qtxt, if neg { "NOT ILIKE" } else { "ILIKE" }, esc),
                        _ => format!("LOWER({}) {} LOWER('%{}')", qtxt, if neg { "NOT LIKE" } else { "LIKE" }, esc),
                    };
                    parts.push(cmp);
                }
            }
            FilterOperator::Between | FilterOperator::NotBetween => {
                let bounds: Vec<String> = raw
                    .split(|c| c == ',' || c == '，' || c == '~')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                if bounds.len() >= 2 {
                    if let (Some((lhs, a)), Some((_, b))) = (
                        format_typed_cmp(col, &bounds[0], kind),
                        format_typed_cmp(col, &bounds[1], kind),
                    ) {
                        let kw = if op == FilterOperator::Between { "BETWEEN" } else { "NOT BETWEEN" };
                        parts.push(format!("{} {} {} AND {}", lhs, kw, a, b));
                    }
                }
            }
            FilterOperator::InList | FilterOperator::NotInList => {
                let items = split_comma_tokens(raw);
                let mut lhs_opt: Option<String> = None;
                let mut lits = Vec::new();
                for it in &items {
                    if let Some((lhs, lit)) = format_typed_cmp(col, it, kind) {
                        lhs_opt.get_or_insert(lhs);
                        lits.push(lit);
                    }
                }
                if let Some(lhs) = lhs_opt {
                    if !lits.is_empty() {
                        let kw = if op == FilterOperator::InList { "IN" } else { "NOT IN" };
                        parts.push(format!("{} {} ({})", lhs, kw, lits.join(", ")));
                    }
                }
            }
            FilterOperator::Smart | FilterOperator::Custom => {}
        }
    }

    if parts.is_empty() {
        None
    } else if parts.len() == 1 {
        Some(parts.remove(0))
    } else {
        Some(parts.join(" OR "))
    }
}

fn has_explicit_bool_op(s: &str) -> bool {
    let words: Vec<&str> = s.split_whitespace().collect();
    if words.len() < 3 {
        return false;
    }
    words[1..words.len() - 1]
        .iter()
        .any(|w| w.eq_ignore_ascii_case("AND") || w.eq_ignore_ascii_case("OR"))
}

fn split_explicit_bool_ops(s: &str) -> (Vec<String>, Vec<&'static str>) {
    let mut segments = Vec::new();
    let mut ops = Vec::new();
    let mut current = Vec::new();

    for word in s.split_whitespace() {
        if word.eq_ignore_ascii_case("AND") && !current.is_empty() {
            segments.push(current.join(" "));
            current.clear();
            ops.push("AND");
        } else if word.eq_ignore_ascii_case("OR") && !current.is_empty() {
            segments.push(current.join(" "));
            current.clear();
            ops.push("OR");
        } else {
            current.push(word);
        }
    }
    if !current.is_empty() {
        segments.push(current.join(" "));
    }
    (segments, ops)
}

fn split_comma_tokens(raw: &str) -> Vec<String> {
    raw.split(|c| c == ',' || c == '，' || c == '、')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn parse_keyword_query(
    kind: DbKind,
    raw: &str,
    cols: &[&ColumnInfo],
    fuzzy: bool,
) -> Option<String> {
    let s = raw.trim();
    if s.is_empty() || cols.is_empty() {
        return None;
    }

    if has_explicit_bool_op(s) {
        let (segments, ops) = split_explicit_bool_ops(s);
        if segments.is_empty() {
            return None;
        }
        let mut expr: Option<String> = None;
        for (idx, seg) in segments.iter().enumerate() {
            let next = cond_for_segment(kind, seg, cols, fuzzy);
            if let Some(next_sql) = next {
                expr = match expr {
                    None => Some(next_sql),
                    Some(prev) => {
                        let op = ops.get(idx - 1).copied().unwrap_or("AND");
                        Some(format!("({}) {} ({})", prev, op, next_sql))
                    }
                };
            }
        }
        return expr;
    }

    if s.contains(',') || s.contains('，') || s.contains('、') {
        let tokens = split_comma_tokens(s);
        return cond_for_tokens(kind, &tokens, "OR", cols, fuzzy);
    }

    let tokens: Vec<String> = s.split_whitespace().map(|x| x.to_string()).collect();
    cond_for_tokens(kind, &tokens, "AND", cols, fuzzy)
}

fn cond_for_segment(
    kind: DbKind,
    raw: &str,
    cols: &[&ColumnInfo],
    fuzzy: bool,
) -> Option<String> {
    let tokens = split_comma_tokens(raw);
    if tokens.is_empty() {
        return None;
    }
    let join = if tokens.len() > 1 { "OR" } else { "AND" };
    cond_for_tokens(kind, &tokens, join, cols, fuzzy)
}

fn cond_for_tokens(
    kind: DbKind,
    tokens: &[String],
    join: &str,
    cols: &[&ColumnInfo],
    fuzzy: bool,
) -> Option<String> {
    let mut parts = Vec::new();
    for tok in tokens {
        if let Some(c) = token_cond(kind, tok, cols, fuzzy) {
            parts.push(c);
        }
    }
    if parts.is_empty() {
        None
    } else if parts.len() == 1 {
        Some(parts.remove(0))
    } else {
        Some(
            parts
                .into_iter()
                .map(|p| format!("({})", p))
                .collect::<Vec<_>>()
                .join(&format!(" {} ", join)),
        )
    }
}

fn safe_like_token(token: &str) -> String {
    token
        .chars()
        .filter(|&c| c != '%' && c != '_' && c != '\\')
        .collect()
}

pub fn escape_sql_str(s: &str, kind: DbKind) -> String {
    match kind {
        DbKind::MySql => s.replace('\\', "\\\\").replace('\'', "''"),
        _ => s.replace('\'', "''"),
    }
}

pub fn quote_ident(name: &str, kind: DbKind) -> String {
    match kind {
        DbKind::MySql => format!("`{}`", name.replace('`', "``")),
        _ => format!("\"{}\"", name.replace('"', "\"\"")),
    }
}

fn parse_bool_alias(token: &str) -> Option<bool> {
    let lower = token.to_lowercase();
    match lower.as_str() {
        "1" | "true" | "开" | "启用" | "已启用" | "上架" | "是" | "正常" => Some(true),
        "0" | "false" | "关" | "停用" | "未启用" | "下架" | "否" | "封禁" => Some(false),
        _ => None,
    }
}

fn number_fits_column(col: &ColumnInfo, token: &str) -> bool {
    let t = col.data_type.to_lowercase();
    if t.contains("smallint") || t.contains("int2") {
        return token.parse::<i16>().is_ok();
    }
    if t == "integer" || t == "int" || t.contains("int4") || t == "serial" {
        return token.parse::<i32>().is_ok();
    }
    if t.contains("bigint") || t.contains("int8") || t.contains("bigserial") {
        return token.parse::<i64>().is_ok();
    }
    if t.contains("tinyint") {
        return token.parse::<i16>().is_ok();
    }
    token.parse::<f64>().map(|v| v.is_finite()).unwrap_or(false)
}

fn token_cond(kind: DbKind, token: &str, cols: &[&ColumnInfo], fuzzy: bool) -> Option<String> {
    let mut parts = Vec::new();
    for col in cols {
        let qcol = quote_ident(&col.name, kind);
        if col.is_boolean_type() {
            if let Some(b) = parse_bool_alias(token) {
                let lit = match kind {
                    DbKind::Sqlite => if b { "1" } else { "0" },
                    _ => if b { "TRUE" } else { "FALSE" },
                };
                parts.push(format!("{} = {}", qcol, lit));
            }
            continue;
        }

        if col.is_numeric_type() {
            if number_fits_column(col, token) {
                parts.push(format!("{} = {}", qcol, token));
            }
            continue;
        }

        let is_text = col.is_text_like();
        if fuzzy {
            let safe = safe_like_token(token);
            if safe.is_empty() {
                continue;
            }
            let esc = escape_sql_str(&safe, kind);
            match kind {
                DbKind::Postgres => {
                    if is_text {
                        parts.push(format!("{} ILIKE '%{}%'", qcol, esc));
                    } else {
                        parts.push(format!("CAST({} AS TEXT) ILIKE '%{}%'", qcol, esc));
                    }
                }
                DbKind::MySql => {
                    if is_text {
                        parts.push(format!("LOWER({}) LIKE LOWER('%{}%')", qcol, esc));
                    } else {
                        parts.push(format!("LOWER(CAST({} AS CHAR)) LIKE LOWER('%{}%')", qcol, esc));
                    }
                }
                DbKind::Sqlite => {
                    parts.push(format!("LOWER(CAST({} AS TEXT)) LIKE LOWER('%{}%')", qcol, esc));
                }
                DbKind::Redis => {}
            }
        } else {
            let esc = escape_sql_str(token, kind);
            match kind {
                DbKind::Postgres => {
                    if is_text {
                        parts.push(format!("{} = '{}'", qcol, esc));
                    } else {
                        parts.push(format!("CAST({} AS TEXT) = '{}'", qcol, esc));
                    }
                }
                DbKind::MySql => {
                    if is_text {
                        parts.push(format!("{} = '{}'", qcol, esc));
                    } else {
                        parts.push(format!("CAST({} AS CHAR) = '{}'", qcol, esc));
                    }
                }
                DbKind::Sqlite => {
                    parts.push(format!("CAST({} AS TEXT) = '{}'", qcol, esc));
                }
                DbKind::Redis => {}
            }
        }
    }

    if parts.is_empty() {
        None
    } else if parts.len() == 1 {
        Some(parts.remove(0))
    } else {
        Some(parts.join(" OR "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_cols() -> Vec<ColumnInfo> {
        vec![
            ColumnInfo {
                name: "id".into(),
                data_type: "int4".into(),
                nullable: false,
                default_value: None,
                is_primary_key: true,
                is_auto_increment: true,
                comment: String::new(),
            },
            ColumnInfo {
                name: "name".into(),
                data_type: "varchar(128)".into(),
                nullable: false,
                default_value: None,
                is_primary_key: false,
                is_auto_increment: false,
                comment: String::new(),
            },
            ColumnInfo {
                name: "enabled".into(),
                data_type: "boolean".into(),
                nullable: false,
                default_value: None,
                is_primary_key: false,
                is_auto_increment: false,
                comment: String::new(),
            },
        ]
    }

    #[test]
    fn test_comma_or_and_space_and() {
        let cols = sample_cols();
        let chips = vec![SearchChip {
            field: "name".into(),
            field_label: "name".into(),
            op: FilterOperator::Smart,
            keyword: "张三，李四".into(),
        }];
        let sql = build_smart_where(DbKind::Postgres, &cols, &chips, "all", "", SearchMode::Fuzzy)
            .unwrap();
        assert!(sql.contains("\"name\" ILIKE '%张三%'"));
        assert!(sql.contains(" OR "));
        assert!(sql.contains("\"name\" ILIKE '%李四%'"));
    }

    #[test]
    fn test_pg_int4_overflow_guard() {
        let cols = sample_cols();
        let chips = vec![SearchChip {
            field: "id".into(),
            field_label: "id".into(),
            op: FilterOperator::Smart,
            keyword: "99999999999999".into(),
        }];
        let sql = build_smart_where(DbKind::Postgres, &cols, &chips, "all", "", SearchMode::Exact)
            .unwrap();
        assert_eq!(sql, "1 = 0");
    }

    #[test]
    fn test_chinese_bool_coercion() {
        let cols = sample_cols();
        let chips = vec![SearchChip {
            field: "enabled".into(),
            field_label: "enabled".into(),
            op: FilterOperator::Smart,
            keyword: "启用".into(),
        }];
        let sql = build_smart_where(DbKind::Postgres, &cols, &chips, "all", "", SearchMode::Fuzzy)
            .unwrap();
        assert_eq!(sql, "(\"enabled\" = TRUE)");
    }

    #[test]
    fn test_explicit_and_or_with_commas() {
        let cols = sample_cols();
        let chips = vec![SearchChip {
            field: "name".into(),
            field_label: "name".into(),
            op: FilterOperator::Smart,
            keyword: "foo,bar AND baz".into(),
        }];
        let sql = build_smart_where(DbKind::Postgres, &cols, &chips, "all", "", SearchMode::Exact)
            .unwrap();
        assert!(sql.contains("\"name\" = 'foo'"));
        assert!(sql.contains("OR"));
        assert!(sql.contains("\"name\" = 'bar'"));
        assert!(sql.contains("AND"));
        assert!(sql.contains("\"name\" = 'baz'"));
    }

    #[test]
    fn test_filter_operators_all() {
        let cols = sample_cols();
        let mut chips = Vec::new();
        push_search_chips_with_op(&mut chips, "id", "id", FilterOperator::Between, "10,100");
        push_search_chips_with_op(&mut chips, "name", "name", FilterOperator::IsNotNull, "");
        push_search_chips_with_op(&mut chips, "id", "id", FilterOperator::InList, "11,22,33");
        push_search_chips_with_op(&mut chips, "name", "name", FilterOperator::StartsWith, "张");
        push_search_chips_with_op(&mut chips, "all", "全部", FilterOperator::Custom, "id % 2 = 0");
        let sql = build_smart_where(DbKind::Postgres, &cols, &chips, "all", "", SearchMode::Fuzzy)
            .unwrap();
        assert!(sql.contains("\"id\" BETWEEN 10 AND 100"));
        assert!(sql.contains("\"name\" IS NOT NULL"));
        assert!(sql.contains("\"id\" IN (11, 22, 33)"));
        assert!(sql.contains("\"name\" ILIKE '张%'"));
        assert!(sql.contains("(id % 2 = 0)"));
    }

    #[test]
    fn test_chip_stacking_and_dedup_and_cap() {
        let mut chips = Vec::new();
        let (added, trunc) = push_search_chips(&mut chips, "all", "全部", "alpha beta alpha");
        assert_eq!(added, 2);
        assert!(!trunc);
        assert_eq!(chips.len(), 2);

        let (_, trunc2) = push_search_chips(
            &mut chips,
            "all",
            "全部",
            "c1 c2 c3 c4 c5 c6 c7 c8 c9 c10 c11 c12",
        );
        assert!(trunc2);
        assert_eq!(chips.len(), MAX_SEARCH_CHIPS);
    }

    #[test]
    fn test_pg_all_fields_eq_skips_temporal_and_numeric() {
        let cols = vec![
            ColumnInfo { name: "cid".into(), data_type: "bigint".into(), nullable: false, default_value: None, is_primary_key: true, is_auto_increment: true, comment: "课程ID".into() },
            ColumnInfo { name: "name".into(), data_type: "character varying(255)".into(), nullable: false, default_value: None, is_primary_key: false, is_auto_increment: false, comment: "课程名称".into() },
            ColumnInfo { name: "price".into(), data_type: "numeric(12,3)".into(), nullable: false, default_value: None, is_primary_key: false, is_auto_increment: false, comment: "价格".into() },
            ColumnInfo { name: "status".into(), data_type: "boolean".into(), nullable: false, default_value: None, is_primary_key: false, is_auto_increment: false, comment: "状态".into() },
            ColumnInfo { name: "addtime".into(), data_type: "timestamp with time zone".into(), nullable: true, default_value: None, is_primary_key: false, is_auto_increment: false, comment: "创建时间".into() },
            ColumnInfo { name: "extra".into(), data_type: "jsonb".into(), nullable: true, default_value: None, is_primary_key: false, is_auto_increment: false, comment: "扩展".into() },
        ];
        let mut chips = Vec::new();
        push_search_chips_with_op(&mut chips, "all", "全部", FilterOperator::Eq, "学习通");
        let sql = build_smart_where(DbKind::Postgres, &cols, &chips, "all", "", SearchMode::Exact).unwrap();
        assert!(sql.contains("\"name\" = '学习通'"), "sql={}", sql);
        assert!(!sql.contains("\"cid\""), "should skip bigint! sql={}", sql);
        assert!(!sql.contains("\"price\""), "should skip numeric! sql={}", sql);
        assert!(!sql.contains("\"status\""), "should skip boolean! sql={}", sql);
        assert!(!sql.contains("\"addtime\""), "should skip timestamptz! sql={}", sql);
        assert!(sql.contains("CAST(\"extra\" AS TEXT) = '学习通'"), "jsonb safely cast! sql={}", sql);

        // And temporal comparison with a real date literal MUST still work!
        let mut chips2 = Vec::new();
        push_search_chips_with_op(&mut chips2, "addtime", "addtime", FilterOperator::Ge, "2026-01-01");
        let sql2 = build_smart_where(DbKind::Postgres, &cols, &chips2, "all", "", SearchMode::Exact).unwrap();
        assert!(sql2.contains("\"addtime\" >= '2026-01-01'"), "sql2={}", sql2);
    }
}
