// SPDX-License-Identifier: FSL-1.1-ALv2
//! Encrypted values in a real Postgres (`ENGINE_TEST_DATABASE_URL`, CI sets it). The key is read
//! once per process from the environment, so the test runs itself again with a key file; it works
//! in its own database because the conversion touches every row.

use contract::git::{self, Credential, Kind};
use contract::model::{EnvScope, EnvVar};
use contract::sealed_file::Sealer;
use contract::{files, notify, offsite, previews, push, registries, secret, shared, store, trash};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::Command;
use tokio_postgres::Client;

const TEST: &str = "secrets_are_encrypted_in_the_database_and_opened_by_the_store";
const URL: &str = "ENGINE_SECRETS_TEST_URL";
const KEY_FILE: &str = "ENGINE_SECRET_KEY_FILE";
const PASSWORD: &str = "s3cret-database-password";
const DUMP: &[u8] = b"PGDMP the whole dump";
const TOKEN: &str = "ghs_secretstest0123456789";

/// Next to the key file of the process that has one.
fn sealed_file() -> PathBuf {
    PathBuf::from(std::env::var(KEY_FILE).unwrap()).with_extension("enc")
}

fn var(key: &str) -> EnvVar {
    EnvVar { key: key.into(), value: PASSWORD.into(), scope: EnvScope::Both }
}

/// Every stored text of every place, as one string.
async fn stored(client: &Client) -> String {
    client
        .query_one(
            "SELECT concat((SELECT string_agg(value, ' ') FROM engine.workload_env),
                           (SELECT string_agg(compose::text, ' ') FROM engine.releases),
                           (SELECT string_agg(git_token, ' ') FROM engine.release_credentials),
                           (SELECT string_agg(value, ' ') FROM engine.env_set_vars),
                           (SELECT string_agg(target || ' ' || extra, ' ')
                            FROM engine.notify_channels),
                           (SELECT string_agg(content, ' ') FROM engine.service_files),
                           (SELECT string_agg(secret, ' ') FROM engine.git_access),
                           (SELECT string_agg(secret, ' ') FROM engine.push_deploy),
                           (SELECT string_agg(value, ' ') FROM engine.preview_env),
                           (SELECT string_agg(password, ' ') FROM engine.registry_credentials),
                           (SELECT string_agg(snapshot::text, ' ') FROM engine.trash),
                           (SELECT secret_key FROM engine.backup_target))",
            &[],
        )
        .await
        .unwrap()
        .get(0)
}

fn login() -> registries::Login {
    registries::Login {
        host: "ghcr.io".into(),
        username: "bot".into(),
        password: PASSWORD.into(),
        for_customers: false,
    }
}

fn bucket() -> offsite::Target {
    offsite::Target {
        endpoint: "https://s3.example.com".into(),
        region: "auto".into(),
        bucket: "copies".into(),
        prefix: String::new(),
        access_key: "id".into(),
        secret_key: PASSWORD.into(),
        keep_days: 0,
    }
}

fn pinned() -> serde_json::Value {
    serde_json::json!({
        "hash": "h", "checkout": "1", "images": {"web": {"ref": "engine/app-web:1", "id": "x"}},
        "file": {"services": {"web": {"environment": {"DB": PASSWORD}}}}
    })
}

async fn all_readable(client: &Client, compose: i64, build: i64) {
    let pairs = store::env_pairs(client, "app").await.unwrap();
    assert_eq!(pairs, [("DB".into(), PASSWORD.into()), ("URL".into(), PASSWORD.to_owned())]);
    assert_eq!(store::build_pairs(client, "app").await.unwrap(), pairs);
    assert_eq!(store::release_compose(client, compose).await.unwrap().unwrap(), pinned());
    assert_eq!(store::git_token(client, build).await.unwrap().as_deref(), Some(TOKEN));
    let kept = files::contents(client, "app").await.unwrap();
    assert!(kept.len() == 1 && kept[0].content == PASSWORD);
    let (images, checkouts) = store::compose_to_keep(client, 2).await.unwrap();
    assert!(images.contains("engine/app-web:1") && checkouts.len() == 1, "cleanup needs no key");
}

