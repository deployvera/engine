// SPDX-License-Identifier: FSL-1.1-ALv2
//! The whole deploy cycle against real Postgres and Docker (`ENGINE_TEST_DATABASE_URL` and
//! `DOCKER_TESTS` set; CI sets both): build from git, health-gated swap, a failing release that
//! leaves the old one serving, restart, stop.

mod common;

use builder::Tools;
use contract::model::{Health, Source, Spec};
use contract::store::{self, NewWorkload, WorkloadPatch};
use controller::config::Config;
use controller::runtime::{DockerRuntime, Instance, Runtime};
use std::future::Future;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};
use tokio::task::{LocalSet, spawn_local};
use tokio_postgres::Client;

const BROKEN: &str = "FROM busybox\nCMD [\"sh\", \"-c\", \"echo crashing on purpose; exit 1\"]\n";

fn dockerfile(version: u32) -> String {
    format!(
        "FROM busybox\nRUN mkdir -p /www/commit && echo version-{version} > /www/index.html\n\
         CMD [\"sh\", \"-c\", \"echo $SOURCE_COMMIT > /www/commit/index.html; exec httpd -f -p $PORT -h /www\"]\n"
    )
}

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

async fn release_status(client: &Client, workload: &str, release: i64) -> Option<String> {
    let release = store::get_release(client, workload, release).await.unwrap()?;
    Some(release.status)
}

async fn wait_for_status(client: &Client, workload: &str, release: i64, wanted: &str) {
    eventually(&format!("release {release} to be {wanted}"), 240, || async {
        let status = release_status(client, workload, release).await?;
        assert!(
            status == wanted || !["failed", "cancelled"].contains(&status.as_str()),
            "release {release} ended as {status}, wanted {wanted}: {:?}",
            store::get_release(client, workload, release).await.unwrap().map(|r| (r.error, r.log))
        );
        (status == wanted).then_some(())
    })
    .await;
}

async fn upstream_of(client: &Client, host: &str) -> Option<String> {
    let row = client
        .query_opt("SELECT upstreams[1] FROM engine.routes WHERE host = $1", &[&host])
        .await
        .unwrap()?;
    Some(row.get(0))
}

async fn page(upstream: &str) -> String {
    reqwest::get(format!("http://{upstream}/")).await.unwrap().text().await.unwrap()
}

async fn containers(runtime: &DockerRuntime, workload: &str) -> Vec<Instance> {
    let all = runtime.list().await.unwrap();
    all.into_iter().filter(|instance| instance.workload == workload).collect()
}

