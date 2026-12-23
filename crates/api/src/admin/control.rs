// SPDX-License-Identifier: FSL-1.1-ALv2
//! Changes to a Coolify application from its resource page. The engine writes nothing to Coolify
//! or to the platform database: every change is a request to the DeployVera API, which needs the
//! engine's own secret and a short grant that a platform admin opens with their 2FA code (or, with
//! `DEPLOYVERA_ADMIN_NO_UNLOCK`, no grant: the platform then acts as one configured admin). The
//! grant lives only in the operator's in-memory session; the code, the email and variable values
//! are passed on and never stored, logged, audited or drawn again.

use super::host_routes::coolify_data;
use super::pages::{csrf_field, esc, layout};
use super::ui::{card, dialog, empty, icon};
use super::{Admin, Signed, owners, viewer};
use crate::access::{Scope, record};
use axum::extract::{Extension, Form, Path, State};
use axum::http::{Method, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use contract::host::is_resource_uuid;
use contract::model::valid_env_key;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// The API takes a JSON body of at most this many bytes.
const MAX_REQUEST: usize = 64 * 1024;
/// The same, urlencoded by a browser (up to three bytes per byte). Only the variable form.
pub const ENV_FORM_LIMIT: usize = 3 * MAX_REQUEST + 4096;
const MAX_REPLY: usize = 256 * 1024;
const GRANT_LIFETIME: Duration = Duration::from_secs(10 * 60);
const TIMEOUT: Duration = Duration::from_secs(20);
/// The roll back list is part of drawing a page, so it may not hold it for long.
const OPTIONS_TIMEOUT: Duration = Duration::from_secs(4);
/// How long a page waits for them, and how long an answer is good for.
const OPTIONS_WAIT: Duration = Duration::from_millis(300);
const OPTIONS_FRESH: Duration = Duration::from_secs(20);
const MAX_OPTIONS: usize = 30;
/// More than the Host page allows: entering an application's variables is many short requests.
/// The API has its own limit (60 in ten minutes per admin).
const PER_MINUTE: usize = 30;

const UNKNOWN: &str =
    "DeployVera yanıt vermedi, sonuç belli değil. Yayınlar sekmesinden kontrol et.";
const UNREACHABLE: &str = "DeployVera'ya ulaşılamadı, hiçbir şey değişmedi.";
const LOCKED: &str = "Değişiklik kilidi kapalı: kilidi açıp tekrar dene.";

/// Where to write, already checked.
#[derive(Clone)]
pub struct Config {
    unlock: String,
    actions: String,
    token: String,
    /// No 2FA step: the platform acts as the admin it was configured with. Only for a page that
    /// nobody outside the VPN can reach.
    no_unlock: bool,
}

impl Config {
    /// The two routes sit next to the owner lookup's `/owners`; the secret is its own.
    pub fn new(
        owners: Option<&owners::Config>,
        token: &str,
        no_unlock: bool,
    ) -> Result<Self, String> {
        let token = token.trim();
        if token.len() < 32 || !token.bytes().all(|b| b.is_ascii_graphic()) {
            return Err("DEPLOYVERA_ADMIN_ACTION_TOKEN must be at least 32 characters".to_owned());
        }
        let found = owners.and_then(|o| {
            let url = |name| o.sibling(name).map(|s| s.url().to_owned());
            Some((o.token(), url("admin/unlock")?, url("admin/actions")?))
        });
        let Some((lookup, unlock, actions)) = found else {
            return Err("DEPLOYVERA_ADMIN_ACTION_TOKEN needs DEPLOYVERA_OWNER_LOOKUP_URL ending \
                        in /owners"
                .to_owned());
        };
        if lookup == token {
            return Err(
                "DEPLOYVERA_ADMIN_ACTION_TOKEN must differ from the lookup token".to_owned()
            );
        }
        Ok(Self { unlock, actions, token: token.to_owned(), no_unlock })
    }
}

/// What the platform said about one action.
#[derive(Clone)]
pub enum Outcome {
    Done(String, Value),
    Locked,
    /// HTTP-like status for the audit row, and a sentence that is safe to show.
    Failed(u16, String),
}

/// When it was asked, and the answer once it is there.
type Asking = (Instant, watch::Receiver<Option<Outcome>>);

pub struct Control {
    config: Option<Config>,
    http: reqwest::Client,
    /// Resources with a request in flight: a second click is not a second change.
    busy: Mutex<HashSet<String>>,
    recent: Mutex<HashMap<String, VecDeque<Instant>>>,
    /// Rollback options asked for, by grant and resource.
    options: Mutex<HashMap<(String, String), Asking>>,
}

struct Busy<'a>(&'a Control, String);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        lock(&self.0.busy).remove(&self.1);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Text from the other side, fit for one line of a page.
fn clean(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).take(200).collect()
}

