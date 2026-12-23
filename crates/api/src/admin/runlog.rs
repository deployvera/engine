// SPDX-License-Identifier: FSL-1.1-ALv2
//! "Çalışma kaydı": the container output of one Coolify resource or engine workload, live and
//! past, as the log reader has it (`app_logs.rs`). Every value is escaped and every line scrubbed
//! (`scrub.rs`). The scrub cannot catch everything, so callers require the `admin` scope.

use super::app_logs::{AppLogs, Container, Reply};
use super::pages::{LOG_SCRIPT, esc};
use super::scrub::Scrubber;
use super::ui::empty;
use serde::Deserialize;
use serde_json::json;
use std::collections::HashMap;
use std::fmt::Write;

const COLOURS: usize = 6;
/// Lines of a first page, and of a page fetched by scrolling up.
const FIRST_LINES: usize = 200;
const MORE_LINES: usize = 500;
/// `cursor=start` reads a day from its beginning.
const START: &str = "start";

#[derive(Default, Deserialize)]
pub struct RunQuery {
    day: Option<String>,
    container: Option<String>,
    cursor: Option<String>,
    before: Option<String>,
    /// The newest lines older than this time stamp.
    until: Option<String>,
}

impl RunQuery {
    /// Follows the newest day: nothing older was asked for.
    fn live(&self) -> bool {
        [&self.day, &self.before, &self.cursor, &self.until].iter().all(|v| plain(v).is_none())
    }
}

/// The reader validates what it gets; this only keeps anything odd out of the page's links.
fn plain(value: &Option<String>) -> Option<&str> {
    let ok = |c: char| c.is_ascii_alphanumeric() || "_.:-".contains(c);
    value.as_deref().filter(|v| !v.is_empty() && v.len() <= 240 && v.chars().all(ok))
}

fn request(key: &str, query: &RunQuery) -> serde_json::Value {
    let day = plain(&query.day);
    let until = plain(&query.until);
    let cursor = plain(&query.cursor).filter(|_| day.is_some());
    let mut body = json!({
        "action": if cursor.is_some() { "read" } else { "tail" },
        "app": key,
        "day": day,
        "container": plain(&query.container),
        "before": plain(&query.before),
        "until": until,
        "count": if until.is_some() { MORE_LINES } else { FIRST_LINES },
    });
    if let Some(cursor) = cursor.filter(|c| *c != START) {
        body["cursor"] = json!(cursor);
    }
    body
}

/// The content of the tab. `keep` is what every link and form of this page must carry, `names` are
/// the application's variable names.
pub async fn section(
    logs: &AppLogs,
    key: &str,
    names: &[String],
    keep: &[(&str, &str)],
    query: &RunQuery,
) -> String {
    if !logs.enabled() {
        return empty("Çalışma kaydı bu kurulumda kapalı (ENGINE_APP_LOGS_SOCKET ayarlanmamış).");
    }
    match logs.ask(&request(key, query)).await {
        Ok(reply) => render(&reply, key, names, keep, query),
        Err(why) => format!("<p class=\"bad\">{}</p>", esc(why)),
    }
}

fn href(keep: &[(&str, &str)], add: &[(&str, Option<&str>)]) -> String {
    let added = add.iter().filter_map(|(name, value)| value.map(|v| (*name, v)));
    let pairs: Vec<String> =
        keep.iter().copied().chain(added).map(|(n, v)| format!("{n}={v}")).collect();
    esc(&format!("?{}", pairs.join("&")))
}

/// The container's name without the resource's key, which every name of the page shares.
fn short(name: &str, key: &str) -> String {
    let rest = name.replace(key, "");
    let parts: Vec<&str> = rest.split(['-', '_']).filter(|p| !p.is_empty()).collect();
    if parts.is_empty() { name.to_owned() } else { parts.join("-") }
}

/// `HH:MM:SS` of a Docker time stamp.
fn clock(time: &str) -> &str {
    time.get(11..19).unwrap_or(time)
}

