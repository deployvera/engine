// SPDX-License-Identifier: FSL-1.1-ALv2
//! Questions the API asks the controller (contract 32). The API has no access to Docker; what only
//! Docker knows (the parts of a Compose stack, what a volume holds) and what only Docker can do
//! (restart one part) goes through a row of `engine.node_requests` that lives for seconds. The
//! controller checks every row again; it never trusts that the API did.

use crate::model::{Spec, volume_name};
use crate::store::Error;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_postgres::{Client, Row};

pub const REQUESTS_CHANNEL: &str = "engine_requests";
/// A file of a volume that can be downloaded, at most.
pub const MAX_FILE_BYTES: u64 = 5 << 20;
/// Entries a directory listing returns.
pub const MAX_ENTRIES: usize = 500;
/// Of a part's log that is returned, its end.
pub const MAX_LOG_BYTES: usize = 1 << 20;
const MAX_PATH_BYTES: usize = 1024;
/// Rows waiting for the controller; more are refused.
const MAX_OPEN: i64 = 20;
/// Older rows were given up by the API.
const STALE_SECS: f64 = 60.0;

/// Refusals the admin UI has its own words for.
pub const NOT_FOUND: &str = "there is no such file or directory";
pub const LINK: &str = "links are not followed";
pub const NOT_A_FILE: &str = "only ordinary files can be downloaded";
pub const TOO_LARGE: &str = "the file is larger than 5 MiB";
pub const NO_CONTAINER: &str = "this part has no container yet: deploy the workload";

pub const STOPPED: &str = "the workload is stopped: start it first";
pub const DEPLOYING: &str = "a release is being deployed: try again when it has ended";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PartAction {
    Start,
    Stop,
    Restart,
}

impl PartAction {
    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "start" => Some(Self::Start),
            "stop" => Some(Self::Stop),
            "restart" => Some(Self::Restart),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Ask {
    /// The containers of a Compose workload: `[Part]`.
    Parts,
    Act {
        service: String,
        action: PartAction,
    },
    /// The last lines the workload (`service: None`) or one part of its Compose stack printed, as
    /// the content of the answer.
    Logs {
        service: Option<String>,
        lines: usize,
    },
    /// Bytes per volume: `{name: number | null}`.
    Sizes,
    /// One directory of a volume: [`Listing`]. An empty path is the volume itself.
    Files {
        volume: String,
        path: String,
    },
    /// One file of a volume, as the content of the answer.
    File {
        volume: String,
        path: String,
    },
    /// Signs in to the registry with the stored login.
    Registry {
        host: String,
    },
}

impl Ask {
    /// Answered one at a time ([`claim`]).
    pub fn reads_a_volume(&self) -> bool {
        matches!(self, Self::Sizes | Self::Files { .. } | Self::File { .. })
    }
}

/// One container of a Compose workload.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Part {
    pub service: String,
    pub image: String,
    pub release: i64,
    /// Docker's word: `running`, `exited`, `restarting`, ...
    pub state: String,
    /// `healthy`, `unhealthy`, `starting`; absent without a health check.
    pub health: Option<String>,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub exit_code: Option<i64>,
    /// How often Docker's restart policy started it again.
    pub restarts: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub name: String,
    /// `file`, `dir`, `link` or `other`.
    pub kind: String,
    pub bytes: u64,
    /// Unix time.
    pub modified: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Listing {
    pub entries: Vec<Entry>,
    /// The directory holds more than [`MAX_ENTRIES`].
    pub more: bool,
}

#[derive(Debug, Default)]
pub struct Answer {
    pub value: Value,
    pub content: Option<Vec<u8>>,
}

/// A volume of a workload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disk {
    pub name: String,
    /// Its name in Docker.
    pub docker: String,
    /// Where it is mounted; `service: path` for a Compose workload.
    pub places: Vec<String>,
}

/// The volumes of a workload. `file` is the accepted Compose file of its live release.
pub fn disks(workload: &str, spec: &Spec, file: Option<&Value>) -> Vec<Disk> {
    if spec.compose.is_none() {
        let own = spec.volumes.iter().map(|volume| Disk {
            name: volume.name.clone(),
            docker: volume_name(workload, &volume.name),
            places: vec![volume.path.clone()],
        });
        return own.collect();
    }
    // The name becomes a directory of the reading container.
    let plain = |name: &str| {
        !name.starts_with('.')
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
    };
    let Some(file) = file else { return Vec::new() };
    let keys = file["volumes"].as_object().into_iter().flat_map(|volumes| volumes.keys());
    keys.filter(|name| !name.is_empty() && plain(name))
        .map(|name| {
            let services = file["services"].as_object().into_iter().flatten();
            let places = services.flat_map(|(service, body)| {
                let mounts = body["volumes"].as_array().into_iter().flatten();
                mounts
                    .filter(|m| m["type"] == "volume" && m["source"] == name.as_str())
                    .filter_map(|m| m["target"].as_str())
                    .map(move |target| format!("{service}: {target}"))
            });
            Disk {
                name: name.clone(),
                docker: format!("dv-{workload}_{name}"),
                places: places.collect(),
            }
        })
        .collect()
}

