// SPDX-License-Identifier: FSL-1.1-ALv2
//! Repository access and deploy on push against a real Postgres (`ENGINE_TEST_DATABASE_URL`):
//! what a forge may cause and what it may not, and that no key, token or hook secret comes back in
//! an answer, a page or the audit log. The encryption key is read once per process, so the tests
//! that store something run again in a child process that has one.

use hmac::{Hmac, KeyInit, Mac};
use reqwest::{Client, StatusCode, redirect::Policy};
use serde_json::{Value, json};
use sha2::Sha256;

const TOKEN: &str = "test-token-0123456789";
const GIT_TOKEN: &str = "ghp_gittest0123456789secret";
const KEY_FILE: &str = "ENGINE_SECRET_KEY_FILE";
const HOOKS: &str = "https://hooks.example.com";

/// True in a process with an encryption key; else runs `test` in one and returns false.
fn with_key(test: &str) -> bool {
    if std::env::var_os(KEY_FILE).is_some() {
        return true;
    }
    if std::env::var_os("ENGINE_TEST_DATABASE_URL").is_none() {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return false;
    }
    use std::os::unix::fs::PermissionsExt;
    let file = std::env::temp_dir().join(format!("engine-git-{:x}", nonce()));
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
}

async fn setup() -> Option<Env> {
    let url = std::env::var("ENGINE_TEST_DATABASE_URL").ok()?;
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    let state = api::AppState::new(&url, TOKEN, false)
        .unwrap()
        .with_node_capacity(None, None)
        .with_hook_url(HOOKS)
        .unwrap();
    let mut bases = Vec::new();
    let mut listeners = Vec::new();
    for _ in 0..3 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        bases.push(listener.local_addr().unwrap().to_string());
        listeners.push(listener);
    }
    let mut listeners = listeners.into_iter();
    let (one, two, three) =
        (listeners.next().unwrap(), listeners.next().unwrap(), listeners.next().unwrap());
    let router = api::router(state.clone());
    tokio::spawn(async move { axum::serve(one, router).await.unwrap() });
    let settings = api::admin::settings(&bases[1], None).unwrap();
    let router = api::admin::router(state.clone(), &settings);
    tokio::spawn(async move { axum::serve(two, router).await.unwrap() });
    let router = api::hooks::router(state).unwrap();
    tokio::spawn(async move { axum::serve(three, router).await.unwrap() });
    Some(Env {
        db,
        http: Client::builder().redirect(Policy::none()).build().unwrap(),
        api: format!("http://{}", bases[0]),
        ui: format!("http://{}", bases[1]),
        hooks: format!("http://{}", bases[2]),
    })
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

    /// A workload reading `url`; its id.
    async fn make(&self, url: &str) -> String {
        let id = format!("g{:x}", nonce());
        let body = json!({"id": id, "port": 3000,
                          "source": {"kind": "git", "url": url, "ref": "main"}});
        let (status, text) = self.call("POST", "/v1/workloads", body).await;
        assert_eq!(status, StatusCode::CREATED, "{text}");
        id
    }

    async fn git(&self, method: &str, id: &str, path: &str, body: Value) -> (StatusCode, Value) {
        self.call(method, &format!("/v1/workloads/{id}/git{path}"), body).await
    }

    /// Turns deploy on push on; the secret.
    async fn push_on(&self, id: &str) -> String {
        let (status, made) = self.git("PUT", id, "/push", json!({"enabled": true})).await;
        assert_eq!(status, StatusCode::OK, "{made}");
        assert_eq!(made["url"], format!("{HOOKS}/hooks/{id}"));
        made["secret"].as_str().unwrap().to_owned()
    }

    async fn hook(&self, id: &str, headers: &[(&str, &str)], body: &str) -> (StatusCode, String) {
        let mut request = self.http.post(format!("{}/hooks/{id}", self.hooks));
        // Every call from an address of its own: the per-caller limit has its own test.
        let n = nonce();
        request = request.header(
            "X-Forwarded-For",
            format!("10.{}.{}.{}", n % 251, n / 251 % 251, n / 63001 % 251),
        );
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let response = request.body(body.to_owned()).send().await.unwrap();
        (response.status(), response.text().await.unwrap())
    }

    /// A push as GitHub sends it, signed with `secret`; the `result` of the answer.
    async fn push(&self, id: &str, secret: &str, delivery: &str, body: &Value) -> String {
        let body = body.to_string();
        let signature = format!("sha256={}", sign(secret, &body));
        let headers = [
            ("X-GitHub-Event", "push"),
            ("X-GitHub-Delivery", delivery),
            ("X-Hub-Signature-256", signature.as_str()),
        ];
        let (_, text) = self.hook(id, &headers, &body).await;
        let answer: Value = serde_json::from_str(&text).unwrap_or(json!({ "result": text }));
        answer["result"].as_str().unwrap().to_owned()
    }

    async fn releases(&self, id: &str) -> i64 {
        let sql = "SELECT count(*) FROM engine.releases WHERE workload_id = $1";
        self.db.query_one(sql, &[&id]).await.unwrap().get(0)
    }

    /// Everything the database holds about a workload, and its audit rows, as text.
    async fn stored(&self, id: &str) -> String {
        let sql = "SELECT concat(
            (SELECT string_agg(a::text, ' ') FROM engine.audit_log a WHERE workload_id = $1),
            (SELECT string_agg(g::text, ' ') FROM engine.git_access g WHERE workload_id = $1),
            (SELECT string_agg(p::text, ' ') FROM engine.push_deploy p WHERE workload_id = $1),
            (SELECT string_agg(d::text, ' ') FROM engine.push_deliveries d WHERE workload_id = $1),
            (SELECT string_agg(r::text, ' ') FROM engine.releases r WHERE workload_id = $1))";
        self.db.query_one(sql, &[&id]).await.unwrap().get(0)
    }

    /// `(cookie, csrf)` of an admin session.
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

