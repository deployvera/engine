// SPDX-License-Identifier: FSL-1.1-ALv2
//! The container watch against real Postgres and Docker (`ENGINE_TEST_DATABASE_URL` and
//! `DOCKER_TESTS` set): a crashing container becomes one event row with a count, a running one an
//! instance and a sample.

use contract::model::{Source, Spec};
use contract::store::{self, NewWorkload};
use std::process::Command;
use std::time::Duration;

fn docker(args: &[&str]) -> bool {
    Command::new("docker").args(args).output().is_ok_and(|out| out.status.success())
}

#[tokio::test]
async fn a_crash_loop_is_counted_and_a_running_container_is_listed() {
    let (Ok(url), Ok(_)) =
        (std::env::var("ENGINE_TEST_DATABASE_URL"), std::env::var("DOCKER_TESTS"))
    else {
        eprintln!("ENGINE_TEST_DATABASE_URL or DOCKER_TESTS not set, skipped");
        return;
    };
    let mut client = contract::connect(&url).await.unwrap();
    contract::migrate(&mut client).await.unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
    let id = format!("s{:x}", now.as_nanos());
    let new = NewWorkload {
        id: id.clone(),
        source: Some(Source::Image { image: "busybox".into() }),
        port: None,
        hosts: vec![],
        spec: Spec::default(),
        replicas: 0,
        node_id: None,
    };
    store::create_workload(&client, &new).await.unwrap();
    let label = format!("engine.workload={id}");
    let (crasher, runner) = (format!("engine-{id}-r1"), format!("engine-{id}-r2"));
    let start = |name: &str, command: &str| {
        let args = ["run", "-d", "--name", name, "--label", "engine.managed=true", "--label"];
        let rest = [&label, "--restart", "on-failure:3", "busybox", "sh", "-c", command];
        assert!(docker(&[&args[..], &rest[..]].concat()));
    };
    let watch = controller::stats::run(&url);
    let check = async {
        // The stream must be open before the crashes.
        tokio::time::sleep(Duration::from_secs(2)).await;
        start(&runner, "sleep 600");
        start(&crasher, "sleep 1; exit 3");
        tokio::time::sleep(Duration::from_secs(65)).await;
        let bursts = contract::events::bursts(&client, Some(&id), 600, 10).await.unwrap();
        assert_eq!((bursts.len(), bursts[0].kind.as_str()), (1, "crash"), "{bursts:?}");
        assert!(bursts[0].count >= 3 && bursts[0].exit_code == Some(3), "{bursts:?}");
        let instances = contract::events::instances(&client).await.unwrap();
        assert!(instances.iter().any(|i| i.name == runner && i.state == "running"));
        // The gate's runner has a cgroup namespace of its own and cannot see its containers.
        let root = std::path::Path::new("/sys/fs/cgroup");
        if root.join("system.slice").is_dir() || root.join("docker").is_dir() {
            let samples = contract::events::series(&client, &id, 1, 300).await.unwrap();
            assert!(samples.iter().any(|p| p.mem > 0.0), "{samples:?}");
        } else {
            eprintln!("no container cgroups here, usage not checked");
        }
    };
    tokio::select! {
        () = watch => {}
        () = check => {}
    }
    docker(&["rm", "-f", &crasher, &runner]);
}
