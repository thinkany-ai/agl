//! Agent drivers: one owned child process per live session.
//!
//! Each agent is reached through the best interface it offers:
//! - `claude`: persistent `claude -p` stream-json (control protocol for
//!   approvals, interrupt, model listing);
//! - `codex`: persistent `codex app-server` JSON-RPC (approvals, steer,
//!   interrupt, model/list);
//! - ACP agents (gemini, antigravity, kiro, trae, opencode, kimi, grok, …, plus any
//!   custom one):
//!   persistent JSON-RPC Agent Client Protocol;
//! - one-shot JSON CLIs (cursor-agent, pi): one process per turn with native
//!   resume.
//!
//! A driver turns `prompt` / `steer` / `interrupt` / `respond` calls into the
//! native protocol and reports [`DriverMsg`]s tagged with its generation so a
//! late message from a replaced process is recognisable.

mod acp;
pub mod auth;
mod claude;
mod codex;
pub mod error_class;
pub mod icons;
mod install;
pub mod isolation;
mod models_cache;
mod oneshot;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{bail, Result};
use serde_json::{json, Value};
use tokio::io::{AsyncBufRead, AsyncBufReadExt};
use tokio::sync::mpsc::UnboundedSender;

use crate::config::{self, Config, CustomAgent};
use crate::protocol::{AgentEvent, AgentInfo, ToolImage};
use crate::shellenv;

/// Largest JSON frame accepted from an agent; longer lines are dropped.
pub const MAX_FRAME: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    Claude,
    Codex,
    Acp,
    Cursor,
    Pi,
}

impl Protocol {
    pub fn name(self) -> &'static str {
        match self {
            Protocol::Claude => "claude",
            Protocol::Codex => "codex",
            Protocol::Acp => "acp",
            Protocol::Cursor | Protocol::Pi => "oneshot",
        }
    }
}

/// Typed capability contract for an agent driver. Deliberately omits `Default`
/// so adding a capability forces every protocol branch in
/// [`AgentDef::feature_contract`] to declare support explicitly at compile time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentFeatureContract {
    pub warm: bool,
    pub resume: bool,
    pub approvals: bool,
    pub steer: bool,
    pub interrupt: bool,
    pub models: bool,
    pub effort: bool,
    pub extra_args: bool,
    pub instructions: bool,
    pub ephemeral: bool,
    pub question: bool,
    pub isolated_home: bool,
}

impl AgentFeatureContract {
    pub fn to_feature_names(self) -> Vec<String> {
        [
            (self.warm, "warm"),
            (self.resume, "resume"),
            (self.approvals, "approvals"),
            (self.steer, "steer"),
            (self.interrupt, "interrupt"),
            (self.models, "models"),
            (self.effort, "effort"),
            (self.extra_args, "extra_args"),
            (self.instructions, "instructions"),
            (self.ephemeral, "ephemeral"),
            (self.question, "question"),
            (self.isolated_home, "isolated_home"),
        ]
        .into_iter()
        .filter(|&(on, _)| on)
        .map(|(_, name)| name.to_string())
        .collect()
    }
}

#[derive(Debug, Clone)]
pub struct AgentDef {
    pub id: String,
    pub name: String,
    pub protocol: Protocol,
    /// Executable candidates, first found wins.
    pub commands: Vec<String>,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

impl AgentDef {
    /// Typed capability contract for this agent (compile-time exhaustive).
    pub fn feature_contract(&self) -> AgentFeatureContract {
        let appends_instructions = self.appends_instructions().is_some();
        let isolated_home = isolation::supports_isolation(self);
        match self.protocol {
            Protocol::Claude | Protocol::Codex => AgentFeatureContract {
                warm: true,
                resume: false,
                approvals: true,
                steer: true,
                interrupt: true,
                models: true,
                effort: true,
                extra_args: true,
                instructions: true,
                ephemeral: true,
                question: true,
                isolated_home,
            },
            Protocol::Acp => AgentFeatureContract {
                warm: true,
                resume: false,
                approvals: true,
                steer: false,
                interrupt: true,
                models: true,
                effort: self.id == "antigravity",
                extra_args: true,
                instructions: appends_instructions,
                ephemeral: false,
                question: false,
                isolated_home,
            },
            Protocol::Cursor | Protocol::Pi => AgentFeatureContract {
                warm: false,
                resume: true,
                approvals: false,
                steer: false,
                interrupt: true,
                models: true,
                effort: false,
                extra_args: true,
                instructions: appends_instructions,
                ephemeral: false,
                question: false,
                isolated_home,
            },
        }
    }

    pub fn features(&self) -> Vec<String> {
        self.feature_contract().to_feature_names()
    }

    /// How a built-in agent outside Claude Code and Codex takes
    /// `instructions`; None when it does not.
    pub fn appends_instructions(&self) -> Option<InstructionsVia> {
        match (self.id.as_str(), self.protocol) {
            ("pi", Protocol::Pi) | ("omp", Protocol::Acp) => Some(InstructionsVia::AppendSystemPromptFlag),
            ("grok", Protocol::Acp) => Some(InstructionsVia::AcpMetaRules),
            ("antigravity", Protocol::Acp) => Some(InstructionsVia::AcpMetaSystemPromptAppend),
            _ => None,
        }
    }
}

/// See [`AgentDef::appends_instructions`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstructionsVia {
    /// `--append-system-prompt <text>` on the command line.
    AppendSystemPromptFlag,
    /// `_meta.rules` on ACP `session/new` (and load / resume).
    AcpMetaRules,
    /// `_meta.antigravity.systemPrompt.append` on ACP `session/new` (and
    /// load / resume).
    AcpMetaSystemPromptAppend,
}

fn def(id: &str, name: &str, protocol: Protocol, commands: &[&str], args: &[&str], env: &[(&str, &str)]) -> AgentDef {
    AgentDef {
        id: id.into(),
        name: name.into(),
        protocol,
        commands: commands.iter().map(|s| s.to_string()).collect(),
        args: args.iter().map(|s| s.to_string()).collect(),
        env: env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
    }
}

/// Built-in agents plus `custom_agents` from the config (which may override).
pub fn registry(cfg: &Config) -> Vec<AgentDef> {
    use Protocol::*;
    let mut v = vec![
        def("claude", "Claude Code", Claude, &["claude"], &[], &[]),
        def("codex", "Codex", Codex, &["codex"], &[], &[]),
        def("gemini", "Gemini CLI", Acp, &["gemini"], &["--acp"], &[("GEMINI_CLI_TRUST_WORKSPACE", "true")]),
        def("antigravity", "Antigravity", Acp, &["agy"], &["acp"], &[]),
        def("kiro", "Kiro CLI", Acp, &["kiro-cli"], &["acp"], &[]),
        def("trae", "TRAE CLI", Acp, &["traecli"], &["acp", "serve"], &[]),
        def("opencode", "OpenCode", Acp, &["opencode"], &["acp"], &[]),
        def("kimi", "Kimi Code", Acp, &["kimi"], &["acp"], &[]),
        def("grok", "Grok Build", Acp, &["grok"], &["agent", "stdio"], &[]),
        def("droid", "Factory Droid", Acp, &["droid"], &["exec", "--output-format", "acp-daemon"], &[]),
        def("openclaw", "OpenClaw", Acp, &["openclaw"], &["acp"], &[]),
        def("hermes", "Hermes", Acp, &["hermes"], &["acp"], &[]),
        def("omp", "OMP", Acp, &["omp"], &["acp"], &[]),
        def("cursor", "Cursor Agent", Cursor, &["cursor-agent"], &[], &[]),
        def("pi", "Pi", Pi, &["pi"], &[], &[]),
    ];
    for c in &cfg.custom_agents {
        let protocol = match c.protocol.as_str() {
            "claude" => Claude,
            "codex" => Codex,
            // The one-shot agents: an entry that moves a built-in one's
            // executable or adds to its environment keeps how it is driven.
            "cursor" => Cursor,
            "pi" => Pi,
            _ => Acp,
        };
        let d = custom_def(c, protocol);
        v.retain(|x| x.id != d.id);
        v.push(d);
    }
    v
}

fn custom_def(c: &CustomAgent, protocol: Protocol) -> AgentDef {
    AgentDef {
        id: c.id.clone(),
        name: c.name.clone().unwrap_or_else(|| c.id.clone()),
        protocol,
        commands: vec![c.command.clone()],
        args: c.args.clone(),
        env: c.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
    }
}

