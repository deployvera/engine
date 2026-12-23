// SPDX-License-Identifier: FSL-1.1-ALv2
//! Backups of managed databases and restores into new ones (docs/databases.md); the volumes of
//! ordinary workloads are in [`volumes`], under the same records.
//!
//! A backup is dumped by the database's own client inside its container, streamed to a `.partial`
//! file, read back in full by the server's own tools, then synced, renamed and recorded. A restore
//! only ever writes into the database that was created for it. File names are made from the ids in
//! the record, so nothing a client sends becomes a path.

mod volumes;

use crate::runtime::{Exec, Instance, NETWORK, Runtime};
use crate::sleep::start_and_check;
use crate::swap::Probe;
use crate::work::{Ctx, text};
use crate::{disk, facts, link, offsite, stateful};
use contract::backups;
use contract::cron::Cron;
use contract::model::{Database, DatabaseEngine, Spec, Volume, Workload};
use contract::store;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::future::Future;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio_postgres::Client;

/// Backups and restores at the same time on this node; the rest stay queued.
pub const MAX_RUNNING: i64 = 2;
/// shortcut: one limit for every size, make it a setting when a database needs longer
const TIMEOUT: Duration = Duration::from_secs(6 * 3600);
const QUERY_TIMEOUT: Duration = Duration::from_secs(60);
/// How often the free disk space is looked at while a file grows.
const DISK_CHECK: Duration = Duration::from_secs(5);
/// Failed backups and removed files stay listed up to this many rows per database.
const ROWS_KEPT: i64 = 100;
/// Printed after a dump that exited 0. Without it at the end of the file bytes are missing, which
/// `pg_restore` does not notice when only the tail is gone.
const END: &[u8] = b"engine-dump-complete";

const NO_DIRECTORY: &str =
    "database backups are off: ENGINE_DATABASE_BACKUP_DIR is not set for the controller";

/// A job that was just marked `running`.
#[derive(Debug)]
pub enum Job {
    Backup(Backup),
    Restore(Restore),
}

#[derive(Debug)]
pub struct Backup {
    id: i64,
    source: Source,
}

#[derive(Debug)]
pub struct Restore {
    id: i64,
    target: String,
    target_uid: String,
    backup: i64,
    source: Source,
    bytes: i64,
    sha256: String,
    items: i64,
    /// Into the database the backup is of: a safety backup first, then its contents are replaced.
    in_place: bool,
    /// The backup is an uploaded file, which may name roles this server never had.
    uploaded: bool,
}

/// The workload a backup belongs to: a database, or else its volumes.
#[derive(Debug)]
struct Source {
    workload: String,
    uid: String,
    database: Option<Database>,
    volumes: Vec<Volume>,
}

impl Job {
    /// The workload nothing else may touch meanwhile. A backup blocks no deploy.
    pub fn blocks(&self) -> String {
        match self {
            Job::Backup(_) => String::new(),
            Job::Restore(restore) => restore.target.clone(),
        }
    }
}

#[derive(Debug, Default)]
pub struct Pass {
    pub jobs: Vec<Job>,
    /// When to look again; `None` while no schedule is enabled.
    pub next_minute: Option<Duration>,
}

/// Claims the tick of `minute` (Unix time / 60) and queues its backup. `false` when the tick was
/// claimed already, the schedule is off, the database is stopped, or a backup of it is still open
/// (that tick is dropped).
pub async fn claim_tick(client: &Client, workload: &str, minute: i64) -> Result<bool, String> {
    let queued = client
        .execute(
            "WITH due AS (
                 UPDATE engine.backup_schedules s SET last_tick = $2
                 FROM engine.workloads w
                 WHERE s.workload_id = $1 AND s.enabled
                   AND (s.last_tick IS NULL OR s.last_tick < $2)
                   AND w.id = s.workload_id AND w.replicas > 0
                 RETURNING w.id, w.uid, w.spec
             )
             INSERT INTO engine.database_backups (workload_id, workload_uid, spec, trigger, status)
             SELECT id, uid, spec, 'schedule', 'queued' FROM due
             ON CONFLICT (workload_uid) WHERE status IN ('queued', 'running') DO NOTHING",
            &[&workload, &minute],
        )
        .await
        .map_err(text)?;
    Ok(queued > 0)
}

fn source(row: &tokio_postgres::Row) -> Result<Source, String> {
    let spec: Spec = serde_json::from_value(row.get("spec")).map_err(text)?;
    Ok(Source {
        workload: row.get("workload_id"),
        uid: row.get("uid"),
        database: spec.database,
        volumes: spec.volumes,
    })
}

/// Free places on this node, as SQL.
const ROOM: &str = "(SELECT greatest($1
         - (SELECT count(*) FROM engine.database_backups WHERE status = 'running')
         - (SELECT count(*) FROM engine.database_restores WHERE status = 'running'), 0))";

/// Marks as many queued backups and restores `running` as the node has room for. A restore waits
/// until its new database is live (volumes are filled into a stopped workload) and nothing else
/// (`busy`) works on the target.
pub async fn start_queued(client: &Client, busy: &HashSet<String>) -> Result<Vec<Job>, String> {
    client
        .execute(
            "UPDATE engine.database_restores r SET status = 'failed', finished_at = now(),
                 error = CASE WHEN w.id IS NULL THEN 'the new database was deleted'
                              ELSE 'the new database did not start: ' || coalesce(last.error, '')
                         END
             FROM engine.database_restores q
             LEFT JOIN engine.workloads w ON w.uid = q.target_uid
             LEFT JOIN LATERAL (SELECT status, error FROM engine.releases
                                WHERE workload_id = w.id ORDER BY id DESC LIMIT 1) last ON true
             WHERE q.id = r.id AND r.status = 'queued'
               AND (w.id IS NULL
                    OR (jsonb_typeof(w.spec->'database') = 'object'
                        AND w.current_release IS NULL AND last.status IN ('failed', 'cancelled')))",
            &[],
        )
        .await
        .map_err(text)?;
    let busy: Vec<&str> = busy.iter().map(String::as_str).collect();
    let sql = format!(
        "UPDATE engine.database_restores r SET status = 'running', started_at = now()
         FROM engine.database_backups b
         WHERE b.id = r.backup_id AND r.id IN (
             SELECT q.id FROM engine.database_restores q
             JOIN engine.workloads w ON w.uid = q.target_uid
             WHERE q.status = 'queued' AND w.id <> ALL ($2)
               AND (NOT coalesce(jsonb_typeof(w.spec->'database') = 'object', false)
                    OR (w.current_release IS NOT NULL AND w.replicas > 0))
             ORDER BY q.id LIMIT {ROOM} FOR UPDATE OF q SKIP LOCKED)
         RETURNING r.id, r.target_id, r.target_uid::text AS target_uid, b.id AS backup, b.workload_id, b.workload_uid::text AS uid,
                   b.spec, b.bytes, b.sha256, b.items, r.in_place,
                   b.trigger"
    );
    let mut jobs = Vec::new();
    for row in client.query(&sql, &[&MAX_RUNNING, &busy]).await.map_err(text)? {
        jobs.push(Job::Restore(Restore {
            id: row.get("id"),
            target: row.get("target_id"),
            target_uid: row.get("target_uid"),
            backup: row.get("backup"),
            source: source(&row)?,
            bytes: row.get("bytes"),
            sha256: row.get("sha256"),
            items: row.get("items"),
            in_place: row.get("in_place"),
            uploaded: row.get::<_, &str>("trigger") == "upload",
        }));
    }
    let sql = format!(
        "UPDATE engine.database_backups SET status = 'running', started_at = now()
         WHERE id IN (SELECT id FROM engine.database_backups WHERE status = 'queued'
                      AND workload_uid NOT IN (SELECT target_uid FROM engine.database_restores
                                               WHERE status = 'running' AND in_place)
                      ORDER BY id LIMIT {ROOM} FOR UPDATE SKIP LOCKED)
         RETURNING id, workload_id, workload_uid::text AS uid, spec"
    );
    for row in client.query(&sql, &[&MAX_RUNNING]).await.map_err(text)? {
        jobs.push(Job::Backup(Backup { id: row.get("id"), source: source(&row)? }));
    }
    Ok(jobs)
}

