// SPDX-License-Identifier: FSL-1.1-ALv2
//! "Kopyala": a new workload with the settings of an existing app, service or database. Never its
//! domains, disks' data, git access or push deploy; variables, files and database links only on
//! request. The copy is made stopped, so a crash in the middle leaves nothing running: delete it
//! and copy again.

use super::ops::{self, Confirm};
use super::ops_routes::{audit, finish, gate, refusal, typed};
use super::organize::{self, is_customer};
use super::pages::{self, csrf_field, esc, without_userinfo};
use super::ui::crumbs;
use super::{Admin, Signed, failed, not_found, page};
use crate::access::Scope;
use crate::error::ApiError;
use crate::{lifecycle, workloads};
use axum::Json;
use axum::extract::{Extension, Form, Path, State};
use axum::http::StatusCode;
use axum::response::Response;
use contract::model::{RUNTIME_PREFIX, Source, Spec, Workload, valid_workload_id};
use contract::projects::{self, Place};
use contract::store;
use serde_json::json;
use std::collections::HashMap;
use std::fmt::Write;

type Fields = HashMap<String, String>;

fn field<'a>(fields: &'a Fields, name: &str) -> &'a str {
    fields.get(name).map_or("", |v| v.trim())
}

/// The settings the copy starts with. `routes` are the new names of each Compose route, by its
/// position; a route left without a name is dropped.
fn settings(spec: &Spec, links: bool, routes: &[Vec<String>]) -> Spec {
    let mut spec = spec.clone();
    // What names the original's domains, belongs to a customer's limits or is set by hand.
    spec.edge.noindex_hosts.clear();
    spec.edge.maintenance = None;
    spec.www_redirect = None;
    spec.cgroup_parent = None;
    spec.vpn_port = None;
    if !links {
        spec.databases.clear();
    }
    if let Some(compose) = &mut spec.compose {
        let mut names = routes.iter();
        compose.routes.retain_mut(|route| {
            route.hosts = names.next().cloned().unwrap_or_default();
            !route.hosts.is_empty()
        });
    }
    spec
}

/// The source without a user name or password inside its address.
fn source(source: Option<&Source>) -> Option<Source> {
    source.cloned().map(|mut source| {
        match &mut source {
            Source::Git { url, .. } => *url = without_userinfo(url),
            Source::Image { image } => *image = without_userinfo(image),
        }
        source
    })
}

fn names(text: &str) -> Vec<String> {
    text.split(|c: char| c.is_whitespace() || c == ',')
        .filter(|h| !h.is_empty())
        .map(str::to_owned)
        .collect()
}

