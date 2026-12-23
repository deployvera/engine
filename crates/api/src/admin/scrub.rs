// SPDX-License-Identifier: FSL-1.1-ALv2
//! Blanks secrets in the text of a build log before it is stored, and of a runtime log before it
//! is shown. It errs on the side of blanking:
//! private key blocks, `user:password@` in URLs, the value of every `UPPER_CASE=` assignment and of
//! every name that sounds secret or is one of the application's variables, what follows `Bearer`
//! and `Basic`, tokens with a well-known prefix, and long mixed-case random words.
//!
//! What it cannot catch: a secret printed alone that looks like none of these (a short password, a
//! lower-case hexadecimal key, which looks like a commit or a digest), and the later words of an
//! unquoted value with spaces.

use contract::copy::MAX_LOG_BYTES;
use serde_json::Value;

const MASK: &str = "***";
/// What is kept of the end of a log that is cut (as the controller does for its own logs).
const TAIL_BYTES: usize = 256 * 1024;
const CUT: &str = "\n[log truncated, its end follows]\n";
/// A word of at least this many characters mixing cases and digits is taken for a secret.
const RANDOM_LEN: usize = 32;
const QUOTES: [char; 3] = ['"', '\'', '`'];

const SECRET_NAMES: [&str; 20] = [
    "password",
    "passwd",
    "passphrase",
    "pwd",
    "secret",
    "token",
    "credential",
    "authorization",
    "_auth",
    "cookie",
    "session",
    "apikey",
    "accesskey",
    "privatekey",
    "secretkey",
    "_key",
    "-key",
    "dsn",
    "connection",
    "database_url",
];

const TOKEN_PREFIXES: [&str; 25] = [
    "ghp_",
    "gho_",
    "ghs_",
    "ghu_",
    "ghr_",
    "github_pat_",
    "glpat-",
    "sk-",
    "sk_",
    "pk_",
    "rk_",
    "whsec_",
    "xoxb-",
    "xoxp-",
    "xoxa-",
    "xapp-",
    "AKIA",
    "ASIA",
    "AIza",
    "npm_",
    "dckr_pat_",
    "hf_",
    "eyJ",
    "SG.",
    "re_",
];

/// Coolify's stored log (a JSON list of entries) as scrubbed plain text. Entries Coolify hides are
/// dropped, and so is everything when it is not that list: it could be a cut one with hidden parts.
pub fn build_log(raw: &str, names: &[String]) -> String {
    let entries: Vec<Value> = serde_json::from_str(raw).unwrap_or_default();
    let shown: Vec<&str> = entries
        .iter()
        .filter(|entry| {
            entry["hidden"] == Value::Bool(false) && entry["sensitive"] != Value::Bool(true)
        })
        .filter_map(|entry| entry["output"].as_str())
        .collect();
    cap(&text(&shown.join("\n"), names))
}

/// The first part and the end of a text that is too long.
fn cap(text: &str) -> String {
    if text.len() <= MAX_LOG_BYTES {
        return text.to_owned();
    }
    let mut head = MAX_LOG_BYTES - TAIL_BYTES - CUT.len();
    while !text.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = text.len() - TAIL_BYTES;
    while !text.is_char_boundary(tail) {
        tail += 1;
    }
    format!("{}{CUT}{}", &text[..head], &text[tail..])
}

/// `names`: the application's own variable names, whose values are blanked whatever they are called.
pub fn text(raw: &str, names: &[String]) -> String {
    let mut scrubber = Scrubber::default();
    let out: Vec<String> =
        plain(raw).lines().filter_map(|line| scrubber.one(line, names)).collect();
    out.join("\n")
}

/// The same for a log that arrives line by line: a private key block spans several of them.
#[derive(Default)]
pub struct Scrubber {
    in_key: bool,
}

impl Scrubber {
    /// `None`: the line is inside a key block and is left out.
    pub fn line(&mut self, raw: &str, names: &[String]) -> Option<String> {
        let clean = plain(raw);
        let out: Vec<String> = clean.split('\n').filter_map(|line| self.one(line, names)).collect();
        (!out.is_empty()).then(|| out.join("\n"))
    }

