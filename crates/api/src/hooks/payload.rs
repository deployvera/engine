// SPDX-License-Identifier: FSL-1.1-ALv2
//! What a push says, and whether it is one to deploy. Pure; reads the JSON of GitHub, Gitea,
//! Forgejo and GitLab, which share the fields used here.

use serde::Deserialize;

/// GitHub lists at most this many commits and says nothing about the rest.
const MAX_COMMITS: usize = 2048;
/// More changed files than this are not compared with the watch paths: the push is deployed.
const MAX_FILES: usize = 2000;
const MAX_WATCH_PATHS: usize = 20;
const MAX_WATCH_PATH: usize = 100;
const SKIP_MARKERS: [&str; 2] = ["[skip ci]", "[ci skip]"];

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Payload {
    #[serde(rename = "ref")]
    git_ref: Option<String>,
    before: Option<String>,
    after: Option<String>,
    created: Option<bool>,
    deleted: Option<bool>,
    forced: Option<bool>,
    commits: Option<Vec<Commit>>,
    head_commit: Option<Commit>,
    /// Gitea and GitLab: how many commits the push really has.
    total_commits: Option<u64>,
    total_commits_count: Option<u64>,
    repository: Option<Repository>,
    project: Option<Repository>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Commit {
    id: Option<String>,
    message: Option<String>,
    added: Option<Vec<String>>,
    removed: Option<Vec<String>>,
    modified: Option<Vec<String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct Repository {
    default_branch: Option<String>,
}

/// A delivery as far as deploying cares.
#[derive(Debug, Default)]
pub struct Read {
    pub branch: Option<String>,
    pub commit: Option<String>,
    /// Not a push of a branch: why nothing can be deployed.
    unusable: Option<&'static str>,
    default_branch: Option<String>,
    message: String,
    /// The changed files; `None` when the payload does not name all of them.
    files: Option<Vec<String>>,
}

/// A zero commit id: the branch did not exist before, or does not any more.
fn is_zero(id: &Option<String>) -> bool {
    id.as_deref().is_some_and(|id| !id.is_empty() && id.bytes().all(|byte| byte == b'0'))
}

pub fn read(event: &str, body: &[u8]) -> Read {
    let unusable = |why| Read { unusable: Some(why), ..Read::default() };
    match event {
        "push" | "Push Hook" => {}
        "ping" => return unusable("ping"),
        "Tag Push Hook" => return unusable("tag"),
        _ => return unusable("other_event"),
    }
    let Ok(payload) = serde_json::from_slice::<Payload>(body) else {
        return unusable("not_json");
    };
    let git_ref = payload.git_ref.as_deref().unwrap_or("");
    let Some(branch) = git_ref.strip_prefix("refs/heads/") else {
        return unusable(if git_ref.starts_with("refs/tags/") { "tag" } else { "other_event" });
    };
    let shown = |text: &str, most: usize| text.chars().take(most).collect::<String>();
    let gone = payload.deleted == Some(true) || is_zero(&payload.after);
    let commits = payload.commits.as_deref().unwrap_or(&[]);
    let head = payload.head_commit.as_ref().or_else(|| {
        let tip = commits.iter().find(|commit| commit.id.is_some() && commit.id == payload.after);
        tip.or(commits.last())
    });
    Read {
        branch: Some(shown(branch, 200)),
        commit: payload.after.as_deref().filter(|_| !gone).map(|id| shown(id, 64)),
        unusable: gone.then_some("deleted"),
        default_branch: payload
            .repository
            .as_ref()
            .or(payload.project.as_ref())
            .and_then(|repository| repository.default_branch.clone())
            .or_else(|| payload.project.as_ref().and_then(|p| p.default_branch.clone())),
        message: head.and_then(|commit| commit.message.clone()).unwrap_or_default(),
        files: changed_files(&payload, commits),
    }
}

/// Every file the push touched, or `None` when the list may be incomplete: a new or force-pushed
/// branch, more commits than listed, or commits without any file.
fn changed_files(payload: &Payload, commits: &[Commit]) -> Option<Vec<String>> {
    let total = payload.total_commits.or(payload.total_commits_count);
    let complete = match total {
        Some(total) => total == commits.len() as u64,
        None => commits.len() < MAX_COMMITS,
    };
    if payload.created == Some(true)
        || payload.forced == Some(true)
        || is_zero(&payload.before)
        || !complete
    {
        return None;
    }
    let mut files = Vec::new();
    for commit in commits {
        for list in [&commit.added, &commit.removed, &commit.modified].into_iter().flatten() {
            if files.len() + list.len() > MAX_FILES {
                return None;
            }
            files.extend(list.iter().cloned());
        }
    }
    (!files.is_empty()).then_some(files)
}

/// Why this delivery deploys nothing; `None` when it does. `wanted` is the configured branch
/// (`None`: the repository's default one).
pub fn ignored(read: &Read, wanted: Option<&str>, watch: &[String]) -> Option<&'static str> {
    if read.unusable.is_some() {
        return read.unusable;
    }
    let wanted = wanted.or(read.default_branch.as_deref());
    if read.branch.as_deref() != wanted {
        return Some("other_branch");
    }
    if SKIP_MARKERS.iter().any(|marker| read.message.contains(marker)) {
        return Some("skip_marker");
    }
    let files = read.files.as_ref().filter(|_| !watch.is_empty())?;
    let watched = watch.iter().any(|pattern| {
        let pattern = Glob::new(pattern);
        files.iter().any(|file| pattern.matches(file))
    });
    (!watched).then_some("watch_paths")
}

/// At most 20 patterns of 100 characters, relative to the repository root.
pub fn check_watch_paths(paths: &[String]) -> Result<(), &'static str> {
    if paths.len() > MAX_WATCH_PATHS {
        return Err("at most 20 watch paths");
    }
    for path in paths {
        let odd = |c: char| c.is_control() || c == '\\';
        if path.trim().is_empty() || path.len() > MAX_WATCH_PATH || path.contains(odd) {
            return Err("a watch path has 1 to 100 characters, without a backslash");
        }
        if path.starts_with('/') || path.split('/').any(|part| part == "..") {
            return Err("a watch path is relative to the repository, without / in front or ..");
        }
    }
    Ok(())
}

