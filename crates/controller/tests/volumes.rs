// SPDX-License-Identifier: FSL-1.1-ALv2
//! Persistent volumes against real Postgres and Docker (`ENGINE_TEST_DATABASE_URL` and
//! `DOCKER_TESTS` set; CI sets both): the data survives releases, restart, stop/start, a broken
//! release, rollback, a killed controller and the deletion of the workload; no two containers
//! ever have the volume at once.

mod common;

use builder::Tools;
use contract::model::{Health, Source, Spec, Volume, volume_name};
use contract::store::{self, NewWorkload, WorkloadPatch};
use controller::config::Config;
use controller::runtime::{ContainerSpec, DockerRuntime, Instance, Runtime};
use std::future::Future;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};
use tokio::task::{LocalSet, spawn_local};
use tokio_postgres::Client;

/// Every boot appends the release's version to a file on the volume, then serves that file. It
/// runs as a non-root user: the empty volume takes the owner of the image's directory.
fn dockerfile(version: u32) -> String {
    format!(
        "FROM busybox\nRUN mkdir /data && chown 1000:1000 /data\nUSER 1000:1000\n\
         CMD [\"sh\", \"-c\", \"echo v{version} >> /data/index.html; exec httpd -f -p $PORT -h /data\"]\n"
    )
}

/// Writes to the volume, then crashes.
const BROKEN: &str = "FROM busybox\nRUN mkdir /data && chown 1000:1000 /data\nUSER 1000:1000\n\
     CMD [\"sh\", \"-c\", \"echo broken >> /data/index.html; exit 1\"]\n";

/// Starts, but never answers on its port.
const SILENT: &str = "FROM busybox\nRUN mkdir /data && chown 1000:1000 /data\nUSER 1000:1000\n\
     CMD [\"sh\", \"-c\", \"echo silent >> /data/index.html; exec sleep 600\"]\n";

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
    git(dir, &["commit", "--quiet", "--allow-empty", "-m", "change"]);
}

