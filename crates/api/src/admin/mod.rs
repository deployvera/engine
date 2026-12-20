// SPDX-License-Identifier: AGPL-3.0-only
//! The operator's admin UI: read-only HTML pages on a second listener of this daemon, meant for
//! the VPN address only (`ENGINE_ADMIN_LISTEN`; unset means no listener and no cost).
//!
//! It is a router of its own: nothing of `/v1` is reachable through it and no page is reachable
//! through the public listener. A browser navigation cannot send a bearer header, so a person
//! signs in once with an API token (any token with the `read` scope), checked by the same code as
//! every `/v1` call, and gets an in-memory session cookie (`session.rs`). Every request must name
//! the listener's own address as `Host` and, when it carries one, as `Origin`.
//! Design: `docs/admin-ui.md`.

mod pages;
mod session;

use crate::AppState;
use crate::access::{Actor, Scope, identify, record};
use axum::extract::{DefaultBodyLimit, Form, Path, Request, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_SECURITY_POLICY, COOKIE, HOST, ORIGIN, REFERRER_POLICY, SET_COOKIE,
    X_CONTENT_TYPE_OPTIONS, X_FRAME_OPTIONS,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Extension, Router};
use contract::store;
use serde::Deserialize;
use session::{SESSION_LIFETIME, Sessions};
use std::fmt::Display;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

const COOKIE_NAME: &str = "engine_admin";
/// There is no `Secure` flag: the listener speaks plain HTTP inside the VPN tunnel, and browsers
/// do not store a `Secure` cookie from a plain-HTTP origin.
const CLEAR_COOKIE: &str = "engine_admin=; HttpOnly; SameSite=Strict; Path=/; Max-Age=0";
/// Failed logins wait this long before they are answered.
const FAILED_LOGIN_DELAY: Duration = Duration::from_millis(300);

const CONTENT_SECURITY: &str =
    "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'";

/// What `ENGINE_ADMIN_LISTEN` and `ENGINE_ADMIN_ALLOWED_HOSTS` say, already checked.
pub struct Settings {
    listen: SocketAddr,
    hosts: Vec<String>,
}

