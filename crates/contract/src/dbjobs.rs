// SPDX-License-Identifier: FSL-1.1-ALv2
//! Questions the API puts to a running database. Only the controller reaches Docker, so a request
//! is a row in `engine.database_jobs` (contract 29) that it answers. Also the VPN port of a
//! database.

use crate::WORK_CHANNEL;
use crate::model::{VPN_PORTS, Workload};
use crate::secret;
use crate::store::Error;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::time::{Duration, Instant};
use tokio_postgres::Client;

/// Also in `secret::PLACES`.
const SECRET: &str = "database_jobs.secret";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Stats,
    Rotate,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Stats => "stats",
            Kind::Rotate => "rotate",
        }
    }
}

/// What a running database says about itself.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stats {
    pub version: String,
    pub bytes: Option<i64>,
    pub connections: Option<i64>,
    pub max_connections: Option<i64>,
    /// The biggest tables with their size in bytes (PostgreSQL).
    pub tables: Vec<(String, i64)>,
}

/// A job the controller claimed. No `Debug`: it can hold a password.
pub struct Claimed {
    pub id: i64,
    pub kind: Kind,
    pub workload: String,
    pub uid: String,
    pub secret: Option<String>,
    /// Rotate: passwords of earlier attempts that may be the server's one now.
    pub earlier: Vec<String>,
}

/// Queues a job. `None`: one of this kind is queued or running for this database already.
/// Finished rows of the same kind are removed, unless they keep a password.
pub async fn request(
    client: &Client,
    workload: &Workload,
    kind: Kind,
    password: Option<&str>,
) -> Result<Option<i64>, Error> {
    let sealed = password
        .map(|password| secret::seal(&workload.id, SECRET, password))
        .transpose()
        .map_err(Error::Data)?;
    client
        .execute(
            "DELETE FROM engine.database_jobs WHERE workload_uid = $1::text::uuid AND kind = $2
                 AND status IN ('succeeded', 'failed') AND secret IS NULL",
            &[&workload.uid, &kind.name()],
        )
        .await?;
    let sql = format!(
        "WITH job AS (
             INSERT INTO engine.database_jobs (workload_id, workload_uid, kind, status, secret)
             VALUES ($1, $2::text::uuid, $3, 'queued', $4)
             ON CONFLICT (workload_uid, kind) WHERE status IN ('queued', 'running') DO NOTHING
             RETURNING id)
         SELECT id, pg_notify('{WORK_CHANNEL}', '') FROM job"
    );
    let row = client.query_opt(&sql, &[&workload.id, &workload.uid, &kind.name(), &sealed]).await?;
    Ok(row.map(|row| row.get(0)))
}

