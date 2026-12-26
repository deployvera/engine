// SPDX-License-Identifier: FSL-1.1-ALv2
//! The host's containers for the admin UI, and the operator's start/stop/restart requests.
//!
//! The API has no Docker access on purpose, so this is where Docker is read and obeyed. While an
//! admin page is open (`engine.host_topology.wanted_until`) the controller takes a sanitized
//! snapshot about every 5 seconds; with nobody looking it does nothing. Queued actions
//! (`engine.container_actions`) are picked up on `NOTIFY engine_host`, checked against the
//! protected list again (the API already did; this side trusts nothing it was told) and executed.
//! It runs beside the converge loop on the same single thread, over a connection of its own.

use bollard::Docker;
use bollard::models::{ContainerStatsResponse, ContainerSummary};
use bollard::query_parameters::{
    InspectContainerOptions, ListContainersOptionsBuilder, RestartContainerOptionsBuilder,
    StartContainerOptions, StatsOptionsBuilder, StopContainerOptionsBuilder,
};
use contract::host::{self, Container, Kind, Snapshot};
use futures_util::{FutureExt, StreamExt};
use std::collections::HashMap;
use std::time::Duration;

const COLLECT_EVERY: Duration = Duration::from_secs(5);
const FACTS_EVERY: Duration = Duration::from_secs(60);
/// Nobody is looking: only queued actions can wake the loop; this is the safety net.
const IDLE_TICK: Duration = Duration::from_secs(60);
const RETRY_DELAY: Duration = Duration::from_secs(5);
const STATS_TIMEOUT: Duration = Duration::from_secs(5);
const GRACE_SECONDS: i32 = 10;
const DETAIL_CONCURRENCY: usize = 4;
/// Inspect and stats of every running container are slow (about 40 s for 140 containers).
const DETAIL_EVERY: Duration = Duration::from_secs(60);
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
        uses: Vec::new(),
    })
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

/// What inspect and stats say about one container; the slow pass collects it, the 5 s snapshot
/// only merges the last known copy.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Fields {
    pub restarts: i64,
    pub started_at: Option<String>,
    pub health: Option<String>,
    pub cpu_percent: Option<f64>,
    pub mem_bytes: Option<u64>,
    pub mem_limit: Option<u64>,
    pub uses: Vec<String>,
}

/// Which of `targets` (resource uuids) occur inside a VALUE of `env` (`NAME=value` lines). Names and
/// values are never returned or logged; a target shorter than 20 characters is ignored.
pub fn env_refs(env: &[String], targets: &[String]) -> Vec<String> {
    let values: Vec<&str> =
        env.iter().filter_map(|line| line.split_once('=').map(|(_, v)| v)).collect();
    let mut found: Vec<String> = targets
        .iter()
        .filter(|t| t.len() >= 20 && values.iter().any(|v| v.contains(t.as_str())))
        .cloned()
        .collect();
    found.sort();
    found.dedup();
    found
}

/// Restart count, start time, health (inspect) and cpu/memory (stats) of a running container.
async fn fetch_fields(
    docker: Docker,
    id: String,
    own: Option<String>,
    targets: std::sync::Arc<Vec<String>>,
) -> Option<Fields> {
    let info = docker.inspect_container(&id, None::<InspectContainerOptions>).await.ok()?;
    let options = StatsOptionsBuilder::new().stream(false).one_shot(false).build();
    let mut stream = docker.stats(&id, Some(options));
    let stats = tokio::time::timeout(STATS_TIMEOUT, stream.next())
        .await
        .ok()
        .flatten()
        .and_then(Result::ok);
    let state = info.state.as_ref();
    let (mem_bytes, mem_limit) = stats.as_ref().map_or((None, None), memory);
    let env = info.config.as_ref().and_then(|c| c.env.as_deref()).unwrap_or_default();
    let others: Vec<String> =
        targets.iter().filter(|t| Some(*t) != own.as_ref()).cloned().collect();
    Some(Fields {
        uses: env_refs(env, &others),
        restarts: info.restart_count.unwrap_or(0),
        started_at: state
            .and_then(|s| s.started_at.clone())
            .filter(|at| !at.starts_with("0001-"))
            .map(|at| capped(&at, 40)),
        health: state
            .and_then(|s| s.health.as_ref())
            .and_then(|h| h.status.as_ref())
            .and_then(text),
        cpu_percent: stats.as_ref().and_then(cpu_percent),
        mem_bytes,
        mem_limit,
    })
}

