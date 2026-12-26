use super::{AppPersistedState, OperationLogEntry, SqlHistoryItem};
use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub fn config_dir() -> PathBuf {
    if let Some(custom) = std::env::var_os("ROWCRAFT_CONFIG_DIR") {
        if !custom.is_empty() {
            return PathBuf::from(custom);
        }
    }
    let base = dirs::home_dir().unwrap_or_else(|| PathBuf::from("."));
    base.join(".rowcraft")
}

pub fn config_file() -> PathBuf {
    config_dir().join("config.json")
}

pub fn demo_db_path() -> PathBuf {
    config_dir().join("rowcraft_demo.db")
}

fn secret_key_path(dir: &Path) -> PathBuf {
    dir.join("secret.key")
}

fn secrets_file_path(dir: &Path) -> PathBuf {
    dir.join("secrets.json")
}

fn history_file_path(dir: &Path) -> PathBuf {
    dir.join("history.json")
}

fn atomic_write_bytes(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4().simple()));
    std::fs::write(&tmp, bytes)?;
    if std::fs::rename(&tmp, path).is_err() {
        std::fs::write(path, bytes)?;
        let _ = std::fs::remove_file(&tmp);
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct ConnectionSecretPayload {
    #[serde(default)]
    password: String,
    #[serde(default)]
    ssh_password: String,
    #[serde(default)]
    ssh_passphrase: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct SecretsStore {
    version: u32,
    /// conn_id -> base64(12-byte nonce || AES-256-GCM ciphertext+tag)
    entries: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct HistoryStore {
    version: u32,
    #[serde(default)]
    sql_history: Vec<SqlHistoryItem>,
    #[serde(default)]
    op_history: Vec<OperationLogEntry>,
}

fn load_or_create_master_key(dir: &Path) -> std::io::Result<[u8; 32]> {
    let path = secret_key_path(dir);
    if let Ok(raw) = std::fs::read_to_string(&path) {
        if let Ok(decoded) = B64.decode(raw.trim()) {
            if decoded.len() == 32 {
                let mut key = [0u8; 32];
                key.copy_from_slice(&decoded);
                return Ok(key);
            }
        }
    }
    let mut key = [0u8; 32];
    getrandom::getrandom(&mut key)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, format!("RNG failed: {e}")))?;
    atomic_write_bytes(&path, B64.encode(key).as_bytes())?;
    Ok(key)
}

fn encrypt_payload(key: &[u8; 32], payload: &ConnectionSecretPayload) -> std::io::Result<String> {
    let cipher = Aes256Gcm::new_from_slice(key)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, format!("{e}")))?;
    let mut nonce_bytes = [0u8; 12];
    getrandom::getrandom(&mut nonce_bytes)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, format!("RNG failed: {e}")))?;
    let plain = serde_json::to_vec(payload)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let ct = cipher
        .encrypt(Nonce::from_slice(&nonce_bytes), plain.as_ref())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, format!("{e}")))?;
    let mut blob = Vec::with_capacity(12 + ct.len());
    blob.extend_from_slice(&nonce_bytes);
    blob.extend_from_slice(&ct);
    Ok(B64.encode(blob))
}

fn decrypt_payload(key: &[u8; 32], encoded: &str) -> Option<ConnectionSecretPayload> {
    let blob = B64.decode(encoded.trim()).ok()?;
    if blob.len() <= 12 {
        return None;
    }
    let cipher = Aes256Gcm::new_from_slice(key).ok()?;
    let plain = cipher
        .decrypt(Nonce::from_slice(&blob[..12]), &blob[12..])
        .ok()?;
    serde_json::from_slice(&plain).ok()
}

