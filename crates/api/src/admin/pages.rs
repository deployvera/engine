// SPDX-License-Identifier: FSL-1.1-ALv2
//! The HTML of the admin UI, built with `format!`. Every piece of text that did not come from a
//! literal in this file goes through [`esc`] on its way into the page; there is no other way text
//! gets in. Environment values are never passed to this module at all (only names and scopes).

use contract::model::{EnvScope, Release, Source, Workload};
use serde_json::Value;

/// Of a release log, the page shows at most this much from the end.
pub const LOG_TAIL_BYTES: usize = 200 * 1024;

/// Rows of release history on a workload page.
pub const RELEASE_ROWS: i64 = 50;

const STYLE: &str = include_str!("style.css");

/// A board with its zoom controls. The controls are `hidden` markup that `canvas.js` reveals, so
/// without the script there is nothing to click and the board simply scrolls.
pub fn zoomable(board: &str) -> String {
    format!(
        "<div class=\"zoomwrap\"><div class=\"zoomctl\" hidden>\
         <button type=\"button\" data-z=\"out\" aria-label=\"Zoom out\">\u{2212}</button>\
         <button type=\"button\" data-z=\"reset\" class=\"zv\" aria-label=\"Reset zoom to 100%\">100%</button>\
         <button type=\"button\" data-z=\"in\" aria-label=\"Zoom in\">+</button>\
         <button type=\"button\" data-z=\"fit\" aria-label=\"Fit the whole board\">fit</button></div>{board}</div>"
    )
}

/// HTML-escapes text for element content and quoted attribute values.
pub fn esc(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(c),
        }
    }
    out
}

/// The signed-in person a page is built for: the token's name, and the session's CSRF token that
/// every form on the page must carry as the hidden field `csrf`.
pub struct Viewer<'a> {
    pub name: &'a str,
    pub csrf: &'a str,
    /// Sidebar entry to highlight: `canvas`, `status`, `workloads` or `host`.
    pub active: &'a str,
}

/// The hidden field every form of a signed-in page carries. The token is hex, escaped anyway.
pub fn csrf_field(csrf: &str) -> String {
    format!("<input type=\"hidden\" name=\"csrf\" value=\"{}\">", esc(csrf))
}

/// A whole page. `body` is HTML already built with [`esc`]; `viewer` is set on signed-in pages
/// (sidebar and top bar), the sign-in page is a bare card.
pub fn layout(title: &str, viewer: Option<Viewer>, body: &str) -> String {
    let title = esc(title);
    let head = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>{title} - engine</title><link rel=\"icon\" type=\"image/svg+xml\" href=\"/favicon.svg\"><style>{STYLE}</style></head>"
    );
    let Some(viewer) = viewer else {
        return format!(
            "{head}<body><main class=\"login\"><h1>{title}</h1>{body}</main></body></html>"
        );
    };
    let link = |key: &str, href: &str, label: &str| {
        let on = if viewer.active == key { " class=\"on\"" } else { "" };
        format!("<a href=\"{href}\"{on}>{label}</a>")
    };
    format!(
        "{head}<body><div class=\"shell\"><aside class=\"side\"><div class=\"brand\"><span class=\"logo\"></span>engine</div>\
         <nav>{}{}{}{}{}{}{}{}{}{}</nav></aside><div class=\"col\"><header class=\"top\">\
         <form method=\"get\" action=\"/search\" class=\"find gsearch\"><input name=\"q\" type=\"search\" maxlength=\"80\" placeholder=\"search customer, domain, app\" aria-label=\"Search\"></form><span class=\"who\">{}</span><form method=\"post\" action=\"/logout\">{}\
         <button>Sign out</button></form></header><main><h1>{title}</h1>{body}</main></div></div></body></html>",
        link("status", "/status", "Status"),
        link("canvas", "/", "Canvas"),
        link("workloads", "/workloads", "Workloads"),
        link("customers", "/customers", "Customers"),
        link("host", "/host", "Host"),
        link("server", "/server", "Sunucu"),
        link("access", "/access", "Erişim"),
        link("coolify", "/coolify", "Coolify"),
        link("verify", "/verify", "Doğrulama"),
        link("import", "/import", "İçe aktar"),
        esc(viewer.name),
        csrf_field(viewer.csrf)
    )
}

/// A status pill; `class` is one of `ok`, `warn`, `bad`, `mute`, `label` is escaped here.
pub fn pill(class: &str, label: &str) -> String {
    format!("<span class=\"pill {class}\">{}</span>", esc(label))
}

