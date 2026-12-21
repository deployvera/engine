// SPDX-License-Identifier: AGPL-3.0-only
//! Per-node admission: a workload that would push the memory limits of a node's running
//! workloads past the node's capacity is refused with 409 instead of being started and killed by
//! the kernel later.
//!
//! The node is the host the engine runs on (workloads with `node_id` NULL, or the same node id).
//! Memory limits are hard, so they are summed against the node's memory minus a reserve. CPU
//! limits are shares that rarely all burn at once, so they may be overcommitted. A workload
//! without a memory limit counts as the controller's default (`ENGINE_DEFAULT_MEMORY_MB`); one
//! without a CPU limit counts as zero. Only workloads with `replicas > 0` count.
//!
//! Limits (environment of `engine-api`):
//! - `ENGINE_NODE_MEMORY_MB`: node capacity; default is the host's memory (`/proc/meminfo`) minus
//!   `ENGINE_NODE_MEMORY_RESERVE_MB` (default 1024). Without either (not Linux) memory is not
//!   checked.
//! - `ENGINE_NODE_CPUS` (default: the CPUs this process may use) times `ENGINE_NODE_CPU_OVERCOMMIT`
//!   (default 4) is the CPU capacity.
//!
//! Shrinking or leaving a workload as it is never fails, even on a node that is already over.
//! The check and the write run under one lock of this process; two API processes would need a
//! database lock instead (one API per engine today).

use crate::error::ApiError;
use contract::model::Spec;
use tokio_postgres::Client;

const DEFAULT_RESERVE_MB: u64 = 1024;
const DEFAULT_OVERCOMMIT: f64 = 4.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct NodeLimits {
    memory_mb: Option<u64>,
    cpus: Option<f64>,
    /// What a workload without `limits.memory_mb` counts as (the controller applies this default).
    default_memory_mb: u64,
}

/// What a workload asks of its node while it runs.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Footprint {
    pub memory_mb: u64,
    pub cpus: f64,
}

fn env_number<T: std::str::FromStr>(name: &str) -> Result<Option<T>, String> {
    match std::env::var(name) {
        Ok(value) => value.trim().parse().map(Some).map_err(|_| format!("{name} must be a number")),
        Err(_) => Ok(None),
    }
}

fn host_memory_mb() -> Option<u64> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    let kb: u64 = meminfo.lines().find_map(|line| {
        line.strip_prefix("MemTotal:")?.trim().strip_suffix("kB")?.trim().parse().ok()
    })?;
    Some(kb / 1024)
}

impl NodeLimits {
    pub fn from_env() -> Result<Self, String> {
        let reserve = env_number("ENGINE_NODE_MEMORY_RESERVE_MB")?.unwrap_or(DEFAULT_RESERVE_MB);
        let memory_mb = match env_number("ENGINE_NODE_MEMORY_MB")? {
            Some(mb) => Some(mb),
            None => host_memory_mb().map(|total| total.saturating_sub(reserve)),
        };
        let cpus = env_number::<f64>("ENGINE_NODE_CPUS")?
            .or_else(|| std::thread::available_parallelism().ok().map(|n| n.get() as f64));
        let overcommit =
            env_number::<f64>("ENGINE_NODE_CPU_OVERCOMMIT")?.unwrap_or(DEFAULT_OVERCOMMIT).max(1.0);
        Ok(Self {
            memory_mb,
            cpus: cpus.map(|cpus| cpus * overcommit),
            default_memory_mb: env_number("ENGINE_DEFAULT_MEMORY_MB")?.unwrap_or(512u64).max(16),
        })
    }

    /// Explicit capacity (memory in MiB, CPUs including overcommit); `None` is unchecked.
    pub fn new(memory_mb: Option<u64>, cpus: Option<f64>) -> Self {
        Self { memory_mb, cpus, default_memory_mb: 512 }
    }

    /// The footprint of a workload with this spec while it runs.
    pub fn footprint(&self, spec: &Spec) -> Footprint {
        Footprint {
            memory_mb: spec.limits.memory_mb.unwrap_or(self.default_memory_mb),
            cpus: spec.limits.cpus.unwrap_or(0.0),
        }
    }

