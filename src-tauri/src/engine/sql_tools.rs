use crate::model::{ColumnInfo, TableMeta};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqlTokenKind {
    Keyword,
    Type,
    Function,
    StringLit,
    Number,
    Comment,
    Operator,
    Identifier,
    Normal,
}

#[derive(Debug, Clone)]
pub struct SqlToken {
    pub kind: SqlTokenKind,
    pub range: std::ops::Range<usize>,
}

const SQL_KEYWORDS: &[&str] = &[
    "SELECT", "FROM", "WHERE", "INSERT", "INTO", "VALUES", "UPDATE", "SET", "DELETE", "CREATE",
    "ALTER", "DROP", "TABLE", "VIEW", "INDEX", "TRIGGER", "FUNCTION", "PROCEDURE", "DATABASE",
    "SCHEMA", "PRIMARY", "KEY", "FOREIGN", "REFERENCES", "NOT", "NULL", "DEFAULT", "UNIQUE",
    "CHECK", "CONSTRAINT", "AUTO_INCREMENT", "AUTOINCREMENT", "SERIAL", "BIGSERIAL", "JOIN",
    "INNER", "LEFT", "RIGHT", "FULL", "OUTER", "CROSS", "ON", "USING", "GROUP", "BY", "HAVING",
    "ORDER", "ASC", "DESC", "LIMIT", "OFFSET", "UNION", "ALL", "DISTINCT", "AS", "AND", "OR",
    "IN", "IS", "LIKE", "ILIKE", "BETWEEN", "EXISTS", "CASE", "WHEN", "THEN", "ELSE", "END",
    "BEGIN", "COMMIT", "ROLLBACK", "TRANSACTION", "EXPLAIN", "ANALYZE", "WITH", "RECURSIVE",
    "RETURNING", "CONFLICT", "DO", "NOTHING", "TRUNCATE", "PRAGMA", "SHOW", "DESCRIBE", "USE",
    "TRUE", "FALSE", "CAST", "OVER", "PARTITION", "WINDOW", "IF", "ADD", "COLUMN", "RENAME", "TO",
];

const SQL_TYPES: &[&str] = &[
    "INT", "INT2", "INT4", "INT8", "INTEGER", "BIGINT", "SMALLINT", "TINYINT", "NUMERIC",
    "DECIMAL", "FLOAT", "FLOAT4", "FLOAT8", "DOUBLE", "REAL", "VARCHAR", "CHAR", "TEXT", "CLOB",
    "BLOB", "BYTEA", "BOOL", "BOOLEAN", "DATE", "TIME", "TIMESTAMP", "TIMESTAMPTZ", "DATETIME",
    "JSON", "JSONB", "UUID", "XML",
];

const SQL_FUNCTIONS: &[&str] = &[
    "COUNT", "SUM", "AVG", "MIN", "MAX", "COALESCE", "NULLIF", "LOWER", "UPPER", "TRIM", "LENGTH",
    "SUBSTR", "SUBSTRING", "CONCAT", "REPLACE", "NOW", "CURRENT_TIMESTAMP", "CURRENT_DATE",
    "ROUND", "ABS", "FLOOR", "CEIL", "ROW_NUMBER", "RANK", "DENSE_RANK", "LAG", "LEAD",
    "JSON_BUILD_OBJECT", "JSONB_EXTRACT_PATH_TEXT", "TO_CHAR", "DATE_TRUNC", "IFNULL",
];

