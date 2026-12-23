// SPDX-License-Identifier: FSL-1.1-ALv2
//! The traffic collector against a real Postgres (`ENGINE_TEST_DATABASE_URL`): datagrams become one
//! row per workload and hour, a restart adds to it, and a change of `spec.edge` is announced.

use contract::model::{Edge, Spec};
use contract::store::{self, NewWorkload, WorkloadPatch};
use std::time::Duration;

#[tokio::test]
async fn traffic_is_stored_per_hour_and_edge_changes_reach_the_edge() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let (mut db, mut notified) = contract::listen(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    let nonce =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let id = format!("t{:x}", nonce & 0xffff_ffff_ffff);
    let host = format!("{id}.traffic.example");
    let new = NewWorkload {
        id: id.clone(),
        source: None,
        port: Some(8080),
        hosts: vec![host.clone()],
        spec: Spec::default(),
        replicas: 1,
        node_id: None,
    };
    store::create_workload(&db, &new).await.unwrap();
    db.execute(
        "INSERT INTO engine.routes (host, upstreams, workload_id)
         VALUES ($1, ARRAY['127.0.0.1:9']::text[], $2)",
        &[&host, &id],
    )
    .await
    .unwrap();

    let line = format!(
        r#"{{"request":{{"host":"{host}","uri":"/a"}},"status":500,"duration":0.02,"size":3}}"#
    );
    let stored = "SELECT (data->>'requests')::bigint FROM engine.traffic WHERE workload_id = $1";
    // Twice, as before and after a restart of the edge.
    for total in [1_i64, 2] {
        let collector =
            edge::traffic::Collector::bind("127.0.0.1:0".parse().unwrap()).await.unwrap();
        collector.flush(&db).await.unwrap(); // learns the hosts
        let caddy = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        caddy.send_to(line.as_bytes(), collector.addr()).await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        collector.flush(&db).await.unwrap();
        let rows = db.query(stored, &[&id]).await.unwrap();
        let sum: i64 = rows.iter().map(|row| row.get::<_, i64>(0)).sum();
        assert_eq!(sum, total);
    }

    db.batch_execute("LISTEN engine_routes").await.unwrap();
    while notified.try_recv().is_ok() {}
    let patch = WorkloadPatch {
        spec: Some(Spec { edge: Edge { noindex: true, ..Edge::default() }, ..Spec::default() }),
        ..WorkloadPatch::default()
    };
    store::update_workload(&db, &id, &patch).await.unwrap();
    let got = tokio::time::timeout(Duration::from_secs(5), notified.recv()).await;
    assert!(got.is_ok(), "no engine_routes notification for a change of spec.edge");

    store::delete_workload(&db, &id).await.unwrap();
    assert!(db.query(stored, &[&id]).await.unwrap().is_empty());
}
