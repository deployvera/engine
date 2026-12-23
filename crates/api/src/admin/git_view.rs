// SPDX-License-Identifier: FSL-1.1-ALv2
//! The Git tab of a workload: how the engine reads its repository, and deploy on push. A stored
//! key or token is never drawn; a new hook secret is drawn on one page, once.

use super::appinfo::when;
use super::ops_view::{Can, form};
use super::pages::{esc, without_userinfo};
use super::ui::{card, crumbs, dialog, dot, empty, facts, icon};
use crate::git::View;
use builder::{Branches, RemoteError};
use contract::git::{Kind, fingerprint};
use contract::push::{Received, Settings};
use std::fmt::Write;

/// Copy buttons and the branch list; every page works without it.
pub(super) const SCRIPT: &str = "<script src=\"/static/git.js\" defer></script>";

pub(super) const NO_SEALING: &str = "<p class=\"flash wrong\">Sunucuda şifreleme anahtarı kurulu değil. Gizli \
    bilgiler yalnız şifreli saklandığı için burada henüz bir şey kaydedilemez. Önce kurulum \
    belgesinin 21. adımını tamamla (ENGINE_SECRET_KEY_FILE).</p>";

/// Text with a copy button; the button appears only when the script runs.
fn copyable(id: &str, label: &str, text: &str) -> String {
    let rows = if text.len() > 60 { 3 } else { 2 };
    format!(
        "<div class=\"d5git-copy\"><label for=\"{id}\">{label}</label>\
         <textarea id=\"{id}\" class=\"code\" rows=\"{rows}\" readonly spellcheck=\"false\">{}</textarea>\
         <button type=\"button\" data-copy=\"{id}\" hidden>Kopyala</button></div>",
        esc(text)
    )
}

/// `host:port` as people write it: without the usual port. Escaped.
fn shown(host: &str) -> String {
    let plain = host.strip_suffix(":443").or_else(|| host.strip_suffix(":22")).unwrap_or(host);
    esc(plain)
}

/// Steps per forge; the one of `host` is open.
fn steps(host: &str, all: [(&str, &str); 3]) -> String {
    let forge = match host {
        host if host.starts_with("github.") => "GitHub",
        host if host.starts_with("gitlab.") => "GitLab",
        _ => "Gitea / Forgejo",
    };
    all.into_iter()
        .map(|(name, items)| {
            let open = if name == forge { " open" } else { "" };
            format!(
                "<details class=\"d5git-steps\"{open}><summary>{name}: nasıl yapılır?</summary>\
                 <ol>{items}</ol></details>"
            )
        })
        .collect()
}

fn key_steps(host: &str) -> String {
    steps(
        host,
        [
            (
                "GitHub",
                "<li>Depoyu aç, <b>Settings</b> &gt; <b>Deploy keys</b> &gt; <b>Add deploy key</b>.</li>\
                 <li>Anahtarı <b>Key</b> alanına yapıştır, bir başlık yaz.</li>\
                 <li><b>Allow write access</b> kapalı kalsın, kaydet.</li>",
            ),
            (
                "GitLab",
                "<li>Projeyi aç, <b>Settings</b> &gt; <b>Repository</b> &gt; <b>Deploy keys</b> &gt; \
                 <b>Add new key</b>.</li>\
                 <li>Anahtarı <b>Key</b> alanına yapıştır, bir başlık yaz.</li>\
                 <li>Yazma izni verme, kaydet.</li>",
            ),
            (
                "Gitea / Forgejo",
                "<li>Depo ayarlarında <b>Deploy Keys</b> bölümünü aç.</li>\
                 <li>Yeni anahtar ekle, anahtarı yapıştır, bir başlık yaz.</li>\
                 <li>Yazma izni verme, kaydet.</li>",
            ),
        ],
    )
}

