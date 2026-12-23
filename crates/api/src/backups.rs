// SPDX-License-Identifier: FSL-1.1-ALv2
//! Backups of managed databases and of workload volumes: schedule, run now, list, restore (into a
//! new database, or into a stopped workload with empty volumes), and move an application's link. The controller does the work (`controller::backups`).

use crate::AppState;
use crate::access::{Actor, RUNTIME_PREFIX, RuntimeOnly};
use crate::error::ApiError;
use crate::workloads::{self, check_links, load};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::{Extension, Json};
use contract::backups::{self, Backup, Restore, Schedule};
use contract::model::{Spec, Workload};
use contract::store::{self, WorkloadPatch};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio_postgres::Client;

#[derive(Debug, Serialize)]
pub struct Overview {
    schedule: Option<Schedule>,
    backups: Vec<Backup>,
    restores: Vec<Restore>,
}

/// A workload with something to back up: a database, or volumes.
async fn load_backable(client: &Client, id: &str) -> Result<Workload, ApiError> {
    let workload = load(client, id).await?;
    if workload.spec.compose.is_some() {
        return Err(ApiError::bad_request(format!(
            "{id} is a Compose workload: its volumes are not backed up"
        )));
    }
    if workload.spec.database.is_none() && !backups::backs_up_volumes(&workload.spec) {
        return Err(ApiError::bad_request(format!(
            "{id} is not a managed database and has no volumes: nothing to back up"
        )));
    }
    Ok(workload)
}

/// A deleted workload still answers here as long as it has backups.
pub async fn list(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Overview>, ApiError> {
    let client = app.pool.get().await?;
    let backups = backups::backups(&client, &id).await?;
    if backups.is_empty() {
        load_backable(&client, &id).await?;
    }
    Ok(Json(Overview {
        schedule: backups::schedule(&client, &id).await?,
        backups,
        restores: backups::restores(&client, &id).await?,
    }))
}

pub async fn put_schedule(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Json(schedule): Json<Schedule>,
) -> Result<Json<Schedule>, ApiError> {
    schedule.check().map_err(ApiError::bad_request)?;
    let client = app.pool.get().await?;
    load_backable(&client, &id).await?;
    backups::put_schedule(&client, &id, &schedule).await?;
    Ok(Json(schedule))
}

pub async fn delete_schedule(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let client = app.pool.get().await?;
    if backups::delete_schedule(&client, &id).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::not_found(format!("{id} has no backup schedule")))
    }
}

