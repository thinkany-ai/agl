//! Agent Client Protocol (JSON-RPC 2.0 over stdio): one process and one ACP
//! session per agl session. `session/prompt` is answered when the turn ends,
//! `session/update` streams the turn, `session/request_permission` becomes a
//! permission request, `session/cancel` interrupts.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use tokio::process::Child;

use super::rpc::Peer;
use super::{base_command, kill_tree, split_content, spawn_frame_reader, spawn_stderr_tail, track, Decision, DriverMsg, DriverTx, PermissionAsk, SpawnSpec};
use crate::protocol::AgentEvent;

const ACK: Duration = Duration::from_secs(60);
/// `session/prompt` resolves at turn end; this only bounds a lost reply.
const TURN: Duration = Duration::from_secs(24 * 3600);

#[derive(Default)]
struct State {
    /// Updates are ignored while `session/load` replays history.
    live: bool,
    is_antigravity: bool,
    wrote_text: bool,
    /// Antigravity emits terminal runtime failures as a trailing `\n⚠ …\n`
    /// message chunk and still answers `session/prompt` with `end_turn`.
    /// Held `(raw_chunk, error)` until either the turn ends (reported as
    /// `failed`) or later output proves the turn kept going (flushed as text).
    inline_error: Option<(String, String)>,
    started_tools: std::collections::HashSet<String>,
    usage: Option<Value>,
    limit: usize,
}

/// Pending permission requests: key -> (rpc id, offered options).
type Approvals = Arc<Mutex<HashMap<String, (Value, Vec<Value>)>>>;

pub struct AcpDriver {
    child: Child,
    peer: Peer,
    session_id: String,
    state: Arc<Mutex<State>>,
    approvals: Approvals,
    tx: DriverTx,
    generation: u64,
    name: String,
}

/// Mode ids agents use for each access level, best first.
fn modes_for(access: &str) -> &'static [&'static str] {
    match access {
        "full" => &["yolo", "bypassPermissions", "bypass", "full-access", "auto"],
        "auto" | "edit" => &["autoEdit", "acceptEdits", "auto-edit", "accept-edits", "auto"],
        "read_only" => &["plan", "read-only", "readonly"],
        _ => &["default"],
    }
}

impl AcpDriver {
    pub(super) async fn spawn(bin: &Path, spec: &SpawnSpec, tx: DriverTx, tracker: &mut super::OpenTracker) -> Result<Self> {
        let mut cmd = base_command(bin, spec);
        cmd.args(&spec.def.args);
        if let Some(home) = &spec.agent_home {
            cmd.args(super::isolation::args(&spec.def, home));
        }
        if let (Some(text), Some(super::InstructionsVia::AppendSystemPromptFlag)) = (&spec.instructions, spec.def.appends_instructions()) {
            cmd.arg("--append-system-prompt").arg(text);
        }
        cmd.args(&spec.extra_args);
        let mut child = tracker.record_sync("spawn", || cmd.spawn().with_context(|| format!("spawn {}", bin.display())))?;
        if let Some(pid) = child.id() {
            track(pid);
        }
        let peer = Peer::new(child.stdin.take().unwrap(), "acp");
        let stdout = child.stdout.take().unwrap();
        let tail = spawn_stderr_tail(child.stderr.take().unwrap());
        let state = Arc::new(Mutex::new(State {
            is_antigravity: spec.def.id == "antigravity",
            limit: spec.tool_output_limit,
            ..Default::default()
        }));
        let approvals: Approvals = Arc::default();

        let gen = spec.generation;
        let (p, st, ap, t2) = (peer.clone(), state.clone(), approvals.clone(), tx.clone());
        let reader = spawn_frame_reader(stdout, move |msg| {
            if p.route_reply(&msg) {
                return;
            }
            let method = msg["method"].as_str().unwrap_or_default();
            let params = &msg["params"];
            match (msg.get("id").cloned(), method) {
                (Some(id), "session/request_permission") => {
                    let key = id.to_string();
                    let tc = &params["toolCall"];
                    let options = params["options"].as_array().cloned().unwrap_or_default();
                    let mut ours = Vec::new();
                    for (kinds, name) in [(&["allow_once"][..], "allow"), (&["allow_always"][..], "allow_session"), (&["reject_once", "reject_always"][..], "deny")] {
                        if options.iter().any(|o| kinds.contains(&o["kind"].as_str().unwrap_or(""))) {
                            ours.push(name.to_string());
                        }
                    }
                    ap.lock().unwrap().insert(key.clone(), (id, options));
                    let _ = t2.send((
                        gen,
                        DriverMsg::Permission(PermissionAsk {
                            key,
                            tool: tc["kind"].as_str().or(tc["title"].as_str()).unwrap_or("tool").to_string(),
                            title: tc["title"].as_str().unwrap_or_default().to_string(),
                            input: tc.get("rawInput").cloned().unwrap_or(tc.clone()),
                            options: ours,
                        }),
                    ));
                }
                (Some(id), _) => {
                    // fs/* and terminal/* are not offered; refuse anything else.
                    let p = p.clone();
                    tokio::spawn(async move {
                        let _ = p.reply_error(&id, -32601, "not supported by agl").await;
                    });
                }
                (None, "session/update") => {
                    for out in map_update(&params["update"], &st) {
                        let _ = t2.send((gen, out));
                    }
                }
                _ => {}
            }
        });
        {
            let (peer, tx) = (peer.clone(), tx.clone());
            tokio::spawn(async move {
                let _ = reader.await;
                peer.fail_all();
                let reason = tail.lock().unwrap().join("\n");
                let _ = tx.send((gen, DriverMsg::Exited(reason)));
            });
        }

        let mut d = AcpDriver {
            child,
            peer,
            session_id: String::new(),
            state,
            approvals,
            tx,
            generation: gen,
            name: spec.def.id.clone(),
        };
        if let Err(e) = d.open(spec, tracker).await {
            kill_tree(&mut d.child).await;
            return Err(e);
        }
        Ok(d)
    }

