// SPDX-License-Identifier: FSL-1.1-ALv2
//! The engine's copy of Coolify against a real Postgres and a fake Coolify: an interrupted copy
//! carries on, a second one adds nothing and asks little, secrets are not stored, what Coolify
//! deletes stays, and the pages render from the copy with Coolify and the platform down.

use axum::extract::{Request, State};
use axum::response::{IntoResponse, Response};
use axum::{Json, Router};
use reqwest::{Client, StatusCode, redirect::Policy};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const TOKEN: &str = "copy-test-api-token-0123456789";
const LOOKUP: &str = "lookup-token-0123456789";
const A: &str = "aaaaaaaaaaaaaaaaaaaa1111";
const B: &str = "bbbbbbbbbbbbbbbbbbbb2222";
const DB: &str = "dddddddddddddddddddd3333";
const DOWN: &str = "http://127.0.0.1:1";
const SECRETS: [&str; 9] = [
    "ENV-VALUE-1",
    "WEBHOOK-1",
    "PRIVATE-KEY-1",
    "DB-PASS-1",
    "BACKUP-MSG-1",
    "HIDDEN-LOG-1",
    "BUILD-ARG-1",
    "pw-in-log",
    "pw-in-repo",
];

struct Fake {
    /// Deployments of application A, oldest first.
    history: Vec<u32>,
    with_b: bool,
    /// Whether the token may read logs.
    logs: bool,
    /// Answers 500 after this many more history requests.
    dies_after: Option<u32>,
    seen: Vec<String>,
}

type Shared = Arc<Mutex<Fake>>;

fn deployment(fake: &Fake, n: u32) -> Value {
    let mut one = json!({
        "id": n, "deployment_uuid": format!("dep{n:03}"), "status": "finished",
        "commit": format!("c0ffee{n:03}"), "commit_message": format!("change {n} <b>\nbody"),
        "is_webhook": true, "is_api": false, "pull_request_id": 0,
        "created_at": format!("2026-12-01T10:{n:02}:00.000000Z"),
        "finished_at": format!("2026-12-01T10:{n:02}:30.000000Z"),
        "configuration_snapshot": "ENV-VALUE-1"
    });
    if fake.logs {
        one["logs"] = json!([
            {"output": "HIDDEN-LOG-1", "hidden": true, "command": "docker build"},
            {"output": format!("building {n} <i>\nAPI_KEY=BUILD-ARG-1\nfrom https://u:pw-in-log@h/x"), "hidden": false}
        ])
        .to_string()
        .into();
    }
    one
}

async fn coolify(State(fake): State<Shared>, request: Request) -> Response {
    let mut fake = fake.lock().unwrap();
    assert_eq!(request.method(), "GET");
    let uri = request.uri();
    fake.seen.push(uri.path().to_owned());
    if fake.dies_after == Some(0) {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    let app = |uuid: &str, name: &str| {
        json!({"uuid": uuid, "name": name, "environment_id": 1, "git_branch": "main",
               "status": "running", "fqdn": format!("https://{name}.example.com"),
               "git_repository": "https://bot:pw-in-repo@github.com/a/b.git",
               "manual_webhook_secret_github": "WEBHOOK-1", "private_key": "PRIVATE-KEY-1"})
    };
    let path = uri.path().strip_prefix("/api/v1").unwrap();
    Json(match path {
        "/projects" => json!([{"uuid": "pppppppppppppppppppp4444", "name": "Shop"}]),
        "/projects/pppppppppppppppppppp4444" => json!({"environments": [{"id": 1, "name": "production"}]}),
        "/applications" if fake.with_b => json!([app(A, "shop"), app(B, "blog")]),
        "/applications" => json!([app(A, "shop")]),
        "/databases" => json!([{"uuid": DB, "name": "main-db", "type": "standalone-postgresql",
            "environment_id": 1, "postgres_password": "DB-PASS-1",
            "internal_db_url": "postgres://u:DB-PASS-1@db/x"}]),
        "/services" | "/servers" | "/deployments" => json!([]),
        p if p.ends_with("/backups") => json!([{"uuid": "sch1", "enabled": true,
            "frequency": "0 3 * * *", "executions": [{"uuid": "run1", "status": "success",
                "size": 2048, "created_at": "2026-12-01T03:00:00.000000Z", "message": "BACKUP-MSG-1"}]}]),
        p if p.ends_with("/envs") => json!([{"key": "SHOP_KEY", "value": "ENV-VALUE-1",
            "real_value": "ENV-VALUE-1", "is_runtime": true}]),
        p if p.starts_with("/deployments/applications/") => {
            let query = uri.query().unwrap();
            let number = |key: &str| {
                let pair = query.split('&').find_map(|p| p.strip_prefix(key));
                pair.unwrap().parse::<usize>().unwrap()
            };
            let all = if p.ends_with(A) { fake.history.clone() } else { vec![90] };
            let page = all.iter().rev().skip(number("skip=")).take(number("take="));
            let list: Vec<Value> = page.map(|n| deployment(&fake, *n)).collect();
            fake.dies_after = fake.dies_after.map(|left| left - 1);
            json!({"count": all.len(), "deployments": list})
        }
        _ => json!({"settings": {"is_auto_deploy_enabled": true}}),
    })
    .into_response()
}

/// The platform's `/traffic`; it knows no owners.
async fn platform(request: Request) -> Json<Value> {
    if !request.uri().path().ends_with("/traffic") {
        return Json(json!({"owners": {}}));
    }
    Json(json!({"traffic": {A: {"requests": 321, "countries": [{"code": "TR", "requests": 300}]}},
                "totals": {"requests": 321, "unique_ips": 7, "countries": [{"code": "TR", "requests": 300}]}}))
}

async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    base
}

