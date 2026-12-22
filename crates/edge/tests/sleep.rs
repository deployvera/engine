// SPDX-License-Identifier: FSL-1.1-ALv2
//! Scale to zero end to end, against real Postgres, Docker and Caddy (`ENGINE_TEST_DATABASE_URL`,
//! `ENGINE_TEST_CADDY_ADMIN_URL` and `DOCKER_TESTS` set; CI sets all three, Caddy on the host
//! network): an app with `sleep_after_secs = 3` goes to sleep when idle (its container is kept,
//! stopped), a stranger's request wakes nothing, a browser gets the splash page at once, and a
//! plain client is held until the app answers. An app somebody is connected to is never stopped,
//! also when the connection predates a Caddy configuration load (the edge's own counters cannot
//! see that one). The measured times are printed, every phase with the seconds since the start of
//! the test; run with `--nocapture` (CI does) and `docs/scale-to-zero.md` records them.
//!
//! Caddy keeps idle connections to an upstream for 30 seconds after a request (the edge sets
//! `keep_alive.idle_timeout`), and the controller counts every established inbound connection as
//! "somebody is connected". So the phases are ordered to leave no such connection before a sleep:
//! requests through Caddy to the app itself come last, the first wake goes through the waker
//! (whose own client keeps none), and the final phase measures how long the last one lingers.

use contract::model::{Health, Source, Spec};
use contract::store::{self, NewWorkload};
use controller::config::{Config as ControllerConfig, Policy};
use controller::runtime::{DockerRuntime, Instance, Runtime};
use controller::sleep::Settings as SleepSettings;
use edge::ask::Hosts;
use edge::waker::Waker;
use edge::{Config, caddy::Options};
use std::future::Future;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tokio::task::{LocalSet, spawn_local};
use tokio_postgres::Client;

const LISTEN_PORT: u16 = 8080;
const IMAGE: &str = "traefik/whoami:v1.10";
const APP_BODY: &str = "Hostname:";
const SLEEP_AFTER: i32 = 3;
/// A request the app answers slowly, to be in progress while Caddy loads a configuration.
const LONG_REQUEST_SECS: u64 = 25;

fn epoch() -> Instant {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    *EPOCH.get_or_init(Instant::now)
}

/// One timestamped line: seconds since the first phase of the test.
fn phase(what: impl std::fmt::Display) {
    println!("[{:>7.2} s] {what}", epoch().elapsed().as_secs_f64());
}

