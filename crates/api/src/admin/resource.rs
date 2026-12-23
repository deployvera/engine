// SPDX-License-Identifier: FSL-1.1-ALv2
//! One Coolify application, database or service: breadcrumb, status, domains, the container
//! actions and the tabs (`?tab=`). The action forms are the Host page's (`/host/actions`), so scope,
//! CSRF, typed confirmation, protected names, rate limit and audit are the ones there. "Çalışma
//! kaydı" (`runlog.rs`, `admin` only) is the container output from the server's log collector.

use super::appinfo;
use super::control::{self, Access, Outcome};
use super::coolify::{Data, Item};
use super::host::{action_form, age_line, container_facts, megabytes, protected, usage};
use super::host_routes::{RELOAD_WHILE_LOADING, coolify_data, coolify_notes, current};
use super::inventory::domains_of;
use super::inventory_routes::{now, resource_uuids};
use super::owners::Owner;
use super::pages::esc;
use super::runlog::{self, RunQuery};
use super::traffic::{self, Fetched as Traffic, Report, Stat};
use super::ui::{card, crumbs, dialog, dot, empty, facts, icon, links, status_look};
use super::{Admin, Signed, customers, not_found, page};
use crate::access::Scope;
use axum::extract::{Extension, Path, Query, State};
use axum::response::Response;
use contract::host::{Container, Snapshot, is_resource_uuid};
use serde::Deserialize;
use std::fmt::Write;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Deserialize)]
pub struct DetailQuery {
    tab: Option<String>,
    skip: Option<String>,
    #[serde(flatten)]
    run: RunQuery,
}

