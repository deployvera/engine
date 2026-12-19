// SPDX-License-Identifier: AGPL-3.0-only
//! The Postgres schema contract between the engine's components and its clients.
//!
//! The tables are documented in `docs/schema.md`. This crate ships the numbered SQL files,
//! applies them (`migrate`) and lets components refuse to run against an older schema (`check`).

pub mod model;
pub mod store;

use tokio_postgres::{Client, Error, NoTls};

/// Schema version this build of the engine expects. Newer schemas are accepted: within one
/// contract version changes are additive.
pub const SCHEMA_VERSION: i32 = 3;

/// Channel that fires on every change of `engine.routes`.
pub const ROUTES_CHANNEL: &str = "engine_routes";

/// Docker labels the controller puts on every container it creates; the management API uses them
/// to find a workload's container.
pub const LABEL_MANAGED: &str = "engine.managed";
pub const LABEL_WORKLOAD: &str = "engine.workload";
pub const LABEL_RELEASE: &str = "engine.release";

/// Channel that fires when the controller has new work (workload changes, new releases).
pub const WORK_CHANNEL: &str = "engine_work";

const MIGRATIONS: &[(i32, &str)] = &[
    (1, include_str!("../schema/0001_core.sql")),
    (2, include_str!("../schema/0002_deploy.sql")),
    (3, include_str!("../schema/0003_access.sql")),
];

/// Arbitrary constant: serializes concurrent `migrate` calls.
const LOCK_KEY: i64 = 0x656e_6769_6e65;

/// Connects without TLS and drives the connection in the background.
// shortcut: no TLS, so run this over a private network (WireGuard); add rustls in phase 3.
pub async fn connect(url: &str) -> Result<Client, Error> {
    let (client, connection) = tokio_postgres::connect(url, NoTls).await?;
    tokio::spawn(async move {
        if let Err(error) = connection.await {
            eprintln!("database connection ended: {error}");
        }
    });
    Ok(client)
}

/// Applies every migration newer than the recorded version. Returns the version afterwards.
pub async fn migrate(client: &mut Client) -> Result<i32, Error> {
    let transaction = client.transaction().await?;
    transaction.execute("SELECT pg_advisory_xact_lock($1)", &[&LOCK_KEY]).await?;
    transaction
        .batch_execute(
            "CREATE SCHEMA IF NOT EXISTS engine;
             CREATE TABLE IF NOT EXISTS engine.schema_version (
                 version    integer PRIMARY KEY,
                 applied_at timestamptz NOT NULL DEFAULT now());",
        )
        .await?;
    let row = transaction
        .query_one("SELECT COALESCE(max(version), 0) FROM engine.schema_version", &[])
        .await?;
    let recorded: i32 = row.get(0);
    let mut version = recorded;
    for (next, sql) in MIGRATIONS.iter().filter(|(next, _)| *next > recorded) {
        transaction.batch_execute(sql).await?;
        transaction
            .execute("INSERT INTO engine.schema_version (version) VALUES ($1)", &[next])
            .await?;
        version = *next;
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