/// Tokenize SQL text for fast zero-allocation-style syntax highlighting in egui.
pub fn tokenize_sql(src: &str) -> Vec<SqlToken> {
    let mut tokens = Vec::new();
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        let b = bytes[i];
        // Line comment --
        if b == b'-' && i + 1 < len && bytes[i + 1] == b'-' {
            let start = i;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            tokens.push(SqlToken {
                kind: SqlTokenKind::Comment,
                range: start..i,
            });
            continue;
        }
        // Block comment /* ... */
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            let start = i;
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            tokens.push(SqlToken {
                kind: SqlTokenKind::Comment,
                range: start..i,
            });
            continue;
        }
        // Single-quoted string literal
        if b == b'\'' {
            let start = i;
            i += 1;
            while i < len {
                if bytes[i] == b'\'' {
                    if i + 1 < len && bytes[i + 1] == b'\'' {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                    continue;
                }
                i += 1;
            }
            tokens.push(SqlToken {
                kind: SqlTokenKind::StringLit,
                range: start..i,
            });
            continue;
        }
        // Quoted identifier "..." or `...`
        if b == b'"' || b == b'`' {
            let quote = b;
            let start = i;
            i += 1;
            while i < len {
                if bytes[i] == quote {
                    if i + 1 < len && bytes[i + 1] == quote {
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                i += 1;
            }
            tokens.push(SqlToken {
                kind: SqlTokenKind::Identifier,
                range: start..i,
            });
            continue;
        }
        // Number
        if b.is_ascii_digit() {
            let start = i;
            while i < len && (bytes[i].is_ascii_digit() || bytes[i] == b'.') {
                i += 1;
            }
            tokens.push(SqlToken {
                kind: SqlTokenKind::Number,
                range: start..i,
            });
            continue;
        }
        // Word (ASCII identifier/keyword)
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &src[start..i];
            let upper = word.to_ascii_uppercase();
            let kind = if SQL_KEYWORDS.contains(&upper.as_str()) {
                SqlTokenKind::Keyword
            } else if SQL_TYPES.contains(&upper.as_str()) {
                SqlTokenKind::Type
            } else if SQL_FUNCTIONS.contains(&upper.as_str()) {
                SqlTokenKind::Function
            } else {
                SqlTokenKind::Normal
            };
            tokens.push(SqlToken {
                kind,
                range: start..i,
            });
            continue;
        }
        // Operators
        if matches!(
            b,
            b'=' | b'<' | b'>' | b'!' | b'+' | b'-' | b'*' | b'/' | b'%' | b'|' | b':' | b';'
        ) {
            let start = i;
            i += 1;
            tokens.push(SqlToken {
                kind: SqlTokenKind::Operator,
                range: start..i,
            });
            continue;
        }
        // Other (including multi-byte UTF-8 CJK characters and whitespace)
        let start = i;
        let ch = src[i..].chars().next().unwrap();
        i += ch.len_utf8();
        tokens.push(SqlToken {
            kind: SqlTokenKind::Normal,
            range: start..i,
        });
    }

    tokens
}

/// Parse an opening PostgreSQL dollar-quote tag (`$$` or `$tag$`) starting at `bytes[i] == b'$'`.
fn parse_dollar_tag(bytes: &[u8], i: usize) -> Option<&[u8]> {
    if bytes.get(i) != Some(&b'$') {
        return None;
    }
    let mut j = i + 1;
    if bytes.get(j) == Some(&b'$') {
        return Some(&bytes[i..=j]);
    }
    if j < bytes.len() && (bytes[j].is_ascii_alphabetic() || bytes[j] == b'_') {
        j += 1;
        while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_') {
            j += 1;
        }
        if bytes.get(j) == Some(&b'$') {
            return Some(&bytes[i..=j]);
        }
    }
    None
}

/// Strip leading SQL whitespace, `--` / `#` line comments, `/* ... */` block comments, and leading `(`.
pub fn statement_returns_rows(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    loop {
        while i < len && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i + 1 < len && bytes[i] == b'-' && bytes[i + 1] == b'-' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i < len && bytes[i] == b'#' {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if i + 1 < len && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            continue;
        }
        if i < len && bytes[i] == b'(' {
            i += 1;
            continue;
        }
        break;
    }
    let start = i;
    while i < len && (bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
        i += 1;
    }
    let kw = sql[start..i].to_ascii_uppercase();
    matches!(
        kw.as_str(),
        "SELECT" | "SHOW" | "DESCRIBE" | "DESC" | "EXPLAIN" | "WITH" | "TABLE" | "VALUES" | "PRAGMA"
    )
}

