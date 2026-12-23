// SPDX-License-Identifier: FSL-1.1-ALv2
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
            "admin_copy",
            "admin_sessions",
            "api_tokens",
            "audit_log",
            "backup_copies",
            "backup_schedules",
            "backup_target",
            "compose_purge",
            "container_actions",
            "coolify_import",
            "coolify_inventory",
            "database_backups",
            "database_jobs",
            "database_restores",
            "env_locks",
            "env_set_vars",
            "env_sets",
            "git_access",
            "heartbeats",
            "host_topology",
            "instances",
            "node_requests",
            "nodes",
            "notifications",
            "notify_channels",
            "notify_mutes",
            "preview_env",
            "previews",
            "projects",
            "push_deliveries",
            "push_deploy",
            "registry_credentials",
            "release_credentials",
            "releases",
            "routes",
            "scheduled_tasks",
            "schema_version",
            "service_files",
            "task_runs",
            "traffic",
            "trash",
            "usage_samples",
            "vpn_releases",
            "workload_env",
            "workload_env_sets",
            "workload_events",
            "workload_projects",
            "workloads"
        ]
    );

    let compose: i64 = client
        .query_one(
            "SELECT count(*) FROM information_schema.columns WHERE table_schema = 'engine'
               AND table_name = 'releases' AND column_name = 'compose'",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(compose, 1, "contract 13 adds releases.compose");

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
    let first =
        store::enqueue_shadow(&mut client, id, Some("main"), None, 2).await.unwrap().unwrap();
    assert_eq!((first.kind.as_str(), first.status.as_str()), ("shadow", "queued"));
    assert_eq!(first.source_ref.as_deref(), Some("main"));
    assert!(store::enqueue_shadow(&mut client, id, None, None, 2).await.unwrap().is_some());
    assert!(store::enqueue_shadow(&mut client, id, None, None, 2).await.unwrap().is_none());
    assert!(store::enqueue_shadow(&mut client, id, None, None, 0).await.unwrap().is_none());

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

/// Contract 14: the node record, the release ledger and the idempotency index (docs/schema.md).
#[tokio::test]
async fn the_node_record_and_release_ledger_exist_and_round_trip() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut client = contract::connect(&url).await.unwrap();
    contract::migrate(&mut client).await.unwrap();

    // The controller and the disk guard refresh capacity and `last_seen_at` of this row, so only
    // what nothing writes is asserted here.
    let local = client
        .query_one(
            "SELECT address, draining, roles, memory_mb FROM engine.nodes WHERE id = 'local'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(local.get::<_, String>(0), "127.0.0.1");
    assert!(!local.get::<_, bool>(1));
    assert_eq!(local.get::<_, Vec<String>>(2), ["control", "run", "build", "edge"]);
    assert_eq!(local.get::<_, Option<i32>>(3), None);

    let nonce =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let id = format!("l{nonce:x}");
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
    let first = store::enqueue_build_with_token(&client, &id, None, None, Some("req-1"), false)
        .await
        .unwrap();
    assert_eq!((first.attempts, first.image_digest.as_deref()), (0, None));
    client
        .execute(
            "UPDATE engine.releases SET image_digest = 'sha256:abc', image_bytes = 42,
                 built_node_id = 'local', image_purged_at = now() WHERE id = $1",
            &[&first.id],
        )
        .await
        .unwrap();
    let read = store::get_release(&client, &id, first.id).await.unwrap().unwrap();
    assert_eq!(read.image_digest.as_deref(), Some("sha256:abc"));
    assert_eq!((read.image_bytes, read.built_node_id.as_deref()), (Some(42), Some("local")));
    assert!(read.image_purged_at.is_some());

    // The key is unique per workload; releases without one are not limited.
    let again =
        store::enqueue_build_with_token(&client, &id, None, None, Some("req-1"), false).await;
    assert!(again.unwrap_err().is_unique_violation());
    let found = store::release_by_request_id(&client, &id, "req-1").await.unwrap();
    assert_eq!(found.map(|release| release.id), Some(first.id));
    assert!(store::release_by_request_id(&client, &id, "req-2").await.unwrap().is_none());
    store::enqueue_build(&client, &id, None).await.unwrap();
    store::enqueue_build(&client, &id, None).await.unwrap();
    assert!(store::delete_workload(&client, &id).await.unwrap());
}

/// Disk guard (docs/multi-node.md, section 7): a pruned image is marked on every release that
/// points at it, and a rollback is never offered such a release.
#[tokio::test]
async fn pruned_images_are_marked_and_a_rollback_skips_them() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut client = contract::connect(&url).await.unwrap();
    contract::migrate(&mut client).await.unwrap();
    let nonce =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let id = format!("p{nonce:x}");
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
    let tag = |n: u32| format!("engine/{id}:{n}");
    let mut ids = Vec::new();
    for (n, status) in [(1, "superseded"), (2, "superseded"), (3, "live")] {
        let row = client
            .query_one(
                "INSERT INTO engine.releases (workload_id, status, image) VALUES ($1, $2, $3)
                 RETURNING id",
                &[&id, &status, &tag(n)],
            )
            .await
            .unwrap();
        ids.push(row.get::<_, i64>(0));
    }
    // A rollback release re-uses the tag of the release it copied.
    let copy = store::enqueue_image(&client, &id, &tag(1), "rollback of 1").await.unwrap();
    let target = |requested| store::rollback_target(&client, &id, requested);
    assert_eq!(target(None).await.unwrap().map(|r| r.id), Some(ids[1]));

    // The pruner removed image 2: the default target moves on to the next one.
    assert_eq!(store::mark_images_purged(&client, &[tag(2)]).await.unwrap(), 1);
    assert_eq!(target(None).await.unwrap().map(|r| r.id), Some(ids[0]));
    assert!(target(Some(ids[1])).await.unwrap().is_none(), "asking for it by number fails too");
    let marked = store::get_release(&client, &id, ids[1]).await.unwrap().unwrap();
    assert!(marked.image_purged_at.is_some());
    // Marking again, and marking an unknown tag, changes nothing.
    assert_eq!(
        store::mark_images_purged(&client, &[tag(2), "engine/none:1".into()]).await.unwrap(),
        0
    );

    // Image 1 goes too, and so does the rollback release that shares its tag: nothing is left.
    assert_eq!(store::mark_images_purged(&client, &[tag(1)]).await.unwrap(), 2);
    assert!(
        store::get_release(&client, &id, copy.id).await.unwrap().unwrap().image_purged_at.is_some()
    );
    assert!(target(None).await.unwrap().is_none());
    // The live release is still a valid explicit target (its image is never pruned).
    assert_eq!(target(Some(ids[2])).await.unwrap().map(|r| r.id), Some(ids[2]));

    // The node row takes a disk reading, and unknown (None) when it could not be measured.
    assert!(store::touch_node(&client, "local", Some(200), Some(50)).await.unwrap());
    let node = client
        .query_one(
            "SELECT disk_total_bytes, disk_free_bytes, last_seen_at IS NOT NULL
             FROM engine.nodes WHERE id = 'local'",
            &[],
        )
        .await
        .unwrap();
    assert_eq!(
        (node.get::<_, Option<i64>>(0), node.get::<_, Option<i64>>(1)),
        (Some(200), Some(50))
    );
    assert!(node.get::<_, bool>(2));
    assert!(store::touch_node(&client, "local", None, None).await.unwrap());
    assert!(!store::touch_node(&client, "no-such-node", None, None).await.unwrap());
    assert!(store::delete_workload(&client, &id).await.unwrap());
}

