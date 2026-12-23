// SPDX-License-Identifier: FSL-1.1-ALv2
//! Handlers of the operator console: every button is a `POST` on the signed-in router, so the
//! session and the CSRF layer cover it. Each handler asks `ops::check` first (shadow workloads,
//! scope, typed confirmation), writes an audit row for the outcome, refusals included, and then
//! calls the same internal function the `/v1` endpoint calls, so validation lives in one place.
//! Nothing here runs by itself: every action starts with an operator's click.

use super::dotenv;
use super::ops::{self, Action, Confirm};
use super::ops_view::{self, Can};
use super::publish;
use super::runlog::{self, RunQuery};
use super::workload_form::{self, WorkloadForm};
use super::{Admin, Signed, failed, not_found, page, pages};
use crate::access::{Scope, record};
use crate::error::ApiError;
use crate::{lifecycle, logs, releases, tasks, workloads};
use axum::Json;
use axum::extract::{Extension, Form, Path, Query, State};
use axum::http::{Method, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use contract::model::{EnvScope, valid_env_key, valid_workload_id};
use contract::store;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

/// What the live-log page and a plain read return at most.
const LOG_TAIL_LINES: u32 = 200;
const LOG_PAGE_BYTES: usize = 2 * 1024 * 1024;

pub fn can(me: &Signed) -> Can {
    Can { deploy: me.actor.allows(Scope::Deploy), write: me.actor.allows(Scope::Write) }
}

/// A page for a refused or failed action, with the status the API would have used.
pub(super) fn refusal(me: &Signed, status: StatusCode, why: &str, id: &str) -> Response {
    let back = if valid_workload_id(id) {
        format!("<a href=\"/workloads/{0}\">&larr; {0}</a>", pages::esc(id))
    } else {
        "<a href=\"/workloads\">&larr; Tüm kaynaklar</a>".to_owned()
    };
    let body = format!("<p>{back}</p>{}", pages::alert(why));
    (status, Html(pages::layout("Reddedildi", Some(super::viewer(me, "workloads")), &body)))
        .into_response()
}

pub(super) async fn audit(admin: &Admin, me: &Signed, path: &str, status: u16) {
    record(&admin.app, &me.actor.name, &Method::POST, path, status).await;
}

/// `ops::check` plus the audit row of a refusal.
pub(super) async fn gate(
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
pub(super) async fn finish(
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
pub(super) fn typed<T: DeserializeOwned>(value: Value) -> Result<T, ApiError> {
    serde_json::from_value(value).map_err(|_| ApiError::bad_request("form geçersiz"))
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct ActionForm {
    /// The deploy's idempotency key; only the bulk actions set it.
    #[serde(skip)]
    client_request_id: Option<String>,
    confirm: String,
    git_ref: String,
    release: String,
    /// Deploy the commit of this release again: its number, or `live`.
    same_as: String,
    /// Not empty: build without the cache.
    no_cache: String,
}

impl ActionForm {
    pub(super) fn keyed(client_request_id: Option<String>) -> Self {
        Self { client_request_id, ..Self::default() }
    }
}

/// The commit of the release `which` (a number, or `live`) of a git workload; `None` where
/// there is none to pin (an image or a stored Compose text).
async fn same_commit(admin: &Admin, id: &str, which: &str) -> Result<Option<String>, ApiError> {
    let client = admin.app.pool.get().await?;
    let workload = workloads::load(&client, id).await?;
    if !matches!(workload.source, Some(contract::model::Source::Git { .. })) {
        return Ok(None);
    }
    let release = match which {
        "live" => workload.current_release,
        number => number.parse().ok(),
    };
    let release = release.ok_or_else(|| ApiError::bad_request("yayında bir sürüm yok"))?;
    // Never "the newest code" in its place: that is not what the button says.
    publish::commit_of_release(&client, id, release).await?.map(Some).ok_or_else(|| {
        ApiError::conflict("bu sürümün commit'i bilinmiyor; Yayınla ile dalı seçerek yayınla")
    })
}

pub(super) async fn run(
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
            let mut git_ref = form.git_ref.trim().to_owned();
            if !form.same_as.is_empty() {
                git_ref = same_commit(admin, &id.0, &form.same_as).await?.unwrap_or_default();
            }
            let mut body = json!({ "no_cache": !form.no_cache.is_empty() });
            if !git_ref.is_empty() {
                body["ref"] = git_ref.into();
            }
            if let Some(key) = &form.client_request_id {
                body["client_request_id"] = key.as_str().into();
            }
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
                    json!({ "release": text.parse::<i64>().map_err(|_| ApiError::bad_request("sürüm numarası sayı olmalı"))? })
                }
            };
            lifecycle::rollback(State(app), id, Some(Json(typed(release)?))).await.map(|_| ())
        }
        Action::Cancel => {
            let release = form
                .release
                .trim()
                .parse::<i64>()
                .map_err(|_| ApiError::bad_request("sürüm numarası sayı olmalı"))?;
            releases::cancel(State(app), Path((id.0, release))).await.map(|_| ()).map_err(|error| {
                if error.status() != StatusCode::CONFLICT {
                    return error;
                }
                ApiError::conflict(
                    "bu yayın artık iptal edilemez: bitmiş ya da yayına geçmiş. Yalnız sırada \
                     bekleyen veya derlenen yayın iptal edilir",
                )
            })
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
            "<p>{} silindi.</p><p><a href=\"/workloads\">Tüm kaynaklar</a></p>",
            pages::esc(&id)
        );
        return page(&me, "workloads", "Silindi", &body);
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
        let body = "<p>Bu oturumun anahtarında write yetkisi yok; sayfa salt okunur.</p>";
        with_status(StatusCode::FORBIDDEN, page(me, "workloads", title, body))
    })
}

