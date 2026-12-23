// SPDX-License-Identifier: FSL-1.1-ALv2
//! The operator's settings: notification channels ("Bildirimler") and shared variables ("Ortak
//! değişkenler"). Reading needs a signed-in token; every change needs the `admin` scope, so a
//! runtime token can reach none of it (and there is no `/v1` endpoint).

use super::ops::{self, Confirm};
use super::ops_routes::gate;
use super::ops_view::{confirm_input, form, scope_word};
use super::pages::{self, esc};
use super::ui::{card, dialog, dot, empty, icon};
use super::{Admin, Signed, failed, not_found, page};
use crate::access::{Scope, record};
use crate::error::ApiError;
use crate::releases;
use axum::extract::{Extension, Form, Path, Query, State};
use axum::http::Method;
use axum::response::{Html, IntoResponse, Redirect, Response};
use contract::model::{EnvScope, valid_workload_id};
use contract::notify::{self, Channel, EVENTS, Secrets};
use contract::shared::{self, Set};
use serde::Deserialize;
use std::collections::HashMap;
use std::fmt::Write;

const NOTIFY: &str = "/settings/notifications";
const SHARED: &str = "/settings/shared";
const KINDS: [(&str, &str); 5] = [
    ("discord", "Discord"),
    ("slack", "Slack"),
    ("telegram", "Telegram"),
    ("webhook", "Genel webhook"),
    ("email", "E-posta"),
];

#[derive(Deserialize)]
pub struct Done {
    pub(super) done: Option<String>,
}

pub(super) fn flash(done: &Done) -> String {
    done.done
        .as_deref()
        .and_then(ops::notice)
        .map(|text| format!("<p class=\"flash good\" role=\"status\">{text}</p>"))
        .unwrap_or_default()
}

/// Every change needs `admin`; a refusal is audited.
pub(super) async fn admin_only(admin: &Admin, me: &Signed, path: &str) -> Result<(), Response> {
    gate(admin, me, "", Scope::Admin, Confirm::NotNeeded, path).await
}

/// The audit row, then back to the page with a notice or to a page that says why not.
pub(super) async fn done(
    admin: &Admin,
    me: &Signed,
    path: &str,
    back: &str,
    outcome: Result<&'static str, ApiError>,
) -> Response {
    let status = outcome.as_ref().map_or_else(|error| error.status().as_u16(), |_| 303);
    record(&admin.app, &me.actor.name, &Method::POST, path, status).await;
    match outcome {
        Ok(code) => {
            let tab = if back.contains('?') { '&' } else { '?' };
            Redirect::to(&format!("{back}{tab}done={code}")).into_response()
        }
        Err(error) => {
            let body = format!(
                "<p><a href=\"{}\">&larr; Geri</a></p>{}",
                esc(back),
                pages::alert(error.detail())
            );
            let viewer = Some(super::viewer(me, ""));
            (error.status(), Html(pages::layout("Yapılamadı", viewer, &body))).into_response()
        }
    }
}

// --- notifications --------------------------------------------------------------------------

/// `ev_<event>` checkboxes of a form.
fn chosen(fields: &HashMap<String, String>) -> Vec<String> {
    EVENTS
        .iter()
        .filter(|e| fields.contains_key(&format!("ev_{}", e.0)))
        .map(|e| e.0.to_owned())
        .collect()
}

fn ticks(on: impl Fn(&str, bool) -> bool) -> String {
    EVENTS.iter().fold(String::new(), |mut out, (event, label, preset, _)| {
        let checked = if on(event, *preset) { " checked" } else { "" };
        let _ = write!(
            out,
            "<label class=\"tick\"><input type=\"checkbox\" name=\"ev_{event}\"{checked}> {label}</label>"
        );
        out
    })
}

