// SPDX-License-Identifier: FSL-1.1-ALv2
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

/// Docker health comes from the controller's heartbeat: only the controller has access to Docker
/// (the API runs without the docker group, which is root-equivalent). A stale or missing
/// heartbeat is the `controller` check's business; here it only means Docker is unknown.
fn docker_check(controller: &Option<(f64, Value)>) -> Value {
    match controller {
        None => json!({ "ok": false, "error": "unknown: the controller has not reported" }),
        Some((age, _)) if *age > CONTROLLER_MAX_SILENCE_SECS => {
            json!({ "ok": false, "error": "unknown: the controller has gone silent" })
        }
        Some((_, detail)) => match detail["docker"].as_bool() {
            Some(true) => json!({ "ok": true }),
            Some(false) => json!({ "ok": false, "error": "the controller cannot reach Docker" }),
            None => json!({ "ok": false, "error": "unknown: the controller does not report it" }),
        },
    }
}

pub async fn status(State(app): State<AppState>) -> (StatusCode, Json<Value>) {
    let mut checks = json!({ "docker": json!({ "ok": false, "error": "unknown: the database is unreachable" }) });
    let mut summary = Value::Null;

    match read(&app).await {
        Ok((schema, controller, edge, counts)) => {
            checks["database"] = json!({ "ok": true });
            checks["schema"] = json!({
                "ok": schema >= contract::SCHEMA_VERSION,
                "version": schema,
                "required": contract::SCHEMA_VERSION,
            });
            checks["docker"] = docker_check(&controller);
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

/// True when the controller's heartbeat is missing or older than it may be.
pub(crate) async fn controller_silent(
    client: &tokio_postgres::Client,
) -> Result<bool, tokio_postgres::Error> {
    let row = client
        .query_one(
            "SELECT NOT EXISTS (SELECT 1 FROM engine.heartbeats WHERE component = 'controller'
                 AND seen_at > now() - make_interval(secs => $1))",
            &[&CONTROLLER_MAX_SILENCE_SECS],
        )
        .await?;
    Ok(row.get(0))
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
                    (SELECT count(*) FROM engine.workloads WHERE NOT starts_with(id, $1)),
                    (SELECT count(*) FROM engine.releases
                       WHERE kind = 'normal' AND status = 'queued'),
                    (SELECT count(*) FROM engine.releases
                       WHERE kind = 'normal' AND status IN ('building', 'deploying')),
                    (SELECT COALESCE(extract(epoch FROM now() - min(created_at)), 0)::float8
                       FROM engine.releases WHERE kind = 'normal' AND status = 'queued'),
                    (SELECT count(*) FROM engine.releases
                       WHERE kind = 'normal' AND status = 'failed'
                         AND finished_at > now() - interval '1 day'
                         AND NOT starts_with(workload_id, $1)),
                    (SELECT count(*) FROM engine.releases
                       WHERE kind = 'shadow' AND status = 'queued')",
            &[&contract::model::PREVIEW_PREFIX],
        )
        .await
        .map_err(|error| error.to_string())?;
    let schema = counts.get(0);
    // They do not make the engine unhealthy (503): it still runs everything.
    let backups = if schema >= contract::SCHEMA_VERSION {
        contract::backups::problems(&client).await.map_err(|error| error.to_string())?
    } else {
        Vec::new()
    };
    let summary = json!({
        "backup_problems": backups,
        "workloads": counts.get::<_, i64>(1),
        "releases": {
            "queued": counts.get::<_, i64>(2),
            "running": counts.get::<_, i64>(3),
            "oldest_queued_seconds": counts.get::<_, f64>(4).round(),
            "failed_last_day": counts.get::<_, i64>(5),
            "shadow_queued": counts.get::<_, i64>(6),
        },
    });
    Ok((schema, beat("controller"), beat("edge"), summary))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docker_health_is_what_the_controller_last_reported() {
        let ok = docker_check(&Some((5.0, json!({ "jobs": 0, "docker": true }))));
        assert_eq!(ok["ok"], json!(true));
        let down = docker_check(&Some((5.0, json!({ "docker": false }))));
        assert_eq!(down["ok"], json!(false));
        assert!(down["error"].as_str().unwrap().contains("cannot reach Docker"));
    }

    #[test]
    fn docker_health_is_unknown_without_a_fresh_report() {
        for beat in [
            None,
            Some((CONTROLLER_MAX_SILENCE_SECS + 1.0, json!({ "docker": true }))),
            Some((1.0, json!({ "jobs": 0 }))),
        ] {
            let check = docker_check(&beat);
            assert_eq!(check["ok"], json!(false));
            assert!(check["error"].as_str().unwrap().starts_with("unknown"));
        }
    }
}
