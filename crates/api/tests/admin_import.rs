// SPDX-License-Identifier: FSL-1.1-ALv2
//! The manual "Import from Coolify" page against a real Postgres (`ENGINE_TEST_DATABASE_URL`; CI
//! sets it) and a mock Coolify: the dry run creates nothing, an import needs the `write` scope, the
//! session's CSRF token and the typed words, created workloads are inert (0 replicas, no hosts, no
//! environment values), a second import is a no-op, a changed application is updated only by a new
//! import (keeping replicas, hosts and the rest of the spec), and Coolify only ever sees `GET`.

use axum::response::IntoResponse;
use reqwest::{Client, Response, StatusCode, redirect::Policy};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const TOKEN: &str = "test-token-0123456789";
const COOLIFY_TOKEN: &str = "coolify-read-token-0123";
const ENV_VALUE: &str = "SECRET-ENV-VALUE-xyz";
const LOG_SECRET: &str = "SECRET-BUILD-LOG-xyz";

type Apps = Arc<Mutex<Vec<Value>>>;
type Seen = Arc<Mutex<Vec<String>>>;

async fn mock_coolify(apps: Apps, seen: Seen, db_uuid: String) -> String {
    let handler = move |request: axum::extract::Request| {
        let (apps, seen, db_uuid) = (apps.clone(), seen.clone(), db_uuid.clone());
        async move {
            let (method, path) = (request.method().to_string(), request.uri().path().to_owned());
            seen.lock().unwrap().push(format!("{method} {path}"));
            let path = path.strip_prefix("/api/v1").unwrap_or("").to_owned();
            let body = match path.as_str() {
                "/projects" => {
                    json!([{"uuid": "prjshop", "name": "Shop"}, {"uuid": "prjplat", "name": "DeployVera"}])
                }
                "/projects/prjshop" => json!({"environments": [{"id": 1, "name": "production"}]}),
                "/projects/prjplat" => json!({"environments": [{"id": 2, "name": "production"}]}),
                "/applications" => Value::Array(apps.lock().unwrap().clone()),
                "/databases" => {
                    json!([{"uuid": db_uuid, "name": "main-db", "type": "standalone-postgresql", "environment_id": 1}])
                }
                "/services" | "/servers" | "/deployments" => json!([]),
                p if p.starts_with("/deployments/applications/") => {
                    json!({"count": 1, "deployments": [
                        {"status": "finished", "commit": "c0ffee0123456", "commit_message": "a <b>",
                         "created_at": "2026-12-21T10:00:00.000000Z", "logs": LOG_SECRET}
                    ]})
                }
                p if p.ends_with("/backups") => json!([]),
                p if p.ends_with("/envs") => json!([
                    {"key": "DATABASE_URL", "value": ENV_VALUE, "real_value": ENV_VALUE},
                    {"key": "not a valid key", "value": "x"}
                ]),
                // One application's own page: where the static switches are.
                p if p.starts_with("/applications/") => {
                    let uuid = &p["/applications/".len()..];
                    let apps = apps.lock().unwrap();
                    let Some(app) = apps.iter().find(|app| app["uuid"] == uuid) else {
                        return (StatusCode::NOT_FOUND, "no").into_response();
                    };
                    let mut page = app.clone();
                    if page.get("settings").is_none() {
                        page["settings"] = json!({"is_static": false, "is_spa": false});
                    }
                    page
                }
                _ => return (StatusCode::NOT_FOUND, "no").into_response(),
            };
            (StatusCode::OK, [("content-type", "application/json")], body.to_string())
                .into_response()
        }
    };
    let app = axum::Router::new().fallback(handler);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/api/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    url
}

struct Ui {
    base: String,
    http: Client,
}

impl Ui {
    async fn get(&self, path: &str, cookie: &str) -> Response {
        self.http.get(format!("{}{path}", self.base)).header("Cookie", cookie).send().await.unwrap()
    }

    async fn post(&self, cookie: &str, body: String) -> Response {
        self.http
            .post(format!("{}/import", self.base))
            .header("Cookie", cookie)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(body)
            .send()
            .await
            .unwrap()
    }

