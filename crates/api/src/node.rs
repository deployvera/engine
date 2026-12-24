// SPDX-License-Identifier: FSL-1.1-ALv2
//! What only the controller can see or do, asked through `contract::requests`: the parts of a
//! Compose workload, what its volumes hold, whether a registry login works. The API has no access
//! to Docker, so a request waits here for the controller's answer, for seconds.

use crate::AppState;
use crate::access::{Actor, record};
use crate::error::ApiError;
use crate::workloads::load;
use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{Extension, Path, Query, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Response};
use contract::model::{Workload, valid_service_name};
use contract::requests::{self, Answer, Ask, Listing, NO_CONTAINER, NOT_FOUND, Part, PartAction};
use contract::store;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio::time::Instant;

/// A look at containers takes well under a second; a page waits for it.
const PARTS_WAIT: Duration = Duration::from_secs(6);
/// Reading a volume starts a container and may measure for eight seconds.
const READ_WAIT: Duration = Duration::from_secs(15);
/// Stopping gives the part ten seconds to end by itself.
const ACT_WAIT: Duration = Duration::from_secs(30);
const LOOK_EVERY: Duration = Duration::from_millis(150);
/// A downloaded file is in memory until the browser has it, and the service has 64 MB.
static DOWNLOADS: Semaphore = Semaphore::const_new(2);
const PIECE_BYTES: usize = 64 * 1024;

/// The admin UI has its own words for these.
pub(crate) const TOO_MANY: &str =
    "too many requests are waiting for the controller: try again soon";
pub(crate) const NO_ANSWER: &str =
    "the controller did not answer: nothing was done, try again soon";
pub(crate) const TOO_SLOW: &str =
    "this took too long: look again soon, it may still have been done";

/// Sends `ask` to the controller and waits for the answer, at most `wait`.
async fn ask(
    app: &AppState,
    workload: Option<&str>,
    ask: &Ask,
    wait: Duration,
) -> Result<Answer, ApiError> {
    let sent = requests::send(&*app.pool.get().await?, workload, ask).await?;
    let id = sent.ok_or_else(|| ApiError::unavailable(TOO_MANY))?;
    let until = Instant::now() + wait;
    loop {
        tokio::time::sleep(LOOK_EVERY).await;
        // The connection goes back to the pool between two looks.
        let client = app.pool.get().await?;
        if let Some(done) = requests::take(&client, id).await? {
            return done.map_err(|why| match why.as_str() {
                NOT_FOUND | NO_CONTAINER => ApiError::not_found(why),
                _ => ApiError::conflict(why),
            });
        }
        if Instant::now() >= until {
            let never_began = requests::give_up(&client, id).await?;
            return Err(ApiError::unavailable(if never_began { NO_ANSWER } else { TOO_SLOW }));
        }
    }
}

fn parsed<T: serde::de::DeserializeOwned>(answer: Answer) -> Result<T, ApiError> {
    serde_json::from_value(answer.value).map_err(ApiError::internal)
}

/// The accepted Compose file of the live release.
async fn live_file(
    client: &tokio_postgres::Client,
    workload: &Workload,
) -> Result<Option<Value>, ApiError> {
    let (Some(_), Some(release)) = (&workload.spec.compose, workload.current_release) else {
        return Ok(None);
    };
    Ok(store::release_compose(client, release).await?.map(|mut compose| compose["file"].take()))
}

/// The services of a Compose workload; none before its first good deploy.
pub(crate) async fn services(
    client: &tokio_postgres::Client,
    workload: &Workload,
) -> Result<Vec<String>, ApiError> {
    let file = live_file(client, workload).await?.unwrap_or_default();
    let names = file["services"].as_object().into_iter().flat_map(|all| all.keys());
    Ok(names.filter(|name| valid_service_name(name)).cloned().collect())
}

fn needs_compose(workload: &Workload) -> Result<(), ApiError> {
    if workload.spec.compose.is_some() {
        return Ok(());
    }
    Err(ApiError::bad_request("only a Compose workload has parts"))
}

