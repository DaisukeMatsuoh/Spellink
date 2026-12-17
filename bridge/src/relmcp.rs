//! The relay MCP gateway for Muse-initiated writes into permitted notes
//! (ADR 0025, `docs/spec/muse-write.md`, table 3).
//!
//! The table in `muse-write.md` is the source data. `table3` below encodes it
//! exactly, and the tests check every cell against the document. If the table
//! changes, change the document first, then the function, then the tests
//! (ADR 0014).
//!
//! # The exception, stated plainly
//!
//! The relay used to be a pipe that never looked inside (ADR 0010). For
//! Muse-initiated writes it is not: a Muse-side write passes through the relay
//! in plaintext, and that is an exception **only for notes the user has
//! permitted, per note (default off)**. A lasso ask (device -> bridge) stays
//! encrypted end to end exactly as before, and the relay never logs or stores
//! note text (I4): only the tool name, the result, the time, and the text
//! *length* are recorded. The relay holds no queue: when the bridge is
//! offline the call fails as `bridge_offline` (I5, R4).
//!
//! # What lives where
//!
//! * `table3` — the state machine of one relay MCP call (table 3).
//! * `McpGateway` — the JSON-RPC 2.0 endpoint (`POST /mcp`, streamable HTTP):
//!   auth by bearer MCP token, `tools/list`, `tools/call`, and the local
//!   `initialize` / `ping` answers. The bridge call itself goes through the
//!   `BridgeCall` trait, so tests substitute a fake bridge.
//! * `dispatch` — the bridge-side call of one tool against a
//!   `MuseWriteService` (the pure function `connector.rs` runs when a
//!   `{"type":"mcp",...}` control message arrives).
//! * `mcp_token_hash` / `mcp_token_frame` / `build_mcp_frame` /
//!   `parse_mcp_result` — the token-hash and control-frame shapes shared by
//!   the relay and the bridge.
//!
//! The Model API is out of scope (ADR 0024/0025): nothing here talks to it.
//!
//! # Proposed values (❓ in muse-write.md)
//!
//! The numbers below are the spec's *proposals*, not agreed decisions. They
//! are named constants so a decision changes one line, and the comments say so.

use crate::musewrite::{MAX_TEXT_CHARS, MuseWriteService, WriteFailure, valid_id};
use crate::relay::Limiter;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The protocol version this gateway answers with when the client does not
/// ask for one (MCP 2025-06-18).
pub const PROTOCOL_VERSION: &str = "2025-06-18";
/// The name this gateway reports as `serverInfo.name`.
pub const SERVER_NAME: &str = "spellink-relay-mcp";
/// Proposed: at most 60 MCP calls per token hash per minute (muse-write.md
/// ❓6). The relay's `Limiter` is reused, one entry per token hash.
pub const MCP_RATE_LIMIT_PER_MIN: usize = 60;
/// Proposed: `read_note` returns at most 8000 characters (muse-write.md ❓6).
/// The skeleton's `read_note` tests use 8000 as the usual budget.
pub const MAX_READ_CHARS: i64 = 8000;
/// How long the relay waits for the bridge to answer one MCP call: the
/// spec's proposed 10 s (`musewrite::RELAY_WAIT_SECS`, muse-write.md ❓).
pub const BRIDGE_WAIT: Duration = Duration::from_secs(crate::musewrite::RELAY_WAIT_SECS);
/// The MCP endpoint path. No room id is ever in the URL (ADR 0025 §3).
pub const MCP_PATH: &str = "/mcp";

// ---------------------------------------------------------------------------
// Table 3: one relay MCP call
// ---------------------------------------------------------------------------

/// muse-write.md, table 3: the state of one relay MCP call.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CallState {
    NoCall,
    CheckingAuth,
    Forwarding,
    WaitingBridge,
    Done,
    Failed,
}

impl CallState {
    pub fn is_terminal(self) -> bool {
        matches!(self, CallState::Done | CallState::Failed)
    }
    pub fn as_str(self) -> &'static str {
        match self {
            CallState::NoCall => "no_call",
            CallState::CheckingAuth => "checking_auth",
            CallState::Forwarding => "forwarding",
            CallState::WaitingBridge => "waiting_bridge",
            CallState::Done => "done",
            CallState::Failed => "failed",
        }
    }
}

/// muse-write.md, table 3: the events that move one relay MCP call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallEvent {
    Call,
    AuthOk,
    AuthFail,
    BridgeAnswers,
    BridgeOffline,
    BridgeTimeout,
    BridgeError,
    BridgeStops,
}

/// One cell of table 3: the state after the event, and the action that ran.
/// The action is the `Rn` id from muse-write.md; `—` means the event cannot
/// happen in that state, `×` means it happens but is ignored (recorded only).
///
/// Note: the document gives `Forwarding` and `WaitingBridge` the same
/// transitions for the bridge events. The implementation moves
/// `Forwarding` -> `WaitingBridge` when the control connection has accepted
/// the frame; that step has no event in the document, and both states answer
/// the bridge events identically, so the table stays exact.
pub fn table3(state: CallState, event: CallEvent) -> (CallState, &'static str) {
    use CallEvent::*;
    use CallState::*;
    match (state, event) {
        (NoCall, Call) => (CheckingAuth, "R1"),
        (NoCall, AuthOk) | (NoCall, AuthFail) => (NoCall, "—"),
        (NoCall, BridgeAnswers) | (NoCall, BridgeOffline) | (NoCall, BridgeTimeout) | (NoCall, BridgeError) => (NoCall, "—"),
        (NoCall, BridgeStops) => (NoCall, "×"),

        (CheckingAuth, Call) => (CheckingAuth, "—"),
        (CheckingAuth, AuthOk) => (Forwarding, "R2"),
        (CheckingAuth, AuthFail) => (Failed, "R3"),
        (CheckingAuth, BridgeAnswers) | (CheckingAuth, BridgeOffline) | (CheckingAuth, BridgeTimeout) | (CheckingAuth, BridgeError) => (CheckingAuth, "—"),
        (CheckingAuth, BridgeStops) => (CheckingAuth, "×"),

        (Forwarding, Call) => (Forwarding, "—"),
        (Forwarding, AuthOk) | (Forwarding, AuthFail) => (Forwarding, "—"),
        (Forwarding, BridgeAnswers) => (Forwarding, "—"),
        (Forwarding, BridgeOffline) => (Failed, "R4"),
        (Forwarding, BridgeTimeout) => (Failed, "R5"),
        (Forwarding, BridgeError) => (Failed, "R6"),
        (Forwarding, BridgeStops) => (Forwarding, "×"),

        (WaitingBridge, Call) => (WaitingBridge, "—"),
        (WaitingBridge, AuthOk) | (WaitingBridge, AuthFail) => (WaitingBridge, "—"),
        (WaitingBridge, BridgeAnswers) => (Done, "R7"),
        (WaitingBridge, BridgeOffline) => (Failed, "R4"),
        (WaitingBridge, BridgeTimeout) => (Failed, "R5"),
        (WaitingBridge, BridgeError) => (Failed, "R6"),
        (WaitingBridge, BridgeStops) => (WaitingBridge, "×"),

        (Done, Call) => (Done, "—"),
        (Done, AuthOk) | (Done, AuthFail) => (Done, "—"),
        (Done, BridgeAnswers) | (Done, BridgeOffline) | (Done, BridgeTimeout) | (Done, BridgeError) => (Done, "×"),
        (Done, BridgeStops) => (Done, "×"),

        (Failed, Call) => (Failed, "—"),
        (Failed, AuthOk) | (Failed, AuthFail) => (Failed, "—"),
        (Failed, BridgeAnswers) | (Failed, BridgeOffline) | (Failed, BridgeTimeout) | (Failed, BridgeError) => (Failed, "×"),
        (Failed, BridgeStops) => (Failed, "×"),
    }
}

