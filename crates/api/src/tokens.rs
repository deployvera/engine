// SPDX-License-Identifier: FSL-1.1-ALv2
//! Token management and the audit log (admin scope).

use crate::AppState;
use crate::access::{Actor, Scope, hash_token, new_token};
use crate::error::ApiError;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::{Extension, Json};
use serde::Deserialize;
use serde_json::{Value, json};

const MAX_NAME: usize = 64;
const DEFAULT_LIMIT: i64 = 100;
const MAX_LIMIT: i64 = 1000;
const TIME: &str = "'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateToken {
    name: String,
    scopes: Vec<String>,
    /// Absent: the token does not expire.
    #[serde(default)]
    expires_in_days: Option<i32>,
}

impl CreateToken {
    pub(crate) fn new(name: String, scopes: Vec<String>, expires_in_days: Option<i32>) -> Self {
        Self { name, scopes, expires_in_days }
    }
}

const MAX_DAYS: i32 = 3650;

pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"-_.".contains(&b))
}

/// Creates a token. The token itself is in this response only.
pub async fn create(
    State(app): State<AppState>,
    Extension(actor): Extension<Actor>,
    Json(body): Json<CreateToken>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    if !valid_name(&body.name) || body.name == "bootstrap" {
        return Err(ApiError::bad_request(
            "name must be 1-64 characters of lowercase letters, digits, '-', '_' or '.'",
        ));
    }
    let mut scopes = Vec::new();
    for name in &body.scopes {
        let scope = Scope::parse(name).ok_or_else(|| {
            ApiError::bad_request(format!(
                "unknown scope {name:?}; use read, deploy, write, admin or shadow"
            ))
        })?;
        if !scopes.contains(&scope.name()) {
            scopes.push(scope.name());
        }
    }
    if scopes.is_empty() {
        return Err(ApiError::bad_request("at least one scope is required"));
    }
    if scopes.contains(&"shadow") && scopes.len() > 1 {
        return Err(ApiError::bad_request("the shadow scope cannot be combined with others"));
    }

    if body.expires_in_days.is_some_and(|days| !(1..=MAX_DAYS).contains(&days)) {
        return Err(ApiError::bad_request("expires_in_days must be 1 to 3650"));
    }

    let token = new_token()?;
    let client = app.pool.get().await?;
    let scope_names: Vec<String> = scopes.iter().map(|scope| (*scope).to_owned()).collect();
    let row = client
        .query_one(
            "INSERT INTO engine.api_tokens (name, token_hash, scopes, created_by, expires_at)
             VALUES ($1, $2, $3, $4, now() + make_interval(days => $5))
             RETURNING id",
            &[&body.name, &hash_token(&token), &scope_names, &actor.name, &body.expires_in_days],
        )
        .await
        .map_err(|error| {
            if error.code() == Some(&tokio_postgres::error::SqlState::UNIQUE_VIOLATION) {
                ApiError::conflict("a token with this name already exists")
            } else {
                error.into()
            }
        })?;
    let id: i64 = row.get(0);
    Ok((
        StatusCode::CREATED,
        Json(json!({ "id": id, "name": body.name, "scopes": scopes, "token": token })),
    ))
}

/// Names, scopes and usage; never the token or its hash.
pub async fn list(State(app): State<AppState>) -> Result<Json<Value>, ApiError> {
    let client = app.pool.get().await?;
    let rows = client
        .query(
            &format!(
                "SELECT id, name, scopes, created_by,
                        to_char(created_at AT TIME ZONE 'UTC', {TIME}),
                        to_char(last_used_at AT TIME ZONE 'UTC', {TIME}),
                        to_char(revoked_at AT TIME ZONE 'UTC', {TIME}),
                        to_char(expires_at AT TIME ZONE 'UTC', {TIME}),
                        coalesce(expires_at <= now(), false)
                 FROM engine.api_tokens ORDER BY id"
            ),
            &[],
        )
        .await?;
    let tokens: Vec<Value> = rows
        .iter()
        .map(|row| {
            json!({
                "id": row.get::<_, i64>(0),
                "name": row.get::<_, String>(1),
                "scopes": row.get::<_, Vec<String>>(2),
                "created_by": row.get::<_, String>(3),
                "created_at": row.get::<_, Option<String>>(4),
                "last_used_at": row.get::<_, Option<String>>(5),
                "revoked_at": row.get::<_, Option<String>>(6),
                "expires_at": row.get::<_, Option<String>>(7),
                "expired": row.get::<_, bool>(8),
            })
        })
        .collect();
    Ok(Json(Value::Array(tokens)))
}

/// Revokes a token at once; its row stays so audit entries remain attributable.
pub async fn revoke(
    State(app): State<AppState>,
    Path(id): Path<i64>,
) -> Result<StatusCode, ApiError> {
    let client = app.pool.get().await?;
    let changed = client
        .execute(
            "UPDATE engine.api_tokens SET revoked_at = now() WHERE id = $1 AND revoked_at IS NULL",
            &[&id],
        )
        .await?;
    if changed == 1 {
        return Ok(StatusCode::NO_CONTENT);
    }
    Err(ApiError::not_found(format!("no active token {id}")))
}

#[derive(Debug, Deserialize)]
pub struct AuditQuery {
    limit: Option<i64>,
    workload: Option<String>,
}

/// Audit rows, newest first: `id, at, actor, method, path, status, workload_id`. `before` pages
/// back by id, `text` is looked for in who, method, path and result.
pub(crate) async fn audit_rows(
    client: &tokio_postgres::Client,
    workload: Option<&str>,
    before: Option<i64>,
    text: Option<&str>,
    limit: i64,
) -> Result<Vec<tokio_postgres::Row>, tokio_postgres::Error> {
    client
        .query(
            &format!(
                "SELECT id, to_char(at AT TIME ZONE 'UTC', {TIME}), actor, method, path, status,
                        workload_id
                 FROM engine.audit_log
                 WHERE ($1::text IS NULL OR workload_id = $1)
                   AND ($2::bigint IS NULL OR id < $2)
                   AND ($3::text IS NULL OR position(lower($3) IN
                        lower(concat_ws(' ', actor, method, path, status))) > 0)
                 ORDER BY id DESC LIMIT $4"
            ),
            &[&workload, &before, &text, &limit],
        )
        .await
}

/// Newest first.
pub async fn audit(
    State(app): State<AppState>,
    Query(query): Query<AuditQuery>,
) -> Result<Json<Value>, ApiError> {
    let client = app.pool.get().await?;
    let limit = query.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let rows = audit_rows(&client, query.workload.as_deref(), None, None, limit).await?;
    let entries: Vec<Value> = rows
        .iter()
        .map(|row| {
            json!({
                "id": row.get::<_, i64>(0),
                "at": row.get::<_, Option<String>>(1),
                "actor": row.get::<_, String>(2),
                "method": row.get::<_, String>(3),
                "path": row.get::<_, String>(4),
                "status": row.get::<_, i32>(5),
                "workload": row.get::<_, Option<String>>(6),
            })
        })
        .collect();
    Ok(Json(Value::Array(entries)))
}
