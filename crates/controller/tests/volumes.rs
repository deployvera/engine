// SPDX-License-Identifier: FSL-1.1-ALv2
//! Persistent volumes against real Postgres and Docker (`ENGINE_TEST_DATABASE_URL` and
//! `DOCKER_TESTS` set; CI sets both): the data survives releases, restart, stop/start, a broken
//! release, rollback, sleep, a killed controller and the deletion of the workload; no two
//! containers ever have the volume at once, and a new workload with the same id gets none of it.

mod common;

use builder::Tools;
use contract::model::{Health, Source, Spec, Volume, volume_name};
use contract::store::{self, NewWorkload, WorkloadPatch};
use contract::trash;
use controller::config::Config;
use controller::runtime::{ContainerSpec, DockerRuntime, Instance, Runtime};
use controller::sleep::Settings as SleepSettings;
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

async fn asleep(client: &Client, id: &str) -> bool {
    let sql = "SELECT asleep FROM engine.workloads WHERE id = $1";
    client.query_one(sql, &[&id]).await.unwrap().get(0)
}

/// Marked asleep, with the one container kept but stopped.
async fn wait_asleep(client: &Client, runtime: &DockerRuntime, id: &str) {
    eventually("the idle app to sleep", 90, || async {
        let found = containers(runtime, id).await;
        (asleep(client, id).await && found.len() == 1 && !found[0].running).then_some(())
    })
    .await;
}

/// Longer than several resync passes and a converge cooldown.
async fn stays_asleep(client: &Client, runtime: &DockerRuntime, id: &str, container: &str) {
    let began = Instant::now();
    while began.elapsed() < Duration::from_secs(12) {
        let found = containers(runtime, id).await;
        assert!(asleep(client, id).await, "woke without a request");
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].id == container && !found[0].running, "{found:?}");
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

