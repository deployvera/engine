// SPDX-License-Identifier: FSL-1.1-ALv2
//! Backups of managed databases and of workload volumes, and their restores, as a client sees them
//! (contract 21). The same tables hold both; a row's `spec` says which it is.
//! The controller does the work; its queries are in the controller crate.

use crate::WORK_CHANNEL;
use crate::cron::Cron;
use crate::model::{DatabaseEngine, Spec, Workload, valid_workload_id};
use crate::offsite;
use crate::store::Error;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tokio_postgres::{Client, Row};

pub const MAX_KEEP: i32 = 365;
/// Rows a listing returns, newest first.
pub const LISTED: i64 = 100;

/// The file of a backup: `<dir>/<workload id>-<uid>/<backup id>.<extension>`, so a later
/// database with the same id has its own directory. `None`: the id cannot be a directory name.
pub fn file(
    dir: &Path,
    workload: &str,
    uid: &str,
    engine: Option<DatabaseEngine>,
    backup: i64,
) -> Option<PathBuf> {
    let extension = match engine {
        None => "tar.gz",
        Some(DatabaseEngine::Postgres) => "dump",
        Some(DatabaseEngine::Redis | DatabaseEngine::Valkey) => "rdb",
        Some(DatabaseEngine::Mysql | DatabaseEngine::Mariadb) => "sql.gz",
        Some(DatabaseEngine::Mongodb) => "archive.gz",
    };
    let hex = uid.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-');
    (valid_workload_id(workload) && hex)
        .then(|| dir.join(format!("{workload}-{uid}/{backup}.{extension}")))
}

fn enabled() -> bool {
    true
}

fn default_keep() -> i32 {
    7
}

