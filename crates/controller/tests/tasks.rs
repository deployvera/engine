// SPDX-License-Identifier: FSL-1.1-ALv2
//! Scheduled tasks against real Postgres (`ENGINE_TEST_DATABASE_URL`): claiming, the caps, what a
//! run records, the history bound and the restart. The last test also needs Docker
//! (`DOCKER_TESTS`) and checks the real exec.

use contract::model::{ClientIpMode, Spec};
use contract::store::{self, NewWorkload, WorkloadPatch};
use contract::tasks::{self, MAX_TASKS_PER_WORKLOAD, RUNS_KEPT, TaskInput};
use controller::config::Config;
use controller::runtime::{ContainerSpec, DockerRuntime, Exec, Instance, Runtime};
use controller::tasks as jobs;
use controller::work::Ctx;
use std::sync::Mutex;
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio_postgres::Client;

/// One running container of release 1; `exec` answers with the command as the exit code.
struct Fake {
    workload: String,
    killed: Mutex<Vec<String>>,
}

impl Runtime for Fake {
    async fn start(&self, _spec: &ContainerSpec) -> Result<Instance, String> {
        Err("not used".into())
    }
    async fn stop(&self, _id: &str, _grace: Duration) -> Result<(), String> {
        Ok(())
    }
    async fn sick(&self) -> Result<Vec<(String, i64)>, String> {
        Ok(vec![(self.workload.clone(), 1)])
    }
    async fn list(&self) -> Result<Vec<Instance>, String> {
        Ok(vec![Instance {
            id: "c1".into(),
            workload: self.workload.clone(),
            release: 1,
            running: true,
            host_port: None,
            address: None,
            links: Vec::new(),
        }])
    }
    async fn is_running(&self, _id: &str) -> bool {
        true
    }
    async fn probe(&self, _port: u16, _path: &str) -> bool {
        true
    }
    async fn log_tail(&self, _id: &str, _lines: usize) -> String {
        String::new()
    }
    async fn exec(
        &self,
        _id: &str,
        command: &str,
        _tag: &str,
        _timeout: Duration,
    ) -> Result<Exec, String> {
        Ok(Exec { exit_code: command.parse().ok(), output: format!("ran {command}") })
    }
    async fn kill_tagged(&self, _id: &str, tag: &str) {
        self.killed.lock().unwrap().push(tag.to_owned());
    }
}

/// A database of this test's own: claims and the node's cap look at every row.
async fn database(name: &str) -> Option<(Client, Config)> {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return None;
    };
    let admin = contract::connect(&url).await.unwrap();
    let name = format!("engine_tasks_{name}_{}", std::process::id());
    admin.batch_execute(&format!("CREATE DATABASE {name}")).await.unwrap();
    let (server, _) = url.rsplit_once('/').unwrap();
    let url = format!("{server}/{name}");
    let mut client = contract::connect(&url).await.unwrap();
    contract::migrate(&mut client).await.unwrap();
    let config = Config {
        database_url: url,
        work_dir: std::env::temp_dir(),
        build_concurrency: 1,
        resync: Duration::from_secs(1),
        tools: Default::default(),
        policy: Default::default(),
    };
    Some((client, config))
}

#[tokio::test]
async fn a_sick_live_release_is_queued_once_and_only_while_it_is_live() {
    let Some((client, _)) = database("sick").await else { return };
    workload(&client, "sick").await;
    let fake = Fake { workload: "sick".into(), killed: Mutex::default() };
    let secrets = contract::notify::Secrets {
        kind: "slack".into(),
        target: "https://hooks.slack.com/services/x".into(),
        extra: String::new(),
    };
    let events = ["unhealthy".to_owned()];
    contract::notify::create(&client, "team", &secrets, &events).await.unwrap().unwrap();
    let count = "SELECT count(*) FROM engine.notifications";
    let report = || async {
        let views = controller::work::snapshot(&client, &fake).await.unwrap().views;
        controller::work::report_sick(&client, &fake, &views).await.unwrap();
        client.query_one(count, &[]).await.unwrap().get::<_, i64>(0)
    };
    assert_eq!(report().await, 0, "release 1 is not the live one");
    client.execute("UPDATE engine.workloads SET current_release = 1", &[]).await.unwrap();
    assert_eq!(report().await, 1);
    assert_eq!(report().await, 1);
}

