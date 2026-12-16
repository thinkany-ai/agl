//! Agent data homes apart from the person's own.
//!
//! A hub's sessions run Claude Code and Codex on this computer, and those
//! CLIs keep every conversation in their data home (`~/.claude`,
//! `~/.codex`), where the person's own apps list them — the Codex desktop
//! app shows them among the person's chats. With `HubLink::isolated_agents`
//! a hub's new sessions get a home of their own under
//! `$AGL_HOME/agents/<agent>`, still signed in with the person's login:
//!
//! - Codex: `CODEX_HOME=<home>`, with `auth.json`, its lock files
//!   (`auth.lock`, `auth.json.lock`), `mcp-oauth-locks`, `config.toml`,
//!   `AGENTS.md`, `rules`, `skills`, `plugins`, `.tmp/bundled-marketplaces`,
//!   `browser`, `computer-use` and `chrome-native-hosts-v2.json` linked back
//!   to the person's Codex home so login refreshes serialize and bundled
//!   plugins (browser, computer-use) and user settings keep working, while
//!   `sessions`, SQLite state and thread writer locks stay isolated. Codex
//!   keeping its login in the keyring (`cli_auth_credentials_store`), a custom
//!   `model_provider`, or no `auth.json` cannot be shared this way: such a
//!   session keeps the person's home.
//! - Claude Code: `CLAUDE_CONFIG_DIR=<home>`, and
//!   `CLAUDE_SECURESTORAGE_CONFIG_DIR` naming the person's own config
//!   directory (empty for the default `~/.claude`), so its credentials are
//!   read from, and refreshed in, the person's keychain item.
//!
//! - Pi, OMP, OpenCode and Antigravity: only their sessions move (Pi's
//!   `PI_CODING_AGENT_SESSION_DIR`, OMP's `--session-dir`, OpenCode's
//!   `OPENCODE_DB`, Antigravity's `--app-data-dir`), so the login and
//!   settings stay the person's as they are. Antigravity's app data
//!   directory holds its conversations, not its login or settings; it must
//!   be relative to its Gemini directory (`~/.gemini`), so agl passes the
//!   path from there to the agent's home.
//!
//! - Kiro CLI: `KIRO_HOME=<home>` (its `~/.kiro`), with everything in the
//!   person's `~/.kiro` but its sessions and logs linked in (settings,
//!   agents, steering, skills, powers, per-workspace permissions, …), so it
//!   runs as the person set it up. Its login is not in that directory.
//!
//! Other agents keep the person's home: moving theirs moves their login with
//! it, and several of them replace a symbolically linked credentials file
//! with a copy when they refresh it.
//!
//! A session decides at creation and keeps its home for life, so its
//! native conversation can always be resumed; one created to `resume` a
//! conversation from the person's home stays there.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::{AgentDef, Protocol};
use crate::shellenv;

/// Where an agent keeps its conversations apart from the person's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Isolation {
    /// Its whole data home (`CODEX_HOME`, `CLAUDE_CONFIG_DIR`), the login
    /// shared back.
    Home,
    /// Only its sessions; its login and settings stay the person's: Pi
    /// (`PI_CODING_AGENT_SESSION_DIR`), OMP (`--session-dir`), OpenCode
    /// (`OPENCODE_DB`, its session database), Antigravity
    /// (`--app-data-dir`), Kiro (`KIRO_HOME`, the rest linked back).
    Sessions,
}

fn isolation(def: &AgentDef) -> Option<Isolation> {
    match (def.protocol, def.id.as_str()) {
        (Protocol::Codex | Protocol::Claude, _) => Some(Isolation::Home),
        (Protocol::Pi, "pi") | (Protocol::Acp, "omp" | "opencode" | "antigravity" | "kiro") => Some(Isolation::Sessions),
        _ => None,
    }
}

/// Whether `def` supports an isolated data/session home apart from the person's.
pub fn supports_isolation(def: &AgentDef) -> bool {
    isolation(def).is_some()
}

/// The home a new session of `def` should get, or None to use the person's
/// own (other agents, or a login that cannot be shared).
pub fn home_for(def: &AgentDef) -> Option<PathBuf> {
    let base = crate::config::home().join("agents");
    match (isolation(def)?, def.protocol) {
        (Isolation::Home, Protocol::Codex) => codex_shareable(&codex_source()).then(|| base.join("codex")),
        (Isolation::Home, _) => Some(base.join("claude")),
        (Isolation::Sessions, _) => Some(base.join(&def.id)),
    }
}

/// The home to use when resuming `native_id` for a hub with `isolated_agents`:
/// returns the isolated home if `native_id` already exists there (for instance
/// after a session expired past TTL or a hub URL changed), otherwise None so a
/// conversation from the person's own home stays there.
pub fn home_for_resume(def: &AgentDef, native_id: &str) -> Option<PathBuf> {
    let home = home_for(def)?;
    contains_native_session(def, &home, native_id).then_some(home)
}

