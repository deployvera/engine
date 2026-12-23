// SPDX-License-Identifier: FSL-1.1-ALv2
//! Deleted workloads that can be brought back for [`KEEP_DAYS`] days (contract 34).
//!
//! The delete is a real one. In the same transaction the workload's row and every row of
//! [`BELONGINGS`] are copied into `engine.trash` as they are stored, so sealed values stay sealed;
//! `secret::convert` covers them. A restore puts them back under the same id and `uid`, which is
//! what the volumes and the backups of the workload are known by. Nothing here touches a volume.
//!
//! Not copied, because it is history or belongs to a moment: releases and their logs, task runs,
//! traffic, crash events, push deliveries, open questions to the node, one-off clone tokens, the
//! Coolify import record (`cf-*` never comes here). Backups, restores, database jobs and usage
//! are not deleted with a workload at all.

use crate::model::{
    COMPOSE_STRATEGY, IMPORT_PREFIX, RUNTIME_PREFIX, SHADOW_PREFIX, Spec, is_preview,
};
use crate::store::{self, Error};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use tokio_postgres::{Client, Row, Transaction};

pub const KEEP_DAYS: i32 = 7;

/// Every table of rows that come back, by `workload_id`. A new table that references
/// `engine.workloads` goes here or into the list of `tests/trash.rs`, which fails until it does.
pub const BELONGINGS: [&str; 11] = [
    "workload_env",
    "env_locks",
    "workload_env_sets",
    "service_files",
    "git_access",
    "push_deploy",
    "preview_env",
    "scheduled_tasks",
    "backup_schedules",
    "notify_mutes",
    "workload_projects",
];

/// Workloads of the automations and previews of pull requests are never kept.
pub fn keeps(workload: &str) -> bool {
    !workload.starts_with(SHADOW_PREFIX)
        && !workload.starts_with(IMPORT_PREFIX)
        && !is_preview(workload)
}

/// A deleted workload. No variable, file or credential is read for it.
#[derive(Debug, Clone)]
pub struct Entry {
    pub id: i64,
    pub workload_id: String,
    /// `app`, `service` or `database`.
    pub kind: String,
    pub deleted_at: String,
    pub deleted_by: String,
    /// Rounded up: 7 right after the delete, 1 on the last day.
    pub days_left: i32,
    pub hosts: Vec<String>,
    pub spec: Spec,
    pub replicas: i32,
    /// `None` also when its node is gone.
    pub node_id: Option<String>,
    /// Linked databases at the time of the delete: id and `uid`.
    pub links: BTreeMap<String, String>,
    /// A workload with this id exists now.
    pub taken: bool,
    pub reused: bool,
}

impl Entry {
    /// The data on disk may belong to a later workload of the same name.
    pub fn data_unsure(&self) -> bool {
        self.reused && self.kind == "service"
    }

    pub fn is_customer(&self) -> bool {
        self.workload_id.starts_with(RUNTIME_PREFIX)
    }
}