fn view(
    me: &Signed,
    w: &Workload,
    list: &[projects::Project],
    place: Option<&Place>,
    fields: &Fields,
    wrong: Option<&str>,
) -> String {
    let id = esc(&w.id);
    let mut out = crumbs(&[
        (Some("/projects".to_owned()), "Projeler".to_owned()),
        (Some(format!("/workloads/{}", w.id)), w.id.clone()),
        (None, "Kopyala".to_owned()),
    ]);
    let _ = write!(out, "<h1>{id}: kopyala</h1>");
    if let Some(why) = wrong {
        out.push_str(&pages::alert(&format!("Kopyalanmadı: {why}")));
    }
    out.push_str(
        "<p>Aynı ayarlarla yeni bir kaynak açılır. <b>Kopyalanmayanlar:</b> alan adları, \
         disklerdeki veriler, depo erişim anahtarları, otomatik yayın ve yedek takvimi. Zamanlanmış \
         görevler kapalı olarak gelir.</p>",
    );
    if !w.spec.volumes.is_empty() || w.spec.compose.is_some() {
        let how = if w.spec.database.is_some() {
            " Verileri taşımak için önce yedek al, sonra kopyaya geri yükle (Yedekler sekmesi)."
        } else {
            ""
        };
        let _ = write!(out, "<p class=\"note\">Kopyanın diskleri boş başlar.{how}</p>");
    }
    if w.spec.edge.basic_auth.is_some() {
        out.push_str("<p class=\"hint\">Siteye parola koruması aynen kopyalanır.</p>");
    }
    let value = |name: &str| esc(field(fields, name));
    let tick = |name: &str, text: &str| {
        let on = if fields.contains_key(name) { " checked" } else { "" };
        format!(
            "<p><label class=\"tick\"><input type=\"checkbox\" name=\"{name}\" value=\"1\"{on}>{text}</label></p>"
        )
    };
    let chosen = match (fields.get("project"), place) {
        (Some(_), _) => {
            organize::wanted(field(fields, "project"), field(fields, "environment")).ok().flatten()
        }
        (None, place) => place.cloned(),
    };
    let _ = write!(
        out,
        "<form method=\"post\" action=\"/workloads/{id}/clone\" class=\"ops-form\">{}\
         <p><label>Yeni kimlik (küçük harf, rakam, tire)<input name=\"new_id\" maxlength=\"40\" \
         required value=\"{}\"></label></p>{}",
        csrf_field(&me.csrf),
        value("new_id"),
        organize::project_fields(list, chosen.as_ref()),
    );
    if let Some(compose) = &w.spec.compose {
        for (index, route) in compose.routes.iter().enumerate() {
            let name = format!("route_{index}");
            let _ = write!(
                out,
                "<p><label>{} için yeni alan adı (boşsa bu adres açılmaz)\
                 <input name=\"{name}\" value=\"{}\"></label></p>",
                esc(&route.service),
                value(&name)
            );
        }
    } else if w.spec.database.is_none() {
        let _ = write!(
            out,
            "<p><label>Yeni alan adı (isteğe bağlı)<input name=\"hosts\" value=\"{}\"></label></p>",
            value("hosts")
        );
    }
    if w.spec.database.is_none() {
        out.push_str(&tick("copy_env", "Ortam değişkenlerini ve dosyaları da kopyala"));
        out.push_str(
            "<p class=\"hint\">İşaretlersen parolalar ve gizli anahtarlar da kopyaya geçer.</p>",
        );
    } else {
        out.push_str("<p class=\"hint\">Kopya veritabanına yeni bir parola verilir.</p>");
    }
    if !w.spec.databases.is_empty() {
        out.push_str(&tick("copy_links", "Veritabanı bağlantılarını da kopyala"));
        out.push_str(
            "<p class=\"hint\">İşaretlersen kopya, asıl uygulamanın veritabanına yazar.</p>",
        );
    }
    if me.actor.allows(Scope::Deploy) {
        out.push_str(&tick("publish", "Hemen yayınla"));
    }
    let _ = write!(
        out,
        "<p class=\"hint\">İşaretlemezsen kopya durmuş olarak oluşturulur.</p>\
         <p><button class=\"primary\">Kopyayı oluştur</button> <a href=\"/workloads/{id}\">Vazgeç</a></p></form>"
    );
    out
}

/// The source of a copy: an existing workload of the operator's own.
async fn original(admin: &Admin, me: &Signed, id: &str) -> Result<Workload, Response> {
    let client = admin.app.pool.get().await.map_err(failed)?;
    let found = store::get_workload(&client, id).await.map_err(failed)?;
    let Some(found) = found else { return Err(not_found(me)) };
    if is_customer(id) || ops::is_automation(id) {
        let why = "müşteri uygulamaları, deneme derlemeleri ve PR önizlemeleri kopyalanamaz";
        return Err(refusal(me, StatusCode::FORBIDDEN, why, id));
    }
    Ok(found)
}

async fn form_page(
    admin: &Admin,
    me: &Signed,
    w: &Workload,
    fields: &Fields,
    wrong: Option<&str>,
) -> Result<Response, Response> {
    let client = admin.app.pool.get().await.map_err(failed)?;
    let list = projects::list(&client).await.map_err(failed)?;
    let places = projects::places(&client).await.map_err(failed)?;
    let body = view(me, w, &list, places.get(&w.id), fields, wrong);
    Ok(page(me, "projects", &format!("{}: kopyala", w.id), &body))
}

