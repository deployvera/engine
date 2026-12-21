// SPDX-License-Identifier: AGPL-3.0-only
//! The Workloads table (engine workloads and every Coolify application, database and service in
//! one list), the Coolify resource detail page and the Erişim (access map) page. Pure functions
//! over data the handlers already fetched; every text goes through `esc`, and Coolify data only
//! arrives allow-listed (see `coolify::pick`), so no secret can be drawn here.

use super::coolify::{Data, Item};
use super::coolify_view::status_pill;
use super::owners::Owner;
use super::pages::{esc, pill, source_line, state, state_pill};
use super::traffic::{Report, Stat};
use super::verify::parse_utc;
use contract::host::Snapshot;
use contract::model::Workload;
use std::collections::HashMap;
use std::fmt::Write;

#[derive(Debug, Clone, PartialEq)]
pub struct Deploy {
    pub status: String,
    pub commit: String,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    pub uuid: String,
    pub name: String,
    /// `engine`, `app`, `db` or `service`.
    pub kind: &'static str,
    pub customer: String,
    pub email: String,
    pub owner: String,
    pub status_html: String,
    /// `running`, `stopped` or `other`: what the status filter compares.
    pub state: &'static str,
    pub domains: Vec<String>,
    pub source: String,
    pub deploy: Option<Deploy>,
    pub container: Option<String>,
    pub requests: Option<u64>,
    pub s5xx: Option<u64>,
    pub href: String,
}

fn state_word(status: &str) -> &str {
    status.split(':').next().unwrap_or("")
}

fn state_of(status: &str) -> &'static str {
    match state_word(status) {
        "running" | "live" => "running",
        "exited" | "stopped" => "stopped",
        _ => "other",
    }
}

fn owner_text(owner: Option<&Owner>) -> (String, String, String) {
    match owner {
        Some(o) => {
            let plan =
                if o.plan.is_empty() { String::new() } else { format!(" \u{b7} {}", o.plan) };
            (format!("{}{plan}", o.customer), o.customer.clone(), o.email.clone())
        }
        None => ("-".to_owned(), String::new(), String::new()),
    }
}

/// The newest deployment of an application, matched by its name.
pub fn last_deploy(data: &Data, name: &str) -> Option<Deploy> {
    data.deployments
        .iter()
        .filter(|d| d.get("application").is_some_and(|a| a == name))
        .max_by_key(|d| d.get("created_at").cloned().unwrap_or_default())
        .map(|d| Deploy {
            status: d.get("status").cloned().unwrap_or_default(),
            commit: d.get("commit").map(|c| c.chars().take(7).collect()).unwrap_or_default(),
            created_at: d.get("created_at").cloned().unwrap_or_default(),
        })
}

fn domains_of(item: &Item) -> Vec<String> {
    item.get("fqdn")
        .map(|f| f.split(',').map(str::trim).filter(|d| !d.is_empty()).map(str::to_owned).collect())
        .unwrap_or_default()
}

