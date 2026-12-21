// SPDX-License-Identifier: AGPL-3.0-only
//! Which DeployVera customer a Coolify resource belongs to, asked of the DeployVera API on demand.
//!
//! The engine has no access to the platform's database and keeps no copy of it: when a topology
//! page is rendered, the resource uuids it shows that are not in the in-memory cache go to
//! `DEPLOYVERA_OWNER_LOOKUP_URL` in one batched `POST` (at most 500 uuids per request). Answers
//! live in memory only (10 minutes for a hit, 2 for "unknown", at most 5000 entries, gone on
//! restart), so no customer address ever reaches the engine's database. One request at a time
//! (single flight), 2 seconds at most, and a failure never fails the page. Unset URL or token:
//! the feature is off and nothing is ever sent.
//!
//! Contract (the DeployVera side implements it):
//! `POST <url>` with `Authorization: Bearer <token>` and `{"uuids":["<uuid>", ...]}` answers
//! `{"owners":{"<uuid>":{"kind","customer","email","service_label","plan","project"}}}`; a uuid
//! the platform does not know is absent (or `null`). Unknown fields are ignored, strings are
//! capped and stripped of control characters here, and everything is escaped when rendered.

use contract::host::is_resource_uuid;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const BATCH: usize = 500;
const HIT_TTL: Duration = Duration::from_secs(600);
const MISS_TTL: Duration = Duration::from_secs(120);
const MAX_ENTRIES: usize = 5000;
const MAX_REPLY_BYTES: usize = 2 << 20;

/// Where to ask, already checked.
#[derive(Clone)]
pub struct Config {
    url: String,
    token: String,
}

impl Config {
    /// Plain `http://` only (the engine's HTTP client has no TLS): point it at a loopback or
    /// tailnet address of the DeployVera API. No credentials inside the URL.
    pub fn new(url: &str, token: &str) -> Result<Self, String> {
        let url = url.trim();
        let rest = url.strip_prefix("http://").ok_or_else(|| {
            "DEPLOYVERA_OWNER_LOOKUP_URL must start with http:// (an internal address)".to_owned()
        })?;
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        if authority.is_empty() || authority.contains('@') || url.chars().any(char::is_whitespace) {
            return Err("DEPLOYVERA_OWNER_LOOKUP_URL is not a valid http:// URL".to_owned());
        }
        let token = token.trim();
        if token.len() < 16 || token.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err("DEPLOYVERA_OWNER_LOOKUP_TOKEN must be at least 16 characters".to_owned());
        }
        Ok(Self { url: url.to_owned(), token: token.to_owned() })
    }
}

impl Config {
    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn token(&self) -> &str {
        &self.token
    }

