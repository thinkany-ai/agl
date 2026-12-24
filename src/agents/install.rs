//! Discovery beyond the PATH: desktop apps that ship an agent, how the found
//! binary was installed and the commands that install, update or remove it
//! on this platform, and an opt-in check for the newest published version.

use std::cmp::Ordering;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;

use crate::protocol::InstallInfo;
use crate::shellenv;

/// Where the newest version of an agent is published.
#[derive(Clone, Copy)]
enum Latest {
    /// The npm registry, for `Meta::package`.
    Npm,
    /// The tag the `releases/latest` page redirects to (no API rate limit).
    GitHub(&'static str),
    /// A URL whose body is the version.
    Text(&'static str),
    /// A JSON document with a top-level `version`.
    Json(&'static str),
    /// The version directory named in Cursor's install script (read, never run).
    CursorInstaller,
}

#[derive(Default)]
struct Meta {
    /// macOS desktop apps that ship the agent.
    apps: &'static [&'static str],
    /// npm package of the CLI.
    package: Option<&'static str>,
    guide: Option<&'static str>,
    /// Official install script; it also replaces a standalone install.
    installer: Option<&'static str>,
    /// The same for Windows, as a PowerShell command.
    installer_windows: Option<&'static str>,
    /// WinGet package id.
    winget: Option<&'static str>,
    /// Subcommand that updates a standalone install in place.
    self_update: Option<&'static str>,
    latest: Option<Latest>,
}

fn meta(id: &str) -> Meta {
    use Latest::*;
    match id {
        "claude" => Meta {
            apps: &["Claude.app"],
            package: Some("@anthropic-ai/claude-code"),
            guide: Some("https://code.claude.com/docs/en/setup"),
            installer: Some("curl -fsSL https://claude.ai/install.sh | bash"),
            winget: Some("Anthropic.ClaudeCode"),
            latest: Some(Npm),
            ..Meta::default()
        },
        "codex" => Meta {
            apps: &["Codex.app", "ChatGPT.app"],
            package: Some("@openai/codex"),
            guide: Some("https://github.com/openai/codex"),
            installer_windows: Some("Invoke-RestMethod https://chatgpt.com/codex/install.ps1 | Invoke-Expression"),
            latest: Some(Npm),
            ..Meta::default()
        },
        "gemini" => Meta {
            package: Some("@google/gemini-cli"),
            guide: Some("https://geminicli.com/docs/get-started/installation/"),
            latest: Some(Npm),
            ..Meta::default()
        },
        "antigravity" => Meta {
            apps: &["Antigravity.app"],
            guide: Some("https://antigravity.google/"),
            // `agy update`; agl knows no published version to compare.
            self_update: Some("update"),
            ..Meta::default()
        },
        "kiro" => Meta {
            guide: Some("https://kiro.dev/docs/cli/installation/"),
            installer: Some("curl -fsSL https://cli.kiro.dev/install | bash"),
            self_update: Some("update"),
            // The manifest the install script reads.
            latest: Some(Json("https://prod.download.cli.kiro.dev/stable/latest/manifest.json")),
            ..Meta::default()
        },
        "trae" => Meta {
            // TRAE CLI (docs.trae.cn; trae.cn serves the scripts). Re-running
            // the installer is how it updates; it publishes no version agl
            // can read.
            guide: Some("https://docs.trae.cn/cli_get-started-with-trae-cli"),
            installer: Some(r#"sh -c "$(curl -fsSL https://trae.cn/trae-cli/install.sh)""#),
            installer_windows: Some("Invoke-RestMethod https://trae.cn/trae-cli/install.ps1 | Invoke-Expression"),
            ..Meta::default()
        },
        "opencode" => Meta {
            apps: &["OpenCode.app"],
            package: Some("opencode-ai"),
            guide: Some("https://opencode.ai/docs/"),
            self_update: Some("upgrade"),
            latest: Some(Npm),
            ..Meta::default()
        },
        "kimi" => Meta {
            apps: &["Kimi.app"],
            guide: Some("https://github.com/MoonshotAI/kimi-cli"),
            installer: Some("curl -fsSL https://code.kimi.com/kimi-code/install.sh | bash"),
            // Kimi Code publishes no version agl can read (PyPI `kimi-cli` is
            // the older CLI).
            self_update: Some("upgrade"),
            ..Meta::default()
        },
        "grok" => Meta {
            apps: &["Grok Bot.app"],
            guide: Some("https://github.com/xai-org/grok-build"),
            installer: Some("curl -fsSL https://x.ai/cli/install.sh | bash"),
            latest: Some(Text("https://x.ai/cli/stable")),
            ..Meta::default()
        },
        "droid" => Meta {
            guide: Some("https://docs.factory.ai/cli/getting-started/quickstart"),
            installer: Some("curl -fsSL https://app.factory.ai/cli | sh"),
            ..Meta::default()
        },
        "openclaw" => Meta {
            apps: &["OpenClaw.app"],
            package: Some("openclaw"),
            guide: Some("https://docs.openclaw.ai/install"),
            self_update: Some("update"),
            latest: Some(Npm),
            ..Meta::default()
        },
        "hermes" => Meta {
            apps: &["Hermes.app"],
            guide: Some("https://hermes-agent.nousresearch.com/docs/getting-started/quickstart"),
            installer: Some("curl -fsSL https://hermes-agent.nousresearch.com/install.sh | bash"),
            self_update: Some("update"),
            latest: Some(GitHub("NousResearch/hermes-agent")),
            ..Meta::default()
        },
        "omp" => Meta {
            package: Some("@oh-my-pi/pi-coding-agent"),
            installer: Some("curl -fsSL https://omp.sh/install | sh"),
            latest: Some(Npm),
            ..Meta::default()
        },
        "cursor" => Meta {
            apps: &["Cursor.app"],
            guide: Some("https://docs.cursor.com/en/cli/installation"),
            installer: Some("curl -fsSL https://cursor.com/install | bash"),
            self_update: Some("update"),
            latest: Some(CursorInstaller),
            ..Meta::default()
        },
        "pi" => Meta {
            package: Some("@earendil-works/pi-coding-agent"),
            latest: Some(Npm),
            ..Meta::default()
        },
        _ => Meta::default(),
    }
}

/// The first installed desktop app that ships this agent (macOS).
pub fn desktop_app(id: &str) -> Option<PathBuf> {
    desktop_app_in(id, &app_roots())
}

fn app_roots() -> Vec<PathBuf> {
    if !cfg!(target_os = "macos") {
        return Vec::new();
    }
    let home = dirs::home_dir().unwrap_or_default();
    vec![PathBuf::from("/Applications"), PathBuf::from("/System/Applications"), home.join("Applications")]
}

fn desktop_app_in(id: &str, roots: &[PathBuf]) -> Option<PathBuf> {
    let apps = meta(id).apps;
    roots.iter().flat_map(|r| apps.iter().map(move |a| r.join(a))).find(|p| p.exists())
}

/// How to install a missing agent, or how the found binary was installed and
/// how to update or remove it. `None` when agl knows nothing about the agent.
pub fn install_info(id: &str, path: Option<&Path>) -> Option<InstallInfo> {
    let resolved = path.map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()));
    let info = plan(id, path, resolved.as_deref(), cfg!(windows));
    (info != InstallInfo::default()).then_some(info)
}

/// A literal argument: for a POSIX shell, or for PowerShell on Windows.
fn quote(s: &str, windows: bool) -> String {
    if windows {
        format!("'{}'", s.replace('\'', "''"))
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// A quoted executable as the start of a command (PowerShell calls a quoted
/// path with `&`).
fn invoke(bin: &str, windows: bool) -> String {
    let call = if windows { "& " } else { "" };
    format!("{call}{}", quote(bin, windows))
}

/// The command for a missing agent on this platform.
fn install_command(m: &Meta, windows: bool) -> Option<String> {
    if windows {
        // The bash installers do not run here, and PowerShell may refuse
        // `npm.ps1`, so npm is called as `npm.cmd`.
        return m
            .installer_windows
            .map(Into::into)
            .or_else(|| m.winget.map(|id| format!("winget install --exact --id {id}")))
            .or_else(|| m.package.map(|p| format!("npm.cmd install -g {p}@latest")));
    }
    m.installer.map(Into::into).or_else(|| m.package.map(|p| format!("npm install -g {p}@latest")))
}

/// `path` is the binary as found on the PATH, `resolved` its real location.
/// The commands are for a POSIX shell, or for PowerShell with `windows`.
fn plan(id: &str, path: Option<&Path>, resolved: Option<&Path>, windows: bool) -> InstallInfo {
    let m = meta(id);
    let mut info = InstallInfo { guide: m.guide.map(Into::into), ..InstallInfo::default() };
    let (Some(path), Some(resolved)) = (path, resolved) else {
        info.package = m.package.map(Into::into);
        info.install_command = install_command(&m, windows);
        return info;
    };
    let r = resolved.to_string_lossy().replace('\\', "/");
    let source = |info: &mut InstallInfo, s: &str, update: Option<String>, uninstall: Option<String>| {
        info.source = Some(s.into());
        info.update_command = update;
        info.uninstall_command = uninstall;
    };
    // The Codex engine inside a desktop app is updated with the app.
    if r.contains(".app/Contents/") {
        source(&mut info, "app-bundle", None, None);
        return info;
    }
    for cellar in ["/Cellar/", "/Caskroom/"] {
        if let Some(at) = r.find(cellar) {
            let formula = r[at + cellar.len()..].split('/').next().unwrap_or_default();
            let brew = quote(&format!("{}/bin/brew", &r[..at]), windows);
            let cask = if cellar == "/Caskroom/" { " --cask" } else { "" };
            source(&mut info, "brew", Some(format!("{brew} upgrade{cask} {formula}")), Some(format!("{brew} uninstall{cask} {formula}")));
            return info;
        }
    }
    // WinGet links a portable package's executable from its package
    // directory, `<id>_<source>`.
    if let Some(at) = r.find("/WinGet/Packages/") {
        let dir = r[at + "/WinGet/Packages/".len()..].split('/').next().unwrap_or_default();
        let pkg = dir.split("_Microsoft.Winget.Source").next().unwrap_or(dir);
        let safe = !pkg.is_empty() && pkg.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | '+'));
        if safe {
            source(
                &mut info,
                "winget",
                Some(format!("winget upgrade --exact --id {pkg}")),
                Some(format!("winget uninstall --exact --id {pkg}")),
            );
            return info;
        }
    }
    // A global npm install: the binary is a link into the package, or (on
    // Windows) a shim next to the prefix's `node_modules`.
    let linked = |pkg: &&str| r.contains(&format!("/node_modules/{pkg}/"));
    let shimmed = |pkg: &&str| path.parent().is_some_and(|dir| dir.join("node_modules").join(pkg).is_dir());
    if let Some(pkg) = m.package.filter(|p| linked(p) || shimmed(p)) {
        info.package = Some(pkg.into());
        if r.contains("/.bun/") {
            source(&mut info, "bun", Some(format!("bun install -g {pkg}@latest")), Some(format!("bun remove -g {pkg}")));
        } else {
            // A custom global prefix often holds the CLI links but no npm:
            // target that prefix rather than npm's current default.
            let bin_dir = path.parent().unwrap_or(path);
            let prefix = if shimmed(&pkg) { bin_dir } else { bin_dir.parent().unwrap_or(bin_dir) };
            info.prefix = Some(prefix.display().to_string());
            let npm = if windows { "npm.cmd" } else { "npm" };
            let at = quote(&prefix.to_string_lossy(), windows);
            source(
                &mut info,
                "npm",
                Some(format!("{npm} install --global --prefix {at} {pkg}@latest")),
                Some(format!("{npm} uninstall --global --prefix {at} {pkg}")),
            );
        }
        return info;
    }
    let bin = invoke(&path.to_string_lossy(), windows);
    let p = path.to_string_lossy().replace('\\', "/");
    if id == "claude" && (r.contains("/.local/share/claude/versions/") || p.ends_with("/.local/bin/claude.exe")) {
        // Claude Code's documented removal of a native install.
        let this = quote(&path.to_string_lossy(), windows);
        let uninstall = if windows {
            format!("Remove-Item -Force {this}; Remove-Item -Recurse -Force \"$env:USERPROFILE\\.local\\share\\claude\"")
        } else {
            format!("rm -f {this} && rm -rf \"$HOME/.local/share/claude\"")
        };
        source(&mut info, "native", Some(format!("{bin} update")), Some(uninstall));
    } else if let Some(sub) = m.self_update {
        source(&mut info, "native", Some(format!("{bin} {sub}")), None);
    } else {
        let installer = if windows { m.installer_windows } else { m.installer };
        source(&mut info, "unknown", installer.map(Into::into), None);
    }
    info
}

/// The newest published version of an agent, if agl knows where to look.
pub async fn latest_version(id: &str) -> Option<String> {
    let m = meta(id);
    let url = match m.latest? {
        Latest::Npm => format!("https://registry.npmjs.org/{}/latest", m.package?.replace('/', "%2F")),
        Latest::GitHub(repo) => {
            let sink = if cfg!(windows) { "NUL" } else { "/dev/null" };
            let to = fetch(&["-o", sink, "-w", "%{redirect_url}"], &format!("https://github.com/{repo}/releases/latest")).await?;
            return to.rsplit_once("/releases/tag/").map(|(_, t)| t.trim().to_string()).filter(|t| !t.is_empty() && t.len() <= 80);
        }
        Latest::Text(url) | Latest::Json(url) => url.into(),
        Latest::CursorInstaller => "https://cursor.com/install".into(),
    };
    let body = fetch(&[], &url).await?;
    let v = match m.latest? {
        Latest::Text(_) => Some(body.trim().to_string()),
        Latest::CursorInstaller => cursor_installer_version(&body),
        _ => serde_json::from_str::<Value>(&body).ok()?["version"].as_str().map(Into::into),
    };
    v.filter(|s| !s.is_empty() && s.len() <= 80 && !s.contains(char::is_whitespace))
}

/// curl honours the proxy variables imported from the login shell.
async fn fetch(extra: &[&str], url: &str) -> Option<String> {
    let curl = shellenv::which("curl")?;
    let ua = concat!("agl/", env!("CARGO_PKG_VERSION"));
    let mut args = vec!["-fsS", "--max-time", "5", "-A", ua];
    args.extend_from_slice(extra);
    if extra.is_empty() {
        args.push("-L");
    }
    args.push(url);
    super::run_capture(&curl, &args, Duration::from_secs(7)).await
}

fn cursor_installer_version(script: &str) -> Option<String> {
    let at = script.find("FINAL_DIR=\"")? + "FINAL_DIR=\"".len();
    let dir = &script[at..at + script[at..].find(['"', '\n'])?];
    let v = &dir[dir.find("/versions/")? + "/versions/".len()..];
    Some(v.split('/').next()?.to_string()).filter(|v| !v.is_empty())
}

/// `available`, `current` or `unknown` for an installed version against the
/// newest one. Unparseable versions are never reported as current.
pub fn update_status(id: &str, current: Option<&str>, latest: Option<&str>) -> &'static str {
    let (Some(a), Some(b)) = (current.and_then(parse_version), latest.and_then(parse_version)) else { return "unknown" };
    let ord = compare(&a, &b);
    // Cursor versions are a date plus a commit hash: builds of the same day
    // have no order.
    if id == "cursor" && ord != Ordering::Equal && a.0 == b.0 {
        return "unknown";
    }
    if ord == Ordering::Less {
        "available"
    } else {
        "current"
    }
}

