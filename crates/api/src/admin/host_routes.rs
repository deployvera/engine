// SPDX-License-Identifier: FSL-1.1-ALv2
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
pub(super) async fn current(admin: &Admin) -> Result<(Snapshot, Option<f64>), Response> {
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
    let found = admin.coolify.get_now(false).await;
    let apps = super::customers::directory(coolify_data(&found).as_deref());
    let text: String = query.q.unwrap_or_default().chars().take(80).collect();
    let mode = Group::parse(query.group.as_deref());
    let body = host::host_page(&snapshot, age, &owners, &apps, status, mode, &text);
    Ok(page(&me, "host", "Konteynerler", &body))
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
    let body = host::container_page(found, owner, status, &me.csrf, &admin.protected);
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
    Ok(page(&me, "host", "İşlem geçmişi", &body))
}

#[derive(Deserialize)]
pub struct CoolifyQuery {
    q: Option<String>,
    refresh: Option<String>,
}

/// Shown (with a 3 s reload) until the first answer from Coolify is in.
pub(super) const LOADING: &str = "Coolify'dan yükleniyor…";
pub(super) const RELOAD_WHILE_LOADING: &str = "<meta http-equiv=\"refresh\" content=\"3\">";

pub(super) fn coolify_notes(found: &super::coolify::Fetched) -> Vec<String> {
    use super::coolify::Fetched;
    match found {
        Fetched::Disabled => {
            vec![
                "Bu motorda Coolify tanımlı değil (COOLIFY_API_URL ve COOLIFY_READ_TOKEN ayarla)."
                    .to_owned(),
            ]
        }
        Fetched::Failed(error, Some(data)) => {
            vec![format!("{error}; eski yanıt gösteriliyor{}.", data.age())]
        }
        Fetched::Failed(error, None) => vec![format!("{error}.")],
        Fetched::Refreshing(data) => vec![format!(
            "Coolify'ın son yanıtı gösteriliyor{}; yenisi alınıyor, birkaç saniye sonra sayfayı yenile.",
            data.age()
        )],
        Fetched::Loading => vec![LOADING.to_owned()],
        Fetched::Ok(_) => Vec::new(),
    }
}

pub(super) fn coolify_data(
    found: &super::coolify::Fetched,
) -> Option<std::sync::Arc<super::coolify::Data>> {
    use super::coolify::Fetched;
    match found {
        Fetched::Ok(data) | Fetched::Refreshing(data) | Fetched::Failed(_, Some(data)) => {
            Some(data.clone())
        }
        _ => None,
    }
}

/// Read-only explorer of Coolify, fetched on demand (cached 30 s in memory).
pub async fn coolify_page(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Query(query): Query<CoolifyQuery>,
) -> Result<Response, Response> {
    let found = admin.coolify.get_now(query.refresh.as_deref() == Some("1")).await;
    let (snapshot, _) = current(&admin).await?;
    let text: String = query.q.unwrap_or_default().chars().take(80).collect();
    let csrf = me.actor.allows(Scope::Write).then_some(me.csrf.as_str());
    let csrf = csrf.filter(|_| admin.coolify.enabled());
    let panel = admin.copier.panel(csrf).await;
    let body = match coolify_data(&found) {
        Some(data) => super::coolify_view::page(&data, &snapshot, &text, &coolify_notes(&found)),
        None => {
            let mut html: String = coolify_notes(&found)
                .iter()
                .map(|n| format!("<p class=\"note\">{}</p>", super::pages::esc(n)))
                .collect();
            if matches!(found, super::coolify::Fetched::Loading) {
                html.push_str(RELOAD_WHILE_LOADING);
            }
            html
        }
    };
    Ok(page(&me, "coolify", "Coolify kayıtları", &format!("{panel}{body}")))
}