pub fn rows(
    workloads: &[Workload],
    data: Option<&Data>,
    snapshot: &Snapshot,
    owners: &HashMap<String, Owner>,
    traffic: Option<&Report>,
) -> Vec<Row> {
    let mut out = Vec::new();
    for w in workloads {
        let source = w.source.as_ref().map_or_else(
            || if w.image.is_empty() { "-".to_owned() } else { w.image.clone() },
            |s| source_line(Some(s)),
        );
        out.push(Row {
            uuid: String::new(),
            name: w.id.clone(),
            kind: "engine",
            customer: String::new(),
            email: String::new(),
            owner: "-".to_owned(),
            status_html: pill(state_pill(w), &state(w)),
            state: state_of(&state(w)),
            domains: w.hosts.clone(),
            source,
            deploy: w.current_release.map(|n| Deploy {
                status: "release".to_owned(),
                commit: format!("#{n}"),
                created_at: String::new(),
            }),
            container: None,
            requests: None,
            s5xx: None,
            href: format!("/workloads/{}", w.id),
        });
    }
    let Some(data) = data else { return out };
    let kinds = [("app", &data.applications), ("db", &data.databases), ("service", &data.services)];
    for (kind, items) in kinds {
        for item in items {
            let Some(uuid) = item.get("uuid") else { continue };
            let status = item.get("status").map_or("", String::as_str);
            let (owner, customer, email) = owner_text(owners.get(uuid));
            let source = match kind {
                "app" => format!(
                    "{} @ {}",
                    item.get("git_repository").map_or("-", String::as_str),
                    item.get("git_branch").map_or("-", String::as_str)
                ),
                "db" => item.get("image").or_else(|| item.get("type")).cloned().unwrap_or_default(),
                _ => item.get("description").cloned().unwrap_or_default(),
            };
            let name = item.get("name").cloned().unwrap_or_else(|| uuid.clone());
            let stat = traffic.and_then(|r| r.traffic.get(uuid));
            out.push(Row {
                deploy: if kind == "app" { last_deploy(data, &name) } else { None },
                container: snapshot
                    .containers
                    .iter()
                    .find(|c| c.resource_uuid.as_deref() == Some(uuid.as_str()))
                    .map(|c| c.id.clone()),
                requests: traffic.filter(|_| kind != "db").map(|_| stat.map_or(0, |s| s.requests)),
                s5xx: traffic.filter(|_| kind != "db").map(|_| stat.map_or(0, |s| s.s5xx)),
                uuid: uuid.clone(),
                name,
                kind,
                customer,
                email,
                owner,
                status_html: status_pill(status),
                state: state_of(status),
                domains: domains_of(item),
                source,
                href: format!("/workloads/coolify/{uuid}"),
            });
        }
    }
    out
}

#[derive(Debug, Clone, Default)]
pub struct Filter {
    pub kind: String,
    pub status: String,
    pub q: String,
    pub sort: String,
    pub desc: bool,
}

fn haystack(row: &Row) -> String {
    format!("{} {} {} {} {}", row.name, row.domains.join(" "), row.customer, row.email, row.source)
        .to_lowercase()
}

pub fn apply(mut rows: Vec<Row>, filter: &Filter) -> Vec<Row> {
    let q = filter.q.trim().to_lowercase();
    rows.retain(|r| {
        (filter.kind.is_empty() || r.kind == filter.kind)
            && (filter.status.is_empty() || r.state == filter.status)
            && (q.is_empty() || haystack(r).contains(&q))
    });
    let key = |r: &Row| -> (String, u64) {
        match filter.sort.as_str() {
            "kind" => (r.kind.to_owned(), 0),
            "owner" => (r.owner.to_lowercase(), 0),
            "status" => (r.state.to_owned(), 0),
            "deploy" => (r.deploy.as_ref().map(|d| d.created_at.clone()).unwrap_or_default(), 0),
            "requests" => (String::new(), r.requests.unwrap_or(0)),
            "errors" => (String::new(), r.s5xx.unwrap_or(0)),
            _ => (r.name.to_lowercase(), 0),
        }
    };
    rows.sort_by(|a, b| key(a).cmp(&key(b)).then_with(|| a.name.cmp(&b.name)));
    if filter.desc {
        rows.reverse();
    }
    rows
}

pub fn age(created_at: &str, now: i64) -> String {
    let Some(then) = parse_utc(created_at) else { return "-".to_owned() };
    let secs = (now - then).max(0);
    match secs {
        0..=119 => format!("{secs} s"),
        120..=7199 => format!("{} min", secs / 60),
        7200..=172_799 => format!("{} h", secs / 3600),
        _ => format!("{} d", secs / 86_400),
    }
}

pub fn deploy_cell(d: Option<&Deploy>, now: i64) -> String {
    let Some(d) = d else { return "-".to_owned() };
    if d.created_at.is_empty() {
        return format!("<span class=\"mono\">{}</span>", esc(&d.commit));
    }
    let class = match d.status.as_str() {
        "finished" | "success" => "ok",
        "failed" | "cancelled-by-user" | "error" => "bad",
        _ => "warn",
    };
    format!(
        "{} <span class=\"mono\">{}</span> <span class=\"meta\">{}</span>",
        pill(class, &d.status),
        esc(&d.commit),
        esc(&age(&d.created_at, now))
    )
}

