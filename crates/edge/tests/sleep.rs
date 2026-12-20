// SPDX-License-Identifier: AGPL-3.0-only
//! Scale to zero end to end, against real Postgres, Docker and Caddy (`ENGINE_TEST_DATABASE_URL`,
//! `ENGINE_TEST_CADDY_ADMIN_URL` and `DOCKER_TESTS` set; CI sets all three, Caddy on the host
//! network): an app with `sleep_after_secs = 3` goes to sleep when idle (its container is kept,
//! stopped), a stranger's request wakes nothing, a browser gets the splash page at once, and a
//! plain client is held until the app answers. The measured times are printed; run with
//! `--nocapture` (CI does) and `docs/scale-to-zero.md` records them.

use contract::model::{Health, Source, Spec};
use contract::store::{self, NewWorkload};
use controller::config::{Config as ControllerConfig, Policy};
use controller::runtime::{DockerRuntime, Instance, Runtime};
use controller::sleep::Settings as SleepSettings;
use edge::ask::Hosts;
use edge::waker::Waker;
use edge::{Config, caddy::Options};
use std::future::Future;
use std::time::{Duration, Instant};
use tokio::task::{LocalSet, spawn_local};
use tokio_postgres::Client;

const LISTEN_PORT: u16 = 8080;
const IMAGE: &str = "traefik/whoami:v1.10";
const APP_BODY: &str = "Hostname:";
const SLEEP_AFTER: i32 = 3;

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
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn is_asleep(client: &Client, id: &str) -> bool {
    let row = client
        .query_one("SELECT asleep FROM engine.workloads WHERE id = $1", &[&id])
        .await
        .unwrap();
    row.get(0)
}

async fn containers(runtime: &DockerRuntime, id: &str) -> Vec<Instance> {
    let all = runtime.list().await.unwrap();
    all.into_iter().filter(|instance| instance.workload == id).collect()
}

/// (status, body) of a request through Caddy for `host`, with an optional `Accept` header.
async fn through_caddy(http: &reqwest::Client, host: &str, accept: Option<&str>) -> (u16, String) {
    let mut request = http.get(format!("http://127.0.0.1:{LISTEN_PORT}/")).header("Host", host);
    if let Some(accept) = accept {
        request = request.header("Accept", accept);
    }
    match request.send().await {
        Ok(response) => {
            let status = response.status().as_u16();
            (status, response.text().await.unwrap_or_default())
        }
        Err(error) => (0, error.to_string()),
    }
}

async fn caddy_names_the_waker(http: &reqwest::Client, admin: &str, waker: &str) -> bool {
    let url = format!("{admin}/config/apps/http/servers/engine/routes");
    http.get(url).send().await.unwrap().text().await.unwrap().contains(waker)
}