pub fn find_def(cfg: &Config, id: &str) -> Option<AgentDef> {
    registry(cfg).into_iter().find(|d| d.id == id)
}

/// Locate an agent's executable (`AGL_<ID>_BIN` overrides).
pub fn find_binary(d: &AgentDef) -> Option<PathBuf> {
    let env_key = format!("AGL_{}_BIN", d.id.to_uppercase().replace('-', "_"));
    if let Ok(p) = std::env::var(&env_key) {
        return Some(PathBuf::from(p));
    }
    if needs_claude_binary_verification(d) {
        let candidates: Vec<PathBuf> = d.commands.iter().flat_map(|c| shellenv::which_all(c)).collect();
        return select_claude_binary(&candidates);
    }
    if let Some(p) = d.commands.iter().find_map(|c| shellenv::which(c)) {
        return Some(p);
    }
    // The Codex engine bundled in the desktop apps.
    if d.id == "codex" && cfg!(target_os = "macos") {
        let home = dirs::home_dir().unwrap_or_default();
        for root in [PathBuf::from("/Applications"), home.join("Applications")] {
            for app in ["Codex.app", "ChatGPT.app"] {
                if let Some(p) = bundled_codex(&root.join(app).join("Contents/Resources")) {
                    return Some(p);
                }
            }
        }
    }
    None
}

fn needs_claude_binary_verification(d: &AgentDef) -> bool {
    d.id == "claude" && d.protocol == Protocol::Claude && d.commands.len() == 1 && d.commands[0] == "claude"
}

fn select_claude_binary(candidates: &[PathBuf]) -> Option<PathBuf> {
    let mut fallback = None;
    for candidate in candidates {
        match check_claude_binary(candidate) {
            ClaudeBinaryCheck::Verified => return Some(candidate.clone()),
            ClaudeBinaryCheck::Unrecognized(ver) => {
                crate::daemon_log::warn(
                    "agents",
                    format!(
                        "find_binary: skipping unrecognized claude binary path={} version={:?}",
                        candidate.display(),
                        ver
                    ),
                );
            }
            ClaudeBinaryCheck::ProbeFailed(err) => {
                crate::daemon_log::warn(
                    "agents",
                    format!("find_binary: claude version probe failed path={} error={err}", candidate.display()),
                );
                fallback.get_or_insert_with(|| candidate.clone());
            }
        }
    }
    fallback
}

async fn find_binary_async(d: &AgentDef) -> Option<PathBuf> {
    let d = d.clone();
    tokio::task::spawn_blocking(move || find_binary(&d)).await.ok().flatten()
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ClaudeBinaryCheck {
    Verified,
    Unrecognized(String),
    ProbeFailed(String),
}

fn probe_version_sync(bin: &Path, timeout: Duration) -> Result<String> {
    let mut cmd = std::process::Command::new(bin);
    cmd.arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    shellenv::apply_std(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| anyhow::anyhow!("spawn failed: {e}"))?;
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                bail!("timed out after {}s", timeout.as_secs());
            }
            Err(e) => {
                let _ = child.kill();
                bail!("wait failed: {e}");
            }
        }
    }
    let out = child.wait_with_output().map_err(|e| anyhow::anyhow!("read output failed: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr[..out.stderr.len().min(512)]).trim().to_string();
        if stderr.is_empty() {
            bail!("exited with {}", out.status);
        }
        bail!("exited with {}: {stderr}", out.status);
    }
    let stdout = String::from_utf8_lossy(&out.stdout[..out.stdout.len().min(4096)]);
    stdout
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| l.chars().take(160).collect())
        .ok_or_else(|| anyhow::anyhow!("empty --version output"))
}

fn check_claude_binary(bin: &Path) -> ClaudeBinaryCheck {
    type CacheKey = (PathBuf, Option<std::time::SystemTime>, u64);
    type CacheVal = (ClaudeBinaryCheck, std::time::Instant);
    static CACHE: OnceLock<std::sync::Mutex<HashMap<CacheKey, CacheVal>>> = OnceLock::new();
    const PROBE_FAILURE_TTL: Duration = Duration::from_secs(10);

    let meta = std::fs::metadata(bin).ok();
    let key: CacheKey = (
        bin.to_path_buf(),
        meta.as_ref().and_then(|m| m.modified().ok()),
        meta.as_ref().map_or(0, |m| m.len()),
    );
    let cache = CACHE.get_or_init(Default::default);
    {
        let guard = cache.lock().unwrap();
        if let Some((result, stored_at)) = guard.get(&key) {
            let expired = matches!(result, ClaudeBinaryCheck::ProbeFailed(_))
                && stored_at.elapsed() >= PROBE_FAILURE_TTL;
            if !expired {
                return result.clone();
            }
        }
    }
    let result = match probe_version_sync(bin, Duration::from_secs(3)) {
        Ok(ver) if is_expected_binary("claude", true, &ver) => ClaudeBinaryCheck::Verified,
        Ok(ver) => ClaudeBinaryCheck::Unrecognized(ver),
        Err(e) => ClaudeBinaryCheck::ProbeFailed(e.to_string()),
    };
    cache.lock().unwrap().insert(key, (result.clone(), std::time::Instant::now()));
    result
}

/// The Codex CLI inside a desktop app's `Contents/Resources`: the
/// `codex-cli` package (its `codex-package.json` names the entrypoint) in
/// current apps, a bare `codex` in older ones.
fn bundled_codex(resources: &Path) -> Option<PathBuf> {
    let pkg = resources.join("codex-cli");
    let entry = std::fs::read(pkg.join("codex-package.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v.get("entrypoint")?.as_str().map(String::from))
        .unwrap_or_else(|| "bin/codex".into());
    [pkg.join(entry), pkg.join("CodexCLI.app/Contents/MacOS/codex"), resources.join("codex")]
        .into_iter()
        .find(|p| p.is_file())
}

/// Directories a bundled agent expects on its PATH (the app's `codex-path`,
/// which holds the `rg` Codex searches with).
fn bundled_path_dirs(bin: &Path) -> Vec<PathBuf> {
    bin.ancestors()
        .find(|a| a.join("codex-package.json").is_file())
        .map(|pkg| {
            let dir = std::fs::read(pkg.join("codex-package.json"))
                .ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .and_then(|v| v.get("pathDir")?.as_str().map(String::from))
                .unwrap_or_else(|| "codex-path".into());
            pkg.join(dir)
        })
        .filter(|d| d.is_dir())
        .into_iter()
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    Allow,
    AllowSession,
    Deny,
}

impl Decision {
    pub fn parse(s: &str) -> Option<Decision> {
        match s {
            "allow" | "allow_once" | "accept" | "yes" => Some(Decision::Allow),
            "allow_session" | "allow_always" | "always" => Some(Decision::AllowSession),
            "deny" | "reject" | "decline" | "no" => Some(Decision::Deny),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Decision::Allow => "allow",
            Decision::AllowSession => "allow_session",
            Decision::Deny => "deny",
        }
    }
}

#[derive(Debug)]
pub struct PermissionAsk {
    /// Driver-unique key, handed back in `respond`.
    pub key: String,
    pub tool: String,
    pub title: String,
    pub input: Value,
    pub options: Vec<String>,
}

#[derive(Debug)]
pub struct QuestionAsk {
    /// Driver-unique key, handed back in `respond_question`.
    pub key: String,
    pub questions: Vec<crate::protocol::QuestionItem>,
}

pub(crate) fn label_is_recommended(label: &str) -> bool {
    let lower = label.to_lowercase();
    lower.contains("(recommended)")
        || lower.contains("（recommended）")
        || lower.contains("(推荐)")
        || lower.contains("（推荐）")
}

#[derive(Debug)]
pub enum DriverMsg {
    Event(AgentEvent),
    /// The runtime's own conversation id, used to resume after a restart.
    NativeId(String),
    Permission(PermissionAsk),
    /// The runtime withdrew a permission request (turn ended / cancelled).
    PermissionCancelled(String),
    Question(QuestionAsk),
    /// The runtime withdrew a question request (turn ended / cancelled).
    QuestionCancelled(String),
    TurnDone {
        outcome: String,
        error: Option<String>,
        usage: Option<Value>,
        /// The final answer, when the runtime reports one itself; otherwise
        /// the session derives it from the turn's text.
        text: Option<String>,
    },
    Exited(String),
}

pub type DriverTx = UnboundedSender<(u64, DriverMsg)>;

#[derive(Debug, Clone)]
pub struct SpawnSpec {
    pub def: AgentDef,
    pub cwd: PathBuf,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// Native conversation id to resume, if any.
    pub resume: Option<String>,
    /// full | edit | ask | read_only
    pub access: String,
    /// Retry without API-key variables so the CLI uses its own login.
    pub strip_api_key: bool,
    pub tool_output_limit: usize,
    pub generation: u64,
    /// Appended to the agent's launch arguments (local clients only).
    pub extra_args: Vec<String>,
    /// Extra system / developer instructions (`instructions` feature).
    pub instructions: Option<String>,
    /// Keep no native conversation on disk (`ephemeral` feature).
    pub ephemeral: bool,
    /// A metadata probe nobody is watching: it must not open anything on the
    /// user's screen (`no_browser_dir`).
    pub unattended: bool,
    /// The product the agent runs for: macOS privacy prompts name it
    /// instead of agl (see `crate::app`).
    pub app_name: Option<String>,
    /// The agent's own data home, apart from the person's (see
    /// [`isolation`]); None: the person's.
    pub agent_home: Option<PathBuf>,
}

/// A throwaway spec for metadata probes (model lists).
pub(crate) fn probe_spec(id: &str, protocol: Protocol) -> SpawnSpec {
    SpawnSpec {
        def: AgentDef { id: id.into(), name: String::new(), protocol, commands: vec![], args: vec![], env: vec![] },
        cwd: std::env::temp_dir(),
        model: None,
        effort: None,
        resume: None,
        access: "read_only".into(),
        strip_api_key: false,
        tool_output_limit: 0,
        generation: 0,
        extra_args: Vec::new(),
        instructions: None,
        ephemeral: false,
        unattended: true,
        app_name: None,
        agent_home: None,
    }
}

/// Probes run unattended, yet an agent that is not signed in may start its
/// sign-in flow and open the user's browser: Gemini CLI does, from ACP
/// `session/new`, whenever its OAuth credentials are missing or expired (and
/// hubs refresh model lists on every hello). `NO_BROWSER` does not help: ACP
/// counts as interactive, so gemini then reads an authorization code from
/// stdin, which is the protocol stream. Instead a probe's PATH starts with
/// browser openers that do nothing; the agent waits for a sign-in that never
/// comes and the probe's timeout ends it.
fn no_browser_dir() -> Option<PathBuf> {
    static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    DIR.get_or_init(|| write_no_browser(&config::home().join("no-browser"))).clone()
}

#[cfg(unix)]
fn write_no_browser(dir: &Path) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::create_dir_all(dir).ok()?;
    for name in ["open", "xdg-open"] {
        let file = dir.join(name);
        std::fs::write(&file, "#!/bin/sh\nexit 0\n").ok()?;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).ok()?;
    }
    Some(dir.to_path_buf())
}

