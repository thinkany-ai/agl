//! CLIs without a persistent protocol: one process per turn, JSON lines on
//! stdout, conversation continuity through the CLI's own resume flag.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{json, Value};
use tokio::io::AsyncWriteExt;
use tokio::process::Child;

use super::{
    base_command, clip, kill_tree, probe_spec, split_content, spawn_frame_reader, spawn_stderr_tail, track, AgentDef, DriverMsg, DriverTx, Protocol,
    SpawnSpec,
};
use crate::protocol::AgentEvent;

/// Prompts larger than this go to `cursor-agent --print` on stdin instead of
/// argv so Windows's 32 KiB CreateProcess limit and POSIX's single-argument
/// limit (`E2BIG`) never fail spawns with `ENAMETOOLONG` / `E2BIG`.
const CURSOR_ARGV_PROMPT_LIMIT_WIN32_CHARS: usize = 6_000;
const CURSOR_ARGV_PROMPT_LIMIT_POSIX_BYTES: usize = 64 * 1024;

fn cursor_prompt_via_stdin(prompt: &str, is_windows: bool) -> bool {
    if is_windows {
        prompt.chars().count() > CURSOR_ARGV_PROMPT_LIMIT_WIN32_CHARS
    } else {
        prompt.len() > CURSOR_ARGV_PROMPT_LIMIT_POSIX_BYTES
    }
}

pub struct OneShotDriver {
    bin: PathBuf,
    spec: SpawnSpec,
    tx: DriverTx,
    session: Arc<Mutex<Option<String>>>,
    child: Arc<tokio::sync::Mutex<Option<Child>>>,
}

#[derive(Default)]
struct Turn {
    text_seen: bool,
    final_text: Option<String>,
    error: Option<String>,
    usage: Option<Value>,
}

impl OneShotDriver {
    pub fn new(bin: PathBuf, spec: &SpawnSpec, tx: DriverTx) -> Self {
        OneShotDriver { bin, spec: spec.clone(), tx, session: Arc::new(Mutex::new(spec.resume.clone())), child: Arc::default() }
    }

