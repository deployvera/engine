// SPDX-License-Identifier: FSL-1.1-ALv2
//! Making a deploy understandable and recoverable: the publish buttons with what each one does,
//! the notes above a workload (failed deploy, unpublished changes, a long build), and the same
//! for one release's page. Pages only refresh themselves while a release is under way.

use super::explain::{Explanation, explain};
use super::ops;
use super::ops_view::{self, Can, confirm_input, form, short_commit};
use super::pages::esc;
use super::ui::{card, dialog, icon};
use contract::model::{Release, Source, Workload};
use contract::snapshot;
use contract::store::{self, Error};
use std::collections::HashMap;
use std::fmt::Write;
use tokio_postgres::Client;

pub const FOLLOW_JS: &str = include_str!("follow.js");
pub const FOLLOW_SCRIPT: &str = "<script src=\"/static/follow.js\" defer></script>";

/// While `busy`, `follow.js` refreshes the page's `data-follow` parts.
pub(super) fn follow_while(busy: bool) -> String {
    if busy { format!("<span data-busy></span>{FOLLOW_SCRIPT}") } else { String::new() }
}

/// The same for a page that is waiting for something, asked again every `ms`.
pub(super) fn follow_every(ms: u32) -> String {
    format!("<span data-busy data-every=\"{ms}\"></span>{FOLLOW_SCRIPT}")
}

/// After this long a build gets a notice with a cancel button.
const LONG_BUILD_SECONDS: i64 = 10 * 60;

pub fn under_way(release: &Release) -> bool {
    matches!(release.status.as_str(), "queued" | "building" | "built" | "deploying")
}

fn hint(text: &str) -> String {
    format!("<p class=\"hint\">{text}</p>")
}

/// The deploy form of a workload that builds: the ref, and with or without the cache.
fn build_form(csrf: &str, action: &str, id: &str, git: bool, has_live: bool) -> String {
    let mut inner = String::new();
    if git {
        let label = "Dal, etiket veya commit (boş bırakılırsa ayarlardaki dal)";
        inner.push_str(&super::git_view::branch_input(id, "deploy-branches", label, ""));
    }
    inner.push_str("<button class=\"primary\">Yayınla</button>");
    inner
        .push_str(&hint("Son kod indirilip derlenir. Sağlıklı açılmazsa site eski sürümde kalır."));
    inner.push_str("<button name=\"no_cache\" value=\"1\">Önbelleksiz yayınla</button>");
    inner.push_str(&hint(
        "Her adım sıfırdan çalışır, daha uzun sürer. Derleme açıklanamayan bir hata veriyorsa dene.",
    ));
    let mut out = form(csrf, action, &inner);
    if git && has_live {
        let same = "<input type=\"hidden\" name=\"same_as\" value=\"live\">\
                    <button>Yeniden yayınla (aynı commit)</button>";
        out.push_str(&form(csrf, action, same));
        out.push_str(&hint("Şu an yayındaki kod, güncel ayarlarla yeniden derlenir."));
    }
    out
}

/// Restart, stop, start and deploy in the workload's header.
pub fn actions(csrf: &str, w: &Workload) -> String {
    let base = format!("/workloads/{}/actions", esc(&w.id));
    let post = |action: &str, inner: &str| form(csrf, &format!("{base}/{action}"), inner);
    let mut out = String::from("<div class=\"acts\">");
    if w.replicas == 0 {
        out.push_str(&post("start", &format!("<button>{} Başlat</button>", icon("play"))));
    } else {
        let restart = format!(
            "<p>Derleme yapılmaz: yayındaki sürüm güncel ortam değişkenleriyle yeniden açılır.</p>{}",
            post("restart", "<button class=\"primary\">Yeniden başlat</button>")
        );
        out.push_str(&dialog(
            "restart",
            "",
            &format!("{} Yeniden başlat", icon("restart")),
            "Yeniden başlat",
            &restart,
        ));
        let stop = format!("{}<button class=\"danger\">Durdur</button>", confirm_input(&w.id));
        out.push_str(&dialog(
            "stop",
            "danger",
            &format!("{} Durdur", icon("stop")),
            "Uygulamayı durdur",
            &format!("<p>Site, yeniden başlatılana kadar açılmaz.</p>{}", post("stop", &stop)),
        ));
    }
    let action = format!("{base}/deploy");
    let builds = !matches!(w.source, Some(Source::Image { .. }));
    let inner = if builds {
        let git = matches!(w.source, Some(Source::Git { .. }));
        build_form(csrf, &action, &w.id, git, w.current_release.is_some())
    } else {
        format!(
            "<p>İmaj yeniden indirilip yayınlanır.</p>{}",
            form(csrf, &action, "<button class=\"primary\">Yayınla</button>")
        )
    };
    let face = format!("{} Yayınla", icon("deploy"));
    out.push_str(&dialog("deploy", "primary", &face, "Yayınla", &inner));
    out.push_str("</div>");
    out
}

