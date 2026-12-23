// SPDX-License-Identifier: FSL-1.1-ALv2
//! The Host pages: every container on the server (from the controller's snapshot), grouped on a
//! board by network, by owner kind or by DeployVera customer, plus the operator's start / stop /
//! restart requests and their history. The API never touches Docker: it reads the snapshot the
//! controller keeps in the database and queues requests the controller executes.

use super::customers::Apps;
use super::owners::{Lookup, Owner};
use super::pages::{esc, pill};
use super::ui::{crumbs, dialog, dot, empty, facts};
use contract::host::{self, ActionRow, Container, Kind, Snapshot};
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write;

const UNKNOWN_OWNER: &str = "sahibi bilinmiyor";
const PLATFORM_LANE: &str = "Platform";
/// Networks named on a card besides its own group: a container on a dozen networks stays readable.
const MAX_ALSO_ON: usize = 3;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Group {
    Network,
    Owner,
    Customer,
}

impl Group {
    pub fn parse(text: Option<&str>) -> Self {
        match text {
            Some("owner") => Group::Owner,
            Some("network") => Group::Network,
            _ => Group::Customer,
        }
    }

    fn key(self) -> &'static str {
        match self {
            Group::Network => "network",
            Group::Owner => "owner",
            Group::Customer => "customer",
        }
    }
}

/// Colour class and label of a state, with health folded in. JSON for the live update uses the
/// same function, so the page and the poll never disagree.
pub fn state_look(container: &Container) -> (&'static str, String) {
    let health = container.health.as_deref().filter(|h| !matches!(*h, "" | "none"));
    let class = match (container.state.as_str(), health) {
        ("running", Some("unhealthy")) => "bad",
        ("running", Some("starting")) => "warn",
        ("running", _) => "ok",
        ("restarting" | "paused" | "removing", _) => "warn",
        _ => "mute",
    };
    let word = match container.state.as_str() {
        "running" => "Çalışıyor",
        "restarting" => "Yeniden başlıyor",
        "paused" => "Duraklatıldı",
        "removing" => "Siliniyor",
        "created" => "Oluşturuldu",
        "exited" => "Durmuş",
        "dead" => "Ölü",
        other => other,
    };
    let label = match health {
        Some(health) if container.state == "running" => {
            let health = match health {
                "healthy" => "sağlıklı",
                "unhealthy" => "sağlıksız",
                "starting" => "başlıyor",
                other => other,
            };
            format!("{word}, {health}")
        }
        _ => word.to_owned(),
    };
    (class, label)
}

pub fn megabytes(bytes: u64) -> String {
    if bytes >= 1 << 30 {
        format!("{:.1} GB", bytes as f64 / f64::from(1u32 << 30))
    } else {
        format!("{} MB", bytes >> 20)
    }
}

/// The live part of a card: cpu, memory, restarts and Docker's status text.
pub fn stats_line(container: &Container) -> String {
    let usage = usage(container);
    let gap = if usage.is_empty() { "" } else { " \u{b7} " };
    format!("{usage}{gap}{}", container.status)
}

/// Processor, memory and restarts of a container, what is known of them.
pub fn usage(container: &Container) -> String {
    let mut parts = Vec::new();
    if let Some(cpu) = container.cpu_percent {
        parts.push(format!("işlemci %{cpu:.1}"));
    }
    if let Some(mem) = container.mem_bytes {
        parts.push(megabytes(mem));
    }
    if container.restarts > 0 {
        parts.push(format!("{} kez yeniden başladı", container.restarts));
    }
    parts.join(" \u{b7} ")
}

/// The containers of an engine workload, matched on whole names: `engine-<id>-r<release>`, or for a
/// Compose workload its project network `dv-<id>_default` (an id has no `_`).
// shortcut: a Compose service with `network_mode` (none, service:x) is on no project network and is
// not listed; match on the workload label once the snapshot carries it.
pub fn of_workload<'a>(containers: &'a [Container], id: &str) -> Vec<&'a Container> {
    let single = format!("engine-{id}-r");
    let project = format!("dv-{id}_default");
    let numbered = |rest: &str| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit());
    containers
        .iter()
        .filter(|c| {
            c.name.strip_prefix(&single).is_some_and(numbered) || c.networks.contains(&project)
        })
        .collect()
}

