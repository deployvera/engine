// SPDX-License-Identifier: FSL-1.1-ALv2
//! What the "Şu an" page and the history charts need from this node, at the smallest cost:
//!
//! - Docker's event stream (`die`, `oom`, `kill`): it pushes, so a quiet host costs nothing.
//! - Once a minute one container list call, written to `engine.instances`, and for each running
//!   engine container four small cgroup files (no `docker stats`), folded into 5-minute buckets.
//!   `ENGINE_USAGE_STATS=false` turns the history off; the list and the events stay.

use bollard::Docker;
use bollard::models::{ContainerSummary, EventMessage};
use bollard::query_parameters::{EventsOptionsBuilder, ListContainersOptionsBuilder};
use contract::events::{self, Instance, Sample};
use contract::{LABEL_COMPOSE, LABEL_MANAGED, LABEL_WORKLOAD};
use futures_util::StreamExt;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const EVERY: Duration = Duration::from_secs(60);
const RETRY_DELAY: Duration = Duration::from_secs(10);
const PRUNE_EVERY: Duration = Duration::from_secs(3600);
/// A `die` this long after a `kill` is a stop somebody asked for (the swap, a button, the CLI).
const ASKED_SECONDS: i64 = 120;
/// A `die` this long after an `oom` of the same container is that kill, not a second crash.
const OOM_SECONDS: i64 = 30;

fn now_epoch() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs() as i64)
}

/// Something worth remembering about an engine container.
#[derive(Debug, PartialEq, Eq)]
pub struct Seen {
    pub workload: String,
    pub kind: &'static str,
    pub exit_code: Option<i32>,
}

/// Tells crashes from stops in the event stream.
#[derive(Default)]
pub struct Watch {
    killed: HashMap<String, i64>,
    oomed: HashMap<String, i64>,
}

impl Watch {
    pub fn see(
        &mut self,
        action: &str,
        id: &str,
        attributes: &HashMap<String, String>,
        at: i64,
    ) -> Option<Seen> {
        let is = |label: &str| attributes.get(label).is_some_and(|value| value == "true");
        if !is(LABEL_MANAGED) && !is(LABEL_COMPOSE) {
            return None;
        }
        let workload = attributes.get(LABEL_WORKLOAD)?.clone();
        // The throwaway container of a pre-deploy command is not the application.
        if attributes.get("name").is_some_and(|name| name.ends_with("-pre")) {
            return None;
        }
        self.killed.retain(|_, then| at - *then <= ASKED_SECONDS);
        self.oomed.retain(|_, then| at - *then <= OOM_SECONDS);
        let exit_code = attributes.get("exitCode").and_then(|code| code.parse::<i32>().ok());
        let found = |kind| Some(Seen { workload: workload.clone(), kind, exit_code });
        match action {
            "kill" => {
                self.killed.insert(id.to_owned(), at);
                None
            }
            "oom" => {
                self.oomed.insert(id.to_owned(), at);
                found("oom")
            }
            "die" if self.killed.contains_key(id) || self.oomed.contains_key(id) => None,
            // A one-off service of a Compose project ends with 0 on purpose.
            "die" if is(LABEL_COMPOSE) && exit_code == Some(0) => None,
            "die" => found("crash"),
            _ => None,
        }
    }
}

fn instance(summary: &ContainerSummary) -> Option<Instance> {
    let labels = summary.labels.as_ref()?;
    let is = |label: &str| labels.get(label).is_some_and(|value| value == "true");
    if !is(LABEL_MANAGED) && !is(LABEL_COMPOSE) {
        return None;
    }
    let status = summary.status.as_deref().unwrap_or("");
    let health = [("(unhealthy)", "unhealthy"), ("(healthy)", "healthy"), ("(health:", "starting")]
        .into_iter()
        .find(|(mark, _)| status.contains(mark))
        .map(|(_, word)| word.to_owned());
    Some(Instance {
        id: summary.id.clone()?,
        workload: labels.get(LABEL_WORKLOAD)?.clone(),
        name: summary.names.as_ref()?.first()?.trim_start_matches('/').to_owned(),
        image: summary.image.clone().unwrap_or_default(),
        state: summary
            .state
            .as_ref()
            .and_then(|state| serde_json::to_value(state).ok()?.as_str().map(str::to_owned))
            .unwrap_or_default(),
        health,
        since: 0,
    })
}

