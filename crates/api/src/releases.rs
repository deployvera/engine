// SPDX-License-Identifier: AGPL-3.0-only
//! Releases (deploy history with logs) and the environment variables of a workload.

use crate::AppState;
use crate::error::ApiError;
use crate::workloads::load;
use axum::Json;
use axum::extract::{Path, Query, State};
use contract::model::{Release, valid_env_key};
use contract::store;
use serde::Deserialize;
use std::collections::BTreeMap;

const DEFAULT_LIMIT: i64 = 20;
const MAX_LIMIT: i64 = 100;
const MAX_ENV_VARS: usize = 256;
const MAX_ENV_VALUE: usize = 16 * 1024;

#[derive(Debug, Deserialize)]
pub struct ListQuery {
    limit: Option<i64>,
}

pub async fn list(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<ListQuery>,
) -> Result<Json<Vec<Release>>, ApiError> {
    let client = app.pool.get().await?;
    load(&client, &id).await?;
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    Ok(Json(store::list_releases(&client, &id, limit).await?))
}

/// One release with its build and deploy log.
pub async fn show(
    State(app): State<AppState>,
    Path((id, release)): Path<(String, i64)>,
) -> Result<Json<Release>, ApiError> {
    let client = app.pool.get().await?;
    store::get_release(&client, &id, release)
        .await?
        .map(Json)
        .ok_or_else(|| ApiError::not_found(format!("no release {release} of {id:?}")))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvBody {
    vars: BTreeMap<String, String>,
}

/// The names only: values are write-only.
pub async fn env_keys(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let client = app.pool.get().await?;
    load(&client, &id).await?;
    let keys = store::env_keys(&client, &id).await?;
    Ok(Json(serde_json::json!({ "keys": keys })))
}

/// Replaces all variables. They reach the container at the next deploy or restart.
pub async fn env_replace(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<EnvBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if body.vars.len() > MAX_ENV_VARS {
        return Err(ApiError::bad_request(format!("at most {MAX_ENV_VARS} variables")));
    }
    if let Some(bad) = body.vars.keys().find(|key| !valid_env_key(key)) {
        return Err(ApiError::bad_request(format!(
            "{bad:?} is not a valid variable name (PORT is set by the engine)"
        )));
    }
    if body.vars.values().any(|value| value.len() > MAX_ENV_VALUE) {
        return Err(ApiError::bad_request(format!("values may be at most {MAX_ENV_VALUE} bytes")));
    }
    let mut client = app.pool.get().await?;
    load(&client, &id).await?;
    let pairs: Vec<(String, String)> = body.vars.into_iter().collect();
    store::replace_env(&mut client, &id, &pairs).await?;
    let keys: Vec<&String> = pairs.iter().map(|(key, _)| key).collect();
    Ok(Json(serde_json::json!({ "keys": keys, "applies": "at the next deploy or restart" })))
}
