// SPDX-License-Identifier: FSL-1.1-ALv2
//! Backups and restores of managed databases against real Postgres (`ENGINE_TEST_DATABASE_URL`)
//! and a runtime that plays the database's container: claiming, the caps, what counts as good,
//! retention and the restart. The round trip through real databases is in `databases.rs`.

use contract::backups::{self, Schedule};
use contract::model::{Database, DatabaseEngine, Source, Spec, Volume, Workload};
use contract::store::{self, NewWorkload};
use controller::backups as jobs;
use controller::config::{Config, Policy};
use controller::runtime::{ContainerSpec, Exec, Helper, Instance, Runtime};
use controller::work::Ctx;
use std::collections::HashSet;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Semaphore;
use tokio_postgres::Client;

const DUMP: &str = "PGDMP everything";

/// Every workload has one running container of its current release (1, 2, ... by creation).
#[derive(Default)]
struct Fake {
    instances: Mutex<Vec<Instance>>,
    /// Printed by `pg_dump`; without the engine's end mark it is a dump that lost its tail.
    dump: Mutex<String>,
    dump_exit: Mutex<i64>,
    /// `pg_restore -f /dev/null` fails.
    unreadable: Mutex<bool>,
    /// Tables of the server, by container; loading sets 3.
    tables: Mutex<std::collections::HashMap<String, i64>>,
    load_exit: Mutex<i64>,
    loaded: Mutex<Vec<(String, String)>>,
    /// Everything that was run in a container.
    commands: Mutex<Vec<String>>,
    killed: Mutex<Vec<(String, String)>>,
    /// Helpers started for volumes, and the names removed.
    helpers: Mutex<Vec<Helper>>,
    removed: Mutex<Vec<String>>,
    /// The target volumes of a restore hold something.
    occupied: Mutex<bool>,
}

fn exec(exit: i64, output: &str) -> Result<Exec, String> {
    Ok(Exec { exit_code: Some(exit), output: output.to_owned() })
}

