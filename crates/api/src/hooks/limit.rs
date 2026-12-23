// SPDX-License-Identifier: FSL-1.1-ALv2
//! How often the hook listener does any work: counters per minute, in memory, with the clock as a
//! parameter.

use std::collections::HashMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};

const WINDOW: Duration = Duration::from_secs(60);
/// Calls of one address, of everyone together, and accepted pushes of one workload in a window.
const PER_CALLER: u32 = 30;
const TOTAL: u32 = 600;
const PER_WORKLOAD: u32 = 30;

#[derive(Default)]
pub struct Limits {
    since: Option<Instant>,
    total: u32,
    callers: HashMap<IpAddr, u32>,
    workloads: HashMap<String, u32>,
}

impl Limits {
    /// One shared window: when it is over everything starts again, so the maps hold at most
    /// [`TOTAL`] entries.
    fn turn(&mut self, now: Instant) {
        if self.since.is_none_or(|since| now.duration_since(since) >= WINDOW) {
            *self = Self { since: Some(now), ..Self::default() };
        }
    }

    /// Any call, before its body is read.
    pub fn call(&mut self, from: IpAddr, now: Instant) -> bool {
        self.turn(now);
        if self.total >= TOTAL {
            return false;
        }
        let count = self.callers.entry(from).or_default();
        if *count >= PER_CALLER {
            return false; // not counted in the total: one caller cannot use it up
        }
        *count += 1;
        self.total += 1;
        true
    }

    /// A call whose signature was right.
    pub fn push(&mut self, workload: &str, now: Instant) -> bool {
        self.turn(now);
        let count = self.workloads.entry(workload.to_owned()).or_default();
        *count += 1;
        *count <= PER_WORKLOAD
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_caller_is_stopped_before_everyone_and_the_window_ends() {
        let mut limits = Limits::default();
        let start = Instant::now();
        let ip = |n: u32| IpAddr::from(n.to_be_bytes());
        for _ in 0..PER_CALLER {
            assert!(limits.call(ip(1), start));
        }
        for _ in 0..5000 {
            assert!(!limits.call(ip(1), start));
        }
        assert!(limits.call(ip(2), start), "another caller is not affected");
        let passed = (3..5000).filter(|n| limits.call(ip(*n), start)).count() as u32;
        assert_eq!(passed, TOTAL - PER_CALLER - 1);
        assert!(limits.callers.len() <= TOTAL as usize);
        assert!(limits.call(ip(1), start + WINDOW));
    }

    #[test]
    fn a_workload_has_its_own_limit() {
        let (mut limits, now) = (Limits::default(), Instant::now());
        assert!((0..PER_WORKLOAD).all(|_| limits.push("a", now)));
        assert!(!limits.push("a", now) && limits.push("b", now));
    }
}
