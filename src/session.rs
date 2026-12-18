//! Session manager.
//!
//! Each session is an actor task that owns at most one agent process:
//! - prompts run one turn at a time per session (queued FIFO, or steered into
//!   the running turn), while different sessions run concurrently;
//! - the process stays alive between turns, so the conversation context is
//!   reused in-process; a suspended session respawns with the runtime's
//!   native resume id, so context survives suspension and daemon restarts;
//! - live processes are bounded by `max_live` (a hard budget: the least
//!   recently used idle session is evicted, otherwise the turn waits);
//! - permission requests go to clients and are denied on timeout;
//! - the garbage collector suspends idle processes and forgets sessions past
//!   their TTL.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc, oneshot, OwnedSemaphorePermit, Semaphore};

use crate::agents::{self, Decision, Driver, DriverMsg, Protocol, SpawnSpec, API_KEY_VARS};
use crate::config::{self, Config};
use crate::protocol::{now_ms, short_id, AgentEvent, BackgroundTask, EventEnvelope};
use crate::shellenv;

pub const ACCESS_LEVELS: &[&str] = &["full", "auto", "edit", "ask", "read_only"];

/// How much an access level lets an agent do, lowest first (`read_only` is
/// 0, `full` 3); `None` for a level that does not exist.
pub fn access_rank(access: &str) -> Option<usize> {
    ["read_only", "ask", "edit", "full"].iter().position(|a| *a == access)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMeta {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    pub agent: String,
    pub cwd: PathBuf,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    /// The model the runtime reported running (may differ from `model`).
    #[serde(default)]
    pub current_model: Option<String>,
    /// full | edit | ask | read_only
    #[serde(default = "default_access")]
    pub access: String,
    /// The runtime's own conversation id (claude session id / codex thread id / ACP session id).
    #[serde(default)]
    pub native_id: Option<String>,
    #[serde(default)]
    pub status: String,
    pub created_at: u64,
    pub last_active_at: u64,
    #[serde(default)]
    pub turns: u64,
    #[serde(default)]
    pub queued: usize,
    /// Whether an agent process is currently running for this session.
    #[serde(default)]
    pub live: bool,
    /// Permission requests waiting for an answer.
    #[serde(default)]
    pub pending_approvals: usize,
    /// Background tasks, as last reported (`tasks` event). The session is
    /// busy while one runs: its process is kept.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tasks: Vec<BackgroundTask>,
    /// The user answered `allow_session`: agl allows the session's later
    /// requests itself until its access changes. Agents' own "for this
    /// session" is narrower (Claude Code asks again for every new command).
    #[serde(default)]
    pub allow_session: bool,
    /// warm, approvals, steer, interrupt, models, …
    #[serde(default)]
    pub features: Vec<String>,
    /// Claude rejected the API key; run it with its own login instead.
    #[serde(default)]
    pub use_login: bool,
    /// Who created it: `local`, or the URL of the hub that did.
    #[serde(default = "local_origin")]
    pub origin: String,
    /// `shared` (default): visible to the hubs `origin` allows. `local`: never
    /// visible to any hub link, whatever `share_local` says.
    #[serde(default = "shared_visibility")]
    pub visibility: String,
    /// Whether the session's events are written to `$AGL_HOME/history`.
    /// When false they are kept in memory only, for the daemon's lifetime.
    #[serde(default = "yes")]
    pub history: bool,
    /// `seq` of the session's newest event, so numbering continues after a
    /// restart even when no history was written.
    #[serde(default)]
    pub last_seq: u64,
    /// Appended to the agent's launch arguments. Local clients only: never
    /// set by, nor shown to, a hub.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extra_args: Vec<String>,
    /// Extra system / developer instructions. Local clients only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
    /// The agent keeps no native conversation on disk, so the session
    /// cannot be resumed natively once its process stops.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ephemeral: bool,
    /// The product the session runs for: on macOS its agent's privacy
    /// prompts name this app instead of agl.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_name: Option<String>,
    /// The agent's own data home, apart from the person's: set at creation
    /// for a hub with `isolated_agents`, and kept, so the native
    /// conversation stays resumable (see `agents::isolation`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_home: Option<PathBuf>,
}

fn yes() -> bool {
    true
}

/// Limits on `session.create` launch settings.
pub const MAX_EXTRA_ARGS: usize = 64;
pub const MAX_EXTRA_ARG_BYTES: usize = 4096;
pub const MAX_INSTRUCTIONS_BYTES: usize = 32 * 1024;

/// `session.create` fields only local clients may set.
pub const LOCAL_ONLY_CREATE_FIELDS: &[&str] = &["extra_args", "instructions", "ephemeral"];

fn default_access() -> String {
    "full".into()
}

fn local_origin() -> String {
    "local".into()
}

fn shared_visibility() -> String {
    "shared".into()
}

pub const VISIBILITIES: &[&str] = &["shared", "local"];

/// Where a request comes from. A hub sees the sessions it created, plus
/// local ones if it was linked with `share_local`; local clients see all.
#[derive(Debug, Clone, PartialEq)]
pub enum Origin {
    Local,
    Hub { url: String, share_local: bool },
}

impl Origin {
    pub fn tag(&self) -> String {
        match self {
            Origin::Local => local_origin(),
            Origin::Hub { url, .. } => url.clone(),
        }
    }

    pub fn sees(&self, session_origin: &str) -> bool {
        match self {
            Origin::Local => true,
            Origin::Hub { url, share_local } => session_origin == url || (*share_local && session_origin == "local"),
        }
    }

    /// Whether this caller may set a session's `instructions`: local
    /// clients, and hubs the person allows (`HubLink::instructions`).
    pub fn may_set_instructions(&self, cfg: &crate::config::Config) -> bool {
        match self {
            Origin::Local => true,
            Origin::Hub { url, .. } => cfg.hub_instructions_on(url),
        }
    }

    /// Whether this caller may see the session: its origin allows it, and a
    /// `local` session is seen by local clients only.
    pub fn can_see(&self, m: &SessionMeta) -> bool {
        match self {
            Origin::Local => true,
            Origin::Hub { .. } => m.visibility != "local" && self.sees(&m.origin),
        }
    }
}

enum Cmd {
    Prompt { turn_id: String, text: String, mode: String },
    Abort,
    Suspend,
    Warm,
    Approve { request_id: String, decision: Decision, done: oneshot::Sender<Result<()>> },
    Answer {
        request_id: String,
        answers: Option<HashMap<String, Vec<String>>>,
        done: oneshot::Sender<Result<()>>,
    },
    Reconfigure,
    /// `shutdown`: the daemon is stopping (keep the history), not `session.close`.
    Close { done: oneshot::Sender<()>, shutdown: bool },
}

struct Shared {
    meta: Mutex<SessionMeta>,
    history: Mutex<VecDeque<EventEnvelope>>,
    seq: AtomicU64,
}

impl Shared {
    /// The session's metadata as callers see it.
    fn snapshot(&self) -> SessionMeta {
        let mut m = self.meta.lock().unwrap().clone();
        m.last_seq = self.seq.load(Ordering::SeqCst);
        m
    }
}

struct Handle {
    shared: Arc<Shared>,
    tx: mpsc::UnboundedSender<Cmd>,
}

pub struct Manager {
    pub cfg: RwLock<Config>,
    /// Claude rejected an exported API key on this machine: start new claude
    /// sessions with the CLI's own login (remembered in state.json).
    claude_use_login: std::sync::atomic::AtomicBool,
    sessions: Mutex<HashMap<String, Handle>>,
    pub bus: broadcast::Sender<EventEnvelope>,
    generation: AtomicU64,
    budget: Arc<Semaphore>,
}

#[derive(Debug, Default, Deserialize)]
pub struct CreateParams {
    pub agent: String,
    #[serde(default)]
    pub cwd: Option<PathBuf>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    /// The model the runtime reported running (may differ from `model`).
    #[serde(default)]
    pub current_model: Option<String>,
    /// full | edit | ask | read_only (default from config).
    #[serde(default)]
    pub access: Option<String>,
    /// Reuse the session with this name if it exists.
    #[serde(default)]
    pub name: Option<String>,
    /// Attach to an existing native conversation id.
    #[serde(default)]
    pub resume: Option<String>,
    /// Start the agent process now so the first prompt is warm.
    #[serde(default)]
    pub warm: bool,
    /// shared (default) | local: a `local` session is never visible to a hub.
    #[serde(default)]
    pub visibility: Option<String>,
    /// false: keep the session's events in memory only, never in
    /// `$AGL_HOME/history` (default true).
    #[serde(default)]
    pub history: Option<bool>,
    /// Appended to the agent's launch arguments (every agent; local only).
    #[serde(default)]
    pub extra_args: Vec<String>,
    /// Extra system / developer instructions, for agents with the
    /// `instructions` feature (local only).
    #[serde(default)]
    pub instructions: Option<String>,
    /// Keep no native conversation on disk, for agents with the `ephemeral`
    /// feature (local only).
    #[serde(default)]
    pub ephemeral: bool,
    /// The product the session runs for (macOS privacy prompts name it).
    /// A hub's sessions default to the link's `app_name`.
    #[serde(default)]
    pub app_name: Option<String>,
    /// Set by the dispatcher, never by the caller.
    #[serde(skip)]
    pub origin: Option<Origin>,
}

#[derive(Debug, Default, Deserialize)]
pub struct ConfigureParams {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub access: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
pub struct TurnParams {
    #[serde(flatten)]
    pub create: CreateParams,
    /// Create `cwd` (and `mkdir_subdirs` inside it) if missing, subject to the
    /// link's `fs.write` access and hub path boundary.
    #[serde(default)]
    pub mkdir: bool,
    /// Single-segment relative directory names under `cwd` to create when
    /// `mkdir` is true (e.g. `[".home"]`).
    #[serde(default)]
    pub mkdir_subdirs: Vec<String>,
    pub text: String,
    /// Optional prefix prepended to `text` only when the session is newly
    /// created (`turns == 0`).
    #[serde(default)]
    pub fresh_prefix: Option<String>,
    /// Optional prefix prepended to `text` only when reusing an existing
    /// session that has already completed at least one turn (`turns > 0`).
    #[serde(default)]
    pub reused_prefix: Option<String>,
    #[serde(default)]
    pub turn_id: Option<String>,
    #[serde(default)]
    pub mode: Option<String>,
}

pub struct PreparedPrompt {
    mgr: Arc<Manager>,
    pub session_id: String,
    pub turn_id: String,
    shared: Arc<Shared>,
    tx: mpsc::UnboundedSender<Cmd>,
    text: String,
    mode: String,
}

impl PreparedPrompt {
    pub fn start(self) {
        self.shared.meta.lock().unwrap().last_active_at = now_ms();
        self.mgr.emit(
            &self.shared,
            AgentEvent::UserMessage {
                turn_id: self.turn_id.clone(),
                text: self.text.clone(),
            },
        );
        let _ = self.tx.send(Cmd::Prompt {
            turn_id: self.turn_id,
            text: self.text,
            mode: self.mode,
        });
    }
}

fn choose_turn_prompt(
    turns: u64,
    text: &str,
    fresh_prefix: Option<&str>,
    reused_prefix: Option<&str>,
) -> String {
    match turns == 0 {
        true => match fresh_prefix {
            Some(prefix) => format!("{prefix}{text}"),
            None => text.to_string(),
        },
        false => match reused_prefix {
            Some(prefix) => format!("{prefix}{text}"),
            None => text.to_string(),
        },
    }
}

impl Manager {
    pub fn new(cfg: Config) -> Arc<Manager> {
        shellenv::set_extra_paths(&cfg.extra_paths);
        let (bus, _) = broadcast::channel(16384);
        let budget = Arc::new(Semaphore::new(cfg.max_live.max(1)));
        let use_login = std::fs::read_to_string(config::home().join("state.json"))
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v["claude_use_login"].as_bool())
            .unwrap_or(false);
        Arc::new(Manager {
            cfg: RwLock::new(cfg),
            claude_use_login: std::sync::atomic::AtomicBool::new(use_login),
            sessions: Mutex::default(),
            bus,
            generation: AtomicU64::new(1),
            budget,
        })
    }

    pub fn cfg(&self) -> Config {
        self.cfg.read().unwrap().clone()
    }

    /// Restore sessions saved by a previous daemon; they start suspended.
    pub fn load(self: &Arc<Self>) {
        let Ok(s) = std::fs::read_to_string(config::sessions_path()) else { return };
        let Ok(metas) = serde_json::from_str::<Vec<SessionMeta>>(&s) else { return };
        for mut m in metas {
            m.status = "suspended".into();
            m.live = false;
            m.queued = 0;
            m.pending_approvals = 0;
            // The previous daemon's agent processes, and their tasks, are gone.
            let stopped = tasks_stopped(&mut m);
            let history = if m.history { load_history(&m.id) } else { VecDeque::new() };
            let last = history.back().map(|e| e.seq).unwrap_or(0).max(m.last_seq);
            let unfinished = unfinished_turns(&history);
            let shared = self.start_actor(m);
            shared.seq.store(last, Ordering::SeqCst);
            *shared.history.lock().unwrap() = history;
            if let Some(tasks) = stopped {
                self.emit(&shared, AgentEvent::Tasks { tasks });
            }
            // The previous daemon died without ending these turns.
            for turn_id in &unfinished {
                let error = Some(format!("the {} daemon stopped during this turn", crate::brand::get().display_name));
                self.emit(&shared, AgentEvent::TurnEnded { turn_id: turn_id.clone(), outcome: "aborted".into(), error, error_code: None, usage: None, timing: None, text: None });
            }
            if !unfinished.is_empty() {
                save_history(&shared);
            }
        }
    }

    fn persist(&self) {
        let metas: Vec<SessionMeta> = self.sessions.lock().unwrap().values().map(|h| h.shared.snapshot()).collect();
        let _ = std::fs::create_dir_all(config::home());
        let _ = config::write_private(&config::sessions_path(), serde_json::to_string_pretty(&metas).unwrap_or_default().as_bytes());
    }

    fn start_actor(self: &Arc<Self>, meta: SessionMeta) -> Arc<Shared> {
        let id = meta.id.clone();
        let shared = Arc::new(Shared { meta: Mutex::new(meta), history: Mutex::default(), seq: AtomicU64::new(0) });
        let (tx, rx) = mpsc::unbounded_channel();
        self.sessions.lock().unwrap().insert(id, Handle { shared: shared.clone(), tx });
        tokio::spawn(actor(self.clone(), shared.clone(), rx));
        shared
    }

    /// Resolve a session the caller may see; invisible ones do not exist for it.
    pub fn resolve_for(&self, key: &str, origin: &Origin) -> Result<String> {
        let id = self.resolve(key).ok_or_else(|| anyhow!("no session `{key}`"))?;
        if self.visible_to(&id, origin) {
            Ok(id)
        } else {
            bail!("no session `{key}`")
        }
    }

    /// Whether `origin` may see the session `id` (and receive its events).
    pub fn visible_to(&self, id: &str, origin: &Origin) -> bool {
        self.sessions.lock().unwrap().get(id).map(|h| origin.can_see(&h.shared.meta.lock().unwrap())).unwrap_or(false)
    }

    pub fn origin_of(&self, id: &str) -> Option<String> {
        self.sessions.lock().unwrap().get(id).map(|h| h.shared.meta.lock().unwrap().origin.clone())
    }

    /// The isolated `agent_home` already recorded on any existing session for
    /// the same `(agent, native_id)`, so resuming across a hub URL move keeps
    /// the conversation in the home where it was created.
    fn agent_home_for_native(&self, agent: &str, native_id: &str) -> Option<PathBuf> {
        self.sessions.lock().unwrap().values().find_map(|h| {
            let m = h.shared.meta.lock().unwrap();
            (m.agent == agent && m.native_id.as_deref() == Some(native_id))
                .then(|| m.agent_home.clone())
                .flatten()
        })
    }

    /// Resolve a session by id, name or unique id prefix (≥4 chars).
    pub fn resolve(&self, key: &str) -> Option<String> {
        let sessions = self.sessions.lock().unwrap();
        if sessions.contains_key(key) {
            return Some(key.to_string());
        }
        let by_name = sessions
            .values()
            .map(|h| h.shared.meta.lock().unwrap())
            .find(|m| m.name.as_deref() == Some(key))
            .map(|m| m.id.clone());
        by_name.or_else(|| {
            let mut hits = sessions.keys().filter(|k| k.starts_with(key));
            match (hits.next(), hits.next()) {
                (Some(k), None) if key.len() >= 4 => Some(k.clone()),
                _ => None,
            }
        })
    }

    fn handle(&self, key: &str) -> Result<(String, Arc<Shared>, mpsc::UnboundedSender<Cmd>)> {
        let id = self.resolve(key).ok_or_else(|| anyhow!("no session `{key}`"))?;
        let sessions = self.sessions.lock().unwrap();
        let h = sessions.get(&id).ok_or_else(|| anyhow!("no session `{key}`"))?;
        Ok((id, h.shared.clone(), h.tx.clone()))
    }

    pub fn create(self: &Arc<Self>, p: CreateParams) -> Result<SessionMeta> {
        let cfg = self.cfg();
        let Some(def) = agents::find_def(&cfg, &p.agent) else {
            let ids: Vec<String> = agents::registry(&cfg).into_iter().map(|d| d.id).collect();
            bail!("unknown agent `{}` (available: {})", p.agent, ids.join(", "));
        };
        let access = p.access.unwrap_or_else(|| cfg.default_access.clone());
        if !ACCESS_LEVELS.contains(&access.as_str()) {
            bail!("access must be one of {}", ACCESS_LEVELS.join(", "));
        }
        let origin = p.origin.clone().unwrap_or(Origin::Local);
        let visibility = p.visibility.clone().unwrap_or_else(shared_visibility);
        if !VISIBILITIES.contains(&visibility.as_str()) {
            bail!("visibility must be one of {}", VISIBILITIES.join(", "));
        }
        if visibility == "local" && origin != Origin::Local {
            bail!("a hub cannot create a `local` session: it would be hidden from that hub too");
        }
        let instructions = p.instructions.clone().filter(|t| !t.trim().is_empty());
        if origin != Origin::Local && (!p.extra_args.is_empty() || p.ephemeral) {
            bail!("`extra_args` and `ephemeral` are accepted from local connections only");
        }
        if instructions.is_some() && !origin.may_set_instructions(&cfg) {
            bail!("`instructions` are accepted from local connections, and from hubs this computer allows");
        }
        check_launch(&def, &p.extra_args, instructions.as_deref(), p.ephemeral)?;
        let app_name = match &p.app_name {
            Some(n) => crate::app::validate(n)?,
            None => None,
        };
        if p.ephemeral && p.resume.is_some() {
            bail!("an `ephemeral` session cannot `resume` a native conversation");
        }
        if let Some(name) = &p.name {
            if let Some(id) = self.resolve(name) {
                let (_, shared, tx) = self.handle(&id)?;
                let meta = shared.meta.lock().unwrap().clone();
                if !origin.can_see(&meta) {
                    bail!("session name `{name}` is in use");
                }
                if meta.agent != p.agent {
                    bail!("session `{name}` exists with agent `{}`", meta.agent);
                }
                if p.warm {
                    let _ = tx.send(Cmd::Warm);
                }
                return Ok(meta);
            }
        }
        let cwd = match p.cwd {
            Some(c) => expand_home(c),
            None => dirs::home_dir().unwrap_or_else(|| PathBuf::from("/")),
        };
        if !cwd.is_dir() {
            bail!("cwd `{}` is not a directory", cwd.display());
        }
        // A hub's new conversation may get a data home of its own; one that
        // resumes a conversation uses the isolated home when that conversation
        // lives there (e.g. after a hub URL change or TTL expiry), and
        // otherwise stays in the person's own home.
        let agent_home = match &origin {
            Origin::Hub { url, .. } if cfg.isolated_agents_on(url) => match p.resume.as_deref() {
                None => agents::isolation::home_for(&def),
                Some(native_id) => self
                    .agent_home_for_native(&p.agent, native_id)
                    .or_else(|| agents::isolation::home_for_resume(&def, native_id)),
            },
            _ => None,
        };
        let now = now_ms();
        let meta = SessionMeta {
            id: short_id(),
            name: p.name,
            agent: p.agent,
            cwd,
            model: p.model,
            effort: p.effort,
            current_model: None,
            access,
            native_id: p.resume,
            status: "idle".into(),
            created_at: now,
            last_active_at: now,
            turns: 0,
            queued: 0,
            live: false,
            pending_approvals: 0,
            tasks: Vec::new(),
            allow_session: false,
            features: def.features(),
            use_login: false,
            origin: origin.tag(),
            visibility,
            history: p.history.unwrap_or(true),
            last_seq: 0,
            extra_args: p.extra_args,
            instructions,
            ephemeral: p.ephemeral,
            app_name,
            agent_home,
        };
        let shared = self.start_actor(meta.clone());
        if p.warm {
            let _ = self.sessions.lock().unwrap().get(&meta.id).map(|h| h.tx.send(Cmd::Warm));
        }
        drop(shared);
        self.persist();
        Ok(meta)
    }

    /// mode: queue (default) | steer (into the running turn, else queue) |
    /// interrupt (abort the running turn, then run this).
    pub fn prepare_prompt(
        self: &Arc<Self>,
        key: &str,
        text: String,
        mode: Option<&str>,
        turn_id: Option<String>,
    ) -> Result<PreparedPrompt> {
        if text.trim().is_empty() {
            bail!("empty prompt");
        }
        let mode = mode.unwrap_or("queue");
        if !["queue", "steer", "interrupt"].contains(&mode) {
            bail!("mode must be queue, steer or interrupt");
        }
        let (id, shared, tx) = self.handle(key)?;
        if tx.is_closed() {
            bail!("session is closed");
        }
        let turn_id = turn_id.filter(|t| !t.is_empty() && t.len() <= 64).unwrap_or_else(short_id);
        Ok(PreparedPrompt {
            mgr: self.clone(),
            session_id: id,
            turn_id,
            shared,
            tx,
            text,
            mode: mode.into(),
        })
    }

    pub fn prompt(self: &Arc<Self>, key: &str, text: String, mode: Option<&str>, turn_id: Option<String>) -> Result<Value> {
        let prepared = self.prepare_prompt(key, text, mode, turn_id)?;
        let res = json!({"session_id": prepared.session_id.clone(), "turn_id": prepared.turn_id.clone()});
        prepared.start();
        Ok(res)
    }

    /// Single-roundtrip turn setup: compute and validate the effective prompt
    /// before executing any side effects, optionally ensure `cwd` (and relative
    /// single-segment `mkdir_subdirs`), create or reuse the session, and apply
    /// model/effort updates when reusing an existing session.
    pub fn prepare_turn(self: &Arc<Self>, p: TurnParams) -> Result<(SessionMeta, PreparedPrompt)> {
        let mode = p.mode.as_deref().unwrap_or("queue");
        if !["queue", "steer", "interrupt"].contains(&mode) {
            bail!("mode must be queue, steer or interrupt");
        }
        let origin = p.create.origin.clone().unwrap_or(Origin::Local);
        let existing_turns = match p.create.name.as_deref().and_then(|n| self.resolve(n)) {
            Some(id) => {
                let (_, shared, _) = self.handle(&id)?;
                let meta = shared.meta.lock().unwrap();
                if !origin.can_see(&meta) {
                    let name = p.create.name.as_deref().unwrap_or_default();
                    bail!("session name `{name}` is in use");
                }
                if meta.agent != p.create.agent {
                    let name = p.create.name.as_deref().unwrap_or_default();
                    bail!("session `{name}` exists with agent `{}`", meta.agent);
                }
                Some(meta.turns)
            }
            None => None,
        };
        let preview = choose_turn_prompt(
            existing_turns.unwrap_or(0),
            &p.text,
            p.fresh_prefix.as_deref(),
            p.reused_prefix.as_deref(),
        );
        if preview.trim().is_empty() {
            bail!("empty prompt");
        }
        if p.mkdir {
            crate::machine::allowed(&self.cfg(), &origin, "fs.write")?;
            let cwd = match &p.create.cwd {
                Some(c) => expand_home(c.clone()),
                None => dirs::home_dir().unwrap_or_else(|| PathBuf::from("/")),
            };
            crate::machine::check_hub_path(&origin, &cwd, "session.turn")?;
            let mut subdirs = Vec::with_capacity(p.mkdir_subdirs.len());
            for sub in &p.mkdir_subdirs {
                if sub.is_empty() || sub.contains('\0') || sub.contains('/') || sub.contains('\\') {
                    bail!("invalid mkdir_subdirs entry `{sub}`");
                }
                let mut comps = std::path::Path::new(sub).components();
                match (comps.next(), comps.next()) {
                    (Some(std::path::Component::Normal(_)), None) => {}
                    _ => bail!("invalid mkdir_subdirs entry `{sub}`"),
                }
                let target = cwd.join(sub);
                crate::machine::check_hub_path(&origin, &target, "session.turn")?;
                subdirs.push(target);
            }
            std::fs::create_dir_all(&cwd)
                .map_err(|e| anyhow!("cannot create the agent workspace: {e}"))?;
            for sub in subdirs {
                std::fs::create_dir_all(&sub)
                    .map_err(|e| anyhow!("cannot create the agent workspace: {e}"))?;
            }
        }

        let wanted_model = p.create.model.clone().filter(|s| !s.is_empty());
        let wanted_effort = p.create.effort.clone().filter(|s| !s.is_empty());
        let wanted_access = p.create.access.clone().filter(|s| !s.is_empty());
        let mut meta = self.create(p.create)?;
        let need_model = wanted_model.as_ref().is_some_and(|m| meta.model.as_ref() != Some(m));
        let need_effort = wanted_effort.as_ref().is_some_and(|e| meta.effort.as_ref() != Some(e));
        let need_access = wanted_access.as_ref().is_some_and(|a| meta.access != *a);
        if need_model || need_effort || need_access {
            meta = self.configure(
                &meta.id,
                ConfigureParams {
                    model: need_model.then(|| wanted_model.unwrap()),
                    effort: need_effort.then(|| wanted_effort.unwrap()),
                    access: need_access.then(|| wanted_access.unwrap()),
                    name: None,
                },
            )?;
        }

        let chosen = choose_turn_prompt(
            meta.turns,
            &p.text,
            p.fresh_prefix.as_deref(),
            p.reused_prefix.as_deref(),
        );
        let prepared = self.prepare_prompt(&meta.id, chosen, Some(mode), p.turn_id)?;
        Ok((meta, prepared))
    }

    pub fn abort(&self, key: &str) -> Result<()> {
        let (_, _, tx) = self.handle(key)?;
        tx.send(Cmd::Abort).map_err(|_| anyhow!("session is closed"))
    }

    pub fn warm(&self, key: &str) -> Result<()> {
        let (_, _, tx) = self.handle(key)?;
        tx.send(Cmd::Warm).map_err(|_| anyhow!("session is closed"))
    }

    pub async fn approve(&self, key: &str, request_id: &str, decision: &str) -> Result<()> {
        let decision = Decision::parse(decision).ok_or_else(|| anyhow!("decision must be allow, allow_session or deny"))?;
        let (_, _, tx) = self.handle(key)?;
        let (done, wait) = oneshot::channel();
        tx.send(Cmd::Approve { request_id: request_id.into(), decision, done }).map_err(|_| anyhow!("session is closed"))?;
        wait.await.map_err(|_| anyhow!("session is closed"))?
    }

    pub async fn answer(
        &self,
        key: &str,
        request_id: &str,
        answers: Option<HashMap<String, Vec<String>>>,
    ) -> Result<()> {
        let (_, _, tx) = self.handle(key)?;
        let (done, wait) = oneshot::channel();
        tx.send(Cmd::Answer { request_id: request_id.into(), answers, done })
            .map_err(|_| anyhow!("session is closed"))?;
        wait.await.map_err(|_| anyhow!("session is closed"))?
    }

    /// Change model / effort / access. A live process is restarted with
    /// native resume at the next turn, so the conversation is kept.
    pub fn configure(&self, key: &str, p: ConfigureParams) -> Result<SessionMeta> {
        let (_, shared, tx) = self.handle(key)?;
        if let Some(a) = &p.access {
            if !ACCESS_LEVELS.contains(&a.as_str()) {
                bail!("access must be one of {}", ACCESS_LEVELS.join(", "));
            }
        }
        if let Some(n) = &p.name {
            if let Some(other) = self.resolve(n) {
                if other != shared.meta.lock().unwrap().id {
                    bail!("name `{n}` is taken");
                }
            }
        }
        let meta = {
            let mut m = shared.meta.lock().unwrap();
            let relaunch = p.model.is_some() || p.effort.is_some() || p.access.is_some();
            if let Some(v) = p.model {
                m.model = Some(v).filter(|s| !s.is_empty());
            }
            if let Some(v) = p.effort {
                m.effort = Some(v).filter(|s| !s.is_empty());
            }
            if let Some(v) = p.access {
                if v != m.access {
                    m.allow_session = false;
                }
                m.access = v;
            }
            if let Some(v) = p.name {
                m.name = Some(v).filter(|s| !s.is_empty());
            }
            if relaunch {
                let _ = tx.send(Cmd::Reconfigure);
            }
            m.clone()
        };
        self.persist();
        Ok(meta)
    }

    pub async fn close(&self, key: &str) -> Result<()> {
        let (id, _, tx) = self.handle(key)?;
        let (done, wait) = oneshot::channel();
        if tx.send(Cmd::Close { done, shutdown: false }).is_ok() {
            let _ = wait.await;
        }
        self.sessions.lock().unwrap().remove(&id);
        let _ = std::fs::remove_file(history_path(&id));
        self.persist();
        Ok(())
    }

    pub fn get(&self, key: &str) -> Result<SessionMeta> {
        let (_, shared, _) = self.handle(key)?;
        Ok(shared.snapshot())
    }

    pub fn list(&self) -> Vec<SessionMeta> {
        let mut v: Vec<SessionMeta> = self.sessions.lock().unwrap().values().map(|h| h.shared.snapshot()).collect();
        v.sort_by_key(|m| std::cmp::Reverse(m.last_active_at));
        v
    }

    pub fn history(&self, key: &str, after_seq: u64, limit: Option<usize>) -> Result<Vec<EventEnvelope>> {
        let (_, shared, _) = self.handle(key)?;
        let h = shared.history.lock().unwrap();
        let v: Vec<EventEnvelope> = h.iter().filter(|e| e.seq > after_seq).cloned().collect();
        Ok(match limit {
            Some(n) if v.len() > n => v[v.len() - n..].to_vec(),
            _ => v,
        })
    }

    /// Suspend idle processes and forget expired sessions.
    pub async fn gc(&self, force_idle: bool) -> Value {
        let cfg = self.cfg();
        let now = now_ms();
        let metas = self.list();
        let mut suspended = Vec::new();
        let mut removed = Vec::new();
        for m in &metas {
            let idle = is_idle(m);
            if idle && now.saturating_sub(m.last_active_at) > cfg.session_ttl_secs * 1000 {
                let _ = self.close(&m.id).await;
                removed.push(m.id.clone());
            } else if idle && m.live && (force_idle || now.saturating_sub(m.last_active_at) > cfg.idle_timeout_secs * 1000) {
                self.suspend(&m.id);
                suspended.push(m.id.clone());
            }
        }
        json!({"suspended": suspended, "removed": removed})
    }

    /// Suspend the least recently used idle live session (to free a slot).
    fn evict_one(&self, except: &str) -> bool {
        let victim = self
            .list()
            .into_iter()
            .filter(|m| m.live && m.id != except && is_idle(m))
            .min_by_key(|m| m.last_active_at);
        match victim {
            Some(m) => {
                self.suspend(&m.id);
                true
            }
            None => false,
        }
    }

    fn suspend(&self, id: &str) {
        if let Ok((_, _, tx)) = self.handle(id) {
            let _ = tx.send(Cmd::Suspend);
        }
    }

    /// Suspend every idle live warm session for `agent_id` (for example right
    /// after a fresh login so the next turn resumes with new credentials).
    pub fn suspend_idle_for_agent(&self, agent_id: &str) -> usize {
        let mut count = 0;
        for m in self.list() {
            if m.agent == agent_id && m.live && is_idle(&m) {
                self.suspend(&m.id);
                count += 1;
            }
        }
        count
    }

    pub async fn shutdown_all(&self) {
        let txs: Vec<mpsc::UnboundedSender<Cmd>> = self.sessions.lock().unwrap().values().map(|h| h.tx.clone()).collect();
        let waits = txs.into_iter().map(|tx| async move {
            let (done, wait) = oneshot::channel();
            if tx.send(Cmd::Close { done, shutdown: true }).is_ok() {
                let _ = wait.await;
            }
        });
        futures_util::future::join_all(waits).await;
        // Keeps `last_seq` (and the rest) current for the next daemon.
        self.persist();
    }

    pub fn live_count(&self) -> usize {
        self.sessions.lock().unwrap().values().filter(|h| h.shared.meta.lock().unwrap().live).count()
    }

    fn emit(&self, shared: &Shared, event: AgentEvent) {
        let (session_id, agent) = {
            let m = shared.meta.lock().unwrap();
            (m.id.clone(), m.agent.clone())
        };
        if let AgentEvent::TurnEnded { turn_id, outcome, error, error_code, timing, .. } = &event {
            if outcome == "failed" {
                let elapsed = timing.as_ref().and_then(|t| t["total_ms"].as_u64()).unwrap_or(0);
                let code_part = error_code.as_deref().map(|c| format!(" error_code={c}")).unwrap_or_default();
                crate::daemon_log::warn(
                    "session",
                    format!(
                        "turn failed: session={session_id} agent={agent} turn={turn_id} elapsed_ms={elapsed}{code_part} error={}",
                        error.as_deref().unwrap_or("unknown")
                    ),
                );
            }
        }
        let env = EventEnvelope { session_id, seq: shared.seq.fetch_add(1, Ordering::SeqCst) + 1, ts: now_ms(), event };
        {
            let (limit, image_limit) = {
                let cfg = self.cfg.read().unwrap();
                (cfg.history_limit, cfg.history_image_limit)
            };
            let mut h = shared.history.lock().unwrap();
            // Merge consecutive text deltas so history stays compact.
            let merged = match (h.back_mut(), &env.event) {
                (Some(last), AgentEvent::TextDelta { text, phase }) => match &mut last.event {
                    AgentEvent::TextDelta { text: prev, phase: prev_phase } if prev_phase == phase => {
                        prev.push_str(text);
                        last.seq = env.seq;
                        last.ts = env.ts;
                        true
                    }
                    _ => false,
                },
                (_, AgentEvent::Heartbeat { .. }) => true, // live-only
                _ => false,
            };
            if !merged {
                h.push_back(env.clone());
            }
            while h.len() > limit {
                h.pop_front();
            }
            if matches!(&env.event, AgentEvent::ToolEnd { images, .. } if !images.is_empty()) {
                age_out_images(&mut h, image_limit);
            }
        }
        let _ = self.bus.send(env);
    }

    fn set_status(&self, shared: &Shared, status: &str) {
        let changed = {
            let mut m = shared.meta.lock().unwrap();
            if m.status == status {
                false
            } else {
                m.status = status.to_string();
                true
            }
        };
        if changed {
            self.emit(shared, AgentEvent::Status { status: status.to_string() });
        }
    }
}

/// Keep the data of the newest `keep` images in a history; older images stay
/// as `omitted` placeholders so the history file does not grow without bound.
/// Live subscribers already received every image in full.
fn age_out_images(history: &mut VecDeque<EventEnvelope>, keep: usize) {
    let mut seen = 0;
    for envelope in history.iter_mut().rev() {
        let AgentEvent::ToolEnd { images, .. } = &mut envelope.event else { continue };
        for image in images.iter_mut().rev().filter(|image| !image.omitted) {
            seen += 1;
            if seen > keep {
                image.data = String::new();
                image.omitted = true;
            }
        }
    }
}

/// Turns a history accepted (`user_message`) but never ended or steered.
fn unfinished_turns(history: &VecDeque<EventEnvelope>) -> Vec<String> {
    let mut open: Vec<String> = Vec::new();
    for e in history {
        match &e.event {
            AgentEvent::UserMessage { turn_id, .. } => open.push(turn_id.clone()),
            AgentEvent::TurnEnded { turn_id, .. } | AgentEvent::Steered { turn_id, .. } => open.retain(|t| t != turn_id),
            _ => {}
        }
    }
    open
}

/// Validate `session.create` launch settings against the agent and the limits.
fn check_launch(def: &agents::AgentDef, extra_args: &[String], instructions: Option<&str>, ephemeral: bool) -> Result<()> {
    if extra_args.len() > MAX_EXTRA_ARGS {
        bail!("`extra_args` takes at most {MAX_EXTRA_ARGS} arguments");
    }
    if let Some(a) = extra_args.iter().find(|a| a.len() > MAX_EXTRA_ARG_BYTES) {
        bail!("an `extra_args` entry is {} bytes; the limit is {MAX_EXTRA_ARG_BYTES}", a.len());
    }
    if extra_args.iter().any(|a| a.contains('\0')) {
        bail!("`extra_args` entries cannot contain NUL bytes");
    }
    let contract = def.feature_contract();
    if let Some(text) = instructions {
        if !contract.instructions {
            bail!("agent `{}` does not support `instructions` (no `instructions` in its features)", def.id);
        }
        if text.len() > MAX_INSTRUCTIONS_BYTES {
            bail!("`instructions` is {} bytes; the limit is {MAX_INSTRUCTIONS_BYTES}", text.len());
        }
        if text.contains('\0') {
            bail!("`instructions` cannot contain NUL bytes");
        }
    }
    if ephemeral && !contract.ephemeral {
        bail!("agent `{}` does not support `ephemeral` (no `ephemeral` in its features)", def.id);
    }
    Ok(())
}

/// No turn running, starting, waiting on an approval, or queued, and no
/// background task running (suspending the process would end it).
pub fn is_idle(m: &SessionMeta) -> bool {
    !matches!(m.status.as_str(), "running" | "starting" | "waiting") && m.queued == 0 && !m.tasks.iter().any(BackgroundTask::running)
}

/// The agent process went: its background tasks went with it. The list to
/// report, when one was still running.
fn tasks_stopped(m: &mut SessionMeta) -> Option<Vec<BackgroundTask>> {
    if !m.tasks.iter().any(BackgroundTask::running) {
        return None;
    }
    let now = now_ms();
    for t in m.tasks.iter_mut().filter(|t| t.running()) {
        t.status = "stopped".into();
        t.ended_at = Some(now);
    }
    Some(m.tasks.clone())
}

/// Sessions with a turn running or queued: `(own, elsewhere)` for `origin`. A
/// hub owns the sessions it created; a local client owns them all.
pub fn busy_counts(sessions: &[SessionMeta], origin: &Origin) -> (usize, usize) {
    let mine = |m: &SessionMeta| *origin == Origin::Local || m.origin == origin.tag();
    sessions.iter().filter(|m| !is_idle(m)).fold((0, 0), |(own, elsewhere), m| if mine(m) { (own + 1, elsewhere) } else { (own, elsewhere + 1) })
}

fn expand_home(p: PathBuf) -> PathBuf {
    match p.strip_prefix("~") {
        Ok(rest) => dirs::home_dir().map(|h| h.join(rest)).unwrap_or(p),
        Err(_) => p,
    }
}

fn history_path(id: &str) -> PathBuf {
    config::history_dir().join(format!("{id}.json"))
}

fn save_history(shared: &Shared) {
    let (id, keep) = {
        let m = shared.meta.lock().unwrap();
        (m.id.clone(), m.history)
    };
    if !keep {
        return;
    }
    let data = {
        let h = shared.history.lock().unwrap();
        serde_json::to_vec(&*h).unwrap_or_default()
    };
    let _ = std::fs::create_dir_all(config::history_dir());
    let _ = config::write_private(&history_path(&id), &data);
}

fn load_history(id: &str) -> VecDeque<EventEnvelope> {
    std::fs::read(history_path(id)).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

/// Claude refusing an API key that the user's own login would not need.
fn is_credential_conflict(err: &str) -> bool {
    let e = err.to_lowercase();
    e.contains("credit balance is too low")
        || (e.contains("connectors are disabled because") && e.contains("auth source"))
        || e.contains("invalid api key")
        || e.contains("invalid x-api-key")
}

/// Deterministic fingerprint of every launch input that affects the running
/// child process; drift triggers an automatic restart once the session is idle.
fn launch_spec_hash(meta: &SessionMeta, cfg: &Config, claude_use_login: bool) -> String {
    use sha2::{Digest, Sha256};
    let def = agents::find_def(cfg, &meta.agent);
    let strip_api_key = meta.use_login
        || (def.as_ref().is_some_and(|d| d.protocol == Protocol::Claude) && claude_use_login);
    let mut env_pairs: Vec<(&str, &str)> = def
        .as_ref()
        .map(|d| d.env.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect())
        .unwrap_or_default();
    env_pairs.sort_unstable();
    let payload = json!({
        "agent": meta.agent,
        "cwd": meta.cwd.to_string_lossy(),
        "model": meta.model,
        "effort": meta.effort,
        "access": meta.access,
        "extra_args": meta.extra_args,
        "instructions": meta.instructions,
        "ephemeral": meta.ephemeral,
        "app_name": meta.app_name,
        "agent_home": meta.agent_home.as_ref().map(|p| p.to_string_lossy().into_owned()),
        "strip_api_key": strip_api_key,
        "commands": def.as_ref().map(|d| &d.commands),
        "args": def.as_ref().map(|d| &d.args),
        "env": env_pairs,
    });
    Sha256::digest(payload.to_string().as_bytes()).iter().take(8).map(|b| format!("{b:02x}")).collect()
}

const EARLY_CRASH_WINDOW: Duration = Duration::from_secs(15);
const EARLY_RESUME_RESET_THRESHOLD: u32 = 2;
const EARLY_CRASH_CIRCUIT_THRESHOLD: u32 = 3;

#[derive(Debug, Clone)]
struct ExitFacts<'a> {
    outcome: &'a str,
    error: &'a str,
    is_claude: bool,
    use_login: bool,
    has_api_key: bool,
    had_activity: bool,
    aborting: bool,
    has_native_id: bool,
    resume_retried: bool,
    elapsed: Duration,
    early_resume_failures: u32,
    consecutive_early_crashes: u32,
    process_exited: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExitAction {
    CredentialFallback,
    ResetBadNativeId { reason: &'static str },
    CircuitBreak,
    Finish,
}

/// Errors caused by external auth, quota/rate-limit, network, or model
/// availability problems rather than a corrupt resumed native session.
/// Never clear `native_id` on these errors so long conversations are not lost.
fn is_non_resume_error(err: &str) -> bool {
    let e = err.to_ascii_lowercase();
    const PATTERNS: &[&str] = &[
        // Auth / login expiry
        "401",
        "unauthorized",
        "unauthenticated",
        "not logged in",
        "login required",
        "please run /login",
        "sign-in required",
        "sign in again",
        "re-authenticate",
        "token expired",
        "session expired",
        "credentials expired",
        "invalid api key",
        "invalid x-api-key",
        "authentication failed",
        "authentication_error",
        "access token could not be refreshed",
        "token_revoked",
        "token_invalidated",
        // Quota / rate limit / overload
        "429",
        "rate limit",
        "rate_limit",
        "too many requests",
        "quota",
        "credit balance",
        "usage limit",
        "billing",
        "overloaded",
        "529",
        "503",
        // Network / transport / timeout
        "econnrefused",
        "econnreset",
        "etimedout",
        "enotfound",
        "dns",
        "network error",
        "network is unreachable",
        "socket hang up",
        "connection reset",
        "connection refused",
        "fetch failed",
        "tls",
        "ssl",
        "certificate",
        "timed out",
        "timeout",
        // Model availability
        "model_not_found",
        "model not found",
        "unsupported model",
        "invalid model",
        "does not exist",
        "not available on your",
        "not supported when using",
    ];
    PATTERNS.iter().any(|p| e.contains(p))
}

/// Pure decision function centralizing turn-failure and early-exit recovery:
/// API-key fallback, broken-resume auto-reset, and early-crash circuit breaking.
fn plan_exit(f: &ExitFacts<'_>) -> ExitAction {
    if f.aborting || f.outcome != "failed" {
        return ExitAction::Finish;
    }
    if f.is_claude && !f.use_login && !f.had_activity && f.has_api_key && is_credential_conflict(f.error) {
        return ExitAction::CredentialFallback;
    }
    if !f.had_activity && !f.resume_retried && f.has_native_id && f.error.contains("No conversation found with session ID") {
        return ExitAction::ResetBadNativeId { reason: "missing_session_id" };
    }
    let early_zero = !f.had_activity && f.elapsed <= EARLY_CRASH_WINDOW;
    if f.process_exited
        && early_zero
        && !is_non_resume_error(f.error)
        && f.has_native_id
        && !f.resume_retried
        && f.early_resume_failures >= EARLY_RESUME_RESET_THRESHOLD
    {
        return ExitAction::ResetBadNativeId { reason: "repeated_early_resume_crash" };
    }
    if f.process_exited
        && early_zero
        && !is_non_resume_error(f.error)
        && f.consecutive_early_crashes >= EARLY_CRASH_CIRCUIT_THRESHOLD
    {
        return ExitAction::CircuitBreak;
    }
    ExitAction::Finish
}

fn normalize_lexical(path: &std::path::Path) -> Option<PathBuf> {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(c.as_os_str()),
            Component::CurDir => {}
            Component::Normal(n) => out.push(n),
            Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
        }
    }
    Some(out)
}

fn canonicalize_existing_prefix(path: &std::path::Path) -> PathBuf {
    let mut tail = Vec::new();
    let mut cur = path.to_path_buf();
    loop {
        if let Ok(real) = std::fs::canonicalize(&cur) {
            return tail.into_iter().rev().fold(real, |acc, part| acc.join(part));
        }
        match (cur.file_name().map(|n| n.to_os_string()), cur.parent()) {
            (Some(name), Some(parent)) => {
                tail.push(name);
                cur = parent.to_path_buf();
            }
            _ => return path.to_path_buf(),
        }
    }
}

/// Whether `raw_path` resolves inside `cwd` without touching `.git`.
fn path_allowed_in_auto(cwd: &std::path::Path, raw_path: &str) -> bool {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return false;
    }
    let given = expand_home(PathBuf::from(trimmed));
    let joined = if given.is_absolute() { given } else { cwd.join(given) };
    let Some(norm_target) = normalize_lexical(&joined) else {
        return false;
    };
    let Some(norm_cwd) = normalize_lexical(cwd) else {
        return false;
    };
    let real_cwd = canonicalize_existing_prefix(&norm_cwd);
    let real_target = canonicalize_existing_prefix(&norm_target);
    let Ok(rel) = real_target.strip_prefix(&real_cwd) else {
        return false;
    };
    !rel.components().any(|c| c.as_os_str() == ".git")
}

