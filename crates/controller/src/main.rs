// SPDX-License-Identifier: FSL-1.1-ALv2
//! `engine-controller`: builds, deploys and keeps running the workloads of the engine schema on
//! this machine's Docker.
//!
//! Configuration (environment):
//! - `ENGINE_DATABASE_URL` (required): Postgres holding the engine schema.
//! - `ENGINE_SECRET_KEY_FILE`: file with the key (32 random bytes, hex or base64, mode 0600 or
//!   0640) that encrypts environment values in the database. Unset: they are stored in clear text.
//!   An unusable file stops the start. Give `engine-api` and `engine-controller` the same file.
//! - `ENGINE_DATABASE_VPN_ADDRESS`: private address a database with "VPN üzerinden bağlan" is
//!   published on (unset: no database port is published). Give `engine-api` the same value.
//! - `ENGINE_WORK_DIR`: where sources are built (default: a directory under the system temp dir).
//! - `ENGINE_BUILD_CONCURRENCY`: builds at the same time (default 1).
//! - `ENGINE_RESYNC_SECONDS`: safety-net re-evaluation interval (default 30).
//! - `ENGINE_BUILD_TIMEOUT_SECONDS`: limit for one build step (default 1200).
//! - `ENGINE_BUILD_TOTAL_TIMEOUT_SECONDS`: limit for a whole build, prepare and image build together
//!   (default 1800).
//! - `ENGINE_BUILD_OUTPUT_MB`: most output one build program may print before it is stopped
//!   (default 64).
//! - `ENGINE_BUILD_SECRET_KEY` (16+ characters): key of the HMAC behind the `secrets-hash` build
//!   argument. Unset: a random key is generated once into `<ENGINE_WORK_DIR>/secrets-hmac.key`.
//! - `ENGINE_BUILDER`: name of a `docker buildx` builder to build on (see docs/operations.md).
//! - `ENGINE_BUILD_MEMORY_MB`, `ENGINE_BUILD_CPUS`: memory and CPUs of a build whose workload sets
//!   no `build` limits (unset: the builder's own limits).
//! - `ENGINE_RAILPACK_BIN`, `ENGINE_RAILPACK_FRONTEND`: Railpack binary and BuildKit frontend image.
//! - `ENGINE_DEFAULT_MEMORY_MB` (512), `ENGINE_PIDS_LIMIT` (512): limits of a container whose
//!   workload sets none.
//! - `ENGINE_KEEP_IMAGES` (3), `ENGINE_KEEP_RELEASE_LOGS` (0), `ENGINE_AUDIT_RETENTION_DAYS`
//!   (0), `ENGINE_BUILD_CACHE_MB` (5120): what is kept; the rest is removed hourly and after
//!   deploys and builds. 0 release logs or audit days: everything is kept.
//! - `ENGINE_MIN_FREE_GB` (15), `ENGINE_WARN_FREE_GB` (25): a build is refused while the Docker root
//!   has less free space than the first (0: never), and warned about below the second.
//! - `ENGINE_DATABASE_BACKUP_DIR`: absolute path of the directory for backups of managed databases
//!   (docs/databases.md). Unset: backups and restores fail and say so. The free space floor
//!   (`ENGINE_MIN_FREE_GB`) holds for its disk too.
//! - `ENGINE_OFFSITE_ALLOW_PRIVATE=true`: the bucket for copies of backups may be `http://` or have
//!   a private address (tests only). Give `engine-api` the same value.
//! - `ENGINE_STUCK_MINUTES` (10): a release job running longer than this is reported once in the
//!   log (and again when it ends); Docker calls and loop steps are reported after 60 seconds.
//! - `ENGINE_COMPOSE_POOL` (10.250.0.0/16): IPv4 block the project networks of Compose workloads are
//!   cut from, one /27 each; `ENGINE_COMPOSE_IMAGE` (docker:29-cli): image whose `docker compose`
//!   reads a repository's Compose file in a sandbox (pin it by digest).
//! - `ENGINE_PROTECTED_RESOURCES`: comma-separated Coolify resource uuids whose containers the
//!   operator's start, stop and restart must never touch (unset: none). A malformed value stops
//!   the start. Give `engine-api` the same value.
//! - `ENGINE_USAGE_STATS=false`: no CPU and memory history (crashes are still recorded).
//! - `ENGINE_ALLOW_LOCAL_SOURCES=true`: accept `file://` repositories (local trials only).

use controller::config::Config;
use controller::runtime::{DockerRuntime, Hardening};
use controller::watch::Watched;
use std::time::Duration;

const RESTART_DELAY: Duration = Duration::from_secs(2);

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let config = match Config::from_env() {
        Ok(config) => config,
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(2);
        }
    };
    if let Err(error) = contract::secret::check() {
        eprintln!("{error}");
        std::process::exit(2);
    }
    if let Err(error) = contract::bind::vpn_address_from_env() {
        eprintln!("{error}");
        std::process::exit(2);
    }
    builder::sweep_leftovers();
    let protected = match contract::host::protected_from_env() {
        Ok(protected) => protected,
        Err(error) => {
            eprintln!("{error}");
            std::process::exit(2);
        }
    };
    let hardening = Hardening {
        default_memory_bytes: i64::try_from(config.policy.default_memory_mb << 20)
            .unwrap_or(i64::MAX),
        pids_limit: config.policy.pids_limit,
    };
    let runtime = match DockerRuntime::connect_with(hardening) {
        Ok(runtime) => Watched(runtime),
        Err(error) => {
            eprintln!("cannot connect to Docker: {error}");
            std::process::exit(2);
        }
    };
    loop {
        tokio::select! {
            result = controller::run(&config, &runtime) => {
                if let Err(error) = result {
                    eprintln!("controller stopped: {error}");
                }
            }
            // Never ends; lives and dies with the converge loop (same thread, own connection).
            () = controller::host::run(&config.database_url, &protected) => {}
            () = controller::offsite::run(&config.database_url, &config.policy) => {}
            () = controller::stats::run(&config.database_url) => {}
            () = controller::requests::run(&config.database_url, &runtime, &config.tools) => {}
            _ = tokio::signal::ctrl_c() => return,
        }
        tokio::time::sleep(RESTART_DELAY).await;
    }
}