fn hook_steps(host: &str) -> String {
    steps(
        host,
        [
            (
                "GitHub",
                "<li>Depoyu aç, <b>Settings</b> &gt; <b>Webhooks</b> &gt; <b>Add webhook</b>.</li>\
                 <li><b>Payload URL</b>: adresi yapıştır.</li>\
                 <li><b>Content type</b>: application/json seç.</li>\
                 <li><b>Secret</b>: gizli anahtarı yapıştır, <b>Add webhook</b> düğmesine bas.</li>",
            ),
            (
                "GitLab",
                "<li>Projeyi aç, <b>Settings</b> &gt; <b>Webhooks</b> &gt; <b>Add new webhook</b>.</li>\
                 <li><b>URL</b>: adresi yapıştır.</li>\
                 <li><b>Secret token</b>: gizli anahtarı yapıştır. GitLab'ın kendi ürettiği \
                 <b>signing token</b> burada çalışmaz.</li>\
                 <li><b>Push events</b> işaretli olsun, kaydet.</li>",
            ),
            (
                "Gitea / Forgejo",
                "<li>Depo ayarlarında <b>Webhooks</b> &gt; <b>Add Webhook</b>, türü Gitea veya \
                 Forgejo seç.</li>\
                 <li><b>Target URL</b>: adresi yapıştır, <b>POST Content Type</b> \
                 application/json olsun.</li>\
                 <li><b>Secret</b>: gizli anahtarı yapıştır, kaydet.</li>",
            ),
        ],
    )
}

/// Shown while a rollback holds pushes back.
pub fn banner(csrf: &str, can: Can, id: &str, push: Option<&Settings>) -> String {
    let Some(since) = push.filter(|push| push.enabled).and_then(|push| push.paused_at.as_deref())
    else {
        return String::new();
    };
    let button = if can.write {
        let inner = "<button class=\"primary\">Devam ettir</button>";
        form(csrf, &format!("/workloads/{}/git/resume", esc(id)), inner)
    } else {
        String::new()
    };
    format!(
        "<div class=\"flash d5git-paused\" role=\"status\"><p><b>Otomatik yayın duraklatıldı.</b> \
         {} UTC'de önceki bir sürüme dönüldü. Eski sürüm yerinde kalsın diye depoya gönderilen \
         kod yayınlanmıyor. Devam ettirirsen bir sonraki gönderimde yeni sürüm yayınlanır.</p>{button}</div>",
        when(since)
    )
}

/// The whole tab. `branch` is the configured branch.
pub fn section(csrf: &str, can: Can, id: &str, branch: Option<&str>, view: &View) -> String {
    access(csrf, can, id, view) + &push(csrf, can, id, branch, view) + SCRIPT
}

fn access(csrf: &str, can: Can, id: &str, view: &View) -> String {
    let post =
        |verb: &str, inner: &str| form(csrf, &format!("/workloads/{}/git/{verb}", esc(id)), inner);
    let state = match (view.kind, view.ready()) {
        (_, true) => dot("ok", "Kayıtlı erişim var"),
        (Kind::Token, false) => dot("mute", "Erişim bilgisi yok, depo herkese açık olmalı"),
        (Kind::Ssh, false) if view.stored.public_key.is_none() => dot("bad", "Anahtar gerekiyor"),
        (Kind::Ssh, false) => dot("bad", "Sunucunun onaylanması gerekiyor"),
    };
    let address = format!("<span class=\"mono\">{}</span>", esc(&without_userinfo(&view.url)));
    let mut out = facts(&[("Depo", address), ("Erişim", state)]);
    if can.write {
        if !view.sealing {
            out.push_str(NO_SEALING);
        }
        out.push_str(&match view.kind {
            Kind::Token => token_fields(view, &post),
            Kind::Ssh => key_fields(view, &post),
        });
        let test = post("test", "<button>Bağlantıyı dene</button>");
        let _ = write!(out, "<div class=\"acts d5git-test\">{test}</div>");
    }
    card("Depo erişimi", "", &out)
}

fn token_fields(view: &View, post: &dyn Fn(&str, &str) -> String) -> String {
    let mut out = String::new();
    let host = shown(&view.host);
    if let Some(other) = view.stored.token_host.as_deref().filter(|other| *other != view.host) {
        let _ = write!(
            out,
            "<p class=\"flash wrong\">Kayıtlı erişim anahtarı {} için. Depo adresi değiştiği için \
             kullanılmıyor; yeni adresin anahtarını kaydet.</p>",
            shown(other)
        );
    }
    if view.sealing && !view.host.is_empty() {
        let fields = "<label>Erişim anahtarı (access token)\
             <input type=\"password\" name=\"token\" required maxlength=\"1000\" \
             autocomplete=\"off\" spellcheck=\"false\"></label><button class=\"primary\">Kaydet</button>";
        let _ = write!(
            out,
            "<p class=\"hint\">Depo özelse {host} hesabında yalnız bu depoyu okuyabilen bir \
             erişim anahtarı oluşturup buraya yapıştır. Şifreli saklanır, bir daha gösterilmez ve \
             yalnız {host} adresine gönderilir.</p>{}",
            post("token", fields)
        );
    }
    if view.stored.token_host.is_some() {
        out.push_str(&dialog(
            "git-token-remove",
            "quiet",
            "Erişim anahtarını sil",
            "Erişim anahtarını sil",
            &format!(
                "<p>Depo özelse bir sonraki yayın hata verir. Çalışan sürüm etkilenmez.</p>{}",
                post("token-remove", "<button class=\"danger\">Sil</button>")
            ),
        ));
    }
    out.push_str(
        "<p class=\"hint\">Erişim anahtarı yerine SSH anahtarı kullanmak istersen ayarlardaki depo \
         adresini <span class=\"mono\">git@sunucu:kullanici/depo.git</span> biçiminde yaz.</p>",
    );
    out
}