pub async fn pass(client: &Client, busy: &HashSet<String>) -> Result<Pass, String> {
    // The database's clock and calendar, in UTC.
    let rows = client
        .query(
            "SELECT s.workload_id, s.cron, n.tick, extract(second FROM n.utc)::float8
             FROM engine.backup_schedules s,
                  (SELECT now() AT TIME ZONE 'UTC' AS utc,
                          floor(extract(epoch FROM now()) / 60)::bigint AS tick) n
             WHERE s.enabled",
            &[],
        )
        .await
        .map_err(text)?;
    let mut next_minute = None;
    for row in &rows {
        next_minute = Some(Duration::from_secs_f64((60.5 - row.get::<_, f64>(3)).max(0.5)));
        let minute: i64 = row.get(2);
        if Cron::parse(row.get(1)).is_ok_and(|cron| cron.is_tick(minute)) {
            claim_tick(client, row.get(0), minute).await?;
        }
    }
    Ok(Pass { jobs: start_queued(client, busy).await?, next_minute })
}

pub async fn run<R: Runtime>(ctx: &Ctx<'_, R>, job: Job) {
    let (what, recorded) = match job {
        Job::Backup(backup) => {
            let what = format!("backup {} of {}", backup.id, backup.source.workload);
            let outcome = back_up(ctx, &backup).await;
            (what, finish_backup(ctx, &backup, outcome).await)
        }
        Job::Restore(restore) => {
            let what = format!("restore {} into {}", restore.id, restore.target);
            let outcome = async {
                let policy = &ctx.config.policy;
                offsite::ensure_file(ctx.client, policy, restore.backup, restore.id).await?;
                fill(ctx, &restore).await
            }
            .await;
            (what, finish_restore(ctx.client, &restore, outcome).await)
        }
    };
    if let Err(error) = recorded {
        eprintln!("cannot record {what}: {error}");
    }
}

/// What a finished file is recorded with.
struct Good {
    bytes: u64,
    sha256: String,
    items: i64,
    note: Option<String>,
}

async fn finish_backup<R: Runtime>(
    ctx: &Ctx<'_, R>,
    backup: &Backup,
    outcome: Result<Good, String>,
) -> Result<(), String> {
    match outcome {
        Ok(good) => {
            let bytes = i64::try_from(good.bytes).map_err(text)?;
            ctx.client
                .execute(
                    // With a backup target its copy is queued in the same statement, so no good
                    // backup is forgotten.
                    "WITH good AS (
                         UPDATE engine.database_backups SET status = 'succeeded',
                             finished_at = now(), bytes = $2, sha256 = $3, items = $4, note = $5
                         WHERE id = $1 RETURNING id),
                     queued AS (
                         INSERT INTO engine.backup_copies (backup_id)
                         SELECT good.id FROM good, engine.backup_target
                         ON CONFLICT DO NOTHING RETURNING 1)
                     SELECT pg_notify($6, '') FROM queued",
                    &[
                        &backup.id,
                        &bytes,
                        &good.sha256,
                        &good.items,
                        &good.note,
                        &contract::offsite::OFFSITE_CHANNEL,
                    ],
                )
                .await
                .map_err(text)?;
            retain(ctx, &backup.source).await?;
        }
        Err(reason) => {
            eprintln!("backup {} of {} failed: {reason}", backup.id, backup.source.workload);
            ctx.client
                .execute(
                    "UPDATE engine.database_backups SET status = 'failed', finished_at = now(),
                         error = $2 WHERE id = $1",
                    &[&backup.id, &reason],
                )
                .await
                .map_err(text)?;
        }
    }
    // Rows without a file and without a copy only; a good backup's row is never deleted.
    ctx.client
        .execute(
            "DELETE FROM engine.database_backups b
             WHERE workload_uid = $1::text::uuid AND (status = 'failed' OR removed_at IS NOT NULL)
               AND id NOT IN (SELECT id FROM engine.database_backups
                              WHERE workload_uid = $1::text::uuid ORDER BY id DESC LIMIT $2)
               AND NOT EXISTS (SELECT 1 FROM engine.database_restores WHERE backup_id = b.id)
               AND NOT EXISTS (SELECT 1 FROM engine.backup_copies
                               WHERE backup_id = b.id
                                 AND (object IS NOT NULL OR status NOT IN ('failed', 'deleted')))",
            &[&backup.source.uid, &ROWS_KEPT],
        )
        .await
        .map_err(text)?;
    Ok(())
}

async fn finish_restore(
    client: &Client,
    restore: &Restore,
    outcome: Result<i64, String>,
) -> Result<(), String> {
    let (status, items, error) = match outcome {
        Ok(items) => ("succeeded", Some(items), None),
        Err(reason) => ("failed", None, Some(reason)),
    };
    if let Some(reason) = &error {
        eprintln!("restore {} into {} failed: {reason}", restore.id, restore.target);
    }
    client
        .execute(
            "UPDATE engine.database_restores SET status = $2, items = $3, error = $4,
                 finished_at = now() WHERE id = $1",
            &[&restore.id, &status, &items, &error],
        )
        .await
        .map_err(text)?;
    Ok(())
}

// --- files --------------------------------------------------------------------------------------

impl Source {
    fn file(&self, dir: &Path, backup: i64) -> Result<PathBuf, String> {
        let engine = self.database.as_ref().map(|database| database.engine);
        backups::file(dir, &self.workload, &self.uid, engine, backup)
            .ok_or_else(|| "the workload id cannot be a directory name".into())
    }
}

fn partial(file: &Path) -> PathBuf {
    file.with_extension("partial")
}

fn at(path: &Path) -> impl Fn(io::Error) -> String + '_ {
    move |error| format!("{}: {error}", path.display())
}

/// Runs file work off the controller's only thread.
pub(crate) async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    tokio::task::spawn_blocking(work).await.map_err(text)?
}

pub(crate) fn create(file: &Path) -> Result<std::fs::File, String> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let folder = file.parent().ok_or("no directory")?;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(folder).map_err(at(folder))?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true).mode(0o600).open(file).map_err(at(file))
}

/// Takes [`END`] off the file and returns the size without it.
fn strip_end(path: &Path) -> Result<u64, String> {
    let mut file =
        std::fs::OpenOptions::new().read(true).write(true).open(path).map_err(at(path))?;
    let size = file.metadata().map_err(at(path))?.len();
    let mut tail = [0; END.len()];
    let start = size.checked_sub(END.len() as u64).ok_or("the dump is incomplete")?;
    file.seek(SeekFrom::Start(start)).map_err(at(path))?;
    file.read_exact(&mut tail).map_err(at(path))?;
    if tail != *END {
        return Err("the dump is incomplete".into());
    }
    file.set_len(start).map_err(at(path))?;
    Ok(start)
}

fn hash(path: &Path) -> Result<(u64, String), String> {
    let mut file = std::fs::File::open(path).map_err(at(path))?;
    let (mut digest, mut buffer, mut size) = (Sha256::new(), vec![0; 1 << 20], 0);
    loop {
        let read = file.read(&mut buffer).map_err(at(path))?;
        if read == 0 {
            break;
        }
        digest.update(&buffer[..read]);
        size += read as u64;
    }
    Ok((size, digest.finalize().iter().map(|byte| format!("{byte:02x}")).collect()))
}

/// Cuts the file to `bytes`, makes it durable under its final name and returns its hash.
fn seal(partial: &Path, file: &Path, bytes: u64) -> Result<String, String> {
    let open = std::fs::OpenOptions::new().write(true).open(partial).map_err(at(partial))?;
    open.set_len(bytes).map_err(at(partial))?;
    let (_, sha256) = hash(partial)?;
    open.sync_all().map_err(at(partial))?;
    std::fs::rename(partial, file).map_err(at(file))?;
    let folder = file.parent().ok_or("no directory")?;
    std::fs::File::open(folder).and_then(|dir| dir.sync_all()).map_err(at(folder))?;
    Ok(sha256)
}

/// Why nothing may be written to `dir` now, if so. An unreadable `df` holds nothing back, as for
/// builds.
pub(crate) async fn too_full(dir: &Path, min: u64) -> Option<String> {
    let df = facts::df(dir.to_str()?).await?;
    let free = disk::parse_space(&df)?.free;
    (min > 0 && free < min).then(|| {
        format!(
            "{} MiB free on the backup disk, below the {} MiB floor (ENGINE_MIN_FREE_GB)",
            free >> 20,
            min >> 20
        )
    })
}

