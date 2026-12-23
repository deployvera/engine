// SPDX-License-Identifier: FSL-1.1-ALv2
//! Previews of pull requests: a temporary copy of a workload per open pull request. This is their
//! state and what may change it; `engine-api` decides what a preview looks like.

use crate::model::{EnvScope, EnvVar};
use crate::secret;
use crate::store::Error;
use serde::Serialize;
use tokio_postgres::Client;

/// Open previews of one workload, and of the whole engine.
pub const MAX_PER_WORKLOAD: i64 = 3;
pub const MAX_OPEN: i64 = 10;
/// Days without a push after which a preview goes (its close event may have been lost).
pub const MAX_IDLE_DAYS: i32 = 7;
/// Days a closed pull request is remembered, for events that arrive late.
const REMEMBERED_DAYS: i32 = 90;
pub const MAX_VARIABLES: i64 = 50;

/// What the preview variables of `workload` are sealed for, so that one copied into the workload's
/// own variables does not open.
pub(crate) fn sealed_as(workload: &str) -> String {
    format!("preview:{workload}")
}

/// What a pull request event asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Opened, or new commits.
    Pushed,
    Reopened,
    Closed,
}

/// An event about a pull request, already checked.
#[derive(Debug)]
pub struct Event<'a> {
    pub number: i64,
    pub title: &'a str,
    pub commit: &'a str,
    /// When the pull request changed, by the forge's clock (seconds since the epoch).
    pub at: i64,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Build,
    Close,
    /// Older than what is known, or about a pull request that is over.
    Stale,
}

/// Events arrive twice and out of order. `known` is the state and the time of the newest event of
/// this pull request. Only reopening brings back what was closed or removed by hand; a new push is
/// enough after a refusal, the expiry or the switch.
pub fn judge(known: Option<(&str, i64)>, action: Action, at: i64) -> Verdict {
    let (over, last) = match known {
        Some((state, last)) => (matches!(state, "closed" | "removed"), last),
        None => (false, i64::MIN),
    };
    match action {
        _ if at < last => Verdict::Stale,
        Action::Closed => Verdict::Close,
        Action::Reopened if !over || at > last => Verdict::Build,
        Action::Pushed if !over => Verdict::Build,
        _ => Verdict::Stale,
    }
}

/// What is known about one pull request.
#[derive(Debug)]
pub struct Known {
    pub state: String,
    pub event_at: i64,
    pub preview_id: Option<String>,
}

/// Locks the row, so that the expiry or a removal by hand waits or is seen.
pub async fn find(client: &Client, workload: &str, number: i64) -> Result<Option<Known>, Error> {
    let sql = "SELECT state, event_at, preview_id FROM engine.previews
               WHERE workload_id = $1 AND number = $2 FOR UPDATE";
    let row = client.query_opt(sql, &[&workload, &number]).await?;
    Ok(row.map(|row| Known { state: row.get(0), event_at: row.get(1), preview_id: row.get(2) }))
}

/// Open previews of the workload, and of all workloads.
pub async fn count_open(client: &Client, workload: &str) -> Result<(i64, i64), Error> {
    let sql = "SELECT count(*) FILTER (WHERE workload_id = $1), count(*) FROM engine.previews
               WHERE state = 'open'";
    let row = client.query_one(sql, &[&workload]).await?;
    Ok((row.get(0), row.get(1)))
}

/// Writes the event down with the new state and returns the row's id.
pub async fn save(
    client: &Client,
    workload: &str,
    event: &Event<'_>,
    state: &str,
    reason: Option<&str>,
) -> Result<i64, Error> {
    let row = client
        .query_one(
            "INSERT INTO engine.previews
                 (workload_id, number, title, state, reason, commit_id, event_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7)
             ON CONFLICT (workload_id, number) DO UPDATE
                 SET title = EXCLUDED.title, state = EXCLUDED.state, reason = EXCLUDED.reason,
                     commit_id = EXCLUDED.commit_id, event_at = EXCLUDED.event_at,
                     pushed_at = now()
             RETURNING id",
            &[&workload, &event.number, &event.title, &state, &reason, &event.commit, &event.at],
        )
        .await?;
    Ok(row.get(0))
}

/// Notes which workload belongs to the row.
pub async fn attach(client: &Client, row: i64, preview: &str) -> Result<(), Error> {
    let sql = "UPDATE engine.previews SET preview_id = $2 WHERE id = $1";
    client.execute(sql, &[&row, &preview]).await?;
    Ok(())
}

