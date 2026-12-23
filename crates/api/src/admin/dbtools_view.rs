// SPDX-License-Identifier: FSL-1.1-ALv2
//! The HTML of `dbtools`: the cards on a database's general tab.

use super::host::megabytes;
use super::ops_view::{confirm_input, form};
use super::pages::esc;
use super::ui::{card, dialog, dot, facts};
use contract::dbjobs::Stats;
use contract::model::Database;
use std::fmt::Write;
use std::net::{IpAddr, SocketAddr};

const HIDDEN: &str = "••••••";

pub struct General<'a> {
    pub id: &'a str,
    pub database: &'a Database,
    pub apps: &'a [String],
    /// Linked applications that still have the old password.
    pub stale: &'a [String],
    pub rotation: Option<(&'a str, Option<&'a str>)>,
    pub vpn: Option<IpAddr>,
    /// Asked for (the spec).
    pub vpn_port: Option<u16>,
    /// Published by the running container.
    pub published: Option<u16>,
    /// `None`: not running. `Some(None)`: no answer in time.
    pub figures: Option<&'a Option<Result<Stats, String>>>,
    pub admin: bool,
    pub deploy: bool,
}

fn mono(text: &str) -> String {
    format!("<span class=\"mono\">{}</span>", esc(text))
}

/// The address a client on the operator's computer uses.
fn vpn_url(database: &Database, vpn: (IpAddr, u16), password: &str) -> String {
    let address = SocketAddr::new(vpn.0, vpn.1).to_string();
    // `url` writes host and port; the published port replaces the database's own.
    database.url("\u{0}", password).replace(&format!("\u{0}:{}", database.port()), &address)
}

fn size(bytes: i64) -> String {
    let bytes = bytes.unsigned_abs();
    if bytes < 1 << 20 { format!("{} KB", bytes.div_ceil(1024)) } else { megabytes(bytes) }
}

fn connection(csrf: &str, shown: &General) -> String {
    let General { id, database, apps, .. } = *shown;
    let (user, name) = database.account();
    let linked = apps
        .iter()
        .map(|app| {
            format!("<a class=\"mono\" href=\"/workloads/{0}?tab=environment\">{0}</a>", esc(app))
        })
        .collect::<Vec<_>>()
        .join(", ");
    let mut rows = vec![
        ("Sunucu adı", mono(id)),
        ("Port", database.port().to_string()),
        ("Veritabanı adı", mono(name)),
        ("Kullanıcı", mono(user)),
        ("Bağlantı adresi", mono(&database.url(id, HIDDEN))),
    ];
    if let Some(vpn) = shown.vpn.zip(shown.published) {
        rows.push(("VPN adresi", mono(&vpn_url(database, vpn, HIDDEN))));
    }
    rows.push(("Bağlı uygulamalar", if linked.is_empty() { "Yok".to_owned() } else { linked }));
    let mut out = facts(&rows);
    if shown.admin {
        out.push_str(&form(
            csrf,
            &format!("/workloads/{}/database/reveal", esc(id)),
            "<button>Parolayı ve adresi göster</button>",
        ));
    }
    card(
        "Bağlantı bilgileri",
        "Sunucu adıyla yalnız bağlı uygulamalar erişebilir. Bağlamak için uygulamanın Ortam \
         değişkenleri sekmesini kullan.",
        &out,
    )
}

