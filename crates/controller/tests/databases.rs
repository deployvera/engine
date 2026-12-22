// SPDX-License-Identifier: FSL-1.1-ALv2
//! Managed databases against real Postgres and Docker (`ENGINE_TEST_DATABASE_URL` and
//! `DOCKER_TESTS` set; CI sets both): every engine and Postgres major goes live on its official
//! image, keeps its data over restart, redeploy and `kill -9`, gets its old container back after a
//! start that fails, is not redeployed by converge passes, and its password shows up nowhere.

mod common;

use contract::model::{Database, DatabaseEngine, Source, Spec, Workload, volume_name};
use contract::store::{self, NewWorkload};
use controller::config::Config;
use controller::runtime::{DockerRuntime, Instance, Runtime};
use std::future::Future;
use std::process::Command;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::task::{LocalSet, spawn_local};
use tokio_postgres::Client;

fn docker(args: &[&str]) -> String {
    let output = Command::new("docker").args(args).output().unwrap();
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    text.trim().to_owned()
}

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
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
}

async fn wait_for_status(client: &Client, workload: &str, release: i64, wanted: &str) {
    eventually(&format!("release {release} to be {wanted}"), 600, || async {
        let found = store::get_release(client, workload, release).await.unwrap()?;
        assert!(
            found.status == wanted || !["failed", "cancelled"].contains(&found.status.as_str()),
            "release {release} ended as {}, wanted {wanted}: {:?}",
            found.status,
            (found.error, found.log)
        );
        (found.status == wanted).then_some(())
    })
    .await;
}

async fn containers(runtime: &DockerRuntime, workload: &str) -> Vec<Instance> {
    let all = runtime.list().await.unwrap();
    all.into_iter().filter(|instance| instance.workload == workload).collect()
}

/// Writes `value` inside the container, as the database's own client.
fn write(database: &Database, container: &str, value: &str) {
    let answer = match database.engine {
        DatabaseEngine::Postgres => docker(&[
            "exec",
            container,
            "psql",
            "-U",
            "postgres",
            "-v",
            "ON_ERROR_STOP=1",
            "-c",
            &format!("CREATE TABLE IF NOT EXISTS t (v text); INSERT INTO t VALUES ('{value}')"),
        ]),
        DatabaseEngine::Redis => docker(&[
            "exec",
            container,
            "sh",
            "-c",
            &format!("REDISCLI_AUTH=\"$REDIS_PASSWORD\" redis-cli rpush t {value}"),
        ]),
    };
    assert!(!answer.contains("ERR"), "{answer}");
}

/// Everything written, read over TCP on the published loopback port with the password: what a
/// client does. `None` while the server does not answer.
async fn read(database: &Database, port: u16, password: &str) -> Option<Vec<String>> {
    match database.engine {
        DatabaseEngine::Postgres => {
            let url = format!(
                "host=127.0.0.1 port={port} user=postgres password={password} dbname=postgres"
            );
            let (client, connection) =
                tokio_postgres::connect(&url, tokio_postgres::NoTls).await.ok()?;
            let connection = spawn_local(connection);
            let rows = client.query("SELECT v FROM t ORDER BY ctid", &[]).await.ok()?;
            let major = client.query_one("SHOW server_version", &[]).await.ok()?;
            assert!(major.get::<_, String>(0).starts_with(&database.version));
            connection.abort();
            Some(rows.iter().map(|row| row.get(0)).collect())
        }
        DatabaseEngine::Redis => {
            let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.ok()?;
            let commands = format!("AUTH {password}\r\nLRANGE t 0 -1\r\nQUIT\r\n");
            stream.write_all(commands.as_bytes()).await.ok()?;
            let mut answer = String::new();
            stream.read_to_string(&mut answer).await.ok()?;
            // +OK, *<n>, then `$<len>` and the value for each, then +OK.
            let mut lines = answer.lines();
            if lines.next()? != "+OK" {
                return None;
            }
            let count: usize = lines.next()?.strip_prefix('*')?.parse().ok()?;
            Some(lines.skip(1).step_by(2).take(count).map(str::to_owned).collect())
        }
    }
}

