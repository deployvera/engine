// SPDX-License-Identifier: AGPL-3.0-only
//! The Host pages: every container on the server (from the controller's snapshot), grouped on a
//! board by network, by owner kind or by DeployVera customer, plus the operator's start / stop /
//! restart requests and their history. The API never touches Docker: it reads the snapshot the
//! controller keeps in the database and queues requests the controller executes.

use super::owners::{Lookup, Owner};
use super::pages::{esc, pill};
use contract::host::{self, ActionRow, Container, Kind, Snapshot};
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write;

const COLS: i32 = 3;
const LEFT: i32 = 32;
const TOP: i32 = 36;
const GROUP_W: i32 = 320;
const COL_GAP: i32 = 24;
const HEAD_H: i32 = 44;
const PAD: i32 = 12;
const CARD_H: i32 = 110;
const CARD_GAP: i32 = 8;
const WIDTH: i32 = LEFT * 2 + COLS * GROUP_W + (COLS - 1) * COL_GAP;
const UNKNOWN_OWNER: &str = "sahibi bilinmiyor";
/// Network wires drawn per container: a container on a dozen networks stays readable.
const MAX_WIRES: usize = 3;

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
            Some("customer") => Group::Customer,
            _ => Group::Network,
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
    let label = match health {
        Some(health) if container.state == "running" => format!("running, {health}"),
        _ => container.state.clone(),
    };
    (class, label)
}

fn megabytes(bytes: u64) -> String {
    if bytes >= 1 << 30 {
        format!("{:.1} GB", bytes as f64 / f64::from(1u32 << 30))
    } else {
        format!("{} MB", bytes >> 20)
    }
}

/// The live part of a card: cpu, memory, restarts and Docker's status text.
pub fn stats_line(container: &Container) -> String {
    let mut parts = Vec::new();
    if let Some(cpu) = container.cpu_percent {
        parts.push(format!("cpu {cpu:.1}%"));
    }
    if let Some(mem) = container.mem_bytes {
        parts.push(megabytes(mem));
    }
    if container.restarts > 0 {
        parts.push(format!("restarts {}", container.restarts));
    }
    parts.push(container.status.clone());
    parts.join(" \u{b7} ")
}

fn owner_of<'a>(container: &Container, owners: &'a HashMap<String, Owner>) -> Option<&'a Owner> {
    container.resource_uuid.as_ref().and_then(|uuid| owners.get(uuid))
}

/// What a search matches: names, image and, for customer containers, the cached owner.
fn haystack(container: &Container, owners: &HashMap<String, Owner>) -> String {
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
    text.to_lowercase()
}

pub fn matches(container: &Container, owners: &HashMap<String, Owner>, query: &str) -> bool {
    let query = query.trim().to_lowercase();
    query.is_empty() || haystack(container, owners).contains(&query)
}

struct Placed<'a> {
    title: String,
    subtitle: String,
    members: Vec<&'a Container>,
}

fn group_key(
    container: &Container,
    mode: Group,
    owners: &HashMap<String, Owner>,
) -> (String, String) {
    match mode {
        Group::Network => (
            container.networks.first().cloned().unwrap_or_else(|| "(no network)".to_owned()),
            String::new(),
        ),
        Group::Owner => (container.kind.label().to_owned(), String::new()),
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
            (kind, _) => (kind.label().to_owned(), String::new()),
        },
    }
}

fn card(container: &Container, owners: &HashMap<String, Owner>, x: i32, y: i32) -> String {
    let (class, label) = state_look(container);
    let owner_line = match (container.kind, owner_of(container, owners)) {
        (Kind::CoolifyApp, Some(owner)) => {
            let service = owner.service_label.as_deref().unwrap_or(&owner.project);
            format!("{} \u{b7} {}", owner.customer, service)
        }
        (Kind::CoolifyApp, None) => UNKNOWN_OWNER.to_owned(),
        (kind, _) => kind.label().to_owned(),
    };
    let mut ports = container.ports.iter().take(2).cloned().collect::<Vec<_>>().join(", ");
    if container.ports.len() > 2 {
        ports.push_str(" ...");
    }
    format!(
        "<a class=\"node ct\" href=\"/host/c/{id}\" data-id=\"{id}\" data-q=\"{q}\" \
         style=\"left:{x}px;top:{y}px;width:{w}px;height:{CARD_H}px\">\
         <span class=\"row\"><span class=\"t mono\" title=\"{name}\">{name}</span>\
         <span class=\"pill js-state {class}\">{label}</span></span>\
         <span class=\"sub mono\" title=\"{image}\">{image}</span>\
         <span class=\"meta js-stats\">{stats}</span>\
         <span class=\"meta\">{owner} {ports}</span></a>",
        id = esc(&container.id),
        q = esc(&haystack(container, owners)),
        w = GROUP_W - 2 * PAD,
        name = esc(&container.name),
        label = esc(&label),
        image = esc(&container.image),
        stats = esc(&stats_line(container)),
        owner = esc(&owner_line),
        ports = esc(&ports),
    )
}

