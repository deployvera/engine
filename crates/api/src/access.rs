// SPDX-License-Identifier: FSL-1.1-ALv2
//! Who may call what: bearer tokens with scopes, and the audit trail of what they did.
//!
//! The token named in `ENGINE_API_TOKEN` is the bootstrap administrator (it exists so the first
//! scoped token can be created, and as a break-glass key). Every other token lives in
//! `engine.api_tokens` as a SHA-256 hash.

use crate::AppState;
use crate::error::ApiError;
use axum::extract::{Request, State};
use axum::http::{Method, header::AUTHORIZATION};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use contract::model::{Source, Workload, is_preview};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// What a token may do. `Admin` includes everything; the others are independent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    /// Every `GET` except tokens and the audit log.
    Read,
    /// Deploy, restart, rollback, stop and start an existing workload; queue a shadow build.
    Deploy,
    /// Create, change and delete workloads; replace environment variables.
    Write,
    /// Tokens, the audit log, and Compose texts and files stored in the engine.
    Admin,
    /// The platform's shadow-build token and nothing else: it may only create, read, change and
    /// delete workloads that [`is_shadow_workload`] accepts and queue shadow builds on them. It is
    /// never combined with another scope and never implied by one except `Admin`.
    Shadow,
}

impl Scope {
    pub const ALL: [Scope; 5] =
        [Scope::Read, Scope::Deploy, Scope::Write, Scope::Admin, Scope::Shadow];

    pub fn name(self) -> &'static str {
        match self {
            Scope::Read => "read",
            Scope::Deploy => "deploy",
            Scope::Write => "write",
            Scope::Admin => "admin",
            Scope::Shadow => "shadow",
        }
    }

    pub fn parse(name: &str) -> Option<Scope> {
        Scope::ALL.into_iter().find(|scope| scope.name() == name)
    }
}

/// The caller, as seen by handlers (`Extension<Actor>`).
#[derive(Debug, Clone)]
pub struct Actor {
    pub name: String,
    scopes: Vec<Scope>,
}

impl Actor {
    pub fn allows(&self, needed: Scope) -> bool {
        self.scopes.iter().any(|scope| *scope == Scope::Admin || *scope == needed)
    }

    /// True for a token whose only scope is `shadow`; such a caller gets [`shadow_gate`] instead
    /// of the scope table.
    pub fn is_shadow(&self) -> bool {
        self.scopes == [Scope::Shadow]
    }

    /// True for a token with at least one of `read`, `deploy`, `write` and nothing else (no
    /// `admin`, no `shadow`): the DeployVera API's runtime token. On the private listener it is
    /// confined to [`RUNTIME_PREFIX`] workloads by [`runtime_gate`].
    pub fn is_runtime(&self) -> bool {
        let plain = |scope: &Scope| matches!(scope, Scope::Read | Scope::Deploy | Scope::Write);
        !self.scopes.is_empty() && self.scopes.iter().all(plain)
    }
}

/// Marks requests that arrived on `ENGINE_API_PRIVATE_LISTEN`, where only shadow tokens and
/// runtime tokens (see [`Actor::is_runtime`]) pass.
#[derive(Debug, Clone, Copy)]
pub struct PrivateListener;

/// Set on a request from a runtime token on the private listener: list answers are filtered to
/// [`RUNTIME_PREFIX`] workloads and create accepts only such ids.
#[derive(Debug, Clone, Copy)]
pub struct RuntimeOnly;

/// A runtime token on the private listener reaches only [`RUNTIME_PREFIX`] workloads, a shadow
/// token only [`SHADOW_PREFIX`] ones.
pub use contract::model::{RUNTIME_PREFIX, SHADOW_PREFIX};

/// Extra check for a runtime token on the private listener, on top of the scope table: every
/// route naming a workload must name a `dv-*` one (403 otherwise, whether or not it exists), and
/// the shadow report, which aggregates over all workloads, is closed. Collection routes
/// (`GET`/`POST /v1/workloads`) are checked by the handlers.
fn runtime_gate(path: &str) -> Result<(), ApiError> {
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    match segments.as_slice() {
        ["v1", "workloads", id, ..] if !id.starts_with(RUNTIME_PREFIX) => {
            Err(ApiError::forbidden_because("this token may only act on dv-* workloads"))
        }
        ["v1", "shadow", ..] => {
            Err(ApiError::forbidden_because("this token cannot read the shadow report"))
        }
        _ => Ok(()),
    }
}