struct Ui {
    base: String,
    cookie: String,
    csrf: String,
    http: Client,
}

impl Ui {
    async fn start(url: &str, token: &str, coolify: Option<&str>, platform: &str) -> Ui {
        Ui::start_with(url, token, coolify, platform, None).await
    }

    async fn start_with(
        url: &str,
        token: &str,
        coolify: Option<&str>,
        platform: &str,
        app_logs: Option<&str>,
    ) -> Ui {
        let state = api::AppState::new(url, TOKEN, true).unwrap().with_node_capacity(None, None);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let authority = listener.local_addr().unwrap().to_string();
        let mut settings = api::admin::settings(&authority, None)
            .unwrap()
            .with_owner_lookup(&format!("{platform}/internal/engine/owners"), LOOKUP)
            .unwrap();
        if let Some(coolify) = coolify {
            settings = settings
                .with_coolify(&format!("{coolify}/api/v1"), "coolify-read-token-0123")
                .unwrap();
        }
        if let Some(socket) = app_logs {
            settings = settings.with_app_logs(socket);
        }
        let router = api::admin::router(state, &settings);
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let http = Client::builder().redirect(Policy::none()).build().unwrap();
        let base = format!("http://{authority}");
        let login = http
            .post(format!("{base}/login"))
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(format!("token={token}"))
            .send()
            .await
            .unwrap();
        assert_eq!(login.status(), StatusCode::SEE_OTHER);
        let cookie = login.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap();
        let mut ui = Ui { base, cookie: cookie.to_owned(), csrf: String::new(), http };
        let status = ui.get("/status").await;
        let at = status.find("name=\"csrf\" value=\"").unwrap() + 19;
        ui.csrf = status[at..at + 64].to_owned();
        ui
    }

    async fn get(&self, path: &str) -> String {
        let request = self.http.get(format!("{}{path}", self.base)).header("Cookie", &self.cookie);
        request.send().await.unwrap().text().await.unwrap()
    }

