// SPDX-License-Identifier: FSL-1.1-ALv2
//! "Yedek hedefi" and the copies of backups in the admin UI, against a real Postgres and an S3
//! server in this process: who may do what, what is refused, what a failed copy is reported as.
//! The encryption key is read once per process, so the test runs itself again with a key file.

#[path = "../../controller/tests/fake_s3/mod.rs"]
mod fake_s3;

use fake_s3::{ACCESS_KEY, BUCKET, FakeS3, secret_key};
use reqwest::{Client, redirect::Policy};
use std::os::unix::fs::PermissionsExt;

const TOKEN: &str = "offsite-api-key-0123456789";
const KEY_FILE: &str = "ENGINE_SECRET_KEY_FILE";
const TEST: &str = "the_backup_target_is_set_tested_and_watched_in_the_ui";
const PAGE: &str = "/settings/backup-target";

struct Site {
    http: Client,
    ui: String,
    cookie: String,
    csrf: String,
}

impl Site {
    async fn start(url: &str, token: &str, private: bool, dir: &std::path::Path) -> Self {
        let state = api::AppState::new(url, TOKEN, true).unwrap().with_node_capacity(None, None);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let authority = listener.local_addr().unwrap().to_string();
        let tools = api::admin::DatabaseTools {
            backup_dir: Some(dir.to_owned()),
            upload_max_bytes: 1000,
            min_free_bytes: 0,
            vpn: None,
            offsite_allow_private: private,
        };
        let settings = api::admin::settings(&authority, None).unwrap().with_database_tools(tools);
        let router = api::admin::router(state, &settings);
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let http = Client::builder().redirect(Policy::none()).build().unwrap();
        let mut site = Self {
            http,
            ui: format!("http://{authority}"),
            cookie: String::new(),
            csrf: String::new(),
        };
        let response = site.send("/login", &[("token", token)]).await;
        let header = response.headers()["set-cookie"].to_str().unwrap();
        site.cookie = header.split(';').next().unwrap().to_owned();
        let page = site.page("/status").await;
        let csrf = page.split("name=\"csrf\" value=\"").nth(1).unwrap();
        site.csrf = csrf.split('"').next().unwrap().to_owned();
        site
    }

    async fn send(&self, path: &str, fields: &[(&str, &str)]) -> reqwest::Response {
        let one = |b: u8| match b {
            b'0'..=b'9' | b'a'..=b'z' => char::from(b).to_string(),
            _ => format!("%{b:02X}"),
        };
        let encode = |text: &str| text.bytes().map(one).collect::<String>();
        let pairs: Vec<_> = fields.iter().map(|(k, v)| format!("{k}={}", encode(v))).collect();
        self.http
            .post(format!("{}{path}", self.ui))
            .header("Cookie", &self.cookie)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(pairs.join("&"))
            .send()
            .await
            .unwrap()
    }

    /// The status, and where it leads or what it says.
    async fn post(&self, path: &str, fields: &[(&str, &str)]) -> (u16, String) {
        let fields = [&[("csrf", self.csrf.as_str())], fields].concat();
        let response = self.send(path, &fields).await;
        let status = response.status().as_u16();
        match response.headers().get("location") {
            Some(to) => (status, to.to_str().unwrap().to_owned()),
            None => (status, response.text().await.unwrap()),
        }
    }

    async fn page(&self, path: &str) -> String {
        let request = self.http.get(format!("{}{path}", self.ui)).header("Cookie", &self.cookie);
        request.send().await.unwrap().text().await.unwrap()
    }
}

