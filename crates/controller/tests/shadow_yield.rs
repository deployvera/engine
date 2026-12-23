// SPDX-License-Identifier: FSL-1.1-ALv2
//! A running shadow build gives way to a customer build (real Postgres and Docker:
//! `ENGINE_TEST_DATABASE_URL` and `DOCKER_TESTS` set; CI sets both): the shadow build is stopped
//! and queued again, the customer build starts within seconds and goes live, and the shadow build
//! only runs again afterwards.

use builder::Tools;
use contract::model::{Health, Source, Spec};
use contract::store::{self, NewWorkload};
use controller::config::Config;
use controller::runtime::{DockerRuntime, Runtime};
use std::future::Future;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};
use tokio::task::{LocalSet, spawn_local};
use tokio_postgres::Client;

/// A build with one slow step, so that it is still running when the customer build arrives.
const SLOW_BUILD: &str = "FROM busybox\nRUN sleep 30 && mkdir /www && echo slow > /www/index.html\n\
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

async fn wait_for_status(client: &Client, workload: &str, release: i64, wanted: &str) {
    eventually(&format!("release {release} to be {wanted}"), 240, || async {
        let found = store::get_release(client, workload, release).await.unwrap()?;
        assert!(
            found.status == wanted || !["failed", "cancelled"].contains(&found.status.as_str()),
            "release {release} ended as {}, wanted {wanted}: {:?}",
            found.status,
            (found.error, found.log)
        );
        (found.status == wanted).then_some(())
    })
    .await;
}

async fn status_of(client: &Client, workload: &str, release: i64) -> String {
    store::get_release(client, workload, release).await.unwrap().unwrap().status
}

#[tokio::test(flavor = "current_thread")]
async fn a_running_shadow_build_gives_way_to_a_customer_build() {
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
    let id = format!("y{nonce:x}");
    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "--quiet", "-b", "main"]);
    // Its own step each time: a cached one would not be slow.
    commit(repo.path(), &SLOW_BUILD.replace("echo slow", &format!("echo {nonce}")));
    let spec = Spec {
        health: Health {
            path: "/".into(),
            timeout_seconds: 60,
            interval_ms: 200,
            ..Health::default()
        },
        drain_seconds: 0,
        ..Spec::default()
    };
    store::create_workload(
        &client,
        &NewWorkload {
            id: id.clone(),
            source: Some(Source::Git {
                url: format!("file://{}", repo.path().display()),
                git_ref: Some("main".into()),
                base_directory: None,
                dockerfile: None,
            }),
            port: Some(8080),
            hosts: vec![format!("{id}.example.test")],
            spec,
            replicas: 1,
            node_id: None,
        },
    )
    .await
    .unwrap();

    let work_dir = tempfile::tempdir().unwrap();
    let config = Config {
        database_url: url.clone(),
        work_dir: work_dir.path().to_path_buf(),
        build_concurrency: 1,
        resync: Duration::from_secs(2),
        tools: Tools { allow_local_sources: true, ..Tools::default() },
        policy: controller::config::Policy::default(),
    };
    let controller_runtime = DockerRuntime::connect().unwrap();
    let runtime = DockerRuntime::connect().unwrap();

    LocalSet::new()
        .run_until(async {
            let controller = spawn_local(async move {
                let result = controller::run(&config, &controller_runtime).await;
                eprintln!("the controller stopped: {result:?}");
            });

            let shadow = store::enqueue_shadow(
                &mut contract::connect(&url).await.unwrap(),
                &id,
                None,
                None,
                3,
            )
            .await
            .unwrap()
            .unwrap();
            eventually("the shadow build to start", 60, || async {
                (status_of(&client, &id, shadow.id).await == "building").then_some(())
            })
            .await;

            // A customer build arrives: the shadow build is stopped and queued again, and the
            // customer build starts without waiting for the slow shadow build to finish.
            let customer = store::enqueue_build(&client, &id, None).await.unwrap();
            let arrived = Instant::now();
            eventually("the customer build to start", 20, || async {
                (status_of(&client, &id, customer.id).await != "queued").then_some(())
            })
            .await;
            assert!(arrived.elapsed() < Duration::from_secs(20));
            let stopped = store::get_release(&client, &id, shadow.id).await.unwrap().unwrap();
            assert_eq!(stopped.status, "queued", "{:?}", stopped.log);
            assert!(stopped.log.unwrap().contains("a customer build is queued"));

            // The shadow build waits while the customer build is queued or building ...
            while ["queued", "building"]
                .contains(&status_of(&client, &id, customer.id).await.as_str())
            {
                assert_ne!(status_of(&client, &id, shadow.id).await, "building");
                tokio::time::sleep(Duration::from_millis(500)).await;
            }
            // ... and runs afterwards.
            wait_for_status(&client, &id, customer.id, "live").await;
            wait_for_status(&client, &id, shadow.id, "shadowed").await;

            store::update_workload(
                &client,
                &id,
                &contract::store::WorkloadPatch { replicas: Some(0), ..Default::default() },
            )
            .await
            .unwrap();
            eventually("the workload to stop", 60, || async {
                let all = runtime.list().await.unwrap();
                all.iter().all(|instance| instance.workload != id).then_some(())
            })
            .await;
            assert!(store::delete_workload(&client, &id).await.unwrap());
            controller.abort();
        })
        .await;

    let listed = Command::new("docker")
        .args(["images", "--format", "{{.Repository}}:{{.Tag}}", &format!("engine/{id}")])
        .output()
        .unwrap();
    for image in String::from_utf8_lossy(&listed.stdout).lines() {
        let _ = Command::new("docker").args(["rmi", "--force", image]).status();
    }
}
