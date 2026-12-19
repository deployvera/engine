// SPDX-License-Identifier: AGPL-3.0-only

use builder::{DEFAULT_RAILPACK_FRONTEND, Tools};
use std::path::PathBuf;
use std::time::Duration;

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
            allow_local_sources: std::env::var("ENGINE_ALLOW_LOCAL_SOURCES").as_deref()
                == Ok("true"),
        };
        Ok(Self {
            database_url,
            work_dir,
            build_concurrency: usize::try_from(number("ENGINE_BUILD_CONCURRENCY", 1)?.max(1))
                .unwrap_or(1),
            resync: Duration::from_secs(number("ENGINE_RESYNC_SECONDS", 30)?.max(1)),
            tools,
        })
    }
}
