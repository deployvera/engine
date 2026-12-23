// SPDX-License-Identifier: FSL-1.1-ALv2
//! Deploy on push: the one thing a git forge may call, on a listener of its own
//! (`ENGINE_HOOK_LISTEN`). `POST /hooks/{workload}` with a signature made from the workload's hook
//! secret queues a build of the configured branch; there is nothing to read here, and an unknown
//! workload, a workload without deploy on push and a wrong signature get the same answer.

mod limit;
mod payload;

use crate::AppState;
use crate::access::{hash_token, record};
use axum::body::Body;
use axum::extract::connect_info::IntoMakeServiceWithConnectInfo;
use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use contract::model::{Source, valid_workload_id};
use contract::push::{self, Delivery};
use contract::store;
use hmac::{Hmac, KeyInit, Mac};
use limit::Limits;
use serde_json::json;
use sha2::Sha256;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use tokio::sync::Semaphore;

pub(crate) use payload::check_watch_paths;

/// A larger push is refused with 413 and has to be deployed by hand.
const BODY_LIMIT: usize = 1 << 20;
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// Bodies held at once: 8 MiB in all, because the API unit may use 64 MiB (`MemoryMax`).
const MAX_HELD: usize = 8;
/// The name of these calls in the audit log.
const ACTOR: &str = "push-hook";

#[derive(Clone)]
struct Hooks {
    app: AppState,
    limits: Arc<Mutex<Limits>>,
    held: Arc<Semaphore>,
    /// Checked instead of a secret when there is none, so both take the same work.
    decoy: Arc<str>,
}

/// The router of `ENGINE_HOOK_LISTEN`; everything but `POST /hooks/{workload}` is a 404 or 405.
pub fn router(app: AppState) -> Result<IntoMakeServiceWithConnectInfo<Router, SocketAddr>, String> {
    let decoy = crate::access::new_token().map_err(|error| error.detail().to_owned())?;
    let hooks = Hooks {
        app,
        limits: Arc::default(),
        held: Arc::new(Semaphore::new(MAX_HELD)),
        decoy: decoy.into(),
    };
    Ok(Router::new()
        .route("/hooks/{workload}", post(receive))
        .fallback(|| async { StatusCode::NOT_FOUND })
        .with_state(hooks)
        .into_make_service_with_connect_info::<SocketAddr>())
}

fn refused() -> Response {
    (StatusCode::UNAUTHORIZED, "refused").into_response()
}

fn busy() -> Response {
    (StatusCode::TOO_MANY_REQUESTS, "too many requests").into_response()
}

fn failed(cause: impl std::fmt::Display) -> Response {
    eprintln!("push hook: {cause}");
    (StatusCode::SERVICE_UNAVAILABLE, "try again later").into_response()
}

fn text<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name)?.to_str().ok()
}

/// The visitor as the engine's edge names it (it writes the last `X-Forwarded-For` entry itself).
/// Someone who reaches the listener without the edge can write any name, so [`Limits`] also counts
/// everyone together.
fn caller(headers: &HeaderMap, peer: SocketAddr) -> IpAddr {
    text(headers, "x-forwarded-for")
        .and_then(|list| list.rsplit(',').next()?.trim().parse().ok())
        .unwrap_or_else(|| peer.ip())
}

/// True when a signature header of the forge matches the body. GitLab sends the secret itself.
/// Every comparison is in constant time and is made for a decoy secret too.
fn signed(headers: &HeaderMap, secret: &str, body: &[u8]) -> bool {
    // HMAC accepts a key of any length, so this cannot fail.
    let mut mac =
        Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC takes any key length");
    mac.update(body);
    let expected: String =
        mac.finalize().into_bytes().iter().map(|byte| format!("{byte:02x}")).collect();
    let given = text(headers, "x-hub-signature-256")
        .map(|value| value.strip_prefix("sha256=").unwrap_or(""))
        .or_else(|| text(headers, "x-gitea-signature"))
        .or_else(|| text(headers, "x-forgejo-signature"));
    match (given, text(headers, "x-gitlab-token")) {
        (Some(given), _) => given.as_bytes().ct_eq(expected.as_bytes()).into(),
        (None, Some(token)) => {
            hash_token(token).as_bytes().ct_eq(hash_token(secret).as_bytes()).into()
        }
        (None, None) => false,
    }
}

