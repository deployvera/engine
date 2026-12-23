// SPDX-License-Identifier: FSL-1.1-ALv2
//! "Yeni servis" and the "Servis" tab: a Compose text stored in the engine, its routes and its
//! files. Every change needs the `admin` scope and goes through the `/v1` handlers, which stay the
//! only place that validates. A file's content is drawn on its own page only, for an administrator,
//! and every such look is an audit row.

use super::ops::{self, Confirm};
use super::ops_routes::{audit, finish, gate, refusal, typed};
use super::ops_view::{confirm_input, form};
use super::pages::{csrf_field, esc};
use super::ui::{card, dialog, empty, icon};
use super::{Admin, Signed, not_found, page};
use crate::access::{Scope, record};
use crate::error::ApiError;
use crate::{files, releases, workloads};
use axum::Json;
use axum::extract::{Extension, Form, Path, Query, State};
use axum::http::{Method, StatusCode};
use axum::response::Response;
use contract::files::{FileEntry, MAX_FILE_BYTES, MAX_FILES};
use contract::model::{
    ComposeRoute, EnvScope, MAX_COMPOSE_TEXT_BYTES, Workload, valid_workload_id,
};
use contract::store;
use serde::Deserialize;
use serde_json::{Value, json};
use std::fmt::Write;

/// The largest text or file, urlencoded: at worst every byte becomes three.
pub const SERVICE_FORM_LIMIT: usize = 256 * 1024;

/// A ready Compose text; the operator can change everything before saving.
struct Template {
    key: &'static str,
    name: &'static str,
    text: &'static str,
    route: &'static str,
    env: &'static str,
}

impl Template {
    fn form(&self) -> ServiceForm {
        ServiceForm {
            id: self.key.into(),
            text: self.text.into(),
            routes: self.route.into(),
            env: self.env.into(),
            confirm: String::new(),
        }
    }
}

const TEMPLATES: [Template; 2] = [
    Template {
        key: "glitchtip",
        name: "GlitchTip",
        text: include_str!("templates/glitchtip.yml"),
        route: "web:8000 ",
        env: "SECRET_KEY=\nPOSTGRES_PASSWORD=\nGLITCHTIP_DOMAIN=https://",
    },
    Template {
        key: "uptime-kuma",
        name: "Uptime Kuma",
        text: include_str!("templates/uptime-kuma.yml"),
        route: "uptime-kuma:3001 ",
        env: "",
    },
];

/// No `Debug`: the variables hold secrets.
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct ServiceForm {
    id: String,
    text: String,
    routes: String,
    env: String,
    confirm: String,
}

/// Browsers send the line breaks of a text area as CRLF.
fn unix(text: &str) -> String {
    text.replace("\r\n", "\n")
}

/// `servis:port alanadı alanadı`, one route a line, as `spec.compose.routes`.
fn routes_of(text: &str) -> Result<Value, String> {
    let mut routes = Vec::new();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let mut words = line.split(|c: char| c.is_whitespace() || c == ',');
        let target = words.next().and_then(|word| word.split_once(':'));
        let hosts: Vec<&str> = words.filter(|word| !word.is_empty()).collect();
        let route = target.and_then(|(service, port)| Some((service, port.parse::<u16>().ok()?)));
        let (Some((service, port)), false) = (route, hosts.is_empty()) else {
            return Err(format!("adres satırı \"servis:port alanadı\" biçiminde olmalı: {line}"));
        };
        routes.push(json!({ "service": service, "port": port, "hosts": hosts }));
    }
    Ok(json!(routes))
}

fn routes_text(routes: &[ComposeRoute]) -> String {
    let line = |r: &ComposeRoute| format!("{}:{} {}", r.service, r.port, r.hosts.join(" "));
    routes.iter().map(line).collect::<Vec<_>>().join("\n")
}

/// `AD=değer` lines. The message names the line, never what is on it.
fn env_of(text: &str) -> Result<Vec<(String, String)>, String> {
    let text = unix(text);
    let lines = text.lines().enumerate().filter(|(_, line)| !line.trim().is_empty());
    lines
        .map(|(index, line)| {
            let (key, value) = line.split_once('=').ok_or_else(|| {
                format!("değişkenlerin {}. satırı AD=değer biçiminde olmalı", index + 1)
            })?;
            Ok((key.trim().to_owned(), value.to_owned()))
        })
        .collect()
}