/// State, processor, memory with its limit, restarts, image and Docker's own text.
pub fn container_facts(container: &Container) -> String {
    let (class, label) = state_look(container);
    let cpu = container.cpu_percent.map_or_else(|| "-".to_owned(), |cpu| format!("%{cpu:.1}"));
    let used = container.mem_bytes.map_or_else(|| "-".to_owned(), megabytes);
    let limit = container.mem_limit.filter(|bytes| *bytes > 0);
    let memory = limit.map_or_else(|| used.clone(), |l| format!("{used} / sınır {}", megabytes(l)));
    facts(&[
        ("Durum", dot(class, &label)),
        ("İşlemci", cpu),
        ("Bellek", memory),
        ("Yeniden başlatma", container.restarts.to_string()),
        ("İmaj", format!("<span class=\"mono\">{}</span>", esc(&container.image))),
        ("Docker", esc(&container.status)),
    ])
}

/// `Kind::label` in Turkish.
fn kind_word(kind: Kind) -> &'static str {
    match kind {
        Kind::Engine => "motor",
        Kind::CoolifyApp => "Coolify uygulaması",
        Kind::CoolifyCore => "Coolify çekirdeği",
        Kind::System => "sistem",
    }
}

fn owner_of<'a>(container: &Container, owners: &'a HashMap<String, Owner>) -> Option<&'a Owner> {
    container.resource_uuid.as_ref().and_then(|uuid| owners.get(uuid))
}

/// What a search matches: names, image and, for customer containers, the cached owner.
fn haystack(container: &Container, owners: &HashMap<String, Owner>, apps: &Apps) -> String {
    let mut text = format!(
        "{} {} {} {}",
        container.name,
        container.image,
        container.resource_uuid.as_deref().unwrap_or(""),
        container.kind.label()
    );
    if let Some(owner) = owner_of(container, owners) {
        let _ = write!(
            text,
            " {} {} {} {} {}",
            owner.customer,
            owner.email,
            owner.project,
            owner.plan,
            owner.service_label.as_deref().unwrap_or("")
        );
    }
    if let Some(app) = container.resource_uuid.as_ref().and_then(|uuid| apps.get(uuid)) {
        let _ = write!(text, " {} {}", app.name, app.domains.join(" "));
    }
    text.to_lowercase()
}

pub fn matches(
    container: &Container,
    owners: &HashMap<String, Owner>,
    apps: &Apps,
    query: &str,
) -> bool {
    let query = query.trim().to_lowercase();
    query.is_empty() || haystack(container, owners, apps).contains(&query)
}

struct Placed<'a> {
    title: String,
    subtitle: String,
    members: Vec<&'a Container>,
}

/// Networks nearly every container joins (Coolify attaches all of them to `coolify`): grouping by
/// them puts the whole host in one box, so a container is placed by its own internal network.
const SHARED_NETWORKS: [&str; 4] = ["coolify", "bridge", "host", "none"];

/// The network a container is grouped under: its first own (non-shared) network, else the first.
fn primary_network(container: &Container) -> Option<&String> {
    container
        .networks
        .iter()
        .find(|name| !SHARED_NETWORKS.contains(&name.as_str()))
        .or_else(|| container.networks.first())
}

fn group_key(
    container: &Container,
    mode: Group,
    owners: &HashMap<String, Owner>,
) -> (String, String) {
    match mode {
        Group::Network => (
            primary_network(container).cloned().unwrap_or_else(|| "(ağ yok)".to_owned()),
            match (container.kind, owner_of(container, owners)) {
                (Kind::CoolifyApp, Some(owner)) => [owner.customer.as_str(), owner.plan.as_str()]
                    .iter()
                    .filter(|part| !part.is_empty())
                    .copied()
                    .collect::<Vec<_>>()
                    .join(" \u{b7} "),
                _ => String::new(),
            },
        ),
        Group::Owner => (kind_word(container.kind).to_owned(), String::new()),
        Group::Customer => match (container.kind, owner_of(container, owners)) {
            (Kind::CoolifyApp, Some(owner)) => (
                owner.customer.clone(),
                [owner.email.as_str(), owner.plan.as_str()]
                    .iter()
                    .filter(|part| !part.is_empty())
                    .copied()
                    .collect::<Vec<_>>()
                    .join(" \u{b7} "),
            ),
            (Kind::CoolifyApp, None) => (UNKNOWN_OWNER.to_owned(), String::new()),
            // Our own processes (Coolify core, engine, host helpers) are one lane, listed first.
            _ => (PLATFORM_LANE.to_owned(), "Coolify, motor, sunucu yardımcıları".to_owned()),
        },
    }
}