    pub async fn prompt(&mut self, text: &str) -> Result<()> {
        let mut cmd = base_command(&self.bin, &self.spec);
        let resume = self.session.lock().unwrap().clone();
        let mut stdin_text = None;
        match self.spec.def.protocol {
            Protocol::Cursor => {
                cmd.args(["--print", "--output-format", "stream-json", "--stream-partial-output", "--trust", "--approve-mcps"]);
                match self.spec.access.as_str() {
                    "full" => {
                        cmd.arg("--force");
                    }
                    "read_only" => {
                        cmd.args(["--mode", "ask"]);
                    }
                    _ => {}
                }
                if let Some(id) = &resume {
                    cmd.args(["--resume", id]);
                }
                if let Some(m) = &self.spec.model {
                    cmd.args(["--model", m]);
                }
                // Before `--`, so neither can be taken for the other.
                cmd.args(&self.spec.extra_args);
                if cursor_prompt_via_stdin(text, cfg!(windows)) {
                    stdin_text = Some(text.to_string());
                } else {
                    cmd.arg("--").arg(text);
                }
            }
            _ => {
                cmd.args(["--mode", "json"]);
                if let Some(id) = &resume {
                    cmd.args(["--session", id]);
                }
                // Each run is its own process: the instructions go with every one.
                if let (Some(text), Some(super::InstructionsVia::AppendSystemPromptFlag)) = (&self.spec.instructions, self.spec.def.appends_instructions()) {
                    cmd.arg("--append-system-prompt").arg(text);
                }
                if let Some(m) = &self.spec.model {
                    cmd.args(["--model", m]);
                }
                cmd.args(&self.spec.extra_args);
                stdin_text = Some(text.to_string());
            }
        }
        let mut child = cmd.spawn().with_context(|| format!("spawn {}", self.bin.display()))?;
        if let Some(pid) = child.id() {
            track(pid);
        }
        let mut stdin = child.stdin.take().unwrap();
        if let Some(t) = stdin_text {
            stdin.write_all(t.as_bytes()).await?;
        }
        drop(stdin);
        let stdout = child.stdout.take().unwrap();
        let tail = spawn_stderr_tail(child.stderr.take().unwrap());
        *self.child.lock().await = Some(child);

        let (tx, gen, session, slot, limit, proto) =
            (self.tx.clone(), self.spec.generation, self.session.clone(), self.child.clone(), self.spec.tool_output_limit, self.spec.def.protocol);
        let turn = Arc::new(Mutex::new(Turn::default()));
        let t = turn.clone();
        let t2 = tx.clone();
        let reader = spawn_frame_reader(stdout, move |f| {
            let mut turn = t.lock().unwrap();
            for msg in map(proto, &f, &mut turn, limit) {
                if let DriverMsg::NativeId(id) = &msg {
                    *session.lock().unwrap() = Some(id.clone());
                }
                let _ = t2.send((gen, msg));
            }
        });
        tokio::spawn(async move {
            let _ = reader.await;
            let status = match slot.lock().await.take() {
                Some(mut c) => {
                    if let Some(pid) = c.id() {
                        super::untrack(pid);
                    }
                    c.wait().await.ok()
                }
                None => None, // interrupted: the child was taken and killed
            };
            let mut turn = std::mem::take(&mut *turn.lock().unwrap());
            if !turn.text_seen {
                if let Some(text) = turn.final_text.take().filter(|s| !s.is_empty()) {
                    let _ = tx.send((gen, DriverMsg::Event(AgentEvent::TextDelta { text, phase: None })));
                }
            }
            let msg = match status {
                None => DriverMsg::TurnDone { outcome: "aborted".into(), error: None, usage: turn.usage, text: None },
                Some(s) if s.success() && turn.error.is_none() => DriverMsg::TurnDone { outcome: "completed".into(), error: None, usage: turn.usage, text: None },
                Some(s) => {
                    let err = turn.error.unwrap_or_else(|| {
                        let tail = tail.lock().unwrap().join("\n");
                        if tail.is_empty() { format!("exited with {s}") } else { tail }
                    });
                    DriverMsg::TurnDone { outcome: "failed".into(), error: Some(err), usage: turn.usage, text: None }
                }
            };
            let _ = tx.send((gen, msg));
        });
        Ok(())
    }

    pub async fn interrupt(&mut self) -> Result<()> {
        if let Some(mut c) = self.child.lock().await.take() {
            kill_tree(&mut c).await;
        }
        Ok(())
    }

    pub async fn shutdown(mut self) {
        let _ = self.interrupt().await;
    }
}