pub fn load_state_from(path: &Path) -> AppPersistedState {
    if !path.exists() {
        let default_state = AppPersistedState::default();
        let _ = save_state_to(path, &default_state);
        return default_state;
    }
    let mut state = match std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<AppPersistedState>(&text).ok())
    {
        Some(s) => s,
        None => return AppPersistedState::default(),
    };

    if let Some(dir) = path.parent() {
        // 1. Hydrate encrypted secrets (preserving any legacy plaintext fields for seamless migration!)
        let sec_path = secrets_file_path(dir);
        let key_path = secret_key_path(dir);
        if sec_path.exists() && key_path.exists() {
            if let (Ok(key), Ok(sec_raw)) = (
                load_or_create_master_key(dir),
                std::fs::read_to_string(&sec_path),
            ) {
                if let Ok(store) = serde_json::from_str::<SecretsStore>(&sec_raw) {
                    for conn in &mut state.connections {
                        if let Some(enc) = store.entries.get(&conn.id) {
                            if let Some(dec) = decrypt_payload(&key, enc) {
                                if conn.password.is_empty() && !dec.password.is_empty() {
                                    conn.password = dec.password;
                                }
                                if conn.ssh_password.is_empty() && !dec.ssh_password.is_empty() {
                                    conn.ssh_password = dec.ssh_password;
                                }
                                if conn.ssh_passphrase.is_empty() && !dec.ssh_passphrase.is_empty() {
                                    conn.ssh_passphrase = dec.ssh_passphrase;
                                }
                            }
                        }
                    }
                }
            }
        }

        // 2. Hydrate split history.json (falling back cleanly to legacy inline config.json history)
        let hist_path = history_file_path(dir);
        if hist_path.exists() {
            if let Ok(raw) = std::fs::read_to_string(&hist_path) {
                if let Ok(h) = serde_json::from_str::<HistoryStore>(&raw) {
                    if state.sql_history.is_empty() {
                        state.sql_history = h.sql_history;
                    }
                    if state.op_history.is_empty() {
                        state.op_history = h.op_history;
                    }
                }
            }
        }
    }

    state
}

pub fn save_state_to(path: &Path, state: &AppPersistedState) -> std::io::Result<()> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(dir)?;

    // 1. Encrypt all sensitive credentials into secrets.json (AES-256-GCM) and strip from config.json
    let key = load_or_create_master_key(dir)?;
    let mut secrets = SecretsStore {
        version: 1,
        entries: BTreeMap::new(),
    };

    let mut sanitized = state.clone();
    for conn in &mut sanitized.connections {
        let has_secret = !conn.password.is_empty()
            || !conn.ssh_password.is_empty()
            || !conn.ssh_passphrase.is_empty();
        if has_secret {
            let payload = ConnectionSecretPayload {
                password: std::mem::take(&mut conn.password),
                ssh_password: std::mem::take(&mut conn.ssh_password),
                ssh_passphrase: std::mem::take(&mut conn.ssh_passphrase),
            };
            let enc = encrypt_payload(&key, &payload)?;
            secrets.entries.insert(conn.id.clone(), enc);
        }
    }
    let sec_json = serde_json::to_string_pretty(&secrets)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    atomic_write_bytes(&secrets_file_path(dir), sec_json.as_bytes())?;

    // 2. Split SQL + rollback operation history into history.json so config.json stays compact & fast
    let history = HistoryStore {
        version: 1,
        sql_history: std::mem::take(&mut sanitized.sql_history),
        op_history: std::mem::take(&mut sanitized.op_history),
    };
    let hist_json = serde_json::to_string_pretty(&history)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    atomic_write_bytes(&history_file_path(dir), hist_json.as_bytes())?;

    // 3. Write sanitized config.json atomically (ZERO plaintext passwords!)
    let cfg_json = serde_json::to_string_pretty(&sanitized)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    atomic_write_bytes(path, cfg_json.as_bytes())?;
    Ok(())
}

pub fn load_state() -> AppPersistedState {
    load_state_from(&config_file())
}

