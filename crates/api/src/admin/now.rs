// SPDX-License-Identifier: FSL-1.1-ALv2
//! `/now.json`: what the top bar of every page shows, the host's load and the builds that are
//! running or waiting (the engine's and Coolify's). Asked again every few seconds by
//! `/static/now.js`; all open tabs share one answer of at most `FRESH` seconds.

use super::coolify::Coolify;
use super::{Admin, failed};
use axum::Json;
use axum::extract::State;
use axum::response::{IntoResponse, Response};
use contract::host::is_resource_uuid;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const FRESH: Duration = Duration::from_secs(4);
const DISKS_FRESH: Duration = Duration::from_secs(60);
/// Older counters would give an average over a time nobody watched.
const CPU_STALE: Duration = Duration::from_secs(30);
const CPU_SAMPLE: Duration = Duration::from_millis(300);
const PROBLEMS_FRESH: Duration = Duration::from_secs(30);
const COOLIFY_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_BUILDS: usize = 30;
const NAME_CHARS: usize = 80;

#[derive(Default)]
struct Cache {
    answer: Option<(Instant, Value)>,
    disks: Option<(Instant, Vec<Value>)>,
    problems: Option<(Instant, usize)>,
    /// The counters of the last look: the figure is what happened since.
    cpu: Option<(Instant, Ticks)>,
}

/// The lock is held while the answer is made: one at a time, the others find it done.
#[derive(Default)]
pub struct Now(tokio::sync::Mutex<Cache>);

pub async fn json(State(admin): State<Admin>) -> Result<Response, Response> {
    let mut cache = admin.now.0.lock().await;
    if let Some((_, answer)) = cache.answer.as_ref().filter(|(at, _)| at.elapsed() < FRESH) {
        return Ok(Json(answer.clone()).into_response());
    }
    if cache.disks.as_ref().is_none_or(|(at, _)| at.elapsed() >= DISKS_FRESH) {
        cache.disks = Some((Instant::now(), disks().await));
    }
    let proc = |file: &str| std::fs::read_to_string(file).unwrap_or_default();
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    let coolify = coolify_builds(&admin.coolify).await;
    let mut builds = engine_builds(&admin).await?;
    let coolify_down = coolify.is_none();
    builds.extend(coolify.unwrap_or_default());
    if cache.problems.is_none_or(|(at, _)| at.elapsed() >= PROBLEMS_FRESH) {
        let disks = cache.disks.as_ref().map_or(&[][..], |(_, disks)| disks);
        let count = super::suan::count(&admin, disks).await?;
        cache.problems = Some((Instant::now(), count));
    }
    let before = match cache.cpu {
        Some((at, ticks)) if at.elapsed() < CPU_STALE => Some(ticks),
        _ => {
            let ticks = Ticks::parse(&proc("/proc/stat"));
            tokio::time::sleep(CPU_SAMPLE).await;
            ticks
        }
    };
    let after = Ticks::parse(&proc("/proc/stat"));
    cache.cpu = after.map(|ticks| (Instant::now(), ticks));
    let busy = before.zip(after).and_then(|(before, after)| after.busy_since(before));
    let answer = json!({
        "problems": cache.problems.map(|(_, count)| count),
        "load": load(&proc("/proc/loadavg"), cpus, busy),
        "memory": memory(&proc("/proc/meminfo")),
        "disks": cache.disks.as_ref().map(|(_, disks)| disks),
        "builds": builds,
        "coolify_down": coolify_down,
    });
    cache.answer = Some((Instant::now(), answer.clone()));
    Ok(Json(answer).into_response())
}

/// The first line of `/proc/stat`, in clock ticks since boot, all cores together.
#[derive(Clone, Copy)]
struct Ticks {
    idle: u64,
    total: u64,
}

impl Ticks {
    fn parse(text: &str) -> Option<Self> {
        // user nice system idle iowait irq softirq steal; the guest times after them are in user.
        let line = text.lines().next()?.strip_prefix("cpu ")?;
        let fields: Vec<u64> =
            line.split_whitespace().take(8).map(str::parse).collect::<Result<_, _>>().ok()?;
        Some(Self { idle: fields.get(3)? + fields.get(4)?, total: fields.iter().sum() })
    }

