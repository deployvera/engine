// SPDX-License-Identifier: AGPL-3.0-only
//! The Canvas page: the system as cards on a dotted board, laid out in three fixed columns
//! (Edge, Workloads, latest Release) and joined by SVG curves. Built on the server from rows the
//! other pages already read; the browser fetches nothing. Every text goes through `pages::esc`.

use super::pages::{esc, pill, release_pill, state, state_pill};
use contract::model::{Release, Workload};

/// One workload with what the board shows next to it.
pub struct Entry {
    pub workload: Workload,
    /// The newest normal release, whatever its status.
    pub latest: Option<Release>,
    pub asleep: bool,
}

const PAD: i32 = 32;
const TOP: i32 = 36;
const EDGE_X: i32 = PAD;
const EDGE_W: i32 = 220;
const EDGE_H: i32 = 96;
const WL_X: i32 = 340;
const WL_W: i32 = 290;
const REL_X: i32 = 730;
const REL_W: i32 = 240;
const CARD_H: i32 = 96;
const GAP: i32 = 24;
const WIDTH: i32 = REL_X + REL_W + PAD;

fn wire(x1: i32, y1: i32, x2: i32, y2: i32, live: bool) -> String {
    let mid = (x1 + x2) / 2;
    let class = if live { "wire live" } else { "wire" };
    format!(
        "<path class=\"{class}\" d=\"M{x1} {y1}C{mid} {y1} {mid} {y2} {x2} {y2}\"/>\
         <circle class=\"dot\" cx=\"{x1}\" cy=\"{y1}\" r=\"3\"/><circle class=\"dot\" cx=\"{x2}\" cy=\"{y2}\" r=\"3\"/>"
    )
}

fn place(x: i32, y: i32, w: i32, h: i32) -> String {
    format!("left:{x}px;top:{y}px;width:{w}px;height:{h}px")
}

fn workload_card(entry: &Entry, y: i32) -> String {
    let w = &entry.workload;
    let (label, class) =
        if entry.asleep { ("asleep".to_owned(), "mute") } else { (state(w), state_pill(w)) };
    let host = match w.hosts.as_slice() {
        [] => "no host".to_owned(),
        [one] => one.clone(),
        [first, rest @ ..] => format!("{first} +{}", rest.len()),
    };
    let replicas =
        if w.replicas == 1 { "1 replica".to_owned() } else { format!("{} replicas", w.replicas) };
    let current =
        w.current_release.map_or_else(|| "no live release".to_owned(), |n| format!("live #{n}"));
    format!(
        "<a class=\"node wl\" href=\"/workloads/{id}\" style=\"{pos}\">\
         <span class=\"row\"><span class=\"t mono\" title=\"{id}\">{id}</span>{pill}</span>\
         <span class=\"sub mono\" title=\"{host}\">{host}</span>\
         <span class=\"meta\">{replicas} &middot; {current}</span></a>",
        id = esc(&w.id),
        pos = place(WL_X, y, WL_W, CARD_H),
        pill = pill(class, &label),
        host = esc(&host),
        replicas = esc(&replicas),
        current = esc(&current),
    )
}

fn release_card(workload: &str, release: &Release, y: i32) -> String {
    let when = release.finished_at.as_deref().unwrap_or(&release.created_at);
    let source = release.source_ref.as_deref().or(release.image.as_deref()).unwrap_or("-");
    format!(
        "<a class=\"node rel\" href=\"/workloads/{wl}/releases/{n}\" style=\"{pos}\">\
         <span class=\"row\"><span class=\"t mono\">release #{n}</span>{pill}</span>\
         <span class=\"sub mono\" title=\"{source}\">{source}</span>\
         <span class=\"meta\">{when}</span></a>",
        wl = esc(workload),
        n = release.id,
        pos = place(REL_X, y, REL_W, CARD_H),
        pill = release_pill(&release.status),
        source = esc(source),
        when = esc(when),
    )
}

