// SPDX-License-Identifier: FSL-1.1-ALv2
//! `engine-api import-coolify-logs`: gives the copied deployments their build logs, read from
//! Coolify's own database (`ops/coolify-logs/`). Coolify's API hands logs only to a token that may
//! also read every variable value; this way no such token exists. The input may never end: then the
//! copied history follows Coolify within seconds, builds that are still running included.

use super::{appinfo, scrub};
use contract::copy as db;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::BufRead;
use std::time::{Duration, Instant};
use tokio_postgres::Client;

/// The input is alive: noted in the copy this often.
const BEAT_EVERY: Duration = Duration::from_secs(20);
/// Deployments whose last line is remembered, so that a repeated one costs nothing.
const REMEMBERED: usize = 1000;

/// One line of the input.
#[derive(Deserialize)]
#[serde(untagged)]
enum Line {
    /// A deployment as it is now, with the names of its application's variables.
    Now { application: String, names: Vec<String>, deployment: Value, logs: Option<String> },
    /// The log of a copied deployment (`id` is Coolify's uuid).
    Ended { id: String, logs: String },
    Beat {
        #[serde(rename = "beat")]
        _beat: bool,
    },
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Imported {
    pub stored: u64,
    /// Not copied yet, or with its log already.
    pub skipped: u64,
}

/// Stores the deployment and what its log holds so far, scrubbed like the copy does it.
async fn put_now(
    client: &Client,
    application: &str,
    names: &[String],
    raw: &Value,
    logs: Option<&str>,
) -> Result<bool, tokio_postgres::Error> {
    let mut item = appinfo::deployment(raw);
    let Some(id) = item.get("id").cloned() else { return Ok(false) };
    if let Some(message) = item.get_mut("message") {
        *message = scrub::text(message, names);
    }
    let log = logs.map(|raw| scrub::build_log(raw, names).replace('\0', ""));
    let put = db::put(client, "deployment", &id, application, &json!(item), log.as_deref()).await?;
    Ok(put != db::Put::Same)
}

/// Reads JSON lines (see [`Line`]), `logs` as Coolify stores it. An error never repeats the input.
pub async fn import(client: &Client, input: impl BufRead) -> Result<Imported, String> {
    let mut names: HashMap<String, Vec<String>> = HashMap::new();
    let (mut done, mut number) = (Imported::default(), 0_u64);
    let mut last: HashMap<String, u64> = HashMap::new();
    let mut beat: Option<Instant> = None;
    for line in input.lines() {
        let line = line.map_err(|error| error.to_string())?;
        number += 1;
        let mut hasher = DefaultHasher::new();
        line.hash(&mut hasher);
        let hash = hasher.finish();
        let line: Line = serde_json::from_str(&line)
            .map_err(|_| format!("line {number} is not {{\"id\",\"logs\"}}"))?;
        let failed = |error: tokio_postgres::Error| format!("line {number}: {error}");
        let (id, logs) = match line {
            Line::Ended { id, logs } => (id, logs),
            Line::Beat { .. } => {
                if beat.is_none_or(|at| at.elapsed() >= BEAT_EVERY) {
                    db::put_document(client, "run", db::FOLLOWER, &json!({}))
                        .await
                        .map_err(failed)?;
                    beat = Some(Instant::now());
                }
                continue;
            }
            Line::Now { application, names, deployment, logs } => {
                let id = deployment["deployment_uuid"].as_str().unwrap_or_default().to_owned();
                if last.len() >= REMEMBERED {
                    last.clear();
                }
                let known = last.insert(id, hash) == Some(hash);
                let logs = logs.as_deref();
                if !known
                    && put_now(client, &application, &names, &deployment, logs)
                        .await
                        .map_err(failed)?
                {
                    done.stored += 1;
                } else {
                    done.skipped += 1;
                }
                continue;
            }
        };
        let Some(application) = db::without_log(client, &id).await.map_err(failed)? else {
            done.skipped += 1;
            continue;
        };
        if !names.contains_key(&application) {
            let known = db::document(client, "variables", &application).await.map_err(failed)?;
            // Without the names, values the scrubber only knows by name would stay readable.
            let Some(known) = known.and_then(|(value, _)| value.as_object().cloned()) else {
                done.skipped += 1;
                continue;
            };
            names.insert(application.clone(), known.into_iter().map(|(name, _)| name).collect());
        }
        // Postgres text holds no NUL.
        let log = scrub::build_log(&logs, &names[&application]).replace('\0', "");
        db::put_log(client, &id, &log).await.map_err(failed)?;
        done.stored += 1;
    }
    Ok(done)
}
