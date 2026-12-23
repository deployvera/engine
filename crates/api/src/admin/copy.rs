// SPDX-License-Identifier: FSL-1.1-ALv2
//! Copies what the pages otherwise ask Coolify live into `engine.admin_copy`, so they stay complete
//! after Coolify is switched off: every resource's fields, backup runs, deployment history with
//! scrubbed build logs (`scrub.rs`), the auto-deploy setting and the names of variables.
//!
//! Started by the button on the Coolify page or every `COOLIFY_COPY_INTERVAL_MINUTES`. One request
//! at a time with a pause between them (the lists come through the cache of `coolify.rs`). A second
//! run costs one request per application, apart from the settings (once an hour) and what is new;
//! an interrupted one carries on at the application it stopped at, because the finished ones match
//! Coolify's count. Rows Coolify stops returning are marked, never deleted.

use super::appinfo::{self, History, Variable};
use super::coolify::{self, Coolify, Data, Item, db_message, kept};
use super::inventory::span;
use super::inventory_routes::{now, web_uuids};
use super::pages::{csrf_field, esc, log_box};
use super::ui::{card, facts};
use super::verify::utc_text;
use super::{Admin, Signed, failed, not_found, page, scrub, traffic};
use crate::access::{Scope, record};
use axum::extract::{Extension, Path, State};
use axum::http::{Method, StatusCode};
use axum::response::{IntoResponse, Redirect, Response};
use contract::copy::{self as db, Put};
use contract::host::is_resource_uuid;
use deadpool_postgres::{Object, Pool};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

/// Between two requests to Coolify.
const PAUSE: Duration = Duration::from_millis(500);
/// Deployments per request: with a `read:sensitive` token each carries its whole log.
const TAKE: u64 = 10;
/// This many failures in a row mean Coolify is down: the run ends and the next one carries on.
const GIVE_UP: u32 = 5;
/// The setting and the variable names of an application are asked again after this long.
const SETTINGS_SECS: f64 = 3600.0;
/// What a deployment never leaves again (Coolify's `ApplicationDeploymentStatus`).
const FINAL: [&str; 3] = ["finished", "failed", "cancelled-by-user"];
const MIN_INTERVAL: u64 = 15;
/// Without a sign of life for this long, the live copy of the deployments counts as stopped.
const FOLLOWER_SECS: f64 = 60.0;

/// `COOLIFY_COPY_INTERVAL_MINUTES`: 0 is off.
pub fn parse_interval(value: &str) -> Result<Option<Duration>, String> {
    match value.trim().parse::<u64>() {
        Ok(0) => Ok(None),
        Ok(minutes) if (MIN_INTERVAL..=100_000).contains(&minutes) => {
            Ok(Some(Duration::from_secs(minutes * 60)))
        }
        _ => Err(format!(
            "COOLIFY_COPY_INTERVAL_MINUTES must be 0 (off) or at least {MIN_INTERVAL}, not {value:?}"
        )),
    }
}

/// A run, as the Coolify page shows it; the last one is also stored.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Run {
    started: i64,
    finished: Option<i64>,
    applications: usize,
    done: usize,
    requests: u64,
    added: u64,
    changed: u64,
    gone: u64,
    failures: u32,
    /// Failures since the last answer.
    streak: u32,
    error: Option<String>,
}

pub struct Copier {
    coolify: Arc<Coolify>,
    traffic: Arc<traffic::Traffic>,
    pool: Pool,
    /// The run in progress.
    run: Mutex<Option<Run>>,
}

/// Ends the run in memory however its task ends.
struct Ends(Arc<Copier>);

impl Drop for Ends {
    fn drop(&mut self) {
        *self.0.run() = None;
    }
}

impl Copier {
    pub fn new(coolify: Arc<Coolify>, traffic: Arc<traffic::Traffic>, pool: Pool) -> Self {
        Self { coolify, traffic, pool, run: Mutex::new(None) }
    }