type Found = Vec<(String, Fields)>;

/// The slow pass: inspect and stats for the running containers, at most once per `every`, four at
/// a time, as a task of its own, so the 5 s list snapshot never waits for it. The last finished
/// pass is merged into every snapshot by container id.
pub struct DetailPass {
    every: Duration,
    started: Option<tokio::time::Instant>,
    running: Option<tokio::task::JoinHandle<Found>>,
    known: HashMap<String, Fields>,
    known_at: Option<tokio::time::Instant>,
    /// Last known `uses` per resource uuid: a redeployed container has a new id, and its project's
    /// database link must not vanish until the next pass has read it.
    uses_of: HashMap<String, Vec<String>>,
}

impl DetailPass {
    pub fn new(every: Duration) -> Self {
        Self {
            every,
            started: None,
            running: None,
            known: HashMap::new(),
            known_at: None,
            uses_of: HashMap::new(),
        }
    }

    /// Takes over the links of an earlier snapshot, so a restarted controller starts with them.
    pub fn remember(&mut self, containers: &[Container]) {
        let mut seen: HashMap<String, Vec<String>> = HashMap::new();
        for container in containers {
            if let Some(uuid) = &container.resource_uuid {
                seen.entry(uuid.clone()).or_default().extend(container.uses.iter().cloned());
            }
        }
        for uses in seen.values_mut() {
            uses.sort();
            uses.dedup();
        }
        self.uses_of.extend(seen);
    }

    /// Collects a finished pass and starts the next one when it is due. Never waits.
    pub fn poll<F, Fut>(&mut self, running_ids: Vec<String>, fetch: F)
    where
        F: Fn(String) -> Fut + Send + Sync + 'static,
        Fut: std::future::Future<Output = Option<Fields>> + Send + 'static,
    {
        if let Some(handle) = self.running.as_mut() {
            match handle.now_or_never() {
                None => return,
                Some(done) => {
                    self.running = None;
                    // A panicked pass keeps the old values; the next one retries.
                    if let Ok(found) = done {
                        self.known = found.into_iter().collect();
                        self.known_at = Some(tokio::time::Instant::now());
                    }
                }
            }
        }
        if self.started.is_some_and(|at| at.elapsed() < self.every) {
            return;
        }
        self.started = Some(tokio::time::Instant::now());
        self.running = Some(tokio::spawn(async move {
            futures_util::stream::iter(running_ids)
                .map(|id| {
                    let next = fetch(id.clone());
                    async move { next.await.map(|fields| (id, fields)) }
                })
                .buffer_unordered(DETAIL_CONCURRENCY)
                .filter_map(|found| async move { found })
                .collect()
                .await
        }));
    }

    /// Fills restarts, start time, health, cpu and memory from the last finished pass; returns its
    /// age in seconds (`None` before the first pass finished).
    pub fn merge(&mut self, containers: &mut [Container]) -> Option<u64> {
        let mut read = Vec::new();
        for container in containers.iter_mut() {
            let Some(found) = self.known.get(&container.id) else {
                let last = container.resource_uuid.as_ref().and_then(|u| self.uses_of.get(u));
                container.uses = last.cloned().unwrap_or_default();
                continue;
            };
            container.restarts = found.restarts;
            container.started_at.clone_from(&found.started_at);
            container.health.clone_from(&found.health);
            container.uses.clone_from(&found.uses);
            if container.state == "running" {
                container.cpu_percent = found.cpu_percent;
                container.mem_bytes = found.mem_bytes;
                container.mem_limit = found.mem_limit;
            }
            read.push(container.clone());
        }
        self.remember(&read);
        self.known_at.map(|at| at.elapsed().as_secs())
    }
}

/// The host facts, collected in a task of its own (`docker system df` takes many seconds), so the
/// 5 s snapshot never waits. One at a time; the next starts `every` after the last one finished.
/// Lives as long as the controller, across sessions.
pub struct FactsPass {
    every: Duration,
    running: Option<tokio::task::JoinHandle<(tokio::time::Instant, host::Facts)>>,
    finished: Option<tokio::time::Instant>,
    known: Option<host::Facts>,
}