/// Turkish name of a changed thing, escaped.
pub(super) fn name_of(changed: &str) -> String {
    if let Some(key) = changed.strip_prefix("env:") {
        return format!("<span class=\"mono\">{}</span>", esc(key));
    }
    if let Some(file) = changed.strip_prefix("file:") {
        return format!("dosya {}", esc(file));
    }
    match changed {
        "source" => "kaynak (depo, dal veya imaj)",
        "port" => "port",
        "health" => "sağlık kontrolü",
        "limits" => "kaynak sınırları",
        "drain_seconds" => "kapanış bekleme süresi",
        "strategy" => "derleme yöntemi",
        "publish_directory" | "spa" => "statik site ayarı",
        "install_command" => "kurulum komutu",
        "build_command" => "derleme komutu",
        "start_command" => "başlatma komutu",
        "read_only" => "salt okunur dosya sistemi",
        "user" => "kullanıcı",
        "build" => "derleme sınırları",
        "volumes" => "kalıcı klasörler",
        "pre_deploy" => "yayın öncesi komut",
        "post_deploy" => "yayın sonrası komut",
        "dockerfile_target" => "Dockerfile hedef aşaması",
        "compose" => "Compose ayarı",
        "databases" => "veritabanı bağlantıları",
        "database" => "veritabanı ayarı",
        "cgroup_parent" => "kaynak havuzu",
        other => return esc(other),
    }
    .to_owned()
}

fn names(changed: &[String]) -> String {
    changed.iter().map(|c| name_of(c)).collect::<Vec<_>>().join(", ")
}

fn explanation_card(title: &str, found: &Explanation, more: &str) -> String {
    let line =
        found.line.as_deref().map(|line| format!("<pre>{}</pre>", esc(line))).unwrap_or_default();
    card(
        title,
        "",
        &format!("<p class=\"bad\">{}</p>{line}<p>{}</p>{more}", found.what, found.todo),
    )
}

/// What the notes above a workload need.
#[derive(Default)]
pub struct Notes {
    /// The failed release and why.
    pub failed: Option<(i64, Explanation)>,
    /// Changed since the live release.
    pub changed: Vec<String>,
}

/// Reads the notes; `releases` is the workload's history, newest first.
pub async fn notes(client: &Client, w: &Workload, releases: &[Release]) -> Result<Notes, Error> {
    let mut out = Notes::default();
    let newest = releases.iter().find(|r| r.status != "cancelled");
    if let Some(release) = newest.filter(|r| r.status == "failed")
        && let Some(full) = store::get_release(client, &w.id, release.id).await?
    {
        let found = explain(full.error.as_deref(), full.log.as_deref().unwrap_or(""));
        out.failed = Some((full.id, found));
    }
    if let Some(live) = w.current_release
        && w.replicas > 0
        && !releases.iter().any(under_way)
        && let Some(old) = snapshot::of_release(client, live).await?
    {
        // A value that cannot be opened must not take the whole page down with it.
        match snapshot::current(client, w).await {
            Ok(now) => out.changed = snapshot::changed(&old, &now),
            Err(error) => eprintln!("cannot compare the settings of {}: {error}", w.id),
        }
    }
    Ok(out)
}

