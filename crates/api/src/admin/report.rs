// SPDX-License-Identifier: FSL-1.1-ALv2
//! "Rapor indir": one masked text file about a workload, to paste to a support person or an
//! assistant. Names of variables are in it, their values never: the log masker (`scrub`) runs over
//! the whole text, after every value the workload is given has been blanked by itself.

use super::explain::explain;
use super::{Admin, Signed, failed, not_found, pages, scrub};
use crate::logs;
use axum::extract::{Extension, Path, Query, State};
use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use axum::response::{IntoResponse, Response};
use contract::store;
use std::fmt::Write;

const BUILD_LINES: usize = 60;
const RUN_LINES: u32 = 100;
const RUN_BYTES: usize = 1024 * 1024;
/// Shorter values are words like `1` or `on`; blanking them would blank the report.
const SHORTEST_SECRET: usize = 4;
const HARMLESS: [&str; 3] = ["true", "false", "production"];

/// `values` blanked wherever they stand, each line of a longer one too, then the masker.
fn mask(text: &str, names: &[String], values: &[String]) -> String {
    let mut parts: Vec<&str> = values
        .iter()
        .flat_map(|value| std::iter::once(value.as_str()).chain(value.lines().map(str::trim)))
        .filter(|part| part.len() >= SHORTEST_SECRET && !HARMLESS.contains(part))
        .collect();
    // The longest first, so that a part of one does not leave the rest of another behind.
    parts.sort_by_key(|part| std::cmp::Reverse(part.len()));
    let mut out = text.to_owned();
    for part in parts {
        out = out.replace(part, "***");
    }
    scrub::text(&out, names)
}

fn last_lines(text: &str, count: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(count)..].join("\n")
}

/// `GET /workloads/{id}/report.txt`.
pub async fn download(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
    Path(id): Path<String>,
) -> Result<Response, Response> {
    let client = admin.app.pool.get().await.map_err(failed)?;
    let Some(w) = store::get_workload(&client, &id).await.map_err(failed)? else {
        return Ok(not_found(&me));
    };
    // Everything the workload is given: its own, shared, and the linked databases' variables.
    let mut pairs = store::env_pairs(&client, &id).await.map_err(failed)?;
    pairs.extend(store::build_pairs(&client, &id).await.map_err(failed)?);
    for link in &w.spec.databases {
        pairs.extend(store::env_pairs(&client, &link.id).await.map_err(failed)?);
    }
    let releases = store::list_releases(&client, &id, 1).await.map_err(failed)?;
    let release = match releases.first() {
        Some(found) => store::get_release(&client, &id, found.id).await.map_err(failed)?,
        None => None,
    };
    drop(client);

    let mut out = format!("DeployVera durum raporu: {id}\n\n");
    let _ = writeln!(out, "Durum: {}", pages::state_look(&w).1);
    let _ = writeln!(out, "Çalışan kopya: {}", w.replicas);
    let _ = writeln!(out, "Alan adları: {}", w.hosts.join(", "));
    let names: Vec<String> = pairs.iter().map(|(key, _)| key.clone()).collect();
    let mut listed = names.clone();
    listed.sort();
    listed.dedup();
    let _ = writeln!(out, "Değişken adları (değerler yazılmaz): {}", listed.join(", "));
    match &release {
        None => out.push_str("\nHenüz yayın yok.\n"),
        Some(r) => {
            let _ = writeln!(
                out,
                "\n## Son yayın\nNumara: {}\nDurum: {}\nBaşlangıç (UTC): {}\nKaynak: {}",
                r.id,
                r.status,
                r.created_at,
                pages::without_userinfo(r.source_ref.as_deref().unwrap_or("-")),
            );
            let log = r.log.as_deref().unwrap_or("");
            if r.status == "failed" {
                let found = explain(r.error.as_deref(), log);
                let _ = writeln!(
                    out,
                    "Hata: {}\nAçıklama: {}\nYapılacak: {}",
                    r.error.as_deref().unwrap_or("-"),
                    found.what,
                    found.todo
                );
                if let Some(line) = found.line {
                    let _ = writeln!(out, "İlgili satır: {line}");
                }
            }
            let _ = writeln!(
                out,
                "\n## Derleme kaydı (son {BUILD_LINES} satır)\n{}",
                last_lines(log, BUILD_LINES)
            );
        }
    }
    let query = serde_json::from_value(serde_json::json!({ "tail": RUN_LINES, "follow": false }))
        .map_err(failed)?;
    let answer =
        logs::container_logs(State(admin.app.clone()), Path(id.clone()), Query(query)).await;
    let _ = writeln!(out, "\n## Çalışma kaydı (son {RUN_LINES} satır)");
    match answer {
        Ok(response) => {
            let bytes = axum::body::to_bytes(response.into_body(), RUN_BYTES).await;
            out.push_str(&String::from_utf8_lossy(&bytes.unwrap_or_default()));
        }
        Err(error) => {
            let _ = writeln!(out, "Alınamadı: {}", error.detail());
        }
    }
    let values: Vec<String> = pairs.into_iter().map(|(_, value)| value).collect();
    let text = mask(&out, &names, &values);
    let headers = [
        (CONTENT_TYPE, "text/plain; charset=utf-8".to_owned()),
        // `id` passed the database: a workload id is [a-z0-9-].
        (CONTENT_DISPOSITION, format!("attachment; filename=\"rapor-{}.txt\"", w.id)),
    ];
    Ok((headers, text).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_value_and_no_token_survives_the_report() {
        let values =
            vec!["hunter2pass".to_owned(), "first-part\nsecond-part".to_owned(), "on".to_owned()];
        let text = "boot hunter2pass ok\nkey second-part\npush ghp_abcdefgh12345678\n\
                    postgres://u:linkpw@db/x\nstill on";
        let out = mask(text, &["PASSWORD".to_owned()], &values);
        for secret in ["hunter2pass", "second-part", "ghp_abcdefgh", "linkpw"] {
            assert!(!out.contains(secret), "{secret} in {out}");
        }
        assert!(out.contains("still on"));
    }
}
