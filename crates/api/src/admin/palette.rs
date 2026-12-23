// SPDX-License-Identifier: FSL-1.1-ALv2
//! `GET /palette.json`: what the command palette (`kolay.js`) can jump to, only as far as the
//! session may see. Names, addresses and links; no value of anything. Actions are links that open
//! the page's own dialog, so this file starts nothing.

use super::inventory::Row;
use super::{Admin, Signed, failed, inventory_routes, ops};
use crate::access::Scope;
use axum::Json;
use axum::extract::{Extension, State};
use axum::response::{IntoResponse, Response};
use contract::model::{Source, Workload};
use contract::store;
use serde_json::{Value, json};

#[derive(Clone, Copy)]
struct Scopes {
    deploy: bool,
    write: bool,
    admin: bool,
}

fn pages(may: Scopes) -> Vec<Value> {
    let mut out: Vec<Value> = super::ui::NAV
        .iter()
        .flat_map(|(_, entries)| entries.iter())
        .filter(|(key, ..)| may.admin || !matches!(*key, "tokens" | "audit"))
        .map(|(_, href, _, label)| json!([label, href]))
        .collect();
    if may.write {
        out.push(json!(["Yeni uygulama", "/workloads/new"]));
        out.push(json!(["Yeni veritabanı", "/workloads/new/database"]));
    }
    if may.admin {
        out.push(json!(["Yeni servis", "/workloads/new/service"]));
    }
    out
}

/// One engine workload: its kind, hosts, the tabs its page really has and the actions on offer.
fn app(w: &Workload, may: Scopes) -> Value {
    let compose = w.spec.compose_text().is_some();
    let database = w.spec.database.is_some();
    let kind = if database {
        "db"
    } else if compose {
        "service"
    } else {
        "app"
    };
    let mut hosts = w.hosts.clone();
    hosts.extend(w.spec.compose.as_ref().map(|c| c.hosts()).unwrap_or_default());
    let mut tabs = vec!["general", "environment", "deployments", "logs", "events"];
    if compose {
        tabs.extend(["parts", "service"]);
    }
    if matches!(w.source, Some(Source::Git { .. })) {
        tabs.push("git");
    }
    tabs.push("tasks");
    if w.spec.compose.is_some() || !w.spec.volumes.is_empty() {
        tabs.push("volumes");
    }
    if database || contract::backups::backs_up_volumes(&w.spec) {
        tabs.push("backups");
    }
    if !database {
        tabs.push("traffic");
    }
    let changeable = !ops::is_automation(&w.id);
    if may.write && changeable {
        tabs.push("danger");
    }
    let mut actions = vec!["logs"];
    if may.deploy && changeable {
        actions.push("deploy");
        if w.replicas > 0 {
            actions.push("restart");
        }
    }
    json!({ "i": w.id, "k": kind, "h": hosts, "t": tabs, "a": actions })
}

/// Resources still in Coolify (the engine's own are in `apps`).
fn other(rows: &[Row]) -> Vec<Value> {
    rows.iter()
        .filter(|row| row.kind != "engine")
        .map(|row| {
            let kind = match row.kind {
                "db" => "Coolify veritabanı",
                "service" => "Coolify servisi",
                _ => "Coolify uygulaması",
            };
            json!([row.name, kind, row.href, row.domains.join(" ")])
        })
        .collect()
}

pub async fn json_index(
    State(admin): State<Admin>,
    Extension(me): Extension<Signed>,
) -> Result<Response, Response> {
    let may = Scopes {
        deploy: me.actor.allows(Scope::Deploy),
        write: me.actor.allows(Scope::Write),
        admin: me.actor.allows(Scope::Admin),
    };
    let client = admin.app.pool.get().await.map_err(failed)?;
    let list = store::list_applications(&client).await.map_err(failed)?;
    drop(client);
    let (rows, customers) = inventory_routes::palette_rows(&admin, &list).await?;
    let apps: Vec<Value> = list.iter().map(|w| app(w, may)).collect();
    let body = json!({
        "pages": pages(may), "apps": apps, "other": other(&rows), "customers": customers,
    });
    Ok(Json(body).into_response())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_index_holds_only_what_the_session_may_open() {
        let read = Scopes { deploy: false, write: false, admin: false };
        let all = Scopes { deploy: true, write: true, admin: true };
        let text = |may| serde_json::to_string(&pages(may)).unwrap();
        for admin_only in ["/tokens", "/audit", "/workloads/new"] {
            assert!(!text(read).contains(admin_only), "{admin_only}");
            assert!(text(all).contains(admin_only), "{admin_only}");
        }
        let workload = Workload {
            id: "web".into(),
            uid: String::new(),
            image: "x".into(),
            replicas: 1,
            node_id: None,
            port: None,
            hosts: vec!["a.example.com".into()],
            spec: Default::default(),
            source: None,
            generation: 1,
            observed_generation: 1,
            current_release: None,
            last_deploy_failed: false,
        };
        let seen = app(&workload, read);
        assert_eq!(seen["a"], json!(["logs"]));
        assert!(!seen["t"].to_string().contains("danger"));
        assert_eq!(app(&workload, all)["a"], json!(["logs", "deploy", "restart"]));
        let shadow = Workload { id: "shadow-1".into(), ..workload };
        assert_eq!(app(&shadow, all)["a"], json!(["logs"]));
    }
}
