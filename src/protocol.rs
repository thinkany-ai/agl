//! Wire protocol shared by the local daemon socket, the hub link and the hub.
//!
//! Every message is one JSON object discriminated by `type`:
//! - `request`  {id, method, params}       caller -> daemon
//! - `response` {id, result?, error?}      daemon -> caller
//! - `event`    {session_id, seq, ts, event} daemon -> subscribers
//! - `hello`    {machine}                  daemon -> hub, first frame of a link

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Wire protocol version, sent in `hello` and `ping`. Bumped only for
/// incompatible changes; new fields and events are additive.
pub const PROTOCOL: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WireMsg {
    Request {
        id: String,
        method: String,
        #[serde(default)]
        params: Value,
    },
    Response {
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        result: Option<Value>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    Event(EventEnvelope),
    Hello {
        machine: MachineInfo,
    },
    /// Hub -> machine after a pairing-code connect: the machine's own token.
    Paired {
        token: String,
    },
    /// One piece of a message too large for the hub's request size limit
    /// (HTTP link): `data` is base64 of bytes `index` of `count` of the
    /// message's JSON, which the hub joins and reads once it has them all.
    Part {
        id: String,
        index: u32,
        count: u32,
        data: String,
    },
}

impl WireMsg {
    pub fn reply(id: String, res: anyhow::Result<Value>) -> Self {
        match res {
            Ok(v) => WireMsg::Response { id, result: Some(v), error: None },
            Err(e) => WireMsg::Response { id, result: None, error: Some(format!("{e:#}")) },
        }
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(self).expect("wire message serializes")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventEnvelope {
    pub session_id: String,
    pub seq: u64,
    pub ts: u64,
    pub event: AgentEvent,
}

/// Runtime-independent facts about a session. Every agent maps its native
/// stream onto these.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AgentEvent {
    /// Lifecycle: idle | running | suspended | closed | starting
    Status { status: String },
    /// A prompt was accepted (echoed so every viewer sees every input).
    UserMessage { turn_id: String, text: String },
    /// Prompt waits behind the running turn.
    Queued { turn_id: String, position: usize },
    TurnStarted { turn_id: String },
    /// Text for the user. `phase: "commentary"` marks an interim update the
    /// agent sends while it keeps working (Codex), not part of its answer.
    TextDelta {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        phase: Option<String>,
    },
    Reasoning { text: String },
    ToolStart {
        call_id: String,
        name: String,
        #[serde(default)]
        input: Value,
    },
    ToolEnd {
        call_id: String,
        ok: bool,
        /// The tool's text output, capped at `tool_output_limit`.
        #[serde(default)]
        output: String,
        /// Images the tool returned, e.g. computer-use screenshots.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<ToolImage>,
    },
    TurnEnded {
        turn_id: String,
        /// completed | failed | aborted
        outcome: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        /// Closed error category when `outcome == "failed"` (e.g.
        /// `auth_required`, `quota_exceeded`, `model_unavailable`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error_code: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        usage: Option<Value>,
        /// launch_ms, first_event_ms, first_text_ms, total_ms, warm
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timing: Option<Value>,
        /// The agent's final answer for a completed turn, without interim
        /// commentary or text written before its last tool call. Absent when
        /// unknown or empty, and for failed / aborted turns.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    /// The agent asks before running a tool. Answer with `session.approve`.
    PermissionRequest {
        request_id: String,
        tool: String,
        #[serde(default)]
        title: String,
        #[serde(default)]
        input: Value,
        /// Decisions this request accepts: allow, allow_session, deny.
        options: Vec<String>,
        /// Unix ms after which agl denies it.
        expires_at: u64,
        /// Set when agl answers it itself (`policy`: the session's access;
        /// `session`: an earlier `allow_session`). A `permission_resolved`
        /// follows at once; don't ask the user.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        decided_by: Option<String>,
    },
    /// decision: allow | allow_session | deny; by: client | policy | session | timeout | cancelled
    PermissionResolved { request_id: String, decision: String, by: String },
    /// The agent asks the user one or more structured questions (e.g. Claude
    /// `AskUserQuestion`, Codex `item/tool/requestUserInput`). Answer with
    /// `session.answer`.
    QuestionRequest {
        request_id: String,
        questions: Vec<QuestionItem>,
        /// Unix ms after which agl cancels it if unanswered.
        expires_at: u64,
    },
    /// answers: map of question key -> selected labels / custom text;
    /// by: client | timeout | cancelled
    QuestionResolved {
        request_id: String,
        #[serde(default)]
        answers: Value,
        by: String,
    },
    /// Every 15s while a turn runs. `stalled` after 60s without agent output.
    Heartbeat { turn_id: String, elapsed_ms: u64, idle_ms: u64, stalled: bool },
    /// The runtime is retrying a failed model request.
    Retrying {
        #[serde(default)]
        message: String,
    },
    /// A prompt was injected into the running turn instead of queued.
    Steered { turn_id: String, into_turn_id: String },
    /// The agent's plan / todo list (ACP `plan`, claude TodoWrite).
    Plan { entries: Value },
    /// The session's background tasks (claude: shell commands and subagents
    /// run in the background), sent whole whenever one starts or changes:
    /// those running, then the ones that ended while this process ran.
    /// They outlive the turn that started them; the session counts as busy
    /// while one runs. When the agent process goes, running ones are
    /// reported `stopped`.
    Tasks { tasks: Vec<BackgroundTask> },
    /// Native identity / model reported by the runtime.
    Info {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        native_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    Error { message: String },
}

/// One selectable option in a structured `QuestionRequest`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOption {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub recommended: bool,
}

/// One structured question in a `QuestionRequest`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionItem {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    pub prompt: String,
    #[serde(default)]
    pub options: Vec<QuestionOption>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub multi_select: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// A task an agent runs in the background, past the turn that started it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BackgroundTask {
    pub id: String,
    /// `bash` (a shell command), `agent` (a subagent), or the runtime's own word.
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub description: String,
    /// running | completed | failed | stopped
    pub status: String,
    /// Unix ms.
    #[serde(default)]
    pub started_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<u64>,
    /// How it ended, in the runtime's words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    /// Where its output is written, on the agent's machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_file: Option<String>,
}

impl BackgroundTask {
    pub fn running(&self) -> bool {
        self.status == "running"
    }
}

/// An image in a tool result, base64-encoded.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolImage {
    pub mime_type: String,
    /// Base64 data; empty when `omitted`.
    #[serde(default)]
    pub data: String,
    /// The data was dropped: too large, or aged out of the history.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub omitted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MachineInfo {
    pub machine_id: String,
    pub hostname: String,
    pub os: String,
    pub arch: String,
    pub version: String,
    /// Wire protocol version (`PROTOCOL`); 0 from agl ≤0.1.
    #[serde(default)]
    pub protocol: u32,
    pub agents: Vec<AgentInfo>,
    /// Built-in tools, available without an installed coding agent. Use
    /// tools.list for schemas filtered by the caller's link permissions.
    #[serde(default)]
    pub tools: Vec<String>,
    /// The user's home directory, for hubs that address files under it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub home: String,
    /// When this daemon started (unix ms). A new value means it restarted, so
    /// no turn the hub saw running on the old one is running any more.
    #[serde(default)]
    pub started_at: u64,
    /// The product this build is, when it ships agl under its own name
    /// (`brand::Product`): hubs can tell which app a machine runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub product: Option<crate::brand::Product>,
    /// The name the person gave this computer (macOS: System Settings →
    /// General → About → Name), when it has one apart from `hostname`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub computer_name: Option<String>,
    /// The kind of computer, as its maker names it ("MacBook Pro", "Mac
    /// mini"), when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentInfo {
    pub id: String,
    #[serde(default)]
    pub name: String,
    /// The agent's icon as SVG markup, square and sized by its container
    /// (agl 0.3.19+): the maker's mark for built-in agents, a custom agent's
    /// own `icon`. Absent when there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// claude | codex | acp | oneshot
    #[serde(default)]
    pub protocol: String,
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    /// What agl can do with it: warm (persistent process), approvals, steer, models.
    #[serde(default)]
    pub features: Vec<String>,
    /// ready | desktop-only (only its desktop app is installed) | not-found.
    /// Empty from agl 0.2.0 and earlier.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub status: String,
    /// The desktop app that ships this agent (macOS).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub desktop_app: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install: Option<InstallInfo>,
    /// Only when updates were checked: the newest published version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latest_version: Option<String>,
    /// Only when updates were checked: available | current | unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update: Option<String>,
    /// What the agent itself can do beyond code, as detected on this machine
    /// (agl 0.3.6+): `image_generation`, `web_search`, `browser`,
    /// `computer_use` (0.3.7+). Empty when
    /// none or unknown (custom agents, older agl).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub capabilities: Vec<String>,
    /// Managed auth actions supported by agl for this built-in agent (e.g. `login`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub auth_actions: Vec<String>,
}

/// How an agent is installed, updated or removed. Commands are for the user
/// to confirm; agl never runs them. They are written for a POSIX shell
/// (`sh -c`), and on Windows for PowerShell (`powershell -Command`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallInfo {
    /// For an installed agent: npm | bun | brew | winget | native | app-bundle |
    /// unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// npm package.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub package: Option<String>,
    /// npm global prefix the installed CLI lives in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    /// For a missing agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_command: Option<String>,
    /// For an installed agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update_command: Option<String>,
    /// For an installed agent whose removal agl knows (agl 0.3.24+). The
    /// agent's own settings and sign-in stay.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uninstall_command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guide: Option<String>,
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn short_id() -> String {
    uuid::Uuid::new_v4().simple().to_string()[..12].to_string()
}
