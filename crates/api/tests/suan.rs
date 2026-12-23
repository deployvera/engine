// SPDX-License-Identifier: FSL-1.1-ALv2
//! "Şu an", "Olaylar" and a workload's history against a real Postgres
//! (`ENGINE_TEST_DATABASE_URL`). The console helpers are those of `ops.rs`.

use contract::events;
use reqwest::{Client, Response, StatusCode, redirect::Policy};
use serde_json::{Value, json};
use std::net::IpAddr;

const TOKEN: &str = "test-token-0123456789";

struct Ui {
    base: String,
    http: Client,
}

impl Ui {
    async fn get(&self, path: &str, cookie: &str) -> Response {
        self.http.get(format!("{}{path}", self.base)).header("Cookie", cookie).send().await.unwrap()
    }

    /// A urlencoded `POST`; `csrf` is added unless it is `None`.
    async fn post(
        &self,
        path: &str,
        cookie: &str,
        csrf: Option<&str>,
        fields: &[(&str, &str)],
    ) -> Response {
        let mut pairs: Vec<String> =
            fields.iter().map(|(k, v)| format!("{}={}", enc(k), enc(v))).collect();
        if let Some(csrf) = csrf {
            pairs.push(format!("csrf={csrf}"));
        }
        self.http
            .post(format!("{}{path}", self.base))
            .header("Cookie", cookie)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(pairs.join("&"))
            .send()
            .await
            .unwrap()
    }

    /// `(cookie, csrf)` of a new session.
    async fn session(&self, token: &str) -> (String, String) {
        let response = self
            .http
            .post(format!("{}/login", self.base))
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(format!("token={token}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        let cookie = response.headers()["set-cookie"]
            .to_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let page = self.get("/status", &cookie).await.text().await.unwrap();
        let marker = "name=\"csrf\" value=\"";
        let from = page.find(marker).unwrap() + marker.len();
        (cookie, page[from..].split('"').next().unwrap().to_owned())
    }
}

fn enc(text: &str) -> String {
    text.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

fn nonce() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
}

struct Env {
    db: tokio_postgres::Client,
    public: String,
    api: Client,
    ui: Ui,
}

impl Env {
    async fn call(&self, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let method = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
        let mut request =
            self.api.request(method, format!("{}{path}", self.public)).bearer_auth(TOKEN);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let response = request.send().await.unwrap();
        let status = response.status();
        let text = response.text().await.unwrap();
        (status, serde_json::from_str(&text).unwrap_or(Value::String(text)))
    }

    /// A token with `scopes` and a session for it: `(name, cookie, csrf)`.
    async fn session(&self, label: &str, scopes: Value) -> (String, String, String) {
        let name = format!("{label}{:x}", nonce());
        let (_, made) =
            self.call("POST", "/v1/tokens", Some(json!({"name": name, "scopes": scopes}))).await;
        let (cookie, csrf) = self.ui.session(made["token"].as_str().unwrap()).await;
        (name, cookie, csrf)
    }

    async fn make(&self, id: &str, extra: Value) {
        let mut body = json!({"id": id, "source": {"kind": "git", "url": "https://example.com/o/app.git"}, "port": 3000});
        body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        let (status, text) = self.call("POST", "/v1/workloads", Some(body)).await;
        assert_eq!(status, StatusCode::CREATED, "{text}");
    }
}

async fn setup(source: &str) -> Option<Env> {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return None;
    };
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    let state = api::AppState::new(&url, TOKEN, true).unwrap().with_node_capacity(None, None);
    let public = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let public_base = format!("http://{}", public.local_addr().unwrap());
    let router = api::router(state.clone());
    tokio::spawn(async move { axum::serve(public, router).await.unwrap() });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let authority = listener.local_addr().unwrap().to_string();
    let settings = api::admin::settings(&authority, None).unwrap();
    let router = api::admin::router(state, &settings);
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let address: IpAddr = source.parse().unwrap();
    let http = Client::builder().redirect(Policy::none()).local_address(address).build().unwrap();
    Some(Env {
        db,
        public: public_base,
        api: Client::new(),
        ui: Ui { base: format!("http://{authority}"), http },
    })
}

async fn seen(response: Response) -> (StatusCode, String) {
    (response.status(), response.text().await.unwrap())
}

#[tokio::test]
async fn the_landing_page_names_a_broken_app_and_only_admin_learns_who_pressed_what() {
    let Some(env) = setup("127.0.0.61").await else { return };
    let id = format!("n{:x}", nonce());
    env.make(&id, json!({})).await;
    let (admin, admin_cookie, admin_csrf) = env.session("adm", json!(["admin"])).await;
    let (_, read_cookie, _) = env.session("rd", json!(["read"])).await;
    let response = env
        .ui
        .post(&format!("/workloads/{id}/actions/restart"), &admin_cookie, Some(&admin_csrf), &[])
        .await;
    assert!(response.status().is_redirection() || response.status().is_client_error());
    env.db
        .execute(
            "INSERT INTO engine.audit_log (actor, method, path, status, workload_id)
             VALUES ($1, 'POST', $2, 303, $3)",
            &[&admin, &format!("/workloads/{id}/env/set/API_KEY"), &id],
        )
        .await
        .unwrap();
    let now = (nonce() / 1_000_000_000) as i64;
    for n in 0..5 {
        events::record(&env.db, &id, "oom", now - 100 + n, None).await.unwrap();
    }
    let sample = events::Sample {
        subject: id.clone(),
        cpu: Some(12.0),
        mem: 50 << 20,
        mem_limit: Some(512 << 20),
    };
    events::add_samples(&env.db, now, &[sample]).await.unwrap();

    let (status, page) = seen(env.ui.get("/suan", &read_cookie).await).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        page.contains(&format!("{id} bellek sınırını aştığı için öldürüldü (5 kez)")),
        "{page}"
    );
    assert!(!page.contains(&format!("/workloads/{id}/edit")), "read cannot fix it");
    let (_, mine) = seen(env.ui.get("/suan", &admin_cookie).await).await;
    assert!(mine.contains(&format!("/workloads/{id}/edit")));
    let (_, now_json) = seen(env.ui.get("/now.json", &read_cookie).await).await;
    let now_json: Value = serde_json::from_str(&now_json).unwrap();
    assert!(now_json["problems"].as_u64().unwrap() >= 1, "{now_json}");

    for path in ["/events".to_owned(), format!("/workloads/{id}/events")] {
        let (status, read) = seen(env.ui.get(&path, &read_cookie).await).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        assert!(read.contains("değişken kaydedildi: API_KEY"), "{path}: {read}");
        assert!(!read.contains(&admin), "{path}: who is the audit log's");
        let (_, full) = seen(env.ui.get(&path, &admin_cookie).await).await;
        assert!(full.contains(&admin), "{path}");
    }
    let (_, history) =
        seen(env.ui.get(&format!("/workloads/{id}/events"), &read_cookie).await).await;
    assert!(history.contains("<polyline") && history.contains("sınır 512 MB"), "{history}");
    assert_eq!(env.ui.get("/server", &read_cookie).await.status(), StatusCode::OK);
    assert_eq!(env.ui.get("/", &read_cookie).await.status(), StatusCode::OK);
    env.call("DELETE", &format!("/v1/workloads/{id}"), None).await;
}
