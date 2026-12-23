// SPDX-License-Identifier: FSL-1.1-ALv2
//! Customers as a first-class view: the `/customers` index, one customer's page (containers,
//! Coolify resources with clickable domains, traffic) and the global `/search`. A customer is
//! whatever the owner lookup says (`Owner::customer`); everything else is joined to it by the
//! resource uuid. Pure functions over data the handlers fetched; every text goes through `esc`,
//! and only allow-listed Coolify fields ever get here.

use super::coolify::Data;
use super::host::{self, Group};
use super::inventory::{Row, deploy_cell, kind_label};
use super::owners::Owner;
use super::pages::esc;
use super::traffic::Report;
use super::ui::{card, crumbs, empty, facts};
use contract::host::{Container, Snapshot};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write;

#[derive(Debug, Clone)]
pub struct AppInfo {
    pub name: String,
    pub domains: Vec<String>,
}

/// Coolify resource uuid -> its human name and domains.
pub type Apps = HashMap<String, AppInfo>;

pub fn directory(data: Option<&Data>) -> Apps {
    let Some(data) = data else { return Apps::new() };
    data.applications
        .iter()
        .chain(&data.databases)
        .chain(&data.services)
        .filter_map(|item| {
            let uuid = item.get("uuid")?.clone();
            let name = item.get("name").cloned().unwrap_or_else(|| uuid.clone());
            let domains = item
                .get("fqdn")
                .map(|f| {
                    f.split(',')
                        .map(str::trim)
                        .filter(|d| !d.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            Some((uuid, AppInfo { name, domains }))
        })
        .collect()
}

/// A domain as a link that opens in a new tab; anything that is not http(s) stays plain text.
pub fn domain_link(fqdn: &str) -> String {
    // No scheme and a colon (`javascript:...`, `host:80`) is not a plain domain: leave it as text.
    if !fqdn.contains("://") && fqdn.contains(':') {
        return esc(fqdn);
    }
    let url = if fqdn.contains("://") { fqdn.to_owned() } else { format!("https://{fqdn}") };
    if !(url.starts_with("https://") || url.starts_with("http://"))
        || url.contains(char::is_whitespace)
    {
        return esc(fqdn);
    }
    format!(
        "<a class=\"mono\" href=\"{0}\" target=\"_blank\" rel=\"noopener noreferrer\">{1}</a>",
        esc(&url),
        esc(fqdn.trim_start_matches("https://").trim_start_matches("http://"))
    )
}

/// What a customer code may look like in a URL.
pub fn code_ok(code: &str) -> bool {
    !code.is_empty()
        && code.len() <= 64
        && code.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub struct Customer<'a> {
    pub code: String,
    pub email: String,
    pub plans: BTreeSet<String>,
    pub labels: BTreeSet<String>,
    pub containers: Vec<&'a Container>,
}

/// Customers found in the owner map, with their containers.
pub fn collect<'a>(
    snapshot: &'a Snapshot,
    owners: &HashMap<String, Owner>,
) -> BTreeMap<String, Customer<'a>> {
    let mut out: BTreeMap<String, Customer> = BTreeMap::new();
    for owner in owners.values() {
        let c = out.entry(owner.customer.clone()).or_insert_with(|| Customer {
            code: owner.customer.clone(),
            email: owner.email.clone(),
            plans: BTreeSet::new(),
            labels: BTreeSet::new(),
            containers: Vec::new(),
        });
        if !owner.plan.is_empty() {
            c.plans.insert(owner.plan.clone());
        }
        if let Some(label) = owner.service_label.as_ref().filter(|l| !l.is_empty()) {
            c.labels.insert(label.clone());
        }
    }
    for container in &snapshot.containers {
        let owner = container.resource_uuid.as_ref().and_then(|u| owners.get(u));
        if let Some(c) = owner.and_then(|o| out.get_mut(&o.customer)) {
            c.containers.push(container);
        }
    }
    out
}

fn is_running(c: &Container) -> bool {
    c.state == "running"
}

/// `/customers`: one row per customer, filtered by `q` (code, email, plan, domain) and sorted.
pub fn index_page(
    customers: &BTreeMap<String, Customer>,
    rows: &[Row],
    q: &str,
    sort: &str,
    desc: bool,
) -> String {
    struct Line<'a> {
        c: &'a Customer<'a>,
        apps: usize,
        dbs: usize,
        domains: usize,
        requests: u64,
        hay: String,
    }
    let mut lines: Vec<Line> = customers
        .values()
        .map(|c| {
            let mine: Vec<&Row> = rows.iter().filter(|r| r.customer == c.code).collect();
            let hay = format!(
                "{} {} {} {}",
                c.code,
                c.email,
                c.plans.iter().cloned().collect::<Vec<_>>().join(" "),
                mine.iter().flat_map(|r| r.domains.iter().cloned()).collect::<Vec<_>>().join(" ")
            )
            .to_lowercase();
            Line {
                c,
                apps: mine.iter().filter(|r| r.kind != "db").count(),
                dbs: mine.iter().filter(|r| r.kind == "db").count(),
                domains: mine.iter().map(|r| r.domains.len()).sum(),
                requests: mine.iter().filter_map(|r| r.requests).sum(),
                hay,
            }
        })
        .collect();
    let needle = q.trim().to_lowercase();
    lines.retain(|l| needle.is_empty() || l.hay.contains(&needle));
    let key = |l: &Line| -> (String, u64) {
        match sort {
            "email" => (l.c.email.to_lowercase(), 0),
            "containers" => (String::new(), l.c.containers.len() as u64),
            "running" => {
                (String::new(), l.c.containers.iter().filter(|c| is_running(c)).count() as u64)
            }
            "apps" => (String::new(), l.apps as u64),
            "dbs" => (String::new(), l.dbs as u64),
            "domains" => (String::new(), l.domains as u64),
            "requests" => (String::new(), l.requests),
            _ => (l.c.code.to_lowercase(), 0),
        }
    };
    lines.sort_by(|a, b| key(a).cmp(&key(b)).then_with(|| a.c.code.cmp(&b.c.code)));
    if desc {
        lines.reverse();
    }
    let th = |col: &str, label: &str| {
        let next = if sort == col && !desc { "desc" } else { "asc" };
        format!(
            "<th><a href=\"/customers?q={}&amp;sort={col}&amp;dir={next}\">{label}</a></th>",
            esc(q)
        )
    };
    let mut out = format!(
        "<form method=\"get\" action=\"/customers\" class=\"find\"><input name=\"q\" value=\"{}\" maxlength=\"80\" \
         placeholder=\"kod, e-posta, plan veya alan adı ara\"><button>Ara</button></form>",
        esc(q)
    );
    if lines.is_empty() {
        out.push_str(&empty("Eşleşen müşteri yok."));
        return out;
    }
    let _ = write!(
        out,
        "<table><tr>{}{}<th>Plan</th>{}{}{}{}{}{}</tr>",
        th("code", "Müşteri"),
        th("email", "E-posta"),
        th("containers", "Konteyner"),
        th("running", "Çalışan"),
        th("apps", "Uygulama"),
        th("dbs", "Veritabanı"),
        th("domains", "Alan adı"),
        th("requests", "İstek (24 saat)"),
    );
    for l in lines {
        let _ = write!(
            out,
            "<tr><td><a class=\"mono\" href=\"/customers/{code}\">{code}</a></td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            esc(&l.c.email),
            esc(&l.c.plans.iter().cloned().collect::<Vec<_>>().join(", ")),
            l.c.containers.len(),
            l.c.containers.iter().filter(|c| is_running(c)).count(),
            l.apps,
            l.dbs,
            l.domains,
            l.requests,
            code = esc(&l.c.code),
        );
    }
    out.push_str("</table>");
    out
}

