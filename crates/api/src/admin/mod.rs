// SPDX-License-Identifier: FSL-1.1-ALv2
//! The operator's admin UI: read-only HTML pages on a second listener of this daemon, meant for
//! the VPN address only (`ENGINE_ADMIN_LISTEN`; unset means no listener and no cost).
//!
//! It is a router of its own: nothing of `/v1` is reachable through it and no page is reachable
//! through the public listener. A browser navigation cannot send a bearer header, so a person
//! signs in once with an API token (any token with the `read` scope), checked by the same code as
//! every `/v1` call, and gets an in-memory session cookie (`session.rs`). Every request must name
//! the listener's own address as `Host` and, when it carries one, as `Origin`. Failed logins are
//! held back per source address and written to the audit log in aggregate (`throttle.rs`), and
//! every request that changes anything must carry the session's CSRF token (`require_csrf`).
//! Design: `docs/admin-ui.md`.

mod access;
mod app_logs;
mod appinfo;
mod audit_view;
mod backups_routes;
mod backups_view;
mod bulk;
mod canvas;
mod clone;
mod control;
mod coolify;
mod coolify_view;
mod copy;
mod customers;
mod databases;
mod dbtools;
mod dbtools_view;
mod disk;
mod disks_view;
mod domains;
mod dotenv;
mod envedit;
mod explain;
mod gallery;
mod geomap;
mod git_routes;
mod git_view;
mod history;
mod host;
mod host_routes;
mod import;
pub mod import_logs;
mod import_routes;
mod inventory;
mod inventory_routes;
mod moving;
mod now;
mod offsite_view;
mod ops;
mod ops_routes;
mod ops_view;
mod organize;
mod owners;
mod pages;
mod palette;
mod parts_view;
mod previews_view;
mod projects;
mod publish;
mod registries_view;
mod report;
mod resource;
mod rules_view;
mod runlog;
mod scrub;
mod server;
mod services;
mod session;
mod settings_routes;
mod suan;
mod tasks_view;
mod throttle;
mod tokens_view;
mod traffic;
mod trash;
mod ui;
pub(crate) mod verify;
mod workload_form;

use crate::AppState;
use crate::access::{Actor, Scope, identify, identify_hash, record};
use axum::body::Body;
use axum::extract::connect_info::IntoMakeServiceWithConnectInfo;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Form, Path, Query, Request, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, CONTENT_TYPE, COOKIE, HOST, ORIGIN, REFERRER_POLICY,
    RETRY_AFTER, SET_COOKIE, X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Extension, Router};
use contract::model::Source;
use contract::store;
pub use dbtools::Config as DatabaseTools;
use serde::Deserialize;
use session::{SESSION_LIFETIME, Sessions};
use std::collections::HashMap;
use std::fmt::Display;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Instant;
use throttle::{AuditNote, Refused, Throttle};

const COOKIE_NAME: &str = "engine_admin";
/// There is no `Secure` flag: the listener speaks plain HTTP inside the VPN tunnel, and browsers
/// do not store a `Secure` cookie from a plain-HTTP origin.
const CLEAR_COOKIE: &str = "engine_admin=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0";
/// Forms are tiny; the CSRF layer reads at most this much of a body.
const FORM_LIMIT: usize = 4096;
/// A task's command (up to 2048 bytes) grows when it is urlencoded.
const TASK_FORM_LIMIT: usize = 8 * 1024;
/// A pasted `.env` file.
const BULK_ENV_LIMIT: usize = 64 * 1024;
/// The settings form holds five commands of that size.
const WORKLOAD_FORM_LIMIT: usize = 48 * 1024;

const CONTENT_SECURITY: &str = "default-src 'none'; script-src 'self'; style-src 'unsafe-inline'; \
     form-action 'self'; frame-ancestors 'none'; connect-src 'self'; img-src 'self'";

/// The one script (drag to pan the Canvas), served from this listener behind the login.
/// The owner lookup never holds a page longer than this.
const OWNER_LOOKUP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Coolify is asked for everything within this long, or the page goes on without it. Its
/// `/databases` list alone took 5.4 s on the production host (2026-12-21), so 3 s always failed.
const COOLIFY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

const CANVAS_JS: &str = include_str!("canvas.js");
const TOPOLOGY_JS: &str = include_str!("topology.js");
const TOPOLOGY_LAYOUT_JS: &str = include_str!("topology-layout.js");
const LOGVIEW_JS: &str = include_str!("logview.js");
const NOW_JS: &str = include_str!("now.js");
/// The DeployVera mark, the same file the panel serves; reachable without a session.
const FAVICON: &str = include_str!("favicon.svg");

/// What `ENGINE_ADMIN_LISTEN` and `ENGINE_ADMIN_ALLOWED_HOSTS` say, already checked.
pub struct Settings {
    listen: SocketAddr,
    hosts: Vec<String>,
    owners: Option<owners::Config>,
    coolify: Option<coolify::Config>,
    copy_every: Option<std::time::Duration>,
    server_location: Option<geomap::Location>,
    protected: Vec<String>,
    actions: Option<control::Config>,
    notices: crate::notify::Config,
    app_logs: Option<std::path::PathBuf>,
    database: DatabaseTools,
}

impl Settings {
    pub fn listen(&self) -> SocketAddr {
        self.listen
    }

    /// The address a link in a notification uses: the last allowed host (a name, when one is
    /// configured), else the listen address.
    pub fn base_url(&self) -> String {
        format!("http://{}", self.hosts.last().cloned().unwrap_or_else(|| self.listen.to_string()))
    }

    /// What the "Test gönder" button needs to know.
    pub fn with_notices(mut self, notices: crate::notify::Config) -> Self {
        self.notices = notices;
        self
    }

    /// Turns the read-only Coolify explorer on (`COOLIFY_API_URL`, `COOLIFY_READ_TOKEN`).
    pub fn with_coolify(mut self, url: &str, token: &str) -> Result<Self, String> {
        self.coolify = Some(coolify::Config::new(url, token)?);
        Ok(self)
    }

