// SPDX-License-Identifier: AGPL-3.0-only
//! Container output of a workload: the last lines as text, or a live stream (`follow=true`) as
//! server-sent events.

use crate::AppState;
use crate::error::ApiError;
use crate::workloads::load;
use axum::extract::{Path, Query, State};
use axum::http::header::CONTENT_TYPE;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use bollard::query_parameters::{ListContainersOptionsBuilder, LogsOptionsBuilder};
use futures_util::{StreamExt, stream};
use serde::Deserialize;
use std::collections::HashMap;
use std::convert::Infallible;
use tokio::sync::mpsc::unbounded_channel;

const DEFAULT_TAIL: u32 = 200;
const MAX_TAIL: u32 = 5000;
const MAX_TEXT_BYTES: usize = 1024 * 1024;

#[derive(Debug, Deserialize)]
pub struct LogsQuery {
    tail: Option<u32>,
    #[serde(default)]
    follow: bool,
}

/// The newest running container of the workload.
async fn running_container(docker: &bollard::Docker, id: &str) -> Result<String, ApiError> {
    let filters = HashMap::from([(
        "label",
        vec![
            format!("{}=true", contract::LABEL_MANAGED),
            format!("{}={id}", contract::LABEL_WORKLOAD),
        ],
    )]);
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
    {
        let client = app.pool.get().await?;
        load(&client, &id).await?;
    }
    let container = running_container(&app.docker, &id).await?;
    let tail = query.tail.unwrap_or(DEFAULT_TAIL).min(MAX_TAIL).to_string();
    let options = LogsOptionsBuilder::new()
        .stdout(true)
        .stderr(true)
        .tail(&tail)
        .follow(query.follow)
        .build();

    // A task owns the Docker stream and forwards chunks; dropping the receiver (the client went
    // away) ends it at the next chunk.
    let (send, mut receive) = unbounded_channel::<String>();
    let docker = app.docker.clone();
    tokio::spawn(async move {
        let mut output = std::pin::pin!(docker.logs(&container, Some(options)));
        while let Some(Ok(chunk)) = output.next().await {
            if send.send(chunk.to_string()).is_err() {
                break;
            }
        }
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
