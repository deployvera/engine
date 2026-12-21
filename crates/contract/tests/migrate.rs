// SPDX-License-Identifier: AGPL-3.0-only
//! Runs against a real Postgres when `ENGINE_TEST_DATABASE_URL` is set (CI sets it).

use contract::model::Spec;
use contract::store::{self, NewWorkload};

#[tokio::test]
async fn migrate_is_idempotent_and_creates_the_contract_tables() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut client = contract::connect(&url).await.unwrap();
    assert_eq!(contract::migrate(&mut client).await.unwrap(), contract::SCHEMA_VERSION);
    assert_eq!(contract::migrate(&mut client).await.unwrap(), contract::SCHEMA_VERSION);
    contract::check(&client).await.unwrap();

    let tables = client
        .query(
            "SELECT table_name::text FROM information_schema.tables
             WHERE table_schema = 'engine' ORDER BY 1",
            &[],
        )
        .await
        .unwrap();
    let names: Vec<String> = tables.iter().map(|row| row.get(0)).collect();
    assert_eq!(
        names,
        [
            "api_tokens",
            "audit_log",
            "container_actions",
            "heartbeats",
            "host_topology",
            "instances",
            "nodes",
            "release_credentials",
            "releases",
            "routes",
            "schema_version",
            "workload_env",
            "workloads"
        ]
    );

    let columns = client
        .query(
            "SELECT column_name::text FROM information_schema.columns
             WHERE table_schema = 'engine' AND table_name = 'workloads'
               AND column_name IN ('sleep_after_secs', 'asleep', 'last_active_at') ORDER BY 1",
            &[],
        )
        .await
        .unwrap();
    let names: Vec<String> = columns.iter().map(|row| row.get(0)).collect();
    assert_eq!(names, ["asleep", "last_active_at", "sleep_after_secs"]);
}

#[tokio::test]
async fn shadow_releases_stay_out_of_deploys_history_and_retention() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut client = contract::connect(&url).await.unwrap();
    contract::migrate(&mut client).await.unwrap();

    let id = "shadow-store-test";
    let _ = client.execute("DELETE FROM engine.workloads WHERE id = $1", &[&id]).await;
    let new = NewWorkload {
        id: id.into(),
        source: None,
        port: Some(8080),
        hosts: vec![],
        spec: Spec::default(),
        replicas: 1,
        node_id: None,
    };
    store::create_workload(&client, &new).await.unwrap();
    client
        .execute(
            "INSERT INTO engine.releases (workload_id, status, image, log)
             VALUES ($1, 'superseded', 'engine/shadow-store-test:1', 'normal log')",
            &[&id],
        )
        .await
        .unwrap();
    // Newer shadow releases with an image and a log (worst case): they must not push the normal
    // release out of the newest-N windows, nor be offered for rollback.
    for n in 0..3 {
        client
            .execute(
                "INSERT INTO engine.releases (workload_id, status, kind, image, log)
                 VALUES ($1, 'shadowed', 'shadow', $2, 'shadow log')",
                &[&id, &format!("engine/shadow-store-test:s{n}")],
            )
            .await
            .unwrap();
    }
    let keep = store::images_to_keep(&client, 1).await.unwrap();
    assert!(keep.contains("engine/shadow-store-test:1"));
    assert!(!keep.iter().any(|image| image.starts_with("engine/shadow-store-test:s")));
    store::trim_release_logs(&client, 1).await.unwrap();
    let logs = client
        .query("SELECT log FROM engine.releases WHERE workload_id = $1 ORDER BY id", &[&id])
        .await
        .unwrap();
    let logs: Vec<String> = logs.iter().map(|row| row.get(0)).collect();
    assert_eq!(logs, ["normal log", "", "", "shadow log"]);
    let history = store::list_releases(&client, id, 10).await.unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].kind, "normal");
    assert!(store::rollback_target(&client, id, None).await.unwrap().is_some());
    let first_shadow: i64 = client
        .query_one(
            "SELECT min(id) FROM engine.releases WHERE kind = 'shadow' AND workload_id = $1",
            &[&id],
        )
        .await
        .unwrap()
        .get(0);
    assert!(store::rollback_target(&client, id, Some(first_shadow)).await.unwrap().is_none());

    // The database refuses a shadow release in a deploy state.
    let live = client
        .execute(
            "INSERT INTO engine.releases (workload_id, status, kind) VALUES ($1, 'live', 'shadow')",
            &[&id],
        )
        .await;
    assert!(live.is_err());
    let unknown = client
        .execute(
            "INSERT INTO engine.releases (workload_id, status, kind) VALUES ($1, 'queued', 'odd')",
            &[&id],
        )
        .await;
    assert!(unknown.is_err());

    // The queue limit: counts queued and building shadow builds engine-wide.
    let _ = client
        .execute("DELETE FROM engine.releases WHERE kind = 'shadow' AND status IN ('queued', 'building')", &[])
        .await;
    let first = store::enqueue_shadow(&client, id, Some("main"), None, 2).await.unwrap().unwrap();
    assert_eq!((first.kind.as_str(), first.status.as_str()), ("shadow", "queued"));
    assert_eq!(first.source_ref.as_deref(), Some("main"));
    assert!(store::enqueue_shadow(&client, id, None, None, 2).await.unwrap().is_some());
    assert!(store::enqueue_shadow(&client, id, None, None, 2).await.unwrap().is_none());
    assert!(store::enqueue_shadow(&client, id, None, None, 0).await.unwrap().is_none());

    assert!(store::delete_workload(&client, id).await.unwrap());
}

