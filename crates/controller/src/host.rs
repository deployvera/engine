// SPDX-License-Identifier: AGPL-3.0-only
//! The host's containers for the admin UI, and the operator's start/stop/restart requests.
//!
//! The API has no Docker access on purpose, so this is where Docker is read and obeyed. While an
//! admin page is open (`engine.host_topology.wanted_until`) the controller takes a sanitized
//! snapshot about every 5 seconds; with nobody looking it does nothing. Queued actions
//! (`engine.container_actions`) are picked up on `NOTIFY engine_host`, checked against the
//! protected list again (the API already did; this side trusts nothing it was told) and executed.
//! It runs beside the converge loop on the same single thread, over a connection of its own.

use bollard::Docker;
use bollard::models::{ContainerInspectResponse, ContainerStatsResponse, ContainerSummary};
use bollard::query_parameters::{
    InspectContainerOptions, ListContainersOptionsBuilder, RestartContainerOptionsBuilder,
    StartContainerOptions, StatsOptionsBuilder, StopContainerOptionsBuilder,
};
use contract::host::{self, Container, Kind, Snapshot};
use futures_util::StreamExt;
use std::collections::HashMap;
use std::time::Duration;

const COLLECT_EVERY: Duration = Duration::from_secs(5);
const FACTS_EVERY: Duration = Duration::from_secs(60);
/// Nobody is looking: only queued actions can wake the loop; this is the safety net.
const IDLE_TICK: Duration = Duration::from_secs(60);
const RETRY_DELAY: Duration = Duration::from_secs(5);
const STATS_TIMEOUT: Duration = Duration::from_secs(5);
const GRACE_SECONDS: i32 = 10;
const CONCURRENCY: usize = 8;
const ACTIONS_PER_PASS: i64 = 5;

fn text<T: serde::Serialize>(value: &T) -> Option<String> {
    serde_json::to_value(value).ok()?.as_str().map(str::to_owned).filter(|text| !text.is_empty())
}

