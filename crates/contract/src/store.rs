// SPDX-License-Identifier: FSL-1.1-ALv2
//! Queries every client of the contract needs: workloads, releases and environment variables.
//! The controller's own bookkeeping (build state, routes) lives in the controller crate.

use crate::model::{EnvScope, EnvVar, Release, Source, Spec, Workload};
use crate::secret;
use std::collections::HashSet;
use std::fmt;
use tokio_postgres::error::SqlState;
use tokio_postgres::{Client, Row};

#[derive(Debug)]
pub enum Error {
    Db(tokio_postgres::Error),
    /// A stored document no longer matches its type.
    Data(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Db(error) => write!(f, "database error: {error}"),
            Error::Data(message) => write!(f, "invalid stored data: {message}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<tokio_postgres::Error> for Error {
    fn from(error: tokio_postgres::Error) -> Self {
        Error::Db(error)
    }
}

impl Error {
    fn has_code(&self, code: &SqlState) -> bool {
        matches!(self, Error::Db(error) if error.code() == Some(code))
    }

    pub fn is_unique_violation(&self) -> bool {
        self.has_code(&SqlState::UNIQUE_VIOLATION)
    }

    pub fn is_foreign_key_violation(&self) -> bool {
        self.has_code(&SqlState::FOREIGN_KEY_VIOLATION)
    }
}

const WORKLOAD_COLUMNS: &str = "id, image, replicas, node_id, port, hosts, spec, source, \
                                generation, observed_generation, current_release, \
                                uid::text AS uid";

const RELEASE_COLUMNS: &str = "id, workload_id, status, source_ref, image, error, kind, \
    external, build_stats, image_digest, image_bytes, built_node_id, attempts, \
    to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS created_at, \
    to_char(finished_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS finished_at, \
    to_char(image_purged_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS image_purged_at";

fn to_workload(row: &Row) -> Result<Workload, Error> {
    let spec: serde_json::Value = row.get("spec");
    let source: Option<serde_json::Value> = row.get("source");
    Ok(Workload {
        id: row.get("id"),
        uid: row.get("uid"),
        image: row.get("image"),
        replicas: row.get("replicas"),
        node_id: row.get("node_id"),
        port: row.get("port"),
        hosts: row.get("hosts"),
        spec: serde_json::from_value::<Spec>(spec)
            .map_err(|error| Error::Data(format!("workload spec: {error}")))?,
        source: source
            .map(serde_json::from_value::<Source>)
            .transpose()
            .map_err(|error| Error::Data(format!("workload source: {error}")))?,
        generation: row.get("generation"),
        observed_generation: row.get("observed_generation"),
        current_release: row.get("current_release"),
        last_deploy_failed: false,
    })
}

fn to_release(row: &Row, log: Option<String>) -> Release {
    Release {
        id: row.get("id"),
        workload_id: row.get("workload_id"),
        status: row.get("status"),
        source_ref: row.get("source_ref"),
        image: row.get("image"),
        error: row.get("error"),
        created_at: row.get("created_at"),
        finished_at: row.get("finished_at"),
        kind: row.get("kind"),
        external: row.get("external"),
        build_stats: row.get("build_stats"),
        image_digest: row.get("image_digest"),
        image_bytes: row.get("image_bytes"),
        built_node_id: row.get("built_node_id"),
        attempts: row.get("attempts"),
        image_purged_at: row.get("image_purged_at"),
        log,
    }
}

fn to_json<T: serde::Serialize>(value: &T) -> Result<serde_json::Value, Error> {
    serde_json::to_value(value).map_err(|error| Error::Data(error.to_string()))
}

/// Fields of a new workload.
#[derive(Debug, Clone)]
pub struct NewWorkload {
    pub id: String,
    pub source: Option<Source>,
    pub port: Option<i32>,
    pub hosts: Vec<String>,
    pub spec: Spec,
    pub replicas: i32,
    pub node_id: Option<String>,
}

/// Fields to change; `None` leaves a field as it is.
#[derive(Debug, Clone, Default)]
pub struct WorkloadPatch {
    pub port: Option<i32>,
    pub hosts: Option<Vec<String>>,
    pub spec: Option<Spec>,
    pub source: Option<Source>,
    pub replicas: Option<i32>,
}

pub async fn list_workloads(client: &Client) -> Result<Vec<Workload>, Error> {
    let sql = format!("SELECT {WORKLOAD_COLUMNS} FROM engine.workloads ORDER BY id");
    let mut list: Vec<Workload> =
        client.query(&sql, &[]).await?.iter().map(to_workload).collect::<Result<_, _>>()?;
    let failed = failed_last(client, None).await?;
    list.iter_mut().for_each(|w| w.last_deploy_failed = failed.contains(&w.id));
    Ok(list)
}

/// [`list_workloads`] without the previews of pull requests, for people: a preview is shown with the
/// workload it belongs to.
pub async fn list_applications(client: &Client) -> Result<Vec<Workload>, Error> {
    let mut list = list_workloads(client).await?;
    list.retain(|workload| !crate::model::is_preview(&workload.id));
    Ok(list)
}

/// The workloads (or the one asked about) whose newest release that was not cancelled failed.
async fn failed_last(client: &Client, id: Option<&str>) -> Result<HashSet<String>, Error> {
    let rows = client
        .query(
            "SELECT workload_id FROM (
                 SELECT DISTINCT ON (workload_id) workload_id, status FROM engine.releases
                 WHERE kind = 'normal' AND status <> 'cancelled'
                   AND ($1::text IS NULL OR workload_id = $1)
                 ORDER BY workload_id, id DESC
             ) newest WHERE status = 'failed'",
            &[&id],
        )
        .await?;
    Ok(rows.iter().map(|row| row.get(0)).collect())
}

pub async fn get_workload(client: &Client, id: &str) -> Result<Option<Workload>, Error> {
    let sql = format!("SELECT {WORKLOAD_COLUMNS} FROM engine.workloads WHERE id = $1");
    let mut found = client.query_opt(&sql, &[&id]).await?.as_ref().map(to_workload).transpose()?;
    if let Some(workload) = &mut found {
        workload.last_deploy_failed = !failed_last(client, Some(id)).await?.is_empty();
    }
    Ok(found)
}

pub async fn create_workload(client: &Client, new: &NewWorkload) -> Result<Workload, Error> {
    create_workload_with_env(client, new, &[]).await
}

/// [`create_workload`] with runtime variables, in one statement: a database never exists without
/// its password.
pub async fn create_workload_with_env(
    client: &Client,
    new: &NewWorkload,
    env: &[(String, String)],
) -> Result<Workload, Error> {
    let keys: Vec<&str> = env.iter().map(|(key, _)| key.as_str()).collect();
    let values = env
        .iter()
        .map(|(key, value)| secret::seal(&new.id, key, value).map_err(Error::Data))
        .collect::<Result<Vec<_>, _>>()?;
    let spec = to_json(&new.spec)?;
    let source = new.source.as_ref().map(to_json).transpose()?;
    let sql = format!(
        "WITH created AS (
             INSERT INTO engine.workloads (id, image, replicas, node_id, port, hosts, spec, source)
             VALUES ($1, '', $2, $3, $4, $5, $6, $7) RETURNING *),
         variables AS (
             INSERT INTO engine.workload_env (workload_id, key, value, scope)
             SELECT created.id, v.key, v.value, 'runtime'
             FROM created, unnest($8::text[], $9::text[]) AS v(key, value))
         SELECT {WORKLOAD_COLUMNS} FROM created"
    );
    let row = client
        .query_one(
            &sql,
            &[
                &new.id,
                &new.replicas,
                &new.node_id,
                &new.port,
                &new.hosts,
                &spec,
                &source,
                &keys,
                &values,
            ],
        )
        .await?;
    to_workload(&row)
}

