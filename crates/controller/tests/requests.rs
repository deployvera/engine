// SPDX-License-Identifier: FSL-1.1-ALv2
//! The controller's answers to the API (`controller::requests`) against real Postgres
//! (`ENGINE_TEST_DATABASE_URL`) and a runtime of this test: what it refuses, that only containers
//! of the workload are touched, and in which part a task runs. The last test also needs Docker
//! (`DOCKER_TESTS`) and reads a real volume.

use contract::model::{Spec, volume_name};
use contract::registries::Login;
use contract::requests::{self, Answer, Ask, DEPLOYING, LINK, Listing, NOT_FOUND, Part};
use contract::requests::{NO_CONTAINER, NOT_A_FILE, PartAction, STOPPED};
use contract::store::{self, NewWorkload};
use contract::tasks::{self, TaskInput};
use controller::runtime::{
    ComposeContainer, ContainerSpec, DockerRuntime, Exec, Instance, Runtime,
};
use serde_json::json;
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;
use tokio_postgres::Client;

/// The image "ghcr.io/o/app:1" is here, no registry answers. Two stacks with a "web" each; notes what is done to which container.
#[derive(Default)]
struct Fake {
    done: Mutex<Vec<String>>,
}

impl Runtime for Fake {
    async fn start(&self, _spec: &ContainerSpec) -> Result<Instance, String> {
        Err("not used".into())
    }
    async fn stop(&self, _id: &str, _grace: Duration) -> Result<(), String> {
        Ok(())
    }
    async fn list(&self) -> Result<Vec<Instance>, String> {
        let one = |workload: &str, release, running| Instance {
            id: format!("{workload}-r{release}"),
            workload: workload.into(),
            release,
            running,
            host_port: None,
            address: None,
            links: vec![],
        };
        Ok(vec![
            one("plain", 1, true),
            one("plain", 2, true),
            one("plain", 3, false),
            one("x", 9, true),
        ])
    }
    async fn is_running(&self, _id: &str) -> bool {
        true
    }
    async fn probe(&self, _port: u16, _path: &str) -> bool {
        true
    }
    async fn log_tail(&self, id: &str, lines: usize) -> String {
        format!("{lines} lines of {id}")
    }
    async fn exec(
        &self,
        id: &str,
        command: &str,
        _tag: &str,
        _timeout: Duration,
    ) -> Result<Exec, String> {
        self.done.lock().unwrap().push(format!("{command} in {id}"));
        Ok(Exec { exit_code: Some(0), output: String::new() })
    }
    async fn compose_containers(&self) -> Result<Vec<ComposeContainer>, String> {
        let one = |workload: &str, service: &str| ComposeContainer {
            id: format!("{workload}-{service}"),
            workload: workload.into(),
            release: 1,
            service: service.into(),
            running: true,
            edge_ip: None,
        };
        Ok(vec![one("other", "web"), one("app", "web"), one("app", "db")])
    }
    async fn part(&self, container: &ComposeContainer) -> Result<Part, String> {
        Ok(Part { service: container.service.clone(), ..Part::default() })
    }
    async fn image_id(&self, _image: &str) -> Result<String, String> {
        Ok("sha256:here".into())
    }
    async fn fetch(&self, _image: &str, login: Option<&Login>) -> Result<(), String> {
        assert!(login.is_none());
        Err("the registry is down".into())
    }
    async fn act(&self, id: &str, action: PartAction) -> Result<(), String> {
        self.done.lock().unwrap().push(format!("{action:?} {id}"));
        Ok(())
    }
}

/// A database of this test's own, and its address.
async fn database(name: &str) -> Option<(Client, String)> {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return None;
    };
    let admin = contract::connect(&url).await.unwrap();
    let name = format!("engine_requests_{name}_{}", std::process::id());
    admin.batch_execute(&format!("CREATE DATABASE {name}")).await.unwrap();
    let (server, _) = url.rsplit_once('/').unwrap();
    let url = format!("{server}/{name}");
    let mut client = contract::connect(&url).await.unwrap();
    contract::migrate(&mut client).await.unwrap();
    Some((client, url))
}

