//! The bridge side of a Muse-initiated write into a permitted note (ADR 0025,
//! `docs/spec/muse-write.md`, tables 1 and 2). The relay MCP gateway, the plugin, and the
//! Bridge App screen are **not** in this slice: this module is the bridge's validation,
//! permission check, queue, and state machine, up to the point where a write would be
//! handed to the plugin through the existing serial writing queue.
//!
//! The tables in `muse-write.md` are the source data. `table1` / `table2` below encode
//! them exactly, and the tests check every cell of both tables against the document.
//! If a table changes, change the document first, then the function, then the tests
//! (ADR 0014).
//!
//! # What is (and is not) stored
//!
//! Invariant I4: the bridge never logs or stores note text outside the in-memory queue
//! that has to deliver it. A queued write holds its text in memory only so the plugin
//! can write it; `log_line` and every error/status value carry only the tool name, the
//! result, the time, and the text *length*. Nothing in this module writes note text to
//! a log, a file, or a status value.
//!
//! Invariant I5: the queue lives only in the bridge. `BridgeStops` is a no-op on the
//! in-memory tables (the document's note h): a real restart loses the memory-only queue
//! and a later `get_write_status` answers `unknown_write`. Whether the queue is reloaded
//! from disk after a restart is still undecided (muse-write.md ❓4) and is not
//! implemented here.
//!
//! # Proposed values (❓ in muse-write.md)
//!
//! The numbers below are the spec's *proposals*, not agreed decisions. They are named
//! constants so a decision changes one line, and the comments say so.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Proposed: a write's text is at most 2000 characters (muse-write.md ❓2).
pub const MAX_TEXT_CHARS: usize = 2000;
/// Proposed: a note id is 1–128 characters (muse-write.md ❓, note-id row).
pub const NOTE_ID_MAX_CHARS: usize = 128;
/// Proposed: the relay waits 10 s for the bridge to answer (muse-write.md ❓).
pub const RELAY_WAIT_SECS: u64 = 10;
/// Proposed: at most 3 delivery attempts (muse-write.md ❓).
pub const MAX_ATTEMPTS: u32 = 3;
/// Proposed: the queue keeps a write for 7 days (muse-write.md ❓1).
pub const QUEUE_RETENTION_DAYS: u64 = 7;
/// Proposed: a finished write can be asked about for 24 h (muse-write.md ❓3).
pub const TERMINAL_RETENTION_HOURS: u64 = 24;
/// Proposed: at most 16 finished writes are kept (muse-write.md ❓3).
pub const TERMINAL_MAX: usize = 16;
/// Proposed: the plugin SDK call times out after 60 s (muse-write.md, SDK row).
pub const SDK_TIMEOUT_SECS: u64 = 60;

/// A note id, and a write id, are 1–128 characters with no control characters.
/// The exact character set is still undecided (muse-write.md ❓); this is the
/// provisional validation: printable, no whitespace, no NUL.
pub fn valid_id(id: &str) -> bool {
    let n = id.chars().count();
    (1..=NOTE_ID_MAX_CHARS).contains(&n) && id.chars().all(|c| !c.is_control() && !c.is_whitespace())
}

// ---------------------------------------------------------------------------
// Table 1: one write (bridge side)
// ---------------------------------------------------------------------------

/// muse-write.md, table 1: the state of one write.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WriteState {
    NoWrite,
    Checking,
    Queued,
    Delivering,
    Written,
    Failed,
    Cancelled,
}

impl WriteState {
    /// A terminal state: exactly one terminal outcome per write id (I1).
    pub fn is_terminal(self) -> bool {
        matches!(self, WriteState::Written | WriteState::Failed | WriteState::Cancelled)
    }
    pub fn as_str(self) -> &'static str {
        match self {
            WriteState::NoWrite => "no_write",
            WriteState::Checking => "checking",
            WriteState::Queued => "queued",
            WriteState::Delivering => "delivering",
            WriteState::Written => "written",
            WriteState::Failed => "failed",
            WriteState::Cancelled => "cancelled",
        }
    }
}

/// muse-write.md, table 1: the events that move one write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteEvent {
    MuseCall,
    MuseCallRepeats,
    Valid,
    Invalid,
    PluginReady,
    PluginLeaves,
    Written,
    WriteFails,
    Cancel,
    Expire,
    Swept,
    BridgeStops,
}

