// SPDX-License-Identifier: FSL-1.1-ALv2
//! "API anahtarları": the tokens of `GET /v1/tokens` with create and revoke, `admin` only. A new
//! token is on the answer of its own creation and nowhere else; no hash is ever read.

use super::ops_routes::audit;
use super::ops_view::{confirm_input, form};
use super::pages::{alert, esc};
use super::ui::{dialog, dot, empty, icon};
use super::{Admin, Signed, failed, ops, page as shell};
use crate::access::Scope;
use crate::error::ApiError;
use crate::tokens;
use axum::Json;
use axum::extract::{Extension, Form, Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Redirect, Response};
use serde::Deserialize;
use serde_json::Value;
use std::fmt::Write;

const TITLE: &str = "API anahtarları";

#[derive(Deserialize)]
pub struct Done {
    done: Option<String>,
}

#[derive(Deserialize)]
pub struct RevokeForm {
    #[serde(default)]
    confirm: String,
}

fn answer(me: &Signed, status: StatusCode, body: &str) -> Response {
    (status, shell(me, "tokens", TITLE, body)).into_response()
}

fn not_admin(me: &Signed) -> Response {
    let body = "<p>API anahtarlarını yalnız admin yetkili anahtar görebilir.</p>";
    answer(me, StatusCode::FORBIDDEN, body)
}

pub async fn page(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Query(query): Query<Done>,
) -> Result<Response, Response> {
    if !me.actor.allows(Scope::Admin) {
        return Ok(not_admin(&me));
    }
    let list = tokens::list(State(admin.app)).await.map_err(failed_api)?.0;
    let notice = query.done.as_deref().and_then(ops::notice);
    let mut body = notice
        .map(|text| format!("<p class=\"flash good\" role=\"status\">{text}</p>"))
        .unwrap_or_default();
    body.push_str(&render(&me.csrf, &me.actor.name, list.as_array().map_or(&[], Vec::as_slice)));
    Ok(answer(&me, StatusCode::OK, &body))
}

fn failed_api(error: crate::error::ApiError) -> Response {
    failed(error.detail())
}

/// `POST /tokens/{id}/revoke`. Names are unique, so the session's own token is told by its name.
pub async fn revoke(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(id): Path<i64>,
    Form(typed): Form<RevokeForm>,
) -> Result<Response, Response> {
    let path = format!("/tokens/{id}/revoke");
    let refuse = async |status: StatusCode, why: &str| {
        audit(&admin, &me, &path, status.as_u16()).await;
        let body =
            format!("<p><a href=\"/tokens\">&larr; {TITLE}</a></p><p class=\"bad\">{why}</p>");
        Ok(answer(&me, status, &body))
    };
    if !me.actor.allows(Scope::Admin) {
        audit(&admin, &me, &path, 403).await;
        return Ok(not_admin(&me));
    }
    let list = tokens::list(State(admin.app.clone())).await.map_err(failed_api)?.0;
    let found = list.as_array().and_then(|all| all.iter().find(|t| t["id"] == id));
    let Some(name) = found.and_then(|token| token["name"].as_str()) else {
        return refuse(StatusCode::NOT_FOUND, "Böyle bir anahtar yok.").await;
    };
    if name == me.actor.name {
        let why = "Bu oturumun kendi anahtarı buradan iptal edilemez.";
        return refuse(StatusCode::CONFLICT, why).await;
    }
    if typed.confirm.trim() != name {
        return refuse(StatusCode::BAD_REQUEST, "Onay eksik: anahtarın adını aynen yaz.").await;
    }
    if let Err(error) = tokens::revoke(State(admin.app.clone()), Path(id)).await {
        return refuse(error.status(), "Anahtar iptal edilemedi; zaten iptal edilmiş olabilir.")
            .await;
    }
    audit(&admin, &me, &path, 303).await;
    Ok(Redirect::to("/tokens?done=token_revoked").into_response())
}

const SCOPES: [(&str, &str); 4] = [
    ("read", "Yalnız okuma"),
    ("deploy", "Yayınlama ve yeniden başlatma"),
    ("write", "Ayar ve değişken değiştirme"),
    ("admin", "Her şey (yönetici)"),
];

fn create_dialog(csrf: &str) -> String {
    let scopes: String = SCOPES
        .iter()
        .map(|(value, label)| format!("<option value=\"{value}\">{label}</option>"))
        .collect();
    let inner = format!(
        "<label>Ad (küçük harf, rakam, tire)<input name=\"name\" required maxlength=\"64\" \
         autocomplete=\"off\" placeholder=\"yedek-betigi\"></label>\
         <label>Ne yapabilsin<select name=\"scope\">{scopes}</select></label>\
         <label>Kaç gün geçerli olsun (boş: süresiz)<input name=\"days\" inputmode=\"numeric\" \
         value=\"90\" autocomplete=\"off\"></label><button class=\"primary\">Oluştur</button>"
    );
    let add = dialog(
        "token-new",
        "primary",
        &format!("{} Anahtar oluştur", icon("plus")),
        "Anahtar oluştur",
        &format!(
            "<p>Anahtar yalnız bir kez gösterilir. Gereken en az yetkiyi seç.</p>{}",
            form(csrf, "/tokens", &inner)
        ),
    );
    format!("<div class=\"acts\">{add}</div>")
}