    fn run(&self) -> MutexGuard<'_, Option<Run>> {
        self.run.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn update(&self, change: impl FnOnce(&mut Run)) {
        if let Some(run) = self.run().as_mut() {
            change(run);
        }
    }

    async fn client(&self) -> Result<Object, String> {
        self.pool.get().await.map_err(|error| error.to_string())
    }

    /// Starts a run in the background unless one is running.
    pub fn start(self: &Arc<Self>) {
        {
            let mut run = self.run();
            if run.is_some() {
                return;
            }
            *run = Some(Run { started: now(), ..Run::default() });
        }
        let ends = Ends(self.clone());
        tokio::spawn(async move {
            let this = &ends.0;
            // Stored at the start too: a run that a restart cut off shows as unfinished.
            this.save().await;
            if let Err(error) = this.copy().await {
                eprintln!("admin UI: the Coolify copy stopped: {error}");
                this.update(|run| run.error = Some(error));
            }
            this.update(|run| run.finished = Some(now()));
            this.save().await;
        });
    }

    async fn save(&self) {
        let Some(run) = self.run().clone() else { return };
        let written = async {
            let client = self.client().await?;
            let value = serde_json::to_value(&run).map_err(|error| error.to_string())?;
            db::put_document(&client, "run", "last", &value).await.map_err(db_message)
        };
        if let Err(error) = written.await {
            eprintln!("admin UI: storing the result of the Coolify copy failed: {error}");
        }
    }

    /// One request to Coolify, after the pause. `Ok(None)`: it failed and was counted; `Err`: it was
    /// one too many.
    async fn ask<T>(
        &self,
        request: impl Future<Output = Result<T, String>>,
    ) -> Result<Option<T>, String> {
        tokio::time::sleep(PAUSE).await;
        let answer = request.await;
        let mut streak = 0;
        self.update(|run| {
            run.requests += 1;
            run.streak = if answer.is_ok() { 0 } else { run.streak + 1 };
            if let Err(error) = &answer {
                run.failures += 1;
                run.error = Some(error.clone());
            }
            streak = run.streak;
        });
        match answer {
            Ok(value) => Ok(Some(value)),
            Err(error) if streak >= GIVE_UP => Err(error),
            Err(_) => Ok(None),
        }
    }

    /// One row; answers whether it is new.
    async fn put(
        &self,
        client: &Object,
        kind: &str,
        id: &str,
        parent: &str,
        data: &Item,
        log: Option<&str>,
    ) -> Result<bool, String> {
        let put = db::put(client, kind, id, parent, &json!(data), log).await.map_err(db_message)?;
        self.update(|run| match put {
            Put::Added => run.added += 1,
            Put::Changed => run.changed += 1,
            Put::Same => {}
        });
        Ok(put == Put::Added)
    }

    async fn gone(
        &self,
        client: &Object,
        kind: &str,
        parent: Option<&str>,
        seen: &[String],
    ) -> Result<(), String> {
        let gone = db::mark_gone(client, kind, parent, seen).await.map_err(db_message)?;
        self.update(|run| run.gone += gone);
        Ok(())
    }

    async fn copy(&self) -> Result<(), String> {
        let data = self.coolify.live(Duration::from_secs(60)).await?;
        let mut asked = false;
        for uuid in data.projects.iter().filter_map(|p| p.item.get("uuid")) {
            asked |= self.environments(uuid).await?;
        }
        for uuid in data.databases.iter().filter_map(|d| d.get("uuid")) {
            asked |= self.backups(uuid).await?;
        }
        if asked {
            // Puts the answers above into the stored inventory, which the pages draw from.
            self.coolify.live(Duration::ZERO).await?;
        }
        self.resources(&data).await?;
        let web = web_uuids(&data);
        for days in traffic::RANGES {
            self.traffic.get_now(&web, days);
        }
        self.update(|run| run.applications = data.applications.len());
        for uuid in data.applications.iter().filter_map(|a| a.get("uuid")) {
            if is_resource_uuid(uuid) {
                let names = self.settings(uuid).await?;
                self.history(uuid, &names).await?;
            }
            self.update(|run| run.done += 1);
        }
        Ok(())
    }