/// A push of one commit to `git_ref`; every call is another commit.
fn pushed(git_ref: &str) -> Value {
    let after = format!("{:040x}", nonce());
    json!({"ref": git_ref, "before": "1".repeat(40), "after": after,
           "repository": {"default_branch": "main"},
           "commits": [{"id": after, "message": "change", "modified": ["apps/web/a.ts"]}]})
}

const PUBLIC: &str = "https://github.com/o/app.git";

#[tokio::test]
async fn without_an_encryption_key_nothing_is_stored() {
    if std::env::var_os(KEY_FILE).is_some() {
        return;
    }
    let Some(env) = setup().await else { return };
    let id = env.make(PUBLIC).await;
    for (method, path, body) in [
        ("PUT", "/key", Value::Null),
        ("PUT", "/token", json!({"token": GIT_TOKEN})),
        ("PUT", "/push", json!({"enabled": true})),
    ] {
        let (status, text) = env.git(method, &id, path, body).await;
        assert_eq!(status, StatusCode::CONFLICT, "{path}");
        assert!(text.to_string().contains("ENGINE_SECRET_KEY_FILE"), "{text}");
        assert!(!text.to_string().contains(GIT_TOKEN));
    }
    let (_, view) = env.git("GET", &id, "", Value::Null).await;
    assert_eq!(
        (&view["can_store"], &view["key"], &view["token"]),
        (&json!(false), &Value::Null, &Value::Null)
    );
    let session = env.session().await;
    let page = env.page(&format!("/workloads/{id}?tab=git"), &session.0).await;
    assert!(page.contains("21. adımını"), "says what to do");
    env.call("DELETE", &format!("/v1/workloads/{id}"), Value::Null).await;
}

