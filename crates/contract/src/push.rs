// SPDX-License-Identifier: FSL-1.1-ALv2
//! Deploy on push (contract 28): the hook secret of a workload, whether pushes deploy, and the
//! pushes that arrived.

use crate::secret;
use crate::store::{self, Error};
use tokio_postgres::Client;

const UTC: &str = "AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')";
/// Deliveries kept per workload.
const KEPT: i64 = 200;

#[derive(Debug, Clone)]
pub struct Settings {
    pub enabled: bool,
    pub watch_paths: Vec<String>,
    /// Since when a rollback holds pushes back.
    pub paused_at: Option<String>,
    pub last_refused_at: Option<String>,
}

/// A push whose signature was right.
#[derive(Debug, Clone)]
pub struct Delivery<'a> {
    /// The forge's id of the delivery.
    pub id: &'a str,
    /// SHA-256 of the body: a captured request sent again under another id is still a repeat.
    pub body_hash: &'a str,
    pub branch: Option<&'a str>,
    pub commit: Option<&'a str>,
}

#[derive(Debug, Clone)]
pub struct Received {
    pub branch: Option<String>,
    pub commit: Option<String>,
    pub result: String,
    pub release: Option<i64>,
    pub received_at: String,
}

/// Stores a new hook secret and turns deploy on push on if it was never set up.
pub async fn set_secret(client: &Client, workload: &str, value: &str) -> Result<(), Error> {
    if !secret::enabled() {
        let why = "ENGINE_SECRET_KEY_FILE is not set: a hook secret is not stored";
        return Err(Error::Data(why.into()));
    }
    let sealed = secret::seal(workload, secret::PUSH_SECRET, value).map_err(Error::Data)?;
    client
        .execute(
            "INSERT INTO engine.push_deploy (workload_id, secret) VALUES ($1, $2)
             ON CONFLICT (workload_id) DO UPDATE SET secret = EXCLUDED.secret",
            &[&workload, &sealed],
        )
        .await?;
    Ok(())
}

/// The hook secret of a workload whose deploy on push is on.
pub async fn active_secret(client: &Client, workload: &str) -> Result<Option<String>, Error> {
    let sql = "SELECT secret FROM engine.push_deploy WHERE workload_id = $1 AND enabled";
    let row = client.query_opt(sql, &[&workload]).await?;
    row.map(|row| secret::open(workload, secret::PUSH_SECRET, row.get(0)))
        .transpose()
        .map_err(Error::Data)
}

pub async fn settings(client: &Client, workload: &str) -> Result<Option<Settings>, Error> {
    let sql = format!(
        "SELECT enabled, watch_paths, to_char(paused_at {UTC}, to_char(last_refused_at {UTC}
         FROM engine.push_deploy WHERE workload_id = $1"
    );
    Ok(client.query_opt(&sql, &[&workload]).await?.map(|row| Settings {
        enabled: row.get(0),
        watch_paths: row.get(1),
        paused_at: row.get(2),
        last_refused_at: row.get(3),
    }))
}

/// Changes what is given. False when deploy on push was never set up.
pub async fn change(
    client: &Client,
    workload: &str,
    enabled: Option<bool>,
    watch_paths: Option<&[String]>,
    paused: Option<bool>,
) -> Result<bool, Error> {
    let changed = client
        .execute(
            "UPDATE engine.push_deploy
             SET enabled = COALESCE($2::boolean, enabled), watch_paths = COALESCE($3, watch_paths),
                 -- turning it on again is a new start: an old rollback holds nothing back
                 paused_at = CASE WHEN $4::boolean OR ($4 IS NULL AND (enabled OR $2 IS NOT TRUE))
                                  THEN CASE WHEN $4 THEN COALESCE(paused_at, now())
                                            ELSE paused_at END END
             WHERE workload_id = $1",
            &[&workload, &enabled, &watch_paths, &paused],
        )
        .await?;
    Ok(changed > 0)
}

/// Holds pushes back after a rollback, where they would deploy.
pub async fn pause(client: &Client, workload: &str) -> Result<(), Error> {
    let sql = "UPDATE engine.push_deploy SET paused_at = COALESCE(paused_at, now())
               WHERE workload_id = $1 AND enabled";
    client.execute(sql, &[&workload]).await?;
    Ok(())
}