fn card(
    container: &Container,
    owners: &HashMap<String, Owner>,
    apps: &Apps,
    mode: Group,
) -> String {
    let (class, label) = state_look(container);
    let owner_line = match (container.kind, owner_of(container, owners)) {
        (Kind::CoolifyApp, Some(owner)) => {
            // The owner's project is literally "PROJECT" for some deployments: say the plan then.
            let service = owner
                .service_label
                .as_deref()
                .filter(|s| !s.is_empty())
                .or(Some(owner.project.as_str()).filter(|p| !p.is_empty() && *p != "PROJECT"))
                .unwrap_or(&owner.plan);
            format!("{} \u{b7} {}", owner.customer, service)
        }
        (Kind::CoolifyApp, None) => UNKNOWN_OWNER.to_owned(),
        (kind, _) => kind_word(kind).to_owned(),
    };
    let app = container.resource_uuid.as_ref().and_then(|uuid| apps.get(uuid));
    // The human name on top, the container's own name small underneath (never the same twice).
    let (title, second) = match app {
        Some(app) => (app.name.as_str(), container.name.as_str()),
        None => (container.name.as_str(), container.image.as_str()),
    };
    let domain = app.and_then(|a| a.domains.first()).map_or("", String::as_str);
    let mut ports = container.ports.iter().take(2).cloned().collect::<Vec<_>>().join(", ");
    if container.ports.len() > 2 {
        ports.push_str(" ...");
    }
    // The networks it also joins, as text: groups flow by the width of the window, so there is no
    // fixed position a wire could end at.
    let also = if mode == Group::Network && container.networks.len() > 1 {
        let primary = primary_network(container);
        let others: Vec<&String> =
            container.networks.iter().filter(|name| Some(*name) != primary).collect();
        let shown: Vec<String> = others.iter().take(MAX_ALSO_ON).map(|n| esc(n)).collect();
        let more = others.len().saturating_sub(MAX_ALSO_ON);
        let more = if more > 0 { format!(" +{more}") } else { String::new() };
        format!(
            "<span class=\"meta\" title=\"bağlı olduğu diğer ağlar\">ayrıca: {}{more}</span>",
            shown.join(", ")
        )
    } else {
        String::new()
    };
    format!(
        "<a class=\"node ct hc\" href=\"/host/c/{id}\" data-id=\"{id}\" data-q=\"{q}\">\
         <span class=\"row\"><span class=\"t\" title=\"{name}\">{name}</span>\
         <span class=\"pill js-state {class}\">{label}</span></span>\
         <span class=\"sub mono\" title=\"{image}\">{image}</span>\
         <span class=\"meta mono\">{domain}</span>\
         <span class=\"meta js-stats\">{stats}</span>\
         <span class=\"meta\">{owner} {ports}</span>{also}</a>",
        id = esc(&container.id),
        q = esc(&haystack(container, owners, apps)),
        name = esc(title),
        domain = esc(domain),
        label = esc(&label),
        image = esc(second),
        stats = esc(&stats_line(container)),
        owner = esc(&owner_line),
        ports = esc(&ports),
    )
}

/// The board for the (already filtered) containers: one box per group, flowing in as many columns
/// as the window is wide (CSS `columns`, boxes never split); a card in network mode names the
/// further networks it joins.
pub fn board(
    containers: &[&Container],
    owners: &HashMap<String, Owner>,
    apps: &Apps,
    mode: Group,
) -> String {
    if containers.is_empty() {
        return empty("Eşleşen konteyner yok.");
    }
    let mut groups: BTreeMap<(bool, String), Placed> = BTreeMap::new();
    for &container in containers {
        let (title, subtitle) = group_key(container, mode, owners);
        let group = groups
            .entry((title != PLATFORM_LANE, title.clone()))
            .or_insert_with(|| Placed { title, subtitle, members: Vec::new() });
        group.members.push(container);
    }
    let mut html = String::new();
    for group in groups.values() {
        let count = [group.members.len().to_string(), group.subtitle.clone()]
            .iter()
            .filter(|part| !part.is_empty())
            .cloned()
            .collect::<Vec<_>>()
            .join(" \u{b7} ");
        let _ = write!(
            html,
            "<section class=\"hgroup\"><span class=\"hgt\">{}</span><span class=\"hgs\">{}</span>",
            esc(&group.title),
            esc(&count),
        );
        for container in &group.members {
            html.push_str(&card(container, owners, apps, mode));
        }
        html.push_str("</section>");
    }
    super::pages::zoomable(&format!(
        "<div class=\"board\" data-live=\"1\"><div class=\"cols\">{html}</div></div>"
    ))
}

/// How old the snapshot is, as a line above the board.
pub fn age_line(age: Option<f64>) -> String {
    age_line_within(age, host::STALE_SECS, "anlık görüntü")
}

