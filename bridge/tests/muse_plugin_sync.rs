//! The plugin side of ADR 0025 permission sync, through the bridge's real
//! entry point: a WebSocket on a port, the way the plugin talks to it.
//!
//! The plugin sends its permitted-note list (`musePermissions`); the bridge
//! applies it as a diff against what that session granted before, saves it
//! (the service's store, when one is wired up — persistence itself is
//! covered by `musewrite_store`), and names the notes already permitted in
//! the welcome, so the plugin can seed its toggle. The plugin's answer to a
//! `museWrite` delivery (`museWriteAck`) moves the write. Full-note reading
//! and the real delivery are not in this slice: `read_note` still returns
//! bridge history only, and the plugin does not write Muse text yet.

mod common;

use common::*;
use serde_json::json;
use spellink_bridge::connector::McpService;
use spellink_bridge::musewrite::{MuseWriteService, NoteHistory};
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn service() -> McpService {
    struct NoHistory;
    impl NoteHistory for NoHistory {
        fn recent(&self, _note_id: &str, _max_chars: i64) -> Vec<(String, String)> {
            vec![]
        }
    }
    Arc::new(Mutex::new(MuseWriteService::new(Arc::new(NoHistory))))
}

/// Waits (up to 2 s) for the shared service to satisfy `f`; the session
/// applies a sync asynchronously, so the test must not read it at once.
async fn eventually(svc: &McpService, what: &str, f: impl Fn(&MuseWriteService) -> bool) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        if f(&svc.lock().unwrap()) {
            return;
        }
        if tokio::time::Instant::now() > deadline {
            panic!("timed out waiting for {what}");
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn welcome_names_the_notes_the_bridge_already_permits() {
    let svc = service();
    svc.lock().unwrap().grant_note("diary");
    let s2 = svc.clone();
    let url = start_with(ai(|_, _, _, _| async { Ok(String::new()) }), move |d| {
        d.muse_write = Some(s2);
    })
    .await;
    let mut c = Client::connect(&url).await;
    c.send(hello()).await;
    let w = c.recv().await.expect("welcome");
    assert_eq!(w["type"], "welcome");
    assert_eq!(w["musePermitted"], json!(["diary"]), "{w}");
}

#[tokio::test]
async fn welcome_without_a_muse_service_names_no_notes() {
    let url = start(ai(|_, _, _, _| async { Ok(String::new()) })).await;
    let mut c = Client::connect(&url).await;
    c.send(hello()).await;
    let w = c.recv().await.expect("welcome");
    assert_eq!(w["type"], "welcome");
    assert!(w.get("musePermitted").is_none(), "nothing permitted: the field is omitted: {w}");
}

#[tokio::test]
async fn plugin_permission_sync_grants_and_revokes_only_what_this_session_granted() {
    let svc = service();
    // A note another session (or a restore from disk) permitted: this
    // session never lists it, so sync must not revoke it.
    svc.lock().unwrap().grant_note("kept");
    let s2 = svc.clone();
    let url = start_with(ai(|_, _, _, _| async { Ok(String::new()) }), move |d| {
        d.muse_write = Some(s2);
    })
    .await;
    let mut c = Client::dial(&url).await;
    c.send(json!({"type": "musePermissions", "notes": ["diary", "other"]})).await;
    eventually(&svc, "diary and other permitted", |s| s.list_permitted_notes() == vec!["diary".to_string(), "kept".to_string(), "other".to_string()]).await;
    assert!(svc.lock().unwrap().list_permitted_notes().contains(&"kept".to_string()), "a note another session granted stays permitted");
    c.send(json!({"type": "musePermissions", "notes": ["other"]})).await;
    eventually(&svc, "diary revoked", |s| s.list_permitted_notes() == vec!["kept".to_string(), "other".to_string()]).await;
    c.send(json!({"type": "musePermissions", "notes": []})).await;
    eventually(&svc, "other revoked", |s| s.list_permitted_notes() == vec!["kept".to_string()]).await;
}

#[tokio::test]
async fn plugin_permission_sync_with_a_bad_list_is_refused_and_changes_nothing() {
    let svc = service();
    let s2 = svc.clone();
    let url = start_with(ai(|_, _, _, _| async { Ok(String::new()) }), move |d| {
        d.muse_write = Some(s2);
    })
    .await;
    for frame in [
        json!({"type": "musePermissions", "notes": ["bad id"]}),
        json!({"type": "musePermissions", "notes": ["ok", "x".repeat(129)]}),
        json!({"type": "musePermissions"}),
        json!({"type": "musePermissions", "notes": "diary"}),
    ] {
        let got = converse(&url, vec![hello(), frame], |m| m["type"] == "error").await;
        assert_eq!(got.last().unwrap()["code"], "bad_request", "a bad list is refused: {got:?}");
    }
    assert!(svc.lock().unwrap().list_permitted_notes().is_empty(), "a refused sync grants nothing");
}

#[tokio::test]
async fn plugin_permission_sync_without_a_service_is_refused() {
    let url = start(ai(|_, _, _, _| async { Ok(String::new()) })).await;
    let got = converse(&url, vec![hello(), json!({"type": "musePermissions", "notes": ["diary"]})], |m| m["type"] == "error").await;
    assert_eq!(got.last().unwrap()["code"], "bad_request", "{got:?}");
}

#[tokio::test]
async fn muse_write_ack_moves_a_delivering_write() {
    let svc = service();
    svc.lock().unwrap().grant_note("diary");
    let s2 = svc.clone();
    let url = start_with(ai(|_, _, _, _| async { Ok(String::new()) }), move |d| {
        d.muse_write = Some(s2);
    })
    .await;
    let mut c = Client::dial(&url).await;
    // w1: delivered, then the plugin says it finished.
    svc.lock().unwrap().append_note("w1", "diary", "hello");
    assert!(svc.lock().unwrap().plugin_ready("diary").is_some(), "the head write starts delivery");
    c.send(json!({"type": "museWriteAck", "id": "w1", "ok": true, "reason": ""})).await;
    eventually(&svc, "w1 written", |s| s.get_write_status("w1").map_or(false, |st| st.state_str() == "written")).await;
    // w2: delivered, then the plugin says it failed: with attempts left it
    // goes back to the queue (W10), not straight to failed.
    svc.lock().unwrap().append_note("w2", "diary", "again");
    assert!(svc.lock().unwrap().plugin_ready("diary").is_some());
    c.send(json!({"type": "museWriteAck", "id": "w2", "ok": false, "reason": "not_implemented"})).await;
    eventually(&svc, "w2 queued again", |s| s.get_write_status("w2").map_or(false, |st| st.state_str() == "queued")).await;
    // An ack for a write nobody knows is ignored (a late result, I1), and
    // the connection stays up: a sync after it still applies.
    c.send(json!({"type": "museWriteAck", "id": "nope", "ok": true, "reason": ""})).await;
    c.send(json!({"type": "musePermissions", "notes": ["diary"]})).await;
    eventually(&svc, "diary still permitted after an unknown ack", |s| s.list_permitted_notes() == vec!["diary".to_string()]).await;
}

#[tokio::test]
async fn muse_write_ack_without_ok_is_refused() {
    let svc = service();
    let s2 = svc.clone();
    let url = start_with(ai(|_, _, _, _| async { Ok(String::new()) }), move |d| {
        d.muse_write = Some(s2);
    })
    .await;
    let got = converse(&url, vec![hello(), json!({"type": "museWriteAck", "id": "w1"})], |m| m["type"] == "error").await;
    assert_eq!(got.last().unwrap()["code"], "bad_request", "{got:?}");
}
