// SPDX-License-Identifier: FSL-1.1-ALv2
//! Previews of pull requests: what an event from the forge does ([`receive`]), what a preview may be
//! ([`spec_of`]), and `/v1/workloads/{id}/previews`, shared with the admin UI. The code of a pull
//! request is not trusted: a preview starts from nothing and is given what is listed here.

use crate::AppState;
use crate::admission::{Footprint, NodeLimits};
use crate::error::ApiError;
use crate::git::need_sealing;
use crate::hooks::Pull;
use crate::releases::checked;
use crate::workloads::{ensure_hosts_free, load};
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use contract::model::{
    Edge, EnvScope, IMPORT_PREFIX, Limits, PREVIEW_PREFIX, RUNTIME_PREFIX, SHADOW_PREFIX, Source,
    Spec, Workload, is_preview,
};
use contract::previews::{
    self, Action, Event, Known, MAX_OPEN, MAX_PER_WORKLOAD, Preview, Verdict,
};
use contract::push::{self, Delivery};
use contract::secret;
use contract::store::{self, NewWorkload, WorkloadPatch};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_postgres::Client;

const MAX_MEMORY_MB: u64 = 512;
const MAX_CPUS: f64 = 0.5;

/// The first thing that keeps a workload from having previews.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Missing {
    /// Not one of the operator's own git applications.
    Unfit,
    Domain,
    Hook,
    Push,
}

impl Missing {
    fn explain(self) -> &'static str {
        match self {
            Missing::Unfit => {
                "previews are for git applications of the engine itself: not for dv-*, cf-* and \
                 shadow-* workloads, databases or Compose"
            }
            Missing::Domain => "set ENGINE_PREVIEW_DOMAIN first",
            Missing::Hook => "set ENGINE_HOOK_LISTEN and ENGINE_HOOK_URL first",
            Missing::Push => "turn deploy on push on first: previews use its webhook",
        }
    }
}

/// Whether this kind of workload can have previews at all.
pub fn fit(workload: &Workload) -> bool {
    let others = [RUNTIME_PREFIX, IMPORT_PREFIX, SHADOW_PREFIX, PREVIEW_PREFIX];
    matches!(workload.source, Some(Source::Git { .. }))
        && workload.spec.compose.is_none()
        && workload.spec.database.is_none()
        && !others.iter().any(|prefix| workload.id.starts_with(prefix))
}

pub struct View {
    pub missing: Option<Missing>,
    pub enabled: bool,
    pub domain: Option<String>,
    pub previews: Vec<Preview>,
    /// Name and scope.
    pub variables: Vec<(String, String)>,
    /// Whether a variable can be stored at all.
    pub sealing: bool,
}

pub async fn view(app: &AppState, client: &Client, found: &Workload) -> Result<View, ApiError> {
    let switch = previews::enabled(client, &found.id).await?;
    let missing = if !fit(found) {
        Some(Missing::Unfit)
    } else if app.preview_domain.is_none() {
        Some(Missing::Domain)
    } else if app.hook_url.is_none() {
        Some(Missing::Hook)
    } else if switch.is_none() {
        Some(Missing::Push)
    } else {
        None
    };
    Ok(View {
        missing,
        enabled: missing.is_none() && switch == Some(true),
        domain: app.preview_domain.as_deref().map(str::to_owned),
        previews: previews::list(client, &found.id).await?,
        variables: previews::variables(client, &found.id).await?,
        sealing: secret::enabled(),
    })
}

