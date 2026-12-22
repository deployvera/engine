// SPDX-License-Identifier: FSL-1.1-ALv2
//! Makes build variables visible to every `RUN` of a customer's Dockerfile, as Coolify does: a
//! rewritten copy gets `--mount=type=secret,id=K,env=K` on each `RUN`. No value is written into it.
//!
//! The Dockerfile is customer input: its size is bounded, it is read in one pass, and whatever is
//! not understood is an error, on which the caller builds the original file.

use crate::guard;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

const MAX_SOURCE: u64 = 512 * 1024;
const MAX_OUTPUT: usize = 4 * 1024 * 1024;
/// BuildKit reads a Dockerfile line by line with a bounded buffer.
const MAX_OUTPUT_LINE: usize = 60 * 1024;
/// Declared after every `FROM`: secrets are not part of BuildKit's cache key, an `ARG` is.
const HASH_ARG: &str = "ENGINE_SECRETS_HASH";

const INSTRUCTIONS: [&str; 18] = [
    "ADD",
    "ARG",
    "CMD",
    "COPY",
    "ENTRYPOINT",
    "ENV",
    "EXPOSE",
    "FROM",
    "HEALTHCHECK",
    "LABEL",
    "MAINTAINER",
    "ONBUILD",
    "RUN",
    "SHELL",
    "STOPSIGNAL",
    "USER",
    "VOLUME",
    "WORKDIR",
];

#[derive(Debug)]
pub(crate) struct Rewritten {
    pub text: String,
    /// Build variables the Dockerfile declares with `ARG`.
    pub declared: Vec<String>,
}

/// Writes the rewritten Dockerfile (and its `<name>.dockerignore`) under `scratch`. `dockerfile` is
/// the `-f` file, `None` for the context's own `Dockerfile`.
pub(crate) fn prepare(
    context: &Path,
    dockerfile: Option<&Path>,
    scratch: &Path,
    keys: &[&str],
    hash: &str,
) -> Result<(PathBuf, Vec<String>), String> {
    let given = dockerfile.map_or_else(|| context.join("Dockerfile"), Path::to_path_buf);
    let source = match dockerfile {
        Some(file) => file.to_path_buf(),
        None => guard::resolve_inside(context, "Dockerfile", true)?,
    };
    let io = |error: std::io::Error| format!("{error}");
    if std::fs::metadata(&source).map_err(io)?.len() > MAX_SOURCE {
        return Err("the Dockerfile is too large".into());
    }
    let text = String::from_utf8(std::fs::read(&source).map_err(io)?)
        .map_err(|_| "the Dockerfile is not UTF-8".to_owned())?;
    let rewritten = rewrite(&text, keys, hash)?;

    let name = given.file_name().ok_or("the Dockerfile has no file name")?;
    let dir = scratch.join("dockerfile");
    std::fs::create_dir_all(&dir).map_err(io)?;
    let copy = dir.join(name);
    std::fs::write(&copy, rewritten.text).map_err(io)?;
    // BuildKit looks for `<name>.dockerignore` next to the Dockerfile, so it moves along.
    let mut ignore_name = name.to_owned();
    ignore_name.push(".dockerignore");
    let ignore = given.with_file_name(&ignore_name);
    if ignore.is_file() {
        std::fs::copy(&ignore, dir.join(&ignore_name)).map_err(io)?;
    } else {
        let _ = std::fs::remove_file(dir.join(&ignore_name));
    }
    Ok((copy, rewritten.declared))
}