    fn one(&mut self, line: &str, names: &[String]) -> Option<String> {
        if self.in_key {
            self.in_key = !line.contains("-----END");
            return None;
        }
        Some(match line.find("-----BEGIN").filter(|_| line.contains("PRIVATE KEY")) {
            Some(at) => {
                self.in_key = !line[at..].contains("-----END");
                format!("{}{MASK}", assignments(&line[..at], names))
            }
            None => assignments(&urls(&words(line)), names),
        })
    }
}

/// Without colour codes and control characters: they would split a name from its value.
fn plain(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            while chars.next().is_some_and(|c| !c.is_ascii_alphabetic()) {}
        } else if c == '\r' && chars.peek() != Some(&'\n') {
            out.push('\n');
        } else if c == '\n' || c == '\t' || !c.is_control() {
            out.push(c);
        }
    }
    out
}

fn is_token(word: &str) -> bool {
    let has = |test: fn(&char) -> bool| word.chars().any(|c| test(&c));
    (word.len() >= 16 && TOKEN_PREFIXES.iter().any(|prefix| word.starts_with(prefix)))
        || (word.len() >= RANDOM_LEN
            && !word.contains('.')
            && has(char::is_ascii_uppercase)
            && has(char::is_ascii_lowercase)
            && has(char::is_ascii_digit))
}

fn words(line: &str) -> String {
    let in_word = |c: char| c.is_ascii_alphanumeric() || "_-.+".contains(c);
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    let mut after_scheme = false;
    while !rest.is_empty() {
        let gap = rest.find(in_word).unwrap_or(rest.len());
        out.push_str(&rest[..gap]);
        rest = &rest[gap..];
        let end = rest.find(|c| !in_word(c)).unwrap_or(rest.len());
        let word = &rest[..end];
        let masked = is_token(word) || (after_scheme && word.len() >= 8);
        out.push_str(if masked { MASK } else { word });
        after_scheme = ["bearer", "basic"].contains(&word.to_ascii_lowercase().as_str());
        rest = &rest[end..];
    }
    out
}

/// `scheme://user:password@host` as `scheme://***@host`.
fn urls(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(at) = rest.find("://") {
        let (before, after) = rest.split_at(at + 3);
        out.push_str(before);
        rest = after;
        let stop = |c: char| c.is_whitespace() || QUOTES.contains(&c);
        let url = &after[..after.find(stop).unwrap_or(after.len())];
        let authority = &url[..url.find(['/', '?', '#']).unwrap_or(url.len())];
        // A password with an unescaped `/` in it reaches past the authority.
        let user =
            authority.rfind('@').or_else(|| url.rfind('@').filter(|at| url[..*at].contains(':')));
        if let Some(end) = user {
            out.push_str(MASK);
            rest = &after[end..];
        }
    }
    out.push_str(rest);
    out
}

fn assignments(line: &str, names: &[String]) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(at) = rest.find(['=', ':']) {
        let (before, after) = rest.split_at(at);
        let (sign, after) = after.split_at(1);
        out.push_str(before);
        out.push_str(sign);
        rest = after;
        let filler = |c: char| c == ' ' || c == '\\' || QUOTES.contains(&c);
        let left = before.trim_end_matches(filler);
        let in_name = |c: char| c.is_ascii_alphanumeric() || "_-.".contains(c);
        let name = &left[left.trim_end_matches(in_name).len()..];
        if !(is_secret_name(name, names) || (sign == "=" && is_env_name(name))) {
            continue;
        }
        let (open, value) = after.split_at(after.len() - after.trim_start_matches(filler).len());
        let end = value_end(open, value, sign == ":");
        if end > 0 {
            out.push_str(open);
            out.push_str(MASK);
            rest = &value[end..];
        }
    }
    out.push_str(rest);
    out
}

