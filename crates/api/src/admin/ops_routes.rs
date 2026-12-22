// SPDX-License-Identifier: AGPL-3.0-only
//! Handlers of the operator console: every button is a `POST` on the signed-in router, so the
//! session and the CSRF layer cover it. Each handler asks `ops::check` first (shadow workloads,
//! scope, typed confirmation), writes an audit row for the outcome, refusals included, and then
//! calls the same internal function the `/v1` endpoint calls, so validation lives in one place.
//! Nothing here runs by itself: every action starts with an operator's click.

use super::ops::{self, Action, Confirm};
use super::ops_view::{self, Can};
use super::workload_form::{self, WorkloadForm};
use super::{Admin, Signed, failed, not_found, page, pages};
use crate::access::{Scope, record};
use crate::error::ApiError;
use crate::{lifecycle, logs, releases, workloads};
use axum::Json;
use axum::extract::{Extension, Form, Path, Query, State};
use axum::http::{Method, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use contract::model::{valid_env_key, valid_workload_id};
use contract::store;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};

/// What the live-log page and a plain read return at most.
const LOG_TAIL_LINES: u32 = 200;
const LOG_PAGE_BYTES: usize = 2 * 1024 * 1024;

pub fn can(me: &Signed) -> Can {
    Can { deploy: me.actor.allows(Scope::Deploy), write: me.actor.allows(Scope::Write) }
}

/// A page for a refused or failed action, with the status the API would have used.
fn refusal(me: &Signed, status: StatusCode, why: &str, id: &str) -> Response {
    let back = if valid_workload_id(id) {
        format!("<a href=\"/workloads/{0}\">&larr; {0}</a>", pages::esc(id))
    } else {
        "<a href=\"/workloads\">&larr; Workloads</a>".to_owned()
    };
    let body = format!("<p>{back}</p><p class=\"bad\">{}</p>", pages::esc(why));
    (status, Html(pages::layout("Refused", Some(super::viewer(me, "workloads")), &body)))
        .into_response()
}

async fn audit(admin: &Admin, me: &Signed, path: &str, status: u16) {
    record(&admin.app, &me.actor.name, &Method::POST, path, status).await;
}

/// `ops::check` plus the audit row of a refusal.
async fn gate(
    admin: &Admin,
    me: &Signed,
    id: &str,
    needed: Scope,
    confirm: Confirm<'_>,
    path: &str,
) -> Result<(), Response> {
    let allowed = me.actor.allows(needed);
    let Err(refused) = ops::check(id, allowed, needed, confirm) else { return Ok(()) };
    audit(admin, me, path, refused.status.as_u16()).await;
    Err(refusal(me, refused.status, &refused.why, id))
}

/// Ends a handler: the audit row, then a redirect with a notice code or the failure page.
async fn finish(
    admin: &Admin,
    me: &Signed,
    id: &str,
    path: &str,
    outcome: Result<&'static str, ApiError>,
) -> Response {
    match outcome {
        Ok(code) => {
            audit(admin, me, path, 303).await;
            Redirect::to(&format!("/workloads/{id}?done={code}")).into_response()
        }
        Err(error) => {
            audit(admin, me, path, error.status().as_u16()).await;
            refusal(me, error.status(), error.detail(), id)
        }
    }
}

/// A body for a `/v1` handler, built from JSON this module made itself; the message never carries
/// the offending value.
fn typed<T: DeserializeOwned>(value: Value) -> Result<T, ApiError> {
    serde_json::from_value(value).map_err(|_| ApiError::bad_request("the form is not valid"))
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct ActionForm {
    confirm: String,
    git_ref: String,
    release: String,
}

async fn run(
    admin: &Admin,
    me: &Signed,
    id: &str,
    action: Action,
    form: &ActionForm,
) -> Result<(), ApiError> {
    let app = admin.app.clone();
    let actor = me.actor.clone();
    let id = Path(id.to_owned());
    match action {
        Action::Deploy => {
            let git_ref = form.git_ref.trim();
            let body = if git_ref.is_empty() { json!({}) } else { json!({ "ref": git_ref }) };
            let body = Some(Json(typed(body)?));
            lifecycle::deploy(State(app), Extension(actor), id, body).await.map(|_| ())
        }
        Action::Restart => lifecycle::restart(State(app), id).await.map(|_| ()),
        Action::Stop => lifecycle::stop(State(app), id).await.map(|_| ()),
        Action::Start => lifecycle::start(State(app), id).await.map(|_| ()),
        Action::Rollback => {
            let release = match form.release.trim() {
                "" => json!({}),
                text => {
                    json!({ "release": text.parse::<i64>().map_err(|_| ApiError::bad_request("release must be a number"))? })
                }
            };
            lifecycle::rollback(State(app), id, Some(Json(typed(release)?))).await.map(|_| ())
        }
        Action::Delete => workloads::remove(
            State(app),
            id,
            axum::extract::Query(workloads::RemoveQuery::default()),
        )
        .await
        .map(|_| ()),
    }
}

/// `POST /workloads/{id}/actions/{action}`.
pub async fn action(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path((id, name)): Path<(String, String)>,
    Form(form): Form<ActionForm>,
) -> Response {
    let (Some(action), true) = (Action::parse(&name), valid_workload_id(&id)) else {
        return not_found(&me);
    };
    let path = format!("/workloads/{id}/actions/{name}");
    let confirm =
        if action.destructive() { Confirm::Typed(&form.confirm) } else { Confirm::NotNeeded };
    if let Err(response) = gate(&admin, &me, &id, action.scope(), confirm, &path).await {
        return response;
    }
    let outcome = run(&admin, &me, &id, action, &form).await;
    if action == Action::Delete && outcome.is_ok() {
        audit(&admin, &me, &path, 200).await;
        let body = format!(
            "<p>Workload {} was deleted.</p><p><a href=\"/workloads\">Workloads</a></p>",
            pages::esc(&id)
        );
        return page(&me, "workloads", "Deleted", &body);
    }
    finish(&admin, &me, &id, &path, outcome.map(|()| notice_code(action))).await
}

fn notice_code(action: Action) -> &'static str {
    action.name()
}