/// Pill colour of a workload's derived [`state`].
pub fn state_pill(workload: &Workload) -> &'static str {
    match state(workload).as_str() {
        "live" => "ok",
        "stopped" => "mute",
        _ => "warn",
    }
}

/// A release status as a pill: live is green, failures red, superseded grey, anything in flight amber.
pub fn release_pill(status: &str) -> String {
    let class = match status {
        "live" | "succeeded" | "ready" => "ok",
        "superseded" | "cancelled" => "mute",
        s if s.contains("fail") || s.contains("error") => "bad",
        _ => "warn",
    };
    pill(class, status)
}

pub fn login_form(refused: bool) -> String {
    let note = if refused { "<p class=\"bad\">The token was not accepted.</p>" } else { "" };
    format!(
        "{note}<form method=\"post\" action=\"/login\"><p>API token (read scope or more)</p>\
         <p><input type=\"password\" name=\"token\" autocomplete=\"off\" required autofocus></p>\
         <p><button>Sign in</button></p></form>"
    )
}

/// What `/v1/status` says, as a table.
pub fn status(report: &Value) -> String {
    let number = |value: &Value| match value {
        Value::Number(n) => n.to_string(),
        _ => "?".to_owned(),
    };
    let healthy = report["healthy"] == Value::Bool(true);
    let mut out = if healthy {
        "<p><span class=\"pill ok\">Healthy</span></p>".to_owned()
    } else {
        "<p><span class=\"pill bad\">Not healthy</span></p>".to_owned()
    };
    out.push_str("<table><tr><th>Component</th><th>State</th><th>Detail</th></tr>");
    for name in ["database", "schema", "docker", "controller", "edge"] {
        let check = &report["checks"][name];
        let state = if check["ok"] == Value::Bool(true) {
            "<span class=\"pill ok\">ok</span>"
        } else {
            "<span class=\"pill bad\">DOWN</span>"
        };
        let detail = match (check["error"].as_str(), check["age_seconds"].as_f64()) {
            (Some(error), _) => error.to_owned(),
            (None, Some(age)) => format!("last report {age:.0} s ago"),
            _ => String::new(),
        };
        out.push_str(&format!("<tr><td>{name}</td><td>{state}</td><td>{}</td></tr>", esc(&detail)));
    }
    out.push_str("</table>");
    let summary = &report["summary"];
    if !summary.is_null() {
        let releases = &summary["releases"];
        out.push_str(&format!(
            "<h2>Summary</h2><table>\
             <tr><td>Workloads</td><td>{}</td></tr>\
             <tr><td>Releases queued</td><td>{}</td></tr>\
             <tr><td>Releases building or deploying</td><td>{}</td></tr>\
             <tr><td>Oldest queued (seconds)</td><td>{}</td></tr>\
             <tr><td>Failed in the last day</td><td>{}</td></tr></table>",
            number(&summary["workloads"]),
            number(&releases["queued"]),
            number(&releases["running"]),
            number(&releases["oldest_queued_seconds"]),
            number(&releases["failed_last_day"]),
        ));
    }
    out
}

/// What the desired and observed state together say about a workload.
pub fn state(workload: &Workload) -> String {
    if workload.replicas == 0 {
        "stopped".to_owned()
    } else if workload.current_release.is_none() {
        "no live release".to_owned()
    } else if workload.observed_generation < workload.generation {
        format!("converging ({} of {})", workload.observed_generation, workload.generation)
    } else {
        "live".to_owned()
    }
}

fn release_link(workload: &str, release: i64) -> String {
    format!("<a href=\"/workloads/{0}/releases/{1}\">{1}</a>", esc(workload), release)
}

/// A URL or image reference without credentials (`user:password@` in front of the host).
pub fn without_userinfo(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else { return url.to_owned() };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    let host = authority.rsplit_once('@').map_or(authority, |(_, host)| host);
    format!("{scheme}://{host}{tail}")
}

pub fn source_line(source: Option<&Source>) -> String {
    match source {
        None => "none".to_owned(),
        Some(Source::Git { url, git_ref, .. }) => {
            format!("git {} at {}", without_userinfo(url), git_ref.as_deref().unwrap_or("default"))
        }
        Some(Source::Image { image }) => format!("image {}", without_userinfo(image)),
    }
}