pub async fn coolify_detail(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(uuid): Path<String>,
    Query(query): Query<DetailQuery>,
) -> Result<Response, Response> {
    if !is_resource_uuid(&uuid) {
        return Err(not_found(&me));
    }
    let found = admin.coolify.get_now(false).await;
    let mut body: String =
        coolify_notes(&found).iter().map(|n| format!("<p class=\"note\">{}</p>", esc(n))).collect();
    let Some(mut data) = coolify_data(&found) else {
        if matches!(found, super::coolify::Fetched::Loading) {
            body.push_str(RELOAD_WHILE_LOADING);
        }
        return Ok(page(&me, "workloads", "Kaynak", &body));
    };
    let copier = &admin.copier;
    // Coolify did not answer (since the start): the copy first, instead of waiting for it again.
    let mut down = data.restored || matches!(found, super::coolify::Fetched::Failed(..));
    if !resource_uuids(&data).contains(&uuid)
        && let Some(more) = copier.with_gone(&data, &uuid).await
    {
        body.push_str(
            "<p class=\"note\">Bu kaynak Coolify'da artık yok; motordaki kopyası gösteriliyor.</p>",
        );
        (data, down) = (std::sync::Arc::new(more), true);
    }
    let (snapshot, snapshot_age) = current(&admin).await?;
    let resolved = admin.owners.resolve(std::slice::from_ref(&uuid)).await;
    let web: Vec<String> = data
        .applications
        .iter()
        .chain(&data.services)
        .filter_map(|item| item.get("uuid").cloned())
        .collect();
    let reports: Vec<(u32, Option<std::sync::Arc<Report>>)> = traffic::RANGES
        .iter()
        .map(|days| match admin.traffic.get_now(&web, *days) {
            Traffic::Ok(report) => (*days, Some(report)),
            _ => (*days, None),
        })
        .collect();
    let refs: Vec<(u32, Option<&Report>)> =
        reports.iter().map(|(d, r)| (*d, r.as_deref())).collect();
    let tab = Tab::parse(query.tab.as_deref());
    if tab == Tab::Logs && !me.actor.allows(Scope::Admin) {
        return Err(not_found(&me));
    }
    let skip = query.skip.and_then(|s| s.parse().ok()).unwrap_or(0).min(appinfo::MAX_SKIP);
    // Only what the open tab shows is asked for, and only for an application.
    let client = &admin.coolify;
    let copied = AtomicBool::new(false);
    // Coolify sends every build log along with its history: megabytes per page.
    let history = |skip| {
        let (copied, uuid) = (&copied, uuid.as_str());
        async move {
            if copier.following().await
                && let Some(found) = copier.stored_history(uuid, skip).await
            {
                return Ok(found);
            }
            let live = || appinfo::history(client, uuid, skip);
            or_copy(down, copied, live, || copier.stored_history(uuid, skip)).await
        }
    };
    let is_app = data.applications.iter().any(|a| a.get("uuid") == Some(&uuid));
    // Only for a uuid the inventory (or the copy, above) knows.
    let mut asked = if tab == Tab::Logs && resource_uuids(&data).contains(&uuid) {
        let names = match copier.stored_variables(&uuid).await {
            Some(found) => Some(found),
            None if is_app && !down => appinfo::variables(client, &uuid).await.ok(),
            None => None,
        };
        let names: Vec<String> = names.unwrap_or_default().into_keys().collect();
        let keep = [("tab", "logs")];
        let mut html = String::new();
        if is_app {
            html.push_str("<p><a href=\"?tab=deployments\">Derleme kayıtları &rarr;</a></p>");
        }
        html.push_str(&runlog::section(&admin.app_logs, &uuid, &names, &keep, &query.run).await);
        Asked::Run(html)
    } else if !is_app {
        Asked::Nothing
    } else {
        match tab {
            Tab::General | Tab::Git => {
                let (auto, history) = tokio::join!(
                    or_copy(
                        down,
                        &copied,
                        || appinfo::auto_deploy(client, &uuid),
                        || copier.stored_auto_deploy(&uuid)
                    ),
                    history(0)
                );
                Asked::Git(auto, history)
            }
            Tab::Deployments => Asked::History(history(skip).await, skip),
            Tab::Environment => Asked::Variables(
                or_copy(
                    down,
                    &copied,
                    || appinfo::variables(client, &uuid),
                    || copier.stored_variables(&uuid),
                )
                .await,
            ),
            Tab::Logs | Tab::Containers | Tab::Backups | Tab::Traffic => Asked::Nothing,
        }
    };
    if copied.load(Ordering::Relaxed) {
        let _ = write!(
            body,
            "<p class=\"note\">Coolify yanıt vermiyor; motordaki kopya gösteriliyor{}.</p>",
            copier.age().await
        );
    }
    if let (true, Asked::History(Ok(history), _)) = (me.actor.allows(Scope::Admin), &mut asked) {
        copier.link_logs(&uuid, history).await;
    }
    if tab == Tab::Traffic {
        // The oldest of the windows: one note, not three.
        let oldest = reports.iter().filter_map(|(_, r)| r.as_ref()).min_by_key(|r| r.taken);
        if let Some(note) = oldest.and_then(|report| report.note(now())) {
            let _ = write!(body, "<p class=\"note\">{}</p>", esc(&note));
        }
    }
    let writer = me.actor.allows(Scope::Admin)
        && !admin.protected.contains(&uuid)
        && data.applications.iter().any(|a| a.get("uuid") == Some(&uuid));
    let grant = admin.control.grant(&admin, &me);
    let mut access = match (admin.control.enabled(), &grant) {
        (false, _) => Access::Off,
        (true, None) => Access::Locked,
        (true, Some(_)) => Access::Open,
    };
    let mut rollback = None;
    if let (true, Access::Open, Tab::Deployments, Some(grant)) = (writer, access, tab, &grant) {
        match admin.control.rollback_soon(grant, &uuid).await {
            None => rollback = Some(None),
            Some(Outcome::Done(_, data)) => rollback = Some(Some(Ok(data))),
            Some(Outcome::Failed(_, why)) => rollback = Some(Some(Err(why))),
            Some(Outcome::Locked) => {
                admin.sessions().drop_grant(&me.id);
                access = Access::Locked;
            }
        }
    }
    let flash = admin.sessions().take_flash(&me.id, &uuid);
    if let Some((ok, message)) = &flash {
        let class = if *ok { "good" } else { "wrong" };
        let _ = write!(body, "<p class=\"flash {class}\" role=\"status\">{}</p>", esc(message));
    }
    let view = View {
        uuid: &uuid,
        data: &data,
        snapshot: &snapshot,
        snapshot_age,
        owner: resolved.owners.get(&uuid),
        traffic: &refs,
        asked: &asked,
        tab,
        csrf: me.actor.allows(Scope::Admin).then_some(me.csrf.as_str()),
        protected: &admin.protected,
        access,
        rollback: rollback.as_ref(),
    };
    let Some((name, html)) = render(&view) else {
        return Err(not_found(&me));
    };
    body.push_str(&html);
    let waiting = view.tab == Tab::Traffic && reports.iter().any(|(_, r)| r.is_none());
    // A reload would wipe a half typed code and the message of the last change.
    if waiting && admin.traffic.enabled() && flash.is_none() && !(writer && access != Access::Off) {
        body.push_str(RELOAD_WHILE_LOADING);
    }
    Ok(page(&me, "projects", &name, &body))
}

