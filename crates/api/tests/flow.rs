// SPDX-License-Identifier: AGPL-3.0-only
//! The product loop through HTTP only: create a workload, deploy from git, ship a second version,
//! roll back, read logs, stop, delete. Needs Postgres and Docker (`ENGINE_TEST_DATABASE_URL`,
//! `DOCKER_TESTS`; CI sets both) and runs the real controller next to the API.

use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};
use tokio::task::{LocalSet, spawn_local};

const TOKEN: &str = "flow-token-0123456789";

fn dockerfile(version: u32) -> String {
    format!(
        "FROM busybox\nRUN mkdir /www && echo version-{version} > /www/index.html\n\
         CMD [\"sh\", \"-c\", \"exec httpd -f -p $PORT -h /www\"]\n"
    )
}

fn commit(dir: &Path, version: u32) {
    std::fs::write(dir.join("Dockerfile"), dockerfile(version)).unwrap();
    for args in [vec!["add", "."], vec!["commit", "--quiet", "-m", "change"]] {
        let status = Command::new("git")
            .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
            .args(&args)
            .current_dir(dir)
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?} failed");
    }
}

struct Api {
    base: String,
    http: Client,
}

impl Api {
    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let method = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
        let mut request =
            self.http.request(method, format!("{}{path}", self.base)).bearer_auth(TOKEN);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    /// Polls a release until it has the wanted status; a terminal failure fails the test with the log.
    async fn wait_for_release(&self, id: &str, release: i64, wanted: &str) {
        let path = format!("/v1/workloads/{id}/releases/{release}");
        let deadline = Instant::now() + Duration::from_secs(240);
        loop {
            let (_, detail) = self.call("GET", &path, None).await;
            let status = detail["status"].as_str().unwrap_or_default().to_owned();
            if status == wanted {
                return;
            }
            assert!(
                !["failed", "cancelled"].contains(&status.as_str()),
                "release {release} ended as {status}: {detail}"
            );
            assert!(Instant::now() < deadline, "timed out waiting for release {release}: {detail}");
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    }
}

async fn page(db: &tokio_postgres::Client, host: &str) -> Option<String> {
    let row = db
        .query_opt("SELECT upstreams[1] FROM engine.routes WHERE host = $1", &[&host])
        .await
        .unwrap()?;
    let upstream: String = row.get(0);
    let body = reqwest::get(format!("http://{upstream}/")).await.ok()?.text().await.ok()?;
    Some(body.trim().to_owned())
}

async fn eventually_page(db: &tokio_postgres::Client, host: &str, wanted: &str) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if page(db, host).await.as_deref() == Some(wanted) {
            return;
        }
        assert!(Instant::now() < deadline, "{host} never served {wanted}");
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn deploys_updates_rolls_back_and_cleans_up_through_the_api() {
    let (Ok(url), Ok(_)) =
        (std::env::var("ENGINE_TEST_DATABASE_URL"), std::env::var("DOCKER_TESTS"))
    else {
        eprintln!("ENGINE_TEST_DATABASE_URL or DOCKER_TESTS not set, skipped");
        return;
    };
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();

    let state = api::AppState::new(&url, TOKEN, true).unwrap().with_node_capacity(None, None);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api =
        Api { base: format!("http://{}", listener.local_addr().unwrap()), http: Client::new() };
    tokio::spawn(async move { axum::serve(listener, api::router(state)).await.unwrap() });

    let nonce =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let id = format!("f{nonce:x}");
    let host = format!("{id}.example.test");
    let repo = tempfile::tempdir().unwrap();
    Command::new("git")
        .args(["init", "--quiet", "-b", "main"])
        .current_dir(repo.path())
        .status()
        .unwrap();
    commit(repo.path(), 1);

    let work_dir = tempfile::tempdir().unwrap();
    let config = controller::config::Config {
        database_url: url.clone(),
        work_dir: work_dir.path().to_path_buf(),
        build_concurrency: 1,
        resync: Duration::from_secs(2),
        tools: builder::Tools { allow_local_sources: true, ..builder::Tools::default() },

        policy: controller::config::Policy::default(),
    };
    let runtime = controller::runtime::DockerRuntime::connect().unwrap();

    LocalSet::new()
        .run_until(async {
            spawn_local(async move {
                let result = controller::run(&config, &runtime).await;
                eprintln!("the controller stopped: {result:?}");
            });

            let body = json!({
                "id": id,
                "source": {"kind": "git", "url": format!("file://{}", repo.path().display()), "ref": "main"},
                "port": 8080,
                "hosts": [host],
                "spec": {"health": {"path": "/", "timeout_seconds": 60, "interval_ms": 200}, "drain_seconds": 0},
            });
            let (status, created) = api.call("POST", "/v1/workloads", Some(body)).await;
            assert_eq!(status, StatusCode::CREATED, "{created}");

            // Deploy: queued, built from git, live, reachable.
            let (status, first) = api.call("POST", &format!("/v1/workloads/{id}/deploy"), None).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{first}");
            let first = first["id"].as_i64().unwrap();
            api.wait_for_release(&id, first, "live").await;
            eventually_page(&db, &host, "version-1").await;
            // The deploy part of the log is written once the old container is retired, just
            // after the release turns live.
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                let (_, detail) =
                    api.call("GET", &format!("/v1/workloads/{id}/releases/{first}"), None).await;
                if detail["log"].as_str().is_some_and(|log| log.contains("traffic moved")) {
                    break;
                }
                assert!(Instant::now() < deadline, "the deploy log never arrived: {detail}");
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            let (_, shown) = api.call("GET", &format!("/v1/workloads/{id}"), None).await;
            assert_eq!(shown["current_release"], first);
            assert_eq!(shown["observed_generation"], shown["generation"]);

            // Second version replaces the first without a gap.
            commit(repo.path(), 2);
            let (_, second) = api.call("POST", &format!("/v1/workloads/{id}/deploy"), Some(json!({}))).await;
            let second = second["id"].as_i64().unwrap();
            api.wait_for_release(&id, second, "live").await;
            eventually_page(&db, &host, "version-2").await;
            let (_, history) = api.call("GET", &format!("/v1/workloads/{id}/releases"), None).await;
            assert_eq!(history[0]["id"], second);
            assert_eq!(history[1]["status"], "superseded");

            // The container's output is readable.
            let (status, _) = api.call("GET", &format!("/v1/workloads/{id}/logs?tail=10"), None).await;
            assert_eq!(status, StatusCode::OK);

            // Rolling back deploys the first image again, as a new release.
            let (status, back) = api.call("POST", &format!("/v1/workloads/{id}/rollback"), None).await;
            assert_eq!(status, StatusCode::ACCEPTED, "{back}");
            api.wait_for_release(&id, back["id"].as_i64().unwrap(), "live").await;
            eventually_page(&db, &host, "version-1").await;

            // Stop removes the route; start brings it back from the live image.
            let (_, stopped) = api.call("POST", &format!("/v1/workloads/{id}/stop"), None).await;
            assert_eq!(stopped["replicas"], 0);
            let deadline = Instant::now() + Duration::from_secs(30);
            while page(&db, &host).await.is_some() {
                assert!(Instant::now() < deadline, "the route was never removed");
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
            let (_, restarted) = api.call("POST", &format!("/v1/workloads/{id}/restart"), None).await;
            api.wait_for_release(&id, restarted["id"].as_i64().unwrap(), "live").await;
            eventually_page(&db, &host, "version-1").await;

            let (status, _) = api.call("DELETE", &format!("/v1/workloads/{id}"), None).await;
            assert_eq!(status, StatusCode::NO_CONTENT);

            // The controller removes the orphaned container.
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                let label = format!("label={}={id}", contract::LABEL_WORKLOAD);
                let listed =
                    Command::new("docker").args(["ps", "-aq", "--filter", &label]).output().unwrap();
                if listed.stdout.is_empty() {
                    break;
                }
                assert!(Instant::now() < deadline, "the container of a deleted workload remains");
                tokio::time::sleep(Duration::from_millis(300)).await;
            }
        })
        .await;

    // The builds left images behind.
    let images = Command::new("docker")
        .args(["images", "--format", "{{.Repository}}:{{.Tag}}", &format!("engine/{id}")])
        .output()
        .unwrap();
    for image in String::from_utf8_lossy(&images.stdout).lines() {
        let _ = Command::new("docker").args(["rmi", "--force", image]).status();
    }
}
