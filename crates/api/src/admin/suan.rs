// SPDX-License-Identifier: FSL-1.1-ALv2
//! "Şu an": only what is wrong, most serious first, one sentence and one button each; when nothing
//! is, a calm line and a few numbers. [`gather`] reads what the database, `df` and the Coolify
//! cache already hold; [`find`] decides, with no I/O. Stopped by hand is never a problem.

use super::coolify::{Data, Fetched};
use super::inventory::span;
use super::ops_view::Can;
use super::pages::esc;
use super::ui::{dot, empty, facts};
use super::verify::parse_utc;
use super::{Admin, Signed, explain, failed, ops_routes, page as shell};
use axum::extract::{Extension, State};
use axum::response::Response;
use contract::events::{self, Burst, Instance};
use contract::host::{Container, Kind};
use contract::model::Workload;
use contract::{backups, offsite, store};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fmt::Write;

/// A release under way for longer than this is called stuck (a whole build may take 30 minutes).
const STUCK_SECONDS: i64 = 30 * 60;
/// A container sample or host snapshot older than this says nothing about now.
const FRESH_SECONDS: i64 = 180;
/// Restarts within [`LOOP_SECONDS`] of the last one that make a loop.
const LOOP_COUNT: i32 = 3;
const LOOP_SECONDS: i64 = 15 * 60;
const OOM_SECONDS: i64 = 24 * 3600;
const DISK_WARN: u64 = 80;
const DISK_BAD: u64 = 90;

/// Smaller is more serious.
pub mod rank {
    pub const ENGINE: u8 = 1;
    pub const DOWN: u8 = 2;
    pub const DISK_FULL: u8 = 3;
    pub const OOM: u8 = 4;
    pub const DEPLOY: u8 = 5;
    pub const BACKUP: u8 = 6;
    pub const STUCK: u8 = 7;
    pub const DISK: u8 = 8;
    pub const COOLIFY: u8 = 9;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub rank: u8,
    pub since: Option<i64>,
    /// Plain text; escaped when drawn.
    pub text: String,
    pub button: &'static str,
    pub href: String,
    /// Coolify resource uuid, to name the customer.
    pub resource: Option<String>,
}

pub struct Deployed {
    pub release: i64,
    pub what: String,
    pub at: Option<i64>,
}

#[derive(Default)]
pub struct Input {
    /// `checks` of `/v1/status`.
    pub checks: Value,
    pub workloads: Vec<Workload>,
    pub asleep: HashSet<String>,
    /// Releases under way: workload, number, when it was asked for.
    pub under_way: Vec<(String, i64, i64)>,
    pub instances: Vec<Instance>,
    /// The controller wrote `instances` recently.
    pub sampled: bool,
    pub bursts: Vec<Burst>,
    pub failed: HashMap<String, Deployed>,
    pub backups: Vec<backups::Problem>,
    /// Backups that do not reach the bucket.
    pub copies: Option<offsite::Failing>,
    /// `(mount, percent used)`.
    pub disks: Vec<(String, u64)>,
    pub coolify_error: Option<String>,
    pub coolify: Option<std::sync::Arc<Data>>,
    /// Coolify applications whose newest copied deployment failed, and when.
    pub coolify_failed: Vec<(String, Option<i64>)>,
    /// Host containers, only when the snapshot is recent.
    pub containers: Vec<Container>,
}

fn problem(
    rank: u8,
    since: Option<i64>,
    text: String,
    button: &'static str,
    href: String,
) -> Problem {
    Problem { rank, since, text, button, href, resource: None }
}

fn engine(input: &Input, out: &mut Vec<Problem>) {
    let ok = |name: &str| input.checks[name]["ok"] != Value::Bool(false);
    let parts = [
        ("database", "Veritabanı"),
        ("schema", "Veritabanı şeması"),
        ("controller", "Yayınları yapan servis (controller)"),
        ("docker", "Docker"),
        ("edge", "Siteleri dışarıya açan servis (edge)"),
    ];
    for (key, name) in parts {
        // Without the controller nobody knows about Docker: one sentence, not two.
        if ok(key) || (key == "docker" && !ok("controller")) {
            continue;
        }
        let text = format!("{name} çalışmıyor ya da yanıt vermiyor.");
        out.push(problem(rank::ENGINE, None, text, "Motor sağlığını aç", "/status".into()));
    }
}

