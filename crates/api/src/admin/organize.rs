// SPDX-License-Identifier: FSL-1.1-ALv2
//! The operator's projects for the engine's own workloads, and the tags: the project pages, the
//! card on a workload's settings and the tag chips. A customer's workload (`dv-*`) is placed by
//! the DeployVera platform and cannot be moved here.

use super::bulk;
use super::ops::{self, Confirm};
use super::ops_routes::{audit, finish, gate, refusal, typed};
use super::ops_view::form;
use super::pages::{self, esc};
use super::ui::{card, crumbs, dialog, dot, empty, links};
use super::{Admin, Signed, failed, not_found, page};
use crate::access::Scope;
use crate::error::ApiError;
use crate::workloads;
use axum::Json;
use axum::extract::{Extension, Form, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use contract::model::{RUNTIME_PREFIX, Workload, valid_workload_id};
use contract::projects::{self, Place, Project};
use contract::store;
use serde::Deserialize;
use serde_json::json;
use std::collections::{BTreeSet, HashMap};
use std::fmt::Write;

/// A customer's workload: the platform owns it.
pub(super) fn is_customer(id: &str) -> bool {
    id.starts_with(RUNTIME_PREFIX)
}

/// For a value inside a query string.
pub(super) fn query_value(text: &str) -> String {
    text.bytes()
        .map(|b| match b {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' => char::from(b).into(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// One link per tag; the open one takes the filter away again. `base` ends ready for `tag=`.
pub(super) fn chips<'a>(
    tags: impl Iterator<Item = &'a String>,
    current: &str,
    base: &str,
) -> String {
    let mut all: BTreeSet<&str> = tags.map(String::as_str).collect();
    if !current.is_empty() {
        all.insert(current);
    }
    if all.is_empty() {
        return String::new();
    }
    let labels: Vec<(String, String, bool)> = all
        .into_iter()
        .map(|tag| {
            let on = tag == current;
            let value = if on { String::new() } else { query_value(tag) };
            (format!("{base}tag={value}"), format!("#{}", esc(tag)), on)
        })
        .collect();
    let entries: Vec<(String, &str, bool)> =
        labels.iter().map(|(href, text, on)| (href.clone(), text.as_str(), *on)).collect();
    links("pager", "Etiketler", &entries)
}

/// "Projelerim" on the Projects page.
pub(super) fn section(csrf: &str, can: bool, list: &[Project]) -> String {
    let mut out = String::from("<h2>Projelerim</h2>");
    if list.is_empty() {
        out.push_str(&empty("Henüz proje yok. Uygulamalarını gruplamak için bir proje aç."));
    } else {
        out.push_str("<div class=\"tiles\">");
        for p in list {
            let count = match p.workloads {
                0 => "Boş".to_owned(),
                n => format!("{n} kaynak"),
            };
            let _ = write!(
                out,
                "<a class=\"tile\" href=\"/projects/own/{}\"><strong>{}</strong><small>{count}</small></a>",
                p.id,
                esc(&p.name)
            );
        }
        out.push_str("</div>");
    }
    if can {
        let inner = "<label>Yeni proje adı<input name=\"name\" maxlength=\"60\" required></label>\
                     <button class=\"primary\">Proje oluştur</button>";
        out.push_str(&card("Yeni proje", "", &form(csrf, "/projects/own", inner)));
    }
    out
}

/// One line per workload of a project, with its tick box for the bulk actions.
fn row(w: &Workload, picks: Option<&bulk::Picks>) -> String {
    let (class, word) = pages::state_look(w);
    let tags: String = w.spec.tags.iter().map(|t| format!("<small>#{}</small>", esc(t))).collect();
    let tick = picks.map_or_else(String::new, |p| p.checkbox(&w.id));
    format!(
        "<li>{tick}<a class=\"mono grow\" href=\"/workloads/{0}\">{0}</a>{tags}{1}</li>",
        esc(&w.id),
        dot(class, &word)
    )
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct ProjectQuery {
    tag: String,
    pick: String,
}

/// The body of a project's page: its workloads by environment, then rename and delete.
fn project_body(
    csrf: &str,
    me_can: (bool, bool),
    project: &Project,
    members: &[(String, &Workload)],
    query: &ProjectQuery,
    protected: &[String],
) -> String {
    let (deploy, write) = me_can;
    let base = format!("/projects/own/{}?", project.id);
    let mut out = crumbs(&[
        (Some("/projects".to_owned()), "Projeler".to_owned()),
        (None, project.name.clone()),
    ]);
    let _ = write!(out, "<header class=\"head\"><h1>{}</h1></header>", esc(&project.name));
    let tag = query.tag.as_str();
    out.push_str(&chips(members.iter().flat_map(|(_, w)| &w.spec.tags), tag, &base));
    let shown: Vec<&(String, &Workload)> = members
        .iter()
        .filter(|(_, w)| tag.is_empty() || w.spec.tags.iter().any(|t| t == tag))
        .collect();
    let picks = deploy.then(|| {
        let all = shown.iter().map(|(_, w)| *w);
        bulk::Picks::new(all, query.pick == "all", protected)
    });
    if shown.is_empty() {
        out.push_str(&empty(if members.is_empty() {
            "Bu proje boş. Bir uygulamayı buraya koymak için uygulamanın Ayarlar sekmesini aç."
        } else {
            "Bu etikette kaynak yok."
        }));
    } else {
        let mut list = String::new();
        // The usual environment first, the others by name.
        let mut environments: BTreeSet<&str> = shown.iter().map(|(env, _)| env.as_str()).collect();
        let first = environments.take(projects::DEFAULT_ENVIRONMENT);
        for environment in first.into_iter().chain(environments) {
            let _ = write!(list, "<h2>{}</h2><ul class=\"rows\">", esc(environment));
            for (_, w) in shown.iter().filter(|(env, _)| env == environment) {
                list.push_str(&row(w, picks.as_ref()));
            }
            list.push_str("</ul>");
        }
        match &picks {
            Some(_) => {
                let all = format!("{base}tag={}&pick=all", query_value(tag));
                out.push_str(&bulk::wrap(csrf, &all, &list));
            }
            None => out.push_str(&list),
        }
    }
    if write {
        let rename = format!(
            "<label>Yeni ad<input name=\"name\" maxlength=\"60\" required value=\"{}\"></label>\
             <button>Adını değiştir</button>",
            esc(&project.name)
        );
        let mut tools = form(csrf, &format!("/projects/own/{}/rename", project.id), &rename);
        if project.workloads == 0 {
            tools.push_str(&dialog(
                "drop",
                "danger",
                "Projeyi sil",
                &format!("{} silinsin mi?", project.name),
                &format!(
                    "<p>Proje boş; yalnız adı silinir. Geri alınamaz.</p>{}",
                    form(
                        csrf,
                        &format!("/projects/own/{}/delete", project.id),
                        "<button class=\"danger\">Sil</button>"
                    )
                ),
            ));
        } else {
            tools.push_str(
                "<p class=\"hint\">Projeyi silmek için önce içindeki kaynakları başka yere taşı.</p>",
            );
        }
        out.push_str(&card("Proje ayarları", "", &tools));
    }
    out
}

/// `GET /projects/own/{id}`.
pub async fn show(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(id): Path<i64>,
    Query(query): Query<ProjectQuery>,
) -> Result<Response, Response> {
    let client = admin.app.pool.get().await.map_err(failed)?;
    let Some(project) =
        projects::list(&client).await.map_err(failed)?.into_iter().find(|p| p.id == id)
    else {
        return Ok(not_found(&me));
    };
    let places = projects::places(&client).await.map_err(failed)?;
    let list = store::list_workloads(&client).await.map_err(failed)?;
    let members: Vec<(String, &Workload)> = list
        .iter()
        .filter_map(|w| {
            let place = places.get(&w.id)?;
            (place.project == id).then(|| (place.environment.clone(), w))
        })
        .collect();
    let can = (me.actor.allows(Scope::Deploy), me.actor.allows(Scope::Write));
    let body = project_body(&me.csrf, can, &project, &members, &query, &admin.protected);
    Ok(page(&me, "projects", &project.name, &body))
}

/// A project change needs `write`; refusals are audited like every other.
async fn may_write(admin: &Admin, me: &Signed, path: &str) -> Result<(), Response> {
    if me.actor.allows(Scope::Write) {
        return Ok(());
    }
    audit(admin, me, path, 403).await;
    Err(refusal(me, StatusCode::FORBIDDEN, "bu oturumun anahtarında write yetkisi yok", ""))
}

/// The audit row, then the project's page or the refusal.
async fn done(
    admin: &Admin,
    me: &Signed,
    path: &str,
    outcome: Result<String, ApiError>,
) -> Response {
    match outcome {
        Ok(to) => {
            audit(admin, me, path, 303).await;
            Redirect::to(&to).into_response()
        }
        Err(error) => {
            audit(admin, me, path, error.status().as_u16()).await;
            refusal(me, error.status(), error.detail(), "")
        }
    }
}

fn taken(error: store::Error) -> ApiError {
    if error.is_unique_violation() {
        ApiError::conflict("bu adda bir proje zaten var")
    } else if error.is_foreign_key_violation() {
        ApiError::conflict("proje boş değil: önce içindeki kaynakları taşı")
    } else {
        error.into()
    }
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct NameForm {
    name: String,
}

/// `POST /projects/own`.
pub async fn create(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Form(fields): Form<NameForm>,
) -> Response {
    let path = "/projects/own";
    if let Err(response) = may_write(&admin, &me, path).await {
        return response;
    }
    let outcome = async {
        let name = projects::name(&fields.name).map_err(ApiError::bad_request)?;
        let client = admin.app.pool.get().await?;
        let id = projects::create(&client, &name).await.map_err(taken)?;
        Ok(format!("/projects/own/{id}"))
    }
    .await;
    done(&admin, &me, path, outcome).await
}

/// `POST /projects/own/{id}/{rename|delete}`.
pub async fn change(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path((id, verb)): Path<(i64, String)>,
    Form(fields): Form<NameForm>,
) -> Response {
    if !matches!(verb.as_str(), "rename" | "delete") {
        return not_found(&me);
    }
    let path = format!("/projects/own/{id}/{verb}");
    if let Err(response) = may_write(&admin, &me, &path).await {
        return response;
    }
    let outcome = async {
        let client = admin.app.pool.get().await?;
        let gone = || ApiError::not_found("böyle bir proje yok".to_owned());
        if verb == "rename" {
            let name = projects::name(&fields.name).map_err(ApiError::bad_request)?;
            if !projects::rename(&client, id, &name).await.map_err(taken)? {
                return Err(gone());
            }
            return Ok(format!("/projects/own/{id}"));
        }
        if !projects::delete(&client, id).await.map_err(taken)? {
            return Err(gone());
        }
        Ok("/projects".to_owned())
    }
    .await;
    done(&admin, &me, &path, outcome).await
}

/// The project choice of the move and copy forms; `0` means no project.
pub(super) fn project_fields(list: &[Project], current: Option<&Place>) -> String {
    let mut options = String::from("<option value=\"0\">Projesiz</option>");
    for p in list {
        let on = if current.is_some_and(|c| c.project == p.id) { " selected" } else { "" };
        let _ = write!(options, "<option value=\"{}\"{on}>{}</option>", p.id, esc(&p.name));
    }
    let environment =
        current.map_or(projects::DEFAULT_ENVIRONMENT, |place| place.environment.as_str());
    format!(
        "<label>Proje<select name=\"project\">{options}</select></label>\
         <label>Ortam (Canlı, Test ya da kendi adın)<input name=\"environment\" maxlength=\"30\" \
         list=\"environments\" value=\"{}\"></label>\
         <datalist id=\"environments\"><option value=\"Canlı\"><option value=\"Test\"></datalist>",
        esc(environment)
    )
}

/// What the form of [`project_fields`] asks for.
pub(super) fn wanted(project: &str, environment: &str) -> Result<Option<Place>, ApiError> {
    let id: i64 = match project.trim() {
        "" => 0,
        text => text.parse().map_err(|_| ApiError::bad_request("listeden bir proje seç"))?,
    };
    if id == 0 {
        return Ok(None);
    }
    let environment = projects::environment(environment).map_err(ApiError::bad_request)?;
    Ok(Some(Place { project: id, environment }))
}

/// "Proje, etiketler ve kopya" on a workload's general tab.
pub(super) fn workload_card(
    csrf: &str,
    can: bool,
    w: &Workload,
    list: &[Project],
    place: Option<&Place>,
) -> String {
    let customer = is_customer(&w.id);
    let can = can && !ops::is_automation(&w.id);
    let id = esc(&w.id);
    let mut out = String::new();
    let found = place.and_then(|place| {
        let project = list.iter().find(|p| p.id == place.project)?;
        Some((project, place))
    });
    if customer {
        out.push_str(
            "<p>Müşteri uygulaması: projesi DeployVera platformundan gelir, buradan taşınamaz ve \
             kopyalanamaz.</p>",
        );
    } else {
        match found {
            Some((project, place)) => {
                let _ = write!(
                    out,
                    "<p>Proje: <a href=\"/projects/own/{}\">{}</a>, ortam: {}</p>",
                    project.id,
                    esc(&project.name),
                    esc(&place.environment)
                );
            }
            None => out.push_str("<p>Bir projede değil.</p>"),
        }
    }
    if !can {
        let tags = if w.spec.tags.is_empty() { "yok".to_owned() } else { w.spec.tags.join(", ") };
        let _ = write!(out, "<p>Etiketler: {}</p>", esc(&tags));
        return card("Proje ve etiketler", "", &out);
    }
    if !customer {
        let inner = format!("{}<button>Taşı</button>", project_fields(list, place));
        if list.is_empty() {
            out.push_str("<p><a href=\"/projects\">Önce bir proje aç</a></p>");
        } else {
            out.push_str(&form(csrf, &format!("/workloads/{id}/project"), &inner));
        }
    }
    let inner = format!(
        "<label>Etiketler (boşluk veya virgülle ayır)<input name=\"tags\" maxlength=\"400\" \
         value=\"{}\"></label><button>Etiketleri kaydet</button>",
        esc(&w.spec.tags.join(" "))
    );
    out.push_str(&form(csrf, &format!("/workloads/{id}/tags"), &inner));
    if !customer {
        let _ = write!(
            out,
            "<div class=\"acts\"><a class=\"btn\" href=\"/workloads/{id}/clone\">Kopyala</a></div>"
        );
    }
    card("Proje ve etiketler", "", &out)
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct MoveForm {
    project: String,
    environment: String,
}

/// `POST /workloads/{id}/project`.
pub async fn move_workload(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(id): Path<String>,
    Form(fields): Form<MoveForm>,
) -> Response {
    if !valid_workload_id(&id) {
        return not_found(&me);
    }
    let path = format!("/workloads/{id}/project");
    if let Err(response) = gate(&admin, &me, &id, Scope::Write, Confirm::NotNeeded, &path).await {
        return response;
    }
    let outcome = async {
        if is_customer(&id) {
            return Err(ApiError::forbidden_because(
                "müşteri uygulamasının projesi DeployVera platformundan gelir".to_owned(),
            ));
        }
        let place = wanted(&fields.project, &fields.environment)?;
        let client = admin.app.pool.get().await?;
        workloads::load(&client, &id).await?;
        projects::place(&client, &id, place.as_ref()).await.map_err(|error| {
            if error.is_foreign_key_violation() {
                ApiError::not_found("böyle bir proje yok".to_owned())
            } else {
                error.into()
            }
        })?;
        Ok("moved")
    }
    .await;
    finish(&admin, &me, &id, &path, outcome).await
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct TagForm {
    tags: String,
}

/// `POST /workloads/{id}/tags`: replaces the tags and nothing else of the settings.
pub async fn tags(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(id): Path<String>,
    Form(fields): Form<TagForm>,
) -> Response {
    if !valid_workload_id(&id) {
        return not_found(&me);
    }
    let path = format!("/workloads/{id}/tags");
    if let Err(response) = gate(&admin, &me, &id, Scope::Write, Confirm::NotNeeded, &path).await {
        return response;
    }
    let outcome = async {
        let client = admin.app.pool.get().await?;
        let mut spec = workloads::load(&client, &id).await?.spec;
        drop(client);
        let mut seen = HashMap::new();
        let list: Vec<String> = fields
            .tags
            .split(|c: char| c.is_whitespace() || c == ',')
            .map(|tag| tag.trim_start_matches('#').to_owned())
            .filter(|tag| !tag.is_empty() && seen.insert(tag.clone(), ()).is_none())
            .collect();
        if list == spec.tags {
            return Ok("unchanged");
        }
        spec.tags = list;
        spec.validate().map_err(|_| {
            ApiError::bad_request(
                "en çok 10 etiket; her biri 1-32 harf, rakam, '-', '_' veya '.' olabilir",
            )
        })?;
        let _ = workloads::update(
            State(admin.app.clone()),
            Extension(me.actor.clone()),
            None,
            Path(id.clone()),
            Json(typed(json!({ "spec": spec }))?),
        )
        .await?;
        Ok("tags")
    }
    .await;
    finish(&admin, &me, &id, &path, outcome).await
}