    /// The sibling endpoint of the same API, for example `/traffic` next to `/owners`: the URL
    /// with its last path segment (which must be `/owners`) replaced, and the same token.
    pub fn sibling(&self, name: &str) -> Option<Self> {
        let base = self.url.trim_end_matches('/').strip_suffix("/owners")?;
        Some(Self { url: format!("{base}/{name}"), token: self.token.clone() })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Owner {
    pub kind: String,
    pub customer: String,
    pub email: String,
    pub service_label: Option<String>,
    pub plan: String,
    pub project: String,
    /// Applications recorded as using this database (empty for everything else).
    pub links: Vec<Link>,
}

/// `via` is `managed` or `connection`: a DeployVera record, never a guess.
#[derive(Debug, Clone, PartialEq)]
pub struct Link {
    pub app_uuid: String,
    pub via: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lookup {
    /// Feature off: every owner is "sahibi bilinmiyor".
    Disabled,
    Ok,
    /// The request failed or timed out: "sahip bilgisi alınamadı".
    Failed,
}

pub struct Resolved {
    pub owners: HashMap<String, Owner>,
    pub status: Lookup,
}

#[derive(Deserialize)]
struct Reply {
    #[serde(default)]
    owners: HashMap<String, Option<Raw>>,
}

#[derive(Deserialize)]
struct Raw {
    kind: Option<String>,
    customer: Option<String>,
    email: Option<String>,
    service_label: Option<String>,
    plan: Option<String>,
    project: Option<String>,
    links: Option<Vec<RawLink>>,
}

#[derive(Deserialize)]
struct RawLink {
    app_uuid: Option<String>,
    via: Option<String>,
}

const MAX_LINKS: usize = 50;

fn clean(text: Option<String>, max: usize) -> String {
    text.unwrap_or_default().chars().filter(|c| !c.is_control()).take(max).collect()
}

impl Raw {
    /// `None` when there is no customer to show.
    fn validated(self) -> Option<Owner> {
        let customer = clean(self.customer, 32);
        if customer.is_empty() {
            return None;
        }
        let service_label = Some(clean(self.service_label, 60)).filter(|label| !label.is_empty());
        let links = self
            .links
            .into_iter()
            .flatten()
            .filter_map(|l| {
                let (app_uuid, via) = (clean(l.app_uuid, 64), clean(l.via, 16));
                (!app_uuid.is_empty() && (via == "managed" || via == "connection"))
                    .then_some(Link { app_uuid, via })
            })
            .take(MAX_LINKS)
            .collect();
        Some(Owner {
            links,
            kind: clean(self.kind, 16),
            customer,
            email: clean(self.email, 254),
            service_label,
            plan: clean(self.plan, 60),
            project: clean(self.project, 80),
        })
    }
}

type Cache = HashMap<String, (Instant, Option<Owner>)>;

pub struct Owners {
    config: Option<Config>,
    http: reqwest::Client,
    timeout: Duration,
    cache: Mutex<Cache>,
    /// Held while a request is in flight: concurrent pages wait for it, then find the answer.
    flight: tokio::sync::Mutex<()>,
}

impl Owners {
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
            cache: Mutex::new(HashMap::new()),
            flight: tokio::sync::Mutex::new(()),
        }
    }

    fn cache(&self) -> std::sync::MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Fresh entries among `uuids` (`None` value: known to be unknown) and the ones not cached.
    fn split(
        &self,
        uuids: &[String],
        now: Instant,
    ) -> (HashMap<String, Option<Owner>>, Vec<String>) {
        let cache = self.cache();
        let (mut known, mut missing) = (HashMap::new(), Vec::new());
        for uuid in uuids {
            match cache.get(uuid) {
                Some((expires, owner)) if *expires > now => {
                    known.insert(uuid.clone(), owner.clone());
                }
                _ => missing.push(uuid.clone()),
            }
        }
        (known, missing)
    }

    fn store(&self, answered: HashMap<String, Option<Owner>>, now: Instant) {
        let mut cache = self.cache();
        if cache.len() + answered.len() > MAX_ENTRIES {
            cache.retain(|_, (expires, _)| *expires > now);
        }
        if cache.len() + answered.len() > MAX_ENTRIES {
            // shortcut: drop everything when full of live entries; they are re-asked on demand.
            cache.clear();
        }
        for (uuid, owner) in answered {
            let ttl = if owner.is_some() { HIT_TTL } else { MISS_TTL };
            cache.insert(uuid, (now + ttl, owner));
        }
    }

    async fn ask(
        &self,
        config: &Config,
        batch: &[String],
    ) -> Result<HashMap<String, Option<Owner>>, String> {
        let response = self
            .http
            .post(&config.url)
            .bearer_auth(&config.token)
            .json(&serde_json::json!({ "uuids": batch }))
            .send()
            .await
            .map_err(|error| error.without_url().to_string())?;
        if !response.status().is_success() {
            return Err(format!("the lookup answered {}", response.status()));
        }
        let bytes = response.bytes().await.map_err(|error| error.without_url().to_string())?;
        if bytes.len() > MAX_REPLY_BYTES {
            return Err("the lookup answer is too large".to_owned());
        }
        let reply: Reply = serde_json::from_slice(&bytes)
            .map_err(|_| "the lookup answer is not valid".to_owned())?;
        let asked: HashSet<&String> = batch.iter().collect();
        let mut owners: HashMap<String, Option<Owner>> =
            batch.iter().map(|uuid| (uuid.clone(), None)).collect();
        for (uuid, raw) in reply.owners {
            if asked.contains(&uuid) {
                owners.insert(uuid, raw.and_then(Raw::validated));
            }
        }
        Ok(owners)
    }

    async fn fetch(&self, config: &Config, uuids: &[String]) -> Result<(), String> {
        let _turn = self.flight.lock().await;
        // Someone ahead of us may have asked for the same uuids already.
        let (_, missing) = self.split(uuids, Instant::now());
        for batch in missing.chunks(BATCH) {
            let answered = self.ask(config, batch).await?;
            self.store(answered, Instant::now());
        }
        Ok(())
    }

    /// Owners of the given uuids (anything that is not a resource uuid is ignored). Cached ones
    /// cost nothing; the rest are asked in one go, within the timeout.
    pub async fn resolve(&self, uuids: &[String]) -> Resolved {
        let Some(config) = &self.config else {
            return Resolved { owners: HashMap::new(), status: Lookup::Disabled };
        };
        let mut wanted: Vec<String> =
            uuids.iter().filter(|u| is_resource_uuid(u)).cloned().collect();
        wanted.sort();
        wanted.dedup();
        let (_, missing) = self.split(&wanted, Instant::now());
        let mut status = Lookup::Ok;
        if !missing.is_empty() {
            match tokio::time::timeout(self.timeout, self.fetch(config, &missing)).await {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    eprintln!("admin UI: owner lookup failed: {error}");
                    status = Lookup::Failed;
                }
                Err(_) => {
                    eprintln!("admin UI: owner lookup timed out");
                    status = Lookup::Failed;
                }
            }
        }
        let (known, _) = self.split(&wanted, Instant::now());
        let owners = known.into_iter().filter_map(|(uuid, owner)| Some((uuid, owner?))).collect();
        Resolved { owners, status }
    }
}