/// One cell of table 1: the state after the event, and the action that ran.
/// The action is the `Wn` id from muse-write.md; `—` means the event cannot
/// happen in that state, `×` means it happens but is ignored.
pub fn table1(state: WriteState, event: WriteEvent, attempts: u32) -> (WriteState, &'static str) {
    use WriteState::*;
    match (state, event) {
        (NoWrite, WriteEvent::MuseCall) => (Checking, "W1"),
        (NoWrite, WriteEvent::MuseCallRepeats) => (NoWrite, "—"),
        (NoWrite, WriteEvent::Valid) | (NoWrite, WriteEvent::Invalid) => (NoWrite, "—"),
        (NoWrite, WriteEvent::PluginReady) | (NoWrite, WriteEvent::PluginLeaves) => (NoWrite, "—"),
        (NoWrite, WriteEvent::Written) | (NoWrite, WriteEvent::WriteFails) => (NoWrite, "—"),
        (NoWrite, WriteEvent::Cancel) => (NoWrite, "×"),
        (NoWrite, WriteEvent::Expire) | (NoWrite, WriteEvent::Swept) => (NoWrite, "—"),
        (NoWrite, WriteEvent::BridgeStops) => (NoWrite, "×"),

        (Checking, WriteEvent::MuseCall) => (Checking, "—"),
        (Checking, WriteEvent::MuseCallRepeats) => (Checking, "W2"),
        (Checking, WriteEvent::Valid) => (Queued, "W3"),
        (Checking, WriteEvent::Invalid) => (Failed, "W4"),
        (Checking, WriteEvent::PluginReady) | (Checking, WriteEvent::PluginLeaves) => (Checking, "—"),
        (Checking, WriteEvent::Written) | (Checking, WriteEvent::WriteFails) => (Checking, "—"),
        (Checking, WriteEvent::Cancel) => (Cancelled, "W7"),
        (Checking, WriteEvent::Expire) | (Checking, WriteEvent::Swept) => (Checking, "—"),
        (Checking, WriteEvent::BridgeStops) => (Checking, "×"),

        (Queued, WriteEvent::MuseCall) => (Queued, "—"),
        (Queued, WriteEvent::MuseCallRepeats) => (Queued, "W2"),
        (Queued, WriteEvent::Valid) | (Queued, WriteEvent::Invalid) => (Queued, "—"),
        (Queued, WriteEvent::PluginReady) => (Delivering, "W5"),
        (Queued, WriteEvent::PluginLeaves) => (Queued, "×"),
        (Queued, WriteEvent::Written) | (Queued, WriteEvent::WriteFails) => (Queued, "—"),
        (Queued, WriteEvent::Cancel) => (Cancelled, "W7"),
        (Queued, WriteEvent::Expire) => (Failed, "W8"),
        (Queued, WriteEvent::Swept) => (Queued, "—"),
        (Queued, WriteEvent::BridgeStops) => (Queued, "×"),

        (Delivering, WriteEvent::MuseCall) => (Delivering, "—"),
        (Delivering, WriteEvent::MuseCallRepeats) => (Delivering, "W2"),
        (Delivering, WriteEvent::Valid) | (Delivering, WriteEvent::Invalid) => (Delivering, "—"),
        (Delivering, WriteEvent::PluginReady) => (Delivering, "—"),
        (Delivering, WriteEvent::PluginLeaves) => (Queued, "W6"),
        (Delivering, WriteEvent::Written) => (Written, "W9"),
        (Delivering, WriteEvent::WriteFails) => {
            if attempts < MAX_ATTEMPTS {
                (Queued, "W10")
            } else {
                (Failed, "W11")
            }
        }
        (Delivering, WriteEvent::Cancel) => (Cancelled, "W7"),
        (Delivering, WriteEvent::Expire) | (Delivering, WriteEvent::Swept) => (Delivering, "—"),
        (Delivering, WriteEvent::BridgeStops) => (Delivering, "×"),

        (Written, WriteEvent::MuseCall) => (Written, "—"),
        (Written, WriteEvent::MuseCallRepeats) => (Written, "W2"),
        (Written, WriteEvent::Valid) | (Written, WriteEvent::Invalid) => (Written, "—"),
        (Written, WriteEvent::PluginReady) | (Written, WriteEvent::PluginLeaves) => (Written, "—"),
        (Written, WriteEvent::Written) | (Written, WriteEvent::WriteFails) => (Written, "×"),
        (Written, WriteEvent::Cancel) => (Written, "×"),
        (Written, WriteEvent::Expire) => (Written, "×"),
        (Written, WriteEvent::Swept) => (NoWrite, "W12"),
        (Written, WriteEvent::BridgeStops) => (Written, "×"),

        (Failed, WriteEvent::MuseCall) => (Failed, "—"),
        (Failed, WriteEvent::MuseCallRepeats) => (Failed, "W2"),
        (Failed, WriteEvent::Valid) | (Failed, WriteEvent::Invalid) => (Failed, "—"),
        (Failed, WriteEvent::PluginReady) | (Failed, WriteEvent::PluginLeaves) => (Failed, "—"),
        (Failed, WriteEvent::Written) | (Failed, WriteEvent::WriteFails) => (Failed, "×"),
        (Failed, WriteEvent::Cancel) => (Failed, "×"),
        (Failed, WriteEvent::Expire) => (Failed, "×"),
        (Failed, WriteEvent::Swept) => (NoWrite, "W12"),
        (Failed, WriteEvent::BridgeStops) => (Failed, "×"),

        (Cancelled, WriteEvent::MuseCall) => (Cancelled, "—"),
        (Cancelled, WriteEvent::MuseCallRepeats) => (Cancelled, "W2"),
        (Cancelled, WriteEvent::Valid) | (Cancelled, WriteEvent::Invalid) => (Cancelled, "—"),
        (Cancelled, WriteEvent::PluginReady) | (Cancelled, WriteEvent::PluginLeaves) => (Cancelled, "—"),
        (Cancelled, WriteEvent::Written) | (Cancelled, WriteEvent::WriteFails) => (Cancelled, "×"),
        (Cancelled, WriteEvent::Cancel) => (Cancelled, "×"),
        (Cancelled, WriteEvent::Expire) => (Cancelled, "×"),
        (Cancelled, WriteEvent::Swept) => (NoWrite, "W12"),
        (Cancelled, WriteEvent::BridgeStops) => (Cancelled, "×"),
    }
}

// ---------------------------------------------------------------------------
// Table 2: permission, per note
// ---------------------------------------------------------------------------

/// muse-write.md, table 2: the permission state of one note. Default off.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PermissionState {
    Off,
    On,
    Suspended,
}

impl PermissionState {
    pub fn as_str(self) -> &'static str {
        match self {
            PermissionState::Off => "off",
            PermissionState::On => "on",
            PermissionState::Suspended => "suspended",
        }
    }
}

/// muse-write.md, table 2: the events that move one note's permission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionEvent {
    Grant,
    Revoke,
    KillOn,
    KillOff,
    TokenRotated,
    NoteDeleted,
    WriteArrives,
    BridgeStops,
}

/// One cell of table 2: the state after the event, and the action (`Pn` from
/// muse-write.md; `—` cannot happen, `×` ignored). `pending_grant` is the
/// grant recorded while suspended (P1): `KillOff` (P6) restores `On` only when
/// a grant was recorded.
pub fn table2(state: PermissionState, event: PermissionEvent, pending_grant: bool) -> (PermissionState, &'static str) {
    use PermissionEvent::*;
    use PermissionState::*;
    match (state, event) {
        (Off, Grant) => (On, "P1"),
        (Off, Revoke) => (Off, "×"),
        (Off, KillOn) => (Suspended, "P2"),
        (Off, KillOff) => (Off, "×"),
        (Off, TokenRotated) => (Off, "×"),
        (Off, NoteDeleted) => (Off, "P3"),
        (Off, WriteArrives) => (Off, "P4"),
        (Off, PermissionEvent::BridgeStops) => (Off, "×"),

        (On, Grant) => (On, "×"),
        (On, Revoke) => (Off, "P1"),
        (On, KillOn) => (Suspended, "P2"),
        (On, KillOff) => (On, "×"),
        (On, TokenRotated) => (Off, "P5"),
        (On, NoteDeleted) => (Off, "P3"),
        (On, WriteArrives) => (On, "P4"),
        (On, PermissionEvent::BridgeStops) => (On, "×"),

        (Suspended, Grant) => (Suspended, "P1"),
        (Suspended, Revoke) => (Off, "P1"),
        (Suspended, KillOn) => (Suspended, "×"),
        (Suspended, KillOff) => (if pending_grant { On } else { Off }, "P6"),
        (Suspended, TokenRotated) => (Off, "P5"),
        (Suspended, NoteDeleted) => (Off, "P3"),
        (Suspended, WriteArrives) => (Suspended, "P4"),
        (Suspended, PermissionEvent::BridgeStops) => (Suspended, "×"),
    }
}

/// The permission of one note: its state, and whether a grant was recorded
/// while it was suspended (P1/P6).
#[derive(Debug, Clone, Copy)]
struct Permission {
    state: PermissionState,
    pending_grant: bool,
}

impl Default for Permission {
    fn default() -> Self {
        Permission { state: PermissionState::Off, pending_grant: false }
    }
}

/// The per-note permission table (table 2). In-memory in this skeleton; the
/// document says the list is persisted (0600) and reloaded on restart — that
/// persistence is not implemented here (see the module docs).
#[derive(Debug, Default)]
pub struct PermissionTable {
    notes: HashMap<String, Permission>,
    /// The Bridge App kill switch ("stop writes from Muse", P2/P6): while on,
    /// every known note is Suspended, and a grant that arrives meanwhile is
    /// recorded only, so the note stays Suspended until the switch goes off.
    kill_switch: bool,
}