pub(crate) fn rewrite(source: &str, keys: &[&str], hash: &str) -> Result<Rewritten, String> {
    let source = source.strip_prefix('\u{feff}').unwrap_or(source);
    let lines: Vec<&str> = source.split_inclusive('\n').collect();
    let escape = directives(&lines)?;
    let ending = if source.contains("\r\n") { "\r\n" } else { "\n" };
    let mut out = String::with_capacity(source.len());
    let mut declared: HashSet<String> = HashSet::new();
    let mut at = 0;
    while at < lines.len() {
        if skipped(lines[at]) {
            out.push_str(lines[at]);
            at += 1;
            continue;
        }
        // One instruction: its physical lines joined, as BuildKit does.
        let start = at;
        let mut logical = String::new();
        let mut open = true;
        while open && at < lines.len() {
            let line = content(lines[at]);
            at += 1;
            if at - 1 > start && skipped(line) {
                continue;
            }
            match continued(line, escape) {
                Some(head) => logical.push_str(head),
                None => {
                    logical.push_str(line);
                    open = false;
                }
            }
        }
        let logical = logical.trim_start();
        let (keyword, rest) = logical.split_once(char::is_whitespace).unwrap_or((logical, ""));
        let keyword = keyword.to_ascii_uppercase();
        if !INSTRUCTIONS.contains(&keyword.as_str()) {
            return Err(format!("line {} is not a known instruction", start + 1));
        }
        let first = lines[start];
        if keyword == "RUN" {
            let indent = first.len() - first.trim_start().len();
            let after = indent + 3;
            let whole = first[indent..]
                .get(..3)
                .is_some_and(|word| word.eq_ignore_ascii_case("run"))
                && first[after..].chars().next().is_none_or(|c| c.is_whitespace() || c == escape);
            if !whole {
                return Err(format!("the RUN on line {} is split", start + 1));
            }
            let (covered, command) = run_flags(rest, escape);
            out.push_str(&first[..after]);
            let before = out.len();
            for key in keys.iter().filter(|key| !covered.contains(**key)) {
                out.push_str(&format!(" --mount=type=secret,id={key},env={key}"));
                if out.len() > MAX_OUTPUT {
                    return Err("the rewritten Dockerfile would be too large".into());
                }
            }
            if out.len() - before + first.len() > MAX_OUTPUT_LINE {
                return Err("too many build variables for one line".into());
            }
            out.push_str(&first[after..]);
            lines[start + 1..at].iter().for_each(|line| out.push_str(line));
            // The exec form has no heredocs.
            if serde_json::from_str::<Vec<String>>(command.trim()).is_err() {
                at = copy_heredocs(&lines, at, logical, escape, &mut out)?;
            }
        } else {
            lines[start..at].iter().for_each(|line| out.push_str(line));
        }
        match keyword.as_str() {
            "COPY" | "ADD" => at = copy_heredocs(&lines, at, logical, escape, &mut out)?,
            "ONBUILD" if rest.contains("<<") => return Err("ONBUILD with a heredoc".into()),
            "ARG" => {
                let mut left = rest;
                while let Some(word) = next_word(&mut left, escape)? {
                    let word = unquote(word, escape);
                    let name = word.split('=').next().unwrap_or_default();
                    if keys.contains(&name) {
                        declared.insert(name.to_owned());
                    }
                }
            }
            "FROM" => {
                if continued(content(lines[at - 1]), escape).is_some() {
                    return Err("the file ends inside a FROM".into());
                }
                if !out.ends_with('\n') {
                    out.push_str(ending);
                }
                out.push_str(&format!("ARG {HASH_ARG}={hash}{ending}"));
            }
            _ => {}
        }
        if out.len() > MAX_OUTPUT {
            return Err("the rewritten Dockerfile would be too large".into());
        }
    }
    let declared = keys.iter().filter(|key| declared.contains(**key)).map(|key| key.to_string());
    Ok(Rewritten { text: out, declared: declared.collect() })
}

/// The line without its line ending.
fn content(line: &str) -> &str {
    line.trim_end_matches(['\n', '\r'])
}

/// Blank and comment lines, which BuildKit drops also in the middle of an instruction.
fn skipped(line: &str) -> bool {
    let line = line.trim_start();
    line.is_empty() || line.starts_with('#')
}