/// A workload whose volumes are backed up: one container, no database (a database is dumped).
pub fn backs_up_volumes(spec: &Spec) -> bool {
    spec.database.is_none() && spec.compose.is_none() && !spec.volumes.is_empty()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Schedule {
    /// Five fields, UTC.
    pub cron: String,
    /// Good backups kept; older ones are removed after a newer good one.
    #[serde(default = "default_keep")]
    pub keep: i32,
    #[serde(default = "enabled")]
    pub enabled: bool,
}

impl Schedule {
    pub fn check(&self) -> Result<(), String> {
        if !(1..=MAX_KEEP).contains(&self.keep) {
            return Err(format!("keep must be 1 to {MAX_KEEP}"));
        }
        Cron::parse(&self.cron).map(|_| ())
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Backup {
    pub id: i64,
    /// `schedule`, `manual`, `upload` (a dump an operator brought) or `safety` (made by the engine
    /// just before an in-place restore).
    pub trigger: String,
    /// `queued`, `running`, `succeeded` or `failed`.
    pub status: String,
    /// `spec.database.engine`, or `volumes`.
    pub engine: String,
    pub version: String,
    pub requested_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub seconds: Option<f64>,
    pub bytes: Option<i64>,
    pub sha256: Option<String>,
    /// Tables (Postgres, MySQL, MariaDB), collections and views (MongoDB) or keys (Redis, Valkey)
    /// in the file; files (and hard links) of a volume backup.
    pub items: Option<i64>,
    /// What the backup does not hold, if anything.
    pub note: Option<String>,
    pub error: Option<String>,
    /// Retention removed the file; it cannot be restored any more.
    pub removed_at: Option<String>,
    /// Of an earlier, deleted database with the same id.
    pub earlier_workload: bool,
    /// Its copy in the bucket; absent when none was ever asked for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub copy: Option<RemoteCopy>,
}

impl Backup {
    /// Good, and its file is here or can be fetched.
    pub fn obtainable(&self) -> bool {
        self.status == "succeeded"
            && (self.removed_at.is_none() || self.copy.as_ref().is_some_and(RemoteCopy::usable))
    }
}

/// The copy of a backup outside this server (`crate::offsite`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteCopy {
    /// `waiting`, `uploading`, `copied`, `failed`, `deleting` or `deleted`.
    pub status: String,
    /// Tries that failed.
    pub attempts: i32,
    pub error: Option<String>,
    pub copied_at: Option<String>,
    /// It is in the bucket that is configured now.
    pub here: bool,
    /// Its file is being brought back.
    pub fetching: bool,
    pub fetch_error: Option<String>,
}

impl RemoteCopy {
    pub fn usable(&self) -> bool {
        self.status == "copied" && self.here
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Restore {
    pub id: i64,
    pub backup: i64,
    /// The workload the backup was taken from.
    pub source: String,
    /// The new database, or the workload whose empty volumes were filled.
    pub target: String,
    pub status: String,
    pub requested_at: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub seconds: Option<f64>,
    /// Tables or keys counted in the new database afterwards.
    pub items: Option<i64>,
    pub error: Option<String>,
}

/// An enabled schedule that does not do its job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Problem {
    pub workload: String,
    /// `failed`: the last backup failed. `stale`: the last good one is older than two intervals.
    /// `detached`: an interrupted restore left the database off its networks.
    pub kind: &'static str,
    pub error: Option<String>,
    pub last_good_at: Option<String>,
}

fn utc(column: &str) -> String {
    format!("to_char({column} AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')")
}

/// The columns both tables share, of the table alias `t`.
fn times() -> String {
    format!(
        "{} AS requested_at, {} AS started_at, {} AS finished_at,
         extract(epoch FROM t.finished_at - t.started_at)::float8 AS seconds",
        utc("t.requested_at"),
        utc("t.started_at"),
        utc("t.finished_at")
    )
}

fn backup_columns() -> String {
    format!(
        "t.id, t.trigger, t.status,
         coalesce(t.spec->'database'->>'engine', 'volumes') AS engine,
         coalesce(t.spec->'database'->>'version', '') AS version, {}, t.bytes, t.sha256, t.items, t.note,
         t.error, {} AS removed_at,
         NOT EXISTS (SELECT 1 FROM engine.workloads w WHERE w.uid = t.workload_uid)
             AND EXISTS (SELECT 1 FROM engine.workloads w WHERE w.id = t.workload_id)
             AS earlier_workload,
         (SELECT jsonb_build_object('status', c.status, 'attempts', c.attempts, 'error', c.error,
                     'copied_at', {}, 'here', {}, 'fetching', c.fetch_at IS NOT NULL,
                     'fetch_error', c.fetch_error)
          FROM engine.backup_copies c WHERE c.backup_id = t.id) AS copy",
        times(),
        utc("t.removed_at"),
        utc("c.copied_at"),
        offsite::HERE
    )
}

fn to_backup(row: &Row) -> Backup {
    Backup {
        id: row.get("id"),
        trigger: row.get("trigger"),
        status: row.get("status"),
        engine: row.get("engine"),
        version: row.get("version"),
        requested_at: row.get("requested_at"),
        started_at: row.get("started_at"),
        finished_at: row.get("finished_at"),
        seconds: row.get("seconds"),
        bytes: row.get("bytes"),
        sha256: row.get("sha256"),
        items: row.get("items"),
        note: row.get("note"),
        error: row.get("error"),
        removed_at: row.get("removed_at"),
        earlier_workload: row.get("earlier_workload"),
        copy: row
            .get::<_, Option<serde_json::Value>>("copy")
            .and_then(|copy| serde_json::from_value(copy).ok()),
    }
}

fn restore_columns() -> String {
    format!(
        "t.id, t.backup_id, b.workload_id AS source, t.target_id, t.status, {}, t.items, t.error",
        times()
    )
}

fn to_restore(row: &Row) -> Restore {
    Restore {
        id: row.get("id"),
        backup: row.get("backup_id"),
        source: row.get("source"),
        target: row.get("target_id"),
        status: row.get("status"),
        requested_at: row.get("requested_at"),
        started_at: row.get("started_at"),
        finished_at: row.get("finished_at"),
        seconds: row.get("seconds"),
        items: row.get("items"),
        error: row.get("error"),
    }
}

pub async fn schedule(client: &Client, workload_id: &str) -> Result<Option<Schedule>, Error> {
    let sql = "SELECT cron, keep, enabled FROM engine.backup_schedules WHERE workload_id = $1";
    let row = client.query_opt(sql, &[&workload_id]).await?;
    Ok(row.map(|row| Schedule { cron: row.get(0), keep: row.get(1), enabled: row.get(2) }))
}

/// Creates or replaces the schedule (checked by the caller). Saving the same times again does not
/// restart the clock [`problems`] measures with.
pub async fn put_schedule(
    client: &Client,
    workload_id: &str,
    schedule: &Schedule,
) -> Result<(), Error> {
    let sql = format!(
        "WITH changed AS (
             INSERT INTO engine.backup_schedules AS s (workload_id, cron, keep, enabled)
             VALUES ($1, $2, $3, $4)
             ON CONFLICT (workload_id) DO UPDATE
                 SET cron = EXCLUDED.cron, keep = EXCLUDED.keep, enabled = EXCLUDED.enabled,
                     changed_at = CASE WHEN (s.cron, s.enabled) = (EXCLUDED.cron, EXCLUDED.enabled)
                                       THEN s.changed_at ELSE now() END
             RETURNING 1)
         SELECT pg_notify('{WORK_CHANNEL}', '') FROM changed"
    );
    client.query(&sql, &[&workload_id, &schedule.cron, &schedule.keep, &schedule.enabled]).await?;
    Ok(())
}

/// No backup is removed. `false`: there was no schedule.
pub async fn delete_schedule(client: &Client, workload_id: &str) -> Result<bool, Error> {
    let sql = "DELETE FROM engine.backup_schedules WHERE workload_id = $1";
    Ok(client.execute(sql, &[&workload_id]).await? > 0)
}

/// Newest first, those of a deleted database with this id included.
pub async fn backups(client: &Client, workload_id: &str) -> Result<Vec<Backup>, Error> {
    let sql = format!(
        "SELECT {} FROM engine.database_backups t WHERE t.workload_id = $1
         ORDER BY t.id DESC LIMIT {LISTED}",
        backup_columns()
    );
    Ok(client.query(&sql, &[&workload_id]).await?.iter().map(to_backup).collect())
}

/// Restores from a backup of this database, and the one that filled it.
pub async fn restores(client: &Client, workload_id: &str) -> Result<Vec<Restore>, Error> {
    let sql = format!(
        "SELECT {} FROM engine.database_restores t
         JOIN engine.database_backups b ON b.id = t.backup_id
         WHERE b.workload_id = $1 OR t.target_id = $1 ORDER BY t.id DESC LIMIT {LISTED}",
        restore_columns()
    );
    Ok(client.query(&sql, &[&workload_id]).await?.iter().map(to_restore).collect())
}

/// One backup of `workload_id` and the spec its database had.
pub async fn backup(
    client: &Client,
    workload_id: &str,
    id: i64,
) -> Result<Option<(Backup, Spec)>, Error> {
    let sql = format!(
        "SELECT {}, t.spec FROM engine.database_backups t WHERE t.workload_id = $1 AND t.id = $2",
        backup_columns()
    );
    let Some(row) = client.query_opt(&sql, &[&workload_id, &id]).await? else { return Ok(None) };
    let spec = serde_json::from_value(row.get("spec")).map_err(|e| Error::Data(e.to_string()))?;
    Ok(Some((to_backup(&row), spec)))
}

/// Queues a backup now. `None`: no such workload with a database or volumes. A unique violation: one is queued or running.
pub async fn request_backup(client: &Client, workload_id: &str) -> Result<Option<Backup>, Error> {
    let sql = format!(
        "WITH t AS (
             INSERT INTO engine.database_backups (workload_id, workload_uid, spec, trigger, status)
             SELECT id, uid, spec, 'manual', 'queued' FROM engine.workloads
             WHERE id = $1 AND (jsonb_typeof(spec->'database') = 'object'
                 OR (spec->'volumes'->0 IS NOT NULL AND spec->'compose' IS NULL))
             RETURNING *)
         SELECT {}, pg_notify('{WORK_CHANNEL}', '') FROM t",
        backup_columns()
    );
    Ok(client.query_opt(&sql, &[&workload_id]).await?.as_ref().map(to_backup))
}

/// Queues the restore of a good backup into `target`: a database made for it, or a stopped
/// workload with empty volumes. A unique violation: `target` was filled (or tried) before. `None`: the backup
/// is not good (any more).
pub async fn request_restore(
    client: &Client,
    backup: i64,
    target: &Workload,
) -> Result<Option<Restore>, Error> {
    let sql = format!(
        "WITH t AS (
             INSERT INTO engine.database_restores (backup_id, target_id, target_uid, status)
             SELECT id, $2, $3::text::uuid, 'queued' FROM engine.database_backups b
             WHERE id = $1 AND status = 'succeeded' AND {}
             RETURNING *)
         SELECT {}, pg_notify('{WORK_CHANNEL}', '')
         FROM t JOIN engine.database_backups b ON b.id = t.backup_id",
        offsite::obtainable(),
        restore_columns()
    );
    let row = client.query_opt(&sql, &[&backup, &target.id, &target.uid]).await?;
    Ok(row.as_ref().map(to_restore))
}