/// Polls until `check` finds something; `None` after `seconds`.
async fn try_eventually<T, F, Fut>(what: &str, seconds: u64, mut check: F) -> Option<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    let began = Instant::now();
    let deadline = began + Duration::from_secs(seconds);
    loop {
        if let Some(found) = check().await {
            phase(format_args!("{what}: after {:.2} s", began.elapsed().as_secs_f64()));
            return Some(found);
        }
        if Instant::now() >= deadline {
            phase(format_args!("{what}: NOT seen within {seconds} s"));
            return None;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn eventually<T, F, Fut>(what: &str, seconds: u64, check: F) -> T
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Option<T>>,
{
    match try_eventually(what, seconds, check).await {
        Some(found) => found,
        None => panic!("timed out waiting for: {what}"),
    }
}

/// What the database and Docker say about the workload, printed when a wait ran out.
async fn dump(client: &Client, runtime: &DockerRuntime, id: &str) {
    let row = client
        .query_one(
            "SELECT asleep, sleep_after_secs, generation, observed_generation,
                    EXTRACT(EPOCH FROM now() - last_active_at)::float8
             FROM engine.workloads WHERE id = $1",
            &[&id],
        )
        .await;
    match row {
        Ok(row) => phase(format_args!(
            "state: asleep={} sleep_after={:?} generation={} observed={} idle={:.1?} s",
            row.get::<_, bool>(0),
            row.get::<_, Option<i32>>(1),
            row.get::<_, i64>(2),
            row.get::<_, i64>(3),
            row.get::<_, Option<f64>>(4),
        )),
        Err(error) => phase(format_args!("state: unreadable ({error})")),
    }
    for instance in containers(runtime, id).await {
        let state = std::process::Command::new("docker")
            .args(["inspect", "-f", "{{json .State}}", &instance.id])
            .output()
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
            .unwrap_or_else(|error| error.to_string());
        phase(format_args!(
            "container {}: listed running={} {state}",
            &instance.id[..12],
            instance.running
        ));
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
    through_caddy_path(http, host, "/", accept).await
}

async fn through_caddy_path(
    http: &reqwest::Client,
    host: &str,
    path: &str,
    accept: Option<&str>,
) -> (u16, String) {
    let mut request =
        http.get(format!("http://127.0.0.1:{LISTEN_PORT}{path}")).header("Host", host);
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
        health: Health {
            path: "/".into(),
            timeout_seconds: 120,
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
            hop: None,
            ..Default::default()
        },
        hop: None,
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

            // Deploy the image and wait until the app answers on its own port (not through Caddy:
            // Caddy would keep an idle connection to it, see the header).
            phase("deploying");
            store::enqueue_image(&client, &id, IMAGE, "image").await.unwrap();
            let upstream_port = eventually("the app to answer on its port", 240, || async {
                let mine = containers(&runtime, &id).await;
                let port = mine.iter().find(|c| c.running)?.host_port?;
                let body = http.get(format!("http://127.0.0.1:{port}/")).send().await.ok()?;
                body.text().await.ok()?.contains(APP_BODY).then_some(port)
            })
            .await;
            let first = containers(&runtime, &id).await.remove(0);
            eventually("no connection to be left from the readiness probes", 10, || async {
                (runtime.inbound_connections(&first.id, 80).await == Ok(0)).then_some(())
            })
            .await;

            // Sleep: idle for the policy time, container kept but stopped, route at the waker.
            store::set_sleep_policy(&client, &id, Some(SLEEP_AFTER)).await.unwrap();
            let idle_since = Instant::now();
            phase(format_args!(
                "policy set (sleep after {SLEEP_AFTER} s), app on port {upstream_port}"
            ));
            if try_eventually("the idle app to sleep", 60, || async {
                is_asleep(&client, &id).await.then_some(())
            })
            .await
            .is_none()
            {
                dump(&client, &runtime, &id).await;
                panic!("the idle app did not go to sleep");
            }
            println!("went to sleep {:?} after the policy was set", idle_since.elapsed());
            wait_stopped(&client, &runtime, &id, "its container to be stopped but kept").await;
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

            // A plain client: held, then answered by the app. The first wake goes through the
            // waker, so Caddy opens no connection to the app itself.
            let before = containers(&runtime, &id).await[0].id.clone();
            let began = Instant::now();
            let (status, body) = through_caddy(&http, &host, Some("application/json")).await;
            let held = began.elapsed();
            phase(format_args!("wake of an already created container, request held: {held:?}"));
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
            let container = containers(&runtime, &id).await.remove(0);
            eventually("the waker to keep no connection to the app", 10, || async {
                (runtime.inbound_connections(&container.id, 80).await == Ok(0)).then_some(())
            })
            .await;

            // Somebody is connected (a raw connection straight to the app, which no counter of
            // Caddy sees): the idle app must stay up, past its policy and the minimum awake time.
            let port = container.host_port.unwrap();
            let held_open = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            eventually("the connection to show in the container", 10, || async {
                (runtime.inbound_connections(&container.id, 80).await == Ok(1)).then_some(())
            })
            .await;
            let guarded = Instant::now();
            while guarded.elapsed() < Duration::from_secs(4 * SLEEP_AFTER as u64) {
                assert!(
                    !is_asleep(&client, &id).await,
                    "an app with an open connection went to sleep"
                );
                assert!(containers(&runtime, &id).await.iter().all(|c| c.running));
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            phase(format_args!(
                "held a connection open for {:?}: the app stayed awake",
                guarded.elapsed()
            ));
            // Closed: now it is idle and sleeps within the normal time (the idle clock restarted
            // at the last look, so at most two policy periods).
            drop(held_open);
            let closed = Instant::now();
            if try_eventually("the app to sleep after the connection closed", 30, || async {
                is_asleep(&client, &id).await.then_some(())
            })
            .await
            .is_none()
            {
                dump(&client, &runtime, &id).await;
                panic!("the app did not sleep after the connection was closed");
            }
            println!("slept {:?} after the connection closed", closed.elapsed());
            wait_stopped(&client, &runtime, &id, "its container to be stopped after the close")
                .await;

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

            // A request that is still running when Caddy loads a new configuration is invisible
            // to the edge's counters from then on; the open connection still keeps the app up.
            let long = {
                let (http, host) = (http.clone(), host.clone());
                tokio::spawn(async move {
                    through_caddy_path(&http, &host, &format!("/?wait={LONG_REQUEST_SECS}s"), None)
                        .await
                })
            };
            tokio::time::sleep(Duration::from_secs(1)).await;
            let reload_host = format!("reload.{host}");
            client
                .execute(
                    "INSERT INTO engine.routes (host, upstreams) VALUES ($1, ARRAY['127.0.0.1:1'])",
                    &[&reload_host],
                )
                .await
                .unwrap();
            eventually("caddy to load the changed table", 30, || async {
                let url = format!("{admin}/config/apps/http/servers/engine/routes");
                let routes = http.get(url).send().await.unwrap().text().await.unwrap();
                routes.contains(&reload_host).then_some(())
            })
            .await;
            let guarded = Instant::now();
            while guarded.elapsed() < Duration::from_secs(4 * SLEEP_AFTER as u64) {
                assert!(!is_asleep(&client, &id).await, "an app with a request in progress slept");
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            let (status, body) = long.await.unwrap();
            assert_eq!(status, 200, "the long request was cut off: {body}");
            phase("the long request survived a configuration load and was answered");
            client
                .execute("DELETE FROM engine.routes WHERE host = $1", &[&reload_host])
                .await
                .unwrap();

            // A configuration load closes Caddy's idle upstream connections, so wait for the
            // removal above to be loaded and only then make the request that is measured.
            eventually("caddy to load the table without the extra route", 30, || async {
                let url = format!("{admin}/config/apps/http/servers/engine/routes");
                let routes = http.get(url).send().await.unwrap().text().await.unwrap();
                (!routes.contains(&reload_host)).then_some(())
            })
            .await;
            let (status, _) = through_caddy(&http, &host, None).await;
            assert_eq!(status, 200);
            // The last request left an idle connection from Caddy to the app, which counts as "somebody
            // is connected" until Caddy drops it (`keep_alive.idle_timeout`, 30 s; its default of
            // 2 minutes was the floor of every sleep policy). Measured from the end of that request.
            let idle = Instant::now();
            let slept = try_eventually("the app to sleep after its last request", 90, || async {
                is_asleep(&client, &id).await.then_some(())
            })
            .await;
            println!("slept {:?} after the last request through Caddy", idle.elapsed());
            assert!(slept.is_some() && idle.elapsed() < Duration::from_secs(60));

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

/// Waits for the workload's single container to be listed as not running; prints the state of
/// everything when it is not.
async fn wait_stopped(client: &Client, runtime: &DockerRuntime, id: &str, what: &str) {
    let seen = try_eventually(what, 30, || async {
        let mine = containers(runtime, id).await;
        (mine.len() == 1 && !mine[0].running).then_some(())
    })
    .await;
    if seen.is_none() {
        dump(client, runtime, id).await;
        panic!("timed out waiting for: {what}");
    }
}
