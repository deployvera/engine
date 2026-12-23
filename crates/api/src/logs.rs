// SPDX-License-Identifier: FSL-1.1-ALv2
//! Container output of a workload: the last lines as text, or a live stream (`follow=true`) as
//! server-sent events.

use crate::AppState;
use crate::error::ApiError;
use crate::node;
use crate::workloads::load;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use bollard::query_parameters::{ListContainersOptionsBuilder, LogsOptionsBuilder};
use futures_util::{StreamExt, stream};
use serde::Deserialize;
use std::collections::HashMap;
use std::convert::Infallible;
use tokio::sync::mpsc::{Sender, channel};

const DEFAULT_TAIL: u32 = 200;
const MAX_TAIL: u32 = 5000;
const MAX_TEXT_BYTES: usize = 1024 * 1024;
/// Chunks waiting between the Docker stream and the client. With a chunk cut at `MAX_CHUNK_BYTES`
/// one request holds at most 256 x 64 KiB = 16 MiB; a client that falls this far behind is cut off.
const QUEUE_CHUNKS: usize = 256;
const MAX_CHUNK_BYTES: usize = 64 * 1024;

/// Cuts a chunk at `MAX_CHUNK_BYTES` (on a character boundary).
fn clip(mut chunk: String) -> String {
    if chunk.len() > MAX_CHUNK_BYTES {
        let mut end = MAX_CHUNK_BYTES;
        while !chunk.is_char_boundary(end) {
            end -= 1;
        }
        chunk.truncate(end);
        chunk.push_str(" [line cut]\n");
    }
    chunk
}