/// Refuses a backup on a full disk, but only after retention had its turn: files that were held for
/// their copy may be what fills it, and it otherwise runs after a good backup only.
async fn make_room<R: Runtime>(
    ctx: &Ctx<'_, R>,
    source: &Source,
    dir: &Path,
) -> Result<(), String> {
    let min = ctx.config.policy.min_free_bytes;
    if too_full(dir, min).await.is_none() {
        return Ok(());
    }
    retain(ctx, source).await?;
    too_full(dir, min).await.map_or(Ok(()), Err)
}

/// Removes files of this database beyond the newest `keep` good ones that are really there.
async fn retain<R: Runtime>(ctx: &Ctx<'_, R>, source: &Source) -> Result<(), String> {
    let Some(dir) = ctx.config.policy.backup_dir.as_deref() else { return Ok(()) };
    let rows = ctx
        .client
        .query(
            "SELECT b.id, b.bytes, s.keep,
                    EXISTS (SELECT 1 FROM engine.backup_copies c WHERE c.backup_id = b.id
                            AND c.status IN ('waiting', 'uploading')
                            AND b.requested_at > now() - interval '1 day') AS copying
             FROM engine.database_backups b
             JOIN engine.workloads w ON w.uid = b.workload_uid
             JOIN engine.backup_schedules s ON s.workload_id = w.id
             WHERE b.workload_uid = $1::text::uuid AND b.status = 'succeeded'
               AND b.removed_at IS NULL AND b.trigger IN ('schedule', 'manual')
               AND NOT EXISTS (SELECT 1 FROM engine.database_restores r
                               WHERE r.backup_id = b.id AND r.status IN ('queued', 'running'))
             ORDER BY b.id DESC",
            &[&source.uid],
        )
        .await
        .map_err(text)?;
    let mut good = 0;
    for row in &rows {
        let (id, bytes, keep): (i64, i64, i32) = (row.get(0), row.get(1), row.get(2));
        let file = source.file(dir, id)?;
        let size = tokio::fs::metadata(&file).await.map(|found| found.len()).ok();
        if good < keep.max(1) {
            good += i32::from(size == u64::try_from(bytes).ok());
            continue;
        }
        // Its copy is still to be made. For a day only, whatever keeps the copy from being made.
        if row.get("copying") {
            continue;
        }
        match tokio::fs::remove_file(&file).await {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                eprintln!("cannot remove the old backup {}: {error}", file.display());
                continue;
            }
            _ => {}
        }
        let sql = "UPDATE engine.database_backups SET removed_at = now() WHERE id = $1";
        ctx.client.execute(sql, &[&id]).await.map_err(text)?;
    }
    Ok(())
}

// --- what runs in the container -----------------------------------------------------------------

fn cli(engine: DatabaseEngine) -> &'static str {
    if engine == DatabaseEngine::Valkey { "valkey" } else { "redis" }
}

/// MySQL's own programs, or MariaDB's under their names: the client with its password, which it
/// takes from its environment, and the dump.
fn mysql(database: &Database) -> (String, &'static str) {
    let (client, dump) = match database.engine {
        // Without this the dump carries the server's transaction ids.
        DatabaseEngine::Mysql => ("mysql", "mysqldump --set-gtid-purged=OFF"),
        // Rows of system-versioned tables that were changed or deleted.
        _ => ("mariadb", "mariadb-dump --dump-history"),
    };
    (format!("MYSQL_PWD=\"${}\" {client} -uroot", database.password_key()), dump)
}

/// The login of MongoDB's tools. They take a password from an argument or a file: the file is a
/// pipe that bash's own `printf` writes, so there is no process and no file with it.
const MONGO_LOGIN: &str = "--host 127.0.0.1 --username root --authenticationDatabase admin \
     --config <(printf \"password: %s\\n\" \"$MONGO_INITDB_ROOT_PASSWORD\")";

/// One collection after the other: four at a time, the tools' default, cost the memory of four.
const MONGO_ONE_BY_ONE: &str = "--numParallelCollections 1";

/// Collections and views outside MongoDB's own databases, without the ones it keeps itself.
const COUNT_COLLECTIONS: &str = "db = connect(\"mongodb://127.0.0.1/admin\"); \
     db.auth(\"root\", process.env.MONGO_INITDB_ROOT_PASSWORD); let n = 0; \
     for (const d of db.adminCommand({listDatabases: 1, nameOnly: true}).databases) \
     if (![\"admin\", \"config\", \"local\"].includes(d.name)) \
     n += db.getSiblingDB(d.name).getCollectionNames() \
     .filter(name => !name.startsWith(\"system.\")).length; print(n)";

/// Fails on a psql script with a `\connect` (or `\c`) line.
const NO_CONNECT: &str =
    r#"gzip -cdf | awk "/^\\\\(c|connect)[ \t]/ {found = 1} END {exit found}""#;

/// Every MongoDB database but its own.
const DROP_DATABASES: &str = "db = connect(\"mongodb://127.0.0.1/admin\"); \
     db.auth(\"root\", process.env.MONGO_INITDB_ROOT_PASSWORD); \
     for (const d of db.adminCommand({listDatabases: 1, nameOnly: true}).databases) \
     if (![\"admin\", \"config\", \"local\"].includes(d.name)) db.getSiblingDB(d.name).dropDatabase()";

/// `pg_dump -Fc` files begin with this; anything else uploaded for Postgres is SQL.
async fn is_custom_dump(file: &Path) -> Result<bool, String> {
    use tokio::io::AsyncReadExt;
    let mut head = Vec::new();
    let open = tokio::fs::File::open(file).await.map_err(at(file))?;
    open.take(5).read_to_end(&mut head).await.map_err(at(file))?;
    Ok(head == b"PGDMP")
}

