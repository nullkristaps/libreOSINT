#![deny(unsafe_code)]

pub mod claude_code;
pub mod commands;
pub mod error;
pub mod export;
pub mod jobs;
pub mod model;
pub mod ollama;
pub mod storage;
pub mod transforms;
pub mod vault;

/// Version of the transform stdin/stdout JSON contract documented in CLAUDE.md.
pub const TRANSFORM_CONTRACT_VERSION: u32 = 1;

/// Where transform scripts live: `$OSINT_TRANSFORMS_DIR`, else the repo's `transforms/` in debug
/// builds, else the bundled `transforms/` resource directory.
fn transforms_dir(app: &tauri::App) -> std::path::PathBuf {
    use tauri::Manager;
    if let Some(dir) = std::env::var_os("OSINT_TRANSFORMS_DIR") {
        return dir.into();
    }
    if cfg!(debug_assertions) {
        return std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../transforms");
    }
    app.path()
        .resource_dir()
        .map(|d| d.join("transforms"))
        .unwrap_or_else(|_| "transforms".into())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    use tauri::Manager;
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(jobs::Jobs::default())
        .manage(std::sync::Arc::new(claude_code::ClaudeRuns::default()))
        .setup(|app| {
            // The user's own transforms: <app data>/transforms/manifest.json (Settings ▸ Your transforms).
            let user_dir = app.path().app_data_dir().ok().map(|d| d.join("transforms"));
            let engine = transforms::TransformEngine::load(transforms_dir(app), user_dir, std::sync::Arc::new(vault::Keychain));
            app.manage(std::sync::Arc::new(engine));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::app_info,
            commands::case_open,
            commands::case_save,
            commands::transform_list,
            commands::transform_run,
            commands::transform_folders,
            commands::transform_reload,
            commands::transform_open_folder,
            commands::vault_status,
            commands::vault_set,
            commands::vault_delete,
            commands::export_case,
            commands::export_png,
            commands::network_check,
            commands::job_cancel,
            commands::ollama_models,
            commands::ollama_chat,
            commands::claude_code_status,
            commands::claude_code_run,
            commands::claude_code_send,
            commands::claude_code_close,
            commands::claude_code_tool_result
        ])
        .run(tauri::generate_context!())
        .expect("error while running libreOSINT");
}

#[cfg(test)]
mod tests {
    /// The About dialog shows the crate version; keep every place that states the version in step.
    #[test]
    fn versions_match() {
        let v = env!("CARGO_PKG_VERSION");
        let json = |text: &str| serde_json::from_str::<serde_json::Value>(text).unwrap()["version"].as_str().unwrap().to_owned();
        assert_eq!(json(include_str!("../../package.json")), v, "package.json");
        assert_eq!(json(include_str!("../tauri.conf.json")), v, "tauri.conf.json");
        let bridge = include_str!("../../src/app/core/services/tauri-bridge.ts");
        assert!(bridge.contains(&format!("version: '{v}'")), "browser-preview version in tauri-bridge.ts");
    }
}
