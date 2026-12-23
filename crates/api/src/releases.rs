// SPDX-License-Identifier: FSL-1.1-ALv2
//! Releases (deploy history with logs) and the environment variables of a workload.

use crate::AppState;
use crate::error::ApiError;
use crate::workloads::load;
use axum::Json;
use axum::extract::{Path, Query, State};
use contract::model::{EnvScope, EnvVar, Release, valid_build_key, valid_env_key};
use contract::store;
use serde::Deserialize;
use std::collections::BTreeMap;
use tokio_postgres::Client;

const DEFAULT_LIMIT: i64 = 20;
const MAX_LIMIT: i64 = 100;
pub(crate) const MAX_ENV_VARS: usize = 256;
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

/// Stops a queued or building release (deploy scope). The build process group is killed by the
/// controller within a second or two; the slot is free as soon as it is. Calling it again on a
/// cancelled release answers the same way; a finished or already deploying release is a conflict.
pub async fn cancel(
    State(app): State<AppState>,
    Path((id, release)): Path<(String, i64)>,
) -> Result<Json<Release>, ApiError> {
    let client = app.pool.get().await?;
    if let Some(cancelled) = store::cancel_release(&client, &id, release).await? {
        return Ok(Json(cancelled));
    }
    let current = store::get_release(&client, &id, release)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("no release {release} of {id:?}")))?;
    match (current.kind.as_str(), current.status.as_str()) {
        ("normal", "cancelled") => Ok(Json(current)),
        ("normal", status) => Err(ApiError::conflict(format!(
            "release {release} is {status}: only a queued or building release can be cancelled"
        ))),
        _ => Err(ApiError::conflict("a shadow build cannot be cancelled")),
    }
}

/// A plain string is a runtime variable; the object form sets the scope.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum EnvValue {
    Plain(String),
    Scoped(ScopedValue),
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScopedValue {
    value: String,
    #[serde(default)]
    scope: EnvScope,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvBody {
    vars: BTreeMap<String, EnvValue>,
}

/// Names and scopes only: values are write-only.
pub async fn env_keys(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let client = app.pool.get().await?;
    load(&client, &id).await?;
    let entries = store::env_entries(&client, &id).await?;
    let keys: Vec<&String> = entries.iter().map(|(key, _)| key).collect();
    let vars: Vec<serde_json::Value> = entries
        .iter()
        .map(|(key, scope)| serde_json::json!({ "key": key, "scope": scope.as_str() }))
        .collect();
    Ok(Json(serde_json::json!({ "keys": keys, "vars": vars })))
}

/// The workload, unless its variables are the engine's (a database). Every path that writes or
/// removes a variable goes through here.
pub(crate) async fn check_env_writable(client: &Client, id: &str) -> Result<(), ApiError> {
    if load(client, id).await?.spec.database.is_some() {
        return Err(ApiError::conflict("the engine manages a database's variables"));
    }
    Ok(())
}

fn checked_var(key: String, value: EnvValue) -> Result<EnvVar, ApiError> {
    if !valid_env_key(&key) {
        return Err(ApiError::bad_request(format!(
            "{key:?} is not a valid variable name (PORT is set by the engine)"
        )));
    }
    let (value, scope) = match value {
        EnvValue::Plain(value) => (value, EnvScope::Runtime),
        EnvValue::Scoped(ScopedValue { value, scope }) => (value, scope),
    };
    if scope.at_build() && !valid_build_key(&key) {
        return Err(ApiError::bad_request(format!(
            "{key:?} cannot be a build variable: it would change how the build tools run \
             (PATH, HOME, DOCKER_*, BUILDKIT_*, ENGINE_*, GIT_* and similar are reserved)"
        )));
    }
    if value.len() > MAX_ENV_VALUE {
        return Err(ApiError::bad_request(format!("values may be at most {MAX_ENV_VALUE} bytes")));
    }
    Ok(EnvVar { key, value, scope })
}

/// The same checks for a variable that is not a workload's own (a shared set).
pub(crate) fn checked(key: String, value: String, scope: EnvScope) -> Result<EnvVar, ApiError> {
    checked_var(key, EnvValue::Scoped(ScopedValue { value, scope }))
}

/// Adds or changes one variable (the admin UI). One statement on that row, so two changes at the same
/// moment do not undo each other.
pub(crate) async fn env_set_one(
    app: &AppState,
    id: &str,
    key: String,
    value: String,
    scope: EnvScope,
) -> Result<(), ApiError> {
    let var = checked_var(key, EnvValue::Scoped(ScopedValue { value, scope }))?;
    let client = app.pool.get().await?;
    check_env_writable(&client, id).await?;
    let entries = store::env_entries(&client, id).await?;
    if entries.len() >= MAX_ENV_VARS && !entries.iter().any(|(key, _)| *key == var.key) {
        return Err(ApiError::bad_request(format!("at most {MAX_ENV_VARS} variables")));
    }
    Ok(store::set_env_var(&client, id, &var).await?)
}

/// Replaces all variables. Runtime ones reach the container at the next deploy or restart,
/// build ones at the next build.
pub async fn env_replace(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<EnvBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if body.vars.len() > MAX_ENV_VARS {
        return Err(ApiError::bad_request(format!("at most {MAX_ENV_VARS} variables")));
    }
    let mut vars = Vec::with_capacity(body.vars.len());
    for (key, value) in body.vars {
        vars.push(checked_var(key, value)?);
    }
    let mut client = app.pool.get().await?;
    check_env_writable(&client, &id).await?;
    store::replace_env(&mut client, &id, &vars).await?;
    let keys: Vec<&String> = vars.iter().map(|var| &var.key).collect();
    Ok(Json(serde_json::json!({
        "keys": keys,
        "applies": "runtime variables at the next deploy or restart, build variables at the next build",
    })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EnvChange {
    #[serde(default)]
    set: BTreeMap<String, EnvValue>,
    #[serde(default)]
    unset: Vec<String>,
}

/// Adds, changes and removes the named variables; the others keep their values. A name in `unset`
/// that does not exist is no error, so the call can be repeated.
pub async fn env_change(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<EnvChange>,
) -> Result<Json<serde_json::Value>, ApiError> {
    if let Some(key) = body.unset.iter().find(|key| body.set.contains_key(*key)) {
        return Err(ApiError::bad_request(format!("{key:?} is in both set and unset")));
    }
    let mut set = Vec::with_capacity(body.set.len());
    for (key, value) in body.set {
        set.push(checked_var(key, value)?);
    }
    let mut client = app.pool.get().await?;
    check_env_writable(&client, &id).await?;
    let kept = store::env_entries(&client, &id)
        .await?
        .into_iter()
        .filter(|(key, _)| !body.unset.contains(key) && !set.iter().any(|var| var.key == *key))
        .count();
    if kept + set.len() > MAX_ENV_VARS {
        return Err(ApiError::bad_request(format!("at most {MAX_ENV_VARS} variables")));
    }
    store::change_env(&mut client, &id, &set, &body.unset).await?;
    drop(client);
    env_keys(State(app), Path(id)).await
}