impl PermissionTable {
    pub fn new() -> Self {
        PermissionTable::default()
    }

    /// Whether the Bridge App kill switch is on.
    pub fn is_kill_on(&self) -> bool {
        self.kill_switch
    }

    /// P2 for every known note: the Bridge App kill switch on.
    pub fn kill_on_all(&mut self) {
        self.kill_switch = true;
        let ids: Vec<String> = self.notes.keys().cloned().collect();
        for id in ids {
            self.kill_on(&id);
        }
    }

    /// P6 for every known note: the Bridge App kill switch off again.
    pub fn kill_off_all(&mut self) {
        self.kill_switch = false;
        let ids: Vec<String> = self.notes.keys().cloned().collect();
        for id in ids {
            self.kill_off(&id);
        }
    }

    /// P5 for every known note: the MCP token was rotated, so permission must
    /// be granted again.
    pub fn token_rotated_all(&mut self) {
        let ids: Vec<String> = self.notes.keys().cloned().collect();
        for id in ids {
            self.token_rotated(&id);
        }
    }

    /// Every note the bridge knows about, with its permission state, sorted by
    /// note id. What the Bridge App's permitted-note list shows (display
    /// only — MCP cannot change permission, ADR 0022 T3).
    pub fn all_notes(&self) -> Vec<(String, PermissionState)> {
        let mut out: Vec<(String, PermissionState)> = self.notes.iter().map(|(id, p)| (id.clone(), p.state)).collect();
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    pub fn state(&self, note_id: &str) -> PermissionState {
        self.notes.get(note_id).map_or(PermissionState::Off, |p| p.state)
    }

    /// P4: a write may only proceed when the note is `On`. Off and Suspended
    /// both refuse (I2).
    pub fn allows_write(&self, note_id: &str) -> bool {
        self.state(note_id) == PermissionState::On
    }

    /// The notes a `list_permitted_notes` call may show: `On` only. A suspended
    /// note is not listed while the kill switch is on.
    pub fn permitted_notes(&self) -> Vec<String> {
        let mut out: Vec<String> = self.notes.iter().filter(|(_, p)| p.state == PermissionState::On).map(|(id, _)| id.clone()).collect();
        out.sort();
        out
    }

    fn apply(&mut self, note_id: &str, event: PermissionEvent) -> (PermissionState, &'static str) {
        let mut p = self.notes.get(note_id).copied().unwrap_or_default();
        let (next, action) = table2(p.state, event, p.pending_grant);
        // P1 while suspended records the grant; a revoke clears it.
        match (p.state, event) {
            (PermissionState::Suspended, PermissionEvent::Grant) => p.pending_grant = true,
            (_, PermissionEvent::Revoke) | (_, PermissionEvent::TokenRotated) | (_, PermissionEvent::NoteDeleted) => p.pending_grant = false,
            (PermissionState::Suspended, PermissionEvent::KillOff) => p.pending_grant = false,
            _ => {}
        }
        // A grant recorded before the suspension (the note was On when killed) also
        // counts for P6: it was permitted, so KillOff restores it.
        if event == PermissionEvent::KillOn && p.state == PermissionState::On {
            p.pending_grant = true;
        }
        // The Bridge App kill switch (P2/P6): a grant that would turn a note
        // On while the switch is on stays Suspended, with the grant recorded,
        // so KillOff can restore it (P1).
        let mut next = next;
        if self.kill_switch && next == PermissionState::On {
            next = PermissionState::Suspended;
            p.pending_grant = true;
        }
        p.state = next;
        self.notes.insert(note_id.to_string(), p);
        (next, action)
    }

    pub fn grant(&mut self, note_id: &str) -> PermissionState {
        self.apply(note_id, PermissionEvent::Grant).0
    }
    pub fn revoke(&mut self, note_id: &str) -> PermissionState {
        self.apply(note_id, PermissionEvent::Revoke).0
    }
    /// P2: the Bridge App kill switch ("stop writes from Muse").
    pub fn kill_on(&mut self, note_id: &str) -> PermissionState {
        self.apply(note_id, PermissionEvent::KillOn).0
    }
    /// P6: the kill switch off again.
    pub fn kill_off(&mut self, note_id: &str) -> PermissionState {
        self.apply(note_id, PermissionEvent::KillOff).0
    }
    /// P5: the MCP token was rotated; permission must be granted again.
    pub fn token_rotated(&mut self, note_id: &str) -> PermissionState {
        self.apply(note_id, PermissionEvent::TokenRotated).0
    }
    /// P3: the note was deleted on the device.
    pub fn note_deleted(&mut self, note_id: &str) -> PermissionState {
        self.apply(note_id, PermissionEvent::NoteDeleted).0
    }
}

// ---------------------------------------------------------------------------
// The write registry (table 1, held per write id)
// ---------------------------------------------------------------------------

/// Why a write failed. Only the reason code travels; never the note text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteFailure {
    NotPermitted,
    BadRequest,
    NoteNotFound,
    Expired,
    WriteFailed(String),
}

impl WriteFailure {
    pub fn as_str(&self) -> &'static str {
        match self {
            WriteFailure::NotPermitted => "not_permitted",
            WriteFailure::BadRequest => "bad_request",
            WriteFailure::NoteNotFound => "note_not_found",
            WriteFailure::Expired => "expired",
            WriteFailure::WriteFailed(_) => "write_failed",
        }
    }
}

/// One write, held in the bridge's in-memory queue. `text` is held only in
/// memory so the plugin can write it (I4); it is never logged or returned in
/// a status value.
#[derive(Debug)]
struct WriteRecord {
    note_id: String,
    text: String,
    state: WriteState,
    attempts: u32,
    reason: Option<WriteFailure>,
    queued_at: Instant,
    terminal_since: Option<Instant>,
}

/// What `append_note` / a duplicate call returns: the write's state, never
/// its text (W2/W3/W4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteStatus {
    pub write_id: String,
    pub state: WriteState,
    pub reason: Option<WriteFailure>,
}

impl WriteStatus {
    pub fn state_str(&self) -> &'static str {
        self.state.as_str()
    }
}

/// The frame the bridge would hand to the plugin (`museWrite` in
/// muse-write.md). Skeleton only: the plugin delivery itself is not
/// implemented in this slice; the frame is what the serial writing queue
/// would carry.
#[derive(Debug, Clone, PartialEq)]
pub struct DeliveryFrame {
    pub write_id: String,
    pub note_id: String,
    pub text: String,
}

/// The bridge's history for one note: the only thing `read_note` can return
/// in this skeleton. Full-note reading needs a plugin SDK call that is still
/// unverified (ADR 0025), so `full_text_available` is always false here.
pub trait NoteHistory: Send + Sync {
    /// The note's earlier turns, oldest first, bounded by `max_chars`.
    /// Returns `(question, answer)` pairs.
    fn recent(&self, note_id: &str, max_chars: i64) -> Vec<(String, String)>;
}