/// The same line for anything collected on its own schedule (`limit` seconds before it is stale).
pub fn age_line_within(age: Option<f64>, limit: f64, what: &str) -> String {
    match age {
        None => pill("warn", &format!("henüz {what} yok: denetleyici bu sayfa açıkken toplar")),
        Some(secs) if secs > limit => pill(
            "bad",
            &format!("eski veri: {secs:.0} sn önce toplandı, denetleyici kapalı olabilir"),
        ),
        Some(secs) => pill("ok", &format!("{secs:.0} sn önce toplandı")),
    }
}

/// Restart counts, cpu and memory come from a slower pass than the container list.
fn detail_note(age: Option<u64>) -> String {
    match age {
        Some(secs) => {
            pill("mute", &format!("işlemci, bellek ve yeniden başlatma: {secs} sn önceki veri"))
        }
        None => pill("mute", "işlemci, bellek ve yeniden başlatma: henüz toplanıyor"),
    }
}

/// Facts age, from the time the controller stamped on them.
pub fn facts_age(facts: Option<&contract::host::Facts>) -> Option<f64> {
    let stamped = facts.map(|f| f.collected_epoch).filter(|epoch| *epoch > 0)?;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    Some(now.saturating_sub(stamped) as f64)
}

pub fn owner_note(status: Lookup) -> &'static str {
    match status {
        Lookup::Disabled => {
            "<p class=\"note\">sahibi bilinmiyor: bu motorda sahip sorgusu tanımlı değil.</p>"
        }
        Lookup::Failed => "<p class=\"note\">sahip bilgisi alınamadı</p>",
        Lookup::Ok => "",
    }
}

pub fn host_page(
    snapshot: &Snapshot,
    age: Option<f64>,
    owners: &HashMap<String, Owner>,
    apps: &Apps,
    status: Lookup,
    mode: Group,
    query: &str,
) -> String {
    let shown: Vec<&Container> =
        snapshot.containers.iter().filter(|c| matches(c, owners, apps, query)).collect();
    let tab = |group: Group, label: &str| {
        let on = if group == mode { " class=\"on\"" } else { "" };
        let q = if query.is_empty() {
            String::new()
        } else {
            format!("&amp;q={}", esc(&url_encode(query)))
        };
        format!("<a{on} href=\"/host?group={}{q}\">{label}</a>", group.key())
    };
    let age_html = format!("{} {}", age_line(age), detail_note(snapshot.detail_age_secs));
    format!(
        "<div class=\"bar\"><form method=\"get\" action=\"/host\" class=\"find\">\
         <input type=\"hidden\" name=\"group\" value=\"{group}\">\
         <input id=\"q\" type=\"search\" name=\"q\" value=\"{query}\" maxlength=\"80\" \
          placeholder=\"e-posta, müşteri, alan adı veya ad ara\" autocomplete=\"off\">\
         <button>Ara</button></form>\
         <span class=\"tabs\">{}{}{}</span>\
         <span id=\"host-age\">{}</span>\
         <a href=\"/host/actions\">İşlem geçmişi</a></div>{}{}\
         <script src=\"/static/canvas.js\" defer></script>",
        tab(Group::Customer, "Müşteriye göre"),
        tab(Group::Network, "Ağa göre"),
        tab(Group::Owner, "Sahibine göre"),
        age_html,
        owner_note(status),
        board(&shown, owners, apps, mode),
        group = mode.key(),
        query = esc(query),
    )
}

