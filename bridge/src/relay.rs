//! A relay that lets a plugin outside the LAN reach a bridge behind NAT (Go: internal/relay).
//! Both sides dial out to the relay, which pairs them by room and copies WebSocket frames between
//! them without interpreting them (end-to-end encryption is the bridge's and plugin's job,
//! ADR 0007/0010).
//!
//! ```text
//! bridge ──/v1/relay/bridge?room=R──▶ relay   (control: one per bridge, long-lived)
//! plugin ──/v1/relay/client?room=R──▶ relay ──{"type":"session","id":S}──▶ bridge
//! bridge ──/v1/relay/accept?room=R&session=S──▶ relay  ⇄ frames ⇄ plugin
//!
//! The relay also serves the MCP gateway for Muse-initiated writes into
//! permitted notes (ADR 0025, `docs/spec/muse-write.md` table 3,
//! `crate::relmcp`): `POST /mcp` (streamable HTTP, no room id in the URL, no
//! SSE stream in this slice — `GET /mcp` is 405). A Muse-side write passes
//! through the relay in plaintext only for a note the user permitted per
//! note; a lasso ask stays encrypted end to end, and the relay never logs or
//! stores note text. The relay forwards one tool call over the bridge's
//! control connection as `{"type":"mcp",...}` and waits at most 10 s for the
//! `{"type":"mcp_result",...}` answer; it holds no queue (R4/R5).
//! ```

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::{ConnectInfo, FromRequest, Request};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::{SinkExt, StreamExt};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, oneshot};

use crate::relmcp::{
    BRIDGE_WAIT, MCP_PATH, MCP_RATE_LIMIT_PER_MIN, McpGateway, build_mcp_frame, log_line, new_call_id, parse_mcp_result, valid_mcp_token_hash,
};
use crate::relmcp::{BridgeCall, BridgeError};
use crate::stats::Stats;

pub const BRIDGE_PATH: &str = "/v1/relay/bridge";
pub const CLIENT_PATH: &str = "/v1/relay/client";
pub const ACCEPT_PATH: &str = "/v1/relay/accept";

/// Close codes sent to the plugin.
pub const STATUS_BRIDGE_OFFLINE: u16 = 4404;
pub const STATUS_ROOM_BUSY: u16 = 4429;
/// Sent to a bridge when the relay has no room left for a new one.
pub const STATUS_RELAY_FULL: u16 = 4503;
const STATUS_GOING_AWAY: u16 = 1001;
const STATUS_NORMAL: u16 = 1000;
const STATUS_POLICY_VIOLATION: u16 = 1008;

const MAX_FRAME_BYTES: usize = 1 << 20;
const MAX_SESSIONS_PER_ROOM: usize = 4;
/// Bounds the memory anyone can make the relay use: a room is created by any connection naming a
/// new id, and ids are free to invent.
const MAX_ROOMS: usize = 10_000;
const ACCEPT_TIMEOUT: Duration = Duration::from_secs(10);
/// How often the relay pings each side to measure the round trip (ADR 0021). One ping at a time per
/// side: a pong is matched to the ping it answers by its payload, a late or foreign pong is ignored.
const DEFAULT_PING_EVERY: Duration = Duration::from_secs(20);

/// The current UTC day number (days since 1970-01-01).
fn today() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() / 86_400).unwrap_or(0)
}

/// Measures how long a side takes to answer the relay's WebSocket pings. At most one ping is out;
/// its payload is a counter, and only the pong that carries it is timed.
struct Pinger {
    sent: Option<(u64, Instant)>,
    next: u64,
}

impl Pinger {
    fn new() -> Pinger {
        Pinger { sent: None, next: 1 }
    }
    /// The ping to send now, or None while the last one is still unanswered.
    fn ping(&mut self, now: Instant) -> Option<Message> {
        if self.sent.is_some() {
            return None;
        }
        let n = self.next;
        self.next += 1;
        self.sent = Some((n, now));
        Some(Message::Ping(n.to_be_bytes().to_vec().into()))
    }
    /// The milliseconds a pong took, if it answers the ping that is out.
    fn pong(&mut self, payload: &[u8], now: Instant) -> Option<u64> {
        let (n, at) = self.sent?;
        if payload != n.to_be_bytes() {
            return None;
        }
        self.sent = None;
        Some(now.saturating_duration_since(at).as_millis().min(u64::MAX as u128) as u64)
    }
}
const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(15 * 60);
pub const DEFAULT_ROOM_BYTES_PER_SEC: i64 = 4 << 20;
pub const DEFAULT_ROOM_BURST: i64 = 16 << 20;

/// Derives the relay room from the bridge token. The relay only ever sees this hash, never the
/// token itself.
pub fn room_id(token: &str) -> String {
    let h = Sha256::digest(format!("spellink-room-v1:{token}").as_bytes());
    hex::encode(&h[..16])
}

