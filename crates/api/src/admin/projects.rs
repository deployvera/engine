// SPDX-License-Identifier: FSL-1.1-ALv2
//! Projects as Coolify lays them out: a grid of projects, and one project's environments with
//! their applications, databases and services as cards. A project is named after its customer,
//! because Coolify's own project names are generated codes.

use super::coolify::{Data, Item};
use super::host_routes::{RELOAD_WHILE_LOADING, coolify_data, coolify_notes};
use super::inventory::{age, domains_of, last_deploy};
use super::inventory_routes::{now, resource_uuids};
use super::owners::Owner;
use super::pages::{self, esc};
use super::ui::{self, crumbs, dot, icon, links, status_look};
use super::{Admin, Signed, failed, not_found, page};
use crate::access::Scope;
use axum::extract::{Extension, Path, Query, State};
use axum::response::Response;
use contract::host::is_resource_uuid;
use contract::model::Workload;
use contract::store;
use serde::Deserialize;
use std::collections::HashMap;
use std::fmt::Write;

type Owners = HashMap<String, Owner>;

fn text<'a>(item: &'a Item, key: &str) -> &'a str {
    item.get(key).map_or("", String::as_str)
}

/// Applications, databases and services of one environment.
fn of_env<'a>(data: &'a Data, env: &Item) -> [Vec<&'a Item>; 3] {
    let id = env.get("id");
    let pick = |list: &'a [Item]| -> Vec<&'a Item> {
        list.iter().filter(|i| id.is_some() && i.get("environment_id") == id).collect()
    };
    [pick(&data.applications), pick(&data.databases), pick(&data.services)]
}

struct Card {
    uuid: String,
    title: String,
    sub: String,
    /// Applications, databases, services.
    counts: [usize; 3],
    running: usize,
    failing: usize,
    /// Coolify's answer about its environments has arrived; until then nothing is known of it.
    known: bool,
    /// Everything the search looks at, in lower case.
    search: String,
}

fn cards(data: &Data, owners: &Owners) -> Vec<Card> {
    let mut out: Vec<Card> = data
        .projects
        .iter()
        .filter_map(|project| {
            let uuid = project.item.get("uuid")?.clone();
            let name = text(&project.item, "name").to_owned();
            let mut counts = [0; 3];
            let (mut running, mut failing) = (0, 0);
            let mut search = format!("{name} {}", text(&project.item, "description"));
            let mut owner = None;
            for env in &project.environments {
                for (index, items) in of_env(data, env).iter().enumerate() {
                    counts[index] += items.len();
                    for item in items {
                        match status_look(text(item, "status")).0 {
                            "ok" => running += 1,
                            "mute" => {}
                            _ => failing += 1,
                        }
                        let _ = write!(search, " {} {}", text(item, "name"), text(item, "fqdn"));
                        owner = owner.or_else(|| owners.get(text(item, "uuid")));
                    }
                }
            }
            let (title, sub) = match owner {
                Some(o) => {
                    let _ = write!(search, " {} {}", o.customer, o.email);
                    let title = if o.email.is_empty() { &o.customer } else { &o.email };
                    let plan = if o.plan.is_empty() { "" } else { " \u{b7} " };
                    (title.clone(), format!("{}{plan}{} \u{b7} {name}", o.customer, o.plan))
                }
                None => (name, text(&project.item, "description").to_owned()),
            };
            let search = search.to_lowercase();
            let known = !project.environments.is_empty();
            Some(Card { uuid, title, sub, counts, running, failing, known, search })
        })
        .collect();
    // What needs a look first, then the projects with something in them.
    out.sort_by_key(|c| {
        (c.failing == 0, c.counts.iter().sum::<usize>() == 0, c.title.to_lowercase())
    });
    out
}

const KINDS: [(&str, &str); 3] =
    [("Uygulamalar", "uygulama"), ("Veritabanları", "veritabanı"), ("Hizmetler", "hizmet")];

