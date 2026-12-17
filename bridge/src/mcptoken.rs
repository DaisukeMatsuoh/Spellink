//! The Bridge App's MCP token (ADR 0025 §3, muse-write.md table 2): one long
//! random token per bridge, issued, rotated and revoked from the app page.
//!
//! The token itself lives only in `mcp.token` in the config directory (mode
//! 0600, like the admin token) and is shown to the owner once, when it is
//! issued or rotated, so they can copy it into the personal agent's
//! custom-connector settings. What travels to the relay is only its hash,
//! `hex(SHA256("spellink-mcp-v1:"+token))` (`relmcp::mcp_token_hash`) — the
//! relay never sees the token, and a rotation or revocation reaches the relay
//! over the bridge's control connection while it is running (the connector
//! watches the hash and re-registers it; see `connector::connect_with_mcp`).
//! The token is never logged: the status value carries only a fingerprint
//! (the first 8 hash characters), and no log line in this module names it.

use crate::connector::McpService;
use crate::relmcp::mcp_token_hash;
use crate::server::admin::{McpAdmin, McpNoteJson, McpStatusJson};
use crate::util;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use rand::Rng;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::watch;

/// How many random bytes a token holds (43 URL-safe base64 characters).
const TOKEN_BYTES: usize = 32;

/// A token is 32 random bytes, URL-safe base64 without padding.
pub fn generate_token() -> String {
    let mut raw = [0u8; TOKEN_BYTES];
    rand::rng().fill_bytes(&mut raw);
    URL_SAFE_NO_PAD.encode(raw)
}

/// Whether a string looks like a token this module issued.
pub fn valid_token(token: &str) -> bool {
    token.len() >= 32 && token.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The hash the relay stores for a token (never the token itself).
pub fn token_hash(token: &str) -> String {
    mcp_token_hash(token)
}

/// The fingerprint the app page shows for a token's hash: its first 8 hex
/// characters, enough to tell tokens apart, not enough to use as one.
pub fn fingerprint(hash: &str) -> String {
    hash.chars().take(8).collect()
}

/// The token's file in the config directory (mode 0600).
pub struct TokenStore {
    file: PathBuf,
}

impl TokenStore {
    pub fn new(file: PathBuf) -> Self {
        TokenStore { file }
    }

    pub fn file(&self) -> &Path {
        &self.file
    }

    /// The stored token, if one was issued. A missing or empty file means
    /// none; a file that cannot be read, or a token too short to be one this
    /// module wrote, is an error (the owner can revoke and issue a new one).
    pub fn load(&self) -> Result<Option<String>, String> {
        match std::fs::read_to_string(&self.file) {
            Ok(s) => {
                let token = s.trim().to_string();
                if token.is_empty() {
                    return Ok(None);
                }
                if !valid_token(&token) {
                    return Err(format!("{}: the stored MCP token is too short to be valid; revoke it and issue a new one", self.file.display()));
                }
                Ok(Some(token))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("{}: {e}", self.file.display())),
        }
    }

    /// Saves a token (mode 0600), creating the config directory if needed.
    pub fn save(&self, token: &str) -> Result<(), String> {
        if !valid_token(token) {
            return Err("refusing to save an MCP token that is too short".into());
        }
        if let Some(dir) = self.file.parent() {
            util::create_private_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        }
        util::write_private(&self.file, format!("{token}\n").as_bytes()).map_err(|e| format!("{}: {e}", self.file.display()))
    }

    /// Deletes the stored token. `Ok(true)` when one was there.
    pub fn delete(&self) -> Result<bool, String> {
        match std::fs::remove_file(&self.file) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(format!("{}: {e}", self.file.display())),
        }
    }
}