/// Percent-encoding for the query value of a link.
pub(super) fn url_encode(text: &str) -> String {
    let mut out = String::new();
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            out.push(char::from(byte));
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

/// The JSON the page polls: what changes between snapshots, nothing about owners.
pub fn live_json(snapshot: &Snapshot, age: Option<f64>) -> serde_json::Value {
    let containers: Vec<_> = snapshot
        .containers
        .iter()
        .map(|c| {
            let (class, label) = state_look(c);
            serde_json::json!({ "id": c.id, "class": class, "label": label, "stats": stats_line(c) })
        })
        .collect();
    serde_json::json!({
        "age": age,
        "stale": age.is_none_or(|secs| secs > host::STALE_SECS),
        "detail_age": snapshot.detail_age_secs,
        "containers": containers,
    })
}

/// One container, its owner and the three action forms (or the reason it is protected).
pub fn container_page(
    container: &Container,
    owner: Option<&Owner>,
    status: Lookup,
    csrf: &str,
    listed: &[String],
) -> String {
    let (class, label) = state_look(container);
    let none = "-".to_owned();
    let mut rows = vec![
        ("Durum", dot(class, &label)),
        ("Ad", esc(&container.name)),
        ("Kimlik", esc(&container.id)),
        ("İmaj", esc(&container.image)),
        ("Tür", esc(kind_word(container.kind))),
        ("Coolify kaynağı", esc(container.resource_uuid.as_ref().unwrap_or(&none))),
        ("Ağlar", esc(&container.networks.join(", "))),
        ("Portlar", esc(&container.ports.join(", "))),
        ("Yeniden başlatma", container.restarts.to_string()),
        ("Docker durumu", esc(&container.status)),
        ("Başlangıç", esc(container.started_at.as_ref().unwrap_or(&none))),
        ("Kullanım", esc(&stats_line(container))),
    ];
    if container.kind == Kind::CoolifyApp {
        match owner {
            Some(owner) => {
                rows.push(("Müşteri", esc(&owner.customer)));
                rows.push(("E-posta", esc(&owner.email)));
                rows.push(("Servis", esc(owner.service_label.as_ref().unwrap_or(&none))));
                rows.push(("Plan", esc(&owner.plan)));
                rows.push(("Proje", esc(&owner.project)));
            }
            None => rows.push(("Müşteri", UNKNOWN_OWNER.to_owned())),
        }
    }
    let mut body = facts(&rows);
    if let Some(uuid) = &container.resource_uuid {
        let _ =
            write!(body, "<p><a href=\"/coolify?q={}\">Coolify kayıtlarında aç</a></p>", esc(uuid));
    }
    let mut out = crumbs(&[
        (Some("/host".to_owned()), "Konteynerler".to_owned()),
        (None, container.name.clone()),
    ]);
    let _ = write!(out, "<h1>{}</h1>", esc(&container.name));
    out.push_str(owner_note(status));
    out.push_str(&super::ui::card("Bilgiler", "", &body));
    let actions = match protected(container, listed) {
        Some(reason) => format!(
            "<p><span class=\"pill mute\">korumalı</span> {}</p>\
             <p><button disabled>Başlat</button> <button disabled>Durdur</button> \
             <button disabled>Yeniden başlat</button></p>",
            esc(reason)
        ),
        None => {
            let mut html = String::from("<div class=\"acts\">");
            for action in host::ACTIONS {
                let form = action_form(container, action, csrf);
                if action == "start" {
                    html.push_str(&form);
                } else {
                    let label = action_label(action);
                    let look = if action == "stop" { "danger" } else { "" };
                    let title = format!("{label}: {}", container.name);
                    html.push_str(&dialog(&format!("act-{action}"), look, label, &title, &form));
                }
            }
            html.push_str("</div>");
            html
        }
    };
    out.push_str(&super::ui::card("İşlemler", "", &actions));
    out
}

/// `contract::host::protected_reason` for a container of the snapshot.
pub fn protected(container: &Container, listed: &[String]) -> Option<&'static str> {
    let uuid = container.resource_uuid.as_deref();
    host::protected_reason(&container.name, container.kind, uuid, listed).map(reason_word)
}

/// The contract crate words its reasons in English (the controller logs them).
fn reason_word(reason: &'static str) -> &'static str {
    match reason.split(':').next().unwrap_or("") {
        "Coolify core container" => "Coolify çekirdek konteyneri: durdurulursa platform kapanır",
        "part of the engine (database, API, edge)" => {
            "motorun parçası (veritabanı, API, edge): buradan dokunulmaz"
        }
        "tailnet proxy" => "tailnet vekili: durdurulursa kendi erişimin kesilir",
        "engine workload" => "motor uygulaması: denetleyici yönetir, yönetim API'sini kullan",
        "part of the platform itself" => "platformun kendi parçası: Coolify'dan yönet",
        _ => reason,
    }
}

/// The form that queues `action` through `/host/actions`; stop and restart ask for the typed name.
pub fn action_form(container: &Container, action: &str, csrf: &str) -> String {
    let field = if action == "start" {
        String::new()
    } else {
        format!(
            "<label>Onaylamak için <b class=\"mono\">{}</b> yaz\
             <input name=\"confirm\" autocomplete=\"off\" required></label>",
            esc(&container.name)
        )
    };
    format!(
        "<form class=\"act\" method=\"post\" action=\"/host/actions\">{}\
         <input type=\"hidden\" name=\"container\" value=\"{}\">\
         <input type=\"hidden\" name=\"action\" value=\"{action}\">{field}\
         <button{}>{}</button></form>",
        super::pages::csrf_field(csrf),
        esc(&container.id),
        if action == "stop" { " class=\"danger\"" } else { "" },
        action_label(action),
    )
}

pub fn action_label(action: &str) -> &'static str {
    match action {
        "restart" => "Yeniden başlat",
        "stop" => "Durdur",
        _ => "Başlat",
    }
}