#[cfg(not(unix))]
fn write_no_browser(_dir: &Path) -> Option<PathBuf> {
    None
}

/// One timed stage of starting an agent driver (`Driver::spawn`), logged
/// locally and attached to `TurnEnded.timing.open_steps` on cold launches
/// and startup failures.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OpenStep {
    pub step: String,
    pub ms: u64,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Error returned by [`Driver::spawn`], preserving completed/failed startup steps.
#[derive(Debug)]
pub struct SpawnError {
    pub error: anyhow::Error,
    pub open_steps: Vec<OpenStep>,
}

#[derive(Debug, Default)]
pub(super) struct OpenTracker {
    steps: Vec<OpenStep>,
}

impl OpenTracker {
    fn new() -> Self {
        Self { steps: Vec::new() }
    }

    pub(super) fn push(&mut self, step: &str, ms: u64, ok: bool, error: Option<String>) {
        let error = error.map(|e| e.lines().next().unwrap_or_default().chars().take(160).collect());
        self.steps.push(OpenStep { step: step.to_string(), ms, ok, error });
    }

    pub(super) fn record_sync<T>(&mut self, step: &str, f: impl FnOnce() -> Result<T>) -> Result<T> {
        let t0 = std::time::Instant::now();
        match f() {
            Ok(v) => {
                self.push(step, t0.elapsed().as_millis() as u64, true, None);
                Ok(v)
            }
            Err(e) => {
                self.push(step, t0.elapsed().as_millis() as u64, false, Some(format!("{e:#}")));
                Err(e)
            }
        }
    }

    pub(super) async fn record<T, F>(&mut self, step: &str, fut: F) -> Result<T>
    where
        F: std::future::Future<Output = Result<T>>,
    {
        let t0 = std::time::Instant::now();
        match fut.await {
            Ok(v) => {
                self.push(step, t0.elapsed().as_millis() as u64, true, None);
                Ok(v)
            }
            Err(e) => {
                self.push(step, t0.elapsed().as_millis() as u64, false, Some(format!("{e:#}")));
                Err(e)
            }
        }
    }

    fn summary(&self) -> String {
        self.steps
            .iter()
            .map(|s| if s.ok { format!("{}={}ms", s.step, s.ms) } else { format!("{}=ERR({}ms)", s.step, s.ms) })
            .collect::<Vec<_>>()
            .join(",")
    }
}

pub enum Driver {
    Claude(claude::ClaudeDriver),
    Codex(codex::CodexDriver),
    Acp(acp::AcpDriver),
    OneShot(oneshot::OneShotDriver),
}

impl Driver {
    pub async fn spawn(spec: &SpawnSpec, tx: DriverTx) -> std::result::Result<(Driver, Vec<OpenStep>), SpawnError> {
        let mut tracker = OpenTracker::new();
        let bin = match tracker
            .record("find_binary", async {
                find_binary_async(&spec.def).await.ok_or_else(|| {
                    anyhow::anyhow!(
                        "agent `{}` is not installed (looked for {} on PATH)",
                        spec.def.id,
                        spec.def.commands.join(", ")
                    )
                })
            })
            .await
        {
            Ok(bin) => bin,
            Err(error) => {
                crate::daemon_log::warn(
                    "agents",
                    format!("spawn failed: agent={} steps=[{}] error={error:#}", spec.def.id, tracker.summary()),
                );
                return Err(SpawnError { error, open_steps: tracker.steps });
            }
        };
        let res = match spec.def.protocol {
            Protocol::Claude => claude::ClaudeDriver::spawn(&bin, spec, tx, &mut tracker).await.map(Driver::Claude),
            Protocol::Codex => codex::CodexDriver::spawn(&bin, spec, tx, &mut tracker).await.map(Driver::Codex),
            Protocol::Acp => acp::AcpDriver::spawn(&bin, spec, tx, &mut tracker).await.map(Driver::Acp),
            Protocol::Cursor | Protocol::Pi => Ok(Driver::OneShot(oneshot::OneShotDriver::new(bin, spec, tx))),
        };
        match res {
            Ok(driver) => {
                crate::daemon_log::info("agents", format!("spawn ok: agent={} steps=[{}]", spec.def.id, tracker.summary()));
                Ok((driver, tracker.steps))
            }
            Err(error) => {
                crate::daemon_log::warn(
                    "agents",
                    format!("spawn failed: agent={} steps=[{}] error={error:#}", spec.def.id, tracker.summary()),
                );
                Err(SpawnError { error, open_steps: tracker.steps })
            }
        }
    }

    pub async fn prompt(&mut self, text: &str) -> Result<()> {
        match self {
            Driver::Claude(d) => d.prompt(text).await,
            Driver::Codex(d) => d.prompt(text).await,
            Driver::Acp(d) => d.prompt(text).await,
            Driver::OneShot(d) => d.prompt(text).await,
        }
    }

    /// Inject input into the running turn. Ok(false) = not supported, queue it.
    pub async fn steer(&mut self, text: &str) -> Result<bool> {
        match self {
            Driver::Claude(d) => d.prompt(text).await.map(|_| true),
            Driver::Codex(d) => d.steer(text).await.map(|_| true),
            _ => Ok(false),
        }
    }

    pub async fn interrupt(&mut self) -> Result<()> {
        match self {
            Driver::Claude(d) => d.interrupt().await,
            Driver::Codex(d) => d.interrupt().await,
            Driver::Acp(d) => d.interrupt().await,
            Driver::OneShot(d) => d.interrupt().await,
        }
    }