fn area(label: &str, name: &str, rows: u32, value: &str, more: &str) -> String {
    format!(
        "<p><label>{label}<textarea name=\"{name}\" rows=\"{rows}\" autocomplete=\"off\" \
         spellcheck=\"false\" {more}>\n{}</textarea></label></p>",
        esc(value)
    )
}

const TEXT_HINT: &str = "Yalnız hazır imajlar çalışır (build ve sunucudan klasör bağlama yok). \
     Metin panelde ve API'de görünür: parolaları metne yazma, ortam değişkenine koyup metinde \
     ${AD} olarak kullan.";

fn text_fields(text: &str, routes: &str) -> String {
    let size = format!("class=\"code\" required maxlength=\"{MAX_COMPOSE_TEXT_BYTES}\"");
    let mut out = area("Compose metni", "text", 22, text, &size);
    let _ = write!(out, "<p class=\"hint\">{TEXT_HINT}</p>");
    out.push_str(&area(
        "Adresler (her satıra bir tane: servis:port alan adı; dışarı açılmayacaksa boş)",
        "routes",
        3,
        routes,
        "class=\"code\" placeholder=\"web:8000 hata.example.com\"",
    ));
    out
}

/// The form with what it is filled with, and what was wrong with the last attempt.
fn create_view(csrf: &str, filled: &ServiceForm, wrong: Option<&str>) -> String {
    let mut out = String::from("<h1>Yeni servis</h1>");
    if let Some(why) = wrong {
        let _ =
            write!(out, "<p class=\"bad\" role=\"alert\">Servis oluşturulmadı: {}</p>", esc(why));
    }
    out.push_str("<p>Hazır metin:");
    for ready in &TEMPLATES {
        let _ = write!(
            out,
            " <a class=\"btn\" href=\"/workloads/new/service?template={}\">{}</a>",
            ready.key, ready.name
        );
    }
    let _ = write!(
        out,
        "</p><form method=\"post\" action=\"/workloads/new/service\" class=\"ops-form wide\">{}\
         <p><label>Kimlik (küçük harf, rakam, tire)<input name=\"id\" value=\"{}\" required \
         maxlength=\"40\" autocomplete=\"off\"></label></p>{}{}\
         <p class=\"hint\">Değerler kaydedildikten sonra bir daha gösterilmez.</p>\
         <p><button class=\"primary\">Servis oluştur</button></p></form>",
        csrf_field(csrf),
        esc(&filled.id),
        text_fields(&filled.text, &filled.routes),
        area(
            "Ortam değişkenleri (her satıra bir tane: AD=değer)",
            "env",
            5,
            &filled.env,
            "class=\"code\""
        ),
    );
    out
}

/// The form again after a refusal, so that nothing typed is lost except the variables' values: no
/// page ever shows one.
fn again(me: &Signed, form: ServiceForm, status: StatusCode, why: &str) -> Response {
    let named = |line: &str| line.split_once('=').map(|(name, _)| format!("{}=", name.trim()));
    let env = form.env.lines().filter_map(named).collect::<Vec<_>>().join("\n");
    let why = if env.is_empty() {
        why.to_owned()
    } else {
        format!("{why}. Değişkenlerin değerlerini yeniden yaz.")
    };
    let filled = ServiceForm { text: unix(&form.text), env, ..form };
    let body = create_view(&me.csrf, &filled, Some(&why));
    let mut response = page(me, "workloads", "Yeni servis", &body);
    *response.status_mut() = status;
    response
}

#[derive(Deserialize)]
pub struct Chosen {
    template: Option<String>,
}

/// `GET /workloads/new/service`.
pub async fn create_page(
    Extension(me): Extension<Signed>,
    Query(chosen): Query<Chosen>,
) -> Response {
    if !me.actor.allows(Scope::Admin) {
        let body = "<p>Servis oluşturmak için admin yetkisi gerekir.</p>";
        let mut response = page(&me, "workloads", "Yeni servis", body);
        *response.status_mut() = StatusCode::FORBIDDEN;
        return response;
    }
    let template = TEMPLATES.iter().find(|t| Some(t.key) == chosen.template.as_deref());
    let filled = template.map_or_else(ServiceForm::default, Template::form);
    page(&me, "workloads", "Yeni servis", &create_view(&me.csrf, &filled, None))
}

