// SPDX-License-Identifier: FSL-1.1-ALv2
//! A read-only view of Coolify's REST API v1, fetched on demand for the "Coolify" and "Doğrulama"
//! pages. The answer lives in memory and is fresh for 60 seconds; the last successful one is also
//! stored in the engine database (`engine.coolify_inventory`), so a restart while Coolify is slow
//! or down still has it. A stored copy is never fresh and is marked `Data::restored`.
//!
//! **Secrets never get in.** Every Coolify object goes through an allow-list of fields per resource
//! type (`pick`); a field that is not listed is never copied, so a secret that Coolify one day adds
//! to a response (environment values, private keys, passwords, connection URLs, webhook secrets)
//! cannot reach a page. Only strings, numbers and booleans are kept, capped and stripped of control
//! characters, and `fqdn` / `git_repository` lose any `user:password@` part. The token should have
//! Coolify's `read` permission only (not `read:sensitive`).
//!
//! Endpoints used (all `GET`, Bearer token): `/servers`, `/projects`, `/projects/{uuid}`,
//! `/applications`, `/databases`, `/services`, `/databases/{uuid}/backups`, `/deployments`.

use contract::host as db;
use deadpool_postgres::Pool;
use futures_util::StreamExt;
use serde_json::Value;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// How often the daemon refreshes on its own, so the stored copy stays recent without visitors.
pub const SYNC_EVERY: Duration = Duration::from_secs(300);
/// A page never waits longer than this for the stored copy to be read or written.
const DB_TIMEOUT: Duration = Duration::from_secs(2);

const FRESH: Duration = Duration::from_secs(60);
/// A forced refresh is served from the cache when the cache is this young.
const MIN_REFRESH: Duration = Duration::from_secs(5);
/// After a failure the next page does not try again for this long (it would only wait 3 s again).
const RETRY_AFTER: Duration = Duration::from_secs(10);
pub(super) const MAX_ITEMS: usize = 500;
const NOT_CONFIGURED: &str = "Coolify tanımlı değil";
/// Project environments and backup executions change slowly and cost one request each.
const DETAIL_FRESH: Duration = Duration::from_secs(600);
pub(super) const DETAIL_CONCURRENCY: usize = 4;

pub type Item = BTreeMap<&'static str, String>;