/// The line without its continuation character, when it has one. Two in a row do not continue.
fn continued(line: &str, escape: char) -> Option<&str> {
    let head = line.trim_end_matches([' ', '\t']).strip_suffix(escape)?;
    (!head.ends_with(escape)).then_some(head)
}

/// Reads the parser directives at the top: returns the escape character, and refuses a `syntax`
/// frontend that may not know `env=` on a secret mount (added in `docker/dockerfile:1.10`).
fn directives(lines: &[&str]) -> Result<char, String> {
    let mut escape = '\\';
    let shebang = usize::from(lines.first().is_some_and(|line| line.starts_with("#!")));
    for line in lines.iter().skip(shebang) {
        let Some((name, value)) =
            content(line).trim_start().strip_prefix('#').and_then(|rest| rest.split_once('='))
        else {
            break;
        };
        let value = value.trim();
        match name.trim().to_ascii_lowercase().as_str() {
            "syntax" if !frontend_has_env_secrets(value) => {
                return Err("its syntax line names a frontend older than 1.10 or unknown".into());
            }
            "escape" if line.starts_with('#') && (value == "\\" || value == "`") => {
                escape = if value == "`" { '`' } else { '\\' };
            }
            "escape" => return Err("the escape directive is not understood".into()),
            "syntax" | "check" => {}
            _ => break,
        }
    }
    Ok(escape)
}

fn frontend_has_env_secrets(image: &str) -> bool {
    let (image, digest) = match image.split_once('@') {
        Some((image, _)) => (image, true),
        None => (image, false),
    };
    let image = image.strip_prefix("docker.io/").unwrap_or(image);
    let (name, tag) = match image.split_once(':') {
        Some((name, tag)) => (name, Some(tag)),
        None => (image, None),
    };
    if name != "docker/dockerfile" {
        return false;
    }
    let Some(tag) = tag else { return !digest };
    let version = tag.strip_suffix("-labs").unwrap_or(tag);
    let mut parts = version.split('.');
    match (parts.next(), parts.next()) {
        (Some("latest" | "labs" | "1"), None) => true,
        (Some("1"), Some(minor)) => minor.parse::<u32>().is_ok_and(|minor| minor >= 10),
        _ => false,
    }
}

/// The next word of an instruction, quotes and escapes kept.
fn next_word<'a>(rest: &mut &'a str, escape: char) -> Result<Option<&'a str>, String> {
    let text = rest.trim_start();
    let mut quote = None;
    let mut chars = text.char_indices();
    let mut end = text.len();
    while let Some((at, c)) = chars.next() {
        match quote {
            _ if c == escape && quote != Some('\'') => {
                chars.next();
            }
            Some(open) if c == open => quote = None,
            None if c == '"' || c == '\'' => quote = Some(c),
            None if c.is_whitespace() => {
                end = at;
                break;
            }
            _ => {}
        }
    }
    if quote.is_some() {
        return Err("a quote is not closed".into());
    }
    let (word, left) = text.split_at(end);
    *rest = left;
    Ok((!word.is_empty()).then_some(word))
}

fn unquote(word: &str, escape: char) -> String {
    let mut out = String::new();
    let mut quote = None;
    let mut chars = word.chars();
    while let Some(c) = chars.next() {
        match quote {
            _ if c == escape && quote != Some('\'') => out.extend(chars.next()),
            Some(open) if c == open => quote = None,
            None if c == '"' || c == '\'' => quote = Some(c),
            _ => out.push(c),
        }
    }
    out
}