/// Every service of the live release; one without a container has the state `absent`.
pub async fn parts(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Vec<Part>>, ApiError> {
    let client = app.pool.get().await?;
    let workload = load(&client, &id).await?;
    needs_compose(&workload)?;
    let services = services(&client, &workload).await?;
    drop(client);
    let mut parts: Vec<Part> = parsed(ask(&app, Some(&id), &Ask::Parts, PARTS_WAIT).await?)?;
    for service in services {
        if !parts.iter().any(|part| part.service == service) {
            parts.push(Part { service, state: "absent".into(), ..Part::default() });
        }
    }
    parts.sort_by(|a, b| a.service.cmp(&b.service));
    Ok(Json(parts))
}

/// Starts, stops or restarts the container of one service; the others keep running.
pub async fn act(
    State(app): State<AppState>,
    Path((id, service, action)): Path<(String, String, String)>,
) -> Result<StatusCode, ApiError> {
    let action = PartAction::parse(&action)
        .ok_or_else(|| ApiError::not_found("the action is start, stop or restart"))?;
    if !valid_service_name(&service) {
        return Err(ApiError::bad_request("not a service name"));
    }
    let workload = load(&*app.pool.get().await?, &id).await?;
    needs_compose(&workload)?;
    ask(&app, Some(&id), &Ask::Act { service, action }, ACT_WAIT).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// The last lines of a workload (or of one part of it), for an API without access to Docker.
pub(crate) async fn last_lines(
    app: &AppState,
    id: &str,
    service: Option<&str>,
    lines: u32,
) -> Result<String, ApiError> {
    let question = Ask::Logs { service: service.map(str::to_owned), lines: lines as usize };
    let answer = ask(app, Some(id), &question, PARTS_WAIT).await?;
    Ok(String::from_utf8_lossy(&answer.content.unwrap_or_default()).into_owned())
}

#[derive(Debug, Serialize)]
pub struct Volume {
    pub name: String,
    /// Where it is mounted; `service: path` for a Compose workload.
    pub places: Vec<String>,
    /// Absent when it could not be measured in time.
    pub bytes: Option<u64>,
    /// When the newest good backup ended.
    pub last_backup: Option<String>,
}

pub async fn volumes(
    State(app): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<Vec<Volume>>, ApiError> {
    let client = app.pool.get().await?;
    let workload = load(&client, &id).await?;
    let file = live_file(&client, &workload).await?;
    let disks = requests::disks(&id, &workload.spec, file.as_ref());
    if disks.is_empty() {
        return Ok(Json(Vec::new()));
    }
    let backups = contract::backups::backups(&client, &id).await?;
    let last = backups.into_iter().find(|backup| backup.status == "succeeded");
    let last = last.and_then(|backup| backup.finished_at);
    drop(client);
    // Without sizes the rest is still worth showing.
    let sizes = match ask(&app, Some(&id), &Ask::Sizes, READ_WAIT).await {
        Ok(answer) => answer.value,
        Err(error) => {
            eprintln!("cannot measure the volumes of {id}: {}", error.detail());
            Value::Null
        }
    };
    let volumes = disks.into_iter().map(|disk| Volume {
        bytes: sizes[&disk.name].as_u64(),
        name: disk.name,
        places: disk.places,
        last_backup: last.clone(),
    });
    Ok(Json(volumes.collect()))
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Inside {
    pub path: String,
}

/// Asks for something inside a volume the workload has.
async fn inside(
    app: &AppState,
    id: &str,
    volume: &str,
    path: &str,
    question: Ask,
) -> Result<Answer, ApiError> {
    requests::check_path(path).map_err(ApiError::bad_request)?;
    let client = app.pool.get().await?;
    let workload = load(&client, id).await?;
    let file = live_file(&client, &workload).await?;
    drop(client);
    let disks = requests::disks(id, &workload.spec, file.as_ref());
    if !disks.iter().any(|disk| disk.name == volume) {
        return Err(ApiError::not_found("the workload has no such volume"));
    }
    ask(app, Some(id), &question, READ_WAIT).await
}

/// One directory. `admin` only (`access::required_scope`): it holds customers' data.
pub async fn volume_files(
    State(app): State<AppState>,
    Path((id, volume)): Path<(String, String)>,
    Query(Inside { path }): Query<Inside>,
) -> Result<Json<Listing>, ApiError> {
    let question = Ask::Files { volume: volume.clone(), path: path.clone() };
    parsed(inside(&app, &id, &volume, &path, question).await?).map(Json)
}

/// One file as a download. `admin` only; every download is an audit row with its path.
pub async fn volume_file(
    State(app): State<AppState>,
    Extension(actor): Extension<Actor>,
    Path((id, volume)): Path<(String, String)>,
    Query(Inside { path }): Query<Inside>,
) -> Result<Response, ApiError> {
    let question = Ask::File { volume: volume.clone(), path: path.clone() };
    let permit = DOWNLOADS.try_acquire().map_err(|_| ApiError::unavailable(TOO_MANY));
    let outcome = match permit {
        Ok(permit) => {
            inside(&app, &id, &volume, &path, question).await.map(|answer| (answer, permit))
        }
        Err(error) => Err(error),
    };
    let status = outcome.as_ref().map_or_else(|error| error.status(), |_| StatusCode::OK);
    let seen = format!("/v1/workloads/{id}/volumes/{volume}/file?path={path}");
    record(&app, &actor.name, &Method::GET, &seen, status.as_u16()).await;
    let (answer, permit) = outcome?;
    let content = answer.content.unwrap_or_default();
    // The browser saves it: whatever a customer stored never runs on this origin.
    let headers = [
        (CONTENT_TYPE, "application/octet-stream".to_owned()),
        (CONTENT_DISPOSITION, format!("attachment; filename=\"{}\"", plain_name(&path))),
        (X_CONTENT_TYPE_OPTIONS, "nosniff".to_owned()),
        (CACHE_CONTROL, "no-store".to_owned()),
        (CONTENT_LENGTH, content.len().to_string()),
    ];
    Ok((headers, held(permit, content.into())).into_response())
}

/// A body that keeps `permit` until its last piece is taken or the browser has left.
fn held(permit: SemaphorePermit<'static>, content: Bytes) -> Body {
    let pieces = (0..content.len()).step_by(PIECE_BYTES);
    Body::from_stream(futures_util::stream::iter(pieces.map(move |from| {
        let _ = &permit;
        Ok::<_, std::convert::Infallible>(
            content.slice(from..content.len().min(from + PIECE_BYTES)),
        )
    })))
}

/// The last part of the path, as a file name every browser takes.
fn plain_name(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or_default();
    let safe = |c: char| if c.is_ascii_alphanumeric() || "._-".contains(c) { c } else { '_' };
    name.chars().map(safe).collect()
}

/// Whether the stored login of `host` works.
pub(crate) async fn try_registry(app: &AppState, host: &str) -> Result<(), ApiError> {
    ask(app, None, &Ask::Registry { host: host.to_owned() }, ACT_WAIT).await.map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_download_counts_until_its_body_is_gone() {
        static ONE: Semaphore = Semaphore::const_new(1);
        let content = Bytes::from(vec![7; 2 * PIECE_BYTES + 1]);
        let body = held(ONE.try_acquire().unwrap(), content.clone());
        assert!(ONE.try_acquire().is_err());
        assert_eq!(axum::body::to_bytes(body, usize::MAX).await.unwrap(), content);
        drop(held(ONE.try_acquire().unwrap(), content));
        assert!(ONE.try_acquire().is_ok());
    }

    #[test]
    fn a_download_gets_a_harmless_name() {
        assert_eq!(plain_name("a/b/report 1.csv"), "report_1.csv");
        assert_eq!(plain_name("x\";y=\r\n.html"), "x__y___.html");
    }
}