    /// `COOLIFY_COPY_INTERVAL_MINUTES`: runs the copy (`copy.rs`) on its own, too.
    pub fn with_copy_interval(mut self, minutes: &str) -> Result<Self, String> {
        self.copy_every = copy::parse_interval(minutes)?;
        Ok(self)
    }

    /// Where the server stands (`ENGINE_SERVER_LOCATION=lat,lon`), for the lines on the Erişim map.
    pub fn with_server_location(mut self, value: &str) -> Result<Self, String> {
        self.server_location = Some(geomap::Location::parse(value)?);
        Ok(self)
    }

    /// `ENGINE_PROTECTED_RESOURCES`, already parsed (`contract::host::protected_from_env`).
    pub fn with_protected_resources(mut self, uuids: Vec<String>) -> Self {
        self.protected = uuids;
        self
    }

    /// Turns changes through the platform on (`DEPLOYVERA_ADMIN_ACTION_TOKEN`); call it after
    /// `with_owner_lookup`, whose address it sits next to.
    /// `no_unlock` (`DEPLOYVERA_ADMIN_NO_UNLOCK`) skips the 2FA step; the platform must allow it.
    pub fn with_admin_actions(mut self, token: &str, no_unlock: bool) -> Result<Self, String> {
        self.actions = Some(control::Config::new(self.owners.as_ref(), token, no_unlock)?);
        Ok(self)
    }

    /// The socket of the log reader (`ENGINE_APP_LOGS_SOCKET`, `ops/app-logs/`); without it
    /// "Çalışma kaydı" says it is off.
    pub fn with_app_logs(mut self, socket: &str) -> Self {
        self.app_logs = Some(socket.into());
        self
    }

    /// Backup files, uploads and the VPN address of database ports (`dbtools.rs`).
    pub fn with_database_tools(mut self, tools: DatabaseTools) -> Self {
        self.database = tools;
        self
    }

    /// Turns the on-demand owner lookup on (`DEPLOYVERA_OWNER_LOOKUP_URL` and `_TOKEN`); without
    /// it the Host pages say "sahibi bilinmiyor" and the engine contacts nobody.
    pub fn with_owner_lookup(mut self, url: &str, token: &str) -> Result<Self, String> {
        self.owners = Some(owners::Config::new(url, token)?);
        Ok(self)
    }
}

/// A specific socket address. `0.0.0.0` and `::` would put the UI on every interface, public ones
/// included, and port 0 would leave nothing for the `Host` check to compare with.
pub fn parse_listen(value: &str) -> Result<SocketAddr, String> {
    let address: SocketAddr = value.trim().parse().map_err(|_| {
        format!("ENGINE_ADMIN_LISTEN must be a socket address such as 10.0.0.5:8081, not {value:?}")
    })?;
    if address.ip().is_unspecified() {
        return Err(
            "ENGINE_ADMIN_LISTEN must name the VPN address, not 0.0.0.0 or [::] (every interface)"
                .to_owned(),
        );
    }
    if address.port() == 0 {
        return Err("ENGINE_ADMIN_LISTEN needs a port".to_owned());
    }
    contract::bind::checked_listen(
        "ENGINE_ADMIN_LISTEN",
        &address.to_string(),
        contract::bind::Reach::Private,
    )?;
    Ok(address)
}

/// Checks both variables; the `Host` values the UI answers to are the listen address itself and
/// every entry of the comma-separated `allowed_hosts` (`name:port`, as a browser sends it).
pub fn settings(listen: &str, allowed_hosts: Option<&str>) -> Result<Settings, String> {
    let listen = parse_listen(listen)?;
    let mut hosts = vec![listen.to_string()];
    let extra = allowed_hosts.unwrap_or("").split(',').map(str::trim).filter(|e| !e.is_empty());
    for entry in extra {
        if entry.chars().any(|c| c.is_whitespace() || "/@*".contains(c)) {
            return Err(format!("ENGINE_ADMIN_ALLOWED_HOSTS: {entry:?} is not a host:port"));
        }
        hosts.push(entry.to_ascii_lowercase());
    }
    Ok(Settings {
        listen,
        hosts,
        owners: None,
        coolify: None,
        copy_every: None,
        server_location: None,
        protected: Vec::new(),
        actions: None,
        notices: crate::notify::Config::default(),
        app_logs: None,
        database: DatabaseTools::default(),
    })
}

#[derive(Clone)]
struct Admin {
    app: AppState,
    hosts: Arc<[String]>,
    protected: Arc<[String]>,
    control: Arc<control::Control>,
    sessions: Arc<Mutex<Sessions>>,
    throttle: Arc<Mutex<Throttle>>,
    owners: Arc<owners::Owners>,
    coolify: Arc<coolify::Coolify>,
    traffic: Arc<traffic::Traffic>,
    copier: Arc<copy::Copier>,
    server_location: Option<geomap::Location>,
    notices: crate::notify::Config,
    app_logs: Arc<app_logs::AppLogs>,
    now: Arc<now::Now>,
    dns: Arc<domains::Dns>,
    database: DatabaseTools,
}

/// A std mutex, never held across an await point.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Admin {
    fn sessions(&self) -> MutexGuard<'_, Sessions> {
        lock(&self.sessions)
    }

    fn throttle(&self) -> MutexGuard<'_, Throttle> {
        lock(&self.throttle)
    }
}

/// The signed-in request: who, which session, and that session's CSRF token (a copy; the pages
/// render it into their forms and `require_csrf` compares submissions with it).
#[derive(Clone)]
struct Signed {
    actor: Actor,
    id: String,
    csrf: String,
}

/// One login request in progress; ends (and frees its place in the throttle) when dropped, also
/// when the client goes away and the handler is cancelled.
struct Slot {
    throttle: Arc<Mutex<Throttle>>,
    source: IpAddr,
}

impl Drop for Slot {
    fn drop(&mut self) {
        lock(&self.throttle).release(self.source, Instant::now());
    }
}

