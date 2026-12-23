// SPDX-License-Identifier: FSL-1.1-ALv2
//! The Canvas page: the data of the system as a Coolify-style board, strictly read-only. The
//! server builds the nodes and links (from the engine's workloads, the Coolify cache, the host
//! snapshot, the owner cache and the traffic report) and sends them as JSON; `topology.js` lays
//! them out and draws them (`topology-layout.js` is the pure layout, `topology.js` the drawing). Zones
//! are customers, groups inside a zone are Coolify project / environment; a node may carry `service`,
//! the DeployVera service label from the owner lookup, which the Edge view groups a customer's cards by. Links are derived: edge -> application with a
//! domain. There is no application -> database wire without recorded evidence.
//! Without the script the page shows the same data as a plain list. Every text is escaped when it
//! is drawn (`textContent` in the script, `esc` in the list), and the JSON never contains an
//! `<` (so it cannot close its own script element).

use super::coolify::Data;
use super::customers::domain_link;
use super::owners::Owner;
use super::pages::{esc, state};
use super::traffic::Report;
use super::ui::status_look;
use contract::host::{Kind, Snapshot};
use contract::model::{Release, Workload};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write;

/// One workload with what the board shows next to it.
pub struct Entry {
    pub workload: Workload,
    /// The newest normal release, whatever its status.
    pub latest: Option<Release>,
    pub asleep: bool,
}

pub struct Input<'a> {
    pub entries: &'a [Entry],
    pub data: Option<&'a Data>,
    pub snapshot: &'a Snapshot,
    pub owners: &'a HashMap<String, Owner>,
    pub day: Option<&'a Report>,
    pub week: Option<&'a Report>,
}

#[derive(Debug, Clone, Default)]
pub struct Filter {
    pub customer: String,
    pub project: String,
}

const UNKNOWN: &str = "unknown";
const PLATFORM: &str = "platform";

fn engine_status(entry: &Entry) -> &'static str {
    if entry.asleep {
        return "idle";
    }
    if entry.workload.last_deploy_failed && entry.workload.replicas > 0 {
        return "running:unhealthy";
    }
    match state(&entry.workload).as_str() {
        "live" => "running:healthy",
        "stopped" => "exited",
        _ => "starting",
    }
}

fn first_domains(item: &super::coolify::Item) -> Vec<String> {
    item.get("fqdn")
        .map(|f| f.split(',').map(str::trim).filter(|d| !d.is_empty()).map(str::to_owned).collect())
        .unwrap_or_default()
}

