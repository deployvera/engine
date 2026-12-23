// SPDX-License-Identifier: FSL-1.1-ALv2
//! "Olaylar" and "Geçmiş": what happened to the applications (releases, crashes, memory kills,
//! buttons pressed, backups, failed tasks) from what the engine already records, and CPU and
//! memory charts drawn here as SVG. Who pressed a button is the audit log's: `admin` only.

use super::pages::esc;
use super::publish::name_of;
use super::ui::{card, dot, empty};
use super::{Admin, Signed, failed, not_found, ops_routes, ops_view, page};
use crate::access::Scope;
use axum::extract::{Extension, Path, State};
use axum::response::Response;
use contract::events::{self, BUCKET_SECS, Point};
use contract::{snapshot, store};
use std::fmt::Write;
use tokio_postgres::Client;

const SHOWN: usize = 100;
const DAY_HOURS: i32 = 24;
const WEEK_HOURS: i32 = 7 * 24;
const WEEK_STEP: i64 = 1800;

#[derive(Debug, Clone, PartialEq)]
pub struct Event {
    pub at: i64,
    pub workload: String,
    /// Plain text.
    pub text: String,
    pub bad: bool,
    pub href: Option<String>,
    /// Trusted HTML below the text (names of what changed).
    pub detail: String,
}

fn event(at: i64, workload: &str, text: String, bad: bool) -> Event {
    Event { at, workload: workload.to_owned(), text, bad, href: None, detail: String::new() }
}

/// What a request in the audit log did to a workload, in words; `None` when it is nothing to
/// tell. Environment variables appear by name only (the path never holds a value).
pub fn describe(method: &str, path: &str) -> Option<String> {
    let parts: Vec<&str> = path.trim_matches('/').split('/').collect();
    let rest = match parts.as_slice() {
        ["v1", "workloads", _, rest @ ..] => rest,
        ["workloads", _, rest @ ..] => rest,
        _ => return None,
    };
    let text = match (method, rest) {
        (_, ["actions", "restart"] | ["restart"]) => "yeniden başlatıldı",
        (_, ["actions", "stop"] | ["stop"]) => "durduruldu",
        (_, ["actions", "start"] | ["start"]) => "başlatıldı",
        (_, ["actions", "rollback"] | ["rollback"]) => "eski sürüme döndürüldü",
        (_, ["actions", "cancel"] | ["releases", _, "cancel"]) => "yayın iptal edildi",
        (_, ["actions", "deploy"] | ["deploy"]) => "yayın istendi",
        (_, ["env", "set", key]) => return Some(format!("değişken kaydedildi: {key}")),
        (_, ["env", "remove", key]) => return Some(format!("değişken silindi: {key}")),
        (_, ["env", "bulk"]) => "değişkenler topluca kaydedildi",
        ("PUT" | "PATCH", ["env"]) => "değişkenler değiştirildi",
        (_, ["env", "shared", _]) => "ortak değişken seti değiştirildi",
        ("POST", ["edit"]) | ("PATCH", []) => "ayarlar değiştirildi",
        (_, ["backups", "run"]) | ("POST", ["backups"]) => "yedek istendi",
        (_, ["backups", _, "restore"]) => "yedekten geri yükleme istendi",
        (_, ["compose"]) => "Compose metni değiştirildi",
        ("POST" | "PUT" | "DELETE", ["files", ..]) => "Compose dosyası değiştirildi",
        _ => return None,
    };
    Some(text.to_owned())
}

/// Names of the settings and variables that differ from the release before this one.
async fn changed_since_previous(
    client: &Client,
    workload: &str,
    release: i64,
) -> Result<String, store::Error> {
    let before = client
        .query_opt(
            "SELECT id FROM engine.releases WHERE workload_id = $1 AND id < $2
             AND status IN ('live', 'superseded') ORDER BY id DESC LIMIT 1",
            &[&workload, &release],
        )
        .await?;
    let Some(before) = before else { return Ok(String::new()) };
    let old = snapshot::of_release(client, before.get(0)).await?;
    let (Some(old), Some(new)) = (old, snapshot::of_release(client, release).await?) else {
        return Ok(String::new());
    };
    let names: Vec<String> = snapshot::changed(&old, &new).iter().map(|c| name_of(c)).collect();
    Ok(if names.is_empty() {
        String::new()
    } else {
        format!("<small>Değişen: {}</small>", names.join(", "))
    })
}