/// Coolify's answer, or the copy when there is none; the copy first when Coolify is known to be
/// `down`. `copied` says that the copy was used.
async fn or_copy<T, L, S>(
    down: bool,
    copied: &AtomicBool,
    live: impl Fn() -> L,
    stored: impl Fn() -> S,
) -> Result<T, String>
where
    L: Future<Output = Result<T, String>>,
    S: Future<Output = Option<T>>,
{
    let answer = if down { Err(String::new()) } else { live().await };
    let Err(why) = answer else { return answer };
    if let Some(found) = stored().await {
        copied.store(true, Ordering::Relaxed);
        return Ok(found);
    }
    if down { live().await } else { Err(why) }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    General,
    Git,
    Environment,
    Backups,
    Traffic,
    Deployments,
    Logs,
    Containers,
}

/// What Coolify answered to the on-demand questions of the open tab (`appinfo`).
enum Asked {
    Nothing,
    Git(Result<Option<bool>, String>, Result<appinfo::History, String>),
    History(Result<appinfo::History, String>, u64),
    Variables(Result<std::collections::BTreeMap<String, appinfo::Variable>, String>),
    /// The drawn "Çalışma kaydı".
    Run(String),
}

impl Tab {
    /// Key and label of every tab; the ones before Deployments share the settings side menu.
    const ALL: [(Tab, &'static str, &'static str); 8] = [
        (Tab::General, "general", "Genel"),
        (Tab::Git, "git", "Git ve yayın"),
        (Tab::Environment, "environment", "Ortam değişkenleri"),
        (Tab::Backups, "backups", "Yedekler"),
        (Tab::Traffic, "traffic", "Trafik"),
        (Tab::Deployments, "deployments", "Yayınlar"),
        (Tab::Logs, "logs", "Çalışma kaydı"),
        (Tab::Containers, "containers", "Konteynerler"),
    ];

    fn parse(text: Option<&str>) -> Self {
        Self::ALL.iter().find(|(_, key, _)| Some(*key) == text).map_or(Tab::General, |t| t.0)
    }

    fn key(self) -> &'static str {
        Self::ALL.iter().find(|t| t.0 == self).map_or("general", |t| t.1)
    }

    fn is_setting(self) -> bool {
        !matches!(self, Tab::Deployments | Tab::Logs | Tab::Containers)
    }

    /// Whether a resource of this kind has the tab at all.
    fn fits(self, kind: &str) -> bool {
        match self {
            Tab::General | Tab::Logs | Tab::Containers => true,
            Tab::Git | Tab::Environment | Tab::Deployments => kind == "application",
            Tab::Backups => kind == "database",
            Tab::Traffic => kind != "database",
        }
    }
}

struct View<'a> {
    uuid: &'a str,
    data: &'a Data,
    snapshot: &'a Snapshot,
    snapshot_age: Option<f64>,
    owner: Option<&'a Owner>,
    /// Traffic over 1, 7 and 30 days (`None`: not available yet).
    traffic: &'a [(u32, Option<&'a Report>)],
    asked: &'a Asked,
    tab: Tab,
    /// The session's token, only when it has the `admin` scope: without it no action is drawn.
    csrf: Option<&'a str>,
    /// `ENGINE_PROTECTED_RESOURCES`.
    protected: &'a [String],
    access: Access,
    /// The platform's roll back list, asked for on the Deployments tab of an unlocked session.
    /// `Some(None)`: asked for, not here yet.
    rollback: Option<&'a Option<Result<serde_json::Value, String>>>,
}