fn config(database_url: String) -> controller::config::Config {
    controller::config::Config {
        database_url,
        work_dir: std::env::temp_dir(),
        build_concurrency: 1,
        resync: Duration::from_secs(1),
        tools: Default::default(),
        policy: Default::default(),
    }
}

async fn workload(client: &Client, id: &str, spec: serde_json::Value) {
    let new = NewWorkload {
        id: id.into(),
        source: None,
        port: None,
        hosts: vec![],
        spec: serde_json::from_value::<Spec>(spec).unwrap(),
        replicas: 1,
        node_id: None,
    };
    store::create_workload(client, &new).await.unwrap();
}

async fn ask(client: &Client, workload: &str, ask: Ask) -> Result<Answer, String> {
    let id = requests::send(client, Some(workload), &ask).await.unwrap().unwrap();
    for _ in 0..600 {
        if let Some(done) = requests::take(client, id).await.unwrap() {
            return done;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no answer to {ask:?}");
}

#[tokio::test]
async fn only_the_workloads_own_parts_are_touched_and_not_while_it_deploys_or_is_stopped() {
    let Some((client, url)) = database("parts").await else { return };
    let compose = json!({"strategy": "compose", "compose": {"text": "services: {}"}});
    workload(&client, "app", compose).await;
    workload(&client, "plain", json!({})).await;
    let runtime = Fake::default();
    let tools = builder::Tools::default();
    let act = |service: &str, action| Ask::Act { service: service.into(), action };
    let test = async {
        let parts = ask(&client, "app", Ask::Parts).await.unwrap().value;
        let names: Vec<_> =
            parts.as_array().unwrap().iter().map(|p| p["service"].clone()).collect();
        assert_eq!(names, ["db", "web"]);
        let log = Ask::Logs { service: Some("db".into()), lines: 7 };
        let log = ask(&client, "app", log).await.unwrap().content.unwrap();
        assert_eq!(log, b"7 lines of app-db");
        let log = Ask::Logs { service: None, lines: 7 };
        let log = ask(&client, "plain", log).await.unwrap().content.unwrap();
        assert_eq!(log, b"7 lines of plain-r2", "the newest running container of this workload");
        let log = Ask::Logs { service: None, lines: 7 };
        assert_eq!(ask(&client, "app", log).await.unwrap_err(), NO_CONTAINER);

        ask(&client, "app", act("web", PartAction::Restart)).await.unwrap();
        assert_eq!(*runtime.done.lock().unwrap(), ["Restart app-web"]);
        let refused = ask(&client, "app", act("nope", PartAction::Stop)).await.unwrap_err();
        assert_eq!(refused, NO_CONTAINER);
        assert!(ask(&client, "plain", act("web", PartAction::Stop)).await.is_err());
        // A registry question never belongs to a workload.
        assert!(ask(&client, "app", Ask::Registry { host: "x.io".into() }).await.is_err());

        let release = store::enqueue_build(&client, "app", None).await.unwrap().id;
        let status = "UPDATE engine.releases SET status = $2 WHERE id = $1";
        client.execute(status, &[&release, &"deploying"]).await.unwrap();
        let refused = ask(&client, "app", act("web", PartAction::Restart)).await.unwrap_err();
        assert_eq!(refused, DEPLOYING);
        client.execute(status, &[&release, &"failed"]).await.unwrap();
        client.execute("UPDATE engine.workloads SET replicas = 0", &[]).await.unwrap();
        let refused = ask(&client, "app", act("web", PartAction::Start)).await.unwrap_err();
        assert_eq!(refused, STOPPED);
        assert_eq!(runtime.done.lock().unwrap().len(), 1, "nothing else was touched");

        // Not among the workload's volumes, whatever the API let through.
        let look = Ask::Files { volume: "engine_other_data".into(), path: String::new() };
        assert_eq!(ask(&client, "app", look).await.unwrap_err(), "no such volume");
    };
    tokio::select! {
        () = controller::requests::run(&url, &runtime, &tools) => {}
        () = test => {}
    }
}

#[tokio::test]
async fn a_saved_command_runs_by_hand_only_and_in_its_own_part() {
    let Some((client, url)) = database("command").await else { return };
    let compose = json!({"strategy": "compose", "compose": {"text": "services: {}"}});
    workload(&client, "app", compose).await;
    let release = store::enqueue_build(&client, "app", None).await.unwrap().id;
    client.execute("UPDATE engine.workloads SET current_release = $1", &[&release]).await.unwrap();
    let input: TaskInput =
        serde_json::from_value(json!({"command": "clear", "service": "db"})).unwrap();
    tasks::put(&client, "app", "cache", &input).await.unwrap().unwrap();
    let pass = controller::tasks::pass(&client).await.unwrap();
    assert!(pass.runs.is_empty() && pass.next_minute.is_none(), "it has no time");

    let runtime = Fake::default();
    let config = config(url);
    let builds = tokio::sync::Semaphore::new(1);
    let (client, runtime) = (&client, &runtime);
    let ctx = controller::work::Ctx { client, runtime, config: &config, builds: &builds };
    tasks::request_run(client, "app", "cache").await.unwrap().unwrap();
    for due in controller::tasks::start_queued(client).await.unwrap() {
        controller::tasks::run(&ctx, due).await;
    }
    let runs = tasks::runs(client, "app", None, 5).await.unwrap();
    assert_eq!(runs[0].status, "succeeded", "{runs:?}");
    assert_eq!(*runtime.done.lock().unwrap(), ["clear in app-db"]);
}

#[tokio::test]
async fn a_customer_gets_an_image_of_a_former_login_only_when_it_is_the_live_one() {
    let Some((client, url)) = database("images").await else { return };
    for id in ["dv-app", "own"] {
        workload(&client, id, json!({})).await;
    }
    let (runtime, builds) = (Fake::default(), tokio::sync::Semaphore::new(1));
    let config = config(url);
    let ctx = controller::work::Ctx {
        client: &client,
        runtime: &runtime,
        config: &config,
        builds: &builds,
    };
    let fetch = |workload| controller::registries::fetch(&ctx, workload, "ghcr.io/o/app:1");
    assert!(fetch("dv-app").await.is_ok(), "there never was a login");
    // One that was deleted, and one that cannot be opened: neither stops the operator's own.
    let sql = "INSERT INTO engine.registry_credentials (host, username, password)
               VALUES ('ghcr.io', '', NULL), ('x.io', 'u', 'engine-sealed:v1:0:AAAA')";
    client.execute(sql, &[]).await.unwrap();
    assert!(fetch("own").await.is_ok());
    assert_eq!(fetch("dv-app").await.unwrap_err(), "the registry is down");

    let release = store::enqueue_build(&client, "dv-app", None).await.unwrap().id;
    let live = "UPDATE engine.workloads SET current_release = $1 WHERE id = 'dv-app'";
    client.execute(live, &[&release]).await.unwrap();
    assert!(fetch("dv-app").await.is_err(), "nobody knows which image that release runs");
    controller::registries::remember(&ctx, release, "x", Some("sha256:other".into())).await;
    assert!(fetch("dv-app").await.is_err(), "the tag was moved");
    client.execute("UPDATE engine.releases SET image_digest = NULL", &[]).await.unwrap();
    controller::registries::remember(&ctx, release, "x", None).await;
    assert!(fetch("dv-app").await.is_ok());
}

#[tokio::test]
async fn one_volume_request_is_claimed_at_a_time_and_none_that_was_given_up() {
    let Some((client, _)) = database("claims").await else { return };
    workload(&client, "app", json!({})).await;
    let mut ids = Vec::new();
    for one in [Ask::Sizes, Ask::Sizes, Ask::Sizes, Ask::Parts, Ask::Parts] {
        ids.push(requests::send(&client, Some("app"), &one).await.unwrap().unwrap());
    }
    let claim = |limit, volumes| {
        let claimed = requests::claim(&client, limit, volumes);
        async { claimed.await.unwrap().iter().map(|one| one.id).collect::<Vec<_>>() }
    };
    assert_eq!(claim(1, false).await, [ids[3]], "the others pass a reader");
    let mut both = claim(4, true).await;
    both.sort();
    assert_eq!(both, [ids[0], ids[4]]);
    assert!(claim(4, false).await.is_empty());
    assert!(requests::give_up(&client, ids[1]).await.unwrap());
    assert_eq!(claim(4, true).await, [ids[2]]);
}

fn docker(args: &[&str]) {
    let done = Command::new("docker").args(args).output().unwrap();
    assert!(done.status.success(), "docker {args:?}: {}", String::from_utf8_lossy(&done.stderr));
}

#[tokio::test]
async fn a_real_volume_is_listed_measured_and_read_and_a_link_leads_nowhere() {
    if std::env::var("DOCKER_TESTS").is_err() {
        eprintln!("DOCKER_TESTS not set, skipped");
        return;
    }
    let Some((client, url)) = database("volume").await else { return };
    let id = format!("vol{}", std::process::id());
    workload(&client, &id, json!({"volumes": [{"name": "data", "path": "/data"}]})).await;
    let uid = store::get_workload(&client, &id).await.unwrap().unwrap().uid;
    let volume = volume_name(&id, "data");
    let [owner, uid] =
        [format!("{}={id}", contract::LABEL_WORKLOAD), format!("{}={uid}", contract::LABEL_UID)];
    docker(&["volume", "create", "--label", &owner, "--label", &uid, &volume]);
    let fill = "cd /v && mkdir 'a b' && echo hello > 'a b/x.txt' && ln -s /etc/passwd out && \
                ln -s 'a b' in && mkfifo pipe";
    let mount = format!("{volume}:/v");
    docker(&["run", "--rm", "-v", &mount, "busybox", "sh", "-c", fill]);

    let runtime = DockerRuntime::connect().unwrap();
    let tools = builder::Tools::default();
    let files = |path: &str| Ask::Files { volume: "data".into(), path: path.into() };
    let file = |path: &str| Ask::File { volume: "data".into(), path: path.into() };
    let test = async {
        let root = ask(&client, &id, files("")).await.unwrap().value;
        let root: Listing = serde_json::from_value(root).unwrap();
        let names: Vec<_> = root.entries.iter().map(|e| (&*e.name, &*e.kind)).collect();
        assert_eq!(names, [("a b", "dir"), ("in", "link"), ("out", "link"), ("pipe", "other")]);
        let read = ask(&client, &id, file("a b/x.txt")).await.unwrap().content.unwrap();
        assert_eq!(read, b"hello\n");
        for (path, why) in [
            ("out", LINK),
            ("in/x.txt", LINK),
            ("nope", NOT_FOUND),
            ("a b", NOT_A_FILE),
            ("pipe", NOT_A_FILE),
        ] {
            assert_eq!(ask(&client, &id, file(path)).await.unwrap_err(), why, "{path}");
        }
        assert!(ask(&client, &id, files("../..")).await.is_err());
        let sizes = ask(&client, &id, Ask::Sizes).await.unwrap().value;
        assert!(sizes["data"].as_u64().unwrap() > 0, "{sizes}");
    };
    tokio::select! {
        () = controller::requests::run(&url, &runtime, &tools) => {}
        () = test => {}
    }
    docker(&["volume", "rm", &volume]);
}