/// Whether `native_id` already has a stored conversation inside the isolated
/// `home` for `def`.
pub(crate) fn contains_native_session(def: &AgentDef, home: &Path, native_id: &str) -> bool {
    let id = native_id.trim();
    if id.is_empty() || id.contains('/') || id.contains('\\') || id.contains("..") || !home.is_dir() {
        return false;
    }
    match (isolation(def), def.protocol, def.id.as_str()) {
        (Some(Isolation::Home), Protocol::Codex, _) => dir_contains_name(&home.join("sessions"), id, 6),
        (Some(Isolation::Home), Protocol::Claude, _) => dir_contains_name(&home.join("projects"), id, 6),
        (Some(Isolation::Sessions), Protocol::Pi, "pi") => dir_contains_name(&home.join("sessions"), id, 6),
        (Some(Isolation::Sessions), Protocol::Acp, "omp" | "kiro") => dir_contains_name(&home.join("sessions"), id, 6),
        (Some(Isolation::Sessions), Protocol::Acp, "antigravity") => dir_contains_name(home, id, 6),
        (Some(Isolation::Sessions), Protocol::Acp, "opencode") => file_contains_bytes(&home.join("opencode.db"), id.as_bytes()),
        _ => false,
    }
}

fn dir_contains_name(root: &Path, needle: &str, max_depth: usize) -> bool {
    if max_depth == 0 || !root.is_dir() {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(root) else { return false };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().contains(needle) {
            return true;
        }
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_dir() && !ft.is_symlink() && dir_contains_name(&entry.path(), needle, max_depth - 1) {
            return true;
        }
    }
    false
}

fn file_contains_bytes(path: &Path, needle: &[u8]) -> bool {
    use std::io::Read;
    if needle.is_empty() || !path.is_file() {
        return false;
    }
    let Ok(mut file) = std::fs::File::open(path) else { return false };
    let overlap = needle.len().saturating_sub(1);
    let mut buf = vec![0u8; 64 * 1024 + overlap];
    let mut carry = 0usize;
    loop {
        let Ok(n) = file.read(&mut buf[carry..]) else { return false };
        if n == 0 {
            return false;
        }
        let filled = carry + n;
        if buf[..filled].windows(needle.len()).any(|w| w == needle) {
            return true;
        }
        if overlap == 0 {
            carry = 0;
        } else {
            let keep = filled.min(overlap);
            buf.copy_within(filled - keep..filled, 0);
            carry = keep;
        }
    }
}

/// Where a model-list probe of `def` keeps its throwaway session: agents
/// that can only close one, not delete it, would otherwise leave an empty
/// conversation in the person's history each time a hub refreshes models.
pub fn probe_home(def: &AgentDef) -> Option<PathBuf> {
    (isolation(def) == Some(Isolation::Sessions) && def.id == "antigravity").then(|| crate::config::home().join("agents").join("antigravity-probe"))
}

/// The command-line arguments that put an agent in `home`.
pub fn args(def: &AgentDef, home: &Path) -> Vec<String> {
    match (isolation(def), def.protocol, def.id.as_str()) {
        (Some(Isolation::Home), Protocol::Codex, _) => {
            // Codex accepts bundled plugins only under the active CODEX_HOME;
            // override an existing `marketplaces.openai-bundled` entry's source
            // path through our `.tmp` link without fabricating a partial table.
            let bundled = home.join(".tmp").join("bundled-marketplaces").join("openai-bundled");
            let configured = std::fs::read_to_string(home.join("config.toml"))
                .ok()
                .is_some_and(|cfg| has_codex_bundled_marketplace(&cfg));
            if bundled.is_dir() && configured {
                if let Ok(value) = serde_json::to_string(&bundled.display().to_string()) {
                    return vec!["-c".into(), format!("marketplaces.openai-bundled.source={value}")];
                }
            }
            Vec::new()
        }
        (Some(Isolation::Sessions), _, "omp") => vec!["--session-dir".into(), home.join("sessions").display().to_string()],
        (Some(Isolation::Sessions), _, "antigravity") => {
            if let Err(e) = std::fs::create_dir_all(home) {
                eprintln!("agent home {}: {e}", home.display());
            }
            let gemini = dirs::home_dir().unwrap_or_default().join(".gemini");
            match relative_to(&gemini, home) {
                Some(rel) => vec!["--app-data-dir".into(), rel.display().to_string()],
                None => Vec::new(),
            }
        }
        _ => Vec::new(),
    }
}

/// `to` as a path relative to `from`, through `..` where needed; both are
/// resolved first (an existing prefix of each), so a symbolic link on either
/// side cannot send `..` elsewhere. None when they share no root.
fn relative_to(from: &Path, to: &Path) -> Option<PathBuf> {
    let (from, to) = (resolved(from), resolved(to));
    let (a, b): (Vec<_>, Vec<_>) = (from.components().collect(), to.components().collect());
    let common = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    if common == 0 {
        return None;
    }
    let mut out: PathBuf = a[common..].iter().map(|_| std::path::Component::ParentDir).collect();
    out.extend(&b[common..]);
    Some(if out.as_os_str().is_empty() { PathBuf::from(".") } else { out })
}