    async fn open(&mut self, spec: &SpawnSpec, tracker: &mut super::OpenTracker) -> Result<()> {
        let init = tracker
            .record("initialize", async {
                self.peer
                    .request(
                        "initialize",
                        json!({
                            "protocolVersion": 1,
                            "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}, "terminal": false},
                            "clientInfo": {"name": "agl", "version": crate::protocol::VERSION},
                        }),
                        ACK,
                    )
                    .await
                    .with_context(|| format!("{} ACP initialize", self.name))
            })
            .await?;
        let caps = &init["agentCapabilities"];
        let cwd = spec.cwd.display().to_string();

        let mut opened: Option<Value> = None;
        // Instructions an agent takes on the session (Grok's `_meta.rules`,
        // Antigravity's `_meta.antigravity.systemPrompt.append`), given again
        // on a load or resume: they belong to this process.
        let meta = match (&spec.instructions, spec.def.appends_instructions()) {
            (Some(text), Some(super::InstructionsVia::AcpMetaRules)) => Some(json!({"rules": text})),
            (Some(text), Some(super::InstructionsVia::AcpMetaSystemPromptAppend)) => {
                Some(json!({"antigravity": {"systemPrompt": {"append": text}}}))
            }
            _ => None,
        };
        let with_meta = |mut v: Value| {
            if let Some(m) = &meta {
                v["_meta"] = m.clone();
            }
            v
        };
        if let Some(id) = &spec.resume {
            let params = with_meta(json!({"sessionId": id, "cwd": cwd, "mcpServers": []}));
            // resume does not replay history; load does (and we skip it).
            let res = tracker
                .record("resume", async {
                    if caps["sessionCapabilities"].get("resume").is_some() {
                        self.peer.request("session/resume", params, ACK).await
                    } else if caps["loadSession"].as_bool().unwrap_or(false) {
                        self.peer.request("session/load", params, ACK).await
                    } else {
                        Err(anyhow::anyhow!("agent cannot resume sessions"))
                    }
                })
                .await;
            match res {
                Ok(r) => {
                    self.session_id = id.clone();
                    opened = Some(r);
                }
                Err(e) => {
                    let _ = self.tx.send((
                        self.generation,
                        DriverMsg::Event(AgentEvent::Error { message: format!("could not resume {id} ({e:#}); started a new conversation") }),
                    ));
                }
            }
        }
        let opened = match opened {
            Some(r) => r,
            None => {
                let r = tracker
                    .record("session_new", async {
                        let r = self.peer.request("session/new", with_meta(json!({"cwd": cwd, "mcpServers": []})), ACK).await?;
                        if r["sessionId"].as_str().is_none() {
                            bail!("{} returned no sessionId", self.name);
                        }
                        Ok(r)
                    })
                    .await?;
                self.session_id = r["sessionId"].as_str().unwrap().to_string();
                r
            }
        };
        self.state.lock().unwrap().live = true;
        let _ = self.tx.send((self.generation, DriverMsg::NativeId(self.session_id.clone())));

        // Access level -> the agent's own mode, where it has one.
        if let Some(modes) = opened["modes"]["availableModes"].as_array() {
            let ids: Vec<&str> = modes.iter().filter_map(|m| m["id"].as_str()).collect();
            if let Some(mode) = modes_for(&spec.access).iter().find(|m| ids.contains(m)) {
                if opened["modes"]["currentModeId"].as_str() != Some(mode) {
                    let _ = tracker
                        .record("set_mode", async {
                            self.peer
                                .request("session/set_mode", json!({"sessionId": self.session_id, "modeId": mode}), ACK)
                                .await
                                .map(|_| ())
                        })
                        .await;
                }
            }
        }
        let mut model = current_model(&opened);
        if let Some(m) = &spec.model {
            let already_set = model.as_deref() == Some(m.as_str());
            model = Some(m.clone());
            if !already_set {
                tracker
                    .record(
                        "set_model",
                        set_acp_model(&self.peer, &self.name, &self.session_id, &opened, spec.resume.is_some(), m),
                    )
                    .await?;
            }
        }
        // Effort -> the agent's thinking-level option, where it has one.
        if let Some(e) = &spec.effort {
            if let Some((config_id, value, already_set)) = thought_level(&opened, e) {
                if !already_set {
                    let params = json!({"sessionId": self.session_id, "configId": config_id, "value": value});
                    tracker
                        .record("set_effort", async {
                            self.peer
                                .request("session/set_config_option", params, ACK)
                                .await
                                .map(|_| ())
                                .map_err(|err| anyhow::anyhow!("{} rejected effort `{e}`: {err:#}", self.name))
                        })
                        .await?;
                }
            }
        }
        let _ = self.tx.send((self.generation, DriverMsg::Event(AgentEvent::Info { native_id: Some(self.session_id.clone()), model })));
        Ok(())
    }