impl Control {
    pub fn new(config: Option<Config>) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default();
        Self {
            config,
            http,
            busy: Mutex::default(),
            recent: Mutex::default(),
            options: Mutex::default(),
        }
    }

    pub fn enabled(&self) -> bool {
        self.config.is_some()
    }

    /// What to send as this session's grant: its own, or an empty one when none is needed.
    pub fn grant(&self, admin: &Admin, me: &Signed) -> Option<String> {
        let free = self.config.as_ref().is_some_and(|c| c.no_unlock);
        admin.sessions().grant(&me.id, Instant::now()).or(free.then(String::new))
    }

    fn claim(&self, uuid: &str) -> Option<Busy<'_>> {
        lock(&self.busy).insert(uuid.to_owned()).then(|| Busy(self, uuid.to_owned()))
    }

    /// At most `PER_MINUTE` requests per token name and minute, unlock tries included.
    fn admit(&self, actor: &str) -> bool {
        let now = Instant::now();
        let mut recent = lock(&self.recent);
        let mine = recent.entry(actor.to_owned()).or_default();
        while mine.front().is_some_and(|at| now - *at >= Duration::from_secs(60)) {
            mine.pop_front();
        }
        let ok = mine.len() < PER_MINUTE;
        if ok {
            mine.push_back(now);
        }
        ok
    }

    /// One `POST`; `Err` is a status and a sentence, never anything from the request.
    async fn post(
        &self,
        url: &str,
        grant: Option<&str>,
        body: String,
        timeout: Duration,
    ) -> Result<(u16, Value), (u16, String)> {
        let Some(config) = &self.config else { return Err((404, UNREACHABLE.to_owned())) };
        let mut request = self
            .http
            .post(url)
            .timeout(timeout)
            .bearer_auth(&config.token)
            .header("Content-Type", "application/json")
            .body(body);
        if let Some(grant) = grant.filter(|g| !g.is_empty()) {
            request = request.header("X-Admin-Grant", grant);
        }
        let mut response = request.send().await.map_err(|error| {
            if error.is_connect() {
                (502, UNREACHABLE.to_owned())
            } else {
                (504, UNKNOWN.to_owned())
            }
        })?;
        let status = response.status().as_u16();
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| (504, UNKNOWN.to_owned()))? {
            if bytes.len() + chunk.len() > MAX_REPLY {
                return Err((504, UNKNOWN.to_owned()));
            }
            bytes.extend_from_slice(&chunk);
        }
        Ok((status, serde_json::from_slice(&bytes).unwrap_or(Value::Null)))
    }

    /// The grant and how long it is good for.
    async fn unlock(&self, email: &str, code: &str) -> Result<(String, Duration), (u16, String)> {
        let Some(config) = &self.config else { return Err((404, UNREACHABLE.to_owned())) };
        let body = json!({ "email": email, "code": code }).to_string();
        let (status, reply) = self.post(&config.unlock, None, body, TIMEOUT).await?;
        match status {
            200 => {
                let grant = reply["grant"]
                    .as_str()
                    .filter(|g| g.len() <= 512 && g.bytes().all(|b| b.is_ascii_graphic()))
                    .filter(|g| !g.is_empty())
                    .ok_or((502, "DeployVera beklenmeyen bir yanıt gönderdi.".to_owned()))?;
                let left = reply["expiresAt"].as_str().and_then(super::verify::parse_utc).map_or(
                    GRANT_LIFETIME,
                    |end| {
                        let now = std::time::UNIX_EPOCH.elapsed().map_or(0, |d| d.as_secs());
                        let left = u64::try_from(end).unwrap_or(0).saturating_sub(now);
                        GRANT_LIFETIME.min(Duration::from_secs(left))
                    },
                );
                Ok((grant.to_owned(), left))
            }
            401 => Err((401, "Kilit açılmadı: e-postayı ve güncel kodu kontrol et.".to_owned())),
            429 => Err((429, "Çok fazla deneme oldu, biraz bekleyip tekrar dene.".to_owned())),
            _ => Err((502, format!("DeployVera {status} yanıtını verdi, kilit hâlâ kapalı."))),
        }
    }

    async fn action(
        &self,
        grant: &str,
        uuid: &str,
        action: &str,
        params: Value,
        timeout: Duration,
    ) -> Outcome {
        let Some(config) = &self.config else { return Outcome::Failed(404, UNREACHABLE.into()) };
        // A variable value being sent: an answer that repeats it is not shown. Very short values
        // ("1", "true") would match ordinary sentences.
        let secret = params["value"].as_str().filter(|v| v.len() >= 6).map(str::to_owned);
        let body = json!({ "uuid": uuid, "action": action, "params": params }).to_string();
        if body.len() > MAX_REQUEST {
            return Outcome::Failed(413, "Değer çok büyük.".into());
        }
        let (status, mut reply) = match self.post(&config.actions, Some(grant), body, timeout).await
        {
            Ok(found) => found,
            Err((status, why)) => return Outcome::Failed(status, why),
        };
        let code = reply["error"].as_str().unwrap_or("").to_owned();
        // Looked at before the text is cut to one line, or half a long value would slip through.
        let said = reply["message"]
            .as_str()
            .map(|message| match &secret {
                Some(value) if message.contains(value.as_str()) => {
                    "DeployVera yanıtladı, uygulamayı kontrol et.".to_owned()
                }
                _ => clean(message),
            })
            .filter(|m| !m.is_empty());
        let why = match status {
            200 if reply["ok"] == true => {
                let data = reply["data"].take();
                return Outcome::Done(said.unwrap_or_else(|| "Tamam.".into()), data);
            }
            401 if code == "LOCKED" => return Outcome::Locked,
            404 if code == "UNKNOWN_RESOURCE" => "DeployVera bu kaynağı tanımıyor.".into(),
            401 | 404 => {
                "DeployVera motorun isteğini reddetti: adresi ve anahtarı kontrol et.".into()
            }
            429 => "Çok fazla istek oldu, sonra tekrar dene.".into(),
            409 | 422 => said.unwrap_or_else(|| format!("Reddedildi: {}", clean(&code))),
            502 => {
                "DeployVera işlemi bitiremedi. Tekrar denemeden önce Yayınlar sekmesine bak.".into()
            }
            200 => UNKNOWN.into(),
            _ => format!(
                "DeployVera {status} yanıtını verdi. Tekrar denemeden önce Yayınlar sekmesine bak."
            ),
        };
        Outcome::Failed(status, why)
    }

    /// The same, without making a page wait for a slow platform: `None` while it is still working on
    /// it, and the next page finds the answer. It asks Coolify and Docker, which takes seconds.
    pub async fn rollback_soon(self: &Arc<Self>, grant: &str, uuid: &str) -> Option<Outcome> {
        let key = (grant.to_owned(), uuid.to_owned());
        let mut answer = {
            let mut options = lock(&self.options);
            options.retain(|_, (at, _)| at.elapsed() < OPTIONS_FRESH);
            let (_, answer) = options.entry(key.clone()).or_insert_with(|| {
                let (tell, answer) = watch::channel(None);
                let (this, grant, uuid) = (self.clone(), grant.to_owned(), uuid.to_owned());
                tokio::spawn(async move {
                    let found = this.rollback_options(&grant, &uuid).await;
                    tell.send_replace(Some(found));
                });
                (Instant::now(), answer)
            });
            answer.clone()
        };
        let found = tokio::time::timeout(OPTIONS_WAIT, answer.wait_for(Option::is_some)).await;
        let found = found.ok()?.ok()?.clone();
        if !matches!(found, Some(Outcome::Done(..))) {
            lock(&self.options).remove(&key); // a refusal is asked again
        }
        found
    }

    /// The releases the platform can go back to.
    async fn rollback_options(&self, grant: &str, uuid: &str) -> Outcome {
        self.action(grant, uuid, "rollback_options", json!({}), OPTIONS_TIMEOUT).await
    }
}

