// SPDX-License-Identifier: FSL-1.1-ALv2
//! The "Sunucu" page: the host's quick facts read live from `/proc` and `df` (the API runs on the
//! same host), the slow ones from the controller's snapshot, and the two maintenance actions.

use super::pages::{csrf_field, esc, pill};
use super::ui::{card, dialog, facts};
use contract::host::{CONFIRM_WORD, Disk, Facts, parse_loadavg, parse_meminfo, parse_uptime};
use serde_json::Value;
use std::fmt::Write;

fn gb(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / f64::from(1u32 << 30))
}

fn pct(used: u64, total: u64) -> u64 {
    (used * 100).checked_div(total).unwrap_or(0)
}

fn level(percent: u64) -> &'static str {
    match percent {
        90.. => "bad",
        80..=89 => "warn",
        _ => "ok",
    }
}

fn duration(secs: u64) -> String {
    format!("{} gün {} saat {} dk", secs / 86_400, secs % 86_400 / 3600, secs % 3600 / 60)
}

fn form(action: &str, label: &str, what: &str, csrf: &str) -> String {
    let inner = format!(
        "<p>{}</p><form class=\"act\" method=\"post\" action=\"/host/actions\">{}\
         <input type=\"hidden\" name=\"container\" value=\"host\">\
         <input type=\"hidden\" name=\"action\" value=\"{action}\">\
         <label>Onaylamak için <b class=\"mono\">{CONFIRM_WORD}</b> yaz\
         <input name=\"confirm\" autocomplete=\"off\" required></label>\
         <button class=\"danger\">{label}</button></form>",
        esc(what),
        csrf_field(csrf),
    );
    dialog(action, "", label, label, &inner)
}

/// The quick facts as they are now. What cannot be read keeps the snapshot's value.
pub async fn live(snapshot: Option<&Facts>) -> Facts {
    let proc = |file: &str| std::fs::read_to_string(file).unwrap_or_default();
    let cpus = std::thread::available_parallelism().map_or(0, |n| n.get() as u32);
    overlay(snapshot.cloned().unwrap_or_default(), proc, cpus, &super::now::disks().await)
}

fn overlay(mut f: Facts, proc: impl Fn(&str) -> String, cpus: u32, disks: &[Value]) -> Facts {
    let text = |file: &str| Some(proc(file).trim().to_owned()).filter(|t| !t.is_empty());
    if let Some(name) = text("/proc/sys/kernel/hostname") {
        f.hostname = name;
    }
    if let Some(kernel) = text("/proc/sys/kernel/osrelease") {
        f.kernel = kernel;
    }
    if let Some(uptime) = text("/proc/uptime") {
        f.uptime_secs = parse_uptime(&uptime);
    }
    if let Some(load) = text("/proc/loadavg") {
        f.load = parse_loadavg(&load);
    }
    if cpus > 0 {
        f.cpus = cpus;
    }
    let (total, available, swap_total, swap_free) = parse_meminfo(&proc("/proc/meminfo"));
    if total > 0 {
        (f.mem_total, f.mem_available) = (total, available);
        (f.swap_total, f.swap_free) = (swap_total, swap_free);
    }
    let disk = |d: &Value| {
        let (mount, size) = (d["mount"].as_str()?.to_owned(), d["total"].as_u64()?);
        Some(Disk { mount, size, used: d["used"].as_u64()? })
    };
    let found: Vec<Disk> = disks.iter().filter_map(disk).collect();
    if !found.is_empty() {
        f.disks = found;
    }
    f
}

/// How old the slow facts are. The controller only collects while a page is open, so old facts are
/// normal for the first seconds; `down` is its heartbeat having stopped.
fn slow_age(age: Option<f64>, down: bool) -> String {
    let ago = |secs: f64| match secs as u64 {
        s @ ..180 => format!("{s} sn"),
        s @ ..7200 => format!("{} dk", s / 60),
        s => format!("{} saat", s / 3600),
    };
    let stale = age.is_none_or(|secs| secs > contract::host::FACTS_STALE_SECS);
    let mut line = "Docker, servis ve yedek bilgisi".to_owned();
    match age {
        Some(secs) => {
            let _ = write!(line, " {} önce toplandı", ago(secs));
        }
        None => line.push_str(" henüz yok"),
    }
    let class = match (stale, down) {
        (false, _) => "ok",
        (true, false) => {
            line.push_str(", şimdi toplanıyor");
            if age.is_some() { "warn" } else { "mute" }
        }
        (true, true) => {
            line.push_str(", denetleyici kapalı olabilir");
            "bad"
        }
    };
    format!("<p>{}</p>", pill(class, &line))
}