    pub async fn prompt(&mut self, text: &str) -> Result<()> {
        {
            let mut s = self.state.lock().unwrap();
            s.wrote_text = false;
            s.inline_error = None;
            s.usage = None;
        }
        let (peer, tx, gen, sid, state) = (self.peer.clone(), self.tx.clone(), self.generation, self.session_id.clone(), self.state.clone());
        let params = json!({"sessionId": sid, "prompt": [{"type": "text", "text": text}]});
        // The reply is the end of the turn.
        tokio::spawn(async move {
            let res = peer.request("session/prompt", params, TURN).await;
            if let Some(msg) = finish_prompt(res, &state) {
                let _ = tx.send((gen, msg));
            }
        });
        Ok(())
    }

    pub async fn interrupt(&mut self) -> Result<()> {
        // Outstanding permission requests must be answered `cancelled`.
        let pending: Vec<(String, Value)> = self.approvals.lock().unwrap().drain().map(|(k, (id, _))| (k, id)).collect();
        for (key, id) in pending {
            let _ = self.peer.reply(&id, json!({"outcome": {"outcome": "cancelled"}})).await;
            let _ = self.tx.send((self.generation, DriverMsg::PermissionCancelled(key)));
        }
        self.peer.notify("session/cancel", json!({"sessionId": self.session_id})).await
    }

    pub async fn respond(&mut self, key: &str, decision: Decision) -> Result<()> {
        let Some((id, options)) = self.approvals.lock().unwrap().remove(key) else { return Ok(()) };
        let kinds: &[&str] = match decision {
            Decision::Allow => &["allow_once", "allow_always"],
            Decision::AllowSession => &["allow_always", "allow_once"],
            Decision::Deny => &["reject_once", "reject_always"],
        };
        let pick = kinds.iter().find_map(|k| options.iter().find(|o| o["kind"] == *k));
        let outcome = match pick.and_then(|o| o["optionId"].as_str()) {
            Some(opt) => json!({"outcome": {"outcome": "selected", "optionId": opt}}),
            None => json!({"outcome": {"outcome": "cancelled"}}),
        };
        self.peer.reply(&id, outcome).await
    }

