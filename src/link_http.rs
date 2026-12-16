//! The hub link over plain HTTP, for backends that cannot hold a WebSocket
//! per machine: several stateless instances behind a load balancer, a WAF,
//! a serverless host. The messages are the WebSocket link's; only the
//! transport differs (protocol.md, "HTTP link").
//!
//! - `POST <hub>/machine/pair {machine_id, code}` → `{token, max_body?}`
//! - `POST <hub>/machine/send {messages}`         hello, responses, events
//! - `POST <hub>/machine/poll {ack, wait_ms}`     → `{messages, cursor, max_body?}`: requests
//!
//! A hub behind a WAF may cap request bodies (`max_body`). Batches stay under
//! it, and a single message too large for it goes as `part` messages.
//!
//! Delivery is at least once both ways. The hub redelivers requests until a
//! poll acknowledges their cursor, so a repeated request id is answered from
//! a cache instead of running twice. A batch that failed to send is sent
//! again, so the hub drops responses and events it already has (by `id`, and
//! by `session_id` + `seq`).

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use tokio::sync::{broadcast, mpsc};

use crate::config::HubLink;
use crate::daemon::{dispatch_with_after, machine_info, Daemon};
use crate::link::{set_status, store_token};
use crate::protocol::{AgentEvent, EventEnvelope, WireMsg};
use crate::session::Origin;

/// How long the hub may hold a poll open.
pub const POLL_WAIT_MS: u64 = 25_000;
/// Limits of one `send` batch: messages, and body bytes unless the hub
/// asks for less. Start conservative until a poll says otherwise so the
/// opening `hello` fits behind an 8 KiB entry WAF even before `max_body` is
/// saved in the config.
const BATCH_MAX: usize = 500;
const BODY_MAX: usize = 256 * 1024;
const BODY_DEFAULT: usize = 6 * 1024;
/// Below this a hub's limit is not usable.
const BODY_MIN: usize = 1024;
/// `{"messages":[` … `]}`.
const ENVELOPE: usize = 16;
/// A part's own fields around its data.
const PART_OVERHEAD: usize = 160;
/// How long a batch waits for more output once it has some.
const BATCH_WINDOW: Duration = Duration::from_millis(50);
const SEND_ATTEMPTS: u32 = 3;
/// Attempts on a single frame hitting a deterministic 4xx before replacing/dropping it
/// in place without tearing down the link.
const PERMANENT_4XX_ATTEMPTS: u32 = 2;
/// Healthy-`hello` connection cycles a single poison frame may fail with `HTTP 500`
/// before degrading to an error response (real outages fail `hello` first and never count).
const MAX_POISON_500_CYCLES: u8 = 3;
/// Max queued event frames retained across transient send stalls; responses
/// are never dropped by this cap.
const PENDING_EVENT_CAP: usize = 2048;
/// Request ids remembered for redelivery.
const SEEN_CAP: usize = 1024;
/// Bounded HTTP-link payload caps for transient tool progress events.
const HTTP_TOOL_INPUT_MAX_BYTES: usize = 2 * 1024;
const HTTP_TOOL_FIELD_MAX_BYTES: usize = 512;
const HTTP_TOOL_CONTENT_FIELD_MAX_BYTES: usize = 256;
const HTTP_TOOL_OK_OUTPUT_MAX_BYTES: usize = 1024;
const HTTP_TOOL_ERR_OUTPUT_MAX_BYTES: usize = 2 * 1024;
const HTTP_TOOL_IMAGE_OUTPUT_MAX_BYTES: usize = 4 * 1024;
const IMAGE_TOOL_CALL_CAP: usize = 256;

/// The hub refused the machine's credentials (`link::refused`): retrying cannot help.
#[derive(Debug)]
pub struct Unauthorized;

impl std::fmt::Display for Unauthorized {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("unauthorized")
    }
}

impl std::error::Error for Unauthorized {}

/// An HTTP failure from `POST <path>` carrying its status code.
#[derive(Debug)]
struct HttpStatusError {
    path: String,
    status: reqwest::StatusCode,
}

impl std::fmt::Display for HttpStatusError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "POST {}: HTTP {}", self.path, self.status)
    }
}

impl std::error::Error for HttpStatusError {}

fn http_status(e: &anyhow::Error) -> Option<reqwest::StatusCode> {
    e.chain().find_map(|c| c.downcast_ref::<HttpStatusError>().map(|h| h.status))
}

/// `409 Conflict`: the hub lost this machine's session state and requires a fresh `hello`.
fn is_conflict_409(e: &anyhow::Error) -> bool {
    http_status(e) == Some(reqwest::StatusCode::CONFLICT)
}

/// Whether `e` is a deterministic payload rejection (`400..500` other than `401`, `408`,
/// `409`, `429`) where the link itself is healthy and disconnecting to resend `hello`
/// would only cause a reconnect loop without fixing the frame.
fn is_permanent_4xx(e: &anyhow::Error) -> bool {
    http_status(e).is_some_and(|s| {
        let code = s.as_u16();
        (400..500).contains(&code) && !matches!(code, 401 | 408 | 409 | 429)
    })
}

/// One encoded `WireMsg::Part` waiting to be acknowledged by `/machine/send`.
#[derive(Clone, Debug)]
struct QueuedFrame {
    group_id: u64,
    json: String,
    source: Arc<WireMsg>,
    response_id: Option<String>,
    synthetic_error: bool,
    server_500_cycles: u8,
}

/// What a link has received, answered, and queued to send; survives reconnects
/// so neither in-flight replies nor unsent batches are lost when a connection drops.
pub struct State {
    ack: Option<u64>,
    seen: Arc<Mutex<Seen>>,
    out_tx: mpsc::UnboundedSender<WireMsg>,
    out_rx: mpsc::UnboundedReceiver<WireMsg>,
    pending: VecDeque<QueuedFrame>,
    next_group_id: u64,
    single_step: bool,
    max_body: Option<usize>,
    /// Upper bound discovered from `413 Payload Too Large` responses so a proxy
    /// tighter than the hub's announced `max_body` is respected on future sends.
    proxy_cap: Arc<AtomicUsize>,
    /// Bounded queue of `(session_id, call_id)` for image-generation/editing
    /// tools so non-image tools can drop bulky inline images on HTTP links.
    image_tool_calls: VecDeque<(String, String)>,
}