/// Applies the patch and bumps `generation`. `None` when the workload does not exist.
pub async fn update_workload(
    client: &Client,
    id: &str,
    patch: &WorkloadPatch,
) -> Result<Option<Workload>, Error> {
    let spec = patch.spec.as_ref().map(to_json).transpose()?;
    let source = patch.source.as_ref().map(to_json).transpose()?;
    let sql = format!(
        "UPDATE engine.workloads SET
             port = COALESCE($2, port), hosts = COALESCE($3, hosts), spec = COALESCE($4, spec),
             source = COALESCE($5, source), replicas = COALESCE($6, replicas),
             generation = generation + 1, updated_at = now()
         WHERE id = $1 RETURNING {WORKLOAD_COLUMNS}"
    );
    let row = client
        .query_opt(&sql, &[&id, &patch.port, &patch.hosts, &spec, &source, &patch.replicas])
        .await?;
    row.as_ref().map(to_workload).transpose()
}

/// Deletes the workload with its releases, variables and routes (the foreign keys cascade). The
/// controller removes its containers afterwards. Returns whether it existed. An older workload of
/// the same id in the trash learns that its name was used again ([`crate::trash`]).
pub async fn delete_workload(client: &Client, id: &str) -> Result<bool, Error> {
    let sql = "WITH gone AS (DELETE FROM engine.workloads WHERE id = $1 RETURNING id),
                    older AS (UPDATE engine.trash SET reused = true
                              WHERE workload_id IN (SELECT id FROM gone))
               SELECT id FROM gone";
    Ok(client.query_opt(sql, &[&id]).await?.is_some())
}

/// The workloads that link to the database `id`.
pub async fn linked_by(client: &Client, id: &str) -> Result<Vec<String>, Error> {
    let rows = client
        .query(
            "SELECT id FROM engine.workloads
             WHERE spec->'databases' @> jsonb_build_array(jsonb_build_object('id', $1::text))
             ORDER BY id",
            &[&id],
        )
        .await?;
    Ok(rows.iter().map(|row| row.get(0)).collect())
}

/// Queues a build from the workload's source. `git_ref` overrides the configured ref.
pub async fn enqueue_build(
    client: &Client,
    workload_id: &str,
    git_ref: Option<&str>,
) -> Result<Release, Error> {
    enqueue_build_with_token(client, workload_id, git_ref, None, None, false).await
}