type Allowed = [(&'static str, &'static [&'static str])];

pub const SERVER: &Allowed = &[
    ("uuid", &["uuid"]),
    ("name", &["name"]),
    ("ip", &["ip"]),
    ("description", &["description"]),
    ("reachable", &["is_reachable"]),
    ("usable", &["is_usable"]),
];
pub const PROJECT: &Allowed =
    &[("uuid", &["uuid"]), ("name", &["name"]), ("description", &["description"])];
pub const ENVIRONMENT: &Allowed = &[("id", &["id"]), ("name", &["name"])];
pub const APPLICATION: &Allowed = &[
    ("uuid", &["uuid"]),
    ("name", &["name"]),
    ("fqdn", &["fqdn"]),
    ("git_repository", &["git_repository"]),
    ("git_branch", &["git_branch"]),
    ("build_pack", &["build_pack"]),
    ("status", &["status"]),
    ("limits_memory", &["limits_memory"]),
    ("limits_cpus", &["limits_cpus"]),
    ("environment_id", &["environment_id"]),
    // What the manual import maps (import.rs); layout fields become Source::Git base_directory and dockerfile.
    ("ports_exposes", &["ports_exposes"]),
    ("base_directory", &["base_directory"]),
    ("dockerfile_location", &["dockerfile_location"]),
    ("publish_directory", &["publish_directory"]),
];
/// The one field the import reads of an environment variable: its name, never its value.
pub const ENV_NAME: &Allowed = &[("key", &["key"])];
/// A variable's name and flags for the resource page; again never its value.
pub const ENV_FLAGS: &Allowed = &[
    ("key", &["key"]),
    ("build", &["is_buildtime"]),
    ("runtime", &["is_runtime"]),
    ("preview", &["is_preview"]),
];
/// One entry of an application's deployment history; never its `logs` (the copy stores those
/// scrubbed, `scrub.rs`).
pub const HISTORY: &Allowed = &[
    ("id", &["deployment_uuid"]),
    ("status", &["status"]),
    ("commit", &["commit"]),
    ("created_at", &["created_at"]),
    ("finished_at", &["finished_at"]),
    ("is_webhook", &["is_webhook"]),
    ("is_api", &["is_api"]),
    ("is_mcp", &["is_mcp"]),
    ("rollback", &["rollback"]),
    ("force_rebuild", &["force_rebuild"]),
    ("restart_only", &["restart_only"]),
    ("pull_request_id", &["pull_request_id"]),
];
pub const COMMIT_MESSAGE: &Allowed = &[("message", &["commit_message"])];
pub const DATABASE: &Allowed = &[
    ("uuid", &["uuid"]),
    ("name", &["name"]),
    ("type", &["type", "database_type"]),
    ("status", &["status"]),
    ("is_public", &["is_public"]),
    ("public_port", &["public_port"]),
    ("image", &["image"]),
    ("environment_id", &["environment_id"]),
];
pub const SERVICE: &Allowed = &[
    ("uuid", &["uuid"]),
    ("name", &["name"]),
    ("status", &["status"]),
    ("description", &["description"]),
    ("environment_id", &["environment_id"]),
];
pub const BACKUP: &Allowed = &[
    ("uuid", &["uuid"]),
    ("enabled", &["enabled"]),
    ("frequency", &["frequency"]),
    ("retention", &["database_backup_retention_amount_locally"]),
];
pub const EXECUTION: &Allowed = &[
    ("uuid", &["uuid"]),
    ("status", &["status"]),
    ("size", &["size"]),
    ("created_at", &["created_at"]),
    ("finished_at", &["finished_at"]),
];
pub const DEPLOYMENT: &Allowed = &[
    ("id", &["deployment_uuid", "id"]),
    ("application", &["application_name"]),
    ("status", &["status"]),
    ("commit", &["commit"]),
    ("created_at", &["created_at"]),
];

/// `user:password@` in front of a host, dropped from every part of a comma separated list.
fn without_userinfo(text: &str) -> String {
    text.split(',')
        .map(|part| match part.split_once("://") {
            Some((scheme, rest)) => {
                let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
                let (authority, tail) = rest.split_at(end);
                format!(
                    "{scheme}://{}{tail}",
                    authority.rsplit_once('@').map_or(authority, |(_, host)| host)
                )
            }
            None => part.to_owned(),
        })
        .collect::<Vec<_>>()
        .join(",")
}

fn scalar(value: &Value) -> Option<String> {
    let text = match value {
        Value::String(text) => text.clone(),
        Value::Number(number) => number.to_string(),
        Value::Bool(flag) => flag.to_string(),
        _ => return None,
    };
    Some(without_userinfo(&text.chars().filter(|c| !c.is_control()).take(200).collect::<String>()))
}

/// Only the allow-listed fields of one object, as plain text.
pub fn pick(raw: &Value, allowed: &Allowed) -> Item {
    let mut item = Item::new();
    for (out, sources) in allowed {
        if let Some(text) = sources.iter().find_map(|key| raw.get(key).and_then(scalar)) {
            item.insert(out, text);
        }
    }
    item
}

fn list(raw: &Value, allowed: &Allowed) -> Vec<Item> {
    raw.as_array()
        .map(|all| all.iter().take(MAX_ITEMS).map(|one| pick(one, allowed)).collect())
        .unwrap_or_default()
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Project {
    pub item: Item,
    pub environments: Vec<Item>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Backup {
    pub database: String,
    pub item: Item,
    pub executions: Vec<Item>,
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct Data {
    pub servers: Vec<Item>,
    pub projects: Vec<Project>,
    pub applications: Vec<Item>,
    pub databases: Vec<Item>,
    pub services: Vec<Item>,
    pub backups: Vec<Backup>,
    pub deployments: Vec<Item>,
    /// When Coolify said this.
    #[serde(skip)]
    pub taken: Option<SystemTime>,
    /// Read back from the database: good to show, never to decide anything with.
    #[serde(skip)]
    pub restored: bool,
}

impl Data {
    /// " (5 dk önce)" for the page notes.
    pub fn age(&self) -> String {
        let Some(secs) = self.taken.and_then(|at| at.elapsed().ok()).map(|age| age.as_secs())
        else {
            return String::new();
        };
        match secs {
            0..120 => format!(" ({secs} sn önce)"),
            120..7200 => format!(" ({} dk önce)", secs / 60),
            _ => format!(" ({} saat önce)", secs / 3600),
        }
    }

    /// The stored copy, through the same allow-list as a live answer.
    fn from_stored(raw: &Value) -> Self {
        let rows = |raw: &Value, key: &str, allowed: &Allowed| -> Vec<Item> {
            raw[key].as_array().into_iter().flatten().map(|one| kept(one, allowed)).collect()
        };
        let all = |key: &str| raw[key].as_array().into_iter().flatten();
        Self {
            servers: rows(raw, "servers", SERVER),
            projects: all("projects")
                .map(|p| Project {
                    item: kept(&p["item"], PROJECT),
                    environments: rows(p, "environments", ENVIRONMENT),
                })
                .collect(),
            applications: rows(raw, "applications", APPLICATION),
            databases: rows(raw, "databases", DATABASE),
            services: rows(raw, "services", SERVICE),
            backups: all("backups")
                .map(|b| Backup {
                    database: scalar(&b["database"]).unwrap_or_default(),
                    item: kept(&b["item"], BACKUP),
                    executions: rows(b, "executions", EXECUTION),
                })
                .collect(),
            deployments: rows(raw, "deployments", DEPLOYMENT),
            taken: None,
            restored: true,
        }
    }
}

/// Like `pick`, for an object already stored under the output names.
pub(super) fn kept(raw: &Value, allowed: &Allowed) -> Item {
    allowed
        .iter()
        .filter_map(|(out, _)| raw.get(out).and_then(scalar).map(|text| (*out, text)))
        .collect()
}

pub(super) fn db_message(error: tokio_postgres::Error) -> String {
    error.as_db_error().map_or_else(|| error.to_string(), |db| db.message().to_owned())
}

#[derive(Clone)]
pub struct Config {
    base: String,
    token: String,
}

impl Config {
    /// `http://` only (the engine's HTTP client has no TLS; Coolify is reached on the host's private
    /// address), no credentials in the URL, token at least 16 characters.
    pub fn new(url: &str, token: &str) -> Result<Self, String> {
        let url = url.trim().trim_end_matches('/');
        let rest = url
            .strip_prefix("http://")
            .ok_or("COOLIFY_API_URL must start with http:// (a private address)")?;
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        if authority.is_empty() || authority.contains('@') || url.chars().any(char::is_whitespace) {
            return Err("COOLIFY_API_URL is not a valid http:// URL".to_owned());
        }
        let token = token.trim();
        if token.len() < 16 || token.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err("COOLIFY_READ_TOKEN must be at least 16 characters".to_owned());
        }
        Ok(Self { base: url.to_owned(), token: token.to_owned() })
    }
}

pub enum Fetched {
    /// `COOLIFY_API_URL` / `COOLIFY_READ_TOKEN` are not set, and there is no stored copy.
    Disabled,
    Ok(Arc<Data>),
    /// The request failed or timed out; an older answer is passed on when there is one.
    Failed(String, Option<Arc<Data>>),
    /// An older answer, shown at once; a background fetch is bringing a newer one.
    Refreshing(Arc<Data>),
    /// Nothing cached yet; the first fetch is running in the background.
    Loading,
}

/// A backup schedule with its executions.
pub(super) type Schedule = (Item, Vec<Item>);

/// The instant is `None` for what came from the stored copy: shown, but asked again.
#[derive(Default)]
struct Details {
    projects: std::collections::HashMap<String, (Option<Instant>, Vec<Item>)>,
    backups: std::collections::HashMap<String, (Option<Instant>, Vec<Schedule>)>,
}

fn stale_detail(at: &Option<Instant>) -> bool {
    at.is_none_or(|at| at.elapsed() >= DETAIL_FRESH)
}

#[derive(Default)]
struct Cache {
    /// The instant is `None` for the stored copy: it is never fresh.
    data: Option<(Option<Instant>, Arc<Data>)>,
    failed: Option<(Instant, String)>,
}

pub struct Coolify {
    config: Option<Config>,
    http: reqwest::Client,
    timeout: Duration,
    cache: Mutex<Cache>,
    details: Mutex<Details>,
    flight: tokio::sync::Mutex<()>,
    refreshing: std::sync::atomic::AtomicBool,
    store: Option<Pool>,
    /// Set once the stored copy was read (also when there was none); a failed read is retried.
    restored: tokio::sync::OnceCell<()>,
}

impl Coolify {
    pub fn new(config: Option<Config>, timeout: Duration) -> Self {
        let http = reqwest::Client::builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        Self {
            config,
            http,
            timeout,
            cache: Mutex::new(Cache::default()),
            details: Mutex::new(Details::default()),
            flight: tokio::sync::Mutex::new(()),
            refreshing: std::sync::atomic::AtomicBool::new(false),
            store: None,
            restored: tokio::sync::OnceCell::new(),
        }
    }

    pub fn enabled(&self) -> bool {
        self.config.is_some()
    }

    /// Keeps the last successful answer in the engine database.
    pub fn with_store(mut self, pool: Pool) -> Self {
        self.store = Some(pool);
        self
    }

    /// Fills a cold cache from the database. A database failure is logged, nothing else.
    async fn restore(&self) {
        let Some(pool) = &self.store else { return };
        if self.cache().data.is_some() {
            return;
        }
        let read = || async {
            let found = tokio::time::timeout(DB_TIMEOUT, async {
                let client = pool.get().await.map_err(|error| error.to_string())?;
                db::coolify_get(&client).await.map_err(db_message)
            })
            .await
            .unwrap_or_else(|_| Err("timed out".to_owned()))?;
            if let Some((raw, age)) = found {
                let mut data = Data::from_stored(&raw);
                data.taken = Duration::try_from_secs_f64(age.max(0.0))
                    .ok()
                    .and_then(|age| SystemTime::now().checked_sub(age));
                self.seed_details(&data);
                let mut cache = self.cache();
                if cache.data.is_none() {
                    cache.data = Some((None, Arc::new(data)));
                }
            }
            Ok::<(), String>(())
        };
        if let Err(error) = self.restored.get_or_try_init(read).await {
            eprintln!("admin UI: reading the stored Coolify copy failed: {error}");
        }
    }

    /// The first fetch after a start has time for a part of the details only. Without the stored
    /// ones it would replace a complete copy with projects that have no environments.
    fn seed_details(&self, data: &Data) {
        let mut details = self.details();
        for project in data.projects.iter().filter(|p| !p.environments.is_empty()) {
            if let Some(uuid) = project.item.get("uuid") {
                let known = (None, project.environments.clone());
                details.projects.entry(uuid.clone()).or_insert(known);
            }
        }
        let mut backups: BTreeMap<&String, Vec<Schedule>> = BTreeMap::new();
        for b in &data.backups {
            let schedule = (b.item.clone(), b.executions.clone());
            backups.entry(&b.database).or_default().push(schedule);
        }
        for (uuid, schedules) in backups {
            details.backups.entry(uuid.clone()).or_insert((None, schedules));
        }
    }

    async fn save(&self, data: &Data) {
        let Some(pool) = &self.store else { return };
        // A Coolify that was emptied, or a token of another team, must not wipe the copy.
        if data.projects.is_empty() && data.applications.is_empty() && data.databases.is_empty() {
            return;
        }
        let written = tokio::time::timeout(DB_TIMEOUT, async {
            let value = serde_json::to_value(data).map_err(|error| error.to_string())?;
            let client = pool.get().await.map_err(|error| error.to_string())?;
            db::coolify_put(&client, &value).await.map_err(db_message)
        })
        .await
        .unwrap_or_else(|_| Err("timed out".to_owned()));
        if let Err(error) = written {
            eprintln!("admin UI: storing the Coolify copy failed: {error}");
        }
    }

    fn details(&self) -> std::sync::MutexGuard<'_, Details> {
        self.details.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    async fn json(&self, config: &Config, path: &str) -> Result<Value, String> {
        let response = self
            .http
            .get(format!("{}{path}", config.base))
            .bearer_auth(&config.token)
            .header("Accept", "application/json")
            .send()
            .await
            .map_err(|error| error.without_url().to_string())?;
        if !response.status().is_success() {
            return Err(format!(
                "Coolify {} yanıtı verdi ({})",
                response.status(),
                path.split('/').nth(1).unwrap_or("")
            ));
        }
        response.json().await.map_err(|_| "Coolify JSON olmayan bir yanıt gönderdi".to_owned())
    }

    /// One more `GET` for the manual import (an application's variable names). Same token,
    /// timeout and redirect rules as every other call; the caller allow-lists what it keeps.
    pub async fn get_json(&self, path: &str) -> Result<Value, String> {
        let Some(config) = &self.config else {
            return Err(NOT_CONFIGURED.to_owned());
        };
        self.json(config, path).await
    }

    pub(super) async fn fetch_environments(&self, uuid: &str) -> Result<(), String> {
        let raw = self.get_json(&format!("/projects/{uuid}")).await?;
        let envs = raw.get("environments").map(|e| list(e, ENVIRONMENT)).unwrap_or_default();
        self.details().projects.insert(uuid.to_owned(), (Some(Instant::now()), envs));
        Ok(())
    }

    pub(super) async fn fetch_backups(&self, uuid: &str) -> Result<(), String> {
        let raw = self.get_json(&format!("/databases/{uuid}/backups")).await?;
        let schedules = raw
            .as_array()
            .into_iter()
            .flatten()
            .take(20)
            .map(|s| {
                let runs = s.get("executions").map(|e| list(e, EXECUTION)).unwrap_or_default();
                (pick(s, BACKUP), runs)
            })
            .collect();
        self.details().backups.insert(uuid.to_owned(), (Some(Instant::now()), schedules));
        Ok(())
    }

    /// For the copy: the lists as they are now, or why there are none.
    pub(super) async fn live(&self, min_age: Duration) -> Result<Arc<Data>, String> {
        let config = self.config.as_ref().ok_or(NOT_CONFIGURED)?;
        match self.load(config, min_age).await {
            Fetched::Ok(data) => Ok(data),
            Fetched::Failed(error, _) => Err(error),
            _ => Err(NOT_CONFIGURED.to_owned()),
        }
    }

    /// For the copy: whether the environments of a project have to be asked for again.
    pub(super) fn environments_stale(&self, uuid: &str) -> bool {
        self.details().projects.get(uuid).is_none_or(|(at, _)| stale_detail(at))
    }

    pub(super) fn environments(&self, uuid: &str) -> Vec<Item> {
        self.details().projects.get(uuid).map(|(_, e)| e.clone()).unwrap_or_default()
    }

    pub(super) fn schedules_stale(&self, uuid: &str) -> bool {
        self.details().backups.get(uuid).is_none_or(|(at, _)| stale_detail(at))
    }

    pub(super) fn schedules(&self, uuid: &str) -> Vec<Schedule> {
        self.details().backups.get(uuid).map(|(_, s)| s.clone()).unwrap_or_default()
    }

    async fn fetch_all(&self, config: &Config) -> Result<Data, String> {
        let (servers, projects, apps, dbs, services) = tokio::try_join!(
            self.json(config, "/servers"),
            self.json(config, "/projects"),
            self.json(config, "/applications"),
            self.json(config, "/databases"),
            self.json(config, "/services"),
        )?;
        let mut data = Data {
            servers: list(&servers, SERVER),
            applications: list(&apps, APPLICATION),
            databases: list(&dbs, DATABASE),
            services: list(&services, SERVICE),
            ..Data::default()
        };
        // The rest is a bonus: a failure or a timeout leaves it empty instead of failing the page.
        // Details are slow (a project takes ~0.5 s, prod has ~120), so they come 4 at a time, are
        // cached for 10 minutes apart from the lists, and keep filling the cache across page loads.
        let project_items = list(&projects, PROJECT);
        let project_ids: Vec<String> =
            project_items.iter().filter_map(|p| p.get("uuid").cloned()).collect();
        let db_ids: Vec<String> =
            data.databases.iter().filter_map(|d| d.get("uuid").cloned()).collect();
        let todo_projects: Vec<String> =
            project_ids.iter().filter(|id| self.environments_stale(id)).cloned().collect();
        let todo_dbs: Vec<String> =
            db_ids.iter().filter(|id| self.schedules_stale(id)).cloned().collect();
        let fill = async {
            futures_util::stream::iter(todo_projects)
                .for_each_concurrent(DETAIL_CONCURRENCY, |uuid| async move {
                    let _ = self.fetch_environments(&uuid).await;
                })
                .await;
            futures_util::stream::iter(todo_dbs)
                .for_each_concurrent(DETAIL_CONCURRENCY, |uuid| async move {
                    let _ = self.fetch_backups(&uuid).await;
                })
                .await;
        };
        // A share of the whole budget: with all of it, a cold cache outlived `load`'s timeout and the
        // lists above, already here, were thrown away with the details.
        let _ = tokio::time::timeout(self.timeout / 4, fill).await;
        {
            let details = self.details();
            for item in project_items {
                let environments = item
                    .get("uuid")
                    .and_then(|id| details.projects.get(id))
                    .map(|(_, e)| e.clone())
                    .unwrap_or_default();
                data.projects.push(Project { item, environments });
            }
            // /databases already embeds `backup_configs` (no executions): the fallback when the
            // /backups call has not answered yet.
            for (db, raw) in data.databases.iter().zip(dbs.as_array().into_iter().flatten()) {
                let Some(uuid) = db.get("uuid") else { continue };
                let schedules = match details.backups.get(uuid) {
                    Some((_, found)) => found.clone(),
                    None => raw
                        .get("backup_configs")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .take(20)
                        .map(|s| (pick(s, BACKUP), Vec::new()))
                        .collect(),
                };
                for (item, executions) in schedules {
                    data.backups.push(Backup { database: uuid.clone(), item, executions });
                }
            }
        }
        if let Ok(raw) = self.json(config, "/deployments").await {
            data.deployments = list(&raw, DEPLOYMENT);
        }
        Ok(data)
    }

    /// The Coolify data. Fresh enough (under 60 s; a forced refresh is honoured at most every 5 s):
    /// straight from the cache. Older but known: the old answer at once, marked `Refreshing`, while
    /// one background task fetches the new one. Nothing cached yet: fetch and wait, one request set
    /// at a time, within the timeout. A failure is remembered for 10 seconds.
    #[cfg(test)]
    pub async fn get(self: &Arc<Self>, force: bool) -> Fetched {
        self.get_with(force, true).await
    }

    /// Like `get`, but a cold cache never makes the caller wait: the fetch starts in the
    /// background and `Loading` comes back at once. This is what the pages use.
    pub async fn get_now(self: &Arc<Self>, force: bool) -> Fetched {
        self.get_with(force, false).await
    }

    async fn get_with(self: &Arc<Self>, force: bool, wait: bool) -> Fetched {
        self.restore().await;
        // Coolify was switched off and its settings removed: what it last said stays.
        let Some(config) = &self.config else {
            return match stale(&self.cache()) {
                Some(data) => Fetched::Failed(NOT_CONFIGURED.to_owned(), Some(data)),
                None => Fetched::Disabled,
            };
        };
        let min_age = if force { MIN_REFRESH } else { FRESH };
        let known = {
            let cache = self.cache();
            if let Some(data) = fresh(&cache, min_age) {
                return Fetched::Ok(data);
            }
            if let Some((at, error)) = &cache.failed
                && !force
                && at.elapsed() < RETRY_AFTER
            {
                return Fetched::Failed(error.clone(), stale(&cache));
            }
            stale(&cache)
        };
        if known.is_none() && wait {
            return self.load(config, min_age).await;
        }
        if !self.refreshing.swap(true, std::sync::atomic::Ordering::SeqCst) {
            let (this, config) = (self.clone(), config.clone());
            tokio::spawn(async move {
                this.load(&config, min_age).await;
                this.refreshing.store(false, std::sync::atomic::Ordering::SeqCst);
            });
        }
        match known {
            Some(old) => Fetched::Refreshing(old),
            None => Fetched::Loading,
        }
    }

    /// After a change made through the platform: fetch again now, so the next page shows it.
    pub async fn refresh(self: &Arc<Self>) {
        if let Some(config) = &self.config {
            self.load(config, Duration::ZERO).await;
        }
    }

    /// One fetch, single flight, within the timeout; fills the cache or the failure memory, and
    /// stores what was fetched.
    async fn load(&self, config: &Config, min_age: Duration) -> Fetched {
        let outcome = tokio::time::timeout(self.timeout, async {
            let _turn = self.flight.lock().await;
            // The request ahead of us may have filled the cache already.
            if let Some(data) = fresh(&self.cache(), min_age) {
                return Ok((data, false));
            }
            let data = self.fetch_all(config).await?;
            Ok((Arc::new(Data { taken: Some(SystemTime::now()), ..data }), true))
        })
        .await
        .unwrap_or_else(|_| Err("Coolify zamanında yanıt vermedi".to_owned()));
        match outcome {
            Ok((data, fetched)) => {
                {
                    let mut cache = self.cache();
                    if fetched {
                        cache.data = Some((Some(Instant::now()), data.clone()));
                    }
                    cache.failed = None;
                }
                if fetched {
                    self.save(&data).await;
                }
                Fetched::Ok(data)
            }
            Err(error) => {
                eprintln!("admin UI: Coolify fetch failed: {error}");
                let mut cache = self.cache();
                cache.failed = Some((Instant::now(), error.clone()));
                Fetched::Failed(error, stale(&cache))
            }
        }
    }
}

fn fresh(cache: &Cache, min_age: Duration) -> Option<Arc<Data>> {
    cache
        .data
        .as_ref()
        .filter(|(at, _)| at.is_some_and(|at| at.elapsed() < min_age))
        .map(|(_, data)| data.clone())
}

fn stale(cache: &Cache) -> Option<Arc<Data>> {
    cache.data.as_ref().map(|(_, data)| data.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::get;
    use axum::{Json, Router};
    use std::sync::atomic::{AtomicUsize, Ordering};

    const TOKEN: &str = "coolify-read-token-0123";
    pub const SECRETS: [&str; 8] = [
        "ENV-SECRET-VALUE",
        "PRIVATE-KEY-BODY",
        "db-pass-123",
        "postgres://u:pw-in-url@db/x",
        "webhook-secret-xyz",
        "gh-token-abc",
        "compose-secret",
        "pw-in-repo",
    ];

    fn app_json() -> Value {
        serde_json::json!([{
            "uuid": "aaaaaaaaaaaaaaaaaaaa1111", "name": "Shop <b>", "fqdn": "https://shop.example.com",
            "git_repository": "https://bot:pw-in-repo@github.com/acme/shop.git", "git_branch": "main",
            "build_pack": "nixpacks", "status": "running:healthy", "environment_id": 1,
            "manual_webhook_secret_github": "webhook-secret-xyz", "private_key": "PRIVATE-KEY-BODY",
            "docker_compose_raw": "compose-secret", "environment_variables": [{"key":"A","value":"ENV-SECRET-VALUE"}],
            "custom_labels": "gh-token-abc"
        }])
    }

    async fn server(hits: Arc<AtomicUsize>, delay: Duration) -> String {
        let route = |value: Value, hits: Arc<AtomicUsize>| {
            get(move |headers: axum::http::HeaderMap| {
                let (value, hits) = (value.clone(), hits.clone());
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(delay).await;
                    assert_eq!(headers["authorization"], format!("Bearer {TOKEN}").as_str());
                    Json(value)
                }
            })
        };
        let db = serde_json::json!([{
            "uuid": "bbbbbbbbbbbbbbbbbbbb2222", "name": "main-db", "type": "standalone-postgresql", "status": "running:healthy",
            "is_public": true, "public_port": 5433, "postgres_password": "db-pass-123",
            "internal_db_url": "postgres://u:pw-in-url@db/x", "external_db_url": "postgres://u:db-pass-123@h:5433/x", "environment_id": 1
        }]);
        let backups = serde_json::json!([{"uuid": "s1", "enabled": true, "frequency": "0 3 * * *", "s3_secret": "gh-token-abc",
            "executions": [{"status": "success", "size": 1234, "created_at": "2026-12-21T03:00:05Z", "message": "ENV-SECRET-VALUE"}]}]);
        let app = Router::new()
            .route("/api/v1/servers", route(serde_json::json!([{"uuid": "srv1", "name": "main", "ip": "10.0.1.1", "private_key_id": 3, "is_reachable": true}]), hits.clone()))
            .route("/api/v1/projects", route(serde_json::json!([{"uuid": "prj1", "name": "Shop"}]), hits.clone()))
            .route("/api/v1/projects/prj1", route(serde_json::json!({"uuid": "prj1", "environments": [{"id": 1, "name": "production"}]}), hits.clone()))
            .route("/api/v1/applications", route(app_json(), hits.clone()))
            .route("/api/v1/databases", route(db, hits.clone()))
            .route("/api/v1/services", route(serde_json::json!([]), hits.clone()))
            .route("/api/v1/databases/bbbbbbbbbbbbbbbbbbbb2222/backups", route(backups, hits.clone()))
            .route("/api/v1/deployments", route(serde_json::json!([{"deployment_uuid": "d1", "application_name": "Shop", "status": "in_progress", "commit": "abc123", "logs": "ENV-SECRET-VALUE"}]), hits));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/api/v1", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        url
    }

    fn client(url: &str, timeout: Duration) -> Arc<Coolify> {
        Arc::new(Coolify::new(Some(Config::new(url, TOKEN).unwrap()), timeout))
    }

    /// The client never changes anything in Coolify: its source (outside this test module) has no
    /// verb but GET, and its only request site is the `.get(format!(` of `json`.
    #[test]
    fn the_client_only_issues_get_requests() {
        let source = include_str!("coolify.rs");
        let code = source.split("#[cfg(test)]\nmod tests").next().unwrap();
        for verb in [".post(", ".put(", ".patch(", ".delete(", ".request(", ".head(", "Method::"] {
            assert!(!code.contains(verb), "coolify.rs must not use {verb}");
        }
        assert_eq!(code.matches(".get(format!(").count(), 1, "one request site, a GET");
    }

    #[test]
    fn the_allow_list_keeps_only_listed_scalar_fields_and_strips_credentials() {
        let kept = pick(&app_json()[0], APPLICATION);
        let text = format!("{kept:?}");
        for secret in SECRETS {
            assert!(!text.contains(secret), "{secret} leaked: {text}");
        }
        assert_eq!(kept["git_repository"], "https://github.com/acme/shop.git");
        assert_eq!(kept["environment_id"], "1");
        assert!(!kept.contains_key("private_key"));
        assert!(
            pick(&serde_json::json!({"uuid": ["nested"], "name": {"a": 1}}), SERVER).is_empty(),
            "no objects or arrays"
        );
    }

    #[tokio::test]
    async fn disabled_without_configuration_and_the_config_is_checked() {
        assert!(matches!(
            Arc::new(Coolify::new(None, Duration::from_secs(1))).get(false).await,
            Fetched::Disabled
        ));
        assert!(Config::new("https://x/api/v1", TOKEN).is_err());
        assert!(Config::new("http://u:p@x/api/v1", TOKEN).is_err());
        assert!(Config::new("http://10.0.1.1:8000/api/v1/", "short").is_err());
        assert!(Config::new("http://10.0.1.1:8000/api/v1/", TOKEN).is_ok());
    }

    #[tokio::test]
    async fn the_fetch_is_redacted_and_cached_for_thirty_seconds() {
        let hits = Arc::new(AtomicUsize::new(0));
        let coolify = client(&server(hits.clone(), Duration::ZERO).await, Duration::from_secs(3));
        let Fetched::Ok(data) = coolify.get(false).await else { panic!("expected data") };
        let dump = format!("{data:?}");
        for secret in SECRETS {
            assert!(!dump.contains(secret), "{secret} reached the data");
        }
        assert_eq!(data.databases[0]["is_public"], "true");
        assert_eq!(data.projects[0].environments[0]["name"], "production");
        assert_eq!(data.backups[0].executions[0]["size"], "1234");
        assert_eq!(data.deployments[0]["commit"], "abc123");
        let first = hits.load(Ordering::SeqCst);
        assert_eq!(first, 8, "one request per endpoint");
        coolify.get(false).await;
        coolify.get(true).await; // forced, but the cache is under 5 s old
        assert_eq!(hits.load(Ordering::SeqCst), first);
    }

    #[tokio::test]
    async fn a_slow_coolify_times_out_and_the_failure_is_remembered() {
        let hits = Arc::new(AtomicUsize::new(0));
        let coolify =
            client(&server(hits.clone(), Duration::from_secs(2)).await, Duration::from_millis(200));
        let started = Instant::now();
        assert!(matches!(coolify.get(false).await, Fetched::Failed(..)));
        assert!(started.elapsed() < Duration::from_secs(1));
        let seen = hits.load(Ordering::SeqCst);
        assert!(matches!(coolify.get(false).await, Fetched::Failed(..)));
        assert_eq!(hits.load(Ordering::SeqCst), seen, "no new request within 10 s of a failure");
    }

    #[tokio::test]
    async fn slow_details_never_cost_the_lists() {
        let list = |body: Value| get(move || async move { Json(body) });
        let slow = || get(|| async { std::future::pending::<Json<Value>>().await });
        let app = Router::new()
            .route("/api/v1/servers", list(serde_json::json!([])))
            .route("/api/v1/services", list(serde_json::json!([])))
            .route("/api/v1/databases", list(serde_json::json!([])))
            .route("/api/v1/deployments", list(serde_json::json!([])))
            .route("/api/v1/applications", list(app_json()))
            .route("/api/v1/projects", list(serde_json::json!([{"uuid": "prj1", "name": "Shop"}])))
            .route("/api/v1/projects/prj1", slow());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/api/v1", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let Fetched::Ok(data) = client(&url, Duration::from_secs(2)).get(false).await else {
            panic!("the lists had answered")
        };
        assert_eq!(data.applications.len(), 1);
        assert!(data.projects[0].environments.is_empty(), "the slow part is left out");
    }

    #[tokio::test]
    async fn concurrent_pages_share_one_fetch() {
        let hits = Arc::new(AtomicUsize::new(0));
        let coolify =
            client(&server(hits.clone(), Duration::from_millis(100)).await, Duration::from_secs(3));
        let (a, b, c) = tokio::join!(coolify.get(false), coolify.get(false), coolify.get(false));
        assert!(matches!((a, b, c), (Fetched::Ok(_), Fetched::Ok(_), Fetched::Ok(_))));
        assert_eq!(hits.load(Ordering::SeqCst), 8);
    }

    #[tokio::test]
    async fn an_old_answer_is_served_at_once_while_one_background_fetch_replaces_it() {
        let hits = Arc::new(AtomicUsize::new(0));
        let coolify = client(
            &server(hits.clone(), Duration::from_millis(100)).await,
            Duration::from_secs(10),
        );
        assert!(matches!(coolify.get(false).await, Fetched::Ok(_)), "cold cache waits");
        assert_eq!(hits.load(Ordering::SeqCst), 8);
        // Age the cache past the 60 s limit.
        let old = Instant::now() - FRESH - Duration::from_secs(1);
        coolify.cache().data.as_mut().unwrap().0 = Some(old);
        let before = std::time::Instant::now();
        let (a, b) = tokio::join!(coolify.get(false), coolify.get(false));
        assert!(before.elapsed() < Duration::from_millis(80), "no waiting on Coolify");
        assert!(matches!((a, b), (Fetched::Refreshing(_), Fetched::Refreshing(_))));
        for _ in 0..100 {
            if matches!(coolify.get(false).await, Fetched::Ok(_)) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(matches!(coolify.get(false).await, Fetched::Ok(_)));
        // One refresh, not two: the lists again (6 calls), the details still cached.
        assert_eq!(hits.load(Ordering::SeqCst), 8 + 6);
    }

    #[tokio::test]
    async fn a_cold_cache_never_blocks_the_page_the_fetch_runs_in_the_background() {
        let hits = Arc::new(AtomicUsize::new(0));
        let coolify = client(
            &server(hits.clone(), Duration::from_millis(700)).await,
            Duration::from_secs(20),
        );
        let before = std::time::Instant::now();
        let (a, b) = tokio::join!(coolify.get_now(false), coolify.get_now(false));
        assert!(before.elapsed() < Duration::from_millis(200), "returned at once");
        assert!(matches!((a, b), (Fetched::Loading, Fetched::Loading)));
        let mut data = None;
        for _ in 0..200 {
            if let Fetched::Ok(found) = coolify.get_now(false).await {
                data = Some(found);
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(data.expect("the background fetch fills the cache").applications.len(), 1);
        assert_eq!(hits.load(Ordering::SeqCst), 8, "one fetch, not one per page");
    }

    #[tokio::test]
    async fn details_come_four_at_a_time_and_are_cached_for_ten_minutes() {
        let (now, peak, detail_hits) = (
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicUsize::new(0)),
        );
        let track = {
            let (now, peak, hits) = (now.clone(), peak.clone(), detail_hits.clone());
            move |body: Value| {
                let (now, peak, hits) = (now.clone(), peak.clone(), hits.clone());
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    peak.fetch_max(now.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    now.fetch_sub(1, Ordering::SeqCst);
                    Json(body)
                }
            }
        };
        let projects: Vec<Value> =
            (0..30).map(|i| serde_json::json!({"uuid": format!("p{i}"), "name": "x"})).collect();
        let dbs: Vec<Value> = (0..12).map(|i| serde_json::json!({"uuid": format!("d{i}"), "backup_configs": [{"uuid": "s", "enabled": true}]})).collect();
        let (t1, t2) = (track.clone(), track);
        let app = Router::new()
            .route("/api/v1/servers", get(|| async { Json(serde_json::json!([])) }))
            .route("/api/v1/applications", get(|| async { Json(serde_json::json!([])) }))
            .route("/api/v1/services", get(|| async { Json(serde_json::json!([])) }))
            .route("/api/v1/deployments", get(|| async { Json(serde_json::json!([])) }))
            .route("/api/v1/projects", get(move || async move { Json(Value::Array(projects)) }))
            .route("/api/v1/databases", get(move || async move { Json(Value::Array(dbs)) }))
            .route(
                "/api/v1/projects/{id}",
                get(move || {
                    t1(serde_json::json!({"environments": [{"id": 1, "name": "production"}]}))
                }),
            )
            .route(
                "/api/v1/databases/{id}/backups",
                get(move || {
                    t2(serde_json::json!([{"uuid": "s", "enabled": true, "executions": []}]))
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/api/v1", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let coolify = client(&url, Duration::from_secs(10));
        let Fetched::Ok(data) = coolify.get(false).await else { panic!("expected data") };
        assert_eq!(detail_hits.load(Ordering::SeqCst), 42);
        assert!(peak.load(Ordering::SeqCst) <= 4, "peak {}", peak.load(Ordering::SeqCst));
        assert_eq!(data.projects[29].environments[0]["name"], "production");
        assert_eq!(data.backups.len(), 12);
        // A forced refresh re-reads the lists only; the details are younger than 10 minutes.
        tokio::time::sleep(MIN_REFRESH + Duration::from_millis(50)).await;
        coolify.get(true).await;
        assert_eq!(detail_hits.load(Ordering::SeqCst), 42);
    }

    fn pool(url: &str) -> Pool {
        let mut config = deadpool_postgres::Config::new();
        config.url = Some(url.to_owned());
        config.create_pool(Some(deadpool_postgres::Runtime::Tokio1), tokio_postgres::NoTls).unwrap()
    }

    fn stored_client(url: &str, pool: Pool) -> Arc<Coolify> {
        let config = Some(Config::new(url, TOKEN).unwrap());
        Arc::new(Coolify::new(config, Duration::from_secs(3)).with_store(pool))
    }

    /// Nothing listens here: Coolify (or Postgres) is down.
    const DOWN: &str = "http://127.0.0.1:1/api/v1";

    #[tokio::test]
    async fn a_restart_with_coolify_down_shows_the_stored_copy_and_its_age() {
        let Ok(url) = std::env::var("ENGINE_TEST_DATABASE_URL") else {
            eprintln!("ENGINE_TEST_DATABASE_URL not set, skipped");
            return;
        };
        let mut db_client = contract::connect(&url).await.unwrap();
        contract::migrate(&mut db_client).await.unwrap();
        let clear = "DELETE FROM engine.coolify_inventory";
        db_client.execute(clear, &[]).await.unwrap();

        let hits = Arc::new(AtomicUsize::new(0));
        let before = stored_client(&server(hits, Duration::ZERO).await, pool(&url));
        assert!(matches!(before.get(false).await, Fetched::Ok(_)));
        let row: String = db_client
            .query_one("SELECT data::text FROM engine.coolify_inventory", &[])
            .await
            .unwrap()
            .get(0);
        for secret in SECRETS {
            assert!(!row.contains(secret), "{secret} was stored");
        }
        db_client
            .execute(
                "UPDATE engine.coolify_inventory SET taken_at = now() - interval '3 hours'",
                &[],
            )
            .await
            .unwrap();

        let after = stored_client(DOWN, pool(&url));
        let Fetched::Refreshing(data) = after.get_now(false).await else {
            panic!("the stored copy is served at once, and never as fresh")
        };
        assert!(data.restored);
        assert_eq!(data.age(), " (3 saat önce)");
        assert_eq!(data.applications[0]["fqdn"], "https://shop.example.com");
        assert_eq!(data.projects[0].environments[0]["name"], "production");
        assert_eq!(data.backups[0].executions[0]["size"], "1234");
        let Fetched::Failed(_, Some(data)) =
            after.load(after.config.as_ref().unwrap(), FRESH).await
        else {
            panic!("a failed fetch keeps the stored copy")
        };
        assert!(data.restored);
        db_client.execute(clear, &[]).await.unwrap();
    }

    #[tokio::test]
    async fn a_dead_database_never_costs_the_answer() {
        let hits = Arc::new(AtomicUsize::new(0));
        let coolify = stored_client(
            &server(hits, Duration::ZERO).await,
            pool("postgres://nobody@127.0.0.1:1/none"),
        );
        let Fetched::Ok(data) = coolify.get(false).await else { panic!("expected data") };
        assert_eq!(data.applications.len(), 1);
    }
}
