// SPDX-License-Identifier: FSL-1.1-ALv2
//! Changes from a resource page, against a stub DeployVera API and a stub Coolify.

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode as Code, Uri};
use axum::response::{IntoResponse, Response as Reply};
use axum::{Json, Router};
use reqwest::redirect::Policy;
use reqwest::{Client, StatusCode};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const TOKEN: &str = "control-test-api-token-0123456789";
const LOOKUP: &str = "lookup-token-0123456789";
const SECRET: &str = "admin-action-token-0123456789abcdef";
const GRANT: &str = "grant-0123456789012345678901234567890123456";
const APP: &str = "aaaaaaaaaaaaaaaaaaaa1111";
const GUARDED: &str = "bbbbbbbbbbbbbbbbbbbb2222";
const VALUE: &str = "Sup3r-S3cret-Value";

#[derive(Default)]
struct Platform {
    /// (path, `X-Admin-Grant`, authorization, body) of every request.
    seen: Vec<(String, String, String, Value)>,
    expired: bool,
    locked: bool,
    /// Requests without a grant are taken (`ENGINE_ADMIN_NO_UNLOCK_USER_ID` on the platform).
    open: bool,
}

type Shared = Arc<Mutex<Platform>>;

async fn platform(
    State(state): State<Shared>,
    uri: Uri,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Reply {
    let header =
        |name: &str| headers.get(name).and_then(|v| v.to_str().ok()).unwrap_or_default().to_owned();
    let (expired, locked, open) = {
        let mut state = state.lock().unwrap();
        let entry =
            (uri.path().to_owned(), header("x-admin-grant"), header("authorization"), body.clone());
        state.seen.push(entry);
        (state.expired, state.locked, state.open)
    };
    // The owner and traffic lookups share the address; they know nothing here.
    if !uri.path().contains("/admin/") {
        return Json(json!({})).into_response();
    }
    if uri.path().ends_with("/unlock") {
        if body["code"] != "123456" {
            return (Code::UNAUTHORIZED, Json(json!({"error": "INVALID"}))).into_response();
        }
        let until = if expired { "2020-01-01T00:00:00Z" } else { "2099-01-01T00:00:00Z" };
        return Json(json!({"grant": GRANT, "expiresAt": until})).into_response();
    }
    let grant = header("x-admin-grant");
    if locked || !(grant == GRANT || open && grant.is_empty()) {
        return (Code::UNAUTHORIZED, Json(json!({"error": "LOCKED"}))).into_response();
    }
    match body["action"].as_str().unwrap_or_default() {
        "restart" => {
            // Longer than the engine waits.
            tokio::time::sleep(Duration::from_secs(25)).await;
            Json(json!({"ok": true, "message": "late"})).into_response()
        }
        "start" => (
            Code::CONFLICT,
            Json(json!({"error": "BUILD_IN_PROGRESS", "message": "A build <is> running"})),
        )
            .into_response(),
        "rollback_options" => Json(json!({"ok": true, "message": "", "data": {"options": [
            {"buildId": "build-000001", "commit": "abcdef012345", "message": "old <b>",
             "createdAt": "2026-12-01T00:00:00Z"}]}}))
        .into_response(),
        // A platform that wrongly repeats the value must not get it onto a page.
        "env_set" => Json(json!({"ok": true,
            "message": format!("saved {}", body["params"]["value"].as_str().unwrap())}))
        .into_response(),
        action => Json(json!({"ok": true, "message": format!("did {action}")})).into_response(),
    }
}

async fn coolify(uri: Uri) -> Json<Value> {
    let app = |uuid: &str, name: &str| {
        json!({"uuid": uuid, "name": name, "git_branch": "main", "status": "running",
               "git_repository": "https://github.com/a/b"})
    };
    Json(match uri.path() {
        "/api/v1/applications" => json!([app(APP, "shop"), app(GUARDED, "site")]),
        p if p.ends_with("/envs") => json!([{"key": "OLD_KEY", "value": "x", "is_runtime": true}]),
        p if p.starts_with("/api/v1/deployments/applications/") => {
            json!({"count": 0, "deployments": []})
        }
        p if p.starts_with("/api/v1/applications/") => {
            json!({"settings": {"is_auto_deploy_enabled": true}})
        }
        _ => json!([]),
    })
}

async fn serve(router: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    base
}

#[derive(Clone)]
struct Ui {
    base: String,
    cookie: String,
    csrf: String,
    http: Client,
}

impl Ui {
    async fn start(url: &str, token: &str, platform: Option<&str>, coolify: &str) -> Ui {
        Self::start_with(url, token, platform, coolify, false).await
    }

    async fn start_with(
        url: &str,
        token: &str,
        platform: Option<&str>,
        coolify: &str,
        no_unlock: bool,
    ) -> Ui {
        let state = api::AppState::new(url, TOKEN, true).unwrap().with_node_capacity(None, None);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let authority = listener.local_addr().unwrap().to_string();
        let mut settings = api::admin::settings(&authority, None)
            .unwrap()
            .with_protected_resources(vec![GUARDED.to_owned()])
            .with_coolify(&format!("{coolify}/api/v1"), "coolify-read-token-0123")
            .unwrap();
        if let Some(platform) = platform {
            settings = settings
                .with_owner_lookup(&format!("{platform}/internal/engine/owners"), LOOKUP)
                .unwrap()
                .with_admin_actions(SECRET, no_unlock)
                .unwrap();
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
        // The first Coolify fetch runs in the background.
        for _ in 0..50 {
            if ui.get(&format!("/workloads/coolify/{APP}")).await.contains("shop") {
                return ui;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the resource page never showed the application");
    }

    async fn get(&self, path: &str) -> String {
        let request = self.http.get(format!("{}{path}", self.base)).header("Cookie", &self.cookie);
        request.send().await.unwrap().text().await.unwrap()
    }

    async fn page(&self, tab: &str) -> String {
        self.get(&format!("/workloads/coolify/{APP}?tab={tab}")).await
    }

    async fn post(&self, uuid: &str, route: &str, body: &str) -> reqwest::Response {
        self.http
            .post(format!("{}/workloads/coolify/{uuid}/{route}", self.base))
            .header("Cookie", &self.cookie)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(body.to_owned())
            .send()
            .await
            .unwrap()
    }

    /// A form with this session's CSRF token; answers the redirect and the page it leads to.
    async fn send(&self, route: &str, fields: &str) -> String {
        let answer = self.post(APP, route, &format!("csrf={}&{fields}", self.csrf)).await;
        assert_eq!(answer.status(), StatusCode::SEE_OTHER, "{route} {fields}");
        let to = answer.headers()["location"].to_str().unwrap().to_owned();
        assert!(to.starts_with(&format!("/workloads/coolify/{APP}?tab=")) && !to.contains(VALUE));
        self.get(&to).await
    }

    async fn unlock(&self) -> String {
        self.send("unlock", "email=admin%40example.com&code=123456").await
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

#[tokio::test]
async fn changes_go_to_the_platform_only_when_unlocked_allowed_and_confirmed() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    // The stored Coolify copy is shared by every admin test: none before, none left behind.
    db.execute("DELETE FROM engine.coolify_inventory", &[]).await.unwrap();

    let state = Shared::default();
    let stub = serve(Router::new().fallback(platform).with_state(state.clone())).await;
    let inventory = serve(Router::new().fallback(coolify)).await;
    let nonce = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();
    let name = format!("c{nonce:x}");
    let admin = make_token(&url, &name, "admin").await;
    let ui = Ui::start(&url, &admin, Some(&stub), &inventory).await;
    let requests = || state.lock().unwrap().seen.iter().filter(|r| r.0.contains("/admin/")).count();
    let last =
        || state.lock().unwrap().seen.iter().rev().find(|r| r.0.contains("/admin/")).cloned();

    // Locked: the unlock form, no controls, and nothing is sent.
    let page = ui.page("general").await;
    assert!(
        page.contains("Değişiklik kilidini aç") && !page.contains("value=\"deploy\""),
        "{page}"
    );
    assert!(ui.send("control", "action=deploy").await.contains("Değişiklik kilidi kapalı"));
    assert_eq!(requests(), 0);
    // No CSRF token, no handler.
    let answer = ui.post(APP, "control", "action=deploy").await;
    assert_eq!(answer.status(), StatusCode::FORBIDDEN);

    let wrong = ui.send("unlock", "email=admin%40example.com&code=000000").await;
    assert!(
        wrong.contains("Kilit açılmadı") && wrong.contains("Değişiklik kilidini aç"),
        "{wrong}"
    );
    let page = ui.unlock().await;
    let (path, _, auth, body) = last().unwrap();
    assert_eq!(path, "/internal/engine/admin/unlock");
    assert_eq!(auth, format!("Bearer {SECRET}"));
    assert_eq!(body, json!({"email": "admin@example.com", "code": "123456"}));
    assert!(
        page.contains("value=\"deploy\"") && page.contains("<b class=\"mono\">shop</b> yaz"),
        "{page}"
    );
    assert!(!page.contains(GRANT) && !page.contains("123456"), "the code is not drawn again");
    let page = ui.page("git").await;
    assert!(page.contains("value=\"main\"") && page.contains("Otomatik yayını kapat"));
    assert!(!page.contains("Otomatik yayını aç"));

    // Each control sends exactly the contract's body.
    for (route, fields, action, params) in [
        ("control", "action=deploy", "deploy", json!({})),
        ("control", "action=stop&confirm=shop", "stop", json!({})),
        ("control", "action=set_branch&branch=next", "set_branch", json!({"branch": "next"})),
        (
            "control",
            "action=set_auto_deploy&enabled=false",
            "set_auto_deploy",
            json!({"enabled": false}),
        ),
        (
            "control",
            "action=rollback&build_id=build-000001",
            "rollback",
            json!({"buildId": "build-000001"}),
        ),
        (
            "env",
            "action=env_remove&key=OLD_KEY&confirm=OLD_KEY",
            "env_remove",
            json!({"key": "OLD_KEY"}),
        ),
    ] {
        let page = ui.send(route, fields).await;
        assert!(page.contains(&format!("did {action}")), "{action}: {page}");
        let (path, grant, _, body) = last().unwrap();
        assert_eq!(path, "/internal/engine/admin/actions");
        assert_eq!(grant, GRANT);
        assert_eq!(body, json!({"uuid": APP, "action": action, "params": params}));
    }

    // A value: sent once, larger than any other form may be, and shown nowhere.
    let long = format!("{VALUE}{}", "x".repeat(8000));
    let page =
        ui.send("env", &format!("action=env_set&key=API_KEY&value={long}&build_time=true")).await;
    let body = last().unwrap().3;
    assert_eq!(body["params"], json!({"key": "API_KEY", "value": long, "buildTime": true}));
    assert!(!page.contains(VALUE) && page.contains("uygulamayı kontrol et"), "{page}");
    assert!(!ui.page("environment").await.contains(VALUE));
    // A key of several lines arrives with the line breaks a browser turns into CRLF, as LF.
    ui.send("env", "action=env_set&key=PEM&value=-----BEGIN%0D%0Aabc%0D%0A-----END%0D%0A").await;
    let body = last().unwrap().3;
    assert_eq!(body["params"]["value"], "-----BEGIN\nabc\n-----END\n");
    assert!(ui.page("environment").await.contains("<textarea class=\"secret\" name=\"value\""));
    // Other forms keep the small limit.
    let big = format!("csrf={}&action=deploy&branch={long}", ui.csrf);
    assert_eq!(ui.post(APP, "control", &big).await.status(), StatusCode::FORBIDDEN);

    // Refused here: nothing is sent, and the typed value does not come back.
    let before = requests();
    for (route, fields) in [
        ("control", "action=stop&confirm=sho".to_owned()),
        ("env", "action=env_remove&key=OLD_KEY&confirm=OLD".to_owned()),
        ("env", format!("action=env_set&key=not+a+key&value={VALUE}")),
    ] {
        assert!(!ui.send(route, &fields).await.contains(VALUE));
    }
    assert_eq!(requests(), before);

    // The API's refusal is shown by its safe message.
    let page = ui.send("control", "action=start").await;
    assert!(page.contains("A build &lt;is&gt; running"), "{page}");
    let page = ui.page("deployments").await;
    assert!(page.contains("abcdef0") && page.contains("old &lt;b&gt;"), "{page}");
    assert!(page.contains("name=\"build_id\" value=\"build-000001\""));

    // A protected resource takes nothing, whatever the request says.
    let guarded = ui.get(&format!("/workloads/coolify/{GUARDED}")).await;
    assert!(
        guarded.contains("Korumalı") && !guarded.contains("Değişiklik kilidini aç"),
        "{guarded}"
    );
    let before = requests();
    for (route, fields) in [
        ("control", "action=deploy"),
        ("env", "action=env_set&key=A&value=b"),
        ("unlock", "email=admin%40example.com&code=123456"),
    ] {
        let answer = ui.post(GUARDED, route, &format!("csrf={}&{fields}", ui.csrf)).await;
        assert_eq!(answer.status(), StatusCode::FORBIDDEN, "{route}");
    }
    assert_eq!(requests(), before);

    // A read token sees no controls and is refused.
    let reader = make_token(&url, &format!("r{nonce:x}"), "read").await;
    let read = Ui::start(&url, &reader, Some(&stub), &inventory).await;
    let page = read.page("environment").await;
    assert!(!page.contains("/unlock") && !page.contains("/env\""), "{page}");
    let answer = read.post(APP, "control", &format!("csrf={}&action=deploy", read.csrf)).await;
    assert_eq!(answer.status(), StatusCode::FORBIDDEN);

    // The API says locked: the grant is dropped. An expired grant is not used at all.
    state.lock().unwrap().locked = true;
    let other = Ui::start(&url, &admin, Some(&stub), &inventory).await;
    other.unlock().await;
    assert!(other.send("control", "action=deploy").await.contains("Değişiklik kilidini aç"));
    state.lock().unwrap().locked = false;
    state.lock().unwrap().expired = true;
    assert!(other.unlock().await.contains("Değişiklik kilidini aç"));
    state.lock().unwrap().expired = false;

    // Without the 2FA step: controls at once, no grant sent, everything else still checked.
    let free = Ui::start_with(&url, &admin, Some(&stub), &inventory, true).await;
    let page = free.page("general").await;
    assert!(page.contains("value=\"deploy\"") && !page.contains("/unlock"), "{page}");
    assert!(
        free.send("control", "action=deploy").await.contains("kilidi kapalı"),
        "not allowed there"
    );
    state.lock().unwrap().open = true;
    assert!(free.send("control", "action=deploy").await.contains("did deploy"));
    assert_eq!(last().unwrap().1, "");
    let before = requests();
    let answer = free.post(APP, "control", "action=deploy").await;
    assert_eq!(answer.status(), StatusCode::FORBIDDEN, "CSRF still counts");
    let answer = free.post(GUARDED, "control", &format!("csrf={}&action=deploy", free.csrf)).await;
    assert_eq!(answer.status(), StatusCode::FORBIDDEN, "so does protection");
    let read = Ui::start_with(&url, &reader, Some(&stub), &inventory, true).await;
    let answer = read.post(APP, "control", &format!("csrf={}&action=deploy", read.csrf)).await;
    assert_eq!(answer.status(), StatusCode::FORBIDDEN, "and the scope");
    assert_eq!(requests(), before);
    state.lock().unwrap().open = false;

    // No platform configured: one line says why; a platform that is down breaks nothing.
    let off = Ui::start(&url, &admin, None, &inventory).await;
    let page = off.page("general").await;
    assert!(page.contains("DEPLOYVERA_ADMIN_ACTION_TOKEN tanımlı değil"), "{page}");
    assert!(!page.contains("/unlock"));
    let down = Ui::start(&url, &admin, Some("http://127.0.0.1:1"), &inventory).await;
    assert!(down.unlock().await.contains("ulaşılamadı, hiçbir şey değişmedi"));

    // Too many in a minute is refused.
    let off_limit = Ui::start(&url, &admin, Some(&stub), &inventory).await;
    let mut answers = Vec::new();
    for _ in 0..31 {
        let fields = format!("csrf={}&action=set_branch&branch=", off_limit.csrf);
        answers.push(off_limit.post(APP, "control", &fields).await.status());
    }
    assert_eq!(answers[29], StatusCode::SEE_OTHER);
    assert_eq!(answers[30], StatusCode::TOO_MANY_REQUESTS);

    // Slow: sonuç belli değil, and a second click meanwhile is not a second change.
    let slow = tokio::spawn({
        let ui = ui.clone();
        async move { ui.send("control", "action=restart").await }
    });
    tokio::time::sleep(Duration::from_secs(1)).await;
    let before = requests();
    // Through the audit table: the page's message belongs to whichever request finishes last.
    let answer = ui.post(APP, "control", &format!("csrf={}&action=deploy", ui.csrf)).await;
    assert_eq!(answer.status(), StatusCode::SEE_OTHER);
    assert_eq!(requests(), before);
    assert!(ui.page("general").await.contains("hâlâ sürüyor"));
    assert!(slow.await.unwrap().contains("sonuç belli değil"));

    let rows = db
        .query("SELECT path, status FROM engine.audit_log WHERE actor = $1", &[&name])
        .await
        .unwrap();
    let audit: Vec<(String, i32)> = rows.iter().map(|r| (r.get(0), r.get(1))).collect();
    for wanted in [
        (format!("/coolify/{APP}/unlock"), 303),
        (format!("/coolify/{APP}/unlock"), 401),
        (format!("/coolify/{APP}/env_set/API_KEY"), 303),
        (format!("/coolify/{APP}/deploy"), 409),
        (format!("/coolify/{APP}/restart"), 504),
        (format!("/coolify/{GUARDED}/deploy"), 403),
    ] {
        assert!(audit.contains(&wanted), "{wanted:?} in {audit:?}");
    }
    let text = format!("{audit:?}");
    assert!(!text.contains(VALUE) && !text.contains("123456") && !text.contains("example.com"));
    db.execute("DELETE FROM engine.coolify_inventory", &[]).await.unwrap();
}