/// The login throttle needs the TCP peer, so the router is returned ready to serve with
/// connect info: `axum::serve(listener, router(..))`.
pub fn router(
    app: AppState,
    settings: &Settings,
) -> IntoMakeServiceWithConnectInfo<Router, SocketAddr> {
    let coolify = Arc::new(
        coolify::Coolify::new(settings.coolify.clone(), COOLIFY_TIMEOUT)
            .with_store(app.pool.clone()),
    );
    let traffic = Arc::new(
        traffic::Traffic::new(
            settings.owners.as_ref().and_then(|config| config.sibling("traffic")),
        )
        .with_store(app.pool.clone()),
    );
    let copier = Arc::new(copy::Copier::new(coolify.clone(), traffic.clone(), app.pool.clone()));
    let admin = Admin {
        app,
        hosts: settings.hosts.clone().into(),
        protected: settings.protected.clone().into(),
        control: Arc::new(control::Control::new(settings.actions.clone())),
        sessions: Arc::new(Mutex::new(Sessions::default())),
        throttle: Arc::new(Mutex::new(Throttle::default())),
        owners: Arc::new(owners::Owners::new(settings.owners.clone(), OWNER_LOOKUP_TIMEOUT)),
        coolify,
        traffic,
        copier,
        server_location: settings.server_location,
        notices: settings.notices.clone(),
        app_logs: Arc::new(app_logs::AppLogs::new(settings.app_logs.clone())),
        now: Arc::default(),
        dns: Arc::new(domains::Dns::from_env()),
        database: settings.database.clone(),
    };
    // Refresh now (the first click after a start is instant) and then every few minutes, so the
    // stored copy stays recent.
    if settings.coolify.is_some() && tokio::runtime::Handle::try_current().is_ok() {
        let coolify = admin.coolify.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(coolify::SYNC_EVERY);
            loop {
                every.tick().await;
                coolify.get_now(false).await;
            }
        });
        if let Some(every) = settings.copy_every {
            let copier = admin.copier.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(every).await;
                    copier.start();
                }
            });
        }
    }
    let signed_in = Router::new()
        .route("/", get(canvas_page))
        .route("/status", get(index))
        .route("/suan", get(suan::page))
        .route("/events", get(history::all))
        .route("/workloads/{id}/events", get(history::workload))
        .route("/audit", get(audit_view::page))
        .route("/tokens", get(tokens_view::page).post(tokens_view::create))
        .route("/tokens/{id}/revoke", post(tokens_view::revoke))
        .route("/static/canvas.js", get(canvas_js))
        .route("/static/topology.js", get(topology_js))
        .route("/static/topology-layout.js", get(topology_layout_js))
        .route("/canvas.json", get(canvas_json))
        .route("/coolify", get(host_routes::coolify_page))
        .route("/coolify/copy", post(copy::start))
        .route("/verify", get(host_routes::verify_page))
        .route("/move", get(moving::page))
        .route("/server", get(host_routes::server_page))
        .route("/host", get(host_routes::host_page))
        .route("/host.json", get(host_routes::host_json))
        .route("/host/c/{id}", get(host_routes::container_page))
        .route("/host/actions", get(host_routes::actions_page).post(host_routes::post_action))
        .route("/import", get(import_routes::import_page).post(import_routes::import_post))
        .route("/projects", get(projects::projects_page))
        .route("/projects/{uuid}", get(projects::project_page))
        .route("/projects/own", post(organize::create))
        .route("/projects/own/{id}", get(organize::show))
        .route("/projects/own/{id}/{verb}", post(organize::change))
        .route("/bulk/review", post(bulk::review))
        .route("/bulk/run", post(bulk::run))
        .route("/workloads/{id}/project", post(organize::move_workload))
        .route("/workloads/{id}/tags", post(organize::tags))
        .route("/workloads/{id}/clone", get(clone::show).post(clone::create))
        .route("/workloads", get(inventory_routes::workloads))
        .route("/workloads/coolify/{uuid}", get(resource::coolify_detail))
        .route("/workloads/coolify/{uuid}/deployments/{deployment}", get(copy::log_page))
        .route("/workloads/coolify/{uuid}/unlock", post(control::unlock))
        .route("/workloads/coolify/{uuid}/control", post(control::control))
        .route(
            "/workloads/coolify/{uuid}/env",
            post(control::env).layer(DefaultBodyLimit::max(control::ENV_FORM_LIMIT)),
        )
        .route("/access", get(inventory_routes::access))
        .route("/customers", get(inventory_routes::customers))
        .route("/customers/{code}", get(inventory_routes::customer))
        .route("/search", get(inventory_routes::search))
        .route(
            "/workloads/new",
            get(ops_routes::create_page)
                .post(ops_routes::create)
                .layer(DefaultBodyLimit::max(WORKLOAD_FORM_LIMIT)),
        )
        .route(
            "/workloads/new/service",
            get(services::create_page)
                .post(services::create)
                .layer(DefaultBodyLimit::max(services::SERVICE_FORM_LIMIT)),
        )
        .route("/workloads/new/service/{template}", post(gallery::install))
        .route("/workloads/new/database", get(databases::create_page).post(databases::create))
        .route("/workloads/{id}/databases", post(databases::link))
        .route("/workloads/{id}/databases/{database}/unlink", post(databases::unlink))
        .route(
            "/workloads/{id}/compose",
            post(services::save).layer(DefaultBodyLimit::max(services::SERVICE_FORM_LIMIT)),
        )
        .route(
            "/workloads/{id}/files/{verb}",
            post(services::file).layer(DefaultBodyLimit::max(services::SERVICE_FORM_LIMIT)),
        )
        .route("/workloads/{id}", get(workload))
        .route(
            "/workloads/{id}/edit",
            get(ops_routes::edit_page)
                .post(ops_routes::edit)
                .layer(DefaultBodyLimit::max(WORKLOAD_FORM_LIMIT)),
        )
        .route("/workloads/{id}/actions/{action}", post(ops_routes::action))
        .route(
            "/workloads/{id}/tasks",
            post(ops_routes::task_save).layer(DefaultBodyLimit::max(TASK_FORM_LIMIT)),
        )
        .route("/workloads/{id}/tasks/{name}/{verb}", post(ops_routes::task_verb))
        .route("/workloads/{id}/git/{verb}", post(git_routes::verb))
        .route("/workloads/{id}/previews/{verb}", post(previews_view::verb))
        .route("/git/branches", post(git_routes::branches))
        .route("/static/git.js", get(git_routes::script))
        .route("/workloads/{id}/backups/{verb}", post(backups_routes::verb))
        .route("/workloads/{id}/backups/{backup}/restore", post(backups_routes::restore))
        .route(
            "/workloads/{id}/rules/{verb}",
            post(rules_view::verb).layer(DefaultBodyLimit::max(TASK_FORM_LIMIT)),
        )
        .route("/static/clip.js", get(rules_view::clip_js))
        .route("/workloads/{id}/env/reveal", post(envedit::reveal))
        .route("/workloads/{id}/env/preview", post(envedit::preview))
        .route("/workloads/{id}/env/edit", post(envedit::edit))
        .route("/workloads/{id}/env/lock", post(envedit::lock))
        .route("/workloads/{id}/mute", post(settings_routes::mute))
        .route("/workloads/{id}/report.txt", get(report::download))
        .route("/palette.json", get(palette::json_index))
        .route("/static/kolay.js", get(kolay_js))
        .route("/workloads/{id}/env/set", post(ops_routes::env_set))
        .route(
            "/workloads/{id}/env/bulk",
            post(ops_routes::env_bulk).layer(DefaultBodyLimit::max(BULK_ENV_LIMIT)),
        )
        .route("/workloads/{id}/env/remove", post(ops_routes::env_remove))
        .route("/workloads/{id}/env/shared/{verb}", post(settings_routes::attach))
        .route(
            "/settings/notifications",
            get(settings_routes::notifications_page).post(settings_routes::add_channel),
        )
        .route("/settings/notifications/{id}/{verb}", post(settings_routes::channel_verb))
        .route("/settings/shared", get(settings_routes::shared_page).post(settings_routes::add_set))
        .route("/settings/shared/{set}/{verb}", post(settings_routes::set_verb))
        .route(
            "/settings/registries",
            get(registries_view::list)
                .post(registries_view::add)
                .layer(DefaultBodyLimit::max(TASK_FORM_LIMIT)),
        )
        .route("/settings/registries/{host}/{verb}", post(registries_view::verb))
        .route("/settings/trash", get(trash::list))
        .route("/workloads/{id}/trash/{entry}/{verb}", post(trash::verb))
        .route("/workloads/{id}/parts/{service}/{verb}", post(parts_view::act))
        .route("/workloads/{id}/files/open", get(services::open_file))
        .route("/workloads/{id}/volumes/{volume}", get(disks_view::browse))
        .route("/workloads/{id}/volumes/{volume}/file", get(disks_view::download))
        .route("/workloads/{id}/logs", get(ops_routes::logs_page))
        .route("/workloads/{id}/logs/stream", get(ops_routes::logs_stream))
        .route("/static/logview.js", get(logview_js))
        .route("/static/now.js", get(now_js))
        .route("/static/follow.js", get(follow_js))
        .route("/now.json", get(now::json))
        .route("/workloads/{id}/releases/{release}", get(release))
        .merge(dbtools::routes())
        .merge(offsite_view::routes())
        .route("/logout", post(logout))
        .route_layer(middleware::from_fn(require_csrf))
        .route_layer(middleware::from_fn_with_state(admin.clone(), require_session));
    Router::new()
        .route("/login", get(login_form).post(login))
        .route("/favicon.svg", get(favicon))
        .merge(signed_in)
        .fallback(|| async { (StatusCode::NOT_FOUND, "not found") })
        .layer(DefaultBodyLimit::max(4096))
        .layer(middleware::from_fn_with_state(admin.clone(), guard))
        .with_state(admin)
        .into_make_service_with_connect_info::<SocketAddr>()
}