fn action_state(status: &str) -> String {
    let (class, word) = match status {
        "done" => ("ok", "Tamamlandı"),
        "failed" => ("bad", "Başarısız"),
        "refused" => ("bad", "Reddedildi"),
        "pending" => ("warn", "Sırada"),
        "running" => ("warn", "Çalışıyor"),
        other => ("warn", other),
    };
    dot(class, word)
}

fn history_action(action: &str) -> &str {
    match action {
        "start" => "Başlat",
        "stop" => "Durdur",
        "restart" => "Yeniden başlat",
        "prune-builder" => "Derleme önbelleğini temizle",
        "prune-images" => "Etiketsiz imajları sil",
        other => other,
    }
}

/// The last requests, newest first. `refresh` adds a 5 second reload while one is still open.
pub fn actions_page(rows: &[ActionRow]) -> String {
    let mut out = crumbs(&[
        (Some("/host".to_owned()), "Konteynerler".to_owned()),
        (None, "İşlem geçmişi".to_owned()),
    ]);
    out.push_str("<h1>İşlem geçmişi</h1>");
    if rows.is_empty() {
        out.push_str(&empty("Henüz işlem yok."));
        return out;
    }
    out.push_str(
        "<table><tr><th>#</th><th>Zaman (UTC)</th><th>Konteyner</th><th>İşlem</th><th>Kim</th>\
         <th>Durum</th><th>Ayrıntı</th></tr>",
    );
    for row in rows {
        let _ = write!(
            out,
            "<tr><td>{}</td><td class=\"mono\">{}</td><td class=\"mono\">{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            row.id,
            esc(&row.created_at),
            esc(&row.container_name),
            esc(history_action(&row.action)),
            esc(&row.requested_by),
            action_state(&row.status),
            esc(row.detail.as_deref().unwrap_or("")),
        );
    }
    out.push_str("</table>");
    out
}

pub fn any_open(rows: &[ActionRow]) -> bool {
    rows.iter().any(|row| matches!(row.status.as_str(), "pending" | "running"))
}

/// The same checks for the two host maintenance actions: the operator types `onayla`.
pub fn decide_maintenance(
    is_admin: bool,
    action: &str,
    confirm: &str,
    accepted_last_minute: i64,
) -> Decision {
    if !is_admin {
        return Decision::Refuse(403, "sunucu bakımı için yönetici yetkili anahtar gerekir".into());
    }
    if !host::is_maintenance(action) {
        return Decision::Refuse(400, "bilinmeyen bakım işlemi".into());
    }
    if confirm != host::CONFIRM_WORD {
        return Decision::Refuse(400, format!("onaylamak için {} yaz", host::CONFIRM_WORD));
    }
    if accepted_last_minute >= host::RATE_PER_MINUTE {
        return Decision::Refuse(429, "son bir dakikada çok fazla işlem yapıldı".into());
    }
    Decision::Accept
}

/// What the API does with a request, before anything is written.
#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    Accept,
    Refuse(u16, String),
}

/// Order matters: who may ask, what is asked, whether it may be touched, whether the operator
/// confirmed by typing the name, and the rate. `container` comes from the latest snapshot; its
/// name (not the form's) is what the confirmation is compared with.
pub fn decide(
    is_admin: bool,
    action: &str,
    container: Option<&Container>,
    confirm: &str,
    accepted_last_minute: i64,
    listed: &[String],
) -> Decision {
    if !is_admin {
        return Decision::Refuse(
            403,
            "konteyner işlemleri için yönetici yetkili anahtar gerekir".into(),
        );
    }
    if !host::ACTIONS.contains(&action) {
        return Decision::Refuse(400, "bilinmeyen işlem".into());
    }
    let Some(container) = container else {
        return Decision::Refuse(404, "son anlık görüntüde böyle bir konteyner yok".into());
    };
    if let Some(reason) = protected(container, listed) {
        return Decision::Refuse(403, format!("korumalı: {reason}"));
    }
    if action != "start" && confirm != container.name {
        return Decision::Refuse(400, "yazdığın ad konteynerin adıyla uyuşmuyor".into());
    }
    if accepted_last_minute >= host::RATE_PER_MINUTE {
        return Decision::Refuse(429, "son bir dakikada çok fazla işlem yapıldı".into());
    }
    Decision::Accept
}

#[cfg(test)]
mod tests {
    use super::*;

