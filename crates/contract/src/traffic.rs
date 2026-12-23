// SPDX-License-Identifier: FSL-1.1-ALv2
//! One hour of one workload's HTTP traffic, as the edge counts it and the admin pages read it
//! (`engine.traffic.data`). No visitor address is in it; paths are stored without their query.

use serde::{Deserialize, Serialize};

/// Upper bounds of the latency histogram, in milliseconds; one more bucket holds the rest.
pub const BOUNDS_MS: [u32; 16] =
    [5, 10, 25, 50, 100, 150, 250, 400, 600, 1000, 1500, 2500, 4000, 6000, 10000, 30000];
pub const MAX_FAILING: usize = 50;
pub const MAX_PATH_BYTES: usize = 120;
/// Days the hourly rows are kept.
pub const KEPT_DAYS: i64 = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Failing {
    pub path: String,
    pub status: u16,
    pub count: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Bucket {
    pub requests: u64,
    pub s2: u64,
    pub s3: u64,
    pub s4: u64,
    pub s5: u64,
    pub bytes: u64,
    pub latency: [u64; BOUNDS_MS.len() + 1],
    pub failing: Vec<Failing>,
}

impl Bucket {
    /// `uri` may carry a query; it is dropped here. A status of 101 (WebSocket) is a connection,
    /// not an answer time, and is left out of the latency.
    pub fn record(&mut self, status: u16, ms: f64, bytes: u64, uri: &str) {
        self.requests += 1;
        self.bytes = self.bytes.saturating_add(bytes);
        match status {
            200..300 => self.s2 += 1,
            300..400 => self.s3 += 1,
            400..500 => self.s4 += 1,
            500.. => self.s5 += 1,
            _ => {}
        }
        if status >= 200 {
            let slot = BOUNDS_MS.iter().position(|b| ms <= f64::from(*b));
            self.latency[slot.unwrap_or(BOUNDS_MS.len())] += 1;
        }
        if status >= 400 {
            let path = uri.split(['?', '#']).next().unwrap_or("");
            let mut end = path.len().min(MAX_PATH_BYTES);
            while !path.is_char_boundary(end) {
                end -= 1;
            }
            self.fail(&path[..end], status, 1);
        }
    }

    /// Bounded: when full, a new server error takes the place of the rarest client error, so a
    /// scanner's 404s cannot hide what is really broken; anything else is not listed.
    fn fail(&mut self, path: &str, status: u16, count: u64) {
        if let Some(found) = self.failing.iter_mut().find(|f| f.status == status && f.path == path)
        {
            found.count += count;
            return;
        }
        let new = Failing { path: path.to_owned(), status, count };
        if self.failing.len() < MAX_FAILING {
            self.failing.push(new);
        } else if status >= 500
            && let Some(rarest) =
                self.failing.iter_mut().filter(|f| f.status < 500).min_by_key(|f| f.count)
        {
            *rarest = new;
        }
    }

    pub fn merge(&mut self, other: &Bucket) {
        self.requests += other.requests;
        self.s2 += other.s2;
        self.s3 += other.s3;
        self.s4 += other.s4;
        self.s5 += other.s5;
        self.bytes = self.bytes.saturating_add(other.bytes);
        for (mine, theirs) in self.latency.iter_mut().zip(other.latency) {
            *mine += theirs;
        }
        for f in &other.failing {
            self.fail(&f.path, f.status, f.count);
        }
    }

    /// The `percent` percentile of the answer time in milliseconds, estimated by placing the
    /// values of a histogram bucket evenly inside it. Above the last bound, that bound is
    /// returned. `None` without any request.
    pub fn percentile(&self, percent: u32) -> Option<f64> {
        let total: u64 = self.latency.iter().sum();
        if total == 0 {
            return None;
        }
        let rank = total as f64 * f64::from(percent) / 100.0;
        let mut below = 0;
        for (slot, count) in self.latency.iter().enumerate() {
            if *count > 0 && (below + count) as f64 >= rank {
                let low = if slot == 0 { 0 } else { BOUNDS_MS[slot - 1] };
                let high = BOUNDS_MS.get(slot).copied().unwrap_or(low);
                let inside = (rank - below as f64) / *count as f64;
                return Some(f64::from(low) + f64::from(high - low) * inside.clamp(0.0, 1.0));
            }
            below += count;
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_come_from_the_histogram() {
        let mut bucket = Bucket::default();
        assert_eq!(bucket.percentile(50), None);
        for _ in 0..90 {
            bucket.record(200, 8.0, 10, "/");
        }
        for _ in 0..10 {
            bucket.record(200, 900.0, 10, "/");
        }
        // 90 of 100 lie in (5, 10]: the 50th is 50/90 of the way through it.
        assert!((bucket.percentile(50).unwrap() - (5.0 + 5.0 * 50.0 / 90.0)).abs() < 1e-9);
        // The 95th is half way through (600, 1000].
        assert!((bucket.percentile(95).unwrap() - 800.0).abs() < 1e-9);
        let mut slow = Bucket::default();
        slow.record(200, 99_999.0, 0, "/");
        assert_eq!(slow.percentile(95), Some(30000.0));
    }

    #[test]
    fn statuses_are_counted_and_failing_paths_are_bounded_without_queries() {
        let mut bucket = Bucket::default();
        bucket.record(101, 3_600_000.0, 0, "/ws");
        bucket.record(404, 1.0, 5, "/x?token=secret");
        assert_eq!((bucket.requests, bucket.s4, bucket.latency.iter().sum::<u64>()), (2, 1, 1));
        assert_eq!(bucket.failing[0].path, "/x");
        for i in 0..200 {
            bucket.record(404, 1.0, 0, &format!("/scan{i}"));
        }
        assert_eq!(bucket.failing.len(), MAX_FAILING);
        bucket.record(500, 1.0, 0, &"ğ".repeat(200));
        let broken = bucket.failing.iter().find(|f| f.status == 500).unwrap();
        assert!(broken.path.len() <= MAX_PATH_BYTES);
        let mut twice = bucket.clone();
        twice.merge(&bucket);
        assert_eq!(twice.requests, bucket.requests * 2);
        assert_eq!(twice.failing.len(), MAX_FAILING);
    }
}