async fn workload(client: &Client, id: &str) {
    let new = NewWorkload {
        id: id.into(),
        source: None,
        port: Some(8080),
        hosts: vec![],
        spec: Spec { client_ip_mode: ClientIpMode::Header, ..Spec::default() },
        replicas: 1,
        node_id: None,
    };
    store::create_workload(client, &new).await.unwrap();
}

fn input(command: &str) -> TaskInput {
    TaskInput {
        cron: "* * * * *".into(),
        command: command.into(),
        timeout_seconds: 5,
        enabled: true,
        service: None,
    }
}

async fn task_id(client: &Client, workload: &str, name: &str) -> i64 {
    client
        .query_one(
            "SELECT id FROM engine.scheduled_tasks WHERE workload_id = $1 AND name = $2",
            &[&workload, &name],
        )
        .await
        .unwrap()
        .get(0)
}

#[tokio::test]
async fn ticks_run_once_one_at_a_time_and_leave_a_bounded_history() {
    let Some((client, config)) = database("claim").await else { return };
    workload(&client, "app").await;
    let release = store::enqueue_image(&client, "app", "busybox:1", "test").await.unwrap();
    client
        .execute("UPDATE engine.workloads SET current_release = 1 WHERE id = 'app'", &[])
        .await
        .unwrap();
    assert_eq!(release.id, 1);

    for n in 0..MAX_TASKS_PER_WORKLOAD {
        assert!(tasks::put(&client, "app", &format!("t{n}"), &input("0")).await.unwrap().is_some());
    }
    assert!(tasks::put(&client, "app", "more", &input("0")).await.unwrap().is_none());
    // Replacing one of them is not one more.
    assert!(tasks::put(&client, "app", "t0", &input("3")).await.unwrap().is_some());

    let t0 = task_id(&client, "app", "t0").await;
    assert!(jobs::claim_tick(&client, t0, 100).await.unwrap());
    assert!(!jobs::claim_tick(&client, t0, 100).await.unwrap(), "the same tick");
    assert!(!jobs::claim_tick(&client, t0, 101).await.unwrap(), "a run is open: dropped");
    assert!(!jobs::claim_tick(&client, t0, 99).await.unwrap(), "no going back");
    let open = tasks::request_run(&client, "app", "t0").await.unwrap_err();
    assert!(open.is_unique_violation());

    // The node's cap holds the others back.
    for n in 1..MAX_TASKS_PER_WORKLOAD {
        tasks::request_run(&client, "app", &format!("t{n}")).await.unwrap().unwrap();
    }
    let runtime = Fake { workload: "app".into(), killed: Mutex::default() };
    let builds = Semaphore::new(1);
    let ctx = Ctx { client: &client, runtime: &runtime, config: &config, builds: &builds };
    let first = jobs::start_queued(&client).await.unwrap();
    assert_eq!(first.len(), jobs::MAX_RUNNING as usize);
    assert!(jobs::start_queued(&client).await.unwrap().is_empty());
    assert!(jobs::busy_workloads(&client).await.unwrap().contains("app"));
    for due in first {
        jobs::run(&ctx, due).await;
    }
    let done = tasks::runs(&client, "app", Some("t0"), 10).await.unwrap();
    assert_eq!(done.len(), 1);
    assert_eq!((done[0].status.as_str(), done[0].exit_code), ("failed", Some(3)));
    assert_eq!(done[0].output, "ran 3");
    assert_eq!(done[0].error.as_deref(), Some("exited with code 3"));
    let done = tasks::runs(&client, "app", Some("t1"), 10).await.unwrap();
    assert_eq!((done[0].status.as_str(), done[0].trigger.as_str()), ("succeeded", "manual"));

    // A restart closes what was open and kills what may still run.
    let second = jobs::start_queued(&client).await.unwrap();
    assert!(!second.is_empty());
    jobs::recover(&ctx).await.unwrap();
    assert!(jobs::busy_workloads(&client).await.unwrap().is_empty());
    assert_eq!(runtime.killed.lock().unwrap().len(), MAX_TASKS_PER_WORKLOAD as usize - 4);

    // The history is bounded; "hang" is what never finishes.
    tasks::put(&client, "app", "t0", &input("hang")).await.unwrap();
    for _ in 0..RUNS_KEPT + 3 {
        tasks::request_run(&client, "app", "t0").await.unwrap().unwrap();
        for due in jobs::start_queued(&client).await.unwrap() {
            jobs::run(&ctx, due).await;
        }
    }
    let kept = tasks::runs(&client, "app", Some("t0"), 100).await.unwrap();
    assert_eq!(kept.len(), RUNS_KEPT as usize);
    assert_eq!(kept[0].error.as_deref(), Some("did not finish within 5 s"));
}

