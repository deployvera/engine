// SPDX-License-Identifier: FSL-1.1-ALv2
//! Shadow builds: the platform asks the engine to build the commit another builder is building,
//! and later compares the two. A shadow release is built and measured by the controller, its
//! image removed, and it is never started (`docs/migration.md`, section 4).

use crate::AppState;
use crate::error::ApiError;
use crate::workloads::load;
use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::http::header::{CONTENT_TYPE, RETRY_AFTER};
use axum::response::{IntoResponse, Response};
use contract::model::Source;
use contract::store;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_postgres::error::SqlState;

/// Shadow builds queued or building engine-wide before new ones are refused (`ENGINE_SHADOW_MAX_QUEUED`).
const DEFAULT_MAX_QUEUED: i64 = 3;
const RETRY_AFTER_SECONDS: &str = "60";
/// Longest build time a caller may report: about 115 days.
const MAX_SECONDS: f64 = 1.0e7;
const EXTERNAL_STATUSES: [&str; 3] = ["finished", "failed", "cancelled"];
const MAX_DISAGREEMENTS: i64 = 100;
const MAX_ERROR_CHARS: i32 = 300;

fn max_queued() -> i64 {
    std::env::var("ENGINE_SHADOW_MAX_QUEUED")
        .ok()
        .and_then(|value| value.parse().ok())
        .filter(|limit| *limit >= 0)
        .unwrap_or(DEFAULT_MAX_QUEUED)
}

/// What the platform saw the other builder do.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct External {
    status: String,
    seconds: f64,
}

impl External {
    fn validated(&self) -> Result<Value, ApiError> {
        if !EXTERNAL_STATUSES.contains(&self.status.as_str()) {
            return Err(ApiError::bad_request(format!(
                "external.status must be one of {EXTERNAL_STATUSES:?}"
            )));
        }
        if !self.seconds.is_finite() || !(0.0..=MAX_SECONDS).contains(&self.seconds) {
            return Err(ApiError::bad_request("external.seconds must be a number of seconds"));
        }
        Ok(json!({ "status": self.status, "seconds": self.seconds }))
    }
}

/// A repository read token. `Debug` never shows it, so no log line or error can.
#[derive(Deserialize)]
#[serde(transparent)]
pub struct Token(String);

impl Token {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Token(***)")
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateBody {
    /// Branch, tag or commit to build instead of the configured one.
    #[serde(rename = "ref")]
    git_ref: Option<String>,
    external: Option<External>,
    /// Read token for a private repository (https only), good for an hour; kept in
    /// `engine.release_credentials`, never on the release and never returned.
    git_token: Option<Token>,
}

/// Queues a shadow build of a git workload. Nothing about the workload changes: no replicas, no
/// generation, no routes.
pub async fn create(
    State(app): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<CreateBody>>,
) -> Result<Response, ApiError> {
    let body = body.map(|Json(body)| body).unwrap_or_default();
    if let Some(git_ref) = &body.git_ref {
        builder::validate_ref(git_ref).map_err(ApiError::bad_request)?;
    }
    let external = body.external.as_ref().map(External::validated).transpose()?;
    let mut client = app.pool.get().await?;
    let workload = load(&client, &id).await?;
    match &workload.source {
        None => return Err(ApiError::conflict("the workload has no git source to build")),
        Some(Source::Image { .. }) => {
            return Err(ApiError::bad_request("shadow builds need a git source, not an image"));
        }
        Some(Source::Git { url, .. }) => {
            if let Some(Token(token)) = &body.git_token {
                builder::validate_git_token(token).map_err(ApiError::bad_request)?;
                if !url.starts_with("https://") {
                    return Err(ApiError::bad_request("a git token needs an https repository URL"));
                }
            }
        }
    }
    let token = body.git_token.as_ref().map(|Token(token)| token.as_str());
    let queued = store::enqueue_shadow_with_token(
        &mut client,
        &id,
        body.git_ref.as_deref(),
        external.as_ref(),
        token,
        max_queued(),
    )
    .await?;
    match queued {
        Some(release) => Ok((StatusCode::ACCEPTED, Json(release)).into_response()),
        None => Ok(too_many()),
    }
}

/// 429 with `Retry-After`; `ApiError` has no such status, and the shape is the same problem document.
fn too_many() -> Response {
    let body = json!({
        "type": "about:blank",
        "title": "Too many requests",
        "status": 429,
        "detail": "too many shadow builds are queued or building; retry later",
    });
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(CONTENT_TYPE, "application/problem+json"), (RETRY_AFTER, RETRY_AFTER_SECONDS)],
        body.to_string(),
    )
        .into_response()
}

