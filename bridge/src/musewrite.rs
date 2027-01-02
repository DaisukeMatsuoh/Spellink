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
//! Invariant I4: the bridge never logs or stores note text outside the queue
//! that has to deliver it — and, since this slice, the queue's own private
//! on-disk snapshot (`muse-writes.json`, mode 0600 in the config directory,
//! `musewrite_store::MuseWriteStore`). The snapshot holds a queued write's
//! text so a restart can still deliver it; it is never logged, and the relay
//! still never stores note text (I5). `log_line` and every error/status value
//! carry only the tool name, the result, the time, and the text *length*.
//!
//! Invariant I5: the queue lives only in the bridge. `BridgeStops` used to
//! lose the memory-only queue (the document's note h); since this slice the
//! queue and the permission list are reloaded from disk on restart
//! (muse-write.md ❓4, decided: reload, from `muse-writes.json`). A write
//! that was mid-delivery goes back to Queued (W6); a write that was still
//! Checking is never written to disk, so it is simply gone. Expired queued
//! writes (7 days, ❓1) fail as `expired` on load, and terminal writes older
//! than 24 h or beyond 16 are forgotten on load (W8/W12).
//!
//! # Proposed values (❓ in muse-write.md)
//!
//! The numbers below are the spec's *proposals*, not agreed decisions. They are named
//! constants so a decision changes one line, and the comments say so.

use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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
/// Provisional: how often the running bridge sweeps expired queue and
/// terminal writes (W8/W12) and drains save-failure log lines. Decided
/// as a provisional value in muse-write.md; revisit after device use.
pub const MAINTENANCE_INTERVAL_SECS: u64 = 60;
/// The on-disk snapshot format version (`muse-writes.json`). A file with
/// another version is refused, not guessed at.
pub const SNAPSHOT_VERSION: u32 = 1;
/// The most writes a snapshot may hold. The queue and the terminal list are
/// bounded by the service itself (16 terminal writes, plus queued ones), so
/// a file far beyond this is corrupt, not a big queue.
pub const MAX_PERSISTED_WRITES: usize = 512;
/// The most notes a snapshot may hold permission for.
pub const MAX_PERSISTED_NOTES: usize = 512;
/// A timestamp more than this far in the future is not a clock skew, it is a
/// corrupt record (the load skips it).
pub const MAX_FUTURE_SKEW_SECS: i64 = 3600;

/// Unix seconds for a `SystemTime` (0 for a time before the epoch, which a
/// record never has).
fn unix_secs(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

fn time_from_unix(secs: i64) -> SystemTime {
    if secs <= 0 {
        UNIX_EPOCH
    } else {
        UNIX_EPOCH + Duration::from_secs(secs as u64)
    }
}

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
    /// The note was deleted on the device (P3): queued and delivering
    /// writes for it fail as `note_not_found` (W13).
    NoteDeleted,
    /// A lasso answer was still being written, so this attempt never
    /// started writing (provisional, muse-write.md): back to Queued
    /// without consuming an attempt.
    WriteBusy,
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
        (NoWrite, WriteEvent::NoteDeleted) | (NoWrite, WriteEvent::WriteBusy) => (NoWrite, "—"),
        (NoWrite, WriteEvent::BridgeStops) => (NoWrite, "×"),

        (Checking, WriteEvent::MuseCall) => (Checking, "—"),
        (Checking, WriteEvent::MuseCallRepeats) => (Checking, "W2"),
        (Checking, WriteEvent::Valid) => (Queued, "W3"),
        (Checking, WriteEvent::Invalid) => (Failed, "W4"),
        (Checking, WriteEvent::PluginReady) | (Checking, WriteEvent::PluginLeaves) => (Checking, "—"),
        (Checking, WriteEvent::Written) | (Checking, WriteEvent::WriteFails) => (Checking, "—"),
        (Checking, WriteEvent::Cancel) => (Cancelled, "W7"),
        (Checking, WriteEvent::Expire) | (Checking, WriteEvent::Swept) => (Checking, "—"),
        (Checking, WriteEvent::NoteDeleted) => (Failed, "W13"),
        (Checking, WriteEvent::WriteBusy) => (Checking, "—"),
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
        (Queued, WriteEvent::NoteDeleted) => (Failed, "W13"),
        (Queued, WriteEvent::WriteBusy) => (Queued, "—"),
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
        (Delivering, WriteEvent::NoteDeleted) => (Failed, "W13"),
        (Delivering, WriteEvent::WriteBusy) => (Queued, "W10b"),
        (Delivering, WriteEvent::BridgeStops) => (Delivering, "×"),

        (Written, WriteEvent::MuseCall) => (Written, "—"),
        (Written, WriteEvent::MuseCallRepeats) => (Written, "W2"),
        (Written, WriteEvent::Valid) | (Written, WriteEvent::Invalid) => (Written, "—"),
        (Written, WriteEvent::PluginReady) | (Written, WriteEvent::PluginLeaves) => (Written, "—"),
        (Written, WriteEvent::Written) | (Written, WriteEvent::WriteFails) => (Written, "×"),
        (Written, WriteEvent::Cancel) => (Written, "×"),
        (Written, WriteEvent::Expire) => (Written, "×"),
        (Written, WriteEvent::Swept) => (NoWrite, "W12"),
        (Written, WriteEvent::NoteDeleted) | (Written, WriteEvent::WriteBusy) => (Written, "×"),
        (Written, WriteEvent::BridgeStops) => (Written, "×"),

        (Failed, WriteEvent::MuseCall) => (Failed, "—"),
        (Failed, WriteEvent::MuseCallRepeats) => (Failed, "W2"),
        (Failed, WriteEvent::Valid) | (Failed, WriteEvent::Invalid) => (Failed, "—"),
        (Failed, WriteEvent::PluginReady) | (Failed, WriteEvent::PluginLeaves) => (Failed, "—"),
        (Failed, WriteEvent::Written) | (Failed, WriteEvent::WriteFails) => (Failed, "×"),
        (Failed, WriteEvent::Cancel) => (Failed, "×"),
        (Failed, WriteEvent::Expire) => (Failed, "×"),
        (Failed, WriteEvent::Swept) => (NoWrite, "W12"),
        (Failed, WriteEvent::NoteDeleted) | (Failed, WriteEvent::WriteBusy) => (Failed, "×"),
        (Failed, WriteEvent::BridgeStops) => (Failed, "×"),

        (Cancelled, WriteEvent::MuseCall) => (Cancelled, "—"),
        (Cancelled, WriteEvent::MuseCallRepeats) => (Cancelled, "W2"),
        (Cancelled, WriteEvent::Valid) | (Cancelled, WriteEvent::Invalid) => (Cancelled, "—"),
        (Cancelled, WriteEvent::PluginReady) | (Cancelled, WriteEvent::PluginLeaves) => (Cancelled, "—"),
        (Cancelled, WriteEvent::Written) | (Cancelled, WriteEvent::WriteFails) => (Cancelled, "×"),
        (Cancelled, WriteEvent::Cancel) => (Cancelled, "×"),
        (Cancelled, WriteEvent::Expire) => (Cancelled, "×"),
        (Cancelled, WriteEvent::Swept) => (NoWrite, "W12"),
        (Cancelled, WriteEvent::NoteDeleted) | (Cancelled, WriteEvent::WriteBusy) => (Cancelled, "×"),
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

    /// The reason code, and the plugin's detail for a `write_failed` (a
    /// short error string, never note text), as the snapshot stores them.
    fn encode(&self) -> (&'static str, Option<String>) {
        match self {
            WriteFailure::WriteFailed(detail) => ("write_failed", Some(detail.chars().take(256).collect())),
            other => (other.as_str(), None),
        }
    }

    /// Parses a stored reason. Unknown codes and over-long details are
    /// refused, so a damaged file cannot smuggle a new failure kind in.
    fn decode(reason: &str, detail: Option<&str>) -> Option<WriteFailure> {
        match (reason, detail) {
            ("not_permitted", None) => Some(WriteFailure::NotPermitted),
            ("bad_request", None) => Some(WriteFailure::BadRequest),
            ("note_not_found", None) => Some(WriteFailure::NoteNotFound),
            ("expired", None) => Some(WriteFailure::Expired),
            ("write_failed", Some(d)) if d.chars().count() <= 256 => Some(WriteFailure::WriteFailed(d.to_string())),
            _ => None,
        }
    }
}

