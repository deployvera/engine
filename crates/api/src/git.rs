// SPDX-License-Identifier: FSL-1.1-ALv2
//! Repository access and deploy on push of a workload: `/v1/workloads/{id}/git...`, and the steps
//! the admin UI shares with it. Stored secrets go in and never come out, except a new hook secret,
//! which is shown once.

use crate::AppState;
use crate::access::new_token;
use crate::error::ApiError;
use crate::hooks::check_watch_paths;
use crate::shadow::Token;
use crate::workloads::load;
use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use builder::{Branches, RemoteError, Tools};
use contract::git::{self, Kind, Stored};
use contract::model::Source;
use contract::push::{self, Received, Settings};
use contract::secret;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio_postgres::Client;

/// The question to a git server in progress, of up to 20 seconds. One at a time: git runs inside
/// the memory limit of this daemon (`builder::ls_remote` bounds what it takes).
static ASKING: Semaphore = Semaphore::const_new(1);
const SHOWN_DELIVERIES: i64 = 20;

/// The git address of a workload, what it needs and what is stored.
pub struct View {
    pub url: String,
    pub kind: Kind,
    /// `host:port`; empty for a local trial address.
    pub host: String,
    pub stored: Stored,
    pub push: Option<Settings>,
    pub deliveries: Vec<Received>,
    /// The address to give to the forge; `None` while the hook listener is off.
    pub hook_url: Option<String>,
    /// Whether anything secret can be stored at all.
    pub sealing: bool,
}

impl View {
    /// The confirmed key of the current ssh server, unless the engine knows it by itself.
    pub fn confirmed_host_key(&self) -> Option<&str> {
        self.stored.host_key.as_ref().filter(|(host, _)| *host == self.host).map(|(_, k)| &**k)
    }

    pub fn host_is_known(&self) -> bool {
        !git::known_host_keys(&self.host).is_empty()
    }

    /// Whether the next build has access stored for the address it uses.
    pub fn ready(&self) -> bool {
        match self.kind {
            Kind::Token => self.stored.token_host.as_deref() == Some(&*self.host),
            Kind::Ssh => {
                self.stored.public_key.is_some()
                    && (self.host_is_known() || self.confirmed_host_key().is_some())
            }
        }
    }
}

async fn git_url(client: &Client, id: &str) -> Result<String, ApiError> {
    match load(client, id).await?.source {
        Some(Source::Git { url, .. }) => Ok(url),
        _ => Err(ApiError::conflict("the workload has no git source")),
    }
}

fn host_of(url: &str) -> Result<String, ApiError> {
    builder::repository_host(url)
        .ok_or_else(|| ApiError::conflict("the repository address has no host to give access to"))
}

pub(crate) fn need_sealing() -> Result<(), ApiError> {
    if secret::enabled() {
        return Ok(());
    }
    Err(ApiError::conflict(
        "set ENGINE_SECRET_KEY_FILE first: keys and tokens are only stored encrypted",
    ))
}

pub async fn view(app: &AppState, id: &str) -> Result<View, ApiError> {
    let client = app.pool.get().await?;
    let url = git_url(&client, id).await?;
    Ok(View {
        kind: Kind::of_url(&url),
        host: builder::repository_host(&url).unwrap_or_default(),
        stored: git::stored(&client, id).await?,
        push: push::settings(&client, id).await?,
        deliveries: push::deliveries(&client, id, SHOWN_DELIVERIES).await?,
        hook_url: hook_url(app, id),
        sealing: secret::enabled(),
        url,
    })
}

