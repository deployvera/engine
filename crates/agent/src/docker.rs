// SPDX-License-Identifier: AGPL-3.0-only
//! The only place that talks to Docker: the snapshot list and the event stream.

use crate::state::{Change, Containers, Event, Snapshot, WATCHED_ACTIONS, health_from_status};
use bollard::Docker;
use bollard::errors::Error;
use bollard::models::{ContainerSummary, EventMessage, EventMessageTypeEnum};
use bollard::query_parameters::{EventsOptionsBuilder, ListContainersOptionsBuilder};
use futures_util::StreamExt;
use std::collections::HashMap;
use std::time::{SystemTime, UNIX_EPOCH};

pub fn unix_now() -> i64 {
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    i64::try_from(elapsed.as_secs()).unwrap_or(i64::MAX)
}

/// Snapshot of all containers. With Docker 29 and the containerd snapshotter an unfiltered list
/// resolves the image of every container (11-22 s for 131 containers), so it is called only at
/// start and when the stream drops; in between, state follows the events.
pub async fn snapshot(docker: &Docker) -> Result<Vec<Snapshot>, Error> {
    let options = ListContainersOptionsBuilder::default().all(true).build();
    let containers = docker.list_containers(Some(options)).await?;
    Ok(containers.into_iter().filter_map(to_snapshot).collect())
}

fn to_snapshot(container: ContainerSummary) -> Option<Snapshot> {
    let name = container.names?.into_iter().next().unwrap_or_default();
    Some(Snapshot {
        id: container.id?,
        name: name.trim_start_matches('/').to_owned(),
        image: container.image.unwrap_or_default(),
        state: container.state.map(|state| state.to_string()).unwrap_or_default(),
        health: container.status.as_deref().and_then(health_from_status),
    })
}

/// Follows container events from `since` (unix seconds), updates the state and hands every
/// change to `emit`. Returns when the stream closes or fails.
pub async fn follow(
    docker: &Docker,
    containers: &mut Containers,
    since: i64,
    mut emit: impl FnMut(Change),
) -> Result<(), Error> {
    let filters = HashMap::from([("type", vec!["container"]), ("event", WATCHED_ACTIONS.to_vec())]);
    let options =
        EventsOptionsBuilder::default().since(&since.to_string()).filters(&filters).build();
    let mut events = docker.events(Some(options));
    while let Some(message) = events.next().await {
        if let Some(change) = to_event(message?).and_then(|event| containers.apply(&event)) {
            emit(change);
        }
    }
    Ok(())
}

fn to_event(message: EventMessage) -> Option<Event> {
    if !matches!(message.typ, Some(EventMessageTypeEnum::CONTAINER)) {
        return None;
    }
    let actor = message.actor?;
    Some(Event {
        time: message.time.unwrap_or_else(unix_now),
        id: actor.id?,
        action: message.action?,
        attributes: actor.attributes.unwrap_or_default(),
    })
}