    pub async fn shutdown(mut self) {
        kill_tree(&mut self.child).await;
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ModelSetter {
    ConfigOption(String),
    SetModel,
}

fn preferred_model_setter(opened: &Value) -> ModelSetter {
    if let Some(cid) = config_option(opened, "model").and_then(|o| o["id"].as_str()) {
        return ModelSetter::ConfigOption(cid.to_string());
    }
    if opened["models"].is_object() && opened.get("configOptions").is_none() {
        return ModelSetter::SetModel;
    }
    ModelSetter::ConfigOption("model".into())
}

async fn set_acp_model(
    peer: &Peer,
    agent_name: &str,
    session_id: &str,
    opened: &Value,
    is_resume: bool,
    model: &str,
) -> Result<()> {
    let first = preferred_model_setter(opened);
    let can_try_both = opened["models"].is_object() || is_resume;
    let call = |setter: &ModelSetter| match setter {
        ModelSetter::ConfigOption(cid) => peer.request(
            "session/set_config_option",
            json!({"sessionId": session_id, "configId": cid, "value": model}),
            ACK,
        ),
        ModelSetter::SetModel => peer.request(
            "session/set_model",
            json!({"sessionId": session_id, "modelId": model}),
            ACK,
        ),
    };
    match call(&first).await {
        Ok(_) => Ok(()),
        Err(first_err) if can_try_both => {
            let fallback = match &first {
                ModelSetter::ConfigOption(_) => ModelSetter::SetModel,
                ModelSetter::SetModel => ModelSetter::ConfigOption("model".into()),
            };
            match call(&fallback).await {
                Ok(_) => Ok(()),
                Err(second_err) => bail!("{agent_name} rejected model `{model}`: {second_err:#} (after {first_err:#})"),
            }
        }
        Err(e) => bail!("{agent_name} rejected model `{model}`: {e:#}"),
    }
}

fn current_model(opened: &Value) -> Option<String> {
    opened["configOptions"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|o| o["category"] == "model")
        .and_then(|o| o["currentValue"].as_str().map(String::from))
        .or_else(|| opened["models"]["currentModelId"].as_str().map(String::from))
}

/// A session's config option of `category`, from its open reply.
fn config_option<'a>(opened: &'a Value, category: &str) -> Option<&'a Value> {
    opened["configOptions"].as_array().into_iter().flatten().find(|o| o["category"] == category)
}

/// The values of a select option, groups flattened, as (value, name).
fn option_values(opt: &Value) -> Vec<(&Value, &Value)> {
    let mut out = Vec::new();
    for o in opt["options"].as_array().into_iter().flatten() {
        if let Some(group) = o["options"].as_array() {
            out.extend(group.iter().map(|g| (&g["value"], &g["name"])));
        } else {
            out.push((&o["value"], &o["name"]));
        }
    }
    out
}

/// The `(configId, value, already_set)` that sets `effort` through the agent's
/// `thought_level` option: the same value, or for `max` (which agl's other
/// agents take) the highest one. None when the agent has no such option or
/// value.
fn thought_level(opened: &Value, effort: &str) -> Option<(String, String, bool)> {
    let opt = config_option(opened, "thought_level")?;
    let values: Vec<&str> = option_values(opt).into_iter().filter_map(|(v, _)| v.as_str()).collect();
    let value = values.iter().find(|v| **v == effort).or(if effort == "max" { values.last() } else { None })?;
    let already_set = opt["currentValue"].as_str() == Some(*value);
    Some((opt["id"].as_str()?.to_string(), value.to_string(), already_set))
}

/// Models offered by the agent, from a session's open reply, with the
/// efforts its `thought_level` option offers.
pub(crate) fn models_of(opened: &Value) -> Vec<Value> {
    let efforts: Option<Vec<&Value>> = config_option(opened, "thought_level").map(|o| option_values(o).into_iter().map(|(v, _)| v).collect());
    if let Some(opt) = config_option(opened, "model") {
        return option_values(opt)
            .into_iter()
            .map(|(id, name)| {
                let mut m = json!({"id": id, "name": name});
                if let Some(e) = &efforts {
                    m["efforts"] = json!(e);
                }
                m
            })
            .collect();
    }
    opened["models"]["availableModels"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|m| json!({"id": m["modelId"], "name": m["name"], "description": m["description"]}))
        .collect()
}