/// `POST /workloads/new/service`.
pub async fn create(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Form(form): Form<ServiceForm>,
) -> Response {
    let id = form.id.trim().to_owned();
    let path =
        format!("/workloads/{}/create", if valid_workload_id(&id) { id.as_str() } else { "-" });
    if let Err(response) = gate(&admin, &me, &id, Scope::Admin, Confirm::NotNeeded, &path).await {
        if !me.actor.allows(Scope::Admin) {
            return response;
        }
        let why = "kimlik yalnız küçük harf, rakam ve tire içerebilir";
        return again(&me, form, response.status(), why);
    }
    let outcome = async {
        // Judged before the workload exists, so a bad line leaves nothing half made.
        let vars = env_of(&form.env)
            .map_err(ApiError::bad_request)?
            .into_iter()
            .map(|(key, value)| releases::checked(key, value, EnvScope::Runtime))
            .collect::<Result<Vec<_>, _>>()?;
        if vars.len() > releases::MAX_ENV_VARS {
            return Err(ApiError::bad_request("değişken sayısı sınırı aşıyor"));
        }
        let routes = routes_of(&form.routes).map_err(ApiError::bad_request)?;
        let body = json!({
            "id": id,
            "spec": { "strategy": "compose", "compose": { "text": unix(&form.text), "routes": routes } },
        });
        let _ = workloads::create(
            State(admin.app.clone()),
            Extension(me.actor.clone()),
            None,
            Json(typed(body)?),
        )
        .await?;
        let client = admin.app.pool.get().await?;
        for var in &vars {
            store::set_env_var(&client, &id, var).await?;
        }
        Ok::<_, ApiError>("service_created")
    }
    .await;
    if let Err(error) = &outcome {
        audit(&admin, &me, &path, error.status().as_u16()).await;
        return again(&me, form, error.status(), error.detail());
    }
    finish(&admin, &me, &id, &path, outcome).await
}

/// `POST /workloads/{id}/compose`: the text and the routes.
pub async fn save(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(id): Path<String>,
    Form(form): Form<ServiceForm>,
) -> Response {
    if !valid_workload_id(&id) {
        return not_found(&me);
    }
    let path = format!("/workloads/{id}/compose");
    if let Err(response) = gate(&admin, &me, &id, Scope::Admin, Confirm::NotNeeded, &path).await {
        return response;
    }
    let outcome = async {
        let client = admin.app.pool.get().await?;
        let current = workloads::load(&client, &id).await?;
        drop(client);
        if current.spec.compose_text().is_none() {
            return Err(ApiError::bad_request("bu uygulamanın saklı bir Compose metni yok"));
        }
        let mut spec = serde_json::to_value(&current.spec).map_err(ApiError::internal)?;
        let routes = routes_of(&form.routes).map_err(ApiError::bad_request)?;
        let (text, stored) = (json!(unix(&form.text)), &mut spec["compose"]);
        if stored["routes"] != routes {
            // The same rule as for an app's hosts: live traffic moves.
            ops::check(&id, true, Scope::Admin, Confirm::Typed(&form.confirm))
                .map_err(|refused| ApiError::bad_request(refused.why))?;
        } else if stored["text"] == text {
            return Ok("unchanged");
        }
        (stored["text"], stored["routes"]) = (text, routes);
        let _ = workloads::update(
            State(admin.app.clone()),
            Extension(me.actor.clone()),
            None,
            Path(id.clone()),
            Json(typed(json!({ "spec": spec }))?),
        )
        .await?;
        Ok("service_saved")
    }
    .await;
    finish(&admin, &me, &id, &path, outcome).await
}

/// No `Debug`: the content may be a secret.
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct FileForm {
    service: String,
    path: String,
    content: String,
    confirm: String,
}

/// `POST /workloads/{id}/files/{save|remove}`.
pub async fn file(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path((id, verb)): Path<(String, String)>,
    Form(form): Form<FileForm>,
) -> Response {
    if !["save", "remove"].contains(&verb.as_str()) || !valid_workload_id(&id) {
        return not_found(&me);
    }
    let path = format!("/workloads/{id}/files/{verb}");
    let confirm = if verb == "remove" { Confirm::Typed(&form.confirm) } else { Confirm::NotNeeded };
    if let Err(response) = gate(&admin, &me, &id, Scope::Admin, confirm, &path).await {
        return response;
    }
    let (service, at) = (form.service.trim().to_owned(), form.path.trim().to_owned());
    let (app, target) = (State(admin.app.clone()), Path(id.clone()));
    let outcome = if verb == "remove" {
        files::remove(app, target, Query(files::Place { service, path: at }))
            .await
            .map(|_| "file_removed")
    } else {
        let file = contract::files::ServiceFile { service, path: at, content: unix(&form.content) };
        files::put(app, target, Json(file)).await.map(|_| "file_saved")
    };
    finish(&admin, &me, &id, &path, outcome).await
}

