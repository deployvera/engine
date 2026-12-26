// SPDX-License-Identifier: FSL-1.1-ALv2
//! The pieces every page of the admin UI is put together from: icons, the sidebar, breadcrumbs,
//! tabs, the side menu of a settings page, cards and dialogs. Dialogs are the browser's own
//! `popover`, so nothing here needs a script. Arguments named `html` are already escaped.

use super::pages::esc;
use std::fmt::Write;

/// Line icons on a 24x24 grid.
pub fn icon(name: &str) -> String {
    let path = match name {
        "projects" => "M3 7h6l2 2h10v10H3z",
        "map" => {
            "M6 3v6M6 9a3 3 0 1 0 0 6 3 3 0 0 0 0-6zM18 9a3 3 0 1 0 0 6 3 3 0 0 0 0-6zM9 12h6M6 15v6"
        }
        "list" => "M8 6h13M8 12h13M8 18h13M3 6h.01M3 12h.01M3 18h.01",
        "users" => {
            "M9 11a4 4 0 1 0 0-8 4 4 0 0 0 0 8zM2 21a7 7 0 0 1 14 0M17 4a4 4 0 0 1 0 7M22 21a7 7 0 0 0-4-6"
        }
        "server" => "M3 4h18v6H3zM3 14h18v6H3zM7 7h.01M7 17h.01",
        "box" => "M12 3l9 5v8l-9 5-9-5V8zM3 8l9 5 9-5M12 13v8",
        "globe" => {
            "M12 3a9 9 0 1 0 0 18 9 9 0 0 0 0-18zM3 12h18M12 3c3 3 3 15 0 18M12 3c-3 3-3 15 0 18"
        }
        "pulse" => "M3 12h4l3-8 4 16 3-8h4",
        "db" => "M4 6c0-4 16-4 16 0s-16 4-16 0zM4 6v12c0 4 16 4 16 0V6M4 12c0 4 16 4 16 0",
        "import" => "M12 3v12M7 10l5 5 5-5M4 20h16",
        "check" => "M4 12l5 5L20 6",
        "deploy" => "M12 20V6M6 12l6-6 6 6",
        "restart" => "M20 11a8 8 0 1 0-2 6M20 4v7h-7",
        "stop" => "M6 6h12v12H6z",
        "play" => "M7 4l13 8-13 8z",
        "lock" => "M5 11h14v10H5zM8 11V7a4 4 0 0 1 8 0v4",
        "link" => "M14 4h6v6M20 4l-9 9M18 14v6H4V6h6",
        "trash" => "M4 7h16M9 7V4h6v3M6 7l1 13h10l1-13M10 11v5M14 11v5",
        "out" => "M9 4H4v16h5M15 8l4 4-4 4M19 12H9",
        "plus" => "M12 5v14M5 12h14",
        "bell" => "M6 16v-5a6 6 0 0 1 12 0v5l2 2H4zM10 21h4",
        _ => "M12 12h.01",
    };
    format!(
        "<svg class=\"i\" viewBox=\"0 0 24 24\" width=\"16\" height=\"16\" fill=\"none\" \
         stroke=\"currentColor\" stroke-width=\"1.8\" stroke-linecap=\"round\" \
         stroke-linejoin=\"round\" aria-hidden=\"true\"><path d=\"{path}\"/></svg>"
    )
}

/// Key, address, icon, label.
type Entry = (&'static str, &'static str, &'static str, &'static str);

pub(super) const NAV: [(&str, &[Entry]); 4] = [
    (
        "Her gün",
        &[
            ("suan", "/suan", "pulse", "Şu an"),
            ("events", "/events", "bell", "Olaylar"),
            ("projects", "/projects", "projects", "Projeler"),
            ("workloads", "/workloads", "list", "Tüm kaynaklar"),
            ("customers", "/customers", "users", "Müşteriler"),
            ("canvas", "/", "map", "Harita"),
        ],
    ),
    (
        "Ayarlar",
        &[
            ("notifications", "/settings/notifications", "bell", "Bildirimler"),
            ("shared", "/settings/shared", "lock", "Ortak değişkenler"),
            ("registries", "/settings/registries", "box", "İmaj depoları"),
            ("backup-target", "/settings/backup-target", "db", "Yedek hedefi"),
            ("trash", "/settings/trash", "trash", "Çöp kutusu"),
            ("tokens", "/tokens", "lock", "API anahtarları"),
        ],
    ),
    (
        "Sunucu",
        &[
            ("server", "/server", "server", "Sunucu"),
            ("host", "/host", "box", "Konteynerler"),
            ("access", "/access", "globe", "Ziyaretçiler"),
            ("status", "/status", "pulse", "Motor sağlığı"),
            ("audit", "/audit", "check", "İşlem geçmişi"),
        ],
    ),
    (
        "Coolify'dan taşıma",
        &[
            ("move", "/move", "deploy", "Taşıma"),
            ("coolify", "/coolify", "db", "Coolify kayıtları"),
            ("verify", "/verify", "check", "Taşıma kontrolü"),
            ("import", "/import", "import", "İçe aktar"),
        ],
    ),
];

