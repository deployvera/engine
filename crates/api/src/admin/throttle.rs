// SPDX-License-Identifier: AGPL-3.0-only
//! Failed-login tarpit and audit aggregation for the admin UI, per source address.
//!
//! Everything here is a pure state machine with the clock as a parameter; the handler only sleeps
//! for the delay it is told (`tokio::time::sleep`) and writes the audit rows it is told to write.
//! The `/v1` API has no such throttle (its failed tokens are answered at once and not audited), so
//! this serves the admin login only.
//!
//! * Each failure from one source waits [`BASE_DELAY`], then twice that, doubling up to
//!   [`MAX_DELAY`]. A success, or [`RESET_AFTER`] without a failure, starts over.
//! * A source may have [`MAX_HELD_PER_SOURCE`] login requests in progress (held by the delay) and
//!   the whole daemon [`MAX_HELD_TOTAL`]; more are refused at once with a `Retry-After`.
//! * At most [`MAX_SOURCES`] sources are remembered. When the map is full, the source that
//!   failed longest ago and holds no request is forgotten, and the newcomer starts at the maximum
//!   delay, so many fresh sources cost the sender the longest wait each and do not buy a
//!   fresh start. What is lost is the count of that oldest source (it comes back as a newcomer,
//!   so at the maximum delay while the map stays full); pushing out a source that is still
//!   failing takes [`MAX_SOURCES`] other sources failing after it, which a VPN of a few
//!   operators does not offer.
//! * Failures are written to the audit log once per source and [`AUDIT_WINDOW`]; the others in
//!   the window are only counted, and the count is written as one row by the next failure (or
//!   successful login) of that source after the window. A count that no later request of its
//!   source ever collects is lost, and so is every count on restart.

use std::net::IpAddr;
use std::time::{Duration, Instant};

pub const BASE_DELAY: Duration = Duration::from_millis(250);
pub const MAX_DELAY: Duration = Duration::from_secs(8);
pub const RESET_AFTER: Duration = Duration::from_secs(10 * 60);
pub const MAX_SOURCES: usize = 256;
pub const MAX_HELD_PER_SOURCE: u8 = 3;
pub const MAX_HELD_TOTAL: usize = 32;
pub const AUDIT_WINDOW: Duration = Duration::from_secs(60);

/// The failure count at which the delay reaches [`MAX_DELAY`] (250 ms doubled five times is 8 s).
const MAX_FAILURES: u8 = 6;

/// The delay the `failures`-th failure in a row waits.
pub fn delay_for(failures: u8) -> Duration {
    let doublings = u32::from(failures.clamp(1, MAX_FAILURES) - 1);
    (BASE_DELAY * 2u32.pow(doublings)).min(MAX_DELAY)
}

/// What the audit log must get for one failure.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct AuditNote {
    /// The failures of the window that just ended, besides the one written when it opened.
    pub summary: Option<u32>,
    /// This failure opened a window: write it as a row of its own.
    pub first: bool,
}

/// Refused for now.
#[derive(Debug, PartialEq, Eq)]
pub struct Refused {
    pub retry_after_secs: u64,
}

struct Source {
    ip: IpAddr,
    failures: u8,
    last_failure: Option<Instant>,
    /// Last failure or creation: the eviction order.
    touched: Instant,
    held: u8,
    window_start: Option<Instant>,
    /// Failures in the open window after the first, not yet written.
    unwritten: u32,
}

impl Source {
    fn new(ip: IpAddr, now: Instant, failures: u8) -> Source {
        Source {
            ip,
            failures,
            // A newcomer that starts at the cap ages out like any other failure count.
            last_failure: (failures > 0).then_some(now),
            touched: now,
            held: 0,
            window_start: None,
            unwritten: 0,
        }
    }

    /// The failures still counted against this source: none after [`RESET_AFTER`] of quiet.
    fn failures_at(&self, now: Instant) -> u8 {
        match self.last_failure {
            Some(last) if now.saturating_duration_since(last) >= RESET_AFTER => 0,
            _ => self.failures,
        }
    }

    /// Nothing worth remembering: no failures, no request in progress, no count to write.
    fn is_idle(&self, now: Instant) -> bool {
        self.held == 0 && self.unwritten == 0 && self.failures_at(now) == 0
    }
}

#[derive(Default)]
pub struct Throttle {
    sources: Vec<Source>,
    held_total: usize,
}

impl Throttle {
    fn position(&self, ip: IpAddr) -> Option<usize> {
        self.sources.iter().position(|source| source.ip == ip)
    }

    fn forget_idle(&mut self, now: Instant) {
        self.sources.retain(|source| !source.is_idle(now));
    }

