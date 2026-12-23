// SPDX-License-Identifier: FSL-1.1-ALv2
//! Workload CRUD and the validation of what clients send.

use crate::AppState;
use crate::access::{Actor, RUNTIME_PREFIX, RuntimeOnly, SHADOW_PREFIX, Scope};
use crate::admission::Footprint;
use crate::error::ApiError;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::{Extension, Json};
use contract::model::{
    PREVIEW_PREFIX, Source, Spec, Workload, is_engine_image, is_preview, valid_host,
    valid_workload_id,
};
use contract::store::{self, NewWorkload, WorkloadPatch};
use serde::Deserialize;
use tokio_postgres::Client;

const MAX_HOSTS: usize = 20;

fn one() -> i32 {
    1
}

// No `Debug`: the body can hold a database password.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateBody {
    id: String,
    source: Option<Source>,
    /// Port the application listens on inside the container (also passed as `PORT`).
    port: Option<i32>,
    #[serde(default)]
    hosts: Vec<String>,
    #[serde(default)]
    spec: Spec,
    #[serde(default = "one")]
    replicas: i32,
    /// Databases only, write-only; generated when left out.
    password: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PatchBody {
    port: Option<i32>,
    hosts: Option<Vec<String>>,
    /// Replaces the whole spec; fields left out take their defaults.
    spec: Option<Spec>,
    source: Option<Source>,
    replicas: Option<i32>,
}

fn check_port(port: Option<i32>) -> Result<(), ApiError> {
    match port {
        Some(port) if !(1..=65535).contains(&port) => {
            Err(ApiError::bad_request("port must be between 1 and 65535"))
        }
        _ => Ok(()),
    }
}

fn check_replicas(replicas: Option<i32>) -> Result<(), ApiError> {
    match replicas {
        Some(replicas) if !(0..=1).contains(&replicas) => {
            Err(ApiError::bad_request("replicas must be 0 or 1 (one copy per workload for now)"))
        }
        _ => Ok(()),
    }
}

/// A database runs the engine's own image on its own port and has no hosts. Fills in the port and
/// the source; refuses anything that says otherwise.
fn check_database(
    spec: &Spec,
    source: &mut Option<Source>,
    hosts: &[String],
    port: &mut Option<i32>,
) -> Result<(), ApiError> {
    let Some(database) = &spec.database else { return Ok(()) };
    let image = Source::Image { image: database.image() };
    let engine_port = i32::from(database.port());
    if !hosts.is_empty() {
        return Err(ApiError::bad_request("a database has no hosts"));
    }
    if source.as_ref().is_some_and(|given| *given != image) {
        return Err(ApiError::bad_request("the engine sets a database's source: leave it out"));
    }
    if port.is_some_and(|given| given != engine_port) {
        return Err(ApiError::bad_request("the engine sets a database's port: leave it out"));
    }
    *source = Some(image);
    *port = Some(engine_port);
    Ok(())
}

/// Every linked id must be a managed database. Whether app and database belong to the same owner
/// is the platform's to check; a runtime token at least stays within `dv-*`.
pub(crate) async fn check_links(
    client: &Client,
    spec: &Spec,
    runtime_only: bool,
) -> Result<(), ApiError> {
    for link in &spec.databases {
        if runtime_only && !link.id.starts_with(RUNTIME_PREFIX) {
            return Err(ApiError::forbidden_because(
                "this token may only link databases named dv-*".to_owned(),
            ));
        }
        let found = store::get_workload(client, &link.id).await?;
        if !found.is_some_and(|workload| workload.spec.database.is_some()) {
            return Err(ApiError::bad_request(format!(
                "spec.databases: {:?} is not a managed database",
                link.id
            )));
        }
    }
    Ok(())
}

