// SPDX-License-Identifier: AGPL-3.0-only
//! Management API: a thin HTTP layer over the engine's Postgres schema.
//!
//! It holds no state of its own. Reading shows the desired and the observed state side by side
//! (`generation` against `observed_generation`, releases with their status and log); writing
//! changes the desired tables and queues releases, and the controller does the work. Design and
//! the endpoints still to come: `docs/management-api.md`.

mod error;
mod lifecycle;
mod logs;
mod releases;
mod workloads;

use axum::extract::{Request, State};
use axum::http::header::AUTHORIZATION;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use deadpool_postgres::{Config as PoolConfig, Pool, Runtime};
use error::ApiError;
use std::sync::Arc;
use subtle::ConstantTimeEq;
use tokio_postgres::NoTls;

pub use error::ApiError as Error;

/// Shared by all handlers.
#[derive(Clone)]
pub struct AppState {
    pool: Pool,
    docker: bollard::Docker,
    token: Arc<str>,
    allow_local_sources: bool,
}

/// Tokens shorter than this are refused at startup.
pub const MIN_TOKEN_LENGTH: usize = 16;

impl AppState {
    /// Connects the database pool lazily (connections open on first use) and the Docker socket.
    pub fn new(
        database_url: &str,
        token: &str,
        allow_local_sources: bool,
    ) -> Result<Self, String> {
        if token.len() < MIN_TOKEN_LENGTH {
            return Err(format!("the API token must be at least {MIN_TOKEN_LENGTH} characters"));
        }
        let config = PoolConfig {
            url: Some(database_url.to_owned()),
            pool: Some(deadpool_postgres::PoolConfig::new(8)),
            ..PoolConfig::default()
        };
        let pool = config.create_pool(Some(Runtime::Tokio1), NoTls).map_err(|e| e.to_string())?;
        let docker = bollard::Docker::connect_with_local_defaults().map_err(|e| e.to_string())?;
        Ok(Self { pool, docker, token: Arc::from(token), allow_local_sources })
    }

    /// Fails unless the database holds a schema this build can work with.
    pub async fn check_schema(&self) -> Result<(), String> {
        let client = self.pool.get().await.map_err(|error| error.to_string())?;
        contract::check(&client).await
    }
}

async fn require_token(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let given = request
        .headers()
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));
    let allowed = given.is_some_and(|token| bool::from(token.as_bytes().ct_eq(state.token.as_bytes())));
    if allowed { next.run(request).await } else { ApiError::unauthorized().into_response() }
}

async fn info() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "name": "engine",
        "api": "v1",
        "schema_version": contract::SCHEMA_VERSION,
    }))
}

pub fn router(state: AppState) -> Router {
    let v1 = Router::new()
        .route("/info", get(info))
        .route("/workloads", get(workloads::list).post(workloads::create))
        .route(
            "/workloads/{id}",
            get(workloads::show).patch(workloads::update).delete(workloads::remove),
        )
        .route("/workloads/{id}/deploy", post(lifecycle::deploy))
        .route("/workloads/{id}/restart", post(lifecycle::restart))
        .route("/workloads/{id}/stop", post(lifecycle::stop))
        .route("/workloads/{id}/start", post(lifecycle::start))
        .route("/workloads/{id}/rollback", post(lifecycle::rollback))
        .route("/workloads/{id}/releases", get(releases::list))
        .route("/workloads/{id}/releases/{release}", get(releases::show))
        .route("/workloads/{id}/env", get(releases::env_keys).put(releases::env_replace))
        .route("/workloads/{id}/logs", get(logs::container_logs))
        .layer(middleware::from_fn_with_state(state.clone(), require_token));
    Router::new().route("/healthz", get(|| async { "ok" })).nest("/v1", v1).with_state(state)
}