/// `GET /workloads/new`.
pub async fn create_page(Extension(me): Extension<Signed>) -> Response {
    if let Some(response) = needs_write(&me, "Yeni uygulama") {
        return response;
    }
    let form = workload_form::create_form(&me.csrf, &workload_form::blank(), None);
    page(&me, "workloads", "Yeni uygulama", &form)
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
    if let Err(error) = &outcome {
        audit(&admin, &me, &path, error.status().as_u16()).await;
        let body = workload_form::create_form(&me.csrf, &form, Some(error.detail()));
        return with_status(error.status(), page(&me, "workloads", "Yeni uygulama", &body));
    }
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
        let body = "<p>Bu uygulama deneme derlemesi otomasyonuna ait, burada salt okunur.</p>";
        return Ok(with_status(StatusCode::FORBIDDEN, page(&me, "workloads", "Düzenle", body)));
    }
    if found.spec.compose_text().is_some() {
        return Ok(Redirect::to(&format!("/workloads/{id}?tab=service")).into_response());
    }
    if let Some(response) = needs_write(&me, "Düzenle") {
        return Ok(response);
    }
    Ok(page(
        &me,
        "workloads",
        &format!("{}: düzenle", found.id),
        &workload_form::edit_form(&me.csrf, &found, None),
    ))
}

/// `POST /workloads/{id}/edit`.
pub async fn edit(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(id): Path<String>,
    Form(form): Form<WorkloadForm>,
) -> Response {
    let form = WorkloadForm { id: id.clone(), ..form };
    if !valid_workload_id(&id) {
        return not_found(&me);
    }
    let path = format!("/workloads/{id}/edit");
    if let Err(response) = gate(&admin, &me, &id, Scope::Write, Confirm::NotNeeded, &path).await {
        return response;
    }
    let current = async {
        let client = admin.app.pool.get().await?;
        workloads::load(&client, &id).await
    }
    .await;
    let current = match current {
        Ok(current) => current,
        Err(error) => return finish(&admin, &me, &id, &path, Err(error)).await,
    };
    let outcome = async {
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
            None,
            Path(id.clone()),
            body,
        );
        let _ = update.await?;
        Ok("edited")
    }
    .await;
    if let Err(error) = &outcome {
        audit(&admin, &me, &path, error.status().as_u16()).await;
        let body = workload_form::edit_form(&me.csrf, &current, Some((&form, error.detail())));
        return with_status(error.status(), page(&me, "workloads", "Düzenle", &body));
    }
    finish(&admin, &me, &id, &path, outcome).await
}

/// No `Debug`: the value must never reach a log through a derived impl.
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct EnvForm {
    key: String,
    value: String,
    scope: String,
    confirm: String,
    lock: Option<String>,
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
        let scope = EnvScope::parse(&form.scope)
            .ok_or_else(|| ApiError::bad_request("kapsam runtime, build veya both olmalı"))?;
        // Browsers send the line breaks of a text area as CRLF; a key file with those is broken.
        let value = form.value.replace("\r\n", "\n");
        releases::env_set_one(&admin.app, &id, key.clone(), value, scope).await?;
        if form.lock.is_some() {
            let client = admin.app.pool.get().await?;
            contract::store::lock_env(&client, &id, &key).await?;
        }
        Ok::<_, ApiError>("env_set")
    }
    .await;
    finish(&admin, &me, &id, &path, outcome).await
}

