// SPDX-License-Identifier: FSL-1.1-ALv2

use builder::{DEFAULT_RAILPACK_FRONTEND, Tools};
use std::path::PathBuf;
use std::time::Duration;

/// The node record this controller runs on (`engine.nodes`; `node_id IS NULL` on a workload means
/// the same node). Recorded as the builder of every image and as the owner of every build claim.
pub const LOCAL_NODE: &str = "local";

/// Resource and retention rules. The defaults keep a single host's disk and memory bounded.
#[derive(Debug, Clone)]
pub struct Policy {
    /// Memory limit of a container whose workload sets none, in MiB.
    pub default_memory_mb: u64,
    pub pids_limit: i64,
    /// Releases per workload whose image is kept (the live one, and what a rollback needs).
    pub keep_images: i64,
    /// Releases per workload that keep their build and deploy log.
    /// Newest release logs kept per workload; 0: all of them, forever.
    pub keep_release_logs: i64,
    /// 0: audit entries are never deleted.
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
    /// Address block the project networks of Compose workloads are cut from, one /27 each
    /// (`ENGINE_COMPOSE_POOL`, a /16 to /24 IPv4 block that nothing else on the host uses). Docker's
    /// own default pools hold only a few hundred networks, so the engine draws from its own.
    pub compose_pool: String,
    /// A build is refused while the Docker root has less free space than this
    /// (`ENGINE_MIN_FREE_GB`, GiB, default 15; 0 turns the refusal off). In bytes.
    pub min_free_bytes: u64,
    /// Below this (`ENGINE_WARN_FREE_GB`, default 25) a build runs but its log says the disk is
    /// low. Never below `min_free_bytes`. In bytes.
    pub warn_free_bytes: u64,
    /// Where backups of managed databases go (`ENGINE_DATABASE_BACKUP_DIR`, an absolute path).
    /// `None`: every backup and restore fails and says so.
    pub backup_dir: Option<PathBuf>,
    /// Copies of backups may go to `http://` and private addresses
    /// (`ENGINE_OFFSITE_ALLOW_PRIVATE=true`, tests only).
    pub offsite_allow_private: bool,
}

const GIB: u64 = 1 << 30;

