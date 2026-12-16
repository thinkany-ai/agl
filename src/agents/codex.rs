//! Codex over `codex app-server` (JSON-RPC, newline-delimited, stdio):
//! `initialize` -> `thread/start|resume` -> `turn/start` per prompt,
//! `turn/steer` mid-turn, `turn/completed` ends the turn. Approval server
//! requests become permission requests.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use tokio::process::Child;

use super::rpc::Peer;
use super::{
    base64_image, base_command, clip, file_image, kill_tree, label_is_recommended, split_content,
    spawn_frame_reader, spawn_stderr_tail, track, Decision, DriverMsg, DriverTx, PermissionAsk,
    QuestionAsk, SpawnSpec,
};
use crate::protocol::{AgentEvent, QuestionItem, QuestionOption};

const ACK: Duration = Duration::from_secs(60);

/// Concurrent first `initialize` on one CODEX_HOME races on its SQLite state
/// (openai/codex#50290), so handshakes are serialized.
static HANDSHAKE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Default)]
struct TurnState {
    thread_id: Option<String>,
    turn_id: Option<String>,
    last_error: Option<String>,
    usage: Option<Value>,
    wrote_text: bool,
    limit: usize,
    /// Agent message ids Codex marked `phase: commentary` (interim updates).
    commentary: std::collections::HashSet<String>,
    /// Answer messages (not commentary) completed since the turn's last tool call.
    answer: Vec<String>,
}

enum Approval {
    /// v2: {decision: accept|acceptForSession|decline}
    V2(Value),
    /// legacy v1: {decision: approved|approved_for_session|denied}
    V1(Value),
    /// MCP elicitation without a form: {action: accept|decline}, plus the
    /// `_meta.persist` scopes the request offers (e.g. "session", "always").
    Elicitation(Value, Vec<String>),
}

type Approvals = Arc<Mutex<HashMap<String, Approval>>>;
type Questions = Arc<Mutex<HashMap<String, Value>>>;

pub struct CodexDriver {
    child: Child,
    peer: Peer,
    state: Arc<Mutex<TurnState>>,
    approvals: Approvals,
    questions: Questions,
    thread_id: String,
}