impl Default for State {
    fn default() -> Self {
        let (out_tx, out_rx) = mpsc::unbounded_channel();
        Self {
            ack: None,
            seen: Arc::default(),
            out_tx,
            out_rx,
            pending: VecDeque::new(),
            next_group_id: 1,
            single_step: false,
            max_body: None,
            proxy_cap: Arc::new(AtomicUsize::new(BODY_MAX)),
            image_tool_calls: VecDeque::new(),
        }
    }
}

/// Request id -> its reply once there is one (None while it runs).
#[derive(Default)]
struct Seen {
    replies: HashMap<String, Option<WireMsg>>,
    order: VecDeque<String>,
}

impl Seen {
    /// None for a new request (now marked running).
    fn begin(&mut self, id: &str) -> Option<Option<WireMsg>> {
        if let Some(r) = self.replies.get(id) {
            return Some(r.clone());
        }
        self.replies.insert(id.to_string(), None);
        self.order.push_back(id.to_string());
        while self.order.len() > SEEN_CAP {
            if let Some(old) = self.order.pop_front() {
                self.replies.remove(&old);
            }
        }
        None
    }

    fn finish(&mut self, id: &str, reply: &WireMsg) {
        if let Some(slot) = self.replies.get_mut(id) {
            *slot = Some(reply.clone());
        }
    }
}

struct Http {
    client: reqwest::Client,
    base: String,
    machine_id: String,
    token: Option<String>,
}

/// The hub URL as http(s)://, whatever scheme it was given with.
pub fn http_url(hub: &str) -> Result<String> {
    let base = hub.trim_end_matches('/');
    Ok(if let Some(rest) = base.strip_prefix("wss://") {
        format!("https://{rest}")
    } else if let Some(rest) = base.strip_prefix("ws://") {
        format!("http://{rest}")
    } else if base.starts_with("https://") || base.starts_with("http://") {
        base.to_string()
    } else {
        bail!("hub url must start with http(s):// or ws(s)://: {hub}");
    })
}

impl Http {
    fn new(hub: &str, machine_id: &str, token: Option<String>) -> Result<Http> {
        let base = http_url(hub)?;
        // Proxies come from the login shell too (launchd/systemd), not only this environment.
        let mut builder = reqwest::Client::builder().no_proxy().connect_timeout(Duration::from_secs(15));
        if let Some(proxy) = crate::proxy::proxy_for(&crate::proxy::target(&base)?) {
            builder = builder.proxy(reqwest::Proxy::all(&proxy).with_context(|| format!("proxy {proxy}"))?);
        }
        Ok(Http { client: builder.build()?, base, machine_id: machine_id.to_string(), token })
    }

    async fn post(&self, path: &str, body: &Value, timeout: Duration) -> Result<Value> {
        self.post_raw(path, body.to_string(), timeout).await
    }

    async fn post_raw(&self, path: &str, body: String, timeout: Duration) -> Result<Value> {
        let mut req = self
            .client
            .post(format!("{}{path}", self.base))
            .timeout(timeout)
            .header("x-agl-machine-id", &self.machine_id)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body);
        if let Some(t) = &self.token {
            req = req.bearer_auth(t);
        }
        let resp = req.send().await.with_context(|| format!("POST {path}"))?;
        let status = resp.status();
        // Only pairing goes without a token.
        if crate::link::refused(status.as_u16(), self.token.is_none()) {
            return Err(anyhow::Error::new(Unauthorized).context(format!("POST {path}")));
        }
        if !status.is_success() {
            return Err(anyhow::Error::new(HttpStatusError { path: path.to_string(), status }));
        }
        let text = resp.text().await.with_context(|| format!("POST {path}"))?;
        if text.trim().is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text).with_context(|| format!("POST {path}: invalid JSON"))
    }
}

pub async fn connect_once(d: &Arc<Daemon>, link: &HubLink, kind: &str, secret: &str, state: &mut State) -> Result<()> {
    let cfg = d.mgr.cfg();
    let hub = &link.url;
    if kind == "code" {
        let http = Http::new(hub, &cfg.machine_id, None)?;
        let r = http.post("/machine/pair", &json!({"machine_id": cfg.machine_id, "code": secret}), Duration::from_secs(15)).await?;
        let Some(token) = r["token"].as_str() else { bail!("unexpected pairing reply") };
        return store_token(d, hub, token.to_string(), body_limit(&r));
    }
    let http = Http::new(hub, &cfg.machine_id, Some(secret.to_string()))?;
    let cap = state.proxy_cap.load(Ordering::Relaxed);
    let initial = state
        .max_body
        .or(link.max_body)
        .unwrap_or(BODY_DEFAULT)
        .min(cap)
        .clamp(BODY_MIN, BODY_MAX);
    let limit = Arc::new(AtomicUsize::new(initial));
    // Subscribe before `hello` so no event falls in between.
    let bus = d.mgr.bus.subscribe();
    let hello = WireMsg::Hello { machine: machine_info(&cfg, &crate::session::Origin::Hub { url: hub.to_string(), share_local: false }).await };
    // In parts too if it must: a machine with many agents says a lot.
    for body in batches(&mut encode(&hello, limit.load(Ordering::Relaxed))?.into(), limit.load(Ordering::Relaxed)) {
        let attempted_len = body.len();
        if let Err(e) = http.post_raw("/machine/send", body, Duration::from_secs(30)).await {
            if http_status(&e) == Some(reqwest::StatusCode::PAYLOAD_TOO_LARGE) {
                let cur = limit.load(Ordering::Relaxed);
                if cur > BODY_MIN && attempted_len > BODY_MIN {
                    let shrunk = (cur.min(attempted_len) / 2).max(BODY_MIN);
                    state.proxy_cap.fetch_min(shrunk, Ordering::Relaxed);
                }
            }
            return Err(e);
        }
    }
    set_status(d, hub, "connected");
    eprintln!("hub link {hub}: connected (http)");

    let State {
        ack,
        seen,
        out_tx,
        out_rx,
        pending,
        next_group_id,
        single_step,
        max_body,
        proxy_cap,
        image_tool_calls,
    } = state;
    let origin = Origin::Hub { url: hub.clone(), share_local: link.share_local };
    let out = out_tx.clone();
    tokio::select! {
        r = poll_loop(d, &http, &origin, link.max_body, out, ack, seen, max_body, proxy_cap, &limit) => r,
        r = send_loop(d, &http, &origin, out_rx, pending, next_group_id, single_step, seen, proxy_cap, image_tool_calls, bus, &limit) => r,
    }
}