    async fn session(&self, token: &str) -> String {
        let response = self
            .http
            .post(format!("{}/login", self.base))
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(format!("token={token}"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SEE_OTHER);
        response.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_owned()
    }

    /// The import page once Coolify's data is in (the first answer comes from a background fetch).
    async fn page(&self, cookie: &str, query: &str, until: &str) -> String {
        let mut last = String::new();
        for _ in 0..100 {
            let response = self.get(&format!("/import{query}"), cookie).await;
            let status = response.status();
            last = format!("{status} {}", response.text().await.unwrap());
            if last.contains(until) {
                return last;
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        let notes: Vec<&str> = last.split("<p class=\"note\">").skip(1).collect();
        panic!(
            "{} /import{query} never showed {until:?}; notes: {notes:?}; page: {}",
            self.base,
            &last[..last.len().min(600)]
        );
    }
}

fn csrf_of(page: &str) -> String {
    let marker = "name=\"csrf\" value=\"";
    let from = page.find(marker).unwrap() + marker.len();
    page[from..].split('"').next().unwrap().to_owned()
}

fn app(uuid: &str, name: &str, env: u32, pairs: Value) -> Value {
    let mut app = json!({
        "uuid": uuid, "name": name, "environment_id": env, "build_pack": "nixpacks",
        "git_repository": "https://github.com/acme/shop.git", "git_branch": "main",
        "ports_exposes": "3000", "base_directory": "/", "dockerfile_location": "/Dockerfile",
        "fqdn": "https://shop.example.com"
    });
    for (key, value) in pairs.as_object().unwrap() {
        app[key] = value.clone();
    }
    app
}

async fn row_count(db: &tokio_postgres::Client, uuids: &[&str]) -> i64 {
    let uuids: Vec<String> = uuids.iter().map(|u| (*u).to_owned()).collect();
    let sql = "SELECT (SELECT count(*) FROM engine.coolify_import WHERE coolify_uuid = ANY($1))
                    + (SELECT count(*) FROM engine.workloads WHERE id = ANY($2))";
    let ids: Vec<String> = uuids.iter().map(|u| format!("cf-{u}")).collect();
    db.query_one(sql, &[&uuids, &ids]).await.unwrap().get(0)
}

#[tokio::test]
async fn the_import_is_a_dry_run_until_a_write_token_types_the_words_and_never_writes_to_coolify() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    // A copy an earlier run stored would be drawn before the mock answers.
    db.execute("DELETE FROM engine.coolify_inventory", &[]).await.unwrap();
    let nonce =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let uuid = |tag: char| format!("{}{nonce:x}", tag.to_string().repeat(6));
    let (a, b, c, p, d, l) = (uuid('a'), uuid('b'), uuid('c'), uuid('p'), uuid('d'), uuid('l'));
    let (s, v) = (uuid('s'), uuid('v'));
    let apps: Apps = Arc::new(Mutex::new(vec![
        app(&a, "Shop <i>A</i>", 1, json!({"build_command": "make KEY=COMMAND-SECRET"})),
        app(&b, "Layout B", 1, json!({"build_pack": "dockerfile", "base_directory": "/a/../x"})),
        app(
            &l,
            "Nested L",
            1,
            json!({"build_pack": "dockerfile", "base_directory": "/apps/x", "dockerfile_location": "/docker/Dockerfile.prod"}),
        ),
        app(&c, "Compose C", 1, json!({"build_pack": "dockercompose"})),
        app(&s, "Static S", 1, json!({"build_pack": "static"})),
        app(
            &v,
            "Vite V",
            1,
            json!({"publish_directory": "/dist", "settings": {"is_static": true, "is_spa": true}}),
        ),
        app(&p, "Platform P", 2, json!({})),
    ]));
    let seen: Seen = Arc::default();
    let coolify = mock_coolify(apps.clone(), seen.clone(), d.clone()).await;

    let state = api::AppState::new(&url, TOKEN, true).unwrap().with_node_capacity(None, None);
    let public = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let public_base = format!("http://{}", public.local_addr().unwrap());
    let router = api::router(state.clone());
    tokio::spawn(async move { axum::serve(public, router).await.unwrap() });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let authority = listener.local_addr().unwrap().to_string();
    let settings = api::admin::settings(&authority, None)
        .unwrap()
        .with_coolify(&coolify, COOLIFY_TOKEN)
        .unwrap();
    let router = api::admin::router(state, &settings);
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let http = Client::builder().redirect(Policy::none()).build().unwrap();
    let ui = Ui { base: format!("http://{authority}"), http: http.clone() };

    let make = |name: String, scopes: Value| {
        let (http, base) = (http.clone(), public_base.clone());
        async move {
            let body = json!({"name": name, "scopes": scopes});
            let reply = http.post(format!("{base}/v1/tokens")).bearer_auth(TOKEN).json(&body);
            let reply: Value = reply.send().await.unwrap().json().await.unwrap();
            reply["token"].as_str().unwrap().to_owned()
        }
    };
    let (reader_name, writer_name) = (format!("ir{nonce:x}"), format!("iw{nonce:x}"));
    let reader = ui.session(&make(reader_name.clone(), json!(["read"])).await).await;
    let writer = ui.session(&make(writer_name.clone(), json!(["read", "write"])).await).await;
    let ours = [a.as_str(), b.as_str(), c.as_str(), p.as_str(), l.as_str(), s.as_str(), v.as_str()];

    // The dry run: every application mapped, platform apart, databases listed, nothing created.
    let page = ui.page(&reader, "", "Henüz desteklenmeyenler").await;
    assert!(page.contains("Shop &lt;i&gt;A&lt;/i&gt;") && !page.contains("<i>A</i>"));
    assert!(page.contains(&format!("cf-{a}")) && page.contains("railpack"));
    assert!(
        page.contains("unsupported_path") && page.contains("compose:") && page.contains("(SPA)")
    );
    assert!(page.contains("standalone-postgresql") && page.contains("Platform kaynakları"));
    assert!(!page.contains("name=\"confirm\""), "a read-only session cannot import");
    let page = ui.page(&writer, "", "Henüz desteklenmeyenler").await;
    assert!(page.contains(&format!("value=\"{a}\" checked")), "new customer rows are ticked");
    assert!(
        page.contains(&format!("value=\"{p}\""))
            && !page.contains(&format!("value=\"{p}\" checked"))
    );
    assert!(!page.contains(&format!("value=\"{b}\"")) && !page.contains(&format!("value=\"{c}\"")));
    assert!(!page.contains(ENV_VALUE) && !page.contains("COMMAND-SECRET"));
    assert!(page.contains("aktarılacak: derleme komutu") && page.contains("komutlarını"));
    let copy = db
        .query_one(
            "SELECT coalesce(string_agg(i::text, ''), '') FROM engine.coolify_inventory i",
            &[],
        )
        .await
        .unwrap();
    assert!(!copy.get::<_, String>(0).contains("COMMAND-SECRET"), "not in the stored copy");
    assert_eq!(row_count(&db, &ours).await, 0, "the dry run creates nothing");
    assert!(
        !seen.lock().unwrap().iter().any(|line| line.contains("/envs")),
        "variable names are fetched at import, not for the dry run"
    );

    // The resource page draws the container actions for an `admin` session only.
    let snapshot = contract::host::Snapshot {
        containers: vec![contract::host::Container {
            id: "0123456789ab".into(),
            name: format!("{a}-1"),
            image: "repo/app:1".into(),
            kind: contract::host::Kind::CoolifyApp,
            resource_uuid: Some(a.clone()),
            networks: Vec::new(),
            ports: Vec::new(),
            state: "running".into(),
            health: None,
            restarts: 0,
            status: String::new(),
            started_at: None,
            cpu_percent: None,
            mem_bytes: None,
            mem_limit: None,
            uses: Vec::new(),
        }],
        facts: None,
        detail_age_secs: None,
    };
    contract::host::snapshot_put(&db, &snapshot).await.unwrap();
    let boss = ui.session(&make(format!("ia{nonce:x}"), json!(["admin"])).await).await;
    for (cookie, allowed) in [(&reader, false), (&writer, false), (&boss, true)] {
        let path = format!("/workloads/coolify/{a}");
        let page = ui.get(&path, cookie).await.text().await.unwrap();
        assert_eq!(page.contains("action=\"/host/actions\""), allowed, "{page}");
        assert!(!page.contains(ENV_VALUE) && !page.contains("<i>A</i>"));
    }

    // History, Git and variable names are asked on demand; a read session may see them.
    for (tab, shown) in
        [("general", "c0ffee0"), ("deployments", "a &lt;b&gt;"), ("environment", "DATABASE_URL")]
    {
        let response = ui.get(&format!("/workloads/coolify/{a}?tab={tab}&skip=x"), &reader).await;
        assert_eq!(response.status(), StatusCode::OK, "{tab}");
        let page = response.text().await.unwrap();
        assert!(page.contains(shown), "{tab}: {page}");
        assert!(!page.contains(ENV_VALUE) && !page.contains(LOG_SECRET), "{tab}");
    }

    // Refusals write nothing: no write scope, no CSRF token, wrong words, nothing ticked, too many.
    let csrf = csrf_of(&page);
    let reader_csrf = csrf_of(&ui.get("/status", &reader).await.text().await.unwrap());
    let form = |csrf: &str, confirm: &str, rows: &[&str]| {
        let rows: String = rows.iter().map(|r| format!("&u={r}")).collect();
        format!("csrf={csrf}&confirm={confirm}{rows}")
    };
    let denied = ui.post(&reader, form(&reader_csrf, "import+1", &[&a])).await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN, "the read scope is not enough");
    let no_csrf = ui.post(&writer, format!("confirm=import+1&u={a}")).await;
    assert_eq!(no_csrf.status(), StatusCode::FORBIDDEN);
    for (what, body) in [
        ("wrong count", form(&csrf, "import+2", &[&a])),
        ("no words", form(&csrf, "", &[&a])),
        ("wrong words", form(&csrf, "yes", &[&a])),
        ("nothing ticked", form(&csrf, "import+0", &[])),
    ] {
        let response = ui.post(&writer, body).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{what}");
    }
    assert_eq!(row_count(&db, &ours).await, 0, "refusals create nothing");
    let audit = "SELECT count(*) FROM engine.audit_log WHERE actor = $1 AND path = '/import' AND status = $2";
    let refused: i64 = db.query_one(audit, &[&reader_name, &403_i32]).await.unwrap().get(0);
    assert_eq!(refused, 1, "the refused import is audited under its token's name");

    // The import: inert workload, mapping row, variable names without values.
    let response = ui.post(&writer, form(&csrf, "import+1", &[&a])).await;
    assert_eq!(response.status(), StatusCode::OK);
    let text = response.text().await.unwrap();
    assert!(text.contains("1 oluşturuldu, 0 güncellendi, 0 atlandı, 0 başarısız"), "{text}");
    assert!(!text.contains(ENV_VALUE) && !text.contains("COMMAND-SECRET"));
    let id = format!("cf-{a}");
    let command: String = db
        .query_one("SELECT spec->>'build_command' FROM engine.workloads WHERE id = $1", &[&id])
        .await
        .unwrap()
        .get(0);
    assert_eq!(command, "make KEY=COMMAND-SECRET");
    let w = db
        .query_one(
            "SELECT replicas, cardinality(hosts), port, spec->>'strategy', source->>'url', source->>'ref', generation
             FROM engine.workloads WHERE id = $1",
            &[&id],
        )
        .await
        .unwrap();
    assert_eq!((w.get::<_, i32>(0), w.get::<_, i32>(1), w.get::<_, i32>(2)), (0, 0, 3000));
    assert_eq!(w.get::<_, String>(3), "railpack");
    assert_eq!(w.get::<_, String>(4), "https://github.com/acme/shop.git");
    assert_eq!(w.get::<_, String>(5), "main");
    let generation: i64 = w.get(6);
    let m = db
        .query_one(
            "SELECT kind, env_names, imported_by, spec_hash FROM engine.coolify_import WHERE coolify_uuid = $1",
            &[&a],
        )
        .await
        .unwrap();
    assert_eq!(m.get::<_, String>(0), "application");
    assert_eq!(m.get::<_, Vec<String>>(1), ["DATABASE_URL"], "names only, invalid names dropped");
    assert_eq!(m.get::<_, String>(2), writer_name);
    let first_hash: String = m.get(3);
    let dump = db.query_one("SELECT (SELECT coalesce(string_agg(w::text, ''), '') FROM engine.workloads w WHERE id = $1) || (SELECT string_agg(i::text, '') FROM engine.coolify_import i WHERE coolify_uuid = $2)", &[&id, &a]).await.unwrap();
    assert!(!dump.get::<_, String>(0).contains(ENV_VALUE), "no value reached the database");
    assert!(
        db.query_one("SELECT count(*) FROM engine.workload_env WHERE workload_id = $1", &[&id])
            .await
            .unwrap()
            .get::<_, i64>(0)
            == 0
    );

    // Idempotent: the same import again changes nothing.
    let again = ui.post(&writer, form(&csrf, "import+1", &[&a])).await.text().await.unwrap();
    assert!(again.contains("0 oluşturuldu, 0 güncellendi, 1 atlandı"), "{again}");
    let still: i64 = db
        .query_one("SELECT generation FROM engine.workloads WHERE id = $1", &[&id])
        .await
        .unwrap()
        .get(0);
    assert_eq!(still, generation);
    assert_eq!(row_count(&db, &[a.as_str()]).await, 2);

    // Unsupported and unknown rows are skipped even when somebody posts them.
    let skipped =
        ui.post(&writer, form(&csrf, "import+3", &[&b, &c, "nosuchapplication0000000"])).await;
    let skipped = skipped.text().await.unwrap();
    assert!(skipped.contains("0 oluşturuldu, 0 güncellendi, 3 atlandı"), "{skipped}");
    assert!(skipped.contains("unsupported_path") && skipped.contains("compose"));
    assert_eq!(row_count(&db, &[b.as_str(), c.as_str()]).await, 0);

    // Platform resources are imported only when somebody ticks them.
    let platform = ui.post(&writer, form(&csrf, "import+1", &[&p])).await.text().await.unwrap();
    assert!(platform.contains("1 oluşturuldu"), "{platform}");

    // A nested layout keeps its directory and Dockerfile in the source.
    let nested = ui.post(&writer, form(&csrf, "import+1", &[&l])).await.text().await.unwrap();
    assert!(nested.contains("1 oluşturuldu"), "{nested}");
    let source: Value = db
        .query_one("SELECT source FROM engine.workloads WHERE id = $1", &[&format!("cf-{l}")])
        .await
        .unwrap()
        .get(0);
    assert_eq!(source["base_directory"], "/apps/x");
    assert_eq!(source["dockerfile"], "/docker/Dockerfile.prod");

    // Static sites keep their publish directory and SPA switch.
    let sites = ui.post(&writer, form(&csrf, "import+2", &[&s, &v])).await.text().await.unwrap();
    assert!(sites.contains("2 oluşturuldu"), "{sites}");
    for (uuid, publish, spa) in [(&s, "/", None), (&v, "/dist", Some("true"))] {
        let row = db
            .query_one(
                "SELECT spec->>'publish_directory', spec->>'spa', port FROM engine.workloads WHERE id = $1",
                &[&format!("cf-{uuid}")],
            )
            .await
            .unwrap();
        assert_eq!(row.get::<_, Option<String>>(0).as_deref(), Some(publish));
        assert_eq!(row.get::<_, Option<String>>(1).as_deref(), spa);
        assert_eq!(row.get::<_, i32>(2), 80);
    }

    // Coolify changes: the page says so, the workload stays as it is until the operator imports.
    apps.lock().unwrap()[0]["ports_exposes"] = json!("8080");
    // Emptied in Coolify: the re-import clears it.
    apps.lock().unwrap()[0]["build_command"] = Value::Null;
    db.execute(
        "UPDATE engine.workloads SET spec = jsonb_set(spec, '{limits}', '{\"memory_mb\": 256}'), hosts = ARRAY[$2]::text[] WHERE id = $1",
        &[&id, &format!("{a}.example.test")],
    )
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_secs(6)).await; // a forced refresh is honoured every 5 s
    let page = ui.page(&writer, "?refresh=1", ">Coolify tarafı değişti</span>").await;
    assert!(page.contains("trafik alıyor"), "an imported workload that got hosts is flagged");
    assert!(!page.contains(&format!("value=\"{a}\" checked")), "changed rows are never ticked");
    let port: i32 = db
        .query_one("SELECT port FROM engine.workloads WHERE id = $1", &[&id])
        .await
        .unwrap()
        .get(0);
    assert_eq!(port, 3000, "looking never updates");
    let patched = ui.post(&writer, form(&csrf, "import+1", &[&a])).await.text().await.unwrap();
    assert!(patched.contains("0 oluşturuldu, 1 güncellendi"), "{patched}");
    let w = db
        .query_one(
            "SELECT port, replicas, hosts, spec->'limits'->>'memory_mb', spec->>'strategy', generation FROM engine.workloads WHERE id = $1",
            &[&id],
        )
        .await
        .unwrap();
    assert_eq!(w.get::<_, i32>(0), 8080);
    assert_eq!(w.get::<_, i32>(1), 0);
    assert_eq!(w.get::<_, Vec<String>>(2), [format!("{a}.example.test")], "hosts stay");
    assert_eq!(w.get::<_, String>(3), "256", "the rest of the spec stays");
    let cleared = db
        .query_one("SELECT spec ? 'build_command' FROM engine.workloads WHERE id = $1", &[&id])
        .await
        .unwrap();
    assert!(!cleared.get::<_, bool>(0));
    assert_eq!(w.get::<_, String>(4), "railpack");
    assert_eq!(w.get::<_, i64>(5), generation + 1);
    let new_hash: String = db
        .query_one("SELECT spec_hash FROM engine.coolify_import WHERE coolify_uuid = $1", &[&a])
        .await
        .unwrap()
        .get(0);
    assert_ne!(new_hash, first_hash);

    // Coolify only ever saw GET.
    let seen = seen.lock().unwrap();
    assert!(seen.len() > 8 && seen.iter().any(|l| l.contains("/envs")));
    assert!(seen.iter().all(|line| line.starts_with("GET ")), "{seen:?}");
}
