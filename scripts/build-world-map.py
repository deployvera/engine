#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
"""Builds crates/api/src/admin/world-map.txt, the country shapes of the Erişim map.

    python3 scripts/build-world-map.py <world-map.json> > crates/api/src/admin/world-map.txt

Input: a JSON file {"w":1000,"h":500,"countries":[{"c":ISO-2,"n":name,"d":"M..L..Z"}]} with
Natural Earth country shapes (public domain; 110m, plus 10m for a few small states) already
projected with d3's Natural Earth I projection into a 1000x500 box (see NOTICE). Nothing is
downloaded; the input is only read as data.

Output, one country per line, tab separated: ISO-2, name, centre x, centre y, path. The path is
relative (`M x y l dx dy ... z`, one decimal) and simplified to ~0.25 box units. The centre is the
area-weighted centre of the largest ring, taken before simplifying. A country with an empty path
is a marker only (a state too small for the 110m data), placed from its longitude and latitude.
"""
import json
import math
import re
import sys

EPSILON = 0.25  # box units; the map is drawn about 1000 px wide
MIN_RING_AREA = 0.6  # rings smaller than this are dropped when a larger one exists
# Natural Earth I and the fit that produced the shapes (same constants as the panel's map).
SCALE, TX, TY = 185.01300522314244, 500.0, 287.52070856552155
# No polygon in the data: (lon, lat).
MARKERS = {
    "AI": ("Anguilla", -63.07, 18.22), "AS": ("American Samoa", -170.7, -14.3),
    "BQ": ("Caribbean Netherlands", -68.26, 12.2), "BV": ("Bouvet Island", 3.4, -54.4),
    "CC": ("Cocos Islands", 96.83, -12.16), "CK": ("Cook Islands", -159.8, -21.2),
    "CX": ("Christmas Island", 105.69, -10.49), "FM": ("Micronesia", 158.2, 6.9),
    "GF": ("French Guiana", -53.1, 3.9), "GG": ("Guernsey", -2.58, 49.46),
    "GP": ("Guadeloupe", -61.55, 16.25), "IO": ("British Indian Ocean Territory", 72.4, -7.3),
    "KI": ("Kiribati", 173.0, 1.4), "MH": ("Marshall Islands", 171.2, 7.1),
    "MQ": ("Martinique", -61.0, 14.64), "MV": ("Maldives", 73.5, 3.2),
    "PF": ("French Polynesia", -149.4, -17.6), "PN": ("Pitcairn Islands", -128.3, -24.4),
    "RE": ("Reunion", 55.5, -21.1), "SC": ("Seychelles", 55.45, -4.68),
    "SJ": ("Svalbard", 15.0, 78.0), "TC": ("Turks and Caicos Islands", -71.8, 21.8),
    "TK": ("Tokelau", -171.8, -9.2), "TV": ("Tuvalu", 179.2, -8.5),
    "UM": ("US Minor Outlying Islands", -176.6, 28.2), "VA": ("Vatican City", 12.45, 41.9),
    "YT": ("Mayotte", 45.15, -12.83),
}
# Natural Earth lists these without an ISO code.
FOLD = {"N. Cyprus": ("CY", None), "Somaliland": ("SO", None), "Kosovo": ("XK", "Kosovo")}


def project(lon, lat):
    l, p = math.radians(lon), math.radians(lat)
    p2 = p * p
    p4 = p2 * p2
    x = l * (0.8707 - 0.131979 * p2 + p4 * (-0.013791 + p4 * (0.003971 * p2 - 0.001529 * p4)))
    y = p * (1.007226 + p2 * (0.015085 + p4 * (-0.044475 + 0.028874 * p2 - 0.005916 * p4)))
    return TX + SCALE * x, TY - SCALE * y


def rings(d):
    out = []
    for part in d.split("Z"):
        pts = [(float(a), float(b)) for a, b in re.findall(r"(-?\d+(?:\.\d+)?),(-?\d+(?:\.\d+)?)", part)]
        if len(pts) >= 3:
            out.append(pts)
    return out


def area_centre(pts):
    a2 = cx = cy = 0.0
    for i, (x0, y0) in enumerate(pts):
        x1, y1 = pts[(i + 1) % len(pts)]
        cross = x0 * y1 - x1 * y0
        a2 += cross
        cx += (x0 + x1) * cross
        cy += (y0 + y1) * cross
    if abs(a2) < 1e-9:
        return 0.0, pts[0][0], pts[0][1]
    return abs(a2) / 2, cx / (3 * a2), cy / (3 * a2)


def rdp(pts, eps):
    if len(pts) < 3:
        return pts
    (x0, y0), (x1, y1) = pts[0], pts[-1]
    dx, dy = x1 - x0, y1 - y0
    norm = math.hypot(dx, dy)
    best, at = -1.0, 0
    for i in range(1, len(pts) - 1):
        x, y = pts[i]
        dist = math.hypot(x - x0, y - y0) if norm == 0 else abs(dy * (x - x0) - dx * (y - y0)) / norm
        if dist > best:
            best, at = dist, i
    if best <= eps:
        return [pts[0], pts[-1]]
    return rdp(pts[: at + 1], eps)[:-1] + rdp(pts[at:], eps)


def num(v):
    s = f"{v:.1f}".rstrip("0").rstrip(".")
    return "0" if s in ("-0", "") else s


def path(rs):
    out = []
    for ring in rs:
        pts = rdp(ring, EPSILON)
        if len(pts) < 3:
            continue
        pts = [(round(x, 1), round(y, 1)) for x, y in pts]
        seg = [f"M{num(pts[0][0])} {num(pts[0][1])}l"]
        px, py = pts[0]
        for x, y in pts[1:]:
            seg.append(f"{num(x - px)} {num(y - py)}")
            px, py = x, y
        out.append(" ".join(seg).replace(" -", "-") + "z")
    return "".join(out)


def main(src):
    data = json.load(open(src, encoding="utf-8"))
    shapes = {}  # code -> [name, [rings]]
    for c in data["countries"]:
        code, name = c["c"], c["n"]
        if not code:
            code, new_name = FOLD[name]
            name = new_name or name
        entry = shapes.setdefault(code, [name, []])
        entry[1].extend(rings(c["d"]))
    lines = []
    for code in sorted(shapes):
        name, rs = shapes[code]
        areas = [area_centre(r) for r in rs]
        big = max(areas, key=lambda a: a[0])
        keep = [r for r, a in zip(rs, areas) if a[0] >= MIN_RING_AREA or a is big]
        lines.append((code, name, big[1], big[2], path(keep)))
    for code, (name, lon, lat) in sorted(MARKERS.items()):
        if code not in shapes:
            x, y = project(lon, lat)
            x, y = min(1000.0, max(0.0, x)), min(500.0, max(0.0, y))
            lines.append((code, name, x, y, ""))
    for code, name, cx, cy, d in sorted(lines):
        assert re.fullmatch(r"[A-Z]{2}", code) and "\t" not in name and "\n" not in name
        print(f"{code}\t{name}\t{num(cx)}\t{num(cy)}\t{d}")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    main(sys.argv[1])