fn notifications_view(csrf: &str, can: bool, channels: &[Channel]) -> String {
    let mut out = String::new();
    if can {
        let kinds: String = KINDS
            .iter()
            .map(|(value, label)| format!("<option value=\"{value}\">{label}</option>"))
            .collect();
        let inner = format!(
            "<label>Ad (küçük harf, rakam, tire)<input name=\"name\" required maxlength=\"40\" autocomplete=\"off\" placeholder=\"ekip\"></label>\
             <label>Tür<select name=\"kind\">{kinds}</select></label>\
             <label>Webhook adresi, Telegram bot anahtarı veya e-posta adresi<input type=\"password\" name=\"target\" \
             required autocomplete=\"off\" maxlength=\"2000\"></label>\
             <label>Telegram sohbet kimliği veya genel webhook imza anahtarı (en az 16 karakter)\
             <input type=\"password\" name=\"extra\" autocomplete=\"off\" maxlength=\"200\"></label>\
             {}<button class=\"primary\">Ekle</button>",
            ticks(|_, preset| preset)
        );
        let add = dialog(
            "channel-new",
            "primary",
            &format!("{} Kanal ekle", icon("plus")),
            "Kanal ekle",
            &format!(
                "<p>Adres ve anahtarlar kaydedildikten sonra bir daha gösterilmez. E-posta için sunucuda \
                 SMTP ayarı olmalı.</p>{}",
                form(csrf, NOTIFY, &inner)
            ),
        );
        let _ = write!(out, "<div class=\"acts\">{add}</div>");
    }
    if channels.is_empty() {
        out.push_str(&empty("Henüz bildirim kanalı yok."));
    } else {
        out.push_str("<ul class=\"rows\">");
        for channel in channels {
            let kind = KINDS.iter().find(|k| k.0 == channel.kind).map_or("?", |k| k.1);
            let state = match (&channel.last_error, channel.enabled) {
                (_, false) => dot("mute", "Kapalı"),
                (Some(_), _) => dot("bad", "Gönderilemiyor"),
                (None, _) => dot("ok", "Açık"),
            };
            let events: Vec<&str> = EVENTS
                .iter()
                .filter(|e| channel.events.iter().any(|c| c == e.0))
                .map(|e| e.1)
                .collect();
            let mut line =
                if events.is_empty() { "Olay seçilmedi".to_owned() } else { events.join(", ") };
            if let Some(error) = &channel.last_error {
                let _ = write!(line, ". Son hata: {error}");
            } else if let Some(at) = &channel.last_sent_at {
                let _ = write!(line, ". Son gönderim: {at}");
            }
            let mut buttons = String::new();
            if can {
                let act = |verb: &str| format!("{NOTIFY}/{}/{verb}", channel.id);
                buttons.push_str(&form(
                    csrf,
                    &act("test"),
                    "<button class=\"quiet\">Deneme gönder</button>",
                ));
                let on = if channel.enabled { " checked" } else { "" };
                let edit = format!(
                    "<label class=\"tick\"><input type=\"checkbox\" name=\"enabled\"{on}> Açık</label>\
                     {}<button class=\"primary\">Kaydet</button>",
                    ticks(|event, _| channel.events.iter().any(|c| c == event))
                );
                buttons.push_str(&dialog(
                    &format!("channel-{}", channel.id),
                    "quiet",
                    "Değiştir",
                    &format!("{} kanalı", channel.name),
                    &form(csrf, &act("save"), &edit),
                ));
                buttons.push_str(&dialog(
                    &format!("channel-del-{}", channel.id),
                    "quiet",
                    "Sil",
                    &format!("{} silinsin mi?", channel.name),
                    &format!(
                        "<p>Bu kanala artık hiçbir uyarı gitmez. Adres ve anahtar da silinir; geri \
                         eklemek için yeniden yazman gerekir.</p>{}",
                        form(
                            csrf,
                            &act("delete"),
                            &format!(
                                "{}<button class=\"danger\">Sil</button>",
                                confirm_input(&channel.name)
                            ),
                        )
                    ),
                ));
            }
            let _ = write!(
                out,
                "<li>{state}<span class=\"grow\"><b>{}</b> <span class=\"tag\">{kind}</span> <small>{}</small></span>{buttons}</li>",
                esc(&channel.name),
                esc(&line),
            );
        }
        out.push_str("</ul>");
    }
    card(
        "Bildirim kanalları",
        "Seçilen olaylar birkaç saniye içinde gönderilir. Süren bir sorun (çöküp duran uygulama gibi) bir kez bildirilir, düzelince “Düzeldi” mesajı gelir. Mesajlarda değişken değeri, derleme kaydı veya e-posta yer almaz.",
        &out,
    )
}