/// `Host` must be one of ours (421 otherwise: DNS rebinding) and an `Origin`, when sent, must be
/// one of ours too (403: another site's form posting here).
fn check_request(
    hosts: &[String],
    host: Option<&str>,
    origin: Option<&str>,
) -> Result<(), StatusCode> {
    let ours = |name: &str| hosts.iter().any(|known| known.eq_ignore_ascii_case(name));
    if !host.is_some_and(ours) {
        return Err(StatusCode::MISDIRECTED_REQUEST);
    }
    match origin {
        None => Ok(()),
        Some(origin) if origin.strip_prefix("http://").is_some_and(ours) => Ok(()),
        Some(_) => Err(StatusCode::FORBIDDEN),
    }
}

/// A header that is not text becomes "", which names nobody.
fn check_headers(hosts: &[String], headers: &HeaderMap) -> Result<(), StatusCode> {
    let text =
        |name: HeaderName| headers.get(name).map(|value| value.to_str().unwrap_or("").to_owned());
    check_request(hosts, text(HOST).as_deref(), text(ORIGIN).as_deref())
}

/// Outermost layer: the `Host`/`Origin` check, then the security headers on whatever comes back.
async fn guard(State(admin): State<Admin>, request: Request, next: Next) -> Response {
    let verdict = check_headers(&admin.hosts, request.headers());
    let mut response = match verdict {
        Ok(()) => next.run(request).await,
        Err(status) => (status, "refused").into_response(),
    };
    let headers = response.headers_mut();
    headers.insert(CONTENT_SECURITY_POLICY, HeaderValue::from_static(CONTENT_SECURITY));
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    // Not `no-referrer`: browsers then send `Origin: null` on form POSTs, which `check_headers` refuses.
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("same-origin"));
    headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    response
}

fn session_cookie(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .find_map(|pair| pair.trim().strip_prefix("engine_admin="))
        .map(str::to_owned)
}

async fn find_session(admin: &Admin, id: &str) -> Result<Option<String>, String> {
    let client = admin.app.pool.get().await.map_err(|error| error.to_string())?;
    session::find(&client, id).await.map_err(|error| error.to_string())
}

async fn open_session(admin: &Admin, id: &str, token: &str) -> Result<(), String> {
    let client = admin.app.pool.get().await.map_err(|error| error.to_string())?;
    session::open(&client, id, token).await.map_err(|error| error.to_string())
}