fn release_events(
    out: &mut Vec<Event>,
    workload: &str,
    (id, status, source_ref): (i64, &str, &str),
    created: i64,
    finished: Option<i64>,
) {
    let href = Some(format!("/workloads/{workload}/releases/{id}"));
    let what = match source_ref {
        "recovery" => "kaybolan konteyner yeniden kuruluyor",
        "restart" => "yeniden başlatma",
        "restore" => "yedekten geri yükleme yayını",
        s if s.starts_with("rollback") => "eski sürüme dönüş",
        _ => "yayın",
    };
    let mut start = event(created, workload, format!("{what} başladı"), source_ref == "recovery");
    start.href.clone_from(&href);
    out.push(start);
    let Some(finished) = finished else { return };
    let (word, bad) = match status {
        "failed" => ("başarısız oldu", true),
        "live" | "superseded" => ("tamamlandı", false),
        "cancelled" => ("iptal edildi", false),
        _ => return,
    };
    let mut end = event(finished, workload, format!("{what} {word}"), bad);
    end.href = href;
    out.push(end);
}

/// The newest [`SHOWN`] events, newest first. `who`: name the person behind a button (`admin`).
pub async fn collect(
    client: &Client,
    workload: Option<&str>,
    who: bool,
) -> Result<Vec<Event>, store::Error> {
    let mut out = Vec::new();
    let rows = client
        .query(
            "SELECT id, workload_id, status, coalesce(source_ref, ''),
                    extract(epoch FROM created_at)::bigint,
                    extract(epoch FROM finished_at)::bigint
             FROM engine.releases WHERE kind = 'normal' AND ($1::text IS NULL OR workload_id = $1)
             ORDER BY id DESC LIMIT 60",
            &[&workload],
        )
        .await?;
    for row in rows {
        let (id, name, status, source_ref): (i64, String, String, String) =
            (row.get(0), row.get(1), row.get(2), row.get(3));
        release_events(&mut out, &name, (id, &status, &source_ref), row.get(4), row.get(5));
    }
    let month = i64::from(events::KEEP_EVENT_DAYS) * 86_400;
    for burst in events::bursts(client, workload, month, SHOWN as i64).await? {
        let times = |one: &str, many: &str| match burst.count {
            1 => one.to_owned(),
            n => format!("{n} kez {many}"),
        };
        let text = if burst.kind == "oom" {
            times("bellek sınırını aştığı için öldürüldü", "bellek sınırını aşıp öldürüldü")
        } else {
            let code = burst.exit_code.map_or_else(String::new, |c| format!(" (çıkış kodu {c})"));
            times("çöktü", "yeniden başladı") + &code
        };
        out.push(event(burst.last_at, &burst.workload, text, true));
    }
    let rows = client
        .query(
            "SELECT extract(epoch FROM at)::bigint, actor, method, path, workload_id
             FROM engine.audit_log
             WHERE status < 400 AND workload_id IS NOT NULL
               AND ($1::text IS NULL OR workload_id = $1)
             ORDER BY id DESC LIMIT 200",
            &[&workload],
        )
        .await?;
    for row in rows {
        let (actor, method, path): (String, String, String) = (row.get(1), row.get(2), row.get(3));
        let Some(mut text) = describe(&method, &path) else { continue };
        if who {
            let _ = write!(text, " ({actor})");
        }
        out.push(event(row.get(0), row.get(4), text, false));
    }
    let rows = client
        .query(
            "SELECT extract(epoch FROM coalesce(finished_at, requested_at))::bigint, workload_id, status
             FROM engine.database_backups
             WHERE status IN ('succeeded', 'failed') AND ($1::text IS NULL OR workload_id = $1)
             ORDER BY id DESC LIMIT 30",
            &[&workload],
        )
        .await?;
    for row in rows {
        let bad = row.get::<_, &str>(2) == "failed";
        let text = if bad { "yedek alınamadı" } else { "yedek alındı" };
        out.push(event(row.get(0), row.get(1), text.to_owned(), bad));
    }
    let rows = client
        .query(
            "SELECT extract(epoch FROM r.finished_at)::bigint, t.workload_id, t.name
             FROM engine.task_runs r JOIN engine.scheduled_tasks t ON t.id = r.task_id
             WHERE r.status = 'failed' AND r.finished_at IS NOT NULL
               AND ($1::text IS NULL OR t.workload_id = $1)
             ORDER BY r.id DESC LIMIT 30",
            &[&workload],
        )
        .await?;
    for row in rows {
        let text = format!("zamanlanmış görev başarısız: {}", row.get::<_, &str>(2));
        out.push(event(row.get(0), row.get(1), text, true));
    }
    out.sort_by_key(|a| std::cmp::Reverse(a.at));
    out.truncate(SHOWN);
    // Only for one workload: a few extra reads per shown release.
    if workload.is_some() {
        for e in out.iter_mut().filter(|e| e.text == "yayın tamamlandı") {
            let number = e.href.as_deref().and_then(|h| h.rsplit('/').next()?.parse().ok());
            if let Some(number) = number {
                e.detail = changed_since_previous(client, &e.workload, number).await?;
            }
        }
    }
    Ok(out)
}

