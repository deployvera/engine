// SPDX-License-Identifier: FSL-1.1-ALv2
//! Deploy on push: the one thing a git forge may call, on a listener of its own
//! (`ENGINE_HOOK_LISTEN`). `POST /hooks/{workload}` with a signature made from the workload's hook
//! secret queues a build of the configured branch; there is nothing to read here, and an unknown
//! workload, a workload without deploy on push and a wrong signature get the same answer.

mod limit;
mod payload;
mod pull;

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
use contract::store::{self, Error};
use futures_util::StreamExt;
use hmac::{Hmac, KeyInit, Mac};
use limit::{Entered, Limits};
use serde_json::json;
use sha2::Sha256;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use tokio::sync::{Semaphore, SemaphorePermit};

pub(crate) use payload::check_watch_paths;
pub(crate) use pull::Pull;

/// A larger push is refused with 413 and has to be deployed by hand.
const BODY_LIMIT: usize = 1 << 20;
const READ_TIMEOUT: Duration = Duration::from_secs(5);
/// Bytes of all bodies of one [`Share`] in memory at once: the API unit may use 64 MiB
/// (`MemoryMax`).
const MEMORY: usize = 6 << 20;
/// Bodies of one [`Share`] in progress at once.
const SLOTS: usize = 64;
/// The name of these calls in the audit log.
const ACTOR: &str = "push-hook";

/// Unknown addresses have one and forges ([`limit`]) another, so neither can take the other's.
struct Share {
    memory: Semaphore,
    slots: Semaphore,
}

impl Default for Share {
    fn default() -> Self {
        Self { memory: Semaphore::new(MEMORY), slots: Semaphore::new(SLOTS) }
    }
}

#[derive(Clone)]
struct Hooks {
    app: AppState,
    limits: Arc<Mutex<Limits>>,
    unknown: Arc<Share>,
    forges: Arc<Share>,
    /// Checked instead of a secret when there is none, so both take the same work.
    decoy: Arc<str>,
}

/// The router of `ENGINE_HOOK_LISTEN`; everything but `POST /hooks/{workload}` is a 404 or 405.
pub fn router(app: AppState) -> Result<IntoMakeServiceWithConnectInfo<Router, SocketAddr>, String> {
    let decoy = crate::access::new_token().map_err(|error| error.detail().to_owned())?;
    let hooks = Hooks {
        app,
        limits: Arc::default(),
        unknown: Arc::default(),
        forges: Arc::default(),
        decoy: decoy.into(),
    };
    Ok(Router::new()
        .route("/hooks/{workload}", post(receive))
        .fallback(|| async { StatusCode::NOT_FOUND })
        .with_state(hooks)
        .into_make_service_with_connect_info::<SocketAddr>())
}

impl Hooks {
    fn limits(&self) -> MutexGuard<'_, Limits> {
        self.limits.lock().unwrap_or_else(PoisonError::into_inner)
    }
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
/// all unknown addresses together.
fn caller(headers: &HeaderMap, peer: SocketAddr) -> IpAddr {
    text(headers, "x-forwarded-for")
        .and_then(|list| list.rsplit(',').next()?.trim().parse().ok())
        .unwrap_or_else(|| peer.ip())
}

const SIGNATURES: [&str; 4] =
    ["x-hub-signature-256", "x-gitea-signature", "x-forgejo-signature", "x-gitlab-token"];

type Seal = Hmac<Sha256>;

fn seal(secret: &str) -> Seal {
    // HMAC accepts a key of any length, so this cannot fail.
    Seal::new_from_slice(secret.as_bytes()).expect("HMAC takes any key length")
}

/// True when a signature header of the forge matches `seal`, which was made with `secret` over the
/// body. GitLab sends the secret itself. Every comparison is in constant time and is made for a
/// decoy secret too.
fn signed(headers: &HeaderMap, secret: &str, seal: Seal) -> bool {
    let expected: String =
        seal.finalize().into_bytes().iter().map(|byte| format!("{byte:02x}")).collect();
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
    // Answered before the body is read: this costs nobody else a place, whoever sends it.
    if SIGNATURES.iter().all(|name| !headers.contains_key(*name)) {
        return refused();
    }
    let from = limit::key(caller(&headers, peer));
    let Some(Entered { forge, held }) = hooks.limits().enter(from, &id, Instant::now()) else {
        return busy();
    };
    // A forge sends one call per workload of a repository at the same moment: they wait in line.
    let share = if forge { &hooks.forges } else { &hooks.unknown };
    let places = async { (held.acquire().await, share.slots.acquire().await) };
    let Ok((Ok(_held), Ok(_slot))) = tokio::time::timeout(READ_TIMEOUT, places).await else {
        return busy();
    };
    let secret = if valid_workload_id(&id) {
        match find_secret(&hooks.app, &id).await {
            Ok(secret) => secret,
            Err(error) => return failed(error),
        }
    } else {
        None
    };
    let checked = secret.as_deref().unwrap_or(&hooks.decoy);
    let mut seal = seal(checked);
    let reading = read_body(&share.memory, body, &mut seal, secret.is_some());
    let (body, _memory) = match tokio::time::timeout(READ_TIMEOUT, reading).await {
        Ok(Ok(read)) => read,
        Ok(Err(refusal)) => return refusal,
        Err(_) => return StatusCode::REQUEST_TIMEOUT.into_response(),
    };
    let genuine = signed(&headers, checked, seal);
    if secret.is_none() {
        return refused();
    }
    if !genuine {
        note_refused(hooks.app.clone(), id);
        return refused();
    }
    if !hooks.limits().push(from, forge, &id, Instant::now()) {
        return busy();
    }
    match accept(&hooks.app, &id, &headers, &body).await {
        Ok(Some((result, release))) => {
            if release.is_some() {
                let path = format!("/hooks/{id}");
                record(&hooks.app, ACTOR, &Method::POST, &path, 202).await;
            }
            let status = match result {
                "deployed" | "preview" => StatusCode::ACCEPTED,
                "not_json" => StatusCode::BAD_REQUEST,
                _ => StatusCode::OK,
            };
            (status, Json(json!({ "result": result }))).into_response()
        }
        Ok(None) => (StatusCode::OK, Json(json!({ "result": "duplicate" }))).into_response(),
        Err(error) => failed(error),
    }
}

