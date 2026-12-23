// SPDX-License-Identifier: FSL-1.1-ALv2
//! The backups of a managed database, or of a workload's volumes, on its page: schedule, list, restores, and the buttons.

use super::appinfo::when;
use super::ops;
use super::ops_view::{Can, confirm_input, form, release_look};
use super::pages::{csrf_field, esc};
use super::publish::follow_while;
use super::ui::{card, dialog, dot, empty};
use super::verify::{Finding, Severity};
use contract::backups::{Backup, Problem, RemoteCopy, Restore, Schedule};
use std::fmt::Write;

pub(super) fn size(bytes: i64) -> String {
    let bytes = bytes.unsigned_abs();
    if bytes < 1 << 20 {
        format!("{} KB", bytes.div_ceil(1024))
    } else {
        super::host::megabytes(bytes)
    }
}

fn count(engine: &str, items: i64) -> String {
    let word = match engine {
        "postgres" | "mysql" | "mariadb" => "tablo",
        "mongodb" => "koleksiyon",
        "volumes" => "dosya",
        _ => "anahtar",
    };
    format!("{items} {word}")
}

/// Time, trigger, size and duration, as far as they are known.
fn details(parts: &[Option<String>]) -> String {
    parts.iter().flatten().map(String::as_str).collect::<Vec<_>>().join(" \u{b7} ")
}

fn seconds(value: Option<f64>) -> Option<String> {
    value.map(|s| format!("{} saniye", s.ceil()))
}

fn schedule_card(
    csrf: &str,
    can: Can,
    base: &str,
    schedule: Option<&Schedule>,
    volumes: bool,
) -> String {
    let mut out = String::new();
    if volumes {
        out.push_str(
            "<p class=\"hint\">Kalıcı birimler tek bir arşive alınır. Uygulama çalışırken alınan \
             kopya tek bir ana ait değildir: tutarlı kopya için uygulamayı durdurup “Şimdi \
             yedekle” düğmesine bas.</p>",
        );
    }
    if can.write {
        let run = "<button class=\"primary\">Şimdi yedekle</button>";
        let (cron, keep) = schedule.map_or(("0 3 * * *", 7), |s| (s.cron.as_str(), s.keep));
        let fields = format!(
            "<label>Zaman (cron, UTC)<input name=\"cron\" value=\"{}\" required maxlength=\"100\" autocomplete=\"off\"></label>\
             <label>Saklanacak yedek sayısı<input name=\"keep\" value=\"{keep}\" required inputmode=\"numeric\" autocomplete=\"off\"></label>\
             <button class=\"primary\">Kaydet</button>",
            esc(cron)
        );
        let set = dialog(
            "backup-schedule",
            "",
            "Zamanla",
            "Otomatik yedek",
            &format!(
                "<p>Sayıyı aşan en eski yedekler, daha yeni bir sağlam yedek alındıktan sonra silinir.</p>{}",
                form(csrf, &format!("{base}/schedule"), &fields)
            ),
        );
        let off = if schedule.is_some() {
            let button = "<button class=\"danger\">Kaldır</button>";
            dialog(
                "backup-unschedule",
                "quiet",
                "Zamanlamayı kaldır",
                "Otomatik yedek kaldırılsın mı?",
                &format!(
                    "<p>Bundan sonra kendiliğinden yedek alınmaz. Eldeki yedekler durur.</p>{}",
                    form(csrf, &format!("{base}/unschedule"), button)
                ),
            )
        } else {
            String::new()
        };
        let _ = write!(
            out,
            "<div class=\"acts\">{}{set}{off}</div>",
            form(csrf, &format!("{base}/run"), run)
        );
    }
    out.push_str(&match schedule {
        None => dot("mute", "Otomatik yedek yok"),
        Some(s) if !s.enabled => dot("mute", "Otomatik yedek kapalı"),
        Some(s) => format!(
            "{} <code>{}</code> UTC, son {} yedek saklanır",
            dot("ok", "Otomatik yedek açık"),
            esc(&s.cron),
            s.keep
        ),
    });
    card("Yedekleme", "", &out)
}