/// Nodes, links, zones and the lists for the two filters, as JSON.
pub fn build(input: &Input, filter: &Filter) -> Value {
    let mut zones: BTreeMap<String, (String, String, Option<String>)> = BTreeMap::new();
    let mut nodes: Vec<Value> = Vec::new();
    let mut links: Vec<Value> = Vec::new();
    let mut customers = BTreeSet::new();
    let mut projects = BTreeSet::new();
    let mut envs: HashMap<String, (String, String)> = HashMap::new();
    if let Some(data) = input.data {
        for project in &data.projects {
            let pname = project.item.get("name").cloned().unwrap_or_default();
            for env in &project.environments {
                if let Some(id) = env.get("id") {
                    envs.insert(
                        id.clone(),
                        (pname.clone(), env.get("name").cloned().unwrap_or_default()),
                    );
                }
            }
        }
    }
    let stat = |report: Option<&Report>, uuid: &str| {
        report.map(|r| r.traffic.get(uuid).map_or(0, |s| s.requests))
    };
    // A database nobody owns belongs to the customer of the applications in its environment.
    let mut env_customer: HashMap<String, String> = HashMap::new();
    if let Some(data) = input.data {
        for item in data.applications.iter().chain(&data.services) {
            let owner = item.get("uuid").and_then(|u| input.owners.get(u));
            if let (Some(owner), Some(env)) = (owner, item.get("environment_id")) {
                env_customer.entry(env.clone()).or_insert_with(|| owner.customer.clone());
            }
        }
    }
    let mut routes = 0usize;
    let mut domain_apps: Vec<String> = Vec::new();
    if let Some(data) = input.data {
        let kinds = [
            ("application", &data.applications),
            ("service", &data.services),
            ("database", &data.databases),
        ];
        for (kind, items) in kinds {
            for item in items {
                let Some(uuid) = item.get("uuid") else { continue };
                let owner = input.owners.get(uuid);
                let customer = owner
                    .map(|o| o.customer.clone())
                    .or_else(|| {
                        (kind == "database")
                            .then(|| {
                                item.get("environment_id")
                                    .and_then(|e| env_customer.get(e))
                                    .cloned()
                            })
                            .flatten()
                    })
                    .unwrap_or_else(|| UNKNOWN.to_owned());
                let (project, env) = item
                    .get("environment_id")
                    .and_then(|id| envs.get(id))
                    .cloned()
                    .unwrap_or_default();
                let context = match (project.is_empty(), env.is_empty()) {
                    (true, true) => String::new(),
                    (false, true) => project.clone(),
                    (true, false) => env.clone(),
                    _ => format!("{project} / {env}"),
                };
                // Our own resources live in the Coolify project named DeployVera; the owner lookup has no marker.
                let customer = if customer == UNKNOWN && project == "DeployVera" {
                    PLATFORM.to_owned()
                } else {
                    customer
                };
                customers.insert(customer.clone());
                if !project.is_empty() {
                    projects.insert(project.clone());
                }
                if (!filter.customer.is_empty() && filter.customer != customer)
                    || (!filter.project.is_empty() && filter.project != project)
                {
                    continue;
                }
                let sub = owner.map_or(String::new(), |o| {
                    [o.email.as_str(), o.plan.as_str()]
                        .iter()
                        .filter(|s| !s.is_empty())
                        .copied()
                        .collect::<Vec<_>>()
                        .join(" \u{b7} ")
                });
                zones.entry(format!("c:{customer}")).or_insert_with(|| {
                    (
                        customer.clone(),
                        sub,
                        (customer != UNKNOWN).then(|| format!("/customers/{customer}")),
                    )
                });
                let urls = first_domains(item);
                if kind != "database" && !urls.is_empty() {
                    routes += urls.len();
                    domain_apps.push(uuid.clone());
                }
                let children: Vec<Value> = input
                    .snapshot
                    .containers
                    .iter()
                    .filter(|c| c.resource_uuid.as_deref() == Some(uuid.as_str()))
                    .map(|c| {
                        let health = c.health.as_deref().filter(|h| !h.is_empty());
                        json!({"name": c.name, "type": "container",
                               "status": health.map_or(c.state.clone(), |h| format!("{}:{h}", c.state))})
                    })
                    .collect();
                let subtitle = match kind {
                    "application" => [item.get("build_pack"), item.get("git_branch")]
                        .iter()
                        .filter_map(|v| v.map(String::as_str))
                        .collect::<Vec<_>>()
                        .join(" \u{b7} "),
                    "database" => item.get("type").cloned().unwrap_or_default(),
                    _ => item.get("description").cloned().unwrap_or_else(|| "Servis".to_owned()),
                };
                let web = kind != "database";
                nodes.push(json!({
                    "id": uuid, "type": kind, "name": item.get("name").unwrap_or(uuid),
                    "status": item.get("status").cloned().unwrap_or_default(),
                    "zone": format!("c:{customer}"), "context": context, "project": project,
                    "service": owner.and_then(|o| o.service_label.as_deref()),
                    "group": if customer == PLATFORM { "DeployVera" } else { "" },
                    "subtitle": subtitle, "urls": urls, "children": children,
                    "link": format!("/workloads/coolify/{uuid}"),
                    "owner": if customer == UNKNOWN { String::new() } else { customer.clone() },
                    "req": if web { stat(input.day, uuid) } else { None },
                    "req7": if web { stat(input.week, uuid) } else { None },
                    "err": if web { input.day.map(|r| r.traffic.get(uuid).map_or(0, |s| s.s5xx)) } else { None },
                }));
            }
        }
    }
    // No app -> database wires: the same Coolify environment proves nothing. Until the owner lookup
    // returns recorded links (deployment_managed_resources / database_connections) there are none.
    // Our own processes from the host snapshot: Coolify core, the engine's own containers and the host
    // helpers, as nodes of the platform zone (read-only: the link goes to the Host board).
    if (filter.customer.is_empty() || filter.customer == PLATFORM) && filter.project.is_empty() {
        for c in &input.snapshot.containers {
            let lower = c.name.to_ascii_lowercase();
            let group = match c.kind {
                Kind::CoolifyCore => "Coolify",
                Kind::Engine if lower == "engine" || lower.starts_with("engine-") => "Motor",
                Kind::System
                    if ["tailscale", "tailnet", "loopback"].iter().any(|k| lower.contains(k)) =>
                {
                    "Sunucu yardımcıları"
                }
                _ => continue,
            };
            customers.insert(PLATFORM.to_owned());
            zones
                .entry(format!("c:{PLATFORM}"))
                .or_insert_with(|| (PLATFORM.to_owned(), String::new(), None));
            let health = c.health.as_deref().filter(|h| !h.is_empty());
            nodes.push(json!({
                "id": format!("ct:{}", c.id), "type": "container", "name": c.name,
                "status": health.map_or(c.state.clone(), |h| format!("{}:{h}", c.state)),
                "zone": format!("c:{PLATFORM}"), "context": group, "group": group,
                "subtitle": c.image, "urls": [], "children": [], "link": "/host", "owner": "",
            }));
        }
    }
    // App -> database wires only with evidence: a DeployVera record (`managed`, `connection`, from the
    // owner lookup) or the app's environment naming the database's uuid (`env`, from the host pass).
    let db_ids: BTreeSet<&str> =
        nodes.iter().filter(|n| n["type"] == "database").filter_map(|n| n["id"].as_str()).collect();
    let present: BTreeSet<&str> = nodes.iter().filter_map(|n| n["id"].as_str()).collect();
    let mut wired: BTreeMap<(String, String), BTreeSet<String>> = BTreeMap::new();
    for db in &db_ids {
        for link in input.owners.get(*db).map(|o| o.links.as_slice()).unwrap_or_default() {
            if present.contains(link.app_uuid.as_str()) && link.app_uuid != *db {
                let key = (link.app_uuid.clone(), (*db).to_owned());
                wired.entry(key).or_default().insert(link.via.clone());
            }
        }
    }
    for c in &input.snapshot.containers {
        let Some(app) = c.resource_uuid.as_deref().filter(|a| present.contains(a)) else {
            continue;
        };
        for db in c.uses.iter().filter(|u| db_ids.contains(u.as_str()) && u.as_str() != app) {
            wired.entry((app.to_owned(), db.clone())).or_default().insert("env".to_owned());
        }
    }
    for ((app, db), via) in wired {
        let via = via.into_iter().collect::<Vec<_>>().join(", ");
        links.push(json!({"id": format!("{app}>{db}"), "source": app, "target": db, "via": via}));
    }
    let mut ordered_zones: Vec<Value> = Vec::new();
    if filter.customer.is_empty() && filter.project.is_empty() {
        nodes.push(json!({
            "id": "edge", "type": "edge", "name": "Edge", "status": "running", "zone": "edge",
            "subtitle": format!("{routes} rota \u{b7} coolify-proxy"), "urls": [], "children": [],
            "req": input.day.map(|r| r.totals.requests), "link": "/access",
        }));
        ordered_zones.push(json!({"id": "edge", "name": "Edge", "sub": "", "link": "/access"}));
        for app in &domain_apps {
            links.push(
                json!({"id": format!("edge>{app}"), "source": "edge", "target": app, "lazy": true}),
            );
        }
        for entry in input.entries {
            let w = &entry.workload;
            let release = entry.latest.as_ref().map_or("sürüm yok".to_owned(), |r| {
                format!("sürüm #{} {}", r.id, super::ops_view::release_look(&r.status).1)
            });
            nodes.push(json!({
                "id": format!("engine:{}", w.id), "type": "engine", "name": w.id,
                "status": engine_status(entry), "zone": "engine", "group": "Motor", "subtitle": release,
                "urls": w.hosts.iter().map(|h| format!("https://{h}")).collect::<Vec<_>>(),
                "children": [], "link": format!("/workloads/{}", w.id),
            }));
        }
        if !input.entries.is_empty() {
            ordered_zones
                .push(json!({"id": "engine", "name": "Motor", "sub": "kendi uygulamalarımız"}));
        }
    }
    let mut named: Vec<_> = zones.into_iter().collect();
    named.sort_by_key(|(id, (name, ..))| (name != PLATFORM, name == UNKNOWN, id.clone()));
    for (id, (name, sub, link)) in named {
        ordered_zones.push(json!({"id": id, "name": zone_word(&name), "sub": sub, "link": link}));
    }
    json!({
        "zones": ordered_zones, "nodes": nodes, "links": links,
        "customers": customers, "projects": projects,
    })
}