/// [`enqueue_build`] for a private repository: `git_token` is kept for an hour in
/// `engine.release_credentials` (not on the release), read for the clone and deleted right after
/// it, or when the release ends or is cancelled. `client_request_id` is the caller's idempotency
/// key: a second insert with the same key for the workload fails with a unique violation (the
/// caller looks the first release up with [`release_by_request_id`]).
pub async fn enqueue_build_with_token(
    client: &Client,
    workload_id: &str,
    git_ref: Option<&str>,
    git_token: Option<&str>,
    client_request_id: Option<&str>,
    no_cache: bool,
) -> Result<Release, Error> {
    let sql = format!(
        "INSERT INTO engine.releases (workload_id, status, source_ref, client_request_id, no_cache)
         VALUES ($1, 'queued', $2, $3, $4) RETURNING {RELEASE_COLUMNS}"
    );
    let Some(token) = git_token else {
        let row = client
            .query_one(&sql, &[&workload_id, &git_ref, &client_request_id, &no_cache])
            .await?;
        return Ok(to_release(&row, None));
    };
    let token = secret::seal(workload_id, secret::GIT_TOKEN, token).map_err(Error::Data)?;
    drop_expired_git_tokens(client).await?;
    // One statement: the release never exists without its token, and a request that is dropped
    // half-way leaves no open transaction on the pooled connection.
    let sql = format!(
        "WITH release AS ({sql}), token AS (
             INSERT INTO engine.release_credentials (release_id, git_token, expires_at)
             SELECT id, $5, now() + interval '{GIT_TOKEN_TTL}' FROM release
         )
         SELECT * FROM release"
    );
    let row = client
        .query_one(&sql, &[&workload_id, &git_ref, &client_request_id, &no_cache, &token])
        .await?;
    Ok(to_release(&row, None))
}

/// Whether the release was asked to build without the cache.
pub async fn no_cache(client: &Client, release_id: i64) -> Result<bool, Error> {
    let row = client
        .query_opt("SELECT no_cache FROM engine.releases WHERE id = $1", &[&release_id])
        .await?;
    Ok(row.is_some_and(|row| row.get(0)))
}

/// Stops a queued or building normal release: it becomes `cancelled`, its token is deleted. The
/// controller sees the status change and kills the running build. `None` when the release is
/// not in one of those states (or not of this workload); the caller reads it to say why.
pub async fn cancel_release(
    client: &Client,
    workload_id: &str,
    release_id: i64,
) -> Result<Option<Release>, Error> {
    let sql = format!(
        "UPDATE engine.releases SET status = 'cancelled', error = 'cancelled by request',
             log = log || 'cancelled by request' || chr(10), finished_at = now()
         WHERE id = $1 AND workload_id = $2 AND kind = 'normal'
           AND status IN ('queued', 'building')
         RETURNING {RELEASE_COLUMNS}"
    );
    let row = client.query_opt(&sql, &[&release_id, &workload_id]).await?;
    if row.is_some() {
        drop_git_token(client, release_id).await?;
    }
    Ok(row.map(|row| to_release(&row, None)))
}

async fn drop_expired_git_tokens(client: &Client) -> Result<(), Error> {
    client.execute("DELETE FROM engine.release_credentials WHERE expires_at < now()", &[]).await?;
    Ok(())
}

/// Deletes the tokens of releases that are over (failed, cancelled, replaced).
pub async fn drop_finished_git_tokens(client: &Client) -> Result<u64, Error> {
    Ok(client
        .execute(
            "DELETE FROM engine.release_credentials c USING engine.releases r
             WHERE r.id = c.release_id AND r.status IN ('cancelled', 'failed')",
            &[],
        )
        .await?)
}

/// Arbitrary constant: serializes the shadow queue's count-then-insert across connections.
const SHADOW_QUEUE_LOCK: i64 = 0x7368_6164_6f77;

/// How long a repository token stays readable.
const GIT_TOKEN_TTL: &str = "1 hour";

/// Queues a shadow build: built and measured, never started. `None` when `max_queued` shadow
/// builds are already queued or building. The count and the insert run in one transaction under
/// a transaction-scoped advisory lock (two statements: under READ COMMITTED the second sees what
/// a caller that held the lock before us committed), so the limit is exact.
pub async fn enqueue_shadow(
    client: &mut Client,
    workload_id: &str,
    git_ref: Option<&str>,
    external: Option<&serde_json::Value>,
    max_queued: i64,
) -> Result<Option<Release>, Error> {
    enqueue_shadow_with_token(client, workload_id, git_ref, external, None, max_queued).await
}

/// [`enqueue_shadow`] for a private repository: `git_token` is kept for an hour in
/// `engine.release_credentials`, not on the release.
pub async fn enqueue_shadow_with_token(
    client: &mut Client,
    workload_id: &str,
    git_ref: Option<&str>,
    external: Option<&serde_json::Value>,
    git_token: Option<&str>,
    max_queued: i64,
) -> Result<Option<Release>, Error> {
    let sql = format!(
        "INSERT INTO engine.releases (workload_id, status, source_ref, kind, external)
         SELECT $1::text, 'queued', $2::text, 'shadow', $3::jsonb
         WHERE (SELECT count(*) FROM engine.releases
                WHERE kind = 'shadow' AND status IN ('queued', 'building')) < $4
         RETURNING {RELEASE_COLUMNS}"
    );
    drop_expired_git_tokens(client).await?;
    // Rolls back when dropped: a pooled connection never goes back inside an open transaction.
    let transaction = client.transaction().await?;
    transaction.execute("SELECT pg_advisory_xact_lock($1)", &[&SHADOW_QUEUE_LOCK]).await?;
    let row =
        transaction.query_opt(&sql, &[&workload_id, &git_ref, &external, &max_queued]).await?;
    if let (Some(row), Some(token)) = (&row, git_token) {
        let token = secret::seal(workload_id, secret::GIT_TOKEN, token).map_err(Error::Data)?;
        let insert = format!(
            "INSERT INTO engine.release_credentials (release_id, git_token, expires_at)
             VALUES ($1, $2, now() + interval '{GIT_TOKEN_TTL}')"
        );
        transaction.execute(&insert, &[&row.get::<_, i64>("id"), &token]).await?;
    }
    transaction.commit().await?;
    Ok(row.map(|row| to_release(&row, None)))
}

