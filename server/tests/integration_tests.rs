use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{json, Value};
use tempfile::tempdir;
use url::Url;

struct LspHarness {
    child: Child,
    messages: mpsc::Receiver<Value>,
    notifications: Vec<Value>,
    next_id: i64,
}

impl LspHarness {
    fn spawn(args: &[&str], cwd: &Path) -> Self {
        Self::spawn_env(args, cwd, &[])
    }

    fn spawn_env(args: &[&str], cwd: &Path, envs: &[(&str, &str)]) -> Self {
        let bin = env!("CARGO_BIN_EXE_blood-lsp");
        let mut command = Command::new(bin);
        command
            .args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (key, value) in envs {
            command.env(key, value);
        }
        let mut child = command.spawn().expect("spawn blood-lsp");
        let stdout = child.stdout.take().expect("stdout");
        let (tx, messages) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            loop {
                let mut content_len = 0usize;
                let mut line = String::new();
                loop {
                    line.clear();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => return,
                        Ok(_) => {}
                    }
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = trimmed.split_once(':') {
                        if k.trim().eq_ignore_ascii_case("Content-Length") {
                            content_len = v.trim().parse().unwrap_or(0);
                        }
                    }
                }
                let mut buf = vec![0u8; content_len];
                if reader.read_exact(&mut buf).is_err() {
                    return;
                }
                let Ok(msg) = serde_json::from_slice::<Value>(&buf) else {
                    return;
                };
                if tx.send(msg).is_err() {
                    return;
                }
            }
        });
        Self {
            child,
            messages,
            notifications: Vec::new(),
            next_id: 1,
        }
    }

    fn send(&mut self, msg: &Value) {
        let body = serde_json::to_vec(msg).unwrap();
        let stdin = self.child.stdin.as_mut().unwrap();
        write!(stdin, "Content-Length: {}\r\n\r\n", body.len()).unwrap();
        stdin.write_all(&body).unwrap();
        stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        self.request_inner(method, Some(params))
    }

    fn request_no_params(&mut self, method: &str) -> Value {
        self.request_inner(method, None)
    }

    fn request_inner(&mut self, method: &str, params: Option<Value>) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let mut msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
        });
        if let Some(params) = params {
            msg["params"] = params;
        }
        self.send(&msg);
        loop {
            let msg = self.recv();
            if msg.get("method").is_some() && msg.get("id").is_some() {
                // Server-to-client request: answer like a minimal editor.
                let result = if msg["method"] == "workspace/configuration" {
                    let count = msg
                        .pointer("/params/items")
                        .and_then(Value::as_array)
                        .map_or(0, Vec::len);
                    Value::Array(vec![Value::Null; count])
                } else {
                    Value::Null
                };
                self.send(&json!({
                    "jsonrpc": "2.0",
                    "id": msg["id"].clone(),
                    "result": result,
                }));
                continue;
            }
            if msg.get("id").and_then(Value::as_i64) == Some(id) {
                return msg;
            }
            self.notifications.push(msg);
        }
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(&json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }));
    }

    fn notify_no_params(&mut self, method: &str) {
        self.send(&json!({
            "jsonrpc": "2.0",
            "method": method,
        }));
    }

    fn recv(&mut self) -> Value {
        self.messages
            .recv_timeout(Duration::from_secs(10))
            .expect("timed out waiting for blood-lsp message")
    }

    fn shutdown(mut self) {
        let _ = self.request_no_params("shutdown");
        self.notify_no_params("exit");
        drop(self.child.stdin.take());
        for _ in 0..50 {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => std::thread::sleep(Duration::from_millis(100)),
                Err(_) => return,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        panic!("blood-lsp did not exit after shutdown/exit");
    }
}

