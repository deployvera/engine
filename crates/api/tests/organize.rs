// SPDX-License-Identifier: FSL-1.1-ALv2
//! Projects, tags, bulk actions and copies through the admin UI against a real Postgres
//! (`ENGINE_TEST_DATABASE_URL`): who may do them, what is left out, and what a copy does not take.
//! The encryption key is read once per process, so copying values runs again in a child with one.

use reqwest::{Client, Response, StatusCode, redirect::Policy};
use serde_json::{Value, json};

const TOKEN: &str = "test-token-0123456789";
const KEY_FILE: &str = "ENGINE_SECRET_KEY_FILE";

fn nonce() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        % 1_000_000_000_000
}

struct Env {
    db: tokio_postgres::Client,
    http: Client,
    api: String,
    ui: String,
}

struct Signed {
    cookie: String,
    csrf: String,
}

async fn setup() -> Option<Env> {
    let url = std::env::var("ENGINE_TEST_DATABASE_URL").ok()?;
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    let state = api::AppState::new(&url, TOKEN, true).unwrap().with_node_capacity(None, None);
    let public = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}", public.local_addr().unwrap());
    let router = api::router(state.clone());
    tokio::spawn(async move { axum::serve(public, router).await.unwrap() });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let authority = listener.local_addr().unwrap().to_string();
    let settings = api::admin::settings(&authority, None).unwrap();
    let router = api::admin::router(state, &settings);
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let http = Client::builder().redirect(Policy::none()).build().unwrap();
    Some(Env { db, http, api, ui: format!("http://{authority}") })
}

impl Env {
    async fn call(&self, method: reqwest::Method, path: &str, body: Value) -> Value {
        let request = self.http.request(method, format!("{}{path}", self.api)).bearer_auth(TOKEN);
        let request = if body.is_null() { request } else { request.json(&body) };
        let response = request.send().await.unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        assert!(status.is_success(), "{path}: {status} {text}");
        serde_json::from_str(&text).unwrap_or(Value::Null)
    }

    async fn make(&self, body: Value) {
        self.call(reqwest::Method::POST, "/v1/workloads", body).await;
    }

    async fn sign_in(&self, token: &str) -> Signed {
        let response = self.send("/login", &format!("token={token}"), None).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let header = response.headers()["set-cookie"].to_str().unwrap();
        let cookie = header.split(';').next().unwrap().to_owned();
        let page = self.get_as(&cookie, "/projects").await.1;
        let marker = "name=\"csrf\" value=\"";
        let from = page.find(marker).unwrap() + marker.len();
        let csrf = page[from..].split('"').next().unwrap().to_owned();
        Signed { cookie, csrf }
    }

    async fn send(&self, path: &str, body: &str, cookie: Option<&str>) -> Response {
        let mut request = self
            .http
            .post(format!("{}{path}", self.ui))
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(body.to_owned());
        if let Some(cookie) = cookie {
            request = request.header("Cookie", cookie);
        }
        request.send().await.unwrap()
    }

    async fn post(&self, who: &Signed, path: &str, body: &str) -> (StatusCode, String) {
        let body = format!("csrf={}&{body}", who.csrf);
        let response = self.send(path, &body, Some(&who.cookie)).await;
        let status = response.status();
        let to = response.headers().get("location").map(|v| v.to_str().unwrap().to_owned());
        (status, to.unwrap_or(response.text().await.unwrap()))
    }

    async fn get_as(&self, cookie: &str, path: &str) -> (StatusCode, String) {
        let request = self.http.get(format!("{}{path}", self.ui)).header("Cookie", cookie);
        let response = request.send().await.unwrap();
        (response.status(), response.text().await.unwrap())
    }

    async fn page(&self, who: &Signed, path: &str) -> String {
        let (status, text) = self.get_as(&who.cookie, path).await;
        assert_eq!(status, StatusCode::OK, "{path}: {text}");
        text
    }

    async fn one<T: tokio_postgres::types::FromSqlOwned>(&self, sql: &str, id: &str) -> T {
        self.db.query_one(sql, &[&id]).await.unwrap().get(0)
    }

    async fn releases(&self, id: &str) -> i64 {
        self.one("SELECT count(*) FROM engine.releases WHERE workload_id = $1", id).await
    }
}

fn image(id: &str) -> Value {
    json!({"id": id, "source": {"kind": "image", "image": "nginx:alpine"}})
}

