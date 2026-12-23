// SPDX-License-Identifier: FSL-1.1-ALv2
//! Deleted workloads that come back, against a real Postgres (`ENGINE_TEST_DATABASE_URL`). Each
//! test uses its own workload ids; sealed values are in `tests/secrets.rs`.

use contract::model::{EnvScope, EnvVar};
use contract::{shared, store, trash};
use serde_json::{Value, json};
use tokio_postgres::Client;

/// Rows that reference a workload and are not copied, and why.
const LEFT_BEHIND: [(&str, &str); 8] = [
    ("releases", "history; the snapshot keeps the last live image and commit"),
    ("routes", "the controller writes them again when the workload runs"),
    ("traffic", "visit counts"),
    ("workload_events", "crash history"),
    ("node_requests", "questions of a moment"),
    ("coolify_import", "only cf-* workloads, which are never kept"),
    ("instances", "what runs now"),
    ("previews", "deleted with their pull request's application; the next push makes a new one"),
];

async fn connect() -> Option<Client> {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return None;
    };
    let mut client = contract::connect(&url).await.unwrap();
    contract::migrate(&mut client).await.unwrap();
    Some(client)
}

fn unique(prefix: &str) -> String {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
    format!("{prefix}{:x}", now.as_nanos())
}

/// Everything a restore must give back, without the columns that say when it was changed.
async fn belongings(client: &Client, id: &str) -> Value {
    let mut all = serde_json::Map::new();
    for table in trash::BELONGINGS {
        let sql = format!(
            "SELECT COALESCE(jsonb_agg(to_jsonb(t) ORDER BY to_jsonb(t)::text), '[]')
             FROM engine.{table} t WHERE workload_id = $1"
        );
        all.insert(table.into(), client.query_one(&sql, &[&id]).await.unwrap().get(0));
    }
    let sql = "SELECT to_jsonb(w) - 'generation' - 'updated_at' - 'last_active_at'
                   - 'current_release' - 'image' FROM engine.workloads w WHERE id = $1";
    all.insert("workload".into(), client.query_one(sql, &[&id]).await.unwrap().get(0));
    Value::Object(all)
}

async fn run(client: &Client, sql: &str) {
    client.batch_execute(sql).await.unwrap();
}

async fn fill(client: &Client, id: &str, set: &str) {
    let var = EnvVar { key: "A".into(), value: "one".into(), scope: EnvScope::Both };
    store::set_env_var(client, id, &var).await.unwrap();
    shared::create(client, set).await.unwrap();
    shared::attach(client, id, set, true).await.unwrap();
    run(
        client,
        &format!(
            "INSERT INTO engine.scheduled_tasks (workload_id, name, cron, command, timeout_seconds)
                 VALUES ('{id}', 'nightly', '0 3 * * *', 'echo hi', 60);
             INSERT INTO engine.env_locks (workload_id, key) VALUES ('{id}', 'A');
             INSERT INTO engine.notify_mutes (workload_id) VALUES ('{id}');
             WITH p AS (INSERT INTO engine.projects (name) VALUES ('{set}') RETURNING id)
             INSERT INTO engine.workload_projects SELECT '{id}', id, 'Test' FROM p;"
        ),
    )
    .await;
}

#[tokio::test]
async fn every_table_of_a_workload_is_either_kept_or_left_behind_on_purpose() {
    let Some(client) = connect().await else { return };
    let rows = client
        .query(
            "SELECT DISTINCT c.relname::text FROM pg_constraint f
             JOIN pg_class c ON c.oid = f.conrelid
             WHERE f.contype = 'f' AND f.confrelid = 'engine.workloads'::regclass",
            &[],
        )
        .await
        .unwrap();
    for row in rows {
        let table: String = row.get(0);
        let kept = trash::BELONGINGS.contains(&table.as_str());
        let left = LEFT_BEHIND.iter().any(|(name, _)| *name == table);
        assert!(kept != left, "{table}: add it to trash::BELONGINGS or to LEFT_BEHIND");
    }
}