#[test]
fn standalone_lsp_full_feature_suite() {
    let dir = tempdir().unwrap();
    let file_path = dir.path().join("demo.blood");
    let src = r#"namespace demo

/// A 2D vector.
@derive(Copy, Eq)
pub struct Vec2 {
    pub x: i64,
    pub y: i64,
}

/// Add two vectors.
pub fn add(a: Vec2, b: Vec2) -> Vec2 {
    Vec2 { x: a.x + b.x, y: a.y + b.y }
}

pub fn main() needs { std.sys.Stdio } fails { std.sys.IoError } {
    let origin = Vec2 { x: 0, y: 0 }
    let delta = Vec2 { x: 3, y: 4 }
    let sum = add(origin, delta)
    std.sys.Stdio.write_out("ok\n")?
}

test "adds vectors" {
    let mut bad = 1
    let len = "abc".len
    assert add(Vec2 { x: 1, y: 2 }, Vec2 { x: 3, y: 4 }).x == 4
}
"#;
    std::fs::write(&file_path, src).unwrap();
    let root_uri = Url::from_file_path(dir.path()).unwrap().to_string();
    let file_uri = Url::from_file_path(&file_path).unwrap().to_string();

    let mut lsp = LspHarness::spawn(&["--no-upstream"], dir.path());

    // 1. Initialize & check advertised capabilities
    let init = lsp.request(
        "initialize",
        json!({
            "processId": null,
            "rootUri": root_uri,
            "capabilities": {}
        }),
    );
    let caps = &init["result"]["capabilities"];
    assert_eq!(caps["hoverProvider"], json!(true));
    assert_eq!(caps["definitionProvider"], json!(true));
    assert_eq!(caps["referencesProvider"], json!(true));
    assert_eq!(caps["documentHighlightProvider"], json!(true));
    assert_eq!(caps["inlayHintProvider"], json!(true));
    assert!(caps["completionProvider"].is_object());
    assert!(caps["signatureHelpProvider"].is_object());
    assert!(caps["semanticTokensProvider"].is_object());
    assert!(caps["codeLensProvider"].is_object());
    assert!(caps["renameProvider"].is_object());
    assert!(caps["codeActionProvider"].is_object());

    lsp.notify("initialized", json!({}));
    lsp.notify(
        "textDocument/didOpen",
        json!({
            "textDocument": {
                "uri": file_uri,
                "languageId": "blood",
                "version": 1,
                "text": src
            }
        }),
    );

    // 2. Document symbols
    let syms = lsp.request(
        "textDocument/documentSymbol",
        json!({ "textDocument": { "uri": file_uri } }),
    );
    let sym_names: Vec<&str> = syms["result"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["name"].as_str().unwrap())
        .collect();
    assert!(sym_names.contains(&"Vec2"));
    assert!(sym_names.contains(&"add"));
    assert!(sym_names.contains(&"main"));
    assert!(sym_names.contains(&"adds vectors"));

    // 3. Hover on `add` call site (line 17: `    let sum = add(origin, delta)`)
    let hover = lsp.request(
        "textDocument/hover",
        json!({
            "textDocument": { "uri": file_uri },
            "position": { "line": 17, "character": 15 }
        }),
    );
    let hover_md = hover["result"]["contents"]["value"].as_str().unwrap();
    assert!(hover_md.contains("pub fn add(a: Vec2, b: Vec2) -> Vec2"));
    assert!(hover_md.contains("Add two vectors."));

    // 4. Go to definition on `add` call site
    let def = lsp.request(
        "textDocument/definition",
        json!({
            "textDocument": { "uri": file_uri },
            "position": { "line": 17, "character": 15 }
        }),
    );
    assert_eq!(def["result"]["range"]["start"]["line"], json!(10));

    // 5. Find references for `add`
    let refs = lsp.request(
        "textDocument/references",
        json!({
            "textDocument": { "uri": file_uri },
            "position": { "line": 10, "character": 8 },
            "context": { "includeDeclaration": true }
        }),
    );
    assert!(refs["result"].as_array().unwrap().len() >= 3);

    // 6. Signature help inside `add(origin, `
    let sig = lsp.request(
        "textDocument/signatureHelp",
        json!({
            "textDocument": { "uri": file_uri },
            "position": { "line": 17, "character": 26 }
        }),
    );
    assert_eq!(sig["result"]["activeParameter"], json!(1));
    assert!(sig["result"]["signatures"][0]["label"]
        .as_str()
        .unwrap()
        .contains("add"));

    // 7. Code actions: `let mut bad = 1` (line 22) and `.len` (line 23)
    let actions = lsp.request(
        "textDocument/codeAction",
        json!({
            "textDocument": { "uri": file_uri },
            "range": {
                "start": { "line": 22, "character": 0 },
                "end": { "line": 23, "character": 25 }
            },
            "context": { "diagnostics": [] }
        }),
    );
    let titles: Vec<&str> = actions["result"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["title"].as_str().unwrap())
        .collect();
    assert!(titles.iter().any(|t| t.contains("redundant `mut`")));
    assert!(titles.iter().any(|t| t.contains(".len()")));

    // 8. Inlay hints (`let origin: Vec2`, `let sum: Vec2`, parameter hints)
    let hints = lsp.request(
        "textDocument/inlayHint",
        json!({
            "textDocument": { "uri": file_uri },
            "range": {
                "start": { "line": 0, "character": 0 },
                "end": { "line": 26, "character": 0 }
            }
        }),
    );
    let hint_labels: Vec<&str> = hints["result"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["label"].as_str().unwrap())
        .collect();
    assert!(hint_labels.contains(&": Vec2"));
    assert!(hint_labels.contains(&"a: "));
    assert!(hint_labels.contains(&"b: "));

    // 9. CodeLenses for `main` and `test "adds vectors"`
    let lenses = lsp.request(
        "textDocument/codeLens",
        json!({ "textDocument": { "uri": file_uri } }),
    );
    let lens_titles: Vec<&str> = lenses["result"]
        .as_array()
        .unwrap()
        .iter()
        .map(|l| l["command"]["title"].as_str().unwrap())
        .collect();
    assert!(lens_titles
        .iter()
        .any(|t| t.contains("Run Test \"adds vectors\"")));
    assert!(lens_titles.iter().any(|t| t == &"▶ Run"));

    // 10. Semantic tokens
    let sem = lsp.request(
        "textDocument/semanticTokens/full",
        json!({ "textDocument": { "uri": file_uri } }),
    );
    assert!(!sem["result"]["data"].as_array().unwrap().is_empty());

    // 11. Prepare rename & rename `Vec2` -> `Point2D`
    let prep = lsp.request(
        "textDocument/prepareRename",
        json!({
            "textDocument": { "uri": file_uri },
            "position": { "line": 4, "character": 12 }
        }),
    );
    assert_eq!(prep["result"]["placeholder"], json!("Vec2"));

    let ren = lsp.request(
        "textDocument/rename",
        json!({
            "textDocument": { "uri": file_uri },
            "position": { "line": 4, "character": 12 },
            "newName": "Point2D"
        }),
    );
    assert!(
        ren["result"]["changes"][&file_uri]
            .as_array()
            .unwrap()
            .len()
            >= 6
    );

    lsp.shutdown();
}