impl FactsPass {
    pub fn new(every: Duration) -> Self {
        Self { every, running: None, finished: None, known: None }
    }

    /// Takes a finished collection, starts the next one when due, and returns the latest facts.
    pub async fn poll<F, Fut>(&mut self, collect: F) -> Option<host::Facts>
    where
        F: FnOnce(Option<host::Facts>) -> Fut,
        Fut: std::future::Future<Output = host::Facts> + Send + 'static,
    {
        if let Some(handle) = self.running.take_if(|handle| handle.is_finished()) {
            // A panicked collection keeps the old facts and is retried after `every`.
            match handle.await {
                Ok((at, found)) => (self.finished, self.known) = (Some(at), Some(found)),
                Err(_) => self.finished = Some(tokio::time::Instant::now()),
            }
        }
        if self.running.is_none() && self.finished.is_none_or(|at| at.elapsed() >= self.every) {
            let next = collect(self.known.clone());
            self.running =
                Some(tokio::spawn(next.map(|found| (tokio::time::Instant::now(), found))));
        }
        self.known.clone()
    }
}

/// Every container on the host, sanitized: one list call, nothing per container.
pub async fn collect_list(docker: &Docker) -> Result<Vec<Container>, String> {
    let options = ListContainersOptionsBuilder::default().all(true).build();
    let list = docker.list_containers(Some(options)).await.map_err(|error| error.to_string())?;
    let mut containers: Vec<Container> = list.iter().filter_map(from_summary).collect();
    containers.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(containers)
}

/// Why this container may not be touched, judged from what Docker says now (name and labels), not
/// from what the request or the snapshot claimed.
pub fn refusal(
    name: &str,
    labels: Option<&HashMap<String, String>>,
    listed: &[String],
) -> Option<&'static str> {
    let label = |key: &str| labels.and_then(|labels| labels.get(key));
    let (kind, uuid): (Kind, _) = host::classify(
        name.trim_start_matches('/'),
        label(contract::LABEL_MANAGED).is_some_and(|value| value == "true"),
        label("coolify.managed").is_some(),
        label("coolify.name").map(String::as_str),
    );
    host::protected_reason(name, kind, uuid.as_deref(), listed)
}

enum Outcome {
    Done(String),
    Failed(String),
    Refused(String),
}