fn good(backup: &Backup) -> bool {
    backup.status == "succeeded" && backup.removed_at.is_none()
}

/// Where the copy of a backup outside this server stands: class of the text and the text.
fn copy_line(copy: &RemoteCopy) -> (&'static str, String) {
    let why = copy.error.as_deref().unwrap_or("");
    let (class, text) = match copy.status.as_str() {
        "waiting" if copy.attempts > 0 => {
            ("bad", format!("Uzağa kopyalanamadı, yeniden denenecek: {why}"))
        }
        "waiting" => ("", "Uzağa kopyalanmayı bekliyor".into()),
        "uploading" => ("", "Uzağa kopyalanıyor".into()),
        "failed" => ("bad", format!("Uzağa kopyalanamadı: {why}")),
        "deleting" if copy.attempts > 0 => {
            ("bad", format!("Uzaktaki kopya silinemedi, yeniden denenecek: {why}"))
        }
        "deleting" => ("", "Uzaktaki kopya siliniyor".into()),
        "deleted" => ("", "Uzaktaki kopya silindi".into()),
        _ if !copy.here => ("", "Kopyası önceki yedek hedefinde".into()),
        _ if copy.fetching => ("", "Kovadan getiriliyor".into()),
        _ => match &copy.fetch_error {
            Some(error) => ("bad", error.clone()),
            None => ("ok", "Uzakta kopyası var".into()),
        },
    };
    (class, text)
}

/// Whether the state of a copy changes soon, so that the page keeps looking.
fn moving(copy: &RemoteCopy) -> bool {
    copy.fetching
        || copy.status == "uploading"
        || (copy.attempts == 0 && ["waiting", "deleting"].contains(&copy.status.as_str()))
}

/// The button that queues a copy, when there is something to copy and somewhere to put it.
fn copy_button(csrf: &str, base: &str, backup: &Backup) -> String {
    let label = match &backup.copy {
        None => "Uzağa kopyala",
        Some(copy) => match copy.status.as_str() {
            "failed" => "Yeniden dene",
            "waiting" if copy.attempts > 0 => "Yeniden dene",
            "deleted" => "Uzağa kopyala",
            "copied" if !copy.here => "Uzağa kopyala",
            _ => return String::new(),
        },
    };
    let button = format!("<button class=\"quiet\">{label}</button>");
    form(csrf, &format!("{base}/{}/copy", backup.id), &button)
}

/// When the last good backup was made, and what is wrong with the schedule.
fn last_good(shown: &Shown) -> String {
    let found =
        shown.backups.iter().find(|b| good(b) && b.trigger != "upload" && !b.earlier_workload);
    let line = match found {
        Some(backup) => {
            let parts = details(&[
                Some(format!("{} UTC", when(&backup.requested_at))),
                backup.bytes.map(size),
                seconds(backup.seconds),
            ]);
            format!("{} {parts}", dot("ok", "Son başarılı yedek"))
        }
        None => dot("warn", "Henüz başarılı bir yedek yok"),
    };
    let warning = shown
        .problem
        .map(|p| format!("<p class=\"bad\" role=\"alert\">Dikkat, {}</p>", esc(&problem_text(p))))
        .unwrap_or_default();
    format!("<p>{line}</p>{warning}")
}

struct Tools {
    /// The only good backup of the database.
    last: bool,
    volumes: bool,
    /// A backup target is set.
    offsite: bool,
}