/// One customer: summary, containers (the Host cards), Coolify resources with clickable domains.
pub fn detail_page(
    c: &Customer,
    rows: &[Row],
    owners: &HashMap<String, Owner>,
    apps: &Apps,
    week: Option<&Report>,
    now: i64,
) -> String {
    let joined = |set: &BTreeSet<String>| set.iter().cloned().collect::<Vec<_>>().join(", ");
    let mut info = vec![("E-posta", esc(&c.email)), ("Plan", esc(&joined(&c.plans)))];
    if !c.labels.is_empty() {
        info.push(("Servisler", esc(&joined(&c.labels))));
    }
    let mut out =
        crumbs(&[(Some("/customers".to_owned()), "Müşteriler".to_owned()), (None, c.code.clone())]);
    let _ = write!(out, "<h1>{}</h1>", esc(&c.code));
    out.push_str(&card("Bilgiler", "", &facts(&info)));
    out.push_str("<h2>Konteynerler</h2>");
    if c.containers.is_empty() {
        out.push_str(&empty("Bu müşterinin sunucuda konteyneri yok."));
    } else {
        out.push_str(&host::board(&c.containers, owners, apps, Group::Customer));
    }
    let mine: Vec<&Row> = rows.iter().filter(|r| r.customer == c.code).collect();
    if mine.is_empty() {
        out.push_str(&card(
            "Coolify kaynakları",
            "",
            &empty("Kayıt yok (veya Coolify hâlâ yükleniyor)."),
        ));
        return out;
    }
    let mut table = String::from(
        "<table><tr><th>Ad</th><th>Tür</th><th>Durum</th><th>Alan adları</th><th>Kaynak</th><th>Son yayın</th><th>İstek (24 saat)</th><th>İstek (7 gün)</th></tr>",
    );
    for r in mine {
        let domains = r.domains.iter().map(|d| domain_link(d)).collect::<Vec<_>>().join("<br>");
        let day = r.requests.map_or("-".to_owned(), |n| n.to_string());
        let wk = week.map_or("-".to_owned(), |w| {
            w.traffic.get(&r.uuid).map_or(0, |s| s.requests).to_string()
        });
        let _ = write!(
            table,
            "<tr><td><a href=\"{}\">{}</a></td><td>{}</td><td>{}</td><td>{domains}</td><td class=\"mono\">{}</td><td>{}</td><td>{day}</td><td>{wk}</td></tr>",
            esc(&r.href),
            esc(&r.name),
            kind_label(r.kind),
            r.status_html,
            esc(&r.source),
            deploy_cell(r.deploy.as_ref(), now),
        );
    }
    table.push_str("</table>");
    out.push_str(&card("Coolify kaynakları", "", &table));
    out
}