fn key_fields(view: &View, post: &dyn Fn(&str, &str) -> String) -> String {
    let Some(public) = &view.stored.public_key else {
        if !view.sealing {
            return String::new();
        }
        return format!(
            "<p class=\"hint\">Bu depo SSH ile okunuyor. Bir anahtar çifti oluşturulur: gizli \
             yarısı sunucuda şifreli kalır, açık yarısını deponun ayarlarına eklersin.</p>{}",
            post("key", "<button class=\"primary\">Anahtar oluştur</button>")
        );
    };
    let mut out = copyable("git-key", "Depoya eklenecek anahtar", public);
    out.push_str(&key_steps(&view.host));
    if !view.host_is_known() {
        out.push_str(&match view.confirmed_host_key().and_then(fingerprint) {
            Some(print) => format!(
                "<p class=\"hint\">Onaylı sunucu kimliği ({}): <span class=\"mono\">{}</span></p>{}",
                shown(&view.host),
                esc(&print),
                post("host-scan", "<button class=\"quiet\">Kimliği yeniden oku</button>")
            ),
            None => format!(
                "<p><b>Son adım:</b> {} sunucusunu tanımıyoruz. Kimliğini oku, doğru sunucu \
                 olduğunu görünce onayla.</p>{}",
                shown(&view.host),
                post("host-scan", "<button class=\"primary\">Sunucu kimliğini oku</button>")
            ),
        });
    }
    out.push_str("<div class=\"acts\">");
    if view.sealing {
        out.push_str(&dialog(
            "git-key-new",
            "quiet",
            "Anahtarı yenile",
            "Anahtarı yenile",
            &format!(
                "<p>Eski anahtar hemen silinir. Yenisini depoya ekleyene kadar yayınlar hata \
                 verir. Çalışan sürüm etkilenmez.</p>{}",
                post("key", "<button class=\"danger\">Yeni anahtar oluştur</button>")
            ),
        ));
    }
    out.push_str(&dialog(
        "git-key-remove",
        "quiet",
        "Anahtarı sil",
        "Anahtarı sil",
        &format!(
            "<p>Depo artık okunamaz ve bir sonraki yayın hata verir. Çalışan sürüm etkilenmez.</p>{}",
            post("key-remove", "<button class=\"danger\">Sil</button>")
        ),
    ));
    out.push_str("</div>");
    out
}

