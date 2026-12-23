// SPDX-License-Identifier: FSL-1.1-ALv2
//! Management API: a thin HTTP layer over the engine's Postgres schema.
//!
//! It holds no state of its own. Reading shows the desired and the observed state side by side
//! (`generation` against `observed_generation`, releases with their status and log); writing
//! changes the desired tables and queues releases, and the controller does the work. Design and
//! the endpoints still to come: `docs/management-api.md`.

mod access;
pub mod admin;
mod admission;
mod backups;
mod error;
mod files;
mod git;
pub mod hooks;
mod lifecycle;
mod logs;
mod node;
pub mod notify;
mod previews;
mod registries;
mod releases;
mod shadow;
pub mod smtp;
mod status;
mod tasks;
mod tokens;
mod trash;
mod workloads;

use axum::middleware;
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use deadpool_postgres::{Config as PoolConfig, Pool, Runtime};
use std::sync::Arc;
use tokio_postgres::NoTls;

pub use error::ApiError as Error;

/// Shared by all handlers.
#[derive(Clone)]
pub struct AppState {
    pool: Pool,
    docker: bollard::Docker,
    token: Arc<str>,
    allow_local_sources: bool,
    node: admission::NodeLimits,
    /// Serializes admission check and write (see `admission`).
    admission_lock: Arc<tokio::sync::Mutex<()>>,
    /// `ENGINE_HOOK_URL`: where forges reach the push hooks. `None`: the hook listener is off.
    hook_url: Option<Arc<str>>,
    /// `ENGINE_PREVIEW_DOMAIN`: previews of pull requests get names below it. `None`: no previews.
    preview_domain: Option<Arc<str>>,
}

/// Tokens shorter than this are refused at startup.
pub const MIN_TOKEN_LENGTH: usize = 16;

impl AppState {
    /// Connects the database pool lazily (connections open on first use) and the Docker socket.
    pub fn new(database_url: &str, token: &str, allow_local_sources: bool) -> Result<Self, String> {
        if token.len() < MIN_TOKEN_LENGTH {
            return Err(format!("the API token must be at least {MIN_TOKEN_LENGTH} characters"));
        }
        let config = PoolConfig {
            url: Some(database_url.to_owned()),
            pool: Some(deadpool_postgres::PoolConfig::new(8)),
            ..PoolConfig::default()
        };
        let pool = match contract::tls_connector(database_url, &contract::TlsSettings::from_env())?
        {
            Some(tls) => config.create_pool(Some(Runtime::Tokio1), tls),
            None => config.create_pool(Some(Runtime::Tokio1), NoTls),
        }
        .map_err(|error| error.to_string())?;
        let docker = bollard::Docker::connect_with_local_defaults().map_err(|e| e.to_string())?;
        Ok(Self {
            pool,
            docker,
            token: Arc::from(token),
            allow_local_sources,
            node: admission::NodeLimits::from_env()?,
            admission_lock: Arc::default(),
            hook_url: None,
            preview_domain: None,
        })
    }

    /// The public address of the hook listener: `https://host[:port]`, without a path.
    pub fn with_hook_url(mut self, url: &str) -> Result<Self, String> {
        let host = url.trim().strip_prefix("https://").map(|rest| rest.trim_end_matches('/'));
        let plain = |c: char| c.is_ascii_alphanumeric() || ".-:".contains(c);
        match host {
            Some(host) if !host.is_empty() && host.chars().all(plain) => {
                self.hook_url = Some(format!("https://{host}").into());
                Ok(self)
            }
            _ => Err("ENGINE_HOOK_URL must look like https://hooks.example.com".into()),
        }
    }

    /// The domain whose names one level down (`*.pr.example.com` in DNS) lead to this server.
    pub fn with_preview_domain(mut self, domain: &str) -> Result<Self, String> {
        let domain = domain.trim().trim_start_matches("*.").to_ascii_lowercase();
        // Room for `<number>-<workload id>.`.
        if !domain.contains('.') || domain.len() > 190 || !contract::model::valid_host(&domain) {
            return Err("ENGINE_PREVIEW_DOMAIN must look like pr.example.com".into());
        }
        self.preview_domain = Some(domain.into());
        Ok(self)
    }

    /// Replaces the node capacity read from the environment: memory in MiB and CPUs (overcommit
    /// included); `None` is not checked. For tests and embedders.
    pub fn with_node_capacity(mut self, memory_mb: Option<u64>, cpus: Option<f64>) -> Self {
        self.node = admission::NodeLimits::new(memory_mb, cpus);
        self
    }

    /// Fails unless the database holds a schema this build can work with.
    pub async fn check_schema(&self) -> Result<(), String> {
        let client = self.pool.get().await.map_err(|error| error.to_string())?;
        contract::check(&client).await
    }
}

