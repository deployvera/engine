// SPDX-License-Identifier: FSL-1.1-ALv2
//! Handlers of the manual "Import from Coolify" page. `GET /import` is a dry run (nothing is
//! written anywhere). `POST /import` is on the signed-in router, so the session and the CSRF
//! layer cover it; on top of that it needs the `write` scope and the typed words `import N`.
//! Coolify is only ever read (`GET`); the engine side is one statement per row that creates the
//! workload (0 replicas, no hosts) and its `engine.coolify_import` row together, or updates a
//! changed one (source, port, strategy only). Nothing here runs by itself.

use super::coolify::{self, Data, Fetched};
use super::host_routes::{LOADING, RELOAD_WHILE_LOADING, coolify_data, coolify_notes};
use super::import::{self, Done, Mapping, Outcome, Plan, Proposal, State};
use super::owners::Lookup;
use super::{Admin, Signed, failed, page, pages, viewer};
use crate::access::{Scope, record};
use axum::body::Bytes;
use axum::extract::{Extension, Query, State as AxumState};
use axum::http::{Method, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use contract::model::{Spec, valid_env_key};
use futures_util::StreamExt;
use serde::Deserialize;
use std::collections::HashMap;
use tokio_postgres::Client;
use tokio_postgres::error::SqlState;

const MAX_ENV_NAMES: usize = 500;
const PATH: &str = "/import";

#[derive(Deserialize)]
pub struct ImportQuery {
    refresh: Option<String>,
}

async fn mappings(client: &Client) -> Result<HashMap<String, Mapping>, tokio_postgres::Error> {
    let rows = client
        .query(
            "SELECT i.coolify_uuid, i.workload_id, i.spec_hash, i.env_names, i.imported_at::text,
                    i.imported_by, w.replicas > 0 OR cardinality(w.hosts) > 0
             FROM engine.coolify_import i JOIN engine.workloads w ON w.id = i.workload_id",
            &[],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|row| {
            let mapping = Mapping {
                workload_id: row.get(1),
                spec_hash: row.get(2),
                env_names: row.get(3),
                imported_at: row.get(4),
                imported_by: row.get(5),
                serving: row.get(6),
            };
            (row.get(0), mapping)
        })
        .collect())
}

/// `Display` of a Postgres error says only "db error"; the log needs the server's message.
fn db_failed(error: tokio_postgres::Error) -> Response {
    failed(format!("{error}: {:?}", error.as_db_error().map(|e| (e.code().code(), e.message()))))
}

fn refused(me: &Signed, status: StatusCode, why: &str) -> Response {
    let body = format!(
        "<p><a href=\"{PATH}\">&larr; İçe aktar</a></p><p class=\"bad\">{}</p>",
        pages::esc(why)
    );
    (status, Html(pages::layout("Reddedildi", Some(viewer(me, "import")), &body))).into_response()
}

/// The dry run: what every Coolify application would become, nothing created.
pub async fn import_page(
    AxumState(admin): AxumState<Admin>,
    Extension(me): Extension<Signed>,
    Query(query): Query<ImportQuery>,
) -> Result<Response, Response> {
    let found = admin.coolify.get_now(query.refresh.as_deref() == Some("1")).await;
    let Some(data) = coolify_data(&found) else {
        let mut html: String = coolify_notes(&found)
            .iter()
            .map(|n| format!("<p class=\"note\">{}</p>", pages::esc(n)))
            .collect();
        if matches!(found, Fetched::Loading) {
            html.push_str(RELOAD_WHILE_LOADING);
        }
        return Ok(page(&me, "import", "İçe aktar", &html));
    };
    let mut notes = coolify_notes(&found);
    let uuids: Vec<String> =
        data.applications.iter().filter_map(|item| item.get("uuid").cloned()).collect();
    let resolved = admin.owners.resolve(&uuids).await;
    match resolved.status {
        Lookup::Disabled => notes.push("Sahipler bilinmiyor: sahip sorgusu tanımlı değil.".into()),
        Lookup::Failed => notes.push("Sahipler bilinmiyor: sahip bilgisi alınamadı.".into()),
        Lookup::Ok => {}
    }
    let known = {
        let client = admin.app.pool.get().await.map_err(failed)?;
        mappings(&client).await.map_err(db_failed)?
    };
    let (data, raw) = with_details(&admin, (*data).clone(), None).await;
    let plan = import::plan(&data, &resolved.owners, &known, &raw, admin.app.allow_local_sources);
    let body = import::page(&plan, &me.csrf, me.actor.allows(Scope::Write), &notes);
    Ok(page(&me, "import", "İçe aktar", &body))
}