fn map(proto: Protocol, f: &Value, turn: &mut Turn, limit: usize) -> Vec<DriverMsg> {
    let ev = |e: AgentEvent| DriverMsg::Event(e);
    let mut out = Vec::new();
    match proto {
        Protocol::Cursor => {
            if let Some(id) = f["session_id"].as_str() {
                if f["type"] == "system" {
                    out.push(DriverMsg::NativeId(id.into()));
                    out.push(ev(AgentEvent::Info { native_id: Some(id.into()), model: f["model"].as_str().map(String::from) }));
                }
            }
            match (f["type"].as_str().unwrap_or(""), f["subtype"].as_str()) {
                ("thinking", Some("delta")) => out.push(ev(AgentEvent::Reasoning { text: f["text"].as_str().unwrap_or_default().into() })),
                ("assistant", _) => {
                    // With --stream-partial-output each event is a delta; the
                    // final full message carries timestamp-less duplicate text.
                    let text: String = f["message"]["content"].as_array().into_iter().flatten().filter_map(|c| c["text"].as_str()).collect();
                    if !text.is_empty() && f.get("timestamp_ms").is_some() {
                        turn.text_seen = true;
                        out.push(ev(AgentEvent::TextDelta { text, phase: None }));
                    } else if !text.is_empty() && !turn.text_seen {
                        turn.final_text = Some(text);
                    }
                }
                ("tool_call", Some(sub @ ("started" | "completed"))) => {
                    let call = f["tool_call"].as_object();
                    let (kind, body) = call.and_then(|o| o.iter().next()).map(|(k, v)| (k.clone(), v.clone())).unwrap_or_default();
                    let name = kind.trim_end_matches("ToolCall").to_string();
                    let id = f["call_id"].as_str().unwrap_or_default().to_string();
                    if sub == "started" {
                        out.push(ev(AgentEvent::ToolStart { call_id: id, name, input: body["args"].clone() }));
                    } else {
                        let res = &body["result"];
                        let failed = res.get("error").is_some() || res.get("failure").is_some();
                        out.push(ev(AgentEvent::ToolEnd { call_id: id, ok: !failed, output: clip(&res.to_string(), limit), images: Vec::new() }));
                    }
                }
                ("result", _) => {
                    turn.usage = Some(f["usage"].clone());
                    if f["is_error"].as_bool().unwrap_or(false) {
                        turn.error = Some(f["result"].as_str().unwrap_or("error").to_string());
                    } else if !turn.text_seen {
                        turn.final_text = f["result"].as_str().map(String::from);
                    }
                }
                _ => {}
            }
        }
        _ => match f["type"].as_str().unwrap_or("") {
            "session" => {
                if let Some(id) = f["id"].as_str() {
                    out.push(DriverMsg::NativeId(id.into()));
                    out.push(ev(AgentEvent::Info { native_id: Some(id.into()), model: None }));
                }
            }
            "message_update" => {
                let e = &f["assistantMessageEvent"];
                match e["type"].as_str() {
                    Some("text_delta") => {
                        turn.text_seen = true;
                        out.push(ev(AgentEvent::TextDelta { text: e["delta"].as_str().unwrap_or_default().into(), phase: None }));
                    }
                    Some("thinking_delta") => out.push(ev(AgentEvent::Reasoning { text: e["delta"].as_str().unwrap_or_default().into() })),
                    _ => {}
                }
            }
            "message_end" if f["message"]["role"] == "assistant" => {
                let m = &f["message"];
                let text: String = m["content"].as_array().into_iter().flatten().filter_map(|c| c["text"].as_str()).collect();
                if !text.is_empty() {
                    turn.final_text = Some(text);
                }
                turn.usage = Some(m["usage"].clone());
            }
            "turn_end" => {
                let m = &f["message"];
                if m["stopReason"] == "error" {
                    turn.error = Some(m["errorMessage"].as_str().unwrap_or("model request failed").to_string());
                }
            }
            "tool_execution_start" => out.push(ev(AgentEvent::ToolStart {
                call_id: f["toolCallId"].as_str().unwrap_or_default().into(),
                name: f["toolName"].as_str().unwrap_or("tool").into(),
                input: f["args"].clone(),
            })),
            "tool_execution_end" => {
                let (output, images) = split_content(&f["result"], limit);
                out.push(ev(AgentEvent::ToolEnd {
                    call_id: f["toolCallId"].as_str().unwrap_or_default().into(),
                    ok: !f["isError"].as_bool().unwrap_or(false),
                    output,
                    images,
                }));
            }
            _ => {}
        },
    }
    out
}

/// Models Pi can run: ask `pi --mode rpc --no-session` for its configured
/// models (and current default), falling back to `pi --list-models` if RPC
/// fails or returns none.
pub async fn list_pi_models(bin: &Path, def: &AgentDef) -> Vec<Value> {
    if let Some(models) = list_pi_models_rpc(bin, def).await {
        if !models.is_empty() {
            return models;
        }
    }
    list_pi_models_cli(bin, def).await
}

