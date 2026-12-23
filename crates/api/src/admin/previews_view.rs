// SPDX-License-Identifier: FSL-1.1-ALv2
//! "Önizlemeler" in the Git tab: the temporary copies made for open pull requests, their switch and
//! their variables, and the buttons behind them. What a pull request calls itself is text by a
//! stranger and is always escaped.

use super::appinfo::when;
use super::git_view::NO_SEALING;
use super::ops::Confirm;
use super::ops_routes::{finish, gate};
use super::ops_view::{Can, form};
use super::pages::esc;
use super::ui::{card, dialog, dot, empty};
use super::{Admin, Signed, not_found};
use crate::access::Scope;
use crate::error::ApiError;
use crate::previews::{self, Missing, SwitchBody, VariableBody, View};
use axum::Json;
use axum::extract::{Extension, Form, Path, State};
use axum::response::Response;
use contract::model::{EnvScope, valid_workload_id};
use contract::previews::{MAX_IDLE_DAYS, MAX_OPEN, MAX_PER_WORKLOAD, Preview};
use std::fmt::Write;

const TITLE: &str = "Önizlemeler";
const HINT: &str = "Açılan her çekme isteği (PR) için uygulamanın geçici bir kopyası kendi \
    adresinde yayınlanır. PR'a kod geldikçe yenilenir, PR kapanınca silinir.";

pub fn section(csrf: &str, can: Can, id: &str, view: &View) -> String {
    let post = |verb: &str, inner: &str| {
        form(csrf, &format!("/workloads/{}/previews/{verb}", esc(id)), inner)
    };
    let why = match view.missing {
        Some(Missing::Unfit) => return String::new(),
        Some(Missing::Domain) => {
            "Önizleme adresleri için bir alan adı ayarlanmamış. Kurulum belgesinin 24. adımını \
             tamamla (ENGINE_PREVIEW_DOMAIN)."
        }
        Some(Missing::Hook) => {
            "Sunucu depodan haber alamıyor. Önce kurulum belgesinin 23. adımını tamamla \
             (ENGINE_HOOK_LISTEN ve ENGINE_HOOK_URL)."
        }
        Some(Missing::Push) => {
            "Önce yukarıdan otomatik yayını aç. Önizlemeler aynı webhook'u kullanır."
        }
        None => "",
    };
    let mut out = String::new();
    if !why.is_empty() {
        let _ = write!(out, "<p>{why}</p>");
        if !view.previews.is_empty() {
            out.push_str(&list(can, &post, &view.previews));
        }
        return card(TITLE, HINT, &out);
    }
    if !view.enabled {
        out.push_str(&dot("mute", "Kapalı"));
        if can.write {
            let _ = write!(
                out,
                "<p class=\"hint\">Yalnız bu deponun kendi dallarından açılan PR'lar yayınlanır, \
                 başka hesaptaki kopyalardan (fork) gelenler yayınlanmaz. Önizleme uygulamanın \
                 değişkenlerini, veritabanlarını ve disklerini görmez.</p>\
                 <div class=\"acts d5git-test\">{}</div>",
                post("on", "<button class=\"primary\">Önizlemeleri aç</button>")
            );
        }
        return card(TITLE, HINT, &out);
    }
    let _ = write!(
        out,
        "{}<p class=\"hint\">Aynı anda bu uygulama için en çok {MAX_PER_WORKLOAD}, sunucuda en çok \
         {MAX_OPEN} önizleme açık kalır. {MAX_IDLE_DAYS} gün kod gelmeyen önizleme silinir.</p>\
         <details class=\"d5git-steps\"{}><summary>PR açtım, önizleme gelmedi</summary><ol>\
         <li>Depodaki webhook ayarında PR olayları da seçili olmalı. GitHub: \
         <b>Let me select individual events</b> altında <b>Pull requests</b> (<b>Pushes</b> da \
         seçili kalsın). GitLab: <b>Merge request events</b>. Gitea: <b>Custom Events</b> altında \
         <b>Pull Request</b> ve <b>Pull Request Synchronized</b>.</li>\
         <li>Yukarıdaki <b>Son gönderimler</b> listesinde PR'ın sonucu yazar.</li></ol></details>",
        dot("ok", "Açık"),
        if view.previews.is_empty() { " open" } else { "" }
    );
    out.push_str(&if view.previews.is_empty() {
        empty("Açık önizleme yok.")
    } else {
        list(can, &post, &view.previews)
    });
    out.push_str(&variables(can, &post, view));
    if can.write {
        let off = dialog(
            "previews-off",
            "quiet",
            "Önizlemeleri kapat",
            "Önizlemeler kapatılsın mı?",
            &format!(
                "<p>Açık önizlemelerin hepsi silinir ve adresleri çalışmaz. Uygulamanın kendisi \
                 etkilenmez.</p>{}",
                post("off", "<button class=\"danger\">Kapat ve sil</button>")
            ),
        );
        let _ = write!(out, "<div class=\"acts d5git-test\">{off}</div>");
    }
    card(TITLE, HINT, &out)
}