fn with_status(status: StatusCode, mut response: Response) -> Response {
    *response.status_mut() = status;
    response
}

fn needs_write(me: &Signed, title: &str) -> Option<Response> {
    (!me.actor.allows(Scope::Write)).then(|| {
        let body = "<p>This session's token lacks the write scope; the page is read-only.</p>";
        with_status(StatusCode::FORBIDDEN, page(me, "workloads", title, body))
    })
}

/// `GET /workloads/new`.
pub async fn create_page(Extension(me): Extension<Signed>) -> Response {
    if let Some(response) = needs_write(&me, "New workload") {
        return response;
    }
    page(&me, "workloads", "New workload", &workload_form::create_form(&me.csrf))
}

/// `POST /workloads/new`.
pub async fn create(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Form(form): Form<WorkloadForm>,
) -> Response {
    let id = form.id.trim().to_owned();
    let path =
        format!("/workloads/{}/create", if valid_workload_id(&id) { id.as_str() } else { "-" });
    if let Err(response) = gate(&admin, &me, &id, Scope::Write, Confirm::NotNeeded, &path).await {
        return response;
    }
    let outcome = async {
        let body = workload_form::create_body(&form).map_err(ApiError::bad_request)?;
        let body = Json(typed(body)?);
        let _ =
            workloads::create(State(admin.app.clone()), Extension(me.actor.clone()), None, body)
                .await?;
        Ok::<_, ApiError>("created")
    }
    .await;
    finish(&admin, &me, &id, &path, outcome).await
}

/// `GET /workloads/{id}/edit`.
pub async fn edit_page(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(id): Path<String>,
) -> Result<Response, Response> {
    let client = admin.app.pool.get().await.map_err(failed)?;
    let Some(found) = store::get_workload(&client, &id).await.map_err(failed)? else {
        return Ok(not_found(&me));
    };
    if ops::is_automation(&id) {
        let body = "<p>This workload belongs to the shadow-build automation: read-only here.</p>";
        return Ok(with_status(StatusCode::FORBIDDEN, page(&me, "workloads", "Edit", body)));
    }
    if let Some(response) = needs_write(&me, "Edit") {
        return Ok(response);
    }
    Ok(page(
        &me,
        "workloads",
        &format!("Edit {}", found.id),
        &workload_form::edit_form(&me.csrf, &found),
    ))
}

/// `POST /workloads/{id}/edit`.
pub async fn edit(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(id): Path<String>,
    Form(form): Form<WorkloadForm>,
) -> Response {
    if !valid_workload_id(&id) {
        return not_found(&me);
    }
    let path = format!("/workloads/{id}/edit");
    if let Err(response) = gate(&admin, &me, &id, Scope::Write, Confirm::NotNeeded, &path).await {
        return response;
    }
    let outcome = async {
        let client = admin.app.pool.get().await?;
        let current = workloads::load(&client, &id).await?;
        drop(client);
        let edit = workload_form::edit_body(&form, &current).map_err(ApiError::bad_request)?;
        if edit.changes_hosts {
            let typed_id = Confirm::Typed(&form.confirm);
            if let Err(refused) = ops::check(&id, true, Scope::Write, typed_id) {
                return Err(ApiError::bad_request(refused.why));
            }
        }
        if edit.patch.as_object().is_some_and(|fields| fields.is_empty()) {
            return Ok::<_, ApiError>("unchanged");
        }
        let body = Json(typed(edit.patch)?);
        let update = workloads::update(
            State(admin.app.clone()),
            Extension(me.actor.clone()),
            Path(id.clone()),
            body,
        );
        let _ = update.await?;
        Ok("edited")
    }
    .await;
    finish(&admin, &me, &id, &path, outcome).await
}