/// Where Docker put the container's cgroup (v2): the systemd driver, cgroupfs, or a resource pool.
fn cgroup_dir(root: &Path, id: &str) -> Option<PathBuf> {
    let scope = format!("docker-{id}.scope");
    let direct = [root.join("system.slice").join(&scope), root.join("docker").join(id)];
    if let Some(found) = direct.into_iter().find(|dir| dir.is_dir()) {
        return Some(found);
    }
    let pools = std::fs::read_dir(root.join("deployvera.slice")).ok()?;
    pools.filter_map(Result::ok).map(|pool| pool.path().join(&scope)).find(|dir| dir.is_dir())
}

#[derive(Debug, PartialEq)]
struct Reading {
    cpu_usec: u64,
    mem: u64,
    limit: Option<u64>,
}

fn field(text: &str, name: &str) -> Option<u64> {
    text.lines().find_map(|line| line.strip_prefix(name)?.trim().parse().ok())
}

/// Memory without the page cache the kernel can drop, as `docker stats` counts it.
fn reading(dir: &Path) -> Option<Reading> {
    let read = |file: &str| std::fs::read_to_string(dir.join(file)).ok();
    let used: u64 = read("memory.current")?.trim().parse().ok()?;
    let cache = read("memory.stat").and_then(|text| field(&text, "inactive_file ")).unwrap_or(0);
    Some(Reading {
        cpu_usec: field(&read("cpu.stat")?, "usage_usec ")?,
        mem: used.saturating_sub(cache),
        limit: read("memory.max").and_then(|text| text.trim().parse().ok()),
    })
}

/// `(busy, total)` ticks of the `cpu` line of `/proc/stat`.
fn cpu_ticks(text: &str) -> Option<(u64, u64)> {
    let line = text.lines().find(|line| line.starts_with("cpu "))?;
    // user nice system idle iowait irq softirq steal; guest time is already inside user.
    let ticks: Vec<u64> =
        line.split_whitespace().skip(1).take(8).filter_map(|n| n.parse().ok()).collect();
    let total: u64 = ticks.iter().sum();
    let idle = ticks.get(3)? + ticks.get(4)?;
    Some((total - idle, total))
}

/// What the last round read, to turn counters into percentages.
pub struct Sampler {
    root: PathBuf,
    cpu: HashMap<String, (u64, Instant)>,
    server: Option<(u64, u64)>,
}

impl Sampler {
    pub fn new(root: &Path) -> Self {
        Self { root: root.to_owned(), cpu: HashMap::new(), server: None }
    }

