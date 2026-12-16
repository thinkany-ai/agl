//! macOS computer use: apps and windows, the accessibility tree, window
//! screenshots and input. Runs in the `__computer` helper process, so the
//! privacy grants (Accessibility, Screen Recording) belong to the product's
//! launcher (see app.rs), not to the agl daemon.

#![allow(non_upper_case_globals)]

use std::collections::HashMap;
use std::time::{Duration, Instant};

use anyhow::{anyhow, bail, Context, Result};
use base64::Engine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::ffi::*;
use super::keys;

/// Long edge of a screenshot handed to the model.
const MAX_IMAGE_EDGE: u32 = 1280;
const AX_TIMEOUT_SECS: f32 = 3.0;
/// Nodes visited per tree, included or not.
const MAX_VISITED: usize = 20_000;
const MAX_DEPTH: usize = 60;
const MAX_TREE_BYTES: usize = 96 * 1024;
const MAX_TEXT: usize = 200;
const MAX_TEXTAREA_TEXT: usize = 400;
const TEXTAREA_HEAD: usize = 120;
const TEXTAREA_TAIL: usize = 260;

// ---------- permissions ----------

pub fn accessibility(prompt: bool) -> bool {
    // SAFETY: plain calls with a dictionary we own.
    unsafe {
        if prompt {
            let d = Cf::dict(&[(kAXTrustedCheckOptionPrompt, kCFBooleanTrue)]);
            AXIsProcessTrustedWithOptions(d.0) != 0
        } else {
            AXIsProcessTrustedWithOptions(std::ptr::null()) != 0
        }
    }
}

pub fn screen_recording(request: bool) -> bool {
    // SAFETY: plain calls.
    unsafe {
        if CGPreflightScreenCaptureAccess() {
            return true;
        }
        if request {
            return CGRequestScreenCaptureAccess();
        }
        false
    }
}

pub fn permissions(request: bool) -> Value {
    let ax = accessibility(request);
    // One at a time: a Screen Recording request made while the Accessibility
    // prompt is up can be lost, and macOS asks for it only once. Asked after
    // Accessibility is granted, it adds this app to the Screen Recording list.
    let sr = screen_recording(request && ax);
    if request {
        let pane = if !ax {
            Some("Privacy_Accessibility")
        } else if !sr {
            Some("Privacy_ScreenCapture")
        } else {
            None
        };
        if let Some(p) = pane {
            let _ = std::process::Command::new("/usr/bin/open")
                .arg(format!("x-apple.systempreferences:com.apple.preference.security?{p}"))
                .status();
        }
    }
    let s = |b: bool| if b { "granted" } else { "denied" };
    json!({"accessibility": s(ax), "screen_recording": s(sr)})
}

fn need_accessibility() -> Result<()> {
    if !accessibility(false) {
        bail!("permission_missing: accessibility. Grant this app Accessibility in System Settings → Privacy & Security (computer.permissions {{request: true}} opens it).");
    }
    Ok(())
}

// ---------- AX helpers ----------

struct Attrs {
    names: Cf,
}

const A_ROLE: usize = 0;
const A_SUBROLE: usize = 1;
const A_TITLE: usize = 2;
const A_DESC: usize = 3;
const A_VALUE: usize = 4;
const A_ENABLED: usize = 5;
const A_FOCUSED: usize = 6;
const A_SELECTED: usize = 7;
const A_POSITION: usize = 8;
const A_SIZE: usize = 9;
const A_CHILDREN: usize = 10;
const A_PLACEHOLDER: usize = 11;
const ATTR_NAMES: [&str; 12] = [
    "AXRole",
    "AXSubrole",
    "AXTitle",
    "AXDescription",
    "AXValue",
    "AXEnabled",
    "AXFocused",
    "AXSelected",
    "AXPosition",
    "AXSize",
    "AXChildren",
    "AXPlaceholderValue",
];

impl Attrs {
    fn new() -> Self {
        let strs: Vec<Cf> = ATTR_NAMES.iter().map(|s| Cf::str(s)).collect();
        let raw: Vec<CFTypeRef> = strs.iter().map(|c| c.0).collect();
        Attrs { names: Cf::array(&raw) }
    }
}

fn copy_attr(el: &Cf, name: &str) -> Result<Option<Cf>, AXError> {
    let key = Cf::str(name);
    let mut out: CFTypeRef = std::ptr::null();
    // SAFETY: el is a live AXUIElement; out receives a +1 reference.
    let err = unsafe { AXUIElementCopyAttributeValue(el.0, key.0, &mut out) };
    match err {
        kAXErrorSuccess => Ok(Cf::owned(out)),
        e => Err(e),
    }
}

fn attr(el: &Cf, name: &str) -> Option<Cf> {
    copy_attr(el, name).ok().flatten()
}

fn attr_string(el: &Cf, name: &str) -> Option<String> {
    attr(el, name).and_then(|v| string(v.0))
}

fn set_attr(el: &Cf, name: &str, value: CFTypeRef) -> AXError {
    let key = Cf::str(name);
    // SAFETY: live element, key and value.
    unsafe { AXUIElementSetAttributeValue(el.0, key.0, value) }
}

fn settable(el: &Cf, name: &str) -> bool {
    let key = Cf::str(name);
    let mut b: Boolean = 0;
    // SAFETY: live element and key.
    unsafe { AXUIElementIsAttributeSettable(el.0, key.0, &mut b) == kAXErrorSuccess && b != 0 }
}

fn actions(el: &Cf) -> Result<Vec<String>, AXError> {
    let mut out: CFArrayRef = std::ptr::null();
    // SAFETY: live element; out is +1.
    let err = unsafe { AXUIElementCopyActionNames(el.0, &mut out) };
    if err != kAXErrorSuccess {
        return Err(err);
    }
    let arr = Cf::owned(out);
    Ok(arr.map(|a| items(a.0).into_iter().filter_map(string).collect()).unwrap_or_default())
}

fn perform(el: &Cf, action: &str) -> AXError {
    let a = Cf::str(action);
    // SAFETY: live element and action name.
    unsafe { AXUIElementPerformAction(el.0, a.0) }
}

fn app_element(pid: i32) -> Cf {
    app_element_within(pid, AX_TIMEOUT_SECS)
}

/// An app's element whose questions give up after `seconds`.
fn app_element_within(pid: i32, seconds: f32) -> Cf {
    // SAFETY: creates a +1 element for pid (valid even if pid is gone).
    let el = Cf(unsafe { AXUIElementCreateApplication(pid) });
    // SAFETY: live element.
    unsafe { AXUIElementSetMessagingTimeout(el.0, seconds) };
    el
}

/// Listing asks every running app; one that is busy must not hold the list
/// for AX_TIMEOUT_SECS per question. Its windows then come from the window
/// server, without titles.
const LIST_AX_TIMEOUT_SECS: f32 = 0.25;

fn window_id(el: &Cf) -> Option<u32> {
    let mut id = 0u32;
    // SAFETY: live element.
    (unsafe { _AXUIElementGetWindow(el.0, &mut id) } == kAXErrorSuccess && id != 0).then_some(id)
}

fn frame(el: &Cf) -> Option<CGRect> {
    let p = attr(el, "AXPosition").and_then(|v| point(v.0))?;
    let s = attr(el, "AXSize").and_then(|v| size(v.0))?;
    Some(CGRect { origin: p, size: s })
}

fn ax_err(e: AXError) -> anyhow::Error {
    match e {
        kAXErrorAPIDisabled => anyhow!("permission_missing: accessibility"),
        kAXErrorInvalidUIElement => anyhow!("stale_state: the element is gone"),
        kAXErrorCannotComplete => anyhow!("the app did not respond to accessibility (it may be busy)"),
        e => anyhow!("accessibility error {e}"),
    }
}

// ---------- apps and windows ----------

#[derive(Clone, Debug)]
pub struct AppInfo {
    pub pid: i32,
    pub name: String,
    pub bundle_id: String,
    /// Other names it answers to: the unlocalized bundle name, the .app's
    /// file name ("TextEdit" for "文本编辑").
    pub aliases: Vec<String>,
}

/// Bundle id and names (Info.plist name, .app file name) of a process.
fn bundle_for_pid(pid: i32) -> Option<(String, Vec<String>)> {
    let mut buf = vec![0u8; 4096];
    // SAFETY: buf is 4096 bytes (PROC_PIDPATHINFO_MAXSIZE).
    let n = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr() as *mut libc::c_void, buf.len() as u32) };
    if n <= 0 {
        return None;
    }
    let path = String::from_utf8_lossy(&buf[..n as usize]).to_string();
    // The innermost bundle: Simulator.app lives inside Xcode.app.
    let idx = path.rfind(".app/Contents/").or_else(|| path.rfind(".app/"))?;
    let app_path = &path[..idx + 4];
    let stem = std::path::Path::new(app_path).file_stem().map(|s| s.to_string_lossy().to_string());
    bundle_at(app_path).map(|(id, name)| (id, name.into_iter().chain(stem).collect()))
}

/// Bundle id and display name of the .app at `path`.
fn bundle_at(path: &str) -> Option<(String, Option<String>)> {
    // SAFETY: path bytes are valid for the call; results follow Create / Get rules.
    unsafe {
        let url = Cf::owned(CFURLCreateFromFileSystemRepresentation(std::ptr::null(), path.as_ptr(), path.len() as CFIndex, 1))?;
        let b = Cf::owned(CFBundleCreate(std::ptr::null(), url.0))?;
        let id = string(CFBundleGetIdentifier(b.0))?;
        let name = ["CFBundleDisplayName", "CFBundleName"].iter().find_map(|k| {
            let key = Cf::str(k);
            string(CFBundleGetValueForInfoDictionaryKey(b.0, key.0)).filter(|s| !s.is_empty())
        });
        Some((id, name))
    }
}

struct CgWindow {
    id: u32,
    pid: i32,
    owner: String,
    bounds: CGRect,
}

fn cg_windows() -> Vec<CgWindow> {
    // SAFETY: the copied array is owned; dictionary values are borrowed.
    unsafe {
        let Some(list) = Cf::owned(CGWindowListCopyWindowInfo(kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements, 0)) else {
            return Vec::new();
        };
        items(list.0)
            .into_iter()
            .filter_map(|d| {
                let layer = number(CFDictionaryGetValue(d, kCGWindowLayer))?;
                if layer != 0.0 {
                    return None;
                }
                if number(CFDictionaryGetValue(d, kCGWindowAlpha)).unwrap_or(1.0) <= 0.0 {
                    return None;
                }
                let mut bounds = CGRect::default();
                let b = CFDictionaryGetValue(d, kCGWindowBounds);
                if b.is_null() || !CGRectMakeWithDictionaryRepresentation(b, &mut bounds) {
                    return None;
                }
                if bounds.size.width < 40.0 || bounds.size.height < 40.0 {
                    return None;
                }
                Some(CgWindow {
                    id: number(CFDictionaryGetValue(d, kCGWindowNumber))? as u32,
                    pid: number(CFDictionaryGetValue(d, kCGWindowOwnerPID))? as i32,
                    owner: string(CFDictionaryGetValue(d, kCGWindowOwnerName)).unwrap_or_default(),
                    bounds,
                })
            })
            .collect()
    }
}

/// Running apps with at least one ordinary window, frontmost first.
pub fn running_apps() -> Vec<AppInfo> {
    let me = std::process::id() as i32;
    let mut seen: Vec<AppInfo> = Vec::new();
    for w in cg_windows() {
        if w.pid == me || seen.iter().any(|a| a.pid == w.pid) {
            continue;
        }
        let Some((bundle_id, aliases)) = bundle_for_pid(w.pid) else { continue };
        let name = if w.owner.is_empty() { aliases.first().cloned().unwrap_or_else(|| bundle_id.clone()) } else { w.owner.clone() };
        seen.push(AppInfo { pid: w.pid, name, bundle_id, aliases });
    }
    seen
}

fn ax_windows(app: &Cf) -> Vec<Cf> {
    attr(app, "AXWindows").map(|a| items(a.0).into_iter().filter_map(Cf::retained).collect()).unwrap_or_default()
}

pub fn list_apps() -> Result<Value> {
    need_accessibility()?;
    let cg = cg_windows();
    let apps: Vec<Value> = running_apps()
        .into_iter()
        .map(|a| {
            let el = app_element_within(a.pid, LIST_AX_TIMEOUT_SECS);
            let focused = attr(&el, "AXFocusedWindow").and_then(|w| window_id(&w));
            let mut windows: Vec<Value> = ax_windows(&el)
                .iter()
                .filter_map(|w| {
                    let id = window_id(w)?;
                    // Only windows the window server shows (not minimized, this Space).
                    cg.iter().find(|c| c.id == id)?;
                    let title = attr_string(w, "AXTitle").unwrap_or_default();
                    Some(json!({"id": id, "title": title, "focused": focused == Some(id)}))
                })
                .collect();
            if windows.is_empty() {
                windows = cg.iter().filter(|c| c.pid == a.pid).map(|c| json!({"id": c.id, "title": "", "focused": false})).collect();
            }
            json!({"bundle_id": a.bundle_id, "name": a.name, "pid": a.pid, "windows": windows})
        })
        .collect();
    Ok(json!({"apps": apps}))
}