fn wire(x1: i32, y1: i32, x2: i32, y2: i32) -> String {
    let mid = (x1 + x2) / 2;
    format!(
        "<path class=\"wire thin\" d=\"M{x1} {y1}C{mid} {y1} {mid} {y2} {x2} {y2}\"/>\
         <circle class=\"dot\" cx=\"{x1}\" cy=\"{y1}\" r=\"3\"/>"
    )
}

/// The board for the (already filtered) containers: groups in `COLS` columns, each new group
/// under the shortest column; in network mode a container also gets a wire to each further
/// network it joins.
pub fn board(containers: &[&Container], owners: &HashMap<String, Owner>, mode: Group) -> String {
    if containers.is_empty() {
        return "<p>No containers match.</p>".to_owned();
    }
    let mut groups: BTreeMap<String, Placed> = BTreeMap::new();
    for &container in containers {
        let (title, subtitle) = group_key(container, mode, owners);
        let group = groups.entry(title.clone()).or_insert_with(|| Placed {
            title,
            subtitle,
            members: Vec::new(),
        });
        group.members.push(container);
    }
    if mode == Group::Network {
        // A network only joined as a second one still gets its box, so the wires have an end.
        for container in containers {
            for network in &container.networks {
                groups.entry(network.clone()).or_insert_with(|| Placed {
                    title: network.clone(),
                    subtitle: String::new(),
                    members: Vec::new(),
                });
            }
        }
    }
    let mut heights = [TOP; COLS as usize];
    let mut anchors: HashMap<String, (i32, i32)> = HashMap::new();
    let mut html = String::new();
    let mut spots: Vec<(i32, i32, &Placed)> = Vec::new();
    let ordered: Vec<&Placed> = groups.values().collect();
    for group in ordered {
        let col = (0..COLS as usize).min_by_key(|c| heights[*c]).unwrap_or(0);
        let x = LEFT + col as i32 * (GROUP_W + COL_GAP);
        let y = heights[col];
        let members =
            i32::try_from(group.members.len()).unwrap_or(i32::MAX / (CARD_H + CARD_GAP) - 1);
        let height = HEAD_H + members * (CARD_H + CARD_GAP) + PAD;
        heights[col] = y + height + COL_GAP;
        anchors.insert(group.title.clone(), (x, y + HEAD_H / 2));
        spots.push((x, y, group));
        let _ = write!(
            html,
            "<div class=\"group\" style=\"left:{x}px;top:{y}px;width:{GROUP_W}px;height:{height}px\">\
             <span class=\"gt\">{}</span><span class=\"gs\">{}</span></div>",
            esc(&group.title),
            esc(&[group.members.len().to_string(), group.subtitle.clone()]
                .iter()
                .filter(|part| !part.is_empty())
                .cloned()
                .collect::<Vec<_>>()
                .join(" \u{b7} ")),
        );
    }
    let mut wires = String::new();
    for (x, y, group) in &spots {
        for (i, container) in group.members.iter().enumerate() {
            let cy = y + HEAD_H + i32::try_from(i).unwrap_or(0) * (CARD_H + CARD_GAP);
            let cx = x + PAD;
            html.push_str(&card(container, owners, cx, cy));
            if mode != Group::Network {
                continue;
            }
            for other in container.networks.iter().skip(1).take(MAX_WIRES) {
                let Some((ax, ay)) = anchors.get(other) else { continue };
                let mid = cy + CARD_H / 2;
                if *ax > *x {
                    wires.push_str(&wire(cx + GROUP_W - 2 * PAD, mid, *ax, *ay));
                } else if *ax < *x {
                    wires.push_str(&wire(cx, mid, ax + GROUP_W, *ay));
                }
            }
        }
    }
    let height = heights.iter().max().copied().unwrap_or(TOP) + COL_GAP;
    format!(
        "<div class=\"board\" data-live=\"1\"><div class=\"plane\" style=\"width:{WIDTH}px;height:{height}px\">\
         <svg width=\"{WIDTH}\" height=\"{height}\" viewBox=\"0 0 {WIDTH} {height}\" aria-hidden=\"true\">{wires}</svg>\
         {html}</div></div>"
    )
}

/// How old the snapshot is, as a line above the board.
pub fn age_line(age: Option<f64>) -> String {
    age_line_within(age, host::STALE_SECS, "snapshot")
}

