// SPDX-License-Identifier: FSL-1.1-ALv2
//! The countries part of the Erişim page: a world map drawn as inline SVG on the server (no script,
//! no external request, no image), countries shaded by request count, curved lines to the server's
//! place when `ENGINE_SERVER_LOCATION` is set, and the exact numbers as a table underneath.
//!
//! The shapes are `world-map.txt` (Natural Earth, public domain; see `NOTICE`, rebuilt with
//! `scripts/build-world-map.py`). Every text that is not a literal here goes through `esc`; only
//! country codes and counts are drawn, never a client address.

use super::inventory::{bar, flag};
use super::pages::esc;
use std::collections::HashMap;
use std::fmt::Write;

const WORLD: &str = include_str!("world-map.txt");

/// Natural Earth I and the scale and shift the shapes were fitted with (a 1000 x 500 box).
const SCALE: f64 = 185.013_005_222_431_44;
const SHIFT_X: f64 = 500.0;
const SHIFT_Y: f64 = 287.520_708_565_521_5;
const WIDTH: f64 = 1000.0;
const HEIGHT: f64 = 500.0;
/// Shading steps of the scale (0 is "no requests").
const LEVELS: u8 = 5;

/// Where the server stands, in decimal degrees (`ENGINE_SERVER_LOCATION=lat,lon`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Location {
    lat: f64,
    lon: f64,
}

impl Location {
    pub fn parse(value: &str) -> Result<Self, String> {
        let bad = || {
            format!(
                "ENGINE_SERVER_LOCATION must be latitude,longitude in decimal degrees such as 52.5,13.4, not {value:?}"
            )
        };
        let (lat, lon) = value.split_once(',').ok_or_else(bad)?;
        let lat: f64 = lat.trim().parse().map_err(|_| bad())?;
        let lon: f64 = lon.trim().parse().map_err(|_| bad())?;
        let inside = lat.is_finite()
            && lon.is_finite()
            && (-90.0..=90.0).contains(&lat)
            && (-180.0..=180.0).contains(&lon);
        if inside { Ok(Self { lat, lon }) } else { Err(bad()) }
    }

    /// Natural Earth I (the formula of d3-geo's `geoNaturalEarth1`) into the map's box.
    fn project(self) -> (f64, f64) {
        let (l, p) = (self.lon.to_radians(), self.lat.to_radians());
        let (p2, p4) = (p * p, p.powi(4));
        let x = l
            * (0.8707 - 0.131_979 * p2
                + p4 * (-0.013_791 + p4 * (0.003_971 * p2 - 0.001_529 * p4)));
        let y = p
            * (1.007_226 + p2 * (0.015_085 + p4 * (-0.044_475 + 0.028_874 * p2 - 0.005_916 * p4)));
        ((SHIFT_X + SCALE * x).clamp(0.0, WIDTH), (SHIFT_Y - SCALE * y).clamp(0.0, HEIGHT))
    }
}

struct Shape<'a> {
    code: &'a str,
    name: &'a str,
    centre: (f64, f64),
    /// Empty for a state too small for the data: it is drawn as a dot.
    path: &'a str,
}

fn shapes() -> impl Iterator<Item = Shape<'static>> {
    WORLD.lines().filter_map(|line| {
        let mut f = line.splitn(5, '\t');
        let (code, name) = (f.next()?, f.next()?);
        let centre = (f.next()?.parse().ok()?, f.next()?.parse().ok()?);
        Some(Shape { code, name, centre, path: f.next()? })
    })
}

/// 1..=LEVELS on a logarithmic scale, so one busy country does not turn the rest into one colour.
fn level(requests: u64, max: u64) -> u8 {
    if requests == 0 || max == 0 {
        return 0;
    }
    let share = (requests as f64).ln_1p() / (max as f64).ln_1p();
    ((share * f64::from(LEVELS)).ceil() as u8).clamp(1, LEVELS)
}