/// What a resource page may draw.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Access {
    /// `DEPLOYVERA_ADMIN_ACTION_TOKEN` is not set.
    Off,
    Locked,
    Open,
}

pub const OFF_NOTE: &str = "<p class=\"note\">Buradan değişiklik yapma kapalı: \
     DEPLOYVERA_ADMIN_ACTION_TOKEN tanımlı değil.</p>";

/// A `POST` form to one of this module's routes; `fields` is HTML.
fn form(uuid: &str, route: &str, csrf: &str, tab: &str, fields: &str) -> String {
    format!(
        "<form class=\"act\" method=\"post\" action=\"/workloads/coolify/{}/{route}\">{}\
         <input type=\"hidden\" name=\"tab\" value=\"{tab}\">{fields}</form>",
        esc(uuid),
        csrf_field(csrf),
    )
}

fn button(action: &str, label: &str) -> String {
    format!("<button name=\"action\" value=\"{action}\">{label}</button>")
}

fn typed(name: &str) -> String {
    format!(
        "<label>Onaylamak için <b class=\"mono\">{0}</b> yaz\
         <input name=\"confirm\" autocomplete=\"off\" required></label>",
        esc(name)
    )
}

const UNLOCK: &str = "unlock";

/// A button that needs unlocked changes first: it opens the unlock dialog instead.
fn locked(face: &str) -> String {
    format!("<button type=\"button\" class=\"locked\" popovertarget=\"{UNLOCK}\">{face}</button>")
}