/// ACP errors often wrap the provider's JSON; keep the readable part.
fn clean_error(s: &str) -> String {
    let s = s.replace("\\n", " ").replace("\\\"", "\"");
    if let Some(i) = s.find("\"message\":") {
        let rest = &s[i + 10..];
        let rest = rest.trim_start_matches([' ', '"', '{', '\\']);
        let end = rest.find(['"', '\\']).unwrap_or(rest.len().min(300));
        let msg = &rest[..end];
        if !msg.is_empty() && !msg.starts_with('{') {
            return msg.to_string();
        }
    }
    s.chars().take(600).collect()
}

fn content_text(v: &Value) -> String {
    match v {
        Value::Array(items) => items.iter().map(content_text).filter(|s| !s.is_empty()).collect::<Vec<_>>().join("\n"),
        Value::Object(o) => {
            if let Some(t) = o.get("text").and_then(|t| t.as_str()) {
                return t.to_string();
            }
            if let Some(c) = o.get("content") {
                return content_text(c);
            }
            if o.get("type").and_then(|t| t.as_str()) == Some("diff") {
                return o.get("path").and_then(|p| p.as_str()).unwrap_or("diff").to_string();
            }
            String::new()
        }
        Value::String(s) => s.clone(),
        _ => String::new(),
    }
}

fn finish_prompt(res: Result<Value>, state: &Arc<Mutex<State>>) -> Option<DriverMsg> {
    let (usage, inline_error) = {
        let mut s = state.lock().unwrap();
        (s.usage.take(), s.inline_error.take().map(|(_, err)| err))
    };
    match res {
        Ok(r) => match r["stopReason"].as_str().unwrap_or("end_turn") {
            "end_turn" => {
                let usage = usage.or_else(|| r.get("usage").cloned());
                if let Some(err) = inline_error {
                    Some(DriverMsg::TurnDone { outcome: "failed".into(), error: Some(clean_error(&err)), usage, text: None })
                } else {
                    Some(DriverMsg::TurnDone { outcome: "completed".into(), error: None, usage, text: None })
                }
            }
            "cancelled" => Some(DriverMsg::TurnDone { outcome: "aborted".into(), error: None, usage, text: None }),
            other => Some(DriverMsg::TurnDone { outcome: "failed".into(), error: Some(format!("stopped: {other}")), usage, text: None }),
        },
        Err(e) if e.to_string().contains("process exited") => None,
        Err(e) => Some(DriverMsg::TurnDone { outcome: "failed".into(), error: Some(clean_error(&e.to_string())), usage, text: None }),
    }
}

const GRPC_CODES: &[&str] = &[
    "CANCELLED",
    "UNKNOWN",
    "INVALID_ARGUMENT",
    "DEADLINE_EXCEEDED",
    "NOT_FOUND",
    "ALREADY_EXISTS",
    "PERMISSION_DENIED",
    "RESOURCE_EXHAUSTED",
    "FAILED_PRECONDITION",
    "ABORTED",
    "OUT_OF_RANGE",
    "UNIMPLEMENTED",
    "INTERNAL",
    "UNAVAILABLE",
    "DATA_LOSS",
    "UNAUTHENTICATED",
];

fn has_code_tag(s: &str) -> bool {
    let mut rest = s;
    while let Some(i) = rest.find("(code ") {
        let after = &rest[i + 6..];
        let digits = after.strip_prefix('-').unwrap_or(after);
        let n = digits.bytes().take_while(|b| b.is_ascii_digit()).count();
        if n > 0 && digits[n..].starts_with(')') {
            return true;
        }
        rest = after;
    }
    false
}