    async fn resources(&self, data: &Data) -> Result<(), String> {
        let client = self.client().await?;
        let projects: Vec<Item> = data.projects.iter().map(|p| p.item.clone()).collect();
        for (kind, items) in [
            ("project", &projects),
            ("application", &data.applications),
            ("database", &data.databases),
            ("service", &data.services),
        ] {
            let mut seen = Vec::new();
            for item in items {
                let Some(uuid) = item.get("uuid") else { continue };
                self.put(&client, kind, uuid, "", item, None).await?;
                seen.push(uuid.clone());
            }
            // An empty list is more likely a token of another team than everything deleted at once,
            // and a full one was cut.
            if !seen.is_empty() && items.len() < coolify::MAX_ITEMS {
                self.gone(&client, kind, None, &seen).await?;
            }
        }
        Ok(())
    }

    async fn environments(&self, project: &str) -> Result<bool, String> {
        let asked = self.coolify.environments_stale(project);
        if asked && self.ask(self.coolify.fetch_environments(project)).await?.is_none() {
            return Ok(false);
        }
        let client = self.client().await?;
        let mut seen = Vec::new();
        for item in self.coolify.environments(project) {
            let Some(id) = item.get("id") else { continue };
            self.put(&client, "environment", id, project, &item, None).await?;
            seen.push(id.clone());
        }
        self.gone(&client, "environment", Some(project), &seen).await?;
        Ok(asked)
    }

    async fn backups(&self, database: &str) -> Result<bool, String> {
        let asked = self.coolify.schedules_stale(database);
        if asked && self.ask(self.coolify.fetch_backups(database)).await?.is_none() {
            return Ok(false);
        }
        let client = self.client().await?;
        let mut seen = Vec::new();
        let mut whole = true;
        for (schedule, runs) in self.coolify.schedules(database) {
            whole &= runs.len() < coolify::MAX_ITEMS;
            for mut item in runs {
                let Some(uuid) = item.get("uuid").cloned() else { continue };
                if let Some(schedule) = schedule.get("uuid") {
                    item.insert("schedule", schedule.clone());
                }
                self.put(&client, "backup_run", &uuid, database, &item, None).await?;
                seen.push(uuid);
            }
        }
        if whole {
            self.gone(&client, "backup_run", Some(database), &seen).await?;
        }
        Ok(asked)
    }