/// Split a multi-statement SQL script cleanly into individual executable statements,
/// properly respecting string literals, `--`/`#`/`/* */` comments, quoted identifiers,
/// and PostgreSQL `$$` / `$tag$` dollar-quoted blocks.
pub fn split_sql_statements(script: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = script.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut start = 0;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_backtick = false;
    let mut dollar_tag: Option<Vec<u8>> = None;

    while i < len {
        let b = bytes[i];
        if !in_single && !in_double && !in_backtick && dollar_tag.is_none() {
            // Line comment -- or MySQL #
            if (b == b'-' && i + 1 < len && bytes[i + 1] == b'-') || b == b'#' {
                while i < len && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            // Block comment
            if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                i += 2;
                while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(len);
                continue;
            }
            // PG $$ or $tag$ dollar-quoted block
            if b == b'$' {
                if let Some(tag) = parse_dollar_tag(bytes, i) {
                    i += tag.len();
                    dollar_tag = Some(tag.to_vec());
                    continue;
                }
            }
            if b == b'\'' {
                in_single = true;
                i += 1;
                continue;
            }
            if b == b'"' {
                in_double = true;
                i += 1;
                continue;
            }
            if b == b'`' {
                in_backtick = true;
                i += 1;
                continue;
            }
            if b == b';' {
                let stmt = script[start..i].trim();
                if !stmt.is_empty() {
                    out.push(stmt.to_string());
                }
                i += 1;
                start = i;
                continue;
            }
        } else if in_single {
            if b == b'\\' && i + 1 < len {
                i += 2;
                continue;
            }
            if b == b'\'' {
                if i + 1 < len && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_single = false;
            }
        } else if in_double {
            if b == b'"' {
                if i + 1 < len && bytes[i + 1] == b'"' {
                    i += 2;
                    continue;
                }
                in_double = false;
            }
        } else if in_backtick {
            if b == b'`' {
                if i + 1 < len && bytes[i + 1] == b'`' {
                    i += 2;
                    continue;
                }
                in_backtick = false;
            }
        } else if let Some(ref tag) = dollar_tag {
            if bytes[i..].starts_with(tag) {
                i += tag.len();
                dollar_tag = None;
                continue;
            }
        }
        i += 1;
    }

    if start < len {
        let tail = script[start..].trim();
        if !tail.is_empty() {
            out.push(tail.to_string());
        }
    }
    out
}

/// Token-aware SQL pretty formatter: uppercases SQL keywords and breaks major clauses onto lines
/// WITHOUT ever modifying content inside string literals, quoted identifiers, or comments!
pub fn format_sql(src: &str) -> String {
    let tokens = tokenize_sql(src);
    let mut out = String::with_capacity(src.len() + 32);
    let mut last_was_space = true;
    let mut prev_kw = String::new();

    // Precompute next non-whitespace keyword upper for compound clauses (GROUP BY, ORDER BY, LEFT JOIN...)
    let next_word = |from: usize| -> Option<String> {
        for t in &tokens[from..] {
            let s = &src[t.range.clone()];
            if t.kind == SqlTokenKind::Normal && s.chars().all(|c| c.is_whitespace()) {
                continue;
            }
            return Some(s.to_ascii_uppercase());
        }
        None
    };

    for (idx, tok) in tokens.iter().enumerate() {
        let slice = &src[tok.range.clone()];
        match tok.kind {
            SqlTokenKind::Normal if slice.chars().all(|c| c.is_whitespace()) => {
                if !last_was_space && !out.ends_with('\n') {
                    out.push(' ');
                    last_was_space = true;
                }
            }
            SqlTokenKind::Keyword => {
                let up = slice.to_ascii_uppercase();
                let is_join_prefix = matches!(up.as_str(), "LEFT" | "RIGHT" | "INNER" | "FULL" | "CROSS")
                    && next_word(idx + 1).as_deref() == Some("JOIN");
                let is_break_kw = matches!(
                    up.as_str(),
                    "SELECT" | "FROM" | "WHERE" | "GROUP" | "HAVING" | "ORDER" | "LIMIT" | "OFFSET"
                        | "UNION" | "VALUES" | "SET" | "RETURNING"
                ) || is_join_prefix
                    || (up == "JOIN"
                        && !matches!(prev_kw.as_str(), "LEFT" | "RIGHT" | "INNER" | "FULL" | "CROSS" | "OUTER"));

                if !out.is_empty() {
                    if is_break_kw {
                        while out.ends_with(' ') {
                            out.pop();
                        }
                        if !out.ends_with('\n') {
                            out.push('\n');
                        }
                    } else if matches!(up.as_str(), "AND" | "OR") {
                        while out.ends_with(' ') {
                            out.pop();
                        }
                        if !out.ends_with('\n') {
                            out.push('\n');
                        }
                        out.push_str("  ");
                    }
                }
                out.push_str(&up);
                last_was_space = false;
                prev_kw = up;
            }
            SqlTokenKind::Comment => {
                out.push_str(slice);
                if slice.starts_with("--") && !out.ends_with('\n') {
                    out.push('\n');
                    last_was_space = true;
                } else {
                    last_was_space = false;
                }
            }
            _ => {
                out.push_str(slice);
                last_was_space = false;
                if tok.kind != SqlTokenKind::Normal || !slice.chars().all(|c| c.is_whitespace()) {
                    prev_kw.clear();
                }
            }
        }
    }
    out.trim().to_string()
}

