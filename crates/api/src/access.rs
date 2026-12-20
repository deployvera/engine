// SPDX-License-Identifier: AGPL-3.0-only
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
    /// Tokens and the audit log.
    Admin,
}

impl Scope {
    pub const ALL: [Scope; 4] = [Scope::Read, Scope::Deploy, Scope::Write, Scope::Admin];

    pub fn name(self) -> &'static str {
        match self {
            Scope::Read => "read",
            Scope::Deploy => "deploy",
            Scope::Write => "write",
            Scope::Admin => "admin",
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
}

const DEPLOY_ACTIONS: [&str; 6] =
    ["deploy", "restart", "stop", "start", "rollback", "shadow-builds"];

/// The scope a request needs, from its method and path alone. Unknown shapes fail closed.
pub fn required_scope(method: &Method, path: &str) -> Scope {
    let segments: Vec<&str> = path.trim_matches('/').split('/').collect();
    match segments.as_slice() {
        ["v1", "tokens", ..] | ["v1", "audit"] => Scope::Admin,
        ["v1", ..] if method == Method::GET || method == Method::HEAD => Scope::Read,
        ["v1", "workloads", _, action]
            if method == Method::POST && DEPLOY_ACTIONS.contains(action) =>
        {
            Scope::Deploy
        }
        ["v1", "workloads", ..] => Scope::Write,
        _ => Scope::Admin,
    }
}

/// The workload a path is about, for the audit log.
fn workload_of(path: &str) -> Option<&str> {
    let mut segments = path.trim_matches('/').split('/');
    match (segments.next(), segments.next(), segments.next()) {
        (Some("v1"), Some("workloads"), Some(id)) => Some(id),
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
    if bool::from(given.as_bytes().ct_eq(app.token.as_bytes())) {
        return Ok(Some(Actor { name: "bootstrap".to_owned(), scopes: vec![Scope::Admin] }));
    }
    let client = app.pool.get().await?;
    let found = client
        .query_opt(
            "SELECT id, name, scopes FROM engine.api_tokens
             WHERE token_hash = $1 AND revoked_at IS NULL",
            &[&hash_token(given)],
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
    let needed = required_scope(&method, &path);
    if !actor.allows(needed) {
        record(&app, &actor.name, &method, &path, 403).await;
        return ApiError::forbidden(needed.name()).into_response();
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
        assert_eq!(required_scope(&get, "/v1/shadow/report"), Scope::Read);
        assert_eq!(required_scope(&post, "/v1/shadow/report"), Scope::Admin);
        assert_eq!(required_scope(&post, "/v1/workloads/a/shadow-builds/1"), Scope::Write);
        assert_eq!(required_scope(&post, "/v1/workloads"), Scope::Write);
        assert_eq!(required_scope(&Method::PUT, "/v1/workloads/a/env"), Scope::Write);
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
    fn audit_knows_the_workload_of_a_path() {
        assert_eq!(workload_of("/v1/workloads/app-1/deploy"), Some("app-1"));
        assert_eq!(workload_of("/v1/workloads"), None);
        assert_eq!(workload_of("/v1/tokens/4"), None);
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