/// The JSON as it goes into `<script type="application/json">`: no `<` survives.
pub fn script_json(value: &Value) -> String {
    value.to_string().replace('<', "\\u003c")
}

/// The two made-up customer codes in words; a real code stays as it is.
fn zone_word(code: &str) -> &str {
    match code {
        UNKNOWN => "Sahibi bilinmiyor",
        PLATFORM => "Platform",
        other => other,
    }
}

fn option(value: &str, label: &str, current: &str) -> String {
    format!(
        "<option value=\"{0}\"{1}>{2}</option>",
        esc(value),
        if value == current { " selected" } else { "" },
        esc(label)
    )
}

fn select(name: &str, all: &str, items: &Value, current: &str) -> String {
    let mut out = format!("<select name=\"{name}\">{}", option("", all, current));
    for item in items.as_array().into_iter().flatten().filter_map(Value::as_str) {
        out.push_str(&option(item, zone_word(item), current));
    }
    out.push_str("</select>");
    out
}

fn type_word(kind: &str) -> &'static str {
    match kind {
        "application" => "uygulama",
        "database" => "veritabanı",
        "service" => "servis",
        "engine" => "motor",
        "container" => "konteyner",
        _ => "edge",
    }
}

/// A plain list of the same data, shown only when the script does not run.
fn fallback(value: &Value) -> String {
    let mut out = String::from("<div class=\"cvlist\">");
    for zone in value["zones"].as_array().into_iter().flatten() {
        let id = zone["id"].as_str().unwrap_or("");
        let _ = write!(out, "<h2>{}</h2><ul>", esc(zone["name"].as_str().unwrap_or("")));
        for n in value["nodes"].as_array().into_iter().flatten().filter(|n| n["zone"] == id) {
            let domain = n["urls"]
                .as_array()
                .and_then(|u| u.first())
                .and_then(Value::as_str)
                .map(domain_link)
                .unwrap_or_default();
            let _ = write!(
                out,
                "<li><a href=\"{}\">{}</a> {} {} {}</li>",
                esc(n["link"].as_str().unwrap_or("#")),
                esc(n["name"].as_str().unwrap_or("")),
                type_word(n["type"].as_str().unwrap_or("")),
                esc(&status_look(n["status"].as_str().unwrap_or("")).1),
                domain,
            );
        }
        out.push_str("</ul>");
    }
    out.push_str("</div>");
    out
}