fn workload(input: &Input, w: &Workload, can: Can, now: i64, out: &mut Vec<Problem>) {
    // Stopped by hand (and asleep on purpose) is not a problem.
    if w.replicas == 0 || input.asleep.contains(&w.id) {
        return;
    }
    let id = &w.id;
    let open = format!("/workloads/{id}");
    let logs = format!("/workloads/{id}/logs");
    let under_way = input.under_way.iter().find(|(workload, ..)| workload == id);
    if let Some((_, release, since)) = under_way
        && now - since > STUCK_SECONDS
    {
        let text = format!("{id}: yayın {} sürüyor, takılmış olabilir.", span(now - since));
        let href = format!("{open}/releases/{release}");
        out.push(problem(rank::STUCK, Some(*since), text, "Yayını aç", href));
    }
    if let Some(found) = input.failed.get(id) {
        let still =
            if w.current_release.is_some() { " Site eski sürümle çalışıyor." } else { "" };
        let text = format!("{id}: son yayın başarısız. {}{still}", found.what);
        let href = format!("{open}/releases/{}", found.release);
        out.push(problem(rank::DEPLOY, found.at, text, "Nedenini gör", href));
    }
    let burst = |kind: &str, within: i64| {
        input
            .bursts
            .iter()
            .find(|b| b.workload == *id && b.kind == kind && now - b.last_at <= within)
    };
    if let Some(oom) = burst("oom", OOM_SECONDS) {
        let times = if oom.count > 1 { format!(" ({} kez)", oom.count) } else { String::new() };
        let text = format!("{id} bellek sınırını aştığı için öldürüldü{times}.");
        let (button, href) = if can.write {
            ("Bellek sınırını artır", format!("{open}/edit"))
        } else {
            ("İncele", format!("{open}/events"))
        };
        out.push(problem(rank::OOM, Some(oom.first_at), text, button, href));
    }
    let Some(live) = w.current_release else { return };
    if !input.sampled {
        return;
    }
    // Engine containers are `engine-<id>-r<release>`; only the live release speaks for the app.
    let own: Vec<&Instance> = input
        .instances
        .iter()
        .filter(|i| i.workload == *id)
        .filter(|i| w.spec.compose.is_some() || i.name.ends_with(&format!("-r{live}")))
        .collect();
    let looping = own.iter().find(|i| i.state == "restarting");
    let crashes = burst("crash", LOOP_SECONDS)
        .filter(|b| b.count >= LOOP_COUNT && under_way.is_none() && !w.last_deploy_failed);
    if looping.is_some() || crashes.is_some() {
        let times =
            crashes.map_or_else(String::new, |b| format!(" ({} kez yeniden başladı)", b.count));
        let text = format!("{id} sürekli çöküp yeniden başlıyor{times}.");
        let since = crashes.map(|b| b.first_at).or(looping.map(|i| i.since));
        out.push(problem(rank::DOWN, since, text, "Çalışma kaydına bak", logs));
    } else if under_way.is_none() && !own.iter().any(|i| i.state == "running") {
        let since = own.iter().map(|i| i.since).max();
        let text = format!("{id} çalışmıyor.");
        out.push(problem(rank::DOWN, since, text, "Uygulamayı aç", open));
    } else if let Some(sick) = own.iter().find(|i| i.health.as_deref() == Some("unhealthy")) {
        let text = format!("{id} açık ama sağlık kontrolünden geçmiyor.");
        out.push(problem(rank::DOWN, Some(sick.since), text, "Çalışma kaydına bak", logs));
    }
}

