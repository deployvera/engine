// SPDX-License-Identifier: AGPL-3.0-only
//! The "Coolify" page: servers, projects with their environments, applications, databases,
//! services, scheduled backups and the deployment queue, as tables. Only what `coolify::pick` kept
//! is ever drawn; every cell is escaped. Each resource links to its Host card(s) by uuid, and the
//! Host pages link back with `/coolify?q=<uuid>`.

use super::coolify::{Data, Item};
use super::pages::{esc, pill};
use contract::host::Snapshot;
use std::fmt::Write;

fn cell(item: &Item, key: &str) -> String {
    esc(item.get(key).map_or("-", String::as_str))
}

pub fn status_pill(status: &str) -> String {
    let class = if status.starts_with("running") && !status.contains("unhealthy") {
        "ok"
    } else if status.starts_with("running")
        || status.starts_with("starting")
        || status.starts_with("restarting")
    {
        "warn"
    } else {
        "mute"
    };
    pill(class, if status.is_empty() { "-" } else { status })
}

fn matches(item: &Item, query: &str) -> bool {
    query.is_empty() || item.values().any(|value| value.to_lowercase().contains(query))
}

fn host_links(item: &Item, snapshot: &Snapshot) -> String {
    let Some(uuid) = item.get("uuid") else { return "-".to_owned() };
    let links: Vec<String> = snapshot
        .containers
        .iter()
        .filter(|c| c.resource_uuid.as_deref() == Some(uuid.as_str()))
        .map(|c| {
            format!(
                "<a class=\"mono\" href=\"/host/c/{}\">{}</a> {}",
                esc(&c.id),
                esc(&c.name.chars().take(24).collect::<String>()),
                pill(super::host::state_look(c).0, &c.state)
            )
        })
        .collect();
    if links.is_empty() { "no container".to_owned() } else { links.join("<br>") }
}

fn table(out: &mut String, title: &str, head: &[&str], rows: Vec<Vec<String>>) {
    if rows.is_empty() {
        return;
    }
    let _ = write!(out, "<h2>{}</h2><table><tr>", esc(title));
    for h in head {
        let _ = write!(out, "<th>{h}</th>");
    }
    out.push_str("</tr>");
    for row in rows {
        out.push_str("<tr>");
        for c in row {
            let _ = write!(out, "<td>{c}</td>");
        }
        out.push_str("</tr>");
    }
    out.push_str("</table>");
}

pub fn page(data: &Data, snapshot: &Snapshot, query: &str, notes: &[String]) -> String {
    let query = query.trim().to_lowercase();
    let mut out = String::new();
    for note in notes {
        let _ = write!(out, "<p class=\"note\">{}</p>", esc(note));
    }
    let _ = write!(
        out,
        "<form method=\"get\" action=\"/coolify\" class=\"find\"><input name=\"q\" value=\"{}\" maxlength=\"80\" placeholder=\"search name, uuid, domain, status\">\
         <button>Search</button> <a href=\"/coolify?refresh=1\">Refresh from Coolify</a> <a href=\"/verify\">Doğrulama</a></form>",
        esc(&query)
    );
    table(
        &mut out,
        "Servers",
        &["Name", "IP", "Reachable", "Usable"],
        data.servers
            .iter()
            .filter(|i| matches(i, &query))
            .map(|i| vec![cell(i, "name"), cell(i, "ip"), cell(i, "reachable"), cell(i, "usable")])
            .collect(),
    );
    let mut placed: Vec<&Item> = Vec::new();
    for project in &data.projects {
        for env in &project.environments {
            let id = env.get("id");
            let of_env = |i: &&Item| id.is_some() && i.get("environment_id") == id;
            let title = format!(
                "{} / {}",
                project.item.get("name").map_or("?", String::as_str),
                env.get("name").map_or("?", String::as_str)
            );
            let apps: Vec<&Item> = data.applications.iter().filter(of_env).collect();
            let dbs: Vec<&Item> = data.databases.iter().filter(of_env).collect();
            let svcs: Vec<&Item> = data.services.iter().filter(of_env).collect();
            placed.extend(apps.iter().chain(dbs.iter()).chain(svcs.iter()));
            section(&mut out, &title, &apps, &dbs, &svcs, snapshot, &query);
        }
    }
    let (apps, dbs, svcs) = (
        loose(&data.applications, &placed),
        loose(&data.databases, &placed),
        loose(&data.services, &placed),
    );
    section(&mut out, "Not in a known project", &apps, &dbs, &svcs, snapshot, &query);

    let name_of = |uuid: &str| {
        data.databases
            .iter()
            .find(|d| d.get("uuid").is_some_and(|u| u == uuid))
            .and_then(|d| d.get("name"))
            .cloned()
            .unwrap_or_default()
    };
    table(
        &mut out,
        "Scheduled backups",
        &["Database", "Schedule", "Enabled", "Last execution", "Size", "When"],
        data.backups
            .iter()
            .filter_map(|b| {
                let last = b
                    .executions
                    .iter()
                    .max_by_key(|e| e.get("created_at").cloned().unwrap_or_default());
                let row = vec![
                    esc(&name_of(&b.database)),
                    cell(&b.item, "frequency"),
                    cell(&b.item, "enabled"),
                    last.map_or("never".to_owned(), |e| {
                        pill(
                            if e.get("status").is_some_and(|s| s == "success") {
                                "ok"
                            } else {
                                "bad"
                            },
                            e.get("status").map_or("?", String::as_str),
                        )
                    }),
                    last.map_or("-".to_owned(), |e| cell(e, "size")),
                    last.map_or("-".to_owned(), |e| cell(e, "created_at")),
                ];
                (query.is_empty()
                    || row.join(" ").to_lowercase().contains(&query)
                    || b.database.contains(&query))
                .then_some(row)
            })
            .collect(),
    );
    table(
        &mut out,
        "Deployment queue",
        &["Application", "Status", "Commit", "Created"],
        data.deployments
            .iter()
            .filter(|i| matches(i, &query))
            .map(|i| {
                vec![
                    cell(i, "application"),
                    cell(i, "status"),
                    format!("<span class=\"mono\">{}</span>", cell(i, "commit")),
                    cell(i, "created_at"),
                ]
            })
            .collect(),
    );
    out
}