/// `GET /v1/workloads/{id}/git`.
pub async fn show(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let view = view(&app, &id).await?;
    let confirmed = view.confirmed_host_key().and_then(git::fingerprint);
    Ok(Json(json!({
        "access": if view.kind == Kind::Ssh { "key" } else { "token" },
        "host": view.host,
        "ready": view.ready(),
        "can_store": view.sealing,
        "key": view.stored.public_key.as_ref().map(|public| json!({
            "public_key": public,
            "host_known": view.host_is_known(),
            "host_fingerprint": confirmed,
        })),
        "token": view.stored.token_host.as_ref().map(|host| json!({ "host": host })),
        "push": {
            "url": view.hook_url,
            "enabled": view.push.as_ref().is_some_and(|push| push.enabled),
            "paused_at": view.push.as_ref().and_then(|push| push.paused_at.clone()),
            "watch_paths": view.push.as_ref().map_or(&[][..], |push| &push.watch_paths),
            "last_refused_at": view.push.as_ref().and_then(|push| push.last_refused_at.clone()),
            "deliveries": view.deliveries.iter().map(|d| json!({
                "received_at": d.received_at, "branch": d.branch, "commit": d.commit,
                "result": d.result, "release": d.release,
            })).collect::<Vec<_>>(),
        },
    })))
}

/// `PUT .../git/key`: a new deploy key; the old one stops working for the engine.
pub async fn put_key(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    need_sealing()?;
    let client = app.pool.get().await?;
    git_url(&client, &id).await?;
    let public = git::create_key(&client, &id).await?;
    Ok(Json(json!({ "public_key": public })))
}

async fn remove(app: &AppState, id: &str, kind: Kind) -> Result<StatusCode, ApiError> {
    let client = app.pool.get().await?;
    if git::remove(&client, id, kind).await? {
        return Ok(StatusCode::NO_CONTENT);
    }
    Err(ApiError::not_found("nothing of this kind is stored for the workload"))
}

pub async fn delete_key(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    remove(&app, &id, Kind::Ssh).await
}