/// Recognize Antigravity's `\n⚠ <error>\n` inline failure banner without
/// matching ordinary single-line warnings an assistant might write.
fn antigravity_inline_error(text: &str) -> Option<String> {
    let trimmed = text.trim();
    let after_icon = trimmed.strip_prefix('⚠')?;
    let after_vs = after_icon.strip_prefix('\u{fe0f}').unwrap_or(after_icon);
    if !after_vs.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    let body = after_vs.trim();
    if body.is_empty() || body.contains('\n') || body.contains('\r') {
        return None;
    }
    let is_grpc = GRPC_CODES.iter().any(|code| {
        body.strip_prefix(code)
            .is_some_and(|r| r.starts_with(':') || r.starts_with(" ("))
    });
    let low = body.to_ascii_lowercase();
    let is_runtime_err = is_grpc
        || has_code_tag(body)
        || [
            "agent executor error:",
            "generating and executing:",
            "transport error",
            "json-rpc error:",
            "stdiorpc:",
            "request failed",
            "stream failed",
            "network error",
            "authentication failed",
            "auth failed",
            "not logged in",
            "login required",
            "out of ai credits",
            "quota exceeded",
            "rate limit",
        ]
        .iter()
        .any(|p| low.starts_with(p))
        || ["context deadline exceeded", "connection reset by peer", "unexpected eof"]
            .iter()
            .any(|p| low.contains(p));
    is_runtime_err.then(|| body.to_string())
}

fn flush_held_error(s: &mut State, out: &mut Vec<DriverMsg>) {
    if let Some((raw, _)) = s.inline_error.take() {
        s.wrote_text = true;
        out.push(DriverMsg::Event(AgentEvent::TextDelta { text: raw, phase: None }));
    }
}

fn map_update(u: &Value, state: &Arc<Mutex<State>>) -> Vec<DriverMsg> {
    let mut s = state.lock().unwrap();
    if !s.live {
        return vec![];
    }
    let ev = |e: AgentEvent| vec![DriverMsg::Event(e)];
    match u["sessionUpdate"].as_str().unwrap_or("") {
        "agent_message_chunk" => {
            let t = content_text(&u["content"]);
            if t.is_empty() {
                return vec![];
            }
            let mut out = Vec::new();
            flush_held_error(&mut s, &mut out);
            if s.is_antigravity {
                if let Some(err) = antigravity_inline_error(&t) {
                    s.inline_error = Some((t, err));
                    return out;
                }
            }
            s.wrote_text = true;
            out.push(DriverMsg::Event(AgentEvent::TextDelta { text: t, phase: None }));
            out
        }
        "agent_thought_chunk" => ev(AgentEvent::Reasoning { text: content_text(&u["content"]) }),
        "tool_call" => {
            let id = u["toolCallId"].as_str().unwrap_or_default().to_string();
            if !s.started_tools.insert(id.clone()) {
                return vec![];
            }
            let mut out = Vec::new();
            flush_held_error(&mut s, &mut out);
            if s.wrote_text {
                s.wrote_text = false;
                out.push(DriverMsg::Event(AgentEvent::TextDelta { text: "\n\n".into(), phase: None }));
            }
            let name = u["title"].as_str().or(u["kind"].as_str()).unwrap_or("tool").to_string();
            let input = u.get("rawInput").cloned().unwrap_or_else(|| json!({"kind": u["kind"], "locations": u["locations"]}));
            out.push(DriverMsg::Event(AgentEvent::ToolStart { call_id: id, name, input }));
            out
        }
        "tool_call_update" => {
            let id = u["toolCallId"].as_str().unwrap_or_default().to_string();
            match u["status"].as_str() {
                Some(st @ ("completed" | "failed")) => {
                    let mut out = Vec::new();
                    if s.started_tools.insert(id.clone()) {
                        out.push(DriverMsg::Event(AgentEvent::ToolStart {
                            call_id: id.clone(),
                            name: u["title"].as_str().unwrap_or("tool").to_string(),
                            input: u.get("rawInput").cloned().unwrap_or(Value::Null),
                        }));
                    }
                    let (mut output, mut images) = split_content(&u["content"], s.limit);
                    if output.is_empty() && images.is_empty() {
                        (output, images) = split_content(&u["rawOutput"], s.limit);
                    }
                    out.push(DriverMsg::Event(AgentEvent::ToolEnd { call_id: id, ok: st == "completed", output, images }));
                    out
                }
                _ => vec![],
            }
        }
        "plan" => ev(AgentEvent::Plan { entries: u["entries"].clone() }),
        "usage_update" => {
            s.usage = Some(u.clone());
            vec![]
        }
        _ => vec![],
    }
}