/// `/search?q=`: customers, domains, Coolify resources and containers that match, each linked.
pub fn search_page(
    q: &str,
    customers: &BTreeMap<String, Customer>,
    rows: &[Row],
    snapshot: &Snapshot,
    owners: &HashMap<String, Owner>,
    apps: &Apps,
) -> String {
    let needle = q.trim().to_lowercase();
    let mut out = format!(
        "<form method=\"get\" action=\"/search\" class=\"find\"><input name=\"q\" value=\"{}\" maxlength=\"80\" \
         placeholder=\"müşteri, alan adı, uygulama veya konteyner\"><button>Ara</button></form>",
        esc(q)
    );
    if needle.is_empty() {
        return out;
    }
    let mut section = |title: &str, items: Vec<String>| {
        if !items.is_empty() {
            let _ = write!(out, "<h2>{title} ({})</h2><ul>{}</ul>", items.len(), items.join(""));
        }
    };
    section(
        "Müşteriler",
        customers
            .values()
            .filter(|c| format!("{} {}", c.code, c.email).to_lowercase().contains(&needle))
            .take(50)
            .map(|c| {
                format!(
                    "<li><a href=\"/customers/{code}\">{code}</a> {}</li>",
                    esc(&c.email),
                    code = esc(&c.code)
                )
            })
            .collect(),
    );
    let domains: Vec<String> = rows
        .iter()
        .flat_map(|r| r.domains.iter().map(move |d| (d, r)))
        .filter(|(d, _)| d.to_lowercase().contains(&needle))
        .take(50)
        .map(|(d, r)| {
            format!(
                "<li>{} \u{2192} <a href=\"{}\">{}</a> {}</li>",
                domain_link(d),
                esc(&r.href),
                esc(&r.name),
                esc(&r.owner)
            )
        })
        .collect();
    section("Alan adları", domains);
    section(
        "Uygulama, veritabanı ve servisler",
        rows.iter()
            .filter(|r| {
                let mut text = format!("{} {} {}", r.name, r.uuid, r.source);
                if r.kind == "engine" {
                    let _ = write!(text, " {} {} {}", r.customer, r.email, r.tags.join(" "));
                }
                text.to_lowercase().contains(&needle)
            })
            .take(50)
            .map(|r| {
                format!(
                    "<li><a href=\"{}\">{}</a> {} {}</li>",
                    esc(&r.href),
                    esc(&r.name),
                    kind_label(r.kind),
                    esc(&r.owner)
                )
            })
            .collect(),
    );
    section(
        "Konteynerler",
        snapshot
            .containers
            .iter()
            .filter(|c| host::matches(c, owners, apps, &needle))
            .take(50)
            .map(|c| {
                let name = c
                    .resource_uuid
                    .as_ref()
                    .and_then(|u| apps.get(u))
                    .map_or(c.name.as_str(), |a| a.name.as_str());
                format!(
                    "<li><a href=\"/host/c/{}\">{}</a> <span class=\"meta mono\">{}</span></li>",
                    esc(&c.id),
                    esc(name),
                    esc(&c.name)
                )
            })
            .collect(),
    );
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::coolify::{APPLICATION, pick};
    use crate::admin::inventory;
    use contract::host::Kind;

    const A: &str = "aaaaaaaaaaaaaaaaaaaa1111";

    fn data() -> Data {
        Data {
            applications: vec![pick(
                &serde_json::json!({"uuid": A, "name": "Shop", "fqdn": "https://shop.example.com,javascript:alert(1)", "status": "running:healthy", "git_repository": "x", "git_branch": "main"}),
                APPLICATION,
            )],
            ..Data::default()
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
                project: "PROJECT".into(),
                links: Vec::new(),
            },
        )])
    }

    fn snapshot() -> Snapshot {
        let c = Container {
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
        };
        Snapshot { containers: vec![c], facts: None, detail_age_secs: None }
    }

    #[test]
    fn domain_links_open_in_a_new_tab_and_only_for_http() {
        let html = domain_link("https://shop.example.com");
        assert!(
            html.contains("href=\"https://shop.example.com\"")
                && html.contains("rel=\"noopener noreferrer\"")
                && html.contains("target=\"_blank\"")
        );
        assert!(domain_link("a.example.org").contains("href=\"https://a.example.org\""));
        assert!(!domain_link("javascript:alert(1)").contains("<a "));
        assert!(!domain_link("\"><b>x").contains("<b>"));
        assert!(code_ok("9ADCC865") && !code_ok("a/b") && !code_ok(""));
    }

    #[test]
    fn host_search_and_cards_use_the_coolify_name_and_domain() {
        let apps = directory(Some(&data()));
        let snap = snapshot();
        let c = &snap.containers[0];
        assert!(host::matches(c, &owners(), &apps, "shop.example.com"), "domain search");
        assert!(host::matches(c, &owners(), &apps, "SHOP"));
        let html = host::board(&[c], &owners(), &apps, Group::Customer);
        assert!(html.contains(">Shop<") && html.contains("shop.example.com"));
        assert!(html.contains("DV-1 \u{b7} pro"), "PROJECT is replaced by the plan");
        assert!(html.contains("class=\"t\" title=\"Shop\""), "the human name is the title");
        assert!(html.contains(&format!("title=\"{A}-1\"")), "the container name is the small line");
    }

    #[test]
    fn index_detail_and_search_pages() {
        let (snap, owners, d) = (snapshot(), owners(), data());
        let apps = directory(Some(&d));
        let customers = collect(&snap, &owners);
        let rows = inventory::rows(&[], Some(&d), &owners, None);
        let idx = index_page(&customers, &rows, "shop.example", "", false);
        assert!(idx.contains("href=\"/customers/DV-1\"") && idx.contains("<td>1</td>"));
        assert!(index_page(&customers, &rows, "nobody", "", false).contains("Eşleşen müşteri yok"));
        let detail = detail_page(&customers["DV-1"], &rows, &owners, &apps, None, 0);
        assert!(
            detail.contains("target=\"_blank\"")
                && detail.contains("href=\"/workloads/coolify/")
                && !detail.contains("href=\"javascript")
        );
        let found = search_page("shop.example", &customers, &rows, &snap, &owners, &apps);
        assert!(
            found.contains("Alan adları (1)")
                && found.contains("Konteynerler (1)")
                && found.contains("/host/c/0123456789ab")
        );
        let by_email = search_page("a@example", &customers, &rows, &snap, &owners, &apps);
        assert!(by_email.contains("href=\"/customers/DV-1\""));
    }
}