/// Reads an uncompressed SQL dump: prints its number of tables, fails without the line the dump
/// program ends with. Text inside a routine or trigger is not looked at. Lines are cut before this,
/// because one can be as long as the largest value.
const SCAN_SQL: &str = r#"cut -b1-40 | awk "/^DELIMITER ;;\$/ {skip = 1} /^DELIMITER ;\$/ {skip = 0} \
!skip && /^CREATE TABLE / {n++} {last = \$0} \
END {if (last !~ /^-- Dump completed/) {print \"error: the dump has no last line\"; exit 3} print n + 0}""#;

/// `script` (without single quotes) in bash, failing when any part of a pipe fails.
fn bash(script: &str) -> String {
    format!("bash -o pipefail -c '{script}'")
}

/// Writes the dump to stdout. The socket of the Postgres image trusts the container's user; the
/// others need the password, and none puts it in an argument.
///
/// SQL and MongoDB dumps are packed with gzip, whose checksum is what later shows a damaged byte.
fn dump_command(database: &Database) -> String {
    let end = String::from_utf8_lossy(END);
    match database.engine {
        DatabaseEngine::Mysql | DatabaseEngine::Mariadb => {
            let (_, dump) = mysql(database);
            let dump = format!(
                "MYSQL_PWD=\"${}\" {dump} -uroot --single-transaction --quick --routines \
                 --triggers --events --hex-blob --no-tablespaces app | gzip",
                database.password_key()
            );
            format!("{} && printf {end}", bash(&dump))
        }
        DatabaseEngine::Mongodb => {
            let dump = format!("mongodump {MONGO_LOGIN} {MONGO_ONE_BY_ONE} --archive | gzip");
            format!("{} && printf {end}", bash(&dump))
        }
        DatabaseEngine::Postgres => {
            format!("pg_dump -Fc -U postgres -d postgres && printf {end}")
        }
        DatabaseEngine::Redis | DatabaseEngine::Valkey => {
            format!(
                "REDISCLI_AUTH=\"$REDIS_PASSWORD\" {}-cli --rdb - && printf {end}",
                cli(database.engine)
            )
        }
    }
}

/// Tables that `pg_dump` writes: none of the system's, none an extension brings.
const COUNT_TABLES: &str = "SELECT count(*) FROM pg_class c \
     JOIN pg_namespace n ON n.oid = c.relnamespace \
     WHERE c.relkind IN ('r', 'p') AND n.nspname !~ '^pg_' AND n.nspname <> 'information_schema' \
     AND NOT EXISTS (SELECT FROM pg_depend d WHERE d.classid = 'pg_class'::regclass \
     AND d.objid = c.oid AND d.deptype = 'e')";
const OTHER_DATABASES: &str = "SELECT coalesce(string_agg(datname, ', '), '') FROM pg_database \
     WHERE NOT datistemplate AND datname <> 'postgres'";

const COUNT_MYSQL_TABLES: &str = "SELECT count(*) FROM information_schema.tables \
     WHERE table_schema = 'app' AND table_type IN ('BASE TABLE', 'SYSTEM VERSIONED')";
const OTHER_MYSQL_DATABASES: &str = "SELECT coalesce(group_concat(schema_name SEPARATOR ', '), '') \
     FROM information_schema.schemata WHERE schema_name NOT IN \
     ('app', 'mysql', 'sys', 'information_schema', 'performance_schema')";

/// The line that names the error, without data: Postgres quotes statements and rows in the lines
/// after it, MariaDB's client the statement in the lines before, MySQL's a value after the first
/// quote, MongoDB a document after "dup key".
fn reason(output: &str) -> String {
    let lines = || output.lines().map(str::trim).filter(|line| !line.is_empty());
    let line = lines()
        .rfind(|line| line.starts_with("ERROR "))
        .map(|line| line.split('\'').next().unwrap_or(line))
        .or_else(|| lines().rfind(|line| line.contains("Failed: ")))
        .or_else(|| lines().find(|line| line.to_ascii_lowercase().contains("error")))
        .or_else(|| lines().next_back())
        .unwrap_or("no output");
    line.split("dup key").next().unwrap_or(line).chars().take(300).collect()
}

fn ended(what: &str, ran: Exec) -> Result<String, String> {
    match ran.exit_code {
        Some(0) => Ok(ran.output),
        Some(code) => Err(format!("{what} exited with code {code}: {}", reason(&ran.output))),
        None => Err(format!("{what} did not finish in time")),
    }
}

/// The container the job works in, and the tag its commands carry.
struct Shell<'a, R> {
    runtime: &'a R,
    container: String,
    tag: String,
    database: &'a Database,
    /// PostgreSQL: the database of the server that is counted and loaded.
    pg: &'a str,
    /// PostgreSQL: owners and grants of the dump are loaded too.
    owners: bool,
}

/// What the server's own tools found in a dump they read to the end.
#[derive(Debug, PartialEq, Eq)]
struct Contents {
    /// Where the dump ends; `redis-cli` leaves a transfer mark behind it.
    bytes: u64,
    items: i64,
    /// Keys that may expire before anyone counts them.
    volatile: i64,
}

fn parse_rdb(report: &str) -> Option<Contents> {
    let ok = report.lines().find(|line| line.contains("RDB looks OK"))?;
    let bytes = ok.strip_prefix("[offset ")?.split(']').next()?.parse().ok()?;
    let count = |name: &str| -> Option<i64> {
        let line = report.lines().find_map(|line| line.strip_prefix("[info] ")?.strip_suffix(name));
        line?.trim().parse().ok()
    };
    Some(Contents { bytes, items: count("keys read")?, volatile: count(" expires")? })
}

fn parse_keyspace(info: &str) -> Option<i64> {
    let (_, databases) = info.split_once("# Keyspace")?;
    databases
        .lines()
        .filter_map(|line| line.split_once(":keys=")?.1.split(',').next())
        .try_fold(0, |sum, keys| Some(sum + keys.trim().parse::<i64>().ok()?))
}

impl<R: Runtime> Shell<'_, R> {
    async fn ask(&self, what: &str, command: &str) -> Result<String, String> {
        let ran = self.runtime.exec(&self.container, command, &self.tag, QUERY_TIMEOUT).await?;
        ended(what, ran)
    }

    async fn sql(&self, what: &str, query: &str) -> Result<String, String> {
        let command = match self.database.engine {
            DatabaseEngine::Mysql | DatabaseEngine::Mariadb => {
                format!("{} -NBe \"{query}\"", mysql(self.database).0)
            }
            _ => format!("psql -XAtq -U postgres -d {} -c \"{query}\"", self.pg),
        };
        Ok(self.ask(what, &command).await?.trim().to_owned())
    }

    /// Runs `command` with the first `bytes` of `file` as its stdin.
    async fn feed(
        &self,
        what: &str,
        file: &Path,
        bytes: u64,
        command: &str,
    ) -> Result<String, String> {
        let input = tokio::fs::File::open(file).await.map_err(at(file))?;
        let command = format!("head -c {bytes} | {command}");
        let ran = self
            .runtime
            .pipe(&self.container, &command, &self.tag, TIMEOUT, Some(input), None)
            .await?;
        ended(what, ran)
    }

    /// Has the server's tools read the whole dump.
    async fn check(&self, file: &Path, bytes: u64) -> Result<Contents, String> {
        const WHAT: &str = "reading the dump back";
        let count = match self.database.engine {
            DatabaseEngine::Postgres if !is_custom_dump(file).await? => {
                // Plain SQL (an upload). No tool reads it without running it: the gzip
                // checksum, when it is packed, and the last line of `pg_dump` are looked at.
                let read =
                    "gzip -cdf | tail -n 20 | grep -c \"^-- PostgreSQL database dump complete\"";
                self.feed(WHAT, file, bytes, &bash(read)).await.map_err(|_| {
                    "this is not a complete pg_dump file: it lacks the last line".to_owned()
                })?;
                // `\connect` would load past the database that was chosen for it.
                self.feed(WHAT, file, bytes, &bash(NO_CONNECT)).await.map_err(|_| {
                    "the file switches to another database (\\connect): make it with pg_dump of one \
                     database, without -C"
                        .to_owned()
                })?;
                "0".to_owned()
            }
            DatabaseEngine::Postgres => {
                // `--list` alone reads the table of contents only.
                self.feed(WHAT, file, bytes, "pg_restore -f /dev/null").await?;
                let count = "pg_restore --list \
                     | awk '$4 == \"TABLE\" && $5 != \"DATA\" && $5 != \"ATTACH\"' | wc -l";
                self.feed(WHAT, file, bytes, count).await?
            }
            DatabaseEngine::Redis | DatabaseEngine::Valkey => {
                let command = format!("{}-check-rdb /dev/stdin", cli(self.database.engine));
                let report = self.feed(WHAT, file, bytes, &command).await?;
                return parse_rdb(&report)
                    .ok_or_else(|| "the dump did not pass the check".to_owned());
            }
            // No server has a tool that reads SQL without running it.
            DatabaseEngine::Mysql | DatabaseEngine::Mariadb => {
                self.feed(WHAT, file, bytes, &bash(&format!("gzip -cdf | {SCAN_SQL}"))).await?
            }
            DatabaseEngine::Mongodb => {
                // `--dryRun` alone reads the head only. With everything excluded the tool reads
                // to the end and writes nothing.
                let read =
                    format!("gzip -cdf | mongorestore {MONGO_LOGIN} --archive --nsExclude \"*\"");
                self.feed(WHAT, file, bytes, &bash(&read)).await?;
                let count = format!(
                    "gzip -cdf | mongorestore {MONGO_LOGIN} --archive --dryRun -v 2>&1 \
                     | grep \"archive prelude\" \
                     | grep -vcE \"prelude .((admin|config)[.]|[^.]*[.]system[.])\""
                );
                // No pipefail: the tool stops reading after the head, and `grep -c` fails on 0.
                self.feed(WHAT, file, bytes, &format!("bash -c '{count} || true'")).await?
            }
        };
        let items = count.trim().parse().map_err(|_| "cannot count what is in the dump")?;
        Ok(Contents { bytes, items, volatile: 0 })
    }

    /// Tables, collections or keys in the running server.
    async fn items(&self) -> Result<i64, String> {
        const WHAT: &str = "counting what is in the database";
        let count = match self.database.engine {
            DatabaseEngine::Postgres => self.sql(WHAT, COUNT_TABLES).await?.parse().ok(),
            DatabaseEngine::Mysql | DatabaseEngine::Mariadb => {
                self.sql(WHAT, COUNT_MYSQL_TABLES).await?.parse().ok()
            }
            DatabaseEngine::Mongodb => {
                let command =
                    format!("HOME=/tmp mongosh --quiet --norc --nodb --eval '{COUNT_COLLECTIONS}'");
                self.ask(WHAT, &command).await?.trim().parse().ok()
            }
            engine @ (DatabaseEngine::Redis | DatabaseEngine::Valkey) => {
                let command =
                    format!("REDISCLI_AUTH=\"$REDIS_PASSWORD\" {}-cli INFO keyspace", cli(engine));
                parse_keyspace(&self.ask(WHAT, &command).await?)
            }
        };
        count.ok_or_else(|| format!("{WHAT} failed"))
    }

    /// Loads a checked dump into this (empty) server.
    async fn load(&self, file: &Path, bytes: u64) -> Result<(), String> {
        let pg = self.pg;
        let command = match self.database.engine {
            // Stops at the first error: a dump that names roles this server lacks fails.
            DatabaseEngine::Postgres if !is_custom_dump(file).await? => bash(&format!(
                "gzip -cdf | psql -X -q -v ON_ERROR_STOP=1 -U postgres -d {pg} >/dev/null"
            )),
            // Owners and grants name roles a new server does not have.
            DatabaseEngine::Postgres => {
                let keep = if self.owners { "" } else { " --no-owner --no-acl" };
                format!("pg_restore --exit-on-error{keep} -U postgres -d {pg}")
            }
            // `--binary-mode`: the client runs no commands of its own that a dump may hold.
            DatabaseEngine::Mysql | DatabaseEngine::Mariadb => {
                bash(&format!("gzip -cdf | {} --binary-mode app", mysql(self.database).0))
            }
            // Its users stay out: they would replace the new password. A document that breaks a
            // validator added later was in the source too.
            DatabaseEngine::Mongodb => bash(&format!(
                "gzip -cdf | mongorestore {MONGO_LOGIN} {MONGO_ONE_BY_ONE} --archive --stopOnError \
                 --bypassDocumentValidation --nsExclude \"admin.*\" --nsExclude \"config.*\""
            )),
            // With the append-only file on, the server starts from that alone: the dump becomes
            // its base file. It is switched off first, because Redis 8 writes its own manifest
            // over ours when it stops; the restart switches it on again.
            engine @ (DatabaseEngine::Redis | DatabaseEngine::Valkey) => format!(
                "sh -ec 'cd /data; rm -rf appendonlydir.new appendonlydir.empty; mkdir appendonlydir.new; \
                 cat > appendonlydir.new/appendonly.aof.1.base.rdb; \
                 echo \"file appendonly.aof.1.base.rdb seq 1 type b\" \
                 > appendonlydir.new/appendonly.aof.manifest; \
                 REDISCLI_AUTH=\"$REDIS_PASSWORD\" {}-cli CONFIG SET appendonly no | grep -qx OK; \
                 mv appendonlydir appendonlydir.empty; mv appendonlydir.new appendonlydir; sync'",
                cli(engine)
            ),
        };
        self.feed("loading the dump", file, bytes, &command).await.map(|_| ())
    }

    /// Empties the server before an in-place restore. PostgreSQL is not emptied: it loads beside
    /// the live database ([`postgres_in_place`]). Redis and Valkey need none: loading replaces
    /// everything.
    async fn wipe(&self) -> Result<(), String> {
        let command = match self.database.engine {
            DatabaseEngine::Mysql | DatabaseEngine::Mariadb => format!(
                "{} -e \"DROP DATABASE IF EXISTS app; CREATE DATABASE app\"",
                mysql(self.database).0
            ),
            DatabaseEngine::Mongodb => {
                format!("HOME=/tmp mongosh --quiet --norc --nodb --eval '{DROP_DATABASES}'")
            }
            _ => return Ok(()),
        };
        self.run_long("emptying the database", &command).await
    }

    /// [`Shell::ask`] for what takes long on a large database.
    async fn run_long(&self, what: &str, command: &str) -> Result<(), String> {
        let ran = self.runtime.exec(&self.container, command, &self.tag, TIMEOUT).await?;
        ended(what, ran).map(|_| ())
    }
}