/// One workload: spec summary, hosts, variable names with their scope, release history.
pub fn workload(workload: &Workload, env: &[(String, EnvScope)], releases: &[Release]) -> String {
    let spec = &workload.spec;
    let optional = |value: Option<String>| value.unwrap_or_else(|| "-".to_owned());
    let rows = [
        ("Source", source_line(workload.source.as_ref())),
        ("Image", optional(Some(workload.image.clone()).filter(|image| !image.is_empty()))),
        ("Port", optional(workload.port.map(|port| port.to_string()))),
        ("Replicas", workload.replicas.to_string()),
        ("Node", optional(workload.node_id.clone())),
        (
            "Generation",
            format!("{} (observed {})", workload.generation, workload.observed_generation),
        ),
        ("Strategy", optional(spec.strategy.clone())),
        (
            "Static site",
            optional(
                spec.publish_directory
                    .as_ref()
                    .map(|dir| if spec.spa { format!("{dir} (SPA)") } else { dir.clone() }),
            ),
        ),
        (
            "Health check",
            format!(
                "{} (up to {} s, every {} ms)",
                spec.health.path, spec.health.timeout_seconds, spec.health.interval_ms
            ),
        ),
        ("Memory limit (MB)", optional(spec.limits.memory_mb.map(|mb| mb.to_string()))),
        ("CPU limit", optional(spec.limits.cpus.map(|cpus| cpus.to_string()))),
        ("Drain (s)", spec.drain_seconds.to_string()),
        ("Read-only root", spec.read_only.to_string()),
        ("Client IP", format!("{:?}", spec.client_ip_mode).to_lowercase()),
        ("User", optional(spec.user.clone())),
        (
            "Post-deploy command",
            optional(
                spec.post_deploy
                    .as_ref()
                    .map(|step| format!("{} (up to {} s)", step.command, step.timeout_seconds)),
            ),
        ),
        ("Hosts", optional(Some(workload.hosts.join(", ")).filter(|hosts| !hosts.is_empty()))),
    ];
    let mut out = format!(
        "<table><tr><th>State</th><td>{}</td></tr>",
        pill(state_pill(workload), &state(workload))
    );
    for (label, value) in rows {
        out.push_str(&format!("<tr><th>{label}</th><td>{}</td></tr>", esc(&value)));
    }
    out.push_str("</table><h2>Environment variables</h2>");
    out.push_str("<p>Names and scopes only; values are never shown.</p>");
    if env.is_empty() {
        out.push_str("<p>None.</p>");
    } else {
        out.push_str("<table><tr><th>Name</th><th>Scope</th></tr>");
        for (key, scope) in env {
            out.push_str(&format!("<tr><td>{}</td><td>{}</td></tr>", esc(key), scope.as_str()));
        }
        out.push_str("</table>");
    }
    out.push_str("<h2>Releases</h2>");
    if releases.is_empty() {
        out.push_str("<p>None.</p>");
    } else {
        out.push_str(
            "<table><tr><th>Release</th><th>Status</th><th>Source</th><th>Image</th>\
             <th>Created</th><th>Finished</th><th>Duration</th><th>Error</th></tr>",
        );
        for release in releases {
            out.push_str(&format!(
                "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
                release_link(&workload.id, release.id),
                release_pill(&release.status),
                esc(release.source_ref.as_deref().unwrap_or("-")),
                esc(release.image.as_deref().unwrap_or("-")),
                esc(&release.created_at),
                esc(release.finished_at.as_deref().unwrap_or("-")),
                esc(&release
                    .finished_at
                    .as_deref()
                    .and_then(super::verify::parse_utc)
                    .map_or_else(|| "-".to_owned(), |end| super::inventory::age(&release.created_at, end))),
                esc(release.error.as_deref().unwrap_or("")),
            ));
        }
        out.push_str("</table>");
    }
    out
}

/// The end of a log, cut at a character boundary, and whether anything was cut.
pub fn log_tail(log: &str) -> (&str, bool) {
    if log.len() <= LOG_TAIL_BYTES {
        return (log, false);
    }
    let mut start = log.len() - LOG_TAIL_BYTES;
    while !log.is_char_boundary(start) {
        start += 1;
    }
    (&log[start..], true)
}

/// Shadow builds shown on the Workloads page.
pub const SHADOW_ROWS: i64 = 20;
/// Characters of the log's end shown for a failed shadow build.
pub const SHADOW_LOG_CHARS: i32 = 1500;