/// The leading `--` flags of a `RUN`: the names its own secret mounts already cover, and the
/// command that follows.
fn run_flags(mut rest: &str, escape: char) -> (HashSet<String>, &str) {
    let mut covered = HashSet::new();
    loop {
        let command = rest;
        let word = match next_word(&mut rest, escape) {
            Ok(Some(word)) if word.starts_with("--") && word != "--" => word,
            _ => return (covered, command),
        };
        let Some(mount) = word.strip_prefix("--mount=") else { continue };
        let mount = unquote(mount, escape);
        let fields: Vec<(&str, &str)> =
            mount.split(',').filter_map(|field| field.split_once('=')).collect();
        let field = |name: &str| {
            fields.iter().find(|(key, _)| key.eq_ignore_ascii_case(name)).map(|(_, value)| *value)
        };
        if field("type") != Some("secret") {
            continue;
        }
        let target = field("target").or_else(|| field("dst")).or_else(|| field("destination"));
        let id = field("id")
            .or_else(|| target.and_then(|path| path.rsplit('/').next()))
            .or_else(|| field("env"));
        covered.extend(id.into_iter().chain(field("env")).map(str::to_owned));
    }
}

/// Copies the bodies of the heredocs an instruction opens, untouched; returns the line after them.
fn copy_heredocs(
    lines: &[&str],
    mut at: usize,
    logical: &str,
    escape: char,
    out: &mut String,
) -> Result<usize, String> {
    if !logical.contains("<<") {
        return Ok(at);
    }
    let mut rest = logical;
    let mut open = Vec::new();
    while let Some(word) = next_word(&mut rest, escape)? {
        let Some(mark) = word.trim_start_matches(|c: char| c.is_ascii_digit()).strip_prefix("<<")
        else {
            continue;
        };
        let (chomp, mut name) = match mark.strip_prefix('-') {
            Some(name) => (true, name),
            None => (false, mark),
        };
        if name.is_empty() {
            name = next_word(&mut rest, escape)?.ok_or("a heredoc has no name")?;
        }
        if !name.contains('<') {
            open.push((chomp, unquote(name, escape)));
        }
    }
    for (chomp, name) in open {
        loop {
            let line = lines.get(at).ok_or("a heredoc is not closed")?;
            out.push_str(line);
            at += 1;
            let body = content(line);
            let body = if chomp { body.trim_start_matches('\t') } else { body };
            if body == name {
                break;
            }
        }
    }
    Ok(at)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEYS: [&str; 2] = ["A", "B"];
    const M: &str = " --mount=type=secret,id=A,env=A --mount=type=secret,id=B,env=B";

    /// The rewritten file without the hash lines.
    fn mounted(source: &str) -> String {
        let text = rewrite(source, &KEYS, "h").unwrap().text;
        text.split_inclusive('\n').filter(|line| !line.starts_with("ARG ENGINE_")).collect()
    }

    #[test]
    fn every_run_gets_the_mounts_and_nothing_else_changes() {
        let source = "FROM a\nrun echo\n  RUN [\"a\",\"<<X\"]\nCOPY . .\nONBUILD RUN x\nCMD x\n";
        let expected = source
            .replace("run echo", &format!("run{M} echo"))
            .replace("RUN [", &format!("RUN{M} ["));
        assert_eq!(mounted(source), expected);
    }

    #[test]
    fn the_hash_is_declared_after_every_from() {
        let text = rewrite("FROM a \\\n  AS x\nFROM x", &KEYS, "h1").unwrap().text;
        assert_eq!(
            text,
            "FROM a \\\n  AS x\nARG ENGINE_SECRETS_HASH=h1\nFROM x\nARG ENGINE_SECRETS_HASH=h1\n"
        );
    }

    #[test]
    fn continuations_comments_and_line_endings_are_followed() {
        let source = "\u{feff}FROM a\r\nRUN \\\r\n# RUN no\r\n\r\n  one && \\ \r\n  two\r\nRUN\\\r\n three\r\n";
        let expected = format!(
            "FROM a\r\nRUN{M} \\\r\n# RUN no\r\n\r\n  one && \\ \r\n  two\r\nRUN{M}\\\r\n three\r\n"
        );
        assert_eq!(mounted(source), expected);
        // Two escape characters do not continue the line.
        assert_eq!(mounted("RUN echo \\\\\nRUN b\n"), format!("RUN{M} echo \\\\\nRUN{M} b\n"));
        let backtick = "# escape=`\nFROM a\nRUN a `\nRUN_not_an_instruction\n";
        assert!(mounted(backtick).contains(&format!("RUN{M} a `\nRUN_not")));
    }

    #[test]
    fn heredoc_bodies_are_not_instructions() {
        let source = "FROM a\nRUN <<EOF\nRUN inside\nEOF\nRUN <<-\"E F\" cat << G\n\tRUN x\n\tE F\nnot an instruction\nG\nCOPY <<a <<b /d/\nRUN x\na\nRUN y\nb\nRUN echo \"<<no\" <<<no\nRUN [ -f x ] && cat <<H\nRUN z\nH\nRUN end\n";
        let out = mounted(source);
        assert_eq!(out.matches(M).count(), 5, "{out}");
        assert_eq!(out.replace(M, ""), source);
    }

    #[test]
    fn a_mount_the_customer_wrote_is_not_added_again() {
        let run = |flags: &str| {
            let source = format!("RUN {flags} --network=none go\n");
            let out = mounted(&source);
            (out.contains("id=A,env=A"), out.contains("id=B,env=B"))
        };
        assert_eq!(run("--mount=type=secret,id=A"), (false, true));
        assert_eq!(run("--mount=type=secret,env=B,id=other"), (true, false));
        assert_eq!(run("--mount=type=secret,target=/x/A"), (false, true));
        assert_eq!(run("--mount=type=cache,id=A,target=/c"), (true, true));
    }

    #[test]
    fn declared_arguments_are_reported() {
        let source = "ARG B=\"x A\"\nFROM a\nONBUILD ARG A\n";
        assert_eq!(rewrite(source, &KEYS, "h").unwrap().declared, ["B"]);
        let source = "FROM a\nARG X A=1\n";
        assert_eq!(rewrite(source, &KEYS, "h").unwrap().declared, ["A"]);
    }

    #[test]
    fn only_frontends_that_know_env_secrets_are_rewritten() {
        for good in ["1", "1.10", "1.24.0", "1-labs", "1.12-labs@sha256:ab", "latest", "labs"] {
            let source = format!("# syntax = docker.io/docker/dockerfile:{good}\nFROM a\n");
            assert!(rewrite(&source, &KEYS, "h").is_ok(), "{good}");
        }
        for bad in [
            "docker/dockerfile:1.4",
            "docker/dockerfile:1.9.0",
            "docker/dockerfile:2",
            "docker/dockerfile@sha256:ab",
            "example.com/frontend:1",
        ] {
            let source = format!("#!/x\n# syntax={bad}\nFROM a\n");
            assert!(rewrite(&source, &KEYS, "h").is_err(), "{bad}");
        }
        // Only a directive at the top counts.
        assert!(rewrite("# hi\n# syntax=docker/dockerfile:1.4\nFROM a\n", &KEYS, "h").is_ok());
    }

    #[test]
    fn what_is_not_understood_is_refused() {
        for bad in [
            "RUN <<EOF\nno end\n",
            "RUN echo 'x <<EOF\n",
            "FROM a\nFETCH x\n",
            "R\\\nUN x\n",
            "ONBUILD RUN <<EOF\nEOF\n",
            "# escape=x\nFROM a\n",
            "FROM a \\\n",
        ] {
            assert!(rewrite(bad, &KEYS, "h").is_err(), "{bad:?}");
        }
        let many = "RUN x\n".repeat(80_000);
        assert!(rewrite(&many, &KEYS, "h").is_err());
        // An apostrophe in a shell comment is no reason to give up.
        assert!(rewrite("RUN true # don't\n", &KEYS, "h").is_ok());
    }
}
