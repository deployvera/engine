// SPDX-License-Identifier: FSL-1.1-ALv2
//! Retention queries against a real Postgres (`ENGINE_TEST_DATABASE_URL`; CI sets it): which images
//! survive cleanup, which release logs are emptied, which audit entries are purged.

use contract::model::Spec;
use contract::store::{self, NewWorkload};

#[tokio::test]
async fn cleanup_keeps_what_a_rollback_needs_and_drops_the_rest() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut client = contract::connect(&url).await.unwrap();
    contract::migrate(&mut client).await.unwrap();

    let id = "retention-test";
    let _ = client.execute("DELETE FROM engine.workloads WHERE id = $1", &[&id]).await;
    store::create_workload(
        &client,
        &NewWorkload {
            id: id.into(),
            source: None,
            port: Some(8080),
            hosts: vec![],
            spec: Spec::default(),
            replicas: 1,
            node_id: None,
        },
    )
    .await
    .unwrap();
    // Five releases, oldest first, each with an image and a log; the third and fourth share an
    // image (a rollback reuses the image of an older release).
    for (n, image) in [
        "engine/retention-test:1",
        "engine/retention-test:2",
        "engine/retention-test:3",
        "engine/retention-test:3",
        "engine/retention-test:5",
    ]
    .into_iter()
    .enumerate()
    {
        client
            .execute(
                "INSERT INTO engine.releases (workload_id, status, image, log)
                 VALUES ($1, 'superseded', $2, $3)",
                &[&id, &image, &format!("log {n}")],
            )
            .await
            .unwrap();
    }

    // A failed release is no rollback target: its image takes no place.
    client
        .execute(
            "INSERT INTO engine.releases (workload_id, status, image, log)
             VALUES ($1, 'failed', 'engine/retention-test:6', '')",
            &[&id],
        )
        .await
        .unwrap();
    // The newest three different images are 5, 3 and 2: the second release of 3 takes no place.
    let keep = store::images_to_keep(&client, 3).await.unwrap();
    for (n, kept) in [(1, false), (2, true), (3, true), (5, true), (6, false)] {
        assert_eq!(keep.contains(&format!("engine/retention-test:{n}")), kept, "image {n}");
    }
    client
        .execute("DELETE FROM engine.releases WHERE workload_id = $1 AND status = 'failed'", &[&id])
        .await
        .unwrap();

    // Logs: only the newest two keep theirs.
    store::trim_release_logs(&client, 2).await.unwrap();
    let rows = client
        .query("SELECT log FROM engine.releases WHERE workload_id = $1 ORDER BY id", &[&id])
        .await
        .unwrap();
    let logs: Vec<String> = rows.iter().map(|row| row.get(0)).collect();
    assert_eq!(logs, ["", "", "", "log 3", "log 4"]);
    assert_eq!(rows.len(), 5, "release rows stay; only their logs are emptied");

    // Audit: an old entry goes, a recent one stays.
    client
        .execute(
            "INSERT INTO engine.audit_log (at, actor, method, path, status)
             VALUES (now() - interval '400 days', 'retention-test', 'POST', '/old', 200),
                    (now(), 'retention-test', 'POST', '/new', 200)",
            &[],
        )
        .await
        .unwrap();
    store::purge_audit(&client, 365).await.unwrap();
    let rows = client
        .query("SELECT path FROM engine.audit_log WHERE actor = 'retention-test'", &[])
        .await
        .unwrap();
    let paths: Vec<String> = rows.iter().map(|row| row.get(0)).collect();
    assert_eq!(paths, ["/new"]);

    client
        .execute("DELETE FROM engine.audit_log WHERE actor = 'retention-test'", &[])
        .await
        .unwrap();
    client.execute("DELETE FROM engine.workloads WHERE id = $1", &[&id]).await.unwrap();
}

#[tokio::test]
async fn compose_restarts_do_not_push_an_earlier_version_out() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut client = contract::connect(&url).await.unwrap();
    contract::migrate(&mut client).await.unwrap();
    let id = "compose-retention-test";
    store::delete_workload(&client, id).await.unwrap();
    client
        .execute("INSERT INTO engine.workloads (id, image) VALUES ($1, 'compose:b')", &[&id])
        .await
        .unwrap();
    for version in ["a", "b", "b", "b"] {
        let compose = serde_json::json!({
            "checkout": version, "images": { "web": { "ref": format!("{id}-web:{version}") } }
        });
        client
            .execute(
                "INSERT INTO engine.releases (workload_id, status, image, compose)
                 VALUES ($1, 'superseded', $2, $3)",
                &[&id, &format!("compose:{version}"), &compose],
            )
            .await
            .unwrap();
    }
    let (images, checkouts) = store::compose_to_keep(&client, 2).await.unwrap();
    for version in ["a", "b"] {
        assert!(images.contains(&format!("{id}-web:{version}")), "{version}");
        assert!(checkouts.contains(&(id.to_owned(), version.to_owned())), "{version}");
    }
    // Going back skips the restarts of what runs now.
    let target = store::rollback_target(&client, id, None).await.unwrap().unwrap();
    assert_eq!(target.image.as_deref(), Some("compose:a"));

    // A route goes with its workload, and cannot be written for one that is gone.
    let route = "INSERT INTO engine.routes (host, upstreams, workload_id)
                 VALUES ('compose-retention.example.test', ARRAY['127.0.0.1:9'], $1)";
    client.execute(route, &[&id]).await.unwrap();
    assert!(store::delete_workload(&client, id).await.unwrap());
    assert!(client.execute(route, &[&id]).await.is_err());
    let left: i64 = client
        .query_one("SELECT count(*) FROM engine.routes WHERE workload_id = $1", &[&id])
        .await
        .unwrap()
        .get(0);
    assert_eq!(left, 0);
}