/// The request size limit a hub announced, if usable.
fn body_limit(v: &Value) -> Option<usize> {
    v["max_body"].as_u64().map(|n| (n as usize).clamp(BODY_MIN, BODY_MAX))
}

/// Encode every outbound message as base64 `WireMsg::Part` frames that each fit
/// a request of `limit` bytes. Even small messages go as a single `count: 1`
/// part so source code, shell snippets, relative imports (`../../../`), and
/// SQL/HTML text in agent events or responses never trip content WAF rules in
/// front of `/machine/send`.
fn encode(msg: &WireMsg, limit: usize) -> Result<Vec<String>> {
    let json = serde_json::to_string(msg)?;
    let per_part = (limit - ENVELOPE - PART_OVERHEAD) / 4 * 3;
    let bytes = json.as_bytes();
    let count = bytes.len().div_ceil(per_part).max(1);
    let id = uuid::Uuid::new_v4().simple().to_string();
    if bytes.is_empty() {
        let part = WireMsg::Part { id, index: 0, count: 1, data: String::new() };
        return Ok(vec![serde_json::to_string(&part)?]);
    }
    bytes
        .chunks(per_part)
        .enumerate()
        .map(|(index, chunk)| {
            let part = WireMsg::Part {
                id: id.clone(),
                index: index as u32,
                count: count as u32,
                data: base64::engine::general_purpose::STANDARD.encode(chunk),
            };
            Ok(serde_json::to_string(&part)?)
        })
        .collect()
}

fn is_urgent_msg(msg: &WireMsg) -> bool {
    matches!(
        msg,
        WireMsg::Response { .. }
            | WireMsg::Event(EventEnvelope {
                event: AgentEvent::TurnEnded { .. }
                    | AgentEvent::PermissionRequest { .. }
                    | AgentEvent::QuestionRequest { .. },
                ..
            })
    )
}

/// Control replies and turn-blocking/terminal events flush without waiting out
/// `BATCH_WINDOW`, while streaming deltas still coalesce into batches.
fn should_flush_immediately(pending: &VecDeque<QueuedFrame>) -> bool {
    pending.iter().any(|f| is_urgent_msg(&f.source))
}

fn response_id_of(msg: &WireMsg) -> Option<String> {
    match msg {
        WireMsg::Response { id, .. } => Some(id.clone()),
        _ => None,
    }
}

/// Queue one outbound message onto `pending`. Responses are always retained;
/// events respect `PENDING_EVENT_CAP` so prolonged outages cannot grow memory
/// without bound (the hub resyncs missed events from `session.history`).
fn push_pending(
    pending: &mut VecDeque<QueuedFrame>,
    next_group_id: &mut u64,
    msg: &WireMsg,
    limit: usize,
) -> Result<()> {
    let response_id = response_id_of(msg);
    if response_id.is_none() && pending.iter().filter(|f| f.response_id.is_none()).count() >= PENDING_EVENT_CAP {
        return Ok(());
    }
    let group_id = *next_group_id;
    *next_group_id += 1;
    let source = Arc::new(msg.clone());
    for json in encode(msg, limit)? {
        pending.push_back(QueuedFrame {
            group_id,
            json,
            source: source.clone(),
            response_id: response_id.clone(),
            synthetic_error: false,
            server_500_cycles: 0,
        });
    }
    Ok(())
}

/// Re-slice the front message group into smaller `WireMsg::Part` frames after a
/// `413 Payload Too Large` response, replacing any remaining frames of that group
/// in place without dropping the message.
fn reencode_front_group(pending: &mut VecDeque<QueuedFrame>, new_limit: usize) -> Result<()> {
    let Some(front) = pending.front().cloned() else { return Ok(()) };
    pending.retain(|f| f.group_id != front.group_id);
    let frames = encode(&front.source, new_limit)?;
    for json in frames.into_iter().rev() {
        pending.push_front(QueuedFrame {
            group_id: front.group_id,
            json,
            source: front.source.clone(),
            response_id: front.response_id.clone(),
            synthetic_error: front.synthetic_error,
            server_500_cycles: front.server_500_cycles,
        });
    }
    Ok(())
}

/// Drop all frames of the front message group after a deterministic rejection.
/// For a non-synthetic `WireMsg::Response`, overwrite its `Seen` cache slot and
/// prepend a compact error response so the hub fails the command immediately
/// instead of hanging or re-queueing it on reconnect. Returns `false` only if
/// a synthetic error response itself was rejected.
fn reject_front_group(
    pending: &mut VecDeque<QueuedFrame>,
    next_group_id: &mut u64,
    seen: &Arc<Mutex<Seen>>,
    origin_tag: &str,
    reason: String,
    limit: usize,
) -> Result<bool> {
    let Some(front) = pending.front().cloned() else { return Ok(true) };
    pending.retain(|f| f.group_id != front.group_id);
    if front.synthetic_error {
        eprintln!(
            "hub link {origin_tag}: synthetic error response for {:?} was also rejected ({reason})",
            front.response_id
        );
        return Ok(false);
    }
    if let Some(req_id) = front.response_id {
        eprintln!("hub link {origin_tag}: response `{req_id}` failed to send, returning error reply ({reason})");
        let fallback = WireMsg::Response {
            id: req_id.clone(),
            result: None,
            error: Some(reason),
        };
        seen.lock().unwrap().finish(&req_id, &fallback);
        let group_id = *next_group_id;
        *next_group_id += 1;
        let source = Arc::new(fallback.clone());
        for json in encode(&fallback, limit.clamp(BODY_MIN, BODY_MAX))?.into_iter().rev() {
            pending.push_front(QueuedFrame {
                group_id,
                json,
                source: source.clone(),
                response_id: Some(req_id.clone()),
                synthetic_error: true,
                server_500_cycles: 0,
            });
        }
    } else {
        eprintln!("hub link {origin_tag}: dropping rejected event frame ({reason})");
    }
    Ok(true)
}