/// A database password: 48 hex digits.
pub(crate) fn new_password() -> Result<String, ApiError> {
    let mut bytes = [0u8; 24];
    getrandom::fill(&mut bytes).map_err(ApiError::internal)?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// The variables a new database starts with. The password is never echoed, also not in an error.
fn database_env(spec: &Spec, password: Option<String>) -> Result<Vec<(String, String)>, ApiError> {
    let Some(database) = &spec.database else {
        return match password {
            Some(_) => Err(ApiError::bad_request("password is only for databases")),
            None => Ok(Vec::new()),
        };
    };
    let password = match password {
        // Characters that need no quoting in a Redis configuration or a connection URL.
        Some(given)
            if (16..=128).contains(&given.len())
                && given.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_.~".contains(&b)) =>
        {
            given
        }
        Some(_) => {
            return Err(ApiError::bad_request(
                "password must be 16 to 128 letters, digits, '-', '_', '.' or '~'",
            ));
        }
        None => new_password()?,
    };
    let mut env = vec![(database.password_key().to_owned(), password)];
    env.extend(database.settings().iter().map(|(key, value)| ((*key).into(), (*value).into())));
    Ok(env)
}

/// Lowercases, drops one trailing dot (`example.com.` is stored as `example.com`) and validates
/// host names. Empty inner labels and a bare public suffix stay refused by `valid_host`.
fn check_hosts(hosts: Vec<String>) -> Result<Vec<String>, ApiError> {
    let mut hosts: Vec<String> = hosts
        .into_iter()
        .map(|host| {
            let host = host.to_ascii_lowercase();
            host.strip_suffix('.').map_or(host.clone(), str::to_owned)
        })
        .collect();
    if hosts.len() > MAX_HOSTS {
        return Err(ApiError::bad_request(format!("at most {MAX_HOSTS} hosts per workload")));
    }
    if let Some(bad) = hosts.iter().find(|host| !valid_host(host)) {
        return Err(ApiError::bad_request(format!("{bad:?} is not a valid host name")));
    }
    hosts.sort();
    hosts.dedup();
    Ok(hosts)
}

/// `edge.noindex_hosts` may only name hosts the workload really has.
fn check_noindex_hosts(spec: &Spec, hosts: &[String]) -> Result<(), ApiError> {
    let routed = compose_hosts(spec);
    let unknown = |host: &&String| !hosts.contains(host) && !routed.contains(host);
    match spec.edge.noindex_hosts.iter().find(unknown) {
        Some(host) => Err(ApiError::bad_request(format!(
            "edge.noindex_hosts: {host:?} is not one of the workload's hosts"
        ))),
        None => Ok(()),
    }
}

/// `git@host:owner/repo.git` is stored as the `ssh://` address it stands for.
fn normalize_source(source: &mut Option<Source>) {
    if let Some(Source::Git { url, .. }) = source {
        *url = builder::normalize_git_url(url);
    }
}

fn check_source(source: &Source, allow_local: bool) -> Result<(), ApiError> {
    match source {
        Source::Git { url, git_ref, base_directory, dockerfile } => {
            builder::validate_git_url(url, allow_local).map_err(ApiError::bad_request)?;
            git_ref
                .as_deref()
                .map_or(Ok(()), builder::validate_ref)
                .map_err(ApiError::bad_request)?;
            for (name, path) in [("base_directory", base_directory), ("dockerfile", dockerfile)] {
                if let Some(path) = path {
                    builder::clean_relative_path(path)
                        .map_err(|error| ApiError::bad_request(format!("{name}: {error}")))?;
                }
            }
            Ok(())
        }
        Source::Image { image } => check_image(image),
    }
}

/// A static site's directory stays inside the repository, and nothing names a Dockerfile.
fn check_static(spec: &Spec, source: Option<&Source>) -> Result<(), ApiError> {
    let Some(publish) = &spec.publish_directory else { return Ok(()) };
    builder::clean_relative_path(publish)
        .map_err(|error| ApiError::bad_request(format!("publish_directory: {error}")))?;
    if matches!(source, Some(Source::Git { dockerfile: Some(_), .. })) {
        return Err(ApiError::bad_request(
            "publish_directory cannot be combined with source.dockerfile",
        ));
    }
    Ok(())
}

/// Install and build commands need a source Railpack builds. A Dockerfile found only at build
/// time is refused by the builder.
fn check_commands(spec: &Spec, source: Option<&Source>) -> Result<(), ApiError> {
    if spec.install_command.is_none() && spec.build_command.is_none() {
        return Ok(());
    }
    match source {
        Some(Source::Image { .. }) => Err(ApiError::bad_request(
            "install_command and build_command need a git source: an image is run as it is",
        )),
        Some(Source::Git { dockerfile: Some(_), .. })
            if spec.strategy.as_deref() != Some("railpack") =>
        {
            Err(ApiError::bad_request(
                "install_command and build_command are for Railpack builds: with a Dockerfile, \
                 put them in the Dockerfile",
            ))
        }
        _ => Ok(()),
    }
}

/// Asked when the setting is set: the workload must have both names of a pair. A later change of
/// hosts is not held back by it (a cutover adds one name at a time); the edge redirects only while
/// both are there.
fn check_www_redirect(spec: &Spec, hosts: &[String]) -> Result<(), ApiError> {
    match spec.www_redirect {
        Some(mode) if !hosts.iter().any(|host| mode.target(host, hosts).is_some()) => {
            Err(ApiError::bad_request(
                "www_redirect needs both a host and its www. name among the workload's hosts",
            ))
        }
        _ => Ok(()),
    }
}

/// A stage can only be named where a Dockerfile is built; one that is only missing from the
/// repository is refused by the builder.
fn check_target(spec: &Spec, source: Option<&Source>) -> Result<(), ApiError> {
    if spec.dockerfile_target.is_some() && matches!(source, Some(Source::Image { .. })) {
        return Err(ApiError::bad_request(
            "dockerfile_target needs a git source: an image is run as it is",
        ));
    }
    Ok(())
}

/// Hosts of a Compose workload's routes.
/// `Spec::validate` finds loops between paths; only here are the workload's own names known, so
/// that `https://<own host>/x` is seen to lead back too.
fn check_redirects(spec: &Spec, hosts: &[String]) -> Result<(), ApiError> {
    let own: Vec<String> = hosts.iter().cloned().chain(compose_hosts(spec)).collect();
    match contract::edge::redirect_loop(&spec.edge.redirects, &own) {
        Some(from) => {
            Err(ApiError::bad_request(format!("edge.redirects: {from:?} redirects back to itself")))
        }
        None => Ok(()),
    }
}

fn compose_hosts(spec: &Spec) -> Vec<String> {
    spec.compose.as_ref().map(|compose| compose.hosts()).unwrap_or_default()
}

/// A Compose text stored in the engine and its files are the operator's: whoever changes the spec
/// or the source of such a workload, or makes one, needs `admin`. Runtime tokens never have it.
pub(crate) fn check_text_scope(actor: &Actor, specs: [Option<&Spec>; 2]) -> Result<(), ApiError> {
    if specs.into_iter().flatten().any(|spec| spec.compose_text().is_some())
        && !actor.allows(Scope::Admin)
    {
        return Err(ApiError::forbidden(Scope::Admin.name()));
    }
    Ok(())
}

/// A Compose workload runs a git repository's file, or the text in its spec and then has no
/// source. It is routed only through `spec.compose`: its own `hosts` and `port` stay empty. Route hosts are normalised like `hosts`.
fn check_compose(
    spec: &mut Spec,
    source: Option<&Source>,
    hosts: &[String],
    port: Option<i32>,
) -> Result<(), ApiError> {
    let Some(compose) = spec.compose.as_mut() else { return Ok(()) };
    match (compose.text.is_some(), source) {
        (true, None) | (false, Some(Source::Git { .. })) => {}
        (true, Some(_)) => {
            return Err(ApiError::bad_request(
                "a workload with spec.compose.text has no source; create a new workload for it",
            ));
        }
        (false, _) => {
            return Err(ApiError::bad_request(
                "a Compose workload needs a git source or spec.compose.text",
            ));
        }
    }
    if !hosts.is_empty() || port.is_some() {
        return Err(ApiError::bad_request(
            "a Compose workload is routed through spec.compose.routes; leave hosts and port out",
        ));
    }
    builder::clean_relative_path(&compose.file).ok().flatten().ok_or_else(|| {
        ApiError::bad_request("spec.compose.file: not a path inside the repository")
    })?;
    for route in &mut compose.routes {
        route.hosts = check_hosts(std::mem::take(&mut route.hosts))?;
    }
    compose.validate().map_err(ApiError::bad_request)
}

/// An image a client names must come from a registry: never the builder's `engine/` repository
/// (that is another workload's built image) and never a local image id.
pub(crate) fn check_image(image: &str) -> Result<(), ApiError> {
    if image.is_empty() || image.len() > 256 || image.contains(char::is_whitespace) {
        return Err(ApiError::bad_request("image must be a reference without whitespace"));
    }
    if is_engine_image(image) {
        return Err(ApiError::bad_request(
            "image must come from a registry: the engine/ repository (images built by this \
             engine) and local image ids are refused",
        ));
    }
    Ok(())
}

/// What would overlap `hosts`, for the queries of [`ensure_hosts_free`]: the wildcards that would
/// cover each exact host, and the parents of each wildcard. A wildcard covers exactly one label.
fn overlap_keys(hosts: &[String]) -> (Vec<String>, Vec<String>) {
    let (mut covering, mut parents) = (Vec::new(), Vec::new());
    for host in hosts {
        match host.strip_prefix("*.") {
            Some(parent) => parents.push(parent.to_owned()),
            None => covering.extend(host.split_once('.').map(|(_, parent)| format!("*.{parent}"))),
        }
    }
    (covering, parents)
}

/// A host belongs to one workload; routes written by hand for static setups are respected too.
/// A wildcard `*.p` also conflicts with another owner's exact `x.p` (one label below `p`), and an
/// exact `x.p` with another owner's `*.p`, so a wildcard cannot take over a name that is not its
/// own. One workload may hold both. Callers hold `admission_lock` across this and the write.
pub(crate) async fn ensure_hosts_free(
    client: &Client,
    id: &str,
    hosts: &[String],
) -> Result<(), ApiError> {
    if hosts.is_empty() {
        return Ok(());
    }
    let (covering, parents) = overlap_keys(hosts);
    let taken = client
        .query_opt(
            "WITH taken(host, owner) AS (
                 SELECT host, workload_id FROM engine.routes
                 UNION ALL
                 SELECT unnest(hosts), id FROM engine.workloads
                 UNION ALL
                 SELECT jsonb_array_elements_text(r->'hosts'), w.id
                   FROM engine.workloads w, jsonb_array_elements(w.spec->'compose'->'routes') r
             )
             SELECT host FROM taken
             WHERE owner IS DISTINCT FROM $1
               AND (host = ANY($2)
                    OR host = ANY($3)
                    OR (host NOT LIKE '*.%' AND substr(host, strpos(host, '.') + 1) = ANY($4)))
             LIMIT 1",
            &[&id, &hosts, &covering, &parents],
        )
        .await?;
    match taken {
        Some(row) => Err(ApiError::conflict(format!(
            "host {} is already used by another workload or route, or overlaps a wildcard of one",
            row.get::<_, String>(0)
        ))),
        None => Ok(()),
    }
}