    pub async fn respond(&mut self, key: &str, decision: Decision) -> Result<()> {
        match self {
            Driver::Claude(d) => d.respond(key, decision).await,
            Driver::Codex(d) => d.respond(key, decision).await,
            Driver::Acp(d) => d.respond(key, decision).await,
            Driver::OneShot(_) => Ok(()),
        }
    }

    pub async fn respond_question(
        &mut self,
        key: &str,
        answers: Option<std::collections::HashMap<String, Vec<String>>>,
    ) -> Result<()> {
        match self {
            Driver::Claude(d) => d.respond_question(key, answers).await,
            Driver::Codex(d) => d.respond_question(key, answers).await,
            Driver::Acp(_) | Driver::OneShot(_) => Ok(()),
        }
    }

    pub async fn shutdown(self) {
        match self {
            Driver::Claude(d) => d.shutdown().await,
            Driver::Codex(d) => d.shutdown().await,
            Driver::Acp(d) => d.shutdown().await,
            Driver::OneShot(d) => d.shutdown().await,
        }
    }
}

/// Probe every registered agent concurrently (bounded per probe). With
/// `check_updates`, also look up each installed agent's newest published
/// version (network).
pub async fn detect(cfg: &Config, check_updates: bool) -> Vec<AgentInfo> {
    let defs = registry(cfg);
    let custom: Vec<String> = cfg.custom_agents.iter().map(|c| c.id.clone()).collect();
    let custom_icons: HashMap<String, Option<String>> = cfg.custom_agents.iter().map(|c| (c.id.clone(), c.icon.clone())).collect();
    let probes = defs.into_iter().map(|d| {
        // A custom agent is the user's own command, not the built-in one.
        let builtin = !custom.contains(&d.id);
        let icon = icons::for_agent(&d.id, custom_icons.get(&d.id).and_then(|i| i.as_deref()));
        async move {
            let mut path = find_binary_async(&d).await;
            let version = match &path {
                Some(p) => match version_checked(p).await {
                    Ok(v) if is_expected_binary(&d.id, builtin, &v) => Some(v),
                    Ok(v) => {
                        crate::daemon_log::warn(
                            "agents",
                            format!("detect: ignoring unrecognized binary for {}: path={} version={:?}", d.id, p.display(), v),
                        );
                        path = None;
                        None
                    }
                    Err(e) => {
                        crate::daemon_log::warn(
                            "agents",
                            format!("detect: version probe failed for {}: path={} error={e:#}", d.id, p.display()),
                        );
                        None
                    }
                },
                None => None,
            };
            let (latest_version, capabilities) = match &path {
                Some(p) => {
                    let latest = async { if check_updates && builtin { install::latest_version(&d.id).await } else { None } };
                    tokio::join!(latest, capabilities_of(d.protocol, p, builtin))
                }
                None => (None, Vec::new()),
            };
            let desktop_app = builtin.then(|| install::desktop_app(&d.id)).flatten();
            let status = if path.is_some() {
                "ready"
            } else if desktop_app.is_some() {
                "desktop-only"
            } else {
                "not-found"
            };
            let update = (check_updates && builtin && path.is_some())
                .then(|| install::update_status(&d.id, version.as_deref(), latest_version.as_deref()).to_string());
            let available = path.is_some();
            AgentInfo {
                id: d.id.clone(),
                name: d.name.clone(),
                icon,
                protocol: d.protocol.name().into(),
                available,
                install: builtin.then(|| install::install_info(&d.id, path.as_deref())).flatten(),
                path: path.map(|p| p.display().to_string()),
                version,
                features: d.features(),
                status: status.into(),
                desktop_app: desktop_app.map(|p| p.display().to_string()),
                latest_version,
                update,
                capabilities,
                auth_actions: if builtin && available { auth::auth_actions(&d.id) } else { Vec::new() },
            }
        }
    });
    let results = futures_util::future::join_all(probes).await;
    let ready: Vec<String> = results
        .iter()
        .filter(|a| a.available)
        .map(|a| a.version.as_deref().map_or_else(|| a.id.clone(), |v| format!("{}({v})", a.id)))
        .collect();
    crate::daemon_log::info("agents", format!("detect: ready=[{}]", if ready.is_empty() { "none".into() } else { ready.join(", ") }));
    results
}

/// What a built-in agent can do beyond code on this machine (AgentInfo
/// `capabilities`). Custom agents are the user's own commands: none.
async fn capabilities_of(protocol: Protocol, bin: &std::path::Path, builtin: bool) -> Vec<String> {
    if !builtin {
        return Vec::new();
    }
    match protocol {
        // Its feature flags say whether image generation and the browser are on.
        Protocol::Codex => codex::capabilities(bin).await,
        // WebSearch / WebFetch are built-in Claude Code tools.
        Protocol::Claude => vec!["web_search".into()],
        _ => Vec::new(),
    }
}

/// Verify that a discovered built-in binary identifies itself as the expected
/// CLI (e.g. a stray `claude` script or symlink on PATH that does not report
/// `Claude Code` must not be treated as a working Claude Code install).
fn is_expected_binary(id: &str, builtin: bool, version_line: &str) -> bool {
    if !builtin {
        return true;
    }
    match id {
        "claude" => version_line.to_ascii_lowercase().contains("claude code"),
        _ => true,
    }
}

async fn version_checked(p: &std::path::Path) -> Result<String> {
    let out = run_capture_checked(p, &["--version"], Duration::from_secs(8)).await?;
    out.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .map(|l| l.chars().take(160).collect())
        .ok_or_else(|| anyhow::anyhow!("`{} --version` produced no output", p.display()))
}

async fn version_of(p: &std::path::Path) -> Option<String> {
    version_checked(p).await.ok()
}

/// Run a short command with the agent environment; stdout if it succeeded.
pub(crate) async fn run_capture(bin: &std::path::Path, args: &[&str], timeout: Duration) -> Option<String> {
    run_capture_checked(bin, args, timeout).await.ok()
}

/// Run a short command with the agent environment, returning stdout or a
/// descriptive error on spawn failure, timeout or non-zero exit (including the
/// stderr tail so callers can tell transient timeouts from auth failures).
pub(crate) async fn run_capture_checked(bin: &std::path::Path, args: &[&str], timeout: Duration) -> Result<String> {
    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    shellenv::apply(&mut cmd);
    let label = if args.is_empty() {
        bin.display().to_string()
    } else {
        format!("{} {}", bin.display(), args.join(" "))
    };
    let out = match tokio::time::timeout(timeout, cmd.output()).await {
        Ok(Ok(out)) => out,
        Ok(Err(e)) => bail!("failed to run `{label}`: {e}"),
        Err(_) => bail!("timed out after {}s running `{label}`", timeout.as_secs()),
    };
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr[..out.stderr.len().min(4096)]).trim().to_string();
        let detail = if !stderr.is_empty() {
            stderr
        } else {
            String::from_utf8_lossy(&out.stdout[..out.stdout.len().min(4096)]).trim().to_string()
        };
        let snippet: String = detail.chars().take(400).collect();
        if snippet.is_empty() {
            bail!("`{label}` exited with {}", out.status);
        }
        bail!("`{label}` exited with {}: {snippet}", out.status);
    }
    Ok(String::from_utf8_lossy(&out.stdout[..out.stdout.len().min(2 << 20)]).into_owned())
}

/// Turns one line of a CLI's model listing into a model entry.
type LineParser = fn(&str) -> Option<Value>;

/// Models an agent can run, without starting a conversation (uses local cache
/// when fresh).
pub async fn list_models(cfg: &Config, id: &str) -> Result<Value> {
    list_models_with_options(cfg, id, false).await
}

/// Models an agent can run, optionally bypassing the local disk cache (`force`).
pub async fn list_models_with_options(cfg: &Config, id: &str, force: bool) -> Result<Value> {
    let res = async {
        let Some(d) = find_def(cfg, id) else { bail!("unknown agent `{id}`") };
        let Some(bin) = find_binary_async(&d).await else {
            models_cache::remove(id);
            bail!("agent `{id}` is not installed");
        };
        let fp = models_cache::fingerprint_of(&bin, &d);
        models_cache::resolve(id, fp, force, || probe_models_live(bin, d)).await
    }
    .await;
    match &res {
        Ok(val) if val["stale"].as_bool().unwrap_or(false) => {
            crate::daemon_log::warn(
                "agents",
                format!("models probe degraded: agent={id} warning={}", val["warning"].as_str().unwrap_or("stale cache")),
            );
        }
        Err(e) => crate::daemon_log::warn("agents", format!("models probe failed: agent={id} force={force} error={e:#}")),
        _ => {}
    }
    res
}