/// Numeric components (2 to 4) and the SemVer prerelease of the first version
/// in a string such as `codex-cli 0.164.0` or `v0.21.4`. Build metadata is
/// ignored.
fn parse_version(s: &str) -> Option<(Vec<u64>, Option<String>)> {
    let b = s.as_bytes();
    let word = |c: u8| c.is_ascii_alphanumeric();
    for start in 0..b.len() {
        if start > 0 && word(b[start - 1]) {
            continue;
        }
        let mut i = start + usize::from(b[start] == b'v');
        let mut nums = Vec::new();
        while nums.len() < 4 {
            let d = b[i.min(b.len())..].iter().take_while(|c| c.is_ascii_digit()).count();
            if d == 0 {
                break;
            }
            nums.push(s[i..i + d].parse().ok()?);
            i += d;
            if nums.len() < 4 && b.get(i) == Some(&b'.') && b.get(i + 1).is_some_and(u8::is_ascii_digit) {
                i += 1;
            } else {
                break;
            }
        }
        if nums.len() < 2 {
            continue;
        }
        let pre = (b.get(i) == Some(&b'-'))
            .then(|| s[i + 1..].chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-').collect::<String>())
            .filter(|p| !p.is_empty());
        return Some((nums, pre));
    }
    None
}

fn compare(a: &(Vec<u64>, Option<String>), b: &(Vec<u64>, Option<String>)) -> Ordering {
    for i in 0..a.0.len().max(b.0.len()) {
        let o = a.0.get(i).unwrap_or(&0).cmp(b.0.get(i).unwrap_or(&0));
        if o != Ordering::Equal {
            return o;
        }
    }
    match (&a.1, &b.1) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(x), Some(y)) => {
            let (x, y): (Vec<&str>, Vec<&str>) = (x.split('.').collect(), y.split('.').collect());
            for i in 0..x.len().max(y.len()) {
                let o = match (x.get(i), y.get(i)) {
                    (None, None) => Ordering::Equal,
                    (None, Some(_)) => Ordering::Less,
                    (Some(_), None) => Ordering::Greater,
                    (Some(p), Some(q)) => match (p.parse::<u64>(), q.parse::<u64>()) {
                        (Ok(m), Ok(n)) => m.cmp(&n),
                        (Ok(_), Err(_)) => Ordering::Less,
                        (Err(_), Ok(_)) => Ordering::Greater,
                        _ => p.cmp(q),
                    },
                };
                if o != Ordering::Equal {
                    return o;
                }
            }
            Ordering::Equal
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> Option<PathBuf> {
        Some(PathBuf::from(s))
    }

    fn plan_at(id: &str, path: &str, resolved: &str) -> InstallInfo {
        plan(id, p(path).as_deref(), p(resolved).as_deref(), false)
    }

    fn plan_windows(id: &str, path: &str, resolved: &str) -> InstallInfo {
        plan(id, p(path).as_deref(), p(resolved).as_deref(), true)
    }

    #[test]
    fn npm_install_under_a_custom_prefix() {
        let i = plan_at(
            "codex",
            "/Users/u/code/node/npm_global/bin/codex",
            "/Users/u/code/node/npm_global/lib/node_modules/@openai/codex/bin/codex.js",
        );
        assert_eq!(i.source.as_deref(), Some("npm"));
        assert_eq!(i.prefix.as_deref(), Some("/Users/u/code/node/npm_global"));
        assert_eq!(
            i.update_command.as_deref(),
            Some("npm install --global --prefix '/Users/u/code/node/npm_global' @openai/codex@latest")
        );
    }

    #[test]
    fn brew_native_self_update_and_app_bundle() {
        let brew = plan_at("gemini", "/opt/homebrew/bin/gemini", "/opt/homebrew/Cellar/gemini-cli/0.61.0/bin/gemini");
        assert_eq!(brew.update_command.as_deref(), Some("'/opt/homebrew/bin/brew' upgrade gemini-cli"));
        let claude = plan_at("claude", "/Users/u/.local/bin/claude", "/Users/u/.local/share/claude/versions/2.1.310");
        assert_eq!(claude.update_command.as_deref(), Some("'/Users/u/.local/bin/claude' update"));
        let cursor = plan_at("cursor", "/Users/u/.local/bin/cursor-agent", "/Users/u/.local/share/cursor-agent/versions/x/cursor-agent");
        assert_eq!(cursor.update_command.as_deref(), Some("'/Users/u/.local/bin/cursor-agent' update"));
        let grok = plan_at("grok", "/Users/u/.grok/bin/grok", "/Users/u/.grok/bin/grok");
        assert_eq!((grok.source.as_deref(), grok.update_command.as_deref()), (Some("unknown"), Some("curl -fsSL https://x.ai/cli/install.sh | bash")));
        let app = plan_at("codex", "/Applications/Codex.app/Contents/Resources/codex", "/Applications/Codex.app/Contents/Resources/codex");
        assert_eq!((app.source.as_deref(), app.update_command), (Some("app-bundle"), None));
    }

    #[test]
    fn missing_agents_get_an_install_command() {
        assert_eq!(plan("claude", None, None, false).install_command.as_deref(), Some("curl -fsSL https://claude.ai/install.sh | bash"));
        assert_eq!(plan("openclaw", None, None, false).install_command.as_deref(), Some("npm install -g openclaw@latest"));
        assert_eq!(
            plan("trae", None, None, false).install_command.as_deref(),
            Some(r#"sh -c "$(curl -fsSL https://trae.cn/trae-cli/install.sh)""#)
        );
        assert_eq!(
            plan("trae", None, None, true).install_command.as_deref(),
            Some("Invoke-RestMethod https://trae.cn/trae-cli/install.ps1 | Invoke-Expression")
        );
        assert_eq!(install_info("goose", None), None);
    }

    #[test]
    fn windows_gets_powershell_commands() {
        let install = |id| plan(id, None, None, true).install_command;
        assert_eq!(install("codex").as_deref(), Some("Invoke-RestMethod https://chatgpt.com/codex/install.ps1 | Invoke-Expression"));
        assert_eq!(install("claude").as_deref(), Some("winget install --exact --id Anthropic.ClaudeCode"));
        assert_eq!(install("gemini").as_deref(), Some("npm.cmd install -g @google/gemini-cli@latest"));
        // Only a bash installer: the guide is all there is.
        let grok = plan("grok", None, None, true);
        assert_eq!((grok.install_command, grok.guide.is_some()), (None, true));

        let winget = plan_windows(
            "claude",
            r"C:\Users\u\AppData\Local\Microsoft\WinGet\Links\claude.exe",
            r"C:\Users\u\AppData\Local\Microsoft\WinGet\Packages\Anthropic.ClaudeCode_Microsoft.Winget.Source_8wekyb3d8bbwe\claude.exe",
        );
        assert_eq!(winget.source.as_deref(), Some("winget"));
        assert_eq!(winget.update_command.as_deref(), Some("winget upgrade --exact --id Anthropic.ClaudeCode"));
        assert_eq!(winget.uninstall_command.as_deref(), Some("winget uninstall --exact --id Anthropic.ClaudeCode"));

        let native = r"C:\Users\o'neil\.local\bin\claude.exe";
        let native = plan_windows("claude", native, native);
        assert_eq!(native.update_command.as_deref(), Some(r"& 'C:\Users\o''neil\.local\bin\claude.exe' update"));
        assert!(native.uninstall_command.unwrap().starts_with(r"Remove-Item -Force 'C:\Users\o''neil\.local\bin\claude.exe'; "));

        let codex = r"C:\Users\u\AppData\Local\Programs\OpenAI\Codex\bin\codex.exe";
        let codex = plan_windows("codex", codex, codex);
        assert_eq!(codex.source.as_deref(), Some("unknown"));
        assert_eq!(codex.update_command, plan("codex", None, None, true).install_command);
        assert_eq!(codex.uninstall_command, None);
    }

    #[test]
    fn an_npm_shim_beside_node_modules_is_an_npm_install() {
        let prefix = std::env::temp_dir().join(format!("agl-npm-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(prefix.join("node_modules/@openai/codex")).unwrap();
        let shim = prefix.join("codex.cmd");
        let i = plan("codex", Some(&shim), Some(&shim), true);
        let at = prefix.display().to_string();
        assert_eq!((i.source.as_deref(), i.prefix.as_deref()), (Some("npm"), Some(at.as_str())));
        assert_eq!(i.update_command, Some(format!("npm.cmd install --global --prefix '{at}' @openai/codex@latest")));
        assert_eq!(i.uninstall_command, Some(format!("npm.cmd uninstall --global --prefix '{at}' @openai/codex")));
        std::fs::remove_dir_all(prefix).unwrap();
    }

    #[test]
    fn uninstall_commands_follow_the_install_source() {
        let npm = plan_at("codex", "/Users/u/g/bin/codex", "/Users/u/g/lib/node_modules/@openai/codex/bin/codex.js");
        assert_eq!(npm.uninstall_command.as_deref(), Some("npm uninstall --global --prefix '/Users/u/g' @openai/codex"));
        let bun = plan_at("codex", "/Users/u/.bun/bin/codex", "/Users/u/.bun/install/global/node_modules/@openai/codex/bin/codex.js");
        assert_eq!(bun.uninstall_command.as_deref(), Some("bun remove -g @openai/codex"));
        let brew = plan_at("codex", "/opt/homebrew/bin/codex", "/opt/homebrew/Caskroom/codex/0.164.0/codex");
        assert_eq!(brew.uninstall_command.as_deref(), Some("'/opt/homebrew/bin/brew' uninstall --cask codex"));
        let claude = plan_at("claude", "/Users/u/.local/bin/claude", "/Users/u/.local/share/claude/versions/2.1.310");
        assert_eq!(claude.uninstall_command.as_deref(), Some("rm -f '/Users/u/.local/bin/claude' && rm -rf \"$HOME/.local/share/claude\""));
        // No documented removal: agl offers none rather than guess.
        let cursor = plan_at("cursor", "/Users/u/.local/bin/cursor-agent", "/Users/u/.local/share/cursor-agent/versions/x/cursor-agent");
        assert_eq!(cursor.uninstall_command, None);
        let app = plan_at("codex", "/Applications/Codex.app/Contents/Resources/codex", "/Applications/Codex.app/Contents/Resources/codex");
        assert_eq!(app.uninstall_command, None);
    }

    #[test]
    fn desktop_apps_are_found_in_the_given_roots() {
        let dir = std::env::temp_dir().join(format!("agl-apps-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("Grok Bot.app")).unwrap();
        let roots = [dir.clone()];
        assert_eq!(desktop_app_in("grok", &roots), Some(dir.join("Grok Bot.app")));
        assert_eq!(desktop_app_in("cursor", &roots), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn version_comparison() {
        assert_eq!(update_status("codex", Some("codex-cli 0.163.0"), Some("0.164.0")), "available");
        assert_eq!(update_status("claude", Some("2.1.310 (Claude Code)"), Some("2.1.310")), "current");
        assert_eq!(update_status("hermes", Some("Hermes v0.21.4"), Some("v0.22.0")), "available");
        assert_eq!(update_status("x", Some("1.0.0-beta.2"), Some("1.0.0-beta.11")), "available");
        assert_eq!(update_status("x", Some("1.0.0"), Some("1.0.0-rc.1")), "current");
        assert_eq!(update_status("x", Some("dev build"), Some("1.0.0")), "unknown");
        assert_eq!(update_status("cursor", Some("2026.10.18-ea085cb"), Some("2026.10.18-1f2e3d4")), "unknown");
        assert_eq!(update_status("cursor", Some("2026.10.18-ea085cb"), Some("2026.10.20-1f2e3d4")), "available");
    }

    #[test]
    fn cursor_installer_is_read_not_run() {
        let s = "set -e\nFINAL_DIR=\"$HOME/.local/share/cursor-agent/versions/2026.10.20-1f2e3d4\"\n";
        assert_eq!(cursor_installer_version(s).as_deref(), Some("2026.10.20-1f2e3d4"));
    }
}