/// The restore that filled (or was to fill) this very database.
pub async fn restore_into(client: &Client, target: &Workload) -> Result<Option<Restore>, Error> {
    let sql = format!(
        "SELECT {} FROM engine.database_restores t
         JOIN engine.database_backups b ON b.id = t.backup_id
         WHERE t.target_uid = $1::text::uuid AND NOT t.in_place",
        restore_columns()
    );
    Ok(client.query_opt(&sql, &[&target.uid]).await?.as_ref().map(to_restore))
}

/// Queues the restore of a good backup of this database into itself. A unique violation: one is
/// queued or running. `None`: the backup is not good, or is not of this very database.
pub async fn request_restore_in_place(
    client: &Client,
    backup: i64,
    target: &Workload,
) -> Result<Option<Restore>, Error> {
    let sql = format!(
        "WITH t AS (
             INSERT INTO engine.database_restores (backup_id, target_id, target_uid, status, in_place)
             SELECT id, $2, $3::text::uuid, 'queued', true FROM engine.database_backups b
             WHERE id = $1 AND workload_uid = $3::text::uuid AND status = 'succeeded' AND {}
             RETURNING *)
         SELECT {}, pg_notify('{WORK_CHANNEL}', '')
         FROM t JOIN engine.database_backups b ON b.id = t.backup_id",
        offsite::obtainable(),
        restore_columns()
    );
    let row = client.query_opt(&sql, &[&backup, &target.id, &target.uid]).await?;
    Ok(row.as_ref().map(to_restore))
}

