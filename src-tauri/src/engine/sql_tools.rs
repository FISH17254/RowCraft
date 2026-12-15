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

/// Split a multi-statement SQL script cleanly into individual executable statements,
/// properly respecting string literals, comments, quoted identifiers, and PG $$ blocks.
pub fn split_sql_statements(script: &str) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = script.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut start = 0;
    let mut in_single = false;
    let mut in_double = false;
    let mut in_backtick = false;
    let mut in_dollar = false;

    while i < len {
        let b = bytes[i];
        if !in_single && !in_double && !in_backtick && !in_dollar {
            // Line comment
            if b == b'-' && i + 1 < len && bytes[i + 1] == b'-' {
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
            // PG $$ dollar-quoted block
            if b == b'$' && i + 1 < len && bytes[i + 1] == b'$' {
                in_dollar = true;
                i += 2;
                continue;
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
                in_backtick = false;
            }
        } else if in_dollar {
            if b == b'$' && i + 1 < len && bytes[i + 1] == b'$' {
                in_dollar = false;
                i += 2;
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

/// Clean SQL pretty formatter (uppercases keywords and breaks major clauses onto lines).
pub fn format_sql(src: &str) -> String {
    let major_breaks = [
        "SELECT", "FROM", "WHERE", "LEFT JOIN", "RIGHT JOIN", "INNER JOIN", "FULL JOIN", "JOIN",
        "GROUP BY", "HAVING", "ORDER BY", "LIMIT", "OFFSET", "UNION", "VALUES", "SET", "RETURNING",
    ];
    let mut normalized = String::with_capacity(src.len() + 32);
    let tokens = tokenize_sql(src);
    let mut last_was_space = false;

    for tok in &tokens {
        let slice = &src[tok.range.clone()];
        match tok.kind {
            SqlTokenKind::Keyword => {
                normalized.push_str(&slice.to_ascii_uppercase());
                last_was_space = false;
            }
            SqlTokenKind::Normal if slice.chars().all(|c| c.is_whitespace()) => {
                if !last_was_space {
                    normalized.push(' ');
                    last_was_space = true;
                }
            }
            _ => {
                normalized.push_str(slice);
                last_was_space = false;
            }
        }
    }

    let mut result = normalized.trim().to_string();
    for kw in major_breaks {
        let needle = format!(" {} ", kw);
        let replacement = format!("\n{} ", kw);
        result = result.replace(&needle, &replacement);
    }
    result = result.replace(" AND ", "\n  AND ");
    result = result.replace(" OR ", "\n  OR ");
    result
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
            SELECT 'hello;world' AS a;
            UPDATE users SET name = 'a''b;c' WHERE id = 1;
            SELECT 2
        "#;
        let stmts = split_sql_statements(script);
        assert_eq!(stmts.len(), 3);
        assert!(stmts[0].contains("'hello;world'"));
        assert!(stmts[1].contains("UPDATE users"));
        assert_eq!(stmts[2], "SELECT 2");
    }

    #[test]
    fn test_format_sql() {
        let formatted = format_sql("select id, name from users where id > 10 and status = 'ok' order by id desc limit 20");
        assert!(formatted.starts_with("SELECT id, name\nFROM users\nWHERE id > 10\n  AND status = 'ok'"));
    }
}