/// `GET /workloads/{id}/files/open?service=&path=`: one file, ready to edit.
pub async fn open_file(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(id): Path<String>,
    Query(place): Query<files::Place>,
) -> Response {
    if !valid_workload_id(&id) {
        return not_found(&me);
    }
    if !me.actor.allows(Scope::Admin) {
        let path = format!("/workloads/{id}/files/open");
        record(&admin.app, &me.actor.name, &Method::GET, &path, 403).await;
        let why = "Dosya içeriğini görmek için admin yetkisi gerekir.";
        return refusal(&me, StatusCode::FORBIDDEN, why, &id);
    }
    let file = match files::read(&admin.app, &me.actor, &id, &place).await {
        Ok(file) => file,
        Err(error) if error.status() == StatusCode::NOT_FOUND => {
            return refusal(&me, error.status(), "Böyle bir dosya yok.", &id);
        }
        Err(error) => return refusal(&me, error.status(), error.detail(), &id),
    };
    let entry = FileEntry { service: file.service, path: file.path, bytes: 0 };
    let body = format!(
        "<p><a href=\"/workloads/{}?tab=service\">&larr; Servis</a></p>{}",
        esc(&id),
        card(
            &format!("<span class=\"mono\">{}</span>", esc(&entry.path)),
            &format!(
                "{} parçasının dosyası. Kaydedilen içerik bir sonraki yayında geçerli olur.",
                esc(&entry.service)
            ),
            &format!(
                "<div class=\"fileedit\">{}</div>",
                file_form(&me.csrf, &id, Some((&entry, &file.content)))
            ),
        )
    );
    page(&me, "projects", &format!("{id}: {}", entry.path), &body)
}

/// The fields of one file; `known` is the one that is open, with its content.
fn file_form(csrf: &str, id: &str, known: Option<(&FileEntry, &str)>) -> String {
    let place = match known {
        Some((file, _)) => hidden_place(file),
        None => "<label>Servis (metindeki adı)<input name=\"service\" required maxlength=\"63\" \
             autocomplete=\"off\" placeholder=\"web\"></label><label>Konteynerdeki yol\
             <input name=\"path\" required maxlength=\"255\" autocomplete=\"off\" \
             placeholder=\"/code/templates/ornek.html\"></label>"
            .to_owned(),
    };
    let inner = format!(
        "{place}<label>İçerik (en çok {} KB)<textarea class=\"code\" name=\"content\" rows=\"{}\" \
         autocomplete=\"off\" spellcheck=\"false\">\n{}</textarea></label>\
         <button class=\"primary\">Kaydet</button>",
        MAX_FILE_BYTES / 1024,
        if known.is_some() { 24 } else { 8 },
        esc(known.map_or("", |(_, content)| content)),
    );
    form(csrf, &format!("/workloads/{}/files/save", esc(id)), &inner)
}

fn hidden_place(file: &FileEntry) -> String {
    format!(
        "<input type=\"hidden\" name=\"service\" value=\"{}\">\
         <input type=\"hidden\" name=\"path\" value=\"{}\">",
        esc(&file.service),
        esc(&file.path)
    )
}

