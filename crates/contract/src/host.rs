// SPDX-License-Identifier: FSL-1.1-ALv2
//! The host's containers as the operator sees them, and the operator's requests to start, stop or
//! restart one (contract 9). The controller (which has Docker) writes the snapshot and executes the
//! requests; the API (which has no Docker) reads the snapshot and queues the requests. The
//! protected list lives here so both sides enforce the same one.
//!
//! A snapshot holds only: names, image reference, short ids, networks, published ports, state,
//! health, restart count, Docker's own status text, cpu and memory. Never environment variables,
//! command lines, mounts or label values.

use serde::{Deserialize, Serialize};
use tokio_postgres::{Client, Error};

/// Channel that fires when an action is queued or the first admin page of a while is opened.
pub const HOST_CHANNEL: &str = "engine_host";
/// A snapshot older than this is shown as stale.
pub const STALE_SECS: f64 = 30.0;
/// Facts are collected every 60 s, so the Sunucu page tolerates two missed rounds.
pub const FACTS_STALE_SECS: f64 = 150.0;
/// At most this many accepted actions per signed-in token name and minute.
pub const RATE_PER_MINUTE: i64 = 10;

// `/proc` readers, used by the controller (snapshot) and the API (live, on the same host).

pub fn parse_uptime(text: &str) -> u64 {
    text.split_whitespace().next().and_then(|s| s.parse::<f64>().ok()).map_or(0, |s| s as u64)
}

pub fn parse_loadavg(text: &str) -> [f64; 3] {
    let mut load = [0.0; 3];
    for (slot, part) in load.iter_mut().zip(text.split_whitespace()) {
        *slot = part.parse().unwrap_or(0.0);
    }
    load
}

/// `(MemTotal, MemAvailable, SwapTotal, SwapFree)` in bytes.
pub fn parse_meminfo(text: &str) -> (u64, u64, u64, u64) {
    let kb = |key: &str| {
        text.lines()
            .find_map(|line| {
                line.strip_prefix(key)?
                    .trim_start_matches(':')
                    .split_whitespace()
                    .next()?
                    .parse::<u64>()
                    .ok()
            })
            .unwrap_or(0)
            * 1024
    };
    (kb("MemTotal"), kb("MemAvailable"), kb("SwapTotal"), kb("SwapFree"))
}

