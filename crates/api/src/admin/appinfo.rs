// SPDX-License-Identifier: FSL-1.1-ALv2
//! What an application's resource page asks Coolify on demand (read-only `GET`s through the one
//! client, nothing cached): deployment history, the auto-deploy setting and the environment
//! variable **names** with their flags. Only allow-listed fields are copied: a deployment's `logs`
//! and a variable's `value` are never picked, so they cannot be drawn or logged.

use super::coolify::{self, Coolify, Item, pick};
use super::inventory::age;
use super::pages::{esc, pill};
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

#[derive(Default)]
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

fn deployment(raw: &Value) -> Item {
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
    let _ = write!(out, "<p class=\"note\">{what} unavailable: {}.</p>", esc(why));
}

fn field<'a>(item: &'a Item, key: &str) -> &'a str {
    item.get(key).map_or("-", String::as_str)
}

fn status_of(item: &Item) -> String {
    let status = field(item, "status");
    let class = match status {
        "finished" => "ok",
        "failed" | "cancelled-by-user" => "bad",
        _ => "warn",
    };
    pill(class, status)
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
        "webhook".to_owned()
    } else if on("rollback") {
        "rollback".to_owned()
    } else if on("is_api") {
        "API".to_owned()
    } else if on("is_mcp") {
        "MCP".to_owned()
    } else if item.contains_key("is_webhook") && item.contains_key("is_api") {
        "manual".to_owned()
    } else {
        "-".to_owned()
    };
    if on("force_rebuild") {
        out.push_str(", forced");
    }
    if on("restart_only") {
        out.push_str(", restart only");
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

pub fn deployments_tab(found: &Result<History, String>, skip: u64) -> String {
    let mut out = String::new();
    let history = match found {
        Ok(history) => history,
        Err(why) => {
            note(&mut out, "Deployment history", why);
            return out;
        }
    };
    if history.deployments.is_empty() {
        out.push_str("<p>No deployments here.</p>");
    } else {
        out.push_str(
            "<table><tr><th>Status</th><th>Commit</th><th>Message</th><th>Started by</th>\
             <th>Started (UTC)</th><th>Duration</th><th>Finished (UTC)</th></tr>",
        );
        for d in &history.deployments {
            let message: String = field(d, "message").chars().take(MESSAGE_CHARS).collect();
            let _ = write!(
                out,
                "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                status_of(d),
                commit_of(d),
                esc(&message),
                esc(&trigger(d)),
                when(field(d, "created_at")),
                esc(&duration(d)),
                when(field(d, "finished_at")),
            );
        }
        out.push_str("</table>");
    }
    let mut links = Vec::new();
    if skip > 0 {
        let back = skip.saturating_sub(PAGE);
        links.push(format!("<a href=\"?tab=deployments&amp;skip={back}\">newer</a>"));
    }
    if skip + PAGE < history.count {
        links.push(format!("<a href=\"?tab=deployments&amp;skip={}\">older</a>", skip + PAGE));
    }
    let _ = write!(out, "<p>{} in total. {}</p>", history.count, links.join(" \u{b7} "));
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
        esc(repository)
    };
    let mut out = format!("<h2>Git</h2><table><tr><th>Repository</th><td>{repository}</td></tr>");
    let mut row = |label: &str, html: String| {
        let _ = write!(out, "<tr><th>{label}</th><td>{html}</td></tr>");
    };
    row("Branch", esc(field(app, "git_branch")));
    row("Base directory", esc(field(app, "base_directory")));
    row("Build pack", esc(field(app, "build_pack")));
    if let Ok(Some(on)) = auto {
        row("Auto-deploy", (if *on { "on" } else { "off" }).to_owned());
    }
    if let Ok(history) = history {
        // Previews are not what is live.
        let mut own = history
            .deployments
            .iter()
            .filter(|d| d.get("pull_request_id").is_none_or(|n| n == "0"));
        let last = own.clone().next();
        let live = own.find(|d| d.get("status").is_some_and(|s| s == "finished"));
        match live {
            Some(d) => row("Live commit", format!("{} {}", commit_of(d), esc(field(d, "message")))),
            None => row("Live commit", format!("no finished deployment in the last {PAGE}")),
        }
        if let Some(d) = last.filter(|d| live.is_none_or(|l| !std::ptr::eq(*d, l))) {
            row("Last attempt", format!("{} {}", status_of(d), commit_of(d)));
        }
    }
    out.push_str("</table>");
    if let Err(why) = auto {
        note(&mut out, "Auto-deploy setting", why);
    }
    if let Err(why) = history {
        note(&mut out, "Deployment history", why);
    }
    out
}

pub fn environment_tab(found: &Result<BTreeMap<String, Variable>, String>) -> String {
    let mut out = String::from("<p>Values are never shown here.</p>");
    let variables = match found {
        Ok(variables) => variables,
        Err(why) => {
            note(&mut out, "Environment variables", why);
            return out;
        }
    };
    let _ = write!(out, "<p>{} variables.</p>", variables.len());
    if variables.is_empty() {
        return out;
    }
    out.push_str("<table><tr><th>Name</th><th>Build</th><th>Runtime</th><th>Preview</th></tr>");
    let yes = |on: bool| if on { "yes" } else { "-" };
    for (name, v) in variables {
        let _ = write!(
            out,
            "<tr><td class=\"mono\">{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            esc(name),
            yes(v.build),
            yes(v.runtime),
            yes(v.preview)
        );
    }
    out.push_str("</table>");
    out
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
        let html = deployments_tab(&Ok(history_of(45)), 20);
        assert!(html.find("bbbbbbb").unwrap() < html.find("aaaaaaa").unwrap());
        assert!(html.contains("skip=40\">older") && html.contains("skip=0\">newer"));
        assert!(html.contains("webhook") && html.contains("API") && html.contains("90 s"));
        assert!(html.contains("fix &lt;b&gt;x") && !html.contains("<b>"));
        assert!(!html.contains("LOG-SECRET") && !html.contains("BODY-LINE"));
        assert!(html.contains("<td>2026-12-21 10:00:00</td>") && !html.contains("000000Z"));
        assert_eq!(when("<soon>"), "&lt;soon&gt;");
        assert!(!deployments_tab(&Ok(history_of(2)), 0).contains("older"));
        assert!(deployments_tab(&Err("<x>".into()), 0).contains("unavailable: &lt;x&gt;"));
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
        assert!(html.contains("Auto-deploy</th><td>on"));
        assert!(html.contains("Live commit</th><td><span class=\"mono\" title=\"aaaaaaaaaaaa\">"));
        assert!(html.contains("Last attempt") && html.contains("failed"));
        let down = git_section(&app, &Err("timeout".into()), &Err("timeout".into()));
        assert!(down.contains("unavailable: timeout") && !down.contains("Live commit"));
    }
}
