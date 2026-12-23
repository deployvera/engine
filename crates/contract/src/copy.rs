// SPDX-License-Identifier: FSL-1.1-ALv2
//! `engine.admin_copy`: what the admin UI keeps of Coolify and of the platform's request counts.
//! `data` and `log` must already be allow-listed and scrubbed; they are stored as they are.

use serde_json::Value;
use tokio_postgres::{Client, Error};

/// The most a build log may take (`octet_length(log)` is checked by the table too).
pub const MAX_LOG_BYTES: usize = 2 * 1024 * 1024;

/// The `run` document that says when the live copy of the deployments was last alive.
pub const FOLLOWER: &str = "deployments";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Put {
    Added,
    Changed,
    Same,
}

/// Adds or updates one row. An unchanged row is not written, and a log already kept is never
/// replaced by "no log". A row that was gone is back.
pub async fn put(
    client: &Client,
    kind: &str,
    id: &str,
    parent: &str,
    data: &Value,
    log: Option<&str>,
) -> Result<Put, Error> {
    let row = client
        .query_opt(
            "INSERT INTO engine.admin_copy AS c (kind, id, parent, data, log)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (kind, id) DO UPDATE
                SET parent = EXCLUDED.parent, data = EXCLUDED.data,
                    log = COALESCE(EXCLUDED.log, c.log), copied_at = now(), gone_at = NULL
              WHERE c.gone_at IS NOT NULL OR c.parent <> EXCLUDED.parent
                 OR c.data <> EXCLUDED.data
                 OR (EXCLUDED.log IS NOT NULL AND c.log IS DISTINCT FROM EXCLUDED.log)
             RETURNING xmax = 0",
            &[&kind, &id, &parent, data, &log],
        )
        .await?;
    Ok(match row.map(|row| row.get(0)) {
        Some(true) => Put::Added,
        Some(false) => Put::Changed,
        None => Put::Same,
    })
}

/// Replaces one document (settings, variables, traffic, run); its age starts again even when
/// nothing changed.
pub async fn put_document(
    client: &Client,
    kind: &str,
    id: &str,
    data: &Value,
) -> Result<(), Error> {
    client
        .execute(
            "INSERT INTO engine.admin_copy (kind, id, parent, data) VALUES ($1, $2, $2, $3)
             ON CONFLICT (kind, id) DO UPDATE
                SET data = EXCLUDED.data, copied_at = now(), gone_at = NULL",
            &[&kind, &id, data],
        )
        .await?;
    Ok(())
}

/// One document and its age in seconds.
pub async fn document(
    client: &Client,
    kind: &str,
    id: &str,
) -> Result<Option<(Value, f64)>, Error> {
    let row = client
        .query_opt(
            "SELECT data, EXTRACT(EPOCH FROM now() - copied_at)::float8
             FROM engine.admin_copy WHERE kind = $1 AND id = $2",
            &[&kind, &id],
        )
        .await?;
    Ok(row.map(|row| (row.get(0), row.get(1))))
}

/// How many deployments of an application are kept, and `take` of them, newest first, each with
/// whether Coolify stopped returning it.
pub async fn history(
    client: &Client,
    application: &str,
    skip: i64,
    take: i64,
) -> Result<(i64, Vec<(Value, bool)>), Error> {
    let count = "SELECT count(*) FROM engine.admin_copy WHERE kind = 'deployment' AND parent = $1";
    let count = client.query_one(count, &[&application]).await?.get(0);
    let rows = client
        .query(
            "SELECT data, gone_at IS NOT NULL FROM engine.admin_copy
             WHERE kind = 'deployment' AND parent = $1
             ORDER BY data ->> 'created_at' DESC, id DESC OFFSET $2 LIMIT $3",
            &[&application, &skip, &take],
        )
        .await?;
    Ok((count, rows.iter().map(|row| (row.get(0), row.get(1))).collect()))
}

