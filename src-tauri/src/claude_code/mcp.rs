//! Minimal MCP server (Streamable HTTP transport, JSON responses only) on 127.0.0.1.
//!
//! Claude Code connects to it during an AI Investigator run to call libreOSINT's tools. Each run gets
//! its own server on a random port with a random bearer token; dropping [`McpServer`] stops it and every
//! open connection. Only what Claude Code needs is implemented: `initialize`, `ping`, `tools/list` and
//! `tools/call` over POST. GET (server-sent events) and DELETE answer 405, which the spec allows.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::{JoinHandle, JoinSet};

use crate::error::AppResult;

pub const SERVER_NAME: &str = "libreosint";
const PATH: &str = "/mcp";
const LATEST_PROTOCOL: &str = "2025-06-18";
const SUPPORTED_PROTOCOLS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];
const MAX_HEAD: usize = 64 * 1024;
const MAX_BODY: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// What a tool call returned: text for the model, and whether it is an error.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolOutcome {
    pub text: String,
    #[serde(default)]
    pub is_error: bool,
}

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;
/// Runs one tool call: `(tool name, arguments)` → outcome.
pub type CallHandler = Arc<dyn Fn(String, Value) -> BoxFuture<ToolOutcome> + Send + Sync>;

pub struct McpServer {
    pub url: String,
    pub token: String,
    task: JoinHandle<()>,
}

impl Drop for McpServer {
    fn drop(&mut self) {
        // The accept task owns the JoinSet of connections, so this closes them too.
        self.task.abort();
    }
}

struct Shared {
    token: String,
    tools: Vec<ToolDef>,
    handler: CallHandler,
}

pub async fn start(tools: Vec<ToolDef>, handler: CallHandler) -> AppResult<McpServer> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let token = uuid::Uuid::new_v4().simple().to_string();
    let shared = Arc::new(Shared { token: token.clone(), tools, handler });
    let task = tokio::spawn(async move {
        let mut conns = JoinSet::new();
        loop {
            tokio::select! {
                accepted = listener.accept() => match accepted {
                    Ok((sock, _)) => { conns.spawn(serve_conn(sock, shared.clone())); }
                    Err(_) => break,
                },
                Some(_) = conns.join_next(), if !conns.is_empty() => {}
            }
        }
    });
    Ok(McpServer { url: format!("http://{addr}{PATH}"), token, task })
}

struct Request {
    method: String,
    path: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Request {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }
}

struct Response {
    status: u16,
    reason: &'static str,
    body: Option<Value>,
    allow: bool,
}

impl Response {
    fn empty(status: u16, reason: &'static str) -> Self {
        Self { status, reason, body: None, allow: false }
    }
    fn json(body: Value) -> Self {
        Self { status: 200, reason: "OK", body: Some(body), allow: false }
    }
}

async fn serve_conn(mut sock: TcpStream, shared: Arc<Shared>) {
    let mut buf = Vec::new();
    loop {
        let req = match read_request(&mut sock, &mut buf).await {
            Ok(Some(r)) => r,
            Ok(None) => return,
            Err(status) => {
                let _ = write_response(&mut sock, &Response::empty(status.0, status.1), true).await;
                return;
            }
        };
        let close = req.header("connection").is_some_and(|v| v.eq_ignore_ascii_case("close"));
        let resp = handle(&req, &shared).await;
        if write_response(&mut sock, &resp, close).await.is_err() || close {
            return;
        }
    }
}