fn is_env_name(name: &str) -> bool {
    name.len() > 1
        && !name.starts_with(|c: char| c.is_ascii_digit())
        && name.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

fn is_secret_name(name: &str, names: &[String]) -> bool {
    let lower = name.to_ascii_lowercase();
    SECRET_NAMES.iter().any(|part| lower.contains(part)) || names.iter().any(|one| one == name)
}

/// Where the value ends: at its closing quote; unquoted at a space or, after a colon, never.
fn value_end(open: &str, value: &str, colon: bool) -> usize {
    let Some(quote) = open.chars().last().filter(|c| QUOTES.contains(c)) else {
        let stop = |c: char| c.is_whitespace() || QUOTES.contains(&c);
        return if colon { value.len() } else { value.find(stop).unwrap_or(value.len()) };
    };
    // `\"value\"` inside a quoted string closes with the same escaped quote.
    let escaped = open.trim_end_matches(quote).ends_with('\\');
    let closes = |at: &usize| value[..*at].ends_with('\\') == escaped;
    value.match_indices(quote).map(|(at, _)| at).find(closes).unwrap_or(value.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(line: &str) -> String {
        text(line, &["shop_pin".to_owned()])
    }

    #[test]
    fn secrets_are_blanked_in_the_shapes_build_logs_have() {
        for (line, secret) in [
            ("ENV DATABASE_URL=postgres://u:pw1@db/x", "pw1"),
            ("--build-arg PLAIN_NAME=hunter2 --progress plain", "hunter2"),
            ("NEXT_PUBLIC_X='two words' next", "two words"),
            ("db password: hunter2 and more", "hunter2"),
            ("{\"apiKey\": \"abc\\\"123\", \"n\": 1}", "123"),
            ("{\\\"secret\\\":\\\"abc123\\\"}", "abc123"),
            ("shop_pin=4711", "4711"),
            ("Authorization: Bearer abcdefgh1", "abcdefgh1"),
            ("curl -H 'X: Basic dXNlcjpwYXNz'", "dXNlcjpwYXNz"),
            ("cloning https://x-access-token:ghs_short@github.com/a/b.git", "ghs_short"),
            ("redis://:p/w@cache:6379", "p/w"),
            ("using ghp_0123456789abcdef0123", "ghp_0123"),
            ("printed Zm9vYmFyMTIzNDU2Nzg5MEFCQ0RFRkdISUpL alone", "Zm9vYmFy"),
            ("\u{1b}[32mAPI_TOKEN\u{1b}[0m=\u{1b}[1mxyz1", "xyz1"),
            (
                "KEY=-----BEGIN RSA PRIVATE KEY-----\nMIIabc\n-----END RSA PRIVATE KEY-----",
                "MIIabc",
            ),
        ] {
            let clean = one(line);
            assert!(!clean.contains(secret), "{line} -> {clean}");
            assert!(clean.contains(MASK), "{line} -> {clean}");
        }
    }

    #[test]
    fn an_ordinary_log_stays_readable() {
        for line in [
            "#12 [build 4/7] RUN npm ci",
            "added 312 packages in 14s",
            "https://registry.npmjs.org/@types/node ok",
            "HEAD is now at 0c0ffee0123456789abcdef0123456789abcdef0 fix: start",
            "sha256:9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08",
            "12:30:11 Error: Cannot find module './x'",
        ] {
            assert_eq!(one(line), line);
        }
        let after_key = "a\n-----BEGIN PRIVATE KEY-----\nx\n-----END PRIVATE KEY-----\nb";
        assert_eq!(one(after_key), "a\n***\nb");
    }

    #[test]
    fn only_the_entries_coolify_shows_are_kept_and_the_size_is_capped() {
        let raw = serde_json::json!([
            {"output": "building", "hidden": false, "command": "docker build --secret X"},
            {"output": "HIDDEN-ONE", "hidden": true},
            {"output": "NO-FLAG"},
            {"output": "MARKED", "hidden": false, "sensitive": true},
            {"output": "done\u{0}", "hidden": false}
        ]);
        assert_eq!(build_log(&raw.to_string(), &[]), "building\ndone");
        assert_eq!(build_log("[{\"output\":\"cut", &[]), "");
        let long = format!("start\n{}\nthe end", "ğ line\n".repeat(400_000));
        let kept =
            build_log(&serde_json::json!([{"output": long, "hidden": false}]).to_string(), &[]);
        assert!(kept.len() <= MAX_LOG_BYTES && kept.len() > MAX_LOG_BYTES - 100);
        assert!(kept.starts_with("start") && kept.ends_with("the end") && kept.contains(CUT));
    }
}