/// The repository token of a release, if one was given and has not expired.
pub async fn git_token(client: &Client, release_id: i64) -> Result<Option<String>, Error> {
    let row = client
        .query_opt(
            "SELECT r.workload_id, c.git_token
             FROM engine.release_credentials c JOIN engine.releases r ON r.id = c.release_id
             WHERE c.release_id = $1 AND c.expires_at > now()",
            &[&release_id],
        )
        .await?;
    row.map(|row| secret::open(row.get(0), secret::GIT_TOKEN, row.get(1)))
        .transpose()
        .map_err(Error::Data)
}

/// Deletes the repository token of a release (it ended, or was skipped).
pub async fn drop_git_token(client: &Client, release_id: i64) -> Result<(), Error> {
    client
        .execute("DELETE FROM engine.release_credentials WHERE release_id = $1", &[&release_id])
        .await?;
    Ok(())
}

/// The newest shadow releases that are over (built, failed, cancelled or skipped), newest first,
/// each with the last `log_tail_chars` characters of its log.
pub async fn list_shadow(
    client: &Client,
    limit: i64,
    log_tail_chars: i32,
) -> Result<Vec<Release>, Error> {
    let sql = format!(
        "SELECT {RELEASE_COLUMNS}, right(log, $2) AS log_tail FROM engine.releases
         WHERE kind = 'shadow' AND status NOT IN ('queued', 'building')
         ORDER BY id DESC LIMIT $1"
    );
    let rows = client.query(&sql, &[&limit, &log_tail_chars]).await?;
    Ok(rows.iter().map(|row| to_release(row, Some(row.get::<_, String>("log_tail")))).collect())
}

/// Queues a release of an image that already exists (an image source, a restart, a rollback).
/// `origin` is recorded in `source_ref`.
pub async fn enqueue_image(
    client: &Client,
    workload_id: &str,
    image: &str,
    origin: &str,
) -> Result<Release, Error> {
    enqueue_image_keyed(client, workload_id, image, origin, None).await
}

/// [`enqueue_image`] with the caller's idempotency key (see [`enqueue_build_with_token`]).
pub async fn enqueue_image_keyed(
    client: &Client,
    workload_id: &str,
    image: &str,
    origin: &str,
    client_request_id: Option<&str>,
) -> Result<Release, Error> {
    let sql = format!(
        "INSERT INTO engine.releases (workload_id, status, source_ref, image, client_request_id)
         VALUES ($1, 'built', $2, $3, $4) RETURNING {RELEASE_COLUMNS}"
    );
    let row = client.query_one(&sql, &[&workload_id, &origin, &image, &client_request_id]).await?;
    Ok(to_release(&row, None))
}

/// The commit `image` was built from: a restart, a rollback and a recovery run the image of an
/// older release, and their own `source_ref` says "restart" and the like.
pub async fn commit_of_image(
    client: &Client,
    workload_id: &str,
    image: &str,
) -> Result<Option<String>, Error> {
    let row = client
        .query_opt(
            "SELECT source_ref FROM engine.releases
             WHERE workload_id = $1 AND image = $2 AND source_ref ~ '^[0-9a-f]{40,64}$'
             ORDER BY id LIMIT 1",
            &[&workload_id, &image],
        )
        .await?;
    Ok(row.map(|row| row.get(0)))
}

/// The release a deploy request with this key already created, if any.
pub async fn release_by_request_id(
    client: &Client,
    workload_id: &str,
    client_request_id: &str,
) -> Result<Option<Release>, Error> {
    let sql = format!(
        "SELECT {RELEASE_COLUMNS} FROM engine.releases
         WHERE workload_id = $1 AND client_request_id = $2"
    );
    let row = client.query_opt(&sql, &[&workload_id, &client_request_id]).await?;
    Ok(row.map(|row| to_release(&row, None)))
}

pub async fn list_releases(
    client: &Client,
    workload_id: &str,
    limit: i64,
) -> Result<Vec<Release>, Error> {
    let sql = format!(
        "SELECT {RELEASE_COLUMNS} FROM engine.releases WHERE workload_id = $1 AND kind = 'normal'
         ORDER BY id DESC LIMIT $2"
    );
    let rows = client.query(&sql, &[&workload_id, &limit]).await?;
    Ok(rows.iter().map(|row| to_release(row, None)).collect())
}

/// One release with its log.
pub async fn get_release(
    client: &Client,
    workload_id: &str,
    release_id: i64,
) -> Result<Option<Release>, Error> {
    let sql = format!(
        "SELECT {RELEASE_COLUMNS}, log FROM engine.releases WHERE workload_id = $1 AND id = $2"
    );
    let row = client.query_opt(&sql, &[&workload_id, &release_id]).await?;
    Ok(row.map(|row| {
        let log: String = row.get("log");
        to_release(&row, Some(log))
    }))
}