#[tokio::test]
async fn an_ssh_address_carries_no_option_and_the_short_form_is_accepted() {
    let Some(env) = setup().await else { return };
    let id = env.make("git@github.com:o/app.git").await;
    let (_, found) = env.call("GET", &format!("/v1/workloads/{id}"), Value::Null).await;
    assert_eq!(found["source"]["url"], "ssh://git@github.com/o/app.git");
    for url in [
        "ssh://-oProxyCommand=id/o/app.git",
        "ssh://git@-oProxyCommand=id/o/app.git",
        "ssh://-oProxyCommand=id@github.com/o/app.git",
        "ssh://git@github.com/-o/../app.git;id",
        "ssh://git:pw@github.com/o/app.git",
        "git@github.com:-oProxyCommand=x y",
        "ext::sh -c id",
    ] {
        let body = json!({"source": {"kind": "git", "url": url}});
        let (status, _) = env.call("PATCH", &format!("/v1/workloads/{id}"), body).await;
        assert!(status.is_client_error(), "{url}: {status}");
    }
    // An inner address is refused before anything connects, as for https.
    for url in ["ssh://git@127.0.0.1/o/app.git", "ssh://git@[::1]/a.git", "https://10.0.0.1/a.git"]
    {
        let body = json!({"source": {"kind": "git", "url": url}});
        let (saved, _) = env.call("PATCH", &format!("/v1/workloads/{id}"), body).await;
        assert!(saved.is_success(), "{url}");
        let ask = if url.starts_with("ssh") { "/scan" } else { "/test" };
        let (status, text) = env.git("POST", &id, ask, Value::Null).await;
        assert_eq!(status, StatusCode::CONFLICT, "{url}");
        assert!(text.to_string().contains("private or reserved"), "{url}: {text}");
    }
    env.call("DELETE", &format!("/v1/workloads/{id}"), Value::Null).await;
}

#[tokio::test]
async fn access_belongs_to_one_workload_and_one_host_and_never_comes_back() {
    if !with_key("access_belongs_to_one_workload_and_one_host_and_never_comes_back") {
        return;
    }
    let env = setup().await.unwrap();
    let (id, other) = (env.make(PUBLIC).await, env.make(PUBLIC).await);
    let session = env.session().await;

    let (status, body) = env.git("PUT", &id, "/token", json!({"token": "a b"})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!body.to_string().contains("a b"));
    let (status, body) = env.git("PUT", &id, "/token", json!({"token": GIT_TOKEN})).await;
    assert_eq!((status, body), (StatusCode::NO_CONTENT, json!("")));
    let (_, view) = env.git("GET", &id, "", Value::Null).await;
    assert_eq!((&view["ready"], &view["token"]["host"]), (&json!(true), &json!("github.com:443")));
    assert_eq!(env.git("GET", &other, "", Value::Null).await.1["token"], Value::Null);

    // Another host does not get it, and the page says so.
    let moved = json!({"source": {"kind": "git", "url": "https://gitlab.com/o/app.git"}});
    env.call("PATCH", &format!("/v1/workloads/{id}"), moved).await;
    let (_, view) = env.git("GET", &id, "", Value::Null).await;
    assert_eq!(view["ready"], false);
    let page = env.page(&format!("/workloads/{id}?tab=git"), &session.0).await;
    assert!(page.contains("Kayıtlı erişim anahtarı github.com için") && !page.contains(GIT_TOKEN));

    // An ssh address: the public half is shown, the private one is not in any answer.
    let ssh = json!({"source": {"kind": "git", "url": "git@git.example.com:o/app.git"}});
    env.call("PATCH", &format!("/v1/workloads/{id}"), ssh).await;
    let token = env.git("PUT", &id, "/token", json!({"token": GIT_TOKEN})).await;
    assert_eq!(token.0, StatusCode::BAD_REQUEST, "no token for ssh");
    let (_, made) = env.git("PUT", &id, "/key", Value::Null).await;
    let public = made["public_key"].as_str().unwrap().to_owned();
    assert!(public.starts_with("ssh-ed25519 ") && !made.to_string().contains("PRIVATE"));
    let (_, view) = env.git("GET", &id, "", Value::Null).await;
    assert_eq!((&view["ready"], &view["key"]["host_known"]), (&json!(false), &json!(false)));
    let bad = json!({"host_key": "ssh-ed25519 x\nProxyCommand id"});
    assert_eq!(env.git("PUT", &id, "/host-key", bad).await.0, StatusCode::BAD_REQUEST);
    let key = public.split(' ').take(2).collect::<Vec<_>>().join(" ");
    let trusted = env.git("PUT", &id, "/host-key", json!({"host_key": key})).await;
    assert_eq!(trusted.0, StatusCode::NO_CONTENT, "{}", trusted.1);
    let (_, view) = env.git("GET", &id, "", Value::Null).await;
    assert_eq!(view["ready"], true);
    assert!(view["key"]["host_fingerprint"].as_str().unwrap().starts_with("SHA256:"));
    let page = env.page(&format!("/workloads/{id}?tab=git"), &session.0).await;
    assert!(page.contains(&public[..60]) && !page.contains("PRIVATE"));

    let stored = env.stored(&id).await;
    assert!(!stored.contains(GIT_TOKEN) && !stored.contains("PRIVATE"), "{stored}");
    // The sealed value is bound to its workload: copied to another one it cannot be opened.
    let copy = "INSERT INTO engine.git_access SELECT $2, kind, secret, public_key, host, host_key
                FROM engine.git_access WHERE workload_id = $1 AND kind = 'ssh'";
    env.db.execute(copy, &[&id, &other]).await.unwrap();
    assert!(
        contract::git::credential(&env.db, &other, contract::git::Kind::Ssh, "github.com:22")
            .await
            .is_err()
    );
    assert_eq!(env.git("DELETE", &id, "/key", Value::Null).await.0, StatusCode::NO_CONTENT);
    assert_eq!(env.git("DELETE", &id, "/key", Value::Null).await.0, StatusCode::NOT_FOUND);
    for id in [id, other] {
        env.call("DELETE", &format!("/v1/workloads/{id}"), Value::Null).await;
    }
}