    /// One sample per running workload (its containers summed) plus one for the server.
    pub fn round(&mut self, instances: &[Instance], proc: &Path) -> Vec<Sample> {
        let mut by_workload: HashMap<&str, Sample> = HashMap::new();
        let mut seen = HashMap::new();
        for found in instances.iter().filter(|i| i.state == "running") {
            let Some(read) = cgroup_dir(&self.root, &found.id).and_then(|dir| reading(&dir)) else {
                continue;
            };
            let now = Instant::now();
            let cpu = self.cpu.get(&found.id).and_then(|(before, at)| {
                let wall = now.duration_since(*at).as_micros() as f64;
                let used = read.cpu_usec.checked_sub(*before)? as f64;
                (wall > 0.0).then(|| (used / wall * 100.0) as f32)
            });
            seen.insert(found.id.clone(), (read.cpu_usec, now));
            let sample = by_workload.entry(&found.workload).or_insert_with(|| Sample {
                subject: found.workload.clone(),
                cpu: None,
                mem: 0,
                mem_limit: Some(0),
            });
            if let Some(cpu) = cpu {
                sample.cpu = Some(sample.cpu.unwrap_or(0.0) + cpu);
            }
            sample.mem += read.mem as i64;
            sample.mem_limit =
                sample.mem_limit.zip(read.limit).map(|(sum, limit)| sum + limit as i64);
        }
        self.cpu = seen;
        let mut samples: Vec<Sample> = by_workload.into_values().collect();
        let text = |file: &str| std::fs::read_to_string(proc.join(file)).unwrap_or_default();
        let (total, available, ..) = crate::facts::parse_meminfo(&text("meminfo"));
        let ticks = cpu_ticks(&text("stat"));
        if total > 0 {
            let cpu = ticks.zip(self.server).and_then(|((busy, all), (before, was))| {
                let span = all.checked_sub(was).filter(|span| *span > 0)?;
                Some((busy.saturating_sub(before) as f64 / span as f64 * 100.0) as f32)
            });
            samples.push(Sample {
                subject: events::SERVER.to_owned(),
                cpu,
                mem: total.saturating_sub(available) as i64,
                mem_limit: Some(total as i64),
            });
        }
        self.server = ticks;
        samples
    }
}

async fn round(
    client: &tokio_postgres::Client,
    docker: &Docker,
    sampler: Option<&mut Sampler>,
) -> Result<(), String> {
    let text = |error: &dyn std::fmt::Display| error.to_string();
    let options = ListContainersOptionsBuilder::default().all(true).build();
    let list = docker.list_containers(Some(options)).await.map_err(|e| text(&e))?;
    let instances: Vec<Instance> = list.iter().filter_map(instance).collect();
    events::put_instances(client, &instances).await.map_err(|e| text(&e))?;
    if let Some(sampler) = sampler {
        let samples = sampler.round(&instances, Path::new("/proc"));
        events::add_samples(client, now_epoch(), &samples).await.map_err(|e| text(&e))?;
    }
    let detail = serde_json::json!({ "containers": instances.len() });
    contract::store::heartbeat(client, "sampler", &detail).await.map_err(|e| text(&e))?;
    Ok(())
}

