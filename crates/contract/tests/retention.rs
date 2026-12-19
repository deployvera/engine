// SPDX-License-Identifier: AGPL-3.0-only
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

    // The newest three releases are 3, 3 (rollback) and 5: images 3 and 5 survive, 1 and 2 do not.
    let keep = store::images_to_keep(&client, 3).await.unwrap();
    assert!(keep.contains("engine/retention-test:3") && keep.contains("engine/retention-test:5"));
    assert!(!keep.contains("engine/retention-test:1") && !keep.contains("engine/retention-test:2"));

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
