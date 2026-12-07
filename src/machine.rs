//! Direct access to the machine, beside the agents: read and write a file,
//! run a command. For products that keep their own files next to the
//! agents' work (attachments in, artifacts out) or run their own tools there.
//!
//! Local clients may do all of it. A hub only as far as its link's access
//! allows (see `allowed`). Through `tools.call`, a hub that opts in may
//! also hold a call for the person's approval (see approvals.rs).

use std::path::PathBuf;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::config::Config;
use crate::session::Origin;

pub mod approvals;
pub mod computer;
mod download;
mod executions;
mod images;
pub mod provider;
mod tools;
pub use executions::Executions;
pub use provider::{register_provider, CallContext, ToolDef, ToolProvider};
pub use tools::names as tool_names;

/// Built-in tools, independent of installed coding agents or model credentials.
#[derive(Default)]
pub struct Runtime {
    pub executions: Executions,
    pub approvals: approvals::Approvals,
    pub computer: computer::Computer,
    /// The last image sent per session and place, for host-registered tools.
    provider_shots: images::Shots,
    files: tokio::sync::Mutex<()>,
}

impl Runtime {
    pub async fn dispatch(&self, cfg: &Config, origin: &Origin, method: &str, params: Value) -> Result<Value> {
        if method == "tools.list" {
            return Ok(tools::list(cfg, origin, &params));
        }
        if method == "tools.call" {
            return tools::call(self, cfg, origin, params).await;
        }
        if method == "tools.approve" {
            return tools::approve(self, cfg, origin, params).await;
        }
        match method {
            "computer.permissions" => return self.computer.permissions(cfg, origin, &params).await,
            "computer.resolve" => return self.computer.resolve(cfg, origin, &params).await,
            "computer.stop" => return Ok(self.computer.stop(origin, &params)),
            "computer.reset" => return Ok(self.computer.reset(origin, &params)),
            _ => {}
        }
        allowed(cfg, origin, method)?;
        match method {
            "exec" => self.executions.exec(params, link_app(cfg, origin), origin).await,
            "exec.start" => self.executions.start(params, link_app(cfg, origin), origin),
            "exec.read" => self.executions.read(params, origin).await,
            "exec.cancel" => self.executions.cancel(params, origin),
            "fs.write" | "fs.edit" => {
                // Serialize agl mutations so concurrent exact edits cannot lose updates.
                let _guard = self.files.lock().await;
                dispatch(cfg, origin, method, params).await
            }
            _ => dispatch(cfg, origin, method, params).await,
        }
    }
}

fn link_app(cfg: &Config, origin: &Origin) -> Option<String> {
    match origin {
        Origin::Hub { url, .. } => cfg.hub(url).and_then(|h| h.app_name.clone()),
        Origin::Local => None,
    }
}

/// Largest file `fs.read` / `fs.write` move in one call.
pub const MAX_FILE_BYTES: u64 = 100 * 1024 * 1024;
const EXEC_TIMEOUT_DEFAULT: Duration = Duration::from_secs(10 * 60);
const EXEC_TIMEOUT_MAX: Duration = Duration::from_secs(30 * 60);

/// What a hub may do, by its link's access: any link may read, `edit` and
/// `full` may also write, and only `full` may run a command.
pub(crate) fn allowed(cfg: &Config, origin: &Origin, method: &str) -> Result<()> {
    let Origin::Hub { url, .. } = origin else { return Ok(()) };
    let access = cfg.hub(url).map(|h| h.access.as_str()).unwrap_or("ask");
    let ok = match method {
        "fs.read" | "fs.stat" => true,
        "fs.write" | "fs.edit" => matches!(access, "edit" | "full"),
        _ => access == "full",
    };
    if ok {
        Ok(())
    } else {
        bail!("`{method}` needs a link with more access than `{access}` (agl connect … --access)")
    }
}

/// Whether `daemon.update` from `origin` must wait until no turn runs.
/// Any hub may update agl: it only installs the newest official release,
/// checked against its sha256, never a binary or version the hub picks.
/// Restarting ends running turns, though, so below `full` a hub's update
/// always waits for its own sessions to be idle (`if_idle`).
pub(crate) fn update_only_if_idle(cfg: &Config, origin: &Origin, if_idle: bool) -> bool {
    match origin {
        Origin::Local => if_idle,
        Origin::Hub { url, .. } => if_idle || cfg.hub(url).map(|h| h.access.as_str()).unwrap_or("ask") != "full",
    }
}