/// The board, as HTML for the page body. Deterministic: one row per workload in the order given.
pub fn canvas(entries: &[Entry]) -> String {
    if entries.is_empty() {
        return "<p>No workloads.</p>".to_owned();
    }
    let rows = i32::try_from(entries.len()).unwrap_or(i32::MAX / (CARD_H + GAP) - 1);
    let height = TOP + rows * (CARD_H + GAP) + PAD - GAP;
    let edge_y = (TOP + (height - TOP - PAD - EDGE_H) / 2).max(TOP);
    let edge_cy = edge_y + EDGE_H / 2;
    let routes: usize = entries.iter().map(|e| e.workload.hosts.len()).sum();
    let mut wires = String::new();
    let mut cards = format!(
        "<div class=\"node edge\" style=\"{}\"><span class=\"t\">Edge</span>\
         <span class=\"sub\">{routes} routes</span><span class=\"meta\">{} workloads</span></div>",
        place(EDGE_X, edge_y, EDGE_W, EDGE_H),
        entries.len(),
    );
    for (i, entry) in entries.iter().enumerate() {
        let y = TOP + i32::try_from(i).unwrap_or(0) * (CARD_H + GAP);
        let cy = y + CARD_H / 2;
        wires.push_str(&wire(
            EDGE_X + EDGE_W,
            edge_cy,
            WL_X,
            cy,
            entry.workload.current_release.is_some(),
        ));
        cards.push_str(&workload_card(entry, y));
        if let Some(release) = &entry.latest {
            wires.push_str(&wire(WL_X + WL_W, cy, REL_X, cy, false));
            cards.push_str(&release_card(&entry.workload.id, release, y));
        }
    }
    let board = format!(
        "<div class=\"board\"><div class=\"plane\" style=\"width:{WIDTH}px;height:{height}px\">\
         <svg width=\"{WIDTH}\" height=\"{height}\" viewBox=\"0 0 {WIDTH} {height}\" aria-hidden=\"true\">{wires}</svg>\
         <span class=\"cap\" style=\"left:{EDGE_X}px\">Edge</span>\
         <span class=\"cap\" style=\"left:{WL_X}px\">Workloads</span>\
         <span class=\"cap\" style=\"left:{REL_X}px\">Latest release</span>{cards}</div></div>"
    );
    format!("{}<script src=\"/static/canvas.js\" defer></script>", super::pages::zoomable(&board))
}

#[cfg(test)]
mod tests {
    use super::*;
    use contract::model::Spec;

    fn entry(id: &str, host: &str, current: Option<i64>) -> Entry {
        let workload = Workload {
            id: id.into(),
            image: String::new(),
            replicas: 1,
            node_id: None,
            port: None,
            hosts: vec![host.into()],
            spec: Spec::default(),
            source: None,
            generation: 1,
            observed_generation: 1,
            current_release: current,
        };
        let latest = current.map(|n| Release {
            id: n,
            workload_id: id.into(),
            status: "live".into(),
            source_ref: Some("main".into()),
            image: None,
            error: None,
            created_at: "2026-12-21".into(),
            finished_at: None,
            kind: "normal".into(),
            log: None,
            external: None,
            build_stats: None,
        });
        Entry { workload, latest, asleep: false }
    }

    #[test]
    fn one_card_per_workload_and_release_with_links_and_wires() {
        let html = canvas(&[entry("a", "a.test", Some(3)), entry("b", "b.test", None)]);
        assert!(html.contains("href=\"/workloads/a\"") && html.contains("href=\"/workloads/b\""));
        assert!(html.contains("href=\"/workloads/a/releases/3\""));
        assert!(html.contains("2 routes"));
        // edge->a, a->release, edge->b
        assert_eq!(html.matches("<path").count(), 3);
        assert!(!html.contains("<script>"), "no inline script");
    }

    #[test]
    fn names_are_escaped_and_an_empty_board_says_so() {
        let html = canvas(&[entry("<img src=x>", "\"><b>", Some(1))]);
        assert!(!html.contains("<img") && !html.contains("<b>"));
        assert!(html.contains("&lt;img src=x&gt;"));
        assert_eq!(canvas(&[]), "<p>No workloads.</p>");
    }
}