#[derive(Deserialize)]
pub struct CreateFields {
    name: String,
    scope: String,
    #[serde(default)]
    days: String,
}

/// `POST /tokens`: the answer is the only page that ever holds the token (`no-store`).
pub async fn create(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Form(fields): Form<CreateFields>,
) -> Response {
    let path = "/tokens";
    if !me.actor.allows(Scope::Admin) {
        audit(&admin, &me, path, 403).await;
        return not_admin(&me);
    }
    let outcome = async {
        let days = match fields.days.trim() {
            "" => None,
            text => Some(text.parse().map_err(|_| ApiError::bad_request("gün sayısı 1-3650"))?),
        };
        let body = tokens::CreateToken::new(
            fields.name.trim().to_owned(),
            vec![fields.scope.clone()],
            days,
        );
        let actor = Extension(me.actor.clone());
        tokens::create(State(admin.app.clone()), actor, Json(body)).await
    }
    .await;
    match outcome {
        Ok(made) => {
            audit(&admin, &me, path, 201).await;
            let answered = made.into_response();
            let bytes = axum::body::to_bytes(answered.into_body(), 4096).await.unwrap_or_default();
            let value: Value = serde_json::from_slice(&bytes).unwrap_or_default();
            let Some(token) = value["token"].as_str() else {
                return failed("token missing from the answer");
            };
            let body = format!(
                "<p class=\"flash good\" role=\"status\">Anahtar oluşturuldu.</p>\
                 <p>Şimdi kopyala: bu sayfadan çıkınca bir daha gösterilmez.</p>\
                 <pre class=\"code\">{}</pre><p><a href=\"/tokens\">&larr; {TITLE}</a></p>",
                esc(token)
            );
            answer(&me, StatusCode::OK, &body)
        }
        Err(error) => {
            audit(&admin, &me, path, error.status().as_u16()).await;
            let body =
                format!("<p><a href=\"/tokens\">&larr; {TITLE}</a></p>{}", alert(error.detail()));
            answer(&me, error.status(), &body)
        }
    }
}

fn render(csrf: &str, own: &str, tokens: &[Value]) -> String {
    let mut out = String::from(
        "<p class=\"hint\">Bir anahtar, bir programın motora senin adına bağlanmasını sağlar.</p>",
    );
    out.push_str(&create_dialog(csrf));
    if tokens.is_empty() {
        out.push_str(&empty("Kayıtlı anahtar yok."));
        return out;
    }
    out.push_str(
        "<table><tr><th>Ad</th><th>Yetkiler</th><th>Oluşturulma (UTC)</th>\
         <th>Son kullanım (UTC)</th><th>Durum</th><th></th></tr>",
    );
    let time = |value: &Value| {
        value.as_str().map_or_else(|| "-".to_owned(), |t| t.replace('T', " ").replace('Z', ""))
    };
    for token in tokens {
        let id = token["id"].as_i64().unwrap_or_default();
        let name = token["name"].as_str().unwrap_or_default();
        let scopes: Vec<&str> =
            token["scopes"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        let revoked = token["revoked_at"].as_str().is_some();
        let state = if revoked {
            dot("mute", &format!("İptal: {}", time(&token["revoked_at"])))
        } else {
            match token["expires_at"].as_str() {
                None => dot("ok", "Geçerli, süresiz"),
                Some(_) if token["expired"] == true => dot("mute", "Süresi doldu"),
                Some(_) => dot("ok", &format!("Geçerli, bitiş {}", time(&token["expires_at"]))),
            }
        };
        let button = if revoked {
            String::new()
        } else if name == own {
            "<span class=\"tag\">Bu oturum</span>".to_owned()
        } else {
            let inner =
                format!("{}<button class=\"danger\">İptal et</button>", confirm_input(name));
            dialog(
                &format!("revoke-{id}"),
                "quiet",
                "İptal et",
                &format!("{name} iptal edilsin mi?"),
                &format!(
                    "<p>Bu anahtarı kullanan her şey hemen erişimini kaybeder. Geri alınamaz.</p>{}",
                    form(csrf, &format!("/tokens/{id}/revoke"), &inner)
                ),
            )
        };
        let _ = write!(
            out,
            "<tr><td class=\"mono\">{}</td><td>{}</td><td>{}</td><td>{}</td><td>{state}</td><td>{button}</td></tr>",
            esc(name),
            esc(&scopes.join(", ")),
            time(&token["created_at"]),
            time(&token["last_used_at"]),
        );
    }
    out.push_str("</table>");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_another_live_token_gets_a_revoke_button() {
        let token = |id: i64, name: &str, revoked: Option<&str>| json!({"id": id, "name": name, "scopes": ["read"], "created_at": "2026-12-23T10:00:00Z", "last_used_at": null, "revoked_at": revoked});
        let list = [
            token(1, "me", None),
            token(2, "other", None),
            token(3, "old", Some("2026-12-23T11:00:00Z")),
        ];
        let html = render("tok", "me", &list);
        assert!(html.contains("/tokens/2/revoke") && html.contains("Bu oturum"));
        assert!(!html.contains("/tokens/1/revoke") && !html.contains("/tokens/3/revoke"));
    }
}
