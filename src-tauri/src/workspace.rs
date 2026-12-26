use super::*;
use std::sync::Mutex;
use serde_json::Value;

static LOCK: Mutex<()> = Mutex::new(());
type Workspace = BTreeMap<String, Value>;

fn read() -> Result<Workspace, String> {
    let path = model::storage::config_dir().join("workspace.json");
    match std::fs::read(path) {
        Ok(data) => serde_json::from_slice(&data).map_err(|e| e.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Workspace::new()),
        Err(e) => Err(e.to_string()),
    }
}

#[tauri::command]
pub fn load_workspace() -> Result<Workspace, String> {
    let _guard = LOCK.lock().map_err(|e| e.to_string())?;
    read()
}

#[tauri::command]
pub fn update_workspace(key: String, value: Value) -> Result<(), String> {
    let _guard = LOCK.lock().map_err(|e| e.to_string())?;
    let mut data = read()?;
    if value.is_null() { data.remove(&key); } else { data.insert(key, value); }
    let dir = model::storage::config_dir();
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let tmp = dir.join(format!("workspace-{}.tmp", uuid::Uuid::new_v4()));
    std::fs::write(&tmp, serde_json::to_vec(&data).map_err(|e| e.to_string())?)
        .and_then(|_| std::fs::rename(&tmp, dir.join("workspace.json")))
        .map_err(|e| e.to_string())
}

pub async fn authorize(cfg: &ConnectionConfig, action: &str) -> Result<(), String> {
    if cfg.read_only || load_state().connections.iter().any(|c| c.id == cfg.id && c.read_only) {
        return Err("只读连接：仅允许浏览、结构查看与导出，不执行写入或自由命令".into());
    }
    if load_workspace()?.get(&format!("production:{}",cfg.id)) == Some(&Value::Bool(true)) {
        let conn_name = cfg.name.clone();
        let action_desc = action.to_string();
        let result = tokio::task::spawn_blocking(move || {
            rfd::MessageDialog::new()
                .set_title("生产环境 · 二次确认")
                .set_level(rfd::MessageLevel::Warning)
                .set_description(format!("连接：{}\n操作：{}\n确认继续？", conn_name, action_desc))
                .set_buttons(rfd::MessageButtons::YesNo)
                .show()
        })
        .await
        .map_err(|e| format!("确认对话框异常：{}", e))?;
        if result != rfd::MessageDialogResult::Yes { return Err("已取消生产环境操作".into()); }
    }
    Ok(())
}