    /// Percent of all cores that worked between the two looks: never above 100.
    fn busy_since(self, before: Self) -> Option<u64> {
        let total = self.total.checked_sub(before.total).filter(|total| *total > 0)?;
        // iowait may go backwards.
        let idle = self.idle.saturating_sub(before.idle).min(total);
        Some(percent(total - idle, total))
    }
}

fn load(text: &str, cpus: usize, busy: Option<u64>) -> Value {
    let averages: Vec<f64> =
        text.split_whitespace().take(3).map_while(|n| n.parse().ok()).collect();
    let (&[one, five, fifteen], Some(busy)) = (&averages[..], busy) else { return Value::Null };
    json!({ "one": one, "five": five, "fifteen": fifteen, "cpus": cpus, "percent": busy })
}

fn percent(used: u64, total: u64) -> u64 {
    (used * 100).checked_div(total).unwrap_or(0)
}

fn memory(text: &str) -> Value {
    let kb = |name: &str| {
        let line = text.lines().find_map(|line| line.strip_prefix(name))?;
        line.split_whitespace().next()?.parse::<u64>().ok()
    };
    let (Some(total), Some(free)) = (kb("MemTotal:"), kb("MemAvailable:")) else {
        return Value::Null;
    };
    let used = total.saturating_sub(free);
    json!({ "used": used * 1024, "total": total * 1024, "percent": percent(used, total) })
}

/// The root disk and Docker's own, when it has one.
pub(super) async fn disks() -> Vec<Value> {
    let mut df = tokio::process::Command::new("df");
    df.args(["-kP", "/", "/var/lib/docker"]).kill_on_drop(true);
    match tokio::time::timeout(COOLIFY_TIMEOUT, df.output()).await {
        Ok(Ok(out)) => parse_df(&String::from_utf8_lossy(&out.stdout)),
        _ => Vec::new(),
    }
}

fn parse_df(text: &str) -> Vec<Value> {
    let mut seen: Vec<&str> = Vec::new();
    let mut out = Vec::new();
    for line in text.lines().skip(1) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let [_, _, used, free, _, mount] = fields[..] else { continue };
        let (Ok(used), Ok(free)) = (used.parse::<u64>(), free.parse::<u64>()) else { continue };
        if seen.contains(&mount) {
            continue;
        }
        seen.push(mount);
        let total = (used + free) * 1024;
        out.push(json!({ "mount": mount, "used": used * 1024, "total": total, "percent": percent(used, used + free) }));
    }
    out
}

async fn engine_builds(admin: &Admin) -> Result<Vec<Value>, Response> {
    let client = admin.app.pool.get().await.map_err(failed)?;
    let rows = client
        .query(
            "SELECT id, workload_id, status, EXTRACT(EPOCH FROM created_at)::bigint
             FROM engine.releases WHERE status IN ('queued', 'building', 'deploying')
             ORDER BY id LIMIT $1",
            &[&(MAX_BUILDS as i64)],
        )
        .await
        .map_err(failed)?;
    let build = |row: &tokio_postgres::Row| {
        let (release, id): (i64, String) = (row.get(0), row.get(1));
        json!({
            "name": id,
            "waiting": row.get::<_, String>(2) == "queued",
            "since": row.get::<_, i64>(3),
            "href": format!("/workloads/{id}/releases/{release}"),
        })
    };
    Ok(rows.iter().map(build).collect())
}

/// `None`: Coolify did not answer. Coolify switched off is an empty list.
async fn coolify_builds(coolify: &Coolify) -> Option<Vec<Value>> {
    if !coolify.enabled() {
        return Some(Vec::new());
    }
    let asked = coolify.get_json("/deployments");
    let raw = tokio::time::timeout(COOLIFY_TIMEOUT, asked).await.ok()?.ok()?;
    // Laravel sends a list with holes as an object.
    let list: Vec<&Value> = match &raw {
        Value::Array(list) => list.iter().collect(),
        Value::Object(map) => map.values().collect(),
        _ => return None,
    };
    Some(list.into_iter().take(MAX_BUILDS).filter_map(coolify_build).collect())
}