/// `POST /workloads/{id}/env/bulk`: the `.env` text in `value` adds or replaces its variables and
/// keeps the others. A replaced one keeps its scope. Errors never carry the text.
pub async fn env_bulk(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(id): Path<String>,
    Form(form): Form<EnvForm>,
) -> Response {
    if !valid_workload_id(&id) {
        return not_found(&me);
    }
    let path = format!("/workloads/{id}/env/bulk");
    if let Err(response) = gate(&admin, &me, &id, Scope::Write, Confirm::NotNeeded, &path).await {
        return response;
    }
    let outcome = async {
        let parsed = dotenv::parse(&form.value).map_err(ApiError::bad_request)?;
        if parsed.is_empty() {
            return Err(ApiError::bad_request("metinde değişken yok"));
        }
        let client = admin.app.pool.get().await?;
        let known = store::env_entries(&client, &id).await?;
        drop(client);
        let mut set = serde_json::Map::new();
        for (key, (line, value)) in parsed {
            let scope = known.iter().find(|(name, _)| *name == key);
            let scope = scope.map_or(EnvScope::Runtime, |(_, scope)| *scope);
            if let Err(error) = releases::checked(key.clone(), value.clone(), scope) {
                let why = format!("{line}. satır ({key}): {}", error.detail());
                return Err(ApiError::bad_request(why));
            }
            set.insert(key, json!({ "value": value, "scope": scope.as_str() }));
        }
        let body = Json(typed(json!({ "set": set }))?);
        let _ = releases::env_change(State(admin.app.clone()), Path(id.clone()), body).await?;
        Ok("env_bulk")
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
        let client = admin.app.pool.get().await?;
        releases::check_env_writable(&client, &id).await?;
        if !store::remove_env_var(&client, &id, &key).await? {
            return Err(ApiError::not_found(format!("{id} uygulamasında {key:?} değişkeni yok")));
        }
        Ok::<_, ApiError>("env_removed")
    }
    .await;
    finish(&admin, &me, &id, &path, outcome).await
}

/// No `Debug`: a command may hold a secret.
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct TaskForm {
    name: String,
    service: String,
    cron: String,
    command: String,
    timeout: String,
    confirm: String,
}

/// `POST /workloads/{id}/tasks`: creates a task, or replaces the one with that name (which stays
/// enabled or disabled as it was).
pub async fn task_save(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(id): Path<String>,
    Form(form): Form<TaskForm>,
) -> Response {
    if !valid_workload_id(&id) {
        return not_found(&me);
    }
    let name = form.name.trim().to_owned();
    let path = if valid_workload_id(&name) {
        format!("/workloads/{id}/tasks/{name}/save")
    } else {
        format!("/workloads/{id}/tasks/save")
    };
    if let Err(response) = gate(&admin, &me, &id, Scope::Write, Confirm::NotNeeded, &path).await {
        return response;
    }
    let outcome = async {
        let client = admin.app.pool.get().await?;
        let existing = contract::tasks::list(&client, &id).await?;
        drop(client);
        let old = existing.iter().find(|t| t.name == name);
        // Saving a command must not take the schedule of a task with its name, nor give it one.
        if old.is_some_and(|t| t.input.cron.is_empty() != form.cron.trim().is_empty()) {
            return Err(ApiError::conflict(
                "bu ad hem komutta hem zamanlanmış görevde kullanılamaz; başka bir ad seç",
            ));
        }
        let enabled = old.is_none_or(|t| t.input.enabled);
        let mut body = json!({
            "cron": form.cron.trim(), "command": form.command.trim(), "enabled": enabled,
        });
        if !form.service.trim().is_empty() {
            body["service"] = form.service.trim().into();
        }
        match form.timeout.trim() {
            "" => {}
            text => {
                body["timeout_seconds"] = json!(text.parse::<u64>().map_err(|_| {
                    ApiError::bad_request("zaman aşımı saniye olarak tam sayı olmalı")
                })?);
            }
        }
        let body = Json(typed(body)?);
        let _ = tasks::put(State(admin.app.clone()), Path((id.clone(), name)), body).await?;
        Ok::<_, ApiError>("task_saved")
    }
    .await;
    finish(&admin, &me, &id, &path, outcome).await
}