/// Whether `path`, symlinks resolved, is in agl's home: its config holds
/// every link's token, and its sessions, history and isolated agent homes
/// hold other hubs' instructions and conversations. A path that does not
/// exist yet is judged by its nearest existing ancestor; one with `..` is
/// refused (to a hub, it is in the home).
fn inside(path: &std::path::Path, home: &std::path::Path) -> bool {
    // `..` through a directory that does not exist cannot be resolved here:
    // refuse it rather than reason about it.
    if path.components().any(|c| c == std::path::Component::ParentDir) {
        return true;
    }
    let Ok(home) = std::fs::canonicalize(home) else {
        return path.starts_with(home);
    };
    let mut existing = path;
    let mut rest = Vec::new();
    let real = loop {
        if let Ok(real) = std::fs::canonicalize(existing) {
            break real;
        }
        match (existing.parent(), existing.file_name()) {
            (Some(parent), Some(name)) => {
                rest.push(name.to_owned());
                existing = parent;
            }
            _ => return false,
        }
    };
    let full = rest.iter().rev().fold(real, |p, n| p.join(n));
    full.starts_with(&home)
}

/// An absolute path, or one under the home directory (`~/…`).
fn resolve(path: &str) -> Result<PathBuf> {
    if path.contains('\0') {
        bail!("invalid path");
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return Ok(dirs::home_dir().context("no home directory")?.join(rest));
    }
    let p = PathBuf::from(path);
    if !p.is_absolute() {
        bail!("path must be absolute or start with ~/: {path}");
    }
    Ok(p)
}

pub(crate) fn check_hub_path(origin: &Origin, path: &std::path::Path, method: &str) -> Result<()> {
    if matches!(origin, Origin::Hub { .. }) && inside(path, &crate::config::home()) {
        bail!("`{method}`: not shared with hubs (agl's own files, or a path with `..`)");
    }
    Ok(())
}

pub async fn dispatch(cfg: &Config, origin: &Origin, method: &str, params: Value) -> Result<Value> {
    allowed(cfg, origin, method)?;
    if matches!(origin, Origin::Hub { .. }) && method.starts_with("fs.") {
        if let Some(path) = params.get("path").and_then(Value::as_str) {
            check_hub_path(origin, &resolve(path)?, method)?;
        }
    }
    match method {
        "fs.read" => read(params).await,
        "fs.stat" => stat(params).await,
        "fs.write" => write(params).await,
        "fs.edit" => edit(params).await,
        "exec" => {
            // A hub's commands are its product's, as its sessions are.
            let link_app = match origin {
                Origin::Hub { url, .. } => cfg.hub(url).and_then(|h| h.app_name.clone()),
                Origin::Local => None,
            };
            exec(params, link_app).await
        }
        other => Err(anyhow!("unknown method `{other}`")),
    }
}

#[derive(Deserialize)]
struct ReadParams {
    path: String,
    /// Absent/base64 preserves the original binary API. UTF-8 reads are paged.
    encoding: Option<String>,
    offset: Option<usize>,
    limit: Option<usize>,
}

async fn read(params: Value) -> Result<Value> {
    let p: ReadParams = serde_json::from_value(params).context("fs.read params")?;
    let path = resolve(&p.path)?;
    let text = match p.encoding.as_deref() {
        None | Some("base64") => false,
        Some("utf8") => true,
        _ => bail!("encoding must be `base64` or `utf8`"),
    };
    if text {
        return read_text(&path, p.offset.unwrap_or(1), p.limit.unwrap_or(2000)).await;
    }
    if p.offset.is_some() || p.limit.is_some() {
        bail!("offset and limit require encoding `utf8`");
    }
    let meta = tokio::fs::metadata(&path).await.with_context(|| format!("read {}", path.display()))?;
    if !meta.is_file() {
        bail!("not a file: {}", path.display());
    }
    if meta.len() > MAX_FILE_BYTES {
        bail!("file is larger than {} MB: {}", MAX_FILE_BYTES / 1024 / 1024, path.display());
    }
    let mut bytes = Vec::new();
    tokio::fs::File::open(&path).await?.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes).await?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        bail!("file is larger than 100 MB");
    }
    Ok(json!({"content_base64": base64::engine::general_purpose::STANDARD.encode(&bytes), "size": bytes.len()}))
}

