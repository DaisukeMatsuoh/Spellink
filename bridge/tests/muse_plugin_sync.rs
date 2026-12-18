//! The plugin side of ADR 0025 permission sync and the real delivery of a
//! Muse-initiated write, through the bridge's real entry point: a WebSocket
//! on a port, the way the plugin talks to it.
//!
//! The plugin sends its permitted-note list (`musePermissions`); the bridge
//! applies it as a diff against what that session granted before, saves it
//! (the service's store, when one is wired up — persistence itself is
//! covered by `musewrite_store`), and names the notes already permitted in
//! the welcome, so the plugin can seed its toggle. The plugin's answer to a
//! `museWrite` delivery (`museWriteAck`) moves the write. The delivery
//! itself runs here too: `museReady` starts it, `museWriteLayout` gets the
//! text composed into `line` / `done` frames, as for a lasso answer.
//! Full-note reading is not in this slice: `read_note` still returns
//! bridge history only.

mod common;

use common::*;
use serde_json::{Value, json};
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
    assert_eq!(w["museSupported"], json!(true), "the capability signal is always sent: {w}");
}

#[tokio::test]
async fn welcome_signals_muse_support_even_when_nothing_is_permitted_yet() {
    // Backward compatibility: a current bridge with an empty permitted
    // list omits `musePermitted`, exactly like an older bridge without
    // Muse support. The always-sent `museSupported` is what tells them
    // apart, so the plugin can enable its toggle here (and only here).
    let svc = service();
    let s2 = svc.clone();
    let url = start_with(ai(|_, _, _, _| async { Ok(String::new()) }), move |d| {
        d.muse_write = Some(s2);
    })
    .await;
    let mut c = Client::connect(&url).await;
    c.send(hello()).await;
    let w = c.recv().await.expect("welcome");
    assert_eq!(w["type"], "welcome");
    assert!(w.get("musePermitted").is_none(), "nothing permitted: the list is omitted: {w}");
    assert_eq!(w["museSupported"], json!(true), "but support is still signalled: {w}");
}

#[tokio::test]
async fn welcome_without_a_muse_service_names_no_notes() {
    let url = start(ai(|_, _, _, _| async { Ok(String::new()) })).await;
    let mut c = Client::connect(&url).await;
    c.send(hello()).await;
    let w = c.recv().await.expect("welcome");
    assert_eq!(w["type"], "welcome");
    assert!(w.get("musePermitted").is_none(), "nothing permitted: the field is omitted: {w}");
    assert_eq!(w["museSupported"], json!(false), "no Muse service: the signal says so: {w}");
}