#[derive(Debug, Deserialize)]
pub struct ReportQuery {
    since: Option<String>,
}

/// `YYYY-MM-DDTHH:MM:SS[.fraction](Z|+HH:MM|-HH:MM)`; Postgres checks that the date exists.
fn is_rfc3339(text: &str) -> bool {
    let bytes = text.as_bytes();
    let digits = |range: std::ops::Range<usize>| {
        bytes.get(range).is_some_and(|part| part.iter().all(u8::is_ascii_digit))
    };
    let separators = [(4, b'-'), (7, b'-'), (10, b'T'), (13, b':'), (16, b':')];
    if bytes.len() < 20
        || !digits(0..4)
        || !digits(5..7)
        || !digits(8..10)
        || !digits(11..13)
        || !digits(14..16)
        || !digits(17..19)
        || separators.iter().any(|(at, byte)| bytes[*at] != *byte)
    {
        return false;
    }
    let mut rest = &bytes[19..];
    if rest.first() == Some(&b'.') {
        let fraction = rest[1..].iter().take_while(|byte| byte.is_ascii_digit()).count();
        if !(1..=9).contains(&fraction) {
            return false;
        }
        rest = &rest[1 + fraction..];
    }
    match rest {
        [b'Z'] => true,
        [b'+' | b'-', h1, h2, b':', m1, m2] => {
            [h1, h2, m1, m2].iter().all(|byte| byte.is_ascii_digit())
        }
        _ => false,
    }
}

const TIME_FORMAT: &str = "'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'";