/// First pass: no key. Writes clear rows and reads them.
async fn without_a_key(client: &mut Client) {
    contract::migrate(client).await.unwrap();
    client
        .batch_execute("INSERT INTO engine.workloads (id, image) VALUES ('app', 'x'), ('b', 'x')")
        .await
        .unwrap();
    store::replace_env(client, "app", &[var("DB")]).await.unwrap();
    store::set_env_var(client, "app", &var("URL")).await.unwrap();
    let compose: i64 = client
        .query_one(
            "INSERT INTO engine.releases (workload_id, status, image)
             VALUES ('app', 'superseded', 'compose:1') RETURNING id",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    store::set_release_compose(client, "app", compose, &pinned()).await.unwrap();
    let build = store::enqueue_build_with_token(client, "app", None, Some(TOKEN), None, false)
        .await
        .unwrap()
        .id;
    assert!(shared::create(client, "set").await.unwrap());
    assert!(shared::set_var(client, "set", &var("SHARED")).await.unwrap());
    shared::attach(client, "b", "set", true).await.unwrap();
    let file = files::ServiceFile {
        service: "web".into(),
        path: "/app/config.yml".into(),
        content: PASSWORD.into(),
    };
    files::put(client, "app", &file).await.unwrap();
    let secrets = notify::Secrets {
        kind: "webhook".into(),
        target: format!("https://example.com/{TOKEN}"),
        extra: PASSWORD.into(),
    };
    notify::create(client, "team", &secrets, &[]).await.unwrap().unwrap();
    // A deleted workload keeps its values as they were stored, one variable and one file here.
    client
        .batch_execute("INSERT INTO engine.workloads (id, image) VALUES ('old', '')")
        .await
        .unwrap();
    store::set_env_var(client, "old", &var("DB")).await.unwrap();
    files::put(client, "old", &file).await.unwrap();
    trash::delete_workload(client, "old", "test").await.unwrap().unwrap();
    let refused = registries::put(client, &login()).await.unwrap_err().to_string();
    assert!(refused.contains("ENGINE_SECRET_KEY_FILE") && !refused.contains(PASSWORD));
    assert!(registries::list(client).await.unwrap().is_empty(), "never in clear text");
    let refused = offsite::put(client, &bucket()).await.unwrap_err().to_string();
    assert!(refused.contains("ENGINE_SECRET_KEY_FILE") && !refused.contains(PASSWORD));
    assert!(offsite::shown(client).await.unwrap().is_none(), "never in clear text");
    assert!(Sealer::new(&b"dump"[..]).is_err(), "no copy without a key");
    all_readable(client, compose, build).await;
    let text = stored(client).await;
    assert_eq!((text.matches(PASSWORD).count(), text.matches(TOKEN).count()), (8, 2));
    assert!(secret::convert(client, true).await.unwrap_err().contains("is not set"));

    // Repository access and hook secrets are never stored in clear text.
    assert!(git::create_key(client, "app").await.is_err());
    assert!(git::set_token(client, "app", "example.com:443", TOKEN).await.is_err());
    assert!(push::set_secret(client, "app", PASSWORD).await.is_err());
    assert!(push::settings(client, "app").await.unwrap().is_none());
    let refused = previews::put_variable(client, "app", &var("DB")).await.unwrap_err().to_string();
    assert!(refused.contains("ENGINE_SECRET_KEY_FILE") && !refused.contains(PASSWORD));
}

const HOST: &str = "git.example.com:443";

/// Repository access and the hook secret: sealed for their workload, a token for its host only.
async fn git_access(client: &Client) {
    let public = git::create_key(client, "app").await.unwrap();
    git::set_token(client, "app", HOST, TOKEN).await.unwrap();
    push::set_secret(client, "app", PASSWORD).await.unwrap();
    let text = stored(client).await;
    assert!(!text.contains(PASSWORD) && !text.contains(TOKEN) && !text.contains("PRIVATE KEY"));
    assert_eq!(push::active_secret(client, "app").await.unwrap().as_deref(), Some(PASSWORD));
    assert_eq!(push::active_secret(client, "b").await.unwrap(), None);

    let get = async |id: &str, kind, host: &str| git::credential(client, id, kind, host).await;
    let token = get("app", Kind::Token, HOST).await.unwrap();
    assert!(matches!(token, Some(Credential::Token(token)) if token == TOKEN));
    for (id, host) in [("app", "evil.example:443"), ("app", "git.example.com:8443"), ("b", HOST)] {
        assert!(get(id, Kind::Token, host).await.unwrap().is_none(), "{id} {host}");
    }

    let keys = |found: Option<Credential>| match found {
        Some(Credential::Ssh { private_key, host_keys }) => {
            assert!(private_key.contains("PRIVATE KEY"));
            host_keys
        }
        _ => panic!("no key"),
    };
    assert_eq!(keys(get("app", Kind::Ssh, "github.com:22").await.unwrap()).len(), 2);
    let (host, host_key) = ("git.example.com:22", git::known_host_keys("gitlab.com:22")[0]);
    assert!(keys(get("app", Kind::Ssh, host).await.unwrap()).is_empty(), "not confirmed");
    assert!(git::trust_host(client, "app", host, host_key).await.unwrap());
    assert!(!git::trust_host(client, "b", host, host_key).await.unwrap());
    assert_eq!(keys(get("app", Kind::Ssh, host).await.unwrap()), [host_key]);
    assert!(keys(get("app", Kind::Ssh, "other.example:22").await.unwrap()).is_empty());
    let shown = git::stored(client, "app").await.unwrap();
    assert_eq!(shown.public_key, Some(public));
    assert_eq!(shown.token_host.as_deref(), Some(HOST));

    // A preview variable opens for the previews of its workload and nowhere else.
    assert!(previews::put_variable(client, "app", &var("DB")).await.unwrap());
    assert!(!stored(client).await.contains(PASSWORD));
    previews::copy_variables(client, "app", "b").await.unwrap();
    let pairs = store::env_pairs(client, "b").await.unwrap();
    assert!(pairs.contains(&("DB".into(), PASSWORD.into())));
    client
        .batch_execute(
            "UPDATE engine.workload_env SET value = (SELECT value FROM engine.preview_env)
                        WHERE workload_id = 'b'",
        )
        .await
        .unwrap();
    assert!(store::env_pairs(client, "b").await.is_err());
    client.batch_execute("DELETE FROM engine.workload_env WHERE workload_id = 'b'").await.unwrap();

    // Rows copied to another workload do not open.
    client
        .batch_execute(
            "INSERT INTO engine.git_access (workload_id, kind, secret, public_key, host)
             SELECT 'b', kind, secret, public_key, host FROM engine.git_access;
             INSERT INTO engine.push_deploy (workload_id, secret)
             SELECT 'b', secret FROM engine.push_deploy;",
        )
        .await
        .unwrap();
    assert!(get("b", Kind::Token, HOST).await.is_err());
    assert!(get("b", Kind::Ssh, "github.com:22").await.is_err());
    assert!(push::active_secret(client, "b").await.is_err());
    client
        .batch_execute(
            "DELETE FROM engine.git_access WHERE workload_id = 'b';
             DELETE FROM engine.push_deploy WHERE workload_id = 'b'",
        )
        .await
        .unwrap();
}

/// Second pass, in a process with the key.
async fn with_a_key(client: &mut Client) {
    let ids = client.query("SELECT id FROM engine.releases ORDER BY id", &[]).await.unwrap();
    let (compose, build): (i64, i64) = (ids[0].get(0), ids[1].get(0));
    // Clear rows stay readable; the step encrypts them once, and once only.
    all_readable(client, compose, build).await;
    assert_eq!(secret::convert(client, true).await.unwrap(), 10);
    assert_eq!(store::env_pairs(client, "b").await.unwrap(), [("SHARED".into(), PASSWORD.into())]);
    let channel = notify::list(client).await.unwrap()[0].id;
    assert_eq!(notify::secrets(client, channel).await.unwrap().unwrap().extra, PASSWORD);
    let sealed = stored(client).await;
    assert!(!sealed.contains(PASSWORD) && !sealed.contains(TOKEN));
    assert_eq!(secret::convert(client, true).await.unwrap(), 0);
    assert_eq!(stored(client).await, sealed);
    all_readable(client, compose, build).await;

    // A row copied to another name or workload does not open, and the step refuses it whole.
    for (workload, key) in [("app", "COPY"), ("b", "DB")] {
        client
            .execute(
                "INSERT INTO engine.workload_env (workload_id, key, value, scope)
                 SELECT $1, $2, value, scope FROM engine.workload_env
                 WHERE workload_id = 'app' AND key = 'DB'",
                &[&workload, &key],
            )
            .await
            .unwrap();
        let error = store::env_pairs(client, workload).await.unwrap_err();
        assert!(error.to_string().contains("cannot be decrypted"), "{error}");
        let before = stored(client).await;
        assert!(secret::convert(client, false).await.is_err());
        assert_eq!(stored(client).await, before, "nothing is half converted");
        assert!(store::remove_env_var(client, workload, key).await.unwrap());
    }

    assert_eq!(secret::convert(client, false).await.unwrap(), 10);
    assert_eq!(secret::convert(client, false).await.unwrap(), 0);
    let text = stored(client).await;
    assert_eq!((text.matches(PASSWORD).count(), text.matches(TOKEN).count()), (8, 2));
    all_readable(client, compose, build).await;

    client
        .batch_execute("DELETE FROM engine.env_set_vars; DELETE FROM engine.notify_channels")
        .await
        .unwrap();

    // New writes of every kind are encrypted.
    let file = files::contents(client, "app").await.unwrap().remove(0);
    files::put(client, "app", &file).await.unwrap();
    let listed = files::list(client, "app").await.unwrap();
    assert_eq!(listed[0].bytes as usize, PASSWORD.len(), "the size is the clear text's");
    store::replace_env(client, "app", &[var("DB")]).await.unwrap();
    store::set_env_var(client, "app", &var("URL")).await.unwrap();
    store::set_release_compose(client, "app", compose, &pinned()).await.unwrap();
    client.execute("DELETE FROM engine.release_credentials", &[]).await.unwrap();
    let build = store::enqueue_build_with_token(client, "app", None, Some(TOKEN), None, false)
        .await
        .unwrap()
        .id;
    let shadow =
        store::enqueue_shadow_with_token(client, "app", None, None, Some(TOKEN), 9).await.unwrap();
    assert!(registries::put(client, &login()).await.unwrap());
    assert!(registries::logins(client).await.unwrap()[0].password == PASSWORD);
    offsite::put(client, &bucket()).await.unwrap();
    assert!(offsite::target(client).await.unwrap().unwrap().secret_key == PASSWORD);
    assert!(offsite::shown(client).await.unwrap().unwrap().secret_key.is_empty());
    // For `engine-migrate decrypt-backup`, which needs no database.
    let mut sealed = Vec::new();
    Sealer::new(DUMP).unwrap().read_to_end(&mut sealed).unwrap();
    std::fs::write(sealed_file(), sealed).unwrap();
    // A deleted login leaves its host, and `convert` passes over it.
    let old = registries::Login { host: "old.example.com".into(), ..login() };
    assert!(registries::put(client, &old).await.unwrap());
    assert!(registries::delete(client, &old.host).await.unwrap());
    assert!(!registries::delete(client, &old.host).await.unwrap());
    assert!(registries::known(client, &old.host).await.unwrap());
    assert!(!registries::known(client, "other.example.com").await.unwrap());
    assert_eq!(registries::list(client).await.unwrap().len(), 1);
    assert_eq!(registries::logins(client).await.unwrap().len(), 1);
    secret::convert(client, true).await.unwrap();
    let text = stored(client).await;
    assert!(!text.contains(PASSWORD) && !text.contains(TOKEN));
    all_readable(client, compose, build).await;
    let token = store::git_token(client, shadow.unwrap().id).await.unwrap();
    assert_eq!(token.as_deref(), Some(TOKEN));
    git_access(client).await;
    deleted(client).await;
}

/// The values of a deleted workload are sealed in the trash, take part in the conversion and open
/// again under the same id.
async fn deleted(client: &mut Client) {
    let entry = trash::list(client).await.unwrap().remove(0);
    trash::restore(client, entry.id, &[], &entry.spec).await.unwrap().unwrap();
    git::create_key(client, "old").await.unwrap();
    git::set_token(client, "old", HOST, TOKEN).await.unwrap();
    push::set_secret(client, "old", PASSWORD).await.unwrap();
    assert!(previews::put_variable(client, "old", &var("DB")).await.unwrap());
    let id = trash::delete_workload(client, "old", "test").await.unwrap().unwrap();
    for encrypt in [false, true] {
        secret::convert(client, encrypt).await.unwrap();
        assert_eq!(stored(client).await.contains(PASSWORD), !encrypt);
    }
    trash::restore(client, id, &[], &entry.spec).await.unwrap().unwrap();
    let pairs = store::env_pairs(client, "old").await.unwrap();
    assert_eq!(pairs, [("DB".into(), PASSWORD.to_owned())]);
    assert_eq!(files::contents(client, "old").await.unwrap()[0].content, PASSWORD);
    previews::copy_variables(client, "old", "b").await.unwrap();
    assert!(store::env_pairs(client, "b").await.unwrap().contains(&("DB".into(), PASSWORD.into())));
    client.batch_execute("DELETE FROM engine.workload_env WHERE workload_id = 'b'").await.unwrap();
    let token = git::credential(client, "old", Kind::Token, HOST).await.unwrap();
    assert!(matches!(token, Some(Credential::Token(token)) if token == TOKEN));
    assert_eq!(push::active_secret(client, "old").await.unwrap().as_deref(), Some(PASSWORD));
    trash::delete_workload(client, "old", "test").await.unwrap().unwrap();
}

/// Third pass, in a process with a key that is not the one of the rows.
async fn with_another_key(client: &mut Client) {
    let error = store::env_pairs(client, "app").await.unwrap_err().to_string();
    assert!(error.contains("another key") && !error.contains(PASSWORD), "{error}");
    assert!(secret::convert(client, true).await.is_err());
    assert!(offsite::target(client).await.is_err() && offsite::shown(client).await.is_ok());
    // One bad login does not stop every build.
    assert!(registries::logins(client).await.unwrap().is_empty());
}

#[tokio::test]
async fn secrets_are_encrypted_in_the_database_and_opened_by_the_store() {
    if let Ok(url) = std::env::var(URL) {
        let mut client = contract::connect(&url).await.unwrap();
        if std::env::var(KEY_FILE).unwrap().ends_with("-2") {
            return with_another_key(&mut client).await;
        }
        return with_a_key(&mut client).await;
    }
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let admin = contract::connect(&url).await.unwrap();
    let name = format!("secrets_{}", std::process::id());
    admin.batch_execute(&format!("DROP DATABASE IF EXISTS {name}")).await.unwrap();
    admin.batch_execute(&format!("CREATE DATABASE {name}")).await.unwrap();
    let (base, query) = url.split_once('?').map_or((url.as_str(), ""), |(b, q)| (b, q));
    let (server, _) = base.rsplit_once('/').unwrap();
    let separator = if query.is_empty() { "" } else { "?" };
    let url = format!("{server}/{name}{separator}{query}");
    let mut client = contract::connect(&url).await.unwrap();

    without_a_key(&mut client).await;
    let file = |n: u8| std::env::temp_dir().join(format!("{name}-{n}"));
    for n in [1, 2] {
        std::fs::write(file(n), format!("{n:02x}").repeat(32)).unwrap();
        std::fs::set_permissions(file(n), std::fs::Permissions::from_mode(0o600)).unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(KEY_FILE, file(n))
            .env(URL, &url)
            .status()
            .unwrap();
        assert!(status.success(), "key {n}");
    }
    // The rows are encrypted now; this process has no key.
    let error = store::env_pairs(&client, "app").await.unwrap_err().to_string();
    assert!(error.contains("ENGINE_SECRET_KEY_FILE is not set"), "{error}");

    let step = |argument: &str, key: Option<u8>| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_engine-migrate"));
        command.arg(argument).env("ENGINE_DATABASE_URL", &url).env_remove(KEY_FILE);
        if let Some(n) = key {
            command.env(KEY_FILE, file(n));
        }
        let output = command.output().unwrap();
        let text = [output.stdout, output.stderr].concat();
        (output.status.code(), String::from_utf8(text).unwrap())
    };
    assert_eq!(step("encrypt-secrets", None).0, Some(1));
    assert_eq!(step("decrypt-secrets", Some(2)).0, Some(1));
    assert_eq!(step("no-such-step", Some(1)).0, Some(2));
    assert_eq!(step("decrypt-secrets", Some(1)), (Some(0), "decrypted 18 value(s)\n".into()));
    assert_eq!(step("encrypt-secrets", Some(1)), (Some(0), "encrypted 18 value(s)\n".into()));

    let (sealed, opened) = (file(1).with_extension("enc"), file(1).with_extension("dump"));
    let decrypt = |key: Option<u8>| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_engine-migrate"));
        command.arg("decrypt-backup").args([&sealed, &opened]);
        command.env_remove("ENGINE_DATABASE_URL").env_remove(KEY_FILE);
        if let Some(n) = key {
            command.env(KEY_FILE, file(n));
        }
        command.status().unwrap().code()
    };
    assert_eq!((decrypt(None), decrypt(Some(2))), (Some(1), Some(1)));
    assert!(!opened.exists(), "nothing half written stays");
    assert_eq!(decrypt(Some(1)), Some(0));
    assert_eq!(std::fs::read(&opened).unwrap(), DUMP);
    assert_eq!(decrypt(Some(1)), Some(1), "an existing file is never overwritten");
    assert_eq!(std::fs::read(&opened).unwrap(), DUMP);

    // Killed in the middle, it leaves nothing under the final name.
    std::fs::remove_file(&opened).unwrap();
    let pipe = file(1).with_extension("pipe");
    assert!(Command::new("mkfifo").arg(&pipe).status().unwrap().success());
    let mut child = Command::new(env!("CARGO_BIN_EXE_engine-migrate"))
        .arg("decrypt-backup")
        .args([&pipe, &opened])
        .env(KEY_FILE, file(1))
        .spawn()
        .unwrap();
    let partial = file(1).with_extension("dump.partial");
    let writer = std::fs::OpenOptions::new().write(true).open(&pipe).unwrap();
    for _ in 0..200 {
        if partial.exists() || opened.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    drop(writer);
    assert!(!opened.exists());
    assert_eq!(std::fs::metadata(&partial).unwrap().permissions().mode() & 0o777, 0o600);

    for path in [file(1), file(2), sealed, pipe, partial] {
        std::fs::remove_file(path).unwrap();
    }
    drop(client);
    admin.batch_execute(&format!("DROP DATABASE {name} WITH (FORCE)")).await.unwrap();
}