fn password(csrf: &str, shown: &General) -> String {
    let id = shown.id;
    let mut out = String::new();
    match shown.rotation {
        Some(("queued" | "running", _)) => out.push_str(&dot("warn", "Parola değiştiriliyor")),
        Some(("failed", error)) => {
            let why = esc(error.unwrap_or("?"));
            let _ = write!(out, "<p class=\"bad\">Son parola değişikliği olmadı: {why}</p>");
        }
        Some(_) => out.push_str(&dot("ok", "Parola değiştirildi")),
        None => {}
    }
    if !shown.stale.is_empty() {
        out.push_str(
            "<p class=\"bad\">Bu uygulamalar hâlâ eski parolayı kullanıyor ve bağlanamaz. \
             Yeniden başlat:</p><ul class=\"rows\">",
        );
        for app in shown.stale {
            let restart = if shown.deploy {
                form(
                    csrf,
                    &format!("/workloads/{}/actions/restart", esc(app)),
                    "<button class=\"primary\">Yeniden başlat</button>",
                )
            } else {
                String::new()
            };
            let _ = write!(
                out,
                "<li><a class=\"mono grow\" href=\"/workloads/{0}\">{0}</a>{restart}</li>",
                esc(app)
            );
        }
        out.push_str("</ul>");
    }
    if shown.admin {
        let apps = if shown.apps.is_empty() {
            "Bağlı uygulama yok.".to_owned()
        } else {
            format!(
                "Bağlı uygulamalar ({}) yeniden başlatılana kadar veritabanına bağlanamaz; \
                 düğmesi burada çıkacak.",
                esc(&shown.apps.join(", "))
            )
        };
        let managed = if id.starts_with("dv-") {
            "<p class=\"bad\">Bu veritabanını DeployVera paneli yönetiyor olabilir: panel eski \
             parolayı göstermeye devam eder.</p>"
        } else {
            ""
        };
        let restart = match database_restarts(shown.database) {
            true => " Veritabanı birkaç saniye kapanıp açılır.",
            false => "",
        };
        let inner =
            format!("{}<button class=\"danger\">Parolayı değiştir</button>", confirm_input(id));
        out.push_str(&dialog(
            "rotate",
            "",
            "Parolayı değiştir",
            "Yeni parola üretilsin mi?",
            &format!(
                "<p>Eski parola hemen geçersiz olur. {apps} Parolayı elle kopyaladığın her yeri \
                 de güncellemen gerekir.{restart}</p>{managed}{}",
                form(csrf, &format!("/workloads/{}/database/rotate", esc(id)), &inner)
            ),
        ));
    }
    if out.is_empty() { out } else { card("Parola", "", &out) }
}

fn database_restarts(database: &Database) -> bool {
    database.engine != contract::model::DatabaseEngine::Postgres
}

fn vpn(csrf: &str, shown: &General) -> String {
    let id = shown.id;
    if !shown.admin
        || (shown.vpn.is_none() && shown.vpn_port.is_none() && shown.published.is_none())
    {
        return String::new();
    }
    let on = shown.vpn_port.is_some();
    let (value, label, title) = if on {
        ("off", "VPN erişimini kapat", "VPN erişimi kapatılsın mı?")
    } else {
        ("on", "VPN üzerinden bağlan", "VPN erişimi açılsın mı?")
    };
    let inner = format!(
        "<input type=\"hidden\" name=\"on\" value=\"{value}\">{}<button class=\"primary\">{label}</button>",
        confirm_input(id)
    );
    let button = dialog(
        "vpn",
        "",
        label,
        title,
        &format!(
            "<p>Veritabanı yeniden oluşturulur: birkaç saniye kesinti olur ve bağlı uygulamalar \
             o sırada hata alır.</p>{}",
            form(csrf, &format!("/workloads/{}/database/vpn", esc(id)), &inner)
        ),
    );
    // What the running container does, not only what was asked for.
    let at = shown.published.map(|port| match shown.vpn {
        Some(address) => mono(&SocketAddr::new(address, port).to_string()),
        None => port.to_string(),
    });
    let state = match (at, shown.vpn_port) {
        (Some(at), Some(port)) if shown.published == Some(port) => {
            format!("{} {at}", dot("ok", "Açık"))
        }
        (Some(at), Some(_)) => format!("{} {at}", dot("warn", "Yeni porta geçiyor, eskisi açık")),
        (Some(at), None) => {
            format!("{} {at}", dot("warn", "Kapatılıyor: şu an hâlâ açık. Sayfayı yenile"))
        }
        (None, Some(_)) => dot(
            "warn",
            "İstendi ama henüz açık değil. Birkaç saniye sonra yenile; öyle kalırsa VPN adresi \
             sunucuda yok demektir",
        ),
        (None, None) => dot("mute", "Kapalı"),
    };
    card(
        "Bilgisayarından bağlan",
        "İnternete açık bir kapı değildir: yalnız VPN'e bağlıyken çalışır. Açınca adres ve port \
         yukarıda görünür.",
        &format!("<div class=\"acts\">{state}{button}</div>"),
    )
}