async fn receive(
    State(hooks): State<Hooks>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let from = caller(&headers, peer);
    let allowed = |check: &dyn Fn(&mut Limits, Instant) -> bool| {
        let mut limits = hooks.limits.lock().unwrap_or_else(PoisonError::into_inner);
        check(&mut limits, Instant::now())
    };
    if !allowed(&|limits, now| limits.call(from, now)) {
        return busy();
    }
    let Ok(_held) = hooks.held.try_acquire() else { return busy() };
    let read = tokio::time::timeout(READ_TIMEOUT, axum::body::to_bytes(body, BODY_LIMIT)).await;
    let body = match read {
        Ok(Ok(body)) => body,
        Ok(Err(_)) => return StatusCode::PAYLOAD_TOO_LARGE.into_response(),
        Err(_) => return StatusCode::REQUEST_TIMEOUT.into_response(),
    };
    let secret = if valid_workload_id(&id) {
        match find_secret(&hooks.app, &id).await {
            Ok(secret) => secret,
            Err(error) => return failed(error),
        }
    } else {
        None
    };
    let genuine = signed(&headers, secret.as_deref().unwrap_or(&hooks.decoy), &body);
    if secret.is_none() {
        return refused();
    }
    if !genuine {
        note_refused(hooks.app.clone(), id);
        return refused();
    }
    if !allowed(&|limits, now| limits.push(&id, now)) {
        return busy();
    }
    match accept(&hooks.app, &id, &headers, &body).await {
        Ok(Some((result, release))) => {
            if release.is_some() {
                let path = format!("/hooks/{id}");
                record(&hooks.app, ACTOR, &Method::POST, &path, 202).await;
            }
            let status = match result {
                "deployed" => StatusCode::ACCEPTED,
                "not_json" => StatusCode::BAD_REQUEST,
                _ => StatusCode::OK,
            };
            (status, Json(json!({ "result": result }))).into_response()
        }
        Ok(None) => (StatusCode::OK, Json(json!({ "result": "duplicate" }))).into_response(),
        Err(error) => failed(error),
    }
}

async fn find_secret(app: &AppState, id: &str) -> Result<Option<String>, String> {
    let client = app.pool.get().await.map_err(|error| error.to_string())?;
    push::active_secret(&client, id).await.map_err(|error| error.to_string())
}

/// In the background: the answer to a wrong signature takes no longer than the one for an unknown
/// workload.
fn note_refused(app: AppState, id: String) {
    tokio::spawn(async move {
        if let Ok(client) = app.pool.get().await
            && let Err(error) = push::note_refused(&client, &id).await
        {
            eprintln!("push hook: {error}");
        }
    });
}

/// The delivery's own id, or the body's hash when the forge sends none we can keep.
fn delivery_id<'a>(headers: &'a HeaderMap, hash: &'a str) -> &'a str {
    ["x-github-delivery", "x-gitea-delivery", "x-forgejo-delivery", "idempotency-key"]
        .into_iter()
        .chain(["x-gitlab-event-uuid"])
        .find_map(|name| text(headers, name))
        .filter(|id| (1..=128).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_graphic()))
        .unwrap_or(hash)
}