/// Dot class and Turkish text of a preview's state.
fn look(preview: &Preview) -> (&'static str, &'static str) {
    if preview.state == "refused" {
        return match preview.reason.as_deref() {
            Some("limit_workload") => ("warn", "Yayınlanmadı: bu uygulamanın önizleme sayısı dolu"),
            Some("limit_total") => ("warn", "Yayınlanmadı: sunucunun önizleme sayısı dolu"),
            Some("node_full") => ("warn", "Yayınlanmadı: sunucuda yeterli bellek kalmadı"),
            _ => ("warn", "Yayınlanmadı: adresi başka bir uygulama kullanıyor"),
        };
    }
    match preview.release.as_deref() {
        Some("live") => ("ok", "Çalışıyor"),
        Some("failed") => ("bad", "Yayın başarısız"),
        Some("queued") => ("warn", "Sırada"),
        Some("building" | "built" | "deploying") => ("warn", "Yayınlanıyor"),
        _ => ("mute", "Bilinmiyor"),
    }
}

fn list(can: Can, post: &dyn Fn(&str, &str) -> String, previews: &[Preview]) -> String {
    let mut out = String::from("<ul class=\"rows\">");
    for one in previews {
        let (class, word) = look(one);
        let host = one.host.as_deref().map(|host| {
            format!(
                "<br><a class=\"mono\" href=\"https://{0}\" target=\"_blank\" \
                 rel=\"noopener noreferrer\">{0}</a>",
                esc(host)
            )
        });
        let record = one
            .workload
            .as_deref()
            .map(|id| format!("<a href=\"/workloads/{}?tab=deployments\">Yayınları</a>", esc(id)));
        let remove = if can.write {
            let inner = format!(
                "<input type=\"hidden\" name=\"number\" value=\"{}\">\
                 <button class=\"danger\">Sil</button>",
                one.number
            );
            dialog(
                &format!("preview-{}", one.number),
                "quiet",
                "Sil",
                &format!("PR #{} önizlemesi silinsin mi?", one.number),
                &format!(
                    "<p>Adresi hemen çalışmaz olur. PR'a yeni kod gelse de geri gelmez; PR kapatılıp \
                     yeniden açılırsa yeniden yayınlanır.</p>{}",
                    post("remove", &inner)
                ),
            )
        } else {
            String::new()
        };
        let _ = write!(
            out,
            "<li><span class=\"grow\"><b>#{}</b> {}{}</span><span>Son kod: {} UTC</span>{}{}{remove}</li>",
            one.number,
            esc(&one.title),
            host.unwrap_or_default(),
            when(&one.pushed_at),
            dot(class, word),
            record.unwrap_or_default(),
        );
    }
    out + "</ul>"
}

fn variables(can: Can, post: &dyn Fn(&str, &str) -> String, view: &View) -> String {
    let mut out = String::from(
        "<h3>Önizleme değişkenleri</h3><p class=\"hint\">Uygulamanın kendi değişkenleri önizlemeye \
         geçmez. PR'daki kod buraya yazdığın her değeri okuyabilir; gerçek anahtar veya müşteri \
         verisine açılan bir adres yazma.</p>",
    );
    if !view.variables.is_empty() {
        out.push_str("<ul class=\"rows\">");
        for (key, scope) in &view.variables {
            let scope = match scope.as_str() {
                "runtime" => "çalışırken",
                "build" => "derlemede",
                _ => "derlemede ve çalışırken",
            };
            let remove = if can.write {
                let inner = format!(
                    "<input type=\"hidden\" name=\"key\" value=\"{}\">\
                     <button class=\"quiet\">Sil</button>",
                    esc(key)
                );
                post("env-remove", &inner)
            } else {
                String::new()
            };
            let _ = write!(
                out,
                "<li><span class=\"mono grow\">{}</span><small>{scope}</small>{remove}</li>",
                esc(key)
            );
        }
        out.push_str("</ul>");
    }
    if can.write && !view.sealing {
        out.push_str(NO_SEALING);
    } else if can.write {
        out.push_str(&post(
            "env",
            "<label>Ad<input name=\"key\" required maxlength=\"128\" autocomplete=\"off\" \
             spellcheck=\"false\"></label>\
             <label>Değer<input name=\"value\" type=\"password\" autocomplete=\"off\"></label>\
             <label>Nerede<select name=\"scope\"><option value=\"runtime\">Çalışırken</option>\
             <option value=\"build\">Derlemede</option><option value=\"both\">İkisinde de</option>\
             </select></label><button>Kaydet</button>",
        ));
    }
    out
}

