// SPDX-License-Identifier: FSL-1.1-ALv2
//! `engine-api import-coolify-logs`: gives the copied deployments their build logs, read from
//! Coolify's own database (`ops/coolify-logs/`). Coolify's API hands logs only to a token that may
//! also read every variable value; this way no such token exists.

use super::scrub;
use contract::copy as db;
use serde::Deserialize;
use std::collections::HashMap;
use std::io::BufRead;
use tokio_postgres::Client;

/// One line of the input.
#[derive(Deserialize)]
struct Line {
    /// Coolify's deployment uuid.
    id: String,
    logs: String,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Imported {
    pub stored: u64,
    /// Not copied yet, or with its log already.
    pub skipped: u64,
}

/// Reads JSON lines `{"id","logs"}`, `logs` as Coolify stores it. An error never repeats the input.
pub async fn import(client: &Client, input: impl BufRead) -> Result<Imported, String> {
    let mut names: HashMap<String, Vec<String>> = HashMap::new();
    let (mut done, mut number) = (Imported::default(), 0_u64);
    for line in input.lines() {
        let line = line.map_err(|error| error.to_string())?;
        number += 1;
        let line: Line = serde_json::from_str(&line)
            .map_err(|_| format!("line {number} is not {{\"id\",\"logs\"}}"))?;
        let failed = |error: tokio_postgres::Error| format!("line {number}: {error}");
        let Some(application) = db::without_log(client, &line.id).await.map_err(failed)? else {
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
        let log = scrub::build_log(&line.logs, &names[&application]).replace('\0', "");
        db::put_log(client, &line.id, &log).await.map_err(failed)?;
        done.stored += 1;
    }
    Ok(done)
}