fn list(events: &[Event], named: bool, now: i64) -> String {
    if events.is_empty() {
        return empty("Henüz kayıtlı bir olay yok.");
    }
    let mut out = String::from("<ul class=\"rows\">");
    for e in events {
        let name = if named {
            format!("<a href=\"/workloads/{0}/events\">{0}</a>: ", esc(&e.workload))
        } else {
            String::new()
        };
        let text = match &e.href {
            Some(href) => format!("<a href=\"{}\">{}</a>", esc(href), esc(&e.text)),
            None => esc(&e.text),
        };
        let _ = write!(
            out,
            "<li>{}<span class=\"grow\">{name}{text}{}</span><small class=\"nowrap\">{} önce</small></li>",
            dot(if e.bad { "bad" } else { "mute" }, ""),
            e.detail,
            super::inventory::span((now - e.at).max(0)),
        );
    }
    out.push_str("</ul>");
    out
}

/// One small chart: `points` as `(time, value)` from `from` to `to`, a gap where more than a step
/// and a half is missing, and the limit as a dashed line.
pub fn chart(
    title: &str,
    points: &[(i64, f64)],
    (from, to): (i64, i64),
    step: i64,
    limit: Option<f64>,
    show: fn(f64) -> String,
) -> String {
    let peak = points.iter().map(|(_, v)| *v).fold(0.0, f64::max);
    let top = limit.unwrap_or(0.0).max(peak).max(f64::MIN_POSITIVE) * 1.1;
    let limit_text = limit.map_or_else(String::new, |l| format!(" \u{b7} sınır {}", show(l)));
    let caption = if points.is_empty() {
        "henüz ölçüm yok".to_owned()
    } else {
        format!("en yüksek {}{limit_text}", show(peak))
    };
    let mut svg = format!(
        "<figure class=\"chart\"><figcaption><span>{title}</span><span>{caption}</span></figcaption>\
         <svg viewBox=\"0 0 600 100\" preserveAspectRatio=\"none\" role=\"img\" aria-label=\"{title}: {caption}\">"
    );
    let span = (to - from).max(1) as f64;
    let y = |v: f64| 100.0 - v / top * 100.0;
    if let Some(limit) = limit {
        let _ = write!(svg, "<line x1=\"0\" x2=\"600\" y1=\"{0:.1}\" y2=\"{0:.1}\"/>", y(limit));
    }
    for run in points.chunk_by(|a, b| b.0 - a.0 <= step * 3 / 2) {
        svg.push_str("<polyline points=\"");
        for (at, value) in run {
            let x = (at - from).max(0) as f64 / span * 600.0;
            let _ = write!(svg, "{x:.1},{:.1} ", y(*value));
        }
        // A lone sample is drawn as a short stroke, or it would not show.
        if let [(at, value)] = run {
            let x = (at - from).max(0) as f64 / span * 600.0 + 2.0;
            let _ = write!(svg, "{x:.1},{:.1}", y(*value));
        }
        svg.push_str("\"/>");
    }
    svg.push_str("</svg></figure>");
    svg
}

fn percent(value: f64) -> String {
    format!("%{value:.0}")
}

fn megabytes(value: f64) -> String {
    let mb = value / f64::from(1u32 << 20);
    if mb >= 1024.0 { format!("{:.1} GB", mb / 1024.0) } else { format!("{mb:.0} MB") }
}