pub async fn run(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> Result<(StatusCode, Json<Backup>), ApiError> {
    let client = app.pool.get().await?;
    // Volumes of a stopped workload can be read, and only then are they surely consistent.
    let workload = load_backable(&client, &id).await?;
    if workload.spec.database.is_some() && workload.replicas == 0 {
        return Err(ApiError::conflict("the database is stopped"));
    }
    match backups::request_backup(&client, &id).await {
        Ok(Some(backup)) => Ok((StatusCode::ACCEPTED, Json(backup))),
        Ok(None) => Err(ApiError::not_found(format!("no workload {id:?}"))),
        Err(error) if error.is_unique_violation() => {
            Err(ApiError::conflict("a backup of this workload is queued or running already"))
        }
        Err(error) => Err(error.into()),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestoreBody {
    /// Workload id of the database to create; for a volume backup, of the stopped workload whose
    /// empty volumes are filled.
    pub id: String,
}

#[derive(Debug, Serialize)]
pub struct Restoring {
    restore: Restore,
    workload: Workload,
}

/// A database backup: creates a new database like the one that was backed up (its own password),
/// starts it and queues the restore into it. An existing database is never a target: its id is
/// refused. A volume backup: queues the restore into an existing, stopped workload that has the
/// same volume names; the controller refuses it unless those volumes are empty.
pub async fn restore(
    State(app): State<AppState>,
    Extension(actor): Extension<Actor>,
    runtime: Option<Extension<RuntimeOnly>>,
    Path((id, backup)): Path<(String, i64)>,
    Json(body): Json<RestoreBody>,
) -> Result<(StatusCode, Json<Restoring>), ApiError> {
    let gone = || ApiError::conflict("this backup has no file to restore: it failed or is removed");
    let client = app.pool.get().await?;
    let (found, mut spec) = backups::backup(&client, &id, backup)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("{id} has no backup {backup}")))?;
    if found.status != "succeeded" || found.removed_at.is_some() {
        return Err(gone());
    }
    let Some(image) = spec.database.as_ref().map(|database| database.image()) else {
        let limited = runtime.is_some();
        return restore_volumes(&client, limited, backup, &spec, &body.id).await;
    };
    // A port belongs to one database.
    spec.vpn_port = None;
    // The pool is where the source runs today, not where it ran when the backup was made.
    if let Some(source) = store::get_workload(&client, &id).await? {
        spec.cgroup_parent = source.spec.cgroup_parent;
    }
    let new = serde_json::from_value(json!({ "id": body.id, "spec": spec }))
        .map_err(ApiError::internal)?;
    let (_, Json(workload)) =
        workloads::create(State(app.clone()), Extension(actor), runtime, Json(new)).await?;
    let Some(restore) = backups::request_restore(&client, backup, &workload).await? else {
        // Retention was faster. The new database never ran.
        store::delete_workload(&client, &workload.id).await?;
        return Err(gone());
    };
    store::enqueue_image(&client, &workload.id, &image, "restore").await?;
    Ok((StatusCode::ACCEPTED, Json(Restoring { restore, workload })))
}

async fn restore_volumes(
    client: &Client,
    runtime_only: bool,
    backup: i64,
    spec: &Spec,
    id: &str,
) -> Result<(StatusCode, Json<Restoring>), ApiError> {
    // The path was checked by the gate; the target comes in the body.
    if runtime_only && !id.starts_with(RUNTIME_PREFIX) {
        return Err(ApiError::forbidden_because("this token may only act on dv-* workloads"));
    }
    let workload = load_backable(client, id).await?;
    if workload.spec.database.is_some() {
        return Err(ApiError::bad_request("volumes cannot be restored into a database"));
    }
    if workload.replicas > 0 {
        return Err(ApiError::conflict(format!("{id} is running: stop it first")));
    }
    let has = |name: &str| workload.spec.volumes.iter().any(|volume| volume.name == name);
    if let Some(missing) = spec.volumes.iter().find(|volume| !has(&volume.name)) {
        return Err(ApiError::bad_request(format!("{id} has no volume named {}", missing.name)));
    }
    match backups::request_restore(client, backup, &workload).await {
        Ok(Some(restore)) => Ok((StatusCode::ACCEPTED, Json(Restoring { restore, workload }))),
        Ok(None) => Err(ApiError::conflict("this backup has no file to restore")),
        Err(error) if error.is_unique_violation() => Err(ApiError::conflict(format!(
            "{id} was a restore target already: use a new workload"
        ))),
        Err(error) => Err(error.into()),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MoveBody {
    pub to: String,
}

/// Points an application's link from a database to one that was restored from it. The network
/// follows at once, the variable with the application's next deploy or restart.
pub async fn move_link(
    State(app): State<AppState>,
    runtime: Option<Extension<RuntimeOnly>>,
    Path((id, database)): Path<(String, String)>,
    Json(body): Json<MoveBody>,
) -> Result<Json<Workload>, ApiError> {
    let client = app.pool.get().await?;
    let _room = app.admission_lock.lock().await; // the spec is read, changed and written back
    let mut spec = load(&client, &id).await?.spec;
    if spec.databases.iter().any(|link| link.id == body.to) {
        return Err(ApiError::conflict(format!("{id} is linked to {} already", body.to)));
    }
    let Some(link) = spec.databases.iter_mut().find(|link| link.id == database) else {
        return Err(ApiError::not_found(format!("{id} is not linked to {database:?}")));
    };
    let filled = match store::get_workload(&client, &body.to).await? {
        Some(target) => backups::restore_into(&client, &target).await?,
        None => None,
    };
    if !filled.is_some_and(|it| it.status == "succeeded" && it.source == database) {
        return Err(ApiError::conflict(format!(
            "{:?} does not hold a finished restore of {database}",
            body.to
        )));
    }
    link.id = body.to;
    check_links(&client, &spec, runtime.is_some()).await?;
    let patch = WorkloadPatch { spec: Some(spec), ..WorkloadPatch::default() };
    store::update_workload(&client, &id, &patch)
        .await?
        .map(Json)
        .ok_or_else(|| ApiError::not_found(format!("no workload {id:?}")))
}