#[tokio::test]
async fn plugin_permission_sync_grants_and_revokes_against_the_welcome_list() {
    let svc = service();
    // A note permitted before this session: the welcome names it, the
    // session's granted set is seeded from that list, and a later list
    // without it revokes it (toggling OFF after a reconnect works).
    svc.lock().unwrap().grant_note("kept");
    let s2 = svc.clone();
    let url = start_with(ai(|_, _, _, _| async { Ok(String::new()) }), move |d| {
        d.muse_write = Some(s2);
    })
    .await;
    let mut c = Client::dial(&url).await;
    c.send(json!({"type": "musePermissions", "notes": ["diary", "other"]})).await;
    eventually(&svc, "diary and other permitted, kept revoked by omission", |s| s.list_permitted_notes() == vec!["diary".to_string(), "other".to_string()]).await;
    c.send(json!({"type": "musePermissions", "notes": ["other"]})).await;
    eventually(&svc, "diary revoked", |s| s.list_permitted_notes() == vec!["other".to_string()]).await;
    c.send(json!({"type": "musePermissions", "notes": []})).await;
    eventually(&svc, "other revoked", |s| s.list_permitted_notes().is_empty()).await;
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

/// Drives one delivery on a fresh connection: `museReady` for the note,
/// then the `museWrite` frame. Returns the client and the write frame.
async fn start_delivery(url: &str, note: &str) -> (Client, Value) {
    let mut c = Client::dial(url).await;
    c.send(json!({"type": "museReady", "note": note})).await;
    let w = c.recv().await.expect("museWrite frame");
    assert_eq!(w["type"], "museWrite", "{w}");
    (c, w)
}

#[tokio::test]
async fn muse_ready_starts_a_delivery_for_a_permitted_note() {
    let svc = service();
    svc.lock().unwrap().grant_note("diary");
    svc.lock().unwrap().append_note("w1", "diary", "ああ");
    let s2 = svc.clone();
    let url = start_with(ai(|_, _, _, _| async { Ok(String::new()) }), move |d| {
        d.muse_write = Some(s2);
    })
    .await;
    let (_c, w) = start_delivery(&url, "diary").await;
    assert_eq!(w["id"], "w1", "{w}");
    assert_eq!(w["note"], "diary", "{w}");
    assert_eq!(w["text"], "ああ", "{w}");
    assert_eq!(
        svc.lock().unwrap().get_write_status("w1").map(|s| s.state_str().to_string()),
        Some("delivering".to_string()),
        "W5: the write is Delivering once the frame is sent"
    );
}

#[tokio::test]
async fn muse_write_layout_is_composed_into_line_and_done_frames() {
    let svc = service();
    svc.lock().unwrap().grant_note("diary");
    svc.lock().unwrap().append_note("w1", "diary", "ああ");
    let s2 = svc.clone();
    let url = start_with(ai(|_, _, _, _| async { Ok(String::new()) }), move |d| {
        d.muse_write = Some(s2);
    })
    .await;
    let (mut c, _w) = start_delivery(&url, "diary").await;
    c.send(json!({"type": "museWriteLayout", "id": "w1", "layout": layout()})).await;
    let line = c.recv().await.expect("line frame");
    assert_eq!(line["type"], "line", "{line}");
    assert_eq!(line["id"], "w1", "{line}");
    assert_eq!(line["seq"], 0, "line frames count from 0: {line}");
    assert_eq!(line["page"], 0, "{line}");
    assert_eq!(line["text"], "ああ", "{line}");
    assert!(
        line["strokes"].as_array().map_or(false, |s| !s.is_empty()),
        "the line carries strokes composed from the test font: {line}"
    );
    let done = c.recv().await.expect("done frame");
    assert_eq!(done["type"], "done", "{done}");
    assert_eq!(done["id"], "w1", "{done}");
    assert_eq!(done["seq"], 1, "done follows the line: {done}");
    assert_eq!(done["text"], "ああ", "{done}");
    assert_eq!(done["missing"], json!([]), "{done}");
    assert_eq!(done["truncated"], false, "{done}");
    assert_eq!(done["pages"], 1, "{done}");
    // The plugin acks the delivery: W9, Written.
    c.send(json!({"type": "museWriteAck", "id": "w1", "ok": true, "reason": ""})).await;
    eventually(&svc, "w1 written", |s| {
        s.get_write_status("w1").map_or(false, |st| st.state_str() == "written")
    })
    .await;
}

#[tokio::test]
async fn muse_write_ack_ok_false_requeues_the_write() {
    let svc = service();
    svc.lock().unwrap().grant_note("diary");
    svc.lock().unwrap().append_note("w2", "diary", "again");
    let s2 = svc.clone();
    let url = start_with(ai(|_, _, _, _| async { Ok(String::new()) }), move |d| {
        d.muse_write = Some(s2);
    })
    .await;
    let (mut c, _w) = start_delivery(&url, "diary").await;
    c.send(json!({"type": "museWriteAck", "id": "w2", "ok": false, "reason": "write_failed"})).await;
    eventually(&svc, "w2 queued again", |s| {
        s.get_write_status("w2").map_or(false, |st| st.state_str() == "queued")
    })
    .await;
    // And the re-queued write can be delivered again (W10: attempts remain).
    c.send(json!({"type": "museReady", "note": "diary"})).await;
    let w = c.recv().await.expect("museWrite frame again");
    assert_eq!((w["type"].as_str(), w["id"].as_str()), (Some("museWrite"), Some("w2")), "{w}");
}

#[tokio::test]
async fn muse_ready_for_an_unpermitted_note_sends_nothing() {
    let svc = service();
    svc.lock().unwrap().grant_note("diary");
    svc.lock().unwrap().append_note("w1", "diary", "ああ");
    let s2 = svc.clone();
    let url = start_with(ai(|_, _, _, _| async { Ok(String::new()) }), move |d| {
        d.muse_write = Some(s2);
    })
    .await;
    let mut c = Client::dial(&url).await;
    c.send(json!({"type": "museReady", "note": "other"})).await;
    assert_eq!(
        c.recv_within(Duration::from_millis(300)).await,
        None,
        "an unpermitted note gets no museWrite frame"
    );
    // Nothing queued for the permitted note either: still nothing.
    let mut c2 = Client::dial(&url).await;
    c2.send(json!({"type": "museReady", "note": "diary"})).await;
    let w = c2.recv().await.expect("museWrite for the permitted note");
    assert_eq!(w["id"], "w1", "{w}");
}

#[tokio::test]
async fn muse_ready_without_a_service_is_refused() {
    let url = start(ai(|_, _, _, _| async { Ok(String::new()) })).await;
    let got = converse(&url, vec![hello(), json!({"type": "museReady", "note": "diary"})], |m| m["type"] == "error").await;
    assert_eq!(got.last().unwrap()["code"], "bad_request", "{got:?}");
}

#[tokio::test]
async fn muse_ready_with_a_bad_note_id_is_refused() {
    let svc = service();
    let s2 = svc.clone();
    let url = start_with(ai(|_, _, _, _| async { Ok(String::new()) }), move |d| {
        d.muse_write = Some(s2);
    })
    .await;
    let got = converse(&url, vec![hello(), json!({"type": "museReady", "note": "bad id"})], |m| m["type"] == "error").await;
    assert_eq!(got.last().unwrap()["code"], "bad_request", "{got:?}");
}

#[tokio::test]
async fn muse_write_layout_with_a_bad_layout_is_refused() {
    let svc = service();
    svc.lock().unwrap().grant_note("diary");
    svc.lock().unwrap().append_note("w1", "diary", "ああ");
    let s2 = svc.clone();
    let url = start_with(ai(|_, _, _, _| async { Ok(String::new()) }), move |d| {
        d.muse_write = Some(s2);
    })
    .await;
    // No delivery in flight, and a layout the bridge will not accept
    // (charSize below the valid range): refused either way.
    let got = converse(
        &url,
        vec![
            hello(),
            json!({"type": "museWriteLayout", "id": "w1", "layout": {"x": 10, "y": 10, "width": 400, "pageHeight": 1000, "bottomMargin": 20, "charSize": 1}}),
        ],
        |m| m["type"] == "error",
    )
    .await;
    assert_eq!(got.last().unwrap()["code"], "bad_request", "{got:?}");
    assert_eq!(
        svc.lock().unwrap().get_write_status("w1").map(|s| s.state_str().to_string()),
        Some("queued".to_string()),
        "a refused layout leaves the write queued"
    );
}

#[tokio::test]
async fn muse_write_layout_without_a_delivery_is_refused() {
    let svc = service();
    svc.lock().unwrap().grant_note("diary");
    let s2 = svc.clone();
    let url = start_with(ai(|_, _, _, _| async { Ok(String::new()) }), move |d| {
        d.muse_write = Some(s2);
    })
    .await;
    let got = converse(&url, vec![hello(), json!({"type": "museWriteLayout", "id": "w1", "layout": layout()})], |m| m["type"] == "error").await;
    assert_eq!(got.last().unwrap()["code"], "bad_request", "{got:?}");
}

#[tokio::test]
async fn a_delivery_with_no_font_fails_like_an_ack_not_like_provider_failed() {
    let svc = service();
    svc.lock().unwrap().grant_note("diary");
    svc.lock().unwrap().append_note("w1", "diary", "ああ");
    let s2 = svc.clone();
    let url = start_with(ai(|_, _, _, _| async { Ok(String::new()) }), move |d| {
        d.muse_write = Some(s2);
        d.font = None;
    })
    .await;
    let (mut c, _w) = start_delivery(&url, "diary").await;
    c.send(json!({"type": "museWriteLayout", "id": "w1", "layout": layout()})).await;
    let err = c.recv().await.expect("error frame");
    assert_eq!(err["type"], "error", "{err}");
    assert_eq!(err["id"], "w1", "{err}");
    assert_eq!(err["code"], "no_handwriting_data", "{err}");
    eventually(&svc, "w1 queued again (W10)", |s| {
        s.get_write_status("w1").map_or(false, |st| st.state_str() == "queued")
    })
    .await;
}

#[tokio::test]
async fn a_session_ending_mid_delivery_queues_the_write_again() {
    let svc = service();
    svc.lock().unwrap().grant_note("diary");
    svc.lock().unwrap().append_note("w1", "diary", "ああ");
    let s2 = svc.clone();
    let url = start_with(ai(|_, _, _, _| async { Ok(String::new()) }), move |d| {
        d.muse_write = Some(s2);
    })
    .await;
    let (c, _w) = start_delivery(&url, "diary").await;
    assert_eq!(
        svc.lock().unwrap().get_write_status("w1").map(|s| s.state_str().to_string()),
        Some("delivering".to_string())
    );
    drop(c); // the session ends with the write still delivering (W6)
    eventually(&svc, "w1 queued again", |s| {
        s.get_write_status("w1").map_or(false, |st| st.state_str() == "queued")
    })
    .await;
}

#[tokio::test]
async fn toggling_off_in_a_later_session_revokes_the_permission() {
    // Session A permits the note; session B (a reconnect) sees it in the
    // welcome and toggles it OFF: the bridge must actually revoke it.
    let svc = service();
    svc.lock().unwrap().grant_note("diary");
    let s2 = svc.clone();
    let url = start_with(ai(|_, _, _, _| async { Ok(String::new()) }), move |d| {
        d.muse_write = Some(s2);
    })
    .await;
    let mut c = Client::dial(&url).await;
    c.send(json!({"type": "musePermissions", "notes": []})).await;
    eventually(&svc, "diary revoked by the later session", |s| s.list_permitted_notes().is_empty()).await;
}

#[tokio::test]
async fn progress_then_disconnect_resends_only_the_remainder() {
    let svc = service();
    svc.lock().unwrap().grant_note("diary");
    svc.lock().unwrap().append_note("w1", "diary", "abcdef");
    let s2 = svc.clone();
    let url = start_with(ai(|_, _, _, _| async { Ok(String::new()) }), move |d| {
        d.muse_write = Some(s2);
    })
    .await;
    {
        let (mut c, w) = start_delivery(&url, "diary").await;
        assert_eq!(w["text"], "abcdef", "{w}");
        // The plugin wrote "abc", reported progress, then went away.
        c.send(json!({"type": "museWriteProgress", "id": "w1", "writtenChars": 3})).await;
        eventually(&svc, "progress recorded", |s| {
            s.get_write_status("w1").map_or(false, |st| st.state_str() == "delivering")
        })
        .await;
        drop(c);
    }
    eventually(&svc, "w1 back in the queue after disconnect", |s| {
        s.get_write_status("w1").map_or(false, |st| st.state_str() == "queued")
    })
    .await;
    let (_c, w) = start_delivery(&url, "diary").await;
    assert_eq!(w["text"], "def", "only the remainder is sent again: {w}");
}