async fn list_pi_models_rpc(bin: &Path, def: &AgentDef) -> Option<Vec<Value>> {
    let mut spec = probe_spec(&def.id, Protocol::Pi);
    spec.def = def.clone();
    let mut cmd = base_command(bin, &spec);
    cmd.args(["--mode", "rpc", "--no-session"]).stderr(std::process::Stdio::null());
    let mut child = cmd.spawn().ok()?;
    let mut stdin = child.stdin.take()?;
    let stdout = child.stdout.take()?;

    // Send `get_state` first so the current default model arrives before
    // `get_available_models` resolves.
    let reqs = format!(
        "{}\n{}\n",
        json!({"id": "agl-state", "type": "get_state"}),
        json!({"id": "agl-models", "type": "get_available_models"}),
    );
    let _ = stdin.write_all(reqs.as_bytes()).await;
    let _ = stdin.flush().await;

    let default_model = Arc::new(Mutex::new(None::<String>));
    let dm = default_model.clone();
    let (tx, rx) = tokio::sync::oneshot::channel::<Value>();
    let tx = Mutex::new(Some(tx));
    let reader = spawn_frame_reader(stdout, move |f| {
        if f["type"] != "response" {
            return;
        }
        if f["id"] == "agl-state" || f["command"] == "get_state" {
            if f["success"].as_bool() != Some(false) {
                if let Some(id) = pi_model_qualified_id(&f["data"]["model"]) {
                    *dm.lock().unwrap() = Some(id);
                }
            }
            return;
        }
        if f["id"] == "agl-models" || f["command"] == "get_available_models" {
            if let Some(tx) = tx.lock().unwrap().take() {
                let _ = tx.send(f);
            }
        }
    });

    let res = tokio::time::timeout(Duration::from_secs(30), rx).await;
    drop(stdin);
    reader.abort();
    kill_tree(&mut child).await;

    let frame = res.ok()?.ok()?;
    let default_id = default_model.lock().unwrap().clone();
    parse_pi_rpc_models(&frame, default_id.as_deref())
}

async fn list_pi_models_cli(bin: &Path, def: &AgentDef) -> Vec<Value> {
    let mut spec = probe_spec(&def.id, Protocol::Pi);
    spec.def = def.clone();
    let mut cmd = base_command(bin, &spec);
    cmd.args(["--list-models"])
        .env("NO_COLOR", "1")
        .env("TERM", "dumb")
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let Ok(out) = tokio::time::timeout(Duration::from_secs(30), cmd.output()).await else {
        return Vec::new();
    };
    let Ok(out) = out else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    let stdout = String::from_utf8_lossy(&out.stdout[..out.stdout.len().min(2 << 20)]);
    parse_pi_list_models(&stdout)
}

fn pi_model_qualified_id(m: &Value) -> Option<String> {
    let raw_id = m["id"].as_str().or_else(|| m["modelId"].as_str())?.trim();
    if raw_id.is_empty() || raw_id.contains(char::is_whitespace) {
        return None;
    }
    let provider = m["provider"].as_str().map(str::trim).unwrap_or("");
    if provider.is_empty() || provider.contains(char::is_whitespace) {
        Some(raw_id.to_string())
    } else {
        Some(format!("{provider}/{raw_id}"))
    }
}

