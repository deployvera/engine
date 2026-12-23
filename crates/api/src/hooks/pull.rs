// SPDX-License-Identifier: FSL-1.1-ALv2
//! What a forge says about a pull request, a merge request in GitLab's words. Pure. Payloads:
//! - GitHub: <https://docs.github.com/en/webhooks/webhook-events-and-payloads#pull_request>
//! - Gitea and Forgejo, which send GitHub's event name with `synchronized` for a push:
//!   <https://github.com/go-gitea/gitea/blob/main/modules/structs/hook.go>
//! - GitLab: <https://docs.gitlab.com/user/project/integrations/webhook_events/#merge-request-events>

use crate::admin::verify::parse_utc;
use contract::previews::Action;
use serde::Deserialize;

const MAX_TITLE: usize = 200;

#[derive(Debug, PartialEq, Eq)]
pub struct Pull {
    pub action: Action,
    pub number: i64,
    pub title: String,
    /// 40 lowercase hex digits.
    pub commit: String,
    /// The code is on a branch of the workload's own repository, so its author can write there. Not
    /// a fork, and not Gitea's AGit flow (`git push origin HEAD:refs/for/main`), which needs read
    /// access only and still names the base repository as the head's.
    pub same_repository: bool,
    /// Seconds since the epoch.
    pub at: i64,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Repository {
    id: Option<i64>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Side {
    /// A branch; `refs/pull/<n>/head` in Gitea and Forgejo when there is none.
    #[serde(rename = "ref")]
    name: Option<String>,
    sha: Option<String>,
    /// Null when the fork is gone.
    repo: Option<Repository>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct PullRequest {
    title: Option<String>,
    updated_at: Option<String>,
    head: Side,
    base: Side,
    /// Forgejo: 0 for a branch, 1 for AGit.
    flow: Option<serde_json::Value>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct LastCommit {
    id: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct MergeRequest {
    action: Option<String>,
    iid: Option<i64>,
    title: Option<String>,
    updated_at: Option<String>,
    /// Only of an `update` that brought new commits.
    oldrev: Option<String>,
    source_branch: Option<String>,
    source_project_id: Option<i64>,
    target_project_id: Option<i64>,
    last_commit: LastCommit,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Payload {
    action: Option<String>,
    number: Option<i64>,
    pull_request: PullRequest,
    object_attributes: MergeRequest,
}

/// `None`: not an event about a pull request. `Err`: one that changes no preview, or that cannot be
/// read.
pub fn read(event: &str, body: &[u8]) -> Option<Result<Pull, &'static str>> {
    let gitlab = match event {
        "pull_request" => false,
        "Merge Request Hook" => true,
        _ => return None,
    };
    let Ok(payload) = serde_json::from_slice::<Payload>(body) else {
        return Some(Err("not_json"));
    };
    let pull = if gitlab { merge_request(payload) } else { pull_request(payload) };
    Some(pull.ok_or("other_event"))
}

fn pull_request(payload: Payload) -> Option<Pull> {
    let action = match payload.action.as_deref()? {
        "opened" | "synchronize" | "synchronized" => Action::Pushed,
        "reopened" => Action::Reopened,
        "closed" => Action::Closed,
        _ => return None,
    };
    let PullRequest { title, updated_at, head, base, flow } = payload.pull_request;
    let id = |side: &Side| side.repo.as_ref().and_then(|repo| repo.id);
    let own = same(id(&head), id(&base))
        && (action == Action::Closed || (on_branch(head.name.as_deref()) && no_flow(flow)));
    finish(action, payload.number, title, updated_at, head.sha, own)
}

fn merge_request(payload: Payload) -> Option<Pull> {
    let request = payload.object_attributes;
    let action = match request.action.as_deref()? {
        "open" => Action::Pushed,
        "update" if request.oldrev.is_some() => Action::Pushed,
        "reopen" => Action::Reopened,
        "close" | "merge" => Action::Closed,
        _ => return None,
    };
    let own = same(request.source_project_id, request.target_project_id)
        && (action == Action::Closed || on_branch(request.source_branch.as_deref()));
    finish(action, request.iid, request.title, request.updated_at, request.last_commit.id, own)
}

fn same(head: Option<i64>, base: Option<i64>) -> bool {
    head.is_some_and(|id| id > 0) && head == base
}

/// A closed one may have lost its branch, so this is not asked then.
fn on_branch(name: Option<&str>) -> bool {
    name.is_some_and(|name| !name.is_empty() && !name.starts_with("refs/pull/"))
}

fn no_flow(flow: Option<serde_json::Value>) -> bool {
    flow.is_none_or(|flow| flow.as_i64() == Some(0))
}

fn finish(
    action: Action,
    number: Option<i64>,
    title: Option<String>,
    updated_at: Option<String>,
    commit: Option<String>,
    same_repository: bool,
) -> Option<Pull> {
    let commit = commit.filter(|id| {
        id.len() == 40 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })?;
    let title = title.unwrap_or_default();
    Some(Pull {
        action,
        number: number.filter(|number| *number > 0)?,
        title: title
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .take(MAX_TITLE)
            .collect(),
        commit,
        same_repository,
        at: seconds(&updated_at?)?,
    })
}

/// `2026-01-02T03:04:05Z`, with a fraction, with `+01:00` (Gitea) or as `2026-01-02 03:04:05 UTC`
/// (GitLab).
fn seconds(text: &str) -> Option<i64> {
    let local = parse_utc(text)?;
    let zone = text.get(19..)?.trim_start_matches(|c: char| c == '.' || c.is_ascii_digit()).trim();
    let sign = match zone.as_bytes().first() {
        None | Some(b'Z' | b'U') => return Some(local),
        Some(b'+') => 1,
        Some(b'-') => -1,
        _ => return None,
    };
    let digits = zone[1..].replace(':', "");
    let number = |range: std::ops::Range<usize>| digits.get(range)?.parse::<i64>().ok();
    Some(local - sign * (number(0..2)? * 3600 + number(2..4)? * 60))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn sha() -> String {
        "ab12".repeat(10)
    }

    fn github(action: &str, head: Value) -> Value {
        json!({"action": action, "number": 7, "pull_request": {
            "title": "Yeni\nsayfa", "updated_at": "2019-05-15T15:20:33Z",
            "head": {"sha": sha(), "ref": "x; rm -rf /", "repo": head},
            "base": {"sha": "0", "repo": {"id": 5}}}})
    }

    fn parsed(event: &str, body: &Value) -> Result<Pull, &'static str> {
        read(event, body.to_string().as_bytes()).unwrap()
    }

    #[test]
    fn the_forges_words_for_a_pull_request() {
        for (word, action) in [
            ("opened", Action::Pushed),
            ("synchronize", Action::Pushed),
            ("synchronized", Action::Pushed),
            ("reopened", Action::Reopened),
            ("closed", Action::Closed),
        ] {
            let pull = parsed("pull_request", &github(word, json!({"id": 5}))).unwrap();
            assert_eq!((pull.action, pull.number, pull.at), (action, 7, 1_557_933_633));
            assert_eq!((pull.title.as_str(), pull.commit), ("Yeni sayfa", sha()));
            assert!(pull.same_repository);
        }
        assert_eq!(parsed("pull_request", &github("labeled", json!(null))), Err("other_event"));
        assert!(read("push", b"{}").is_none());
        assert_eq!(read("pull_request", b"x=1"), Some(Err("not_json")));

        let gitlab = |action: &str, oldrev: Value, source: i64| {
            json!({"object_attributes": {"action": action, "iid": 3, "title": "t", "oldrev": oldrev,
                "source_branch": "yeni",
                "source_project_id": source, "target_project_id": 14, "last_commit": {"id": sha()},
                "updated_at": "2015-05-17 18:21:36 UTC"}})
        };
        let read = |body: Value| parsed("Merge Request Hook", &body);
        assert_eq!(read(gitlab("open", json!(null), 14)).unwrap().action, Action::Pushed);
        assert_eq!(read(gitlab("update", json!(sha()), 14)).unwrap().action, Action::Pushed);
        assert_eq!(read(gitlab("update", json!(null), 14)), Err("other_event"));
        assert_eq!(read(gitlab("merge", json!(null), 14)).unwrap().action, Action::Closed);
        assert_eq!(read(gitlab("approved", json!(null), 14)), Err("other_event"));
        assert!(!read(gitlab("open", json!(null), 15)).unwrap().same_repository);
    }

    #[test]
    fn a_fork_or_an_unknown_origin_is_not_the_same_repository() {
        for head in [json!({"id": 6}), json!(null), json!({})] {
            assert!(!parsed("pull_request", &github("opened", head)).unwrap().same_repository);
        }
    }

    /// `services/convert/pull.go` of Gitea and Forgejo: an AGit pull request has the base
    /// repository as its head's and `refs/pull/<n>/head` as its ref.
    #[test]
    fn code_that_is_on_no_branch_of_the_repository_counts_as_a_fork() {
        let nowhere = [json!("refs/pull/7/head"), json!(""), json!(null)];
        for action in ["opened", "synchronize", "synchronized", "reopened", "closed"] {
            for name in &nowhere {
                let mut body = github(action, json!({"id": 5}));
                body["pull_request"]["head"]["ref"] = name.clone();
                let pull = parsed("pull_request", &body).unwrap();
                assert_eq!(pull.same_repository, action == "closed", "{action} {name}");
            }
            for (flow, own) in [(json!(0), true), (json!(1), false), (json!("agit"), false)] {
                let mut body = github(action, json!({"id": 5}));
                body["pull_request"]["flow"] = flow.clone();
                let pull = parsed("pull_request", &body).unwrap();
                assert_eq!(pull.same_repository, own || action == "closed", "{action} {flow}");
            }
        }
        for (action, own) in [("open", false), ("reopen", false), ("merge", true)] {
            for name in &nowhere {
                let body = json!({"object_attributes": {"action": action, "iid": 3,
                    "source_branch": name, "source_project_id": 14, "target_project_id": 14,
                    "last_commit": {"id": sha()}, "updated_at": "2015-05-17 18:21:36 UTC"}});
                let pull = parsed("Merge Request Hook", &body).unwrap();
                assert_eq!(pull.same_repository, own, "{action} {name}");
            }
        }
    }

    #[test]
    fn only_a_whole_commit_id_is_taken() {
        let long = "a".repeat(41);
        for bad in ["", "main", "abc123", "--upload-pack=x", &"A".repeat(40), &long] {
            let mut body = github("opened", json!({"id": 5}));
            body["pull_request"]["head"]["sha"] = json!(bad);
            assert_eq!(parsed("pull_request", &body), Err("other_event"), "{bad}");
        }
    }

    #[test]
    fn times_of_all_forges_are_compared_in_utc() {
        let utc = seconds("2026-01-02T03:04:05Z").unwrap();
        for same in [
            "2026-01-02T03:04:05.000Z",
            "2026-01-02 03:04:05 UTC",
            "2026-01-02T04:04:05+01:00",
            "2026-01-01 22:04:05 -0500",
        ] {
            assert_eq!(seconds(same), Some(utc), "{same}");
        }
        for bad in ["", "yesterday", "2026-01-02T03:04:05+x", "2026-01-02T03:04:05é"] {
            assert_eq!(seconds(bad), None, "{bad}");
        }
    }
}