fn push(csrf: &str, can: Can, id: &str, branch: Option<&str>, view: &View) -> String {
    const TITLE: &str = "Otomatik yayın";
    const HINT: &str = "Depoya kod gönderilince uygulama kendiliğinden yayınlanır.";
    let post =
        |verb: &str, inner: &str| form(csrf, &format!("/workloads/{}/git/{verb}", esc(id)), inner);
    let on = view.push.as_ref().filter(|push| push.enabled);
    let Some(address) = &view.hook_url else {
        return card(
            TITLE,
            HINT,
            "<p>Bu özellik sunucuda kapalı. Açmak için kurulum belgesinin 23. adımını izle \
             (ENGINE_HOOK_LISTEN ve ENGINE_HOOK_URL).</p>",
        );
    };
    let Some(settings) = on else {
        let mut out = dot("mute", "Kapalı");
        if can.write && (view.sealing || view.push.is_some()) {
            let button = post("push-on", "<button class=\"primary\">Otomatik yayını aç</button>");
            let _ = write!(out, "<div class=\"acts d5git-test\">{button}</div>");
        } else if can.write {
            out.push_str(NO_SEALING);
        }
        return card(TITLE, HINT, &(out + &deliveries(id, &view.deliveries)));
    };
    let state = if settings.paused_at.is_some() {
        dot("warn", "Duraklatıldı")
    } else {
        dot("ok", "Açık")
    };
    let branch = branch.map_or_else(|| "deponun varsayılan dalı".to_owned(), esc);
    let mut out = facts(&[("Durum", state), ("Yayınlanan dal", branch)]);
    out.push_str(&copyable("git-hook", "Depoya eklenecek webhook adresi", address));
    out.push_str(&hook_steps(&view.host));
    if let Some(at) = &settings.last_refused_at {
        let _ = write!(
            out,
            "<p class=\"hint\">Yanlış gizli anahtarla gelen son istek: {} UTC. Bunu sen \
             gönderdiysen gizli anahtarı yenile ve depodaki webhook ayarına yapıştır.</p>",
            when(at)
        );
    }
    if can.write {
        let fields = format!(
            "<label>Yalnız bu yollar değişince yayınla (isteğe bağlı, her satıra bir yol)\
             <textarea name=\"paths\" class=\"code\" rows=\"3\" spellcheck=\"false\" \
             placeholder=\"apps/web/**\">{}</textarea></label><button>Kaydet</button>",
            esc(&settings.watch_paths.join("\n"))
        );
        let rotate = dialog(
            "git-hook-new",
            "",
            "Gizli anahtarı yenile",
            "Gizli anahtarı yenile",
            &format!(
                "<p>Eskisi hemen geçersiz olur. Yenisini depodaki webhook ayarına yapıştırana \
                 kadar gönderimler yayınlanmaz.</p>{}",
                post("rotate", "<button class=\"danger\">Yenile ve göster</button>")
            ),
        );
        let off = dialog(
            "push-off",
            "quiet",
            "Otomatik yayını kapat",
            "Otomatik yayın kapatılsın mı?",
            &format!(
                "<p>Depoya gönderdiğin kod artık kendiliğinden yayınlanmaz. Yeniden açarsan depoya \
                 yeni adresi ve anahtarı girmen gerekir.</p>{}",
                post("push-off", "<button class=\"danger\">Kapat</button>")
            ),
        );
        let _ = write!(
            out,
            "{}<div class=\"acts d5git-test\">{rotate}{off}</div>",
            post("paths", &fields)
        );
    }
    card(TITLE, HINT, &(out + &deliveries(id, &view.deliveries)))
}

/// Dot class and Turkish text of a delivery's result.
fn result_look(result: &str) -> (&'static str, &'static str) {
    match result {
        "deployed" => ("ok", "Yayınlandı"),
        "paused" => ("warn", "Yayınlanmadı: otomatik yayın duraklatılmıştı"),
        "stopped" => ("warn", "Yayınlanmadı: uygulama durdurulmuştu"),
        "not_json" => ("bad", "Okunamadı: webhook türü application/json olmalı"),
        "ping" => ("ok", "Bağlantı denemesi başarılı"),
        "tag" => ("mute", "Etiket gönderimi, yayınlanmaz"),
        "deleted" => ("mute", "Dal silindi, yayınlanmaz"),
        "other_branch" => ("mute", "Başka dal, yayınlanmaz"),
        "skip_marker" => ("mute", "Commit mesajında [skip ci] var"),
        "watch_paths" => ("mute", "İzlenen yollarda değişiklik yok"),
        "preview" => ("ok", "Önizleme sıraya alındı"),
        "preview_closed" => ("mute", "PR kapandı, önizlemesi kaldırıldı"),
        "preview_off" => ("mute", "Önizlemeler kapalı"),
        "preview_fork" => ("mute", "Başka depodan (fork) gelen PR, yayınlanmaz"),
        "preview_refused" => ("warn", "Önizleme açılamadı, nedeni Önizlemeler bölümünde"),
        "preview_stale" => ("mute", "Eski veya kapanmış PR olayı, bir şey yapılmadı"),
        "no_git" => ("mute", "Uygulamanın kaynağı git deposu değil"),
        _ => ("mute", "Kod gönderimi değil, yayınlanmaz"),
    }
}

fn deliveries(id: &str, rows: &[Received]) -> String {
    if rows.is_empty() {
        return "<h3>Son gönderimler</h3>".to_owned() + &empty("Henüz gönderim gelmedi.");
    }
    let mut out = String::from("<h3>Son gönderimler</h3><ul class=\"rows\">");
    for row in rows {
        let (class, word) = result_look(&row.result);
        let commit: String = row.commit.as_deref().unwrap_or("").chars().take(8).collect();
        let release = row.release.map(|number| {
            format!("<a href=\"/workloads/{}/releases/{number}\">Sürüm {number}</a>", esc(id))
        });
        let _ = write!(
            out,
            "<li><span>{} UTC</span><span class=\"grow\"><b>{}</b> <span class=\"mono\">{}</span>\
             </span>{}{}</li>",
            when(&row.received_at),
            esc(row.branch.as_deref().unwrap_or("")),
            esc(&commit),
            dot(class, word),
            release.unwrap_or_default()
        );
    }
    out + "</ul>"
}

