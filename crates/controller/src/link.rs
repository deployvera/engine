// SPDX-License-Identifier: FSL-1.1-ALv2
//! The private path from an application to its managed databases: one internal network per link,
//! with exactly those two workloads on it. Per link and not per database, so two applications of
//! one database do not reach each other through it.
//!
//! A deploy joins its container before it starts; [`sync`] covers everything else (a link added to
//! a running database, a link removed, a workload deleted), and [`out_of_sync`] tells the planner
//! when it is needed. A new link opens at once, its variable arrives with the next deploy; a
//! removed link is closed at once.

use crate::compose::{pick_subnet, pool_range};
use crate::plan::WorkloadView;
use crate::runtime::{Instance, LINK_PREFIX, Runtime};
use crate::work::{Ctx, text};
use contract::model::{Database, Workload};
use contract::store;
use std::collections::BTreeMap;
use tokio::sync::Semaphore;

/// The planner's key for [`sync`]; no workload id holds a `_`.
pub const JOB: &str = "_links";

/// Picking a free subnet and creating the network must not interleave.
static ONE_AT_A_TIME: Semaphore = Semaphore::const_new(1);

/// Held while containers are joined to link networks, and while an in-place restore takes a
/// database off them: [`sync`] must not put it back.
pub(crate) static JOINING: Semaphore = Semaphore::const_new(1);

/// The pool search wants the name to be a project's plus `_default`.
fn project(app: &str, database: &str) -> String {
    format!("{LINK_PREFIX}{app}_{database}")
}

pub fn network_name(app: &str, database: &str) -> String {
    format!("{}_default", project(app, database))
}

pub(crate) fn password(database: &Database, env: &[(String, String)]) -> Option<String> {
    let key = database.password_key();
    env.iter().find(|(name, _)| name == key).map(|(_, value)| value.clone())
}

/// Network name -> the application and the database on it, for every declared link.
fn wanted<'a>(
    links: impl Iterator<Item = (&'a str, &'a str)>,
    is_database: impl Fn(&str) -> bool,
) -> BTreeMap<String, (&'a str, &'a str)> {
    links
        .filter(|(_, database)| is_database(database))
        .map(|(app, database)| (network_name(app, database), (app, database)))
        .collect()
}

/// The containers of the two workloads of a link that are not on its network.
fn absent<'a>(
    name: &'a str,
    (app, database): (&'a str, &'a str),
    instances: &'a [Instance],
) -> impl Iterator<Item = &'a Instance> {
    instances.iter().filter(move |i| {
        (i.workload == app || i.workload == database) && !i.links.iter().any(|l| l == name)
    })
}

pub fn out_of_sync(views: &[WorkloadView], instances: &[Instance], existing: &[String]) -> bool {
    let wanted = wanted(
        views.iter().flat_map(|v| v.links.iter().map(move |d| (v.id.as_str(), d.as_str()))),
        |id| views.iter().any(|v| v.id == id && v.database),
    );
    existing.iter().any(|name| !wanted.contains_key(name))
        || wanted.iter().any(|(name, pair)| absent(name, *pair, instances).next().is_some())
}

async fn ensure<R: Runtime>(ctx: &Ctx<'_, R>, name: &str) -> Result<(), String> {
    let _turn = ONE_AT_A_TIME.acquire().await.map_err(text)?;
    let pool = pool_range(&ctx.config.policy.compose_pool)?;
    let used = ctx.runtime.network_subnets().await?;
    let project = name.strip_suffix("_default").unwrap_or(name);
    let subnet = pick_subnet(pool, &used, project)?;
    ctx.runtime.ensure_link_network(name, &subnet).await
}

/// What a deploy of `workload` needs: the link networks, created; for an application also the
/// connection URLs in `env` (never stored) and their passwords in `secrets`.
pub(crate) async fn attach<R: Runtime>(
    ctx: &Ctx<'_, R>,
    workload: &Workload,
    env: &mut Vec<(String, String)>,
    secrets: &mut Vec<String>,
) -> Result<Vec<String>, String> {
    let mut names = Vec::new();
    for link in &workload.spec.databases {
        let found = store::get_workload(ctx.client, &link.id).await.map_err(text)?;
        let Some(database) = found.and_then(|workload| workload.spec.database) else {
            return Err(format!("the linked database {} does not exist", link.id));
        };
        if let Some(variable) = &link.env {
            let stored = store::env_pairs(ctx.client, &link.id).await.map_err(text)?;
            let password = password(&database, &stored)
                .ok_or_else(|| format!("the database {} has no password", link.id))?;
            env.retain(|(key, _)| key != variable);
            env.push((variable.clone(), database.url(&link.id, &password)));
            secrets.push(password);
        }
        names.push(network_name(&workload.id, &link.id));
    }
    if workload.spec.database.is_some() {
        let apps = store::linked_by(ctx.client, &workload.id).await.map_err(text)?;
        names.extend(apps.iter().map(|app| network_name(app, &workload.id)));
    }
    for name in &names {
        ensure(ctx, name).await?;
    }
    Ok(names)
}

