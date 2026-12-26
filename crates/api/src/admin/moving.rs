// SPDX-License-Identifier: FSL-1.1-ALv2
//! "Taşıma": how much of Coolify's applications runs on the engine now. Computed on every look from
//! the engine's workloads and the cached Coolify inventory; nothing is stored.

use super::coolify::{Data, Fetched, Item};
use super::host_routes::{RELOAD_WHILE_LOADING, coolify_data, coolify_notes};
use super::inventory::domains_of;
use super::pages::esc;
use super::ui::{card, empty, facts};
use super::{Admin, Signed, failed, page as shell};
use axum::extract::{Extension, State};
use axum::response::Response;
use contract::model::Workload;
use contract::store;
use std::collections::{HashMap, HashSet};
use std::fmt::Write;

/// One line of a list.
pub struct Project {
    name: String,
    domains: Vec<String>,
    href: String,
}

pub struct Progress {
    moved: Vec<Project>,
    waiting: Vec<Project>,
    stopped: usize,
    /// Without Coolify's inventory what is left is unknown.
    known: bool,
}

impl Progress {
    fn total(&self) -> usize {
        self.moved.len() + self.waiting.len()
    }

    /// Rounded down, so 100 means nothing waits.
    fn percent(&self) -> Option<usize> {
        (self.moved.len() * 100).checked_div(self.total()).filter(|_| self.known)
    }
}

/// `https://Shop.example.com:443/a` is `shop.example.com`.
fn host_of(domain: &str) -> String {
    let rest = domain.split_once("://").map_or(domain, |(_, rest)| rest);
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = host.split(':').next().unwrap_or("");
    host.trim().to_ascii_lowercase()
}

/// A Compose workload is routed through its routes; its own `hosts` stay empty.
fn routed(w: &Workload) -> Vec<String> {
    let compose = w.spec.compose.as_ref().map(|c| c.hosts()).unwrap_or_default();
    w.hosts.iter().cloned().chain(compose).collect()
}

/// An application with a live release that visitors reach is moved (not a database, not a
/// ready-made service). A running Coolify application none of whose domains the engine serves is
/// waiting; the old copy of a moved one keeps running and is matched by domain, not counted again.
pub fn progress(workloads: &[Workload], data: Option<&Data>) -> Progress {
    let applications = data.map_or(&[][..], |d| &d.applications);
    // People know a project by its Coolify name, not by the engine's id.
    let known_as: HashMap<String, &String> = applications
        .iter()
        .filter_map(|item| Some((item, item.get("name")?)))
        .flat_map(|(item, name)| domains_of(item).into_iter().map(move |d| (host_of(&d), name)))
        .collect();
    let moved = workloads
        .iter()
        .filter(|w| w.spec.database.is_none() && w.spec.compose_text().is_none())
        .filter(|w| w.current_release.is_some() && !routed(w).is_empty())
        .map(|w| Project {
            name: routed(w)
                .iter()
                .find_map(|h| known_as.get(&host_of(h)))
                .map_or(&w.id, |name| *name)
                .clone(),
            domains: routed(w),
            href: format!("/workloads/{}", w.id),
        })
        .collect();
    let served: HashSet<String> = workloads.iter().flat_map(routed).map(|h| host_of(&h)).collect();
    let mut waiting = Vec::new();
    let mut stopped = 0;
    for item in applications {
        let domains = domains_of(item);
        if domains.iter().any(|d| served.contains(&host_of(d))) {
            continue;
        }
        if running(item) {
            let uuid = item.get("uuid").map_or("", String::as_str);
            waiting.push(Project {
                name: item.get("name").map_or(uuid, String::as_str).to_owned(),
                domains: domains.iter().map(|d| host_of(d)).collect(),
                href: format!("/workloads/coolify/{uuid}"),
            });
        } else {
            stopped += 1;
        }
    }
    Progress { moved, waiting, stopped, known: data.is_some() }
}

fn running(item: &Item) -> bool {
    item.get("status").is_some_and(|s| s.split(':').next() == Some("running"))
}

/// The sentence and, when there is a percentage, the bar. `href` makes the sentence a link.
fn bar(found: &Progress, href: Option<&str>) -> String {
    let (moved, total) = (found.moved.len(), found.total());
    let mut text = match found.percent() {
        Some(percent) => format!("{moved} / {total} proje taşındı (%{percent})"),
        None if !found.known => {
            "Coolify kayıtları okunamadı, taşıma oranı hesaplanamıyor.".to_owned()
        }
        None => "Taşınacak proje yok.".to_owned(),
    };
    if let Some(href) = href {
        text = format!("<a href=\"{href}\">Taşıma: {text}</a>");
    }
    let meter = found.percent().map_or_else(String::new, |percent| {
        format!(
            "<i role=\"progressbar\" aria-label=\"Taşıma ilerlemesi\" aria-valuemin=\"0\" \
             aria-valuemax=\"100\" aria-valuenow=\"{percent}\" style=\"--p:{percent}%\"></i>"
        )
    });
    format!("<div class=\"nm\"><span>{text}</span>{meter}</div>")
}

/// The line on "Şu an".
pub fn summary(found: &Progress, notes: &[String]) -> String {
    let mut out = bar(found, Some("/move"));
    for note in notes {
        let _ = write!(out, "<p class=\"note\">{}</p>", esc(note));
    }
    format!("<section class=\"sec\">{out}</section>")
}

