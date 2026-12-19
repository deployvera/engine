// SPDX-License-Identifier: AGPL-3.0-only
//! The health-gated swap: start the new container next to the live one, move traffic only once
//! it answers, then retire the old one. If the new one never becomes healthy it is removed and
//! the old one is untouched.
//!
//! The sequence follows the idea of kamal-proxy's deploy (wait until healthy, then switch, then
//! drain; keep the old target when the new one fails); no code was copied. See docs/prior-art.md.

use crate::runtime::{ContainerSpec, Instance, Runtime};
use builder::Log;
use std::time::Duration;
use tokio::time::{Instant, sleep};

const STOP_GRACE: Duration = Duration::from_secs(10);
const LOG_TAIL_LINES: usize = 40;

#[derive(Debug, Clone)]
pub struct Plan {
    pub spec: ContainerSpec,
    pub health_path: String,
    pub timeout: Duration,
    pub interval: Duration,
}

/// Starts the new container and waits until it is healthy. On failure the container is removed
/// and the error says why (with the container's last log lines when it exited).
pub async fn start_and_wait<R: Runtime>(
    runtime: &R,
    plan: &Plan,
    log: &Log,
) -> Result<Instance, String> {
    let instance = runtime.start(&plan.spec).await?;
    let Some(port) = instance.host_port else {
        // A container that already exited has no published port either; say what happened.
        let reason = if runtime.is_running(&instance.id).await {
            format!(
                "the container does not publish port {}: is the workload's port right?",
                plan.spec.container_port
            )
        } else {
            "the container exited before it became healthy".to_owned()
        };
        discard(runtime, &instance, log).await;
        return Err(reason);
    };
    let _ = log.send(format!(
        "started {}, waiting for GET {} on port {port}",
        plan.spec.name, plan.health_path
    ));

    let deadline = Instant::now() + plan.timeout;
    loop {
        if !runtime.is_running(&instance.id).await {
            discard(runtime, &instance, log).await;
            return Err("the container exited before it became healthy".into());
        }
        if runtime.probe(port, &plan.health_path).await {
            let _ = log.send("healthy".to_owned());
            return Ok(instance);
        }
        if Instant::now() >= deadline {
            discard(runtime, &instance, log).await;
            return Err(format!(
                "no healthy answer from GET {} within {} s",
                plan.health_path,
                plan.timeout.as_secs()
            ));
        }
        sleep(plan.interval).await;
    }
}

/// Copies the container's last output into the log, then removes it.
async fn discard<R: Runtime>(runtime: &R, instance: &Instance, log: &Log) {
    let tail = runtime.log_tail(&instance.id, LOG_TAIL_LINES).await;
    if !tail.trim().is_empty() {
        let _ = log.send("--- container output ---".to_owned());
        for line in tail.lines() {
            let _ = log.send(line.to_owned());
        }
        let _ = log.send("--- end of container output ---".to_owned());
    }
    if let Err(error) = runtime.stop(&instance.id, Duration::ZERO).await {
        let _ = log.send(format!("could not remove the failed container: {error}"));
    }
}

/// Lets requests in flight finish, then stops the replaced containers.
pub async fn retire<R: Runtime>(runtime: &R, old: &[Instance], drain: Duration, log: &Log) {
    if old.is_empty() {
        return;
    }
    sleep(drain).await;
    for instance in old {
        match runtime.stop(&instance.id, STOP_GRACE).await {
            Ok(()) => {
                let _ = log.send(format!("retired the container of release {}", instance.release));
            }
            Err(error) => {
                let _ = log.send(format!("could not stop release {}: {error}", instance.release));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use tokio::sync::mpsc::unbounded_channel;

    /// A runtime whose containers answer after `healthy_after` probes (never when `None`).
    struct Fake {
        healthy_after: Option<usize>,
        exits: bool,
        probes: Mutex<usize>,
        stopped: Mutex<Vec<String>>,
    }

    impl Fake {
        fn new(healthy_after: Option<usize>, exits: bool) -> Self {
            Self { healthy_after, exits, probes: Mutex::new(0), stopped: Mutex::new(vec![]) }
        }
    }

    impl Runtime for Fake {
        async fn start(&self, spec: &ContainerSpec) -> Result<Instance, String> {
            Ok(Instance {
                id: format!("c-{}", spec.release),
                workload: spec.workload.clone(),
                release: spec.release,
                running: true,
                host_port: Some(40_000),
            })
        }
        async fn stop(&self, id: &str, _grace: Duration) -> Result<(), String> {
            self.stopped.lock().unwrap().push(id.to_owned());
            Ok(())
        }
        async fn list(&self) -> Result<Vec<Instance>, String> {
            Ok(vec![])
        }
        async fn is_running(&self, _id: &str) -> bool {
            !self.exits
        }
        async fn probe(&self, _port: u16, _path: &str) -> bool {
            let mut probes = self.probes.lock().unwrap();
            *probes += 1;
            self.healthy_after.is_some_and(|after| *probes > after)
        }
        async fn log_tail(&self, _id: &str, _lines: usize) -> String {
            "boom\n".into()
        }
    }

    fn plan(timeout_ms: u64) -> Plan {
        Plan {
            spec: ContainerSpec {
                name: "engine-app-r2".into(),
                image: "app:2".into(),
                workload: "app".into(),
                release: 2,
                container_port: 8080,
                env: vec![],
                memory_bytes: None,
                nano_cpus: None,
                read_only: false,
                user: None,
            },
            health_path: "/".into(),
            timeout: Duration::from_millis(timeout_ms),
            interval: Duration::from_millis(5),
        }
    }

    #[tokio::test]
    async fn moves_on_once_the_container_answers() {
        let runtime = Fake::new(Some(3), false);
        let (log, _lines) = unbounded_channel();
        let instance = start_and_wait(&runtime, &plan(2_000), &log).await.unwrap();
        assert_eq!(instance.release, 2);
        assert_eq!(*runtime.probes.lock().unwrap(), 4);
        assert!(runtime.stopped.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn removes_the_new_container_when_it_never_becomes_healthy() {
        let runtime = Fake::new(None, false);
        let (log, mut lines) = unbounded_channel();
        let error = start_and_wait(&runtime, &plan(60), &log).await.unwrap_err();
        assert!(error.contains("no healthy answer"), "{error}");
        assert_eq!(*runtime.stopped.lock().unwrap(), ["c-2"]);
        drop(log);
        let mut text = String::new();
        while let Some(line) = lines.recv().await {
            text.push_str(&line);
        }
        assert!(text.contains("boom"));
    }

    #[tokio::test]
    async fn gives_up_at_once_when_the_container_exits() {
        let runtime = Fake::new(Some(0), true);
        let (log, _lines) = unbounded_channel();
        let error = start_and_wait(&runtime, &plan(5_000), &log).await.unwrap_err();
        assert!(error.contains("exited"), "{error}");
        assert_eq!(*runtime.probes.lock().unwrap(), 0);
        assert_eq!(*runtime.stopped.lock().unwrap(), ["c-2"]);
    }

    #[tokio::test]
    async fn retire_stops_every_old_container() {
        let runtime = Fake::new(Some(0), false);
        let (log, _lines) = unbounded_channel();
        let old = |release| Instance {
            id: format!("c-{release}"),
            workload: "app".into(),
            release,
            running: true,
            host_port: None,
        };
        retire(&runtime, &[old(1), old(0)], Duration::from_millis(1), &log).await;
        assert_eq!(*runtime.stopped.lock().unwrap(), ["c-1", "c-0"]);
    }
}
