// SPDX-License-Identifier: FSL-1.1-ALv2
// The Edge view's layout, pure (no DOM, no clock, no randomness): clusters in, frames, cards, boxes and link
// routes out, all in world pixels. Same data, same picture. `topology.js` draws the result; the tests in
// `crates/api/tests/js/` check it. Fixed card sizes, nothing measured.
//
// Picture: the Edge hub in the middle, clusters in rows on its left and right. A cluster is a customer card on top
// of a frame; in the frame, one labelled block per service (when the nodes carry one), each with its projects in a
// column and the databases linked to them in a column next to it. Big blocks wrap into several columns so no frame
// is taller than twice its width. Each row has a gap above it (a channel) that carries the links of the clusters
// further out, so no link ever crosses a card: hub -> soft S-curve to a lane, a straight run along the channel,
// a soft S-curve down into the customer card. Links that share a stretch run side by side on their own lane.
(function (root, factory) {
  var api = factory();
  if (typeof module === 'object' && module.exports) module.exports = api; else root.CvLayout = api;
})(typeof self !== 'undefined' ? self : this, function () {
  'use strict';
  var MW = 196, MH = 44, CW = 206, CH = 50, EW = 180, EH = 44, TGAP = 5, PITCH = MH + TGAP;
  var FPAD = 10, NGAP = 14, BLH = 22, BPAD = 8, BGAP = 12, GUT2 = 44, TILE_GAP = 28, SPAD = 10, SLH = 26;
  var G0 = 340, TURN_W = 100, TURN_STEP = 22, SEPX = 96, LANE = 8, PORT = 7, PADL = 20, ASPECT = 1.6, MAX_K = 8, CHAN_MIN = 56, SHELF_W = 3200, MAX_RATIO = 2;
  var NO_SERVICE = 'Servissiz';
  var ROWS_TRY = [999, 24, 16, 12, 9, 6, 4], COLS_TRY = [1, 2, 3];

  function isDb(n) { return n.type === 'database'; }
  function byName(a, b) { return a.name.localeCompare(b.name) || (a.id < b.id ? -1 : a.id > b.id ? 1 : 0); }
  function svcKey(n) { return String(n.service_id || n.service || ''); }
  function f(v) { return Math.round(v * 100) / 100; }

  // Nodes of one cluster -> service groups. Without any service on any node: one plain group (no outer box).
  function groupsOf(items, lane) {
    var by = {}, keys = [], any = false;
    if (!lane) items.forEach(function (n) { if (svcKey(n)) any = true; });
    if (!any) return [{ label: '', items: items, outer: false }];
    items.forEach(function (n) {
      var k = svcKey(n);
      if (!by[k]) { by[k] = { label: k ? String(n.service || k) : NO_SERVICE, items: [], outer: true }; keys.push(k); }
      by[k].items.push(n);
    });
    keys.sort(function (a, b) { return (a === '') - (b === '') || by[a].label.localeCompare(by[b].label); });
    return keys.map(function (k) { return by[k]; });
  }

  // One group: tiles side by side, each "a column of projects + a column of the databases linked to them". More
  // than `cap` projects wrap into the next tile; databases nobody links to go under the last tile or, when that is
  // full, into columns of their own. Positions are relative to the group's top left.
  function groupLayout(g, links, cap, lane) {
    var apps = g.items.filter(function (n) { return !isDb(n); }).sort(byName);
    var dbs = g.items.filter(isDb).sort(byName), bw = MW + 2 * BPAD;
    var appAt = {}, isDbId = {}, first = {}, cards = {}, boxes = [], x = 0, h = 0;
    apps.forEach(function (n, i) { appAt[n.id] = i; });
    dbs.forEach(function (d) { isDbId[d.id] = true; });
    links.forEach(function (l) {
      if (appAt[l.source] !== undefined && isDbId[l.target]) first[l.target] = Math.min(first[l.target] === undefined ? 1e9 : first[l.target], appAt[l.source]);
    });
    var orphans = dbs.filter(function (d) { return first[d.id] === undefined; });
    var label = lane ? 'Servisler' : 'Projeler', tiles = Math.max(1, Math.ceil(apps.length / cap));
    function box(text, bx, by, rows) { var bh = BLH + rows * PITCH - TGAP + BPAD; boxes.push({ cls: 'cvblk', label: text, x: bx, y: by, w: bw, h: bh }); return bh; }
    function dbColumn(list, cx, cy, text, cols) {
      // `cols` columns of at most `cap` rows
      var n = list.length, per = Math.max(1, Math.min(cap, Math.ceil(n / cols))), used = Math.ceil(n / per), bot = cy;
      for (var c = 0; c < used; c++) {
        var part = list.slice(c * per, (c + 1) * per);
        part.forEach(function (d, i) { cards[d.id] = { x: cx + c * (bw + TILE_GAP) + BPAD, y: cy + BLH + i * PITCH }; });
        bot = Math.max(bot, cy + box(text + (c ? ' \u00b7 ' + (c + 1) : ''), cx + c * (bw + TILE_GAP), cy, part.length));
      }
      return { w: used * bw + (used - 1) * TILE_GAP, bottom: bot };
    }
    var stacked = false;
    for (var t = 0; t < tiles; t++) {
      var lo = t * cap, part = apps.slice(lo, lo + cap), top = 0, w = bw, bottom = 0;
      part.forEach(function (n, i) { cards[n.id] = { x: x + BPAD, y: BLH + i * PITCH }; });
      if (part.length) bottom = box(label + (t ? ' \u00b7 ' + (t + 1) : ''), x, top, part.length);
      var mine = dbs.filter(function (d) { return first[d.id] !== undefined && first[d.id] >= lo && first[d.id] < lo + part.length; })
        .sort(function (a, b) { return first[a.id] - first[b.id] || byName(a, b); });
      if (mine.length) {
        var used = {}, minRow = 1e9, maxRow = -1, x2 = x + bw + GUT2;
        mine.forEach(function (d) {
          var r = first[d.id] - lo; while (used[r]) r++;
          used[r] = true; minRow = Math.min(minRow, r); maxRow = Math.max(maxRow, r);
          cards[d.id] = { x: x2 + BPAD, y: BLH + r * PITCH };
        });
        bottom = Math.max(bottom, minRow * PITCH + box('Veritabanları', x2, minRow * PITCH, maxRow - minRow + 1));
        w = bw + GUT2 + bw;
      }
      if (t === tiles - 1 && orphans.length && part.length + orphans.length <= cap) {
        // under the last tile's projects, same column
        var o = dbColumn(orphans, x, bottom + BGAP, mine.length ? 'Diğer veritabanları' : 'Veritabanları', 1);
        bottom = o.bottom; stacked = true;
      }
      h = Math.max(h, bottom); x += w + TILE_GAP;
    }
    if (orphans.length && !stacked) {
      var rest = dbColumn(orphans, x, 0, apps.length ? 'Diğer veritabanları' : 'Veritabanları', Math.max(1, Math.ceil(orphans.length / cap)));
      h = Math.max(h, rest.bottom); x += rest.w + TILE_GAP;
    }
    return { w: Math.max(0, x - TILE_GAP), h: h, cards: cards, boxes: boxes };
  }

  // A whole cluster in its own frame (customer card on top; sections below), with `cap` projects per column and
  // the service blocks dealt over `scols` columns (always into the shortest one).
  function clusterOnce(c, links, cap, scols) {
    var loc = { cards: {}, boxes: [], nodeX: FPAD, nodeY: FPAD };
    if (!c.items.length) { loc.W = CW + 2 * FPAD; loc.H = CH + 2 * FPAD; return loc; }
    var secs = groupsOf(c.items, c.lane).map(function (g) {
      var inner = groupLayout(g, links, cap, c.lane);
      if (!g.outer) return { w: inner.w, h: inner.h, inner: inner, dx: 0, dy: 0 };
      return { w: inner.w + 2 * SPAD, h: inner.h + SLH + SPAD, inner: inner, dx: SPAD, dy: SLH, label: g.label };
    });
    var n = Math.min(scols, secs.length), colsH = [], colsW = [], colOf = [], i, k;
    for (k = 0; k < n; k++) { colsH.push(0); colsW.push(0); }
    secs.forEach(function (s, idx) {
      var at = 0;
      for (k = 1; k < n; k++) if (colsH[k] < colsH[at]) at = k;
      s.y = colsH[at]; colOf[idx] = at; colsH[at] += s.h + BGAP; colsW[at] = Math.max(colsW[at], s.w);
    });
    var colX = [], x = 0, top = FPAD + CH + NGAP, H = 0;
    for (k = 0; k < n; k++) { colX.push(x); x += colsW[k] + TILE_GAP; H = Math.max(H, colsH[k] - BGAP); }
    var cw = x - TILE_GAP;
    secs.forEach(function (s, idx) {
      var ox = FPAD + colX[colOf[idx]], oy = top + s.y;
      if (s.label) loc.boxes.push({ cls: 'cvsvc', label: s.label, x: ox, y: oy, w: s.w, h: s.h });
      Object.keys(s.inner.cards).forEach(function (id) { var q = s.inner.cards[id]; loc.cards[id] = { x: ox + s.dx + q.x, y: oy + s.dy + q.y }; });
      s.inner.boxes.forEach(function (b) { loc.boxes.push({ cls: b.cls, label: b.label, x: ox + s.dx + b.x, y: oy + s.dy + b.y, w: b.w, h: b.h }); });
    });
    loc.W = Math.max(CW, cw) + 2 * FPAD; loc.H = top + H + FPAD;
    return loc;
  }
  // The squarest wrapping whose frame is not taller than MAX_RATIO times its width.
  function clusterLayout(c, links) {
    var best = null, fall = null;
    ROWS_TRY.forEach(function (cap) {
      COLS_TRY.forEach(function (sc) {
        var loc = clusterOnce(c, links, cap, sc), score = Math.max(loc.W, loc.H);
        if (loc.H <= MAX_RATIO * loc.W && (!best || score < best.score - 1e-9)) best = { loc: loc, score: score };
        var r = loc.H / loc.W;
        if (!fall || r < fall.r - 1e-9) fall = { loc: loc, r: r };
      });
    });
    return (c.loc = (best || fall).loc);
  }

  // ---- paths ----
  function sCurve(x0, y0, x1, y1) { var o = (x1 - x0) / 2; return { k: 'C', p: [[x0, y0], [x0 + o, y0], [x1 - o, y1], [x1, y1]] }; }
  function line(x0, y0, x1, y1) { return { k: 'L', p: [[x0, y0], [x1, y1]] }; }
  function toPath(segs) {
    var d = 'M' + f(segs[0].p[0][0]) + ',' + f(segs[0].p[0][1]);
    segs.forEach(function (s) {
      if (s.k === 'L') d += 'L' + f(s.p[1][0]) + ',' + f(s.p[1][1]);
      else d += 'C' + [1, 2, 3].map(function (i) { return f(s.p[i][0]) + ',' + f(s.p[i][1]); }).join(' ');
    });
    return d;
  }
  // Points along a route (for the tests and for anything that wants to know where a line runs).
  function sample(segs, per) {
    var out = [];
    segs.forEach(function (s) {
      if (s.k === 'L') { out.push(s.p[0], s.p[1]); return; }
      for (var i = 0; i <= per; i++) {
        var t = i / per, u = 1 - t, a = u * u * u, b = 3 * u * u * t, c = 3 * u * t * t, d = t * t * t;
        out.push([a * s.p[0][0] + b * s.p[1][0] + c * s.p[2][0] + d * s.p[3][0], a * s.p[0][1] + b * s.p[1][1] + c * s.p[2][1] + d * s.p[3][1]]);
      }
    });
    return out;
  }

  // ---- placement ----
  function order(clusters) {
    var lanes = clusters.filter(function (c) { return c.lane; });
    var rest = clusters.filter(function (c) { return !c.lane; }).sort(function (a, b) {
      return (a.unk ? 1 : 0) - (b.unk ? 1 : 0) || b.loc.H - a.loc.H || a.name.localeCompare(b.name);
    });
    return lanes.concat(rest);
  }
  // Rows alternate round the middle one (index 0 in the middle, then above, below, ...); each row has a channel above.
  function bilateral(list, K) {
    var sides = [[], []];
    list.forEach(function (c, i) { sides[i % 2].push(c); });
    var nRows = Math.ceil(Math.max(sides[0].length, sides[1].length) / K), chan = Math.max(CHAN_MIN, PADL + (K - 1) * LANE + 28);
    var rowH = [], r, s, j;
    for (r = 0; r < nRows; r++) {
      var h = 0;
      sides.forEach(function (sd) { sd.slice(r * K, r * K + K).forEach(function (c) { h = Math.max(h, c.loc.H); }); });
      rowH.push(h);
    }
    var stack = [], rowTop = [], y = 0;
    for (r = nRows - 1; r >= 0; r--) if (r % 2 === 1) stack.push(r);
    for (r = 0; r < nRows; r += 2) stack.push(r);
    stack.forEach(function (row) { rowTop[row] = y + chan; y = rowTop[row] + rowH[row]; });
    var mid = rowTop[0] + rowH[0] / 2, nPorts = Math.max(sides[0].length, sides[1].length);
    var hub = { x: -EW / 2, y: -Math.max(EH, nPorts * PORT + 24) / 2, w: EW, h: Math.max(EH, nPorts * PORT + 24) };
    var frames = {}, lines = [[], []];
    var X0 = EW / 2 + G0;
    sides.forEach(function (sd, si) {
      var sign = si === 0 ? 1 : -1;
      for (r = 0; r < nRows; r++) {
        var edge = X0, row = sd.slice(r * K, r * K + K), top = rowTop[r] - mid;
        for (j = 0; j < row.length; j++) {
          var c = row[j], W = c.loc.W, fx = sign > 0 ? edge : -edge - W;
          frames[c.id] = { x: fx, y: top, w: W, h: c.loc.H, sign: sign };
          var nx = sign > 0 ? fx + FPAD : fx + W - FPAD - CW, ny = top + FPAD, ey = ny + CH / 2, nedge = sign > 0 ? nx : nx + CW;
          // Lane: the first cluster of a row is reached straight from the hub, the others along the channel above
          // the row, the further out the further from the row, so a link that turns down never crosses one that goes on.
          var yt = j === 0 ? ey : top - PADL - (j - 1) * LANE;
          lines[si].push({ id: c.id, sign: sign, yt: yt, ey: ey, nedge: nedge, j: j, fedge: sign * (edge) });
          edge += W + SEPX;
        }
      }
    });
    // Ports on the hub in the order of where the lines go, so they never cross on the way out. Each line runs flat
    // from its port, turns at a spot of its own (the farthest target first, so a turn never crosses an earlier one)
    // in a soft S, and goes on flat. Turns are spread over the gap between the hub and the first column, so lines
    // that rise side by side stay apart instead of lying on top of each other.
    var routes = {}, xa = X0 - 36, lo = EW / 2 + 20, hi = xa - 12 - TURN_W;
    lines.forEach(function (ls) {
      ls.sort(function (a, b) { return a.yt - b.yt; });
      ls.forEach(function (l, i) { l.yp = (i - (ls.length - 1) / 2) * PORT; });
      [ls.filter(function (l) { return l.yt < l.yp - 1; }), ls.filter(function (l) { return l.yt >= l.yp - 1; })].forEach(function (grp) {
        grp.sort(function (a, b) { return Math.abs(b.yt - b.yp) - Math.abs(a.yt - a.yp) || a.yt - b.yt; });
        var step = grp.length > 1 ? Math.min(TURN_STEP, (hi - lo) / (grp.length - 1)) : 0;
        grp.forEach(function (l, k) {
          var sg = l.sign, hx = sg * EW / 2, x0 = sg * (lo + k * step), x1 = x0 + sg * TURN_W, ax = sg * xa;
          var segs = [line(hx, l.yp, x0, l.yp), sCurve(x0, l.yp, x1, l.yt), line(x1, l.yt, ax, l.yt)];
          if (l.j === 0) segs.push(line(ax, l.yt, l.nedge, l.yt));
          else {
            var xs = sg * (Math.abs(l.fedge) - SEPX + 14);
            segs.push(line(ax, l.yt, xs, l.yt), sCurve(xs, l.yt, l.nedge, l.ey));
          }
          routes[l.id] = segs;
        });
      });
    });
    var b = { x0: hub.x, y0: hub.y, x1: hub.x + hub.w, y1: hub.y + hub.h };
    Object.keys(frames).forEach(function (id) {
      var q = frames[id]; b.x0 = Math.min(b.x0, q.x); b.y0 = Math.min(b.y0, q.y - chan); b.x1 = Math.max(b.x1, q.x + q.w); b.y1 = Math.max(b.y1, q.y + q.h);
    });
    return { hub: hub, frames: frames, routes: routes, bounds: { x: b.x0, y: b.y0, w: b.x1 - b.x0, h: b.y1 - b.y0 }, K: K };
  }
  // No hub (a filtered board): plain rows.
  function shelves(list) {
    var x = 0, y = 0, rowH = 0, frames = {}, b = { x: 0, y: 0, w: 0, h: 0 };
    list.forEach(function (c) {
      if (x > 0 && x + c.loc.W > SHELF_W) { x = 0; y += rowH + CHAN_MIN; rowH = 0; }
      frames[c.id] = { x: x, y: y, w: c.loc.W, h: c.loc.H, sign: 1 };
      x += c.loc.W + SEPX; rowH = Math.max(rowH, c.loc.H); b.w = Math.max(b.w, x - SEPX); b.h = y + rowH;
    });
    return { hub: null, frames: frames, routes: {}, bounds: b, K: 0 };
  }

  // Cards and boxes of every cluster in world coordinates (the right-hand side as built, the left mirrored), and
  // the links between cards of a cluster (project -> database): they leave and enter sideways, each on its own spot
  // of the card's side.
  function finish(clusters, frames, links, res) {
    var cards = {}, boxes = [], routes = [];
    clusters.forEach(function (c) {
      var fr = frames[c.id], loc = c.loc, left = fr.sign < 0;
      function mx(x, w) { return left ? fr.x + loc.W - x - w : fr.x + x; }
      cards[c.id] = { x: mx(loc.nodeX, CW), y: fr.y + loc.nodeY, w: CW, h: CH };
      c.items.forEach(function (n) { var q = loc.cards[n.id]; cards[n.id] = { x: mx(q.x, MW), y: fr.y + q.y, w: MW, h: MH }; });
      if (c.items.length) boxes.push({ key: 'f:' + c.id, cls: 'cvcl', x: fr.x, y: fr.y, w: loc.W, h: loc.H });
      loc.boxes.forEach(function (b) { boxes.push({ key: 'b:' + c.id + ':' + b.cls + ':' + b.label + ':' + f(b.y), cls: b.cls, label: b.label, x: mx(b.x, b.w), y: fr.y + b.y, w: b.w, h: b.h }); });
    });
    var out = {}, inn = {}, pairs = [];
    links.forEach(function (l) { if (cards[l.source] && cards[l.target] && !(l.lazy)) pairs.push(l); });
    pairs.sort(function (a, b) { return cards[a.target].y - cards[b.target].y || (a.id < b.id ? -1 : 1); });
    pairs.forEach(function (l) { (out[l.source] = out[l.source] || []).push(l); (inn[l.target] = inn[l.target] || []).push(l); });
    function spot(map, id, l, card) {
      var list = map[id], k = list.indexOf(l), off = Math.max(-16, Math.min(16, (k - (list.length - 1) / 2) * 5));
      return card.y + card.h / 2 + off;
    }
    pairs.forEach(function (l) {
      var a = cards[l.source], b = cards[l.target], ay = spot(out, l.source, l, a), by = spot(inn, l.target, l, b), s;
      if (b.x >= a.x + a.w) s = sCurve(a.x + a.w, ay, b.x, by);
      else if (b.x + b.w <= a.x) s = sCurve(a.x, ay, b.x + b.w, by);
      else if (b.y >= a.y) { var o = Math.max(20, (b.y - a.y - a.h) / 2); s = { k: 'C', p: [[a.x + a.w / 2, a.y + a.h], [a.x + a.w / 2, a.y + a.h + o], [b.x + b.w / 2, b.y - o], [b.x + b.w / 2, b.y]] }; }
      else { var o2 = Math.max(20, (a.y - b.y - b.h) / 2); s = { k: 'C', p: [[a.x + a.w / 2, a.y], [a.x + a.w / 2, a.y - o2], [b.x + b.w / 2, b.y + b.h + o2], [b.x + b.w / 2, b.y + b.h]] }; }
      routes.push({ id: l.source + '>' + l.target, source: l.source, target: l.target, segs: [s] });
    });
    res.cards = cards; res.boxes = boxes; res.links = routes;
    return res;
  }

  // clusters: [{ id, name, lane, unk, items: [node], }]; links: [{ id, source, target, lazy }]; hasHub: Edge in the middle.
  function compute(clusters, links, hasHub) {
    var rel = links.filter(function (l) { return !l.lazy; });
    clusters.forEach(function (c) { clusterLayout(c, rel); });
    var list = order(clusters), best = null, K;
    if (!hasHub) best = shelves(list);
    else {
      for (K = 1; K <= MAX_K; K++) {
        var r = bilateral(list, K);
        r.score = Math.abs(Math.log(r.bounds.w / Math.max(1, r.bounds.h)) - Math.log(ASPECT));
        if (!best || r.score < best.score - 1e-9) best = r;
      }
    }
    var res = finish(clusters, best.frames, rel, best);
    Object.keys(res.routes).forEach(function (id) { res.routes[id] = { segs: res.routes[id] }; });
    return res;
  }

  return { compute: compute, toPath: toPath, sample: sample, SIZE: { MW: MW, MH: MH, CW: CW, CH: CH, EW: EW, EH: EH }, NO_SERVICE: NO_SERVICE };
});
