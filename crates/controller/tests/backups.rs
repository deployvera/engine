// SPDX-License-Identifier: FSL-1.1-ALv2
//! Backups and restores of managed databases against real Postgres (`ENGINE_TEST_DATABASE_URL`)
//! and a runtime that plays the database's container: claiming, the caps, what counts as good,
//! retention and the restart. The round trip through real databases is in `databases.rs`.

mod fake_s3;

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
    /// Loading exactly this content fails.
    refuses: Mutex<String>,
    /// Network changes and starts, and the commands run between them.
    events: Mutex<Vec<String>>,
    password_exit: Mutex<i64>,
    resume_fails: Mutex<bool>,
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
    async fn cut_off(&self, _id: &str) -> Result<(), String> {
        self.events.lock().unwrap().push("cut_off".into());
        Ok(())
    }
    async fn join(&self, _id: &str, network: &str, _alias: &str) -> Result<(), String> {
        self.events.lock().unwrap().push(format!("join {network}"));
        Ok(())
    }
    async fn halt(&self, _id: &str, _grace: Duration) -> Result<(), String> {
        self.events.lock().unwrap().push("halt".into());
        Ok(())
    }
    async fn resume(&self, instance: &Instance) -> Result<Instance, String> {
        if *self.resume_fails.lock().unwrap() {
            return Err("cannot assign requested address".into());
        }
        self.events.lock().unwrap().push("start".into());
        Ok(Instance { running: true, ..instance.clone() })
    }
    async fn check(&self, _id: &str, _command: &[&str]) -> bool {
        true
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
        if command.contains("DO $$") {
            self.events.lock().unwrap().push("carry".into());
            return exec(0, "");
        }
        if command.contains("-d template1") && !command.contains("DO $$") {
            let step = if command.contains("RENAME TO") { "swap" } else { "beside" };
            self.events.lock().unwrap().push(step.into());
            return exec(0, "");
        }
        if command.contains("DROP DATABASE IF EXISTS app") {
            self.events.lock().unwrap().push("wipe".into());
            return exec(0, "");
        }
        if command.contains("max_connections") {
            return exec(
                0,
                "version|18.1\nbytes|2048\nconnections|2\nmax|100\ntable|public.a|512\n",
            );
        }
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
            self.events.lock().unwrap().push("dump".into());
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
        if command.starts_with("read -r ") {
            self.loaded.lock().unwrap().push((format!("password:{id}"), text));
            return exec(*self.password_exit.lock().unwrap(), "ERROR 2013 lost connection");
        }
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
        if command.contains("(c|connect)") {
            let found = text.lines().any(|line| line.starts_with("\\connect"));
            return exec(i64::from(found), "");
        }
        if command.contains("PostgreSQL database dump complete") {
            return exec(unreadable, "1\n");
        }
        if text == *self.refuses.lock().unwrap() {
            return exec(1, "pg_restore: error: cannot");
        }
        let loads = [
            "psql -X -q -v ON_ERROR_STOP=1",
            "pg_restore --exit-on-error",
            " --binary-mode app",
            "--stopOnError",
        ];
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
            "gzip -cdf | MYSQL_PWD=\"$MYSQL_ROOT_PASSWORD\" mysql -uroot",
        ),
        (
            DatabaseEngine::Mariadb,
            "11.8",
            "sql.gz",
            &["--single-transaction", "--routines", "--triggers", "--events"][..],
            "gzip -cdf | MYSQL_PWD=\"$MARIADB_ROOT_PASSWORD\" mariadb -uroot",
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

/// Runs the in-place restore of `backup` and returns its row.
async fn restore_in_place(bench: &Bench, database: &Workload, backup: i64) -> backups::Restore {
    let asked = backups::request_restore_in_place(&bench.client, backup, database).await;
    let asked = asked.unwrap().unwrap();
    bench.fake.events.lock().unwrap().clear();
    bench.fake.loaded.lock().unwrap().clear();
    assert_eq!(bench.work().await, 1);
    let all = backups::restores(&bench.client, &database.id).await.unwrap();
    all.into_iter().find(|restore| restore.id == asked.id).unwrap()
}

async fn safety_of(bench: &Bench, restore: i64) -> i64 {
    let sql = "SELECT safety_backup FROM engine.database_restores WHERE id = $1";
    bench.client.query_one(sql, &[&restore]).await.unwrap().get(0)
}

#[tokio::test]
async fn an_in_place_restore_of_postgres_loads_beside_the_live_database_and_is_cut_off() {
    let Some(bench) = bench("inplace").await else { return };
    let db = bench.database("db", true).await;
    let good = bench.back_up("db").await;
    bench.fake.tables.lock().unwrap().insert("container-db".into(), 3);
    let events = || bench.fake.events.lock().unwrap().clone();

    let done = restore_in_place(&bench, &db, good.id).await;
    assert_eq!((done.status.as_str(), done.error), ("succeeded", None));
    // Off the networks before the safety backup, back on them after the swap.
    assert_eq!(
        events(),
        ["cut_off", "dump", "beside", "carry", "swap", "beside", "halt", "join engine", "start"]
    );
    let safety = safety_of(&bench, done.id).await;
    assert_eq!(bench.backup("db", safety).await.trigger, "safety");

    // A load that fails never touches the live database.
    *bench.fake.refuses.lock().unwrap() = DUMP.into();
    let failed = restore_in_place(&bench, &db, good.id).await;
    let error = failed.error.unwrap();
    let kept = safety_of(&bench, failed.id).await;
    assert!(error.contains("was not touched") && error.contains(&kept.to_string()), "{error}");
    assert!(!events().contains(&"swap".to_owned()), "{:?}", events());
    assert!(events().ends_with(&["join engine".to_owned(), "start".to_owned()]));
    bench.fake.refuses.lock().unwrap().clear();

    // A safety backup that fails: nothing is prepared, and the database is put back.
    *bench.fake.dump_exit.lock().unwrap() = 1;
    let error = restore_in_place(&bench, &db, good.id).await.error.unwrap();
    assert!(error.contains("nothing was changed"), "{error}");
    assert_eq!(events(), ["cut_off", "dump", "halt", "join engine", "start"]);
    *bench.fake.dump_exit.lock().unwrap() = 0;

    // Retention keeps the safety backups, and one is not deleted without saying so.
    backups::put_schedule(&bench.client, "db", &every_minute(1)).await.unwrap();
    bench.back_up("db").await;
    bench.back_up("db").await;
    for id in [safety, kept] {
        assert_eq!(bench.backup("db", id).await.removed_at, None, "{id}");
        assert!(!backups::mark_removed(&bench.client, "db", id, false).await.unwrap());
    }
    assert!(backups::mark_removed(&bench.client, "db", kept, true).await.unwrap());
}

#[tokio::test]
async fn an_in_place_restore_of_mysql_puts_the_safety_backup_back_when_loading_fails() {
    let Some(bench) = bench("inplacemy").await else { return };
    let mysql = Database { engine: DatabaseEngine::Mysql, version: "8.4".into() };
    let db = bench.database_of("db", mysql, true).await;
    let old = "-- old\n-- Dump completed";
    *bench.fake.dump.lock().unwrap() = format!("{old}engine-dump-complete");
    let good = bench.back_up("db").await;
    bench.fake.tables.lock().unwrap().insert("container-db".into(), 3);
    let newer = "-- newer\n-- Dump completed";
    *bench.fake.dump.lock().unwrap() = format!("{newer}engine-dump-complete");
    *bench.fake.refuses.lock().unwrap() = old.into();
    let failed = restore_in_place(&bench, &db, good.id).await;
    let error = failed.error.unwrap();
    assert!(error.contains("put back as before"), "{error}");
    let loaded = bench.fake.loaded.lock().unwrap().clone();
    assert_eq!(loaded, [("container-db".to_owned(), newer.to_owned())], "the safety file");
    let events = bench.fake.events.lock().unwrap().clone();
    assert_eq!(
        events,
        ["cut_off", "dump", "wipe", "cut_off", "wipe", "halt", "join engine", "start"]
    );
}

#[tokio::test]
async fn a_restart_during_an_in_place_restore_reconnects_and_names_the_safety_backup() {
    let Some(bench) = bench("inplacecrash").await else { return };
    let db = bench.database("db", true).await;
    let good = bench.back_up("db").await;
    let safety = bench.back_up("db").await;
    let asked = backups::request_restore_in_place(&bench.client, good.id, &db).await;
    let asked = asked.unwrap().unwrap();
    bench
        .client
        .execute(
            "UPDATE engine.database_restores SET status = 'running', safety_backup = $1",
            &[&safety.id],
        )
        .await
        .unwrap();
    bench.fake.events.lock().unwrap().clear();
    // The VPN address is missing: the controller still starts, and says so.
    *bench.fake.resume_fails.lock().unwrap() = true;
    bench.with_ctx(async |ctx| jobs::recover(ctx).await).await.unwrap();
    let problems = backups::problems(&bench.client).await.unwrap();
    assert_eq!((problems[0].workload.as_str(), problems[0].kind), ("db", "detached"));
    *bench.fake.resume_fails.lock().unwrap() = false;
    bench.fake.events.lock().unwrap().clear();
    // Not while somebody works on it.
    let busy = HashSet::from(["db".to_owned()]);
    bench.with_ctx(async |ctx| jobs::reattach(ctx, &busy).await).await.unwrap();
    assert!(bench.fake.events.lock().unwrap().is_empty());
    bench.with_ctx(async |ctx| jobs::reattach(ctx, &HashSet::new()).await).await.unwrap();
    // The second database goes first.
    assert_eq!(*bench.fake.events.lock().unwrap(), ["beside", "halt", "join engine", "start"]);
    assert!(backups::problems(&bench.client).await.unwrap().is_empty());
    let all = backups::restores(&bench.client, "db").await.unwrap();
    let error = all.into_iter().find(|r| r.id == asked.id).unwrap().error.unwrap();
    assert!(error.ends_with(&format!("also in backup {}", safety.id)), "{error}");
}

#[tokio::test]
async fn a_password_of_unknown_fate_is_kept_and_tried_by_the_next_rotation() {
    let Some(bench) = bench("unknown").await else { return };
    let mysql = Database { engine: DatabaseEngine::Mysql, version: "8.4".into() };
    let db = bench.database_of("db", mysql, true).await;
    let rotate = async |password: &str| {
        let kind = contract::dbjobs::Kind::Rotate;
        contract::dbjobs::request(&bench.client, &db, kind, Some(password)).await.unwrap().unwrap();
        let jobs = contract::dbjobs::claim(&bench.client, &HashSet::new()).await.unwrap();
        bench
            .with_ctx(async |ctx| {
                for job in jobs {
                    controller::dbjobs::run(ctx, job).await;
                }
            })
            .await;
        let sql = "SELECT error FROM engine.database_jobs WHERE status = 'failed' ORDER BY id DESC LIMIT 1";
        let row = bench.client.query_opt(sql, &[]).await.unwrap();
        let error = row.and_then(|row| row.get::<_, Option<String>>(0));
        bench.fake.loaded.lock().unwrap().last().unwrap_or_else(|| panic!("{error:?}")).1.clone()
    };
    let kept = async || {
        let sql = "SELECT count(*) FROM engine.database_jobs WHERE secret IS NOT NULL";
        bench.client.query_one(sql, &[]).await.unwrap().get::<_, i64>(0)
    };
    *bench.fake.password_exit.lock().unwrap() = 1;
    assert_eq!(rotate("first1").await, "first1\n");
    assert_eq!(rotate("second2").await, "second2 first1\n");
    assert_eq!(kept().await, 2);
    *bench.fake.password_exit.lock().unwrap() = 0;
    assert_eq!(rotate("third3").await, "third3 first1 second2\n");
    assert_eq!(kept().await, 0, "known to be unused now");

    // Requeued after a crash, and the database is not up yet: the password may be the server's.
    *bench.fake.password_exit.lock().unwrap() = 0;
    let kind = contract::dbjobs::Kind::Rotate;
    contract::dbjobs::request(&bench.client, &db, kind, Some("fourth4")).await.unwrap().unwrap();
    let jobs = contract::dbjobs::claim(&bench.client, &HashSet::new()).await.unwrap();
    bench
        .client
        .execute("UPDATE engine.workloads SET current_release = NULL WHERE id = 'db'", &[])
        .await
        .unwrap();
    bench
        .with_ctx(async |ctx| {
            for job in jobs {
                controller::dbjobs::run(ctx, job).await;
            }
        })
        .await;
    assert_eq!(kept().await, 1);

    // A job whose password cannot be opened fails alone.
    bench
        .client
        .execute(
            "INSERT INTO engine.database_jobs (workload_id, workload_uid, kind, status, secret)
             VALUES ('db', $1::text::uuid, 'rotate', 'queued', 'engine-sealed:v1:00:AA')",
            &[&db.uid],
        )
        .await
        .unwrap();
    contract::dbjobs::request(&bench.client, &db, contract::dbjobs::Kind::Stats, None)
        .await
        .unwrap()
        .unwrap();
    let jobs = contract::dbjobs::claim(&bench.client, &HashSet::new()).await.unwrap();
    assert_eq!(jobs.len(), 1, "the question for figures");
}

#[tokio::test]
async fn an_uploaded_dump_is_kept_until_deleted_and_never_counts_as_a_backup_of_the_database() {
    let Some(bench) = bench("upload").await else { return };
    let db = bench.database("db", true).await;
    let dir = bench.dir.path().join("databases");
    let upload = backups::next_id(&bench.client).await.unwrap();
    let gone = Workload { uid: "00000000-0000-0000-0000-000000000000".into(), ..db.clone() };
    assert!(!backups::record_upload(&bench.client, upload, &gone, 5, "00").await.unwrap());
    assert!(backups::record_upload(&bench.client, upload, &db, 5, "00").await.unwrap());
    let (found, file) = backups::file_of(&bench.client, &dir, "db", upload).await.unwrap().unwrap();
    assert_eq!(found.trigger, "upload");
    assert_eq!(file, bench.folder(&db).join(format!("{upload}.dump")));
    assert!(backups::file_of(&bench.client, &dir, "other", upload).await.unwrap().is_none());

    // The only backup the database made itself is not removed without saying so; the upload is.
    let own = bench.back_up("db").await;
    let remove =
        async |id, anyway| backups::mark_removed(&bench.client, "db", id, anyway).await.unwrap();
    assert!(!remove(own.id, false).await, "the only good one");
    assert!(remove(upload, false).await);
    assert!(!remove(upload, true).await, "already removed");
    backups::request_restore_in_place(&bench.client, own.id, &db).await.unwrap().unwrap();
    assert!(!remove(own.id, true).await, "in use by a restore");
}

#[tokio::test]
async fn a_new_password_reaches_the_server_on_stdin_and_then_the_variables() {
    let Some(bench) = bench("rotate").await else { return };
    let db = bench.database("db", true).await;
    // Not while the database is being deployed or backed up.
    contract::dbjobs::request(&bench.client, &db, contract::dbjobs::Kind::Rotate, Some("abc123"))
        .await
        .unwrap()
        .unwrap();
    let busy = HashSet::from(["db".to_owned()]);
    assert!(contract::dbjobs::claim(&bench.client, &busy).await.unwrap().is_empty());
    bench.client.execute("DELETE FROM engine.database_jobs", &[]).await.unwrap();
    let run = async |kind, password| {
        contract::dbjobs::request(&bench.client, &db, kind, password).await.unwrap().unwrap();
        let jobs = contract::dbjobs::claim(&bench.client, &HashSet::new()).await.unwrap();
        bench
            .with_ctx(async |ctx| {
                for job in jobs {
                    controller::dbjobs::run(ctx, job).await;
                }
            })
            .await;
    };
    run(contract::dbjobs::Kind::Rotate, Some("abc123")).await;
    let loaded = bench.fake.loaded.lock().unwrap().clone();
    assert_eq!(loaded, [("password:container-db".to_owned(), "abc123\n".to_owned())]);
    assert!(bench.fake.commands.lock().unwrap().iter().all(|c| !c.contains("abc123")));
    let env = store::env_pairs(&bench.client, "db").await.unwrap();
    assert!(env.contains(&("POSTGRES_PASSWORD".into(), "abc123".into())));
    let state = contract::dbjobs::last_rotation(&bench.client, &db).await.unwrap().unwrap();
    assert_eq!(state.0, "succeeded");
    let left = "SELECT count(*) FROM engine.database_jobs WHERE secret IS NOT NULL";
    assert_eq!(bench.client.query_one(left, &[]).await.unwrap().get::<_, i64>(0), 0);

    run(contract::dbjobs::Kind::Rotate, Some("no'quote")).await;
    let state = contract::dbjobs::last_rotation(&bench.client, &db).await.unwrap().unwrap();
    assert_eq!(state.0, "failed");
}

#[tokio::test]
async fn vpn_ports_are_stable_and_never_shared() {
    let Some(bench) = bench("vpn").await else { return };
    bench.database("one", false).await;
    bench.database("two", false).await;
    let open = async |id| contract::dbjobs::open_vpn(&bench.client, id).await.unwrap();
    assert_eq!(open("one").await, Some(20000));
    assert_eq!(open("two").await, Some(20001));
    assert_eq!(open("one").await, Some(20000), "kept");
    assert!(contract::dbjobs::close_vpn(&bench.client, "one").await.unwrap());
    assert!(!contract::dbjobs::close_vpn(&bench.client, "one").await.unwrap());
    assert_eq!(open("one").await, Some(20000), "the lowest free one");
    assert_eq!(open("missing").await, None);

    // Switched off, but the live container still publishes it: not free, and said to be open.
    bench.go_live("one").await;
    let release = store::get_workload(&bench.client, "one").await.unwrap().unwrap().current_release;
    contract::dbjobs::record_vpn(&bench.client, release.unwrap(), Some(20000)).await.unwrap();
    contract::dbjobs::close_vpn(&bench.client, "one").await.unwrap();
    assert_eq!(contract::dbjobs::published_vpn(&bench.client, "one").await.unwrap(), Some(20000));
    assert_eq!(open("two").await, Some(20001));
    contract::dbjobs::close_vpn(&bench.client, "two").await.unwrap();
    assert_eq!(open("two").await, Some(20001), "20000 is still in use");
    // The next release publishes nothing.
    bench.go_live("one").await;
    assert_eq!(contract::dbjobs::published_vpn(&bench.client, "one").await.unwrap(), None);
    contract::dbjobs::close_vpn(&bench.client, "two").await.unwrap();
    assert_eq!(open("two").await, Some(20000));
}

/// What a dump without `-C` leaves out, carried as the server stores it.
#[tokio::test]
async fn the_settings_and_grants_of_a_database_are_carried_over() {
    let Some(bench) = bench("carry").await else { return };
    let tag = std::process::id();
    let [live, scratch, role] = ["live", "scratch", "role"].map(|n| format!("cs_{n}_{tag}"));
    let run = async |sql: String| bench.client.batch_execute(&sql).await.unwrap();
    for name in [&live, &scratch] {
        run(format!("CREATE DATABASE {name}")).await;
    }
    run(format!("CREATE ROLE {role}")).await;
    run(format!("ALTER DATABASE {live} SET search_path TO shop, \"$user\"")).await;
    run(format!("ALTER DATABASE {live} SET application_name TO 'it''s=here'")).await;
    run(format!("ALTER ROLE {role} IN DATABASE {live} SET work_mem TO '8MB'")).await;
    run(format!("REVOKE CONNECT ON DATABASE {live} FROM PUBLIC")).await;
    run(format!("GRANT CONNECT ON DATABASE {live} TO {role} WITH GRANT OPTION")).await;
    run(jobs::carry_database_settings(&live, &scratch)).await;
    let of = async |name: &str| {
        let sql = "SELECT concat(array(SELECT a::text FROM unnest(d.datacl) a ORDER BY 1), (SELECT string_agg(concat(s.setrole, s.setconfig), \
             ' ' ORDER BY s.setrole) FROM pg_db_role_setting s WHERE s.setdatabase = d.oid)) \
             FROM pg_database d WHERE d.datname = $1";
        bench.client.query_one(sql, &[&name]).await.unwrap().get::<_, String>(0)
    };
    let carried = of(&scratch).await;
    assert_eq!(carried, of(&live).await);
    assert!(carried.contains("work_mem=8MB"), "{carried}");
    for name in [live, scratch] {
        run(format!("DROP DATABASE {name}")).await;
    }
    run(format!("DROP ROLE {role}")).await;
}

/// The swap as the server runs it: both renames or neither.
#[tokio::test]
async fn swapping_two_databases_is_one_transaction() {
    let Some(bench) = bench("swap").await else { return };
    let tag = std::process::id();
    let [live, scratch, previous] =
        ["live", "scratch", "previous"].map(|n| format!("sw_{n}_{tag}"));
    for name in [&live, &scratch] {
        bench.client.batch_execute(&format!("CREATE DATABASE {name}")).await.unwrap();
    }
    let names = async || {
        let sql = "SELECT datname::text FROM pg_database WHERE datname LIKE $1 ORDER BY 1";
        let rows = bench.client.query(sql, &[&format!("sw_%_{tag}")]).await.unwrap();
        rows.iter().map(|row| row.get::<_, String>(0)).collect::<Vec<_>>()
    };
    // The second rename fails: the first is taken back.
    let broken = jobs::swap_databases(&live, "no_such_database", &previous);
    assert!(bench.client.batch_execute(&broken).await.is_err());
    assert_eq!(names().await, [live.clone(), scratch.clone()]);
    let swap = jobs::swap_databases(&live, &scratch, &previous);
    bench.client.batch_execute(&swap).await.unwrap();
    assert_eq!(names().await, [live.clone(), previous.clone()]);
    for name in [live, previous] {
        bench.client.batch_execute(&format!("DROP DATABASE {name}")).await.unwrap();
    }
}

/// The key is read once per process: the test runs itself again with a key file.
#[tokio::test]
async fn a_good_backup_is_copied_and_one_that_is_only_remote_is_restored_from_there() {
    const NAME: &str = "a_good_backup_is_copied_and_one_that_is_only_remote_is_restored_from_there";
    const KEY_FILE: &str = "ENGINE_SECRET_KEY_FILE";
    if std::env::var(KEY_FILE).is_err() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("key");
        std::fs::write(&key, "02".repeat(32)).unwrap();
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", NAME, "--nocapture"])
            .env(KEY_FILE, &key)
            .status()
            .unwrap();
        return assert!(status.success());
    }
    let Some(mut bench) = bench("offsite").await else { return };
    bench.config.policy.offsite_allow_private = true;
    let db = bench.database("db", true).await;
    backups::put_schedule(&bench.client, "db", &every_minute(1)).await.unwrap();
    assert_eq!(bench.back_up("db").await.copy, None, "no target, no copy");

    let s3 = fake_s3::FakeS3::start().await;
    let target = contract::offsite::Target {
        endpoint: s3.endpoint.clone(),
        region: "auto".into(),
        bucket: fake_s3::BUCKET.into(),
        prefix: String::new(),
        access_key: fake_s3::ACCESS_KEY.into(),
        secret_key: fake_s3::secret_key(),
        keep_days: 0,
    };
    contract::offsite::put(&bench.client, &target).await.unwrap();
    let first = bench.back_up("db").await;
    assert_eq!(first.copy.unwrap().status, "waiting");
    // One file is kept here, but not before the older one has its copy.
    let second = bench.back_up("db").await;
    let folder = bench.folder(&db);
    let names = |ids: &[i64]| ids.iter().map(|id| format!("{id}.dump")).collect::<Vec<_>>();
    assert_eq!(files(&folder), names(&[first.id, second.id]));
    let policy = &bench.config.policy;
    while controller::offsite::step(&bench.client, policy).await.unwrap() {}
    let third = bench.back_up("db").await;
    assert_eq!(files(&folder), names(&[third.id]));
    let first = bench.backup("db", first.id).await;
    assert!(first.removed_at.is_some() && first.obtainable(), "{first:?}");

    // The bucket does not answer: the restore says so and nothing was loaded.
    let new = bench.database("new", true).await;
    s3.fail("GET", 403, "AccessDenied", 1);
    backups::request_restore(&bench.client, first.id, &new).await.unwrap().unwrap();
    assert_eq!(bench.work().await, 1);
    let done = backups::restore_into(&bench.client, &new).await.unwrap().unwrap();
    assert!(done.error.unwrap().contains("Uzaktaki kopya indirilemedi"));
    assert!(bench.fake.loaded.lock().unwrap().is_empty());

    // A file that was arriving when the controller was killed is swept, and the restore works.
    std::fs::write(folder.join(format!("{}.restore-9", first.id)), "half").unwrap();
    bench.with_ctx(async |ctx| jobs::recover(ctx).await.unwrap()).await;
    assert_eq!(files(&folder), names(&[third.id]));
    let again = bench.database("again", true).await;
    backups::request_restore(&bench.client, first.id, &again).await.unwrap().unwrap();
    assert_eq!(bench.work().await, 1);
    let done = backups::restore_into(&bench.client, &again).await.unwrap().unwrap();
    assert_eq!((done.status.as_str(), done.items), ("succeeded", Some(3)), "{done:?}");
    assert_eq!(bench.fake.loaded.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn files_held_for_a_copy_that_is_never_made_do_not_fill_the_disk_for_good() {
    let Some(mut bench) = bench("held").await else { return };
    let db = bench.database("db", true).await;
    backups::put_schedule(&bench.client, "db", &every_minute(1)).await.unwrap();
    let old = bench.back_up("db").await.id;
    let copying = "INSERT INTO engine.backup_copies (backup_id, status) VALUES ($1, 'uploading')";
    bench.client.execute(copying, &[&old]).await.unwrap();
    let newest = bench.back_up("db").await.id;
    let folder = bench.folder(&db);
    let names = |ids: &[i64]| ids.iter().map(|id| format!("{id}.dump")).collect::<Vec<_>>();
    assert_eq!(files(&folder), names(&[old, newest]), "held for a day");

    let aged = "UPDATE engine.database_backups SET requested_at = now() - interval '25 hours'
                WHERE id = $1";
    bench.client.execute(aged, &[&old]).await.unwrap();
    bench.config.policy.min_free_bytes = 1 << 60;
    backups::request_backup(&bench.client, "db").await.unwrap().unwrap();
    assert_eq!(bench.work().await, 1);
    let failed = bench.backup("db", newest + 1).await;
    assert!(failed.error.unwrap().contains("ENGINE_MIN_FREE_GB"));
    assert_eq!(files(&folder), names(&[newest]), "the full disk was relieved first");
}
