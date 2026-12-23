// SPDX-License-Identifier: FSL-1.1-ALv2
//! Previews of pull requests against a real Postgres (`ENGINE_TEST_DATABASE_URL`): which events may
//! make one, what it is given, who may touch it, and that it goes away. The encryption key is read
//! once per process, so every test runs again in a child process that has one. The limits count the
//! whole database: the tests take turns.

use hmac::{Hmac, KeyInit, Mac};
use reqwest::{Client, StatusCode, redirect::Policy};
use serde_json::{Value, json};
use sha2::Sha256;

const TOKEN: &str = "test-token-0123456789";
const SECRET: &str = "the-application-s-own-value";
const OWN: &str = "a-value-for-previews";
const URL: &str = "ENGINE_TEST_DATABASE_URL";
const KEY_FILE: &str = "ENGINE_SECRET_KEY_FILE";
const DOMAIN: &str = "pr.example.com";
const HOOKS: &str = "https://hooks.example.com";

/// True in a process with an encryption key; else runs `test` in one and returns false.
fn with_key(test: &str) -> bool {
    if std::env::var_os(KEY_FILE).is_some() {
        return true;
    }
    if std::env::var_os(URL).is_none() {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return false;
    }
    use std::os::unix::fs::PermissionsExt;
    let file = std::env::temp_dir().join(format!("engine-previews-{:x}", nonce()));
    std::fs::write(&file, "3b".repeat(32)).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env(KEY_FILE, &file)
        .status()
        .unwrap();
    std::fs::remove_file(&file).unwrap();
    assert!(status.success(), "{test} with a key");
    false
}

/// Unique across the tests of this process and the copies of itself that `with_key` starts: a clock
/// that counts in microseconds gives two of them the same time.
fn nonce() -> u128 {
    static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
    let count = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 256;
    (now.as_micros() << 32) | (u128::from(std::process::id() % (1 << 24)) << 8) | u128::from(count)
}

struct Env {
    db: tokio_postgres::Client,
    http: Client,
    api: String,
    ui: String,
    hooks: String,
    private: String,
}

async fn setup(domain: &str) -> Env {
    let url = std::env::var(URL).unwrap();
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    // Until this connection closes.
    db.batch_execute("SELECT pg_advisory_lock(3636); DELETE FROM engine.previews").await.unwrap();
    let state = api::AppState::new(&url, TOKEN, false)
        .unwrap()
        .with_node_capacity(None, None)
        .with_hook_url(HOOKS)
        .unwrap()
        .with_preview_domain(domain)
        .unwrap();
    let mut bases = Vec::new();
    let mut listeners = Vec::new();
    for _ in 0..4 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        bases.push(listener.local_addr().unwrap().to_string());
        listeners.push(listener);
    }
    let mut listeners = listeners.into_iter();
    let mut next = || listeners.next().unwrap();
    let (one, two, three, four) = (next(), next(), next(), next());
    let router = api::private_router(state.clone());
    tokio::spawn(async move { axum::serve(four, router).await.unwrap() });
    let router = api::router(state.clone());
    tokio::spawn(async move { axum::serve(one, router).await.unwrap() });
    let settings = api::admin::settings(&bases[1], None).unwrap();
    let router = api::admin::router(state.clone(), &settings);
    tokio::spawn(async move { axum::serve(two, router).await.unwrap() });
    let router = api::hooks::router(state).unwrap();
    tokio::spawn(async move { axum::serve(three, router).await.unwrap() });
    Env {
        db,
        http: Client::builder().redirect(Policy::none()).build().unwrap(),
        api: format!("http://{}", bases[0]),
        ui: format!("http://{}", bases[1]),
        hooks: format!("http://{}", bases[2]),
        private: format!("http://{}", bases[3]),
    }
}