const COLUMNS: &str = "t.id, t.workload_id, t.kind, t.deleted_by, t.reused,
    to_char(t.deleted_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"') AS deleted_at,
    ceil(extract(epoch FROM t.expires_at - now()) / 86400)::integer AS days_left,
    (SELECT n.id FROM engine.nodes n WHERE n.id = t.snapshot #>> '{workload,node_id}') AS node_id,
    t.snapshot->'workload' AS workload, t.snapshot->'links' AS links,
    EXISTS (SELECT 1 FROM engine.workloads w WHERE w.id = t.workload_id) AS taken";

fn data<T: serde::de::DeserializeOwned>(value: &Value) -> Result<T, Error> {
    serde_json::from_value(value.clone()).map_err(|error| Error::Data(error.to_string()))
}

fn to_entry(row: &Row) -> Result<Entry, Error> {
    let workload: Value = row.get("workload");
    Ok(Entry {
        id: row.get("id"),
        workload_id: row.get("workload_id"),
        kind: row.get("kind"),
        deleted_at: row.get("deleted_at"),
        deleted_by: row.get("deleted_by"),
        days_left: row.get("days_left"),
        hosts: data(&workload["hosts"])?,
        spec: data(&workload["spec"])?,
        replicas: data(&workload["replicas"])?,
        node_id: row.get("node_id"),
        links: data(&row.get("links"))?,
        taken: row.get("taken"),
        reused: row.get("reused"),
    })
}

/// What can still be brought back, newest first.
pub async fn list(client: &Client) -> Result<Vec<Entry>, Error> {
    let sql = format!(
        "SELECT {COLUMNS} FROM engine.trash t WHERE t.expires_at > now() ORDER BY t.id DESC"
    );
    client.query(&sql, &[]).await?.iter().map(to_entry).collect()
}

pub async fn get(client: &Client, id: i64) -> Result<Option<Entry>, Error> {
    let sql =
        format!("SELECT {COLUMNS} FROM engine.trash t WHERE t.id = $1 AND t.expires_at > now()");
    client.query_opt(&sql, &[&id]).await?.as_ref().map(to_entry).transpose()
}

/// Deletes the workload as [`store::delete_workload`] does and keeps what a restore needs, all or
/// nothing. Returns the number of the entry; `None` when there is no such workload.
pub async fn delete_workload(
    client: &mut Client,
    id: &str,
    by: &str,
) -> Result<Option<i64>, Error> {
    let transaction = client.transaction().await?;
    // The lock holds back every change of the workload and every new row that references it.
    let found = transaction
        .query_opt(
            "SELECT to_jsonb(w), w.image, (
                 SELECT COALESCE(jsonb_object_agg(d.id, d.uid), '{}')
                 FROM jsonb_array_elements(w.spec->'databases') link
                 JOIN engine.workloads d ON d.id = link->>'id')
             FROM engine.workloads w WHERE w.id = $1 FOR UPDATE OF w",
            &[&id],
        )
        .await?;
    let Some(found) = found else { return Ok(None) };
    let workload: Value = found.get(0);
    let kind = if workload["spec"]["database"].is_object() {
        "database"
    } else if workload["spec"]["strategy"] == COMPOSE_STRATEGY {
        "service"
    } else {
        "app"
    };
    let commit = store::commit_of_image(transaction.client(), id, found.get(1)).await?;
    let mut snapshot = Map::from_iter([
        ("workload".to_owned(), workload),
        ("links".to_owned(), found.get(2)),
        ("commit".to_owned(), json!(commit)),
    ]);
    for table in BELONGINGS {
        let sql = format!(
            "SELECT COALESCE(jsonb_agg(to_jsonb(t)), '[]') FROM engine.{table} t
             WHERE workload_id = $1"
        );
        snapshot.insert(table.to_owned(), transaction.query_one(&sql, &[&id]).await?.get(0));
    }
    // Left behind by a purge that died half-way, it would take the volumes this promises to keep.
    transaction.execute("DELETE FROM engine.compose_purge WHERE workload_id = $1", &[&id]).await?;
    store::delete_workload(transaction.client(), id).await?;
    let row = transaction
        .query_one(
            "INSERT INTO engine.trash (workload_id, kind, deleted_by, expires_at, snapshot)
             VALUES ($1, $2, $3, now() + make_interval(days => $4), $5) RETURNING id",
            &[&id, &kind, &by, &KEEP_DAYS, &Value::Object(snapshot)],
        )
        .await?;
    transaction.commit().await?;
    Ok(Some(row.get(0)))
}

/// What a restore gave back besides the workload.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Restored {
    /// Shared variable sets that no longer exist.
    pub lost_sets: Vec<String>,
    /// A deploy was queued. Not when the workload was stopped or never deployed.
    pub deploying: bool,
}

