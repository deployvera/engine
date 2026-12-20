// SPDX-License-Identifier: AGPL-3.0-only
//! The admin UI against a real Postgres (`ENGINE_TEST_DATABASE_URL`; CI sets it): sign-in,
//! `Host`/`Origin` checks, escaping, and that no environment value ever reaches a page.

use reqwest::{Client, Response, StatusCode, redirect::Policy};
use serde_json::{Value, json};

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
    let state = api::AppState::new(url, TOKEN, true).unwrap();
    let public = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let public_base = format!("http://{}", public.local_addr().unwrap());
    let router = api::router(state.clone());
    tokio::spawn(async move { axum::serve(public, router).await.unwrap() });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let authority = listener.local_addr().unwrap().to_string();
    let settings = api::admin::settings(&authority, None).unwrap();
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
    for path in ["/v1/status", "/v1/info", "/healthz", "/workloads", "/workloads/x"] {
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
    for path in ["/login", "/workloads"] {
        let response = public_http.get(format!("{public}{path}")).send().await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path} on the public listener");
    }

    // Security headers on every kind of answer.
    for response in [ui.get("/login", None).await, anonymous] {
        let h = response.headers();
        assert_eq!(
            h["content-security-policy"],
            "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'"
        );
        assert_eq!(h["x-content-type-options"], "nosniff");
        assert_eq!(h["referrer-policy"], "no-referrer");
        assert_eq!(h["cache-control"], "no-store");
        assert_eq!(h["x-frame-options"], "DENY");
    }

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

    // A wrong token is refused, audited by name "anonymous", and never written down.
    let wrong = "nope-secret-token-value";
    let before = audit_rows(&db, "anonymous", 401).await;
    let refused = ui.login(wrong).await;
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
    assert_eq!(signed_in.headers()["location"], "/");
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
    let nonce =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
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
        "/".to_owned(),
        "/workloads".to_owned(),
        format!("/workloads/{id}"),
        format!("/workloads/{id}/releases/{number}"),
    ] {
        let response = ui.get(&path, Some(&cookie)).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert!(response.headers()["content-type"].to_str().unwrap().starts_with("text/html"));
        pages.push((path, response.text().await.unwrap()));
    }
    let [(_, status_page), (_, list_page), (_, workload_page), (_, release_page)] = &pages[..]
    else {
        unreachable!()
    };
    assert!(status_page.contains("controller") && status_page.contains("Summary"));
    assert!(list_page.contains(&format!("href=\"/workloads/{id}\"")));
    assert!(workload_page.contains("API_KEY") && workload_page.contains("NPM_TOKEN"));
    assert!(workload_page.contains("<td>build</td>") && workload_page.contains("<td>runtime</td>"));
    assert!(workload_page.contains("&lt;script&gt;alert(1)&lt;/script&gt;"), "source url escaped");
    assert!(release_page.contains("line one\n&lt;script&gt;alert(1)&lt;/script&gt;"));
    assert!(release_page.contains("failed: &lt;script&gt;"));
    for (path, page) in &pages {
        assert!(!page.contains(XSS), "{path} holds the script unescaped");
        for secret in [ENV_VALUE, BUILD_VALUE, "pw-in-url", TOKEN] {
            assert!(!page.contains(secret), "{path} shows a secret");
        }
    }
    assert!(workload_page.contains("ref-&lt;script&gt;"), "release source ref escaped");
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
    let sign_out =
        ui.http.post(format!("{}/logout", ui.base)).header("Cookie", &cookie).send().await.unwrap();
    assert_eq!(sign_out.status(), StatusCode::SEE_OTHER);
    assert!(sign_out.headers()["set-cookie"].to_str().unwrap().contains("Max-Age=0"));
    assert_eq!(ui.get("/", Some(&cookie)).await.status(), StatusCode::SEE_OTHER);

    // Tokens: read is enough, deploy alone is not, and revoking ends the session at once.
    let make = |name: String, scopes: Value| {
        let http = http.clone();
        let public = public.clone();
        async move {
            let body = json!({"name": name, "scopes": scopes});
            api_call(&http, &public, "POST", "/v1/tokens", Some(body)).await.1
        }
    };
    let deployer = make(format!("d{nonce:x}"), json!(["deploy"])).await;
    let denied = ui.login(deployer["token"].as_str().unwrap()).await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    assert!(denied.headers().get("set-cookie").is_none());
    assert!(audit_rows(&db, &format!("d{nonce:x}"), 403).await >= 1);
    let reader = make(format!("r{nonce:x}"), json!(["read"])).await;
    let cookie = ui.session(reader["token"].as_str().unwrap()).await;
    assert_eq!(ui.get("/workloads", Some(&cookie)).await.status(), StatusCode::OK);
    let revoke = format!("/v1/tokens/{}", reader["id"]);
    let (status, _) = api_call(&http, &public, "DELETE", &revoke, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(ui.get("/workloads", Some(&cookie)).await.status(), StatusCode::SEE_OTHER);

    // At most eight sessions: the ninth login evicts the oldest.
    let mut cookies = Vec::new();
    for _ in 0..9 {
        cookies.push(ui.session(TOKEN).await);
    }
    assert_eq!(ui.get("/", Some(&cookies[0])).await.status(), StatusCode::SEE_OTHER);
    for cookie in &cookies[1..] {
        assert_eq!(ui.get("/", Some(cookie)).await.status(), StatusCode::OK);
    }

    api_call(&http, &public, "DELETE", &format!("/v1/workloads/{id}"), None).await;
}