fn grid(cards: &[Card], q: &str) -> String {
    let wanted = q.trim().to_lowercase();
    let shown: Vec<&Card> = cards.iter().filter(|c| c.search.contains(&wanted)).collect();
    let empty = |c: &&Card| c.known && c.counts.iter().sum::<usize>() == 0;
    let mut out = format!(
        "<form method=\"get\" class=\"find\"><input type=\"search\" name=\"q\" maxlength=\"80\" \
         value=\"{}\" placeholder=\"Bu listede ara\" aria-label=\"Proje ara\">\
         <button>Ara</button></form><p class=\"hint\">{} proje</p>",
        esc(q),
        shown.len()
    );
    let missing = cards.iter().filter(|c| !c.known).count();
    if missing > 0 {
        let _ = write!(
            out,
            "<p class=\"note\">{missing} projenin bilgisi henüz gelmedi. Arama bunları bulamayabilir, \
             birazdan sayfayı yenile.</p>"
        );
    }
    if shown.is_empty() {
        out.push_str(&ui::empty("Aramaya uyan proje yok."));
        return out;
    }
    let draw = |out: &mut String, c: &Card| {
        let what: Vec<String> = c
            .counts
            .iter()
            .zip(KINDS)
            .filter(|(n, _)| **n > 0)
            .map(|(n, (_, word))| format!("{n} {word}"))
            .collect();
        let total: usize = c.counts.iter().sum();
        let state = match (total, c.failing, c.running) {
            (0, ..) => String::new(),
            (_, 0, 0) => dot("mute", "Hepsi durmuş"),
            (_, 0, n) if n == total => dot("ok", "Çalışıyor"),
            (_, 0, n) => dot("ok", &format!("{n}/{total} çalışıyor")),
            (_, bad, _) => dot("bad", &format!("{bad} kaynakta sorun")),
        };
        let _ = write!(
            out,
            "<a class=\"tile\" href=\"/projects/{}\"><strong>{}</strong><small>{}</small>\
             <span class=\"tf\">{state}<small>{}</small></span></a>",
            esc(&c.uuid),
            esc(&c.title),
            esc(&c.sub),
            match (c.known, what.is_empty()) {
                (false, _) => "Bilgi henüz gelmedi".to_owned(),
                (_, true) => "Boş".to_owned(),
                _ => what.join(", "),
            },
        );
    };
    out.push_str("<div class=\"tiles\">");
    shown.iter().filter(|c| !empty(c)).for_each(|c| draw(&mut out, c));
    out.push_str("</div>");
    let bare: Vec<&&Card> = shown.iter().filter(|c| empty(c)).collect();
    if !bare.is_empty() {
        let _ = write!(
            out,
            "<details class=\"more\"><summary>{} boş proje</summary><div class=\"tiles\">",
            bare.len()
        );
        bare.iter().for_each(|c| draw(&mut out, c));
        out.push_str("</div></details>");
    }
    out
}

/// The engine's own workloads that match the search: id, host names and tags.
fn engine_tiles(list: &[Workload], previews: &HashMap<String, i64>, q: &str) -> String {
    let wanted = q.trim().to_lowercase();
    let mut out = String::from("<div class=\"tiles\">");
    let mut shown = 0;
    for w in list {
        let haystack = format!("{} {} {}", w.id, w.hosts.join(" "), w.spec.tags.join(" "));
        if !haystack.to_lowercase().contains(&wanted) {
            continue;
        }
        shown += 1;
        let tags: String =
            w.spec.tags.iter().map(|tag| format!("<small>#{}</small>", esc(tag))).collect();
        let previews = previews
            .get(&w.id)
            .map(|count| format!("<small>{count} açık önizleme</small>"))
            .unwrap_or_default();
        let (class, word) = pages::state_look(w);
        let _ = write!(
            out,
            "<a class=\"tile\" href=\"/workloads/{0}\"><strong>{0}</strong><small>{1}</small>{3}{previews}\
             <span class=\"tf\">{2}</span></a>",
            esc(&w.id),
            esc(w.hosts.first().map_or("Alan adı yok", String::as_str)),
            dot(class, &word),
            tags,
        );
    }
    out.push_str("</div>");
    if shown == 0 {
        return ui::empty("Aramaya uyan uygulama yok.");
    }
    out
}

/// A resource inside its environment.
fn resource(item: &Item, kind: usize, data: &Data, now: i64) -> String {
    let (class, word) = status_look(text(item, "status"));
    let name = text(item, "name");
    let line = match kind {
        0 => domains_of(item)
            .first()
            .map_or("Alan adı yok".to_owned(), |d| d.trim_start_matches("https://").to_owned()),
        1 => item.get("image").or_else(|| item.get("type")).cloned().unwrap_or_default(),
        _ => text(item, "description").to_owned(),
    };
    let deploy = (kind == 0)
        .then(|| last_deploy(data, name))
        .flatten()
        .filter(|d| !d.created_at.is_empty())
        .map_or(String::new(), |d| {
            format!("<small>Son yayın {} önce</small>", esc(&age(&d.created_at, now)))
        });
    format!(
        "<a class=\"tile\" href=\"/workloads/coolify/{}\"><strong>{}</strong><small>{}</small>\
         <span class=\"tf\">{}{deploy}</span></a>",
        esc(text(item, "uuid")),
        esc(name),
        esc(&line),
        dot(class, &word),
    )
}