#[derive(Deserialize)]
struct StatParams {
    path: String,
}

/// Minimal read-only metadata probe for a path (existence, kind, size).
async fn stat(params: Value) -> Result<Value> {
    let p: StatParams = serde_json::from_value(params).context("fs.stat params")?;
    let path = resolve(&p.path)?;
    match tokio::fs::metadata(&path).await {
        Ok(meta) => Ok(json!({
            "exists": true,
            "is_file": meta.is_file(),
            "is_dir": meta.is_dir(),
            "size": meta.len(),
        })),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // A dangling symlink still occupies the path (and would be replaced on write).
            let dangling = tokio::fs::symlink_metadata(&path).await.is_ok();
            Ok(json!({
                "exists": dangling,
                "is_file": false,
                "is_dir": false,
            }))
        }
        Err(e) => Err(e).with_context(|| format!("stat {}", path.display())),
    }
}

#[derive(Deserialize)]
struct WriteDownloadParams {
    path: String,
}

async fn write_download(origin: &Origin, params: Value, spec: &download::FileDownload) -> Result<Value> {
    let p: WriteDownloadParams = serde_json::from_value(params).context("write params")?;
    let path = resolve(&p.path)?;
    check_hub_path(origin, &path, "write")?;
    download::download_to_path(&path, spec).await
}

#[derive(Deserialize)]
struct WriteParams {
    path: String,
    content_base64: Option<String>,
    content: Option<String>,
}

/// Parent directories are created; the file is replaced atomically.
async fn write(params: Value) -> Result<Value> {
    let p: WriteParams = serde_json::from_value(params).context("fs.write params")?;
    let path = resolve(&p.path)?;
    let bytes = match (p.content, p.content_base64) {
        (Some(s), None) => s.into_bytes(),
        (None, Some(s)) => base64::engine::general_purpose::STANDARD.decode(s.as_bytes()).context("content_base64 is not base64")?,
        _ => bail!("provide exactly one of content or content_base64"),
    };
    atomic_write(&path, &bytes).await?;
    Ok(json!({"size": bytes.len()}))
}

async fn atomic_write(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    if bytes.len() as u64 > MAX_FILE_BYTES {
        bail!("file is larger than {} MB", MAX_FILE_BYTES / 1024 / 1024);
    }
    let parent = path.parent().context("path has no parent directory")?;
    tokio::fs::create_dir_all(parent).await.with_context(|| format!("create {}", parent.display()))?;
    let tmp = parent.join(format!(".{}.agl-{}", path.file_name().and_then(|n| n.to_str()).unwrap_or("file"), uuid::Uuid::new_v4().simple()));
    let result = async {
        // Preserve the mode of existing files (scripts and private credentials).
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut f = options.open(&tmp).await?;
        f.write_all(bytes).await?;
        if let Ok(meta) = tokio::fs::metadata(path).await {
            f.set_permissions(meta.permissions()).await?;
        }
        f.flush().await?;
        tokio::fs::rename(&tmp, path).await
    }
    .await;
    if let Err(e) = result {
        let _ = tokio::fs::remove_file(&tmp).await;
        return Err(e).with_context(|| format!("write {}", path.display()));
    }
    Ok(())
}

const TEXT_OUTPUT_MAX: usize = 64 * 1024;

