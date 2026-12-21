// SPDX-License-Identifier: AGPL-3.0-only
//! Handlers of the Host pages. Everything that changes anything is a `POST` on the signed-in
//! router, so the session and the CSRF layer cover it; the API only queues the request, the
//! controller (which has Docker) executes it.

use super::host::{self, Decision, Group};
use super::{Admin, Signed, failed, not_found, page};
use crate::access::{Scope, record};
use axum::Json;
use axum::extract::{Extension, Form, Path, Query, State};
use axum::http::{Method, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use contract::host as store;
use contract::host::{Kind, Snapshot};
use serde::Deserialize;
use std::collections::HashMap;

const HISTORY_ROWS: i64 = 50;

#[derive(Deserialize)]
pub struct HostQuery {
    q: Option<String>,
    group: Option<String>,
}

/// The latest snapshot and its age; also tells the controller somebody is looking.
async fn current(admin: &Admin) -> Result<(Snapshot, Option<f64>), Response> {
    let client = admin.app.pool.get().await.map_err(failed)?;
    store::want(&client).await.map_err(failed)?;
    store::snapshot_get(&client).await.map_err(failed)
}

async fn owners_of(
    admin: &Admin,
    snapshot: &Snapshot,
) -> (HashMap<String, super::owners::Owner>, super::owners::Lookup) {
    let uuids: Vec<String> = snapshot
        .containers
        .iter()
        .filter(|c| c.kind == Kind::CoolifyApp)
        .filter_map(|c| c.resource_uuid.clone())
        .collect();
    let resolved = admin.owners.resolve(&uuids).await;
    (resolved.owners, resolved.status)
}

pub async fn host_page(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Query(query): Query<HostQuery>,
) -> Result<Response, Response> {
    let (snapshot, age) = current(&admin).await?;
    let (owners, status) = owners_of(&admin, &snapshot).await;
    let text: String = query.q.unwrap_or_default().chars().take(80).collect();
    let mode = Group::parse(query.group.as_deref());
    let body = host::host_page(&snapshot, age, &owners, status, mode, &text);
    Ok(page(&me, "host", "Host", &body))
}

/// What the open page polls every 5 seconds. Same session and `Host`/`Origin` guard as a page;
/// no owner data, no lookups.
pub async fn host_json(State(admin): State<Admin>) -> Result<Response, Response> {
    let (snapshot, age) = current(&admin).await?;
    Ok(Json(host::live_json(&snapshot, age)).into_response())
}

pub async fn container_page(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(id): Path<String>,
) -> Result<Response, Response> {
    if !store::is_short_id(&id) {
        return Ok(not_found(&me));
    }
    let (snapshot, _) = current(&admin).await?;
    let Some(found) = snapshot.containers.iter().find(|c| c.id == id) else {
        return Ok(not_found(&me));
    };
    let (owners, status) = owners_of(&admin, &snapshot).await;
    let owner = found.resource_uuid.as_ref().and_then(|uuid| owners.get(uuid));
    let body = host::container_page(found, owner, status, &me.csrf);
    Ok(page(&me, "host", &found.name, &body))
}

pub async fn actions_page(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
) -> Result<Response, Response> {
    let client = admin.app.pool.get().await.map_err(failed)?;
    let rows = store::recent_actions(&client, HISTORY_ROWS).await.map_err(failed)?;
    let mut body = host::actions_page(&rows);
    if host::any_open(&rows) {
        // No script needed: the browser reloads while a request is still open.
        body.push_str("<meta http-equiv=\"refresh\" content=\"5\">");
    }
    Ok(page(&me, "host", "Container actions", &body))
}

#[derive(Deserialize)]
pub struct ActionForm {
    container: String,
    action: String,
    #[serde(default)]
    confirm: String,
}

fn refused(me: &Signed, status: u16, why: &str) -> Response {
    let body = format!(
        "<p><a href=\"/host\">&larr; Host</a></p><p class=\"bad\">{}</p>",
        super::pages::esc(why)
    );
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::FORBIDDEN);
    (code, Html(super::pages::layout("Refused", Some(super::viewer(me, "host")), &body)))
        .into_response()
}

/// Queues a start, stop or restart. The container comes from the latest snapshot (its name, not
/// the form's, is what the typed confirmation is compared with); every outcome, refusals
/// included, becomes a row of `engine.container_actions`, and an audit row of the usual log.
pub async fn post_action(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Form(form): Form<ActionForm>,
) -> Result<Response, Response> {
    let client = admin.app.pool.get().await.map_err(failed)?;
    let (snapshot, _) = store::snapshot_get(&client).await.map_err(failed)?;
    let found = store::is_short_id(&form.container)
        .then(|| snapshot.containers.iter().find(|c| c.id == form.container))
        .flatten();
    let recent = store::accepted_last_minute(&client, &me.actor.name).await.map_err(failed)?;
    let decision =
        host::decide(me.actor.allows(Scope::Admin), &form.action, found, &form.confirm, recent);
    let post = Method::POST;
    match (decision, found) {
        (Decision::Accept, Some(container)) => {
            store::insert_action(
                &client,
                &container.id,
                &container.name,
                &form.action,
                &me.actor.name,
                "pending",
                None,
            )
            .await
            .map_err(failed)?;
            record(&admin.app, &me.actor.name, &post, "/host/actions", 303).await;
            Ok(Redirect::to("/host/actions").into_response())
        }
        (Decision::Refuse(status, why), found) => {
            // A refusal that names a container the snapshot knows is part of the trail.
            if let (Some(container), true) = (found, store::ACTIONS.contains(&form.action.as_str()))
            {
                store::insert_action(
                    &client,
                    &container.id,
                    &container.name,
                    &form.action,
                    &me.actor.name,
                    "refused",
                    Some(&why),
                )
                .await
                .map_err(failed)?;
            }
            record(&admin.app, &me.actor.name, &post, "/host/actions", status).await;
            Ok(refused(&me, status, &why))
        }
        (Decision::Accept, None) => {
            Ok(refused(&me, 404, "no such container in the latest snapshot"))
        }
    }
}