/// One write, held in the bridge's queue. `text` is held in memory so the
/// plugin can write it, and in the private on-disk snapshot so a restart can
/// still deliver it (I4, see the module docs); it is never logged or
/// returned in a status value. Times are wall-clock (`SystemTime`) so they
/// survive a restart — `Instant` cannot be stored.
#[derive(Debug)]
struct WriteRecord {
    note_id: String,
    text: String,
    state: WriteState,
    attempts: u32,
    /// Characters of `text` already written on the device, reported by
    /// the plugin as it writes (W6): a re-delivery sends only the rest,
    /// so partial writing is never duplicated.
    delivered_chars: usize,
    reason: Option<WriteFailure>,
    queued_at: SystemTime,
    terminal_since: Option<SystemTime>,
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
    /// Only the not-yet-written remainder of the write's text (W6).
    pub text: String,
    /// Characters already written before this attempt; progress the
    /// plugin reports for this attempt is added to this base.
    pub delivered_chars: usize,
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

impl WriteState {
    fn from_str(s: &str) -> Option<WriteState> {
        match s {
            "queued" => Some(WriteState::Queued),
            "delivering" => Some(WriteState::Delivering),
            "written" => Some(WriteState::Written),
            "failed" => Some(WriteState::Failed),
            "cancelled" => Some(WriteState::Cancelled),
            _ => None,
        }
    }
}

impl PermissionState {
    fn from_str(s: &str) -> Option<PermissionState> {
        match s {
            "off" => Some(PermissionState::Off),
            "on" => Some(PermissionState::On),
            "suspended" => Some(PermissionState::Suspended),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// The on-disk snapshot (`muse-writes.json`, mode 0600)
// ---------------------------------------------------------------------------

/// One permission entry in the snapshot. `state` is the `as_str` spelling;
/// `pending_grant` is the P1/P6 record of a grant that arrived while the
/// note was suspended.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct PermissionEntry {
    pub note_id: String,
    pub state: String,
    pub pending_grant: bool,
}

/// One write in the snapshot. `text` is the queued write's text: it has to
/// be stored so a restart can still deliver it (see the module docs), and
/// it is stored only here, in the private snapshot file — never in a log.
/// `reason` / `reason_detail` are the `WriteFailure::encode` pair.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct WriteEntry {
    pub write_id: String,
    pub note_id: String,
    pub text: String,
    pub state: String,
    pub attempts: u32,
    /// Characters already written (W6). Defaulted so snapshots written
    /// before progress reporting still load.
    #[serde(default)]
    pub delivered_chars: usize,
    pub reason: Option<String>,
    pub reason_detail: Option<String>,
    pub queued_at: i64,
    pub terminal_since: Option<i64>,
}

/// The whole snapshot: the permission list, the queue (per-note FIFO order
/// in `queues`), and the terminal writes a `get_write_status` may still ask
/// about. A write that was Checking is never written here — it is transient
/// within one `append_note` call — and `NoWrite` is the absence of a record.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct MuseWriteSnapshot {
    pub version: u32,
    pub kill_switch: bool,
    pub permissions: Vec<PermissionEntry>,
    pub writes: Vec<WriteEntry>,
    pub queues: HashMap<String, Vec<String>>,
}

/// What a load found, in counts only — never note text, and never a write
/// id list (the summary is safe to log).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RestoreReport {
    pub loaded_writes: usize,
    pub loaded_permissions: usize,
    pub expired_queued: usize,
    pub dropped_terminal: usize,
    pub skipped: usize,
    pub kill_switch: bool,
}

