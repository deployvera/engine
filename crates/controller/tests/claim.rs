// SPDX-License-Identifier: AGPL-3.0-only
//! A build claim records who took the release and how often (`ENGINE_TEST_DATABASE_URL`; CI sets it).

use contract::model::Spec;
use contract::store::{self, NewWorkload};

#[tokio::test]
async fn claiming_a_build_records_the_claimant_and_counts_the_attempt() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut client = contract::connect(&url).await.unwrap();
    contract::migrate(&mut client).await.unwrap();
    let nonce =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let id = format!("c{nonce:x}");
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
    let release = store::enqueue_build(&client, &id, None).await.unwrap();

    assert!(controller::work::claim_build(&client, release.id).await.unwrap());
    let row = client
        .query_one(
            "SELECT status, claimed_by, claimed_at IS NOT NULL, attempts, lease_expires_at IS NULL
             FROM engine.releases WHERE id = $1",
            &[&release.id],
        )
        .await
        .unwrap();
    assert_eq!(row.get::<_, String>(0), "building");
    assert_eq!(row.get::<_, String>(1), "controller:local");
    assert!(row.get::<_, bool>(2));
    assert_eq!(row.get::<_, i32>(3), 1);
    assert!(row.get::<_, bool>(4), "no lease is kept yet");

    // A second claim of the same release (or of a cancelled one) changes nothing.
    assert!(!controller::work::claim_build(&client, release.id).await.unwrap());
    let attempts: i32 = client
        .query_one("SELECT attempts FROM engine.releases WHERE id = $1", &[&release.id])
        .await
        .unwrap()
        .get(0);
    assert_eq!(attempts, 1);
    assert!(store::delete_workload(&client, &id).await.unwrap());
}