#[tokio::test]
async fn only_a_signed_new_push_to_the_branch_is_built() {
    if !with_key("only_a_signed_new_push_to_the_branch_is_built") {
        return;
    }
    let env = setup().await.unwrap();
    let (id, other) = (env.make(PUBLIC).await, env.make(PUBLIC).await);
    let off = env.make(PUBLIC).await;
    let (secret, foreign) = (env.push_on(&id).await, env.push_on(&other).await);
    let main = pushed("refs/heads/main");

    // Unknown, switched off, unsigned, wrongly signed, signed for another workload: one answer.
    let body = main.to_string();
    let (good, bad) =
        (format!("sha256={}", sign(&secret, &body)), format!("sha256={}", sign(&foreign, &body)));
    let mut answers = Vec::new();
    for (target, signature) in [
        ("no-such-workload", good.as_str()),
        ("..%2Fx", good.as_str()),
        (off.as_str(), good.as_str()),
        (id.as_str(), bad.as_str()),
        (id.as_str(), "sha256=00"),
        (id.as_str(), ""),
    ] {
        let headers = [("X-GitHub-Event", "push"), ("X-Hub-Signature-256", signature)];
        answers.push(env.hook(target, &headers, &body).await);
    }
    answers.push(env.hook(&id, &[("X-GitHub-Event", "push")], &body).await);
    answers.push(
        env.hook(&id, &[("X-Gitlab-Event", "Push Hook"), ("X-Gitlab-Token", &foreign)], &body)
            .await,
    );
    assert!(
        answers.iter().all(|a| *a == (StatusCode::UNAUTHORIZED, "refused".into())),
        "{answers:?}"
    );
    assert_eq!(env.releases(&id).await, 0);

    // The real one deploys once; the same request is a repeat, under any delivery id.
    assert_eq!(env.push(&id, &secret, "d-1", &main).await, "deployed");
    assert_eq!(env.push(&id, &secret, "d-1", &main).await, "duplicate");
    assert_eq!(env.push(&id, &secret, "d-2", &main).await, "duplicate");
    assert_eq!(env.push(&id, &secret, "d-1", &pushed("refs/heads/main")).await, "duplicate");
    assert_eq!(env.releases(&id).await, 1);
    assert_eq!(env.push(&other, &foreign, "d-1", &main).await, "deployed", "ids are per workload");

    for (git_ref, result) in [
        ("refs/heads/dev", "other_branch"),
        ("refs/heads/main2", "other_branch"),
        ("refs/tags/v1", "tag"),
    ] {
        assert_eq!(env.push(&id, &secret, git_ref, &pushed(git_ref)).await, result);
    }
    let mut deleted = pushed("refs/heads/main");
    deleted["after"] = json!("0".repeat(40));
    assert_eq!(env.push(&id, &secret, "del", &deleted).await, "deleted");
    let mut skipped = pushed("refs/heads/main");
    skipped["commits"][0]["message"] = json!("docs [skip ci]");
    assert_eq!(env.push(&id, &secret, "skip", &skipped).await, "skip_marker");
    assert_eq!(env.releases(&id).await, 1);

    // GitLab and Gitea.
    let body = pushed("refs/heads/main").to_string();
    let headers = [("X-Gitlab-Event", "Push Hook"), ("X-Gitlab-Token", &secret)];
    assert_eq!(env.hook(&id, &headers, &body).await.0, StatusCode::ACCEPTED);
    let body = pushed("refs/heads/main").to_string();
    let signature = sign(&secret, &body);
    let headers = [("X-Gitea-Event", "push"), ("X-Gitea-Signature", signature.as_str())];
    assert_eq!(env.hook(&id, &headers, &body).await.0, StatusCode::ACCEPTED);

    // Watch paths, a stopped workload, switched off.
    let watch = |paths: Value| env.git("PUT", &id, "/push", json!({ "watch_paths": paths }));
    assert_eq!(watch(json!(["../x"])).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(watch(json!(["apps/api/**"])).await.0, StatusCode::OK);
    assert_eq!(env.push(&id, &secret, "w1", &pushed("refs/heads/main")).await, "watch_paths");
    watch(json!(["apps/web/**"])).await;
    assert_eq!(env.push(&id, &secret, "w2", &pushed("refs/heads/main")).await, "deployed");
    env.call("PATCH", &format!("/v1/workloads/{id}"), json!({"replicas": 0})).await;
    assert_eq!(env.push(&id, &secret, "s1", &pushed("refs/heads/main")).await, "stopped");
    env.call("PATCH", &format!("/v1/workloads/{id}"), json!({"replicas": 1})).await;

    // Rotation ends the old secret; the new one is not in any later answer.
    let (_, made) = env.git("POST", &id, "/push/rotate", Value::Null).await;
    let fresh = made["secret"].as_str().unwrap().to_owned();
    assert_eq!(env.push(&id, &secret, "r1", &pushed("refs/heads/main")).await, "refused");
    assert_eq!(env.push(&id, &fresh, "r2", &pushed("refs/heads/main")).await, "deployed");
    let (_, view) = env.git("GET", &id, "", Value::Null).await;
    assert_eq!(view["push"]["deliveries"][0]["result"], "deployed");
    assert!(view["push"]["last_refused_at"].is_string());
    let again = env.git("PUT", &id, "/push", json!({"enabled": true})).await.1;
    assert_eq!(again["secret"], Value::Null, "shown once");
    let everything = format!("{view} {again} {}", env.stored(&id).await);
    assert!(!everything.contains(&fresh) && !everything.contains(&secret));
    assert!(everything.contains("push-hook"), "deployed pushes are audited");

    env.git("PUT", &id, "/push", json!({"enabled": false})).await;
    assert_eq!(env.push(&id, &fresh, "o1", &pushed("refs/heads/main")).await, "refused");
    for id in [id, other, off] {
        env.call("DELETE", &format!("/v1/workloads/{id}"), Value::Null).await;
    }
}

#[tokio::test]
async fn a_rollback_holds_pushes_back_until_someone_resumes() {
    if !with_key("a_rollback_holds_pushes_back_until_someone_resumes") {
        return;
    }
    let env = setup().await.unwrap();
    let id = env.make(PUBLIC).await;
    let session = env.session().await;
    // The secret is on the page that turned it on, and on no other.
    let (status, page) = env.press(&format!("/workloads/{id}/git/push-on"), &session, "").await;
    assert_eq!(status, StatusCode::OK);
    let from = page.find("enh_").unwrap();
    let secret: String = page[from..].chars().take_while(|c| *c != '<').collect();
    assert!(page.contains(&format!("{HOOKS}/hooks/{id}")));
    let tab = format!("/workloads/{id}?tab=git");
    assert!(!env.page(&tab, &session.0).await.contains(&secret));

    let made = "INSERT INTO engine.releases (workload_id, status, image, finished_at)
                VALUES ($1, 'superseded', 'img:1', now()) RETURNING id";
    let first: i64 = env.db.query_one(made, &[&id]).await.unwrap().get(0);
    let second: i64 = env.db.query_one(made, &[&id]).await.unwrap().get(0);
    let current = "UPDATE engine.workloads SET current_release = $2 WHERE id = $1";
    env.db.execute(current, &[&id, &second]).await.unwrap();
    let path = format!("/v1/workloads/{id}/rollback");
    let (status, text) = env.call("POST", &path, json!({ "release": first })).await;
    assert!(status.is_success(), "{status} {text}");

    let held = pushed("refs/heads/main");
    assert_eq!(env.push(&id, &secret, "p1", &held).await, "paused");
    assert_eq!(env.push(&id, &secret, "p1", &held).await, "paused");
    let page = env.page(&format!("/workloads/{id}?tab=deployments"), &session.0).await;
    assert!(page.contains("Otomatik yayın duraklatıldı") && page.contains("/git/resume"));
    let (status, _) = env.press(&format!("/workloads/{id}/git/resume"), &session, "").await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert!(!env.page(&tab, &session.0).await.contains("Otomatik yayın duraklatıldı"));
    assert_eq!(env.push(&id, &secret, "p2", &pushed("refs/heads/main")).await, "deployed");
    // The held one, sent again by the forge, is deployed now, and only once.
    assert_eq!(env.push(&id, &secret, "p1", &held).await, "deployed");
    assert_eq!(env.push(&id, &secret, "p1", &held).await, "duplicate");
    assert_eq!(env.push(&id, &secret, "p3", &held).await, "duplicate");
    // A held one does not open the way for a deployed one that shares its id or its body.
    let path = format!("/v1/workloads/{id}");
    env.call("PATCH", &path, json!({"replicas": 0})).await;
    assert_eq!(env.push(&id, &secret, "s1", &pushed("refs/heads/main")).await, "stopped");
    env.call("PATCH", &path, json!({"replicas": 1})).await;
    assert_eq!(env.push(&id, &secret, "s1", &held).await, "duplicate");
    let rows = "SELECT string_agg(delivery || '=' || result, ' ' ORDER BY delivery)
                FROM engine.push_deliveries WHERE workload_id = $1";
    let rows: String = env.db.query_one(rows, &[&id]).await.unwrap().get(0);
    assert_eq!(rows, "p1=deployed p2=deployed s1=stopped");
    env.call("DELETE", &format!("/v1/workloads/{id}"), Value::Null).await;
}

#[tokio::test]
async fn a_secret_that_does_not_open_answers_like_an_unknown_workload() {
    if !with_key("a_secret_that_does_not_open_answers_like_an_unknown_workload") {
        return;
    }
    let env = setup().await.unwrap();
    let (id, other) = (env.make(PUBLIC).await, env.make(PUBLIC).await);
    let secret = env.push_on(&id).await;
    env.push_on(&other).await;
    // Sealed for another workload, as good as sealed with another key.
    let swap = "UPDATE engine.push_deploy SET secret = (SELECT secret FROM engine.push_deploy
                WHERE workload_id = $2) WHERE workload_id = $1";
    env.db.execute(swap, &[&id, &other]).await.unwrap();
    let body = pushed("refs/heads/main").to_string();
    let signature = format!("sha256={}", sign(&secret, &body));
    let headers = [("X-GitHub-Event", "push"), ("X-Hub-Signature-256", signature.as_str())];
    let unknown = env.hook("no-such-workload", &headers, &body).await;
    assert_eq!(unknown, (StatusCode::UNAUTHORIZED, "refused".into()));
    assert_eq!(env.hook(&id, &headers, &body).await, unknown);
    for id in [id, other] {
        env.call("DELETE", &format!("/v1/workloads/{id}"), Value::Null).await;
    }
}

