// SPDX-License-Identifier: FSL-1.1-ALv2
//! The health-gated swap: start the new container next to the live one, move traffic only once
//! it answers, then retire the old one. If the new one never becomes healthy it is removed and
//! the old one is untouched.
//!
//! The sequence follows the idea of kamal-proxy's deploy (wait until healthy, then switch, then
//! drain; keep the old target when the new one fails); no code was copied. See docs/prior-art.md.

use crate::runtime::{ContainerSpec, Instance, Runtime};
use builder::Log;
use contract::model::{DeployStep, Spec};
use std::time::Duration;
use tokio::time::{Instant, sleep};

pub(crate) const STOP_GRACE: Duration = Duration::from_secs(10);
const LOG_TAIL_LINES: usize = 40;

/// How a container is asked whether it is ready.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    /// GET this path on the published port.
    Http(String),
    /// Run this inside the container (databases).
    Exec(&'static [&'static str]),
}

impl Probe {
    pub(crate) fn of(spec: &Spec) -> Self {
        match &spec.database {
            Some(database) => Probe::Exec(database.probe()),
            None => Probe::Http(spec.health.path.clone()),
        }
    }

    /// The port to probe; a health command needs none. `None`: it needs one that is not there.
    pub(crate) fn port(&self, instance: &Instance) -> Option<u16> {
        instance.host_port.or(matches!(self, Probe::Exec(_)).then_some(0))
    }

    pub(crate) async fn passes<R: Runtime>(&self, runtime: &R, id: &str, port: u16) -> bool {
        match self {
            Probe::Http(path) => runtime.probe(port, path).await,
            Probe::Exec(command) => runtime.check(id, command).await,
        }
    }
}

impl std::fmt::Display for Probe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Probe::Http(path) => write!(f, "GET {path}"),
            Probe::Exec(command) => write!(f, "`{}`", command.join(" ")),
        }
    }
}

#[derive(Debug, Clone)]
pub struct Plan {
    pub spec: ContainerSpec,
    pub probe: Probe,
    /// Blanked in the container output copied to the release log.
    pub secrets: Vec<String>,
    pub timeout: Duration,
    pub interval: Duration,
    /// Failed probes in a row (after the start period) that end the wait early; 0: only the
    /// timeout does.
    pub retries: u32,
    /// Added to `timeout`; probes that fail during it are not counted.
    pub start_period: Duration,
    /// Runs in a one-off container of the image before the new one starts ([`pre_deploy`]).
    pub pre_deploy: Option<DeployStep>,
    /// Runs in the new container once it is healthy, before it may get traffic.
    pub post_deploy: Option<DeployStep>,
}

impl Plan {
    fn blanked(&self, line: &str) -> String {
        self.secrets.iter().fold(line.to_owned(), |line, secret| line.replace(secret, "***"))
    }
}

/// Starts the new container and waits until it is healthy. On failure the container is removed
/// and the error says why (with the container's last log lines when it exited).
pub async fn start_and_wait<R: Runtime>(
    runtime: &R,
    plan: &Plan,
    log: &Log,
) -> Result<Instance, String> {
    let instance = runtime.start(&plan.spec).await?;
    // A container with data gets the time to close it, also when it is being thrown away.
    let grace = if plan.spec.volumes.is_empty() { Duration::ZERO } else { STOP_GRACE };
    let Some(port) = plan.probe.port(&instance) else {
        // A container that already exited has no published port either; say what happened.
        let reason = if runtime.is_running(&instance.id).await {
            format!(
                "the container does not publish port {}: is the workload's port right?",
                plan.spec.container_port
            )
        } else {
            "the container exited before it became healthy".to_owned()
        };
        discard(runtime, &instance, plan, grace, log).await;
        return Err(reason);
    };
    let _ = log.send(format!("started {}, waiting for {}", plan.spec.name, plan.probe));

    let started = Instant::now();
    let grace_ends = started + plan.start_period;
    let deadline = grace_ends + plan.timeout;
    let mut failures = 0u32;
    loop {
        if !runtime.is_running(&instance.id).await {
            discard(runtime, &instance, plan, grace, log).await;
            return Err("the container exited before it became healthy".into());
        }
        if plan.probe.passes(runtime, &instance.id, port).await {
            let _ = log.send("healthy".to_owned());
            if let Some(step) = &plan.post_deploy
                && let Err(reason) =
                    run_step(runtime, &instance, plan, step, "post-deploy", log).await
            {
                discard(runtime, &instance, plan, grace, log).await;
                return Err(reason);
            }
            return Ok(instance);
        }
        if Instant::now() >= grace_ends {
            failures += 1;
            if plan.retries > 0 && failures >= plan.retries {
                discard(runtime, &instance, plan, grace, log).await;
                return Err(format!(
                    "no healthy answer from {} after {failures} failed probes in a row",
                    plan.probe
                ));
            }
        }
        if Instant::now() >= deadline {
            discard(runtime, &instance, plan, grace, log).await;
            return Err(format!(
                "no healthy answer from {} within {} s",
                plan.probe,
                (plan.start_period + plan.timeout).as_secs()
            ));
        }
        sleep(plan.interval).await;
    }
}

