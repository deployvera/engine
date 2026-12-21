// SPDX-License-Identifier: AGPL-3.0-only
//! Actions on a workload: deploy, restart, stop, start, rollback. Each one only changes the
//! desired state or queues a release; the controller does the work and records the outcome.

use crate::AppState;
use crate::access::{Actor, Scope};
use crate::error::ApiError;
use crate::shadow::Token;
use crate::workloads::{admit_start, check_image, load};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::{Extension, Json};
use contract::model::{Release, Source, Workload};
use contract::store::{self, WorkloadPatch};
use serde::Deserialize;
use tokio_postgres::Client;

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DeployBody {
    /// Branch, tag or commit to build instead of the configured one (git sources).
    #[serde(rename = "ref")]
    git_ref: Option<String>,
    /// Image to deploy instead of the configured one (image sources).
    image: Option<String>,
    /// Read token for a private repository (https only), good for an hour. Kept in
    /// `engine.release_credentials` until the clone is done, never on the release, never
    /// returned or logged.
    git_token: Option<Token>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RollbackBody {
    /// A release that has been live before; default: the most recent superseded one.
    release: Option<i64>,
}

async fn set_replicas(client: &Client, id: &str, replicas: i32) -> Result<Workload, ApiError> {
    let patch = WorkloadPatch { replicas: Some(replicas), ..WorkloadPatch::default() };
    store::update_workload(client, id, &patch)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("no workload {id:?}")))
}

pub async fn deploy(
    State(app): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    body: Option<Json<DeployBody>>,
) -> Result<(StatusCode, Json<Release>), ApiError> {
    let body = body.map(|Json(body)| body).unwrap_or_default();
    let client = app.pool.get().await?;
    let workload = load(&client, &id).await?;
    let _room = app.admission_lock.lock().await;
    admit_start(&app, &client, &workload).await?;
    let release = match &workload.source {
        None => return Err(ApiError::conflict("the workload has no source to deploy")),
        Some(Source::Git { url, .. }) => {
            if body.image.is_some() {
                return Err(ApiError::bad_request("image can only be set for image sources"));
            }
            if let Some(git_ref) = &body.git_ref {
                builder::validate_ref(git_ref).map_err(ApiError::bad_request)?;
            }
            if let Some(token) = &body.git_token {
                builder::validate_git_token(token.as_str()).map_err(ApiError::bad_request)?;
                if !url.starts_with("https://") {
                    return Err(ApiError::bad_request("a git token needs an https repository URL"));
                }
            }
            let token = body.git_token.as_ref().map(Token::as_str);
            store::enqueue_build_with_token(&client, &id, body.git_ref.as_deref(), token).await?
        }
        Some(Source::Image { image }) => {
            if body.git_ref.is_some() || body.git_token.is_some() {
                return Err(ApiError::bad_request(
                    "ref and git_token can only be set for git sources",
                ));
            }
            // Running a different image than the configured one is a change of the workload.
            if body.image.is_some() && !actor.allows(Scope::Write) {
                return Err(ApiError::forbidden(Scope::Write.name()));
            }
            let image = body.image.as_deref().unwrap_or(image);
            check_image(image)?;
            store::enqueue_image(&client, &id, image, "image").await?
        }
    };
    if workload.replicas == 0 {
        set_replicas(&client, &id, 1).await?;
    }
    Ok((StatusCode::ACCEPTED, Json(release)))
}

/// Redeploys the live image as a new release: a new container, health-gated, swapped in.
pub async fn restart(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<Release>), ApiError> {
    let client = app.pool.get().await?;
    let workload = load(&client, &id).await?;
    if workload.image.is_empty() {
        return Err(ApiError::conflict(
            "the workload has no live release to restart; deploy first",
        ));
    }
    let _room = app.admission_lock.lock().await;
    admit_start(&app, &client, &workload).await?;
    let release = if workload.spec.compose.is_some() {
        let current = workload.current_release.ok_or_else(|| {
            ApiError::conflict("the workload has no live release to restart; deploy first")
        })?;
        store::enqueue_compose_copy(&client, &id, current, "restart")
            .await?
            .ok_or_else(|| ApiError::conflict("the live release has no Compose file"))?
    } else {
        store::enqueue_image(&client, &id, &workload.image, "restart").await?
    };
    if workload.replicas == 0 {
        set_replicas(&client, &id, 1).await?;
    }
    Ok((StatusCode::ACCEPTED, Json(release)))
}

pub async fn stop(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Workload>, ApiError> {
    let client = app.pool.get().await?;
    Ok(Json(set_replicas(&client, &id, 0).await?))
}

pub async fn start(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Workload>, ApiError> {
    let client = app.pool.get().await?;
    let workload = load(&client, &id).await?;
    let _room = app.admission_lock.lock().await;
    admit_start(&app, &client, &workload).await?;
    Ok(Json(set_replicas(&client, &id, 1).await?))
}

/// Deploys the image of an earlier release again.
pub async fn rollback(
    State(app): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<RollbackBody>>,
) -> Result<(StatusCode, Json<Release>), ApiError> {
    let body = body.map(|Json(body)| body).unwrap_or_default();
    let client = app.pool.get().await?;
    let workload = load(&client, &id).await?;
    let target = store::rollback_target(&client, &id, body.release)
        .await?
        .ok_or_else(|| ApiError::conflict("there is no earlier release to roll back to"))?;
    let image = target.image.ok_or_else(|| ApiError::conflict("that release has no image"))?;
    let _room = app.admission_lock.lock().await;
    admit_start(&app, &client, &workload).await?;
    let origin = format!("rollback to release {}", target.id);
    let release = if workload.spec.compose.is_some() {
        store::enqueue_compose_copy(&client, &id, target.id, &origin)
            .await?
            .ok_or_else(|| ApiError::conflict("that release has no Compose file"))?
    } else {
        store::enqueue_image(&client, &id, &image, &origin).await?
    };
    if workload.replicas == 0 {
        set_replicas(&client, &id, 1).await?;
    }
    Ok((StatusCode::ACCEPTED, Json(release)))
}