/// `p` with its longest existing prefix resolved through symbolic links.
fn resolved(p: &Path) -> PathBuf {
    let mut rest = Vec::new();
    let mut cur = p.to_path_buf();
    loop {
        if let Ok(real) = std::fs::canonicalize(&cur) {
            return rest.iter().rev().fold(real, |acc, c| acc.join(c));
        }
        match (cur.file_name().map(|n| n.to_os_string()), cur.parent()) {
            (Some(name), Some(parent)) => {
                rest.push(name);
                cur = parent.to_path_buf();
            }
            _ => return p.to_path_buf(),
        }
    }
}

/// The variables that put an agent in `home` (prepared first: the directory,
/// and Codex's link to the person's login).
pub fn env(def: &AgentDef, home: &Path) -> Vec<(String, String)> {
    if let Err(e) = std::fs::create_dir_all(home) {
        eprintln!("agent home {}: {e}", home.display());
    }
    if isolation(def) == Some(Isolation::Sessions) {
        return match def.id.as_str() {
            "pi" => vec![("PI_CODING_AGENT_SESSION_DIR".into(), home.join("sessions").display().to_string())],
            "opencode" => vec![("OPENCODE_DB".into(), home.join("opencode.db").display().to_string())],
            "kiro" => {
                if let Err(e) = link_kiro_config(&kiro_source(), home) {
                    eprintln!("agent home {}: {e}", home.display());
                }
                vec![("KIRO_HOME".into(), home.display().to_string())]
            }
            _ => Vec::new(),
        };
    }
    match def.protocol {
        Protocol::Codex => {
            if let Err(e) = prepare_codex_home(&codex_source(), home) {
                eprintln!("agent home {}: {e}", home.display());
            }
            vec![("CODEX_HOME".into(), home.display().to_string())]
        }
        Protocol::Claude => {
            if let Err(e) = prepare_claude_home(&claude_source(), home) {
                eprintln!("agent home {}: {e}", home.display());
            }
            // The person's own config directory names their keychain item;
            // empty means the default one. A value they set themselves wins.
            let store = shellenv::var("CLAUDE_SECURESTORAGE_CONFIG_DIR")
                .or_else(|| shellenv::var("CLAUDE_CONFIG_DIR"))
                .unwrap_or_default();
            vec![
                ("CLAUDE_CONFIG_DIR".into(), home.display().to_string()),
                ("CLAUDE_SECURESTORAGE_CONFIG_DIR".into(), store),
            ]
        }
        _ => Vec::new(),
    }
}

/// The person's Codex home.
fn codex_source() -> PathBuf {
    shellenv::var("CODEX_HOME").map(PathBuf::from).unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".codex"))
}

/// Whether Codex's login in `source` can be shared through `auth.json`.
fn codex_shareable(source: &Path) -> bool {
    if !source.join("auth.json").is_file() {
        return false;
    }
    let config = std::fs::read_to_string(source.join("config.toml")).unwrap_or_default();
    let store = top_level(&config, "cli_auth_credentials_store");
    let provider = top_level(&config, "model_provider");
    matches!(store.as_deref(), None | Some("file")) && matches!(provider.as_deref(), None | Some("openai"))
}

/// Whether a Codex `config.toml` declares `marketplaces.openai-bundled`.
fn has_codex_bundled_marketplace(config: &str) -> bool {
    fn segs(s: &str) -> Vec<&str> {
        s.split('.')
            .map(|p| p.trim().trim_matches(|c| c == '"' || c == '\''))
            .collect()
    }
    let mut in_root = true;
    let mut in_marketplaces = false;
    for raw in config.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if let Some(header) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
            if header.starts_with('[') {
                in_root = false;
                in_marketplaces = false;
                continue;
            }
            let parts = segs(header);
            if parts.as_slice() == ["marketplaces", "openai-bundled"] {
                return true;
            }
            in_root = false;
            in_marketplaces = parts.as_slice() == ["marketplaces"];
            continue;
        }
        if let Some((lhs, _)) = line.split_once('=') {
            let parts = segs(lhs);
            if in_root && parts.starts_with(&["marketplaces", "openai-bundled"])
                || in_marketplaces && parts.first() == Some(&"openai-bundled")
            {
                return true;
            }
        }
    }
    false
}

/// A top-level string setting of a `config.toml` (before the first table).
fn top_level(config: &str, key: &str) -> Option<String> {
    for line in config.lines().map(str::trim) {
        if line.starts_with('[') {
            break;
        }
        let Some((k, v)) = line.split_once('=') else { continue };
        if k.trim() == key {
            let v = v.split('#').next().unwrap_or("").trim();
            return Some(v.trim_matches(|c| c == '"' || c == '\'').to_string());
        }
    }
    None
}

/// The person's Kiro home.
fn kiro_source() -> PathBuf {
    shellenv::var("KIRO_HOME").map(PathBuf::from).unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".kiro"))
}

/// What Kiro keeps per conversation in its home; the rest is the person's
/// setup.
const KIRO_SESSION_ENTRIES: &[&str] = &["sessions", "session-index", "session-leases", "session-relationships", "logs"];