fn figures(shown: &General) -> String {
    let out = match shown.figures {
        None => return String::new(),
        Some(None) => {
            "<p class=\"empty\">Şu an ölçülemedi. Sayfayı yenileyip tekrar dene.</p>".to_owned()
        }
        Some(Some(Err(why))) => format!("<p class=\"bad\">Ölçülemedi: {}</p>", esc(why)),
        Some(Some(Ok(stats))) => {
            let unknown = || "bilinmiyor".to_owned();
            let connections = match (stats.connections, stats.max_connections) {
                (Some(used), Some(max)) => format!("{used} / en çok {max}"),
                _ => unknown(),
            };
            let mut out = facts(&[
                ("Diskte kapladığı", stats.bytes.map_or_else(unknown, size)),
                ("Açık bağlantı", connections),
                ("Sürüm", esc(&stats.version)),
            ]);
            if !stats.tables.is_empty() {
                out.push_str("<h3>En büyük tablolar</h3><ul class=\"rows\">");
                for (name, bytes) in &stats.tables {
                    let _ = write!(
                        out,
                        "<li><span class=\"mono grow\">{}</span><small>{}</small></li>",
                        esc(name),
                        size(*bytes)
                    );
                }
                out.push_str("</ul>");
            }
            out
        }
    };
    card("Durum", "", &out)
}

pub fn general(csrf: &str, shown: &General) -> String {
    [connection(csrf, shown), password(csrf, shown), vpn(csrf, shown), figures(shown)].concat()
}

/// The answer of "göster": never stored by a browser (`Cache-Control: no-store`).
pub fn revealed(
    id: &str,
    database: &Database,
    password: &str,
    vpn: Option<(IpAddr, u16)>,
) -> String {
    let field = |label: &str, value: &str| {
        format!(
            "<label>{label}<span class=\"d5vt-copy\"><input readonly data-copy value=\"{}\"></span></label>",
            esc(value)
        )
    };
    let mut out = field("Parola", password);
    out.push_str(&field("Uygulamaların kullandığı adres", &database.url(id, password)));
    if let Some(vpn) = vpn {
        out.push_str(&field("Bilgisayarından (VPN açıkken)", &vpn_url(database, vpn, password)));
    }
    let back = format!("<p><a href=\"/workloads/{0}\">&larr; {0}</a></p>", esc(id));
    format!(
        "{back}<h1>Bağlantı parolası</h1>{}<script src=\"/static/copy.js\" defer></script>",
        card("Gizli bilgiler", "Bu sayfayı kimseyle paylaşma. Kapatınca tekrar gizlenir.", &out)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use contract::model::DatabaseEngine;

    #[test]
    fn the_page_hides_the_password_and_only_admins_get_buttons() {
        for engine in DatabaseEngine::ALL {
            let database = Database { engine, version: engine.versions()[0].to_owned() };
            let vpn: IpAddr = "100.64.0.1".parse().unwrap();
            let url = vpn_url(&database, (vpn, 20001), "pw");
            assert!(url.contains(":pw@100.64.0.1:20001/"), "{url}");
            let mut shown = General {
                id: "db",
                database: &database,
                apps: &[],
                stale: &[],
                rotation: None,
                vpn: Some(vpn),
                vpn_port: None,
                published: None,
                figures: None,
                admin: false,
                deploy: false,
            };
            let html = general("tok", &shown);
            assert!(html.contains(HIDDEN) && !html.contains("<form"), "{html}");
            shown.admin = true;
            let html = general("tok", &shown);
            for action in ["reveal", "rotate", "vpn"] {
                assert!(html.contains(&format!("/workloads/db/database/{action}")), "{action}");
            }
            shown.vpn = None;
            assert!(!general("tok", &shown).contains("/database/vpn"), "unset: hidden");
        }
    }

    #[test]
    fn what_the_database_says_is_escaped() {
        let database = Database { engine: DatabaseEngine::Postgres, version: "18".into() };
        let stats = Stats {
            version: "<b>".into(),
            tables: vec![("<script>".into(), 1)],
            ..Stats::default()
        };
        let figures_of = Some(Ok(stats));
        let html = figures(&General {
            id: "db",
            database: &database,
            apps: &[],
            stale: &[],
            rotation: None,
            vpn: None,
            vpn_port: None,
            published: None,
            figures: Some(&figures_of),
            admin: false,
            deploy: false,
        });
        assert!(!html.contains("<script>") && !html.contains("<b>"), "{html}");
    }
}