/// The database an in-place restore of PostgreSQL loads into, and the name the live one gets for
/// the moment between the swap and its removal.
const PG_SCRATCH: &str = "engine_restore";
const PG_PREVIOUS: &str = "engine_previous";

/// Statements on the server itself, each `-c` in a transaction of its own.
fn on_server(statements: &[String]) -> String {
    let mut command = "psql -XAtq -v ON_ERROR_STOP=1 -U postgres -d template1".to_owned();
    for statement in statements {
        command.push_str(&format!(" -c \"{statement}\""));
    }
    command
}

fn drop_database(name: &str) -> String {
    format!("DROP DATABASE IF EXISTS {name} WITH (FORCE)")
}

/// What `pg_dump` leaves out without `-C`: the owner, `ALTER DATABASE ... SET` (also per role) and
/// the grants on the database itself.
pub fn carry_database_settings(live: &str, scratch: &str) -> String {
    CARRY.replace("{live}", live).replace("{scratch}", scratch)
}

// The list settings are stored as SQL already (`pg_dump` treats them the same way).
const CARRY: &str = r#"DO $$
DECLARE live pg_database; r record;
BEGIN
  SELECT * INTO live FROM pg_database WHERE datname = '{live}';
  EXECUTE format('ALTER DATABASE {scratch} OWNER TO %s', live.datdba::regrole);
  FOR r IN SELECT s.setrole, split_part(c, '=', 1) AS name, substr(c, strpos(c, '=') + 1) AS value
           FROM pg_db_role_setting s, unnest(s.setconfig) c WHERE s.setdatabase = live.oid LOOP
    EXECUTE format('ALTER %s SET %I TO %s',
      CASE WHEN r.setrole = 0 THEN 'DATABASE {scratch}'
           ELSE format('ROLE %s IN DATABASE {scratch}', r.setrole::regrole) END,
      r.name,
      CASE WHEN lower(r.name) IN ('search_path', 'temp_tablespaces', 'session_preload_libraries',
                                  'local_preload_libraries') AND r.value <> ''
           THEN r.value ELSE quote_literal(r.value) END);
  END LOOP;
  IF live.datacl IS NOT NULL THEN
    REVOKE ALL ON DATABASE {scratch} FROM PUBLIC;
    FOR r IN SELECT * FROM aclexplode(live.datacl) LOOP
      EXECUTE format('GRANT %s ON DATABASE {scratch} TO %s%s', r.privilege_type,
        CASE WHEN r.grantee = 0 THEN 'PUBLIC' ELSE r.grantee::regrole::text END,
        CASE WHEN r.is_grantable THEN ' WITH GRANT OPTION' ELSE '' END);
    END LOOP;
  END IF;
END $$;"#;

/// Both renames in one transaction: there is never a moment without the live database.
pub fn swap_databases(live: &str, scratch: &str, previous: &str) -> String {
    format!("ALTER DATABASE {live} RENAME TO {previous}; ALTER DATABASE {scratch} RENAME TO {live}")
}

// --- the two jobs -------------------------------------------------------------------------------

pub(crate) async fn running<R: Runtime>(
    ctx: &Ctx<'_, R>,
    id: &str,
    uid: Option<&str>,
) -> Result<(Workload, Instance), String> {
    let workload = store::get_workload(ctx.client, id)
        .await
        .map_err(text)?
        .filter(|workload| uid.is_none_or(|uid| workload.uid == uid))
        .ok_or("the database was deleted")?;
    let instances = ctx.runtime.list().await?;
    let instance = instances
        .into_iter()
        .find(|i| i.running && i.workload == id && Some(i.release) == workload.current_release)
        .ok_or("no running container")?;
    Ok((workload, instance))
}

/// `work`, given up as soon as the backup disk falls below the floor.
pub(crate) async fn while_there_is_room<T>(
    dir: &Path,
    min: u64,
    work: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    let full = async {
        loop {
            tokio::time::sleep(DISK_CHECK).await;
            if let Some(reason) = too_full(dir, min).await {
                return reason;
            }
        }
    };
    tokio::select! {
        done = work => done,
        reason = full => Err(reason),
    }
}

