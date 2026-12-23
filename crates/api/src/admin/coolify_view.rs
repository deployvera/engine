// SPDX-License-Identifier: FSL-1.1-ALv2
//! The "Coolify" page: servers, projects with their environments, applications, databases,
//! services, scheduled backups and the deployment queue, as tables. Only what `coolify::pick` kept
//! is ever drawn; every cell is escaped. Each resource links to its Host card(s) by uuid, and the
//! Host pages link back with `/coolify?q=<uuid>`.

use super::coolify::{Data, Item};
use super::pages::{esc, pill};
use super::ui::{card, dot, status_look};
use contract::host::Snapshot;
use std::fmt::Write;

fn cell(item: &Item, key: &str) -> String {
    esc(item.get(key).map_or("-", String::as_str))
}

pub fn status_pill(status: &str) -> String {
    let (class, word) = status_look(status);
    dot(class, &word)
}

/// Coolify sends switches as `true` and `false`.
fn yes_no(item: &Item, key: &str) -> String {
    match item.get(key).map(String::as_str) {
        Some("true") => "evet".to_owned(),
        Some("false") => "hayır".to_owned(),
        _ => cell(item, key),
    }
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
                dot(super::host::state_look(c).0, &super::host::state_look(c).1)
            )
        })
        .collect();
    if links.is_empty() { "konteyner yok".to_owned() } else { links.join("<br>") }
}

fn table(out: &mut String, title: &str, head: &[&str], rows: Vec<Vec<String>>) {
    if rows.is_empty() {
        return;
    }
    let heading = esc(title);
    let mut html = String::from("<table><tr>");
    for h in head {
        let _ = write!(html, "<th>{h}</th>");
    }
    html.push_str("</tr>");
    for row in rows {
        html.push_str("<tr>");
        for c in row {
            let _ = write!(html, "<td>{c}</td>");
        }
        html.push_str("</tr>");
    }
    html.push_str("</table>");
    out.push_str(&card(&heading, "", &html));
}

pub fn page(data: &Data, snapshot: &Snapshot, query: &str, notes: &[String]) -> String {
    let query = query.trim().to_lowercase();
    let mut out = String::new();
    for note in notes {
        let _ = write!(out, "<p class=\"note\">{}</p>", esc(note));
    }
    let _ = write!(
        out,
        "<form method=\"get\" action=\"/coolify\" class=\"find\"><input name=\"q\" value=\"{}\" maxlength=\"80\" placeholder=\"ad, uuid, alan adı veya durum ara\">\
         <button>Ara</button> <a class=\"btn\" href=\"/coolify?refresh=1\">Coolify'dan yenile</a> <a class=\"btn\" href=\"/verify\">Taşıma kontrolü</a></form>",
        esc(&query)
    );
    table(
        &mut out,
        "Sunucular",
        &["Ad", "IP", "Erişilebilir", "Kullanılabilir"],
        data.servers
            .iter()
            .filter(|i| matches(i, &query))
            .map(|i| {
                vec![cell(i, "name"), cell(i, "ip"), yes_no(i, "reachable"), yes_no(i, "usable")]
            })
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
    section(&mut out, "Bilinen bir projede olmayanlar", &apps, &dbs, &svcs, snapshot, &query);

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
        "Zamanlanmış yedekler",
        &["Veritabanı", "Zamanlama", "Açık", "Son çalışma", "Boyut", "Zaman"],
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
                    yes_no(&b.item, "enabled"),
                    last.map_or("hiç".to_owned(), |e| {
                        match e.get("status").map_or("?", String::as_str) {
                            "success" => dot("ok", "Başarılı"),
                            "running" => dot("warn", "Çalışıyor"),
                            "failed" => dot("bad", "Başarısız"),
                            other => dot("bad", other),
                        }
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
        "Yayın kuyruğu",
        &["Uygulama", "Durum", "Commit", "Oluşturulma"],
        data.deployments
            .iter()
            .filter(|i| matches(i, &query))
            .map(|i| {
                vec![
                    cell(i, "application"),
                    esc(super::inventory::deploy_word(i.get("status").map_or("-", String::as_str))),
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
        &format!("{title}: uygulamalar"),
        &["Ad", "Alan adı", "Depo", "Derleme", "Durum", "Sınırlar", "Konteyner"],
        apps.iter()
            .map(|i| {
                vec![
                    format!("<span id=\"{}\">{}</span>", cell(i, "uuid"), cell(i, "name")),
                    cell(i, "fqdn"),
                    format!("{} @ {}", cell(i, "git_repository"), cell(i, "git_branch")),
                    cell(i, "build_pack"),
                    status_pill(i.get("status").map_or("", String::as_str)),
                    format!("{} / {} işlemci", cell(i, "limits_memory"), cell(i, "limits_cpus")),
                    host_links(i, snapshot),
                ]
            })
            .collect(),
    );
    table(
        out,
        &format!("{title}: veritabanları"),
        &["Ad", "Tür", "Durum", "Dışa açık", "Port", "Konteyner"],
        dbs.iter()
            .map(|i| {
                vec![
                    format!("<span id=\"{}\">{}</span>", cell(i, "uuid"), cell(i, "name")),
                    cell(i, "type"),
                    status_pill(i.get("status").map_or("", String::as_str)),
                    if i.get("is_public").is_some_and(|v| v == "true") {
                        pill("bad", "açık")
                    } else {
                        "hayır".to_owned()
                    },
                    cell(i, "public_port"),
                    host_links(i, snapshot),
                ]
            })
            .collect(),
    );
    table(
        out,
        &format!("{title}: servisler"),
        &["Ad", "Durum", "Konteyner"],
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