    /// Starts one login request from `ip`, or says when to come back. The caller must call
    /// [`Throttle::release`] when the request ends, whichever way.
    pub fn admit(&mut self, ip: IpAddr, now: Instant) -> Result<(), Refused> {
        self.forget_idle(now);
        if self.held_total >= MAX_HELD_TOTAL {
            return Err(Refused { retry_after_secs: 1 });
        }
        let index = match self.position(ip) {
            Some(index) => index,
            None => {
                let mut start = 0;
                if self.sources.len() >= MAX_SOURCES {
                    // Never a source with a request in progress: at most MAX_HELD_TOTAL hold one.
                    let oldest = (self.sources.iter().enumerate())
                        .filter(|(_, source)| source.held == 0)
                        .min_by_key(|(_, source)| source.touched)
                        .map(|(index, _)| index);
                    if let Some(oldest) = oldest {
                        self.sources.swap_remove(oldest);
                    }
                    start = MAX_FAILURES;
                }
                self.sources.push(Source::new(ip, now, start));
                self.sources.len() - 1
            }
        };
        let source = &mut self.sources[index];
        if source.held >= MAX_HELD_PER_SOURCE {
            let next = source.failures_at(now).saturating_add(1);
            return Err(Refused { retry_after_secs: delay_for(next).as_secs().max(1) });
        }
        source.held += 1;
        self.held_total += 1;
        Ok(())
    }

    /// Ends a request started with [`Throttle::admit`].
    pub fn release(&mut self, ip: IpAddr, now: Instant) {
        self.held_total = self.held_total.saturating_sub(1);
        if let Some(index) = self.position(ip) {
            self.sources[index].held = self.sources[index].held.saturating_sub(1);
        }
        self.forget_idle(now);
    }

    /// A wrong or unauthorised login: how long to hold the answer, and what to write down.
    pub fn failure(&mut self, ip: IpAddr, now: Instant) -> (Duration, AuditNote) {
        let Some(index) = self.position(ip) else { return (MAX_DELAY, AuditNote::default()) };
        let source = &mut self.sources[index];
        source.failures = source.failures_at(now).saturating_add(1).min(MAX_FAILURES);
        source.last_failure = Some(now);
        source.touched = now;
        let mut note = AuditNote::default();
        let open = source
            .window_start
            .is_some_and(|start| now.saturating_duration_since(start) < AUDIT_WINDOW);
        if open {
            source.unwritten += 1;
        } else {
            note.summary = (source.unwritten > 0).then_some(source.unwritten);
            note.first = true;
            source.window_start = Some(now);
            source.unwritten = 0;
        }
        (delay_for(source.failures), note)
    }