async fn back_up<R: Runtime>(ctx: &Ctx<'_, R>, backup: &Backup) -> Result<Good, String> {
    let policy = &ctx.config.policy;
    let dir = policy.backup_dir.as_deref().ok_or(NO_DIRECTORY)?;
    let source = &backup.source;
    let Some(database) = &source.database else {
        return volumes::back_up(ctx, backup.id, source).await;
    };
    let (_, instance) = running(ctx, &source.workload, Some(&source.uid)).await?;
    let file = source.file(dir, backup.id)?;
    let partial = partial(&file);
    let output = {
        let partial = partial.clone();
        blocking(move || create(&partial)).await?
    };
    let shell = Shell {
        runtime: ctx.runtime,
        container: instance.id,
        tag: backup_tag(backup.id),
        database,
        pg: "postgres",
        owners: false,
    };
    let done = async {
        make_room(ctx, source, dir).await?;
        let dumped = dump(&shell, tokio::fs::File::from_std(output), &partial, &file);
        while_there_is_room(dir, policy.min_free_bytes, dumped).await
    }
    .await;
    if done.is_err() {
        shell.runtime.kill_tagged(&shell.container, &shell.tag).await;
        if let Err(error) = tokio::fs::remove_file(&partial).await {
            eprintln!("cannot remove {}: {error}", partial.display());
        }
    }
    done
}

async fn dump<R: Runtime>(
    shell: &Shell<'_, R>,
    output: tokio::fs::File,
    partial: &Path,
    file: &Path,
) -> Result<Good, String> {
    let one_of_many = match shell.database.engine {
        DatabaseEngine::Postgres => Some(("postgres", OTHER_DATABASES)),
        DatabaseEngine::Mysql | DatabaseEngine::Mariadb => Some(("app", OTHER_MYSQL_DATABASES)),
        DatabaseEngine::Redis | DatabaseEngine::Valkey | DatabaseEngine::Mongodb => None,
    };
    let note = match one_of_many {
        Some((name, query)) => {
            let others = shell.sql("listing the databases", query).await?;
            (!others.is_empty()).then(|| format!("only the database {name}; not in it: {others}"))
        }
        None => None,
    };
    let command = dump_command(shell.database);
    let ran =
        shell.runtime.pipe(&shell.container, &command, &shell.tag, TIMEOUT, None, Some(output));
    ended("the dump", ran.await?)?;
    let path = partial.to_owned();
    let size = blocking(move || strip_end(&path)).await?;
    let contents = shell.check(partial, size).await?;
    let (from, to) = (partial.to_owned(), file.to_owned());
    let bytes = contents.bytes;
    let sha256 = blocking(move || seal(&from, &to, bytes)).await?;
    Ok(Good { bytes, sha256, items: contents.items, note })
}

/// Fills the new database and returns how many tables, collections or keys it holds afterwards.
async fn fill<R: Runtime>(ctx: &Ctx<'_, R>, restore: &Restore) -> Result<i64, String> {
    let Some(database) = &restore.source.database else {
        return volumes::fill(ctx, restore).await;
    };
    let dir = ctx.config.policy.backup_dir.as_deref().ok_or(NO_DIRECTORY)?;
    let file = restore.source.file(dir, restore.backup)?;
    let path = file.clone();
    let (bytes, sha256) = blocking(move || hash(&path)).await?;
    if i64::try_from(bytes) != Ok(restore.bytes) || sha256 != restore.sha256 {
        return Err("the backup file is not the one that was recorded (size or sha256)".into());
    }
    let min = ctx.config.policy.min_free_bytes;
    if min > 0 && disk::measure().await.is_some_and(|space| space.free < min) {
        return Err("too little free space on the Docker root (ENGINE_MIN_FREE_GB)".into());
    }
    let (target, instance) = running(ctx, &restore.target, None).await?;
    if target.spec.database.as_ref() != Some(database) {
        return Err("the new database has another engine or version".into());
    }
    let shell = Shell {
        runtime: ctx.runtime,
        container: instance.id.clone(),
        tag: restore_tag(restore.id),
        database,
        pg: "postgres",
        owners: false,
    };
    if !restore.in_place && shell.items().await? != 0 {
        return Err("the new database is not empty: nothing was restored".into());
    }
    let contents = shell.check(&file, bytes).await?;
    let expected = contents.items.max(restore.items) - contents.volatile;
    if !restore.in_place {
        let loaded = load(ctx, &shell, &target, instance, &file, bytes, expected);
        return while_the_node_has_room(min, &shell, loaded).await;
    }
    // Nobody is connected, and nobody writes, from before the safety backup until the end.
    let cut = async {
        let _joining = link::JOINING.acquire().await.map_err(text)?;
        ctx.runtime.cut_off(&instance.id).await
    }
    .await;
    let outcome = match cut {
        Ok(()) => in_place(ctx, restore, &shell, &target, instance, &file, bytes, expected).await,
        Err(error) => Err(format!("cannot take the database off its networks: {error}")),
    };
    match (outcome, reconnect(ctx, &restore.target, true).await) {
        (outcome, Ok(())) => outcome,
        (outcome, Err(error)) => {
            let done = match outcome {
                Ok(_) => "the restore is complete".to_owned(),
                Err(reason) => reason,
            };
            Err(format!(
                "{done}. The database could not be put back on its networks ({error}): restart it"
            ))
        }
    }
}

/// Puts a database that was cut off back on its networks. It is stopped meanwhile and started
/// again, which also publishes its ports again, and checked for health. Without `linked` only on
/// the engine's own network, where no other container reaches it.
async fn reconnect<R: Runtime>(ctx: &Ctx<'_, R>, id: &str, linked: bool) -> Result<(), String> {
    let (target, instance) = attach(ctx, id, linked).await?;
    let stopped = Instance { running: false, ..instance };
    let timeout = Duration::from_secs(target.spec.health.timeout_seconds);
    start_and_check(ctx.runtime, &stopped, &Probe::of(&target.spec), timeout).await.map(|_| ())
}

/// Stops the database and joins it to its networks.
async fn attach<R: Runtime>(
    ctx: &Ctx<'_, R>,
    id: &str,
    linked: bool,
) -> Result<(Workload, Instance), String> {
    let target =
        store::get_workload(ctx.client, id).await.map_err(text)?.ok_or("it was deleted")?;
    let instances = ctx.runtime.list().await?;
    let instance = instances
        .into_iter()
        .find(|i| i.workload == id && Some(i.release) == target.current_release)
        .ok_or("it has no container")?;
    ctx.runtime.halt(&instance.id, stateful::grace(&target.spec)).await?;
    let links = match linked {
        true => link::attach(ctx, &target, &mut Vec::new(), &mut Vec::new()).await?,
        false => Vec::new(),
    };
    for network in std::iter::once(NETWORK.to_owned()).chain(links) {
        ctx.runtime.join(&instance.id, &network, id).await?;
    }
    Ok((target, instance))
}

/// Replaces the contents of a database that is off its networks, after a backup of them.
#[allow(clippy::too_many_arguments)]
async fn in_place<R: Runtime>(
    ctx: &Ctx<'_, R>,
    restore: &Restore,
    shell: &Shell<'_, R>,
    target: &Workload,
    instance: Instance,
    file: &Path,
    bytes: u64,
    expected: i64,
) -> Result<i64, String> {
    let dir = ctx.config.policy.backup_dir.as_deref().ok_or(NO_DIRECTORY)?;
    let min = ctx.config.policy.min_free_bytes;
    // Nothing is touched before what is there now is in a good backup of its own.
    let safety = safety_backup(ctx, restore).await?;
    if shell.database.engine == DatabaseEngine::Postgres {
        let loaded = postgres_in_place(ctx, restore, shell, file, bytes, expected);
        return loaded.await.map_err(|reason| {
            format!(
                "{reason}. The database was not touched (a backup taken just before is number \
                 {safety})"
            )
        });
    }
    let loaded = async {
        shell.wipe().await?;
        let into = instance.clone();
        load(ctx, shell, target, into, file, bytes, expected).await
    };
    let Err(reason) = while_the_node_has_room(min, shell, loaded).await else {
        return shell.items().await;
    };
    let back = async {
        // Redis was started on its networks to load: off again, so nobody sees it half done.
        {
            let _joining = link::JOINING.acquire().await.map_err(text)?;
            ctx.runtime.cut_off(&instance.id).await?;
        }
        let file = restore.source.file(dir, safety)?;
        let (bytes, _) = blocking({
            let file = file.clone();
            move || hash(&file)
        })
        .await?;
        let sql = "SELECT items FROM engine.database_backups WHERE id = $1";
        let had: i64 = ctx.client.query_one(sql, &[&safety]).await.map_err(text)?.get(0);
        // Keys may have expired since.
        let redis = matches!(shell.database.engine, DatabaseEngine::Redis | DatabaseEngine::Valkey);
        shell.wipe().await?;
        load(ctx, shell, target, instance.clone(), &file, bytes, if redis { 0 } else { had }).await
    }
    .await;
    Err(match back {
        Ok(_) => format!("{reason}. The database was put back as before (backup {safety})"),
        Err(second) => format!(
            "{reason}. Putting it back failed too: {second}. The database may be half loaded; \
             what was there is in backup {safety}"
        ),
    })
}