#[test]
fn hybrid_mode_with_real_blood_compiler_when_available() {
    let has_blood = Command::new("blood")
        .arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if !has_blood {
        return;
    }

    let dir = tempdir().unwrap();
    let src = "namespace demo\n\npub fn greet() -> str { \"hi\" }\n\npub fn main() needs { std.sys.Stdio } fails { std.sys.IoError } {\n    std.sys.Stdio.write_out(greet())?\n}\n";
    std::fs::write(dir.path().join("main.blood"), src).unwrap();
    let root_uri = Url::from_file_path(dir.path()).unwrap().to_string();
    let file_uri = Url::from_file_path(dir.path().join("main.blood"))
        .unwrap()
        .to_string();

    let mut lsp = LspHarness::spawn(&[], dir.path());
    let init = lsp.request(
        "initialize",
        json!({
            "processId": null,
            "rootUri": root_uri,
            "capabilities": {}
        }),
    );
    let ver = init["result"]["serverInfo"]["version"].as_str().unwrap();
    assert!(
        ver.contains("blood "),
        "expected hybrid upstream version, got: {ver}"
    );

    lsp.notify("initialized", json!({}));
    lsp.notify(
        "textDocument/didOpen",
        json!({
            "textDocument": {
                "uri": file_uri,
                "languageId": "blood",
                "version": 1,
                "text": src
            }
        }),
    );

    // Compiler-backed hover on `greet`
    let hover = lsp.request(
        "textDocument/hover",
        json!({
            "textDocument": { "uri": file_uri },
            "position": { "line": 2, "character": 8 }
        }),
    );
    assert!(hover["result"]["contents"]["value"]
        .as_str()
        .unwrap()
        .contains("pub fn greet() -> str"));

    // Hybrid fallback hover on Blood keyword `needs` (line 6)
    let kw_hover = lsp.request(
        "textDocument/hover",
        json!({
            "textDocument": { "uri": file_uri },
            "position": { "line": 4, "character": 15 }
        }),
    );
    assert!(kw_hover["result"]["contents"]["value"]
        .as_str()
        .unwrap()
        .contains("effect services"));

    lsp.shutdown();
}