/// Nobody changes a preview, whatever the token: it follows its pull request, and
/// `/v1/workloads/{parent}/previews` ends it. An id has no `%`, so an escaped one is refused too:
/// the handlers would read it unescaped.
fn preview_gate(method: &Method, path: &str) -> Result<(), ApiError> {
    let read = method == Method::GET || method == Method::HEAD;
    match workload_of(path) {
        Some(id) if !read && (is_preview(id) || id.contains('%')) => {
            Err(ApiError::forbidden_because(
                "the engine manages previews; see /v1/workloads/{parent}/previews",
            ))
        }
        _ => Ok(()),
    }
}

/// A shadow workload never runs and is never routed: `shadow-` name, zero replicas, no hosts, and
/// an https git source. A shadow token can reach nothing else.
pub fn is_shadow_workload(workload: &Workload) -> bool {
    workload.id.starts_with(SHADOW_PREFIX)
        && workload.replicas == 0
        && workload.hosts.is_empty()
        && matches!(&workload.source, Some(Source::Git { url, .. }) if url.starts_with("https://"))
}

/// What a shadow token may call, by method and path; the workload named in the path must also be a
/// shadow workload. Bodies are checked by the handlers (`workloads::create`, `workloads::update`).
async fn shadow_gate(app: &AppState, method: &Method, path: &str) -> Result<(), ApiError> {
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    let id = match (method.as_str(), segments.as_slice()) {
        ("GET", ["v1", "info"] | ["v1", "shadow", "report"]) | ("POST", ["v1", "workloads"]) => {
            return Ok(());
        }
        ("GET" | "PATCH" | "DELETE", ["v1", "workloads", id])
        | ("GET", ["v1", "workloads", id, "releases"] | ["v1", "workloads", id, "releases", _])
        | ("POST", ["v1", "workloads", id, "shadow-builds"]) => *id,
        _ => return Err(ApiError::forbidden_because("a shadow token cannot call this endpoint")),
    };
    let client = app.pool.get().await?;
    match contract::store::get_workload(&client, id).await? {
        Some(workload) if is_shadow_workload(&workload) => Ok(()),
        Some(_) => Err(ApiError::forbidden_because("not a shadow workload")),
        None => Err(ApiError::not_found(format!("no workload {id:?}"))),
    }
}

const DEPLOY_ACTIONS: [&str; 6] =
    ["deploy", "restart", "stop", "start", "rollback", "shadow-builds"];

/// The scope a request needs, from its method and path alone. Unknown shapes fail closed.
pub fn required_scope(method: &Method, path: &str) -> Scope {
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    match segments.as_slice() {
        ["v1", "tokens" | "registries", ..] | ["v1", "audit"] => Scope::Admin,
        // What a file or a volume holds may be a secret or a customer's data.
        ["v1", "workloads", _, "files" | "volumes", _, ..] => Scope::Admin,
        ["v1", ..] if method == Method::GET || method == Method::HEAD => Scope::Read,
        ["v1", "workloads", _, action]
            if method == Method::POST && DEPLOY_ACTIONS.contains(action) =>
        {
            Scope::Deploy
        }
        ["v1", "workloads", _, "releases", _, "cancel"] if method == Method::POST => Scope::Deploy,
        ["v1", "workloads", _, "parts", _, _] if method == Method::POST => Scope::Deploy,
        ["v1", "workloads", _, "tasks", _, "run"] if method == Method::POST => Scope::Deploy,
        ["v1", "workloads", _, "files", ..] => Scope::Admin,
        ["v1", "workloads", ..] => Scope::Write,
        _ => Scope::Admin,
    }
}

/// The workload a path is about, for the audit log. Admin UI paths (`/workloads/{id}/...`) and the
/// push hook (`/hooks/{id}`) count too, so one query finds what the API and the console did to a workload.
fn workload_of(path: &str) -> Option<&str> {
    let mut segments = path.trim_matches('/').split('/');
    match (segments.next(), segments.next(), segments.next()) {
        (Some("v1"), Some("workloads"), Some(id))
        | (Some("workloads"), Some(id), _)
        | (Some("hooks"), Some(id), None) => Some(id),
        _ => None,
    }
}

