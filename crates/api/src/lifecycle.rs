// SPDX-License-Identifier: FSL-1.1-ALv2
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
use contract::push;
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
    /// The caller's idempotency key: a repeated deploy with the same key returns the release the
    /// first one created instead of queueing another.
    client_request_id: Option<String>,
    /// Build from scratch, without the builder's layer cache (builds only).
    #[serde(default)]
    no_cache: bool,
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

const MAX_REQUEST_ID: usize = 128;

/// The key the caller sent, if any; it is kept as sent, so it must be short and printable.
fn request_key(body: &DeployBody) -> Result<Option<&str>, ApiError> {
    let Some(key) = body.client_request_id.as_deref() else { return Ok(None) };
    if key.is_empty() || key.len() > MAX_REQUEST_ID || !key.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(ApiError::bad_request(format!(
            "client_request_id must be 1 to {MAX_REQUEST_ID} printable ASCII characters"
        )));
    }
    Ok(Some(key))
}

/// A new release, or the one the same key created before (two requests that raced past the first
/// lookup meet at the unique index).
async fn or_existing(
    client: &Client,
    id: &str,
    key: Option<&str>,
    queued: Result<Release, store::Error>,
) -> Result<Release, ApiError> {
    match (queued, key) {
        (Err(error), Some(key)) if error.is_unique_violation() => {
            store::release_by_request_id(client, id, key)
                .await?
                .ok_or_else(|| ApiError::from(error))
        }
        (queued, _) => Ok(queued?),
    }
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
    let key = request_key(&body)?;
    if let Some(key) = key {
        // A repeated request: answer with the first one's release, queue and admit nothing.
        if let Some(existing) = store::release_by_request_id(&client, &id, key).await? {
            return Ok((StatusCode::ACCEPTED, Json(existing)));
        }
    }
    let _room = app.admission_lock.lock().await;
    admit_start(&app, &client, &workload).await?;
    let release = match &workload.source {
        None if workload.spec.compose_text().is_some() => {
            if body.git_ref.is_some() || body.git_token.is_some() || body.image.is_some() {
                return Err(ApiError::bad_request(
                    "ref, git_token and image do not apply to a stored Compose text",
                ));
            }
            let queued =
                store::enqueue_build_with_token(&client, &id, None, None, key, body.no_cache).await;
            or_existing(&client, &id, key, queued).await?
        }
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
            let queued = store::enqueue_build_with_token(
                &client,
                &id,
                body.git_ref.as_deref(),
                token,
                key,
                body.no_cache,
            )
            .await;
            or_existing(&client, &id, key, queued).await?
        }
        Some(Source::Image { image }) => {
            if body.git_ref.is_some() || body.git_token.is_some() {
                return Err(ApiError::bad_request(
                    "ref and git_token can only be set for git sources",
                ));
            }
            if body.no_cache {
                return Err(ApiError::bad_request(
                    "no_cache applies to builds: an image is pulled",
                ));
            }
            if body.image.is_some() && workload.spec.database.is_some() {
                return Err(ApiError::conflict("a database runs the engine's own image"));
            }
            // Running a different image than the configured one is a change of the workload.
            if body.image.is_some() && !actor.allows(Scope::Write) {
                return Err(ApiError::forbidden(Scope::Write.name()));
            }
            let image = body.image.as_deref().unwrap_or(image);
            check_image(image)?;
            let queued = store::enqueue_image_keyed(&client, &id, image, "image", key).await;
            or_existing(&client, &id, key, queued).await?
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

/// Why a rollback has no target. A release whose image was removed from the node to free disk
/// space is named as such, so the owner knows to deploy that commit again instead of retrying.
async fn no_rollback_target(
    client: &Client,
    id: &str,
    requested: Option<i64>,
) -> Result<ApiError, ApiError> {
    if let Some(release) = requested {
        let found = store::get_release(client, id, release).await?;
        if found.is_some_and(|found| found.image_purged_at.is_some()) {
            return Ok(ApiError::conflict(format!(
                "the image of release {release} was removed from this node to free disk space; \
                 deploy that commit again"
            )));
        }
    }
    Ok(ApiError::conflict(
        "there is no earlier release to roll back to (an older release whose image was removed \
         from the node to free disk space cannot be rolled back to; deploy it again)",
    ))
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
    let Some(target) = store::rollback_target(&client, &id, body.release).await? else {
        return Err(no_rollback_target(&client, &id, body.release).await?);
    };
    let image = target.image.ok_or_else(|| ApiError::conflict("that release has no image"))?;
    let _room = app.admission_lock.lock().await;
    admit_start(&app, &client, &workload).await?;
    // Before the release is queued: a push that arrives now must not replace the old version again.
    push::pause(&client, &id).await?;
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
