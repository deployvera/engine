// SPDX-License-Identifier: AGPL-3.0-only
//! Login sessions of the admin UI: in memory only, a handful at a time, lost on restart.
//!
//! The clock is a parameter so expiry can be tested without waiting.

use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;

/// The ninth login pushes out the oldest session.
pub const MAX_SESSIONS: usize = 8;
/// Fixed from the moment of login; activity does not extend it.
pub const SESSION_LIFETIME: Duration = Duration::from_secs(8 * 60 * 60);

/// No `Debug`: the entry holds the API token the session was opened with.
struct Entry {
    id: String,
    token: String,
    expires: Instant,
}

/// Oldest first, so the entry to evict is always the first one.
#[derive(Default)]
pub struct Sessions {
    entries: Vec<Entry>,
}

fn same(a: &str, b: &str) -> bool {
    bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

impl Sessions {
    fn prune(&mut self, now: Instant) {
        self.entries.retain(|entry| entry.expires > now);
    }

    /// Opens a session; expired ones go first, then the oldest if the cap is still reached.
    pub fn insert(&mut self, id: String, token: String, now: Instant) {
        self.prune(now);
        while self.entries.len() >= MAX_SESSIONS {
            self.entries.remove(0);
        }
        self.entries.push(Entry { id, token, expires: now + SESSION_LIFETIME });
    }

    /// The token a live session was opened with.
    pub fn token(&mut self, id: &str, now: Instant) -> Option<String> {
        self.prune(now);
        self.entries.iter().find(|entry| same(&entry.id, id)).map(|entry| entry.token.clone())
    }

    pub fn remove(&mut self, id: &str) {
        self.entries.retain(|entry| !same(&entry.id, id));
    }
}

/// 256 random bits as hex.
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
            sessions.insert(format!("id{n}"), format!("token{n}"), now);
        }
        assert_eq!(sessions.token("id0", now), None);
        for n in 1..=MAX_SESSIONS {
            assert_eq!(sessions.token(&format!("id{n}"), now), Some(format!("token{n}")));
        }
    }

    #[test]
    fn sessions_expire_and_expired_ones_do_not_count_against_the_cap() {
        let start = Instant::now();
        let mut sessions = Sessions::default();
        sessions.insert("old".into(), "t".into(), start);
        let almost = start + SESSION_LIFETIME - Duration::from_secs(1);
        assert!(sessions.token("old", almost).is_some());
        let later = start + SESSION_LIFETIME;
        assert_eq!(sessions.token("old", later), None);

        for n in 0..MAX_SESSIONS {
            sessions.insert(format!("a{n}"), "t".into(), start);
        }
        sessions.insert("fresh".into(), "t".into(), later);
        assert!(sessions.token("fresh", later).is_some());
        assert_eq!(sessions.entries.len(), 1, "the eight expired ones were pruned, not evicted");
    }

    #[test]
    fn remove_destroys_only_that_session() {
        let now = Instant::now();
        let mut sessions = Sessions::default();
        sessions.insert("a".into(), "ta".into(), now);
        sessions.insert("b".into(), "tb".into(), now);
        sessions.remove("a");
        assert_eq!(sessions.token("a", now), None);
        assert_eq!(sessions.token("b", now), Some("tb".into()));
    }

    #[test]
    fn ids_are_64_hex_characters_and_never_repeat() {
        let id = new_id().unwrap();
        assert_eq!(id.len(), 64);
        assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_ne!(id, new_id().unwrap());
    }
}