async fn probe_models_live(bin: PathBuf, d: AgentDef) -> Result<Vec<Value>> {
    match d.protocol {
        Protocol::Claude => Ok(claude::list_models(&bin).await),
        Protocol::Codex => codex::list_models(&bin).await,
        Protocol::Acp => acp::list_models(&bin, &d).await,
        Protocol::Pi => Ok(oneshot::list_pi_models(&bin, &d).await),
        _ => {
            let (args, parse): (&[&str], LineParser) = match d.id.as_str() {
                "opencode" => (&["models"], |l| {
                    (l.contains('/') && !l.contains(char::is_whitespace)).then(|| json!({"id": l, "name": l}))
                }),
                "cursor" => (&["models"], |l| {
                    let (id, name) = l.split_once(" - ")?;
                    let id = id.trim();
                    (!id.is_empty() && !id.contains(' ')).then(|| json!({"id": id, "name": name.trim()}))
                }),
                "grok" => (&["models"], |l| {
                    let id = l.trim().strip_prefix("* ").or(l.trim().strip_prefix("- "))?;
                    let id = id.split_whitespace().next()?;
                    Some(json!({"id": id, "name": id}))
                }),
                _ => (&[], |_| None),
            };
            if args.is_empty() {
                return Ok(vec![]);
            }
            let out = run_models_cli_with_retry(&bin, args).await?;
            Ok(out.lines().map(str::trim).filter_map(parse).take(300).collect())
        }
    }
}

/// Run a CLI's model-listing subcommand with a 30s timeout and one short retry
/// on transient (non-auth) failures.
async fn run_models_cli_with_retry(bin: &std::path::Path, args: &[&str]) -> Result<String> {
    let timeout = Duration::from_secs(30);
    match run_capture_checked(bin, args, timeout).await {
        Ok(out) => Ok(out),
        Err(first) => {
            if models_cache::is_auth_error(&first.to_string()) {
                return Err(first);
            }
            tokio::time::sleep(Duration::from_millis(800)).await;
            run_capture_checked(bin, args, timeout).await
        }
    }
}

/// Read one newline-terminated frame, bounded by `max`. Oversized frames are
/// skipped whole. Ok(None) at EOF.
pub(crate) async fn next_frame<R: AsyncBufRead + Unpin>(r: &mut R, max: usize) -> std::io::Result<Option<Vec<u8>>> {
    let mut out = Vec::new();
    let mut overflow = false;
    loop {
        let buf = r.fill_buf().await?;
        if buf.is_empty() {
            return Ok(if out.is_empty() { None } else { Some(out) });
        }
        if let Some(i) = buf.iter().position(|&b| b == b'\n') {
            if !overflow {
                out.extend_from_slice(&buf[..i]);
            }
            r.consume(i + 1);
            if overflow {
                eprintln!("{}: dropped an agent frame larger than {max} bytes", crate::brand::get().display_name);
                overflow = false;
                out.clear();
                continue;
            }
            return Ok(Some(out));
        }
        let n = buf.len();
        if !overflow {
            if out.len() + n > max {
                overflow = true;
                out.clear();
            } else {
                out.extend_from_slice(buf);
            }
        }
        r.consume(n);
    }
}

/// Spawn a JSON-lines reader: each parsed frame goes to `on_frame`; EOF ends it.
pub(crate) fn spawn_frame_reader<R, F>(stdout: R, mut on_frame: F) -> tokio::task::JoinHandle<()>
where
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
    F: FnMut(Value) + Send + 'static,
{
    tokio::spawn(async move {
        let mut r = tokio::io::BufReader::with_capacity(64 * 1024, stdout);
        while let Ok(Some(line)) = next_frame(&mut r, MAX_FRAME).await {
            if let Ok(v) = serde_json::from_slice::<Value>(&line) {
                on_frame(v);
            }
        }
    })
}

/// Common process setup: agent env, own process group, piped stdio.
pub(crate) fn base_command(bin: &std::path::Path, spec: &SpawnSpec) -> tokio::process::Command {
    let (program, pre_args) = crate::app::wrap(bin, spec.app_name.as_deref());
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(pre_args);
    shellenv::apply(&mut cmd);
    let quiet = if spec.unattended { no_browser_dir() } else { None };
    let extra: Vec<PathBuf> = quiet.into_iter().chain(bundled_path_dirs(bin)).collect();
    if !extra.is_empty() {
        let path = std::env::join_paths(extra.into_iter().chain(std::env::split_paths(&shellenv::path_var())));
        if let Ok(path) = path {
            cmd.env("PATH", path);
        }
    }
    // A daemon started from inside Claude Code inherits its session markers.
    for (k, _) in std::env::vars() {
        if k == "CLAUDECODE" || k == "CLAUDE_PID" || k.starts_with("CLAUDE_CODE_") && k != "CLAUDE_CODE_OAUTH_TOKEN" {
            cmd.env_remove(k);
        }
    }
    if spec.strip_api_key {
        for k in API_KEY_VARS {
            cmd.env_remove(k);
        }
    }
    // `${NAME}` takes the value from the user's shell (see `shellenv::expand`).
    for (k, v) in &spec.def.env {
        cmd.env(k, shellenv::expand(v));
    }
    if let Some(home) = &spec.agent_home {
        for (k, v) in isolation::env(&spec.def, home) {
            cmd.env(k, v);
        }
    }
    cmd.current_dir(&spec.cwd)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    cmd
}

/// Variables that make Claude Code prefer an API key over the user's login.
pub const API_KEY_VARS: &[&str] = &["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "CLAUDE_CODE_OAUTH_TOKEN", "ANTHROPIC_BASE_URL"];

/// Stop an agent and every process it started: SIGTERM the group, then
/// SIGKILL after a grace period (taskkill /T /F on Windows).
pub(crate) async fn kill_tree(child: &mut tokio::process::Child) {
    if let Some(pid) = child.id() {
        #[cfg(unix)]
        {
            // Tool commands (claude Bash, codex exec) run in their own sessions
            // and escape the group, so collect the whole tree first.
            let tree = descendants(pid);
            let pgid = -(pid as i32);
            // SAFETY: kill(2) on the process group we created and its descendants.
            unsafe { libc::kill(pgid, libc::SIGTERM) };
            for p in &tree {
                unsafe { libc::kill(*p as i32, libc::SIGTERM) };
            }
            let _ = tokio::time::timeout(Duration::from_secs(3), child.wait()).await;
            tokio::time::sleep(Duration::from_millis(150)).await;
            unsafe { libc::kill(pgid, libc::SIGKILL) };
            for p in &tree {
                unsafe { libc::kill(*p as i32, libc::SIGKILL) };
            }
        }
        #[cfg(windows)]
        {
            let _ = tokio::process::Command::new("taskkill")
                .args(["/PID", &pid.to_string(), "/T", "/F"])
                .output()
                .await;
        }
        untrack(pid);
    }
    let _ = child.kill().await;
}

/// All descendants of `root` from the process table.
#[cfg(unix)]
fn descendants(root: u32) -> Vec<u32> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (pid, ppid) in process_table() {
        children.entry(ppid).or_default().push(pid);
    }
    let mut out = Vec::new();
    let mut stack = vec![root];
    while let Some(p) = stack.pop() {
        for c in children.get(&p).into_iter().flatten() {
            out.push(*c);
            stack.push(*c);
        }
    }
    out
}

