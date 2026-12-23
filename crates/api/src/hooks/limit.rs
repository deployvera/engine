// SPDX-License-Identifier: FSL-1.1-ALv2
//! How much work the hook listener does for whom, counted in memory with the clock as a parameter.
//! Nobody is known before the signature is checked, so what is counted are calls whose signature
//! was not right (yet): a right one gives its call back. An address that signed rightly in the last
//! day is a forge; it does not share the budget of the unknown ones, so a flood from many addresses
//! cannot shut it out. A forge's address is shared by many repositories, also those of an attacker, so
//! there wrong ones count per workload.

use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::net::{IpAddr, Ipv6Addr};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;

const WINDOW: Duration = Duration::from_secs(60);
/// Calls without a right signature in a window: of one unknown address, of all of them together,
/// and of one address known as a forge for one workload.
const PER_UNKNOWN: u32 = 30;
const UNKNOWN: u32 = 3000;
const PER_FORGE_WORKLOAD: u32 = 30;
/// Workloads with a wrong call one forge's address may have in a window; one more is refused.
const FORGE_WORKLOADS: usize = 300;
/// Accepted pushes of one workload in a window.
const PER_WORKLOAD: u32 = 30;
/// Bodies one address may have in progress; further calls of it wait.
const HELD: usize = 2;
const REMEMBERED: Duration = Duration::from_secs(24 * 3600);
const FORGES: usize = 1000;

/// One customer line has a whole IPv6 `/64`, so its addresses count as one.
pub fn key(address: IpAddr) -> IpAddr {
    match address.to_canonical() {
        IpAddr::V6(v6) => IpAddr::V6(Ipv6Addr::from_bits(v6.to_bits() & (u128::MAX << 64))),
        v4 => v4,
    }
}

struct Caller {
    /// Before the address was known as a forge.
    calls: u32,
    /// Since then, by the hash of the workload's name (a caller may write a very long one).
    forge_calls: HashMap<u64, u32>,
    held: Arc<Semaphore>,
}

/// A call that may be looked at.
pub struct Entered {
    pub forge: bool,
    pub held: Arc<Semaphore>,
}

#[derive(Default)]
pub struct Limits {
    since: Option<Instant>,
    unknown: u32,
    callers: HashMap<IpAddr, Caller>,
    forges: HashMap<IpAddr, Instant>,
    workloads: HashMap<String, u32>,
    hasher: RandomState,
}

impl Limits {
    /// One shared window: when it is over the counting starts again. Only an address with a call in
    /// progress stays, for its `held`.
    fn turn(&mut self, now: Instant) {
        if self.since.is_some_and(|since| now.duration_since(since) < WINDOW) {
            return;
        }
        self.since = Some(now);
        self.unknown = 0;
        self.workloads.clear();
        self.callers.retain(|_, caller| {
            caller.calls = 0;
            caller.forge_calls.clear();
            Arc::strong_count(&caller.held) > 1
        });
        self.forges.retain(|_, seen| now.duration_since(*seen) < REMEMBERED);
    }

    /// A call with a signature that is not checked yet, before anything else is done for it.
    pub fn enter(&mut self, from: IpAddr, workload: &str, now: Instant) -> Option<Entered> {
        self.turn(now);
        let forge = self.forges.contains_key(&from);
        if !forge && self.unknown >= UNKNOWN {
            return None;
        }
        let caller = self.callers.entry(from).or_insert_with(|| Caller {
            calls: 0,
            forge_calls: HashMap::new(),
            held: Arc::new(Semaphore::new(HELD)),
        });
        let (calls, most) = if forge {
            let workload = self.hasher.hash_one(workload);
            let full = caller.forge_calls.len() >= FORGE_WORKLOADS;
            if full && !caller.forge_calls.contains_key(&workload) {
                return None;
            }
            (caller.forge_calls.entry(workload).or_default(), PER_FORGE_WORKLOAD)
        } else {
            (&mut caller.calls, PER_UNKNOWN)
        };
        if *calls >= most {
            return None; // not counted for the others: one address cannot use their budget up
        }
        *calls += 1;
        self.unknown += u32::from(!forge);
        Some(Entered { forge, held: caller.held.clone() })
    }