// ---------------------------------------------------------------------------
// Token hash, note-id hash, call ids, control frames
// ---------------------------------------------------------------------------

/// The relay stores only this hash of an MCP token, never the token itself
/// (the same idea as `relay::room_id`). The full 64 hex characters.
pub fn mcp_token_hash(token: &str) -> String {
    let h = Sha256::digest(format!("spellink-mcp-v1:{token}").as_bytes());
    hex::encode(h)
}

/// A token hash is 64 lowercase hex characters.
pub fn valid_mcp_token_hash(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The hash recorded for a note id in logs (muse-write.md ❓: a note id may
/// contain the note's name, so the log carries the hash, not the id). The
/// first 16 hex characters of the SHA-256.
pub fn hash_note_id(note_id: &str) -> String {
    let h = Sha256::digest(note_id.as_bytes());
    hex::encode(&h[..8])
}

/// A call id the relay makes: 32 random hex characters.
pub fn new_call_id() -> String {
    use rand::Rng;
    let mut b = [0u8; 16];
    rand::rng().fill_bytes(&mut b);
    hex::encode(b)
}

/// The frame a bridge sends on its control connection to register its MCP
/// token hash for its room. Re-registration replaces the old hash. The token
/// itself never travels in this frame.
pub fn mcp_token_frame(token_hash: &str) -> String {
    format!("{{\"type\":\"mcp_token\",\"token_hash\":\"{token_hash}\"}}")
}

/// The frame a bridge sends to take an MCP token hash back: the relay drops
/// that hash, so the old token stops working without waiting for a
/// reconnect. The token itself never travels in this frame.
pub fn mcp_token_revoke_frame(token_hash: &str) -> String {
    format!("{{\"type\":\"mcp_token_revoke\",\"token_hash\":\"{token_hash}\"}}")
}

/// The frame the relay sends to the bridge for one tool call:
/// `{"type":"mcp","id":<call_id>,"tool":<name>,"arguments":{...}}`.
pub fn build_mcp_frame(call_id: &str, tool: &str, arguments: &Value) -> String {
    serde_json::json!({"type": "mcp", "id": call_id, "tool": tool, "arguments": arguments}).to_string()
}

/// Reads a bridge answer frame. Returns the call id and the result, or the
/// call id and the bridge's error. `None` when the frame is not an
/// `mcp_result` frame at all.
pub fn parse_mcp_result(text: &str) -> Option<(String, Result<Value, BridgeError>)> {
    let v: Value = serde_json::from_str(text).ok()?;
    if v["type"].as_str() != Some("mcp_result") {
        return None;
    }
    let id = v["id"].as_str()?.to_string();
    if let Some(result) = v.get("result") {
        return Some((id, Ok(result.clone())));
    }
    let err = v.get("error")?;
    let code = err["code"].as_str().unwrap_or("bridge_error").to_string();
    let message = err["message"].as_str().unwrap_or("the bridge returned an error").to_string();
    Some((id, Err(BridgeError::Error { code, message })))
}

/// One log line for a relay MCP call. Metadata only (I4): the tool name, the
/// result, and the text *length* — never the note text. A note id is recorded
/// only as its hash (see `hash_note_id`).
pub fn log_line(tool: &str, result: &str, text_len: usize, note_id: Option<&str>) -> String {
    match note_id {
        Some(id) => format!("mcp tool={tool} result={result} text_len={text_len} note={}", hash_note_id(id)),
        None => format!("mcp tool={tool} result={result} text_len={text_len}"),
    }
}

// ---------------------------------------------------------------------------
// The bridge call (abstracted so tests can substitute a fake bridge)
// ---------------------------------------------------------------------------

/// Why a relay MCP call failed at the bridge step (R4–R6).
#[derive(Debug, Clone, PartialEq)]
pub enum BridgeError {
    /// The bridge has no control connection (R4).
    Offline,
    /// The bridge did not answer within `BRIDGE_WAIT` (R5).
    Timeout,
    /// The bridge answered with an error; its code and message are passed
    /// through to Muse unchanged (R6).
    Error { code: String, message: String },
}

impl BridgeError {
    /// The failure reason, for logs and for the JSON-RPC error message.
    pub fn reason(&self) -> &'static str {
        match self {
            BridgeError::Offline => "bridge_offline",
            BridgeError::Timeout => "bridge_timeout",
            BridgeError::Error { .. } => "bridge_error",
        }
    }
}

/// The relay's way of reaching one bridge: one tool call, answered with the
/// tool's result JSON or a `BridgeError`. The real implementation forwards
/// over the bridge's control connection (`relay::Relay`); tests use a fake.
pub trait BridgeCall: Send + Sync {
    fn call(&self, room: &str, tool: &str, arguments: Value) -> Pin<Box<dyn Future<Output = Result<Value, BridgeError>> + Send + '_>>;
}

// ---------------------------------------------------------------------------
// Tool definitions and argument validation (gateway side)
// ---------------------------------------------------------------------------

/// The four tools, and no others. Delete, rewrite of existing handwriting,
/// unpermitted-note access, the full note list, permission or settings
/// changes, and command execution are not tools and are never forwarded.
pub const TOOL_NAMES: [&str; 4] = ["list_permitted_notes", "read_note", "append_note", "get_write_status"];

/// The description of one tool, as `tools/list` returns it. Every description
/// says the same two things: only permitted notes, and confirm with the user
/// before writing.
fn tool_description(name: &str) -> &'static str {
    match name {
        "list_permitted_notes" => "許可されたノートの一覧を返します。許可されていないノートは出しません。",
        "read_note" => "許可されたノートの文章を読みます。許可されていないノートは読めません。全文ではなく、ブリッジの履歴（そのノートの前のやり取り）を返すことがあります。",
        "append_note" => "許可されたノートに、手書きの文章を追記します。許可されたノートだけに書けます。書く前に、利用者に確認してください。",
        "get_write_status" => "書き込みの状態を、書き込みの ID で聞きます。許可されたノートの書き込みだけを聞けます。",
        _ => "",
    }
}

