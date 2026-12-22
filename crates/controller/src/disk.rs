// SPDX-License-Identifier: AGPL-3.0-only
//! The disk budget of the node (docs/multi-node.md, section 7): how much room the Docker root has,
//! whether a build may start, and the warning for a large image.

use crate::facts;
use std::sync::atomic::{AtomicBool, Ordering};

const GIB: u64 = 1 << 30;
/// A release log line is added for an image larger than this.
const LARGE_IMAGE_BYTES: i64 = 1 << 30;

/// Total and free bytes of the file system that holds Docker's root directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Space {
    pub total: u64,
    pub free: u64,
}

/// What the free space allows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Fine,
    /// Below the warning level: builds run, and the release log says so.
    Low,
    /// Below the floor: no new build starts.
    Refuse,
}

/// `min` and `warn` are byte counts; a `min` of 0 turns the refusal off, and `warn` below `min` is
/// the same as `min`.
pub fn verdict(free: u64, min: u64, warn: u64) -> Verdict {
    if min > 0 && free < min {
        Verdict::Refuse
    } else if free < warn.max(min) {
        Verdict::Low
    } else {
        Verdict::Fine
    }
}

fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / GIB as f64)
}

/// The release-log line for a verdict (`None` when all is well). Numbers only: no path, no name.
pub fn message(verdict: Verdict, free: u64, min: u64, warn: u64) -> Option<String> {
    match verdict {
        Verdict::Fine => None,
        Verdict::Low => Some(format!(
            "WARNING: low disk space: {} free on the Docker root (warning below {}, builds are refused below {})",
            gib(free),
            gib(warn),
            gib(min)
        )),
        Verdict::Refuse => Some(format!(
            "build refused: {} free on the Docker root, below the {} floor (ENGINE_MIN_FREE_GB); free some space and deploy again",
            gib(free),
            gib(min)
        )),
    }
}

/// A line for the release log when the built image is large.
pub fn image_warning(bytes: Option<i64>) -> Option<String> {
    let bytes = bytes.filter(|bytes| *bytes > LARGE_IMAGE_BYTES)?;
    Some(format!(
        "WARNING: the image is {} (over {}); it stays on the node until it is pruned, so large images use up disk quickly",
        gib(u64::try_from(bytes).unwrap_or(0)),
        gib(LARGE_IMAGE_BYTES.unsigned_abs())
    ))
}

/// Total and free bytes from `df -P -B1 <dir>` output: the last line's size and available columns.
pub fn parse_space(df: &str) -> Option<Space> {
    let fields: Vec<&str> =
        df.lines().rev().find(|line| !line.trim().is_empty())?.split_whitespace().collect();
    if fields.len() < 6 {
        return None;
    }
    Some(Space { total: fields[1].parse().ok()?, free: fields[3].parse().ok()? })
}

/// The Docker root's free space, or `None` when it cannot be read: a failure never blocks a build
/// and is logged once until the next success (so a host without `df` does not fill the log).
pub async fn measure() -> Option<Space> {
    static FAILING: AtomicBool = AtomicBool::new(false);
    let space = facts::docker_root_df().await.as_deref().and_then(parse_space);
    match space {
        Some(_) => FAILING.store(false, Ordering::Relaxed),
        None if !FAILING.swap(true, Ordering::Relaxed) => {
            eprintln!(
                "cannot measure the free disk space of the Docker root; builds are not held back"
            );
        }
        None => {}
    }
    space
}

/// Refreshes the `local` node row: the disk of the Docker root and the time. A failure is logged
/// and the next tick tries again.
pub async fn refresh_node(client: &tokio_postgres::Client) {
    let space = measure().await;
    let bytes = |value: u64| i64::try_from(value).ok();
    let (total, free) = (space.and_then(|s| bytes(s.total)), space.and_then(|s| bytes(s.free)));
    match contract::store::touch_node(client, crate::config::LOCAL_NODE, total, free).await {
        Ok(true) => {}
        Ok(false) => {
            eprintln!("node record {} not found (run engine-migrate)", crate::config::LOCAL_NODE)
        }
        Err(error) => eprintln!("cannot refresh the node record: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_floor_refuses_and_the_warning_level_only_warns() {
        let (min, warn) = (15 * GIB, 25 * GIB);
        assert_eq!(verdict(30 * GIB, min, warn), Verdict::Fine);
        assert_eq!(verdict(25 * GIB, min, warn), Verdict::Fine, "the level itself is fine");
        assert_eq!(verdict(25 * GIB - 1, min, warn), Verdict::Low);
        assert_eq!(verdict(15 * GIB, min, warn), Verdict::Low, "the floor itself still builds");
        assert_eq!(verdict(15 * GIB - 1, min, warn), Verdict::Refuse);
        assert_eq!(verdict(0, min, warn), Verdict::Refuse);
        // The floor off: never refuse, still warn. A warning below the floor counts as the floor.
        assert_eq!(verdict(0, 0, warn), Verdict::Low);
        assert_eq!(
            verdict(15 * GIB, min, 10 * GIB),
            Verdict::Fine,
            "no warning band below the floor"
        );
        assert_eq!(verdict(15 * GIB - 1, min, 10 * GIB), Verdict::Refuse);
    }

    #[test]
    fn messages_name_the_numbers_and_nothing_else() {
        assert_eq!(message(Verdict::Fine, GIB, GIB, GIB), None);
        let refused = message(Verdict::Refuse, 3 * GIB, 15 * GIB, 25 * GIB).unwrap();
        assert!(refused.contains("3.0 GiB") && refused.contains("15.0 GiB"), "{refused}");
        assert!(refused.contains("ENGINE_MIN_FREE_GB") && !refused.contains('/'), "{refused}");
        let low = message(Verdict::Low, 20 * GIB, 15 * GIB, 25 * GIB).unwrap();
        assert!(low.starts_with("WARNING") && low.contains("25.0 GiB"), "{low}");
    }

    #[test]
    fn only_an_image_over_one_gib_is_reported() {
        assert_eq!(image_warning(None), None);
        assert_eq!(image_warning(Some(1 << 30)), None, "exactly 1 GiB is not over");
        let line = image_warning(Some((3 << 30) / 2)).unwrap();
        assert!(line.starts_with("WARNING") && line.contains("1.5 GiB"), "{line}");
    }

    #[test]
    fn df_output_gives_total_and_available() {
        let df = "Filesystem 1-blocks Used Available Capacity Mounted on\n\
                  /dev/vda1 200000000000 148000000000 42000000000 78% /var/lib/docker\n";
        assert_eq!(parse_space(df), Some(Space { total: 200_000_000_000, free: 42_000_000_000 }));
        assert_eq!(parse_space(""), None);
        assert_eq!(
            parse_space("Filesystem 1-blocks Used Available Capacity Mounted on\nshort line\n"),
            None
        );
        assert_eq!(parse_space("a b c d e f\n"), None, "not numbers");
    }
}
