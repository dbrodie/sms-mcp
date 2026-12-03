//! The real binary, offline: `serve` over stdio on an empty state directory answers the MCP
//! handshake and every tool says what to do instead of hanging. The engine is never started (no
//! stored sign-in), so nothing contacts Microsoft.

use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

struct Child {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    rx: std::sync::mpsc::Receiver<Value>,
}

impl Child {
    fn spawn(extra: &[&str]) -> (Self, tempfile::TempDir) {
        let t = tempfile::tempdir().unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_sms-mcp"))
            .arg("--state-dir")
            .arg(t.path().join("state"))
            .arg("--data-dir")
            .arg(t.path().join("data"))
            .arg("serve")
            .args(extra)
            .env_remove("SMS_MCP_ALLOW_SEND")
            .env_remove("SMS_MCP_HTTP")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { return };
                if let Ok(v) = serde_json::from_str::<Value>(&line) {
                    let _ = tx.send(v);
                }
            }
        });
        (Self { child, stdin, rx }, t)
    }

    fn send(&mut self, v: Value) {
        writeln!(self.stdin, "{v}").unwrap();
        self.stdin.flush().unwrap();
    }

    fn response(&self, id: i64) -> Value {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            let v = self
                .rx
                .recv_timeout(left)
                .unwrap_or_else(|_| panic!("no response to id {id}"));
            if v["id"] == json!(id) {
                return v;
            }
        }
    }

    fn call(&mut self, id: i64, name: &str, args: Value) -> Value {
        self.send(json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":args}}));
        self.response(id)["result"].clone()
    }

    fn handshake(&mut self) -> Value {
        self.send(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}));
        let init = self.response(1);
        self.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        init
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn text(result: &Value) -> String {
    result["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
        .to_string()
}

#[test]
fn serve_stdio_handshake_tools_and_not_signed_in_errors() {
    let (mut c, _dir) = Child::spawn(&[]);
    let init = c.handshake();
    assert_eq!(init["result"]["serverInfo"]["name"], "sms-mcp");
    assert!(init["result"]["capabilities"]["tools"].is_object());

    c.send(json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}));
    let list = c.response(2);
    let mut names: Vec<String> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    names.sort();
    assert_eq!(
        names,
        [
            "get_messages",
            "get_status",
            "list_conversations",
            "mark_read",
            "send_sms"
        ]
    );

    let started = Instant::now();
    for (id, name, args) in [
        (3, "list_conversations", json!({})),
        (4, "get_messages", json!({"thread_id": 1})),
        (5, "mark_read", json!({"thread_id": 1})),
    ] {
        let r = c.call(id, name, args);
        assert_eq!(r["isError"], true, "{name}");
        assert!(text(&r).contains("sms-mcp login"), "{name}: {}", text(&r));
    }
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "tools answer at once, they do not wait for a phone"
    );

    let r = c.call(6, "send_sms", json!({"thread_id": 1, "text": "hi"}));
    assert_eq!(r["isError"], true);
    assert!(text(&r).contains("sending is disabled"), "{}", text(&r));

    let r = c.call(7, "get_status", json!({}));
    assert_eq!(r["isError"], false);
    let status: Value = serde_json::from_str(&text(&r)).unwrap();
    assert_eq!(status["link"], "not_signed_in");
    assert_eq!(status["send_enabled"], false);
}

#[test]
fn allow_send_still_refuses_without_sign_in() {
    let (mut c, _dir) = Child::spawn(&["--allow-send"]);
    c.handshake();
    let r = c.call(
        2,
        "send_sms",
        json!({"recipients": ["+15550100"], "text": "hi"}),
    );
    assert_eq!(r["isError"], true);
    assert!(text(&r).contains("not signed in"), "{}", text(&r));
    let r = c.call(3, "get_status", json!({}));
    let status: Value = serde_json::from_str(&text(&r)).unwrap();
    assert_eq!(status["send_enabled"], true);
}