/// Notes a call with a wrong signature, at most once a minute.
pub async fn note_refused(client: &Client, workload: &str) -> Result<(), Error> {
    client
        .execute(
            "UPDATE engine.push_deploy SET last_refused_at = now() WHERE workload_id = $1
             AND (last_refused_at IS NULL OR last_refused_at < now() - interval '1 minute')",
            &[&workload],
        )
        .await?;
    Ok(())
}

/// Records a delivery and queues a build of the branch's tip unless `ignored` says why not, pushes
/// are paused, or the workload is stopped. Returns the result and the release; `None` for a
/// delivery that was deployed before. One transaction: when it fails, nothing is recorded and the forge can send
/// the delivery again.
pub async fn receive(
    client: &mut Client,
    workload: &str,
    delivery: &Delivery<'_>,
    ignored: Option<&'static str>,
) -> Result<Option<(&'static str, Option<i64>)>, Error> {
    let transaction = client.transaction().await?;
    let row = transaction
        .query_opt(
            "SELECT p.paused_at IS NOT NULL, w.replicas = 0
             FROM engine.push_deploy p JOIN engine.workloads w ON w.id = p.workload_id
             WHERE p.workload_id = $1 AND p.enabled FOR UPDATE OF p",
            &[&workload],
        )
        .await?;
    let Some(row) = row else { return Ok(None) }; // turned off or deleted a moment ago
    let held = match (row.get(0), row.get(1)) {
        (true, _) => Some("paused"),
        (_, true) => Some("stopped"),
        _ => None,
    };
    let result = ignored.or(held).unwrap_or("deployed");
    let Some(id) = record(transaction.client(), workload, delivery, result).await? else {
        return Ok(None);
    };
    let mut release = None;
    if result == "deployed" {
        // The branch's tip, not the pushed commit: a delivery that arrives late or again can never
        // bring an older commit back.
        let queued = store::enqueue_build_with_token(
            transaction.client(),
            workload,
            None,
            None,
            None,
            false,
        )
        .await?;
        release = Some(queued.id);
        transaction
            .execute(
                "UPDATE engine.push_deliveries SET release_id = $2 WHERE id = $1",
                &[&id, &release],
            )
            .await?;
    }
    transaction.commit().await?;
    Ok(Some((result, release)))
}

/// Writes a delivery with its result into the caller's transaction. `None`: it was acted on before,
/// and the caller must drop the transaction.
pub async fn record(
    client: &Client,
    workload: &str,
    delivery: &Delivery<'_>,
    result: &str,
) -> Result<Option<i64>, Error> {
    // Sent again after it deployed nothing (paused, stopped, another branch configured): judged
    // anew. When its id or its body belongs to one that was deployed, the insert below still finds
    // that one and the whole transaction, this deletion included, is dropped.
    client
        .execute(
            "DELETE FROM engine.push_deliveries
             WHERE workload_id = $1 AND (delivery = $2 OR body_hash = $3)
               AND result NOT IN ('deployed', 'preview')",
            &[&workload, &delivery.id, &delivery.body_hash],
        )
        .await?;
    let inserted = client
        .query_opt(
            "INSERT INTO engine.push_deliveries
                 (workload_id, delivery, body_hash, branch, commit_id, result)
             VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT DO NOTHING RETURNING id",
            &[
                &workload,
                &delivery.id,
                &delivery.body_hash,
                &delivery.branch,
                &delivery.commit,
                &result,
            ],
        )
        .await?;
    let Some(row) = inserted else { return Ok(None) };
    client
        .execute(
            "DELETE FROM engine.push_deliveries WHERE workload_id = $1 AND id <= (
                 SELECT id FROM engine.push_deliveries WHERE workload_id = $1
                 ORDER BY id DESC OFFSET $2 LIMIT 1)",
            &[&workload, &KEPT],
        )
        .await?;
    Ok(Some(row.get(0)))
}

/// The newest deliveries first.
pub async fn deliveries(
    client: &Client,
    workload: &str,
    limit: i64,
) -> Result<Vec<Received>, Error> {
    let sql = format!(
        "SELECT branch, commit_id, result, release_id, to_char(received_at {UTC}
         FROM engine.push_deliveries WHERE workload_id = $1 ORDER BY id DESC LIMIT $2"
    );
    let rows = client.query(&sql, &[&workload, &limit]).await?;
    Ok(rows
        .iter()
        .map(|row| Received {
            branch: row.get(0),
            commit: row.get(1),
            result: row.get(2),
            release: row.get(3),
            received_at: row.get(4),
        })
        .collect())
}