/// Download, restore into the same database, delete.
fn tools(csrf: &str, id: &str, base: &str, backup: &Backup, tools: &Tools) -> String {
    let action = |verb: &str| format!("{base}/{}/{verb}", backup.id);
    let number = backup.id;
    let (here, remote) = (good(backup), backup.copy.as_ref().is_some_and(RemoteCopy::usable));
    let mut out = form(csrf, &action("download"), "<button class=\"quiet\">İndir</button>");
    if here && tools.offsite {
        out.push_str(&copy_button(csrf, base, backup));
    }
    if !tools.volumes && !backup.earlier_workload {
        let inner = format!("{}<button class=\"danger\">Üstüne yükle</button>", confirm_input(id));
        out.push_str(&dialog(
            &format!("inplace-{number}"),
            "quiet",
            "Bu veritabanına yükle",
            &format!("{number} numaralı yedek bu veritabanının üstüne yüklensin mi?"),
            &format!(
                "<p>Şu anki verilerin yerine yedektekiler gelir. İş bitene kadar veritabanı ağdan \
                 ayrılır: uygulamalar bağlanamaz ve hata alır. Önce otomatik bir güvenlik yedeği \
                 alınır; o alınamazsa hiçbir şeye dokunulmaz.</p>{}",
                form(csrf, &action("inplace"), &inner)
            ),
        ));
    }
    let why = if backup.trigger == "safety" {
        "Bu bir güvenlik yedeği, yine de sil"
    } else {
        "Bu tek sağlam yedek, yine de sil"
    };
    let only = if tools.last && here {
        format!(
            "<label class=\"tick\"><input type=\"checkbox\" name=\"only\" value=\"yes\">{why}</label>"
        )
    } else {
        String::new()
    };
    let (copy, text) = match (here, remote) {
        (true, false) => ("", "Dosya geri getirilemez."),
        (true, true) => (
            "<label class=\"tick\"><input type=\"checkbox\" name=\"remote\" value=\"yes\">\
             Uzaktaki kopyayı da sil</label>",
            "Bu sunucudaki dosya silinir. Uzaktaki kopya durur ve oradan geri yüklenebilir; \
             kutuyu işaretlersen o da silinir ve yedek geri getirilemez.",
        ),
        (false, _) => (
            "<input type=\"hidden\" name=\"remote\" value=\"yes\">",
            "Bu yedek yalnız uzakta duruyor. Silinirse geri getirilemez.",
        ),
    };
    let inner = format!("{only}{copy}{}<button class=\"danger\">Sil</button>", confirm_input(id));
    out.push_str(&dialog(
        &format!("delete-{number}"),
        "quiet",
        "Sil",
        &format!("{number} numaralı yedek silinsin mi?"),
        &format!("<p>{text}</p>{}", form(csrf, &action("delete"), &inner)),
    ));
    out
}

/// A dump from outside, into a new database or over this one.
fn upload_card(csrf: &str, id: &str, base: &str) -> String {
    let body = format!(
        "<form method=\"post\" action=\"{base}/upload\" enctype=\"multipart/form-data\" class=\"ops-form\">{}\
         <p><label>Nereye<br><select name=\"target\"><option value=\"new\">Yeni bir veritabanına (güvenli)</option>\
         <option value=\"same\">Bu veritabanının üstüne</option></select></label></p>\
         <p><label>Yeni veritabanının adı (yeni seçtiysen)<input name=\"name\" maxlength=\"40\" autocomplete=\"off\"></label></p>\
         <p><label>Üstüne yüklüyorsan <b class=\"mono\">{}</b> yaz<input name=\"confirm\" autocomplete=\"off\"></label></p>\
         <p><label>Dosya<input type=\"file\" name=\"file\" required></label></p>\
         <p class=\"hint\">Üstüne yüklersen şu anki verilerin yerine dosyadakiler gelir ve iş bitene \
         kadar uygulamalar bağlanamaz; önce otomatik bir güvenlik yedeği alınır. PostgreSQL için en sorunsuzu <code>pg_dump -Fc</code>; düz .sql dosyasını \
         <code>--no-owner --no-acl</code> ile al. Yalnız güvendiğin bir kaynaktan dosya yükle.</p>\
         <button class=\"primary\">Yükle ve geri yükle</button></form>",
        csrf_field(csrf),
        esc(id)
    );
    card("Elindeki yedek dosyasını yükle", "", &body)
}