/// The values, once the only container of the workload is the running one of `release`.
async fn served(
    runtime: &DockerRuntime,
    database: &Database,
    id: &str,
    release: i64,
    password: &str,
) -> (Vec<String>, String) {
    eventually(&format!("release {release} to serve alone"), 300, || async {
        let found = containers(runtime, id).await;
        let [only] = found.as_slice() else { return None };
        if only.release != release || !only.running {
            return None;
        }
        let values = read(database, only.host_port?, password).await?;
        Some((values, only.id.clone()))
    })
    .await
}

/// The password is in the container's environment and nowhere else an operator or client looks.
async fn assert_password_hidden(client: &Client, id: &str, container: &str, password: &str) {
    let command = docker(&["inspect", "-f", "{{json .Config.Cmd}} {{json .Args}}", container]);
    let processes =
        docker(&["exec", container, "sh", "-c", "cat /proc/[0-9]*/cmdline | tr '\\0' ' '"]);
    let logs = docker(&["logs", container]);
    let releases: String = client
        .query_one(
            "SELECT coalesce(string_agg(r::text, ' '), '') FROM engine.releases r
             WHERE workload_id = $1",
            &[&id],
        )
        .await
        .unwrap()
        .get(0);
    for (what, text) in
        [("command", command), ("processes", processes), ("logs", logs), ("releases", releases)]
    {
        assert!(!text.is_empty(), "{what}");
        assert!(!text.contains(password), "the password is in the {what}: {text}");
    }
}

async fn create(client: &Client, id: &str, database: &Database, password: &str) -> Workload {
    let mut spec = Spec { database: Some(database.clone()), ..Spec::default() };
    spec.health.interval_ms = 200;
    spec.apply_database();
    spec.validate().unwrap();
    let new = NewWorkload {
        id: id.to_owned(),
        source: Some(Source::Image { image: database.image() }),
        port: Some(database.port().into()),
        hosts: vec![],
        spec,
        replicas: 1,
        node_id: None,
    };
    let env = [(database.password_key().to_owned(), password.to_owned())];
    store::create_workload_with_env(client, &new, &env).await.unwrap()
}

async fn exercise(client: &Client, runtime: &DockerRuntime, database: &Database, id: &str) {
    let password = "Sx7-only_in.the~environment0";
    let what = format!("{:?} {}", database.engine, database.version);
    eprintln!("=== {what}");
    create(client, id, database, password).await;
    let events = common::Watch::start(id);
    let deploy = |image: String| async move {
        store::enqueue_image(client, id, &image, "image").await.unwrap().id
    };

    let first = deploy(database.image()).await;
    wait_for_status(client, id, first, "live").await;
    let (_, container) = eventually("the first container", 60, || async {
        let found = containers(runtime, id).await;
        found.first().map(|only| ((), only.id.clone()))
    })
    .await;
    write(database, &container, "one");
    assert_eq!(served(runtime, database, id, first, password).await.0, ["one"], "{what}");
    // The digest is what is recorded: a restart never changes the version.
    let pinned = store::get_workload(client, id).await.unwrap().unwrap().image;
    assert!(pinned.contains("@sha256:"), "{pinned}");
    let recorded = store::get_release(client, id, first).await.unwrap().unwrap().image;
    assert_eq!(recorded.as_deref(), Some(pinned.as_str()));
    assert_eq!(docker(&["inspect", "-f", "{{.HostConfig.ShmSize}}", &container]), "268435456");
    assert_password_hidden(client, id, &container, password).await;

    // Restart (the pinned digest) and redeploy (the tag, pulled again): the same data.
    let restart = deploy(pinned.clone()).await;
    wait_for_status(client, id, restart, "live").await;
    assert_eq!(served(runtime, database, id, restart, password).await.0, ["one"], "{what}");
    let redeploy = deploy(database.image()).await;
    wait_for_status(client, id, redeploy, "live").await;
    let (values, container) = served(runtime, database, id, redeploy, password).await;
    assert_eq!(values, ["one"], "{what}");
    write(database, &container, "two");
    // Redis flushes its append-only file every second.
    tokio::time::sleep(Duration::from_millis(1500)).await;

    // kill -9: the controller brings the same container back.
    docker(&["kill", "--signal=KILL", &container]);
    let (values, back) = served(runtime, database, id, redeploy, password).await;
    assert_eq!(values, ["one", "two"], "{what}");
    assert_eq!(back, container);

    // A start that fails (no database server in this image) brings the old container back.
    let broken = deploy("busybox:1".into()).await;
    wait_for_status(client, id, broken, "failed").await;
    let (values, back) = served(runtime, database, id, redeploy, password).await;
    assert_eq!(values, ["one", "two"], "{what}");
    assert_eq!(back, container);
    let report = store::get_release(client, id, broken).await.unwrap().unwrap();
    assert!(report.log.unwrap().contains("is running again"));

    // Several converge passes (2 s apart): no release, no new container.
    let count = || async { store::list_releases(client, id, 100).await.unwrap().len() };
    let releases = count().await;
    tokio::time::sleep(Duration::from_secs(15)).await;
    assert_eq!(count().await, releases, "{what}: a recovery loop");
    assert_eq!(served(runtime, database, id, redeploy, password).await.1, container);
    let routes = "SELECT count(*) FROM engine.routes WHERE workload_id = $1";
    assert_eq!(client.query_one(routes, &[&id]).await.unwrap().get::<_, i64>(0), 0);
    assert_password_hidden(client, id, &container, password).await;
    assert_eq!(events.most_at_once().0, 1, "{what}: two containers had the volume");
}