/// Line-oriented text reads never load the whole file or an unbounded line.
async fn read_text(path: &std::path::Path, offset: usize, limit: usize) -> Result<Value> {
    use tokio::io::AsyncBufReadExt;
    if offset == 0 || limit == 0 || limit > 10_000 {
        bail!("offset is 1-based; limit must be 1..10000");
    }
    let meta = tokio::fs::metadata(path).await?;
    if !meta.is_file() {
        bail!("not a file: {}", path.display());
    }
    let file = tokio::fs::File::open(path).await?;
    let mut reader = tokio::io::BufReader::new(file);
    let mut line = 1;
    let mut bytes = Vec::new();
    let mut lines = 0;
    let mut eof = false;
    loop {
        let chunk = reader.fill_buf().await?;
        if chunk.is_empty() {
            eof = true;
            break;
        }
        let end = chunk.iter().position(|b| *b == b'\n').map_or(chunk.len(), |i| i + 1);
        if line >= offset {
            if lines == limit {
                break;
            }
            if bytes.len() + end > TEXT_OUTPUT_MAX {
                if bytes.is_empty() {
                    bail!("line {line} exceeds the 64 KiB text output limit; use exec or a binary read");
                }
                // Never return a partial line: remove this line's earlier chunks.
                let keep = bytes.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
                bytes.truncate(keep);
                if bytes.is_empty() {
                    bail!("line {line} exceeds the 64 KiB text output limit");
                }
                break;
            }
            bytes.extend_from_slice(&chunk[..end]);
        }
        let newline = chunk[end - 1] == b'\n';
        reader.consume(end);
        if newline {
            if line >= offset {
                lines += 1;
            }
            line += 1;
        }
    }
    if eof && !bytes.is_empty() && bytes.last() != Some(&b'\n') {
        lines += 1;
    }
    let content = String::from_utf8(bytes).context("file is not UTF-8; use encoding base64")?;
    Ok(json!({"content": content, "size": meta.len(), "offset": offset, "lines": lines,
        "next_offset": if eof { None } else { Some(offset + lines) }, "truncated": !eof}))
}

#[derive(Deserialize)]
struct EditParams {
    path: String,
    old_text: String,
    new_text: String,
}

async fn edit(params: Value) -> Result<Value> {
    let p: EditParams = serde_json::from_value(params).context("fs.edit params")?;
    if p.old_text.is_empty() {
        bail!("old_text must not be empty");
    }
    // Read and replace the same target, keeping a user-facing symlink intact.
    let path = tokio::fs::canonicalize(resolve(&p.path)?).await?;
    let meta = tokio::fs::metadata(&path).await?;
    if !meta.is_file() {
        bail!("not a file: {}", path.display());
    }
    if meta.len() > MAX_FILE_BYTES {
        bail!("file is larger than 100 MB");
    }
    // Take at most the cap even if another process grows the file.
    let mut bytes = Vec::new();
    tokio::fs::File::open(&path).await?.take(MAX_FILE_BYTES + 1).read_to_end(&mut bytes).await?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        bail!("file is larger than 100 MB");
    }
    let content = String::from_utf8(bytes).context("file is not UTF-8")?;
    let first = content.find(&p.old_text).context("old_text was not found; read the file again")?;
    if content[first + content[first..].chars().next().unwrap().len_utf8()..].contains(&p.old_text) {
        bail!("old_text matches more than once; provide more context");
    }
    let updated = format!("{}{}{}", &content[..first], p.new_text, &content[first + p.old_text.len()..]);
    atomic_write(&path, updated.as_bytes()).await?;
    Ok(json!({"size": updated.len(), "replacements": 1}))
}

#[derive(Deserialize)]
struct ExecParams {
    #[serde(default)]
    argv: Vec<String>,
    command: Option<String>,
    cwd: Option<String>,
    timeout_ms: Option<u64>,
    #[serde(default)]
    env: std::collections::HashMap<String, String>,
    stdin: Option<String>,
    /// The product the command runs for (macOS privacy prompts name it).
    app_name: Option<String>,
}