/// Contract 15 on a database left at version 14, as an installation that upgrades has it.
#[tokio::test]
async fn version_fourteen_upgrades_to_the_coolify_inventory() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let admin = contract::connect(&url).await.unwrap();
    let name = format!("upgrade_{}", std::process::id());
    admin.batch_execute(&format!("DROP DATABASE IF EXISTS {name}")).await.unwrap();
    admin.batch_execute(&format!("CREATE DATABASE {name}")).await.unwrap();
    let (base, query) = url.split_once('?').map_or((url.as_str(), ""), |(b, q)| (b, q));
    let (server, _) = base.rsplit_once('/').unwrap();
    let separator = if query.is_empty() { "" } else { "?" };
    let mut client =
        contract::connect(&format!("{server}/{name}{separator}{query}")).await.unwrap();

    client
        .batch_execute(
            "CREATE SCHEMA engine;
             CREATE TABLE engine.schema_version (
                 version    integer PRIMARY KEY,
                 applied_at timestamptz NOT NULL DEFAULT now());",
        )
        .await
        .unwrap();
    let mut files: Vec<_> = std::fs::read_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/schema"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect();
    files.sort();
    // 12 is left out: a version below the newest one that landed later is applied as well.
    for (version, file) in (1..=14_i32).zip(&files).filter(|(version, _)| *version != 12) {
        client.batch_execute(&std::fs::read_to_string(file).unwrap()).await.unwrap();
        client
            .execute("INSERT INTO engine.schema_version (version) VALUES ($1)", &[&version])
            .await
            .unwrap();
    }

    assert_eq!(contract::migrate(&mut client).await.unwrap(), contract::SCHEMA_VERSION);
    client.query("SELECT 1 FROM engine.coolify_import", &[]).await.unwrap();
    assert!(contract::host::coolify_get(&client).await.unwrap().is_none());
    for n in [1, 2] {
        contract::host::coolify_put(&client, &serde_json::json!({ "n": n })).await.unwrap();
    }
    let (data, age) = contract::host::coolify_get(&client).await.unwrap().unwrap();
    assert_eq!(data["n"], 2, "one row, replaced");
    assert!((0.0..60.0).contains(&age));
    drop(client);
    admin.batch_execute(&format!("DROP DATABASE {name} WITH (FORCE)")).await.unwrap();
}

/// Behind a long transaction the migration gives up, so that the engine's queries do not queue
/// behind it.
#[tokio::test]
async fn a_migration_that_cannot_get_its_lock_gives_up() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let admin = contract::connect(&url).await.unwrap();
    let name = format!("engine_lock_{}", std::process::id());
    admin.batch_execute(&format!("CREATE DATABASE {name}")).await.unwrap();
    let (server, _) = url.rsplit_once('/').unwrap();
    let url = format!("{server}/{name}");
    let holder = contract::connect(&url).await.unwrap();
    let mut client = contract::connect(&url).await.unwrap();
    contract::migrate(&mut client).await.unwrap();
    holder.batch_execute("BEGIN; LOCK TABLE engine.schema_version").await.unwrap();
    let waited = tokio::time::timeout(std::time::Duration::from_secs(20), async {
        contract::migrate(&mut client).await.unwrap_err()
    });
    let error = waited.await.expect("it gives up");
    assert_eq!(error.code(), Some(&tokio_postgres::error::SqlState::LOCK_NOT_AVAILABLE));
    holder.batch_execute("ROLLBACK").await.unwrap();
    contract::migrate(&mut client).await.unwrap();
}