/// Keep the last lines of a child's stderr for error reports.
pub(crate) fn spawn_stderr_tail(stderr: tokio::process::ChildStderr) -> Arc<std::sync::Mutex<Vec<String>>> {
    let tail = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let t = tail.clone();
    tokio::spawn(async move {
        let mut lines = tokio::io::BufReader::new(stderr).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let line = strip_ansi(&line);
            if line.trim().is_empty() {
                continue;
            }
            let mut v = t.lock().unwrap();
            v.push(line.chars().take(400).collect());
            if v.len() > 12 {
                v.remove(0);
            }
        }
    });
    tail
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\x1b' {
            if it.peek() == Some(&'[') {
                it.next();
                for c in it.by_ref() {
                    if c.is_ascii_alphabetic() {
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

/// Images larger than this (base64 bytes) are reported as `omitted`.
const MAX_IMAGE_BYTES: usize = 4 << 20;

/// Split a tool result into its text and its images.
///
/// Understands the shapes the runtimes use: an MCP `CallToolResult`
/// (`{content: [...], structuredContent, _meta}`), MCP/ACP content blocks
/// (`{type: "image", data, mimeType}`, ACP's `{type: "content", content}`),
/// Anthropic image blocks (`{type: "image", source: {data, media_type}}`) and
/// Codex dynamic-tool items (`{type: "inputImage", imageUrl: "data:…"}`).
/// Metadata such as `_meta` is dropped; anything unrecognized is kept as JSON.
pub(crate) fn split_content(v: &Value, limit: usize) -> (String, Vec<ToolImage>) {
    let mut text = Vec::new();
    let mut images = Vec::new();
    collect_content(v, &mut text, &mut images);
    (clip(&text.join("\n"), limit), images)
}

fn collect_content(v: &Value, text: &mut Vec<String>, images: &mut Vec<ToolImage>) {
    match v {
        Value::Null => {}
        Value::String(s) => {
            if !s.is_empty() {
                text.push(s.clone());
            }
        }
        Value::Array(items) => items.iter().for_each(|item| collect_content(item, text, images)),
        Value::Object(o) => {
            let kind = o.get("type").and_then(Value::as_str).unwrap_or_default();
            match kind {
                "text" | "input_text" | "inputText" => {
                    if let Some(t) = o.get("text").and_then(Value::as_str) {
                        text.push(t.to_string());
                    }
                }
                "image" | "input_image" | "inputImage" => {
                    if let Some(image) = image_block(o) {
                        images.push(image);
                    }
                }
                "resource_link" => {
                    if let Some(uri) = o.get("uri").and_then(Value::as_str) {
                        text.push(uri.to_string());
                    }
                }
                "resource" => collect_content(&o["resource"], text, images),
                // A tool result or an ACP content wrapper.
                _ if o.contains_key("content") => collect_content(&o["content"], text, images),
                _ if o.contains_key("contentItems") => collect_content(&o["contentItems"], text, images),
                _ if o.get("text").is_some_and(Value::is_string) => {
                    text.push(o["text"].as_str().unwrap_or_default().to_string());
                }
                _ => text.push(v.to_string()),
            }
        }
        other => text.push(other.to_string()),
    }
}

fn image_block(o: &serde_json::Map<String, Value>) -> Option<ToolImage> {
    let str_at = |v: Option<&Value>, key: &str| v.and_then(|v| v.get(key)).and_then(Value::as_str).map(String::from);
    let (mime_type, data) = if let Some(data) = o.get("data").and_then(Value::as_str) {
        let mime = o.get("mimeType").or(o.get("mime_type")).and_then(Value::as_str).unwrap_or("image/png");
        (mime.to_string(), data.to_string())
    } else if let Some(data) = str_at(o.get("source"), "data") {
        (str_at(o.get("source"), "media_type").unwrap_or_else(|| "image/png".into()), data)
    } else {
        // `data:image/png;base64,…`; remote URLs are not fetched.
        let url = o.get("imageUrl").or(o.get("image_url")).and_then(Value::as_str)?;
        let (head, data) = url.strip_prefix("data:")?.split_once(";base64,")?;
        (head.to_string(), data.to_string())
    };
    Some(tool_image(mime_type, data))
}

fn tool_image(mime_type: String, data: String) -> ToolImage {
    if data.len() > MAX_IMAGE_BYTES {
        return ToolImage { mime_type, data: String::new(), omitted: true };
    }
    ToolImage { mime_type, data, omitted: false }
}

/// An image from base64 data or a `data:` URL; bare data is taken as PNG.
pub(crate) fn base64_image(data: &str) -> Option<ToolImage> {
    if data.is_empty() {
        return None;
    }
    let (mime, data) = match data.strip_prefix("data:").and_then(|d| d.split_once(";base64,")) {
        Some((mime, data)) => (mime, data),
        None => ("image/png", data),
    };
    Some(tool_image(mime.to_string(), data.to_string()))
}

/// An image file the agent wrote or viewed, read from disk.
pub(crate) fn file_image(path: &Path) -> Option<ToolImage> {
    use base64::Engine as _;
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    let mime = match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => return None,
    };
    // Skip reading what would be omitted anyway (base64 grows data by 4/3).
    if std::fs::metadata(path).ok()?.len() as usize > MAX_IMAGE_BYTES / 4 * 3 {
        return Some(ToolImage { mime_type: mime.into(), data: String::new(), omitted: true });
    }
    let bytes = std::fs::read(path).ok()?;
    Some(tool_image(mime.into(), base64::engine::general_purpose::STANDARD.encode(bytes)))
}

/// Keep tool output small enough for an event stream.
pub(crate) fn clip(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… [{} bytes truncated]", &s[..end], s.len() - end)
}

// --- orphan tracking -------------------------------------------------------
//
// Every agent process group is recorded with its start time. A daemon that
// crashed leaves them behind; the next daemon kills the ones whose start time
// still matches, and never touches a reused pid.

fn pid_dir() -> PathBuf {
    config::home().join("pids")
}

/// (pid, ppid) of every process: /proc on Linux (minimal images have no
/// `ps`), `ps` elsewhere.
#[cfg(unix)]
fn process_table() -> Vec<(u32, u32)> {
    if let Ok(rd) = std::fs::read_dir("/proc") {
        let table: Vec<(u32, u32)> = rd
            .flatten()
            .filter_map(|e| {
                let pid: u32 = e.file_name().to_str()?.parse().ok()?;
                let stat = std::fs::read_to_string(e.path().join("stat")).ok()?;
                // The command name may contain spaces; fields follow the last ')'.
                let ppid = stat.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok()?;
                Some((pid, ppid))
            })
            .collect();
        if !table.is_empty() {
            return table;
        }
    }
    let Ok(out) = std::process::Command::new("ps").args(["-A", "-o", "pid=,ppid="]).output() else { return vec![] };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|line| {
            let mut it = line.split_whitespace().filter_map(|x| x.parse::<u32>().ok());
            Some((it.next()?, it.next()?))
        })
        .collect()
}

/// The process start time: with the pid it identifies a process, so a reused
/// pid is never mistaken for ours. (Not the command line: shebang scripts and
/// npm wrappers exec into something else right after spawn.)
fn fingerprint(pid: u32) -> Option<String> {
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        return stat.rsplit_once(')')?.1.split_whitespace().nth(19).map(String::from);
    }
    let out = std::process::Command::new("ps").args(["-o", "lstart=", "-p", &pid.to_string()]).output().ok()?;
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!s.is_empty()).then_some(s)
}

/// Linux OOM-killer preference for agent child processes: raise `oom_score_adj`
/// so a runaway CLI or tool child is reaped before the daemon itself.
#[cfg(any(target_os = "linux", test))]
const RUNTIME_OOM_SCORE_ADJ: i32 = 500;

#[cfg(any(target_os = "linux", test))]
fn raise_oom_score_adj_at(path: &Path, target: i32) -> bool {
    if let Ok(raw) = std::fs::read_to_string(path) {
        if raw.trim().parse::<i32>().is_ok_and(|cur| cur >= target) {
            return true;
        }
    }
    std::fs::write(path, target.to_string()).is_ok()
}

fn raise_oom_score_adj(pid: u32) {
    #[cfg(target_os = "linux")]
    {
        let _ = raise_oom_score_adj_at(&PathBuf::from(format!("/proc/{pid}/oom_score_adj")), RUNTIME_OOM_SCORE_ADJ);
    }
    #[cfg(not(target_os = "linux"))]
    let _ = pid;
}

pub(crate) fn track(pid: u32) {
    raise_oom_score_adj(pid);
    if cfg!(windows) {
        return;
    }
    if let Some(fp) = fingerprint(pid) {
        let _ = std::fs::create_dir_all(pid_dir());
        let _ = std::fs::write(pid_dir().join(pid.to_string()), fp);
    }
}

pub(crate) fn untrack(pid: u32) {
    let _ = std::fs::remove_file(pid_dir().join(pid.to_string()));
}

