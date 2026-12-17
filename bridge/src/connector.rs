//! The bridge's side of the relay (Go: internal/relay/connector.go): stay registered with it, and
//! serve every plugin session it announces.

use crate::musewrite::MuseWriteService;
use crate::relmcp::{handle_mcp_control, mcp_token_frame, mcp_token_revoke_frame};
use crate::relay::{ACCEPT_PATH, BRIDGE_PATH, CLIENT_PATH, room_id};
use crate::server::LogFn;
use crate::server::transport::Transport;
use futures_util::{SinkExt, StreamExt};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

pub type Unit = Pin<Box<dyn Future<Output = ()> + Send>>;

/// Handles one plugin session arriving through the relay: the socket and who it is.
pub type ServeFn = Arc<dyn Fn(Transport, String) -> Unit + Send + Sync>;

/// The bridge's Muse-write service, shared with the relay control connection
/// so an `{"type":"mcp",...}` message can be answered (ADR 0025, table 3).
/// `None` until the app wires one in.
pub type McpService = Arc<Mutex<MuseWriteService>>;

/// Pings keep NAT mappings and proxies (e.g. Cloudflare's idle timeout) from dropping us.
const PING_INTERVAL: Duration = Duration::from_secs(30);

/// The address the plugin dials to reach the bridge through `relay_base` (e.g.
/// "wss://relay.example.com").
pub fn client_url(relay_base: &str, token: &str) -> String {
    format!("{}{CLIENT_PATH}?room={}", relay_base.trim_end_matches('/'), room_id(token))
}

/// Keeps the bridge registered with the relay until `cancel`, reconnecting with backoff, and
/// serves every session the relay announces.
pub async fn connect(cancel: CancellationToken, relay_base: String, token: String, serve: ServeFn, log: LogFn) {
    connect_room(cancel, relay_base, room_id(&token), serve, log).await;
}

/// Like `connect`, but the bridge also answers MCP tool calls arriving over
/// the control connection (`{"type":"mcp",...}` -> `{"type":"mcp_result",...}`).
/// `mcp_token_hash` is the channel the Bridge App's token screen sends the
/// current MCP token hash on (`None` when no token was issued, or when the
/// bridge has no relay MCP screen): the hash is sent once per control
/// connection, and again whenever it changes, so an issued, rotated or
/// revoked token reaches the relay without waiting for a reconnect. The
/// token itself never travels here — only its hash.
pub async fn connect_with_mcp(
    cancel: CancellationToken,
    relay_base: String,
    token: String,
    serve: ServeFn,
    log: LogFn,
    mcp: McpService,
    mcp_token_hash: Option<watch::Sender<Option<String>>>,
) {
    connect_room_with_mcp(cancel, relay_base, room_id(&token), serve, log, Some(mcp), mcp_token_hash).await;
}

/// `connect` for a room id that is already known (one device's secret gives one room).
pub async fn connect_room(cancel: CancellationToken, relay_base: String, room: String, serve: ServeFn, log: LogFn) {
    connect_room_with_mcp(cancel, relay_base, room, serve, log, None, None).await;
}

/// Like `connect_room`, with an optional Muse-write service and MCP token hash.
pub async fn connect_room_with_mcp(
    cancel: CancellationToken,
    relay_base: String,
    room: String,
    serve: ServeFn,
    log: LogFn,
    mcp: Option<McpService>,
    mcp_token_hash: Option<watch::Sender<Option<String>>>,
) {
    let base = relay_base.trim_end_matches('/').to_string();
    let mut backoff = Duration::from_secs(1);
    // The last hash this bridge registered with this relay, kept across
    // reconnects: if the token was rotated or revoked while offline, the
    // next connection revokes the old hash before registering the new
    // one, so the old token cannot survive at the relay.
    let mut last_registered: Option<String> = None;
    while !cancel.is_cancelled() {
        let started = Instant::now();
        // A fresh subscription per attempt, so a reconnect re-reads the
        // current hash (an issued token is not lost to a dropped connection).
        let hash_rx = mcp_token_hash.as_ref().map(|tx| tx.subscribe());
        let err = connect_once(&cancel, &base, &room, &serve, &log, mcp.as_ref(), hash_rx, &mut last_registered).await;
        if cancel.is_cancelled() {
            return;
        }
        if started.elapsed() > Duration::from_secs(60) {
            backoff = Duration::from_secs(1); // it was up for a while; retry quickly
        }
        log(&format!("relay: {err}; retrying in {}s", backoff.as_secs()));
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            _ = cancel.cancelled() => return,
        }
        backoff = (backoff * 2).min(Duration::from_secs(60));
    }
}