#[tokio::test]
async fn a_pass_runs_what_is_due_and_nothing_for_stopped_or_disabled() {
    let Some((client, _)) = database("pass").await else { return };
    workload(&client, "app").await;
    assert!(jobs::pass(&client).await.unwrap().next_minute.is_none(), "nothing to wake for");
    tasks::put(&client, "app", "every", &input("0")).await.unwrap();

    let stop = |replicas| WorkloadPatch { replicas: Some(replicas), ..WorkloadPatch::default() };
    store::update_workload(&client, "app", &stop(0)).await.unwrap();
    assert!(jobs::pass(&client).await.unwrap().runs.is_empty());
    store::update_workload(&client, "app", &stop(1)).await.unwrap();
    assert!(tasks::set_enabled(&client, "app", "every", false).await.unwrap());
    assert!(jobs::pass(&client).await.unwrap().runs.is_empty());
    assert!(tasks::set_enabled(&client, "app", "every", true).await.unwrap());

    let pass = jobs::pass(&client).await.unwrap();
    assert_eq!(pass.runs.len(), 1);
    assert!(pass.next_minute.unwrap() <= Duration::from_secs(61));
    // Another process asking in the same minute gets nothing (unless the minute just turned,
    // and even then the open run holds it back).
    assert!(jobs::pass(&client).await.unwrap().runs.is_empty());

    assert!(tasks::delete(&client, "app", "every").await.unwrap());
    assert!(tasks::runs(&client, "app", None, 10).await.unwrap().is_empty());
}

#[tokio::test]
async fn a_real_container_runs_the_command_and_a_timeout_kills_its_processes() {
    if std::env::var("DOCKER_TESTS").is_err() {
        eprintln!("DOCKER_TESTS not set, skipped");
        return;
    }
    let runtime = DockerRuntime::connect().unwrap();
    let id = format!("x{}", std::process::id());
    let spec = ContainerSpec {
        name: format!("engine-{id}-r1"),
        // The image's own command keeps it running.
        image: "nginx:alpine".into(),
        workload: id.clone(),
        uid: "u".into(),
        release: 1,
        container_port: 80,
        env: vec![("GREETING".into(), "hello".into())],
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
    };
    let container = runtime.start(&spec).await.unwrap().id;
    let limit = Duration::from_secs(20);
    let done = runtime.exec(&container, "echo $GREETING; echo no >&2; exit 4", "t", limit).await;
    let done = done.unwrap();
    assert_eq!(done.exit_code, Some(4));
    assert!(done.output.contains("hello") && done.output.contains("no"), "{:?}", done.output);
    // The command is one argument: the host shell never sees it.
    let quoted = runtime.exec(&container, "echo \"a'b;$(id -u)\"", "t", limit).await.unwrap();
    assert_eq!(quoted.output.trim(), "a'b;0");

    let slow = "echo started; sleep 300 & sleep 300";
    let done = runtime.exec(&container, slow, "slow", Duration::from_secs(2)).await.unwrap();
    assert_eq!(done.exit_code, None);
    assert!(done.output.contains("started"));
    // The brackets keep the pattern from matching the shell that runs this very command.
    let left =
        runtime.exec(&container, "pgrep -f '[s]leep 300' | wc -l", "t", limit).await.unwrap();
    assert_eq!(left.output.trim(), "0", "the whole tree is gone");
    runtime.stop(&container, Duration::ZERO).await.unwrap();
}
