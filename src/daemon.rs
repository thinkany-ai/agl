//! The local daemon: owns the session manager, serves the local WebSocket API
//! on 127.0.0.1 for the CLI and embedding apps, and keeps the outbound link
//! to a hub.
//!
//! Local clients authenticate with the token in `$AGL_HOME/daemon.json`
//! (0600, same user only) via `?token=` or `Authorization: Bearer`. A request
//! carrying a valid token may come from a browser/webview (Origin allowed);
//! without one, browsers are always refused.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, Context, Result};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc, Notify};

use crate::agents;
use crate::config::{self, Config};
use crate::protocol::{MachineInfo, WireMsg, PROTOCOL, VERSION};
use crate::session::{ConfigureParams, CreateParams, Manager, Origin, SessionMeta, TurnParams, LOCAL_ONLY_CREATE_FIELDS};

pub struct Daemon {
    pub mgr: Arc<Manager>,
    pub tools: crate::machine::Runtime,
    pub auth_login: Arc<agents::auth::AuthLoginManager>,
    /// Link status per hub URL.
    pub hub_status: Mutex<std::collections::HashMap<String, String>>,
    /// Bumped whenever the hub configuration changes.
    pub reload: tokio::sync::watch::Sender<u64>,
    pub shutdown: Notify,
    pub token: String,
    pub port: Mutex<u16>,
}

/// `reload`'s value once the daemon stops: the hub links end
/// (link::supervise) and no reload follows.
pub const STOPPING: u64 = u64::MAX;

impl Daemon {
    /// Bumps `reload` (the hub configuration changed), unless stopping.
    pub fn bump_reload(&self) {
        self.reload.send_modify(|g| {
            if *g != STOPPING {
                *g += 1;
            }
        });
    }

    pub fn is_stopping(&self) -> bool {
        *self.reload.borrow() == STOPPING
    }
}

#[derive(Default)]
pub struct DaemonOptions {
    /// 0 = pick a free port (written to daemon.json).
    pub port: Option<u16>,
    /// Exit when this process dies (sidecar mode).
    pub parent_pid: Option<u32>,
    /// Use this token instead of a random one.
    pub token: Option<String>,
}

pub async fn run(cfg: Config, opts: DaemonOptions) -> Result<()> {
    let sidecar = opts.parent_pid.is_some();
    let started = start(cfg, opts).await?;
    // Machine-readable line for sidecar hosts that read our stdout. Anywhere
    // else stdout is daemon.log, so the token stays in daemon.json (0600).
    let mut info = started.info.clone();
    if !sidecar {
        if let Some(o) = info.as_object_mut() {
            o.remove("token");
        }
    }
    println!("{info}");
    let d = started.daemon.clone();
    let lock = started.lock;
    let serve = axum::serve(started.listener, started.app).with_graceful_shutdown(async move {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = d.shutdown.notified() => {}
            _ = terminate() => {}
        }
        d.tools.executions.shutdown().await;
    });
    serve.await?;
    stop(&started.daemon, started.tasks).await;
    drop(lock);
    Ok(())
}

