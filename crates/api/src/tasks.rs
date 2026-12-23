// SPDX-License-Identifier: FSL-1.1-ALv2
//! Scheduled tasks and saved commands of a workload: list, create or replace, delete, run now, run history. The
//! controller runs them (`controller::tasks`).

use crate::AppState;
use crate::error::ApiError;
use crate::node;
use crate::workloads::load;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use contract::tasks::{self, MAX_TASKS_PER_WORKLOAD, RUNS_KEPT, Run, Task, TaskInput};
use serde::Deserialize;

fn no_task(id: &str, name: &str) -> ApiError {
    ApiError::not_found(format!("{id} has no task {name:?}"))
}

pub async fn list(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Vec<Task>>, ApiError> {
    let client = app.pool.get().await?;
    load(&client, &id).await?;
    Ok(Json(tasks::list(&client, &id).await?))
}

pub async fn put(
    State(app): State<AppState>,
    Path((id, name)): Path<(String, String)>,
    Json(input): Json<TaskInput>,
) -> Result<Json<Task>, ApiError> {
    tasks::check(&name, &input).map_err(ApiError::bad_request)?;
    let client = app.pool.get().await?;
    // Serialized, so the count check of two requests cannot both pass.
    let _room = app.admission_lock.lock().await;
    let workload = load(&client, &id).await?;
    let services = node::services(&client, &workload).await?;
    tasks::check_service(workload.spec.compose.is_some(), &services, input.service.as_deref())
        .map_err(ApiError::bad_request)?;
    tasks::put(&client, &id, &name, &input).await?.map(Json).ok_or_else(|| {
        ApiError::bad_request(format!("at most {MAX_TASKS_PER_WORKLOAD} tasks per workload"))
    })
}

pub async fn remove(
    State(app): State<AppState>,
    Path((id, name)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let client = app.pool.get().await?;
    if tasks::delete(&client, &id, &name).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(no_task(&id, &name))
    }
}

#[derive(Debug, Deserialize)]
pub struct RunsQuery {
    limit: Option<i64>,
}

/// Newest first.
pub async fn runs(
    State(app): State<AppState>,
    Path((id, name)): Path<(String, String)>,
    Query(query): Query<RunsQuery>,
) -> Result<Json<Vec<Run>>, ApiError> {
    let client = app.pool.get().await?;
    if !tasks::list(&client, &id).await?.iter().any(|task| task.name == name) {
        return Err(no_task(&id, &name));
    }
    let limit = query.limit.unwrap_or(RUNS_KEPT).clamp(1, RUNS_KEPT);
    Ok(Json(tasks::runs(&client, &id, Some(&name), limit).await?))
}

/// Queues a run; the controller starts it as soon as the node has room.
pub async fn run(
    State(app): State<AppState>,
    Path((id, name)): Path<(String, String)>,
) -> Result<(StatusCode, Json<Run>), ApiError> {
    let client = app.pool.get().await?;
    if load(&client, &id).await?.replicas == 0 {
        return Err(ApiError::conflict("the workload is stopped"));
    }
    match tasks::request_run(&client, &id, &name).await {
        Ok(Some(run)) => Ok((StatusCode::ACCEPTED, Json(run))),
        Ok(None) => Err(no_task(&id, &name)),
        Err(error) if error.is_unique_violation() => {
            Err(ApiError::conflict("a run of this task is queued or running already"))
        }
        Err(error) => Err(error.into()),
    }
}