/// The id of the next backup row, for a file that is named before its row is written.
pub async fn next_id(client: &Client) -> Result<i64, Error> {
    let sql = "SELECT nextval(pg_get_serial_sequence('engine.database_backups', 'id'))";
    Ok(client.query_one(sql, &[]).await?.get(0))
}

/// Records an uploaded dump as a backup of `workload`. It is never counted as one of the
/// database's own backups: retention keeps it until it is deleted by hand. `false`: the workload
/// is gone (or another one has its id), nothing was recorded.
pub async fn record_upload(
    client: &Client,
    id: i64,
    workload: &Workload,
    bytes: i64,
    sha256: &str,
) -> Result<bool, Error> {
    let rows = client
        .execute(
            "INSERT INTO engine.database_backups (id, workload_id, workload_uid, spec, trigger,
                 status, started_at, finished_at, bytes, sha256, items)
             SELECT $1, id, uid, spec, 'upload', 'succeeded', now(), now(), $3, $4, 0
             FROM engine.workloads WHERE id = $2 AND uid = $5::text::uuid",
            &[&id, &workload.id, &bytes, &sha256, &workload.uid],
        )
        .await?;
    Ok(rows == 1)
}

/// Where the file of a backup is, from its record.
pub async fn file_of(
    client: &Client,
    dir: &Path,
    workload_id: &str,
    id: i64,
) -> Result<Option<(Backup, PathBuf)>, Error> {
    let Some((found, spec)) = backup(client, workload_id, id).await? else { return Ok(None) };
    let sql = "SELECT workload_uid::text FROM engine.database_backups WHERE id = $1";
    let uid: String = client.query_one(sql, &[&id]).await?.get(0);
    let engine = spec.database.map(|database| database.engine);
    Ok(file(dir, workload_id, &uid, engine, id).map(|path| (found, path)))
}

/// Marks a good backup's file as removed, unless a restore is using it or it is the only good one
/// and `even_the_last` is not set. `false`: refused (or there is no such backup). The caller then
/// removes the file.
pub async fn mark_removed(
    client: &Client,
    workload_id: &str,
    id: i64,
    even_the_last: bool,
) -> Result<bool, Error> {
    // A copy that was still to be made has nothing to read any more; an older one elsewhere stays.
    let sql = "WITH gone AS (
         UPDATE engine.database_backups b SET removed_at = now()
         WHERE b.workload_id = $1 AND b.id = $2 AND b.status = 'succeeded' AND b.removed_at IS NULL
           AND NOT EXISTS (SELECT 1 FROM engine.database_restores r
                           WHERE r.backup_id = b.id AND r.status IN ('queued', 'running'))
           AND ($3 OR b.trigger = 'upload' OR b.trigger <> 'safety' AND EXISTS (
               SELECT 1 FROM engine.database_backups o
               WHERE o.workload_uid = b.workload_uid AND o.id <> b.id AND o.status = 'succeeded'
                 AND o.removed_at IS NULL AND o.trigger <> 'upload'))
         RETURNING b.id),
         dropped AS (DELETE FROM engine.backup_copies c USING gone
                     WHERE c.backup_id = gone.id AND c.status IN ('waiting', 'failed')
                       AND c.object IS NULL),
         kept AS (UPDATE engine.backup_copies c SET status = 'copied', error = NULL FROM gone
                  WHERE c.backup_id = gone.id AND c.status IN ('waiting', 'failed')
                    AND c.object IS NOT NULL)
         SELECT id FROM gone";
    Ok(!client.query(sql, &[&workload_id, &id, &even_the_last]).await?.is_empty())
}