/// `GET /workloads/{id}/clone`.
pub async fn show(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(id): Path<String>,
) -> Result<Response, Response> {
    if !me.actor.allows(Scope::Write) {
        let why = "bu oturumun anahtarında write yetkisi yok";
        return Err(refusal(&me, StatusCode::FORBIDDEN, why, &id));
    }
    let found = original(&admin, &me, &id).await?;
    form_page(&admin, &me, &found, &Fields::new(), None).await
}

/// `POST /workloads/{id}/clone`.
pub async fn create(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(id): Path<String>,
    Form(fields): Form<Fields>,
) -> Result<Response, Response> {
    if !valid_workload_id(&id) {
        return Err(not_found(&me));
    }
    let path = format!("/workloads/{id}/clone");
    gate(&admin, &me, &id, Scope::Write, Confirm::NotNeeded, &path).await?;
    let found = match original(&admin, &me, &id).await {
        Ok(found) => found,
        Err(response) => {
            audit(&admin, &me, &path, response.status().as_u16()).await;
            return Err(response);
        }
    };
    match copy(&admin, &me, &found, &fields).await {
        Ok((new_id, code)) => Ok(finish(&admin, &me, &new_id, &path, Ok(code)).await),
        Err(error) => {
            audit(&admin, &me, &path, error.status().as_u16()).await;
            let status = error.status();
            let mut response =
                form_page(&admin, &me, &found, &fields, Some(error.detail())).await?;
            *response.status_mut() = status;
            Ok(response)
        }
    }
}

/// What is copied besides the settings, read before anything is made.
struct Extras {
    env: Vec<contract::model::EnvVar>,
    locks: Vec<String>,
    sets: Vec<String>,
    files: Vec<contract::files::ServiceFile>,
    tasks: Vec<contract::tasks::Task>,
}

async fn extras(admin: &Admin, id: &str, values: bool) -> Result<Extras, ApiError> {
    let client = admin.app.pool.get().await?;
    let tasks = contract::tasks::list(&client, id).await?;
    let mut extras = Extras { env: vec![], locks: vec![], sets: vec![], files: vec![], tasks };
    if values {
        extras.env = store::own_env(&client, id).await?;
        extras.locks = store::env_locks(&client, id).await?;
        extras.files = contract::files::contents(&client, id).await?;
        let sets = contract::shared::list(&client).await?;
        extras.sets = sets
            .into_iter()
            .filter(|s| s.workloads.iter().any(|w| w == id))
            .map(|s| s.name)
            .collect();
    }
    Ok(extras)
}

async fn fill(
    admin: &Admin,
    id: &str,
    extras: &Extras,
    place: Option<&Place>,
) -> Result<(), ApiError> {
    let client = admin.app.pool.get().await?;
    for var in &extras.env {
        store::set_env_var(&client, id, var).await?;
    }
    for key in &extras.locks {
        store::lock_env(&client, id, key).await?;
    }
    for set in &extras.sets {
        contract::shared::attach(&client, id, set, true).await?;
    }
    for file in &extras.files {
        contract::files::put(&client, id, file).await?;
    }
    for task in &extras.tasks {
        let input = contract::tasks::TaskInput { enabled: false, ..task.input.clone() };
        contract::tasks::put(&client, id, &task.name, &input).await?;
    }
    projects::place(&client, id, place).await?;
    Ok(())
}