pub async fn notifications_page(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Query(query): Query<Done>,
) -> Result<Response, Response> {
    let client = admin.app.pool.get().await.map_err(failed)?;
    let channels = notify::list(&client).await.map_err(failed)?;
    let muted = notify::mutes(&client).await.map_err(failed)?;
    let can = me.actor.allows(Scope::Admin);
    let body = flash(&query)
        + &notifications_view(&me.csrf, can, &channels)
        + &muted_card(&me.csrf, can, &muted);
    Ok(page(&me, "notifications", "Bildirimler", &body))
}

/// `POST /settings/notifications`. No `Debug` on the fields: they hold secrets.
pub async fn add_channel(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Form(mut fields): Form<HashMap<String, String>>,
) -> Response {
    if let Err(response) = admin_only(&admin, &me, NOTIFY).await {
        return response;
    }
    let events = chosen(&fields);
    let mut take = |key: &str| fields.remove(key).unwrap_or_default().trim().to_owned();
    let name = take("name");
    let secrets = Secrets { kind: take("kind"), target: take("target"), extra: take("extra") };
    let outcome = async {
        if !valid_workload_id(&name) {
            return Err(ApiError::bad_request("ad 1-40 küçük harf, rakam ve tire olmalı"));
        }
        crate::notify::validate(&secrets).map_err(ApiError::bad_request)?;
        if secrets.kind == "email" && admin.notices.smtp.is_none() {
            return Err(ApiError::bad_request(crate::smtp::HOW_TO));
        }
        let client = admin.app.pool.get().await?;
        match notify::create(&client, &name, &secrets, &events).await {
            Ok(Some(_)) => Ok("channel_added"),
            Ok(None) => Err(ApiError::bad_request("kanal sayısı sınıra ulaştı")),
            Err(error) if error.is_unique_violation() => {
                Err(ApiError::conflict("bu adda bir kanal var"))
            }
            Err(error) => Err(error.into()),
        }
    }
    .await;
    done(&admin, &me, NOTIFY, NOTIFY, outcome).await
}

/// `POST /settings/notifications/{id}/{save|test|delete}`.
pub async fn channel_verb(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path((id, verb)): Path<(i64, String)>,
    Form(fields): Form<HashMap<String, String>>,
) -> Response {
    if !["save", "test", "delete"].contains(&verb.as_str()) {
        return not_found(&me);
    }
    let path = format!("{NOTIFY}/{id}/{verb}");
    if let Err(response) = admin_only(&admin, &me, &path).await {
        return response;
    }
    let outcome = async {
        let missing = || ApiError::not_found("böyle bir kanal yok");
        if verb == "test" {
            return match crate::notify::test(&admin.app, &admin.notices, id).await {
                Ok(()) => Ok("channel_tested"),
                Err(why) => Err(ApiError::unavailable(format!("gönderilemedi: {why}"))),
            };
        }
        let client = admin.app.pool.get().await?;
        let (found, code) = if verb == "delete" {
            let typed = fields.get("confirm").map_or("", |v| v.trim());
            if !notify::list(&client).await?.iter().any(|c| c.id == id && c.name == typed) {
                return Err(ApiError::bad_request("onay eksik: kanal adını aynen yaz"));
            }
            (notify::delete(&client, id).await?, "channel_removed")
        } else {
            let enabled = fields.contains_key("enabled");
            (notify::update(&client, id, &chosen(&fields), enabled).await?, "channel_saved")
        };
        if found { Ok(code) } else { Err(missing()) }
    }
    .await;
    done(&admin, &me, &path, NOTIFY, outcome).await
}

// --- shared variables -----------------------------------------------------------------------

