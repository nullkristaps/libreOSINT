//! `#[tauri::command]` functions exposed to the Angular UI via `TauriBridge`.

use serde::Serialize;

use std::path::PathBuf;

use serde_json::{Map, Value};
use tauri::{Emitter, State};

use crate::error::{AppError, AppResult};
use crate::export::ExportFormat;
use crate::jobs::Jobs;
use crate::storage::{self, CaseSnapshot};
use crate::transforms::{FolderInfo, InputEntity, KeyStatus, ManifestEntry, TransformEngine, TransformResponse};

#[derive(Debug, Serialize)]
pub struct AppInfo {
    pub name: &'static str,
    pub version: &'static str,
    pub contract_version: u32,
}

#[tauri::command]
pub fn app_info() -> AppResult<AppInfo> {
    Ok(AppInfo { name: "libreOSINT", version: env!("CARGO_PKG_VERSION"), contract_version: crate::TRANSFORM_CONTRACT_VERSION })
}

/// Load a `.case` file. Runs on a blocking thread so SQLite I/O never stalls the UI.
#[tauri::command]
pub async fn case_open(path: PathBuf) -> AppResult<CaseSnapshot> {
    tauri::async_runtime::spawn_blocking(move || storage::load(&path))
        .await
        .map_err(|e| AppError::Storage(format!("load task failed: {e}")))?
}

/// Write the whole graph to a `.case` file (atomic replace).
#[tauri::command]
pub async fn case_save(path: PathBuf, snapshot: CaseSnapshot) -> AppResult<()> {
    tauri::async_runtime::spawn_blocking(move || storage::save(&path, &snapshot))
        .await
        .map_err(|e| AppError::Storage(format!("save task failed: {e}")))?
}

/// Registered transforms: the built-in `transforms/manifest.json`, then the user's own folder.
#[tauri::command]
pub fn transform_list(engine: State<'_, std::sync::Arc<TransformEngine>>) -> AppResult<Vec<ManifestEntry>> {
    engine.transforms()
}

/// Where transforms are loaded from, how many, and problems with the user's manifest.
#[tauri::command]
pub fn transform_folders(engine: State<'_, std::sync::Arc<TransformEngine>>) -> FolderInfo {
    engine.folder_info()
}

/// Re-read the manifests after the user changed their transforms.
#[tauri::command]
pub async fn transform_reload(engine: State<'_, std::sync::Arc<TransformEngine>>) -> AppResult<FolderInfo> {
    Ok(engine.reload().await)
}

/// Open the user's transforms folder in the file manager, creating it (with an empty manifest) first.
#[tauri::command]
pub fn transform_open_folder(app: tauri::AppHandle, engine: State<'_, std::sync::Arc<TransformEngine>>) -> AppResult<()> {
    use tauri_plugin_opener::OpenerExt;
    let dir = engine.ensure_user_dir()?;
    app.opener()
        .open_path(dir.to_string_lossy(), None::<&str>)
        .map_err(|e| AppError::Unavailable(format!("could not open {}: {e}", dir.display())))
}

// --- API key vault (values go in, never come back out) ---------------------------------

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> AppResult<T> + Send + 'static) -> AppResult<T> {
    tauri::async_runtime::spawn_blocking(f).await.map_err(|e| AppError::Storage(format!("background task failed: {e}")))?
}

/// The API keys registered transforms need, and which are stored.
#[tauri::command]
pub async fn vault_status(engine: State<'_, std::sync::Arc<TransformEngine>>) -> AppResult<Vec<KeyStatus>> {
    let engine = engine.inner().clone();
    blocking(move || engine.key_status()).await
}

/// Store an API key in the OS keychain.
#[tauri::command]
pub async fn vault_set(engine: State<'_, std::sync::Arc<TransformEngine>>, name: String, value: String) -> AppResult<()> {
    crate::vault::validate_key_name(&name)?;
    let value = crate::vault::clean_value(&value)?;
    let engine = engine.inner().clone();
    blocking(move || engine.keys().set(&name, &value)).await
}

/// Remove an API key from the OS keychain.
#[tauri::command]
pub async fn vault_delete(engine: State<'_, std::sync::Arc<TransformEngine>>, name: String) -> AppResult<()> {
    crate::vault::validate_key_name(&name)?;
    let engine = engine.inner().clone();
    blocking(move || engine.keys().delete(&name)).await
}

// --- export ---------------------------------------------------------------------------

/// Export the graph (no AI chat) as JSON, GraphML, CSV or a Markdown report. Returns the files written.
#[tauri::command]
pub async fn export_case(path: PathBuf, format: ExportFormat, snapshot: CaseSnapshot) -> AppResult<Vec<PathBuf>> {
    blocking(move || crate::export::export(&path, format, &snapshot)).await
}