/// On the page of a preview itself: where it belongs.
pub fn note(parent: &str, number: i64) -> String {
    format!(
        "<p class=\"note\">Bu, <a href=\"/workloads/{0}?tab=git\">{0}</a> uygulamasının PR #{number} \
         önizlemesi. Oradan yönetilir, burada yalnız kayıtlarına bakılır.</p>",
        esc(parent)
    )
}

/// No `Debug`: the value may be a secret.
#[derive(Default, serde::Deserialize)]
#[serde(default)]
pub struct PreviewForm {
    number: i64,
    key: String,
    value: String,
    scope: String,
}

/// `POST /workloads/{id}/previews/{verb}`.
pub async fn verb(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path((id, verb)): Path<(String, String)>,
    Form(form): Form<PreviewForm>,
) -> Response {
    if !["on", "off", "remove", "env", "env-remove"].contains(&verb.as_str())
        || !valid_workload_id(&id)
    {
        return not_found(&me);
    }
    let path = format!("/workloads/{id}/previews/{verb}");
    if let Err(response) = gate(&admin, &me, &id, Scope::Write, Confirm::NotNeeded, &path).await {
        return response;
    }
    let outcome = run(&admin, &id, &verb, form).await;
    finish(&admin, &me, &id, &path, outcome).await
}

async fn run(
    admin: &Admin,
    id: &str,
    verb: &str,
    form: PreviewForm,
) -> Result<&'static str, ApiError> {
    let state = State(admin.app.clone());
    let key = form.key.trim().to_owned();
    match verb {
        "on" | "off" => {
            let body = Json(SwitchBody { enabled: verb == "on" });
            previews::switch(state, Path(id.to_owned()), body).await?;
            Ok(if verb == "on" { "git_previews_on" } else { "git_previews_off" })
        }
        "remove" => previews::remove(state, Path((id.to_owned(), form.number)))
            .await
            .map(|_| "git_preview_removed"),
        "env" => {
            let scope = EnvScope::parse(&form.scope).unwrap_or_default();
            let body = Json(VariableBody { value: form.value, scope });
            previews::put_variable(state, Path((id.to_owned(), key)), body)
                .await
                .map(|_| "git_preview_env")
        }
        _ => previews::remove_variable(state, Path((id.to_owned(), key)))
            .await
            .map(|_| "git_preview_env_removed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAN: Can = Can { deploy: true, write: true };

    fn view(missing: Option<Missing>) -> View {
        View {
            missing,
            enabled: missing.is_none(),
            domain: Some("pr.example.com".into()),
            previews: vec![Preview {
                number: 7,
                title: "<img src=x onerror=alert(1)>".into(),
                state: "open".into(),
                reason: None,
                commit: None,
                pushed_at: "2026-01-02T03:04:05Z".into(),
                workload: Some("pull-preview-1".into()),
                host: Some("7-shop.pr.example.com".into()),
                release: Some("live".into()),
            }],
            variables: vec![("API_URL".into(), "both".into())],
            sealing: true,
        }
    }

    #[test]
    fn the_title_of_a_pull_request_is_text() {
        let html = section("t", CAN, "shop", &view(None));
        assert!(!html.contains("<img") && html.contains("&lt;img src=x"), "{html}");
        assert!(html.contains("https://7-shop.pr.example.com") && html.contains("API_URL"));
    }

    #[test]
    fn what_is_missing_is_said_and_no_button_that_would_fail_is_drawn() {
        for (missing, word) in [
            (Missing::Domain, "ENGINE_PREVIEW_DOMAIN"),
            (Missing::Hook, "ENGINE_HOOK_URL"),
            (Missing::Push, "otomatik yayını aç"),
        ] {
            let html = section("t", CAN, "shop", &view(Some(missing)));
            assert!(html.contains(word) && !html.contains("previews/on"), "{html}");
        }
        assert_eq!(section("t", CAN, "shop", &view(Some(Missing::Unfit))), "");
        let reader = Can { deploy: false, write: false };
        assert!(!section("t", reader, "shop", &view(None)).contains("<form"));
    }
}
