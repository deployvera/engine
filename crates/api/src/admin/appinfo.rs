// SPDX-License-Identifier: FSL-1.1-ALv2
//! What an application's resource page asks Coolify on demand (read-only `GET`s through the one
//! client, nothing cached): deployment history, the auto-deploy setting and the environment
//! variable **names** with their flags. Only allow-listed fields are copied: a deployment's `logs`
//! and a variable's `value` are never picked, so they cannot be drawn or logged. When Coolify does
//! not answer, the resource page takes the same three from the copy (`copy.rs`).

use super::coolify::{self, Coolify, Item, pick};
use super::inventory::age;
use super::pages::esc;
use super::ui::{card, dot, empty, facts};
use super::verify::parse_utc;
use contract::model::valid_env_key;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fmt::Write;

/// Deployments per page, and how far back the Git section looks.
pub const PAGE: u64 = 20;
pub const MAX_SKIP: u64 = 10_000;
const MAX_VARIABLES: usize = 500;
const MESSAGE_CHARS: usize = 100;

pub struct History {
    pub count: u64,
    pub deployments: Vec<Item>,
}

#[derive(Default, serde::Serialize, serde::Deserialize)]
pub struct Variable {
    pub build: bool,
    pub runtime: bool,
    pub preview: bool,
}

/// `GET /deployments/applications/{uuid}` answers `{count, deployments}`, newest first.
pub async fn history(client: &Coolify, uuid: &str, skip: u64) -> Result<History, String> {
    let path = format!("/deployments/applications/{uuid}?skip={skip}&take={PAGE}");
    let raw = client.get_json(&path).await?;
    let list = raw.get("deployments").and_then(Value::as_array);
    let list = list.ok_or("Coolify sent an unexpected answer")?;
    Ok(History {
        count: raw.get("count").and_then(Value::as_u64).unwrap_or(0),
        deployments: list.iter().take(PAGE as usize).map(deployment).collect(),
    })
}

pub(super) fn deployment(raw: &Value) -> Item {
    let mut item = pick(raw, coolify::HISTORY);
    // Only the first line: picked apart, because `pick` drops the newlines that end it.
    if let Some(line) = raw["commit_message"].as_str().and_then(|m| m.lines().next()) {
        item.extend(pick(&json!({ "commit_message": line }), coolify::COMMIT_MESSAGE));
    }
    item
}

/// Whether a push deploys by itself; `None` when Coolify does not say.
pub async fn auto_deploy(client: &Coolify, uuid: &str) -> Result<Option<bool>, String> {
    let raw = client.get_json(&format!("/applications/{uuid}")).await?;
    Ok(raw["settings"]["is_auto_deploy_enabled"].as_bool())
}

/// Names and flags, sorted. A name saved for production and for previews is one row.
pub async fn variables(client: &Coolify, uuid: &str) -> Result<BTreeMap<String, Variable>, String> {
    let raw = client.get_json(&format!("/applications/{uuid}/envs")).await?;
    let list = raw.as_array().ok_or("Coolify sent an unexpected answer")?;
    let mut out: BTreeMap<String, Variable> = BTreeMap::new();
    for one in list {
        let mut item = pick(one, coolify::ENV_FLAGS);
        let Some(key) = item.remove("key").filter(|k| valid_env_key(k)) else { continue };
        if out.len() >= MAX_VARIABLES && !out.contains_key(&key) {
            continue;
        }
        let on = |name: &str| item.get(name).is_some_and(|v| v == "true");
        let entry = out.entry(key).or_default();
        if on("preview") {
            entry.preview = true;
        } else {
            entry.build = on("build");
            entry.runtime = on("runtime");
        }
    }
    Ok(out)
}

fn note(out: &mut String, what: &str, why: &str) {
    let _ = write!(out, "<p class=\"note\">{what} alınamadı: {}.</p>", esc(why));
}

fn field<'a>(item: &'a Item, key: &str) -> &'a str {
    item.get(key).map_or("-", String::as_str)
}

fn status_of(item: &Item) -> (&'static str, String) {
    match field(item, "status") {
        "finished" => ("ok", "Tamamlandı".into()),
        "failed" => ("bad", "Başarısız".into()),
        "cancelled-by-user" => ("mute", "İptal edildi".into()),
        "in_progress" => ("warn", "Derleniyor".into()),
        "queued" => ("warn", "Sırada".into()),
        other => ("warn", other.to_owned()),
    }
}

pub fn running(item: &Item) -> bool {
    matches!(field(item, "status"), "queued" | "in_progress")
}

fn commit_of(item: &Item) -> String {
    let full = field(item, "commit");
    let short: String = full.chars().take(7).collect();
    format!("<span class=\"mono\" title=\"{}\">{}</span>", esc(full), esc(&short))
}

