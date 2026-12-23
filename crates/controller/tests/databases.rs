// SPDX-License-Identifier: FSL-1.1-ALv2
//! Managed databases against real Postgres and Docker (`ENGINE_TEST_DATABASE_URL` and
//! `DOCKER_TESTS` set; CI sets both): every engine and Postgres major goes live on its official
//! image, keeps its data over restart, redeploy and `kill -9`, gets its old container back after a
//! start that fails, is not redeployed by converge passes, and its password shows up nowhere. An
//! interrupted first initialization is done again, and only linked applications reach a database.
//! Every engine is backed up, restored into a new database, compared and linked in place of the old.

mod common;

use contract::backups;
use contract::model::{
    Database, DatabaseEngine, DatabaseLink, Source, Spec, Workload, volume_name,
};
use contract::store::{self, NewWorkload, WorkloadPatch};
use controller::config::{Config, Policy};
use controller::link::network_name;
use controller::runtime::{DockerRuntime, Instance, Runtime};
use controller::watch::Watched;
use futures_util::stream::{self, StreamExt};
use std::cell::Cell;
use std::future::Future;
use std::io::Write as _;
use std::process::Command;
use std::time::{Duration, Instant};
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

/// A shell command that runs `script` (without single quotes) in the client of MySQL, MariaDB or
/// MongoDB. `password` is a shell word; all three want it on loopback too.
fn client(database: &Database, password: &str, script: &str) -> String {
    match database.engine {
        DatabaseEngine::Mysql => {
            format!("MYSQL_PWD={password} mysql -h 127.0.0.1 -uroot app -NBe '{script}'")
        }
        DatabaseEngine::Mariadb => {
            format!("MYSQL_PWD={password} mariadb -h 127.0.0.1 -uroot app -NBe '{script}'")
        }
        DatabaseEngine::Mongodb => format!(
            "HOME=/tmp PASSWORD={password} mongosh --quiet --norc --nodb --eval '\
             db = connect(\"mongodb://127.0.0.1/admin\"); \
             db.auth(\"root\", process.env.PASSWORD); db = db.getSiblingDB(\"app\"); {script}'"
        ),
        _ => unreachable!("they have their own"),
    }
}

/// [`client`] with the password the container was started with.
fn own_client(database: &Database, script: &str) -> String {
    client(database, &format!("\"${}\"", database.password_key()), script)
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
        DatabaseEngine::Redis | DatabaseEngine::Valkey => docker(&[
            "exec",
            container,
            "sh",
            "-c",
            &format!("REDISCLI_AUTH=\"$REDIS_PASSWORD\" redis-cli rpush t {value}"),
        ]),
        DatabaseEngine::Mysql | DatabaseEngine::Mariadb => {
            let sql = format!(
                "CREATE TABLE IF NOT EXISTS t (n int AUTO_INCREMENT PRIMARY KEY, v text); \
                 INSERT INTO t (v) VALUES (\"{value}\")"
            );
            docker(&["exec", container, "sh", "-c", &own_client(database, &sql)])
        }
        DatabaseEngine::Mongodb => {
            let js = format!("db.t.insertOne({{v: \"{value}\"}}); print(1)");
            docker(&["exec", container, "sh", "-c", &own_client(database, &js)])
        }
    };
    assert!(!answer.contains("ERR") && !answer.contains("Error"), "{answer}");
}

