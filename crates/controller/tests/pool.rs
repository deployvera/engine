// SPDX-License-Identifier: FSL-1.1-ALv2
//! A resource pool that is not there (`ENGINE_TEST_DATABASE_URL`, no Docker): a workload whose
//! container is gone is redeployed only once its pool is back, and until then no failed release is
//! left behind, because nothing would try that again.

use contract::model::{Source, Spec};
use contract::store::{self, NewWorkload};
use controller::config::{Config, Policy};
use controller::runtime::{ContainerSpec, Instance, Runtime};
use controller::work::{self, Ctx};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::sync::Semaphore;

const SLICE: &str = "deployvera-dv0123456789abcdef0123456789abcdef.slice";

struct Fake {
    pool: Cell<bool>,
}

impl Runtime for Fake {
    async fn check_pool(&self, slice: &str) -> Result<(), String> {
        assert_eq!(slice, SLICE);
        if self.pool.get() { Ok(()) } else { Err("not on this host".into()) }
    }
    async fn start(&self, _spec: &ContainerSpec) -> Result<Instance, String> {
        Err("not used".into())
    }
    async fn stop(&self, _id: &str, _grace: Duration) -> Result<(), String> {
        Ok(())
    }
    async fn list(&self) -> Result<Vec<Instance>, String> {
        Ok(Vec::new())
    }
    async fn is_running(&self, _id: &str) -> bool {
        false
    }
    async fn probe(&self, _port: u16, _path: &str) -> bool {
        false
    }
    async fn log_tail(&self, _id: &str, _lines: usize) -> String {
        String::new()
    }
}

#[tokio::test]
async fn a_lost_container_waits_for_its_pool() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let admin = contract::connect(&url).await.unwrap();
    let name = format!("engine_pool_{}", std::process::id());
    admin.batch_execute(&format!("CREATE DATABASE {name}")).await.unwrap();
    let url = format!("{}/{name}", url.rsplit_once('/').unwrap().0);
    let mut client = contract::connect(&url).await.unwrap();
    contract::migrate(&mut client).await.unwrap();
    let new = NewWorkload {
        id: "app".into(),
        source: Some(Source::Image { image: "app:1".into() }),
        port: Some(80),
        hosts: vec![],
        spec: Spec { cgroup_parent: Some(SLICE.into()), ..Spec::default() },
        replicas: 1,
        node_id: None,
    };
    store::create_workload(&client, &new).await.unwrap();
    let live = store::enqueue_image(&client, "app", "app:1", "test").await.unwrap().id;
    client
        .execute(
            "WITH r AS (UPDATE engine.releases SET status = 'live' WHERE id = $1)
             UPDATE engine.workloads SET current_release = $1, image = 'app:1' WHERE id = 'app'",
            &[&live],
        )
        .await
        .unwrap();

    let config = Config {
        database_url: url,
        work_dir: std::env::temp_dir(),
        build_concurrency: 1,
        resync: Duration::from_secs(1),
        tools: Default::default(),
        policy: Policy::default(),
    };
    let fake = Fake { pool: Cell::new(false) };
    let builds = Semaphore::new(1);
    let ctx = Ctx { client: &client, runtime: &fake, config: &config, builds: &builds };
    let releases = async || -> i64 {
        client.query_one("SELECT count(*) FROM engine.releases", &[]).await.unwrap().get(0)
    };

    let mut known = BTreeMap::new();
    controller::pool::watch(&client, &fake, &mut known).await.unwrap();
    assert_eq!(known.get("app").map(String::as_str), Some("not on this host"));
    work::converge_job(&ctx, "app").await;
    assert_eq!(releases().await, 1, "nothing is queued while the pool is missing");

    fake.pool.set(true);
    controller::pool::watch(&client, &fake, &mut known).await.unwrap();
    assert!(known.is_empty());
    work::converge_job(&ctx, "app").await;
    assert_eq!(releases().await, 2, "the live image is queued again");
}
