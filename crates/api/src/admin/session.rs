// SPDX-License-Identifier: FSL-1.1-ALv2
//! Login sessions of the admin UI. Who is signed in is in `engine.admin_sessions`, so a restart of
//! engine-api signs nobody out. The write grant and the one-time answer of a session stay in
//! memory ([`Sessions`]) and are lost on restart.
//!
//! The clock of the in-memory part is a parameter so expiry can be tested without waiting.

use crate::access::hash_token;
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use tokio_postgres::{Client, Error};

/// How many sessions may hold something in memory; one more pushes out the oldest.
pub const MAX_SESSIONS: usize = 8;
/// Fixed from the moment of login; activity does not extend it.
pub const SESSION_LIFETIME: Duration = Duration::from_secs(8 * 60 * 60);

/// Records a login: the hashes of the cookie's id and of the API token. Expired rows go.
pub async fn open(client: &Client, id: &str, token: &str) -> Result<(), Error> {
    client.execute("DELETE FROM engine.admin_sessions WHERE expires_at <= now()", &[]).await?;
    client
        .execute(
            "INSERT INTO engine.admin_sessions (id_hash, token_hash, expires_at)
             VALUES ($1, $2, now() + make_interval(secs => $3))",
            &[&hash_token(id), &hash_token(token), &SESSION_LIFETIME.as_secs_f64()],
        )
        .await?;
    Ok(())
}

/// The hash of the API token a live session was opened with.
pub async fn find(client: &Client, id: &str) -> Result<Option<String>, Error> {
    let sql = "SELECT token_hash FROM engine.admin_sessions
               WHERE id_hash = $1 AND expires_at > now()";
    Ok(client.query_opt(sql, &[&hash_token(id)]).await?.map(|row| row.get(0)))
}

pub async fn close(client: &Client, id: &str) -> Result<(), Error> {
    let sql = "DELETE FROM engine.admin_sessions WHERE id_hash = $1";
    client.execute(sql, &[&hash_token(id)]).await.map(drop)
}

/// The session's CSRF token: made from its secret id, which it does not reveal, so it survives a
/// restart without being stored.
pub fn csrf_of(id: &str) -> String {
    hash_token(&format!("csrf:{id}"))
}

/// No `Debug`: the entry holds the platform's write grant.
struct Entry {
    id: String,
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
    fn entry(&mut self, id: &str) -> Option<&mut Entry> {
        self.entries.iter_mut().find(|entry| same(&entry.id, id))
    }

    /// The entry of a signed-in session, made when it has none yet.
    fn entry_or_new(&mut self, id: &str, now: Instant) -> &mut Entry {
        self.entries.retain(|entry| entry.expires > now);
        let at = self.entries.iter().position(|entry| same(&entry.id, id)).unwrap_or_else(|| {
            if self.entries.len() >= MAX_SESSIONS {
                self.entries.remove(0);
            }
            let expires = now + SESSION_LIFETIME;
            self.entries.push(Entry { id: id.to_owned(), expires, grant: None, flash: None });
            self.entries.len() - 1
        });
        &mut self.entries[at]
    }

    pub fn set_grant(&mut self, id: &str, grant: String, until: Instant, now: Instant) {
        self.entry_or_new(id, now).grant = Some((grant, until));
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

    pub fn set_flash(&mut self, id: &str, uuid: &str, ok: bool, message: String, now: Instant) {
        self.entry_or_new(id, now).flash = Some((uuid.to_owned(), ok, message));
    }

    pub fn take_flash(&mut self, id: &str, uuid: &str) -> Option<(bool, String)> {
        let entry = self.entry(id)?;
        entry.flash.take_if(|(of, ..)| of == uuid).map(|(_, ok, message)| (ok, message))
    }

    pub fn remove(&mut self, id: &str) {
        self.entries.retain(|entry| !same(&entry.id, id));
    }
}

/// 256 random bits as hex: a session id, never logged and stored only as a hash.
pub fn new_id() -> Result<String, String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|error| error.to_string())?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ninth_entry_evicts_the_oldest_and_expired_ones_go_first() {
        let now = Instant::now();
        let until = now + 2 * SESSION_LIFETIME;
        let mut sessions = Sessions::default();
        for n in 0..=MAX_SESSIONS {
            sessions.set_grant(&format!("id{n}"), "g".into(), until, now);
        }
        assert_eq!(sessions.grant("id0", now), None);
        assert!((1..=MAX_SESSIONS).all(|n| sessions.grant(&format!("id{n}"), now).is_some()));
        sessions.set_grant("fresh", "g".into(), until, now + SESSION_LIFETIME);
        assert_eq!(sessions.entries.len(), 1);
    }

    #[test]
    fn a_grant_ends_on_time_and_with_its_session() {
        let now = Instant::now();
        let later = now + Duration::from_secs(600);
        let mut sessions = Sessions::default();
        sessions.set_grant("a", "g".into(), later, now);
        sessions.set_flash("b", "app", true, "done".into(), now);
        assert_eq!(sessions.grant("a", now).as_deref(), Some("g"));
        assert_eq!(sessions.grant("b", now), None, "another session has none");
        assert_eq!(sessions.grant("a", later), None);
        assert_eq!(sessions.grant("a", now), None, "an expired grant is gone for good");
        sessions.set_grant("a", "g".into(), later, now);
        sessions.remove("a");
        assert_eq!(sessions.grant("a", now), None);
        assert_eq!(sessions.take_flash("b", "app"), Some((true, "done".into())));
        assert_eq!(sessions.take_flash("b", "app"), None, "shown once");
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