/// Bodies that never end: the connection is open and the headers are sent, nothing follows.
#[tokio::test]
async fn unfinished_calls_of_one_address_do_not_hold_up_another() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let Some(env) = setup().await else { return };
    let address = env.hooks.trim_start_matches("http://").to_owned();
    let open = async |from: &str, signature: &str| {
        let mut stream = tokio::net::TcpStream::connect(&address).await.unwrap();
        let head = format!(
            "POST /hooks/a HTTP/1.1\r\nHost: x\r\nX-Forwarded-For: {from}\r\n{signature}\
             Content-Length: 900000\r\n\r\n"
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        stream
    };
    // Without a signature the answer comes although the body does not.
    let mut unsigned = open("203.0.113.1", "").await;
    let mut answer = [0; 12];
    let read = unsigned.read_exact(&mut answer);
    tokio::time::timeout(std::time::Duration::from_secs(3), read).await.unwrap().unwrap();
    assert_eq!(&answer, b"HTTP/1.1 401");

    let mut waiting = Vec::new();
    for _ in 0..25 {
        waiting.push(open("203.0.113.2", "X-Hub-Signature-256: sha256=00\r\n").await);
    }
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let started = std::time::Instant::now();
    let other = env.hook("a", &[("X-Hub-Signature-256", "sha256=00")], "{}").await;
    assert_eq!(other.0, StatusCode::UNAUTHORIZED);
    assert!(started.elapsed() < std::time::Duration::from_secs(2));
}

