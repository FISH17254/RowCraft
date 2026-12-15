use crate::model::{
    ConnectionConfig, RedisBatchOp, RedisBatchOpKind, RedisKeyDetail, RedisKeyInfo, RedisValue,
};
use anyhow::{anyhow, Result};
use redis::aio::MultiplexedConnection;
use std::time::Instant;

pub struct RedisSession {
    pub conn: MultiplexedConnection,
    pub db_index: i64,
}

impl RedisSession {
    pub async fn connect(cfg: &ConnectionConfig, db_override: Option<i64>) -> Result<Self> {
        let db = db_override.unwrap_or(cfg.redis_db);
        let auth = if !cfg.password.is_empty() {
            if !cfg.username.is_empty() {
                format!("{}:{}@", cfg.username, cfg.password)
            } else {
                format!(":{}@", cfg.password)
            }
        } else {
            String::new()
        };
        let url = format!("redis://{}{}:{}/{}", auth, cfg.host, cfg.port, db);
        let client = redis::Client::open(url)
            .map_err(|e| anyhow!("Redis URL 无效: {}", e))?;
        let conn = tokio::time::timeout(
            std::time::Duration::from_secs(6),
            client.get_multiplexed_async_connection(),
        )
        .await
        .map_err(|_| anyhow!("Redis 连接超时 ({}:{})", cfg.host, cfg.port))?
        .map_err(|e| anyhow!("Redis 连接失败: {}", e))?;

        Ok(Self { conn, db_index: db })
    }

    pub async fn test_connection(cfg: &ConnectionConfig) -> Result<String> {
        let mut sess = Self::connect(cfg, None).await?;
        let pong: String = redis::cmd("PING")
            .query_async(&mut sess.conn)
            .await
            .map_err(|e| anyhow!("Redis PING 失败: {}", e))?;
        let info: String = redis::cmd("INFO")
            .arg("server")
            .query_async(&mut sess.conn)
            .await
            .unwrap_or_default();
        let ver = info
            .lines()
            .find(|l| l.starts_with("redis_version:"))
            .map(|l| l.trim().to_string())
            .unwrap_or_else(|| pong);
        Ok(ver)
    }

    pub async fn server_info(&mut self) -> Result<String> {
        let info: String = redis::cmd("INFO")
            .query_async(&mut self.conn)
            .await
            .map_err(|e| anyhow!("INFO 失败: {}", e))?;
        Ok(info)
    }

    pub async fn scan_keys(&mut self, pattern: &str, limit: usize) -> Result<Vec<RedisKeyInfo>> {
        let pat = if pattern.trim().is_empty() {
            "*".to_string()
        } else if !pattern.contains('*') && !pattern.contains('?') {
            format!("*{}*", pattern.trim())
        } else {
            pattern.trim().to_string()
        };

        let mut cursor: u64 = 0;
        let mut keys: Vec<String> = Vec::new();
        loop {
            let (next_cursor, batch): (u64, Vec<String>) = redis::cmd("SCAN")
                .arg(cursor)
                .arg("MATCH")
                .arg(&pat)
                .arg("COUNT")
                .arg(200)
                .query_async(&mut self.conn)
                .await
                .map_err(|e| anyhow!("Redis SCAN 失败: {}", e))?;
            keys.extend(batch);
            cursor = next_cursor;
            if cursor == 0 || keys.len() >= limit {
                break;
            }
        }
        keys.truncate(limit);
        keys.sort();
        if keys.is_empty() {
            return Ok(Vec::new());
        }

        // Fetch TYPE + TTL for all keys in ONE single Redis pipeline!
        let mut pipe = redis::pipe();
        for k in &keys {
            pipe.cmd("TYPE").arg(k);
            pipe.cmd("TTL").arg(k);
        }
        let values: Vec<redis::Value> = pipe
            .query_async(&mut self.conn)
            .await
            .map_err(|e| anyhow!("Redis Pipeline 获取元数据失败: {}", e))?;

        let mut out = Vec::with_capacity(keys.len());
        for (i, k) in keys.into_iter().enumerate() {
            let ktype = values
                .get(i * 2)
                .map(redis_val_to_string)
                .unwrap_or_else(|| "unknown".into());
            let ttl = values
                .get(i * 2 + 1)
                .and_then(|v| match v {
                    redis::Value::Int(n) => Some(*n),
                    _ => None,
                })
                .unwrap_or(-1);
            out.push(RedisKeyInfo {
                key: k,
                key_type: ktype,
                ttl,
                size: 0,
            });
        }
        Ok(out)
    }

