// SPDX-License-Identifier: FSL-1.1-ALv2
//! A shadow release against real Postgres and Docker (`ENGINE_TEST_DATABASE_URL` and
//! `DOCKER_TESTS` set; CI sets both): it is built and measured, its image is removed, nothing is
//! started, and the live release of the workload is not touched.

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

const BROKEN_BUILD: &str = "FROM busybox\nRUN echo failing on purpose && exit 1\n";

fn dockerfile(version: u32) -> String {
    format!(
        "FROM busybox\nRUN mkdir /www && echo version-{version} > /www/index.html\n\
         CMD [\"sh\", \"-c\", \"exec httpd -f -p $PORT -h /www\"]\n"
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

async fn containers(runtime: &DockerRuntime, workload: &str) -> Vec<Instance> {
    let all = runtime.list().await.unwrap();
    all.into_iter().filter(|instance| instance.workload == workload).collect()
}

/// Whether Docker still has the image tag.
fn image_exists(tag: &str) -> bool {
    let listed = Command::new("docker").args(["images", "--quiet", tag]).output().unwrap();
    !listed.stdout.is_empty()
}

#[tokio::test(flavor = "current_thread")]
async fn a_shadow_release_is_built_measured_removed_and_never_run() {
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

            // A normal release goes live first: the shadow builds must leave it alone.
            let live = store::enqueue_build(&client, &id, None).await.unwrap();
            wait_for_status(&client, &id, live.id, "live").await;
            let live_image = format!("engine/{id}:{}", live.id);
            let before = eventually("the workload to record its image", 30, || async {
                let workload = store::get_workload(&client, &id).await.unwrap()?;
                (workload.image == live_image).then_some(workload)
            })
            .await;

            // A shadow build of a newer commit.
            commit(repo.path(), &dockerfile(2));
            let external = serde_json::json!({"status": "finished", "seconds": 7.5});
            let shadow = store::enqueue_shadow(
                &mut contract::connect(&url).await.unwrap(),
                &id,
                None,
                Some(&external),
                3,
            )
            .await
            .unwrap();
            let shadow = shadow.expect("the queue is empty");
            assert_eq!((shadow.kind.as_str(), shadow.status.as_str()), ("shadow", "queued"));
            wait_for_status(&client, &id, shadow.id, "shadowed").await;

            let done = store::get_release(&client, &id, shadow.id).await.unwrap().unwrap();
            assert_eq!(done.image, None, "a shadow release keeps no image");
            assert_eq!(done.external, Some(external));
            assert!(done.finished_at.is_some());
            let stats = done.build_stats.expect("build stats are recorded");
            assert!(stats["seconds"].as_f64().unwrap() > 0.0, "{stats}");
            assert!(stats["image_bytes"].as_u64().unwrap() > 0, "{stats}");
            assert_eq!(stats["strategy"], "dockerfile");

            // Nothing was started for it, and its image is gone.
            let running = containers(&runtime, &id).await;
            assert!(running.iter().all(|instance| instance.release == live.id), "{running:?}");
            assert_eq!(running.len(), 1);
            assert!(!image_exists(&format!("engine/{id}:{}", shadow.id)), "shadow image remains");

            // The live release, its image, its route and the workload are as before.
            assert!(image_exists(&live_image));
            let after = store::get_workload(&client, &id).await.unwrap().unwrap();
            assert_eq!(after, before);
            let live_now = store::get_release(&client, &id, live.id).await.unwrap().unwrap();
            assert_eq!(live_now.status, "live");
            let history = store::list_releases(&client, &id, 10).await.unwrap();
            assert_eq!(history.len(), 1, "shadow releases stay out of the deploy history");
            let keep = store::images_to_keep(&client, 1).await.unwrap();
            assert!(keep.contains(&live_image));

            // A failing shadow build is recorded as failed; two queued at once both run.
            commit(repo.path(), BROKEN_BUILD);
            let first = store::enqueue_shadow(
                &mut contract::connect(&url).await.unwrap(),
                &id,
                None,
                None,
                3,
            )
            .await
            .unwrap()
            .unwrap();
            let second = store::enqueue_shadow(
                &mut contract::connect(&url).await.unwrap(),
                &id,
                None,
                None,
                3,
            )
            .await
            .unwrap()
            .unwrap();
            wait_for_status(&client, &id, first.id, "failed").await;
            wait_for_status(&client, &id, second.id, "failed").await;
            let failed = store::get_release(&client, &id, first.id).await.unwrap().unwrap();
            assert!(failed.error.is_some_and(|error| !error.is_empty()));
            assert!(failed.log.unwrap().contains("failing on purpose"));
            assert_eq!(containers(&runtime, &id).await.len(), 1);
            assert!(image_exists(&live_image));

            // Stopping the workload removes its container and route.
            let stop = WorkloadPatch { replicas: Some(0), ..WorkloadPatch::default() };
            store::update_workload(&client, &id, &stop).await.unwrap();
            eventually("the workload to stop", 60, || async {
                containers(&runtime, &id).await.is_empty().then_some(())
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
