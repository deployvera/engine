// SPDX-License-Identifier: FSL-1.1-ALv2
//! A repository token sent with a shadow build (`ENGINE_TEST_DATABASE_URL`; CI sets it): checked,
//! kept only in `engine.release_credentials`, and in no response, release, workload or audit row.

use reqwest::{Client, StatusCode};
use serde_json::{Value, json};

const TOKEN: &str = "shadow-token-key-0123456789";
const GIT_TOKEN: &str = "ghs_apitokensecret0123456789";

async fn call(base: &str, method: &str, path: &str, body: Option<Value>) -> (StatusCode, String) {
    let method = reqwest::Method::from_bytes(method.as_bytes()).unwrap();
    let mut request = Client::new().request(method, format!("{base}{path}")).bearer_auth(TOKEN);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.unwrap();
    (response.status(), response.text().await.unwrap())
}

#[tokio::test]
async fn a_git_token_is_validated_stored_apart_and_never_echoed() {
    let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
        eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
        return;
    };
    let mut db = contract::connect(&url).await.unwrap();
    contract::migrate(&mut db).await.unwrap();
    db.execute(
        "DELETE FROM engine.releases WHERE kind = 'shadow' AND status IN ('queued', 'building')",
        &[],
    )
    .await
    .unwrap();
    let state = api::AppState::new(&url, TOKEN, true).unwrap().with_node_capacity(None, None);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, api::router(state)).await.unwrap() });
    let nonce =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();

    let (secure, plain) = (format!("s{nonce:x}"), format!("p{nonce:x}"));
    for (id, repo) in [(&secure, "https://example.com/a.git"), (&plain, "http://example.com/a.git")]
    {
        let source = json!({"kind": "git", "url": repo});
        let body = json!({"id": id, "port": 8080, "source": source});
        let (status, text) = call(&base, "POST", "/v1/workloads", Some(body)).await;
        assert_eq!(status, StatusCode::CREATED, "{text}");
    }

    // Refused: a token for a plain-http repository, and tokens that are not one printable word.
    let queue = |id: &str| format!("/v1/workloads/{id}/shadow-builds");
    for (id, token) in
        [(&plain, GIT_TOKEN), (&secure, ""), (&secure, "has space"), (&secure, "a\nb")]
    {
        let (status, text) =
            call(&base, "POST", &queue(id), Some(json!({"git_token": token}))).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{token:?}: {text}");
        assert!(!text.contains(GIT_TOKEN));
    }
    let (status, _) = call(&base, "POST", &queue(&secure), Some(json!({"git_token": ["x"]}))).await;
    assert!(status.is_client_error());

    // Accepted: 202 without the token, a credentials row, and nothing else holds it.
    let (status, text) =
        call(&base, "POST", &queue(&secure), Some(json!({"git_token": GIT_TOKEN}))).await;
    assert_eq!(status, StatusCode::ACCEPTED, "{text}");
    assert!(!text.contains(GIT_TOKEN));
    let release = serde_json::from_str::<Value>(&text).unwrap()["id"].as_i64().unwrap();
    let stored = db
        .query_one(
            "SELECT git_token, expires_at > now() AND expires_at < now() + interval '61 minutes'
             FROM engine.release_credentials WHERE release_id = $1",
            &[&release],
        )
        .await
        .unwrap();
    assert_eq!(stored.get::<_, String>(0), GIT_TOKEN);
    assert!(stored.get::<_, bool>(1), "an hour at most");
    for what in [
        format!("/v1/workloads/{secure}"),
        format!("/v1/workloads/{secure}/releases/{release}"),
        format!("/v1/audit?workload={secure}&limit=50"),
        "/v1/shadow/report".to_owned(),
    ] {
        let (status, text) = call(&base, "GET", &what, None).await;
        assert_eq!(status, StatusCode::OK, "{what}");
        assert!(!text.contains(GIT_TOKEN), "{what} shows the token");
    }
    let leaked: i64 = db
        .query_one(
            "SELECT (SELECT count(*) FROM engine.releases WHERE row(releases.*)::text LIKE '%' || $1 || '%')
                  + (SELECT count(*) FROM engine.audit_log WHERE row(audit_log.*)::text LIKE '%' || $1 || '%')
                  + (SELECT count(*) FROM engine.workloads WHERE row(workloads.*)::text LIKE '%' || $1 || '%')",
            &[&GIT_TOKEN],
        )
        .await
        .unwrap()
        .get(0);
    assert_eq!(leaked, 0);

    for id in [&secure, &plain] {
        let (status, _) = call(&base, "DELETE", &format!("/v1/workloads/{id}"), None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
}
