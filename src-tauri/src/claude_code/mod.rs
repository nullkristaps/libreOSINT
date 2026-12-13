//! Claude Code as an AI Investigator backend: runs the user's own, unmodified `claude` CLI, signed in
//! with their own Claude account, so the investigation uses their Claude subscription.
//!
//! libreOSINT never sees or stores Claude credentials: sign-in happens in Claude Code itself
//! (`claude auth login`). For each AI turn the app starts a private MCP server ([`mcp`]) that exposes the
//! lookup and graph tools, then runs `claude -p` with only that server and no built-in tools.
//!
//! Event flow for one run (job):
//! - every JSON line Claude Code prints is emitted to the UI as [`EVENT`];
//! - every MCP tool call is emitted as [`TOOL_CALL`]; the UI runs it and answers with
//!   `claude_code_tool_result`;
//! - the UI sends follow-up messages (coverage nudges) with `claude_code_send` and ends the run with
//!   `claude_code_close`, which closes Claude Code's stdin so it exits.

pub mod mcp;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tauri::{AppHandle, Emitter};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::error::{AppError, AppResult};
use mcp::{CallHandler, ToolDef, ToolOutcome};

pub const EVENT: &str = "claude://event";
pub const TOOL_CALL: &str = "claude://tool-call";
/// A lookup can be slow (page fetches, searches), but not this slow.
const TOOL_CALL_TIMEOUT: Duration = Duration::from_secs(15 * 60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
const STDERR_TAIL: usize = 4000;
const EFFORTS: &[&str] = &["low", "medium", "high", "xhigh", "max"];

#[cfg(windows)]
const BIN_NAMES: &[&str] = &["claude.exe", "claude.cmd"];
#[cfg(not(windows))]
const BIN_NAMES: &[&str] = &["claude"];

// --- run state ----------------------------------------------------------------------

/// Tool calls waiting for the UI, and the stdin of each running Claude Code process.
#[derive(Default)]
pub struct ClaudeRuns {
    inner: Mutex<Inner>,
}

#[derive(Default)]
struct Inner {
    /// call id → (job id, where the UI's answer goes)
    calls: HashMap<String, (String, oneshot::Sender<ToolOutcome>)>,
    /// job id → lines for Claude Code's stdin
    inputs: HashMap<String, mpsc::UnboundedSender<String>>,
}

impl ClaudeRuns {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Deliver the UI's answer to a tool call. False when the call is no longer waiting.
    pub fn tool_result(&self, call_id: &str, outcome: ToolOutcome) -> bool {
        match self.lock().calls.remove(call_id) {
            Some((_, tx)) => tx.send(outcome).is_ok(),
            None => false,
        }
    }

    /// Send another user message to a running Claude Code process.
    pub fn send(&self, job_id: &str, text: &str) -> AppResult<()> {
        let inner = self.lock();
        let tx = inner.inputs.get(job_id).ok_or_else(|| AppError::NotFound(format!("no running Claude Code job {job_id}")))?;
        tx.send(user_line(text)).map_err(|_| AppError::Unavailable("Claude Code has already stopped".into()))
    }

    /// Close Claude Code's stdin: it finishes the current reply, then exits.
    pub fn close(&self, job_id: &str) -> bool {
        self.lock().inputs.remove(job_id).is_some()
    }

    fn register_call(&self, job_id: &str, call_id: &str) -> oneshot::Receiver<ToolOutcome> {
        let (tx, rx) = oneshot::channel();
        self.lock().calls.insert(call_id.to_owned(), (job_id.to_owned(), tx));
        rx
    }

    fn drop_call(&self, call_id: &str) {
        self.lock().calls.remove(call_id);
    }

    fn forget_job(&self, job_id: &str) {
        let mut inner = self.lock();
        inner.inputs.remove(job_id);
        inner.calls.retain(|_, (job, _)| job != job_id);
    }
}

/// Removes a job's state when its run ends or is cancelled.
struct JobGuard {
    runs: Arc<ClaudeRuns>,
    job_id: String,
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        self.runs.forget_job(&self.job_id);
    }
}

struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Files a run hands to Claude Code (system prompt, MCP config); deleted when the run ends.
struct RunFiles(Vec<PathBuf>);

impl Drop for RunFiles {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// One stream-json input line carrying a user message.
fn user_line(text: &str) -> String {
    json!({
        "type": "user",
        "session_id": "",
        "parent_tool_use_id": null,
        "message": { "role": "user", "content": [{ "type": "text", "text": text }] },
    })
    .to_string()
}

// --- finding the CLI ----------------------------------------------------------------

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")).map(PathBuf::from)
}

fn expand_home(raw: &str) -> PathBuf {
    match (raw.strip_prefix("~/"), home()) {
        (Some(rest), Some(h)) => h.join(rest),
        _ => PathBuf::from(raw),
    }
}

fn on_path(path: Option<std::ffi::OsString>) -> Option<PathBuf> {
    let path = path?;
    std::env::split_paths(&path).flat_map(|dir| BIN_NAMES.iter().map(move |n| dir.join(n))).find(|p| p.is_file())
}

/// Where the installers put `claude`. GUI apps on macOS do not get the shell's PATH, so look here too.
fn common_locations() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(h) = home() {
        for rel in [".local/bin", ".claude/local", ".npm-global/bin", ".bun/bin", ".volta/bin"] {
            for n in BIN_NAMES {
                out.push(h.join(rel).join(n));
            }
        }
    }
    if cfg!(windows) {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            out.push(PathBuf::from(appdata).join("npm").join("claude.cmd"));
        }
    } else {
        for dir in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin"] {
            out.push(Path::new(dir).join("claude"));
        }
    }
    out
}

/// Last resort on macOS/Linux: ask the user's shell, which knows nvm/asdf/etc. PATH setups.
#[cfg(unix)]
async fn login_shell_lookup() -> Option<PathBuf> {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
    let out = tokio::time::timeout(
        Duration::from_secs(5),
        Command::new(shell).args(["-ilc", "command -v claude"]).stdin(Stdio::null()).stderr(Stdio::null()).kill_on_drop(true).output(),
    )
    .await
    .ok()?
    .ok()?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| l.starts_with('/'))
        .map(PathBuf::from)
        .filter(|p| p.is_file())
}

#[cfg(not(unix))]
async fn login_shell_lookup() -> Option<PathBuf> {
    None
}

/// The `claude` binary: the path set in AI settings, else PATH, the usual install places, the shell.
pub async fn locate(configured: &str) -> AppResult<PathBuf> {
    let configured = configured.trim();
    if !configured.is_empty() {
        let p = expand_home(configured);
        return if p.is_file() { Ok(p) } else { Err(AppError::NotFound(format!("no Claude Code binary at {configured}"))) };
    }
    if let Some(p) = on_path(std::env::var_os("PATH")) {
        return Ok(p);
    }
    if let Some(p) = common_locations().into_iter().find(|p| p.is_file()) {
        return Ok(p);
    }
    if let Some(p) = login_shell_lookup().await {
        return Ok(p);
    }
    Err(AppError::NotFound(
        "Claude Code (`claude`) is not installed or not on PATH. Install it from https://claude.com/claude-code, or set its path in AI settings.".into(),
    ))
}

/// Variables a parent Claude Code session sets for its own children (e.g. when the app is started
/// from a Claude Code terminal). Passing them on would make the child think it is nested.
/// Provider choices (`CLAUDE_CODE_USE_*`) and the user's own `CLAUDE_CODE_OAUTH_TOKEN` are kept.
fn is_parent_session_var(key: &str) -> bool {
    if key.starts_with("CLAUDE_CODE_USE_") || key == "CLAUDE_CODE_OAUTH_TOKEN" {
        return false;
    }
    key == "CLAUDECODE" || key == "CLAUDE_PID" || key.starts_with("CLAUDE_CODE_") || key.starts_with("CLAUDE_AGENT_SDK")
}