fn tool_schema(name: &str) -> Value {
    match name {
        "list_permitted_notes" => serde_json::json!({"type": "object", "properties": {}, "additionalProperties": false}),
        "read_note" => serde_json::json!({
            "type": "object",
            "properties": {
                "note_id": {"type": "string", "description": "許可されたノートの ID"},
                "max_chars": {"type": "integer", "minimum": 1, "maximum": MAX_READ_CHARS, "description": "返す文字数の上限。省略時は 8000"}
            },
            "required": ["note_id"],
            "additionalProperties": false
        }),
        "append_note" => serde_json::json!({
            "type": "object",
            "properties": {
                "write_id": {"type": "string", "description": "書き込みの ID。呼び出し側が作る。重複した ID は既存の結果を返す"},
                "note_id": {"type": "string", "description": "許可されたノートの ID"},
                "text": {"type": "string", "description": "追記する文章。空でなく、2000 字まで"}
            },
            "required": ["write_id", "note_id", "text"],
            "additionalProperties": false
        }),
        "get_write_status" => serde_json::json!({
            "type": "object",
            "properties": {
                "write_id": {"type": "string", "description": "書き込みの ID"}
            },
            "required": ["write_id"],
            "additionalProperties": false
        }),
        _ => serde_json::json!({"type": "object"}),
    }
}

/// The `tools/list` result: the four tools' names, descriptions, and input
/// schemas only.
pub fn tools_list() -> Value {
    let tools: Vec<Value> = TOOL_NAMES
        .iter()
        .map(|name| serde_json::json!({"name": name, "description": tool_description(name), "inputSchema": tool_schema(name)}))
        .collect();
    serde_json::json!({"tools": tools})
}

/// A tool-call error on the bridge side. `code` travels to the bridge's
/// `mcp_result` error frame and, through the relay, to Muse.
#[derive(Debug, Clone, PartialEq)]
pub struct McpError {
    pub code: &'static str,
    pub message: String,
}

impl McpError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        McpError { code, message: message.into() }
    }
    pub fn invalid_params(message: impl Into<String>) -> Self {
        McpError::new("invalid_params", message)
    }
    pub fn unknown_tool(tool: &str) -> Self {
        McpError::new("unknown_tool", format!("unknown tool: {tool}"))
    }
}

fn arg_str<'a>(args: &'a Value, field: &str) -> Result<&'a str, McpError> {
    args.get(field).and_then(|v| v.as_str()).ok_or_else(|| McpError::invalid_params(format!("{field} must be a string")))
}

fn reject_unknown_fields(args: &Value, allowed: &[&str]) -> Result<(), McpError> {
    let Some(obj) = args.as_object() else { return Err(McpError::invalid_params("arguments must be an object")) };
    for key in obj.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(McpError::invalid_params(format!("unknown argument: {key}")));
        }
    }
    Ok(())
}

/// The gateway-side argument check (ADR 0025 §3: the relay validates before
/// forwarding, so a bad call never reaches the bridge). The bridge validates
/// again in `dispatch`.
pub fn validate_arguments(tool: &str, args: &Value) -> Result<(), McpError> {
    if !TOOL_NAMES.contains(&tool) {
        return Err(McpError::unknown_tool(tool));
    }
    match tool {
        "list_permitted_notes" => reject_unknown_fields(args, &[]),
        "read_note" => {
            reject_unknown_fields(args, &["note_id", "max_chars"])?;
            let note_id = arg_str(args, "note_id")?;
            if !valid_id(note_id) {
                return Err(McpError::invalid_params("note_id is not a valid id"));
            }
            if let Some(max) = args.get("max_chars") {
                let Some(n) = max.as_i64() else { return Err(McpError::invalid_params("max_chars must be an integer")) };
                if !(1..=MAX_READ_CHARS).contains(&n) {
                    return Err(McpError::invalid_params(format!("max_chars must be 1..={MAX_READ_CHARS}")));
                }
            }
            Ok(())
        }
        "append_note" => {
            reject_unknown_fields(args, &["write_id", "note_id", "text"])?;
            let write_id = arg_str(args, "write_id")?;
            let note_id = arg_str(args, "note_id")?;
            let text = arg_str(args, "text")?;
            if !valid_id(write_id) {
                return Err(McpError::invalid_params("write_id is not a valid id"));
            }
            if !valid_id(note_id) {
                return Err(McpError::invalid_params("note_id is not a valid id"));
            }
            let n = text.chars().count();
            if text.is_empty() || n > MAX_TEXT_CHARS {
                return Err(McpError::invalid_params(format!("text must be 1..={MAX_TEXT_CHARS} characters")));
            }
            Ok(())
        }
        "get_write_status" => {
            reject_unknown_fields(args, &["write_id"])?;
            let write_id = arg_str(args, "write_id")?;
            if !valid_id(write_id) {
                return Err(McpError::invalid_params("write_id is not a valid id"));
            }
            Ok(())
        }
        _ => Err(McpError::unknown_tool(tool)),
    }
}

// ---------------------------------------------------------------------------
// Bridge-side dispatch: one tool call against the MuseWriteService
// ---------------------------------------------------------------------------

fn failure_code(f: &WriteFailure) -> &'static str {
    match f {
        WriteFailure::NotPermitted => "not_permitted",
        WriteFailure::BadRequest => "bad_request",
        WriteFailure::NoteNotFound => "note_not_found",
        WriteFailure::Expired => "expired",
        WriteFailure::WriteFailed(_) => "write_failed",
    }
}

