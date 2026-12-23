// SPDX-License-Identifier: FSL-1.1-ALv2
//! The environment editor's server side: an admin's "Göster" (values of the workload's own
//! variables, audited), saving the `.env` view, the preview of what a save would do (names only)
//! and the lock that makes one variable write-only for good. A locked value is never read back
//! into a page, and never compared with what was typed.

use super::dotenv;
use super::ops::{Confirm, check};
use super::ops_routes::{audit, finish, gate, typed};
use super::ops_view::{form, scope_word};
use super::pages::esc;
use super::ui::{card, crumbs, empty};
use super::{Admin, Signed, failed, not_found, page};
use crate::access::Scope;
use crate::error::ApiError;
use crate::releases;
use axum::Json;
use axum::extract::{Extension, Form, Path, State};
use axum::response::{Html, IntoResponse, Response};
use contract::model::{EnvScope, EnvVar, valid_env_key, valid_workload_id};
use contract::store;
use serde::Deserialize;
use serde_json::{Map, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

/// The `.env` view is offered only while its text fits the form limit of a paste.
const EDITOR_LIMIT: usize = 20 * 1024;

/// No `Debug`: the text holds values.
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct EditForm {
    value: String,
    /// Names that were in the editor, comma separated: one missing from the text is removed.
    shown: String,
    confirm: String,
    key: String,
}

/// One value as a line of a `.env` file that [`dotenv::parse`] reads back unchanged.
fn line(key: &str, value: &str) -> String {
    let plain = !value.is_empty()
        && value.bytes().all(|b| b.is_ascii_alphanumeric() || b"_./:@%+=,-".contains(&b));
    if plain {
        return format!("{key}={value}");
    }
    let quoted = value.replace('\\', "\\\\").replace('"', "\\\"").replace('\n', "\\n");
    format!("{key}=\"{quoted}\"")
}

#[derive(Default, Debug, PartialEq)]
struct Diff {
    added: Vec<String>,
    changed: Vec<String>,
    removed: Vec<String>,
    same: usize,
}

/// `old`: a name and its value, `None` where it must not be compared (locked, or a session that
/// may not read values): writing such a name always counts as a change.
fn diff(
    old: &BTreeMap<String, Option<String>>,
    new: &BTreeMap<String, (usize, String)>,
    shown: &BTreeSet<&str>,
) -> Diff {
    let mut out = Diff::default();
    for (key, (_, value)) in new {
        match old.get(key) {
            None => out.added.push(key.clone()),
            Some(Some(before)) if before == value => out.same += 1,
            Some(_) => out.changed.push(key.clone()),
        }
    }
    out.removed = shown
        .iter()
        .filter(|key| old.contains_key(**key) && !new.contains_key(**key))
        .map(|key| (*key).to_owned())
        .collect();
    out
}

fn diff_html(found: &Diff) -> String {
    let row = |label: &str, names: &[String]| {
        if names.is_empty() {
            return String::new();
        }
        let list: Vec<String> =
            names.iter().map(|n| format!("<span class=\"mono\">{}</span>", esc(n))).collect();
        format!("<p><b>{label} ({}):</b> {}</p>", names.len(), list.join(", "))
    };
    let mut out = row("Eklenecek", &found.added)
        + &row("Değişecek", &found.changed)
        + &row("Silinecek", &found.removed);
    if out.is_empty() {
        out = "<p>Değişen bir şey yok.</p>".to_owned();
    }
    let _ = write!(out, "<p class=\"hint\">Aynı kalacak: {}</p>", found.same);
    format!("<div class=\"env-diff\" role=\"status\">{out}</div>")
}

/// The preview button and the place its answer goes; both stay hidden without the script.
pub fn preview_controls(id: &str) -> String {
    format!(
        "<button type=\"button\" data-preview=\"/workloads/{}/env/preview\" hidden>Önizle (ne değişecek?)</button>\
         <div class=\"env-preview\"></div>",
        esc(id)
    )
}

async fn values(
    client: &tokio_postgres::Client,
    id: &str,
) -> Result<(Vec<EnvVar>, Vec<String>), ApiError> {
    Ok((store::own_env(client, id).await?, store::env_locks(client, id).await?))
}

/// `POST /workloads/{id}/env/reveal` (admin): the only page of the UI that holds values of
/// variables. `no-store` like every page, and an audit row for each opening.
pub async fn reveal(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(id): Path<String>,
) -> Result<Response, Response> {
    if !valid_workload_id(&id) {
        return Ok(not_found(&me));
    }
    let path = format!("/workloads/{id}/env/reveal");
    gate(&admin, &me, &id, Scope::Admin, Confirm::NotNeeded, &path).await?;
    let client = admin.app.pool.get().await.map_err(failed)?;
    // A database's variables are the engine's; its password has its own button.
    if let Err(error) = releases::check_env_writable(&client, &id).await {
        drop(client);
        return Ok(finish(&admin, &me, &id, &path, Err(error)).await);
    }
    let (vars, locked) = values(&client, &id).await.map_err(|e| failed(e.detail()))?;
    drop(client);
    audit(&admin, &me, &path, 200).await;
    let body = revealed(&me.csrf, &id, &vars, &locked);
    Ok(page(&me, "projects", &format!("{id} değişkenleri"), &body))
}

fn revealed(csrf: &str, id: &str, vars: &[EnvVar], locked: &[String]) -> String {
    let back = format!("/workloads/{id}?tab=environment");
    let mut out = crumbs(&[
        (Some("/projects".to_owned()), "Projeler".to_owned()),
        (Some(back.clone()), id.to_owned()),
        (None, "Değerler".to_owned()),
    ]);
    let _ = write!(
        out,
        "<p class=\"flash wrong\" role=\"status\">Gizli değerler ekranda. İşin bitince \
         <a href=\"{}\">sayfayı kapat</a>. Bu açılış işlem geçmişine yazıldı.</p>",
        esc(&back)
    );
    let mut table = String::from("<table><tr><th>Ad</th><th>Değer</th><th>Kullanım</th></tr>");
    for var in vars {
        let value = if locked.contains(&var.key) {
            "<span class=\"tag\">Kilitli, gösterilmez</span>".to_owned()
        } else {
            format!("<span class=\"mono envval\">{}</span>", esc(&var.value))
        };
        let _ = write!(
            table,
            "<tr><td class=\"mono\">{}</td><td>{value}</td><td>{}</td></tr>",
            esc(&var.key),
            scope_word(var.scope)
        );
    }
    table.push_str("</table>");
    if vars.is_empty() {
        table = empty("Bu uygulamada ortam değişkeni yok.");
    }
    out.push_str(&card("Tablo", "", &format!("<div class=\"scroll\">{table}</div>")));

    // Empty values would be refused as a mistake by the reader, so they stay out, untouched.
    let editable: Vec<&EnvVar> =
        vars.iter().filter(|v| !locked.contains(&v.key) && !v.value.is_empty()).collect();
    let text: Vec<String> = editable.iter().map(|v| line(&v.key, &v.value)).collect();
    let text = text.join("\n");
    if text.len() > EDITOR_LIMIT {
        out.push_str(&card(
            ".env görünümü",
            "",
            "<p>Değişkenler tek metin olarak düzenlenemeyecek kadar büyük; tek tek değiştir.</p>",
        ));
        return out;
    }
    let shown: Vec<&str> = editable.iter().map(|v| v.key.as_str()).collect();
    let inner = format!(
        "<input type=\"hidden\" name=\"shown\" value=\"{}\">\
         <label>.env<textarea class=\"code\" name=\"value\" rows=\"{}\" autocomplete=\"off\" \
         spellcheck=\"false\">{}{}</textarea></label>\
         {}<label>Satır silersen onaylamak için <b class=\"mono\">{}</b> yaz\
         <input name=\"confirm\" autocomplete=\"off\"></label><button class=\"primary\">Kaydet</button>",
        esc(&shown.join(",")),
        (editable.len() + 2).clamp(6, 30),
        // A browser drops one newline right after the tag.
        if text.starts_with('\n') { "\n" } else { "" },
        esc(&text),
        preview_controls(id),
        esc(id),
    );
    out.push_str(&card(
        ".env görünümü",
        "Her satır bir değişken. Sildiğin satır değişkeni siler; kilitli olanlar burada yoktur ve \
         kendiliğinden kalır. Aynı adı yeniden yazarak kilitli bir değeri değiştirebilirsin.",
        &form(csrf, &format!("/workloads/{}/env/edit", esc(id)), &inner),
    ));
    out
}

fn shown_of(text: &str) -> BTreeSet<&str> {
    text.split(',').filter(|key| valid_env_key(key)).collect()
}

/// `POST /workloads/{id}/env/preview`: names only, changes nothing.
pub async fn preview(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(id): Path<String>,
    Form(fields): Form<EditForm>,
) -> Result<Response, Response> {
    if !valid_workload_id(&id) {
        return Ok(not_found(&me));
    }
    let path = format!("/workloads/{id}/env/preview");
    if let Err(refused) =
        check(&id, me.actor.allows(Scope::Write), Scope::Write, Confirm::NotNeeded)
    {
        audit(&admin, &me, &path, refused.status.as_u16()).await;
        return Ok((refused.status, "refused").into_response());
    }
    let parsed = match dotenv::parse(&fields.value) {
        Ok(parsed) => parsed,
        Err(why) => return Ok(Html(super::pages::alert(&why)).into_response()),
    };
    let client = admin.app.pool.get().await.map_err(failed)?;
    let (vars, locked) = values(&client, &id).await.map_err(|e| failed(e.detail()))?;
    // Saying "same" or "changed" tells whether a guess was right: only for who may read values.
    let may_compare = me.actor.allows(Scope::Admin);
    let old = vars
        .into_iter()
        .map(|v| {
            let value = (may_compare && !locked.contains(&v.key)).then_some(v.value);
            (v.key, value)
        })
        .collect();
    let found = diff(&old, &parsed, &shown_of(&fields.shown));
    Ok(Html(diff_html(&found)).into_response())
}

/// `POST /workloads/{id}/env/edit` (admin): writes what differs, removes what was taken out of
/// the editor (with the id typed), leaves every other variable alone.
pub async fn edit(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(id): Path<String>,
    Form(fields): Form<EditForm>,
) -> Response {
    if !valid_workload_id(&id) {
        return not_found(&me);
    }
    let path = format!("/workloads/{id}/env/edit");
    if let Err(response) = gate(&admin, &me, &id, Scope::Admin, Confirm::NotNeeded, &path).await {
        return response;
    }
    let outcome = async {
        let parsed = dotenv::parse(&fields.value).map_err(ApiError::bad_request)?;
        let client = admin.app.pool.get().await?;
        releases::check_env_writable(&client, &id).await?;
        let (vars, _) = values(&client, &id).await?;
        drop(client);
        let scopes: BTreeMap<String, EnvScope> =
            vars.iter().map(|v| (v.key.clone(), v.scope)).collect();
        let old = vars.into_iter().map(|v| (v.key, Some(v.value))).collect();
        let found = diff(&old, &parsed, &shown_of(&fields.shown));
        if !found.removed.is_empty() && fields.confirm.trim() != id {
            return Err(ApiError::bad_request(format!(
                "onay eksik: {} silinecek. Devam etmek için uygulama kimliğini ({id}) yaz",
                found.removed.join(", ")
            )));
        }
        if found.added.is_empty() && found.changed.is_empty() && found.removed.is_empty() {
            return Ok("unchanged");
        }
        let mut set = Map::new();
        for key in found.added.iter().chain(&found.changed) {
            let Some((line, value)) = parsed.get(key) else { continue };
            let scope = scopes.get(key).copied().unwrap_or(EnvScope::Runtime);
            releases::checked(key.clone(), value.clone(), scope).map_err(|error| {
                ApiError::bad_request(format!("{line}. satır ({key}): {}", error.detail()))
            })?;
            set.insert(key.clone(), json!({ "value": value, "scope": scope.as_str() }));
        }
        let body = Json(typed(json!({ "set": set, "unset": found.removed }))?);
        let _ = releases::env_change(State(admin.app.clone()), Path(id.clone()), body).await?;
        Ok::<_, ApiError>("env_bulk")
    }
    .await;
    finish(&admin, &me, &id, &path, outcome).await
}

/// `POST /workloads/{id}/env/lock`: there is no unlock.
pub async fn lock(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(id): Path<String>,
    Form(fields): Form<EditForm>,
) -> Response {
    if !valid_workload_id(&id) || !valid_env_key(&fields.key) {
        return not_found(&me);
    }
    let path = format!("/workloads/{id}/env/lock/{}", fields.key);
    if let Err(response) = gate(&admin, &me, &id, Scope::Write, Confirm::NotNeeded, &path).await {
        return response;
    }
    let outcome = async {
        let client = admin.app.pool.get().await?;
        releases::check_env_writable(&client, &id).await?;
        if !store::env_entries(&client, &id).await?.iter().any(|(key, _)| *key == fields.key) {
            return Err(ApiError::not_found("böyle bir değişken yok"));
        }
        store::lock_env(&client, &id, &fields.key).await?;
        Ok::<_, ApiError>("env_locked")
    }
    .await;
    finish(&admin, &me, &id, &path, outcome).await
}

/// The dialog under "Kilitle".
pub fn lock_form(csrf: &str, id: &str, key: &str) -> String {
    let inner = format!(
        "<input type=\"hidden\" name=\"key\" value=\"{}\"><button class=\"danger\">Kilitle</button>",
        esc(key)
    );
    format!(
        "<p>Değer bir daha hiçbir ekranda gösterilmez. Kilit geri alınamaz; değeri yine \
         değiştirebilir veya silebilirsin.</p>{}",
        form(csrf, &format!("/workloads/{}/env/lock", esc(id)), &inner)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_the_editor_writes_is_read_back_unchanged() {
        for value in ["plain-1", "two words", "a\"b\\c", "line\nline", "# not a comment", "'q'"] {
            let parsed = dotenv::parse(&line("K", value)).unwrap();
            assert_eq!(parsed["K"].1, value, "{value:?}");
        }
    }

    #[test]
    fn a_preview_names_what_happens_and_never_compares_a_hidden_value() {
        let old = BTreeMap::from([
            ("SAME".to_owned(), Some("1".to_owned())),
            ("OTHER".to_owned(), Some("1".to_owned())),
            ("GONE".to_owned(), Some("1".to_owned())),
            ("LOCKED".to_owned(), None),
            ("UNSEEN".to_owned(), Some("1".to_owned())),
        ]);
        let new = dotenv::parse("SAME=1\nOTHER=2\nNEW=3\nLOCKED=1").unwrap();
        let found = diff(&old, &new, &shown_of("SAME,OTHER,GONE"));
        assert_eq!(found.added, ["NEW"]);
        assert_eq!(found.changed, ["LOCKED", "OTHER"], "a locked one always counts as changed");
        assert_eq!(found.removed, ["GONE"], "what was not in the editor stays");
        assert_eq!(found.same, 1);
    }

    #[test]
    fn a_locked_value_is_not_on_the_revealed_page() {
        let var = |key: &str, value: &str| EnvVar {
            key: key.into(),
            value: value.into(),
            scope: EnvScope::Runtime,
        };
        let vars = [var("OPEN", "shown-value"), var("SHUT", "hidden-value")];
        let html = revealed("tok", "app", &vars, &["SHUT".to_owned()]);
        assert!(html.contains("shown-value") && !html.contains("hidden-value"));
        assert!(html.contains("SHUT") && html.contains("name=\"shown\" value=\"OPEN\""));
    }
}