/// What a Coolify status such as `running:unhealthy` says is wrong. `exited` alone may be a stop
/// by hand, so it says nothing.
fn coolify_trouble(status: &str) -> Option<&'static str> {
    let (word, health) = status.split_once(':').unwrap_or((status, ""));
    match (word, health) {
        ("restarting", _) => Some("sürekli yeniden başlıyor"),
        ("degraded", _) => Some("bir parçası çalışmıyor"),
        ("running", "unhealthy") => Some("açık ama sağlıksız"),
        _ => None,
    }
}

fn coolify(input: &Input, out: &mut Vec<Problem>) {
    if input.coolify_error.is_some() {
        let text = "Coolify yanıt vermiyor; oradaki uygulamaların durumu güncel olmayabilir.";
        out.push(problem(
            rank::COOLIFY,
            None,
            text.into(),
            "Coolify kayıtlarına bak",
            "/coolify".into(),
        ));
    }
    let mut named = HashSet::new();
    if let Some(data) = &input.coolify {
        for item in data.applications.iter().chain(&data.databases).chain(&data.services) {
            let Some(uuid) = item.get("uuid") else { continue };
            let name = item.get("name").unwrap_or(uuid);
            let href = format!("/workloads/coolify/{uuid}");
            if let Some(what) = coolify_trouble(item.get("status").map_or("", String::as_str)) {
                let text = format!("{name} (Coolify) {what}.");
                let mut found = problem(rank::DOWN, None, text, "Uygulamayı aç", href.clone());
                found.resource = Some(uuid.clone());
                out.push(found);
                named.insert(uuid.clone());
            }
            if let Some((_, at)) = input.coolify_failed.iter().find(|(app, _)| app == uuid) {
                let text = format!("{name} (Coolify): son yayın başarısız.");
                let href = format!("{href}?tab=deployments");
                let mut found = problem(rank::DEPLOY, *at, text, "Yayınları aç", href);
                found.resource = Some(uuid.clone());
                out.push(found);
            }
        }
    }
    // Containers on the host that are not the engine's and not already named above.
    for c in input.containers.iter().filter(|c| c.kind != Kind::Engine) {
        if c.resource_uuid.as_ref().is_some_and(|uuid| named.contains(uuid)) {
            continue;
        }
        let what = if c.state == "restarting" {
            "sürekli yeniden başlıyor"
        } else if c.health.as_deref() == Some("unhealthy") {
            "açık ama sağlıksız"
        } else {
            continue;
        };
        let since = c.started_at.as_deref().and_then(parse_utc);
        let text = format!("{} {what}.", c.name);
        let mut found =
            problem(rank::DOWN, since, text, "Konteyneri aç", format!("/host/c/{}", c.id));
        found.resource.clone_from(&c.resource_uuid);
        out.push(found);
    }
}

/// Every problem, most serious first; within one kind the longest standing first.
pub fn find(input: &Input, can: Can, now: i64) -> Vec<Problem> {
    let mut out = Vec::new();
    engine(input, &mut out);
    if !input.sampled
        && input.checks["controller"]["ok"] == Value::Bool(true)
        && input.workloads.iter().any(|w| w.replicas > 0)
    {
        let text = "Uygulamaların çalışıp çalışmadığı okunamıyor.".to_owned();
        out.push(problem(rank::ENGINE, None, text, "Motor sağlığını aç", "/status".into()));
    }
    for w in &input.workloads {
        workload(input, w, can, now, &mut out);
    }
    for late in &input.backups {
        let id = &late.workload;
        let text = if late.kind == "detached" {
            format!("{id}: geri yükleme yarıda kaldı, veritabanı ağa bağlanamıyor.")
        } else if late.kind == "failed" {
            format!("{id}: son yedek alınamadı.")
        } else {
            format!("{id}: yedek gecikti.")
        };
        // Since the last good copy: that is what would be lost.
        let since = late.last_good_at.as_deref().and_then(parse_utc);
        let href = format!("/workloads/{id}?tab=backups");
        out.push(problem(rank::BACKUP, since, text, "Yedekleri aç", href));
    }
    if let Some(failing) = &input.copies {
        let text = format!(
            "{} uygulamanın son yedeği uzağa kopyalanamadı: {}",
            failing.count, failing.error
        );
        let href = "/settings/backup-target".into();
        out.push(problem(rank::BACKUP, None, text, "Yedek hedefini aç", href));
    }
    for (mount, percent) in input.disks.iter().filter(|(_, percent)| *percent >= DISK_WARN) {
        let name = if mount == "/" { "Sunucu diski" } else { "Docker diski" };
        let level = if *percent >= DISK_BAD { rank::DISK_FULL } else { rank::DISK };
        let text = format!("{name} %{percent} dolu.");
        out.push(problem(level, None, text, "Yer aç", "/server#disk".into()));
    }
    coolify(input, &mut out);
    out.sort_by(|a, b| {
        (a.rank, a.since.unwrap_or(i64::MAX), &a.text).cmp(&(
            b.rank,
            b.since.unwrap_or(i64::MAX),
            &b.text,
        ))
    });
    out
}