/// The same line for anything collected on its own schedule (`limit` seconds before it is stale).
pub fn age_line_within(age: Option<f64>, limit: f64, what: &str) -> String {
    match age {
        None => {
            pill("warn", &format!("no {what} yet: the controller collects while this page is open"))
        }
        Some(secs) if secs > limit => {
            pill("bad", &format!("stale: collected {secs:.0} s ago, the controller may be down"))
        }
        Some(secs) => pill("ok", &format!("collected {secs:.0} s ago")),
    }
}

/// Restart counts, cpu and memory come from a slower pass than the container list.
fn detail_note(age: Option<u64>) -> String {
    match age {
        Some(secs) => pill("mute", &format!("cpu, memory and restarts: {secs} s old")),
        None => pill("mute", "cpu, memory and restarts: still being collected"),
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
            "<p class=\"note\">sahibi bilinmiyor: the owner lookup is not configured on this engine.</p>"
        }
        Lookup::Failed => "<p class=\"note\">sahip bilgisi alınamadı</p>",
        Lookup::Ok => "",
    }
}

pub fn host_page(
    snapshot: &Snapshot,
    age: Option<f64>,
    owners: &HashMap<String, Owner>,
    status: Lookup,
    mode: Group,
    query: &str,
) -> String {
    let shown: Vec<&Container> =
        snapshot.containers.iter().filter(|c| matches(c, owners, query)).collect();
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
          placeholder=\"search email, customer, project, name\" autocomplete=\"off\">\
         <button>Search</button></form>\
         <span class=\"tabs\">{}{}{}</span>\
         <span id=\"host-age\">{}</span>\
         <a href=\"/host/actions\">Action history</a></div>{}{}\
         <script src=\"/static/canvas.js\" defer></script>",
        tab(Group::Network, "By network"),
        tab(Group::Owner, "By owner"),
        tab(Group::Customer, "By customer"),
        age_html,
        owner_note(status),
        board(&shown, owners, mode),
        group = mode.key(),
        query = esc(query),
    )
}

