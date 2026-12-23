// SPDX-License-Identifier: FSL-1.1-ALv2
//! Deletes that can be undone, for the admin UI only (`contract::trash`). What a deleted workload
//! had may belong to somebody else by now, so a restore checks everything it shares with others.
//! `DELETE /v1/workloads/{id}` stays final: the platform deletes for its customers, whose secrets
//! must not stay behind.

use crate::AppState;
use crate::access::Actor;
use crate::admission::Footprint;
use crate::error::ApiError;
use crate::workloads::{check_text_scope, ensure_hosts_free, ensure_unlinked};
use axum::http::StatusCode;
use contract::model::Spec;
use contract::store;
use contract::trash::{self, Entry};
use tokio_postgres::Client;

pub const GONE: &str = "Bu kayıt artık çöp kutusunda değil. Geri alınmış, kalıcı silinmiş ya da \
                        süresi dolmuş olabilir.";

/// Deletes the workload; the number of its entry, or `None` when it is not one that is kept.
pub async fn delete(app: &AppState, actor: &Actor, id: &str) -> Result<Option<i64>, ApiError> {
    let mut client = app.pool.get().await?;
    let _room = app.admission_lock.lock().await; // no link can be added while we look
    ensure_unlinked(&client, id).await?;
    let missing = || ApiError::not_found(format!("no workload {id:?}"));
    if !trash::keeps(id) {
        return if store::delete_workload(&client, id).await? { Ok(None) } else { Err(missing()) };
    }
    // The copy would hold the old password while the database takes the new one.
    let rotating: bool = client
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM engine.database_jobs j
                 JOIN engine.workloads w ON w.uid = j.workload_uid
                 WHERE w.id = $1 AND j.kind = 'rotate' AND j.status IN ('queued', 'running'))",
            &[&id],
        )
        .await?
        .get(0);
    if rotating {
        return Err(ApiError::conflict(
            "Bu veritabanının parolası şu anda değişiyor. Bitince yeniden dene.",
        ));
    }
    trash::delete_workload(&mut client, id, &actor.name).await?.map(Some).ok_or_else(missing)
}

pub struct Undone {
    pub deploying: bool,
    /// What did not come back, one sentence each.
    pub left_out: Vec<String>,
}

/// Brings the workload of an entry back, without what is no longer free.
pub async fn restore(app: &AppState, actor: &Actor, entry: &Entry) -> Result<Undone, ApiError> {
    check_text_scope(actor, [Some(&entry.spec), None])?;
    let mut client = app.pool.get().await?;
    let _room = app.admission_lock.lock().await;
    if entry.taken {
        return Err(ApiError::conflict(format!(
            "{} adında başka bir uygulama var. Önce onu sil, sonra bunu geri al.",
            entry.workload_id
        )));
    }
    if entry.data_unsure() {
        return Err(ApiError::conflict(format!(
            "{} adı bu silmeden sonra başka bir servis için kullanılmış. Diskteki veriler ona ait \
             olabileceği için geri alınmadı.",
            entry.workload_id
        )));
    }
    let mut left_out = Vec::new();
    let (hosts, mut spec) = free_hosts(&client, entry, &mut left_out).await?;
    keep_links(&client, entry, &mut spec, &mut left_out).await?;
    free_vpn_port(&client, &mut spec, &mut left_out).await?;
    if entry.replicas > 0 {
        let after = app.node.footprint(&spec);
        let node = entry.node_id.as_deref();
        app.node
            .admit(&client, &entry.workload_id, node, Footprint::default(), after)
            .await
            .map_err(|error| match error.status() {
                StatusCode::CONFLICT => {
                    let why = error.detail().to_owned();
                    error.with_detail(format!(
                        "Sunucuda bunun için yer yok. Başka bir uygulamayı durdurup yeniden dene. \
                         ({why})"
                    ))
                }
                _ => error,
            })?;
    }
    let done = trash::restore(&mut client, entry.id, &hosts, &spec).await.map_err(|error| {
        if error.is_unique_violation() {
            ApiError::conflict("Adı ya da VPN portu bu sırada alındı. Sayfayı yenileyip bak.")
        } else {
            error.into()
        }
    })?;
    let done = done.ok_or_else(|| ApiError::not_found(GONE))?;
    left_out.extend(
        done.lost_sets
            .iter()
            .map(|set| format!("{set} ortak değişken grubu silinmiş, değişkenleri gelmedi.")),
    );
    Ok(Undone { deploying: done.deploying, left_out })
}

/// The hosts nobody else took, and the spec without the others.
async fn free_hosts(
    client: &Client,
    entry: &Entry,
    left_out: &mut Vec<String>,
) -> Result<(Vec<String>, Spec), ApiError> {
    let mut spec = entry.spec.clone();
    let routed = spec.compose.as_ref().map(|compose| compose.hosts()).unwrap_or_default();
    let mut taken = Vec::new();
    for host in entry.hosts.iter().chain(&routed) {
        match ensure_hosts_free(client, &entry.workload_id, std::slice::from_ref(host)).await {
            Ok(()) => {}
            Err(error) if error.status() == StatusCode::CONFLICT => {
                left_out.push(format!("{host} alan adını artık başka bir uygulama kullanıyor."));
                taken.push(host.clone());
            }
            Err(error) => return Err(error),
        }
    }
    let free = |host: &String| !taken.contains(host);
    if let Some(compose) = &mut spec.compose {
        for route in &mut compose.routes {
            route.hosts.retain(free);
        }
        compose.routes.retain(|route| !route.hosts.is_empty());
    }
    spec.edge.noindex_hosts.retain(free);
    Ok((entry.hosts.iter().filter(|host| free(host)).cloned().collect(), spec))
}

/// Keeps the links whose database is still the same one, not a new one of the same name.
async fn keep_links(
    client: &Client,
    entry: &Entry,
    spec: &mut Spec,
    left_out: &mut Vec<String>,
) -> Result<(), ApiError> {
    for link in std::mem::take(&mut spec.databases) {
        let now = store::get_workload(client, &link.id).await?;
        let same = now.is_some_and(|found| entry.links.get(&link.id) == Some(&found.uid));
        if same {
            spec.databases.push(link);
        } else {
            left_out.push(format!(
                "{} veritabanının bağlantısı kurulmadı: veritabanı silinmiş ya da yerine yenisi \
                 açılmış.",
                link.id
            ));
        }
    }
    Ok(())
}

async fn free_vpn_port(
    client: &Client,
    spec: &mut Spec,
    left_out: &mut Vec<String>,
) -> Result<(), ApiError> {
    let Some(port) = spec.vpn_port else { return Ok(()) };
    let sql = "SELECT 1 FROM engine.workloads WHERE spec ->> 'vpn_port' = $1";
    if client.query_opt(sql, &[&port.to_string()]).await?.is_some() {
        spec.vpn_port = None;
        left_out
            .push("VPN üzerinden erişim kapalı geldi: portunu başka bir veritabanı aldı.".into());
    }
    Ok(())
}
