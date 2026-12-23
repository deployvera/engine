// SPDX-License-Identifier: FSL-1.1-ALv2
//! Copies of backups against an S3 server in this process and a real Postgres
//! (`ENGINE_TEST_DATABASE_URL`). The encryption key is read once per process, so
//! [`copies_of_backups`] runs the others in a second process that has one.

mod fake_s3;

use contract::backups;
use contract::model::{Database, DatabaseEngine, Source, Spec};
use contract::offsite::{self as target, Target};
use contract::store::{self, NewWorkload};
use controller::config::Policy;
use controller::offsite::{self, recover, step};
use fake_s3::{ACCESS_KEY, BUCKET, FakeS3, secret_key};
use sha2::{Digest, Sha256};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::time::Duration;
use tokio_postgres::Client;

const KEY_FILE: &str = "ENGINE_SECRET_KEY_FILE";
const MIB: usize = 1 << 20;

#[test]
fn copies_of_backups() {
    if std::env::var("ENGINE_TEST_DATABASE_URL").is_err() || std::env::var(KEY_FILE).is_ok() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let key = dir.path().join("key");
    std::fs::write(&key, "01".repeat(32)).unwrap();
    std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--nocapture"])
        .env(KEY_FILE, &key)
        .status()
        .unwrap();
    assert!(status.success());
}

struct Bench {
    client: Client,
    url: String,
    policy: Policy,
    s3: FakeS3,
    uid: String,
    dir: tempfile::TempDir,
}

/// `None` when started without the key, for example by `--include-ignored`.
async fn bench(name: &str) -> Option<Bench> {
    let url = std::env::var("ENGINE_TEST_DATABASE_URL").ok()?;
    std::env::var(KEY_FILE).ok()?;
    let admin = contract::connect(&url).await.unwrap();
    let name = format!("engine_offsite_{name}_{}", std::process::id());
    admin.batch_execute(&format!("CREATE DATABASE {name}")).await.unwrap();
    let url = format!("{}/{name}", url.rsplit_once('/').unwrap().0);
    let mut client = contract::connect(&url).await.unwrap();
    contract::migrate(&mut client).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let policy = Policy {
        backup_dir: Some(dir.path().to_owned()),
        offsite_allow_private: true,
        ..Policy::default()
    };
    let postgres = Database { engine: DatabaseEngine::Postgres, version: "18".into() };
    let mut spec = Spec { database: Some(postgres.clone()), ..Spec::default() };
    spec.apply_database();
    let new = NewWorkload {
        id: "db".into(),
        source: Some(Source::Image { image: postgres.image() }),
        port: Some(5432),
        hosts: vec![],
        spec,
        replicas: 1,
        node_id: None,
    };
    let uid = store::create_workload(&client, &new).await.unwrap().uid;
    let bench = Bench { client, url, policy, s3: FakeS3::start().await, uid, dir };
    target::put(&bench.client, &bench.target()).await.unwrap();
    Some(bench)
}

fn content(size: usize) -> Vec<u8> {
    (0..size).map(|i| (i / 3 + i / MIB) as u8).collect()
}

impl Bench {
    fn target(&self) -> Target {
        Target {
            endpoint: self.s3.endpoint.clone(),
            region: "auto".into(),
            bucket: BUCKET.into(),
            prefix: "one/two".into(),
            access_key: ACCESS_KEY.into(),
            secret_key: secret_key(),
            keep_days: 0,
        }
    }

    fn file(&self, id: i64) -> PathBuf {
        self.dir.path().join(format!("db-{}/{id}.dump", self.uid))
    }

    /// How the names of its objects begin.
    fn start(&self, id: i64) -> String {
        format!("one/two/db-{}/{id}.dump.", self.uid)
    }

    async fn object(&self, id: i64) -> String {
        let sql = "SELECT object FROM engine.backup_copies WHERE backup_id = $1";
        self.client.query_one(sql, &[&id]).await.unwrap().get(0)
    }