/// Processor and memory, 24 hours and 7 days.
async fn charts(
    client: &Client,
    subject: &str,
    cpu_limit: Option<f64>,
    now: i64,
) -> Result<String, store::Error> {
    let mut out = String::from("<div class=\"charts\">");
    for (hours, step, label) in
        [(DAY_HOURS, BUCKET_SECS, "24 saat"), (WEEK_HOURS, WEEK_STEP, "7 gün")]
    {
        let series: Vec<Point> = events::series(client, subject, hours, step).await?;
        let range = (now - i64::from(hours) * 3600, now);
        let cpu: Vec<(i64, f64)> = series.iter().filter_map(|p| Some((p.at, p.cpu?))).collect();
        let mem: Vec<(i64, f64)> = series.iter().map(|p| (p.at, p.mem)).collect();
        let mem_limit = series.iter().rev().find_map(|p| p.mem_limit).map(|l| l as f64);
        out.push_str(&chart(&format!("İşlemci, {label}"), &cpu, range, step, cpu_limit, percent));
        out.push_str(&chart(&format!("Bellek, {label}"), &mem, range, step, mem_limit, megabytes));
    }
    out.push_str("</div>");
    Ok(out)
}

pub async fn server_charts(admin: &Admin) -> Result<String, Response> {
    let client = admin.app.pool.get().await.map_err(failed)?;
    let now = super::inventory_routes::now();
    let body = charts(&client, events::SERVER, Some(100.0), now).await.map_err(failed)?;
    Ok(card("Kullanım geçmişi", "", &body))
}

pub async fn all(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
) -> Result<Response, Response> {
    let client = admin.app.pool.get().await.map_err(failed)?;
    let found = collect(&client, None, me.actor.allows(Scope::Admin)).await.map_err(failed)?;
    let now = super::inventory_routes::now();
    Ok(page(&me, "events", "Olaylar", &list(&found, true, now)))
}

pub async fn workload(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(id): Path<String>,
) -> Result<Response, Response> {
    let client = admin.app.pool.get().await.map_err(failed)?;
    let Some(w) = store::get_workload(&client, &id).await.map_err(failed)? else {
        return Ok(not_found(&me));
    };
    let now = super::inventory_routes::now();
    // Percent of one core, so two cores are 200.
    let cpu_limit = w.spec.limits.cpus.map(|cpus| cpus * 100.0);
    let usage = charts(&client, &id, cpu_limit, now).await.map_err(failed)?;
    let found = collect(&client, Some(&id), me.actor.allows(Scope::Admin)).await.map_err(failed)?;
    let body = card("Kullanım", "İşlemci yüzdesi tek çekirdeğe göredir.", &usage)
        + &card("Olaylar", "", &list(&found, false, now));
    let body =
        ops_view::shell(&me.csrf, ops_routes::can(&me), &w, ops_view::Tab::History, "", &body);
    Ok(page(&me, "projects", &w.id, &body))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audit_rows_become_sentences_with_names_only() {
        let said = |m: &str, p: &str| describe(m, p);
        assert_eq!(said("POST", "/workloads/a/actions/restart").unwrap(), "yeniden başlatıldı");
        assert_eq!(said("POST", "/v1/workloads/a/stop").unwrap(), "durduruldu");
        assert_eq!(
            said("POST", "/workloads/a/env/set/API_KEY").unwrap(),
            "değişken kaydedildi: API_KEY"
        );
        assert_eq!(said("PATCH", "/v1/workloads/a").unwrap(), "ayarlar değiştirildi");
        assert!(said("GET", "/v1/workloads/a/env").is_none());
        assert!(said("POST", "/login").is_none());
    }

    #[test]
    fn a_chart_breaks_at_a_gap_and_draws_the_limit() {
        let points = [(0, 10.0), (300, 20.0), (1500, 5.0)];
        let svg = chart("İşlemci", &points, (0, 3600), 300, Some(100.0), percent);
        assert_eq!(svg.matches("<polyline").count(), 2);
        assert!(
            svg.contains("<line") && svg.contains("sınır %100") && svg.contains("en yüksek %20")
        );
        assert!(chart("x", &[], (0, 1), 300, None, percent).contains("henüz ölçüm yok"));
    }
}