/// The page body: filters, the board shell, the data block and the list for no-script browsers.
pub fn page(value: &Value, filter: &Filter) -> String {
    format!(
        "<div class=\"cv\" id=\"cv\"><form method=\"get\" action=\"/\" class=\"find cvbar\">{}{}\
         <input id=\"cvq\" type=\"search\" maxlength=\"80\" placeholder=\"alan adı, ad veya müşteri vurgula\" autocomplete=\"off\">\
         <button>Süz</button></form>\
         <div class=\"cvview\" id=\"cvview\"><div class=\"cvworld\" id=\"cvworld\"></div>\
         <div class=\"zoomctl cvctl\"><button type=\"button\" data-z=\"out\" aria-label=\"Uzaklaştır\">\u{2212}</button>\
         <button type=\"button\" data-z=\"reset\" class=\"zv\" aria-label=\"Yakınlaştırmayı %100 yap\">100%</button>\
         <button type=\"button\" data-z=\"in\" aria-label=\"Yakınlaştır\">+</button>\
         <button type=\"button\" data-z=\"fit\" aria-label=\"Her şeyi ekrana sığdır\">sığdır</button>\
         <button type=\"button\" data-z=\"home\" aria-label=\"Edge'i okunur boyutta göster\">merkez</button>\
         <button type=\"button\" data-z=\"v-edge\" class=\"on\">Edge</button>\
         <button type=\"button\" data-z=\"v-zones\">Müşteriler</button>\
         <button type=\"button\" data-z=\"collapse-all\" aria-label=\"Tüm müşterileri kapat\">tümünü kapat</button>\
         <button type=\"button\" data-z=\"expand-all\" aria-label=\"Tüm müşterileri aç\">tümünü aç</button>\
         <button type=\"button\" data-z=\"links\" class=\"on\" aria-label=\"Bağlantıları göster veya gizle\">bağlantılar</button>\
         <button type=\"button\" data-z=\"layout\" aria-label=\"Yerleşimi sıfırla\">yerleşimi sıfırla</button>\
         <button type=\"button\" data-z=\"refresh\" aria-label=\"Güncel veriyi yükle\">\u{21bb}</button></div>\
         <aside class=\"cvpanel\" id=\"cvpanel\" hidden></aside></div></div>\
         {}<script type=\"application/json\" id=\"cv-data\">{}</script>\
         <script src=\"/static/topology-layout.js\" defer></script>\
         <script src=\"/static/topology.js\" defer></script>",
        select("customer", "tüm müşteriler", &value["customers"], &filter.customer),
        select("project", "tüm projeler", &value["projects"], &filter.project),
        fallback(value),
        script_json(value),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::coolify::{APPLICATION, DATABASE, ENVIRONMENT, Project, pick};
    use crate::admin::owners::Link;
    use contract::host::{Container, Kind};
    use contract::model::Spec;

    const A: &str = "aaaaaaaaaaaaaaaaaaaa1111";
    const D: &str = "bbbbbbbbbbbbbbbbbbbb2222";

    fn data() -> Data {
        Data {
            projects: vec![Project {
                item: pick(
                    &json!({"uuid": "p1", "name": "Shop</script>"}),
                    super::super::coolify::PROJECT,
                ),
                environments: vec![pick(&json!({"id": 7, "name": "production"}), ENVIRONMENT)],
            }],
            applications: vec![pick(
                &json!({"uuid": A, "name": "shop", "fqdn": "https://shop.example.com", "status": "running:healthy", "environment_id": 7, "build_pack": "nixpacks", "git_branch": "main"}),
                APPLICATION,
            )],
            databases: vec![pick(
                &json!({"uuid": D, "name": "db", "type": "postgres", "status": "running:healthy", "environment_id": 7}),
                DATABASE,
            )],
            ..Data::default()
        }
    }

    fn workload() -> Entry {
        Entry {
            workload: Workload {
                id: "demo".into(),
                uid: String::new(),
                image: String::new(),
                replicas: 1,
                node_id: None,
                port: None,
                hosts: vec!["demo.test".into()],
                spec: Spec::default(),
                source: None,
                generation: 1,
                observed_generation: 1,
                current_release: Some(1),
                last_deploy_failed: false,
            },
            latest: None,
            asleep: false,
        }
    }

    fn run(filter: &Filter) -> Value {
        run_with(filter, Vec::new(), Vec::new())
    }

    fn run_with(filter: &Filter, uses: Vec<String>, db_links: Vec<Link>) -> Value {
        let c = Container {
            id: "0123456789ab".into(),
            name: format!("{A}-1"),
            image: "i".into(),
            kind: Kind::CoolifyApp,
            resource_uuid: Some(A.into()),
            networks: vec![],
            ports: vec![],
            state: "running".into(),
            health: Some("healthy".into()),
            restarts: 0,
            status: String::new(),
            started_at: None,
            cpu_percent: None,
            mem_bytes: None,
            mem_limit: None,
            uses,
        };
        let snapshot = Snapshot { containers: vec![c], facts: None, detail_age_secs: None };
        let owners = HashMap::from([
            (
                A.to_owned(),
                Owner {
                    kind: "app".into(),
                    customer: "DV-1".into(),
                    email: "a@example.com".into(),
                    service_label: Some("Shop".into()),
                    plan: "pro".into(),
                    project: "p".into(),
                    links: Vec::new(),
                },
            ),
            (
                D.to_owned(),
                Owner {
                    kind: "database".into(),
                    customer: "DV-1".into(),
                    email: String::new(),
                    service_label: None,
                    plan: "pro".into(),
                    project: "p".into(),
                    links: db_links,
                },
            ),
        ]);
        let d = data();
        let entries = [workload()];
        build(
            &Input {
                entries: &entries,
                data: Some(&d),
                snapshot: &snapshot,
                owners: &owners,
                day: None,
                week: None,
            },
            filter,
        )
    }

    #[test]
    fn zones_are_customers_with_derived_links_without_guessed_db_wires_and_container_children() {
        let v = run(&Filter::default());
        let ids: Vec<&str> =
            v["zones"].as_array().unwrap().iter().map(|z| z["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["edge", "engine", "c:DV-1"]);
        let app = v["nodes"].as_array().unwrap().iter().find(|n| n["id"] == A).unwrap();
        assert_eq!(app["context"], "Shop</script> / production");
        assert_eq!(app["children"][0]["status"], "running:healthy");
        let links: Vec<&str> =
            v["links"].as_array().unwrap().iter().map(|l| l["id"].as_str().unwrap()).collect();
        assert!(
            !links.contains(&format!("{A}>{D}").as_str()),
            "same environment, no evidence -> no edge"
        );
        assert!(links.contains(&format!("edge>{A}").as_str()), "edge -> app with a domain");
        assert_eq!(
            v["nodes"].as_array().unwrap().iter().find(|n| n["id"] == "edge").unwrap()["subtitle"],
            "1 rota \u{b7} coolify-proxy"
        );
    }

    #[test]
    fn a_node_carries_the_service_the_owner_lookup_named() {
        // the map groups a customer's cards by this label; a resource the platform names no service for has none
        let v = run(&Filter::default());
        let node =
            |id: &str| v["nodes"].as_array().unwrap().iter().find(|n| n["id"] == id).cloned();
        assert_eq!(node(A).unwrap()["service"], "Shop");
        assert!(node(D).unwrap()["service"].is_null());
        assert!(node("edge").unwrap().get("service").is_none());
    }

    #[test]
    fn filters_focus_a_customer_or_a_project() {
        let v = run(&Filter { customer: "DV-1".into(), project: String::new() });
        assert!(
            v["nodes"].as_array().unwrap().iter().all(|n| n["zone"] == "c:DV-1"),
            "only that customer: {v}"
        );
        let none = run(&Filter { customer: String::new(), project: "nothing".into() });
        assert!(none["nodes"].as_array().unwrap().is_empty());
        assert_eq!(v["customers"], json!(["DV-1"]), "the lists stay complete for the dropdowns");
    }

    #[test]
    fn the_page_cannot_be_broken_out_of_and_has_a_list_without_script() {
        let v = run(&Filter::default());
        let html = page(&v, &Filter::default());
        let block =
            html.split("id=\"cv-data\">").nth(1).unwrap().split("</script>").next().unwrap();
        assert!(!block.contains('<') && block.contains("\\u003c/script>"));
        assert!(
            html.contains("class=\"cvlist\"")
                && html.contains("href=\"/workloads/coolify/")
                && html.contains("href=\"/workloads/demo\"")
        );
        assert!(html.contains("src=\"/static/topology.js\"") && !html.contains("<script>"));
        let (layout, draw) = (
            html.find("src=\"/static/topology-layout.js\"").unwrap(),
            html.find("src=\"/static/topology.js\"").unwrap(),
        );
        assert!(layout < draw, "the layout script is loaded (and runs, both deferred) first");
        assert!(
            !html.contains("<form method=\"post\""),
            "read-only: no forms that change anything"
        );
    }

    #[test]
    fn the_map_script_is_deterministic_and_never_animates() {
        // same data, same picture: nothing random, nothing driven by a frame loop
        for (name, script) in [
            ("topology.js", super::super::TOPOLOGY_JS),
            ("topology-layout.js", super::super::TOPOLOGY_LAYOUT_JS),
        ] {
            for banned in ["Math.random", "requestAnimationFrame"] {
                assert!(!script.contains(banned), "{name} must not use {banned}");
            }
        }
    }

    #[test]
    fn a_database_is_wired_only_with_evidence_and_the_via_is_kept() {
        let via = |v: &Value| {
            v["links"]
                .as_array()
                .unwrap()
                .iter()
                .find(|l| l["id"] == format!("{A}>{D}"))
                .map(|l| l["via"].as_str().unwrap().to_owned())
        };
        assert_eq!(via(&run(&Filter::default())), None, "same environment alone is no evidence");
        let rec = vec![
            Link { app_uuid: A.into(), via: "managed".into() },
            Link { app_uuid: A.into(), via: "connection".into() },
        ];
        assert_eq!(
            via(&run_with(&Filter::default(), Vec::new(), rec)).as_deref(),
            Some("connection, managed")
        );
        assert_eq!(
            via(&run_with(&Filter::default(), vec![D.into()], Vec::new())).as_deref(),
            Some("env")
        );
        assert_eq!(via(&run_with(&Filter::default(), vec![A.into()], Vec::new())), None);
    }

    #[test]
    fn our_own_resources_form_the_platform_zone() {
        let mut d = data();
        d.projects.push(Project {
            item: pick(
                &json!({"uuid": "pp", "name": "DeployVera"}),
                crate::admin::coolify::PROJECT,
            ),
            environments: vec![pick(&json!({"id": 9, "name": "sandbox"}), ENVIRONMENT)],
        });
        let own = "cccccccccccccccccccc3333";
        d.applications.push(pick(
            &json!({"uuid": own, "name": "api", "fqdn": "https://api.example.com", "status": "running:healthy", "environment_id": 9, "build_pack": "nixpacks", "git_branch": "main"}),
            APPLICATION,
        ));
        let core = Container {
            id: "ffffffffffff".into(),
            name: "coolify-proxy".into(),
            image: "traefik:v3".into(),
            kind: Kind::CoolifyCore,
            resource_uuid: None,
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
        let snapshot = Snapshot { containers: vec![core], facts: None, detail_age_secs: None };
        let owners = HashMap::new();
        let entries = [workload()];
        let v = build(
            &Input {
                entries: &entries,
                data: Some(&d),
                snapshot: &snapshot,
                owners: &owners,
                day: None,
                week: None,
            },
            &Filter::default(),
        );
        let node =
            |id: &str| v["nodes"].as_array().unwrap().iter().find(|n| n["id"] == id).cloned();
        assert_eq!(node(own).unwrap()["zone"], "c:platform", "project DeployVera, no owner");
        assert_eq!(node(own).unwrap()["group"], "DeployVera");
        assert_eq!(node(A).unwrap()["zone"], "c:unknown", "other ownerless resources stay unknown");
        assert_eq!(node("ct:ffffffffffff").unwrap()["group"], "Coolify");
        assert_eq!(v["zones"][2]["id"], "c:platform", "platform comes first after edge and engine");
    }
}
