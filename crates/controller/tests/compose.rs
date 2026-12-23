// SPDX-License-Identifier: FSL-1.1-ALv2
//! A Compose workload against real Postgres and Docker (`ENGINE_TEST_DATABASE_URL` and
//! `DOCKER_TESTS` set; CI sets both): a two-service stack (web + redis) where only web is routed,
//! redis never joins the edge network, a file asking for `privileged` is refused while the old
//! release keeps serving, stop and start, and delete takes the project down.

use builder::Tools;
use contract::model::{ComposeRoute, ComposeSpec, Health, Source, Spec};
use contract::store::{self, NewWorkload, WorkloadPatch};
use controller::config::Config;
use controller::runtime::{ComposeContainer, DockerRuntime, Runtime};
use std::future::Future;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};
use tokio::task::{LocalSet, spawn_local};

/// One controller at a time: with two on one database, each takes the other test's jobs.
static CONTROLLER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn dockerfile(version: u32) -> String {
    format!(
        "FROM busybox\nRUN mkdir /www && echo version-{version} > /www/index.html\n\
         CMD [\"httpd\", \"-f\", \"-p\", \"8080\", \"-h\", \"/www\"]\n"
    )
}

fn compose_file(extra: &str) -> String {
    format!(
        "services:\n  web:\n    build: .\n{extra}    depends_on: [redis]\n  redis:\n    image: redis:7-alpine\n"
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

fn commit(dir: &Path, version: u32, extra: &str) {
    std::fs::write(dir.join("Dockerfile"), dockerfile(version)).unwrap();
    std::fs::write(dir.join("docker-compose.yml"), compose_file(extra)).unwrap();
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

async fn wait_for_status(
    client: &tokio_postgres::Client,
    workload: &str,
    release: i64,
    wanted: &str,
) {
    eventually(&format!("release {release} to be {wanted}"), 300, || async {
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

async fn stack(runtime: &DockerRuntime, workload: &str) -> Vec<ComposeContainer> {
    let all = runtime.compose_containers().await.unwrap();
    all.into_iter().filter(|c| c.workload == workload).collect()
}

async fn upstream_of(client: &tokio_postgres::Client, host: &str) -> Option<String> {
    let row = client
        .query_opt("SELECT upstreams[1] FROM engine.routes WHERE host = $1", &[&host])
        .await
        .unwrap()?;
    Some(row.get(0))
}

fn docker(args: &[&str]) -> (bool, String) {
    let out = Command::new("docker").args(args).output().unwrap();
    (out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned())
}

#[tokio::test(flavor = "current_thread")]
async fn a_two_service_stack_routes_only_web_refuses_privileged_stops_starts_and_goes() {
    let (Ok(url), Ok(_)) =
        (std::env::var("ENGINE_TEST_DATABASE_URL"), std::env::var("DOCKER_TESTS"))
    else {
        eprintln!("ENGINE_TEST_DATABASE_URL or DOCKER_TESTS not set, skipped");
        return;
    };
    let _alone = CONTROLLER.lock().await;
    let mut client = contract::connect(&url).await.unwrap();
    contract::migrate(&mut client).await.unwrap();
    let nonce =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let id = format!("c{nonce:x}");
    let host = format!("{id}.example.test");

    let repo = tempfile::tempdir().unwrap();
    git(repo.path(), &["init", "--quiet", "-b", "main"]);
    commit(repo.path(), 1, "");

    let spec = Spec {
        strategy: Some("compose".into()),
        compose: Some(ComposeSpec {
            file: "docker-compose.yml".into(),
            text: None,
            routes: vec![ComposeRoute {
                service: "web".into(),
                port: 8080,
                hosts: vec![host.clone()],
            }],
        }),
        health: Health { timeout_seconds: 60, ..Health::default() },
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
            port: None,
            hosts: vec![],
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

            // First release: built and pulled, live, only web is routed.
            let first = store::enqueue_build(&client, &id, None).await.unwrap();
            wait_for_status(&client, &id, first.id, "live").await;
            let upstream = eventually("the route", 30, || upstream_of(&client, &host)).await;
            let page =
                reqwest::get(format!("http://{upstream}/")).await.unwrap().text().await.unwrap();
            assert_eq!(page.trim(), "version-1");
            let containers = stack(&runtime, &id).await;
            let web = containers.iter().find(|c| c.service == "web").unwrap();
            let redis = containers.iter().find(|c| c.service == "redis").unwrap();
            assert!(upstream.starts_with(web.edge_ip.as_deref().unwrap()));
            assert!(redis.edge_ip.is_none(), "redis must not be on the edge network");
            let (_, networks) = docker(&[
                "inspect",
                "-f",
                "{{range $k, $v := .NetworkSettings.Networks}}{{$k}} {{end}}",
                &redis.id,
            ]);
            assert!(!networks.split_whitespace().any(|n| n == "engine"), "{networks}");
            // web reaches redis by name over the project network.
            let (reached, _) = docker(&["exec", &web.id, "nc", "-z", "-w", "3", "redis", "6379"]);
            assert!(reached, "web cannot reach redis");
            // The hardening reached the containers.
            let (_, inspected) = docker(&[
                "inspect",
                "-f",
                "{{.HostConfig.Privileged}} {{.HostConfig.CapDrop}} {{.HostConfig.SecurityOpt}}",
                &redis.id,
            ]);
            assert!(
                inspected.contains("false")
                    && inspected.contains("ALL")
                    && inspected.contains("no-new-privileges"),
                "{inspected}"
            );

            // A deploy that names a ref builds that one, not the configured branch.
            git(repo.path(), &["branch", "first"]);
            commit(repo.path(), 2, "");
            let asked = store::enqueue_build(&client, &id, Some("first")).await.unwrap();
            wait_for_status(&client, &id, asked.id, "live").await;
            let upstream = upstream_of(&client, &host).await.unwrap();
            let page =
                reqwest::get(format!("http://{upstream}/")).await.unwrap().text().await.unwrap();
            assert_eq!(page.trim(), "version-1");

            // A file asking for `privileged` is refused; the old release keeps serving.
            commit(repo.path(), 2, "    privileged: true\n");
            let bad = store::enqueue_build(&client, &id, None).await.unwrap();
            wait_for_status(&client, &id, bad.id, "failed").await;
            let report = store::get_release(&client, &id, bad.id).await.unwrap().unwrap();
            let error = report.error.unwrap();
            assert!(error.contains("service web") && error.contains("privileged"), "{error}");
            assert_eq!(upstream_of(&client, &host).await.unwrap(), upstream);
            assert_eq!(stack(&runtime, &id).await.len(), 2);

            // Stop keeps the containers (and the data) but drops the route; start brings it back.
            let stop = WorkloadPatch { replicas: Some(0), ..WorkloadPatch::default() };
            store::update_workload(&client, &id, &stop).await.unwrap();
            eventually("the stack to stop", 60, || async {
                let all = stack(&runtime, &id).await;
                let routed = upstream_of(&client, &host).await;
                (all.len() == 2 && all.iter().all(|c| !c.running) && routed.is_none()).then_some(())
            })
            .await;
            let start = WorkloadPatch { replicas: Some(1), ..WorkloadPatch::default() };
            store::update_workload(&client, &id, &start).await.unwrap();
            eventually("the stack to start and be routed", 90, || async {
                let all = stack(&runtime, &id).await;
                let routed = upstream_of(&client, &host).await;
                (all.iter().filter(|c| c.running).count() == 2 && routed.is_some()).then_some(())
            })
            .await;

            // Delete takes the project down.
            assert!(store::delete_workload(&client, &id).await.unwrap());
            eventually("the project to go", 90, || async {
                stack(&runtime, &id).await.is_empty().then_some(())
            })
            .await;
            controller.abort();
        })
        .await;
    for image in
        docker(&["images", "--format", "{{.Repository}}:{{.Tag}}", &format!("engine/{id}-*")])
            .1
            .lines()
    {
        let _ = docker(&["rmi", "--force", image]);
    }
}

/// A stored text without a repository: the files are there, read-only, after a restart, and a
/// rollback brings the text and the files of its release back.
#[tokio::test(flavor = "current_thread")]
async fn a_stored_text_runs_with_its_files_and_a_rollback_restores_both() {
    let (Ok(url), Ok(_)) =
        (std::env::var("ENGINE_TEST_DATABASE_URL"), std::env::var("DOCKER_TESTS"))
    else {
        eprintln!("ENGINE_TEST_DATABASE_URL or DOCKER_TESTS not set, skipped");
        return;
    };
    let _alone = CONTROLLER.lock().await;
    let mut client = contract::connect(&url).await.unwrap();
    contract::migrate(&mut client).await.unwrap();
    let nonce =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let id = format!("s{nonce:x}");
    // An unprivileged user must be able to read the file.
    let text = |mark: &str| {
        format!(
            "services:\n  web:\n    image: busybox:1.37\n    user: \"5000\"\n    \
             environment: {{ MARK: {mark} }}\n    command: sleep 3600\n"
        )
    };
    let spec = |mark: &str| Spec {
        strategy: Some("compose".into()),
        compose: Some(ComposeSpec {
            file: "docker-compose.yml".into(),
            text: Some(text(mark)),
            routes: vec![],
        }),
        ..Spec::default()
    };
    let workload = NewWorkload {
        id: id.clone(),
        source: None,
        port: None,
        hosts: vec![],
        spec: spec("one"),
        replicas: 1,
        node_id: None,
    };
    store::create_workload(&client, &workload).await.unwrap();
    let file = |content: &str| contract::files::ServiceFile {
        service: "web".into(),
        path: "/app/conf/a.txt".into(),
        content: content.into(),
    };
    contract::files::put(&client, &id, &file("content-1")).await.unwrap();

    // Docker mounts files from here, so its daemon must see the same path.
    let shared = std::env::var_os("ENGINE_TEST_SHARED_DIR").map(std::path::PathBuf::from);
    let work_dir = tempfile::tempdir_in(shared.unwrap_or_else(std::env::temp_dir)).unwrap();
    let config = Config {
        database_url: url.clone(),
        work_dir: work_dir.path().to_path_buf(),
        build_concurrency: 1,
        resync: Duration::from_secs(2),
        tools: Tools::default(),
        policy: controller::config::Policy::default(),
    };
    let controller_runtime = DockerRuntime::connect().unwrap();
    let runtime = DockerRuntime::connect().unwrap();
    let seen = || async {
        let web = stack(&runtime, &id).await.remove(0);
        docker(&["exec", &web.id, "sh", "-c", "echo $MARK; cat /app/conf/a.txt"]).1
    };

    LocalSet::new()
        .run_until(async {
            let controller = spawn_local(async move {
                let result = controller::run(&config, &controller_runtime).await;
                eprintln!("the controller stopped: {result:?}");
            });
            let first = store::enqueue_build(&client, &id, None).await.unwrap();
            wait_for_status(&client, &id, first.id, "live").await;
            assert_eq!(seen().await, "one\ncontent-1");
            let web = stack(&runtime, &id).await.remove(0);
            let (written, _) =
                docker(&["exec", "--user", "0", &web.id, "sh", "-c", "echo x > /app/conf/a.txt"]);
            assert!(!written, "the file must be read-only");
            assert!(docker(&["restart", "-t", "0", &web.id]).0);
            assert_eq!(seen().await, "one\ncontent-1");

            // Both change; the release keeps the text it ran with.
            let patch = WorkloadPatch { spec: Some(spec("two")), ..WorkloadPatch::default() };
            store::update_workload(&client, &id, &patch).await.unwrap();
            contract::files::put(&client, &id, &file("content-2")).await.unwrap();
            let second = store::enqueue_build(&client, &id, None).await.unwrap();
            wait_for_status(&client, &id, second.id, "live").await;
            assert_eq!(seen().await, "two\ncontent-2");
            let kept = store::release_compose_text(&client, first.id).await.unwrap();
            assert_eq!(kept, Some(text("one")));

            let back = store::enqueue_compose_copy(&client, &id, first.id, "rollback").await;
            let back = back.unwrap().unwrap();
            wait_for_status(&client, &id, back.id, "live").await;
            assert_eq!(seen().await, "one\ncontent-1");

            assert!(store::delete_workload(&client, &id).await.unwrap());
            eventually("the project to go", 90, || async {
                stack(&runtime, &id).await.is_empty().then_some(())
            })
            .await;
            controller.abort();
        })
        .await;
}