/// Finds a running app by bundle id or name (case-insensitive).
pub fn find_app(query: &str) -> Result<Option<AppInfo>> {
    let q = query.trim();
    let apps = running_apps();
    if let Some(a) = apps.iter().find(|a| a.bundle_id.eq_ignore_ascii_case(q)) {
        return Ok(Some(a.clone()));
    }
    let by_name: Vec<&AppInfo> = apps.iter().filter(|a| a.name.eq_ignore_ascii_case(q) || a.aliases.iter().any(|n| n.eq_ignore_ascii_case(q))).collect();
    match by_name.len() {
        0 => Ok(None),
        1 => Ok(Some(by_name[0].clone())),
        _ => bail!("`{q}` matches several apps ({}); pass the bundle_id", by_name.iter().map(|a| a.bundle_id.as_str()).collect::<Vec<_>>().join(", ")),
    }
}

/// An installed app's bundle id and name, for an app that isn't running.
pub fn find_installed(query: &str) -> Option<(String, String)> {
    let q = query.trim();
    let home = dirs::home_dir().unwrap_or_default();
    let dirs = [
        "/Applications".into(),
        "/Applications/Utilities".into(),
        "/System/Applications".into(),
        "/System/Applications/Utilities".into(),
        home.join("Applications").to_string_lossy().to_string(),
    ];
    for d in &dirs {
        let Ok(rd) = std::fs::read_dir(d) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().is_none_or(|x| x != "app") {
                continue;
            }
            let stem = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
            let Some((id, name)) = bundle_at(&p.to_string_lossy()) else { continue };
            let name = name.unwrap_or_else(|| stem.clone());
            if id.eq_ignore_ascii_case(q) || stem.eq_ignore_ascii_case(q) || name.eq_ignore_ascii_case(q) {
                return Some((id, name));
            }
        }
    }
    // A bundle id of an app elsewhere (Spotlight).
    if q.contains('.') && !q.contains(' ') && !q.contains('\'') {
        let out = std::process::Command::new("/usr/bin/mdfind").arg(format!("kMDItemCFBundleIdentifier == '{q}'")).output().ok()?;
        let path = String::from_utf8_lossy(&out.stdout).lines().find(|l| l.ends_with(".app"))?.to_string();
        let (id, name) = bundle_at(&path)?;
        return Some((id.clone(), name.unwrap_or(id)));
    }
    None
}

// ---------- state ----------

struct Elem {
    el: Cf,
    rect: Option<CGRect>,
}

pub struct State {
    pub id: String,
    pid: i32,
    elems: Vec<Elem>,
    window: Option<Cf>,
    /// Window frame (points) and screenshot scale (pixels per point).
    win_rect: Option<CGRect>,
    scale: Option<f64>,
}

/// The latest state per (session, bundle id).
#[derive(Default)]
pub struct States {
    map: HashMap<(String, String), State>,
    next: u64,
}

pub struct Target<'a> {
    pub session: &'a str,
    pub app: &'a AppInfo,
}

const INTERACTIVE: &[&str] = &[
    "AXButton",
    "AXCheckBox",
    "AXRadioButton",
    "AXTextField",
    "AXTextArea",
    "AXComboBox",
    "AXPopUpButton",
    "AXMenuButton",
    "AXMenuItem",
    "AXMenuBarItem",
    "AXLink",
    "AXSlider",
    "AXIncrementor",
    "AXDisclosureTriangle",
    "AXColorWell",
    "AXRow",
    "AXTab",
    "AXDateField",
    "AXStepper",
    "AXSegmentedControl",
];
const LANDMARK: &[&str] = &[
    "AXWindow",
    "AXSheet",
    "AXDialog",
    "AXToolbar",
    "AXTabGroup",
    "AXTable",
    "AXOutline",
    "AXList",
    "AXWebArea",
    "AXMenu",
    "AXPopover",
    "AXDrawer",
    "AXHeading",
];
const NAMED_SUBROLES: &[&str] = &["AXSearchField", "AXSecureTextField", "AXCloseButton", "AXMinimizeButton", "AXZoomButton", "AXFullScreenButton", "AXTabButton"];

fn short_role(role: &str, subrole: Option<&str>) -> String {
    let r = subrole.filter(|s| NAMED_SUBROLES.contains(s)).unwrap_or(role);
    r.strip_prefix("AX").unwrap_or(r).to_ascii_lowercase()
}

fn clip(s: &str) -> String {
    let s = s.replace('\n', "\\n").replace('\r', "");
    let s = s.trim();
    if s.chars().count() <= MAX_TEXT {
        return s.replace('"', "\\\"");
    }
    format!("{}…", s.chars().take(MAX_TEXT).collect::<String>().replace('"', "\\\""))
}

/// Collapses long runs of blank lines (common in terminal `AXTextArea` buffers)
/// and keeps both head and tail when over `MAX_TEXTAREA_TEXT`, so the latest
/// output and bottom prompt remain visible without an extra screenshot read.
fn clip_multiline(s: &str) -> String {
    let normalized = s.replace("\r\n", "\n").replace('\r', "");
    let mut collapsed = String::with_capacity(normalized.len().min(MAX_TEXTAREA_TEXT * 2));
    let mut blank_run = 0usize;
    let mut saw_content = false;
    for line in normalized.split('\n') {
        if line.trim().is_empty() {
            if saw_content {
                blank_run += 1;
            }
            continue;
        }
        if saw_content {
            collapsed.push('\n');
            if blank_run > 0 {
                collapsed.push('\n');
            }
        }
        blank_run = 0;
        saw_content = true;
        collapsed.push_str(line.trim_end());
    }
    let escaped = collapsed.replace('\n', "\\n").replace('"', "\\\"");
    let count = escaped.chars().count();
    if count <= MAX_TEXTAREA_TEXT {
        return escaped;
    }
    let head: String = escaped.chars().take(TEXTAREA_HEAD).collect();
    let tail: String = escaped.chars().skip(count.saturating_sub(TEXTAREA_TAIL)).collect();
    format!("{head} … {tail}")
}

fn intersects(a: &CGRect, b: &CGRect) -> bool {
    a.origin.x < b.origin.x + b.size.width && b.origin.x < a.origin.x + a.size.width && a.origin.y < b.origin.y + b.size.height && b.origin.y < a.origin.y + a.size.height
}

struct Walk<'a> {
    attrs: &'a Attrs,
    /// The app's focused element: AXFocused alone is unreliable (some apps
    /// report every cell of a focused table as focused).
    focus: Option<Cf>,
    clip_to: Option<CGRect>,
    out: String,
    elems: Vec<Elem>,
    visited: usize,
    max: usize,
    truncated: bool,
}

impl Walk<'_> {
    fn node(&mut self, el: Cf, depth: usize, indent: usize) {
        if self.visited >= MAX_VISITED || depth > MAX_DEPTH {
            self.truncated = true;
            return;
        }
        self.visited += 1;
        let mut out: CFArrayRef = std::ptr::null();
        // SAFETY: live element and attribute array; out is +1.
        let err = unsafe { AXUIElementCopyMultipleAttributeValues(el.0, self.attrs.names.0, 0, &mut out) };
        let Some(vals) = (err == kAXErrorSuccess).then(|| Cf::owned(out)).flatten() else { return };
        let v = items(vals.0);
        let get = |i: usize| v.get(i).copied().filter(|r| !r.is_null() && !ax_error_value(*r));
        let role = get(A_ROLE).and_then(string).unwrap_or_default();
        let subrole = get(A_SUBROLE).and_then(string);
        let title = get(A_TITLE).and_then(string).filter(|s| !s.trim().is_empty());
        let desc = get(A_DESC).and_then(string).filter(|s| !s.trim().is_empty());
        let raw_value = get(A_VALUE);
        let value_str = raw_value.and_then(|r| string(r).or_else(|| number(r).map(|n| if n.fract() == 0.0 { format!("{}", n as i64) } else { format!("{n}") })));
        let enabled = get(A_ENABLED).and_then(boolean).unwrap_or(true);
        // SAFETY: both are live CF objects.
        let focused = get(A_FOCUSED).and_then(boolean).unwrap_or(false) && self.focus.as_ref().is_some_and(|f| unsafe { CFEqual(f.0, el.0) } != 0);
        let selected = get(A_SELECTED).and_then(boolean).unwrap_or(false);
        let rect = match (get(A_POSITION).and_then(point), get(A_SIZE).and_then(size)) {
            (Some(p), Some(s)) => Some(CGRect { origin: p, size: s }),
            _ => None,
        };
        let placeholder = get(A_PLACEHOLDER).and_then(string).filter(|s| !s.trim().is_empty());
        let children = get(A_CHILDREN);

        // Off-window subtrees (scrolled out of view) are skipped whole.
        if let (Some(r), Some(c)) = (rect, self.clip_to) {
            if r.size.width > 0.0 && r.size.height > 0.0 && !intersects(&r, &c) {
                return;
            }
        }
        let zero = rect.is_some_and(|r| r.size.width <= 0.0 || r.size.height <= 0.0);
        let is_text = role == "AXStaticText";
        let label = if is_text { None } else { title.clone().or(desc.clone()) };
        let has_text = label.is_some() || (is_text && value_str.as_deref().is_some_and(|s| !s.trim().is_empty())) || (role == "AXImage" && desc.is_some());
        let include = !zero && (INTERACTIVE.contains(&role.as_str()) || LANDMARK.contains(&role.as_str()) || has_text);

        let mut child_indent = indent;
        if include {
            if self.elems.len() >= self.max || self.out.len() >= MAX_TREE_BYTES {
                self.truncated = true;
                return;
            }
            let n = self.elems.len() + 1;
            let mut line = format!("{}{}", "  ".repeat(indent), short_role(&role, subrole.as_deref()));
            if let Some(l) = &label {
                line.push_str(&format!(" \"{}\"", clip(l)));
            }
            let secure = subrole.as_deref() == Some("AXSecureTextField");
            let checkable = matches!(role.as_str(), "AXCheckBox" | "AXRadioButton");
            match (&value_str, checkable, secure) {
                (_, _, true) => {}
                (Some(s), true, _) => {
                    if s == "1" {
                        line.push_str(" checked");
                    }
                }
                (Some(s), false, _) if is_text => line.push_str(&format!(" \"{}\"", clip(s))),
                (Some(s), false, _) if Some(s) != label.as_ref() && (!s.is_empty() || matches!(role.as_str(), "AXTextField" | "AXTextArea" | "AXComboBox")) => {
                    let formatted = if role == "AXTextArea" { clip_multiline(s) } else { clip(s) };
                    line.push_str(&format!(" value=\"{formatted}\""))
                }
                _ => {}
            }
            if let (Some(p), Some(d)) = (&placeholder, &value_str) {
                if d.is_empty() {
                    line.push_str(&format!(" placeholder=\"{}\"", clip(p)));
                }
            }
            if title.is_some() && desc.is_some() && !is_text && desc != title {
                line.push_str(&format!(" desc=\"{}\"", clip(desc.as_deref().unwrap_or_default())));
            }
            if !enabled {
                line.push_str(" disabled");
            }
            if focused {
                line.push_str(" focused");
            }
            if selected {
                line.push_str(" selected");
            }
            line.push_str(&format!(" [{n}]\n"));
            self.out.push_str(&line);
            self.elems.push(Elem { el: el.clone(), rect });
            child_indent += 1;
        }
        if let Some(c) = children {
            for child in items(c) {
                if let Some(child) = Cf::retained(child) {
                    self.node(child, depth + 1, child_indent);
                }
                if self.truncated && (self.elems.len() >= self.max || self.out.len() >= MAX_TREE_BYTES) {
                    return;
                }
            }
        }
    }
}

fn pick_window(app: &Cf, id: Option<u32>) -> Result<Cf> {
    let wins = ax_windows(app);
    if let Some(id) = id {
        return wins.into_iter().find(|w| window_id(w) == Some(id)).ok_or_else(|| anyhow!("window {id} not found; see computer_list_apps"));
    }
    for name in ["AXFocusedWindow", "AXMainWindow"] {
        if let Some(w) = attr(app, name) {
            return Ok(w);
        }
    }
    wins.into_iter().next().ok_or_else(|| anyhow!("the app has no window on this Space; open one (computer_open_app) or switch to it"))
}

