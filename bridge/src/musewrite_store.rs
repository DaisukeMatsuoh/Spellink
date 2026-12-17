//! The on-disk snapshot of the Muse-write queue and permission list
//! (`muse-writes.json`, ADR 0025, muse-write.md ❓4, decided in this slice:
//! reload from disk on restart).
//!
//! The file lives in the config directory, mode 0600, written atomically
//! (temporary file, then rename — `util::write_private_atomic`, the same as
//! `config.json`), and read back and re-parsed after a write, so a crash
//! never leaves half a file behind and a write that did not survive is
//! noticed. What the file holds is the snapshot from `musewrite` — the
//! permission list, the queued writes (with their text, so a restart can
//! still deliver them), and the terminal writes a `get_write_status` may
//! still ask about. It is the one place, besides the in-memory queue, where
//! note text is stored at all; it is never logged, and the relay never
//! stores note text.
//!
//! A damaged file is refused, not guessed at: the load returns an error
//! naming the file, and the bridge starts with an empty queue and no
//! permissions (the owner grants them again from the plugin). The
//! per-record validation — ids, text length, state and reason codes,
//! timestamps — lives in `MuseWriteService::restore`, which skips bad
//! records and counts them instead of trusting them.

use crate::musewrite::{MuseWriteService, MuseWriteSnapshot, NoteHistory, RestoreReport};
use crate::util;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The snapshot file in the config directory (mode 0600).
pub struct MuseWriteStore {
    file: PathBuf,
}

impl MuseWriteStore {
    pub fn new(file: PathBuf) -> Self {
        MuseWriteStore { file }
    }

    pub fn file(&self) -> &Path {
        &self.file
    }

    /// Loads the snapshot and rebuilds the service from it. `Ok(None)` when
    /// there is no snapshot file yet (the first run). A damaged file is an
    /// error: the caller starts empty and logs the reason.
    pub fn load(&self, history: Arc<dyn NoteHistory>) -> Result<Option<(MuseWriteService, RestoreReport)>, String> {
        let loaded = load_snapshot(&self.file).and_then(|snapshot| match snapshot {
            None => Ok(None),
            Some(snapshot) => MuseWriteService::restore(snapshot, history).map(Some),
        });
        match loaded {
            Ok(None) => Ok(None),
            Ok(Some((mut service, report))) => {
                service.set_store(self.file.clone());
                Ok(Some((service, report)))
            }
            Err(e) => {
                // A damaged or foreign-version snapshot is set aside as
                // `muse-writes.json.bad` before the bridge starts empty
                // (the I36 flow for stats.json), so the first later save
                // cannot silently overwrite the only copy of it.
                let bad = self.file.with_extension("json.bad");
                let _ = std::fs::rename(&self.file, &bad);
                Err(format!("{e}; the damaged snapshot was set aside as {}", bad.display()))
            }
        }
    }

    /// Saves the service's current snapshot (atomic, then read back and
    /// re-parsed, so a write that did not survive is noticed).
    pub fn save(&self, service: &MuseWriteService) -> Result<(), String> {
        save_snapshot(&self.file, &service.snapshot())
    }
}