fn capped(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// A summary of one container, built only from the fields the snapshot is allowed to hold.
/// Labels are read for three keys and none of their values is stored; the command, environment
/// and mounts are never looked at.
pub fn from_summary(summary: &ContainerSummary) -> Option<Container> {
    let id: String = summary.id.as_deref()?.chars().take(12).collect();
    let name = summary.names.as_ref()?.first()?.trim_start_matches('/').to_owned();
    let labels = summary.labels.as_ref();
    let label = |key: &str| labels.and_then(|labels| labels.get(key));
    let (kind, resource_uuid) = host::classify(
        &name,
        label(contract::LABEL_MANAGED).is_some_and(|value| value == "true"),
        label("coolify.managed").is_some(),
        label("coolify.name").map(String::as_str),
    );
    let image = summary.image.as_deref().unwrap_or("").split('@').next().unwrap_or("");
    let mut networks: Vec<String> = summary
        .network_settings
        .as_ref()
        .and_then(|settings| settings.networks.as_ref())
        .map(|networks| networks.keys().map(|name| capped(name, 80)).collect())
        .unwrap_or_default();
    networks.sort();
    let mut ports: Vec<String> = summary
        .ports
        .iter()
        .flatten()
        .map(|port| {
            let proto = port.typ.as_ref().and_then(text).unwrap_or_else(|| "tcp".to_owned());
            match port.public_port {
                Some(public) => format!("{public}->{}/{proto}", port.private_port),
                None => format!("{}/{proto}", port.private_port),
            }
        })
        .collect();
    ports.sort();
    ports.dedup();
    Some(Container {
        id,
        name: capped(&name, 120),
        image: capped(image, 200),
        kind,
        resource_uuid,
        networks,
        ports,
        state: summary.state.as_ref().and_then(text).unwrap_or_else(|| "unknown".to_owned()),
        health: None,
        restarts: 0,
        status: capped(summary.status.as_deref().unwrap_or(""), 80),
        started_at: None,
        cpu_percent: None,
        mem_bytes: None,
        mem_limit: None,
    })
}

/// Restart count, start time and health from an inspect answer; nothing else is read.
pub fn apply_inspect(container: &mut Container, info: &ContainerInspectResponse) {
    container.restarts = info.restart_count.unwrap_or(0);
    if let Some(state) = &info.state {
        container.started_at = state
            .started_at
            .clone()
            .filter(|at| !at.starts_with("0001-"))
            .map(|at| capped(&at, 40));
        container.health =
            state.health.as_ref().and_then(|health| health.status.as_ref()).and_then(text);
    }
}

/// CPU as percent of one core, from the two samples inside one stats answer.
pub fn cpu_percent(stats: &ContainerStatsResponse) -> Option<f64> {
    let now = stats.cpu_stats.as_ref()?;
    let before = stats.precpu_stats.as_ref()?;
    let used = now.cpu_usage.as_ref()?.total_usage? as f64
        - before.cpu_usage.as_ref()?.total_usage? as f64;
    let system = now.system_cpu_usage? as f64 - before.system_cpu_usage? as f64;
    let cpus = f64::from(now.online_cpus.unwrap_or(1).max(1));
    (system > 0.0 && used >= 0.0).then(|| used / system * cpus * 100.0)
}

/// Memory without reclaimable page cache, and the limit.
pub fn memory(stats: &ContainerStatsResponse) -> (Option<u64>, Option<u64>) {
    let Some(memory) = stats.memory_stats.as_ref() else { return (None, None) };
    let cache = memory
        .stats
        .as_ref()
        .and_then(|stats| stats.get("inactive_file").or_else(|| stats.get("cache")))
        .copied()
        .unwrap_or(0);
    (memory.usage.map(|usage| usage.saturating_sub(cache)), memory.limit)
}

struct Detail {
    info: Option<ContainerInspectResponse>,
    stats: Option<ContainerStatsResponse>,
}

async fn detail(docker: &Docker, id: &str, running: bool) -> Detail {
    let info = docker.inspect_container(id, None::<InspectContainerOptions>).await.ok();
    let mut stats = None;
    if running {
        let options = StatsOptionsBuilder::new().stream(false).one_shot(false).build();
        let mut stream = docker.stats(id, Some(options));
        stats = tokio::time::timeout(STATS_TIMEOUT, stream.next())
            .await
            .ok()
            .flatten()
            .and_then(Result::ok);
    }
    Detail { info, stats }
}

/// Every container on the host, sanitized, with restart counts and (for running ones) cpu/memory.
pub async fn collect(docker: &Docker) -> Result<Snapshot, String> {
    let options = ListContainersOptionsBuilder::default().all(true).build();
    let list = docker.list_containers(Some(options)).await.map_err(|error| error.to_string())?;
    let mut containers: Vec<Container> = list.iter().filter_map(from_summary).collect();
    let wanted: Vec<(String, bool)> =
        containers.iter().map(|c| (c.id.clone(), c.state == "running")).collect();
    let details: HashMap<String, Detail> = futures_util::stream::iter(wanted)
        .map(|(id, running)| async move {
            let found = detail(docker, &id, running).await;
            (id, found)
        })
        .buffer_unordered(CONCURRENCY)
        .collect()
        .await;
    for container in &mut containers {
        let Some(found) = details.get(&container.id) else { continue };
        if let Some(info) = &found.info {
            apply_inspect(container, info);
        }
        if let Some(stats) = &found.stats {
            container.cpu_percent = cpu_percent(stats);
            (container.mem_bytes, container.mem_limit) = memory(stats);
        }
    }
    containers.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(Snapshot { containers, facts: None })
}

/// Why this container may not be touched, judged from what Docker says now (name and labels), not
/// from what the request or the snapshot claimed.
pub fn refusal(name: &str, labels: Option<&HashMap<String, String>>) -> Option<&'static str> {
    let label = |key: &str| labels.and_then(|labels| labels.get(key));
    let (kind, _): (Kind, _) = host::classify(
        name.trim_start_matches('/'),
        label(contract::LABEL_MANAGED).is_some_and(|value| value == "true"),
        label("coolify.managed").is_some(),
        label("coolify.name").map(String::as_str),
    );
    host::protected_reason(name, kind)
}