/// The names (never values) of an application's variables; `Err` is a short reason for the page.
async fn env_names(admin: &Admin, uuid: &str) -> Result<Vec<String>, String> {
    let raw = admin.coolify.get_json(&format!("/applications/{uuid}/envs")).await?;
    let mut names: Vec<String> = raw
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|one| coolify::pick(one, coolify::ENV_NAME).remove("key"))
        .filter(|key| valid_env_key(key))
        .collect();
    names.sort();
    names.dedup();
    names.truncate(MAX_ENV_NAMES);
    Ok(names)
}

fn source_json(proposal: &Proposal) -> serde_json::Value {
    let mut source = serde_json::json!({"kind": "git", "url": proposal.url});
    if let Some(git_ref) = &proposal.git_ref {
        source["ref"] = git_ref.clone().into();
    }
    if let Some(dir) = &proposal.base_directory {
        source["base_directory"] = dir.clone().into();
    }
    if let Some(file) = &proposal.dockerfile {
        source["dockerfile"] = file.clone().into();
    }
    source
}

/// The list of applications does not say which are static sites: each one's own page does. The
/// two switches are kept on a copy of the items; the settings the import reads (commands may hold
/// secrets) are returned apart and never stored with the inventory.
async fn with_details(
    admin: &Admin,
    mut data: Data,
    only: Option<&[String]>,
) -> (Data, HashMap<String, import::Raw>) {
    let asked: Vec<String> = data
        .applications
        .iter()
        .filter(|item| {
            let pack = item.get("build_pack").map_or("", |v| v.trim()).to_ascii_lowercase();
            ["nixpacks", "railpack", "static", "dockerfile"].contains(&pack.as_str())
        })
        .filter_map(|item| item.get("uuid"))
        .filter(|uuid| only.is_none_or(|only| only.contains(uuid)))
        .cloned()
        .collect();
    type Page = (Option<(bool, bool)>, import::Raw);
    let found: HashMap<String, Page> = futures_util::stream::iter(asked)
        .map(|uuid| async move {
            let raw = admin.coolify.get_json(&format!("/applications/{uuid}")).await.ok();
            let flags = raw.as_ref().and_then(|raw| {
                let is_static = raw["settings"]["is_static"].as_bool()?;
                Some((is_static, raw["settings"]["is_spa"].as_bool().unwrap_or(false)))
            });
            let settings = import::SETTING_FIELDS
                .iter()
                .filter_map(|key| Some(((*key).to_owned(), raw.as_ref()?.get(key)?.clone())))
                .collect();
            (uuid, (flags, settings))
        })
        .buffer_unordered(coolify::DETAIL_CONCURRENCY)
        .collect()
        .await;
    for item in &mut data.applications {
        // A Dockerfile application is never a static site: its switches do not matter.
        let dockerfile = item.get("build_pack").is_some_and(|v| v == "dockerfile");
        match item.get("uuid").and_then(|uuid| found.get(uuid)) {
            Some((Some((is_static, is_spa)), _)) => {
                item.insert("is_static", is_static.to_string());
                item.insert("is_spa", is_spa.to_string());
            }
            Some((None, _)) if !dockerfile => {
                item.insert("settings_unknown", "true".into());
            }
            _ => {}
        }
    }
    (data, found.into_iter().map(|(uuid, (_, raw))| (uuid, raw)).collect())
}