fn number_cell(value: Option<f64>, scale: f64, digits: usize) -> String {
    value.map_or_else(|| "-".to_owned(), |v| format!("{:.digits$}", v / scale))
}

/// The newest shadow builds: the engine's result next to what Coolify did with the same commit
/// (`external`, sent by the platform). Read-only; a failed or skipped one carries its error class
/// and the end of its log.
pub fn shadow_section(rows: &[Release]) -> String {
    let mut out = String::from("<h2>Shadow builds</h2>");
    if rows.is_empty() {
        out.push_str("<p>None yet.</p>");
        return out;
    }
    out.push_str(
        "<table><tr><th>When</th><th>Workload</th><th>Engine</th><th>Seconds</th>\
         <th>Image MB</th><th>Strategy</th><th>Class</th><th>Coolify</th><th>Coolify s</th>\
         <th>Same</th></tr>",
    );
    for row in rows {
        let stats = row.build_stats.as_ref();
        let text = |key: &str| stats.and_then(|v| v[key].as_str()).unwrap_or("-");
        let seconds = stats.and_then(|v| v["seconds"].as_f64());
        let bytes = stats.and_then(|v| v["image_bytes"].as_f64());
        let outside = row.external.as_ref();
        let outside_status = outside.and_then(|v| v["status"].as_str());
        let outside_seconds = outside.and_then(|v| v["seconds"].as_f64());
        let engine_ok = match row.status.as_str() {
            "shadowed" => Some(true),
            "failed" => Some(false),
            _ => None,
        };
        let same = match (engine_ok, outside_status) {
            (Some(engine), Some(status @ ("finished" | "failed"))) => {
                if engine == (status == "finished") { "yes" } else { "NO" }
            }
            _ => "-",
        };
        let class = if row.status == "skipped_busy" { text("reason") } else { text("error_class") };
        out.push_str(&format!(
            "<tr><td>{when}</td><td><a href=\"/workloads/{w}/releases/{id}\">{w}</a></td>\
             <td>{pill}</td><td>{secs}</td><td>{mb}</td><td>{strategy}</td><td>{class}</td>\
             <td>{outside}</td><td>{outside_secs}</td><td>{same}</td></tr>",
            when = esc(&row.created_at),
            w = esc(&row.workload_id),
            id = row.id,
            pill = release_pill(&row.status),
            secs = number_cell(seconds, 1.0, 1),
            mb = number_cell(bytes, 1_048_576.0, 0),
            strategy = esc(text("strategy")),
            class = esc(class),
            outside = esc(outside_status.unwrap_or("-")),
            outside_secs = number_cell(outside_seconds, 1.0, 1),
        ));
        if row.status == "failed" {
            let tail = row.log.as_deref().unwrap_or("");
            out.push_str(&format!(
                "<tr><td colspan=\"10\"><details><summary>{error}</summary><pre>{tail}</pre></details></td></tr>",
                error = esc(row.error.as_deref().unwrap_or("failed")),
                tail = esc(tail),
            ));
        }
    }
    out.push_str("</table>");
    out
}