impl Drop for LspHarness {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn write_fake_blood(dir: &Path) -> String {
    let path = dir.join("fake-blood");
    std::fs::write(
        &path,
        r#"#!/usr/bin/env python3
import json
import os
import sys

mode = os.environ.get("FAKE_BLOOD_MODE", "config")

if "check" in sys.argv:
    print(json.dumps({
        "ok": False,
        "diagnostics": [
            "[check] rejected type_mismatch: expected `bool`, found `u64` (demo.other) at other.blood:3:32 (expr 0)"
        ],
    }))
    sys.exit(1)

def send(msg):
    body = json.dumps(msg).encode()
    sys.stdout.buffer.write(b"Content-Length: %d\r\n\r\n" % len(body) + body)
    sys.stdout.buffer.flush()

def recv():
    length = None
    while True:
        line = sys.stdin.buffer.readline()
        if not line:
            return None
        line = line.strip()
        if not line:
            break
        if line.lower().startswith(b"content-length:"):
            length = int(line.split(b":", 1)[1])
    return json.loads(sys.stdin.buffer.read(length))

while True:
    msg = recv()
    if msg is None:
        break
    method = msg.get("method")
    msg_id = msg.get("id")
    if method == "initialize":
        if mode == "error":
            send({"jsonrpc": "2.0", "id": msg_id, "error": {"code": -32603, "message": "nope"}})
        elif mode == "huge":
            sys.stdout.buffer.write(b"Content-Length: 999999999999\r\n\r\n")
            sys.stdout.buffer.flush()
            break
        else:
            if mode == "config":
                send({
                    "jsonrpc": "2.0",
                    "id": "cfg-1",
                    "method": "workspace/configuration",
                    "params": {"items": [{"section": "blood"}]},
                })
                answer = recv()
                assert answer.get("id") == "cfg-1", answer
                assert answer.get("result") == [None], answer
            send({
                "jsonrpc": "2.0",
                "id": msg_id,
                "result": {
                    "capabilities": {},
                    "serverInfo": {"name": "fake-blood", "version": "9.9.9"},
                },
            })
    elif method == "textDocument/didOpen" and mode == "crash":
        uri = msg["params"]["textDocument"]["uri"]
        send({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {"uri": uri, "diagnostics": []},
        })
        sys.exit(3)
    elif method == "shutdown":
        assert "params" not in msg, msg
        send({"jsonrpc": "2.0", "id": msg_id, "result": None})
    elif method == "exit":
        assert "params" not in msg, msg
        break
    elif msg_id is not None:
        send({"jsonrpc": "2.0", "id": msg_id, "result": None})
"#,
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    path.to_string_lossy().into_owned()
}

fn fake_upstream_initialize(mode: &str) -> (tempfile::TempDir, LspHarness, Value, String) {
    let dir = tempdir().unwrap();
    let fake = write_fake_blood(dir.path());
    let file_path = dir.path().join("main.blood");
    let src = "namespace demo\n\npub fn greet() -> str { \"hi\" }\n";
    std::fs::write(&file_path, src).unwrap();
    let root_uri = Url::from_file_path(dir.path()).unwrap().to_string();
    let file_uri = Url::from_file_path(&file_path).unwrap().to_string();
    let mut lsp = LspHarness::spawn_env(
        &["--blood-bin", &fake],
        dir.path(),
        &[("FAKE_BLOOD_MODE", mode)],
    );
    let init = lsp.request(
        "initialize",
        json!({
            "processId": null,
            "rootUri": root_uri,
            "capabilities": {}
        }),
    );
    lsp.notify("initialized", json!({}));
    lsp.notify(
        "textDocument/didOpen",
        json!({
            "textDocument": {
                "uri": file_uri,
                "languageId": "blood",
                "version": 1,
                "text": src
            }
        }),
    );
    (dir, lsp, init, file_uri)
}

#[test]
fn fake_upstream_server_requests_and_initialize_errors() {
    let (_dir, lsp, init, _file_uri) = fake_upstream_initialize("config");
    assert!(
        init["result"]["serverInfo"]["version"]
            .as_str()
            .unwrap()
            .contains("blood 9.9.9"),
        "configuration request from upstream must be answered: {init}"
    );
    lsp.shutdown();

    for mode in ["error", "huge"] {
        let (_dir, lsp, init, _file_uri) = fake_upstream_initialize(mode);
        assert!(
            init["result"]["serverInfo"]["version"]
                .as_str()
                .unwrap()
                .contains("standalone"),
            "{mode} upstream must degrade to standalone: {init}"
        );
        lsp.shutdown();
    }
}

#[test]
fn fake_upstream_crash_falls_back_without_hanging() {
    let (_dir, mut lsp, init, file_uri) = fake_upstream_initialize("crash");
    assert!(init["result"]["serverInfo"]["version"]
        .as_str()
        .unwrap()
        .contains("blood 9.9.9"));
    // Give the reader a moment to observe EOF, then hover must use the local
    // fallback instead of waiting for a dead upstream timeout.
    std::thread::sleep(Duration::from_millis(200));
    let hover = lsp.request(
        "textDocument/hover",
        json!({
            "textDocument": { "uri": file_uri },
            "position": { "line": 2, "character": 8 }
        }),
    );
    assert!(
        hover["result"]["contents"]["value"]
            .as_str()
            .unwrap()
            .contains("pub fn greet() -> str"),
        "local hover fallback after upstream crash: {hover}"
    );
    lsp.shutdown();
}

#[test]
fn repo_diagnostics_publish_for_closed_files() {
    let dir = tempdir().unwrap();
    let fake = write_fake_blood(dir.path());
    std::fs::write(
        dir.path().join("package.blood"),
        "Package { name: \"demo\" }\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("main.blood"),
        "namespace demo\n\npub fn main() {}\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("other.blood"),
        "namespace demo.other\n\npub fn broken() -> bool { 42 }\n",
    )
    .unwrap();
    let root_uri = Url::from_file_path(dir.path()).unwrap().to_string();
    let other_uri = Url::from_file_path(dir.path().join("other.blood"))
        .unwrap()
        .to_string();
    let mut lsp = LspHarness::spawn_env(
        &["--blood-bin", &fake],
        dir.path(),
        &[("FAKE_BLOOD_MODE", "config")],
    );
    let _init = lsp.request(
        "initialize",
        json!({
            "processId": null,
            "rootUri": root_uri,
            "capabilities": {}
        }),
    );
    lsp.notify("initialized", json!({}));
    // The debounced repo check publishes diagnostics for the closed file.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        assert!(
            std::time::Instant::now() < deadline,
            "repo diagnostics timed out"
        );
        let msg = lsp.recv();
        if msg["method"] == "textDocument/publishDiagnostics" && msg["params"]["uri"] == other_uri {
            let diagnostics = msg["params"]["diagnostics"].as_array().unwrap();
            assert_eq!(diagnostics.len(), 1);
            assert_eq!(diagnostics[0]["code"], json!("type_mismatch"));
            assert_eq!(diagnostics[0]["range"]["start"]["line"], json!(2));
            break;
        }
    }
    lsp.shutdown();
}