#[tokio::test(flavor = "current_thread")]
async fn builds_swaps_survives_a_bad_release_restarts_and_stops() {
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
    let id = format!("t{nonce:x}");
    let host = format!("{id}.example.test");

    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "--quiet", "-b", "main"]);
    commit(repo.path(), &dockerfile(1));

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
            hosts: vec![host.clone()],
            spec,
            replicas: 1,
            node_id: None,
        },
    )
    .await
    .unwrap();

    // A shared variable attached to the workload reaches its container.
    contract::shared::create(&client, &id).await.unwrap();
    let shared = contract::model::EnvVar {
        key: "SHARED".into(),
        value: "from-the-set".into(),
        scope: contract::model::EnvScope::Runtime,
    };
    assert!(contract::shared::set_var(&client, &id, &shared).await.unwrap());
    contract::shared::attach(&client, &id, &id, true).await.unwrap();

    let work_dir = tempfile::tempdir().unwrap();
    let config = Config {
        database_url: url.clone(),
        work_dir: work_dir.path().to_path_buf(),
        build_concurrency: 1,
        // The production default: every step below must be driven by an event, not by this.
        resync: Duration::from_secs(30),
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

            let events = common::Watch::start(&id);
            // First release: built from git, goes live, traffic reaches it.
            let first = store::enqueue_build(&client, &id, None).await.unwrap();
            wait_for_status(&client, &id, first.id, "live").await;
            let first_upstream = eventually("the route", 30, || upstream_of(&client, &host)).await;
            assert_eq!(page(&first_upstream).await.trim(), "version-1");
            let container = containers(&runtime, &id).await.remove(0).id;
            let told = Command::new("docker")
                .args(["exec", &container, "printenv", "SHARED"])
                .output()
                .unwrap();
            assert_eq!(String::from_utf8_lossy(&told.stdout).trim(), "from-the-set");
            let workload = store::get_workload(&client, &id).await.unwrap().unwrap();
            assert_eq!(workload.current_release, Some(first.id));
            assert_eq!(workload.image, format!("engine/{id}:{}", first.id));
            // The build recorded its claim and what it produced (local image id, size, node).
            let built = store::get_release(&client, &id, first.id).await.unwrap().unwrap();
            assert_eq!(built.attempts, 1);
            assert!(built.image_digest.as_deref().is_some_and(|d| d.starts_with("sha256:")));
            assert!(built.image_bytes.is_some_and(|bytes| bytes > 0));
            assert_eq!(built.built_node_id.as_deref(), Some("local"));
            // The app is told which commit it runs, as Coolify does.
            let told = page(&format!("{first_upstream}/commit")).await;
            assert_eq!(Some(told.trim()), built.source_ref.as_deref());

            // Second release: swapped in, the old container retired, the route moved.
            commit(repo.path(), &dockerfile(2));
            let second = store::enqueue_build(&client, &id, None).await.unwrap();
            wait_for_status(&client, &id, second.id, "live").await;
            wait_for_status(&client, &id, first.id, "superseded").await;
            let second_upstream = eventually("the moved route", 30, || async {
                upstream_of(&client, &host).await.filter(|upstream| *upstream != first_upstream)
            })
            .await;
            assert_eq!(page(&second_upstream).await.trim(), "version-2");
            eventually("the old container to go", 30, || async {
                let running = containers(&runtime, &id).await;
                (running.len() == 1 && running[0].release == second.id).then_some(())
            })
            .await;
            // Without volumes the swap stays blue/green: the new one started while the old ran.
            assert_eq!(events.most_at_once(), (2, 2), "old and new ran side by side");

            // A release whose container crashes fails; the previous one keeps serving.
            commit(repo.path(), BROKEN);
            let broken = store::enqueue_build(&client, &id, None).await.unwrap();
            wait_for_status(&client, &id, broken.id, "failed").await;
            let report = store::get_release(&client, &id, broken.id).await.unwrap().unwrap();
            assert!(report.error.unwrap().contains("exited"));
            assert!(report.log.unwrap().contains("crashing on purpose"));
            assert_eq!(upstream_of(&client, &host).await.unwrap(), second_upstream);
            assert_eq!(page(&second_upstream).await.trim(), "version-2");
            assert_eq!(release_status(&client, &id, second.id).await.unwrap(), "live");
            assert_eq!(containers(&runtime, &id).await.len(), 1);

            // A restart redeploys the live image as a new release.
            let live = store::get_workload(&client, &id).await.unwrap().unwrap();
            let restart = store::enqueue_image(&client, &id, &live.image, "restart").await.unwrap();
            wait_for_status(&client, &id, restart.id, "live").await;
            eventually("the restarted container", 30, || async {
                let running = containers(&runtime, &id).await;
                (running.len() == 1 && running[0].release == restart.id).then_some(())
            })
            .await;
            let restarted = eventually("the route", 30, || upstream_of(&client, &host)).await;
            assert_eq!(page(&restarted).await.trim(), "version-2");
            let built = store::get_release(&client, &id, second.id).await.unwrap().unwrap();
            let told = page(&format!("{restarted}/commit")).await;
            assert_eq!(
                Some(told.trim()),
                built.source_ref.as_deref(),
                "a restart keeps the commit"
            );

            // Stopping removes the containers and the route; deleting leaves nothing behind.
            let stop = WorkloadPatch { replicas: Some(0), ..WorkloadPatch::default() };
            store::update_workload(&client, &id, &stop).await.unwrap();
            eventually("the workload to stop", 60, || async {
                let gone = containers(&runtime, &id).await.is_empty();
                (gone && upstream_of(&client, &host).await.is_none()).then_some(())
            })
            .await;

            // Started again while the stop's converge pass still cools down: it waits for the
            // cool-down (5 s), not for the resync.
            let start = WorkloadPatch { replicas: Some(1), ..WorkloadPatch::default() };
            store::update_workload(&client, &id, &start).await.unwrap();
            let asked = Instant::now();
            let again = store::enqueue_image(&client, &id, &live.image, "restart").await.unwrap();
            wait_for_status(&client, &id, again.id, "live").await;
            assert!(asked.elapsed() < Duration::from_secs(20), "took {:?}", asked.elapsed());

            assert!(store::delete_workload(&client, &id).await.unwrap());
            controller.abort();
        })
        .await;

    // Remove the images the builds left behind.
    let listed = Command::new("docker")
        .args(["images", "--format", "{{.Repository}}:{{.Tag}}", &format!("engine/{id}")])
        .output()
        .unwrap();
    for image in String::from_utf8_lossy(&listed.stdout).lines() {
        let _ = Command::new("docker").args(["rmi", "--force", image]).status();
    }
}