/// The bridge's on-disk history (`history::Store`) as a `NoteHistory`, so the
/// app can share one store between the lasso ask flow and the Muse-write
/// service. A damaged transcript line is skipped by the store itself.
impl NoteHistory for crate::history::Store {
    fn recent(&self, note_id: &str, max_chars: i64) -> Vec<(String, String)> {
        self.recent(note_id, max_chars).unwrap_or_default().into_iter().map(|t| (t.q, t.a)).collect()
    }
}

/// What `read_note` returns: bridge history only.
#[derive(Debug, Clone)]
pub struct ReadNote {
    /// The note's earlier conversation, as plain text.
    pub text: String,
    /// False in this skeleton: full-note reading is unverified (ADR 0025).
    pub full_text_available: bool,
}

/// The bridge side of the four MCP tools (muse-write.md, "道具"): validation
/// and queueing only. The relay and the plugin are outside this module.
pub struct MuseWriteService {
    writes: HashMap<String, WriteRecord>,
    /// Per-note FIFO queue of write ids (I3): later writes never overtake
    /// earlier ones for the same note.
    queues: HashMap<String, VecDeque<String>>,
    /// Terminal writes, oldest first, for the 16-item sweep (W12).
    terminal_order: VecDeque<String>,
    permissions: PermissionTable,
    history: Arc<dyn NoteHistory>,
}

impl MuseWriteService {
    pub fn new(history: Arc<dyn NoteHistory>) -> Self {
        MuseWriteService { writes: HashMap::new(), queues: HashMap::new(), terminal_order: VecDeque::new(), permissions: PermissionTable::new(), history }
    }

    pub fn permissions(&mut self) -> &mut PermissionTable {
        &mut self.permissions
    }

    fn status_of(&self, write_id: &str) -> Option<WriteStatus> {
        self.writes.get(write_id).map(|r| WriteStatus { write_id: write_id.to_string(), state: r.state, reason: r.reason.clone() })
    }

    /// `get_write_status`: the state of a write id, or `None` when it is
    /// unknown (never existed, or already swept). A real restart answers
    /// `unknown_write` for a lost queue (muse-write.md note h).
    pub fn get_write_status(&self, write_id: &str) -> Option<WriteStatus> {
        self.status_of(write_id)
    }

    /// Applies one table-1 event to a write, running the action the cell names.
    /// Returns the write's state afterwards (or `None` for an unknown id,
    /// except `MuseCall`, which creates the record — use `append_note` for that).
    pub fn event(&mut self, write_id: &str, event: WriteEvent) -> Option<WriteStatus> {
        let (state, attempts) = {
            let r = self.writes.get(write_id)?;
            (r.state, r.attempts)
        };
        let (next, action) = table1(state, event, attempts);
        // W10/W11 are decided by the table from `attempts`; W5 increments it.
        if action == "W5" {
            if let Some(r) = self.writes.get_mut(write_id) {
                r.attempts += 1;
            }
        }
        if action == "W12" {
            self.writes.remove(write_id);
            self.terminal_order.retain(|id| id != write_id);
            return None;
        }
        if let Some(r) = self.writes.get_mut(write_id) {
            r.state = next;
            if next.is_terminal() {
                r.terminal_since = Some(Instant::now());
                if !self.terminal_order.contains(&write_id.to_string()) {
                    self.terminal_order.push_back(write_id.to_string());
                }
            }
        }
        // A finished write leaves its note's FIFO queue, so the next write
        // can start (I3); a cancelled or expired write leaves it too.
        if next.is_terminal() {
            self.remove_from_queue(write_id);
        }
        // W6/W7/W10: a write leaving Delivering, or cancelled, leaves the queue
        // head handling to the per-note queue (see `plugin_ready` / `cancel`).
        if matches!(event, WriteEvent::Cancel) && next == WriteState::Cancelled {
            self.remove_from_queue(write_id);
        }
        if next == WriteState::Failed && event == WriteEvent::Expire {
            self.remove_from_queue(write_id);
        }
        self.status_of(write_id)
    }

    fn remove_from_queue(&mut self, write_id: &str) {
        let Some(note_id) = self.writes.get(write_id).map(|r| r.note_id.clone()) else { return };
        if let Some(q) = self.queues.get_mut(&note_id) {
            q.retain(|id| id != write_id);
        }
    }

    /// `append_note` (W1–W4): validates, then queues. A duplicate id returns
    /// the existing write's status and touches nothing (W2, I1/I6).
    pub fn append_note(&mut self, write_id: &str, note_id: &str, text: &str) -> WriteStatus {
        if self.writes.contains_key(write_id) {
            // W2: duplicate.
            let _ = self.event(write_id, WriteEvent::MuseCallRepeats);
            return self.status_of(write_id).expect("duplicate exists");
        }
        if !valid_id(write_id) || !valid_id(note_id) {
            return WriteStatus { write_id: write_id.to_string(), state: WriteState::Failed, reason: Some(WriteFailure::BadRequest) };
        }
        let text_chars = text.chars().count();
        if text.is_empty() || text_chars > MAX_TEXT_CHARS {
            return WriteStatus { write_id: write_id.to_string(), state: WriteState::Failed, reason: Some(WriteFailure::BadRequest) };
        }
        // W1: create and start checking.
        let (next, action) = table1(WriteState::NoWrite, WriteEvent::MuseCall, 0);
        debug_assert_eq!((next, action), (WriteState::Checking, "W1"));
        self.writes.insert(
            write_id.to_string(),
            WriteRecord { note_id: note_id.to_string(), text: text.to_string(), state: WriteState::Checking, attempts: 0, reason: None, queued_at: Instant::now(), terminal_since: None },
        );
        // P4 + W3/W4: permission, then queue or fail.
        if !self.permissions.allows_write(note_id) {
            let (next, action) = table1(WriteState::Checking, WriteEvent::Invalid, 0);
            debug_assert_eq!((next, action), (WriteState::Failed, "W4"));
            let r = self.writes.get_mut(write_id).expect("just created");
            r.state = next;
            r.reason = Some(WriteFailure::NotPermitted);
            r.terminal_since = Some(Instant::now());
            self.terminal_order.push_back(write_id.to_string());
            return self.status_of(write_id).expect("just created");
        }
        let (next, action) = table1(WriteState::Checking, WriteEvent::Valid, 0);
        debug_assert_eq!((next, action), (WriteState::Queued, "W3"));
        let r = self.writes.get_mut(write_id).expect("just created");
        r.state = next;
        self.queues.entry(note_id.to_string()).or_default().push_back(write_id.to_string());
        self.status_of(write_id).expect("just created")
    }

    /// `list_permitted_notes`: the `On` notes only (P4).
    pub fn list_permitted_notes(&self) -> Vec<String> {
        self.permissions.permitted_notes()
    }

    /// The notes the Bridge App shows: every note the bridge knows about,
    /// with its permission state (display only — MCP cannot change
    /// permission, ADR 0022 T3).
    pub fn permission_list(&self) -> Vec<(String, PermissionState)> {
        self.permissions.all_notes()
    }