async fn accept(
    app: &AppState,
    id: &str,
    headers: &HeaderMap,
    body: &[u8],
) -> Result<Option<(&'static str, Option<i64>)>, String> {
    let text_of = |error: &dyn std::fmt::Display| error.to_string();
    let mut client = app.pool.get().await.map_err(|error| text_of(&error))?;
    let workload = store::get_workload(&client, id).await.map_err(|error| text_of(&error))?;
    let settings = push::settings(&client, id).await.map_err(|error| text_of(&error))?;
    let (Some(workload), Some(settings)) = (workload, settings) else { return Ok(None) };
    let event = text(headers, "x-gitlab-event")
        .or_else(|| text(headers, "x-github-event"))
        .or_else(|| text(headers, "x-gitea-event"))
        .unwrap_or("");
    let read = payload::read(event, body);
    let ignored = match &workload.source {
        Some(Source::Git { git_ref, .. }) => {
            payload::ignored(&read, git_ref.as_deref(), &settings.watch_paths)
        }
        _ => Some("no_git"),
    };
    let hash: String = {
        use sha2::Digest;
        Sha256::digest(body).iter().map(|byte| format!("{byte:02x}")).collect()
    };
    let delivery = Delivery {
        id: delivery_id(headers, &hash),
        body_hash: &hash,
        branch: read.branch.as_deref(),
        commit: read.commit.as_deref(),
    };
    push::receive(&mut client, id, &delivery, ignored).await.map_err(|error| text_of(&error))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderName;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|(name, value)| (HeaderName::from_static(name), value.parse().unwrap()))
            .collect()
    }

    /// The example of GitHub's "Validating webhook deliveries" page.
    const SECRET: &str = "It's a Secret to Everybody";
    const BODY: &[u8] = b"Hello, World!";
    const SIGNATURE: &str = "757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17";

    #[test]
    fn the_published_signature_is_accepted_and_nothing_near_it() {
        let github = format!("sha256={SIGNATURE}");
        assert!(signed(&headers(&[("x-hub-signature-256", &github)]), SECRET, BODY));
        assert!(signed(&headers(&[("x-gitea-signature", SIGNATURE)]), SECRET, BODY));
        assert!(signed(&headers(&[("x-forgejo-signature", SIGNATURE)]), SECRET, BODY));
        assert!(signed(&headers(&[("x-gitlab-token", SECRET)]), SECRET, BODY));
        for wrong in [
            vec![],
            vec![("x-hub-signature-256", SIGNATURE)],
            vec![("x-hub-signature-256", "sha256=")],
            vec![("x-hub-signature-256", "")],
            vec![("x-hub-signature", github.as_str())],
            vec![("x-gitea-signature", &SIGNATURE[..63])],
            vec![("x-gitlab-token", "")],
            vec![("x-gitlab-token", SIGNATURE)],
            // A wrong signature is not saved by another header.
            vec![("x-hub-signature-256", "sha256=00"), ("x-gitlab-token", SECRET)],
        ] {
            assert!(!signed(&headers(&wrong), SECRET, BODY), "{wrong:?}");
        }
        assert!(!signed(&headers(&[("x-hub-signature-256", &github)]), SECRET, b"Hello, World?"));
        assert!(!signed(&headers(&[("x-hub-signature-256", &github)]), "other", BODY));
    }

    #[test]
    fn the_caller_is_the_entry_the_edge_wrote() {
        let peer: SocketAddr = "10.0.1.1:999".parse().unwrap();
        let from = |value| caller(&headers(&[("x-forwarded-for", value)]), peer).to_string();
        assert_eq!(from("6.6.6.6, 203.0.113.9"), "203.0.113.9");
        assert_eq!(from("nonsense"), "10.0.1.1");
        assert_eq!(caller(&HeaderMap::new(), peer).to_string(), "10.0.1.1");
    }

    #[test]
    fn an_unusable_delivery_id_becomes_the_hash() {
        assert_eq!(delivery_id(&headers(&[("x-github-delivery", "72d3162e")]), "h"), "72d3162e");
        assert_eq!(delivery_id(&headers(&[("x-github-delivery", "a b")]), "h"), "h");
        assert_eq!(delivery_id(&headers(&[("x-gitea-delivery", &"x".repeat(129))]), "h"), "h");
        assert_eq!(delivery_id(&HeaderMap::new(), "h"), "h");
    }
}