impl RestoreReport {
    pub fn summary(&self) -> String {
        format!(
            "muse writes: restored {} write(s) and {} permission(s) (kill switch {}); {} queued write(s) expired, {} terminal write(s) dropped, {} record(s) skipped",
            self.loaded_writes, self.loaded_permissions, if self.kill_switch { "on" } else { "off" }, self.expired_queued, self.dropped_terminal, self.skipped
        )
    }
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
    /// Latest recognised text per permitted note, pushed by the plugin.
    note_texts: HashMap<String, String>,
    history: Arc<dyn NoteHistory>,
    /// Where the snapshot lives, when the bridge wired one up (`app::serve`).
    /// `None` in tests and in callers that do not want disk writes: then the
    /// service is memory-only, exactly as before this slice.
    store_path: Option<PathBuf>,
    /// The last save failure, if any, so a caller can log it instead of
    /// silently losing the queue.
    last_save_error: Option<String>,
    /// A save-failure / recovery line waiting for the app's log drain
    /// (the periodic maintenance task), so a failed save is never silent.
    save_log_pending: Option<String>,
}

impl std::fmt::Debug for MuseWriteService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MuseWriteService")
            .field("writes", &self.writes.len())
            .field("queues", &self.queues.len())
            .field("terminal", &self.terminal_order.len())
            .field("kill_switch", &self.permissions.kill_switch)
            .finish_non_exhaustive()
    }
}

impl MuseWriteService {
    pub fn new(history: Arc<dyn NoteHistory>) -> Self {
        MuseWriteService { writes: HashMap::new(), queues: HashMap::new(), terminal_order: VecDeque::new(), permissions: PermissionTable::new(),
            note_texts: HashMap::new(), history, store_path: None, last_save_error: None, save_log_pending: None }
    }

    /// Wires the on-disk snapshot up (called once, by `app::serve`, after
    /// the snapshot is loaded). Does not write anything by itself.
    pub fn set_store(&mut self, path: PathBuf) {
        self.store_path = Some(path);
    }

    /// The last save failure, if the last `persist` failed.
    pub fn last_save_error(&self) -> Option<&str> {
        self.last_save_error.as_deref()
    }

    /// Writes the current snapshot to the wired store, if any. A service
    /// with no store is a no-op, so tests stay memory-only.
    pub fn save_now(&mut self) -> Result<(), String> {
        let Some(path) = self.store_path.clone() else { return Ok(()) };
        crate::musewrite_store::save_snapshot(&path, &self.snapshot())
    }

    /// Best-effort save after a mutation: a failure is recorded in
    /// `last_save_error` rather than bubbling up into the tool call, so a
    /// disk error cannot turn a queued write into a failed one.
    fn persist(&mut self) {
        match self.save_now() {
            Ok(()) => {
                if self.last_save_error.take().is_some() {
                    self.save_log_pending = Some("muse writes: saving the snapshot recovered after an earlier failure".to_string());
                }
            }
            Err(e) => {
                if self.last_save_error.as_deref() != Some(e.as_str()) {
                    self.save_log_pending = Some(format!("muse writes: saving the snapshot failed: {e}"));
                }
                self.last_save_error = Some(e);
            }
        }
    }

    /// Takes a pending save-failure / recovery log line, if any. The app's
    /// periodic maintenance task drains this into the bridge log.
    pub fn take_save_log(&mut self) -> Option<String> {
        self.save_log_pending.take()
    }

    /// Periodic upkeep while the bridge runs (W8/W12): expire queued
    /// writes past the queue retention and sweep terminal writes past
    /// theirs, instead of only doing so on restart. Returns a log line
    /// when a save failure or recovery is waiting to be reported.
    pub fn maintenance(&mut self) -> Option<String> {
        self.expire_queued_inner(Self::queue_retention());
        self.sweep_terminal_inner(Self::terminal_retention(), TERMINAL_MAX);
        self.persist();
        self.take_save_log()
    }

    /// The current state as a snapshot. Terminal writes beyond the 16-item
    /// cap are not written (they would be swept on load anyway).
    pub fn snapshot(&self) -> MuseWriteSnapshot {
        let permissions = self
            .permissions
            .notes
            .iter()
            .map(|(id, p)| PermissionEntry { note_id: id.clone(), state: p.state.as_str().to_string(), pending_grant: p.pending_grant })
            .collect::<Vec<_>>();
        let mut writes: Vec<WriteEntry> = self
            .writes
            .iter()
            .map(|(id, r)| {
                let (reason, reason_detail) = r.reason.as_ref().map_or((None, None), |f| {
                    let (code, detail) = f.encode();
                    (Some(code.to_string()), detail)
                });
                WriteEntry {
                    write_id: id.clone(),
                    note_id: r.note_id.clone(),
                    text: r.text.clone(),
                    state: r.state.as_str().to_string(),
                    attempts: r.attempts,
                    delivered_chars: r.delivered_chars,
                    reason,
                    reason_detail,
                    queued_at: unix_secs(r.queued_at),
                    terminal_since: r.terminal_since.map(unix_secs),
                }
            })
            .collect();
        writes.sort_by(|a, b| a.queued_at.cmp(&b.queued_at).then(a.write_id.cmp(&b.write_id)));
        let queues = self.queues.iter().map(|(note, q)| (note.clone(), q.iter().cloned().collect())).collect();
        MuseWriteSnapshot { version: SNAPSHOT_VERSION, kill_switch: self.permissions.kill_switch, permissions, writes, queues }
    }