#[test]
fn locked_dependencies_complete_but_do_not_rename() {
    let dir = tempdir().unwrap();
    let app = dir.path().join("app");
    let cache = dir.path().join("cache");
    let hash = "b".repeat(64);
    let dep = cache.join(&hash);
    std::fs::create_dir_all(&app).unwrap();
    std::fs::create_dir_all(&dep).unwrap();
    std::fs::write(
        app.join("package.blood"),
        "Package { name: \"app\" deps: [Dep { name: \"csv\", source: .Blood }] }\n",
    )
    .unwrap();
    std::fs::write(
        app.join("package.lock"),
        format!(
            "Lock {{ deps: [LockedDep {{ name: \"csv\" hash: \"blake3:{hash}\" path: \"pkg/csv\" }}] }}\n"
        ),
    )
    .unwrap();
    std::fs::write(dep.join("package.blood"), "Package { name: \"csv\" }\n").unwrap();
    std::fs::write(
        dep.join("csv.blood"),
        "namespace csv\n\npub struct Options { pub strict: bool }\npub fn Options.rfc4180() -> Options { Options { strict: true } }\npub fn count_rows(data: [u8], opts: Options) -> u64 { data.len() }\npriv fn hidden() -> u64 { 1 }\n",
    )
    .unwrap();
    std::fs::write(
        dep.join("csv_tests.blood"),
        "namespace csv\n\npub fn test_only() -> u64 { 2 }\n",
    )
    .unwrap();

    let src = "namespace app\n\npub fn main() -> u64 {\n    csv.count_rows([], csv.Options.rfc4180())\n}\n";
    let file_path = app.join("main.blood");
    std::fs::write(&file_path, src).unwrap();
    let root_uri = Url::from_file_path(&app).unwrap().to_string();
    let file_uri = Url::from_file_path(&file_path).unwrap().to_string();
    let cache_text = cache.to_string_lossy().into_owned();
    let mut lsp = LspHarness::spawn_env(
        &["--no-upstream"],
        &app,
        &[("BLOOD_PKG_CACHE", &cache_text)],
    );
    let _init = lsp.request(
        "initialize",
        json!({
            "processId": null,
            "rootUri": root_uri,
            "capabilities": {}
        }),
    );
    lsp.notify("initialized", json!({}));
    lsp.notify(
        "textDocument/didOpen",
        json!({
            "textDocument": {
                "uri": file_uri,
                "languageId": "blood",
                "version": 1,
                "text": src
            }
        }),
    );

    let completion = lsp.request(
        "textDocument/completion",
        json!({
            "textDocument": { "uri": file_uri },
            "position": { "line": 3, "character": 8 }
        }),
    );
    let labels: Vec<&str> = completion["result"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|item| item["label"].as_str())
        .collect();
    assert!(
        labels.contains(&"count_rows"),
        "dependency completion: {labels:?}"
    );
    assert!(
        labels.contains(&"Options"),
        "dependency completion: {labels:?}"
    );
    assert!(
        !labels.contains(&"hidden"),
        "private dependency item leaked: {labels:?}"
    );
    assert!(
        !labels.contains(&"test_only"),
        "dependency test item leaked: {labels:?}"
    );

    let definition = lsp.request(
        "textDocument/definition",
        json!({
            "textDocument": { "uri": file_uri },
            "position": { "line": 3, "character": 8 }
        }),
    );
    assert!(
        definition["result"]["uri"]
            .as_str()
            .unwrap()
            .contains(&hash),
        "definition should land in package cache: {definition}"
    );

    let rename = lsp.request(
        "textDocument/rename",
        json!({
            "textDocument": { "uri": file_uri },
            "position": { "line": 3, "character": 8 },
            "newName": "count_records"
        }),
    );
    assert!(
        rename["result"].is_null(),
        "dependency rename must be refused: {rename}"
    );

    lsp.shutdown();
}
