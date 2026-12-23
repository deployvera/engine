// SPDX-License-Identifier: FSL-1.1-ALv2
//! The HTML of the admin UI, built with `format!`. Every piece of text that did not come from a
//! literal in this file goes through [`esc`] on its way into the page; there is no other way text
//! gets in. Environment values are never passed to this module at all (only names and scopes).

use super::ops_view::{release_look, short_commit};
use super::ui::{self, card, crumbs, dot, empty, facts};
use contract::model::{Release, Source, Workload};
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
         <button type=\"button\" data-z=\"out\" aria-label=\"Uzaklaştır\">\u{2212}</button>\
         <button type=\"button\" data-z=\"reset\" class=\"zv\" aria-label=\"Yakınlaştırmayı %100 yap\">100%</button>\
         <button type=\"button\" data-z=\"in\" aria-label=\"Yakınlaştır\">+</button>\
         <button type=\"button\" data-z=\"fit\" aria-label=\"Panonun tamamını sığdır\">sığdır</button></div>{board}</div>"
    )
}

/// The one script of every log box.
pub const LOG_SCRIPT: &str = "<script src=\"/static/logview.js\" defer></script>";

/// A log as plain text; `/static/logview.js` turns it into the log box (search, colours, full
/// screen). `attrs` tells the script how it goes on: `data-stream="<address>"` or `data-refresh`.
pub fn log_box(attrs: &str, text: &str) -> String {
    format!(
        "<div class=\"lb\" data-log {attrs}><div class=\"lb-box\" tabindex=\"0\" aria-label=\"Kayıt\"><pre>{}</pre></div></div>{LOG_SCRIPT}",
        esc(text)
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
        "<!doctype html><html lang=\"tr\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <title>{title} \u{b7} DeployVera motoru</title><link rel=\"icon\" type=\"image/svg+xml\" href=\"/favicon.svg\"><style>{STYLE}</style></head>"
    );
    let Some(viewer) = viewer else {
        return format!(
            "{head}<body><main class=\"login\"><h1>{title}</h1>{body}</main></body></html>"
        );
    };
    // A page with its own header brings its own heading; text cannot fake one, it is escaped.
    let heading = if body.contains("<h1>") { String::new() } else { format!("<h1>{title}</h1>") };
    format!(
        "{head}<body><div class=\"shell\"><aside class=\"side\"><a class=\"brand\" href=\"/suan\">\
         <span class=\"logo\"></span>DeployVera motoru</a>{}</aside><div class=\"col\"><header class=\"top\">\
         <form method=\"get\" action=\"/search\" class=\"gsearch\"><input name=\"q\" type=\"search\" maxlength=\"80\" placeholder=\"Müşteri, alan adı veya uygulama ara\" aria-label=\"Her yerde ara\"></form>\
         <button type=\"button\" id=\"pal-open\" title=\"Ctrl+K veya Cmd+K\" hidden>Ara</button><div id=\"now\" class=\"now\" hidden></div>\
         <span class=\"who\">{}</span><form method=\"post\" action=\"/logout\">{}\
         <button class=\"quiet\">{} Çıkış</button></form></header><main>{heading}{body}</main></div></div><script src=\"/static/now.js\" defer></script><script src=\"/static/kolay.js\" defer></script></body></html>",
        ui::nav(viewer.active),
        esc(viewer.name),
        csrf_field(viewer.csrf),
        ui::icon("out"),
    )
}

/// A status pill; `class` is one of `ok`, `warn`, `bad`, `mute`, `label` is escaped here.
pub fn pill(class: &str, label: &str) -> String {
    format!("<span class=\"pill {class}\">{}</span>", esc(label))
}

/// A release status as a dot and a Turkish word.
fn release_state(status: &str) -> String {
    let (class, word) = match status {
        "skipped_busy" => ("warn", "Atlandı".to_owned()),
        other => release_look(other),
    };
    dot(class, &word)
}

pub fn login_form(refused: bool) -> String {
    let note = if refused { "<p class=\"bad\">Bu anahtar kabul edilmedi.</p>" } else { "" };
    format!(
        "{note}<form method=\"post\" action=\"/login\"><p><label for=\"token\">API anahtarı</label></p>\
         <p><input type=\"password\" id=\"token\" name=\"token\" autocomplete=\"off\" required autofocus></p>\
         <p><button class=\"primary\">Giriş yap</button></p></form>"
    )
}