/// Save a PNG of the canvas (base64, optionally as a data: URL).
#[tauri::command]
pub async fn export_png(path: PathBuf, data: String) -> AppResult<()> {
    blocking(move || crate::export::write_png(&path, &data)).await
}

#[derive(Clone, Serialize)]
struct TransformLog {
    job_id: String,
    transform_id: String,
    line: String,
}

/// Run a transform as a cancellable job. stderr lines are emitted as `transform://log` events.
// Each parameter is one named IPC argument; bundling them into a struct would change the JS call shape.
#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn transform_run(
    app: tauri::AppHandle,
    engine: State<'_, std::sync::Arc<TransformEngine>>,
    jobs: State<'_, Jobs>,
    job_id: String,
    transform_id: String,
    entity: InputEntity,
    params: Option<Map<String, Value>>,
    proxy: Option<String>,
    allow_private: Option<bool>,
) -> AppResult<TransformResponse> {
    let engine = engine.inner().clone();
    let (jid, tid) = (job_id.clone(), transform_id.clone());
    jobs.run(&job_id, async move {
        let on_log = move |line: &str| {
            let _ = app.emit("transform://log", TransformLog { job_id: jid.clone(), transform_id: tid.clone(), line: line.to_owned() });
        };
        let net = crate::transforms::Network { proxy, allow_private: allow_private.unwrap_or(false) };
        engine.run(&transform_id, entity, params.unwrap_or_default(), net, on_log).await
    })
    .await
}

/// Which public IP lookups would come from with this proxy.
#[tauri::command]
pub async fn network_check(engine: State<'_, std::sync::Arc<TransformEngine>>, proxy: Option<String>) -> AppResult<Value> {
    let resp = engine.network_check(proxy).await?;
    Ok(resp.data.unwrap_or(Value::Null))
}

/// Cancel a running transform or Ollama request. Returns false if it already finished.
#[tauri::command]
pub fn job_cancel(jobs: State<'_, Jobs>, job_id: String) -> bool {
    jobs.cancel(&job_id)
}

#[tauri::command]
pub async fn ollama_models(base_url: String) -> AppResult<Vec<String>> {
    crate::ollama::models(&base_url).await
}

/// One `/api/chat` round as a cancellable job.
#[tauri::command]
pub async fn ollama_chat(jobs: State<'_, Jobs>, job_id: String, base_url: String, body: Value) -> AppResult<Value> {
    jobs.run(&job_id, async move { crate::ollama::chat(&base_url, body).await }).await
}

/// Which `claude` binary would run, its version, and whether it is signed in (`path` = override from settings).
#[tauri::command]
pub async fn claude_code_status(path: String) -> AppResult<crate::claude_code::Status> {
    crate::claude_code::status(&path).await
}

/// Run Claude Code for one AI turn as a cancellable job (see `claude_code` for the event flow).
#[tauri::command]
pub async fn claude_code_run(
    app: tauri::AppHandle,
    jobs: State<'_, Jobs>,
    runs: State<'_, std::sync::Arc<crate::claude_code::ClaudeRuns>>,
    job_id: String,
    path: String,
    request: crate::claude_code::RunRequest,
) -> AppResult<crate::claude_code::RunEnd> {
    use tauri::Manager;
    let work_dir = app.path().app_data_dir().map_err(|e| AppError::Storage(format!("no app data directory: {e}")))?.join("claude-code");
    let runs = runs.inner().clone();
    let jid = job_id.clone();
    jobs.run(&job_id, async move { crate::claude_code::run(app, runs, work_dir, jid, path, request).await }).await
}

/// Send a follow-up user message to a running Claude Code job.
#[tauri::command]
pub fn claude_code_send(runs: State<'_, std::sync::Arc<crate::claude_code::ClaudeRuns>>, job_id: String, text: String) -> AppResult<()> {
    runs.send(&job_id, &text)
}

/// Let a Claude Code job finish: closes its input so it exits after the current reply.
#[tauri::command]
pub fn claude_code_close(runs: State<'_, std::sync::Arc<crate::claude_code::ClaudeRuns>>, job_id: String) -> bool {
    runs.close(&job_id)
}

/// The UI's answer to a `claude://tool-call` event. False when the call is no longer waiting.
#[tauri::command]
pub fn claude_code_tool_result(
    runs: State<'_, std::sync::Arc<crate::claude_code::ClaudeRuns>>,
    call_id: String,
    text: String,
    is_error: bool,
) -> bool {
    runs.tool_result(&call_id, crate::claude_code::mcp::ToolOutcome { text, is_error })
}
