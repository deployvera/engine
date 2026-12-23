// SPDX-License-Identifier: FSL-1.1-ALv2
//! The buttons of the backups tab. Same rules as `ops_routes`: scope, typed confirmation and an
//! audit row first, then the function behind the `/v1` endpoint.

use super::ops::Confirm;
use super::ops_routes::{finish, gate};
use super::{Admin, Signed, not_found};
use crate::access::Scope;
use crate::backups::{self, MoveBody, RestoreBody};
use crate::error::ApiError;
use axum::extract::{Extension, Form, Path, State};
use axum::response::Response;
use axum::{Json, http::StatusCode};
use contract::backups::Schedule;
use contract::model::valid_workload_id;
use serde::Deserialize;

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct BackupForm {
    cron: String,
    keep: String,
    /// The new database: to create (restore) or to link (move). For volumes, the stopped workload.
    target: String,
    app: String,
    confirm: String,
}

/// `POST /workloads/{id}/backups/{run|schedule|unschedule|move}`.
pub async fn verb(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path((id, verb)): Path<(String, String)>,
    Form(form): Form<BackupForm>,
) -> Response {
    let known = ["run", "schedule", "unschedule", "move"].contains(&verb.as_str());
    let moving = verb == "move";
    if !known || !valid_workload_id(&id) || (moving && !valid_workload_id(&form.app)) {
        return not_found(&me);
    }
    let path = format!("/workloads/{id}/backups/{verb}");
    let confirm = if moving { Confirm::Typed(&form.confirm) } else { Confirm::NotNeeded };
    if let Err(response) = gate(&admin, &me, &id, Scope::Write, confirm, &path).await {
        return response;
    }
    let (app, target) = (State(admin.app.clone()), Path(id.clone()));
    let outcome = async {
        Ok::<_, ApiError>(match verb.as_str() {
            "run" => backups::run(app, target).await.map(|_| "backup_run")?,
            "unschedule" => {
                let _: StatusCode = backups::delete_schedule(app, target).await?;
                "backup_unscheduled"
            }
            "move" => {
                let link = Path((form.app.clone(), id.clone()));
                let body = Json(MoveBody { to: form.target.trim().to_owned() });
                backups::move_link(app, None, link, body).await.map(|_| "backup_moved")?
            }
            _ => {
                let keep = form.keep.trim().parse().map_err(|_| {
                    ApiError::bad_request("saklanacak yedek sayısı tam sayı olmalı")
                })?;
                let schedule = Schedule { cron: form.cron.trim().to_owned(), keep, enabled: true };
                backups::put_schedule(app, target, Json(schedule))
                    .await
                    .map(|_| "backup_scheduled")?
            }
        })
    }
    .await;
    finish(&admin, &me, &id, &path, outcome).await
}

/// `POST /workloads/{id}/backups/{backup}/restore`.
pub async fn restore(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path((id, backup)): Path<(String, i64)>,
    Form(form): Form<BackupForm>,
) -> Response {
    let target = form.target.trim().to_owned();
    // A volume restore writes into an existing workload.
    if !valid_workload_id(&id) || super::ops::is_automation(&target) {
        return not_found(&me);
    }
    let path = format!("/workloads/{id}/backups/{backup}/restore");
    let confirm = Confirm::Typed(&form.confirm);
    if let Err(response) = gate(&admin, &me, &id, Scope::Write, confirm, &path).await {
        return response;
    }
    let body = Json(RestoreBody { id: target });
    let (app, actor) = (State(admin.app.clone()), Extension(me.actor.clone()));
    let outcome = backups::restore(app, actor, None, Path((id.clone(), backup)), body)
        .await
        .map(|_| "backup_restored");
    finish(&admin, &me, &id, &path, outcome).await
}