/// Runs one tool call against the bridge's `MuseWriteService` (the pure
/// function `connector.rs` calls for a `{"type":"mcp",...}` control message).
/// The gateway has already validated the arguments; the service validates
/// again (permission, shape, length), so a call that reaches here through any
/// other path is still checked. Unknown tools and unpermitted notes are
/// errors, never forwarded to the plugin.
pub fn dispatch(service: &mut MuseWriteService, tool: &str, args: &Value) -> Result<Value, McpError> {
    validate_arguments(tool, args)?;
    match tool {
        "list_permitted_notes" => {
            let notes: Vec<Value> = service.list_permitted_notes().iter().map(|id| serde_json::json!({"note_id": id})).collect();
            // The heading and updated time of the spec's return shape are not
            // held by the skeleton service (it keeps ids only); they are
            // omitted rather than invented. Full-note metadata is still
            // undecided (muse-write.md ❓, ADR 0025).
            Ok(serde_json::json!({"notes": notes}))
        }
        "read_note" => {
            let note_id = arg_str(args, "note_id")?;
            let max_chars = args.get("max_chars").and_then(|v| v.as_i64()).unwrap_or(MAX_READ_CHARS);
            match service.read_note(note_id, max_chars) {
                Ok(read) => Ok(serde_json::json!({"note_id": note_id, "text": read.text, "full_text_available": read.full_text_available})),
                Err(f) => Err(McpError::new(failure_code(&f), format!("read_note failed: {}", f.as_str()))),
            }
        }
        "append_note" => {
            let write_id = arg_str(args, "write_id")?;
            let note_id = arg_str(args, "note_id")?;
            let text = arg_str(args, "text")?;
            let status = service.append_note(write_id, note_id, text);
            let mut out = serde_json::json!({"write_id": status.write_id, "status": status.state_str()});
            if let Some(reason) = &status.reason {
                out["reason"] = Value::String(failure_code(reason).to_string());
            }
            Ok(out)
        }
        "get_write_status" => {
            let write_id = arg_str(args, "write_id")?;
            // Only a permitted note's writes may be asked about (decided
            // 2026-12-17): a write whose note is Off or Suspended is
            // refused, like read_note / append_note. A write that already
            // failed as bad_request / not_permitted reports that failure
            // instead — it carries no note content either way.
            if let Some(status) = service.get_write_status(write_id) {
                let already_refused = matches!(status.reason, Some(WriteFailure::BadRequest) | Some(WriteFailure::NotPermitted));
                if !already_refused {
                    if let Some(note_id) = service.write_note_id(write_id) {
                        if !service.allows_write(&note_id) {
                            return Err(McpError::new("not_permitted", "get_write_status failed: not_permitted"));
                        }
                    }
                }
            }
            match service.get_write_status(write_id) {
                Some(status) => {
                    let mut out = serde_json::json!({"write_id": status.write_id, "status": status.state_str()});
                    if let Some(reason) = &status.reason {
                        out["reason"] = Value::String(failure_code(reason).to_string());
                    }
                    Ok(out)
                }
                None => Err(McpError::new("unknown_write", format!("unknown write: {write_id}"))),
            }
        }
        _ => Err(McpError::unknown_tool(tool)),
    }
}

/// Answers one relay->bridge control message. Returns the
/// `{"type":"mcp_result",...}` frame to send back, or `None` when the message
/// is not an `mcp` call. The reply carries the result or the error, never the
/// note text beyond what the tool itself returns (the bridge's own
/// `read_note` history text is the tool's answer, not a log line).
pub fn handle_mcp_control(v: &Value, service: &mut MuseWriteService) -> Option<Value> {
    if v["type"].as_str() != Some("mcp") {
        return None;
    }
    let id = v["id"].as_str()?;
    let tool = v["tool"].as_str().unwrap_or("");
    let args = v.get("arguments").cloned().unwrap_or(Value::Null);
    let args = if args.is_null() { serde_json::json!({}) } else { args };
    let reply = match dispatch(service, tool, &args) {
        Ok(result) => serde_json::json!({"type": "mcp_result", "id": id, "result": result}),
        Err(e) => serde_json::json!({"type": "mcp_result", "id": id, "error": {"code": e.code, "message": e.message}}),
    };
    Some(reply)
}

// ---------------------------------------------------------------------------
// The JSON-RPC gateway (POST /mcp)
// ---------------------------------------------------------------------------

/// JSON-RPC error codes used by this gateway. `-32001`/`-32002` are the
/// gateway's own server errors (unauthorized / rate-limited); `-32003` and
/// `-32004` are the relay's bridge failures (R4/R5); a bridge error (R6)
/// returns `-32000` with the bridge's message and its code in `data`.
pub mod rpc_code {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const BRIDGE_ERROR: i64 = -32000;
    pub const UNAUTHORIZED: i64 = -32001;
    pub const RATE_LIMITED: i64 = -32002;
    pub const BRIDGE_OFFLINE: i64 = -32003;
    pub const BRIDGE_TIMEOUT: i64 = -32004;
}

fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    serde_json::json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn rpc_result(id: &Value, result: Value) -> Value {
    serde_json::json!({"jsonrpc": "2.0", "id": id, "result": result})
}

/// The bearer token from an `Authorization` header, if it is shaped like
/// `Bearer <token>`.
pub fn bearer_token(authorization: Option<&str>) -> Option<String> {
    let header = authorization?;
    let token = header.strip_prefix("Bearer ")?;
    if token.is_empty() {
        return None;
    }
    Some(token.to_string())
}

/// The MCP gateway: token-hash registry, per-hash rate limit, and a bridge to
/// forward tool calls to. The token registry and the limiter are shared with
/// the relay (`relay::Relay` holds the same `Arc`s, so a hash registered over
/// a bridge's control connection is visible here). The relay never stores a
/// token, only its hash; the URL carries no room id.
pub struct McpGateway {
    tokens: Arc<Mutex<HashMap<String, String>>>,
    limiter: Arc<Limiter>,
    bridge: Arc<dyn BridgeCall>,
}

impl McpGateway {
    pub fn new(tokens: Arc<Mutex<HashMap<String, String>>>, limiter: Arc<Limiter>, bridge: Arc<dyn BridgeCall>) -> Self {
        McpGateway { tokens, limiter, bridge }
    }

    /// Registers a token hash for a room (the bridge's control connection
    /// sends this; re-registration replaces the old hash). Test and operator
    /// use only: the Bridge App token-issuing screen is a later slice.
    pub fn register_token_hash(&self, token_hash: &str, room: &str) {
        self.tokens.lock().unwrap().insert(token_hash.to_string(), room.to_string());
    }

    /// The room a token hash belongs to, if it is registered.
    pub fn room_for_hash(&self, token_hash: &str) -> Option<String> {
        self.tokens.lock().unwrap().get(token_hash).cloned()
    }

