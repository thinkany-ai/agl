//! The environment agents should run with.
//!
//! A daemon started by launchd/systemd (or a GUI app) has a bare PATH and
//! none of the API keys the user exported in their shell profile, so agents
//! would not be found or would run unauthenticated. We ask the user's login
//! shell once (interactive first: `-lc` skips `.zshrc`) and merge its PATH
//! and an allowlist of credential variables into what children get.
//!
//! Windows has no login shell: the PATH comes from the registry (what a new
//! terminal would get), so an install is seen without restarting the daemon.
//!
//! The config's `extra_paths` go in front of all of that. `reload` asks the
//! login shell (or the registry) again, e.g. after an app installed a CLI.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

const MARKER: &str = "__agl_env__";
/// Retry a failed/timed-out login-shell probe after this long instead of
/// pinning the degraded fallback environment for the whole daemon lifetime.
const FAILED_LOGIN_TTL: Duration = Duration::from_secs(30);

/// Windows: start a console program without a window (none flashes up
/// under a GUI app).
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Credential/config variables worth importing from the login shell.
const IMPORT_PREFIXES: &[&str] = &[
    "ANTHROPIC_",
    "CLAUDE_CODE_OAUTH_TOKEN",
    "CLAUDE_CODE_USE_",
    "CLAUDE_CODE_SKIP_",
    "OPENAI_",
    "CODEX_",
    "GEMINI_",
    "GOOGLE_",
    "CLOUD_ML_REGION",
    "VERTEX_",
    "AWS_",
    "AZURE_",
    "DEEPSEEK_",
    "ZHIPU_",
    "MINIMAX_",
    "QWEN_",
    "DASHSCOPE_",
    "VOLC_",
    "ARK_",
    "KIMI_",
    "MOONSHOT_",
    "XAI_",
    "GROK_",
    "OPENROUTER_",
    "CURSOR_",
    "KIRO_",
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "NODE_EXTRA_CA_CERTS",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "REQUESTS_CA_BUNDLE",
    "CURL_CA_BUNDLE",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "all_proxy",
];

struct ShellEnv {
    path: Vec<PathBuf>,
    vars: HashMap<String, String>,
    /// Everything the login shell exports, for `${NAME}` in agent env
    /// (`expand`); unlike `vars`, never given to children wholesale.
    login: HashMap<String, String>,
    /// Whether the login shell was probed successfully (or intentionally skipped).
    /// When false (e.g. a slow profile timed out), `get()` retries after
    /// `FAILED_LOGIN_TTL`.
    login_complete: bool,
    resolved_at: Instant,
}

impl ShellEnv {
    fn is_stale(&self, now: Instant) -> bool {
        !self.login_complete && now.saturating_duration_since(self.resolved_at) >= FAILED_LOGIN_TTL
    }
}

/// The resolved environment; None until first needed or after `reload`.
static ENV: RwLock<Option<Arc<ShellEnv>>> = RwLock::new(None);
/// Serializes resolving, so concurrent first uses ask the shell once.
static RESOLVING: Mutex<()> = Mutex::new(());
/// `extra_paths` from the config, searched before everything else.
static EXTRA_PATHS: RwLock<Vec<PathBuf>> = RwLock::new(Vec::new());

/// A child's stdout, waiting at most 5s: a profile that blocks must not hang
/// the daemon.
fn bounded_output(mut child: std::process::Child) -> Option<Vec<u8>> {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if std::time::Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                let _ = child.kill();
                break;
            }
        }
    }
    child.wait_with_output().ok().map(|out| out.stdout)
}