#[cfg(test)]
mod sibling_tests {
    use super::*;

    #[test]
    fn the_traffic_endpoint_sits_next_to_the_owner_lookup() {
        let config =
            Config::new("http://127.0.0.1:18000/internal/engine/owners", "0123456789abcdef")
                .unwrap();
        let traffic = config.sibling("traffic").unwrap();
        assert_eq!(traffic.url, "http://127.0.0.1:18000/internal/engine/traffic");
        assert_eq!(traffic.token, config.token);
        let odd = Config::new("http://127.0.0.1:1/other", "0123456789abcdef").unwrap();
        assert!(odd.sibling("traffic").is_none());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::routing::post;
    use axum::{Json, Router};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const A: &str = "aaaaaaaaaaaaaaaaaaaa1111";
    const B: &str = "bbbbbbbbbbbbbbbbbbbb2222";
    const TOKEN: &str = "lookup-token-0123456789";

    /// A lookup server that knows A (hostile strings, long fields) and counts its requests.
    async fn server(delay: Duration) -> (String, Arc<AtomicUsize>) {
        let hits = Arc::new(AtomicUsize::new(0));
        let counter = hits.clone();
        let app =
            Router::new().route(
                "/lookup",
                post(move |headers: axum::http::HeaderMap, Json(body): Json<serde_json::Value>| {
                    let counter = counter.clone();
                    async move {
                        counter.fetch_add(1, Ordering::SeqCst);
                        tokio::time::sleep(delay).await;
                        assert_eq!(headers["authorization"], format!("Bearer {TOKEN}").as_str());
                        let asked = body["uuids"].as_array().unwrap();
                        let mut owners = serde_json::Map::new();
                        for uuid in asked.iter().filter_map(|u| u.as_str()) {
                            if uuid == A {
                                owners.insert(uuid.into(), serde_json::json!({
                                "kind": "application", "customer": "DV-<1>", "extra": "ignored",
                                "email": format!("x{}@example.com", "y".repeat(400)),
                                "service_label": "\u{7}web", "plan": "Pro", "project": "p"
                            }));
                            }
                        }
                        owners.insert(
                            "cccccccccccccccccccc3333".into(),
                            serde_json::json!({"customer": "DV-9"}),
                        );
                        Json(serde_json::json!({ "owners": owners }))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/lookup", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (url, hits)
    }

    fn owners(url: &str, timeout: Duration) -> Owners {
        Owners::new(Some(Config::new(url, TOKEN).unwrap()), timeout)
    }

    #[tokio::test]
    async fn unset_means_off_and_nothing_is_sent() {
        let off = Owners::new(None, Duration::from_secs(1));
        let resolved = off.resolve(&[A.to_owned()]).await;
        assert_eq!(resolved.status, Lookup::Disabled);
        assert!(resolved.owners.is_empty());
    }

    #[test]
    fn the_config_is_checked() {
        assert!(Config::new("https://x.example/lookup", TOKEN).is_err());
        assert!(Config::new("http://user:pw@x.example/lookup", TOKEN).is_err());
        assert!(Config::new("http://", TOKEN).is_err());
        assert!(Config::new("http://127.0.0.1:9/x", "short").is_err());
        assert!(Config::new("http://127.0.0.1:9/x", TOKEN).is_ok());
    }

    #[tokio::test]
    async fn answers_are_validated_capped_cached_and_unknowns_remembered() {
        let (url, hits) = server(Duration::ZERO).await;
        let owners = owners(&url, Duration::from_secs(2));
        let asked = vec![A.to_owned(), B.to_owned(), "not-a-uuid".to_owned()];
        let resolved = owners.resolve(&asked).await;
        assert_eq!(resolved.status, Lookup::Ok);
        let owner = &resolved.owners[A];
        assert_eq!(owner.customer, "DV-<1>");
        assert_eq!(owner.email.chars().count(), 254, "email capped");
        assert_eq!(owner.service_label.as_deref(), Some("web"), "control characters stripped");
        assert!(!resolved.owners.contains_key(B), "unknown stays unknown");
        assert!(
            !resolved.owners.contains_key("cccccccccccccccccccc3333"),
            "unasked uuids are dropped"
        );
        assert_eq!(hits.load(Ordering::SeqCst), 1);
        // The live poll asks again: everything (the unknown one too) is served from the cache.
        owners.resolve(&asked).await;
        assert_eq!(hits.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn entries_expire_hits_after_ten_minutes_and_unknowns_after_two() {
        let (url, _) = server(Duration::ZERO).await;
        let owners = owners(&url, Duration::from_secs(2));
        owners.resolve(&[A.to_owned(), B.to_owned()]).await;
        let now = Instant::now();
        let both = [A.to_owned(), B.to_owned()];
        assert!(owners.split(&both, now + Duration::from_secs(119)).1.is_empty());
        assert_eq!(owners.split(&both, now + Duration::from_secs(121)).1, [B]);
        assert_eq!(owners.split(&both, now + Duration::from_secs(601)).1.len(), 2);
    }

    #[tokio::test]
    async fn concurrent_pages_make_one_request() {
        let (url, hits) = server(Duration::from_millis(150)).await;
        let owners = Arc::new(owners(&url, Duration::from_secs(2)));
        let asked = vec![A.to_owned()];
        let (a, b, c) =
            tokio::join!(owners.resolve(&asked), owners.resolve(&asked), owners.resolve(&asked));
        assert!(a.owners.contains_key(A) && b.owners.contains_key(A) && c.owners.contains_key(A));
        assert_eq!(hits.load(Ordering::SeqCst), 1, "single flight");
    }

    #[tokio::test]
    async fn a_slow_lookup_times_out_and_the_page_goes_on_without_owners() {
        let (url, _) = server(Duration::from_secs(3)).await;
        let owners = owners(&url, Duration::from_millis(200));
        let started = Instant::now();
        let resolved = owners.resolve(&[A.to_owned()]).await;
        assert_eq!(resolved.status, Lookup::Failed);
        assert!(resolved.owners.is_empty());
        assert!(started.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn an_unreachable_lookup_fails_softly() {
        let owners = owners("http://127.0.0.1:1/lookup", Duration::from_millis(500));
        assert_eq!(owners.resolve(&[A.to_owned()]).await.status, Lookup::Failed);
    }

    #[test]
    fn links_are_parsed_and_only_known_vias_survive() {
        let raw: Raw = serde_json::from_value(serde_json::json!({
            "kind": "database", "customer": "DV-1",
            "links": [
                {"app_uuid": "app1", "via": "managed"},
                {"app_uuid": "app1", "via": "connection"},
                {"app_uuid": "app2", "via": "guess"},
                {"app_uuid": "", "via": "managed"},
                {"via": "managed"}
            ]
        }))
        .unwrap();
        let owner = raw.validated().unwrap();
        let got: Vec<(&str, &str)> =
            owner.links.iter().map(|l| (l.app_uuid.as_str(), l.via.as_str())).collect();
        assert_eq!(got, [("app1", "managed"), ("app1", "connection")]);
        let plain: Raw = serde_json::from_value(serde_json::json!({"customer": "DV-1"})).unwrap();
        assert!(plain.validated().unwrap().links.is_empty(), "omitted links = none");
    }
}