#[tokio::test]
async fn an_app_a_service_and_a_database_come_back_with_what_they_had() {
    let Some(mut client) = connect().await else { return };
    let kinds = [
        ("app", json!({"tags": ["shop"]}), "engine/x:1", "built"),
        (
            "service",
            json!({"strategy": "compose", "compose": {"text": "services: {}", "routes": []}}),
            "compose:1",
            "queued",
        ),
        ("database", json!({"database": {"engine": "postgres", "version": "18"}}), "pg@x", "built"),
    ];
    for (kind, spec, image, status) in kinds {
        let (id, set) = (unique(&kind[..1]), unique("s"));
        // As the API stores it: with every default.
        let spec: contract::model::Spec = serde_json::from_value(spec).unwrap();
        let spec = serde_json::to_value(spec).unwrap();
        client
            .execute(
                "INSERT INTO engine.workloads (id, spec, image, replicas) VALUES ($1, $2, $3, 1)",
                &[&id, &spec, &image],
            )
            .await
            .unwrap();
        let commit = "ab".repeat(20);
        client
            .execute(
                "INSERT INTO engine.releases (workload_id, status, image, source_ref)
                 VALUES ($1, 'live', $2, $3)",
                &[&id, &image, &commit],
            )
            .await
            .unwrap();
        fill(&client, &id, &set).await;
        if kind == "database" {
            run(
                &client,
                &format!(
                    "INSERT INTO engine.backup_schedules (workload_id, cron, keep)
                     VALUES ('{id}', '0 4 * * *', 5)"
                ),
            )
            .await;
        }
        let before = belongings(&client, &id).await;

        let entry = trash::delete_workload(&mut client, &id, "me").await.unwrap().unwrap();
        assert!(store::get_workload(&client, &id).await.unwrap().is_none());
        assert!(trash::delete_workload(&mut client, &id, "me").await.unwrap().is_none());
        assert!(store::images_to_keep(&client, 1).await.unwrap().contains(image));
        let found = trash::get(&client, entry).await.unwrap().unwrap();
        assert_eq!((found.kind.as_str(), found.days_left, found.taken), (kind, 7, false));
        assert_eq!((found.deleted_by.as_str(), found.reused), ("me", false));

        let done = trash::restore(&mut client, entry, &[], &found.spec).await.unwrap().unwrap();
        assert_eq!(done, trash::Restored { lost_sets: vec![], deploying: true });
        assert_eq!(belongings(&client, &id).await, before, "{kind}");
        let release = client
            .query_one(
                "SELECT status, image, source_ref FROM engine.releases WHERE workload_id = $1",
                &[&id],
            )
            .await
            .unwrap();
        assert_eq!(release.get::<_, &str>(0), status);
        let expected = (kind != "service").then_some(image);
        assert_eq!(release.get::<_, Option<&str>>(1), expected);
        assert_eq!(release.get::<_, Option<&str>>(2), Some(commit.as_str()));
        // The second click.
        assert!(trash::restore(&mut client, entry, &[], &found.spec).await.unwrap().is_none());
        store::delete_workload(&client, &id).await.unwrap();
        run(&client, &format!("DELETE FROM engine.env_sets WHERE name = '{set}'")).await;
        run(&client, &format!("DELETE FROM engine.projects WHERE name = '{set}'")).await;
    }
}

#[tokio::test]
async fn a_restore_that_fails_changes_nothing_and_the_entry_stays() {
    let Some(mut client) = connect().await else { return };
    let (id, set) = (unique("f"), unique("s"));
    let make = format!("INSERT INTO engine.workloads (id, replicas, image) VALUES ('{id}', 0, '')");
    run(&client, &make).await;
    fill(&client, &id, &set).await;
    let entry = trash::delete_workload(&mut client, &id, "me").await.unwrap().unwrap();
    let spec = trash::get(&client, entry).await.unwrap().unwrap().spec;

    run(&client, &make).await;
    assert!(trash::get(&client, entry).await.unwrap().unwrap().taken);
    let error = trash::restore(&mut client, entry, &[], &spec).await.unwrap_err();
    assert!(error.is_unique_violation());
    assert!(store::env_pairs(&client, &id).await.unwrap().is_empty(), "the new one is untouched");

    // The name was used again, and a shared set is gone meanwhile.
    store::delete_workload(&client, &id).await.unwrap();
    run(&client, &format!("DELETE FROM engine.env_sets WHERE name = '{set}'")).await;
    assert!(trash::get(&client, entry).await.unwrap().unwrap().reused);
    let done = trash::restore(&mut client, entry, &[], &spec).await.unwrap().unwrap();
    assert_eq!(done, trash::Restored { lost_sets: vec![set], deploying: false });
    assert_eq!(store::env_pairs(&client, &id).await.unwrap().len(), 1);
    store::delete_workload(&client, &id).await.unwrap();
}

#[tokio::test]
async fn after_seven_days_the_entry_is_gone_and_a_stopped_app_keeps_its_image() {
    let Some(mut client) = connect().await else { return };
    let (id, image) = (unique("e"), format!("engine/{}:1", unique("i")));
    let make =
        format!("INSERT INTO engine.workloads (id, replicas, image) VALUES ('{id}', 0, '{image}')");
    run(&client, &make).await;
    let entry = trash::delete_workload(&mut client, &id, "me").await.unwrap().unwrap();
    let spec = trash::get(&client, entry).await.unwrap().unwrap().spec;
    let done = trash::restore(&mut client, entry, &[], &spec).await.unwrap().unwrap();
    assert!(!done.deploying);
    let back = store::get_workload(&client, &id).await.unwrap().unwrap();
    assert!(back.current_release.is_some() && back.replicas == 0, "the start button works");

    let entry = trash::delete_workload(&mut client, &id, "me").await.unwrap().unwrap();
    run(&client, &format!("UPDATE engine.trash SET expires_at = now() WHERE id = {entry}")).await;
    assert!(trash::get(&client, entry).await.unwrap().is_none());
    assert!(trash::list(&client).await.unwrap().iter().all(|found| found.id != entry));
    assert!(trash::restore(&mut client, entry, &[], &spec).await.unwrap().is_none());
    assert!(!store::images_to_keep(&client, 1).await.unwrap().contains(&image));
    assert!(trash::purge_expired(&client).await.unwrap() >= 1);
    assert!(!trash::discard(&client, entry).await.unwrap());
}
