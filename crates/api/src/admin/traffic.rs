// SPDX-License-Identifier: FSL-1.1-ALv2
//! Request statistics per Coolify resource, asked of the DeployVera API (the `/traffic` sibling of
//! the owner lookup, same bearer token) for the Workloads and Erişim pages.
//!
//! `POST <url>` with `{"uuids":[...1..500],"days":1|7|30}` answers
//! `{"days":N,"traffic":{"<uuid>":{"requests","s2xx","s3xx","s4xx","s5xx","avg_ms","unique_ips",
//! "last_request_at","countries":[{"code","requests"}]}},"totals":{"requests","unique_ips",
//! "countries":[...]}}`; a uuid without traffic is absent, and totals cover only the uuids sent.
//!
//! The last report of each window is also kept in `engine.admin_copy` (counts and country codes, no
//! owner and no client address), so a restart while the API is down still has it with its date.
//!
//! On demand only: 5 minutes in memory per `days`, one request set at a time, 5 s timeout
//! (10 s for 30 days). Like the Coolify view a page never waits for it: a cold cache starts the
//! fetch in the background and the page says it is loading; an old answer is served while a new
//! one is fetched. Everything that comes back is capped, stripped of control characters and
//! escaped when rendered.

use super::coolify::db_message;
use super::owners::{BATCH, Config};
use contract::copy as db;
use deadpool_postgres::Pool;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const FRESH: Duration = Duration::from_secs(300);
const RETRY_AFTER: Duration = Duration::from_secs(30);
/// A report older than this is drawn with its date.
const OLD_SECS: i64 = 900;
const DB_TIMEOUT: Duration = Duration::from_secs(2);
/// Countries kept per resource and in the totals: every country there is, for the Erişim map.
const MAX_COUNTRIES: usize = 250;
const MAX_REPLY_BYTES: usize = 4 << 20;
pub const RANGES: [u32; 3] = [1, 7, 30];

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Stat {
    pub requests: u64,
    pub s2xx: u64,
    pub s3xx: u64,
    pub s4xx: u64,
    pub s5xx: u64,
    pub avg_ms: f64,
    pub unique_ips: u64,
    pub last_request_at: Option<String>,
    pub countries: Vec<(String, u64)>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Totals {
    pub requests: u64,
    pub unique_ips: u64,
    pub countries: Vec<(String, u64)>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub traffic: HashMap<String, Stat>,
    pub totals: Totals,
    /// When the API said this, in seconds since the epoch.
    pub taken: i64,
}

impl Report {
    /// The note of a page that draws an old report.
    pub fn note(&self, now: i64) -> Option<String> {
        (now - self.taken > OLD_SECS).then(|| {
            format!(
                "İstek sayıları {} UTC tarihli son rapordan; yenisi henüz alınamadı.",
                super::verify::utc_text(self.taken)
            )
        })
    }
}

#[derive(Deserialize, Default)]
struct RawCountry {
    code: Option<String>,
    requests: Option<u64>,
}

#[derive(Deserialize, Default)]
struct RawStat {
    requests: Option<u64>,
    s2xx: Option<u64>,
    s3xx: Option<u64>,
    s4xx: Option<u64>,
    s5xx: Option<u64>,
    avg_ms: Option<f64>,
    unique_ips: Option<u64>,
    last_request_at: Option<String>,
    #[serde(default)]
    countries: Vec<RawCountry>,
}

#[derive(Deserialize, Default)]
struct RawTotals {
    requests: Option<u64>,
    unique_ips: Option<u64>,
    #[serde(default)]
    countries: Vec<RawCountry>,
}

#[derive(Deserialize, Default)]
struct RawReply {
    #[serde(default)]
    traffic: HashMap<String, RawStat>,
    #[serde(default)]
    totals: RawTotals,
}

fn country_code(code: Option<String>) -> String {
    let code: String =
        code.unwrap_or_default().chars().filter(char::is_ascii_alphabetic).take(2).collect();
    if code.len() == 2 { code.to_uppercase() } else { "??".to_owned() }
}

fn countries(raw: Vec<RawCountry>) -> Vec<(String, u64)> {
    raw.into_iter()
        .take(MAX_COUNTRIES)
        .map(|c| (country_code(c.code), c.requests.unwrap_or(0)))
        .collect()
}

impl RawStat {
    fn clean(self) -> Stat {
        let last = self
            .last_request_at
            .map(|at| at.chars().filter(|c| !c.is_control()).take(40).collect::<String>())
            .filter(|at| !at.is_empty());
        Stat {
            requests: self.requests.unwrap_or(0),
            s2xx: self.s2xx.unwrap_or(0),
            s3xx: self.s3xx.unwrap_or(0),
            s4xx: self.s4xx.unwrap_or(0),
            s5xx: self.s5xx.unwrap_or(0),
            avg_ms: self.avg_ms.filter(|v| v.is_finite() && *v >= 0.0).unwrap_or(0.0),
            unique_ips: self.unique_ips.unwrap_or(0),
            last_request_at: last,
            countries: countries(self.countries),
        }
    }
}

/// Adds the countries of `more` into `into`, keeping the busiest `MAX_COUNTRIES`.
fn merge_countries(into: &mut Vec<(String, u64)>, more: Vec<(String, u64)>) {
    for (code, requests) in more {
        match into.iter_mut().find(|(c, _)| *c == code) {
            Some((_, total)) => *total += requests,
            None => into.push((code, requests)),
        }
    }
    into.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    into.truncate(MAX_COUNTRIES);
}

pub enum Fetched {
    /// No owner lookup URL (so no traffic endpoint) is configured.
    Disabled,
    Ok(Arc<Report>),
    /// The first fetch for this range is running in the background.
    Loading,
    Failed(String),
}

#[derive(Default)]
struct Cache {
    /// The instant is `None` for the stored report: it is never fresh.
    data: HashMap<u32, (Option<Instant>, Arc<Report>)>,
    failed: HashMap<u32, (Instant, String)>,
    running: HashSet<u32>,
}

pub struct Traffic {
    config: Option<Config>,
    http: reqwest::Client,
    cache: Mutex<Cache>,
    flight: tokio::sync::Mutex<()>,
    store: Option<Pool>,
}

fn timeout_for(days: u32) -> Duration {
    Duration::from_secs(if days >= 30 { 10 } else { 5 })
}

impl Traffic {
    pub fn new(config: Option<Config>) -> Self {
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        Self {
            config,
            http,
            cache: Mutex::new(Cache::default()),
            flight: tokio::sync::Mutex::new(()),
            store: None,
        }
    }

    /// Keeps the last report of each window in the engine database.
    pub fn with_store(mut self, pool: Pool) -> Self {
        self.store = Some(pool);
        self
    }

    /// Fills a cold window from the database. A database failure is logged, nothing else.
    async fn restore(&self, days: u32) {
        let Some(pool) = &self.store else { return };
        if self.cache().data.contains_key(&days) {
            return;
        }
        let found = tokio::time::timeout(DB_TIMEOUT, async {
            let client = pool.get().await.map_err(|error| error.to_string())?;
            db::document(&client, "traffic", &days.to_string()).await.map_err(db_message)
        })
        .await
        .unwrap_or_else(|_| Err("timed out".to_owned()));
        match found {
            Ok(Some((raw, _))) => {
                if let Ok(report) = serde_json::from_value(raw) {
                    self.cache().data.entry(days).or_insert((None, Arc::new(report)));
                }
            }
            Ok(None) => {}
            Err(error) => eprintln!("admin UI: reading the stored traffic report failed: {error}"),
        }
    }

    async fn save(&self, days: u32, report: &Report) {
        let Some(pool) = &self.store else { return };
        let written = tokio::time::timeout(DB_TIMEOUT, async {
            let value = serde_json::to_value(report).map_err(|error| error.to_string())?;
            let client = pool.get().await.map_err(|error| error.to_string())?;
            db::put_document(&client, "traffic", &days.to_string(), &value)
                .await
                .map_err(db_message)
        })
        .await
        .unwrap_or_else(|_| Err("timed out".to_owned()));
        if let Err(error) = written {
            eprintln!("admin UI: storing the traffic report failed: {error}");
        }
    }

    pub fn enabled(&self) -> bool {
        self.config.is_some()
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    async fn ask(&self, config: &Config, uuids: &[String], days: u32) -> Result<RawReply, String> {
        let response = self
            .http
            .post(config.url())
            .bearer_auth(config.token())
            .timeout(timeout_for(days))
            .json(&serde_json::json!({ "uuids": uuids, "days": days }))
            .send()
            .await
            .map_err(|error| error.without_url().to_string())?;
        if !response.status().is_success() {
            return Err(format!("the traffic endpoint answered {}", response.status()));
        }
        let bytes = response.bytes().await.map_err(|error| error.without_url().to_string())?;
        if bytes.len() > MAX_REPLY_BYTES {
            return Err("the traffic answer is too large".to_owned());
        }
        serde_json::from_slice(&bytes).map_err(|_| "the traffic answer is not valid".to_owned())
    }

    /// All uuids, in batches of 500; the batches' totals are added (unique ips are summed, which
    /// over-counts an address seen in two batches: fine for a map, not for billing).
    async fn fetch(&self, config: &Config, uuids: &[String], days: u32) -> Result<Report, String> {
        let _turn = self.flight.lock().await;
        let mut report = Report { taken: super::inventory_routes::now(), ..Report::default() };
        for batch in uuids.chunks(BATCH) {
            let reply = self.ask(config, batch, days).await?;
            let asked: HashSet<&String> = batch.iter().collect();
            for (uuid, raw) in reply.traffic {
                if asked.contains(&uuid) {
                    report.traffic.insert(uuid, raw.clean());
                }
            }
            report.totals.requests += reply.totals.requests.unwrap_or(0);
            report.totals.unique_ips += reply.totals.unique_ips.unwrap_or(0);
            merge_countries(&mut report.totals.countries, countries(reply.totals.countries));
        }
        Ok(report)
    }

    async fn load(self: &Arc<Self>, uuids: Vec<String>, days: u32) {
        let Some(config) = self.config.clone() else { return };
        self.restore(days).await;
        let outcome = tokio::time::timeout(
            timeout_for(days) + Duration::from_secs(2),
            self.fetch(&config, &uuids, days),
        )
        .await;
        if let Ok(Ok(report)) = &outcome {
            self.save(days, report).await;
        }
        let mut cache = self.cache();
        cache.running.remove(&days);
        match outcome {
            Ok(Ok(report)) => {
                cache.failed.remove(&days);
                cache.data.insert(days, (Some(Instant::now()), Arc::new(report)));
            }
            Ok(Err(error)) => {
                eprintln!("admin UI: traffic fetch failed: {error}");
                cache.failed.insert(days, (Instant::now(), error));
            }
            Err(_) => {
                eprintln!("admin UI: traffic fetch timed out");
                cache.failed.insert(
                    days,
                    (Instant::now(), "the traffic endpoint did not answer in time".to_owned()),
                );
            }
        }
    }

    /// The report for `days` (1, 7 or 30) over `uuids`. Never waits: fresh data from the cache, an
    /// older answer with a background refresh, or `Loading` while the first fetch runs.
    pub fn get_now(self: &Arc<Self>, uuids: &[String], days: u32) -> Fetched {
        if self.config.is_none() {
            return Fetched::Disabled;
        }
        let days = if RANGES.contains(&days) { days } else { 1 };
        let mut cache = self.cache();
        let known = cache
            .data
            .get(&days)
            .map(|(at, data)| (at.is_some_and(|at| at.elapsed() < FRESH), data.clone()));
        if let Some((true, data)) = known {
            return Fetched::Ok(data);
        }
        if let Some((at, error)) = cache.failed.get(&days)
            && at.elapsed() < RETRY_AFTER
        {
            return match known {
                Some((_, data)) => Fetched::Ok(data),
                None => Fetched::Failed(error.clone()),
            };
        }
        if cache.running.insert(days) {
            let (this, uuids) = (self.clone(), uuids.to_vec());
            tokio::spawn(async move { this.load(uuids, days).await });
        }
        match known {
            Some((_, data)) => Fetched::Ok(data),
            None => Fetched::Loading,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::post;
    use axum::{Json, Router};
    use serde_json::{Value, json};
    use std::sync::atomic::{AtomicUsize, Ordering};

    const TOKEN: &str = "traffic-token-0123456";

    async fn server(hits: Arc<AtomicUsize>, delay: Duration) -> Config {
        let app = Router::new().route(
            "/internal/engine/traffic",
            post(move |headers: axum::http::HeaderMap, Json(body): Json<Value>| {
                let hits = hits.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(delay).await;
                    assert_eq!(headers["authorization"], format!("Bearer {TOKEN}").as_str());
                    let days = body["days"].as_u64().unwrap();
                    let first = body["uuids"][0].as_str().unwrap().to_owned();
                    Json(json!({"days": days,
                        "traffic": {first: {"requests": 100, "s2xx": 90, "s3xx": 0, "s4xx": 6, "s5xx": 4, "avg_ms": 12.5,
                            "unique_ips": 7, "last_request_at": "2026-12-21T10:00:00Z\u{7}",
                            "countries": [{"code": "tr", "requests": 80}, {"code": "<b>", "requests": 20}],
                            "secret": "SHOULD-NOT-MATTER"},
                            "someone-else": {"requests": 5}},
                        "totals": {"requests": 100, "unique_ips": 7, "countries": [{"code": "TR", "requests": 80}]}}))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/internal/engine/owners", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Config::new(&url, TOKEN).unwrap().sibling("traffic").unwrap()
    }

    async fn settled(traffic: &Arc<Traffic>, uuids: &[String], days: u32) -> Arc<Report> {
        for _ in 0..100 {
            if let Fetched::Ok(report) = traffic.get_now(uuids, days) {
                return report;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("no report");
    }

    #[test]
    fn countries_merge_and_codes_are_cleaned() {
        let mut into = vec![("TR".to_owned(), 5)];
        merge_countries(&mut into, vec![("TR".to_owned(), 3), ("DE".to_owned(), 9)]);
        assert_eq!(into, [("DE".to_owned(), 9), ("TR".to_owned(), 8)]);
        assert_eq!(country_code(Some("tr".into())), "TR");
        assert_eq!(country_code(Some("<b>".into())), "??");
        assert_eq!(country_code(None), "??");
    }

    #[tokio::test]
    async fn disabled_loading_then_data_cached_for_five_minutes() {
        assert!(matches!(Arc::new(Traffic::new(None)).get_now(&[], 1), Fetched::Disabled));
        let hits = Arc::new(AtomicUsize::new(0));
        let traffic =
            Arc::new(Traffic::new(Some(server(hits.clone(), Duration::from_millis(300)).await)));
        let uuids = vec!["aaaaaaaaaaaaaaaaaaaa1111".to_owned()];
        let before = std::time::Instant::now();
        assert!(matches!(traffic.get_now(&uuids, 1), Fetched::Loading));
        assert!(
            matches!(traffic.get_now(&uuids, 1), Fetched::Loading),
            "same fetch, no second request"
        );
        assert!(before.elapsed() < Duration::from_millis(100), "never waits");
        let report = settled(&traffic, &uuids, 1).await;
        let stat = &report.traffic["aaaaaaaaaaaaaaaaaaaa1111"];
        assert_eq!((stat.requests, stat.s5xx, stat.unique_ips), (100, 4, 7));
        assert_eq!(stat.countries, [("TR".to_owned(), 80), ("??".to_owned(), 20)]);
        assert_eq!(
            stat.last_request_at.as_deref(),
            Some("2026-12-21T10:00:00Z"),
            "control characters stripped"
        );
        assert!(!report.traffic.contains_key("someone-else"), "only what was asked");
        assert_eq!(report.totals.requests, 100);
        traffic.get_now(&uuids, 1);
        assert_eq!(hits.load(Ordering::SeqCst), 1, "cached");
        // Another range is its own fetch; an unknown range counts as 1 day.
        settled(&traffic, &uuids, 7).await;
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert!(matches!(traffic.get_now(&uuids, 99), Fetched::Ok(_)));
    }

    #[tokio::test]
    async fn more_than_500_uuids_go_in_batches() {
        let hits = Arc::new(AtomicUsize::new(0));
        let traffic = Arc::new(Traffic::new(Some(server(hits.clone(), Duration::ZERO).await)));
        let uuids: Vec<String> = (0..1100).map(|i| format!("{i:024}")).collect();
        let report = settled(&traffic, &uuids, 1).await;
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        assert_eq!(report.totals.requests, 300);
        assert_eq!(report.traffic.len(), 3, "the first uuid of each batch");
    }
}
