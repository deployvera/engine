// SPDX-License-Identifier: FSL-1.1-ALv2
//! The shared resource pool of a customer's service (`spec.cgroup_parent`): a systemd slice that
//! the platform makes on the host, with the plan's memory and CPU limit for everything inside.
//!
//! Docker does not complain about a slice nobody made: systemd creates it on the spot, without
//! limits. So the engine reads the limits back from the cgroup tree before it starts anything in
//! a pool ([`check`]) and refuses when they are not there.

use crate::runtime::Runtime;
use contract::store::Error;
use std::collections::BTreeMap;
use std::path::Path;
use tokio_postgres::Client;

pub const CGROUP_ROOT: &str = "/sys/fs/cgroup";
/// systemd.slice(5): dashes in a slice's name are its path, so `deployvera-dvX.slice` is located
/// within `deployvera.slice`.
const PARENT: &str = "deployvera.slice";

/// Does the slice exist, with a memory and a CPU limit? `root` is where cgroup v2 is mounted.
pub fn check(root: &Path, slice: &str) -> Result<(), String> {
    if !contract::model::valid_cgroup_parent(slice) {
        return Err(format!("{slice:?} is not a resource pool"));
    }
    for (file, what) in [("memory.max", "memory"), ("cpu.max", "CPU")] {
        let limit = std::fs::read_to_string(root.join(PARENT).join(slice).join(file))
            .map_err(|error| format!("the resource pool {slice} is not on this host: {error}"))?;
        // `memory.max` is one word, `cpu.max` is "<quota> <period>"; no limit reads `max`.
        if !limit.split_whitespace().next().is_some_and(|word| word.parse::<u64>().is_ok()) {
            return Err(format!("the resource pool {slice} has no {what} limit"));
        }
    }
    Ok(())
}

/// Looks at the pools of the workloads that should run and prints what changed since `known`
/// (workload -> what is wrong). Containers that run already are not stopped: after a reboot Docker
/// may start them before the platform has written the limits again.
pub async fn watch<R: Runtime>(
    client: &Client,
    runtime: &R,
    known: &mut BTreeMap<String, String>,
) -> Result<(), Error> {
    let rows = client
        .query(
            "SELECT id, spec->>'cgroup_parent' FROM engine.workloads
             WHERE replicas > 0 AND spec->>'cgroup_parent' IS NOT NULL",
            &[],
        )
        .await?;
    let mut now = BTreeMap::new();
    for row in rows {
        let (id, slice): (String, String) = (row.get(0), row.get(1));
        if let Err(error) = runtime.check_pool(&slice).await {
            now.insert(id, error);
        }
    }
    for (id, error) in now.iter().filter(|(id, error)| known.get(*id) != Some(*error)) {
        eprintln!("WARNING: {id} runs without its shared limit: {error}");
    }
    for id in known.keys().filter(|id| !now.contains_key(*id)) {
        eprintln!("{id}: its resource pool is in order");
    }
    *known = now;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SLICE: &str = "deployvera-dv0123456789abcdef0123456789abcdef.slice";

    #[test]
    fn a_pool_counts_only_with_a_memory_and_a_cpu_limit() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("deployvera.slice").join(SLICE);
        assert!(check(root.path(), SLICE).unwrap_err().contains("not on this host"));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(check(root.path(), SLICE).is_err(), "a directory without limit files");
        let set = |memory: &str, cpu: &str| {
            std::fs::write(dir.join("memory.max"), memory).unwrap();
            std::fs::write(dir.join("cpu.max"), cpu).unwrap();
            check(root.path(), SLICE)
        };
        assert!(set("max\n", "max 100000\n").unwrap_err().contains("no memory limit"));
        assert!(set("1073741824\n", "max 100000\n").unwrap_err().contains("no CPU limit"));
        assert!(set("max\n", "100000 100000\n").unwrap_err().contains("no memory limit"));
        assert!(set("", "").is_err());
        assert_eq!(set("1073741824\n", "100000 100000\n"), Ok(()));
        assert!(check(root.path(), "../deployvera.slice").is_err());
    }
}