/// A new workload (0 replicas, no hosts) and its mapping row in one statement.
async fn create(
    client: &Client,
    uuid: &str,
    proposal: &Proposal,
    names: &[String],
    by: &str,
) -> Result<(), tokio_postgres::Error> {
    let mut spec = serde_json::to_value(Spec {
        strategy: Some(proposal.strategy.to_owned()),
        publish_directory: proposal.publish_directory.clone(),
        spa: proposal.spa,
        ..Spec::default()
    })
    .unwrap_or_default();
    if let Some(map) = spec.as_object_mut() {
        map.extend(proposal.settings.spec_values());
    }
    client
        .execute(
            "WITH w AS (
                 INSERT INTO engine.workloads (id, image, replicas, port, hosts, spec, source)
                 VALUES ($1, '', 0, $2, '{}', $3, $4) RETURNING id)
             INSERT INTO engine.coolify_import
                 (coolify_uuid, kind, workload_id, spec_hash, env_names, imported_by)
             SELECT $5, 'application', id, $6, $7, $8 FROM w",
            &[
                &proposal.workload_id,
                &proposal.port,
                &spec,
                &source_json(proposal),
                &uuid,
                &proposal.hash,
                &names,
                &by,
            ],
        )
        .await
        .map(|_| ())
}

/// Source, port, strategy, static site and the Coolify-owned settings of a changed row; replicas,
/// hosts and the rest of the spec stay.
async fn update(
    client: &Client,
    proposal: &Proposal,
    names: &[String],
    by: &str,
) -> Result<bool, tokio_postgres::Error> {
    let mut site = proposal.settings.spec_values();
    let owned: Vec<&str> = proposal.settings.0.keys().copied().collect();
    if let Some(publish) = &proposal.publish_directory {
        site.insert("publish_directory".into(), publish.clone().into());
    }
    if proposal.spa {
        site.insert("spa".into(), true.into());
    }
    let site = serde_json::Value::Object(site);
    let changed = client
        .execute(
            "WITH w AS (
                 UPDATE engine.workloads SET port = $2,
                     spec = (jsonb_set(spec, '{strategy}', to_jsonb($3::text))
                         - 'publish_directory' - 'spa' - $9::text[]) || $8, source = $4,
                     generation = generation + 1, updated_at = now()
                 WHERE id = $1 RETURNING id)
             UPDATE engine.coolify_import SET spec_hash = $5, env_names = $6,
                 imported_at = now(), imported_by = $7
             WHERE workload_id IN (SELECT id FROM w)",
            &[
                &proposal.workload_id,
                &proposal.port,
                &proposal.strategy,
                &source_json(proposal),
                &proposal.hash,
                &names,
                &by,
                &site,
                &owned,
            ],
        )
        .await?;
    Ok(changed > 0)
}

async fn import_one(admin: &Admin, client: &Client, row: &import::Row<'_>, by: &str) -> Done {
    let name = row.item.get("name").cloned().unwrap_or_default();
    let uuid = row.uuid().to_owned();
    let mut done = Done {
        uuid: uuid.clone(),
        name,
        workload_id: String::new(),
        outcome: Outcome::Created,
        note: String::new(),
    };
    let proposal = match &row.outcome {
        Ok(proposal) => proposal,
        Err(why) => {
            done.outcome = Outcome::Skipped(format!("{}: {}", why.code, why.reason));
            return done;
        }
    };
    done.workload_id.clone_from(&proposal.workload_id);
    if !row.actionable() {
        done.outcome = Outcome::Skipped("daha önce aktarılmış, değişmemiş".into());
        return done;
    }
    let names = match env_names(admin, &uuid).await {
        Ok(names) => names,
        Err(error) => {
            done.note = format!("değişken adları okunamadı ({error})");
            Vec::new()
        }
    };
    let result = if row.state() == State::Changed {
        match update(client, proposal, &names, by).await {
            Ok(true) => Ok(Outcome::Updated),
            Ok(false) => Ok(Outcome::Failed("uygulama artık yok".into())),
            Err(error) => Err(error),
        }
    } else {
        create(client, &uuid, proposal, &names, by).await.map(|()| Outcome::Created)
    };
    done.outcome = match result {
        Ok(outcome) => outcome,
        Err(error) if error.code() == Some(&SqlState::UNIQUE_VIOLATION) => {
            Outcome::Skipped("bu kimlikte bir uygulama (veya aktarımı) zaten var".into())
        }
        Err(error) => {
            eprintln!("admin UI: import of {uuid} failed: {error}");
            Outcome::Failed("veritabanı hatası, engine-api loguna bak".into())
        }
    };
    done
}