    /// A good backup with its file, `days` old, and its copy asked for.
    async fn backup(&self, content: &[u8], days: i32) -> i64 {
        let sha256: String =
            Sha256::digest(content).iter().map(|byte| format!("{byte:02x}")).collect();
        let sql = "INSERT INTO engine.database_backups (workload_id, workload_uid, spec, trigger,
                       status, bytes, sha256, items, requested_at, finished_at)
                   SELECT id, uid, spec, 'manual', 'succeeded', $1, $2, 3,
                          now() - make_interval(days => $3), now()
                   FROM engine.workloads WHERE id = 'db' RETURNING id";
        let size = content.len() as i64;
        let row = self.client.query_one(sql, &[&size, &sha256, &days]).await.unwrap();
        let id = row.get(0);
        std::fs::create_dir_all(self.file(id).parent().unwrap()).unwrap();
        std::fs::write(self.file(id), content).unwrap();
        assert!(target::request_copy(&self.client, "db", id).await.unwrap());
        id
    }

    async fn step(&self) -> bool {
        step(&self.client, &self.policy).await.unwrap()
    }

    async fn copy(&self, id: i64) -> backups::RemoteCopy {
        backups::backup(&self.client, "db", id).await.unwrap().unwrap().0.copy.unwrap()
    }

    async fn due_now(&self) {
        let sql = "UPDATE engine.backup_copies SET next_at = now()";
        self.client.execute(sql, &[]).await.unwrap();
    }

    /// As retention does: the file goes, the row stays.
    async fn lose_file(&self, id: i64) {
        std::fs::remove_file(self.file(id)).unwrap();
        let sql = "UPDATE engine.database_backups SET removed_at = now() WHERE id = $1";
        self.client.execute(sql, &[&id]).await.unwrap();
    }

    fn files(&self) -> usize {
        std::fs::read_dir(self.file(0).parent().unwrap()).unwrap().count()
    }
}