/// Shown in place of a form while changes are locked.
pub fn locked_note(what: &str) -> String {
    format!(
        "<p class=\"lockline\">{} {what} için önce değişiklik kilidini aç.\
         <button type=\"button\" popovertarget=\"{UNLOCK}\">Kilidi aç</button></p>",
        icon("lock")
    )
}

/// The buttons of an application: deploy, restart, stop and start, or, while changes are locked,
/// the same buttons leading to the unlock dialog.
pub fn bar(uuid: &str, name: &str, csrf: &str, tab: &str, access: Access, stopped: bool) -> String {
    let face = |picture: &str, label: &str| format!("{} {label}", icon(picture));
    let inner = if access == Access::Open {
        let send = |action: &str, class: &str, face: &str| {
            let fields = format!(
                "<button class=\"{class}\" name=\"action\" value=\"{action}\">{face}</button>"
            );
            form(uuid, "control", csrf, tab, &fields)
        };
        let stop = format!("{}{}", typed(name), danger("stop", "Durdur"));
        let first = if stopped {
            send("start", "", &face("play", "Başlat"))
        } else {
            send("restart", "", &face("restart", "Yeniden başlat"))
        };
        // Stop stays even when the status says stopped: the status can be an old copy.
        let run = format!(
            "{first}{}",
            dialog(
                "stop",
                "danger",
                &face("stop", "Durdur"),
                "Uygulamayı durdur",
                &format!(
                    "<p>Site, yeniden başlatılana kadar açılmaz.</p>{}",
                    form(uuid, "control", csrf, tab, &stop)
                ),
            )
        );
        format!("{run}{}", send("deploy", "primary", &face("deploy", "Yayınla")))
    } else {
        let fields = "<label>Yönetici e-postan<input type=\"email\" name=\"email\" required \
             maxlength=\"254\" autocomplete=\"username\"></label>\
             <label>Doğrulama kodu<input name=\"code\" required inputmode=\"numeric\" \
             pattern=\"[0-9]{6}\" maxlength=\"6\" autocomplete=\"one-time-code\" \
             placeholder=\"6 haneli\"></label><button class=\"primary\">Kilidi aç</button>";
        let run = if stopped {
            locked(&face("play", "Başlat"))
        } else {
            format!(
                "{}{}",
                locked(&face("restart", "Yeniden başlat")),
                locked(&face("stop", "Durdur"))
            )
        };
        format!(
            "{}{run}{}",
            dialog(
                UNLOCK,
                "",
                &face("lock", "Kilidi aç"),
                "Değişiklik kilidini aç",
                &format!(
                    "<p>DeployVera yönetici hesabının e-postası ve iki adımlı doğrulama kodu. \
                     Kilit 10 dakika sonra kendiliğinden kapanır.</p>{}",
                    form(uuid, "unlock", csrf, tab, fields)
                ),
            ),
            locked(&face("deploy", "Yayınla")),
        )
    };
    format!("<div class=\"acts\">{inner}</div>")
}