/// What `/v1/status` says.
pub fn status(report: &Value) -> String {
    let number = |value: &Value| match value {
        Value::Number(n) => n.to_string(),
        _ => "?".to_owned(),
    };
    let mut out = if report["healthy"] == Value::Bool(true) {
        dot("ok", "Sağlıklı")
    } else {
        dot("bad", "Sorun var")
    };
    let mut table = String::from("<table><tr><th>Bileşen</th><th>Durum</th><th>Ayrıntı</th></tr>");
    for (key, name) in [
        ("database", "Veritabanı"),
        ("schema", "Şema"),
        ("docker", "Docker"),
        ("controller", "Denetleyici"),
        ("edge", "Edge"),
    ] {
        let check = &report["checks"][key];
        let state = if check["ok"] == Value::Bool(true) {
            dot("ok", "Çalışıyor")
        } else {
            dot("bad", "Çalışmıyor")
        };
        let detail = match (check["error"].as_str(), check["age_seconds"].as_f64()) {
            (Some(error), _) => error.to_owned(),
            (None, Some(age)) => format!("son rapor {age:.0} sn önce"),
            _ => String::new(),
        };
        table.push_str(&format!(
            "<tr><td>{name}</td><td>{state}</td><td>{}</td></tr>",
            esc(&detail)
        ));
    }
    table.push_str("</table>");
    out = card("Bileşenler", "", &format!("<p>{out}</p>{table}"));
    let summary = &report["summary"];
    if !summary.is_null() {
        let releases = &summary["releases"];
        out.push_str(&card(
            "Özet",
            "",
            &facts(&[
                ("Uygulama", number(&summary["workloads"])),
                ("Sıradaki yayın", number(&releases["queued"])),
                ("Derlenen veya yayınlanan", number(&releases["running"])),
                ("En eski bekleme (sn)", number(&releases["oldest_queued_seconds"])),
                ("Son 24 saatte başarısız", number(&releases["failed_last_day"])),
            ]),
        ));
        let late = summary["backup_problems"].as_array().into_iter().flatten();
        let rows: String = late
            .map(|problem| {
                let id = esc(problem["workload"].as_str().unwrap_or(""));
                let word = if problem["kind"] == "detached" {
                    "Veritabanı ağdan kopuk"
                } else if problem["kind"] == "failed" {
                    "Yedek başarısız"
                } else {
                    "Yedek gecikti"
                };
                format!(
                    "<li>{}<a class=\"grow\" href=\"/workloads/{id}?tab=backups\">{id}</a></li>",
                    dot("bad", word)
                )
            })
            .collect();
        if !rows.is_empty() {
            let list = format!("<ul class=\"rows\">{rows}</ul>");
            out.push_str(&card("Veritabanı yedekleri", "", &list));
        }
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

/// Colour and Turkish word of a workload's derived state.
pub fn state_look(workload: &Workload) -> (&'static str, String) {
    if workload.replicas == 0 {
        ("mute", "Durmuş".into())
    } else if workload.last_deploy_failed {
        let still = if workload.spec.edge.maintenance.is_some() {
            " \u{b7} Bakım modunda"
        } else if workload.current_release.is_some() {
            " \u{b7} Site eski sürümle çalışıyor"
        } else {
            ""
        };
        ("bad", format!("Son yayın başarısız{still}"))
    } else if workload.spec.edge.maintenance.is_some() {
        ("warn", "Bakım modunda".into())
    } else if workload.current_release.is_none() {
        ("warn", "Henüz yayınlanmadı".into())
    } else if workload.observed_generation < workload.generation {
        ("warn", "Uygulanıyor".into())
    } else {
        ("ok", "Çalışıyor".into())
    }
}

/// A URL or image reference without credentials (`user:password@` in front of the host). The login
/// name of an ssh address (`git@`) is part of the address, and stays.
pub fn without_userinfo(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else { return url.to_owned() };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = rest.split_at(end);
    let host = match authority.rsplit_once('@') {
        Some((user, _)) if scheme == "ssh" && !user.contains(':') => authority,
        Some((_, host)) => host,
        None => authority,
    };
    format!("{scheme}://{host}{tail}")
}

/// Which input a refusal is about, told by the words of its message. Order matters: the first
/// match wins. An unknown message is shown above the form.
fn field_of(why: &str) -> Option<&'static str> {
    const WORDS: [(&str, &str); 33] = [
        ("onay eksik", "confirm"),
        ("küme adı", "name"),
        ("kanal adı", "confirm"),
        ("bu adda", "name"),
        ("task name", "name"),
        ("ad 1-40", "name"),
        ("kapsam", "scope"),
        ("variable name", "key"),
        ("build variable", "key"),
        ("values may be", "value"),
        ("satır", "value"),
        ("cron", "cron"),
        ("schedule", "cron"),
        ("timeout", "timeout"),
        ("command", "command"),
        ("e-posta", "target"),
        ("webhook", "target"),
        ("Telegram", "extra"),
        ("imza", "extra"),
        ("sohbet", "extra"),
        ("bot anahtar", "target"),
        ("adres", "target"),
        ("Parola", "auth_password"),
        ("alan adı", "hosts"),
        ("host", "hosts"),
        ("port", "port"),
        ("memory", "memory_mb"),
        ("cpu", "cpus"),
        ("replica", "replicas"),
        ("health", "health_path"),
        ("imaj", "image"),
        ("image", "image"),
        ("git", "url"),
    ];
    WORDS.iter().find(|(word, _)| why.contains(word)).map(|(_, field)| *field)
}

/// The refusal of a form: `kolay.js` puts it next to the input named by `data-field`.
pub fn alert(why: &str) -> String {
    let field = field_of(why).map_or_else(String::new, |f| format!(" data-field=\"{f}\""));
    format!("<p class=\"bad\" role=\"alert\"{field}>{}</p>", esc(why))
}

pub fn source_line(source: Option<&Source>) -> String {
    match source {
        None => "yok".to_owned(),
        Some(Source::Git { url, git_ref, .. }) => {
            let git_ref = git_ref.as_deref().unwrap_or("varsayılan dal");
            format!("git {} ({git_ref})", without_userinfo(url))
        }
        Some(Source::Image { image }) => format!("imaj {}", without_userinfo(image)),
    }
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
    const TITLE: &str = "Deneme derlemeleri";
    if rows.is_empty() {
        return card(TITLE, "", &empty("Henüz deneme derlemesi yok."));
    }
    let mut out = String::from(
        "<table><tr><th>Zaman</th><th>Uygulama</th><th>Motor</th><th>Süre (sn)</th>\
         <th>İmaj (MB)</th><th>Yöntem</th><th>Sınıf</th><th>Coolify</th><th>Coolify (sn)</th>\
         <th>Aynı mı</th></tr>",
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
                if engine == (status == "finished") { "evet" } else { "HAYIR" }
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
            pill = release_state(&row.status),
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
                error = esc(row.error.as_deref().unwrap_or("başarısız")),
                tail = esc(tail),
            ));
        }
    }
    out.push_str("</table>");
    card(TITLE, "", &out)
}