pub fn hash_token(token: &str) -> String {
    Sha256::digest(token.as_bytes()).iter().map(|byte| format!("{byte:02x}")).collect()
}

/// 256 random bits, prefixed so a leaked one is recognisable.
pub fn new_token() -> Result<String, ApiError> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(ApiError::internal)?;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(format!("enk_{hex}"))
}

fn bearer(request: &Request) -> Option<String> {
    let value = request.headers().get(AUTHORIZATION)?.to_str().ok()?;
    value.strip_prefix("Bearer ").map(str::to_owned)
}

pub(crate) async fn identify(app: &AppState, given: &str) -> Result<Option<Actor>, ApiError> {
    identify_hash(app, &hash_token(given)).await
}

/// Who the token with this [`hash_token`] is; an admin session keeps only the hash.
pub(crate) async fn identify_hash(app: &AppState, hash: &str) -> Result<Option<Actor>, ApiError> {
    if bool::from(hash.as_bytes().ct_eq(hash_token(&app.token).as_bytes())) {
        return Ok(Some(Actor { name: "bootstrap".to_owned(), scopes: vec![Scope::Admin] }));
    }
    let client = app.pool.get().await?;
    let found = client
        .query_opt(
            "SELECT id, name, scopes FROM engine.api_tokens
             WHERE token_hash = $1 AND revoked_at IS NULL
               AND (expires_at IS NULL OR expires_at > now())",
            &[&hash],
        )
        .await?;
    let Some(row) = found else { return Ok(None) };
    let id: i64 = row.get(0);
    // Best effort, and at most once a minute per token.
    let _ = client
        .execute(
            "UPDATE engine.api_tokens SET last_used_at = now()
             WHERE id = $1 AND (last_used_at IS NULL OR last_used_at < now() - interval '1 minute')",
            &[&id],
        )
        .await;
    let names: Vec<String> = row.get(2);
    let scopes = names.iter().filter_map(|name| Scope::parse(name)).collect();
    Ok(Some(Actor { name: row.get(1), scopes }))
}

pub(crate) async fn record(app: &AppState, actor: &str, method: &Method, path: &str, status: u16) {
    let result = async {
        let client = app.pool.get().await.map_err(|error| error.to_string())?;
        client
            .execute(
                "INSERT INTO engine.audit_log (actor, method, path, status, workload_id)
                 VALUES ($1, $2, $3, $4, $5)",
                &[&actor, &method.as_str(), &path, &i32::from(status), &workload_of(path)],
            )
            .await
            .map_err(|error| error.to_string())
    }
    .await;
    // The call already happened; losing its audit row is logged loudly instead of failing it.
    if let Err(error) = result {
        eprintln!("audit log write failed ({actor} {method} {path} -> {status}): {error}");
    }
}