/// Variables as `(value, scope)` by name. The values live in this map and in the body handed to
/// `releases::env_replace` only: they are never rendered, logged or put in an error.
async fn current_env(
    admin: &Admin,
    id: &str,
) -> Result<BTreeMap<String, (String, &'static str)>, ApiError> {
    let client = admin.app.pool.get().await?;
    let scopes = store::env_entries(&client, id).await?;
    let mut values: HashMap<String, String> =
        store::env_pairs(&client, id).await?.into_iter().collect();
    values.extend(store::build_pairs(&client, id).await?);
    Ok(scopes
        .into_iter()
        .filter_map(|(key, scope)| values.remove(&key).map(|value| (key, (value, scope.as_str()))))
        .collect())
}

async fn replace_env(
    admin: &Admin,
    id: &str,
    vars: BTreeMap<String, (String, &'static str)>,
) -> Result<(), ApiError> {
    let vars: serde_json::Map<String, Value> = vars
        .into_iter()
        .map(|(key, (value, scope))| (key, json!({ "value": value, "scope": scope })))
        .collect();
    let body = Json(typed(json!({ "vars": vars }))?);
    releases::env_replace(State(admin.app.clone()), Path(id.to_owned()), body).await.map(|_| ())
}

/// No `Debug`: the value must never reach a log through a derived impl.
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct EnvForm {
    key: String,
    value: String,
    scope: String,
    confirm: String,
}

fn env_path(id: &str, verb: &str, key: &str) -> String {
    if valid_env_key(key) {
        format!("/workloads/{id}/env/{verb}/{key}")
    } else {
        format!("/workloads/{id}/env/{verb}")
    }
}

/// `POST /workloads/{id}/env/set`: adds or replaces one variable, keeping the others.
pub async fn env_set(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(id): Path<String>,
    Form(form): Form<EnvForm>,
) -> Response {
    if !valid_workload_id(&id) {
        return not_found(&me);
    }
    let key = form.key.trim().to_owned();
    let path = env_path(&id, "set", &key);
    if let Err(response) = gate(&admin, &me, &id, Scope::Write, Confirm::NotNeeded, &path).await {
        return response;
    }
    let outcome = async {
        let scope = ["runtime", "build", "both"]
            .into_iter()
            .find(|scope| *scope == form.scope)
            .ok_or_else(|| ApiError::bad_request("scope must be runtime, build or both"))?;
        let mut vars = current_env(&admin, &id).await?;
        vars.insert(key.clone(), (form.value.clone(), scope));
        replace_env(&admin, &id, vars).await?;
        Ok::<_, ApiError>("env_set")
    }
    .await;
    finish(&admin, &me, &id, &path, outcome).await
}

/// `POST /workloads/{id}/env/remove`: drops one variable, with the workload id typed.
pub async fn env_remove(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(id): Path<String>,
    Form(form): Form<EnvForm>,
) -> Response {
    if !valid_workload_id(&id) {
        return not_found(&me);
    }
    let key = form.key.trim().to_owned();
    let path = env_path(&id, "remove", &key);
    if let Err(response) =
        gate(&admin, &me, &id, Scope::Write, Confirm::Typed(&form.confirm), &path).await
    {
        return response;
    }
    let outcome = async {
        let mut vars = current_env(&admin, &id).await?;
        if vars.remove(&key).is_none() {
            return Err(ApiError::not_found(format!("{id} has no variable {key:?}")));
        }
        replace_env(&admin, &id, vars).await?;
        Ok::<_, ApiError>("env_removed")
    }
    .await;
    finish(&admin, &me, &id, &path, outcome).await
}

fn logs_query(follow: bool) -> Result<Query<logs::LogsQuery>, ApiError> {
    typed(json!({ "tail": LOG_TAIL_LINES, "follow": follow })).map(Query)
}

/// `GET /workloads/{id}/logs`: the last lines as text; `/static/logs.js` follows the stream.
pub async fn logs_page(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(id): Path<String>,
) -> Result<Response, Response> {
    let client = admin.app.pool.get().await.map_err(failed)?;
    if store::get_workload(&client, &id).await.map_err(failed)?.is_none() {
        return Ok(not_found(&me));
    }
    drop(client);
    let query = logs_query(false).map_err(|error| failed(error.detail()))?;
    let (tail, note) =
        match logs::container_logs(State(admin.app.clone()), Path(id.clone()), query).await {
            Ok(response) => {
                let bytes = axum::body::to_bytes(response.into_body(), LOG_PAGE_BYTES)
                    .await
                    .unwrap_or_default();
                (String::from_utf8_lossy(&bytes).into_owned(), None)
            }
            Err(error) => (String::new(), Some(error.detail().to_owned())),
        };
    Ok(page(
        &me,
        "workloads",
        &format!("Logs of {id}"),
        &ops_view::logs_page(&id, &tail, note.as_deref()),
    ))
}

/// `GET /workloads/{id}/logs/stream`: the `/v1` follow stream (server-sent events), same origin.
pub async fn logs_stream(State(admin): State<Admin>, Path(id): Path<String>) -> Response {
    let query = match logs_query(true) {
        Ok(query) => query,
        Err(error) => return error.into_response(),
    };
    logs::container_logs(State(admin.app), Path(id), query)
        .await
        .unwrap_or_else(IntoResponse::into_response)
}
