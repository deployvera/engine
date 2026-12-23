// SPDX-License-Identifier: FSL-1.1-ALv2
//! The buttons of the Git tab. Same rules as `ops_routes`: scope and an audit row first, then the
//! function behind the `/v1` endpoint. The audit row holds the path, so never a key or a token.

use super::ops::{self, Confirm};
use super::ops_routes::{audit, finish, gate, typed};
use super::{Admin, Signed, git_view, not_found, page};
use crate::access::Scope;
use crate::error::ApiError;
use crate::git::{self, HostKeyBody, PushBody};
use crate::hooks::check_watch_paths;
use axum::Json;
use axum::extract::{Extension, Form, Path, State};
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse, Response};
use builder::RemoteError;
use contract::model::{Source, valid_workload_id};
use serde::Deserialize;
use serde_json::json;

const VERBS: [&str; 12] = [
    "key",
    "key-remove",
    "token",
    "token-remove",
    "host-scan",
    "host-trust",
    "test",
    "push-on",
    "push-off",
    "rotate",
    "resume",
    "paths",
];

/// No `Debug`: the token must never reach a log through a derived impl.
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct GitForm {
    token: String,
    host_key: String,
    paths: String,
}

enum Done {
    /// Back to the tab with a notice.
    Notice(&'static str),
    /// A page of its own: title and body.
    Page(&'static str, String),
}

/// `POST /workloads/{id}/git/{verb}`.
pub async fn verb(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path((id, verb)): Path<(String, String)>,
    Form(form): Form<GitForm>,
) -> Response {
    if !VERBS.contains(&verb.as_str()) || !valid_workload_id(&id) {
        return not_found(&me);
    }
    let path = format!("/workloads/{id}/git/{verb}");
    if let Err(response) = gate(&admin, &me, &id, Scope::Write, Confirm::NotNeeded, &path).await {
        return response;
    }
    match run(&admin, &me, &id, &verb, form).await {
        Ok(Done::Page(title, body)) => {
            audit(&admin, &me, &path, 200).await;
            page(&me, "projects", title, &body)
        }
        Ok(Done::Notice(code)) => finish(&admin, &me, &id, &path, Ok(code)).await,
        Err(error) => finish(&admin, &me, &id, &path, Err(error)).await,
    }
}

async fn run(
    admin: &Admin,
    me: &Signed,
    id: &str,
    verb: &str,
    form: GitForm,
) -> Result<Done, ApiError> {
    let app = &admin.app;
    let (state, target) = (State(app.clone()), Path(id.to_owned()));
    let push = |body: PushBody| git::change_push(app, id, body);
    Ok(Done::Notice(match verb {
        "key" => git::put_key(state, target).await.map(|_| "git_key")?,
        "key-remove" => git::delete_key(state, target).await.map(|_| "git_key_removed")?,
        "token" => {
            let token = form.token.trim();
            builder::validate_git_token(token).map_err(|_| {
                ApiError::bad_request(
                    "erişim anahtarı boş olamaz, boşluk veya özel karakter içeremez",
                )
            })?;
            let body = Json(typed(json!({ "token": token }))?);
            git::put_token(state, target, body).await.map(|_| "git_token")?
        }
        "token-remove" => git::delete_token(state, target).await.map(|_| "git_token_removed")?,
        "host-trust" => {
            let body = Json(HostKeyBody { host_key: form.host_key });
            git::put_host_key(state, target, body).await.map(|_| "git_host")?
        }
        "host-scan" => {
            return Ok(match git::scan(app, id).await? {
                Ok((key, print)) => {
                    let host = git::view(app, id).await?.host;
                    let body = git_view::host_page(&me.csrf, id, &host, &key, &print);
                    Done::Page("Sunucu kimliği", body)
                }
                Err(error) => failure(id, &error),
            });
        }
        "test" => {
            let wanted = {
                let client = app.pool.get().await?;
                match crate::workloads::load(&client, id).await?.source {
                    Some(Source::Git { git_ref, .. }) => git_ref,
                    _ => None,
                }
            };
            return Ok(match git::check(app, id).await? {
                Ok(found) => Done::Page(
                    "Bağlantı denemesi",
                    git_view::branches_page(id, wanted.as_deref(), &found),
                ),
                Err(error) => failure(id, &error),
            });
        }
        "push-on" => match push(PushBody { enabled: Some(true), ..PushBody::default() }).await? {
            Some(secret) => return secret_page(admin, id, &secret).await,
            None => "git_push_on",
        },
        "rotate" => {
            let secret = git::new_secret(app, id).await?;
            return secret_page(admin, id, &secret).await;
        }
        "push-off" => push(PushBody { enabled: Some(false), ..PushBody::default() })
            .await
            .map(|_| "git_push_off")?,
        "resume" => push(PushBody { paused: Some(false), ..PushBody::default() })
            .await
            .map(|_| "git_resumed")?,
        _ => {
            let paths: Vec<String> = form
                .paths
                .lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect();
            check_watch_paths(&paths).map_err(|_| {
                ApiError::bad_request(
                    "en çok 20 yol, her biri en çok 100 karakter. Yollar deponun kökünden başlar: \
                     başında / olmaz, içinde .. veya ters bölü olmaz",
                )
            })?;
            push(PushBody { watch_paths: Some(paths), ..PushBody::default() })
                .await
                .map(|_| "git_paths")?
        }
    }))
}

fn failure(id: &str, error: &RemoteError) -> Done {
    Done::Page("Bağlantı kurulamadı", git_view::failure_page(id, error))
}

async fn secret_page(admin: &Admin, id: &str, secret: &str) -> Result<Done, ApiError> {
    let view = git::view(&admin.app, id).await?;
    let address = view.hook_url.unwrap_or_default();
    Ok(Done::Page("Webhook bilgileri", git_view::secret_page(id, &view.host, &address, secret)))
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct BranchForm {
    id: String,
    url: String,
}

/// `POST /git/branches`: the branch list of a form, for `git.js`. Without `url` it reads the
/// workload's own address, which may be asked by whoever may deploy it.
pub async fn branches(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Form(form): Form<BranchForm>,
) -> Response {
    let url = builder::normalize_git_url(form.url.trim());
    let id = Some(form.id.as_str()).filter(|id| !id.is_empty());
    let needed = if url.is_empty() { Scope::Deploy } else { Scope::Write };
    let valid = id.is_none_or(|id| valid_workload_id(id) && !ops::is_automation(id));
    if !valid || !me.actor.allows(needed) || (url.is_empty() && id.is_none()) {
        return Json(json!({ "error": "Önce git adresini yaz." })).into_response();
    }
    let found = match id {
        Some(id) if url.is_empty() => git::check(&admin.app, id).await,
        _ => git::branches(&admin.app, id, &url).await,
    };
    Json(match found {
        Ok(Ok(found)) => json!({ "default": found.default, "branches": found.names }),
        Ok(Err(error)) => json!({ "error": git_view::explain(&error) }),
        Err(_) => {
            json!({ "error": "Şu an başka bir deneme sürüyor. Birkaç saniye sonra yeniden dene." })
        }
    })
    .into_response()
}

pub async fn script() -> Response {
    ([(CONTENT_TYPE, "text/javascript; charset=utf-8")], include_str!("git.js")).into_response()
}