/// Reads everything [`find`] looks at. `disks` is what `now::disks` measured. `look` also asks
/// the controller for a fresh host snapshot; the menu badge does not, so that no open tab keeps
/// the controller collecting.
pub async fn gather(admin: &Admin, disks: &[Value], look: bool) -> Result<(Input, bool), Response> {
    let (_, axum::Json(status)) = crate::status::status(State(admin.app.clone())).await;
    let mut input = Input { checks: status["checks"].clone(), ..Input::default() };
    input.disks = disks
        .iter()
        .filter_map(|d| Some((d["mount"].as_str()?.to_owned(), d["percent"].as_u64()?)))
        .collect();
    let client = admin.app.pool.get().await.map_err(failed)?;
    input.workloads = store::list_applications(&client).await.map_err(failed)?;
    input.asleep = store::sleep_states(&client)
        .await
        .map_err(failed)?
        .into_iter()
        .filter(|s| s.asleep)
        .map(|s| s.id)
        .collect();
    let rows = client
        .query(
            "SELECT workload_id, id, extract(epoch FROM created_at)::bigint FROM engine.releases
             WHERE kind = 'normal' AND status IN ('queued', 'building', 'built', 'deploying')",
            &[],
        )
        .await
        .map_err(failed)?;
    input.under_way = rows.iter().map(|r| (r.get(0), r.get(1), r.get(2))).collect();
    input.instances = events::instances(&client).await.map_err(failed)?;
    input.sampled = client
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM engine.heartbeats WHERE component = 'sampler'
                 AND seen_at > now() - make_interval(secs => $1))",
            &[&(FRESH_SECONDS as f64)],
        )
        .await
        .map_err(failed)?
        .get(0);
    input.bursts = events::bursts(&client, None, OOM_SECONDS, 500).await.map_err(failed)?;
    for w in input.workloads.iter().filter(|w| w.last_deploy_failed && w.replicas > 0) {
        let releases = store::list_releases(&client, &w.id, 5).await.map_err(failed)?;
        let Some(newest) = releases.iter().find(|r| r.status != "cancelled") else { continue };
        let Some(full) = store::get_release(&client, &w.id, newest.id).await.map_err(failed)?
        else {
            continue;
        };
        let found = explain::explain(full.error.as_deref(), full.log.as_deref().unwrap_or(""));
        let at = full.finished_at.as_deref().and_then(parse_utc);
        let deployed = Deployed { release: full.id, what: found.what.to_owned(), at };
        input.failed.insert(w.id.clone(), deployed);
    }
    input.backups = backups::problems(&client).await.map_err(failed)?;
    input.copies = offsite::failing(&client).await.map_err(failed)?;
    // The copy of Coolify's history: as old as the last "Şimdi kopyala".
    let rows = client
        .query(
            "SELECT parent, at FROM (
                 SELECT DISTINCT ON (parent) parent, data ->> 'status' AS status,
                        data ->> 'created_at' AS at
                 FROM engine.admin_copy WHERE kind = 'deployment' AND gone_at IS NULL
                 ORDER BY parent, data ->> 'created_at' DESC, id DESC) newest
             WHERE status = 'failed'",
            &[],
        )
        .await
        .map_err(failed)?;
    input.coolify_failed = rows
        .iter()
        .map(|r| (r.get(0), r.get::<_, Option<String>>(1).as_deref().and_then(parse_utc)))
        .collect();
    let (snapshot, age) = if look {
        super::host_routes::current(admin).await?
    } else {
        contract::host::snapshot_get(&client).await.map_err(failed)?
    };
    drop(client);
    if age.is_some_and(|age| age < FRESH_SECONDS as f64) {
        input.containers = snapshot.containers;
    }
    let mut waiting = false;
    if admin.coolify.enabled() {
        let found = admin.coolify.get_now(false).await;
        match &found {
            Fetched::Failed(error, _) => input.coolify_error = Some(error.clone()),
            Fetched::Loading => waiting = true,
            _ => {}
        }
        input.coolify = super::host_routes::coolify_data(&found);
    }
    Ok((input, waiting))
}

