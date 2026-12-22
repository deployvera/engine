// SPDX-License-Identifier: FSL-1.1-ALv2
//! Facts about the host itself for the admin "Sunucu" page, and the two maintenance commands.
//!
//! Collected about once a minute while an admin page is open, from `/proc`, `df`, `docker info`,
//! `docker system df` and `systemctl is-active`. Every command has a fixed argument list (the one
//! value that comes from outside, Docker's root directory, is checked before it reaches `df`) and a
//! timeout. Nothing here can fail the controller: what cannot be read stays empty or `unknown`.

use contract::host::{DfRow, Disk, Facts, Unit};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
const PRUNE_TIMEOUT: Duration = Duration::from_secs(600);
/// Units whose state the page shows.
const UNITS: [&str; 7] = [
    "engine-controller",
    "engine-api",
    "engine-edge",
    "engine-edge-firewall.timer",
    "engine.target",
    "docker",
    "tailscaled",
];

fn capped(text: &str, max: usize) -> String {
    text.chars().filter(|c| !c.is_control()).take(max).collect()
}

/// Standard output of a command, `None` when it failed, timed out or is missing.
async fn run(program: &str, args: &[&str], timeout: Duration) -> Option<String> {
    run_checked(program, args, timeout, true).await
}

/// With `require_success` false the output counts whatever the exit status (`systemctl is-active`
/// exits non-zero for an inactive unit but still names the state).
async fn run_checked(
    program: &str,
    args: &[&str],
    timeout: Duration,
    require_success: bool,
) -> Option<String> {
    let child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = tokio::time::timeout(timeout, child).await.ok()?.ok()?;
    (output.status.success() || !require_success)
        .then(|| String::from_utf8_lossy(&output.stdout).into_owned())
}

pub fn parse_uptime(text: &str) -> u64 {
    text.split_whitespace().next().and_then(|s| s.parse::<f64>().ok()).map_or(0, |s| s as u64)
}

pub fn parse_loadavg(text: &str) -> [f64; 3] {
    let mut load = [0.0; 3];
    for (slot, part) in load.iter_mut().zip(text.split_whitespace()) {
        *slot = part.parse().unwrap_or(0.0);
    }
    load
}

/// `(MemTotal, MemAvailable, SwapTotal, SwapFree)` in bytes.
pub fn parse_meminfo(text: &str) -> (u64, u64, u64, u64) {
    let kb = |key: &str| {
        text.lines()
            .find_map(|line| {
                line.strip_prefix(key)?
                    .trim_start_matches(':')
                    .split_whitespace()
                    .next()?
                    .parse::<u64>()
                    .ok()
            })
            .unwrap_or(0)
            * 1024
    };
    (kb("MemTotal"), kb("MemAvailable"), kb("SwapTotal"), kb("SwapFree"))
}

/// `df -P -B1` output: the mount point is the last field, size and used the 2nd and 3rd.
pub fn parse_df(text: &str) -> Vec<Disk> {
    let mut disks: Vec<Disk> = Vec::new();
    for line in text.lines().skip(1) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 6 {
            continue;
        }
        let (Ok(size), Ok(used)) = (fields[1].parse(), fields[2].parse()) else { continue };
        let mount = capped(fields[5..].join(" ").as_str(), 120);
        if !disks.iter().any(|disk| disk.mount == mount) {
            disks.push(Disk { mount, size, used });
        }
    }
    disks
}

/// Lines of `docker system df --format '{{json .}}'`.
pub fn parse_docker_df(text: &str) -> Vec<DfRow> {
    text.lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .map(|row| {
            let field = |key: &str| capped(row[key].as_str().unwrap_or(""), 60);
            DfRow {
                kind: field("Type"),
                count: field("TotalCount"),
                size: field("Size"),
                reclaimable: field("Reclaimable"),
            }
        })
        .collect()
}

/// `docker info --format '{{.ServerVersion}}|{{.DockerRootDir}}'`.
pub fn parse_docker_info(text: &str) -> (String, Option<String>) {
    let (version, root) = text.trim().split_once('|').unwrap_or((text.trim(), ""));
    let safe = !root.is_empty()
        && root.starts_with('/')
        && root.chars().all(|c| c.is_ascii_alphanumeric() || "/_.-".contains(c));
    (capped(version, 40), safe.then(|| root.to_owned()))
}

async fn proc(path: &str) -> String {
    tokio::fs::read_to_string(path).await.unwrap_or_default().trim().to_owned()
}

/// Age of the newest regular file of the backup directory, in seconds.
async fn backup_age(dir: &str) -> Option<u64> {
    let mut entries = tokio::fs::read_dir(dir).await.ok()?;
    let mut newest = None;
    while let Ok(Some(entry)) = entries.next_entry().await {
        let Ok(meta) = entry.metadata().await else { continue };
        if meta.is_file() {
            newest = newest.max(meta.modified().ok());
        }
    }
    std::time::SystemTime::now().duration_since(newest?).ok().map(|age| age.as_secs())
}

/// `df -P -B1` of the Docker root directory (the disk the build guard measures); `None` when
/// Docker or `df` does not answer, or the root is not a plain absolute path.
pub async fn docker_root_df() -> Option<String> {
    let info = run(
        "docker",
        &["info", "--format", "{{.ServerVersion}}|{{.DockerRootDir}}"],
        COMMAND_TIMEOUT,
    )
    .await?;
    let root = parse_docker_info(&info).1?;
    df(&root).await
}