    /// A correct login: the count starts over. Returns the unwritten failures to collect.
    pub fn success(&mut self, ip: IpAddr) -> Option<u32> {
        let source = self.sources.iter_mut().find(|source| source.ip == ip)?;
        source.failures = 0;
        source.last_failure = None;
        source.window_start = None;
        (source.unwritten > 0).then(|| std::mem::take(&mut source.unwritten))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(n: u8) -> IpAddr {
        IpAddr::from([10, 0, 0, n])
    }

    /// One whole request that fails: admitted, failed, released.
    fn fail(t: &mut Throttle, who: IpAddr, now: Instant) -> (Duration, AuditNote) {
        t.admit(who, now).unwrap();
        let outcome = t.failure(who, now);
        t.release(who, now);
        outcome
    }

    #[test]
    fn the_delay_doubles_from_250_ms_to_a_cap_of_8_s() {
        let millis: Vec<u128> = (1..=9).map(|n| delay_for(n).as_millis()).collect();
        assert_eq!(millis, [250, 500, 1000, 2000, 4000, 8000, 8000, 8000, 8000]);
        assert_eq!(delay_for(0), BASE_DELAY);
        assert_eq!(delay_for(u8::MAX), MAX_DELAY);
    }

    #[test]
    fn consecutive_failures_grow_the_delay_and_a_success_resets_it() {
        let (mut t, now) = (Throttle::default(), Instant::now());
        let delays: Vec<u128> = (0..8).map(|_| fail(&mut t, ip(1), now).0.as_millis()).collect();
        assert_eq!(delays, [250, 500, 1000, 2000, 4000, 8000, 8000, 8000]);
        // Another source is not affected.
        assert_eq!(fail(&mut t, ip(2), now).0, BASE_DELAY);
        t.admit(ip(1), now).unwrap();
        t.success(ip(1));
        t.release(ip(1), now);
        assert_eq!(fail(&mut t, ip(1), now).0, BASE_DELAY);
    }

    #[test]
    fn ten_quiet_minutes_reset_the_delay() {
        let (mut t, start) = (Throttle::default(), Instant::now());
        for _ in 0..4 {
            fail(&mut t, ip(1), start);
        }
        let almost = start + RESET_AFTER - Duration::from_secs(1);
        assert_eq!(fail(&mut t, ip(1), almost).0, delay_for(5));
        // The window of ten minutes counts from the latest failure.
        let later = almost + RESET_AFTER;
        assert_eq!(fail(&mut t, ip(1), later).0, BASE_DELAY);
    }

    #[test]
    fn a_source_holds_three_requests_and_the_daemon_thirty_two() {
        let (mut t, now) = (Throttle::default(), Instant::now());
        for _ in 0..MAX_HELD_PER_SOURCE {
            t.admit(ip(1), now).unwrap();
        }
        let refused = t.admit(ip(1), now).unwrap_err();
        assert!(refused.retry_after_secs >= 1);
        // Another source still gets in, up to the total.
        let mut others = 0u8;
        for n in 2..=40u8 {
            if t.admit(ip(n), now).is_ok() {
                others += 1;
            }
        }
        assert_eq!(usize::from(MAX_HELD_PER_SOURCE) + usize::from(others), MAX_HELD_TOTAL);
        assert!(t.admit(ip(200), now).is_err(), "total reached");
        // A released slot is free again.
        t.release(ip(1), now);
        assert!(t.admit(ip(1), now).is_ok());
        assert!(t.admit(ip(200), now).is_err());
    }

    #[test]
    fn retry_after_follows_the_delay_the_next_failure_would_wait() {
        let (mut t, now) = (Throttle::default(), Instant::now());
        for _ in 0..5 {
            fail(&mut t, ip(1), now);
        }
        for _ in 0..MAX_HELD_PER_SOURCE {
            t.admit(ip(1), now).unwrap();
        }
        assert_eq!(t.admit(ip(1), now).unwrap_err().retry_after_secs, 8);
    }

    #[test]
    fn at_most_256_sources_are_kept_and_a_newcomer_starts_at_the_cap() {
        let (mut t, start) = (Throttle::default(), Instant::now());
        let source = |n: usize| IpAddr::from([10, 1, (n / 256) as u8, (n % 256) as u8]);
        for n in 0..MAX_SOURCES {
            // Each one failed once, source 0 the longest ago.
            fail(&mut t, source(n), start + Duration::from_millis(n as u64));
        }
        assert_eq!(t.sources.len(), MAX_SOURCES);
        let now = start + Duration::from_secs(1);
        // The map is full: the newcomer starts at the cap and the oldest source is forgotten.
        assert_eq!(fail(&mut t, source(MAX_SOURCES), now).0, MAX_DELAY);
        assert_eq!(t.sources.len(), MAX_SOURCES);
        assert!(t.position(source(0)).is_none());
        assert!(t.position(source(1)).is_some());
        // The forgotten one comes back as a newcomer, at the cap; nothing grew.
        assert_eq!(fail(&mut t, source(0), now).0, MAX_DELAY);
        assert_eq!(t.sources.len(), MAX_SOURCES);
        // A success of a newcomer leaves nothing behind once its request ends.
        let fresh = source(MAX_SOURCES + 1);
        t.admit(fresh, now).unwrap();
        t.success(fresh);
        t.release(fresh, now);
        assert!(t.position(fresh).is_none());
    }

    #[test]
    fn a_source_with_a_request_in_progress_is_never_evicted() {
        let (mut t, now) = (Throttle::default(), Instant::now());
        t.admit(ip(1), now).unwrap();
        for n in 0..MAX_SOURCES {
            let who = IpAddr::from([10, 2, (n / 256) as u8, (n % 256) as u8]);
            fail(&mut t, who, now + Duration::from_millis(1));
        }
        assert!(t.position(ip(1)).is_some());
        assert_eq!(t.sources.len(), MAX_SOURCES);
    }

    #[test]
    fn a_flood_writes_one_row_per_window_and_the_rest_is_counted() {
        let (mut t, start) = (Throttle::default(), Instant::now());
        let notes: Vec<AuditNote> =
            (0..50).map(|n| fail(&mut t, ip(1), start + Duration::from_millis(n * 10)).1).collect();
        assert_eq!(notes[0], AuditNote { summary: None, first: true });
        assert!(notes[1..].iter().all(|note| *note == AuditNote::default()));
        // The first failure after the window collects the 49 that were only counted, and opens
        // the next window.
        let next = fail(&mut t, ip(1), start + AUDIT_WINDOW).1;
        assert_eq!(next, AuditNote { summary: Some(49), first: true });
        // A quiet window has nothing to collect.
        let quiet = fail(&mut t, ip(1), start + AUDIT_WINDOW * 3).1;
        assert_eq!(quiet, AuditNote { summary: None, first: true });
        // Sources do not share windows.
        assert!(fail(&mut t, ip(2), start + AUDIT_WINDOW * 3).1.first);
    }

    #[test]
    fn a_success_collects_the_unwritten_count_once() {
        let (mut t, now) = (Throttle::default(), Instant::now());
        for _ in 0..4 {
            fail(&mut t, ip(1), now);
        }
        t.admit(ip(1), now).unwrap();
        assert_eq!(t.success(ip(1)), Some(3));
        assert_eq!(t.success(ip(1)), None);
        t.release(ip(1), now);
        // The next failure opens a new window at once.
        assert!(fail(&mut t, ip(1), now).1.first);
    }
}