/// Checks that a stopped workload fits the node before it runs again. Callers hold
/// `admission_lock` across this and the write.
pub(crate) async fn admit_start(
    app: &AppState,
    client: &Client,
    workload: &Workload,
) -> Result<(), ApiError> {
    if workload.replicas > 0 {
        return Ok(());
    }
    let after = app.node.footprint(&workload.spec);
    app.node
        .admit(client, &workload.id, workload.node_id.as_deref(), Footprint::default(), after)
        .await
}

pub(crate) async fn load(client: &Client, id: &str) -> Result<Workload, ApiError> {
    store::get_workload(client, id)
        .await?
        .ok_or_else(|| ApiError::not_found(format!("no workload {id:?}")))
}

pub async fn list(
    State(app): State<AppState>,
    runtime: Option<Extension<RuntimeOnly>>,
) -> Result<Json<Vec<Workload>>, ApiError> {
    let client = app.pool.get().await?;
    let mut workloads = store::list_applications(&client).await?;
    if runtime.is_some() {
        workloads.retain(|workload| workload.id.starts_with(RUNTIME_PREFIX));
    }
    Ok(Json(workloads))
}

pub async fn show(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Workload>, ApiError> {
    let client = app.pool.get().await?;
    Ok(Json(load(&client, &id).await?))
}

/// What a shadow token may create: a build-only workload that never runs and is never routed.
fn check_shadow_create(body: &CreateBody) -> Result<(), ApiError> {
    if body.spec.compose.is_some() {
        return Err(ApiError::forbidden_because("a shadow workload cannot use Compose".to_owned()));
    }
    let refuse = |detail: &str| Err(ApiError::forbidden_because(detail.to_owned()));
    if !body.id.starts_with(SHADOW_PREFIX) {
        return refuse("a shadow token may only create workloads named shadow-*");
    }
    if body.replicas != 0 {
        return refuse("a shadow workload must set replicas to 0");
    }
    if !body.hosts.is_empty() {
        return refuse("a shadow workload cannot have hosts");
    }
    if !body.spec.databases.is_empty() {
        return refuse("a shadow workload cannot link databases");
    }
    check_shadow_source(body.source.as_ref())
}

fn check_shadow_source(source: Option<&Source>) -> Result<(), ApiError> {
    match source {
        Some(Source::Git { url, .. }) if url.starts_with("https://") => Ok(()),
        _ => Err(ApiError::forbidden_because(
            "a shadow workload needs a git source with an https URL".to_owned(),
        )),
    }
}

pub async fn create(
    state: State<AppState>,
    actor: Extension<Actor>,
    runtime: Option<Extension<RuntimeOnly>>,
    body: Json<CreateBody>,
) -> Result<(StatusCode, Json<Workload>), ApiError> {
    create_with_env(state, actor, runtime, body, Vec::new()).await
}

/// [`create`] with runtime variables the engine made itself (a ready service), stored in the same
/// statement: a crash never leaves the workload without them.
pub(crate) async fn create_with_env(
    State(app): State<AppState>,
    Extension(actor): Extension<Actor>,
    runtime: Option<Extension<RuntimeOnly>>,
    Json(mut body): Json<CreateBody>,
    extra: Vec<(String, String)>,
) -> Result<(StatusCode, Json<Workload>), ApiError> {
    if runtime.is_some() && !body.id.starts_with(RUNTIME_PREFIX) {
        return Err(ApiError::forbidden_because(
            "this token may only create workloads named dv-*".to_owned(),
        ));
    }
    if actor.is_shadow() {
        check_shadow_create(&body)?;
    }
    check_text_scope(&actor, [Some(&body.spec), None])?;
    if !valid_workload_id(&body.id) {
        return Err(ApiError::bad_request(
            "id must be 1-40 characters: lowercase letters, digits and hyphens, not starting or ending with a hyphen",
        ));
    }
    if is_preview(&body.id) {
        return Err(ApiError::bad_request(format!(
            "ids that start with {PREVIEW_PREFIX} are for the engine's previews of pull requests"
        )));
    }
    if body.spec.vpn_port.is_some() {
        return Err(ApiError::bad_request("vpn_port is set in the admin UI: leave it out"));
    }
    check_port(body.port)?;
    check_replicas(Some(body.replicas))?;
    normalize_source(&mut body.source);
    body.spec.apply_database();
    body.spec.validate().map_err(ApiError::bad_request)?;
    if let Some(source) = &body.source {
        check_source(source, app.allow_local_sources)?;
    }
    check_static(&body.spec, body.source.as_ref())?;
    check_commands(&body.spec, body.source.as_ref())?;
    let hosts = check_hosts(body.hosts)?;
    check_database(&body.spec, &mut body.source, &hosts, &mut body.port)?;
    let mut env = database_env(&body.spec, body.password)?;
    env.extend(extra);
    check_compose(&mut body.spec, body.source.as_ref(), &hosts, body.port)?;
    check_noindex_hosts(&body.spec, &hosts)?;
    check_redirects(&body.spec, &hosts)?;
    check_www_redirect(&body.spec, &hosts)?;
    check_target(&body.spec, body.source.as_ref())?;

    let client = app.pool.get().await?;
    let _room = app.admission_lock.lock().await;
    ensure_hosts_free(&client, &body.id, &hosts).await?;
    ensure_hosts_free(&client, &body.id, &compose_hosts(&body.spec)).await?;
    check_links(&client, &body.spec, runtime.is_some()).await?;
    if body.replicas > 0 {
        let after = app.node.footprint(&body.spec);
        app.node.admit(&client, &body.id, None, Footprint::default(), after).await?;
    }
    let new = NewWorkload {
        id: body.id,
        source: body.source,
        port: body.port,
        hosts,
        spec: body.spec,
        replicas: body.replicas,
        node_id: None,
    };
    let workload = store::create_workload_with_env(&client, &new, &env).await.map_err(|error| {
        if error.is_unique_violation() {
            ApiError::conflict("a workload with this id already exists")
        } else {
            error.into()
        }
    })?;
    Ok((StatusCode::CREATED, Json(workload)))
}

pub async fn update(
    State(app): State<AppState>,
    Extension(actor): Extension<Actor>,
    runtime: Option<Extension<RuntimeOnly>>,
    Path(id): Path<String>,
    Json(mut body): Json<PatchBody>,
) -> Result<Json<Workload>, ApiError> {
    if actor.is_shadow() {
        if body.port.is_some() || body.hosts.is_some() || body.replicas.is_some() {
            return Err(ApiError::forbidden_because(
                "a shadow token may change a workload's source and spec only".to_owned(),
            ));
        }
        if body.source.is_some() {
            check_shadow_source(body.source.as_ref())?;
        }
        if body.spec.as_ref().is_some_and(|spec| !spec.databases.is_empty()) {
            return Err(ApiError::forbidden_because(
                "a shadow workload cannot link databases".to_owned(),
            ));
        }
        if body.spec.as_ref().is_some_and(|spec| spec.compose.is_some()) {
            return Err(ApiError::forbidden_because(
                "a shadow workload cannot use Compose".to_owned(),
            ));
        }
    }
    check_port(body.port)?;
    check_replicas(body.replicas)?;
    normalize_source(&mut body.source);
    if let Some(spec) = &mut body.spec {
        spec.apply_database();
        spec.validate().map_err(ApiError::bad_request)?;
    }
    if let Some(source) = &body.source {
        check_source(source, app.allow_local_sources)?;
    }
    let hosts = body.hosts.map(check_hosts).transpose()?;

    let client = app.pool.get().await?;
    let _room = app.admission_lock.lock().await;
    if let Some(hosts) = &hosts {
        ensure_hosts_free(&client, &id, hosts).await?;
    }
    if body.spec.is_some() || body.source.is_some() || hosts.is_some() || body.port.is_some() {
        // A change to one of these must leave the whole workload consistent.
        let current = load(&client, &id).await?;
        check_text_scope(&actor, [body.spec.as_ref(), Some(&current.spec)])?;
        let mut spec = body.spec.clone().unwrap_or_else(|| current.spec.clone());
        // Only the admin UI changes it; a client may send back what it read, or nothing.
        if spec.vpn_port.is_some_and(|port| current.spec.vpn_port != Some(port)) {
            return Err(ApiError::conflict("vpn_port is set in the admin UI: leave it out"));
        }
        spec.vpn_port = current.spec.vpn_port;
        if spec.database != current.spec.database {
            return Err(ApiError::conflict(
                "database cannot be added, removed or changed: create a new database and restore",
            ));
        }
        check_database(
            &spec,
            &mut body.source.clone(),
            hosts.as_ref().unwrap_or(&current.hosts),
            &mut body.port.clone(),
        )?;
        let source = body.source.as_ref().or(current.source.as_ref());
        let hosts_now = hosts.as_ref().unwrap_or(&current.hosts);
        let port = body.port.or(current.port);
        check_static(&spec, source)?;
        check_commands(&spec, source)?;
        check_compose(&mut spec, source, hosts_now, port)?;
        check_noindex_hosts(&spec, hosts_now)?;
        check_redirects(&spec, hosts_now)?;
        if spec.www_redirect != current.spec.www_redirect {
            check_www_redirect(&spec, hosts_now)?;
        }
        check_target(&spec, source)?;
        check_links(&client, &spec, runtime.is_some()).await?;
        ensure_hosts_free(&client, &id, &compose_hosts(&spec)).await?;
        if body.spec.is_some() {
            body.spec = Some(spec);
        }
    }
    if body.spec.is_some() || body.replicas.is_some() {
        let current = load(&client, &id).await?;
        let footprint = |replicas: i32, spec: &Spec| {
            if replicas > 0 { app.node.footprint(spec) } else { Footprint::default() }
        };
        let before = footprint(current.replicas, &current.spec);
        let after = footprint(
            body.replicas.unwrap_or(current.replicas),
            body.spec.as_ref().unwrap_or(&current.spec),
        );
        app.node.admit(&client, &id, current.node_id.as_deref(), before, after).await?;
    }
    let patch = WorkloadPatch {
        port: body.port,
        hosts,
        spec: body.spec,
        source: body.source,
        replicas: body.replicas,
    };
    store::update_workload(&client, &id, &patch)
        .await?
        .map(Json)
        .ok_or_else(|| ApiError::not_found(format!("no workload {id:?}")))
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RemoveQuery {
    /// Compose workloads: also delete the named volumes of the project (default: keep them).
    #[serde(default)]
    purge: bool,
}

pub async fn remove(
    State(app): State<AppState>,
    Path(id): Path<String>,
    axum::extract::Query(query): axum::extract::Query<RemoveQuery>,
) -> Result<StatusCode, ApiError> {
    let client = app.pool.get().await?;
    let _room = app.admission_lock.lock().await; // no link can be added while we look
    ensure_unlinked(&client, &id).await?;
    if query.purge {
        load(&client, &id).await?;
        store::request_compose_purge(&client, &id).await?;
    }
    if store::delete_workload(&client, &id).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::not_found(format!("no workload {id:?}")))
    }
}