/// A daemon serving inside the host's own process and tokio runtime
/// ([`spawn_embedded`]). Its local API is on `127.0.0.1:port` with `token`,
/// as for a separate daemon, and `daemon.json` in the home says so.
pub struct EmbeddedDaemon {
    pub port: u16,
    pub token: String,
    daemon: Arc<Daemon>,
    lock: HomeLock,
    serve: tokio::task::JoinHandle<()>,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl EmbeddedDaemon {
    /// Turns running, starting, waiting or queued, plus running executions:
    /// what [`shutdown`](Self::shutdown) would end.
    pub fn busy(&self) -> usize {
        let list = self.daemon.mgr.list();
        list.iter().filter(|m| !crate::session::is_idle(m)).count() + self.daemon.tools.executions.busy_counts(&Origin::Local).0
    }

    /// Whether the local API is still serving (false after a
    /// `daemon.shutdown` request or a failure).
    pub fn is_running(&self) -> bool {
        !self.serve.is_finished()
    }

    /// Stops it: hub links, then executions and agent sessions (ending their
    /// turns), and removes `daemon.json`.
    pub async fn shutdown(self) {
        self.daemon.shutdown.notify_one();
        let _ = self.serve.await;
        stop(&self.daemon, self.tasks).await;
        // The home is free once everything above has ended.
        drop(self.lock);
    }
}

/// Starts a daemon inside the caller's tokio runtime and returns once it
/// listens. For apps that host agl in their own process instead of running
/// the `daemon` command (set the brand first). One daemon per home still
/// holds: this fails while another process serves the same home.
pub async fn spawn_embedded(cfg: Config, opts: DaemonOptions) -> Result<EmbeddedDaemon> {
    let started = start(cfg, opts).await?;
    let d = started.daemon.clone();
    let serve = tokio::spawn(async move {
        let stopped = d.clone();
        let r = axum::serve(started.listener, started.app)
            .with_graceful_shutdown(async move {
                stopped.shutdown.notified().await;
                stopped.tools.executions.shutdown().await;
            })
            .await;
        if let Err(e) = r {
            eprintln!("{} daemon: {e:#}", crate::brand::get().display_name);
        }
    });
    Ok(EmbeddedDaemon { port: started.port, token: started.daemon.token.clone(), daemon: started.daemon, lock: started.lock, serve, tasks: started.tasks })
}

struct Started {
    daemon: Arc<Daemon>,
    /// Held while this daemon serves its home ([`HomeLock`]).
    lock: HomeLock,
    listener: tokio::net::TcpListener,
    app: Router,
    port: u16,
    info: Value,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

/// Homes a daemon serves in this process (an embedding host could start
/// two; daemon.json's pid check only tells other processes apart).
static SERVING: Mutex<Vec<std::path::PathBuf>> = Mutex::new(Vec::new());

async fn start(cfg: Config, opts: DaemonOptions) -> Result<Started> {
    STARTED_AT.get_or_init(crate::protocol::now_ms);
    let name = &crate::brand::get().display_name;
    let explicit_port = opts.port.is_some();
    let port = opts.port.unwrap_or(cfg.port);
    std::fs::create_dir_all(config::home())?;
    {
        let mut serving = SERVING.lock().unwrap();
        if serving.contains(&config::home()) {
            anyhow::bail!("a {name} daemon is already running in this process for {}", config::home().display());
        }
        serving.push(config::home());
    }
    let started = start_serving(cfg, opts, name, explicit_port, port).await;
    if started.is_err() {
        SERVING.lock().unwrap().retain(|h| *h != config::home());
    }
    started
}

async fn start_serving(cfg: Config, opts: DaemonOptions, name: &str, explicit_port: bool, port: u16) -> Result<Started> {
    // One daemon per AGL_HOME. The lock makes it hold when two start at the
    // same moment (each would read daemon.json before the other wrote it).
    let lock = match HomeLock::acquire(&config::home(), HOME_LOCK_WAIT).await? {
        Some(lock) => lock,
        None => {
            let pid = running_pid().map(|p| format!(" (pid {p})")).unwrap_or_default();
            anyhow::bail!("a {name} daemon{pid} is already running for {}", config::home().display());
        }
    };
    // A daemon that predates the lock does not take it: daemon.json still
    // tells one that is alive.
    if let Some(pid) = running_pid() {
        if pid != std::process::id() && pid_alive(pid) {
            anyhow::bail!("a {name} daemon (pid {pid}) is already running for {}", config::home().display());
        }
    }
    let reaped = agents::reap_orphans();
    if reaped > 0 {
        eprintln!("{name}: stopped {reaped} agent process(es) left by a previous daemon");
    }
    // Resolve the login-shell environment off the request path.
    tokio::task::spawn_blocking(crate::shellenv::warm_up);

    let mgr = Manager::new(cfg);
    mgr.load();
    let token = opts
        .token
        .or_else(|| std::env::var("AGL_LOCAL_TOKEN").ok())
        .unwrap_or_else(|| uuid::Uuid::new_v4().simple().to_string());
    let daemon = Arc::new(Daemon {
        mgr: mgr.clone(),
        tools: crate::machine::Runtime::default(),
        auth_login: Arc::new(agents::auth::AuthLoginManager::default()),
        hub_status: Mutex::default(),
        reload: tokio::sync::watch::Sender::new(0),
        shutdown: Notify::new(),
        token,
        port: Mutex::new(port),
    });

    let mut tasks = Vec::new();
    // Garbage collector.
    {
        let mgr = mgr.clone();
        let d = daemon.clone();
        tasks.push(tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(30));
            loop {
                tick.tick().await;
                mgr.gc(false).await;
                d.tools.executions.gc();
            }
        }));
    }
    if let Some(ppid) = opts.parent_pid {
        let d = daemon.clone();
        let name = name.to_string();
        tasks.push(tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                if !pid_alive(ppid) {
                    eprintln!("{name}: parent process {ppid} exited; shutting down");
                    d.shutdown.notify_one();
                    break;
                }
            }
        }));
    }
    // Last: stop() waits for it to end the links.
    tasks.push(tokio::spawn(crate::link::supervise(daemon.clone())));

    let app = Router::new()
        .route("/health", get(|| async { Json(json!({"ok": true, "version": VERSION})) }))
        .route("/ws", get(ws_handler))
        .with_state(daemon.clone());
    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", port)).await {
        Ok(l) => l,
        // The default port is taken (another AGL_HOME, another app): any free
        // port works, since clients read it from daemon.json.
        Err(e) if !explicit_port && e.kind() == std::io::ErrorKind::AddrInUse => {
            eprintln!("{name}: port {port} is in use; picking a free one");
            tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?
        }
        Err(e) => {
            for t in &tasks {
                t.abort();
            }
            return Err(e).with_context(|| format!("bind 127.0.0.1:{port}"));
        }
    };
    let port = listener.local_addr()?.port();
    *daemon.port.lock().unwrap() = port;
    let info = json!({"pid": std::process::id(), "port": port, "token": daemon.token, "version": VERSION});
    config::write_private(&config::daemon_file(), info.to_string().as_bytes())?;
    eprintln!("{name} daemon {} listening on 127.0.0.1:{port} (home {})", crate::brand::version(), config::home().display());
    Ok(Started { daemon, lock, listener, app, port, info, tasks })
}