impl Env {
    async fn call(&self, method: &str, path: &str, body: Value) -> (StatusCode, Value) {
        let method = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
        let mut request =
            self.http.request(method, format!("{}{path}", self.api)).bearer_auth(TOKEN);
        if !body.is_null() {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    async fn ok(&self, method: &str, path: &str, body: Value) -> Value {
        let (status, answer) = self.call(method, path, body).await;
        assert!(status.is_success(), "{method} {path}: {status} {answer}");
        answer
    }

    /// A git application with secrets, a volume and commands, previews on; its id and hook secret.
    async fn app(&self) -> (String, String) {
        let id = format!("p{:x}", nonce());
        let body = json!({"id": id, "port": 3000, "hosts": [format!("{id}.example.com")],
            "source": {"kind": "git", "url": "https://github.com/o/app.git", "ref": "main"},
            "spec": {"limits": {"memory_mb": 1024, "cpus": 2.0}, "build_command": "make",
                     "volumes": [{"name": "data", "path": "/data"}],
                     "post_deploy": {"command": "notify"}}});
        self.ok("POST", "/v1/workloads", body).await;
        let body = json!({"set": {"API_KEY": {"value": SECRET, "scope": "both"}}});
        self.ok("PATCH", &format!("/v1/workloads/{id}/env"), body).await;
        let path = format!("/v1/workloads/{id}/git/push");
        let made = self.ok("PUT", &path, json!({"enabled": true})).await;
        self.switch(&id, true).await;
        (id, made["secret"].as_str().unwrap().to_owned())
    }

    async fn switch(&self, id: &str, on: bool) {
        self.ok("PUT", &format!("/v1/workloads/{id}/previews"), json!({"enabled": on})).await;
    }

    /// Sends a GitHub event about a pull request; status and result.
    async fn pull(&self, app: &(String, String), delivery: &str, body: &Value) -> String {
        let text = body.to_string();
        let signature = format!("sha256={}", sign(&app.1, &text));
        self.send(&app.0, delivery, &signature, text).await.1
    }

    async fn send(
        &self,
        id: &str,
        delivery: &str,
        signature: &str,
        body: String,
    ) -> (StatusCode, String) {
        let n = nonce();
        let from = format!("10.{}.{}.{}", n % 251, n / 251 % 251, n / 63001 % 251);
        let request = self.http.post(format!("{}/hooks/{id}", self.hooks));
        let request = request
            .header("X-Forwarded-For", from)
            .header("X-GitHub-Event", "pull_request")
            .header("X-GitHub-Delivery", delivery)
            .header("X-Hub-Signature-256", signature);
        let response = request.body(body).send().await.unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        let answer: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        (status, answer["result"].as_str().unwrap_or(&text).to_owned())
    }

    /// The previews of an application: number, state, reason, workload id.
    async fn previews(&self, id: &str) -> Vec<(i64, String, String, String)> {
        let view = self.ok("GET", &format!("/v1/workloads/{id}/previews"), Value::Null).await;
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let list = view["previews"].as_array().unwrap().iter();
        list.map(|one| {
            let number = one["number"].as_i64().unwrap();
            (number, text(&one["state"]), text(&one["reason"]), text(&one["workload"]))
        })
        .collect()
    }

    async fn exists(&self, id: &str) -> bool {
        self.call("GET", &format!("/v1/workloads/{id}"), Value::Null).await.0 == StatusCode::OK
    }

    async fn delete(&self, id: &str) {
        self.ok("DELETE", &format!("/v1/workloads/{id}"), Value::Null).await;
    }

    async fn session(&self) -> (String, String) {
        let form = [("Content-Type", "application/x-www-form-urlencoded")];
        let response = self
            .http
            .post(format!("{}/login", self.ui))
            .header(form[0].0, form[0].1)
            .body(format!("token={TOKEN}"))
            .send()
            .await
            .unwrap();
        let cookie = response.headers()["set-cookie"].to_str().unwrap();
        let cookie = cookie.split(';').next().unwrap().to_owned();
        let page = self.page("/status", &cookie).await;
        let marker = "name=\"csrf\" value=\"";
        let from = page.find(marker).unwrap() + marker.len();
        (cookie, page[from..].split('"').next().unwrap().to_owned())
    }

    async fn page(&self, path: &str, cookie: &str) -> String {
        let request = self.http.get(format!("{}{path}", self.ui)).header("Cookie", cookie);
        request.send().await.unwrap().text().await.unwrap()
    }

    async fn press(
        &self,
        path: &str,
        session: &(String, String),
        fields: &str,
    ) -> (StatusCode, String) {
        let response = self
            .http
            .post(format!("{}{path}", self.ui))
            .header("Cookie", &session.0)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(format!("csrf={}{fields}", session.1))
            .send()
            .await
            .unwrap();
        (response.status(), response.text().await.unwrap())
    }
}

fn sign(secret: &str, body: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(body.as_bytes());
    mac.finalize().into_bytes().iter().map(|byte| format!("{byte:02x}")).collect()
}

/// An event of pull request `number` of the application's own repository at second `at`.
fn event(action: &str, number: i64, at: u32) -> Value {
    json!({"action": action, "number": number, "pull_request": {
        "title": "<b>Yeni sayfa</b>", "updated_at": format!("2026-01-02T03:04:{at:02}Z"),
        "head": {"sha": format!("{:040x}", nonce()), "ref": "yeni", "repo": {"id": 5}},
        "base": {"repo": {"id": 5}}}})
}

#[tokio::test]
async fn a_pull_request_gets_a_copy_that_knows_nothing_of_the_application() {
    if !with_key("a_pull_request_gets_a_copy_that_knows_nothing_of_the_application") {
        return;
    }
    let env = setup(DOMAIN).await;
    let app = env.app().await;
    let id = app.0.as_str();
    let body = json!({"value": OWN, "scope": "runtime"});
    env.ok("PUT", &format!("/v1/workloads/{id}/previews/env/API_URL"), body).await;

    let opened = event("opened", 7, 1);
    let text = opened.to_string();
    let signature = format!("sha256={}", sign(&app.1, &text));
    let (status, result) = env.send(id, "one", &signature, text).await;
    assert_eq!((status, result.as_str()), (StatusCode::ACCEPTED, "preview"));
    let preview = env.previews(id).await.remove(0).3;
    assert!(preview.starts_with("pull-preview-"));

    let made = env.ok("GET", &format!("/v1/workloads/{preview}"), Value::Null).await;
    assert_eq!(made["hosts"], json!([format!("7-{id}.{DOMAIN}")]));
    let spec = &made["spec"];
    assert_eq!(spec["limits"], json!({"memory_mb": 512, "cpus": 0.5}));
    assert_eq!((&spec["edge"]["noindex"], &spec["build_command"]), (&json!(true), &json!("make")));
    for absent in ["volumes", "post_deploy", "pre_deploy", "databases"] {
        assert!(spec[absent].is_null() || spec[absent] == json!([]), "{absent}: {spec}");
    }
    let sql = "SELECT key, value FROM engine.workload_env WHERE workload_id = $1";
    let rows = env.db.query(sql, &[&preview]).await.unwrap();
    let keys: Vec<String> = rows.iter().map(|row| row.get(0)).collect();
    assert_eq!(keys, ["API_URL"]);
    assert!(rows[0].get::<_, String>(1).starts_with("engine-sealed:"));
    let pairs = contract::store::env_pairs(&env.db, &preview).await.unwrap();
    assert_eq!(pairs, [("API_URL".to_owned(), OWN.to_owned())]);

    // The exact commit of the event is built, for the preview and not for the application.
    let sql = "SELECT workload_id, source_ref FROM engine.releases WHERE workload_id IN ($1, $2)";
    let rows = env.db.query(sql, &[&preview, &id]).await.unwrap();
    assert_eq!(rows.len(), 1);
    let commit: Option<String> = rows[0].get(1);
    assert_eq!(rows[0].get::<_, String>(0), preview);
    assert_eq!(commit.as_deref(), opened["pull_request"]["head"]["sha"].as_str());

    // A push updates the same copy, with the variables as they are now.
    env.ok("DELETE", &format!("/v1/workloads/{id}/previews/env/API_URL"), Value::Null).await;
    assert_eq!(env.pull(&app, "two", &event("synchronize", 7, 2)).await, "preview");
    let previews = env.previews(id).await;
    assert_eq!((previews.len(), previews[0].3.as_str()), (1, preview.as_str()));
    assert!(contract::store::env_pairs(&env.db, &preview).await.unwrap().is_empty());

    // Neither lists nor counters mix it with the applications.
    let list = env.ok("GET", "/v1/workloads", Value::Null).await.to_string();
    assert!(list.contains(id) && !list.contains(&preview));
    let sql = "UPDATE engine.releases SET status = 'failed' WHERE workload_id = $1";
    env.db.execute(sql, &[&preview]).await.unwrap();
    let session = env.session().await;
    let now = env.page("/", &session.0).await;
    assert!(!now.contains(&preview), "a failed preview is no problem of the engine");
    let git = env.page(&format!("/workloads/{id}?tab=git"), &session.0).await;
    assert!(git.contains("&lt;b&gt;Yeni sayfa") && !git.contains("<b>Yeni sayfa"));
    assert!(git.contains(&format!("https://7-{id}.{DOMAIN}")));
    let own = env.page(&format!("/workloads/{preview}"), &session.0).await;
    assert!(own.contains(&format!("/workloads/{id}?tab=git")), "leads to its application");
    for page in [&git, &own] {
        assert!(!page.contains(SECRET) && !page.contains(OWN));
    }

    // Deleting the application takes it along.
    env.delete(id).await;
    assert!(!env.exists(&preview).await);
}

#[tokio::test]
async fn forks_wrong_signatures_and_events_without_the_switch_make_nothing() {
    if !with_key("forks_wrong_signatures_and_events_without_the_switch_make_nothing") {
        return;
    }
    let env = setup(DOMAIN).await;
    let app = env.app().await;
    let id = app.0.as_str();
    let mut fork = event("opened", 1, 1);
    fork["pull_request"]["head"]["repo"]["id"] = json!(6);
    assert_eq!(env.pull(&app, "fork", &fork).await, "preview_fork");
    fork["pull_request"]["head"]["repo"] = Value::Null;
    assert_eq!(env.pull(&app, "gone", &fork).await, "preview_fork");
    let mut agit = event("opened", 1, 1);
    agit["pull_request"]["head"]["ref"] = json!("refs/pull/1/head");
    assert_eq!(env.pull(&app, "agit", &agit).await, "preview_fork");

    let text = event("opened", 1, 1).to_string();
    let signature = format!("sha256={}", sign("another-secret", &text));
    assert_eq!(env.send(id, "forged", &signature, text).await.0, StatusCode::UNAUTHORIZED);

    env.switch(id, false).await;
    assert_eq!(env.pull(&app, "off", &event("opened", 1, 1)).await, "preview_off");
    assert!(env.previews(id).await.is_empty());
    let sql = "SELECT count(*) FROM engine.workloads WHERE starts_with(id, 'pull-preview-')";
    assert_eq!(env.db.query_one(sql, &[]).await.unwrap().get::<_, i64>(0), 0);
    let session = env.session().await;
    let page = env.page(&format!("/workloads/{id}?tab=git"), &session.0).await;
    assert!(page.contains("(fork)"), "the operator sees why");
    env.delete(id).await;
}

#[tokio::test]
async fn repeated_and_late_events_do_not_bring_a_preview_back() {
    if !with_key("repeated_and_late_events_do_not_bring_a_preview_back") {
        return;
    }
    let env = setup(DOMAIN).await;
    let app = env.app().await;
    let id = app.0.as_str();
    let opened = event("opened", 2, 10);
    assert_eq!(env.pull(&app, "a", &opened).await, "preview");
    assert_eq!(env.pull(&app, "a", &opened).await, "duplicate");
    let preview = env.previews(id).await.remove(0).3;
    let sql = "SELECT count(*) FROM engine.releases WHERE workload_id = $1";
    assert_eq!(env.db.query_one(sql, &[&preview]).await.unwrap().get::<_, i64>(0), 1);
    assert_eq!(env.pull(&app, "b", &event("synchronize", 2, 5)).await, "preview_stale");

    assert_eq!(env.pull(&app, "c", &event("closed", 2, 20)).await, "preview_closed");
    assert!(!env.exists(&preview).await && env.previews(id).await.is_empty());
    for (delivery, at) in [("d", 15), ("e", 20), ("f", 30)] {
        let late = event("synchronize", 2, at);
        assert_eq!(env.pull(&app, delivery, &late).await, "preview_stale", "{at}");
    }
    assert_eq!(env.pull(&app, "g", &event("closed", 2, 20)).await, "preview_closed");
    assert!(env.previews(id).await.is_empty());
    assert_eq!(env.pull(&app, "h", &event("reopened", 2, 40)).await, "preview");
    // The close arrives before the opening of another one.
    assert_eq!(env.pull(&app, "i", &event("closed", 3, 9)).await, "preview_closed");
    assert_eq!(env.pull(&app, "j", &event("opened", 3, 8)).await, "preview_stale");

    // Removed by hand: a push does not bring it back.
    let path = format!("/v1/workloads/{id}/previews/2");
    env.ok("DELETE", &path, Value::Null).await;
    assert_eq!(env.call("DELETE", &path, Value::Null).await.0, StatusCode::NOT_FOUND);
    assert_eq!(env.pull(&app, "k", &event("synchronize", 2, 50)).await, "preview_stale");
    env.delete(id).await;
}

#[tokio::test]
async fn a_preview_too_many_is_refused_with_a_reason_and_comes_with_the_next_push() {
    let name = "a_preview_too_many_is_refused_with_a_reason_and_comes_with_the_next_push";
    if !with_key(name) {
        return;
    }
    let env = setup(DOMAIN).await;
    let mut apps = Vec::new();
    for _ in 0..4 {
        apps.push(env.app().await);
    }
    for (app, count) in apps.iter().zip([3, 3, 3, 1]) {
        for number in 1..=count {
            let result = env.pull(app, &format!("n{number}"), &event("opened", number, 1)).await;
            assert_eq!(result, "preview");
        }
    }
    let (first, last) = (&apps[0], &apps[3]);
    assert_eq!(env.pull(first, "x", &event("opened", 4, 1)).await, "preview_refused");
    assert_eq!(env.pull(last, "x", &event("opened", 4, 1)).await, "preview_refused");
    assert_eq!(env.previews(&first.0).await[3].2, "limit_workload");
    assert_eq!(env.previews(&last.0).await[1].2, "limit_total");
    // An open one is updated all the same.
    assert_eq!(env.pull(first, "y", &event("synchronize", 1, 2)).await, "preview");
    let session = env.session().await;
    let page = env.page(&format!("/workloads/{}?tab=git", first.0), &session.0).await;
    assert!(page.contains("bu uygulamanın önizleme sayısı dolu"));

    assert_eq!(env.pull(first, "z", &event("closed", 1, 3)).await, "preview_closed");
    assert_eq!(env.pull(first, "w", &event("synchronize", 4, 3)).await, "preview");
    assert_eq!(env.previews(&first.0).await[2].1, "open");

    // A host that belongs to someone else is not taken over.
    env.switch(&last.0, false).await;
    env.switch(&last.0, true).await;
    env.switch(&apps[1].0, false).await;
    let taken = json!({"hosts": [format!("9-{}.{DOMAIN}", last.0)]});
    env.ok("PATCH", &format!("/v1/workloads/{}", apps[2].0), taken).await;
    assert_eq!(env.pull(last, "h", &event("opened", 9, 1)).await, "preview_refused");
    assert_eq!(env.previews(&last.0).await[0].2, "host_taken");
    // Nor by an open one, whose name changes when the domain does.
    assert_eq!(env.pull(first, "u", &event("closed", 2, 4)).await, "preview_closed");
    assert_eq!(env.pull(last, "o", &event("opened", 10, 1)).await, "preview");
    let open = env.previews(&last.0).await[1].3.clone();
    let sql = "UPDATE engine.workloads SET hosts = $2 WHERE id = $1";
    let wanted = format!("10-{}.{DOMAIN}", last.0);
    env.db.execute(sql, &[&open, &vec!["old.example.com".to_owned()]]).await.unwrap();
    env.db.execute(sql, &[&apps[2].0, &vec![wanted]]).await.unwrap();
    assert_eq!(env.pull(last, "p", &event("synchronize", 10, 2)).await, "preview_refused");
    assert!(!env.exists(&open).await);
    for app in &apps {
        env.delete(&app.0).await;
    }
}

#[tokio::test]
async fn nobody_makes_or_changes_a_preview_by_its_name() {
    if !with_key("nobody_makes_or_changes_a_preview_by_its_name") {
        return;
    }
    let env = setup(DOMAIN).await;
    let app = env.app().await;
    let id = app.0.as_str();
    let own = json!({"id": "pull-preview-1", "port": 80,
                     "source": {"kind": "git", "url": "https://github.com/o/app.git"}});
    let (status, answer) = env.call("POST", "/v1/workloads", own).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert_eq!(env.pull(&app, "a", &event("opened", 1, 1)).await, "preview");
    let preview = env.previews(id).await.remove(0).3;
    let escaped = preview.replacen('-', "%2D", 1);
    for name in [&preview, &escaped] {
        for (method, path, body) in [
            ("PATCH", "", json!({"replicas": 2})),
            ("DELETE", "", Value::Null),
            ("PATCH", "/env", json!({"set": {"A": {"value": "b"}}})),
            ("POST", "/deploy", json!({})),
            ("PUT", "/previews", json!({"enabled": true})),
        ] {
            let (status, _) = env.call(method, &format!("/v1/workloads/{name}{path}"), body).await;
            assert_eq!(status, StatusCode::FORBIDDEN, "{method} {name}{path}");
        }
    }
    let session = env.session().await;
    for path in ["actions/delete", "actions/deploy", "actions/stop", "previews/on", "tags", "clone"]
    {
        let path = format!("/workloads/{preview}/{path}");
        let (status, _) = env.press(&path, &session, &format!("&confirm={preview}")).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}");
    }
    // Neither by copying, a gallery service, a project, a restore or many at once.
    let new = "&new_id=pull-preview-9&id=pull-preview-9&domain=x.example.com";
    for (path, fields) in [
        (format!("/workloads/{id}/clone"), new),
        ("/workloads/new/service/directus".to_owned(), new),
        (format!("/workloads/{preview}/project"), "&project=0"),
        (format!("/workloads/{preview}/trash/1/restore"), ""),
    ] {
        let (status, text) = env.press(&path, &session, fields).await;
        let wanted = [StatusCode::FORBIDDEN, StatusCode::BAD_REQUEST];
        assert!(wanted.contains(&status), "{path}: {status} {text}");
    }
    assert!(!env.exists("pull-preview-9").await);
    let fields = format!("&w_{preview}=1&verb=stop&nonce=0123456789abcdef&confirm=durdur");
    env.press("/bulk/run", &session, &fields).await;
    let made = env.ok("GET", &format!("/v1/workloads/{preview}"), Value::Null).await;
    assert_eq!(made["replicas"], 1);

    // The panel's token reaches neither the preview nor the switch of an application.
    let body = json!({"name": format!("t{:x}", nonce()), "scopes": ["read", "deploy", "write"]});
    let made = env.ok("POST", "/v1/tokens", body).await;
    let token = made["token"].as_str().unwrap();
    for path in [preview.clone(), format!("{id}/previews")] {
        let url = format!("{}/v1/workloads/{path}", env.private);
        let response = env.http.get(url).bearer_auth(token).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
    }
    // A delete that can be undone keeps the application, not its previews.
    let (status, _) = env
        .press(&format!("/workloads/{id}/actions/delete"), &session, &format!("&confirm={id}"))
        .await;
    assert_eq!(status, StatusCode::OK, "the page that offers the undo");
    assert!(!env.exists(id).await && !env.exists(&preview).await);
    let sql = "SELECT count(*) FROM engine.trash WHERE workload_id = $1";
    for (name, kept) in [(id, 1), (&preview, 0)] {
        let count: i64 = env.db.query_one(sql, &[&name]).await.unwrap().get(0);
        assert_eq!(count, kept, "{name}");
    }
}

#[tokio::test]
async fn the_buttons_switch_remove_and_keep_variables() {
    if !with_key("the_buttons_switch_remove_and_keep_variables") {
        return;
    }
    let env = setup(DOMAIN).await;
    let app = env.app().await;
    let id = app.0.as_str();
    let session = env.session().await;
    let press = async |verb: &str, fields: &str| {
        let path = format!("/workloads/{id}/previews/{verb}");
        env.press(&path, &session, fields).await.0
    };
    let fields = format!("&key=API_URL&value={OWN}&scope=both");
    assert_eq!(press("env", &fields).await, StatusCode::SEE_OTHER);
    let page = env.page(&format!("/workloads/{id}?tab=git"), &session.0).await;
    assert!(page.contains("API_URL") && !page.contains(OWN));
    let sql = "SELECT string_agg(t::text, ' ') FROM engine.audit_log t WHERE workload_id = $1";
    let audit: String = env.db.query_one(sql, &[&id]).await.unwrap().get(0);
    assert!(audit.contains("previews/env") && !audit.contains(OWN));
    assert_eq!(press("env-remove", "&key=API_URL").await, StatusCode::SEE_OTHER);

    for number in [1, 2] {
        let result = env.pull(&app, &format!("n{number}"), &event("opened", number, 1)).await;
        assert_eq!(result, "preview");
    }
    assert_eq!(press("remove", "&number=1").await, StatusCode::SEE_OTHER);
    let left = env.previews(id).await;
    assert_eq!((left.len(), left[0].0), (1, 2));
    assert_eq!(press("off", "").await, StatusCode::SEE_OTHER);
    assert!(env.previews(id).await.is_empty() && !env.exists(&left[0].3).await);
    // On again: the next push makes a new one.
    assert_eq!(press("on", "").await, StatusCode::SEE_OTHER);
    assert_eq!(env.pull(&app, "again", &event("synchronize", 2, 2)).await, "preview");
    env.delete(id).await;
}

#[tokio::test]
async fn previews_need_a_git_application_with_deploy_on_push() {
    if !with_key("previews_need_a_git_application_with_deploy_on_push") {
        return;
    }
    let env = setup(DOMAIN).await;
    let git = json!({"kind": "git", "url": "https://github.com/o/app.git", "ref": "main"});
    let n = nonce();
    let bodies = [
        json!({"id": format!("i{n:x}"), "port": 80, "source": {"kind": "image", "image": "nginx"}}),
        json!({"id": format!("dv-{n:x}"), "port": 80, "source": git}),
        json!({"id": format!("g{n:x}"), "port": 80, "source": git}),
    ];
    for body in bodies {
        let id = body["id"].as_str().unwrap().to_owned();
        env.ok("POST", "/v1/workloads", body).await;
        let path = format!("/v1/workloads/{id}/previews");
        let (status, _) = env.call("PUT", &path, json!({"enabled": true})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{id}");
        env.delete(&id).await;
    }
}

#[tokio::test]
async fn without_a_key_no_preview_variable_is_stored() {
    if std::env::var_os(KEY_FILE).is_some() || std::env::var_os(URL).is_none() {
        return;
    }
    let env = setup(DOMAIN).await;
    let id = format!("p{:x}", nonce());
    let body = json!({"id": id, "port": 80,
                      "source": {"kind": "git", "url": "https://github.com/o/app.git"}});
    env.ok("POST", "/v1/workloads", body).await;
    let path = format!("/v1/workloads/{id}/previews/env/API_URL");
    let (status, answer) = env.call("PUT", &path, json!({"value": OWN})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(answer.to_string().contains("ENGINE_SECRET_KEY_FILE"), "{answer}");
    assert!(!answer.to_string().contains(OWN));
    env.delete(&id).await;
}