/// The release a rollback would redeploy: `requested` when given (it must have run before),
/// otherwise the most recent superseded one that ran another image than the live one (a restart
/// supersedes a release too, and going back to it would change nothing). A release whose image the
/// pruner removed
/// (`image_purged_at`) is never offered: asking for it, or having only such releases, gives `None`
/// here instead of a failed deploy later.
pub async fn rollback_target(
    client: &Client,
    workload_id: &str,
    requested: Option<i64>,
) -> Result<Option<Release>, Error> {
    let sql = format!(
        "SELECT {RELEASE_COLUMNS} FROM engine.releases
         WHERE workload_id = $1 AND kind = 'normal' AND COALESCE(image, '') <> ''
           AND image_purged_at IS NULL
           AND (($2::bigint IS NULL AND status = 'superseded'
                 AND image <> (SELECT image FROM engine.workloads WHERE id = $1))
             OR ($2::bigint IS NOT NULL AND id = $2 AND status IN ('live', 'superseded')))
         ORDER BY id DESC LIMIT 1"
    );
    let row = client.query_opt(&sql, &[&workload_id, &requested]).await?;
    Ok(row.map(|row| to_release(&row, None)))
}

/// Names and scopes; never the values.
pub async fn env_entries(
    client: &Client,
    workload_id: &str,
) -> Result<Vec<(String, EnvScope)>, Error> {
    let rows = client
        .query(
            "SELECT key, scope FROM engine.workload_env WHERE workload_id = $1 ORDER BY key",
            &[&workload_id],
        )
        .await?;
    rows.iter()
        .map(|row| {
            let scope: String = row.get(1);
            let scope = EnvScope::parse(&scope)
                .ok_or_else(|| Error::Data(format!("unknown environment scope {scope:?}")))?;
            Ok((row.get(0), scope))
        })
        .collect()
}

/// The workload's own variables with their values, for the operator who asks to see them.
pub async fn own_env(client: &Client, workload_id: &str) -> Result<Vec<EnvVar>, Error> {
    let rows = client
        .query(
            "SELECT key, value, scope FROM engine.workload_env WHERE workload_id = $1 ORDER BY key",
            &[&workload_id],
        )
        .await?;
    rows.iter()
        .map(|row| {
            let key: String = row.get(0);
            let scope: String = row.get(2);
            let scope = EnvScope::parse(&scope)
                .ok_or_else(|| Error::Data(format!("unknown environment scope {scope:?}")))?;
            let value = secret::open(workload_id, &key, row.get(1)).map_err(Error::Data)?;
            Ok(EnvVar { key, value, scope })
        })
        .collect()
}

/// Names whose values are never shown again.
pub async fn env_locks(client: &Client, workload_id: &str) -> Result<Vec<String>, Error> {
    let sql = "SELECT key FROM engine.env_locks WHERE workload_id = $1 ORDER BY key";
    Ok(client.query(sql, &[&workload_id]).await?.iter().map(|row| row.get(0)).collect())
}

/// There is no unlock.
pub async fn lock_env(client: &Client, workload_id: &str, key: &str) -> Result<(), Error> {
    client
        .execute(
            "INSERT INTO engine.env_locks (workload_id, key) VALUES ($1, $2)
             ON CONFLICT DO NOTHING",
            &[&workload_id, &key],
        )
        .await?;
    Ok(())
}

/// The workload's own variables and those of its shared sets (`crate::shared`): an own name wins
/// over a shared one whatever their scopes, and of two sets the first by name.
async fn pairs_where(
    client: &Client,
    workload_id: &str,
    scopes: &[&str],
) -> Result<Vec<(String, String)>, Error> {
    let scopes: Vec<String> = scopes.iter().map(|scope| (*scope).to_owned()).collect();
    let rows = client
        .query(
            "SELECT key, value, set_name FROM (
                 SELECT DISTINCT ON (key) key, value, scope, set_name FROM (
                     SELECT key, value, scope, NULL::text AS set_name FROM engine.workload_env
                     WHERE workload_id = $1
                     UNION ALL
                     SELECT v.key, v.value, v.scope, v.set_name
                     FROM engine.workload_env_sets a JOIN engine.env_set_vars v USING (set_name)
                     WHERE a.workload_id = $1
                 ) every ORDER BY key, set_name NULLS FIRST
             ) chosen WHERE scope = ANY($2) ORDER BY key",
            &[&workload_id, &scopes],
        )
        .await?;
    rows.iter()
        .map(|row| {
            let key: String = row.get(0);
            let owner = match row.get::<_, Option<&str>>(2) {
                Some(set) => crate::shared::sealed_as(set),
                None => workload_id.to_owned(),
            };
            let value = secret::open(&owner, &key, row.get(1)).map_err(Error::Data)?;
            Ok((key, value))
        })
        .collect()
}

/// Keys and values for the running container. Never expose the values through an API.
pub async fn env_pairs(client: &Client, workload_id: &str) -> Result<Vec<(String, String)>, Error> {
    pairs_where(client, workload_id, &["runtime", "both"]).await
}

/// Keys and values for the build (BuildKit secrets). Never expose the values through an API.
pub async fn build_pairs(
    client: &Client,
    workload_id: &str,
) -> Result<Vec<(String, String)>, Error> {
    pairs_where(client, workload_id, &["build", "both"]).await
}

/// Replaces all variables of a workload and bumps its generation.
pub async fn replace_env(
    client: &mut Client,
    workload_id: &str,
    vars: &[EnvVar],
) -> Result<(), Error> {
    write_env(client, workload_id, None, vars).await
}