/// Runs `spec.pre_deploy` in a throwaway container of the new image: the app's variables and
/// networks, no volumes (the old container has them) and no port. It only sleeps, so the command
/// runs, times out and is logged exactly as a post-deploy command does.
pub async fn pre_deploy<R: Runtime>(runtime: &R, plan: &Plan, log: &Log) -> Result<(), String> {
    let Some(step) = &plan.pre_deploy else { return Ok(()) };
    let mut spec = plan.spec.clone();
    spec.name.push_str("-pre");
    spec.volumes = Vec::new();
    spec.publish = false;
    spec.command = None;
    // Longer than the command may take; a leftover of a crash is removed as an orphan.
    let sleep = format!("exec sleep {}", step.timeout_seconds + 60);
    spec.entrypoint = Some(vec!["/bin/sh".into(), "-c".into(), sleep]);
    let instance = runtime
        .start(&spec)
        .await
        .map_err(|error| format!("the pre-deploy command could not be run: {error}"))?;
    let result = run_step(runtime, &instance, plan, step, "pre-deploy", log).await;
    if let Err(error) = runtime.stop(&instance.id, Duration::ZERO).await {
        let _ = log.send(format!("could not remove the pre-deploy container: {error}"));
    }
    result
}

/// The command is not logged (it may hold a secret); what it prints is.
async fn run_step<R: Runtime>(
    runtime: &R,
    instance: &Instance,
    plan: &Plan,
    step: &DeployStep,
    name: &str,
    log: &Log,
) -> Result<(), String> {
    let _ = log.send(format!("running the {name} command"));
    let timeout = Duration::from_secs(step.timeout_seconds);
    let done = runtime
        .exec(&instance.id, &step.command, name, timeout)
        .await
        .map_err(|error| format!("the {name} command could not be run: {error}"))?;
    for line in done.output.lines() {
        let _ = log.send(plan.blanked(line));
    }
    match done.exit_code {
        Some(0) if runtime.is_running(&instance.id).await => {
            let _ = log.send(format!("the {name} command succeeded"));
            Ok(())
        }
        Some(0) => Err(format!("the container stopped during the {name} command")),
        Some(code) => Err(format!("the {name} command exited with code {code}")),
        None => Err(format!("the {name} command did not finish within {} s", step.timeout_seconds)),
    }
}