/// Authenticates, checks the scope, runs the request, and records writes and refusals.
pub async fn authorize(State(app): State<AppState>, mut request: Request, next: Next) -> Response {
    let Some(given) = bearer(&request) else { return ApiError::unauthorized().into_response() };
    let actor = match identify(&app, &given).await {
        Ok(Some(actor)) => actor,
        Ok(None) => return ApiError::unauthorized().into_response(),
        Err(error) => return error.into_response(),
    };
    let method = request.method().clone();
    let path = request.uri().path().to_owned();
    // The private listener is for the platform's shadow and runtime tokens only, so a leaked admin
    // token is useless from a container.
    let private = request.extensions().get::<PrivateListener>().is_some();
    if private && !actor.is_shadow() && !actor.is_runtime() {
        record(&app, &actor.name, &method, &path, 403).await;
        return ApiError::forbidden_because("this listener accepts shadow and runtime tokens only")
            .into_response();
    }
    if let Err(error) = preview_gate(&method, &path) {
        record(&app, &actor.name, &method, &path, 403).await;
        return error.into_response();
    }
    if actor.is_shadow() {
        if let Err(error) = shadow_gate(&app, &method, &path).await {
            record(&app, &actor.name, &method, &path, error.status().as_u16()).await;
            return error.into_response();
        }
    } else {
        let needed = required_scope(&method, &path);
        if !actor.allows(needed) {
            record(&app, &actor.name, &method, &path, 403).await;
            return ApiError::forbidden(needed.name()).into_response();
        }
        if private {
            if let Err(error) = runtime_gate(&path) {
                record(&app, &actor.name, &method, &path, 403).await;
                return error.into_response();
            }
            request.extensions_mut().insert(RuntimeOnly);
        }
    }
    request.extensions_mut().insert(actor.clone());
    let response = next.run(request).await;
    if method != Method::GET && method != Method::HEAD {
        record(&app, &actor.name, &method, &path, response.status().as_u16()).await;
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scopes_follow_method_and_path() {
        let get = Method::GET;
        let post = Method::POST;
        assert_eq!(required_scope(&get, "/v1/info"), Scope::Read);
        assert_eq!(required_scope(&get, "/v1/workloads/a/env"), Scope::Read);
        assert_eq!(required_scope(&get, "/v1/workloads/a/logs"), Scope::Read);
        assert_eq!(required_scope(&post, "/v1/workloads/a/deploy"), Scope::Deploy);
        assert_eq!(required_scope(&post, "/v1/workloads/a/rollback"), Scope::Deploy);
        assert_eq!(required_scope(&post, "/v1/workloads/a/shadow-builds"), Scope::Deploy);
        assert_eq!(required_scope(&post, "/v1/workloads/a/releases/3/cancel"), Scope::Deploy);
        assert_eq!(required_scope(&get, "/v1/workloads/a/releases/3/cancel"), Scope::Read);
        assert_eq!(required_scope(&Method::PUT, "/v1/workloads/a/releases/3/cancel"), Scope::Write);
        assert_eq!(required_scope(&post, "/v1/workloads/a/releases/3"), Scope::Write);
        assert_eq!(required_scope(&post, "/v1/workloads/a/tasks/t/run"), Scope::Deploy);
        assert_eq!(required_scope(&Method::PUT, "/v1/workloads/a/tasks/t"), Scope::Write);
        assert_eq!(required_scope(&Method::DELETE, "/v1/workloads/a/tasks/t"), Scope::Write);
        assert_eq!(required_scope(&get, "/v1/workloads/a/tasks/t/runs"), Scope::Read);
        assert_eq!(required_scope(&get, "/v1/workloads/a/backups"), Scope::Read);
        assert_eq!(required_scope(&post, "/v1/workloads/a/backups"), Scope::Write);
        assert_eq!(required_scope(&Method::PUT, "/v1/workloads/a/backups/schedule"), Scope::Write);
        assert_eq!(
            required_scope(&Method::DELETE, "/v1/workloads/a/backups/schedule"),
            Scope::Write
        );
        assert_eq!(required_scope(&post, "/v1/workloads/a/backups/3/restore"), Scope::Write);
        assert_eq!(required_scope(&post, "/v1/workloads/a/databases/b/move"), Scope::Write);
        assert_eq!(required_scope(&get, "/v1/workloads/a/files"), Scope::Read);
        assert_eq!(required_scope(&Method::PUT, "/v1/workloads/a/files"), Scope::Admin);
        assert_eq!(required_scope(&Method::DELETE, "/v1/workloads/a/files"), Scope::Admin);
        assert_eq!(required_scope(&get, "/v1/workloads/a/git"), Scope::Read);
        assert_eq!(required_scope(&Method::PUT, "/v1/workloads/a/git/token"), Scope::Write);
        assert_eq!(required_scope(&post, "/v1/workloads/a/git/push/rotate"), Scope::Write);
        for secret in ["files/content", "volumes/data/files", "volumes/data/file"] {
            assert_eq!(required_scope(&get, &format!("/v1/workloads/a/{secret}")), Scope::Admin);
        }
        assert_eq!(required_scope(&get, "/v1/workloads/a/volumes"), Scope::Read);
        assert_eq!(required_scope(&get, "/v1/workloads/a/parts"), Scope::Read);
        assert_eq!(required_scope(&post, "/v1/workloads/a/parts/web/stop"), Scope::Deploy);
        assert_eq!(required_scope(&get, "/v1/registries"), Scope::Admin);
        assert_eq!(required_scope(&post, "/v1/registries/ghcr.io/test"), Scope::Admin);
        assert_eq!(required_scope(&get, "/v1/shadow/report"), Scope::Read);
        assert_eq!(required_scope(&post, "/v1/shadow/report"), Scope::Admin);
        assert_eq!(required_scope(&post, "/v1/workloads/a/shadow-builds/1"), Scope::Write);
        assert_eq!(required_scope(&post, "/v1/workloads"), Scope::Write);
        assert_eq!(required_scope(&Method::PUT, "/v1/workloads/a/env"), Scope::Write);
        assert_eq!(required_scope(&Method::PATCH, "/v1/workloads/a/env"), Scope::Write);
        assert_eq!(required_scope(&Method::DELETE, "/v1/workloads/a"), Scope::Write);
        assert_eq!(required_scope(&Method::PATCH, "/v1/workloads/a"), Scope::Write);
        assert_eq!(required_scope(&get, "/v1/tokens"), Scope::Admin);
        assert_eq!(required_scope(&get, "/v1/audit"), Scope::Admin);
        assert_eq!(required_scope(&Method::DELETE, "/v1/tokens/3"), Scope::Admin);
        assert_eq!(required_scope(&post, "/elsewhere"), Scope::Admin);
    }

    #[test]
    fn admin_includes_everything_and_the_others_only_themselves() {
        let admin = Actor { name: "a".into(), scopes: vec![Scope::Admin] };
        let deployer = Actor { name: "d".into(), scopes: vec![Scope::Read, Scope::Deploy] };
        for scope in Scope::ALL {
            assert!(admin.allows(scope));
        }
        assert!(deployer.allows(Scope::Deploy) && deployer.allows(Scope::Read));
        assert!(!deployer.allows(Scope::Write) && !deployer.allows(Scope::Admin));
    }

    #[test]
    fn only_a_lone_shadow_scope_is_a_shadow_actor() {
        let actor = |scopes| Actor { name: "s".into(), scopes };
        assert!(actor(vec![Scope::Shadow]).is_shadow());
        assert!(!actor(vec![Scope::Shadow, Scope::Read]).is_shadow());
        assert!(!actor(vec![Scope::Admin]).is_shadow());
        // The scope table never asks for it: only admin "has" it, and admin is not a shadow actor.
        assert!(!actor(vec![Scope::Read, Scope::Deploy, Scope::Write]).allows(Scope::Shadow));
        assert_eq!(Scope::parse("shadow"), Some(Scope::Shadow));
    }

    #[test]
    fn a_runtime_actor_has_plain_scopes_only() {
        let actor = |scopes| Actor { name: "r".into(), scopes };
        assert!(actor(vec![Scope::Read]).is_runtime());
        assert!(actor(vec![Scope::Read, Scope::Deploy, Scope::Write]).is_runtime());
        assert!(!actor(vec![]).is_runtime());
        assert!(!actor(vec![Scope::Admin]).is_runtime());
        assert!(!actor(vec![Scope::Read, Scope::Admin]).is_runtime());
        assert!(!actor(vec![Scope::Shadow]).is_runtime());
        assert!(!actor(vec![Scope::Shadow, Scope::Read]).is_runtime());
    }

    #[test]
    fn the_runtime_gate_lets_dv_workloads_through_and_nothing_named_otherwise() {
        for ok in ["/v1/info", "/v1/status", "/v1/workloads", "/v1/workloads/dv-0123456789ab/env"] {
            assert!(runtime_gate(ok).is_ok(), "{ok}");
        }
        for bad in [
            "/v1/workloads/demo-hello",
            "/v1/workloads/shadow-a/releases",
            "/v1/workloads/cf-x/logs",
            "/v1/workloads/xdv-1",
            "/v1/shadow/report",
        ] {
            assert!(runtime_gate(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn audit_knows_the_workload_of_a_path() {
        assert_eq!(workload_of("/v1/workloads/app-1/deploy"), Some("app-1"));
        assert_eq!(workload_of("/v1/workloads"), None);
        assert_eq!(workload_of("/v1/tokens/4"), None);
        assert_eq!(workload_of("/workloads/app-1/actions/stop"), Some("app-1"));
        assert_eq!(workload_of("/workloads"), None);
        assert_eq!(workload_of("/hooks/app-1"), Some("app-1"));
    }

    #[test]
    fn tokens_are_long_prefixed_and_hash_stably() {
        let token = new_token().unwrap();
        assert!(token.starts_with("enk_") && token.len() == 4 + 64);
        assert_ne!(token, new_token().unwrap());
        assert_eq!(hash_token("abc").len(), 64);
        assert_eq!(hash_token("abc"), hash_token("abc"));
    }
}