#[tokio::test(flavor = "current_thread")]
async fn an_idle_app_sleeps_and_a_request_wakes_it() {
    let (Ok(url), Ok(admin), Ok(_)) = (
        std::env::var("ENGINE_TEST_DATABASE_URL"),
        std::env::var("ENGINE_TEST_CADDY_ADMIN_URL"),
        std::env::var("DOCKER_TESTS"),
    ) else {
        eprintln!("database, caddy admin URL or DOCKER_TESTS not set, skipped");
        return;
    };
    let mut client = contract::connect(&url).await.unwrap();
    contract::migrate(&mut client).await.unwrap();
    let nonce =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let id = format!("z{nonce:x}");
    let host = format!("{id}.sleep-test.example");
    let stranger = "stranger.sleep-test.example";

    let spec = Spec {
        health: Health { path: "/".into(), timeout_seconds: 120, interval_ms: 200 },
        drain_seconds: 0,
        ..Spec::default()
    };
    store::create_workload(
        &client,
        &NewWorkload {
            id: id.clone(),
            source: Some(Source::Image { image: IMAGE.into() }),
            port: Some(80),
            hosts: vec![host.clone()],
            spec,
            replicas: 1,
            node_id: None,
        },
    )
    .await
    .unwrap();

    let work_dir = tempfile::tempdir().unwrap();
    let controller_config = ControllerConfig {
        database_url: url.clone(),
        work_dir: work_dir.path().to_path_buf(),
        build_concurrency: 1,
        resync: Duration::from_secs(1),
        tools: builder::Tools::default(),
        policy: Policy::default(),
    };
    let sleeping = SleepSettings { min_awake: Duration::from_secs(1) };
    let controller_runtime = DockerRuntime::connect().unwrap();
    let runtime = DockerRuntime::connect().unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let waker = Waker::new(listener.local_addr().unwrap().to_string());
    tokio::spawn(axum::serve(listener, waker.router()).into_future());
    let edge_config = Config {
        database_url: url.clone(),
        admin_url: admin.clone(),
        options: Options {
            listen: vec![format!(":{LISTEN_PORT}")],
            automatic_https: false,
            on_demand_ask: None,
            internal_ca: false,
        },
        resync: Duration::from_secs(1),
    };
    let edge_waker = waker.clone();
    let edge_task = tokio::spawn(async move {
        let hosts = Hosts::default();
        let result = edge::run_with(&edge_config, &hosts, Some(&edge_waker)).await;
        eprintln!("the edge stopped: {result:?}");
    });

    let http = reqwest::Client::builder().pool_max_idle_per_host(0).build().unwrap();
    LocalSet::new()
        .run_until(async {
            let controller = spawn_local(async move {
                let result =
                    controller::run_with(&controller_config, &controller_runtime, Some(&sleeping))
                        .await;
                eprintln!("the controller stopped: {result:?}");
            });

            // Deploy the image and wait until the app answers through Caddy.
            store::enqueue_image(&client, &id, IMAGE, "image").await.unwrap();
            eventually("the app to answer through caddy", 240, || async {
                let (status, body) = through_caddy(&http, &host, None).await;
                (status == 200 && body.contains(APP_BODY)).then_some(())
            })
            .await;

            // Sleep: idle for the policy time, container kept but stopped, route at the waker.
            store::set_sleep_policy(&client, &id, Some(SLEEP_AFTER)).await.unwrap();
            let idle_since = Instant::now();
            eventually("the idle app to sleep", 60, || async {
                is_asleep(&client, &id).await.then_some(())
            })
            .await;
            println!("went to sleep {:?} after the policy was set", idle_since.elapsed());
            eventually("its container to be stopped but kept", 30, || async {
                let mine = containers(&runtime, &id).await;
                (mine.len() == 1 && !mine[0].running).then_some(())
            })
            .await;
            eventually("caddy to route the host to the waker", 30, || async {
                caddy_names_the_waker(&http, &admin, waker.addr()).await.then_some(())
            })
            .await;

            // A stranger's host wakes nothing, neither through Caddy nor at the waker itself.
            through_caddy(&http, stranger, Some("text/html")).await;
            let direct = http
                .get(format!("http://{}/", waker.addr()))
                .header("Host", stranger)
                .send()
                .await
                .unwrap();
            assert_eq!(direct.status(), 404);
            tokio::time::sleep(Duration::from_secs(4)).await;
            assert!(is_asleep(&client, &id).await, "a stranger's request woke the app");
            assert!(!containers(&runtime, &id).await[0].running);
            let metrics =
                http.get(format!("{admin}/metrics")).send().await.unwrap().text().await.unwrap();
            let counters = metrics.lines().filter(|l| l.starts_with("caddy_http_requests_total"));
            println!("caddy per-host counter lines: {}", counters.clone().count());
            println!("caddy /metrics size with one app: {} bytes", metrics.len());
            assert!(!metrics.contains(stranger), "an unknown host got a label of its own");

            // A browser: the splash page at once, then the app once it is up.
            let began = Instant::now();
            let (status, body) = through_caddy(&http, &host, Some("text/html")).await;
            let splash = began.elapsed();
            println!("splash page answered in {splash:?}");
            assert_eq!(status, 503);
            assert!(body.contains("waking up"), "{body}");
            assert!(splash < Duration::from_secs(1));
            eventually("the browser's reload to reach the app", 30, || async {
                let (status, body) = through_caddy(&http, &host, Some("text/html")).await;
                (status == 200 && body.contains(APP_BODY)).then_some(())
            })
            .await;
            println!("wake seen by a browser reloading: {:?}", began.elapsed());
            assert!(!is_asleep(&client, &id).await);
            assert!(containers(&runtime, &id).await.iter().all(|c| c.running));

            // Traffic keeps it awake: a request a second for twice the policy time.
            for _ in 0..(2 * SLEEP_AFTER) {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let (status, _) = through_caddy(&http, &host, None).await;
                assert_eq!(status, 200);
                assert!(!is_asleep(&client, &id).await, "an app with traffic went to sleep");
            }

            // A plain client: held, then answered by the app. Sleep first.
            eventually("the app to sleep again", 60, || async {
                is_asleep(&client, &id).await.then_some(())
            })
            .await;
            eventually("its container to be stopped", 30, || async {
                let mine = containers(&runtime, &id).await;
                (mine.len() == 1 && !mine[0].running).then_some(())
            })
            .await;
            let before = containers(&runtime, &id).await[0].id.clone();
            let began = Instant::now();
            let (status, body) = through_caddy(&http, &host, Some("application/json")).await;
            let held = began.elapsed();
            println!("wake of an already created container, request held: {held:?}");
            assert_eq!(status, 200, "{body}");
            assert!(body.contains(APP_BODY));
            assert!(held < Duration::from_secs(10));
            let mine = containers(&runtime, &id).await;
            assert_eq!((mine.len(), mine[0].id.as_str()), (1, before.as_str()), "same container");
            let flip_began = Instant::now();
            eventually("caddy to take the waker out of the route", 30, || async {
                (!caddy_names_the_waker(&http, &admin, waker.addr()).await).then_some(())
            })
            .await;
            println!("route back to the app, after the held answer: {:?}", flip_began.elapsed());
            let (status, body) = through_caddy(&http, &host, None).await;
            assert!(status == 200 && body.contains(APP_BODY));

            // Deleting the workload removes the container, kept or not.
            store::delete_workload(&client, &id).await.unwrap();
            eventually("the container to be removed", 60, || async {
                containers(&runtime, &id).await.is_empty().then_some(())
            })
            .await;
            controller.abort();
        })
        .await;
    edge_task.abort();
}
