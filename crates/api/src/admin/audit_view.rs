// SPDX-License-Identifier: FSL-1.1-ALv2
//! "İşlem geçmişi": `engine.audit_log`, newest first, `admin` only and read only. The rows come
//! from the query behind `GET /v1/audit`.

use super::host::url_encode;
use super::pages::esc;
use super::ui::{dot, empty};
use super::{Admin, Signed, failed, page as shell};
use crate::access::Scope;
use axum::extract::{Extension, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use std::fmt::Write;

const PER_PAGE: usize = 100;

#[derive(Deserialize)]
pub struct AuditQuery {
    q: Option<String>,
    before: Option<i64>,
}

struct Entry {
    id: i64,
    at: String,
    actor: String,
    method: String,
    path: String,
    status: i32,
}

pub async fn page(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Query(query): Query<AuditQuery>,
) -> Result<Response, Response> {
    if !me.actor.allows(Scope::Admin) {
        let body = "<p>İşlem geçmişini yalnız admin yetkili anahtar görebilir.</p>";
        let answer = shell(&me, "audit", "İşlem geçmişi", body);
        return Ok((StatusCode::FORBIDDEN, answer).into_response());
    }
    let q: String = query.q.unwrap_or_default().trim().chars().take(80).collect();
    let text = (!q.is_empty()).then_some(q.as_str());
    let client = admin.app.pool.get().await.map_err(failed)?;
    // One more than shown tells whether there is an older page.
    let rows = crate::tokens::audit_rows(&client, None, query.before, text, PER_PAGE as i64 + 1)
        .await
        .map_err(failed)?;
    let entries: Vec<Entry> = rows
        .iter()
        .map(|row| Entry {
            id: row.get(0),
            at: row.get::<_, Option<String>>(1).unwrap_or_default(),
            actor: row.get(2),
            method: row.get(3),
            path: row.get(4),
            status: row.get(5),
        })
        .collect();
    Ok(shell(&me, "audit", "İşlem geçmişi", &render(&q, &entries)))
}

fn render(q: &str, entries: &[Entry]) -> String {
    let mut out = format!(
        "<form method=\"get\" action=\"/audit\" class=\"find\"><input name=\"q\" value=\"{}\" \
         maxlength=\"80\" placeholder=\"kim, yöntem, yol veya sonuç\"><button>Süz</button></form>",
        esc(q)
    );
    if entries.is_empty() {
        out.push_str(&empty("Kayıt yok."));
        return out;
    }
    out.push_str(
        "<table><tr><th>Zaman (UTC)</th><th>Kim</th><th>Yöntem</th><th>Yol</th><th>Sonuç</th></tr>",
    );
    let shown = &entries[..entries.len().min(PER_PAGE)];
    for e in shown {
        let class = if e.status < 400 { "ok" } else { "bad" };
        let _ = write!(
            out,
            "<tr><td>{}</td><td>{}</td><td>{}</td><td class=\"mono\">{}</td><td>{}</td></tr>",
            esc(&e.at.replace('T', " ").replace('Z', "")),
            esc(&e.actor),
            esc(&e.method),
            esc(&e.path),
            dot(class, &e.status.to_string()),
        );
    }
    out.push_str("</table>");
    if let (true, Some(last)) = (entries.len() > PER_PAGE, shown.last()) {
        let keep = if q.is_empty() { String::new() } else { format!("&amp;q={}", url_encode(q)) };
        let _ =
            write!(out, "<p><a href=\"/audit?before={}{keep}\">Daha eski &rarr;</a></p>", last.id);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(n: i64) -> Vec<Entry> {
        (0..n)
            .map(|i| Entry {
                id: 1000 - i,
                at: "2026-12-23T10:00:00Z".into(),
                actor: "<b>".into(),
                method: "POST".into(),
                path: "/workloads/a/env/bulk".into(),
                status: 403,
            })
            .collect()
    }

    #[test]
    fn a_full_page_links_to_the_older_one_and_keeps_the_filter() {
        let html = render("a b&", &entries(101));
        assert_eq!(html.matches("<tr><td>").count(), 100);
        assert!(html.contains("/audit?before=901&amp;q=a"), "{html}");
        assert!(!html.contains("<b>") && html.contains("2026-12-23 10:00:00<"));
        assert!(!render("", &entries(100)).contains("before="));
        assert!(render("", &[]).contains("Kayıt yok"));
    }
}