#[tokio::test]
async fn the_backup_target_is_set_tested_and_watched_in_the_ui() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let admin = contract::connect(&url).await.unwrap();
    let name = format!("offsite_ui_{}", std::process::id());
    admin.batch_execute(&format!("CREATE DATABASE {name}")).await.unwrap();
    let url = format!("{}/{name}", url.rsplit_once('/').unwrap().0);
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    let dir = tempfile::tempdir().unwrap();
    let secret = secret_key();
    let fields = |endpoint: &'static str| {
        [
            ("endpoint", endpoint),
            ("region", "auto"),
            ("bucket", BUCKET),
            ("prefix", "/panel/"),
            ("access_key", ACCESS_KEY),
            ("keep_days", "0"),
        ]
    };

    if std::env::var(KEY_FILE).is_err() {
        // Without the key: a page that says why, and no way around it.
        let site = Site::start(&url, TOKEN, true, dir.path()).await;
        let page = site.page(PAGE).await;
        assert!(page.contains("ENGINE_SECRET_KEY_FILE") && !page.contains("name=\"endpoint\""));
        let all = [&fields("https://s3.example.com")[..], &[("secret_key", &secret)]].concat();
        let (status, text) = site.post(PAGE, &all).await;
        assert!(status == 409 && text.contains("ENGINE_SECRET_KEY_FILE"), "{status} {text}");
        assert!(contract::offsite::shown(&db).await.unwrap().is_none());
        let key = dir.path().join("key");
        std::fs::write(&key, "03".repeat(32)).unwrap();
        std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", TEST, "--nocapture"])
            .env(KEY_FILE, &key)
            .status()
            .unwrap();
        return assert!(status.success());
    }

    // Plain http and an unfinished form are refused; a private address when it is tried.
    let strict = Site::start(&url, TOKEN, false, dir.path()).await;
    let with = |endpoint, secret| [&fields(endpoint)[..], &[("secret_key", secret)]].concat();
    let (status, text) = strict.post(PAGE, &with("http://s3.example.com", &secret)).await;
    assert!(status == 400 && text.contains("https://") && !text.contains(&secret), "{text}");
    let (status, text) = strict.post(PAGE, &with("https://s3.example.com", "")).await;
    assert!(status == 400 && text.contains("Gizli anahtar"), "{text}");
    assert_eq!(strict.post(&format!("{PAGE}/test"), &[]).await.0, 409, "nothing saved");
    assert_eq!(strict.post(PAGE, &with("https://127.0.0.1", &secret)).await.0, 303);
    let (status, text) = strict.post(&format!("{PAGE}/test"), &[]).await;
    assert!(status == 409 && text.contains("iç ağa"), "{text}");

    let s3 = FakeS3::start().await;
    let endpoint: &'static str = s3.endpoint.clone().leak();
    let site = Site::start(&url, TOKEN, true, dir.path()).await;
    let (status, to) = site.post(PAGE, &with(endpoint, &secret)).await;
    assert_eq!((status, to.as_str()), (303, "/settings/backup-target?done=target_saved"));
    let (status, to) = site.post(&format!("{PAGE}/test"), &[]).await;
    assert_eq!((status, to.as_str()), (303, "/settings/backup-target?done=target_works"));
    assert!(s3.names().is_empty(), "the test object is gone");
    let seen = s3.state.lock().unwrap().seen.clone();
    assert!(seen.len() == 3 && seen[0].starts_with("PUT /copies/panel/engine-test-"), "{seen:?}");
    let page = site.page(PAGE).await;
    assert!(!page.contains(&secret) && page.contains("value=\"panel\""));
    assert!(page.contains("sunucunun dışında da sakla"));

    // Each mistake is named. A blank secret keeps the stored one.
    let test = format!("{PAGE}/test");
    for (field, value, words) in [
        ("access_key", "nobody", "Erişim anahtarı kimliği yanlış"),
        ("bucket", "missing", "böyle bir kova"),
        ("secret_key", "wrong", "Gizli anahtar yanlış"),
    ] {
        let mut wrong = with(endpoint, if field == "bucket" { "" } else { &secret });
        wrong.iter_mut().find(|pair| pair.0 == field).unwrap().1 = value;
        assert_eq!(site.post(PAGE, &wrong).await.0, 303);
        let (status, text) = site.post(&test, &[]).await;
        assert!(status == 409 && text.contains(words), "{field}: {text}");
    }
    site.post(PAGE, &with(endpoint, &secret)).await;
    s3.fail("DELETE", 403, "AccessDenied", 1);
    let (_, text) = site.post(&test, &[]).await;
    assert!(text.contains("silme çalışmıyor") && text.contains("izni yok"), "{text}");
    s3.fail("PUT", 403, "RequestTimeTooSkewed", 1);
    assert!(site.post(&test, &[]).await.1.contains("saati yanlış"));

    // Backups that are here, only there, and nowhere.
    db.batch_execute(
        "INSERT INTO engine.workloads (id, port, image, spec)
         VALUES ('db', 5432, 'postgres:18',
                 '{\"database\": {\"engine\": \"postgres\", \"version\": \"18\"}}');
         INSERT INTO engine.database_backups
             (id, workload_id, workload_uid, spec, trigger, status, bytes, sha256, items,
              finished_at, removed_at)
         SELECT n, id, uid, spec, 'manual', 'succeeded', 4, repeat('0', 64), 1, now(),
                CASE WHEN n > 1 THEN now() END
         FROM engine.workloads, generate_series(1, 3) n;",
    )
    .await
    .unwrap();
    let place = format!("{endpoint}/{BUCKET}");
    db.execute(
        "INSERT INTO engine.backup_copies (backup_id, status, place, object, bytes, copied_at)
         VALUES (2, 'copied', $1, 'x', 99, now())",
        &[&place],
    )
    .await
    .unwrap();
    let page = site.page("/workloads/db?tab=backups").await;
    assert!(page.contains("Yalnız uzakta") && page.contains("/backups/1/copy"));
    assert!(!page.contains("/backups/3/restore") && page.contains("/backups/2/restore"));
    let copied = site.post("/workloads/db/backups/1/copy", &[]).await;
    assert!(copied.0 == 303 && copied.1.contains("done=backup_copying"), "{copied:?}");
    assert_eq!(site.post("/workloads/db/backups/3/copy", &[]).await.0, 409, "no file");
    let fetched = site.post("/workloads/db/backups/2/download", &[]).await;
    assert!(fetched.0 == 303 && fetched.1.contains("done=backup_fetching"), "{fetched:?}");
    assert!(site.page("/workloads/db?tab=backups").await.contains("Kovadan getiriliyor"));
    assert_eq!(site.post("/workloads/db/backups/3/download", &[]).await.0, 404);
    let sure = [("confirm", "db"), ("remote", "yes")];
    assert_eq!(site.post("/workloads/db/backups/2/delete", &sure[1..]).await.0, 400);
    assert_eq!(site.post("/workloads/db/backups/2/delete", &sure[..1]).await.0, 409);
    let gone = site.post("/workloads/db/backups/2/delete", &sure).await;
    assert!(gone.0 == 303 && gone.1.contains("done=backup_copy_deleted"), "{gone:?}");

    // One failed copy is one message for the server; when it works again there is one "düzeldi".
    let channel = contract::notify::Secrets {
        kind: "webhook".into(),
        target: "https://hooks.example.com/x".into(),
        extra: "0".repeat(20),
    };
    let events = ["backup_copy".to_owned()];
    contract::notify::create(&db, "ops", &channel, &events).await.unwrap().unwrap();
    db.batch_execute(
        "UPDATE engine.backup_copies SET status = 'waiting', attempts = 3, failed_at = now(),
             error = 'Gizli anahtar yanlış.' WHERE backup_id = 1;
         UPDATE engine.backup_copies SET status = 'deleted' WHERE backup_id = 2;
         DELETE FROM engine.database_backups WHERE id = 2",
    )
    .await
    .unwrap();
    let state = api::AppState::new(&url, TOKEN, true).unwrap();
    let config = api::notify::Config::default();
    let sent = async || -> Option<String> {
        api::notify::scan(&state, &config).await.unwrap();
        api::notify::scan(&state, &config).await.unwrap();
        let sql = "SELECT string_agg(event || '/' || status, ' ' ORDER BY id)
                   FROM engine.notifications";
        db.query_one(sql, &[]).await.unwrap().get(0)
    };
    assert_eq!(sent().await.as_deref(), Some("backup_copy/queued"));
    let now = site.page("/suan").await;
    assert!(now.contains("uzağa kopyalanamadı") && now.contains(PAGE));
    assert!(site.page(PAGE).await.contains("Gizli anahtar yanlış."));
    let due = contract::notify::due(&db, 9).await.unwrap().remove(0);
    contract::notify::delivered(&db, &due, None).await.unwrap();
    let sql = "UPDATE engine.backup_copies SET status = 'copied', place = $1, object = 'x',
                   copied_at = now(), attempts = 0 WHERE backup_id = 1";
    db.execute(sql, &[&place]).await.unwrap();
    let all = sent().await.unwrap();
    assert_eq!(all, "backup_copy/sent recovered:backup_copy/queued");
    assert!(!site.page("/suan").await.contains("uzağa kopyalanamadı"));

    let removed = site.post(&format!("{PAGE}/delete"), &[]).await;
    assert!(removed.1.ends_with("done=target_removed"));
    let sql = "SELECT count(*) FROM engine.audit_log WHERE path LIKE '/settings/backup-target%'";
    assert!(db.query_one(sql, &[]).await.unwrap().get::<_, i64>(0) >= 10);

    // Not for a token that cannot administer.
    site.post(PAGE, &with(endpoint, &secret)).await;
    let digest = "encode(sha256(convert_to('weak-token-0123456789', 'UTF8')), 'hex')";
    let sql = format!(
        "INSERT INTO engine.api_tokens (name, token_hash, scopes, created_by)
         VALUES ('weak', {digest}, ARRAY['read', 'write', 'deploy'], 'test')"
    );
    db.batch_execute(&sql).await.unwrap();
    let weak = Site::start(&url, "weak-token-0123456789", true, dir.path()).await;
    let page = weak.page(PAGE).await;
    assert!(page.contains("admin yetkisi") && !page.contains(BUCKET));
    for path in [PAGE.to_owned(), test, format!("{PAGE}/delete")] {
        assert_eq!(weak.post(&path, &with(endpoint, &secret)).await.0, 403, "{path}");
    }
    assert_eq!(weak.post("/workloads/db/backups/1/copy", &[]).await.0, 403);
    assert!(contract::offsite::shown(&db).await.unwrap().is_some());
}