/// Loads into a second database of the same server and, once that is complete, renames it over the
/// live one. The live database is only touched by the rename.
async fn postgres_in_place<R: Runtime>(
    ctx: &Ctx<'_, R>,
    restore: &Restore,
    shell: &Shell<'_, R>,
    file: &Path,
    bytes: u64,
    expected: i64,
) -> Result<i64, String> {
    const WHAT: &str = "preparing the second database";
    let scratch = Shell {
        runtime: ctx.runtime,
        container: shell.container.clone(),
        tag: shell.tag.clone(),
        database: shell.database,
        pg: PG_SCRATCH,
        owners: !restore.uploaded,
    };
    let fresh = [
        drop_database(PG_SCRATCH),
        drop_database(PG_PREVIOUS),
        format!("CREATE DATABASE {PG_SCRATCH} TEMPLATE template0"),
    ];
    shell.run_long(WHAT, &on_server(&fresh)).await?;
    let loaded = async {
        let filled = async {
            scratch.load(file, bytes).await?;
            let found = scratch.items().await?;
            if found < expected {
                return Err(format!("{found} tables after the restore, the backup has {expected}"));
            }
            Ok(found)
        };
        let min = ctx.config.policy.min_free_bytes;
        let found = while_the_node_has_room(min, &scratch, filled).await?;
        let end = format!(
            "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE datname IN \
             ('postgres', '{PG_SCRATCH}') AND pid <> pg_backend_pid()"
        );
        let carry = format!(
            "psql -XAtq -v ON_ERROR_STOP=1 -U postgres -d template1 <<'SQL'\n{}\nSQL",
            carry_database_settings("postgres", PG_SCRATCH)
        );
        shell.run_long("carrying the database settings over", &carry).await?;
        let swap = swap_databases("postgres", PG_SCRATCH, PG_PREVIOUS);
        shell.run_long("swapping the databases", &on_server(&[end, swap])).await?;
        Ok(found)
    }
    .await;
    // Whichever is not live now.
    let left = [drop_database(PG_SCRATCH), drop_database(PG_PREVIOUS)];
    if let Err(error) = shell.run_long("removing the other database", &on_server(&left)).await {
        eprintln!("restore {}: {error}", restore.id);
    }
    loaded
}

/// Loads a checked file into the (empty) server and counts what arrived.
async fn load<R: Runtime>(
    ctx: &Ctx<'_, R>,
    shell: &Shell<'_, R>,
    target: &Workload,
    instance: Instance,
    file: &Path,
    bytes: u64,
    least: i64,
) -> Result<i64, String> {
    shell.load(file, bytes).await?;
    if matches!(shell.database.engine, DatabaseEngine::Redis | DatabaseEngine::Valkey) {
        // The server starts again from the new file. A database that was cut off gets the engine's
        // network back while it is stopped (no start without a network), and its links at the end.
        ctx.runtime.halt(&instance.id, stateful::grace(&target.spec)).await?;
        let stopped = Instance { running: false, ..instance };
        if ctx.client.query_opt(IN_PLACE_OF, &[&target.id]).await.map_err(text)?.is_some() {
            reconnect(ctx, &target.id, false).await?;
        } else {
            let timeout = Duration::from_secs(target.spec.health.timeout_seconds);
            start_and_check(ctx.runtime, &stopped, &Probe::of(&target.spec), timeout).await?;
        }
    }
    let found = shell.items().await?;
    if found < least {
        return Err(format!(
            "{found} tables, collections or keys after the restore, the backup has {least}"
        ));
    }
    Ok(found)
}

const IN_PLACE_OF: &str = "SELECT 1 FROM engine.database_restores
     WHERE target_id = $1 AND in_place AND status = 'running'";

/// `work` (a load into a volume on the Docker root), stopped when the disk falls below the floor.
async fn while_the_node_has_room<R: Runtime, T>(
    min: u64,
    shell: &Shell<'_, R>,
    work: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    let full = async {
        loop {
            tokio::time::sleep(DISK_CHECK).await;
            if min > 0 && disk::measure().await.is_some_and(|space| space.free < min) {
                return;
            }
        }
    };
    tokio::select! {
        done = work => done,
        () = full => {
            shell.runtime.kill_tagged(&shell.container, &shell.tag).await;
            Err("stopped: the Docker root fell below ENGINE_MIN_FREE_GB".into())
        }
    }
}

/// A backup of the database being restored over, made now. Retention never removes it.
async fn safety_backup<R: Runtime>(ctx: &Ctx<'_, R>, restore: &Restore) -> Result<i64, String> {
    let source = &restore.source;
    // The restore row names it from the start, so a restart in the middle can name it too.
    let row = ctx
        .client
        .query_opt(
            "WITH made AS (
                 INSERT INTO engine.database_backups
                     (workload_id, workload_uid, spec, trigger, status, started_at)
                 SELECT id, uid, spec, 'safety', 'running', now()
                 FROM engine.workloads WHERE uid = $1::text::uuid
                 ON CONFLICT (workload_uid) WHERE status IN ('queued', 'running') DO NOTHING
                 RETURNING id),
             named AS (
                 UPDATE engine.database_restores r SET safety_backup = made.id FROM made
                 WHERE r.id = $2)
             SELECT id FROM made",
            &[&source.uid, &restore.id],
        )
        .await
        .map_err(text)?
        .ok_or("a backup of this database is queued or running: try again when it is done")?;
    let backup = Backup {
        id: row.get(0),
        source: Source {
            workload: source.workload.clone(),
            uid: source.uid.clone(),
            database: source.database.clone(),
            volumes: Vec::new(),
        },
    };
    let outcome = back_up(ctx, &backup).await;
    let failure = outcome.as_ref().err().cloned();
    finish_backup(ctx, &backup, outcome).await?;
    match failure {
        None => Ok(backup.id),
        Some(reason) => Err(format!("the safety backup failed, nothing was changed: {reason}")),
    }
}

fn backup_tag(id: i64) -> String {
    format!("backup-{id}")
}

fn restore_tag(id: i64) -> String {
    format!("restore-{id}")
}

