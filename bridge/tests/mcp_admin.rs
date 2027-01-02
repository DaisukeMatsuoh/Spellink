//! The Bridge App MCP token screen's admin door (ADR 0025 §3): issuing,
//! rotating and revoking the token, the kill switch, and the permitted-note
//! list — over the real HTTP routes, behind the local-only admin guard.

mod common;

use common::*;
use serde_json::{Value, json};
use spellink_bridge::connector::McpService;
use spellink_bridge::mcptoken::{TokenStore, mcp_admin};
use spellink_bridge::musewrite::{MuseWriteService, NoteHistory};
use spellink_bridge::relmcp::mcp_token_hash;
use std::sync::{Arc, Mutex};

struct NoHistory;

impl NoteHistory for NoHistory {
    fn recent(&self, _note_id: &str, _max_chars: i64) -> Vec<(String, String)> {
        vec![]
    }
}

struct Env {
    env: PairEnv,
    svc: McpService,
    _dir: tempfile::TempDir,
}

async fn env() -> Env {
    let dir = tempfile::tempdir().unwrap();
    let svc: McpService = Arc::new(Mutex::new(MuseWriteService::new(Arc::new(NoHistory))));
    let store = TokenStore::new(dir.path().join("mcp.token"));
    let (tx, _rx) = tokio::sync::watch::channel::<Option<String>>(None);
    let mcp = mcp_admin(svc.clone(), store, None, tx);
    let e = PairEnv::with(|_, admin| admin.as_mut().unwrap().mcp = Some(mcp)).await;
    Env { env: e, svc, _dir: dir }
}

fn body(s: &str) -> Value {
    serde_json::from_str(s).unwrap()
}

#[tokio::test]
async fn mcp_status_starts_without_a_token_and_lists_no_notes() {
    let e = env().await;
    let (status, got) = e.env.admin("GET", "/admin/mcp", None).await;
    assert_eq!(status, 200, "{got}");
    let got = body(&got);
    assert_eq!(got["hasToken"], false);
    assert_eq!(got["killSwitch"], false);
    assert_eq!(got["notes"], json!([]));
    assert!(got.get("token").is_none(), "the status never carries the token: {got}");
}

#[tokio::test]
async fn issue_returns_the_token_once_and_the_status_never_does() {
    let e = env().await;
    let (status, got) = e.env.admin("POST", "/admin/mcp/token/issue", None).await;
    assert_eq!(status, 201, "{got}");
    let token = body(&got)["token"].as_str().unwrap().to_string();
    assert_eq!(token.len(), 43, "a long random token");
    let (status, got) = e.env.admin("GET", "/admin/mcp", None).await;
    assert_eq!(status, 200, "{got}");
    let got = body(&got);
    assert_eq!(got["hasToken"], true);
    assert_eq!(got["tokenFingerprint"].as_str().unwrap(), &mcp_token_hash(&token)[..8]);
    assert!(!got.to_string().contains(&token), "the status must never carry the token: {got}");
    assert_eq!(e.env.admin("POST", "/admin/mcp/token/issue", None).await.0, 409, "issuing twice is refused; rotate instead");
}

#[tokio::test]
async fn rotate_replaces_the_token_and_turns_permission_off() {
    let e = env().await;
    e.svc.lock().unwrap().permissions().grant("diary");
    let (_, first) = e.env.admin("POST", "/admin/mcp/token/issue", None).await;
    let first = body(&first)["token"].as_str().unwrap().to_string();
    let (status, got) = e.env.admin("POST", "/admin/mcp/token/rotate", None).await;
    assert_eq!(status, 200, "{got}");
    let rotated = body(&got)["token"].as_str().unwrap().to_string();
    assert_ne!(rotated, first, "rotation replaces the token");
    assert_ne!(body(&got)["tokenFingerprint"].as_str().unwrap(), &mcp_token_hash(&first)[..8], "the hash changes with the token");
    let (_, got) = e.env.admin("GET", "/admin/mcp", None).await;
    assert_eq!(body(&got)["notes"], json!([{"noteId": "diary", "state": "off"}]), "rotation turns permission off (P5): {got}");
}

#[tokio::test]
async fn revoke_removes_the_token() {
    let e = env().await;
    e.env.admin("POST", "/admin/mcp/token/issue", None).await;
    let (status, got) = e.env.admin("POST", "/admin/mcp/token/revoke", None).await;
    assert_eq!(status, 200, "{got}");
    assert_eq!(body(&got)["hasToken"], false);
    assert_eq!(e.env.admin("POST", "/admin/mcp/token/revoke", None).await.0, 404, "revoking twice is an error");
}

#[tokio::test]
async fn the_kill_switch_suspends_and_restores_through_the_door() {
    let e = env().await;
    e.svc.lock().unwrap().permissions().grant("diary");
    let (status, got) = e.env.admin("POST", "/admin/mcp/kill", Some(json!({"on": true}))).await;
    assert_eq!(status, 200, "{got}");
    let got = body(&got);
    assert_eq!(got["killSwitch"], true);
    assert_eq!(got["notes"], json!([{"noteId": "diary", "state": "suspended"}]), "killed notes are suspended (P2): {got}");
    let (status, got) = e.env.admin("POST", "/admin/mcp/kill", Some(json!({"on": false}))).await;
    assert_eq!(status, 200, "{got}");
    let got = body(&got);
    assert_eq!(got["killSwitch"], false);
    assert_eq!(got["notes"], json!([{"noteId": "diary", "state": "on"}]), "the recorded grant is restored (P6): {got}");
}

#[tokio::test]
async fn the_mcp_door_refuses_what_is_not_authenticated() {
    let e = env().await;
    assert_eq!(http_request(&e.env.http, "GET", "/admin/mcp", &[], None).await.0, 401, "no bearer token");
    assert_eq!(http_request(&e.env.http, "POST", "/admin/mcp/token/issue", &[], None).await.0, 401, "no bearer token");
}