pub(crate) async fn df(path: &str) -> Option<String> {
    run("df", &["-P", "-B1", path], COMMAND_TIMEOUT).await
}

pub async fn collect() -> Facts {
    let (total, available, swap_total, swap_free) = parse_meminfo(&proc("/proc/meminfo").await);
    let info = run(
        "docker",
        &["info", "--format", "{{.ServerVersion}}|{{.DockerRootDir}}"],
        COMMAND_TIMEOUT,
    )
    .await;
    let (docker_version, root) = parse_docker_info(info.as_deref().unwrap_or(""));
    let mut df_args = vec!["-P", "-B1", "/"];
    if let Some(root) = root.as_deref() {
        df_args.push(root);
    }
    let disks =
        run("df", &df_args, COMMAND_TIMEOUT).await.map(|out| parse_df(&out)).unwrap_or_default();
    let docker_df = run("docker", &["system", "df", "--format", "{{json .}}"], COMMAND_TIMEOUT)
        .await
        .map(|out| parse_docker_df(&out))
        .unwrap_or_default();
    let mut units = Vec::new();
    for name in UNITS {
        let state = run_checked("systemctl", &["is-active", name], COMMAND_TIMEOUT, false).await;
        let state = match state {
            Some(text) if !text.trim().is_empty() => capped(text.trim(), 20),
            _ => "unknown".to_owned(),
        };
        units.push(Unit { name: name.to_owned(), state });
    }
    let backup = match std::env::var("ENGINE_BACKUP_DIR") {
        Ok(dir) => backup_age(&dir).await,
        Err(_) => None,
    };
    Facts {
        collected_epoch: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()),
        hostname: capped(&proc("/proc/sys/kernel/hostname").await, 80),
        kernel: capped(&proc("/proc/sys/kernel/osrelease").await, 80),
        uptime_secs: parse_uptime(&proc("/proc/uptime").await),
        load: parse_loadavg(&proc("/proc/loadavg").await),
        cpus: std::thread::available_parallelism()
            .map_or(1, |n| u32::try_from(n.get()).unwrap_or(1)),
        mem_total: total,
        mem_available: available,
        swap_total,
        swap_free,
        disks,
        docker_version,
        docker_df,
        units,
        backup_age_secs: backup,
    }
}

/// The two maintenance commands, nothing else: build cache older than 24 hours, and dangling images.
/// Returns Docker's last line of output ("Total reclaimed space: ...").
pub async fn maintenance(action: &str) -> Result<String, String> {
    let args: &[&str] = match action {
        "prune-builder" => &["builder", "prune", "--force", "--filter", "until=24h"],
        "prune-images" => &["image", "prune", "--force"],
        other => return Err(format!("unknown maintenance action {other:?}")),
    };
    let out =
        run("docker", args, PRUNE_TIMEOUT).await.ok_or("the docker command failed or timed out")?;
    Ok(capped(out.lines().rev().find(|line| !line.trim().is_empty()).unwrap_or("done"), 200))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_files_are_parsed() {
        assert_eq!(parse_uptime("12345.67 9999.1\n"), 12345);
        assert_eq!(parse_loadavg("0.52 0.40 0.31 1/234 5678\n"), [0.52, 0.40, 0.31]);
        let mem = "MemTotal:       16000 kB\nMemFree: 1 kB\nMemAvailable:    8000 kB\nSwapTotal: 2000 kB\nSwapFree: 1500 kB\n";
        assert_eq!(parse_meminfo(mem), (16000 * 1024, 8000 * 1024, 2000 * 1024, 1500 * 1024));
        assert_eq!(parse_meminfo(""), (0, 0, 0, 0));
    }

    #[test]
    fn df_and_docker_output_are_parsed() {
        let df = "Filesystem 1-blocks Used Available Capacity Mounted on\n\
                  /dev/sda1 1000 400 600 40% /\n/dev/sda1 1000 400 600 40% /\n\
                  /dev/sdb1 5000 100 4900 2% /var/lib/my docker\nbroken line\n";
        let disks = parse_df(df);
        assert_eq!(disks.len(), 2, "duplicate mounts collapse");
        assert_eq!((disks[0].mount.as_str(), disks[0].size, disks[0].used), ("/", 1000, 400));
        assert_eq!(disks[1].mount, "/var/lib/my docker");
        let rows = parse_docker_df(
            "{\"Type\":\"Images\",\"TotalCount\":\"12\",\"Size\":\"3.4GB\",\"Reclaimable\":\"1.2GB (35%)\"}\nnot json\n",
        );
        assert_eq!(
            rows,
            [DfRow {
                kind: "Images".into(),
                count: "12".into(),
                size: "3.4GB".into(),
                reclaimable: "1.2GB (35%)".into()
            }]
        );
        assert_eq!(
            parse_docker_info("27.3.1|/var/lib/docker\n"),
            ("27.3.1".to_owned(), Some("/var/lib/docker".to_owned()))
        );
        assert_eq!(
            parse_docker_info("27.3.1|/x; rm -rf /").1,
            None,
            "an odd root directory never reaches df"
        );
    }

    #[tokio::test]
    async fn only_the_two_maintenance_actions_exist() {
        assert!(maintenance("prune-volumes").await.is_err());
        assert!(maintenance("system-prune").await.is_err());
        assert!(maintenance("restart").await.is_err());
    }
}