    /// Handles one JSON-RPC 2.0 request body. Returns the response object, or
    /// `None` for a notification (no `id`), which gets no answer. Table 3
    /// governs `tools/call`; the local methods (`initialize`, `tools/list`,
    /// `ping`) go through auth only (R1/R3) and answer without a bridge call.
    /// No note text is ever logged or stored here.
    pub async fn handle(&self, body: &Value, authorization: Option<&str>) -> Option<Value> {
        let id = body.get("id").cloned().unwrap_or(Value::Null);
        let is_notification = body.get("id").is_none();
        let method = match body.get("method").and_then(|m| m.as_str()) {
            Some(m) => m,
            None => {
                if is_notification {
                    return None;
                }
                return Some(rpc_error(&id, rpc_code::INVALID_REQUEST, "a method name is required"));
            }
        };
        // Notifications get no answer, before or after auth.
        if method.starts_with("notifications/") {
            return None;
        }

        // R1: check the token's hash. The token itself is never stored.
        let mut state = CallState::NoCall;
        let (next, action) = table3(state, CallEvent::Call);
        debug_assert_eq!((next, action), (CallState::CheckingAuth, "R1"));
        state = next;
        let room = match bearer_token(authorization).map(|t| mcp_token_hash(&t)).and_then(|h| self.room_for_hash(&h).map(|room| (h, room))) {
            Some((hash, room)) => {
                if !self.limiter.allow(&hash, Instant::now()) {
                    let (next, action) = table3(state, CallEvent::AuthFail);
                    debug_assert_eq!((next, action), (CallState::Failed, "R3"));
                    let _ = next;
                    return Some(rpc_error(&id, rpc_code::RATE_LIMITED, "rate_limited"));
                }
                room
            }
            None => {
                let (next, action) = table3(state, CallEvent::AuthFail);
                debug_assert_eq!((next, action), (CallState::Failed, "R3"));
                let _ = next;
                return Some(rpc_error(&id, rpc_code::UNAUTHORIZED, "unauthorized"));
            }
        };

        match method {
            "initialize" => {
                // The client's requested version, when it asks for one;
                // otherwise 2025-06-18.
                let version = body
                    .get("params")
                    .and_then(|p| p.get("protocolVersion"))
                    .and_then(|v| v.as_str())
                    .filter(|v| !v.is_empty())
                    .unwrap_or(PROTOCOL_VERSION)
                    .to_string();
                Some(rpc_result(
                    &id,
                    serde_json::json!({
                        "protocolVersion": version,
                        "capabilities": {"tools": {}},
                        "serverInfo": {"name": SERVER_NAME, "version": env!("CARGO_PKG_VERSION")},
                        "instructions": "許可されたノートだけを読み書きします。ノートに書く前に、利用者に確認してください。ラッソからの質問は、このゲートウェイとは別に、暗号化されたまま届きます。"
                    }),
                ))
            }
            "ping" => Some(rpc_result(&id, serde_json::json!({}))),
            "tools/list" => Some(rpc_result(&id, tools_list())),
            "tools/call" => {
                let params = body.get("params").cloned().unwrap_or(Value::Null);
                let name = params.get("name").and_then(|n| n.as_str()).unwrap_or("");
                let args = params.get("arguments").cloned().unwrap_or_else(|| serde_json::json!({}));
                let args = if args.is_null() { serde_json::json!({}) } else { args };
                // R2: authorised; the call is forwarded to the bridge.
                let (next, action) = table3(state, CallEvent::AuthOk);
                debug_assert_eq!((next, action), (CallState::Forwarding, "R2"));
                state = next;
                // The gateway validates before forwarding, so a bad tool or
                // bad arguments never reach the bridge.
                if let Err(e) = validate_arguments(name, &args) {
                    let _ = table3(state, CallEvent::BridgeError);
                    return Some(rpc_error(&id, rpc_code::INVALID_PARAMS, &e.message));
                }
                // The frame was accepted by the control connection: the call
                // is now waiting for the bridge (see the `table3` note).
                state = CallState::WaitingBridge;
                match self.bridge.call(&room, name, args).await {
                    Ok(result) => {
                        let (next, action) = table3(state, CallEvent::BridgeAnswers);
                        debug_assert_eq!((next, action), (CallState::Done, "R7"));
                        let _ = next;
                        Some(rpc_result(&id, serde_json::json!({"content": [{"type": "text", "text": result.to_string()}], "structuredContent": result})))
                    }
                    Err(BridgeError::Offline) => {
                        let (next, action) = table3(state, CallEvent::BridgeOffline);
                        debug_assert_eq!((next, action), (CallState::Failed, "R4"));
                        let _ = next;
                        Some(rpc_error(&id, rpc_code::BRIDGE_OFFLINE, "bridge_offline"))
                    }
                    Err(BridgeError::Timeout) => {
                        let (next, action) = table3(state, CallEvent::BridgeTimeout);
                        debug_assert_eq!((next, action), (CallState::Failed, "R5"));
                        let _ = next;
                        Some(rpc_error(&id, rpc_code::BRIDGE_TIMEOUT, "bridge_timeout"))
                    }
                    Err(BridgeError::Error { code, message }) => {
                        let (next, action) = table3(state, CallEvent::BridgeError);
                        debug_assert_eq!((next, action), (CallState::Failed, "R6"));
                        let _ = next;
                        let mut err = rpc_error(&id, rpc_code::BRIDGE_ERROR, &message);
                        err["error"]["data"] = serde_json::json!({"code": code});
                        Some(err)
                    }
                }
            }
            _ => Some(rpc_error(&id, rpc_code::METHOD_NOT_FOUND, "method not found")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::musewrite::{MuseWriteService, NoteHistory};
    use std::sync::Mutex as StdMutex;
    use std::time::Duration as StdDuration;

    // -- table 3: every cell, against muse-write.md -------------------------

    const ALL_CALL_STATES: [CallState; 6] =
        [CallState::NoCall, CallState::CheckingAuth, CallState::Forwarding, CallState::WaitingBridge, CallState::Done, CallState::Failed];
    const ALL_CALL_EVENTS: [CallEvent; 8] = [
        CallEvent::Call,
        CallEvent::AuthOk,
        CallEvent::AuthFail,
        CallEvent::BridgeAnswers,
        CallEvent::BridgeOffline,
        CallEvent::BridgeTimeout,
        CallEvent::BridgeError,
        CallEvent::BridgeStops,
    ];

    /// The document's table 3, written out as (state, event) -> (state,
    /// action) — the shape the code must match, cell for cell.
    fn expected_table3(state: CallState, event: CallEvent) -> (CallState, &'static str) {
        use CallEvent::*;
        use CallState::*;
        match (state, event) {
            (NoCall, Call) => (CheckingAuth, "R1"),
            (NoCall, AuthOk) | (NoCall, AuthFail) => (NoCall, "—"),
            (NoCall, BridgeAnswers) | (NoCall, BridgeOffline) | (NoCall, BridgeTimeout) | (NoCall, BridgeError) => (NoCall, "—"),
            (NoCall, BridgeStops) => (NoCall, "×"),
            (CheckingAuth, Call) => (CheckingAuth, "—"),
            (CheckingAuth, AuthOk) => (Forwarding, "R2"),
            (CheckingAuth, AuthFail) => (Failed, "R3"),
            (CheckingAuth, BridgeAnswers) | (CheckingAuth, BridgeOffline) | (CheckingAuth, BridgeTimeout) | (CheckingAuth, BridgeError) => (CheckingAuth, "—"),
            (CheckingAuth, BridgeStops) => (CheckingAuth, "×"),
            (Forwarding, Call) => (Forwarding, "—"),
            (Forwarding, AuthOk) | (Forwarding, AuthFail) => (Forwarding, "—"),
            (Forwarding, BridgeAnswers) => (Forwarding, "—"),
            (Forwarding, BridgeOffline) => (Failed, "R4"),
            (Forwarding, BridgeTimeout) => (Failed, "R5"),
            (Forwarding, BridgeError) => (Failed, "R6"),
            (Forwarding, BridgeStops) => (Forwarding, "×"),
            (WaitingBridge, Call) => (WaitingBridge, "—"),
            (WaitingBridge, AuthOk) | (WaitingBridge, AuthFail) => (WaitingBridge, "—"),
            (WaitingBridge, BridgeAnswers) => (Done, "R7"),
            (WaitingBridge, BridgeOffline) => (Failed, "R4"),
            (WaitingBridge, BridgeTimeout) => (Failed, "R5"),
            (WaitingBridge, BridgeError) => (Failed, "R6"),
            (WaitingBridge, BridgeStops) => (WaitingBridge, "×"),
            (Done, Call) => (Done, "—"),
            (Done, AuthOk) | (Done, AuthFail) => (Done, "—"),
            (Done, BridgeAnswers) | (Done, BridgeOffline) | (Done, BridgeTimeout) | (Done, BridgeError) => (Done, "×"),
            (Done, BridgeStops) => (Done, "×"),
            (Failed, Call) => (Failed, "—"),
            (Failed, AuthOk) | (Failed, AuthFail) => (Failed, "—"),
            (Failed, BridgeAnswers) | (Failed, BridgeOffline) | (Failed, BridgeTimeout) | (Failed, BridgeError) => (Failed, "×"),
            (Failed, BridgeStops) => (Failed, "×"),
        }
    }

    #[test]
    fn table3_matches_the_document_in_every_cell() {
        for state in ALL_CALL_STATES {
            for event in ALL_CALL_EVENTS {
                let got = table3(state, event);
                let want = expected_table3(state, event);
                assert_eq!(got, want, "table3 {state:?} + {event:?}");
            }
        }
    }

    // -- token hash and log ---------------------------------------------------

    #[test]
    fn the_token_hash_is_a_full_sha256_and_never_the_token() {
        let h = mcp_token_hash("some-long-random-token");
        assert_eq!(h.len(), 64);
        assert!(valid_mcp_token_hash(&h));
        assert!(!h.contains("some-long-random-token"));
        assert_eq!(mcp_token_hash("some-long-random-token"), h, "the hash is stable");
        assert_ne!(mcp_token_hash("another-token"), h);
        assert!(!valid_mcp_token_hash("xyz"));
        assert!(!valid_mcp_token_hash(&h[..32]), "a room id is not a token hash");
    }

    #[test]
    fn the_log_line_carries_metadata_only_never_the_note_text() {
        let line = log_line("append_note", "queued", 42, Some("diary"));
        assert!(line.contains("append_note") && line.contains("queued") && line.contains("42"));
        assert!(line.contains(&hash_note_id("diary")), "the note id is hashed, not plain");
        assert!(!line.contains("diary"));
        assert!(!line.contains("hello secret text"));
        let line = log_line("append_note", "queued", 42, None);
        assert!(!line.contains("note="));
    }

    #[test]
    fn call_ids_are_32_random_hex_characters() {
        let a = new_call_id();
        let b = new_call_id();
        assert_eq!(a.len(), 32);
        assert!(a.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)));
        assert_ne!(a, b);
    }

    #[test]
    fn the_mcp_frames_round_trip() {
        let frame = build_mcp_frame("abc123", "append_note", &serde_json::json!({"note_id": "diary"}));
        let v: Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(v["type"], "mcp");
        assert_eq!(v["id"], "abc123");
        assert_eq!(v["tool"], "append_note");
        let ok = parse_mcp_result(r#"{"type":"mcp_result","id":"abc123","result":{"status":"queued"}}"#).unwrap();
        assert_eq!(ok.0, "abc123");
        assert_eq!(ok.1.unwrap()["status"], "queued");
        let err = parse_mcp_result(r#"{"type":"mcp_result","id":"abc123","error":{"code":"not_permitted","message":"no"}}"#).unwrap();
        assert_eq!(err.1, Err(BridgeError::Error { code: "not_permitted".into(), message: "no".into() }));
        assert!(parse_mcp_result(r#"{"type":"session","id":"abc123"}"#).is_none());
        let reg = mcp_token_frame(&mcp_token_hash("tok"));
        assert!(reg.contains("mcp_token") && !reg.contains("tok\""), "{reg}");
        let rev = mcp_token_revoke_frame(&mcp_token_hash("tok"));
        let v: Value = serde_json::from_str(&rev).unwrap();
        assert_eq!(v["type"], "mcp_token_revoke");
        assert_eq!(v["token_hash"], mcp_token_hash("tok"));
        assert!(!rev.contains("\"tok\""), "the revoke frame carries the hash, never the token: {rev}");
    }

    // -- dispatch ---------------------------------------------------------------

    struct EmptyHistory;
    impl NoteHistory for EmptyHistory {
        fn recent(&self, _note_id: &str, _max_chars: i64) -> Vec<(String, String)> {
            vec![]
        }
    }

    fn service() -> MuseWriteService {
        MuseWriteService::new(Arc::new(EmptyHistory))
    }

    #[test]
    fn dispatch_refuses_unknown_tools_and_bad_arguments_without_touching_the_service() {
        let mut s = service();
        s.permissions().grant("diary");
        for (tool, args) in [
            ("delete_note", serde_json::json!({"note_id": "diary"})),
            ("append_note", serde_json::json!({"note_id": "diary", "text": "x"})),
            ("append_note", serde_json::json!({"write_id": "w1", "note_id": "diary", "text": ""})),
            ("append_note", serde_json::json!({"write_id": "w1", "note_id": "diary", "text": "a".repeat(MAX_TEXT_CHARS + 1)})),
            ("append_note", serde_json::json!({"write_id": "w1", "note_id": "diary", "text": "x", "extra": 1})),
            ("read_note", serde_json::json!({"note_id": "diary", "max_chars": 0})),
            ("read_note", serde_json::json!({"note_id": "diary", "max_chars": MAX_READ_CHARS + 1})),
            ("get_write_status", serde_json::json!({"write_id": "no such id!"})),
        ] {
            let got = dispatch(&mut s, tool, &args);
            assert!(got.is_err(), "{tool} {args} should fail, got {got:?}");
        }
        // Nothing was queued by the refused calls.
        assert_eq!(s.next_queued("diary"), None);
    }

    #[test]
    fn dispatch_lists_only_permitted_notes_and_reads_history_only() {
        let mut s = service();
        s.permissions().grant("diary");
        let listed = dispatch(&mut s, "list_permitted_notes", &serde_json::json!({})).unwrap();
        assert_eq!(listed["notes"][0]["note_id"], "diary");
        assert_eq!(listed["notes"].as_array().unwrap().len(), 1);
        let read = dispatch(&mut s, "read_note", &serde_json::json!({"note_id": "diary"})).unwrap();
        assert_eq!(read["full_text_available"], false);
        assert_eq!(dispatch(&mut s, "read_note", &serde_json::json!({"note_id": "other"})).unwrap_err().code, "not_permitted");
    }

    #[test]
    fn dispatch_append_returns_the_existing_result_for_a_duplicate_write_id() {
        let mut s = service();
        s.permissions().grant("diary");
        let first = dispatch(&mut s, "append_note", &serde_json::json!({"write_id": "w1", "note_id": "diary", "text": "first"})).unwrap();
        assert_eq!(first["status"], "queued");
        let again = dispatch(&mut s, "append_note", &serde_json::json!({"write_id": "w1", "note_id": "diary", "text": "second"})).unwrap();
        assert_eq!(again["status"], "queued");
        assert_eq!(again["write_id"], "w1");
        let frame = s.plugin_ready("diary").unwrap();
        assert_eq!(frame.text, "first", "the duplicate did not touch the queued write");
    }

    #[test]
    fn dispatch_get_write_status_answers_unknown_write_as_an_error() {
        let mut s = service();
        assert_eq!(dispatch(&mut s, "get_write_status", &serde_json::json!({"write_id": "w9"})).unwrap_err().code, "unknown_write");
        s.permissions().grant("diary");
        dispatch(&mut s, "append_note", &serde_json::json!({"write_id": "w1", "note_id": "diary", "text": "x"})).unwrap();
        let st = dispatch(&mut s, "get_write_status", &serde_json::json!({"write_id": "w1"})).unwrap();
        assert_eq!(st["status"], "queued");
        // Once the note is no longer permitted, the status is refused.
        s.permissions().revoke("diary");
        assert_eq!(dispatch(&mut s, "get_write_status", &serde_json::json!({"write_id": "w1"})).unwrap_err().code, "not_permitted");
        // Suspended (kill switch) is refused the same way.
        s.permissions().grant("diary");
        s.kill_switch_on();
        assert_eq!(dispatch(&mut s, "get_write_status", &serde_json::json!({"write_id": "w1"})).unwrap_err().code, "not_permitted");
    }

    #[test]
    fn handle_mcp_control_builds_the_result_frame() {
        let mut s = service();
        s.permissions().grant("diary");
        let v = serde_json::json!({"type": "mcp", "id": "c1", "tool": "append_note", "arguments": {"write_id": "w1", "note_id": "diary", "text": "hi"}});
        let reply = handle_mcp_control(&v, &mut s).unwrap();
        assert_eq!(reply["type"], "mcp_result");
        assert_eq!(reply["id"], "c1");
        assert_eq!(reply["result"]["status"], "queued");
        // An error becomes an error frame with the same id.
        let v = serde_json::json!({"type": "mcp", "id": "c2", "tool": "delete_note", "arguments": {}});
        let reply = handle_mcp_control(&v, &mut s).unwrap();
        assert_eq!(reply["error"]["code"], "unknown_tool");
        assert!(handle_mcp_control(&serde_json::json!({"type": "session", "id": "s1"}), &mut s).is_none());
    }

    // -- the gateway ------------------------------------------------------------

    /// A fake bridge: answers from a script, and records what it was asked,
    /// so tests can prove refused calls never reach the bridge.
    struct FakeBridge {
        calls: StdMutex<Vec<(String, String, Value)>>,
        answer: StdMutex<Result<Value, BridgeError>>,
    }

    impl FakeBridge {
        fn new(answer: Result<Value, BridgeError>) -> Arc<Self> {
            Arc::new(FakeBridge { calls: StdMutex::new(vec![]), answer: StdMutex::new(answer) })
        }
    }

    impl BridgeCall for FakeBridge {
        fn call(&self, room: &str, tool: &str, arguments: Value) -> Pin<Box<dyn Future<Output = Result<Value, BridgeError>> + Send + '_>> {
            self.calls.lock().unwrap().push((room.to_string(), tool.to_string(), arguments));
            let answer = self.answer.lock().unwrap().clone();
            Box::pin(async move { answer })
        }
    }

    fn gateway(bridge: Arc<dyn BridgeCall>) -> McpGateway {
        McpGateway::new(Arc::new(StdMutex::new(HashMap::new())), Arc::new(Limiter::new(MCP_RATE_LIMIT_PER_MIN, StdDuration::from_secs(60))), bridge)
    }

    fn auth(gw: &McpGateway, token: &str) -> String {
        gw.register_token_hash(&mcp_token_hash(token), "room-abcdef0123456789abcdef0123456789");
        format!("Bearer {token}")
    }

    #[tokio::test]
    async fn initialize_tools_list_and_ping_answer_with_a_valid_token() {
        let gw = gateway(FakeBridge::new(Ok(serde_json::json!({}))));
        let header = auth(&gw, "good-token");
        let init = gw.handle(&serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}}), Some(&header)).await.unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(init["result"]["serverInfo"]["name"], SERVER_NAME);
        let list = gw.handle(&serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}), Some(&header)).await.unwrap();
        let names: Vec<&str> = list["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, TOOL_NAMES);
        for t in list["result"]["tools"].as_array().unwrap() {
            let d = t["description"].as_str().unwrap();
            assert!(d.contains("許可されたノート"), "{d}");
        }
        let append = list["result"]["tools"].as_array().unwrap().iter().find(|t| t["name"] == "append_note").unwrap();
        assert!(append["description"].as_str().unwrap().contains("利用者に確認"), "{}", append["description"]);
        let ping = gw.handle(&serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "ping"}), Some(&header)).await.unwrap();
        assert_eq!(ping["result"], serde_json::json!({}));
        // A notification gets no answer at all.
        assert!(gw.handle(&serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}), Some(&header)).await.is_none());
    }

    #[tokio::test]
    async fn initialize_answers_the_clients_requested_version() {
        let gw = gateway(FakeBridge::new(Ok(serde_json::json!({}))));
        let header = auth(&gw, "good-token");
        let init = gw.handle(&serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-03-26"}}), Some(&header)).await.unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    }

    #[tokio::test]
    async fn a_wrong_token_no_token_and_an_unknown_method_are_refused() {
        let gw = gateway(FakeBridge::new(Ok(serde_json::json!({}))));
        let header = auth(&gw, "good-token");
        let body = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
        let wrong = gw.handle(&body, Some("Bearer wrong-token")).await.unwrap();
        assert_eq!(wrong["error"]["code"], rpc_code::UNAUTHORIZED);
        let none = gw.handle(&body, None).await.unwrap();
        assert_eq!(none["error"]["code"], rpc_code::UNAUTHORIZED);
        assert_eq!(none["error"]["message"], "unauthorized");
        let unknown = gw.handle(&serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "resources/list"}), Some(&header)).await.unwrap();
        assert_eq!(unknown["error"]["code"], rpc_code::METHOD_NOT_FOUND);
    }

    #[tokio::test]
    async fn the_rate_limit_fails_without_reaching_the_bridge() {
        let bridge = FakeBridge::new(Ok(serde_json::json!({})));
        let gw = McpGateway::new(
            Arc::new(StdMutex::new(HashMap::new())),
            Arc::new(Limiter::new(2, StdDuration::from_secs(60))),
            bridge.clone(),
        );
        let header = auth(&gw, "good-token");
        let body = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"});
        assert!(gw.handle(&body, Some(&header)).await.unwrap().get("error").is_none());
        assert!(gw.handle(&body, Some(&header)).await.unwrap().get("error").is_none());
        let third = gw.handle(&body, Some(&header)).await.unwrap();
        assert_eq!(third["error"]["code"], rpc_code::RATE_LIMITED);
        assert_eq!(third["error"]["message"], "rate_limited");
        assert!(bridge.calls.lock().unwrap().is_empty(), "tools/list never calls the bridge");
    }

    #[tokio::test]
    async fn tools_call_forwards_to_the_bridge_and_returns_its_answer() {
        let bridge = FakeBridge::new(Ok(serde_json::json!({"write_id": "w1", "status": "queued"})));
        let gw = gateway(bridge.clone());
        let header = auth(&gw, "good-token");
        let body = serde_json::json!({"jsonrpc": "2.0", "id": 7, "method": "tools/call", "params": {"name": "append_note", "arguments": {"write_id": "w1", "note_id": "diary", "text": "hello"}}});
        let resp = gw.handle(&body, Some(&header)).await.unwrap();
        assert_eq!(resp["result"]["structuredContent"]["status"], "queued");
        assert!(resp["result"]["content"][0]["text"].as_str().unwrap().contains("queued"));
        let calls = bridge.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "room-abcdef0123456789abcdef0123456789", "the room comes from the token hash, never the URL");
        assert_eq!(calls[0].1, "append_note");
        assert_eq!(calls[0].2["text"], "hello");
    }

    #[tokio::test]
    async fn refused_calls_never_reach_the_bridge() {
        let bridge = FakeBridge::new(Ok(serde_json::json!({})));
        let gw = gateway(bridge.clone());
        let header = auth(&gw, "good-token");
        // Unknown tool, bad arguments, and a missing token: none forwarded.
        for body in [
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "delete_note", "arguments": {}}}),
            serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "append_note", "arguments": {"write_id": "w1", "note_id": "diary", "text": ""}}}),
        ] {
            let resp = gw.handle(&body, Some(&header)).await.unwrap();
            assert!(resp.get("error").is_some(), "{body}");
            assert_eq!(resp["error"]["code"], rpc_code::INVALID_PARAMS);
        }
        let unauth = serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "append_note", "arguments": {"write_id": "w1", "note_id": "diary", "text": "hi"}}});
        assert_eq!(gw.handle(&unauth, Some("Bearer wrong")).await.unwrap()["error"]["code"], rpc_code::UNAUTHORIZED);
        assert!(bridge.calls.lock().unwrap().is_empty(), "no refused call reached the bridge");
    }

    #[tokio::test]
    async fn bridge_offline_timeout_and_error_become_the_documents_failures() {
        for (answer, code, message) in [
            (Err(BridgeError::Offline), rpc_code::BRIDGE_OFFLINE, "bridge_offline"),
            (Err(BridgeError::Timeout), rpc_code::BRIDGE_TIMEOUT, "bridge_timeout"),
            (Err(BridgeError::Error { code: "not_permitted".into(), message: "the note is not permitted".into() }), rpc_code::BRIDGE_ERROR, "the note is not permitted"),
        ] {
            let bridge = FakeBridge::new(answer);
            let gw = gateway(bridge);
            let header = auth(&gw, "good-token");
            let body = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "list_permitted_notes", "arguments": {}}});
            let resp = gw.handle(&body, Some(&header)).await.unwrap();
            assert_eq!(resp["error"]["code"], code, "{message}");
            assert_eq!(resp["error"]["message"], message);
        }
        // A bridge error keeps the bridge's own code in `data`.
        let bridge = FakeBridge::new(Err(BridgeError::Error { code: "not_permitted".into(), message: "no".into() }));
        let gw = gateway(bridge);
        let header = auth(&gw, "good-token");
        let body = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "list_permitted_notes", "arguments": {}}});
        let resp = gw.handle(&body, Some(&header)).await.unwrap();
        assert_eq!(resp["error"]["data"]["code"], "not_permitted");
    }

    #[test]
    fn tools_list_says_only_permitted_notes_and_to_confirm_before_writing() {
        let tools = tools_list();
        assert_eq!(tools["tools"].as_array().unwrap().len(), 4);
        for t in tools["tools"].as_array().unwrap() {
            assert!(t["inputSchema"].is_object());
        }
    }
}