/// Git page: change the branch, turn auto-deploy on or off.
pub fn git_forms(uuid: &str, csrf: &str, branch: &str, auto: Option<bool>) -> String {
    let field = format!(
        "<label>Dal<input name=\"branch\" required maxlength=\"100\" value=\"{}\"></label>{}",
        esc(branch),
        button("set_branch", "Kaydet")
    );
    let mut out = card(
        "Dal",
        "Yeni dal bir sonraki yayında kullanılır.",
        &form(uuid, "control", csrf, "git", &field),
    );
    let mut switch = String::new();
    for (on, label) in [(true, "Otomatik yayını aç"), (false, "Otomatik yayını kapat")] {
        if auto != Some(on) {
            let fields = format!(
                "<input type=\"hidden\" name=\"enabled\" value=\"{on}\">{}",
                button("set_auto_deploy", label)
            );
            switch.push_str(&form(uuid, "control", csrf, "git", &fields));
        }
    }
    let now = match auto {
        Some(true) => "Şu an açık: bu dala gelen her değişiklik kendiliğinden yayınlanır.",
        Some(false) => "Şu an kapalı: yayını sen başlatırsın.",
        None => "Coolify şu anki durumu bildirmedi.",
    };
    out.push_str(&card("Otomatik yayın", now, &switch));
    out
}

fn danger(action: &str, label: &str) -> String {
    format!("<button class=\"danger\" name=\"action\" value=\"{action}\">{label}</button>")
}

/// The fields of a variable. The value is never filled in; it is a masked textarea because a
/// password input drops the line breaks of a PEM key.
fn env_form(uuid: &str, csrf: &str, key: Option<&str>, build: bool) -> String {
    let name = match key {
        Some(key) => format!("<input type=\"hidden\" name=\"key\" value=\"{}\">", esc(key)),
        None => "<label>Ad<input name=\"key\" required maxlength=\"128\" autocomplete=\"off\" \
                 placeholder=\"API_KEY\"></label>"
            .to_owned(),
    };
    let fields = format!(
        "{name}<label>Yeni değer<textarea class=\"secret\" name=\"value\" rows=\"3\" \
         autocomplete=\"off\" spellcheck=\"false\"></textarea></label>\
         <label class=\"tick\"><input type=\"checkbox\" name=\"build_time\" value=\"true\"{}> \
         Derleme sırasında da kullanılsın</label>\
         <button class=\"primary\" name=\"action\" value=\"env_set\">Kaydet</button>",
        if build { " checked" } else { "" }
    );
    form(uuid, "env", csrf, "environment", &fields)
}