enum Outcome {
    Done(String),
    Failed(String),
    Refused(String),
}

async fn execute(docker: &Docker, row: &host::ActionRow) -> Outcome {
    // Defense in depth: a maintenance action must name the host and a container action a container.
    let maintenance = host::is_maintenance(&row.action);
    if maintenance != (row.container_id == host::MAINTENANCE_TARGET) {
        return Outcome::Refused("the action does not match its target".into());
    }
    if maintenance {
        return match crate::facts::maintenance(&row.action).await {
            Ok(line) => Outcome::Done(line),
            Err(error) => Outcome::Failed(capped(&error, 200)),
        };
    }
    let info =
        match docker.inspect_container(&row.container_id, None::<InspectContainerOptions>).await {
            Ok(info) => info,
            Err(_) => return Outcome::Failed("the container no longer exists".into()),
        };
    let name = info.name.clone().unwrap_or_default();
    let labels = info.config.as_ref().and_then(|config| config.labels.as_ref());
    if let Some(reason) = refusal(&name, labels) {
        return Outcome::Refused(format!("protected: {reason}"));
    }
    let id = info.id.as_deref().unwrap_or(&row.container_id);
    let result = match row.action.as_str() {
        "start" => {
            docker.start_container(id, None::<StartContainerOptions>).await.map(|_| "started")
        }
        "stop" => docker
            .stop_container(id, Some(StopContainerOptionsBuilder::new().t(GRACE_SECONDS).build()))
            .await
            .map(|_| "stopped"),
        "restart" => docker
            .restart_container(
                id,
                Some(RestartContainerOptionsBuilder::new().t(GRACE_SECONDS).build()),
            )
            .await
            .map(|()| "restarted"),
        other => return Outcome::Failed(format!("unknown action {other:?}")),
    };
    match result {
        Ok(done) => Outcome::Done(done.to_owned()),
        Err(error) => Outcome::Failed(capped(&error.to_string(), 200)),
    }
}