async fn connect_once(
    cancel: &CancellationToken,
    base: &str,
    room: &str,
    serve: &ServeFn,
    log: &LogFn,
    mcp: Option<&McpService>,
    mut hash_rx: Option<watch::Receiver<Option<String>>>,
    last_registered: &mut Option<String>,
) -> String {
    let url = format!("{base}{BRIDGE_PATH}?room={room}");
    let mut ws = tokio::select! {
        r = tokio_tungstenite::connect_async_with_config(url, None, true) => match r {
            Ok((ws, _)) => ws,
            Err(e) => return e.to_string(),
        },
        _ = cancel.cancelled() => return "cancelled".into(),
    };
    log(&format!("relay: connected to {base}"));
    // Register this bridge's MCP token hash for the room, when one exists, so
    // the relay can bind MCP calls to this room (ADR 0025 §3). The token
    // itself never travels here — only its hash.
    let mut registered: Option<String> = hash_rx.as_ref().and_then(|rx| rx.borrow().clone());
    for frame in registration_frames(last_registered.as_deref(), registered.as_deref()) {
        if ws.send(Message::Text(frame.into())).await.is_err() {
            return "the relay closed the connection".into();
        }
    }
    *last_registered = registered.clone();
    // the relay answers pings, so a connection that has said nothing for two intervals is dead
    let mut ping = tokio::time::interval(PING_INTERVAL);
    ping.tick().await;
    let mut last_heard = Instant::now();
    loop {
        tokio::select! {
            _ = cancel.cancelled() => return "cancelled".into(),
            // The Bridge App issued, rotated or revoked the token: the old
            // hash is revoked first, so the old token stops working at
            // once, then the new one is registered (either may be absent).
            // The token itself never travels here — only its hash.
            open = async {
                match &mut hash_rx {
                    Some(rx) => rx.changed().await.is_ok(),
                    None => {
                        futures_util::future::pending::<()>().await;
                        true
                    }
                }
            } => {
                if !open {
                    // The sender is gone with the bridge itself; stop
                    // watching, the cancel token ends this loop.
                    hash_rx = None;
                    continue;
                }
                let Some(rx) = &mut hash_rx else { continue };
                let next = rx.borrow_and_update().clone();
                if next == registered {
                    continue;
                }
                if let Some(old) = &registered {
                    if ws.send(Message::Text(mcp_token_revoke_frame(old).into())).await.is_err() {
                        return "the relay closed the connection".into();
                    }
                }
                if let Some(new) = &next {
                    if ws.send(Message::Text(mcp_token_frame(new).into())).await.is_err() {
                        return "the relay closed the connection".into();
                    }
                }
                registered = next;
                *last_registered = registered.clone();
            }
            _ = ping.tick() => {
                if last_heard.elapsed() > PING_INTERVAL * 2 + Duration::from_secs(10) {
                    return "the relay went silent".into();
                }
                if let Err(e) = ws.send(Message::Ping(Vec::new().into())).await {
                    return e.to_string();
                }
            }
            m = ws.next() => {
                last_heard = Instant::now();
                match m {
                    None => return "the relay closed the connection".into(),
                    Some(Err(e)) => return e.to_string(),
                    Some(Ok(Message::Close(f))) => return format!("the relay closed the connection: {f:?}"),
                    Some(Ok(Message::Text(t))) => {
                        let Ok(v) = serde_json::from_str::<serde_json::Value>(&t) else { continue };
                        match v["type"].as_str() {
                            Some("session") => {
                                let Some(sid) = v["id"].as_str().filter(|s| !s.is_empty()) else { continue };
                                let (u, serve, log, cancel) = (format!("{base}{ACCEPT_PATH}?room={room}&session={}", urlencode(sid)), serve.clone(), log.clone(), cancel.clone());
                                let sid = sid.to_string();
                                tokio::spawn(async move {
                                    let sc = tokio::select! {
                                        r = tokio_tungstenite::connect_async_with_config(u, None, true) => match r {
                                            Ok((sc, _)) => sc,
                                            Err(e) => return log(&format!("relay: accept {sid}: {e}")),
                                        },
                                        _ = cancel.cancelled() => return,
                                    };
                                    serve(Transport::from_tungstenite(sc), "relay".into()).await;
                                });
                            }
                            // One MCP tool call from the relay (ADR 0025, table 3):
                            // dispatch it against the Muse-write service and
                            // send the `mcp_result` back on this same control
                            // connection. No note text is logged here.
                            Some("mcp") => {
                                if let Some(svc) = mcp {
                                    // Hold the lock only for the dispatch:
                                    // a std MutexGuard is not Send, so it must
                                    // not be held across the send below.
                                    let reply = {
                                        let mut svc = svc.lock().unwrap();
                                        handle_mcp_control(&v, &mut svc).map(|r| r.to_string())
                                    };
                                    if let Some(reply) = reply {
                                        if ws.send(Message::Text(reply.into())).await.is_err() {
                                            return "the relay closed the connection".into();
                                        }
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    Some(Ok(_)) => {}
                }
            }
        }
    }
}

/// The frames a fresh control connection sends about the MCP token hash:
/// revoke the previously registered hash first when it differs from the
/// current one (rotation/revocation while offline), then register the
/// current hash. Hashes only, never the token.
fn registration_frames(last: Option<&str>, current: Option<&str>) -> Vec<String> {
    let mut frames = Vec::new();
    if let Some(old) = last {
        if Some(old) != current {
            frames.push(mcp_token_revoke_frame(old));
        }
    }
    if let Some(new) = current {
        frames.push(mcp_token_frame(new));
    }
    frames
}

fn urlencode(s: &str) -> String {
    s.bytes().map(|b| if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) { (b as char).to_string() } else { format!("%{b:02X}") }).collect()
}

/// Runs one room's registration until its token is cancelled (`connect_room`; a test replaces it).
pub type Runner = Arc<dyn Fn(CancellationToken, String, String, ServeFn, LogFn) -> Unit + Send + Sync>;

/// Keeps the bridge registered in several rooms at once and follows a set that changes as devices
/// are added, paired and revoked (ADR 0016: a device's B and K each have a room).
pub struct RoomSet {
    cancel: CancellationToken,
    /// Every relay the bridge is registered with: the same rooms, in each (the plugin tries them
    /// all at once and the first that answers is used; if one relay is down the others serve).
    bases: Vec<String>,
    log: LogFn,
    run: Runner,
    rooms: Mutex<HashMap<String, CancellationToken>>,
}

impl RoomSet {
    /// A set that registers with each of `relay_bases` until `cancel`.
    pub fn new(cancel: CancellationToken, relay_bases: &[String], log: LogFn) -> RoomSet {
        let run: Runner = Arc::new(|c, base, room, serve, log| Box::pin(connect_room(c, base, room, serve, log)));
        RoomSet::with_runner(cancel, relay_bases, log, run)
    }

    pub fn with_runner(cancel: CancellationToken, relay_bases: &[String], log: LogFn, run: Runner) -> RoomSet {
        RoomSet { cancel, bases: relay_bases.to_vec(), log, run, rooms: Mutex::new(HashMap::new()) }
    }

    /// Makes the registered rooms exactly the keys of `want`: new rooms are registered, rooms that
    /// are no longer wanted are left. The serve function of a room that stays is not replaced.
    pub fn sync(&self, want: HashMap<String, ServeFn>) {
        let mut rooms = self.rooms.lock().unwrap();
        rooms.retain(|room, token| {
            let keep = want.contains_key(room);
            if !keep {
                token.cancel();
            }
            keep
        });
        for (room, serve) in want {
            if rooms.contains_key(&room) {
                continue;
            }
            let token = self.cancel.child_token();
            rooms.insert(room.clone(), token.clone());
            for base in &self.bases {
                tokio::spawn((self.run)(token.clone(), base.clone(), room.clone(), serve.clone(), self.log.clone()));
            }
        }
    }

    /// How many rooms are registered.
    pub fn len(&self) -> usize {
        self.rooms.lock().unwrap().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct RunLog {
        started: Mutex<Vec<String>>,
        stopped: Mutex<Vec<String>>,
    }

    fn runner(l: Arc<RunLog>) -> Runner {
        Arc::new(move |c, _base, room, _serve, _log| {
            let l = l.clone();
            Box::pin(async move {
                l.started.lock().unwrap().push(room.clone());
                c.cancelled().await;
                l.stopped.lock().unwrap().push(room);
            })
        })
    }

    async fn eventually(what: &str, f: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if f() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("timed out waiting for {what}");
    }

    fn serve() -> ServeFn {
        Arc::new(|_, _| Box::pin(async {}))
    }

    fn want(rooms: &[&str]) -> HashMap<String, ServeFn> {
        rooms.iter().map(|r| (r.to_string(), serve())).collect()
    }

    #[tokio::test]
    async fn the_room_set_follows_the_wanted_rooms() {
        let (l, cancel) = (Arc::new(RunLog::default()), CancellationToken::new());
        let rs = RoomSet::with_runner(cancel.clone(), &["wss://relay.example".to_string()], Arc::new(|_| {}), runner(l.clone()));
        rs.sync(want(&["a", "b"]));
        eventually("two rooms", || l.started.lock().unwrap().len() == 2).await;
        assert_eq!(rs.len(), 2);
        rs.sync(want(&["a", "c"])); // b leaves, c arrives, a stays untouched
        eventually("b stopped and c started", || l.started.lock().unwrap().len() == 3 && l.stopped.lock().unwrap().len() == 1).await;
        rs.sync(want(&["a", "c"])); // no change
        rs.sync(HashMap::new());
        eventually("all stopped", || l.stopped.lock().unwrap().len() == 3).await;
        assert!(rs.is_empty());
        assert_eq!(l.started.lock().unwrap().len(), 3, "an unchanged room was registered again");
    }

    #[tokio::test]
    async fn every_relay_gets_every_room_and_a_room_that_leaves_leaves_all_of_them() {
        let (started, stopped) = (Arc::new(Mutex::new(Vec::<(String, String)>::new())), Arc::new(Mutex::new(0usize)));
        let (s2, p2) = (started.clone(), stopped.clone());
        let run: Runner = Arc::new(move |c, base, room, _serve, _log| {
            let (s2, p2) = (s2.clone(), p2.clone());
            Box::pin(async move {
                s2.lock().unwrap().push((base, room));
                c.cancelled().await;
                *p2.lock().unwrap() += 1;
            })
        });
        let bases = ["wss://jp.relay.example".to_string(), "wss://us.relay.example".to_string()];
        let rs = RoomSet::with_runner(CancellationToken::new(), &bases, Arc::new(|_| {}), run);
        rs.sync(want(&["a"]));
        eventually("a in both relays", || started.lock().unwrap().len() == 2).await;
        let mut got = started.lock().unwrap().clone();
        got.sort();
        assert_eq!(got, vec![("wss://jp.relay.example".to_string(), "a".to_string()), ("wss://us.relay.example".to_string(), "a".to_string())]);
        assert_eq!(rs.len(), 1, "one room, registered in two relays");
        rs.sync(HashMap::new());
        eventually("both stopped", || *stopped.lock().unwrap() == 2).await;
    }

    #[tokio::test]
    async fn the_room_set_stops_everything_with_its_token() {
        let (l, cancel) = (Arc::new(RunLog::default()), CancellationToken::new());
        let rs = RoomSet::with_runner(cancel.clone(), &["wss://relay.example".to_string()], Arc::new(|_| {}), runner(l.clone()));
        rs.sync(want(&["a"]));
        eventually("started", || l.started.lock().unwrap().len() == 1).await;
        cancel.cancel();
        eventually("stopped by the parent token", || l.stopped.lock().unwrap().len() == 1).await;
    }

    #[tokio::test]
    async fn connecting_to_a_room_stops_at_once_when_already_cancelled() {
        let cancel = CancellationToken::new();
        cancel.cancel();
        tokio::time::timeout(Duration::from_secs(2), connect_room(cancel, "wss://relay.example".into(), room_id("x"), serve(), Arc::new(|_| {}))).await.expect("connect_room did not stop");
    }

    #[test]
    fn the_client_url_names_the_room_not_the_token() {
        let u = client_url("wss://relay.example/", "secret");
        assert_eq!(u, format!("wss://relay.example/v1/relay/client?room={}", room_id("secret")));
        assert!(!u.contains("secret"));
    }

    #[test]
    fn reconnecting_after_an_offline_rotation_revokes_the_old_hash_first() {
        // Rotated while offline: revoke old, then register new.
        let frames = registration_frames(Some("oldhash"), Some("newhash"));
        assert_eq!(frames.len(), 2);
        assert!(frames[0].contains("mcp_token_revoke") && frames[0].contains("oldhash"), "{}", frames[0]);
        assert!(frames[1].contains("\"mcp_token\"") && frames[1].contains("newhash"), "{}", frames[1]);
        // Revoked while offline: revoke only.
        let frames = registration_frames(Some("oldhash"), None);
        assert_eq!(frames.len(), 1);
        assert!(frames[0].contains("mcp_token_revoke"));
        // Unchanged: register only, no revoke of the current hash.
        let frames = registration_frames(Some("samehash"), Some("samehash"));
        assert_eq!(frames.len(), 1);
        assert!(!frames[0].contains("revoke"));
        // First connection with a token: register only.
        assert_eq!(registration_frames(None, Some("newhash")).len(), 1);
        assert!(registration_frames(None, None).is_empty());
    }
}