/// Who a container belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Kind {
    Engine,
    CoolifyApp,
    CoolifyCore,
    System,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Kind::Engine => "engine",
            Kind::CoolifyApp => "coolify app",
            Kind::CoolifyCore => "coolify core",
            Kind::System => "system",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Container {
    /// First 12 hex characters of the Docker id.
    pub id: String,
    pub name: String,
    /// `repo:tag`, without a digest.
    pub image: String,
    pub kind: Kind,
    /// Coolify resource uuid taken from the name (or `coolify.name`), when there is one.
    pub resource_uuid: Option<String>,
    pub networks: Vec<String>,
    /// `host_port->container_port/proto`, or `container_port/proto` when unpublished.
    pub ports: Vec<String>,
    pub state: String,
    pub health: Option<String>,
    pub restarts: i64,
    /// Docker's own text ("Up 3 days (healthy)").
    pub status: String,
    pub started_at: Option<String>,
    pub cpu_percent: Option<f64>,
    pub mem_bytes: Option<u64>,
    pub mem_limit: Option<u64>,
    /// Resource uuids of OTHER containers that appear in the values of this container's environment
    /// (found by the slow pass). Only this yes/no relation is kept: never an env name or value.
    #[serde(default)]
    pub uses: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Snapshot {
    #[serde(default)]
    pub containers: Vec<Container>,
    /// The host itself, refreshed about once a minute by the controller.
    #[serde(default)]
    pub facts: Option<Facts>,
    /// Age in seconds of the oldest restart/cpu/memory detail merged into `containers` (the slow
    /// pass runs about once a minute); `None` when no detail is known yet.
    #[serde(default)]
    pub detail_age_secs: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Disk {
    pub mount: String,
    pub size: u64,
    pub used: u64,
}

/// One row of `docker system df`, as Docker prints it ("1.2GB (35%)").
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct DfRow {
    pub kind: String,
    pub count: String,
    pub size: String,
    pub reclaimable: String,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Unit {
    pub name: String,
    /// `active`, `inactive`, `failed`, ... or `unknown` when systemd could not be asked.
    pub state: String,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct Facts {
    /// Unix time at which the controller collected these facts; they age apart from the containers.
    #[serde(default)]
    pub collected_epoch: u64,
    pub hostname: String,
    pub kernel: String,
    pub uptime_secs: u64,
    pub load: [f64; 3],
    pub cpus: u32,
    pub mem_total: u64,
    pub mem_available: u64,
    pub swap_total: u64,
    pub swap_free: u64,
    pub disks: Vec<Disk>,
    pub docker_version: String,
    pub docker_df: Vec<DfRow>,
    pub units: Vec<Unit>,
    /// Age of the newest file in `ENGINE_BACKUP_DIR`, when the controller knows that directory.
    pub backup_age_secs: Option<u64>,
    /// The largest Docker volumes (`docker system df -v`).
    #[serde(default)]
    pub volumes: Vec<VolumeUse>,
    /// Log files of all containers together; `None` when the controller may not read them.
    #[serde(default)]
    pub log_bytes: Option<u64>,
    /// The largest of them: `(container id, 12 characters, bytes)`.
    #[serde(default)]
    pub logs: Vec<(String, u64)>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct VolumeUse {
    pub name: String,
    pub bytes: u64,
    /// The engine workload the volume is labelled with.
    pub workload: Option<String>,
}

/// `container_id` of a maintenance request: it names the host, not a container.
pub const MAINTENANCE_TARGET: &str = "host";
/// `docker builder prune` for cache older than 24 hours, and `docker image prune` (dangling only).
pub const MAINTENANCE: [&str; 2] = ["prune-builder", "prune-images"];
/// What the operator types to confirm a maintenance action.
pub const CONFIRM_WORD: &str = "onayla";

pub fn is_maintenance(action: &str) -> bool {
    MAINTENANCE.contains(&action)
}

/// A Coolify resource uuid: 20 to 32 of `a-z0-9`, at least one letter.
pub fn is_resource_uuid(text: &str) -> bool {
    (20..=32).contains(&text.len())
        && text.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && text.bytes().any(|b| b.is_ascii_lowercase())
}

/// The uuid in a Coolify container name (`<uuid>`, `<uuid>-<timestamp>`, `<service>-<uuid>`).
pub fn resource_uuid(name: &str) -> Option<String> {
    name.split('-').find(|part| is_resource_uuid(part)).map(str::to_owned)
}

/// `name` has no leading slash. `engine_managed` is the presence of the engine's own label,
/// `coolify_managed` of Coolify's `coolify.managed`; `coolify_name` is the value of `coolify.name`.
pub fn classify(
    name: &str,
    engine_managed: bool,
    coolify_managed: bool,
    coolify_name: Option<&str>,
) -> (Kind, Option<String>) {
    let lower = name.to_ascii_lowercase();
    if engine_managed || lower == "engine" || lower.starts_with("engine-") {
        return (Kind::Engine, None);
    }
    if lower == "coolify" || lower.starts_with("coolify-") {
        return (Kind::CoolifyCore, None);
    }
    let uuid = resource_uuid(name).or_else(|| coolify_name.and_then(resource_uuid));
    if uuid.is_some() || coolify_managed {
        return (Kind::CoolifyApp, uuid);
    }
    (Kind::System, None)
}

/// Exact names that can never be stopped or restarted from the admin UI.
pub const PROTECTED_NAMES: [&str; 5] =
    ["coolify", "coolify-db", "coolify-redis", "coolify-realtime", "coolify-proxy"];

/// Why a container cannot be touched from the admin UI, or `None`. The rule is by name first, so a
/// wrong `kind` in a snapshot cannot unprotect anything: `coolify`, `coolify-*` (the five named
/// above and every other core container), `engine`, `engine-*` (the engine's own Postgres
/// included), any name containing `tailscale` or `tailnet`, and every container carrying the
/// engine's own labels (`Kind::Engine`, controlled by the controller). Besides these, every
/// container of a resource the operator listed (`listed`, see [`protected_from_env`]).
pub fn protected_reason(
    name: &str,
    kind: Kind,
    resource_uuid: Option<&str>,
    listed: &[String],
) -> Option<&'static str> {
    let lower = name.trim_start_matches('/').to_ascii_lowercase();
    if PROTECTED_NAMES.contains(&lower.as_str()) || lower.starts_with("coolify-") {
        return Some("Coolify core container: stopping it takes the platform down");
    }
    if lower == "engine" || lower.starts_with("engine-") {
        return Some("part of the engine (database, API, edge): not touched from here");
    }
    if lower.contains("tailscale") || lower.contains("tailnet") {
        return Some("tailnet proxy: stopping it cuts the operator's own access");
    }
    match kind {
        Kind::Engine => Some("engine workload: the controller owns it, use the management API"),
        Kind::CoolifyCore => Some("Coolify core container: stopping it takes the platform down"),
        _ => resource_uuid
            .filter(|uuid| listed.iter().any(|one| one == uuid))
            .map(|_| "part of the platform itself: act on it in Coolify"),
    }
}

/// The environment variable naming the Coolify resources the admin UI must never act on. Both
/// `engine-api` and `engine-controller` read it, so either one alone still refuses.
pub const PROTECTED_RESOURCES_VAR: &str = "ENGINE_PROTECTED_RESOURCES";

/// Comma-separated Coolify resource uuids; empty is none.
pub fn parse_protected(value: &str) -> Result<Vec<String>, String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            is_resource_uuid(entry).then(|| entry.to_owned()).ok_or_else(|| {
                format!("{PROTECTED_RESOURCES_VAR}: {entry:?} is not a Coolify resource uuid")
            })
        })
        .collect()
}

/// [`parse_protected`] of the variable; unset is none. A daemon stops on an error.
pub fn protected_from_env() -> Result<Vec<String>, String> {
    match std::env::var(PROTECTED_RESOURCES_VAR) {
        Ok(value) => parse_protected(&value),
        Err(std::env::VarError::NotPresent) => Ok(Vec::new()),
        Err(_) => Err(format!("{PROTECTED_RESOURCES_VAR} is not valid text")),
    }
}

pub const ACTIONS: [&str; 3] = ["start", "stop", "restart"];

/// Short Docker id as stored: 12 lowercase hex characters.
pub fn is_short_id(text: &str) -> bool {
    text.len() == 12 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The latest snapshot (empty when nothing was collected or the row is unreadable) and its age in
/// seconds (`None` when never collected).
pub async fn snapshot_get(client: &Client) -> Result<(Snapshot, Option<f64>), Error> {
    let row = client
        .query_one(
            "SELECT snapshot, EXTRACT(EPOCH FROM now() - collected_at)::float8
             FROM engine.host_topology",
            &[],
        )
        .await?;
    let value: serde_json::Value = row.get(0);
    Ok((serde_json::from_value(value).unwrap_or_default(), row.get(1)))
}

pub async fn snapshot_put(client: &Client, snapshot: &Snapshot) -> Result<(), Error> {
    let value = serde_json::to_value(snapshot).unwrap_or_default();
    client
        .execute("UPDATE engine.host_topology SET snapshot = $1, collected_at = now()", &[&value])
        .await?;
    Ok(())
}

/// The stored Coolify inventory and its age in seconds; `None` before the first successful fetch.
pub async fn coolify_get(client: &Client) -> Result<Option<(serde_json::Value, f64)>, Error> {
    let row = client
        .query_opt(
            "SELECT data, EXTRACT(EPOCH FROM now() - taken_at)::float8
             FROM engine.coolify_inventory",
            &[],
        )
        .await?;
    Ok(row.map(|row| (row.get(0), row.get(1))))
}

/// `data` must already be allow-listed: it is stored as it is.
pub async fn coolify_put(client: &Client, data: &serde_json::Value) -> Result<(), Error> {
    client
        .execute(
            "INSERT INTO engine.coolify_inventory (data, taken_at) VALUES ($1, now())
             ON CONFLICT (id) DO UPDATE SET data = EXCLUDED.data, taken_at = EXCLUDED.taken_at",
            &[data],
        )
        .await?;
    Ok(())
}

/// An admin page says it is being looked at: the controller collects for the next minute. Writes
/// at most every 30 seconds, and wakes the controller when it did.
pub async fn want(client: &Client) -> Result<(), Error> {
    let changed = client
        .execute(
            "UPDATE engine.host_topology SET wanted_until = now() + make_interval(secs => 60)
             WHERE wanted_until IS NULL OR wanted_until < now() + make_interval(secs => 30)",
            &[],
        )
        .await?;
    if changed > 0 {
        client.execute("SELECT pg_notify($1, '')", &[&HOST_CHANNEL]).await?;
    }
    Ok(())
}

pub async fn wanted(client: &Client) -> Result<bool, Error> {
    let row = client
        .query_one("SELECT COALESCE(wanted_until > now(), false) FROM engine.host_topology", &[])
        .await?;
    Ok(row.get(0))
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ActionRow {
    pub id: i64,
    pub container_id: String,
    pub container_name: String,
    pub action: String,
    pub requested_by: String,
    pub status: String,
    pub detail: Option<String>,
    pub created_at: String,
    pub finished_at: Option<String>,
}

const ACTION_COLUMNS: &str =
    "id, container_id, container_name, action, requested_by, status, detail,
    to_char(created_at AT TIME ZONE 'utc', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'),
    to_char(finished_at AT TIME ZONE 'utc', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"')";

fn action_row(row: &tokio_postgres::Row) -> ActionRow {
    ActionRow {
        id: row.get(0),
        container_id: row.get(1),
        container_name: row.get(2),
        action: row.get(3),
        requested_by: row.get(4),
        status: row.get(5),
        detail: row.get(6),
        created_at: row.get(7),
        finished_at: row.get(8),
    }
}

/// Records a request: `status` is `pending` (the controller will run it) or `refused` (never runs;
/// `detail` says why). Pending rows wake the controller.
pub async fn insert_action(
    client: &Client,
    container_id: &str,
    container_name: &str,
    action: &str,
    requested_by: &str,
    status: &str,
    detail: Option<&str>,
) -> Result<i64, Error> {
    let name: String = container_name.chars().take(200).collect();
    let row = client
        .query_one(
            "INSERT INTO engine.container_actions
                 (container_id, container_name, action, requested_by, status, detail, finished_at)
             VALUES ($1, $2, $3, $4, $5, $6, CASE WHEN $5 = 'refused' THEN now() END)
             RETURNING id",
            &[&container_id, &name, &action, &requested_by, &status, &detail],
        )
        .await?;
    if status == "pending" {
        client.execute("SELECT pg_notify($1, '')", &[&HOST_CHANNEL]).await?;
    }
    Ok(row.get(0))
}

pub async fn recent_actions(client: &Client, limit: i64) -> Result<Vec<ActionRow>, Error> {
    let sql =
        format!("SELECT {ACTION_COLUMNS} FROM engine.container_actions ORDER BY id DESC LIMIT $1");
    Ok(client.query(&sql, &[&limit]).await?.iter().map(action_row).collect())
}

/// Accepted (not refused) requests of one token name in the last minute.
pub async fn accepted_last_minute(client: &Client, requested_by: &str) -> Result<i64, Error> {
    let row = client
        .query_one(
            "SELECT count(*) FROM engine.container_actions
             WHERE requested_by = $1 AND status <> 'refused'
               AND created_at > now() - make_interval(secs => 60)",
            &[&requested_by],
        )
        .await?;
    Ok(row.get(0))
}

/// Takes up to `limit` pending requests, oldest first, and marks them running.
pub async fn claim_actions(client: &Client, limit: i64) -> Result<Vec<ActionRow>, Error> {
    let sql = format!(
        "UPDATE engine.container_actions SET status = 'running'
         WHERE id IN (SELECT id FROM engine.container_actions WHERE status = 'pending'
                      ORDER BY id LIMIT $1 FOR UPDATE SKIP LOCKED)
         RETURNING {ACTION_COLUMNS}"
    );
    let mut rows: Vec<ActionRow> =
        client.query(&sql, &[&limit]).await?.iter().map(action_row).collect();
    rows.sort_by_key(|row| row.id);
    Ok(rows)
}

pub async fn finish_action(
    client: &Client,
    id: i64,
    status: &str,
    detail: Option<&str>,
) -> Result<(), Error> {
    client
        .execute(
            "UPDATE engine.container_actions SET status = $2, detail = $3, finished_at = now()
             WHERE id = $1",
            &[&id, &status, &detail],
        )
        .await?;
    Ok(())
}

/// Requests nobody executed (the controller was down or died mid-way) must not stay open forever.
pub async fn fail_stale_actions(client: &Client) -> Result<u64, Error> {
    client
        .execute(
            "UPDATE engine.container_actions
             SET status = 'failed', detail = 'the controller did not finish it', finished_at = now()
             WHERE status IN ('pending', 'running') AND created_at < now() - make_interval(secs => 300)",
            &[],
        )
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_files_are_parsed() {
        assert_eq!(parse_uptime("12345.67 9999.1\n"), 12345);
        assert_eq!(parse_loadavg("0.52 0.40 0.31 1/234 5678\n"), [0.52, 0.40, 0.31]);
        let mem = "MemTotal:       16000 kB\nMemFree: 1 kB\nMemAvailable:    8000 kB\nSwapTotal: 2000 kB\nSwapFree: 1500 kB\n";
        assert_eq!(parse_meminfo(mem), (16000 * 1024, 8000 * 1024, 2000 * 1024, 1500 * 1024));
        assert_eq!(parse_meminfo(""), (0, 0, 0, 0));
    }

    const UUID: &str = "qwerty0123456789abcdefgh";

    #[test]
    fn resource_uuids_are_found_in_coolify_names() {
        assert_eq!(resource_uuid(UUID).as_deref(), Some(UUID));
        assert_eq!(resource_uuid(&format!("{UUID}-20261221T073657")).as_deref(), Some(UUID));
        assert_eq!(resource_uuid(&format!("postgres-{UUID}")).as_deref(), Some(UUID));
        assert_eq!(resource_uuid("coolify-proxy"), None);
        assert_eq!(resource_uuid("12345678901234567890"), None, "digits only is no uuid");
        assert_eq!(resource_uuid("short"), None);
    }

    #[test]
    fn containers_are_classified_by_owner() {
        assert_eq!(classify("engine-api", false, false, None).0, Kind::Engine);
        assert_eq!(classify("anything", true, false, None).0, Kind::Engine);
        assert_eq!(classify("coolify-proxy", false, true, None).0, Kind::CoolifyCore);
        assert_eq!(classify(UUID, false, true, None), (Kind::CoolifyApp, Some(UUID.to_owned())));
        assert_eq!(classify("web", false, true, Some(UUID)).1.as_deref(), Some(UUID));
        assert_eq!(classify("redis", false, false, None).0, Kind::System);
    }

    #[test]
    fn the_protected_list_is_by_name_and_not_fooled_by_a_wrong_kind() {
        for name in [
            "coolify",
            "coolify-db",
            "coolify-redis",
            "coolify-realtime",
            "coolify-proxy",
            "coolify-sentinel",
            "engine",
            "engine-postgres",
            "engine-api",
            "tailscale",
            "my-tailnet-proxy",
            "/Coolify-DB",
        ] {
            assert!(
                protected_reason(name, Kind::CoolifyApp, None, &[]).is_some(),
                "{name} must be protected"
            );
        }
        assert!(protected_reason("anything", Kind::Engine, None, &[]).is_some());
        assert!(protected_reason(UUID, Kind::CoolifyApp, None, &[]).is_none());
        assert!(protected_reason("redis", Kind::System, None, &[]).is_none());
    }

    #[test]
    fn a_listed_resource_is_protected_and_only_that_one() {
        let listed = parse_protected(&format!(" {UUID} ,")).unwrap();
        assert_eq!(listed, [UUID]);
        let reason = |uuid| protected_reason("web-1", Kind::CoolifyApp, uuid, &listed);
        assert_eq!(reason(Some(UUID)), Some("part of the platform itself: act on it in Coolify"));
        assert_eq!(reason(Some("zzzzzzzzzzzzzzzzzzzz9999")), None);
        assert_eq!(reason(None), None);
        assert!(parse_protected("").unwrap().is_empty());
        for bad in ["short", "AAAAAAAAAAAAAAAAAAAA1111", "a;b", &format!("{UUID} {UUID}")] {
            let error = parse_protected(&format!("{UUID},{bad}")).unwrap_err();
            assert!(error.contains(PROTECTED_RESOURCES_VAR), "{error}");
        }
    }

    #[test]
    fn short_ids_are_twelve_lowercase_hex_characters() {
        assert!(is_short_id("0123456789ab"));
        assert!(
            !is_short_id("0123456789AB")
                && !is_short_id("0123456789a")
                && !is_short_id("x123456789ab")
        );
    }
}