/// The pid in `daemon.json`, if any.
fn running_pid() -> Option<u32> {
    std::fs::read_to_string(config::daemon_file())
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v["pid"].as_u64())
        .map(|p| p as u32)
}

/// How long a starting daemon waits for the home's lock: a restart (a
/// service manager starting the new process as the old one ends) overlaps
/// the old daemon's last moments.
pub const HOME_LOCK_WAIT: Duration = Duration::from_secs(5);

/// The exclusive lock on `<home>/daemon.lock` a daemon holds while it serves
/// that home, so a home never has two daemons taking its hubs' requests (a
/// request the wrong one takes is lost). The system releases it when the
/// process ends, a crash included, so it never goes stale. Other homes —
/// other products embedding agl — are not affected.
pub struct HomeLock {
    #[cfg(unix)]
    _file: std::fs::File,
}

impl HomeLock {
    /// Takes the lock, waiting up to `wait` for a daemon that is ending.
    /// None: another daemon still holds it.
    pub async fn acquire(home: &std::path::Path, wait: Duration) -> Result<Option<HomeLock>> {
        #[cfg(unix)]
        {
            use std::os::unix::io::AsRawFd;
            std::fs::create_dir_all(home)?;
            let path = home.join("daemon.lock");
            let file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&path)
                .with_context(|| format!("open {}", path.display()))?;
            let deadline = tokio::time::Instant::now() + wait;
            loop {
                // SAFETY: flock on a descriptor this function owns.
                if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                    return Ok(Some(HomeLock { _file: file }));
                }
                let err = std::io::Error::last_os_error();
                if err.raw_os_error() != Some(libc::EWOULDBLOCK) {
                    return Err(err).with_context(|| format!("lock {}", path.display()));
                }
                if tokio::time::Instant::now() >= deadline {
                    return Ok(None);
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
        #[cfg(not(unix))]
        {
            let _ = (home, wait);
            Ok(Some(HomeLock {}))
        }
    }
}

/// After the local API stopped: end the links and background tasks, then
/// executions and sessions, and remove `daemon.json` if it is still ours.
async fn stop(daemon: &Arc<Daemon>, tasks: Vec<tokio::task::JoinHandle<()>>) {
    eprintln!("{} daemon shutting down", crate::brand::get().display_name);
    daemon.reload.send_replace(STOPPING);
    // The last task is the link supervisor: it ends every link once it sees
    // `stopping`. The others (gc, parent watch) loop until aborted.
    let mut tasks = tasks;
    if let Some(mut supervise) = tasks.pop() {
        if tokio::time::timeout(Duration::from_secs(2), &mut supervise).await.is_err() {
            supervise.abort();
        }
    }
    for t in tasks {
        t.abort();
    }
    daemon.auth_login.cancel_all();
    daemon.tools.executions.shutdown().await;
    daemon.mgr.shutdown_all().await;
    // Only remove the file if it is still ours.
    if let Ok(s) = std::fs::read_to_string(config::daemon_file()) {
        if serde_json::from_str::<Value>(&s).ok().and_then(|v| v["pid"].as_u64()) == Some(std::process::id() as u64) {
            let _ = std::fs::remove_file(config::daemon_file());
        }
    }
    SERVING.lock().unwrap().retain(|h| *h != config::home());
}

pub(crate) fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // SAFETY: signal 0 only checks for existence.
        unsafe { libc::kill(pid as i32, 0) == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM) }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt as _;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        // `tasklist` lists the process by its id while it runs; if it cannot
        // be asked, assume it still runs, as before.
        match std::process::Command::new("tasklist")
            .args(["/FI", &format!("PID eq {pid}"), "/FO", "CSV", "/NH"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
        {
            Ok(out) => String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\"")),
            Err(_) => true,
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        true
    }
}

#[cfg(unix)]
async fn terminate() {
    use tokio::signal::unix::{signal, SignalKind};
    if let Ok(mut s) = signal(SignalKind::terminate()) {
        s.recv().await;
    }
}

#[cfg(not(unix))]
async fn terminate() {
    std::future::pending::<()>().await
}