impl Runtime for Fake {
    async fn start(&self, _spec: &ContainerSpec) -> Result<Instance, String> {
        Err("not used".into())
    }
    async fn stop(&self, _id: &str, _grace: Duration) -> Result<(), String> {
        Ok(())
    }
    async fn list(&self) -> Result<Vec<Instance>, String> {
        Ok(self.instances.lock().unwrap().clone())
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
    async fn start_helper(&self, helper: &Helper) -> Result<String, String> {
        self.helpers.lock().unwrap().push(helper.clone());
        Ok(helper.name.clone())
    }
    async fn remove_helper(&self, name: &str) {
        self.removed.lock().unwrap().push(name.to_owned());
    }
    async fn exec(
        &self,
        id: &str,
        command: &str,
        _tag: &str,
        _timeout: Duration,
    ) -> Result<Exec, String> {
        self.commands.lock().unwrap().push(command.to_owned());
        if command.starts_with("find /v") {
            let found = if *self.occupied.lock().unwrap() { "/v/data/x\n" } else { "" };
            return exec(0, found);
        }
        if command.contains("find /v") {
            return exec(0, "2\n");
        }
        if command.contains("pg_database") || command.contains("information_schema.schemata") {
            return exec(0, "\n");
        }
        let counts = ["pg_class", "information_schema.tables", "getCollectionNames"];
        assert!(counts.iter().any(|count| command.contains(count)), "{command}");
        exec(0, &format!("{}\n", self.tables.lock().unwrap().get(id).unwrap_or(&0)))
    }
    async fn pipe(
        &self,
        id: &str,
        command: &str,
        _tag: &str,
        _timeout: Duration,
        input: Option<File>,
        output: Option<File>,
    ) -> Result<Exec, String> {
        self.commands.lock().unwrap().push(command.to_owned());
        if let Some(mut output) = output {
            let dumps =
                ["pg_dump -Fc", "mysqldump --", "mariadb-dump --", "mongodump --", "tar -C /v -cf"];
            assert!(dumps.iter().any(|dump| command.contains(dump)), "{command}");
            let text = self.dump.lock().unwrap().clone();
            output.write_all(text.as_bytes()).await.unwrap();
            output.flush().await.unwrap();
            return exec(*self.dump_exit.lock().unwrap(), "pg_dump: error: gone");
        }
        let mut text = String::new();
        input.unwrap().read_to_string(&mut text).await.unwrap();
        let unreadable = i64::from(*self.unreadable.lock().unwrap());
        if command.contains("tar -tf -") {
            return exec(unreadable, "tar: Unexpected EOF in archive");
        }
        if command.contains("tar -tvf -") {
            return exec(0, "2 12");
        }
        if command.contains("tar -C /v -xpf") {
            self.loaded.lock().unwrap().push((id.to_owned(), text));
            return exec(0, "");
        }
        // SQL is read and counted in one go.
        if command.contains("awk \"") {
            return exec(unreadable, "3\n");
        }
        if command.contains("--list") || command.contains("--dryRun") {
            return exec(0, "3\n");
        }
        if command.contains("/dev/null") || command.contains("--nsExclude \"*\"") {
            return exec(unreadable, "pg_restore: error: bad");
        }
        let loads = ["pg_restore --exit-on-error", " --binary-mode app", "--stopOnError"];
        assert!(loads.iter().any(|load| command.contains(load)), "{command}");
        self.loaded.lock().unwrap().push((id.to_owned(), text));
        let code = *self.load_exit.lock().unwrap();
        self.tables.lock().unwrap().insert(id.to_owned(), if code == 0 { 3 } else { 1 });
        exec(code, "pg_restore: error: no\nDETAIL: a secret row")
    }
    async fn kill_tagged(&self, id: &str, tag: &str) {
        self.killed.lock().unwrap().push((id.to_owned(), tag.to_owned()));
    }
}

struct Bench {
    client: Client,
    config: Config,
    fake: Fake,
    dir: tempfile::TempDir,
}

/// A database of this test's own: claims and the node's cap look at every row.
async fn bench(name: &str) -> Option<Bench> {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return None;
    };
    let admin = contract::connect(&url).await.unwrap();
    let name = format!("engine_backups_{name}_{}", std::process::id());
    admin.batch_execute(&format!("CREATE DATABASE {name}")).await.unwrap();
    let (server, _) = url.rsplit_once('/').unwrap();
    let url = format!("{server}/{name}");
    let mut client = contract::connect(&url).await.unwrap();
    contract::migrate(&mut client).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let config = Config {
        database_url: url,
        work_dir: std::env::temp_dir(),
        build_concurrency: 1,
        resync: Duration::from_secs(1),
        tools: Default::default(),
        policy: Policy { backup_dir: Some(dir.path().join("databases")), ..Default::default() },
    };
    let fake = Fake::default();
    *fake.dump.lock().unwrap() = format!("{DUMP}engine-dump-complete");
    Some(Bench { client, config, fake, dir })
}

impl Bench {
    /// A database workload; `live` gives it a release and a running container.
    async fn database(&self, id: &str, live: bool) -> Workload {
        let postgres = Database { engine: DatabaseEngine::Postgres, version: "18".into() };
        self.database_of(id, postgres, live).await
    }

    async fn database_of(&self, id: &str, database: Database, live: bool) -> Workload {
        let mut spec = Spec { database: Some(database.clone()), ..Spec::default() };
        spec.apply_database();
        let new = NewWorkload {
            id: id.into(),
            source: Some(Source::Image { image: database.image() }),
            port: Some(database.port().into()),
            hosts: vec![],
            spec,
            replicas: 1,
            node_id: None,
        };
        let workload = store::create_workload(&self.client, &new).await.unwrap();
        if live {
            self.go_live(id).await;
        }
        workload
    }

    async fn go_live(&self, id: &str) {
        let release = store::enqueue_image(&self.client, id, "postgres", "test").await.unwrap().id;
        self.client
            .execute(
                "WITH r AS (UPDATE engine.releases SET status = 'live' WHERE id = $2)
                 UPDATE engine.workloads SET current_release = $2 WHERE id = $1",
                &[&id, &release],
            )
            .await
            .unwrap();
        self.fake.instances.lock().unwrap().push(Instance {
            id: format!("container-{id}"),
            workload: id.into(),
            release,
            running: true,
            host_port: None,
            address: None,
            links: Vec::new(),
        });
    }