/// Writes `set`, removes `unset` and leaves every other variable alone, all or nothing.
pub async fn change_env(
    client: &mut Client,
    workload_id: &str,
    set: &[EnvVar],
    unset: &[String],
) -> Result<(), Error> {
    let gone: Vec<&str> =
        set.iter().map(|var| var.key.as_str()).chain(unset.iter().map(String::as_str)).collect();
    write_env(client, workload_id, Some(gone), set).await
}

/// Removes the variables named in `gone` (`None`: all of them), then writes `vars`.
async fn write_env(
    client: &mut Client,
    workload_id: &str,
    gone: Option<Vec<&str>>,
    vars: &[EnvVar],
) -> Result<(), Error> {
    let transaction = client.transaction().await?;
    // First, so that it locks the workload: two changes at the same moment run one after the other.
    transaction
        .execute(
            "UPDATE engine.workloads SET generation = generation + 1, updated_at = now()
             WHERE id = $1",
            &[&workload_id],
        )
        .await?;
    transaction
        .execute(
            "DELETE FROM engine.workload_env
             WHERE workload_id = $1 AND ($2::text[] IS NULL OR key = ANY($2))",
            &[&workload_id, &gone],
        )
        .await?;
    for var in vars {
        let value = secret::seal(workload_id, &var.key, &var.value).map_err(Error::Data)?;
        transaction
            .execute(
                "INSERT INTO engine.workload_env (workload_id, key, value, scope)
                 VALUES ($1, $2, $3, $4)",
                &[&workload_id, &var.key, &value, &var.scope.as_str()],
            )
            .await?;
    }
    transaction.commit().await?;
    Ok(())
}

/// Adds or changes one variable and leaves the others alone.
pub async fn set_env_var(client: &Client, workload_id: &str, var: &EnvVar) -> Result<(), Error> {
    let value = secret::seal(workload_id, &var.key, &var.value).map_err(Error::Data)?;
    client
        .execute(
            "WITH changed AS (
                 UPDATE engine.workloads SET generation = generation + 1, updated_at = now()
                 WHERE id = $1 RETURNING id
             )
             INSERT INTO engine.workload_env (workload_id, key, value, scope)
             SELECT id, $2, $3, $4 FROM changed
             ON CONFLICT (workload_id, key)
                 DO UPDATE SET value = EXCLUDED.value, scope = EXCLUDED.scope",
            &[&workload_id, &var.key, &value, &var.scope.as_str()],
        )
        .await?;
    Ok(())
}

/// Removes one variable. Returns whether it existed.
pub async fn remove_env_var(client: &Client, workload_id: &str, key: &str) -> Result<bool, Error> {
    Ok(client
        .execute(
            "WITH gone AS (
                 DELETE FROM engine.workload_env WHERE workload_id = $1 AND key = $2
                 RETURNING workload_id
             )
             UPDATE engine.workloads SET generation = generation + 1, updated_at = now()
             WHERE id IN (SELECT workload_id FROM gone)",
            &[&workload_id, &key],
        )
        .await?
        > 0)
}

/// Image tags that must survive cleanup: the newest `keep` different images of each workload (so a
/// rollback still has its image), every workload's live image and that of a deleted workload that
/// can still be brought back. Restarts share the image of the
/// release they copy and failed releases are no rollback target, so neither takes a place.
pub async fn images_to_keep(
    client: &Client,
    keep: i64,
) -> Result<std::collections::HashSet<String>, Error> {
    let rows = client
        .query(
            "SELECT image FROM (
                 SELECT image,
                        row_number() OVER (PARTITION BY workload_id ORDER BY max(id) DESC) AS rank
                 FROM engine.releases
                 WHERE kind = 'normal' AND image <> '' AND status NOT IN ('failed', 'cancelled')
                 GROUP BY workload_id, image
             ) recent WHERE rank <= $1
             UNION SELECT image FROM engine.workloads WHERE image <> ''
             UNION SELECT snapshot #>> '{workload,image}' FROM engine.trash
                   WHERE expires_at > now() AND snapshot #>> '{workload,image}' <> ''",
            &[&keep],
        )
        .await?;
    Ok(rows.iter().map(|row| row.get(0)).collect())
}

/// Queues a release that runs what an earlier release of the same workload ran (a restart or a
/// rollback of a Compose workload): the image marker and the pinned Compose file are copied, so
/// nothing is built. `None` when `from` has no Compose file.
pub async fn enqueue_compose_copy(
    client: &Client,
    workload_id: &str,
    from: i64,
    origin: &str,
) -> Result<Option<Release>, Error> {
    let sql = format!(
        "INSERT INTO engine.releases (workload_id, status, source_ref, image, compose)
         SELECT workload_id, 'built', $3, image, compose FROM engine.releases
         WHERE id = $2 AND workload_id = $1 AND compose IS NOT NULL
         RETURNING {RELEASE_COLUMNS}"
    );
    let row = client.query_opt(&sql, &[&workload_id, &from, &origin]).await?;
    Ok(row.map(|row| to_release(&row, None)))
}

/// The pinned Compose file of a release (see `0013_compose.sql`).
pub async fn release_compose(
    client: &Client,
    release_id: i64,
) -> Result<Option<serde_json::Value>, Error> {
    let row = client
        .query_opt(
            "SELECT workload_id, compose FROM engine.releases
             WHERE id = $1 AND compose IS NOT NULL",
            &[&release_id],
        )
        .await?;
    let Some(row) = row else { return Ok(None) };
    let mut compose: serde_json::Value = row.get(1);
    if let Some(sealed) = compose["file"].as_str() {
        let file = secret::open(row.get(0), secret::COMPOSE_FILE, sealed).map_err(Error::Data)?;
        compose["file"] = serde_json::from_str(&file)
            .map_err(|_| Error::Data(format!("Compose file of release {release_id}")))?;
    }
    Ok(Some(compose))
}