#[derive(Deserialize)]
struct TokenQuery {
    token: Option<String>,
}

async fn ws_handler(State(d): State<Arc<Daemon>>, headers: HeaderMap, Query(q): Query<TokenQuery>, ws: WebSocketUpgrade) -> Response {
    let bearer = headers
        .get("authorization")
        .and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer "))
        .map(String::from);
    let supplied = q.token.or(bearer);
    if supplied.as_deref() != Some(d.token.as_str()) {
        return (StatusCode::UNAUTHORIZED, "missing or invalid token (see $AGL_HOME/daemon.json)").into_response();
    }
    ws.on_upgrade(move |socket| local_conn(d, socket))
}

#[derive(Default)]
struct Subs {
    all: bool,
    ids: HashSet<String>,
}

async fn local_conn(d: Arc<Daemon>, socket: WebSocket) {
    let (mut sink, mut stream) = socket.split();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let subs = Arc::new(Mutex::new(Subs::default()));

    let writer = tokio::spawn(async move {
        while let Some(s) = out_rx.recv().await {
            if sink.send(Message::Text(s.into())).await.is_err() {
                break;
            }
        }
    });
    let forwarder = {
        let (subs, out_tx) = (subs.clone(), out_tx.clone());
        let mut bus = d.mgr.bus.subscribe();
        tokio::spawn(async move {
            loop {
                match bus.recv().await {
                    Ok(env) => {
                        let wanted = {
                            let s = subs.lock().unwrap();
                            s.all || s.ids.contains(&env.session_id)
                        };
                        if wanted && out_tx.send(WireMsg::Event(env).to_json()).is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(_) => break,
                }
            }
        })
    };

    while let Some(Ok(msg)) = stream.next().await {
        let Message::Text(text) = msg else { continue };
        let Ok(WireMsg::Request { id, method, params }) = serde_json::from_str::<WireMsg>(&text) else { continue };
        match method.as_str() {
            "subscribe" | "unsubscribe" => {
                let res = (|| -> Result<Value> {
                    let mut s = subs.lock().unwrap();
                    let on = method == "subscribe";
                    if params["all"].as_bool().unwrap_or(false) {
                        s.all = on;
                        return Ok(json!({"all": on}));
                    }
                    let key = params["session_id"].as_str().ok_or_else(|| anyhow!("session_id required"))?;
                    let sid = d.mgr.resolve(key).ok_or_else(|| anyhow!("no session `{key}`"))?;
                    if on {
                        s.ids.insert(sid.clone());
                    } else {
                        s.ids.remove(&sid);
                    }
                    Ok(json!({"session_id": sid}))
                })();
                let _ = out_tx.send(WireMsg::reply(id, res).to_json());
            }
            _ => {
                // Prompting a session subscribes to it, before its first event.
                if method == "session.prompt" {
                    if let Some(sid) = params["session_id"].as_str().and_then(|k| d.mgr.resolve(k)) {
                        subs.lock().unwrap().ids.insert(sid);
                    }
                }
                let (d, out_tx, subs) = (d.clone(), out_tx.clone(), subs.clone());
                tokio::spawn(async move {
                    let (res, after) = dispatch_with_after(&d, &method, params, &Origin::Local).await;
                    if method == "session.turn" {
                        if let Ok(v) = &res {
                            if let Some(sid) = v["session_id"].as_str() {
                                subs.lock().unwrap().ids.insert(sid.to_string());
                            }
                        }
                    }
                    let _ = out_tx.send(WireMsg::reply(id, res).to_json());
                    if let Some(after) = after {
                        after();
                    }
                });
            }
        }
    }
    forwarder.abort();
    drop(out_tx);
    let _ = writer.await;
}

/// When this process started serving, for `MachineInfo::started_at`.
static STARTED_AT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();

fn started_at() -> u64 {
    *STARTED_AT.get_or_init(crate::protocol::now_ms)
}

/// What this machine tells `origin` about itself: its `tools` are the ones
/// that link may use (computer use only where it is on).
pub async fn machine_info(cfg: &Config, origin: &Origin) -> MachineInfo {
    let tools = tools_for(cfg, origin);
    MachineInfo {
        home: dirs::home_dir().map(|h| h.display().to_string()).unwrap_or_default(),
        started_at: started_at(),
        machine_id: cfg.machine_id.clone(),
        hostname: cfg.machine_name.clone().unwrap_or_else(config::hostname),
        os: std::env::consts::OS.into(),
        arch: std::env::consts::ARCH.into(),
        version: VERSION.into(),
        protocol: PROTOCOL,
        agents: agents::detect(cfg, false).await,
        tools,
        product: crate::brand::get().product.clone(),
        computer_name: config::computer_name(),
        model: config::model(),
    }
}

/// The built-in tools `origin` may use: computer use only where it is on.
fn tools_for(cfg: &Config, origin: &Origin) -> Vec<String> {
    let mut tools = crate::machine::tool_names();
    if let Origin::Hub { url, .. } = origin {
        if !cfg.computer_use_on(url) {
            tools.retain(|t| !crate::machine::computer::is_tool(t));
        }
    }
    tools
}

/// A session as the caller may see it: a hub never sees the launch settings
/// a local client gave (they may carry paths, prompts or secrets).
fn for_caller(mut m: SessionMeta, origin: &Origin) -> SessionMeta {
    if *origin != Origin::Local {
        m.extra_args.clear();
        m.instructions = None;
        m.agent_home = None;
    }
    m
}

/// The most a hub may let an agent do: its link's access, which the person
/// sets on this computer (`agl connect <hub> --access …`) and no hub can
/// change. `None` for local callers, which have no ceiling.
fn hub_ceiling(cfg: &Config, origin: &Origin) -> Option<String> {
    match origin {
        Origin::Local => None,
        Origin::Hub { url, .. } => Some(cfg.hub(url).map(|h| h.access.clone()).unwrap_or_else(|| "ask".into())),
    }
}

/// Refuse a hub request that would give or use more access than its link's:
/// creating or reconfiguring a session above it, or driving a session that
/// runs above it (a local session, or one made before the person lowered the
/// link). Unknown levels are left to the session manager's own check; an
/// unreadable ceiling counts as `read_only`.
fn within_ceiling(cfg: &Config, origin: &Origin, access: &str, method: &str) -> Result<()> {
    let Some(ceiling) = hub_ceiling(cfg, origin) else { return Ok(()) };
    let Some(wanted) = crate::session::access_rank(access) else { return Ok(()) };
    if wanted > crate::session::access_rank(&ceiling).unwrap_or(0) {
        return Err(anyhow!(
            "{method}: access `{access}` is above this link's `{ceiling}`; the person sets it on this computer (`agl connect <hub> --access …`)"
        ));
    }
    Ok(())
}

fn str_param<'a>(params: &'a Value, key: &str) -> Result<&'a str> {
    params[key].as_str().ok_or_else(|| anyhow!("missing parameter `{key}`"))
}