async fn session(
    database_url: &str,
    sampling: bool,
    watch: &mut Watch,
    since: &mut i64,
) -> Result<(), String> {
    let docker = Docker::connect_with_local_defaults().map_err(|error| error.to_string())?;
    let client = contract::connect(database_url).await.map_err(|error| error.to_string())?;
    contract::check(&client).await?;
    let filters =
        HashMap::from([("type", vec!["container"]), ("event", vec!["die", "oom", "kill"])]);
    // `since`: what happened while the connection was down is asked for again.
    let options =
        EventsOptionsBuilder::default().since(&since.to_string()).filters(&filters).build();
    let mut stream = std::pin::pin!(docker.events(Some(options)));
    let mut tick = tokio::time::interval(EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut sampler = sampling.then(|| Sampler::new(Path::new(crate::pool::CGROUP_ROOT)));
    let mut pruned: Option<Instant> = None;
    loop {
        tokio::select! {
            message = stream.next() => {
                let message: EventMessage = match message {
                    Some(Ok(message)) => message,
                    Some(Err(error)) => return Err(error.to_string()),
                    None => return Err("the Docker event stream ended".into()),
                };
                let at = message.time.unwrap_or_else(now_epoch);
                *since = (*since).max(at + 1);
                let Some(actor) = message.actor else { continue };
                let (Some(action), Some(id)) = (message.action, actor.id) else { continue };
                let attributes = actor.attributes.unwrap_or_default();
                if let Some(seen) = watch.see(&action, &id, &attributes, at) {
                    events::record(&client, &seen.workload, seen.kind, at, seen.exit_code)
                        .await
                        .map_err(|error| error.to_string())?;
                }
            }
            _ = tick.tick() => {
                // A failed round is tried again a minute later; the event stream stays open.
                if let Err(error) = round(&client, &docker, sampler.as_mut()).await {
                    eprintln!("container sample failed: {error}");
                }
                if pruned.is_none_or(|at| at.elapsed() >= PRUNE_EVERY) {
                    pruned = Some(Instant::now());
                    if let Err(error) = events::prune(&client).await {
                        eprintln!("cannot prune the history: {error}");
                    }
                }
            }
        }
    }
}

/// Never returns: a failed session is logged and started again.
pub async fn run(database_url: &str) {
    let sampling = std::env::var("ENGINE_USAGE_STATS").map_or(true, |value| value != "false");
    let mut watch = Watch::default();
    let mut since = now_epoch();
    loop {
        if let Err(error) = session(database_url, sampling, &mut watch, &mut since).await {
            eprintln!("container watch stopped: {error}");
        }
        tokio::time::sleep(RETRY_DELAY).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn labels(extra: &[(&str, &str)]) -> HashMap<String, String> {
        [(LABEL_MANAGED, "true"), (LABEL_WORKLOAD, "shop")]
            .iter()
            .chain(extra)
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect()
    }

    #[test]
    fn a_stop_is_not_a_crash_and_a_memory_kill_counts_once() {
        let mut watch = Watch::default();
        let one = labels(&[("exitCode", "1")]);
        let crash = watch.see("die", "a", &one, 100).unwrap();
        assert_eq!(
            (crash.kind, crash.exit_code, crash.workload.as_str()),
            ("crash", Some(1), "shop")
        );
        assert!(watch.see("kill", "b", &one, 100).is_none());
        assert!(watch.see("die", "b", &one, 105).is_none(), "asked for");
        assert!(watch.see("die", "b", &one, 100 + ASKED_SECONDS + 1).is_some());
        assert_eq!(watch.see("oom", "c", &one, 200).unwrap().kind, "oom");
        assert!(watch.see("die", "c", &one, 201).is_none(), "the same kill");
        assert!(watch.see("die", "x", &labels(&[("name", "engine-shop-r2-pre")]), 1).is_none());
        let other = HashMap::from([("name".to_owned(), "coolify".to_owned())]);
        assert!(watch.see("die", "y", &other, 1).is_none());
    }

    #[test]
    fn cgroup_files_become_percent_and_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let group = dir.path().join("system.slice/docker-abc.scope");
        std::fs::create_dir_all(&group).unwrap();
        let put = |file: &str, text: &str| std::fs::write(group.join(file), text).unwrap();
        put("cpu.stat", "usage_usec 1000\nuser_usec 1\n");
        put("memory.current", "5000\n");
        put("memory.stat", "anon 1\ninactive_file 1000\n");
        put("memory.max", "max\n");
        assert_eq!(cgroup_dir(dir.path(), "abc").unwrap(), group);
        assert_eq!(reading(&group).unwrap(), Reading { cpu_usec: 1000, mem: 4000, limit: None });
        std::fs::write(dir.path().join("meminfo"), "MemTotal: 100 kB\nMemAvailable: 40 kB\n")
            .unwrap();
        std::fs::write(dir.path().join("stat"), "cpu 10 0 10 70 10 0 0 0 0 0\n").unwrap();
        let running = Instance {
            id: "abc".into(),
            workload: "shop".into(),
            state: "running".into(),
            ..Instance::default()
        };
        let mut sampler = Sampler::new(dir.path());
        let first = sampler.round(std::slice::from_ref(&running), dir.path());
        assert!(first.iter().all(|s| s.cpu.is_none()), "nothing to compare with yet");
        std::fs::write(dir.path().join("stat"), "cpu 40 0 30 110 20 0 0 0 0 0\n").unwrap();
        let second = sampler.round(&[running], dir.path());
        let shop = second.iter().find(|s| s.subject == "shop").unwrap();
        assert_eq!((shop.mem, shop.mem_limit, shop.cpu), (4000, None, Some(0.0)));
        let server = second.iter().find(|s| s.subject.is_empty()).unwrap();
        assert_eq!((server.cpu, server.mem), (Some(50.0), 60 * 1024));
    }
}