pub fn save_state(state: &AppPersistedState) {
    let _ = save_state_to(&config_file(), state);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ConnectionConfig, DbKind};

    #[test]
    fn test_load_state_auto_creates_config_if_missing() {
        let dir = std::env::temp_dir().join(format!("rowcraft_cfg_test_{}", uuid::Uuid::new_v4()));
        let _ = std::fs::remove_dir_all(&dir);
        let cfg_path = dir.join("config.json");
        assert!(!cfg_path.exists());

        let loaded = load_state_from(&cfg_path);
        assert!(cfg_path.exists(), "config.json must be auto-created on first launch");
        assert!(loaded.connections.is_empty());

        let raw = std::fs::read_to_string(&cfg_path).expect("read auto-created config.json");
        let parsed: AppPersistedState = serde_json::from_str(&raw).expect("valid JSON");
        assert_eq!(parsed.connections.len(), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_encrypted_secrets_and_split_history_and_legacy_migration() {
        let dir = std::env::temp_dir().join(format!("rowcraft_sec_test_{}", uuid::Uuid::new_v4()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("config.json");

        // 1. Simulate a legacy plaintext config.json on disk
        let mut legacy = AppPersistedState::default();
        let mut c = ConnectionConfig::new_template(DbKind::Postgres);
        c.password = "SuperSecret_DB_Pass!99".into();
        c.ssh_password = "SSH_Jump_Pass!88".into();
        c.ssh_passphrase = "Key_Passphrase!77".into();
        legacy.connections.push(c.clone());
        legacy.sql_history.push(SqlHistoryItem {
            connection_name: "Demo".into(),
            database: "shop".into(),
            sql: "SELECT 1".into(),
            elapsed_ms: 2,
            success: true,
            message: "OK".into(),
            timestamp: "12:00:00".into(),
        });
        std::fs::write(&cfg_path, serde_json::to_string_pretty(&legacy).unwrap()).unwrap();

        // 2. Load legacy config cleanly without losing anything
        let loaded_legacy = load_state_from(&cfg_path);
        assert_eq!(loaded_legacy.connections[0].password, "SuperSecret_DB_Pass!99");
        assert_eq!(loaded_legacy.connections[0].ssh_password, "SSH_Jump_Pass!88");
        assert_eq!(loaded_legacy.connections[0].ssh_passphrase, "Key_Passphrase!77");
        assert_eq!(loaded_legacy.sql_history.len(), 1);

        // 3. Save migrated state -> config.json must have ZERO plaintext passwords & empty inline history!
        save_state_to(&cfg_path, &loaded_legacy).unwrap();
        let cfg_disk = std::fs::read_to_string(&cfg_path).unwrap();
        assert!(!cfg_disk.contains("SuperSecret_DB_Pass!99"), "config.json leaked DB password!");
        assert!(!cfg_disk.contains("SSH_Jump_Pass!88"), "config.json leaked SSH password!");
        assert!(!cfg_disk.contains("Key_Passphrase!77"), "config.json leaked SSH passphrase!");
        assert!(!cfg_disk.contains("SELECT 1"), "config.json should split sql_history to history.json!");

        let sec_disk = std::fs::read_to_string(secrets_file_path(&dir)).unwrap();
        assert!(!sec_disk.contains("SuperSecret_DB_Pass!99"), "secrets.json must be encrypted!");
        assert!(secret_key_path(&dir).exists());
        assert!(history_file_path(&dir).exists());

        // 4. Reload from encrypted secrets.json + history.json -> exact restoration!
        let reloaded = load_state_from(&cfg_path);
        assert_eq!(reloaded.connections[0].password, "SuperSecret_DB_Pass!99");
        assert_eq!(reloaded.connections[0].ssh_password, "SSH_Jump_Pass!88");
        assert_eq!(reloaded.connections[0].ssh_passphrase, "Key_Passphrase!77");
        assert_eq!(reloaded.sql_history.len(), 1);
        assert_eq!(reloaded.sql_history[0].sql, "SELECT 1");

        // 5. Tampered ciphertext must fail authentication gracefully without panic
        let mut tampered: SecretsStore = serde_json::from_str(&sec_disk).unwrap();
        tampered.entries.insert(c.id.clone(), B64.encode([0xAAu8; 40]));
        std::fs::write(secrets_file_path(&dir), serde_json::to_string(&tampered).unwrap()).unwrap();
        let after_tamper = load_state_from(&cfg_path);
        assert!(after_tamper.connections[0].password.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
