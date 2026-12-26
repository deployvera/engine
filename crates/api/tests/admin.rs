// SPDX-License-Identifier: FSL-1.1-ALv2
//! The admin UI against a real Postgres (`ENGINE_TEST_DATABASE_URL`; CI sets it): sign-in,
//! `Host`/`Origin` checks, escaping, that no environment value ever reaches a page, the failed-login
//! tarpit and its aggregated audit rows, and CSRF tokens.
//!
//! Tests run in parallel against one database, so each one that fails logins does so from a source
//! address of its own (`127.0.0.N`, all of them loopback on Linux) and with a token of its own
//! (a `deploy`-only token: refused with 403 under its own name), which keeps their audit rows apart.

use reqwest::{Client, Response, StatusCode, redirect::Policy};
use serde_json::{Value, json};
use std::net::IpAddr;
use std::time::{Duration, Instant};

const TOKEN: &str = "test-token-0123456789";
const XSS: &str = "<script>alert(1)</script>";
const ENV_VALUE: &str = "s3cr3t-env-value-xyz";
const BUILD_VALUE: &str = "tok-build-secret-xyz";

struct Ui {
    base: String,
    authority: String,
    http: Client,
}

impl Ui {
    async fn get(&self, path: &str, cookie: Option<&str>) -> Response {
        let mut request = self.http.get(format!("{}{path}", self.base));
        if let Some(cookie) = cookie {
            request = request.header("Cookie", cookie);
        }
        request.send().await.unwrap()
    }

    async fn post(&self, path: &str, body: &str, extra: &[(&str, &str)]) -> Response {
        let mut request = self
            .http
            .post(format!("{}{path}", self.base))
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(body.to_owned());
        for (name, value) in extra {
            request = request.header(*name, *value);
        }
        request.send().await.unwrap()
    }

    /// The same server, reached from another source address.
    fn via(&self, source: &str) -> Ui {
        let address: IpAddr = source.parse().unwrap();
        let http = Client::builder().redirect(Policy::none()).local_address(address).build();
        Ui { base: self.base.clone(), authority: self.authority.clone(), http: http.unwrap() }
    }

    async fn login(&self, token: &str) -> Response {
        self.post("/login", &format!("token={token}"), &[]).await
    }

    /// `engine_admin=<id>` from a successful login.
    async fn session(&self, token: &str) -> String {
        let response = self.login(token).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        cookie_pair(&response)
    }
}

fn cookie_pair(response: &Response) -> String {
    let header = response.headers()["set-cookie"].to_str().unwrap();
    header.split(';').next().unwrap().to_owned()
}

/// Starts the public API (to set data up) and the admin UI on loopback ports.
async fn start(url: &str) -> (String, Ui) {
    start_protecting(url, Vec::new()).await
}

async fn start_protecting(url: &str, protected: Vec<String>) -> (String, Ui) {
    let state = api::AppState::new(url, TOKEN, true).unwrap().with_node_capacity(None, None);
    let public = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let public_base = format!("http://{}", public.local_addr().unwrap());
    let router = api::router(state.clone());
    tokio::spawn(async move { axum::serve(public, router).await.unwrap() });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let authority = listener.local_addr().unwrap().to_string();
    let settings =
        api::admin::settings(&authority, None).unwrap().with_protected_resources(protected);
    let router = api::admin::router(state, &settings);
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let http = Client::builder().redirect(Policy::none()).build().unwrap();
    (public_base, Ui { base: format!("http://{authority}"), authority, http })
}

async fn api_call(
    http: &Client,
    base: &str,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let method = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
    let mut request = http.request(method, format!("{base}{path}")).bearer_auth(TOKEN);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.unwrap();
    let status = response.status();
    let text = response.text().await.unwrap();
    (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
}

/// The hidden `csrf` field of a signed-in page.
fn csrf_of(page: &str) -> String {
    let marker = "name=\"csrf\" value=\"";
    let from = page.find(marker).expect("a signed-in page carries the csrf field") + marker.len();
    page[from..].split('"').next().unwrap().to_owned()
}

async fn make_token(http: &Client, public: &str, name: &str, scopes: Value) -> Value {
    let body = json!({"name": name, "scopes": scopes});
    api_call(http, public, "POST", "/v1/tokens", Some(body)).await.1
}

fn nonce() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
}

async fn rows_of(db: &tokio_postgres::Client, actor: &str, status: i32) -> i64 {
    let query = "SELECT count(*) FROM engine.audit_log WHERE actor = $1 AND status = $2";
    db.query_one(query, &[&actor, &status]).await.unwrap().get(0)
}

async fn rows_at(db: &tokio_postgres::Client, path: &str) -> i64 {
    let query = "SELECT count(*) FROM engine.audit_log WHERE path = $1";
    db.query_one(query, &[&path]).await.unwrap().get(0)
}

async fn audit_rows(db: &tokio_postgres::Client, actor: &str, status: i32) -> i64 {
    let row = db
        .query_one(
            "SELECT count(*) FROM engine.audit_log
             WHERE actor = $1 AND method = 'POST' AND path = '/login' AND status = $2",
            &[&actor, &status],
        )
        .await
        .unwrap();
    row.get(0)
}