/// Ends previews of `workload` (the one of `number`, or all) and deletes their workloads, in one
/// statement. Returns how many there were. The caller holds the row of `engine.push_deploy`: the
/// statement would not see the workload of an event that commits while it waits.
async fn end(
    client: &Client,
    workload: &str,
    number: Option<i64>,
    state: &str,
) -> Result<i64, Error> {
    let row = client
        .query_one(
            "WITH gone AS (
                 UPDATE engine.previews SET state = $3, reason = NULL
                 WHERE workload_id = $1 AND state IN ('open', 'refused')
                   AND ($2::bigint IS NULL OR number = $2) RETURNING preview_id),
             deleted AS (
                 DELETE FROM engine.workloads WHERE id IN (SELECT preview_id FROM gone))
             SELECT count(*) FROM gone",
            &[&workload, &number, &state],
        )
        .await?;
    Ok(row.get(0))
}

/// Ends one preview by hand. `false`: there is none.
pub async fn remove(client: &mut Client, workload: &str, number: i64) -> Result<bool, Error> {
    let transaction = client.transaction().await?;
    let sql = "SELECT 1 FROM engine.push_deploy WHERE workload_id = $1 FOR UPDATE";
    transaction.execute(sql, &[&workload]).await?;
    let ended = end(transaction.client(), workload, Some(number), "removed").await?;
    transaction.commit().await?;
    Ok(ended > 0)
}

/// Ends previews nobody has pushed to for [`MAX_IDLE_DAYS`] and forgets pull requests that ended
/// long ago. Returns how many previews ended.
pub async fn housekeeping(client: &Client) -> Result<i64, Error> {
    let row = client
        .query_one(
            "WITH gone AS (
                 UPDATE engine.previews SET state = 'expired', reason = NULL
                 WHERE state IN ('open', 'refused')
                   AND pushed_at < now() - make_interval(days => $1) RETURNING preview_id),
             deleted AS (
                 DELETE FROM engine.workloads WHERE id IN (SELECT preview_id FROM gone))
             SELECT count(*) FROM gone",
            &[&MAX_IDLE_DAYS],
        )
        .await?;
    client
        .execute(
            "DELETE FROM engine.previews WHERE state NOT IN ('open', 'refused')
             AND pushed_at < now() - make_interval(days => $1)",
            &[&REMEMBERED_DAYS],
        )
        .await?;
    Ok(row.get(0))
}

/// The switch of a workload whose deploy on push is on. `None`: it is not.
pub async fn enabled(client: &Client, workload: &str) -> Result<Option<bool>, Error> {
    let sql = "SELECT previews FROM engine.push_deploy WHERE workload_id = $1 AND enabled";
    Ok(client.query_opt(sql, &[&workload]).await?.map(|row| row.get(0)))
}

/// Turns previews on or off; off removes the ones that exist. `false`: deploy on push was never set
/// up, there is nothing to switch.
pub async fn set_enabled(client: &mut Client, workload: &str, on: bool) -> Result<bool, Error> {
    let transaction = client.transaction().await?;
    // First: an event in progress holds this row and is over when the previews are ended.
    let sql = "UPDATE engine.push_deploy SET previews = $2 WHERE workload_id = $1";
    let found = transaction.execute(sql, &[&workload, &on]).await? > 0;
    if !on {
        end(transaction.client(), workload, None, "off").await?;
    }
    transaction.commit().await?;
    Ok(found)
}

/// One preview as the operator sees it.
#[derive(Debug, Clone, Serialize)]
pub struct Preview {
    pub number: i64,
    pub title: String,
    /// `open` or `refused`.
    pub state: String,
    pub reason: Option<String>,
    pub commit: Option<String>,
    pub pushed_at: String,
    /// The id of its workload.
    pub workload: Option<String>,
    pub host: Option<String>,
    /// Status of its newest release.
    pub release: Option<String>,
}