/// The answer page of a button: where it belongs, one card, and the way back.
fn answer(id: &str, title: &str, html: &str) -> String {
    let at = format!("/workloads/{id}?tab=git");
    let trail = [
        (Some("/projects".to_owned()), "Projeler".to_owned()),
        (Some(at.clone()), id.to_owned()),
        (None, title.to_owned()),
    ];
    format!(
        "{}{}<p><a href=\"{}\">&larr; Git ayarlarına dön</a></p>{SCRIPT}",
        crumbs(&trail),
        card(title, "", html),
        esc(&at)
    )
}

pub fn secret_page(id: &str, host: &str, address: &str, secret: &str) -> String {
    let html = format!(
        "<p class=\"flash good\" role=\"status\">Otomatik yayın açık. Şimdi bu iki değeri depodaki \
         webhook ayarına yapıştır. Gizli anahtar yalnız bu sayfada, bir kez gösterilir.</p>{}{}{}",
        copyable("git-hook", "Webhook adresi", address),
        copyable("git-secret", "Gizli anahtar", secret),
        hook_steps(host)
    );
    answer(id, "Webhook bilgileri", &html)
}

pub fn host_page(csrf: &str, id: &str, host: &str, key: &str, print: &str) -> String {
    let inner = format!(
        "<input type=\"hidden\" name=\"host_key\" value=\"{}\">\
         <button class=\"primary\">Bu sunucuyu onayla</button>",
        esc(key)
    );
    let html = format!(
        "<p>{} şu kimliği gösterdi:</p>{}<p>Bu değeri git sunucusunun yöneticisinden veya kendi \
         belgesinden aldığın parmak iziyle karşılaştır. Aynıysa onayla. Farklıysa araya başka bir \
         sunucu girmiş olabilir, onaylama.</p>{}",
        shown(host),
        copyable("git-print", "Parmak izi", print),
        form(csrf, &format!("/workloads/{}/git/host-trust", esc(id)), &inner)
    );
    answer(id, "Sunucu kimliği", &html)
}

pub fn branches_page(id: &str, wanted: Option<&str>, found: &Branches) -> String {
    let count = found.names.len();
    let mut html = format!(
        "<p class=\"flash good\" role=\"status\">Bağlantı çalışıyor. {count} dal bulundu.</p>"
    );
    if let Some(wanted) = wanted.filter(|wanted| !found.names.iter().any(|name| name == wanted)) {
        let _ = write!(
            html,
            "<p class=\"flash wrong\">Ayarlardaki <b>{}</b> bu listede yok. Etiket veya commit \
             değilse dal adını düzelt.</p>",
            esc(wanted)
        );
    }
    html.push_str("<ul class=\"rows\">");
    for name in &found.names {
        let note =
            if found.default.as_ref() == Some(name) { " <small>varsayılan</small>" } else { "" };
        let _ = write!(html, "<li><span class=\"mono grow\">{}{note}</span></li>", esc(name));
    }
    answer(id, "Bağlantı denemesi", &(html + "</ul>"))
}

pub fn failure_page(id: &str, error: &RemoteError) -> String {
    let html = format!("<p class=\"flash wrong\" role=\"alert\">{}</p>", esc(&explain(error)));
    answer(id, "Bağlantı kurulamadı", &html)
}

/// What a git server's refusal means and what to do about it.
pub fn explain(error: &RemoteError) -> String {
    match error {
        RemoteError::Denied => {
            "Git sunucusu izin vermedi. Depo adresi yanlış ya da kayıtlı erişim bu depoyu okuyamıyor. \
             Adresi kontrol et, depo özelse anahtarı depoya eklediğinden emin ol."
        }
        RemoteError::NoKey => {
            "Bu depo SSH ile okunuyor ve henüz anahtarı yok. Uygulamanın Git sekmesinde anahtar \
             oluşturup depoya ekle."
        }
        RemoteError::HostKey => {
            "Sunucunun kimliği onaylı değil veya onayladığından farklı. Depo erişimi bölümünden \
             sunucu kimliğini yeniden oku."
        }
        RemoteError::Unreachable => "Git sunucusuna ulaşılamadı. Adresi kontrol et.",
        RemoteError::Timeout => "Git sunucusu 20 saniye içinde yanıt vermedi. Biraz sonra yeniden dene.",
        RemoteError::Refused(_) => {
            "Bu adres kullanılamaz. https://sunucu/kullanici/depo.git veya \
             git@sunucu:kullanici/depo.git biçiminde, internetten erişilebilen bir adres yaz."
        }
        RemoteError::Other => "Depo okunamadı. Adresin bir git deposuna ait olduğunu kontrol et.",
    }
    .to_owned()
}