#[tokio::test]
async fn sign_in_checks_host_origin_and_scope_and_pages_never_leak() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    let (public, ui) = start(&url).await;

    // Nothing but the admin pages exists here, and the pages need a session.
    let anonymous = ui.get("/", None).await;
    assert_eq!(anonymous.status(), StatusCode::SEE_OTHER);
    assert_eq!(anonymous.headers()["location"], "/login");
    for path in [
        "/v1/status",
        "/v1/info",
        "/healthz",
        "/workloads",
        "/workloads/x",
        "/status",
        "/static/canvas.js",
        "/static/topology-layout.js",
    ] {
        let response = ui.get(path, None).await;
        assert!(
            response.status() == StatusCode::NOT_FOUND
                || response.status() == StatusCode::SEE_OTHER,
            "{path} -> {}",
            response.status()
        );
        assert_ne!(response.status(), StatusCode::OK, "{path}");
    }
    assert_eq!(ui.get("/v1/status", None).await.status(), StatusCode::NOT_FOUND);
    // ... and the public listener has no admin page.
    let public_http = Client::new();
    for path in ["/login", "/workloads", "/static/canvas.js"] {
        let response = public_http.get(format!("{public}{path}")).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path} on the public listener");
    }

    // Security headers on every kind of answer.
    for response in [ui.get("/login", None).await, anonymous] {
        let h = response.headers();
        assert_eq!(
            h["content-security-policy"],
            "default-src 'none'; script-src 'self'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'; connect-src 'self'; img-src 'self'"
        );
        assert_eq!(h["x-content-type-options"], "nosniff");
        assert_eq!(h["referrer-policy"], "same-origin");
        assert_eq!(h["cache-control"], "no-store");
        assert_eq!(h["x-frame-options"], "DENY");
    }

    // The favicon is the one asset without a session, linked from the sign-in page.
    let icon = ui.get("/favicon.svg", None).await;
    assert_eq!(icon.status(), StatusCode::OK);
    assert_eq!(icon.headers()["content-type"], "image/svg+xml");
    assert!(ui.get("/login", None).await.text().await.unwrap().contains("href=\"/favicon.svg\""));

    // A wrong Host (DNS rebinding) and a foreign Origin are refused before anything else.
    let rebound =
        ui.http.get(format!("{}/login", ui.base)).header("Host", "evil.example").send().await;
    let rebound = rebound.unwrap();
    assert_eq!(rebound.status(), StatusCode::MISDIRECTED_REQUEST);
    assert!(rebound.headers().contains_key("content-security-policy"));
    let before_refused = audit_rows(&db, "bootstrap", 303).await;
    let foreign =
        ui.post("/login", &format!("token={TOKEN}"), &[("Origin", "http://evil.example")]).await;
    assert_eq!(foreign.status(), StatusCode::FORBIDDEN);
    assert!(foreign.headers().get("set-cookie").is_none());
    assert_eq!(audit_rows(&db, "bootstrap", 303).await, before_refused, "refused before any login");
    let own_origin = format!("http://{}", ui.authority);
    let same = ui.post("/login", "token=nope", &[("Origin", own_origin.as_str())]).await;
    assert_eq!(same.status(), StatusCode::UNAUTHORIZED, "an own Origin passes the check");

    // A wrong token is refused, audited by name "anonymous", and never written down. (From a
    // source of its own: the failure above already opened the audit window of the first one.)
    let wrong = "nope-secret-token-value";
    let before = audit_rows(&db, "anonymous", 401).await;
    let refused = ui.via("127.0.0.2").login(wrong).await;
    assert_eq!(refused.status(), StatusCode::UNAUTHORIZED);
    assert!(refused.headers().get("set-cookie").is_none());
    assert_eq!(audit_rows(&db, "anonymous", 401).await, before + 1);
    let leaked = db
        .query_one(
            "SELECT count(*) FROM engine.audit_log WHERE actor LIKE $1 OR path LIKE $1",
            &[&format!("%{wrong}%")],
        )
        .await
        .unwrap();
    assert_eq!(leaked.get::<_, i64>(0), 0);
    let body = refused.text().await.unwrap();
    assert!(!body.contains(wrong));

    // A correct token sets the cookie.
    let ok_before = audit_rows(&db, "bootstrap", 303).await;
    let signed_in = ui.login(TOKEN).await;
    assert_eq!(signed_in.status(), StatusCode::SEE_OTHER);
    assert_eq!(signed_in.headers()["location"], "/suan");
    let set_cookie = signed_in.headers()["set-cookie"].to_str().unwrap().to_owned();
    assert!(set_cookie.starts_with("engine_admin="), "{set_cookie}");
    for attribute in ["HttpOnly", "SameSite=Strict", "Path=/", "Max-Age=28800"] {
        assert!(set_cookie.contains(attribute), "{attribute} missing in {set_cookie}");
    }
    assert!(!set_cookie.contains(TOKEN));
    let cookie = cookie_pair(&signed_in);
    assert_eq!(cookie.len(), "engine_admin=".len() + 64);
    assert_eq!(audit_rows(&db, "bootstrap", 303).await, ok_before + 1);
    assert!(!signed_in.text().await.unwrap().contains(TOKEN));

    // Data to look at: a workload with secret variables and a release whose texts are hostile.
    let nonce = nonce();
    let id = format!("a{nonce:x}");
    let http = Client::new();
    let create = json!({"id": id, "port": 8080, "hosts": [format!("{id}.example.test")],
        "source": {"kind": "image", "image": "busybox:1"}});
    let (status, _) = api_call(&http, &public, "POST", "/v1/workloads", Some(create)).await;
    assert_eq!(status, StatusCode::CREATED);
    let vars = json!({"vars": {
        "API_KEY": ENV_VALUE,
        "NPM_TOKEN": {"value": BUILD_VALUE, "scope": "build"},
    }});
    let (status, _) =
        api_call(&http, &public, "PUT", &format!("/v1/workloads/{id}/env"), Some(vars)).await;
    assert_eq!(status, StatusCode::OK);
    let (status, release) =
        api_call(&http, &public, "POST", &format!("/v1/workloads/{id}/deploy"), None).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{release}");
    let number = release["id"].as_i64().unwrap();
    db.execute(
        "UPDATE engine.releases SET log = $1, error = $2, source_ref = $3 WHERE id = $4",
        &[&format!("line one\n{XSS}\n"), &format!("failed: {XSS}"), &format!("ref-{XSS}"), &number],
    )
    .await
    .unwrap();
    let source = json!({"kind": "git", "url": format!("https://user:pw-in-url@example.com/{XSS}.git"), "ref": "main"});
    db.execute("UPDATE engine.workloads SET source = $1 WHERE id = $2", &[&source, &id])
        .await
        .unwrap();

    // The pages render, escape what is not theirs, and show no secret.
    let mut pages = Vec::new();
    for path in [
        "/status".to_owned(),
        "/workloads".to_owned(),
        "/".to_owned(),
        format!("/workloads/{id}"),
        format!("/workloads/{id}/releases/{number}"),
        format!("/workloads/{id}?tab=environment"),
        format!("/workloads/{id}?tab=deployments"),
        "/projects".to_owned(),
    ] {
        let response = ui.get(&path, Some(&cookie)).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert!(response.headers()["content-type"].to_str().unwrap().starts_with("text/html"));
        pages.push((path, response.text().await.unwrap()));
    }
    let [
        (_, status_page),
        (_, list_page),
        (_, canvas_page),
        (_, workload_page),
        (_, release_page),
        (_, env_page),
        (_, deploys_page),
        (_, projects_page),
    ] = &pages[..]
    else {
        unreachable!()
    };
    assert!(status_page.contains("Denetleyici") && status_page.contains("Özet"));
    assert!(list_page.contains(&format!("href=\"/workloads/{id}\"")));
    assert!(
        list_page.contains("<option value=\"engine\">motor</option>"),
        "the one table with filters"
    );
    assert!(!list_page.contains("loading"), "no Coolify configured: nothing to wait for");
    // The access map and the Coolify detail need their upstreams; without them they say so, or 404.
    let access = ui.get("/access", Some(&cookie)).await;
    assert_eq!(access.status(), StatusCode::OK);
    assert!(access.text().await.unwrap().contains("tanımlı değil"));
    assert_eq!(
        ui.get("/workloads/coolify/not-a-uuid", Some(&cookie)).await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(ui.get("/access", None).await.status(), StatusCode::SEE_OTHER);
    for path in ["/customers", "/search?q=shop", "/customers?q=<x>&sort=zz"] {
        assert_eq!(ui.get(path, Some(&cookie)).await.status(), StatusCode::OK, "{path}");
    }
    assert_eq!(ui.get("/customers/a%2Fb", Some(&cookie)).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(ui.get("/customers/UNKNOWN1", Some(&cookie)).await.status(), StatusCode::NOT_FOUND);
    // The Canvas is the landing page: read-only, its data as JSON (no `<`), a list without script.
    assert!(
        canvas_page.contains(&format!("href=\"/workloads/{id}\"")),
        "the no-script list links the workload"
    );
    assert!(
        canvas_page.contains("id=\"cv-data\"")
            && canvas_page.contains("src=\"/static/topology.js\"")
    );
    assert!(
        !canvas_page.contains("<script>")
            && !canvas_page.contains("<form method=\"post\" action=\"/host")
    );
    let json = ui.get("/canvas.json", Some(&cookie)).await;
    assert_eq!(json.status(), StatusCode::OK);
    assert!(json.text().await.unwrap().contains(&format!("engine:{id}")));
    assert!(!canvas_page.contains("<script>"));
    assert!(env_page.contains("API_KEY") && env_page.contains("NPM_TOKEN"));
    assert!(env_page.contains(">derleme</span>") && env_page.contains(">çalışma</span>"));
    assert!(projects_page.contains(&format!("href=\"/workloads/{id}\"")));
    assert_eq!(ui.get("/projects/not-a-uuid", Some(&cookie)).await.status(), StatusCode::NOT_FOUND);
    assert!(workload_page.contains("&lt;script&gt;alert(1)&lt;/script&gt;"), "source url escaped");
    assert!(release_page.contains("line one\n&lt;script&gt;alert(1)&lt;/script&gt;"));
    assert!(release_page.contains("failed: &lt;script&gt;"));
    for (path, page) in &pages {
        assert!(!page.contains(XSS), "{path} holds the script unescaped");
        for secret in [ENV_VALUE, BUILD_VALUE, "pw-in-url", TOKEN] {
            assert!(!page.contains(secret), "{path} shows a secret");
        }
    }
    assert!(deploys_page.contains("ref-&lt;script&gt;"), "release source ref escaped");
    let script = ui.get("/static/canvas.js", Some(&cookie)).await;
    assert_eq!(script.status(), StatusCode::OK);
    assert_eq!(script.headers()["content-type"], "text/javascript; charset=utf-8");
    assert_eq!(script.headers()["x-content-type-options"], "nosniff");
    let layout = ui.get("/static/topology-layout.js", Some(&cookie)).await;
    assert_eq!(layout.status(), StatusCode::OK);
    assert_eq!(layout.headers()["content-type"], "text/javascript; charset=utf-8");
    assert!(
        script.headers()["content-security-policy"].to_str().unwrap().contains("script-src 'self'")
    );
    assert_eq!(
        ui.get("/workloads/no-such-workload", Some(&cookie)).await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        ui.get(&format!("/workloads/{id}/releases/999999"), Some(&cookie)).await.status(),
        StatusCode::NOT_FOUND
    );

    // Sign-out destroys the session.
    let out = ui.post("/logout", "", &[]).await;
    assert_eq!(out.status(), StatusCode::SEE_OTHER, "no session: back to the login page");
    let csrf = csrf_of(&ui.get("/", Some(&cookie)).await.text().await.unwrap());
    let sign_out = ui
        .http
        .post(format!("{}/logout", ui.base))
        .header("Cookie", &cookie)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(format!("csrf={csrf}"))
        .send()
        .await
        .unwrap();
    assert_eq!(sign_out.status(), StatusCode::SEE_OTHER);
    assert!(sign_out.headers()["set-cookie"].to_str().unwrap().contains("Max-Age=0"));
    assert_eq!(ui.get("/", Some(&cookie)).await.status(), StatusCode::SEE_OTHER);

    // Tokens: read is enough, deploy alone is not, and revoking ends the session at once.
    let deployer = make_token(&http, &public, &format!("d{nonce:x}"), json!(["deploy"])).await;
    let denied = ui.via("127.0.0.3").login(deployer["token"].as_str().unwrap()).await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    assert!(denied.headers().get("set-cookie").is_none());
    assert!(audit_rows(&db, &format!("d{nonce:x}"), 403).await >= 1);
    let reader = make_token(&http, &public, &format!("r{nonce:x}"), json!(["read"])).await;
    let cookie = ui.session(reader["token"].as_str().unwrap()).await;
    assert_eq!(ui.get("/workloads", Some(&cookie)).await.status(), StatusCode::OK);
    let revoke = format!("/v1/tokens/{}", reader["id"]);
    let (status, _) = api_call(&http, &public, "DELETE", &revoke, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(ui.get("/workloads", Some(&cookie)).await.status(), StatusCode::SEE_OTHER);

    api_call(&http, &public, "DELETE", &format!("/v1/workloads/{id}"), None).await;
}

async fn setup() -> Option<(tokio_postgres::Client, String, Ui)> {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return None;
    };
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    let (public, ui) = start(&url).await;
    Some((db, public, ui))
}

#[tokio::test]
async fn failed_logins_wait_longer_each_time_are_audited_once_and_a_correct_login_still_works() {
    let Some((db, public, ui)) = setup().await else { return };
    let name = format!("t{:x}", nonce());
    let deployer = make_token(&Client::new(), &public, &name, json!(["deploy"])).await;
    let denied = deployer["token"].as_str().unwrap();
    let source = "127.0.0.11";
    let me = ui.via(source);

    // Each failure waits twice as long as the one before (250 ms, 500 ms, 1 s): lower bounds only.
    let mut waited = Vec::new();
    for _ in 0..3 {
        let started = Instant::now();
        assert_eq!(me.login(denied).await.status(), StatusCode::FORBIDDEN);
        waited.push(started.elapsed());
    }
    for (got, least) in waited.iter().zip([250u64, 500, 1000]) {
        assert!(*got >= Duration::from_millis(least), "waited {got:?}, at least {least} ms");
    }
    // Another source does not inherit the delay.
    let started = Instant::now();
    let other = ui.via("127.0.0.12");
    assert_eq!(other.login(denied).await.status(), StatusCode::FORBIDDEN);
    assert!(started.elapsed() < Duration::from_millis(900), "a fresh source waits 250 ms only");

    // Three failures from one source in one window are one audit row, not three.
    assert_eq!(rows_of(&db, &name, 403).await, 2, "one row per source (this one and the other)");

    // A correct login is not delayed, works from the same source, and collects the failures that
    // were only counted (two) as one row.
    let started = Instant::now();
    assert_eq!(me.login(TOKEN).await.status(), StatusCode::SEE_OTHER);
    assert!(started.elapsed() < Duration::from_millis(900));
    assert_eq!(rows_at(&db, &format!("/login (2 failed attempts from {source})")).await, 1);
    // The count starts over: the next failure waits the base delay again.
    let started = Instant::now();
    assert_eq!(me.login(denied).await.status(), StatusCode::FORBIDDEN);
    assert!(started.elapsed() < Duration::from_millis(900));
    assert_eq!(rows_of(&db, &name, 403).await, 3, "a new window opens a new row");
}

#[tokio::test]
async fn logins_held_beyond_the_cap_are_refused_at_once_with_retry_after() {
    let Some((db, public, ui)) = setup().await else { return };
    let name = format!("c{:x}", nonce());
    let deployer = make_token(&Client::new(), &public, &name, json!(["deploy"])).await;
    let denied = deployer["token"].as_str().unwrap().to_owned();
    let me = ui.via("127.0.0.21");

    // Two sequential failures (about 0.75 s), so the next three are held for 1 s, 2 s and 4 s.
    for _ in 0..2 {
        assert_eq!(me.login(&denied).await.status(), StatusCode::FORBIDDEN);
    }
    let held: Vec<_> = (0..3)
        .map(|_| {
            let (me, denied) = (me.via("127.0.0.21"), denied.clone());
            tokio::spawn(async move { me.login(&denied).await.status() })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(250)).await;

    let started = Instant::now();
    let refused = me.login(&denied).await;
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    let retry: u64 = refused.headers()["retry-after"].to_str().unwrap().parse().unwrap();
    assert!((1..=8).contains(&retry), "Retry-After {retry}");
    assert!(started.elapsed() < Duration::from_millis(700), "refused at once, not held");
    assert!(refused.headers().get("set-cookie").is_none());
    // Even a correct token is refused while the source is over its cap ...
    assert_eq!(me.login(TOKEN).await.status(), StatusCode::TOO_MANY_REQUESTS);
    // ... and another source is not affected.
    assert_eq!(ui.via("127.0.0.22").login(TOKEN).await.status(), StatusCode::SEE_OTHER);

    for task in held {
        assert_eq!(task.await.unwrap(), StatusCode::FORBIDDEN);
    }
    // The slots are free again once the held requests ended.
    assert_eq!(me.login(TOKEN).await.status(), StatusCode::SEE_OTHER);
    // Refusals cost the database nothing: three held plus two sequential failures in one window
    // are one row.
    assert_eq!(rows_of(&db, &name, 403).await, 1);
}

/// A restart of engine-api is a second server on the same database.
#[tokio::test]
async fn a_session_survives_a_restart_and_ends_on_time() {
    let Some((db, _, ui)) = setup().await else { return };
    let cookie = ui.session(TOKEN).await;
    let id = cookie.strip_prefix("engine_admin=").unwrap();
    let page = ui.get("/projects", Some(&cookie)).await.text().await.unwrap();

    let (_, restarted) = start(&std::env::var("ENGINE_TEST_DATABASE_URL").unwrap()).await;
    let again = restarted.get("/projects", Some(&cookie)).await;
    assert_eq!(again.status(), StatusCode::OK, "still signed in");
    let csrf = csrf_of(&again.text().await.unwrap());
    assert_eq!(csrf, csrf_of(&page), "forms of a page opened before the restart still work");

    // Neither the cookie nor the API token can be read from the database.
    let row = "SELECT count(*) FROM engine.admin_sessions
               WHERE id_hash IN ($1, $2) OR token_hash IN ($1, $2)";
    let clear: i64 = db.query_one(row, &[&id, &TOKEN]).await.unwrap().get(0);
    assert_eq!(clear, 0);

    let sql = "UPDATE engine.admin_sessions SET expires_at = now()
               WHERE id_hash = encode(sha256($1::text::bytea), 'hex')";
    assert_eq!(db.execute(sql, &[&id]).await.unwrap(), 1);
    assert_eq!(restarted.get("/projects", Some(&cookie)).await.status(), StatusCode::SEE_OTHER);
}

#[tokio::test]
async fn every_post_behind_the_login_needs_the_sessions_csrf_token() {
    let Some((_, _, ui)) = setup().await else { return };
    let ui = ui.via("127.0.0.31");
    let cookie = ui.session(TOKEN).await;
    let other = ui.session(TOKEN).await;
    let page = ui.get("/", Some(&cookie)).await.text().await.unwrap();
    let csrf = csrf_of(&page);
    assert_eq!(csrf.len(), 64);
    assert!(csrf.bytes().all(|b| b.is_ascii_hexdigit()));
    assert!(!page.contains(&cookie["engine_admin=".len()..]), "the session id is not in the page");
    // A token of its own per session, and on every signed-in page.
    let theirs = csrf_of(&ui.get("/workloads", Some(&other)).await.text().await.unwrap());
    assert_ne!(csrf, theirs);
    assert_eq!(csrf_of(&ui.get("/workloads", Some(&cookie)).await.text().await.unwrap()), csrf);

    let logout = |cookie: &str, body: Option<String>| {
        let mut request = ui.http.post(format!("{}/logout", ui.base)).header("Cookie", cookie);
        if let Some(body) = body {
            let form = "application/x-www-form-urlencoded";
            request = request.header("Content-Type", form).body(body);
        }
        async move { request.send().await.unwrap() }
    };
    let flipped = format!("{}{}", &csrf[..63], if csrf.ends_with('0') { '1' } else { '0' });
    for (what, body) in [
        ("no body", None),
        ("an empty field", Some("csrf=".to_owned())),
        ("no field", Some("other=1".to_owned())),
        ("a wrong token", Some(format!("csrf={flipped}"))),
        ("a short token", Some(format!("csrf={}", &csrf[..32]))),
        ("another session's token", Some(format!("csrf={theirs}"))),
        ("the session id", Some(format!("csrf={}", &cookie["engine_admin=".len()..]))),
    ] {
        let response = logout(&cookie, body).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{what}");
        assert!(response.headers().get("set-cookie").is_none(), "{what}");
        assert_eq!(
            ui.get("/", Some(&cookie)).await.status(),
            StatusCode::OK,
            "{what}: session lives"
        );
    }
    // The right token, among other fields, ends that session and only that one.
    let response = logout(&cookie, Some(format!("a=1&csrf={csrf}"))).await;
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    assert!(response.headers()["set-cookie"].to_str().unwrap().contains("Max-Age=0"));
    assert_eq!(ui.get("/", Some(&cookie)).await.status(), StatusCode::SEE_OTHER);
    assert_eq!(ui.get("/", Some(&other)).await.status(), StatusCode::OK);
}

fn host_container(id: &str, name: &str, kind: contract::host::Kind) -> contract::host::Container {
    contract::host::Container {
        id: id.into(),
        name: name.into(),
        image: format!("repo/{XSS}:1"),
        kind,
        resource_uuid: name.starts_with("web").then_some("aaaaaaaaaaaaaaaaaaaa1111".into()),
        networks: vec!["coolify".into(), "other".into()],
        ports: vec!["8080->80/tcp".into()],
        state: "running".into(),
        health: None,
        restarts: 1,
        status: "Up 1 hour".into(),
        started_at: None,
        cpu_percent: Some(2.5),
        mem_bytes: Some(64 << 20),
        mem_limit: None,
        uses: Vec::new(),
    }
}

async fn act(
    ui: &Ui,
    cookie: &str,
    csrf: Option<&str>,
    container: &str,
    action: &str,
    confirm: &str,
) -> Response {
    let mut body = format!("container={container}&action={action}&confirm={confirm}");
    if let Some(csrf) = csrf {
        body.push_str(&format!("&csrf={csrf}"));
    }
    ui.http
        .post(format!("{}/host/actions", ui.base))
        .header("Cookie", cookie)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .unwrap()
}

async fn action_status(db: &tokio_postgres::Client, id: &str, by: &str) -> Vec<(String, String)> {
    let rows = db
        .query(
            "SELECT action, status FROM engine.container_actions
             WHERE container_id = $1 AND requested_by = $2 ORDER BY id",
            &[&id, &by],
        )
        .await
        .unwrap();
    rows.iter().map(|row| (row.get(0), row.get(1))).collect()
}

#[tokio::test]
async fn host_pages_show_the_snapshot_and_actions_are_checked_queued_and_audited() {
    use contract::host::{Kind, Snapshot};
    let Some((db, public, ui)) = setup().await else { return };
    let http = Client::new();
    let nonce = nonce();
    let (web, proxy) = ("0123456789ab", "fedcba987654");
    let snapshot = Snapshot {
        containers: vec![
            host_container(web, "web-app", Kind::CoolifyApp),
            host_container(proxy, "coolify-proxy", Kind::CoolifyCore),
        ],
        facts: Some(contract::host::Facts {
            docker_version: "<b>box</b>".into(),
            cpus: 4,
            collected_epoch: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs(),
            ..Default::default()
        }),
        detail_age_secs: Some(42),
    };
    contract::host::snapshot_put(&db, &snapshot).await.unwrap();

    // Behind the login, like every page.
    for path in ["/host", "/host.json", "/host/actions", &format!("/host/c/{web}")] {
        assert_eq!(ui.get(path, None).await.status(), StatusCode::SEE_OTHER, "{path}");
    }
    let name = format!("h{nonce:x}");
    let admin = make_token(&http, &public, &name, json!(["admin"])).await;
    let cookie = ui.session(admin["token"].as_str().unwrap()).await;

    let page = ui.get("/host", Some(&cookie)).await;
    assert_eq!(page.status(), StatusCode::OK);
    let page = page.text().await.unwrap();
    assert!(page.contains(&format!("href=\"/host/c/{web}\"")) && page.contains("coolify-proxy"));
    assert!(page.contains("sahibi bilinmiyor"), "no owner lookup configured");
    assert!(!page.contains(XSS), "image escaped");
    let live = ui.get("/host.json", Some(&cookie)).await;
    assert!(live.headers()["content-type"].to_str().unwrap().starts_with("application/json"));
    assert_eq!(live.headers()["cache-control"], "no-store");
    let live: Value = live.json().await.unwrap();
    assert_eq!(live["stale"], false);
    assert_eq!(live["containers"][0]["id"], web);
    assert!(!live.to_string().contains("example.com"));
    // No `group`: by customer, with the zoom controls hidden until the script shows them.
    assert!(
        page.contains("<span class=\"hgt\">sahibi bilinmiyor</span>"),
        "customer is the default"
    );
    assert!(page.contains("data-z=\"fit\"") && page.contains("class=\"zoomctl\" hidden"));
    let own = page.matches("<script src=\"/static/").count();
    assert_eq!(page.matches("<script").count(), own, "only same-origin files, nothing inline");
    let by_network = ui.get("/host?group=network", Some(&cookie)).await.text().await.unwrap();
    assert!(
        by_network.contains("class=\"on\" href=\"/host?group=network")
            && !by_network.contains("<span class=\"hgt\">sahibi bilinmiyor</span>")
    );
    let by_customer = ui.get("/host?group=customer&q=web-app", Some(&cookie)).await;
    assert!(by_customer.text().await.unwrap().contains("sahibi bilinmiyor"));

    let csrf = csrf_of(&ui.get("/host/actions", Some(&cookie)).await.text().await.unwrap());
    let free = ui.get(&format!("/host/c/{web}"), Some(&cookie)).await.text().await.unwrap();
    assert!(free.contains("value=\"restart\"") && !free.contains(XSS));
    let locked = ui.get(&format!("/host/c/{proxy}"), Some(&cookie)).await.text().await.unwrap();
    assert!(locked.contains("korumalı") && !locked.contains("value=\"restart\""));
    assert_eq!(ui.get("/host/c/not-an-id", Some(&cookie)).await.status(), StatusCode::NOT_FOUND);

    // CSRF is required; a wrong typed name, a protected name and a read-only token are refused.
    assert_eq!(act(&ui, &cookie, None, web, "start", "").await.status(), StatusCode::FORBIDDEN);
    assert!(action_status(&db, web, &name).await.is_empty(), "nothing is recorded without CSRF");
    let wrong = act(&ui, &cookie, Some(&csrf), web, "stop", "web-ap").await;
    assert_eq!(wrong.status(), StatusCode::BAD_REQUEST);
    let locked = act(&ui, &cookie, Some(&csrf), proxy, "restart", "coolify-proxy").await;
    assert_eq!(locked.status(), StatusCode::FORBIDDEN);
    assert_eq!(action_status(&db, web, &name).await, [("stop".to_owned(), "refused".to_owned())]);
    assert_eq!(
        action_status(&db, proxy, &name).await,
        [("restart".to_owned(), "refused".to_owned())]
    );
    let reader = make_token(&http, &public, &format!("rd{nonce:x}"), json!(["read"])).await;
    let read_cookie = ui.via("127.0.0.4").session(reader["token"].as_str().unwrap()).await;
    let read_csrf = csrf_of(&ui.get("/host", Some(&read_cookie)).await.text().await.unwrap());
    let denied = act(&ui, &read_cookie, Some(&read_csrf), web, "start", "").await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN, "read scope may look, not touch");

    // An accepted restart is queued for the controller, and the history shows its outcome.
    let ok = act(&ui, &cookie, Some(&csrf), web, "restart", "web-app").await;
    assert_eq!(ok.status(), StatusCode::SEE_OTHER);
    assert_eq!(ok.headers()["location"], "/host/actions");
    let queued = contract::host::claim_actions(&db, 50).await.unwrap();
    let mine = queued.iter().find(|row| row.requested_by == name).expect("queued row");
    assert_eq!((mine.action.as_str(), mine.container_id.as_str()), ("restart", web));
    contract::host::finish_action(&db, mine.id, "done", Some("restarted")).await.unwrap();
    let history = ui.get("/host/actions", Some(&cookie)).await.text().await.unwrap();
    assert!(history.contains("restarted") && history.contains("Reddedildi"));
    assert!(rows_at(&db, "/host/actions").await > 0, "audited in the usual log");

    // Coolify and the owner lookup are not configured here: the pages say so instead of failing.
    for path in ["/coolify", "/verify", "/move"] {
        let body = ui.get(path, Some(&cookie)).await.text().await.unwrap();
        assert!(body.contains("tanımlı değil"), "{path}");
    }
    let server_page = ui.get("/server", Some(&cookie)).await.text().await.unwrap();
    assert!(
        server_page.contains("sn önce toplandı") && !server_page.contains("eski veri"),
        "{server_page}"
    );
    assert!(server_page.contains("&lt;b&gt;box&lt;/b&gt;") && !server_page.contains("<b>box"));
    assert!(
        server_page.contains("value=\"prune-builder\"")
            && server_page.contains("value=\"prune-images\"")
    );

    // Maintenance: only the two prunes, only with the typed word, always on the record.
    let host_act = |action: &'static str, confirm: &'static str, with_csrf: bool| {
        act(&ui, &cookie, with_csrf.then_some(csrf.as_str()), "host", action, confirm)
    };
    assert_eq!(host_act("prune-builder", "yes", true).await.status(), StatusCode::BAD_REQUEST);
    assert_eq!(host_act("prune-volumes", "onayla", true).await.status(), StatusCode::BAD_REQUEST);
    assert_eq!(host_act("system-prune", "onayla", true).await.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        act(&ui, &cookie, Some(&csrf), web, "prune-images", "onayla").await.status(),
        StatusCode::BAD_REQUEST
    );
    let denied = act(&ui, &read_cookie, Some(&read_csrf), "host", "prune-images", "onayla").await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    assert_eq!(host_act("prune-images", "onayla", true).await.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        action_status(&db, "host", &name).await,
        [
            ("prune-builder".to_owned(), "refused".to_owned()),
            ("prune-images".to_owned(), "pending".to_owned())
        ]
    );
    let queued = contract::host::claim_actions(&db, 50).await.unwrap();
    let mine =
        queued.iter().find(|row| row.requested_by == name && row.container_id == "host").unwrap();
    contract::host::finish_action(&db, mine.id, "done", Some("Total reclaimed space: 0B"))
        .await
        .unwrap();
    assert!(
        ui.get("/host/actions", Some(&cookie))
            .await
            .text()
            .await
            .unwrap()
            .contains("Total reclaimed space")
    );

    // At most ten accepted requests per token and minute.
    let mut last = StatusCode::OK;
    for _ in 0..12 {
        last = act(&ui, &cookie, Some(&csrf), web, "start", "").await.status();
    }
    assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);

    // A second admin UI with a protected resource list: the listed one is drawn disabled and
    // refused, another one is still accepted.
    let listed = "aaaaaaaaaaaaaaaaaaaa1111";
    let url = std::env::var("ENGINE_TEST_DATABASE_URL").unwrap();
    let (_, guarded) = start_protecting(&url, vec![listed.to_owned()]).await;
    let other = "00aa11bb22cc";
    let snapshot = Snapshot {
        containers: vec![
            host_container(web, "web-app", Kind::CoolifyApp),
            host_container(other, "other-app", Kind::CoolifyApp),
        ],
        ..snapshot
    };
    contract::host::snapshot_put(&db, &snapshot).await.unwrap();
    let second = format!("g{nonce:x}");
    let token = make_token(&http, &public, &second, json!(["admin"])).await;
    let cookie = guarded.session(token["token"].as_str().unwrap()).await;
    let csrf = csrf_of(&guarded.get("/host/actions", Some(&cookie)).await.text().await.unwrap());
    let page = guarded.get(&format!("/host/c/{web}"), Some(&cookie)).await.text().await.unwrap();
    assert!(page.contains("platformun kendi parçası") && !page.contains("value=\"restart\""));
    let refused = act(&guarded, &cookie, Some(&csrf), web, "restart", "web-app").await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let accepted = act(&guarded, &cookie, Some(&csrf), other, "restart", "other-app").await;
    assert_eq!(accepted.status(), StatusCode::SEE_OTHER);
    assert_eq!(action_status(&db, web, &second).await, [("restart".into(), "refused".into())]);

    db.execute("DELETE FROM engine.container_actions WHERE requested_by = $1", &[&second])
        .await
        .unwrap();
    db.execute("DELETE FROM engine.container_actions WHERE requested_by = $1", &[&name])
        .await
        .unwrap();
}