fn is_dangerous_auto_command(cmd: &str) -> bool {
    let lower = cmd.to_ascii_lowercase();
    let padded = format!(" {lower} ");
    padded.contains(" sudo ")
        || padded.contains(" rm -rf / ")
        || padded.contains(" rm -fr / ")
        || padded.contains(" rm -rf ~")
        || padded.contains(" rm -fr ~")
        || padded.contains(" mkfs")
        || padded.contains(" dd if=")
        || lower.contains(".git/")
        || lower.ends_with("/.git")
}

/// Non-interactive permission decision for a tool request under `access`.
/// Aligns `auto` across Claude/ACP with Codex's non-interactive `workspace-write`
/// policy so headless hubs never hang in `waiting`: workspace-scoped edits and
/// ordinary commands are allowed, while out-of-workspace file writes, `.git`
/// writes, and privilege-escalating/destructive commands are denied immediately.
fn permission_policy(
    access: &str,
    allow_session: bool,
    tool: &str,
    input: &Value,
    cwd: &std::path::Path,
) -> Option<(Decision, &'static str)> {
    match access {
        "read_only" => Some((Decision::Deny, "policy")),
        "full" => Some((Decision::Allow, "policy")),
        "auto" => {
            let lower = tool.to_ascii_lowercase();
            if matches!(lower.as_str(), "edit" | "write" | "write_file" | "file_write" | "multiedit" | "notebookedit") {
                let target = input["file_path"]
                    .as_str()
                    .or_else(|| input["path"].as_str())
                    .or_else(|| input["notebook_path"].as_str());
                if target.is_some_and(|p| !path_allowed_in_auto(cwd, p)) {
                    return Some((Decision::Deny, "policy"));
                }
            } else if matches!(lower.as_str(), "bash" | "shell" | "command" | "execute") {
                let cmd = input["command"].as_str().or_else(|| input["cmd"].as_str()).unwrap_or_default();
                if is_dangerous_auto_command(cmd) {
                    return Some((Decision::Deny, "policy"));
                }
            }
            Some((Decision::Allow, "policy"))
        }
        _ if allow_session => Some((Decision::AllowSession, "session")),
        _ => None,
    }
}

