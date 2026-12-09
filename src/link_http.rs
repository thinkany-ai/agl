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
use crate::daemon::{dispatch, machine_info, Daemon};
use crate::link::{set_status, store_token};
use crate::protocol::{EventEnvelope, WireMsg};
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
/// Permanent 4xx rejections tolerated on a single frame across reconnects
/// before dropping it so one poison frame cannot wedge the link forever.
const MAX_PERMANENT_4XX: u8 = 2;
/// Max queued event frames retained across transient send stalls; responses
/// are never dropped by this cap.
const PENDING_EVENT_CAP: usize = 2048;
/// Request ids remembered for redelivery.
const SEEN_CAP: usize = 1024;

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

/// Whether `e` is a deterministic client rejection (4xx other than 401/408/429)
/// where resending the exact same frame forever cannot succeed.
fn is_permanent_4xx(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        c.downcast_ref::<HttpStatusError>().is_some_and(|h| {
            let code = h.status.as_u16();
            (400..500).contains(&code) && !matches!(code, 401 | 408 | 429)
        })
    })
}

/// One encoded `WireMsg::Part` waiting to be acknowledged by `/machine/send`.
#[derive(Clone, Debug)]
struct QueuedFrame {
    json: String,
    is_response: bool,
    permanent_4xx: u8,
}

/// What a link has received, answered, and queued to send; survives reconnects
/// so neither in-flight replies nor unsent batches are lost when a connection drops.
pub struct State {
    ack: Option<u64>,
    seen: Arc<Mutex<Seen>>,
    out_tx: mpsc::UnboundedSender<WireMsg>,
    out_rx: mpsc::UnboundedReceiver<WireMsg>,
    pending: VecDeque<QueuedFrame>,
    max_body: Option<usize>,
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
            max_body: None,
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
    let initial = state
        .max_body
        .or(link.max_body)
        .unwrap_or(BODY_DEFAULT)
        .clamp(BODY_MIN, BODY_MAX);
    let limit = Arc::new(AtomicUsize::new(initial));
    // Subscribe before `hello` so no event falls in between.
    let bus = d.mgr.bus.subscribe();
    let hello = WireMsg::Hello { machine: machine_info(&cfg, &crate::session::Origin::Hub { url: hub.to_string(), share_local: false }).await };
    // In parts too if it must: a machine with many agents says a lot.
    for body in batches(&mut encode(&hello, limit.load(Ordering::Relaxed))?.into(), limit.load(Ordering::Relaxed)) {
        http.post_raw("/machine/send", body, Duration::from_secs(30)).await?;
    }
    set_status(d, hub, "connected");
    eprintln!("hub link {hub}: connected (http)");

    let State { ack, seen, out_tx, out_rx, pending, max_body } = state;
    let origin = Origin::Hub { url: hub.clone(), share_local: link.share_local };
    let out = out_tx.clone();
    tokio::select! {
        r = poll_loop(d, &http, &origin, link.max_body, out, ack, seen, max_body, &limit) => r,
        r = send_loop(d, &http, &origin, out_rx, pending, bus, &limit) => r,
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

/// Queue one outbound message onto `pending`. Responses are always retained;
/// events respect `PENDING_EVENT_CAP` so prolonged outages cannot grow memory
/// without bound (the hub resyncs missed events from `session.history`).
fn push_pending(pending: &mut VecDeque<QueuedFrame>, msg: &WireMsg, limit: usize) -> Result<()> {
    let is_response = matches!(msg, WireMsg::Response { .. });
    if !is_response && pending.iter().filter(|f| !f.is_response).count() >= PENDING_EVENT_CAP {
        return Ok(());
    }
    for json in encode(msg, limit)? {
        pending.push_back(QueuedFrame { json, is_response, permanent_4xx: 0 });
    }
    Ok(())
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
    limit: &AtomicUsize,
) -> Result<()> {
    loop {
        let r = http
            .post("/machine/poll", &json!({"ack": *ack, "wait_ms": POLL_WAIT_MS}), Duration::from_millis(POLL_WAIT_MS + 15_000))
            .await?;
        let announced = body_limit(&r);
        *max_body = announced;
        let effective = announced.or(configured_max_body).unwrap_or(BODY_MAX).clamp(BODY_MIN, BODY_MAX);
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
                let reply = WireMsg::reply(id.clone(), dispatch(&d, &method, params, &origin).await);
                seen.lock().unwrap().finish(&id, &reply);
                let _ = out.send(reply);
            });
        }
        if let Some(c) = r["cursor"].as_u64() {
            *ack = Some(c);
        }
    }
}