async fn run_actions(client: &tokio_postgres::Client, docker: &Docker) -> Result<(), String> {
    let rows =
        host::claim_actions(client, ACTIONS_PER_PASS).await.map_err(|error| error.to_string())?;
    for row in rows {
        let (status, detail) = match execute(docker, &row).await {
            Outcome::Done(text) => ("done", text),
            Outcome::Failed(text) => ("failed", text),
            Outcome::Refused(text) => ("refused", text),
        };
        eprintln!("host action {} {} on {}: {status}", row.id, row.action, row.container_name);
        host::finish_action(client, row.id, status, Some(&detail))
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

async fn session(database_url: &str) -> Result<(), String> {
    let docker = Docker::connect_with_local_defaults().map_err(|error| error.to_string())?;
    let (client, mut notified) = contract::listen(database_url).await?;
    contract::check(&client).await?;
    client
        .batch_execute(&format!("LISTEN {}", host::HOST_CHANNEL))
        .await
        .map_err(|error| error.to_string())?;
    host::fail_stale_actions(&client).await.map_err(|error| error.to_string())?;
    let mut facts: Option<(tokio::time::Instant, host::Facts)> = None;
    loop {
        run_actions(&client, &docker).await?;
        let looked_at = host::wanted(&client).await.map_err(|error| error.to_string())?;
        if looked_at {
            // Host facts are slower and cost process spawns: once a minute, not every 5 seconds.
            if facts.as_ref().is_none_or(|(at, _)| at.elapsed() >= FACTS_EVERY) {
                facts = Some((tokio::time::Instant::now(), crate::facts::collect().await));
            }
            match collect(&docker).await {
                Ok(mut snapshot) => {
                    snapshot.facts = facts.as_ref().map(|(_, found)| found.clone());
                    host::snapshot_put(&client, &snapshot)
                        .await
                        .map_err(|error| error.to_string())?;
                }
                Err(error) => eprintln!("host snapshot failed: {error}"),
            }
        }
        let wait = if looked_at { COLLECT_EVERY } else { IDLE_TICK };
        tokio::select! {
            woken = notified.recv() => {
                if woken.is_none() {
                    return Err("database connection closed".into());
                }
                while notified.try_recv().is_ok() {}
            }
            () = tokio::time::sleep(wait) => {}
        }
    }
}

/// Never returns: a failed session (no Docker, a lost connection) is logged and started again.
pub async fn run(database_url: &str) {
    loop {
        if let Err(error) = session(database_url).await {
            eprintln!("host topology stopped: {error}");
        }
        tokio::time::sleep(RETRY_DELAY).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bollard::models::{
        ContainerSummaryNetworkSettings, EndpointSettings, PortSummary, PortSummaryTypeEnum,
    };

    const SECRET: &str = "s3cr3t-value-xyz";

    fn summary() -> ContainerSummary {
        ContainerSummary {
            id: Some("0123456789abcdef0123".into()),
            names: Some(vec!["/qwerty0123456789abcdefgh-20261221T073657".into()]),
            image: Some("repo/app:1.2@sha256:deadbeef".into()),
            command: Some(format!("run --password {SECRET}")),
            labels: Some(HashMap::from([
                ("coolify.managed".to_owned(), "true".to_owned()),
                ("traefik.http.routers.x.rule".to_owned(), format!("Host(`{SECRET}`)")),
                ("api.key".to_owned(), SECRET.to_owned()),
            ])),
            ports: Some(vec![PortSummary {
                ip: Some("0.0.0.0".into()),
                private_port: 80,
                public_port: Some(8080),
                typ: Some(PortSummaryTypeEnum::TCP),
            }]),
            state: Some(bollard::models::ContainerSummaryStateEnum::RUNNING),
            status: Some("Up 3 days (healthy)".into()),
            network_settings: Some(ContainerSummaryNetworkSettings {
                networks: Some(HashMap::from([
                    ("coolify".to_owned(), EndpointSettings::default()),
                    ("app-net".to_owned(), EndpointSettings::default()),
                ])),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn a_snapshot_never_carries_commands_labels_or_environment() {
        let container = from_summary(&summary()).unwrap();
        let json = serde_json::to_string(&container).unwrap();
        assert!(!json.contains(SECRET), "{json}");
        assert!(!json.contains("password") && !json.contains("traefik"));
        assert_eq!(container.id, "0123456789ab");
        assert_eq!(container.image, "repo/app:1.2", "no digest");
        assert_eq!(container.kind, Kind::CoolifyApp);
        assert_eq!(container.resource_uuid.as_deref(), Some("qwerty0123456789abcdefgh"));
        assert_eq!(container.networks, ["app-net", "coolify"]);
        assert_eq!(container.ports, ["8080->80/tcp"]);
        assert_eq!(container.state, "running");
    }

    #[test]
    fn the_controller_refuses_protected_containers_by_what_docker_says() {
        assert!(refusal("/coolify-proxy", None).is_some());
        assert!(refusal("engine-postgres", None).is_some());
        assert!(refusal("tailscale-sidecar", None).is_some());
        let managed = HashMap::from([(contract::LABEL_MANAGED.to_owned(), "true".to_owned())]);
        assert!(refusal("w-1", Some(&managed)).is_some(), "engine workload");
        assert!(refusal("/qwerty0123456789abcdefgh", None).is_none());
    }

    #[test]
    fn cpu_is_a_share_of_the_system_delta() {
        let stats: ContainerStatsResponse = serde_json::from_value(serde_json::json!({
            "cpu_stats": {"cpu_usage": {"total_usage": 300}, "system_cpu_usage": 2000, "online_cpus": 2},
            "precpu_stats": {"cpu_usage": {"total_usage": 100}, "system_cpu_usage": 1000},
            "memory_stats": {"usage": 1000, "limit": 4000, "stats": {"inactive_file": 400}}
        }))
        .unwrap();
        assert_eq!(cpu_percent(&stats), Some(40.0));
        assert_eq!(memory(&stats), (Some(600), Some(4000)));
    }
}