pub fn env_add(uuid: &str, csrf: &str) -> String {
    dialog(
        "env-new",
        "primary",
        &format!("{} Değişken ekle", icon("plus")),
        "Değişken ekle",
        &format!(
            "<p>Aynı adda bir değişken varsa değeri değişir.</p>{}",
            env_form(uuid, csrf, None, false)
        ),
    )
}

/// Change and remove buttons of one listed variable.
pub fn env_row(uuid: &str, csrf: &str, index: usize, name: &str, build: bool) -> String {
    let remove = format!(
        "<input type=\"hidden\" name=\"key\" value=\"{}\">{}{}",
        esc(name),
        typed(name),
        danger("env_remove", "Sil")
    );
    format!(
        "{}{}",
        dialog(
            &format!("env-{index}"),
            "quiet",
            "Değiştir",
            &format!("{name} değerini değiştir"),
            &format!(
                "<p>Şu anki değer burada gösterilmez.</p>{}",
                env_form(uuid, csrf, Some(name), build)
            ),
        ),
        dialog(
            &format!("env-del-{index}"),
            "quiet",
            "Sil",
            &format!("{name} silinsin mi?"),
            &form(uuid, "env", csrf, "environment", &remove),
        )
    )
}

pub const ROLLBACK_COMING: &str =
    "<p class=\"note\">Dönülebilecek sürümler getiriliyor\u{2026}</p>";

/// Deployments tab: the platform's own list of releases to go back to.
pub fn rollback_section(uuid: &str, csrf: &str, found: &Result<Value, String>) -> String {
    let options = match found {
        Ok(data) => data["options"].as_array().map_or(&[][..], Vec::as_slice),
        Err(why) => {
            return card("Eski sürüme dön", "", &format!("<p class=\"note\">{}</p>", esc(why)));
        }
    };
    if options.is_empty() {
        return card("Eski sürüme dön", "", &empty("Dönülebilecek eski bir sürüm yok."));
    }
    let mut out = String::from("<ul class=\"rows\">");
    for (index, option) in options.iter().take(MAX_OPTIONS).enumerate() {
        let text = |key: &str| clean(option[key].as_str().unwrap_or(""));
        let id = text("buildId");
        let commit: String = text("commit").chars().take(7).collect();
        let fields = format!(
            "<input type=\"hidden\" name=\"build_id\" value=\"{}\">{}",
            esc(&id),
            danger("rollback", "Bu sürüme dön")
        );
        let _ = write!(
            out,
            "<li><span class=\"mono\">{0}</span><span class=\"grow\">{1}</span><small>{2} UTC</small>{3}</li>",
            esc(&commit),
            esc(&text("message")),
            super::appinfo::when(&text("createdAt")),
            dialog(
                &format!("back-{index}"),
                "quiet",
                "Dön",
                &format!("{commit} sürümüne dönülsün mü?"),
                &format!(
                    "<p>Çalışan sürümün yerine bu sürüm geçer. Veritabanı eski haline dönmez.</p>{}",
                    form(uuid, "control", csrf, "deployments", &fields)
                ),
            )
        );
    }
    out.push_str("</ul>");
    format!(
        "<details class=\"more\"><summary>Eski sürüme dön</summary>{}</details>",
        card("Dönülebilecek sürümler", "", &out)
    )
}

/// Back to the tab the form was on; anything else is the first one.
fn back(uuid: &str, tab: &str) -> Response {
    let tab = ["containers", "deployments", "environment", "git", "backups", "traffic"]
        .into_iter()
        .find(|known| *known == tab)
        .unwrap_or("general");
    Redirect::to(&format!("/workloads/coolify/{uuid}?tab={tab}")).into_response()
}

fn refused(me: &Signed, status: StatusCode, why: &str) -> Response {
    let body = format!("<p class=\"bad\">{}</p>", esc(why));
    (status, Html(layout("Reddedildi", Some(viewer(me, "workloads")), &body))).into_response()
}

/// One row of the engine's audit log. Not under `/workloads/`: that names an engine workload.
async fn audit(admin: &Admin, me: &Signed, uuid: &str, what: &str, status: u16) {
    let path = format!("/coolify/{uuid}/{what}");
    record(&admin.app, &me.actor.name, &Method::POST, &path, status).await;
}