    /// Whether the Bridge App kill switch is on (P2).
    pub fn kill_switch(&self) -> bool {
        self.permissions.is_kill_on()
    }

    /// `read_note`: bridge history only. Full-note reading needs a plugin SDK
    /// call that is still unverified (ADR 0025), so this never claims to
    /// return the note's full text.
    pub fn read_note(&self, note_id: &str, max_chars: i64) -> Result<ReadNote, WriteFailure> {
        if !valid_id(note_id) {
            return Err(WriteFailure::BadRequest);
        }
        if !self.permissions.allows_write(note_id) {
            return Err(WriteFailure::NotPermitted);
        }
        let turns = self.history.recent(note_id, max_chars);
        let mut text = String::new();
        for (q, a) in turns {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&q);
            if !a.is_empty() {
                text.push('\n');
                text.push_str(&a);
            }
        }
        Ok(ReadNote { text, full_text_available: false })
    }

    /// The head of a note's FIFO queue (I3): the only write that may start
    /// delivery for that note.
    pub fn next_queued(&self, note_id: &str) -> Option<String> {
        self.queues.get(note_id)?.front().cloned()
    }

    /// W5: the plugin is ready for this note; start delivery of the head
    /// write. Returns the `museWrite` frame the serial writing queue would
    /// carry. Returns `None` when nothing is queued, the head is not queued,
    /// or the note is not permitted any more.
    pub fn plugin_ready(&mut self, note_id: &str) -> Option<DeliveryFrame> {
        if !self.permissions.allows_write(note_id) {
            return None;
        }
        let write_id = self.next_queued(note_id)?;
        let (state, _) = {
            let r = self.writes.get(&write_id)?;
            (r.state, r.attempts)
        };
        if state != WriteState::Queued {
            return None;
        }
        let status = self.event(&write_id, WriteEvent::PluginReady)?;
        if status.state != WriteState::Delivering {
            return None;
        }
        let r = self.writes.get(&write_id)?;
        Some(DeliveryFrame { write_id: write_id.clone(), note_id: note_id.to_string(), text: r.text.clone() })
    }

    /// W9/W10/W11: the plugin answered a delivery.
    pub fn plugin_ack(&mut self, write_id: &str, ok: bool, reason: &str) -> Option<WriteStatus> {
        if ok {
            return self.event(write_id, WriteEvent::Written);
        }
        let status = self.event(write_id, WriteEvent::WriteFails);
        if let Some(s) = &status {
            if s.state == WriteState::Failed {
                if let Some(r) = self.writes.get_mut(write_id) {
                    r.reason = Some(WriteFailure::WriteFailed(reason.to_string()));
                }
                return self.status_of(write_id);
            }
        }
        status
    }

    /// W6: the plugin left while delivering; the write goes back to the queue.
    /// Written strokes are not rolled back (muse-write.md W6).
    pub fn plugin_leaves(&mut self, write_id: &str) -> Option<WriteStatus> {
        self.event(write_id, WriteEvent::PluginLeaves)
    }

    /// W7: cancel a write. A queued write leaves the queue; a delivering one
    /// would get a `museWriteCancel` frame in the real bridge — here the state
    /// change is the skeleton, and written strokes are kept (W7).
    pub fn cancel(&mut self, write_id: &str) -> Option<WriteStatus> {
        self.event(write_id, WriteEvent::Cancel)
    }

    /// W8: queued writes older than `older_than` fail as `expired`.
    /// The caller passes the retention (7 days in the spec, ❓1); tests pass
    /// `Duration::ZERO` to expire everything.
    pub fn expire_queued(&mut self, older_than: Duration) -> Vec<String> {
        let now = Instant::now();
        let expired: Vec<String> = self
            .writes
            .iter()
            .filter(|(_, r)| r.state == WriteState::Queued && now.duration_since(r.queued_at) >= older_than)
            .map(|(id, _)| id.clone())
            .collect();
        for id in &expired {
            let _ = self.event(id, WriteEvent::Expire);
            if let Some(r) = self.writes.get_mut(id) {
                r.reason = Some(WriteFailure::Expired);
            }
        }
        expired
    }

    /// W12: forget terminal writes older than `max_age`, and any beyond
    /// `max_count` (oldest first). The spec proposes 24 h / 16 items (❓3).
    pub fn sweep_terminal(&mut self, max_age: Duration, max_count: usize) {
        let now = Instant::now();
        let mut forget: Vec<String> = Vec::new();
        for id in &self.terminal_order {
            let Some(r) = self.writes.get(id) else { continue };
            if r.state.is_terminal() && r.terminal_since.map_or(false, |t| now.duration_since(t) >= max_age) {
                forget.push(id.clone());
            }
        }
        // Beyond the count: oldest terminal writes first.
        let terminal: Vec<String> = self.terminal_order.iter().filter(|id| self.writes.get(*id).map_or(false, |r| r.state.is_terminal())).cloned().collect();
        if terminal.len() > max_count {
            for id in terminal.iter().take(terminal.len() - max_count) {
                if !forget.contains(id) {
                    forget.push(id.clone());
                }
            }
        }
        for id in forget {
            let _ = self.event(&id, WriteEvent::Swept);
        }
    }

    /// P3: the note was deleted on the device. Permission goes Off, and
    /// queued writes for that note fail as `note_not_found`.
    pub fn note_deleted(&mut self, note_id: &str) {
        self.permissions.note_deleted(note_id);
        let queued: Vec<String> = self.queues.get(note_id).map(|q| q.iter().cloned().collect()).unwrap_or_default();
        for id in queued {
            let _ = self.event(&id, WriteEvent::Cancel);
            // Cancel is the wrong terminal for a deleted note: the spec fails
            // them, so move the record to Failed directly.
            if let Some(r) = self.writes.get_mut(&id) {
                if r.state == WriteState::Cancelled {
                    r.state = WriteState::Failed;
                    r.reason = Some(WriteFailure::NoteNotFound);
                    r.terminal_since = Some(Instant::now());
                    if !self.terminal_order.contains(&id) {
                        self.terminal_order.push_back(id.clone());
                    }
                }
            }
        }
        self.queues.remove(note_id);
    }

    /// The queue retention, in one place, for callers that pass the spec's
    /// proposed value.
    pub fn queue_retention() -> Duration {
        Duration::from_secs(QUEUE_RETENTION_DAYS * 24 * 3600)
    }
    /// The terminal retention, in one place, for callers that pass the spec's
    /// proposed value.
    pub fn terminal_retention() -> Duration {
        Duration::from_secs(TERMINAL_RETENTION_HOURS * 3600)
    }
}

