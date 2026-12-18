//! End-to-end hub links: a real `agl hub` and a real daemon in their own
//! homes, linked over WebSocket and over HTTP long polling. A browser-side
//! client pairs the machine, drives a scripted agent through the hub, and
//! revokes the machine. Needs python3.

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio_tungstenite::tungstenite::Message;

const BIN: &str = env!("CARGO_BIN_EXE_agl");
const ADMIN: &str = "test-admin-token";
const MACHINE_ID: &str = "11111111-2222-3333-4444-555555555555";

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn temp_home(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("agl-link-{tag}-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn agl(home: &Path) -> Command {
    let mut c = Command::new(BIN);
    c.env("AGL_HOME", home).env("AGL_NO_LOGIN_SHELL", "1").env("MOCK_STATE_DIR", home).env_remove("HTTPS_PROXY").env_remove("HTTP_PROXY").env_remove("ALL_PROXY");
    c
}

/// Kills the hub and stops the daemon however the test ends.
struct Procs {
    hub: Child,
    machine_home: PathBuf,
}

impl Drop for Procs {
    fn drop(&mut self) {
        let _ = self.hub.kill();
        let _ = agl(&self.machine_home).arg("stop").stdout(Stdio::null()).stderr(Stdio::null()).status();
    }
}

type Ui = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// The hub's browser socket.
struct Browser {
    ws: Ui,
    next: u64,
    /// Events seen while waiting for something else.
    events: Vec<Value>,
}

impl Browser {
    async fn recv(&mut self) -> Value {
        let msg = tokio::time::timeout(Duration::from_secs(20), self.ws.next()).await.expect("hub went quiet").expect("hub closed").unwrap();
        let Message::Text(t) = msg else { return Value::Null };
        serde_json::from_str(&t).unwrap()
    }

    async fn call(&mut self, machine_id: Option<&str>, method: &str, params: Value) -> Value {
        self.next += 1;
        let id = self.next.to_string();
        let mut req = json!({"type": "request", "id": id, "method": method, "params": params});
        if let Some(m) = machine_id {
            req["machine_id"] = json!(m);
        }
        self.ws.send(Message::Text(req.to_string().into())).await.unwrap();
        loop {
            let v = self.recv().await;
            if v["type"] == "event" {
                self.events.push(v);
            } else if v["type"] == "response" && v["id"] == id.as_str() {
                assert!(v["error"].is_null(), "{method}: {}", v["error"]);
                return v["result"].clone();
            }
        }
    }

    /// Like `call`, for a request the machine must refuse: its error.
    async fn call_err(&mut self, machine_id: Option<&str>, method: &str, params: Value) -> String {
        self.next += 1;
        let id = self.next.to_string();
        let mut req = json!({"type": "request", "id": id, "method": method, "params": params});
        if let Some(m) = machine_id {
            req["machine_id"] = json!(m);
        }
        self.ws.send(Message::Text(req.to_string().into())).await.unwrap();
        loop {
            let v = self.recv().await;
            if v["type"] == "event" {
                self.events.push(v);
            } else if v["type"] == "response" && v["id"] == id.as_str() {
                assert!(!v["error"].is_null(), "{method} was not refused: {}", v["result"]);
                return v["error"].as_str().unwrap_or_default().to_string();
            }
        }
    }

    /// Like `call`, but a request the link lost or refused while it
    /// relinked is sent again (for up to about a minute).
    async fn call_retrying(&mut self, machine_id: Option<&str>, method: &str, params: Value) -> Value {
        for _ in 0..40 {
            self.next += 1;
            let id = self.next.to_string();
            let mut req = json!({"type": "request", "id": id, "method": method, "params": params});
            if let Some(m) = machine_id {
                req["machine_id"] = json!(m);
            }
            self.ws.send(Message::Text(req.to_string().into())).await.unwrap();
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while let Ok(Some(Ok(Message::Text(t)))) = tokio::time::timeout_at(deadline, self.ws.next()).await {
                let v: Value = serde_json::from_str(&t).unwrap();
                if v["type"] == "event" {
                    self.events.push(v);
                } else if v["type"] == "response" && v["id"] == id.as_str() && v["error"].is_null() {
                    return v["result"].clone();
                } else if v["type"] == "response" && v["id"] == id.as_str() {
                    // The machine is offline for a moment.
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    break;
                }
            }
        }
        panic!("{method}: no answer while the link relinked");
    }

    /// Wait until the machine list shows ours online, or (`online: false`)
    /// offline or gone, as after a revoke.
    async fn machine_online(&mut self, online: bool) -> Value {
        loop {
            let v = self.recv().await;
            if v["type"] == "event" {
                self.events.push(v);
                continue;
            }
            if v["type"] != "machines" {
                continue;
            }
            match v["machines"].as_array().unwrap().iter().find(|m| m["machine_id"] == MACHINE_ID) {
                Some(m) if m["online"] == online => return m.clone(),
                None if !online => return Value::Null,
                _ => {}
            }
        }
    }

    /// Events of `session_id` until its turn ends.
    async fn turn_events(&mut self, session_id: &str) -> Vec<Value> {
        let mut out: Vec<Value> = std::mem::take(&mut self.events).into_iter().filter(|e| e["session_id"] == session_id).collect();
        while !out.iter().any(|e| e["event"]["kind"] == "turn_ended") {
            let v = self.recv().await;
            if v["type"] == "event" && v["session_id"] == session_id {
                out.push(v);
            }
        }
        out
    }
}

/// A real hub and a real daemon in their own homes, with the scripted `mock`
/// agent, paired over `transport` at the link's `access`.
async fn linked(transport: &str, max_body: Option<usize>, access: &str) -> (Procs, Browser, String, PathBuf) {
    let hub_home = temp_home("hub");
    let machine_home = temp_home("machine");
    let fixture = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/mock_acp.py");
    std::fs::write(
        machine_home.join("config.json"),
        json!({
            "port": free_port(),
            "machine_id": MACHINE_ID,
            "custom_agents": [{"id": "mock", "command": fixture, "protocol": "acp"}],
        })
        .to_string(),
    )
    .unwrap();

    let port = free_port();
    let mut hub = agl(&hub_home);
    hub.args(["hub", "--listen", &format!("127.0.0.1:{port}"), "--token", ADMIN, "--release-url", ""]);
    if let Some(n) = max_body {
        hub.args(["--max-body", &n.to_string()]);
    }
    let hub = hub
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let procs = Procs { hub, machine_home: machine_home.clone() };
    let ui_url = format!("ws://127.0.0.1:{port}/ws/ui?token={ADMIN}");
    let mut ws = None;
    for _ in 0..100 {
        if let Ok((s, _)) = tokio_tungstenite::connect_async(ui_url.as_str()).await {
            ws = Some(s);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let mut ui = Browser { ws: ws.expect("hub did not start"), next: 0, events: vec![] };

    // Pair with a one-time code.
    let code = ui.call(None, "pairing.create", json!({})).await["code"].as_str().unwrap().to_string();
    let out = agl(&machine_home)
        .args(["connect", &format!("http://127.0.0.1:{port}"), "--code", &code, "--transport", transport, "--access", access])
        .output()
        .unwrap();
    assert!(out.status.success(), "connect: {}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let machine = ui.machine_online(true).await;
    assert_eq!(machine["transport"], transport);
    (procs, ui, ui_url, machine_home)
}

async fn linked_machine_runs_a_turn(transport: &str, max_body: Option<usize>) {
    let (_procs, mut ui, ui_url, machine_home) = linked(transport, max_body, "full").await;

    // Built-in tools use the same two transports and need no agent session.
    let tools = ui.call(Some(MACHINE_ID), "tools.list", json!({})).await;
    // The four file and command tools; computer use is off until the
    // person turns it on for this link.
    assert_eq!(tools.as_array().unwrap().len(), 4);
    let out = agl(&machine_home).args(["computer-use", "on"]).output().unwrap();
    assert!(out.status.success(), "computer-use on: {}", String::from_utf8_lossy(&out.stderr));
    let mut listed = 0;
    for _ in 0..50 {
        // The daemon relinks this hub to send a new `hello`.
        listed = ui.call_retrying(Some(MACHINE_ID), "tools.list", json!({})).await.as_array().map_or(0, Vec::len);
        if listed == if cfg!(target_os = "macos") { 15 } else { 4 } {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    assert_eq!(listed, if cfg!(target_os = "macos") { 15 } else { 4 });
    let tool_file = machine_home.join("tools.txt");
    ui.call(Some(MACHINE_ID), "tools.call", json!({"name":"write","arguments":{"path":tool_file,"content":"hello tools"}})).await;
    ui.call(Some(MACHINE_ID), "tools.call", json!({"name":"edit","arguments":{"path":tool_file,"old_text":"hello","new_text":"你好"}})).await;
    let read = ui.call(Some(MACHINE_ID), "tools.call", json!({"name":"read","arguments":{"path":tool_file}})).await;
    assert_eq!(read["content"], "你好 tools");
    let started = ui.call(Some(MACHINE_ID), "tools.call", json!({"name":"exec","arguments":{"command":"printf cloud-tools","execution_id":"hub-tool-call","wait_ms":0}})).await;
    let id = started["execution_id"].as_str().unwrap();
    // A new browser socket can continue a command by ID without a subscription.
    ui.ws.close(None).await.unwrap();
    let (ws, _) = tokio_tungstenite::connect_async(ui_url.as_str()).await.unwrap();
    ui = Browser { ws, next: 0, events: vec![] };
    let mut output = started["stdout"].as_str().unwrap().to_string();
    let mut cursor = started["stdout_offset"].clone();
    let mut result = started.clone();
    while result["status"] != "completed" || result["has_more"] == true {
        result = ui.call(Some(MACHINE_ID), "exec.read", json!({"execution_id":id,"stdout_offset":cursor,"wait_ms":1000})).await;
        output.push_str(result["stdout"].as_str().unwrap());
        cursor = result["stdout_offset"].clone();
    }
    assert_eq!(output, "cloud-tools");
    assert_eq!(result["exit_code"], 0);

    // Requests reach the machine and come back.
    let agents = ui.call(Some(MACHINE_ID), "agents.list", json!({})).await;
    assert!(agents.as_array().unwrap().iter().any(|a| a["id"] == "mock" && a["available"] == true), "{agents}");

    // A turn streams its events through the hub, in order and without repeats.
    let meta = ui.call(Some(MACHINE_ID), "session.create", json!({"agent": "mock", "cwd": std::env::temp_dir()})).await;
    let sid = meta["id"].as_str().unwrap().to_string();
    ui.call(Some(MACHINE_ID), "session.prompt", json!({"session_id": sid, "text": "hello"})).await;
    let events = ui.turn_events(&sid).await;
    let seqs: Vec<u64> = events.iter().map(|e| e["seq"].as_u64().unwrap()).collect();
    assert!(seqs.windows(2).all(|w| w[0] < w[1]), "seq out of order or repeated: {seqs:?}");
    let text: String = events.iter().filter(|e| e["event"]["kind"] == "text_delta").map(|e| e["event"]["text"].as_str().unwrap()).collect();
    assert!(!text.is_empty(), "no text: {events:?}");
    let ended = events.iter().find(|e| e["event"]["kind"] == "turn_ended").unwrap();
    assert_eq!(ended["event"]["outcome"], "completed", "{ended}");

    // Files and commands on the machine; over a small body limit the file
    // comes back in parts.
    // Outside agl's home: hubs never reach that (its config holds the links' tokens).
    let dir = temp_home("files");
    let content = "0123456789abcdef".repeat(2500);
    let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &content);
    let path = dir.join("big.txt").display().to_string();
    let wrote = ui.call(Some(MACHINE_ID), "fs.write", json!({"path": path, "content_base64": b64})).await;
    assert_eq!(wrote["size"], content.len());
    let read = ui.call(Some(MACHINE_ID), "fs.read", json!({"path": path})).await;
    assert_eq!(read["content_base64"], b64);
    let ran = ui.call(Some(MACHINE_ID), "exec", json!({"argv": ["wc", "-c", "big.txt"], "cwd": dir.display().to_string()})).await;
    assert_eq!(ran["exit_code"], 0);
    assert!(ran["stdout"].as_str().unwrap().contains(&content.len().to_string()), "{ran}");

    // Revoked: the machine goes offline and stops retrying.
    ui.call(None, "machines.revoke", json!({"machine_id": MACHINE_ID})).await;
    ui.machine_online(false).await;
    let mut status = String::new();
    for _ in 0..100 {
        let out = agl(&machine_home).arg("status").output().unwrap();
        status = String::from_utf8_lossy(&out.stdout).to_string();
        if status.contains("unauthorized") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(status.contains("unauthorized: this machine was revoked"), "{status}");
}

#[tokio::test]
async fn websocket_link() {
    linked_machine_runs_a_turn("ws", None).await;
}

#[tokio::test]
async fn http_link() {
    linked_machine_runs_a_turn("http", None).await;
}

/// Behind a WAF that refuses bodies over 6 KiB: hello, events and the file
/// all still arrive.
#[tokio::test]
async fn http_link_with_small_body_limit() {
    linked_machine_runs_a_turn("http", Some(6 * 1024)).await;
}

/// The link's access, set on the computer, is a ceiling a hub cannot get
/// past: not by naming more access, not by reconfiguring a session, and not
/// by driving a session of the person's own that runs above it.
#[tokio::test]
async fn a_hub_cannot_exceed_its_links_access() {
    let (_procs, mut ui, _, machine_home) = linked("ws", None, "ask").await;
    let m = Some(MACHINE_ID);
    let cwd = std::env::temp_dir();

    let e = ui.call_err(m, "session.create", json!({"agent": "mock", "cwd": cwd, "access": "full"})).await;
    assert!(e.contains("above this link's `ask`"), "{e}");
    // A turn creates its session too, and is held to the same ceiling.
    let e = ui.call_err(m, "session.turn", json!({"agent": "mock", "cwd": cwd, "access": "full", "text": "hello"})).await;
    assert!(e.contains("above this link's `ask`"), "{e}");

    // Without `access` a session gets the link's; asking for less is fine.
    let meta = ui.call(m, "session.create", json!({"agent": "mock", "cwd": cwd})).await;
    assert_eq!(meta["access"], "ask");
    let sid = meta["id"].as_str().unwrap().to_string();
    let e = ui.call_err(m, "session.configure", json!({"session_id": sid, "access": "edit"})).await;
    assert!(e.contains("above this link's `ask`"), "{e}");
    let lowered = ui.call(m, "session.configure", json!({"session_id": sid, "access": "read_only"})).await;
    assert_eq!(lowered["access"], "read_only");
    ui.call(m, "session.prompt", json!({"session_id": sid, "text": "hello"})).await;
    ui.turn_events(&sid).await;

    // The person's own session, at full access, is visible to the hub
    // (share_local) but cannot be driven by it.
    let out = agl(&machine_home).args(["run", "mock", "-s", "mine", "--access", "full", "--cwd"]).arg(&cwd).arg("hello").output().unwrap();
    assert!(out.status.success(), "local run: {}", String::from_utf8_lossy(&out.stderr));
    let sessions = ui.call(m, "session.list", json!({})).await;
    let mine = sessions.as_array().unwrap().iter().find(|s| s["name"] == "mine").expect("local session listed").clone();
    let mine_id = mine["id"].as_str().unwrap();
    assert_eq!(mine["access"], "full");
    for (method, params) in [
        ("session.prompt", json!({"session_id": mine_id, "text": "hello"})),
        ("session.warm", json!({"session_id": mine_id})),
        ("session.configure", json!({"session_id": mine_id, "model": "other"})),
        ("session.approve", json!({"session_id": mine_id, "request_id": "r1", "decision": "allow"})),
    ] {
        let e = ui.call_err(m, method, params).await;
        assert!(e.contains("above this link's `ask`"), "{method}: {e}");
    }
    // Reusing it by name is the same session, at the same access.
    let e = ui.call_err(m, "session.create", json!({"agent": "mock", "cwd": cwd, "name": "mine", "access": "ask", "warm": true})).await;
    assert!(e.contains("above this link's `ask`"), "{e}");
    // And a turn that names it would prompt it at `full`.
    let e = ui.call_err(m, "session.turn", json!({"agent": "mock", "cwd": cwd, "name": "mine", "text": "hello"})).await;
    assert!(e.contains("above this link's `ask`"), "{e}");
    // Denying, in any spelling, is never held back by the ceiling.
    let e = ui.call_err(m, "session.approve", json!({"session_id": mine_id, "request_id": "r1", "decision": "reject"})).await;
    assert!(!e.contains("above this link"), "{e}");

    // While a turn of it runs, its access cannot be brought down: that turn,
    // and anything steered or queued into it, would keep running at `full`.
    let mut slow = agl(&machine_home).args(["send", "mine", "SLOW"]).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
    for _ in 0..100 {
        let s = ui.call(m, "session.get", json!({"session_id": mine_id})).await;
        if s["status"] == "running" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let e = ui.call_err(m, "session.configure", json!({"session_id": mine_id, "access": "ask"})).await;
    assert!(e.contains("is busy"), "{e}");
    let out = agl(&machine_home).args(["abort", "mine"]).output().unwrap();
    assert!(out.status.success(), "abort: {}", String::from_utf8_lossy(&out.stderr));
    let _ = slow.wait();
    for _ in 0..100 {
        let s = ui.call(m, "session.get", json!({"session_id": mine_id})).await;
        if s["status"] != "running" && s["queued"] == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    // Idle, it can be brought down to the ceiling, and then it can be driven.
    let lowered = ui.call(m, "session.configure", json!({"session_id": mine_id, "access": "ask"})).await;
    assert_eq!(lowered["access"], "ask");
    ui.call(m, "session.prompt", json!({"session_id": mine_id, "text": "hello again"})).await;
    ui.turn_events(mine_id).await;
}
