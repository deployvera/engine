// SPDX-License-Identifier: FSL-1.1-ALv2
//! One Coolify application, database or service: breadcrumb, status, domains, the container
//! actions and the tabs (`?tab=`). The action forms are the Host page's (`/host/actions`), so scope,
//! CSRF, typed confirmation, protected names, rate limit and audit are the ones there. There is no
//! log tab: the engine's log path reads containers with its own labels only.

use super::appinfo;
use super::control::{self, Access, Outcome};
use super::coolify::{Data, Item};
use super::coolify_view::status_pill;
use super::host::{action_form, action_label, age_line, protected, state_look};
use super::host_routes::{RELOAD_WHILE_LOADING, coolify_data, coolify_notes, current};
use super::owners::Owner;
use super::pages::{esc, pill};
use super::traffic::{self, Fetched as Traffic, Report, Stat};
use super::{Admin, Signed, customers, not_found, page};
use crate::access::Scope;
use axum::extract::{Extension, Path, Query, State};
use axum::response::Response;
use contract::host::{Container, Snapshot, is_resource_uuid};
use serde::Deserialize;
use std::fmt::Write;
use std::time::Instant;

#[derive(Deserialize)]
pub struct DetailQuery {
    tab: Option<String>,
    skip: Option<String>,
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
    let Some(data) = coolify_data(&found) else {
        if matches!(found, super::coolify::Fetched::Loading) {
            body.push_str(RELOAD_WHILE_LOADING);
        }
        return Ok(page(&me, "workloads", "Coolify resource", &body));
    };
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
    let skip = query.skip.and_then(|s| s.parse().ok()).unwrap_or(0).min(appinfo::MAX_SKIP);
    // Only what the open tab shows is asked for, and only for an application.
    let client = &admin.coolify;
    let asked = if !data.applications.iter().any(|a| a.get("uuid") == Some(&uuid)) {
        Asked::Nothing
    } else {
        match tab {
            Tab::General => {
                let (auto, history) = tokio::join!(
                    appinfo::auto_deploy(client, &uuid),
                    appinfo::history(client, &uuid, 0)
                );
                Asked::Git(auto, history)
            }
            Tab::Deployments => Asked::History(appinfo::history(client, &uuid, skip).await, skip),
            Tab::Environment => Asked::Variables(appinfo::variables(client, &uuid).await),
            Tab::Containers => Asked::Nothing,
        }
    };
    let writer = me.actor.allows(Scope::Admin)
        && !admin.protected.contains(&uuid)
        && data.applications.iter().any(|a| a.get("uuid") == Some(&uuid));
    let grant = admin.sessions().grant(&me.id, Instant::now());
    let mut access = match (admin.control.enabled(), &grant) {
        (false, _) => Access::Off,
        (true, None) => Access::Locked,
        (true, Some(_)) => Access::Open,
    };
    let mut rollback = None;
    if let (true, Access::Open, Tab::Deployments, Some(grant)) = (writer, access, tab, &grant) {
        match admin.control.rollback_options(grant, &uuid).await {
            Outcome::Done(_, data) => rollback = Some(Ok(data)),
            Outcome::Failed(_, why) => rollback = Some(Err(why)),
            Outcome::Locked => {
                admin.sessions().drop_grant(&me.id);
                access = Access::Locked;
            }
        }
    }
    let flash = admin.sessions().take_flash(&me.id, &uuid);
    if let Some((ok, message)) = &flash {
        let class = if *ok { "note" } else { "bad" };
        let _ = write!(body, "<p class=\"{class}\">{}</p>", esc(message));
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
    let waiting = view.tab == Tab::General && reports.iter().any(|(_, r)| r.is_none());
    // A reload would wipe a half typed code and the message of the last change.
    if waiting && admin.traffic.enabled() && flash.is_none() && !(writer && access != Access::Off) {
        body.push_str(RELOAD_WHILE_LOADING);
    }
    Ok(page(&me, "workloads", &name, &body))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    General,
    Containers,
    Deployments,
    Environment,
}

/// What Coolify answered to the on-demand questions of the open tab (`appinfo`).
enum Asked {
    Nothing,
    Git(Result<Option<bool>, String>, Result<appinfo::History, String>),
    History(Result<appinfo::History, String>, u64),
    Variables(Result<std::collections::BTreeMap<String, appinfo::Variable>, String>),
}

impl Tab {
    fn parse(text: Option<&str>) -> Self {
        match text {
            Some("containers") => Tab::Containers,
            Some("deployments") => Tab::Deployments,
            Some("environment") => Tab::Environment,
            _ => Tab::General,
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
    rollback: Option<&'a Result<serde_json::Value, String>>,
}

impl<'a> View<'a> {
    /// The CSRF token when this viewer may change this resource through the platform.
    fn writer(&self, kind: &str) -> Option<&'a str> {
        let listed = self.protected.iter().any(|one| one == self.uuid);
        self.csrf.filter(|_| kind == "application" && !listed)
    }
}

/// Coolify's project and environment of a resource.
fn place<'a>(data: &'a Data, item: &Item) -> Option<(&'a str, &'a str)> {
    let id = item.get("environment_id")?;
    data.projects.iter().find_map(|project| {
        let env = project.environments.iter().find(|e| e.get("id") == Some(id))?;
        let name = |i: &'a Item| i.get("name").map_or("?", String::as_str);
        Some((name(&project.item), name(env)))
    })
}

/// The action bar of one container: protected ones show disabled buttons and the reason.
fn actions(container: &Container, csrf: Option<&str>, listed: &[String]) -> String {
    if let Some(reason) = protected(container, listed) {
        return format!(
            "<div class=\"actions\"><span class=\"pill mute\">protected</span> \
             <span class=\"note\">{}</span><button disabled>Restart</button>\
             <button disabled>Stop</button><button disabled>Start</button></div>",
            esc(reason)
        );
    }
    let Some(csrf) = csrf else {
        return "<p class=\"note\">Container actions need a token with the admin scope.</p>"
            .to_owned();
    };
    let mut out = String::from("<div class=\"actions\">");
    for action in ["restart", "stop"] {
        let _ = write!(
            out,
            "<details><summary>{}</summary>{}</details>",
            action_label(action),
            action_form(container, action, csrf)
        );
    }
    out.push_str(&action_form(container, "start", csrf));
    out.push_str("</div>");
    out
}

/// The switches that go through the controller: one container here, more on their own tab.
fn switches(out: &mut String, view: &View, containers: &[&Container]) {
    match containers[..] {
        [] if view.protected.iter().any(|one| one == view.uuid) => out.push_str(
            "<p class=\"note\">Protected: part of the platform itself: act on it in Coolify.</p>",
        ),
        [] => out.push_str("<p class=\"note\">No container carries this uuid.</p>"),
        [one] => out.push_str(&actions(one, view.csrf, view.protected)),
        _ => {
            let _ = write!(
                out,
                "<p class=\"note\">{} containers: <a href=\"?tab=containers\">actions per container</a></p>",
                containers.len()
            );
        }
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

    let customer = match view.owner {
        Some(o) if customers::code_ok(&o.customer) => {
            format!("<a href=\"/customers/{0}\">{0}</a>", esc(&o.customer))
        }
        Some(o) => esc(&o.customer),
        None => "sahibi bilinmiyor".to_owned(),
    };
    let project = place(data, item)
        .map_or_else(|| "-".to_owned(), |(p, e)| format!("{} ({})", esc(p), esc(e)));
    let mut out = format!(
        "<div class=\"reshead\"><div><p class=\"note\">{customer} / {project} / {}</p>\
         <p>{} {}</p>",
        esc(&name),
        esc(kind),
        status_pill(item.get("status").map_or("", String::as_str))
    );
    let domains: Vec<String> = item
        .get("fqdn")
        .map(|f| f.split(',').map(str::trim).filter(|d| !d.is_empty()).collect::<Vec<_>>())
        .unwrap_or_default()
        .into_iter()
        .map(customers::domain_link)
        .collect();
    if !domains.is_empty() {
        let _ = write!(out, "<p>{}</p>", domains.join(" \u{b7} "));
    }
    out.push_str("</div>");
    let platform = view.writer(kind).filter(|_| view.access != Access::Off);
    if let Some(csrf) = platform {
        let tab = match view.tab {
            Tab::General => "general",
            Tab::Containers => "containers",
            Tab::Deployments => "deployments",
            Tab::Environment => "environment",
        };
        out.push_str(&control::bar(uuid, &name, csrf, tab, view.access));
    } else {
        if view.writer(kind).is_some() {
            out.push_str(control::OFF_NOTE);
        }
        switches(&mut out, view, &containers);
    }
    out.push_str("</div>");

    out.push_str("<nav class=\"tabs res\">");
    let mut tabs =
        vec![(Tab::General, "general", "General"), (Tab::Containers, "containers", "Containers")];
    if kind == "application" {
        tabs.push((Tab::Deployments, "deployments", "Deployments"));
        tabs.push((Tab::Environment, "environment", "Environment"));
    }
    for (tab, key, label) in tabs {
        let on = if tab == view.tab { " class=\"on\"" } else { "" };
        let _ = write!(out, "<a{on} href=\"?tab={key}\">{label}</a>");
    }
    out.push_str("</nav>");

    match view.tab {
        Tab::General => general(&mut out, view, kind, item),
        Tab::Containers => container_list(&mut out, view, &containers),
        Tab::Deployments | Tab::Environment => match view.asked {
            Asked::History(found, skip) => {
                out.push_str(&appinfo::deployments_tab(found, *skip));
                if let Some(csrf) = platform {
                    match view.rollback {
                        Some(found) => out.push_str(&control::rollback_section(uuid, csrf, found)),
                        None => out.push_str(
                            "<p class=\"note\">Unlock changes above to see roll back options.</p>",
                        ),
                    }
                }
            }
            Asked::Variables(found) => {
                out.push_str(&appinfo::environment_tab(found));
                if let Some(csrf) = platform {
                    if view.access == Access::Open {
                        let names = found.iter().flat_map(|variables| variables.keys());
                        out.push_str(&control::env_forms(uuid, csrf, names));
                    } else {
                        out.push_str(
                            "<p class=\"note\">Unlock changes above to edit variables.</p>",
                        );
                    }
                }
            }
            Asked::Nothing | Asked::Git(..) => {}
        },
    }
    Some((name, out))
}

fn general(out: &mut String, view: &View, kind: &str, item: &Item) {
    match view.owner {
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
    if let Asked::Git(auto, history) = view.asked {
        out.push_str(&appinfo::git_section(item, auto, history));
        if let Some(csrf) = view.writer(kind) {
            match view.access {
                Access::Open => {
                    let branch = item.get("git_branch").map_or("", String::as_str);
                    let auto = auto.as_ref().ok().copied().flatten();
                    out.push_str(&control::git_forms(view.uuid, csrf, branch, auto));
                }
                Access::Locked => out.push_str(
                    "<p class=\"note\">Unlock changes above to edit branch or auto-deploy.</p>",
                ),
                Access::Off => {}
            }
        }
    }
    out.push_str("<h2>Fields</h2>");
    out.push_str(&kv_table(item));
    let schedules: Vec<_> = view.data.backups.iter().filter(|b| b.database == view.uuid).collect();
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
    if kind != "database" {
        out.push_str("<h2>Traffic</h2><table><tr><th>Range</th><th>Requests</th><th>4xx</th><th>5xx</th><th>Avg</th><th>Unique IPs</th></tr>");
        for (days, report) in view.traffic {
            let _ = write!(out, "<tr><th>{days} d</th>");
            match report {
                Some(r) => out.push_str(&traffic_cell(r.traffic.get(view.uuid))),
                None => out.push_str("<td colspan=\"5\">not available</td>"),
            }
            out.push_str("</tr>");
        }
        out.push_str("</table>");
    }
}

fn container_list(out: &mut String, view: &View, containers: &[&Container]) {
    let _ = write!(out, "<p>{}</p>", age_line(view.snapshot_age));
    if containers.is_empty() {
        out.push_str("<p>No container carries this uuid.</p>");
    }
    for c in containers {
        let (class, label) = state_look(c);
        let _ = write!(
            out,
            "<h2><a class=\"mono\" href=\"/host/c/{}\">{}</a></h2><p>{} \
             <span class=\"mono\">{}</span> <span class=\"meta\">{}</span></p>",
            esc(&c.id),
            esc(&c.name),
            pill(class, &label),
            esc(&c.image),
            esc(&c.status)
        );
        // With one container the bar at the top already acts on it.
        // With platform access the bar above is the way to act on an application.
        let platform = view.access != Access::Off
            && view.data.applications.iter().any(|a| a.get("uuid").is_some_and(|u| u == view.uuid));
        if containers.len() > 1 && !platform {
            out.push_str(&actions(c, view.csrf, view.protected));
        }
    }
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
        assert!(html.contains("<td>200</td>") && html.contains("not available"));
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
        for action in ["start", "stop", "restart"] {
            assert!(html.contains(&format!("name=\"action\" value=\"{action}\"")), "{action}");
        }
        assert_eq!(html.matches("name=\"confirm\"").count(), 2, "stop and restart");

        let reader = page(vec![container()], Tab::General, None);
        assert!(!reader.contains("<form") && reader.contains("admin scope"));

        let mut core = container();
        core.name = "coolify-proxy".into();
        core.kind = Kind::CoolifyCore;
        let locked = page(vec![core], Tab::General, Some("c"));
        assert!(locked.contains("protected") && !locked.contains("<form"));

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