/// Post responses and the visible sessions' events in batches, in order.
/// Unsent frames remain in `pending` across reconnects until `/machine/send`
/// returns 2xx.
async fn send_loop(
    d: &Arc<Daemon>,
    http: &Http,
    origin: &Origin,
    out: &mut mpsc::UnboundedReceiver<WireMsg>,
    pending: &mut VecDeque<QueuedFrame>,
    mut bus: broadcast::Receiver<EventEnvelope>,
    limit: &AtomicUsize,
) -> Result<()> {
    let mut single_step = false;
    loop {
        let max = limit.load(Ordering::Relaxed);
        if pending.is_empty() {
            let m = next_out(d, origin, out, &mut bus).await?;
            push_pending(pending, &m, max)?;
        }
        if !single_step {
            // A burst of deltas goes out as one request.
            let window = tokio::time::Instant::now() + BATCH_WINDOW;
            while pending.len() < BATCH_MAX && pending.iter().map(|f| f.json.len()).sum::<usize>() < max {
                match tokio::time::timeout_at(window, next_out(d, origin, out, &mut bus)).await {
                    Ok(m) => push_pending(pending, &m?, max)?,
                    Err(_) => break,
                }
            }
        }
        let (body, taken) = peek_batch(pending, max, if single_step { 1 } else { BATCH_MAX });
        let mut attempt = 1;
        let err = loop {
            match http.post_raw("/machine/send", body.clone(), Duration::from_secs(30)).await {
                Ok(_) => {
                    pending.drain(..taken);
                    break None;
                }
                Err(e) if e.chain().any(|c| c.is::<Unauthorized>()) => return Err(e),
                Err(e) if is_permanent_4xx(&e) && taken > 1 => {
                    // Split a rejected multi-frame batch immediately so a bad
                    // frame never takes neighbouring responses down with it.
                    break Some((e, true));
                }
                Err(e) if attempt >= SEND_ATTEMPTS => break Some((e, false)),
                Err(_) => {
                    tokio::time::sleep(Duration::from_secs(attempt as u64)).await;
                    attempt += 1;
                }
            }
        };
        if let Some((e, split_batch)) = err {
            if split_batch {
                single_step = true;
                continue;
            }
            if taken == 1 && is_permanent_4xx(&e) {
                if let Some(front) = pending.front_mut() {
                    front.permanent_4xx = front.permanent_4xx.saturating_add(1);
                    if front.permanent_4xx >= MAX_PERMANENT_4XX {
                        let kind = if front.is_response { "response" } else { "event" };
                        eprintln!("hub link {}: dropping {} frame after repeated 4xx ({e:#})", origin.tag(), kind);
                        pending.pop_front();
                    }
                }
            }
            return Err(e);
        }
        single_step = false;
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
        push_pending(&mut state.pending, &r1, 6144).unwrap();
        push_pending(&mut state.pending, &r2, 6144).unwrap();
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

        // Error classification distinguishes permanent 4xx from transient 5xx / 429 / 401.
        let err_403 = anyhow::Error::new(HttpStatusError { path: "/machine/send".into(), status: reqwest::StatusCode::FORBIDDEN });
        let err_429 = anyhow::Error::new(HttpStatusError { path: "/machine/send".into(), status: reqwest::StatusCode::TOO_MANY_REQUESTS });
        let err_502 = anyhow::Error::new(HttpStatusError { path: "/machine/send".into(), status: reqwest::StatusCode::BAD_GATEWAY });
        assert!(is_permanent_4xx(&err_403));
        assert!(!is_permanent_4xx(&err_429));
        assert!(!is_permanent_4xx(&err_502));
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
}