/// The fields of one variable of a set; the value is never filled in.
fn var_form(csrf: &str, set: &str, known: Option<(&str, EnvScope)>) -> String {
    let name = match known {
        Some((key, _)) => format!("<input type=\"hidden\" name=\"key\" value=\"{}\">", esc(key)),
        None => "<label>Ad<input name=\"key\" required maxlength=\"100\" autocomplete=\"off\" \
                 placeholder=\"SENTRY_DSN\"></label>"
            .to_owned(),
    };
    let now = known.map_or("runtime", |(_, scope)| scope.as_str());
    let options: String =
        [("runtime", "Çalışırken"), ("build", "Derlerken"), ("both", "İkisinde de")]
            .iter()
            .map(|(value, label)| {
                let on = if *value == now { " selected" } else { "" };
                format!("<option value=\"{value}\"{on}>{label}</option>")
            })
            .collect();
    let inner = format!(
        "{name}<label>Yeni değer (en çok 3,5 KB)<textarea class=\"secret\" name=\"value\" rows=\"3\" \
         required autocomplete=\"off\" spellcheck=\"false\"></textarea></label>\
         <label>Ne zaman kullanılsın<select name=\"scope\">{options}</select></label>\
         <button class=\"primary\">Kaydet</button>"
    );
    form(csrf, &format!("{SHARED}/{}/set", esc(set)), &inner)
}

/// The consequence written over a change to a shared value.
fn used_by(set: &Set) -> String {
    if set.workloads.is_empty() {
        return "<p>Bu küme henüz hiçbir uygulamaya bağlı değil.</p>".to_owned();
    }
    let names: Vec<String> = set.workloads.iter().map(|w| esc(w)).collect();
    format!(
        "<p>Şu uygulamaları etkiler: <b>{}</b>. Yeniden yayınlanınca geçerli olur.</p>",
        names.join(", ")
    )
}

/// Workloads that send no notification.
fn muted_card(csrf: &str, can: bool, muted: &[String]) -> String {
    if muted.is_empty() {
        return String::new();
    }
    let mut rows = String::from("<ul class=\"rows\">");
    for id in muted {
        let button = if can {
            form(
                csrf,
                &format!("/workloads/{}/mute", esc(id)),
                "<input type=\"hidden\" name=\"on\" value=\"0\"><button class=\"quiet\">Sesini aç</button>",
            )
        } else {
            String::new()
        };
        let _ = write!(
            rows,
            "<li><a class=\"grow\" href=\"/workloads/{0}\">{0}</a>{button}</li>",
            esc(id)
        );
    }
    rows.push_str("</ul>");
    card("Bildirimi kapalı uygulamalar", "Bunlar için hiçbir uyarı gönderilmez.", &rows)
}

/// The same switch on the workload's own page.
pub fn mute_card(csrf: &str, can: bool, id: &str, muted: bool) -> String {
    let (hint, on, face) = if muted {
        ("Bu uygulama için uyarı gönderilmiyor.", "0", "Bildirimleri aç")
    } else {
        ("Sorun olursa bildirim kanallarına yazılır.", "1", "Bildirimleri kapat")
    };
    let button = if can {
        form(
            csrf,
            &format!("/workloads/{}/mute", esc(id)),
            &format!(
                "<input type=\"hidden\" name=\"on\" value=\"{on}\"><button class=\"quiet\">{face}</button>"
            ),
        )
    } else {
        String::new()
    };
    card("Bildirimler", hint, &button)
}

#[derive(Deserialize)]
pub struct MuteForm {
    on: String,
}

/// `POST /workloads/{id}/mute`.
pub async fn mute(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(id): Path<String>,
    Form(fields): Form<MuteForm>,
) -> Response {
    if !valid_workload_id(&id) {
        return not_found(&me);
    }
    let path = format!("/workloads/{id}/mute");
    if let Err(response) = gate(&admin, &me, &id, Scope::Admin, Confirm::NotNeeded, &path).await {
        return response;
    }
    let on = fields.on == "1";
    let outcome = async {
        let client = admin.app.pool.get().await?;
        if contract::store::get_workload(&client, &id).await?.is_none() {
            return Err(ApiError::not_found("böyle bir uygulama yok"));
        }
        notify::set_mute(&client, &id, on).await?;
        Ok(if on { "muted" } else { "unmuted" })
    }
    .await;
    done(&admin, &me, &path, &format!("/workloads/{id}?tab=general"), outcome).await
}

