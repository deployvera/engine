// SPDX-License-Identifier: AGPL-3.0-only
//! Workload CRUD and the validation of what clients send.

use crate::AppState;
use crate::error::ApiError;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use contract::model::{Source, Spec, Workload, valid_host, valid_workload_id};
use contract::store::{self, NewWorkload, WorkloadPatch};
use serde::Deserialize;
use tokio_postgres::Client;

const MAX_HOSTS: usize = 20;

fn one() -> i32 {
    1
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateBody {
    id: String,
    source: Option<Source>,
    /// Port the application listens on inside the container (also passed as `PORT`).
    port: Option<i32>,
    #[serde(default)]
    hosts: Vec<String>,
    #[serde(default)]
    spec: Spec,
    #[serde(default = "one")]
    replicas: i32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchBody {
    port: Option<i32>,
    hosts: Option<Vec<String>>,
    /// Replaces the whole spec; fields left out take their defaults.
    spec: Option<Spec>,
    source: Option<Source>,
    replicas: Option<i32>,
}

fn check_port(port: Option<i32>) -> Result<(), ApiError> {
    match port {
        Some(port) if !(1..=65535).contains(&port) => {
            Err(ApiError::bad_request("port must be between 1 and 65535"))
        }
        _ => Ok(()),
    }
}

fn check_replicas(replicas: Option<i32>) -> Result<(), ApiError> {
    match replicas {
        Some(replicas) if !(0..=1).contains(&replicas) => {
            Err(ApiError::bad_request("replicas must be 0 or 1 (one copy per workload for now)"))
        }
        _ => Ok(()),
    }
}

/// Lowercases and validates host names.
fn check_hosts(hosts: Vec<String>) -> Result<Vec<String>, ApiError> {
    let mut hosts: Vec<String> = hosts.into_iter().map(|host| host.to_ascii_lowercase()).collect();
    if hosts.len() > MAX_HOSTS {
        return Err(ApiError::bad_request(format!("at most {MAX_HOSTS} hosts per workload")));
    }
    if let Some(bad) = hosts.iter().find(|host| !valid_host(host)) {
        return Err(ApiError::bad_request(format!("{bad:?} is not a valid host name")));
    }
    hosts.sort();
    hosts.dedup();
    Ok(hosts)
}

fn check_source(source: &Source, allow_local: bool) -> Result<(), ApiError> {
    match source {
        Source::Git { url, git_ref } => {
            builder::validate_git_url(url, allow_local).map_err(ApiError::bad_request)?;
            git_ref.as_deref().map_or(Ok(()), builder::validate_ref).map_err(ApiError::bad_request)
        }
        Source::Image { image } => {
            if image.is_empty() || image.len() > 256 || image.contains(char::is_whitespace) {
                Err(ApiError::bad_request("image must be a reference without whitespace"))
            } else {
                Ok(())
            }
        }
    }
}

/// A host belongs to one workload; routes written by hand for static setups are respected too.
async fn ensure_hosts_free(client: &Client, id: &str, hosts: &[String]) -> Result<(), ApiError> {
    if hosts.is_empty() {
        return Ok(());
    }
    let taken = client
        .query_opt(
            "SELECT host FROM engine.routes WHERE host = ANY($2) AND workload_id IS DISTINCT FROM $1
             UNION ALL
             SELECT unnest(hosts) FROM engine.workloads WHERE id <> $1 AND hosts && $2
             LIMIT 1",
            &[&id, &hosts],
        )
        .await?;
    match taken {
        Some(row) => Err(ApiError::conflict(format!(
            "host {} is already used by another workload or route",
            row.get::<_, String>(0)
        ))),
        None => Ok(()),
    }
}

pub(crate) async fn load(client: &Client, id: &str) -> Result<Workload, ApiError> {
    store::get_workload(client, id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("no workload {id:?}")))
}

pub async fn list(State(app): State<AppState>) -> Result<Json<Vec<Workload>>, ApiError> {
    let client = app.pool.get().await?;
    Ok(Json(store::list_workloads(&client).await?))
}

pub async fn show(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Workload>, ApiError> {
    let client = app.pool.get().await?;
    Ok(Json(load(&client, &id).await?))
}

pub async fn create(
    State(app): State<AppState>,
    Json(body): Json<CreateBody>,
) -> Result<(StatusCode, Json<Workload>), ApiError> {
    if !valid_workload_id(&body.id) {
        return Err(ApiError::bad_request(
            "id must be 1-40 characters: lowercase letters, digits and hyphens, not starting or ending with a hyphen",
        ));
    }
    check_port(body.port)?;
    check_replicas(Some(body.replicas))?;
    body.spec.validate().map_err(ApiError::bad_request)?;
    if let Some(source) = &body.source {
        check_source(source, app.allow_local_sources)?;
    }
    let hosts = check_hosts(body.hosts)?;

    let client = app.pool.get().await?;
    ensure_hosts_free(&client, &body.id, &hosts).await?;
    let new = NewWorkload {
        id: body.id,
        source: body.source,
        port: body.port,
        hosts,
        spec: body.spec,
        replicas: body.replicas,
        node_id: None,
    };
    let workload = store::create_workload(&client, &new).await.map_err(|error| {
        if error.is_unique_violation() {
            ApiError::conflict("a workload with this id already exists")
        } else {
            error.into()
        }
    })?;
    Ok((StatusCode::CREATED, Json(workload)))
}

pub async fn update(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<PatchBody>,
) -> Result<Json<Workload>, ApiError> {
    check_port(body.port)?;
    check_replicas(body.replicas)?;
    if let Some(spec) = &body.spec {
        spec.validate().map_err(ApiError::bad_request)?;
    }
    if let Some(source) = &body.source {
        check_source(source, app.allow_local_sources)?;
    }
    let hosts = body.hosts.map(check_hosts).transpose()?;

    let client = app.pool.get().await?;
    if let Some(hosts) = &hosts {
        ensure_hosts_free(&client, &id, hosts).await?;
    }
    let patch = WorkloadPatch {
        port: body.port,
        hosts,
        spec: body.spec,
        source: body.source,
        replicas: body.replicas,
    };
    store::update_workload(&client, &id, &patch)
        .await?
        .map(Json)
        .ok_or_else(|| ApiError::not_found(format!("no workload {id:?}")))
}

pub async fn remove(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let client = app.pool.get().await?;
    if store::delete_workload(&client, &id).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::not_found(format!("no workload {id:?}")))
    }
}