fn command(bin: &Path) -> Command {
    let mut cmd = Command::new(bin);
    for (key, _) in std::env::vars_os() {
        if key.to_str().is_some_and(is_parent_session_var) {
            cmd.env_remove(&key);
        }
    }
    // An npm install is a `#!/usr/bin/env node` script; node usually sits next to it.
    if let Some(dir) = bin.parent() {
        let mut dirs = vec![dir.to_path_buf()];
        if let Some(p) = std::env::var_os("PATH") {
            dirs.extend(std::env::split_paths(&p));
        }
        if let Ok(joined) = std::env::join_paths(dirs) {
            cmd.env("PATH", joined);
        }
    }
    cmd.stdin(Stdio::null()).kill_on_drop(true);
    cmd
}

// --- status -------------------------------------------------------------------------

#[derive(Debug, Serialize)]
pub struct Status {
    pub path: String,
    pub version: String,
    /// None when this Claude Code version cannot report it.
    pub logged_in: Option<bool>,
    pub auth_method: Option<String>,
    pub api_provider: Option<String>,
}

async fn probe(bin: &Path, args: &[&str]) -> AppResult<std::process::Output> {
    let fut = command(bin).args(args).stdout(Stdio::piped()).stderr(Stdio::piped()).output();
    tokio::time::timeout(PROBE_TIMEOUT, fut)
        .await
        .map_err(|_| AppError::Timeout(format!("{} {} did not answer", bin.display(), args.join(" "))))?
        .map_err(|e| AppError::Unavailable(format!("cannot run {}: {e}", bin.display())))
}

/// Which `claude` would run, its version, and whether it is signed in. Never reads credentials.
pub async fn status(configured: &str) -> AppResult<Status> {
    let bin = locate(configured).await?;
    let out = probe(&bin, &["--version"]).await?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(AppError::Unavailable(format!("{} --version failed: {}", bin.display(), err.trim())));
    }
    let version = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    let auth = probe(&bin, &["auth", "status", "--json"])
        .await
        .ok()
        .and_then(|o| serde_json::from_slice::<Value>(&o.stdout).ok())
        .unwrap_or(Value::Null);
    let text = |k: &str| auth[k].as_str().map(str::to_owned);
    Ok(Status {
        path: bin.display().to_string(),
        version,
        logged_in: auth["loggedIn"].as_bool(),
        auth_method: text("authMethod"),
        api_provider: text("apiProvider"),
    })
}

// --- run ----------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize)]
pub struct RunRequest {
    /// The first user message.
    pub prompt: String,
    pub system_prompt: String,
    pub tools: Vec<ToolDef>,
    /// Model alias (`opus`, `sonnet`, …) or full name; empty = the user's Claude Code default.
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct RunEnd {
    pub exit_code: Option<i32>,
    /// How many `result` events Claude Code printed (one per answered user message).
    pub results: u32,
}

#[derive(Clone, Serialize)]
struct EventPayload {
    job_id: String,
    event: Value,
}

#[derive(Clone, Serialize)]
struct ToolCallPayload {
    job_id: String,
    call_id: String,
    name: String,
    arguments: Value,
}

fn valid_model(m: &str) -> bool {
    !m.is_empty() && m.len() <= 100 && !m.starts_with('-') && m.chars().all(|c| c.is_ascii_alphanumeric() || "._-[]:@/".contains(c))
}

fn safe_job_id(job_id: &str) -> AppResult<&str> {
    if !job_id.is_empty() && job_id.len() <= 100 && job_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        Ok(job_id)
    } else {
        Err(AppError::InvalidInput(format!("invalid job id {job_id:?}")))
    }
}

fn write_private(path: &Path, contents: &str) -> AppResult<()> {
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    use std::io::Write;
    opts.open(path)?.write_all(contents.as_bytes())?;
    Ok(())
}

