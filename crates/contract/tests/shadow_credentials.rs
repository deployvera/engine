// SPDX-License-Identifier: FSL-1.1-ALv2
//! Runs against a real Postgres when `ENGINE_TEST_DATABASE_URL` is set (CI sets it). Its own test
//! binary: it queues shadow releases, which would count against the queue-limit test in `migrate.rs`.

use contract::model::Spec;
use contract::store::{self, NewWorkload};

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
    let release = store::enqueue_shadow_with_token(&mut client, &id, None, None, Some(TOKEN), 1000)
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
    let plain = store::enqueue_shadow(&mut client, &id, None, None, 1000).await.unwrap().unwrap();
    assert!(store::git_token(&client, plain.id).await.unwrap().is_none());
    // The next token queued sweeps the expired one.
    let again = store::enqueue_shadow_with_token(&mut client, &id, None, None, Some(TOKEN), 1000)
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
    let held = store::enqueue_shadow_with_token(&mut client, &id, None, None, Some(TOKEN), 1000)
        .await
        .unwrap()
        .unwrap();
    assert!(store::delete_workload(&client, &id).await.unwrap());
    assert!(store::git_token(&client, held.id).await.unwrap().is_none());
}