pub(crate) async fn ensure_unlinked(client: &Client, id: &str) -> Result<(), ApiError> {
    let linked = store::linked_by(client, id).await?;
    if linked.is_empty() {
        return Ok(());
    }
    Err(ApiError::conflict(format!(
        "this database is linked from {}: remove it from their spec.databases first",
        linked.join(", ")
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owned(hosts: &[&str]) -> Vec<String> {
        hosts.iter().map(|host| host.to_string()).collect()
    }

    #[test]
    fn noindex_hosts_may_name_a_compose_route_host() {
        let spec: Spec = serde_json::from_value(serde_json::json!({
            "compose": {"routes": [{"service": "web", "port": 80, "hosts": ["a.example.com"]}]},
            "edge": {"noindex_hosts": ["a.example.com"]},
        }))
        .unwrap();
        assert!(check_noindex_hosts(&spec, &[]).is_ok());
        let mut stranger = spec;
        stranger.edge.noindex_hosts = owned(&["b.example.com"]);
        assert!(check_noindex_hosts(&stranger, &[]).is_err());
    }

    #[test]
    fn overlap_keys_pair_wildcards_with_the_names_they_cover() {
        let (covering, parents) = overlap_keys(&owned(&["shop.example.com", "*.apps.example.com"]));
        assert_eq!(covering, ["*.example.com"]);
        assert_eq!(parents, ["apps.example.com"]);
        let (covering, parents) = overlap_keys(&owned(&["localhost"]));
        assert!(covering.is_empty() && parents.is_empty());
    }

    #[test]
    fn image_sources_must_come_from_a_registry() {
        for good in ["busybox:1", "ghcr.io/org/app:1.2", "org/app"] {
            assert!(check_image(good).is_ok(), "{good}");
        }
        for bad in [
            "",
            "has space",
            "engine/app:3",
            "docker.io/engine/app:3",
            "registry.example.com/engine/app:3",
            "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
        ] {
            assert!(check_image(bad).is_err(), "{bad}");
        }
    }
}

#[cfg(test)]
mod host_tests {
    use super::check_hosts;

    fn hosts(list: &[&str]) -> Result<Vec<String>, String> {
        check_hosts(list.iter().map(|host| (*host).to_owned()).collect())
            .map_err(|_| "refused".to_owned())
    }

    #[test]
    fn one_trailing_dot_is_dropped_and_names_are_lowercased() {
        assert_eq!(
            hosts(&["Example.COM.", "*.Apps.Example.com."]).unwrap(),
            ["*.apps.example.com", "example.com"]
        );
        assert_eq!(hosts(&["example.com", "example.com."]).unwrap(), ["example.com"]);
    }

    #[test]
    fn empty_labels_and_public_suffixes_stay_refused() {
        for bad in
            ["a..example.com", "example.com..", ".example.com", "co.uk.", "*.co.uk.", "com", "."]
        {
            assert!(hosts(&[bad]).is_err(), "{bad}");
        }
    }
}