/// `POST /workloads/{id}/tasks/{name}/{run|enable|disable|remove}`.
pub async fn task_verb(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path((id, name, verb)): Path<(String, String, String)>,
    Form(form): Form<TaskForm>,
) -> Response {
    let known = ["run", "enable", "disable", "remove"].contains(&verb.as_str());
    if !known || !valid_workload_id(&id) || !valid_workload_id(&name) {
        return not_found(&me);
    }
    let path = format!("/workloads/{id}/tasks/{name}/{verb}");
    let scope = if verb == "run" { Scope::Deploy } else { Scope::Write };
    let confirm = if verb == "remove" { Confirm::Typed(&form.confirm) } else { Confirm::NotNeeded };
    if let Err(response) = gate(&admin, &me, &id, scope, confirm, &path).await {
        return response;
    }
    let target = Path((id.clone(), name.clone()));
    let app = State(admin.app.clone());
    let outcome = async {
        Ok::<_, ApiError>(match verb.as_str() {
            "run" => tasks::run(app, target).await.map(|_| "task_run")?,
            "remove" => tasks::remove(app, target).await.map(|_| "task_removed")?,
            _ => {
                let client = admin.app.pool.get().await?;
                let enable = verb == "enable";
                if !contract::tasks::set_enabled(&client, &id, &name, enable).await? {
                    return Err(ApiError::not_found(format!(
                        "{id} uygulamasında {name:?} görevi yok"
                    )));
                }
                if enable { "task_enabled" } else { "task_disabled" }
            }
        })
    }
    .await;
    finish(&admin, &me, &id, &path, outcome).await
}

/// The part of a Compose workload whose log is wanted.
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct PartQuery {
    service: Option<String>,
}

fn logs_query(follow: bool, part: &PartQuery) -> Result<Query<logs::LogsQuery>, ApiError> {
    let mut query = json!({ "tail": LOG_TAIL_LINES, "follow": follow });
    if let Some(service) = &part.service {
        query["service"] = service.as_str().into();
    }
    typed(query).map(Query)
}

/// `GET /workloads/{id}/logs`: the last lines as text; `/static/logview.js` follows the stream.
pub async fn logs_page(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(id): Path<String>,
    Query(run): Query<RunQuery>,
    Query(part): Query<PartQuery>,
) -> Result<Response, Response> {
    let client = admin.app.pool.get().await.map_err(failed)?;
    let Some(found) = store::get_workload(&client, &id).await.map_err(failed)? else {
        return Ok(not_found(&me));
    };
    let env = store::env_entries(&client, &id).await.map_err(failed)?;
    let services = crate::node::services(&client, &found).await.map_err(|e| failed(e.detail()))?;
    drop(client);
    let parts = ops_view::log_parts(&found, &services, part.service.as_deref());
    let title = format!("{id} çalışma kaydı");
    // A Compose workload whose log is not collected: the first part, until another is chosen.
    let first = || services.first().filter(|_| !collected_key(&id)).cloned();
    let part = PartQuery { service: part.service.or_else(first) };
    let query = logs_query(false, &part).map_err(|error| failed(error.detail()))?;
    let answer = logs::container_logs(State(admin.app.clone()), Path(id.clone()), query).await;
    // Without Docker (or for a Compose workload, whose containers the path above cannot pick by
    // itself) the collected log serves the engine's own names.
    let collected = collected_key(&id)
        && answer.as_ref().is_err_and(|error| {
            part.service.is_none()
                && (error.status() == StatusCode::SERVICE_UNAVAILABLE
                    || found.spec.compose.is_some())
        });
    if collected {
        if !me.actor.allows(Scope::Admin) {
            return Err(not_found(&me));
        }
        let names: Vec<String> = env.into_iter().map(|(name, _)| name).collect();
        let section = runlog::section(&admin.app_logs, &id, &names, &[], &run).await;
        let body = ops_view::run_log_page(&me.csrf, can(&me), &found, &(parts + &section));
        return Ok(page(&me, "projects", &title, &body));
    }
    let (tail, note) = match answer {
        Ok(response) => {
            let bytes = axum::body::to_bytes(response.into_body(), LOG_PAGE_BYTES)
                .await
                .unwrap_or_default();
            (String::from_utf8_lossy(&bytes).into_owned(), None)
        }
        Err(error) => (String::new(), Some(super::parts_view::plain(error).detail().to_owned())),
    };
    let stream = part.service.map_or_else(String::new, |s| format!("?service={}", pages::esc(&s)));
    Ok(page(
        &me,
        "projects",
        &title,
        &ops_view::logs_page(&me.csrf, can(&me), &found, &tail, note.as_deref(), &parts, &stream),
    ))
}

/// The collector keeps engine containers under `dv-<12 hex>` names only.
fn collected_key(id: &str) -> bool {
    id.strip_prefix("dv-").is_some_and(|rest| {
        rest.len() == 12 && rest.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// `GET /workloads/{id}/logs/stream`: the `/v1` follow stream (server-sent events), same origin.
pub async fn logs_stream(
    State(admin): State<Admin>,
    Path(id): Path<String>,
    Query(part): Query<PartQuery>,
) -> Response {
    let query = match logs_query(true, &part) {
        Ok(query) => query,
        Err(error) => return error.into_response(),
    };
    logs::container_logs(State(admin.app), Path(id), query)
        .await
        .unwrap_or_else(IntoResponse::into_response)
}