#[tokio::test]
#[ignore = "run by copies_of_backups"]
async fn a_copy_is_encrypted_described_and_comes_back_whole() {
    let Some(bench) = bench("round").await else { return };
    let plain = b"PGDMP a customer's row".repeat(100);
    let id = bench.backup(&plain, 0).await;
    assert!(!target::request_copy(&bench.client, "db", id + 1).await.unwrap());
    assert!(bench.step().await);
    assert!(!bench.step().await, "nothing left to do");
    let copy = bench.copy(id).await;
    assert!(copy.usable() && copy.copied_at.is_some() && copy.error.is_none(), "{copy:?}");
    assert!(!target::request_copy(&bench.client, "db", id).await.unwrap(), "it is there");

    let object = bench.object(id).await;
    assert!(object.starts_with(&bench.start(id)) && object.ends_with(".enc"), "{object}");
    let sent = bench.s3.object(&object);
    assert!(sent.starts_with(b"EVBACK01") && !sent.windows(8).any(|w| w == b"customer"));
    let manifest = bench.s3.object(&format!("{object}.json"));
    let manifest: serde_json::Value = serde_json::from_slice(&manifest).unwrap();
    assert_eq!((&manifest["workload"], &manifest["engine"]), (&"db".into(), &"postgres".into()));
    assert_eq!(manifest["bytes"], plain.len());
    assert_eq!(manifest["object_bytes"], sent.len());
    assert_eq!(manifest["object"], object);
    assert_eq!(manifest["key_id"].as_str().unwrap().as_bytes(), &sent[8..16]);

    // Asked for by a person, and by a restore; a file that is here is left alone.
    for restore in [None, Some(4)] {
        bench.lose_file(id).await;
        match restore {
            None => {
                assert!(target::request_fetch(&bench.client, "db", id).await.unwrap());
                assert!(bench.copy(id).await.fetching);
                assert!(bench.step().await);
                assert!(!bench.copy(id).await.fetching);
            }
            Some(restore) => {
                let fetched = offsite::ensure_file(&bench.client, &bench.policy, id, restore);
                fetched.await.unwrap();
            }
        }
        assert_eq!(std::fs::read(bench.file(id)).unwrap(), plain);
        let mode = std::fs::metadata(bench.file(id)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let found = backups::backup(&bench.client, "db", id).await.unwrap().unwrap().0;
        assert!(found.removed_at.is_none());
    }

    // Damaged there: nothing is left here.
    bench.lose_file(id).await;
    let path = format!("/{BUCKET}/{object}");
    bench.s3.state.lock().unwrap().objects.get_mut(&path).unwrap()[60] ^= 1;
    target::request_fetch(&bench.client, "db", id).await.unwrap();
    bench.step().await;
    let copy = bench.copy(id).await;
    assert!(!copy.fetching && copy.fetch_error.unwrap().contains("bozuk"));
    assert_eq!(bench.files(), 0);

    // Another bucket is configured: the copy is not reachable, and says so.
    let other = Target { bucket: "other".into(), ..bench.target() };
    target::put(&bench.client, &other).await.unwrap();
    assert!(!bench.copy(id).await.here);
    assert!(!target::request_fetch(&bench.client, "db", id).await.unwrap());
    let refused = offsite::ensure_file(&bench.client, &bench.policy, id, 5).await.unwrap_err();
    assert!(refused.contains("başka bir kovada"), "{refused}");
}

#[tokio::test]
#[ignore = "run by copies_of_backups"]
async fn a_large_file_goes_in_parts_and_a_failed_upload_is_aborted_and_tried_again() {
    let Some(bench) = bench("parts").await else { return };
    let plain = content(20 * MIB + 5);
    let id = bench.backup(&plain, 0).await;
    bench.s3.fail(
        &format!("PUT /{BUCKET}/{}*?partNumber=2", bench.start(id)),
        403,
        "AccessDenied",
        1,
    );
    assert!(bench.step().await);
    let copy = bench.copy(id).await;
    assert_eq!((copy.status.as_str(), copy.attempts), ("waiting", 1), "{copy:?}");
    assert!(copy.error.unwrap().contains("izni yok"));
    assert_eq!(bench.s3.open_uploads(), 0, "aborted");
    assert!(!bench.step().await, "not before its time");

    // "a 200 OK response can contain either a success or an error"
    bench.due_now().await;
    bench.s3.fail(
        &format!("POST /{BUCKET}/{}*?uploadId", bench.start(id)),
        200,
        "InternalError",
        9,
    );
    let waiting = bench.step();
    // The client itself tries a passing error again, with pauses.
    tokio::time::timeout(Duration::from_secs(30), waiting).await.unwrap();
    assert_eq!(bench.copy(id).await.attempts, 2);
    assert_eq!((bench.s3.open_uploads(), bench.s3.names().len()), (0, 0));

    bench.s3.state.lock().unwrap().fail.clear();
    bench.due_now().await;
    bench.step().await;
    assert!(bench.copy(id).await.usable());
    let seen = bench.s3.state.lock().unwrap().seen.clone();
    let parts = seen.iter().rev().filter(|line| line.contains("partNumber=")).take(3);
    assert!(parts.last().unwrap().contains("partNumber=1&"), "8 + 8 + 4 MiB");
    bench.lose_file(id).await;
    offsite::ensure_file(&bench.client, &bench.policy, id, 1).await.unwrap();
    assert!(std::fs::read(bench.file(id)).unwrap() == plain);
}

#[tokio::test]
#[ignore = "run by copies_of_backups"]
async fn a_controller_killed_in_the_middle_leaves_no_open_upload_behind() {
    let Some(bench) = bench("restart").await else { return };
    let id = bench.backup(&content(20 * MIB), 0).await;
    bench.s3.state.lock().unwrap().hang = Some("partNumber=2".into());
    let killed = tokio::time::timeout(Duration::from_secs(4), bench.step()).await;
    assert!(killed.is_err());
    assert_eq!((bench.copy(id).await.status.as_str(), bench.s3.open_uploads()), ("uploading", 1));
    assert!(!bench.step().await, "somebody is on it");

    bench.s3.state.lock().unwrap().hang = None;
    let arriving = bench.file(id).with_file_name(format!("{id}.fetch"));
    std::fs::write(&arriving, "a customer's row").unwrap();
    recover(&bench.client, &bench.policy).await.unwrap();
    assert!(!arriving.exists() && bench.file(id).exists(), "nothing readable is left behind");
    recover(&bench.client, &bench.policy).await.unwrap();
    assert!(bench.step().await);
    assert!(bench.copy(id).await.usable());
    assert_eq!(bench.s3.open_uploads(), 0);
    let seen = bench.s3.state.lock().unwrap().seen.clone();
    assert!(seen.iter().any(|line| line.starts_with("DELETE") && line.contains("upload-1")));
}

#[tokio::test]
#[ignore = "run by copies_of_backups"]
async fn a_copy_that_cannot_work_is_reported_and_given_up() {
    let Some(bench) = bench("failed").await else { return };
    // The file changed on this disk: never sent as a good copy, and an open upload is aborted.
    let id = bench.backup(&content(9 * MIB), 0).await;
    std::fs::write(bench.file(id), vec![1; 9 * MIB]).unwrap();
    bench.step().await;
    let copy = bench.copy(id).await;
    assert!(copy.status == "failed" && copy.error.unwrap().contains("bozulmuş"));
    assert_eq!((bench.s3.open_uploads(), bench.s3.names().len()), (0, 0));

    let id = bench.backup(b"x", 0).await;
    std::fs::remove_file(bench.file(id)).unwrap();
    bench.step().await;
    assert_eq!(bench.copy(id).await.status, "failed");

    // The wrong secret: reported after three tries, over after ten.
    let id = bench.backup(b"y", 0).await;
    let wrong = Target { secret_key: "wrong".repeat(4), ..bench.target() };
    target::put(&bench.client, &wrong).await.unwrap();
    // Saving tries the one whose file is gone again too; it fails for good again.
    for tried in 1..=10 {
        bench.due_now().await;
        while bench.step().await {}
        let copy = bench.copy(id).await;
        assert_eq!(copy.attempts, tried);
        assert_eq!(copy.status, if tried < 10 { "waiting" } else { "failed" });
        assert!(copy.error.unwrap().contains("Gizli anahtar yanlış"));
        // Until then the backup before it is the newest whose fate is known.
        let failing = target::failing(&bench.client).await.unwrap().unwrap();
        let about = if tried < 3 { "bu sunucuda yok" } else { "Gizli anahtar yanlış" };
        assert!(failing.count == 1 && failing.error.contains(about), "{tried}: {failing:?}");
    }
    bench.due_now().await;
    assert!(!bench.step().await);
    let local = backups::backup(&bench.client, "db", id).await.unwrap().unwrap().0;
    assert_eq!(local.status, "succeeded", "the backup itself is good");

    // The right one is saved: the copy is made and nothing is wrong any more.
    target::put(&bench.client, &bench.target()).await.unwrap();
    while bench.step().await {}
    assert!(bench.copy(id).await.usable());
    assert_eq!(target::failing(&bench.client).await.unwrap(), None);
}

#[tokio::test]
#[ignore = "run by copies_of_backups"]
async fn old_copies_go_only_when_asked_and_never_the_newest() {
    let Some(bench) = bench("expire").await else { return };
    let old = bench.backup(b"old", 40).await;
    let newest = bench.backup(b"newest", 35).await;
    while bench.step().await {}
    assert_eq!(bench.s3.names().len(), 4, "0 days: nothing is ever removed");

    target::put(&bench.client, &Target { keep_days: 30, ..bench.target() }).await.unwrap();
    bench.s3.fail("DELETE", 403, "AccessDenied", 1);
    while bench.step().await {}
    assert_eq!(bench.copy(old).await.status, "deleting", "tried again later");
    bench.due_now().await;
    while bench.step().await {}
    assert_eq!(bench.copy(old).await.status, "deleted");
    assert!(bench.copy(newest).await.usable());
    assert_eq!(bench.s3.names().len(), 2);

    // By hand, but not under a restore.
    let sql = "INSERT INTO engine.database_restores (backup_id, target_id, target_uid, status)
               SELECT $1, id, uid, 'queued' FROM engine.workloads";
    bench.client.execute(sql, &[&newest]).await.unwrap();
    assert!(!target::request_delete(&bench.client, "db", newest).await.unwrap());
    bench.client.execute("DELETE FROM engine.database_restores", &[]).await.unwrap();
    assert!(target::request_delete(&bench.client, "db", newest).await.unwrap());
    while bench.step().await {}
    assert!(bench.s3.names().is_empty());
    assert!(target::request_copy(&bench.client, "db", newest).await.unwrap(), "and back again");

    assert!(target::remove(&bench.client).await.unwrap());
    let found = backups::backup(&bench.client, "db", newest).await.unwrap().unwrap().0;
    assert_eq!(found.copy, None, "nothing waits for a target that is gone");
    assert!(!bench.step().await);
}

#[tokio::test]
#[ignore = "run by copies_of_backups"]
async fn a_private_address_gets_nothing_and_the_loop_wakes_up_by_itself() {
    let Some(bench) = bench("loop").await else { return };
    let port = bench.s3.endpoint.rsplit(':').next().unwrap();
    let inside = Target { endpoint: format!("https://127.0.0.1:{port}"), ..bench.target() };
    target::put(&bench.client, &inside).await.unwrap();
    let id = bench.backup(b"z", 0).await;
    let policy = Policy { offsite_allow_private: false, ..bench.policy.clone() };
    assert!(step(&bench.client, &policy).await.unwrap());
    assert!(bench.copy(id).await.error.unwrap().contains("iç ağa"));
    assert!(bench.s3.state.lock().unwrap().seen.is_empty());

    let done = async {
        tokio::time::sleep(Duration::from_millis(500)).await;
        target::put(&bench.client, &bench.target()).await.unwrap();
        while !bench.copy(id).await.usable() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    tokio::select! {
        () = offsite::run(&bench.url, &bench.policy) => unreachable!(),
        done = tokio::time::timeout(Duration::from_secs(20), done) => done.unwrap(),
    }
}

#[tokio::test]
#[ignore = "run by copies_of_backups"]
async fn a_number_that_is_used_again_never_replaces_an_older_copy() {
    let Some(bench) = bench("again").await else { return };
    let id = bench.backup(b"before the disaster", 0).await;
    while bench.step().await {}
    let old = bench.object(id).await;
    let bytes = bench.s3.object(&old);
    // The engine's database comes back from a dump that is older than this backup.
    let sql = "DELETE FROM engine.database_backups;
               ALTER SEQUENCE engine.database_backups_id_seq RESTART";
    bench.client.batch_execute(sql).await.unwrap();
    assert_eq!(bench.backup(b"after it", 0).await, id);
    while bench.step().await {}
    assert_ne!(bench.object(id).await, old);
    assert!(bench.s3.object(&old) == bytes);
    assert_eq!(bench.s3.names().len(), 4);
}

#[tokio::test]
#[ignore = "run by copies_of_backups"]
async fn a_good_copy_is_not_forgotten_when_a_second_one_elsewhere_fails() {
    let Some(bench) = bench("second").await else { return };
    let id = bench.backup(b"x", 0).await;
    while bench.step().await {}
    let object = bench.object(id).await;
    let other = Target { bucket: "other".into(), ..bench.target() };
    target::put(&bench.client, &other).await.unwrap();
    assert!(target::request_copy(&bench.client, "db", id).await.unwrap());
    assert!(bench.step().await);
    let copy = bench.copy(id).await;
    assert!(copy.status == "waiting" && copy.error.unwrap().contains("böyle bir kova"));
    assert_eq!(bench.object(id).await, object);

    // The first bucket again: the copy there is good without another upload, also when the file
    // here is gone meanwhile.
    bench.lose_file(id).await;
    target::put(&bench.client, &bench.target()).await.unwrap();
    assert!(bench.copy(id).await.usable(), "{:?}", bench.copy(id).await);
    assert!(!bench.step().await);
    offsite::ensure_file(&bench.client, &bench.policy, id, 1).await.unwrap();
    assert_eq!(std::fs::read(bench.file(id)).unwrap(), b"x");
}

/// Against a real service. Not in CI: set `ENGINE_TEST_S3_ENDPOINT`, `_REGION`, `_BUCKET`,
/// `_ACCESS_KEY` and `_SECRET_KEY` (a MinIO container, or a test bucket of R2, B2 or AWS).
#[tokio::test]
#[ignore = "run by copies_of_backups, does nothing without ENGINE_TEST_S3_ENDPOINT"]
async fn a_real_bucket_takes_and_returns_a_file_in_parts() {
    let of = |name: &str| std::env::var(format!("ENGINE_TEST_S3_{name}"));
    if of("ENDPOINT").is_err() {
        return;
    }
    let Some(bench) = bench("real").await else { return };
    let real = Target {
        endpoint: of("ENDPOINT").unwrap(),
        region: of("REGION").unwrap(),
        bucket: of("BUCKET").unwrap(),
        prefix: "engine-test".into(),
        access_key: of("ACCESS_KEY").unwrap(),
        secret_key: of("SECRET_KEY").unwrap(),
        keep_days: 0,
    };
    builder::s3::Bucket::new(real.clone(), true).unwrap().probe().await.unwrap();
    target::put(&bench.client, &real).await.unwrap();
    let plain = content(20 * MIB);
    let id = bench.backup(&plain, 0).await;
    bench.step().await;
    assert!(bench.copy(id).await.usable(), "{:?}", bench.copy(id).await);
    bench.lose_file(id).await;
    offsite::ensure_file(&bench.client, &bench.policy, id, 1).await.unwrap();
    assert!(std::fs::read(bench.file(id)).unwrap() == plain);
    assert!(target::request_delete(&bench.client, "db", id).await.unwrap());
    bench.step().await;
    assert_eq!(bench.copy(id).await.status, "deleted");
}
