//! The daemon's request dispatcher, in process: what local clients and hub
//! links may call, with a scripted agent and no network. Needs python3 only
//! for agents it runs.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use agl::config::Config;
use agl::daemon::{dispatch, Daemon};
use agl::session::{Manager, Origin};
use serde_json::{json, Value};

fn daemon(cfg: Config) -> Arc<Daemon> {
    Arc::new(Daemon {
        mgr: Manager::new(cfg),
        tools: agl::machine::Runtime::default(),
        hub_status: Mutex::default(),
        reload: tokio::sync::watch::Sender::new(0),
        shutdown: tokio::sync::Notify::new(),
        token: "test".into(),
        port: Mutex::new(0),
        auth_login: Arc::new(agl::agents::auth::AuthLoginManager::default()),
    })
}

fn hub() -> Origin {
    Origin::Hub { url: "https://hub.example".into(), share_local: true }
}

async fn call(d: &Arc<Daemon>, method: &str, params: Value, origin: &Origin) -> Result<Value, String> {
    dispatch(d, method, params, origin).await.map_err(|e| format!("{e:#}"))
}

fn agent<'a>(list: &'a Value, id: &str) -> &'a Value {
    list.as_array().unwrap().iter().find(|a| a["id"] == id).unwrap()
}

#[cfg(unix)]
fn write_script(path: &std::path::Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, body).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// One test: the process environment (AGL_HOME, the agent PATH) is global.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dispatcher() {
    let home = std::env::temp_dir().join(format!("agl-daemon-test-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&home).unwrap();
    std::env::set_var("AGL_HOME", &home);
    std::env::set_var("AGL_NO_LOGIN_SHELL", "1");
    let local = Origin::Local;

    // --- extra_paths and env.reload ---------------------------------------
    // An agent whose CLI is installed while the daemon runs, outside PATH.
    let mut config = json!({
        "machine_id": "test-machine",
        "custom_agents": [{"id": "late", "command": "agl-late-agent", "protocol": "acp"}],
    });
    std::fs::write(home.join("config.json"), config.to_string()).unwrap();
    let d = daemon(Config::load().unwrap());
    let pong = call(&d, "ping", json!({}), &local).await.unwrap();
    assert!(pong["started_at"].as_u64().unwrap() > 0, "restart detection: {pong}");
    let status = call(&d, "daemon.status", json!({}), &local).await.unwrap();
    assert_eq!(status["started_at"], pong["started_at"]);
    let list = call(&d, "agents.list", json!({}), &local).await.unwrap();
    assert_eq!(agent(&list, "late")["available"], false);

    let bin_dir: PathBuf = home.join("app-bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    write_script(&bin_dir.join("agl-late-agent"), "#!/bin/sh\necho late 1.0\n");
    config["extra_paths"] = json!([bin_dir]);
    std::fs::write(home.join("config.json"), config.to_string()).unwrap();
    let list = call(&d, "agents.list", json!({}), &local).await.unwrap();
    assert_eq!(agent(&list, "late")["available"], false, "config.json is read on reload only");

    let err = call(&d, "env.reload", json!({}), &hub()).await.unwrap_err();
    assert!(err.contains("unknown method"), "env.reload is local only: {err}");
    let r = call(&d, "env.reload", json!({}), &local).await.unwrap();
    assert_eq!(r["path"][0], json!(bin_dir), "extra_paths come first");
    let list = call(&d, "agents.list", json!({}), &local).await.unwrap();
    let late = agent(&list, "late");
    assert_eq!(late["available"], true, "{late}");
    assert_eq!(late["path"], json!(bin_dir.join("agl-late-agent")));
    assert_eq!(late["version"], "late 1.0");
    let claude = agent(&list, "claude");
    for f in ["extra_args", "instructions", "ephemeral"] {
        assert!(claude["features"].as_array().unwrap().iter().any(|x| x == f), "claude reports {f}");
    }
    assert!(!agent(&list, "late")["features"].as_array().unwrap().iter().any(|x| x == "instructions"), "ACP agents do not");

    // --- Launch settings are for local connections only --------------------
    let cwd = std::env::temp_dir();
    for field in [json!({"extra_args": ["--x"]}), json!({"instructions": "be brief"}), json!({"ephemeral": true}), json!({"ephemeral": "yes"})] {
        let mut p = json!({"agent": "claude", "cwd": cwd});
        p.as_object_mut().unwrap().extend(field.as_object().unwrap().clone());
        let err = call(&d, "session.create", p, &hub()).await.unwrap_err();
        assert!(err.contains("accepted from local connections only"), "{field}: {err}");
    }
    // Defaults that generic clients send for "not set" are not refused.
    let p = json!({"agent": "claude", "cwd": cwd, "extra_args": [], "instructions": " ", "ephemeral": false, "name": "hub-defaults"});
    let from_hub = call(&d, "session.create", p, &hub()).await.unwrap();
    assert_eq!(from_hub["name"], "hub-defaults");
    call(&d, "session.close", json!({"session_id": "hub-defaults"}), &hub()).await.unwrap();
    let p = json!({"agent": "claude", "cwd": cwd, "extra_args": ["--x"], "instructions": "be brief", "ephemeral": true, "name": "tuned"});
    let created = call(&d, "session.create", p, &local).await.unwrap();
    assert_eq!((created["extra_args"].clone(), created["instructions"].clone(), created["ephemeral"].clone()), (json!(["--x"]), json!("be brief"), json!(true)));
    let seen = call(&d, "session.get", json!({"session_id": "tuned"}), &hub()).await.unwrap();
    assert!(seen["extra_args"].is_null() && seen["instructions"].is_null(), "a hub never sees them: {seen}");
    let listed = call(&d, "session.list", json!({}), &hub()).await.unwrap();
    assert!(listed[0]["instructions"].is_null());
    let saved = std::fs::read_to_string(home.join("sessions.json")).unwrap();
    assert!(saved.contains("be brief"), "kept for restarts");
    let p = json!({"agent": "claude", "cwd": cwd, "name": "hub-plain"});
    call(&d, "session.create", p, &hub()).await.unwrap();
    let saved = std::fs::read_to_string(home.join("sessions.json")).unwrap();
    assert!(!saved.contains("agent_home"), "a hub's sessions keep the person's agent homes unless the person says");
    call(&d, "session.close", json!({"session_id": "hub-plain"}), &hub()).await.unwrap();

    // --- A hub the person allows: instructions, own agent homes ------------
    config["hubs"] = json!([{"url": "https://hub.example", "token": "t", "instructions": true, "isolated_agents": true}]);
    std::fs::write(home.join("config.json"), config.to_string()).unwrap();
    call(&d, "env.reload", json!({}), &local).await.unwrap();
    for field in [json!({"extra_args": ["--x"]}), json!({"ephemeral": true})] {
        let mut p = json!({"agent": "claude", "cwd": cwd});
        p.as_object_mut().unwrap().extend(field.as_object().unwrap().clone());
        let err = call(&d, "session.create", p, &hub()).await.unwrap_err();
        assert!(err.contains("accepted from local connections only"), "{field}: {err}");
    }
    let p = json!({"agent": "claude", "cwd": cwd, "instructions": "be brief", "name": "allowed"});
    let created = call(&d, "session.create", p, &hub()).await.unwrap();
    assert!(created["instructions"].is_null() && created["agent_home"].is_null(), "still not shown to a hub: {created}");
    let p = json!({"agent": "claude", "cwd": cwd, "name": "resumed", "resume": "native-1"});
    call(&d, "session.create", p, &hub()).await.unwrap();
    let p = json!({"agent": "claude", "cwd": cwd, "name": "mine"});
    call(&d, "session.create", p, &local).await.unwrap();
    let saved: Value = serde_json::from_str(&std::fs::read_to_string(home.join("sessions.json")).unwrap()).unwrap();
    let saved = |name: &str| saved.as_array().unwrap().iter().find(|m| m["name"] == name).unwrap().clone();
    assert_eq!(saved("allowed")["instructions"], "be brief");
    assert_eq!(saved("allowed")["agent_home"], json!(home.join("agents").join("claude")));
    assert!(saved("resumed")["agent_home"].is_null(), "a resumed conversation stays in the person's home");
    assert!(saved("mine")["agent_home"].is_null(), "local sessions keep the person's homes");
    for name in ["allowed", "resumed", "mine"] {
        call(&d, "session.close", json!({"session_id": name}), &local).await.unwrap();
    }
    config.as_object_mut().unwrap().remove("hubs");
    std::fs::write(home.join("config.json"), config.to_string()).unwrap();
    call(&d, "env.reload", json!({}), &local).await.unwrap();

    // --- Local sessions do not exist for hubs ------------------------------
    let p = json!({"agent": "claude", "cwd": cwd, "name": "private", "visibility": "local"});
    let private = call(&d, "session.create", p, &local).await.unwrap();
    let id = private["id"].as_str().unwrap();
    for key in [id, "private", &id[..6]] {
        let err = call(&d, "session.get", json!({"session_id": key}), &hub()).await.unwrap_err();
        assert_eq!(err, format!("no session `{key}`"), "same answer as for an unknown session");
        let err = call(&d, "session.prompt", json!({"session_id": key, "text": "hi"}), &hub()).await.unwrap_err();
        assert_eq!(err, format!("no session `{key}`"));
    }
    let listed = call(&d, "session.list", json!({}), &hub()).await.unwrap();
    assert!(!listed.as_array().unwrap().iter().any(|m| m["id"] == id));
    let status = call(&d, "daemon.status", json!({}), &hub()).await.unwrap();
    assert_eq!(status["sessions"], 1, "only `tuned`");
    let err = call(&d, "session.create", json!({"agent": "claude", "cwd": cwd, "visibility": "local"}), &hub()).await.unwrap_err();
    assert!(err.contains("cannot create a `local` session"), "{err}");
    assert_eq!(call(&d, "session.list", json!({}), &local).await.unwrap().as_array().unwrap().len(), 2);

    // --- session.turn: single-roundtrip mkdir + create/configure + prompt ---
    write_script(&bin_dir.join("agl-echo-pi"), "#!/bin/sh\ncat >/dev/null\n");
    config["custom_agents"] = json!([
        {"id": "late", "command": "agl-late-agent", "protocol": "acp"},
        {"id": "echopi", "command": "agl-echo-pi", "protocol": "pi"}
    ]);
    config["hubs"] = json!([{"url": "https://hub.example", "token": "t", "access": "full", "instructions": true}]);
    std::fs::write(home.join("config.json"), config.to_string()).unwrap();
    call(&d, "env.reload", json!({}), &local).await.unwrap();

    let ws_root = std::env::temp_dir().join(format!("agl-turn-ws-{}", uuid::Uuid::new_v4().simple()));
    // Hub path boundary & subdir traversal guards apply to `mkdir`.
    let escape_err = call(
        &d,
        "session.turn",
        json!({
            "agent": "echopi",
            "cwd": home.join("inside-agl-home"),
            "mkdir": true,
            "text": "hi",
        }),
        &hub(),
    )
    .await
    .unwrap_err();
    assert!(escape_err.contains("not shared with hubs"), "{escape_err}");

    let sub_err = call(
        &d,
        "session.turn",
        json!({
            "agent": "echopi",
            "cwd": ws_root,
            "mkdir": true,
            "mkdir_subdirs": ["../escape"],
            "text": "hi",
        }),
        &hub(),
    )
    .await
    .unwrap_err();
    assert!(sub_err.contains("invalid mkdir_subdirs"), "{sub_err}");

    // An empty effective prompt on a fresh session (`reused_prefix` set, `text`
    // blank) fails before `mkdir` or `session.create` runs.
    let fresh_empty = call(
        &d,
        "session.turn",
        json!({
            "agent": "echopi",
            "cwd": ws_root,
            "mkdir": true,
            "mkdir_subdirs": [".home"],
            "name": "fast-turn",
            "text": "   ",
            "reused_prefix": "<upd>",
        }),
        &hub(),
    )
    .await
    .unwrap_err();
    assert!(fresh_empty.contains("empty prompt"), "{fresh_empty}");
    assert!(!ws_root.exists(), "mkdir must not run when the effective prompt is empty");

    // Fresh turn (`turns == 0`) creates `cwd/.home` and prepends `fresh_prefix`.
    let turn1 = call(
        &d,
        "session.turn",
        json!({
            "agent": "echopi",
            "cwd": ws_root,
            "mkdir": true,
            "mkdir_subdirs": [".home"],
            "name": "fast-turn",
            "model": "m1",
            "text": "first prompt",
            "fresh_prefix": "<ctx>",
            "turn_id": "t-1",
        }),
        &hub(),
    )
    .await
    .unwrap();
    assert!(ws_root.join(".home").is_dir());
    assert_eq!(turn1["turn_id"], "t-1");
    assert_eq!(turn1["session"]["turns"], 0);
    assert_eq!(turn1["session"]["model"], "m1");
    let sid = turn1["session_id"].as_str().unwrap().to_string();

    // Wait briefly for the echo oneshot turn to complete so `turns` increments to 1.
    for _ in 0..40 {
        let cur = call(&d, "session.get", json!({"session_id": &sid}), &hub()).await.unwrap();
        if cur["turns"].as_u64() == Some(1) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    // An empty effective prompt on a reused session (`fresh_prefix` set, `text`
    // blank) fails before `mkdir` or `session.configure` mutates the session.
    let reused_empty = call(
        &d,
        "session.turn",
        json!({
            "agent": "echopi",
            "cwd": ws_root,
            "mkdir": true,
            "mkdir_subdirs": [".should-not-exist"],
            "name": "fast-turn",
            "model": "m-mutated",
            "text": "   ",
            "fresh_prefix": "<ctx>",
        }),
        &hub(),
    )
    .await
    .unwrap_err();
    assert!(reused_empty.contains("empty prompt"), "{reused_empty}");
    assert!(!ws_root.join(".should-not-exist").exists());
    let unchanged = call(&d, "session.get", json!({"session_id": &sid}), &hub()).await.unwrap();
    assert_eq!(unchanged["model"], "m1");

    // Reused turn (`turns > 0`) reconfigures model in place, skips `fresh_prefix`, and applies `reused_prefix`.
    let turn2 = call(
        &d,
        "session.turn",
        json!({
            "agent": "echopi",
            "cwd": ws_root,
            "mkdir": true,
            "mkdir_subdirs": [".home"],
            "name": "fast-turn",
            "model": "m2",
            "text": "second plain prompt",
            "fresh_prefix": "<unused>",
            "reused_prefix": "<upd>",
            "turn_id": "t-2",
        }),
        &hub(),
    )
    .await
    .unwrap();
    assert_eq!(turn2["session_id"], sid);
    assert_eq!(turn2["session"]["turns"], 1);
    assert_eq!(turn2["session"]["model"], "m2");

    let hist = call(&d, "session.history", json!({"session_id": &sid}), &hub()).await.unwrap();
    let user_texts: Vec<&str> = hist
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["event"]["kind"] == "user_message")
        .filter_map(|e| e["event"]["text"].as_str())
        .collect();
    assert_eq!(user_texts, vec!["<ctx>first prompt", "<upd>second plain prompt"]);

    let _ = std::fs::remove_dir_all(&ws_root);
    d.mgr.shutdown_all().await;
}