/// Six unknown addresses, each with two unfinished bodies of almost 1 MiB.
#[tokio::test]
async fn bodies_of_unknown_addresses_leave_a_forge_its_memory() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    if !with_key("bodies_of_unknown_addresses_leave_a_forge_its_memory") {
        return;
    }
    let env = setup().await.unwrap();
    let id = env.make(PUBLIC).await;
    let secret = env.push_on(&id).await;
    let address = env.hooks.trim_start_matches("http://").to_owned();
    let push = async || {
        let mut body = pushed("refs/heads/main");
        body["commits"][0]["message"] = json!("x".repeat(100_000));
        let body = body.to_string();
        let request = env
            .http
            .post(format!("{}/hooks/{id}", env.hooks))
            .header("X-Forwarded-For", "192.0.2.1")
            .header("X-GitHub-Event", "push")
            .header("X-Hub-Signature-256", format!("sha256={}", sign(&secret, &body)));
        request.body(body).send().await.unwrap().status()
    };
    assert_eq!(push().await, StatusCode::ACCEPTED, "now a known forge");

    let mut open = Vec::new();
    for n in 0..12 {
        let mut stream = tokio::net::TcpStream::connect(&address).await.unwrap();
        let head = format!(
            "POST /hooks/{id} HTTP/1.1\r\nHost: x\r\nX-Forwarded-For: 203.0.113.{}\r\n\
             X-Hub-Signature-256: sha256=00\r\nContent-Length: 1048576\r\n\r\n",
            n / 2
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        // Refused ones are closed while they still send.
        let _ = stream.write_all(&vec![b'x'; 1_048_000]).await;
        open.push(stream);
    }
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    assert_eq!(push().await, StatusCode::ACCEPTED);
    // The attack did fill the memory of the unknown ones.
    let mut full = 0;
    for stream in &mut open {
        let mut answer = [0; 12];
        let read = stream.read_exact(&mut answer);
        let wait = std::time::Duration::from_millis(50);
        full += usize::from(tokio::time::timeout(wait, read).await.is_ok());
    }
    assert!(full >= 6, "{full}");
    env.call("DELETE", &format!("/v1/workloads/{id}"), Value::Null).await;
}