async fn copy(
    admin: &Admin,
    me: &Signed,
    found: &Workload,
    fields: &Fields,
) -> Result<(String, &'static str), ApiError> {
    let new_id = field(fields, "new_id").to_owned();
    if !valid_workload_id(&new_id)
        || new_id.starts_with(RUNTIME_PREFIX)
        || ops::is_automation(&new_id)
    {
        return Err(ApiError::bad_request(
            "kimlik 1-40 küçük harf, rakam ve tire olmalı; dv-, shadow- ve pull-preview- ile başlayamaz",
        ));
    }
    let publish = fields.contains_key("publish");
    if publish && !me.actor.allows(Scope::Deploy) {
        return Err(ApiError::forbidden(Scope::Deploy.name()));
    }
    let place = organize::wanted(field(fields, "project"), field(fields, "environment"))?;
    let database = found.spec.database.is_some();
    // A database's variables are the engine's own: the copy gets a new password.
    let values = !database && fields.contains_key("copy_env");
    let extras = extras(admin, &found.id, values).await?;
    let credential = database || !extras.env.is_empty() || !extras.files.is_empty();
    if credential && !contract::secret::enabled() {
        return Err(ApiError::conflict(
            "gizli değerler şu an şifrelenemiyor (sunucuda ENGINE_SECRET_KEY_FILE ayarlı değil); \
             parola ve değişkenler kopyalanmaz. Değişken kutusunu boş bırakıp kopyalayabilirsin",
        ));
    }
    // Attaching a shared set is an admin's choice everywhere else too.
    if !extras.sets.is_empty() && !me.actor.allows(Scope::Admin) {
        return Err(ApiError::forbidden_because(
            "bu uygulama ortak değişken kullanıyor; değişkenlerle kopyalamak için admin gerekir"
                .to_owned(),
        ));
    }
    let routes: Vec<Vec<String>> = (0..found.spec.compose.as_ref().map_or(0, |c| c.routes.len()))
        .map(|index| names(field(fields, &format!("route_{index}"))))
        .collect();
    let spec = settings(&found.spec, fields.contains_key("copy_links"), &routes);
    let hosts =
        if database || spec.compose.is_some() { Vec::new() } else { names(field(fields, "hosts")) };
    let mut body = json!({ "id": new_id, "spec": spec, "hosts": hosts, "replicas": 0 });
    if !database {
        body["source"] = json!(source(found.source.as_ref()));
        body["port"] = json!(found.port);
    }
    let _ = workloads::create(
        State(admin.app.clone()),
        Extension(me.actor.clone()),
        None,
        Json(typed(body)?),
    )
    .await?;
    if let Err(error) = fill(admin, &new_id, &extras, place.as_ref()).await {
        // Half a copy helps nobody; it is stopped and ours, so it goes.
        let _ = workloads::remove(
            State(admin.app.clone()),
            Path(new_id),
            axum::extract::Query(workloads::RemoveQuery::default()),
        )
        .await;
        return Err(error);
    }
    if !publish {
        return Ok((new_id, "cloned"));
    }
    let _ = lifecycle::deploy(
        State(admin.app.clone()),
        Extension(me.actor.clone()),
        Path(new_id.clone()),
        None,
    )
    .await
    .map_err(|error| {
        ApiError::conflict(format!("{new_id} oluşturuldu ama yayınlanamadı: {}", error.detail()))
    })?;
    Ok((new_id, "cloned_deploy"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_takes_no_domains_links_or_customer_limits() {
        let spec: Spec = serde_json::from_value(json!({
            "strategy": "compose",
            "compose": {"routes": [
                {"service": "web", "port": 80, "hosts": ["a.example.com"]},
                {"service": "api", "port": 81, "hosts": ["b.example.com"]}]},
            "edge": {"noindex_hosts": ["a.example.com"]},
            "databases": [{"id": "db", "env": "DATABASE_URL"}],
            "cgroup_parent": "deployvera-dv0123456789abcdef0123456789abcdef.slice",
        }))
        .unwrap();
        let copy = settings(&spec, false, &[vec![], vec!["new.example.com".into()]]);
        let text = serde_json::to_string(&copy).unwrap();
        for gone in ["a.example.com", "b.example.com", "DATABASE_URL", "cgroup_parent"] {
            assert!(!text.contains(gone), "{gone}");
        }
        assert!(text.contains("new.example.com"));
        assert_eq!(settings(&spec, true, &[]).databases.len(), 1);
    }

    #[test]
    fn a_password_inside_the_address_is_not_copied() {
        let url = format!("https://bot:{}@git.example.com/o/a.git", "x".repeat(8));
        let from = Source::Git { url, git_ref: None, base_directory: None, dockerfile: None };
        let Some(Source::Git { url, .. }) = source(Some(&from)) else { panic!("git") };
        assert_eq!(url, "https://git.example.com/o/a.git");
    }
}
