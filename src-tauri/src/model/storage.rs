use super::AppPersistedState;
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

pub fn load_state_from(path: &Path) -> AppPersistedState {
    if !path.exists() {
        let default_state = AppPersistedState::default();
        let _ = save_state_to(path, &default_state);
        return default_state;
    }
    if let Ok(text) = std::fs::read_to_string(path) {
        if let Ok(state) = serde_json::from_str::<AppPersistedState>(&text) {
            return state;
        }
    }
    AppPersistedState::default()
}

pub fn save_state_to(path: &Path, state: &AppPersistedState) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(state)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    // Atomic write: write to .tmp then rename so config.json is never truncated/corrupted
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, &json)?;
    if std::fs::rename(&tmp, path).is_err() {
        // Fallback on Windows if destination is briefly locked
        std::fs::write(path, &json)?;
        let _ = std::fs::remove_file(&tmp);
    }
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

    #[test]
    fn test_load_state_auto_creates_config_if_missing() {
        let dir = std::env::temp_dir().join(format!("rowcraft_cfg_test_{}", std::process::id()));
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
}