fn render(
    reply: &Reply,
    key: &str,
    names: &[String],
    keep: &[(&str, &str)],
    query: &RunQuery,
) -> String {
    let live = query.live();
    let container = plain(&query.container);
    let before = plain(&query.before);
    let day = reply.day.as_deref();
    let mut out = String::from(
        "<p class=\"note\">Uygulamanın ekrana yazdıkları. Saatler UTC. Parola ve anahtar gibi \
         görünen yerler *** ile gizlendi.</p>",
    );
    if reply.days.is_empty() && before.is_none() {
        // `logview.js` keeps asking, so the first line shows up by itself.
        let none = "Uygulama henüz ekrana bir şey yazmadı. Yazınca burada kendiliğinden görünür.";
        let _ = write!(
            out,
            "<div class=\"lb\" data-log data-live><div class=\"lb-box\" tabindex=\"0\" \
             aria-label=\"Çalışma kaydı\">{}</div></div>{LOG_SCRIPT}",
            empty(none)
        );
        return out;
    }
    out.push_str("<div class=\"lb-nav\"><form method=\"get\">");
    for (name, value) in keep.iter().copied().chain(before.map(|b| ("before", b))) {
        let _ = write!(out, "<input type=\"hidden\" name=\"{name}\" value=\"{}\">", esc(value));
    }
    out.push_str("<select name=\"day\" aria-label=\"Gün\">");
    for one in &reply.days {
        let on = if Some(one.day.as_str()) == day { " selected" } else { "" };
        let _ = write!(out, "<option{on}>{}</option>", esc(&one.day));
    }
    out.push_str("</select> <button>Günü göster</button></form>");
    let mut link = |add: &[(&str, Option<&str>)], text: &str| {
        let _ = write!(out, "<a class=\"btn\" href=\"{}\">{text}</a>", href(keep, add));
    };
    let shown = [("day", day), ("container", container), ("before", before)];
    if !live {
        link(&[("container", container)], "Canlıya dön");
        link(&shown, "Günün sonu");
    }
    link(&[shown[0], shown[1], shown[2], ("cursor", Some(START))], "Günün başı");
    if let Some(older) = plain(&reply.before) {
        link(&[("before", Some(older))], "Daha eski günler");
    }
    out.push_str("</div>");

    let none: Vec<Container> = Vec::new();
    let containers = reply.days.iter().find(|d| Some(d.day.as_str()) == day);
    let containers = containers.map_or(&none, |d| &d.containers);
    let colours: HashMap<&str, usize> =
        containers.iter().enumerate().map(|(i, c)| (c.name.as_str(), i % COLOURS)).collect();
    let pick = |name: Option<&str>| {
        let day = day.filter(|_| !live);
        href(keep, &[("day", day), ("container", name), ("before", before)])
    };
    let on = |yes: bool| if yes { " aria-current=\"true\"" } else { "" };
    let _ = write!(
        out,
        "<p class=\"rl-legend\"><a href=\"{}\"{}>Tüm konteynerler</a>",
        pick(None),
        on(container.is_none())
    );
    for one in containers {
        let span =
            |t: &Option<String>| t.as_deref().and_then(|t| t.get(11..16)).unwrap_or("?").to_owned();
        let _ = write!(
            out,
            "<a class=\"c{}\" href=\"{}\" title=\"{}\"{}>{} <small>{}\u{2013}{}</small></a>",
            colours[one.name.as_str()],
            pick(
                Some(&one.name)
                    .filter(|n| plain(&Some((*n).clone())).is_some())
                    .map(String::as_str)
            ),
            esc(&one.name),
            on(container == Some(one.name.as_str())),
            esc(&short(&one.name, key)),
            esc(&span(&one.first)),
            esc(&span(&one.last)),
        );
    }
    out.push_str("</p>");
    out.push_str(if live {
        "<div class=\"lb\" data-log data-live>"
    } else {
        "<div class=\"lb\" data-log>"
    });
    out.push_str("<div class=\"lb-box\" tabindex=\"0\" aria-label=\"Çalışma kaydı\">");
    if reply.lines.is_empty() {
        out.push_str(&empty("Bu seçimde satır yok."));
    } else {
        // A forward page starts where the one before it ended; every other one can go further back.
        let first = plain(&query.cursor).is_none().then(|| reply.lines[0].time.clone());
        if let Some(until) = plain(&first) {
            let add = [("container", container), ("until", Some(until))];
            let _ = write!(
                out,
                "<a class=\"lb-older\" href=\"{}\">Daha eski satırlar</a>",
                href(keep, &add)
            );
        }
        let _ = write!(out, "<ol class=\"rl\"><li class=\"day\">{}</li>", esc(day.unwrap_or("")));
        let mut scrubbers: HashMap<&str, Scrubber> = HashMap::new();
        for line in &reply.lines {
            let scrubber = scrubbers.entry(line.container.as_str()).or_default();
            let Some(text) = scrubber.line(&line.text, names) else { continue };
            let colour = colours.get(line.container.as_str()).copied().unwrap_or(0);
            let (class, mark) = if line.stream.as_deref() == Some("stderr") {
                (" err", "<em title=\"stderr\">hata çıktısı</em> ")
            } else {
                ("", "")
            };
            let _ = write!(
                out,
                "<li class=\"c{colour}{class}\"><time datetime=\"{}\">{}</time> <b title=\"{}\">{}</b> {mark}<span class=\"t\">{}</span></li>",
                esc(&line.time),
                esc(clock(&line.time)),
                esc(&line.container),
                esc(&short(&line.container, key)),
                esc(&text),
            );
        }
        out.push_str("</ol>");
    }
    out.push_str("</div></div>");
    if let (Some(next), Some(day)) = (plain(&reply.cursor), day) {
        let add = [
            ("day", Some(day)),
            ("container", container),
            ("before", before),
            ("cursor", Some(next)),
        ];
        let _ = write!(out, "<a class=\"btn\" href=\"{}\">Sonraki satırlar</a>", href(keep, &add));
    }
    out.push_str(LOG_SCRIPT);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::admin::app_logs::{Day, Line};

    const KEY: &str = "aaaaaaaaaaaaaaaaaaaa1111";

    fn query(f: impl FnOnce(&mut RunQuery)) -> RunQuery {
        let mut q = RunQuery::default();
        f(&mut q);
        q
    }

    fn reply() -> Reply {
        let container = |name: String| Container {
            name,
            first: Some("2026-12-02T09:00:00Z".into()),
            last: Some("2026-12-02T10:00:00Z".into()),
        };
        let line = |container: String, stream: &str, text: &str| Line {
            container,
            time: "2026-12-02T10:00:01.5Z".into(),
            stream: Some(stream.into()),
            text: text.into(),
        };
        let (old, new) = (format!("{KEY}-100"), format!("{KEY}-200"));
        Reply {
            error: None,
            days: vec![
                Day {
                    day: "2026-12-02".into(),
                    containers: vec![container(old.clone()), container(new.clone())],
                },
                Day { day: "2026-12-01".into(), containers: vec![] },
            ],
            before: Some("2026-11-01".into()),
            day: Some("2026-12-02".into()),
            lines: vec![
                line(old, "stdout", "<script>x</script> SHOP_KEY: hunter2"),
                line(new.clone(), "stderr", "-----BEGIN PRIVATE KEY-----"),
                line(new.clone(), "stderr", "c2VjcmV0"),
                line(new.clone(), "stderr", "-----END PRIVATE KEY-----"),
                line(new, "stderr", "boom"),
            ],
            cursor: Some(format!("{KEY}-200:0:512")),
            cut: true,
        }
    }

    fn page(query: &RunQuery) -> String {
        render(&reply(), KEY, &["SHOP_KEY".to_owned()], &[("tab", "logs")], query)
    }

    #[test]
    fn lines_are_escaped_scrubbed_and_told_apart() {
        let html = page(&RunQuery::default());
        assert!(html.contains("&lt;script&gt;") && !html.contains("<script>x"), "{html}");
        assert!(!html.contains("hunter2") && !html.contains("c2VjcmV0"), "{html}");
        assert!(html.contains(
            "<li class=\"c0\"><time datetime=\"2026-12-02T10:00:01.5Z\">10:00:01</time>"
        ));
        assert!(html.contains("<li class=\"c1 err\">") && html.contains(">200</b>"));
        assert!(html.contains("<option selected>2026-12-02</option><option>2026-12-01</option>"));
        assert!(html.contains("data-live"), "without a choice the page follows the newest day");
        assert!(html.contains("href=\"?tab=logs&amp;until=2026-12-02T10:00:01.5Z\""), "{html}");
    }

    #[test]
    fn links_carry_the_day_the_filter_and_the_next_page() {
        let name = format!("{KEY}-200");
        let html = page(&query(|q| {
            q.day = Some("2026-12-02".into());
            q.container = Some(name.clone());
        }));
        let next = format!(
            "href=\"?tab=logs&amp;day=2026-12-02&amp;container={name}&amp;cursor={name}:0:512\""
        );
        assert!(html.contains(&next), "{html}");
        assert!(html.contains("cursor=start") && html.contains("?tab=logs&amp;before=2026-11-01"));
        assert!(!html.contains("data-live"), "a chosen day stands still");
        assert!(html.contains(&format!("?tab=logs&amp;container={name}\">Canlıya dön")));
        let forward = page(&query(|q| {
            q.day = Some("2026-12-02".into());
            q.cursor = Some(START.into());
        }));
        assert!(!forward.contains("until="), "a forward page is not scrolled back");
        let odd = page(&query(|q| q.container = Some("\"><b>".into())));
        assert!(!odd.contains("\"><b>"));
    }

    #[test]
    fn the_request_follows_the_query() {
        let q = query(|q| {
            q.day = Some("2026-12-02".into());
            q.cursor = Some(START.into());
        });
        let body = request(KEY, &q);
        assert_eq!((body["action"].as_str(), body.get("cursor")), (Some("read"), None));
        let q = query(|q| {
            q.day = Some("2026-12-02".into());
            q.until = Some("2026-12-02T10:00:00.5Z".into());
        });
        let body = request(KEY, &q);
        assert_eq!((body["action"].as_str(), body["count"].as_u64()), (Some("tail"), Some(500)));
        assert_eq!(body["until"], "2026-12-02T10:00:00.5Z");
        assert_eq!(request(KEY, &RunQuery::default())["count"], 200);
    }

    #[tokio::test]
    async fn without_a_socket_the_page_says_it_is_off() {
        let html = section(&AppLogs::new(None), KEY, &[], &[], &RunQuery::default()).await;
        assert!(html.contains("kapalı"));
    }
}
