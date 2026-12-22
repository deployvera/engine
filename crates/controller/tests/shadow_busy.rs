// SPDX-License-Identifier: FSL-1.1-ALv2
//! Shadow builds stay out of the way and keep a repository token to themselves (real Postgres and
//! Docker: `ENGINE_TEST_DATABASE_URL` and `DOCKER_TESTS` set; CI sets both).
//!
//! 1. While a customer build is building, a shadow build is not started: it ends as
//!    `skipped_busy` (reason `customer_build`), with nothing built, no container and no route.
//! 2. A shadow build of a private repository takes its token from `engine.release_credentials`;
//!    when the clone fails the release is `failed` with the class `clone`, and the token is in no
//!    release field, no log and no error, and its row is gone.

use contract::model::{Source, Spec};
use contract::store::{self, NewWorkload};
use controller::config::{Config, Policy};
use controller::runtime::{DockerRuntime, Runtime};
use std::future::Future;
use std::time::{Duration, Instant};
use tokio::task::{LocalSet, spawn_local};

const TOKEN: &str = "ghs_busytesttoken9876543210abcdef";

async fn eventually<T, F, Fut>(what: &str, seconds: u64, mut check: F) -> T
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    let deadline = Instant::now() + Duration::from_secs(seconds);
    loop {
        if let Some(found) = check().await {
            return found;
        }
        assert!(Instant::now() < deadline, "timed out waiting for: {what}");
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_busy_host_skips_shadow_builds_and_a_token_never_leaves_its_row() {
    let (Ok(url), Ok(_)) =
        (std::env::var("ENGINE_TEST_DATABASE_URL"), std::env::var("DOCKER_TESTS"))
    else {
        eprintln!("ENGINE_TEST_DATABASE_URL or DOCKER_TESTS not set, skipped");
        return;
    };
    let mut client = contract::connect(&url).await.unwrap();
    contract::migrate(&mut client).await.unwrap();
    let nonce =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let (id, busy) = (format!("t{nonce:x}"), format!("b{nonce:x}"));
    for (workload, source) in [
        (
            &id,
            Some(Source::Git {
                url: "https://127.0.0.1:9/private.git".into(),
                git_ref: None,
                base_directory: None,
                dockerfile: None,
            }),
        ),
        (&busy, None),
    ] {
        let new = NewWorkload {
            id: workload.clone(),
            source,
            port: None,
            hosts: vec![],
            spec: Spec::default(),
            replicas: 0,
            node_id: None,
        };
        store::create_workload(&client, &new).await.unwrap();
    }
    let work_dir = tempfile::tempdir().unwrap();
    let config = Config {
        database_url: url.clone(),
        work_dir: work_dir.path().to_path_buf(),
        build_concurrency: 1,
        resync: Duration::from_secs(2),
        // No address check: the clone must reach the connection attempt to fail there.
        tools: builder::Tools { allow_local_sources: true, ..builder::Tools::default() },
        policy: Policy::default(),
    };
    let controller_runtime = DockerRuntime::connect().unwrap();
    let runtime = DockerRuntime::connect().unwrap();
    let status = |release: i64| {
        let (client, id) = (&client, id.clone());
        async move { store::get_release(client, &id, release).await.unwrap().unwrap() }
    };

    LocalSet::new()
        .run_until(async {
            let controller = spawn_local(async move {
                let result = controller::run(&config, &controller_runtime).await;
                eprintln!("the controller stopped: {result:?}");
            });
            tokio::time::sleep(Duration::from_secs(3)).await; // past the start-up cleanup

            // 1. A customer build is building elsewhere: the shadow build is skipped.
            client
                .execute(
                    "INSERT INTO engine.releases (workload_id, status) VALUES ($1, 'building')",
                    &[&busy],
                )
                .await
                .unwrap();
            let skipped = store::enqueue_shadow_with_token(
                &mut contract::connect(&url).await.unwrap(),
                &id,
                None,
                None,
                Some(TOKEN),
                3,
            )
            .await
            .unwrap()
            .unwrap();
            eventually("the shadow build to be skipped", 60, || async {
                (status(skipped.id).await.status == "skipped_busy").then_some(())
            })
            .await;
            let done = status(skipped.id).await;
            assert_eq!(done.build_stats.as_ref().unwrap()["reason"], "customer_build");
            assert!(done.image.is_none() && done.finished_at.is_some());
            assert!(!done.log.as_deref().unwrap().contains("commit "), "nothing was fetched");
            let routes: i64 = client
                .query_one("SELECT count(*) FROM engine.routes WHERE workload_id = $1", &[&id])
                .await
                .unwrap()
                .get(0);
            assert_eq!(routes, 0);
            let all = runtime.list().await.unwrap();
            assert!(all.iter().all(|instance| instance.workload != id), "a container was started");
            assert!(store::git_token(&client, skipped.id).await.unwrap().is_none());

            // 2. The host is free again: the clone fails, and the token stays out of the record.
            client
                .execute(
                    "UPDATE engine.releases SET status = 'failed' WHERE workload_id = $1",
                    &[&busy],
                )
                .await
                .unwrap();
            let private = store::enqueue_shadow_with_token(
                &mut contract::connect(&url).await.unwrap(),
                &id,
                None,
                None,
                Some(TOKEN),
                3,
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(
                store::git_token(&client, private.id).await.unwrap().as_deref(),
                Some(TOKEN)
            );
            eventually("the private clone to fail", 60, || async {
                (status(private.id).await.status == "failed").then_some(())
            })
            .await;
            let failed = status(private.id).await;
            assert_eq!(failed.build_stats.as_ref().unwrap()["error_class"], "clone");
            let stored = serde_json::to_string(&failed).unwrap();
            assert!(!stored.contains(TOKEN), "the token is in the release: {stored}");
            assert!(!stored.contains("x-access-token"));
            assert!(store::git_token(&client, private.id).await.unwrap().is_none());
            let rows: i64 = client
                .query_one(
                    "SELECT count(*) FROM engine.release_credentials WHERE release_id = $1",
                    &[&private.id],
                )
                .await
                .unwrap()
                .get(0);
            assert_eq!(rows, 0, "the token row outlived the release");

            controller.abort();
        })
        .await;
    for workload in [&id, &busy] {
        assert!(store::delete_workload(&client, workload).await.unwrap());
    }
}