/// Record one `HTTP 500` send failure cycle on the front message group (called
/// only after `hello` succeeded on the current connection). Returns `true` when
/// the group has reached `MAX_POISON_500_CYCLES`.
fn bump_front_500_cycle(pending: &mut VecDeque<QueuedFrame>) -> bool {
    let Some(gid) = pending.front().map(|f| f.group_id) else { return false };
    let mut poisoned = false;
    for f in pending.iter_mut() {
        if f.group_id == gid {
            f.server_500_cycles = f.server_500_cycles.saturating_add(1);
            if f.server_500_cycles >= MAX_POISON_500_CYCLES {
                poisoned = true;
            }
        }
    }
    poisoned
}

/// Peek up to `max_frames` frames from the front of `pending` into one request
/// body of at most `limit` bytes without removing them yet; callers drain
/// `..taken` only after `/machine/send` succeeds.
fn peek_batch(pending: &VecDeque<QueuedFrame>, limit: usize, max_frames: usize) -> (String, usize) {
    let mut body = String::from("{\"messages\":[");
    let mut taken = 0;
    let cap = max_frames.clamp(1, BATCH_MAX);
    for frame in pending {
        if taken > 0 && (taken >= cap || body.len() + frame.json.len() + 1 + 2 > limit) {
            break;
        }
        if taken > 0 {
            body.push(',');
        }
        body.push_str(&frame.json);
        taken += 1;
    }
    body.push_str("]}");
    (body, taken)
}

/// Take encoded messages off the front of `queue` into request bodies of at
/// most `limit` bytes (an encoded message always fits one on its own).
fn batches(queue: &mut VecDeque<String>, limit: usize) -> Vec<String> {
    let mut out = Vec::new();
    while !queue.is_empty() {
        out.push(next_batch(queue, limit));
    }
    out
}

fn next_batch(queue: &mut VecDeque<String>, limit: usize) -> String {
    let mut body = String::from("{\"messages\":[");
    let mut taken = 0;
    while let Some(front) = queue.front() {
        if taken > 0 && (taken >= BATCH_MAX || body.len() + front.len() + 1 + 2 > limit) {
            break;
        }
        if taken > 0 {
            body.push(',');
        }
        body.push_str(front);
        queue.pop_front();
        taken += 1;
    }
    body.push_str("]}");
    body
}

/// Receive the hub's requests and run them. Each poll acknowledges the
/// previous one's messages.
#[allow(clippy::too_many_arguments)]
async fn poll_loop(
    d: &Arc<Daemon>,
    http: &Http,
    origin: &Origin,
    configured_max_body: Option<usize>,
    out: mpsc::UnboundedSender<WireMsg>,
    ack: &mut Option<u64>,
    seen: &Arc<Mutex<Seen>>,
    max_body: &mut Option<usize>,
    proxy_cap: &Arc<AtomicUsize>,
    limit: &AtomicUsize,
) -> Result<()> {
    loop {
        let r = http
            .post("/machine/poll", &json!({"ack": *ack, "wait_ms": POLL_WAIT_MS}), Duration::from_millis(POLL_WAIT_MS + 15_000))
            .await?;
        let announced = body_limit(&r);
        *max_body = announced;
        let effective = announced
            .or(configured_max_body)
            .unwrap_or(BODY_MAX)
            .min(proxy_cap.load(Ordering::Relaxed))
            .clamp(BODY_MIN, BODY_MAX);
        limit.store(effective, Ordering::Relaxed);
        for m in r["messages"].as_array().into_iter().flatten() {
            let Ok(WireMsg::Request { id, method, params }) = serde_json::from_value::<WireMsg>(m.clone()) else { continue };
            match seen.lock().unwrap().begin(&id) {
                // Redelivered: answer again, or let the running one answer.
                Some(Some(reply)) => {
                    let _ = out.send(reply);
                    continue;
                }
                Some(None) => continue,
                None => {}
            }
            let (d, out, origin, seen) = (d.clone(), out.clone(), origin.clone(), seen.clone());
            tokio::spawn(async move {
                let (res, after) = dispatch_with_after(&d, &method, params, &origin).await;
                let reply = WireMsg::reply(id.clone(), res);
                seen.lock().unwrap().finish(&id, &reply);
                let _ = out.send(reply);
                if let Some(after) = after {
                    after();
                }
            });
        }
        if let Some(c) = r["cursor"].as_u64() {
            *ack = Some(c);
        }
    }
}

enum SendFailure {
    SplitBatch,
    PayloadTooLarge,
    Permanent4xx,
    Transient,
}

/// Tools whose output images are deliverables for the user (matches the hub's
/// `IMAGE_TOOL` pattern: `image.?(gen|edit)` or `(generate|edit).?image`).
fn is_image_tool_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    let matches_pair = |first: &str, second: &str| {
        lower.match_indices(first).any(|(idx, _)| {
            let after = idx + first.len();
            lower[after..].starts_with(second)
                || lower[after..]
                    .chars()
                    .next()
                    .is_some_and(|c| lower[after + c.len_utf8()..].starts_with(second))
        })
    };
    matches_pair("image", "gen")
        || matches_pair("image", "edit")
        || matches_pair("generate", "image")
        || matches_pair("edit", "image")
}

fn record_image_tool_call(calls: &mut VecDeque<(String, String)>, session_id: &str, call_id: &str) {
    if call_id.is_empty() {
        return;
    }
    if calls.iter().any(|(s, c)| s == session_id && c == call_id) {
        return;
    }
    calls.push_back((session_id.to_string(), call_id.to_string()));
    while calls.len() > IMAGE_TOOL_CALL_CAP {
        calls.pop_front();
    }
}

fn take_image_tool_call(calls: &mut VecDeque<(String, String)>, session_id: &str, call_id: &str) -> bool {
    if let Some(pos) = calls.iter().position(|(s, c)| s == session_id && c == call_id) {
        calls.remove(pos);
        true
    } else {
        false
    }
}

fn clip_head(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut end = max;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}… [{} bytes truncated]", &s[..end], s.len() - end)
}

fn clip_tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut start = s.len() - max;
    while start < s.len() && !s.is_char_boundary(start) {
        start += 1;
    }
    format!("[{} bytes truncated] …{}", start, &s[start..])
}