fn valid_room(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

// ---- limits ----

/// Allows each source address a number of attempts per window: a fixed window per address, enough
/// to keep one address from using a relay up. Addresses that have gone quiet are forgotten, so the
/// table cannot grow without bound either.
pub struct Limiter {
    max: usize,
    window: Duration,
    hits: Mutex<HashMap<String, (Instant, usize)>>,
}

impl Limiter {
    pub fn new(max: usize, window: Duration) -> Self {
        Limiter { max, window, hits: Mutex::new(HashMap::new()) }
    }

    /// Records an attempt from `key` at `now` and reports whether it is within the limit.
    pub fn allow(&self, key: &str, now: Instant) -> bool {
        let mut hits = self.hits.lock().unwrap();
        if hits.len() > 4096 {
            let window = self.window;
            hits.retain(|_, (start, _)| now.saturating_duration_since(*start) <= window);
        }
        let e = hits.entry(key.to_string()).or_insert((now, 0));
        if now.saturating_duration_since(e.0) >= self.window {
            *e = (now, 0);
        }
        e.1 += 1;
        e.1 <= self.max
    }

    pub fn tracked(&self) -> usize {
        self.hits.lock().unwrap().len()
    }
}

/// A token bucket: `rate` bytes per second refill it up to `burst`. One room's share of bandwidth.
pub struct ShareBucket {
    rate: f64,
    burst: f64,
    state: Mutex<(f64, Instant)>,
}

impl ShareBucket {
    pub fn new(rate: i64, burst: i64, now: Instant) -> Self {
        let rate = if rate <= 0 { DEFAULT_ROOM_BYTES_PER_SEC } else { rate } as f64;
        let burst = if burst <= 0 { DEFAULT_ROOM_BURST } else { burst } as f64;
        ShareBucket { rate, burst, state: Mutex::new((burst, now)) }
    }

    pub fn rate(&self) -> f64 {
        self.rate
    }
    pub fn burst(&self) -> f64 {
        self.burst
    }

    /// Spends `n` bytes and says how long to wait before sending more (zero: no need).
    pub fn take(&self, n: u64, now: Instant) -> Duration {
        let mut st = self.state.lock().unwrap();
        let elapsed = now.saturating_duration_since(st.1).as_secs_f64();
        st.0 = self.burst.min(st.0 + elapsed * self.rate);
        st.1 = now;
        st.0 -= n as f64;
        if st.0 >= 0.0 { Duration::ZERO } else { Duration::from_secs_f64(-st.0 / self.rate) }
    }
}

/// Names who is connecting. Behind a proxy or tunnel (Cloudflare) the connection comes from the
/// proxy, so the real address is in a header — but only if the operator said the proxy can be
/// trusted: a header sent by anyone else would let a client pick its own identity.
fn source_of(headers: &HeaderMap, peer: SocketAddr, trust_proxy: bool) -> String {
    if trust_proxy {
        if let Some(ip) = headers.get("cf-connecting-ip").and_then(|v| v.to_str().ok()).map(str::trim) {
            if !ip.is_empty() {
                return ip.to_string();
            }
        }
        if let Some(x) = headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()) {
            if !x.is_empty() {
                return x.split(',').next().unwrap_or("").trim().to_string();
            }
        }
    }
    peer.ip().to_string()
}

// ---- the server ----

enum Ctrl {
    /// Tell the bridge a plugin wants a session; the answer says whether the frame was written.
    Session { frame: String, written: oneshot::Sender<bool> },
    /// One MCP tool call for the bridge; the answer says whether the frame was written.
    /// The bridge's `mcp_result` is correlated by `call_id` (see `Inner::mcp_pending`).
    McpCall { frame: String, call_id: String, written: oneshot::Sender<bool> },
    /// Another control connection took the room.
    Replaced,
}

struct CtrlHandle {
    epoch: u64,
    tx: mpsc::Sender<Ctrl>,
}

struct Room {
    bucket: Arc<ShareBucket>,
    ctrl: Option<CtrlHandle>,
    pending: HashMap<String, oneshot::Sender<WebSocket>>,
    sessions: usize,
}

/// What an operator can set. Public so tests can use small values.
#[derive(Clone)]
pub struct Config {
    pub max_rooms: usize,
    /// Take the client's address from Cf-Connecting-Ip / X-Forwarded-For. Set it only when the
    /// relay is reachable solely through such a proxy or tunnel.
    pub trust_proxy: bool,
    /// Ends a session in which no frame has passed for this long. An answer being written sends
    /// a frame every few seconds, so a live session is never idle.
    pub idle_timeout: Duration,
    /// How often each side is pinged to time its answer (ADR 0021).
    pub ping_every: Duration,
    /// One room's share of bandwidth, counting both directions (defaults 4 MiB/s and 16 MiB: an
    /// answer is hundreds of KB). Beyond it the room is slowed, not cut.
    pub room_bytes_per_sec: i64,
    pub room_burst: i64,
    /// Attempts per address per minute, per kind of connection: a plugin connects once per
    /// question (and when reconnecting); a bridge keeps one control connection and opens one more
    /// per plugin session.
    pub clients_per_min: usize,
    pub bridges_per_min: usize,
    pub accepts_per_min: usize,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            max_rooms: MAX_ROOMS,
            trust_proxy: false,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            ping_every: DEFAULT_PING_EVERY,
            room_bytes_per_sec: DEFAULT_ROOM_BYTES_PER_SEC,
            room_burst: DEFAULT_ROOM_BURST,
            clients_per_min: 60,
            bridges_per_min: 12,
            accepts_per_min: 120,
        }
    }
}

type LogFn = Arc<dyn Fn(&str) + Send + Sync>;