async fn close_session(admin: &Admin, id: &str) -> Result<(), String> {
    admin.sessions().remove(id);
    let client = admin.app.pool.get().await.map_err(|error| error.to_string())?;
    session::close(&client, id).await.map_err(|error| error.to_string())
}

/// Pages behind the login: a live session whose token still passes the `/v1` check with `read`.
async fn require_session(State(admin): State<Admin>, mut request: Request, next: Next) -> Response {
    let to_login = || Redirect::to("/login").into_response();
    let Some(id) = session_cookie(request.headers()) else { return to_login() };
    let token = match find_session(&admin, &id).await {
        Ok(Some(token)) => token,
        Ok(None) => return to_login(),
        Err(error) => return failed(error),
    };
    // Asked again on every request, so a revoked token ends its session at once.
    match identify_hash(&admin.app, &token).await {
        Ok(Some(actor)) if actor.allows(Scope::Read) => {
            let csrf = session::csrf_of(&id);
            request.extensions_mut().insert(Signed { actor, id, csrf });
            next.run(request).await
        }
        Ok(_) => match close_session(&admin, &id).await {
            Ok(()) => to_login(),
            Err(error) => failed(error),
        },
        Err(_) => server_error(),
    }
}

/// The `csrf` field of a urlencoded body (the first one; empty when there is none). The token is
/// hex, so nothing needs decoding: an encoded variant simply does not match.
fn submitted_csrf(body: &[u8]) -> &[u8] {
    body.split(|byte| *byte == b'&').find_map(|pair| pair.strip_prefix(b"csrf=")).unwrap_or(&[])
}

/// Behind the login, every request that is not a `GET` or `HEAD` must carry the session's CSRF
/// token as the form field `csrf`, compared in constant time; otherwise 403 and the handler never
/// runs. It is a layer, not a call each handler remembers: **a route that changes anything must
/// be added to the signed-in router, and then it is covered.** `/login` has no session yet and
/// keeps the `Origin`/`Host` check of `guard`.
async fn require_csrf(request: Request, next: Next) -> Response {
    if matches!(*request.method(), Method::GET | Method::HEAD) {
        return next.run(request).await;
    }
    let refused = || (StatusCode::FORBIDDEN, "refused").into_response();
    let Some(csrf) = request.extensions().get::<Signed>().map(|me| me.csrf.clone()) else {
        return refused();
    };
    let (parts, body) = request.into_parts();
    // A dump is streamed: only the head is read for the token.
    if parts.uri.path().starts_with("/workloads/") && parts.uri.path().ends_with("/backups/upload")
    {
        return match dbtools::upload_csrf(body, &csrf).await {
            Some(body) => next.run(Request::from_parts(parts, body)).await,
            None => refused(),
        };
    }
    // Only a resource's variable form may be larger than the rest.
    let path = parts.uri.path();
    let limit = if path.starts_with("/workloads/coolify/") && path.ends_with("/env") {
        control::ENV_FORM_LIMIT
    } else if path.starts_with("/workloads/")
        && ["/env/bulk", "/env/edit", "/env/preview"].iter().any(|end| path.ends_with(end))
    {
        BULK_ENV_LIMIT
    } else if path == "/workloads/new"
        || (path.starts_with("/workloads/") && path.ends_with("/edit"))
    {
        WORKLOAD_FORM_LIMIT
    } else if path == "/workloads/new/service"
        || (path.starts_with("/workloads/")
            && (path.ends_with("/compose") || path.ends_with("/files/save")))
    {
        services::SERVICE_FORM_LIMIT
    } else if path == "/settings/registries"
        || (path.starts_with("/workloads/")
            && (path.ends_with("/tasks")
                || path.contains("/rules/")
                || path.ends_with("/git/paths")))
    {
        TASK_FORM_LIMIT
    } else {
        FORM_LIMIT
    };
    let Ok(bytes) = axum::body::to_bytes(body, limit).await else { return refused() };
    if !session::csrf_matches(&csrf, submitted_csrf(&bytes)) {
        return refused();
    }
    next.run(Request::from_parts(parts, Body::from(bytes))).await
}

fn server_error() -> Response {
    let body = pages::layout("Hata", None, "<p>İstek tamamlanamadı.</p>");
    (StatusCode::INTERNAL_SERVER_ERROR, Html(body)).into_response()
}

fn failed(cause: impl Display) -> Response {
    eprintln!("admin UI: {cause}");
    server_error()
}

fn viewer<'a>(me: &'a Signed, active: &'a str) -> pages::Viewer<'a> {
    pages::Viewer { name: &me.actor.name, csrf: &me.csrf, active }
}

fn page(me: &Signed, active: &str, title: &str, body: &str) -> Response {
    Html(pages::layout(title, Some(viewer(me, active)), body)).into_response()
}

fn not_found(me: &Signed) -> Response {
    let body = pages::layout("Bulunamadı", Some(viewer(me, "")), &ui::empty("Burada bir şey yok."));
    (StatusCode::NOT_FOUND, Html(body)).into_response()
}

async fn login_form() -> Response {
    Html(pages::layout("Giriş", None, &pages::login_form(false))).into_response()
}

#[derive(Deserialize)]
struct LoginForm {
    token: String,
}

/// Asks the source to come back later, without touching the database.
fn too_many(refused: Refused) -> Response {
    let body = pages::layout(
        "Giriş",
        None,
        "<p class=\"bad\">Çok fazla giriş denemesi oldu. Biraz sonra tekrar dene.</p>",
    );
    let headers = [(RETRY_AFTER, refused.retry_after_secs.to_string())];
    (StatusCode::TOO_MANY_REQUESTS, headers, Html(body)).into_response()
}

/// A flood of failures costs the database the rows `note` asks for: one per source and window.
async fn audit_failure(admin: &Admin, source: IpAddr, name: &str, status: u16, note: AuditNote) {
    if let Some(count) = note.summary {
        collect_failures(admin, source, count, status).await;
    }
    if note.first {
        record(&admin.app, name, &Method::POST, "/login", status).await;
    }
}