/// Asks for the figures of a database and waits at most `wait` for them. `None`: no answer in
/// time (the controller is not running, or it is busy).
pub async fn stats(
    client: &Client,
    workload: &Workload,
    wait: Duration,
) -> Result<Option<Result<Stats, String>>, Error> {
    request(client, workload, Kind::Stats, None).await?;
    let deadline = Instant::now() + wait;
    loop {
        let row = client
            .query_opt(
                "SELECT status, result, error FROM engine.database_jobs
                 WHERE workload_uid = $1::text::uuid AND kind = 'stats' ORDER BY id DESC LIMIT 1",
                &[&workload.uid],
            )
            .await?;
        if let Some(row) = row {
            match row.get::<_, &str>("status") {
                "succeeded" => {
                    let result: Option<serde_json::Value> = row.get("result");
                    let stats = serde_json::from_value(result.unwrap_or_default())
                        .map_err(|error| Error::Data(error.to_string()))?;
                    return Ok(Some(Ok(stats)));
                }
                "failed" => {
                    let error: Option<String> = row.get("error");
                    return Ok(Some(Err(error.unwrap_or_default())));
                }
                _ => {}
            }
        }
        if Instant::now() >= deadline {
            return Ok(None);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

/// The last rotation of this database: its status and what went wrong.
pub async fn last_rotation(
    client: &Client,
    workload: &Workload,
) -> Result<Option<(String, Option<String>)>, Error> {
    let row = client
        .query_opt(
            "SELECT status, error FROM engine.database_jobs
             WHERE workload_uid = $1::text::uuid AND kind = 'rotate' ORDER BY id DESC LIMIT 1",
            &[&workload.uid],
        )
        .await?;
    Ok(row.map(|row| (row.get(0), row.get(1))))
}

/// Applications linked to this database whose container was made before its last new password.
pub async fn stale_apps(client: &Client, database: &Workload) -> Result<Vec<String>, Error> {
    let rows = client
        .query(
            "SELECT w.id FROM engine.workloads w
             JOIN engine.database_jobs j ON j.workload_uid = $1::text::uuid
                 AND j.kind = 'rotate' AND j.status = 'succeeded'
             WHERE w.spec -> 'databases' @> jsonb_build_array(jsonb_build_object('id', $2::text))
               AND w.current_release IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM engine.releases r
                               WHERE r.workload_id = w.id AND r.created_at >= j.finished_at)
             ORDER BY w.id",
            &[&database.uid, &database.id],
        )
        .await?;
    Ok(rows.iter().map(|row| row.get(0)).collect())
}

/// Marks every queued job `running` and returns it with its passwords opened. A new password
/// waits while its database is in `busy` (being deployed, backed up or restored). A job whose
/// password cannot be opened fails on its own.
pub async fn claim(client: &Client, busy: &HashSet<String>) -> Result<Vec<Claimed>, Error> {
    let busy: Vec<&String> = busy.iter().collect();
    let rows = client
        .query(
            "UPDATE engine.database_jobs SET status = 'running'
             WHERE status = 'queued' AND NOT (kind = 'rotate' AND workload_id = ANY($1))
             RETURNING id, kind, workload_id, workload_uid::text, secret",
            &[&busy],
        )
        .await?;
    let mut claimed = Vec::new();
    for row in &rows {
        let (id, workload): (i64, String) = (row.get(0), row.get(2));
        let uid: String = row.get(3);
        let stored: Option<String> = row.get(4);
        let kind = if row.get::<_, &str>(1) == "rotate" { Kind::Rotate } else { Kind::Stats };
        let secret = match stored.map(|s| secret::open(&workload, SECRET, &s)).transpose() {
            Ok(secret) => secret,
            Err(error) => {
                finish(client, id, Err(error)).await?;
                continue;
            }
        };
        let mut earlier = Vec::new();
        if kind == Kind::Rotate {
            let sql = "SELECT secret FROM engine.database_jobs
                 WHERE workload_uid = $1::text::uuid AND kind = 'rotate' AND status = 'failed'
                   AND secret IS NOT NULL ORDER BY id";
            for row in client.query(sql, &[&uid]).await? {
                // One that does not open is of no use as a candidate.
                earlier.extend(secret::open(&workload, SECRET, row.get(0)).ok());
            }
        }
        claimed.push(Claimed { id, kind, workload, uid, secret, earlier });
    }
    Ok(claimed)
}

/// A failed rotation keeps its password: an earlier run of the job may already have given it to the
/// server, so it may be the only copy. It is emptied when a rotation of the database succeeds.
pub async fn finish(
    client: &Client,
    id: i64,
    outcome: Result<Option<Stats>, String>,
) -> Result<(), Error> {
    let (status, result, error) = match outcome {
        Ok(stats) => ("succeeded", stats.and_then(|s| serde_json::to_value(s).ok()), None),
        Err(error) => ("failed", None, Some(error)),
    };
    let done = status == "succeeded";
    client
        .execute(
            "WITH job AS (
                 UPDATE engine.database_jobs SET status = $2, result = $3, error = $4,
                     secret = CASE WHEN $2 = 'failed' AND kind = 'rotate' THEN secret END,
                     finished_at = now()
                 WHERE id = $1 RETURNING workload_uid, kind)
             UPDATE engine.database_jobs o SET secret = NULL FROM job
             WHERE $5 AND job.kind = 'rotate' AND o.kind = 'rotate'
               AND o.workload_uid = job.workload_uid AND o.id <> $1",
            &[&id, &status, &result, &error, &done],
        )
        .await?;
    Ok(())
}

/// After a restart of the controller: a rotation is run again (every step can be repeated), a
/// question nobody waits for is over.
pub async fn recover(client: &Client) -> Result<(), Error> {
    client
        .batch_execute(
            "UPDATE engine.database_jobs SET status = 'queued'
                 WHERE status = 'running' AND kind = 'rotate';
             UPDATE engine.database_jobs SET status = 'failed', finished_at = now(),
                 error = 'interrupted' WHERE status = 'running';",
        )
        .await?;
    Ok(())
}

/// The VPN port the running container of a database publishes (that of its live release).
pub async fn published_vpn(client: &Client, workload_id: &str) -> Result<Option<u16>, Error> {
    let sql = "SELECT v.port FROM engine.vpn_releases v
         JOIN engine.workloads w ON w.current_release = v.release_id WHERE w.id = $1";
    let row = client.query_opt(sql, &[&workload_id]).await?;
    Ok(row.and_then(|row| u16::try_from(row.get::<_, i32>(0)).ok()))
}

/// Records what the container of a release publishes on the VPN address.
pub async fn record_vpn(client: &Client, release: i64, port: Option<u16>) -> Result<(), Error> {
    match port {
        Some(port) => {
            let sql = "INSERT INTO engine.vpn_releases (release_id, port) VALUES ($1, $2)
                 ON CONFLICT (release_id) DO UPDATE SET port = excluded.port";
            client.execute(sql, &[&release, &i32::from(port)]).await?;
        }
        None => {
            let sql = "DELETE FROM engine.vpn_releases WHERE release_id = $1";
            client.execute(sql, &[&release]).await?;
        }
    }
    Ok(())
}

/// Gives a database the lowest free VPN port (or keeps the one it has). A port is free when no
/// workload asks for it and no live container publishes it. `None`: no free port.
pub async fn open_vpn(client: &Client, workload_id: &str) -> Result<Option<u16>, Error> {
    let sql = "UPDATE engine.workloads w
         SET spec = jsonb_set(w.spec, '{vpn_port}', to_jsonb(chosen.port)),
             generation = w.generation + 1, updated_at = now()
         FROM (SELECT coalesce(
                   (SELECT (spec ->> 'vpn_port')::int FROM engine.workloads WHERE id = $1),
                   (SELECT min(free) FROM generate_series($2::int, $3::int) free
                    WHERE NOT EXISTS (SELECT 1 FROM engine.workloads
                                      WHERE spec ->> 'vpn_port' = free::text)
                      AND NOT EXISTS (SELECT 1 FROM engine.vpn_releases v
                                      JOIN engine.workloads live ON live.current_release = v.release_id
                                      WHERE v.port = free AND live.id <> $1))) AS port) chosen
         WHERE w.id = $1 AND chosen.port IS NOT NULL AND jsonb_typeof(w.spec -> 'database') = 'object'
         RETURNING chosen.port";
    let range = (i32::from(*VPN_PORTS.start()), i32::from(*VPN_PORTS.end()));
    let row = client.query_opt(sql, &[&workload_id, &range.0, &range.1]).await?;
    Ok(row.and_then(|row| u16::try_from(row.get::<_, i32>(0)).ok()))
}

/// `false`: it had none.
pub async fn close_vpn(client: &Client, workload_id: &str) -> Result<bool, Error> {
    let sql = "UPDATE engine.workloads SET spec = spec - 'vpn_port',
             generation = generation + 1, updated_at = now()
         WHERE id = $1 AND spec ? 'vpn_port'";
    Ok(client.execute(sql, &[&workload_id]).await? > 0)
}