fn parse_codex_questions(params: &Value) -> Vec<QuestionItem> {
    let Some(arr) = params["questions"].as_array() else {
        return Vec::new();
    };
    arr.iter()
        .enumerate()
        .filter_map(|(ix, q)| {
            let prompt = q["question"]
                .as_str()
                .or_else(|| q["prompt"].as_str())?
                .trim()
                .to_string();
            if prompt.is_empty() {
                return None;
            }
            let id = q["id"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .unwrap_or_else(|| format!("q{}", ix + 1));
            let header = q["header"]
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(String::from);
            let multi_select = q["multiSelect"]
                .as_bool()
                .or_else(|| q["multi_select"].as_bool())
                .unwrap_or(false);
            let options: Vec<QuestionOption> = q["options"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|o| {
                    let label = o["label"].as_str()?.trim().to_string();
                    if label.is_empty() {
                        return None;
                    }
                    let description = o["description"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(String::from);
                    let recommended = o["recommended"]
                        .as_bool()
                        .unwrap_or_else(|| label_is_recommended(&label));
                    Some(QuestionOption { label, description, recommended })
                })
                .collect();
            if options.is_empty() {
                return None;
            }
            Some(QuestionItem {
                id,
                header,
                prompt,
                options,
                multi_select,
            })
        })
        .collect()
}

const TOOL_ITEMS: &[&str] = &["commandExecution", "fileChange", "mcpToolCall", "webSearch", "dynamicToolCall", "imageView", "imageGeneration"];

/// The text output of a built-in (non-MCP) tool item.
fn tool_text(ty: &str, item: &Value, status: &str) -> String {
    match ty {
        "commandExecution" => item["aggregatedOutput"].as_str().unwrap_or_default().to_string(),
        "fileChange" => item["changes"]
            .as_array()
            .map(|c| c.iter().filter_map(|x| x["path"].as_str()).collect::<Vec<_>>().join("\n"))
            .unwrap_or_default(),
        _ => status.to_string(),
    }
}

fn thread_params(spec: &SpawnSpec) -> Value {
    let (sandbox, approval) = match spec.access.as_str() {
        // `never` would also make Codex decline Computer Use's per-app
        // confirmations (MCP elicitations), so native app and browser control
        // could never work. Ask for nothing else, but let those through: the
        // session's `full` policy answers them without the user.
        "full" => (
            "danger-full-access",
            json!({"granular": {"sandbox_approval": false, "rules": false, "skill_approval": false, "request_permissions": false, "mcp_elicitations": true}}),
        ),
        // Workspace-scoped unattended mode: writes stay inside cwd (and Codex's
        // workspace-write sandbox protects .git / out-of-tree paths) without
        // stalling headless sessions on interactive approval prompts.
        "auto" => (
            "workspace-write",
            json!({"granular": {"sandbox_approval": false, "rules": false, "skill_approval": false, "request_permissions": false, "mcp_elicitations": false}}),
        ),
        "read_only" => ("read-only", json!("never")),
        "edit" => ("workspace-write", json!("on-request")),
        _ => ("workspace-write", json!("untrusted")),
    };
    let mut config = json!({});
    if sandbox == "workspace-write" {
        config["sandbox_workspace_write.network_access"] = json!(true);
    }
    if let Some(e) = &spec.effort {
        config["model_reasoning_effort"] = json!(e);
    }
    let mut p = json!({"cwd": spec.cwd.display().to_string(), "sandbox": sandbox, "approvalPolicy": approval, "config": config});
    // Always repeat the model: thread/resume otherwise reverts to config.toml's.
    if let Some(m) = &spec.model {
        p["model"] = json!(m);
    }
    // Repeated on resume too, like the model.
    if let Some(text) = &spec.instructions {
        p["developerInstructions"] = json!(text);
    }
    p
}

fn app_server(bin: &Path, spec: &SpawnSpec) -> tokio::process::Command {
    let mut cmd = base_command(bin, spec);
    // notify=[] keeps the user's desktop notification hook from firing per turn.
    cmd.args(["app-server", "-c", "notify=[]", "--listen", "stdio://"]);
    if let Some(home) = &spec.agent_home {
        cmd.args(super::isolation::args(&spec.def, home));
    }
    // Last, as separate argv entries (no shell): e.g. `-c key=value`.
    cmd.args(&spec.extra_args);
    cmd
}

async fn handshake(peer: &Peer) -> Result<()> {
    let _guard = HANDSHAKE.lock().await;
    peer.request(
        "initialize",
        json!({"clientInfo": {"name": "agl", "title": "agl", "version": crate::protocol::VERSION}, "capabilities": {"experimentalApi": true}}),
        ACK,
    )
    .await?;
    peer.notify("initialized", json!({})).await
}

impl CodexDriver {
    pub(super) async fn spawn(bin: &Path, spec: &SpawnSpec, tx: DriverTx, tracker: &mut super::OpenTracker) -> Result<Self> {
        let mut child = tracker.record_sync("spawn", || {
            app_server(bin, spec).spawn().with_context(|| format!("spawn {}", bin.display()))
        })?;
        if let Some(pid) = child.id() {
            track(pid);
        }
        let peer = Peer::new(child.stdin.take().unwrap(), "codex");
        let stdout = child.stdout.take().unwrap();
        let tail = spawn_stderr_tail(child.stderr.take().unwrap());
        let state = Arc::new(Mutex::new(TurnState { limit: spec.tool_output_limit, ..Default::default() }));
        let approvals: Approvals = Arc::default();
        let questions: Questions = Arc::default();

        let gen = spec.generation;
        let (p, st, ap, qs, t2) = (peer.clone(), state.clone(), approvals.clone(), questions.clone(), tx.clone());
        let reader = spawn_frame_reader(stdout, move |msg| {
            if p.route_reply(&msg) {
                return;
            }
            let method = msg["method"].as_str().unwrap_or_default().to_string();
            let params = &msg["params"];
            if let Some(id) = msg.get("id").cloned() {
                server_request(&p, &ap, &qs, &t2, gen, id, &method, params);
            } else if method == "serverRequest/resolved" {
                let key = params["requestId"].to_string();
                if ap.lock().unwrap().remove(&key).is_some() {
                    let _ = t2.send((gen, DriverMsg::PermissionCancelled(key.clone())));
                }
                if qs.lock().unwrap().remove(&key).is_some() {
                    let _ = t2.send((gen, DriverMsg::QuestionCancelled(key)));
                }
            } else {
                for out in map_notification(&method, params, &st) {
                    let _ = t2.send((gen, out));
                }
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

        let mut d = CodexDriver { child, peer, state, approvals, questions, thread_id: String::new() };
        let res = match d.open(spec, tracker).await {
            Ok(r) => r,
            Err(e) => {
                kill_tree(&mut d.child).await;
                return Err(e);
            }
        };
        let thread_id = res["thread"]["id"].as_str().unwrap_or_default().to_string();
        d.state.lock().unwrap().thread_id = Some(thread_id.clone());
        d.thread_id = thread_id.clone();
        let _ = tx.send((gen, DriverMsg::NativeId(thread_id.clone())));
        let _ = tx.send((gen, DriverMsg::Event(AgentEvent::Info { native_id: Some(thread_id), model: res["model"].as_str().map(String::from) })));
        Ok(d)
    }

    async fn open(&mut self, spec: &SpawnSpec, tracker: &mut super::OpenTracker) -> Result<Value> {
        tracker.record("initialize", handshake(&self.peer)).await?;
        let mut params = thread_params(spec);
        if let Some(id) = &spec.resume {
            params["threadId"] = json!(id);
            params["excludeTurns"] = json!(true);
            return tracker
                .record("resume", async {
                    // A just-killed predecessor may still hold the thread briefly.
                    let mut attempt = 0;
                    loop {
                        match self.peer.request("thread/resume", params.clone(), ACK).await {
                            Ok(r) => {
                                if r["thread"]["id"].as_str() != Some(id) {
                                    bail!("codex resumed a different thread than {id}");
                                }
                                return Ok(r);
                            }
                            Err(e) if e.to_string().contains("active writer") && attempt < 3 => {
                                attempt += 1;
                                tokio::time::sleep(Duration::from_millis(500 * attempt)).await;
                            }
                            Err(e) => return Err(e.context(format!("resume codex thread {id}"))),
                        }
                    }
                })
                .await;
        }
        if spec.ephemeral {
            // No rollout on disk; the thread cannot be resumed later.
            params["ephemeral"] = json!(true);
        }
        tracker
            .record("thread_start", async {
                let r = self.peer.request("thread/start", params, ACK).await?;
                if r["thread"]["id"].as_str().is_none() {
                    bail!("codex returned no thread id");
                }
                Ok(r)
            })
            .await
    }

    pub async fn prompt(&mut self, text: &str) -> Result<()> {
        {
            let mut s = self.state.lock().unwrap();
            s.last_error = None;
            s.wrote_text = false;
            s.answer.clear();
        }
        let res = self
            .peer
            .request("turn/start", json!({"threadId": self.thread_id, "input": [{"type": "text", "text": text, "text_elements": []}]}), ACK)
            .await?;
        if let Some(id) = res["turn"]["id"].as_str() {
            self.state.lock().unwrap().turn_id = Some(id.to_string());
        }
        Ok(())
    }

    pub async fn steer(&mut self, text: &str) -> Result<()> {
        let turn = self.state.lock().unwrap().turn_id.clone();
        let Some(turn_id) = turn else { bail!("no active turn") };
        self.peer
            .request(
                "turn/steer",
                json!({"threadId": self.thread_id, "expectedTurnId": turn_id, "input": [{"type": "text", "text": text, "text_elements": []}]}),
                ACK,
            )
            .await?;
        Ok(())
    }

    pub async fn interrupt(&mut self) -> Result<()> {
        let turn = self.state.lock().unwrap().turn_id.clone();
        let Some(turn_id) = turn else { bail!("no active turn") };
        self.peer.request("turn/interrupt", json!({"threadId": self.thread_id, "turnId": turn_id}), ACK).await?;
        Ok(())
    }

    pub async fn respond(&mut self, key: &str, decision: Decision) -> Result<()> {
        let Some(kind) = self.approvals.lock().unwrap().remove(key) else { return Ok(()) };
        let (id, result) = match kind {
            Approval::V2(id) => (
                id,
                json!({"decision": match decision { Decision::Allow => "accept", Decision::AllowSession => "acceptForSession", Decision::Deny => "decline" }}),
            ),
            Approval::V1(id) => (
                id,
                json!({"decision": match decision { Decision::Allow => "approved", Decision::AllowSession => "approved_for_session", Decision::Deny => "denied" }}),
            ),
            Approval::Elicitation(id, persist) => (
                id,
                match decision {
                    Decision::Deny => json!({"action": "decline", "content": null}),
                    // Computer use asks once per app; remember the answer for the session.
                    Decision::AllowSession if persist.iter().any(|p| p == "session") => {
                        json!({"action": "accept", "content": {}, "_meta": {"persist": "session"}})
                    }
                    _ => json!({"action": "accept", "content": {}}),
                },
            ),
        };
        self.peer.reply(&id, result).await
    }

    pub async fn respond_question(
        &mut self,
        key: &str,
        answers: Option<HashMap<String, Vec<String>>>,
    ) -> Result<()> {
        let Some(id) = self.questions.lock().unwrap().remove(key) else {
            return Ok(());
        };
        let mut ans_obj = serde_json::Map::new();
        if let Some(map) = answers {
            for (q_id, vals) in map {
                ans_obj.insert(q_id, json!({"answers": vals}));
            }
        }
        self.peer.reply(&id, json!({"answers": Value::Object(ans_obj)})).await
    }

    pub async fn shutdown(mut self) {
        kill_tree(&mut self.child).await;
    }
}

#[allow(clippy::too_many_arguments)]
fn server_request(p: &Peer, ap: &Approvals, qs: &Questions, tx: &DriverTx, gen: u64, id: Value, method: &str, params: &Value) {
    let key = id.to_string();
    let ask = |tool: &str, title: String, kind: Approval| {
        ap.lock().unwrap().insert(key.clone(), kind);
        let _ = tx.send((
            gen,
            DriverMsg::Permission(PermissionAsk {
                key: key.clone(),
                tool: tool.into(),
                title,
                input: params.clone(),
                options: vec!["allow".into(), "allow_session".into(), "deny".into()],
            }),
        ));
    };
    match method {
        "item/commandExecution/requestApproval" => {
            let title = params["command"].as_str().or(params["reason"].as_str()).unwrap_or("run a command").to_string();
            ask("shell", title, Approval::V2(id));
        }
        "item/fileChange/requestApproval" => {
            let title = params["reason"].as_str().unwrap_or("edit files").to_string();
            ask("edit", title, Approval::V2(id));
        }
        "execCommandApproval" => {
            let cmd = params["command"].as_array().map(|a| a.iter().filter_map(|x| x.as_str()).collect::<Vec<_>>().join(" ")).unwrap_or_default();
            ask("shell", cmd, Approval::V1(id));
        }
        "applyPatchApproval" => ask("edit", "apply a patch".into(), Approval::V1(id)),
        "mcpServer/elicitation/request"
            // Only plain confirmations can be answered with allow/deny.
            if params["requestedSchema"]["properties"].as_object().map(|o| o.is_empty()).unwrap_or(true) =>
        {
            let server = params["serverName"].as_str().unwrap_or("mcp");
            let msg = params["message"].as_str().unwrap_or("confirm").to_string();
            let persist = params["_meta"]["persist"]
                .as_array()
                .map(|p| p.iter().filter_map(|s| s.as_str().map(String::from)).collect())
                .unwrap_or_default();
            ask(&format!("mcp:{server}"), msg, Approval::Elicitation(id, persist));
        }
        "item/tool/requestUserInput" => {
            let parsed = parse_codex_questions(params);
            if !parsed.is_empty() {
                qs.lock().unwrap().insert(key.clone(), id);
                let _ = tx.send((gen, DriverMsg::Question(QuestionAsk { key, questions: parsed })));
            } else {
                let p = p.clone();
                tokio::spawn(async move {
                    let _ = p.reply(&id, json!({"answers": {}})).await;
                });
            }
        }
        _ => {
            let p = p.clone();
            let result = match method {
                "mcpServer/elicitation/request" => Some(json!({"action": "decline", "content": null})),
                "currentTime/read" => Some(json!({"currentTimeAt": crate::protocol::now_ms() / 1000})),
                _ => None,
            };
            // Never leave the server waiting on a request nobody can answer.
            tokio::spawn(async move {
                let _ = match result {
                    Some(r) => p.reply(&id, r).await,
                    None => p.reply_error(&id, -32601, "unsupported headless request").await,
                };
            });
        }
    }
}

fn map_notification(method: &str, p: &Value, state: &Arc<Mutex<TurnState>>) -> Vec<DriverMsg> {
    let mut s = state.lock().unwrap();
    // Only the root thread; child threads (subagents) carry their own ids.
    if let (Some(root), Some(tid)) = (&s.thread_id, p["threadId"].as_str()) {
        if root != tid {
            return vec![];
        }
    }
    let ev = |e: AgentEvent| vec![DriverMsg::Event(e)];
    match method {
        "item/agentMessage/delta" => {
            s.wrote_text = true;
            let phase = p["itemId"].as_str().filter(|id| s.commentary.contains(*id)).map(|_| "commentary".to_string());
            ev(AgentEvent::TextDelta { text: p["delta"].as_str().unwrap_or_default().into(), phase })
        }
        m if m.starts_with("item/reasoning/") && m.ends_with("Delta") => {
            ev(AgentEvent::Reasoning { text: p["delta"].as_str().unwrap_or_default().into() })
        }
        "item/started" => {
            let item = &p["item"];
            let ty = item["type"].as_str().unwrap_or_default();
            if ty == "agentMessage" {
                let commentary = item["phase"].as_str() == Some("commentary");
                if let (true, Some(id)) = (commentary, item["id"].as_str()) {
                    s.commentary.insert(id.to_string());
                }
                if s.wrote_text {
                    let phase = commentary.then(|| "commentary".to_string());
                    return ev(AgentEvent::TextDelta { text: "\n\n".into(), phase });
                }
                return vec![];
            }
            if !TOOL_ITEMS.contains(&ty) {
                return vec![];
            }
            s.answer.clear();
            let (name, input) = match ty {
                "commandExecution" => ("shell".to_string(), json!({"command": item["command"], "cwd": item["cwd"]})),
                "fileChange" => ("edit".to_string(), json!({"changes": item["changes"]})),
                "mcpToolCall" => (
                    format!("{}.{}", item["server"].as_str().unwrap_or("mcp"), item["tool"].as_str().unwrap_or("tool")),
                    item["arguments"].clone(),
                ),
                "dynamicToolCall" => (
                    format!("{}.{}", item["namespace"].as_str().unwrap_or("tool"), item["tool"].as_str().unwrap_or("call")),
                    item["arguments"].clone(),
                ),
                "imageGeneration" => ("image_generation".to_string(), json!({"prompt": item["revisedPrompt"]})),
                _ => (ty.to_string(), item.clone()),
            };
            ev(AgentEvent::ToolStart { call_id: item["id"].as_str().unwrap_or_default().into(), name, input })
        }
        "item/completed" => {
            let item = &p["item"];
            let ty = item["type"].as_str().unwrap_or_default();
            if ty == "agentMessage" {
                let commentary = item["phase"].as_str() == Some("commentary") || item["id"].as_str().is_some_and(|id| s.commentary.contains(id));
                if let (false, Some(text)) = (commentary, item["text"].as_str().filter(|t| !t.trim().is_empty())) {
                    s.answer.push(text.to_string());
                }
                return vec![];
            }
            if !TOOL_ITEMS.contains(&ty) {
                return vec![];
            }
            let status = item["status"].as_str().unwrap_or("completed");
            let exit_ok = item["exitCode"].as_i64().map(|c| c == 0).unwrap_or(true);
            let (output, images) = match ty {
                // MCP results carry text and images (computer-use screenshots).
                "mcpToolCall" | "dynamicToolCall" => {
                    let result = if item["result"].is_null() { &item["contentItems"] } else { &item["result"] };
                    let (text, images) = split_content(result, s.limit);
                    let text = match (text.is_empty(), item["error"]["message"].as_str()) {
                        (true, Some(err)) => err.to_string(),
                        _ => text,
                    };
                    (text, images)
                }
                // The generated image comes inline; codex also saves it to disk.
                "imageGeneration" => {
                    let saved = item["savedPath"].as_str();
                    let image = item["result"]
                        .as_str()
                        .and_then(base64_image)
                        .or_else(|| saved.and_then(|p| file_image(Path::new(p))));
                    let text = match item["failure"]["type"].as_str() {
                        Some(failure) => failure.to_string(),
                        None => saved.or(item["revisedPrompt"].as_str()).unwrap_or(status).to_string(),
                    };
                    (text, image.into_iter().collect())
                }
                "imageView" => {
                    let path = item["path"].as_str().unwrap_or_default();
                    (path.to_string(), file_image(Path::new(path)).into_iter().collect())
                }
                _ => (tool_text(ty, item, status), Vec::new()),
            };
            let ok = match ty {
                "imageGeneration" => item["failure"].is_null() && status != "failed",
                _ => status == "completed" && exit_ok,
            };
            ev(AgentEvent::ToolEnd {
                call_id: item["id"].as_str().unwrap_or_default().into(),
                ok,
                output: clip(&output, s.limit),
                images,
            })
        }
        "turn/started" => {
            s.turn_id = p["turn"]["id"].as_str().map(String::from);
            vec![]
        }
        "thread/tokenUsage/updated" => {
            s.usage = Some(p["tokenUsage"].clone());
            vec![]
        }
        "error" => {
            let msg = p["error"]["message"].as_str().or(p["message"].as_str()).unwrap_or("error").to_string();
            if p["willRetry"].as_bool().unwrap_or(false) {
                return ev(AgentEvent::Retrying { message: msg });
            }
            s.last_error = Some(msg);
            vec![]
        }
        "turn/completed" => {
            s.turn_id = None;
            s.commentary.clear();
            let turn = &p["turn"];
            let (outcome, error) = match turn["status"].as_str() {
                Some("completed") => ("completed", None),
                Some("interrupted") => ("aborted", None),
                _ => ("failed", turn["error"]["message"].as_str().map(String::from).or(s.last_error.take())),
            };
            let answer = std::mem::take(&mut s.answer);
            let text = (outcome == "completed" && !answer.is_empty()).then(|| answer.join("\n\n"));
            vec![DriverMsg::TurnDone { outcome: outcome.into(), error, usage: s.usage.take(), text }]
        }
        _ => vec![],
    }
}

/// `model/list` from a short-lived app-server (no thread is created).
/// Capabilities from `codex features list` (`<name> <stage> <enabled>` per
/// line): image generation, the browser and Computer Use when their flags
/// are on. The browser and Computer Use flags are on in every build, but the
/// tools come from plugins the desktop app installs into CODEX_HOME, so those
/// two also need an enabled, installed plugin (a CLI-only machine has none).
/// Neither says the OS granted Screen Recording / Accessibility or that a
/// browser is reachable.
pub(crate) async fn capabilities(bin: &Path) -> Vec<String> {
    let Some(out) = super::run_capture(bin, &["features", "list"], Duration::from_secs(8)).await else {
        return Vec::new();
    };
    let plugins = installed_plugins(&codex_home());
    parse_capabilities(&out).into_iter().filter(|c| plugin_backed(c, &plugins)).collect()
}

fn codex_home() -> PathBuf {
    crate::shellenv::var("CODEX_HOME").map(PathBuf::from).unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".codex"))
}

/// Whether a capability's tools are loaded: the plugin-backed ones need one
/// of their plugins.
fn plugin_backed(cap: &str, plugins: &[String]) -> bool {
    let needs: &[&str] = match cap {
        "computer_use" => &["computer-use"],
        "browser" => &["browser", "chrome"],
        _ => return true,
    };
    needs.iter().any(|n| plugins.iter().any(|p| p == n))
}

/// Plugins enabled in `config.toml` (`[plugins."<name>@<marketplace>"]` with
/// `enabled = true`) whose files are in the plugin cache.
fn installed_plugins(home: &Path) -> Vec<String> {
    let config = std::fs::read_to_string(home.join("config.toml")).unwrap_or_default();
    let mut found = Vec::new();
    let mut current: Option<(String, String)> = None;
    for line in config.lines().map(str::trim) {
        if line.starts_with('[') {
            current = line
                .strip_prefix("[plugins.\"")
                .and_then(|r| r.strip_suffix("\"]"))
                .and_then(|id| id.split_once('@'))
                .map(|(n, m)| (n.to_string(), m.to_string()));
            continue;
        }
        let Some((name, market)) = &current else { continue };
        let Some((k, v)) = line.split_once('=') else { continue };
        let v = v.split('#').next().unwrap_or_default().trim();
        if k.trim() == "enabled" && v == "true" && home.join("plugins/cache").join(market).join(name).is_dir() && !found.contains(name) {
            found.push(name.clone());
        }
    }
    found
}

fn parse_capabilities(out: &str) -> Vec<String> {
    let mut caps = Vec::new();
    for line in out.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        let (Some(name), Some(&"true")) = (cols.first(), cols.last()) else { continue };
        let cap = match *name {
            "image_generation" => "image_generation",
            "browser_use" => "browser",
            "computer_use" => "computer_use",
            _ => continue,
        };
        if !caps.iter().any(|c| c == cap) {
            caps.push(cap.to_string());
        }
    }
    caps
}

pub async fn list_models(bin: &Path) -> Result<Vec<Value>> {
    let spec = super::probe_spec("codex", super::Protocol::Codex);
    let mut child = app_server(bin, &spec).spawn()?;
    let peer = Peer::new(child.stdin.take().unwrap(), "codex");
    let p = peer.clone();
    let reader = spawn_frame_reader(child.stdout.take().unwrap(), move |m| {
        p.route_reply(&m);
    });
    let result = async {
        handshake(&peer).await?;
        let mut models = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..20 {
            let r = peer.request("model/list", json!({"limit": 100, "cursor": cursor}), Duration::from_secs(20)).await?;
            for m in r["data"].as_array().into_iter().flatten() {
                if m["hidden"].as_bool().unwrap_or(false) {
                    continue;
                }
                let efforts: Vec<Value> = m["supportedReasoningEfforts"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|e| e.get("reasoningEffort").cloned().unwrap_or(e.clone()))
                    .collect();
                models.push(json!({
                    "id": m["model"].as_str().or(m["id"].as_str()),
                    "name": m["displayName"],
                    "description": m["description"],
                    "default": m["isDefault"],
                    "efforts": efforts,
                    "default_effort": m["defaultReasoningEffort"],
                }));
            }
            let next = r["nextCursor"].as_str().map(String::from);
            if next.is_none() || next == cursor {
                break;
            }
            cursor = next;
        }
        anyhow::Ok(models)
    }
    .await;
    reader.abort();
    kill_tree(&mut child).await;
    result
}

#[cfg(test)]
mod tests {
    #[test]
    fn capabilities_from_feature_flags() {
        let out = "apps                                     stable             true\n\
browser_use                              stable             true\n\
computer_use                             stable             true\n\
image_generation                         stable             true\n\
image_detail_original                    removed            false\n\
standalone_web_search                    under development  false\n";
        assert_eq!(super::parse_capabilities(out), vec!["browser", "computer_use", "image_generation"]);
        let off = "image_generation                         stable             false\nbrowser_use stable false\n";
        assert!(super::parse_capabilities(off).is_empty());
        assert!(super::parse_capabilities("").is_empty());
    }

    #[test]
    fn browser_and_computer_use_need_their_plugins() {
        let home = std::env::temp_dir().join(format!("agl-codex-home-{}", uuid::Uuid::new_v4()));
        let cache = home.join("plugins/cache/openai-bundled");
        for p in ["computer-use", "chrome"] {
            std::fs::create_dir_all(cache.join(p).join("1.0")).unwrap();
        }
        // A CLI-only machine: flags on, no plugins.
        assert!(super::installed_plugins(&home).is_empty());
        std::fs::write(
            home.join("config.toml"),
            "model = \"x\"\n\n[plugins.\"computer-use@openai-bundled\"]\nenabled = true # on\n\n\
             [plugins.\"chrome@openai-bundled\"]\nenabled = false\n\n\
             [plugins.\"browser@openai-bundled\"]\nenabled = true\n",
        )
        .unwrap();
        // chrome is disabled, browser is enabled but not installed.
        let plugins = super::installed_plugins(&home);
        assert_eq!(plugins, vec!["computer-use"]);
        let caps: Vec<_> = ["browser", "computer_use", "image_generation"].into_iter().filter(|c| super::plugin_backed(c, &plugins)).collect();
        assert_eq!(caps, vec!["computer_use", "image_generation"]);
        assert!(!super::plugin_backed("computer_use", &[]));
        std::fs::remove_dir_all(home).unwrap();
    }

    use super::*;

    fn state() -> Arc<Mutex<TurnState>> {
        Arc::new(Mutex::new(TurnState { thread_id: Some("t1".into()), limit: 1024, ..Default::default() }))
    }

    fn events(msgs: Vec<DriverMsg>) -> Vec<AgentEvent> {
        msgs.into_iter().filter_map(|m| if let DriverMsg::Event(e) = m { Some(e) } else { None }).collect()
    }

    #[test]
    fn maps_a_turn() {
        let s = state();
        let ev = events(map_notification("item/agentMessage/delta", &json!({"threadId": "t1", "delta": "hi"}), &s));
        assert!(matches!(&ev[0], AgentEvent::TextDelta { text, phase: None } if text == "hi"));

        let note = json!({"type": "agentMessage", "id": "m1", "phase": "commentary"});
        map_notification("item/started", &json!({"threadId": "t1", "item": note}), &s);
        let ev = events(map_notification("item/agentMessage/delta", &json!({"threadId": "t1", "itemId": "m1", "delta": "Looking"}), &s));
        assert!(matches!(&ev[0], AgentEvent::TextDelta { phase: Some(p), .. } if p == "commentary"));

        let item = json!({"type": "commandExecution", "id": "c1", "command": "ls", "cwd": "/", "status": "inProgress"});
        let ev = events(map_notification("item/started", &json!({"threadId": "t1", "item": item}), &s));
        assert!(matches!(&ev[0], AgentEvent::ToolStart { name, call_id, .. } if name == "shell" && call_id == "c1"));

        let done = json!({"type": "commandExecution", "id": "c1", "status": "completed", "exitCode": 1, "aggregatedOutput": "boom"});
        let ev = events(map_notification("item/completed", &json!({"threadId": "t1", "item": done}), &s));
        assert!(matches!(&ev[0], AgentEvent::ToolEnd { ok: false, output, .. } if output == "boom"), "non-zero exit is a failure");

        map_notification("thread/tokenUsage/updated", &json!({"threadId": "t1", "tokenUsage": {"total": 5}}), &s);
        let end = map_notification("turn/completed", &json!({"threadId": "t1", "turn": {"id": "u1", "status": "completed"}}), &s);
        assert!(matches!(&end[0], DriverMsg::TurnDone { outcome, usage: Some(_), .. } if outcome == "completed"));
    }

    #[test]
    fn final_answer_skips_commentary_and_text_before_tools() {
        let s = state();
        let msg = |id: &str, phase: Value, text: &str| json!({"threadId": "t1", "item": {"type": "agentMessage", "id": id, "phase": phase, "text": text}});
        // Commentary announced at start, its completed item without a phase.
        map_notification("item/started", &json!({"threadId": "t1", "item": {"type": "agentMessage", "id": "c1", "phase": "commentary"}}), &s);
        map_notification("item/completed", &msg("c1", Value::Null, "I'll look at the tests first."), &s);
        map_notification("item/completed", &msg("m0", Value::Null, "Old answer before a tool."), &s);
        let tool = json!({"type": "commandExecution", "id": "x1", "command": "ls", "cwd": "/"});
        map_notification("item/started", &json!({"threadId": "t1", "item": tool}), &s);
        map_notification("item/completed", &msg("c2", json!("commentary"), "Almost done."), &s);
        map_notification("item/completed", &msg("m1", json!("final_answer"), "Fixed the test."), &s);
        let end = map_notification("turn/completed", &json!({"threadId": "t1", "turn": {"status": "completed"}}), &s);
        assert!(matches!(&end[0], DriverMsg::TurnDone { text: Some(t), .. } if t == "Fixed the test."));

        let end = map_notification("turn/completed", &json!({"threadId": "t1", "turn": {"status": "completed"}}), &s);
        assert!(matches!(&end[0], DriverMsg::TurnDone { text: None, .. }), "nothing left over from the last turn");
        map_notification("item/completed", &msg("m2", Value::Null, "partial"), &s);
        let end = map_notification("turn/completed", &json!({"threadId": "t1", "turn": {"status": "interrupted"}}), &s);
        assert!(matches!(&end[0], DriverMsg::TurnDone { text: None, .. }), "no answer for an aborted turn");
    }

    #[test]
    fn ignores_child_threads_and_maps_failures() {
        let s = state();
        assert!(map_notification("item/agentMessage/delta", &json!({"threadId": "child", "delta": "x"}), &s).is_empty());

        let retry = events(map_notification("error", &json!({"threadId": "t1", "error": {"message": "429"}, "willRetry": true}), &s));
        assert!(matches!(&retry[0], AgentEvent::Retrying { .. }));
        map_notification("error", &json!({"threadId": "t1", "error": {"message": "quota"}}), &s);
        let end = map_notification("turn/completed", &json!({"threadId": "t1", "turn": {"status": "failed"}}), &s);
        assert!(matches!(&end[0], DriverMsg::TurnDone { outcome, error: Some(e), .. } if outcome == "failed" && e == "quota"));

        let end = map_notification("turn/completed", &json!({"threadId": "t1", "turn": {"status": "interrupted"}}), &s);
        assert!(matches!(&end[0], DriverMsg::TurnDone { outcome, .. } if outcome == "aborted"));
    }

    #[test]
    fn returns_generated_and_viewed_images() {
        let s = state();
        let item = json!({"type": "imageGeneration", "id": "ig1", "status": "generating", "result": ""});
        let ev = events(map_notification("item/started", &json!({"threadId": "t1", "item": item}), &s));
        assert!(matches!(&ev[0], AgentEvent::ToolStart { name, call_id, .. } if name == "image_generation" && call_id == "ig1"));

        let done = json!({"type": "imageGeneration", "id": "ig1", "status": "completed", "result": "aGk=", "revisedPrompt": "a cat", "savedPath": "/tmp/x.png"});
        let ev = events(map_notification("item/completed", &json!({"threadId": "t1", "item": done}), &s));
        assert!(matches!(&ev[0], AgentEvent::ToolEnd { ok: true, output, images, .. }
            if output == "/tmp/x.png" && images.len() == 1 && images[0].data == "aGk=" && images[0].mime_type == "image/png"));

        let failed = json!({"type": "imageGeneration", "id": "ig2", "status": "completed", "result": "", "failure": {"type": "usageLimitExceeded", "limitId": "l"}});
        let ev = events(map_notification("item/completed", &json!({"threadId": "t1", "item": failed}), &s));
        assert!(matches!(&ev[0], AgentEvent::ToolEnd { ok: false, output, images, .. } if output == "usageLimitExceeded" && images.is_empty()));

        let path = std::env::temp_dir().join(format!("agl-view-{}.png", std::process::id()));
        std::fs::write(&path, b"hi").unwrap();
        let view = json!({"type": "imageView", "id": "iv1", "path": path});
        let ev = events(map_notification("item/completed", &json!({"threadId": "t1", "item": view}), &s));
        std::fs::remove_file(&path).ok();
        assert!(matches!(&ev[0], AgentEvent::ToolEnd { ok: true, images, .. } if images.len() == 1 && images[0].data == "aGk="));
    }

    #[test]
    fn access_maps_to_sandbox_and_approvals() {
        let mut spec = super::super::probe_spec("codex", super::super::Protocol::Codex);
        for (access, sandbox, policy) in [("edit", "workspace-write", "on-request"), ("ask", "workspace-write", "untrusted"), ("read_only", "read-only", "never")] {
            spec.access = access.into();
            let p = thread_params(&spec);
            assert_eq!((p["sandbox"].as_str(), p["approvalPolicy"].as_str()), (Some(sandbox), Some(policy)), "{access}");
        }
        // auto: workspace-write sandbox with non-interactive approval policy.
        spec.access = "auto".into();
        let p = thread_params(&spec);
        assert_eq!(p["sandbox"], "workspace-write");
        assert_eq!(p["config"]["sandbox_workspace_write.network_access"], true);
        let g = &p["approvalPolicy"]["granular"];
        assert_eq!(g["mcp_elicitations"], false);
        for k in ["sandbox_approval", "rules", "skill_approval", "request_permissions"] {
            assert_eq!(g[k], false, "{k}");
        }
        // full: nothing is asked, except Computer Use's app confirmations,
        // which the session's policy then answers itself.
        spec.access = "full".into();
        let p = thread_params(&spec);
        assert_eq!(p["sandbox"], "danger-full-access");
        let g = &p["approvalPolicy"]["granular"];
        assert_eq!(g["mcp_elicitations"], true);
        for k in ["sandbox_approval", "rules", "skill_approval", "request_permissions"] {
            assert_eq!(g[k], false, "{k}");
        }
        spec.model = Some("gpt-x".into());
        assert_eq!(thread_params(&spec)["model"], "gpt-x", "the model is always repeated");
        assert!(thread_params(&spec).get("developerInstructions").is_none());
        spec.instructions = Some("Be terse.".into());
        assert_eq!(thread_params(&spec)["developerInstructions"], "Be terse.", "on start and resume alike");
    }

    #[test]
    fn parses_request_user_input_questions() {
        let params = json!({
            "questions": [{
                "id": "archive_policy",
                "header": "Archive",
                "question": "Auto-archive default?",
                "options": [
                    {"label": "7 days (Recommended)", "description": "Archive idle threads after 7d"},
                    {"label": "Off", "description": "Keep all threads"}
                ]
            }]
        });
        let qs = parse_codex_questions(&params);
        assert_eq!(qs.len(), 1);
        assert_eq!(qs[0].id, "archive_policy");
        assert_eq!(qs[0].prompt, "Auto-archive default?");
        assert_eq!(qs[0].options.len(), 2);
        assert!(qs[0].options[0].recommended);
        assert_eq!(qs[0].options[0].description.as_deref(), Some("Archive idle threads after 7d"));
    }
}
