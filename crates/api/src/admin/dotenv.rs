// SPDX-License-Identifier: FSL-1.1-ALv2
//! The `.env` text of "Toplu yapıştır". An error names the line, and the variable only when its
//! name is a valid one: anything else on a line may be a piece of a secret.

use contract::model::valid_env_key;
use std::collections::BTreeMap;

/// `name -> (line, value)`; a name written twice keeps the last value. Comments, blank lines,
/// `export `, `'literal'` and `"with \n \" \\ escapes"` values (both may run over several lines).
pub fn parse(text: &str) -> Result<BTreeMap<String, (usize, String)>, String> {
    let text = text.replace("\r\n", "\n");
    let mut lines = text.trim_start_matches('\u{feff}').split('\n').enumerate();
    let mut out = BTreeMap::new();
    while let Some((index, line)) = lines.next() {
        let number = index + 1;
        let line = line.trim_start();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line.strip_prefix("export ").map_or(line, str::trim_start);
        let Some((key, raw)) = line.split_once('=') else {
            return Err(format!("{number}. satır: AD=değer biçiminde değil"));
        };
        let key = key.trim_end();
        if !valid_env_key(key) {
            return Err(format!("{number}. satır: değişken adı geçersiz (PORT'u motor verir)"));
        }
        let wrong = |why: &str| format!("{number}. satır ({key}): {why}");
        let rest = raw.trim_start();
        let value = match rest.chars().next() {
            Some(quote @ ('"' | '\'')) => {
                let mut value = String::new();
                let mut part = &rest[1..];
                let after = loop {
                    if let Some(after) = quoted(part, quote, &mut value) {
                        break after.trim_start();
                    }
                    value.push('\n');
                    part = lines.next().ok_or_else(|| wrong("tırnak kapanmıyor"))?.1;
                };
                if !after.is_empty() && !after.starts_with('#') {
                    return Err(wrong("kapanan tırnaktan sonra fazladan metin var"));
                }
                value
            }
            _ => {
                let comment = raw
                    .match_indices('#')
                    .find(|(at, _)| raw[..*at].ends_with([' ', '\t']))
                    .map_or(raw.len(), |(at, _)| at);
                raw[..comment].trim().to_owned()
            }
        };
        // An `.env.example` pasted by mistake must not blank the real values.
        if value.is_empty() {
            return Err(wrong("değer boş"));
        }
        out.insert(key.to_owned(), (number, value));
    }
    Ok(out)
}

/// Appends `part` to `value` up to the closing quote and returns what follows it; `None` when the
/// line ends first.
fn quoted<'a>(part: &'a str, quote: char, value: &mut String) -> Option<&'a str> {
    let mut chars = part.char_indices();
    while let Some((at, c)) = chars.next() {
        if c == quote {
            return Some(&part[at + 1..]);
        }
        if c != '\\' || quote == '\'' {
            value.push(c);
            continue;
        }
        match chars.next() {
            Some((_, 'n')) => value.push('\n'),
            Some((_, next @ ('"' | '\\'))) => value.push(next),
            Some((_, next)) => value.extend(['\\', next]),
            None => value.push('\\'),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn values(text: &str) -> Vec<(String, String)> {
        parse(text).unwrap().into_iter().map(|(key, (_, value))| (key, value)).collect()
    }

    fn one(text: &str) -> String {
        values(text).remove(0).1
    }

    #[test]
    fn comments_blank_lines_export_and_crlf() {
        let text = "\u{feff}# head\r\n\r\n  export A=1\r\nB = two words \r\n\t# tail\r\n";
        assert_eq!(values(text), [("A".into(), "1".into()), ("B".into(), "two words".into())]);
        assert_eq!(one("export  A=1"), "1");
        assert_eq!(one("exportA=1"), "1", "a name, not the keyword");
        assert!(values("").is_empty() && values("# only\n\n").is_empty());
        assert_eq!(one("A=1\nA=2"), "2");
    }

    #[test]
    fn equals_and_hash_stay_in_a_value() {
        assert_eq!(one("A=b=c=="), "b=c==");
        assert_eq!(one("A=pa#ss"), "pa#ss");
        assert_eq!(one("A=#start"), "#start");
        assert_eq!(one("A=value # comment"), "value");
        assert_eq!(one("A=value\t#comment"), "value");
        assert_eq!(one("A=\"x # y = z\" # comment"), "x # y = z");
        assert_eq!(one("A='x # y'"), "x # y");
        assert_eq!(one("A=it's"), "it's");
    }

    #[test]
    fn quotes_escapes_and_several_lines() {
        assert_eq!(one(r#"A="a\nb \"c\" \\ \d""#), "a\nb \"c\" \\ \\d");
        assert_eq!(one(r#"A='a\nb "c"'"#), r#"a\nb "c""#);
        assert_eq!(one("A=\"  spaced  \""), "  spaced  ");
        let pem = "K=\"-----BEGIN-----\r\nabc==\r\n# not a comment\r\n-----END-----\"\r\nB=1";
        assert_eq!(
            values(pem),
            [
                ("B".into(), "1".into()),
                ("K".into(), "-----BEGIN-----\nabc==\n# not a comment\n-----END-----".into()),
            ]
        );
        assert_eq!(parse("\nK='a\nb'\nC=2").unwrap()["C"].0, 4, "lines of a value are counted");
    }

    #[test]
    fn errors_name_the_line_and_never_the_value() {
        for (text, line, name) in [
            ("A=1\nhunter2-secret", "2.", None),
            ("hunter2-secret=x", "1.", None),
            ("\nPORT=80", "2.", None),
            ("=hunter2-secret", "1.", None),
            ("A=\"hunter2-secret", "1.", Some("(A)")),
            ("A='x' hunter2-secret", "1.", Some("(A)")),
            ("A=1\nB=", "2.", Some("(B)")),
            ("A=\"\"", "1.", Some("(A)")),
            ("A= # hunter2-secret", "1.", Some("(A)")),
        ] {
            let error = parse(text).unwrap_err();
            assert!(error.starts_with(line), "{text:?}: {error}");
            assert!(name.is_none_or(|name| error.contains(name)), "{error}");
            assert!(!error.contains("hunter2"), "{error}");
        }
    }
}
