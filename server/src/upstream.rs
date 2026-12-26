use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{mpsc, oneshot, Mutex};
use tower_lsp::lsp_types::{MessageType, PublishDiagnosticsParams};
use tower_lsp::Client;
use tracing::{debug, info, warn};

const MAX_HEADER_LINE: u64 = 8 * 1024;
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;
const WRITER_QUEUE: usize = 256;

type Pending = Arc<StdMutex<HashMap<i64, oneshot::Sender<Value>>>>;

/// Async JSON-RPC client wrapping the native `blood lsp` compiler server.
///
/// A dedicated writer task owns the child's stdin. Handlers only enqueue whole
/// frames, so cancelling a handler cannot leave half a frame in the pipe.
/// The reader distinguishes responses from server-to-client requests, wakes
/// pending callers when the child dies, and rejects malformed framing instead
/// of trying to resynchronise a corrupt stream.
pub struct UpstreamClient {
    writer: mpsc::Sender<Value>,
    pending: Pending,
    next_id: AtomicI64,
    alive: Arc<AtomicBool>,
    server_version: Option<String>,
    child: Arc<Mutex<Child>>,
}

struct PendingGuard {
    id: i64,
    pending: Pending,
    writer: mpsc::Sender<Value>,
    armed: bool,
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let removed = self
            .pending
            .lock()
            .map(|mut pending| pending.remove(&self.id).is_some())
            .unwrap_or(false);
        if removed {
            // The editor cancelled (or abandoned) this request. Tell upstream
            // instead of letting it spend time on a response nobody will read.
            let _ = self.writer.try_send(json!({
                "jsonrpc": "2.0",
                "method": "$/cancelRequest",
                "params": { "id": self.id },
            }));
        }
    }
}

impl UpstreamClient {
    /// Spawn `blood lsp` in `workspace_root`, send `initialize`/`initialized`, and start reading
    /// responses + notifications in the background.
    pub async fn start(
        blood_bin: &str,
        workspace_root: Option<&Path>,
        root_uri: Option<String>,
        workspace_folders: Vec<(String, String)>,
        client: Client,
    ) -> Option<Self> {
        let mut cmd = Command::new(blood_bin);
        cmd.arg("lsp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        if let Some(root) = workspace_root {
            if root.is_dir() {
                cmd.current_dir(root);
            }
        }

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(err) => {
                warn!(
                    blood_bin,
                    %err,
                    "failed to spawn native `blood lsp`; continuing in standalone mode"
                );
                return None;
            }
        };

        let stdin = child.stdin.take()?;
        let stdout = child.stdout.take()?;

        let pending: Pending = Arc::new(StdMutex::new(HashMap::new()));
        let alive = Arc::new(AtomicBool::new(true));
        let (writer, writer_rx) = mpsc::channel(WRITER_QUEUE);

        tokio::spawn(writer_loop(stdin, writer_rx, Arc::clone(&alive)));
        tokio::spawn(read_loop(
            stdout,
            Arc::clone(&pending),
            Arc::clone(&alive),
            writer.clone(),
            client,
            root_uri.clone(),
        ));

        let mut upstream = Self {
            writer,
            pending,
            next_id: AtomicI64::new(1),
            alive,
            server_version: None,
            child: Arc::new(Mutex::new(child)),
        };

        let workspace_folders_json: Vec<Value> = workspace_folders
            .iter()
            .map(|(uri, name)| json!({ "uri": uri, "name": name }))
            .collect();
        let init_params = json!({
            "processId": std::process::id(),
            "rootUri": root_uri,
            "workspaceFolders": workspace_folders_json,
            "capabilities": {
                "textDocument": {
                    "publishDiagnostics": { "versionSupport": true },
                    "hover": { "contentFormat": ["markdown", "plaintext"] },
                    "documentSymbol": { "hierarchicalDocumentSymbolSupport": true },
                    "foldingRange": {}
                },
                "workspace": {
                    "configuration": true
                },
                "window": {
                    "workDoneProgress": true
                }
            }
        });