/// Copies the container's last output into the log, then removes it.
async fn discard<R: Runtime>(
    runtime: &R,
    instance: &Instance,
    plan: &Plan,
    grace: Duration,
    log: &Log,
) {
    let tail = runtime.log_tail(&instance.id, LOG_TAIL_LINES).await;
    if !tail.trim().is_empty() {
        let _ = log.send("--- container output ---".to_owned());
        for line in tail.lines() {
            // A server may quote a line of its configuration in an error.
            let _ = log.send(plan.blanked(line));
        }
        let _ = log.send("--- end of container output ---".to_owned());
    }
    if let Err(error) = runtime.stop(&instance.id, grace).await {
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
    use crate::runtime::Exec;
    use std::sync::Mutex;
    use tokio::sync::mpsc::unbounded_channel;

    /// A runtime whose containers answer after `healthy_after` probes (never when `None`).
    struct Fake {
        healthy_after: Option<usize>,
        exits: bool,
        probes: Mutex<usize>,
        stopped: Mutex<Vec<String>>,
        started: Mutex<Vec<ContainerSpec>>,
    }

    impl Fake {
        fn new(healthy_after: Option<usize>, exits: bool) -> Self {
            Self {
                healthy_after,
                exits,
                probes: Mutex::new(0),
                stopped: Mutex::new(vec![]),
                started: Mutex::new(vec![]),
            }
        }
    }

    impl Runtime for Fake {
        async fn start(&self, spec: &ContainerSpec) -> Result<Instance, String> {
            self.started.lock().unwrap().push(spec.clone());
            Ok(Instance {
                id: format!("c-{}", spec.release),
                workload: spec.workload.clone(),
                release: spec.release,
                running: true,
                host_port: Some(40_000),
                address: None,
                links: Vec::new(),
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
        async fn exec(
            &self,
            _id: &str,
            command: &str,
            _tag: &str,
            _timeout: Duration,
        ) -> Result<Exec, String> {
            // The command is the exit code; "hang" never finishes.
            Ok(Exec { exit_code: command.parse().ok(), output: "migrating\n".into() })
        }
    }

    fn plan(timeout_ms: u64) -> Plan {
        Plan {
            spec: ContainerSpec {
                name: "engine-app-r2".into(),
                image: "app:2".into(),
                workload: "app".into(),
                uid: "u".into(),
                release: 2,
                container_port: 8080,
                env: vec![],
                memory_bytes: None,
                nano_cpus: None,
                read_only: false,
                user: None,
                volumes: vec![],
                command: None,
                entrypoint: None,
                shm_bytes: None,
                publish: true,
                publish_at: None,
                networks: Vec::new(),
                cgroup_parent: None,
            },
            probe: Probe::Http("/".into()),
            secrets: Vec::new(),
            timeout: Duration::from_millis(timeout_ms),
            interval: Duration::from_millis(5),
            retries: 0,
            start_period: Duration::ZERO,
            pre_deploy: None,
            post_deploy: None,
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
    async fn the_pre_deploy_command_runs_in_a_throwaway_container_without_volumes() {
        for (command, wanted) in [("0", None), ("3", Some("pre-deploy command exited with code 3"))]
        {
            let runtime = Fake::new(Some(0), false);
            let (log, _lines) = unbounded_channel();
            let mut plan = plan(2_000);
            plan.spec.volumes = vec![("v".into(), "/data".into())];
            plan.spec.env = vec![("A".into(), "1".into())];
            plan.pre_deploy = Some(DeployStep { command: command.into(), timeout_seconds: 7 });
            let result = pre_deploy(&runtime, &plan, &log).await;
            assert_eq!(
                result.err().map(|e| e.contains(wanted.unwrap_or("-"))),
                wanted.map(|_| true)
            );
            let started = runtime.started.lock().unwrap();
            assert_eq!(started.len(), 1);
            let one = &started[0];
            assert!(one.volumes.is_empty() && !one.publish);
            assert_eq!((one.name.as_str(), &one.env), ("engine-app-r2-pre", &plan.spec.env));
            assert_eq!(one.entrypoint.as_ref().unwrap()[2], "exec sleep 67");
            assert_eq!(*runtime.stopped.lock().unwrap(), ["c-2"], "removed either way");
        }
    }

    #[tokio::test]
    async fn the_post_deploy_command_gates_the_release() {
        for (command, wanted) in [
            ("0", None),
            ("3", Some("exited with code 3")),
            ("hang", Some("did not finish within 7 s")),
        ] {
            let runtime = Fake::new(Some(0), false);
            let (log, mut lines) = unbounded_channel();
            let step = DeployStep { command: command.into(), timeout_seconds: 7 };
            let plan = Plan { post_deploy: Some(step), ..plan(2_000) };
            let result = start_and_wait(&runtime, &plan, &log).await;
            drop(log);
            let mut text = String::new();
            while let Some(line) = lines.recv().await {
                text.push_str(&line);
            }
            assert!(text.contains("migrating"), "{text}");
            match wanted {
                None => {
                    assert!(result.is_ok());
                    assert!(runtime.stopped.lock().unwrap().is_empty());
                }
                Some(wanted) => {
                    let error = result.unwrap_err();
                    assert!(error.contains(wanted), "{error}");
                    assert_eq!(*runtime.stopped.lock().unwrap(), ["c-2"]);
                }
            }
        }
    }

    #[tokio::test]
    async fn the_secret_is_blanked_in_the_copied_container_output() {
        let runtime = Fake::new(None, true);
        let (log, mut lines) = unbounded_channel();
        let plan = Plan { secrets: vec!["boom".into()], ..plan(60) };
        start_and_wait(&runtime, &plan, &log).await.unwrap_err();
        drop(log);
        let mut text = String::new();
        while let Some(line) = lines.recv().await {
            text.push_str(&line);
        }
        assert!(text.contains("***") && !text.contains("boom"), "{text}");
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
            address: None,
            links: Vec::new(),
        };
        retire(&runtime, &[old(1), old(0)], Duration::from_millis(1), &log).await;
        assert_eq!(*runtime.stopped.lock().unwrap(), ["c-1", "c-0"]);
    }

    #[tokio::test]
    async fn gives_up_after_the_configured_number_of_failed_probes() {
        let runtime = Fake::new(None, false);
        let (log, _lines) = unbounded_channel();
        let plan = Plan { retries: 3, ..plan(60_000) };
        let started = std::time::Instant::now();
        let error = start_and_wait(&runtime, &plan, &log).await.unwrap_err();
        assert!(error.contains("3 failed probes"), "{error}");
        assert_eq!(*runtime.probes.lock().unwrap(), 3);
        assert_eq!(*runtime.stopped.lock().unwrap(), ["c-2"]);
        assert!(started.elapsed() < Duration::from_secs(5), "ended long before the timeout");
    }

    #[tokio::test]
    async fn zero_retries_keeps_waiting_until_the_timeout() {
        let runtime = Fake::new(None, false);
        let (log, _lines) = unbounded_channel();
        let error = start_and_wait(&runtime, &plan(100), &log).await.unwrap_err();
        assert!(error.contains("within 0 s"), "{error}");
        assert!(*runtime.probes.lock().unwrap() > 3, "more probes than any small retry count");
    }

    #[tokio::test]
    async fn failures_in_the_start_period_are_not_counted_and_extend_the_wait() {
        let runtime = Fake::new(None, false);
        let (log, _lines) = unbounded_channel();
        let plan = Plan { retries: 2, start_period: Duration::from_millis(120), ..plan(60_000) };
        let started = std::time::Instant::now();
        let error = start_and_wait(&runtime, &plan, &log).await.unwrap_err();
        assert!(error.contains("2 failed probes"), "{error}");
        assert!(started.elapsed() >= Duration::from_millis(120));
        // 120 ms at 5 ms per probe is far more than the two that count.
        assert!(*runtime.probes.lock().unwrap() > 5);
    }

    #[tokio::test]
    async fn a_container_that_answers_in_the_start_period_is_healthy_at_once() {
        let runtime = Fake::new(Some(2), false);
        let (log, _lines) = unbounded_channel();
        let plan = Plan { retries: 1, start_period: Duration::from_secs(30), ..plan(1_000) };
        let started = std::time::Instant::now();
        start_and_wait(&runtime, &plan, &log).await.unwrap();
        assert_eq!(*runtime.probes.lock().unwrap(), 3);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn the_timeout_counts_from_the_end_of_the_start_period() {
        let runtime = Fake::new(None, false);
        let (log, _lines) = unbounded_channel();
        let plan = Plan { start_period: Duration::from_millis(100), ..plan(100) };
        let started = std::time::Instant::now();
        start_and_wait(&runtime, &plan, &log).await.unwrap_err();
        assert!(started.elapsed() >= Duration::from_millis(200));
    }
}