fn coolify_build(raw: &Value) -> Option<Value> {
    let status = raw["status"].as_str()?;
    if !matches!(status, "queued" | "in_progress") {
        return None;
    }
    let name = raw["application_name"].as_str()?;
    let name: String = name.chars().filter(|c| !c.is_control()).take(NAME_CHARS).collect();
    // /project/<uuid>/environment/<uuid>/application/<uuid>/deployment/<uuid>
    let uuid = raw["deployment_url"].as_str().and_then(|url| {
        let mut parts = url.split('/').skip_while(|part| *part != "application").skip(1);
        parts.next().filter(|uuid| is_resource_uuid(uuid))
    });
    Some(json!({
        "name": name,
        "waiting": status == "queued",
        "since": raw["created_at"].as_str(),
        "href": uuid.map(|uuid| format!("/workloads/coolify/{uuid}?tab=deployments")),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_and_memory_are_percentages_and_unknown_is_null() {
        // The load of 13.8 waits for six cores; the bar shows how busy they are.
        let found = load("13.8 0.4 0.3 1/234 5", 6, Some(29));
        assert_eq!(found["percent"], 29);
        assert_eq!(
            (&found["one"], &found["five"], &found["fifteen"]),
            (&json!(13.8), &json!(0.4), &json!(0.3))
        );
        let at = |text: &str| Ticks::parse(text).unwrap();
        let before = at("cpu  100 0 100 700 100 0 0 0 50 0\ncpu0 1 2");
        assert_eq!(at("cpu  170 5 100 710 115 0 0 0 90 0").busy_since(before), Some(75));
        assert_eq!(at("cpu  200 0 100 700 90 0 0 0 0 0").busy_since(before), Some(100));
        assert_eq!(before.busy_since(before), None);
        assert!(Ticks::parse("").is_none() && Ticks::parse("cpu  1 2").is_none());
        assert!(load("", 6, Some(1)).is_null() && memory("MemTotal: 5 kB").is_null());
        let found = memory("MemTotal:  1000 kB\nMemFree: 1 kB\nMemAvailable:  250 kB\n");
        assert_eq!((&found["percent"], &found["total"]), (&json!(75), &json!(1_024_000)));
    }

    #[test]
    fn a_disk_is_listed_once() {
        let text = "Filesystem 1024-blocks Used Available Capacity Mounted on\n\
                    /dev/sda1 1000 600 200 75% /\n/dev/loop0 100 77 23 77% /var/lib/docker\n\
                    /dev/sda1 1000 600 200 75% /\n";
        let found = parse_df(text);
        assert_eq!(found.len(), 2);
        assert_eq!(
            (&found[0]["percent"], &found[1]["mount"]),
            (&json!(75), &json!("/var/lib/docker"))
        );
    }

    #[test]
    fn a_coolify_build_links_to_its_application() {
        let uuid = "flbawvnseg5zj0zlpcwlxphh";
        let raw = |status: &str, url: String| {
            json!({ "application_name": "shop", "status": status,
            "deployment_url": url, "created_at": "2026-12-23T09:00:00.000000Z", "logs": "x" })
        };
        let url = format!("/project/p/environment/e/application/{uuid}/deployment/d");
        let found = coolify_build(&raw("in_progress", url)).unwrap();
        assert_eq!(found["href"], format!("/workloads/coolify/{uuid}?tab=deployments"));
        assert!(found["waiting"] == false && found.get("logs").is_none());
        let odd = coolify_build(&raw("queued", "/application/../../x".into())).unwrap();
        assert!(odd["href"].is_null() && odd["waiting"] == true);
        assert!(coolify_build(&raw("finished", String::new())).is_none());
    }
}
