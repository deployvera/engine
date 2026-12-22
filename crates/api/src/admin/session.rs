// SPDX-License-Identifier: FSL-1.1-ALv2
//! Login sessions of the admin UI: in memory only, a handful at a time, lost on restart.
//!
//! The clock is a parameter so expiry can be tested without waiting.

use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;

/// The ninth login pushes out the oldest session.
pub const MAX_SESSIONS: usize = 8;
/// Fixed from the moment of login; activity does not extend it.
pub const SESSION_LIFETIME: Duration = Duration::from_secs(8 * 60 * 60);

/// No `Debug`: the entry holds the API token the session was opened with and its CSRF token.
struct Entry {
    id: String,
    token: String,
    csrf: String,
    expires: Instant,
    /// The platform's write grant and when it ends. Only ever here, in memory.
    grant: Option<(String, Instant)>,
    /// The answer to the last change, shown once on that resource's page: uuid, success, text.
    flash: Option<(String, bool, String)>,
}

/// Oldest first, so the entry to evict is always the first one.
#[derive(Default)]
pub struct Sessions {
    entries: Vec<Entry>,
}

fn same(a: &str, b: &str) -> bool {
    bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

/// Does `submitted` equal the session's CSRF token? Constant time; an empty or missing value
/// never matches. Every mutating request goes through this (see `require_csrf` in `mod.rs`).
pub fn csrf_matches(expected: &str, submitted: &[u8]) -> bool {
    !submitted.is_empty() && bool::from(expected.as_bytes().ct_eq(submitted))
}

impl Sessions {
    fn prune(&mut self, now: Instant) {
        self.entries.retain(|entry| entry.expires > now);
    }

    /// Opens a session; expired ones go first, then the oldest if the cap is still reached.
    pub fn insert(&mut self, id: String, token: String, csrf: String, now: Instant) {
        self.prune(now);
        while self.entries.len() >= MAX_SESSIONS {
            self.entries.remove(0);
        }
        let expires = now + SESSION_LIFETIME;
        self.entries.push(Entry { id, token, csrf, expires, grant: None, flash: None });
    }

    /// The API token and the CSRF token of a live session.
    pub fn lookup(&mut self, id: &str, now: Instant) -> Option<(String, String)> {
        self.prune(now);
        let entry = self.entries.iter().find(|entry| same(&entry.id, id))?;
        Some((entry.token.clone(), entry.csrf.clone()))
    }

    fn entry(&mut self, id: &str) -> Option<&mut Entry> {
        self.entries.iter_mut().find(|entry| same(&entry.id, id))
    }

    pub fn set_grant(&mut self, id: &str, grant: String, until: Instant) {
        if let Some(entry) = self.entry(id) {
            entry.grant = Some((grant, until));
        }
    }

    /// The session's write grant; an expired one is dropped.
    pub fn grant(&mut self, id: &str, now: Instant) -> Option<String> {
        let entry = self.entry(id)?;
        entry.grant.take_if(|(_, until)| *until <= now);
        entry.grant.as_ref().map(|(grant, _)| grant.clone())
    }

    pub fn drop_grant(&mut self, id: &str) {
        if let Some(entry) = self.entry(id) {
            entry.grant = None;
        }
    }

    pub fn set_flash(&mut self, id: &str, uuid: &str, ok: bool, message: String) {
        if let Some(entry) = self.entry(id) {
            entry.flash = Some((uuid.to_owned(), ok, message));
        }
    }

    pub fn take_flash(&mut self, id: &str, uuid: &str) -> Option<(bool, String)> {
        let entry = self.entry(id)?;
        entry.flash.take_if(|(of, ..)| of == uuid).map(|(_, ok, message)| (ok, message))
    }

    pub fn remove(&mut self, id: &str) {
        self.entries.retain(|entry| !same(&entry.id, id));
    }
}

/// 256 random bits as hex: a session id or a CSRF token. Neither is ever logged.
pub fn new_id() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|error| error.to_string())?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ninth_session_evicts_the_oldest() {
        let now = Instant::now();
        let mut sessions = Sessions::default();
        for n in 0..=MAX_SESSIONS {
            sessions.insert(format!("id{n}"), format!("token{n}"), "c".into(), now);
        }
        assert_eq!(sessions.lookup("id0", now), None);
        for n in 1..=MAX_SESSIONS {
            assert_eq!(
                sessions.lookup(&format!("id{n}"), now),
                Some((format!("token{n}"), "c".to_owned()))
            );
        }
    }

    #[test]
    fn sessions_expire_and_expired_ones_do_not_count_against_the_cap() {
        let start = Instant::now();
        let mut sessions = Sessions::default();
        sessions.insert("old".into(), "t".into(), "c".into(), start);
        let almost = start + SESSION_LIFETIME - Duration::from_secs(1);
        assert!(sessions.lookup("old", almost).is_some());
        let later = start + SESSION_LIFETIME;
        assert_eq!(sessions.lookup("old", later), None);

        for n in 0..MAX_SESSIONS {
            sessions.insert(format!("a{n}"), "t".into(), "c".into(), start);
        }
        sessions.insert("fresh".into(), "t".into(), "c".into(), later);
        assert!(sessions.lookup("fresh", later).is_some());
        assert_eq!(sessions.entries.len(), 1, "the eight expired ones were pruned, not evicted");
    }

    #[test]
    fn remove_destroys_only_that_session() {
        let now = Instant::now();
        let mut sessions = Sessions::default();
        sessions.insert("a".into(), "ta".into(), "ca".into(), now);
        sessions.insert("b".into(), "tb".into(), "cb".into(), now);
        sessions.remove("a");
        assert_eq!(sessions.lookup("a", now), None);
        assert_eq!(sessions.lookup("b", now), Some(("tb".into(), "cb".into())));
    }

    #[test]
    fn a_grant_ends_on_time_and_with_its_session() {
        let now = Instant::now();
        let later = now + Duration::from_secs(600);
        let mut sessions = Sessions::default();
        sessions.insert("a".into(), "t".into(), "c".into(), now);
        sessions.insert("b".into(), "t".into(), "c".into(), now);
        sessions.set_grant("a", "g".into(), later);
        assert_eq!(sessions.grant("a", now).as_deref(), Some("g"));
        assert_eq!(sessions.grant("b", now), None, "another session has none");
        assert_eq!(sessions.grant("a", later), None);
        assert_eq!(sessions.grant("a", now), None, "an expired grant is gone for good");
        sessions.set_grant("a", "g".into(), later);
        sessions.remove("a");
        assert_eq!(sessions.grant("a", now), None);
    }

    #[test]
    fn csrf_tokens_match_only_exactly() {
        let token = new_id().unwrap();
        assert!(csrf_matches(&token, token.as_bytes()));
        assert!(!csrf_matches(&token, b""));
        assert!(!csrf_matches(&token, &token.as_bytes()[1..]));
        assert!(!csrf_matches(&token, new_id().unwrap().as_bytes()));
        assert!(!csrf_matches("", b""));
    }

    #[test]
    fn ids_are_64_hex_characters_and_never_repeat() {
        let id = new_id().unwrap();
        assert_eq!(id.len(), 64);
        assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(id, new_id().unwrap());
    }
}