fn check_hub_create_fields(mgr: &Manager, raw: &Value, origin: &Origin, local: bool) -> Result<()> {
    if !local {
        // Defaults (null, false, [], "") are what a generic client
        // sends for "not set": only a value that would change the
        // launch is refused.
        // A hub the person allows may set `instructions`.
        let allowed = |k: &str| k == "instructions" && origin.may_set_instructions(&mgr.cfg());
        if let Some(k) = LOCAL_ONLY_CREATE_FIELDS
            .iter()
            .find(|k| launch_setting_in_effect(&raw[**k]) && !allowed(k))
        {
            return Err(anyhow!(
                "`{k}` is accepted from local connections only (`extra_args`, `instructions`, `ephemeral`)"
            ));
        }
    }
    Ok(())
}

fn fill_create_defaults(mgr: &Manager, mut p: CreateParams, origin: &Origin) -> CreateParams {
    if p.access.is_none() {
        // Remote sessions get the link's access unless they ask for less.
        p.access = hub_ceiling(&mgr.cfg(), origin);
    }
    if p.app_name.is_none() {
        if let Origin::Hub { url, .. } = origin {
            p.app_name = mgr.cfg().hub(url).and_then(|h| h.app_name.clone());
        }
    }
    p.origin = Some(origin.clone());
    p
}

/// A hub's `session.create` or `session.turn` must stay within its link's
/// access: the access it asks for, and that of a session it can see whose
/// name it reuses (and may warm, or prompt in a turn) as it is.
fn check_create_ceiling(mgr: &Manager, p: &CreateParams, origin: &Origin, method: &str) -> Result<()> {
    if let Some(a) = &p.access {
        within_ceiling(&mgr.cfg(), origin, a, method)?;
    }
    if let Some(existing) = p.name.as_deref().and_then(|n| mgr.resolve_for(n, origin).ok()) {
        within_ceiling(&mgr.cfg(), origin, &mgr.get(&existing)?.access, method)?;
    }
    Ok(())
}

/// One request, from a local client or from a linked hub. A hub only ever
/// sees the sessions its `origin` may see.
pub async fn dispatch(d: &Arc<Daemon>, method: &str, params: Value, origin: &Origin) -> Result<Value> {
    let (res, after) = dispatch_with_after(d, method, params, origin).await;
    if let Some(after) = after {
        after();
    }
    res
}

/// Like [`dispatch`], returning an optional post-reply action so transports can
/// queue the `WireMsg::Response` ahead of any `AgentEvent` the request emits.
pub async fn dispatch_with_after(
    d: &Arc<Daemon>,
    method: &str,
    params: Value,
    origin: &Origin,
) -> (Result<Value>, Option<Box<dyn FnOnce() + Send>>) {
    let mut after: Option<Box<dyn FnOnce() + Send>> = None;
    let res = dispatch_inner(d, method, params, origin, &mut after).await;
    (res, after)
}