    fn container(name: &str, kind: Kind) -> Container {
        Container {
            id: "0123456789ab".into(),
            name: name.into(),
            image: "repo/app:1".into(),
            kind,
            resource_uuid: Some("aaaaaaaaaaaaaaaaaaaa1111".into()),
            networks: vec!["coolify".into(), "other".into()],
            ports: vec!["8080->80/tcp".into()],
            state: "running".into(),
            health: Some("healthy".into()),
            restarts: 2,
            status: "Up 3 days".into(),
            started_at: None,
            cpu_percent: Some(1.25),
            mem_bytes: Some(150 << 20),
            mem_limit: None,
            uses: Vec::new(),
        }
    }

    fn owners() -> HashMap<String, Owner> {
        HashMap::from([(
            "aaaaaaaaaaaaaaaaaaaa1111".to_owned(),
            Owner {
                kind: "application".into(),
                customer: "DV-<1>".into(),
                email: "a@example.com".into(),
                service_label: Some("Shop".into()),
                plan: "Pro".into(),
                project: "web".into(),
                links: Vec::new(),
            },
        )])
    }

    #[test]
    fn the_board_escapes_names_owners_and_images() {
        let mut hostile = container("<img src=x onerror=1>", Kind::CoolifyApp);
        hostile.image = "\"><script>".into();
        let html = board(&[&hostile], &owners(), &Apps::new(), Group::Customer);
        assert!(!html.contains("<img") && !html.contains("<script>") && !html.contains("DV-<1>"));
        assert!(html.contains("DV-&lt;1&gt;") && html.contains("a@example.com"));
        assert!(html.contains("href=\"/host/c/0123456789ab\""));
    }

    #[test]
    fn customer_is_the_default_grouping_and_the_board_has_hidden_zoom_controls() {
        assert!(
            Group::parse(None) == Group::Customer && Group::parse(Some("x")) == Group::Customer
        );
        assert!(Group::parse(Some("network")) == Group::Network);
        assert!(Group::parse(Some("owner")) == Group::Owner);
        let html =
            board(&[&container("one", Kind::CoolifyApp)], &owners(), &Apps::new(), Group::Customer);
        for key in ["out", "reset", "in", "fit"] {
            assert!(html.contains(&format!("data-z=\"{key}\"")), "{key}");
        }
        assert!(html.contains("class=\"zoomctl\" hidden"), "no controls without the script");
        assert!(!html.contains("<script"), "the script is a separate same-origin file");
    }

    #[test]
    fn customer_grouping_names_unknown_owners_and_network_view_lists_further_networks() {
        let known = container("one", Kind::CoolifyApp);
        let mut unknown = container("two", Kind::CoolifyApp);
        unknown.resource_uuid = Some("zzzzzzzzzzzzzzzzzzzz9999".into());
        let html = board(&[&known, &unknown], &owners(), &Apps::new(), Group::Customer);
        assert!(html.contains("sahibi bilinmiyor") && html.contains("DV-&lt;1&gt;"));
        let network = board(&[&known, &unknown], &owners(), &Apps::new(), Group::Network);
        assert!(network.contains("ayrıca: "), "a container on two networks names the second");
        assert!(!html.contains("ayrıca: "), "only the network view shows it");
        assert!(
            network.contains("class=\"cols\"") && !network.contains("left:"),
            "flowing, not placed"
        );
    }

    #[test]
    fn network_view_groups_by_the_own_network_not_the_shared_coolify_one() {
        let mut app = container("app", Kind::CoolifyApp);
        app.networks = vec!["coolify".into(), "dvsvc_abc".into()];
        let mut core = container("core", Kind::CoolifyCore);
        core.networks = vec!["coolify".into()];
        assert_eq!(primary_network(&app).map(String::as_str), Some("dvsvc_abc"));
        assert_eq!(primary_network(&core).map(String::as_str), Some("coolify"));
        let html = board(&[&app, &core], &owners(), &Apps::new(), Group::Network);
        assert!(html.contains("dvsvc_abc") && html.contains("ayrıca: coolify"));
        assert!(html.contains("DV-&lt;1&gt; \u{b7} Pro"), "the group names its owner");
    }

    #[test]
    fn search_runs_over_cached_owners() {
        let one = container("one", Kind::CoolifyApp);
        assert!(matches(&one, &owners(), &Apps::new(), "A@EXAMPLE.com"));
        assert!(matches(&one, &owners(), &Apps::new(), "dv-<1>"));
        assert!(!matches(&one, &owners(), &Apps::new(), "nobody"));
        assert!(matches(&one, &HashMap::new(), &Apps::new(), ""));
    }

