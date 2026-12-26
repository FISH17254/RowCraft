use crate::engine::mysql::MySqlSession;
use crate::engine::postgres::PgSession;
use crate::engine::redis_driver::RedisSession;
use crate::engine::ssh_tunnel::{SshFingerprint, SshTunnel};
use crate::model::{CellValue, ConnectionConfig, TableSchemaDetail, TlsMode};
use anyhow::Result;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex as AsyncMutex;

#[derive(Debug, Clone, PartialEq, Eq)]
struct ConnFingerprint {
    host: String,
    port: u16,
    username: String,
    password: String,
    tls_mode: TlsMode,
    tls_ca_cert: String,
    tls_accept_invalid_certs: bool,
    ssh_enabled: bool,
    ssh: Option<SshFingerprint>,
}

impl ConnFingerprint {
    fn from_cfg(cfg: &ConnectionConfig) -> Self {
        Self {
            host: cfg.host.clone(),
            port: cfg.port,
            username: cfg.username.clone(),
            password: cfg.password.clone(),
            tls_mode: cfg.tls_mode,
            tls_ca_cert: cfg.tls_ca_cert.clone(),
            tls_accept_invalid_certs: cfg.tls_accept_invalid_certs,
            ssh_enabled: cfg.ssh_enabled,
            ssh: if cfg.ssh_enabled {
                Some(SshFingerprint::from_cfg(cfg))
            } else {
                None
            },
        }
    }
}

pub struct CachedTabData {
    pub page_id: uuid::Uuid,
    pub sort_index: usize,
    pub filter_sql: Option<String>,
    pub custom_filter: bool,
    pub origin: (String, String, String, String), // connection, database, schema, table
    pub detail: TableSchemaDetail,
    pub rows: Vec<Vec<CellValue>>,
}

/// Persistent connection pool + pure-Rust SSH tunnel pool + per-tab row cache
/// for instant 500k-row virtual scrolling & native zero-copy `.xlsx`/`.csv` export!
pub struct AppBackendState {
    ssh: AsyncMutex<HashMap<String, (SshFingerprint, Arc<SshTunnel>)>>,
    pg: AsyncMutex<HashMap<(String, String), (ConnFingerprint, Arc<PgSession>)>>,
    mysql: AsyncMutex<HashMap<(String, String), (ConnFingerprint, Arc<AsyncMutex<MySqlSession>>)>>,
    redis: AsyncMutex<HashMap<(String, i64), (ConnFingerprint, Arc<AsyncMutex<RedisSession>>)>>,
    pub tab_cache: AsyncMutex<HashMap<String, CachedTabData>>,
}

impl AppBackendState {
    pub fn new() -> Self {
        Self {
            ssh: AsyncMutex::new(HashMap::new()),
            pg: AsyncMutex::new(HashMap::new()),
            mysql: AsyncMutex::new(HashMap::new()),
            redis: AsyncMutex::new(HashMap::new()),
            tab_cache: AsyncMutex::new(HashMap::new()),
        }
    }

    pub async fn resolve_cfg(&self, cfg: &ConnectionConfig) -> Result<ConnectionConfig> {
        if !cfg.ssh_enabled {
            return Ok(cfg.clone());
        }
        let fp = SshFingerprint::from_cfg(cfg);
        {
            let map = self.ssh.lock().await;
            if let Some((cached_fp, tun)) = map.get(&cfg.id) {
                if *cached_fp == fp && tun.is_alive() {
                    return Ok(tun.rewrite_cfg(cfg));
                }
            }
        }
        let fresh = Arc::new(SshTunnel::connect(cfg).await?);
        let rewritten = fresh.rewrite_cfg(cfg);
        let mut map = self.ssh.lock().await;
        map.insert(cfg.id.clone(), (fp, fresh));
        Ok(rewritten)
    }

    async fn evict_dead_ssh(&self, conn_id: &str) {
        let mut map = self.ssh.lock().await;
        if let Some((_, tun)) = map.get(conn_id) {
            if !tun.is_alive() {
                map.remove(conn_id);
            }
        }
    }

