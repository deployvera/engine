// SPDX-License-Identifier: FSL-1.1-ALv2
//! The Workloads table (engine workloads and every Coolify application, database and service in
//! one list). Pure functions
//! over data the handlers already fetched; every text goes through `esc`, and Coolify data only
//! arrives allow-listed (see `coolify::pick`), so no secret can be drawn here.

use super::bulk::Picks;
use super::coolify::{Data, Item};
use super::coolify_view::status_pill;
use super::organize::query_value;
use super::owners::Owner;
use super::pages::{esc, source_line, state, state_look};
use super::traffic::Report;
use super::ui::{dot, empty};
use super::verify::parse_utc;
use contract::model::Workload;
use std::collections::{BTreeSet, HashMap};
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
    /// `spec.tags` (engine workloads).
    pub tags: Vec<String>,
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

pub fn domains_of(item: &Item) -> Vec<String> {
    item.get("fqdn")
        .map(|f| f.split(',').map(str::trim).filter(|d| !d.is_empty()).map(str::to_owned).collect())
        .unwrap_or_default()
}

pub fn rows(
    workloads: &[Workload],
    data: Option<&Data>,
    owners: &HashMap<String, Owner>,
    traffic: Option<&Report>,
) -> Vec<Row> {
    let mut out = Vec::new();
    for w in workloads {
        let source = w.source.as_ref().map_or_else(
            || if w.image.is_empty() { "-".to_owned() } else { w.image.clone() },
            |s| source_line(Some(s)),
        );
        // An imported workload is `cf-<coolify uuid>`: its customer is the resource's.
        let found = w.id.strip_prefix("cf-").and_then(|uuid| owners.get(uuid));
        let (owner, customer, email) = owner_text(found);
        let routed = w.spec.compose.as_ref().map(|compose| compose.hosts()).unwrap_or_default();
        out.push(Row {
            uuid: String::new(),
            name: w.id.clone(),
            tags: w.spec.tags.clone(),
            kind: "engine",
            customer,
            email,
            owner,
            status_html: {
                let (class, word) = state_look(w);
                dot(class, &word)
            },
            state: state_of(&state(w)),
            domains: w.hosts.iter().cloned().chain(routed).collect(),
            source,
            deploy: w.current_release.map(|n| Deploy {
                status: "release".to_owned(),
                commit: format!("#{n}"),
                created_at: String::new(),
            }),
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
                requests: traffic.filter(|_| kind != "db").map(|_| stat.map_or(0, |s| s.requests)),
                s5xx: traffic.filter(|_| kind != "db").map(|_| stat.map_or(0, |s| s.s5xx)),
                uuid: uuid.clone(),
                name,
                tags: Vec::new(),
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
    /// Exact customer code.
    pub customer: String,
    pub kind: String,
    pub status: String,
    pub q: String,
    pub sort: String,
    pub desc: bool,
    /// Exact tag (engine workloads).
    pub tag: String,
}

fn haystack(row: &Row) -> String {
    let tags = row.tags.join(" ");
    let domains = row.domains.join(" ");
    format!("{} {domains} {} {} {} {tags}", row.name, row.customer, row.email, row.source)
        .to_lowercase()
}

pub fn apply(mut rows: Vec<Row>, filter: &Filter) -> Vec<Row> {
    let q = filter.q.trim().to_lowercase();
    rows.retain(|r| {
        (filter.kind.is_empty() || r.kind == filter.kind)
            && (filter.customer.is_empty() || r.customer == filter.customer)
            && (filter.status.is_empty() || r.state == filter.status)
            && (q.is_empty() || haystack(r).contains(&q))
            && (filter.tag.is_empty() || r.tags.contains(&filter.tag))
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
    span((now - then).max(0))
}

/// A number of seconds in its largest sensible unit.
pub fn span(secs: i64) -> String {
    match secs {
        0..=119 => format!("{secs} sn"),
        120..=7199 => format!("{} dk", secs / 60),
        7200..=172_799 => format!("{} saat", secs / 3600),
        _ => format!("{} gün", secs / 86_400),
    }
}

/// Coolify's deployment status in Turkish; an unknown one is shown as it came.
pub(super) fn deploy_word(status: &str) -> &str {
    match status {
        "finished" | "success" => "Tamamlandı",
        "failed" | "error" => "Başarısız",
        "cancelled-by-user" => "İptal edildi",
        "in_progress" => "Sürüyor",
        "queued" => "Sırada",
        other => other,
    }
}

pub(super) fn kind_label(kind: &str) -> &str {
    match kind {
        "engine" => "motor",
        "app" => "uygulama",
        "db" => "veritabanı",
        "service" => "servis",
        other => other,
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
    let ago = match age(&d.created_at, now).as_str() {
        "-" => "-".to_owned(),
        age => format!("{age} önce"),
    };
    format!(
        "{} <span class=\"mono\">{}</span> <span class=\"meta\">{}</span>",
        dot(class, deploy_word(&d.status)),
        esc(&d.commit),
        esc(&ago)
    )
}

/// The table, its filter form, and sort links that keep the filter (all server-side, no script).
pub fn workloads_page(
    rows: &[Row],
    customers: &BTreeSet<String>,
    filter: &Filter,
    now: i64,
    traffic_on: bool,
    bulk_form: Option<(&str, &Picks)>,
) -> String {
    let link = |col: &str, label: &str| {
        let desc = filter.sort == col && !filter.desc;
        let arrow = if filter.sort == col {
            if filter.desc { " \u{25be}" } else { " \u{25b4}" }
        } else {
            ""
        };
        format!(
            "<th><a href=\"/workloads?customer={}&amp;kind={}&amp;status={}&amp;q={}&amp;tag={}&amp;sort={col}&amp;dir={}\">{label}{arrow}</a></th>",
            esc(&filter.customer),
            esc(&filter.kind),
            esc(&filter.status),
            esc(&filter.q),
            query_value(&filter.tag),
            if desc { "desc" } else { "asc" }
        )
    };
    let option = |value: &str, label: &str, current: &str| {
        format!(
            "<option value=\"{value}\"{}>{label}</option>",
            if value == current { " selected" } else { "" }
        )
    };
    let mut owners = String::from("<option value=\"\">tüm müşteriler</option>");
    for code in customers {
        let selected = if *code == filter.customer { " selected" } else { "" };
        let _ = write!(owners, "<option value=\"{0}\"{selected}>{0}</option>", esc(code));
    }
    let mut out = format!(
        "<form method=\"get\" action=\"/workloads\" class=\"find\">\
         <select name=\"customer\">{owners}</select>\
         <select name=\"kind\">{}{}{}{}{}</select><select name=\"status\">{}{}{}{}</select>\
         <input name=\"q\" value=\"{}\" maxlength=\"80\" placeholder=\"ad, alan adı, etiket, müşteri veya e-posta ara\">\
         <input type=\"hidden\" name=\"tag\" value=\"{}\"><input type=\"hidden\" name=\"sort\" value=\"{}\"><input type=\"hidden\" name=\"dir\" value=\"{}\">\
         <button>Süz</button> <a class=\"btn\" href=\"/access\">Ziyaretçiler</a></form>",
        option("", "tüm türler", &filter.kind),
        option("engine", "motor", &filter.kind),
        option("app", "uygulama", &filter.kind),
        option("db", "veritabanı", &filter.kind),
        option("service", "servis", &filter.kind),
        option("", "tüm durumlar", &filter.status),
        option("running", "çalışıyor", &filter.status),
        option("stopped", "durmuş", &filter.status),
        option("other", "diğer", &filter.status),
        esc(&filter.q),
        esc(&filter.tag),
        esc(&filter.sort),
        if filter.desc { "desc" } else { "asc" },
    );
    if rows.is_empty() {
        out.push_str(&empty("Eşleşen kayıt yok."));
        return out;
    }
    let mut table = String::new();
    let _ = write!(
        table,
        "<table><tr>{}{}{}{}{}<th>Alan adları</th>{}{}</tr>",
        if bulk_form.is_some() { "<th></th>" } else { "" },
        link("name", "Ad"),
        link("kind", "Tür"),
        link("owner", "Sahibi"),
        link("status", "Durum"),
        link("deploy", "Son yayın"),
        if traffic_on {
            format!("{}{}", link("requests", "İstek (24 saat)"), link("errors", "5xx (24 saat)"))
        } else {
            String::new()
        },
    );
    for r in rows {
        let domains = r
            .domains
            .iter()
            .take(2)
            .map(|d| esc(d.trim_start_matches("https://")))
            .collect::<Vec<_>>()
            .join("<br>");
        let more = r.domains.len().saturating_sub(2);
        let domains = if more > 0 { format!("{domains}<br>+{more}") } else { domains };
        let traffic = if traffic_on {
            let cell =
                |v: Option<u64>| v.map_or("<td></td>".to_owned(), |n| format!("<td>{n}</td>"));
            format!("{}{}", cell(r.requests), cell(r.s5xx))
        } else {
            String::new()
        };
        let tick = bulk_form.map_or_else(String::new, |(_, picks)| {
            let ours = if r.kind == "engine" { picks.checkbox(&r.name) } else { String::new() };
            format!("<td>{ours}</td>")
        });
        let _ = write!(
            table,
            "<tr>{tick}<td><a class=\"mono nowrap\" href=\"{}\">{}</a>{}</td><td>{}</td><td>{}</td><td>{}</td><td class=\"mono\">{domains}</td>\
             <td>{}</td>{traffic}</tr>",
            esc(&r.href),
            esc(&r.name),
            r.tags.iter().map(|t| format!(" <small>#{}</small>", esc(t))).collect::<String>(),
            kind_label(r.kind),
            esc(&r.owner),
            r.status_html,
            deploy_cell(r.deploy.as_ref(), now),
        );
    }
    table.push_str("</table>");
    match bulk_form {
        Some((csrf, _)) => {
            let all = format!(
                "/workloads?customer={}&kind={}&status={}&q={}&tag={}&pick=all",
                query_value(&filter.customer),
                query_value(&filter.kind),
                query_value(&filter.status),
                query_value(&filter.q),
                query_value(&filter.tag),
            );
            out.push_str(&super::bulk::wrap(csrf, &all, &table));
        }
        None => out.push_str(&table),
    }
    out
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

pub(super) fn bar(value: u64, max: u64) -> String {
    let pct = (value * 100).checked_div(max).unwrap_or(0);
    format!("<span class=\"hbar\"><i style=\"width:{pct}%\"></i></span>")
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::admin::coolify::{APPLICATION, DATABASE, DEPLOYMENT, pick};
    use crate::admin::traffic::Stat;
    use contract::host::{Container, Kind};

    pub(crate) const A: &str = "aaaaaaaaaaaaaaaaaaaa1111";
    const D: &str = "bbbbbbbbbbbbbbbbbbbb2222";

    pub(crate) fn data() -> Data {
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

    pub(crate) fn container() -> Container {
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

    pub(crate) fn owners() -> HashMap<String, Owner> {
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

    pub(crate) fn report() -> Report {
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
        rows(&[], Some(&data()), &owners(), Some(&report()))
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
        assert_eq!((app.requests, app.s5xx), (Some(200), Some(2)));
        let db = rows.iter().find(|r| r.kind == "db").unwrap();
        assert_eq!((db.requests, db.state), (None, "stopped"));
        assert!(!format!("{rows:?}").contains("pw@"), "no credentials in the repository url");
    }

    #[test]
    fn filter_search_and_sort_work_server_side() {
        let f = |kind: &str, status: &str, q: &str, sort: &str, desc: bool| {
            apply(
                all(),
                &Filter {
                    customer: String::new(),
                    kind: kind.into(),
                    status: status.into(),
                    q: q.into(),
                    sort: sort.into(),
                    desc,
                    tag: String::new(),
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
            &BTreeSet::from(["DV-<1>".to_owned()]),
            &Filter::default(),
            parse_utc("2026-12-21 12:00:00").unwrap(),
            true,
            None,
        );
        assert!(
            html.contains("shop &lt;b&gt;")
                && !html.contains("<b>")
                && !html.contains("KEY-SECRET")
        );
        assert!(
            html.contains("2 saat")
                && html.contains("abcdef1")
                && html.contains("href=\"/workloads/coolify/")
        );
        assert!(html.contains("İstek (24 saat)"));
        assert!(html.contains("DV-&lt;1&gt;") && !html.contains("DV-<1>"), "the customer filter");
        let only = |customer: &str| {
            apply(all(), &Filter { customer: customer.into(), ..Filter::default() }).len()
        };
        assert_eq!((only("DV-1"), only("DV-")), (1, 0));
        assert!(
            !workloads_page(&all(), &BTreeSet::new(), &Filter::default(), 0, false, None)
                .contains("İstek (24 saat)"),
            "blank when traffic is off"
        );
    }

    #[test]
    fn ages_read_naturally() {
        let now = parse_utc("2026-12-21 12:00:00").unwrap();
        assert_eq!(age("2026-12-21 11:59:30", now), "30 sn");
        assert_eq!(age("2026-12-21 11:00:00", now), "60 dk");
        assert_eq!(age("2026-12-19 12:00:00", now), "2 gün");
        assert_eq!(age("garbage", now), "-");
    }
}