/// Suggest autocomplete items given the word prefix before the cursor + current schema tables/columns.
pub fn autocomplete_candidates(
    prefix: &str,
    tables: &[TableMeta],
    columns: &[ColumnInfo],
) -> Vec<(String, &'static str)> {
    let p = prefix.trim().to_ascii_lowercase();
    if p.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();

    for t in tables {
        if t.name.to_ascii_lowercase().starts_with(&p) {
            out.push((t.name.clone(), "表"));
        }
    }
    for c in columns {
        if c.name.to_ascii_lowercase().starts_with(&p) {
            out.push((c.name.clone(), "列"));
        }
    }
    for kw in SQL_KEYWORDS {
        if kw.to_ascii_lowercase().starts_with(&p) {
            out.push(((*kw).to_string(), "关键字"));
        }
    }
    for f in SQL_FUNCTIONS {
        if f.to_ascii_lowercase().starts_with(&p) {
            out.push((format!("{}()", f), "函数"));
        }
    }
    out.truncate(12);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_split_sql_statements() {
        let script = r#"
            -- comment with ; inside
            # mysql hash comment with ; inside
            SELECT 'hello;world' AS a;
            CREATE FUNCTION f() RETURNS int LANGUAGE plpgsql AS $body$
            BEGIN
                RETURN 1;
            END;
            $body$;
            UPDATE users SET name = 'a''b;c' WHERE id = 1;
            SELECT 2
        "#;
        let stmts = split_sql_statements(script);
        assert_eq!(stmts.len(), 4);
        assert!(stmts[0].contains("'hello;world'"));
        assert!(stmts[1].contains("$body$") && stmts[1].contains("RETURN 1;"));
        assert!(stmts[2].contains("UPDATE users"));
        assert_eq!(stmts[3], "SELECT 2");
    }

    #[test]
    fn test_statement_returns_rows_with_leading_comments() {
        assert!(statement_returns_rows("-- header comment\n/* block */ SELECT 1"));
        assert!(statement_returns_rows("# mysql comment\nSHOW TABLES;"));
        assert!(statement_returns_rows("  (SELECT 1 UNION SELECT 2)"));
        assert!(!statement_returns_rows("-- comment\nUPDATE users SET a = 1"));
    }

    #[test]
    fn test_format_sql() {
        let formatted = format_sql("select id, name from users where id > 10 and title = 'Tom AND Jerry OR Bob' order by id desc limit 20");
        assert!(
            formatted.starts_with("SELECT id, name\nFROM users\nWHERE id > 10\n  AND title = 'Tom AND Jerry OR Bob'\nORDER BY id DESC\nLIMIT 20"),
            "formatted=\n{}",
            formatted
        );
    }
}

// Keep equal sort values in the same deterministic order across LIMIT/OFFSET pages.
pub fn stable_order(columns: &[crate::model::ColumnInfo], sort: Option<&str>, desc: bool,
                    kind: crate::model::DbKind) -> String {
    let dir = if desc { "DESC" } else { "ASC" };
    let parts: Vec<_> = sort.into_iter()
        .chain(columns.iter().filter(|c| c.is_primary_key && Some(c.name.as_str()) != sort)
            .map(|c| c.name.as_str()))
        .map(|name| format!("{} {}", super::smart_search::quote_ident(name, kind), dir))
        .collect();
    if parts.is_empty() { String::new() } else { format!(" ORDER BY {}", parts.join(", ")) }
}