/// The Compose text a release was built from (`spec.compose.text` at that time).
pub async fn release_compose_text(
    client: &Client,
    release_id: i64,
) -> Result<Option<String>, Error> {
    let row = client
        .query_opt("SELECT compose->>'text' FROM engine.releases WHERE id = $1", &[&release_id])
        .await?;
    Ok(row.and_then(|row| row.get(0)))
}

/// `compose.file` holds the workload's variables, so it alone is encrypted (as a JSON string);
/// cleanup reads the rest without a key.
pub async fn set_release_compose(
    client: &Client,
    workload_id: &str,
    release_id: i64,
    compose: &serde_json::Value,
) -> Result<(), Error> {
    let mut compose = compose.clone();
    let file = compose["file"].to_string();
    let sealed = secret::seal(workload_id, secret::COMPOSE_FILE, &file).map_err(Error::Data)?;
    if sealed != file {
        compose["file"] = sealed.into();
    }
    client
        .execute(
            "UPDATE engine.releases SET compose = $3 WHERE id = $1 AND workload_id = $2",
            &[&release_id, &workload_id, &compose],
        )
        .await?;
    Ok(())
}

/// Image references and `(workload, checkout id)` pairs that cleanup must leave alone.
pub type ComposeKeep = (HashSet<String>, HashSet<(String, String)>);

/// Image tags and checkout ids of the Compose releases that must survive cleanup: the newest
/// `keep` different ones of each workload (counted as in [`images_to_keep`]; a rollback needs both)
/// and each workload's live release. Checkouts
/// come as `(workload, checkout id)`.
pub async fn compose_to_keep(client: &Client, keep: i64) -> Result<ComposeKeep, Error> {
    let rows = client
        .query(
            "SELECT workload_id, compose FROM (
                 SELECT workload_id, compose,
                        dense_rank() OVER (PARTITION BY workload_id ORDER BY newest DESC) AS rank
                 FROM (SELECT workload_id, compose,
                              max(id) OVER (PARTITION BY workload_id, image) AS newest
                       FROM engine.releases
                       WHERE kind = 'normal' AND compose IS NOT NULL
                         AND status NOT IN ('failed', 'cancelled')) runnable
             ) recent WHERE rank <= $1
             UNION SELECT r.workload_id, r.compose FROM engine.releases r
                 JOIN engine.workloads w ON w.current_release = r.id AND r.compose IS NOT NULL",
            &[&keep],
        )
        .await?;
    let (mut images, mut checkouts) = (HashSet::new(), HashSet::new());
    for row in rows {
        let (workload, compose): (String, serde_json::Value) = (row.get(0), row.get(1));
        for service in compose["images"].as_object().into_iter().flat_map(|map| map.values()) {
            images.extend(service["ref"].as_str().map(str::to_owned));
        }
        checkouts.extend(compose["checkout"].as_str().map(|id| (workload.clone(), id.to_owned())));
    }
    Ok((images, checkouts))
}

/// Asks the controller to delete the volumes of the workload's project once it is deleted.
pub async fn request_compose_purge(client: &Client, workload_id: &str) -> Result<(), Error> {
    client
        .execute(
            "INSERT INTO engine.compose_purge (workload_id) VALUES ($1)
             ON CONFLICT (workload_id) DO UPDATE SET requested_at = now()",
            &[&workload_id],
        )
        .await?;
    Ok(())
}

/// Whether a purge was requested; the request is consumed.
pub async fn take_compose_purge(client: &Client, workload_id: &str) -> Result<bool, Error> {
    Ok(client
        .execute("DELETE FROM engine.compose_purge WHERE workload_id = $1", &[&workload_id])
        .await?
        > 0)
}

/// Stamps a node as seen now and records its disk (`None`: not measurable, stored as unknown).
/// `false` when there is no such node row.
pub async fn touch_node(
    client: &Client,
    id: &str,
    disk_total_bytes: Option<i64>,
    disk_free_bytes: Option<i64>,
) -> Result<bool, Error> {
    Ok(client
        .execute(
            "UPDATE engine.nodes SET disk_total_bytes = $2, disk_free_bytes = $3, last_seen_at = now()
             WHERE id = $1",
            &[&id, &disk_total_bytes, &disk_free_bytes],
        )
        .await?
        > 0)
}

/// Records that the image tags in `images` were removed from the node: every release that points
/// at one of them (a restart or rollback release shares its tag with the release it copied) gets
/// `image_purged_at`, so a rollback is not offered a release that cannot start. Returns the number
/// of releases marked.
pub async fn mark_images_purged(client: &Client, images: &[String]) -> Result<u64, Error> {
    Ok(client
        .execute(
            "UPDATE engine.releases SET image_purged_at = now()
             WHERE image = ANY($1) AND image_purged_at IS NULL",
            &[&images],
        )
        .await?)
}

/// Releases being built right now. An image that was just built may not be recorded yet, so image
/// cleanup waits while this is not zero.
pub async fn builds_running(client: &Client) -> Result<i64, Error> {
    Ok(client
        .query_one("SELECT count(*) FROM engine.releases WHERE status = 'building'", &[])
        .await?
        .get(0))
}