/// A Redis that quotes its configuration line in an error must not put the password in the log.
async fn a_quoted_configuration_line_is_blanked(client: &Client, id: &str) {
    // Stored behind the API's back: the API accepts no character that needs quoting.
    let bad = "two words of a password";
    client
        .execute("UPDATE engine.workload_env SET value = $2 WHERE workload_id = $1", &[&id, &bad])
        .await
        .unwrap();
    let image = store::get_workload(client, id).await.unwrap().unwrap().image;
    let release = store::enqueue_image(client, id, &image, "restart").await.unwrap().id;
    wait_for_status(client, id, release, "failed").await;
    let log = store::get_release(client, id, release).await.unwrap().unwrap().log.unwrap();
    assert!(log.contains("requirepass"), "the error quotes the line: {log}");
    assert!(log.contains("***") && !log.contains(bad), "{log}");
}

#[tokio::test(flavor = "current_thread")]
async fn databases_go_live_keep_their_data_and_keep_their_password_to_themselves() {
    let (Ok(url), Ok(_)) =
        (std::env::var("ENGINE_TEST_DATABASE_URL"), std::env::var("DOCKER_TESTS"))
    else {
        eprintln!("ENGINE_TEST_DATABASE_URL or DOCKER_TESTS not set, skipped");
        return;
    };
    let mut client = contract::connect(&url).await.unwrap();
    contract::migrate(&mut client).await.unwrap();
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
    let work_dir = tempfile::tempdir().unwrap();
    let config = Config {
        database_url: url.clone(),
        work_dir: work_dir.path().to_path_buf(),
        build_concurrency: 1,
        resync: Duration::from_secs(2),
        tools: builder::Tools::default(),
        policy: Default::default(),
    };
    let runtime = DockerRuntime::connect().unwrap();

    LocalSet::new()
        .run_until(async {
            let controller = spawn_local(async move {
                let runtime = DockerRuntime::connect().unwrap();
                loop {
                    let result = controller::run_with(&config, &runtime, None).await;
                    eprintln!("the controller stopped: {result:?}");
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
            });
            for (engine, version, short) in [
                (DatabaseEngine::Postgres, "16", "p16"),
                (DatabaseEngine::Postgres, "18", "p18"),
                (DatabaseEngine::Redis, "8", "r8"),
            ] {
                let database = Database { engine, version: version.into() };
                let id = format!("{short}-{:x}", now.as_nanos());
                exercise(&client, &runtime, &database, &id).await;
                if engine == DatabaseEngine::Redis {
                    a_quoted_configuration_line_is_blanked(&client, &id).await;
                }
                assert!(store::delete_workload(&client, &id).await.unwrap());
                eventually("the orphan to go", 120, || async {
                    containers(&runtime, &id).await.is_empty().then_some(())
                })
                .await;
                docker(&["volume", "rm", &volume_name(&id, "data")]);
            }
            controller.abort();
        })
        .await;
}