/// Who may change what, before anything is looked at or sent.
async fn allowed(admin: &Admin, me: &Signed, uuid: &str, what: &str) -> Result<(), Response> {
    let why = if !is_resource_uuid(uuid) {
        return Err(refused(me, StatusCode::NOT_FOUND, "böyle bir kaynak yok"));
    } else if !me.actor.allows(Scope::Admin) {
        (403, "değişiklik için yönetici yetkili anahtarla giriş yap")
    } else if !admin.control.enabled() {
        (404, "buradan değişiklik yapma kapalı")
    } else if admin.protected.iter().any(|one| one == uuid) {
        (403, "korumalı: platformun kendi parçası, Coolify'dan yönet")
    } else if !admin.control.admit(&me.actor.name) {
        (429, "son bir dakikada çok fazla işlem yapıldı")
    } else {
        return Ok(());
    };
    audit(admin, me, uuid, what, why.0).await;
    let code = StatusCode::from_u16(why.0).unwrap_or(StatusCode::FORBIDDEN);
    Err(refused(me, code, why.1))
}

/// No `Debug`: it carries the 2FA code.
#[derive(Deserialize)]
pub struct UnlockForm {
    #[serde(default)]
    email: String,
    #[serde(default)]
    code: String,
    #[serde(default)]
    tab: String,
}

pub async fn unlock(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(uuid): Path<String>,
    Form(form): Form<UnlockForm>,
) -> Result<Response, Response> {
    allowed(&admin, &me, &uuid, "unlock").await?;
    let (email, code) = (form.email.trim(), form.code.trim());
    let shaped = !email.is_empty()
        && email.len() <= 254
        && code.len() == 6
        && code.bytes().all(|b| b.is_ascii_digit());
    let (status, ok, message) = if !shaped {
        (400, false, "E-postayı ve altı haneli kodu gir.".to_owned())
    } else {
        match admin.control.unlock(email, code).await {
            Ok((grant, left)) => {
                admin.sessions().set_grant(&me.id, grant, Instant::now() + left, Instant::now());
                (303, true, "Kilit açıldı, 10 dakika boyunca değişiklik yapabilirsin.".to_owned())
            }
            Err((status, why)) => (status, false, why),
        }
    };
    audit(&admin, &me, &uuid, "unlock", status).await;
    admin.sessions().set_flash(&me.id, &uuid, ok, message, Instant::now());
    Ok(back(&uuid, &form.tab))
}

/// No `Debug`: `value` is a secret.
#[derive(Deserialize)]
pub struct ActionForm {
    #[serde(default)]
    action: String,
    #[serde(default)]
    tab: String,
    #[serde(default)]
    confirm: String,
    #[serde(default)]
    branch: String,
    #[serde(default)]
    enabled: String,
    #[serde(default)]
    build_id: String,
    #[serde(default)]
    key: String,
    #[serde(default)]
    value: String,
    #[serde(default)]
    build_time: String,
}

/// The application's name in Coolify: what a typed confirmation of `stop` is compared with.
async fn app_name(admin: &Admin, uuid: &str) -> Option<String> {
    let data = coolify_data(&admin.coolify.get_now(false).await)?;
    let app = data.applications.iter().find(|a| a.get("uuid").is_some_and(|u| u == uuid))?;
    Some(app.get("name").cloned().unwrap_or_else(|| uuid.to_owned()))
}