enum Part {
    Char(char),
    /// `?`: one character of a name.
    One,
    /// `*`: any part of a name.
    Name,
    /// `**/`: any number of directories, also none.
    Directories,
    /// `**`: everything.
    Rest,
}

/// `*` and `?` stay inside a name, `**` crosses `/`. A pattern that names a directory covers what
/// is in it. Every position is visited once per part, so no pattern can make it slow.
struct Glob(Vec<Part>);

impl Glob {
    fn new(pattern: &str) -> Self {
        let mut parts = Vec::new();
        let mut rest = pattern.trim_end_matches('/');
        while let Some(first) = rest.chars().next() {
            let (part, length) = match first {
                '*' if rest.starts_with("**/") => (Part::Directories, 3),
                '*' if rest.starts_with("**") => (Part::Rest, 2),
                '*' => (Part::Name, 1),
                '?' => (Part::One, 1),
                other => (Part::Char(other), other.len_utf8()),
            };
            parts.push(part);
            rest = &rest[length..];
        }
        Self(parts)
    }

    fn matches(&self, file: &str) -> bool {
        let text: Vec<char> = file.chars().collect();
        // reached[i]: the parts so far can take exactly the first i characters.
        let mut reached = vec![false; text.len() + 1];
        reached[0] = true;
        for part in &self.0 {
            let mut next = vec![false; text.len() + 1];
            let mut open = false;
            for i in 0..=text.len() {
                let before = i.checked_sub(1).map(|last| text[last]);
                next[i] = match part {
                    Part::Char(c) => i > 0 && reached[i - 1] && before == Some(*c),
                    Part::One => i > 0 && reached[i - 1] && before != Some('/'),
                    Part::Name => {
                        open = reached[i] || (open && before != Some('/'));
                        open
                    }
                    Part::Rest => {
                        open |= reached[i];
                        open
                    }
                    Part::Directories => {
                        let took = reached[i] || (open && before == Some('/'));
                        open |= reached[i];
                        took
                    }
                };
            }
            if !next.contains(&true) {
                return false;
            }
            reached = next;
        }
        // The whole path, or a directory above the file.
        (0..=text.len()).any(|i| reached[i] && (i == text.len() || (i > 0 && text[i] == '/')))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const TIP: &str = "1111111111111111111111111111111111111111";
    const ZERO: &str = "0000000000000000000000000000000000000000";

    fn push(change: impl Fn(&mut Value)) -> Read {
        let mut body = json!({
            "ref": "refs/heads/main", "before": "22", "after": TIP,
            "repository": {"default_branch": "main"},
            "commits": [{"id": TIP, "message": "fix", "added": [], "removed": [],
                         "modified": ["apps/web/page.ts"]}],
        });
        change(&mut body);
        read("push", body.to_string().as_bytes())
    }

    fn verdict(read: &Read) -> Option<&'static str> {
        ignored(read, None, &[])
    }

    #[test]
    fn a_push_to_the_configured_branch_is_deployed() {
        let plain = push(|_| {});
        assert_eq!((plain.branch.as_deref(), plain.commit.as_deref()), (Some("main"), Some(TIP)));
        assert_eq!(verdict(&plain), None, "the default branch when none is configured");
        assert_eq!(ignored(&plain, Some("main"), &[]), None);
        assert_eq!(ignored(&plain, Some("dev"), &[]), Some("other_branch"));
        assert_eq!(verdict(&push(|b| b["repository"] = json!({}))), Some("other_branch"));
        let gitlab = |b: &mut Value| {
            b["repository"] = json!({"name": "x"});
            b["project"] = json!({"default_branch": "main"});
        };
        assert_eq!(verdict(&push(gitlab)), None);
    }

