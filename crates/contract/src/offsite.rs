// SPDX-License-Identifier: FSL-1.1-ALv2
//! Copies of backups in an S3-compatible bucket (contract 37): the one target of the server, and
//! what the operator asks about copies. The controller does the work.

use crate::secret;
use crate::store::Error;
use tokio_postgres::Client;

/// Fires when the controller has something to copy, fetch or remove.
pub const OFFSITE_CHANNEL: &str = "engine_offsite";
pub const MAX_KEEP_DAYS: i32 = 3650;
/// A copy that failed this often is reported; it is still tried again after that.
pub const REPORTED_AFTER: i32 = 3;

const SEALED_AS: &str = "backup:target";
const SECRET_KEY: &str = "backup_target.secret_key";

/// Where copies go. No `Debug`: it holds the secret key.
#[derive(Clone)]
pub struct Target {
    /// `https://host[:port]`, no slash at the end.
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    /// Empty, or a path without a slash at either end.
    pub prefix: String,
    pub access_key: String,
    pub secret_key: String,
    /// Days a copy stays in the bucket; 0: forever.
    pub keep_days: i32,
}

impl Target {
    /// Names the bucket in the record of a copy.
    pub fn place(&self) -> String {
        format!("{}/{}", self.endpoint, self.bucket)
    }

    /// The name of an object below the prefix.
    pub fn object(&self, name: &str) -> String {
        if self.prefix.is_empty() { name.to_owned() } else { format!("{}/{name}", self.prefix) }
    }
}

/// The target with its secret key, for the two daemons only: never show it.
pub async fn target(client: &Client) -> Result<Option<Target>, Error> {
    let sql = "SELECT endpoint, region, bucket, prefix, access_key, secret_key, keep_days
               FROM engine.backup_target";
    let Some(row) = client.query_opt(sql, &[]).await? else { return Ok(None) };
    Ok(Some(Target {
        endpoint: row.get(0),
        region: row.get(1),
        bucket: row.get(2),
        prefix: row.get(3),
        access_key: row.get(4),
        secret_key: secret::open(SEALED_AS, SECRET_KEY, row.get(5)).map_err(Error::Data)?,
        keep_days: row.get(6),
    }))
}

/// The target for the settings page: `secret_key` is empty. Works without the encryption key.
pub async fn shown(client: &Client) -> Result<Option<Target>, Error> {
    let sql = "SELECT endpoint, region, bucket, prefix, access_key, keep_days
               FROM engine.backup_target";
    Ok(client.query_opt(sql, &[]).await?.map(|row| Target {
        endpoint: row.get(0),
        region: row.get(1),
        bucket: row.get(2),
        prefix: row.get(3),
        access_key: row.get(4),
        secret_key: String::new(),
        keep_days: row.get(5),
    }))
}

/// Sets the target (checked by the caller) and tries the copies that are waiting or were given up
/// again; one that this bucket already has is simply good again. An error without a secret key; the API asks [`secret::has_key`] first.
pub async fn put(client: &Client, target: &Target) -> Result<(), Error> {
    if !secret::has_key() {
        return Err(Error::Data("a backup target needs ENGINE_SECRET_KEY_FILE".into()));
    }
    let sealed = secret::seal(SEALED_AS, SECRET_KEY, &target.secret_key).map_err(Error::Data)?;
    let sql = format!(
        "WITH saved AS (
             INSERT INTO engine.backup_target
                 (endpoint, region, bucket, prefix, access_key, secret_key, keep_days)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT (single) DO UPDATE
                 SET endpoint = EXCLUDED.endpoint, region = EXCLUDED.region,
                     bucket = EXCLUDED.bucket, prefix = EXCLUDED.prefix,
                     access_key = EXCLUDED.access_key, secret_key = EXCLUDED.secret_key,
                     keep_days = EXCLUDED.keep_days, updated_at = now()),
         again AS (
             UPDATE engine.backup_copies c SET attempts = 0, next_at = now(),
                 status = CASE WHEN c.place = $1 || '/' || $3 THEN 'copied' ELSE 'waiting' END,
                 error = CASE WHEN c.place = $1 || '/' || $3 THEN NULL ELSE c.error END
             FROM engine.database_backups b
             WHERE b.id = c.backup_id AND c.status IN ('waiting', 'failed')
               AND (b.removed_at IS NULL OR c.place = $1 || '/' || $3))
         SELECT pg_notify('{OFFSITE_CHANNEL}', '')"
    );
    client
        .query(
            &sql,
            &[
                &target.endpoint,
                &target.region,
                &target.bucket,
                &target.prefix,
                &target.access_key,
                &sealed,
                &target.keep_days,
            ],
        )
        .await?;
    Ok(())
}

/// Forgets the target and what was still to be copied. Nothing is removed from the bucket, and the
/// records of finished copies stay.
pub async fn remove(client: &Client) -> Result<bool, Error> {
    let sql = "WITH gone AS (DELETE FROM engine.backup_target RETURNING 1),
                    dropped AS (DELETE FROM engine.backup_copies
                                WHERE status IN ('waiting', 'failed') AND object IS NULL),
                    kept AS (UPDATE engine.backup_copies SET status = 'copied', error = NULL
                             WHERE status IN ('waiting', 'failed') AND object IS NOT NULL)
               SELECT count(*) FROM gone";
    Ok(client.query_one(sql, &[]).await?.get::<_, i64>(0) > 0)
}

