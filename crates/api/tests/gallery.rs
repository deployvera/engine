// SPDX-License-Identifier: FSL-1.1-ALv2
//! "Hazır servisler" through the admin UI: without a key nothing with a password is made; with one,
//! a name and a domain give a Compose workload with its variables sealed and a deploy queued.

use reqwest::{Client, RequestBuilder, StatusCode, redirect::Policy};

const TOKEN: &str = "gallery-api-key-0123456789";
const KEY_FILE: &str = "ENGINE_SECRET_KEY_FILE";
const TEST: &str = "a_ready_service_needs_a_name_and_a_domain";

async fn send(request: RequestBuilder) -> (StatusCode, String) {
    let response = request.send().await.unwrap();
    (response.status(), response.text().await.unwrap())
}

fn form(http: &Client, url: String, fields: &[(&str, &str)]) -> RequestBuilder {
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

/// The same checks in a second process that has a key (the key is read once per process).
fn run_with_key() {
    use std::os::unix::fs::PermissionsExt;
    let file = std::env::temp_dir().join(format!("engine-gallery-{}", std::process::id()));
    std::fs::write(&file, "4c".repeat(32)).unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", TEST, "--nocapture"])
        .env(KEY_FILE, &file)
        .status()
        .unwrap();
    std::fs::remove_file(&file).unwrap();
    assert!(status.success(), "{TEST} with a key");
}

#[tokio::test]
async fn a_ready_service_needs_a_name_and_a_domain() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let sealing = std::env::var_os(KEY_FILE).is_some();
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        % 1_000_000_000;
    let state = api::AppState::new(&url, TOKEN, true).unwrap().with_node_capacity(None, None);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let authority = listener.local_addr().unwrap().to_string();
    let settings = api::admin::settings(&authority, None).unwrap();
    let router = api::admin::router(state, &settings);
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let http = Client::builder().redirect(Policy::none()).build().unwrap();
    let base = format!("http://{authority}");
    let login = form(&http, format!("{base}/login"), &[("token", TOKEN)]).send().await.unwrap();
    let cookie = login.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap();
    let get =
        |path: &str| send(http.get(format!("{base}{path}")).header("Cookie", cookie.to_owned()));

    let (status, page) = get("/workloads/new/service").await;
    assert_eq!(status, StatusCode::OK);
    assert!(page.contains("template=n8n") && page.contains("template=wordpress"));
    let (_, page) = get("/workloads/new/service?template=directus").await;
    let marker = "name=\"csrf\" value=\"";
    let csrf = page.split(marker).nth(1).unwrap().split('"').next().unwrap().to_owned();

    let id = format!("ready-{n}");
    let host = format!("{id}.example.com");
    let password = "pw-".repeat(4);
    let install = |template: &str, id: &str, domain: &str| {
        let fields = [
            ("csrf", csrf.as_str()),
            ("id", id),
            ("domain", domain),
            ("ADMIN_EMAIL", "a@example.com"),
            ("ADMIN_PASSWORD", password.as_str()),
        ];
        let path = format!("{base}/workloads/new/service/{template}");
        send(form(&http, path, &fields).header("Cookie", cookie.to_owned()))
    };

    let (status, page) = install("directus", &id, "https://wrong/").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    for kept in [id.as_str(), "https://wrong/", "a@example.com"] {
        assert!(page.contains(&format!("value=\"{kept}\"")), "{kept} is kept");
    }
    assert!(!page.contains(&password));

    if !sealing {
        let (status, page) = install("directus", &id, &host).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert!(page.contains(KEY_FILE) && !page.contains(&password));
        assert!(contract::store::get_workload(&db, &id).await.unwrap().is_none());
        run_with_key();
        return;
    }

    let (status, page) = install("directus", &id, &host).await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{page}");
    let made = contract::store::get_workload(&db, &id).await.unwrap().unwrap();
    assert!(made.spec.compose_text().unwrap().starts_with("# hazır servis: directus\n"));
    assert_eq!(made.spec.compose.as_ref().unwrap().routes[0].hosts, std::slice::from_ref(&host));
    let env: std::collections::HashMap<_, _> =
        contract::store::env_pairs(&db, &id).await.unwrap().into_iter().collect();
    assert_eq!(env["ADMIN_PASSWORD"], password);
    assert_eq!(env["URL"], format!("https://{host}"));
    assert_eq!(env["SECRET"].len(), 64);
    let stored = db
        .query("SELECT value FROM engine.workload_env WHERE workload_id = $1", &[&id])
        .await
        .unwrap();
    for row in stored {
        let value: String = row.get(0);
        assert!(!value.contains(&password) && value != env["SECRET"], "sealed");
    }
    let releases =
        db.query("SELECT 1 FROM engine.releases WHERE workload_id = $1", &[&id]).await.unwrap();
    assert_eq!(releases.len(), 1, "a deploy is queued");
    let (_, page) = get(&format!("/workloads/{id}?tab=service")).await;
    assert!(page.contains("Kurulumdan sonra") && !page.contains(&password));
    assert!(!page.contains(env["SECRET"].as_str()));

    // The same button twice, and a domain that is taken.
    let (status, page) = install("directus", &id, &host).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(page.contains("zaten var") || page.contains("başka bir uygulamada"));
    assert_eq!(contract::store::env_pairs(&db, &id).await.unwrap().len(), env.len());
    let (status, _) = install("directus", &format!("{id}-b"), &host).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(install("nope", &id, &host).await.0, StatusCode::NOT_FOUND);
    assert!(contract::store::delete_workload(&db, &id).await.unwrap());
}
