// SPDX-License-Identifier: FSL-1.1-ALv2
//! "Yeni veritabanı", "Veritabanı bağla" and a database's connection card. Creating and linking go
//! through `workloads::create` and `workloads::update`; the engine generates the password and
//! composes the URL at deploy (`spec.databases`), so no page here ever holds either.

use super::ops::{self, Confirm};
use super::ops_routes::{audit, finish, gate, typed};
use super::ops_view::{confirm_input, form};
use super::pages::{csrf_field, esc};
use super::ui::{card, dialog, empty, facts};
use super::{Admin, Signed, not_found, page};
use crate::access::Scope;
use crate::error::ApiError;
use crate::workloads;
use axum::Json;
use axum::extract::{Extension, Form, Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use contract::model::{Database, DatabaseEngine, Workload, valid_env_key, valid_workload_id};
use contract::store;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::fmt::Write;

fn engine_name(engine: DatabaseEngine) -> &'static str {
    match engine {
        DatabaseEngine::Postgres => "PostgreSQL",
        DatabaseEngine::Redis => "Redis",
        DatabaseEngine::Valkey => "Valkey",
        DatabaseEngine::Mysql => "MySQL",
        DatabaseEngine::Mariadb => "MariaDB",
        DatabaseEngine::Mongodb => "MongoDB",
    }
}

fn default_env(engine: DatabaseEngine) -> &'static str {
    match engine {
        DatabaseEngine::Redis | DatabaseEngine::Valkey => "REDIS_URL",
        DatabaseEngine::Mongodb => "MONGODB_URL",
        _ => "DATABASE_URL",
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct CreateForm {
    id: String,
    /// `<engine>:<version>`.
    engine: String,
    memory_mb: String,
    cpus: String,
}

/// The body for `workloads::create`: no password, so the engine generates one.
fn create_body(form: &CreateForm) -> Result<Value, &'static str> {
    let (engine, version) = form.engine.split_once(':').ok_or("veritabanı türünü seç")?;
    let mut limits = Map::new();
    let memory = form.memory_mb.trim();
    if !memory.is_empty() {
        let mb: u64 = memory.parse().map_err(|_| "bellek sınırı MB olarak tam sayı olmalı")?;
        limits.insert("memory_mb".into(), json!(mb));
    }
    let cpus = form.cpus.trim().replace(',', ".");
    if !cpus.is_empty() {
        let n = cpus.parse::<f64>().ok().filter(|n| n.is_finite());
        limits.insert("cpus".into(), json!(n.ok_or("işlemci sınırı sayı olmalı")?));
    }
    Ok(json!({
        "id": form.id.trim(),
        "spec": { "database": { "engine": engine, "version": version }, "limits": limits },
    }))
}

fn create_view(csrf: &str, filled: &CreateForm, wrong: Option<&str>) -> String {
    let mut out = String::from("<h1>Yeni veritabanı</h1>");
    if let Some(why) = wrong {
        let why = esc(why);
        let _ = write!(out, "<p class=\"bad\" role=\"alert\">Veritabanı oluşturulmadı: {why}</p>");
    }
    let mut options = String::new();
    for engine in DatabaseEngine::ALL {
        let tag = serde_json::to_value(engine).ok();
        let tag = tag.as_ref().and_then(Value::as_str).unwrap_or_default();
        for version in engine.versions() {
            let value = format!("{tag}:{version}");
            let on = if value == filled.engine { " selected" } else { "" };
            let name = engine_name(engine);
            let _ = write!(options, "<option value=\"{value}\"{on}>{name} {version}</option>");
        }
    }
    let inner = format!(
        "<p><label>Kimlik (küçük harf, rakam, tire)<br><input name=\"id\" value=\"{}\" required \
         maxlength=\"40\" autocomplete=\"off\"></label></p>\
         <p><label>Tür ve sürüm<br><select name=\"engine\">{options}</select></label></p>\
         <p><label>Bellek sınırı (MB, boş olabilir)<br><input name=\"memory_mb\" value=\"{}\" \
         inputmode=\"numeric\"></label></p>\
         <p><label>İşlemci sınırı (çekirdek, boş olabilir)<br><input name=\"cpus\" value=\"{}\" \
         inputmode=\"decimal\"></label></p>\
         <p class=\"hint\">Parolayı sunucu üretir ve hiçbir sayfada gösterilmez. Otomatik yedek, \
         oluşturduktan sonra veritabanının Yedekler sekmesinden açılır.</p>\
         <button class=\"primary\">Veritabanı oluştur</button>",
        esc(&filled.id),
        esc(&filled.memory_mb),
        esc(&filled.cpus),
    );
    let _ = write!(
        out,
        "<form method=\"post\" action=\"/workloads/new/database\" class=\"ops-form\">{}{inner}</form>",
        csrf_field(csrf)
    );
    out
}