/// Models offered by an ACP agent: open a throwaway session, read them,
/// and close/delete it where the agent supports that.
pub async fn list_models(bin: &Path, def: &super::AgentDef) -> Result<Vec<Value>> {
    let mut spec = super::probe_spec(&def.id, super::Protocol::Acp);
    spec.def = def.clone();
    // A probe's throwaway session stays out of the person's history where
    // the agent cannot delete it.
    spec.agent_home = super::isolation::probe_home(def);
    let mut cmd = base_command(bin, &spec);
    cmd.args(&def.args);
    if let Some(home) = &spec.agent_home {
        cmd.args(super::isolation::args(def, home));
    }
    let mut child = cmd.spawn()?;
    let peer = Peer::new(child.stdin.take().unwrap(), "acp");
    let p = peer.clone();
    let reader = spawn_frame_reader(child.stdout.take().unwrap(), move |m| {
        if !p.route_reply(&m) {
            if let Some(id) = m.get("id").cloned() {
                let p = p.clone();
                tokio::spawn(async move {
                    let _ = p.reply_error(&id, -32601, "not supported").await;
                });
            }
        }
    });
    let result = async {
        let t = Duration::from_secs(30);
        let init = peer
            .request("initialize", json!({"protocolVersion": 1, "clientCapabilities": {}, "clientInfo": {"name": "agl", "version": crate::protocol::VERSION}}), t)
            .await?;
        let r = peer.request("session/new", json!({"cwd": std::env::temp_dir(), "mcpServers": []}), t).await?;
        let caps = &init["agentCapabilities"]["sessionCapabilities"];
        if let Some(sid) = r["sessionId"].as_str() {
            for m in ["session/delete", "session/close"] {
                let key = m.trim_start_matches("session/");
                if caps.get(key).is_some() {
                    let _ = peer.request(m, json!({"sessionId": sid}), Duration::from_secs(5)).await;
                    break;
                }
            }
        }
        anyhow::Ok(models_of(&r))
    }
    .await;
    reader.abort();
    kill_tree(&mut child).await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_session_updates() {
        let s = Arc::new(Mutex::new(State { live: true, limit: 1024, ..Default::default() }));
        let text = map_update(&json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "hi"}}), &s);
        assert!(matches!(&text[0], DriverMsg::Event(AgentEvent::TextDelta { text, .. }) if text == "hi"));

        let start = map_update(&json!({"sessionUpdate": "tool_call", "toolCallId": "t1", "title": "Bash", "rawInput": {"command": "ls"}}), &s);
        assert!(start.iter().any(|m| matches!(m, DriverMsg::Event(AgentEvent::ToolStart { call_id, .. }) if call_id == "t1")));
        assert!(map_update(&json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "in_progress"}), &s).is_empty());
        let end = map_update(&json!({"sessionUpdate": "tool_call_update", "toolCallId": "t1", "status": "failed",
            "content": [{"type": "content", "content": {"type": "text", "text": "denied"}}]}), &s);
        assert!(matches!(&end[0], DriverMsg::Event(AgentEvent::ToolEnd { ok: false, output, .. }) if output == "denied"));

        s.lock().unwrap().live = false;
        assert!(map_update(&json!({"sessionUpdate": "agent_message_chunk", "content": {"text": "replayed"}}), &s).is_empty(), "history replay is skipped");
    }

    #[test]
    fn reads_models_and_modes() {
        let opened = json!({"configOptions": [{"id": "model", "category": "model", "currentValue": "k3",
            "options": [{"value": "k3", "name": "K3"}, {"name": "group", "options": [{"value": "k2", "name": "K2"}]}]}]});
        let models = models_of(&opened);
        assert_eq!(models.len(), 2);
        assert_eq!(current_model(&opened).as_deref(), Some("k3"));
        let gemini = json!({"models": {"currentModelId": "auto", "availableModels": [{"modelId": "auto", "name": "Auto"}]}});
        assert_eq!(models_of(&gemini)[0]["id"], "auto");
        assert_eq!(modes_for("full")[0], "yolo");
        assert_eq!(modes_for("read_only")[0], "plan");
    }

    #[test]
    fn antigravity_thought_level_is_effort() {
        let opened = json!({"configOptions": [
            {"id": "model", "category": "model", "currentValue": "gemini-4-hydrogen",
             "options": [{"value": "gemini-4-hydrogen", "name": "Gemini 4 Hydrogen"}, {"value": "gemini-3.8-flash", "name": "Gemini 3.8 Flash"}]},
            {"id": "thought_level", "category": "thought_level", "currentValue": "high",
             "options": [{"value": "low", "name": "Low"}, {"value": "medium", "name": "Medium"}, {"value": "high", "name": "High"}, {"value": "xhigh", "name": "Extra"}]},
            {"id": "mode", "category": "mode", "currentValue": "default", "options": [{"value": "accept-edits", "name": "Accept edits"}]}]});
        let models = models_of(&opened);
        assert_eq!(models.len(), 2);
        assert_eq!(models[1]["efforts"], json!(["low", "medium", "high", "xhigh"]));
        assert_eq!(thought_level(&opened, "medium"), Some(("thought_level".into(), "medium".into(), false)));
        assert_eq!(thought_level(&opened, "high"), Some(("thought_level".into(), "high".into(), true)));
        assert_eq!(thought_level(&opened, "max"), Some(("thought_level".into(), "xhigh".into(), false)));
        assert_eq!(thought_level(&opened, "minimal"), None);
        assert_eq!(thought_level(&json!({}), "high"), None);
        assert_eq!(preferred_model_setter(&opened), ModelSetter::ConfigOption("model".into()));
        assert_eq!(
            preferred_model_setter(&json!({"models": {"currentModelId": "m1"}})),
            ModelSetter::SetModel,
        );
        assert_eq!(preferred_model_setter(&json!({})), ModelSetter::ConfigOption("model".into()));
        // Its modes: default, accept-edits, auto, plan.
        let ids = ["default", "accept-edits", "auto", "plan"];
        let pick = |a: &str| modes_for(a).iter().find(|m| ids.contains(m)).copied();
        assert_eq!((pick("full"), pick("edit"), pick("ask"), pick("read_only")), (Some("auto"), Some("accept-edits"), Some("default"), Some("plan")));
    }

    #[test]
    fn kiro_read_only_is_its_plan_mode() {
        // Kiro asks over ACP for every tool call whatever its `autopilot`
        // option says, so agl's own policy decides; of its modes only plan
        // is one of agl's levels.
        let ids = ["vibe", "spec", "quick-spec", "bug-fix", "plan", "autonomous"];
        let pick = |a: &str| modes_for(a).iter().find(|m| ids.contains(m)).copied();
        assert_eq!((pick("full"), pick("edit"), pick("ask"), pick("read_only")), (None, None, None, Some("plan")));
    }

    #[test]
    fn cleans_provider_errors() {
        let raw = r#"Internal error: {"error":{"message":"Permission denied: project suspended","code":403}}"#;
        assert_eq!(clean_error(raw), "Permission denied: project suspended");
    }

    #[test]
    fn turns_antigravity_inline_error_chunk_into_failed_turn() {
        let s = Arc::new(Mutex::new(State { live: true, is_antigravity: true, limit: 1024, ..Default::default() }));
        let chunk = json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {"type": "text", "text": "\n⚠ NOT_FOUND (code 404): Requested entity was not found.\n"}
        });
        assert!(map_update(&chunk, &s).is_empty(), "held back so clients do not render raw error as assistant reply");
        let done = finish_prompt(Ok(json!({"stopReason": "end_turn", "usage": {"used": 10}})), &s).unwrap();
        assert!(matches!(
            done,
            DriverMsg::TurnDone { outcome, error: Some(err), usage: Some(_), text: None }
                if outcome == "failed" && err == "NOT_FOUND (code 404): Requested entity was not found."
        ));

        // If more assistant text arrives after a held line, flush it verbatim rather than dropping text.
        assert!(map_update(&chunk, &s).is_empty());
        let follow = map_update(&json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "Continuing."}}), &s);
        assert_eq!(follow.len(), 2);
        let done_ok = finish_prompt(Ok(json!({"stopReason": "end_turn"})), &s).unwrap();
        assert!(matches!(done_ok, DriverMsg::TurnDone { outcome, error: None, .. } if outcome == "completed"));

        // Ordinary warning prose starting with ⚠ is never mistaken for a runtime failure.
        for benign in ["⚠ 注意：该操作不可逆，请先备份。", "⚠️ Warning: deprecated option", "⚠ NOTE: check config"] {
            let out = map_update(&json!({"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": benign}}), &s);
            assert_eq!(out.len(), 1, "benign warning `{benign}` must stream normally");
            let end = finish_prompt(Ok(json!({"stopReason": "end_turn"})), &s).unwrap();
            assert!(matches!(end, DriverMsg::TurnDone { outcome, error: None, .. } if outcome == "completed"));
        }
    }
}