impl<'a> View<'a> {
    /// The CSRF token when this viewer may change this resource through the platform.
    fn writer(&self, kind: &str) -> Option<&'a str> {
        let listed = self.protected.iter().any(|one| one == self.uuid);
        self.csrf.filter(|_| kind == "application" && !listed)
    }
}

/// Address of the project page and name of the environment of a resource.
fn place(data: &Data, item: &Item) -> Option<(String, String)> {
    let id = item.get("environment_id")?;
    data.projects.iter().find_map(|project| {
        let env = project.environments.iter().find(|e| e.get("id") == Some(id))?;
        let uuid = project.item.get("uuid")?;
        Some((format!("/projects/{uuid}?env={id}"), env.get("name").cloned().unwrap_or_default()))
    })
}

/// The action bar of one container: protected ones show disabled buttons and the reason.
fn actions(container: &Container, csrf: Option<&str>, listed: &[String]) -> String {
    if protected(container, listed).is_some() {
        return format!("<p class=\"lockline\">{} {PROTECTED}</p>", icon("lock"));
    }
    let Some(csrf) = csrf else {
        return "<p class=\"note\">İşlem yapmak için yönetici yetkili anahtarla giriş yap.</p>"
            .to_owned();
    };
    let mut out = String::from("<div class=\"acts\">");
    if container.state == "running" {
        for (action, class, label) in
            [("restart", "", "Yeniden başlat"), ("stop", "danger", "Durdur")]
        {
            out.push_str(&dialog(
                &format!("{action}-{}", esc(&container.id)),
                class,
                &format!("{} {label}", icon(action)),
                &format!("{label}: {}", container.name),
                &action_form(container, action, csrf),
            ));
        }
    } else {
        out.push_str(&action_form(container, "start", csrf));
    }
    out.push_str("</div>");
    out
}

const PROTECTED: &str = "Korumalı: platformun kendi parçası, buradan durdurulamaz.";

/// The switches that go through the controller: one container here, more on their own tab.
fn switches(out: &mut String, view: &View, containers: &[&Container]) {
    match containers[..] {
        [] if view.protected.iter().any(|one| one == view.uuid) => {
            let _ = write!(out, "<p class=\"lockline\">{} {PROTECTED}</p>", icon("lock"));
        }
        [] => {}
        [one] => out.push_str(&actions(one, view.csrf, view.protected)),
        _ => out.push_str("<a class=\"btn\" href=\"?tab=containers\">Konteynerleri yönet</a>"),
    }
}