fn login_shell_env() -> Option<HashMap<String, String>> {
    if cfg!(windows) || std::env::var_os("AGL_NO_LOGIN_SHELL").is_some() {
        return None;
    }
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
    let script = format!("printf '%s\\n' '{MARKER}'; env -0");
    for flag in ["-lic", "-lc"] {
        let Ok(child) = Command::new(&shell)
            .args([flag, &script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            continue;
        };
        let Some(out) = bounded_output(child) else { continue };
        let text = String::from_utf8_lossy(&out);
        let Some(idx) = text.find(MARKER) else { continue };
        let body = &text[idx + MARKER.len()..];
        let vars: HashMap<String, String> = body
            .trim_start_matches('\n')
            .split('\0')
            .filter_map(|kv| kv.split_once('='))
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        if vars.contains_key("PATH") {
            return Some(vars);
        }
    }
    None
}

/// The machine's and the user's PATH as the registry has them now; this
/// process's copy dates from when it started.
#[cfg(windows)]
fn registry_path() -> Vec<PathBuf> {
    use std::os::windows::process::CommandExt;
    if std::env::var_os("AGL_NO_LOGIN_SHELL").is_some() {
        return Vec::new();
    }
    let script = "[Environment]::GetEnvironmentVariable('Path','Machine') + ';' + [Environment]::GetEnvironmentVariable('Path','User')";
    let Ok(child) = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
    else {
        return Vec::new();
    };
    let Some(out) = bounded_output(child) else { return Vec::new() };
    std::env::split_paths(String::from_utf8_lossy(&out).trim()).collect()
}

#[cfg(not(windows))]
fn registry_path() -> Vec<PathBuf> {
    Vec::new()
}

/// Where Windows installers put agent CLIs, whether or not the PATH has
/// them yet.
fn windows_dirs() -> Vec<PathBuf> {
    let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    let mut v = Vec::new();
    v.extend(var("CODEX_INSTALL_DIR"));
    if let Some(local) = var("LOCALAPPDATA") {
        v.push(local.join("Programs").join("OpenAI").join("Codex").join("bin"));
        v.push(local.join("Microsoft").join("WinGet").join("Links"));
    }
    if let Some(roaming) = var("APPDATA") {
        v.push(roaming.join("npm"));
    }
    v
}

fn extra_dirs() -> Vec<PathBuf> {
    let mut v = Vec::new();
    if cfg!(windows) {
        v.extend(windows_dirs());
    }
    if let Some(home) = dirs::home_dir() {
        for d in [
            ".local/bin",
            ".claude/local",
            ".local/share/pnpm",
            ".local/share/mise/shims",
            ".asdf/shims",
            ".volta/bin",
            ".fnm/aliases/default/bin",
            ".npm-global/bin",
            ".bun/bin",
            ".cargo/bin",
            ".opencode/bin",
            ".kimi-code/bin",
            ".grok/bin",
            ".gemini/bin",
        ] {
            v.push(home.join(d));
        }
        // npm prefix from ~/.npmrc without running npm.
        if let Ok(rc) = std::fs::read_to_string(home.join(".npmrc")) {
            for line in rc.lines() {
                if let Some(p) = line.trim().strip_prefix("prefix=") {
                    let p = p.trim().replace("${HOME}", &home.display().to_string());
                    let p = p.strip_prefix("~/").map(|r| home.join(r)).unwrap_or_else(|| PathBuf::from(&p));
                    v.push(p.join("bin"));
                }
            }
        }
        // nvm installs, newest first.
        if let Ok(rd) = std::fs::read_dir(home.join(".nvm/versions/node")) {
            let mut vers: Vec<PathBuf> = rd.filter_map(|e| e.ok().map(|e| e.path().join("bin"))).collect();
            vers.sort();
            vers.reverse();
            v.extend(vers);
        }
    }
    if !cfg!(windows) {
        for d in ["/opt/homebrew/bin", "/usr/local/bin", "/usr/bin", "/bin"] {
            v.push(PathBuf::from(d));
        }
    }
    v
}

fn get() -> Arc<ShellEnv> {
    let now = Instant::now();
    if let Some(env) = ENV.read().unwrap().clone() {
        if !env.is_stale(now) {
            return env;
        }
    }
    let _guard = RESOLVING.lock().unwrap();
    let now = Instant::now();
    if let Some(env) = ENV.read().unwrap().clone() {
        if !env.is_stale(now) {
            return env;
        }
    }
    let env = Arc::new(resolve());
    *ENV.write().unwrap() = Some(env.clone());
    env
}

fn resolve() -> ShellEnv {
    let skip_login = cfg!(windows) || std::env::var_os("AGL_NO_LOGIN_SHELL").is_some();
    let login = if skip_login { None } else { login_shell_env() };
    let login_complete = skip_login || login.is_some();
    let mut path: Vec<PathBuf> = Vec::new();
    let mut push = |p: PathBuf| {
        if !p.as_os_str().is_empty() && !path.contains(&p) {
            path.push(p);
        }
    };
    if let Some(l) = &login {
        for p in std::env::split_paths(l.get("PATH").map(String::as_str).unwrap_or("")) {
            push(p);
        }
    }
    for p in registry_path() {
        push(p);
    }
    if let Some(p) = std::env::var_os("PATH") {
        for p in std::env::split_paths(&p) {
            push(p);
        }
    }
    for p in extra_dirs() {
        push(p);
    }
    let mut vars = HashMap::new();
    let login = login.unwrap_or_default();
    for (k, v) in &login {
        if IMPORT_PREFIXES.iter().any(|p| k.starts_with(p)) && std::env::var_os(k).is_none() {
            vars.insert(k.clone(), v.clone());
        }
    }
    ShellEnv { path, vars, login, login_complete, resolved_at: Instant::now() }
}

/// Resolve the login-shell environment now (it takes up to a few seconds).
pub fn warm_up() {
    let _ = get();
}

/// Ask the login shell again (blocking, up to a few seconds), so a CLI
/// installed since the daemon started is found. Callers keep the old
/// environment until the new one is ready.
pub fn reload() {
    let _guard = RESOLVING.lock().unwrap();
    let env = Arc::new(resolve());
    *ENV.write().unwrap() = Some(env);
}

/// Set the config's `extra_paths`: directories searched for agents (and put
/// on their PATH) before anything else. `~/` is expanded; relative and empty
/// entries are ignored.
pub fn set_extra_paths(paths: &[String]) {
    let home = dirs::home_dir();
    let dirs: Vec<PathBuf> = paths
        .iter()
        .map(|p| p.trim())
        .filter_map(|p| match (p.strip_prefix("~/"), &home) {
            (Some(rest), Some(h)) => Some(h.join(rest)),
            _ if p == "~" => home.clone(),
            _ => Some(PathBuf::from(p)),
        })
        .filter(|p| p.is_absolute())
        .collect();
    *EXTRA_PATHS.write().unwrap() = dirs;
}

/// The directories searched, in order: `extra_paths`, the login shell's PATH,
/// this process's PATH, then common install directories.
pub fn path_entries() -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    for p in EXTRA_PATHS.read().unwrap().iter().chain(get().path.iter()) {
        if !out.contains(p) {
            out.push(p.clone());
        }
    }
    out
}