/// Percent-encoding for the query value of a link.
fn url_encode(text: &str) -> String {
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

fn row(label: &str, value: &str) -> String {
    format!("<tr><th>{label}</th><td>{}</td></tr>", esc(value))
}

/// One container, its owner and the three action forms (or the reason it is protected).
pub fn container_page(
    container: &Container,
    owner: Option<&Owner>,
    status: Lookup,
    csrf: &str,
) -> String {
    let (class, label) = state_look(container);
    let mut out = format!(
        "<p><a href=\"/host\">&larr; Host</a></p><table><tr><th>State</th><td>{}</td></tr>",
        pill(class, &label)
    );
    let none = "-".to_owned();
    out.push_str(&row("Name", &container.name));
    out.push_str(&row("Id", &container.id));
    out.push_str(&row("Image", &container.image));
    out.push_str(&row("Owner", container.kind.label()));
    out.push_str(&row("Coolify resource", container.resource_uuid.as_ref().unwrap_or(&none)));
    out.push_str(&row("Networks", &container.networks.join(", ")));
    out.push_str(&row("Ports", &container.ports.join(", ")));
    out.push_str(&row("Restarts", &container.restarts.to_string()));
    out.push_str(&row("Status", &container.status));
    out.push_str(&row("Started", container.started_at.as_ref().unwrap_or(&none)));
    out.push_str(&row("Stats", &stats_line(container)));
    if container.kind == Kind::CoolifyApp {
        match owner {
            Some(owner) => {
                out.push_str(&row("Customer", &owner.customer));
                out.push_str(&row("Email", &owner.email));
                out.push_str(&row("Service", owner.service_label.as_ref().unwrap_or(&none)));
                out.push_str(&row("Plan", &owner.plan));
                out.push_str(&row("Project", &owner.project));
            }
            None => out.push_str(&row("Customer", UNKNOWN_OWNER)),
        }
    }
    out.push_str("</table>");
    if let Some(uuid) = &container.resource_uuid {
        let _ =
            write!(out, "<p><a href=\"/coolify?q={}\">Open in the Coolify view</a></p>", esc(uuid));
    }
    out.push_str(owner_note(status));
    out.push_str("<h2>Actions</h2>");
    if let Some(reason) = host::protected_reason(&container.name, container.kind) {
        let _ = write!(
            out,
            "<p><span class=\"pill mute\">protected</span> {}</p>\
             <p><button disabled>Start</button> <button disabled>Stop</button> <button disabled>Restart</button></p>",
            esc(reason)
        );
        return out;
    }
    let form = |action: &str, confirm: bool| {
        let field = if confirm {
            format!(
                "<input name=\"confirm\" autocomplete=\"off\" required placeholder=\"type {} to confirm\">",
                esc(&container.name)
            )
        } else {
            String::new()
        };
        format!(
            "<form class=\"act\" method=\"post\" action=\"/host/actions\">{}\
             <input type=\"hidden\" name=\"container\" value=\"{}\">\
             <input type=\"hidden\" name=\"action\" value=\"{action}\">{field}\
             <button>{}</button></form>",
            super::pages::csrf_field(csrf),
            esc(&container.id),
            action[..1].to_uppercase() + &action[1..],
        )
    };
    out.push_str(&form("start", false));
    out.push_str(&form("stop", true));
    out.push_str(&form("restart", true));
    out
}

fn action_pill(status: &str) -> String {
    let class = match status {
        "done" => "ok",
        "failed" | "refused" => "bad",
        _ => "warn",
    };
    pill(class, status)
}

/// The last requests, newest first. `refresh` adds a 5 second reload while one is still open.
pub fn actions_page(rows: &[ActionRow]) -> String {
    if rows.is_empty() {
        return "<p><a href=\"/host\">&larr; Host</a></p><p>No actions yet.</p>".to_owned();
    }
    let mut out = String::from(
        "<p><a href=\"/host\">&larr; Host</a></p><table><tr><th>#</th><th>When (UTC)</th>\
         <th>Container</th><th>Action</th><th>By</th><th>Status</th><th>Detail</th></tr>",
    );
    for row in rows {
        let _ = write!(
            out,
            "<tr><td>{}</td><td class=\"mono\">{}</td><td class=\"mono\">{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            row.id,
            esc(&row.created_at),
            esc(&row.container_name),
            esc(&row.action),
            esc(&row.requested_by),
            action_pill(&row.status),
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
        return Decision::Refuse(403, "host maintenance needs a token with the admin scope".into());
    }
    if !host::is_maintenance(action) {
        return Decision::Refuse(400, "unknown maintenance action".into());
    }
    if confirm != host::CONFIRM_WORD {
        return Decision::Refuse(400, format!("type {} to confirm", host::CONFIRM_WORD));
    }
    if accepted_last_minute >= host::RATE_PER_MINUTE {
        return Decision::Refuse(429, "too many actions in the last minute".into());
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
) -> Decision {
    if !is_admin {
        return Decision::Refuse(403, "container actions need a token with the admin scope".into());
    }
    if !host::ACTIONS.contains(&action) {
        return Decision::Refuse(400, "unknown action".into());
    }
    let Some(container) = container else {
        return Decision::Refuse(404, "no such container in the latest snapshot".into());
    };
    if let Some(reason) = host::protected_reason(&container.name, container.kind) {
        return Decision::Refuse(403, format!("protected: {reason}"));
    }
    if action != "start" && confirm != container.name {
        return Decision::Refuse(400, "the typed name does not match the container".into());
    }
    if accepted_last_minute >= host::RATE_PER_MINUTE {
        return Decision::Refuse(429, "too many actions in the last minute".into());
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
            },
        )])
    }

    #[test]
    fn the_board_escapes_names_owners_and_images() {
        let mut hostile = container("<img src=x onerror=1>", Kind::CoolifyApp);
        hostile.image = "\"><script>".into();
        let html = board(&[&hostile], &owners(), Group::Customer);
        assert!(!html.contains("<img") && !html.contains("<script>") && !html.contains("DV-<1>"));
        assert!(html.contains("DV-&lt;1&gt;") && html.contains("a@example.com"));
        assert!(html.contains("href=\"/host/c/0123456789ab\""));
    }

    #[test]
    fn customer_grouping_names_unknown_owners_and_wires_follow_networks() {
        let known = container("one", Kind::CoolifyApp);
        let mut unknown = container("two", Kind::CoolifyApp);
        unknown.resource_uuid = Some("zzzzzzzzzzzzzzzzzzzz9999".into());
        let html = board(&[&known, &unknown], &owners(), Group::Customer);
        assert!(html.contains("sahibi bilinmiyor") && html.contains("DV-&lt;1&gt;"));
        let network = board(&[&known, &unknown], &owners(), Group::Network);
        assert!(network.contains("<path"), "a container on two networks gets a wire");
    }

    #[test]
    fn search_runs_over_cached_owners() {
        let one = container("one", Kind::CoolifyApp);
        assert!(matches(&one, &owners(), "A@EXAMPLE.com"));
        assert!(matches(&one, &owners(), "dv-<1>"));
        assert!(!matches(&one, &owners(), "nobody"));
        assert!(matches(&one, &HashMap::new(), ""));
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
            decide(admin, action, c, confirm, recent)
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
        let page = container_page(&protected, None, Lookup::Ok, "c");
        assert!(
            page.contains("protected")
                && page.contains("disabled")
                && !page.contains("name=\"action\"")
        );
        let free = container("web-app", Kind::CoolifyApp);
        let page =
            container_page(&free, owners().get("aaaaaaaaaaaaaaaaaaaa1111"), Lookup::Ok, "c\"d");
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