/// The queue reads (`status IN ('queued', ...)`) must not scan every release ever made.
#[tokio::test]
async fn open_releases_are_read_through_their_own_index() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut client = contract::connect(&url).await.unwrap();
    contract::migrate(&mut client).await.unwrap();
    let nonce =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let id = format!("i{nonce:x}");
    store::create_workload(
        &client,
        &NewWorkload {
            id: id.clone(),
            source: None,
            port: None,
            hosts: vec![],
            spec: Spec::default(),
            replicas: 0,
            node_id: None,
        },
    )
    .await
    .unwrap();
    // Twenty thousand finished releases and a few open ones, as after a long time in service.
    client
        .execute(
            "INSERT INTO engine.releases (workload_id, status)
             SELECT $1, 'superseded' FROM generate_series(1, 20000)",
            &[&id],
        )
        .await
        .unwrap();
    client
        .execute(
            "INSERT INTO engine.releases (workload_id, status) VALUES ($1, 'queued'), ($1, 'building')",
            &[&id],
        )
        .await
        .unwrap();
    client.batch_execute("ANALYZE engine.releases").await.unwrap();
    // The queries of work.rs and status.rs, as they are written there.
    for query in [
        "SELECT count(*) FILTER (WHERE status = 'queued'), count(*) FILTER (WHERE status = 'building')
         FROM engine.releases WHERE kind = 'normal' AND status IN ('queued', 'building')",
        "SELECT DISTINCT workload_id FROM engine.releases WHERE status IN ('queued', 'built')",
        "SELECT count(*) FROM engine.releases WHERE status = 'building'",
    ] {
        let plan = client.query(&format!("EXPLAIN {query}"), &[]).await.unwrap();
        let plan: Vec<String> = plan.iter().map(|row| row.get(0)).collect();
        let plan = plan.join("\n");
        assert!(plan.contains("releases_open_idx"), "{query}\n{plan}");
    }
    assert!(store::delete_workload(&client, &id).await.unwrap());
}

/// A repository token lives in its own table for at most an hour, never on the release.
#[tokio::test]
async fn a_shadow_token_is_kept_apart_expires_and_goes_with_its_release() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut client = contract::connect(&url).await.unwrap();
    contract::migrate(&mut client).await.unwrap();
    let nonce =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let id = format!("k{nonce:x}");
    let new = NewWorkload {
        id: id.clone(),
        source: None,
        port: None,
        hosts: vec![],
        spec: Spec::default(),
        replicas: 0,
        node_id: None,
    };
    store::create_workload(&client, &new).await.unwrap();

    const TOKEN: &str = "ghs_storetoken0123456789";
    let release = store::enqueue_shadow_with_token(&client, &id, None, None, Some(TOKEN), 1000)
        .await
        .unwrap()
        .unwrap();
    // Nothing the API or the admin page can read from a release carries it.
    let shown = serde_json::to_string(&store::get_release(&client, &id, release.id).await.unwrap())
        .unwrap();
    assert!(!shown.contains(TOKEN) && !serde_json::to_string(&release).unwrap().contains(TOKEN));
    let on_row: i64 = client
        .query_one(
            "SELECT count(*) FROM engine.releases WHERE id = $1 AND row(releases.*)::text LIKE '%' || $2 || '%'",
            &[&release.id, &TOKEN],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(on_row, 0);
    assert_eq!(store::git_token(&client, release.id).await.unwrap().as_deref(), Some(TOKEN));

    // Expired: not readable. Dropped: gone. Without a token: no row at all.
    client
        .execute(
            "UPDATE engine.release_credentials SET expires_at = now() - interval '1 second'
             WHERE release_id = $1",
            &[&release.id],
        )
        .await
        .unwrap();
    assert!(store::git_token(&client, release.id).await.unwrap().is_none());
    let plain = store::enqueue_shadow(&client, &id, None, None, 1000).await.unwrap().unwrap();
    assert!(store::git_token(&client, plain.id).await.unwrap().is_none());
    // The next token queued sweeps the expired one.
    let again = store::enqueue_shadow_with_token(&client, &id, None, None, Some(TOKEN), 1000)
        .await
        .unwrap()
        .unwrap();
    let rows: i64 = client
        .query_one(
            "SELECT count(*) FROM engine.release_credentials WHERE release_id = $1",
            &[&release.id],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(rows, 0);
    store::drop_git_token(&client, again.id).await.unwrap();
    assert!(store::git_token(&client, again.id).await.unwrap().is_none());

    // A skipped shadow release is allowed; a shadow release still cannot go live.
    let skipped = client
        .execute("UPDATE engine.releases SET status = 'skipped_busy' WHERE id = $1", &[&plain.id])
        .await;
    assert_eq!(skipped.unwrap(), 1);
    let live = client
        .execute("UPDATE engine.releases SET status = 'live' WHERE id = $1", &[&plain.id])
        .await;
    assert!(live.is_err());

    // Deleting the workload takes its releases and their tokens along.
    let held = store::enqueue_shadow_with_token(&client, &id, None, None, Some(TOKEN), 1000)
        .await
        .unwrap()
        .unwrap();
    assert!(store::delete_workload(&client, &id).await.unwrap());
    assert!(store::git_token(&client, held.id).await.unwrap().is_none());
}