async fn info() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "name": "engine",
        "api": "v1",
        "schema_version": contract::SCHEMA_VERSION,
    }))
}

/// The same API for `ENGINE_API_PRIVATE_LISTEN`: `shadow`-scoped tokens (as before) and runtime
/// tokens (`read`/`deploy`/`write`, no `admin`) that may only act on `dv-*` workloads.
pub fn private_router(state: AppState) -> Router {
    router(state).layer(axum::Extension(access::PrivateListener))
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/v1/info", get(info))
        .route("/v1/status", get(status::status))
        .route("/v1/workloads", get(workloads::list).post(workloads::create))
        .route(
            "/v1/workloads/{id}",
            get(workloads::show).patch(workloads::update).delete(workloads::remove),
        )
        .route("/v1/workloads/{id}/deploy", post(lifecycle::deploy))
        .route("/v1/workloads/{id}/restart", post(lifecycle::restart))
        .route("/v1/workloads/{id}/stop", post(lifecycle::stop))
        .route("/v1/workloads/{id}/start", post(lifecycle::start))
        .route("/v1/workloads/{id}/rollback", post(lifecycle::rollback))
        .route("/v1/workloads/{id}/shadow-builds", post(shadow::create))
        .route("/v1/shadow/report", get(shadow::report))
        .route("/v1/workloads/{id}/releases", get(releases::list))
        .route("/v1/workloads/{id}/releases/{release}", get(releases::show))
        .route("/v1/workloads/{id}/releases/{release}/cancel", post(releases::cancel))
        .route(
            "/v1/workloads/{id}/env",
            get(releases::env_keys).put(releases::env_replace).patch(releases::env_change),
        )
        .route("/v1/workloads/{id}/files", get(files::list).put(files::put).delete(files::remove))
        .route("/v1/workloads/{id}/files/content", get(files::content))
        .route("/v1/workloads/{id}/parts", get(node::parts))
        .route("/v1/workloads/{id}/parts/{service}/{action}", post(node::act))
        .route("/v1/workloads/{id}/volumes", get(node::volumes))
        .route("/v1/workloads/{id}/volumes/{volume}/files", get(node::volume_files))
        .route("/v1/workloads/{id}/volumes/{volume}/file", get(node::volume_file))
        .route("/v1/registries", get(registries::list))
        .route("/v1/registries/{host}", put(registries::put).delete(registries::remove))
        .route("/v1/registries/{host}/test", post(registries::test))
        .route("/v1/workloads/{id}/logs", get(logs::container_logs))
        .route("/v1/workloads/{id}/tasks", get(tasks::list))
        .route("/v1/workloads/{id}/tasks/{name}", put(tasks::put).delete(tasks::remove))
        .route("/v1/workloads/{id}/tasks/{name}/run", post(tasks::run))
        .route("/v1/workloads/{id}/tasks/{name}/runs", get(tasks::runs))
        .route("/v1/workloads/{id}/backups", get(backups::list).post(backups::run))
        .route(
            "/v1/workloads/{id}/backups/schedule",
            put(backups::put_schedule).delete(backups::delete_schedule),
        )
        .route("/v1/workloads/{id}/backups/{backup}/restore", post(backups::restore))
        .route("/v1/workloads/{id}/databases/{database}/move", post(backups::move_link))
        .route("/v1/workloads/{id}/git", get(git::show))
        .route("/v1/workloads/{id}/git/key", put(git::put_key).delete(git::delete_key))
        .route("/v1/workloads/{id}/git/token", put(git::put_token).delete(git::delete_token))
        .route("/v1/workloads/{id}/git/scan", post(git::scan_host))
        .route("/v1/workloads/{id}/git/host-key", put(git::put_host_key))
        .route("/v1/workloads/{id}/git/test", post(git::test))
        .route("/v1/workloads/{id}/git/push", put(git::put_push))
        .route("/v1/workloads/{id}/git/push/rotate", post(git::rotate))
        .route("/v1/workloads/{id}/previews", get(previews::show).put(previews::switch))
        .route("/v1/workloads/{id}/previews/{number}", delete(previews::remove))
        .route(
            "/v1/workloads/{id}/previews/env/{key}",
            put(previews::put_variable).delete(previews::remove_variable),
        )
        .route("/v1/tokens", get(tokens::list).post(tokens::create))
        .route("/v1/tokens/{id}", delete(tokens::revoke))
        .route("/v1/audit", get(tokens::audit))
        // Only the routes above are behind the token check; `/healthz` below is not.
        .route_layer(middleware::from_fn_with_state(state.clone(), access::authorize))
        .route("/healthz", get(|| async { "ok" }))
        .with_state(state)
}