/// Queues the copy of a good backup whose file is here, also one that was given up or was removed
/// from the bucket. `false`: there is nothing to copy, no target, or a copy is there already.
pub async fn request_copy(client: &Client, workload: &str, backup: i64) -> Result<bool, Error> {
    let sql = format!(
        "WITH asked AS (
             INSERT INTO engine.backup_copies AS c (backup_id)
             SELECT b.id FROM engine.database_backups b, engine.backup_target
             WHERE b.workload_id = $1 AND b.id = $2 AND b.status = 'succeeded'
               AND b.removed_at IS NULL
             ON CONFLICT (backup_id) DO UPDATE
                 SET status = 'waiting', attempts = 0, next_at = now(), error = NULL
                 WHERE c.status IN ('waiting', 'failed', 'deleted')
                    OR (c.status = 'copied' AND NOT {HERE})
             RETURNING 1)
         SELECT pg_notify('{OFFSITE_CHANNEL}', '') FROM asked"
    );
    Ok(!client.query(&sql, &[&workload, &backup]).await?.is_empty())
}

/// Whether the copy `c` is in the bucket that is configured now.
pub(crate) const HERE: &str = "EXISTS (SELECT 1 FROM engine.backup_target p
    WHERE p.endpoint || '/' || p.bucket = c.place)";

/// Whether the good backup `b` can be restored: from its file here, or from its copy.
pub(crate) fn obtainable() -> String {
    format!(
        "(b.removed_at IS NULL OR EXISTS (SELECT 1 FROM engine.backup_copies c
             WHERE c.backup_id = b.id AND c.status = 'copied' AND {HERE}))"
    )
}

async fn mark(
    client: &Client,
    set: &str,
    when: &str,
    workload: &str,
    backup: i64,
) -> Result<bool, Error> {
    let sql = format!(
        "WITH asked AS (
             UPDATE engine.backup_copies c SET {set} FROM engine.database_backups b
             WHERE b.id = c.backup_id AND b.workload_id = $1 AND b.id = $2 AND c.status = 'copied'
               AND {HERE} AND {when}
             RETURNING 1)
         SELECT pg_notify('{OFFSITE_CHANNEL}', '') FROM asked"
    );
    Ok(!client.query(&sql, &[&workload, &backup]).await?.is_empty())
}

/// Asks the controller to bring the file back from the bucket.
pub async fn request_fetch(client: &Client, workload: &str, backup: i64) -> Result<bool, Error> {
    mark(client, "fetch_at = now(), fetch_error = NULL", "true", workload, backup).await
}

/// Asks the controller to remove the copy from the bucket. `false`: there is none, or a restore
/// needs it.
pub async fn request_delete(client: &Client, workload: &str, backup: i64) -> Result<bool, Error> {
    let set = "status = 'deleting', attempts = 0, next_at = now(), error = NULL, fetch_at = NULL";
    let unused = "NOT EXISTS (SELECT 1 FROM engine.database_restores r
        WHERE r.backup_id = b.id AND r.status IN ('queued', 'running'))";
    mark(client, set, unused, workload, backup).await
}

/// The newest decided copy of every workload that still exists, when it failed.
pub(crate) fn failing_sql() -> String {
    format!(
        "SELECT * FROM (
             SELECT DISTINCT ON (b.workload_uid) c.backup_id, c.status, c.error, c.failed_at
             FROM engine.backup_copies c
             JOIN engine.database_backups b ON b.id = c.backup_id
             JOIN engine.workloads w ON w.uid = b.workload_uid
             WHERE c.status IN ('copied', 'deleting', 'deleted', 'failed')
                OR c.attempts >= {REPORTED_AFTER}
             ORDER BY b.workload_uid, c.backup_id DESC) newest
         WHERE status IN ('waiting', 'uploading', 'failed')"
    )
}

/// Workloads whose newest backup did not reach the bucket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failing {
    pub count: i64,
    /// Of the one that failed last.
    pub error: String,
}

pub async fn failing(client: &Client) -> Result<Option<Failing>, Error> {
    let sql = format!(
        "SELECT count(*) OVER (), coalesce(error, '') FROM ({}) f
         ORDER BY failed_at DESC NULLS LAST LIMIT 1",
        failing_sql()
    );
    let row = client.query_opt(&sql, &[]).await?;
    Ok(row.map(|row| Failing { count: row.get(0), error: row.get(1) }))
}

/// Copies in the bucket that is configured now, their bytes, and how many are still to be made.
pub async fn totals(client: &Client) -> Result<(i64, i64, i64), Error> {
    let sql = format!(
        "SELECT count(*) FILTER (WHERE c.status = 'copied' AND {HERE}),
                coalesce(sum(c.bytes) FILTER (WHERE c.status = 'copied' AND {HERE}), 0)::bigint,
                count(*) FILTER (WHERE c.status IN ('waiting', 'uploading'))
         FROM engine.backup_copies c"
    );
    let row = client.query_one(&sql, &[]).await?;
    Ok((row.get(0), row.get(1), row.get(2)))
}