/// The exact `params` of the request, or why it is not sent.
async fn params(admin: &Admin, uuid: &str, form: &ActionForm) -> Result<Value, &'static str> {
    let key = || {
        valid_env_key(&form.key).then_some(&form.key).ok_or("Bu geçerli bir değişken adı değil.")
    };
    Ok(match form.action.as_str() {
        "deploy" | "restart" | "start" => json!({}),
        "stop" => match app_name(admin, uuid).await {
            Some(name) if name == form.confirm => json!({}),
            _ => return Err("Yazdığın ad uygulamanın adıyla aynı değil."),
        },
        "set_branch" => {
            let branch = form.branch.trim();
            if branch.is_empty() || branch.len() > 100 {
                return Err("Bir dal adı gir.");
            }
            json!({ "branch": branch })
        }
        "set_auto_deploy" => match form.enabled.as_str() {
            "true" => json!({ "enabled": true }),
            "false" => json!({ "enabled": false }),
            _ => return Err("Açık mı kapalı mı seç."),
        },
        "rollback" => json!({ "buildId": form.build_id }),
        "env_set" => {
            // A browser sends a textarea's line breaks as CRLF.
            let value = form.value.replace("\r\n", "\n");
            json!({ "key": key()?, "value": value, "buildTime": form.build_time == "true" })
        }
        "env_remove" => {
            let key = key()?;
            if *key != form.confirm {
                return Err("Yazdığın ad değişkenin adıyla aynı değil.");
            }
            json!({ "key": key })
        }
        _ => return Err("Bilinmeyen işlem."),
    })
}

const ACTIONS: [&str; 7] =
    ["deploy", "restart", "stop", "start", "set_branch", "set_auto_deploy", "rollback"];
const ENV_ACTIONS: [&str; 2] = ["env_set", "env_remove"];

pub async fn control(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(uuid): Path<String>,
    Form(form): Form<ActionForm>,
) -> Result<Response, Response> {
    run(admin, me, uuid, form, &ACTIONS).await
}

/// Its own route because its body may be far larger than any other form.
pub async fn env(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(uuid): Path<String>,
    Form(form): Form<ActionForm>,
) -> Result<Response, Response> {
    run(admin, me, uuid, form, &ENV_ACTIONS).await
}

async fn run(
    admin: Admin,
    me: Signed,
    uuid: String,
    form: ActionForm,
    of_this_route: &[&'static str],
) -> Result<Response, Response> {
    let known = of_this_route.iter().copied().find(|a| *a == form.action);
    allowed(&admin, &me, &uuid, known.unwrap_or("unknown")).await?;
    let Some(action) = known else {
        return Err(refused(&me, StatusCode::BAD_REQUEST, "bilinmeyen işlem"));
    };
    // The audit row names the variable, never its value.
    let what = if ENV_ACTIONS.contains(&action) && valid_env_key(&form.key) {
        format!("{action}/{}", form.key)
    } else {
        action.to_owned()
    };
    let tab = form.tab.clone();
    // A task of its own: a browser that goes away neither cancels the change nor its audit row.
    let done = tokio::spawn(async move {
        let (status, ok, message) = perform(&admin, &me, &uuid, action, &form).await;
        audit(&admin, &me, &uuid, &what, status).await;
        admin.sessions().set_flash(&me.id, &uuid, ok, message, Instant::now());
        uuid
    });
    let uuid = done.await.map_err(super::failed)?;
    Ok(back(&uuid, &tab))
}

async fn perform(
    admin: &Admin,
    me: &Signed,
    uuid: &str,
    action: &str,
    form: &ActionForm,
) -> (u16, bool, String) {
    let params = match params(admin, uuid, form).await {
        Ok(params) => params,
        Err(why) => return (400, false, why.to_owned()),
    };
    let Some(grant) = admin.control.grant(admin, me) else {
        return (401, false, LOCKED.to_owned());
    };
    let Some(_busy) = admin.control.claim(uuid) else {
        return (409, false, "Bu uygulamada başka bir değişiklik hâlâ sürüyor.".to_owned());
    };
    let outcome = admin.control.action(&grant, uuid, action, params, TIMEOUT).await;
    let (status, ok, message) = match outcome {
        Outcome::Locked => {
            admin.sessions().drop_grant(&me.id);
            return (401, false, LOCKED.to_owned());
        }
        Outcome::Done(message, _) => (303, true, message),
        Outcome::Failed(status, why) => (status, false, why),
    };
    if ok || status >= 500 {
        admin.coolify.refresh().await;
    }
    (status, ok, message)
}
