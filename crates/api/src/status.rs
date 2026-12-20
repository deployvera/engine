// SPDX-License-Identifier: AGPL-3.0-only
//! `GET /v1/status`: one answer to "is the engine healthy?". 200 when every check passes, 503
//! otherwise, with the same body either way so a person can see which check failed.

use crate::AppState;
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use serde_json::{Value, json};

/// A component that has not reported for longer than this is down. Both report on every pass,
/// and a pass happens at least every resync interval (30 s and 60 s by default).
const CONTROLLER_MAX_SILENCE_SECS: f64 = 120.0;
const EDGE_MAX_SILENCE_SECS: f64 = 180.0;

/// A component's own entry: fresh enough, and what it last said.
fn heartbeat_check(row: Option<(f64, Value)>, max_silence: f64) -> Value {
    match row {
        None => json!({ "ok": false, "error": "has never reported" }),
        Some((age, detail)) => json!({
            "ok": age <= max_silence,
            "age_seconds": age.round(),
            "detail": detail,
        }),
    }
}

pub async fn status(State(app): State<AppState>) -> (StatusCode, Json<Value>) {
    let docker = json!({ "ok": app.docker.ping().await.is_ok() });
    let mut checks = json!({ "docker": docker });
    let mut summary = Value::Null;

    match read(&app).await {
        Ok((schema, controller, edge, counts)) => {
            checks["database"] = json!({ "ok": true });
            checks["schema"] = json!({
                "ok": schema >= contract::SCHEMA_VERSION,
                "version": schema,
                "required": contract::SCHEMA_VERSION,
            });
            checks["controller"] = heartbeat_check(controller, CONTROLLER_MAX_SILENCE_SECS);
            checks["edge"] = heartbeat_check(edge, EDGE_MAX_SILENCE_SECS);
            summary = counts;
        }
        Err(error) => {
            eprintln!("status check: {error}");
            checks["database"] = json!({ "ok": false, "error": "unreachable" });
        }
    }

    let healthy = ["database", "schema", "docker", "controller", "edge"]
        .iter()
        .all(|name| checks[*name]["ok"] == json!(true));
    let code = if healthy { StatusCode::OK } else { StatusCode::SERVICE_UNAVAILABLE };
    (code, Json(json!({ "healthy": healthy, "checks": checks, "summary": summary })))
}

type Beat = Option<(f64, Value)>;

async fn read(app: &AppState) -> Result<(i32, Beat, Beat, Value), String> {
    let client = app.pool.get().await.map_err(|error| error.to_string())?;
    let beats = client
        .query(
            "SELECT component, extract(epoch FROM now() - seen_at)::float8, detail
             FROM engine.heartbeats",
            &[],
        )
        .await
        .map_err(|error| error.to_string())?;
    let beat = |name: &str| -> Beat {
        beats
            .iter()
            .find(|row| row.get::<_, String>(0) == name)
            .map(|row| (row.get::<_, f64>(1), row.get::<_, Value>(2)))
    };
    let counts = client
        .query_one(
            "SELECT COALESCE((SELECT max(version) FROM engine.schema_version), 0),
                    (SELECT count(*) FROM engine.workloads),
                    (SELECT count(*) FROM engine.releases
                       WHERE kind = 'normal' AND status = 'queued'),
                    (SELECT count(*) FROM engine.releases
                       WHERE kind = 'normal' AND status IN ('building', 'deploying')),
                    (SELECT COALESCE(extract(epoch FROM now() - min(created_at)), 0)::float8
                       FROM engine.releases WHERE kind = 'normal' AND status = 'queued'),
                    (SELECT count(*) FROM engine.releases
                       WHERE kind = 'normal' AND status = 'failed'
                         AND finished_at > now() - interval '1 day'),
                    (SELECT count(*) FROM engine.releases
                       WHERE kind = 'shadow' AND status = 'queued')",
            &[],
        )
        .await
        .map_err(|error| error.to_string())?;
    let summary = json!({
        "workloads": counts.get::<_, i64>(1),
        "releases": {
            "queued": counts.get::<_, i64>(2),
            "running": counts.get::<_, i64>(3),
            "oldest_queued_seconds": counts.get::<_, f64>(4).round(),
            "failed_last_day": counts.get::<_, i64>(5),
            "shadow_queued": counts.get::<_, i64>(6),
        },
    });
    Ok((counts.get(0), beat("controller"), beat("edge"), summary))
}
