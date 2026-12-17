// SPDX-License-Identifier: AGPL-3.0-only
//! Container state. It starts from one snapshot and is then updated from Docker events only:
//! Docker is never polled again. This module does not depend on Docker; `docker` translates.

use serde::Serialize;
use std::collections::HashMap;

/// Docker actions that change state. The same list is the daemon-side event filter, so the
/// `exec_*` events of health checks (hundreds per minute on a busy host) never reach the agent.
pub const WATCHED_ACTIONS: &[&str] = &[
    "create",
    "start",
    "restart",
    "die",
    "stop",
    "pause",
    "unpause",
    "oom",
    "rename",
    "health_status",
    "destroy",
];

/// A state change, printed as one JSON line and written to the database.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Change {
    /// Unix seconds: the event time; for a snapshot, the moment the list was taken.
    pub time: i64,
    pub id: String,
    pub name: String,
    pub image: String,
    /// Docker action; `snapshot` for the initial list, `vanished` for a container gone from a new list.
    pub action: String,
    /// State after the action: created, running, paused, exited, removed (Docker's own for snapshots).
    pub state: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub health: Option<String>,
}

/// A container event, independent of Docker's types.
#[derive(Debug, Clone, Default)]
pub struct Event {
    pub time: i64,
    pub id: String,
    pub action: String,
    pub attributes: HashMap<String, String>,
}

/// A container from the snapshot list.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub id: String,
    pub name: String,
    pub image: String,
    pub state: String,
    pub health: Option<String>,
}

#[derive(Debug, Clone)]
struct Container {
    name: String,
    image: String,
    state: String,
    exit_code: Option<i64>,
    health: Option<String>,
}

/// Last known state of the containers on this node.
#[derive(Debug, Default)]
pub struct Containers {
    by_id: HashMap<String, Container>,
}

impl Containers {
    /// Ids of all known containers.
    pub fn ids(&self) -> Vec<String> {
        self.by_id.keys().cloned().collect()
    }

    pub fn len(&self) -> usize {
        self.by_id.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_id.is_empty()
    }

    /// Replaces the state with a fresh snapshot (at start and whenever the event stream drops:
    /// events missed meanwhile may no longer be in Docker's buffer). Known containers absent
    /// from the list become `vanished`.
    pub fn replace(&mut self, time: i64, snapshot: Vec<Snapshot>) -> Vec<Change> {
        let mut previous = std::mem::take(&mut self.by_id);
        let mut changes = Vec::with_capacity(snapshot.len());
        for seen in snapshot {
            previous.remove(&seen.id);
            let container = Container {
                name: seen.name,
                image: seen.image,
                state: seen.state,
                exit_code: None,
                health: seen.health,
            };
            changes.push(change(time, &seen.id, "snapshot", &container));
            self.by_id.insert(seen.id, container);
        }
        for (id, mut container) in previous {
            container.state = "removed".into();
            changes.push(change(time, &id, "vanished", &container));
        }
        changes
    }

    /// Applies one event. Returns `None` for actions that are not tracked.
    pub fn apply(&mut self, event: &Event) -> Option<Change> {
        // Actions such as "health_status: healthy" have two parts.
        let (verb, detail) = match event.action.split_once(':') {
            Some((verb, detail)) => (verb, Some(detail.trim())),
            None => (event.action.as_str(), None),
        };
        if !WATCHED_ACTIONS.contains(&verb) {
            return None;
        }
        let attribute = |key: &str| event.attributes.get(key).cloned();
        let container = self.by_id.entry(event.id.clone()).or_insert_with(|| Container {
            name: attribute("name").unwrap_or_default(),
            image: attribute("image").unwrap_or_default(),
            state: "created".into(),
            exit_code: None,
            health: None,
        });
        match verb {
            "create" => container.state = "created".into(),
            "start" | "restart" | "unpause" => {
                container.state = "running".into();
                container.exit_code = None;
            }
            "die" => {
                container.state = "exited".into();
                container.exit_code = attribute("exitCode").and_then(|code| code.parse().ok());
            }
            "stop" => container.state = "exited".into(),
            "pause" => container.state = "paused".into(),
            "rename" => container.name = attribute("name").unwrap_or_default(),
            "health_status" => container.health = detail.map(str::to_owned),
            "destroy" => container.state = "removed".into(),
            _ => {} // oom: the state does not change, the event is still reported
        }
        let reported = change(event.time, &event.id, verb, container);
        if verb == "destroy" {
            self.by_id.remove(&event.id);
        }
        Some(reported)
    }
}