/// Writes one snapshot to `path` (atomic, mode 0600), then reads it back
/// and parses it, so a half-written file is noticed rather than trusted.
/// Used by the service's own `persist`, so a save happens after every
/// mutation without the callers having to remember it.
pub fn save_snapshot(path: &Path, snapshot: &MuseWriteSnapshot) -> Result<(), String> {
    let bytes = serde_json::to_vec_pretty(snapshot).map_err(|e| format!("{}: {e}", path.display()))?;
    if let Some(dir) = path.parent() {
        util::create_private_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    util::write_private_atomic(path, &bytes).map_err(|e| format!("{}: {e}", path.display()))?;
    // Read it back: the file on disk must parse as the snapshot just
    // written, with the same number of writes.
    let back = load_snapshot(path)?.ok_or_else(|| format!("{}: the snapshot vanished after writing it", path.display()))?;
    if back.version != snapshot.version || back.writes.len() != snapshot.writes.len() {
        return Err(format!("{}: the snapshot read back does not match what was written", path.display()));
    }
    Ok(())
}

/// Reads one snapshot from `path`. `Ok(None)` when the file is missing; an
/// empty file and a file that does not parse are errors naming the file.
/// The bytes are never put into an error or a log line: a damaged file may
/// hold note text.
pub fn load_snapshot(path: &Path) -> Result<Option<MuseWriteSnapshot>, String> {
    match std::fs::read(path) {
        Ok(bytes) => {
            if bytes.iter().all(|b| b.is_ascii_whitespace()) {
                return Err(format!("{}: the muse-writes snapshot is empty", path.display()));
            }
            let snapshot: MuseWriteSnapshot = serde_json::from_slice(&bytes).map_err(|e| format!("{}: {e}", path.display()))?;
            Ok(Some(snapshot))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::musewrite::{MuseWriteService, NoteHistory, WriteState};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct NoHistory;

    impl NoteHistory for NoHistory {
        fn recent(&self, _note_id: &str, _max_chars: i64) -> Vec<(String, String)> {
            vec![]
        }
    }

    fn service() -> MuseWriteService {
        MuseWriteService::new(Arc::new(NoHistory))
    }

    fn store() -> (tempfile::TempDir, MuseWriteStore) {
        let d = tempfile::tempdir().unwrap();
        let s = MuseWriteStore::new(d.path().join("spellink-bridge").join("muse-writes.json"));
        (d, s)
    }

    #[cfg(unix)]
    fn mode(p: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    fn queued_service() -> MuseWriteService {
        let mut s = service();
        s.grant_note("diary");
        s.append_note("w1", "diary", "first, secret text");
        s.append_note("w2", "diary", "second");
        s.append_note("w3", "other", "not permitted, so it fails");
        s
    }

    #[test]
    fn a_missing_snapshot_loads_as_nothing() {
        let (_d, s) = store();
        assert!(s.load(Arc::new(NoHistory)).unwrap().is_none());
    }

    #[test]
    fn save_and_load_round_trips_the_queue_permissions_and_kill_switch() {
        let (_d, store) = store();
        let mut s = queued_service();
        s.kill_switch_on();
        // A grant recorded while killed is restored as On by kill-off (P6);
        // the snapshot must carry the pending grant through the restart.
        s.grant_note("new-note");
        store.save(&s).unwrap();
        #[cfg(unix)]
        assert_eq!(mode(store.file()), 0o600, "the snapshot must be private");
        let (loaded, report) = store.load(Arc::new(NoHistory)).unwrap().expect("a snapshot was saved");
        assert_eq!((report.loaded_writes, report.loaded_permissions), (3, 2));
        assert!(report.kill_switch);
        assert_eq!(loaded.get_write_status("w1").unwrap().state, WriteState::Queued);
        // The queued write's text survived the restart: delivery carries it.
        assert_eq!(loaded.next_queued("diary").as_deref(), Some("w1"));
        // Kill-off after the restart restores the recorded grants (P6).
        let mut loaded = loaded;
        loaded.kill_switch_off();
        assert_eq!(loaded.permission_list().iter().find(|(id, _)| id == "diary").unwrap().1, crate::musewrite::PermissionState::On);
        assert_eq!(loaded.permission_list().iter().find(|(id, _)| id == "new-note").unwrap().1, crate::musewrite::PermissionState::On);
        // And the queued write can now be delivered with its saved text.
        let frame = loaded.plugin_ready("diary").unwrap();
        assert_eq!((frame.write_id.as_str(), frame.text.as_str()), ("w1", "first, secret text"));
    }

    #[test]
    fn a_delivering_write_goes_back_to_the_queue_on_restart() {
        let (_d, store) = store();
        let mut s = queued_service();
        let frame = s.plugin_ready("diary").unwrap();
        assert_eq!(frame.write_id, "w1");
        assert_eq!(s.get_write_status("w1").unwrap().state, WriteState::Delivering);
        store.save(&s).unwrap();
        let (mut loaded, _) = store.load(Arc::new(NoHistory)).unwrap().expect("saved");
        assert_eq!(loaded.get_write_status("w1").unwrap().state, WriteState::Queued, "W6: a restart is the plugin leaving");
        assert_eq!(loaded.plugin_ready("diary").unwrap().text, "first, secret text");
    }

    #[test]
    fn an_expired_queued_write_fails_on_load_and_old_terminal_writes_are_forgotten() {
        let (_d, store) = store();
        let mut s = queued_service();
        s.cancel("w3").unwrap(); // terminal, then aged below by hand
        let mut snap = s.snapshot();
        let old = (SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64) - 8 * 24 * 3600;
        for w in snap.writes.iter_mut() {
            if w.write_id == "w1" {
                w.queued_at = old; // 8 days old: past the 7-day queue retention
            }
            if w.write_id == "w3" {
                w.queued_at = old;
                w.terminal_since = Some(old); // 8 days old: past the 24-hour terminal retention
            }
        }
        save_snapshot(store.file(), &snap).unwrap();
        let (loaded, report) = store.load(Arc::new(NoHistory)).unwrap().expect("saved");
        assert_eq!(report.expired_queued, 1);
        assert_eq!(report.dropped_terminal, 1);
        assert_eq!(loaded.get_write_status("w1").unwrap().state, WriteState::Failed);
        assert_eq!(loaded.get_write_status("w1").unwrap().reason, Some(crate::musewrite::WriteFailure::Expired));
        assert_eq!(loaded.get_write_status("w3"), None, "the old terminal write is forgotten (W12)");
        assert_eq!(loaded.get_write_status("w2").unwrap().state, WriteState::Queued);
        assert_eq!(loaded.next_queued("diary").as_deref(), Some("w2"), "the expired write left the queue");
    }

    #[test]
    fn a_corrupt_snapshot_is_an_error_naming_the_file_and_never_echoes_its_bytes() {
        let (_d, store) = store();
        std::fs::create_dir_all(store.file().parent().unwrap()).unwrap();
        std::fs::write(store.file(), "{not json, with secret text inside").unwrap();
        let err = store.load(Arc::new(NoHistory)).unwrap_err();
        assert!(err.contains("muse-writes.json"), "{err}");
        // The damaged file was set aside, not left to be overwritten.
        assert!(!store.file().exists());
        assert!(store.file().with_extension("json.bad").exists());
        assert!(!err.contains("secret"), "the error must not echo the file's bytes: {err}");
        // An empty file is the same kind of failure, not a silent empty start.
        std::fs::write(store.file(), "").unwrap();
        assert!(store.load(Arc::new(NoHistory)).is_err());
    }

    #[test]
    fn a_bad_record_is_skipped_and_the_rest_of_the_queue_survives() {
        let (_d, store) = store();
        let s = queued_service();
        let mut snap = s.snapshot();
        // A write with an unknown state, one with an unknown reason, and one
        // with a bad note id: all three are skipped, the good ones load.
        snap.writes.push(crate::musewrite::WriteEntry {
            write_id: "w-bad-state".into(),
            note_id: "diary".into(),
            text: "x".into(),
            state: "flying".into(),
            attempts: 0,
            delivered_chars: 0,
            reason: None,
            reason_detail: None,
            queued_at: snap.writes[0].queued_at,
            terminal_since: None,
        });
        snap.writes.push(crate::musewrite::WriteEntry {
            write_id: "w-bad-reason".into(),
            note_id: "diary".into(),
            text: "x".into(),
            state: "failed".into(),
            attempts: 0,
            delivered_chars: 0,
            reason: Some("mystery".into()),
            reason_detail: None,
            queued_at: snap.writes[0].queued_at,
            terminal_since: Some(snap.writes[0].queued_at),
        });
        snap.writes.push(crate::musewrite::WriteEntry {
            write_id: "w-bad-note".into(),
            note_id: "has a space".into(),
            text: "x".into(),
            state: "queued".into(),
            attempts: 0,
            delivered_chars: 0,
            reason: None,
            reason_detail: None,
            queued_at: snap.writes[0].queued_at,
            terminal_since: None,
        });
        // A permission for a note id that is not a valid id, and a duplicate
        // permission entry: both skipped.
        snap.permissions.push(crate::musewrite::PermissionEntry { note_id: "bad id".into(), state: "on".into(), pending_grant: false });
        snap.permissions.push(crate::musewrite::PermissionEntry { note_id: "diary".into(), state: "off".into(), pending_grant: false });
        save_snapshot(store.file(), &snap).unwrap();
        let (loaded, report) = store.load(Arc::new(NoHistory)).unwrap().expect("saved");
        assert_eq!(report.skipped, 5, "3 bad writes + 2 bad permissions");
        assert_eq!(report.loaded_writes, 3);
        assert_eq!(loaded.permission_list().iter().find(|(id, _)| id == "diary").unwrap().1, crate::musewrite::PermissionState::On, "the first entry wins");
        assert_eq!(loaded.get_write_status("w-bad-state"), None);
        assert_eq!(loaded.get_write_status("w-bad-reason"), None);
    }

    #[test]
    fn an_unknown_snapshot_version_is_refused_not_guessed_at() {
        let (_d, store) = store();
        let mut snap = queued_service().snapshot();
        snap.version = 99;
        save_snapshot(store.file(), &snap).unwrap();
        let err = store.load(Arc::new(NoHistory)).unwrap_err();
        assert!(err.contains("99") && err.contains("version"), "{err}");
    }

    #[test]
    fn the_snapshot_file_never_appears_in_a_log_line() {
        // The snapshot holds note text; the log line carries metadata only.
        let line = crate::musewrite::log_line("append_note", "queued", 18);
        assert!(!line.contains("secret") && !line.contains("first"));
        let s = queued_service();
        let json = serde_json::to_string(&s.snapshot()).unwrap();
        assert!(json.contains("first, secret text"), "the snapshot itself must hold the text to deliver it after a restart");
        assert!(!json.contains("muse-writes.json"));
    }

    #[test]
    fn saving_after_every_mutation_keeps_the_file_current() {
        let (_d, store) = store();
        let mut s = service();
        s.set_store(store.file().to_path_buf());
        s.grant_note("diary");
        s.append_note("w1", "diary", "hello");
        assert!(s.last_save_error().is_none());
        let (loaded, _) = store.load(Arc::new(NoHistory)).unwrap().expect("saved by the mutations");
        assert_eq!(loaded.get_write_status("w1").unwrap().state, WriteState::Queued);
        // A failed save is recorded, not raised into the tool call. The
        // store path's parent is a file here, so no directory can be created
        // for it and the save must fail.
        let blocker = std::env::temp_dir().join(format!("muse-write-blocker-{}", std::process::id()));
        std::fs::write(&blocker, b"x").unwrap();
        s.set_store(blocker.join("muse-writes.json"));
        s.append_note("w2", "diary", "second");
        std::fs::remove_file(&blocker).unwrap();
        assert!(s.last_save_error().is_some(), "a save failure must be visible to the caller");
        assert_eq!(s.get_write_status("w2").unwrap().state, WriteState::Queued, "the write still queued, even though the save failed");
    }

    #[test]
    fn only_sixteen_terminal_writes_survive_a_load() {
        let (_d, store) = store();
        let mut s = service();
        s.grant_note("diary");
        for i in 0..20 {
            s.append_note(&format!("w{i}"), "diary", "x");
            s.cancel(&format!("w{i}")).unwrap();
        }
        store.save(&s).unwrap();
        let (loaded, report) = store.load(Arc::new(NoHistory)).unwrap().expect("saved");
        assert_eq!(report.dropped_terminal, 4);
        assert_eq!((0..20).filter(|i| loaded.get_write_status(&format!("w{i}")).is_some()).count(), 16);
    }

    #[test]
    fn a_service_without_a_store_stays_memory_only() {
        let mut s = service();
        s.grant_note("diary");
        s.append_note("w1", "diary", "x");
        assert!(s.last_save_error().is_none());
        assert!(s.save_now().is_ok(), "no store is a no-op, not an error");
    }

    #[test]
    fn the_restore_report_summary_carries_counts_only() {
        let report = RestoreReport { loaded_writes: 2, loaded_permissions: 1, expired_queued: 1, dropped_terminal: 0, skipped: 0, kill_switch: false };
        let summary = report.summary();
        assert!(summary.contains('2') && summary.contains("restored"));
        assert!(!summary.contains("diary") && !summary.contains("w1"));
    }
}