/// PATH to give children.
pub fn path_var() -> std::ffi::OsString {
    std::env::join_paths(path_entries()).unwrap_or_default()
}

/// Apply the agent environment to a command.
///
/// On Windows it also starts without a console window: a GUI host (CodeAny)
/// has no console, so each console program it starts (an agent, a `.cmd`
/// shim, `--version`) would open its own. The agent's own children share
/// the hidden console, so they stay out of sight too.
pub fn apply(cmd: &mut tokio::process::Command) {
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd.env("PATH", path_var());
    for (k, v) in &get().vars {
        cmd.env(k, v);
    }
}

/// Whether a variable is visible to agents (process env or imported).
pub fn has_var(key: &str) -> bool {
    std::env::var_os(key).is_some() || get().vars.contains_key(key)
}

/// A variable from the process environment, else from the login shell.
pub fn var(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty()).or_else(|| get().vars.get(key).cloned().filter(|v| !v.is_empty()))
}

/// A variable as the user's shell has it: this process's environment, else
/// what the login shell exports (any name, not only the imported ones).
pub fn shell_var(key: &str) -> Option<String> {
    std::env::var(key).ok().or_else(|| get().login.get(key).cloned())
}

/// `value` with each `${NAME}` replaced by `shell_var(NAME)`, or nothing
/// when it is unset; `$${` stays a literal `${`. Lets an agent's configured
/// environment name a variable from the user's shell instead of copying it.
pub fn expand(value: &str) -> String {
    expand_with(value, shell_var)
}