/// `GET /v1/workloads/{id}/previews`.
pub async fn show(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let client = app.pool.get().await?;
    let found = load(&client, &id).await?;
    let view = view(&app, &client, &found).await?;
    Ok(Json(json!({
        "enabled": view.enabled,
        "missing": view.missing.map(Missing::explain),
        "domain": view.domain,
        "limits": { "per_workload": MAX_PER_WORKLOAD, "total": MAX_OPEN },
        "previews": view.previews,
        "vars": view.variables.iter()
            .map(|(key, scope)| json!({ "key": key, "scope": scope })).collect::<Vec<_>>(),
    })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SwitchBody {
    pub enabled: bool,
}

/// `PUT /v1/workloads/{id}/previews`. Off also removes the previews that exist.
pub async fn switch(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<SwitchBody>,
) -> Result<StatusCode, ApiError> {
    let mut client = app.pool.get().await?;
    let found = load(&client, &id).await?;
    if let (true, Some(missing)) = (body.enabled, view(&app, &client, &found).await?.missing) {
        return Err(ApiError::conflict(missing.explain()));
    }
    previews::set_enabled(&mut client, &id, body.enabled).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /v1/workloads/{id}/previews/{number}`. The pull request gets no other one until it is
/// closed and reopened.
pub async fn remove(
    State(app): State<AppState>,
    Path((id, number)): Path<(String, i64)>,
) -> Result<StatusCode, ApiError> {
    let mut client = app.pool.get().await?;
    if !previews::remove(&mut client, &id, number).await? {
        return Err(ApiError::not_found(format!("no preview of pull request {number}")));
    }
    Ok(StatusCode::NO_CONTENT)
}

/// No `Debug`: the value may be a secret.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VariableBody {
    pub value: String,
    #[serde(default)]
    pub scope: EnvScope,
}

/// `PUT /v1/workloads/{id}/previews/env/{key}`: used from a preview's next push on.
pub async fn put_variable(
    State(app): State<AppState>,
    Path((id, key)): Path<(String, String)>,
    Json(body): Json<VariableBody>,
) -> Result<StatusCode, ApiError> {
    need_sealing()?;
    let var = checked(key, body.value, body.scope)?;
    let client = app.pool.get().await?;
    if !fit(&load(&client, &id).await?) {
        return Err(ApiError::conflict(Missing::Unfit.explain()));
    }
    if !previews::put_variable(&client, &id, &var).await? {
        let most = previews::MAX_VARIABLES;
        return Err(ApiError::bad_request(format!("at most {most} preview variables")));
    }
    Ok(StatusCode::NO_CONTENT)
}

/// `DELETE /v1/workloads/{id}/previews/env/{key}`.
pub async fn remove_variable(
    State(app): State<AppState>,
    Path((id, key)): Path<(String, String)>,
) -> Result<StatusCode, ApiError> {
    let client = app.pool.get().await?;
    if !previews::remove_variable(&client, &id, &key).await? {
        return Err(ApiError::not_found(format!("no preview variable {key:?}")));
    }
    Ok(StatusCode::NO_CONTENT)
}

/// What a preview takes over from its application: how it is built and started, and the password in
/// front of it. A list of what is taken, so that a field added to [`Spec`] later stays out: no
/// volume, database, deploy step, header or tag.
fn spec_of(parent: &Spec, node: &NodeLimits) -> Spec {
    let limits = node.footprint(parent);
    Spec {
        health: parent.health.clone(),
        limits: Limits {
            memory_mb: Some(limits.memory_mb.min(MAX_MEMORY_MB)),
            cpus: Some(parent.limits.cpus.unwrap_or(MAX_CPUS).min(MAX_CPUS)),
        },
        strategy: parent.strategy.clone(),
        publish_directory: parent.publish_directory.clone(),
        spa: parent.spa,
        install_command: parent.install_command.clone(),
        build_command: parent.build_command.clone(),
        start_command: parent.start_command.clone(),
        read_only: parent.read_only,
        user: parent.user.clone(),
        build: parent.build.clone(),
        edge: Edge { noindex: true, basic_auth: parent.edge.basic_auth.clone(), ..Edge::default() },
        dockerfile_target: parent.dockerfile_target.clone(),
        ..Spec::default()
    }
}

/// An id has at most 40 characters and a number 19, so the label always fits into 63.
fn host_of(number: i64, parent: &str, domain: &str) -> String {
    format!("{number}-{parent}.{domain}")
}

/// Acts on a signed event about a pull request, once per delivery. The answer is the result and the
/// release it queued; `None` for a repeat. One transaction, so a crash leaves nothing half done and
/// the forge can send it again.
pub(crate) async fn receive(
    app: &AppState,
    client: &mut Client,
    parent: &Workload,
    pull: &Pull,
    delivery: &Delivery<'_>,
) -> Result<Option<(&'static str, Option<i64>)>, ApiError> {
    let _room = app.admission_lock.lock().await;
    let transaction = client.transaction().await?;
    let sql = "SELECT previews FROM engine.push_deploy WHERE workload_id = $1 AND enabled
               FOR UPDATE";
    let Some(row) = transaction.query_opt(sql, &[&parent.id]).await? else { return Ok(None) };
    let done = act(app, transaction.client(), parent, pull, row.get(0)).await?;
    if push::record(transaction.client(), &parent.id, delivery, done.0).await?.is_none() {
        return Ok(None); // the transaction is dropped with everything `act` did
    }
    transaction.commit().await?;
    Ok(Some(done))
}

async fn act(
    app: &AppState,
    client: &Client,
    parent: &Workload,
    pull: &Pull,
    on: bool,
) -> Result<(&'static str, Option<i64>), ApiError> {
    if !pull.same_repository {
        return Ok(("preview_fork", None));
    }
    let domain = app.preview_domain.as_deref().filter(|_| on && fit(parent));
    if domain.is_none() && pull.action != Action::Closed {
        return Ok(("preview_off", None));
    }
    let event =
        Event { number: pull.number, title: &pull.title, commit: &pull.commit, at: pull.at };
    let known = previews::find(client, &parent.id, pull.number).await?;
    let before = known.as_ref().map(|known| (known.state.as_str(), known.event_at));
    match (previews::judge(before, pull.action, pull.at), domain) {
        (Verdict::Build, Some(domain)) => build(app, client, parent, &event, known, domain).await,
        (Verdict::Close, _) => {
            previews::save(client, &parent.id, &event, "closed", None).await?;
            if let Some(preview) = known.and_then(|known| known.preview_id) {
                store::delete_workload(client, &preview).await?;
            }
            Ok(("preview_closed", None))
        }
        _ => Ok(("preview_stale", None)),
    }
}

async fn build(
    app: &AppState,
    client: &Client,
    parent: &Workload,
    event: &Event<'_>,
    known: Option<Known>,
    domain: &str,
) -> Result<(&'static str, Option<i64>), ApiError> {
    let hosts = vec![host_of(event.number, &parent.id, domain)];
    let spec = spec_of(&parent.spec, &app.node);
    let running = known.filter(|known| known.state == "open").and_then(|known| known.preview_id);
    // Asked for a running one too: its name changes with ENGINE_PREVIEW_DOMAIN.
    let own = running.as_deref().unwrap_or("");
    let mut refusal = full(ensure_hosts_free(client, own, &hosts).await, "host_taken")?;
    if refusal.is_none() && running.is_none() {
        refusal = no_room(app, client, &parent.id, &spec).await?;
    }
    if let Some(reason) = refusal {
        if let Some(preview) = running {
            store::delete_workload(client, &preview).await?;
        }
        previews::save(client, &parent.id, event, "refused", Some(reason)).await?;
        return Ok(("preview_refused", None));
    }
    let row = previews::save(client, &parent.id, event, "open", None).await?;
    let preview = match running {
        Some(preview) => {
            // The parent may have changed since. shortcut: its new limits are not checked against
            // the node again, they stay below the cap; check when the cap grows.
            let patch = WorkloadPatch {
                port: parent.port,
                hosts: Some(hosts),
                spec: Some(spec),
                source: parent.source.clone(),
                replicas: Some(1),
            };
            store::update_workload(client, &preview, &patch).await?;
            preview
        }
        None => {
            let id = format!("{PREVIEW_PREFIX}{row}");
            let new = NewWorkload {
                id: id.clone(),
                source: parent.source.clone(),
                port: parent.port,
                hosts,
                spec,
                replicas: 1,
                node_id: None,
            };
            store::create_workload(client, &new).await?;
            previews::attach(client, row, &id).await?;
            id
        }
    };
    previews::copy_variables(client, &parent.id, &preview).await?;
    let release = store::enqueue_build(client, &preview, Some(event.commit)).await?;
    Ok(("preview", Some(release.id)))
}

/// A refusal of the API as the reason the operator sees.
fn full(
    checked: Result<(), ApiError>,
    reason: &'static str,
) -> Result<Option<&'static str>, ApiError> {
    match checked {
        Err(error) if error.status() == StatusCode::CONFLICT => Ok(Some(reason)),
        checked => checked.map(|()| None),
    }
}

/// Why there can be no further preview now; the operator sees it, and the next push asks again.
async fn no_room(
    app: &AppState,
    client: &Client,
    parent: &str,
    spec: &Spec,
) -> Result<Option<&'static str>, ApiError> {
    let (own, all) = previews::count_open(client, parent).await?;
    if own >= MAX_PER_WORKLOAD {
        return Ok(Some("limit_workload"));
    }
    if all >= MAX_OPEN {
        return Ok(Some("limit_total"));
    }
    let after = app.node.footprint(spec);
    full(app.node.admit(client, "", None, Footprint::default(), after).await, "node_full")
}

/// For a preview's own page: the application it belongs to and the pull request's number.
pub async fn parent_of(client: &Client, id: &str) -> Result<Option<(String, i64)>, ApiError> {
    if !is_preview(id) {
        return Ok(None);
    }
    Ok(previews::parent(client, id).await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use contract::model::{valid_host, valid_workload_id};

    #[test]
    fn a_preview_takes_over_how_to_build_and_nothing_private() {
        let parent: Spec = serde_json::from_value(json!({
            "limits": {"memory_mb": 2048, "cpus": 2.0},
            "build_command": "npm run build", "start_command": "node .", "read_only": true,
            "volumes": [{"name": "data", "path": "/data"}],
            "databases": [{"id": "main-db", "env": "DATABASE_URL"}],
            "pre_deploy": {"command": "migrate"}, "post_deploy": {"command": "notify"},
            "tags": ["shop"],
            "edge": {"basic_auth": {"username": "u", "password_hash": "h"},
                     "headers": [{"name": "X-Key", "value": "v"}]},
        }))
        .unwrap();
        let spec = spec_of(&parent, &NodeLimits::new(None, None));
        let wanted: Spec = serde_json::from_value(json!({
            "limits": {"memory_mb": 512, "cpus": 0.5},
            "build_command": "npm run build", "start_command": "node .", "read_only": true,
            "edge": {"noindex": true, "basic_auth": {"username": "u", "password_hash": "h"}},
        }))
        .unwrap();
        assert_eq!(spec, wanted);
        let small = json!({"limits": {"memory_mb": 128, "cpus": 0.25}});
        let small: Spec = serde_json::from_value(small).unwrap();
        let limits = spec_of(&small, &NodeLimits::new(None, None)).limits;
        assert_eq!((limits.memory_mb, limits.cpus), (Some(128), Some(0.25)));
    }

    #[test]
    fn the_longest_names_still_fit() {
        let parent = "a".repeat(40);
        let domain = format!("{}.{}.example.com", "b".repeat(63), "c".repeat(63));
        let host = host_of(i64::MAX, &parent, &domain);
        assert!(valid_host(&host) && host.split('.').all(|label| label.len() <= 63), "{host}");
        assert!(valid_workload_id(&format!("{PREVIEW_PREFIX}{}", i64::MAX)));
    }
}