async fn dispatch_inner(
    d: &Arc<Daemon>,
    method: &str,
    params: Value,
    origin: &Origin,
    after: &mut Option<Box<dyn FnOnce() + Send>>,
) -> Result<Value> {
    let mgr = &d.mgr;
    let local = *origin == Origin::Local;
    // The session a request names, checked against the caller's visibility.
    let sid = || -> Result<String> { mgr.resolve_for(str_param(&params, "session_id")?, origin) };
    Ok(match method {
        // `started_at` changes when the daemon restarts (which ends every turn).
        "ping" => json!({"pong": true, "version": VERSION, "protocol": PROTOCOL, "started_at": started_at()}),
        "machine.info" => serde_json::to_value(machine_info(&mgr.cfg(), origin).await)?,
        "agents.list" => serde_json::to_value(agents::detect(&mgr.cfg(), params["check_updates"].as_bool().unwrap_or(false)).await)?,
        "agents.models" => {
            agents::list_models_with_options(&mgr.cfg(), str_param(&params, "agent")?, params["force"].as_bool().unwrap_or(false)).await?
        }
        "agents.auth.login.start" => {
            let agent = str_param(&params, "agent")?;
            let open_browser = params["open_browser"].as_bool().unwrap_or(false);
            d.auth_login.start(&mgr.cfg(), mgr.clone(), agent, open_browser)?
        }
        "agents.auth.login.poll" => {
            let login_id = str_param(&params, "login_id")?;
            let after_seq = params["after_seq"].as_u64().unwrap_or(0);
            let wait_ms = params["wait_ms"].as_u64().unwrap_or(1_500);
            d.auth_login.poll(login_id, after_seq, wait_ms).await?
        }
        "agents.auth.login.submit" => {
            let login_id = str_param(&params, "login_id")?;
            let code = str_param(&params, "code")?;
            d.auth_login.submit(login_id, code)?
        }
        "agents.auth.login.cancel" => {
            let login_id = str_param(&params, "login_id")?;
            d.auth_login.cancel(login_id)?
        }
        "daemon.status" => {
            let cfg = mgr.cfg();
            let statuses = d.hub_status.lock().unwrap().clone();
            let hubs: Vec<Value> = cfg
                .hubs
                .iter()
                // A hub learns nothing about the machine's other hubs.
                .filter(|h| local || Origin::Hub { url: h.url.clone(), share_local: false }.tag() == origin.tag())
                .map(|h| json!({"url": h.url, "status": statuses.get(&h.url).cloned().unwrap_or_else(|| "starting".into()), "access": h.access, "share_local": h.share_local, "transport": h.transport}))
                .collect();
            json!({
                "version": VERSION,
                "protocol": PROTOCOL,
                "pid": std::process::id(),
                "started_at": started_at(),
                "port": *d.port.lock().unwrap(),
                "home": if local { json!(config::home()) } else { Value::Null },
                "machine_id": cfg.machine_id,
                "hubs": hubs,
                "sessions": mgr.list().iter().filter(|m| origin.can_see(m)).count(),
                // Sessions with a turn running, starting, waiting or queued.
                "busy": mgr.list().iter().filter(|m| !crate::session::is_idle(m)).count() + d.tools.executions.busy_counts(origin).0,
                "executions": d.tools.executions.busy_counts(origin).0,
                // Started by the autostart service (which restarts it), not `agl start`.
                "managed": crate::service::runs_this_process(),
                "live": mgr.live_count(),
                "default_access": cfg.default_access,
                "idle_timeout_secs": cfg.idle_timeout_secs,
                "session_ttl_secs": cfg.session_ttl_secs,
                "max_live": cfg.max_live,
            })
        }
        "daemon.update" => {
            // Any link may update agl (only the official release, checked
            // against its sha256), but only a `full` one may end turns to do it.
            let if_idle = crate::machine::update_only_if_idle(&mgr.cfg(), origin, params["if_idle"].as_bool().unwrap_or(false));
            let check = crate::update::check().await?;
            // A restart stops every session's turn, but a hub decides only for
            // its own: a turn running elsewhere (another hub, or a local
            // client) always defers the update, `if_idle` or not.
            let (own, elsewhere) = crate::session::busy_counts(&mgr.list(), origin);
            let (exec_own, exec_elsewhere) = d.tools.executions.busy_counts(origin);
            let (own, elsewhere) = (own + exec_own, elsewhere + exec_elsewhere);
            if !check.update_available {
                json!({"updated": false, "current": check.current, "latest": check.latest})
            } else if elsewhere > 0 || (own > 0 && if_idle) {
                // `busy` counts both, as it did before `busy_elsewhere`.
                json!({"updated": false, "current": check.current, "latest": check.latest, "busy": own + elsewhere, "busy_elsewhere": elsewhere})
            } else {
                crate::update::install(&check.latest).await?;
                crate::update::relaunch_after_exit()?;
                // Exit once the answer has gone out; the new binary takes over.
                let d = d.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    d.shutdown.notify_one();
                });
                json!({"updated": true, "current": check.current, "latest": check.latest})
            }
        }
        "daemon.shutdown" if local => {
            d.shutdown.notify_one();
            json!({"ok": true})
        }
        "hub.reload" if local => {
            let fresh = Config::load()?;
            crate::shellenv::set_extra_paths(&fresh.extra_paths);
            *mgr.cfg.write().unwrap() = fresh;
            d.bump_reload();
            json!({"ok": true})
        }
        "env.reload" if local => {
            // Re-read config.json (extra_paths, custom_agents, …) and the
            // login shell, so a CLI installed since the daemon started is found.
            let fresh = Config::load()?;
            crate::shellenv::set_extra_paths(&fresh.extra_paths);
            *mgr.cfg.write().unwrap() = fresh;
            d.bump_reload();
            tokio::task::spawn_blocking(crate::shellenv::reload).await?;
            json!({"ok": true, "path": crate::shellenv::path_entries()})
        }
        "session.create" => {
            check_hub_create_fields(mgr, &params, origin, local)?;
            let p: CreateParams = serde_json::from_value(params).context("session.create params")?;
            let p = fill_create_defaults(mgr, p, origin);
            check_create_ceiling(mgr, &p, origin, method)?;
            serde_json::to_value(for_caller(mgr.create(p)?, origin))?
        }
        "session.turn" => {
            check_hub_create_fields(mgr, &params, origin, local)?;
            let mut p: TurnParams = serde_json::from_value(params).context("session.turn params")?;
            p.create = fill_create_defaults(mgr, p.create, origin);
            check_create_ceiling(mgr, &p.create, origin, method)?;
            let (meta, prepared) = mgr.prepare_turn(p)?;
            let session_id = prepared.session_id.clone();
            let turn_id = prepared.turn_id.clone();
            *after = Some(Box::new(move || prepared.start()));
            json!({
                "session": for_caller(meta, origin),
                "session_id": session_id,
                "turn_id": turn_id,
            })
        }
        "session.prompt" => {
            let key = sid()?;
            within_ceiling(&mgr.cfg(), origin, &mgr.get(&key)?.access, method)?;
            let text = str_param(&params, "text")?.to_string();
            let turn_id = params["turn_id"].as_str().map(String::from);
            mgr.prompt(&key, text, params["mode"].as_str(), turn_id)?
        }
        "session.approve" => {
            let key = sid()?;
            let decision = str_param(&params, "decision")?;
            // Denying (in any of its spellings) is always allowed: it only ever does less.
            if crate::agents::Decision::parse(decision) != Some(crate::agents::Decision::Deny) {
                within_ceiling(&mgr.cfg(), origin, &mgr.get(&key)?.access, method)?;
            }
            mgr.approve(&key, str_param(&params, "request_id")?, decision).await?;
            json!({"ok": true})
        }
        "session.answer" => {
            let answers = if params.get("answers").is_none_or(Value::is_null) {
                None
            } else {
                let obj = params["answers"]
                    .as_object()
                    .ok_or_else(|| anyhow!("answers must be an object or null"))?;
                let mut map = std::collections::HashMap::with_capacity(obj.len());
                for (k, v) in obj {
                    let vals = match v {
                        Value::String(s) => vec![s.clone()],
                        Value::Array(arr) => arr
                            .iter()
                            .filter_map(|x| x.as_str().map(String::from))
                            .collect(),
                        _ => Vec::new(),
                    };
                    map.insert(k.clone(), vals);
                }
                Some(map)
            };
            mgr.answer(&sid()?, str_param(&params, "request_id")?, answers).await?;
            json!({"ok": true})
        }
        "session.abort" => {
            mgr.abort(&sid()?)?;
            json!({"ok": true})
        }
        "session.warm" => {
            // Warming starts the agent (and its startup hooks) at the session's access.
            let key = sid()?;
            within_ceiling(&mgr.cfg(), origin, &mgr.get(&key)?.access, method)?;
            mgr.warm(&key)?;
            json!({"ok": true})
        }
        "session.configure" => {
            let key = sid()?;
            let p: ConfigureParams = serde_json::from_value(params).context("session.configure params")?;
            // The session must end at or below the ceiling: a hub may bring
            // one that runs above it down, but not raise or keep it there.
            let before = mgr.get(&key)?;
            let after = p.access.clone().unwrap_or_else(|| before.access.clone());
            within_ceiling(&mgr.cfg(), origin, &after, method)?;
            // A new access applies when the agent relaunches, which waits for
            // the running and queued turns; until then they, and anything
            // steered into them, keep the old one. So a hub brings a session
            // down from above its ceiling only while it is idle.
            if within_ceiling(&mgr.cfg(), origin, &before.access, method).is_err() && !crate::session::is_idle(&before) {
                return Err(anyhow!(
                    "{method}: session runs at `{}` above this link's ceiling and is busy; lower its access when it is idle",
                    before.access
                ));
            }
            serde_json::to_value(for_caller(mgr.configure(&key, p)?, origin))?
        }
        "session.close" => {
            mgr.close(&sid()?).await?;
            json!({"ok": true})
        }
        "session.get" => serde_json::to_value(for_caller(mgr.get(&sid()?)?, origin))?,
        "session.list" => serde_json::to_value(mgr.list().into_iter().filter(|m| origin.can_see(m)).map(|m| for_caller(m, origin)).collect::<Vec<_>>())?,
        "session.upload_file" => {
            crate::machine::allowed(&mgr.cfg(), origin, method)?;
            let session = mgr.get(&sid()?)?;
            crate::session_file::upload(
                &session.cwd,
                str_param(&params, "path")?,
                str_param(&params, "upload_url")?,
            )
            .await?
        }
        "session.history" => {
            let after = params["after_seq"].as_u64().unwrap_or(0);
            let limit = params["limit"].as_u64().map(|n| n as usize);
            serde_json::to_value(mgr.history(&sid()?, after, limit)?)?
        }
        "gc.run" if local => mgr.gc(params["idle"].as_bool().unwrap_or(false)).await,
        "tools.list" | "tools.call" | "tools.approve" | "computer.permissions" | "computer.resolve" | "computer.stop" | "computer.reset" | "fs.read" | "fs.stat" | "fs.write" | "fs.edit" | "exec" | "exec.start" | "exec.read" | "exec.cancel" => {
            d.tools.dispatch(&mgr.cfg(), origin, method, params).await?
        }
        other => return Err(anyhow!("unknown method `{other}`")),
    })
}