fn is_bulky_content_key(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "content"
            | "contents"
            | "file_text"
            | "new_string"
            | "old_string"
            | "new_str"
            | "old_str"
            | "new_source"
            | "patch"
            | "diff"
            | "text"
            | "body"
            | "code"
            | "html"
            | "markdown"
            | "data"
            | "base64"
    )
}

fn is_summary_keep_key(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "path"
            | "file_path"
            | "filepath"
            | "target_file"
            | "filename"
            | "command"
            | "cmd"
            | "pattern"
            | "query"
            | "url"
            | "description"
            | "prompt"
            | "cwd"
            | "workdir"
            | "glob"
    )
}

/// Keep `tool_start.input` compact on HTTP links so large file writes or diffs
/// do not clog the 6 KiB chunked send queue while preserving display metadata.
fn summarize_tool_input(input: &Value) -> Value {
    match input {
        Value::String(s) => Value::String(clip_head(s, HTTP_TOOL_FIELD_MAX_BYTES)),
        Value::Object(map) => {
            let mut out = serde_json::Map::with_capacity(map.len());
            for (k, v) in map {
                let compact = match v {
                    Value::String(s) if is_bulky_content_key(k) && s.len() > HTTP_TOOL_CONTENT_FIELD_MAX_BYTES => {
                        Value::String(format!("[{} bytes]", s.len()))
                    }
                    Value::String(s) => Value::String(clip_head(s, HTTP_TOOL_FIELD_MAX_BYTES)),
                    other => {
                        let encoded = serde_json::to_string(other).unwrap_or_default();
                        if encoded.len() > HTTP_TOOL_FIELD_MAX_BYTES {
                            json!({"_truncated": true, "bytes": encoded.len()})
                        } else {
                            other.clone()
                        }
                    }
                };
                out.insert(k.clone(), compact);
            }
            let val = Value::Object(out);
            let encoded_len = serde_json::to_string(&val).map(|s| s.len()).unwrap_or(0);
            if encoded_len <= HTTP_TOOL_INPUT_MAX_BYTES {
                return val;
            }
            let mut slim = serde_json::Map::new();
            if let Value::Object(ref m) = val {
                for (k, v) in m {
                    if is_summary_keep_key(k) {
                        slim.insert(k.clone(), v.clone());
                    }
                }
            }
            slim.insert("_truncated".into(), Value::Bool(true));
            slim.insert("bytes".into(), json!(encoded_len));
            Value::Object(slim)
        }
        other => {
            let encoded = serde_json::to_string(other).unwrap_or_default();
            if encoded.len() > HTTP_TOOL_INPUT_MAX_BYTES {
                json!({"_truncated": true, "bytes": encoded.len()})
            } else {
                other.clone()
            }
        }
    }
}

/// Compact transient tool progress events before queueing them onto the HTTP
/// link: summarize bulky `tool_start.input`, clip `tool_end.output`, and strip
/// inline images from non-image tools that the hub discards anyway.
fn compact_for_http_link(mut msg: WireMsg, image_tool_calls: &mut VecDeque<(String, String)>) -> WireMsg {
    if let WireMsg::Event(ref mut env) = msg {
        let sid = env.session_id.clone();
        match &mut env.event {
            AgentEvent::ToolStart { call_id, name, input } => {
                if is_image_tool_name(name) {
                    record_image_tool_call(image_tool_calls, &sid, call_id);
                }
                *input = summarize_tool_input(input);
            }
            AgentEvent::ToolEnd { call_id, ok, output, images } => {
                let is_img = take_image_tool_call(image_tool_calls, &sid, call_id);
                if !is_img {
                    images.clear();
                }
                if is_img {
                    *output = clip_head(output, HTTP_TOOL_IMAGE_OUTPUT_MAX_BYTES);
                } else if *ok {
                    *output = clip_head(output, HTTP_TOOL_OK_OUTPUT_MAX_BYTES);
                } else {
                    *output = clip_tail(output, HTTP_TOOL_ERR_OUTPUT_MAX_BYTES);
                }
            }
            _ => {}
        }
    }
    msg
}

