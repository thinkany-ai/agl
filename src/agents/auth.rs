//! Managed allowlisted login flows for built-in local coding agents
//! (`agents.auth.login.*`).
//!
//! Callers only pass a built-in agent id and `open_browser`; agl itself maps
//! that to the vendor CLI's official login command, runs it in a PTY (so CLIs
//! do not block-buffer stdout), streams structured events (`auth_url`,
//! `device_code`, `code_prompt`, `result`), and on success suspends idle warm
//! sessions of that agent and invalidates its model cache.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Notify;

use super::{find_binary, find_def, models_cache};
use crate::config::Config;
use crate::protocol::short_id;
use crate::session::Manager;

const LOGIN_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const FINISHED_RETENTION: Duration = Duration::from_secs(2 * 60);
const MAX_POLL_WAIT_MS: u64 = 2_000;

/// Built-in agents that support managed login in M2.
pub fn auth_actions(agent_id: &str) -> Vec<String> {
    match agent_id {
        "cursor" | "codex" | "claude" | "antigravity" => vec!["login".into()],
        _ => Vec::new(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AuthLoginEvent {
    AuthUrl {
        url: String,
        opened_locally: bool,
    },
    DeviceCode {
        url: String,
        code: String,
    },
    CodePrompt {
        prompt: String,
        allow_callback_url: bool,
    },
    Result {
        /// logged_in | failed | cancelled | unsupported
        outcome: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        suspended_sessions: Option<usize>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthEventEnvelope {
    pub seq: u64,
    pub event: AuthLoginEvent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LoginCommandSpec {
    args: Vec<String>,
    env_set: Vec<(String, String)>,
    env_remove: Vec<String>,
    opened_locally: bool,
}

fn login_command_spec(agent_id: &str, open_browser: bool) -> Option<LoginCommandSpec> {
    match agent_id {
        "cursor" => Some(LoginCommandSpec {
            args: vec!["login".into()],
            env_set: if open_browser {
                Vec::new()
            } else {
                vec![("NO_OPEN_BROWSER".into(), "1".into())]
            },
            env_remove: Vec::new(),
            opened_locally: open_browser,
        }),
        "codex" => Some(LoginCommandSpec {
            // Standard OAuth PKCE (`codex login`) works for all ChatGPT accounts
            // without requiring users to enable Device Code Auth in ChatGPT Security Settings.
            args: vec!["login".into()],
            env_set: Vec::new(),
            env_remove: Vec::new(),
            opened_locally: true,
        }),
        "claude" => Some(LoginCommandSpec {
            args: vec!["auth".into(), "login".into()],
            env_set: if open_browser {
                Vec::new()
            } else {
                vec![("BROWSER".into(), "false".into())]
            },
            env_remove: vec!["ANTHROPIC_API_KEY".into()],
            opened_locally: open_browser,
        }),
        "antigravity" => Some(LoginCommandSpec {
            args: if open_browser {
                vec!["login".into()]
            } else {
                vec!["login".into(), "--no-browser".into()]
            },
            env_set: vec![("AGY_CLI_DISABLE_AUTO_UPDATE".into(), "true".into())],
            env_remove: vec![
                "SSH_CLIENT".into(),
                "SSH_CONNECTION".into(),
                "SSH_TTY".into(),
            ],
            opened_locally: open_browser,
        }),
        _ => None,
    }
}

struct SessionState {
    agent: String,
    events: Vec<AuthEventEnvelope>,
    done: bool,
    finished_at: Option<Instant>,
    input_tx: Option<tokio::sync::mpsc::UnboundedSender<String>>,
    cancel_tx: Option<tokio::sync::oneshot::Sender<()>>,
}

struct LoginEntry {
    state: Mutex<SessionState>,
    notify: Notify,
}

impl LoginEntry {
    fn push(&self, event: AuthLoginEvent) {
        let is_result = matches!(event, AuthLoginEvent::Result { .. });
        {
            let mut s = self.state.lock().unwrap();
            if s.done {
                return;
            }
            let seq = (s.events.len() as u64) + 1;
            s.events.push(AuthEventEnvelope { seq, event });
            if is_result {
                s.done = true;
                s.finished_at = Some(Instant::now());
                s.input_tx = None;
                s.cancel_tx = None;
            }
        }
        self.notify.notify_waiters();
    }
}

#[derive(Default)]
pub struct AuthLoginManager {
    sessions: Mutex<HashMap<String, Arc<LoginEntry>>>,
}

impl AuthLoginManager {
    pub fn start(
        self: &Arc<Self>,
        cfg: &Config,
        mgr: Arc<Manager>,
        agent_id: &str,
        open_browser: bool,
    ) -> Result<Value> {
        let Some(spec) = login_command_spec(agent_id, open_browser) else {
            bail!("unsupported_login: managed login is not supported for agent '{agent_id}'");
        };
        let def = find_def(cfg, agent_id)
            .ok_or_else(|| anyhow!("unknown agent '{agent_id}'"))?;
        let bin = find_binary(&def)
            .ok_or_else(|| anyhow!("agent '{agent_id}' is not installed on this computer"))?;

        self.prune_expired();
        let login_id = format!("auth_{}", short_id());
        let (input_tx, input_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();

        let entry = Arc::new(LoginEntry {
            state: Mutex::new(SessionState {
                agent: agent_id.into(),
                events: Vec::new(),
                done: false,
                finished_at: None,
                input_tx: Some(input_tx),
                cancel_tx: Some(cancel_tx),
            }),
            notify: Notify::new(),
        });

        {
            let mut map = self.sessions.lock().unwrap();
            if map.values().any(|existing| {
                let s = existing.state.lock().unwrap();
                s.agent == agent_id && !s.done
            }) {
                bail!("busy: a login for '{agent_id}' is already in progress");
            }
            map.insert(login_id.clone(), entry.clone());
        }

        let agent = agent_id.to_string();
        let cfg_clone = cfg.clone();
        let lid = login_id.clone();
        tokio::spawn(async move {
            run_login_task(lid, agent, bin, spec, cfg_clone, mgr, entry, input_rx, cancel_rx).await;
        });

        Ok(json!({ "login_id": login_id, "agent": agent_id }))
    }

    pub async fn poll(&self, login_id: &str, after_seq: u64, wait_ms: u64) -> Result<Value> {
        self.prune_expired();
        let entry = self
            .sessions
            .lock()
            .unwrap()
            .get(login_id)
            .cloned()
            .ok_or_else(|| anyhow!("login_not_found: unknown or expired login session '{login_id}'"))?;

        let deadline = Instant::now() + Duration::from_millis(wait_ms.min(MAX_POLL_WAIT_MS));
        loop {
            let notified = entry.notify.notified();
            {
                let s = entry.state.lock().unwrap();
                let events: Vec<AuthEventEnvelope> = s
                    .events
                    .iter()
                    .filter(|e| e.seq > after_seq)
                    .cloned()
                    .collect();
                if !events.is_empty() || s.done || Instant::now() >= deadline {
                    return Ok(json!({
                        "login_id": login_id,
                        "agent": s.agent,
                        "events": events,
                        "done": s.done,
                    }));
                }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                continue;
            }
            let _ = tokio::time::timeout(remaining, notified).await;
        }
    }

    /// Forward a one-time authorization code or callback URL to the running
    /// login process stdin. Never logged or stored.
    pub fn submit(&self, login_id: &str, code: &str) -> Result<Value> {
        let entry = self
            .sessions
            .lock()
            .unwrap()
            .get(login_id)
            .cloned()
            .ok_or_else(|| anyhow!("login_not_found: unknown or expired login session '{login_id}'"))?;
        let trimmed = code.trim();
        if trimmed.is_empty() {
            bail!("invalid_code: authorization code is empty");
        }
        let tx = {
            let s = entry.state.lock().unwrap();
            if s.done {
                bail!("login_ended: login session already ended");
            }
            s.input_tx.clone()
        };
        let tx = tx.ok_or_else(|| anyhow!("login_ended: login session cannot accept input"))?;
        tx.send(trimmed.to_string())
            .map_err(|_| anyhow!("login_ended: login process is no longer running"))?;
        Ok(json!({ "ok": true }))
    }

    pub fn cancel(&self, login_id: &str) -> Result<Value> {
        let entry = self
            .sessions
            .lock()
            .unwrap()
            .get(login_id)
            .cloned()
            .ok_or_else(|| anyhow!("login_not_found: unknown or expired login session '{login_id}'"))?;
        let cancel_tx = {
            let mut s = entry.state.lock().unwrap();
            s.cancel_tx.take()
        };
        if let Some(tx) = cancel_tx {
            let _ = tx.send(());
        }
        entry.push(AuthLoginEvent::Result {
            outcome: "cancelled".into(),
            reason: None,
            suspended_sessions: None,
        });
        Ok(json!({ "ok": true }))
    }

    pub fn cancel_all(&self) {
        let entries: Vec<Arc<LoginEntry>> = self.sessions.lock().unwrap().values().cloned().collect();
        for entry in entries {
            let cancel_tx = entry.state.lock().unwrap().cancel_tx.take();
            if let Some(tx) = cancel_tx {
                let _ = tx.send(());
            }
            entry.push(AuthLoginEvent::Result {
                outcome: "cancelled".into(),
                reason: None,
                suspended_sessions: None,
            });
        }
    }

    fn prune_expired(&self) {
        let now = Instant::now();
        self.sessions.lock().unwrap().retain(|_, entry| {
            let s = entry.state.lock().unwrap();
            s.finished_at
                .map(|t| now.saturating_duration_since(t) < FINISHED_RETENTION)
                .unwrap_or(true)
        });
    }
}

/// Incremental parser turning raw CLI login terminal output into structured
/// `AuthLoginEvent`s without leaking duplicates.
#[derive(Default)]
struct OutputParser {
    agent: String,
    opened_locally: bool,
    emitted_url: Option<String>,
    pending_url: Option<String>,
    emitted_device_code: bool,
    emitted_code_prompt: bool,
    carry: String,
}

impl OutputParser {
    fn new(agent: &str, opened_locally: bool) -> Self {
        Self {
            agent: agent.into(),
            opened_locally,
            ..Default::default()
        }
    }

    fn feed(&mut self, chunk: &str) -> Vec<AuthLoginEvent> {
        let clean = strip_ansi(chunk);
        self.carry.push_str(&clean);
        let mut out = Vec::new();
        while let Some(pos) = self.carry.find(['\n', '\r']) {
            let line = self.carry[..pos].trim().to_string();
            self.carry.drain(..=pos);
            if !line.is_empty() {
                self.inspect_line(&line, &mut out);
            }
        }
        // Also inspect the unterminated tail only for interactive prompt lines
        // (e.g. "Paste the authorization code ...:"). Avoid extracting URLs from
        // unterminated chunks so long OAuth URLs split across reads aren't truncated.
        let tail = self.carry.trim().to_string();
        if !tail.is_empty() && !self.emitted_code_prompt && is_code_prompt_line(&tail) {
            self.emitted_code_prompt = true;
            out.push(AuthLoginEvent::CodePrompt {
                prompt: tail.clone(),
                allow_callback_url: tail.to_ascii_lowercase().contains("url")
                    || self.agent == "antigravity"
                    || self.agent == "claude",
            });
        }
        out
    }

    fn inspect_line(&mut self, line: &str, out: &mut Vec<AuthLoginEvent>) {
        if let Some(url) = extract_https_url(line) {
            if self.agent == "codex" && url.contains("/device") {
                self.pending_url = Some(url);
            } else if self.emitted_url.as_deref() != Some(url.as_str()) {
                self.emitted_url = Some(url.clone());
                out.push(AuthLoginEvent::AuthUrl {
                    url,
                    opened_locally: self.opened_locally,
                });
            }
        }

        if !self.emitted_device_code {
            if let Some(code) = extract_device_code(line) {
                let url = self
                    .pending_url
                    .clone()
                    .or_else(|| self.emitted_url.clone())
                    .unwrap_or_else(|| "https://auth.openai.com/codex/device".into());
                self.emitted_device_code = true;
                out.push(AuthLoginEvent::DeviceCode { url, code });
            }
        }

        if !self.emitted_code_prompt && is_code_prompt_line(line) {
            self.emitted_code_prompt = true;
            out.push(AuthLoginEvent::CodePrompt {
                prompt: line.to_string(),
                allow_callback_url: line.to_ascii_lowercase().contains("url")
                    || self.agent == "antigravity"
                    || self.agent == "claude",
            });
        }
    }
}

fn strip_ansi(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if matches!(chars.peek(), Some('[')) {
                chars.next();
                for ch in chars.by_ref() {
                    if ('@'..='~').contains(&ch) {
                        break;
                    }
                }
            } else if matches!(chars.peek(), Some(']')) {
                chars.next();
                while let Some(ch) = chars.next() {
                    if ch == '\x07' {
                        break;
                    }
                    if ch == '\x1b' && matches!(chars.peek(), Some('\\')) {
                        chars.next();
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

fn extract_https_url(line: &str) -> Option<String> {
    let idx = line.find("https://")?;
    let rest = &line[idx..];
    let end = rest
        .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | ')' | ']'))
        .unwrap_or(rest.len());
    let url = rest[..end].trim_end_matches(['.', ',', ';']);
    if url.len() > "https://".len() {
        Some(url.to_string())
    } else {
        None
    }
}

/// Match device authorization codes such as Codex's `4Q4M-33PYF` or `ABCD-EFGH`.
fn extract_device_code(line: &str) -> Option<String> {
    for raw in line.split_whitespace() {
        let token = raw.trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-');
        let Some((left, right)) = token.split_once('-') else {
            continue;
        };
        if right.contains('-') {
            continue;
        }
        let ok_len = (4..=5).contains(&left.len()) && (4..=5).contains(&right.len());
        let ok_chars = left
            .chars()
            .chain(right.chars())
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit());
        let has_digit = left
            .chars()
            .chain(right.chars())
            .any(|c| c.is_ascii_digit());
        if ok_len && ok_chars && has_digit {
            return Some(token.to_string());
        }
    }
    None
}

fn is_code_prompt_line(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    (lower.contains("paste") || lower.contains("enter"))
        && (lower.contains("authorization code")
            || lower.contains("auth code")
            || lower.contains("verification code")
            || lower.contains("callback url")
            || lower.contains("code here"))
}

async fn run_login_task(
    login_id: String,
    agent: String,
    bin: std::path::PathBuf,
    spec: LoginCommandSpec,
    cfg: Config,
    mgr: Arc<Manager>,
    entry: Arc<LoginEntry>,
    mut input_rx: tokio::sync::mpsc::UnboundedReceiver<String>,
    mut cancel_rx: tokio::sync::oneshot::Receiver<()>,
) {
    crate::daemon_log::info("auth", format!("login start: id={login_id} agent={agent} open_browser={}", spec.opened_locally));

    let spawned = match spawn_login_process(&bin, &spec) {
        Ok(s) => s,
        Err(e) => {
            crate::daemon_log::warn("auth", format!("login spawn failed: id={login_id} agent={agent} error={e:#}"));
            entry.push(AuthLoginEvent::Result {
                outcome: "failed".into(),
                reason: Some("process_failed".into()),
                suspended_sessions: None,
            });
            return;
        }
    };

    let (mut child, mut reader, mut writer) = spawned;
    let parser = Arc::new(Mutex::new(OutputParser::new(&agent, spec.opened_locally)));
    let entry_read = entry.clone();
    let parser_read = parser.clone();
    let read_task = tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let text = String::from_utf8_lossy(&buf[..n]);
                    let events = parser_read.lock().unwrap().feed(&text);
                    for ev in events {
                        entry_read.push(ev);
                    }
                }
                Err(_) => break,
            }
        }
    });

    let write_task = tokio::spawn(async move {
        use std::io::Write;
        while let Some(code) = input_rx.recv().await {
            let line = format!("{code}\n");
            let write_ok = tokio::task::block_in_place(|| {
                writer.write_all(line.as_bytes()).and_then(|_| writer.flush()).is_ok()
            });
            if !write_ok {
                break;
            }
        }
    });

    let deadline = tokio::time::sleep(LOGIN_TIMEOUT);
    tokio::pin!(deadline);

    enum WaitOutcome {
        Exited(std::io::Result<std::process::ExitStatus>),
        Cancelled,
        TimedOut,
    }

    let wait_outcome = tokio::select! {
        status = child.wait() => WaitOutcome::Exited(status),
        _ = &mut cancel_rx => WaitOutcome::Cancelled,
        _ = &mut deadline => WaitOutcome::TimedOut,
    };

    match wait_outcome {
        WaitOutcome::Cancelled => {
            super::kill_tree(&mut child).await;
            write_task.abort();
            let _ = tokio::time::timeout(Duration::from_secs(1), read_task).await;
            crate::daemon_log::info("auth", format!("login cancelled: id={login_id} agent={agent}"));
            entry.push(AuthLoginEvent::Result {
                outcome: "cancelled".into(),
                reason: None,
                suspended_sessions: None,
            });
        }
        WaitOutcome::TimedOut => {
            super::kill_tree(&mut child).await;
            write_task.abort();
            let _ = tokio::time::timeout(Duration::from_secs(1), read_task).await;
            crate::daemon_log::warn("auth", format!("login timed out: id={login_id} agent={agent}"));
            entry.push(AuthLoginEvent::Result {
                outcome: "failed".into(),
                reason: Some("timed_out".into()),
                suspended_sessions: None,
            });
        }
        WaitOutcome::Exited(status) => {
            write_task.abort();
            let _ = tokio::time::timeout(Duration::from_millis(250), read_task).await;
            let ok = status.map(|s| s.success()).unwrap_or(false);
            if ok {
                let suspended = mgr.suspend_idle_for_agent(&agent);
                models_cache::remove(&agent);
                crate::daemon_log::info(
                    "auth",
                    format!("login succeeded: id={login_id} agent={agent} suspended_sessions={suspended}"),
                );
                // Notify the client immediately; warm the models cache in the background
                // so the sign-in dialog does not stall for 3-15s waiting on CLI model probing.
                entry.push(AuthLoginEvent::Result {
                    outcome: "logged_in".into(),
                    reason: None,
                    suspended_sessions: Some(suspended),
                });
                let warm_cfg = cfg.clone();
                let warm_agent = agent.clone();
                tokio::spawn(async move {
                    let _ = tokio::time::timeout(
                        Duration::from_secs(15),
                        super::list_models_with_options(&warm_cfg, &warm_agent, true),
                    )
                    .await;
                });
            } else {
                crate::daemon_log::warn("auth", format!("login failed: id={login_id} agent={agent}"));
                entry.push(AuthLoginEvent::Result {
                    outcome: "failed".into(),
                    reason: Some("rejected".into()),
                    suspended_sessions: None,
                });
            }
        }
    }
}

#[cfg(unix)]
fn spawn_login_process(
    bin: &std::path::Path,
    spec: &LoginCommandSpec,
) -> Result<(tokio::process::Child, std::fs::File, std::fs::File)> {
    use std::os::fd::{FromRawFd, RawFd};
    use std::process::Stdio;

    let mut master: RawFd = -1;
    let mut slave: RawFd = -1;
    let rc = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if rc != 0 {
        return Err(std::io::Error::last_os_error()).context("openpty");
    }

    let master_read = unsafe { std::fs::File::from_raw_fd(master) };
    let master_write = master_read.try_clone().context("clone pty master")?;
    let slave_in = unsafe { std::fs::File::from_raw_fd(slave) };
    let slave_out = slave_in.try_clone().context("clone pty slave stdout")?;
    let slave_err = slave_in.try_clone().context("clone pty slave stderr")?;

    let mut cmd = tokio::process::Command::new(bin);
    cmd.args(&spec.args);
    crate::shellenv::apply(&mut cmd);
    for k in &spec.env_remove {
        cmd.env_remove(k);
    }
    for (k, v) in &spec.env_set {
        cmd.env(k, v);
    }
    cmd.stdin(Stdio::from(slave_in))
        .stdout(Stdio::from(slave_out))
        .stderr(Stdio::from(slave_err));
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let child = cmd.spawn().with_context(|| format!("spawn {}", bin.display()))?;
    Ok((child, master_read, master_write))
}

#[cfg(not(unix))]
fn spawn_login_process(
    _bin: &std::path::Path,
    _spec: &LoginCommandSpec,
) -> Result<(tokio::process::Child, std::fs::File, std::fs::File)> {
    bail!("managed login PTY is not yet supported on this platform")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_real_cursor_login_output() {
        let mut p = OutputParser::new("cursor", false);
        let sample = "\x1b[32mStarting login process...\x1b[0m\r\n\
            Authenticating with Cursor...\r\n\
            Waiting for browser authentication...\r\n\
            Open a browser and navigate to this link: https://cursor.com/loginDeepControl?challenge=abc&uuid=123\r\n";
        let events = p.feed(sample);
        assert_eq!(
            events,
            vec![AuthLoginEvent::AuthUrl {
                url: "https://cursor.com/loginDeepControl?challenge=abc&uuid=123".into(),
                opened_locally: false,
            }]
        );
    }

    #[test]
    fn parses_real_codex_standard_login_output() {
        let mut p = OutputParser::new("codex", true);
        let sample = "Starting local login server on http://localhost:1455.\r\n\
            If your browser did not open, navigate to this URL to authenticate:\r\n\
            \r\n\
            https://auth.openai.com/oauth/authorize?response_type=code&client_id=app_123&redirect_uri=http%3A%2F%2F127.0.0.1%3A1455%2Fauth%2Fcallback&state=abc\r\n\
            \r\n\
            On a remote or headless machine? Use `codex login --device-auth` instead.\r\n";
        let events = p.feed(sample);
        assert_eq!(
            events,
            vec![AuthLoginEvent::AuthUrl {
                url: "https://auth.openai.com/oauth/authorize?response_type=code&client_id=app_123&redirect_uri=http%3A%2F%2F127.0.0.1%3A1455%2Fauth%2Fcallback&state=abc".into(),
                opened_locally: true,
            }]
        );
    }

    #[test]
    fn parses_real_codex_device_auth_output() {
        let mut p = OutputParser::new("codex", false);
        let sample = "Welcome to Codex\r\n\
            1. Open this link in your browser and sign in to your account\r\n\
               https://auth.openai.com/codex/device\r\n\
            2. Enter this one-time code (expires in 15 minutes)\r\n\
               4Q4M-33PYF\r\n";
        let events = p.feed(sample);
        assert_eq!(
            events,
            vec![AuthLoginEvent::DeviceCode {
                url: "https://auth.openai.com/codex/device".into(),
                code: "4Q4M-33PYF".into(),
            }]
        );
    }

    #[test]
    fn parses_real_antigravity_no_browser_output() {
        let mut p = OutputParser::new("antigravity", false);
        let sample = "Open this URL in a browser to sign in with Google:\r\n\
              https://accounts.google.com/o/oauth2/auth?client_id=abc&state=xyz\r\n\
            Paste the authorization code (or full callback URL) and press Enter:";
        let events = p.feed(sample);
        assert_eq!(
            events,
            vec![
                AuthLoginEvent::AuthUrl {
                    url: "https://accounts.google.com/o/oauth2/auth?client_id=abc&state=xyz".into(),
                    opened_locally: false,
                },
                AuthLoginEvent::CodePrompt {
                    prompt: "Paste the authorization code (or full callback URL) and press Enter:".into(),
                    allow_callback_url: true,
                },
            ]
        );
    }

    #[test]
    fn allowlists_only_m2_agents_and_strips_ssh_for_antigravity() {
        assert_eq!(auth_actions("cursor"), vec!["login"]);
        assert_eq!(auth_actions("codex"), vec!["login"]);
        assert_eq!(auth_actions("claude"), vec!["login"]);
        assert_eq!(auth_actions("antigravity"), vec!["login"]);
        assert!(auth_actions("custom-foo").is_empty());

        let agy = login_command_spec("antigravity", false).unwrap();
        assert_eq!(agy.args, vec!["login", "--no-browser"]);
        assert!(agy.env_remove.contains(&"SSH_CLIENT".to_string()));
        assert!(agy.env_remove.contains(&"SSH_TTY".to_string()));

        let cursor = login_command_spec("cursor", false).unwrap();
        assert!(cursor.env_set.contains(&("NO_OPEN_BROWSER".into(), "1".into())));

        let codex = login_command_spec("codex", false).unwrap();
        assert_eq!(codex.args, vec!["login"]);
        assert!(codex.opened_locally);
    }
}