fn docker(args: &[&str]) -> String {
    let output = Command::new("docker").args(args).output().unwrap();
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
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

/// The lines on the volume, read through the routed container, once the only container is the
/// running one of `release`.
async fn served(client: &Client, runtime: &DockerRuntime, id: &str, release: i64) -> Vec<String> {
    eventually(&format!("release {release} to serve alone"), 90, || async {
        let found = containers(runtime, id).await;
        let [only] = found.as_slice() else { return None };
        if only.release != release || !only.running {
            return None;
        }
        let row = client
            .query_opt("SELECT upstreams[1] FROM engine.routes WHERE workload_id = $1", &[&id])
            .await
            .unwrap()?;
        let upstream: String = row.get(0);
        if Some(&upstream) != only.upstream().as_ref() {
            return None;
        }
        let page = reqwest::get(format!("http://{upstream}/")).await.ok()?.text().await.ok()?;
        Some(page.lines().map(str::to_owned).collect())
    })
    .await
}

fn config(url: &str, work_dir: &Path) -> Config {
    Config {
        database_url: url.to_owned(),
        work_dir: work_dir.to_path_buf(),
        build_concurrency: 1,
        resync: Duration::from_secs(2),
        tools: Tools { allow_local_sources: true, ..Tools::default() },
        // The rollback below goes back further than the usual three releases.
        policy: controller::config::Policy { keep_images: 20, ..Default::default() },
    }
}

fn remove_images(id: &str) {
    let listed =
        docker(&["images", "--format", "{{.Repository}}:{{.Tag}}", &format!("engine/{id}")]);
    for image in listed.lines() {
        docker(&["rmi", "--force", image]);
    }
}

#[tokio::test(flavor = "current_thread")]
async fn data_outlives_releases_restarts_crashes_and_the_workload() {
    let (Ok(url), Ok(_)) =
        (std::env::var("ENGINE_TEST_DATABASE_URL"), std::env::var("DOCKER_TESTS"))
    else {
        eprintln!("ENGINE_TEST_DATABASE_URL or DOCKER_TESTS not set, skipped");
        return;
    };
    let mut client = contract::connect(&url).await.unwrap();
    contract::migrate(&mut client).await.unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
    let id = format!("v{:x}", now.as_nanos());
    let volume = volume_name(&id, "data");

    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "--quiet", "-b", "main"]);
    commit(repo.path(), &dockerfile(1));
    let spec = Spec {
        health: Health { timeout_seconds: 20, interval_ms: 200, ..Health::default() },
        drain_seconds: 0,
        volumes: vec![Volume { name: "data".into(), path: "/data".into() }],
        ..Spec::default()
    };
    let new = NewWorkload {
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
    };
    store::create_workload(&client, &new).await.unwrap();

    let work_dir = tempfile::tempdir().unwrap();
    let runtime = DockerRuntime::connect().unwrap();
    let start_controller = || {
        let config = config(&url, work_dir.path());
        spawn_local(async move {
            let runtime = DockerRuntime::connect().unwrap();
            // The previous controller's lock is released when its connection has closed.
            loop {
                let result = controller::run(&config, &runtime).await;
                eprintln!("the controller stopped: {result:?}");
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        })
    };

    LocalSet::new()
        .run_until(async {
            let events = common::Watch::start(&id);
            let controller = start_controller();

            let first = store::enqueue_build(&client, &id, None).await.unwrap();
            wait_for_status(&client, &id, first.id, "live").await;
            assert_eq!(served(&client, &runtime, &id, first.id).await, ["v1"]);
            assert_eq!(
                docker(&[
                    "volume",
                    "inspect",
                    "-f",
                    "{{index .Labels \"engine.workload\"}}",
                    &volume
                ]),
                id
            );

            // Release 2 sees what release 1 wrote.
            commit(repo.path(), &dockerfile(2));
            let second = store::enqueue_build(&client, &id, None).await.unwrap();
            wait_for_status(&client, &id, second.id, "live").await;
            wait_for_status(&client, &id, first.id, "superseded").await;
            assert_eq!(served(&client, &runtime, &id, second.id).await, ["v1", "v2"]);

            // Broken releases (one crashes, one never answers) leave the old one, with its data.
            let mut expected = vec!["v1".to_owned(), "v2".to_owned()];
            for (dockerfile, wrote) in [(BROKEN, "broken"), (SILENT, "silent")] {
                let before = containers(&runtime, &id).await[0].id.clone();
                commit(repo.path(), dockerfile);
                let broken = store::enqueue_build(&client, &id, None).await.unwrap();
                wait_for_status(&client, &id, broken.id, "failed").await;
                expected.extend([wrote.to_owned(), "v2".to_owned()]);
                let page = served(&client, &runtime, &id, second.id).await;
                // The broken one may have crashed more than once before it was removed.
                assert_eq!(page.last().unwrap(), "v2", "{page:?}");
                assert!(page.starts_with(&["v1".into(), "v2".into()]), "{page:?}");
                assert!(page.iter().any(|line| line == wrote), "{page:?}");
                assert_eq!(containers(&runtime, &id).await[0].id, before, "the very same one");
                let report = store::get_release(&client, &id, broken.id).await.unwrap().unwrap();
                assert!(report.log.unwrap().contains("is running again"));
                expected = page;
            }

            // Restart and rollback: new containers, same data.
            let live = store::get_workload(&client, &id).await.unwrap().unwrap();
            let restart = store::enqueue_image(&client, &id, &live.image, "restart").await.unwrap();
            wait_for_status(&client, &id, restart.id, "live").await;
            expected.push("v2".into());
            assert_eq!(served(&client, &runtime, &id, restart.id).await, expected);
            let image = store::get_release(&client, &id, first.id).await.unwrap().unwrap().image;
            let back =
                store::enqueue_image(&client, &id, &image.unwrap(), "rollback").await.unwrap();
            wait_for_status(&client, &id, back.id, "live").await;
            expected.push("v1".into());
            assert_eq!(served(&client, &runtime, &id, back.id).await, expected);

            // Stop removes the container; start deploys the live image again, same data.
            let replicas = |n| WorkloadPatch { replicas: Some(n), ..WorkloadPatch::default() };
            store::update_workload(&client, &id, &replicas(0)).await.unwrap();
            eventually("the workload to stop", 60, || async {
                containers(&runtime, &id).await.is_empty().then_some(())
            })
            .await;
            store::update_workload(&client, &id, &replicas(1)).await.unwrap();
            let started = eventually("the recovery release", 60, || async {
                let workload = store::get_workload(&client, &id).await.unwrap().unwrap();
                workload.current_release.filter(|current| *current != back.id)
            })
            .await;
            expected.push("v1".into());
            assert_eq!(served(&client, &runtime, &id, started).await, expected);

            // Never two at once, in all of the above (Docker's own record).
            let (most, starts) = events.most_at_once();
            assert_eq!(most, 1, "two containers had the volume at the same time");
            assert!(starts >= 7, "the events were not seen: {starts}");

            // The runtime itself refuses a second container on a volume, and a foreign volume.
            let mut extra = ContainerSpec {
                name: format!("engine-{id}-extra"),
                image: format!("engine/{id}:{}", first.id),
                workload: id.clone(),
                release: 999_999,
                container_port: 8080,
                env: vec![("PORT".into(), "8080".into())],
                memory_bytes: None,
                nano_cpus: None,
                read_only: false,
                user: None,
                volumes: vec![(volume.clone(), "/data".into())],
            };
            let refused = runtime.start(&extra).await.unwrap_err();
            assert!(refused.contains("still in use"), "{refused}");
            extra.workload = format!("{id}x");
            let refused = runtime.start(&extra).await.unwrap_err();
            assert!(refused.contains("does not belong"), "{refused}");

            // The controller dies while the old container is stopped and the new one is not yet
            // healthy. The next one removes the new container and starts the old.
            commit(repo.path(), SILENT);
            let cut = store::enqueue_build(&client, &id, None).await.unwrap();
            eventually("the new container to run", 120, || async {
                let found = containers(&runtime, &id).await;
                found.iter().any(|i| i.release == cut.id && i.running).then_some(())
            })
            .await;
            controller.abort();
            let _ = controller.await;
            let found = containers(&runtime, &id).await;
            assert!(found.iter().any(|i| i.release == started && !i.running), "{found:?}");
            let controller = start_controller();
            wait_for_status(&client, &id, cut.id, "failed").await;
            let page = served(&client, &runtime, &id, started).await;
            assert!(page.starts_with(&expected), "{page:?}");
            let (most, _) = events.most_at_once();
            assert_eq!(most, 1, "two containers had the volume at the same time");

            // Deleting the workload removes the container and keeps the volume.
            assert!(store::delete_workload(&client, &id).await.unwrap());
            eventually("the orphan to go", 60, || async {
                containers(&runtime, &id).await.is_empty().then_some(())
            })
            .await;
            assert_eq!(runtime.volumes_of(&id).await.unwrap(), std::slice::from_ref(&volume));
            controller.abort();
        })
        .await;

    // The test's own volume and images.
    docker(&["volume", "rm", &volume]);
    remove_images(&id);
}