#[tokio::test]
async fn projects_tags_and_bulk_actions_keep_their_limits() {
    let Some(env) = setup().await else { return };
    let n = nonce();
    let (app, db, customer, bare) =
        (format!("app-{n}"), format!("db-{n}"), format!("dv-{n}"), format!("bare-{n}"));
    env.make(image(&app)).await;
    env.make(image(&customer)).await;
    env.make(json!({"id": bare})).await;
    env.make(json!({"id": db, "spec": {"database": {"engine": "redis", "version": "8"}}})).await;
    let admin = env.sign_in(TOKEN).await;
    let scopes = json!({"name": format!("ro-{n}"), "scopes": ["read"]});
    let token = env.call(reqwest::Method::POST, "/v1/tokens", scopes).await;
    let reader = env.sign_in(token["token"].as_str().unwrap()).await;

    // Projects: created, named once, filled, not deletable while filled.
    let name = format!("name=Proje+{n}");
    let (status, to) = env.post(&admin, "/projects/own", &name).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
    assert_eq!(env.post(&admin, "/projects/own", &name).await.0, StatusCode::CONFLICT);
    let project: i64 = to.rsplit('/').next().unwrap().parse().unwrap();
    let body = format!("project={project}&environment=Test");
    let at = |id: &str, what: &str| format!("/workloads/{id}/{what}");
    assert_eq!(env.post(&admin, &at(&app, "project"), &body).await.0, StatusCode::SEE_OTHER);
    assert_eq!(env.post(&admin, &at(&db, "project"), &format!("project={project}")).await.0, 303);
    let (status, text) = env.post(&admin, &at(&customer, "project"), &body).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{text}");
    let page = env.page(&admin, &to).await;
    assert!(page.contains("<h2>Canlı</h2>") && page.contains("<h2>Test</h2>"));
    let delete = format!("{to}/delete");
    assert_eq!(env.post(&admin, &delete, "").await.0, StatusCode::CONFLICT);
    let settings = env.page(&admin, &format!("/workloads/{customer}")).await;
    assert!(settings.contains("DeployVera platformundan") && !settings.contains("/clone\""));

    // Tags: saved without touching the rest, filtered, odd characters escaped.
    let (status, _) = env.post(&admin, &at(&app, "tags"), &format!("tags=t{n}+%23iki")).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    let spec: Value = env.one("SELECT spec FROM engine.workloads WHERE id = $1", &app).await;
    assert_eq!(spec["tags"], json!([format!("t{n}"), "iki"]));
    assert_eq!(env.post(&admin, &at(&app, "tags"), "tags=%3Ci%3E").await.0, 400);
    for path in [format!("/workloads?tag=t{n}"), format!("{to}?tag=t{n}")] {
        let page = env.page(&admin, &path).await;
        assert!(page.contains(&app) && !page.contains(&format!("w_{db}")), "{path}");
    }
    let odd = "?tag=%22%3E%3Cscript%3E%26x";
    for path in [format!("/workloads{odd}"), format!("{to}{odd}")] {
        let page = env.page(&admin, &path).await;
        assert!(!page.contains("<script>&x") && !page.contains("\"><script>"), "{path}");
    }

    // A reader sees no tick box or button, and every post is refused.
    let page = env.page(&reader, &to).await;
    assert!(!page.contains("type=\"checkbox\"") && !page.contains("/bulk/review"));
    assert!(!env.page(&reader, "/workloads").await.contains("/bulk/review"));
    assert!(!env.page(&reader, "/projects").await.contains("action=\"/projects/own\""));
    let ticked = format!("w_{app}=1&verb=deploy");
    for (path, body) in [
        ("/projects/own".to_owned(), "name=x".to_owned()),
        (format!("{to}/rename"), "name=x".to_owned()),
        (delete.clone(), String::new()),
        (at(&app, "project"), body.clone()),
        (at(&app, "tags"), "tags=x".to_owned()),
        (at(&app, "clone"), format!("new_id=no-{n}")),
        ("/bulk/review".to_owned(), ticked.clone()),
        ("/bulk/run".to_owned(), ticked.clone()),
    ] {
        assert_eq!(env.post(&reader, &path, &body).await.0, StatusCode::FORBIDDEN, "{path}");
    }
    assert_eq!(env.releases(&app).await, 0);

    // "Select all" ticks the ordinary one only; by hand the others can be added.
    let all = env.page(&admin, &format!("{to}?pick=all")).await;
    assert!(
        all.contains(&format!("name=\"w_{app}\" value=\"1\" aria-label=\"{app} seç\" checked"))
    );
    assert!(all.contains(&format!("aria-label=\"{db} seç\">")));
    let listed = env.page(&admin, "/workloads?pick=all").await;
    assert!(listed.contains(&format!("aria-label=\"{customer} seç\">")));

    // At most 20.
    let many: String = (0..21).map(|i| format!("w_x{i}=1&")).collect();
    for path in ["/bulk/review", "/bulk/run"] {
        let (status, text) = env.post(&admin, path, &format!("{many}verb=deploy")).await;
        assert!(status == StatusCode::BAD_REQUEST && text.contains("en çok 20"), "{text}");
    }

    // The confirmation page changes nothing and names what is left out.
    let body = format!("w_{app}=1&w_{db}=1&w_{customer}=1&verb=stop");
    let (status, page) = env.post(&admin, "/bulk/review", &body).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("2 kaynak etkilenecek") && page.contains("toplu durdurulmaz"));
    assert!(page.contains("müşteri uygulaması") && !page.contains(&format!("name=\"w_{db}\"")));
    // A stop needs the word, and never takes a database even when asked directly.
    assert_eq!(env.post(&admin, "/bulk/run", &body).await.0, StatusCode::BAD_REQUEST);
    let (status, page) = env.post(&admin, "/bulk/run", &format!("{body}&confirm=durdur")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("2 yapıldı, 1 yapılamadı"), "{page}");
    let replicas = "SELECT replicas FROM engine.workloads WHERE id = $1";
    assert_eq!(env.one::<i32>(replicas, &db).await, 1);
    assert_eq!(env.one::<i32>(replicas, &app).await, 0);

    // One line each; a failure does not stop the others, and a resent form queues nothing more.
    let body = format!("w_{app}=1&w_{bare}=1&w_gone-{n}=1&verb=deploy&nonce=0123456789abcdef");
    for _ in 0..2 {
        let (status, page) = env.post(&admin, "/bulk/run", &body).await;
        assert_eq!(status, StatusCode::OK);
        assert!(page.contains("1 yapıldı, 2 yapılamadı"), "{page}");
        assert!(page.contains("no source to deploy") && page.contains("böyle bir uygulama yok"));
        assert_eq!(env.releases(&app).await, 1);
    }
    let audited = "SELECT count(*) FROM engine.audit_log WHERE path = $1";
    let path = format!("/workloads/{bare}/actions/deploy");
    assert_eq!(env.one::<i64>(audited, &path).await, 2);

    // Emptied, the project goes.
    for id in [&app, &db] {
        assert_eq!(env.post(&admin, &at(id, "project"), "project=0").await.0, 303);
    }
    assert_eq!(env.post(&admin, &delete, "").await.0, StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn a_copy_takes_settings_and_not_secrets_domains_or_links() {
    let Some(env) = setup().await else { return };
    let n = nonce();
    let (app, db, copy) = (format!("src-{n}"), format!("srcdb-{n}"), format!("copy-{n}"));
    env.make(json!({"id": db, "spec": {"database": {"engine": "redis", "version": "8"}}})).await;
    let host = format!("src-{n}.example.com");
    env.make(json!({"id": app, "source": {"kind": "image", "image": "nginx:alpine"},
        "port": 80, "hosts": [host], "spec": {"databases": [{"id": db, "env": "REDIS_URL"}],
        "volumes": [{"name": "data", "path": "/data"}]}}))
        .await;
    let secret = "v".repeat(20);
    let vars = json!({"vars": {"API_KEY": secret}});
    env.call(reqwest::Method::PUT, &format!("/v1/workloads/{app}/env"), vars).await;
    let task = json!({"cron": "0 3 * * *", "command": "true"});
    env.call(reqwest::Method::PUT, &format!("/v1/workloads/{app}/tasks/nightly"), task).await;
    let admin = env.sign_in(TOKEN).await;
    let path = format!("/workloads/{app}/clone");
    let page = env.page(&admin, &path).await;
    assert!(page.contains("Kopyalanmayanlar") && !page.contains(&secret));
    assert!(!page.contains(" checked"), "nothing is on by default");

    // Without a key nothing secret is stored a second time.
    if std::env::var_os(KEY_FILE).is_none() {
        let (status, text) = env.post(&admin, &path, &format!("new_id={copy}&copy_env=1")).await;
        assert!(status == StatusCode::CONFLICT && text.contains(KEY_FILE), "{status} {text}");
        let (status, _) =
            env.post(&admin, &format!("/workloads/{db}/clone"), &format!("new_id={copy}")).await;
        assert_eq!(status, StatusCode::CONFLICT);
    }
    let customer = format!("dv-{n}");
    env.make(image(&customer)).await;
    let refused = env.post(&admin, &format!("/workloads/{customer}/clone"), "new_id=x").await;
    assert_eq!(refused.0, StatusCode::FORBIDDEN);
    let bad = env.post(&admin, &path, &format!("new_id=dv-{copy}")).await;
    assert_eq!(bad.0, StatusCode::BAD_REQUEST);

    let (status, to) = env.post(&admin, &path, &format!("new_id={copy}")).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
    assert_eq!(to, format!("/workloads/{copy}?done=cloned"));
    let made = env.call(reqwest::Method::GET, &format!("/v1/workloads/{copy}"), Value::Null).await;
    assert_eq!(made["replicas"], 0);
    assert_eq!(made["hosts"], json!([]));
    assert_eq!(made["port"], 80);
    assert!(made["spec"].get("databases").is_none(), "{made}");
    assert_eq!(made["spec"]["volumes"][0]["path"], "/data");
    let count = "SELECT count(*) FROM engine.workload_env WHERE workload_id = $1";
    assert_eq!(env.one::<i64>(count, &copy).await, 0);
    let enabled = "SELECT enabled FROM engine.scheduled_tasks WHERE workload_id = $1";
    assert!(!env.one::<bool>(enabled, &copy).await);
    assert_eq!(env.releases(&copy).await, 0);
    // Sent twice: the second changes nothing and the first copy stays.
    assert_eq!(env.post(&admin, &path, &format!("new_id={copy}")).await.0, StatusCode::CONFLICT);
    assert_eq!(env.one::<i64>(count, &copy).await, 0);

    let linked = format!("linked-{n}");
    let body = format!("new_id={linked}&copy_links=1&publish=1");
    let (status, to) = env.post(&admin, &path, &body).await;
    assert_eq!(to, format!("/workloads/{linked}?done=cloned_deploy"), "{status}");
    let made =
        env.call(reqwest::Method::GET, &format!("/v1/workloads/{linked}"), Value::Null).await;
    assert_eq!(made["spec"]["databases"][0]["id"], json!(db));
    assert_eq!((made["replicas"].as_i64(), env.releases(&linked).await), (Some(1), 1));
}

/// Runs `copying_values` in a child process that has a key.
#[test]
fn values_are_copied_sealed_when_asked_for() {
    if std::env::var_os("ENGINE_TEST_DATABASE_URL").is_none() {
        return;
    }
    use std::os::unix::fs::PermissionsExt;
    let file = std::env::temp_dir().join(format!("engine-organize-{:x}", nonce()));
    std::fs::write(&file, "3b".repeat(32)).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "copying_values", "--ignored", "--nocapture"])
        .env(KEY_FILE, &file)
        .status()
        .unwrap();
    std::fs::remove_file(&file).unwrap();
    assert!(status.success());
}

#[tokio::test]
#[ignore = "started by values_are_copied_sealed_when_asked_for, with a key"]
async fn copying_values() {
    let Some(env) = setup().await else { return };
    let n = nonce();
    let (app, copy) = (format!("keyed-{n}"), format!("keycopy-{n}"));
    env.make(image(&app)).await;
    let secret = "v".repeat(20);
    let vars = json!({"vars": {"API_KEY": {"value": secret, "scope": "both"}}});
    env.call(reqwest::Method::PUT, &format!("/v1/workloads/{app}/env"), vars).await;
    let admin = env.sign_in(TOKEN).await;
    let body = format!("new_id={copy}&copy_env=1");
    let (status, to) = env.post(&admin, &format!("/workloads/{app}/clone"), &body).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{to}");
    let stored: String =
        env.one("SELECT value FROM engine.workload_env WHERE workload_id = $1", &copy).await;
    assert!(!stored.contains(&secret), "sealed");
    let pairs = contract::store::build_pairs(&env.db, &copy).await.unwrap();
    assert_eq!(pairs, [("API_KEY".to_owned(), secret)]);
}