/// Whether a `session.create` launch-setting field would change how the agent
/// is launched. Unexpected types count as set, so they are refused too.
fn launch_setting_in_effect(v: &Value) -> bool {
    match v {
        Value::Null | Value::Bool(false) => false,
        Value::Array(a) => !a.is_empty(),
        Value::String(t) => !t.trim().is_empty(),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hub_stays_within_its_links_access() {
        let url = "https://hub.example/agl";
        let mut cfg = Config::default();
        cfg.hubs.push(config::HubLink::new(url));
        cfg.hubs[0].access = "ask".into();
        let hub = Origin::Hub { url: url.into(), share_local: true };
        assert_eq!(hub_ceiling(&cfg, &hub).as_deref(), Some("ask"));
        for ok in ["read_only", "ask"] {
            assert!(within_ceiling(&cfg, &hub, ok, "session.create").is_ok(), "{ok}");
        }
        for above in ["edit", "full"] {
            let e = within_ceiling(&cfg, &hub, above, "session.create").unwrap_err().to_string();
            assert!(e.contains("above this link's `ask`"), "{e}");
        }
        // Local callers have no ceiling.
        assert_eq!(hub_ceiling(&cfg, &Origin::Local), None);
        assert!(within_ceiling(&cfg, &Origin::Local, "full", "session.create").is_ok());
        // A hub this computer has no link for gets `ask`, as sessions it creates do.
        let stranger = Origin::Hub { url: "https://other.example".into(), share_local: false };
        assert!(within_ceiling(&cfg, &stranger, "edit", "session.prompt").is_err());
        // An unreadable ceiling holds as `read_only`.
        cfg.hubs[0].access = "everything".into();
        assert!(within_ceiling(&cfg, &hub, "ask", "session.prompt").is_err());
        assert!(within_ceiling(&cfg, &hub, "read_only", "session.prompt").is_ok());
        // Unknown levels are left to the session manager's own error.
        assert!(within_ceiling(&cfg, &hub, "bogus", "session.create").is_ok());
    }

    #[test]
    fn hello_lists_computer_use_only_for_links_that_have_it_on() {
        let url = "https://hub.example/agl";
        let mut cfg = Config::default();
        cfg.hubs.push(config::HubLink::new(url));
        let origin = Origin::Hub { url: url.into(), share_local: false };
        let off = tools_for(&cfg, &origin);
        assert!(off.contains(&"read".to_string()));
        assert!(!off.iter().any(|t| t.starts_with("computer_")));
        cfg.hubs[0].computer_use = Some(true);
        let on = tools_for(&cfg, &origin);
        assert_eq!(on.iter().any(|t| t.starts_with("computer_")), crate::computer::supported());
    }
}