struct Inner {
    cfg: Config,
    log: LogFn,
    clients: Limiter,
    bridges: Limiter,
    accepts: Limiter,
    rooms: Mutex<HashMap<String, Room>>,
    next_epoch: AtomicU64,
    stats: Arc<Stats>,
    /// MCP token hash -> room (ADR 0025 §3). The relay stores only the hash,
    /// never the token; a bridge registers its hash over its control
    /// connection, and the gateway resolves the room from it.
    mcp_tokens: Arc<Mutex<HashMap<String, String>>>,
    /// Calls per token hash per minute (proposed 60; `relmcp::MCP_RATE_LIMIT_PER_MIN`).
    mcp_limiter: Arc<Limiter>,
    /// MCP calls waiting for a bridge answer, by call id.
    mcp_pending: Mutex<HashMap<String, oneshot::Sender<Result<serde_json::Value, BridgeError>>>>,
}

/// The relay. It keeps everything in memory; restarting it just makes bridges reconnect.
#[derive(Clone)]
pub struct Relay(Arc<Inner>);

#[derive(Clone, Copy)]
enum Kind {
    Bridge,
    Client,
    Accept,
}

impl Relay {
    pub fn new(cfg: Config, log: LogFn) -> Relay {
        Relay::with_stats(cfg, log, Arc::new(Stats::new()))
    }

    /// A relay that counts into `stats` (the command shares it with a task that keeps it on disk).
    pub fn with_stats(cfg: Config, log: LogFn, stats: Arc<Stats>) -> Relay {
        let minute = Duration::from_secs(60);
        Relay(Arc::new(Inner {
            clients: Limiter::new(cfg.clients_per_min, minute),
            bridges: Limiter::new(cfg.bridges_per_min, minute),
            accepts: Limiter::new(cfg.accepts_per_min, minute),
            cfg,
            log,
            rooms: Mutex::new(HashMap::new()),
            next_epoch: AtomicU64::new(1),
            stats,
            mcp_tokens: Arc::new(Mutex::new(HashMap::new())),
            mcp_limiter: Arc::new(Limiter::new(MCP_RATE_LIMIT_PER_MIN, minute)),
            mcp_pending: Mutex::new(HashMap::new()),
        }))
    }

    pub fn router(&self) -> Router {
        let health = self.clone();
        let stats = self.0.stats.clone();
        let mk = |me: &Relay, kind: Kind| {
            let me = me.clone();
            get(move |ci: ConnectInfo<SocketAddr>, req: Request| {
                let me = me.clone();
                async move { me.handle(kind, ci.0, req).await }
            })
        };
        Router::new()
            .route(
                "/health",
                get(move || async move {
                    let n = health.0.rooms.lock().unwrap().len();
                    ([(header::CONTENT_TYPE, "application/json")], format!("{{\"ok\":true,\"bridges\":{n}}}\n"))
                }),
            )
            .route("/v1/stats", get(move || async move { ([(header::CONTENT_TYPE, "application/json"), (header::CACHE_CONTROL, "no-store")], stats.json()) }))
            .route(BRIDGE_PATH, mk(self, Kind::Bridge))
            .route(CLIENT_PATH, mk(self, Kind::Client))
            .route(ACCEPT_PATH, mk(self, Kind::Accept))
            .route(
                MCP_PATH,
                get(|| async { (StatusCode::METHOD_NOT_ALLOWED, "GET /mcp is not supported: this gateway serves streamable HTTP over POST only, with no SSE stream in this slice\n") }).post({
                    let me = self.clone();
                    move |headers: HeaderMap, body: Bytes| {
                        let me = me.clone();
                        async move { me.handle_mcp(headers, body).await }
                    }
                }),
            )
    }

    /// Registers an MCP token hash for a room (the bridge's control
    /// connection sends this; re-registration replaces it). Test and operator
    /// use only: the Bridge App token-issuing screen is a later slice.
    pub fn register_mcp_token_hash(&self, token_hash: &str, room: &str) {
        if valid_mcp_token_hash(token_hash) {
            self.0.mcp_tokens.lock().unwrap().insert(token_hash.to_string(), room.to_string());
        }
    }

    /// The room an MCP token hash belongs to, if it is registered.
    pub fn mcp_room_for_hash(&self, token_hash: &str) -> Option<String> {
        self.0.mcp_tokens.lock().unwrap().get(token_hash).cloned()
    }

    /// Drops an MCP token hash, so the old token stops working at once (the
    /// bridge sends this when its token is rotated or revoked). Only the
    /// room the hash belongs to may drop it: a hash bound to another room
    /// is left alone.
    pub fn revoke_mcp_token_hash(&self, token_hash: &str, room: &str) {
        let mut tokens = self.0.mcp_tokens.lock().unwrap();
        if tokens.get(token_hash).is_some_and(|r| r == room) {
            tokens.remove(token_hash);
        }
    }

    /// Drops every MCP token hash bound to a room. Called when the room's
    /// bridge control connection ends or is replaced, so a token rotated
    /// or revoked while the bridge was offline cannot survive at the
    /// relay: the next connection registers only the current hash.
    pub fn drop_mcp_tokens_for_room(&self, room: &str) {
        self.0.mcp_tokens.lock().unwrap().retain(|_, r| r != room);
    }