struct OrphanVictim {
    #[cfg_attr(not(unix), allow(dead_code))]
    pid: u32,
    #[cfg_attr(not(unix), allow(dead_code))]
    saved: String,
    path: PathBuf,
    #[cfg_attr(not(unix), allow(dead_code))]
    tree: Vec<(u32, String)>,
}

/// Kill agent process groups (and escaped descendants) left by a daemon that
/// did not exit cleanly: SIGTERM first with a brief grace window, then SIGKILL.
pub fn reap_orphans() -> usize {
    let Ok(rd) = std::fs::read_dir(pid_dir()) else { return 0 };
    let mut victims: Vec<OrphanVictim> = Vec::new();
    for e in rd.flatten() {
        let path = e.path();
        let pid: Option<u32> = path.file_name().and_then(|f| f.to_str()).and_then(|f| f.parse().ok());
        if let (Some(pid), Ok(saved)) = (pid, std::fs::read_to_string(&path)) {
            let saved = saved.trim().to_string();
            if fingerprint(pid).as_deref() == Some(saved.as_str()) {
                #[cfg(unix)]
                let tree: Vec<(u32, String)> = descendants(pid)
                    .into_iter()
                    .filter_map(|child| fingerprint(child).map(|fp| (child, fp)))
                    .collect();
                #[cfg(not(unix))]
                let tree: Vec<(u32, String)> = Vec::new();
                victims.push(OrphanVictim { pid, saved, path, tree });
                continue;
            }
        }
        let _ = std::fs::remove_file(path);
    }
    if victims.is_empty() {
        return 0;
    }
    #[cfg(unix)]
    {
        for v in &victims {
            unsafe {
                libc::kill(-(v.pid as i32), libc::SIGTERM);
                for (child, child_fp) in &v.tree {
                    if fingerprint(*child).as_deref() == Some(child_fp.as_str()) {
                        libc::kill(*child as i32, libc::SIGTERM);
                    }
                }
            }
        }
        let deadline = std::time::Instant::now() + Duration::from_millis(300);
        while std::time::Instant::now() < deadline {
            let any_alive = victims.iter().any(|v| {
                fingerprint(v.pid).as_deref() == Some(v.saved.as_str())
                    || v.tree
                        .iter()
                        .any(|(child, child_fp)| fingerprint(*child).as_deref() == Some(child_fp.as_str()))
            });
            if !any_alive {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        for v in &victims {
            if fingerprint(v.pid).as_deref() == Some(v.saved.as_str()) {
                unsafe {
                    libc::kill(-(v.pid as i32), libc::SIGKILL);
                }
            }
            for (child, child_fp) in &v.tree {
                if fingerprint(*child).as_deref() == Some(child_fp.as_str()) {
                    unsafe {
                        libc::kill(*child as i32, libc::SIGKILL);
                    }
                }
            }
        }
    }
    let n = victims.len();
    for v in victims {
        let _ = std::fs::remove_file(v.path);
    }
    n
}

/// A JSON-RPC 2.0 peer over a child's stdio, shared by codex and ACP.
pub(crate) mod rpc {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Mutex;
    use tokio::io::AsyncWriteExt;
    use tokio::process::ChildStdin;
    use tokio::sync::{oneshot, Mutex as AsyncMutex};

    pub type Pending = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;

    #[derive(Clone)]
    pub struct Peer {
        pub stdin: Arc<AsyncMutex<ChildStdin>>,
        pub pending: Pending,
        next_id: Arc<AtomicU64>,
        pub name: &'static str,
    }

    impl Peer {
        pub fn new(stdin: ChildStdin, name: &'static str) -> Peer {
            Peer { stdin: Arc::new(AsyncMutex::new(stdin)), pending: Arc::default(), next_id: Arc::new(AtomicU64::new(1)), name }
        }

        pub async fn write(&self, v: &Value) -> Result<()> {
            let mut w = self.stdin.lock().await;
            w.write_all(format!("{v}\n").as_bytes()).await?;
            w.flush().await?;
            Ok(())
        }

        pub async fn notify(&self, method: &str, params: Value) -> Result<()> {
            self.write(&json!({"jsonrpc": "2.0", "method": method, "params": params})).await
        }

        pub async fn reply(&self, id: &Value, result: Value) -> Result<()> {
            self.write(&json!({"jsonrpc": "2.0", "id": id, "result": result})).await
        }

        pub async fn reply_error(&self, id: &Value, code: i64, message: &str) -> Result<()> {
            self.write(&json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})).await
        }

        /// Request with an acknowledgement deadline (not a turn deadline).
        pub async fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
            let id = self.next_id.fetch_add(1, Ordering::SeqCst);
            let (tx, rx) = oneshot::channel();
            self.pending.lock().unwrap().insert(id, tx);
            if let Err(e) = self.write(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})).await {
                self.pending.lock().unwrap().remove(&id);
                return Err(e);
            }
            match tokio::time::timeout(timeout, rx).await {
                Ok(Ok(Ok(v))) => Ok(v),
                Ok(Ok(Err(e))) => bail!("{} {method}: {e}", self.name),
                Ok(Err(_)) => bail!("{} {method}: process exited", self.name),
                Err(_) => {
                    self.pending.lock().unwrap().remove(&id);
                    bail!("{} did not acknowledge {method} within {}s", self.name, timeout.as_secs())
                }
            }
        }

        /// Route a reply frame to its waiter. Returns false if `v` is not a reply.
        pub fn route_reply(&self, v: &Value) -> bool {
            if v.get("method").is_some() || v.get("id").is_none() {
                return false;
            }
            if let Some(tx) = v["id"].as_u64().and_then(|id| self.pending.lock().unwrap().remove(&id)) {
                let res = match v.get("error") {
                    Some(e) if !e.is_null() => Err(e["message"].as_str().unwrap_or("rpc error").to_string()),
                    _ => Ok(v["result"].clone()),
                };
                let _ = tx.send(res);
            }
            true
        }

        pub fn fail_all(&self) {
            for (_, p) in self.pending.lock().unwrap().drain() {
                let _ = p.send(Err("process exited".into()));
            }
        }
    }
}