/// Forwards chunks into the bounded queue. Following: a full queue means the client reads too
/// slowly, so the stream ends (the client sees the event stream close and may reconnect) instead
/// of the API buffering without limit. Not following: the reader is this request itself, so wait.
async fn pump(
    mut output: impl futures_util::Stream<Item = String> + Unpin,
    send: Sender<String>,
    follow: bool,
) {
    while let Some(chunk) = output.next().await {
        let chunk = clip(chunk);
        let delivered =
            if follow { send.try_send(chunk).is_ok() } else { send.send(chunk).await.is_ok() };
        if !delivered {
            break;
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct LogsQuery {
    tail: Option<u32>,
    #[serde(default)]
    follow: bool,
    /// Compose workloads: the service whose container is read.
    service: Option<String>,
}

/// The newest running container of the workload.
async fn running_container(
    docker: &bollard::Docker,
    id: &str,
    service: Option<&str>,
) -> Result<String, ApiError> {
    let mut labels = vec![format!("{}={id}", contract::LABEL_WORKLOAD)];
    match service {
        // A Compose container carries `engine.compose`, not `engine.managed`.
        Some(service) => {
            labels.push(format!("{}=true", contract::LABEL_COMPOSE));
            labels.push(format!("com.docker.compose.service={service}"));
        }
        None => labels.push(format!("{}=true", contract::LABEL_MANAGED)),
    }
    let filters = HashMap::from([("label", labels)]);
    let options = ListContainersOptionsBuilder::default().filters(&filters).build();
    let containers = docker.list_containers(Some(options)).await.map_err(|error| {
        // Only the controller may use Docker in the demo install; say so instead of a bare 500.
        eprintln!("logs: docker is not reachable from the API: {error}");
        ApiError::unavailable(
            "container logs are not available: the API process has no access to Docker",
        )
    })?;
    containers
        .into_iter()
        .filter_map(|container| {
            let release: i64 = container.labels?.get(contract::LABEL_RELEASE)?.parse().ok()?;
            Some((release, container.id?))
        })
        .max_by_key(|(release, _)| *release)
        .map(|(_, container)| container)
        .ok_or_else(|| ApiError::not_found("the workload has no running container"))
}

pub async fn container_logs(
    State(app): State<AppState>,
    Path(id): Path<String>,
    Query(query): Query<LogsQuery>,
) -> Result<Response, ApiError> {
    let workload = {
        let client = app.pool.get().await?;
        load(&client, &id).await?
    };
    let service = match (workload.spec.compose.is_some(), query.service.as_deref()) {
        (true, Some(service)) if contract::model::valid_service_name(service) => Some(service),
        (true, _) => {
            return Err(ApiError::bad_request(
                "a Compose workload needs ?service=<name> (a service of its Compose file)",
            ));
        }
        (false, None) => None,
        (false, Some(_)) => {
            return Err(ApiError::bad_request("service only applies to Compose workloads"));
        }
    };
    let lines = query.tail.unwrap_or(DEFAULT_TAIL).min(MAX_TAIL);
    let container = match (running_container(&app.docker, &id, service).await, service) {
        // Without Docker the controller reads the last lines of a part; it does not follow them.
        (Err(error), Some(service))
            if error.status() == StatusCode::SERVICE_UNAVAILABLE && !query.follow =>
        {
            let text = node::part_log(&app, &id, service, lines).await?;
            return Ok(([(CONTENT_TYPE, "text/plain; charset=utf-8")], text).into_response());
        }
        (found, _) => found?,
    };
    let tail = lines.to_string();
    let options = LogsOptionsBuilder::new()
        .stdout(true)
        .stderr(true)
        .tail(&tail)
        .follow(query.follow)
        .build();

    // A task owns the Docker stream and forwards chunks; dropping the receiver (the client went
    // away) ends it at the next chunk.
    let (send, mut receive) = channel::<String>(QUEUE_CHUNKS);
    let docker = app.docker.clone();
    let follow = query.follow;
    tokio::spawn(async move {
        let output = docker
            .logs(&container, Some(options))
            .take_while(|chunk| std::future::ready(chunk.is_ok()))
            .filter_map(|chunk| std::future::ready(chunk.ok().map(|chunk| chunk.to_string())));
        pump(Box::pin(output), send, follow).await;
    });

    if query.follow {
        let events = stream::unfold(receive, |mut receive| async move {
            let chunk = receive.recv().await?;
            Some((Ok::<Event, Infallible>(Event::default().data(chunk)), receive))
        });
        return Ok(Sse::new(events).keep_alive(KeepAlive::default()).into_response());
    }
    let mut text = String::new();
    while let Some(chunk) = receive.recv().await {
        text.push_str(&chunk);
        if text.len() > MAX_TEXT_BYTES {
            text.push_str("\n[truncated]\n");
            break;
        }
    }
    Ok(([(CONTENT_TYPE, "text/plain; charset=utf-8")], text).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_follower_that_does_not_read_is_cut_off_with_bounded_memory() {
        let (send, mut receive) = channel::<String>(QUEUE_CHUNKS);
        let endless = stream::repeat("line\n".to_owned());
        // Finishes (does not spin forever) because the full queue ends the stream.
        tokio::time::timeout(
            std::time::Duration::from_secs(5),
            pump(Box::pin(endless), send, true),
        )
        .await
        .expect("the pump must stop when the queue is full");
        let mut queued = 0;
        while receive.try_recv().is_ok() {
            queued += 1;
        }
        assert_eq!(queued, QUEUE_CHUNKS);
    }

    #[tokio::test]
    async fn a_plain_read_waits_for_the_reader_instead_of_dropping() {
        let (send, mut receive) = channel::<String>(2);
        let reader = tokio::spawn(async move {
            let mut count = 0;
            while receive.recv().await.is_some() {
                count += 1;
            }
            count
        });
        let chunks: Vec<String> = (0..50).map(|n| format!("{n}\n")).collect();
        pump(Box::pin(stream::iter(chunks)), send, false).await;
        assert_eq!(reader.await.unwrap(), 50);
    }

    #[test]
    fn a_huge_line_is_cut_on_a_character_boundary() {
        let clipped = clip("ş".repeat(MAX_CHUNK_BYTES));
        assert!(clipped.len() <= MAX_CHUNK_BYTES + 16);
        assert!(clipped.ends_with("[line cut]\n"));
        assert_eq!(clip("short".into()), "short");
    }
}