/// One row for the failures of a window that were only counted.
async fn collect_failures(admin: &Admin, source: IpAddr, count: u32, status: u16) {
    let path = format!("/login ({count} failed attempts from {source})");
    record(&admin.app, "anonymous", &Method::POST, &path, status).await;
}

async fn login(
    State(admin): State<Admin>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Form(form): Form<LoginForm>,
) -> Response {
    // The TCP peer: the UI is plain HTTP inside a VPN with no proxy in front, so a forwarded
    // header would only be something the sender writes.
    let source = peer.ip().to_canonical();
    let admitted = admin.throttle().admit(source, Instant::now());
    if let Err(refused) = admitted {
        return too_many(refused);
    }
    let _slot = Slot { throttle: admin.throttle.clone(), source };
    let found = match identify(&admin.app, &form.token).await {
        Ok(found) => found,
        Err(_) => return server_error(),
    };
    let (name, status) = match &found {
        Some(actor) if actor.allows(Scope::Read) => (actor.name.as_str(), StatusCode::SEE_OTHER),
        Some(actor) => (actor.name.as_str(), StatusCode::FORBIDDEN),
        None => ("anonymous", StatusCode::UNAUTHORIZED),
    };
    if status != StatusCode::SEE_OTHER {
        // The token itself is never written anywhere; a row carries the token's name only.
        let (delay, note) = admin.throttle().failure(source, Instant::now());
        audit_failure(&admin, source, name, status.as_u16(), note).await;
        // Held, not blocked: the runtime serves everything else meanwhile.
        tokio::time::sleep(delay).await;
        let body = pages::layout("Giriş", None, &pages::login_form(true));
        return (status, Html(body)).into_response();
    }
    let uncollected = admin.throttle().success(source);
    if let Some(count) = uncollected {
        collect_failures(&admin, source, count, StatusCode::UNAUTHORIZED.as_u16()).await;
    }
    record(&admin.app, name, &Method::POST, "/login", status.as_u16()).await;
    let id = match session::new_id() {
        Ok(id) => id,
        Err(error) => return failed(error),
    };
    if let Err(error) = open_session(&admin, &id, &form.token).await {
        return failed(error);
    }
    let cookie = format!(
        "{COOKIE_NAME}={id}; HttpOnly; SameSite=Strict; Path=/; Max-Age={}",
        SESSION_LIFETIME.as_secs()
    );
    ([(SET_COOKIE, cookie)], Redirect::to("/suan")).into_response()
}

async fn logout(State(admin): State<Admin>, Extension(me): Extension<Signed>) -> Response {
    if let Err(error) = close_session(&admin, &me.id).await {
        return failed(error);
    }
    record(&admin.app, &me.actor.name, &Method::POST, "/logout", 303).await;
    ([(SET_COOKIE, CLEAR_COOKIE)], Redirect::to("/login")).into_response()
}

async fn index(State(admin): State<Admin>, Extension(me): Extension<Signed>) -> Response {
    let (_, axum::Json(report)) = crate::status::status(State(admin.app)).await;
    page(&me, "status", "Motor sağlığı", &pages::status(&report))
}

async fn favicon() -> Response {
    ([(CONTENT_TYPE, "image/svg+xml")], FAVICON).into_response()
}

async fn canvas_js() -> Response {
    ([(CONTENT_TYPE, "text/javascript; charset=utf-8")], CANVAS_JS).into_response()
}

/// Every workload with its newest release and the sleep flag, from the same store calls the other
/// pages use (one `list_releases` per workload, limit 1).
async fn canvas_entries(admin: &Admin) -> Result<Vec<canvas::Entry>, Response> {
    let client = admin.app.pool.get().await.map_err(failed)?;
    let list = store::list_applications(&client).await.map_err(failed)?;
    let asleep: std::collections::HashSet<String> = store::sleep_states(&client)
        .await
        .map_err(failed)?
        .into_iter()
        .filter(|s| s.asleep)
        .map(|s| s.id)
        .collect();
    let mut entries = Vec::with_capacity(list.len());
    for workload in list {
        let latest = store::list_releases(&client, &workload.id, 1)
            .await
            .map_err(failed)?
            .into_iter()
            .next();
        let asleep = asleep.contains(&workload.id);
        entries.push(canvas::Entry { workload, latest, asleep });
    }
    Ok(entries)
}

/// The landing page: the read-only board of everything (see `canvas.rs`).
async fn canvas_page(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Query(query): Query<inventory_routes::CanvasQuery>,
) -> Result<Response, Response> {
    let entries = canvas_entries(&admin).await?;
    let view = inventory_routes::canvas_view(&admin, &entries, query).await;
    let mut body = inventory_routes::notes_html(&view.notes, view.loading);
    body.push_str(&canvas::page(&view.value, &view.filter));
    Ok(page(&me, "canvas", "Harita", &body))
}

/// What the open board refreshes from every 30 s: the same JSON the page embeds.
async fn canvas_json(
    State(admin): State<Admin>,
    Query(query): Query<inventory_routes::CanvasQuery>,
) -> Result<Response, Response> {
    let entries = canvas_entries(&admin).await?;
    let view = inventory_routes::canvas_view(&admin, &entries, query).await;
    Ok(axum::Json(view.value).into_response())
}

async fn topology_js() -> Response {
    ([(CONTENT_TYPE, "text/javascript; charset=utf-8")], TOPOLOGY_JS).into_response()
}

async fn topology_layout_js() -> Response {
    ([(CONTENT_TYPE, "text/javascript; charset=utf-8")], TOPOLOGY_LAYOUT_JS).into_response()
}

async fn logview_js() -> Response {
    ([(CONTENT_TYPE, "text/javascript; charset=utf-8")], LOGVIEW_JS).into_response()
}

async fn kolay_js() -> Response {
    ([(CONTENT_TYPE, "text/javascript; charset=utf-8")], include_str!("kolay.js")).into_response()
}

async fn follow_js() -> Response {
    ([(CONTENT_TYPE, "text/javascript; charset=utf-8")], publish::FOLLOW_JS).into_response()
}

