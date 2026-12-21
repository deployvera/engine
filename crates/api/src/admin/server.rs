// SPDX-License-Identifier: AGPL-3.0-only
//! The "Sunucu" page: the host's own facts (from the controller's snapshot, refreshed about once a
//! minute) and the two maintenance actions the admin may queue.

use super::pages::{csrf_field, esc, pill};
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
    format!("{} d {} h {} min", secs / 86_400, secs % 86_400 / 3600, secs % 3600 / 60)
}

fn form(action: &str, label: &str, what: &str, csrf: &str) -> String {
    format!(
        "<form class=\"act\" method=\"post\" action=\"/host/actions\">{}<input type=\"hidden\" name=\"container\" value=\"host\">\
         <input type=\"hidden\" name=\"action\" value=\"{action}\"><input name=\"confirm\" autocomplete=\"off\" required placeholder=\"type {CONFIRM_WORD} to confirm\">\
         <button>{label}</button></form><p class=\"note\">{}</p>",
        csrf_field(csrf),
        esc(what)
    )
}

pub fn page(facts: Option<&Facts>, age: Option<f64>, csrf: &str) -> String {
    let mut out = String::new();
    let Some(f) = facts else {
        return format!(
            "{}<p>No host facts yet: the controller collects them (about once a minute) while this page is open.</p>",
            super::host::age_line(age)
        );
    };
    let _ = write!(out, "<p>{}</p><table>", super::host::age_line(age));
    let mem_used = f.mem_total.saturating_sub(f.mem_available);
    let swap_used = f.swap_total.saturating_sub(f.swap_free);
    let rows = [
        ("Hostname", esc(&f.hostname)),
        ("Kernel", esc(&f.kernel)),
        ("Uptime", duration(f.uptime_secs)),
        (
            "Load (1/5/15 min)",
            format!("{:.2} / {:.2} / {:.2} on {} cpus", f.load[0], f.load[1], f.load[2], f.cpus),
        ),
        (
            "Memory",
            format!(
                "{} of {} {}",
                gb(mem_used),
                gb(f.mem_total),
                pill(
                    level(pct(mem_used, f.mem_total)),
                    &format!("{}%", pct(mem_used, f.mem_total))
                )
            ),
        ),
        ("Swap", format!("{} of {}", gb(swap_used), gb(f.swap_total))),
        ("Docker", esc(&f.docker_version)),
        (
            "Engine backup",
            f.backup_age_secs.map_or(
                "unknown (ENGINE_BACKUP_DIR is not set for the controller)".to_owned(),
                |age| {
                    pill(
                        if age > 26 * 3600 { "bad" } else { "ok" },
                        &format!("newest file {} h ago", age / 3600),
                    )
                },
            ),
        ),
    ];
    for (label, value) in rows {
        let _ = write!(out, "<tr><th>{label}</th><td>{value}</td></tr>");
    }
    out.push_str(
        "</table><h2>Disks</h2><table><tr><th>Mount</th><th>Used</th><th>Size</th><th></th></tr>",
    );
    for d in &f.disks {
        let p = pct(d.used, d.size);
        let _ = write!(
            out,
            "<tr><td class=\"mono\">{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            esc(&d.mount),
            gb(d.used),
            gb(d.size),
            pill(level(p), &format!("{p}%"))
        );
    }
    out.push_str("</table><h2>Docker disk use</h2><table><tr><th>Type</th><th>Count</th><th>Size</th><th>Reclaimable</th></tr>");
    for r in &f.docker_df {
        let _ = write!(
            out,
            "<tr><td>{}</td><td>{}</td><td>{}</td><td>{}</td></tr>",
            esc(&r.kind),
            esc(&r.count),
            esc(&r.size),
            esc(&r.reclaimable)
        );
    }
    out.push_str("</table><h2>Services</h2><table><tr><th>Unit</th><th>State</th></tr>");
    for u in &f.units {
        let _ = write!(
            out,
            "<tr><td class=\"mono\">{}</td><td>{}</td></tr>",
            esc(&u.name),
            pill(if u.state == "active" { "ok" } else { "bad" }, &u.state)
        );
    }
    out.push_str("</table><h2>Maintenance</h2>");
    out.push_str(&form(
        "prune-builder",
        "Prune build cache",
        "docker builder prune: removes build cache older than 24 hours.",
        csrf,
    ));
    out.push_str(&form(
        "prune-images",
        "Prune dangling images",
        "docker image prune: removes dangling (untagged) images only.",
        csrf,
    ));
    out.push_str("<p class=\"note\">Nothing else is offered here: no reboot, no package upgrades, no volume prune. Each run is recorded under <a href=\"/host/actions\">action history</a>.</p>");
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
            html.contains("95%")
                && html.contains("value=\"prune-builder\"")
                && html.contains("value=\"prune-images\"")
        );
        assert_eq!(html.matches("name=\"action\"").count(), 2);
        assert!(html.contains("name=\"csrf\" value=\"c&quot;d\"") && html.contains("type onayla"));
        assert!(page(None, None, "c").contains("No host facts yet"));
    }
}