fn expand_with(value: &str, lookup: impl Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(ix) = rest.find('$') {
        out.push_str(&rest[..ix]);
        let after = &rest[ix + 1..];
        if let Some(tail) = after.strip_prefix("${") {
            out.push_str("${");
            rest = tail;
            continue;
        }
        let name_end = after.strip_prefix('{').and_then(|inner| {
            let end = inner.find('}')?;
            let name = &inner[..end];
            let valid = name.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
                && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
            valid.then_some((name, end))
        });
        match name_end {
            Some((name, end)) => {
                out.push_str(&lookup(name).unwrap_or_default());
                rest = &after[end + 2..];
            }
            None => {
                out.push('$');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// Find an executable on the agent PATH. Skips scripts whose interpreter is
/// missing (broken pipx/uv shims), which would otherwise fail confusingly.
/// On Windows a name without an extension is looked up as `.exe`, `.cmd`,
/// then `.bat`.
pub fn which(name: &str) -> Option<PathBuf> {
    which_in(name, &path_entries(), cfg!(windows))
}

fn which_in(name: &str, dirs: &[PathBuf], windows: bool) -> Option<PathBuf> {
    let given = Path::new(name);
    let direct = given.is_absolute() || name.contains('/') || (windows && name.contains('\\'));
    // npm also writes an extensionless `sh` shim beside `<name>.cmd`, which
    // Windows cannot start: there a bare name never matches as it is.
    let candidates = |p: PathBuf| -> Vec<PathBuf> {
        if windows && p.extension().is_none() {
            ["exe", "cmd", "bat"].iter().map(|ext| p.with_extension(ext)).collect()
        } else {
            vec![p]
        }
    };
    if direct {
        return candidates(given.to_path_buf()).into_iter().find(|p| runnable(p));
    }
    dirs.iter().flat_map(|d| candidates(d.join(name))).find(|p| runnable(p))
}

fn runnable(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::io::Read;
        use std::os::unix::fs::PermissionsExt;
        let Ok(meta) = p.metadata() else { return false };
        if !meta.is_file() || meta.permissions().mode() & 0o111 == 0 {
            return false;
        }
        let mut head = [0u8; 256];
        let n = std::fs::File::open(p).and_then(|mut f| f.read(&mut head)).unwrap_or(0);
        if n > 2 && &head[..2] == b"#!" {
            let line = String::from_utf8_lossy(&head[2..n]);
            let line = line.lines().next().unwrap_or("").trim();
            if let Some(interp) = line.split_whitespace().next() {
                if interp.starts_with('/') && !Path::new(interp).exists() {
                    return false;
                }
            }
        }
        true
    }
    #[cfg(not(unix))]
    {
        p.is_file()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_shell_variables() {
        let lookup = |k: &str| match k {
            "TOKEN" => Some("abc".to_string()),
            "HOST" => Some("example.com".to_string()),
            _ => None,
        };
        assert_eq!(expand_with("${TOKEN}", lookup), "abc");
        assert_eq!(expand_with("https://${HOST}/v1", lookup), "https://example.com/v1");
        assert_eq!(expand_with("${MISSING}", lookup), "");
        assert_eq!(expand_with("$${TOKEN} $5 ${1BAD} ${", lookup), "${TOKEN} $5 ${1BAD} ${");
    }

    #[cfg(unix)]
    #[test]
    fn windows_lookup_tries_executable_extensions() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("agl-which-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        for name in ["codex", "codex.cmd", "claude.exe"] {
            std::fs::write(dir.join(name), "").unwrap();
            std::fs::set_permissions(dir.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let dirs = [dir.clone()];
        // The extensionless npm shim is skipped for the one Windows can run.
        assert_eq!(which_in("codex", &dirs, true), Some(dir.join("codex.cmd")));
        assert_eq!(which_in("claude", &dirs, true), Some(dir.join("claude.exe")));
        assert_eq!(which_in("codex.cmd", &dirs, true), Some(dir.join("codex.cmd")));
        assert_eq!(which_in(&dir.join("claude").to_string_lossy(), &[], true), Some(dir.join("claude.exe")));
        assert_eq!(which_in("codex", &dirs, false), Some(dir.join("codex")));
        assert_eq!(which_in("claude", &dirs, false), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn extra_paths_are_searched_first_and_survive_a_reload() {
        use std::os::unix::fs::PermissionsExt;
        std::env::set_var("AGL_NO_LOGIN_SHELL", "1");
        let dir = std::env::temp_dir().join(format!("agl-extra-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let bin = dir.join("agl-extra-probe");
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(which("agl-extra-probe"), None);

        set_extra_paths(&[dir.display().to_string(), "relative/bin".into(), " ".into()]);
        assert_eq!(path_entries()[0], dir);
        assert!(!path_entries().iter().any(|p| p.ends_with("relative/bin")), "relative entries are ignored");
        assert_eq!(which("agl-extra-probe"), Some(bin.clone()));
        assert!(path_var().to_string_lossy().starts_with(&dir.display().to_string()));
        reload();
        assert_eq!(which("agl-extra-probe"), Some(bin), "a reload keeps extra_paths");

        set_extra_paths(&["~/agl-extra-home".into()]);
        assert_eq!(path_entries()[0], dirs::home_dir().unwrap().join("agl-extra-home"));
        set_extra_paths(&[]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn import_prefixes_cover_cloud_providers_and_ca_bundles() {
        for key in [
            "AWS_PROFILE",
            "AWS_BEARER_TOKEN_BEDROCK",
            "AZURE_OPENAI_API_KEY",
            "VERTEX_PROJECT",
            "CLOUD_ML_REGION",
            "DEEPSEEK_API_KEY",
            "GITHUB_TOKEN",
            "NODE_EXTRA_CA_CERTS",
            "SSL_CERT_FILE",
            "REQUESTS_CA_BUNDLE",
        ] {
            assert!(
                IMPORT_PREFIXES.iter().any(|p| key.starts_with(p)),
                "{key} should be imported from the login shell"
            );
        }
    }

    #[test]
    fn failed_login_shell_cache_expires_after_ttl() {
        let t0 = Instant::now();
        let failed = ShellEnv {
            path: vec![],
            vars: HashMap::new(),
            login: HashMap::new(),
            login_complete: false,
            resolved_at: t0,
        };
        assert!(!failed.is_stale(t0));
        assert!(failed.is_stale(t0 + FAILED_LOGIN_TTL));

        let ok = ShellEnv { login_complete: true, ..failed };
        assert!(!ok.is_stale(t0 + FAILED_LOGIN_TTL + Duration::from_secs(3600)));
    }
}