fn shared_view(csrf: &str, can: bool, sets: &[Set]) -> String {
    let mut out = String::new();
    if can {
        let inner = "<label>Küme adı<input name=\"name\" required maxlength=\"40\" autocomplete=\"off\" \
                     placeholder=\"izleme\"></label><button class=\"primary\">Oluştur</button>";
        let add = dialog(
            "set-new",
            "primary",
            &format!("{} Küme ekle", icon("plus")),
            "Küme ekle",
            &form(csrf, SHARED, inner),
        );
        let _ = write!(out, "<div class=\"acts\">{add}</div>");
    }
    out.push_str(
        "<p class=\"hint\">Bir küme, yalnız bağlandığı uygulamalara geçer (uygulamanın Ortam \
         değişkenleri sekmesinden). Aynı adı uygulamanın kendisi tanımlıyorsa onunki geçerlidir; \
         iki kümede aynı ad varsa adı alfabede önce gelen küme kazanır. Değişiklik bir sonraki \
         yayında veya yeniden başlatmada geçerli olur.</p>",
    );
    if sets.is_empty() {
        out.push_str(&empty("Henüz ortak değişken kümesi yok."));
    }
    for (number, set) in sets.iter().enumerate() {
        let mut inner = String::new();
        if can {
            let add = dialog(
                &format!("var-new-{number}"),
                "quiet",
                "Değişken ekle",
                &format!("{} kümesine değişken", set.name),
                &var_form(csrf, &set.name, None),
            );
            let remove = dialog(
                &format!("set-del-{number}"),
                "quiet",
                "Kümeyi sil",
                &format!("{} silinsin mi?", set.name),
                &form(
                    csrf,
                    &format!("{SHARED}/{}/delete", esc(&set.name)),
                    &format!("{}<button class=\"danger\">Sil</button>", confirm_input(&set.name)),
                ),
            );
            let _ = write!(inner, "<div class=\"acts\">{add}{remove}</div>");
        }
        inner.push_str("<ul class=\"rows\">");
        for (index, (key, scope)) in set.vars.iter().enumerate() {
            let mut buttons = String::new();
            if can {
                buttons.push_str(&dialog(
                    &format!("var-{number}-{index}"),
                    "quiet",
                    "Değiştir",
                    &format!("{key} değerini değiştir"),
                    &format!("{}{}", used_by(set), var_form(csrf, &set.name, Some((key, *scope)))),
                ));
                buttons.push_str(&dialog(
                    &format!("var-del-{number}-{index}"),
                    "quiet",
                    "Sil",
                    &format!("{key} silinsin mi?"),
                    &format!(
                        "{}<p>Değer geri getirilemez.</p>{}",
                        used_by(set),
                        form(
                            csrf,
                            &format!("{SHARED}/{}/remove", esc(&set.name)),
                            &format!(
                                "<input type=\"hidden\" name=\"key\" value=\"{}\">{}\
                                 <button class=\"danger\">Sil</button>",
                                esc(key),
                                confirm_input(key)
                            ),
                        )
                    ),
                ));
            }
            let _ = write!(
                inner,
                "<li><span class=\"mono grow\">{}</span><span class=\"tag\">{}</span>{buttons}</li>",
                esc(key),
                scope_word(*scope)
            );
        }
        inner.push_str("</ul>");
        let used: Vec<String> = set
            .workloads
            .iter()
            .map(|id| format!("<a href=\"/workloads/{0}?tab=environment\">{0}</a>", esc(id)))
            .collect();
        let hint = if used.is_empty() {
            "Hiçbir uygulamaya bağlı değil.".to_owned()
        } else {
            format!("Kullanan: {}", used.join(", "))
        };
        out.push_str(&card(&esc(&set.name), &hint, &inner));
    }
    out
}

pub async fn shared_page(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Query(query): Query<Done>,
) -> Result<Response, Response> {
    let client = admin.app.pool.get().await.map_err(failed)?;
    let sets = shared::list(&client).await.map_err(failed)?;
    let can = me.actor.allows(Scope::Admin);
    let body = flash(&query) + &shared_view(&me.csrf, can, &sets);
    Ok(page(&me, "shared", "Ortak değişkenler", &body))
}