/// What started it, from the fields Coolify's own history filter uses, in its order.
fn trigger(item: &Item) -> String {
    let on = |key: &str| item.get(key).is_some_and(|v| v == "true");
    let pr = item.get("pull_request_id").filter(|n| n.as_str() != "0");
    let mut out = if let Some(n) = pr {
        format!("PR #{n}")
    } else if on("is_webhook") {
        "git push".to_owned()
    } else if on("rollback") {
        "geri dönüş".to_owned()
    } else if on("is_api") {
        "API".to_owned()
    } else if on("is_mcp") {
        "MCP".to_owned()
    } else if item.contains_key("is_webhook") && item.contains_key("is_api") {
        "elle".to_owned()
    } else {
        "-".to_owned()
    };
    if on("force_rebuild") {
        out.push_str(", önbelleksiz");
    }
    if on("restart_only") {
        out.push_str(", yalnız yeniden başlatma");
    }
    out
}

/// `2026-12-22T18:00:00.000000Z` as `2026-12-22 18:00:00`; anything else escaped as it came.
pub fn when(text: &str) -> String {
    match text.get(..19) {
        Some(short) if text.ends_with('Z') && parse_utc(text).is_some() => {
            esc(&short.replace('T', " "))
        }
        _ => esc(text),
    }
}

fn duration(item: &Item) -> String {
    match item.get("finished_at").and_then(|t| parse_utc(t)) {
        Some(end) => age(field(item, "created_at"), end),
        None => "-".to_owned(),
    }
}

pub fn deployments_tab(found: &Result<History, String>, skip: u64, now: i64) -> String {
    let mut out = String::new();
    let history = match found {
        Ok(history) => history,
        Err(why) => {
            note(&mut out, "Yayın geçmişi", why);
            return out;
        }
    };
    if history.deployments.is_empty() {
        return empty("Burada yayın yok.");
    }
    out.push_str("<ul class=\"deploys\">");
    for d in &history.deployments {
        let message: String = field(d, "message").chars().take(MESSAGE_CHARS).collect();
        let (class, word) = status_of(d);
        // Both are set from the copy only (`copy.rs`).
        let gone = if d.contains_key("gone") { " \u{b7} Coolify'dan silinmiş" } else { "" };
        let log = d.get("log").map_or(String::new(), |href| {
            format!(" \u{b7} <a href=\"{}\">Derleme kaydı</a>", esc(href))
        });
        let _ = write!(
            out,
            "<li class=\"{class}\"><div>{}<span class=\"grow\">{}</span>{}</div>\
             <small title=\"{} UTC\">{} önce \u{b7} {} \u{b7} {}{gone}{log}</small></li>",
            dot(class, &word),
            esc(&message),
            commit_of(d),
            when(field(d, "created_at")),
            esc(&age(field(d, "created_at"), now)),
            esc(&duration(d)),
            esc(&trigger(d)),
        );
    }
    out.push_str("</ul>");
    let mut links = Vec::new();
    if skip > 0 {
        let back = skip.saturating_sub(PAGE);
        links.push(format!(
            "<a class=\"btn\" href=\"?tab=deployments&amp;skip={back}\">Daha yeni</a>"
        ));
    }
    if skip + PAGE < history.count {
        links.push(format!(
            "<a class=\"btn\" href=\"?tab=deployments&amp;skip={}\">Daha eski</a>",
            skip + PAGE
        ));
    }
    let _ = write!(
        out,
        "<p class=\"pager\"><small>Toplam {} yayın</small>{}</p>",
        history.count,
        links.join("")
    );
    out
}

/// Repository, branch, layout and what was deployed last. Nothing asks the Git host, so nothing
/// here says whether the branch has moved on.
pub fn git_section(
    app: &Item,
    auto: &Result<Option<bool>, String>,
    history: &Result<History, String>,
) -> String {
    let repository = field(app, "git_repository");
    let repository = if repository.starts_with("https://") && !repository.contains('@') {
        super::customers::domain_link(repository)
    } else {
        format!("<span class=\"mono\">{}</span>", esc(repository))
    };
    let mut rows = vec![
        ("Depo", repository),
        ("Dal", format!("<span class=\"mono\">{}</span>", esc(field(app, "git_branch")))),
        ("Klasör", format!("<span class=\"mono\">{}</span>", esc(field(app, "base_directory")))),
        ("Derleme yöntemi", esc(field(app, "build_pack"))),
    ];
    if let Ok(Some(on)) = auto {
        rows.push(("Otomatik yayın", (if *on { "Açık" } else { "Kapalı" }).to_owned()));
    }
    if let Ok(history) = history {
        // Previews are not what is live.
        let mut own = history
            .deployments
            .iter()
            .filter(|d| d.get("pull_request_id").is_none_or(|n| n == "0"));
        let last = own.clone().next();
        let live = own.find(|d| d.get("status").is_some_and(|s| s == "finished"));
        rows.push((
            "Yayındaki sürüm",
            match live {
                Some(d) => format!("{} {}", commit_of(d), esc(field(d, "message"))),
                None => format!("Son {PAGE} yayın içinde tamamlanan yok"),
            },
        ));
        if let Some(d) = last.filter(|d| live.is_none_or(|l| !std::ptr::eq(*d, l))) {
            let (class, word) = status_of(d);
            rows.push(("Son deneme", format!("{} {}", dot(class, &word), commit_of(d))));
        }
    }
    let mut out = facts(&rows);
    if let Err(why) = auto {
        note(&mut out, "Otomatik yayın ayarı", why);
    }
    if let Err(why) = history {
        note(&mut out, "Yayın geçmişi", why);
    }
    card("Kaynak kod", "", &out)
}