pub fn release(release: &Release, commit: Option<&str>, top: &str) -> String {
    let (log, cut) = log_tail(release.log.as_deref().unwrap_or(""));
    let note = if cut { "Kaydın yalnız son 200 KB'ı gösteriliyor." } else { "" };
    let running = matches!(release.status.as_str(), "queued" | "building" | "deploying");
    let follow = if running { "data-refresh" } else { "" };
    let id = &release.workload_id;
    let title = format!("Sürüm {}", release.id);
    let mut rows = vec![
        ("Durum", release_state(&release.status)),
        ("Kaynak", esc(release.source_ref.as_deref().unwrap_or("-"))),
        ("İmaj", esc(release.image.as_deref().unwrap_or("-"))),
        ("Oluşturulma", esc(&release.created_at)),
        ("Bitiş", esc(release.finished_at.as_deref().unwrap_or("-"))),
    ];
    if let Some(commit) = commit {
        rows.push(("Commit", short_commit(commit)));
    }
    if let Some(bytes) = release.image_bytes {
        rows.push(("İmaj boyutu", format!("{} MB", bytes / (1 << 20))));
    }
    if let Some(digest) = release.image_digest.as_deref() {
        let short = digest.get(..19).unwrap_or(digest);
        rows.push(("İmaj özeti", format!("<span class=\"mono\">{}</span>", esc(short))));
    }
    if let Some(error) = release.error.as_deref() {
        rows.push(("Hata", esc(error)));
    }
    format!(
        "{}<h1>{}</h1><div data-follow=\"release\">{top}{}</div>{}",
        crumbs(&[
            (Some("/projects".to_owned()), "Projeler".to_owned()),
            (Some(format!("/workloads/{id}?tab=deployments")), id.clone()),
            (None, title.clone()),
        ]),
        esc(&title),
        card("Bilgiler", "", &facts(&rows)),
        card("Derleme kaydı", note, &log_box(follow, log)),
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
            last_deploy_failed: false,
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
        assert!(shadow_section(&[]).contains("Henüz deneme derlemesi yok"));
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
        assert!(html.contains("<td>evet</td>") && html.contains("<td>HAYIR</td>"));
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
            "ssh://git@example.com:22/a.git"
        );
        assert_eq!(without_userinfo("ssh://git:pw@example.com/a.git"), "ssh://example.com/a.git");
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