fn parse_pi_rpc_models(frame: &Value, default_id: Option<&str>) -> Option<Vec<Value>> {
    if frame["success"].as_bool() == Some(false) {
        return None;
    }
    let arr = frame["data"]["models"].as_array().or_else(|| frame["data"].as_array())?;
    let mut seen = HashSet::new();
    let mut models = Vec::new();
    for m in arr {
        let Some(id) = pi_model_qualified_id(m) else { continue };
        if !seen.insert(id.clone()) {
            continue;
        }
        let raw_id = m["id"].as_str().or_else(|| m["modelId"].as_str()).unwrap_or(&id).trim();
        let provider = m["provider"].as_str().map(str::trim).unwrap_or("");
        let name = m["name"].as_str().map(str::trim).filter(|s| !s.is_empty()).unwrap_or(raw_id);
        let is_default = default_id.is_some_and(|d| d == id || d == raw_id);
        let mut entry = json!({
            "id": id,
            "name": name,
        });
        if !provider.is_empty() {
            entry["description"] = json!(provider);
        }
        if is_default {
            entry["default"] = json!(true);
        }
        models.push(entry);
    }
    if let Some(pos) = models.iter().position(|m| m["default"] == true) {
        if pos > 0 {
            let def_model = models.remove(pos);
            models.insert(0, def_model);
        }
    }
    Some(models)
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if matches!(chars.peek(), Some('[')) {
                chars.next();
                for ch in chars.by_ref() {
                    if ('@'..='~').contains(&ch) {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

fn is_pi_token(s: &str) -> bool {
    !s.is_empty()
        && !s.starts_with('-')
        && !s.ends_with('.')
        && !s.ends_with(':')
        && s.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/' | ':' | '@' | '+'))
        && s.chars().any(|c| c.is_ascii_alphanumeric())
}

fn parse_pi_list_models(raw: &str) -> Vec<Value> {
    let clean = strip_ansi(raw);
    let mut seen = HashSet::new();
    let mut models = Vec::new();
    let mut in_table = false;
    for raw_line in clean.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() >= 2 && cols[0].eq_ignore_ascii_case("provider") && cols[1].eq_ignore_ascii_case("model") {
            in_table = true;
            continue;
        }
        if line.chars().all(|c| matches!(c, '-' | '=' | '─' | '═' | ' ')) {
            continue;
        }
        let is_full_row = cols.len() >= 6
            && matches!(cols[4].to_ascii_lowercase().as_str(), "yes" | "no" | "true" | "false")
            && matches!(cols[5].to_ascii_lowercase().as_str(), "yes" | "no" | "true" | "false");
        let is_compact_row = in_table && cols.len() == 2;
        if !(is_full_row || is_compact_row) {
            continue;
        }
        let (provider, model_id) = (cols[0], cols[1]);
        if !is_pi_token(provider) || !is_pi_token(model_id) {
            continue;
        }
        let id = format!("{provider}/{model_id}");
        if !seen.insert(id.clone()) {
            continue;
        }
        models.push(json!({
            "id": id,
            "name": model_id,
            "description": provider,
        }));
    }
    models
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pi_rpc_models_and_promotes_default() {
        let frame = json!({
            "type": "response",
            "id": "agl-models",
            "command": "get_available_models",
            "success": true,
            "data": {
                "models": [
                    {
                        "provider": "magpie",
                        "id": "opencode-go/deepseek-v4.1-flash",
                        "name": "DeepSeek V4.1 Flash 1017 · OpenCode Go"
                    },
                    {
                        "provider": "magpie",
                        "id": "opencode-go/muse-spark-1.3-contributor",
                        "name": "Muse Spark 1.3 Contributor · OpenCode Go"
                    },
                    {
                        "provider": "magpie",
                        "id": "opencode-go/beam-free"
                    },
                    {
                        "provider": "magpie",
                        "id": "opencode-go/beam-free"
                    }
                ]
            }
        });
        let models = parse_pi_rpc_models(&frame, Some("magpie/opencode-go/muse-spark-1.3-contributor")).unwrap();
        assert_eq!(models.len(), 3);
        assert_eq!(models[0]["id"], "magpie/opencode-go/muse-spark-1.3-contributor");
        assert_eq!(models[0]["name"], "Muse Spark 1.3 Contributor · OpenCode Go");
        assert_eq!(models[0]["description"], "magpie");
        assert_eq!(models[0]["default"], true);

        assert_eq!(models[1]["id"], "magpie/opencode-go/deepseek-v4.1-flash");
        assert_eq!(models[1]["name"], "DeepSeek V4.1 Flash 1017 · OpenCode Go");
        assert!(models[1].get("default").is_none());

        assert_eq!(models[2]["id"], "magpie/opencode-go/beam-free");
        assert_eq!(models[2]["name"], "opencode-go/beam-free");
    }

    #[test]
    fn parses_pi_rpc_models_direct_array_and_model_id_alias() {
        let frame = json!({
            "type": "response",
            "command": "get_available_models",
            "success": true,
            "data": [
                {"provider": "anthropic", "modelId": "claude-sonnet-4", "name": "Claude Sonnet 4"}
            ]
        });
        let models = parse_pi_rpc_models(&frame, None).unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["id"], "anthropic/claude-sonnet-4");
        assert_eq!(models[0]["name"], "Claude Sonnet 4");
        assert_eq!(models[0]["description"], "anthropic");
    }

    #[test]
    fn rejects_failed_pi_rpc_response() {
        let frame = json!({
            "type": "response",
            "id": "agl-models",
            "success": false,
            "error": "unsupported"
        });
        assert!(parse_pi_rpc_models(&frame, None).is_none());
    }

    #[test]
    fn parses_pi_list_models_table_ignoring_warnings_and_footers() {
        let raw = "\
Warning: Extension package \"/Users/test/.pi/agent/npm/node_modules/pi-codegraph-extension/package.json\": Host-provided extension packages must be declared in peerDependencies.\n\
\x1b[1mprovider       model                                      context  max-out  thinking  images\x1b[0m\n\
--------------------------------------------------------------------------------------------\n\
magpie         opencode-go/muse-spark-1.3-contributor     1M       128K     yes       no\n\
magpie         opencode-go/deepseek-v4.1-flash            1M       128K     yes       no\n\
anthropic      claude-sonnet-4-20250514                   200K     64K      yes       yes\n\
Only showing models from configured providers. Use /login to add providers.\n";
        let models = parse_pi_list_models(raw);
        assert_eq!(models.len(), 3);
        assert_eq!(models[0]["id"], "magpie/opencode-go/muse-spark-1.3-contributor");
        assert_eq!(models[0]["name"], "opencode-go/muse-spark-1.3-contributor");
        assert_eq!(models[0]["description"], "magpie");
        assert_eq!(models[2]["id"], "anthropic/claude-sonnet-4-20250514");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn list_pi_models_uses_rpc_and_falls_back_to_cli() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("agl-pi-models-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();

        let rpc_bin = dir.join("pi-rpc");
        std::fs::write(
            &rpc_bin,
            "#!/bin/sh\n\
echo 'Warning: extension warning on stdout'\n\
while IFS= read -r line; do\n\
  case \"$line\" in\n\
    *get_state*)\n\
      echo '{\"type\":\"response\",\"id\":\"agl-state\",\"command\":\"get_state\",\"success\":true,\"data\":{\"model\":{\"provider\":\"magpie\",\"id\":\"opencode-go/b\"}}}'\n\
      ;;\n\
    *get_available_models*)\n\
      echo '{\"type\":\"response\",\"id\":\"agl-models\",\"command\":\"get_available_models\",\"success\":true,\"data\":{\"models\":[{\"provider\":\"magpie\",\"id\":\"opencode-go/a\",\"name\":\"Model A\"},{\"provider\":\"magpie\",\"id\":\"opencode-go/b\",\"name\":\"Model B\"}]}}'\n\
      ;;\n\
  esac\n\
done\n",
        )
        .unwrap();
        std::fs::set_permissions(&rpc_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let def = AgentDef {
            id: "pi".into(),
            name: "Pi".into(),
            protocol: Protocol::Pi,
            commands: vec![],
            args: vec![],
            env: vec![],
        };
        let models = list_pi_models(&rpc_bin, &def).await;
        assert_eq!(models.len(), 2);
        assert_eq!(models[0]["id"], "magpie/opencode-go/b");
        assert_eq!(models[0]["default"], true);
        assert_eq!(models[1]["id"], "magpie/opencode-go/a");

        // Fallback to --list-models when RPC mode exits with an error.
        let cli_bin = dir.join("pi-cli");
        std::fs::write(
            &cli_bin,
            "#!/bin/sh\n\
if [ \"$1\" = \"--list-models\" ]; then\n\
  echo 'provider   model                 context  max-out  thinking  images'\n\
  echo 'magpie     opencode-go/beam-free 1M       128K     yes       no'\n\
  exit 0\n\
fi\n\
exit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&cli_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let models = list_pi_models(&cli_bin, &def).await;
        assert_eq!(models.len(), 1);
        assert_eq!(models[0]["id"], "magpie/opencode-go/beam-free");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cursor_switches_long_prompts_to_stdin() {
        assert!(!cursor_prompt_via_stdin("hello", false));
        assert!(!cursor_prompt_via_stdin("hello", true));
        assert!(!cursor_prompt_via_stdin(&"a".repeat(6_000), true));
        assert!(cursor_prompt_via_stdin(&"a".repeat(6_001), true));
        assert!(!cursor_prompt_via_stdin(&"a".repeat(64 * 1024), false));
        assert!(cursor_prompt_via_stdin(&"a".repeat(64 * 1024 + 1), false));
    }
}