    /// Whether a push deploys, and the names (never the values) of the variables. Answers the names.
    async fn settings(&self, uuid: &str) -> Result<Vec<String>, String> {
        let stored = |kind: &'static str| async move {
            let client = self.client().await?;
            db::document(&client, kind, uuid).await.map_err(db_message)
        };
        let fresh = |found: &Option<(Value, f64)>| {
            found.as_ref().is_some_and(|(_, age)| *age < SETTINGS_SECS)
        };
        if !fresh(&stored("settings").await?)
            && let Some(auto) = self.ask(appinfo::auto_deploy(&self.coolify, uuid)).await?
        {
            let value = json!({ "auto_deploy": auto });
            let client = self.client().await?;
            db::put_document(&client, "settings", uuid, &value).await.map_err(db_message)?;
        }
        let known = stored("variables").await?;
        if !fresh(&known)
            && let Some(found) = self.ask(appinfo::variables(&self.coolify, uuid)).await?
        {
            let client = self.client().await?;
            db::put_document(&client, "variables", uuid, &json!(found))
                .await
                .map_err(db_message)?;
            return Ok(found.into_keys().collect());
        }
        let known = known.and_then(|(value, _)| value.as_object().cloned()).unwrap_or_default();
        Ok(known.into_iter().map(|(name, _)| name).collect())
    }

    /// The deployments of an application, newest first, until the rest is known to be stored.
    async fn history(&self, uuid: &str, names: &[String]) -> Result<(), String> {
        let mut seen: Vec<String> = Vec::new();
        let mut skip = 0;
        loop {
            let path = format!("/deployments/applications/{uuid}?skip={skip}&take={TAKE}");
            let Some(raw) = self.ask(self.coolify.get_json(&path)).await? else { return Ok(()) };
            let (Some(count), Some(list)) = (raw["count"].as_u64(), raw["deployments"].as_array())
            else {
                self.update(|run| {
                    run.failures += 1;
                    run.error = Some("Coolify sent an unexpected answer".to_owned());
                });
                return Ok(());
            };
            let client = self.client().await?;
            // The key is there only for a token that may read logs.
            let logs = list.iter().any(|one| one.get("logs").is_some());
            let mut all_new = true;
            for one in list {
                let mut item = appinfo::deployment(one);
                let Some(id) = item.get("id").cloned() else { continue };
                if let Some(message) = item.get_mut("message") {
                    *message = scrub::text(message, names);
                }
                let log = one
                    .get("logs")
                    .map(|raw| scrub::build_log(raw.as_str().unwrap_or_default(), names));
                all_new &=
                    self.put(&client, "deployment", &id, uuid, &item, log.as_deref()).await?;
                seen.push(id);
            }
            skip += TAKE;
            if list.is_empty() || skip >= count {
                return self.gone(&client, "deployment", Some(uuid), &seen).await;
            }
            let (stored, open) =
                db::unsettled(&client, uuid, &seen, &FINAL, logs).await.map_err(db_message)?;
            let complete = u64::try_from(stored).ok() == Some(count) && open == 0 && !all_new;
            if complete || skip >= appinfo::MAX_SKIP {
                return Ok(());
            }
        }
    }

    /// The copy's part of the Coolify page.
    pub async fn panel(&self, csrf: Option<&str>) -> String {
        let running = self.run().clone();
        let stored = async {
            let client = self.client().await?;
            let last = db::document(&client, "run", "last").await.map_err(db_message)?;
            Ok::<_, String>((last, db::counts(&client).await.map_err(db_message)?))
        };
        let (last, counts) = stored.await.unwrap_or_else(|error| {
            eprintln!("admin UI: reading the Coolify copy failed: {error}");
            (None, Vec::new())
        });
        let is_running = running.is_some();
        let run = running.or_else(|| last.and_then(|(raw, _)| serde_json::from_value(raw).ok()));
        draw_panel(run.as_ref(), is_running, &counts, csrf, now())
    }

    /// One stored document for a page; a database failure is logged and shows as "nothing stored".
    async fn document(&self, kind: &str, id: &str) -> Option<(Value, f64)> {
        let client = logged(self.client().await)?;
        logged(db::document(&client, kind, id).await.map_err(db_message))?
    }

    /// " (son kopya 3 saat önce)" for the notes of pages that draw from the copy.
    pub async fn age(&self) -> String {
        self.document("run", "last").await.map_or(String::new(), |(_, age)| {
            format!(" (son kopya {} önce)", span(age.max(0.0) as i64))
        })
    }

    /// A page of the stored history; `None` when nothing is stored for this application.
    pub async fn stored_history(&self, uuid: &str, skip: u64) -> Option<History> {
        let (skip, take) = (i64::try_from(skip).ok()?, i64::try_from(appinfo::PAGE).ok()?);
        let client = logged(self.client().await)?;
        let (count, rows) =
            logged(db::history(&client, uuid, skip, take).await.map_err(db_message))?;
        let deployments = rows.iter().map(|(raw, gone)| {
            let mut item = kept(raw, coolify::HISTORY);
            item.extend(raw["message"].as_str().map(|text| ("message", text.to_owned())));
            if *gone {
                item.insert("gone", "true".to_owned());
            }
            item
        });
        let deployments = deployments.collect();
        (count > 0).then(|| History { count: count.unsigned_abs(), deployments })
    }

    /// The stored history follows Coolify within seconds (`import_logs.rs`).
    pub async fn following(&self) -> bool {
        self.document("run", db::FOLLOWER).await.is_some_and(|(_, age)| age < FOLLOWER_SECS)
    }

    pub async fn stored_auto_deploy(&self, uuid: &str) -> Option<Option<bool>> {
        self.document("settings", uuid).await.map(|(raw, _)| raw["auto_deploy"].as_bool())
    }

    pub async fn stored_variables(&self, uuid: &str) -> Option<BTreeMap<String, Variable>> {
        serde_json::from_value(self.document("variables", uuid).await?.0).ok()
    }

    /// Gives every deployment whose build log is stored the address of its page.
    pub async fn link_logs(&self, uuid: &str, history: &mut History) {
        let ids: Vec<String> =
            history.deployments.iter().filter_map(|d| d.get("id").cloned()).collect();
        let Some(client) = logged(self.client().await) else { return };
        let found = logged(db::with_log(&client, &ids).await.map_err(db_message));
        let with_log = found.unwrap_or_default();
        for item in &mut history.deployments {
            if let Some(id) = item.get("id").filter(|id| with_log.contains(id)) {
                let href = format!("/workloads/coolify/{uuid}/deployments/{id}");
                item.insert("log", href);
            }
        }
    }

    /// The inventory with a resource Coolify no longer has, when this uuid is one.
    pub async fn with_gone(&self, data: &Data, uuid: &str) -> Option<Data> {
        let client = logged(self.client().await)?;
        let found = logged(db::gone_resource(&client, uuid).await.map_err(db_message))?;
        let (kind, raw) = found?;
        let mut data = data.clone();
        match kind.as_str() {
            "application" => data.applications.push(kept(&raw, coolify::APPLICATION)),
            "database" => data.databases.push(kept(&raw, coolify::DATABASE)),
            _ => data.services.push(kept(&raw, coolify::SERVICE)),
        }
        Some(data)
    }
}