#[tokio::test]
async fn database_tools_are_for_admins_and_refuse_what_is_unsafe() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    let dir = std::env::temp_dir().join(format!("engine-dbtools-{}", nonce()));
    std::fs::create_dir_all(&dir).unwrap();
    let tools = |vpn: Option<&str>| api::admin::DatabaseTools {
        backup_dir: Some(dir.clone()),
        upload_max_bytes: 100_000,
        min_free_bytes: 0,
        vpn: vpn.map(|ip| ip.parse().unwrap()),
        offsite_allow_private: false,
    };
    let (public, plain) = start(&url).await;
    let with = async |tools: api::admin::DatabaseTools| {
        let state = api::AppState::new(&url, TOKEN, true).unwrap().with_node_capacity(None, None);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let authority = listener.local_addr().unwrap().to_string();
        let settings = api::admin::settings(&authority, None).unwrap().with_database_tools(tools);
        let router = api::admin::router(state, &settings);
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Ui { base: format!("http://{authority}"), authority, http: plain.http.clone() }
    };
    let ui = with(tools(None)).await;

    let id = format!("pg{}", nonce() % 1_000_000_000);
    let body = json!({"id": id, "spec": {"database": {"engine": "postgres", "version": "18"}},
        "password": "Sx7-only_in.the~environment0"});
    let (status, made) = api_call(&ui.http, &public, "POST", "/v1/workloads", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "{made}");
    // A client of /v1 never sets the VPN port.
    let bad = json!({"id": format!("{id}b"), "spec": {"vpn_port": 20000,
        "database": {"engine": "postgres", "version": "18"}}});
    let (status, _) = api_call(&ui.http, &public, "POST", "/v1/workloads", Some(bad)).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let live = "WITH r AS (UPDATE engine.releases SET status = 'live' WHERE workload_id = $1
                           RETURNING id)
                UPDATE engine.workloads SET current_release = (SELECT max(id) FROM r), image = 'postgres:18'
                WHERE id = $1";
    let release = contract::store::enqueue_image(&db, &id, "postgres", "test").await.unwrap();
    db.execute(live, &[&id]).await.unwrap();
    assert!(release.id > 0);

    let cookie = ui.session(TOKEN).await;
    let as_admin = [("Cookie", cookie.as_str())];
    let page = |ui: &Ui, path: String| {
        let request = ui.http.get(format!("{}{path}", ui.base)).header("Cookie", &cookie);
        async move { request.send().await.unwrap().text().await.unwrap() }
    };
    let detail = page(&ui, format!("/workloads/{id}")).await;
    let csrf = csrf_of(&detail);
    assert!(!detail.contains("Sx7-only"), "hidden until asked");
    assert!(!detail.contains("/database/vpn"), "no VPN address, no VPN card");
    let at = |path: &str| format!("/workloads/{id}{path}");
    let form = |rest: &str| format!("csrf={csrf}&{rest}");

    // Every tool needs the admin scope.
    let token =
        make_token(&ui.http, &public, &format!("w{id}"), json!(["read", "write", "deploy"])).await;
    let writer = ui.session(token["token"].as_str().unwrap()).await;
    let theirs = csrf_of(&ui.get(&at(""), Some(&writer)).await.text().await.unwrap());
    for tool in [
        "database/reveal",
        "database/rotate",
        "database/vpn",
        "backups/1/download",
        "backups/1/delete",
        "backups/1/inplace",
    ] {
        let body = format!("csrf={theirs}&confirm={id}&on=on");
        let cookie = [("Cookie", writer.as_str())];
        let response = ui.post(&at(&format!("/{tool}")), &body, &cookie).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{tool}");
    }

    // The password: with the token only, not cacheable, audited.
    let reveal = at("/database/reveal");
    assert_eq!(ui.post(&reveal, "x=1", &as_admin).await.status(), StatusCode::FORBIDDEN);
    let shown = ui.post(&reveal, &form(""), &as_admin).await;
    assert_eq!(shown.headers()["cache-control"], "no-store");
    let shown = shown.text().await.unwrap();
    assert!(shown.contains("Sx7-only_in.the~environment0") && shown.contains("postgresql://"));
    assert_eq!(rows_at(&db, &reveal).await, 2, "the refusal by scope and the reveal");

    // No encryption key in this test: a new password would be stored in clear, so none is made.
    let rotate = at("/database/rotate");
    let wrong = ui.post(&rotate, &form("confirm=no"), &as_admin).await;
    assert_eq!(wrong.status(), StatusCode::BAD_REQUEST);
    let refused = ui.post(&rotate, &form(&format!("confirm={id}")), &as_admin).await;
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    assert!(refused.text().await.unwrap().contains("ENGINE_SECRET_KEY_FILE"));
    let jobs =
        "SELECT count(*) FROM engine.database_jobs WHERE workload_id = $1 AND kind = 'rotate'";
    assert_eq!(db.query_one(jobs, &[&id]).await.unwrap().get::<_, i64>(0), 0);

    // VPN: refused without the address; with it, a port and a new release.
    let on = form(&format!("confirm={id}&on=on"));
    let refused = ui.post(&at("/database/vpn"), &on, &as_admin).await;
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    let vpn = with(tools(Some("10.9.8.7"))).await;
    let vpn_cookie = vpn.session(TOKEN).await;
    let vpn_csrf =
        csrf_of(&vpn.get(&at("?tab=danger"), Some(&vpn_cookie)).await.text().await.unwrap());
    let body = format!("csrf={vpn_csrf}&confirm={id}&on=on");
    let done = vpn.post(&at("/database/vpn"), &body, &[("Cookie", &vpn_cookie)]).await;
    assert_eq!(done.status(), StatusCode::SEE_OTHER);
    let port: Option<String> = db
        .query_one("SELECT spec ->> 'vpn_port' FROM engine.workloads WHERE id = $1", &[&id])
        .await
        .unwrap()
        .get(0);
    assert!(port.is_some_and(|port| port.starts_with("20")));

    // Uploads.
    let upload = async |fields: &[(&str, &str)], file: &[u8]| {
        let mut body = Vec::new();
        for (name, value) in fields {
            body.extend(
                format!(
                    "--x\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
                )
                .into_bytes(),
            );
        }
        body.extend(
            b"--x\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a\"\r\n\r\n",
        );
        body.extend(file);
        body.extend(b"\r\n--x--\r\n");
        ui.http
            .post(format!("{}{}", ui.base, at("/backups/upload")))
            .header("Cookie", &cookie)
            .header("Content-Type", "multipart/form-data; boundary=x")
            .body(body)
            .send()
            .await
            .unwrap()
    };
    let stored = || {
        let mut found = Vec::new();
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            match entry.path().is_dir() {
                true => found
                    .extend(std::fs::read_dir(entry.path()).unwrap().flatten().map(|e| e.path())),
                false => found.push(entry.path()),
            }
        }
        found
    };
    let new = format!("{id}n");
    let into_new = [("csrf", csrf.as_str()), ("target", "new"), ("name", new.as_str())];
    // Larger than the listener's 4 KiB limit for forms.
    let dump = &[b"PGDMP\x01".as_slice(), &[7; 20_000]].concat();
    let forged = upload(&[("csrf", "nope"), ("target", "new"), ("name", &new)], dump).await;
    assert_eq!(forged.status(), StatusCode::FORBIDDEN);
    let zip = upload(&into_new, b"PK\x03\x04 not a dump").await;
    assert_eq!(zip.status(), StatusCode::BAD_REQUEST);
    let big = upload(&into_new, &[b"PGDMP".as_slice(), &vec![0; 300_000]].concat()).await;
    assert_eq!(big.status(), StatusCode::BAD_REQUEST);
    let same = upload(&[("csrf", &csrf), ("target", "same"), ("confirm", "no")], dump).await;
    assert_eq!(same.status(), StatusCode::BAD_REQUEST);
    let taken = upload(&[("csrf", &csrf), ("target", "new"), ("name", &id)], dump).await;
    assert_eq!(taken.status(), StatusCode::BAD_REQUEST);
    assert_eq!(stored(), Vec::<std::path::PathBuf>::new(), "nothing is left behind");
    let good = upload(&into_new, dump).await;
    let status = good.status();
    assert_eq!(status, StatusCode::SEE_OTHER, "{}", good.text().await.unwrap());
    let files = stored();
    assert_eq!(files.len(), 1);
    let backup: i64 = files[0].file_stem().unwrap().to_str().unwrap().parse().unwrap();
    let queued = "SELECT count(*) FROM engine.database_restores WHERE target_id = $1";
    assert_eq!(db.query_one(queued, &[&new]).await.unwrap().get::<_, i64>(0), 1);

    // Download, then delete (not while the restore waits for it).
    let got = ui.post(&at(&format!("/backups/{backup}/download")), &form(""), &as_admin).await;
    assert_eq!(got.status(), StatusCode::OK);
    let name = got.headers()["content-disposition"].to_str().unwrap().to_owned();
    assert!(name.contains(&format!("filename=\"{id}-")) && name.ends_with(".dump\""), "{name}");
    assert_eq!(got.bytes().await.unwrap().as_ref(), dump);
    let other = format!("/workloads/{new}/backups/{backup}/download");
    assert_eq!(ui.post(&other, &form(""), &as_admin).await.status(), StatusCode::NOT_FOUND);
    let delete = at(&format!("/backups/{backup}/delete"));
    let busy = ui.post(&delete, &form(&format!("confirm={id}")), &as_admin).await;
    assert_eq!(busy.status(), StatusCode::CONFLICT);
    db.execute("DELETE FROM engine.database_restores WHERE target_id = $1", &[&new]).await.unwrap();
    let done = ui.post(&delete, &form(&format!("confirm={id}")), &as_admin).await;
    assert_eq!(done.status(), StatusCode::SEE_OTHER);
    assert!(stored().is_empty());
    std::fs::remove_dir_all(&dir).unwrap();
}