struct Pending {
    key: String,
    expires: Instant,
}

struct Running {
    turn_id: String,
    started: Instant,
    last_output: Instant,
    first_event_ms: Option<u64>,
    first_text_ms: Option<u64>,
    launch_ms: Option<u64>,
    open_steps: Option<Vec<agents::OpenStep>>,
    warm: bool,
    retrying: bool,
    activity: bool,
    aborting: Option<Instant>,
    /// Kept so a turn that failed before doing anything can be re-run
    /// (credential fallback, lost resume id).
    prompt: String,
    /// Answer text (not commentary) streamed since the turn's last tool call.
    answer: String,
}

#[allow(unused_assignments)]
async fn actor(mgr: Arc<Manager>, shared: Arc<Shared>, mut rx: mpsc::UnboundedReceiver<Cmd>) {
    let (dtx, mut drx) = mpsc::unbounded_channel::<(u64, DriverMsg)>();
    let mut driver: Option<Driver> = None;
    let mut permit: Option<OwnedSemaphorePermit> = None;
    let mut generation = 0u64;
    let mut queue: VecDeque<(String, String)> = VecDeque::new();
    let mut current: Option<Running> = None;
    let mut approvals: HashMap<String, Pending> = HashMap::new();
    let mut questions: HashMap<String, Pending> = HashMap::new();
    let mut resume_retried = false;
    let mut early_resume_failures = 0u32;
    let mut consecutive_early_crashes = 0u32;
    let mut circuit_until: Option<Instant> = None;
    let mut launch_ms: Option<u64> = None;
    let mut launch_open_steps: Option<Vec<agents::OpenStep>> = None;
    let mut running_spec_hash: Option<String> = None;
    let mut tick = tokio::time::interval(Duration::from_secs(5));
    let mut ticks: u64 = 0;
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    macro_rules! emit {
        ($e:expr) => {
            mgr.emit(&shared, $e)
        };
    }
    macro_rules! stop_driver {
        () => {
            if let Some(d) = driver.take() {
                d.shutdown().await;
            }
            permit = None;
            running_spec_hash = None;
            let stopped = {
                let mut m = shared.meta.lock().unwrap();
                m.live = false;
                tasks_stopped(&mut m)
            };
            if let Some(tasks) = stopped {
                emit!(AgentEvent::Tasks { tasks });
            }
        };
    }

    loop {
        let mut warm_requested = false;
        tokio::select! {
            cmd = rx.recv() => {
                let Some(cmd) = cmd else { break };
                match cmd {
                    Cmd::Prompt { turn_id, text, mode } => {
                        let running = current.as_ref().map(|r| r.turn_id.clone());
                        match (mode.as_str(), running, driver.as_mut()) {
                            ("steer", Some(into), Some(d)) => match d.steer(&text).await {
                                Ok(true) => emit!(AgentEvent::Steered { turn_id, into_turn_id: into }),
                                _ => {
                                    queue.push_back((turn_id.clone(), text));
                                    emit!(AgentEvent::Queued { turn_id, position: queue.len() });
                                }
                            },
                            ("interrupt", Some(_), Some(d)) => {
                                queue.push_front((turn_id, text));
                                if let Some(r) = current.as_mut() {
                                    if r.aborting.is_none() {
                                        r.aborting = Some(Instant::now());
                                        let _ = d.interrupt().await;
                                    }
                                }
                            }
                            (_, Some(_), _) => {
                                queue.push_back((turn_id.clone(), text));
                                emit!(AgentEvent::Queued { turn_id, position: queue.len() });
                            }
                            _ => queue.push_back((turn_id, text)),
                        }
                    }
                    Cmd::Abort => {
                        for (turn_id, _) in queue.drain(..) {
                            emit!(AgentEvent::TurnEnded { turn_id, outcome: "aborted".into(), error: Some("cancelled before start".into()), error_code: None, usage: None, timing: None, text: None });
                        }
                        if let Some(r) = current.as_mut() {
                            if r.aborting.is_none() {
                                r.aborting = Some(Instant::now());
                                if let Some(d) = driver.as_mut() {
                                    if let Err(e) = d.interrupt().await {
                                        emit!(AgentEvent::Error { message: format!("interrupt failed: {e:#}") });
                                    }
                                }
                            }
                        }
                    }
                    Cmd::Suspend => {
                        if current.is_none() && queue.is_empty() && driver.is_some() {
                            stop_driver!();
                            mgr.set_status(&shared, "suspended");
                        }
                    }
                    Cmd::Reconfigure => {
                        if current.is_none() && driver.is_some() {
                            stop_driver!();
                            mgr.set_status(&shared, "suspended");
                        }
                    }
                    Cmd::Warm => warm_requested = true,
                    Cmd::Approve { request_id, decision, done } => {
                        let res = match (approvals.remove(&request_id), driver.as_mut()) {
                            (Some(p), Some(d)) => {
                                let r = d.respond(&p.key, decision).await;
                                emit!(AgentEvent::PermissionResolved { request_id, decision: decision.as_str().into(), by: "client".into() });
                                if r.is_ok() && decision == Decision::AllowSession {
                                    let changed = !std::mem::replace(&mut shared.meta.lock().unwrap().allow_session, true);
                                    if changed {
                                        mgr.persist();
                                    }
                                }
                                r
                            }
                            _ => Err(anyhow!("no pending permission request `{request_id}`")),
                        };
                        shared.meta.lock().unwrap().pending_approvals = approvals.len() + questions.len();
                        let _ = done.send(res);
                    }
                    Cmd::Answer { request_id, answers, done } => {
                        let res = match (questions.remove(&request_id), driver.as_mut()) {
                            (Some(p), Some(d)) => {
                                let r = d.respond_question(&p.key, answers.clone()).await;
                                let by = if answers.is_some() { "client" } else { "cancelled" };
                                let payload = answers
                                    .map(|m| serde_json::to_value(m).unwrap_or_else(|_| json!({})))
                                    .unwrap_or_else(|| json!({}));
                                emit!(AgentEvent::QuestionResolved {
                                    request_id,
                                    answers: payload,
                                    by: by.into(),
                                });
                                r
                            }
                            _ => Err(anyhow!("no pending question request `{request_id}`")),
                        };
                        shared.meta.lock().unwrap().pending_approvals = approvals.len() + questions.len();
                        if approvals.is_empty() && questions.is_empty() && shared.meta.lock().unwrap().status == "waiting" {
                            mgr.set_status(&shared, "running");
                        }
                        let _ = done.send(res);
                    }
                    Cmd::Close { done, shutdown } => {
                        // Every turn this ends gets its turn_ended, so no client
                        // (or history reader) waits for it forever.
                        let error = if shutdown { format!("the {} daemon stopped", crate::brand::get().display_name) } else { "the session was closed".to_string() };
                        let ended = current.take().map(|r| (r.turn_id.clone(), Some(timing(&r)))).into_iter().chain(queue.drain(..).map(|(t, _)| (t, None)));
                        for (turn_id, timing) in ended.collect::<Vec<_>>() {
                            emit!(AgentEvent::TurnEnded { turn_id, outcome: "aborted".into(), error: Some(error.clone()), error_code: None, usage: None, timing, text: None });
                        }
                        if shutdown {
                            save_history(&shared);
                        }
                        stop_driver!();
                        mgr.set_status(&shared, "closed");
                        let _ = done.send(());
                        return;
                    }
                }
            }
            Some((g, msg)) = drx.recv() => {
                if g != generation {
                    continue;
                }
                if let Some(r) = current.as_mut() {
                    r.last_output = Instant::now();
                    if matches!(msg, DriverMsg::Event(AgentEvent::TextDelta { .. } | AgentEvent::Reasoning { .. } | AgentEvent::ToolStart { .. }) | DriverMsg::Permission(_) | DriverMsg::Question(_)) {
                        let ms = r.started.elapsed().as_millis() as u64;
                        r.first_event_ms.get_or_insert(ms);
                    }
                }
                match msg {
                    DriverMsg::Event(e) => {
                        if let Some(r) = current.as_mut() {
                            match &e {
                                AgentEvent::TextDelta { text, phase } => {
                                    r.activity = true;
                                    r.retrying = false;
                                    if !text.is_empty() {
                                        r.first_text_ms.get_or_insert(r.started.elapsed().as_millis() as u64);
                                    }
                                    if phase.is_none() {
                                        r.answer.push_str(text);
                                    }
                                }
                                AgentEvent::ToolStart { .. } => {
                                    r.activity = true;
                                    r.retrying = false;
                                    r.answer.clear();
                                }
                                AgentEvent::Reasoning { .. } => {
                                    r.activity = true;
                                    r.retrying = false;
                                }
                                AgentEvent::Retrying { .. } => r.retrying = true,
                                _ => {}
                            }
                        }
                        if let AgentEvent::Info { model: Some(m), .. } = &e {
                            // What the runtime runs; `model` stays what was asked for.
                            shared.meta.lock().unwrap().current_model = Some(m.clone());
                        }
                        if let AgentEvent::Tasks { tasks } = &e {
                            let mut m = shared.meta.lock().unwrap();
                            m.tasks = tasks.clone();
                            m.last_active_at = now_ms();
                        }
                        emit!(e);
                    }
                    DriverMsg::NativeId(id) => {
                        shared.meta.lock().unwrap().native_id = Some(id);
                        mgr.persist();
                    }
                    DriverMsg::Permission(ask) => {
                        let (access, allow_session, cwd) = {
                            let m = shared.meta.lock().unwrap();
                            (m.access.clone(), m.allow_session, m.cwd.clone())
                        };
                        let request_id = short_id();
                        let timeout = mgr.cfg.read().unwrap().approval_timeout_secs;
                        let policy = permission_policy(&access, allow_session, &ask.tool, &ask.input, &cwd);
                        let decided_by = policy.filter(|_| driver.is_some()).map(|(_, by)| by.to_string());
                        emit!(AgentEvent::PermissionRequest {
                            request_id: request_id.clone(),
                            tool: ask.tool,
                            title: ask.title,
                            input: ask.input,
                            options: ask.options,
                            expires_at: now_ms() + timeout * 1000,
                            decided_by,
                        });
                        match (policy, driver.as_mut()) {
                            (Some((dec, by)), Some(d)) => {
                                let _ = d.respond(&ask.key, dec).await;
                                emit!(AgentEvent::PermissionResolved { request_id, decision: dec.as_str().into(), by: by.into() });
                            }
                            _ => {
                                approvals.insert(request_id, Pending { key: ask.key, expires: Instant::now() + Duration::from_secs(timeout) });
                                mgr.set_status(&shared, "waiting");
                            }
                        }
                        shared.meta.lock().unwrap().pending_approvals = approvals.len() + questions.len();
                    }
                    DriverMsg::PermissionCancelled(key) => {
                        let ids: Vec<String> = approvals.iter().filter(|(_, p)| p.key == key).map(|(k, _)| k.clone()).collect();
                        for id in ids {
                            approvals.remove(&id);
                            emit!(AgentEvent::PermissionResolved { request_id: id, decision: "deny".into(), by: "cancelled".into() });
                        }
                        shared.meta.lock().unwrap().pending_approvals = approvals.len() + questions.len();
                    }
                    DriverMsg::Question(ask) => {
                        let (origin, access) = {
                            let m = shared.meta.lock().unwrap();
                            (m.origin.clone(), m.access.clone())
                        };
                        let request_id = short_id();
                        // Questions require human input for interactive sessions;
                        // headless remote hubs running in `full` access have no
                        // question UI and would otherwise stall for 30 minutes.
                        let timeout = mgr.cfg.read().unwrap().approval_timeout_secs.max(1800);
                        emit!(AgentEvent::QuestionRequest {
                            request_id: request_id.clone(),
                            questions: ask.questions,
                            expires_at: now_ms() + timeout * 1000,
                        });
                        if should_auto_decline_question(&origin, &access) {
                            if let Some(d) = driver.as_mut() {
                                let _ = d.respond_question(&ask.key, None).await;
                            }
                            emit!(AgentEvent::QuestionResolved {
                                request_id,
                                answers: json!({}),
                                by: "policy".into(),
                            });
                        } else {
                            questions.insert(
                                request_id,
                                Pending { key: ask.key, expires: Instant::now() + Duration::from_secs(timeout) },
                            );
                            mgr.set_status(&shared, "waiting");
                        }
                        shared.meta.lock().unwrap().pending_approvals = approvals.len() + questions.len();
                    }
                    DriverMsg::QuestionCancelled(key) => {
                        let ids: Vec<String> = questions.iter().filter(|(_, p)| p.key == key).map(|(k, _)| k.clone()).collect();
                        for id in ids {
                            questions.remove(&id);
                            emit!(AgentEvent::QuestionResolved { request_id: id, answers: json!({}), by: "cancelled".into() });
                        }
                        shared.meta.lock().unwrap().pending_approvals = approvals.len() + questions.len();
                    }
                    DriverMsg::TurnDone { outcome, error, usage, text } => {
                        let Some(r) = current.take() else { continue };
                        cancel_approvals(&mgr, &shared, &mut approvals, &mut questions);
                        let (agent, use_login, native) = {
                            let m = shared.meta.lock().unwrap();
                            (m.agent.clone(), m.use_login, m.native_id.clone())
                        };
                        let is_claude = agents::find_def(&mgr.cfg(), &agent).map(|d| d.protocol == Protocol::Claude).unwrap_or(false);
                        let err = error.clone().unwrap_or_default();
                        let elapsed = r.started.elapsed();
                        if outcome == "completed" || r.activity {
                            early_resume_failures = 0;
                            consecutive_early_crashes = 0;
                            resume_retried = false;
                        }
                        match plan_exit(&ExitFacts {
                            outcome: &outcome,
                            error: &err,
                            is_claude,
                            use_login,
                            has_api_key: API_KEY_VARS.iter().any(|k| shellenv::has_var(k)),
                            had_activity: r.activity,
                            aborting: r.aborting.is_some(),
                            has_native_id: native.is_some(),
                            resume_retried,
                            elapsed,
                            early_resume_failures,
                            consecutive_early_crashes,
                            process_exited: false,
                        }) {
                            ExitAction::CredentialFallback => {
                                shared.meta.lock().unwrap().use_login = true;
                                mgr.claude_use_login.store(true, Ordering::SeqCst);
                                let _ = config::write_private(&config::home().join("state.json"), json!({"claude_use_login": true}).to_string().as_bytes());
                                emit!(AgentEvent::Retrying { message: "API key rejected; retrying with the CLI's own login".into() });
                                stop_driver!();
                                queue.push_front((r.turn_id, r.prompt));
                                continue;
                            }
                            ExitAction::ResetBadNativeId { reason } => {
                                resume_retried = true;
                                early_resume_failures = 0;
                                shared.meta.lock().unwrap().native_id = None;
                                crate::daemon_log::warn("session", format!("resetting bad native_id: agent={agent} reason={reason}"));
                                emit!(AgentEvent::Error { message: "the previous conversation could not be resumed; starting a new one".into() });
                                stop_driver!();
                                queue.push_front((r.turn_id, r.prompt));
                                continue;
                            }
                            ExitAction::CircuitBreak | ExitAction::Finish => {}
                        }
                        let (outcome, error) = if r.aborting.is_some() { ("aborted".to_string(), None) } else { (outcome, error) };
                        let error = match (&outcome[..], error) {
                            ("completed", _) => None,
                            (_, e) => e,
                        };
                        {
                            let mut m = shared.meta.lock().unwrap();
                            m.turns += 1;
                            m.last_active_at = now_ms();
                        }
                        let t = timing(&r);
                        let text = final_text(&outcome, text, &r.answer);
                        // Observers acting on turn_ended must already see the
                        // session as idle; the status event still follows it.
                        let idle = queue.is_empty();
                        if idle {
                            shared.meta.lock().unwrap().status = "idle".into();
                        }
                        let error_code = turn_error_code(&outcome, error.as_deref());
                        emit!(AgentEvent::TurnEnded { turn_id: r.turn_id, outcome, error, error_code, usage, timing: Some(t), text });
                        if idle {
                            emit!(AgentEvent::Status { status: "idle".into() });
                        }
                        save_history(&shared);
                        mgr.persist();
                    }
                    DriverMsg::Exited(reason) => {
                        driver = None;
                        permit = None;
                        running_spec_hash = None;
                        let stopped = {
                            let mut m = shared.meta.lock().unwrap();
                            m.live = false;
                            tasks_stopped(&mut m)
                        };
                        if let Some(tasks) = stopped {
                            emit!(AgentEvent::Tasks { tasks });
                        }
                        cancel_approvals(&mgr, &shared, &mut approvals, &mut questions);
                        if let Some(r) = current.take() {
                            let elapsed = r.started.elapsed();
                            let (agent, use_login, native) = {
                                let m = shared.meta.lock().unwrap();
                                (m.agent.clone(), m.use_login, m.native_id.clone())
                            };
                            let is_claude = agents::find_def(&mgr.cfg(), &agent).map(|d| d.protocol == Protocol::Claude).unwrap_or(false);
                            let reason = reason.trim();
                            let err_msg = if reason.is_empty() {
                                "agent process exited".to_string()
                            } else {
                                format!("agent process exited: {reason}")
                            };
                            if r.aborting.is_none()
                                && !r.activity
                                && elapsed <= EARLY_CRASH_WINDOW
                                && !is_non_resume_error(&err_msg)
                            {
                                consecutive_early_crashes = consecutive_early_crashes.saturating_add(1);
                                if native.is_some() {
                                    early_resume_failures = early_resume_failures.saturating_add(1);
                                }
                            } else if r.activity {
                                consecutive_early_crashes = 0;
                                early_resume_failures = 0;
                                resume_retried = false;
                            }
                            let action = plan_exit(&ExitFacts {
                                outcome: if r.aborting.is_some() { "aborted" } else { "failed" },
                                error: &err_msg,
                                is_claude,
                                use_login,
                                has_api_key: API_KEY_VARS.iter().any(|k| shellenv::has_var(k)),
                                had_activity: r.activity,
                                aborting: r.aborting.is_some(),
                                has_native_id: native.is_some(),
                                resume_retried,
                                elapsed,
                                early_resume_failures,
                                consecutive_early_crashes,
                                process_exited: true,
                            });
                            match action {
                                ExitAction::CredentialFallback => {
                                    shared.meta.lock().unwrap().use_login = true;
                                    mgr.claude_use_login.store(true, Ordering::SeqCst);
                                    let _ = config::write_private(&config::home().join("state.json"), json!({"claude_use_login": true}).to_string().as_bytes());
                                    emit!(AgentEvent::Retrying { message: "API key rejected; retrying with the CLI's own login".into() });
                                    queue.push_front((r.turn_id, r.prompt));
                                    mgr.set_status(&shared, "suspended");
                                    continue;
                                }
                                ExitAction::ResetBadNativeId { reason: reset_reason } => {
                                    resume_retried = true;
                                    early_resume_failures = 0;
                                    shared.meta.lock().unwrap().native_id = None;
                                    crate::daemon_log::warn("session", format!("resetting bad native_id after early exit: agent={agent} reason={reset_reason}"));
                                    emit!(AgentEvent::Error {
                                        message: "the agent exited repeatedly while resuming; starting a fresh conversation".into(),
                                    });
                                    mgr.persist();
                                    queue.push_front((r.turn_id, r.prompt));
                                    mgr.set_status(&shared, "suspended");
                                    continue;
                                }
                                ExitAction::CircuitBreak => {
                                    let cb_err = format!(
                                        "{err_msg} (circuit breaker: {consecutive_early_crashes} consecutive early crashes without output)"
                                    );
                                    let error_code = turn_error_code("failed", Some(&cb_err));
                                    consecutive_early_crashes = 0;
                                    circuit_until = Some(Instant::now() + EARLY_CRASH_WINDOW);
                                    let t = timing(&r);
                                    emit!(AgentEvent::TurnEnded {
                                        turn_id: r.turn_id,
                                        outcome: "failed".into(),
                                        error: Some(cb_err.clone()),
                                        error_code: error_code.clone(),
                                        usage: None,
                                        timing: Some(t),
                                        text: None,
                                    });
                                    for (queued_id, _) in queue.drain(..) {
                                        emit!(AgentEvent::TurnEnded {
                                            turn_id: queued_id,
                                            outcome: "failed".into(),
                                            error: Some(cb_err.clone()),
                                            error_code: error_code.clone(),
                                            usage: None,
                                            timing: None,
                                            text: None,
                                        });
                                    }
                                    save_history(&shared);
                                }
                                ExitAction::Finish => {
                                    let (outcome, error) = if r.aborting.is_some() {
                                        ("aborted".to_string(), None)
                                    } else {
                                        ("failed".to_string(), Some(err_msg))
                                    };
                                    let t = timing(&r);
                                    let error_code = turn_error_code(&outcome, error.as_deref());
                                    emit!(AgentEvent::TurnEnded { turn_id: r.turn_id, outcome, error, error_code, usage: None, timing: Some(t), text: None });
                                    save_history(&shared);
                                }
                            }
                        }
                        mgr.set_status(&shared, "suspended");
                    }
                }
            }
            _ = tick.tick() => {
                ticks += 1;
                let cfg = mgr.cfg();
                // Unanswered permission requests are denied, so a missing
                // client can never hang a turn forever.
                let expired: Vec<String> = approvals.iter().filter(|(_, p)| p.expires <= Instant::now()).map(|(k, _)| k.clone()).collect();
                for id in expired {
                    if let (Some(p), Some(d)) = (approvals.remove(&id), driver.as_mut()) {
                        let _ = d.respond(&p.key, Decision::Deny).await;
                    }
                    emit!(AgentEvent::PermissionResolved { request_id: id, decision: "deny".into(), by: "timeout".into() });
                }
                let expired_q: Vec<String> = questions.iter().filter(|(_, p)| p.expires <= Instant::now()).map(|(k, _)| k.clone()).collect();
                for id in expired_q {
                    if let (Some(p), Some(d)) = (questions.remove(&id), driver.as_mut()) {
                        let _ = d.respond_question(&p.key, None).await;
                    }
                    emit!(AgentEvent::QuestionResolved { request_id: id, answers: json!({}), by: "timeout".into() });
                }
                shared.meta.lock().unwrap().pending_approvals = approvals.len() + questions.len();
                if approvals.is_empty() && questions.is_empty() && shared.meta.lock().unwrap().status == "waiting" {
                    mgr.set_status(&shared, "running");
                }
                let mut kill_reason: Option<String> = None;
                if let Some(r) = current.as_ref() {
                    let idle = r.last_output.elapsed();
                    if ticks.is_multiple_of(3) {
                        emit!(AgentEvent::Heartbeat {
                            turn_id: r.turn_id.clone(),
                            elapsed_ms: r.started.elapsed().as_millis() as u64,
                            idle_ms: idle.as_millis() as u64,
                            stalled: idle > Duration::from_secs(60) && approvals.is_empty() && questions.is_empty(),
                        });
                    }
                    if r.aborting.map(|t| t.elapsed() > Duration::from_secs(10)).unwrap_or(false) {
                        kill_reason = Some(String::new());
                    } else if r.retrying && cfg.stall_timeout_secs > 0 && idle > Duration::from_secs(cfg.stall_timeout_secs) && approvals.is_empty() && questions.is_empty() {
                        kill_reason = Some(format!("stalled: no output for {}s after a model retry", idle.as_secs()));
                    } else if cfg.turn_timeout_secs > 0 && r.started.elapsed() > Duration::from_secs(cfg.turn_timeout_secs) {
                        kill_reason = Some(format!("turn exceeded {}s", cfg.turn_timeout_secs));
                    }
                }
                if let Some(reason) = kill_reason {
                    // The runtime did not end the turn itself: stop the tree.
                    stop_driver!();
                    cancel_approvals(&mgr, &shared, &mut approvals, &mut questions);
                    if let Some(r) = current.take() {
                        let (outcome, error) = if reason.is_empty() { ("aborted".to_string(), None) } else { ("failed".to_string(), Some(reason)) };
                        let t = timing(&r);
                        let error_code = turn_error_code(&outcome, error.as_deref());
                        emit!(AgentEvent::TurnEnded { turn_id: r.turn_id, outcome, error, error_code, usage: None, timing: Some(t), text: None });
                        save_history(&shared);
                    }
                    mgr.set_status(&shared, "suspended");
                }
            }
        }

        // Reconcile config drift on idle: if model / effort / access / env
        // changed while a turn was running, restart the live driver so it
        // converges before running the next turn.
        if current.is_none() && driver.is_some() {
            let cfg = mgr.cfg();
            let desired_hash = {
                let m = shared.meta.lock().unwrap();
                launch_spec_hash(&m, &cfg, mgr.claude_use_login.load(Ordering::SeqCst))
            };
            if running_spec_hash.as_deref() != Some(desired_hash.as_str()) {
                let (sid, agent) = {
                    let m = shared.meta.lock().unwrap();
                    (m.id.clone(), m.agent.clone())
                };
                crate::daemon_log::info(
                    "session",
                    format!("reconciling launch spec drift: session={sid} agent={agent} desired={desired_hash}"),
                );
                stop_driver!();
                if queue.is_empty() {
                    mgr.set_status(&shared, "suspended");
                }
            }
        }

        // Circuit-breaker cooldown: fail queued turns fast without respawning a
        // crashing CLI until the cooldown window elapses.
        if let Some(until) = circuit_until {
            if Instant::now() < until {
                warm_requested = false;
                if !queue.is_empty() {
                    let secs = until.saturating_duration_since(Instant::now()).as_secs().max(1);
                    let msg = format!("circuit breaker active after repeated early crashes; retry in {secs}s");
                    let error_code = turn_error_code("failed", Some(&msg));
                    for (queued_id, _) in queue.drain(..) {
                        emit!(AgentEvent::TurnEnded {
                            turn_id: queued_id,
                            outcome: "failed".into(),
                            error: Some(msg.clone()),
                            error_code: error_code.clone(),
                            usage: None,
                            timing: None,
                            text: None,
                        });
                    }
                    save_history(&shared);
                }
            } else {
                circuit_until = None;
            }
        }

        // Start the agent (for a queued turn, or a warm-up) and run turns.
        if driver.is_none() && (!queue.is_empty() && current.is_none() || warm_requested) {
            let for_turn = !queue.is_empty();
            // Budget: a free slot, else evict an idle session; warm-ups never evict.
            if permit.is_none() {
                permit = mgr.budget.clone().try_acquire_owned().ok();
                if permit.is_none() && for_turn {
                    let my_id = shared.meta.lock().unwrap().id.clone();
                    mgr.set_status(&shared, "waiting");
                    mgr.evict_one(&my_id);
                    permit = tokio::time::timeout(Duration::from_secs(30), mgr.budget.clone().acquire_owned()).await.ok().and_then(|p| p.ok());
                    if permit.is_none() {
                        // Over budget with nothing idle: run anyway rather than starve.
                        emit!(AgentEvent::Error { message: "process budget exhausted; starting anyway".into() });
                    }
                }
            }
            if permit.is_some() || for_turn {
                generation = mgr.generation.fetch_add(1, Ordering::SeqCst);
                let cfg = mgr.cfg();
                let claude_use_login = mgr.claude_use_login.load(Ordering::SeqCst);
                let (spec, spec_hash, context_lost) = {
                    let m = shared.meta.lock().unwrap();
                    let hash = launch_spec_hash(&m, &cfg, claude_use_login);
                    let spec = agents::find_def(&cfg, &m.agent).map(|def| SpawnSpec {
                        strip_api_key: m.use_login || (def.protocol == Protocol::Claude && claude_use_login),
                        def,
                        cwd: m.cwd.clone(),
                        model: m.model.clone(),
                        effort: m.effort.clone(),
                        // An ephemeral conversation was never saved: start over.
                        resume: if m.ephemeral { None } else { m.native_id.clone() },
                        access: m.access.clone(),
                        tool_output_limit: cfg.tool_output_limit,
                        generation,
                        extra_args: m.extra_args.clone(),
                        instructions: m.instructions.clone(),
                        ephemeral: m.ephemeral,
                        unattended: false,
                        app_name: m.app_name.clone(),
                        agent_home: m.agent_home.clone(),
                    });
                    (spec, hash, m.ephemeral && m.native_id.is_some())
                };
                if context_lost {
                    emit!(AgentEvent::Error { message: "ephemeral session: the agent restarted without its earlier context".into() });
                }
                mgr.set_status(&shared, "starting");
                let t0 = Instant::now();
                let res = match spec {
                    Some(spec) => Driver::spawn(&spec, dtx.clone()).await,
                    None => Err(agents::SpawnError { error: anyhow!("agent is no longer configured"), open_steps: Vec::new() }),
                };
                match res {
                    Ok((d, open_steps)) => {
                        driver = Some(d);
                        running_spec_hash = Some(spec_hash);
                        shared.meta.lock().unwrap().live = true;
                        // Only a launch on the turn's path makes the turn cold.
                        launch_ms = for_turn.then(|| t0.elapsed().as_millis() as u64);
                        launch_open_steps = for_turn.then_some(open_steps);
                        mgr.set_status(&shared, "idle");
                    }
                    Err(e) => {
                        permit = None;
                        running_spec_hash = None;
                        let failed_timing = (!e.open_steps.is_empty()).then(|| {
                            json!({
                                "warm": false,
                                "launch_ms": t0.elapsed().as_millis() as u64,
                                "open_steps": e.open_steps,
                            })
                        });
                        if let Some((turn_id, _)) = queue.pop_front() {
                            let err = format!("{:#}", e.error);
                            let error_code = turn_error_code("failed", Some(&err));
                            emit!(AgentEvent::TurnEnded {
                                turn_id,
                                outcome: "failed".into(),
                                error: Some(err),
                                error_code,
                                usage: None,
                                timing: failed_timing,
                                text: None,
                            });
                        } else {
                            let (sid, agent) = {
                                let m = shared.meta.lock().unwrap();
                                (m.id.clone(), m.agent.clone())
                            };
                            crate::daemon_log::error("session", format!("start failed: session={sid} agent={agent} error={:#}", e.error));
                            emit!(AgentEvent::Error { message: format!("warm-up failed: {:#}", e.error) });
                        }
                        save_history(&shared);
                        mgr.set_status(&shared, "suspended");
                    }
                }
            }
        }
        while current.is_none() {
            let Some(d) = driver.as_mut() else { break };
            let Some((turn_id, text)) = queue.pop_front() else { break };
            emit!(AgentEvent::TurnStarted { turn_id: turn_id.clone() });
            // On disk before the turn runs: a daemon that dies during it
            // leaves a record the next one ends (`unfinished_turns`).
            save_history(&shared);
            mgr.set_status(&shared, "running");
            let now = Instant::now();
            let cold = launch_ms.take();
            let steps = launch_open_steps.take();
            match d.prompt(&text).await {
                Ok(()) => {
                    current = Some(Running {
                        turn_id,
                        started: now,
                        last_output: now,
                        first_event_ms: None,
                        first_text_ms: None,
                        launch_ms: cold,
                        open_steps: steps,
                        warm: cold.is_none(),
                        retrying: false,
                        activity: false,
                        aborting: None,
                        prompt: text,
                        answer: String::new(),
                    })
                }
                Err(e) => {
                    let err = format!("{e:#}");
                    let error_code = turn_error_code("failed", Some(&err));
                    emit!(AgentEvent::TurnEnded { turn_id, outcome: "failed".into(), error: Some(err), error_code, usage: None, timing: None, text: None });
                    save_history(&shared);
                }
            }
        }
        if current.is_none() && driver.is_some() && approvals.is_empty() && questions.is_empty() {
            mgr.set_status(&shared, "idle");
        }
        shared.meta.lock().unwrap().queued = queue.len();
    }
}