pub fn nav(active: &str) -> String {
    let mut out = String::from("<nav aria-label=\"Ana menü\">");
    for (title, entries) in NAV {
        let _ = write!(out, "<div class=\"ng\"><p>{title}</p>");
        for (key, href, picture, label) in entries {
            let on = if *key == active { " class=\"on\" aria-current=\"page\"" } else { "" };
            let _ = write!(out, "<a href=\"{href}\"{on}>{}<span>{label}</span></a>", icon(picture));
        }
        out.push_str("</div>");
    }
    out.push_str("</nav>");
    out
}

/// Steps with an address are links; the last one is where the reader is.
pub fn crumbs(steps: &[(Option<String>, String)]) -> String {
    let mut out = String::from("<nav class=\"crumbs\" aria-label=\"Konum\">");
    for (index, (href, text)) in steps.iter().enumerate() {
        if index > 0 {
            out.push_str("<span>/</span>");
        }
        match href {
            Some(href) => {
                let _ = write!(out, "<a href=\"{}\">{}</a>", esc(href), esc(text));
            }
            None => {
                let _ = write!(out, "<span aria-current=\"page\">{}</span>", esc(text));
            }
        }
    }
    out.push_str("</nav>");
    out
}

/// A state as a coloured dot and a word; `class` is one of `ok`, `warn`, `bad`, `mute`.
pub fn dot(class: &str, label: &str) -> String {
    format!("<span class=\"state {class}\">{}</span>", esc(label))
}

/// Class and Turkish word of a Coolify status such as `running:healthy`.
pub fn status_look(status: &str) -> (&'static str, String) {
    let (word, health) = status.split_once(':').unwrap_or((status, ""));
    match (word, health) {
        ("running", "unhealthy") => ("bad", "Çalışıyor, sağlıksız".into()),
        ("running", _) => ("ok", "Çalışıyor".into()),
        ("restarting", _) => ("warn", "Yeniden başlıyor".into()),
        ("starting", _) => ("warn", "Başlıyor".into()),
        ("degraded", _) => ("warn", "Bir kısmı çalışıyor".into()),
        ("exited" | "stopped", _) => ("mute", "Durmuş".into()),
        ("", _) => ("mute", "Bilinmiyor".into()),
        _ => ("warn", status.to_owned()),
    }
}

/// Tabs or a side menu: address, label, whether it is open.
pub fn links(class: &str, label: &str, entries: &[(String, &str, bool)]) -> String {
    let mut out = format!("<nav class=\"{class}\" aria-label=\"{label}\">");
    for (href, text, on) in entries {
        let on = if *on { " class=\"on\" aria-current=\"page\"" } else { "" };
        let _ = write!(out, "<a{on} href=\"{}\">{text}</a>", esc(href));
    }
    out.push_str("</nav>");
    out
}

/// A button that opens a dialog. `id` is a literal or an index made by the caller; `face` is the
/// button's HTML, `class` its look (`primary`, `danger` or empty).
pub fn dialog(id: &str, class: &str, face: &str, title: &str, html: &str) -> String {
    format!(
        "<button type=\"button\" class=\"{class}\" popovertarget=\"{id}\">{face}</button>\
         <div popover id=\"{id}\" class=\"dialog\" role=\"dialog\" aria-label=\"{0}\">\
         <h2>{0}</h2>{html}<button type=\"button\" class=\"quiet\" popovertarget=\"{id}\" \
         popovertargetaction=\"hide\">Vazgeç</button></div>",
        esc(title)
    )
}

/// A titled box. An empty hint is left out.
pub fn card(title: &str, hint: &str, html: &str) -> String {
    let hint =
        if hint.is_empty() { String::new() } else { format!("<p class=\"hint\">{hint}</p>") };
    format!("<section class=\"sec\"><h2>{title}</h2>{hint}{html}</section>")
}

/// Label and value pairs; values are HTML.
pub fn facts(rows: &[(&str, String)]) -> String {
    let mut out = String::from("<dl class=\"facts\">");
    for (label, html) in rows {
        let _ = write!(out, "<div><dt>{label}</dt><dd>{html}</dd></div>");
    }
    out.push_str("</dl>");
    out
}

pub fn empty(text: &str) -> String {
    format!("<p class=\"empty\">{}</p>", esc(text))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_comes_from_outside_is_escaped_and_one_entry_is_marked() {
        let steps = [(Some("/a?\"".to_owned()), "<b>".to_owned()), (None, "<i>".to_owned())];
        let html = crumbs(&steps);
        assert!(html.contains("href=\"/a?&quot;\"") && html.contains("&lt;b&gt;"));
        assert!(!html.contains("<i>"));
        assert!(!dialog("d", "", "x", "<i>", "").contains("<i>"));
        assert_eq!(nav("server").matches("aria-current").count(), 1);
        assert_eq!(status_look("running:unhealthy").0, "bad");
        assert_eq!(status_look("running").0, "ok");
        assert_eq!(status_look("exited:unhealthy").0, "mute");
    }
}