async fn now_js() -> Response {
    ([(CONTENT_TYPE, "text/javascript; charset=utf-8")], NOW_JS).into_response()
}

#[derive(Deserialize)]
struct Done {
    done: Option<String>,
    tab: Option<String>,
}

/// Runs of all of a workload's tasks shown on its page.
const TASK_RUN_ROWS: i64 = 10;

async fn workload(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(id): Path<String>,
    Query(done): Query<Done>,
) -> Result<Response, Response> {
    let client = admin.app.pool.get().await.map_err(failed)?;
    let Some(found) = store::get_workload(&client, &id).await.map_err(failed)? else {
        return Ok(not_found(&me));
    };
    let env = store::env_entries(&client, &id).await.map_err(failed)?;
    let releases = store::list_releases(&client, &id, pages::RELEASE_ROWS).await.map_err(failed)?;
    let can = ops_routes::can(&me);
    let tab = ops_view::Tab::parse(done.tab.as_deref(), done.done.as_deref());
    let mut section = String::new();
    if tab == ops_view::Tab::Tasks {
        let list = contract::tasks::list(&client, &id).await.map_err(failed)?;
        let runs =
            contract::tasks::runs(&client, &id, None, TASK_RUN_ROWS).await.map_err(failed)?;
        let services =
            crate::node::services(&client, &found).await.map_err(|e| failed(e.detail()))?;
        let services = found.spec.compose.as_ref().map(|_| services.as_slice());
        section = tasks_view::section(&me.csrf, can, &id, &list, &runs, services);
    }
    if tab == ops_view::Tab::Parts && found.spec.compose.is_some() {
        let parts = crate::node::parts(State(admin.app.clone()), Path(id.clone())).await;
        let now = inventory_routes::now();
        section = parts_view::section(&me.csrf, can, &found, parts.map(|list| list.0), now);
    }
    if tab == ops_view::Tab::Volumes {
        let list = crate::node::volumes(State(admin.app.clone()), Path(id.clone())).await;
        let list = list.map_err(|error| failed(error.detail()))?;
        section = disks_view::section(me.actor.allows(Scope::Admin), &found, &list.0);
    }
    let volumes = contract::backups::backs_up_volumes(&found.spec);
    if tab == ops_view::Tab::Backups && (volumes || found.spec.database.is_some()) {
        let schedule = contract::backups::schedule(&client, &id).await.map_err(failed)?;
        let problem = dbtools::problem(&client, &id).await?;
        let shown = backups_view::Shown {
            schedule: schedule.as_ref(),
            backups: &contract::backups::backups(&client, &id).await.map_err(failed)?,
            restores: &contract::backups::restores(&client, &id).await.map_err(failed)?,
            apps: &store::linked_by(&client, &id).await.map_err(failed)?,
            volumes,
            admin: me.actor.allows(Scope::Admin),
            problem: problem.as_ref(),
            offsite: contract::offsite::shown(&client).await.map_err(failed)?.is_some(),
        };
        section = backups_view::section(&me.csrf, can, &id, &shown);
    }
    if tab == ops_view::Tab::Service && found.spec.compose_text().is_some() {
        let list = contract::files::list(&client, &id).await.map_err(failed)?;
        let live = match found.current_release {
            Some(release) => store::release_compose_text(&client, release).await.map_err(failed)?,
            None => None,
        };
        let admin_scope = me.actor.allows(Scope::Admin) && !ops::is_automation(&found.id);
        section = services::section(&me.csrf, admin_scope, &found, &list, live.as_deref());
    }
    if tab == ops_view::Tab::Environment && found.spec.database.is_none() {
        let sets = contract::shared::list(&client).await.map_err(failed)?;
        let admin_scope = me.actor.allows(Scope::Admin) && !ops::is_automation(&found.id);
        section = settings_routes::inherited(&me.csrf, admin_scope, &id, &env, &sets);
        if found.spec.compose.is_none() {
            let list = store::list_applications(&client).await.map_err(failed)?;
            let can_link = can.write && !ops::is_automation(&id);
            section = databases::link_card(&me.csrf, can_link, &found, &list) + &section;
        }
    }
    if tab == ops_view::Tab::Traffic && found.spec.database.is_none() {
        section = rules_view::section(&client, &me.csrf, can, &found).await.map_err(failed)?;
    }
    if tab == ops_view::Tab::General {
        let (snapshot, age) = host_routes::current(&admin).await?;
        section = admin.dns.card(&found, &me.csrf, inventory_routes::now()).await
            + &ops_view::containers(&found, &snapshot, age);
        let muted = contract::notify::mutes(&client).await.map_err(failed)?.contains(&id);
        let may = me.actor.allows(Scope::Admin) && !ops::is_automation(&id);
        section.push_str(&settings_routes::mute_card(&me.csrf, may, &id, muted));
        section = dbtools::general(&admin, &me, &client, &found).await.map_err(failed)? + &section;
        let projects = contract::projects::list(&client).await.map_err(failed)?;
        let places = contract::projects::places(&client).await.map_err(failed)?;
        let place = places.get(&id);
        section.push_str(&organize::workload_card(&me.csrf, can.write, &found, &projects, place));
    }
    let writer = ops_view::Can { write: can.write && !ops::is_automation(&id), ..can };
    if let (ops_view::Tab::Git, Some(Source::Git { git_ref, .. })) = (tab, &found.source) {
        let view = crate::git::view(&admin.app, &id).await.map_err(|e| failed(e.detail()))?;
        section = git_view::section(&me.csrf, writer, &id, git_ref.as_deref(), &view);
        let previews = crate::previews::view(&admin.app, &client, &found).await;
        let previews = previews.map_err(|e| failed(e.detail()))?;
        section.push_str(&previews_view::section(&me.csrf, writer, &id, &previews));
    }
    let notice = done.done.as_deref().and_then(ops::notice);
    let mut body = notice
        .map(|text| format!("<p class=\"flash good\" role=\"status\">{text}</p>"))
        .unwrap_or_default();
    let parent = crate::previews::parent_of(&client, &id).await.map_err(|e| failed(e.detail()))?;
    if let Some((parent, number)) = parent {
        body.push_str(&previews_view::note(&parent, number));
    }
    let push = contract::push::settings(&client, &id).await.map_err(failed)?;
    body.push_str(&git_view::banner(&me.csrf, writer, &id, push.as_ref()));
    let commits = commits(&client, &id).await.map_err(failed)?;
    let now = inventory_routes::now();
    let notes = publish::notes(&client, &found, &releases).await.map_err(failed)?;
    let locked = store::env_locks(&client, &id).await.map_err(failed)?;
    let extra = ops_view::EnvExtra {
        locked: &locked,
        reveal: me.actor.allows(Scope::Admin) && found.spec.database.is_none(),
    };
    body.push_str(&ops_view::workload_page(
        &me.csrf, can, &found, &env, &releases, &commits, &section, tab, &notes, now, extra,
    ));
    Ok(page(&me, "projects", &found.id, &body))
}