/// The branch input with suggestions; `git.js` fills the list when the button is pressed.
/// `value` is escaped here. `id` is the workload whose access is used, empty for a new one.
pub fn branch_input(id: &str, list: &str, label: &str, value: &str) -> String {
    format!(
        "<label>{label}<br><input name=\"git_ref\" value=\"{}\" list=\"{list}\" maxlength=\"200\" \
         autocomplete=\"off\"></label><datalist id=\"{list}\"></datalist>\
         <button type=\"button\" class=\"quiet\" data-branches=\"{list}\" data-workload=\"{}\" hidden>\
         {} Dalları getir</button><small role=\"status\" id=\"{list}-state\"></small>{SCRIPT}",
        esc(value),
        esc(id),
        icon("restart")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use contract::git::Stored;

    const ALL: Can = Can { deploy: true, write: true };
    const READ: Can = Can { deploy: false, write: false };

    fn view(kind: Kind) -> View {
        View {
            url: "ssh://git@git.example.com/o/a.git".into(),
            kind,
            host: "git.example.com:22".into(),
            stored: Stored { public_key: None, host_key: None, token_host: None },
            push: None,
            deliveries: Vec::new(),
            hook_url: Some("https://hooks.example.com/hooks/app".into()),
            sealing: true,
        }
    }

    fn settings(paused: bool) -> Settings {
        Settings {
            enabled: true,
            watch_paths: vec!["a<b>/**".into()],
            paused_at: paused.then(|| "2026-12-23T10:00:00Z".to_owned()),
            last_refused_at: None,
        }
    }

    #[test]
    fn one_next_step_at_a_time_and_nothing_to_press_for_a_reader() {
        let mut ssh = view(Kind::Ssh);
        let html = section("c", ALL, "app", None, &ssh);
        assert!(html.contains("/git/key\"") && !html.contains("host-scan"), "{html}");
        ssh.stored.public_key = Some("ssh-ed25519 AAAA engine".into());
        let html = section("c", ALL, "app", None, &ssh);
        assert!(html.contains("ssh-ed25519 AAAA") && html.contains("/git/host-scan\""));
        assert!(!section("c", READ, "app", None, &ssh).contains("<form"));
    }

    #[test]
    fn without_a_key_file_nothing_secret_can_be_entered() {
        for kind in [Kind::Ssh, Kind::Token] {
            let bare = View { sealing: false, ..view(kind) };
            let html = section("c", ALL, "app", None, &bare);
            assert!(html.contains("ENGINE_SECRET_KEY_FILE"));
            for verb in ["key\"", "token\"", "push-on\""] {
                assert!(!html.contains(&format!("/git/{verb}")), "{verb}");
            }
        }
    }

    #[test]
    fn deploy_on_push_shows_its_state_and_escapes() {
        let mut on = view(Kind::Token);
        on.push = Some(settings(false));
        on.deliveries = vec![Received {
            branch: Some("<x>".into()),
            commit: Some("0123456789abcdef".into()),
            result: "deployed".into(),
            release: Some(7),
            received_at: "2026-12-23T10:00:00Z".into(),
        }];
        let html = section("c", ALL, "app", Some("main"), &on);
        assert!(html.contains("a&lt;b&gt;/**") && html.contains("&lt;x&gt;"));
        assert!(html.contains("releases/7") && html.contains("01234567<"));
        assert!(html.contains("/git/push-off\"") && html.contains("/git/rotate\""));
        let off = View { hook_url: None, ..view(Kind::Token) };
        assert!(section("c", ALL, "app", None, &off).contains("ENGINE_HOOK_LISTEN"));
        assert!(banner("c", ALL, "app", on.push.as_ref()).is_empty());
        let paused = settings(true);
        assert!(banner("c", ALL, "app", Some(&paused)).contains("/git/resume\""));
        assert!(!banner("c", READ, "app", Some(&paused)).contains("<form"));
    }
}