async fn execute(docker: &Docker, row: &host::ActionRow, listed: &[String]) -> Outcome {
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
    if let Some(reason) = refusal(&name, labels, listed) {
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

async fn run_actions(
    client: &tokio_postgres::Client,
    docker: &Docker,
    listed: &[String],
) -> Result<(), String> {
    let rows =
        host::claim_actions(client, ACTIONS_PER_PASS).await.map_err(|error| error.to_string())?;
    for row in rows {
        let (status, detail) = match execute(docker, &row, listed).await {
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

async fn session(
    database_url: &str,
    listed: &[String],
    facts: &mut FactsPass,
) -> Result<(), String> {
    let docker = Docker::connect_with_local_defaults().map_err(|error| error.to_string())?;
    let (client, mut notified) = contract::listen(database_url).await?;
    contract::check(&client).await?;
    client
        .batch_execute(&format!("LISTEN {}", host::HOST_CHANNEL))
        .await
        .map_err(|error| error.to_string())?;
    host::fail_stale_actions(&client).await.map_err(|error| error.to_string())?;
    let mut pass = DetailPass::new(DETAIL_EVERY);
    let (last, _) = host::snapshot_get(&client).await.map_err(|error| error.to_string())?;
    pass.remember(&last.containers);
    // A restarted controller keeps showing the stored facts until it has collected its own.
    facts.known = facts.known.take().or(last.facts);
    loop {
        run_actions(&client, &docker, listed).await?;
        let looked_at = host::wanted(&client).await.map_err(|error| error.to_string())?;
        if looked_at {
            // Host facts are slower and cost process spawns: once a minute, not every 5 seconds.
            let found = facts
                .poll(|previous| async move { crate::facts::collect(previous.as_ref()).await })
                .await;
            match collect_list(&docker).await {
                Ok(mut containers) => {
                    let ids =
                        containers.iter().filter(|c| c.state == "running").map(|c| c.id.clone());
                    let handle = docker.clone();
                    let own: std::sync::Arc<HashMap<String, String>> = std::sync::Arc::new(
                        containers
                            .iter()
                            .filter_map(|c| Some((c.id.clone(), c.resource_uuid.clone()?)))
                            .collect(),
                    );
                    let mut all: Vec<String> = own.values().cloned().collect();
                    all.sort();
                    all.dedup();
                    let targets = std::sync::Arc::new(all);
                    pass.poll(ids.collect(), move |id| {
                        let mine = own.get(&id).cloned();
                        fetch_fields(handle.clone(), id, mine, targets.clone())
                    });
                    let detail_age_secs = pass.merge(&mut containers);
                    let snapshot = Snapshot { containers, facts: found, detail_age_secs };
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
pub async fn run(database_url: &str, listed: &[String]) {
    let mut facts = FactsPass::new(FACTS_EVERY);
    loop {
        if let Err(error) = session(database_url, listed, &mut facts).await {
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
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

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
        assert!(refusal("/coolify-proxy", None, &[]).is_some());
        assert!(refusal("engine-postgres", None, &[]).is_some());
        assert!(refusal("tailscale-sidecar", None, &[]).is_some());
        let managed = HashMap::from([(contract::LABEL_MANAGED.to_owned(), "true".to_owned())]);
        assert!(refusal("w-1", Some(&managed), &[]).is_some(), "engine workload");
        assert!(refusal("/qwerty0123456789abcdefgh", None, &[]).is_none());
        let listed = ["qwerty0123456789abcdefgh".to_owned()];
        assert!(refusal("/qwerty0123456789abcdefgh-20261221T073657", None, &listed).is_some());
        assert!(refusal("/zzzzzzzzzzzzzzzzzzzz9999", None, &listed).is_none());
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

    fn container(id: &str, state: &str) -> Container {
        let mut c = from_summary(&summary()).unwrap();
        c.id = id.to_owned();
        c.state = state.to_owned();
        c
    }

    fn fields(restarts: i64) -> Fields {
        Fields { restarts, cpu_percent: Some(1.5), mem_bytes: Some(10), ..Fields::default() }
    }

    #[tokio::test]
    async fn the_slow_pass_never_blocks_the_snapshot_is_merged_by_id_and_is_rate_limited() {
        let started = Arc::new(AtomicUsize::new(0));
        let fetch = {
            let started = started.clone();
            move |id: String| {
                let started = started.clone();
                async move {
                    started.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(150)).await;
                    (id == "aaaaaaaaaaaa").then(|| fields(7))
                }
            }
        };
        let mut pass = DetailPass::new(Duration::from_millis(400));
        let ids = || vec!["aaaaaaaaaaaa".to_owned(), "bbbbbbbbbbbb".to_owned()];
        let mut list =
            vec![container("aaaaaaaaaaaa", "running"), container("bbbbbbbbbbbb", "running")];

        // The first call returns at once although the pass takes 150 ms; no detail is known yet.
        let before = std::time::Instant::now();
        pass.poll(ids(), fetch.clone());
        assert!(before.elapsed() < Duration::from_millis(50));
        assert_eq!(pass.merge(&mut list), None);
        assert_eq!(list[0].restarts, 0);

        // Polling again while it runs, or right after, starts nothing new.
        pass.poll(ids(), fetch.clone());
        tokio::time::sleep(Duration::from_millis(250)).await;
        pass.poll(ids(), fetch.clone());
        assert_eq!(started.load(Ordering::SeqCst), 2, "one pass of two containers so far");

        // The finished pass is merged by id; the container without detail keeps its list values.
        assert_eq!(pass.merge(&mut list), Some(0));
        assert_eq!((list[0].restarts, list[0].cpu_percent), (7, Some(1.5)));
        assert_eq!((list[1].restarts, list[1].cpu_percent), (0, None));

        // After the interval the next pass starts.
        tokio::time::sleep(Duration::from_millis(300)).await;
        pass.poll(ids(), fetch);
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(started.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn facts_are_collected_beside_the_loop_one_at_a_time_and_survive_a_panic() {
        let host = |name: &str| host::Facts { hostname: name.into(), ..host::Facts::default() };
        let tick = || tokio::time::sleep(Duration::from_millis(20));
        let mut pass = FactsPass::new(Duration::ZERO);
        let slow = |_| async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            host::Facts::default()
        };
        assert_eq!(pass.poll(slow).await, None, "does not wait");
        assert_eq!(pass.poll(|_| async { unreachable!("one at a time") }).await, None);
        tokio::time::sleep(Duration::from_millis(150)).await;
        let first = host("one");
        pass.poll(move |_| async move { first }).await;
        tick().await;
        assert_eq!(pass.poll(|_| async { panic!("boom") }).await, Some(host("one")));
        tick().await;
        let next = host("two");
        assert_eq!(pass.poll(move |_| async move { next }).await, Some(host("one")));
        tick().await;
        assert_eq!(pass.poll(move |_| async { host::Facts::default() }).await, Some(host("two")));
    }

    #[test]
    fn detail_cpu_is_not_applied_to_a_container_that_stopped() {
        let mut pass = DetailPass::new(DETAIL_EVERY);
        pass.known.insert("aaaaaaaaaaaa".into(), fields(3));
        pass.known_at = Some(tokio::time::Instant::now());
        let mut list = vec![container("aaaaaaaaaaaa", "exited")];
        pass.merge(&mut list);
        assert_eq!((list[0].restarts, list[0].cpu_percent), (3, None));
    }

    #[test]
    fn a_link_survives_a_redeploy_and_a_controller_restart_and_goes_when_the_app_drops_it() {
        let app = |id: &str, uses: &[&str]| Container {
            resource_uuid: Some("u1dr0r9t6ix0hslrikzjrpvl".into()),
            uses: uses.iter().map(|u| (*u).to_owned()).collect(),
            ..container(id, "running")
        };
        let using = |uses: &[&str]| Fields {
            uses: uses.iter().map(|u| (*u).to_owned()).collect(),
            ..fields(0)
        };
        let mut pass = DetailPass::new(DETAIL_EVERY);

        // Restarted controller: no pass has finished, the last snapshot still knows the link.
        pass.remember(&[app("aaaaaaaaaaaa", &["db-one"])]);
        let mut list = vec![app("aaaaaaaaaaaa", &[])];
        assert_eq!(pass.merge(&mut list), None);
        assert_eq!(list[0].uses, ["db-one"]);

        // Redeployed: the new container id is unknown until the next pass has read it.
        pass.known.insert("aaaaaaaaaaaa".into(), using(&["db-two"]));
        pass.known_at = Some(tokio::time::Instant::now());
        pass.merge(&mut [app("aaaaaaaaaaaa", &[])]);
        let mut list = vec![app("bbbbbbbbbbbb", &[])];
        pass.merge(&mut list);
        assert_eq!(list[0].uses, ["db-two"]);

        // The pass read the new container and it names no database any more: the link is gone.
        pass.known = HashMap::from([("bbbbbbbbbbbb".to_owned(), using(&[]))]);
        pass.merge(&mut list);
        assert!(list[0].uses.is_empty());
        let mut list = vec![app("cccccccccccc", &[])];
        pass.merge(&mut list);
        assert!(list[0].uses.is_empty(), "a dropped link does not come back");
    }

    #[test]
    fn env_evidence_names_the_resource_but_never_exposes_a_value() {
        const DB: &str = "m41v2sded7ha7ubgmquhovp8";
        let env = vec![
            format!("DATABASE_URL=postgres://u:secret-pass@{DB}:5432/app"),
            "PORT=3000".to_owned(),
            format!("{DB}=unrelated-name-does-not-count"),
        ];
        let found = env_refs(&env, &[DB.to_owned(), "zzzzzzzzzzzzzzzzzzzzzzzz".to_owned()]);
        assert_eq!(found, [DB]);
        assert!(!format!("{found:?}").contains("secret-pass"));
        let none = vec!["PORT=3000".to_owned(), format!("{DB}=x")];
        assert!(env_refs(&none, &[DB.to_owned()]).is_empty(), "a name alone is not evidence");
        assert!(env_refs(&env, &["short".to_owned()]).is_empty());
    }
}