pub fn page(
    now: &Facts,
    snapshot: Option<&Facts>,
    age: Option<f64>,
    down: bool,
    csrf: &str,
    names: &super::disk::Names,
) -> String {
    let known = |ok: bool, text: String| if ok { text } else { "bilinmiyor".to_owned() };
    let mem_used = now.mem_total.saturating_sub(now.mem_available);
    let swap_used = now.swap_total.saturating_sub(now.swap_free);
    let mem_pct = pct(mem_used, now.mem_total);
    let rows = [
        ("Sunucu adı", known(!now.hostname.is_empty(), esc(&now.hostname))),
        ("Çekirdek", known(!now.kernel.is_empty(), esc(&now.kernel))),
        ("Açık kalma süresi", known(now.uptime_secs > 0, duration(now.uptime_secs))),
        (
            "Yük (1/5/15 dk)",
            known(
                now.uptime_secs > 0,
                format!(
                    "{:.2} / {:.2} / {:.2}, {} işlemci",
                    now.load[0], now.load[1], now.load[2], now.cpus
                ),
            ),
        ),
        (
            "Bellek",
            known(
                now.mem_total > 0,
                format!(
                    "{} / {} {}",
                    gb(mem_used),
                    gb(now.mem_total),
                    pill(level(mem_pct), &format!("%{mem_pct}"))
                ),
            ),
        ),
        (
            "Takas alanı",
            known(now.mem_total > 0, format!("{} / {}", gb(swap_used), gb(now.swap_total))),
        ),
    ];
    // `follow.js` swaps this part while the page is open; the maintenance dialogs stay put.
    let mut out = String::from("<div data-follow=\"server\">");
    out.push_str(&card("Genel", "", &facts(&rows)));
    let mut disks = String::from(
        "<table><tr><th>Bağlama noktası</th><th>Dolu</th><th>Boyut</th><th></th></tr>",
    );
    for d in &now.disks {
        let p = pct(d.used, d.size);
        let _ = write!(
            disks,
            "<tr><td class=\"mono\">{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            esc(&d.mount),
            gb(d.used),
            gb(d.size),
            pill(level(p), &format!("%{p}"))
        );
    }
    disks.push_str("</table>");
    out.push_str(&card("Diskler", "", &disks));
    out.push_str(&slow_age(age, down));
    if let Some(f) = snapshot {
        let rows = [
            ("Docker", esc(&f.docker_version)),
            (
                "Motor yedeği",
                f.backup_age_secs.map_or(
                    "bilinmiyor (denetleyicide ENGINE_BACKUP_DIR ayarlı değil)".to_owned(),
                    |age| {
                        pill(
                            if age > 26 * 3600 { "bad" } else { "ok" },
                            &format!("en yeni dosya {} saat önce", age / 3600),
                        )
                    },
                ),
            ),
        ];
        out.push_str(&card("Docker ve yedek", "", &facts(&rows)));
        // Sizes are from the snapshot, free space from now.
        let mixed = Facts { disks: now.disks.clone(), ..f.clone() };
        out.push_str(&super::disk::card(&mixed, names));
        let mut units = String::from("<table><tr><th>Birim</th><th>Durum</th></tr>");
        for u in &f.units {
            let _ = write!(
                units,
                "<tr><td class=\"mono\">{}</td><td>{}</td></tr>",
                esc(&u.name),
                pill(if u.state == "active" { "ok" } else { "bad" }, &u.state)
            );
        }
        units.push_str("</table>");
        out.push_str(&card("Servisler", "", &units));
    }
    out.push_str("</div>");
    out.push_str(&super::publish::follow_every(5000));
    let mut maintenance = String::from("<div class=\"acts\">");
    maintenance.push_str(&form(
        "prune-builder",
        "Derleme önbelleğini temizle",
        "docker builder prune: 24 saatten eski derleme önbelleğini siler.",
        csrf,
    ));
    maintenance.push_str(&form(
        "prune-images",
        "Etiketsiz imajları sil",
        "docker image prune: yalnız etiketsiz (dangling) imajları siler.",
        csrf,
    ));
    maintenance.push_str(
        "</div><p class=\"note\">Burada başka işlem yok: yeniden başlatma, paket güncellemesi ve volume \
         temizliği yapılmaz. Geri dönüş için saklanan imajlar etiketlidir ve iki düğme de onlara \
         dokunmaz. Her çalıştırma <a href=\"/host/actions\">işlem geçmişine</a> yazılır.</p>",
    );
    out.push_str(&card("Bakım", "", &maintenance));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use contract::host::{DfRow, Disk, Unit};

    #[test]
    fn the_page_escapes_and_offers_only_the_two_maintenance_forms() {
        let facts = Facts {
            hostname: "<b>host</b>".into(),
            mem_total: 8 << 30,
            mem_available: 1 << 30,
            disks: vec![Disk { mount: "/<x>".into(), size: 100 << 30, used: 95 << 30 }],
            docker_df: vec![DfRow { kind: "<i>".into(), ..DfRow::default() }],
            units: vec![Unit { name: "docker".into(), state: "failed".into() }],
            ..Facts::default()
        };
        let html = page(&facts, Some(&facts), Some(4.0), false, "c\"d", &Default::default());
        assert!(!html.contains("<b>") && !html.contains("<i>") && !html.contains("/<x>"));
        assert!(
            html.contains("%95")
                && html.contains("value=\"prune-builder\"")
                && html.contains("value=\"prune-images\"")
        );
        assert_eq!(html.matches("name=\"action\"").count(), 2);
        assert!(
            html.contains("name=\"csrf\" value=\"c&quot;d\"")
                && html.contains("Onaylamak için <b class=\"mono\">onayla</b> yaz")
        );
    }

    #[test]
    fn live_values_win_over_the_snapshot_and_a_failed_read_keeps_it() {
        let old = Facts {
            hostname: "old".into(),
            cpus: 2,
            mem_total: 1 << 30,
            disks: vec![Disk { mount: "/".into(), size: 10, used: 5 }],
            ..Facts::default()
        };
        let proc = |file: &str| match file {
            "/proc/sys/kernel/hostname" => "new\n".to_owned(),
            "/proc/loadavg" => "3.1 4.2 5.0 1/2 3\n".to_owned(),
            "/proc/uptime" => "90 1\n".to_owned(),
            "/proc/meminfo" => "MemTotal: 8388608 kB\nMemAvailable: 4194304 kB\n".to_owned(),
            _ => String::new(),
        };
        let disks = [serde_json::json!({ "mount": "/", "total": 200_u64, "used": 100_u64 })];
        let now = overlay(old.clone(), proc, 8, &disks);
        assert_eq!((now.hostname.as_str(), now.cpus, now.mem_total), ("new", 8, 8 << 30));
        assert_eq!((now.load, now.disks[0].size), ([3.1, 4.2, 5.0], 200));
        assert_eq!(overlay(old.clone(), |_| String::new(), 0, &[]), old);
    }

    #[test]
    fn without_a_snapshot_the_live_part_still_shows() {
        let now = Facts { hostname: "h".into(), cpus: 8, uptime_secs: 60, ..Facts::default() };
        let html = page(&now, None, None, false, "c", &Default::default());
        assert!(html.contains("0.00 / 0.00 / 0.00, 8 işlemci"), "{html}");
        assert!(html.contains("henüz yok, şimdi toplanıyor") && !html.contains("Servisler"));
        assert!(html.contains("data-follow=\"server\"") && html.contains("prune-builder"));
    }

    #[test]
    fn old_slow_facts_say_how_old_and_blame_the_controller_only_when_it_is_silent() {
        let fresh = slow_age(Some(100.0), true);
        assert!(fresh.contains("100 sn önce toplandı") && !fresh.contains("kapalı"), "{fresh}");
        let waking = slow_age(Some(1051.0), false);
        assert!(waking.contains("17 dk önce toplandı, şimdi toplanıyor"), "{waking}");
        assert!(waking.contains("pill warn") && !waking.contains("kapalı"));
        let dead = slow_age(Some(90_000.0), true);
        assert!(dead.contains("25 saat önce") && dead.contains("denetleyici kapalı olabilir"));
        let stamped = Facts { collected_epoch: 1, ..Facts::default() };
        assert!(super::super::host::facts_age(Some(&stamped)).unwrap() > 150.0);
        assert_eq!(super::super::host::facts_age(Some(&Facts::default())), None);
    }
}
