// SPDX-License-Identifier: FSL-1.1-ALv2
//! Parts, volumes, opened files, saved commands and registry logins through the API and the admin
//! UI: who may do what, every refusal, and what is audited. A task of this test plays the
//! controller and answers through `contract::requests`.

use contract::requests::{self, Answer, Ask, Listing, Part, PartAction};
use reqwest::{Client, Method, RequestBuilder, StatusCode, redirect::Policy};
use serde_json::{Value, json};
use std::time::Duration;

const TOKEN: &str = "console-api-key-0123456789";
const SECRET: &str = "s3cr3t-file-content</textarea>";
const TEXT: &str = "services:\n  web:\n    image: nginx:alpine\n  db:\n    image: redis:8\n";

struct Site {
    http: Client,
    api: String,
    ui: String,
    db: tokio_postgres::Client,
}

async fn send(request: RequestBuilder) -> (StatusCode, String) {
    let response = request.send().await.unwrap();
    (response.status(), response.text().await.unwrap())
}

impl Site {
    async fn call(&self, method: Method, path: &str, token: &str, body: Value) -> (u16, String) {
        let request = self.http.request(method, format!("{}{path}", self.api)).bearer_auth(token);
        let (status, text) = send(request.json(&body)).await;
        (status.as_u16(), text)
    }

    async fn read(&self, path: &str, token: &str) -> (u16, String) {
        self.call(Method::GET, path, token, json!(null)).await
    }

    fn form(&self, path: &str, cookie: &str, fields: &[(&str, &str)]) -> RequestBuilder {
        let one = |b: u8| match b {
            b'0'..=b'9' | b'a'..=b'z' => char::from(b).to_string(),
            _ => format!("%{b:02X}"),
        };
        let encode = |text: &str| text.bytes().map(one).collect::<String>();
        let pairs: Vec<_> = fields.iter().map(|(k, v)| format!("{k}={}", encode(v))).collect();
        self.http
            .post(format!("{}{path}", self.ui))
            .header("Cookie", cookie)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(pairs.join("&"))
    }

    async fn page(&self, path: &str, cookie: &str) -> (u16, String) {
        let request = self.http.get(format!("{}{path}", self.ui)).header("Cookie", cookie);
        let (status, text) = send(request).await;
        (status.as_u16(), text)
    }

    /// The cookie and the CSRF token of a new session.
    async fn login(&self, token: &str) -> (String, String) {
        let response = self.form("/login", "", &[("token", token)]).send().await.unwrap();
        let header = response.headers()["set-cookie"].to_str().unwrap();
        let cookie = header.split(';').next().unwrap().to_owned();
        let (_, page) = self.page("/status", &cookie).await;
        let csrf = page.split("name=\"csrf\" value=\"").nth(1).unwrap();
        (cookie, csrf.split('"').next().unwrap().to_owned())
    }

    async fn audited(&self, method: &str, path: &str, status: i32) -> i64 {
        let sql = "SELECT count(*) FROM engine.audit_log
                   WHERE method = $1 AND path = $2 AND status = $3";
        self.db.query_one(sql, &[&method, &path, &status]).await.unwrap().get(0)
    }
}

async fn site() -> Option<(Site, String)> {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return None;
    };
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    let state = api::AppState::new(&url, TOKEN, true).unwrap().with_node_capacity(None, None);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}", listener.local_addr().unwrap());
    let router = api::router(state.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let authority = listener.local_addr().unwrap().to_string();
    let settings = api::admin::settings(&authority, None).unwrap();
    let router = api::admin::router(state, &settings);
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let http = Client::builder().redirect(Policy::none()).build().unwrap();
    Some((Site { http, api, ui: format!("http://{authority}"), db }, url))
}

