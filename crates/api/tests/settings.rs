// SPDX-License-Identifier: FSL-1.1-ALv2
//! Notification channels and shared variables against a real Postgres: who may change them, that
//! no secret reaches a page, which value a workload gets, and what is queued.

use reqwest::{Client, Response, StatusCode, redirect::Policy};
use serde_json::{Value, json};

const TOKEN: &str = "test-token-0123456789";

struct Ui {
    base: String,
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

/// The hidden `csrf` field of a signed-in page.
fn csrf_of(page: &str) -> String {
    let marker = "name=\"csrf\" value=\"";
    let from = page.find(marker).expect("a signed-in page carries the csrf field") + marker.len();
    page[from..].split('"').next().unwrap().to_owned()
}

const HOOK: &str = "https://discord.com/api/webhooks/1/s3cr3t-hook-token";
const SHARED_VALUE: &str = "s3cr3t-shared-value";

#[tokio::test]
async fn settings_are_admin_only_secrets_stay_hidden_and_events_are_queued() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else { return };
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        % 1_000_000_000;
    let (app, channel, set) = (format!("dv-{n}"), format!("ch-{n}"), format!("set-{n}"));

    let state = api::AppState::new(&url, TOKEN, true).unwrap().with_node_capacity(None, None);
    let public = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let public_base = format!("http://{}", public.local_addr().unwrap());
    let router = api::router(state.clone());
    tokio::spawn(async move { axum::serve(public, router).await.unwrap() });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let authority = listener.local_addr().unwrap().to_string();
    let settings = api::admin::settings(&authority, None).unwrap();
    let router = api::admin::router(state.clone(), &settings);
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let http = Client::builder().redirect(Policy::none()).build().unwrap();
    let ui = Ui { base: format!("http://{authority}"), http };

    let call = |method: reqwest::Method, path: String, token: String, body: Value| {
        let request = ui.http.request(method, format!("{public_base}{path}")).bearer_auth(token);
        async move { request.json(&body).send().await.unwrap() }
    };
    let workload = json!({"id": app, "source": {"kind": "image", "image": "nginx:alpine"}});
    let made = call(reqwest::Method::POST, "/v1/workloads".into(), TOKEN.into(), workload).await;
    assert_eq!(made.status(), StatusCode::CREATED, "{}", made.text().await.unwrap());
    let scopes = json!({"name": format!("rt-{n}"), "scopes": ["read", "deploy", "write"]});
    let token = call(reqwest::Method::POST, "/v1/tokens".into(), TOKEN.into(), scopes).await;
    let token = token.json::<Value>().await.unwrap()["token"].as_str().unwrap().to_owned();
    let own = json!({"vars": {"OWN": "mine"}});
    call(reqwest::Method::PUT, format!("/v1/workloads/{app}/env"), TOKEN.into(), own).await;

    let cookie = ui.session(TOKEN).await;
    let page = ui.get("/settings/notifications", Some(&cookie)).await.text().await.unwrap();
    let csrf = csrf_of(&page);
    let post = |path: String, body: String, cookie: String| {
        let ui = &ui;
        async move { ui.post(&path, &body, &[("Cookie", cookie.as_str())]).await }
    };