    async fn with_ctx<T>(&self, work: impl AsyncFnOnce(&Ctx<'_, Fake>) -> T) -> T {
        let builds = Semaphore::new(1);
        let ctx = Ctx {
            client: &self.client,
            runtime: &self.fake,
            config: &self.config,
            builds: &builds,
        };
        work(&ctx).await
    }

    /// Runs what is queued, as the controller's loop does.
    async fn work(&self) -> usize {
        let queued = jobs::start_queued(&self.client, &HashSet::new()).await.unwrap();
        let count = queued.len();
        self.with_ctx(async |ctx| {
            for job in queued {
                jobs::run(ctx, job).await;
            }
        })
        .await;
        count
    }

    async fn back_up(&self, id: &str) -> backups::Backup {
        let asked = backups::request_backup(&self.client, id).await.unwrap().unwrap();
        assert_eq!(self.work().await, 1);
        self.backup(id, asked.id).await
    }

    async fn backup(&self, id: &str, backup: i64) -> backups::Backup {
        backups::backup(&self.client, id, backup).await.unwrap().unwrap().0
    }

    fn folder(&self, workload: &Workload) -> PathBuf {
        self.dir.path().join("databases").join(format!("{}-{}", workload.id, workload.uid))
    }
}

fn files(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(folder)
        .map(|entries| {
            entries.map(|e| e.unwrap().file_name().into_string().unwrap()).collect::<Vec<_>>()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn every_minute(keep: i32) -> Schedule {
    Schedule { cron: "* * * * *".into(), keep, enabled: true }
}

#[tokio::test]
async fn a_tick_is_backed_up_once_by_two_controllers_and_the_node_runs_two_at_a_time() {
    let Some(bench) = bench("claim").await else { return };
    let (client, other) =
        (&bench.client, contract::connect(&bench.config.database_url).await.unwrap());
    for id in ["a", "b", "c"] {
        bench.database(id, true).await;
        backups::put_schedule(client, id, &every_minute(3)).await.unwrap();
    }
    let (one, two) = tokio::join!(jobs::claim_tick(client, "a", 100), async {
        jobs::claim_tick(&other, "a", 100).await
    });
    assert!(one.unwrap() ^ two.unwrap(), "exactly one of them");
    assert!(!jobs::claim_tick(client, "a", 100).await.unwrap(), "the same minute again");
    assert!(!jobs::claim_tick(client, "a", 101).await.unwrap(), "one is still open");
    let again = backups::request_backup(client, "a").await.unwrap_err();
    assert!(again.is_unique_violation());

    // A stopped database and a schedule that is off get none.
    client.execute("UPDATE engine.workloads SET replicas = 0 WHERE id = 'b'", &[]).await.unwrap();
    assert!(!jobs::claim_tick(client, "b", 100).await.unwrap());
    client.execute("UPDATE engine.workloads SET replicas = 1 WHERE id = 'b'", &[]).await.unwrap();
    let off = Schedule { enabled: false, ..every_minute(3) };
    backups::put_schedule(client, "c", &off).await.unwrap();
    assert!(!jobs::claim_tick(client, "c", 100).await.unwrap());

    assert!(jobs::claim_tick(client, "b", 100).await.unwrap());
    backups::request_backup(client, "c").await.unwrap().unwrap();
    let free = HashSet::new();
    assert_eq!(jobs::start_queued(client, &free).await.unwrap().len(), 2);
    assert!(jobs::start_queued(&other, &free).await.unwrap().is_empty(), "no room for the third");

    // The loop itself: the current minute, once.
    let pass = jobs::pass(client, &free).await.unwrap();
    assert!(pass.next_minute.unwrap() <= Duration::from_secs(61));
    assert!(pass.jobs.is_empty(), "no room");
}

#[tokio::test]
async fn a_good_backup_is_private_and_recorded_and_retention_never_takes_the_last_good_ones() {
    let Some(bench) = bench("keep").await else { return };
    let app = bench.database("db", true).await;
    let folder = bench.folder(&app);

    // Without a schedule nothing is ever removed.
    let mut made = Vec::new();
    for _ in 0..3 {
        made.push(bench.back_up("db").await);
    }
    let first = &made[0];
    assert_eq!((first.status.as_str(), first.items), ("succeeded", Some(3)), "{first:?}");
    assert_eq!(first.bytes, Some(DUMP.len() as i64));
    assert_eq!(first.sha256.as_ref().map(String::len), Some(64));
    let file = folder.join(format!("{}.dump", first.id));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), DUMP, "without the end mark");
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!((mode(&file), mode(&folder)), (0o600, 0o700));
    assert_eq!(mode(folder.parent().unwrap()), 0o700);
    assert_eq!(files(&folder).len(), 3);

    // Another database's file and a stranger in the same folder stay whatever happens.
    std::fs::write(folder.join("notes.txt"), "mine").unwrap();
    let elsewhere = bench.database("other", true).await;
    bench.back_up("other").await;

    // A failed backup removes nothing.
    backups::put_schedule(&bench.client, "db", &every_minute(1)).await.unwrap();
    *bench.fake.dump_exit.lock().unwrap() = 1;
    assert_eq!(bench.back_up("db").await.status, "failed");
    *bench.fake.dump_exit.lock().unwrap() = 0;
    assert_eq!(files(&folder).len(), 4);

    // The newest is on disk only in name: it does not count as the one to keep.
    let latest = folder.join(format!("{}.dump", made[2].id));
    std::fs::write(&latest, "cut").unwrap();
    backups::put_schedule(&bench.client, "db", &every_minute(2)).await.unwrap();
    let fourth = bench.back_up("db").await;
    let kept: Vec<String> =
        [&made[1], &made[2], &fourth].iter().map(|b| format!("{}.dump", b.id)).collect();
    assert_eq!(files(&folder), [&kept[..], &["notes.txt".to_owned()]].concat());
    assert!(bench.backup("db", first.id).await.removed_at.is_some());
    assert!(bench.backup("db", made[1].id).await.removed_at.is_none());

    // A deleted database keeps its files and rows.
    assert!(store::delete_workload(&bench.client, "db").await.unwrap());
    assert_eq!(files(&folder).len(), 4);
    assert_eq!(bench.backup("db", fourth.id).await.status, "succeeded");
    assert_eq!(files(&bench.folder(&elsewhere)).len(), 1);
}

#[tokio::test]
async fn a_cut_or_unreadable_dump_is_never_good_and_leaves_no_file() {
    let Some(mut bench) = bench("bad").await else { return };
    let db = bench.database("db", true).await;
    let good = bench.back_up("db").await;

    let whole = bench.fake.dump.lock().unwrap().clone();
    *bench.fake.dump.lock().unwrap() = DUMP.into();
    let cut = bench.back_up("db").await;
    assert_eq!((cut.status.as_str(), cut.sha256), ("failed", None));
    assert!(cut.error.unwrap().contains("incomplete"));
    *bench.fake.dump.lock().unwrap() = whole;

    *bench.fake.dump_exit.lock().unwrap() = 1;
    let failed = bench.back_up("db").await;
    assert!(failed.error.unwrap().contains("exited with code 1: pg_dump: error: gone"));
    *bench.fake.dump_exit.lock().unwrap() = 0;

    *bench.fake.unreadable.lock().unwrap() = true;
    assert_eq!(bench.back_up("db").await.status, "failed");
    *bench.fake.unreadable.lock().unwrap() = false;
    assert_eq!(files(&bench.folder(&db)), [format!("{}.dump", good.id)]);

    // The free space floor is checked before anything is written.
    bench.config.policy.min_free_bytes = u64::MAX;
    let full = bench.back_up("db").await;
    assert!(full.error.unwrap().contains("ENGINE_MIN_FREE_GB"));
    bench.config.policy.min_free_bytes = 0;

    bench.config.policy.backup_dir = None;
    let off = bench.back_up("db").await;
    assert!(off.error.unwrap().contains("ENGINE_DATABASE_BACKUP_DIR is not set"));
    assert_eq!(files(&bench.folder(&db)).len(), 1);

    // It shows as a problem, once there is a schedule, until a good one follows.
    assert!(backups::problems(&bench.client).await.unwrap().is_empty());
    backups::put_schedule(&bench.client, "db", &every_minute(3)).await.unwrap();
    let problems = backups::problems(&bench.client).await.unwrap();
    assert_eq!((problems.len(), problems[0].kind), (1, "failed"));
    bench.config.policy.backup_dir = Some(bench.dir.path().join("databases"));
    bench.back_up("db").await;
    assert!(backups::problems(&bench.client).await.unwrap().is_empty());
    bench
        .client
        .batch_execute(
            "UPDATE engine.backup_schedules SET changed_at = now() - interval '1 hour';
             UPDATE engine.database_backups SET requested_at = now() - interval '30 minutes'",
        )
        .await
        .unwrap();
    let problems = backups::problems(&bench.client).await.unwrap();
    assert_eq!((problems.len(), problems[0].kind), (1, "stale"));
}

#[tokio::test]
async fn a_restart_closes_what_was_running_and_leaves_no_half_file() {
    let Some(bench) = bench("restart").await else { return };
    let (db, _) = (bench.database("db", true).await, bench.database("waits", true).await);
    let good = bench.back_up("db").await;
    let target = bench.database("new", true).await;
    backups::request_restore(&bench.client, good.id, &target).await.unwrap().unwrap();
    let cut = backups::request_backup(&bench.client, "db").await.unwrap().unwrap();
    // Both were started, then the controller died: one file half written, or whole but not
    // recorded yet.
    assert_eq!(jobs::start_queued(&bench.client, &HashSet::new()).await.unwrap().len(), 2);
    let folder = bench.folder(&db);
    for name in [format!("{}.partial", cut.id), format!("{}.dump", cut.id)] {
        std::fs::write(folder.join(name), "half").unwrap();
    }
    let queued = backups::request_backup(&bench.client, "waits").await.unwrap().unwrap();

    bench.with_ctx(async |ctx| jobs::recover(ctx).await.unwrap()).await;
    let after = bench.backup("db", cut.id).await;
    assert_eq!(after.status, "failed");
    assert!(after.error.unwrap().contains("restart"));
    assert_eq!(files(&folder), [format!("{}.dump", good.id)]);
    let restore = backups::restore_into(&bench.client, &target).await.unwrap().unwrap();
    assert_eq!(restore.status, "failed");
    let killed = bench.fake.killed.lock().unwrap().clone();
    assert!(killed.contains(&("container-db".into(), format!("backup-{}", cut.id))));
    assert!(killed.contains(&("container-new".into(), format!("restore-{}", restore.id))));
    assert_eq!(bench.work().await, 1, "what was only queued runs now");
    assert_eq!(bench.backup("waits", queued.id).await.status, "succeeded");
}

#[tokio::test]
async fn a_restore_fills_only_its_own_new_and_empty_database() {
    let Some(bench) = bench("restore").await else { return };
    let source = bench.database("db", true).await;
    let good = bench.back_up("db").await;
    let restore = async |target: &Workload| {
        backups::request_restore(&bench.client, good.id, target).await.unwrap().unwrap();
        assert_eq!(bench.work().await, 1);
        backups::restore_into(&bench.client, target).await.unwrap().unwrap()
    };

    // It waits until the new database is live and free.
    let target = bench.database("new", false).await;
    backups::request_restore(&bench.client, good.id, &target).await.unwrap().unwrap();
    assert_eq!(bench.work().await, 0, "not live yet");
    bench.go_live("new").await;
    let busy = HashSet::from(["new".to_owned()]);
    assert!(jobs::start_queued(&bench.client, &busy).await.unwrap().is_empty(), "being deployed");
    assert_eq!(bench.work().await, 1);
    let done = backups::restore_into(&bench.client, &target).await.unwrap().unwrap();
    assert_eq!((done.status.as_str(), done.items), ("succeeded", Some(3)), "{done:?}");
    let again = backups::request_restore(&bench.client, good.id, &target).await.unwrap_err();
    assert!(again.is_unique_violation(), "a database is filled once");

    // Not empty: refused before anything is loaded.
    let used = bench.database("used", true).await;
    bench.fake.tables.lock().unwrap().insert("container-used".into(), 1);
    assert!(restore(&used).await.error.unwrap().contains("not empty"));

    // A load that fails says why, without the data line.
    *bench.fake.load_exit.lock().unwrap() = 1;
    let broken = bench.database("broken", true).await;
    let error = restore(&broken).await.error.unwrap();
    assert!(error.contains("pg_restore: error: no") && !error.contains("secret"), "{error}");
    *bench.fake.load_exit.lock().unwrap() = 0;

    // A database that never started, and a file somebody changed.
    let dead = bench.database("dead", false).await;
    let release = store::enqueue_image(&bench.client, "dead", "x", "test").await.unwrap().id;
    bench
        .client
        .execute(
            "UPDATE engine.releases SET status = 'failed', error = 'oom' WHERE id = $1",
            &[&release],
        )
        .await
        .unwrap();
    backups::request_restore(&bench.client, good.id, &dead).await.unwrap().unwrap();
    assert_eq!(bench.work().await, 0);
    let dead = backups::restore_into(&bench.client, &dead).await.unwrap().unwrap();
    assert_eq!(dead.error.as_deref(), Some("the new database did not start: oom"));
    let file = bench.folder(&source).join(format!("{}.dump", good.id));
    std::fs::write(&file, DUMP.replace("every", "EVERY")).unwrap();
    let last = bench.database("last", true).await;
    assert!(restore(&last).await.error.unwrap().contains("sha256"));

    // Whatever happened, the source was never written to.
    let loaded = bench.fake.loaded.lock().unwrap().clone();
    let into: Vec<&str> = loaded.iter().map(|(container, _)| container.as_str()).collect();
    assert_eq!(into, ["container-new", "container-broken"]);
    assert_eq!(loaded[0].1, DUMP);
}

#[tokio::test]
async fn mysql_mariadb_and_mongodb_are_dumped_read_back_and_loaded_with_their_own_tools() {
    let Some(bench) = bench("engines").await else { return };
    for (engine, version, extension, dump, load) in [
        (
            DatabaseEngine::Mysql,
            "8.4",
            "sql.gz",
            &["--single-transaction", "--routines", "--triggers", "--events"][..],
            "gunzip | MYSQL_PWD=\"$MYSQL_ROOT_PASSWORD\" mysql -uroot",
        ),
        (
            DatabaseEngine::Mariadb,
            "11.8",
            "sql.gz",
            &["--single-transaction", "--routines", "--triggers", "--events"][..],
            "gunzip | MYSQL_PWD=\"$MARIADB_ROOT_PASSWORD\" mariadb -uroot",
        ),
        (
            DatabaseEngine::Mongodb,
            "8.0",
            "archive.gz",
            &["--archive", "--config <("][..],
            "--nsExclude \"admin.*\" --nsExclude \"config.*\"",
        ),
    ] {
        let database = Database { engine, version: version.into() };
        let id = format!("{engine:?}").to_lowercase();
        let source = bench.database_of(&id, database.clone(), true).await;
        bench.fake.commands.lock().unwrap().clear();
        let good = bench.back_up(&id).await;
        assert_eq!((good.status.as_str(), good.items), ("succeeded", Some(3)), "{good:?}");
        assert_eq!(files(&bench.folder(&source)), [format!("{}.{extension}", good.id)]);

        let target = bench.database_of(&format!("{id}-new"), database, true).await;
        backups::request_restore(&bench.client, good.id, &target).await.unwrap().unwrap();
        assert_eq!(bench.work().await, 1);
        // The fake cannot restart a container: only the Redis family needs that.
        let done = backups::restore_into(&bench.client, &target).await.unwrap().unwrap();
        assert_eq!((done.status.as_str(), done.items), ("succeeded", Some(3)), "{done:?}");
        assert_eq!(
            bench.fake.loaded.lock().unwrap().last().unwrap(),
            &(format!("container-{id}-new"), DUMP.to_owned())
        );
        {
            let commands = bench.fake.commands.lock().unwrap();
            let dumped = commands.iter().find(|c| c.contains("dump --")).unwrap();
            assert!(dump.iter().all(|flag| dumped.contains(flag)), "{dumped}");
            assert!(commands.iter().any(|command| command.contains(load)), "{commands:?}");
        }

        // A file the tools cannot read to its end is not a backup.
        *bench.fake.unreadable.lock().unwrap() = true;
        assert_eq!(bench.back_up(&id).await.status, "failed");
        *bench.fake.unreadable.lock().unwrap() = false;
        assert_eq!(files(&bench.folder(&source)).len(), 1);
    }
}

impl Bench {
    /// An ordinary workload with one volume, `replicas` copies of it wanted.
    async fn with_volume(&self, id: &str, replicas: i32) -> Workload {
        let volume = Volume { name: "data".into(), path: "/data".into() };
        let new = NewWorkload {
            id: id.into(),
            source: Some(Source::Image { image: "nginx".into() }),
            port: Some(80),
            hosts: vec![],
            spec: Spec { volumes: vec![volume], ..Spec::default() },
            replicas,
            node_id: None,
        };
        store::create_workload(&self.client, &new).await.unwrap()
    }
}

#[tokio::test]
async fn volumes_are_archived_by_a_reading_helper_and_restored_only_into_a_stopped_empty_one() {
    let Some(bench) = bench("volumes").await else { return };
    let app = bench.with_volume("shop", 1).await;
    backups::put_schedule(&bench.client, "shop", &every_minute(1)).await.unwrap();

    // The schedule and "now" take the same path; no container of the app is needed.
    assert!(jobs::claim_tick(&bench.client, "shop", 100).await.unwrap());
    assert_eq!(bench.work().await, 1);
    let first = backups::backups(&bench.client, "shop").await.unwrap().remove(0);
    assert_eq!((first.status.as_str(), first.engine.as_str()), ("succeeded", "volumes"));
    assert_eq!((first.items, first.bytes), (Some(2), Some(DUMP.len() as i64)), "{first:?}");
    let folder = bench.folder(&app);
    assert_eq!(files(&folder), [format!("{}.tar.gz", first.id)]);
    let helper = bench.fake.helpers.lock().unwrap().last().unwrap().clone();
    assert_eq!((helper.write, helper.uid.as_str()), (false, app.uid.as_str()));
    assert_eq!(helper.volumes, [("engine_shop_data".to_owned(), "data".to_owned())]);
    assert_eq!(*bench.fake.removed.lock().unwrap(), [helper.name]);

    // Retention, and nothing is left of one that cannot be read back.
    let good = bench.back_up("shop").await;
    assert_eq!(files(&folder), [format!("{}.tar.gz", good.id)]);
    *bench.fake.unreadable.lock().unwrap() = true;
    assert_eq!(bench.back_up("shop").await.status, "failed");
    *bench.fake.unreadable.lock().unwrap() = false;
    assert_eq!(files(&folder), [format!("{}.tar.gz", good.id)]);

    let restore = async |target: &Workload| {
        backups::request_restore(&bench.client, good.id, target).await.unwrap().unwrap();
        assert_eq!(bench.work().await, 1);
        backups::restore_into(&bench.client, target).await.unwrap().unwrap()
    };
    let running = bench.with_volume("up", 1).await;
    assert!(restore(&running).await.error.unwrap().contains("stopped"));
    let full = bench.with_volume("full", 0).await;
    *bench.fake.occupied.lock().unwrap() = true;
    assert!(restore(&full).await.error.unwrap().contains("not empty"));
    *bench.fake.occupied.lock().unwrap() = false;
    assert!(bench.fake.loaded.lock().unwrap().is_empty());

    let new = bench.with_volume("new", 0).await;
    let done = restore(&new).await;
    assert_eq!((done.status.as_str(), done.items), ("succeeded", Some(2)), "{done:?}");
    let helper = bench.fake.helpers.lock().unwrap().last().unwrap().clone();
    assert!(helper.write);
    assert_eq!(helper.volumes, [("engine_new_data".to_owned(), "data".to_owned())]);
    assert_eq!(bench.fake.loaded.lock().unwrap().last().unwrap().1, DUMP);
}