/// The `claude -p` invocation: our MCP server only, no built-in tools, no user/project settings,
/// nothing saved to Claude Code's session history.
fn run_args(system_prompt_file: &Path, mcp_config_file: &Path, model: Option<&str>, effort: Option<&str>) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = [
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--tools",
        "",
        "--strict-mcp-config",
        "--allowedTools",
        &format!("mcp__{}", mcp::SERVER_NAME),
        "--permission-mode",
        "dontAsk",
        "--setting-sources",
        "",
        "--disable-slash-commands",
        "--no-session-persistence",
    ]
    .iter()
    .map(Into::into)
    .collect();
    args.push("--mcp-config".into());
    args.push(mcp_config_file.into());
    args.push("--system-prompt-file".into());
    args.push(system_prompt_file.into());
    if let Some(m) = model {
        args.push("--model".into());
        args.push(m.into());
    }
    if let Some(e) = effort {
        args.push("--effort".into());
        args.push(e.into());
    }
    args
}

fn mcp_config(server: &mcp::McpServer) -> String {
    json!({
        "mcpServers": {
            mcp::SERVER_NAME: {
                "type": "http",
                "url": server.url,
                "headers": { "Authorization": format!("Bearer {}", server.token) },
            }
        }
    })
    .to_string()
}

/// Run Claude Code for one AI turn. Resolves when Claude Code exits (after `close`), or is aborted
/// by cancelling the job, which kills the process and stops the MCP server.
pub async fn run(
    app: AppHandle,
    runs: Arc<ClaudeRuns>,
    work_dir: PathBuf,
    job_id: String,
    configured: String,
    req: RunRequest,
) -> AppResult<RunEnd> {
    let safe_id = safe_job_id(&job_id)?.to_owned();
    let model = req.model.as_deref().map(str::trim).filter(|m| !m.is_empty());
    if let Some(m) = model {
        if !valid_model(m) {
            return Err(AppError::InvalidInput(format!("invalid model name {m:?}")));
        }
    }
    let effort = req.effort.as_deref().filter(|e| !e.is_empty());
    if let Some(e) = effort {
        if !EFFORTS.contains(&e) {
            return Err(AppError::InvalidInput(format!("invalid effort {e:?}")));
        }
    }
    let bin = locate(&configured).await?;
    std::fs::create_dir_all(&work_dir)?;

    let handler: CallHandler = {
        let (app, runs, job) = (app.clone(), runs.clone(), job_id.clone());
        Arc::new(move |name, arguments| {
            let (app, runs, job) = (app.clone(), runs.clone(), job.clone());
            Box::pin(async move {
                let call_id = uuid::Uuid::new_v4().to_string();
                let rx = runs.register_call(&job, &call_id);
                let payload = ToolCallPayload { job_id: job.clone(), call_id: call_id.clone(), name, arguments };
                if app.emit(TOOL_CALL, payload).is_err() {
                    runs.drop_call(&call_id);
                    return ToolOutcome { text: "libreOSINT could not run the tool".into(), is_error: true };
                }
                match tokio::time::timeout(TOOL_CALL_TIMEOUT, rx).await {
                    Ok(Ok(outcome)) => outcome,
                    Ok(Err(_)) => ToolOutcome { text: "cancelled".into(), is_error: true },
                    Err(_) => {
                        runs.drop_call(&call_id);
                        ToolOutcome { text: "the tool did not finish in time".into(), is_error: true }
                    }
                }
            })
        })
    };
    let server = mcp::start(req.tools, handler).await?;
    let _guard = JobGuard { runs: runs.clone(), job_id: job_id.clone() };

    let system_file = work_dir.join(format!("{safe_id}.system.md"));
    let mcp_file = work_dir.join(format!("{safe_id}.mcp.json"));
    let _files = RunFiles(vec![system_file.clone(), mcp_file.clone()]);
    write_private(&system_file, &req.system_prompt)?;
    write_private(&mcp_file, &mcp_config(&server))?;

    let mut child = command(&bin)
        .args(run_args(&system_file, &mcp_file, model, effort))
        .current_dir(&work_dir)
        // Lookups can take minutes; Claude Code's default MCP tool timeout is shorter on some versions.
        .env("MCP_TOOL_TIMEOUT", (TOOL_CALL_TIMEOUT.as_millis() + 60_000).to_string())
        .env("MCP_TIMEOUT", "30000")
        .env("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| AppError::Unavailable(format!("cannot start Claude Code ({}): {e}", bin.display())))?;

    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    tx.send(user_line(&req.prompt)).expect("receiver is alive");
    runs.lock().inputs.insert(job_id.clone(), tx);

    let mut stdin = child.stdin.take().expect("stdin is piped");
    let _writer = AbortOnDrop(tokio::spawn(async move {
        while let Some(line) = rx.recv().await {
            if stdin.write_all(line.as_bytes()).await.is_err() || stdin.write_all(b"\n").await.is_err() || stdin.flush().await.is_err() {
                break;
            }
        }
        // Dropping stdin here tells Claude Code there is nothing more to answer.
    }));

    let mut stderr = child.stderr.take().expect("stderr is piped");
    let stderr_task = AbortOnDrop(tokio::spawn(async move {
        let mut all = Vec::new();
        let _ = stderr.read_to_end(&mut all).await;
        let text = String::from_utf8_lossy(&all);
        let tail: String = text.chars().rev().take(STDERR_TAIL).collect::<Vec<_>>().into_iter().rev().collect();
        tail.trim().to_owned()
    }));

    let mut results = 0u32;
    let mut lines = BufReader::new(child.stdout.take().expect("stdout is piped")).lines();
    while let Some(line) = lines.next_line().await? {
        let Ok(event) = serde_json::from_str::<Value>(&line) else { continue };
        if event["type"] == "result" {
            results += 1;
        }
        let _ = app.emit(EVENT, EventPayload { job_id: job_id.clone(), event });
    }
    let exit = child.wait().await?;
    drop(server);
    let mut stderr_task = stderr_task;
    let stderr_tail = match tokio::time::timeout(Duration::from_secs(2), &mut stderr_task.0).await {
        Ok(Ok(t)) => t,
        _ => String::new(),
    };
    if results == 0 {
        let detail = if stderr_tail.is_empty() { String::new() } else { format!(": {stderr_tail}") };
        return Err(AppError::Unavailable(format!(
            "Claude Code stopped before answering (exit {}){detail}",
            exit.code().map_or("signal".into(), |c| c.to_string())
        )));
    }
    Ok(RunEnd { exit_code: exit.code(), results })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_lines_are_stream_json_user_messages() {
        let v: Value = serde_json::from_str(&user_line("hi \"there\"")).unwrap();
        assert_eq!(v["type"], "user");
        assert_eq!(v["message"]["role"], "user");
        assert_eq!(v["message"]["content"][0]["text"], "hi \"there\"");
    }

    #[test]
    fn strips_only_parent_session_vars() {
        assert!(is_parent_session_var("CLAUDECODE"));
        assert!(is_parent_session_var("CLAUDE_CODE_ENTRYPOINT"));
        assert!(is_parent_session_var("CLAUDE_AGENT_SDK_MCP_NO_PREFIX"));
        assert!(!is_parent_session_var("CLAUDE_CODE_USE_BEDROCK"));
        assert!(!is_parent_session_var("CLAUDE_CODE_OAUTH_TOKEN"));
        assert!(!is_parent_session_var("ANTHROPIC_API_KEY"));
        assert!(!is_parent_session_var("PATH"));
    }

    #[test]
    fn validates_model_and_job_ids() {
        assert!(valid_model("opus"));
        assert!(valid_model("claude-sonnet-5-5"));
        assert!(valid_model("sonnet[1m]"));
        assert!(!valid_model("--dangerously-skip-permissions"));
        assert!(!valid_model("opus; rm -rf"));
        assert!(safe_job_id("claude-1a2b_3").is_ok());
        assert!(safe_job_id("../../etc/passwd").is_err());
        assert!(safe_job_id("").is_err());
    }

    #[test]
    fn args_allow_only_our_mcp_server() {
        let args: Vec<String> = run_args(Path::new("/w/s.md"), Path::new("/w/m.json"), Some("opus"), None)
            .into_iter()
            .map(|a| a.into_string().unwrap())
            .collect();
        let after = |flag: &str| args[args.iter().position(|a| a == flag).unwrap() + 1].clone();
        assert_eq!(after("--tools"), "");
        assert_eq!(after("--allowedTools"), "mcp__libreosint");
        assert_eq!(after("--permission-mode"), "dontAsk");
        assert_eq!(after("--mcp-config"), "/w/m.json");
        assert_eq!(after("--model"), "opus");
        assert!(args.contains(&"--strict-mcp-config".to_owned()));
        assert!(args.contains(&"--no-session-persistence".to_owned()));
        assert!(!args.iter().any(|a| a.contains("skip-permissions") || a == "bypassPermissions"));
    }

    #[tokio::test]
    async fn configured_path_must_exist() {
        let err = locate("/definitely/not/here/claude").await.unwrap_err();
        assert!(matches!(err, AppError::NotFound(_)), "{err}");
    }

    #[tokio::test]
    async fn job_state_is_forgotten() {
        let runs = Arc::new(ClaudeRuns::default());
        let rx = runs.register_call("job", "c1");
        let (tx, _rx2) = mpsc::unbounded_channel();
        runs.lock().inputs.insert("job".into(), tx);
        assert!(runs.send("job", "more").is_ok());
        drop(JobGuard { runs: runs.clone(), job_id: "job".into() });
        assert!(rx.await.is_err(), "pending call is dropped");
        assert!(!runs.tool_result("c1", ToolOutcome { text: "x".into(), is_error: false }));
        assert!(runs.send("job", "more").is_err());
    }

    /// Runs the real CLI against our MCP server, up to the point where Claude Code would call the model:
    /// its init event must list our server as connected with our tool. Needs no sign-in and makes no
    /// model request when signed out. `CLAUDE_BIN=/path/to/claude cargo test -- --ignored claude_code_connects`
    #[tokio::test]
    #[ignore]
    async fn claude_code_connects_to_our_mcp_server() {
        let bin = std::env::var("CLAUDE_BIN").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from("claude"));
        let dir = tempfile::tempdir().unwrap();
        let tools =
            vec![ToolDef { name: "echo".into(), description: "Echo".into(), input_schema: json!({"type":"object","properties":{}}) }];
        let handler: CallHandler = Arc::new(|_, _| Box::pin(async { ToolOutcome { text: "ok".into(), is_error: false } }));
        let server = mcp::start(tools, handler).await.unwrap();
        let (sys, cfg) = (dir.path().join("s.md"), dir.path().join("m.json"));
        write_private(&sys, "You are a test.").unwrap();
        write_private(&cfg, &mcp_config(&server)).unwrap();
        let mut child = command(&bin)
            .args(run_args(&sys, &cfg, None, None))
            .current_dir(dir.path())
            .env_remove("ANTHROPIC_API_KEY")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        stdin.write_all(format!("{}\n", user_line("say hi")).as_bytes()).await.unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let init = loop {
            let line = tokio::time::timeout(Duration::from_secs(60), lines.next_line()).await.unwrap().unwrap().expect("init event");
            let v: Value = serde_json::from_str(&line).unwrap();
            if v["type"] == "system" && v["subtype"] == "init" {
                break v;
            }
        };
        drop(stdin);
        let _ = child.kill().await;
        let server_status = init["mcp_servers"].as_array().unwrap().iter().find(|s| s["name"] == "libreosint").cloned().unwrap();
        assert_eq!(server_status["status"], "connected", "{init}");
        let tools: Vec<&str> = init["tools"].as_array().unwrap().iter().filter_map(Value::as_str).collect();
        assert_eq!(tools, ["mcp__libreosint__echo"], "only our tool, no built-ins: {init}");
    }
}