fn backup_row(
    csrf: &str,
    can: Can,
    id: &str,
    base: &str,
    backup: &Backup,
    extra: Option<Tools>,
) -> String {
    let (class, word) = if backup.removed_at.is_some() && backup.obtainable() {
        ("ok", "Yalnız uzakta".to_owned())
    } else if backup.removed_at.is_some() {
        ("mute", "Dosyası silindi".to_owned())
    } else {
        release_look(&backup.status)
    };
    let trigger = match backup.trigger.as_str() {
        "schedule" => "zamanlayıcı",
        "upload" => "yüklenen dosya",
        "safety" => "geri yükleme öncesi güvenlik yedeği",
        _ => "elle",
    };
    let line = details(&[
        Some(format!("{} UTC", when(&backup.requested_at))),
        Some(trigger.to_owned()),
        backup.bytes.map(size),
        backup
            .items
            .filter(|_| backup.trigger != "upload")
            .map(|items| count(&backup.engine, items)),
        seconds(backup.seconds),
        backup.earlier_workload.then(|| "aynı adlı eski veritabanının".to_owned()),
    ]);
    let note = backup.note.as_deref().map(|n| format!("<br><small>{}</small>", esc(n)));
    let error = backup.error.as_deref().map(|e| format!("<p class=\"bad\">{}</p>", esc(e)));
    let copy = backup.copy.as_ref().map(|copy| {
        let (class, text) = copy_line(copy);
        format!("<br><small class=\"{class}\">{}</small>", esc(&text))
    });
    let restore = if can.write && backup.obtainable() {
        let fields = "<label>Yeni veritabanının adı<input name=\"target\" required maxlength=\"40\" autocomplete=\"off\" spellcheck=\"false\"></label>";
        let (label, button, text) = if backup.engine == "volumes" {
            (
                "Yedeğin yükleneceği durdurulmuş iş yükü",
                "Boş birimlere geri yükle",
                "Hedef durdurulmuş olmalı, aynı adlı birimleri boş olmalı; dolu birimin üstüne \
                 yazılmaz. Bir iş yükü yalnızca bir kez hedef olabilir.",
            )
        } else {
            (
                "Yeni veritabanının adı",
                "Yeni veritabanına geri yükle",
                "Yeni bir veritabanı açılır ve yedek oraya yüklenir. Şu anki veritabanı değişmez.",
            )
        };
        let fields = fields.replace("Yeni veritabanının adı", label);
        let inner =
            format!("{fields}{}<button class=\"primary\">Geri yükle</button>", confirm_input(id));
        dialog(
            &format!("restore-{}", backup.id),
            "quiet",
            button,
            &format!("{} numaralı yedeği geri yükle", backup.id),
            &format!(
                "<p>{text}{}</p>{}",
                if good(backup) { "" } else { " Dosya önce kovadan getirilir." },
                form(csrf, &format!("{base}/{}/restore", backup.id), &inner)
            ),
        )
    } else {
        String::new()
    };
    let extra = extra
        .filter(|_| backup.obtainable())
        .map(|extra| tools(csrf, id, base, backup, &extra))
        .unwrap_or_default();
    format!(
        "<li>{}<span class=\"grow\"><b>{}</b> <small>{line}</small>{}{}{}</span>{restore}{extra}</li>",
        dot(class, &word),
        backup.id,
        note.unwrap_or_default(),
        copy.unwrap_or_default(),
        error.unwrap_or_default(),
    )
}

