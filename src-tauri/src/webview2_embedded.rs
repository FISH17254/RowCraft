//! Embedded zero-DLL WebView2Loader shim for true single-file Windows distribution.
//!
//! On `x86_64-pc-windows-gnu`, `webview2-com-sys` declares plain `extern "system"` imports for
//! the 5 functions exported by Microsoft's `WebView2Loader.dll`. By defining these exact C symbols
//! directly in our executable, `ld.lld` resolves `wry`/`webview2-com` calls here and emits ZERO
//! PE import dependency on `WebView2Loader.dll`.
//!
//! At runtime, the embedded official `WebView2Loader.dll` (160 KB) is atomically cached once in
//! `%LOCALAPPDATA%\RowCraft\runtime\WebView2Loader.dll` and dynamically loaded via `libloading`.

use libloading::Library;
use std::ffi::c_void;
use std::path::PathBuf;
use std::sync::OnceLock;

static WEBVIEW2_LOADER_BYTES: &[u8] = include_bytes!("../assets/WebView2Loader.dll");
static LOADED_LIB: OnceLock<Option<Library>> = OnceLock::new();

const E_FAIL: i32 = 0x80004005u32 as i32;

fn load_embedded_dll() -> Option<Library> {
    let dir: PathBuf = dirs::data_local_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("RowCraft")
        .join("runtime");
    let _ = std::fs::create_dir_all(&dir);

    let dll_path = dir.join("WebView2Loader.dll");
    let expected_len = WEBVIEW2_LOADER_BYTES.len() as u64;

    let needs_write = match std::fs::metadata(&dll_path) {
        Ok(m) => m.len() != expected_len,
        Err(_) => true,
    };

    if needs_write {
        let tmp_path = dir.join(format!("WebView2Loader.{}.tmp", std::process::id()));
        if std::fs::write(&tmp_path, WEBVIEW2_LOADER_BYTES).is_ok() {
            if std::fs::rename(&tmp_path, &dll_path).is_err() {
                let _ = std::fs::remove_file(&tmp_path);
            }
        }
    }

    if let Ok(lib) = unsafe { Library::new(&dll_path) } {
        return Some(lib);
    }

    // Fallback: write a process-scoped copy if the shared path was temporarily locked/corrupted.
    let fallback_path = dir.join(format!("WebView2Loader.{}.dll", std::process::id()));
    if std::fs::write(&fallback_path, WEBVIEW2_LOADER_BYTES).is_ok() {
        if let Ok(lib) = unsafe { Library::new(&fallback_path) } {
            return Some(lib);
        }
    }
    None
}

fn get_lib() -> Option<&'static Library> {
    LOADED_LIB.get_or_init(load_embedded_dll).as_ref()
}

/// Pre-warm the embedded WebView2Loader runtime before Tauri initializes the WebView window.
pub fn ensure_loaded() {
    let _ = get_lib();
}

#[no_mangle]
pub unsafe extern "system" fn CompareBrowserVersions(
    version1: *const u16,
    version2: *const u16,
    result: *mut i32,
) -> i32 {
    type FnType = unsafe extern "system" fn(*const u16, *const u16, *mut i32) -> i32;
    let Some(lib) = get_lib() else {
        return E_FAIL;
    };
    let Ok(func) = lib.get::<FnType>(b"CompareBrowserVersions\0") else {
        return E_FAIL;
    };
    func(version1, version2, result)
}

#[no_mangle]
pub unsafe extern "system" fn CreateCoreWebView2Environment(
    environment_created_handler: *mut c_void,
) -> i32 {
    type FnType = unsafe extern "system" fn(*mut c_void) -> i32;
    let Some(lib) = get_lib() else {
        return E_FAIL;
    };
    let Ok(func) = lib.get::<FnType>(b"CreateCoreWebView2Environment\0") else {
        return E_FAIL;
    };
    func(environment_created_handler)
}

#[no_mangle]
pub unsafe extern "system" fn CreateCoreWebView2EnvironmentWithOptions(
    browser_executable_folder: *const u16,
    user_data_folder: *const u16,
    environment_options: *mut c_void,
    environment_created_handler: *mut c_void,
) -> i32 {
    type FnType =
        unsafe extern "system" fn(*const u16, *const u16, *mut c_void, *mut c_void) -> i32;
    let Some(lib) = get_lib() else {
        return E_FAIL;
    };
    let Ok(func) = lib.get::<FnType>(b"CreateCoreWebView2EnvironmentWithOptions\0") else {
        return E_FAIL;
    };
    func(
        browser_executable_folder,
        user_data_folder,
        environment_options,
        environment_created_handler,
    )
}

#[no_mangle]
pub unsafe extern "system" fn GetAvailableCoreWebView2BrowserVersionString(
    browser_executable_folder: *const u16,
    version_info: *mut *mut u16,
) -> i32 {
    type FnType = unsafe extern "system" fn(*const u16, *mut *mut u16) -> i32;
    let Some(lib) = get_lib() else {
        return E_FAIL;
    };
    let Ok(func) = lib.get::<FnType>(b"GetAvailableCoreWebView2BrowserVersionString\0") else {
        return E_FAIL;
    };
    func(browser_executable_folder, version_info)
}

#[no_mangle]
pub unsafe extern "system" fn GetAvailableCoreWebView2BrowserVersionStringWithOptions(
    browser_executable_folder: *const u16,
    environment_options: *mut c_void,
    version_info: *mut *mut u16,
) -> i32 {
    type FnType = unsafe extern "system" fn(*const u16, *mut c_void, *mut *mut u16) -> i32;
    let Some(lib) = get_lib() else {
        return E_FAIL;
    };
    let Ok(func) =
        lib.get::<FnType>(b"GetAvailableCoreWebView2BrowserVersionStringWithOptions\0")
    else {
        return E_FAIL;
    };
    func(browser_executable_folder, environment_options, version_info)
}