/// Empties the log of every release but the newest `keep` of each workload (the release rows and
/// their status stay). Returns the number of logs emptied.
pub async fn trim_release_logs(client: &Client, keep: i64) -> Result<u64, Error> {
    Ok(client
        .execute(
            "UPDATE engine.releases SET log = '' WHERE log <> '' AND id IN (
                 SELECT id FROM (
                     SELECT id, row_number() OVER (
                                PARTITION BY workload_id, kind ORDER BY id DESC) AS rank
                     FROM engine.releases
                 ) numbered WHERE rank > $1
             )",
            &[&keep],
        )
        .await?)
}

/// Deletes audit entries older than `days`. Returns the number deleted.
pub async fn purge_audit(client: &Client, days: i32) -> Result<u64, Error> {
    Ok(client
        .execute(
            "DELETE FROM engine.audit_log WHERE at < now() - make_interval(days => $1)",
            &[&days],
        )
        .await?)
}

/// Records that `component` is alive and has just finished a pass.
pub async fn heartbeat(
    client: &Client,
    component: &str,
    detail: &serde_json::Value,
) -> Result<(), Error> {
    client
        .execute(
            "INSERT INTO engine.heartbeats (component, seen_at, detail) VALUES ($1, now(), $2)
             ON CONFLICT (component) DO UPDATE SET seen_at = now(), detail = EXCLUDED.detail",
            &[&component, detail],
        )
        .await?;
    Ok(())
}

// --- scale to zero (contract 7, docs/scale-to-zero.md) ------------------------------------------

/// What the sleep decision needs about one workload that has a sleep policy or is asleep.
#[derive(Debug, Clone, PartialEq)]
pub struct SleepState {
    pub id: String,
    /// `None`: never sleeps (a workload whose policy was removed while asleep is woken).
    pub sleep_after_secs: Option<i32>,
    pub asleep: bool,
    /// Seconds since `last_active_at` (since the last change of the workload when it is unset).
    pub idle_secs: f64,
    /// A wildcard host cannot be told apart in the edge's per-host counters, so such a workload
    /// never sleeps.
    pub wildcard: bool,
}

/// Sets (or, with `None`, removes) the sleep policy. A database never sleeps: nothing would wake it. Starts the idle clock; does not touch
/// `generation`, so nothing is redeployed. `false` when the workload does not exist or is a
/// database.
pub async fn set_sleep_policy(
    client: &Client,
    id: &str,
    sleep_after_secs: Option<i32>,
) -> Result<bool, Error> {
    Ok(client
        .execute(
            "UPDATE engine.workloads SET sleep_after_secs = $2, last_active_at = now()
             WHERE id = $1 AND ($2::integer IS NULL OR spec->'database' IS NULL)",
            &[&id, &sleep_after_secs],
        )
        .await?
        > 0)
}

/// Workloads with a sleep policy, and sleeping ones whose policy is gone. One small query.
pub async fn sleep_states(client: &Client) -> Result<Vec<SleepState>, Error> {
    let rows = client
        .query(
            "SELECT id, sleep_after_secs, asleep,
                    EXTRACT(EPOCH FROM now() - COALESCE(last_active_at, updated_at))::float8,
                    EXISTS (SELECT 1 FROM unnest(hosts) AS host WHERE host LIKE '*.%')
             FROM engine.workloads WHERE sleep_after_secs IS NOT NULL OR asleep",
            &[],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|row| SleepState {
            id: row.get(0),
            sleep_after_secs: row.get(1),
            asleep: row.get(2),
            idle_secs: row.get(3),
            wildcard: row.get(4),
        })
        .collect())
}

/// Records that the workload's container is (about to be) stopped and tells the edge to point its
/// routes at the waker. `false` when it was asleep already.
pub async fn mark_asleep(client: &Client, id: &str) -> Result<bool, Error> {
    let sql = format!(
        "WITH changed AS (
             UPDATE engine.workloads SET asleep = true WHERE id = $1 AND NOT asleep RETURNING 1)
         SELECT pg_notify('{}', '') FROM changed",
        crate::ROUTES_CHANNEL
    );
    Ok(!client.query(&sql, &[&id]).await?.is_empty())
}

/// Ends the sleep: with `upstream` the workload's routes move to it in the same statement, so the
/// edge never sees "awake" next to an old address. Starts a fresh idle clock.
pub async fn mark_awake(client: &Client, id: &str, upstream: Option<&str>) -> Result<(), Error> {
    let sql = format!(
        "WITH moved AS (
             UPDATE engine.routes SET upstreams = ARRAY[$2::text], updated_at = now()
             WHERE workload_id = $1 AND $2::text IS NOT NULL RETURNING 1),
         changed AS (
             UPDATE engine.workloads SET asleep = false, last_active_at = now()
             WHERE id = $1 RETURNING 1)
         SELECT pg_notify('{}', '') FROM changed",
        crate::ROUTES_CHANNEL
    );
    client.query(&sql, &[&id, &upstream]).await?;
    Ok(())
}

/// The edge saw traffic for these workloads (or the waker was asked to wake them). One statement,
/// one notification, however many workloads.
pub async fn touch_active(client: &Client, ids: &[String]) -> Result<u64, Error> {
    Ok(client
        .execute("UPDATE engine.workloads SET last_active_at = now() WHERE id = ANY($1)", &[&ids])
        .await?)
}