/// Post responses and the visible sessions' events in batches, in order.
/// Unsent frames remain in `pending` across reconnects until `/machine/send`
/// returns 2xx.
#[allow(clippy::too_many_arguments)]
async fn send_loop(
    d: &Arc<Daemon>,
    http: &Http,
    origin: &Origin,
    out: &mut mpsc::UnboundedReceiver<WireMsg>,
    pending: &mut VecDeque<QueuedFrame>,
    next_group_id: &mut u64,
    single_step: &mut bool,
    seen: &Arc<Mutex<Seen>>,
    proxy_cap: &Arc<AtomicUsize>,
    image_tool_calls: &mut VecDeque<(String, String)>,
    mut bus: broadcast::Receiver<EventEnvelope>,
    limit: &AtomicUsize,
) -> Result<()> {
    loop {
        let max = limit.load(Ordering::Relaxed);
        if pending.is_empty() {
            let m = compact_for_http_link(next_out(d, origin, out, &mut bus).await?, image_tool_calls);
            push_pending(pending, next_group_id, &m, max)?;
        }
        if !*single_step && !should_flush_immediately(pending) {
            // A burst of deltas goes out as one request.
            let window = tokio::time::Instant::now() + BATCH_WINDOW;
            while pending.len() < BATCH_MAX && pending.iter().map(|f| f.json.len()).sum::<usize>() < max {
                match tokio::time::timeout_at(window, next_out(d, origin, out, &mut bus)).await {
                    Ok(m) => {
                        let m = compact_for_http_link(m?, image_tool_calls);
                        push_pending(pending, next_group_id, &m, max)?;
                        if should_flush_immediately(pending) {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        }
        let (body, taken) = peek_batch(pending, max, if *single_step { 1 } else { BATCH_MAX });
        let attempted_len = body.len();
        let mut attempt = 1;
        let err = loop {
            match http.post_raw("/machine/send", body.clone(), Duration::from_secs(30)).await {
                Ok(_) => {
                    pending.drain(..taken);
                    break None;
                }
                Err(e) if e.chain().any(|c| c.is::<Unauthorized>()) || is_conflict_409(&e) => {
                    return Err(e);
                }
                Err(e) if is_permanent_4xx(&e) && taken > 1 => {
                    // Split a rejected multi-frame batch immediately so a bad
                    // frame never takes neighbouring responses down with it.
                    break Some((e, SendFailure::SplitBatch));
                }
                Err(e) if http_status(&e) == Some(reqwest::StatusCode::PAYLOAD_TOO_LARGE) => {
                    break Some((e, SendFailure::PayloadTooLarge));
                }
                Err(e) if is_permanent_4xx(&e) => {
                    if attempt >= PERMANENT_4XX_ATTEMPTS {
                        break Some((e, SendFailure::Permanent4xx));
                    }
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    attempt += 1;
                }
                Err(e) if attempt >= SEND_ATTEMPTS => break Some((e, SendFailure::Transient)),
                Err(_) => {
                    tokio::time::sleep(Duration::from_secs(attempt as u64)).await;
                    attempt += 1;
                }
            }
        };
        if let Some((e, kind)) = err {
            match kind {
                SendFailure::SplitBatch => {
                    *single_step = true;
                    continue;
                }
                SendFailure::PayloadTooLarge => {
                    let cur = limit.load(Ordering::Relaxed);
                    if cur > BODY_MIN && attempted_len > BODY_MIN {
                        let shrunk = (cur.min(attempted_len) / 2).max(BODY_MIN);
                        proxy_cap.fetch_min(shrunk, Ordering::Relaxed);
                        limit.store(shrunk, Ordering::Relaxed);
                        reencode_front_group(pending, shrunk)?;
                        *single_step = true;
                        continue;
                    }
                    let status = http_status(&e).map_or(413, |s| s.as_u16());
                    let reason = format!("response rejected by hub (HTTP {status})");
                    if !reject_front_group(pending, next_group_id, seen, &origin.tag(), reason, BODY_MIN)? {
                        return Err(e);
                    }
                    *single_step = !pending.is_empty();
                    continue;
                }
                SendFailure::Permanent4xx => {
                    let reason = match http_status(&e) {
                        Some(s) => format!("response rejected by hub (HTTP {})", s.as_u16()),
                        None => format!("response rejected by hub ({e})"),
                    };
                    if !reject_front_group(pending, next_group_id, seen, &origin.tag(), reason, max)? {
                        return Err(e);
                    }
                    *single_step = !pending.is_empty();
                    continue;
                }
                SendFailure::Transient => {
                    if taken > 1 {
                        *single_step = true;
                    } else if http_status(&e) == Some(reqwest::StatusCode::INTERNAL_SERVER_ERROR)
                        && bump_front_500_cycle(pending)
                    {
                        let reason = "response failed on hub (HTTP 500)".to_string();
                        if !reject_front_group(pending, next_group_id, seen, &origin.tag(), reason, max)? {
                            return Err(e);
                        }
                        *single_step = !pending.is_empty();
                        continue;
                    }
                    return Err(e);
                }
            }
        }
        *single_step = false;
    }
}

async fn next_out(
    d: &Arc<Daemon>,
    origin: &Origin,
    out: &mut mpsc::UnboundedReceiver<WireMsg>,
    bus: &mut broadcast::Receiver<EventEnvelope>,
) -> Result<WireMsg> {
    loop {
        tokio::select! {
            biased;
            m = out.recv() => return m.context("link closed"),
            ev = bus.recv() => match ev {
                // Only the sessions this hub may see.
                Ok(env) => if d.mgr.visible_to(&env.session_id, origin) {
                    return Ok(WireMsg::Event(env));
                },
                Err(broadcast::error::RecvError::Lagged(n)) => eprintln!("hub link: dropped {n} events"),
                Err(_) => bail!("event bus closed"),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hub_urls() {
        assert_eq!(http_url("https://app.example.com/agl/").unwrap(), "https://app.example.com/agl");
        assert_eq!(http_url("wss://app.example.com").unwrap(), "https://app.example.com");
        assert_eq!(http_url("ws://127.0.0.1:8787").unwrap(), "http://127.0.0.1:8787");
        assert!(http_url("app.example.com").is_err());
    }

    #[test]
    fn small_and_large_messages_alike_go_as_base64_parts() {
        let limit = 2048;
        // Small payload carrying WAF-sensitive substrings (`../../../`, `<script>`, SQL):
        // must be base64-wrapped as a single `count: 1` part with zero plaintext leakage.
        let waf_sensitive = WireMsg::Response {
            id: "c:1:create".into(),
            result: Some(json!({"output": "import x from '../../../_lib'; <script>SELECT * FROM users</script>"})),
            error: None,
        };
        let small = encode(&waf_sensitive, 6144).unwrap();
        assert_eq!(small.len(), 1);
        assert!(!small[0].contains("../"), "plaintext path traversal leaked: {}", small[0]);
        assert!(!small[0].contains("<script>"), "plaintext tag leaked: {}", small[0]);
        assert!(!small[0].contains("SELECT"), "plaintext SQL leaked: {}", small[0]);
        let Ok(WireMsg::Part { index: 0, count: 1, data, .. }) = serde_json::from_str::<WireMsg>(&small[0]) else {
            panic!("small message must encode as a count=1 part: {}", small[0]);
        };
        let decoded: WireMsg = serde_json::from_slice(&base64::engine::general_purpose::STANDARD.decode(data).unwrap()).unwrap();
        assert!(matches!(decoded, WireMsg::Response { id, .. } if id == "c:1:create"));

        let text = "x".repeat(10_000);
        let msg = WireMsg::Response { id: "r1".into(), result: Some(json!({"text": text})), error: None };
        let parts = encode(&msg, limit).unwrap();
        assert!(parts.len() > 1);
        let mut joined = Vec::new();
        for (i, p) in parts.iter().enumerate() {
            assert!(p.len() + ENVELOPE <= limit, "part {i} is {} bytes", p.len());
            let Ok(WireMsg::Part { index, count, data, .. }) = serde_json::from_str::<WireMsg>(p) else { panic!("not a part") };
            assert_eq!((index as usize, count as usize), (i, parts.len()));
            joined.extend(base64::engine::general_purpose::STANDARD.decode(data).unwrap());
        }
        assert!(matches!(serde_json::from_slice::<WireMsg>(&joined).unwrap(), WireMsg::Response { .. }));

        let mut queue: VecDeque<String> = parts.into_iter().chain(std::iter::repeat_n("{\"type\":\"x\"}".to_string(), 300)).collect();
        for body in batches(&mut queue, limit) {
            assert!(body.len() <= limit, "batch of {} bytes", body.len());
            serde_json::from_str::<Value>(&body).unwrap();
        }
        assert_eq!(encode(&WireMsg::Paired { token: "t".into() }, limit).unwrap().len(), 1);
    }

    #[test]
    fn pending_batches_remain_queued_until_acknowledged_and_split_on_4xx() {
        let mut state = State::default();
        let r1 = WireMsg::Response { id: "c:1:mkdir".into(), result: Some(json!({"exit_code": 0})), error: None };
        let r2 = WireMsg::Response { id: "c:1:create".into(), result: Some(json!({"id": "s1"})), error: None };
        push_pending(&mut state.pending, &mut state.next_group_id, &r1, 6144).unwrap();
        push_pending(&mut state.pending, &mut state.next_group_id, &r2, 6144).unwrap();
        assert_eq!(state.pending.len(), 2);

        // Peeking a batch does not pop items if the HTTP POST subsequently fails.
        let (body, taken) = peek_batch(&state.pending, 6144, BATCH_MAX);
        assert_eq!(taken, 2);
        assert!(body.len() <= 6144);
        assert_eq!(state.pending.len(), 2, "failed send must leave frames queued for reconnect");

        // Single-step mode isolates the front frame when a multi-frame batch gets a 4xx.
        let (_, single_taken) = peek_batch(&state.pending, 6144, 1);
        assert_eq!(single_taken, 1);
        state.pending.drain(..single_taken);
        assert_eq!(state.pending.len(), 1, "neighbouring response survives");

        // Error classification distinguishes 409, permanent 4xx, and transient 5xx / 429.
        let err_403 = anyhow::Error::new(HttpStatusError { path: "/machine/send".into(), status: reqwest::StatusCode::FORBIDDEN });
        let err_409 = anyhow::Error::new(HttpStatusError { path: "/machine/send".into(), status: reqwest::StatusCode::CONFLICT });
        let err_413 = anyhow::Error::new(HttpStatusError { path: "/machine/send".into(), status: reqwest::StatusCode::PAYLOAD_TOO_LARGE });
        let err_429 = anyhow::Error::new(HttpStatusError { path: "/machine/send".into(), status: reqwest::StatusCode::TOO_MANY_REQUESTS });
        let err_502 = anyhow::Error::new(HttpStatusError { path: "/machine/send".into(), status: reqwest::StatusCode::BAD_GATEWAY });
        assert!(is_permanent_4xx(&err_403));
        assert!(is_permanent_4xx(&err_413));
        assert!(is_conflict_409(&err_409));
        assert!(!is_permanent_4xx(&err_409));
        assert!(!is_permanent_4xx(&err_429));
        assert!(!is_permanent_4xx(&err_502));
    }

    #[test]
    fn rejected_responses_reslice_on_413_degrade_to_error_reply_and_bound_poison_500() {
        let mut state = State::default();
        let big = WireMsg::Response {
            id: "c:1:read".into(),
            result: Some(json!({"content": "a".repeat(3600)})),
            error: None,
        };
        let sibling = WireMsg::Response {
            id: "c:2:stat".into(),
            result: Some(json!({"exists": true})),
            error: None,
        };
        {
            let mut seen = state.seen.lock().unwrap();
            seen.begin("c:1:read");
            seen.finish("c:1:read", &big);
        }
        push_pending(&mut state.pending, &mut state.next_group_id, &big, 6144).unwrap();
        push_pending(&mut state.pending, &mut state.next_group_id, &sibling, 6144).unwrap();
        assert_eq!(state.pending.len(), 2);

        // 1. `413` re-slices the front group into smaller chunks without touching `sibling`.
        reencode_front_group(&mut state.pending, 1500).unwrap();
        let c1_parts = state.pending.iter().filter(|f| f.response_id.as_deref() == Some("c:1:read")).count();
        assert!(c1_parts > 1, "re-encoding at 1500B must split 3.6KB payload into multiple parts");
        assert_eq!(state.pending.back().unwrap().response_id.as_deref(), Some("c:2:stat"));

        // 2. Permanent 4xx on one part drops ALL parts of `c:1:read`, overwrites `Seen` with a
        //    synthetic error response, prepends that compact error frame, and keeps `c:2:stat`.
        let stayed_up = reject_front_group(
            &mut state.pending,
            &mut state.next_group_id,
            &state.seen,
            "hub",
            "response rejected by hub (HTTP 403)".into(),
            1500,
        )
        .unwrap();
        assert!(stayed_up);
        assert_eq!(state.pending.len(), 2);
        let front = state.pending.front().unwrap();
        assert!(front.synthetic_error);
        assert_eq!(front.response_id.as_deref(), Some("c:1:read"));

        let Ok(WireMsg::Part { count: 1, data, .. }) = serde_json::from_str::<WireMsg>(&front.json) else {
            panic!("synthetic error response must fit in 1 part");
        };
        let decoded: WireMsg = serde_json::from_slice(&base64::engine::general_purpose::STANDARD.decode(data).unwrap()).unwrap();
        assert!(matches!(
            &decoded,
            WireMsg::Response { id, result: None, error: Some(err) }
                if id == "c:1:read" && err == "response rejected by hub (HTTP 403)"
        ));
        assert!(matches!(
            state.seen.lock().unwrap().begin("c:1:read"),
            Some(Some(WireMsg::Response { result: None, error: Some(err), .. }))
                if err == "response rejected by hub (HTTP 403)"
        ));

        // 3. If even the synthetic error frame itself is rejected, drop it without recursing
        //    and signal `false` so the caller surfaces the broken endpoint.
        let stayed_up_second = reject_front_group(
            &mut state.pending,
            &mut state.next_group_id,
            &state.seen,
            "hub",
            "response rejected by hub (HTTP 403)".into(),
            1500,
        )
        .unwrap();
        assert!(!stayed_up_second);
        assert_eq!(state.pending.len(), 1);
        assert_eq!(state.pending[0].response_id.as_deref(), Some("c:2:stat"));

        // 4. Poison 500 strikes trigger only after `MAX_POISON_500_CYCLES` healthy-hello cycles.
        assert!(!bump_front_500_cycle(&mut state.pending));
        assert!(!bump_front_500_cycle(&mut state.pending));
        assert!(bump_front_500_cycle(&mut state.pending));
    }

    #[test]
    fn redelivered_requests_run_once() {
        let mut seen = Seen::default();
        assert!(seen.begin("1").is_none());
        assert!(matches!(seen.begin("1"), Some(None)));
        let reply = WireMsg::Response { id: "1".into(), result: Some(json!(1)), error: None };
        seen.finish("1", &reply);
        assert!(matches!(seen.begin("1"), Some(Some(WireMsg::Response { .. }))));
        for i in 0..SEEN_CAP + 1 {
            seen.begin(&format!("x{i}"));
        }
        assert!(seen.begin("1").is_none(), "the oldest ids are forgotten");
    }

    #[test]
    fn urgent_frames_flush_immediately_while_deltas_coalesce() {
        let mut pending = VecDeque::new();
        let mut next_group = 1;
        let delta = WireMsg::Event(EventEnvelope {
            session_id: "s1".into(),
            seq: 1,
            ts: 1,
            event: AgentEvent::TextDelta { text: "hello".into(), phase: None },
        });
        push_pending(&mut pending, &mut next_group, &delta, 6144).unwrap();
        assert!(!should_flush_immediately(&pending), "streaming deltas wait for BATCH_WINDOW");

        let ended = WireMsg::Event(EventEnvelope {
            session_id: "s1".into(),
            seq: 2,
            ts: 2,
            event: AgentEvent::TurnEnded {
                turn_id: "t1".into(),
                outcome: "completed".into(),
                error: None,
                error_code: None,
                usage: None,
                timing: None,
                text: Some("hello".into()),
            },
        });
        push_pending(&mut pending, &mut next_group, &ended, 6144).unwrap();
        assert!(should_flush_immediately(&pending), "turn_ended flushes immediately");

        pending.clear();
        let reply = WireMsg::Response { id: "c:1:turn".into(), result: Some(json!({"ok": true})), error: None };
        push_pending(&mut pending, &mut next_group, &reply, 6144).unwrap();
        assert!(should_flush_immediately(&pending), "RPC responses flush immediately");
    }

    #[test]
    fn http_link_compacts_tool_inputs_outputs_and_non_image_tool_images() {
        let mut image_calls = VecDeque::new();
        let big_code = "fn main() {}\n".repeat(4000);
        let write_start = WireMsg::Event(EventEnvelope {
            session_id: "s1".into(),
            seq: 1,
            ts: 1,
            event: AgentEvent::ToolStart {
                call_id: "c1".into(),
                name: "Write".into(),
                input: json!({ "file_path": "/tmp/app.rs", "content": big_code }),
            },
        });
        let compacted = compact_for_http_link(write_start, &mut image_calls);
        let WireMsg::Event(EventEnvelope { event: AgentEvent::ToolStart { input, .. }, .. }) = compacted else {
            panic!("expected ToolStart");
        };
        assert_eq!(input["file_path"], "/tmp/app.rs");
        assert!(input["content"].as_str().unwrap().starts_with('['));
        assert!(serde_json::to_string(&input).unwrap().len() < 256);

        // Non-image tool: drop inline image and clip ok output to 1 KiB.
        let read_end = WireMsg::Event(EventEnvelope {
            session_id: "s1".into(),
            seq: 2,
            ts: 2,
            event: AgentEvent::ToolEnd {
                call_id: "c1".into(),
                ok: true,
                output: "a".repeat(8000),
                images: vec![crate::protocol::ToolImage {
                    mime_type: "image/png".into(),
                    data: "AAAA".into(),
                    omitted: false,
                }],
            },
        });
        let WireMsg::Event(EventEnvelope { event: AgentEvent::ToolEnd { output, images, .. }, .. }) =
            compact_for_http_link(read_end, &mut image_calls)
        else {
            panic!("expected ToolEnd");
        };
        assert!(images.is_empty(), "non-image tool images must be stripped on HTTP links");
        assert!(output.len() < 1100);

        // Failed non-image tool preserves the error tail.
        let err_end = WireMsg::Event(EventEnvelope {
            session_id: "s1".into(),
            seq: 3,
            ts: 3,
            event: AgentEvent::ToolEnd {
                call_id: "c2".into(),
                ok: false,
                output: format!("{}FINAL_ERROR_LINE", "x".repeat(5000)),
                images: vec![],
            },
        });
        let WireMsg::Event(EventEnvelope { event: AgentEvent::ToolEnd { output, .. }, .. }) =
            compact_for_http_link(err_end, &mut image_calls)
        else {
            panic!("expected ToolEnd");
        };
        assert!(output.ends_with("FINAL_ERROR_LINE"));
        assert!(output.len() < 2200);

        // Image-generation tool keeps both its image and output path.
        let img_start = WireMsg::Event(EventEnvelope {
            session_id: "s1".into(),
            seq: 4,
            ts: 4,
            event: AgentEvent::ToolStart {
                call_id: "img1".into(),
                name: "imageGeneration".into(),
                input: json!({ "prompt": "a red fox" }),
            },
        });
        let _ = compact_for_http_link(img_start, &mut image_calls);
        let img_end = WireMsg::Event(EventEnvelope {
            session_id: "s1".into(),
            seq: 5,
            ts: 5,
            event: AgentEvent::ToolEnd {
                call_id: "img1".into(),
                ok: true,
                output: "saved to /tmp/fox.png".into(),
                images: vec![crate::protocol::ToolImage {
                    mime_type: "image/png".into(),
                    data: "BBBB".into(),
                    omitted: false,
                }],
            },
        });
        let WireMsg::Event(EventEnvelope { event: AgentEvent::ToolEnd { output, images, .. }, .. }) =
            compact_for_http_link(img_end, &mut image_calls)
        else {
            panic!("expected ToolEnd");
        };
        assert_eq!(output, "saved to /tmp/fox.png");
        assert_eq!(images.len(), 1);
        assert_eq!(images[0].data, "BBBB");

        // Multi-byte UTF-8 characters after keywords must never panic.
        assert!(!is_image_tool_name("image生成"));
        assert!(is_image_tool_name("edit—image"));
        assert!(is_image_tool_name("generate—image"));
        assert!(is_image_tool_name("image_gen"));
    }
}