/// Everything written, read with the password over the container's own network address (loopback
/// is trusted by the image; any other address wants the password). `None` while the server does
/// not answer.
fn read(database: &Database, container: &str, password: &str) -> Option<Vec<String>> {
    let script = match database.engine {
        DatabaseEngine::Postgres => format!(
            "PGPASSWORD='{password}' psql -h \"$(hostname -i | cut -d' ' -f1)\" -U postgres -At \
             -c 'SHOW server_version' -c 'SELECT v FROM t ORDER BY ctid'"
        ),
        DatabaseEngine::Redis | DatabaseEngine::Valkey => {
            format!("REDISCLI_AUTH='{password}' redis-cli --raw lrange t 0 -1")
        }
        DatabaseEngine::Mysql | DatabaseEngine::Mariadb => {
            client(database, password, "SELECT version(); SELECT v FROM t ORDER BY n")
        }
        DatabaseEngine::Mongodb => client(
            database,
            password,
            "print(db.version()); db.t.find().sort({_id: 1}).toArray().forEach(d => print(d.v))",
        ),
    };
    let output =
        Command::new("docker").args(["exec", container, "sh", "-c", &script]).output().unwrap();
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    if !output.status.success() || text.contains("ERR") || text.contains("NOAUTH") {
        return None;
    }
    let mut lines = text.lines().map(str::to_owned);
    if !matches!(database.engine, DatabaseEngine::Redis | DatabaseEngine::Valkey) {
        assert!(lines.next()?.starts_with(&database.version), "{text}");
    }
    Some(lines.collect())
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
        assert_eq!(only.host_port, None, "a database publishes no port");
        Some((read(database, &only.id, password)?, only.id.clone()))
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

/// A volume whose first initialization was killed: what the image takes for a finished one is
/// there, the rest is not.
async fn interrupt_initdb(database: &Database, workload: &Workload) {
    let volume = volume_name(&workload.id, "data");
    let labels = [
        "engine.managed=true".to_owned(),
        format!("engine.workload={}", workload.id),
        format!("engine.uid={}", workload.uid),
    ];
    let mut args = vec!["volume", "create"];
    for label in &labels {
        args.extend(["--label", label.as_str()]);
    }
    args.push(&volume);
    docker(&args);
    let path = &workload.spec.volumes[0].path;
    let (data, made) = match (database.engine, database.version.as_str()) {
        (DatabaseEngine::Postgres, "16") => (format!("{path}/pgdata"), "PG_VERSION"),
        (DatabaseEngine::Postgres, version) => (format!("{path}/{version}/docker"), "PG_VERSION"),
        (DatabaseEngine::Mongodb, _) => (format!("{path}/data"), "WiredTiger"),
        _ => (format!("{path}/data"), "mysql"),
    };
    let user = workload.spec.user.as_deref().unwrap();
    let command = database.command(1 << 29);
    let name = format!("interrupted-{}", workload.id);
    let mount = format!("{volume}:{path}");
    let image = database.image();
    let other_password = format!("{}=never-the-real-one-0000", database.password_key());
    let settings: Vec<String> =
        database.settings().iter().map(|(key, value)| format!("{key}={value}")).collect();
    let mut args = vec!["run", "-d", "--name", &name, "--user", user, "-v", &mount];
    args.extend(["-e", &other_password]);
    for setting in &settings {
        args.extend(["-e", setting]);
    }
    args.push(&image);
    args.extend(command.iter().map(String::as_str));
    docker(&args);
    eventually("the first initialization to start", 60, || async {
        let output = Command::new("docker")
            .args(["exec", &name, "test", "-e", &format!("{data}/{made}")])
            .status()
            .unwrap();
        output.success().then_some(())
    })
    .await;
    docker(&["kill", "--signal=KILL", &name]);
    docker(&["rm", "-f", &name]);
    let marker = format!("test -e {data}.initialising && echo interrupted");
    let found = docker(&["run", "--rm", "-v", &mount, &image, "sh", "-c", &marker]);
    assert_eq!(found, "interrupted", "the run was not cut short in time");
}

/// Those a database can have; only MongoDB has the second.
fn remove_volumes(id: &str) {
    for name in ["data", "configdb"] {
        docker(&["volume", "rm", &volume_name(id, name)]);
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
    let mut env = vec![(database.password_key().to_owned(), password.to_owned())];
    env.extend(database.settings().iter().map(|(key, value)| ((*key).into(), (*value).into())));
    store::create_workload_with_env(client, &new, &env).await.unwrap()
}

async fn exercise(client: &Client, runtime: &DockerRuntime, database: &Database, id: &str) {
    let password = "Sx7-only_in.the~environment0";
    let what = format!("{:?} {}", database.engine, database.version);
    eprintln!("=== {what}");
    let workload = create(client, id, database, password).await;
    // The deploy below must notice the unfinished volume and initialize it again: the password of
    // the interrupted run would otherwise be the one in force, or the server would not let anyone
    // in over the network.
    if !matches!(database.engine, DatabaseEngine::Redis | DatabaseEngine::Valkey) {
        interrupt_initdb(database, &workload).await;
    }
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

const APP_IMAGE: &str = "engine-test/linked-app:1";

/// An application that serves HTTP and has the database clients.
fn build_app_image() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("Dockerfile"),
        "FROM postgres:18-alpine\n\
         COPY --from=busybox:musl /bin/busybox /busybox\n\
         ENTRYPOINT []\n\
         CMD [\"/busybox\", \"httpd\", \"-f\", \"-p\", \"8080\", \"-h\", \"/tmp\"]\n",
    )
    .unwrap();
    let out = docker(&["build", "-q", "-t", APP_IMAGE, dir.path().to_str().unwrap()]);
    assert!(out.contains("sha256:"), "{out}");
}

async fn create_app(client: &Client, id: &str, links: &[(&str, Option<&str>)]) {
    let mut spec = Spec { databases: link_list(links), ..Spec::default() };
    spec.health.interval_ms = 200;
    spec.drain_seconds = 0;
    spec.validate().unwrap();
    let new = NewWorkload {
        id: id.to_owned(),
        source: Some(Source::Image { image: APP_IMAGE.into() }),
        port: Some(8080),
        hosts: vec![],
        spec,
        replicas: 1,
        node_id: None,
    };
    store::create_workload(client, &new).await.unwrap();
}

fn link_list(links: &[(&str, Option<&str>)]) -> Vec<DatabaseLink> {
    links
        .iter()
        .map(|(id, env)| DatabaseLink { id: (*id).into(), env: env.map(str::to_owned) })
        .collect()
}

async fn relink(client: &Client, id: &str, links: &[(&str, Option<&str>)]) {
    let mut spec = store::get_workload(client, id).await.unwrap().unwrap().spec;
    spec.databases = link_list(links);
    let patch = WorkloadPatch { spec: Some(spec), ..WorkloadPatch::default() };
    store::update_workload(client, id, &patch).await.unwrap();
}

async fn live(client: &Client, runtime: &DockerRuntime, id: &str, image: &str) -> String {
    let release = store::enqueue_image(client, id, image, "image").await.unwrap().id;
    wait_for_status(client, id, release, "live").await;
    eventually(&format!("{id} to run alone"), 120, || async {
        let found = containers(runtime, id).await;
        let [only] = found.as_slice() else { return None };
        (only.release == release && only.running).then(|| only.id.clone())
    })
    .await
}

fn succeeds(container: &str, script: &str) -> bool {
    Command::new("docker")
        .args(["exec", container, "sh", "-c", script])
        .output()
        .unwrap()
        .status
        .success()
}

/// Does `container` get a TCP connection to the database by name or by any of its addresses?
fn reaches(container: &str, database: &str, addresses: &str) -> bool {
    std::iter::once(database)
        .chain(addresses.split_whitespace())
        .any(|host| succeeds(container, &format!("nc -z -w 2 {host} 5432")))
}

const QUERY: &str = "psql \"$POSTGRES_URL\" -Atc 'select 1'";

async fn links(client: &Client, runtime: &DockerRuntime, nonce: u128) {
    eprintln!("=== links");
    let database = Database { engine: DatabaseEngine::Postgres, version: "18".into() };
    let [db, app, other] = ["ldb", "lapp", "lother"].map(|name| format!("{name}-{nonce:x}"));
    let password = "Zk3-linked_password.for~apps";
    create(client, &db, &database, password).await;
    create_app(client, &app, &[(&db, Some("POSTGRES_URL"))]).await;
    create_app(client, &other, &[]).await;
    let network = network_name(&app, &db);
    let exists =
        |name: &str| !docker(&["network", "ls", "-q", "-f", &format!("name={name}")]).is_empty();

    // The application first: it gets its network and variable before the database runs.
    let mut app_container = live(client, runtime, &app, APP_IMAGE).await;
    let mut db_container = live(client, runtime, &db, &database.image()).await;
    let outsider = live(client, runtime, &other, APP_IMAGE).await;
    let addresses = |container: &str| {
        docker(&[
            "inspect",
            "-f",
            "{{range .NetworkSettings.Networks}}{{.IPAddress}} {{end}}",
            container,
        ])
    };
    assert!(succeeds(&app_container, QUERY), "the linked app connects by name");
    assert!(!reaches(&outsider, &db, &addresses(&db_container)), "an unlinked app reached it");
    let internal = docker(&["network", "inspect", "-f", "{{.Internal}}", &network]);
    assert_eq!(internal, "true");
    // Outgoing traffic, and with it the transparent hop, still goes through `engine`.
    let gateway =
        docker(&["network", "inspect", "-f", "{{(index .IPAM.Config 0).Gateway}}", "engine"]);
    for container in [&app_container, &db_container] {
        let route = docker(&["exec", container, "ip", "route", "show", "default"]);
        assert!(route.starts_with(&format!("default via {gateway} ")), "{route}");
        assert!(
            !docker(&["inspect", "-f", "{{json .HostConfig.PortBindings}}", container])
                .contains("5432")
        );
    }

    // Both restarted: the names still resolve.
    db_container = live(client, runtime, &db, &database.image()).await;
    app_container = live(client, runtime, &app, APP_IMAGE).await;
    eventually("the linked app to connect again", 30, || async {
        succeeds(&app_container, QUERY).then_some(())
    })
    .await;

    // A link added to running containers opens the path at once; the variable waits for a deploy.
    relink(client, &other, &[(&db, None)]).await;
    eventually("the new link", 30, || async {
        succeeds(&outsider, &format!("nc -z -w 2 {db} 5432")).then_some(())
    })
    .await;
    assert!(!succeeds(&outsider, "test -n \"$POSTGRES_URL\""));
    // Two applications of one database are not on a network together.
    assert!(!succeeds(&outsider, &format!("nc -z -w 2 {app} 8080")));
    assert!(!succeeds(&app_container, &format!("nc -z -w 2 {other} 8080")));

    // Unlinked: closed without a deploy, and the network is gone.
    relink(client, &app, &[]).await;
    eventually("the network to go", 30, || async { (!exists(&network)).then_some(()) }).await;
    assert!(!reaches(&app_container, &db, &addresses(&db_container)), "still reachable");
    app_container = live(client, runtime, &app, APP_IMAGE).await;
    assert!(!succeeds(&app_container, "test -n \"$POSTGRES_URL\""));

    // Passes change nothing further, and no release appears by itself.
    let count = || async { store::list_releases(client, &db, 100).await.unwrap().len() };
    let releases = count().await;
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert_eq!(count().await, releases, "a recovery loop");

    // A deleted application takes its network with it; the database keeps running.
    let remaining = network_name(&other, &db);
    assert!(exists(&remaining));
    assert!(store::delete_workload(client, &other).await.unwrap());
    eventually("its network to go", 60, || async { (!exists(&remaining)).then_some(()) }).await;
    assert_eq!(containers(runtime, &db).await[0].id, db_container);

    let releases: String = client
        .query_one(
            "SELECT coalesce(string_agg(r::text, ' '), '') FROM engine.releases r
             WHERE workload_id IN ($1, $2)",
            &[&app, &db],
        )
        .await
        .unwrap()
        .get(0);
    assert!(!releases.contains(password), "{releases}");
    for id in [&app, &db] {
        assert!(store::delete_workload(client, id).await.unwrap());
        eventually("the orphan to go", 120, || async {
            containers(runtime, id).await.is_empty().then_some(())
        })
        .await;
    }
    remove_volumes(&db);
}

/// Fills a database with a bit of everything a dump could lose.
fn fill(database: &Database, container: &str) {
    let script = match database.engine {
        DatabaseEngine::Postgres => {
            "psql -XqU postgres -v ON_ERROR_STOP=1 -c \"\
             CREATE EXTENSION pg_trgm; CREATE SCHEMA shop; CREATE ROLE owner_only; \
             CREATE TABLE shop.orders (id serial PRIMARY KEY, note text) PARTITION BY RANGE (id); \
             CREATE TABLE shop.orders_1 PARTITION OF shop.orders FOR VALUES FROM (1) TO (9999999); \
             INSERT INTO shop.orders (note) SELECT md5(random()::text) FROM generate_series(1, 200000); \
             CREATE TABLE \\\"odd name\\\" (v text); ALTER TABLE \\\"odd name\\\" OWNER TO owner_only; \
             INSERT INTO \\\"odd name\\\" VALUES ('ışık'); SELECT lo_from_bytea(77, 'large');\" \
             && psql -XqU postgres -c 'CREATE DATABASE second'"
            .to_owned()
        }
        DatabaseEngine::Mysql | DatabaseEngine::Mariadb => own_client(
            database,
            // The routine's body holds a line that looks like a table of the dump.
            "SET NAMES utf8mb4; CREATE DATABASE second; \
             CREATE TABLE orders (id int AUTO_INCREMENT PRIMARY KEY, note varchar(64)); \
             INSERT INTO orders (note) VALUES (uuid()), (uuid()), (uuid()), (uuid()); \
             INSERT INTO orders (note) SELECT uuid() FROM orders a, orders b, orders c, orders d, \
             orders e, orders f; \
             CREATE TABLE `odd name` (v text, b blob); \
             INSERT INTO `odd name` VALUES (\"ışık \\n CREATE TABLE \\\" ;\", 0x00FF10); \
             CREATE TABLE seen (n int); INSERT INTO seen VALUES (0); \
             CREATE VIEW few AS SELECT * FROM orders WHERE id < 10; \
             CREATE TRIGGER counted AFTER INSERT ON orders FOR EACH ROW UPDATE seen SET n = n + 1; \
             CREATE FUNCTION plus_one(a int) RETURNS int DETERMINISTIC RETURN a + 1; \
             CREATE EVENT later ON SCHEDULE EVERY 1 DAY STARTS \"2099-01-01\" DO DELETE FROM seen; \
             \ndelimiter //\n\
             CREATE PROCEDURE make() BEGIN\nCREATE TABLE made (i int);\nEND//\n",
        ),
        DatabaseEngine::Mongodb => own_client(
            database,
            "for (let i = 0; i < 100; i++) db.orders.insertMany([...Array(2000).keys()].map(\
             n => ({n: i * 2000 + n, note: Math.random().toString(36)}))); \
             db.orders.createIndex({n: 1}, {unique: true}); \
             db.odd.insertOne({v: \"ışık\", b: BinData(0, \"AP8Q\"), l: Long(\"9007199254740993\")}); \
             db.runCommand({collMod: \"odd\", validator: {missing: {$exists: true}}}); \
             db.createCollection(\"cap\", {capped: true, size: 4096}); \
             db.createView(\"few\", \"orders\", [{$match: {n: {$lt: 5}}}]); \
             db.getSiblingDB(\"second\").t.insertOne({a: 1}); \
             db.getSiblingDB(\"admin\").createUser({user: \"extra\", pwd: \"extra-pw\", roles: []})",
        ),
        engine => {
            let cli = if engine == DatabaseEngine::Valkey { "valkey-cli" } else { "redis-cli" };
            let json = if database.version == "8" { "JSON.SET doc $ {\\\"a\\\":1}" } else { "PING" };
            format!(
                "export REDISCLI_AUTH=\"$REDIS_PASSWORD\"; {{ \
                 for i in $(seq 1 5000); do echo \"SET key:$i value-$i\"; done; \
                 echo 'RPUSH list a b c'; echo 'HSET hash f v'; echo 'SET soon 1 EX 100000'; \
                 echo 'XADD stream 1-1 k v'; echo \"{json}\"; echo 'SELECT 3'; echo 'SET third 1'; \
                 }} | {cli} | grep -ci err | grep -qx 0"
            )
        }
    };
    assert!(succeeds(container, &script), "cannot fill {database:?}");
}

/// Everything that was filled in, as text to compare.
fn contents(database: &Database, container: &str) -> String {
    let script = match database.engine {
        DatabaseEngine::Postgres => {
            "psql -XAtU postgres -c \"SELECT count(*), md5(string_agg(id || note, ',' ORDER BY id)) \
             FROM shop.orders\" -c 'SELECT * FROM \"odd name\"' -c 'SELECT lo_get(77)' \
             -c \"SELECT nextval('shop.orders_id_seq') > 200000, similarity('word', 'words') > 0\""
                .to_owned()
        }
        DatabaseEngine::Mysql | DatabaseEngine::Mariadb => own_client(
            database,
            "SET NAMES utf8mb4; SET group_concat_max_len = 100000000; \
             SELECT count(*), sha2(group_concat(id, note ORDER BY id), 256) FROM orders; \
             SELECT v, hex(b) FROM `odd name`; SELECT * FROM seen; SELECT count(*) FROM few; \
             SELECT plus_one(1); SELECT event_name, status FROM information_schema.events; \
             SELECT trigger_name, action_statement FROM information_schema.triggers \
             WHERE trigger_schema = \"app\"; SELECT routine_name FROM \
             information_schema.routines WHERE routine_schema = \"app\" ORDER BY 1",
        ),
        DatabaseEngine::Mongodb => own_client(
            database,
            "for (const name of [\"app\", \"second\"]) { const d = db.getSiblingDB(name); \
             print(JSON.stringify(d.runCommand({dbHash: 1}).collections)); \
             for (const c of d.getCollectionInfos().sort((a, b) => a.name < b.name ? -1 : 1)) \
             print(c.name, c.type, JSON.stringify(c.options)); } \
             print(JSON.stringify(db.orders.getIndexes()), db.few.countDocuments())",
        ),
        engine => {
            let cli = if engine == DatabaseEngine::Valkey { "valkey-cli" } else { "redis-cli" };
            let json = if database.version == "8" { "JSON.GET doc" } else { "PING" };
            format!(
                "export REDISCLI_AUTH=\"$REDIS_PASSWORD\"; printf '%s\\n' DBSIZE \
                 'GET key:4999' 'LRANGE list 0 -1' 'HGETALL hash' 'XRANGE stream - +' '{json}' \
                 'TYPE soon' 'EXISTS late' 'SELECT 3' 'GET third' | {cli}; {cli} TTL soon | \
                 awk '{{ print ($1 > 90000) }}'"
            )
        }
    };
    let text = docker(&["exec", container, "sh", "-c", &script]);
    // What a MongoDB validator does with a wrong document; no failure.
    let output = text.replace("\"validationAction\":\"error\"", "").to_lowercase();
    assert!(!output.contains("err"), "{text}");
    text
}

/// Back up, go on writing, restore into a new database, compare, move the link of an application.
async fn round_trip(
    client: &Client,
    runtime: &DockerRuntime,
    database: &Database,
    nonce: u128,
    dir: &std::path::Path,
) {
    eprintln!("=== backup and restore of {:?} {}", database.engine, database.version);
    let [old, new, app] = ["bold", "bnew", "bapp"].map(|name| format!("{name}-{nonce:x}"));
    let created = create(client, &old, database, "Bq7-the.source~password_00").await;
    let source = live(client, runtime, &old, &database.image()).await;
    create_app(client, &app, &[(&old, Some("DB_URL"))]).await;
    let mut app_container = live(client, runtime, &app, APP_IMAGE).await;
    fill(database, &source);
    let before = contents(database, &source);

    let asked = backups::request_backup(client, &old).await.unwrap().unwrap();
    let backup = eventually("the backup", 300, || async {
        let (found, _) = backups::backup(client, &old, asked.id).await.unwrap().unwrap();
        assert_ne!(found.status, "failed", "{found:?}");
        (found.status == "succeeded").then_some(found)
    })
    .await;
    eprintln!("{backup:?}");
    let postgres = database.engine == DatabaseEngine::Postgres;
    let extension = match database.engine {
        DatabaseEngine::Redis | DatabaseEngine::Valkey => {
            assert!(backup.items.unwrap() >= 5004, "{:?}", backup.items);
            "rdb"
        }
        DatabaseEngine::Mongodb => {
            assert_eq!(backup.items, Some(5), "in both databases");
            "archive.gz"
        }
        engine => {
            assert!(backup.note.unwrap().contains("second"), "the other database is named");
            assert_eq!(backup.items, Some(3));
            if engine == DatabaseEngine::Postgres { "dump" } else { "sql.gz" }
        }
    };
    let file =
        dir.join(format!("{old}-{}", created.uid)).join(format!("{}.{extension}", backup.id));
    assert_eq!(std::fs::metadata(&file).unwrap().len(), backup.bytes.unwrap().unsigned_abs());

    // Written after the backup: in the old database only.
    let late = match database.engine {
        DatabaseEngine::Postgres => "psql -XqU postgres -c 'DELETE FROM shop.orders'".to_owned(),
        DatabaseEngine::Mysql | DatabaseEngine::Mariadb => {
            own_client(database, "DELETE FROM orders")
        }
        DatabaseEngine::Mongodb => own_client(database, "db.orders.deleteMany({n: {$gt: 9}})"),
        engine => {
            let cli = if engine == DatabaseEngine::Valkey { "valkey-cli" } else { "redis-cli" };
            format!("REDISCLI_AUTH=\"$REDIS_PASSWORD\" {cli} SET late 1")
        }
    };
    assert!(succeeds(&source, &late));

    let target = create(client, &new, database, "Tw2-the.target~password_00").await;
    store::enqueue_image(client, &new, &database.image(), "image").await.unwrap();
    backups::request_restore(client, backup.id, &target).await.unwrap().unwrap();
    let restored = eventually("the restore", 600, || async {
        let found = backups::restore_into(client, &target).await.unwrap().unwrap();
        assert_ne!(found.status, "failed", "{found:?}");
        (found.status == "succeeded").then_some(found)
    })
    .await;
    assert_eq!(restored.items, backup.items);
    let filled = containers(runtime, &new).await[0].id.clone();
    assert_eq!(contents(database, &filled), before);
    // It is durable, not only in memory.
    docker(&["kill", "--signal=KILL", &filled]);
    eventually("the new database to come back", 120, || async {
        let up = containers(runtime, &new).await.first()?.running;
        let probe: Vec<&str> =
            [&["exec", &filled as &str], database.probe()].into_iter().flatten().copied().collect();
        let healthy = Command::new("docker").args(probe).output().unwrap().status.success();
        (up && healthy).then_some(())
    })
    .await;
    let back = contents(database, &filled);
    if !matches!(database.engine, DatabaseEngine::Redis | DatabaseEngine::Valkey) {
        assert_eq!(back, before);
    } else {
        assert_eq!(back.lines().count(), before.lines().count(), "{back}");
    }
    assert_eq!(containers(runtime, &old).await[0].id, source, "the source was not touched");
    assert_ne!(contents(database, &source), before, "and has its later writes");

    // The link moves with the application's next deploy.
    relink(client, &app, &[(&new, Some("DB_URL"))]).await;
    app_container = {
        assert!(succeeds(&app_container, &format!("echo $DB_URL | grep -q '@{old}:'")));
        live(client, runtime, &app, APP_IMAGE).await
    };
    let port = database.port();
    let moved = format!("echo $DB_URL | grep -q '@{new}:' && nc -z -w 2 {new} {port}");
    eventually("the app to reach the new database", 60, || async {
        succeeds(&app_container, &moved).then_some(())
    })
    .await;
    if postgres {
        let count = "psql \"$DB_URL\" -Atc 'SELECT count(*) FROM shop.orders' | grep -qx 200000";
        assert!(succeeds(&app_container, count), "the app reads the restored rows");
    }

    // The same file over its own database: a safety backup, then the contents as they were.
    // The application is pointed back at it, to see that the database is reachable again after.
    relink(client, &app, &[(&old, Some("DB_URL"))]).await;
    app_container = live(client, runtime, &app, APP_IMAGE).await;
    let own = store::get_workload(client, &old).await.unwrap().unwrap();
    backups::request_restore_in_place(client, backup.id, &own).await.unwrap().unwrap();
    eventually("the in-place restore", 600, || async {
        let found = backups::restores(client, &old).await.unwrap();
        let found = found.into_iter().find(|r| r.target == old)?;
        assert_ne!(found.status, "failed", "{found:?}");
        (found.status == "succeeded").then_some(())
    })
    .await;
    let again = containers(runtime, &old).await[0].id.clone();
    if !matches!(database.engine, DatabaseEngine::Redis | DatabaseEngine::Valkey) {
        assert_eq!(contents(database, &again), before);
    }
    // Cut off during the restore, and back on its networks afterwards.
    // Its name leads to the link network only: on the engine's own nobody reaches it.
    let names = "{{json (index .NetworkSettings.Networks \"engine\").DNSNames}}";
    let names = docker(&["inspect", "-f", names, &again]);
    assert!(!names.contains(&format!("\"{old}\"")), "{names}");
    let reachable = format!("nc -z -w 2 {old} {port}");
    eventually("the app to reach the restored database", 60, || async {
        succeeds(&app_container, &reachable).then_some(())
    })
    .await;
    // The safety backup is recorded on the restore and not deleted without saying so.
    let sql = "SELECT b.id, b.trigger, b.status FROM engine.database_restores r
         JOIN engine.database_backups b ON b.id = r.safety_backup
         WHERE r.target_id = $1 AND r.in_place";
    let safety = client.query_one(sql, &[&old]).await.unwrap();
    let (id, trigger, status): (i64, &str, &str) = (safety.get(0), safety.get(1), safety.get(2));
    assert_eq!((trigger, status), ("safety", "succeeded"));
    assert!(!backups::mark_removed(client, &old, id, false).await.unwrap());
    if postgres {
        let left = "test -z \"$(psql -XAtq -U postgres -c \"SELECT 1 FROM pg_database WHERE datname LIKE 'engine\\_%'\")\"";
        assert!(succeeds(&again, left), "no second database is left");
    }
    figures_and_a_new_password(client, runtime, database, &old).await;

    for id in [&app, &new, &old] {
        assert!(store::delete_workload(client, id).await.unwrap());
        eventually("the orphan to go", 120, || async {
            containers(runtime, id).await.is_empty().then_some(())
        })
        .await;
    }
    assert!(file.exists(), "the backup outlives its database");
    for id in [&old, &new] {
        remove_volumes(id);
    }
}

async fn figures_and_a_new_password(
    client: &Client,
    runtime: &DockerRuntime,
    database: &Database,
    id: &str,
) {
    use contract::dbjobs;
    let workload = store::get_workload(client, id).await.unwrap().unwrap();
    let stats = dbjobs::stats(client, &workload, Duration::from_secs(60)).await.unwrap();
    let stats = stats.expect("an answer").expect("figures");
    assert!(stats.version.starts_with(&database.version), "{stats:?}");
    assert!(stats.bytes.is_some() && stats.connections.is_some(), "{stats:?}");
    assert!(stats.max_connections.is_some(), "{stats:?}");

    let password = "0123456789abcdef0123456789abcdef";
    dbjobs::request(client, &workload, dbjobs::Kind::Rotate, Some(password))
        .await
        .unwrap()
        .unwrap();
    eventually("the new password", 300, || async {
        let (status, error) = dbjobs::last_rotation(client, &workload).await.unwrap().unwrap();
        assert_ne!(status, "failed", "{error:?}");
        (status == "succeeded").then_some(())
    })
    .await;
    let script = match database.engine {
        DatabaseEngine::Postgres => format!(
            "PGPASSWORD='{password}' psql -h \"$(hostname -i | cut -d' ' -f1)\" -U postgres -Atc 'SELECT 1'"
        ),
        DatabaseEngine::Redis | DatabaseEngine::Valkey => {
            format!("REDISCLI_AUTH='{password}' redis-cli ping | grep -qx PONG")
        }
        DatabaseEngine::Mysql | DatabaseEngine::Mariadb => {
            self::client(database, password, "SELECT 1")
        }
        DatabaseEngine::Mongodb => self::client(database, password, "db.runCommand({ping: 1})"),
    };
    eventually("a login with the new password", 300, || async {
        let container = containers(runtime, id).await.first()?.id.clone();
        succeeds(&container, &script).then_some(())
    })
    .await;
    if !matches!(
        database.engine,
        DatabaseEngine::Mysql | DatabaseEngine::Mariadb | DatabaseEngine::Mongodb
    ) {
        return;
    }
    // As after a rotation whose end is unknown: the server has a password that only the failed
    // job remembers. The next rotation gets in with it.
    let lost = "fedcba9876543210fedcba9876543210";
    let change = match database.engine {
        DatabaseEngine::Mongodb => {
            format!("db.getSiblingDB(\"admin\").changeUserPassword(\"root\", \"{lost}\")")
        }
        _ => format!(
            "ALTER USER \"root\"@\"localhost\" IDENTIFIED BY \"{lost}\", \
             \"root\"@\"%\" IDENTIFIED BY \"{lost}\""
        ),
    };
    // The rotation also replaces the container: the one that let us in may be gone by now.
    eventually("a password nobody knows", 300, || async {
        let container = containers(runtime, id).await.first()?.id.clone();
        succeeds(&container, &self::client(database, password, &change)).then_some(())
    })
    .await;
    // A connection of its own, so that the controller only ever sees the job as failed.
    let url = std::env::var("ENGINE_TEST_DATABASE_URL").unwrap();
    let plant = contract::connect(&url).await.unwrap();
    plant.batch_execute("BEGIN").await.unwrap();
    let job = dbjobs::request(&plant, &workload, dbjobs::Kind::Rotate, Some(lost)).await;
    let job = job.unwrap().unwrap();
    let sql = "UPDATE engine.database_jobs SET status = 'failed' WHERE id = $1";
    plant.execute(sql, &[&job]).await.unwrap();
    plant.batch_execute("COMMIT").await.unwrap();
    let workload = store::get_workload(client, id).await.unwrap().unwrap();
    let next = "00112233445566778899aabbccddeeff";
    dbjobs::request(client, &workload, dbjobs::Kind::Rotate, Some(next)).await.unwrap().unwrap();
    eventually("the rotation after the unknown one", 300, || async {
        let (status, error) = dbjobs::last_rotation(client, &workload).await.unwrap().unwrap();
        assert_ne!(status, "failed", "{error:?}");
        (status == "succeeded").then_some(())
    })
    .await;
    let script = self::client(
        database,
        next,
        if database.engine == DatabaseEngine::Mongodb {
            "db.runCommand({ping: 1})"
        } else {
            "SELECT 1"
        },
    );
    eventually("a login with the newest password", 300, || async {
        let container = containers(runtime, id).await.first()?.id.clone();
        succeeds(&container, &script).then_some(())
    })
    .await;
    let sql =
        "SELECT count(*) FROM engine.database_jobs WHERE workload_id = $1 AND secret IS NOT NULL";
    assert_eq!(client.query_one(sql, &[&id]).await.unwrap().get::<_, i64>(0), 0);
}

/// On a stack of 8 MiB, what the controller's main thread has. A test thread has 2 MiB, too little
/// for the whole controller and this test in an unoptimized build.
#[test]
fn databases_go_live_keep_their_data_and_keep_their_password_to_themselves() {
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let test = move || runtime.block_on(every_database());
    std::thread::Builder::new().stack_size(8 << 20).spawn(test).unwrap().join().unwrap();
}

/// One line per database that is done, written past the test harness's capture: the gate shows
/// that the test is moving.
fn progress(what: &str, done: u32, database: &Database, started: Instant) {
    let seconds = started.elapsed().as_secs();
    let Database { engine, version } = database;
    let _ = writeln!(std::io::stderr(), "{what} {done}/11: {engine:?} {version} in {seconds} s");
}

/// Databases tried at the same time under the one controller; more would not fit the memory of a
/// small Docker VM (MySQL and MongoDB).
const AT_ONCE: usize = 3;

async fn every_database() {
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
    let backup_dir = tempfile::tempdir().unwrap();
    let config = Config {
        database_url: url.clone(),
        work_dir: work_dir.path().to_path_buf(),
        build_concurrency: 1,
        resync: Duration::from_secs(2),
        tools: builder::Tools::default(),
        policy: Policy { backup_dir: Some(backup_dir.path().to_path_buf()), ..Default::default() },
    };
    let runtime = DockerRuntime::connect().unwrap();

    LocalSet::new()
        .run_until(async {
            let controller = spawn_local(async move {
                // As in production, so that a method that is not forwarded shows.
                let runtime = Watched(DockerRuntime::connect().unwrap());
                loop {
                    let result = Box::pin(controller::run_with(&config, &runtime, None)).await;
                    eprintln!("the controller stopped: {result:?}");
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
            });
            build_app_image();
            let round_trips = [
                (DatabaseEngine::Postgres, "18"),
                (DatabaseEngine::Redis, "8"),
                (DatabaseEngine::Postgres, "16"),
                (DatabaseEngine::Redis, "7"),
                (DatabaseEngine::Redis, "7.2"),
                (DatabaseEngine::Valkey, "9"),
                (DatabaseEngine::Mysql, "8.4"),
                (DatabaseEngine::Mysql, "9.7"),
                (DatabaseEngine::Mariadb, "11.8"),
                (DatabaseEngine::Mariadb, "12.3"),
                (DatabaseEngine::Mongodb, "8.0"),
            ]
            .into_iter()
            .enumerate();
            let (client, runtime, backups) = (&client, &runtime, backup_dir.path());
            let done = &Cell::new(0);
            let round_trip = |(index, (engine, version)): (usize, (_, &str))| {
                let database = Database { engine, version: version.into() };
                let nonce = now.as_nanos() + index as u128;
                Box::pin(async move {
                    let started = Instant::now();
                    round_trip(client, runtime, &database, nonce, backups).await;
                    done.set(done.get() + 1);
                    progress("round trip", done.get(), &database, started);
                })
            };
            stream::iter(round_trips).for_each_concurrent(AT_ONCE, round_trip).await;
            let lives = [
                (DatabaseEngine::Postgres, "16", "p16"),
                (DatabaseEngine::Postgres, "18", "p18"),
                (DatabaseEngine::Redis, "7", "r7"),
                (DatabaseEngine::Redis, "7.2", "r72"),
                (DatabaseEngine::Redis, "8", "r8"),
                (DatabaseEngine::Valkey, "9", "v9"),
                (DatabaseEngine::Mysql, "8.4", "my84"),
                (DatabaseEngine::Mysql, "9.7", "my97"),
                (DatabaseEngine::Mariadb, "11.8", "ma118"),
                (DatabaseEngine::Mariadb, "12.3", "ma123"),
                (DatabaseEngine::Mongodb, "8.0", "mo80"),
            ];
            let lived = &Cell::new(0);
            let life = |(engine, version, short): (_, &str, &str)| {
                let database = Database { engine, version: version.into() };
                let id = format!("{short}-{:x}", now.as_nanos());
                Box::pin(async move {
                    let started = Instant::now();
                    exercise(client, runtime, &database, &id).await;
                    if engine == DatabaseEngine::Redis {
                        a_quoted_configuration_line_is_blanked(client, &id).await;
                    }
                    assert!(store::delete_workload(client, &id).await.unwrap());
                    eventually("the orphan to go", 120, || async {
                        containers(runtime, &id).await.is_empty().then_some(())
                    })
                    .await;
                    remove_volumes(&id);
                    lived.set(lived.get() + 1);
                    progress("life", lived.get(), &database, started);
                })
            };
            stream::iter(lives).for_each_concurrent(AT_ONCE, life).await;
            Box::pin(links(client, runtime, now.as_nanos())).await;
            controller.abort();
        })
        .await;
}
