// SPDX-License-Identifier: AGPL-3.0-only
//! The controller's loop and its jobs share one database connection, and Postgres answers a
//! connection in order. A job whose rows nobody collects holds up every answer behind it. The loop
//! must therefore keep polling the jobs while it waits for its own queries (`alongside`); this
//! test shows the stall without it and the way out with it (`ENGINE_TEST_DATABASE_URL` set).

use controller::{Job, alongside};
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use std::time::Duration;

const BIG: &str = "SELECT g, repeat('x', 1000) FROM generate_series(1, 2000) g";

#[tokio::test(flavor = "current_thread")]
async fn a_job_nobody_polls_blocks_the_loops_own_query_unless_the_loop_polls_jobs() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let client = contract::connect(&url).await.unwrap();
    let mut jobs: FuturesUnordered<Job<'_>> = FuturesUnordered::new();
    // A job that reads its rows slowly, as a job does between its other awaits.
    jobs.push(Box::pin(async {
        let rows = client.query_raw(BIG, std::iter::empty::<&str>()).await.unwrap();
        tokio::pin!(rows);
        let mut count = 0;
        while let Some(row) = rows.next().await {
            row.unwrap();
            count += 1;
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        (format!("{count} rows"), false)
    }));
    // Let the job start its query and read the first part of the answer, then stop polling it:
    // what the loop does while it awaits something itself.
    let _ = tokio::time::timeout(Duration::from_millis(100), jobs.next()).await;

    let alone =
        tokio::time::timeout(Duration::from_secs(2), client.query_one("SELECT 1", &[])).await;
    assert!(alone.is_err(), "the loop's query was answered although a job holds the connection");

    let mut ended = Vec::new();
    let together = tokio::time::timeout(
        Duration::from_secs(60),
        alongside(&mut jobs, &mut ended, client.query_one("SELECT 2::int", &[])),
    )
    .await
    .expect("the loop's query was never answered")
    .unwrap();
    assert_eq!(together.get::<_, i32>(0), 2);
    // The job was polled meanwhile; it may have finished already or finish now.
    if ended.is_empty() {
        let (_, converged) = jobs.next().await.unwrap();
        assert!(!converged);
    }
}
