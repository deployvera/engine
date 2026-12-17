// SPDX-License-Identifier: AGPL-3.0-only
//! End-to-end test against a real Docker daemon. Skipped unless `DOCKER_TESTS=1` (CI sets it).

use agent::{docker, state::Containers};
use std::process::Command;
use std::time::Duration;

const IMAGE: &str = "alpine:3.20";

#[tokio::test]
async fn reports_the_lifecycle_of_a_real_container() {
    if std::env::var_os("DOCKER_TESTS").is_none() {
        eprintln!("DOCKER_TESTS not set, skipped");
        return;
    }
    let pulled = Command::new("docker").args(["pull", "-q", IMAGE]).status().unwrap();
    assert!(pulled.success(), "could not pull the image");

    let client = bollard::Docker::connect_with_local_defaults().unwrap();
    let mut containers = Containers::default();
    let name = format!("dv-agent-test-{}", std::process::id());
    let since = docker::unix_now();
    let run = {
        let name = name.clone();
        std::thread::spawn(move || {
            Command::new("docker")
                .args(["run", "--rm", "--name", &name, IMAGE, "sh", "-c", "exit 3"])
                .status()
                .unwrap()
        })
    };

    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    let follow = docker::follow(&client, &mut containers, since, move |change| {
        let _ = sender.send(change);
    });
    tokio::pin!(follow);
    let deadline = tokio::time::sleep(Duration::from_secs(60));
    tokio::pin!(deadline);
    let mut seen = Vec::new();
    loop {
        tokio::select! {
            result = &mut follow => panic!("event stream ended early: {result:?}"),
            _ = &mut deadline => panic!("no destroy event within 60 s; seen: {seen:?}"),
            Some(change) = receiver.recv() => {
                if change.name != name {
                    continue;
                }
                let destroyed = change.action == "destroy";
                seen.push(change);
                if destroyed {
                    break;
                }
            }
        }
    }

    assert_eq!(run.join().unwrap().code(), Some(3));
    let actions: Vec<_> = seen.iter().map(|change| change.action.as_str()).collect();
    for expected in ["create", "start", "die", "destroy"] {
        assert!(actions.contains(&expected), "missing {expected}: {actions:?}");
    }
    let died = seen.iter().find(|change| change.action == "die").unwrap();
    assert_eq!((died.state.as_str(), died.exit_code), ("exited", Some(3)));
    assert_eq!(seen.last().unwrap().state, "removed");
}