/// Moves the link of one of `apps` to the database this restore filled.
fn move_dialog(csrf: &str, id: &str, base: &str, restore: &Restore, apps: &[String]) -> String {
    let options: String = apps.iter().map(|app| format!("<option>{}</option>", esc(app))).collect();
    let inner = format!(
        "<input type=\"hidden\" name=\"target\" value=\"{}\">\
         <label>Uygulama<select name=\"app\">{options}</select></label>{}\
         <button class=\"primary\">Bağlantıyı taşı</button>",
        esc(&restore.target),
        confirm_input(id)
    );
    dialog(
        &format!("move-{}", restore.id),
        "quiet",
        "Bağlantıyı taşı",
        &format!("Uygulamayı {} veritabanına bağla", restore.target),
        &format!(
            "<p>Yedekten sonra eski veritabanına yazılanlar yenisinde yoktur. Değişiklik, uygulama yeniden başlatılınca geçerli olur.</p>{}",
            form(csrf, &format!("{base}/move"), &inner)
        ),
    )
}

/// What the section shows; `apps` are the applications linked to this database.
pub struct Shown<'a> {
    pub schedule: Option<&'a Schedule>,
    pub backups: &'a [Backup],
    pub restores: &'a [Restore],
    pub apps: &'a [String],
    /// The workload is no database: its volumes are backed up.
    pub volumes: bool,
    /// Download, delete, upload and restoring into the same database.
    pub admin: bool,
    pub problem: Option<&'a Problem>,
    /// A backup target is set.
    pub offsite: bool,
}

pub fn section(csrf: &str, can: Can, id: &str, shown: &Shown) -> String {
    let can = Can { write: can.write && !ops::is_automation(id), ..can };
    let base = format!("/workloads/{}/backups", esc(id));
    let admin = shown.admin && !ops::is_automation(id);
    let mut out = last_good(shown);
    out.push_str(&schedule_card(csrf, can, &base, shown.schedule, shown.volumes));
    let list = if shown.backups.is_empty() {
        empty("Henüz yedek yok.")
    } else {
        let own = |b: &Backup| good(b) && b.trigger != "upload" && !b.earlier_workload;
        let owned = shown.backups.iter().filter(|b| own(b)).count();
        let rows: String = shown
            .backups
            .iter()
            .map(|b| {
                let last = own(b) && owned == 1 || b.trigger == "safety";
                let tools =
                    admin.then_some(Tools { last, volumes: shown.volumes, offsite: shown.offsite });
                backup_row(csrf, can, id, &base, b, tools)
            })
            .collect();
        format!("<ul class=\"rows\">{rows}</ul>")
    };
    let under_way = |status: &str| matches!(status, "queued" | "running");
    let busy = shown.backups.iter().any(|b| under_way(&b.status))
        || shown.backups.iter().filter_map(|b| b.copy.as_ref()).any(moving)
        || shown.restores.iter().any(|r| under_way(&r.status));
    out.push_str(&follow_while(busy));
    let _ = write!(out, "<div data-follow=\"backups\">{}</div>", card("Yedekler", "", &list));
    if admin && !shown.volumes {
        out.push_str(&upload_card(csrf, id, &base));
    }
    if shown.restores.is_empty() {
        out.push_str("<div data-follow=\"restores\"></div>");
        return out;
    }
    let mut rows = String::from("<ul class=\"rows\">");
    for restore in shown.restores {
        let (class, word) = release_look(&restore.status);
        let error = restore.error.as_deref().map(|e| format!("<p class=\"bad\">{}</p>", esc(e)));
        let movable = can.write
            && !shown.volumes
            && restore.status == "succeeded"
            && restore.source == id
            && restore.target != id
            && !shown.apps.is_empty();
        let button =
            if movable { move_dialog(csrf, id, &base, restore, shown.apps) } else { String::new() };
        let line = details(&[
            Some(format!("{} UTC", when(&restore.requested_at))),
            seconds(restore.seconds),
        ]);
        let _ = write!(
            rows,
            "<li>{}<span class=\"grow\">{} ({} numaralı yedek) &rarr; <a href=\"/workloads/{target}\">{target}</a> \
             <small>{line}</small>{}</span>{button}</li>",
            dot(class, &word),
            esc(&restore.source),
            restore.backup,
            error.unwrap_or_default(),
            target = esc(&restore.target),
        );
    }
    rows.push_str("</ul>");
    let restores = card("Geri yüklemeler", "", &rows);
    let _ = write!(out, "<div data-follow=\"restores\">{restores}</div>");
    out
}