/// Coolify against the host: what does not match, computed now.
pub async fn verify_page(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
) -> Result<Response, Response> {
    use super::owners::Lookup;
    let found = admin.coolify.get_now(false).await;
    let mut notes = coolify_notes(&found);
    let client = admin.app.pool.get().await.map_err(super::failed)?;
    let problems = contract::backups::problems(&client).await.map_err(super::failed)?;
    drop(client);
    let mut findings = super::backups_view::findings(&problems);
    let Some(data) = coolify_data(&found) else {
        let mut body = super::verify::page(&findings, &notes);
        if matches!(found, super::coolify::Fetched::Loading) {
            body.push_str(RELOAD_WHILE_LOADING);
        }
        return Ok(page(&me, "verify", "Taşıma kontrolü", &body));
    };
    let (snapshot, age) = current(&admin).await?;
    if age.is_none_or(|secs| secs > store::STALE_SECS) {
        notes.push(
            "Konteyner anlık görüntüsü eski veya yok. Konteynerler sayfasını açıp tekrar dene."
                .to_owned(),
        );
    }
    let uuids: Vec<String> = data
        .applications
        .iter()
        .chain(&data.databases)
        .chain(&data.services)
        .filter_map(|item| item.get("uuid").cloned())
        .collect();
    let resolved = admin.owners.resolve(&uuids).await;
    match resolved.status {
        Lookup::Disabled => {
            notes.push("Sahip kontrolü atlandı: sahip sorgusu tanımlı değil.".to_owned())
        }
        Lookup::Failed => notes.push("Sahip kontrolü atlandı: sahip bilgisi alınamadı.".to_owned()),
        Lookup::Ok => {}
    }
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0));
    let owners = (resolved.status == Lookup::Ok).then_some(&resolved.owners);
    let input = super::verify::Inputs { data: &data, snapshot: &snapshot, owners, now };
    findings.extend(super::verify::findings(&input));
    Ok(page(&me, "verify", "Taşıma kontrolü", &super::verify::page(&findings, &notes)))
}

pub async fn server_page(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
) -> Result<Response, Response> {
    let (snapshot, _) = current(&admin).await?;
    let age = host::facts_age(snapshot.facts.as_ref());
    let names = super::disk::names(&admin, &snapshot.containers).await;
    let live = super::server::live(snapshot.facts.as_ref()).await;
    let client = admin.app.pool.get().await.map_err(failed)?;
    let down = crate::status::controller_silent(&client).await.map_err(failed)?;
    drop(client);
    let facts = snapshot.facts.as_ref();
    let mut body = super::server::page(&live, facts, age, down, &me.csrf, &names);
    body.push_str(&super::history::server_charts(&admin).await?);
    Ok(page(&me, "server", "Sunucu", &body))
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
        "<p><a href=\"/host\">&larr; Konteynerler</a></p><p class=\"bad\">{}</p>",
        super::pages::esc(why)
    );
    let code = StatusCode::from_u16(status).unwrap_or(StatusCode::FORBIDDEN);
    (code, Html(super::pages::layout("Reddedildi", Some(super::viewer(me, "host")), &body)))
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
    let post = Method::POST;
    if form.container == store::MAINTENANCE_TARGET {
        let recent = store::accepted_last_minute(&client, &me.actor.name).await.map_err(failed)?;
        let decision = host::decide_maintenance(
            me.actor.allows(Scope::Admin),
            &form.action,
            &form.confirm,
            recent,
        );
        let target = store::MAINTENANCE_TARGET;
        return Ok(match decision {
            Decision::Accept => {
                store::insert_action(
                    &client,
                    target,
                    target,
                    &form.action,
                    &me.actor.name,
                    "pending",
                    None,
                )
                .await
                .map_err(failed)?;
                record(&admin.app, &me.actor.name, &post, "/host/actions", 303).await;
                Redirect::to("/host/actions").into_response()
            }
            Decision::Refuse(status, why) => {
                if store::is_maintenance(&form.action) {
                    let row = store::insert_action(
                        &client,
                        target,
                        target,
                        &form.action,
                        &me.actor.name,
                        "refused",
                        Some(&why),
                    );
                    row.await.map_err(failed)?;
                }
                record(&admin.app, &me.actor.name, &post, "/host/actions", status).await;
                refused(&me, status, &why)
            }
        });
    }
    let (snapshot, _) = store::snapshot_get(&client).await.map_err(failed)?;
    let found = store::is_short_id(&form.container)
        .then(|| snapshot.containers.iter().find(|c| c.id == form.container))
        .flatten();
    let recent = store::accepted_last_minute(&client, &me.actor.name).await.map_err(failed)?;
    let decision = host::decide(
        me.actor.allows(Scope::Admin),
        &form.action,
        found,
        &form.confirm,
        recent,
        &admin.protected,
    );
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
            Ok(refused(&me, 404, "son anlık görüntüde böyle bir konteyner yok"))
        }
    }
}