/// No `Debug`: the value must never reach a log.
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct VarForm {
    name: String,
    key: String,
    value: String,
    scope: String,
    confirm: String,
}

pub async fn add_set(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Form(fields): Form<VarForm>,
) -> Response {
    if let Err(response) = admin_only(&admin, &me, SHARED).await {
        return response;
    }
    let name = fields.name.trim().to_owned();
    let outcome = async {
        if !valid_workload_id(&name) {
            return Err(ApiError::bad_request("küme adı 1-40 küçük harf, rakam ve tire olmalı"));
        }
        let client = admin.app.pool.get().await?;
        match shared::create(&client, &name).await {
            Ok(true) => Ok("set_added"),
            Ok(false) => Err(ApiError::bad_request("küme sayısı sınıra ulaştı")),
            Err(error) if error.is_unique_violation() => {
                Err(ApiError::conflict("bu adda bir küme var"))
            }
            Err(error) => Err(error.into()),
        }
    }
    .await;
    done(&admin, &me, SHARED, SHARED, outcome).await
}

/// `POST /settings/shared/{set}/{set|remove|delete}`.
pub async fn set_verb(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path((set, verb)): Path<(String, String)>,
    Form(fields): Form<VarForm>,
) -> Response {
    if !["set", "remove", "delete"].contains(&verb.as_str()) || !valid_workload_id(&set) {
        return not_found(&me);
    }
    let path = format!("{SHARED}/{set}/{verb}");
    if let Err(response) = admin_only(&admin, &me, &path).await {
        return response;
    }
    let outcome = async {
        let client = admin.app.pool.get().await?;
        let key = fields.key.trim().to_owned();
        match verb.as_str() {
            "set" => {
                let scope = EnvScope::parse(&fields.scope).ok_or_else(|| {
                    ApiError::bad_request("kapsam runtime, build veya both olmalı")
                })?;
                // Browsers send the line breaks of a text area as CRLF.
                let value = fields.value.replace("\r\n", "\n");
                let var = releases::checked(key, value, scope)?;
                if !shared::set_var(&client, &set, &var).await? {
                    return Err(ApiError::bad_request("küme yok ya da değişken sınırı dolu"));
                }
                Ok("set_var_saved")
            }
            "remove" => {
                if fields.confirm.trim() != key {
                    return Err(ApiError::bad_request("onay eksik: değişken adını aynen yaz"));
                }
                if !shared::remove_var(&client, &set, &key).await? {
                    return Err(ApiError::not_found("kümede böyle bir değişken yok"));
                }
                Ok("set_var_removed")
            }
            _ => {
                if fields.confirm.trim() != set {
                    return Err(ApiError::bad_request("onay eksik: küme adını aynen yaz"));
                }
                match shared::delete(&client, &set).await {
                    Ok(true) => Ok("set_removed"),
                    Ok(false) => Err(ApiError::not_found("böyle bir küme yok")),
                    Err(error) if error.is_foreign_key_violation() => {
                        Err(ApiError::conflict("küme kullanımda: önce uygulamalardan çıkar"))
                    }
                    Err(error) => Err(error.into()),
                }
            }
        }
    }
    .await;
    done(&admin, &me, &path, SHARED, outcome).await
}

// --- a workload's sets ----------------------------------------------------------------------