/// The names with their flags; `buttons` draws what this viewer may do with one of them.
pub fn environment_tab(
    found: &Result<BTreeMap<String, Variable>, String>,
    head: &str,
    buttons: impl Fn(usize, &str, bool) -> String,
) -> String {
    let mut out = String::new();
    let variables = match found {
        Ok(variables) => variables,
        Err(why) => {
            note(&mut out, "Ortam değişkenleri", why);
            // Writing goes through the platform, so it works while the list does not.
            return card("Ortam değişkenleri", "", &format!("{head}{out}"));
        }
    };
    if variables.is_empty() {
        out.push_str(&empty("Bu uygulamada ortam değişkeni yok."));
    } else {
        out.push_str("<ul class=\"rows\">");
        for (index, (name, v)) in variables.iter().enumerate() {
            let mut tags = String::new();
            for (on, word) in
                [(v.build, "derleme"), (v.runtime, "çalışma"), (v.preview, "önizleme")]
            {
                if on {
                    let _ = write!(tags, "<span class=\"tag\">{word}</span>");
                }
            }
            let _ = write!(
                out,
                "<li><span class=\"mono grow\">{}</span>{tags}{}</li>",
                esc(name),
                buttons(index, name, v.build)
            );
        }
        out.push_str("</ul>");
    }
    card(
        "Ortam değişkenleri",
        "Değerler güvenlik için hiçbir zaman gösterilmez.",
        &format!("{head}{out}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(status: &str, commit: &str, created: &str, extra: Value) -> Item {
        let mut raw = json!({"status": status, "commit": commit, "created_at": created,
            "is_webhook": false, "is_api": false, "logs": "LOG-SECRET", "pull_request_id": 0});
        for (key, value) in extra.as_object().unwrap() {
            raw[key] = value.clone();
        }
        deployment(&raw)
    }

    fn history_of(count: u64) -> History {
        History {
            count,
            deployments: vec![
                entry(
                    "failed",
                    "bbbbbbbbbbbb",
                    "2026-12-21T11:00:00.000000Z",
                    json!({"is_api": true}),
                ),
                entry(
                    "finished",
                    "aaaaaaaaaaaa",
                    "2026-12-21T10:00:00.000000Z",
                    json!({"is_webhook": true, "finished_at": "2026-12-21T10:01:30.000000Z",
                        "commit_message": "fix <b>x</b>\nBODY-LINE"}),
                ),
            ],
        }
    }

    #[test]
    fn history_is_listed_in_order_paged_escaped_and_without_logs() {
        let html = deployments_tab(&Ok(history_of(45)), 20, 0);
        assert!(html.find("bbbbbbb").unwrap() < html.find("aaaaaaa").unwrap());
        assert!(html.contains("skip=40\">Daha eski") && html.contains("skip=0\">Daha yeni"));
        assert!(html.contains("git push") && html.contains("API") && html.contains("90 sn"));
        assert!(html.contains("fix &lt;b&gt;x") && !html.contains("<b>"));
        assert!(!html.contains("LOG-SECRET") && !html.contains("BODY-LINE"));
        assert!(html.contains("title=\"2026-12-21 10:00:00 UTC\"") && !html.contains("000000Z"));
        assert_eq!(when("<soon>"), "&lt;soon&gt;");
        assert!(!deployments_tab(&Ok(history_of(2)), 0, 0).contains("Daha eski"));
        assert!(deployments_tab(&Err("<x>".into()), 0, 0).contains("alınamadı: &lt;x&gt;"));
    }

    #[test]
    fn git_shows_the_live_commit_and_a_newer_failed_attempt() {
        let app = pick(
            &json!({"git_repository": "https://bot:PW-SECRET@github.com/a/b.git", "git_branch": "main"}),
            coolify::APPLICATION,
        );
        let html = git_section(&app, &Ok(Some(true)), &Ok(history_of(2)));
        assert!(
            html.contains("href=\"https://github.com/a/b.git\"") && !html.contains("PW-SECRET")
        );
        assert!(html.contains("<dt>Otomatik yayın</dt><dd>Açık</dd>"));
        assert!(
            html.contains(
                "<dt>Yayındaki sürüm</dt><dd><span class=\"mono\" title=\"aaaaaaaaaaaa\">"
            )
        );
        assert!(html.contains("Son deneme") && html.contains("Başarısız"));
        let down = git_section(&app, &Err("timeout".into()), &Err("timeout".into()));
        assert!(down.contains("alınamadı: timeout") && !down.contains("Yayındaki sürüm"));
    }
}