/// Takes [`mark_removed`] back when the file could not be removed.
pub async fn unmark_removed(client: &Client, id: i64) -> Result<(), Error> {
    let sql = "UPDATE engine.database_backups SET removed_at = NULL WHERE id = $1";
    client.execute(sql, &[&id]).await?;
    Ok(())
}

/// Databases cut off by an interrupted restore, then enabled schedules of running workloads whose
/// last backup failed, or whose last good one is older than two intervals.
pub async fn problems(client: &Client) -> Result<Vec<Problem>, Error> {
    let sql = format!(
        "SELECT w.id, s.cron, extract(epoch FROM now())::bigint / 60 AS now,
                extract(epoch FROM s.changed_at)::bigint / 60 AS changed,
                last.status, last.error,
                extract(epoch FROM good.requested_at)::bigint / 60 AS good,
                {} AS good_at
         FROM engine.backup_schedules s
         JOIN engine.workloads w ON w.id = s.workload_id
         LEFT JOIN LATERAL (
             SELECT status, error FROM engine.database_backups
             WHERE workload_uid = w.uid AND status IN ('succeeded', 'failed')
               AND trigger IN ('schedule', 'manual')
             ORDER BY id DESC LIMIT 1) last ON true
         LEFT JOIN LATERAL (
             SELECT requested_at, finished_at FROM engine.database_backups
             WHERE workload_uid = w.uid AND status = 'succeeded' AND trigger IN ('schedule', 'manual')
             ORDER BY id DESC LIMIT 1) good ON true
         WHERE s.enabled AND w.replicas > 0 ORDER BY w.id",
        utc("good.finished_at")
    );
    // First: a database an interrupted restore left cut off.
    let stranded = "SELECT target_id, error FROM engine.database_restores
         WHERE in_place AND status = 'running' AND error IS NOT NULL ORDER BY target_id";
    let detached = client.query(stranded, &[]).await?;
    let detached = detached.iter().map(|row| Problem {
        workload: row.get(0),
        kind: "detached",
        error: row.get(1),
        last_good_at: None,
    });
    let rows = client.query(&sql, &[]).await?;
    let late = rows.iter().filter_map(|row| {
        let error: Option<String> = row.get("error");
        let failed = row.get::<_, Option<&str>>("status") == Some("failed");
        let stale = is_stale(row.get("cron"), row.get("now"), row.get("changed"), row.get("good"));
        (failed || stale).then(|| Problem {
            workload: row.get("id"),
            kind: if failed { "failed" } else { "stale" },
            error,
            last_good_at: row.get("good_at"),
        })
    });
    Ok(detached.chain(late).collect())
}

/// Two ticks passed without a good backup. Everything in Unix time / 60; `since` is when the
/// schedule was set.
fn is_stale(cron: &str, now: i64, since: i64, last_good: Option<i64>) -> bool {
    let ticks = Cron::parse(cron).map(|cron| cron.ticks_before(now, 2)).unwrap_or_default();
    // shortcut: a schedule rarer than the look-back never counts as stale, raise it if one exists
    let Some(oldest) = ticks.get(1) else { return false };
    since < *oldest && last_good.is_none_or(|good| good < *oldest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_schedule_needs_a_valid_cron_and_keeps_at_least_one() {
        let with = |cron: &str, keep| Schedule { cron: cron.into(), keep, enabled: true }.check();
        assert!(with("0 3 * * *", 1).is_ok());
        assert!(with("0 3 * * *", 0).is_err() && with("0 3 * * *", MAX_KEEP + 1).is_err());
        assert!(with("@daily", 7).is_err());
    }

    #[test]
    fn two_missed_ticks_are_stale_and_one_is_not() {
        let daily = "0 0 * * *";
        let (day, now) = (1440, 1440 * 100 + 5);
        let midnight = 1440 * 100;
        assert!(!is_stale(daily, now, 0, Some(midnight)));
        assert!(!is_stale(daily, now, 0, Some(midnight - day)), "today's may still run");
        assert!(is_stale(daily, now, 0, Some(midnight - 2 * day)));
        assert!(is_stale(daily, now, 0, None));
        assert!(!is_stale(daily, now, midnight - day, None), "the schedule is new");
    }
}