/// The notes as HTML, above the content of every tab.
pub fn banner(
    csrf: &str,
    can: Can,
    w: &Workload,
    releases: &[Release],
    notes: &Notes,
    explained: bool,
    now: i64,
) -> String {
    let id = esc(&w.id);
    let mut out = String::new();
    // Every tab has the state in its header; the explanation is only where it does not push the
    // content of another tab away.
    if let Some((release, found)) = notes.failed.as_ref().filter(|_| explained) {
        let more = format!(
            "<p><a href=\"/workloads/{id}/releases/{release}\">Ayrıntı ve derleme kaydı &rarr;</a></p>"
        );
        out.push_str(&explanation_card("Son yayın başarısız", found, &more));
    }
    let may = can.deploy && !ops::is_automation(&w.id);
    if let Some(running) = releases.iter().find(|r| under_way(r)) {
        let age = super::verify::parse_utc(&running.created_at).map_or(0, |at| now - at);
        let text = if age >= LONG_BUILD_SECONDS
            && matches!(running.status.as_str(), "queued" | "building")
        {
            format!(
                "<p class=\"note\">Yayın {} dakikadır bitmedi. Takıldıysa iptal edebilirsin; site etkilenmez.</p>{}",
                age / 60,
                ops_view::cancel_button(csrf, can, running)
            )
        } else {
            "<p class=\"note\">Yayın sürüyor. Bu sayfa kendiliğinden yenilenir.</p>".to_owned()
        };
        let _ = write!(out, "<div data-busy>{text}</div>{FOLLOW_SCRIPT}");
    }
    if !notes.changed.is_empty() {
        let mut body = format!("<p>Değişenler: {}</p>", names(&notes.changed));
        if may {
            // A new source is the point of the publish; otherwise the live code stays as it is.
            let pin = matches!(w.source, Some(Source::Git { .. }))
                && !notes.changed.iter().any(|c| c == "source");
            let (same, what) = if pin {
                (
                    "<input type=\"hidden\" name=\"same_as\" value=\"live\">",
                    "Yayındaki kod, yeni ayarlarla derlenip yayınlanır.",
                )
            } else {
                ("", "Yeni ayarlarla yayınlanır. Sağlıklı açılmazsa site eski sürümde kalır.")
            };
            let inner = format!("{same}<button class=\"primary\">Yayınla</button>");
            body.push_str(&form(csrf, &format!("/workloads/{id}/actions/deploy"), &inner));
            body.push_str(&hint(what));
        }
        let pending = card("Yayınlanmamış değişiklik var", "", &body);
        let _ = write!(out, "<div id=\"unpublished\">{pending}</div>");
    }
    out
}

/// The commit `release` runs, for "the same commit again".
pub async fn commit_of_release(
    client: &Client,
    workload_id: &str,
    release: i64,
) -> Result<Option<String>, Error> {
    let Some(found) = store::get_release(client, workload_id, release).await? else {
        return Ok(None);
    };
    let mut commits = HashMap::new();
    if let Some(image) = &found.image
        && let Some(commit) = store::commit_of_image(client, workload_id, image).await?
    {
        commits.insert(image.clone(), commit);
    }
    Ok(ops_view::commit_of(&found, &commits).map(str::to_owned))
}

