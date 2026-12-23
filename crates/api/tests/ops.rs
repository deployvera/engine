// SPDX-License-Identifier: FSL-1.1-ALv2
//! The operator console against a real Postgres (`ENGINE_TEST_DATABASE_URL`): a read session
//! cannot act, a missing CSRF token is refused, `shadow-*` workloads are untouchable, destructive
//! buttons need the workload id typed, environment values never come back in any body, and every
//! outcome (refusals too) is an audit row.

use reqwest::{Client, Response, StatusCode, redirect::Policy};
use serde_json::{Value, json};
use std::net::IpAddr;

const TOKEN: &str = "test-token-0123456789";
const SECRET: &str = "ops-s3cr3t-value-qwerty-9";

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

    async fn audit(&self, actor: &str, path: &str, status: i32) -> i64 {
        let sql = "SELECT count(*) FROM engine.audit_log WHERE actor = $1 AND method = 'POST' AND path = $2 AND status = $3";
        self.db.query_one(sql, &[&actor, &path, &status]).await.unwrap().get(0)
    }

    async fn workload(&self, id: &str) -> (StatusCode, Value) {
        self.call("GET", &format!("/v1/workloads/{id}"), None).await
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

fn location(response: &Response) -> String {
    response.headers()["location"].to_str().unwrap().to_owned()
}

#[tokio::test]
async fn a_read_session_sees_no_buttons_and_the_server_refuses_what_it_posts_anyway() {
    let Some(env) = setup("127.0.0.41").await else { return };
    let id = format!("o{:x}", nonce());
    env.make(&id, json!({"hosts": [format!("{id}.example.com")]})).await;
    let (name, cookie, csrf) = env.session("rd", json!(["read"])).await;

    let page = env.ui.get(&format!("/workloads/{id}"), &cookie).await.text().await.unwrap();
    assert!(
        page.contains("yalnız okuyabilir")
            && !page.contains("/actions/")
            && !page.contains("/env/set")
    );
    assert!(page.contains(&format!("/workloads/{id}/logs")), "logs are a read");
    assert!(
        !env.ui.get("/workloads", &cookie).await.text().await.unwrap().contains("/workloads/new")
    );
    assert_eq!(env.ui.get("/workloads/new", &cookie).await.status(), StatusCode::FORBIDDEN);

    for (path, fields) in [
        (format!("/workloads/{id}/actions/deploy"), vec![]),
        (format!("/workloads/{id}/actions/restart"), vec![]),
        (format!("/workloads/{id}/actions/stop"), vec![("confirm", id.as_str())]),
        (format!("/workloads/{id}/actions/delete"), vec![("confirm", id.as_str())]),
        (
            format!("/workloads/{id}/env/set"),
            vec![("key", "A"), ("value", SECRET), ("scope", "runtime")],
        ),
        (
            format!("/workloads/{id}/edit"),
            vec![("port", "1234"), ("kind", "git"), ("url", "https://example.com/o/app.git")],
        ),
        ("/workloads/new".to_owned(), vec![("id", "made-by-reader"), ("replicas", "1")]),
    ] {
        let response = env.ui.post(&path, &cookie, Some(&csrf), &fields).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path}");
        let body = response.text().await.unwrap();
        assert!(body.contains("yetkisi yok"), "{path}: says why");
        assert!(!body.contains(SECRET));
    }
    assert_eq!(env.audit(&name, &format!("/workloads/{id}/actions/stop"), 403).await, 1);
    assert_eq!(env.audit(&name, &format!("/workloads/{id}/env/set/A"), 403).await, 1);
    assert_eq!(env.audit(&name, "/workloads/made-by-reader/create", 403).await, 1);
    let (status, found) = env.workload(&id).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!((found["replicas"].clone(), found["port"].clone()), (json!(1), json!(3000)));
    assert_eq!(env.workload("made-by-reader").await.0, StatusCode::NOT_FOUND);
    // The audit row names the workload, so one query finds what the console did to it.
    let rows: i64 = env
        .db
        .query_one(
            "SELECT count(*) FROM engine.audit_log WHERE workload_id = $1 AND actor = $2",
            &[&id, &name],
        )
        .await
        .unwrap()
        .get(0);
    assert!(rows >= 5);
    env.call("DELETE", &format!("/v1/workloads/{id}"), None).await;
}

#[tokio::test]
async fn a_post_without_the_sessions_csrf_token_changes_nothing() {
    let Some(env) = setup("127.0.0.42").await else { return };
    let id = format!("c{:x}", nonce());
    env.make(&id, json!({})).await;
    let (_, cookie, csrf) = env.session("cs", json!(["admin"])).await;
    let flipped = if csrf.ends_with('0') { '1' } else { '0' };
    let wrong = format!("{}{flipped}", &csrf[..63]);
    for token in [None, Some(wrong.as_str()), Some("")] {
        for path in [
            format!("/workloads/{id}/actions/delete"),
            format!("/workloads/{id}/actions/stop"),
            format!("/workloads/{id}/env/set"),
            "/workloads/new".to_owned(),
        ] {
            let fields = [
                ("confirm", id.as_str()),
                ("key", "K"),
                ("value", SECRET),
                ("scope", "runtime"),
                ("id", "csrf-made"),
            ];
            let response = env.ui.post(&path, &cookie, token, &fields).await;
            assert_eq!(response.status(), StatusCode::FORBIDDEN, "{path} {token:?}");
        }
    }
    let (status, found) = env.workload(&id).await;
    assert_eq!((status, found["replicas"].clone()), (StatusCode::OK, json!(1)));
    assert_eq!(env.workload("csrf-made").await.0, StatusCode::NOT_FOUND);
    env.call("DELETE", &format!("/v1/workloads/{id}"), None).await;
}

#[tokio::test]
async fn shadow_workloads_are_read_only_even_for_an_admin_session() {
    let Some(env) = setup("127.0.0.43").await else { return };
    let id = format!("shadow-{:x}", nonce());
    env.make(&id, json!({"replicas": 0})).await;
    let (name, cookie, csrf) = env.session("sh", json!(["admin"])).await;

    let page = env.ui.get(&format!("/workloads/{id}"), &cookie).await.text().await.unwrap();
    assert!(
        page.contains("deneme derlemelerinin kaydı")
            && !page.contains("/actions/")
            && !page.contains("/env/set")
    );
    assert_eq!(
        env.ui.get(&format!("/workloads/{id}/edit"), &cookie).await.status(),
        StatusCode::FORBIDDEN
    );

    for (action, fields) in [
        ("actions/deploy", vec![]),
        ("actions/start", vec![]),
        ("actions/delete", vec![("confirm", id.as_str())]),
        ("env/set", vec![("key", "A"), ("value", SECRET), ("scope", "runtime")]),
        ("env/remove", vec![("key", "A"), ("confirm", id.as_str())]),
        ("edit", vec![("port", "1"), ("kind", "git"), ("url", "https://example.com/o/app.git")]),
    ] {
        let path = format!("/workloads/{id}/{action}");
        let response = env.ui.post(&path, &cookie, Some(&csrf), &fields).await;
        assert_eq!(response.status(), StatusCode::FORBIDDEN, "{action}");
        assert!(response.text().await.unwrap().contains("deneme derlemesi otomasyonu"));
    }
    let made = env
        .ui
        .post(
            "/workloads/new",
            &cookie,
            Some(&csrf),
            &[("id", "shadow-by-hand"), ("replicas", "0")],
        )
        .await;
    assert_eq!(made.status(), StatusCode::FORBIDDEN);
    assert_eq!(env.workload("shadow-by-hand").await.0, StatusCode::NOT_FOUND);
    assert_eq!(env.audit(&name, &format!("/workloads/{id}/actions/delete"), 403).await, 1);
    let (status, found) = env.workload(&id).await;
    assert_eq!(
        (status, found["replicas"].clone(), found["port"].clone()),
        (StatusCode::OK, json!(0), json!(3000))
    );
    env.call("DELETE", &format!("/v1/workloads/{id}"), None).await;
}