impl Settings {
    pub fn listen(&self) -> SocketAddr {
        self.listen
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
    Ok(Settings { listen, hosts })
}

#[derive(Clone)]
struct Admin {
    app: AppState,
    hosts: Arc<[String]>,
    sessions: Arc<Mutex<Sessions>>,
}

impl Admin {
    /// Never held across an await point.
    fn sessions(&self) -> MutexGuard<'_, Sessions> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The session of the current request, for sign-out.
#[derive(Clone)]
struct SessionId(String);

pub fn router(app: AppState, settings: &Settings) -> Router {
    let admin = Admin {
        app,
        hosts: settings.hosts.clone().into(),
        sessions: Arc::new(Mutex::new(Sessions::default())),
    };
    let signed_in = Router::new()
        .route("/", get(index))
        .route("/workloads", get(workloads))
        .route("/workloads/{id}", get(workload))
        .route("/workloads/{id}/releases/{release}", get(release))
        .route("/logout", post(logout))
        .route_layer(middleware::from_fn_with_state(admin.clone(), require_session));
    Router::new()
        .route("/login", get(login_form).post(login))
        .merge(signed_in)
        .fallback(|| async { (StatusCode::NOT_FOUND, "not found") })
        .layer(DefaultBodyLimit::max(4096))
        .layer(middleware::from_fn_with_state(admin.clone(), guard))
        .with_state(admin)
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
    headers.insert(REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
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

/// Pages behind the login: a live session whose token still passes the `/v1` check with `read`.
async fn require_session(State(admin): State<Admin>, mut request: Request, next: Next) -> Response {
    let to_login = || Redirect::to("/login").into_response();
    let Some(id) = session_cookie(request.headers()) else { return to_login() };
    let token = admin.sessions().token(&id, Instant::now());
    let Some(token) = token else { return to_login() };
    // Asked again on every request, so a revoked token ends its session at once.
    match identify(&admin.app, &token).await {
        Ok(Some(actor)) if actor.allows(Scope::Read) => {
            request.extensions_mut().insert(actor);
            request.extensions_mut().insert(SessionId(id));
            next.run(request).await
        }
        Ok(_) => {
            admin.sessions().remove(&id);
            to_login()
        }
        Err(_) => server_error(),
    }
}

fn server_error() -> Response {
    let body = pages::layout("Error", None, "<p>The request could not be completed.</p>");
    (StatusCode::INTERNAL_SERVER_ERROR, Html(body)).into_response()
}

fn failed(cause: impl Display) -> Response {
    eprintln!("admin UI: {cause}");
    server_error()
}

fn page(actor: &Actor, title: &str, body: &str) -> Response {
    Html(pages::layout(title, Some(&actor.name), body)).into_response()
}

fn not_found(actor: &Actor) -> Response {
    let body = pages::layout("Not found", Some(&actor.name), "<p>There is nothing here.</p>");
    (StatusCode::NOT_FOUND, Html(body)).into_response()
}

async fn login_form() -> Response {
    Html(pages::layout("Sign in", None, &pages::login_form(false))).into_response()
}

#[derive(Deserialize)]
struct LoginForm {
    token: String,
}

async fn login(State(admin): State<Admin>, Form(form): Form<LoginForm>) -> Response {
    let found = match identify(&admin.app, &form.token).await {
        Ok(found) => found,
        Err(_) => return server_error(),
    };
    let (name, status) = match &found {
        Some(actor) if actor.allows(Scope::Read) => (actor.name.as_str(), StatusCode::SEE_OTHER),
        Some(actor) => (actor.name.as_str(), StatusCode::FORBIDDEN),
        None => ("anonymous", StatusCode::UNAUTHORIZED),
    };
    // The token itself is never written anywhere; the audit row carries the token's name only.
    record(&admin.app, name, &Method::POST, "/login", status.as_u16()).await;
    if status != StatusCode::SEE_OTHER {
        tokio::time::sleep(FAILED_LOGIN_DELAY).await;
        let body = pages::layout("Sign in", None, &pages::login_form(true));
        return (status, Html(body)).into_response();
    }
    let id = match session::new_id() {
        Ok(id) => id,
        Err(error) => return failed(error),
    };
    let cookie = format!(
        "{COOKIE_NAME}={id}; HttpOnly; SameSite=Strict; Path=/; Max-Age={}",
        SESSION_LIFETIME.as_secs()
    );
    admin.sessions().insert(id, form.token, Instant::now());
    ([(SET_COOKIE, cookie)], Redirect::to("/")).into_response()
}

async fn logout(
    State(admin): State<Admin>,
    Extension(actor): Extension<Actor>,
    Extension(SessionId(id)): Extension<SessionId>,
) -> Response {
    admin.sessions().remove(&id);
    record(&admin.app, &actor.name, &Method::POST, "/logout", 303).await;
    ([(SET_COOKIE, CLEAR_COOKIE)], Redirect::to("/login")).into_response()
}

async fn index(State(admin): State<Admin>, Extension(actor): Extension<Actor>) -> Response {
    let (_, axum::Json(report)) = crate::status::status(State(admin.app)).await;
    page(&actor, "Status", &pages::status(&report))
}

async fn workloads(
    State(admin): State<Admin>,
    Extension(actor): Extension<Actor>,
) -> Result<Response, Response> {
    let client = admin.app.pool.get().await.map_err(failed)?;
    let list = store::list_workloads(&client).await.map_err(failed)?;
    Ok(page(&actor, "Workloads", &pages::workloads(&list)))
}

async fn workload(
    State(admin): State<Admin>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> Result<Response, Response> {
    let client = admin.app.pool.get().await.map_err(failed)?;
    let Some(found) = store::get_workload(&client, &id).await.map_err(failed)? else {
        return Ok(not_found(&actor));
    };
    let env = store::env_entries(&client, &id).await.map_err(failed)?;
    let releases = store::list_releases(&client, &id, pages::RELEASE_ROWS).await.map_err(failed)?;
    Ok(page(&actor, &found.id, &pages::workload(&found, &env, &releases)))
}

async fn release(
    State(admin): State<Admin>,
    Extension(actor): Extension<Actor>,
    Path((id, number)): Path<(String, i64)>,
) -> Result<Response, Response> {
    let client = admin.app.pool.get().await.map_err(failed)?;
    let Some(found) = store::get_release(&client, &id, number).await.map_err(failed)? else {
        return Ok(not_found(&actor));
    };
    Ok(page(&actor, &format!("Release {number}"), &pages::release(&found)))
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
    fn the_session_cookie_is_found_among_others() {
        let mut headers = HeaderMap::new();
        headers.insert(COOKIE, HeaderValue::from_static("a=1; engine_admin=abc123; b=2"));
        assert_eq!(session_cookie(&headers).as_deref(), Some("abc123"));
        assert_eq!(session_cookie(&HeaderMap::new()), None);
    }
}