/// What differs from the release that was live before this one.
pub async fn changes_of(client: &Client, release: &Release) -> Result<String, Error> {
    let before = client
        .query_opt(
            "SELECT id, source_ref, image FROM engine.releases
             WHERE workload_id = $1 AND id < $2 AND status IN ('live', 'superseded')
             ORDER BY id DESC LIMIT 1",
            &[&release.workload_id, &release.id],
        )
        .await?;
    let Some(before) = before else { return Ok(String::new()) };
    let before_id: i64 = before.get(0);
    let mut rows = String::new();
    let old = commit_of_release(client, &release.workload_id, before_id).await?;
    let new = commit_of_release(client, &release.workload_id, release.id).await?;
    if let (Some(old), Some(new)) = (&old, &new) {
        let commit = if old == new {
            format!("aynı ({})", short_commit(new))
        } else {
            format!("{} &rarr; {}", short_commit(old), short_commit(new))
        };
        let _ = write!(rows, "<li><span class=\"grow\">Commit: {commit}</span></li>");
    }
    let snapshots = (
        snapshot::of_release(client, before_id).await?,
        snapshot::of_release(client, release.id).await?,
    );
    if let (Some(old), Some(new)) = snapshots {
        let changed = snapshot::changed(&old, &new);
        let (env, settings): (Vec<String>, Vec<String>) =
            changed.into_iter().partition(|c| c.starts_with("env:"));
        for (label, list) in [("Ayarlar", settings), ("Ortam değişkenleri", env)] {
            let what = if list.is_empty() { "değişmedi".to_owned() } else { names(&list) };
            let _ = write!(rows, "<li><span class=\"grow\">{label}: {what}</span></li>");
        }
    }
    if rows.is_empty() {
        return Ok(String::new());
    }
    Ok(card(
        &format!("Önceki sürümden ({before_id}) farkı"),
        "",
        &format!("<ul class=\"rows\">{rows}</ul>"),
    ))
}

/// The buttons of one release's page, each with what it does.
pub fn release_actions(csrf: &str, can: Can, w: &Workload, r: &Release) -> String {
    let mut out = ops_view::cancel_button(csrf, can, r);
    if !out.is_empty() {
        out.push_str(&hint("Bu yayın durur. Çalışan site etkilenmez."));
    }
    if !can.deploy || ops::is_automation(&w.id) || r.kind != "normal" || under_way(r) {
        return out;
    }
    let base = format!("/workloads/{}/actions", esc(&w.id));
    if matches!(w.source, Some(Source::Image { .. })) {
        out.push_str(&form(
            csrf,
            &format!("{base}/deploy"),
            "<button class=\"primary\">Yeniden yayınla</button>",
        ));
        out.push_str(&hint("Ayarlardaki imaj yeniden indirilip yayınlanır."));
    } else {
        // Without a commit (a failed fetch, a stored Compose text) there is nothing to pin.
        let commit = ops_view::commit_of(r, &HashMap::new()).is_some() || r.image.is_some();
        let pin = commit && matches!(w.source, Some(Source::Git { .. }));
        let (same, label, what) = if pin {
            (
                format!("<input type=\"hidden\" name=\"same_as\" value=\"{}\">", r.id),
                "Yeniden yayınla (aynı commit)",
                "Bu sürümün kodu güncel ayarlarla derlenip yayına girer.",
            )
        } else {
            (
                String::new(),
                "Yeniden dene",
                "Güncel ayarlarla baştan yayınlanır. Sağlıklı açılmazsa site eski sürümde kalır.",
            )
        };
        let inner = format!("{same}<button class=\"primary\">{label}</button>");
        out.push_str(&form(csrf, &format!("{base}/deploy"), &inner));
        out.push_str(&hint(what));
        let inner =
            format!("{same}<button name=\"no_cache\" value=\"1\">Önbelleksiz yayınla</button>");
        out.push_str(&form(csrf, &format!("{base}/deploy"), &inner));
        out.push_str(&hint("Her adım sıfırdan çalışır; daha uzun sürer."));
    }
    if w.current_release == Some(r.id) && w.replicas > 0 {
        out.push_str(&form(csrf, &format!("{base}/restart"), "<button>Yeniden başlat</button>"));
        out.push_str(&hint("Derleme yapılmaz; güncel ortam değişkenleriyle yeniden açılır."));
    }
    if ops_view::can_go_back(r, w.current_release) {
        out.push_str(&ops_view::rollback_dialog(csrf, w, r));
        out.push_str(&hint("Derlemeden, saklanan imajla hemen döner."));
    }
    out
}

