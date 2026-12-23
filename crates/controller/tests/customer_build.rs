// SPDX-License-Identifier: FSL-1.1-ALv2
//! Customer builds of private repositories and cancelled builds (real Postgres and Docker:
//! `ENGINE_TEST_DATABASE_URL` and `DOCKER_TESTS` set; CI sets both).
//!
//! 1. A release queued with a repository token clones with it; when the clone fails the release
//!    is `failed` and the token is in no release field, no log and no error, and its row is gone.
//! 2. A queued release and a running build can be cancelled: the status is `cancelled` and stays
//!    so, the running build is stopped, the build slot is free, and the next release goes live.

use builder::Tools;
use contract::model::{Health, Source, Spec};
use contract::store::{self, NewWorkload};
use controller::config::{Config, Policy};
use controller::runtime::{DockerRuntime, Runtime};
use std::future::Future;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};
use tokio::task::{LocalSet, spawn_local};
use tokio_postgres::Client;

const TOKEN: &str = "ghs_customertesttoken0123456789ab";
const SLOW_BUILD: &str = "FROM busybox\nRUN sleep 120 && mkdir /www && echo slow > /www/index.html\n\
                          CMD [\"sh\", \"-c\", \"exec httpd -f -p $PORT -h /www\"]\n";
const FAST_BUILD: &str = "FROM busybox\nRUN mkdir /www && echo fast > /www/index.html\n\
                          CMD [\"sh\", \"-c\", \"exec httpd -f -p $PORT -h /www\"]\n";

fn git(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
        .args(args)
        .current_dir(dir)
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?} failed");
}

fn commit(dir: &Path, dockerfile: &str) {
    std::fs::write(dir.join("Dockerfile"), dockerfile).unwrap();
    git(dir, &["add", "."]);
    git(dir, &["commit", "--quiet", "-m", "change"]);
}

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

async fn status_of(client: &Client, workload: &str, release: i64) -> String {
    store::get_release(client, workload, release).await.unwrap().unwrap().status
}

fn workload(id: &str, url: String, replicas: i32) -> NewWorkload {
    NewWorkload {
        id: id.to_owned(),
        source: Some(Source::Git {
            url,
            git_ref: Some("main".into()),
            base_directory: None,
            dockerfile: None,
        }),
        port: Some(8080),
        hosts: vec![format!("{id}.example.test")],
        spec: Spec {
            health: Health { interval_ms: 200, ..Health::default() },
            drain_seconds: 0,
            ..Spec::default()
        },
        replicas,
        node_id: None,
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_token_leaves_with_the_clone_and_a_cancelled_build_frees_its_slot() {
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
    let (private, slow) = (format!("c{nonce:x}"), format!("s{nonce:x}"));
    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "--quiet", "-b", "main"]);
    commit(repo.path(), SLOW_BUILD);
    // replicas 0 for the private one: nothing may start, only the clone is tried.
    store::create_workload(
        &client,
        &workload(&private, "https://127.0.0.1:9/private.git".into(), 0),
    )
    .await
    .unwrap();
    store::create_workload(
        &client,
        &workload(&slow, format!("file://{}", repo.path().display()), 1),
    )
    .await
    .unwrap();

    let work_dir = tempfile::tempdir().unwrap();
    let config = Config {
        database_url: url.clone(),
        work_dir: work_dir.path().to_path_buf(),
        build_concurrency: 1,
        resync: Duration::from_secs(2),
        // No address check: the private clone must reach the connection attempt to fail there.
        tools: Tools { allow_local_sources: true, ..Tools::default() },
        policy: Policy::default(),
    };
    let controller_runtime = DockerRuntime::connect().unwrap();
    let runtime = DockerRuntime::connect().unwrap();

    LocalSet::new()
        .run_until(async {
            let controller = spawn_local(async move {
                let result = controller::run(&config, &controller_runtime).await;
                eprintln!("the controller stopped: {result:?}");
            });

            // 1. The token is read for the clone, and gone with it.
            let release =
                store::enqueue_build_with_token(&client, &private, None, Some(TOKEN), None, false)
                    .await
                    .unwrap();
            assert_eq!(
                store::git_token(&client, release.id).await.unwrap().as_deref(),
                Some(TOKEN)
            );
            eventually("the private clone to fail", 90, || async {
                (status_of(&client, &private, release.id).await == "failed").then_some(())
            })
            .await;
            let failed = store::get_release(&client, &private, release.id).await.unwrap().unwrap();
            let shown = serde_json::to_string(&failed).unwrap();
            assert!(!shown.contains(TOKEN), "the token is in the release: {shown}");
            assert!(store::git_token(&client, release.id).await.unwrap().is_none());
            let rows: i64 = client
                .query_one(
                    "SELECT count(*) FROM engine.release_credentials WHERE release_id = $1",
                    &[&release.id],
                )
                .await
                .unwrap()
                .get(0);
            assert_eq!(rows, 0, "the token row outlived the clone");
            let leaked: i64 = client
                .query_one(
                    "SELECT count(*) FROM engine.releases WHERE row(releases.*)::text LIKE '%' || $1 || '%'",
                    &[&TOKEN],
                )
                .await
                .unwrap()
                .get(0);
            assert_eq!(leaked, 0);

            // 2. Cancel a queued release and a running build.
            let running = store::enqueue_build(&client, &slow, None).await.unwrap();
            eventually("the slow build to start", 60, || async {
                (status_of(&client, &slow, running.id).await == "building").then_some(())
            })
            .await;
            let queued = store::enqueue_build(&client, &slow, None).await.unwrap();
            assert_eq!(status_of(&client, &slow, queued.id).await, "queued");
            let cancelled = store::cancel_release(&client, &slow, queued.id).await.unwrap();
            assert_eq!(cancelled.unwrap().status, "cancelled");
            assert!(store::cancel_release(&client, &slow, queued.id).await.unwrap().is_none());

            let stopped_at = Instant::now();
            let cancelled = store::cancel_release(&client, &slow, running.id).await.unwrap();
            assert_eq!(cancelled.unwrap().status, "cancelled");
            // The controller notices within a few seconds and the next build can use the slot:
            // a fast build now goes live although the slow one would have run for two minutes.
            commit(repo.path(), FAST_BUILD);
            let next = store::enqueue_build(&client, &slow, None).await.unwrap();
            eventually("the next release to go live", 90, || async {
                (status_of(&client, &slow, next.id).await == "live").then_some(())
            })
            .await;
            assert!(stopped_at.elapsed() < Duration::from_secs(100));
            for release in [running.id, queued.id] {
                let kept = store::get_release(&client, &slow, release).await.unwrap().unwrap();
                assert_eq!(kept.status, "cancelled", "{:?}", (kept.error, kept.log));
                assert!(kept.image.is_none());
            }

            store::update_workload(
                &client,
                &slow,
                &store::WorkloadPatch { replicas: Some(0), ..Default::default() },
            )
            .await
            .unwrap();
            eventually("the workload to stop", 60, || async {
                let all = runtime.list().await.unwrap();
                all.iter().all(|instance| instance.workload != slow).then_some(())
            })
            .await;
            controller.abort();
        })
        .await;
    for id in [&private, &slow] {
        assert!(store::delete_workload(&client, id).await.unwrap());
        let listed = Command::new("docker")
            .args(["images", "--format", "{{.Repository}}:{{.Tag}}", &format!("engine/{id}")])
            .output()
            .unwrap();
        for image in String::from_utf8_lossy(&listed.stdout).lines() {
            let _ = Command::new("docker").args(["rmi", "--force", image]).status();
        }
    }
}
