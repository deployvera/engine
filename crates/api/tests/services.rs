// SPDX-License-Identifier: FSL-1.1-ALv2
//! Compose workloads whose text the engine stores, and their files, through the API and the admin
//! UI: who may make them, what is refused, and that no list or service page holds file content
//! (opening one file is in `service_console.rs`).

use reqwest::{Client, Method, RequestBuilder, StatusCode, redirect::Policy};
use serde_json::{Value, json};

const TOKEN: &str = "services-api-key-0123456789";
const SECRET: &str = "s3cr3t-file-content";
const TEXT: &str = "services:\n  web:\n    image: nginx:alpine\n";

async fn send(request: RequestBuilder) -> (StatusCode, String) {
    let response = request.send().await.unwrap();
    (response.status(), response.text().await.unwrap())
}

/// A POST of a form, every byte that is not plain percent-encoded.
fn form(http: &Client, url: String, fields: &[(&str, String)]) -> RequestBuilder {
    let encode =
        |text: &str| {
            text.bytes()
                .map(|b| {
                    if b.is_ascii_alphanumeric() { (b as char).into() } else { format!("%{b:02X}") }
                })
                .collect::<String>()
        };
    let pairs: Vec<_> = fields.iter().map(|(k, v)| format!("{k}={}", encode(v))).collect();
    http.post(url).header("Content-Type", "application/x-www-form-urlencoded").body(pairs.join("&"))
}

fn csrf_of(page: &str) -> String {
    let marker = "name=\"csrf\" value=\"";
    let from = page.find(marker).expect("a signed-in page carries the csrf field") + marker.len();
    page[from..].split('"').next().unwrap().to_owned()
}