    /// The signature was right. False when the workload had enough pushes; the call then stays
    /// counted, or one valid secret would buy any number of calls.
    pub fn push(&mut self, from: IpAddr, forge: bool, workload: &str, now: Instant) -> bool {
        self.turn(now);
        let count = self.workloads.entry(workload.to_owned()).or_default();
        *count += 1;
        if *count > PER_WORKLOAD {
            return false;
        }
        if let Some(caller) = self.callers.get_mut(&from) {
            let hash = self.hasher.hash_one(workload);
            if !forge {
                caller.calls = caller.calls.saturating_sub(1);
            } else if let Some(calls) = caller.forge_calls.get_mut(&hash) {
                *calls -= 1;
                if *calls == 0 {
                    caller.forge_calls.remove(&hash); // right ones take no place in the map
                }
            }
        }
        self.unknown = self.unknown.saturating_sub(u32::from(!forge));
        if self.forges.len() >= FORGES
            && !self.forges.contains_key(&from)
            && let Some(oldest) = self.forges.iter().min_by_key(|(_, seen)| **seen).map(|f| *f.0)
        {
            self.forges.remove(&oldest);
        }
        self.forges.insert(from, now);
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(n: u32) -> IpAddr {
        IpAddr::from(n.to_be_bytes())
    }

    #[test]
    fn one_address_is_stopped_before_everyone_and_the_window_ends() {
        let (mut limits, start) = (Limits::default(), Instant::now());
        for _ in 0..PER_UNKNOWN {
            assert!(limits.enter(ip(1), "a", start).is_some());
        }
        for _ in 0..5000 {
            assert!(limits.enter(ip(1), "a", start).is_none());
        }
        assert!(limits.enter(ip(2), "a", start).is_some(), "another address is not affected");
        let passed =
            (3..9000).filter(|n| limits.enter(ip(*n), "a", start).is_some()).count() as u32;
        assert_eq!(passed, UNKNOWN - PER_UNKNOWN - 1);
        assert!(limits.enter(ip(1), "a", start + WINDOW).is_some());
        assert_eq!(limits.callers.len(), 1, "the maps do not grow over time");
    }

    #[test]
    fn a_flood_does_not_shut_a_forge_out() {
        let (mut limits, now) = (Limits::default(), Instant::now());
        let forge = ip(7);
        let first = limits.enter(forge, "a", now).unwrap();
        assert!(!first.forge && limits.push(forge, first.forge, "a", now));
        assert_eq!(limits.unknown, 0, "a right signature uses nothing up");
        let later = now + WINDOW;
        let flood =
            (100..200_000).filter(|n| limits.enter(ip(*n), "a", later).is_some()).count() as u32;
        assert_eq!(flood, UNKNOWN);
        assert!(limits.enter(ip(8), "a", later).is_none(), "the flood used the shared budget up");
        for n in 0..500 {
            let workload = format!("w{n}");
            let entered = limits.enter(forge, &workload, later).expect("the forge has its own");
            assert!(entered.forge && limits.push(forge, true, &workload, later));
        }
        assert!(!limits.enter(forge, "a", later + REMEMBERED).unwrap().forge, "for a day");
    }

    #[test]
    fn wrong_calls_through_a_forge_stop_their_own_workload_only() {
        let (mut limits, now) = (Limits::default(), Instant::now());
        let forge = ip(7);
        assert!(limits.enter(forge, "a", now).is_some() && limits.push(forge, false, "a", now));
        let mut wrong = |workload: &str| limits.enter(forge, workload, now).is_some();
        assert_eq!((0..5000).filter(|_| wrong("x")).count(), 30);
        // Many made-up workloads end as well, and the map with them.
        assert_eq!((0..5000).filter(|n| wrong(&format!("y{n}"))).count(), FORGE_WORKLOADS - 1);
        assert_eq!(limits.callers[&forge].forge_calls.len(), FORGE_WORKLOADS);
        let next = now + WINDOW;
        assert!((0..31).filter(|_| limits.enter(forge, "x", next).is_some()).count() == 30);
        assert!(limits.enter(forge, "a", next).unwrap().forge);
        assert!(limits.push(forge, true, "a", next), "the real pushes go on");
    }

    #[test]
    fn a_valid_secret_does_not_buy_endless_calls() {
        let (mut limits, now) = (Limits::default(), Instant::now());
        let calls = (0..5000)
            .filter(|_| match limits.enter(ip(1), "a", now) {
                Some(entered) => {
                    limits.push(ip(1), entered.forge, "a", now);
                    true
                }
                None => false,
            })
            .count() as u32;
        assert_eq!(calls, PER_WORKLOAD + PER_FORGE_WORKLOAD);
        assert!(limits.push(ip(2), false, "b", now), "another workload has its own limit");
    }

    #[test]
    fn remembered_forges_are_limited() {
        let (mut limits, now) = (Limits::default(), Instant::now());
        for n in 0..=FORGES as u32 {
            let when = now + Duration::from_millis(n.into());
            assert!(limits.push(ip(n), false, &n.to_string(), when));
        }
        assert_eq!(limits.forges.len(), FORGES);
        assert!(!limits.forges.contains_key(&ip(0)), "the oldest went");
    }

    #[test]
    fn a_line_with_many_ipv6_addresses_is_one_address() {
        let of = |text: &str| key(text.parse().unwrap());
        assert_eq!(of("2001:db8:1:2:aaaa::1"), of("2001:db8:1:2:bbbb:1:2:3"));
        assert_ne!(of("2001:db8:1:2::1"), of("2001:db8:1:3::1"));
        assert_eq!(of("::ffff:203.0.113.9"), of("203.0.113.9"));
        assert_ne!(of("203.0.113.8"), of("203.0.113.9"));
    }

    #[tokio::test]
    async fn one_address_holds_two_bodies_also_across_windows() {
        let (mut limits, now) = (Limits::default(), Instant::now());
        let take = |entered: Option<Entered>| entered.unwrap().held.try_acquire_owned();
        let first = take(limits.enter(ip(1), "a", now)).unwrap();
        let _second = take(limits.enter(ip(1), "a", now)).unwrap();
        assert!(take(limits.enter(ip(1), "a", now)).is_err());
        assert!(take(limits.enter(ip(1), "a", now + WINDOW)).is_err(), "still in progress");
        assert!(take(limits.enter(ip(2), "a", now)).is_ok());
        drop(first);
        assert!(take(limits.enter(ip(1), "a", now + WINDOW)).is_ok());
    }
}