pub fn release(release: &Release) -> String {
    let (log, cut) = log_tail(release.log.as_deref().unwrap_or(""));
    let note = if cut { "<p>Only the last 200 KB of the log are shown.</p>" } else { "" };
    let error = release.error.as_deref().map_or_else(String::new, |error| {
        format!("<tr><th>Error</th><td>{}</td></tr>", esc(error))
    });
    format!(
        "<p><a href=\"/workloads/{id}\">&larr; {id}</a></p><table>\
         <tr><th>Status</th><td>{status}</td></tr>\
         <tr><th>Source</th><td>{source}</td></tr>\
         <tr><th>Image</th><td>{image}</td></tr>\
         <tr><th>Created</th><td>{created}</td></tr>\
         <tr><th>Finished</th><td>{finished}</td></tr>{error}</table>\
         <h2>Log</h2>{note}<pre>{log}</pre>",
        id = esc(&release.workload_id),
        status = release_pill(&release.status),
        source = esc(release.source_ref.as_deref().unwrap_or("-")),
        image = esc(release.image.as_deref().unwrap_or("-")),
        created = esc(&release.created_at),
        finished = esc(release.finished_at.as_deref().unwrap_or("-")),
        log = esc(log),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use contract::model::Spec;

    fn workload_with(replicas: i32, current: Option<i64>, observed: i64) -> Workload {
        Workload {
            id: "app".into(),
            uid: String::new(),
            image: String::new(),
            replicas,
            node_id: None,
            port: None,
            hosts: vec![],
            spec: Spec::default(),
            source: None,
            generation: 3,
            observed_generation: observed,
            current_release: current,
        }
    }

    fn shadow(status: &str, stats: Value, external: Option<Value>) -> Release {
        Release {
            id: 7,
            workload_id: "app".into(),
            status: status.into(),
            source_ref: None,
            image: None,
            error: Some("git clone failed: <b>x</b>".into()),
            created_at: "2026-12-21T10:00:00Z".into(),
            finished_at: None,
            kind: "shadow".into(),
            external,
            build_stats: Some(stats),
            log: Some("last line <script>".into()),
            ..Release::default()
        }
    }

    #[test]
    fn the_shadow_section_compares_both_builders_and_escapes_everything() {
        assert!(shadow_section(&[]).contains("None yet"));
        let rows = [
            shadow(
                "shadowed",
                serde_json::json!({"seconds": 61.25, "image_bytes": 104857600, "strategy": "railpack"}),
                Some(serde_json::json!({"status": "finished", "seconds": 90})),
            ),
            shadow(
                "failed",
                serde_json::json!({"seconds": 3.0, "error_class": "clone"}),
                Some(serde_json::json!({"status": "finished", "seconds": 80})),
            ),
            shadow("skipped_busy", serde_json::json!({"reason": "host_load"}), None),
        ];
        let html = shadow_section(&rows);
        assert!(
            html.contains("61.2") && html.contains("<td>100</td>") && html.contains("railpack")
        );
        assert!(html.contains("<td>yes</td>") && html.contains("<td>NO</td>"));
        assert!(html.contains("<td>clone</td>") && html.contains("<td>host_load</td>"));
        assert!(!html.contains("<b>x</b>") && !html.contains("<script>"));
        assert!(html.contains("&lt;script&gt;"));
    }

    #[test]
    fn esc_covers_every_character_that_can_break_out() {
        assert_eq!(
            esc("<script>alert(\"x\" & 'y')</script>"),
            "&lt;script&gt;alert(&quot;x&quot; &amp; &#39;y&#39;)&lt;/script&gt;"
        );
        assert_eq!(esc("plain text"), "plain text");
    }

    #[test]
    fn layout_escapes_the_title_and_the_signed_in_name() {
        let page = layout("<b>", Some(Viewer { name: "<i>", csrf: "c", active: "canvas" }), "");
        assert!(!page.contains("<b>") && !page.contains("<i>"));
        assert!(page.contains("&lt;b&gt;") && page.contains("&lt;i&gt;"));
    }

    #[test]
    fn the_sign_out_form_carries_the_csrf_token() {
        let page = layout("t", Some(Viewer { name: "n", csrf: "abc\"123", active: "status" }), "");
        assert!(page.contains("<input type=\"hidden\" name=\"csrf\" value=\"abc&quot;123\">"));
        assert!(!layout("t", None, "").contains("csrf"));
    }

    #[test]
    fn state_reads_desired_against_observed() {
        assert_eq!(state(&workload_with(0, Some(1), 3)), "stopped");
        assert_eq!(state(&workload_with(1, None, 3)), "no live release");
        assert_eq!(state(&workload_with(1, Some(1), 2)), "converging (2 of 3)");
        assert_eq!(state(&workload_with(1, Some(1), 3)), "live");
    }

    #[test]
    fn credentials_in_a_repository_url_are_dropped() {
        assert_eq!(
            without_userinfo("https://user:pw@example.com/a/b@c.git"),
            "https://example.com/a/b@c.git"
        );
        assert_eq!(
            without_userinfo("ssh://git@example.com:22/a.git"),
            "ssh://example.com:22/a.git"
        );
        assert_eq!(without_userinfo("https://example.com/a.git"), "https://example.com/a.git");
        assert_eq!(without_userinfo("busybox:1"), "busybox:1");
    }

    #[test]
    fn a_long_log_is_cut_at_a_character_boundary() {
        let short = "short";
        assert_eq!(log_tail(short), (short, false));
        let long = "é".repeat(LOG_TAIL_BYTES);
        let (tail, cut) = log_tail(&long);
        assert!(cut && tail.len() <= LOG_TAIL_BYTES && tail.len() > LOG_TAIL_BYTES - 2);
        assert!(tail.chars().all(|c| c == 'é'));
    }
}
