// SPDX-License-Identifier: FSL-1.1-ALv2
//! The Postgres schema contract between the engine's components and its clients.
//!
//! The tables are documented in `docs/schema.md`. This crate ships the numbered SQL files,
//! applies them (`migrate`) and lets components refuse to run against an older schema (`check`).

pub mod backups;
pub mod bind;
pub mod copy;
pub mod cron;
pub mod dbjobs;
pub mod edge;
pub mod events;
pub mod files;
pub mod git;
pub mod host;
pub mod model;
pub mod notify;
pub mod offsite;
pub mod previews;
pub mod projects;
pub mod push;
pub mod registries;
pub mod requests;
pub mod sealed_file;
pub mod secret;
pub mod shared;
pub mod snapshot;
pub mod store;
pub mod tasks;
mod tls;
pub mod traffic;
pub mod trash;

pub use tls::{TlsSettings, connect, connect_with, https_config, listen, tls_connector};

use tokio_postgres::{Client, Error};

/// Schema version this build of the engine expects. Newer schemas are accepted: within one
/// contract version changes are additive.
pub const SCHEMA_VERSION: i32 = 37;

/// Channel that fires on every change of `engine.routes`.
pub const ROUTES_CHANNEL: &str = "engine_routes";

/// Docker labels the controller puts on every container it creates; the management API uses them
/// to find a workload's container.
pub const LABEL_MANAGED: &str = "engine.managed";
pub const LABEL_WORKLOAD: &str = "engine.workload";
pub const LABEL_RELEASE: &str = "engine.release";
/// On every volume, next to [`LABEL_WORKLOAD`]: `engine.workloads.uid`, which a later workload
/// with the same id does not share.
pub const LABEL_UID: &str = "engine.uid";
/// On every container of a Compose workload (which has no `engine.managed` label).
pub const LABEL_COMPOSE: &str = "engine.compose";

/// Channel that fires when the controller has new work (workload changes, new releases).
pub const WORK_CHANNEL: &str = "engine_work";

const MIGRATIONS: &[(i32, &str)] = &[
    (1, include_str!("../schema/0001_core.sql")),
    (2, include_str!("../schema/0002_deploy.sql")),
    (3, include_str!("../schema/0003_access.sql")),
    (4, include_str!("../schema/0004_env_scope.sql")),
    (5, include_str!("../schema/0005_heartbeats.sql")),
    (6, include_str!("../schema/0006_shadow.sql")),
    (7, include_str!("../schema/0007_sleep.sql")),
    (8, include_str!("../schema/0008_open_releases_index.sql")),
    (9, include_str!("../schema/0009_host.sql")),
    (10, include_str!("../schema/0010_host_maintenance.sql")),
    (11, include_str!("../schema/0011_shadow_compare.sql")),
    (12, include_str!("../schema/0012_coolify_import.sql")),
    (13, include_str!("../schema/0013_compose.sql")),
    (14, include_str!("../schema/0014_nodes_and_release_ledger.sql")),
    (15, include_str!("../schema/0015_coolify_inventory.sql")),
    (16, include_str!("../schema/0016_workload_uid.sql")),
    (17, include_str!("../schema/0017_routes_of_workload.sql")),
    (18, include_str!("../schema/0018_scheduled_tasks.sql")),
    // 19 is unused.
    (20, include_str!("../schema/0020_admin_copy.sql")),
    (21, include_str!("../schema/0021_database_backups.sql")),
    (24, include_str!("../schema/0024_notifications_shared_env.sql")),
    (25, include_str!("../schema/0025_service_files.sql")),
    (26, include_str!("../schema/0026_admin_sessions.sql")),
    (27, include_str!("../schema/0027_release_snapshot.sql")),
    (28, include_str!("../schema/0028_git_access.sql")),
    (29, include_str!("../schema/0029_database_tools.sql")),
    (30, include_str!("../schema/0030_traffic.sql")),
    (31, include_str!("../schema/0031_events_usage.sql")),
    (32, include_str!("../schema/0032_service_console.sql")),
    (33, include_str!("../schema/0033_kolay.sql")),
    (34, include_str!("../schema/0034_trash.sql")),
    (35, include_str!("../schema/0035_projects.sql")),
    (36, include_str!("../schema/0036_previews.sql")),
    (37, include_str!("../schema/0037_offsite_backups.sql")),
];

/// Arbitrary constant: serializes concurrent `migrate` calls.
const LOCK_KEY: i64 = 0x656e_6769_6e65;

/// Applies every migration that is not recorded, also one below the newest (two branches can land
/// in either order). Returns the version afterwards.
pub async fn migrate(client: &mut Client) -> Result<i32, Error> {
    let transaction = client.transaction().await?;
    transaction.execute("SELECT pg_advisory_xact_lock($1)", &[&LOCK_KEY]).await?;
    // A change that waits behind a long transaction would make every engine query wait behind it.
    transaction.batch_execute("SET LOCAL lock_timeout = '5s'").await?;
    transaction
        .batch_execute(
            "CREATE SCHEMA IF NOT EXISTS engine;
             CREATE TABLE IF NOT EXISTS engine.schema_version (
                 version    integer PRIMARY KEY,
                 applied_at timestamptz NOT NULL DEFAULT now());",
        )
        .await?;
    let rows = transaction.query("SELECT version FROM engine.schema_version", &[]).await?;
    let recorded: Vec<i32> = rows.iter().map(|row| row.get(0)).collect();
    let mut version = recorded.iter().copied().max().unwrap_or(0);
    for (next, sql) in MIGRATIONS.iter().filter(|(next, _)| !recorded.contains(next)) {
        transaction.batch_execute(sql).await?;
        transaction
            .execute("INSERT INTO engine.schema_version (version) VALUES ($1)", &[next])
            .await?;
        version = version.max(*next);
    }
    transaction.commit().await?;
    Ok(version)
}

/// Fails with a readable message unless the database holds a schema this build can work with.
pub async fn check(client: &Client) -> Result<(), String> {
    let row = client
        .query_one("SELECT COALESCE(max(version), 0) FROM engine.schema_version", &[])
        .await
        .map_err(|error| format!("engine schema not found (run engine-migrate): {error}"))?;
    let found: i32 = row.get(0);
    if found < SCHEMA_VERSION {
        return Err(format!(
            "schema version {found} is older than required {SCHEMA_VERSION}; run engine-migrate"
        ));
    }
    Ok(())
}