    pub async fn get_key_detail(&mut self, key: &str) -> Result<RedisKeyDetail> {
        let key_type: String = redis::cmd("TYPE")
            .arg(key)
            .query_async(&mut self.conn)
            .await?;
        let ttl: i64 = redis::cmd("TTL").arg(key).query_async(&mut self.conn).await?;

        let value = match key_type.as_str() {
            "string" => {
                let s: String = redis::cmd("GET")
                    .arg(key)
                    .query_async(&mut self.conn)
                    .await
                    .unwrap_or_default();
                RedisValue::String(s)
            }
            "hash" => {
                let pairs: Vec<(String, String)> = redis::cmd("HGETALL")
                    .arg(key)
                    .query_async(&mut self.conn)
                    .await
                    .unwrap_or_default();
                RedisValue::Hash(pairs)
            }
            "list" => {
                let items: Vec<String> = redis::cmd("LRANGE")
                    .arg(key)
                    .arg(0)
                    .arg(500)
                    .query_async(&mut self.conn)
                    .await
                    .unwrap_or_default();
                RedisValue::List(items)
            }
            "set" => {
                let items: Vec<String> = redis::cmd("SMEMBERS")
                    .arg(key)
                    .query_async(&mut self.conn)
                    .await
                    .unwrap_or_default();
                RedisValue::Set(items)
            }
            "zset" => {
                let items: Vec<(String, f64)> = redis::cmd("ZRANGE")
                    .arg(key)
                    .arg(0)
                    .arg(500)
                    .arg("WITHSCORES")
                    .query_async(&mut self.conn)
                    .await
                    .unwrap_or_default();
                RedisValue::ZSet(items)
            }
            other => RedisValue::Unknown(format!("({})", other)),
        };

        Ok(RedisKeyDetail {
            key: key.to_string(),
            key_type,
            ttl,
            value,
        })
    }

    /// True Redis PIPELINE batch writer (sends N operations in 1 single network round-trip!).
    pub async fn apply_batch_pipeline(&mut self, ops: &[RedisBatchOp]) -> Result<(usize, u128)> {
        if ops.is_empty() {
            return Ok((0, 0));
        }
        let start = Instant::now();
        let mut pipe = redis::pipe();
        pipe.atomic();
        for op in ops {
            match op.op {
                RedisBatchOpKind::SetString => {
                    if let Some(ttl) = op.ttl.filter(|&t| t > 0) {
                        pipe.cmd("SET").arg(&op.key).arg(&op.value).arg("EX").arg(ttl);
                    } else {
                        pipe.cmd("SET").arg(&op.key).arg(&op.value);
                    }
                }
                RedisBatchOpKind::SetHashField => {
                    pipe.cmd("HSET").arg(&op.key).arg(&op.field).arg(&op.value);
                }
                RedisBatchOpKind::DeleteKey => {
                    pipe.cmd("DEL").arg(&op.key);
                }
                RedisBatchOpKind::ExpireKey => {
                    if let Some(ttl) = op.ttl {
                        if ttl < 0 {
                            pipe.cmd("PERSIST").arg(&op.key);
                        } else {
                            pipe.cmd("EXPIRE").arg(&op.key).arg(ttl);
                        }
                    }
                }
            }
        }
        let _: Vec<redis::Value> = pipe
            .query_async(&mut self.conn)
            .await
            .map_err(|e| anyhow!("Redis Pipeline 批量写入失败: {}", e))?;
        Ok((ops.len(), start.elapsed().as_millis()))
    }

    /// Execute raw Redis CLI command line (supports quoted arguments).
    pub async fn run_cli_command(&mut self, line: &str) -> Result<(String, u128)> {
        let start = Instant::now();
        let args = split_cli_args(line);
        if args.is_empty() {
            return Ok((String::new(), 0));
        }
        let mut cmd = redis::cmd(&args[0]);
        for arg in &args[1..] {
            cmd.arg(arg);
        }
        let val: redis::Value = cmd
            .query_async(&mut self.conn)
            .await
            .map_err(|e| anyhow!("Redis 错误: {}", e))?;
        Ok((format_redis_value(&val, 0), start.elapsed().as_millis()))
    }
}

fn split_cli_args(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_quote: Option<char> = None;
    for ch in input.chars() {
        match in_quote {
            Some(q) if ch == q => {
                in_quote = None;
            }
            Some(_) => cur.push(ch),
            None if ch == '"' || ch == '\'' => {
                in_quote = Some(ch);
            }
            None if ch.is_whitespace() => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            None => cur.push(ch),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn redis_val_to_string(v: &redis::Value) -> String {
    match v {
        redis::Value::Nil => "(nil)".into(),
        redis::Value::Int(i) => i.to_string(),
        redis::Value::BulkString(b) => String::from_utf8_lossy(b).into_owned(),
        redis::Value::SimpleString(s) => s.clone(),
        redis::Value::Okay => "OK".into(),
        other => format!("{:?}", other),
    }
}

fn format_redis_value(v: &redis::Value, indent: usize) -> String {
    let pad = "  ".repeat(indent);
    match v {
        redis::Value::Nil => format!("{}(nil)", pad),
        redis::Value::Int(i) => format!("{}(integer) {}", pad, i),
        redis::Value::BulkString(b) => format!("{}\"{}\"", pad, String::from_utf8_lossy(b)),
        redis::Value::SimpleString(s) => format!("{}{}", pad, s),
        redis::Value::Okay => format!("{}OK", pad),
        redis::Value::Array(items) => {
            if items.is_empty() {
                format!("{}(empty array)", pad)
            } else {
                items
                    .iter()
                    .enumerate()
                    .map(|(i, item)| {
                        format!("{}{}) {}", pad, i + 1, format_redis_value(item, indent + 1).trim_start())
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            }
        }
        other => format!("{}{:?}", pad, other),
    }
}