/// Removes the networks no link wants and attaches the containers that are missing from theirs.
pub(crate) async fn sync<R: Runtime>(ctx: &Ctx<'_, R>) -> Result<(), String> {
    // The networks first: one that exists now was made for a link the read below still sees.
    let existing = ctx.runtime.link_networks().await?;
    let workloads = store::list_workloads(ctx.client).await.map_err(text)?;
    let wanted = wanted(
        workloads
            .iter()
            .flat_map(|w| w.spec.databases.iter().map(move |l| (w.id.as_str(), l.id.as_str()))),
        |id| workloads.iter().any(|w| w.id == id && w.spec.database.is_some()),
    );
    let mut failed = Vec::new();
    for name in existing.iter().filter(|name| !wanted.contains_key(*name)) {
        match ctx.runtime.remove_link_network(name).await {
            Ok(()) => eprintln!("removed the network {name}: the link is gone"),
            Err(error) => failed.push(error),
        }
    }
    let _joining = JOINING.acquire().await.map_err(text)?;
    let restoring = ctx
        .client
        .query(
            "SELECT target_id FROM engine.database_restores WHERE in_place AND status = 'running'",
            &[],
        )
        .await
        .map_err(text)?;
    let restoring: Vec<String> = restoring.iter().map(|row| row.get(0)).collect();
    let instances = ctx.runtime.list().await?;
    for (name, pair) in &wanted {
        let joinable = absent(name, *pair, &instances).filter(|i| !restoring.contains(&i.workload));
        for instance in joinable {
            let joined = async {
                ensure(ctx, name).await?;
                ctx.runtime.join(&instance.id, name, &instance.workload).await
            };
            if let Err(error) = joined.await {
                failed.push(error);
            }
        }
    }
    if failed.is_empty() { Ok(()) } else { Err(failed.join("; ")) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use contract::model::ClientIpMode;

    fn view(id: &str, database: bool, links: &[&str]) -> WorkloadView {
        WorkloadView {
            id: id.into(),
            replicas: 1,
            hosts: vec![],
            image: "i".into(),
            generation: 1,
            observed_generation: 1,
            current_release: Some(1),
            latest_release: Some("live".into()),
            compose: None,
            client_ip_mode: ClientIpMode::Header,
            stateful: database,
            database,
            links: links.iter().map(|l| (*l).to_owned()).collect(),
        }
    }

    fn instance(workload: &str, links: &[&str]) -> Instance {
        Instance {
            id: workload.into(),
            workload: workload.into(),
            release: 1,
            running: true,
            host_port: None,
            address: None,
            links: links.iter().map(|l| (*l).to_owned()).collect(),
        }
    }

    #[test]
    fn links_are_in_sync_only_when_networks_and_members_match() {
        let views = [view("app", false, &["db"]), view("db", true, &[]), view("other", false, &[])];
        let name = network_name("app", "db");
        let on = [instance("app", &[&name]), instance("db", &[&name]), instance("other", &[])];
        assert!(!out_of_sync(&views, &on, std::slice::from_ref(&name)));
        // Nothing runs and no network yet: the deploy makes it, the planner has nothing to do.
        assert!(!out_of_sync(&views, &[], &[]));
        // A side is missing from its network.
        assert!(out_of_sync(&views, &[instance("db", &[])], std::slice::from_ref(&name)));
        // Unlinked, or a side deleted: the network has to go.
        let unlinked = [view("app", false, &[]), view("db", true, &[])];
        assert!(out_of_sync(&unlinked, &on, std::slice::from_ref(&name)));
        assert!(out_of_sync(&[view("app", false, &["db"])], &[], std::slice::from_ref(&name)));
    }

    #[test]
    fn two_pairs_never_share_a_network_name() {
        assert_ne!(network_name("a-b", "c"), network_name("a", "b-c"));
    }
}