#[tokio::test]
async fn a_stored_compose_text_and_its_files_belong_to_the_admin() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        % 1_000_000_000;
    let state = api::AppState::new(&url, TOKEN, true).unwrap().with_node_capacity(None, None);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let router = api::router(state.clone());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let authority = listener.local_addr().unwrap().to_string();
    let settings = api::admin::settings(&authority, None).unwrap();
    let router = api::admin::router(state, &settings);
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let http = Client::builder().redirect(Policy::none()).build().unwrap();
    let call = |method: Method, path: &str, token: &str, body: Value| {
        send(http.request(method, format!("{base}{path}")).bearer_auth(token).json(&body))
    };
    let scopes = json!({"name": format!("svc-{n}"), "scopes": ["read", "deploy", "write"]});
    let (_, made) = call(Method::POST, "/v1/tokens", TOKEN, scopes).await;
    let made: Value = serde_json::from_str(&made).unwrap();
    let writer = made["token"].as_str().unwrap().to_owned();

    // Only `admin` may create one, and only without a source.
    let id = format!("svc-{n}");
    let one = format!("/v1/workloads/{id}");
    let spec = |text: &str| json!({"strategy": "compose", "compose": {"text": text}});
    let body = json!({"id": id, "spec": spec(TEXT)});
    let (status, _) = call(Method::POST, "/v1/workloads", &writer, body.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let git = json!({"kind": "git", "url": "https://example.com/a.git"});
    let both = json!({"id": id, "spec": spec(TEXT), "source": git});
    let (status, _) = call(Method::POST, "/v1/workloads", TOKEN, both).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let neither = json!({"id": id, "spec": {"strategy": "compose", "compose": {}}});
    let (status, _) = call(Method::POST, "/v1/workloads", TOKEN, neither).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, text) = call(Method::POST, "/v1/workloads", TOKEN, body).await;
    assert_eq!(status, StatusCode::CREATED, "{text}");

    // A writer neither edits the text, nor takes it away, nor touches the files; it may deploy.
    for spec in [spec("services: {}"), json!({})] {
        let (status, _) = call(Method::PATCH, &one, &writer, json!({"spec": spec})).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    let files = format!("{one}/files");
    let file = |path: &str| json!({"service": "web", "path": path, "content": SECRET});
    let (status, _) = call(Method::PUT, &files, &writer, file("/app/a.yml")).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let deploy = format!("{one}/deploy");
    let (status, _) = call(Method::POST, &deploy, TOKEN, json!({"ref": "main"})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let (status, text) = call(Method::POST, &deploy, &writer, json!({})).await;
    assert!(status.is_success(), "{status} {text}");

    // Files: judged, listed by name and size, never returned, sealed or not.
    let (status, text) = call(Method::PUT, &files, TOKEN, file("/etc/passwd")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!text.contains(SECRET));
    for _ in 0..2 {
        let (status, text) = call(Method::PUT, &files, TOKEN, file("/app/a.yml")).await;
        assert_eq!(status, StatusCode::OK, "{text}");
        let listed: Value = serde_json::from_str(&text).unwrap();
        let expected = json!([{"service": "web", "path": "/app/a.yml", "bytes": SECRET.len()}]);
        assert_eq!(listed, expected);
    }
    let plain = format!("plain-{n}");
    let image = json!({"id": plain, "source": {"kind": "image", "image": "nginx:alpine"}});
    call(Method::POST, "/v1/workloads", TOKEN, image).await;
    let elsewhere = format!("/v1/workloads/{plain}/files");
    let (status, _) = call(Method::PUT, &elsewhere, TOKEN, file("/app/a.yml")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "only a stored text has files");

    // The admin UI.
    let get = |path: String, cookie: String| {
        send(http.get(format!("http://{authority}{path}")).header("Cookie", cookie))
    };
    let post = |path: String, cookie: String, fields: Vec<(&'static str, String)>| {
        send(form(&http, format!("http://{authority}{path}"), &fields).header("Cookie", cookie))
    };
    let login = |token: String| {
        let request = form(&http, format!("http://{authority}/login"), &[("token", token)]);
        async move {
            let response = request.send().await.unwrap();
            let header = response.headers()["set-cookie"].to_str().unwrap();
            header.split(';').next().unwrap().to_owned()
        }
    };
    let weak = login(writer.clone()).await;
    let (status, page) = get("/workloads/new/service".into(), weak.clone()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let fields = vec![("csrf", csrf_of(&page)), ("id", format!("w-{n}")), ("text", TEXT.into())];
    let (status, _) = post("/workloads/new/service".into(), weak.clone(), fields).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (_, page) = get(format!("/workloads/{id}?tab=service"), weak).await;
    assert!(page.contains("/app/a.yml") && !page.contains("files/save"));

    let cookie = login(TOKEN.into()).await;
    let path = "/workloads/new/service?template=glitchtip&metin=1".to_owned();
    let (status, page) = get(path, cookie.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("glitchtip/glitchtip:7.0.3"));
    let csrf = csrf_of(&page);
    let ui = format!("ui-{n}");
    let host = format!("{ui}.example.com");
    let service = |env: &str| {
        vec![
            ("csrf", csrf.clone()),
            ("id", ui.clone()),
            ("text", TEXT.replace('\n', "\r\n")),
            ("routes", format!("web:80 {host}")),
            ("env", env.to_owned()),
        ]
    };
    let create = "/workloads/new/service".to_owned();
    let (status, page) = post(create.clone(), cookie.clone(), service("hunter2")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(!page.contains("hunter2"));
    let mut wrong = service("KEY=hunter2");
    wrong[3].1 = "web:80".to_owned();
    let (status, page) = post(create.clone(), cookie.clone(), wrong).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let kept = [format!("value=\"{ui}\""), "services:".into(), "\nKEY=</textarea>".into()];
    assert!(kept.iter().all(|part| page.contains(part)), "the form is filled in again: {page}");
    assert!(!page.contains("hunter2"), "but never with a value");
    assert!(contract::store::get_workload(&db, &ui).await.unwrap().is_none());
    let (status, page) = post(create, cookie.clone(), service("KEY=a=b")).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    let made = contract::store::get_workload(&db, &ui).await.unwrap().unwrap();
    assert_eq!(made.spec.compose_text(), Some(TEXT));
    let env = contract::store::env_pairs(&db, &ui).await.unwrap();
    assert_eq!(env, [("KEY".to_owned(), "a=b".to_owned())]);

    // The editor: a new text is saved, a new address wants the name typed.
    let save = |text: String, routes: String, confirm: &str| {
        let fields = vec![
            ("csrf", csrf.clone()),
            ("text", text),
            ("routes", routes),
            ("confirm", confirm.to_owned()),
        ];
        post(format!("/workloads/{ui}/compose"), cookie.clone(), fields)
    };
    // Larger than the ordinary form limit.
    let long = format!("{TEXT}# {}\n", "x".repeat(60_000));
    let (status, page) = save(long.clone(), format!("web:80 {host}"), "").await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    assert_eq!(save(long.clone(), String::new(), "").await.0, StatusCode::BAD_REQUEST);
    assert_eq!(save(long.clone(), String::new(), &ui).await.0, StatusCode::SEE_OTHER);
    let saved = contract::store::get_workload(&db, &ui).await.unwrap().unwrap();
    assert_eq!(saved.spec.compose_text(), Some(long.as_str()));
    assert!(saved.spec.compose.unwrap().routes.is_empty());

    // Files in the UI: added, listed without the content, removed.
    let place = |confirm: &str| {
        vec![
            ("csrf", csrf.clone()),
            ("service", "web".to_owned()),
            ("path", "/app/b.yml".to_owned()),
            ("content", SECRET.to_owned()),
            ("confirm", confirm.to_owned()),
        ]
    };
    let at = |verb: &str| format!("/workloads/{ui}/files/{verb}");
    let (status, page) = post(at("save"), cookie.clone(), place("")).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    let (_, page) = get(format!("/workloads/{ui}?tab=service"), cookie.clone()).await;
    assert!(page.contains("/app/b.yml") && !page.contains(SECRET));
    assert_eq!(post(at("remove"), cookie.clone(), place("")).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(post(at("remove"), cookie.clone(), place(&ui)).await.0, StatusCode::SEE_OTHER);
    assert!(contract::files::list(&db, &ui).await.unwrap().is_empty());

    let gone = format!("{files}?service=web&path=/app/a.yml");
    let (status, _) = call(Method::DELETE, &gone, TOKEN, json!(null)).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = call(Method::DELETE, &gone, TOKEN, json!(null)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    for id in [&id, &ui, &plain] {
        assert!(contract::store::delete_workload(&db, id).await.unwrap());
    }
}