/// Builds the admin side of the MCP token screen from the shared
/// Muse-write service, the token store, and the channel the connector
/// watches for the current token hash. `initial_token` is what the store
/// held at startup (`None` when no token was issued yet).
pub fn mcp_admin(service: McpService, store: TokenStore, initial_token: Option<String>, hash_tx: watch::Sender<Option<String>>) -> McpAdmin {
    let current: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(initial_token));
    let store = Arc::new(store);

    let get = {
        let (service, current) = (service.clone(), current.clone());
        Arc::new(move || {
            let (has_token, token_fingerprint) = match current.lock().unwrap().as_deref() {
                Some(token) => (true, fingerprint(&mcp_token_hash(token))),
                None => (false, String::new()),
            };
            let (kill_switch, notes) = {
                let svc = service.lock().unwrap();
                (
                    svc.kill_switch(),
                    svc.permission_list().into_iter().map(|(note_id, state)| McpNoteJson { note_id, state: state.as_str().to_string() }).collect(),
                )
            };
            McpStatusJson { has_token, token_fingerprint, kill_switch, notes }
        })
    };

    // Issuing and rotating share everything but the "one already exists"
    // check, so both go through here.
    let mint = {
        let (service, current, store, hash_tx) = (service.clone(), current.clone(), store.clone(), hash_tx.clone());
        Arc::new(move |allow_existing: bool| -> Result<String, String> {
            let mut held = current.lock().unwrap();
            if !allow_existing && held.is_some() {
                return Err("an MCP token already exists; rotate it instead".into());
            }
            let token = generate_token();
            store.save(&token)?;
            let hash = mcp_token_hash(&token);
            *held = Some(token.clone());
            drop(held);
            let _ = hash_tx.send(Some(hash));
            // P5: a new token means permission must be granted again.
            service.lock().unwrap().token_rotated_all();
            Ok(token)
        })
    };
    let issue = {
        let mint = mint.clone();
        Arc::new(move || mint(false))
    };
    let rotate = {
        let mint = mint.clone();
        Arc::new(move || mint(true))
    };

    let revoke = {
        let (service, current, store, hash_tx) = (service.clone(), current.clone(), store.clone(), hash_tx.clone());
        Arc::new(move || {
            let mut held = current.lock().unwrap();
            if held.is_none() {
                return Err("no MCP token to revoke".into());
            }
            store.delete()?;
            *held = None;
            drop(held);
            // The connector sends the revoke frame for the old hash, so the
            // relay stops accepting it without waiting for a reconnect.
            let _ = hash_tx.send(None);
            // Revoking is like rotating (decided 2026-12-17): every note's
            // permission goes back to Off, so issuing a new token later
            // does not revive the permissions from before the revocation.
            service.lock().unwrap().token_rotated_all();
            Ok(())
        })
    };

    let set_kill = {
        let service = service.clone();
        Arc::new(move |on: bool| {
            let mut svc = service.lock().unwrap();
            if on {
                svc.kill_switch_on();
            } else {
                svc.kill_switch_off();
            }
        })
    };

    McpAdmin { get, issue, rotate, revoke, set_kill }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::musewrite::{MuseWriteService, NoteHistory, PermissionState, WriteState};

    struct NoHistory;

    impl NoteHistory for NoHistory {
        fn recent(&self, _note_id: &str, _max_chars: i64) -> Vec<(String, String)> {
            vec![]
        }
    }

    fn service() -> McpService {
        Arc::new(Mutex::new(MuseWriteService::new(Arc::new(NoHistory))))
    }

    fn store() -> (tempfile::TempDir, TokenStore) {
        let d = tempfile::tempdir().unwrap();
        let s = TokenStore::new(d.path().join("spellink-bridge").join("mcp.token"));
        (d, s)
    }

    fn admin(svc: McpService, store: TokenStore) -> (McpAdmin, watch::Receiver<Option<String>>) {
        let (tx, rx) = watch::channel::<Option<String>>(None);
        (mcp_admin(svc, store, None, tx), rx)
    }

    #[cfg(unix)]
    fn mode(p: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn a_generated_token_is_long_random_and_url_safe() {
        let (a, b) = (generate_token(), generate_token());
        assert_ne!(a, b, "two tokens must differ");
        assert!(valid_token(&a) && valid_token(&b));
        assert_eq!(a.len(), 43, "32 random bytes as base64 without padding");
        assert!(a.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-' || c == b'_'));
        assert!(!valid_token("short") && !valid_token("has a space in it...................."));
    }

    #[test]
    fn the_hash_is_the_relay_formula_and_the_fingerprint_is_its_prefix() {
        let token = generate_token();
        let hash = token_hash(&token);
        assert_eq!(hash, mcp_token_hash(&token));
        assert_eq!(hash.len(), 64);
        assert_ne!(hash, token, "the hash is not the token");
        assert_eq!(fingerprint(&hash), hash[..8].to_string());
        assert!(!fingerprint(&hash).contains(&token[..8]));
    }

    #[test]
    fn the_token_file_round_trips_and_is_private() {
        let (_d, s) = store();
        assert_eq!(s.load().unwrap(), None, "missing file means no token");
        let token = generate_token();
        s.save(&token).unwrap();
        assert_eq!(s.load().unwrap(), Some(token.clone()));
        #[cfg(unix)]
        assert_eq!(mode(s.file()), 0o600, "the token file must be private");
        assert!(s.delete().unwrap(), "a stored token is deleted");
        assert_eq!(s.load().unwrap(), None);
        assert!(!s.delete().unwrap(), "deleting twice is not an error");
        std::fs::create_dir_all(s.file().parent().unwrap()).unwrap();
        std::fs::write(s.file(), "too-short\n").unwrap();
        assert!(s.load().unwrap_err().contains("too short"), "a damaged token is reported, not trusted");
        assert!(s.save("short").is_err(), "a short token is refused");
    }

    #[tokio::test]
    async fn issue_rotate_and_revoke_move_the_hash_and_never_the_token() {
        let svc = service();
        let (_d, store) = store();
        let (admin, mut rx) = admin(svc.clone(), store);

        // Issue: the token comes back once, the hash goes to the connector.
        let token = (admin.issue)().unwrap();
        rx.changed().await.unwrap();
        assert_eq!(rx.borrow().clone(), Some(mcp_token_hash(&token)));
        let status = (admin.get)();
        assert!(status.has_token && status.token_fingerprint == mcp_token_hash(&token)[..8]);
        assert!(!format!("{status:?}").contains(&token), "the token must never appear in the status value");
        assert!((admin.issue)().is_err(), "issuing twice is refused; rotate instead");

        // Rotate: a new token, a new hash, and permission back to off (P5).
        svc.lock().unwrap().permissions().grant("diary");
        let rotated = (admin.rotate)().unwrap();
        assert_ne!(rotated, token, "rotation replaces the token");
        rx.changed().await.unwrap();
        assert_eq!(rx.borrow().clone(), Some(mcp_token_hash(&rotated)));
        assert_eq!(svc.lock().unwrap().permissions().state("diary"), PermissionState::Off);
        assert!(!format!("{:?}", (admin.get)()).contains(&rotated));

        // Revoke: no token, no hash, permission back to off like a
        // rotation, and revoking again is an error.
        svc.lock().unwrap().permissions().grant("diary");
        (admin.revoke)().unwrap();
        assert_eq!(svc.lock().unwrap().permissions().state("diary"), PermissionState::Off, "revoking resets permission");
        // Issuing again does not revive the permission from before.
        let _ = (admin.issue)().unwrap();
        assert_eq!(svc.lock().unwrap().permissions().state("diary"), PermissionState::Off);
        (admin.revoke)().unwrap();
        rx.changed().await.unwrap();
        assert_eq!(*rx.borrow(), None);
        assert!(!(admin.get)().has_token);
        assert!((admin.revoke)().is_err());
    }

    #[test]
    fn the_kill_switch_suspends_every_note_and_restores_a_recorded_grant() {
        let svc = service();
        let (_d, store) = store();
        let (admin, _rx) = admin(svc.clone(), store);
        svc.lock().unwrap().permissions().grant("diary");
        svc.lock().unwrap().permissions().grant("other");
        (admin.set_kill)(true);
        assert!((admin.get)().kill_switch);
        assert_eq!(svc.lock().unwrap().permissions().state("diary"), PermissionState::Suspended);
        assert!(svc.lock().unwrap().list_permitted_notes().is_empty(), "suspended notes are not listed");
        assert_eq!(svc.lock().unwrap().append_note("w1", "diary", "x").state, WriteState::Failed, "a new write is refused while killed (P2)");
        // A grant that arrives while killed is recorded only (P1).
        svc.lock().unwrap().permissions().grant("new-note");
        assert_eq!(svc.lock().unwrap().permissions().state("new-note"), PermissionState::Suspended);
        (admin.set_kill)(false);
        assert!(!(admin.get)().kill_switch);
        assert_eq!(svc.lock().unwrap().permissions().state("diary"), PermissionState::On);
        assert_eq!(svc.lock().unwrap().permissions().state("new-note"), PermissionState::On, "the recorded grant is restored (P6)");
        assert_eq!(svc.lock().unwrap().append_note("w2", "diary", "x").state, WriteState::Queued);
    }

    #[test]
    fn the_status_lists_every_known_note_with_its_state() {
        let svc = service();
        let (_d, store) = store();
        let (admin, _rx) = admin(svc.clone(), store);
        assert!((admin.get)().notes.is_empty(), "no notes are known yet");
        svc.lock().unwrap().permissions().grant("diary");
        svc.lock().unwrap().permissions().grant("b-note");
        (admin.set_kill)(true);
        let notes = (admin.get)().notes;
        assert_eq!(notes.len(), 2);
        assert_eq!((notes[0].note_id.as_str(), notes[0].state.as_str()), ("b-note", "suspended"));
        assert_eq!((notes[1].note_id.as_str(), notes[1].state.as_str()), ("diary", "suspended"));
    }
}
