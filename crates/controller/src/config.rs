// SPDX-License-Identifier: AGPL-3.0-only

use builder::{DEFAULT_RAILPACK_FRONTEND, Tools};
use std::path::PathBuf;
use std::time::Duration;

/// Resource and retention rules. The defaults keep a single host's disk and memory bounded.
#[derive(Debug, Clone)]
pub struct Policy {
    /// Memory limit of a container whose workload sets none, in MiB.
    pub default_memory_mb: u64,
    pub pids_limit: i64,
    /// Releases per workload whose image is kept (the live one, and what a rollback needs).
    pub keep_images: i64,
    /// Releases per workload that keep their build and deploy log.
    pub keep_release_logs: i64,
    pub audit_retention_days: i32,
    /// Build cache kept on the Docker host, in MB.
    pub build_cache_mb: u64,
    /// Cleanup of images, logs and audit entries runs at most this often.
    pub housekeeping: Duration,
    /// A release job that has not finished after this long is reported once in the log
    /// (`ENGINE_STUCK_MINUTES`); nothing is cancelled.
    pub stuck_after: Duration,
    /// A shadow build is skipped (`skipped_busy`) while the host's one-minute load average is above
    /// this (`ENGINE_SHADOW_MAX_LOAD`); 0 turns the check off. Default: 70% of the CPUs.
    pub shadow_max_load: f64,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            default_memory_mb: 512,
            pids_limit: 512,
            keep_images: 3,
            keep_release_logs: 50,
            audit_retention_days: 365,
            build_cache_mb: 5_120,
            housekeeping: Duration::from_secs(3600),
            stuck_after: Duration::from_secs(10 * 60),
            shadow_max_load: 0.0,
        }
    }
}

#[derive(Debug, Clone)]
pub struct Config {
    pub database_url: String,
    /// Where sources are checked out and built; build directories are removed afterwards.
    pub work_dir: PathBuf,
    /// Builds that may run at the same time.
    pub build_concurrency: usize,
    /// Full re-evaluation interval; `NOTIFY` is lossy, so this is the safety net.
    pub resync: Duration,
    pub tools: Tools,
    pub policy: Policy,
}

fn shadow_max_load() -> Result<f64, String> {
    match std::env::var("ENGINE_SHADOW_MAX_LOAD") {
        Ok(value) => value
            .parse::<f64>()
            .ok()
            .filter(|load| load.is_finite() && *load >= 0.0)
            .ok_or_else(|| "ENGINE_SHADOW_MAX_LOAD must be a number of 0 or more".to_owned()),
        Err(_) => {
            let cpus = std::thread::available_parallelism().map_or(1, usize::from);
            Ok(cpus as f64 * 0.7)
        }
    }
}

fn number(name: &str, default: u64) -> Result<u64, String> {
    match std::env::var(name) {
        Ok(value) => value.parse().map_err(|_| format!("{name} must be a whole number")),
        Err(_) => Ok(default),
    }
}

impl Config {
    /// Reads the configuration from the environment (see `main.rs` for the variables).
    pub fn from_env() -> Result<Self, String> {
        let database_url = std::env::var("ENGINE_DATABASE_URL")
            .map_err(|_| "ENGINE_DATABASE_URL is not set".to_owned())?;
        let work_dir = std::env::var("ENGINE_WORK_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir().join("engine-builds"));
        let tools = Tools {
            railpack_bin: std::env::var("ENGINE_RAILPACK_BIN")
                .unwrap_or_else(|_| "railpack".into()),
            railpack_frontend: std::env::var("ENGINE_RAILPACK_FRONTEND")
                .unwrap_or_else(|_| DEFAULT_RAILPACK_FRONTEND.into()),
            timeout: Duration::from_secs(number("ENGINE_BUILD_TIMEOUT_SECONDS", 20 * 60)?),
            build_timeout: Duration::from_secs(number(
                "ENGINE_BUILD_TOTAL_TIMEOUT_SECONDS",
                30 * 60,
            )?),
            output_limit: number("ENGINE_BUILD_OUTPUT_MB", 64)?.saturating_mul(1024 * 1024),
            builder: std::env::var("ENGINE_BUILDER").ok().filter(|name| !name.is_empty()),
            allow_local_sources: std::env::var("ENGINE_ALLOW_LOCAL_SOURCES").as_deref()
                == Ok("true"),
        };
        let defaults = Policy::default();
        let policy = Policy {
            default_memory_mb: number("ENGINE_DEFAULT_MEMORY_MB", defaults.default_memory_mb)?
                .max(16),
            pids_limit: i64::try_from(number("ENGINE_PIDS_LIMIT", 512)?.max(16)).unwrap_or(512),
            keep_images: i64::try_from(number("ENGINE_KEEP_IMAGES", 3)?.max(1)).unwrap_or(3),
            keep_release_logs: i64::try_from(number("ENGINE_KEEP_RELEASE_LOGS", 50)?).unwrap_or(50),
            audit_retention_days: i32::try_from(number("ENGINE_AUDIT_RETENTION_DAYS", 365)?.max(1))
                .unwrap_or(365),
            build_cache_mb: number("ENGINE_BUILD_CACHE_MB", defaults.build_cache_mb)?,
            housekeeping: defaults.housekeeping,
            stuck_after: Duration::from_secs(number("ENGINE_STUCK_MINUTES", 10)?.max(1) * 60),
            shadow_max_load: shadow_max_load()?,
        };
        Ok(Self {
            database_url,
            work_dir,
            build_concurrency: usize::try_from(number("ENGINE_BUILD_CONCURRENCY", 1)?.max(1))
                .unwrap_or(1),
            resync: Duration::from_secs(number("ENGINE_RESYNC_SECONDS", 30)?.max(1)),
            tools,
            policy,
        })
    }
}