/// Name and body of the page; `None` when Coolify knows no such uuid.
fn render(view: &View) -> Option<(String, String)> {
    let data = view.data;
    let uuid = view.uuid;
    let (kind, item) = data
        .applications
        .iter()
        .map(|i| ("application", i))
        .chain(data.databases.iter().map(|i| ("database", i)))
        .chain(data.services.iter().map(|i| ("service", i)))
        .find(|(_, i)| i.get("uuid").is_some_and(|u| u == uuid))?;
    let name = item.get("name").cloned().unwrap_or_else(|| uuid.to_owned());
    let containers: Vec<&Container> = view
        .snapshot
        .containers
        .iter()
        .filter(|c| c.resource_uuid.as_deref() == Some(uuid))
        .collect();

    // A tab this kind does not have (an old link) opens the first one.
    let tab = if view.tab.fits(kind) { view.tab } else { Tab::General };
    let customer = view.owner.map(|o| if o.email.is_empty() { &o.customer } else { &o.email });
    let mut steps = vec![(Some("/projects".to_owned()), "Projeler".to_owned())];
    if let Some((href, env)) = place(data, item) {
        let project = customer.cloned().unwrap_or_else(|| "Proje".to_owned());
        steps.push((Some(href.clone()), project));
        steps.push((Some(href), env));
    }
    steps.push((None, name.clone()));
    let mut out = crumbs(&steps);
    let status = item.get("status").map_or("", String::as_str);
    let (class, word) = status_look(status);
    let _ = write!(
        out,
        "<header class=\"head\"><div><h1>{}</h1><p class=\"under\">{}{}</p></div>",
        esc(&name),
        dot(class, &word),
        domains_of(item).iter().map(|d| customers::domain_link(d)).collect::<String>()
    );
    let platform = view.writer(kind).filter(|_| view.access != Access::Off);
    if let Some(csrf) = platform {
        let stopped = status.starts_with("exited") || status.starts_with("stopped");
        out.push_str(&control::bar(uuid, &name, csrf, tab.key(), view.access, stopped));
    } else {
        switches(&mut out, view, &containers);
    }
    out.push_str("</header>");
    if view.writer(kind).is_some() && view.access == Access::Off {
        out.push_str(control::OFF_NOTE);
    }

    let mut top = vec![("?tab=general".to_owned(), "Ayarlar", tab.is_setting())];
    let mut side = Vec::new();
    for (one, key, label) in Tab::ALL.into_iter().filter(|(one, ..)| one.fits(kind)) {
        // Without the `admin` scope there is no token here, and no runtime log.
        if one == Tab::Logs && view.csrf.is_none() {
            continue;
        }
        let list = if one.is_setting() { &mut side } else { &mut top };
        list.push((format!("?tab={key}"), label, one == tab));
    }
    out.push_str(&links("tabbar", "Bölümler", &top));
    if tab.is_setting() {
        let _ = write!(out, "<div class=\"split\">{}<div>", links("sidemenu", "Ayarlar", &side));
    }
    let open = platform.filter(|_| view.access == Access::Open);
    match (tab, view.asked) {
        (Tab::General, _) => general(&mut out, view, kind, item, &containers),
        (Tab::Git, Asked::Git(auto, history)) => {
            out.push_str(&appinfo::git_section(item, auto, history));
            if let Some(csrf) = open {
                let branch = item.get("git_branch").map_or("", String::as_str);
                let auto = auto.as_ref().ok().copied().flatten();
                out.push_str(&control::git_forms(uuid, csrf, branch, auto));
            } else if platform.is_some() {
                out.push_str(&control::locked_note("Dalı ve otomatik yayını değiştirmek"));
            }
        }
        (Tab::Environment, Asked::Variables(found)) => {
            let head = match (open, platform) {
                (Some(csrf), _) => {
                    format!("<div class=\"acts\">{}</div>", control::env_add(uuid, csrf))
                }
                (None, Some(_)) => control::locked_note("Değişken eklemek veya değiştirmek"),
                _ => String::new(),
            };
            out.push_str(&appinfo::environment_tab(found, &head, |index, name, build| {
                open.map_or(String::new(), |csrf| control::env_row(uuid, csrf, index, name, build))
            }));
        }
        (Tab::Backups, _) => backups(&mut out, view),
        (Tab::Traffic, _) => visits(&mut out, view),
        (Tab::Deployments, Asked::History(found, skip)) => {
            out.push_str("<div data-follow=\"rollback\">");
            match (platform, view.rollback) {
                (Some(csrf), Some(Some(found))) => {
                    out.push_str(&control::rollback_section(uuid, csrf, found));
                }
                (Some(_), Some(None)) => out.push_str(control::ROLLBACK_COMING),
                (Some(_), None) => out.push_str(&control::locked_note("Eski sürüme dönmek")),
                _ => {}
            }
            let _ = write!(
                out,
                "</div><div data-follow=\"deploys\">{}</div>",
                appinfo::deployments_tab(found, *skip, now())
            );
            let running = found.as_ref().is_ok_and(|h| h.deployments.iter().any(appinfo::running));
            if running || matches!(view.rollback, Some(None)) {
                out.push_str(&super::publish::follow_every(1500));
            }
        }
        (Tab::Logs, Asked::Run(html)) => out.push_str(html),
        (Tab::Containers, _) => container_list(&mut out, view, &containers),
        _ => {}
    }
    if tab.is_setting() {
        out.push_str("</div></div>");
    }
    Some((name, out))
}