    fn pg_effective_db(cfg: &ConnectionConfig, db_override: Option<&str>) -> String {
        db_override
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                if cfg.database.is_empty() {
                    "postgres"
                } else {
                    cfg.database.as_str()
                }
            })
            .to_string()
    }

    fn mysql_effective_db(cfg: &ConnectionConfig, db_override: Option<&str>) -> String {
        db_override
            .filter(|s| !s.is_empty())
            .unwrap_or(cfg.database.as_str())
            .to_string()
    }

    pub async fn get_pg(
        &self,
        cfg: &ConnectionConfig,
        db_override: Option<&str>,
    ) -> Result<(Arc<PgSession>, bool)> {
        let db = Self::pg_effective_db(cfg, db_override);
        let key = (cfg.id.clone(), db.clone());
        let fp = ConnFingerprint::from_cfg(cfg);
        let ssh_ok = if cfg.ssh_enabled {
            let map = self.ssh.lock().await;
            map.get(&cfg.id).map(|(_, t)| t.is_alive()).unwrap_or(false)
        } else {
            true
        };
        if ssh_ok {
            let map = self.pg.lock().await;
            if let Some((cached_fp, sess)) = map.get(&key) {
                if *cached_fp == fp && !sess.client.is_closed() {
                    return Ok((Arc::clone(sess), true));
                }
            }
        }
        let eff_cfg = self.resolve_cfg(cfg).await?;
        let fresh = Arc::new(PgSession::connect(&eff_cfg, Some(&db)).await?);
        let mut map = self.pg.lock().await;
        map.insert(key, (fp, Arc::clone(&fresh)));
        Ok((fresh, false))
    }

    pub async fn evict_pg(&self, cfg: &ConnectionConfig, db_override: Option<&str>) {
        let db = Self::pg_effective_db(cfg, db_override);
        self.pg.lock().await.remove(&(cfg.id.clone(), db));
        if cfg.ssh_enabled {
            self.evict_dead_ssh(&cfg.id).await;
        }
    }

    pub async fn get_mysql(
        &self,
        cfg: &ConnectionConfig,
        db_override: Option<&str>,
    ) -> Result<(Arc<AsyncMutex<MySqlSession>>, bool)> {
        let db = Self::mysql_effective_db(cfg, db_override);
        let key = (cfg.id.clone(), db.clone());
        let fp = ConnFingerprint::from_cfg(cfg);
        let ssh_ok = if cfg.ssh_enabled {
            let map = self.ssh.lock().await;
            map.get(&cfg.id).map(|(_, t)| t.is_alive()).unwrap_or(false)
        } else {
            true
        };
        if ssh_ok {
            let map = self.mysql.lock().await;
            if let Some((cached_fp, sess)) = map.get(&key) {
                if *cached_fp == fp {
                    return Ok((Arc::clone(sess), true));
                }
            }
        }
        let eff_cfg = self.resolve_cfg(cfg).await?;
        let fresh = Arc::new(AsyncMutex::new(MySqlSession::connect(&eff_cfg, Some(&db)).await?));
        let mut map = self.mysql.lock().await;
        map.insert(key, (fp, Arc::clone(&fresh)));
        Ok((fresh, false))
    }

    pub async fn evict_mysql(&self, cfg: &ConnectionConfig, db_override: Option<&str>) {
        let db = Self::mysql_effective_db(cfg, db_override);
        self.mysql.lock().await.remove(&(cfg.id.clone(), db));
        if cfg.ssh_enabled {
            self.evict_dead_ssh(&cfg.id).await;
        }
    }

    pub async fn get_redis(
        &self,
        cfg: &ConnectionConfig,
        db_override: Option<i64>,
    ) -> Result<(Arc<AsyncMutex<RedisSession>>, bool)> {
        let db = db_override.unwrap_or(cfg.redis_db);
        let key = (cfg.id.clone(), db);
        let fp = ConnFingerprint::from_cfg(cfg);
        let ssh_ok = if cfg.ssh_enabled {
            let map = self.ssh.lock().await;
            map.get(&cfg.id).map(|(_, t)| t.is_alive()).unwrap_or(false)
        } else {
            true
        };
        if ssh_ok {
            let map = self.redis.lock().await;
            if let Some((cached_fp, sess)) = map.get(&key) {
                if *cached_fp == fp {
                    return Ok((Arc::clone(sess), true));
                }
            }
        }
        let eff_cfg = self.resolve_cfg(cfg).await?;
        let fresh = Arc::new(AsyncMutex::new(RedisSession::connect(&eff_cfg, Some(db)).await?));
        let mut map = self.redis.lock().await;
        map.insert(key, (fp, Arc::clone(&fresh)));
        Ok((fresh, false))
    }

    pub async fn evict_redis(&self, cfg: &ConnectionConfig, db_override: Option<i64>) {
        let db = db_override.unwrap_or(cfg.redis_db);
        self.redis.lock().await.remove(&(cfg.id.clone(), db));
        if cfg.ssh_enabled {
            self.evict_dead_ssh(&cfg.id).await;
        }
    }

    pub async fn evict_all(&self, conn_id: &str) {
        self.pg.lock().await.retain(|(id, _), _| id != conn_id);
        self.mysql.lock().await.retain(|(id, _), _| id != conn_id);
        self.redis.lock().await.retain(|(id, _), _| id != conn_id);
        self.ssh.lock().await.remove(conn_id);
    }
}

pub fn looks_like_conn_drop(err: &anyhow::Error) -> bool {
    let s = err.to_string().to_ascii_lowercase();
    s.contains("closed")
        || s.contains("broken pipe")
        || s.contains("reset")
        || s.contains("eof")
        || s.contains("connection")
        || s.contains("aborted")
        || s.contains("timeout")
        || s.contains("io error")
        || s.contains("gone away")
}