/// Resizes image bytes in memory to at most `max_edge` on the long edge and
/// encodes as JPEG using macOS ImageIO (no external `sips` subprocess).
fn resize_jpeg_in_memory(input: &[u8], max_edge: u32, quality: f64) -> Option<(Vec<u8>, u32, u32)> {
    // SAFETY: CoreFoundation and ImageIO objects are retained/released via `Cf`.
    unsafe {
        let cf_in = Cf::owned(CFDataCreate(std::ptr::null(), input.as_ptr(), input.len() as CFIndex))?;
        let src = Cf::owned(CGImageSourceCreateWithData(cf_in.0, std::ptr::null()))?;
        let max_px = Cf::f64(max_edge as f64);
        let thumb_opts = Cf::dict(&[
            (kCGImageSourceCreateThumbnailFromImageAlways, kCFBooleanTrue),
            (kCGImageSourceCreateThumbnailWithTransform, kCFBooleanTrue),
            (kCGImageSourceThumbnailMaxPixelSize, max_px.0),
        ]);
        let img = Cf::owned(CGImageSourceCreateThumbnailAtIndex(src.0, 0, thumb_opts.0))?;
        let out_data = Cf::owned(CFDataCreateMutable(std::ptr::null(), 0))?;
        let uti = Cf::str("public.jpeg");
        let dst = Cf::owned(CGImageDestinationCreateWithData(out_data.0, uti.0, 1, std::ptr::null()))?;
        let q = Cf::f64(quality);
        let enc_opts = Cf::dict(&[(kCGImageDestinationLossyCompressionQuality, q.0)]);
        CGImageDestinationAddImage(dst.0, img.0, enc_opts.0);
        if !CGImageDestinationFinalize(dst.0) {
            return None;
        }
        let len = CFDataGetLength(out_data.0);
        let ptr = CFDataGetBytePtr(out_data.0);
        if len <= 0 || ptr.is_null() {
            return None;
        }
        let bytes = std::slice::from_raw_parts(ptr, len as usize).to_vec();
        let (jw, jh) = jpeg_size(&bytes)?;
        Some((bytes, jw, jh))
    }
}

/// Returns `{bundle_id, name, pid}` of the currently focused application, if known.
/// Prefers `AXFocusedApplication` and falls back to the active `NSRunningApplication`
/// among on-screen windows so transient popovers/animations never drop `frontmost` to null.
pub fn frontmost_app() -> Option<Value> {
    if let Some(pid) = focused_pid() {
        if let Some(app) = running_app(pid) {
            let bundle_id = app.bundleIdentifier().map(|s| s.to_string()).unwrap_or_default();
            let name = app.localizedName().map(|s| s.to_string()).unwrap_or_else(|| bundle_id.clone());
            if !bundle_id.is_empty() || !name.is_empty() {
                return Some(json!({ "bundle_id": bundle_id, "name": name, "pid": pid }));
            }
        }
    }
    for w in cg_windows() {
        if let Some(app) = running_app(w.pid) {
            if app.isActive() {
                let bundle_id = app.bundleIdentifier().map(|s| s.to_string()).unwrap_or_default();
                let name = app.localizedName().map(|s| s.to_string()).unwrap_or_else(|| bundle_id.clone());
                if !bundle_id.is_empty() || !name.is_empty() {
                    return Some(json!({ "bundle_id": bundle_id, "name": name, "pid": w.pid }));
                }
            }
        }
    }
    None
}

/// Current macOS cursor location in global logical display points.
pub fn cursor_location() -> Option<CGPoint> {
    // SAFETY: CGEventCreate(NULL) returns a +1 dummy event holding the current pointer location.
    let ev = Cf::owned(unsafe { CGEventCreate(std::ptr::null()) })?;
    let pt = unsafe { CGEventGetLocation(ev.0) };
    (pt.x.is_finite() && pt.y.is_finite()).then_some(pt)
}

/// Returns the display ID containing `cursor`, falling back to `CGMainDisplayID()`.
fn active_display_id(cursor: Option<CGPoint>) -> u32 {
    if let Some(pt) = cursor {
        let mut display_id: u32 = 0;
        let mut count: u32 = 0;
        // SAFETY: pure CoreGraphics display lookup.
        let err = unsafe { CGGetDisplaysWithPoint(pt, 1, &mut display_id, &mut count) };
        if err == 0 && count >= 1 && display_id != 0 {
            return display_id;
        }
    }
    // SAFETY: pure CoreGraphics main display query.
    unsafe { CGMainDisplayID() }
}

/// Returns the center point of the topmost on-screen normal window owned by `pid`.
fn frontmost_window_center(pid: i32) -> Option<CGPoint> {
    cg_windows().into_iter().find(|w| w.pid == pid).map(|w| center(w.bounds))
}

/// Remembers the last display containing a known frontmost window so transient focus gaps
/// (e.g. a popover opening) never jump screenshots onto another monitor where the passive cursor sits.
static LAST_FRONTMOST_DISPLAY: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// Fast pure-memory capture via `CGDisplayCreateImage` + `CGBitmapContext` scaling + ImageIO JPEG
/// encoding (~15-25ms, zero subprocess fork, zero `/tmp` disk I/O). Composites a crisp cursor dot
/// when `cursor` lies within `bounds`. Returns `None` if CoreGraphics returns null so caller can
/// fall back to `/usr/sbin/screencapture`.
fn capture_display_in_memory(
    display_id: u32,
    bounds: CGRect,
    cursor: Option<CGPoint>,
    max_edge: u32,
    quality: f64,
) -> Option<(Vec<u8>, u32, u32)> {
    // SAFETY: all CoreGraphics / CoreFoundation / ImageIO handles are owned via `Cf` and released on drop.
    unsafe {
        let raw_img = Cf::owned(CGDisplayCreateImage(display_id))?;
        let src_w = CGImageGetWidth(raw_img.0);
        let src_h = CGImageGetHeight(raw_img.0);
        if src_w == 0 || src_h == 0 {
            return None;
        }
        let long_edge = src_w.max(src_h) as f64;
        let scale = if long_edge > max_edge as f64 {
            max_edge as f64 / long_edge
        } else {
            1.0
        };
        let dst_w = ((src_w as f64 * scale).round() as usize).max(1);
        let dst_h = ((src_h as f64 * scale).round() as usize).max(1);

        let cs = Cf::owned(CGColorSpaceCreateDeviceRGB())?;
        let ctx = Cf::owned(CGBitmapContextCreate(
            std::ptr::null_mut(),
            dst_w,
            dst_h,
            8,
            dst_w * 4,
            cs.0,
            kCGImageAlphaPremultipliedLast,
        ))?;
        CGContextSetInterpolationQuality(ctx.0, kCGInterpolationMedium);
        let rect = CGRect {
            origin: CGPoint { x: 0.0, y: 0.0 },
            size: CGSize { width: dst_w as f64, height: dst_h as f64 },
        };
        CGContextDrawImage(ctx.0, rect, raw_img.0);

        if let Some(pt) = cursor {
            if bounds.size.width > 0.0
                && bounds.size.height > 0.0
                && pt.x >= bounds.origin.x
                && pt.x <= bounds.origin.x + bounds.size.width
                && pt.y >= bounds.origin.y
                && pt.y <= bounds.origin.y + bounds.size.height
            {
                let cx = ((pt.x - bounds.origin.x) / bounds.size.width) * (dst_w as f64);
                let cy = (1.0 - (pt.y - bounds.origin.y) / bounds.size.height) * (dst_h as f64);
                let r_outer = 5.5;
                let r_inner = 3.0;
                CGContextSetRGBStrokeColor(ctx.0, 1.0, 1.0, 1.0, 0.95);
                CGContextSetLineWidth(ctx.0, 2.0);
                CGContextStrokeEllipseInRect(
                    ctx.0,
                    CGRect {
                        origin: CGPoint { x: cx - r_outer, y: cy - r_outer },
                        size: CGSize { width: r_outer * 2.0, height: r_outer * 2.0 },
                    },
                );
                CGContextSetRGBFillColor(ctx.0, 0.08, 0.08, 0.08, 0.92);
                CGContextFillEllipseInRect(
                    ctx.0,
                    CGRect {
                        origin: CGPoint { x: cx - r_inner, y: cy - r_inner },
                        size: CGSize { width: r_inner * 2.0, height: r_inner * 2.0 },
                    },
                );
            }
        }

        let scaled_img = Cf::owned(CGBitmapContextCreateImage(ctx.0))?;
        let out_data = Cf::owned(CFDataCreateMutable(std::ptr::null(), 0))?;
        let uti = Cf::str("public.jpeg");
        let dst = Cf::owned(CGImageDestinationCreateWithData(out_data.0, uti.0, 1, std::ptr::null()))?;
        let q = Cf::f64(quality);
        let enc_opts = Cf::dict(&[(kCGImageDestinationLossyCompressionQuality, q.0)]);
        CGImageDestinationAddImage(dst.0, scaled_img.0, enc_opts.0);
        if !CGImageDestinationFinalize(dst.0) {
            return None;
        }
        let len = CFDataGetLength(out_data.0);
        let ptr = CFDataGetBytePtr(out_data.0);
        if len <= 0 || ptr.is_null() {
            return None;
        }
        let bytes = std::slice::from_raw_parts(ptr, len as usize).to_vec();
        Some((bytes, dst_w as u32, dst_h as u32))
    }
}