/// The card under a workload's own variables: the names it inherits and where from.
pub fn inherited(
    csrf: &str,
    can: bool,
    id: &str,
    own: &[(String, EnvScope)],
    sets: &[Set],
) -> String {
    if sets.is_empty() {
        return String::new();
    }
    let attached: Vec<&Set> = sets.iter().filter(|s| s.workloads.iter().any(|w| w == id)).collect();
    let action = |verb: &str| format!("/workloads/{}/env/shared/{verb}", esc(id));
    let mut out = String::new();
    let free: String = sets
        .iter()
        .filter(|s| !attached.iter().any(|a| a.name == s.name))
        .map(|s| format!("<option value=\"{0}\">{0}</option>", esc(&s.name)))
        .collect();
    if can && !free.is_empty() {
        let inner = format!(
            "<label>Küme<select name=\"set\">{free}</select></label><button class=\"primary\">Bağla</button>"
        );
        let add = dialog(
            "set-attach",
            "quiet",
            "Küme bağla",
            "Ortak küme bağla",
            &form(csrf, &action("attach"), &inner),
        );
        let _ = write!(out, "<div class=\"acts\">{add}</div>");
    }
    if attached.is_empty() {
        out.push_str(&empty("Bu uygulamaya bağlı ortak küme yok."));
    }
    // The order that decides a clash: `sets` comes sorted by name.
    let mut seen: Vec<&str> = own.iter().map(|(key, _)| key.as_str()).collect();
    out.push_str("<ul class=\"rows\">");
    for set in attached {
        let detach = if can {
            let inner = format!(
                "<input type=\"hidden\" name=\"set\" value=\"{}\"><button class=\"danger\">Çıkar</button>",
                esc(&set.name)
            );
            dialog(
                &format!("set-detach-{}", esc(&set.name)),
                "quiet",
                "Çıkar",
                &format!("{} kümesi çıkarılsın mı?", set.name),
                &format!(
                    "<p>Uygulama bir sonraki yayında bu kümedeki değişkenleri almaz; onlara \
                     ihtiyacı varsa açılmayabilir.</p>{}",
                    form(csrf, &action("detach"), &inner)
                ),
            )
        } else {
            String::new()
        };
        let _ = write!(out, "<li><b class=\"grow\">{} kümesi</b>{detach}</li>", esc(&set.name));
        for (key, scope) in &set.vars {
            let hidden = seen.contains(&key.as_str());
            seen.push(key);
            let note =
                if hidden { " <small>(kullanılmıyor, aynı ad önde)</small>" } else { "" };
            let _ = write!(
                out,
                "<li><span class=\"mono grow\">{}{note}</span><span class=\"tag\">{}</span>\
                 <span class=\"tag\">{} kümesinden</span></li>",
                esc(key),
                scope_word(*scope),
                esc(&set.name)
            );
        }
    }
    out.push_str("</ul>");
    card("Ortak değişkenler", "Değerler burada da gösterilmez.", &out)
}

#[derive(Deserialize)]
pub struct AttachForm {
    set: String,
}

/// `POST /workloads/{id}/env/shared/{attach|detach}`.
pub async fn attach(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path((id, verb)): Path<(String, String)>,
    Form(fields): Form<AttachForm>,
) -> Response {
    let on = verb == "attach";
    if !(on || verb == "detach") || !valid_workload_id(&id) {
        return not_found(&me);
    }
    let path = format!("/workloads/{id}/env/shared/{verb}");
    if let Err(response) = gate(&admin, &me, &id, Scope::Admin, Confirm::NotNeeded, &path).await {
        return response;
    }
    let outcome = async {
        let client = admin.app.pool.get().await?;
        releases::check_env_writable(&client, &id).await?;
        if on && !shared::list(&client).await?.iter().any(|s| s.name == fields.set) {
            return Err(ApiError::not_found("böyle bir küme yok"));
        }
        shared::attach(&client, &id, &fields.set, on).await?;
        Ok(if on { "attached" } else { "detached" })
    }
    .await;
    done(&admin, &me, &path, &format!("/workloads/{id}?tab=environment"), outcome).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_workload_shows_where_a_name_comes_from_and_which_one_counts() {
        let var = |key: &str| (key.to_owned(), EnvScope::Runtime);
        let set = |name: &str, keys: &[&str], workloads: &[&str]| Set {
            name: name.to_owned(),
            vars: keys.iter().map(|k| var(k)).collect(),
            workloads: workloads.iter().map(|w| (*w).to_owned()).collect(),
        };
        let sets =
            [set("a", &["OWN", "X"], &["app"]), set("b", &["X"], &["app"]), set("c", &["Y"], &[])];
        let html = inherited("t", true, "app", &[var("OWN")], &sets);
        assert!(html.contains("a kümesinden") && html.contains("b kümesinden"));
        assert_eq!(html.matches("kullanılmıyor").count(), 2, "{html}");
        assert!(html.contains("<option value=\"c\">") && !html.contains("c kümesinden"));
        let read = inherited("t", false, "app", &[], &sets);
        assert!(!read.contains("env/shared/"), "{read}");
    }
}