fn general(out: &mut String, view: &View, kind: &str, item: &Item, containers: &[&Container]) {
    let owner = match view.owner {
        Some(o) if customers::code_ok(&o.customer) => format!(
            "<a class=\"line\" href=\"/customers/{0}\">{0}</a> {1}",
            esc(&o.customer),
            esc(&o.email)
        ),
        Some(o) => format!("{} {}", esc(&o.customer), esc(&o.email)),
        None => "Sahibi bilinmiyor".to_owned(),
    };
    let mut rows = vec![("Müşteri", owner)];
    if let Some(plan) = view.owner.map(|o| &o.plan).filter(|plan| !plan.is_empty()) {
        rows.push(("Paket", esc(plan)));
    }
    let kind = match kind {
        "application" => "Uygulama",
        "database" => "Veritabanı",
        _ => "Hizmet",
    };
    rows.push(("Tür", kind.to_owned()));
    let limit = |key: &str| item.get(key).filter(|v| *v != "0").map(|v| esc(v));
    for (key, label) in [("limits_memory", "Bellek sınırı"), ("limits_cpus", "İşlemci sınırı")]
    {
        if let Some(value) = limit(key) {
            rows.push((label, value));
        }
    }
    if let [one] = containers {
        rows.push(("Şu anki kullanım", esc(&usage(one))));
    }
    out.push_str(&card("Özet", "", &facts(&rows)));
    if let Asked::Git(auto, history) = view.asked {
        out.push_str(&appinfo::git_section(item, auto, history));
    }
    let _ = write!(
        out,
        "<details class=\"more\"><summary>Coolify'daki tüm alanlar</summary>{}</details>",
        kv_table(item)
    );
}

fn backups(out: &mut String, view: &View) {
    let mut found = view.data.backups.iter().filter(|b| b.database == view.uuid).peekable();
    if found.peek().is_none() {
        out.push_str(&card(
            "Yedekler",
            "",
            &empty("Bu veritabanı için Coolify'da yedek planı yok."),
        ));
    }
    for b in found {
        let field = |key: &str| esc(b.item.get(key).map_or("-", String::as_str));
        let on = b.item.get("enabled").is_some_and(|v| v == "true");
        let mut html = facts(&[
            ("Durum", if on { dot("ok", "Açık") } else { dot("mute", "Kapalı") }),
            ("Sıklık", format!("<span class=\"mono\">{}</span>", field("frequency"))),
            ("Saklanan yedek", field("retention")),
        ]);
        html.push_str("<ul class=\"rows\">");
        for e in b.executions.iter().take(10) {
            let cell = |k: &str| e.get(k).map_or("-", String::as_str);
            let (class, word) = match cell("status") {
                "success" => ("ok", "Alındı"),
                "failed" => ("bad", "Başarısız"),
                other => ("warn", other),
            };
            let size = cell("size").parse().map_or_else(|_| "-".to_owned(), megabytes);
            let _ = write!(
                html,
                "<li>{}<span class=\"grow\">{} UTC</span><small>{size}</small></li>",
                dot(class, word),
                appinfo::when(cell("created_at")),
            );
        }
        html.push_str("</ul>");
        out.push_str(&card("Yedekler", "", &html));
    }
}

fn visits(out: &mut String, view: &View) {
    let mut html = String::from(
        "<table><tr><th>Süre</th><th>İstek</th><th>4xx</th><th>5xx</th><th>Ortalama</th><th>Farklı IP</th></tr>",
    );
    for (days, report) in view.traffic {
        let _ = write!(html, "<tr><th>{days} gün</th>");
        match report {
            Some(r) => html.push_str(&traffic_cell(r.traffic.get(view.uuid))),
            None => html.push_str("<td colspan=\"5\">Henüz gelmedi</td>"),
        }
        html.push_str("</tr>");
    }
    html.push_str("</table>");
    out.push_str(&card("Trafik", "", &html));
}

fn container_list(out: &mut String, view: &View, containers: &[&Container]) {
    if containers.is_empty() {
        out.push_str(&empty("Bu kaynağın çalışan ya da durmuş konteyneri yok."));
        return;
    }
    // With one container, or with platform access, the buttons at the top already act on it.
    let platform = view.access != Access::Off
        && view.data.applications.iter().any(|a| a.get("uuid").is_some_and(|u| u == view.uuid));
    for c in containers {
        let mut html = container_facts(c);
        if containers.len() > 1 && !platform {
            html.push_str(&actions(c, view.csrf, view.protected));
        }
        let title =
            format!("<a class=\"mono\" href=\"/host/c/{}\">{}</a>", esc(&c.id), esc(&c.name));
        out.push_str(&card(&title, "", &html));
    }
    let _ = write!(out, "<p class=\"hint\">{}</p>", age_line(view.snapshot_age));
}