fn logged<T>(found: Result<T, String>) -> Option<T> {
    found.inspect_err(|error| eprintln!("admin UI: reading the Coolify copy failed: {error}")).ok()
}

const KINDS: [(&str, &str); 7] = [
    ("project", "proje"),
    ("application", "uygulama"),
    ("database", "veritabanı"),
    ("service", "hizmet"),
    ("deployment", "yayın"),
    ("backup_run", "yedek kaydı"),
    ("traffic", "istek raporu"),
];

fn draw_panel(
    run: Option<&Run>,
    running: bool,
    counts: &[(String, i64, i64, i64)],
    csrf: Option<&str>,
    now: i64,
) -> String {
    let mut rows = Vec::new();
    let mut parts = Vec::new();
    let (mut gone, mut logs) = (0, 0);
    for (kind, word) in KINDS {
        if let Some((_, count, lost, logged)) = counts.iter().find(|c| c.0 == kind) {
            parts.push(format!("{count} {word}"));
            gone += lost;
            logs += logged;
        }
    }
    if !parts.is_empty() {
        rows.push(("Saklanan", parts.join(", ")));
        rows.push(("Derleme kaydı", format!("{logs} yayın için var")));
        rows.push(("Coolify'dan silinmiş", format!("{gone} kayıt, kopyada duruyor")));
    }
    if let Some(run) = run {
        let state = match run.finished {
            None if running => {
                format!("Sürüyor: {}/{} uygulama", run.done, run.applications)
            }
            // `error` alone is a single failed request; a run that stopped has not done them all.
            Some(_) if run.error.is_some() && run.done < run.applications.max(1) => {
                "Durdu, bir sonraki kopyalama kaldığı yerden sürdürür".to_owned()
            }
            Some(end) => format!("Bitti, {} sürdü", span(end - run.started)),
            None => "Yarıda kaldı, bir sonraki kopyalama kaldığı yerden sürdürür".to_owned(),
        };
        rows.push(("Son kopyalama", state));
        let ago = span((now - run.started).max(0));
        rows.push(("Başlangıç", format!("{} UTC ({ago} önce)", utc_text(run.started))));
        let result = format!(
            "{} istek, {} yeni, {} değişen, {} silinmiş, {} hata",
            run.requests, run.added, run.changed, run.gone, run.failures
        );
        rows.push(("Sonuç", result));
        if let Some(error) = &run.error {
            rows.push(("Son hata", esc(error)));
        }
    }
    let mut html = facts(&rows);
    if running {
        html.push_str("<meta http-equiv=\"refresh\" content=\"5\">");
    } else if let Some(csrf) = csrf {
        html.push_str(&format!(
            "<form method=\"post\" action=\"/coolify/copy\">{}<button>Şimdi kopyala</button></form>",
            csrf_field(csrf)
        ));
    }
    let hint = "Coolify kapandığında sayfalar bu kopyadan çizilir. Değişken değerleri ve parolalar kopyalanmaz.";
    card("Motordaki kopya", hint, &html)
}