/// The number on the menu entry.
pub async fn count(admin: &Admin, disks: &[Value]) -> Result<usize, Response> {
    let (input, _) = gather(admin, disks, false).await?;
    let can = Can { deploy: false, write: false };
    Ok(find(&input, can, super::inventory_routes::now()).len())
}

/// The calm numbers: apps running, last deploy, last backup.
pub struct Numbers {
    pub running: usize,
    pub deploy: Option<(String, i64)>,
    pub backup: Option<(String, i64)>,
}

fn running(input: &Input) -> usize {
    let engine =
        input.workloads.iter().filter(|w| w.replicas > 0 && w.current_release.is_some()).count();
    let coolify = input.coolify.as_ref().map_or(0, |data| {
        data.applications
            .iter()
            .filter(|a| a.get("status").is_some_and(|s| s.starts_with("running")))
            .count()
    });
    engine + coolify
}

pub fn render(problems: &[Problem], numbers: &Numbers, waiting: bool, now: i64) -> String {
    let every = if waiting { 5000 } else { 30000 };
    let mut out = format!("<div data-follow=\"suan\" data-busy data-every=\"{every}\">");
    if problems.is_empty() {
        if waiting {
            out.push_str(&empty("Coolify okunuyor, birkaç saniye sonra sonuç burada."));
        } else {
            out.push_str(&format!("<p>{}</p>", dot("ok", "Her şey yolunda")));
        }
        let line = |found: &Option<(String, i64)>| {
            found.as_ref().map_or("henüz yok".to_owned(), |(id, at)| {
                format!("{} önce \u{b7} {}", span((now - at).max(0)), esc(id))
            })
        };
        out.push_str(&facts(&[
            ("Çalışan uygulama", numbers.running.to_string()),
            ("Son yayın", line(&numbers.deploy)),
            ("Son yedek", line(&numbers.backup)),
        ]));
    } else {
        let _ =
            write!(out, "<p class=\"hint\">{} sorun, en önemlisi en üstte.</p>", problems.len());
        out.push_str("<ul class=\"rows suan\">");
        for p in problems {
            let class = if p.rank <= rank::DEPLOY { "bad" } else { "warn" };
            let since = p.since.map_or_else(String::new, |at| {
                format!("<small>{} beri</small>", since_words(now - at))
            });
            let _ = write!(
                out,
                "<li class=\"{class}\"><span class=\"grow\">{}{since}</span>\
                 <a class=\"btn\" href=\"{}\">{}</a></li>",
                esc(&p.text),
                esc(&p.href),
                p.button
            );
        }
        out.push_str("</ul>");
    }
    out.push_str("</div>");
    out.push_str(super::publish::FOLLOW_SCRIPT);
    out
}

/// "3 saatten", to be followed by "beri".
fn since_words(secs: i64) -> String {
    let secs = secs.max(0);
    let (n, word) = match secs {
        0..=119 => (secs, "saniyeden"),
        120..=7199 => (secs / 60, "dakikadan"),
        7200..=172_799 => (secs / 3600, "saatten"),
        _ => (secs / 86_400, "günden"),
    };
    format!("{n} {word}")
}