/// Which of these deployments have a build log to show.
pub async fn with_log(client: &Client, deployments: &[String]) -> Result<Vec<String>, Error> {
    let rows = client
        .query(
            "SELECT id FROM engine.admin_copy
             WHERE kind = 'deployment' AND id = ANY($1) AND log <> ''",
            &[&deployments],
        )
        .await?;
    Ok(rows.iter().map(|row| row.get(0)).collect())
}

/// The build log of a deployment, and its status.
pub async fn log(
    client: &Client,
    application: &str,
    deployment: &str,
) -> Result<Option<(String, String)>, Error> {
    let row = client
        .query_opt(
            "SELECT log, coalesce(data ->> 'status', '') FROM engine.admin_copy
             WHERE kind = 'deployment' AND parent = $1 AND id = $2 AND log <> ''",
            &[&application, &deployment],
        )
        .await?;
    Ok(row.map(|row| (row.get(0), row.get(1))))
}

/// The application of a copied deployment that ended and has no log yet.
pub async fn without_log(client: &Client, deployment: &str) -> Result<Option<String>, Error> {
    let row = client
        .query_opt(
            "SELECT parent FROM engine.admin_copy
             WHERE kind = 'deployment' AND id = $1 AND log IS NULL
               AND data ->> 'status' IN ('finished', 'failed', 'cancelled-by-user')",
            &[&deployment],
        )
        .await?;
    Ok(row.map(|row| row.get(0)))
}

pub async fn put_log(client: &Client, deployment: &str, log: &str) -> Result<(), Error> {
    let sql = "UPDATE engine.admin_copy SET log = $2 WHERE kind = 'deployment' AND id = $1";
    client.execute(sql, &[&deployment, &log]).await?;
    Ok(())
}

/// The kind and fields of a resource Coolify no longer has.
pub async fn gone_resource(client: &Client, uuid: &str) -> Result<Option<(String, Value)>, Error> {
    let row = client
        .query_opt(
            "SELECT kind, data FROM engine.admin_copy
             WHERE kind IN ('application', 'database', 'service') AND id = $1
               AND gone_at IS NOT NULL LIMIT 1",
            &[&uuid],
        )
        .await?;
    Ok(row.map(|row| (row.get(0), row.get(1))))
}

/// Of the rows of `parent` Coolify still has: how many there are, and how many of them, apart from
/// the ones in `seen`, may still change (not `finals`, or without the log that is now on offer).
pub async fn unsettled(
    client: &Client,
    parent: &str,
    seen: &[String],
    finals: &[&str],
    logs: bool,
) -> Result<(i64, i64), Error> {
    let row = client
        .query_one(
            "SELECT count(*), count(*) FILTER (WHERE id <> ALL($2)
                    AND (coalesce(data ->> 'status', '') <> ALL($3) OR ($4 AND log IS NULL)))
             FROM engine.admin_copy
             WHERE kind = 'deployment' AND parent = $1 AND gone_at IS NULL",
            &[&parent, &seen, &finals, &logs],
        )
        .await?;
    Ok((row.get(0), row.get(1)))
}

/// Marks the rows of a kind (of one parent, or of all) that are not in `seen` as gone.
pub async fn mark_gone(
    client: &Client,
    kind: &str,
    parent: Option<&str>,
    seen: &[String],
) -> Result<u64, Error> {
    client
        .execute(
            "UPDATE engine.admin_copy SET gone_at = now()
             WHERE kind = $1 AND ($2::text IS NULL OR parent = $2) AND id <> ALL($3)
               AND gone_at IS NULL",
            &[&kind, &parent, &seen],
        )
        .await
}

/// Per kind: rows, rows Coolify no longer has, rows with a log.
pub async fn counts(client: &Client) -> Result<Vec<(String, i64, i64, i64)>, Error> {
    let rows = client
        .query(
            "SELECT kind, count(*), count(gone_at), count(*) FILTER (WHERE log <> '')
             FROM engine.admin_copy GROUP BY kind",
            &[],
        )
        .await?;
    Ok(rows.iter().map(|r| (r.get(0), r.get(1), r.get(2), r.get(3))).collect())
}
