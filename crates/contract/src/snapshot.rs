// SPDX-License-Identifier: FSL-1.1-ALv2
//! What a release was made with, as name -> digest, so that "what changed since the live release"
//! can be answered without keeping or showing any value. Names are `r:<field>`, `r:env:<KEY>` and
//! `r:file:<service>:<path>` for what a restart applies, `b:...` for what only a build does.
//! Settings the edge applies at once (hosts, `edge`, `www_redirect`, tags, IP mode) are left out.

use crate::model::Workload;
use crate::store::{self, Error};
use crate::{files, secret};
use std::collections::{BTreeMap, BTreeSet};
use tokio_postgres::Client;

pub type Snapshot = BTreeMap<String, String>;

/// Spec fields that need a new build.
const BUILD_FIELDS: [&str; 9] = [
    "strategy",
    "publish_directory",
    "spa",
    "install_command",
    "build_command",
    "build",
    "dockerfile_target",
    "compose",
    "source",
];
const IMMEDIATE_FIELDS: [&str; 4] = ["edge", "www_redirect", "tags", "client_ip_mode"];

/// The workload's settings, variables and files as they are now.
pub async fn current(client: &Client, workload: &Workload) -> Result<Snapshot, Error> {
    let data = |error: serde_json::Error| Error::Data(error.to_string());
    let mut fields = match serde_json::to_value(&workload.spec).map_err(data)? {
        serde_json::Value::Object(map) => map,
        _ => return Err(Error::Data("the spec is not an object".into())),
    };
    fields.retain(|name, _| !IMMEDIATE_FIELDS.contains(&name.as_str()));
    fields.insert("source".into(), serde_json::to_value(&workload.source).map_err(data)?);
    fields.insert("port".into(), workload.port.into());

    let digest =
        |name: &str, value: &str| secret::digest(&workload.uid, name, value).map_err(Error::Data);
    let mut out = Snapshot::new();
    for (name, value) in &fields {
        let side = if BUILD_FIELDS.contains(&name.as_str()) { "b" } else { "r" };
        out.insert(format!("{side}:{name}"), digest(name, &value.to_string())?);
    }
    for (side, pairs) in [
        ("r", store::env_pairs(client, &workload.id).await?),
        ("b", store::build_pairs(client, &workload.id).await?),
    ] {
        for (key, value) in pairs {
            out.insert(format!("{side}:env:{key}"), digest(&key, &value)?);
        }
    }
    for file in
        files::contents(client, &workload.id).await.map_err(|e| Error::Data(e.to_string()))?
    {
        let name = format!("file:{}:{}", file.service, file.path);
        out.insert(format!("r:{name}"), digest(&name, &file.content)?);
    }
    Ok(out)
}

/// An image that already ran (restart, rollback, recovery) keeps what it was built with: only the
/// runtime side is today's. A Compose release re-runs its pinned file, so it keeps everything.
fn reused(now: Snapshot, built: &Snapshot, compose: bool) -> Snapshot {
    if compose {
        return built.clone();
    }
    let mut out: Snapshot = now.into_iter().filter(|(name, _)| name.starts_with("r:")).collect();
    out.extend(
        built
            .iter()
            .filter(|(name, _)| name.starts_with("b:"))
            .map(|(k, v)| (k.clone(), v.clone())),
    );
    out
}

/// Stores on the release what it is being made with. `image` is set for a release of an image
/// that exists already.
pub async fn record(
    client: &Client,
    workload: &Workload,
    release: i64,
    image: Option<&str>,
) -> Result<(), Error> {
    let now = current(client, workload).await?;
    let built = match image {
        Some(image) => client
            .query_opt(
                "SELECT snapshot FROM engine.releases
                 WHERE workload_id = $1 AND image = $2 AND id < $3 AND snapshot IS NOT NULL
                 ORDER BY id DESC LIMIT 1",
                &[&workload.id, &image, &release],
            )
            .await?
            .map(|row| parse(row.get(0)))
            .transpose()?,
        None => None,
    };
    let snapshot = match &built {
        Some(built) => reused(now, built, workload.spec.compose.is_some()),
        None => now,
    };
    let json = serde_json::to_value(snapshot).map_err(|error| Error::Data(error.to_string()))?;
    client
        .execute("UPDATE engine.releases SET snapshot = $2 WHERE id = $1", &[&release, &json])
        .await?;
    Ok(())
}

fn parse(value: serde_json::Value) -> Result<Snapshot, Error> {
    serde_json::from_value(value).map_err(|error| Error::Data(format!("release snapshot: {error}")))
}

/// `None` for a release made before snapshots were stored.
pub async fn of_release(client: &Client, release: i64) -> Result<Option<Snapshot>, Error> {
    let row =
        client.query_opt("SELECT snapshot FROM engine.releases WHERE id = $1", &[&release]).await?;
    row.and_then(|row| row.get::<_, Option<serde_json::Value>>(0)).map(parse).transpose()
}

/// What changed, without the side prefix, each once: `port`, `env:KEY`, `file:svc:path`. A digest
/// made with and one made without the secret key cannot be compared and counts as unchanged.
pub fn changed(old: &Snapshot, new: &Snapshot) -> Vec<String> {
    let names: BTreeSet<&String> = old.keys().chain(new.keys()).collect();
    let comparable =
        |a: &str, b: &str| a.split_once(':').map(|x| x.0) == b.split_once(':').map(|x| x.0);
    let changed: BTreeSet<String> = names
        .into_iter()
        .filter(|name| match (old.get(*name), new.get(*name)) {
            (Some(a), Some(b)) => a != b && comparable(a, b),
            _ => true,
        })
        .map(|name| name[2..].to_owned())
        .collect();
    changed.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(pairs: &[(&str, &str)]) -> Snapshot {
        pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect()
    }

    #[test]
    fn added_removed_and_changed_names_are_listed_once() {
        let old =
            snap(&[("r:port", "s:1"), ("r:env:A", "s:1"), ("b:env:A", "s:1"), ("r:env:B", "s:1")]);
        let new =
            snap(&[("r:port", "s:1"), ("r:env:A", "s:2"), ("b:env:A", "s:2"), ("r:env:C", "s:1")]);
        assert_eq!(changed(&old, &new), ["env:A", "env:B", "env:C"]);
        let keyed = snap(&[("r:port", "k:9")]);
        assert_eq!(changed(&snap(&[("r:port", "s:1")]), &keyed), Vec::<String>::new());
    }

    #[test]
    fn a_reused_image_keeps_what_it_was_built_with() {
        let built = snap(&[("b:build_command", "s:old"), ("r:port", "s:1")]);
        let now = snap(&[("b:build_command", "s:new"), ("r:port", "s:2")]);
        let restarted = reused(now.clone(), &built, false);
        assert_eq!(changed(&restarted, &now), ["build_command"]);
        assert_eq!(reused(now, &built, true), built);
    }
}