/// Puts the workload back with `hosts` and `spec` (the caller took out what is no longer free) and
/// queues its deploy, all or nothing. `None`: the entry is gone (restored, removed or expired). A
/// unique violation means the id, or a VPN port, was taken meanwhile; the entry stays then.
pub async fn restore(
    client: &mut Client,
    id: i64,
    hosts: &[String],
    spec: &Spec,
) -> Result<Option<Restored>, Error> {
    let spec = serde_json::to_value(spec).map_err(|error| Error::Data(error.to_string()))?;
    let transaction = client.transaction().await?;
    // First, so that of two clicks one waits here and then finds nothing.
    let taken = transaction
        .query_opt(
            "DELETE FROM engine.trash WHERE id = $1 AND expires_at > now()
             RETURNING workload_id, kind, snapshot,
                 (SELECT n.id FROM engine.nodes n WHERE n.id = snapshot #>> '{workload,node_id}')",
            &[&id],
        )
        .await?;
    let Some(taken) = taken else { return Ok(None) };
    let (workload, kind): (&str, &str) = (taken.get(0), taken.get(1));
    let snapshot: Value = taken.get(2);
    let mut row = snapshot["workload"].clone();
    row["hosts"] = json!(hosts);
    row["spec"] = spec;
    row["node_id"] = json!(taken.get::<_, Option<&str>>(3));
    row["current_release"] = Value::Null; // the releases are gone
    row["asleep"] = json!(false);
    if kind == "service" {
        row["image"] = json!(""); // names a Compose file that went with its release
    }
    insert(&transaction, "workloads", &json!([row]), "").await?;
    transaction
        .execute(
            "UPDATE engine.workloads SET generation = generation + 1, updated_at = now(),
                 last_active_at = now() WHERE id = $1",
            &[&workload],
        )
        .await?;
    for table in BELONGINGS {
        let only = match table {
            "workload_env_sets" => "WHERE set_name IN (SELECT name FROM engine.env_sets)",
            "workload_projects" => "WHERE project_id IN (SELECT id FROM engine.projects)",
            _ => "",
        };
        insert(&transaction, table, &snapshot[table], only).await?;
    }
    let lost_sets = transaction
        .query(
            "SELECT s->>'set_name' FROM jsonb_array_elements($1::jsonb) s
             WHERE NOT EXISTS (SELECT 1 FROM engine.env_sets e WHERE e.name = s->>'set_name')
             ORDER BY 1",
            &[&snapshot["workload_env_sets"]],
        )
        .await?;
    let deploying = redeploy(&transaction, workload, kind, &snapshot).await?;
    transaction.commit().await?;
    Ok(Some(Restored { lost_sets: lost_sets.iter().map(|row| row.get(0)).collect(), deploying }))
}

/// Inserts copied rows. Only the columns they were copied with are named, so one added since then
/// gets its default.
async fn insert(
    transaction: &Transaction<'_>,
    table: &str,
    rows: &Value,
    only: &str,
) -> Result<(), Error> {
    let Some(first) = rows.get(0).and_then(Value::as_object) else { return Ok(()) };
    let columns: Vec<String> =
        first.keys().map(|name| format!("\"{}\"", name.replace('"', "\"\""))).collect();
    let columns = columns.join(", ");
    let sql = format!(
        "INSERT INTO engine.{table} ({columns})
         SELECT {columns} FROM jsonb_populate_recordset(NULL::engine.{table}, $1) {only}"
    );
    transaction.execute(&sql, &[rows]).await?;
    Ok(())
}

/// The release that starts the workload again. An app or a database runs the image that was live
/// ([`store::images_to_keep`] keeps it); a Compose project is built again from the commit that was
/// live, or from its stored text, because its checkout is removed with it.
async fn redeploy(
    transaction: &Transaction<'_>,
    workload: &str,
    kind: &str,
    snapshot: &Value,
) -> Result<bool, Error> {
    let image = snapshot["workload"]["image"].as_str().unwrap_or("");
    let stopped = snapshot["workload"]["replicas"].as_i64() == Some(0);
    let never_live = image.is_empty();
    if never_live || (stopped && kind == "service") {
        return Ok(false);
    }
    let commit = snapshot["commit"].as_str();
    let (status, image, origin) = match (kind, stopped) {
        ("service", _) => ("queued", None, commit),
        // Nothing runs, but there is something the start button can start.
        (_, true) => ("live", Some(image), Some(commit.unwrap_or("undelete"))),
        _ => ("built", Some(image), Some(commit.unwrap_or("undelete"))),
    };
    let row = transaction
        .query_one(
            "INSERT INTO engine.releases (workload_id, status, source_ref, image)
             VALUES ($1, $2, $3, $4) RETURNING id",
            &[&workload, &status, &origin, &image],
        )
        .await?;
    if stopped {
        transaction
            .execute(
                "UPDATE engine.workloads SET current_release = $2 WHERE id = $1",
                &[&workload, &row.get::<_, i64>(0)],
            )
            .await?;
    }
    Ok(!stopped)
}

/// Removes an entry before its time. Volumes stay.
pub async fn discard(client: &Client, id: i64) -> Result<bool, Error> {
    Ok(client.execute("DELETE FROM engine.trash WHERE id = $1", &[&id]).await? > 0)
}

/// Removes the entries whose time is over. Volumes stay.
pub async fn purge_expired(client: &Client) -> Result<u64, Error> {
    Ok(client.execute("DELETE FROM engine.trash WHERE expires_at <= now()", &[]).await?)
}