    /// `used`: what the other running workloads of the node hold; `before` and `after`: this
    /// workload's footprint (zero when stopped or new) before and after the change.
    pub fn check(
        &self,
        used: Footprint,
        before: Footprint,
        after: Footprint,
    ) -> Result<(), String> {
        if let Some(max) = self.memory_mb
            && after.memory_mb > before.memory_mb
            && used.memory_mb + after.memory_mb > max
        {
            return Err(format!(
                "the node's memory limits are full: other workloads hold {} MiB, this one needs \
                 {} MiB, the node allows {max} MiB (ENGINE_NODE_MEMORY_MB)",
                used.memory_mb, after.memory_mb
            ));
        }
        if let Some(max) = self.cpus
            && after.cpus > before.cpus
            && used.cpus + after.cpus > max
        {
            return Err(format!(
                "the node's CPU limits are full: other workloads hold {:.2} CPUs, this one needs \
                 {:.2}, the node allows {max:.2} including overcommit (ENGINE_NODE_CPUS, \
                 ENGINE_NODE_CPU_OVERCOMMIT)",
                used.cpus, after.cpus
            ));
        }
        Ok(())
    }

    /// Reads what the other running workloads of `node_id` hold and checks the change.
    pub async fn admit(
        &self,
        client: &Client,
        id: &str,
        node_id: Option<&str>,
        before: Footprint,
        after: Footprint,
    ) -> Result<(), ApiError> {
        let default = i64::try_from(self.default_memory_mb).unwrap_or(i64::MAX);
        let row = client
            .query_one(
                "SELECT COALESCE(SUM(COALESCE((spec->'limits'->>'memory_mb')::bigint, $3)), 0)::bigint,
                        COALESCE(SUM(COALESCE((spec->'limits'->>'cpus')::float8, 0)), 0)::float8
                 FROM engine.workloads
                 WHERE id <> $1 AND replicas > 0 AND node_id IS NOT DISTINCT FROM $2",
                &[&id, &node_id, &default],
            )
            .await?;
        let used = Footprint {
            memory_mb: u64::try_from(row.get::<_, i64>(0)).unwrap_or(0),
            cpus: row.get(1),
        };
        self.check(used, before, after).map_err(ApiError::conflict)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fp(memory_mb: u64, cpus: f64) -> Footprint {
        Footprint { memory_mb, cpus }
    }

    #[test]
    fn memory_is_a_hard_sum_against_the_node() {
        let node = NodeLimits::new(Some(1000), None);
        assert!(node.check(fp(500, 0.0), fp(0, 0.0), fp(500, 0.0)).is_ok());
        let error = node.check(fp(500, 0.0), fp(0, 0.0), fp(501, 0.0)).unwrap_err();
        assert!(error.contains("memory") && error.contains("ENGINE_NODE_MEMORY_MB"), "{error}");
    }

    #[test]
    fn cpu_may_be_overcommitted_up_to_the_capacity_given() {
        let node = NodeLimits::new(None, Some(8.0));
        assert!(node.check(fp(0, 6.0), fp(0, 0.0), fp(0, 2.0)).is_ok());
        assert!(node.check(fp(0, 6.0), fp(0, 0.0), fp(0, 2.5)).unwrap_err().contains("CPU"));
    }

    #[test]
    fn a_node_that_is_already_over_still_lets_a_workload_shrink_or_stay() {
        let node = NodeLimits::new(Some(1000), Some(4.0));
        let used = fp(1500, 9.0);
        assert!(node.check(used, fp(600, 2.0), fp(300, 1.0)).is_ok());
        assert!(node.check(used, fp(600, 2.0), fp(600, 2.0)).is_ok());
        assert!(node.check(used, fp(600, 2.0), fp(700, 2.0)).is_err());
    }

    #[test]
    fn unlimited_cpu_counts_nothing_and_unknown_capacity_checks_nothing() {
        let node = NodeLimits::new(None, None);
        assert!(node.check(fp(u32::MAX.into(), 1e9), fp(0, 0.0), fp(65536, 64.0)).is_ok());
        let spec = Spec::default();
        assert_eq!(NodeLimits::new(None, None).footprint(&spec), fp(512, 0.0));
    }
}