    #[test]
    fn states_get_a_colour_and_the_live_json_has_no_owner_data() {
        let mut c = container("one", Kind::CoolifyApp);
        assert_eq!(state_look(&c).0, "ok");
        c.health = Some("unhealthy".into());
        assert_eq!(state_look(&c).0, "bad");
        c.state = "exited".into();
        assert_eq!(state_look(&c).0, "mute");
        let json = live_json(
            &Snapshot { containers: vec![c], facts: None, detail_age_secs: None },
            Some(3.0),
        )
        .to_string();
        assert!(!json.contains("example.com") && json.contains("0123456789ab"));
    }

    #[test]
    fn decisions_enforce_scope_protection_confirmation_and_rate() {
        let app = container("web-app", Kind::CoolifyApp);
        let ok = |admin, action, c: Option<&Container>, confirm, recent| {
            decide(admin, action, c, confirm, recent, &[])
        };
        assert_eq!(ok(true, "start", Some(&app), "", 0), Decision::Accept);
        assert_eq!(ok(true, "restart", Some(&app), "web-app", 9), Decision::Accept);
        assert!(matches!(ok(false, "start", Some(&app), "", 0), Decision::Refuse(403, _)));
        assert!(matches!(ok(true, "reboot", Some(&app), "", 0), Decision::Refuse(400, _)));
        assert!(matches!(ok(true, "stop", None, "x", 0), Decision::Refuse(404, _)));
        assert!(matches!(ok(true, "stop", Some(&app), "other", 0), Decision::Refuse(400, _)));
        assert!(matches!(ok(true, "stop", Some(&app), "", 0), Decision::Refuse(400, _)));
        assert!(matches!(ok(true, "start", Some(&app), "", 10), Decision::Refuse(429, _)));
        for name in ["coolify-proxy", "coolify", "engine-postgres", "tailscale"] {
            let protected = container(name, Kind::System);
            assert!(
                matches!(ok(true, "start", Some(&protected), name, 0), Decision::Refuse(403, _)),
                "{name}"
            );
        }
    }

    #[test]
    fn maintenance_needs_admin_the_typed_word_and_stays_within_the_rate() {
        assert_eq!(decide_maintenance(true, "prune-builder", "onayla", 0), Decision::Accept);
        assert!(matches!(
            decide_maintenance(false, "prune-builder", "onayla", 0),
            Decision::Refuse(403, _)
        ));
        assert!(matches!(
            decide_maintenance(true, "prune-builder", "", 0),
            Decision::Refuse(400, _)
        ));
        assert!(matches!(
            decide_maintenance(true, "prune-builder", "ONAYLA", 0),
            Decision::Refuse(400, _)
        ));
        assert!(matches!(
            decide_maintenance(true, "prune-volumes", "onayla", 0),
            Decision::Refuse(400, _)
        ));
        assert!(matches!(
            decide_maintenance(true, "restart", "onayla", 0),
            Decision::Refuse(400, _)
        ));
        assert!(matches!(
            decide_maintenance(true, "prune-images", "onayla", 10),
            Decision::Refuse(429, _)
        ));
    }

    #[test]
    fn the_container_page_disables_actions_for_protected_names() {
        let protected = container("coolify-db", Kind::CoolifyCore);
        let page = container_page(&protected, None, Lookup::Ok, "c", &[]);
        assert!(
            page.contains("korumalı")
                && page.contains("disabled")
                && !page.contains("name=\"action\"")
        );
        let free = container("web-app", Kind::CoolifyApp);
        let owners = owners();
        let owner = owners.get("aaaaaaaaaaaaaaaaaaaa1111");
        let listed = ["aaaaaaaaaaaaaaaaaaaa1111".to_owned()];
        let page = container_page(&free, owner, Lookup::Ok, "c", &listed);
        assert!(page.contains("platformun kendi parçası") && !page.contains("name=\"action\""));
        assert!(matches!(
            decide(true, "start", Some(&free), "", 0, &listed),
            Decision::Refuse(403, _)
        ));
        let page = container_page(&free, owner, Lookup::Ok, "c\"d", &[]);
        assert!(
            page.contains("name=\"csrf\" value=\"c&quot;d\"") && page.contains("value=\"restart\"")
        );
    }

    #[test]
    fn the_history_escapes_everything() {
        let rows = vec![ActionRow {
            id: 1,
            container_id: "0123456789ab".into(),
            container_name: "<b>".into(),
            action: "stop".into(),
            requested_by: "<i>".into(),
            status: "failed".into(),
            detail: Some("<script>".into()),
            created_at: "2026-12-21T10:00:00Z".into(),
            finished_at: None,
        }];
        let html = actions_page(&rows);
        assert!(!html.contains("<b>") && !html.contains("<i>") && !html.contains("<script>"));
        assert!(!any_open(&rows));
    }
}