/// The open and the refused previews of a workload, by number.
pub async fn list(client: &Client, workload: &str) -> Result<Vec<Preview>, Error> {
    let rows = client
        .query(
            "SELECT p.number, p.title, p.state, p.reason, p.commit_id,
                    to_char(p.pushed_at AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"'),
                    w.id, w.hosts[1],
                    (SELECT status FROM engine.releases r WHERE r.workload_id = w.id
                     ORDER BY r.id DESC LIMIT 1)
             FROM engine.previews p LEFT JOIN engine.workloads w ON w.id = p.preview_id
             WHERE p.workload_id = $1 AND p.state IN ('open', 'refused') ORDER BY p.number",
            &[&workload],
        )
        .await?;
    let one = |row: &tokio_postgres::Row| Preview {
        number: row.get(0),
        title: row.get(1),
        state: row.get(2),
        reason: row.get(3),
        commit: row.get(4),
        pushed_at: row.get(5),
        workload: row.get(6),
        host: row.get(7),
        release: row.get(8),
    };
    Ok(rows.iter().map(one).collect())
}

/// The workload a preview belongs to, with the pull request's number.
pub async fn parent(client: &Client, preview: &str) -> Result<Option<(String, i64)>, Error> {
    let sql = "SELECT workload_id, number FROM engine.previews WHERE preview_id = $1";
    Ok(client.query_opt(sql, &[&preview]).await?.map(|row| (row.get(0), row.get(1))))
}

/// How many open previews each workload has.
pub async fn counts(client: &Client) -> Result<Vec<(String, i64)>, Error> {
    let sql = "SELECT workload_id, count(*) FROM engine.previews WHERE state = 'open' GROUP BY 1";
    Ok(client.query(sql, &[]).await?.iter().map(|row| (row.get(0), row.get(1))).collect())
}

/// Names and scopes of the preview variables; the values never come back.
pub async fn variables(client: &Client, workload: &str) -> Result<Vec<(String, String)>, Error> {
    let sql = "SELECT key, scope FROM engine.preview_env WHERE workload_id = $1 ORDER BY key";
    let rows = client.query(sql, &[&workload]).await?;
    Ok(rows.iter().map(|row| (row.get(0), row.get(1))).collect())
}

/// Adds or changes one preview variable. `false`: there are [`MAX_VARIABLES`] others. An error
/// without a secret key; the API asks [`secret::has_key`] first.
pub async fn put_variable(client: &Client, workload: &str, var: &EnvVar) -> Result<bool, Error> {
    if !secret::has_key() {
        return Err(Error::Data("a preview variable needs ENGINE_SECRET_KEY_FILE".into()));
    }
    let value = secret::seal(&sealed_as(workload), &var.key, &var.value).map_err(Error::Data)?;
    let made = client
        .execute(
            "INSERT INTO engine.preview_env (workload_id, key, value, scope)
             SELECT $1::text, $2::text, $3::text, $4::text
             WHERE (SELECT count(*) FROM engine.preview_env
                    WHERE workload_id = $1 AND key <> $2) < $5
             ON CONFLICT (workload_id, key)
                 DO UPDATE SET value = EXCLUDED.value, scope = EXCLUDED.scope",
            &[&workload, &var.key, &value, &var.scope.as_str(), &MAX_VARIABLES],
        )
        .await?;
    Ok(made > 0)
}

pub async fn remove_variable(client: &Client, workload: &str, key: &str) -> Result<bool, Error> {
    let sql = "DELETE FROM engine.preview_env WHERE workload_id = $1 AND key = $2";
    Ok(client.execute(sql, &[&workload, &key]).await? > 0)
}

/// Gives the preview the preview variables of its parent, and nothing else. For a transaction.
pub async fn copy_variables(client: &Client, workload: &str, preview: &str) -> Result<(), Error> {
    client.execute("DELETE FROM engine.workload_env WHERE workload_id = $1", &[&preview]).await?;
    let sql = "SELECT key, value, scope FROM engine.preview_env WHERE workload_id = $1";
    for row in client.query(sql, &[&workload]).await? {
        let (key, scope): (String, String) = (row.get(0), row.get(2));
        EnvScope::parse(&scope)
            .ok_or_else(|| Error::Data(format!("unknown environment scope {scope:?}")))?;
        let value = secret::open(&sealed_as(workload), &key, row.get(1)).map_err(Error::Data)?;
        let value = secret::seal(preview, &key, &value).map_err(Error::Data)?;
        client
            .execute(
                "INSERT INTO engine.workload_env (workload_id, key, value, scope)
                 VALUES ($1, $2, $3, $4)",
                &[&preview, &key, &value, &scope],
            )
            .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_and_repeated_events_never_bring_a_closed_pull_request_back() {
        use Action::{Closed, Pushed, Reopened};
        for (known, action, at, wanted) in [
            (None, Pushed, 5, Verdict::Build),
            (None, Closed, 5, Verdict::Close),
            (Some(("open", 5)), Pushed, 5, Verdict::Build),
            (Some(("open", 5)), Pushed, 4, Verdict::Stale),
            (Some(("open", 5)), Closed, 4, Verdict::Stale),
            (Some(("open", 5)), Closed, 5, Verdict::Close),
            (Some(("closed", 5)), Pushed, 4, Verdict::Stale),
            (Some(("closed", 5)), Pushed, 9, Verdict::Stale),
            (Some(("closed", 5)), Reopened, 5, Verdict::Stale),
            (Some(("closed", 5)), Reopened, 6, Verdict::Build),
            (Some(("removed", 5)), Pushed, 9, Verdict::Stale),
            (Some(("removed", 5)), Reopened, 9, Verdict::Build),
            (Some(("expired", 5)), Pushed, 9, Verdict::Build),
            (Some(("off", 5)), Pushed, 9, Verdict::Build),
            (Some(("refused", 5)), Pushed, 9, Verdict::Build),
        ] {
            assert_eq!(judge(known, action, at), wanted, "{known:?} {action:?} {at}");
        }
    }
}
