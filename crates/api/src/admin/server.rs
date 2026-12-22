// SPDX-License-Identifier: FSL-1.1-ALv2
//! The "Sunucu" page: the host's own facts (from the controller's snapshot, refreshed about once a
//! minute) and the two maintenance actions the admin may queue.

use super::pages::{csrf_field, esc, pill};
use super::ui::{card, dialog, empty, facts};
use contract::host::{CONFIRM_WORD, Facts};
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

pub fn page(facts_of: Option<&Facts>, age: Option<f64>, csrf: &str) -> String {
    const WHAT: &str = "sunucu bilgisi";
    let age_line = super::host::age_line_within(age, contract::host::FACTS_STALE_SECS, WHAT);
    let Some(f) = facts_of else {
        return format!(
            "{age_line}{}",
            empty("Henüz sunucu bilgisi yok. Denetleyici bu sayfa açıkken dakikada bir toplar.")
        );
    };
    let mut out = format!("<p>{age_line}</p>");
    let mem_used = f.mem_total.saturating_sub(f.mem_available);
    let swap_used = f.swap_total.saturating_sub(f.swap_free);
    let mem_pct = pct(mem_used, f.mem_total);
    let rows = [
        ("Sunucu adı", esc(&f.hostname)),
        ("Çekirdek", esc(&f.kernel)),
        ("Açık kalma süresi", duration(f.uptime_secs)),
        (
            "Yük (1/5/15 dk)",
            format!("{:.2} / {:.2} / {:.2}, {} işlemci", f.load[0], f.load[1], f.load[2], f.cpus),
        ),
        (
            "Bellek",
            format!(
                "{} / {} {}",
                gb(mem_used),
                gb(f.mem_total),
                pill(level(mem_pct), &format!("%{mem_pct}"))
            ),
        ),
        ("Takas alanı", format!("{} / {}", gb(swap_used), gb(f.swap_total))),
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
    out.push_str(&card("Genel", "", &facts(&rows)));
    let mut disks = String::from(
        "<table><tr><th>Bağlama noktası</th><th>Dolu</th><th>Boyut</th><th></th></tr>",
    );
    for d in &f.disks {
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
    let mut usage = String::from(
        "<table><tr><th>Tür</th><th>Adet</th><th>Boyut</th><th>Boşaltılabilir</th></tr>",
    );
    for r in &f.docker_df {
        let _ = write!(
            usage,
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            esc(&r.kind),
            esc(&r.count),
            esc(&r.size),
            esc(&r.reclaimable)
        );
    }
    usage.push_str("</table>");
    out.push_str(&card("Docker disk kullanımı", "", &usage));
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
         temizliği yapılmaz. Her çalıştırma <a href=\"/host/actions\">işlem geçmişine</a> yazılır.</p>",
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
        let html = page(Some(&facts), Some(4.0), "c\"d");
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
        assert!(page(None, None, "c").contains("Henüz sunucu bilgisi yok"));
    }

    #[test]
    fn facts_are_judged_by_their_own_age_with_a_150_second_limit() {
        let facts = Facts { hostname: "h".into(), ..Facts::default() };
        let fresh = page(Some(&facts), Some(100.0), "c");
        assert!(fresh.contains("100 sn önce toplandı") && !fresh.contains("eski veri"), "{fresh}");
        assert!(page(Some(&facts), Some(151.0), "c").contains("eski veri: 151 sn önce toplandı"));
        // The container snapshot's 30 s limit does not apply to them.
        assert!(page(Some(&facts), Some(33.0), "c").contains("33 sn önce toplandı"));
        let stamped = Facts { collected_epoch: 1, ..Facts::default() };
        assert!(super::super::host::facts_age(Some(&stamped)).unwrap() > 150.0);
        assert_eq!(super::super::host::facts_age(Some(&Facts::default())), None);
    }
}