fn percent(requests: u64, whole: u64) -> String {
    if whole == 0 {
        "-".to_owned()
    } else {
        format!("%{:.1}", requests as f64 * 100.0 / whole as f64)
    }
}

fn link(days: u32, code: &str) -> String {
    format!("/access?days={days}&amp;country={}", esc(code))
}

/// One curved line per country, thicker for more requests, busiest drawn last (on top).
fn lines(server: (f64, f64), drawn: &[(&Shape<'_>, u64)], max: u64) -> String {
    let mut sorted: Vec<&(&Shape<'_>, u64)> = drawn.iter().collect();
    sorted.sort_by_key(|(shape, requests)| (*requests, shape.code));
    let mut out = String::from("<g class=\"gline\">");
    for (shape, requests) in sorted {
        let (x, y) = shape.centre;
        let distance = (server.0 - x).hypot(server.1 - y);
        if distance < 4.0 {
            continue;
        }
        let width = 0.8 + 3.0 * (*requests as f64 / max as f64).sqrt();
        // The control point lifts the middle of the line, so lines read as arcs, not chords.
        let (cx, cy) = ((x + server.0) / 2.0, (y + server.1) / 2.0 - distance * 0.22);
        let _ = write!(
            out,
            "<path d=\"M{x:.1} {y:.1}Q{cx:.1} {cy:.1} {:.1} {:.1}\" stroke-width=\"{width:.1}\"/>",
            server.0, server.1
        );
    }
    out.push_str("</g>");
    out
}

/// The map, its side notes and the country table. `selected` is the country whose resources the
/// rest of the page lists (its shape is outlined).
pub fn countries_section(
    days: u32,
    countries: &[(String, u64)],
    total_requests: u64,
    server: Option<Location>,
    selected: Option<&str>,
) -> String {
    let counts: HashMap<&str, u64> = countries.iter().map(|(c, n)| (c.as_str(), *n)).collect();
    let max = counts.values().copied().max().unwrap_or(0);
    let whole = if total_requests > 0 { total_requests } else { counts.values().sum() };
    let mut svg = String::from(
        "<svg viewBox=\"0 0 1000 500\" role=\"group\" aria-label=\"Dünya haritası: ülkelere göre istek. Kesin sayılar alttaki tabloda.\">",
    );
    let mut drawn = Vec::new();
    let mut known = std::collections::HashSet::new();
    let all: Vec<Shape<'_>> = shapes().collect();
    for shape in &all {
        known.insert(shape.code);
        let requests = counts.get(shape.code).copied().unwrap_or(0);
        let mut class = format!("c l{}", level(requests, max));
        if selected == Some(shape.code) {
            class.push_str(" sel");
        }
        let title = if requests > 0 {
            format!("{}: {requests} istek ({})", esc(shape.name), percent(requests, whole))
        } else {
            esc(shape.name)
        };
        let element = if shape.path.is_empty() {
            format!(
                "<circle class=\"{class}\" cx=\"{:.1}\" cy=\"{:.1}\" r=\"2.6\"><title>{title}</title></circle>",
                shape.centre.0, shape.centre.1
            )
        } else {
            format!("<path class=\"{class}\" d=\"{}\"><title>{title}</title></path>", shape.path)
        };
        if requests > 0 {
            drawn.push((shape, requests));
            let _ = write!(svg, "<a href=\"{}\">{element}</a>", link(days, shape.code));
        } else {
            svg.push_str(&element);
        }
    }
    if let Some(place) = server {
        let server = place.project();
        svg.push_str(&lines(server, &drawn, max));
        let _ = write!(
            svg,
            "<g class=\"gserver\"><circle cx=\"{:.1}\" cy=\"{:.1}\" r=\"6\"/><circle cx=\"{:.1}\" cy=\"{:.1}\" r=\"2.5\"/><title>Bu sunucu</title></g>",
            server.0, server.1, server.0, server.1
        );
    }
    svg.push_str("</svg>");

    let unknown = counts.get("??").copied().unwrap_or(0);
    let off_map: Vec<&(String, u64)> =
        countries.iter().filter(|(c, _)| c != "??" && !known.contains(c.as_str())).collect();
    let mut side = String::from("<div class=\"gmside\">");
    if max > 0 {
        side.push_str("<p class=\"meta\">İstek</p><div class=\"gmkey\"><span>1</span>");
        for l in 1..=LEVELS {
            let _ = write!(side, "<i class=\"c l{l}\"></i>");
        }
        let _ = write!(side, "<span>{max}</span></div>");
    }
    let _ = write!(
        side,
        "<p><b class=\"mono\">{unknown}</b> <span class=\"meta\">istek ülkesi bilinmeyen yerden ({})</span></p>",
        percent(unknown, whole)
    );
    if !off_map.is_empty() {
        side.push_str("<p class=\"meta\">Haritada olmayan: ");
        let parts: Vec<String> = off_map.iter().map(|(c, n)| format!("{} {n}", esc(c))).collect();
        side.push_str(&parts.join(", "));
        side.push_str("</p>");
    }
    if server.is_none() {
        side.push_str("<p class=\"meta\">Bu sunucuya çizgi çekmek için ENGINE_SERVER_LOCATION=lat,lon ayarla.</p>");
    }
    side.push_str("</div>");

    let mut out = format!("<div class=\"gmwrap\"><div class=\"gm\">{svg}</div>{side}</div>");
    let names: HashMap<&str, &str> = all.iter().map(|s| (s.code, s.name)).collect();
    out.push_str("<table class=\"gmtable\">");
    for (code, requests) in countries {
        let name = names.get(code.as_str()).copied().unwrap_or("");
        let _ = write!(
            out,
            "<tr><td><a href=\"{}\">{} {}</a> <span class=\"meta\">{}</span></td><td>{requests}</td><td>{}</td><td>{}</td></tr>",
            link(days, code),
            flag(code),
            esc(code),
            esc(name),
            percent(*requests, whole),
            bar(*requests, max)
        );
    }
    out.push_str("</table>");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Vec<(String, u64)> {
        vec![
            ("TR".into(), 900),
            ("DE".into(), 90),
            ("MV".into(), 9),
            ("??".into(), 40),
            ("AQ".into(), 3),
        ]
    }

    #[test]
    fn every_line_of_the_data_parses_and_stays_in_the_box() {
        let all: Vec<_> = shapes().collect();
        assert_eq!(all.len(), WORLD.lines().count());
        assert!(all.len() > 200);
        for s in &all {
            assert!(
                s.code.len() == 2 && s.code.chars().all(|c| c.is_ascii_uppercase()),
                "{}",
                s.code
            );
            assert!((0.0..=WIDTH).contains(&s.centre.0) && (0.0..=HEIGHT).contains(&s.centre.1));
            assert!(!s.path.contains('<') && !s.path.contains('"'));
        }
        assert!(WORLD.len() < 150_000, "the data stays small");
    }

    #[test]
    fn the_map_shades_countries_by_count() {
        let html = countries_section(7, &sample(), 1042, None, None);
        let class_of = |name: &str| {
            let at = html.find(&format!("<title>{name}")).unwrap();
            let start = html[..at].rfind("class=\"").unwrap() + 7;
            html[start..start + html[start..].find('"').unwrap()].to_owned()
        };
        assert_eq!(class_of("Turkey: 900 istek (%86.4)"), "c l5");
        assert!(class_of("Germany: 90 istek").starts_with("c l"));
        assert_ne!(class_of("Germany: 90 istek"), "c l5");
        assert_eq!(class_of("Maldives: 9 istek"), "c l2", "a dot for a small state");
        assert!(html.contains("<circle class=\"c l2\""));
        assert!(html.contains("href=\"/access?days=7&amp;country=TR\""));
        assert!(html.contains("France</title>") && !html.contains("France: "), "no data, no count");
    }

    #[test]
    fn unknown_and_unmapped_countries_are_counted_beside_the_map() {
        let html = countries_section(1, &sample(), 1042, None, None);
        assert!(
            html.contains("<b class=\"mono\">40</b>") && html.contains("bilinmeyen yerden (%3.8)")
        );
        assert!(html.contains("Haritada olmayan: AQ 3"));
        assert!(html.contains("\u{1f1f9}\u{1f1f7}") && html.contains("Turkey"), "table rows");
        let none = countries_section(1, &[], 0, None, None);
        assert!(none.contains("<b class=\"mono\">0</b>") && !none.contains("gmkey"));
    }

    #[test]
    fn lines_need_a_server_location_and_get_thicker_with_traffic() {
        let without = countries_section(1, &sample(), 1042, None, None);
        assert!(!without.contains("class=\"gline\"") && !without.contains("class=\"gserver\""));
        assert!(without.contains("ENGINE_SERVER_LOCATION=lat,lon"));
        let place = Location::parse("52.5, 13.4").unwrap();
        let html = countries_section(1, &sample(), 1042, Some(place), None);
        assert!(html.contains("class=\"gline\"") && html.contains("class=\"gserver\""));
        assert!(!html.contains("ENGINE_SERVER_LOCATION"));
        let widths: Vec<f64> = html[html.find("class=\"gline\"").unwrap()..]
            .split("stroke-width=\"")
            .skip(1)
            .map(|s| s[..s.find('"').unwrap()].parse().unwrap())
            .collect();
        assert!(widths.len() >= 3 && widths.windows(2).all(|w| w[0] <= w[1]), "{widths:?}");
        assert_eq!(widths.iter().cloned().fold(0.0, f64::max), 3.8);
    }

    #[test]
    fn the_server_lands_where_its_coordinates_say() {
        let (x, y) = Location::parse("0,0").unwrap().project();
        assert!((x - 500.0).abs() < 0.01 && (y - SHIFT_Y).abs() < 0.01);
        let (x, y) = Location::parse("41.0,29.0").unwrap().project();
        let istanbul = shapes().find(|s| s.code == "TR").unwrap().centre;
        assert!((x - istanbul.0).abs() < 40.0 && (y - istanbul.1).abs() < 15.0, "{x} {y}");
        let (x, y) = Location::parse("-90,180").unwrap().project();
        assert!((0.0..=WIDTH).contains(&x) && (0.0..=HEIGHT).contains(&y));
    }

    #[test]
    fn the_location_is_parsed_strictly() {
        assert_eq!(Location::parse("52.5,13.4"), Ok(Location { lat: 52.5, lon: 13.4 }));
        assert_eq!(Location::parse(" -33.9 , 151.2 "), Ok(Location { lat: -33.9, lon: 151.2 }));
        assert!(Location::parse("90,180").is_ok() && Location::parse("-90,-180").is_ok());
        for bad in [
            "",
            "52.5",
            "52.5;13.4",
            "91,0",
            "0,181",
            "-90.1,0",
            "abc,def",
            "nan,0",
            "0,inf",
            "1,2,3",
            ",",
        ] {
            let error = Location::parse(bad).unwrap_err();
            assert!(error.contains("ENGINE_SERVER_LOCATION"), "{bad}");
        }
    }

    #[test]
    fn the_page_is_static_and_escapes_what_it_draws() {
        let evil = vec![("<u>".to_owned(), 5), ("TR".to_owned(), 7)];
        let html =
            countries_section(30, &evil, 12, Location::parse("1,1").ok(), Some("TR\"><script>"));
        assert!(!html.contains("<script") && !html.contains("<u>") && html.contains("&lt;u&gt;"));
        assert!(
            !html.contains("http://") && !html.contains("https://") && !html.contains("<image")
        );
        assert!(!html.contains("onclick") && !html.contains("onload") && !html.contains("onmouse"));
        assert!(!html.contains("xlink:href") && !html.contains("<style"));
        let selected = countries_section(1, &sample(), 1042, None, Some("TR"));
        assert!(selected.contains("class=\"c l5 sel\""));
    }
}