    /// Rebuilds a service from a snapshot, applying the retention the spec
    /// proposes (❓1/❓3): queued writes older than 7 days fail as `expired`,
    /// terminal writes older than 24 h or beyond 16 are forgotten, and a
    /// write that was mid-delivery goes back to Queued (W6). Records that
    /// fail validation are skipped and counted, never trusted — a damaged
    /// file loses its bad records, not the whole queue. The snapshot's
    /// version is the one thing that fails the whole load: an unknown
    /// version is refused, not guessed at.
    pub fn restore(snapshot: MuseWriteSnapshot, history: Arc<dyn NoteHistory>) -> Result<(MuseWriteService, RestoreReport), String> {
        if snapshot.version != SNAPSHOT_VERSION {
            return Err(format!("muse-writes snapshot version {} is not supported (want {SNAPSHOT_VERSION})", snapshot.version));
        }
        let now = SystemTime::now();
        let now_unix = unix_secs(now);
        let queue_cutoff = now_unix - (QUEUE_RETENTION_DAYS as i64) * 24 * 3600;
        let terminal_cutoff = now_unix - (TERMINAL_RETENTION_HOURS as i64) * 3600;
        let mut service = MuseWriteService::new(history);
        let mut report = RestoreReport::default();
        report.kill_switch = snapshot.kill_switch;

        // Permissions first: the queue's writes are only useful for notes the
        // bridge still knows about, and the kill switch shapes their states.
        let mut seen_notes: HashSet<String> = HashSet::new();
        for entry in snapshot.permissions.into_iter().take(MAX_PERSISTED_NOTES + 1) {
            if report.loaded_permissions >= MAX_PERSISTED_NOTES || !valid_id(&entry.note_id) || !seen_notes.insert(entry.note_id.clone()) {
                report.skipped += 1;
                continue;
            }
            let Some(state) = PermissionState::from_str(&entry.state) else {
                report.skipped += 1;
                continue;
            };
            service.permissions.notes.insert(entry.note_id, Permission { state, pending_grant: entry.pending_grant });
            report.loaded_permissions += 1;
        }
        if snapshot.kill_switch {
            service.permissions.kill_switch = true;
            for p in service.permissions.notes.values_mut() {
                if p.state == PermissionState::On {
                    p.state = PermissionState::Suspended;
                    p.pending_grant = true;
                }
            }
        }

        let mut seen_writes: HashSet<String> = HashSet::new();
        let mut terminal: Vec<(i64, String)> = Vec::new();
        for entry in snapshot.writes.into_iter() {
            if report.loaded_writes + report.expired_queued + report.dropped_terminal >= MAX_PERSISTED_WRITES {
                report.skipped += 1;
                continue;
            }
            let Some(mut state) = WriteState::from_str(&entry.state) else {
                report.skipped += 1;
                continue;
            };
            if !valid_id(&entry.write_id) || !valid_id(&entry.note_id) || !seen_writes.insert(entry.write_id.clone()) {
                report.skipped += 1;
                continue;
            }
            let text_chars = entry.text.chars().count();
            // A BadRequest record keeps no text (it was refused before
            // queueing); every other record must carry its text.
            let bad_request_record = entry.state == "failed" && entry.reason.as_deref() == Some("bad_request");
            if (text_chars == 0 && !bad_request_record) || text_chars > MAX_TEXT_CHARS || entry.attempts > MAX_ATTEMPTS || entry.delivered_chars > text_chars {
                report.skipped += 1;
                continue;
            }
            if entry.queued_at < now_unix - 30 * 24 * 3600 || entry.queued_at > now_unix + MAX_FUTURE_SKEW_SECS {
                report.skipped += 1;
                continue;
            }
            let reason = match entry.reason.as_deref() {
                None => None,
                Some(code) => match WriteFailure::decode(code, entry.reason_detail.as_deref()) {
                    Some(f) => Some(f),
                    None => {
                        report.skipped += 1;
                        continue;
                    }
                },
            };
            let terminal_since = entry.terminal_since.map(time_from_unix);
            if let Some(t) = terminal_since {
                if t < time_from_unix(entry.queued_at) || unix_secs(t) > now_unix + MAX_FUTURE_SKEW_SECS {
                    report.skipped += 1;
                    continue;
                }
            }
            // A write that was mid-delivery when the bridge stopped goes back
            // to the queue (W6); written strokes are not rolled back.
            if state == WriteState::Delivering {
                state = WriteState::Queued;
            }
            // Retention (W8): a queued write older than 7 days fails.
            if state == WriteState::Queued && entry.queued_at < queue_cutoff {
                state = WriteState::Failed;
                service.writes.insert(
                    entry.write_id.clone(),
                    WriteRecord {
                        note_id: entry.note_id.clone(),
                        text: entry.text.clone(),
                        state,
                        attempts: entry.attempts,
                        delivered_chars: entry.delivered_chars,
                        reason: Some(WriteFailure::Expired),
                        queued_at: time_from_unix(entry.queued_at),
                        terminal_since: Some(now),
                    },
                );
                terminal.push((now_unix, entry.write_id.clone()));
                report.expired_queued += 1;
                continue;
            }
            // Retention (W12): terminal writes older than 24 h are forgotten.
            if state.is_terminal() {
                let since = terminal_since.unwrap_or_else(|| time_from_unix(entry.queued_at));
                if unix_secs(since) < terminal_cutoff {
                    report.dropped_terminal += 1;
                    continue;
                }
                terminal.push((unix_secs(since), entry.write_id.clone()));
            }
            service.writes.insert(
                entry.write_id.clone(),
                WriteRecord { note_id: entry.note_id.clone(), text: entry.text.clone(), state, attempts: entry.attempts, delivered_chars: entry.delivered_chars, reason, queued_at: time_from_unix(entry.queued_at), terminal_since },
            );
            report.loaded_writes += 1;
        }
        // Beyond 16 terminal writes, the oldest are forgotten first (W12).
        terminal.sort();
        if terminal.len() > TERMINAL_MAX {
            let drop = terminal.len() - TERMINAL_MAX;
            for (_, id) in terminal.drain(..drop) {
                service.writes.remove(&id);
                report.dropped_terminal += 1;
                report.loaded_writes = report.loaded_writes.saturating_sub(1);
            }
        }
        service.terminal_order = terminal.into_iter().map(|(_, id)| id).collect();
        // Rebuild the per-note FIFO queues from the snapshot's order, then
        // append any queued write the snapshot's queue list missed, oldest
        // first, so no queued write is stranded without a queue.
        let mut queued: Vec<(i64, String, String)> = service
            .writes
            .iter()
            .filter(|(_, r)| r.state == WriteState::Queued)
            .map(|(id, r)| (unix_secs(r.queued_at), id.clone(), r.note_id.clone()))
            .collect();
        queued.sort();
        let mut in_queue: HashSet<String> = HashSet::new();
        for (note, ids) in &snapshot.queues {
            let mut q: VecDeque<String> = VecDeque::new();
            for id in ids {
                if let Some(r) = service.writes.get(id) {
                    if r.state == WriteState::Queued && r.note_id == *note && in_queue.insert(id.clone()) {
                        q.push_back(id.clone());
                    }
                }
            }
            if !q.is_empty() {
                service.queues.insert(note.clone(), q);
            }
        }
        for (_, id, note) in queued {
            if in_queue.insert(id.clone()) {
                service.queues.entry(note).or_default().push_back(id);
            }
        }
        Ok((service, report))
    }

