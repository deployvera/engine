// SPDX-License-Identifier: FSL-1.1-ALv2
//! The files of a Compose workload whose text the engine stores: names and sizes can be read with
//! `read`; the content and every change need `admin` (`access::required_scope`). A content that was
//! read is an audit row. Changes reach the containers at the next deploy.

use crate::AppState;
use crate::access::{Actor, record};
use crate::error::ApiError;
use crate::workloads::load;
use axum::Json;
use axum::extract::{Extension, Path, Query, State};
use axum::http::header::CACHE_CONTROL;
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use contract::files::{self, FileEntry, ServiceFile};
use serde::Deserialize;

pub async fn list(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Vec<FileEntry>>, ApiError> {
    let client = app.pool.get().await?;
    load(&client, &id).await?;
    Ok(Json(files::list(&client, &id).await?))
}

/// Adds a file, or replaces the one at the same service and path.
pub async fn put(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Json(file): Json<ServiceFile>,
) -> Result<Json<Vec<FileEntry>>, ApiError> {
    let client = app.pool.get().await?;
    // Serialized, so the limits of two requests cannot both pass.
    let _room = app.admission_lock.lock().await;
    if load(&client, &id).await?.spec.compose_text().is_none() {
        return Err(ApiError::bad_request("files are only for workloads with spec.compose.text"));
    }
    files::check(&file, &files::list(&client, &id).await?).map_err(ApiError::bad_request)?;
    files::put(&client, &id, &file).await?;
    Ok(Json(files::list(&client, &id).await?))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Place {
    pub service: String,
    pub path: String,
}

/// One file with its content; audited whether it is found or not.
pub(crate) async fn read(
    app: &AppState,
    actor: &Actor,
    id: &str,
    place: &Place,
) -> Result<ServiceFile, ApiError> {
    let client = app.pool.get().await?;
    load(&client, id).await?;
    let mut all = files::contents(&client, id).await?.into_iter();
    let found = all.find(|file| file.service == place.service && file.path == place.path);
    drop(client);
    let status = if found.is_some() { 200 } else { 404 };
    let seen =
        format!("/v1/workloads/{id}/files/content?service={}&path={}", place.service, place.path);
    record(app, &actor.name, &Method::GET, &seen, status).await;
    found.ok_or_else(|| ApiError::not_found(format!("{id} has no such file")))
}

pub async fn content(
    State(app): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Query(place): Query<Place>,
) -> Result<Response, ApiError> {
    let ServiceFile { service, path, content } = read(&app, &actor, &id, &place).await?;
    let body = serde_json::json!({ "service": service, "path": path, "content": content });
    Ok(([(CACHE_CONTROL, "no-store")], Json(body)).into_response())
}

pub async fn remove(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Query(place): Query<Place>,
) -> Result<StatusCode, ApiError> {
    let client = app.pool.get().await?;
    if files::remove(&client, &id, &place.service, &place.path).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::not_found(format!("{id} has no such file")))
    }
}