fn turn_error_code(outcome: &str, error: Option<&str>) -> Option<String> {
    if outcome != "failed" {
        return None;
    }
    error.and_then(agents::error_class::classify).map(String::from)
}

fn should_auto_decline_question(origin: &str, access: &str) -> bool {
    origin != "local" && matches!(access, "full" | "auto")
}

fn cancel_approvals(
    mgr: &Manager,
    shared: &Shared,
    approvals: &mut HashMap<String, Pending>,
    questions: &mut HashMap<String, Pending>,
) {
    for (id, _) in approvals.drain() {
        mgr.emit(shared, AgentEvent::PermissionResolved { request_id: id, decision: "deny".into(), by: "cancelled".into() });
    }
    for (id, _) in questions.drain() {
        mgr.emit(shared, AgentEvent::QuestionResolved { request_id: id, answers: json!({}), by: "cancelled".into() });
    }
    shared.meta.lock().unwrap().pending_approvals = 0;
}

/// `turn_ended.text`: what the runtime reported as its answer, else the
/// answer text streamed after the turn's last tool call; only for a
/// completed turn, and never empty.
fn final_text(outcome: &str, reported: Option<String>, streamed: &str) -> Option<String> {
    if outcome != "completed" {
        return None;
    }
    let text = reported.filter(|t| !t.trim().is_empty()).unwrap_or_else(|| streamed.to_string());
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

fn timing(r: &Running) -> Value {
    let mut v = json!({
        "warm": r.warm,
        "launch_ms": r.launch_ms,
        "first_event_ms": r.first_event_ms,
        "first_text_ms": r.first_text_ms,
        "total_ms": r.started.elapsed().as_millis() as u64,
    });
    if let Some(steps) = &r.open_steps {
        if !steps.is_empty() {
            v["open_steps"] = json!(steps);
        }
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ToolImage;

    fn tool_end(n: usize) -> EventEnvelope {
        let images = (0..n).map(|_| ToolImage { mime_type: "image/png".into(), data: "AAAA".into(), omitted: false }).collect();
        EventEnvelope {
            session_id: "s".into(),
            seq: 0,
            ts: 0,
            event: AgentEvent::ToolEnd { call_id: "c".into(), ok: true, output: String::new(), images },
        }
    }

    fn meta(origin: &str, status: &str) -> SessionMeta {
        serde_json::from_value(json!({
            "id": "s", "agent": "claude", "cwd": "/tmp", "status": status,
            "created_at": 0, "last_active_at": 0, "origin": origin,
        }))
        .unwrap()
    }

    #[test]
    fn turns_left_open_by_a_dead_daemon() {
        let ev = |event: AgentEvent| EventEnvelope { session_id: "s".into(), seq: 0, ts: 0, event };
        let user = |t: &str| ev(AgentEvent::UserMessage { turn_id: t.into(), text: "x".into() });
        let ended = |t: &str| ev(AgentEvent::TurnEnded { turn_id: t.into(), outcome: "completed".into(), error: None, error_code: None, usage: None, timing: None, text: None });
        let history: VecDeque<_> = [
            user("a"),
            ev(AgentEvent::TurnStarted { turn_id: "a".into() }),
            ended("a"),
            user("b"),
            user("c"),
            ev(AgentEvent::Steered { turn_id: "c".into(), into_turn_id: "b".into() }),
            user("d"),
        ]
        .into();
        assert_eq!(unfinished_turns(&history), vec!["b", "d"]);
        assert!(unfinished_turns(&VecDeque::new()).is_empty());
    }

    #[test]
    fn final_text_prefers_the_runtime_and_needs_a_completed_turn() {
        assert_eq!(final_text("completed", Some("Done.".into()), "partial"), Some("Done.".into()));
        assert_eq!(final_text("completed", None, "\n\nAll set.\n"), Some("All set.".into()));
        assert_eq!(final_text("completed", Some("  ".into()), "streamed"), Some("streamed".into()));
        assert_eq!(final_text("completed", None, " "), None);
        assert_eq!(final_text("failed", Some("x".into()), "x"), None);
        assert_eq!(final_text("aborted", None, "half"), None);
    }

    #[test]
    fn a_hub_owns_only_the_sessions_it_created() {
        let sessions = [
            meta("https://a.example", "running"),
            meta("https://a.example", "idle"),
            meta("https://b.example", "running"),
            meta("local", "waiting"),
        ];
        let a = Origin::Hub { url: "https://a.example".into(), share_local: true };
        assert_eq!(busy_counts(&sessions, &a), (1, 2));
        assert_eq!(busy_counts(&sessions, &Origin::Local), (3, 0));
    }

    #[test]
    fn history_keeps_only_the_newest_images() {
        let mut history: VecDeque<_> = [tool_end(2), tool_end(1), tool_end(2)].into();
        age_out_images(&mut history, 3);
        let kept: Vec<Vec<bool>> = history
            .iter()
            .map(|e| match &e.event {
                AgentEvent::ToolEnd { images, .. } => images.iter().map(|i| !i.omitted).collect(),
                _ => vec![],
            })
            .collect();
        assert_eq!(kept, vec![vec![false, false], vec![true], vec![true, true]]);
    }

    #[test]
    fn resume_reuses_isolated_home_from_existing_native_session() {
        let mgr = Manager::new(Config::default());
        let mut old = meta("https://old.example/w/1", "suspended");
        old.id = "old1".into();
        old.agent = "codex".into();
        old.native_id = Some("01a24e8b-860a-7e40-a34b-dfb90231690b".into());
        old.agent_home = Some(PathBuf::from("/tmp/sumus-host/agents/codex"));
        let shared = Arc::new(Shared { meta: Mutex::new(old), history: Mutex::default(), seq: AtomicU64::new(0) });
        let (tx, _rx) = mpsc::unbounded_channel();
        mgr.sessions.lock().unwrap().insert("old1".into(), Handle { shared, tx });

        assert_eq!(
            mgr.agent_home_for_native("codex", "01a24e8b-860a-7e40-a34b-dfb90231690b"),
            Some(PathBuf::from("/tmp/sumus-host/agents/codex"))
        );
        assert_eq!(mgr.agent_home_for_native("claude", "01a24e8b-860a-7e40-a34b-dfb90231690b"), None);
        assert_eq!(mgr.agent_home_for_native("codex", "unknown"), None);
    }

    #[test]
    fn headless_remote_full_access_auto_declines_questions() {
        assert!(should_auto_decline_question("https://sumus.ai/api/sumus-host/w/ws1", "full"));
        assert!(should_auto_decline_question("https://sumus.ai/api/sumus-host/w/ws1", "auto"));
        assert!(!should_auto_decline_question("local", "full"));
        assert!(!should_auto_decline_question("https://sumus.ai/api/sumus-host/w/ws1", "ask"));
        assert!(!should_auto_decline_question("https://sumus.ai/api/sumus-host/w/ws1", "edit"));
    }

    #[test]
    fn launch_spec_hash_detects_config_drift() {
        let cfg = Config::default();
        let mut m = meta("local", "idle");
        let h1 = launch_spec_hash(&m, &cfg, false);
        assert_eq!(h1, launch_spec_hash(&m, &cfg, false));
        m.model = Some("claude-sonnet-4-6".into());
        let h2 = launch_spec_hash(&m, &cfg, false);
        assert_ne!(h1, h2);
        m.effort = Some("high".into());
        let h3 = launch_spec_hash(&m, &cfg, false);
        assert_ne!(h2, h3);
        m.access = "auto".into();
        let h4 = launch_spec_hash(&m, &cfg, false);
        assert_ne!(h3, h4);
        assert_ne!(h4, launch_spec_hash(&m, &cfg, true));
    }

    #[test]
    fn plan_exit_handles_credential_fallback_bad_resume_and_circuit_breaker() {
        let base = ExitFacts {
            outcome: "failed",
            error: "agent process exited",
            is_claude: false,
            use_login: false,
            has_api_key: false,
            had_activity: false,
            aborting: false,
            has_native_id: true,
            resume_retried: false,
            elapsed: Duration::from_secs(2),
            early_resume_failures: 0,
            consecutive_early_crashes: 1,
            process_exited: true,
        };
        assert_eq!(plan_exit(&base), ExitAction::Finish);
        assert_eq!(
            plan_exit(&ExitFacts { is_claude: true, has_api_key: true, error: "Credit balance is too low", ..base.clone() }),
            ExitAction::CredentialFallback
        );
        assert_eq!(
            plan_exit(&ExitFacts { error: "No conversation found with session ID abc", ..base.clone() }),
            ExitAction::ResetBadNativeId { reason: "missing_session_id" }
        );
        assert_eq!(
            plan_exit(&ExitFacts { early_resume_failures: EARLY_RESUME_RESET_THRESHOLD, ..base.clone() }),
            ExitAction::ResetBadNativeId { reason: "repeated_early_resume_crash" }
        );
        assert_eq!(
            plan_exit(&ExitFacts {
                resume_retried: true,
                early_resume_failures: 3,
                consecutive_early_crashes: EARLY_CRASH_CIRCUIT_THRESHOLD,
                ..base.clone()
            }),
            ExitAction::CircuitBreak
        );
        // External auth / rate-limit / network / model errors never reset native_id
        // or trip the early-crash circuit breaker, even after repeated failures.
        for external in [
            "HTTP 401 Unauthorized: token expired",
            "429 Too Many Requests: rate limit exceeded",
            "network error: ECONNRESET while connecting",
            "model_not_found: requested model does not exist",
        ] {
            assert_eq!(
                plan_exit(&ExitFacts {
                    error: external,
                    early_resume_failures: 5,
                    consecutive_early_crashes: 5,
                    ..base.clone()
                }),
                ExitAction::Finish,
                "must preserve native_id on external error: {external}"
            );
        }
        // Non-exit TurnDone failures do not trigger repeated_early_resume_crash.
        assert_eq!(
            plan_exit(&ExitFacts {
                process_exited: false,
                early_resume_failures: 5,
                consecutive_early_crashes: 5,
                ..base.clone()
            }),
            ExitAction::Finish
        );
        assert_eq!(
            plan_exit(&ExitFacts { had_activity: true, early_resume_failures: 5, consecutive_early_crashes: 5, ..base.clone() }),
            ExitAction::Finish
        );
        assert_eq!(
            plan_exit(&ExitFacts { aborting: true, early_resume_failures: 5, consecutive_early_crashes: 5, ..base }),
            ExitAction::Finish
        );
    }

    #[test]
    fn auto_access_resolves_permissions_non_interactively_within_workspace() {
        let cwd = std::env::temp_dir().join(format!("agl-auto-perm-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&cwd).unwrap();

        // Workspace edits and normal commands auto-allow without hanging in waiting.
        assert_eq!(
            permission_policy("auto", false, "Write", &json!({"file_path": "src/main.rs"}), &cwd),
            Some((Decision::Allow, "policy"))
        );
        assert_eq!(
            permission_policy("auto", false, "Bash", &json!({"command": "cargo test"}), &cwd),
            Some((Decision::Allow, "policy"))
        );
        assert_eq!(
            permission_policy("auto", false, "mcp__docs__search", &json!({"q": "rust"}), &cwd),
            Some((Decision::Allow, "policy"))
        );

        // Out-of-workspace writes, .git writes, and dangerous commands are denied immediately.
        assert_eq!(
            permission_policy("auto", false, "Edit", &json!({"file_path": "../outside.txt"}), &cwd),
            Some((Decision::Deny, "policy"))
        );
        assert_eq!(
            permission_policy("auto", false, "Write", &json!({"file_path": ".git/config"}), &cwd),
            Some((Decision::Deny, "policy"))
        );
        assert_eq!(
            permission_policy("auto", false, "Bash", &json!({"command": "sudo rm -rf /tmp/x"}), &cwd),
            Some((Decision::Deny, "policy"))
        );

        // Interactive modes still wait for approval when allow_session is false.
        assert_eq!(permission_policy("edit", false, "Bash", &json!({"command": "ls"}), &cwd), None);
        assert_eq!(permission_policy("ask", false, "Write", &json!({"file_path": "a.txt"}), &cwd), None);
        assert_eq!(permission_policy("read_only", false, "Write", &json!({"file_path": "a.txt"}), &cwd), Some((Decision::Deny, "policy")));

        let _ = std::fs::remove_dir_all(&cwd);
    }
}