/// Title and body of one project's page; `None` when Coolify knows no such project.
fn project(
    data: &Data,
    owners: &Owners,
    uuid: &str,
    env: Option<&str>,
    now: i64,
) -> Option<(String, String)> {
    let found = data.projects.iter().find(|p| p.item.get("uuid").is_some_and(|u| u == uuid))?;
    let card = cards(data, owners).into_iter().find(|c| c.uuid == uuid)?;
    let mut out = crumbs(&[
        (Some("/projects".to_owned()), "Projeler".to_owned()),
        (None, card.title.clone()),
    ]);
    let _ = write!(
        out,
        "<header class=\"head\"><div><h1>{}</h1><p class=\"hint\">{}</p></div></header>",
        esc(&card.title),
        esc(&card.sub)
    );
    let open = found
        .environments
        .iter()
        .find(|e| env.is_some_and(|wanted| text(e, "id") == wanted))
        .or_else(|| found.environments.first());
    let Some(open) = open else {
        out.push_str(&ui::empty("Bu projenin ortam bilgisi henüz gelmedi; birazdan yenile."));
        return Some((card.title, out));
    };
    let tabs: Vec<(String, &str, bool)> = found
        .environments
        .iter()
        .map(|e| (format!("?env={}", text(e, "id")), text(e, "name"), std::ptr::eq(e, open)))
        .collect();
    let escaped: Vec<String> = tabs.iter().map(|t| esc(t.1)).collect();
    let tabs: Vec<_> =
        tabs.into_iter().zip(&escaped).map(|((h, _, on), t)| (h, t.as_str(), on)).collect();
    out.push_str(&links("tabbar", "Ortamlar", &tabs));
    let groups = of_env(data, open);
    if groups.iter().all(Vec::is_empty) {
        out.push_str(&ui::empty("Bu ortamda kaynak yok."));
    }
    for (kind, items) in groups.iter().enumerate().filter(|(_, items)| !items.is_empty()) {
        let _ = write!(out, "<h2>{}</h2><div class=\"tiles\">", KINDS[kind].0);
        items.iter().for_each(|item| out.push_str(&resource(item, kind, data, now)));
        out.push_str("</div>");
    }
    Some((card.title, out))
}

#[derive(Deserialize)]
pub struct ProjectsQuery {
    q: Option<String>,
    env: Option<String>,
}

pub async fn projects_page(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Query(query): Query<ProjectsQuery>,
) -> Result<Response, Response> {
    let client = admin.app.pool.get().await.map_err(failed)?;
    let mut list = store::list_applications(&client).await.map_err(failed)?;
    let previews = contract::previews::counts(&client).await.map_err(failed)?;
    let previews: HashMap<String, i64> = previews.into_iter().collect();
    drop(client);
    // Trial builds of the automation are not projects.
    list.retain(|w| !super::ops::is_automation(&w.id));
    let found = admin.coolify.get_now(false).await;
    let mut body: String =
        coolify_notes(&found).iter().map(|n| format!("<p class=\"note\">{}</p>", esc(n))).collect();
    if matches!(found, super::coolify::Fetched::Loading) {
        body.push_str(RELOAD_WHILE_LOADING);
    }
    let mut new = if me.actor.allows(Scope::Write) {
        format!(
            "<a class=\"btn primary\" href=\"/workloads/new\">{} Yeni uygulama</a>",
            icon("plus")
        )
    } else {
        String::new()
    };
    if me.actor.allows(Scope::Write) {
        new.push_str("<a class=\"btn\" href=\"/workloads/new/database\">Yeni veritabanı</a>");
    }
    if me.actor.allows(Scope::Admin) {
        let _ = write!(new, "<a class=\"btn\" href=\"/workloads/new/service\">Yeni servis</a>");
    }
    let _ = write!(
        body,
        "<header class=\"head\"><h1>Projeler</h1><div class=\"acts\">{new}</div></header>"
    );
    let client = admin.app.pool.get().await.map_err(failed)?;
    let own = contract::projects::list(&client).await.map_err(failed)?;
    drop(client);
    body.push_str(&super::organize::section(&me.csrf, me.actor.allows(Scope::Write), &own));
    let q: String = query.q.unwrap_or_default().chars().take(80).collect();
    let data = coolify_data(&found);
    if let Some(data) = &data {
        let owners = admin.owners.resolve(&resource_uuids(data)).await.owners;
        body.push_str(&grid(&cards(data, &owners), &q));
    }
    if !list.is_empty() {
        body.push_str("<h2>Kendi motorumuzda çalışanlar</h2>");
        // The Coolify grid above brings the search box; without it this list needs its own.
        if data.is_none() {
            let _ = write!(
                body,
                "<form method=\"get\" class=\"find\"><input type=\"search\" name=\"q\" \
                 maxlength=\"80\" value=\"{}\" placeholder=\"ad, alan adı veya etiket\" \
                 aria-label=\"Uygulama ara\"><button>Ara</button></form>",
                esc(&q)
            );
        }
        body.push_str(&engine_tiles(&list, &previews, &q));
    }
    Ok(page(&me, "projects", "Projeler", &body))
}