    pub fn permissions(&mut self) -> &mut PermissionTable {
        &mut self.permissions
    }

    /// P1: grant a note, then save the snapshot.
    pub fn grant_note(&mut self, note_id: &str) -> PermissionState {
        let out = self.permissions.grant(note_id);
        self.persist();
        out
    }

    /// P1: revoke a note, then save the snapshot.
    pub fn revoke_note(&mut self, note_id: &str) -> PermissionState {
        let out = self.permissions.revoke(note_id);
        self.persist();
        out
    }

    /// P2 for every note: the Bridge App kill switch on, then save.
    pub fn kill_switch_on(&mut self) {
        self.permissions.kill_on_all();
        self.persist();
    }

    /// P6 for every note: the Bridge App kill switch off, then save.
    pub fn kill_switch_off(&mut self) {
        self.permissions.kill_off_all();
        self.persist();
    }

    /// P5 for every note: the MCP token was rotated, then save.
    pub fn token_rotated_all(&mut self) {
        self.permissions.token_rotated_all();
        self.persist();
    }

    /// P3: the note was deleted on the device (see `note_deleted` below).
    pub fn note_deleted_perm(&mut self, note_id: &str) -> PermissionState {
        let out = self.permissions.note_deleted(note_id);
        self.persist();
        out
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

    /// The note a write belongs to, for the dispatcher's permission check
    /// on `get_write_status` (a write whose note is Off or Suspended is
    /// not reported to MCP callers).
    pub fn write_note_id(&self, write_id: &str) -> Option<String> {
        self.writes.get(write_id).map(|r| r.note_id.clone())
    }

    /// Whether MCP may write in / read this note now (On, not Suspended).
    pub fn allows_write(&self, note_id: &str) -> bool {
        self.permissions.allows_write(note_id)
    }

    /// Applies one table-1 event to a write, running the action the cell names.
    /// Returns the write's state afterwards (or `None` for an unknown id,
    /// except `MuseCall`, which creates the record — use `append_note` for that).
    /// Applies one table-1 event to a write, then saves the snapshot.
    pub fn event(&mut self, write_id: &str, event: WriteEvent) -> Option<WriteStatus> {
        let out = self.event_inner(write_id, event);
        self.persist();
        out
    }

    fn event_inner(&mut self, write_id: &str, event: WriteEvent) -> Option<WriteStatus> {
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
        // W10b (busy, provisional): the attempt never started writing, so
        // it does not count against MAX_ATTEMPTS.
        if action == "W10b" {
            if let Some(r) = self.writes.get_mut(write_id) {
                r.attempts = r.attempts.saturating_sub(1);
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
                r.terminal_since = Some(SystemTime::now());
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
    /// `append_note` (W1–W4): validates, then queues, then saves the snapshot.
    pub fn append_note(&mut self, write_id: &str, note_id: &str, text: &str) -> WriteStatus {
        let out = self.append_note_inner(write_id, note_id, text);
        self.persist();
        out
    }

    fn append_note_inner(&mut self, write_id: &str, note_id: &str, text: &str) -> WriteStatus {
        if self.writes.contains_key(write_id) {
            // W2: duplicate.
            let _ = self.event(write_id, WriteEvent::MuseCallRepeats);
            return self.status_of(write_id).expect("duplicate exists");
        }
        let text_chars = text.chars().count();
        if !valid_id(write_id) || !valid_id(note_id) || text.is_empty() || text_chars > MAX_TEXT_CHARS {
            // W4: a BadRequest failure is recorded like any other terminal
            // outcome (I1), so get_write_status can report it and a repeat
            // of the same id returns the existing result (W2) — as long as
            // the write id itself is one the bridge can key a record by.
            // The refused text is not kept.
            if valid_id(write_id) {
                self.writes.insert(
                    write_id.to_string(),
                    WriteRecord {
                        note_id: note_id.to_string(),
                        text: String::new(),
                        state: WriteState::Failed,
                        attempts: 0,
                        delivered_chars: 0,
                        reason: Some(WriteFailure::BadRequest),
                        queued_at: SystemTime::now(),
                        terminal_since: Some(SystemTime::now()),
                    },
                );
                self.terminal_order.push_back(write_id.to_string());
                return self.status_of(write_id).expect("just created");
            }
            return WriteStatus { write_id: write_id.to_string(), state: WriteState::Failed, reason: Some(WriteFailure::BadRequest) };
        }
        // W1: create and start checking.
        let (next, action) = table1(WriteState::NoWrite, WriteEvent::MuseCall, 0);
        debug_assert_eq!((next, action), (WriteState::Checking, "W1"));
        self.writes.insert(
            write_id.to_string(),
            WriteRecord { note_id: note_id.to_string(), text: text.to_string(), state: WriteState::Checking, attempts: 0, delivered_chars: 0, reason: None, queued_at: SystemTime::now(), terminal_since: None },
        );
        // P4 + W3/W4: permission, then queue or fail.
        if !self.permissions.allows_write(note_id) {
            let (next, action) = table1(WriteState::Checking, WriteEvent::Invalid, 0);
            debug_assert_eq!((next, action), (WriteState::Failed, "W4"));
            let r = self.writes.get_mut(write_id).expect("just created");
            r.state = next;
            r.reason = Some(WriteFailure::NotPermitted);
            r.terminal_since = Some(SystemTime::now());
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

    /// The plugin pushes a permitted note's recognised text; only
    /// permitted notes are kept, capped like a read.
    pub fn set_note_text(&mut self, note_id: &str, text: String) {
        if valid_id(note_id) && self.permissions.allows_write(note_id) {
            self.note_texts.insert(
                note_id.to_string(),
                text.chars().take(64_000).collect(),
            );
        }
    }

    /// `read_note`: the plugin-pushed recognised text when present,
    /// else bridge history only. Full-note reading needs a plugin SDK
    /// call that is still unverified (ADR 0025), so this never claims to
    /// return the note's full text.
    pub fn read_note(&self, note_id: &str, max_chars: i64) -> Result<ReadNote, WriteFailure> {
        if !valid_id(note_id) {
            return Err(WriteFailure::BadRequest);
        }
        if !self.permissions.allows_write(note_id) {
            return Err(WriteFailure::NotPermitted);
        }
        if let Some(full) = self.note_texts.get(note_id) {
            let text: String = full.chars().take(max_chars.max(0) as usize).collect();
            return Ok(ReadNote { text, full_text_available: true });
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
        // A queued write whose progress already covers the whole text
        // (ack lost) is written, not delivered again with empty text.
        loop {
            let head = self.next_queued(note_id)?;
            let done = self.writes.get(&head).is_some_and(|r| {
                r.delivered_chars >= r.text.chars().count()
            });
            if !done {
                break;
            }
            self.event(&head, WriteEvent::Written);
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
        let remaining: String = r.text.chars().skip(r.delivered_chars).collect();
        Some(DeliveryFrame { write_id: write_id.clone(), note_id: note_id.to_string(), text: remaining, delivered_chars: r.delivered_chars })
    }

    /// W6: the plugin reports how much of the write's text (in
    /// characters, counted from the start of the whole text) is on the
    /// device now. Monotonic and capped at the text length; persisted,
    /// so a disconnect or restart re-delivers only the remainder.
    pub fn plugin_progress(&mut self, write_id: &str, delivered_chars: usize) {
        if let Some(r) = self.writes.get_mut(write_id) {
            let total = r.text.chars().count();
            r.delivered_chars = r.delivered_chars.max(delivered_chars.min(total));
        }
        self.persist();
    }

    /// W9/W10/W11: the plugin answered a delivery.
    pub fn plugin_ack(&mut self, write_id: &str, ok: bool, reason: &str) -> Option<WriteStatus> {
        self.plugin_ack_progress(write_id, ok, reason, None)
    }

    /// Like `plugin_ack`, with the plugin's final progress for this
    /// attempt (characters from the start of the whole text).
    pub fn plugin_ack_progress(&mut self, write_id: &str, ok: bool, reason: &str, delivered_chars: Option<usize>) -> Option<WriteStatus> {
        if let Some(n) = delivered_chars {
            self.plugin_progress(write_id, n);
        }
        if ok {
            if let Some(r) = self.writes.get_mut(write_id) {
                r.delivered_chars = r.text.chars().count();
            }
            return self.event(write_id, WriteEvent::Written);
        }
        if reason == "busy" {
            // Provisional: busy never started writing, so the attempt
            // does not count (W10b).
            return self.event(write_id, WriteEvent::WriteBusy);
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
        // Progress already reported the whole text on the device: the
        // write is done even though the ack never arrived (the session
        // ended first). Requeueing it would block the note's queue
        // behind a write that is already written.
        let done = self.writes.get(write_id).is_some_and(|r| {
            r.state == WriteState::Delivering
                && r.delivered_chars >= r.text.chars().count()
        });
        if done {
            return self.event(write_id, WriteEvent::Written);
        }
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
        let out = self.expire_queued_inner(older_than);
        self.persist();
        out
    }

    fn expire_queued_inner(&mut self, older_than: Duration) -> Vec<String> {
        let now = SystemTime::now();
        let expired: Vec<String> = self
            .writes
            .iter()
            .filter(|(_, r)| r.state == WriteState::Queued && now.duration_since(r.queued_at).unwrap_or(Duration::ZERO) >= older_than)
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
        self.sweep_terminal_inner(max_age, max_count);
        self.persist();
    }

    fn sweep_terminal_inner(&mut self, max_age: Duration, max_count: usize) {
        let now = SystemTime::now();
        let mut forget: Vec<String> = Vec::new();
        for id in &self.terminal_order {
            let Some(r) = self.writes.get(id) else { continue };
            if r.state.is_terminal() && r.terminal_since.map_or(false, |t| now.duration_since(t).unwrap_or(Duration::ZERO) >= max_age) {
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
    /// queued and delivering writes for that note fail as
    /// `note_not_found` through table 1 (W13), never by rewriting state
    /// behind the table's back.
    pub fn note_deleted(&mut self, note_id: &str) {
        self.permissions.note_deleted(note_id);
        let ids: Vec<String> = self
            .writes
            .iter()
            .filter(|(_, r)| r.note_id == note_id && matches!(r.state, WriteState::Queued | WriteState::Delivering | WriteState::Checking))
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            let _ = self.event_inner(&id, WriteEvent::NoteDeleted);
            if let Some(r) = self.writes.get_mut(&id) {
                if r.state == WriteState::Failed {
                    r.reason = Some(WriteFailure::NoteNotFound);
                }
            }
        }
        self.queues.remove(note_id);
        self.persist();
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
    const ALL_WRITE_EVENTS: [WriteEvent; 14] = [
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
        WriteEvent::NoteDeleted,
        WriteEvent::WriteBusy,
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
            (NoWrite, WriteEvent::NoteDeleted) | (NoWrite, WriteEvent::WriteBusy) => (NoWrite, "—"),
            (NoWrite, WriteEvent::BridgeStops) => (NoWrite, "×"),
            (Checking, WriteEvent::MuseCall) => (Checking, "—"),
            (Checking, WriteEvent::MuseCallRepeats) => (Checking, "W2"),
            (Checking, WriteEvent::Valid) => (Queued, "W3"),
            (Checking, WriteEvent::Invalid) => (Failed, "W4"),
            (Checking, WriteEvent::PluginReady) | (Checking, WriteEvent::PluginLeaves) => (Checking, "—"),
            (Checking, WriteEvent::Written) | (Checking, WriteEvent::WriteFails) => (Checking, "—"),
            (Checking, WriteEvent::Cancel) => (Cancelled, "W7"),
            (Checking, WriteEvent::Expire) | (Checking, WriteEvent::Swept) => (Checking, "—"),
            (Checking, WriteEvent::NoteDeleted) => (Failed, "W13"),
            (Checking, WriteEvent::WriteBusy) => (Checking, "—"),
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
            (Queued, WriteEvent::NoteDeleted) => (Failed, "W13"),
            (Queued, WriteEvent::WriteBusy) => (Queued, "—"),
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
            (Delivering, WriteEvent::NoteDeleted) => (Failed, "W13"),
            (Delivering, WriteEvent::WriteBusy) => (Queued, "W10b"),
            (Delivering, WriteEvent::BridgeStops) => (Delivering, "×"),
            (Written, WriteEvent::MuseCall) => (Written, "—"),
            (Written, WriteEvent::MuseCallRepeats) => (Written, "W2"),
            (Written, WriteEvent::Valid) | (Written, WriteEvent::Invalid) => (Written, "—"),
            (Written, WriteEvent::PluginReady) | (Written, WriteEvent::PluginLeaves) => (Written, "—"),
            (Written, WriteEvent::Written) | (Written, WriteEvent::WriteFails) => (Written, "×"),
            (Written, WriteEvent::Cancel) => (Written, "×"),
            (Written, WriteEvent::Expire) => (Written, "×"),
            (Written, WriteEvent::Swept) => (NoWrite, "W12"),
            (Written, WriteEvent::NoteDeleted) | (Written, WriteEvent::WriteBusy) => (Written, "×"),
            (Written, WriteEvent::BridgeStops) => (Written, "×"),
            (Failed, WriteEvent::MuseCall) => (Failed, "—"),
            (Failed, WriteEvent::MuseCallRepeats) => (Failed, "W2"),
            (Failed, WriteEvent::Valid) | (Failed, WriteEvent::Invalid) => (Failed, "—"),
            (Failed, WriteEvent::PluginReady) | (Failed, WriteEvent::PluginLeaves) => (Failed, "—"),
            (Failed, WriteEvent::Written) | (Failed, WriteEvent::WriteFails) => (Failed, "×"),
            (Failed, WriteEvent::Cancel) => (Failed, "×"),
            (Failed, WriteEvent::Expire) => (Failed, "×"),
            (Failed, WriteEvent::Swept) => (NoWrite, "W12"),
            (Failed, WriteEvent::NoteDeleted) | (Failed, WriteEvent::WriteBusy) => (Failed, "×"),
            (Failed, WriteEvent::BridgeStops) => (Failed, "×"),
            (Cancelled, WriteEvent::MuseCall) => (Cancelled, "—"),
            (Cancelled, WriteEvent::MuseCallRepeats) => (Cancelled, "W2"),
            (Cancelled, WriteEvent::Valid) | (Cancelled, WriteEvent::Invalid) => (Cancelled, "—"),
            (Cancelled, WriteEvent::PluginReady) | (Cancelled, WriteEvent::PluginLeaves) => (Cancelled, "—"),
            (Cancelled, WriteEvent::Written) | (Cancelled, WriteEvent::WriteFails) => (Cancelled, "×"),
            (Cancelled, WriteEvent::Cancel) => (Cancelled, "×"),
            (Cancelled, WriteEvent::Expire) => (Cancelled, "×"),
            (Cancelled, WriteEvent::Swept) => (NoWrite, "W12"),
            (Cancelled, WriteEvent::NoteDeleted) | (Cancelled, WriteEvent::WriteBusy) => (Cancelled, "×"),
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

    #[test]
    fn a_bad_request_failure_is_recorded_and_a_repeat_returns_it() {
        let mut s = service();
        s.permissions().grant("diary");
        let st = s.append_note("w1", "diary", "");
        assert_eq!((st.state, st.reason.clone()), (WriteState::Failed, Some(WriteFailure::BadRequest)));
        assert_eq!(s.get_write_status("w1").unwrap().reason, Some(WriteFailure::BadRequest));
        // W2: the same id again returns the existing failure, even with good text now.
        let again = s.append_note("w1", "diary", "good text");
        assert_eq!((again.state, again.reason), (WriteState::Failed, Some(WriteFailure::BadRequest)));
        assert_eq!(s.next_queued("diary"), None);
    }

    #[test]
    fn busy_does_not_consume_an_attempt() {
        let mut s = service();
        s.permissions().grant("diary");
        s.append_note("w1", "diary", "x");
        for _ in 0..5 {
            assert!(s.plugin_ready("diary").is_some());
            let st = s.plugin_ack("w1", false, "busy").unwrap();
            assert_eq!(st.state, WriteState::Queued, "busy goes back to the queue");
        }
        // Still deliverable, and a real failure still retries normally.
        assert!(s.plugin_ready("diary").is_some());
        assert_eq!(s.plugin_ack("w1", false, "write_failed").unwrap().state, WriteState::Queued);
    }

    #[test]
    fn partial_delivery_resends_only_the_remainder() {
        let mut s = service();
        s.permissions().grant("diary");
        s.append_note("w1", "diary", "abcdef");
        let frame = s.plugin_ready("diary").unwrap();
        assert_eq!((frame.text.as_str(), frame.delivered_chars), ("abcdef", 0));
        // The plugin wrote "abc", then the session ended (W6).
        s.plugin_progress("w1", 3);
        s.plugin_leaves("w1").unwrap();
        let frame = s.plugin_ready("diary").unwrap();
        assert_eq!((frame.text.as_str(), frame.delivered_chars), ("def", 3), "the written part is not sent again");
        // Progress is monotonic and capped.
        s.plugin_progress("w1", 2);
        s.plugin_progress("w1", 99);
        s.plugin_leaves("w1").unwrap();
        // Progress covering the whole text counts as written even
        // without the ack, so the queue is not blocked behind it.
        assert_eq!(s.get_write_status("w1").unwrap().state, WriteState::Written);
        assert!(s.plugin_ready("diary").is_none());
    }

    #[test]
    fn note_deleted_fails_queued_and_delivering_writes_through_the_table() {
        let mut s = service();
        s.permissions().grant("diary");
        s.append_note("w1", "diary", "one");
        s.append_note("w2", "diary", "two");
        assert!(s.plugin_ready("diary").is_some()); // w1 Delivering, w2 Queued
        s.note_deleted("diary");
        for id in ["w1", "w2"] {
            let st = s.get_write_status(id).unwrap();
            assert_eq!((st.state, st.reason), (WriteState::Failed, Some(WriteFailure::NoteNotFound)), "{id}");
        }
        assert_eq!(s.next_queued("diary"), None);
        assert!(!s.allows_write("diary"));
    }

    #[test]
    fn maintenance_expires_and_sweeps_while_running() {
        let mut s = service();
        s.permissions().grant("diary");
        s.append_note("w1", "diary", "x");
        // Age the queued write past the 7-day retention by hand.
        s.writes.get_mut("w1").unwrap().queued_at = SystemTime::now() - Duration::from_secs(8 * 24 * 3600);
        s.maintenance();
        let st = s.get_write_status("w1").unwrap();
        assert_eq!((st.state, st.reason), (WriteState::Failed, Some(WriteFailure::Expired)));
    }

    #[test]
    fn a_save_failure_is_reported_and_recovery_is_reported_too() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = service();
        // A directory where the snapshot file should be: saving fails.
        let bad = dir.path().join("muse-writes.json");
        std::fs::create_dir_all(&bad).unwrap();
        s.set_store(bad);
        s.grant_note("diary");
        assert!(s.last_save_error().is_some());
        let line = s.take_save_log().expect("the failure is reported, not silent");
        assert!(line.contains("saving the snapshot failed"), "{line}");
        // Point at a writable path: the next save recovers and says so.
        s.set_store(dir.path().join("ok").join("muse-writes.json"));
        s.grant_note("other");
        assert!(s.last_save_error().is_none());
        let line = s.take_save_log().expect("the recovery is reported");
        assert!(line.contains("recovered"), "{line}");
    }
}