    /// The gateway's bridge: forwards one tool call over the room's control
    /// connection and waits for the bridge's answer (R2/R4–R7). The relay
    /// holds no queue: an offline bridge, or one that does not answer within
    /// `BRIDGE_WAIT` (10 s), fails the call.
    pub async fn call_bridge_mcp(&self, room: &str, tool: &str, arguments: serde_json::Value) -> Result<serde_json::Value, BridgeError> {
        // One deadline for the whole call (R5): sending, the written
        // confirmation, and waiting for the reply share BRIDGE_WAIT
        // between them, instead of each getting its own 10 s. A stage
        // that runs out of time is a timeout, not "offline".
        let deadline = tokio::time::Instant::now() + BRIDGE_WAIT;
        let call_id = new_call_id();
        let frame = build_mcp_frame(&call_id, tool, &arguments);
        let ctrl = {
            let rooms = self.0.rooms.lock().unwrap();
            rooms.get(room).and_then(|r| r.ctrl.as_ref().map(|c| c.tx.clone()))
        };
        let Some(ctrl) = ctrl else { return Err(BridgeError::Offline) };
        let (written_tx, written_rx) = oneshot::channel();
        let (reply_tx, reply_rx) = oneshot::channel();
        self.0.mcp_pending.lock().unwrap().insert(call_id.clone(), reply_tx);
        let cleanup = |relay: &Relay| {
            relay.0.mcp_pending.lock().unwrap().remove(&call_id);
        };
        match tokio::time::timeout_at(deadline, ctrl.send(Ctrl::McpCall { frame, call_id: call_id.clone(), written: written_tx })).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => {
                cleanup(self);
                return Err(BridgeError::Offline);
            }
            Err(_) => {
                cleanup(self);
                return Err(BridgeError::Timeout);
            }
        }
        match tokio::time::timeout_at(deadline, written_rx).await {
            Ok(Ok(true)) => {}
            Ok(_) => {
                cleanup(self);
                return Err(BridgeError::Offline);
            }
            Err(_) => {
                cleanup(self);
                return Err(BridgeError::Timeout);
            }
        }
        match tokio::time::timeout_at(deadline, reply_rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => {
                cleanup(self);
                Err(BridgeError::Offline)
            }
            Err(_) => {
                cleanup(self);
                Err(BridgeError::Timeout)
            }
        }
    }

    /// Handles one `POST /mcp` body: a JSON-RPC 2.0 request answered by the
    /// gateway, or a 204 for a notification. A body that is not JSON-RPC at
    /// all is a parse error. Only metadata is logged (I4).
    async fn handle_mcp(&self, headers: HeaderMap, body: Bytes) -> Response {
        let authorization = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).map(str::to_string);
        let parsed: Result<serde_json::Value, _> = serde_json::from_slice(&body);
        let Ok(body) = parsed else {
            let err = serde_json::json!({"jsonrpc": "2.0", "id": null, "error": {"code": crate::relmcp::rpc_code::PARSE_ERROR, "message": "parse error"}});
            return (StatusCode::OK, [(header::CONTENT_TYPE, "application/json")], format!("{err}\n")).into_response();
        };
        let method = body.get("method").and_then(|m| m.as_str()).unwrap_or("").to_string();
        let tool = body.get("params").and_then(|p| p.get("name")).and_then(|n| n.as_str()).unwrap_or("").to_string();
        let text_len = body.get("params").and_then(|p| p.get("arguments")).and_then(|a| a.get("text")).and_then(|t| t.as_str()).map(|t| t.chars().count()).unwrap_or(0);
        let note_id = body.get("params").and_then(|p| p.get("arguments")).and_then(|a| a.get("note_id")).and_then(|n| n.as_str()).map(str::to_string);
        let gateway = McpGateway::new(self.0.mcp_tokens.clone(), self.0.mcp_limiter.clone(), Arc::new(RelayBridgeCall { relay: self.clone() }));
        match gateway.handle(&body, authorization.as_deref()).await {
            None => StatusCode::NO_CONTENT.into_response(),
            Some(resp) => {
                if method == "tools/call" {
                    let result = if resp.get("error").is_some() { resp["error"]["message"].as_str().unwrap_or("error") } else { "ok" };
                    // The log line carries the tool, the result, and the text
                    // length only — never the note text (I4).
                    self.log(&log_line(&tool, result, text_len, note_id.as_deref()));
                }
                (StatusCode::OK, [(header::CONTENT_TYPE, "application/json")], format!("{resp}\n")).into_response()
            }
        }
    }

    fn log(&self, s: &str) {
        (self.0.log)(s);
    }

    /// Applies a limit before anything is allocated for a connection. Over the limit: 429.
    fn admit(&self, kind: Kind, headers: &HeaderMap, peer: SocketAddr) -> Result<(), Response> {
        let l = match kind {
            Kind::Bridge => &self.0.bridges,
            Kind::Client => &self.0.clients,
            Kind::Accept => &self.0.accepts,
        };
        if l.allow(&source_of(headers, peer, self.0.cfg.trust_proxy), Instant::now()) {
            return Ok(());
        }
        self.0.stats.refused(today(), "rate");
        Err((StatusCode::TOO_MANY_REQUESTS, [(header::RETRY_AFTER, "60")], "too many connections from this address\n").into_response())
    }

    async fn handle(&self, kind: Kind, peer: SocketAddr, req: Request<Body>) -> Response {
        if let Err(r) = self.admit(kind, req.headers(), peer) {
            return r;
        }
        let query = req.uri().query().unwrap_or("").to_string();
        let param = |name: &str| -> String { query.split('&').filter_map(|kv| kv.split_once('=')).find(|(k, _)| *k == name).map(|(_, v)| v.to_string()).unwrap_or_default() };
        let room = param("room");
        if !valid_room(&room) {
            self.0.stats.refused(today(), "bad_room");
            return (StatusCode::BAD_REQUEST, "bad room\n").into_response();
        }
        let session = param("session");
        let upgrade = match WebSocketUpgrade::from_request(req, &()).await {
            Ok(u) => u,
            Err(e) => return e.into_response(),
        };
        let me = self.clone();
        upgrade.max_message_size(MAX_FRAME_BYTES).max_frame_size(MAX_FRAME_BYTES).on_upgrade(move |sock| async move {
            match kind {
                Kind::Bridge => me.bridge(sock, room).await,
                Kind::Client => me.client(sock, room).await,
                Kind::Accept => me.accept(sock, room, session).await,
            }
        })
    }

    /// Forgets a room with no bridge and no sessions.
    fn drop_if_idle(rooms: &mut HashMap<String, Room>, id: &str) {
        if rooms.get(id).is_some_and(|r| r.ctrl.is_none() && r.sessions == 0) {
            rooms.remove(id);
        }
    }

    /// Holds a bridge's control connection open; a newer one for the same room wins.
    async fn bridge(&self, mut sock: WebSocket, id: String) {
        let (tx, mut rx) = mpsc::channel::<Ctrl>(8);
        let epoch = self.0.next_epoch.fetch_add(1, Ordering::Relaxed);
        let full = {
            let mut rooms = self.0.rooms.lock().unwrap();
            if !rooms.contains_key(&id) && rooms.len() >= self.0.cfg.max_rooms {
                true
            } else {
                let cfg = &self.0.cfg;
                let rm = rooms.entry(id.clone()).or_insert_with(|| Room { bucket: Arc::new(ShareBucket::new(cfg.room_bytes_per_sec, cfg.room_burst, Instant::now())), ctrl: None, pending: HashMap::new(), sessions: 0 });
                if let Some(old) = rm.ctrl.replace(CtrlHandle { epoch, tx }) {
                    let _ = old.tx.try_send(Ctrl::Replaced);
                    // The replaced connection's token hashes go with it;
                    // the new connection registers only its current hash,
                    // after this point, so nothing current is dropped.
                    self.drop_mcp_tokens_for_room(&id);
                }
                false
            }
        };
        if full {
            self.0.stats.refused(today(), "full");
            self.log("relay full: refused a new room");
            close_with(&mut sock, STATUS_RELAY_FULL, "relay is full").await;
            return;
        }
        self.log(&format!("bridge up: room {}…", &id[..8]));
        // Reading keeps pings/pongs flowing and tells us when the bridge goes away.
        let mut pinger = Pinger::new();
        let mut tick = tokio::time::interval_at((Instant::now() + self.0.cfg.ping_every).into(), self.0.cfg.ping_every);
        loop {
            tokio::select! {
                _ = tick.tick() => {
                    if let Some(p) = pinger.ping(Instant::now()) {
                        if sock.send(p).await.is_err() { break; }
                    }
                }
                m = sock.recv() => match m {
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    Some(Ok(Message::Pong(p))) => {
                        if let Some(ms) = pinger.pong(&p, Instant::now()) { self.0.stats.ping_bridge(today(), ms); }
                    }
                    Some(Ok(Message::Text(t))) => {
                        // The bridge talks back on its control connection:
                        // registering an MCP token hash, or answering an MCP
                        // call. Anything else is ignored, as before.
                        if let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) {
                            match v["type"].as_str() {
                                Some("mcp_token") => {
                                    if let Some(h) = v["token_hash"].as_str() {
                                        self.register_mcp_token_hash(h, &id);
                                    }
                                }
                                Some("mcp_token_revoke") => {
                                    if let Some(h) = v["token_hash"].as_str() {
                                        self.revoke_mcp_token_hash(h, &id);
                                    }
                                }
                                Some("mcp_result") => {
                                    if let Some((call_id, result)) = parse_mcp_result(&t) {
                                        if let Some(tx) = self.0.mcp_pending.lock().unwrap().remove(&call_id) {
                                            let _ = tx.send(result);
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    Some(Ok(_)) => {}
                },
                c = rx.recv() => match c {
                    Some(Ctrl::Session { frame, written }) => {
                        let ok = sock.send(Message::Text(frame.into())).await.is_ok();
                        let _ = written.send(ok);
                        if !ok { break; }
                    }
                    Some(Ctrl::McpCall { frame, written, .. }) => {
                        let ok = sock.send(Message::Text(frame.into())).await.is_ok();
                        let _ = written.send(ok);
                        if !ok { break; }
                    }
                    Some(Ctrl::Replaced) | None => {
                        close_with(&mut sock, STATUS_GOING_AWAY, "replaced").await;
                        break;
                    }
                },
            }
        }
        let mut was_current = false;
        {
            let mut rooms = self.0.rooms.lock().unwrap();
            if let Some(rm) = rooms.get_mut(&id) {
                if rm.ctrl.as_ref().is_some_and(|c| c.epoch == epoch) {
                    rm.ctrl = None;
                    was_current = true;
                    Self::drop_if_idle(&mut rooms, &id);
                }
            }
        }
        if was_current {
            // The bridge is gone: its token hashes must not outlive it,
            // or a rotation/revocation made while offline would leave
            // the old token working at the relay.
            self.drop_mcp_tokens_for_room(&id);
        }
        self.log(&format!("bridge down: room {}…", &id[..8]));
    }

    /// Asks the room's bridge to open a session and waits until it is piped through.
    async fn client(&self, mut sock: WebSocket, id: String) {
        let began = Instant::now();
        let sid = random_session_id();
        let (accepted_tx, accepted_rx) = oneshot::channel::<WebSocket>();
        enum Admit {
            Offline,
            Busy,
            Ok(mpsc::Sender<Ctrl>, Arc<ShareBucket>),
        }
        let admit = {
            let mut rooms = self.0.rooms.lock().unwrap();
            match rooms.get_mut(&id).filter(|r| r.ctrl.is_some()) {
                None => Admit::Offline,
                Some(rm) if rm.sessions >= MAX_SESSIONS_PER_ROOM => Admit::Busy,
                Some(rm) => {
                    rm.sessions += 1;
                    rm.pending.insert(sid.clone(), accepted_tx);
                    Admit::Ok(rm.ctrl.as_ref().map(|c| c.tx.clone()).unwrap(), rm.bucket.clone())
                }
            }
        };
        let (ctrl, bucket) = match admit {
            Admit::Offline => {
                self.0.stats.refused(today(), "offline");
                return close_with(&mut sock, STATUS_BRIDGE_OFFLINE, "bridge offline").await;
            }
            Admit::Busy => {
                self.0.stats.refused(today(), "busy");
                return close_with(&mut sock, STATUS_ROOM_BUSY, "too many sessions").await;
            }
            Admit::Ok(c, b) => (c, b),
        };
        let leave = |me: &Relay| {
            let mut rooms = me.0.rooms.lock().unwrap();
            if let Some(rm) = rooms.get_mut(&id) {
                rm.pending.remove(&sid);
                rm.sessions -= 1;
                Self::drop_if_idle(&mut rooms, &id);
            }
        };

        let frame = format!("{{\"type\":\"session\",\"id\":\"{sid}\"}}");
        let (written_tx, written_rx) = oneshot::channel();
        // both waits have a deadline: a bridge whose connection is dead without a reset must not
        // hold this plugin's slot until TCP gives up
        let sent = tokio::time::timeout(ACCEPT_TIMEOUT, ctrl.send(Ctrl::Session { frame, written: written_tx })).await.is_ok_and(|r| r.is_ok());
        let written = sent && tokio::time::timeout(ACCEPT_TIMEOUT, written_rx).await.is_ok_and(|r| r.unwrap_or(false));
        if !written {
            self.0.stats.refused(today(), "offline");
            leave(self);
            close_with(&mut sock, STATUS_BRIDGE_OFFLINE, "bridge offline").await;
            return;
        }
        let mut accepted_rx = accepted_rx;
        let bridge_side = match tokio::time::timeout(ACCEPT_TIMEOUT, &mut accepted_rx).await {
            Ok(Ok(b)) => Some(b),
            Ok(Err(_)) => None, // the pending entry was dropped without an answer
            Err(_) => {
                let still_pending = {
                    let mut rooms = self.0.rooms.lock().unwrap();
                    rooms.get_mut(&id).is_some_and(|rm| rm.pending.remove(&sid).is_some())
                };
                if still_pending {
                    None
                } else {
                    accepted_rx.await.ok() // accepted at the last moment; wait for the socket
                }
            }
        };
        match bridge_side {
            Some(b) => {
                self.0.stats.session_start(today(), began.elapsed().as_millis().min(u64::MAX as u128) as u64);
                let piped = Instant::now();
                let bytes = pipe(sock, b, self.0.cfg.idle_timeout, self.0.cfg.ping_every, Some(bucket), &self.0.stats).await;
                self.0.stats.session_end(today(), piped.elapsed().as_secs(), bytes);
            }
            None => {
                self.0.stats.refused(today(), "unanswered");
                close_with(&mut sock, STATUS_BRIDGE_OFFLINE, "bridge did not answer").await;
            }
        }
        leave(self);
    }

    /// The bridge's per-session connection: it is handed to the waiting plugin's task, which pipes.
    async fn accept(&self, mut sock: WebSocket, id: String, session: String) {
        let waiting = {
            let mut rooms = self.0.rooms.lock().unwrap();
            rooms.get_mut(&id).and_then(|rm| rm.pending.remove(&session))
        };
        match waiting {
            None => close_with(&mut sock, STATUS_POLICY_VIOLATION, "unknown session").await,
            Some(tx) => {
                // A plugin that gave up has dropped its receiver: then the socket comes back as the error.
                if let Err(mut sock) = tx.send(sock) {
                    close_with(&mut sock, STATUS_POLICY_VIOLATION, "unknown session").await;
                }
            }
        }
    }
}

fn random_session_id() -> String {
    use rand::Rng;
    let mut b = [0u8; 16];
    rand::rng().fill_bytes(&mut b);
    hex::encode(b)
}

/// The gateway's bridge, backed by this relay: one tool call is forwarded
/// over the room's control connection (`call_bridge_mcp`).
struct RelayBridgeCall {
    relay: Relay,
}

impl BridgeCall for RelayBridgeCall {
    fn call(&self, room: &str, tool: &str, arguments: serde_json::Value) -> Pin<Box<dyn Future<Output = Result<serde_json::Value, BridgeError>> + Send + '_>> {
        let relay = self.relay.clone();
        let (room, tool, arguments) = (room.to_string(), tool.to_string(), arguments);
        Box::pin(async move { relay.call_bridge_mcp(&room, &tool, arguments).await })
    }
}

async fn close_with(sock: &mut WebSocket, code: u16, reason: &'static str) {
    let _ = sock.send(Message::Close(Some(CloseFrame { code, reason: reason.into() }))).await;
}

/// Copies frames both ways until either side closes, no frame has passed for `idle`, or an error
/// ends it; returns the bytes copied. Pings and pongs do not count as a frame having passed (or the
/// relay's own pings would keep a dead session open for ever). The room's bucket slows a room that
/// moves more than its share. `a` is the plugin, `b` the bridge: each is pinged to time its pong.
async fn pipe(a: WebSocket, b: WebSocket, idle: Duration, ping_every: Duration, bucket: Option<Arc<ShareBucket>>, stats: &Stats) -> u64 {
    let (mut a_tx, mut a_rx) = a.split();
    let (mut b_tx, mut b_rx) = b.split();
    let (mut a_ping, mut b_ping) = (Pinger::new(), Pinger::new());
    let mut tick = tokio::time::interval_at((Instant::now() + ping_every).into(), ping_every);
    let mut last = Instant::now();
    let mut total = 0u64;
    loop {
        let (msg, to_b) = tokio::select! {
            m = a_rx.next() => (m, true),
            m = b_rx.next() => (m, false),
            _ = tick.tick() => {
                let now = Instant::now();
                let ok_a = match a_ping.ping(now) { Some(p) => a_tx.send(p).await.is_ok(), None => true };
                let ok_b = match b_ping.ping(now) { Some(p) => b_tx.send(p).await.is_ok(), None => true };
                if !(ok_a && ok_b) { break; }
                continue;
            }
            _ = tokio::time::sleep_until((last + idle).into()) => break,
        };
        let m = match msg {
            Some(Ok(m @ (Message::Text(_) | Message::Binary(_)))) => m,
            Some(Ok(Message::Ping(_))) => continue, // each hop answers its own pings
            Some(Ok(Message::Pong(p))) => {
                let (pinger, side) = if to_b { (&mut a_ping, true) } else { (&mut b_ping, false) };
                if let Some(ms) = pinger.pong(&p, Instant::now()) {
                    if side { stats.ping_client(today(), ms) } else { stats.ping_bridge(today(), ms) }
                }
                continue;
            }
            Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
        };
        last = Instant::now();
        let n = match &m {
            Message::Text(t) => t.len(),
            Message::Binary(b) => b.len(),
            _ => 0,
        } as u64;
        total = total.saturating_add(n);
        let sent_at = Instant::now();
        let sent = if to_b { b_tx.send(m).await } else { a_tx.send(m).await };
        if sent.is_err() {
            break;
        }
        stats.forward(today(), sent_at.elapsed().as_millis().min(u64::MAX as u128) as u64);
        if let Some(bk) = &bucket {
            let wait = bk.take(n, Instant::now());
            if !wait.is_zero() {
                tokio::time::sleep(wait).await;
            }
        }
    }
    let normal = || Message::Close(Some(CloseFrame { code: STATUS_NORMAL, reason: "".into() }));
    let _ = a_tx.send(normal()).await;
    let _ = b_tx.send(normal()).await;
    total
}

// ---- the command ----

pub async fn run_cli(flags: &HashMap<String, String>) -> Result<(), String> {
    let tls_domain = flags.get("tls-domain").cloned().filter(|d| !d.is_empty());
    let default_listen = if tls_domain.is_some() { ":8443" } else { ":8780" };
    let listen = flags.get("listen").filter(|l| !l.is_empty()).map(String::as_str).unwrap_or(default_listen);
    let listen = if let Some(port) = listen.strip_prefix(':') { format!("0.0.0.0:{port}") } else { listen.to_string() };
    let cfg = Config { trust_proxy: flags.contains_key("trust-proxy"), ..Config::default() };
    if tls_domain.is_some() && cfg.trust_proxy {
        return Err("--tls-domain and --trust-proxy do not go together: with its own TLS the relay sees the real address".into());
    }
    let log: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(|s| println!("{s}"));
    let stats_path = flags.get("data").filter(|d| !d.is_empty()).map(|d| std::path::Path::new(d).join("stats.json"));
    let stats = Arc::new(match &stats_path {
        None => Stats::new(),
        Some(path) => Stats::load(path).unwrap_or_else(|e| {
            // a damaged file is set aside, not overwritten, and the counting starts again
            println!("stats: {e}; starting empty");
            let _ = std::fs::rename(path, path.with_extension("json.bad"));
            Stats::new()
        }),
    });
    let relay = Relay::with_stats(cfg, log.clone(), stats.clone());
    let listener = tokio::net::TcpListener::bind(&listen).await.map_err(|e| format!("{listen}: {e}"))?;
    let cancel = tokio_util::sync::CancellationToken::new();
    crate::edge::cancel_on_signal(cancel.clone());
    let tls = match tls_domain {
        None => None,
        Some(domain) => Some(crate::names::service_tls(flags, &domain, "relay")?),
    };
    println!("spellink relay {} listening on {listen}{}", env!("CARGO_PKG_VERSION"), if tls.is_some() { " (TLS)" } else { "" });
    if let Some(path) = stats_path.clone() {
        let (st, stop) = (stats.clone(), cancel.clone());
        tokio::spawn(async move {
            let mut every = tokio::time::interval(Duration::from_secs(60));
            loop {
                tokio::select! { _ = every.tick() => {}, _ = stop.cancelled() => break }
                if let Err(e) = st.save(&path) {
                    println!("stats: not saved: {e}");
                }
            }
        });
    }
    let served = crate::edge::serve(listener, relay.router(), tls, cancel, log).await;
    if let Some(path) = &stats_path {
        if let Err(e) = stats.save(path) {
            println!("stats: not saved: {e}");
        }
    }
    served
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relmcp::mcp_token_hash;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use tower::ServiceExt;

    fn test_relay() -> Relay {
        Relay::new(Config::default(), Arc::new(|_| {}))
    }

    async fn post_mcp(relay: &Relay, token: Option<&str>, body: &str) -> (StatusCode, serde_json::Value) {
        let mut req = Request::builder().method("POST").uri(MCP_PATH).header("content-type", "application/json");
        if let Some(t) = token {
            req = req.header("authorization", format!("Bearer {t}"));
        }
        let req = req.body(Body::from(body.to_string())).unwrap();
        let resp = relay.router().oneshot(req).await.unwrap();
        let status = resp.status();
        let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let value: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, value)
    }

    #[tokio::test]
    async fn the_mcp_gateway_answers_tools_list_with_a_registered_token() {
        let relay = test_relay();
        let room = room_id("bridge-token");
        relay.register_mcp_token_hash(&mcp_token_hash("mcp-token"), &room);
        let (status, body) = post_mcp(&relay, Some("mcp-token"), r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#).await;
        assert_eq!(status, StatusCode::OK);
        let names: Vec<&str> = body["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["list_permitted_notes", "read_note", "append_note", "get_write_status"]);
        // The room came from the token hash, never from the URL or the body.
        assert!(!body.to_string().contains(&room));
    }

    #[tokio::test]
    async fn the_mcp_gateway_refuses_a_wrong_or_missing_token() {
        let relay = test_relay();
        relay.register_mcp_token_hash(&mcp_token_hash("mcp-token"), &room_id("bridge-token"));
        let (_, wrong) = post_mcp(&relay, Some("not-the-token"), r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#).await;
        assert_eq!(wrong["error"]["code"], crate::relmcp::rpc_code::UNAUTHORIZED);
        let (_, none) = post_mcp(&relay, None, r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#).await;
        assert_eq!(none["error"]["code"], crate::relmcp::rpc_code::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn a_tools_call_with_no_bridge_online_fails_as_bridge_offline() {
        let relay = test_relay();
        relay.register_mcp_token_hash(&mcp_token_hash("mcp-token"), &room_id("bridge-token"));
        let (_, body) = post_mcp(
            &relay,
            Some("mcp-token"),
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"list_permitted_notes","arguments":{}}}"#,
        )
        .await;
        assert_eq!(body["error"]["code"], crate::relmcp::rpc_code::BRIDGE_OFFLINE);
        assert_eq!(body["error"]["message"], "bridge_offline");
    }

    #[tokio::test]
    async fn get_mcp_is_405_and_a_bad_body_is_a_parse_error() {
        let relay = test_relay();
        let req = Request::builder().method("GET").uri(MCP_PATH).body(Body::empty()).unwrap();
        let resp = relay.router().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
        let (_, body) = post_mcp(&relay, Some("mcp-token"), "this is not json").await;
        assert_eq!(body["error"]["code"], crate::relmcp::rpc_code::PARSE_ERROR);
    }

    #[tokio::test]
    async fn a_token_hash_registered_twice_is_replaced() {
        let relay = test_relay();
        relay.register_mcp_token_hash(&mcp_token_hash("old"), &room_id("a"));
        relay.register_mcp_token_hash(&mcp_token_hash("old"), &room_id("b"));
        assert_eq!(relay.mcp_room_for_hash(&mcp_token_hash("old")), Some(room_id("b")));
        // A malformed hash is not registered.
        relay.register_mcp_token_hash("not-a-hash", &room_id("c"));
        assert_eq!(relay.mcp_room_for_hash("not-a-hash"), None);
    }

    #[tokio::test]
    async fn a_revoked_token_hash_stops_working_but_only_for_its_own_room() {
        let relay = test_relay();
        let hash = mcp_token_hash("mcp-token");
        relay.register_mcp_token_hash(&hash, &room_id("bridge-token"));
        relay.revoke_mcp_token_hash(&hash, &room_id("other"));
        assert_eq!(relay.mcp_room_for_hash(&hash), Some(room_id("bridge-token")), "another room cannot revoke it");
        relay.revoke_mcp_token_hash(&hash, &room_id("bridge-token"));
        assert_eq!(relay.mcp_room_for_hash(&hash), None);
        relay.revoke_mcp_token_hash(&hash, &room_id("bridge-token")); // revoking twice is harmless
        assert_eq!(relay.mcp_room_for_hash(&hash), None);
    }

    #[test]
    fn dropping_a_rooms_tokens_leaves_other_rooms_alone() {
        // The disconnect/replacement cleanup: a hash registered for the
        // room that went away must not survive it (an offline rotation
        // would otherwise leave the old token working), while another
        // room's hash is untouched.
        let relay = test_relay();
        relay.register_mcp_token_hash(&mcp_token_hash("old"), &room_id("a"));
        relay.register_mcp_token_hash(&mcp_token_hash("new"), &room_id("a"));
        relay.register_mcp_token_hash(&mcp_token_hash("other"), &room_id("b"));
        relay.drop_mcp_tokens_for_room(&room_id("a"));
        assert_eq!(relay.mcp_room_for_hash(&mcp_token_hash("old")), None);
        assert_eq!(relay.mcp_room_for_hash(&mcp_token_hash("new")), None);
        assert_eq!(relay.mcp_room_for_hash(&mcp_token_hash("other")), Some(room_id("b")));
    }
}