/// Above the log on a release page: the reason of a failure, the buttons, what changed. Marked so
/// that the page can replace it while the release is under way.
pub fn release_top(csrf: &str, can: Can, w: &Workload, r: &Release, changes: &str) -> String {
    let mut out = String::new();
    if r.status == "failed" {
        let found = explain(r.error.as_deref(), r.log.as_deref().unwrap_or(""));
        out.push_str(&explanation_card("Neden başarısız oldu?", &found, ""));
    }
    let buttons = release_actions(csrf, can, w, r);
    if !buttons.is_empty() {
        out.push_str(&card("Ne yapabilirsin?", "", &buttons));
    }
    out.push_str(changes);
    if under_way(r) {
        let _ = write!(out, "<span data-busy></span>{FOLLOW_SCRIPT}");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: Can = Can { deploy: true, write: true };

    fn app(source: Option<Source>) -> Workload {
        Workload {
            id: "app".into(),
            uid: String::new(),
            image: "engine/app:3".into(),
            replicas: 1,
            node_id: None,
            port: Some(3000),
            hosts: vec![],
            spec: Default::default(),
            source,
            generation: 1,
            observed_generation: 1,
            current_release: Some(3),
            last_deploy_failed: false,
        }
    }

    fn release(id: i64, status: &str) -> Release {
        Release {
            id,
            workload_id: "app".into(),
            status: status.into(),
            kind: "normal".into(),
            image: Some(format!("engine/app:{id}")),
            created_at: "2026-12-23T10:00:00Z".into(),
            ..Release::default()
        }
    }

    fn git() -> Option<Source> {
        let url = "https://example.com/a.git";
        serde_json::from_value(serde_json::json!({"kind": "git", "url": url})).ok()
    }

    #[test]
    fn the_banner_names_changes_escapes_them_and_pins_the_live_commit() {
        let w = app(git());
        assert!(w.source.is_some());
        let notes = Notes { failed: None, changed: vec!["env:<A>".into(), "port".into()] };
        let html = banner("t", ALL, &w, &[release(3, "live")], &notes, true, 0);
        assert!(
            html.contains("Yayınlanmamış") && html.contains("&lt;A&gt;") && html.contains("port")
        );
        assert!(html.contains("name=\"same_as\" value=\"live\"") && !html.contains("data-busy"));
        let notes = Notes { failed: None, changed: vec!["source".into()] };
        assert!(!banner("t", ALL, &w, &[], &notes, true, 0).contains("same_as"));
        let read = Can { deploy: false, write: false };
        assert!(!banner("t", read, &w, &[], &notes, true, 0).contains("<form"));
    }

    #[test]
    fn a_long_build_offers_cancel_and_only_then() {
        let w = app(git());
        let running = [release(4, "building")];
        let start = super::super::verify::parse_utc(&running[0].created_at).unwrap();
        let soon = banner("t", ALL, &w, &running, &Notes::default(), true, start + 60);
        assert!(soon.contains("data-busy") && !soon.contains("/actions/cancel"));
        let late = banner("t", ALL, &w, &running, &Notes::default(), true, start + 700);
        assert!(late.contains("11 dakikadır") && late.contains("/actions/cancel"));
    }

    #[test]
    fn a_release_page_offers_what_fits_it() {
        let w = app(git());
        let old = release_actions("t", ALL, &w, &release(2, "superseded"));
        assert!(
            old.contains("aynı commit") && old.contains("no_cache") && old.contains("rollback")
        );
        assert!(!old.contains("/actions/restart"));
        let fetch_failed = Release { image: None, ..release(5, "failed") };
        let html = release_actions("t", ALL, &w, &fetch_failed);
        assert!(html.contains("Yeniden dene") && !html.contains("same_as"));
        assert!(release_actions("t", ALL, &w, &release(3, "live")).contains("/actions/restart"));
        assert!(release_actions("t", ALL, &w, &release(4, "deploying")).is_empty());
        let image = serde_json::json!({"kind": "image", "image": "nginx:1"});
        let image = app(serde_json::from_value(image).ok());
        assert!(image.source.is_some());
        assert!(!release_actions("t", ALL, &image, &release(2, "failed")).contains("no_cache"));
    }
}