fn kv_table(item: &Item) -> String {
    let mut out = String::from("<table>");
    for (key, value) in item {
        let _ = write!(out, "<tr><th>{}</th><td class=\"mono\">{}</td></tr>", esc(key), esc(value));
    }
    out.push_str("</table>");
    out
}

fn traffic_cell(stat: Option<&Stat>) -> String {
    match stat {
        Some(s) => format!(
            "<td>{}</td><td>{}</td><td>{}</td><td>{:.0} ms</td><td>{}</td>",
            s.requests, s.s4xx, s.s5xx, s.avg_ms, s.unique_ips
        ),
        None => "<td>0</td><td>0</td><td>0</td><td>-</td><td>0</td>".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::inventory::tests::{A, container, data, owners, report};
    use contract::host::Kind;

    fn page(containers: Vec<Container>, tab: Tab, csrf: Option<&str>) -> String {
        let snapshot = Snapshot { containers, facts: None, detail_age_secs: None };
        let (data, owners, report) = (data(), owners(), report());
        let view = View {
            uuid: A,
            data: &data,
            snapshot: &snapshot,
            snapshot_age: Some(1.0),
            owner: owners.get(A),
            traffic: &[(1, Some(&report)), (7, None)],
            asked: &Asked::Nothing,
            tab,
            csrf,
            protected: &[],
            access: Access::Off,
            rollback: None,
        };
        let (name, html) = render(&view).unwrap();
        assert_eq!(name, "shop <b>");
        assert!(!html.contains("KEY-SECRET") && !html.contains("pw@") && !html.contains("<b>"));
        html
    }

    #[test]
    fn tabs_breadcrumb_domains_and_content() {
        let html = page(vec![container()], Tab::General, Some("c"));
        assert!(html.contains("href=\"/customers/DV-1\"") && html.contains("shop &lt;b&gt;"));
        assert!(html.contains("href=\"https://a.example.com\""));
        let traffic = page(vec![container()], Tab::Traffic, Some("c"));
        assert!(traffic.contains("<td>200</td>") && traffic.contains("Henüz gelmedi"));
        // A tab an application does not have falls back to the first one.
        assert!(page(vec![container()], Tab::Backups, None).contains("<h2>Özet</h2>"));
        assert!(
            html.contains("?tab=deployments")
                && html.contains("?tab=environment")
                && !html.contains(">Logs<")
        );
        assert!(
            page(vec![container()], Tab::Containers, None)
                .contains("href=\"/host/c/0123456789ab\"")
        );
    }

    #[test]
    fn actions_are_the_host_forms_and_only_for_admin_on_unprotected_containers() {
        let html = page(vec![container()], Tab::General, Some("c\"d"));
        assert!(html.contains("action=\"/host/actions\"") && html.contains("value=\"c&quot;d\""));
        for action in ["stop", "restart"] {
            assert!(html.contains(&format!("name=\"action\" value=\"{action}\"")), "{action}");
        }
        assert_eq!(html.matches("name=\"confirm\"").count(), 2, "stop and restart");

        let reader = page(vec![container()], Tab::General, None);
        assert!(!reader.contains("<form") && reader.contains("yönetici yetkili anahtarla"));

        let mut core = container();
        core.name = "coolify-proxy".into();
        core.kind = Kind::CoolifyCore;
        let locked = page(vec![core], Tab::General, Some("c"));
        assert!(locked.contains("Korumalı") && !locked.contains("<form"));

        let mut second = container();
        second.id = "ba9876543210".into();
        second.name = "<i>".into();
        let two = vec![container(), second];
        assert!(!page(two.clone(), Tab::General, Some("c")).contains("<form"));
        let list = page(two, Tab::Containers, Some("c"));
        assert_eq!(list.matches("value=\"restart\"").count(), 2);
        assert!(!list.contains("<i>"));
    }
}