/// Serializes unit tests that spawn tracked processes: `reap_orphans`
/// kills every tracked process, including another test's.
#[cfg(test)]
pub(crate) static TRACKED_PROCESS_TESTS: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod reap_tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn reaps_a_tracked_process_that_exec_ed_after_spawn() {
        let _serial = TRACKED_PROCESS_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let home = std::env::temp_dir().join(format!("agl-reap-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&home).unwrap();
        std::env::set_var("AGL_HOME", &home);
        use std::os::unix::process::CommandExt;
        // `sh` replaces itself with `sleep`, like shebang scripts and npm shims.
        let mut child = std::process::Command::new("sh").args(["-c", "exec sleep 30"]).process_group(0).spawn().unwrap();
        track(child.id());
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert_eq!(reap_orphans(), 1);
        let status = child.wait().unwrap();
        assert!(!status.success(), "the orphan was killed");
        assert_eq!(reap_orphans(), 0, "records are consumed");
    }

    #[test]
    fn oom_score_adj_raises_without_lowering() {
        let dir = std::env::temp_dir().join(format!("agl-oom-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("oom_score_adj");
        std::fs::write(&path, "0\n").unwrap();
        assert!(raise_oom_score_adj_at(&path, RUNTIME_OOM_SCORE_ADJ));
        assert_eq!(std::fs::read_to_string(&path).unwrap().trim(), "500");

        // Already higher than target: leave untouched.
        std::fs::write(&path, "800\n").unwrap();
        assert!(raise_oom_score_adj_at(&path, RUNTIME_OOM_SCORE_ADJ));
        assert_eq!(std::fs::read_to_string(&path).unwrap().trim(), "800");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn verifies_builtin_claude_binary_identity() {
        assert!(is_expected_binary("claude", true, "2.1.332 (Claude Code)"));
        assert!(!is_expected_binary("claude", true, "v22.14.0"));
        assert!(!is_expected_binary("claude", true, "usage: claude [options]"));
        // Custom override in `custom_agents` is not gated.
        assert!(is_expected_binary("claude", false, "custom-wrapper 1.0"));
        assert!(is_expected_binary("codex", true, "codex-cli 0.165.0"));
    }

    #[cfg(unix)]
    #[test]
    fn find_binary_skips_unrecognized_claude_and_selects_real_one() {
        use std::os::unix::fs::PermissionsExt;
        std::env::set_var("AGL_NO_LOGIN_SHELL", "1");
        let root = std::env::temp_dir().join(format!("agl-claude-find-{}", uuid::Uuid::new_v4().simple()));
        let fake_dir = root.join("first");
        let real_dir = root.join("second");
        std::fs::create_dir_all(&fake_dir).unwrap();
        std::fs::create_dir_all(&real_dir).unwrap();

        let fake_bin = fake_dir.join("claude");
        std::fs::write(&fake_bin, "#!/bin/sh\necho 'unrelated-tool 1.0.0'\n").unwrap();
        std::fs::set_permissions(&fake_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        let real_bin = real_dir.join("claude");
        std::fs::write(&real_bin, "#!/bin/sh\necho '2.1.332 (Claude Code)'\n").unwrap();
        std::fs::set_permissions(&real_bin, std::fs::Permissions::from_mode(0o755)).unwrap();

        assert_eq!(select_claude_binary(&[fake_bin.clone(), real_bin.clone()]), Some(real_bin));
        assert_eq!(select_claude_binary(&[fake_bin]), None);

        let _ = std::fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn a_custom_entry_moves_a_one_shot_agents_executable() {
        let entry = |id: &str, protocol: &str| crate::config::CustomAgent {
            id: id.into(),
            name: None,
            command: format!("/opt/{id}"),
            args: Vec::new(),
            protocol: protocol.into(),
            env: Default::default(),
            icon: None,
        };
        let cfg = Config { custom_agents: vec![entry("cursor", "cursor"), entry("pi", "pi"), entry("goose", "acp")], ..Config::default() };
        let reg = registry(&cfg);
        let of = |id: &str| reg.iter().find(|d| d.id == id).unwrap();
        assert_eq!((of("cursor").protocol, of("cursor").commands.clone()), (Protocol::Cursor, vec!["/opt/cursor".to_string()]));
        assert_eq!(of("pi").protocol, Protocol::Pi);
        assert_eq!(of("goose").protocol, Protocol::Acp);
    }

    #[test]
    fn trae_is_an_acp_agent_served_by_traecli() {
        let trae = find_def(&Config::default(), "trae").unwrap();
        assert_eq!((trae.name.as_str(), trae.protocol), ("TRAE CLI", Protocol::Acp));
        assert_eq!(trae.commands, ["traecli"]);
        assert_eq!(trae.args, ["acp", "serve"]);
    }

    #[test]
    fn instructions_are_taken_by_the_agents_that_append_them() {
        let reg = registry(&Config::default());
        let takes = |id: &str| reg.iter().find(|d| d.id == id).unwrap().features().iter().any(|f| f == "instructions");
        for id in ["claude", "codex", "pi", "omp", "grok", "antigravity"] {
            assert!(takes(id), "{id}");
        }
        for id in ["gemini", "opencode", "kimi", "hermes", "openclaw", "droid", "cursor", "trae"] {
            assert!(!takes(id), "{id}");
        }
    }

    #[test]
    fn feature_contract_declares_typed_capabilities() {
        let reg = registry(&Config::default());
        let contract = |id: &str| reg.iter().find(|d| d.id == id).unwrap().feature_contract();

        let claude = contract("claude");
        assert!(claude.warm && claude.effort && claude.instructions && claude.question && claude.isolated_home);
        let codex = contract("codex");
        assert!(codex.warm && codex.effort && codex.instructions && codex.question && codex.isolated_home);
        let agy = contract("antigravity");
        assert!(agy.effort && agy.instructions && agy.isolated_home && !agy.question);
        let gemini = contract("gemini");
        assert!(!gemini.effort && !gemini.instructions && !gemini.isolated_home);
        let cursor = contract("cursor");
        assert!(!cursor.warm && cursor.resume && !cursor.effort);
        let pi = contract("pi");
        assert!(!pi.warm && pi.resume && pi.instructions && pi.isolated_home);
    }

    use super::*;

    #[cfg(unix)]
    #[test]
    fn probe_browser_openers_do_nothing() {
        assert!(probe_spec("gemini", Protocol::Acp).unattended);
        let dir = std::env::temp_dir().join(format!("agl-no-browser-{}", std::process::id()));
        let dir = write_no_browser(&dir).unwrap();
        for name in ["open", "xdg-open"] {
            let status = std::process::Command::new(dir.join(name)).arg("https://example.com").status().unwrap();
            assert!(status.success());
        }
        std::fs::remove_dir_all(dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn finds_the_codex_cli_package_inside_a_desktop_app() {
        use std::os::unix::fs::PermissionsExt;
        let res = std::env::temp_dir().join(format!("agl-bundle-{}", uuid::Uuid::new_v4()));
        let pkg = res.join("codex-cli");
        std::fs::create_dir_all(&res).unwrap();
        assert_eq!(bundled_codex(&res), None);
        std::fs::create_dir_all(pkg.join("bin")).unwrap();
        std::fs::create_dir_all(pkg.join("codex-path")).unwrap();
        let entry = pkg.join("bin/codex");
        std::fs::write(&entry, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&entry, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(pkg.join("codex-package.json"), r#"{"entrypoint":"bin/codex","pathDir":"codex-path"}"#).unwrap();
        assert_eq!(bundled_codex(&res), Some(entry.clone()));
        assert_eq!(bundled_path_dirs(&entry), vec![pkg.join("codex-path")]);
        assert!(bundled_path_dirs(Path::new("/usr/bin/true")).is_empty());
        std::fs::remove_dir_all(res).unwrap();
    }

    #[test]
    fn mcp_tool_result_splits_text_and_images() {
        // Codex computer-use screenshot, as an MCP CallToolResult.
        let result = json!({
            "content": [
                {"type": "text", "text": "Window: \"Notes\""},
                {"type": "image", "data": "iVBORw0KGgo=", "mimeType": "image/png"}
            ],
            "structuredContent": null,
            "_meta": {"codex/browserUse": true}
        });
        let (text, images) = split_content(&result, 1024);
        assert_eq!(text, "Window: \"Notes\"");
        assert_eq!(images, vec![ToolImage { mime_type: "image/png".into(), data: "iVBORw0KGgo=".into(), omitted: false }]);
    }

    #[test]
    fn anthropic_acp_and_data_url_images() {
        let claude = json!([{"type": "image", "source": {"type": "base64", "media_type": "image/jpeg", "data": "/9j/"}}]);
        assert_eq!(split_content(&claude, 1024).1[0].mime_type, "image/jpeg");

        let acp = json!([{"type": "content", "content": {"type": "image", "data": "AAAA", "mimeType": "image/webp"}}]);
        assert_eq!(split_content(&acp, 1024).1[0].data, "AAAA");

        let dynamic = json!([{"type": "inputImage", "imageUrl": "data:image/png;base64,QUJD"}, {"type": "inputText", "text": "ok"}]);
        let (text, images) = split_content(&dynamic, 1024);
        assert_eq!((text.as_str(), images[0].data.as_str()), ("ok", "QUJD"));
    }

    #[test]
    fn oversized_images_are_omitted_and_text_is_clipped() {
        let big = "A".repeat(MAX_IMAGE_BYTES + 1);
        let (_, images) = split_content(&json!([{"type": "image", "data": big, "mimeType": "image/png"}]), 1024);
        assert!(images[0].omitted && images[0].data.is_empty());

        let (text, _) = split_content(&json!("x".repeat(100)), 10);
        assert!(text.starts_with("xxxxxxxxxx…"));
    }

    #[test]
    fn plain_and_unknown_values_stay_text() {
        assert_eq!(split_content(&json!("a.txt\n"), 1024).0, "a.txt\n");
        assert_eq!(split_content(&json!({"exit": 0}), 1024).0, r#"{"exit":0}"#);
        assert_eq!(split_content(&Value::Null, 1024), (String::new(), vec![]));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_capture_checked_surfaces_stderr_and_timeouts() {
        let err = run_capture_checked(Path::new("/bin/sh"), &["-c", "echo 'boom auth' >&2; exit 1"], Duration::from_secs(5))
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("exited with") && msg.contains("boom auth"), "unexpected err: {msg}");

        let timed = run_capture_checked(Path::new("/bin/sh"), &["-c", "sleep 2"], Duration::from_millis(120))
            .await
            .unwrap_err();
        assert!(timed.to_string().contains("timed out"), "unexpected timeout err: {timed}");
    }
}