impl Default for Policy {
    fn default() -> Self {
        Self {
            default_memory_mb: 512,
            pids_limit: 512,
            keep_images: 3,
            keep_release_logs: 0,
            audit_retention_days: 0,
            build_cache_mb: 5_120,
            housekeeping: Duration::from_secs(3600),
            stuck_after: Duration::from_secs(10 * 60),
            shadow_max_load: 0.0,
            compose_pool: "10.250.0.0/16".into(),
            // Off here (tests and embedders build on `default()`); `from_env` applies the
            // documented 15 and 25 GiB.
            min_free_bytes: 0,
            warn_free_bytes: 0,
            backup_dir: None,
            offsite_allow_private: false,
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

/// A build limit from the environment: unset or empty is no limit.
fn limit<T: std::str::FromStr>(name: &str, what: &str) -> Result<Option<T>, String> {
    match std::env::var(name) {
        Ok(value) if !value.is_empty() => {
            value.parse().map(Some).map_err(|_| format!("{name} must be {what}"))
        }
        _ => Ok(None),
    }
}

fn backup_dir() -> Result<Option<PathBuf>, String> {
    match std::env::var_os("ENGINE_DATABASE_BACKUP_DIR").filter(|dir| !dir.is_empty()) {
        Some(dir) if !std::path::Path::new(&dir).is_absolute() => {
            Err("ENGINE_DATABASE_BACKUP_DIR must be an absolute path".into())
        }
        dir => Ok(dir.map(PathBuf::from)),
    }
}

fn number(name: &str, default: u64) -> Result<u64, String> {
    match std::env::var(name) {
        Ok(value) => value.parse().map_err(|_| format!("{name} must be a whole number")),
        Err(_) => Ok(default),
    }
}

/// Name of the generated key file inside the work directory. Not `build-*`: those directories are
/// removed at start-up.
const SECRET_KEY_FILE: &str = "secrets-hmac.key";
const MIN_SECRET_KEY_LEN: usize = 16;

/// The key of the build `secrets-hash` HMAC: `ENGINE_BUILD_SECRET_KEY` when set (at least 16
/// characters), else a random key generated once and kept in `<work dir>/secrets-hmac.key` (mode
/// 0600). Fewest moving parts: no schema change and no new secret to provision. If the work
/// directory is lost the key changes, which costs one cache miss for builds that have secrets.
fn secret_key(work_dir: &std::path::Path) -> Result<Vec<u8>, String> {
    if let Ok(key) = std::env::var("ENGINE_BUILD_SECRET_KEY") {
        if key.len() < MIN_SECRET_KEY_LEN {
            return Err(format!(
                "ENGINE_BUILD_SECRET_KEY must have at least {MIN_SECRET_KEY_LEN} characters"
            ));
        }
        return Ok(key.into_bytes());
    }
    load_or_create_key(&work_dir.join(SECRET_KEY_FILE))
}

fn load_or_create_key(path: &std::path::Path) -> Result<Vec<u8>, String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let text = |error: std::io::Error| format!("build secret key {}: {error}", path.display());
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(text)?;
    }
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|error| format!("no randomness: {error}"))?;
    let fresh: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    // create_new: two controllers starting together cannot overwrite each other's key.
    match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path) {
        Ok(mut file) => {
            file.write_all(fresh.as_bytes()).map_err(text)?;
            Ok(fresh.into_bytes())
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let existing = std::fs::read_to_string(path).map_err(text)?;
            let existing = existing.trim();
            if existing.len() < MIN_SECRET_KEY_LEN {
                return Err(format!(
                    "{} is too short; delete it to generate a new key",
                    path.display()
                ));
            }
            Ok(existing.as_bytes().to_vec())
        }
        Err(error) => Err(text(error)),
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
            secrets_key: secret_key(&work_dir)?,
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
            default_memory_mb: limit("ENGINE_BUILD_MEMORY_MB", "a whole number of MiB")?
                .filter(|mb| *mb > 0),
            default_cpus: limit::<f64>("ENGINE_BUILD_CPUS", "a number of CPUs")?
                .filter(|cpus| cpus.is_finite() && *cpus > 0.0),
            compose_image: std::env::var("ENGINE_COMPOSE_IMAGE")
                .unwrap_or_else(|_| builder::DEFAULT_COMPOSE_IMAGE.into()),
            allow_local_sources: std::env::var("ENGINE_ALLOW_LOCAL_SOURCES").as_deref()
                == Ok("true"),
        };
        let defaults = Policy::default();
        let policy = Policy {
            default_memory_mb: number("ENGINE_DEFAULT_MEMORY_MB", defaults.default_memory_mb)?
                .max(16),
            pids_limit: i64::try_from(number("ENGINE_PIDS_LIMIT", 512)?.max(16)).unwrap_or(512),
            keep_images: i64::try_from(number("ENGINE_KEEP_IMAGES", 3)?.max(1)).unwrap_or(3),
            keep_release_logs: i64::try_from(number("ENGINE_KEEP_RELEASE_LOGS", 0)?).unwrap_or(0),
            audit_retention_days: i32::try_from(number("ENGINE_AUDIT_RETENTION_DAYS", 0)?)
                .unwrap_or(0),
            build_cache_mb: number("ENGINE_BUILD_CACHE_MB", defaults.build_cache_mb)?,
            housekeeping: defaults.housekeeping,
            stuck_after: Duration::from_secs(number("ENGINE_STUCK_MINUTES", 10)?.max(1) * 60),
            shadow_max_load: shadow_max_load()?,
            compose_pool: std::env::var("ENGINE_COMPOSE_POOL").unwrap_or(defaults.compose_pool),
            min_free_bytes: number("ENGINE_MIN_FREE_GB", 15)?.saturating_mul(GIB),
            warn_free_bytes: number("ENGINE_WARN_FREE_GB", 25)?.saturating_mul(GIB),
            backup_dir: backup_dir()?,
            offsite_allow_private: std::env::var("ENGINE_OFFSITE_ALLOW_PRIVATE").as_deref()
                == Ok("true"),
        };
        crate::compose::pool_range(&policy.compose_pool)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_secret_key_is_generated_once_and_kept_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("work").join(SECRET_KEY_FILE);
        let first = load_or_create_key(&path).unwrap();
        assert_eq!(first.len(), 64);
        assert_eq!(load_or_create_key(&path).unwrap(), first, "second start reuses the key");
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        std::fs::write(&path, "short").unwrap();
        assert!(load_or_create_key(&path).unwrap_err().contains("too short"));
    }
}