#[tokio::test]
async fn destructive_buttons_need_the_workload_id_typed_and_work_with_it() {
    let Some(env) = setup("127.0.0.44").await else { return };
    let id = format!("d{:x}", nonce());
    env.make(&id, json!({"hosts": [format!("{id}.example.com")]})).await;
    let (name, cookie, csrf) = env.session("op", json!(["read", "deploy", "write"])).await;
    let post = |path: String, fields: Vec<(&'static str, String)>| {
        let (env, cookie, csrf) = (&env, cookie.clone(), csrf.clone());
        async move {
            let fields: Vec<(&str, &str)> = fields.iter().map(|(k, v)| (*k, v.as_str())).collect();
            env.ui.post(&path, &cookie, Some(&csrf), &fields).await
        }
    };
    let mut page = String::new();
    for tab in ["general", "environment", "danger", "deployments"] {
        let path = format!("/workloads/{id}?tab={tab}");
        page.push_str(&env.ui.get(&path, &cookie).await.text().await.unwrap());
    }
    for needle in
        ["/actions/deploy", "/actions/stop", "/actions/delete", "/env/set", "/edit", "/logs"]
    {
        assert!(page.contains(needle), "{needle}");
    }

    // Without the id, with a wrong one: 400, and nothing happened.
    let suffixed = format!("{id}x");
    for typed in ["", "nope", suffixed.as_str()] {
        for action in ["stop", "delete", "rollback"] {
            let response = post(
                format!("/workloads/{id}/actions/{action}"),
                vec![("confirm", typed.to_owned())],
            )
            .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{action} {typed:?}");
            assert!(response.text().await.unwrap().contains("uygulama kimliğini"));
        }
    }
    let host_change = vec![
        ("kind", "git".to_owned()),
        ("url", "https://example.com/o/app.git".to_owned()),
        ("port", "3000".to_owned()),
        ("hosts", format!("{id}-new.example.com")),
    ];
    assert_eq!(
        post(format!("/workloads/{id}/edit"), host_change.clone()).await.status(),
        StatusCode::BAD_REQUEST
    );
    let (_, found) = env.workload(&id).await;
    assert_eq!(found["replicas"], 1);
    assert_eq!(found["hosts"], json!([format!("{id}.example.com")]));
    assert_eq!(env.audit(&name, &format!("/workloads/{id}/actions/stop"), 400).await, 3);

    // Host change with the id typed.
    let mut confirmed = host_change;
    confirmed.push(("confirm", id.clone()));
    let response = post(format!("/workloads/{id}/edit"), confirmed).await;
    assert_eq!(
        (response.status(), location(&response)),
        (StatusCode::SEE_OTHER, format!("/workloads/{id}?done=edited"))
    );
    assert_eq!(env.workload(&id).await.1["hosts"], json!([format!("{id}-new.example.com")]));
    // Nothing differs: nothing is sent.
    let same = vec![
        ("kind", "git".to_owned()),
        ("url", "https://example.com/o/app.git".to_owned()),
        ("port", "3000".to_owned()),
        ("hosts", format!("{id}-new.example.com")),
    ];
    assert_eq!(
        location(&post(format!("/workloads/{id}/edit"), same).await),
        format!("/workloads/{id}?done=unchanged")
    );
    // The API's own validation answers for a bad value.
    let bad = vec![("port", "70000".to_owned()), ("hosts", format!("{id}-new.example.com"))];
    assert_eq!(post(format!("/workloads/{id}/edit"), bad).await.status(), StatusCode::BAD_REQUEST);
    let words = vec![("port", "many".to_owned()), ("hosts", format!("{id}-new.example.com"))];
    assert_eq!(
        post(format!("/workloads/{id}/edit"), words).await.status(),
        StatusCode::BAD_REQUEST
    );

    // Deploy and restart queue releases; rollback has nothing earlier to go back to.
    let ok =
        post(format!("/workloads/{id}/actions/deploy"), vec![("git_ref", "main".to_owned())]).await;
    assert_eq!(location(&ok), format!("/workloads/{id}?done=deploy"));
    let bad_ref = post(
        format!("/workloads/{id}/actions/deploy"),
        vec![("git_ref", "--upload-pack=x".to_owned())],
    )
    .await;
    assert_eq!(bad_ref.status(), StatusCode::BAD_REQUEST);
    let (_, releases) = env.call("GET", &format!("/v1/workloads/{id}/releases"), None).await;
    assert_eq!(releases.as_array().unwrap().len(), 1);
    let rollback =
        post(format!("/workloads/{id}/actions/rollback"), vec![("confirm", id.clone())]).await;
    assert_eq!(rollback.status(), StatusCode::CONFLICT);

    // Stop, then start; the typed id is not asked for a start.
    let stop = post(format!("/workloads/{id}/actions/stop"), vec![("confirm", id.clone())]).await;
    assert_eq!(location(&stop), format!("/workloads/{id}?done=stop"));
    assert_eq!(env.workload(&id).await.1["replicas"], 0);
    assert_eq!(
        post(format!("/workloads/{id}/actions/start"), vec![]).await.status(),
        StatusCode::SEE_OTHER
    );
    assert_eq!(env.workload(&id).await.1["replicas"], 1);
    assert_eq!(env.audit(&name, &format!("/workloads/{id}/actions/stop"), 303).await, 1);
    assert_eq!(env.audit(&name, &format!("/workloads/{id}/actions/rollback"), 409).await, 1);

    // Delete with the id.
    let gone = post(format!("/workloads/{id}/actions/delete"), vec![("confirm", id.clone())]).await;
    assert_eq!(gone.status(), StatusCode::OK);
    assert_eq!(env.workload(&id).await.0, StatusCode::NOT_FOUND);
    assert_eq!(env.audit(&name, &format!("/workloads/{id}/actions/delete"), 200).await, 1);
    assert_eq!(
        post(format!("/workloads/{id}/actions/delete"), vec![("confirm", id.clone())])
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn create_form_goes_through_the_api_checks() {
    let Some(env) = setup("127.0.0.45").await else { return };
    let id = format!("n{:x}", nonce());
    let (name, cookie, csrf) = env.session("cr", json!(["read", "write"])).await;
    let form = env.ui.get("/workloads/new", &cookie).await;
    assert_eq!(form.status(), StatusCode::OK);
    assert!(form.text().await.unwrap().contains("action=\"/workloads/new\""));
    let fields = [
        ("id", id.as_str()),
        ("kind", "git"),
        ("url", "https://example.com/o/app.git"),
        ("git_ref", "main"),
        ("strategy", "railpack"),
        ("port", "8080"),
        ("hosts", "A.Example.com, b.example.com"),
        ("replicas", "1"),
    ];
    let response = env.ui.post("/workloads/new", &cookie, Some(&csrf), &fields).await;
    assert_eq!(location(&response), format!("/workloads/{id}?done=created"));
    let (_, made) = env.workload(&id).await;
    assert_eq!(made["hosts"], json!(["a.example.com", "b.example.com"]));
    assert_eq!(made["spec"]["strategy"], "railpack");
    assert_eq!(made["source"]["ref"], "main");
    assert_eq!(env.audit(&name, &format!("/workloads/{id}/create"), 303).await, 1);
    // Again: the id exists (409). Bad id (400). Host taken by another workload (409). Not a number (400).
    assert_eq!(
        env.ui.post("/workloads/new", &cookie, Some(&csrf), &fields).await.status(),
        StatusCode::CONFLICT
    );
    let mut other = fields.to_vec();
    other[0] = ("id", "Bad_ID");
    assert_eq!(
        env.ui.post("/workloads/new", &cookie, Some(&csrf), &other).await.status(),
        StatusCode::BAD_REQUEST
    );
    let taken_id = format!("t{:x}", nonce());
    other[0] = ("id", taken_id.as_str());
    assert_eq!(
        env.ui.post("/workloads/new", &cookie, Some(&csrf), &other).await.status(),
        StatusCode::CONFLICT
    );
    other[5] = ("port", "x");
    assert_eq!(
        env.ui.post("/workloads/new", &cookie, Some(&csrf), &other).await.status(),
        StatusCode::BAD_REQUEST
    );
    // No deploy scope: the page offers no deploy button and the server refuses one.
    let page = env.ui.get(&format!("/workloads/{id}"), &cookie).await.text().await.unwrap();
    assert!(!page.contains("/actions/deploy") && page.contains("tab=danger"));
    let deploy =
        env.ui.post(&format!("/workloads/{id}/actions/deploy"), &cookie, Some(&csrf), &[]).await;
    assert_eq!(deploy.status(), StatusCode::FORBIDDEN);
    env.call("DELETE", &format!("/v1/workloads/{id}"), None).await;
}

#[tokio::test]
async fn an_environment_value_is_stored_but_never_appears_in_any_response_or_audit_row() {
    let Some(env) = setup("127.0.0.46").await else { return };
    let id = format!("e{:x}", nonce());
    env.make(&id, json!({})).await;
    let (name, cookie, csrf) = env.session("ev", json!(["read", "write"])).await;
    let mut bodies = Vec::new();

    let path = format!("/workloads/{id}/env/set");
    let first = env
        .ui
        .post(
            &path,
            &cookie,
            Some(&csrf),
            &[("key", "API_KEY"), ("value", "plain-1"), ("scope", "runtime")],
        )
        .await;
    assert_eq!(location(&first), format!("/workloads/{id}?done=env_set"));
    let second = env
        .ui
        .post(
            &path,
            &cookie,
            Some(&csrf),
            &[("key", "DB_PASSWORD"), ("value", SECRET), ("scope", "both")],
        )
        .await;
    assert_eq!(second.status(), StatusCode::SEE_OTHER);
    bodies.push(seen(second).await.1);
    // Both are kept (setting one does not drop the other), with their scopes.
    let (_, listed) = env.call("GET", &format!("/v1/workloads/{id}/env"), None).await;
    assert_eq!(listed["keys"], json!(["API_KEY", "DB_PASSWORD"]));
    bodies.push(listed.to_string());
    let stored: String = env
        .db
        .query_one(
            "SELECT value FROM engine.workload_env WHERE workload_id = $1 AND key = 'DB_PASSWORD'",
            &[&id],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(stored, SECRET, "the value did reach the database");
    // A key file keeps its lines, although a browser sends them as CRLF.
    let pem = [("key", "PEM"), ("value", "line-1\r\nline-2"), ("scope", "runtime")];
    env.ui.post(&path, &cookie, Some(&csrf), &pem).await;
    let lines = env
        .db
        .query_one(
            "DELETE FROM engine.workload_env WHERE workload_id = $1 AND key = 'PEM'
             RETURNING value",
            &[&id],
        )
        .await
        .unwrap()
        .get::<_, String>(0);
    assert_eq!(lines, "line-1\nline-2");
    // A bad name, a bad scope and an update of the same name: answered, never echoed.
    for fields in [
        [("key", "lower-case"), ("value", SECRET), ("scope", "runtime")],
        [("key", "OK_KEY"), ("value", SECRET), ("scope", "everywhere")],
        [("key", "DB_PASSWORD"), ("value", SECRET), ("scope", "runtime")],
    ] {
        let (status, body) = seen(env.ui.post(&path, &cookie, Some(&csrf), &fields).await).await;
        assert!(status == StatusCode::BAD_REQUEST || status == StatusCode::SEE_OTHER);
        bodies.push(body);
    }
    // Removing needs the id, then drops only that variable.
    let remove = format!("/workloads/{id}/env/remove");
    let (status, body) =
        seen(env.ui.post(&remove, &cookie, Some(&csrf), &[("key", "API_KEY")]).await).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    bodies.push(body);
    let removed = env
        .ui
        .post(&remove, &cookie, Some(&csrf), &[("key", "API_KEY"), ("confirm", id.as_str())])
        .await;
    assert_eq!(location(&removed), format!("/workloads/{id}?done=env_removed"));
    let (_, listed) = env.call("GET", &format!("/v1/workloads/{id}/env"), None).await;
    assert_eq!(listed["keys"], json!(["DB_PASSWORD"]));
    assert_eq!(env.audit(&name, &format!("/workloads/{id}/env/remove/API_KEY"), 303).await, 1);
    assert_eq!(env.audit(&name, &format!("/workloads/{id}/env/set/DB_PASSWORD"), 303).await, 2);
    let missing = env
        .ui
        .post(&remove, &cookie, Some(&csrf), &[("key", "NOPE"), ("confirm", id.as_str())])
        .await;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);

    // Every page that could show it.
    for page in [
        format!("/workloads/{id}"),
        format!("/workloads/{id}/edit"),
        format!("/workloads/{id}/logs"),
        format!("/workloads/{id}?done=env_set"),
        "/workloads".to_owned(),
    ] {
        let (status, body) = seen(env.ui.get(&page, &cookie).await).await;
        assert!(status.is_success(), "{page}");
        bodies.push(body);
    }
    for body in &bodies {
        assert!(!body.contains(SECRET) && !body.contains("plain-1"), "a value leaked: {body}");
    }
    let path = format!("/workloads/{id}?tab=environment");
    let page = env.ui.get(&path, &cookie).await.text().await.unwrap();
    assert!(page.contains("DB_PASSWORD"), "names are shown");
    let leaked: i64 = env
        .db
        .query_one(
            "SELECT count(*) FROM engine.audit_log WHERE path LIKE '%' || $1 || '%'",
            &[&SECRET],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(leaked, 0);
    env.call("DELETE", &format!("/v1/workloads/{id}"), None).await;
}

#[tokio::test]
async fn the_log_page_works_without_a_script_and_the_stream_is_served_same_origin() {
    let Some(env) = setup("127.0.0.47").await else { return };
    let id = format!("l{:x}", nonce());
    env.make(&id, json!({})).await;
    let (_, cookie, _) = env.session("lg", json!(["read"])).await;
    let page = env.ui.get(&format!("/workloads/{id}/logs"), &cookie).await;
    assert_eq!(page.status(), StatusCode::OK);
    let csp = page.headers()["content-security-policy"].to_str().unwrap().to_owned();
    assert!(csp.contains("script-src 'self'") && csp.contains("connect-src 'self'"));
    let html = page.text().await.unwrap();
    assert!(
        html.contains("<script src=\"/static/logview.js\" defer></script>")
            && html.matches("<script").count() == html.matches("<script src=\"/static/").count()
    );
    assert!(html.contains(&format!("data-stream=\"/workloads/{id}/logs/stream\"")));
    let script = env.ui.get("/static/logview.js", &cookie).await;
    assert!(script.headers()["content-type"].to_str().unwrap().starts_with("text/javascript"));
    // The corner of every page: this host's load, and the builds that wait or run.
    assert!(html.contains("<script src=\"/static/now.js\" defer></script>"));
    let sql =
        "INSERT INTO engine.releases (workload_id, status) VALUES ($1, 'queued') RETURNING id";
    let release: i64 = env.db.query_one(sql, &[&id]).await.unwrap().get(0);
    let now: Value = env.ui.get("/now.json", &cookie).await.json().await.unwrap();
    let href = format!("/workloads/{id}/releases/{release}");
    assert!(now["builds"].as_array().unwrap().iter().any(|b| b["href"] == href), "{now}");
    assert!(now["load"]["percent"].is_number() && now["coolify_down"] == false, "{now}");
    // No running container here (and possibly no Docker): an error status, never a hang or a 500.
    let stream = env.ui.get(&format!("/workloads/{id}/logs/stream"), &cookie).await;
    assert!(matches!(stream.status(), StatusCode::NOT_FOUND | StatusCode::SERVICE_UNAVAILABLE));
    assert_eq!(
        env.ui.get("/workloads/nope-nope/logs", &cookie).await.status(),
        StatusCode::NOT_FOUND
    );
    // Behind the login like everything else.
    let anonymous = env
        .ui
        .http
        .get(format!("{}/workloads/{id}/logs/stream", env.ui.base))
        .send()
        .await
        .unwrap();
    assert_eq!(anonymous.status(), StatusCode::SEE_OTHER);
    env.call("DELETE", &format!("/v1/workloads/{id}"), None).await;
}

#[tokio::test]
async fn scheduled_tasks_are_managed_from_the_workload_page() {
    let Some(env) = setup("127.0.0.48").await else { return };
    let id = format!("t{:x}", nonce());
    env.make(&id, json!({})).await;
    let (name, cookie, csrf) = env.session("tk", json!(["read", "deploy", "write"])).await;
    let base = format!("/workloads/{id}/tasks");
    let save = [("name", "nightly"), ("cron", "0 3 * * *"), ("command", "echo a && echo b")];
    assert_eq!(env.ui.post(&base, &cookie, None, &save).await.status(), StatusCode::FORBIDDEN);
    assert_eq!(env.ui.post(&base, &cookie, Some(&csrf), &save).await.status(), 303);
    assert_eq!(env.audit(&name, &format!("{base}/nightly/save"), 303).await, 1);
    let page =
        env.ui.get(&format!("/workloads/{id}?tab=tasks"), &cookie).await.text().await.unwrap();
    assert!(page.contains("Zamanlanmış görevler") && page.contains("echo a &amp;&amp; echo b"));

    for (verb, fields) in [("disable", vec![]), ("run", vec![])] {
        let path = format!("{base}/nightly/{verb}");
        assert_eq!(env.ui.post(&path, &cookie, Some(&csrf), &fields).await.status(), 303, "{verb}");
    }
    // Saving again keeps it disabled.
    assert_eq!(env.ui.post(&base, &cookie, Some(&csrf), &save).await.status(), 303);
    let (_, tasks) = env.call("GET", &format!("/v1/workloads/{id}/tasks"), None).await;
    assert_eq!(tasks[0]["enabled"], false);
    let page =
        env.ui.get(&format!("/workloads/{id}?tab=tasks"), &cookie).await.text().await.unwrap();
    assert!(page.contains("Son çalışmalar") && page.contains("elle"));

    let remove = format!("{base}/nightly/remove");
    let unconfirmed = env.ui.post(&remove, &cookie, Some(&csrf), &[]).await;
    assert_eq!(unconfirmed.status(), StatusCode::BAD_REQUEST);
    let typed = [("confirm", id.as_str())];
    assert_eq!(env.ui.post(&remove, &cookie, Some(&csrf), &typed).await.status(), 303);
    let (_, tasks) = env.call("GET", &format!("/v1/workloads/{id}/tasks"), None).await;
    assert_eq!(tasks, json!([]));
    env.call("DELETE", &format!("/v1/workloads/{id}"), None).await;
}

/// What the controller does with a queued backup or restore.
async fn finish_backup_work(db: &tokio_postgres::Client, id: &str) {
    db.execute(
        "UPDATE engine.database_backups SET status = 'succeeded', started_at = now(),
             finished_at = now(), bytes = 2048, sha256 = repeat('a', 64), items = 3
         WHERE workload_id = $1 AND status = 'queued'",
        &[&id],
    )
    .await
    .unwrap();
    db.execute(
        "UPDATE engine.database_restores r SET status = 'succeeded', items = 3
         FROM engine.database_backups b
         WHERE b.id = r.backup_id AND b.workload_id = $1 AND r.status = 'queued'",
        &[&id],
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn backups_are_run_restored_and_linked_through_the_api_and_the_page() {
    let Some(env) = setup("127.0.0.49").await else { return };
    let db = &env.db;
    let nonce = nonce();
    let [id, new, newer, app] = ["b", "n", "m", "a"].map(|p| format!("{p}{nonce:x}"));
    let base = format!("/v1/workloads/{id}/backups");
    let database = json!({"database": {"engine": "postgres", "version": "18"}});
    env.call("POST", "/v1/workloads", Some(json!({"id": id, "spec": database}))).await;
    env.make(&app, json!({"spec": {"databases": [{"id": id, "env": "DB_URL"}]}})).await;

    // Not a database, unknown, or a bad schedule.
    let (status, _) = env.call("GET", &format!("/v1/workloads/{app}/backups"), None).await;
    assert_eq!(status, 400);
    assert_eq!(env.call("POST", &format!("/v1/workloads/{app}/backups"), None).await.0, 400);
    assert_eq!(env.call("GET", "/v1/workloads/not-there/backups", None).await.0, 404);
    let schedule = format!("{base}/schedule");
    for bad in [
        json!({"cron": "@daily"}),
        json!({"cron": "0 3 * * *", "keep": 0}),
        json!({"cron": "0 3 * * *", "keep": 1000}),
    ] {
        assert_eq!(env.call("PUT", &schedule, Some(bad.clone())).await.0, 400, "{bad}");
    }
    let (status, set) = env.call("PUT", &schedule, Some(json!({"cron": "0 3 * * *"}))).await;
    assert_eq!((status.as_u16(), &set["keep"], &set["enabled"]), (200, &json!(7), &json!(true)));

    // One at a time; a failed one shows in the status and on the verification page.
    let (status, asked) = env.call("POST", &base, None).await;
    assert_eq!((status.as_u16(), &asked["status"]), (202, &json!("queued")));
    assert_eq!(env.call("POST", &base, None).await.0, 409);
    let restore = |backup: &Value| format!("{base}/{backup}/restore");
    let into = |id: &str| Some(json!({ "id": id }));
    assert_eq!(env.call("POST", &restore(&asked["id"]), into(&new)).await.0, 409, "not good");
    db.execute(
        "UPDATE engine.database_backups SET status = 'failed', error = 'disk full'
         WHERE workload_id = $1",
        &[&id],
    )
    .await
    .unwrap();
    let (_, report) = env.call("GET", "/v1/status", None).await;
    let problems = report["summary"]["backup_problems"].as_array().unwrap().clone();
    let mine = problems.iter().find(|p| p["workload"] == json!(id)).unwrap();
    assert_eq!((&mine["kind"], &mine["error"]), (&json!("failed"), &json!("disk full")));
    let (name, cookie, csrf) = env.session("bk", json!(["read", "write"])).await;
    let verify = env.ui.get("/verify", &cookie).await.text().await.unwrap();
    assert!(verify.contains(&id) && verify.contains("disk full"));

    // Restore: only a good backup, only into an id that is not taken.
    let (_, asked) = env.call("POST", &base, None).await;
    finish_backup_work(db, &id).await;
    let good = restore(&asked["id"]);
    for taken in [&id, &app] {
        assert_eq!(env.call("POST", &good, into(taken)).await.0, 409, "{taken}");
    }
    for bad in ["../x", "UPPER", ""] {
        assert_eq!(env.call("POST", &good, into(bad)).await.0, 400, "{bad}");
    }
    assert_eq!(env.call("POST", &restore(&json!(999_999_999)), into(&new)).await.0, 404);
    let elsewhere = format!("/v1/workloads/{app}/backups/{}/restore", asked["id"]);
    assert_eq!(env.call("POST", &elsewhere, into(&new)).await.0, 404, "another's backup");
    // The copy runs in the pool the source has now, which it did not have when it was backed up.
    let pool = "deployvera-dv0123456789abcdef0123456789abcdef.slice";
    let set =
        "UPDATE engine.workloads SET spec = spec || jsonb_build_object('cgroup_parent', $2::text)
               WHERE id = $1";
    db.execute(set, &[&id, &pool]).await.unwrap();
    let (status, made) = env.call("POST", &good, into(&new)).await;
    assert_eq!(status, 202, "{made}");
    assert_eq!(made["workload"]["spec"]["database"], database["database"]);
    assert_eq!(made["workload"]["spec"]["cgroup_parent"], pool);
    assert_eq!(made["restore"]["status"], "queued");
    let password = |id: String| async move {
        let pairs = contract::store::env_pairs(db, &id).await.unwrap();
        pairs.into_iter().find(|(key, _)| key == "POSTGRES_PASSWORD").unwrap().1
    };
    assert_ne!(password(id.clone()).await, password(new.clone()).await);
    let (_, releases) = env.call("GET", &format!("/v1/workloads/{new}/releases"), None).await;
    assert_eq!(releases.as_array().unwrap().len(), 1, "its first deploy is queued");

    // The link moves only to a finished restore of this very database.
    let link = format!("/v1/workloads/{app}/databases/{id}/move");
    let to = |id: &str| Some(json!({ "to": id }));
    assert_eq!(env.call("POST", &link, to(&new)).await.0, 409, "not finished");
    finish_backup_work(db, &id).await;
    assert_eq!(env.call("POST", &link, to(&app)).await.0, 409);
    assert_eq!(env.call("POST", &link, to(&id)).await.0, 409);
    let (status, moved) = env.call("POST", &link, to(&new)).await;
    assert_eq!(status, 200, "{moved}");
    assert_eq!(moved["spec"]["databases"], json!([{"id": new, "env": "DB_URL"}]));
    assert_eq!(env.call("POST", &link, to(&new)).await.0, 409, "moved already");
    let back = format!("/v1/workloads/{app}/databases/{new}/move");
    assert_eq!(env.call("POST", &back, to(&id)).await.0, 409, "the old one is no restore");

    // The same from the page: buttons need the csrf token, restore and move the typed id.
    let page = format!("/workloads/{id}");
    let html = env.ui.get(&format!("{page}?tab=backups"), &cookie).await.text().await.unwrap();
    for text in ["Yedekler", "Şimdi yedekle", "Yeni veritabanına geri yükle", "disk full"] {
        assert!(html.contains(text), "{text}");
    }
    let run = format!("{page}/backups/run");
    assert_eq!(env.ui.post(&run, &cookie, None, &[]).await.status(), 403);
    assert_eq!(env.ui.post(&run, &cookie, Some(&csrf), &[]).await.status(), 303);
    assert_eq!(env.audit(&name, &run, 303).await, 1);
    finish_backup_work(db, &id).await;
    let set = [("cron", "15 2 * * *"), ("keep", "3")];
    let path = format!("{page}/backups/schedule");
    assert_eq!(env.ui.post(&path, &cookie, Some(&csrf), &set).await.status(), 303);
    let (_, all) = env.call("GET", &base, None).await;
    assert_eq!(all["schedule"], json!({"cron": "15 2 * * *", "keep": 3, "enabled": true}));
    let path = format!("{page}/backups/{}/restore", all["backups"][0]["id"]);
    let untyped = [("target", newer.as_str())];
    assert_eq!(env.ui.post(&path, &cookie, Some(&csrf), &untyped).await.status(), 400);
    let typed = [("target", newer.as_str()), ("confirm", id.as_str())];
    assert_eq!(env.ui.post(&path, &cookie, Some(&csrf), &typed).await.status(), 303);
    finish_backup_work(db, &id).await;
    let relink = json!({"spec": {"databases": [{"id": id, "env": "DB_URL"}]}});
    env.call("PATCH", &format!("/v1/workloads/{app}"), Some(relink)).await;
    let path = format!("{page}/backups/move");
    let typed = [("target", newer.as_str()), ("app", app.as_str()), ("confirm", id.as_str())];
    assert_eq!(env.ui.post(&path, &cookie, Some(&csrf), &typed).await.status(), 303);
    let (_, shown) = env.call("GET", &format!("/v1/workloads/{app}"), None).await;
    assert_eq!(shown["spec"]["databases"][0]["id"], json!(newer));
    let path = format!("{page}/backups/unschedule");
    assert_eq!(env.ui.post(&path, &cookie, Some(&csrf), &[]).await.status(), 303);
    assert_eq!(env.call("DELETE", &schedule, None).await.0, 404);

    // A reader sees everything and may do nothing.
    let (_, cookie, csrf) = env.session("br", json!(["read"])).await;
    assert_eq!(env.ui.post(&run, &cookie, Some(&csrf), &[]).await.status(), 403);

    // The backups of a deleted database stay listed and can still be restored.
    assert_eq!(env.call("DELETE", &format!("/v1/workloads/{id}"), None).await.0, 204);
    let (status, left) = env.call("GET", &base, None).await;
    assert_eq!((status.as_u16(), &left["schedule"]), (200, &Value::Null));
    assert_eq!(left["backups"].as_array().unwrap().len(), 3);
    let again = format!("r{nonce:x}");
    assert_eq!(env.call("POST", &good, into(&again)).await.0, 202);
    for id in [&app, &new, &newer, &again] {
        env.call("DELETE", &format!("/v1/workloads/{id}"), None).await;
    }
}

#[tokio::test]
async fn volumes_are_backed_up_and_restored_through_the_api_and_the_page() {
    let Some(env) = setup("127.0.0.50").await else { return };
    let db = &env.db;
    let nonce = nonce();
    let [id, copy, plain] = ["v", "w", "x"].map(|p| format!("{p}{nonce:x}"));
    let volumes = json!({"volumes": [{"name": "data", "path": "/data"}]});
    env.make(&id, json!({"spec": volumes})).await;
    env.make(&plain, json!({})).await;
    env.make(&copy, json!({"spec": volumes})).await;
    let base = format!("/v1/workloads/{id}/backups");
    let nothing = format!("/v1/workloads/{plain}/backups");
    assert_eq!(env.call("POST", &nothing, None).await.0, 400);

    let (status, asked) = env.call("POST", &base, None).await;
    assert_eq!((status.as_u16(), &asked["engine"]), (202, &json!("volumes")), "{asked}");
    finish_backup_work(db, &id).await;
    let restore = format!("{base}/{}/restore", asked["id"]);
    let into = |id: &str| Some(json!({ "id": id }));
    assert_eq!(env.call("POST", &restore, into(&plain)).await.0, 400, "no volumes");
    assert_eq!(env.call("POST", &restore, into("not-there")).await.0, 404);
    let stopped = "UPDATE engine.workloads SET replicas = $2 WHERE id = $1";
    db.execute(stopped, &[&copy, &1i32]).await.unwrap();
    assert_eq!(env.call("POST", &restore, into(&copy)).await.0, 409, "running");
    db.execute(stopped, &[&copy, &0i32]).await.unwrap();

    let (_, cookie, csrf) = env.session("vk", json!(["read", "write"])).await;
    let page = format!("/workloads/{id}");
    let html = env.ui.get(&format!("{page}?tab=backups"), &cookie).await.text().await.unwrap();
    assert!(html.contains("tek bir ana ait değildir"), "{html}");
    let path = format!("{page}/backups/{}/restore", asked["id"]);
    let typed = [("target", copy.as_str()), ("confirm", id.as_str())];
    assert_eq!(env.ui.post(&path, &cookie, Some(&csrf), &typed).await.status(), 303);
    assert_eq!(env.call("POST", &restore, into(&copy)).await.0, 409, "a target once");
    for id in [&id, &copy, &plain] {
        env.call("DELETE", &format!("/v1/workloads/{id}"), None).await;
    }
}

#[tokio::test]
async fn a_workload_page_lists_its_own_containers_and_search_finds_it() {
    let Some(env) = setup("127.0.0.52").await else { return };
    let id = format!("c{:x}", nonce());
    let host = format!("{id}.example.com");
    env.make(&id, json!({"hosts": [host]})).await;
    let (_, cookie, _) = env.session("cont", json!(["read"])).await;
    let container = |hex: &str, name: String, network: String| contract::host::Container {
        id: hex.into(),
        name,
        image: "app:1".into(),
        kind: contract::host::Kind::Engine,
        resource_uuid: None,
        networks: vec![network],
        ports: vec![],
        state: "running".into(),
        health: Some("healthy".into()),
        restarts: 7,
        status: "Up 3 days (healthy)".into(),
        started_at: None,
        cpu_percent: Some(1.5),
        mem_bytes: Some(100 << 20),
        mem_limit: Some(512 << 20),
        uses: vec![],
    };
    let engine = || "engine".to_owned();
    let snapshot = contract::host::Snapshot {
        containers: vec![
            container("111111111111", format!("engine-{id}-r12"), engine()),
            container("222222222222", format!("dv-{id}-web-1"), format!("dv-{id}_default")),
            // Neighbours whose names only start like this one.
            container("333333333333", format!("engine-{id}-r1-r2"), engine()),
            container("444444444444", format!("dv-{id}-b-web-1"), format!("dv-{id}-b_default")),
        ],
        facts: None,
        detail_age_secs: None,
    };
    contract::host::snapshot_put(&env.db, &snapshot).await.unwrap();
    let (_, page) = seen(env.ui.get(&format!("/workloads/{id}"), &cookie).await).await;
    for shown in ["/host/c/111111111111", "/host/c/222222222222", "100 MB / sınır 512 MB"] {
        assert!(page.contains(shown), "{shown}");
    }
    assert!(page.contains("<dd>7</dd>") && page.contains("Up 3 days (healthy)"));
    assert!(!page.contains("333333333333") && !page.contains("444444444444"));
    for q in [id.as_str(), host.as_str()] {
        let (_, found) = seen(env.ui.get(&format!("/search?q={q}"), &cookie).await).await;
        assert!(found.contains(&format!("href=\"/workloads/{id}\"")), "{q}");
    }
    env.call("DELETE", &format!("/v1/workloads/{id}"), None).await;
}

#[tokio::test]
async fn a_pasted_env_file_adds_and_replaces_and_keeps_the_rest_without_echoing_values() {
    let Some(env) = setup("127.0.0.53").await else { return };
    let id = format!("b{:x}", nonce());
    env.make(&id, json!({})).await;
    let (name, cookie, csrf) = env.session("bulk", json!(["read", "write"])).await;
    let set = format!("/workloads/{id}/env/set");
    for (key, scope) in [("KEPT", "runtime"), ("REPLACED", "build")] {
        let fields = [("key", key), ("value", "old"), ("scope", scope)];
        env.ui.post(&set, &cookie, Some(&csrf), &fields).await;
    }
    let path = format!("/workloads/{id}/env/bulk");
    // Larger than the common form limit.
    let long = "x".repeat(6000);
    let text = format!("# c\r\nexport REPLACED={SECRET}\r\nADDED=\"a=b #c\"\r\nLONG={long}\r\n");
    let done = env.ui.post(&path, &cookie, Some(&csrf), &[("value", &text)]).await;
    assert_eq!(location(&done), format!("/workloads/{id}?done=env_bulk"));
    let rows = env
        .db
        .query(
            "SELECT key, value, scope FROM engine.workload_env WHERE workload_id = $1 ORDER BY key",
            &[&id],
        )
        .await
        .unwrap();
    let stored: Vec<(String, String, String)> =
        rows.iter().map(|r| (r.get(0), r.get(1), r.get(2))).collect();
    let row = |k: &str, v: &str, s: &str| (k.to_owned(), v.to_owned(), s.to_owned());
    assert_eq!(
        stored,
        [
            row("ADDED", "a=b #c", "runtime"),
            row("KEPT", "old", "runtime"),
            row("LONG", &long, "runtime"),
            row("REPLACED", SECRET, "build"),
        ]
    );
    assert_eq!(env.audit(&name, &path, 303).await, 1);
    // One bad line: nothing changes, and neither the answer nor the audit repeats a value.
    for bad in [format!("NEW={SECRET}\n{SECRET}"), format!("NEW=1\nPATH=\"{SECRET}\"x")] {
        let (status, body) =
            seen(env.ui.post(&path, &cookie, Some(&csrf), &[("value", &bad)]).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert!(body.contains("2. satır") && !body.contains(SECRET), "{body}");
    }
    let (_, listed) = env.call("GET", &format!("/v1/workloads/{id}/env"), None).await;
    assert_eq!(listed["keys"], json!(["ADDED", "KEPT", "LONG", "REPLACED"]));
    let (_, page) =
        seen(env.ui.get(&format!("/workloads/{id}?tab=environment"), &cookie).await).await;
    assert!(page.contains("/env/bulk") && !page.contains(SECRET));
    // A read session is refused.
    let (_, reader, token) = env.session("bulkread", json!(["read"])).await;
    let refused = env.ui.post(&path, &reader, Some(&token), &[("value", "NEW=1")]).await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    env.call("DELETE", &format!("/v1/workloads/{id}"), None).await;
}

#[tokio::test]
async fn the_audit_page_is_for_admins_and_filters() {
    let Some(env) = setup("127.0.0.54").await else { return };
    let id = format!("a{:x}", nonce());
    env.make(&id, json!({})).await;
    let (_, writer, _) = env.session("audw", json!(["read", "write"])).await;
    assert_eq!(env.ui.get("/audit", &writer).await.status(), StatusCode::FORBIDDEN);
    env.call("DELETE", &format!("/v1/workloads/{id}"), None).await;
    let (_, admin, _) = env.session("auda", json!(["admin"])).await;
    let (status, page) = seen(env.ui.get(&format!("/audit?q={id}"), &admin).await).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains(&format!("/v1/workloads/{id}</td>")) && page.contains("DELETE"));
    assert!(!page.contains("/v1/tokens</td>"), "the filter narrows");
    let (_, none) = seen(env.ui.get("/audit?q=no-such-row%25", &admin).await).await;
    assert!(none.contains("Kayıt yok"));
}

#[tokio::test]
async fn a_waiting_release_can_be_cancelled_and_a_finished_or_shadow_one_cannot() {
    let Some(mut env) = setup("127.0.0.58").await else { return };
    let id = format!("k{:x}", nonce());
    env.make(&id, json!({})).await;
    let (name, cookie, csrf) = env.session("cn", json!(["read", "deploy"])).await;
    let (_, queued) = env.call("POST", &format!("/v1/workloads/{id}/deploy"), None).await;
    let release = queued["id"].as_i64().unwrap_or_else(|| panic!("{queued}"));
    let number = release.to_string();
    let path = format!("/workloads/{id}/actions/cancel");
    let pages =
        [format!("/workloads/{id}?tab=deployments"), format!("/workloads/{id}/releases/{release}")];
    for page in &pages {
        let body = env.ui.get(page, &cookie).await.text().await.unwrap();
        assert!(body.contains(&format!("action=\"{path}\"")), "{page}");
    }
    let (_, reader, _) = env.session("cr", json!(["read"])).await;
    for page in &pages {
        assert!(!env.ui.get(page, &reader).await.text().await.unwrap().contains(&path), "{page}");
    }
    let shadow = contract::store::enqueue_shadow(&mut env.db, &id, None, None, 1_000_000)
        .await
        .unwrap()
        .unwrap();
    let shadow_page = format!("/workloads/{id}/releases/{}", shadow.id);
    assert!(!env.ui.get(&shadow_page, &cookie).await.text().await.unwrap().contains(&path));

    let fields = [("release", number.as_str())];
    let done = env.ui.post(&path, &cookie, Some(&csrf), &fields).await;
    assert_eq!(location(&done), format!("/workloads/{id}?done=cancel"));
    let (_, now) = env.call("GET", &format!("/v1/workloads/{id}/releases/{release}"), None).await;
    assert_eq!(now["status"], "cancelled");
    assert_eq!(env.audit(&name, &path, 303).await, 1);

    let sql = "UPDATE engine.releases SET status = 'failed' WHERE id = $1";
    env.db.execute(sql, &[&release]).await.unwrap();
    let (status, body) = seen(env.ui.post(&path, &cookie, Some(&csrf), &fields).await).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(body.contains("artık iptal edilemez"), "{body}");
    assert_eq!(env.audit(&name, &path, 409).await, 1);
    env.call("DELETE", &format!("/v1/workloads/{id}"), None).await;
}

#[tokio::test]
async fn the_form_sets_the_rest_of_the_spec_and_comes_back_filled_when_refused() {
    let Some(env) = setup("127.0.0.59").await else { return };
    let id = format!("f{:x}", nonce());
    let (name, cookie, csrf) = env.session("fm", json!(["read", "write"])).await;
    let password = "correct horse battery";
    let mut fields = vec![
        ("id", id.as_str()),
        ("kind", "git"),
        ("url", "https://example.com/o/app.git"),
        ("base_directory", "apps/web"),
        ("port", "3000"),
        ("replicas", "0"),
        ("health_path", "/up"),
        ("memory_mb", "8"),
        ("volumes", "data:/var/data"),
        ("auth_user", "ali"),
        ("auth_password", password),
    ];
    let (status, body) =
        seen(env.ui.post("/workloads/new", &cookie, Some(&csrf), &fields).await).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("limits.memory_mb") && body.contains("data:/var/data</textarea>"));
    assert!(body.contains("value=\"apps/web\"") && !body.contains(password));
    assert_eq!(env.audit(&name, &format!("/workloads/{id}/create"), 400).await, 1);
    fields[7] = ("memory_mb", "256");
    let made = env.ui.post("/workloads/new", &cookie, Some(&csrf), &fields).await;
    assert_eq!(location(&made), format!("/workloads/{id}?done=created"));
    let (_, found) = env.workload(&id).await;
    assert_eq!(found["source"]["base_directory"], "apps/web");
    assert_eq!(found["spec"]["health"]["path"], "/up");
    assert_eq!(found["spec"]["limits"]["memory_mb"], 256);
    assert_eq!(found["spec"]["volumes"], json!([{"name": "data", "path": "/var/data"}]));
    let hash = found["spec"]["edge"]["basic_auth"]["password_hash"].as_str().unwrap();
    assert!(bcrypt::verify(password, hash).unwrap());

    let edit = format!("/workloads/{id}/edit");
    let page = env.ui.get(&edit, &cookie).await.text().await.unwrap();
    assert!(page.contains("value=\"ali\"") && !page.contains(hash) && !page.contains(password));
    let mut same = fields.clone();
    same.retain(|(key, _)| !["id", "replicas", "auth_password"].contains(key));
    let response = env.ui.post(&edit, &cookie, Some(&csrf), &same).await;
    assert_eq!(location(&response), format!("/workloads/{id}?done=unchanged"));
    let mut wrong = same;
    wrong.push(("health_timeout", "9999"));
    let (status, body) = seen(env.ui.post(&edit, &cookie, Some(&csrf), &wrong).await).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("Kaydedilmedi") && body.contains("value=\"9999\""));
    env.call("DELETE", &format!("/v1/workloads/{id}"), None).await;
}

#[tokio::test]
async fn a_database_is_created_and_linked_without_a_password_ever_being_shown() {
    let Some(env) = setup("127.0.0.60").await else { return };
    let (app, db) = (format!("l{:x}", nonce()), format!("d{:x}", nonce()));
    env.make(&app, json!({})).await;
    let set = [("key", "DATABASE_URL"), ("value", SECRET), ("scope", "runtime")];
    let (name, cookie, csrf) = env.session("dbw", json!(["read", "write"])).await;
    let stored =
        env.ui.post(&format!("/workloads/{app}/env/set"), &cookie, Some(&csrf), &set).await;
    assert_eq!(stored.status(), StatusCode::SEE_OTHER);
    let new = "/workloads/new/database";
    let link = format!("/workloads/{app}/databases");
    let fields = [("id", db.as_str()), ("engine", "postgres:18"), ("memory_mb", "256")];
    let to_db = [("database", db.as_str()), ("env", "")];

    let (_, reader, token) = env.session("dbr", json!(["read"])).await;
    assert_eq!(env.ui.get(new, &reader).await.status(), StatusCode::FORBIDDEN);
    for (path, fields) in [(new, &fields[..]), (link.as_str(), &to_db[..])] {
        let refused = env.ui.post(path, &reader, Some(&token), fields).await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN, "{path}");
        let refused = env.ui.post(path, &cookie, None, fields).await;
        assert_eq!(refused.status(), StatusCode::FORBIDDEN, "no CSRF: {path}");
    }
    assert_eq!(env.workload(&db).await.0, StatusCode::NOT_FOUND);

    let mut seen_pages = Vec::new();
    let (_, form) = seen(env.ui.get(new, &cookie).await).await;
    assert!(form.contains("value=\"mongodb:8.0\"") && !form.contains("type=\"password\""));
    let made = env.ui.post(new, &cookie, Some(&csrf), &fields).await;
    assert_eq!(location(&made), format!("/workloads/{db}?done=database_created"));
    assert_eq!(env.audit(&name, &format!("/workloads/{db}/create"), 303).await, 1);
    let sql = "SELECT value FROM engine.workload_env WHERE workload_id = $1 AND key = 'POSTGRES_PASSWORD'";
    let password: String = env.db.query_one(sql, &[&db]).await.unwrap().get(0);
    assert_eq!(password.len(), 48);
    let (status, body) = seen(env.ui.post(new, &cookie, Some(&csrf), &fields).await).await;
    assert_eq!(status, StatusCode::CONFLICT);
    seen_pages.push(body);

    // DATABASE_URL is stored: without the typed id nothing changes.
    let (status, body) = seen(env.ui.post(&link, &cookie, Some(&csrf), &to_db).await).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("zaten var"), "{body}");
    assert!(env.workload(&app).await.1["spec"]["databases"].as_array().is_none_or(Vec::is_empty));
    seen_pages.push(body);
    let sure = [("database", db.as_str()), ("env", ""), ("confirm", app.as_str())];
    let linked = env.ui.post(&link, &cookie, Some(&csrf), &sure).await;
    assert_eq!(location(&linked), format!("/workloads/{app}?done=database_linked"));
    assert_eq!(
        env.workload(&app).await.1["spec"]["databases"],
        json!([{"id": db, "env": "DATABASE_URL"}])
    );
    assert_eq!(env.audit(&name, &link, 303).await, 1);
    let missing = [("database", "no-such-db"), ("env", "OTHER_URL")];
    let (status, body) = seen(env.ui.post(&link, &cookie, Some(&csrf), &missing).await).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    seen_pages.push(body);
    let gone = env.ui.post("/workloads/nope/databases", &cookie, Some(&csrf), &to_db).await;
    assert_eq!(gone.status(), StatusCode::NOT_FOUND);

    for path in [
        format!("/workloads/{app}?tab=environment&done=database_linked"),
        format!("/workloads/{db}"),
        format!("/workloads/{db}?tab=environment"),
    ] {
        let (status, body) = seen(env.ui.get(&path, &cookie).await).await;
        assert_eq!(status, StatusCode::OK, "{path}");
        seen_pages.push(body);
    }
    let [.., app_page, db_page, _] = &seen_pages[..] else { panic!("pages") };
    assert!(app_page.contains(&format!("action=\"{link}\"")) && app_page.contains(&db));
    assert!(app_page.contains(&format!("/databases/{db}/unlink")));
    assert!(db_page.contains("Bağlantı bilgileri") && db_page.contains(&app));
    for body in &seen_pages {
        // The database's page writes its URL with the password left out.
        let masked = body.replace("postgresql://postgres:••••••@", "");
        assert!(!body.contains(&password) && !masked.contains("postgresql://"));
        assert!(!body.contains(SECRET));
    }

    let unlink = format!("/workloads/{app}/databases/{db}/unlink");
    let confirmed = [("confirm", app.as_str())];
    let refused = env.ui.post(&unlink, &reader, Some(&token), &confirmed).await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let refused = env.ui.post(&unlink, &cookie, None, &confirmed).await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let (status, _) = seen(env.ui.post(&unlink, &cookie, Some(&csrf), &[]).await).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(env.workload(&app).await.1["spec"]["databases"][0]["id"], db.as_str());
    let done = env.ui.post(&unlink, &cookie, Some(&csrf), &confirmed).await;
    assert_eq!(location(&done), format!("/workloads/{app}?done=database_unlinked"));
    assert!(env.workload(&app).await.1["spec"]["databases"].as_array().is_none_or(Vec::is_empty));
    assert_eq!(env.workload(&db).await.0, StatusCode::OK);
    assert_eq!(env.audit(&name, &unlink, 303).await, 1);
    let (status, body) = seen(env.ui.post(&unlink, &cookie, Some(&csrf), &confirmed).await).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(body.contains("bağlantısı yok"), "{body}");
    env.call("DELETE", &format!("/v1/workloads/{app}"), None).await;
    env.call("DELETE", &format!("/v1/workloads/{db}"), None).await;
}

#[tokio::test]
async fn tokens_are_listed_and_revoked_by_an_admin_but_never_the_sessions_own() {
    let Some(env) = setup("127.0.0.61").await else { return };
    let (admin, cookie, csrf) = env.session("tka", json!(["admin"])).await;
    let victim = format!("tkv{:x}", nonce());
    let (_, made) =
        env.call("POST", "/v1/tokens", Some(json!({"name": victim, "scopes": ["read"]}))).await;
    let token = made["token"].as_str().unwrap().to_owned();
    let id_of = async |name: &str| -> i64 {
        let sql = "SELECT id FROM engine.api_tokens WHERE name = $1";
        env.db.query_one(sql, &[&name]).await.unwrap().get(0)
    };
    let path = format!("/tokens/{}/revoke", id_of(&victim).await);
    let own = format!("/tokens/{}/revoke", id_of(&admin).await);
    let revoked = async || -> i64 {
        let sql = "SELECT count(*) FROM engine.api_tokens
                   WHERE name = ANY($1) AND revoked_at IS NOT NULL";
        env.db.query_one(sql, &[&vec![&victim, &admin]]).await.unwrap().get(0)
    };

    let (status, page) = seen(env.ui.get("/tokens", &cookie).await).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains(&victim) && page.contains(&path) && !page.contains(&own));
    let hashes = env.db.query("SELECT token_hash FROM engine.api_tokens", &[]).await.unwrap();
    assert!(hashes.iter().all(|row| !page.contains(row.get::<_, &str>(0))));
    assert!(!page.contains("enk_"));

    let fields = [("confirm", victim.as_str())];
    let (_, writer, writer_csrf) = env.session("tkw", json!(["read", "write"])).await;
    assert_eq!(env.ui.get("/tokens", &writer).await.status(), StatusCode::FORBIDDEN);
    let refused = env.ui.post(&path, &writer, Some(&writer_csrf), &fields).await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let refused = env.ui.post(&path, &cookie, None, &fields).await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);
    let wrong = env.ui.post(&path, &cookie, Some(&csrf), &[("confirm", "x")]).await;
    assert_eq!(wrong.status(), StatusCode::BAD_REQUEST);
    let mine = env.ui.post(&own, &cookie, Some(&csrf), &[("confirm", admin.as_str())]).await;
    assert_eq!(mine.status(), StatusCode::CONFLICT);
    assert_eq!(env.audit(&admin, &own, 409).await, 1);
    assert_eq!(revoked().await, 0);

    let done = env.ui.post(&path, &cookie, Some(&csrf), &fields).await;
    assert_eq!(location(&done), "/tokens?done=token_revoked");
    assert_eq!(revoked().await, 1);
    assert_eq!(env.audit(&admin, &path, 303).await, 1);
    let gone = env.api.get(format!("{}/v1/workloads", env.public)).bearer_auth(&token);
    assert_eq!(gone.send().await.unwrap().status(), reqwest::StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn a_workload_shows_its_hosts_and_the_commit_of_its_releases() {
    let Some(env) = setup("127.0.0.62").await else { return };
    let id = format!("d{:x}", nonce());
    let host = format!("{id}.invalid");
    env.make(&id, json!({"hosts": [host]})).await;
    let (_, cookie, _) = env.session("dns", json!(["read"])).await;
    let page = env.ui.get(&format!("/workloads/{id}"), &cookie).await.text().await.unwrap();
    assert!(page.contains("<h2>Alan adları</h2>") && page.contains("DNS kaydı bulunamadı"));

    let sha = "0123456789abcdef0123456789abcdef01234567";
    let sql = "INSERT INTO engine.releases (workload_id, status, source_ref, image)
               VALUES ($1, 'superseded', $2, 'engine/c:1'),
                      ($1, 'superseded', 'restart', 'engine/c:1') RETURNING id";
    let rows = env.db.query(sql, &[&id, &sha]).await.unwrap();
    let history = format!("/workloads/{id}?tab=deployments");
    let restarted = format!("/workloads/{id}/releases/{}", rows[1].get::<_, i64>(0));
    for path in [history, restarted] {
        let page = env.ui.get(&path, &cookie).await.text().await.unwrap();
        assert!(page.contains(&format!("title=\"{sha}\">0123456</span>")), "{path}");
    }
    env.call("DELETE", &format!("/v1/workloads/{id}"), None).await;
}

#[tokio::test]
async fn a_failed_deploy_is_explained_and_unpublished_changes_are_named_but_never_their_values() {
    let Some(env) = setup("127.0.0.77").await else { return };
    let id = format!("pub{:x}", nonce());
    let source = json!({"kind": "git", "url": "https://example.com/a.git"});
    env.make(&id, json!({"source": source, "port": 3000, "replicas": 0})).await;
    let deploy = format!("/v1/workloads/{id}/deploy");
    let (status, release) = env.call("POST", &deploy, Some(json!({"no_cache": true}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{release}");
    let first = release["id"].as_i64().unwrap();
    assert!(contract::store::no_cache(&env.db, first).await.unwrap());

    // What the controller does: note the settings, then the release goes live.
    let workload = contract::store::get_workload(&env.db, &id).await.unwrap().unwrap();
    contract::snapshot::record(&env.db, &workload, first, None).await.unwrap();
    let live = "UPDATE engine.releases SET status = 'live', image = 'engine/p:1' WHERE id = $1";
    env.db.execute(live, &[&first]).await.unwrap();
    let current = "UPDATE engine.workloads SET current_release = $2 WHERE id = $1";
    env.db.execute(current, &[&id, &first]).await.unwrap();

    let (cookie, _) = env.ui.session(TOKEN).await;
    let page = format!("/workloads/{id}");
    let (_, html) = seen(env.ui.get(&page, &cookie).await).await;
    assert!(!html.contains("Yayınlanmamış") && !html.contains("Son yayın başarısız"), "{html}");

    let body = json!({"set": {"API_KEY": "never-shown-value"}});
    env.call("PATCH", &format!("/v1/workloads/{id}/env"), Some(body)).await;
    let (_, html) = seen(env.ui.get(&page, &cookie).await).await;
    assert!(html.contains("Yayınlanmamış değişiklik var") && html.contains(">API_KEY<"), "{html}");
    assert!(!html.contains("never-shown-value"));

    let (_, release) = env.call("POST", &deploy, None).await;
    let second = release["id"].as_i64().unwrap();
    assert!(!contract::store::no_cache(&env.db, second).await.unwrap());
    let (_, html) = seen(env.ui.get(&page, &cookie).await).await;
    assert!(html.contains("data-busy") && !html.contains("Yayınlanmamış"), "{html}");
    let failed = "UPDATE engine.releases SET status = 'failed', error = 'git fetch failed',
                      log = 'remote: Repository not found.' WHERE id = $1";
    env.db.execute(failed, &[&second]).await.unwrap();
    let (_, shown) = env.call("GET", &format!("/v1/workloads/{id}"), None).await;
    assert_eq!(shown["last_deploy_failed"], true);
    for path in [page.clone(), format!("{page}/releases/{second}")] {
        let (_, html) = seen(env.ui.get(&path, &cookie).await).await;
        assert!(
            html.contains("Kod indirilemedi") && html.contains("Repository not found"),
            "{html}"
        );
    }
    let (_, html) = seen(env.ui.get(&page, &cookie).await).await;
    assert!(html.contains("Son yayın başarısız \u{b7} Site eski sürümle çalışıyor"), "{html}");

    let image = format!("img{:x}", nonce());
    let source = json!({"kind": "image", "image": "busybox:1"});
    env.make(&image, json!({"source": source, "replicas": 0})).await;
    let path = format!("/v1/workloads/{image}/deploy");
    let (status, _) = env.call("POST", &path, Some(json!({"no_cache": true}))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

/// Deletes `id` in the UI and returns the address of the "Geri al" button on the answer.
async fn delete_in_ui(env: &Env, cookie: &str, csrf: &str, id: &str) -> String {
    let path = format!("/workloads/{id}/actions/delete");
    let (status, page) =
        seen(env.ui.post(&path, cookie, Some(csrf), &[("confirm", id)]).await).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    let from = page.find(&format!("/workloads/{id}/trash/")).expect("a way back");
    page[from..].split('"').next().unwrap().to_owned()
}

#[tokio::test]
async fn a_deleted_app_comes_back_without_what_others_took_meanwhile() {
    let Some(env) = setup("127.0.0.71").await else { return };
    let (id, other, db) =
        (format!("t{:x}", nonce()), format!("u{:x}", nonce()), format!("d{:x}", nonce()));
    let database = json!({"id": db, "spec": {"database": {"engine": "postgres", "version": "18"}}});
    let (status, text) = env.call("POST", "/v1/workloads", Some(database.clone())).await;
    assert_eq!(status, StatusCode::CREATED, "{text}");
    let (kept, lost) = (format!("{id}.example.com"), format!("{id}.example.org"));
    env.make(
        &id,
        json!({"hosts": [kept, lost], "spec": {"databases": [{"id": db, "env": "DATABASE_URL"}],
               "edge": {"noindex_hosts": [lost]}}}),
    )
    .await;
    let value = json!({"vars": {"TOKEN": SECRET}});
    let (status, text) = env.call("PUT", &format!("/v1/workloads/{id}/env"), Some(value)).await;
    assert!(status.is_success(), "{text}");
    let (name, cookie, csrf) = env.session("tr", json!(["read", "write"])).await;

    // The page tells the truth about the delete.
    let danger = format!("/workloads/{id}?tab=danger");
    let page = env.ui.get(&danger, &cookie).await.text().await.unwrap();
    assert!(page.contains("7 gün içinde") && !page.contains("Bu işlem geri alınamaz"));

    let restore = delete_in_ui(&env, &cookie, &csrf, &id).await;
    assert_eq!(env.workload(&id).await.0, StatusCode::NOT_FOUND);
    let trash = env.ui.get("/settings/trash", &cookie).await.text().await.unwrap();
    assert!(trash.contains(&restore) && trash.contains(&name) && trash.contains("7 gün"));
    assert!(!trash.contains(SECRET));
    let (_, reader, reader_csrf) = env.session("trr", json!(["read"])).await;
    let seen_by_reader = env.ui.get("/settings/trash", &reader).await.text().await.unwrap();
    assert!(seen_by_reader.contains(&id) && !seen_by_reader.contains(&restore));
    let refused = env.ui.post(&restore, &reader, Some(&reader_csrf), &[]).await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);

    // Meanwhile: the domain goes to another app, the database is replaced by a new one.
    env.make(&other, json!({"hosts": [lost]})).await;
    for (method, path, body) in [
        ("DELETE", format!("/v1/workloads/{db}"), None),
        ("POST", "/v1/workloads".to_owned(), Some(database)),
    ] {
        assert!(env.call(method, &path, body).await.0.is_success());
    }

    // An entry answers only under its own name.
    let strange = restore.replace(&id, &other);
    let answer = env.ui.post(&strange, &cookie, Some(&csrf), &[]).await;
    assert_eq!(answer.status(), StatusCode::NOT_FOUND);

    let (status, page) = seen(env.ui.post(&restore, &cookie, Some(&csrf), &[]).await).await;
    assert_eq!(status, StatusCode::OK, "{page}");
    assert!(page.contains("Geri gelmeyenler") && page.contains(&lost) && page.contains(&db));
    let (_, back) = env.workload(&id).await;
    assert_eq!(back["hosts"], json!([kept]));
    assert!(back["spec"]["databases"].as_array().is_none_or(Vec::is_empty), "{back}");
    let sql = "SELECT count(*) FROM engine.workload_env WHERE workload_id = $1 AND key = 'TOKEN'";
    assert_eq!(env.db.query_one(sql, &[&id]).await.unwrap().get::<_, i64>(0), 1);
    assert_eq!(env.workload(&other).await.1["hosts"], json!([lost]));
    assert_eq!(env.audit(&name, &restore, 200).await, 1);

    let again = env.ui.post(&restore, &cookie, Some(&csrf), &[]).await;
    assert_eq!(again.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn a_name_in_use_again_is_refused_and_a_purge_needs_the_name() {
    let Some(env) = setup("127.0.0.72").await else { return };
    let id = format!("p{:x}", nonce());
    let (_, cookie, csrf) = env.session("pu", json!(["read", "write"])).await;
    env.make(&id, json!({})).await;
    let restore = delete_in_ui(&env, &cookie, &csrf, &id).await;
    env.make(&id, json!({"port": 4000})).await;
    let post = |path: String, confirm: String| {
        let (env, cookie, csrf) = (&env, &cookie, &csrf);
        async move { env.ui.post(&path, cookie, Some(csrf), &[("confirm", &confirm)]).await }
    };
    assert_eq!(post(restore.clone(), String::new()).await.status(), StatusCode::CONFLICT);
    assert_eq!(env.workload(&id).await.1["port"], 4000, "the new one is untouched");
    let trash = env.ui.get("/settings/trash", &cookie).await.text().await.unwrap();
    assert!(trash.contains("Bu adda yeni bir uygulama var") && !trash.contains(&restore));

    let purge = restore.replace("/restore", "/purge");
    assert_eq!(post(purge.clone(), "x".into()).await.status(), StatusCode::BAD_REQUEST);
    let gone = post(purge.clone(), id.clone()).await;
    assert_eq!(location(&gone), "/settings/trash?done=trash_purged");
    assert_eq!(post(purge, id.clone()).await.status(), StatusCode::NOT_FOUND);
    assert_eq!(env.workload(&id).await.0, StatusCode::OK);

    // Imported workloads and deletes through the management API leave nothing here.
    let imported = format!("cf-{:x}", nonce());
    env.make(&imported, json!({})).await;
    let page = env
        .ui
        .get(&format!("/workloads/{imported}?tab=danger"), &cookie)
        .await
        .text()
        .await
        .unwrap();
    assert!(page.contains("Bu işlem geri alınamaz"));
    let path = format!("/workloads/{imported}/actions/delete");
    let (_, page) =
        seen(env.ui.post(&path, &cookie, Some(&csrf), &[("confirm", &imported)]).await).await;
    assert!(page.contains("silindi") && !page.contains("/trash/"));
    env.call("DELETE", &format!("/v1/workloads/{id}"), None).await;
    let sql = "SELECT count(*) FROM engine.trash WHERE workload_id = ANY($1)";
    let left: i64 = env.db.query_one(sql, &[&vec![id, imported]]).await.unwrap().get(0);
    assert_eq!(left, 0);
}

#[tokio::test]
async fn a_service_whose_name_was_used_again_stays_deleted() {
    let Some(env) = setup("127.0.0.73").await else { return };
    let id = format!("c{:x}", nonce());
    let (_, cookie, csrf) = env.session("se", json!(["read", "write", "admin"])).await;
    let host = format!("{id}.example.com");
    let service = json!({"id": id, "spec": {"strategy": "compose", "compose": {
        "text": "services:\n  web:\n    image: busybox:1\n",
        "routes": [{"service": "web", "port": 80, "hosts": [host]}]}}});
    let make = async || {
        let (status, text) = env.call("POST", "/v1/workloads", Some(service.clone())).await;
        assert_eq!(status, StatusCode::CREATED, "{text}");
    };
    make().await;
    let restore = delete_in_ui(&env, &cookie, &csrf, &id).await;

    // Its text needs admin, as when it was made.
    let (_, writer, writer_csrf) = env.session("sw", json!(["read", "write"])).await;
    let refused = env.ui.post(&restore, &writer, Some(&writer_csrf), &[]).await;
    assert_eq!(refused.status(), StatusCode::FORBIDDEN);

    make().await;
    env.call("DELETE", &format!("/v1/workloads/{id}"), None).await;
    let refused = env.ui.post(&restore, &cookie, Some(&csrf), &[]).await;
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    assert_eq!(env.workload(&id).await.0, StatusCode::NOT_FOUND);
}