/// Health from Docker's list status text: "Up 3 hours (healthy)", "(health: starting)".
pub fn health_from_status(status: &str) -> Option<String> {
    let inner = status.rsplit_once('(')?.1.strip_suffix(')')?;
    let health = inner.strip_prefix("health: ").unwrap_or(inner);
    if matches!(health, "healthy" | "unhealthy" | "starting") {
        Some(health.to_owned())
    } else {
        None
    }
}

fn change(time: i64, id: &str, action: &str, container: &Container) -> Change {
    Change {
        time,
        id: id.to_owned(),
        name: container.name.clone(),
        image: container.image.clone(),
        action: action.to_owned(),
        state: container.state.clone(),
        exit_code: container.exit_code,
        health: container.health.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(action: &str, attributes: &[(&str, &str)]) -> Event {
        Event {
            time: 100,
            id: "c1".into(),
            action: action.into(),
            attributes: attributes
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
        }
    }

    fn snapshot(id: &str, state: &str) -> Snapshot {
        Snapshot {
            id: id.into(),
            name: format!("{id}-name"),
            image: "nginx:1".into(),
            state: state.into(),
            health: None,
        }
    }

    #[test]
    fn follows_a_container_from_create_to_destroy() {
        let mut containers = Containers::default();
        let attrs = [("name", "web"), ("image", "nginx:1")];

        let created = containers.apply(&event("create", &attrs)).unwrap();
        assert_eq!((created.name.as_str(), created.state.as_str()), ("web", "created"));

        let started = containers.apply(&event("start", &attrs)).unwrap();
        assert_eq!(started.state, "running");

        let died = containers.apply(&event("die", &[("exitCode", "137")])).unwrap();
        assert_eq!((died.state.as_str(), died.exit_code), ("exited", Some(137)));
        assert_eq!(died.name, "web", "the name is remembered from the first event");

        let destroyed = containers.apply(&event("destroy", &[])).unwrap();
        assert_eq!(destroyed.state, "removed");
        assert!(containers.is_empty());
    }

    #[test]
    fn restart_clears_the_previous_exit_code() {
        let mut containers = Containers::default();
        containers.apply(&event("die", &[("exitCode", "1")]));
        let started = containers.apply(&event("start", &[])).unwrap();
        assert_eq!((started.state.as_str(), started.exit_code), ("running", None));
    }

    #[test]
    fn records_health_and_rename() {
        let mut containers = Containers::default();
        let healthy = containers.apply(&event("health_status: healthy", &[])).unwrap();
        assert_eq!(
            (healthy.action.as_str(), healthy.health.as_deref()),
            ("health_status", Some("healthy"))
        );

        let attrs = [("name", "web-2"), ("oldName", "/web")];
        let renamed = containers.apply(&event("rename", &attrs)).unwrap();
        assert_eq!((renamed.name.as_str(), renamed.health.as_deref()), ("web-2", Some("healthy")));
    }

    #[test]
    fn ignores_exec_and_other_noise() {
        let mut containers = Containers::default();
        assert!(containers.apply(&event("exec_start: sh -c true", &[])).is_none());
        assert!(containers.apply(&event("exec_die", &[])).is_none());
        assert!(containers.apply(&event("attach", &[])).is_none());
        assert!(containers.is_empty(), "noise does not create records");
    }

    #[test]
    fn replace_reports_snapshot_and_vanished_containers() {
        let mut containers = Containers::default();
        containers.replace(1, vec![snapshot("old", "running"), snapshot("kept", "running")]);

        let changes = containers.replace(2, vec![snapshot("kept", "exited")]);
        let summary: Vec<_> = changes
            .iter()
            .map(|change| (change.id.as_str(), change.action.as_str(), change.state.as_str()))
            .collect();
        assert_eq!(summary, [("kept", "snapshot", "exited"), ("old", "vanished", "removed")]);
        assert_eq!(containers.len(), 1);
    }

    #[test]
    fn reads_health_from_list_status() {
        assert_eq!(health_from_status("Up 3 hours (healthy)").as_deref(), Some("healthy"));
        assert_eq!(
            health_from_status("Up 2 seconds (health: starting)").as_deref(),
            Some("starting")
        );
        assert_eq!(health_from_status("Up 1 minute (unhealthy)").as_deref(), Some("unhealthy"));
        assert_eq!(health_from_status("Exited (0) 5 minutes ago"), None);
        assert_eq!(health_from_status("Up 3 hours"), None);
    }

    #[test]
    fn serializes_as_one_json_line_without_empty_fields() {
        let mut containers = Containers::default();
        let started = containers.apply(&event("start", &[("name", "web")])).unwrap();
        let line = serde_json::to_string(&started).unwrap();
        assert_eq!(
            line,
            r#"{"time":100,"id":"c1","name":"web","image":"","action":"start","state":"running"}"#
        );
    }
}