    async fn until(&self, path: &str, shown: &str) -> String {
        let mut page = String::new();
        for _ in 0..300 {
            page = self.get(path).await;
            if page.contains(shown) {
                return page;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("{path} never showed {shown:?}: {page}");
    }

    async fn press(&self) -> StatusCode {
        let request = self.http.post(format!("{}/coolify/copy", self.base));
        let request = request
            .header("Cookie", &self.cookie)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(format!("csrf={}", self.csrf));
        request.send().await.unwrap().status()
    }

    /// Presses the button and waits for the end of the run; answers the panel's page.
    async fn copy(&self) -> String {
        assert_eq!(self.press().await, StatusCode::SEE_OTHER);
        self.until("/coolify", "Şimdi kopyala").await
    }
}

async fn make_token(url: &str, name: &str, scope: &str) -> String {
    let state = api::AppState::new(url, TOKEN, true).unwrap().with_node_capacity(None, None);
    let public = serve(api::router(state)).await;
    let body = json!({"name": name, "scopes": [scope]});
    let request = Client::new().post(format!("{public}/v1/tokens")).bearer_auth(TOKEN).json(&body);
    let made: Value = request.send().await.unwrap().json().await.unwrap();
    made["token"].as_str().unwrap().to_owned()
}

/// The log reader: remembers what it was asked and answers one line that needs escaping.
fn log_reader(dir: &std::path::Path) -> (String, Arc<Mutex<Vec<String>>>) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let path = dir.join("app-logs.sock");
    let listener = tokio::net::UnixListener::bind(&path).unwrap();
    let asked: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen = asked.clone();
    tokio::spawn(async move {
        loop {
            let mut stream = BufReader::new(listener.accept().await.unwrap().0);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            seen.lock().unwrap().push(line);
            let answer = json!({"days": [{"day": "2026-12-02", "containers": [{"name": "web-1"}]}],
                "day": "2026-12-02", "lines": [{"container": "web-1",
                "time": "2026-12-02T10:00:00.5Z", "stream": "stdout",
                "text": "up <b> SHOP_KEY: s3cretvalue"}]});
            stream.write_all(answer.to_string().as_bytes()).await.unwrap();
        }
    });
    (path.to_str().unwrap().to_owned(), asked)
}

/// "Çalışma kaydı" of a Coolify resource and of an engine workload without Docker.
async fn run_logs(url: &str, admin: &str, reader: &str) {
    let dir = tempfile::tempdir().unwrap();
    let (socket, asked) = log_reader(dir.path());
    let ui = Ui::start_with(url, admin, None, DOWN, Some(&socket)).await;
    let path = format!("/workloads/coolify/{A}?tab=logs");
    let page = ui.get(&path).await;
    assert!(page.contains("up &lt;b&gt; SHOP_KEY: ***") && !page.contains("s3cretvalue"), "{page}");
    assert!(page.contains("Çalışma kaydı") && page.contains("?tab=deployments"));
    assert!(asked.lock().unwrap().last().unwrap().contains(A));

    // Without the admin scope: no tab, no page, the reader is not asked.
    let before = asked.lock().unwrap().len();
    let read = Ui::start_with(url, reader, None, DOWN, Some(&socket)).await;
    assert!(!read.get(&path).await.contains("s3cret"));
    assert!(!read.get(&format!("/workloads/coolify/{A}")).await.contains("?tab=logs"));
    // Nor for a uuid nobody knows.
    ui.get("/workloads/coolify/zzzzzzzzzzzzzzzzzzzz9999?tab=logs").await;
    assert_eq!(asked.lock().unwrap().len(), before);

    // An engine workload. Compose, so that it takes this path with and without a Docker beside
    // the test.
    let id = "dv-0123456789ab";
    let state = api::AppState::new(url, TOKEN, true).unwrap().with_node_capacity(None, None);
    let public = serve(api::router(state)).await;
    let body = json!({"id": id, "replicas": 0,
        "source": {"kind": "git", "url": "https://github.com/traefik/whoami"},
        "spec": {"strategy": "compose", "compose": {}}});
    let request = Client::new().post(format!("{public}/v1/workloads")).bearer_auth(TOKEN);
    let made = request.json(&body).send().await.unwrap().status();
    assert!(made.is_success() || made == StatusCode::CONFLICT, "{made}");
    let path = format!("/workloads/{id}/logs");
    let page = ui.get(&path).await;
    assert!(page.contains("up &lt;b&gt;") && page.contains("?tab=deployments"), "{page}");
    assert!(!read.get(&path).await.contains("up &lt;b&gt;"));
    let off = Ui::start(url, admin, None, DOWN).await;
    assert!(off.get(&path).await.contains("ENGINE_APP_LOGS_SOCKET"));
}

const CLEAR: &str = "DELETE FROM engine.admin_copy; DELETE FROM engine.coolify_inventory;";

#[tokio::test]
async fn the_copy_resumes_repeats_cheaply_keeps_no_secret_and_draws_the_pages_alone() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    db.batch_execute(CLEAR).await.unwrap();
    let nonce =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let admin = make_token(&url, &format!("ca{nonce:x}"), "admin").await;
    let reader = make_token(&url, &format!("cr{nonce:x}"), "read").await;
    let fake: Shared = Arc::new(Mutex::new(Fake {
        history: (1..=23).collect(),
        with_b: true,
        logs: false,
        dies_after: Some(1),
        seen: Vec::new(),
    }));
    let upstream = serve(Router::new().fallback(coolify).with_state(fake.clone())).await;
    let counts = serve(Router::new().fallback(platform)).await;
    let ui = Ui::start(&url, &admin, Some(&upstream), &counts).await;
    ui.until("/coolify", "shop.example.com").await;
    let rows = |kind: &'static str| {
        let sql =
            "SELECT count(*), count(gone_at), count(log) FROM engine.admin_copy WHERE kind = $1";
        let db = &db;
        async move {
            let row = db.query_one(sql, &[&kind]).await.unwrap();
            (row.get::<_, i64>(0), row.get::<_, i64>(1), row.get::<_, i64>(2))
        }
    };

    // Only a session that may write starts it.
    let read = Ui::start(&url, &reader, Some(&upstream), &counts).await;
    assert_eq!(read.press().await, StatusCode::FORBIDDEN);
    assert!(!read.get("/coolify").await.contains("Şimdi kopyala"));

    // Coolify dies after the first page of the history; the next run fetches the rest.
    let page = ui.copy().await;
    assert!(page.contains("4 hata") && page.contains("10 yayın"), "{page}");
    assert_eq!(rows("deployment").await, (10, 0, 0));
    fake.lock().unwrap().dies_after = None;
    let page = ui.copy().await;
    assert!(page.contains("0 hata") && page.contains("Bitti"), "{page}");
    assert_eq!(rows("deployment").await, (24, 0, 0), "23 of the shop, 1 of the blog");
    assert_eq!(rows("application").await.0, 2);
    assert_eq!((rows("backup_run").await.0, rows("environment").await.0), (1, 1));

    // Once more: nothing new, and one request per application.
    fake.lock().unwrap().seen.clear();
    let page = ui.copy().await;
    assert!(page.contains("2 istek, 0 yeni, 0 değişen, 0 silinmiş, 0 hata"), "{page}");
    let seen = fake.lock().unwrap().seen.clone();
    let history = seen.iter().filter(|p| p.contains("/deployments/applications/")).count();
    assert_eq!(history, 2);
    assert!(!seen.iter().any(|p| p.ends_with("/envs") || p.ends_with("/backups")), "{seen:?}");
    assert_eq!(rows("deployment").await.0, 24);

    // A token that may read logs fills them in; Coolify drops its oldest deployment and the blog.
    {
        let mut fake = fake.lock().unwrap();
        fake.logs = true;
        fake.history.remove(0);
        fake.with_b = false;
    }
    tokio::time::sleep(Duration::from_secs(6)).await;
    ui.get("/coolify?refresh=1").await;
    for _ in 0..50 {
        if !ui.get("/coolify").await.contains("blog.example.com") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    ui.copy().await;
    assert_eq!(rows("deployment").await, (24, 1, 22), "kept, one marked as gone");
    assert_eq!(rows("application").await, (2, 1, 0));

    // Nothing secret is stored, in the copy or in the inventory.
    let dump: String = db
        .query_one(
            "SELECT (SELECT string_agg(c::text, ' ') FROM engine.admin_copy c)
                 || (SELECT data::text FROM engine.coolify_inventory)",
            &[],
        )
        .await
        .unwrap()
        .get(0);
    for secret in SECRETS {
        assert!(!dump.contains(secret), "{secret} was stored");
    }
    assert!(dump.contains("SHOP_KEY") && dump.contains("building 5"));
    let sizes = db
        .query("SELECT kind, max(pg_column_size(c.*)) FROM engine.admin_copy c GROUP BY kind", &[])
        .await
        .unwrap();
    for row in sizes {
        println!("{}: {} bytes", row.get::<_, String>(0), row.get::<_, i32>(1));
    }

    // The three traffic windows were asked for by the run; make them old.
    for _ in 0..50 {
        if rows("traffic").await.0 == 3 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let age = "UPDATE engine.admin_copy SET data = jsonb_set(data, '{taken}', '1796126400')
               WHERE kind = 'traffic'";
    assert_eq!(db.execute(age, &[]).await.unwrap(), 3);

    // After a restart with both upstreams down, and with Coolify's settings removed.
    for coolify in [Some(DOWN), None] {
        let ui = Ui::start(&url, &admin, coolify, DOWN).await;
        let path = |tab: &str| format!("/workloads/coolify/{A}?tab={tab}");
        let page = ui.get(&path("deployments")).await;
        assert!(page.contains("change 23 &lt;b&gt;") && page.contains("Toplam 23 yayın"), "{page}");
        assert!(page.contains("motordaki kopya gösteriliyor (son kopya"), "{page}");
        let last = ui.get(&format!("{}&skip=20", path("deployments"))).await;
        assert!(last.contains("change 1 ") && last.contains("Coolify'dan silinmiş"), "{last}");
        let git = ui.get(&path("git")).await;
        assert!(git.contains("c0ffee0") && git.contains("<dt>Otomatik yayın</dt><dd>Açık</dd>"));
        assert!(ui.get(&path("environment")).await.contains("SHOP_KEY"));
        let backups = ui.get(&format!("/workloads/coolify/{DB}?tab=backups")).await;
        assert!(backups.contains("Alındı") && backups.contains("0 3 * * *"), "{backups}");
        assert!(ui.get("/projects/pppppppppppppppppppp4444").await.contains("shop.example.com"));
        let blog = ui.get(&format!("/workloads/coolify/{B}?tab=deployments")).await;
        assert!(blog.contains("artık yok") && blog.contains("change 90"), "{blog}");

        // The build log: scrubbed, escaped, for an admin session only.
        let log = format!("/workloads/coolify/{A}/deployments/dep005");
        assert!(page.contains(&format!("/workloads/coolify/{A}/deployments/dep023")));
        let text = ui.get(&log).await;
        assert!(text.contains("building 5 &lt;i&gt;") && text.contains("API_KEY=***"), "{text}");
        let read = Ui::start(&url, &reader, coolify, DOWN).await;
        assert!(!read.get(&log).await.contains("building 5"));
        assert!(!read.get(&path("deployments")).await.contains("Derleme kaydı"));

        let access = ui.until("/access?days=7", "321 istek").await;
        assert!(access.contains("2026-12-01 12:00 UTC tarihli son rapordan"), "{access}");
        assert!(ui.until(&path("traffic"), "321").await.contains("son rapordan"));
        let panel = ui.get("/coolify").await;
        assert_eq!(panel.contains("Şimdi kopyala"), coolify.is_some());
    }

    run_logs(&url, &admin, &reader).await;

    // Logs from Coolify's database: scrubbed the same way, once, and only for what was copied.
    db.batch_execute("UPDATE engine.admin_copy SET log = NULL WHERE id = 'dep005'").await.unwrap();
    let raw = json!([
        {"output": "HIDDEN-LOG-1", "hidden": true},
        {"output": "imported\u{0}\nAPI_KEY=BUILD-ARG-1", "hidden": false}
    ])
    .to_string();
    let line = |id: &str| json!({ "id": id, "logs": raw }).to_string();
    let input = format!("{}\n{}\n{}\n", line("dep005"), line("dep006"), line("unknown"));
    let done = api::admin::import_logs::import(&db, input.as_bytes()).await.unwrap();
    assert_eq!((done.stored, done.skipped), (1, 2));
    let log: String = db
        .query_one("SELECT log FROM engine.admin_copy WHERE id = 'dep005'", &[])
        .await
        .unwrap()
        .get(0);
    assert_eq!(log, "imported\nAPI_KEY=***");

    // The live feed: a running build is there with its log so far, then ends; the pages read the
    // copy only while the feed is alive.
    let history_page = format!("/workloads/coolify/{A}?tab=deployments");
    let now = |status: &str, output: &str| {
        let logs = json!([{ "output": output, "hidden": false }]).to_string();
        json!({ "application": A, "names": ["LIVE_NAME"], "logs": logs, "deployment": {
            "deployment_uuid": "deplive", "status": status, "commit": "abc1234def",
            "commit_message": "canli yayin", "created_at": "2030-01-01T00:00:00.000000Z",
            "finished_at": null, "is_webhook": true, "pull_request_id": 0 } })
        .to_string()
    };
    let running = now("in_progress", "step 1\nLIVE_NAME=hunter-two");
    let input = format!("{running}\n{running}\n{}\n", json!({ "beat": true }));
    let done = api::admin::import_logs::import(&db, input.as_bytes()).await.unwrap();
    assert_eq!((done.stored, done.skipped), (1, 1));
    let page = ui.get(&history_page).await;
    assert!(page.contains("canli yayin") && page.contains("Derleniyor"), "{page}");
    assert!(page.contains("data-busy data-every"), "{page}");
    let log = format!("/workloads/coolify/{A}/deployments/deplive");
    let text = ui.get(&log).await;
    assert!(text.contains("step 1") && text.contains("data-refresh"), "{text}");
    assert!(!text.contains("hunter-two"), "{text}");
    let input = now("finished", "step 1\nstep 2");
    api::admin::import_logs::import(&db, input.as_bytes()).await.unwrap();
    let text = ui.get(&log).await;
    assert!(text.contains("step 2") && !text.contains("data-refresh"), "{text}");
    db.batch_execute(
        "UPDATE engine.admin_copy SET copied_at = now() - interval '5 minutes'
         WHERE kind = 'run' AND id = 'deployments'",
    )
    .await
    .unwrap();
    assert!(!ui.get(&history_page).await.contains("canli yayin"));

    let error = api::admin::import_logs::import(&db, "SECRET-1".as_bytes()).await.unwrap_err();
    assert!(!error.contains("SECRET-1"), "{error}");
    db.batch_execute(CLEAR).await.unwrap();
}