pub async fn project_page(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(uuid): Path<String>,
    Query(query): Query<ProjectsQuery>,
) -> Result<Response, Response> {
    if !is_resource_uuid(&uuid) {
        return Err(not_found(&me));
    }
    let found = admin.coolify.get_now(false).await;
    let mut body: String =
        coolify_notes(&found).iter().map(|n| format!("<p class=\"note\">{}</p>", esc(n))).collect();
    let Some(data) = coolify_data(&found) else {
        if matches!(found, super::coolify::Fetched::Loading) {
            body.push_str(RELOAD_WHILE_LOADING);
        }
        return Ok(page(&me, "projects", "Proje", &body));
    };
    let owners = admin.owners.resolve(&resource_uuids(&data)).await.owners;
    let (title, html) = project(&data, &owners, &uuid, query.env.as_deref(), now())
        .ok_or_else(|| not_found(&me))?;
    body.push_str(&html);
    Ok(page(&me, "projects", &title, &body))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::coolify::{ENVIRONMENT, PROJECT, Project, pick};
    use crate::admin::inventory::tests::{A, data, owners};
    use serde_json::json;

    const P: &str = "pppppppppppppppppppp1111";

    fn placed() -> Data {
        let mut data = data();
        data.applications[0].insert("environment_id", "7".into());
        let environment = |id: u8, name: &str| pick(&json!({"id": id, "name": name}), ENVIRONMENT);
        data.projects = vec![
            Project {
                item: pick(&json!({"uuid": "empty", "name": "bos"}), PROJECT),
                environments: vec![],
            },
            Project {
                item: pick(&json!({"uuid": P, "name": "deployvera-x"}), PROJECT),
                environments: vec![environment(7, "production"), environment(8, "<i>")],
            },
        ];
        data
    }

    #[test]
    fn engine_tiles_show_and_filter_by_tag() {
        let mut w = Workload {
            id: "api".into(),
            uid: String::new(),
            image: String::new(),
            replicas: 1,
            node_id: None,
            port: None,
            hosts: vec![],
            spec: Default::default(),
            source: None,
            generation: 1,
            observed_generation: 1,
            current_release: None,
            last_deploy_failed: false,
        };
        w.spec.tags = vec!["Prod".into()];
        let list = [w];
        assert!(engine_tiles(&list, &HashMap::new(), "prod").contains("<small>#Prod</small>"));
        assert!(!engine_tiles(&list, &HashMap::new(), "staging").contains("/workloads/api"));
    }

    #[test]
    fn a_project_carries_its_customers_name_and_is_found_by_domain() {
        let cards = cards(&placed(), &owners());
        assert_eq!((cards[0].title.as_str(), cards[0].counts), ("a@example.com", [1, 0, 0]));
        assert_eq!(cards[1].title, "bos", "empty projects come last");
        let html = grid(&cards, "B.example.com");
        assert!(html.contains(&format!("/projects/{P}")) && !html.contains("/projects/empty"));
        assert!(html.contains("DV-1 \u{b7} pro \u{b7} deployvera-x"));
        let all = grid(&cards, "");
        assert!(all.contains("1 projenin bilgisi henüz gelmedi") && !all.contains("boş proje"));
        assert!(grid(&cards, "yok-boyle").contains("uyan proje yok"));
    }

    #[test]
    fn an_environment_shows_only_its_own_resources_escaped() {
        let (data, owners) = (placed(), owners());
        let (_, first) = project(&data, &owners, P, None, 0).unwrap();
        assert!(
            first.contains(&format!("/workloads/coolify/{A}")) && first.contains("shop &lt;b&gt;")
        );
        assert!(!first.contains("<b>s") && !first.contains("<i>") && first.contains("&lt;i&gt;"));
        let (_, second) = project(&data, &owners, P, Some("8"), 0).unwrap();
        assert!(second.contains("kaynak yok") && !second.contains(A));
        assert!(project(&data, &owners, "none", None, 0).is_none());
    }
}