/// Run `argv` (no shell) with the agents' environment, in its own process
/// group, killed with everything it started on timeout.
fn spawn_exec(params: Value, link_app: Option<String>) -> Result<(tokio::process::Child, Duration, Option<String>)> {
    let mut p: ExecParams = serde_json::from_value(params).context("exec params")?;
    let app_name = match p.app_name.as_deref().or(link_app.as_deref()) {
        Some(n) => crate::app::validate(n)?,
        None => None,
    };
    if let Some(command) = p.command.take() {
        if !p.argv.is_empty() {
            bail!("provide argv or command, not both");
        }
        p.argv = vec!["/bin/sh".into(), "-c".into(), command];
    }
    let Some(program) = p.argv.first() else { bail!("argv is empty") };
    let cwd = match &p.cwd {
        Some(c) => resolve(c)?,
        None => dirs::home_dir().context("no home directory")?,
    };
    let timeout = p.timeout_ms.map(Duration::from_millis).unwrap_or(EXEC_TIMEOUT_DEFAULT).min(EXEC_TIMEOUT_MAX);
    let bin = crate::shellenv::which(program).unwrap_or_else(|| PathBuf::from(program));
    let (launch, pre_args) = crate::app::wrap(&bin, app_name.as_deref());
    let mut cmd = tokio::process::Command::new(launch);
    cmd.args(pre_args);
    crate::shellenv::apply(&mut cmd);
    cmd.args(&p.argv[1..])
        .envs(&p.env)
        .current_dir(&cwd)
        .stdin(if p.stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    cmd.process_group(0);
    let child = cmd.spawn().with_context(|| format!("run {program}"))?;
    Ok((child, timeout, p.stdin))
}

async fn exec(params: Value, link_app: Option<String>) -> Result<Value> {
    Executions::default().exec(params, link_app, &Origin::Local).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::HubLink;

    fn hub_cfg(access: &str) -> (Config, Origin) {
        let mut link = HubLink::new("https://hub.example");
        link.access = access.into();
        let cfg = Config { hubs: vec![link], ..Config::default() };
        (cfg, Origin::Hub { url: "https://hub.example".into(), share_local: true })
    }

    #[test]
    fn hub_access_gates_methods() {
        let (cfg, hub) = hub_cfg("ask");
        assert!(allowed(&cfg, &hub, "fs.read").is_ok());
        assert!(allowed(&cfg, &hub, "fs.stat").is_ok());
        assert!(allowed(&cfg, &hub, "fs.write").is_err());
        assert!(allowed(&cfg, &hub, "exec").is_err());
        let (cfg, hub) = hub_cfg("read_only");
        assert!(allowed(&cfg, &hub, "fs.stat").is_ok());
        let (cfg, hub) = hub_cfg("edit");
        assert!(allowed(&cfg, &hub, "fs.write").is_ok());
        assert!(allowed(&cfg, &hub, "exec").is_err());
        let (cfg, hub) = hub_cfg("full");
        assert!(allowed(&cfg, &hub, "exec").is_ok());
        assert!(allowed(&Config::default(), &Origin::Local, "exec").is_ok());
    }

    #[test]
    fn hub_updates_wait_for_idle_below_full() {
        for access in ["read_only", "ask", "edit"] {
            let (cfg, hub) = hub_cfg(access);
            assert!(update_only_if_idle(&cfg, &hub, false), "{access}");
        }
        let (cfg, hub) = hub_cfg("full");
        assert!(!update_only_if_idle(&cfg, &hub, false));
        assert!(update_only_if_idle(&cfg, &hub, true));
        assert!(!update_only_if_idle(&Config::default(), &Origin::Local, false));
    }

    #[test]
    fn paths_must_be_absolute_or_home() {
        assert!(resolve("relative/file").is_err());
        assert!(resolve("/tmp/x").is_ok());
        assert!(resolve("~/x").unwrap().is_absolute());
    }

    #[test]
    fn hubs_cannot_reach_agl_home() {
        let root = std::env::temp_dir().join(format!("agl-home-guard-{}", uuid::Uuid::new_v4().simple()));
        let dir = &root.as_path();
        let home = dir.join("home");
        let inside_home = |p: &std::path::Path| inside(p, &home);
        std::fs::create_dir_all(dir.join("home/agents")).unwrap();
        std::os::unix::fs::symlink(dir.join("home"), dir.join("link")).unwrap();
        assert!(inside_home(&dir.join("home/config.json")));
        assert!(inside_home(&dir.join("home/agents/claude/new/file")));
        assert!(inside_home(&dir.join("link/config.json")));
        assert!(inside_home(&dir.join("other/../home/config.json")));
        assert!(!inside_home(&dir.join("other/file")));
        assert!(!inside_home(&dir.join("homework")));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    #[allow(clippy::await_holding_lock)] // a test lock; nothing else awaits it
    async fn write_read_and_exec() {
        let _serial = crate::agents::TRACKED_PROCESS_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("agl-machine-{}", uuid::Uuid::new_v4().simple()));
        let file = dir.join("a/b.txt");
        let path = file.to_str().unwrap();
        let data = base64::engine::general_purpose::STANDARD.encode("hello");
        write(json!({"path": path, "content_base64": data})).await.unwrap();
        let r = read(json!({"path": path})).await.unwrap();
        assert_eq!(r["content_base64"], data);
        let r = exec(json!({"argv": ["sh", "-c", "cat b.txt; echo oops >&2; exit 3"], "cwd": dir.join("a").to_str().unwrap()}), None).await.unwrap();
        assert_eq!((r["stdout"].as_str(), r["stderr"].as_str(), r["exit_code"].as_i64()), (Some("hello"), Some("oops\n"), Some(3)));
        let r = exec(json!({"argv": ["sleep", "5"], "timeout_ms": 200}), None).await.unwrap();
        assert_eq!(r["timed_out"], true);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn stat_reports_missing_file_dir_and_dangling_symlink() {
        let dir = std::env::temp_dir().join(format!("agl-stat-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("note.txt");
        std::fs::write(&file, b"hello").unwrap();
        let missing = dir.join("nope.txt");

        let r = stat(json!({"path": missing.to_str().unwrap()})).await.unwrap();
        assert_eq!(r, json!({"exists": false, "is_file": false, "is_dir": false}));

        let r = stat(json!({"path": file.to_str().unwrap()})).await.unwrap();
        assert_eq!(r, json!({"exists": true, "is_file": true, "is_dir": false, "size": 5}));

        let r = stat(json!({"path": dir.to_str().unwrap()})).await.unwrap();
        assert_eq!(r["exists"], true);
        assert_eq!(r["is_file"], false);
        assert_eq!(r["is_dir"], true);

        #[cfg(unix)]
        {
            let link = dir.join("dangling");
            std::os::unix::fs::symlink(dir.join("gone"), &link).unwrap();
            let r = stat(json!({"path": link.to_str().unwrap()})).await.unwrap();
            assert_eq!(r, json!({"exists": true, "is_file": false, "is_dir": false}));
        }

        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn tools_call_write_with_file_download_and_approvals() {
        use axum::{routing::get, Router};
        use tokio::net::TcpListener;

        let payload = b"\x89PNG\r\n\x1a\nfake-image".to_vec();
        let body = payload.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let app = Router::new().route("/pic.png", get(move || async move { body.clone() }));
            axum::serve(listener, app).await.unwrap();
        });

        let rt = Runtime::default();
        let dir = std::env::temp_dir().join(format!("agl-tool-dl-{}", uuid::Uuid::new_v4().simple()));
        let dest = dir.join("pic.png");
        let url = format!("http://{addr}/pic.png");

        // Reject file_download on non-write tool.
        let (cfg, hub) = hub_cfg("full");
        let err = rt
            .dispatch(
                &cfg,
                &hub,
                "tools.call",
                json!({"name": "read", "arguments": {"path": dest.to_str().unwrap()}, "file_download": {"url": url}}),
            )
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("only supported for the write tool"));

        // Reject both content and file_download.
        let err = rt
            .dispatch(
                &cfg,
                &hub,
                "tools.call",
                json!({"name": "write", "arguments": {"path": dest.to_str().unwrap(), "content": "hi"}, "file_download": {"url": url}}),
            )
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("not both"));

        // Hold under `ask` with approvals: true, then approve and verify bytes on disk.
        let (ask_cfg, ask_hub) = hub_cfg("ask");
        let held = rt
            .dispatch(
                &ask_cfg,
                &ask_hub,
                "tools.call",
                json!({
                    "name": "write",
                    "arguments": {"path": dest.to_str().unwrap()},
                    "approvals": true,
                    "session": "s1",
                    "file_download": {"url": url}
                }),
            )
            .await
            .unwrap();
        assert_eq!(held["status"], "approval_required");
        assert!(!dest.exists());
        let approval_id = held["approval_id"].as_str().unwrap();

        let res = rt
            .dispatch(
                &ask_cfg,
                &ask_hub,
                "tools.approve",
                json!({"approval_id": approval_id, "decision": "allow"}),
            )
            .await
            .unwrap();
        assert_eq!(res["size"], payload.len());
        assert_eq!(res["overwritten"], false);
        assert_eq!(std::fs::read(&dest).unwrap(), payload);

        server.abort();
        let _ = std::fs::remove_dir_all(dir);
    }
}