async fn release(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path((id, number)): Path<(String, i64)>,
) -> Result<Response, Response> {
    let client = admin.app.pool.get().await.map_err(failed)?;
    let Some(found) = store::get_release(&client, &id, number).await.map_err(failed)? else {
        return Ok(not_found(&me));
    };
    let Some(workload) = store::get_workload(&client, &id).await.map_err(failed)? else {
        return Ok(not_found(&me));
    };
    let changes = publish::changes_of(&client, &found).await.map_err(failed)?;
    let top = publish::release_top(&me.csrf, ops_routes::can(&me), &workload, &found, &changes);
    let commits = commits(&client, &id).await.map_err(failed)?;
    let body = pages::release(&found, ops_view::commit_of(&found, &commits), &top);
    Ok(page(&me, "projects", &format!("Sürüm {number}"), &body))
}

/// Image to the commit it was built from, as `store::commit_of_image`, for a whole history.
async fn commits(
    client: &tokio_postgres::Client,
    id: &str,
) -> Result<HashMap<String, String>, tokio_postgres::Error> {
    let sql = "SELECT DISTINCT ON (image) image, source_ref FROM engine.releases
               WHERE workload_id = $1 AND image IS NOT NULL AND source_ref ~ '^[0-9a-f]{40,64}$'
               ORDER BY image, id";
    let rows = client.query(sql, &[&id]).await?;
    Ok(rows.iter().map(|row| (row.get(0), row.get(1))).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosts() -> Vec<String> {
        vec!["10.0.0.5:8081".to_owned(), "admin.example.com:8081".to_owned()]
    }

    #[test]
    fn unspecified_and_incomplete_listen_addresses_are_refused() {
        for bad in
            ["0.0.0.0:8081", "[::]:8081", "", "10.0.0.5", "10.0.0.5:0", "admin.example.com:8081"]
        {
            assert!(parse_listen(bad).is_err(), "{bad:?} must be refused");
        }
        assert!(parse_listen("203.0.113.7:8081").is_err(), "a public address is refused");
        assert_eq!(parse_listen("10.0.0.5:8081").unwrap().to_string(), "10.0.0.5:8081");
        assert!(parse_listen("[fd00::5]:8081").is_ok());
        assert!(parse_listen("127.0.0.1:8081").is_ok());
    }

    #[test]
    fn allowed_hosts_are_added_and_checked() {
        let ok = settings("10.0.0.5:8081", Some(" Admin.Example.com:8081 , ")).unwrap();
        assert_eq!(ok.hosts, ["10.0.0.5:8081", "admin.example.com:8081"]);
        assert_eq!(settings("10.0.0.5:8081", None).unwrap().hosts, ["10.0.0.5:8081"]);
        assert!(settings("10.0.0.5:8081", Some("*.example.com")).is_err());
        assert!(settings("10.0.0.5:8081", Some("a.example.com/path")).is_err());
        assert!(settings("0.0.0.0:8081", None).is_err());
    }

    #[test]
    fn host_and_origin_must_be_ours() {
        let hosts = hosts();
        let ok = |host, origin| check_request(&hosts, host, origin);
        assert_eq!(ok(Some("10.0.0.5:8081"), None), Ok(()));
        assert_eq!(ok(Some("ADMIN.example.com:8081"), None), Ok(()));
        assert_eq!(ok(Some("10.0.0.5:8081"), Some("http://10.0.0.5:8081")), Ok(()));
        let misdirected = Err(StatusCode::MISDIRECTED_REQUEST);
        assert_eq!(ok(None, None), misdirected);
        assert_eq!(ok(Some("evil.example"), None), misdirected);
        assert_eq!(ok(Some("10.0.0.5"), None), misdirected);
        let forbidden = Err(StatusCode::FORBIDDEN);
        assert_eq!(ok(Some("10.0.0.5:8081"), Some("http://evil.example")), forbidden);
        assert_eq!(ok(Some("10.0.0.5:8081"), Some("null")), forbidden);
        assert_eq!(ok(Some("10.0.0.5:8081"), Some("https://10.0.0.5:8081")), forbidden);
        assert_eq!(ok(Some("10.0.0.5:8081"), Some("")), forbidden);
    }

    #[test]
    fn the_csrf_field_is_read_from_a_form_body() {
        assert_eq!(submitted_csrf(b"csrf=abc"), b"abc");
        assert_eq!(submitted_csrf(b"a=1&csrf=abc&b=2"), b"abc");
        assert_eq!(submitted_csrf(b"csrf=first&csrf=second"), b"first");
        assert_eq!(submitted_csrf(b""), b"");
        assert_eq!(submitted_csrf(b"x=csrf=abc"), b"");
        assert_eq!(submitted_csrf(b"xcsrf=abc"), b"");
    }

    #[test]
    fn the_session_cookie_is_found_among_others() {
        let mut headers = HeaderMap::new();
        headers.insert(COOKIE, HeaderValue::from_static("a=1; engine_admin=abc123; b=2"));
        assert_eq!(session_cookie(&headers).as_deref(), Some("abc123"));
        assert_eq!(session_cookie(&HeaderMap::new()), None);
    }
}