/// The table, its filter form, and sort links that keep the filter (all server-side, no script).
pub fn workloads_page(rows: &[Row], filter: &Filter, now: i64, traffic_on: bool) -> String {
    let link = |col: &str, label: &str| {
        let desc = filter.sort == col && !filter.desc;
        let arrow = if filter.sort == col {
            if filter.desc { " \u{25be}" } else { " \u{25b4}" }
        } else {
            ""
        };
        format!(
            "<th><a href=\"/workloads?kind={}&amp;status={}&amp;q={}&amp;sort={col}&amp;dir={}\">{label}{arrow}</a></th>",
            esc(&filter.kind),
            esc(&filter.status),
            esc(&filter.q),
            if desc { "desc" } else { "asc" }
        )
    };
    let option = |value: &str, label: &str, current: &str| {
        format!(
            "<option value=\"{value}\"{}>{label}</option>",
            if value == current { " selected" } else { "" }
        )
    };
    let mut out = format!(
        "<form method=\"get\" action=\"/workloads\" class=\"find\">\
         <select name=\"kind\">{}{}{}{}{}</select><select name=\"status\">{}{}{}{}</select>\
         <input name=\"q\" value=\"{}\" maxlength=\"80\" placeholder=\"search name, domain, customer, email\">\
         <input type=\"hidden\" name=\"sort\" value=\"{}\"><input type=\"hidden\" name=\"dir\" value=\"{}\">\
         <button>Filter</button> <a href=\"/access\">Erişim</a></form>",
        option("", "all kinds", &filter.kind),
        option("engine", "engine", &filter.kind),
        option("app", "apps", &filter.kind),
        option("db", "databases", &filter.kind),
        option("service", "services", &filter.kind),
        option("", "any status", &filter.status),
        option("running", "running", &filter.status),
        option("stopped", "stopped", &filter.status),
        option("other", "other", &filter.status),
        esc(&filter.q),
        esc(&filter.sort),
        if filter.desc { "desc" } else { "asc" },
    );
    if rows.is_empty() {
        out.push_str("<p>Nothing matches.</p>");
        return out;
    }
    let _ = write!(
        out,
        "<table><tr>{}{}{}{}<th>Domains</th><th>Source</th>{}<th>Container</th>{}</tr>",
        link("name", "Name"),
        link("kind", "Kind"),
        link("owner", "Owner"),
        link("status", "Status"),
        link("deploy", "Last deployment"),
        if traffic_on {
            format!("{}{}", link("requests", "Req 24h"), link("errors", "5xx 24h"))
        } else {
            String::new()
        },
    );
    for r in rows {
        let domains = r.domains.iter().take(3).map(|d| esc(d)).collect::<Vec<_>>().join("<br>");
        let more = r.domains.len().saturating_sub(3);
        let domains = if more > 0 { format!("{domains}<br>+{more}") } else { domains };
        let container = r.container.as_ref().map_or("-".to_owned(), |id| {
            format!("<a class=\"mono\" href=\"/host/c/{0}\">{0}</a>", esc(id))
        });
        let traffic = if traffic_on {
            let cell =
                |v: Option<u64>| v.map_or("<td></td>".to_owned(), |n| format!("<td>{n}</td>"));
            format!("{}{}", cell(r.requests), cell(r.s5xx))
        } else {
            String::new()
        };
        let _ = write!(
            out,
            "<tr><td><a class=\"mono\" href=\"{}\">{}</a></td><td>{}</td><td>{}</td><td>{}</td><td class=\"mono\">{domains}</td>\
             <td class=\"mono\">{}</td><td>{}</td><td>{container}</td>{traffic}</tr>",
            esc(&r.href),
            esc(&r.name),
            r.kind,
            esc(&r.owner),
            r.status_html,
            esc(&r.source),
            deploy_cell(r.deploy.as_ref(), now),
        );
    }
    out.push_str("</table>");
    out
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

/// One Coolify resource: every allow-listed field, where it lives, deployments, backups, its
/// containers, the owner and traffic over 1, 7 and 30 days (`None`: not available yet).
pub fn coolify_detail(
    uuid: &str,
    data: &Data,
    snapshot: &Snapshot,
    owner: Option<&Owner>,
    traffic: &[(u32, Option<&Report>)],
    now: i64,
) -> Option<(String, String)> {
    let found = data
        .applications
        .iter()
        .map(|i| ("application", i))
        .chain(data.databases.iter().map(|i| ("database", i)))
        .chain(data.services.iter().map(|i| ("service", i)))
        .find(|(_, i)| i.get("uuid").is_some_and(|u| u == uuid))?;
    let (kind, item) = found;
    let name = item.get("name").cloned().unwrap_or_else(|| uuid.to_owned());
    let mut out = format!(
        "<p>{} {}</p>",
        esc(kind),
        status_pill(item.get("status").map_or("", String::as_str))
    );
    match owner {
        Some(o) => {
            let _ = write!(
                out,
                "<p>Owner: {} \u{b7} {} \u{b7} {}</p>",
                esc(&o.customer),
                esc(&o.email),
                esc(&o.plan)
            );
        }
        None => out.push_str("<p>Owner: sahibi bilinmiyor</p>"),
    }
    out.push_str("<h2>Fields</h2>");
    out.push_str(&kv_table(item));
    if let Some(env_id) = item.get("environment_id") {
        for project in &data.projects {
            for env in project.environments.iter().filter(|e| e.get("id") == Some(env_id)) {
                let _ = write!(
                    out,
                    "<p>Project: {} / environment: {}</p>",
                    esc(project.item.get("name").map_or("?", String::as_str)),
                    esc(env.get("name").map_or("?", String::as_str))
                );
            }
        }
    }
    let containers: Vec<_> =
        snapshot.containers.iter().filter(|c| c.resource_uuid.as_deref() == Some(uuid)).collect();
    out.push_str("<h2>Containers</h2>");
    if containers.is_empty() {
        out.push_str("<p>No container carries this uuid.</p>");
    }
    for c in containers {
        let _ = write!(
            out,
            "<p><a class=\"mono\" href=\"/host/c/{}\">{}</a> {}</p>",
            esc(&c.id),
            esc(&c.name),
            pill(super::host::state_look(c).0, &c.state)
        );
    }
    let schedules: Vec<_> = data.backups.iter().filter(|b| b.database == uuid).collect();
    if !schedules.is_empty() {
        out.push_str("<h2>Backups</h2>");
        for b in schedules {
            out.push_str(&kv_table(&b.item));
            out.push_str(
                "<table><tr><th>Status</th><th>Size</th><th>Created</th><th>Finished</th></tr>",
            );
            for e in b.executions.iter().take(10) {
                let cell = |k: &str| esc(e.get(k).map_or("-", String::as_str));
                let _ = write!(
                    out,
                    "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                    cell("status"),
                    cell("size"),
                    cell("created_at"),
                    cell("finished_at")
                );
            }
            out.push_str("</table>");
        }
    }
    if kind == "application" {
        let mut deploys: Vec<_> = data
            .deployments
            .iter()
            .filter(|d| d.get("application").is_some_and(|a| *a == name))
            .collect();
        deploys.sort_by(|a, b| b.get("created_at").cmp(&a.get("created_at")));
        out.push_str("<h2>Deployments</h2>");
        if deploys.is_empty() {
            out.push_str("<p>None in Coolify's recent deployment list.</p>");
        } else {
            out.push_str(
                "<table><tr><th>Status</th><th>Commit</th><th>Created</th><th>Age</th></tr>",
            );
            for d in deploys.iter().take(20) {
                let cell = |k: &str| esc(d.get(k).map_or("-", String::as_str));
                let _ = write!(
                    out,
                    "<tr><td>{}</td><td class=\"mono\">{}</td><td>{}</td><td>{}</td></tr>",
                    cell("status"),
                    esc(&d
                        .get("commit")
                        .map(|c| c.chars().take(7).collect::<String>())
                        .unwrap_or_default()),
                    cell("created_at"),
                    esc(&age(d.get("created_at").map_or("", String::as_str), now))
                );
            }
            out.push_str("</table>");
        }
    }
    if kind != "database" {
        out.push_str("<h2>Traffic</h2><table><tr><th>Range</th><th>Requests</th><th>4xx</th><th>5xx</th><th>Avg</th><th>Unique IPs</th></tr>");
        for (days, report) in traffic {
            let _ = write!(out, "<tr><th>{days} d</th>");
            match report {
                Some(r) => out.push_str(&traffic_cell(r.traffic.get(uuid))),
                None => out.push_str("<td colspan=\"5\">not available</td>"),
            }
            out.push_str("</tr>");
        }
        out.push_str("</table>");
    }
    Some((name, out))
}

/// Emoji flag of an ISO 3166 code; a globe for anything else.
pub fn flag(code: &str) -> String {
    let letters: Vec<char> = code.chars().collect();
    if letters.len() == 2 && letters.iter().all(char::is_ascii_uppercase) {
        letters.iter().filter_map(|c| char::from_u32(0x1F1E6 + (*c as u32 - 'A' as u32))).collect()
    } else {
        "\u{1f310}".to_owned()
    }
}

fn bar(value: u64, max: u64) -> String {
    let pct = (value * 100).checked_div(max).unwrap_or(0);
    format!("<span class=\"hbar\"><i style=\"width:{pct}%\"></i></span>")
}

fn rate(part: u64, whole: u64) -> String {
    if whole == 0 { "-".to_owned() } else { format!("{:.1}%", part as f64 * 100.0 / whole as f64) }
}

/// The access map: totals, countries as bars, the busiest resources and a per-customer roll-up.
pub fn access_page(
    days: u32,
    report: &Report,
    data: &Data,
    owners: &HashMap<String, Owner>,
) -> String {
    let mut out = String::from("<div class=\"tabs\">");
    for d in super::traffic::RANGES {
        let label = if d == 1 { "24 h".to_owned() } else { format!("{d} d") };
        let on = if d == days { " class=\"on\"" } else { "" };
        let _ = write!(out, "<a{on} href=\"/access?days={d}\">{label}</a>");
    }
    out.push_str("</div>");
    let _ = write!(
        out,
        "<p>{} requests \u{b7} {} unique IPs</p>",
        report.totals.requests, report.totals.unique_ips
    );
    let max = report.totals.countries.iter().map(|c| c.1).max().unwrap_or(0);
    out.push_str("<h2>Countries</h2><table>");
    for (code, requests) in &report.totals.countries {
        let _ = write!(
            out,
            "<tr><td>{} {}</td><td>{}</td><td>{}</td></tr>",
            flag(code),
            esc(code),
            requests,
            bar(*requests, max)
        );
    }
    out.push_str("</table>");
    let names: HashMap<&str, (&str, &str)> = data
        .applications
        .iter()
        .map(|i| ("app", i))
        .chain(data.services.iter().map(|i| ("service", i)))
        .filter_map(|(kind, i)| Some((i.get("uuid")?.as_str(), (i.get("name")?.as_str(), kind))))
        .collect();
    let mut ranked: Vec<(&String, &Stat)> = report.traffic.iter().collect();
    ranked.sort_by(|a, b| b.1.requests.cmp(&a.1.requests).then_with(|| a.0.cmp(b.0)));
    let top = ranked.first().map_or(0, |r| r.1.requests);
    out.push_str("<h2>Busiest resources</h2><table><tr><th>Resource</th><th>Owner</th><th>Requests</th><th></th><th>4xx</th><th>5xx</th><th>Avg</th><th>Last request</th></tr>");
    for (uuid, s) in ranked.iter().take(20) {
        let (name, kind) = names.get(uuid.as_str()).copied().unwrap_or((uuid.as_str(), "?"));
        let owner = owners.get(*uuid).map_or("-".to_owned(), |o| o.customer.clone());
        let _ = write!(
            out,
            "<tr><td><a class=\"mono\" href=\"/workloads/coolify/{}\">{}</a> <span class=\"meta\">{}</span></td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{:.0} ms</td><td class=\"meta\">{}</td></tr>",
            esc(uuid),
            esc(name),
            kind,
            esc(&owner),
            s.requests,
            bar(s.requests, top),
            rate(s.s4xx, s.requests),
            rate(s.s5xx, s.requests),
            s.avg_ms,
            esc(s.last_request_at.as_deref().unwrap_or("-"))
        );
    }
    out.push_str("</table>");
    let mut by_customer: HashMap<String, (u64, u64, u64)> = HashMap::new();
    for (uuid, s) in &report.traffic {
        let customer =
            owners.get(uuid).map_or_else(|| "sahibi bilinmiyor".to_owned(), |o| o.customer.clone());
        let e = by_customer.entry(customer).or_default();
        e.0 += s.requests;
        e.1 += s.s4xx;
        e.2 += s.s5xx;
    }
    let mut customers: Vec<_> = by_customer.into_iter().collect();
    customers.sort_by(|a, b| b.1.0.cmp(&a.1.0).then_with(|| a.0.cmp(&b.0)));
    let cmax = customers.first().map_or(0, |c| c.1.0);
    out.push_str("<h2>By customer</h2><table><tr><th>Customer</th><th>Requests</th><th></th><th>4xx</th><th>5xx</th></tr>");
    for (customer, (requests, s4, s5)) in customers.iter().take(50) {
        let _ = write!(
            out,
            "<tr><td>{}</td><td>{requests}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            esc(customer),
            bar(*requests, cmax),
            rate(*s4, *requests),
            rate(*s5, *requests)
        );
    }
    out.push_str("</table>");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::coolify::{APPLICATION, DATABASE, DEPLOYMENT, pick};
    use contract::host::{Container, Kind};

    const A: &str = "aaaaaaaaaaaaaaaaaaaa1111";
    const D: &str = "bbbbbbbbbbbbbbbbbbbb2222";

    fn data() -> Data {
        Data {
            applications: vec![pick(
                &serde_json::json!({"uuid": A, "name": "shop <b>", "fqdn": "https://a.example.com,https://b.example.com",
                "git_repository": "https://bot:pw@github.com/acme/shop.git", "git_branch": "main", "status": "running:healthy",
                "private_key": "KEY-SECRET"}),
                APPLICATION,
            )],
            databases: vec![pick(
                &serde_json::json!({"uuid": D, "name": "main-db", "type": "postgres", "status": "exited:unhealthy", "is_public": false}),
                DATABASE,
            )],
            deployments: vec![
                pick(
                    &serde_json::json!({"deployment_uuid": "d1", "application_name": "shop <b>", "status": "finished", "commit": "abcdef1234567", "created_at": "2026-12-21 10:00:00"}),
                    DEPLOYMENT,
                ),
                pick(
                    &serde_json::json!({"deployment_uuid": "d2", "application_name": "shop <b>", "status": "failed", "commit": "0000000aaaa", "created_at": "2026-12-20 10:00:00"}),
                    DEPLOYMENT,
                ),
            ],
            ..Data::default()
        }
    }

    fn container() -> Container {
        Container {
            id: "0123456789ab".into(),
            name: format!("{A}-1"),
            image: "i".into(),
            kind: Kind::CoolifyApp,
            resource_uuid: Some(A.into()),
            networks: vec![],
            ports: vec![],
            state: "running".into(),
            health: None,
            restarts: 0,
            status: String::new(),
            started_at: None,
            cpu_percent: None,
            mem_bytes: None,
            mem_limit: None,
            uses: Vec::new(),
        }
    }

    fn owners() -> HashMap<String, Owner> {
        HashMap::from([(
            A.to_owned(),
            Owner {
                kind: "app".into(),
                customer: "DV-1".into(),
                email: "a@example.com".into(),
                service_label: None,
                plan: "pro".into(),
                project: "p".into(),
                links: Vec::new(),
            },
        )])
    }

    fn report() -> Report {
        let mut r = Report::default();
        r.traffic.insert(
            A.to_owned(),
            Stat {
                requests: 200,
                s4xx: 10,
                s5xx: 2,
                avg_ms: 30.0,
                unique_ips: 9,
                countries: vec![("TR".into(), 150)],
                ..Stat::default()
            },
        );
        r.totals = super::super::traffic::Totals {
            requests: 200,
            unique_ips: 9,
            countries: vec![("TR".into(), 150), ("??".into(), 50)],
        };
        r
    }

    fn all() -> Vec<Row> {
        let snap = Snapshot { containers: vec![container()], facts: None, detail_age_secs: None };
        rows(&[], Some(&data()), &snap, &owners(), Some(&report()))
    }

    #[test]
    fn rows_join_owner_deploy_container_and_traffic() {
        let rows = all();
        let app = rows.iter().find(|r| r.kind == "app").unwrap();
        assert_eq!(app.owner, "DV-1 \u{b7} pro");
        assert_eq!(app.domains, ["https://a.example.com", "https://b.example.com"]);
        assert_eq!(
            app.deploy.as_ref().unwrap().commit,
            "abcdef1",
            "newest deployment, short commit"
        );
        assert_eq!(app.container.as_deref(), Some("0123456789ab"));
        assert_eq!((app.requests, app.s5xx), (Some(200), Some(2)));
        let db = rows.iter().find(|r| r.kind == "db").unwrap();
        assert_eq!((db.requests, db.container.clone(), db.state), (None, None, "stopped"));
        assert!(!format!("{rows:?}").contains("pw@"), "no credentials in the repository url");
    }

    #[test]
    fn filter_search_and_sort_work_server_side() {
        let f = |kind: &str, status: &str, q: &str, sort: &str, desc: bool| {
            apply(
                all(),
                &Filter {
                    kind: kind.into(),
                    status: status.into(),
                    q: q.into(),
                    sort: sort.into(),
                    desc,
                },
            )
            .iter()
            .map(|r| r.name.clone())
            .collect::<Vec<_>>()
        };
        assert_eq!(f("app", "", "", "", false), ["shop <b>"]);
        assert_eq!(f("", "stopped", "", "", false), ["main-db"]);
        assert_eq!(f("", "", "A@EXAMPLE", "", false), ["shop <b>"], "email search");
        assert_eq!(f("", "", "b.example.com", "", false), ["shop <b>"], "domain search");
        assert_eq!(f("", "", "", "name", false), ["main-db", "shop <b>"]);
        assert_eq!(f("", "", "", "name", true), ["shop <b>", "main-db"]);
        assert_eq!(f("", "", "", "requests", true)[0], "shop <b>");
    }

    #[test]
    fn the_table_escapes_and_never_shows_secrets() {
        let html = workloads_page(
            &all(),
            &Filter::default(),
            parse_utc("2026-12-21 12:00:00").unwrap(),
            true,
        );
        assert!(
            html.contains("shop &lt;b&gt;")
                && !html.contains("<b>")
                && !html.contains("KEY-SECRET")
        );
        assert!(
            html.contains("2 h")
                && html.contains("abcdef1")
                && html.contains("href=\"/workloads/coolify/")
        );
        assert!(html.contains("Req 24h"));
        assert!(
            !workloads_page(&all(), &Filter::default(), 0, false).contains("Req 24h"),
            "blank when traffic is off"
        );
    }

    #[test]
    fn the_detail_page_lists_deployments_containers_traffic_and_hides_secrets() {
        let snap = Snapshot { containers: vec![container()], facts: None, detail_age_secs: None };
        let r = report();
        let (name, html) =
            coolify_detail(A, &data(), &snap, owners().get(A), &[(1, Some(&r)), (7, None)], 0)
                .unwrap();
        assert_eq!(name, "shop <b>");
        assert!(
            html.contains("DV-1")
                && html.contains("failed")
                && html.contains("href=\"/host/c/0123456789ab\"")
        );
        assert!(html.contains("<td>200</td>") && html.contains("not available"));
        assert!(!html.contains("KEY-SECRET") && !html.contains("pw@") && !html.contains("<b>"));
        assert!(coolify_detail("nope", &data(), &snap, None, &[], 0).is_none());
    }

    #[test]
    fn the_access_page_has_countries_resources_and_a_customer_rollup() {
        let html = access_page(7, &report(), &data(), &owners());
        assert!(
            html.contains("\u{1f1f9}\u{1f1f7}") && html.contains("\u{1f310}"),
            "flag and globe"
        );
        assert!(
            html.contains("class=\"on\" href=\"/access?days=7\"")
                && html.contains("shop &lt;b&gt;")
        );
        assert!(html.contains("5.0%") && html.contains("1.0%"), "4xx and 5xx rates");
        assert!(html.contains("By customer") && html.contains("DV-1"));
        assert_eq!(flag("TR"), "\u{1f1f9}\u{1f1f7}");
        assert_eq!(flag("<b>"), "\u{1f310}");
    }

    #[test]
    fn ages_read_naturally() {
        let now = parse_utc("2026-12-21 12:00:00").unwrap();
        assert_eq!(age("2026-12-21 11:59:30", now), "30 s");
        assert_eq!(age("2026-12-21 11:00:00", now), "60 min");
        assert_eq!(age("2026-12-19 12:00:00", now), "2 d");
        assert_eq!(age("garbage", now), "-");
    }
}