/// The file on the volume, read without the engine.
fn on_volume(volume: &str) -> String {
    docker(&["run", "--rm", "-v", &format!("{volume}:/d:ro"), "busybox", "cat", "/d/index.html"])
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
    let uid = store::create_workload(&client, &new).await.unwrap().uid;

    let work_dir = tempfile::tempdir().unwrap();
    let runtime = DockerRuntime::connect().unwrap();
    let start_controller = || {
        let config = config(&url, work_dir.path());
        spawn_local(async move {
            let runtime = DockerRuntime::connect().unwrap();
            let sleeping = SleepSettings { min_awake: Duration::from_secs(1) };
            // The previous controller's lock is released when its connection has closed.
            loop {
                let result = controller::run_with(&config, &runtime, Some(&sleeping)).await;
                eprintln!("the controller stopped: {result:?}");
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        })
    };

    LocalSet::new()
        .run_until(async {
            let events = common::Watch::start(&id);
            let mut controller = start_controller();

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

            // Asleep it stays stopped, over converge passes and a controller restart.
            let kept = containers(&runtime, &id).await[0].id.clone();
            store::set_sleep_policy(&client, &id, Some(5)).await.unwrap();
            wait_asleep(&client, &runtime, &id).await;
            stays_asleep(&client, &runtime, &id, &kept).await;
            controller.abort();
            let _ = controller.await;
            controller = start_controller();
            stays_asleep(&client, &runtime, &id, &kept).await;

            // A request (what the edge and the waker record) wakes the same container.
            store::touch_active(&client, std::slice::from_ref(&id)).await.unwrap();
            eventually("the app to wake", 60, || async {
                let found = containers(&runtime, &id).await;
                (!asleep(&client, &id).await && found[0].running).then_some(())
            })
            .await;
            store::set_sleep_policy(&client, &id, Some(3600)).await.unwrap();
            expected.push("v1".into());
            assert_eq!(served(&client, &runtime, &id, started).await, expected);
            assert_eq!(containers(&runtime, &id).await[0].id, kept);

            // A deploy that fails while it sleeps leaves the live release awake and routed.
            store::set_sleep_policy(&client, &id, Some(5)).await.unwrap();
            wait_asleep(&client, &runtime, &id).await;
            commit(repo.path(), SILENT);
            let failed = store::enqueue_build(&client, &id, None).await.unwrap();
            store::set_sleep_policy(&client, &id, Some(3600)).await.unwrap();
            wait_for_status(&client, &id, failed.id, "failed").await;
            let page = served(&client, &runtime, &id, started).await;
            assert!(page.starts_with(&expected), "{page:?}");
            assert_eq!(containers(&runtime, &id).await[0].id, kept);
            assert!(!asleep(&client, &id).await);
            expected = page;

            // Never two at once, in all of the above (Docker's own record).
            let (most, starts) = events.most_at_once();
            assert_eq!(most, 1, "two containers had the volume at the same time");
            assert!(starts >= 7, "the events were not seen: {starts}");

            // The runtime itself refuses a second container on a volume, and a foreign volume.
            let mut extra = ContainerSpec {
                name: format!("engine-{id}-extra"),
                image: format!("engine/{id}:{}", first.id),
                workload: id.clone(),
                uid: uid.clone(),
                release: 999_999,
                container_port: 8080,
                env: vec![("PORT".into(), "8080".into())],
                memory_bytes: None,
                nano_cpus: None,
                read_only: false,
                user: None,
                volumes: vec![(volume.clone(), "/data".into())],
                command: None,
                entrypoint: None,
                shm_bytes: None,
                publish: true,
                publish_at: None,
                networks: Vec::new(),
                cgroup_parent: None,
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
            controller = start_controller();
            wait_for_status(&client, &id, cut.id, "failed").await;
            let page = served(&client, &runtime, &id, started).await;
            assert!(page.starts_with(&expected), "{page:?}");
            let (most, _) = events.most_at_once();
            assert_eq!(most, 1, "two containers had the volume at the same time");

            // Edits, restarts, redeploys and controller restarts kept the identity.
            assert_eq!(store::get_workload(&client, &id).await.unwrap().unwrap().uid, uid);
            let label = "{{index .Labels \"engine.uid\"}}";
            assert_eq!(docker(&["volume", "inspect", "-f", label, &volume]), uid);
            let data = on_volume(&volume);
            assert!(data.starts_with("v1\nv2"), "{data}");

            // Deleted in the admin UI and brought back at once: the same volume, the same data.
            let mut other = contract::connect(&url).await.unwrap();
            let entry = trash::delete_workload(&mut other, &id, "test").await.unwrap().unwrap();
            let spec = trash::get(&other, entry).await.unwrap().unwrap().spec;
            let undone = trash::restore(&mut other, entry, &new.hosts, &spec).await.unwrap();
            assert!(undone.unwrap().deploying);
            assert_eq!(store::get_workload(&client, &id).await.unwrap().unwrap().uid, uid);
            let back = store::list_releases(&client, &id, 1).await.unwrap()[0].id;
            wait_for_status(&client, &id, back, "live").await;
            let page = served(&client, &runtime, &id, back).await;
            assert!(page.join("\n").starts_with(data.trim_end()), "{page:?}");

            // Deleting the workload removes the container and keeps the volume.
            assert!(store::delete_workload(&client, &id).await.unwrap());
            eventually("the orphan to go", 60, || async {
                containers(&runtime, &id).await.is_empty().then_some(())
            })
            .await;
            assert_eq!(runtime.volumes_of(&id).await.unwrap(), std::slice::from_ref(&volume));
            let data = on_volume(&volume);

            // Somebody else's workload of the same id never gets the old data.
            let next = store::create_workload(&client, &new).await.unwrap();
            assert_ne!(next.uid, uid);
            commit(repo.path(), &dockerfile(9));
            let refused = store::enqueue_build(&client, &id, None).await.unwrap();
            wait_for_status(&client, &id, refused.id, "failed").await;
            let report = store::get_release(&client, &id, refused.id).await.unwrap().unwrap();
            let error = report.error.unwrap();
            assert!(error.contains("earlier workload"), "{error}");
            assert_eq!(docker(&["ps", "-aq", "--filter", &format!("volume={volume}")]), "");
            assert!(containers(&runtime, &id).await.is_empty());
            assert_eq!(on_volume(&volume), data);
            assert!(store::delete_workload(&client, &id).await.unwrap());
            controller.abort();
        })
        .await;

    // The test's own volume and images.
    docker(&["volume", "rm", &volume]);
    remove_images(&id);
}

/// Backup of a volume and restore into an empty one, with the real helper container.
#[tokio::test]
async fn a_volume_is_archived_and_restored_with_owners_links_and_attributes() {
    let (Ok(url), Ok(_)) =
        (std::env::var("ENGINE_TEST_DATABASE_URL"), std::env::var("DOCKER_TESTS"))
    else {
        eprintln!("ENGINE_TEST_DATABASE_URL or DOCKER_TESTS not set, skipped");
        return;
    };
    // A database of its own: queued jobs are claimed node-wide.
    let admin = contract::connect(&url).await.unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
    let id = format!("vb{:x}", now.as_nanos());
    admin.batch_execute(&format!("CREATE DATABASE engine_{id}")).await.unwrap();
    let url = format!("{}/engine_{id}", url.rsplit_once('/').unwrap().0);
    let mut client = contract::connect(&url).await.unwrap();
    contract::migrate(&mut client).await.unwrap();

    let dir = tempfile::tempdir().unwrap();
    let mut config = config(&url, dir.path());
    config.policy.backup_dir = Some(dir.path().join("backups"));
    let runtime = DockerRuntime::connect().unwrap();
    let builds = tokio::sync::Semaphore::new(1);
    let ctx = controller::work::Ctx {
        client: &client,
        runtime: &runtime,
        config: &config,
        builds: &builds,
    };
    let work = async || {
        for job in controller::backups::start_queued(&client, &Default::default()).await.unwrap() {
            controller::backups::run(&ctx, job).await;
        }
    };
    let stopped = async |name: &str| {
        let new = NewWorkload {
            id: name.into(),
            source: Some(Source::Image { image: "busybox".into() }),
            port: Some(8080),
            hosts: vec![],
            spec: Spec {
                volumes: vec![Volume { name: "data".into(), path: "/data".into() }],
                ..Spec::default()
            },
            replicas: 0,
            node_id: None,
        };
        store::create_workload(&client, &new).await.unwrap()
    };
    let source = stopped(&id).await;
    let target = stopped(&format!("{id}-new")).await;
    let volume = volume_name(&id, "data");
    docker(&[
        "volume",
        "create",
        "--label",
        "engine.managed=true",
        "--label",
        &format!("engine.workload={id}"),
        "--label",
        &format!("engine.uid={}", source.uid),
        &volume,
    ]);
    docker(&[
        "run",
        "--rm",
        "-v",
        &format!("{volume}:/d"),
        "busybox",
        "sh",
        "-c",
        "cd /d; echo hi > a; ln a b; ln -s /etc/passwd out; chown 1234:4321 a; chmod 700 .",
    ]);

    let asked = contract::backups::request_backup(&client, &id).await.unwrap().unwrap();
    work().await;
    let (done, _) = contract::backups::backup(&client, &id, asked.id).await.unwrap().unwrap();
    assert_eq!((done.status.as_str(), done.items), ("succeeded", Some(2)), "{done:?}");

    contract::backups::request_restore(&client, asked.id, &target).await.unwrap().unwrap();
    work().await;
    let restore = contract::backups::restore_into(&client, &target).await.unwrap().unwrap();
    assert_eq!((restore.status.as_str(), restore.items), ("succeeded", Some(2)), "{restore:?}");
    let copy = volume_name(&target.id, "data");
    let listed = docker(&[
        "run",
        "--rm",
        "-v",
        &format!("{copy}:/d:ro"),
        "busybox",
        "sh",
        "-c",
        "cd /d; stat -c '%n %u:%g %a %h' . a; readlink out",
    ]);
    assert_eq!(listed, ". 0:0 700 2\na 1234:4321 644 2\n/etc/passwd");
    assert_eq!(docker(&["ps", "-aq", "--filter", "label=engine.helper"]), "");
    docker(&["volume", "rm", &volume, &copy]);
}