        match upstream
            .request("initialize", init_params, Duration::from_secs(10))
            .await
        {
            Some(resp) if resp.get("result").is_some() && resp.get("error").is_none() => {
                upstream.server_version = resp
                    .pointer("/result/serverInfo/version")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                info!(
                    version = upstream.server_version.as_deref().unwrap_or("unknown"),
                    "connected to native `blood lsp`"
                );
                upstream.notify("initialized", json!({})).await;
                Some(upstream)
            }
            Some(resp) => {
                warn!(
                    error = %resp.get("error").cloned().unwrap_or(serde_json::Value::Null),
                    "native `blood lsp` rejected initialize; continuing standalone"
                );
                upstream.kill().await;
                None
            }
            None => {
                warn!("native `blood lsp` did not answer initialize; continuing standalone");
                upstream.kill().await;
                None
            }
        }
    }

    pub fn server_version(&self) -> Option<&str> {
        self.server_version.as_deref()
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    pub async fn notify(&self, method: &str, params: Value) {
        self.enqueue(json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }));
    }

    async fn notify_no_params(&self, method: &str) {
        self.enqueue(json!({
            "jsonrpc": "2.0",
            "method": method,
        }));
    }

    fn enqueue(&self, msg: Value) {
        if !self.is_alive() {
            return;
        }
        if let Err(err) = self.writer.try_send(msg) {
            debug!(%err, "failed to enqueue message for upstream `blood lsp`");
        }
    }

    pub async fn request(&self, method: &str, params: Value, timeout: Duration) -> Option<Value> {
        self.request_inner(method, Some(params), timeout).await
    }

    async fn request_no_params(&self, method: &str, timeout: Duration) -> Option<Value> {
        self.request_inner(method, None, timeout).await
    }

    async fn request_inner(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Option<Value> {
        if !self.is_alive() {
            return None;
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut pending = self.pending.lock().ok()?;
            pending.insert(id, tx);
        }
        let mut guard = PendingGuard {
            id,
            pending: Arc::clone(&self.pending),
            writer: self.writer.clone(),
            armed: true,
        };

        let mut msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
        });
        if let Some(params) = params {
            msg["params"] = params;
        }
        if self.writer.try_send(msg).is_err() {
            debug!(method, "failed to enqueue request for upstream `blood lsp`");
            return None;
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(val)) => {
                guard.armed = false;
                Some(val)
            }
            Ok(Err(_)) => {
                guard.armed = false;
                None
            }
            Err(_) => {
                debug!(method, id, "upstream `blood lsp` request timed out");
                // Dropping the armed guard removes the pending entry and sends
                // $/cancelRequest.
                None
            }
        }
    }

    pub async fn shutdown(&self) {
        if self.is_alive() {
            let _ = self
                .request_no_params("shutdown", Duration::from_secs(2))
                .await;
            self.notify_no_params("exit").await;
        }
        // Give the child a brief chance to exit cleanly, then make sure it
        // cannot outlive the proxy as an orphan.
        let mut child = self.child.lock().await;
        match tokio::time::timeout(Duration::from_millis(500), child.wait()).await {
            Ok(_) => {}
            Err(_) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
        }
        self.alive.store(false, Ordering::Release);
    }

    async fn kill(&self) {
        self.alive.store(false, Ordering::Release);
        let mut child = self.child.lock().await;
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
}

async fn writer_loop(mut stdin: ChildStdin, mut rx: mpsc::Receiver<Value>, alive: Arc<AtomicBool>) {
    while let Some(msg) = rx.recv().await {
        let Ok(body) = serde_json::to_vec(&msg) else {
            continue;
        };
        let header = format!("Content-Length: {}\r\n\r\n", body.len());
        if stdin.write_all(header.as_bytes()).await.is_err()
            || stdin.write_all(&body).await.is_err()
            || stdin.flush().await.is_err()
        {
            debug!("upstream `blood lsp` stdin closed");
            break;
        }
    }
    alive.store(false, Ordering::Release);
}

fn fail_pending(pending: &Pending) {
    if let Ok(mut pending) = pending.lock() {
        // Dropping every sender wakes requesters immediately instead of
        // leaving them to wait for their full timeout after upstream death.
        pending.clear();
    }
}

async fn read_loop(
    stdout: tokio::process::ChildStdout,
    pending: Pending,
    alive: Arc<AtomicBool>,
    writer: mpsc::Sender<Value>,
    client: Client,
    root_uri: Option<String>,
) {
    let result = read_messages(stdout, &pending, &writer, &client, root_uri).await;
    if let Err(err) = result {
        debug!(%err, "upstream `blood lsp` reader stopped");
    }
    alive.store(false, Ordering::Release);
    fail_pending(&pending);
}