/// A path inside a volume: relative, normalized, no control characters. Empty: the volume itself.
pub fn check_path(path: &str) -> Result<(), String> {
    let fine = path.is_empty()
        || path.split('/').all(|part| !matches!(part, "" | "." | ".."))
            && !path.chars().any(char::is_control);
    if fine && path.len() <= MAX_PATH_BYTES {
        Ok(())
    } else {
        Err("the path must be inside the volume, without `.`, `..` or empty parts".into())
    }
}

/// `None`: too many requests are waiting.
pub async fn send(
    client: &Client,
    workload: Option<&str>,
    ask: &Ask,
) -> Result<Option<i64>, Error> {
    let ask = serde_json::to_value(ask).map_err(|error| Error::Data(error.to_string()))?;
    let sql = format!(
        "WITH made AS (
             INSERT INTO engine.node_requests (workload_id, ask) SELECT $1::text, $2::jsonb
             WHERE (SELECT count(*) FROM engine.node_requests WHERE status <> 'done') < $3
             RETURNING id)
         SELECT id, pg_notify('{REQUESTS_CHANNEL}', '') FROM made"
    );
    let row = client.query_opt(&sql, &[&workload, &ask, &MAX_OPEN]).await?;
    Ok(row.map(|row| row.get(0)))
}

/// The answer, once: the row is gone afterwards. `None` while the controller has not finished.
pub async fn take(client: &Client, id: i64) -> Result<Option<Result<Answer, String>>, Error> {
    let row = client
        .query_opt(
            "DELETE FROM engine.node_requests WHERE id = $1 AND status = 'done'
             RETURNING answer, content, error",
            &[&id],
        )
        .await?;
    Ok(row.map(|row| match row.get::<_, Option<String>>(2) {
        Some(error) => Err(error),
        None => Ok(Answer {
            value: row.get::<_, Option<Value>>(0).unwrap_or_default(),
            content: row.get(1),
        }),
    }))
}

/// Withdraws a request. `true`: the controller never began with it.
pub async fn give_up(client: &Client, id: i64) -> Result<bool, Error> {
    let sql = "DELETE FROM engine.node_requests WHERE id = $1 RETURNING status = 'queued'";
    Ok(client.query_opt(sql, &[&id]).await?.is_some_and(|row| row.get(0)))
}

#[derive(Debug)]
pub struct Claimed {
    pub id: i64,
    pub workload: Option<String>,
    pub ask: Ask,
}

/// For the controller: removes what nobody waits for any more and claims up to `limit` requests.
/// Of those that read a volume at most one, and none unless `volumes`.
pub async fn claim(client: &Client, limit: i64, volumes: bool) -> Result<Vec<Claimed>, Error> {
    client
        .execute(
            "DELETE FROM engine.node_requests
             WHERE requested_at < now() - make_interval(secs => $1)",
            &[&STALE_SECS],
        )
        .await?;
    let rows = client
        .query(
            "UPDATE engine.node_requests SET status = 'running' WHERE id IN (
                 SELECT id FROM engine.node_requests WHERE status = 'queued'
                 AND (ask ->> 'kind' NOT IN ('sizes', 'files', 'file') OR $2 AND id = (
                     SELECT min(id) FROM engine.node_requests WHERE status = 'queued'
                     AND ask ->> 'kind' IN ('sizes', 'files', 'file')))
                 ORDER BY id LIMIT $1
                 FOR UPDATE SKIP LOCKED)
             RETURNING id, workload_id, ask",
            &[&limit, &volumes],
        )
        .await?;
    // A question of a newer API stays unanswered; the API gives up on it.
    let claimed = |row: &Row| {
        let ask = serde_json::from_value(row.get(2)).ok()?;
        Some(Claimed { id: row.get(0), workload: row.get(1), ask })
    };
    Ok(rows.iter().filter_map(claimed).collect())
}

/// Nothing happens when the API gave up meanwhile.
pub async fn answer(client: &Client, id: i64, done: Result<Answer, String>) -> Result<(), Error> {
    let (value, content, error) = match done {
        Ok(answer) => (Some(answer.value), answer.content, None),
        Err(error) => (None, None, Some(error)),
    };
    client
        .execute(
            "UPDATE engine.node_requests SET status = 'done', answer = $2, content = $3, error = $4
             WHERE id = $1",
            &[&id, &value, &content, &error],
        )
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_path_cannot_leave_the_volume() {
        for good in ["", "a", "a/b.txt", ".env", "a b/ç", "..a/x"] {
            assert!(check_path(good).is_ok(), "{good:?}");
        }
        for bad in ["/", "/etc", "..", "a/../b", "a//b", "a/", "./a", "a\nb", "a\0b"] {
            assert!(check_path(bad).is_err(), "{bad:?}");
        }
        assert!(check_path(&"x".repeat(MAX_PATH_BYTES + 1)).is_err());
    }

    #[test]
    fn a_compose_file_says_which_volumes_there_are_and_where() {
        let spec: Spec = serde_json::from_value(json!({"compose": {"text": "x"}})).unwrap();
        let file = json!({
            "volumes": {"pg_data": {"name": "dv-app_pg_data"}, "..": {}, "a/b": {}},
            "services": {
                "db": {"volumes": [
                    {"type": "volume", "source": "pg_data", "target": "/data"},
                    {"type": "tmpfs", "target": "/tmp"}]},
                "web": {}}
        });
        let found = disks("app", &spec, Some(&file));
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].docker, "dv-app_pg_data");
        assert_eq!(found[0].places, ["db: /data"]);
        assert!(disks("app", &spec, None).is_empty());
    }
}