fn loose<'a>(all: &'a [Item], placed: &[&Item]) -> Vec<&'a Item> {
    all.iter().filter(|i| !placed.iter().any(|p| std::ptr::eq(*p, *i))).collect()
}

fn section(
    out: &mut String,
    title: &str,
    apps: &[&Item],
    dbs: &[&Item],
    svcs: &[&Item],
    snapshot: &Snapshot,
    query: &str,
) {
    let apps: Vec<_> = apps.iter().filter(|i| matches(i, query)).collect();
    let dbs: Vec<_> = dbs.iter().filter(|i| matches(i, query)).collect();
    let svcs: Vec<_> = svcs.iter().filter(|i| matches(i, query)).collect();
    if apps.is_empty() && dbs.is_empty() && svcs.is_empty() {
        return;
    }
    table(
        out,
        &format!("{title}: applications"),
        &["Name", "Domain", "Repository", "Build", "Status", "Limits", "Container"],
        apps.iter()
            .map(|i| {
                vec![
                    format!("<span id=\"{}\">{}</span>", cell(i, "uuid"), cell(i, "name")),
                    cell(i, "fqdn"),
                    format!("{} @ {}", cell(i, "git_repository"), cell(i, "git_branch")),
                    cell(i, "build_pack"),
                    status_pill(i.get("status").map_or("", String::as_str)),
                    format!("{} / {} cpu", cell(i, "limits_memory"), cell(i, "limits_cpus")),
                    host_links(i, snapshot),
                ]
            })
            .collect(),
    );
    table(
        out,
        &format!("{title}: databases"),
        &["Name", "Type", "Status", "Public", "Port", "Container"],
        dbs.iter()
            .map(|i| {
                vec![
                    format!("<span id=\"{}\">{}</span>", cell(i, "uuid"), cell(i, "name")),
                    cell(i, "type"),
                    status_pill(i.get("status").map_or("", String::as_str)),
                    if i.get("is_public").is_some_and(|v| v == "true") {
                        pill("bad", "public")
                    } else {
                        "no".to_owned()
                    },
                    cell(i, "public_port"),
                    host_links(i, snapshot),
                ]
            })
            .collect(),
    );
    table(
        out,
        &format!("{title}: services"),
        &["Name", "Status", "Container"],
        svcs.iter()
            .map(|i| {
                vec![
                    format!("<span id=\"{}\">{}</span>", cell(i, "uuid"), cell(i, "name")),
                    status_pill(i.get("status").map_or("", String::as_str)),
                    host_links(i, snapshot),
                ]
            })
            .collect(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::coolify::{APPLICATION, pick};

    #[test]
    fn the_page_shows_allow_listed_fields_escaped_and_links_to_host_cards() {
        let raw = serde_json::json!({"uuid": "aaaaaaaaaaaaaaaaaaaa1111", "name": "<script>x</script>", "status": "running:healthy",
            "environment_id": 1, "private_key": "PRIVATE-KEY-BODY", "manual_webhook_secret_github": "webhook-secret-xyz"});
        let data = Data {
            applications: vec![pick(&raw, APPLICATION)],
            projects: vec![crate::admin::coolify::Project {
                item: [("name", "Shop".to_owned())].into_iter().collect(),
                environments: vec![
                    [("id", "1".to_owned()), ("name", "production".to_owned())]
                        .into_iter()
                        .collect(),
                ],
            }],
            ..Data::default()
        };
        let container = contract::host::Container {
            id: "0123456789ab".into(),
            name: "aaaaaaaaaaaaaaaaaaaa1111-1".into(),
            image: "i".into(),
            kind: contract::host::Kind::CoolifyApp,
            resource_uuid: Some("aaaaaaaaaaaaaaaaaaaa1111".into()),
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
        let html = page(
            &data,
            &Snapshot { containers: vec![container], facts: None, detail_age_secs: None },
            "",
            &[],
        );
        assert!(
            !html.contains("<script>")
                && !html.contains("PRIVATE-KEY-BODY")
                && !html.contains("webhook-secret-xyz")
        );
        assert!(html.contains("&lt;script&gt;") && html.contains("Shop / production"));
        assert!(html.contains("href=\"/host/c/0123456789ab\""));
        assert!(!page(&data, &Snapshot::default(), "nomatch", &[]).contains("&lt;script&gt;"));
    }
}