/// Links each entry of the person's Kiro home but its sessions and logs into
/// `home`, leaving alone what is already there.
fn link_kiro_config(source: &Path, home: &Path) -> std::io::Result<()> {
    let Ok(entries) = std::fs::read_dir(source) else { return Ok(()) };
    for e in entries.flatten() {
        let name = e.file_name();
        if KIRO_SESSION_ENTRIES.iter().any(|s| name == *s) {
            continue;
        }
        let link = home.join(&name);
        if std::fs::symlink_metadata(&link).is_ok() {
            continue;
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(e.path(), &link)?;
    }
    Ok(())
}

/// Serializes preparing the shared Claude isolated home across concurrent spawns.
static CLAUDE_PREPARE: Mutex<()> = Mutex::new(());

/// The person's Claude Code config home (`~/.claude`, or `CLAUDE_CONFIG_DIR`).
fn claude_source() -> PathBuf {
    shellenv::var("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".claude"))
}

/// User-owned Claude Code config, skills, plugins, agents, hooks and MCP setup
/// linked into the isolated `CLAUDE_CONFIG_DIR` while keeping `projects/`,
/// `history.jsonl`, `todos/`, `debug/` and session files isolated.
#[cfg(unix)]
const CLAUDE_SHARED_ENTRIES: &[&str] = &[
    "settings.json",
    "settings.local.json",
    "CLAUDE.md",
    "skills",
    "plugins",
    "agents",
    "commands",
    "hooks",
    "mcp.json",
    ".mcp.json",
];

/// Prepares Claude Code's isolated `home` by linking allowlisted user config,
/// skills, plugins and MCP files from `source` without sharing sessions.
fn prepare_claude_home(source: &Path, home: &Path) -> std::io::Result<()> {
    let _guard = CLAUDE_PREPARE.lock().unwrap_or_else(|e| e.into_inner());
    std::fs::create_dir_all(home)?;
    if resolved(source) == resolved(home) {
        return Ok(());
    }
    #[cfg(unix)]
    {
        for &name in CLAUDE_SHARED_ENTRIES {
            let target = source.join(name);
            let present = std::fs::symlink_metadata(&target).is_ok();
            let replace = match name {
                "skills" | "plugins" | "agents" | "commands" | "hooks" => Replace::DirIf(|d| dir_only_contains(d, &[])),
                _ => Replace::SymlinkOnly,
            };
            sync_shared_link(&target, &home.join(name), present, replace);
        }
    }
    Ok(())
}

/// Serializes preparing the shared Codex isolated home across concurrent spawns.
static CODEX_PREPARE: Mutex<()> = Mutex::new(());

/// Files and directories from the person's Codex home shared into the isolated
/// home so plugins (browser, computer-use), skills, rules, user config and MCP
/// OAuth locks keep working while sessions and SQLite state remain isolated.
#[cfg(unix)]
const CODEX_SHARED_ENTRIES: &[&str] = &[
    "config.toml",
    "AGENTS.md",
    "chrome-native-hosts-v2.json",
    "plugins",
    "skills",
    "rules",
    "browser",
    "computer-use",
    "mcp-oauth-locks",
];

/// Prepares Codex's isolated `home`: links `auth.json` and its lock files,
/// links the allowlisted config/plugin/runtime entries from `source`, and
/// links `.tmp/bundled-marketplaces` so bundled plugins resolve under `home`.
fn prepare_codex_home(source: &Path, home: &Path) -> std::io::Result<()> {
    let _guard = CODEX_PREPARE.lock().unwrap_or_else(|e| e.into_inner());
    std::fs::create_dir_all(home)?;
    if resolved(source) == resolved(home) {
        return Ok(());
    }
    link_codex_login(source, home)?;
    #[cfg(unix)]
    {
        let has_auth = source.join("auth.json").is_file();
        for lock in ["auth.lock", "auth.json.lock"] {
            let target = source.join(lock);
            if has_auth && std::fs::symlink_metadata(&target).is_err() {
                use std::os::unix::fs::OpenOptionsExt;
                let _ = std::fs::OpenOptions::new().create(true).write(true).truncate(false).mode(0o600).open(&target);
            }
            let present = std::fs::symlink_metadata(&target).is_ok();
            sync_shared_link(&target, &home.join(lock), present, Replace::NonDir);
        }
        for &name in CODEX_SHARED_ENTRIES {
            let target = source.join(name);
            let present = std::fs::symlink_metadata(&target).is_ok();
            let replace = match name {
                "skills" => Replace::DirIf(|d| dir_only_contains(d, &[".system"])),
                "plugins" => Replace::DirIf(|d| {
                    dir_only_contains(d, &["cache", ".remote-plugin-install-staging"])
                        && (!d.join("cache").exists() || dir_only_contains(&d.join("cache"), &["openai-curated-remote"]))
                }),
                "rules" | "browser" | "computer-use" | "mcp-oauth-locks" => Replace::DirIf(|d| dir_only_contains(d, &[])),
                _ => Replace::SymlinkOnly,
            };
            sync_shared_link(&target, &home.join(name), present, replace);
        }
        let bundled_src = source.join(".tmp").join("bundled-marketplaces");
        let tmp_dir = home.join(".tmp");
        let bundled_link = tmp_dir.join("bundled-marketplaces");
        if bundled_src.is_dir() {
            match std::fs::create_dir_all(&tmp_dir) {
                Ok(()) => sync_shared_link(&bundled_src, &bundled_link, true, Replace::DirIf(|d| dir_only_contains(d, &[]))),
                Err(e) => eprintln!("agent home {}: {e}", tmp_dir.display()),
            }
        } else {
            sync_shared_link(&bundled_src, &bundled_link, false, Replace::SymlinkOnly);
        }
    }
    Ok(())
}

/// Keeps `<link>` pointing at `<target>` when `present`, or removes a dangling
/// link back to `<target>` when the source entry disappeared. Errors are logged
/// per entry so one failure never aborts linking the rest of the Codex home.
#[cfg(unix)]
fn sync_shared_link(target: &Path, link: &Path, present: bool, replace: Replace) {
    if !present {
        if std::fs::read_link(link).ok().as_deref() == Some(target) {
            if let Err(e) = std::fs::remove_file(link) {
                eprintln!("agent home {}: {e}", link.display());
            }
        }
        return;
    }
    if let Err(e) = ensure_symlink(target, link, replace) {
        eprintln!("agent home {}: {e}", link.display());
    }
}

/// Points `<home>/auth.json` at the person's, replacing a file Codex may
/// have left there (the person's login is the one to keep).
fn link_codex_login(source: &Path, home: &Path) -> std::io::Result<()> {
    let target = source.join("auth.json");
    if !target.is_file() {
        return Ok(());
    }
    #[cfg(unix)]
    {
        ensure_symlink(&target, &home.join("auth.json"), Replace::NonDir)
    }
    #[cfg(not(unix))]
    {
        // Windows needs a privilege for symbolic links: share by copy, which
        // a token refresh on either side outdates.
        std::fs::copy(&target, home.join("auth.json")).map(|_| ())
    }
}

#[cfg(unix)]
enum Replace {
    /// Only replace an existing symlink pointing elsewhere; keep real files/dirs.
    SymlinkOnly,
    /// Replace any existing symlink or regular file (used for auth.json & lock files).
    NonDir,
    /// Replace a symlink, or a real directory that matches the predicate (migration).
    DirIf(fn(&Path) -> bool),
}

#[cfg(unix)]
fn ensure_symlink(target: &Path, link: &Path, replace: Replace) -> std::io::Result<()> {
    if std::fs::read_link(link).ok().as_deref() == Some(target) {
        return Ok(());
    }
    match std::fs::symlink_metadata(link) {
        Ok(meta) if meta.file_type().is_symlink() => std::fs::remove_file(link)?,
        Ok(meta) if matches!(replace, Replace::NonDir) && !meta.is_dir() => std::fs::remove_file(link)?,
        Ok(meta) if meta.is_dir() => match replace {
            Replace::DirIf(ok) if ok(link) => std::fs::remove_dir_all(link)?,
            _ => {
                eprintln!("agent home: keeping existing {} instead of linking {}", link.display(), target.display());
                return Ok(());
            }
        },
        Ok(_) => {
            eprintln!("agent home: keeping existing {} instead of linking {}", link.display(), target.display());
            return Ok(());
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    std::os::unix::fs::symlink(target, link)
}

#[cfg(unix)]
fn dir_only_contains(dir: &Path, allowed: &[&str]) -> bool {
    let Ok(rd) = std::fs::read_dir(dir) else { return false };
    rd.into_iter().all(|entry| {
        entry.ok().is_some_and(|e| {
            let name = e.file_name();
            let s = name.to_string_lossy();
            s == ".DS_Store" || allowed.contains(&s.as_ref())
        })
    })
}

#[cfg(test)]
mod tests {

    fn agent(id: &str) -> AgentDef {
        super::super::registry(&crate::config::Config::default()).into_iter().find(|d| d.id == id).unwrap()
    }

    #[test]
    fn pi_omp_opencode_and_antigravity_keep_only_their_sessions_apart() {
        let home = dir("sessions");
        assert_eq!(env(&agent("pi"), &home), vec![("PI_CODING_AGENT_SESSION_DIR".to_string(), home.join("sessions").display().to_string())]);
        assert_eq!(env(&agent("opencode"), &home), vec![("OPENCODE_DB".to_string(), home.join("opencode.db").display().to_string())]);
        assert!(env(&agent("omp"), &home).is_empty());
        assert_eq!(args(&agent("omp"), &home), vec!["--session-dir".to_string(), home.join("sessions").display().to_string()]);
        for id in ["pi", "omp", "opencode", "antigravity", "kiro"] {
            assert!(home_for(&agent(id)).unwrap().ends_with(format!("agents/{id}")), "{id}");
        }
        assert!(env(&agent("antigravity"), &home).is_empty());
        let a = args(&agent("antigravity"), &home.join("antigravity"));
        assert_eq!(a[0], "--app-data-dir");
        assert!(Path::new(&a[1]).is_relative(), "agy refuses an absolute app data dir");
        // `..` taken lexically from the resolved Gemini directory, as agy does.
        let mut landed = resolved(&dirs::home_dir().unwrap().join(".gemini"));
        for c in Path::new(&a[1]).components() {
            match c {
                std::path::Component::ParentDir => assert!(landed.pop()),
                c => landed.push(c),
            }
        }
        assert_eq!(landed, resolved(&home.join("antigravity")));
        assert!(probe_home(&agent("antigravity")).unwrap().ends_with("agents/antigravity-probe"));
        assert_eq!(probe_home(&agent("omp")), None);
    }

    #[cfg(unix)]
    #[test]
    fn kiro_keeps_the_persons_setup_and_only_its_sessions_apart() {
        let (source, home) = (dir("kiro-src"), dir("kiro-home"));
        for d in ["settings", "agents", "sessions", "logs", "session-index"] {
            std::fs::create_dir_all(source.join(d)).unwrap();
        }
        std::fs::create_dir_all(home.join("steering")).unwrap();
        std::fs::create_dir_all(source.join("steering")).unwrap();
        link_kiro_config(&source, &home).unwrap();
        link_kiro_config(&source, &home).unwrap(); // again: nothing to do
        assert_eq!(std::fs::read_link(home.join("settings")).unwrap(), source.join("settings"));
        assert_eq!(std::fs::read_link(home.join("agents")).unwrap(), source.join("agents"));
        for d in ["sessions", "logs", "session-index"] {
            assert!(!home.join(d).exists(), "{d}");
        }
        assert!(std::fs::read_link(home.join("steering")).is_err(), "what is there stays");
        let vars = env(&agent("kiro"), &home);
        assert_eq!(vars, vec![("KIRO_HOME".to_string(), home.display().to_string())]);
        assert!(args(&agent("kiro"), &home).is_empty());
        std::fs::remove_dir_all(&source).unwrap();
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn relative_paths_climb_out_of_the_gemini_dir() {
        let root = dir("rel");
        let (gemini, target) = (root.join("u/.gemini"), root.join("u/.agl/agents/antigravity"));
        assert_eq!(relative_to(&gemini, &target).unwrap(), PathBuf::from("../.agl/agents/antigravity"));
        assert_eq!(relative_to(&gemini, &gemini.join("x")).unwrap(), PathBuf::from("x"));
        assert_eq!(relative_to(&gemini, &gemini).unwrap(), PathBuf::from("."));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn agents_whose_login_would_move_keep_the_persons_home() {
        for id in ["gemini", "kimi", "grok", "hermes", "openclaw", "droid", "cursor"] {
            assert_eq!(home_for(&agent(id)), None, "{id}");
            assert!(args(&agent(id), Path::new("/x")).is_empty(), "{id}");
        }
    }

    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("agl-isolation-{name}-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn codex_login_is_shared_only_from_a_file() {
        let src = dir("src");
        assert!(!codex_shareable(&src), "no auth.json");
        std::fs::write(src.join("auth.json"), "{}").unwrap();
        assert!(codex_shareable(&src));
        std::fs::write(src.join("config.toml"), "model = \"x\"\ncli_auth_credentials_store = \"file\" # ok\n[plugins.\"a\"]\nmodel_provider = \"z\"\n").unwrap();
        assert!(codex_shareable(&src), "file store; a table's keys are not top level");
        std::fs::write(src.join("config.toml"), "cli_auth_credentials_store = \"keyring\"\n").unwrap();
        assert!(!codex_shareable(&src));
        std::fs::write(src.join("config.toml"), "cli_auth_credentials_store = 'auto'\n").unwrap();
        assert!(!codex_shareable(&src));
        std::fs::write(src.join("config.toml"), "model_provider = \"ollama\"\n").unwrap();
        assert!(!codex_shareable(&src));
        std::fs::write(src.join("config.toml"), "model_provider = \"openai\"\n").unwrap();
        assert!(codex_shareable(&src));
        std::fs::remove_dir_all(&src).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn codex_home_links_login_locks_plugins_and_keeps_sessions_isolated() {
        let (src, home) = (dir("codex-src"), dir("codex-home"));
        std::fs::write(src.join("auth.json"), "{\"a\":1}").unwrap();
        std::fs::write(src.join("config.toml"), "model = \"x\"\n").unwrap();
        std::fs::write(src.join("AGENTS.md"), "rules").unwrap();
        std::fs::write(src.join("chrome-native-hosts-v2.json"), "{}").unwrap();
        std::fs::write(src.join("hooks.json"), "{}").unwrap();
        std::fs::write(src.join("state_5.sqlite"), "db").unwrap();
        for d in [
            "plugins/cache/openai-bundled/browser",
            "skills/custom",
            "rules",
            "browser",
            "computer-use",
            "mcp-oauth-locks",
            ".tmp/bundled-marketplaces/openai-bundled",
            ".tmp/git-temp-123",
            "sessions/2026",
            "thread-writer-locks",
        ] {
            std::fs::create_dir_all(src.join(d)).unwrap();
        }
        // A stale file Codex left behind is replaced by the link.
        std::fs::write(home.join("auth.json"), "stale").unwrap();
        std::fs::write(home.join("auth.lock"), "stale-lock").unwrap();

        prepare_codex_home(&src, &home).unwrap();
        // Idempotent on repeat.
        prepare_codex_home(&src, &home).unwrap();

        for name in [
            "auth.json",
            "auth.lock",
            "auth.json.lock",
            "config.toml",
            "AGENTS.md",
            "chrome-native-hosts-v2.json",
            "plugins",
            "skills",
            "rules",
            "browser",
            "computer-use",
            "mcp-oauth-locks",
        ] {
            assert_eq!(std::fs::read_link(home.join(name)).unwrap(), src.join(name), "{name}");
        }
        assert!(src.join("auth.lock").is_file(), "auth.lock created in source so both sides share one inode");
        assert!(src.join("auth.json.lock").is_file(), "auth.json.lock created in source so both sides share one inode");
        assert_eq!(
            std::fs::read_link(home.join(".tmp/bundled-marketplaces")).unwrap(),
            src.join(".tmp/bundled-marketplaces")
        );
        assert!(!home.join(".tmp/git-temp-123").exists(), "unrelated .tmp entries stay out");
        for isolated in ["sessions", "state_5.sqlite", "thread-writer-locks", "hooks.json"] {
            assert!(!home.join(isolated).exists(), "{isolated} must stay isolated");
        }

        // Without `[marketplaces.openai-bundled]` in config.toml, args() stays
        // empty so we never fabricate a partial table missing `source_type`.
        assert!(args(&agent("codex"), &home).is_empty());

        // Once config.toml declares the bundled marketplace, launch args
        // override its source path into the isolated home.
        std::fs::write(
            src.join("config.toml"),
            "model = \"x\"\n\n[marketplaces.openai-bundled]\nsource_type = \"local\"\nsource = \"/old/path\"\n",
        )
        .unwrap();
        let codex_args = args(&agent("codex"), &home);
        let expected_source = serde_json::to_string(&home.join(".tmp/bundled-marketplaces/openai-bundled").display().to_string()).unwrap();
        assert_eq!(codex_args, vec!["-c".to_string(), format!("marketplaces.openai-bundled.source={expected_source}")]);

        // Deleting a source entry cleans up its dangling link on the next run.
        std::fs::remove_file(src.join("AGENTS.md")).unwrap();
        std::fs::remove_dir_all(src.join(".tmp/bundled-marketplaces")).unwrap();
        prepare_codex_home(&src, &home).unwrap();
        assert!(std::fs::symlink_metadata(home.join("AGENTS.md")).is_err(), "dangling file symlink cleaned up");
        assert!(std::fs::symlink_metadata(home.join(".tmp/bundled-marketplaces")).is_err(), "dangling bundled symlink cleaned up");

        // Same-path call is a safe no-op.
        prepare_codex_home(&src, &src).unwrap();
        assert!(std::fs::read_link(src.join("auth.json")).is_err());

        std::fs::remove_dir_all(&src).unwrap();
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn detects_codex_bundled_marketplace_in_config_toml() {
        assert!(has_codex_bundled_marketplace("[marketplaces.openai-bundled]\nsource_type = \"local\"\n"));
        assert!(has_codex_bundled_marketplace("[marketplaces.\"openai-bundled\"] # bundled\nsource_type = \"local\"\n"));
        assert!(has_codex_bundled_marketplace("[marketplaces]\n\"openai-bundled\" = { source_type = \"local\" }\n"));
        assert!(has_codex_bundled_marketplace("marketplaces.openai-bundled.source_type = \"local\"\n"));
        assert!(!has_codex_bundled_marketplace(""));
        assert!(!has_codex_bundled_marketplace("# [marketplaces.openai-bundled]\n"));
        assert!(!has_codex_bundled_marketplace("[plugins.\"browser@openai-bundled\"]\nenabled = true\n"));
        assert!(!has_codex_bundled_marketplace("[other]\nopenai-bundled = true\n"));
    }

    #[cfg(unix)]
    #[test]
    fn codex_home_migrates_default_seeded_plugins_and_skills_but_keeps_custom_dirs() {
        let (src, home) = (dir("codex-mig-src"), dir("codex-mig-home"));
        std::fs::write(src.join("auth.json"), "{}").unwrap();
        std::fs::create_dir_all(src.join("plugins/cache/openai-bundled/browser")).unwrap();
        std::fs::create_dir_all(src.join("skills/my-skill")).unwrap();
        std::fs::create_dir_all(src.join("rules")).unwrap();
        std::fs::create_dir_all(src.join("browser")).unwrap();
        std::fs::create_dir_all(src.join("computer-use")).unwrap();

        // Pre-existing Codex-seeded default / empty directories from before this fix.
        std::fs::create_dir_all(home.join("skills/.system")).unwrap();
        std::fs::create_dir_all(home.join("plugins/.remote-plugin-install-staging")).unwrap();
        std::fs::create_dir_all(home.join("plugins/cache/openai-curated-remote")).unwrap();
        std::fs::create_dir_all(home.join("browser")).unwrap();
        std::fs::create_dir_all(home.join("computer-use")).unwrap();
        // A real directory with user-added content is never clobbered.
        std::fs::create_dir_all(home.join("rules/my-local-rule")).unwrap();

        prepare_codex_home(&src, &home).unwrap();

        assert_eq!(std::fs::read_link(home.join("skills")).unwrap(), src.join("skills"));
        assert_eq!(std::fs::read_link(home.join("plugins")).unwrap(), src.join("plugins"));
        assert_eq!(std::fs::read_link(home.join("browser")).unwrap(), src.join("browser"));
        assert_eq!(std::fs::read_link(home.join("computer-use")).unwrap(), src.join("computer-use"));
        assert!(std::fs::read_link(home.join("rules")).is_err(), "custom directory preserved");
        assert!(home.join("rules/my-local-rule").is_dir());

        // Without bundled-marketplaces, args() returns empty.
        assert!(args(&agent("codex"), &home).is_empty());

        std::fs::remove_dir_all(&src).unwrap();
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn claude_keeps_the_persons_keychain_item() {
        let home = dir("claude");
        let vars = env(&agent("claude"), &home);
        assert!(vars.contains(&("CLAUDE_CONFIG_DIR".into(), home.display().to_string())));
        assert!(vars.iter().any(|(k, _)| k == "CLAUDE_SECURESTORAGE_CONFIG_DIR"));
        assert!(env(&agent("gemini"), &home).is_empty());
        assert!(home_for(&agent("gemini")).is_none() && home_for(&agent("cursor")).is_none());
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn claude_home_links_user_config_and_keeps_sessions_isolated() {
        let src = dir("claude-src");
        let home = dir("claude-home");
        std::fs::write(src.join("settings.json"), r#"{"theme":"dark"}"#).unwrap();
        std::fs::write(src.join("CLAUDE.md"), "be concise").unwrap();
        std::fs::create_dir_all(src.join("skills/my-skill")).unwrap();
        std::fs::create_dir_all(src.join("plugins/my-plugin")).unwrap();
        std::fs::create_dir_all(src.join("projects/personal")).unwrap();
        std::fs::write(src.join("history.jsonl"), "{}\n").unwrap();

        prepare_claude_home(&src, &home).unwrap();

        for name in ["settings.json", "CLAUDE.md", "skills", "plugins"] {
            assert_eq!(std::fs::read_link(home.join(name)).unwrap(), src.join(name), "{name}");
        }
        // Session data stays isolated and is never linked from the person's home.
        assert!(!home.join("projects").exists());
        assert!(!home.join("history.jsonl").exists());

        // Removing a source entry cleans up its stale symlink on the next prepare.
        std::fs::remove_file(src.join("CLAUDE.md")).unwrap();
        prepare_claude_home(&src, &home).unwrap();
        assert!(std::fs::symlink_metadata(home.join("CLAUDE.md")).is_err());

        std::fs::remove_dir_all(&src).unwrap();
        std::fs::remove_dir_all(&home).unwrap();
    }

    #[test]
    fn resume_finds_native_sessions_in_isolated_homes() {
        let codex_home = dir("resume-codex");
        let rollout_dir = codex_home.join("sessions/2026/12/07");
        std::fs::create_dir_all(&rollout_dir).unwrap();
        let tid = "01a24e8b-860a-7e40-a34b-dfb90231690b";
        std::fs::write(rollout_dir.join(format!("rollout-2026-12-07T11-28-17-{tid}.jsonl")), "{}\n").unwrap();
        assert!(contains_native_session(&agent("codex"), &codex_home, tid));
        assert!(!contains_native_session(&agent("codex"), &codex_home, "01a20000-0000-0000-0000-000000000000"));
        assert!(!contains_native_session(&agent("codex"), &codex_home, "../etc/passwd"));
        assert!(!contains_native_session(&agent("codex"), &codex_home, ""));

        let claude_home = dir("resume-claude");
        let proj = claude_home.join("projects/-Users-me-work");
        std::fs::create_dir_all(&proj).unwrap();
        std::fs::write(proj.join("sess-abc-123.jsonl"), "{}\n").unwrap();
        assert!(contains_native_session(&agent("claude"), &claude_home, "sess-abc-123"));
        assert!(!contains_native_session(&agent("claude"), &claude_home, "sess-other"));

        let opencode_home = dir("resume-opencode");
        std::fs::write(opencode_home.join("opencode.db"), b"SQLite format 3\0...ses_xyz789...").unwrap();
        assert!(contains_native_session(&agent("opencode"), &opencode_home, "ses_xyz789"));
        assert!(!contains_native_session(&agent("opencode"), &opencode_home, "ses_missing"));

        std::fs::remove_dir_all(&codex_home).unwrap();
        std::fs::remove_dir_all(&claude_home).unwrap();
        std::fs::remove_dir_all(&opencode_home).unwrap();
    }
}