/// Answers like the controller until the test ends. "db" is being deployed, "huge" is too large.
async fn play_controller(url: String) {
    let client = contract::connect(&url).await.unwrap();
    loop {
        for one in requests::claim(&client, 10, true).await.unwrap() {
            let value = |value: Value| Ok(Answer { value, content: None });
            let content =
                |text: &str| Ok(Answer { content: Some(text.into()), ..Answer::default() });
            let done = match one.ask {
                Ask::Parts => value(json!([Part {
                    service: "web".into(),
                    image: "nginx:alpine".into(),
                    release: 1,
                    state: "running".into(),
                    started_at: Some("2026-12-01T00:00:00.5Z".into()),
                    restarts: 3,
                    ..Part::default()
                }])),
                Ask::Act { service, .. } if service == "db" => Err(requests::DEPLOYING.into()),
                Ask::Act { action, .. } => {
                    assert!(matches!(action, PartAction::Stop | PartAction::Restart));
                    value(json!(null))
                }
                Ask::Logs { service, .. } => {
                    content(&format!("line of {}", service.unwrap_or_default()))
                }
                Ask::Sizes => value(json!({"data": 3 << 20})),
                Ask::Files { path, .. } if path == "gone" => Err(requests::NOT_FOUND.into()),
                Ask::Files { .. } => value(json!(Listing {
                    entries: vec![requests::Entry {
                        name: "a b.txt".into(),
                        kind: "file".into(),
                        bytes: 4,
                        modified: 0,
                    }],
                    more: false,
                })),
                Ask::File { path, .. } if path == "huge" => Err(requests::TOO_LARGE.into()),
                Ask::File { .. } => content("<script>"),
                Ask::Registry { .. } => Err("denied".into()),
            };
            requests::answer(&client, one.id, done).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test]
async fn parts_disks_files_commands_and_registries() {
    let Some((site, url)) = site().await else { return };
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        % 1_000_000_000;
    let id = format!("con-{n}");
    let plain = format!("pl-{n}");
    let one = format!("/v1/workloads/{id}");
    let token = |name: &str, scopes: Value| {
        let body = json!({"name": format!("{name}-{n}"), "scopes": scopes});
        let site = &site;
        async move {
            let (_, made) = site.call(Method::POST, "/v1/tokens", TOKEN, body).await;
            let made: Value = serde_json::from_str(&made).unwrap();
            made["token"].as_str().unwrap().to_owned()
        }
    };
    let reader = token("read", json!(["read"])).await;
    let writer = token("write", json!(["read", "deploy", "write"])).await;
    let spec = json!({"strategy": "compose", "compose": {"text": TEXT, "routes": [
        {"service": "web", "port": 80, "hosts": [format!("{id}.example.com")]}]}});
    let body = json!({"id": id, "spec": spec});
    let (status, text) = site.call(Method::POST, "/v1/workloads", TOKEN, body).await;
    assert_eq!(status, 201, "{text}");
    let image = json!({"kind": "image", "image": "nginx:alpine"});
    let volume = json!([{"name": "data", "path": "/data"}]);
    let body = json!({"id": plain, "source": image, "port": 80, "spec": {"volumes": volume}});
    let (status, text) = site.call(Method::POST, "/v1/workloads", TOKEN, body).await;
    assert_eq!(status, 201, "{text}");

    // Nobody answers: said so in seconds, and nothing is left waiting.
    let (status, text) = site.read(&format!("{one}/parts"), TOKEN).await;
    assert_eq!(status, 503);
    assert!(text.contains("nothing was done"), "{text}");
    let sql = "SELECT count(*) FROM engine.node_requests WHERE workload_id = $1";
    assert_eq!(site.db.query_one(sql, &[&id]).await.unwrap().get::<_, i64>(0), 0);

    // Before the first deploy the name of a task's service is only judged by its form.
    let tasks = format!("{one}/tasks");
    let task = |service: Value| json!({"command": "echo hi", "service": service});
    let early = format!("{tasks}/early");
    let (status, text) = site.call(Method::PUT, &early, &writer, task(json!("later"))).await;
    assert_eq!(status, 200, "{text}");
    for bad in [json!(null), json!("a b"), json!("$(id)")] {
        assert_eq!(site.call(Method::PUT, &early, &writer, task(bad)).await.0, 400);
    }

    // A live release with two services and a volume.
    let (status, text) = site.call(Method::POST, &format!("{one}/deploy"), TOKEN, json!({})).await;
    assert_eq!(status, 202, "{text}");
    let release: i64 = serde_json::from_str::<Value>(&text).unwrap()["id"].as_i64().unwrap();
    let mounted = json!([{"type": "volume", "source": "data", "target": "/data"}]);
    let file = json!({"file": {"services": {"web": {}, "db": {"volumes": mounted}},
                               "volumes": {"data": {}}}});
    contract::store::set_release_compose(&site.db, &id, release, &file).await.unwrap();
    let sql = "UPDATE engine.releases SET status = 'live' WHERE id = $1";
    site.db.execute(sql, &[&release]).await.unwrap();
    let sql = "UPDATE engine.workloads SET current_release = $2 WHERE id = $1";
    site.db.execute(sql, &[&id, &release]).await.unwrap();
    let player = tokio::spawn(play_controller(url));

    // Parts: a service without a container is listed too.
    let (status, text) = site.read(&format!("{one}/parts"), &reader).await;
    assert_eq!(status, 200, "{text}");
    let parts: Value = serde_json::from_str(&text).unwrap();
    assert_eq!((&parts[0]["service"], &parts[0]["state"]), (&json!("db"), &json!("absent")));
    assert_eq!((&parts[1]["service"], &parts[1]["restarts"]), (&json!("web"), &json!(3)));
    assert_eq!(site.read(&format!("/v1/workloads/{plain}/parts"), TOKEN).await.0, 400);
    let act = |token: &str, path: &str| {
        let (path, token) = (format!("{one}/parts/{path}"), token.to_owned());
        let site = &site;
        async move { site.call(Method::POST, &path, &token, json!(null)).await }
    };
    assert_eq!(act(&reader, "web/restart").await.0, 403);
    assert_eq!(act(&writer, "web/restart").await.0, 204);
    assert_eq!(act(&writer, "web/kill").await.0, 404);
    assert_eq!(act(&writer, "a%20b/restart").await.0, 400);
    let (status, text) = act(&writer, "db/restart").await;
    assert!(status == 409 && text.contains("being deployed"), "{status} {text}");
    let elsewhere = format!("/v1/workloads/{plain}/parts/web/restart");
    assert_eq!(site.call(Method::POST, &elsewhere, &writer, json!(null)).await.0, 400);

    // Volumes: sizes for a reader, the inside for an administrator, only paths inside.
    let (status, text) = site.read(&format!("{one}/volumes"), &reader).await;
    let volumes: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(status, 200);
    let expected = json!([{"name": "data", "places": ["db: /data"], "bytes": 3 << 20,
                           "last_backup": null}]);
    assert_eq!(volumes, expected);
    let inside = format!("{one}/volumes/data");
    for path in ["files", "file?path=a"] {
        assert_eq!(site.read(&format!("{inside}/{path}"), &writer).await.0, 403, "{path}");
    }
    let (status, text) = site.read(&format!("{inside}/files?path=x"), TOKEN).await;
    assert!(status == 200 && text.contains("a b.txt"), "{text}");
    for bad in ["../etc", "/etc", "a//b", "a/./b", "a%0Ab"] {
        for kind in ["files", "file"] {
            let (status, _) = site.read(&format!("{inside}/{kind}?path={bad}"), TOKEN).await;
            assert_eq!(status, 400, "{kind} {bad}");
        }
    }
    assert_eq!(site.read(&format!("{inside}/files?path=gone"), TOKEN).await.0, 404);
    assert_eq!(site.read(&format!("{one}/volumes/other/files"), TOKEN).await.0, 404);
    assert_eq!(site.read(&format!("{inside}/file?path=huge"), TOKEN).await.0, 409);
    let request = site.http.get(format!("{}{inside}/file?path=d/x.html", site.api));
    let got = request.bearer_auth(TOKEN).send().await.unwrap();
    assert_eq!(got.headers()["content-type"], "application/octet-stream");
    assert_eq!(got.headers()["content-disposition"], "attachment; filename=\"x.html\"");
    assert_eq!(got.headers()["x-content-type-options"], "nosniff");
    assert_eq!(got.text().await.unwrap(), "<script>");
    assert_eq!(site.audited("GET", &format!("{inside}/file?path=d/x.html"), 200).await, 1);

    // The content of a file: an administrator, on the record.
    let files = format!("{one}/files");
    let file = json!({"service": "web", "path": "/app/a.yml", "content": SECRET});
    assert_eq!(site.call(Method::PUT, &files, TOKEN, file).await.0, 200);
    let content = format!("{files}/content?service=web&path=/app/a.yml");
    let (status, text) = site.read(&content, &writer).await;
    assert!(status == 403 && !text.contains("s3cr3t"));
    let request = site.http.get(format!("{}{content}", site.api)).bearer_auth(TOKEN);
    let got = request.send().await.unwrap();
    assert_eq!(got.headers()["cache-control"], "no-store");
    assert_eq!(got.json::<Value>().await.unwrap()["content"], SECRET);
    assert_eq!(site.audited("GET", &content, 200).await, 1);
    let missing = format!("{files}/content?service=web&path=/app/b.yml");
    assert_eq!(site.read(&missing, TOKEN).await.0, 404);

    // Saved commands name a service of the live file.
    let (status, text) = site.call(Method::PUT, &early, &writer, task(json!("later"))).await;
    assert!(status == 400 && text.contains("no such service"), "{text}");
    assert_eq!(site.call(Method::PUT, &early, &writer, task(json!("db"))).await.0, 200);
    let other = format!("/v1/workloads/{plain}/tasks/t");
    assert_eq!(site.call(Method::PUT, &other, &writer, task(json!("db"))).await.0, 400);

    // Registries: only an administrator, and no password is stored without a key.
    let login = json!({"username": "me", "password": SECRET});
    let ghcr = format!("/v1/registries/ghcr-{n}.io");
    assert_eq!(site.call(Method::PUT, &ghcr, &writer, login.clone()).await.0, 403);
    assert_eq!(site.read("/v1/registries", &writer).await.0, 403);
    assert_eq!(site.call(Method::PUT, "/v1/registries/nohost", TOKEN, login.clone()).await.0, 400);
    let (status, text) = site.call(Method::PUT, &ghcr, TOKEN, login).await;
    assert_eq!(status, 409, "this test runs without ENGINE_SECRET_KEY_FILE");
    assert!(text.contains("ENGINE_SECRET_KEY_FILE") && !text.contains("s3cr3t"));
    let test = format!("{ghcr}/test");
    assert_eq!(site.call(Method::POST, &test, TOKEN, json!(null)).await.0, 404);
    let sql = "INSERT INTO engine.registry_credentials (host, username, password)
               VALUES ($1, 'me', 'sealed-by-hand')";
    site.db.execute(sql, &[&format!("ghcr-{n}.io")]).await.unwrap();
    let (status, text) = site.read("/v1/registries", TOKEN).await;
    assert!(status == 200 && text.contains("\"me\"") && !text.contains("sealed-by-hand"));
    let (status, text) = site.call(Method::POST, &test, TOKEN, json!(null)).await;
    assert!(status == 409 && text.contains("denied"), "{status} {text}");

    pages(&site, &id, &writer, &format!("ghcr-{n}.io")).await;

    assert_eq!(site.call(Method::DELETE, &ghcr, TOKEN, json!(null)).await.0, 404, "gone already");
    player.abort();
    for id in [&id, &plain] {
        assert!(contract::store::delete_workload(&site.db, id).await.unwrap());
    }
}

/// The same through the admin UI.
async fn pages(site: &Site, id: &str, writer: &str, registry: &str) {
    let base = format!("/workloads/{id}");
    let (weak, weak_csrf) = site.login(writer).await;
    let (strong, csrf) = site.login(TOKEN).await;

    let (_, page) = site.page(&format!("{base}?tab=parts"), &weak).await;
    for part in ["Parçalar", "/parts/web/stop", "Konteyneri yok", "3 kez", "logs?service=web"] {
        assert!(page.contains(part), "{part}: {page}");
    }
    let stop = format!("{base}/parts/web/stop");
    let post = |path: &str, cookie: &str, fields: &[(&str, &str)]| {
        let request = site.form(path, cookie, fields);
        async move { send(request).await }
    };
    // Without the token, without the name of a routed part's workload, and then with both.
    assert_eq!(post(&stop, &weak, &[]).await.0, 403);
    assert_eq!(post(&stop, &weak, &[("csrf", &weak_csrf)]).await.0, 400);
    assert_eq!(site.audited("POST", &stop, 400).await, 1);
    assert_eq!(post(&stop, &weak, &[("csrf", &weak_csrf), ("confirm", id)]).await.0, 303);
    assert_eq!(site.audited("POST", &stop, 303).await, 1);
    let (status, page) =
        post(&format!("{base}/parts/db/restart"), &weak, &[("csrf", &weak_csrf)]).await;
    assert!(status == 409 && page.contains("yayın sürüyor"), "{page}");

    // Without Docker the last lines come from the controller.
    let (_, page) = site.page(&format!("{base}/logs?service=db"), &weak).await;
    assert!(page.contains("line of db") || page.contains("no running container"), "{page}");

    let (_, page) = site.page(&format!("{base}?tab=volumes"), &weak).await;
    assert!(page.contains("3 MB") && !page.contains("/volumes/data"), "{page}");
    assert_eq!(site.page(&format!("{base}/volumes/data"), &weak).await.0, 403);
    assert_eq!(site.page(&format!("{base}/volumes/data/file?path=x"), &weak).await.0, 403);
    let (_, page) = site.page(&format!("{base}/volumes/data?path=d"), &strong).await;
    assert!(page.contains("/volumes/data/file?path=d/a%20b.txt"), "{page}");
    let (status, page) = site.page(&format!("{base}/volumes/data?path=gone"), &strong).await;
    assert!(status == 404 && page.contains("Böyle bir dosya"), "{page}");
    assert_eq!(site.page(&format!("{base}/volumes/data?path=../x"), &strong).await.0, 400);

    let open = format!("{base}/files/open?service=web&path=/app/a.yml");
    let (status, page) = site.page(&open, &weak).await;
    assert!(status == 403 && !page.contains("s3cr3t"));
    let (_, page) = site.page(&open, &strong).await;
    assert!(page.contains("s3cr3t-file-content&lt;/textarea&gt;"), "{page}");

    let tasks = format!("{base}/tasks");
    let command = [("csrf", &*weak_csrf), ("name", "cache"), ("command", "x"), ("service", "web")];
    assert_eq!(post(&tasks, &weak, &command).await.0, 303);
    let timed = [&command[..], &[("cron", "0 3 * * *")]].concat();
    assert_eq!(post(&tasks, &weak, &timed).await.0, 409, "a command does not become a task");
    let (_, page) = site.page(&format!("{base}?tab=tasks"), &weak).await;
    assert!(page.contains("Komutlar") && page.contains("/tasks/cache/run"));
    assert!(page.contains("<option value=\"db\">") && !page.contains("/tasks/cache/disable"));

    let settings = "/settings/registries";
    assert_eq!(site.page(settings, &weak).await.0, 403);
    let fields = [("host", registry), ("username", "me"), ("password", "hunter2")];
    let with = |csrf| [&fields[..], &[("csrf", csrf)]].concat();
    assert_eq!(post(settings, &weak, &with(&weak_csrf)).await.0, 403);
    let (status, page) = post(settings, &strong, &with(&csrf)).await;
    assert!(status == 409 && page.contains("şifreleme anahtarı") && !page.contains("hunter2"));
    let (_, page) = site.page(settings, &strong).await;
    assert!(page.contains(registry) && !page.contains("sealed-by-hand"));
    let delete = format!("{settings}/{registry}/delete");
    assert_eq!(post(&delete, &weak, &[("csrf", &weak_csrf)]).await.0, 403);
    assert_eq!(post(&delete, &strong, &[("csrf", &csrf)]).await.0, 303);
}