/// Captures the display containing the frontmost app's active window (falling back to the last
/// known frontmost display, then the cursor's display) as an in-memory JPEG no longer than
/// `max_edge` px (falling back to `/usr/sbin/screencapture` only if CoreGraphics returns null).
/// If `prev_hash` matches the SHA-256 of the resized JPEG, returns `unchanged: true`
/// with no image bytes so callers skip redundant cloud transfers when the screen is idle.
pub fn capture_screen(max_edge: u32, quality: f64, prev_hash: Option<&str>) -> Result<Value> {
    if !screen_recording(false) {
        bail!("permission_missing: screen_recording. Grant Screen Recording in System Settings → Privacy & Security.");
    }
    let front = frontmost_app();
    let cursor = cursor_location();
    let front_pt = front
        .as_ref()
        .and_then(|f| f["pid"].as_i64())
        .and_then(|pid| frontmost_window_center(pid as i32));
    // Prefer the frontmost app's display so multi-monitor open_app captures the target app
    // even when the user's cursor stayed on another monitor. When frontmost window is transiently
    // absent (e.g. popover focus handoff), keep the last valid display instead of jumping screens.
    let display_id = if let Some(pt) = front_pt {
        let id = active_display_id(Some(pt));
        LAST_FRONTMOST_DISPLAY.store(id, std::sync::atomic::Ordering::Relaxed);
        id
    } else {
        let last = LAST_FRONTMOST_DISPLAY.load(std::sync::atomic::Ordering::Relaxed);
        if last != 0 {
            last
        } else {
            active_display_id(cursor)
        }
    };
    // SAFETY: pure CoreGraphics display bounds query.
    let bounds = unsafe { CGDisplayBounds(display_id) };
    let edge = max_edge.clamp(512, 1920);
    let q = quality.clamp(0.4, 0.92);

    let (bytes, w, h) = if let Some(in_mem) = capture_display_in_memory(display_id, bounds, cursor, edge, q) {
        in_mem
    } else {
        let dir = std::env::temp_dir().join(format!("agl-scr-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir)?;
        let fallback_res = (|| {
            let raw = dir.join("screen.jpg");
            let rect_arg = format!(
                "{},{},{},{}",
                bounds.origin.x.round() as i64,
                bounds.origin.y.round() as i64,
                bounds.size.width.round() as i64,
                bounds.size.height.round() as i64,
            );
            let st = std::process::Command::new("/usr/sbin/screencapture")
                .args(["-x", "-C", "-R", &rect_arg, "-t", "jpg"])
                .arg(&raw)
                .output()
                .context("screencapture")?;
            if !raw.is_file() {
                bail!("screencapture failed: {}", String::from_utf8_lossy(&st.stderr).trim());
            }
            let raw_bytes = std::fs::read(&raw)?;
            let (rw, rh) = jpeg_size(&raw_bytes).context("unreadable screenshot")?;
            let out_tuple = if rw.max(rh) <= edge {
                (raw_bytes, rw, rh)
            } else if let Some(resized) = resize_jpeg_in_memory(&raw_bytes, edge, q) {
                resized
            } else {
                (raw_bytes, rw, rh)
            };
            Ok(out_tuple)
        })();
        let _ = std::fs::remove_dir_all(&dir);
        fallback_res?
    };

    let hash = format!("{:x}", Sha256::digest(&bytes));
    let unchanged = prev_hash.is_some_and(|p| p == hash);
    let mut out = json!({
        "hash": hash,
        "unchanged": unchanged,
        "width": w,
        "height": h,
        "display": {
            "id": display_id,
            "x": bounds.origin.x,
            "y": bounds.origin.y,
            "width": bounds.size.width,
            "height": bounds.size.height,
        },
        "cursor": cursor.map(|c| json!({ "x": c.x.round(), "y": c.y.round() })),
        "frontmost": front,
    });
    if !unchanged {
        out["image"] = json!({
            "mime_type": "image/jpeg",
            "data": base64::engine::general_purpose::STANDARD.encode(&bytes),
            "bytes": bytes.len(),
        });
    }
    Ok(out)
}

/// Captures window `id` as a JPEG no longer than MAX_IMAGE_EDGE.
fn capture(id: u32) -> Result<(Vec<u8>, u32, u32)> {
    let dir = std::env::temp_dir().join(format!("agl-cu-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir)?;
    let res = (|| {
        let raw = dir.join("w.jpg");
        let st = std::process::Command::new("/usr/sbin/screencapture")
            .args(["-x", "-o", "-t", "jpg", &format!("-l{id}")])
            .arg(&raw)
            .output()
            .context("screencapture")?;
        if !raw.is_file() {
            bail!("screencapture failed: {}", String::from_utf8_lossy(&st.stderr).trim());
        }
        let bytes = std::fs::read(&raw)?;
        let (w, h) = jpeg_size(&bytes).context("unreadable screenshot")?;
        if w.max(h) <= MAX_IMAGE_EDGE {
            return Ok((bytes, w, h));
        }
        if let Some(resized) = resize_jpeg_in_memory(&bytes, MAX_IMAGE_EDGE, 0.72) {
            return Ok(resized);
        }
        // Fallback to `sips` if ImageIO thumbnailing fails unexpectedly.
        let jpg = dir.join("w-resized.jpg");
        let out = std::process::Command::new("/usr/bin/sips")
            .args(["-s", "format", "jpeg", "-s", "formatOptions", "70", "-Z", &MAX_IMAGE_EDGE.to_string()])
            .arg(&raw)
            .arg("--out")
            .arg(&jpg)
            .output()
            .context("sips")?;
        if !jpg.is_file() {
            bail!("converting the screenshot failed: {}", String::from_utf8_lossy(&out.stderr).trim());
        }
        let data = std::fs::read(&jpg)?;
        let (jw, jh) = jpeg_size(&data).context("unreadable jpeg")?;
        Ok((data, jw, jh))
    })();
    let _ = std::fs::remove_dir_all(&dir);
    res
}

#[allow(dead_code)]
pub fn png_size(b: &[u8]) -> Option<(u32, u32)> {
    if b.len() < 24 || &b[..8] != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let w = u32::from_be_bytes(b[16..20].try_into().ok()?);
    let h = u32::from_be_bytes(b[20..24].try_into().ok()?);
    Some((w, h))
}

pub fn jpeg_size(b: &[u8]) -> Option<(u32, u32)> {
    if b.len() < 4 || b[0] != 0xFF || b[1] != 0xD8 {
        return None;
    }
    let mut i = 2;
    while i + 9 < b.len() {
        if b[i] != 0xFF {
            i += 1;
            continue;
        }
        let m = b[i + 1];
        if m == 0xD8 || m == 0x01 || (0xD0..=0xD7).contains(&m) || m == 0xFF {
            i += if m == 0xFF { 1 } else { 2 };
            continue;
        }
        let len = u16::from_be_bytes([b[i + 2], b[i + 3]]) as usize;
        if matches!(m, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF) {
            let h = u16::from_be_bytes([b[i + 5], b[i + 6]]) as u32;
            let w = u16::from_be_bytes([b[i + 7], b[i + 8]]) as u32;
            return Some((w, h));
        }
        i += 2 + len;
    }
    None
}

impl States {
    fn key(t: &Target) -> (String, String) {
        (t.session.to_string(), t.app.bundle_id.clone())
    }

    /// Reads the app's window: tree, elements and (optionally) a screenshot.
    pub fn snapshot(&mut self, t: &Target, window: Option<u32>, screenshot: bool, max: usize) -> Result<Value> {
        need_accessibility()?;
        let app = app_element(t.app.pid);
        // Chromium and Electron apps build their tree only when asked.
        let _ = set_attr(&app, "AXManualAccessibility", unsafe { kCFBooleanTrue });
        let win = pick_window(&app, window)?;
        let win_rect = frame(&win);
        let attrs = Attrs::new();
        let focus = attr(&app, "AXFocusedUIElement");
        let mut walk = Walk { attrs: &attrs, focus, clip_to: win_rect, out: String::new(), elems: Vec::new(), visited: 0, max: max.clamp(50, 5000), truncated: false };
        walk.node(win.clone(), 0, 0);
        self.next += 1;
        let id = format!("s{}", self.next);
        let wid = window_id(&win);
        let mut result = json!({
            "state_id": id,
            "app": {"bundle_id": t.app.bundle_id, "name": t.app.name, "pid": t.app.pid},
            "window": {"id": wid, "title": attr_string(&win, "AXTitle").unwrap_or_default()},
            "tree": walk.out,
            "truncated": walk.truncated,
            "elements": walk.elems.len(),
        });
        let mut scale = None;
        if screenshot {
            match (wid, win_rect) {
                (_, _) if !screen_recording(false) => {
                    result["warnings"] = json!(["permission_missing: screen_recording. No screenshot; grant Screen Recording (computer.permissions {request: true})."]);
                }
                (Some(wid), Some(r)) => match capture(wid) {
                    Ok((data, w, h)) => {
                        let s = w as f64 / r.size.width.max(1.0);
                        scale = Some(s);
                        result["screenshot"] = json!({"width": w, "height": h, "scale": (s * 1000.0).round() / 1000.0});
                        result["images"] = json!([{"mime_type": "image/jpeg", "data": base64::engine::general_purpose::STANDARD.encode(&data)}]);
                    }
                    Err(e) => result["warnings"] = json!([format!("no screenshot: {e:#}")]),
                },
                _ => result["warnings"] = json!(["no screenshot: the window has no id"]),
            }
        }
        self.map.insert(Self::key(t), State { id, pid: t.app.pid, elems: walk.elems, window: Some(win), win_rect, scale });
        Ok(result)
    }

    fn state(&self, t: &Target) -> Option<&State> {
        self.map.get(&Self::key(t))
    }

    /// Whether `state_id` (if given) is not the latest for this app.
    pub fn stale(&self, t: &Target, state_id: Option<&str>) -> bool {
        match (state_id, self.state(t)) {
            (Some(id), Some(s)) => s.id != id || s.pid != t.app.pid,
            (Some(_), None) => true,
            (None, _) => false,
        }
    }

    fn element(&self, t: &Target, n: u64) -> Result<(&Cf, Option<CGRect>)> {
        let s = self.state(t).ok_or_else(|| anyhow!("no state for this app yet; call computer_get_state first"))?;
        let e = s.elems.get((n as usize).wrapping_sub(1)).ok_or_else(|| anyhow!("stale_state: element {n} is not in state {}", s.id))?;
        Ok((&e.el, e.rect))
    }

    /// A model point (window screenshot pixels) as a screen point.
    fn to_screen(&self, t: &Target, x: f64, y: f64) -> Result<CGPoint> {
        let s = self.state(t).ok_or_else(|| anyhow!("no screenshot of this app yet; call computer_get_state first"))?;
        let (Some(r), Some(scale)) = (s.win_rect, s.scale) else { bail!("coordinates need a screenshot; call computer_get_state with screenshot: true") };
        let (dx, dy) = (x / scale, y / scale);
        // Only inside the screenshot's window: anything else is another app's.
        if !(0.0..=r.size.width).contains(&dx) || !(0.0..=r.size.height).contains(&dy) {
            bail!("({x:.0}, {y:.0}) is outside the window's screenshot");
        }
        Ok(CGPoint { x: r.origin.x + dx, y: r.origin.y + dy })
    }

    /// A screen-space point already mapped to macOS logical display points (used by Live CUA full-screen fallback).
    fn screen_point(x: f64, y: f64) -> Result<CGPoint> {
        if !x.is_finite() || !y.is_finite() {
            bail!("screen coordinates must be finite numbers");
        }
        Ok(CGPoint { x, y })
    }

    fn window(&self, t: &Target) -> Option<Cf> {
        self.state(t).and_then(|s| s.window.clone())
    }
}

// ---------- input ----------

fn center(r: CGRect) -> CGPoint {
    CGPoint { x: r.origin.x + r.size.width / 2.0, y: r.origin.y + r.size.height / 2.0 }
}

fn source() -> Cf {
    // SAFETY: +1 event source, tagged so override_guard skips our synthetic events.
    let s = Cf(unsafe { CGEventSourceCreate(kCGEventSourceStateHIDSystemState) });
    if !s.0.is_null() {
        unsafe { CGEventSourceSetUserData(s.0, AGL_OWN_EVENT_USER_DATA) };
    }
    s
}

/// When this helper last posted an event to the real input stream: the
/// person's idle time counts those too.
static OWN_INPUT: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);

/// Records an expected helper/PTT input event so `wait_for_person` ignores it.
pub(crate) fn mark_own_input() {
    *OWN_INPUT.lock().unwrap() = Some(Instant::now());
}

/// The quiet a foreground action waits for, and how long it waits.
const PERSON_QUIET: f64 = 1.5;
const PERSON_WAIT: Duration = Duration::from_secs(6);
/// Shorter, click/key-only quiet period while Live CUA `override_guard` is armed
/// (passive pointer hover / trackpad rest must never stall Live actions for 6s).
const LIVE_PERSON_QUIET: f64 = 0.45;
const LIVE_PERSON_WAIT: Duration = Duration::from_secs(2);

/// Before an action that takes the real pointer, keyboard or front window:
/// waits until the person has not touched the keyboard, mouse or trackpad
/// for PERSON_QUIET seconds (this helper's own events aside), up to
/// PERSON_WAIT. `stopped` ends the wait when the person presses Stop.
pub fn wait_for_person(stopped: &dyn Fn() -> bool) -> Result<()> {
    let live_mode = super::override_guard::is_armed();
    let quiet = if live_mode { LIVE_PERSON_QUIET } else { PERSON_QUIET };
    let max_wait = if live_mode { LIVE_PERSON_WAIT } else { PERSON_WAIT };
    let deadline = Instant::now() + max_wait;
    loop {
        if stopped() {
            bail!("stopped_by_user: the person pressed Stop on their screen");
        }
        // SAFETY: pure reads of the window server's input clock.
        let idle = unsafe {
            if live_mode {
                let d_l = CGEventSourceSecondsSinceLastEventType(kCGEventSourceStateHIDSystemState, kCGEventLeftMouseDown);
                let d_r = CGEventSourceSecondsSinceLastEventType(kCGEventSourceStateHIDSystemState, kCGEventRightMouseDown);
                let d_k = CGEventSourceSecondsSinceLastEventType(kCGEventSourceStateHIDSystemState, kCGEventKeyDown);
                d_l.min(d_r).min(d_k)
            } else {
                CGEventSourceSecondsSinceLastEventType(kCGEventSourceStateHIDSystemState, kCGAnyInputEventType)
            }
        };
        let own = OWN_INPUT.lock().unwrap().map(|t| t.elapsed().as_secs_f64());
        if person_quiet_with_threshold(idle, own, quiet) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!(
                "person_active: the person is using this Mac (keyboard or mouse within the last {quiet}s, for {}s); a foreground action would take their pointer and keyboard, so nothing was done. Do it in the background, try again later, or ask them",
                max_wait.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(if live_mode { 80 } else { 200 }));
    }
}

/// `idle`: seconds since the last input; `own`: since this helper's last
/// posted event. The last input was ours when both name the same moment.
fn person_quiet_with_threshold(idle: f64, own: Option<f64>, threshold: f64) -> bool {
    idle >= threshold || own.is_some_and(|o| (o - idle).abs() < 0.3)
}

#[cfg(test)]
fn person_quiet(idle: f64, own: Option<f64>) -> bool {
    person_quiet_with_threshold(idle, own, PERSON_QUIET)
}

/// Set when a foreground event was held back because the target app was no
/// longer in front (`act` reports it).
static FOREGROUND_LOST: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn pid_of(el: &Cf) -> Option<i32> {
    let mut pid = 0;
    // SAFETY: live element.
    (unsafe { AXUIElementGetPid(el.0, &mut pid) } == kAXErrorSuccess).then_some(pid)
}

fn system_wide() -> Cf {
    // SAFETY: +1 element.
    Cf(unsafe { AXUIElementCreateSystemWide() })
}

/// The app that has keyboard focus (Spotlight's and other panels' included).
fn focused_pid() -> Option<i32> {
    attr(&system_wide(), "AXFocusedApplication").and_then(|a| pid_of(&a))
}

fn running_app(pid: i32) -> Option<objc2::rc::Retained<objc2_app_kit::NSRunningApplication>> {
    use objc2::{msg_send, ClassType};
    // SAFETY: `+[NSRunningApplication runningApplicationWithProcessIdentifier:]`
    // takes a `pid_t` (`i32`) and returns a nullable `NSRunningApplication`.
    unsafe { msg_send![objc2_app_kit::NSRunningApplication::class(), runningApplicationWithProcessIdentifier: pid] }
}

/// Whether `pid` is currently the active frontmost application.
/// Prefers `AXFocusedApplication` (which also catches Spotlight and non-activating
/// panels that take keyboard focus), falling back to `NSRunningApplication.isActive`
/// when `AXFocusedApplication` fails (e.g. CEF/Qt apps returning `kAXErrorCannotComplete`).
fn is_frontmost(pid: i32) -> bool {
    match focused_pid() {
        Some(focused) => focused == pid,
        None => running_app(pid).is_some_and(|app| app.isActive()),
    }
}

/// Window hit-test info from the window server.
struct HitWindow {
    pid: i32,
    owner: String,
    name: String,
    layer: i64,
}

/// System overlay windows that span the screen at a higher window level with
/// `alpha == 1.0` while passing clicks straight through to normal windows below
/// (notably macOS Dock's full-screen `layer=20` host window).
fn is_non_blocking_overlay(target_pid: i32, pid: i32, layer: i64, name: &str, bundle_id: Option<&str>) -> bool {
    pid != target_pid
        && layer == 20
        && bundle_id.is_some_and(|b| b.eq_ignore_ascii_case("com.apple.dock"))
        && (name == "Dock" || name.is_empty())
}

/// The topmost window at `at` (menus, Spotlight, alerts, ordinary windows),
/// leaving out this helper's own outline/panel and macOS's click-through Dock
/// overlay window.
fn window_at(target_pid: i32, at: CGPoint) -> Option<HitWindow> {
    let me = std::process::id() as i32;
    // SAFETY: the copied array is owned; dictionary values are borrowed.
    unsafe {
        let list = Cf::owned(CGWindowListCopyWindowInfo(kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements, 0))?;
        items(list.0).into_iter().find_map(|d| {
            let pid = number(CFDictionaryGetValue(d, kCGWindowOwnerPID))? as i32;
            if pid == me || number(CFDictionaryGetValue(d, kCGWindowAlpha)).unwrap_or(1.0) <= 0.0 {
                return None;
            }
            let mut r = CGRect::default();
            let b = CFDictionaryGetValue(d, kCGWindowBounds);
            if b.is_null() || !CGRectMakeWithDictionaryRepresentation(b, &mut r) {
                return None;
            }
            let inside = at.x >= r.origin.x && at.x < r.origin.x + r.size.width && at.y >= r.origin.y && at.y < r.origin.y + r.size.height;
            if !inside {
                return None;
            }
            let layer = number(CFDictionaryGetValue(d, kCGWindowLayer)).unwrap_or(0.0) as i64;
            let name = string(CFDictionaryGetValue(d, kCGWindowName)).unwrap_or_default();
            if layer == 20 && pid != target_pid {
                let bundle = bundle_for_pid(pid).map(|(b, _)| b);
                if is_non_blocking_overlay(target_pid, pid, layer, &name, bundle.as_deref()) {
                    return None;
                }
            }
            let owner = string(CFDictionaryGetValue(d, kCGWindowOwnerName)).unwrap_or_default();
            Some(HitWindow { pid, owner, name, layer })
        })
    }
}

/// A foreground pointer action may only land on the target app's window:
/// the real input stream goes to whatever is there (a blocked app, System
/// Settings, the Stop panel).
fn own_point(pid: i32, at: CGPoint) -> Result<()> {
    match window_at(pid, at) {
        Some(w) if w.pid == pid => Ok(()),
        Some(w) => {
            let label = if w.owner.is_empty() { format!("pid {}", w.pid) } else { format!("{}, pid {}", w.owner, w.pid) };
            let title = if w.name.is_empty() { String::new() } else { format!(", {:?}", w.name) };
            bail!("not_target: another window ({label}, layer {}{title}) is at ({:.0}, {:.0}); nothing was done", w.layer, at.x, at.y);
        }
        None => bail!("not_target: no window is at ({:.0}, {:.0}); nothing was done", at.x, at.y),
    }
}

fn post(ev: &Cf, pid: i32, foreground: bool) {
    // SAFETY: live event.
    unsafe {
        if foreground {
            // The real input stream reaches whatever is in front: once that
            // is not the target (a shortcut switched apps, Spotlight
            // opened), nothing more is sent.
            if FOREGROUND_LOST.load(std::sync::atomic::Ordering::SeqCst) || !is_frontmost(pid) {
                FOREGROUND_LOST.store(true, std::sync::atomic::Ordering::SeqCst);
                return;
            }
            *OWN_INPUT.lock().unwrap() = Some(Instant::now());
            super::override_guard::notify_own_pointer_action();
            CGEventPost(kCGHIDEventTap, ev.0)
        } else {
            CGEventPostToPid(pid, ev.0)
        }
    }
}

/// Brings the app and its window to the front (only when asked to).
fn activate(t: &Target, win: Option<&Cf>) {
    if is_frontmost(t.app.pid) {
        if let Some(w) = win {
            let _ = perform(w, "AXRaise");
        }
        return;
    }
    #[allow(deprecated)]
    if let Some(running) = running_app(t.app.pid) {
        let _ = running.activateWithOptions(objc2_app_kit::NSApplicationActivationOptions::ActivateIgnoringOtherApps);
    }
    let app = app_element(t.app.pid);
    let _ = set_attr(&app, "AXFrontmost", unsafe { kCFBooleanTrue });
    if let Some(w) = win {
        let _ = perform(w, "AXRaise");
        let _ = set_attr(w, "AXMain", unsafe { kCFBooleanTrue });
    }
    let deadline = Instant::now() + Duration::from_millis(500);
    let mut tried_open = false;
    while Instant::now() < deadline {
        if is_frontmost(t.app.pid) {
            std::thread::sleep(Duration::from_millis(40));
            return;
        }
        if !tried_open && deadline.saturating_duration_since(Instant::now()) < Duration::from_millis(280) {
            tried_open = true;
            let _ = std::process::Command::new("/usr/bin/open")
                .args(["-b", &t.app.bundle_id])
                .status();
        }
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn parse_click_modifiers(args: &Value) -> Result<u64> {
    let Some(raw) = args.get("modifiers") else {
        return Ok(0);
    };
    let tokens: Vec<String> = match raw {
        Value::Null => Vec::new(),
        Value::String(s) => s
            .split(|c: char| c == '+' || c == ',' || c.is_whitespace())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase)
            .collect(),
        Value::Array(arr) => arr
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_ascii_lowercase)
            .collect(),
        _ => bail!("`modifiers` must be a string or array of modifier names (cmd, shift, alt, ctrl)"),
    };
    let mut flags: u64 = 0;
    for tok in tokens {
        match tok.as_str() {
            "cmd" | "command" | "meta" | "super" => flags |= keys::FLAG_CMD,
            "shift" => flags |= keys::FLAG_SHIFT,
            "alt" | "option" | "opt" => flags |= keys::FLAG_ALT,
            "ctrl" | "control" => flags |= keys::FLAG_CONTROL,
            other => bail!("unsupported click modifier `{other}`; use cmd, shift, alt, or ctrl"),
        }
    }
    Ok(flags)
}

fn modifier_keycodes_for_flags(flags: u64) -> Vec<u16> {
    let mut codes = Vec::new();
    if flags & keys::FLAG_CMD != 0 {
        codes.push(55);
    }
    if flags & keys::FLAG_SHIFT != 0 {
        codes.push(56);
    }
    if flags & keys::FLAG_ALT != 0 {
        codes.push(58);
    }
    if flags & keys::FLAG_CONTROL != 0 {
        codes.push(59);
    }
    codes
}

fn mouse_click(pid: i32, at: CGPoint, button: &str, count: u32, mod_flags: u64, foreground: bool) -> Result<()> {
    let (down, up, b) = match button {
        "left" => (kCGEventLeftMouseDown, kCGEventLeftMouseUp, 0),
        "right" => (kCGEventRightMouseDown, kCGEventRightMouseUp, 1),
        "middle" => (kCGEventOtherMouseDown, kCGEventOtherMouseUp, 2),
        other => bail!("button must be left, right or middle, not `{other}`"),
    };
    let src = source();
    if foreground {
        own_point(pid, at)?;
        // SAFETY: +1 event, posted then released.
        let mv = Cf(unsafe { CGEventCreateMouseEvent(src.0, kCGEventMouseMoved, at, 0) });
        post(&mv, pid, true);
        std::thread::sleep(Duration::from_millis(30));
    }
    let held_mods = if foreground && mod_flags != 0 {
        modifier_keycodes_for_flags(mod_flags)
    } else {
        Vec::new()
    };
    if !held_mods.is_empty() {
        // SAFETY: +1 modifier keydown events paired with guaranteed release below.
        unsafe {
            for &code in &held_mods {
                let kd = Cf(CGEventCreateKeyboardEvent(src.0, code, true));
                if !kd.0.is_null() {
                    CGEventSetFlags(kd.0, mod_flags);
                    post(&kd, pid, true);
                }
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    for i in 1..=count.clamp(1, 3) {
        // SAFETY: +1 events, posted then released.
        unsafe {
            let d = Cf(CGEventCreateMouseEvent(src.0, down, at, b));
            CGEventSetFlags(d.0, mod_flags);
            CGEventSetIntegerValueField(d.0, kCGMouseEventClickState, i as i64);
            post(&d, pid, foreground);
            std::thread::sleep(Duration::from_millis(20));
            let u = Cf(CGEventCreateMouseEvent(src.0, up, at, b));
            CGEventSetFlags(u.0, mod_flags);
            CGEventSetIntegerValueField(u.0, kCGMouseEventClickState, i as i64);
            post(&u, pid, foreground);
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    if !held_mods.is_empty() {
        // SAFETY: release every modifier we pressed above so no stuck keys remain.
        unsafe {
            for &code in held_mods.iter().rev() {
                let ku = Cf(CGEventCreateKeyboardEvent(src.0, code, false));
                if !ku.0.is_null() {
                    CGEventSetFlags(ku.0, 0);
                    post(&ku, pid, true);
                }
            }
        }
    }
    Ok(())
}

fn mouse_move(pid: i32, at: CGPoint) -> Result<()> {
    own_point(pid, at)?;
    let src = source();
    // SAFETY: +1 mouse-moved event posted to foreground pointer for hover UI reveals.
    let mv = Cf(unsafe { CGEventCreateMouseEvent(src.0, kCGEventMouseMoved, at, 0) });
    post(&mv, pid, true);
    // Give hover menus, message action bars, and tooltips time to mount before snapshot.
    std::thread::sleep(Duration::from_millis(120));
    Ok(())
}

fn type_keys(pid: i32, text: &str, foreground: bool) {
    let src = source();
    let mut buf = [0u16; 2];
    // Send one Unicode scalar per key event with explicit zero modifier flags so
    // a preceding shortcut (e.g. Cmd+A) never leaks modifiers into typed text.
    for ch in text.chars() {
        let units = ch.encode_utf16(&mut buf);
        // SAFETY: +1 events; `units` outlives the calls.
        unsafe {
            let d = Cf(CGEventCreateKeyboardEvent(src.0, 0, true));
            CGEventSetFlags(d.0, 0);
            CGEventKeyboardSetUnicodeString(d.0, units.len(), units.as_ptr());
            post(&d, pid, foreground);
            let u = Cf(CGEventCreateKeyboardEvent(src.0, 0, false));
            CGEventSetFlags(u.0, 0);
            CGEventKeyboardSetUnicodeString(u.0, units.len(), units.as_ptr());
            post(&u, pid, foreground);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn read_clipboard_bytes() -> Option<Vec<u8>> {
    std::process::Command::new("/usr/bin/pbpaste")
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| o.stdout)
}

fn write_clipboard_bytes(bytes: &[u8]) -> bool {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let Ok(mut child) = Command::new("/usr/bin/pbcopy")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    if let Some(mut stdin) = child.stdin.take() {
        if stdin.write_all(bytes).is_err() {
            return false;
        }
    }
    child.wait().is_ok_and(|s| s.success())
}

/// Reliably inserts non-ASCII text (e.g. Chinese/CJK) into Electron/CEF/web inputs
/// (such as Feishu search boxes) by temporarily pasting via the macOS pasteboard
/// and restoring the previous clipboard text afterwards.
fn paste_text_foreground(pid: i32, text: &str) -> bool {
    let prev = read_clipboard_bytes();

    if !write_clipboard_bytes(text.as_bytes()) {
        return false;
    }
    std::thread::sleep(Duration::from_millis(25));
    let pasted = if let Ok(combos) = keys::parse("cmd+v") {
        for c in &combos {
            press_combo(pid, c, true);
        }
        true
    } else {
        false
    };
    if pasted {
        // Give Chromium/Electron apps time to read the pasteboard before restoring it.
        std::thread::sleep(Duration::from_millis(90));
    }
    if let Some(old_bytes) = prev {
        let _ = write_clipboard_bytes(&old_bytes);
    }
    pasted
}

/// Releases any potentially held modifier keys (Cmd/Shift/Option/Control) and mouse buttons
/// so an aborted or interrupted action batch never leaves stuck keys on the user's Mac
/// (matching Skydive's `release` safety primitive).
pub fn release_all_inputs() {
    let src = source();
    // Left/Right Cmd (55, 54), Shift (56, 60), Option (58, 61), Control (59, 62).
    const MOD_KEYCODES: [u16; 8] = [55, 54, 56, 60, 58, 61, 59, 62];
    super::override_guard::notify_own_pointer_action();
    // SAFETY: +1 synthetic release events posted to HID tap with zero flags and our source tag.
    unsafe {
        for code in MOD_KEYCODES {
            let up = Cf(CGEventCreateKeyboardEvent(src.0, code, false));
            if !up.0.is_null() {
                CGEventSetFlags(up.0, 0);
                CGEventPost(kCGHIDEventTap, up.0);
            }
        }
        if let Some(pt) = cursor_location() {
            for (ty, btn) in [
                (kCGEventLeftMouseUp, 0u32),
                (kCGEventRightMouseUp, 1u32),
            ] {
                let up = Cf(CGEventCreateMouseEvent(src.0, ty, pt, btn));
                if !up.0.is_null() {
                    CGEventSetFlags(up.0, 0);
                    CGEventPost(kCGHIDEventTap, up.0);
                }
            }
        }
    }
}

/// Maps a logical macOS symbolic hotkey name (matching Skydive's `SymbolicHotKey`) to
/// `(AppleSymbolicHotKeys ID, default virtual keycode, default CGEventFlags)`.
fn symbolic_hotkey_spec(name: &str) -> Option<(u32, u16, u64)> {
    match name.trim().to_ascii_lowercase().as_str() {
        "focus_menu_bar" | "focusmenubar" => Some((7, 120, keys::FLAG_CONTROL)),
        "focus_dock" | "focusdock" => Some((8, 99, keys::FLAG_CONTROL)),
        "focus_toolbar" | "focustoolbar" => Some((10, 96, keys::FLAG_CONTROL)),
        "focus_floating_window" | "focusfloatingwindow" => Some((11, 97, keys::FLAG_CONTROL)),
        "focus_next_window" | "focusnextwindow" | "move_focus_to_next_window" => Some((27, 50, keys::FLAG_CMD)),
        "screenshot_to_clipboard" | "screenshottoclipboard" => {
            Some((29, 20, keys::FLAG_CMD | keys::FLAG_CONTROL | keys::FLAG_SHIFT))
        }
        "screenshot_region_to_clipboard" | "screenshotregiontoclipboard" => {
            Some((31, 21, keys::FLAG_CMD | keys::FLAG_CONTROL | keys::FLAG_SHIFT))
        }
        "mission_control" | "missioncontrol" => Some((32, 126, keys::FLAG_CONTROL)),
        "application_windows" | "applicationwindows" => Some((33, 125, keys::FLAG_CONTROL)),
        "show_desktop" | "showdesktop" => Some((36, 103, 0)), // F11
        "previous_input_source" | "previousinputsource" => Some((60, 49, keys::FLAG_CONTROL)),
        "next_input_source" | "nextinputsource" => Some((61, 49, keys::FLAG_CONTROL | keys::FLAG_ALT)),
        "spotlight" => Some((64, 49, keys::FLAG_CMD)),
        "space_left" | "spaceleft" => Some((79, 123, keys::FLAG_CONTROL)),
        "space_right" | "spaceright" => Some((81, 124, keys::FLAG_CONTROL)),
        _ => None,
    }
}

/// Extracts the user's real configured `(keycode, CGEventFlags)` for `hotkey_id` from
/// `com.apple.symbolichotkeys.plist` JSON, returning `None` if absent or disabled.
fn parse_symbolic_hotkey_plist(plist: &Value, hotkey_id: u32) -> Option<keys::Combo> {
    let entry = plist.get("AppleSymbolicHotKeys")?.get(&hotkey_id.to_string())?;
    if entry.get("enabled").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    let params = entry.get("value")?.get("parameters")?.as_array()?;
    let keycode = params.get(1)?.as_u64()?;
    let carbon_mods = params.get(2)?.as_u64()?;
    if keycode > 0xFFFF {
        return None;
    }
    let mut flags: u64 = 0;
    if carbon_mods & (1 << 17) != 0 {
        flags |= keys::FLAG_SHIFT;
    }
    if carbon_mods & (1 << 18) != 0 {
        flags |= keys::FLAG_CONTROL;
    }
    if carbon_mods & (1 << 19) != 0 {
        flags |= keys::FLAG_ALT;
    }
    if carbon_mods & (1 << 20) != 0 {
        flags |= keys::FLAG_CMD;
    }
    Some(keys::Combo { code: keycode as u16, flags, ch: None })
}

fn lookup_symbolic_hotkey(name: &str) -> Result<keys::Combo> {
    let (id, def_code, def_flags) = symbolic_hotkey_spec(name).ok_or_else(|| {
        anyhow!("unsupported symbolic hotkey `{name}`; use one of focus_next_window, focus_menu_bar, focus_dock, focus_toolbar, focus_floating_window, screenshot_to_clipboard, screenshot_region_to_clipboard, mission_control, application_windows, show_desktop, previous_input_source, next_input_source, spotlight, space_left, space_right")
    })?;
    if let Some(home) = std::env::var_os("HOME") {
        let plist_path = std::path::PathBuf::from(home).join("Library/Preferences/com.apple.symbolichotkeys.plist");
        if plist_path.exists() {
            if let Ok(out) = std::process::Command::new("/usr/bin/plutil")
                .args(["-convert", "json", "-o", "-"])
                .arg(&plist_path)
                .output()
            {
                if out.status.success() {
                    if let Ok(parsed) = serde_json::from_slice::<Value>(&out.stdout) {
                        if let Some(combo) = parse_symbolic_hotkey_plist(&parsed, id) {
                            return Ok(combo);
                        }
                    }
                }
            }
        }
    }
    Ok(keys::Combo { code: def_code, flags: def_flags, ch: None })
}

pub fn run_symbolic_hotkey(name: &str) -> Result<String> {
    let combo = lookup_symbolic_hotkey(name)?;
    press_combo(0, &combo, true);
    Ok(format!("triggered symbolic hotkey `{name}`"))
}

fn press_combo(pid: i32, combo: &keys::Combo, foreground: bool) {
    let src = source();
    // SAFETY: +1 events, posted then released.
    unsafe {
        let d = Cf(CGEventCreateKeyboardEvent(src.0, combo.code, true));
        CGEventSetFlags(d.0, combo.flags);
        post(&d, pid, foreground);
        std::thread::sleep(Duration::from_millis(15));
        let u = Cf(CGEventCreateKeyboardEvent(src.0, combo.code, false));
        CGEventSetFlags(u.0, combo.flags);
        post(&u, pid, foreground);
    }
    std::thread::sleep(Duration::from_millis(30));
}

fn scroll_at(pid: i32, at: CGPoint, direction: &str, amount: i32, foreground: bool) -> Result<()> {
    let n = amount.clamp(1, 50);
    let (v, h) = match direction {
        "up" => (n, 0),
        "down" => (-n, 0),
        "left" => (0, n),
        "right" => (0, -n),
        other => bail!("direction must be up, down, left or right, not `{other}`"),
    };
    if foreground {
        own_point(pid, at)?;
    }
    let src = source();
    // SAFETY: +1 event, posted then released.
    unsafe {
        let e = Cf(CGEventCreateScrollWheelEvent2(src.0, kCGScrollEventUnitLine, 2, v, h, 0));
        CGEventSetLocation(e.0, at);
        post(&e, pid, foreground);
    }
    Ok(())
}

fn drag(pid: i32, from: CGPoint, to: CGPoint) -> Result<()> {
    // Only validate `from` belongs to the target window: moving or resizing a window by dragging
    // its title bar or edge necessarily ends at a destination coordinate outside its old bounds.
    own_point(pid, from)?;
    let src = source();
    // SAFETY: +1 events, posted then released.
    unsafe {
        let mv = Cf(CGEventCreateMouseEvent(src.0, kCGEventMouseMoved, from, 0));
        post(&mv, pid, true);
        std::thread::sleep(Duration::from_millis(50));
        let d = Cf(CGEventCreateMouseEvent(src.0, kCGEventLeftMouseDown, from, 0));
        post(&d, pid, true);
        std::thread::sleep(Duration::from_millis(40));
        for i in 1..=12 {
            let f = i as f64 / 12.0;
            let p = CGPoint { x: from.x + (to.x - from.x) * f, y: from.y + (to.y - from.y) * f };
            let e = Cf(CGEventCreateMouseEvent(src.0, kCGEventLeftMouseDragged, p, 0));
            post(&e, pid, true);
            std::thread::sleep(Duration::from_millis(16));
        }
        let u = Cf(CGEventCreateMouseEvent(src.0, kCGEventLeftMouseUp, to, 0));
        post(&u, pid, true);
    }
    Ok(())
}

/// Selects all text of the app's focused text control.
fn select_all_text(pid: i32) -> bool {
    let Some(el) = attr(&app_element(pid), "AXFocusedUIElement") else { return false };
    if !settable(&el, "AXSelectedTextRange") {
        return false;
    }
    let Some(n) = attr(&el, "AXNumberOfCharacters").and_then(|v| number(v.0)) else { return false };
    let range = CFRange { location: 0, length: n as CFIndex };
    // SAFETY: range matches kAXValueCFRangeType; the value is +1 and owned.
    let Some(v) = Cf::owned(unsafe { AXValueCreate(kAXValueCFRangeType, &range as *const CFRange as *const std::ffi::c_void) }) else { return false };
    set_attr(&el, "AXSelectedTextRange", v.0) == kAXErrorSuccess
}

/// AXMenuItemCmdModifiers bits: cmd is implied unless NO_CMD is set.
const MENU_SHIFT: i64 = 1;
const MENU_OPTION: i64 = 2;
const MENU_CONTROL: i64 = 4;
const MENU_NO_CMD: i64 = 8;

/// Presses the enabled menu item whose shortcut is `combo`. Returns its title.
fn menu_shortcut(pid: i32, combo: &keys::Combo) -> Option<String> {
    let ch = combo.ch?;
    let want = (if combo.flags & keys::FLAG_SHIFT != 0 { MENU_SHIFT } else { 0 })
        | (if combo.flags & keys::FLAG_ALT != 0 { MENU_OPTION } else { 0 })
        | (if combo.flags & keys::FLAG_CONTROL != 0 { MENU_CONTROL } else { 0 });
    let bar = attr(&app_element(pid), "AXMenuBar")?;
    let mut stack: Vec<(Cf, usize)> = vec![(bar, 0)];
    let mut seen = 0;
    while let Some((el, depth)) = stack.pop() {
        seen += 1;
        if seen > 3000 {
            break;
        }
        if depth > 6 {
            continue;
        }
        let item_ch = attr_string(&el, "AXMenuItemCmdChar").filter(|c| !c.is_empty());
        if let Some(c) = item_ch {
            let mods = attr(&el, "AXMenuItemCmdModifiers").and_then(|v| number(v.0)).unwrap_or(0.0) as i64;
            if mods & MENU_NO_CMD == 0 && (mods & 7) == want && c.chars().next().map(|c| c.to_ascii_uppercase()) == Some(ch) {
                let enabled = attr(&el, "AXEnabled").and_then(|v| boolean(v.0)).unwrap_or(true);
                // A background app's menu isn't validated: its disabled
                // items "press" without doing anything.
                if enabled && perform(&el, "AXPress") == kAXErrorSuccess {
                    return Some(attr_string(&el, "AXTitle").unwrap_or_else(|| c.clone()));
                }
            }
        }
        if let Some(children) = attr(&el, "AXChildren") {
            for c in items(children.0).into_iter().rev() {
                if let Some(c) = Cf::retained(c) {
                    stack.push((c, depth + 1));
                }
            }
        }
    }
    None
}

/// Presses (or selects) an element the accessibility way, in the
/// background. `None` when it has no such action.
fn press(el: &Cf, button: &str, count: u32) -> Result<Option<String>> {
    let acts = match actions(el) {
        Ok(a) => a,
        Err(kAXErrorInvalidUIElement) => return Err(ax_err(kAXErrorInvalidUIElement)),
        Err(_) => Vec::new(),
    };
    let pick = match (button, count) {
        ("left", 1) => ["AXPress", "AXConfirm", "AXPick", "AXOpen"].into_iter().find(|a| acts.iter().any(|x| x == a)),
        ("right", 1) => acts.iter().any(|x| x == "AXShowMenu").then_some("AXShowMenu"),
        _ => None,
    };
    if let Some(a) = pick {
        match perform(el, a) {
            kAXErrorSuccess => return Ok(Some(format!("performed {a} on"))),
            kAXErrorInvalidUIElement => return Err(ax_err(kAXErrorInvalidUIElement)),
            _ => {}
        }
    }
    // Selectable rows: select instead of pressing, when that sticks (some
    // apps accept the write and ignore it).
    if button == "left" && count == 1 && settable(el, "AXSelected") && set_attr(el, "AXSelected", unsafe { kCFBooleanTrue }) == kAXErrorSuccess {
        std::thread::sleep(Duration::from_millis(80));
        if attr(el, "AXSelected").and_then(|v| boolean(v.0)) == Some(true) {
            return Ok(Some("selected".into()));
        }
    }
    Ok(None)
}

/// The app's element at a screen point.
fn hit_test(pid: i32, at: CGPoint) -> Option<Cf> {
    let app = app_element(pid);
    let mut out: AXUIElementRef = std::ptr::null();
    // SAFETY: live app element; out receives a +1 reference.
    let err = unsafe { AXUIElementCopyElementAtPosition(app.0, at.x as f32, at.y as f32, &mut out) };
    (err == kAXErrorSuccess).then(|| Cf::owned(out)).flatten()
}

// ---------- actions ----------

fn num(args: &Value, k: &str) -> Option<f64> {
    args.get(k).and_then(Value::as_f64)
}

fn flag(args: &Value, k: &str) -> bool {
    args.get(k).and_then(Value::as_bool).unwrap_or(false)
}

/// Where a tool acts: an element of the latest state, a screen-space logical point, or a window screenshot point.
fn locate(states: &States, t: &Target, args: &Value) -> Result<(Option<Cf>, CGPoint)> {
    match (args.get("element").and_then(Value::as_u64), num(args, "x"), num(args, "y")) {
        (Some(n), None, None) => {
            let (el, rect) = states.element(t, n)?;
            let r = rect.or_else(|| frame(el)).ok_or_else(|| anyhow!("element {n} has no position"))?;
            Ok((Some(el.clone()), center(r)))
        }
        (None, Some(x), Some(y)) => {
            if args.get("coord_space").and_then(Value::as_str) == Some("screen") {
                Ok((None, States::screen_point(x, y)?))
            } else {
                Ok((None, states.to_screen(t, x, y)?))
            }
        }
        _ => bail!("pass either `element` or both `x` and `y`"),
    }
}

fn point_arg(states: &States, t: &Target, v: Option<&Value>, what: &str) -> Result<CGPoint> {
    let v = v.ok_or_else(|| anyhow!("`{what}` is required"))?;
    locate(states, t, v).map(|(_, p)| p).with_context(|| format!("`{what}`"))
}

/// The name an action's element goes by on screen (its title, description or
/// value), for the indicator (ui.rs); None for a point or a nameless element.
pub fn target_name(states: &States, t: &Target, args: &Value) -> Option<String> {
    let n = args.get("element").and_then(Value::as_u64)?;
    let (el, _) = states.element(t, n).ok()?;
    ["AXTitle", "AXDescription", "AXValue"]
        .iter()
        .filter_map(|a| attr_string(el, a))
        .map(|s| s.trim().to_string())
        .find(|s| !s.is_empty())
        .map(|s| if s.chars().count() > 30 { format!("{}…", s.chars().take(29).collect::<String>()) } else { s })
}

/// The screen rectangle an action works on, for the outline (ui.rs): the
/// element's frame, or a small square around a point.
pub fn target_rect(states: &States, t: &Target, tool: &str, args: &Value) -> Option<CGRect> {
    let point_rect = |p: CGPoint| CGRect { origin: CGPoint { x: p.x - 14.0, y: p.y - 14.0 }, size: CGSize { width: 28.0, height: 28.0 } };
    let of = |v: &Value| -> Option<CGRect> {
        if let Some(n) = v.get("element").and_then(Value::as_u64) {
            let (el, rect) = states.element(t, n).ok()?;
            return rect.or_else(|| frame(el));
        }
        let (x, y) = (num(v, "x")?, num(v, "y")?);
        if v.get("coord_space").and_then(Value::as_str) == Some("screen") {
            States::screen_point(x, y).ok().map(point_rect)
        } else {
            states.to_screen(t, x, y).ok().map(point_rect)
        }
    };
    match tool {
        "computer_click" | "computer_move" | "computer_type" | "computer_scroll" | "computer_set_value" | "computer_action" => of(args),
        "computer_drag" => args.get("from").and_then(of),
        _ => None,
    }
}

/// Runs one action tool. Returns a note on how it was done.
/// `before_foreground` runs before anything takes the real pointer,
/// keyboard or front window (wait_for_person).
pub fn act(states: &mut States, t: &Target, tool: &str, args: &Value, before_foreground: &dyn Fn() -> Result<()>) -> Result<String> {
    FOREGROUND_LOST.store(false, std::sync::atomic::Ordering::SeqCst);
    let r = act_inner(states, t, tool, args, before_foreground);
    if FOREGROUND_LOST.swap(false, std::sync::atomic::Ordering::SeqCst) {
        bail!("not_target: {} was no longer in front, so the rest of the input was not sent; call computer_get_state", t.app.name);
    }
    r
}

/// Shortcuts the system acts on, whatever app is in front: switching apps,
/// Spotlight, Force Quit, Spaces.
fn system_shortcut(c: &keys::Combo) -> bool {
    const TAB: u16 = 48;
    const SPACE: u16 = 49;
    const ESC: u16 = 53;
    let cmd = c.flags & keys::FLAG_CMD != 0;
    let ctrl = c.flags & keys::FLAG_CONTROL != 0;
    (cmd && (c.code == TAB || c.code == SPACE))
        || (ctrl && c.code == SPACE)
        || (cmd && c.flags & keys::FLAG_ALT != 0 && c.code == ESC)
        || (ctrl && (123..=126).contains(&c.code))
}

fn act_inner(states: &mut States, t: &Target, tool: &str, args: &Value, before_foreground: &dyn Fn() -> Result<()>) -> Result<String> {
    need_accessibility()?;
    let pid = t.app.pid;
    let fg = flag(args, "foreground");
    let win = states.window(t);
    match tool {
        "computer_click" => {
            let button = args.get("button").and_then(Value::as_str).unwrap_or("left");
            let count = args
                .get("count")
                .or_else(|| args.get("clicks"))
                .and_then(Value::as_u64)
                .unwrap_or_else(|| if flag(args, "double") { 2 } else { 1 }) as u32;
            let mod_flags = parse_click_modifiers(args)?;
            let (el, at) = locate(states, t, args)?;
            if !fg && mod_flags == 0 {
                if let Some(el) = &el {
                    if let Some(done) = press(el, button, count)? {
                        return Ok(done);
                    }
                } else if let Some(hit) = hit_test(pid, at) {
                    // A point: press what is there, walking up to its control.
                    let mut cur = Some(hit);
                    for _ in 0..6 {
                        let Some(e) = cur else { break };
                        if let Some(done) = press(&e, button, count)? {
                            let role = attr_string(&e, "AXRole").unwrap_or_default();
                            return Ok(format!("{done} the {} at that point", short_role(&role, None)));
                        }
                        cur = attr(&e, "AXParent");
                    }
                }
            }
            let effective_fg = fg || mod_flags != 0;
            if effective_fg {
                before_foreground()?;
                activate(t, win.as_ref());
            }
            mouse_click(pid, at, button, count, mod_flags, effective_fg)?;
            Ok(format!(
                "{} {button} click{}{} at ({:.0}, {:.0}) screen points{}",
                if effective_fg { "foreground" } else { "background" },
                if count > 1 { format!(" x{count}") } else { String::new() },
                if mod_flags != 0 { " with modifiers" } else { "" },
                at.x,
                at.y,
                if effective_fg { "" } else { "; if nothing changed, retry with foreground: true" }
            ))
        }
        "computer_move" => {
            let (_, at) = locate(states, t, args)?;
            before_foreground()?;
            activate(t, win.as_ref());
            mouse_move(pid, at)?;
            Ok(format!("hovered at ({:.0}, {:.0}) screen points", at.x, at.y))
        }
        "computer_type" => {
            let text = args.get("text").and_then(Value::as_str).ok_or_else(|| anyhow!("`text` is required"))?;
            let via_keys = args.get("via").and_then(Value::as_str) == Some("keys");
            let clear = flag(args, "clear");
            let submit = flag(args, "submit");
            let elem_target = match args.get("element").and_then(Value::as_u64) {
                Some(n) => {
                    let (el, rect) = states.element(t, n)?;
                    Some((el.clone(), rect.or_else(|| frame(el))))
                }
                None => None,
            };

            if !via_keys && !fg {
                let target = match &elem_target {
                    Some((el, _)) => {
                        let e = set_attr(el, "AXFocused", unsafe { kCFBooleanTrue });
                        if e == kAXErrorInvalidUIElement {
                            return Err(ax_err(e));
                        }
                        Some(el.clone())
                    }
                    None => attr(&app_element(pid), "AXFocusedUIElement"),
                };
                if let Some(el) = &target {
                    let inserted = if clear && settable(el, "AXValue") {
                        let s = Cf::str(text);
                        set_attr(el, "AXValue", s.0) == kAXErrorSuccess
                    } else if settable(el, "AXSelectedText") && (!clear || select_all_text(pid)) {
                        let s = Cf::str(text);
                        set_attr(el, "AXSelectedText", s.0) == kAXErrorSuccess
                    } else {
                        false
                    };
                    if inserted {
                        if submit {
                            std::thread::sleep(Duration::from_millis(50));
                            if let Ok(combos) = keys::parse("return") {
                                for c in &combos {
                                    press_combo(pid, c, false);
                                }
                            }
                            return Ok(format!(
                                "{} (accessibility) and pressed return",
                                if clear { "replaced the text" } else { "inserted the text at the cursor" }
                            ));
                        }
                        return Ok(format!(
                            "{} (accessibility); if the app ignored it, retry with via: \"keys\"",
                            if clear { "replaced the text" } else { "inserted the text at the cursor" }
                        ));
                    }
                }
            }

            if fg {
                before_foreground()?;
                activate(t, win.as_ref());
            }

            // Focus target element *after* activating the window so foreground
            // activation doesn't revert first-responder focus (e.g. split panes).
            // In foreground mode, ALWAYS physically click the element rect when known
            // (matching Skydive): Electron/CEF search boxes often report AXFocused=true
            // on a wrapper container while the inner <input> has no caret yet.
            if let Some((el, rect)) = &elem_target {
                let e = set_attr(el, "AXFocused", unsafe { kCFBooleanTrue });
                if e == kAXErrorInvalidUIElement {
                    return Err(ax_err(e));
                }
                if fg {
                    if let Some(r) = rect {
                        mouse_click(pid, center(*r), "left", 1, 0, true)?;
                        std::thread::sleep(Duration::from_millis(45));
                    }
                }
            }

            if clear {
                if !fg && select_all_text(pid) {
                    if let Ok(combos) = keys::parse("delete") {
                        for c in &combos {
                            press_combo(pid, c, false);
                        }
                    }
                } else {
                    if let Ok(combos) = keys::parse("cmd+a") {
                        for c in &combos {
                            press_combo(pid, c, fg);
                        }
                    }
                    std::thread::sleep(Duration::from_millis(35));
                    if let Ok(combos) = keys::parse("delete") {
                        for c in &combos {
                            press_combo(pid, c, fg);
                        }
                    }
                }
                std::thread::sleep(Duration::from_millis(35));
            }

            let used_paste = fg && !via_keys && !text.is_ascii() && paste_text_foreground(pid, text);
            if !used_paste {
                type_keys(pid, text, fg);
            }
            if submit {
                std::thread::sleep(Duration::from_millis(60));
                if let Ok(combos) = keys::parse("return") {
                    for c in &combos {
                        press_combo(pid, c, fg);
                    }
                }
            }
            Ok(format!(
                "{}{} {} characters{}{}",
                if clear { "cleared and " } else { "" },
                if used_paste { "pasted" } else { "typed" },
                text.chars().count(),
                if submit { " and pressed return" } else { "" },
                if fg { " (foreground)" } else { "" }
            ))
        }
        "computer_hotkey" => {
            let name = args
                .get("name")
                .or_else(|| args.get("hotkey"))
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("`name` is required, e.g. \"space_right\" or \"next_input_source\""))?;
            before_foreground()?;
            run_symbolic_hotkey(name)
        }
        "computer_key" => {
            let spec = args
                .get("keys")
                .or_else(|| args.get("key"))
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow!("`keys` is required, e.g. \"cmd+l\""))?;
            let combos = keys::parse(spec)?;
            if fg {
                if combos.iter().any(system_shortcut) {
                    bail!("system_shortcut: `{spec}` includes a shortcut the system acts on (switching apps, Spotlight, Force Quit, Spaces); use computer_open_app to change apps");
                }
                before_foreground()?;
                activate(t, win.as_ref());
            }
            let mut via_menu = Vec::new();
            for c in &combos {
                // Select all in a text control, the accessibility way.
                if !fg && c.code == 0 && c.flags == keys::FLAG_CMD && select_all_text(pid) {
                    via_menu.push("select all text".to_string());
                    continue;
                }
                // Shortcuts reach a background app only through its menu.
                if !fg && c.flags & keys::FLAG_CMD != 0 {
                    if let Some(item) = menu_shortcut(pid, c) {
                        via_menu.push(item);
                        std::thread::sleep(Duration::from_millis(60));
                        continue;
                    }
                }
                press_combo(pid, c, fg);
            }
            let menu = if via_menu.is_empty() { String::new() } else { format!(" (done in the background: {})", via_menu.join(", ")) };
            let sent_keys = via_menu.len() < combos.len();
            Ok(format!(
                "pressed {spec}{menu}{}",
                if fg {
                    " (foreground)"
                } else if sent_keys {
                    "; key events went to the app in the background: if nothing changed, retry with foreground: true"
                } else {
                    ""
                }
            ))
        }
        "computer_scroll" => {
            let direction = args.get("direction").and_then(Value::as_str).unwrap_or("down");
            let amount = args.get("amount").and_then(Value::as_i64).unwrap_or(3) as i32;
            let at = if args.get("element").is_some() || args.get("x").is_some() {
                locate(states, t, args)?.1
            } else {
                states.state(t).and_then(|s| s.win_rect).map(center).ok_or_else(|| anyhow!("call computer_get_state first"))?
            };
            if fg {
                before_foreground()?;
                activate(t, win.as_ref());
            }
            scroll_at(pid, at, direction, amount, fg)?;
            Ok(format!("scrolled {direction} {amount}"))
        }
        "computer_drag" => {
            let from = point_arg(states, t, args.get("from"), "from")?;
            let to = point_arg(states, t, args.get("to"), "to")?;
            before_foreground()?;
            activate(t, win.as_ref());
            drag(pid, from, to)?;
            Ok("dragged (foreground: dragging moves the real pointer)".into())
        }
        "computer_clipboard" => {
            let action = args.get("action").and_then(Value::as_str).unwrap_or("read").trim().to_ascii_lowercase();
            match action.as_str() {
                "read" | "get" => {
                    let bytes = read_clipboard_bytes().unwrap_or_default();
                    let text = String::from_utf8_lossy(&bytes);
                    let trimmed = text.trim();
                    if trimmed.is_empty() {
                        Ok("clipboard is empty".into())
                    } else {
                        let total = trimmed.chars().count();
                        let snippet: String = trimmed.chars().take(4000).collect();
                        let suffix = if total > 4000 { "… (truncated)" } else { "" };
                        Ok(format!("clipboard ({total} chars): {snippet}{suffix}"))
                    }
                }
                "write" | "set" => {
                    let text = args
                        .get("text")
                        .and_then(Value::as_str)
                        .ok_or_else(|| anyhow!("`text` is required for computer_clipboard write"))?;
                    if !write_clipboard_bytes(text.as_bytes()) {
                        bail!("failed to write to macOS clipboard");
                    }
                    Ok(format!("copied {} chars to clipboard", text.chars().count()))
                }
                other => bail!("computer_clipboard `action` must be \"read\" or \"write\", not `{other}`"),
            }
        }
        "computer_set_value" => {
            let n = args.get("element").and_then(Value::as_u64).ok_or_else(|| anyhow!("`element` is required"))?;
            let value = args.get("value").ok_or_else(|| anyhow!("`value` is required"))?;
            let (el, _) = states.element(t, n)?;
            let current_is_number = attr(el, "AXValue").is_some_and(|v| is_number(v.0));
            let cf = match value {
                Value::Number(x) => Cf::f64(x.as_f64().unwrap_or(0.0)),
                Value::Bool(b) => Cf::f64(if *b { 1.0 } else { 0.0 }),
                Value::String(s) if current_is_number && s.trim().parse::<f64>().is_ok() => Cf::f64(s.trim().parse().unwrap_or(0.0)),
                Value::String(s) => Cf::str(s),
                _ => bail!("`value` must be a string, number or boolean"),
            };
            if !settable(el, "AXValue") {
                bail!("element {n}'s value can't be set; click it and use computer_type instead");
            }
            let e = set_attr(el, "AXValue", cf.0);
            if e != kAXErrorSuccess {
                return Err(ax_err(e));
            }
            Ok("set the value".into())
        }
        "computer_action" => {
            let n = args.get("element").and_then(Value::as_u64).ok_or_else(|| anyhow!("`element` is required"))?;
            let action = args.get("action").and_then(Value::as_str).ok_or_else(|| anyhow!("`action` is required"))?;
            let (el, _) = states.element(t, n)?;
            let acts = actions(el).map_err(ax_err)?;
            if !acts.iter().any(|a| a == action) {
                bail!("element {n} doesn't support {action}; it supports: {}", if acts.is_empty() { "nothing".into() } else { acts.join(", ") });
            }
            let e = perform(el, action);
            if e != kAXErrorSuccess {
                return Err(ax_err(e));
            }
            Ok(format!("performed {action}"))
        }
        other => bail!("unknown computer tool `{other}`"),
    }
}

/// Starts or activates an app; returns it once it has a window (or after a wait).
pub fn open_app(bundle_id: &str) -> Result<AppInfo> {
    let st = std::process::Command::new("/usr/bin/open").args(["-b", bundle_id]).output().context("open")?;
    if !st.status.success() {
        bail!("could not open {bundle_id}: {}", String::from_utf8_lossy(&st.stderr).trim());
    }
    let start = Instant::now();
    loop {
        if let Some(a) = running_apps().into_iter().find(|a| a.bundle_id.eq_ignore_ascii_case(bundle_id)) {
            std::thread::sleep(Duration::from_millis(300));
            return Ok(a);
        }
        if start.elapsed() > Duration::from_secs(10) {
            bail!("{bundle_id} started but shows no window yet; call computer_list_apps again shortly");
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[cfg(test)]
mod person_tests {
    use super::*;

    #[test]
    fn system_shortcuts_are_refused_in_the_foreground() {
        let sys = |spec: &str| keys::parse(spec).unwrap().iter().any(system_shortcut);
        for spec in ["cmd+tab", "cmd+space", "ctrl+space", "cmd+alt+escape", "ctrl+left", "ctrl+up", "a cmd+tab b"] {
            assert!(sys(spec), "{spec}");
        }
        for spec in ["cmd+l", "tab", "space", "escape", "shift+tab", "cmd+a", "left", "alt+left"] {
            assert!(!sys(spec), "{spec}");
        }
    }

    #[test]
    fn the_persons_own_input_holds_a_foreground_action() {
        assert!(person_quiet(5.0, None));
        assert!(!person_quiet(0.4, None));
        // The last input was this helper's own click.
        assert!(person_quiet(0.4, Some(0.45)));
        // The person moved the mouse after it.
        assert!(!person_quiet(0.4, Some(3.0)));
    }

    #[test]
    fn dock_layer20_overlay_does_not_block_other_apps() {
        assert!(is_non_blocking_overlay(31586, 643, 20, "Dock", Some("com.apple.dock")));
        assert!(is_non_blocking_overlay(31586, 643, 20, "", Some("com.apple.dock")));
        // Targeting the Dock itself does not skip its own window.
        assert!(!is_non_blocking_overlay(643, 643, 20, "Dock", Some("com.apple.dock")));
        // Normal apps, Spotlight, and menubar windows still block clicks.
        assert!(!is_non_blocking_overlay(31586, 93717, 0, "CodeAny", Some("ai.codeany.desktop")));
        assert!(!is_non_blocking_overlay(31586, 167, 24, "Menubar", None));
        assert!(!is_non_blocking_overlay(31586, 700, 23, "Spotlight", Some("com.apple.Spotlight")));
    }

    #[test]
    fn clip_multiline_collapses_blank_lines_and_preserves_tail() {
        let terminal = "\n\n  >_ OpenAI Codex (v0.174.0)\n     ~/code/codeany\n\n\n\n\n\n\n\n\n\n\n\n› 帮我画个小猫咪\n• Working (2s)\n\n";
        let clipped = clip_multiline(terminal);
        assert!(clipped.contains("OpenAI Codex"));
        assert!(clipped.contains("› 帮我画个小猫咪"));
        assert!(clipped.contains("• Working (2s)"));
        assert!(!clipped.contains("\\n\\n\\n"));

        let long_body = format!("HEADER_START\n{}\nTAIL_PROMPT_END", "a".repeat(600));
        let clipped_long = clip_multiline(&long_body);
        assert!(clipped_long.starts_with("HEADER_START"));
        assert!(clipped_long.contains(" … "));
        assert!(clipped_long.ends_with("TAIL_PROMPT_END"));
    }

    #[test]
    fn imageio_resize_encodes_valid_jpeg() {
        // 1x1 PNG -> ImageIO thumbnail -> valid JPEG bytes.
        let tiny_png = base64::engine::general_purpose::STANDARD
            .decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==")
            .unwrap();
        let (jpg, w, h) = resize_jpeg_in_memory(&tiny_png, MAX_IMAGE_EDGE, 0.72).expect("imageio resize");
        assert!(!jpg.is_empty());
        assert_eq!((w, h), (1, 1));
    }

    #[test]
    fn parses_macos_symbolic_hotkeys_and_modifiers() {
        let plist = json!({
            "AppleSymbolicHotKeys": {
                "64": { "enabled": true, "value": { "parameters": [32, 49, 1048576] } },
                "79": { "enabled": true, "value": { "parameters": [65535, 123, 262144] } },
                "60": { "enabled": false, "value": { "parameters": [32, 49, 262144] } }
            }
        });
        let spot = parse_symbolic_hotkey_plist(&plist, 64).unwrap();
        assert_eq!(spot.code, 49);
        assert_eq!(spot.flags, keys::FLAG_CMD);

        let left = parse_symbolic_hotkey_plist(&plist, 79).unwrap();
        assert_eq!(left.code, 123);
        assert_eq!(left.flags, keys::FLAG_CONTROL);

        assert!(parse_symbolic_hotkey_plist(&plist, 60).is_none());
        assert_eq!(symbolic_hotkey_spec("space_right").map(|t| t.0), Some(81));
        assert_eq!(symbolic_hotkey_spec("next_input_source").map(|t| t.0), Some(61));
        assert_eq!(symbolic_hotkey_spec("focus_next_window").map(|t| t.0), Some(27));
        assert_eq!(symbolic_hotkey_spec("focus_menu_bar").map(|t| t.0), Some(7));
        assert_eq!(symbolic_hotkey_spec("screenshot_to_clipboard").map(|t| t.0), Some(29));
        assert!(symbolic_hotkey_spec("unknown_key").is_none());

        assert_eq!(parse_click_modifiers(&json!({})).unwrap(), 0);
        assert_eq!(
            parse_click_modifiers(&json!({"modifiers": ["cmd", "shift"]})).unwrap(),
            keys::FLAG_CMD | keys::FLAG_SHIFT
        );
        assert_eq!(
            parse_click_modifiers(&json!({"modifiers": "option+ctrl"})).unwrap(),
            keys::FLAG_ALT | keys::FLAG_CONTROL
        );
        assert!(parse_click_modifiers(&json!({"modifiers": ["bogus"]})).is_err());
    }
}