/// One log line for a Muse-write tool call. Metadata only (I4): the tool
/// name, the result, and the text *length* — never the note text.
pub fn log_line(tool: &str, result: &str, text_len: usize) -> String {
    format!("muse-write tool={tool} result={result} text_len={text_len}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    // -- table 1: every cell, against muse-write.md -------------------------

    const ALL_WRITE_STATES: [WriteState; 7] =
        [WriteState::NoWrite, WriteState::Checking, WriteState::Queued, WriteState::Delivering, WriteState::Written, WriteState::Failed, WriteState::Cancelled];
    const ALL_WRITE_EVENTS: [WriteEvent; 12] = [
        WriteEvent::MuseCall,
        WriteEvent::MuseCallRepeats,
        WriteEvent::Valid,
        WriteEvent::Invalid,
        WriteEvent::PluginReady,
        WriteEvent::PluginLeaves,
        WriteEvent::Written,
        WriteEvent::WriteFails,
        WriteEvent::Cancel,
        WriteEvent::Expire,
        WriteEvent::Swept,
        WriteEvent::BridgeStops,
    ];

    /// The document's table 1, written out as (state, event) -> (state, action),
    /// with `attempts = 1` (so WriteFails retries, W10) — the shape the code
    /// must match, cell for cell.
    fn expected_table1(state: WriteState, event: WriteEvent) -> (WriteState, &'static str) {
        use WriteState::*;
        match (state, event) {
            (NoWrite, WriteEvent::MuseCall) => (Checking, "W1"),
            (NoWrite, WriteEvent::MuseCallRepeats) => (NoWrite, "—"),
            (NoWrite, WriteEvent::Valid) | (NoWrite, WriteEvent::Invalid) => (NoWrite, "—"),
            (NoWrite, WriteEvent::PluginReady) | (NoWrite, WriteEvent::PluginLeaves) => (NoWrite, "—"),
            (NoWrite, WriteEvent::Written) | (NoWrite, WriteEvent::WriteFails) => (NoWrite, "—"),
            (NoWrite, WriteEvent::Cancel) => (NoWrite, "×"),
            (NoWrite, WriteEvent::Expire) | (NoWrite, WriteEvent::Swept) => (NoWrite, "—"),
            (NoWrite, WriteEvent::BridgeStops) => (NoWrite, "×"),
            (Checking, WriteEvent::MuseCall) => (Checking, "—"),
            (Checking, WriteEvent::MuseCallRepeats) => (Checking, "W2"),
            (Checking, WriteEvent::Valid) => (Queued, "W3"),
            (Checking, WriteEvent::Invalid) => (Failed, "W4"),
            (Checking, WriteEvent::PluginReady) | (Checking, WriteEvent::PluginLeaves) => (Checking, "—"),
            (Checking, WriteEvent::Written) | (Checking, WriteEvent::WriteFails) => (Checking, "—"),
            (Checking, WriteEvent::Cancel) => (Cancelled, "W7"),
            (Checking, WriteEvent::Expire) | (Checking, WriteEvent::Swept) => (Checking, "—"),
            (Checking, WriteEvent::BridgeStops) => (Checking, "×"),
            (Queued, WriteEvent::MuseCall) => (Queued, "—"),
            (Queued, WriteEvent::MuseCallRepeats) => (Queued, "W2"),
            (Queued, WriteEvent::Valid) | (Queued, WriteEvent::Invalid) => (Queued, "—"),
            (Queued, WriteEvent::PluginReady) => (Delivering, "W5"),
            (Queued, WriteEvent::PluginLeaves) => (Queued, "×"),
            (Queued, WriteEvent::Written) | (Queued, WriteEvent::WriteFails) => (Queued, "—"),
            (Queued, WriteEvent::Cancel) => (Cancelled, "W7"),
            (Queued, WriteEvent::Expire) => (Failed, "W8"),
            (Queued, WriteEvent::Swept) => (Queued, "—"),
            (Queued, WriteEvent::BridgeStops) => (Queued, "×"),
            (Delivering, WriteEvent::MuseCall) => (Delivering, "—"),
            (Delivering, WriteEvent::MuseCallRepeats) => (Delivering, "W2"),
            (Delivering, WriteEvent::Valid) | (Delivering, WriteEvent::Invalid) => (Delivering, "—"),
            (Delivering, WriteEvent::PluginReady) => (Delivering, "—"),
            (Delivering, WriteEvent::PluginLeaves) => (Queued, "W6"),
            (Delivering, WriteEvent::Written) => (Written, "W9"),
            (Delivering, WriteEvent::WriteFails) => (Queued, "W10"),
            (Delivering, WriteEvent::Cancel) => (Cancelled, "W7"),
            (Delivering, WriteEvent::Expire) | (Delivering, WriteEvent::Swept) => (Delivering, "—"),
            (Delivering, WriteEvent::BridgeStops) => (Delivering, "×"),
            (Written, WriteEvent::MuseCall) => (Written, "—"),
            (Written, WriteEvent::MuseCallRepeats) => (Written, "W2"),
            (Written, WriteEvent::Valid) | (Written, WriteEvent::Invalid) => (Written, "—"),
            (Written, WriteEvent::PluginReady) | (Written, WriteEvent::PluginLeaves) => (Written, "—"),
            (Written, WriteEvent::Written) | (Written, WriteEvent::WriteFails) => (Written, "×"),
            (Written, WriteEvent::Cancel) => (Written, "×"),
            (Written, WriteEvent::Expire) => (Written, "×"),
            (Written, WriteEvent::Swept) => (NoWrite, "W12"),
            (Written, WriteEvent::BridgeStops) => (Written, "×"),
            (Failed, WriteEvent::MuseCall) => (Failed, "—"),
            (Failed, WriteEvent::MuseCallRepeats) => (Failed, "W2"),
            (Failed, WriteEvent::Valid) | (Failed, WriteEvent::Invalid) => (Failed, "—"),
            (Failed, WriteEvent::PluginReady) | (Failed, WriteEvent::PluginLeaves) => (Failed, "—"),
            (Failed, WriteEvent::Written) | (Failed, WriteEvent::WriteFails) => (Failed, "×"),
            (Failed, WriteEvent::Cancel) => (Failed, "×"),
            (Failed, WriteEvent::Expire) => (Failed, "×"),
            (Failed, WriteEvent::Swept) => (NoWrite, "W12"),
            (Failed, WriteEvent::BridgeStops) => (Failed, "×"),
            (Cancelled, WriteEvent::MuseCall) => (Cancelled, "—"),
            (Cancelled, WriteEvent::MuseCallRepeats) => (Cancelled, "W2"),
            (Cancelled, WriteEvent::Valid) | (Cancelled, WriteEvent::Invalid) => (Cancelled, "—"),
            (Cancelled, WriteEvent::PluginReady) | (Cancelled, WriteEvent::PluginLeaves) => (Cancelled, "—"),
            (Cancelled, WriteEvent::Written) | (Cancelled, WriteEvent::WriteFails) => (Cancelled, "×"),
            (Cancelled, WriteEvent::Cancel) => (Cancelled, "×"),
            (Cancelled, WriteEvent::Expire) => (Cancelled, "×"),
            (Cancelled, WriteEvent::Swept) => (NoWrite, "W12"),
            (Cancelled, WriteEvent::BridgeStops) => (Cancelled, "×"),
        }
    }

    #[test]
    fn table1_matches_the_document_in_every_cell() {
        for state in ALL_WRITE_STATES {
            for event in ALL_WRITE_EVENTS {
                let got = table1(state, event, 1);
                let want = expected_table1(state, event);
                assert_eq!(got, want, "table1 {state:?} + {event:?}");
            }
        }
    }

    #[test]
    fn table1_write_fails_retries_until_the_attempts_run_out() {
        assert_eq!(table1(WriteState::Delivering, WriteEvent::WriteFails, 1), (WriteState::Queued, "W10"));
        assert_eq!(table1(WriteState::Delivering, WriteEvent::WriteFails, 2), (WriteState::Queued, "W10"));
        assert_eq!(table1(WriteState::Delivering, WriteEvent::WriteFails, MAX_ATTEMPTS), (WriteState::Failed, "W11"));
    }

    // -- table 2 ------------------------------------------------------------

    const ALL_PERM_STATES: [PermissionState; 3] = [PermissionState::Off, PermissionState::On, PermissionState::Suspended];
    const ALL_PERM_EVENTS: [PermissionEvent; 8] = [
        PermissionEvent::Grant,
        PermissionEvent::Revoke,
        PermissionEvent::KillOn,
        PermissionEvent::KillOff,
        PermissionEvent::TokenRotated,
        PermissionEvent::NoteDeleted,
        PermissionEvent::WriteArrives,
        PermissionEvent::BridgeStops,
    ];

    fn expected_table2(state: PermissionState, event: PermissionEvent, pending: bool) -> (PermissionState, &'static str) {
        use PermissionEvent::*;
        use PermissionState::*;
        match (state, event) {
            (Off, Grant) => (On, "P1"),
            (Off, Revoke) => (Off, "×"),
            (Off, KillOn) => (Suspended, "P2"),
            (Off, KillOff) => (Off, "×"),
            (Off, TokenRotated) => (Off, "×"),
            (Off, NoteDeleted) => (Off, "P3"),
            (Off, WriteArrives) => (Off, "P4"),
            (Off, PermissionEvent::BridgeStops) => (Off, "×"),
            (On, Grant) => (On, "×"),
            (On, Revoke) => (Off, "P1"),
            (On, KillOn) => (Suspended, "P2"),
            (On, KillOff) => (On, "×"),
            (On, TokenRotated) => (Off, "P5"),
            (On, NoteDeleted) => (Off, "P3"),
            (On, WriteArrives) => (On, "P4"),
            (On, PermissionEvent::BridgeStops) => (On, "×"),
            (Suspended, Grant) => (Suspended, "P1"),
            (Suspended, Revoke) => (Off, "P1"),
            (Suspended, KillOn) => (Suspended, "×"),
            (Suspended, KillOff) => (if pending { On } else { Off }, "P6"),
            (Suspended, TokenRotated) => (Off, "P5"),
            (Suspended, NoteDeleted) => (Off, "P3"),
            (Suspended, WriteArrives) => (Suspended, "P4"),
            (Suspended, PermissionEvent::BridgeStops) => (Suspended, "×"),
        }
    }

    #[test]
    fn table2_matches_the_document_in_every_cell() {
        for state in ALL_PERM_STATES {
            for event in ALL_PERM_EVENTS {
                for pending in [false, true] {
                    let got = table2(state, event, pending);
                    let want = expected_table2(state, event, pending);
                    assert_eq!(got, want, "table2 {state:?} + {event:?} pending={pending}");
                }
            }
        }
    }

    // -- the service ----------------------------------------------------------

    struct TestHistory {
        turns: Mutex<HashMap<String, Vec<(String, String)>>>,
    }

    impl NoteHistory for TestHistory {
        fn recent(&self, note_id: &str, _max_chars: i64) -> Vec<(String, String)> {
            self.turns.lock().unwrap().get(note_id).cloned().unwrap_or_default()
        }
    }

    fn service() -> MuseWriteService {
        let h = TestHistory { turns: Mutex::new(HashMap::new()) };
        MuseWriteService::new(Arc::new(h))
    }

    fn service_with_history(note_id: &str, turns: Vec<(String, String)>) -> MuseWriteService {
        let mut map = HashMap::new();
        map.insert(note_id.to_string(), turns);
        let h = TestHistory { turns: Mutex::new(map) };
        MuseWriteService::new(Arc::new(h))
    }

    #[test]
    fn append_note_queues_when_permitted_and_fails_when_not() {
        let mut s = service();
        assert_eq!(s.append_note("w1", "diary", "hello").state, WriteState::Failed);
        assert_eq!(s.append_note("w1", "diary", "hello").reason, Some(WriteFailure::NotPermitted));
        s.permissions().grant("diary");
        let st = s.append_note("w2", "diary", "hello");
        assert_eq!(st.state, WriteState::Queued);
        assert_eq!(s.get_write_status("w2").unwrap().state, WriteState::Queued);
    }

    #[test]
    fn a_duplicate_write_id_returns_the_existing_result_and_touches_nothing() {
        let mut s = service();
        s.permissions().grant("diary");
        s.append_note("w1", "diary", "first");
        let again = s.append_note("w1", "diary", "second, different text");
        assert_eq!(again.state, WriteState::Queued);
        // The queued write is still the first one: delivery carries "first".
        let frame = s.plugin_ready("diary").unwrap();
        assert_eq!(frame.text, "first");
    }

    #[test]
    fn append_note_rejects_bad_ids_and_text_over_the_proposed_cap() {
        let mut s = service();
        s.permissions().grant("diary");
        assert_eq!(s.append_note("", "diary", "x").reason, Some(WriteFailure::BadRequest));
        assert_eq!(s.append_note("w1", "diary", "").reason, Some(WriteFailure::BadRequest));
        assert_eq!(s.append_note("w2", "diary", &"a".repeat(MAX_TEXT_CHARS + 1)).reason, Some(WriteFailure::BadRequest));
        assert_eq!(s.append_note("w3", "diary", &"a".repeat(MAX_TEXT_CHARS)).state, WriteState::Queued);
    }

    #[test]
    fn delivery_is_fifo_per_note_and_never_overtakes() {
        let mut s = service();
        s.permissions().grant("diary");
        s.append_note("w1", "diary", "one");
        s.append_note("w2", "diary", "two");
        s.append_note("w3", "diary", "three");
        assert_eq!(s.next_queued("diary").as_deref(), Some("w1"));
        assert_eq!(s.plugin_ready("diary").unwrap().write_id, "w1");
        // While w1 is delivering, no second delivery can start for the note.
        assert_eq!(s.plugin_ready("diary"), None);
        s.plugin_ack("w1", true, "").unwrap();
        assert_eq!(s.get_write_status("w1").unwrap().state, WriteState::Written);
        // A finished write leaves the queue, so the next write can start.
        assert_eq!(s.next_queued("diary").as_deref(), Some("w2"));
        assert_eq!(s.plugin_ready("diary").unwrap().write_id, "w2");
    }

    #[test]
    fn a_failed_delivery_retries_then_fails_after_three_attempts() {
        let mut s = service();
        s.permissions().grant("diary");
        s.append_note("w1", "diary", "x");
        for attempt in 1..=MAX_ATTEMPTS {
            let frame = s.plugin_ready("diary").unwrap();
            assert_eq!(frame.write_id, "w1");
            let st = s.plugin_ack("w1", false, "sdk").unwrap();
            if attempt < MAX_ATTEMPTS {
                assert_eq!(st.state, WriteState::Queued, "attempt {attempt}");
            } else {
                assert_eq!(st.state, WriteState::Failed, "attempt {attempt}");
                assert_eq!(st.reason, Some(WriteFailure::WriteFailed("sdk".into())));
            }
        }
    }

    #[test]
    fn plugin_leaving_returns_the_write_to_the_queue_without_rolling_back() {
        let mut s = service();
        s.permissions().grant("diary");
        s.append_note("w1", "diary", "x");
        s.plugin_ready("diary").unwrap();
        let st = s.plugin_leaves("w1").unwrap();
        assert_eq!(st.state, WriteState::Queued);
        assert_eq!(s.plugin_ready("diary").unwrap().write_id, "w1");
    }

    #[test]
    fn cancel_removes_a_queued_write_and_leaves_written_text_alone() {
        let mut s = service();
        s.permissions().grant("diary");
        s.append_note("w1", "diary", "x");
        assert_eq!(s.cancel("w1").unwrap().state, WriteState::Cancelled);
        assert_eq!(s.next_queued("diary"), None);
        assert_eq!(s.plugin_ready("diary"), None);
    }

    #[test]
    fn expiry_fails_queued_writes_as_expired() {
        let mut s = service();
        s.permissions().grant("diary");
        s.append_note("w1", "diary", "x");
        let expired = s.expire_queued(Duration::ZERO);
        assert_eq!(expired, vec!["w1".to_string()]);
        assert_eq!(s.get_write_status("w1").unwrap().reason, Some(WriteFailure::Expired));
    }

    #[test]
    fn the_kill_switch_suspends_writes_and_restores_a_recorded_grant() {
        let mut s = service();
        s.permissions().grant("diary");
        assert_eq!(s.permissions().kill_on("diary"), PermissionState::Suspended);
        assert_eq!(s.append_note("w1", "diary", "x").state, WriteState::Failed);
        assert!(s.list_permitted_notes().is_empty(), "suspended notes are not listed");
        assert_eq!(s.permissions().kill_off("diary"), PermissionState::On);
        assert_eq!(s.append_note("w2", "diary", "x").state, WriteState::Queued);
    }

    #[test]
    fn a_grant_while_suspended_is_recorded_and_restored_by_kill_off() {
        let mut s = service();
        s.permissions().kill_on("diary");
        assert_eq!(s.permissions().grant("diary"), PermissionState::Suspended);
        assert_eq!(s.permissions().kill_off("diary"), PermissionState::On);
    }

    #[test]
    fn the_global_kill_switch_suspends_all_notes_and_a_later_grant_stays_suspended() {
        let mut s = service();
        s.permissions().grant("diary");
        s.permissions().kill_on_all();
        assert!(s.kill_switch());
        assert_eq!(s.permissions().state("diary"), PermissionState::Suspended);
        s.permissions().grant("new-note");
        assert_eq!(s.permissions().state("new-note"), PermissionState::Suspended, "a grant while killed is recorded only (P1)");
        assert!(s.list_permitted_notes().is_empty(), "suspended notes are not listed");
        s.permissions().kill_off_all();
        assert!(!s.kill_switch());
        assert_eq!(s.permissions().state("diary"), PermissionState::On);
        assert_eq!(s.permissions().state("new-note"), PermissionState::On, "the recorded grant is restored (P6)");
        assert_eq!(s.permission_list(), vec![("diary".to_string(), PermissionState::On), ("new-note".to_string(), PermissionState::On)]);
    }

    #[test]
    fn token_rotation_for_all_notes_turns_each_one_off() {
        let mut s = service();
        s.permissions().grant("diary");
        s.permissions().grant("other");
        s.permissions().token_rotated_all();
        assert_eq!(s.permission_list(), vec![("diary".to_string(), PermissionState::Off), ("other".to_string(), PermissionState::Off)]);
    }

    #[test]
    fn token_rotation_turns_permission_off_until_granted_again() {
        let mut s = service();
        s.permissions().grant("diary");
        assert_eq!(s.permissions().token_rotated("diary"), PermissionState::Off);
        assert_eq!(s.append_note("w1", "diary", "x").state, WriteState::Failed);
    }

    #[test]
    fn a_deleted_note_fails_its_queued_writes_as_note_not_found() {
        let mut s = service();
        s.permissions().grant("diary");
        s.append_note("w1", "diary", "x");
        s.note_deleted("diary");
        assert_eq!(s.permissions().state("diary"), PermissionState::Off);
        let st = s.get_write_status("w1").unwrap();
        assert_eq!(st.state, WriteState::Failed);
        assert_eq!(st.reason, Some(WriteFailure::NoteNotFound));
    }

    #[test]
    fn read_note_returns_bridge_history_only_and_refuses_unpermitted_notes() {
        let mut s = service_with_history("diary", vec![("q1".into(), "a1".into()), ("q2".into(), "a2".into())]);
        assert!(matches!(s.read_note("diary", 8000), Err(WriteFailure::NotPermitted)));
        s.permissions().grant("diary");
        let got = s.read_note("diary", 8000).unwrap();
        assert!(!got.full_text_available, "full-note reading is unverified");
        assert!(got.text.contains("q1") && got.text.contains("a2"), "{}", got.text);
    }

    #[test]
    fn the_log_line_carries_metadata_only_never_the_note_text() {
        let line = log_line("append_note", "queued", 42);
        assert!(line.contains("append_note") && line.contains("queued") && line.contains("42"));
        assert!(!line.contains("hello") && !line.contains("secret"));
    }

    #[test]
    fn terminal_writes_are_swept_after_the_proposed_retention() {
        let mut s = service();
        s.permissions().grant("diary");
        s.append_note("w1", "diary", "x");
        s.cancel("w1").unwrap();
        s.sweep_terminal(Duration::ZERO, TERMINAL_MAX);
        assert_eq!(s.get_write_status("w1"), None, "swept writes are unknown again");
    }

    #[test]
    fn only_sixteen_terminal_writes_are_kept() {
        let mut s = service();
        s.permissions().grant("diary");
        for i in 0..20 {
            s.append_note(&format!("w{i}"), "diary", "x");
            s.cancel(&format!("w{i}")).unwrap();
        }
        s.sweep_terminal(Duration::from_secs(24 * 3600), 16);
        let kept: Vec<_> = (0..20).filter(|i| s.get_write_status(&format!("w{i}")).is_some()).collect();
        assert_eq!(kept.len(), 16, "kept: {kept:?}");
        assert_eq!(kept[0], 4, "the oldest terminal writes are swept first");
    }
}
