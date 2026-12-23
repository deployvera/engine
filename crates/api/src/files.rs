// SPDX-License-Identifier: FSL-1.1-ALv2
//! The files of a Compose workload whose text the engine stores: names and sizes can be read, the
//! content only goes in (`contract::files`). Changes need `admin` (`access::required_scope`) and
//! reach the containers at the next deploy.

use crate::AppState;
use crate::error::ApiError;
use crate::workloads::load;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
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
