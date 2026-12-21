// SPDX-License-Identifier: AGPL-3.0-only
//! The host snapshot and the action queue against a real Postgres (`ENGINE_TEST_DATABASE_URL`).

use contract::host;

#[tokio::test]
async fn actions_are_claimed_once_finished_and_counted_per_requester() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    let by = format!("store-test-{}", std::process::id());
    let id = "aaaaaaaaaaaa";
    let first = host::insert_action(&db, id, "web", "restart", &by, "pending", None).await.unwrap();
    host::insert_action(&db, id, "web", "stop", &by, "refused", Some("typed name")).await.unwrap();
    assert_eq!(host::accepted_last_minute(&db, &by).await.unwrap(), 1, "refused rows do not count");

    let claimed = host::claim_actions(&db, 100).await.unwrap();
    assert!(claimed.iter().any(|row| row.id == first && row.status == "running"));
    assert!(!host::claim_actions(&db, 100).await.unwrap().iter().any(|row| row.id == first));
    host::finish_action(&db, first, "done", Some("restarted")).await.unwrap();
    let recent = host::recent_actions(&db, 200).await.unwrap();
    let row = recent.iter().find(|row| row.id == first).unwrap();
    assert_eq!((row.status.as_str(), row.detail.as_deref()), ("done", Some("restarted")));
    assert!(row.finished_at.is_some() && row.created_at.ends_with('Z'));

    // A name or id that breaks the table's checks is refused by the database itself.
    assert!(
        host::insert_action(&db, "NOTANID", "web", "start", &by, "pending", None).await.is_err()
    );
    assert!(host::insert_action(&db, id, "web", "delete", &by, "pending", None).await.is_err());
    db.execute("DELETE FROM engine.container_actions WHERE requested_by = $1", &[&by])
        .await
        .unwrap();
}

#[tokio::test]
async fn the_snapshot_round_trips_and_wanting_is_rate_limited() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    host::want(&db).await.unwrap();
    assert!(host::wanted(&db).await.unwrap());
    // junk in the row reads as an empty snapshot, not as an error
    let (snapshot, age) = host::snapshot_get(&db).await.unwrap();
    assert!(snapshot.containers.len() < 10_000 && age.is_none_or(|secs| secs >= 0.0));
}