/// "Şimdi kopyala": the engine's own table is written, Coolify is only read.
pub async fn start(State(admin): State<Admin>, Extension(me): Extension<Signed>) -> Response {
    let allowed = me.actor.allows(Scope::Write);
    let status = if allowed { StatusCode::SEE_OTHER } else { StatusCode::FORBIDDEN };
    record(&admin.app, &me.actor.name, &Method::POST, "/coolify/copy", status.as_u16()).await;
    if !allowed {
        return (status, "refused").into_response();
    }
    admin.copier.start();
    Redirect::to("/coolify").into_response()
}

/// One stored build log. The scrub cannot catch everything, so this needs the `admin` scope.
pub async fn log_page(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path((uuid, deployment)): Path<(String, String)>,
) -> Result<Response, Response> {
    if !me.actor.allows(Scope::Admin) {
        return Err(not_found(&me));
    }
    let client = admin.app.pool.get().await.map_err(failed)?;
    let Some((log, status)) = db::log(&client, &uuid, &deployment).await.map_err(failed)? else {
        return Err(not_found(&me));
    };
    let body = format!(
        "<p><a href=\"/workloads/coolify/{}?tab=deployments\">&larr; Yayınlar</a></p>\
         <p class=\"note\">Coolify'dan kopyalanan kayıt. Parola ve anahtar gibi görünen yerler *** ile gizlendi.</p>\
         {}",
        esc(&uuid),
        log_box(if FINAL.contains(&status.as_str()) { "" } else { "data-refresh" }, &log)
    );
    Ok(page(&me, "projects", "Derleme kaydı", &body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_interval_is_off_or_not_too_short() {
        assert_eq!(parse_interval("0"), Ok(None));
        assert_eq!(parse_interval(" 60 "), Ok(Some(Duration::from_secs(3600))));
        for bad in ["", "5", "-1", "1h"] {
            assert!(parse_interval(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn the_panel_tells_running_finished_stopped_and_cut_off_apart() {
        let run = Run { started: 1000, applications: 4, done: 2, ..Run::default() };
        let counts = [("deployment".to_owned(), 12, 3, 5)];
        let draw = |run: &Run, running| draw_panel(Some(run), running, &counts, Some("c"), 4600);
        let live = draw(&run, true);
        assert!(live.contains("Sürüyor: 2/4") && !live.contains("<form"));
        assert!(live.contains("12 yayın") && live.contains("5 yayın için var"));
        assert!(draw(&run, false).contains("Yarıda kaldı"));
        let stopped = Run { finished: Some(1100), error: Some("<x>".into()), ..run.clone() };
        let html = draw(&stopped, false);
        assert!(html.contains("Durdu") && html.contains("&lt;x&gt;") && html.contains("<form"));
        let done = Run { done: 4, ..stopped };
        assert!(draw(&done, false).contains("Bitti, 100 sn sürdü"));
        assert!(!draw_panel(None, false, &[], None, 0).contains("<form"));
    }
}