/// Jobs a stopped controller left running are over: a half-written file is removed, a half-filled
/// new database is marked as such, and what may still run in a container is killed. Queued ones
/// simply start.
pub async fn recover<R: Runtime>(ctx: &Ctx<'_, R>) -> Result<(), String> {
    const REASON: &str = "interrupted by a controller restart";
    if let Some(dir) = ctx.config.policy.backup_dir.as_deref() {
        offsite::sweep(dir, offsite::RESTORE).await;
    }
    let sql = "UPDATE engine.database_backups SET status = 'failed', finished_at = now(),
                   error = $1 WHERE status = 'running'
               RETURNING id, workload_id, workload_uid::text AS uid, spec";
    let mut left = Vec::new();
    for row in ctx.client.query(sql, &[&REASON]).await.map_err(text)? {
        let (id, source) = (row.get("id"), source(&row)?);
        if let Some(dir) = ctx.config.policy.backup_dir.as_deref() {
            // The finished name too: it was not recorded as good, so nobody checked it.
            let file = source.file(dir, id)?;
            for path in [partial(&file), file] {
                match tokio::fs::remove_file(&path).await {
                    Err(error) if error.kind() != io::ErrorKind::NotFound => {
                        eprintln!("cannot remove {}: {error}", path.display());
                    }
                    _ => {}
                }
            }
        }
        ctx.runtime.remove_helper(&format!("engine-{}", backup_tag(id))).await;
        left.push((source.workload, backup_tag(id)));
    }
    let sql = "UPDATE engine.database_restores SET status = 'failed', finished_at = now(),
                   error = $1 WHERE status = 'running' AND NOT in_place RETURNING target_id, id";
    for row in ctx.client.query(sql, &[&REASON]).await.map_err(text)? {
        ctx.runtime.remove_helper(&format!("engine-{}", restore_tag(row.get(1)))).await;
        left.push((row.get(0), restore_tag(row.get(1))));
    }
    // One that cannot be reconnected yet stays for later: it must not stop the controller.
    reattach(ctx, &HashSet::new()).await?;
    if left.is_empty() {
        return Ok(());
    }
    let instances = ctx.runtime.list().await.unwrap_or_default();
    for (workload, tag) in left {
        for instance in instances.iter().filter(|i| i.running && i.workload == workload) {
            ctx.runtime.kill_tagged(&instance.id, &tag).await;
        }
    }
    Ok(())
}

/// Ends the in-place restores nobody is working on (not in `busy`): the database goes back on its
/// networks first. One that cannot yet stays `running` with the reason, is listed with the backup
/// problems, and is tried again.
pub async fn reattach<R: Runtime>(ctx: &Ctx<'_, R>, busy: &HashSet<String>) -> Result<(), String> {
    let sql = "SELECT target_id, id FROM engine.database_restores
               WHERE in_place AND status = 'running'";
    for row in ctx.client.query(sql, &[]).await.map_err(text)? {
        let (id, restore): (&str, i64) = (row.get(0), row.get(1));
        if busy.contains(id) {
            continue;
        }
        drop_leftovers(ctx, id).await;
        let back = async {
            match attach(ctx, id, true).await {
                Ok((_, instance)) => {
                    ctx.runtime.resume(&Instance { running: false, ..instance }).await.map(|_| ())
                }
                Err(error) if error == "it was deleted" || error == "it has no container" => Ok(()),
                Err(error) => Err(error),
            }
        };
        if let Err(error) = back.await {
            eprintln!("cannot put {id} back on its networks, trying again later: {error}");
            let sql = "UPDATE engine.database_restores SET error = $2 WHERE id = $1";
            let note = format!("cannot put the database back on its networks: {error}");
            ctx.client.execute(sql, &[&restore, &note]).await.map_err(text)?;
            continue;
        }
        let sql = "UPDATE engine.database_restores r SET status = 'failed', finished_at = now(),
                       error = CASE
                           WHEN b.status IS DISTINCT FROM 'succeeded'
                               THEN $2 || ': nothing was changed'
                           WHEN b.spec -> 'database' ->> 'engine' = 'postgres'
                               THEN $2 || ': the database holds either what it had or the whole \
                                    restored backup; what it had is also in backup ' || b.id
                           ELSE $2 || ': the database may be half loaded; what was there is in \
                               backup ' || b.id
                       END
                   FROM engine.database_restores q
                   LEFT JOIN engine.database_backups b ON b.id = q.safety_backup
                   WHERE r.id = $1 AND q.id = r.id";
        let reason = "interrupted by a controller restart";
        ctx.client.execute(sql, &[&restore, &reason]).await.map_err(text)?;
        ctx.runtime.remove_helper(&format!("engine-{}", restore_tag(restore))).await;
    }
    Ok(())
}

/// The second database an interrupted PostgreSQL restore left in the server. The live one is
/// whichever is named `postgres`; the swap is one transaction.
async fn drop_leftovers<R: Runtime>(ctx: &Ctx<'_, R>, id: &str) {
    // Commands run in a container that is off its networks. A stopped one keeps them until the
    // next restore, which drops them first.
    let Ok((workload, instance)) = running(ctx, id, None).await else { return };
    if workload.spec.database.is_none_or(|d| d.engine != DatabaseEngine::Postgres) {
        return;
    }
    let command = on_server(&[drop_database(PG_SCRATCH), drop_database(PG_PREVIOUS)]);
    let dropped = ctx.runtime.exec(&instance.id, &command, "leftovers", QUERY_TIMEOUT).await;
    if let Err(error) = dropped.and_then(|ran| ended("removing the other database", ran)) {
        eprintln!("{id}: {error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_report_of_the_rdb_check_gives_end_and_counts() {
        let report = "[offset 5470] Selecting DB ID 3\n[offset 5487] Checksum OK\n\
                      [offset 5487] \\o/ RDB looks OK! \\o/\n[info] 502 keys read\n\
                      [info] 1 expires\n[info] 0 already expired\n[info] 0 subexpires\n";
        let found = parse_rdb(report);
        assert_eq!(found, Some(Contents { bytes: 5487, items: 502, volatile: 1 }));
        assert_eq!(parse_rdb("--- RDB ERROR DETECTED ---\n[info] 0 keys read\n"), None);
    }

    #[test]
    fn keys_of_every_redis_database_are_counted() {
        let info = "# Keyspace\r\ndb0:keys=501,expires=1,avg_ttl=9\r\ndb3:keys=1,expires=0\r\n";
        assert_eq!(parse_keyspace(info), Some(502));
        assert_eq!(parse_keyspace("# Keyspace\r\n"), Some(0));
        assert_eq!(parse_keyspace("NOAUTH Authentication required.\n"), None);
    }

    #[test]
    fn an_error_text_quotes_no_statement_and_no_data() {
        let output = "pg_restore: error: COPY failed for table \"t\": ERROR: duplicate key\n\
                      DETAIL:  Key (mail)=(person@example.test) already exists.\n";
        let reason = reason(output);
        assert!(reason.contains("duplicate key") && !reason.contains("person@"), "{reason}");
        let shown = |output: &str| super::reason(output);
        assert_eq!(
            shown(
                "--------------\nINSERT INTO t VALUES ('an error of person@example.test')\n\
                 --------------\n\n\
                 ERROR 1062 (23000) at line 9: Duplicate entry 'person@example.test' for key 'k'\n"
            ),
            "ERROR 1062 (23000) at line 9: Duplicate entry "
        );
        assert_eq!(
            shown(
                "2026\treading metadata for `app.errors` from `archive on stdin`\n\
                 2026\tFailed: app.t: E11000 duplicate key error dup key: { a: \"person@\" }\n\
                 2026\t0 document(s) restored successfully. 1 document(s) failed to restore.\n"
            ),
            "2026\tFailed: app.t: E11000 duplicate key error "
        );
    }

    #[test]
    fn a_password_is_only_named_in_a_command_and_quotes_do_not_nest() {
        for (engine, version) in [
            (DatabaseEngine::Mysql, "8.4"),
            (DatabaseEngine::Mariadb, "11.8"),
            (DatabaseEngine::Mongodb, "8.0"),
        ] {
            let database = Database { engine, version: version.into() };
            let command = dump_command(&database);
            assert!(command.contains(&format!("\"${}\"", database.password_key())), "{command}");
            assert!(!command.contains("--password") && !command.contains(" -p"), "{command}");
            assert_eq!(command.matches('\'').count(), 2, "{command}");
            assert!(command.ends_with("| gzip' && printf engine-dump-complete"), "{command}");
        }
        assert!(!SCAN_SQL.contains('\'') && !COUNT_COLLECTIONS.contains('\''));
        assert!(!MONGO_LOGIN.contains('\''));
    }

    #[test]
    fn a_dump_without_its_end_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("1.partial");
        for cut in ["", "PGDMP", "PGDMP engine-dump-complet"] {
            std::fs::write(&path, cut).unwrap();
            assert!(strip_end(&path).is_err(), "{cut:?}");
        }
        std::fs::write(&path, "PGDMPengine-dump-complete").unwrap();
        assert_eq!(strip_end(&path), Ok(5));
        assert_eq!(std::fs::read(&path).unwrap(), b"PGDMP");
    }
}