pub async fn page(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
) -> Result<Response, Response> {
    let disks = super::now::disks().await;
    let (input, waiting) = gather(&admin, &disks, true).await?;
    let now = super::inventory_routes::now();
    let mut problems = find(&input, ops_routes::can(&me), now);
    let uuids: Vec<String> = problems.iter().filter_map(|p| p.resource.clone()).collect();
    if !uuids.is_empty() {
        let owners = admin.owners.resolve(&uuids).await.owners;
        for p in &mut problems {
            if let Some(owner) = p.resource.as_ref().and_then(|uuid| owners.get(uuid))
                && !owner.customer.is_empty()
            {
                let who = if owner.email.is_empty() { &owner.customer } else { &owner.email };
                let _ = write!(p.text, " Müşteri: {who}, proje: {}.", owner.project);
            }
        }
    }
    let client = admin.app.pool.get().await.map_err(failed)?;
    let newest = async |sql: &str| {
        let row = client.query_opt(sql, &[]).await.map_err(failed)?;
        Ok::<_, Response>(row.map(|r| (r.get::<_, String>(0), r.get::<_, i64>(1))))
    };
    let numbers = Numbers {
        running: running(&input),
        deploy: newest(
            "SELECT workload_id, extract(epoch FROM finished_at)::bigint FROM engine.releases
             WHERE kind = 'normal' AND status IN ('live', 'superseded') AND finished_at IS NOT NULL
             ORDER BY finished_at DESC LIMIT 1",
        )
        .await?,
        backup: newest(
            "SELECT workload_id, extract(epoch FROM finished_at)::bigint FROM engine.database_backups
             WHERE status = 'succeeded' ORDER BY id DESC LIMIT 1",
        )
        .await?,
    };
    let (moved, notes, _) = super::moving::read(&admin, &input.workloads).await;
    let mut body = super::moving::summary(&moved, &notes);
    body.push_str(&render(&problems, &numbers, waiting, now));
    Ok(shell(&me, "suan", "Şu an", &body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use contract::model::Spec;
    use serde_json::json;

    const NOW: i64 = 1_000_000;
    const ALL: Can = Can { deploy: true, write: true };

    fn app(id: &str) -> Workload {
        Workload {
            id: id.into(),
            uid: String::new(),
            image: String::new(),
            replicas: 1,
            node_id: None,
            port: None,
            hosts: vec![],
            spec: Spec::default(),
            source: None,
            generation: 1,
            observed_generation: 1,
            current_release: Some(3),
            last_deploy_failed: false,
        }
    }

    fn up(id: &str, state: &str) -> Instance {
        Instance {
            id: id.into(),
            workload: id.into(),
            name: format!("engine-{id}-r3"),
            state: state.into(),
            since: NOW - 600,
            ..Instance::default()
        }
    }

    fn healthy() -> Input {
        let ok = json!({"ok": true});
        Input {
            checks: json!({"database": ok, "schema": ok, "docker": ok, "controller": ok, "edge": ok}),
            workloads: vec![app("shop")],
            instances: vec![up("shop", "running")],
            sampled: true,
            ..Input::default()
        }
    }

    #[test]
    fn all_well_shows_the_numbers_and_no_row() {
        let mut input = healthy();
        // Stopped by hand, asleep, an exited Coolify app and a disk below the level: no problem.
        let mut stopped = app("old");
        stopped.replicas = 0;
        stopped.last_deploy_failed = true;
        input.workloads.push(stopped);
        input.workloads.push(app("nap"));
        input.asleep.insert("nap".into());
        input.disks = vec![("/".into(), 79)];
        assert_eq!(find(&input, ALL, NOW), []);
        let numbers =
            Numbers { running: 1, deploy: Some(("<shop>".into(), NOW - 7200)), backup: None };
        let html = render(&[], &numbers, false, NOW);
        assert!(html.contains("Her şey yolunda") && html.contains("2 saat önce"), "{html}");
        assert!(html.contains("&lt;shop&gt;") && html.contains("henüz yok"));
        assert!(!render(&[], &numbers, true, NOW).contains("Her şey yolunda"));
    }

    #[test]
    fn the_most_serious_comes_first_and_the_oldest_first_within_a_kind() {
        let mut input = healthy();
        input.workloads = ["a", "b", "c", "d"].map(app).to_vec();
        input.instances =
            vec![up("a", "exited"), up("b", "restarting"), up("c", "running"), up("d", "running")];
        input.instances[1].since = NOW - 5000;
        input.failed.insert(
            "c".into(),
            Deployed { release: 7, what: "Bellek yetmedi.".into(), at: Some(NOW - 60) },
        );
        input.under_way = vec![("d".into(), 9, NOW - STUCK_SECONDS - 1)];
        input.disks = vec![("/".into(), 95), ("/var/lib/docker".into(), 85)];
        input.coolify_error = Some("x".into());
        input.backups = vec![backups::Problem {
            workload: "c".into(),
            kind: "stale",
            error: None,
            last_good_at: None,
        }];
        let found = find(&input, ALL, NOW);
        let ranks: Vec<u8> = found.iter().map(|p| p.rank).collect();
        assert_eq!(ranks, [2, 2, 3, 5, 6, 7, 8, 9], "{found:?}");
        assert!(found[0].text.starts_with("b ") && found[1].text == "a çalışmıyor.");
        assert_eq!(found[3].href, "/workloads/c/releases/7");
        input.checks["controller"] = json!({"ok": false});
        input.checks["docker"] = json!({"ok": false});
        let found = find(&input, ALL, NOW);
        assert_eq!(found.iter().filter(|p| p.rank == rank::ENGINE).count(), 1);
    }

    #[test]
    fn a_crash_loop_is_one_problem_with_its_count_and_read_scope_gets_no_edit_link() {
        let mut input = healthy();
        input.instances = vec![up("shop", "running")];
        let burst = |kind: &str, count| Burst {
            workload: "shop".into(),
            kind: kind.into(),
            first_at: NOW - 900,
            last_at: NOW - 30,
            count,
            exit_code: Some(1),
        };
        input.bursts = vec![burst("crash", 2)];
        assert_eq!(find(&input, ALL, NOW), []);
        input.bursts = vec![burst("crash", 18), burst("oom", 4)];
        let found = find(&input, ALL, NOW);
        assert_eq!(found.len(), 2);
        assert!(found[0].text.contains("18 kez yeniden başladı"));
        assert_eq!(
            (found[1].button, found[1].href.as_str()),
            ("Bellek sınırını artır", "/workloads/shop/edit")
        );
        let read = find(&input, Can { deploy: false, write: false }, NOW);
        assert!(read.iter().all(|p| !p.href.ends_with("/edit")));
    }

    #[test]
    fn coolify_and_host_containers_count_only_when_something_is_wrong() {
        assert!(
            coolify_trouble("exited:unhealthy").is_none()
                && coolify_trouble("running:healthy").is_none()
        );
        assert!(coolify_trouble("restarting:unknown").is_some());
        let mut input = healthy();
        let container = |name: &str, state: &str| Container {
            id: "0123456789ab".into(),
            name: name.into(),
            image: String::new(),
            kind: Kind::System,
            resource_uuid: None,
            networks: vec![],
            ports: vec![],
            state: state.into(),
            health: None,
            restarts: 0,
            status: String::new(),
            started_at: None,
            cpu_percent: None,
            mem_bytes: None,
            mem_limit: None,
            uses: vec![],
        };
        input.containers = vec![
            container("ok", "running"),
            container("gone", "exited"),
            container("<x>", "restarting"),
        ];
        let found = find(&input, ALL, NOW);
        assert_eq!(found.len(), 1);
        let numbers = Numbers { running: 0, deploy: None, backup: None };
        let html = render(&found, &numbers, false, NOW);
        assert!(html.contains("&lt;x&gt;") && !html.contains("<x>"));
    }
}