/// Reads the body into `seal`, and into memory only when it can be of use (`keep`): someone who does
/// not know a workload with deploy on push occupies none, and gets the same answer as before.
async fn read_body<'a>(
    memory: &'a Semaphore,
    body: Body,
    seal: &mut Seal,
    keep: bool,
) -> Result<(Vec<u8>, SemaphorePermit<'a>), Response> {
    let mut stream = body.into_data_stream();
    let (mut kept, mut length) = (Vec::new(), 0);
    let mut taken = memory.try_acquire_many(0).map_err(|_| busy())?;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| StatusCode::BAD_REQUEST.into_response())?;
        length += chunk.len();
        if length > BODY_LIMIT {
            return Err(StatusCode::PAYLOAD_TOO_LARGE.into_response());
        }
        seal.update(&chunk);
        if keep {
            let size = u32::try_from(chunk.len()).unwrap_or(u32::MAX);
            taken.merge(memory.try_acquire_many(size).map_err(|_| busy())?);
            kept.extend_from_slice(&chunk);
        }
    }
    Ok((kept, taken))
}

/// A stored secret that does not open (another encryption key) is one for the operator's log; the
/// caller must not learn from it that the workload exists.
async fn find_secret(app: &AppState, id: &str) -> Result<Option<String>, String> {
    let client = app.pool.get().await.map_err(|error| error.to_string())?;
    match push::active_secret(&client, id).await {
        Err(Error::Data(why)) => {
            eprintln!("push hook: the hook secret of {id} cannot be read: {why}");
            Ok(None)
        }
        found => found.map_err(|error| error.to_string()),
    }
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
    let hash: String = {
        use sha2::Digest;
        Sha256::digest(body).iter().map(|byte| format!("{byte:02x}")).collect()
    };
    let pull = match pull::read(event, body) {
        Some(Ok(pull)) => {
            let name = format!("PR #{}", pull.number);
            let delivery = Delivery {
                id: delivery_id(headers, &hash),
                body_hash: &hash,
                branch: Some(&name),
                commit: Some(&pull.commit),
            };
            let done = crate::previews::receive(app, &mut client, &workload, &pull, &delivery);
            return done.await.map_err(|error| error.detail().to_owned());
        }
        Some(Err(why)) => Some(why),
        None => None,
    };
    let read = payload::read(event, body);
    let ignored = match &workload.source {
        Some(Source::Git { git_ref, .. }) => {
            payload::ignored(&read, git_ref.as_deref(), &settings.watch_paths)
        }
        _ => Some("no_git"),
    };
    let delivery = Delivery {
        id: delivery_id(headers, &hash),
        body_hash: &hash,
        branch: read.branch.as_deref(),
        commit: read.commit.as_deref(),
    };
    push::receive(&mut client, id, &delivery, pull.or(ignored))
        .await
        .map_err(|error| text_of(&error))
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

    fn signed(headers: &HeaderMap, secret: &str, body: &[u8]) -> bool {
        super::signed(headers, secret, seal(secret).chain_update(body))
    }

    #[tokio::test]
    async fn a_body_takes_memory_only_when_it_can_be_of_use() {
        let memory = Semaphore::new(100);
        let read = async |size: usize, keep| {
            let mut seal = seal(SECRET);
            let body = Body::from(vec![b'x'; size]);
            let done = read_body(&memory, body, &mut seal, keep).await;
            done.map(|(kept, permit)| (kept.len(), permit)).map_err(|error| error.status())
        };
        let (kept, first) = read(80, true).await.unwrap();
        assert_eq!((kept, memory.available_permits()), (80, 20));
        assert_eq!(read(80, true).await.unwrap_err(), StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(read(80, false).await.unwrap().0, 0, "for an unknown workload nothing is kept");
        drop(first);
        assert_eq!(read(100, true).await.unwrap().0, 100);
        assert_eq!(memory.available_permits(), 100);
        let large = read(BODY_LIMIT + 1, false).await.unwrap_err();
        assert_eq!(large, StatusCode::PAYLOAD_TOO_LARGE);
    }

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