async fn read_messages(
    stdout: tokio::process::ChildStdout,
    pending: &Pending,
    writer: &mpsc::Sender<Value>,
    client: &Client,
    root_uri: Option<String>,
) -> std::io::Result<()> {
    let mut reader = BufReader::new(stdout);
    loop {
        let mut content_length: Option<usize> = None;
        let mut header_bytes = 0usize;
        loop {
            let mut line = String::new();
            let read = (&mut reader)
                .take(MAX_HEADER_LINE + 1)
                .read_line(&mut line)
                .await?;
            if read == 0 {
                return Ok(());
            }
            if read as u64 > MAX_HEADER_LINE {
                return Err(invalid_data("upstream header line too long"));
            }
            header_bytes += read;
            if header_bytes > MAX_HEADER_BYTES {
                return Err(invalid_data("upstream headers too large"));
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                break;
            }
            let Some((name, value)) = trimmed.split_once(':') else {
                return Err(invalid_data("malformed upstream header"));
            };
            if name.trim().eq_ignore_ascii_case("Content-Length") {
                if content_length.is_some() {
                    return Err(invalid_data("duplicate upstream Content-Length"));
                }
                content_length = Some(
                    value
                        .trim()
                        .parse::<usize>()
                        .map_err(|_| invalid_data("invalid upstream Content-Length"))?,
                );
            }
        }

        let len = content_length.ok_or_else(|| invalid_data("missing upstream Content-Length"))?;
        if len > MAX_MESSAGE_BYTES {
            return Err(invalid_data("upstream message too large"));
        }
        let mut buf = vec![0u8; len];
        reader.read_exact(&mut buf).await?;
        let msg: Value =
            serde_json::from_slice(&buf).map_err(|_| invalid_data("invalid upstream JSON"))?;

        let method = msg.get("method").and_then(Value::as_str);
        let id = msg.get("id").cloned();
        match (method, id) {
            (Some(method), Some(id)) => {
                // Server-to-client request. It must be answered; treating it
                // as a response and dropping it can hang upstream forever.
                let response = server_request_response(method, &msg, id, root_uri.as_deref());
                let _ = writer.try_send(response);
            }
            (Some(method), None) => {
                handle_notification(method, &msg, client).await;
            }
            (None, Some(id)) => {
                if let Some(id) = id.as_i64() {
                    let sender = pending
                        .lock()
                        .ok()
                        .and_then(|mut pending| pending.remove(&id));
                    if let Some(sender) = sender {
                        let _ = sender.send(msg);
                    }
                }
            }
            (None, None) => {
                debug!("ignoring upstream message with neither method nor id");
            }
        }
    }
}

fn invalid_data(message: &'static str) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, message)
}

fn server_request_response(method: &str, msg: &Value, id: Value, root_uri: Option<&str>) -> Value {
    let result = match method {
        "workspace/configuration" => {
            let count = msg
                .pointer("/params/items")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            Some(Value::Array(vec![Value::Null; count]))
        }
        "window/workDoneProgress/create" | "window/showMessageRequest" => Some(Value::Null),
        "workspace/workspaceFolders" => Some(match root_uri {
            Some(uri) => json!([{ "uri": uri, "name": "workspace" }]),
            None => Value::Null,
        }),
        "workspace/applyEdit" => Some(json!({
            "applied": false,
            "failureReason": "blood-lsp does not proxy workspace edits from upstream"
        })),
        _ => None,
    };

    match result {
        Some(result) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result,
        }),
        None => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32601,
                "message": format!("method not supported by blood-lsp proxy: {method}"),
            },
        }),
    }
}

async fn handle_notification(method: &str, msg: &Value, client: &Client) {
    match method {
        "textDocument/publishDiagnostics" => {
            if let Some(params) = msg.get("params").cloned() {
                if let Ok(diag_params) = serde_json::from_value::<PublishDiagnosticsParams>(params)
                {
                    client
                        .publish_diagnostics(
                            diag_params.uri,
                            diag_params.diagnostics,
                            diag_params.version,
                        )
                        .await;
                }
            }
        }
        "window/logMessage" | "window/showMessage" => {
            let Some(params) = msg.get("params") else {
                return;
            };
            let message = params
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let message_type = match params.get("type").and_then(Value::as_u64) {
                Some(1) => MessageType::ERROR,
                Some(2) => MessageType::WARNING,
                Some(4) => MessageType::LOG,
                _ => MessageType::INFO,
            };
            if method == "window/logMessage" {
                client.log_message(message_type, message).await;
            } else {
                client.show_message(message_type, message).await;
            }
        }
        _ => {
            debug!(method, "ignoring upstream notification");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_server_configuration_request() {
        let msg = json!({
            "jsonrpc": "2.0",
            "id": "cfg-1",
            "method": "workspace/configuration",
            "params": { "items": [{ "section": "blood" }, {}] }
        });
        let response =
            server_request_response("workspace/configuration", &msg, json!("cfg-1"), None);
        assert_eq!(response["id"], json!("cfg-1"));
        assert_eq!(response["result"], json!([null, null]));
    }

    #[test]
    fn rejects_unsupported_server_request_instead_of_dropping_it() {
        let msg = json!({ "jsonrpc": "2.0", "id": 7, "method": "client/registerCapability" });
        let response = server_request_response("client/registerCapability", &msg, json!(7), None);
        assert_eq!(response["error"]["code"], json!(-32601));
    }
}