fn problem_text(problem: &Problem) -> String {
    if problem.kind == "detached" {
        let why = problem.error.as_deref().unwrap_or("?");
        return format!("geri yükleme yarıda kaldı, motor yeniden deniyor: {why}");
    }
    let good = problem.last_good_at.as_deref().map_or_else(
        || "sağlam yedek yok".to_owned(),
        |at| format!("son sağlam yedek {} UTC", when(at)),
    );
    if problem.kind == "failed" {
        format!("son yedek başarısız: {} ({good})", problem.error.as_deref().unwrap_or("?"))
    } else {
        format!("yedek gecikti ({good})")
    }
}

/// For the verification page.
pub fn findings(problems: &[Problem]) -> Vec<Finding> {
    problems
        .iter()
        .map(|problem| Finding {
            severity: Severity::High,
            resource: format!("iş yükü {}", problem.workload),
            link: format!("/workloads/{}?tab=backups", problem.workload),
            text: problem_text(problem),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buttons_need_write_and_a_file_and_everything_is_escaped() {
        let good = Backup {
            id: 7,
            status: "succeeded".into(),
            engine: "postgres".into(),
            bytes: Some(2048),
            note: Some("<b>".into()),
            ..Backup::default()
        };
        let removed = Backup { id: 6, removed_at: Some("x".into()), ..good.clone() };
        let failed = Backup {
            id: 5,
            status: "failed".into(),
            error: Some("<script>".into()),
            ..Backup::default()
        };
        let restore = Restore {
            id: 1,
            source: "db".into(),
            target: "db2".into(),
            status: "succeeded".into(),
            ..Restore::default()
        };
        let shown = Shown {
            schedule: None,
            backups: &[good, removed, failed],
            restores: &[restore],
            apps: &["shop".to_owned()],
            volumes: false,
            admin: false,
            problem: None,
            offsite: false,
        };
        let html = section("tok", Can { deploy: true, write: true }, "db", &shown);
        for needle in ["/backups/run", "/backups/schedule", "/backups/7/restore", "/backups/move"] {
            assert!(html.contains(needle), "{needle}");
        }
        assert!(!html.contains("/backups/6/restore") && !html.contains("/backups/5/restore"));
        assert!(html.contains("2 KB") && html.contains("<option>shop</option>"));
        assert!(!html.contains("<script>") && !html.contains("<b><"));
        let read = section("tok", Can { deploy: true, write: false }, "db", &shown);
        assert!(!read.contains("<form"));
    }

    #[test]
    fn only_an_admin_downloads_deletes_and_uploads_and_the_last_backup_asks_twice() {
        let one = Backup {
            id: 7,
            status: "succeeded".into(),
            engine: "postgres".into(),
            trigger: "manual".into(),
            ..Backup::default()
        };
        let failed =
            Problem { workload: "db".into(), kind: "stale", error: None, last_good_at: None };
        let mut shown = Shown {
            schedule: None,
            backups: &[one],
            restores: &[],
            apps: &[],
            volumes: false,
            admin: false,
            problem: Some(&failed),
            offsite: false,
        };
        let can = Can { deploy: true, write: true };
        let tools =
            ["/backups/7/download", "/backups/7/delete", "/backups/7/inplace", "/backups/upload"];
        let html = section("tok", can, "db", &shown);
        assert!(tools.iter().all(|t| !html.contains(t)) && html.contains("yedek gecikti"));
        shown.admin = true;
        let html = section("tok", can, "db", &shown);
        assert!(tools.iter().all(|t| html.contains(t)), "{html}");
        assert!(html.contains("name=\"only\"") && html.contains("Son başarılı yedek"));
    }

    #[test]
    fn a_volume_backup_says_it_is_not_one_moment_and_restores_into_a_stopped_workload() {
        let good = Backup {
            id: 3,
            status: "succeeded".into(),
            engine: "volumes".into(),
            items: Some(2),
            ..Backup::default()
        };
        let shown = Shown {
            schedule: None,
            backups: &[good],
            restores: &[],
            apps: &[],
            volumes: true,
            admin: false,
            problem: None,
            offsite: false,
        };
        let html = section("tok", Can { deploy: true, write: true }, "shop", &shown);
        assert!(html.contains("tek bir ana ait değildir") && html.contains("2 dosya"));
        assert!(html.contains("/backups/3/restore") && html.contains("durdurulmuş iş yükü"));
        assert!(!html.contains("veritabanı"), "{html}");
    }

    #[test]
    fn the_copy_of_a_backup_is_shown_and_a_backup_that_is_only_remote_stays_usable() {
        let copy = |status: &str, here: bool| {
            Some(RemoteCopy { status: status.into(), here, ..RemoteCopy::default() })
        };
        let one = Backup {
            id: 7,
            status: "succeeded".into(),
            engine: "postgres".into(),
            copy: copy("copied", true),
            ..Backup::default()
        };
        let page = |backup: Backup| {
            let shown = Shown {
                schedule: None,
                backups: &[backup],
                restores: &[],
                apps: &[],
                volumes: false,
                admin: true,
                problem: None,
                offsite: true,
            };
            section("tok", Can { deploy: true, write: true }, "db", &shown)
        };
        let html = page(one.clone());
        assert!(html.contains("Uzakta kopyası var") && html.contains("Uzaktaki kopyayı da sil"));
        assert!(!html.contains("/backups/7/copy"));
        let html = page(Backup { removed_at: Some("x".into()), ..one.clone() });
        assert!(html.contains("Yalnız uzakta") && html.contains("önce kovadan getirilir"));
        for verb in ["restore", "download", "inplace", "delete"] {
            assert!(html.contains(&format!("/backups/7/{verb}")), "{verb}");
        }
        assert!(html.contains("type=\"hidden\" name=\"remote\""));
        let gone =
            Backup { removed_at: Some("x".into()), copy: copy("copied", false), ..one.clone() };
        let html = page(gone);
        assert!(html.contains("önceki yedek hedefinde") && !html.contains("/backups/7/restore"));
        let error = Some("<script>".to_owned());
        let failed = RemoteCopy { status: "failed".into(), error, ..RemoteCopy::default() };
        let html = page(Backup { copy: Some(failed), ..one.clone() });
        assert!(html.contains("Yeniden dene") && html.contains("/backups/7/copy"));
        assert!(!html.contains("<script>"));
        assert!(page(Backup { copy: None, ..one }).contains("Uzağa kopyala"));
    }

    #[test]
    fn every_engine_counts_its_own_things() {
        let shown = ["postgres", "mysql", "mariadb", "mongodb", "redis", "valkey"];
        assert_eq!(
            shown.map(|engine| count(engine, 2)),
            ["2 tablo", "2 tablo", "2 tablo", "2 koleksiyon", "2 anahtar", "2 anahtar"]
        );
    }

    #[test]
    fn a_problem_names_the_error_and_the_last_good_backup() {
        let failed = Problem {
            workload: "db".into(),
            kind: "failed",
            error: Some("disk full".into()),
            last_good_at: None,
        };
        let stale = Problem { kind: "stale", error: None, ..failed.clone() };
        let found = findings(&[failed, stale]);
        assert!(found[0].text.contains("disk full") && found[0].text.contains("sağlam yedek yok"));
        assert!(found[1].text.contains("gecikti"));
        assert_eq!(found[1].link, "/workloads/db?tab=backups");
    }
}