    #[test]
    fn everything_else_says_why_it_was_not() {
        assert_eq!(verdict(&push(|b| b["ref"] = json!("refs/tags/v1"))), Some("tag"));
        assert_eq!(verdict(&push(|b| b["after"] = json!(ZERO))), Some("deleted"));
        assert_eq!(verdict(&push(|b| b["deleted"] = json!(true))), Some("deleted"));
        assert_eq!(verdict(&push(|b| b["ref"] = json!("main"))), Some("other_event"));
        for (event, why) in [
            ("ping", "ping"),
            ("Tag Push Hook", "tag"),
            ("pull_request", "other_event"),
            ("", "other_event"),
        ] {
            assert_eq!(verdict(&read(event, b"{}")), Some(why), "{event}");
        }
        for body in ["payload=%7B%7D", "", "{\"ref\": 3}"] {
            assert_eq!(verdict(&read("push", body.as_bytes())), Some("not_json"), "{body}");
        }
    }

    #[test]
    fn the_marker_counts_in_the_newest_commit_only() {
        let said = |text: &'static str| push(move |b| b["commits"][0]["message"] = json!(text));
        assert_eq!(verdict(&said("docs [skip ci]")), Some("skip_marker"));
        assert_eq!(verdict(&said("docs\n\n[ci skip]")), Some("skip_marker"));
        let older = push(|b| {
            let tip = b["commits"][0].clone();
            b["commits"] = json!([{"id": "3", "message": "[skip ci]"}, tip]);
        });
        assert_eq!(verdict(&older), None);
        let head = push(|b| b["head_commit"] = json!({"message": "x [skip ci]"}));
        assert_eq!(verdict(&head), Some("skip_marker"));
    }

    #[test]
    fn watch_paths_hold_back_only_what_is_known_to_be_elsewhere() {
        let api = ["apps/api/**".to_owned()];
        let web = ["docs".to_owned(), "apps/web/**".to_owned()];
        let with = |read: &Read, watch: &[String]| ignored(read, None, watch);
        assert_eq!(with(&push(|_| {}), &api), Some("watch_paths"));
        assert_eq!(with(&push(|_| {}), &web), None);
        assert_eq!(with(&push(|_| {}), &[]), None);
        let removed = push(|b| b["commits"][0]["removed"] = json!(["apps/api/old.ts"]));
        assert_eq!(with(&removed, &api), None);
        // The list may be incomplete: better one build too many than a missed one.
        let many: Vec<String> = (0..=MAX_FILES).map(|n| format!("x/{n}")).collect();
        for unsure in [
            push(|b| b["created"] = json!(true)),
            push(|b| b["forced"] = json!(true)),
            push(|b| b["before"] = json!(ZERO)),
            push(|b| b["total_commits_count"] = json!(30)),
            push(|b| b["total_commits"] = json!(30)),
            push(|b| b["commits"] = json!([])),
            push(|b| b["commits"][0]["modified"] = json!([])),
            push(|b| b["commits"][0]["modified"] = json!(many)),
        ] {
            assert_eq!(with(&unsure, &api), None, "{unsure:?}");
        }
    }

    #[test]
    fn globs_follow_directories() {
        let hit = |pattern: &str, file: &str| Glob::new(pattern).matches(file);
        for (pattern, file) in [
            ("apps/web", "apps/web/src/a.ts"),
            ("apps/web/", "apps/web/a.ts"),
            ("apps/web/**", "apps/web/src/a.ts"),
            ("apps/*/package.json", "apps/web/package.json"),
            ("**/*.rs", "a.rs"),
            ("**/*.rs", "x/y/a.rs"),
            ("src/**/a.ts", "src/a.ts"),
            ("**", "anything/at/all"),
            ("*.md", "README.md"),
            ("a?c.txt", "abc.txt"),
            ("çalış/*", "çalış/ş.txt"),
            ("Dockerfile", "Dockerfile"),
        ] {
            assert!(hit(pattern, file), "{pattern} {file}");
        }
        for (pattern, file) in [
            ("apps/web", "apps/website/a.ts"),
            ("apps/web", "x/apps/web/a.ts"),
            ("*.md", "docs/README.md"),
            ("apps/*/package.json", "apps/a/b/package.json"),
            ("a?c", "a/c"),
            ("**/*.rs", "a.rsx"),
            ("Dockerfile", "Dockerfile.dev"),
        ] {
            assert!(!hit(pattern, file), "{pattern} {file}");
        }
    }

    #[test]
    fn a_hostile_pattern_stays_fast() {
        let pattern = Glob::new(&"*a".repeat(50));
        let file = "a".repeat(4000) + "b";
        let started = std::time::Instant::now();
        assert!(!pattern.matches(&file));
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
    }

    #[test]
    fn watch_paths_are_limited_and_relative() {
        let ok = |path: &str| check_watch_paths(&[path.to_owned()]).is_ok();
        assert!(ok("apps/web/**") && ok("a b") && check_watch_paths(&[]).is_ok());
        let long = "x".repeat(101);
        for bad in ["", " ", "/etc", "a/../b", "..", "a\\b", "a\nb", &long] {
            assert!(!ok(bad), "{bad:?}");
        }
        assert!(check_watch_paths(&vec!["a".to_owned(); 21]).is_err());
    }
}