/// Read one HTTP/1.1 request. `Ok(None)` = the client closed the connection between requests.
async fn read_request(sock: &mut TcpStream, buf: &mut Vec<u8>) -> Result<Option<Request>, (u16, &'static str)> {
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        if let Some(i) = find(buf, b"\r\n\r\n") {
            break i;
        }
        if buf.len() > MAX_HEAD {
            return Err((431, "Request Header Fields Too Large"));
        }
        match sock.read(&mut chunk).await {
            Ok(0) | Err(_) => return Ok(None),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or_default().split(' ');
    let (method, path) = (first.next().unwrap_or_default().to_owned(), first.next().unwrap_or_default().to_owned());
    let headers: Vec<(String, String)> =
        lines.filter_map(|l| l.split_once(':')).map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_owned())).collect();
    if headers.iter().any(|(k, v)| k == "transfer-encoding" && !v.eq_ignore_ascii_case("identity")) {
        return Err((411, "Length Required"));
    }
    let len = match headers.iter().find(|(k, _)| k == "content-length") {
        Some((_, v)) => v.parse::<usize>().map_err(|_| (400, "Bad Request"))?,
        None => 0,
    };
    if len > MAX_BODY {
        return Err((413, "Payload Too Large"));
    }
    let start = head_end + 4;
    while buf.len() < start + len {
        match sock.read(&mut chunk).await {
            Ok(0) | Err(_) => return Ok(None),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    let body = buf[start..start + len].to_vec();
    buf.drain(..start + len);
    Ok(Some(Request { method, path, headers, body }))
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

async fn write_response(sock: &mut TcpStream, resp: &Response, close: bool) -> std::io::Result<()> {
    let body = resp.body.as_ref().map(|b| b.to_string()).unwrap_or_default();
    let mut head = format!("HTTP/1.1 {} {}\r\nContent-Length: {}\r\n", resp.status, resp.reason, body.len());
    if resp.body.is_some() {
        head.push_str("Content-Type: application/json\r\n");
    }
    if resp.allow {
        head.push_str("Allow: POST\r\n");
    }
    head.push_str(if close { "Connection: close\r\n\r\n" } else { "Connection: keep-alive\r\n\r\n" });
    sock.write_all(head.as_bytes()).await?;
    sock.write_all(body.as_bytes()).await?;
    sock.flush().await
}

async fn handle(req: &Request, shared: &Shared) -> Response {
    // Browsers always send Origin; Claude Code does not. Refusing it blocks pages on this computer
    // from reaching the server (DNS rebinding), on top of the token check.
    if req.header("origin").is_some() {
        return Response::empty(403, "Forbidden");
    }
    if req.header("authorization") != Some(format!("Bearer {}", shared.token).as_str()) {
        return Response::empty(401, "Unauthorized");
    }
    if req.path.split('?').next() != Some(PATH) {
        return Response::empty(404, "Not Found");
    }
    if req.method != "POST" {
        return Response { allow: true, ..Response::empty(405, "Method Not Allowed") };
    }
    let Ok(msg) = serde_json::from_slice::<Value>(&req.body) else {
        return Response::json(rpc_error(Value::Null, -32700, "parse error"));
    };
    match msg {
        Value::Array(batch) => {
            let mut out = Vec::new();
            for m in batch {
                if let Some(r) = dispatch(m, shared).await {
                    out.push(r);
                }
            }
            if out.is_empty() {
                Response::empty(202, "Accepted")
            } else {
                Response::json(Value::Array(out))
            }
        }
        m => match dispatch(m, shared).await {
            Some(r) => Response::json(r),
            None => Response::empty(202, "Accepted"),
        },
    }
}

/// Answer one JSON-RPC message. Notifications and responses get no reply.
async fn dispatch(msg: Value, shared: &Shared) -> Option<Value> {
    let id = msg.get("id").cloned()?;
    let Some(method) = msg.get("method").and_then(Value::as_str) else {
        return None; // a response to something we never sent
    };
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let result = match method {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or(LATEST_PROTOCOL);
            let version = if SUPPORTED_PROTOCOLS.contains(&asked) { asked } else { LATEST_PROTOCOL };
            json!({
                "protocolVersion": version,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": SERVER_NAME, "version": env!("CARGO_PKG_VERSION") },
            })
        }
        "ping" => json!({}),
        "tools/list" => json!({
            "tools": shared.tools.iter().map(|t| json!({
                "name": t.name,
                "description": t.description,
                "inputSchema": t.input_schema,
            })).collect::<Vec<_>>(),
        }),
        "tools/call" => {
            let name = params["name"].as_str().unwrap_or_default().to_owned();
            let outcome = if shared.tools.iter().any(|t| t.name == name) {
                let args = match params.get("arguments") {
                    Some(a @ Value::Object(_)) => a.clone(),
                    _ => json!({}),
                };
                (shared.handler)(name, args).await
            } else {
                ToolOutcome { text: format!("unknown tool {name:?}"), is_error: true }
            };
            json!({ "content": [{ "type": "text", "text": outcome.text }], "isError": outcome.is_error })
        }
        _ => return Some(rpc_error(id, -32601, &format!("method not found: {method}"))),
    };
    Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

fn rpc_error(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn echo_server_tools() -> (Vec<ToolDef>, CallHandler) {
        let tools = vec![ToolDef {
            name: "echo".into(),
            description: "Echo the value".into(),
            input_schema: json!({ "type": "object", "properties": { "value": { "type": "string" } } }),
        }];
        let handler: CallHandler = Arc::new(|name, args| {
            Box::pin(async move { ToolOutcome { text: format!("{name}:{}", args["value"].as_str().unwrap_or("")), is_error: false } })
        });
        (tools, handler)
    }

    async fn post(server: &McpServer, token: &str, body: Value) -> reqwest::Response {
        reqwest::Client::new().post(&server.url).bearer_auth(token).json(&body).send().await.unwrap()
    }

    #[tokio::test]
    async fn speaks_enough_mcp_for_tools() {
        let (tools, handler) = echo_server_tools();
        let server = start(tools, handler).await.unwrap();
        let tok = server.token.clone();

        let init =
            post(&server, &tok, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}})).await;
        assert_eq!(init.status(), 200);
        let init: Value = init.json().await.unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(init["result"]["serverInfo"]["name"], SERVER_NAME);

        let note = post(&server, &tok, json!({"jsonrpc":"2.0","method":"notifications/initialized"})).await;
        assert_eq!(note.status(), 202);

        let list: Value = post(&server, &tok, json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await.json().await.unwrap();
        assert_eq!(list["result"]["tools"][0]["name"], "echo");
        assert!(list["result"]["tools"][0]["inputSchema"].is_object());

        let call: Value =
            post(&server, &tok, json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"echo","arguments":{"value":"hi"}}}))
                .await
                .json()
                .await
                .unwrap();
        assert_eq!(call["result"]["content"][0]["text"], "echo:hi");
        assert_eq!(call["result"]["isError"], false);

        let unknown: Value =
            post(&server, &tok, json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"nope"}})).await.json().await.unwrap();
        assert_eq!(unknown["result"]["isError"], true);

        let missing: Value = post(&server, &tok, json!({"jsonrpc":"2.0","id":5,"method":"resources/list"})).await.json().await.unwrap();
        assert_eq!(missing["error"]["code"], -32601);
    }

    #[tokio::test]
    async fn refuses_wrong_token_browsers_and_other_methods() {
        let (tools, handler) = echo_server_tools();
        let server = start(tools, handler).await.unwrap();
        let body = json!({"jsonrpc":"2.0","id":1,"method":"ping"});
        assert_eq!(post(&server, "wrong", body.clone()).await.status(), 401);

        let client = reqwest::Client::new();
        let from_page =
            client.post(&server.url).bearer_auth(&server.token).header("Origin", "http://evil.test").json(&body).send().await.unwrap();
        assert_eq!(from_page.status(), 403);

        let get = client.get(&server.url).bearer_auth(&server.token).send().await.unwrap();
        assert_eq!(get.status(), 405);

        let other_path = client.post(server.url.replace("/mcp", "/x")).bearer_auth(&server.token).json(&body).send().await.unwrap();
        assert_eq!(other_path.status(), 404);
    }

    #[tokio::test]
    async fn dropping_the_server_closes_the_port() {
        let (tools, handler) = echo_server_tools();
        let server = start(tools, handler).await.unwrap();
        let url = server.url.clone();
        drop(server);
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(reqwest::Client::new().post(&url).body("{}").send().await.is_err());
    }
}
