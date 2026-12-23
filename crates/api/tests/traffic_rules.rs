// SPDX-License-Identifier: FSL-1.1-ALv2
//! The "Trafik" tab against a real Postgres: maintenance mode, redirects and headers are stored
//! through the same checks as the API, and only by a session that may write.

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

#[tokio::test]
async fn traffic_rules_are_checked_stored_and_shown() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else { return };
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        % 1_000_000_000;
    let app = format!("rules-{n}");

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

    let hosts = json!([format!("{app}.example.com")]);
    let workload = json!({"id": app, "source": {"kind": "image", "image": "nginx:alpine"},
                          "port": 80, "hosts": hosts});
    let made = ui
        .http
        .post(format!("{public_base}/v1/workloads"))
        .bearer_auth(TOKEN)
        .json(&workload)
        .send()
        .await
        .unwrap();
    assert_eq!(made.status(), StatusCode::CREATED, "{}", made.text().await.unwrap());

    let cookie = ui.session(TOKEN).await;
    let tab = format!("/workloads/{app}?tab=traffic");
    let page = ui.get(&tab, Some(&cookie)).await.text().await.unwrap();
    assert!(page.contains("Bakım modu") && page.contains("sayılmış istek yok"));
    let csrf = csrf_of(&page);
    let post = |verb: &str, body: &str| {
        let (ui, cookie) = (&ui, &cookie);
        let path = format!("/workloads/{app}/rules/{verb}");
        let body = format!("csrf={csrf}&{body}");
        async move { ui.post(&path, &body, &[("Cookie", cookie.as_str())]).await.status() }
    };

    // A long Turkish note fits the form's size limit.
    let note = "%C5%9F".repeat(300);
    let body = format!("message={note}&allow=203.0.113.7");
    assert_eq!(post("maintenance-on", &body).await, StatusCode::SEE_OTHER);
    let page = ui.get(&tab, Some(&cookie)).await.text().await.unwrap();
    assert!(page.contains("Bakım modunda") && page.contains("Bakım modunu kapat"));

    assert_eq!(post("redirect-add", "from=/a&to=/b&status=302").await, StatusCode::SEE_OTHER);
    let own = format!("from=/b&to=https://{app}.example.com/a&status=301");
    assert_eq!(post("redirect-add", &own).await, StatusCode::BAD_REQUEST, "a loop");
    let cookie_header = "name=Set-Cookie&value=a";
    assert_eq!(post("header-add", cookie_header).await, StatusCode::BAD_REQUEST);
    assert_eq!(post("header-add", "name=X-A&value=1").await, StatusCode::SEE_OTHER);
    assert_eq!(post("maintenance-off", "").await, StatusCode::SEE_OTHER);
    assert_eq!(post("recheck", "").await, StatusCode::SEE_OTHER);

    let row = db
        .query_one("SELECT spec -> 'edge' FROM engine.workloads WHERE id = $1", &[&app])
        .await
        .unwrap();
    let edge: Value = row.get(0);
    assert_eq!(edge["redirects"], json!([{"from": "/a", "to": "/b", "status": 302}]));
    assert_eq!(edge["headers"], json!([{"name": "X-A", "value": "1"}]));
    assert!(edge.get("maintenance").is_none());
    db.execute("DELETE FROM engine.workloads WHERE id = $1", &[&app]).await.unwrap();
}