#[tokio::test]
async fn the_hook_listener_serves_nothing_else_and_limits_what_it_reads() {
    let Some(env) = setup().await else { return };
    for path in ["/", "/v1/workloads", "/status", "/login", "/hooks", "/hooks/a/b"] {
        let request = env.http.get(format!("{}{path}", env.hooks)).bearer_auth(TOKEN);
        assert_eq!(request.send().await.unwrap().status(), StatusCode::NOT_FOUND, "{path}");
    }
    let get = env.http.get(format!("{}/hooks/a", env.hooks)).send().await.unwrap();
    assert_eq!(get.status(), StatusCode::METHOD_NOT_ALLOWED);
    let large = "x".repeat((1 << 20) + 1);
    let wrong = [("X-Hub-Signature-256", "sha256=00")];
    assert_eq!(env.hook("a", &wrong, &large).await.0, StatusCode::PAYLOAD_TOO_LARGE);
    let call = async |from: String, signature: Option<&str>| {
        let mut request = env.http.post(format!("{}/hooks/a", env.hooks)).body("{}");
        request = request.header("X-Forwarded-For", from);
        if let Some(signature) = signature {
            request = request.header("X-Hub-Signature-256", signature);
        }
        request.send().await.unwrap().status()
    };
    // Any number of calls without a signature uses nothing up; wrong ones end at 30 a minute, also
    // from many addresses of one IPv6 line, and another line is not affected.
    let line = |n: u32| format!("2001:db8:0:1::{n:x}");
    for n in 0..40 {
        assert_eq!(call(line(n), None).await, StatusCode::UNAUTHORIZED);
    }
    let mut answers = Vec::new();
    for n in 0..31 {
        answers.push(call(line(n), Some("sha256=00")).await);
    }
    assert!(answers[..30].iter().all(|status| *status == StatusCode::UNAUTHORIZED));
    assert_eq!(answers[30], StatusCode::TOO_MANY_REQUESTS);
    let other = call("2001:db8:0:2::1".into(), Some("sha256=00")).await;
    assert_eq!(other, StatusCode::UNAUTHORIZED);
    // The hook path is not served by the API listener.
    let api = env.http.post(format!("{}/hooks/a", env.api)).bearer_auth(TOKEN).send().await;
    assert_eq!(api.unwrap().status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_branch_list_asks_only_allowed_addresses() {
    let Some(env) = setup().await else { return };
    let session = env.session().await;
    let ask = |fields: &'static str| env.press("/git/branches", &session, fields);
    for fields in ["", "&url=http%3A%2F%2F127.0.0.1%3A1%2Fa.git", "&url=--upload-pack%3Did"] {
        let (status, text) = ask(fields).await;
        assert_eq!(status, StatusCode::OK);
        assert!(text.contains("\"error\""), "{fields}: {text}");
    }
    let wrong = (session.0.clone(), "0".repeat(64));
    assert_eq!(env.press("/git/branches", &wrong, "").await.0, StatusCode::FORBIDDEN);
}