/// `GET /workloads/new/database`.
pub async fn create_page(Extension(me): Extension<Signed>) -> Response {
    if !me.actor.allows(Scope::Write) {
        let body = "<p>Veritabanı oluşturmak için write yetkisi gerekir.</p>";
        let mut response = page(&me, "workloads", "Yeni veritabanı", body);
        *response.status_mut() = StatusCode::FORBIDDEN;
        return response;
    }
    let blank = CreateForm { engine: "postgres:18".into(), ..CreateForm::default() };
    let body = create_view(&me.csrf, &blank, None);
    page(&me, "workloads", "Yeni veritabanı", &body)
}

/// `POST /workloads/new/database`.
pub async fn create(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Form(fields): Form<CreateForm>,
) -> Response {
    let id = fields.id.trim().to_owned();
    let path =
        format!("/workloads/{}/create", if valid_workload_id(&id) { id.as_str() } else { "-" });
    if let Err(response) = gate(&admin, &me, &id, Scope::Write, Confirm::NotNeeded, &path).await {
        return response;
    }
    let outcome = async {
        let body = create_body(&fields).map_err(ApiError::bad_request)?;
        let body = Json(typed(body)?);
        let _ =
            workloads::create(State(admin.app.clone()), Extension(me.actor.clone()), None, body)
                .await?;
        Ok::<_, ApiError>("database_created")
    }
    .await;
    if let Err(error) = &outcome {
        audit(&admin, &me, &path, error.status().as_u16()).await;
        let body = create_view(&me.csrf, &fields, Some(error.detail()));
        let mut response = page(&me, "workloads", "Yeni veritabanı", &body);
        *response.status_mut() = error.status();
        return response;
    }
    finish(&admin, &me, &id, &path, outcome).await
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
pub struct LinkForm {
    database: String,
    /// Empty: the engine's usual name.
    env: String,
    confirm: String,
}

/// `POST /workloads/{id}/databases`: adds `spec.databases`. A variable of that name (stored,
/// linked or from a shared set) is overridden only with the workload id typed.
pub async fn link(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(id): Path<String>,
    Form(fields): Form<LinkForm>,
) -> Response {
    if !valid_workload_id(&id) {
        return not_found(&me);
    }
    let path = format!("/workloads/{id}/databases");
    if let Err(response) = gate(&admin, &me, &id, Scope::Write, Confirm::NotNeeded, &path).await {
        return response;
    }
    let outcome = async {
        let client = admin.app.pool.get().await?;
        let current = workloads::load(&client, &id).await?;
        let target = fields.database.trim();
        let found = store::get_workload(&client, target).await?;
        let Some(database) = found.and_then(|w| w.spec.database) else {
            return Err(ApiError::bad_request("listeden bir veritabanı seç"));
        };
        let env = match fields.env.trim() {
            "" => default_env(database.engine),
            name => name,
        };
        if !valid_env_key(env) {
            return Err(ApiError::bad_request("değişken adı geçersiz (PORT de kullanılamaz)"));
        }
        let mut spec = current.spec;
        let taken = spec.databases.iter().any(|link| link.env.as_deref() == Some(env))
            || store::env_entries(&client, &id).await?.iter().any(|(key, _)| key == env)
            || contract::shared::list(&client).await?.iter().any(|set| {
                set.workloads.contains(&id) && set.vars.iter().any(|(key, _)| key == env)
            });
        drop(client);
        if taken && ops::check(&id, true, Scope::Write, Confirm::Typed(&fields.confirm)).is_err() {
            return Err(ApiError::bad_request(format!(
                "{env} adında bir değişken zaten var. Üzerine yazmak için onay kutusuna \
                 uygulama kimliğini ({id}) aynen yaz"
            )));
        }
        spec.databases.retain(|link| link.env.as_deref() != Some(env));
        if spec.databases.iter().any(|link| link.id == target) {
            return Err(ApiError::bad_request("bu veritabanı bu uygulamaya zaten bağlı"));
        }
        spec.databases.push(typed(json!({ "id": target, "env": env }))?);
        let _ = workloads::update(
            State(admin.app.clone()),
            Extension(me.actor.clone()),
            None,
            Path(id.clone()),
            Json(typed(json!({ "spec": spec }))?),
        )
        .await?;
        Ok("database_linked")
    }
    .await;
    finish(&admin, &me, &id, &path, outcome).await
}

/// `POST /workloads/{id}/databases/{database}/unlink`: drops one `spec.databases` entry, with the
/// application's id typed. The database and its data are not touched.
pub async fn unlink(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path((id, database)): Path<(String, String)>,
    Form(fields): Form<LinkForm>,
) -> Response {
    if !valid_workload_id(&id) || !valid_workload_id(&database) {
        return not_found(&me);
    }
    let path = format!("/workloads/{id}/databases/{database}/unlink");
    let confirm = Confirm::Typed(&fields.confirm);
    if let Err(response) = gate(&admin, &me, &id, Scope::Write, confirm, &path).await {
        return response;
    }
    let outcome = async {
        let client = admin.app.pool.get().await?;
        let mut spec = workloads::load(&client, &id).await?.spec;
        drop(client);
        let before = spec.databases.len();
        spec.databases.retain(|link| link.id != database);
        if spec.databases.len() == before {
            return Err(ApiError::bad_request(format!("bu uygulamada {database} bağlantısı yok")));
        }
        let _ = workloads::update(
            State(admin.app.clone()),
            Extension(me.actor.clone()),
            None,
            Path(id.clone()),
            Json(typed(json!({ "spec": spec }))?),
        )
        .await?;
        Ok("database_unlinked")
    }
    .await;
    finish(&admin, &me, &id, &path, outcome).await
}

/// On an application's environment tab: what is linked, and the form. Linked variables are not
/// stored with the application, so the list of variables does not show them.
pub fn link_card(csrf: &str, can: bool, app: &Workload, all: &[Workload]) -> String {
    if app.spec.database.is_some() {
        return String::new();
    }
    let mut out = String::new();
    if !app.spec.databases.is_empty() {
        out.push_str("<ul class=\"rows\">");
        for (index, link) in app.spec.databases.iter().enumerate() {
            let remove = if can {
                let action =
                    format!("/workloads/{}/databases/{}/unlink", esc(&app.id), esc(&link.id));
                let inner =
                    format!("{}<button class=\"danger\">Kaldır</button>", confirm_input(&app.id));
                dialog(
                    &format!("unlink-{index}"),
                    "quiet",
                    "Bağlantıyı kaldır",
                    &format!("{} bağlantısı kaldırılsın mı?", link.id),
                    &format!(
                        "<p>Veritabanından hiçbir şey silinmez. Uygulamanın veritabanına erişimi \
                         hemen kapanır; değişken bir sonraki yayında veya yeniden başlatmada \
                         kalkar.</p>{}",
                        form(csrf, &action, &inner)
                    ),
                )
            } else {
                String::new()
            };
            let _ = write!(
                out,
                "<li><span class=\"mono grow\">{}</span><a class=\"mono\" href=\"/workloads/{1}\">{1}</a>{remove}</li>",
                esc(link.env.as_deref().unwrap_or("yalnız ağ erişimi")),
                esc(&link.id)
            );
        }
        out.push_str("</ul>");
    }
    if can {
        let options: String = all
            .iter()
            .filter(|w| !ops::is_automation(&w.id))
            .filter_map(|w| {
                let database = w.spec.database.as_ref()?;
                let id = esc(&w.id);
                let name = engine_name(database.engine);
                Some(format!("<option value=\"{id}\">{id} ({name} {})</option>", database.version))
            })
            .collect();
        if options.is_empty() {
            out.push_str(&empty("Bağlanacak veritabanı yok."));
            out.push_str("<p><a href=\"/workloads/new/database\">Yeni veritabanı</a></p>");
        } else {
            let inner = format!(
                "<label>Veritabanı<select name=\"database\">{options}</select></label>\
                 <label>Değişken adı (boşsa DATABASE_URL; Redis ve Valkey için REDIS_URL, \
                 MongoDB için MONGODB_URL)<input name=\"env\" maxlength=\"100\" \
                 autocomplete=\"off\"></label>\
                 <label>Bu adda değişken varsa, üzerine yazmak için <b class=\"mono\">{}</b> yaz\
                 <input name=\"confirm\" autocomplete=\"off\"></label>\
                 <button class=\"primary\">Veritabanı bağla</button>",
                esc(&app.id)
            );
            out.push_str(&form(csrf, &format!("/workloads/{}/databases", esc(&app.id)), &inner));
        }
    }
    if out.is_empty() {
        return out;
    }
    card(
        "Veritabanı bağlantıları",
        "Bağlantı adresini sunucu kurar ve yayında değişken olarak ekler; burada gösterilmez.",
        &out,
    )
}

/// On a database's page: how an application reaches it. No password, no URL.
pub fn connection(id: &str, database: &Database, apps: &[String]) -> String {
    let mono = |text: &str| format!("<span class=\"mono\">{}</span>", esc(text));
    let (user, name) = database.account();
    let linked = apps
        .iter()
        .map(|app| {
            format!("<a class=\"mono\" href=\"/workloads/{0}?tab=environment\">{0}</a>", esc(app))
        })
        .collect::<Vec<_>>()
        .join(", ");
    let rows = [
        ("Sunucu adı", mono(id)),
        ("Port", database.port().to_string()),
        ("Veritabanı adı", mono(name)),
        ("Kullanıcı", mono(user)),
        ("Bağlı uygulamalar", if linked.is_empty() { "Yok".to_owned() } else { linked }),
    ];
    card(
        "Bağlantı bilgileri",
        "Yalnız bağlı uygulamalar erişebilir. Bağlamak için uygulamanın Ortam değişkenleri sekmesini kullan.",
        &facts(&rows),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn filled(engine: &str, memory: &str, cpus: &str) -> CreateForm {
        CreateForm {
            id: "db".into(),
            engine: engine.into(),
            memory_mb: memory.into(),
            cpus: cpus.into(),
        }
    }

    #[test]
    fn the_form_becomes_a_body_without_a_password() {
        let body = create_body(&filled("postgres:18", " 512 ", "0,5")).unwrap();
        assert_eq!(
            body,
            json!({"id": "db", "spec": {
                "database": {"engine": "postgres", "version": "18"},
                "limits": {"memory_mb": 512, "cpus": 0.5}}})
        );
        for bad in
            [filled("postgres", "", ""), filled("redis:8", "x", ""), filled("redis:8", "", "NaN")]
        {
            assert!(create_body(&bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn every_offered_version_is_accepted_and_the_card_matches_the_url() {
        let html = create_view("tok", &CreateForm::default(), None);
        for engine in DatabaseEngine::ALL {
            for version in engine.versions() {
                let database = Database { engine, version: (*version).to_owned() };
                let spec = contract::model::Spec {
                    database: Some(database.clone()),
                    ..Default::default()
                };
                let mut spec = spec;
                spec.apply_database();
                spec.validate().unwrap();
                assert!(html.contains(&format!("{} {version}</option>", engine_name(engine))));
                let (user, name) = database.account();
                let url = database.url("db", "x");
                assert!(url.contains(&format!("//{user}:x@db:{}/{name}", database.port())));
                assert!(!connection("db", &database, &[]).contains("://"));
            }
        }
    }
}
