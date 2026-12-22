// SPDX-License-Identifier: FSL-1.1-ALv2
//! Two guarantees of shadow builds against a real Postgres (`ENGINE_TEST_DATABASE_URL`; CI sets
//! it): the queue cap holds under concurrent callers on separate connections, and shadow releases
//! never show in the totals of `/v1/status`.

use contract::model::{Source, Spec};
use contract::store::{self, NewWorkload};
use serde_json::Value;
use std::collections::HashSet;
use std::sync::Arc;
use tokio::sync::{Barrier, Mutex};

const TOKEN: &str = "shadow-limits-token-0123456789";
const CALLERS: usize = 12;
const CAP: i64 = 3;

/// Both tests count engine-wide, so they must not overlap.
static SERIAL: Mutex<()> = Mutex::const_new(());

fn nonce() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
}

async fn workload(client: &tokio_postgres::Client, tag: &str) -> String {
    let id = format!("{tag}{:x}", nonce());
    let source = Source::Git {
        url: "https://example.com/app.git".into(),
        git_ref: None,
        base_directory: None,
        dockerfile: None,
    };
    let new = NewWorkload {
        id: id.clone(),
        source: Some(source),
        port: Some(8080),
        hosts: vec![],
        spec: Spec::default(),
        replicas: 1,
        node_id: None,
    };
    store::create_workload(client, &new).await.unwrap();
    id
}

#[tokio::test]
async fn the_shadow_queue_cap_is_exact_under_concurrent_callers() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let _serial = SERIAL.lock().await;
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    db.execute(
        "DELETE FROM engine.releases WHERE kind = 'shadow' AND status IN ('queued', 'building')",
        &[],
    )
    .await
    .unwrap();
    let id = workload(&db, "c").await;

    // Every caller has its own connection and starts at the same moment.
    let barrier = Arc::new(Barrier::new(CALLERS));
    let mut callers = Vec::new();
    for _ in 0..CALLERS {
        let (url, id, barrier) = (url.clone(), id.clone(), barrier.clone());
        callers.push(tokio::spawn(async move {
            let mut client = contract::connect(&url).await.unwrap();
            let backend: i32 =
                client.query_one("SELECT pg_backend_pid()", &[]).await.unwrap().get(0);
            barrier.wait().await;
            let queued = store::enqueue_shadow(&mut client, &id, None, None, CAP).await.unwrap();
            (backend, queued.is_some())
        }));
    }
    let mut backends = HashSet::new();
    let mut accepted = 0;
    for caller in callers {
        let (backend, queued) = caller.await.unwrap();
        backends.insert(backend);
        accepted += i32::from(queued);
    }
    assert_eq!(backends.len(), CALLERS, "the callers shared connections");
    assert_eq!(accepted, 3, "the cap is {CAP}, {accepted} callers were accepted");
    let rows: i64 = db
        .query_one("SELECT count(*) FROM engine.releases WHERE workload_id = $1", &[&id])
        .await
        .unwrap()
        .get(0);
    assert_eq!(rows, CAP);
    eprintln!("{CALLERS} callers on {} connections, {accepted} accepted", backends.len());
    assert!(store::delete_workload(&db, &id).await.unwrap());
}

async fn summary(http: &reqwest::Client, base: &str) -> Value {
    let response = http.get(format!("{base}/v1/status")).bearer_auth(TOKEN).send().await.unwrap();
    // 503 (no controller, no edge) carries the same body.
    let body: Value = response.json().await.unwrap();
    body["summary"]["releases"].clone()
}

#[tokio::test]
async fn status_totals_count_normal_releases_only_and_report_shadow_queued() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let _serial = SERIAL.lock().await;
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    let state = api::AppState::new(&url, TOKEN, true).unwrap().with_node_capacity(None, None);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, api::router(state)).await.unwrap() });
    let http = reqwest::Client::new();
    let id = workload(&db, "t").await;

    let before = summary(&http, &base).await;
    let number = |value: &Value, key: &str| value[key].as_f64().unwrap_or_else(|| panic!("{key}"));

    // A failed and a queued shadow release: the normal totals do not move.
    db.execute(
        "INSERT INTO engine.releases (workload_id, status, kind, finished_at, error)
         VALUES ($1, 'failed', 'shadow', now(), 'boom')",
        &[&id],
    )
    .await
    .unwrap();
    db.execute(
        "INSERT INTO engine.releases (workload_id, status, kind) VALUES ($1, 'queued', 'shadow')",
        &[&id],
    )
    .await
    .unwrap();
    let after = summary(&http, &base).await;
    for key in ["queued", "running", "failed_last_day"] {
        assert_eq!(number(&after, key), number(&before, key), "{key}: {before} -> {after}");
    }
    assert!(
        (number(&after, "oldest_queued_seconds") - number(&before, "oldest_queued_seconds")).abs()
            < 5.0
    );
    assert_eq!(number(&after, "shadow_queued"), number(&before, "shadow_queued") + 1.0);

    // A normal queued and a normal failed release do count.
    db.execute("INSERT INTO engine.releases (workload_id, status) VALUES ($1, 'queued')", &[&id])
        .await
        .unwrap();
    db.execute(
        "INSERT INTO engine.releases (workload_id, status, finished_at)
         VALUES ($1, 'failed', now())",
        &[&id],
    )
    .await
    .unwrap();
    let counted = summary(&http, &base).await;
    assert_eq!(number(&counted, "queued"), number(&before, "queued") + 1.0, "{counted}");
    assert_eq!(number(&counted, "failed_last_day"), number(&before, "failed_last_day") + 1.0);
    assert_eq!(number(&counted, "shadow_queued"), number(&before, "shadow_queued") + 1.0);
    assert!(store::delete_workload(&db, &id).await.unwrap());
}
