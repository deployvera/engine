// SPDX-License-Identifier: AGPL-3.0-only
// TEMP probe, removed before the final commit.
use contract::model::{Health, Source, Spec};
use contract::store::{self, NewWorkload};
use controller::config::{Config as ControllerConfig, Policy};
use controller::runtime::{DockerRuntime, Runtime};
use edge::ask::Hosts;
use edge::{Config, caddy::Options};
use std::time::{Duration, Instant};
use tokio::task::{LocalSet, spawn_local};

#[tokio::test(flavor = "current_thread")]
async fn probe_caddy_keepalive() {
    let (Ok(url), Ok(admin), Ok(_)) = (
        std::env::var("ENGINE_TEST_DATABASE_URL"),
        std::env::var("ENGINE_TEST_CADDY_ADMIN_URL"),
        std::env::var("DOCKER_TESTS"),
    ) else {
        return;
    };
    let mut client = contract::connect(&url).await.unwrap();
    contract::migrate(&mut client).await.unwrap();
    let nonce =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let id = format!("p{nonce:x}");
    let host = format!("{id}.probe.example");
    let image = "traefik/whoami:v1.10";
    let spec = Spec {
        health: Health { path: "/".into(), timeout_seconds: 120, interval_ms: 200 },
        drain_seconds: 0,
        ..Spec::default()
    };
    store::create_workload(
        &client,
        &NewWorkload {
            id: id.clone(),
            source: Some(Source::Image { image: image.into() }),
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
    let controller_runtime = DockerRuntime::connect().unwrap();
    let runtime = DockerRuntime::connect().unwrap();
    let edge_config = Config {
        database_url: url.clone(),
        admin_url: admin.clone(),
        options: Options {
            listen: vec![":8080".into()],
            automatic_https: false,
            on_demand_ask: None,
            internal_ca: false,
        },
        resync: Duration::from_secs(1),
    };
    let edge_task = tokio::spawn(async move {
        let hosts = Hosts::default();
        let _ = edge::run_with(&edge_config, &hosts, None).await;
    });
    let http = reqwest::Client::builder().pool_max_idle_per_host(0).build().unwrap();
    LocalSet::new()
        .run_until(async {
            let controller = spawn_local(async move {
                let _ = controller::run_with(&controller_config, &controller_runtime, None).await;
            });
            store::enqueue_image(&client, &id, image, "image").await.unwrap();
            let deadline = Instant::now() + Duration::from_secs(240);
            loop {
                let r = http.get("http://127.0.0.1:8080/").header("Host", &host).send().await;
                if let Ok(r) = r {
                    if r.status() == 200 && r.text().await.unwrap_or_default().contains("Hostname:") {
                        break;
                    }
                }
                assert!(Instant::now() < deadline);
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
            let container = runtime.list().await.unwrap().into_iter().find(|c| c.workload == id).unwrap();
            let began = Instant::now();
            // one more request, then watch
            http.get("http://127.0.0.1:8080/").header("Host", &host).send().await.unwrap();
            println!("PROBE last request at 0 s");
            let mut changed = false;
            for second in 0..150 {
                let n = runtime.inbound_connections(&container.id, 80).await;
                println!("PROBE t={}s established={:?}", began.elapsed().as_secs(), n);
                if second == 20 && !changed {
                    changed = true;
                    client.execute("INSERT INTO engine.routes (host, upstreams) VALUES ($1, ARRAY['127.0.0.1:1'])", &[&format!("{id}x.probe.example")]).await.unwrap();
                    println!("PROBE added a route at t={}s", began.elapsed().as_secs());
                }
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            store::delete_workload(&client, &id).await.unwrap();
            let _ = client.execute("DELETE FROM engine.routes WHERE host = $1", &[&format!("{id}x.probe.example")]).await;
            controller.abort();
        })
        .await;
    edge_task.abort();
}