    // A token without `admin`, even one that may write workloads, changes nothing.
    let weak = ui.session(&token).await;
    let weak_page = ui.get("/settings/shared", Some(&weak)).await.text().await.unwrap();
    let weak_csrf = csrf_of(&weak_page);
    for path in ["/settings/notifications", "/settings/shared"] {
        let body = format!("csrf={weak_csrf}&name=x-{n}&kind=discord&target={HOOK}");
        let refused = post(path.into(), body, weak.clone()).await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN, "{path}");
    }
    let body = format!("csrf={weak_csrf}&set={set}");
    let refused = post(format!("/workloads/{app}/env/shared/attach"), body, weak.clone()).await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);

    // An inward address is refused; a saved one is never shown.
    let body = format!(
        "csrf={csrf}&name={channel}&kind=webhook&target=https://169.254.169.254/x&extra=0123456789abcdef"
    );
    let refused = post("/settings/notifications".into(), body, cookie.clone()).await;
    assert_eq!(refused.status(), StatusCode::BAD_REQUEST);
    let body = format!("csrf={csrf}&name={channel}&kind=discord&target={HOOK}&ev_deploy_failed=on");
    let added = post("/settings/notifications".into(), body, cookie.clone()).await;
    assert_eq!(added.status(), StatusCode::SEE_OTHER);
    let page = ui.get("/settings/notifications", Some(&cookie)).await.text().await.unwrap();
    assert!(page.contains(&channel) && !page.contains("s3cr3t-hook-token"));

    // Shared variables: attached by choice, the workload's own value wins.
    for (path, body) in [
        ("/settings/shared".to_owned(), format!("name={set}")),
        (
            format!("/settings/shared/{set}/set"),
            format!("key=SHARED&value={SHARED_VALUE}&scope=both"),
        ),
        (format!("/settings/shared/{set}/set"), "key=OWN&value=theirs&scope=runtime".to_owned()),
    ] {
        let response = post(path.clone(), format!("csrf={csrf}&{body}"), cookie.clone()).await;
        assert_eq!(response.status(), StatusCode::SEE_OTHER, "{path}");
    }
    let pairs = |pairs: Vec<(String, String)>| {
        pairs.into_iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>()
    };
    let before = contract::store::env_pairs(&db, &app).await.unwrap();
    assert_eq!(pairs(before), ["OWN=mine"], "nothing without attaching");
    let body = format!("csrf={csrf}&set={set}");
    let attached =
        post(format!("/workloads/{app}/env/shared/attach"), body.clone(), cookie.clone());
    assert_eq!(attached.await.status(), StatusCode::SEE_OTHER);
    let shared = format!("SHARED={SHARED_VALUE}");
    let running = contract::store::env_pairs(&db, &app).await.unwrap();
    assert_eq!(pairs(running), ["OWN=mine".to_owned(), shared.clone()]);
    let building = contract::store::build_pairs(&db, &app).await.unwrap();
    assert_eq!(pairs(building), [shared]);

    let path = format!("/workloads/{app}?tab=environment");
    for path in [path.as_str(), "/settings/shared"] {
        let page = ui.get(path, Some(&cookie)).await.text().await.unwrap();
        assert!(page.contains("SHARED") && !page.contains(SHARED_VALUE), "{path}");
    }
    let keys = call(reqwest::Method::GET, format!("/v1/workloads/{app}/env"), token, json!(null));
    let keys = keys.await.text().await.unwrap();
    assert!(keys.contains("OWN") && !keys.contains("SHARED"), "{keys}");

    let delete = format!("csrf={csrf}&confirm={set}");
    let used = post(format!("/settings/shared/{set}/delete"), delete.clone(), cookie.clone()).await;
    assert_eq!(used.status(), StatusCode::CONFLICT);
    post(format!("/workloads/{app}/env/shared/detach"), body, cookie.clone()).await;
    let gone = post(format!("/settings/shared/{set}/delete"), delete, cookie.clone()).await;
    assert_eq!(gone.status(), StatusCode::SEE_OTHER);

    // Two failures in a row: one message, the second held back; scanning again adds nothing.
    let config = api::notify::Config::default();
    for _ in 0..2 {
        db.execute(
            "INSERT INTO engine.releases (workload_id, status, finished_at, log)
             VALUES ($1, 'failed', now(), '')",
            &[&app],
        )
        .await
        .unwrap();
        api::notify::scan(&state, &config).await.unwrap();
        api::notify::scan(&state, &config).await.unwrap();
    }
    let rows = db
        .query("SELECT status FROM engine.notifications WHERE subject = $1 ORDER BY id", &[&app])
        .await
        .unwrap();
    let states: Vec<String> = rows.iter().map(|row| row.get(0)).collect();
    assert_eq!(states, ["queued", "suppressed"]);

    // A failed delivery waits for its next try; a good one is done.
    let due = contract::notify::due(&db, 100).await.unwrap();
    let due = due.into_iter().find(|due| due.subject == app).unwrap();
    contract::notify::delivered(&db, &due, Some("zaman aşımı")).await.unwrap();
    assert!(!contract::notify::due(&db, 100).await.unwrap().iter().any(|d| d.id == due.id));
    let status = "SELECT status || attempts FROM engine.notifications WHERE id = $1";
    let row = db.query_one(status, &[&due.id]).await.unwrap();
    assert_eq!(row.get::<_, String>(0), "queued1");
    contract::notify::delivered(&db, &due, None).await.unwrap();
    let row = db.query_one(status, &[&due.id]).await.unwrap();
    assert_eq!(row.get::<_, String>(0), "sent2");

    let id =
        contract::notify::list(&db).await.unwrap().iter().find(|c| c.name == channel).unwrap().id;
    let body = format!("csrf={csrf}&ev_disk_low=on");
    let saved = post(format!("/settings/notifications/{id}/save"), body, cookie.clone()).await;
    assert_eq!(saved.status(), StatusCode::SEE_OTHER);
    let channels = contract::notify::list(&db).await.unwrap();
    let changed = channels.iter().find(|c| c.id == id).unwrap();
    assert_eq!((changed.enabled, &changed.events), (false, &vec!["disk_low".to_owned()]));
    let removed =
        post(format!("/settings/notifications/{id}/delete"), format!("csrf={csrf}"), cookie).await;
    assert_eq!(removed.status(), StatusCode::SEE_OTHER);
    db.execute("DELETE FROM engine.workloads WHERE id = $1", &[&app]).await.unwrap();
}