/// A refusal: nothing was written, the audit log says who asked and what status they got.
async fn deny(
    admin: &Admin,
    me: &Signed,
    status: StatusCode,
    why: &str,
) -> Result<Response, Response> {
    record(&admin.app, &me.actor.name, &Method::POST, PATH, status.as_u16()).await;
    Ok(refused(me, status, why))
}

/// Creates (or updates, when Coolify changed) the ticked rows. Refusals write nothing.
pub async fn import_post(
    AxumState(admin): AxumState<Admin>,
    Extension(me): Extension<Signed>,
    body: Bytes,
) -> Result<Response, Response> {
    if !me.actor.allows(Scope::Write) {
        return deny(
            &admin,
            &me,
            StatusCode::FORBIDDEN,
            "içe aktarmak için write yetkili anahtar gerekir",
        )
        .await;
    }
    let (confirm, uuids) = import::parse_form(&body);
    if uuids.is_empty() {
        return deny(&admin, &me, StatusCode::BAD_REQUEST, "hiçbir satır işaretli değil").await;
    }
    if uuids.len() > import::MAX_PER_IMPORT {
        let why = format!("bir seferde en fazla {} satır", import::MAX_PER_IMPORT);
        return deny(&admin, &me, StatusCode::BAD_REQUEST, &why).await;
    }
    let expected = format!("import {}", uuids.len());
    if confirm.trim() != expected {
        return deny(
            &admin,
            &me,
            StatusCode::BAD_REQUEST,
            &format!("onaylamak için {expected} yaz"),
        )
        .await;
    }
    let found = admin.coolify.get_now(true).await;
    let Some(data) = coolify_data(&found).filter(|data| !data.restored) else {
        let why = if matches!(found, Fetched::Loading) {
            LOADING.to_owned()
        } else {
            coolify_notes(&found).join(" ")
        };
        return deny(&admin, &me, StatusCode::SERVICE_UNAVAILABLE, &why).await;
    };
    let client = admin.app.pool.get().await.map_err(failed)?;
    let known = mappings(&client).await.map_err(db_failed)?;
    let (data, raw) = with_details(&admin, (*data).clone(), Some(&uuids)).await;
    let no_owners = HashMap::new();
    let plan: Plan = import::plan(&data, &no_owners, &known, &raw, admin.app.allow_local_sources);
    let mut done = Vec::with_capacity(uuids.len());
    for uuid in &uuids {
        let Some(row) = plan.apps.iter().find(|row| row.uuid() == uuid) else {
            let skipped = Outcome::Skipped("Coolify'da (artık) böyle bir uygulama yok".into());
            let shown: String = uuid.chars().take(40).collect();
            done.push(Done {
                uuid: shown.clone(),
                name: shown,
                workload_id: String::new(),
                outcome: skipped,
                note: String::new(),
            });
            continue;
        };
        done.push(import_one(&admin, &client, row, &me.actor.name).await);
    }
    record(&admin.app, &me.actor.name, &Method::POST, PATH, 200).await;
    Ok(page(&me, "import", "İçe aktar", &import::result_page(&done)))
}