fn list(title: &str, nothing: &str, projects: &[Project]) -> String {
    if projects.is_empty() {
        return card(title, "", &empty(nothing));
    }
    let mut html = String::from("<table><tr><th>Ad</th><th>Alan adı</th></tr>");
    for p in projects {
        let domains =
            if p.domains.is_empty() { "-".to_owned() } else { esc(&p.domains.join(", ")) };
        let _ = write!(
            html,
            "<tr><td><a href=\"{}\">{}</a></td><td>{domains}</td></tr>",
            esc(&p.href),
            esc(&p.name)
        );
    }
    html.push_str("</table>");
    card(title, "", &html)
}

pub fn render(found: &Progress, notes: &[String]) -> String {
    let mut out = String::new();
    for note in notes {
        let _ = write!(out, "<p class=\"note\">{}</p>", esc(note));
    }
    let mut top = bar(found, None);
    if found.known {
        top.push_str(&facts(&[
            ("Taşındı", found.moved.len().to_string()),
            ("Bekliyor", found.waiting.len().to_string()),
            ("Durmuş (orana dahil değil)", found.stopped.to_string()),
        ]));
    }
    out.push_str(&card("İlerleme", "", &top));
    if found.known {
        out.push_str(&list("Bekleyenler", "Bekleyen proje yok.", &found.waiting));
    }
    out.push_str(&list("Taşınanlar", "Henüz taşınan proje yok.", &found.moved));
    out
}

/// The inventory as every page takes it: at once, from the cache or the stored copy.
pub async fn read(admin: &Admin, workloads: &[Workload]) -> (Progress, Vec<String>, bool) {
    let found = admin.coolify.get_now(false).await;
    let data = coolify_data(&found);
    let loading = matches!(found, Fetched::Loading);
    let notes = coolify_notes(&found);
    (progress(workloads, data.as_deref()), notes, loading)
}

pub async fn page(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
) -> Result<Response, Response> {
    let client = admin.app.pool.get().await.map_err(failed)?;
    let workloads = store::list_applications(&client).await.map_err(failed)?;
    drop(client);
    let (found, notes, loading) = read(&admin, &workloads).await;
    let mut body = render(&found, &notes);
    if loading {
        body.push_str(RELOAD_WHILE_LOADING);
    }
    Ok(shell(&me, "move", "Taşıma", &body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::coolify::{APPLICATION, pick};
    use contract::model::{ComposeSpec, Spec};

    fn app(id: &str, hosts: &[&str]) -> Workload {
        Workload {
            id: id.into(),
            uid: String::new(),
            image: String::new(),
            replicas: 1,
            node_id: None,
            port: None,
            hosts: hosts.iter().map(|h| (*h).to_owned()).collect(),
            spec: Spec::default(),
            source: None,
            generation: 1,
            observed_generation: 1,
            current_release: Some(1),
            last_deploy_failed: false,
        }
    }

    fn coolify(apps: &[(&str, &str, &str)]) -> Data {
        let applications = apps
            .iter()
            .map(|(name, status, fqdn)| {
                let raw =
                    serde_json::json!({"uuid": name, "name": name, "status": status, "fqdn": fqdn});
                pick(&raw, APPLICATION)
            })
            .collect();
        Data { applications, ..Data::default() }
    }

    fn names(projects: &[Project]) -> Vec<&str> {
        projects.iter().map(|p| p.name.as_str()).collect()
    }

    #[test]
    fn a_moved_app_counts_once_and_stopped_ones_stay_out() {
        let data = coolify(&[
            (
                "old-copy",
                "running:healthy",
                "HTTPS://Shop.Example.com:443/path,https://www.example.org",
            ),
            ("left", "running:unknown", "http://blog.example.com"),
            ("off", "exited:unhealthy", "http://off.example.com"),
        ]);
        let found = progress(&[app("shop", &["shop.example.com"])], Some(&data));
        assert_eq!((names(&found.moved), names(&found.waiting)), (vec!["old-copy"], vec!["left"]));
        assert_eq!((found.stopped, found.percent()), (1, Some(50)));
    }

    #[test]
    fn databases_services_and_unswitched_apps_are_not_moved() {
        let route = |host: &str| serde_json::json!({"service": "web", "port": 80, "hosts": [host]});
        let compose = |text: Option<&str>, host: &str| {
            let spec = serde_json::json!({"text": text, "routes": [route(host)]});
            Some(serde_json::from_value::<ComposeSpec>(spec).unwrap())
        };
        let mut service = app("ready-made", &[]);
        service.spec.compose = compose(Some("services: {}"), "kit.example.com");
        let mut from_git = app("composed", &[]);
        from_git.spec.compose = compose(None, "two.example.com");
        let mut unreleased = app("new", &["new.example.com"]);
        unreleased.current_release = None;
        let list = [service, from_git, unreleased, app("inert", &[])];
        let data = coolify(&[("kit", "running", "https://kit.example.com")]);
        let found = progress(&list, Some(&data));
        assert_eq!((names(&found.moved), names(&found.waiting)), (vec!["composed"], vec![]));
    }

    #[test]
    fn no_percent_without_projects_or_inventory_and_no_hundred_while_one_waits() {
        let empty = progress(&[], Some(&Data::default()));
        assert_eq!(empty.percent(), None);
        assert!(!render(&empty, &[]).contains("progressbar"));
        let unread = progress(&[app("shop", &["shop.example.com"])], None);
        let html = summary(&unread, &[]);
        assert!(html.contains("okunamadı") && !html.contains('%'));
        let many: Vec<Workload> =
            (0..199).map(|n| app(&format!("a{n}"), &["a.example.com"])).collect();
        let data = coolify(&[("<b>", "running", "")]);
        let found = progress(&many, Some(&data));
        assert_eq!(found.percent(), Some(99));
        let html = render(&found, &[]);
        assert!(html.contains("199 / 200 proje taşındı (%99)") && html.contains("&lt;b&gt;"));
        assert!(!html.contains("<b>"));
    }
}