pub async fn delete_token(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> Result<StatusCode, ApiError> {
    remove(&app, &id, Kind::Token).await
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TokenBody {
    token: Token,
}

/// `PUT .../git/token`: kept for the host of the current address only.
pub async fn put_token(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<TokenBody>,
) -> Result<StatusCode, ApiError> {
    need_sealing()?;
    builder::validate_git_token(body.token.as_str()).map_err(ApiError::bad_request)?;
    let client = app.pool.get().await?;
    let url = git_url(&client, &id).await?;
    if !url.starts_with("https://") {
        return Err(ApiError::bad_request("a git token needs an https repository URL"));
    }
    git::set_token(&client, &id, &host_of(&url)?, body.token.as_str()).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Why a question to a git server had no answer, for the API's caller.
fn explain(error: RemoteError) -> ApiError {
    ApiError::conflict(match error {
        RemoteError::Denied => {
            "the git server refused: wrong or missing access, or no such repository".into()
        }
        RemoteError::NoKey => "an ssh address needs a deploy key; create one first".into(),
        RemoteError::HostKey => {
            "the key of the git server is not confirmed, or it showed another one".into()
        }
        RemoteError::Unreachable => "the git server cannot be reached".into(),
        RemoteError::Timeout => "the git server did not answer in time".into(),
        RemoteError::Refused(why) => why,
        RemoteError::Other => "git could not read the repository".to_owned(),
    })
}

fn tools(app: &AppState) -> Tools {
    Tools { allow_local_sources: app.allow_local_sources, ..Tools::default() }
}

fn busy() -> ApiError {
    ApiError::unavailable("another connection check is running; try again in a few seconds")
}

/// The branches of `url`, read with what the workload `id` has stored for that host.
pub async fn branches(
    app: &AppState,
    id: Option<&str>,
    url: &str,
) -> Result<Result<Branches, RemoteError>, ApiError> {
    let _one = ASKING.try_acquire().map_err(|_| busy())?;
    let access = match (id, builder::repository_host(url)) {
        (Some(id), Some(host)) => {
            let client = app.pool.get().await?;
            git::credential(&client, id, Kind::of_url(url), &host).await?
        }
        _ => None,
    };
    Ok(builder::ls_remote(url, access.as_ref(), &tools(app)).await)
}

/// [`branches`] of the workload's own address.
pub async fn check(app: &AppState, id: &str) -> Result<Result<Branches, RemoteError>, ApiError> {
    let url = {
        let client = app.pool.get().await?;
        git_url(&client, id).await?
    };
    branches(app, Some(id), &url).await
}

/// `POST .../git/test`.
pub async fn test(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let found = check(&app, &id).await?.map_err(explain)?;
    Ok(Json(json!({ "default": found.default, "branches": found.names })))
}

/// The key the workload's ssh server shows, and its fingerprint.
pub async fn scan(
    app: &AppState,
    id: &str,
) -> Result<Result<(String, String), RemoteError>, ApiError> {
    let url = {
        let client = app.pool.get().await?;
        git_url(&client, id).await?
    };
    let _one = ASKING.try_acquire().map_err(|_| busy())?;
    Ok(builder::host_key(&url, &tools(app)).await.map(|key| {
        let print = git::fingerprint(&key).unwrap_or_default();
        (key, print)
    }))
}

/// `POST .../git/scan`: nothing is stored; the caller compares the fingerprint and confirms the key
/// with `PUT .../git/host-key`.
pub async fn scan_host(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let (key, fingerprint) = scan(&app, &id).await?.map_err(explain)?;
    Ok(Json(json!({ "host_key": key, "fingerprint": fingerprint })))
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostKeyBody {
    pub host_key: String,
}

/// `PUT .../git/host-key`: from now on only this key is accepted from the current host.
pub async fn put_host_key(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<HostKeyBody>,
) -> Result<StatusCode, ApiError> {
    if !git::valid_host_key(&body.host_key) {
        return Err(ApiError::bad_request("host_key must be a type and its base64 key"));
    }
    let client = app.pool.get().await?;
    let url = git_url(&client, &id).await?;
    let host = host_of(&url)?;
    if Kind::of_url(&url) != Kind::Ssh || !git::known_host_keys(&host).is_empty() {
        return Err(ApiError::conflict("the engine needs no confirmed key for this address"));
    }
    if !git::trust_host(&client, &id, &host, &body.host_key).await? {
        return Err(ApiError::conflict("create a deploy key first"));
    }
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PushBody {
    pub enabled: Option<bool>,
    pub watch_paths: Option<Vec<String>>,
    /// `false` resumes after a rollback.
    pub paused: Option<bool>,
}

/// Changes deploy on push. The first `enabled: true` makes the hook secret, returned this once.
pub async fn change_push(
    app: &AppState,
    id: &str,
    body: PushBody,
) -> Result<Option<String>, ApiError> {
    if let Some(paths) = &body.watch_paths {
        check_watch_paths(paths).map_err(ApiError::bad_request)?;
    }
    let client = app.pool.get().await?;
    git_url(&client, id).await?;
    let mut made = None;
    if push::settings(&client, id).await?.is_none() {
        if body.enabled != Some(true) {
            return Err(ApiError::conflict("deploy on push is not set up for this workload"));
        }
        made = Some(store_new_secret(&client, id).await?);
    }
    push::change(&client, id, body.enabled, body.watch_paths.as_deref(), body.paused).await?;
    Ok(made)
}

/// `PUT .../git/push`.
pub async fn put_push(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Json(body): Json<PushBody>,
) -> Result<Json<Value>, ApiError> {
    let secret = change_push(&app, &id, body).await?;
    Ok(Json(json!({ "secret": secret, "url": hook_url(&app, &id) })))
}

pub fn hook_url(app: &AppState, id: &str) -> Option<String> {
    app.hook_url.as_ref().map(|base| format!("{base}/hooks/{id}"))
}

async fn store_new_secret(client: &Client, id: &str) -> Result<String, ApiError> {
    need_sealing()?;
    let value = new_token()?.replacen("enk_", "enh_", 1);
    push::set_secret(client, id, &value).await?;
    Ok(value)
}

/// A new hook secret; the old one stops working at once.
pub async fn new_secret(app: &AppState, id: &str) -> Result<String, ApiError> {
    let client = app.pool.get().await?;
    if push::settings(&client, id).await?.is_none() {
        return Err(ApiError::conflict("deploy on push is not set up for this workload"));
    }
    store_new_secret(&client, id).await
}

/// `POST .../git/push/rotate`.
pub async fn rotate(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let secret = new_secret(&app, &id).await?;
    Ok(Json(json!({ "secret": secret, "url": hook_url(&app, &id) })))
}