/// Engine against external results for the shadow builds since a date (default: 14 days). Counts,
/// medians and the disagreements; never variables or logs.
pub async fn report(
    State(app): State<AppState>,
    Query(query): Query<ReportQuery>,
) -> Result<Json<Value>, ApiError> {
    if query.since.as_deref().is_some_and(|since| !is_rfc3339(since)) {
        return Err(ApiError::bad_request("since must be an RFC 3339 timestamp"));
    }
    let since = query.since.as_deref();
    let client = app.pool.get().await?;
    let bad_date = |error: tokio_postgres::Error| match error.code() {
        Some(code)
            if *code == SqlState::DATETIME_FIELD_OVERFLOW
                || *code == SqlState::INVALID_DATETIME_FORMAT =>
        {
            ApiError::bad_request("since is not a valid date")
        }
        _ => ApiError::from(error),
    };
    let window = "COALESCE($1::text::timestamptz, now() - interval '14 days')";
    let totals = format!(
        "SELECT
             to_char({window} AT TIME ZONE 'UTC', {TIME_FORMAT}),
             count(*) FILTER (WHERE status IN ('shadowed', 'failed', 'cancelled')),
             count(*) FILTER (WHERE status = 'shadowed'),
             count(*) FILTER (WHERE status = 'failed'),
             count(*) FILTER (WHERE status IN ('queued', 'building')),
             count(*) FILTER (WHERE comparable),
             count(*) FILTER (WHERE comparable AND agrees),
             percentile_cont(0.5) WITHIN GROUP (ORDER BY engine_seconds),
             percentile_cont(0.5) WITHIN GROUP (ORDER BY external_seconds),
             count(*) FILTER (WHERE status = 'skipped_busy')
         FROM (
             SELECT status,
                 status IN ('shadowed', 'failed')
                     AND external->>'status' IN ('finished', 'failed') AS comparable,
                 (status = 'shadowed') = (external->>'status' = 'finished') AS agrees,
                 CASE WHEN jsonb_typeof(build_stats->'seconds') = 'number'
                      THEN (build_stats->>'seconds')::float8 END AS engine_seconds,
                 CASE WHEN jsonb_typeof(external->'seconds') = 'number'
                      THEN (external->>'seconds')::float8 END AS external_seconds
             FROM engine.releases WHERE kind = 'shadow' AND created_at >= {window}
         ) shadow"
    );
    let row = client.query_one(&totals, &[&since]).await.map_err(bad_date)?;
    let (compared, agreeing): (i64, i64) = (row.get(5), row.get(6));
    let disagreements = format!(
        "SELECT id, workload_id, status, left(error, {MAX_ERROR_CHARS}), external->>'status',
             CASE WHEN jsonb_typeof(build_stats->'seconds') = 'number'
                  THEN (build_stats->>'seconds')::float8 END,
             CASE WHEN jsonb_typeof(external->'seconds') = 'number'
                  THEN (external->>'seconds')::float8 END,
             to_char(created_at AT TIME ZONE 'UTC', {TIME_FORMAT}), build_stats->>'error_class'
         FROM engine.releases
         WHERE kind = 'shadow' AND created_at >= {window}
           AND status IN ('shadowed', 'failed')
           AND external->>'status' IN ('finished', 'failed')
           AND (status = 'shadowed') <> (external->>'status' = 'finished')
         ORDER BY id DESC LIMIT {MAX_DISAGREEMENTS}"
    );
    let rows = client.query(&disagreements, &[&since]).await.map_err(bad_date)?;
    let listed: Vec<Value> = rows
        .iter()
        .map(|row| {
            let status: String = row.get(2);
            json!({
                "workload_id": row.get::<_, String>(1),
                "release": row.get::<_, i64>(0),
                "engine_status": if status == "shadowed" { "finished" } else { "failed" },
                "external_status": row.get::<_, String>(4),
                "engine_seconds": row.get::<_, Option<f64>>(5),
                "external_seconds": row.get::<_, Option<f64>>(6),
                "error": row.get::<_, Option<String>>(3),
                "created_at": row.get::<_, String>(7),
                "error_class": row.get::<_, Option<String>>(8),
            })
        })
        .collect();
    Ok(Json(json!({
        "since": row.get::<_, String>(0),
        "total": row.get::<_, i64>(1),
        "engine": { "finished": row.get::<_, i64>(2), "failed": row.get::<_, i64>(3) },
        "pending": row.get::<_, i64>(4),
        "skipped_busy": row.get::<_, i64>(9),
        "compared": compared,
        "parity": {
            "count": agreeing,
            "rate": (compared > 0).then(|| agreeing as f64 / compared as f64),
        },
        "median_seconds": {
            "engine": row.get::<_, Option<f64>>(7),
            "external": row.get::<_, Option<f64>>(8),
        },
        "disagreements": listed,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_must_be_rfc3339() {
        for good in [
            "2026-12-20T10:00:00Z",
            "2026-12-20T10:00:00.123456Z",
            "2026-12-20T10:00:00+03:00",
            "2026-12-20T10:00:00-05:30",
        ] {
            assert!(is_rfc3339(good), "{good}");
        }
        for bad in [
            "",
            "yesterday",
            "now",
            "infinity",
            "2026-12-20",
            "2026-12-20 10:00:00Z",
            "2026-12-20T10:00:00",
            "2026-12-20T10:00:00.Z",
            "2026-12-20T10:00:00+0300",
            "2026-12-20T10:00:00Z; DROP TABLE x",
        ] {
            assert!(!is_rfc3339(bad), "{bad}");
        }
    }

    #[test]
    fn external_results_are_validated() {
        let ok = External { status: "finished".into(), seconds: 12.5 };
        assert_eq!(ok.validated().unwrap(), json!({"status": "finished", "seconds": 12.5}));
        for (status, seconds) in
            [("done", 1.0), ("failed", -1.0), ("failed", f64::NAN), ("failed", 1.0e12)]
        {
            let bad = External { status: status.into(), seconds };
            assert!(bad.validated().is_err(), "{status} {seconds}");
        }
    }
}