fn files_card(csrf: &str, can: bool, id: &str, list: &[FileEntry]) -> String {
    let mut out = String::new();
    if can && list.len() < MAX_FILES {
        let face = format!("{} Dosya ekle", icon("plus"));
        let add = dialog("file-new", "primary", &face, "Dosya ekle", &file_form(csrf, id, None));
        let _ = write!(out, "<div class=\"acts\">{add}</div>");
    }
    if list.is_empty() {
        out.push_str(&empty("Bu serviste dosya yok."));
    } else {
        out.push_str("<ul class=\"rows\">");
    }
    for (index, file) in list.iter().enumerate() {
        let mut buttons = String::new();
        if can {
            let _ = write!(
                buttons,
                "<a class=\"btn quiet\" href=\"/workloads/{}/files/open?service={}&amp;path={}\">Aç ve düzenle</a>",
                esc(id),
                esc(&file.service),
                super::disks_view::query(&file.path)
            );
            let remove = format!(
                "{}{}<button class=\"danger\">Sil</button>",
                hidden_place(file),
                confirm_input(id)
            );
            buttons.push_str(&dialog(
                &format!("file-del-{index}"),
                "quiet",
                "Sil",
                &format!("{} silinsin mi?", file.path),
                &form(csrf, &format!("/workloads/{}/files/remove", esc(id)), &remove),
            ));
        }
        let _ = write!(
            out,
            "<li><span class=\"mono grow\">{}</span><span class=\"tag\">{}</span>\
             <small>{} bayt</small>{buttons}</li>",
            esc(&file.path),
            esc(&file.service),
            file.bytes
        );
    }
    if !list.is_empty() {
        out.push_str("</ul>");
    }
    card(
        "Dosyalar",
        "Konteynere salt okunur bağlanır. İçeriği yalnız admin açabilir ve her açılış kayıt defterine yazılır. Değişiklik bir sonraki yayında geçerli olur.",
        &out,
    )
}

/// The "Servis" tab. `live` is the text of the running release.
pub fn section(
    csrf: &str,
    can: bool,
    w: &Workload,
    list: &[FileEntry],
    live: Option<&str>,
) -> String {
    let Some(compose) = &w.spec.compose else { return String::new() };
    let text = compose.text.as_deref().unwrap_or_default();
    let routes = routes_text(&compose.routes);
    let mut inner = if can {
        format!(
            "<form method=\"post\" action=\"/workloads/{0}/compose\" class=\"ops-form wide\">{1}{2}\
             <p><label>Adresleri değiştirdiysen <b class=\"mono\">{0}</b> yaz\
             <input name=\"confirm\" autocomplete=\"off\"></label></p>\
             <p><button class=\"primary\">Kaydet</button></p></form>",
            esc(&w.id),
            csrf_field(csrf),
            text_fields(text, &routes)
        )
    } else {
        format!("<pre>{}</pre><p>Adresler:</p><pre>{}</pre>", esc(text), esc(&routes))
    };
    if let Some(live) = live.filter(|live| *live != text) {
        let _ = write!(
            inner,
            "<details class=\"more\"><summary>Yayındaki sürümün metni farklı</summary>\
             <pre>{}</pre></details>",
            esc(live)
        );
    }
    card(
        "Compose metni",
        "Kaydedilen metin bir sonraki yayında çalışır. Eski sürüme dönünce o sürümün metni ve dosyaları çalışır.",
        &inner,
    ) + &files_card(csrf, can, &w.id, list)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn route_lines_become_routes_and_come_back() {
        let routes =
            routes_of("web:8000 a.example.com, b.example.com\r\n\n api:80 c.example.com ").unwrap();
        assert_eq!(
            routes,
            json!([{"service": "web", "port": 8000, "hosts": ["a.example.com", "b.example.com"]},
                   {"service": "api", "port": 80, "hosts": ["c.example.com"]}])
        );
        let parsed: Vec<ComposeRoute> = serde_json::from_value(routes.clone()).unwrap();
        assert_eq!(routes_of(&routes_text(&parsed)).unwrap(), routes);
        for bad in ["web a.example.com", "web:x a.example.com", "web:80", "web:70000 a.example.com"]
        {
            assert!(routes_of(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn variable_lines_are_split_once_and_a_bad_line_is_not_repeated() {
        let vars = env_of("A=1=2\r\n\r\n B =x y\n").unwrap();
        assert_eq!(vars, [("A".into(), "1=2".into()), ("B".to_owned(), "x y".to_owned())]);
        let error = env_of("A=1\nhunter2").unwrap_err();
        assert!(error.contains("2. satır") && !error.contains("hunter2"));
    }

    #[test]
    fn a_ready_text_fits_the_limits_and_asks_for_its_secrets() {
        for t in &TEMPLATES {
            assert!(t.text.len() < MAX_COMPOSE_TEXT_BYTES && !t.text.contains("ports:"));
            assert!(routes_of(&format!("{}x.example.com", t.route)).is_ok());
            for (name, _) in env_of(t.env).unwrap() {
                assert!(t.text.contains(&format!("${{{name}:?}}")), "{name}");
            }
            assert!(create_view("tok", &t.form(), None).contains(t.route));
        }
    }
}
