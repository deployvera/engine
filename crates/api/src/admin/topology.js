// SPDX-License-Identifier: FSL-1.1-ALv2
// The Canvas: zones (customers) holding groups (project / environment) of cards, joined by curves.
// Read-only: it draws what the server sent (JSON in #cv-data, refreshed from /canvas.json) and
// never sends anything. Text is always set with textContent, never innerHTML.
(function () {
  'use strict';
  var root = document.getElementById('cv');
  var dataEl = document.getElementById('cv-data');
  if (!root || !dataEl) return;
  var view = document.getElementById('cvview');
  var world = document.getElementById('cvworld');
  var panel = document.getElementById('cvpanel');
  var zoomLabel = root.querySelector('.zv');
  root.classList.add('on');

  var CARD_W = 260, STRIDE = 308, GAP = 24, ZONE_GAP = 72, GROUP_GAP = 32, PER_ROW = 2, MAX_ROWS = 6, COL_H = 900, MAX_Z = 2, MIN_Z = 0.05;
  var data = JSON.parse(dataEl.textContent);
  var cam = { x: 40, y: 40, z: 1 };
  var storeBase = 'engine-canvas-view:' + location.pathname, storeKey = storeBase;
  var modeKey = 'engine-canvas-mode', mode = 'edge';
  var selected = null, hovered = null, query = '', touched = false, linksOn = true;
  var nodesById = {}, edgeDefs = [], els = { cards: {}, zones: {}, groups: {} }, cur = { rel: {}, zpos: {} }, geo = null, bounds = { x: 0, y: 0, w: 0, h: 0 };
  var posKey = 'engine-canvas-pos:' + location.pathname, linksKey = 'engine-canvas-links';
  var savedPos = {};

  function el(tag, cls, text) {
    var e = document.createElement(tag);
    if (cls) e.className = cls;
    if (text !== undefined) e.textContent = text;
    return e;
  }
  function tone(status) {
    var s = (status || '').toLowerCase();
    if (/(^|:)(starting|restarting|created|removing|in_progress|queued|deploying|building)/.test(s)) return 'busy';
    if (/(^|:)(exited|stopped|dead|failed|error)/.test(s)) return 'bad';
    if (/degraded|unhealthy/.test(s)) return 'warn';
    if (/(^|:)(running|healthy|live)/.test(s)) return 'ok';
    return 'idle';
  }
  var STATE_WORDS = { running: 'Çalışıyor', restarting: 'Yeniden başlıyor', starting: 'Başlıyor', degraded: 'Bir kısmı çalışıyor',
    exited: 'Durmuş', stopped: 'Durmuş', paused: 'Duraklatıldı', created: 'Oluşturuldu', removing: 'Siliniyor', dead: 'Ölü', idle: 'Uykuda' };
  var HEALTH_WORDS = { healthy: 'sağlıklı', unhealthy: 'sağlıksız', starting: 'başlıyor' };
  var TYPE_WORDS = { application: 'uygulama', database: 'veritabanı', service: 'servis', engine: 'motor', container: 'konteyner', customer: 'müşteri' };
  function label(status) {
    var p = (status || '').split(':');
    var w = p[0] ? STATE_WORDS[p[0]] || p[0] : 'Bilinmiyor';
    return p[1] ? w + ' (' + (HEALTH_WORDS[p[1]] || p[1]) + ')' : w;
  }
  var ORDER = { application: 0, engine: 0, service: 1, database: 2, container: 3, edge: -1 };

  // ---- layout (world pixels) ----
  var measured = {};
  function cardHeight(n) {
    if (measured[n.id]) return measured[n.id];
    var h = 58 + (n.urls && n.urls.length ? 20 : 0) + (n.owner || n.req != null ? 22 : 0);
    var k = n.children ? n.children.length : 0;
    if (k) h += 12 + Math.min(k, 5) * 20 + (k > 5 ? 20 : 0);
    return h;
  }
  function layoutGroup(nodes, links) {
    var ids = {}, adj = {}, i;
    nodes.forEach(function (n) { ids[n.id] = n; adj[n.id] = []; });
    var rel = links.filter(function (l) { return ids[l.source] && ids[l.target]; });
    rel.forEach(function (l) { adj[l.source].push(l.target); adj[l.target].push(l.source); });
    var seen = {}, comps = [], singles = [];
    nodes.forEach(function (n) {
      if (seen[n.id]) return;
      var stack = [n.id], comp = [];
      seen[n.id] = true;
      while (stack.length) {
        var id = stack.pop(); comp.push(ids[id]);
        adj[id].forEach(function (o) { if (!seen[o]) { seen[o] = true; stack.push(o); } });
      }
      (comp.length > 1 ? comps : singles).push(comp);
    });
    // Columns of at most MAX_ROWS cards (and about COL_H high), so a group is roughly square.
    var pos = {}, y = 0, maxX = 0, maxY = 0, xOff = 0, colW = 0, rows = 0, inset = STRIDE - CARD_W;
    function wrap() { maxY = Math.max(maxY, y); xOff += colW + inset; colW = 0; y = 0; rows = 0; }
    comps.forEach(function (comp) {
      var level = {};
      comp.forEach(function (n) { level[n.id] = 0; });
      for (i = 0; i < comp.length; i++) {
        var changed = false;
        rel.forEach(function (l) {
          if (level[l.source] !== undefined && level[l.target] !== undefined && level[l.target] < level[l.source] + 1) {
            level[l.target] = level[l.source] + 1; changed = true;
          }
        });
        if (!changed) break;
      }
      var cols = {}, lv, compH = 0, depth = 0;
      comp.forEach(function (n) { (cols[level[n.id]] = cols[level[n.id]] || []).push(n); });
      Object.keys(cols).forEach(function (k) {
        var hh = 0;
        cols[k].forEach(function (n) { hh += n.h + GAP; });
        compH = Math.max(compH, hh); depth = Math.max(depth, +k + 1);
      });
      var compW = depth * STRIDE - inset;
      if (y > 0 && y + compH > COL_H) wrap();
      Object.keys(cols).forEach(function (k) {
        var cy = y;
        cols[k].forEach(function (n) { pos[n.id] = { x: xOff + k * STRIDE, y: cy }; cy += n.h + GAP; });
      });
      maxX = Math.max(maxX, xOff + compW); colW = Math.max(colW, compW); y += compH; rows += 1;
    });
    var flat = [].concat.apply([], singles).sort(function (a, b) {
      return (ORDER[a.type] || 0) - (ORDER[b.type] || 0) || a.name.localeCompare(b.name);
    });
    if (comps.length && flat.length) wrap();
    flat.forEach(function (n) {
      if (y > 0 && (rows >= MAX_ROWS || y + n.h > COL_H)) wrap();
      pos[n.id] = { x: xOff, y: y };
      y += n.h + GAP; rows += 1; colW = Math.max(colW, CARD_W); maxX = Math.max(maxX, xOff + CARD_W);
    });
    maxY = Math.max(maxY, y);
    return { pos: pos, w: maxX, h: Math.max(0, maxY - GAP) };
  }
  var ZONE_MIN_W = 340, ENTRY_Y = 20, MAX_SAVED = 1000, LIM = 100000;
  function sizeOf(n) { return { w: CARD_W, h: n.h }; }

  // ---- layout: cards inside zones, zones packed into the board's aspect ratio ----
  function nodesByZone() {
    var by = {};
    data.nodes.forEach(function (n) { n.h = n.h || cardHeight(n); (by[n.zone] = by[n.zone] || []).push(n); });
    return by;
  }
  function hdr(name) { return name ? 48 : 8; }
  function autoZone(nodes) {
    var groups = {};
    nodes.forEach(function (n) { (groups[n.context || ''] = groups[n.context || ''] || []).push(n); });
    var rel = {}, x = 16, rowTop = 56, rowH = 0, col = 0;
    Object.keys(groups).sort().forEach(function (g) {
      var lay = layoutGroup(groups[g], data.links), gw = lay.w + 32, gh = lay.h + hdr(g) + 16;
      if (col === PER_ROW) { x = 16; rowTop += rowH + GROUP_GAP; rowH = 0; col = 0; }
      groups[g].forEach(function (n) { rel[n.id] = { x: x + 16 + lay.pos[n.id].x, y: rowTop + hdr(g) + lay.pos[n.id].y }; });
      x += gw + GROUP_GAP; rowH = Math.max(rowH, gh); col++;
    });
    return rel;
  }
  // The boxes follow the cards: a group is its cards plus a margin, a zone is its groups.
  function geometry() {
    var g = { zones: {}, cards: {} };
    var by = nodesByZone();
    data.zones.forEach(function (z) {
      var nodes = by[z.id]; if (!nodes || !nodes.length) return;
      var zp = cur.zpos[z.id] || { x: 0, y: 0 }, groups = {}, w = ZONE_MIN_W, h = 0;
      nodes.forEach(function (n) {
        var r = cur.rel[n.id], k = n.context || '';
        var b = groups[k] = groups[k] || { name: k, x0: 1e9, y0: 1e9, x1: -1e9, y1: -1e9 };
        b.x0 = Math.min(b.x0, r.x); b.y0 = Math.min(b.y0, r.y); b.x1 = Math.max(b.x1, r.x + CARD_W); b.y1 = Math.max(b.y1, r.y + n.h);
        g.cards[n.id] = { x: zp.x + r.x, y: zp.y + r.y, w: CARD_W, h: n.h };
      });
      var list = Object.keys(groups).map(function (k) {
        var b = groups[k], top = hdr(b.name);
        var box = { name: b.name, x: b.x0 - 16, y: b.y0 - top, w: b.x1 - b.x0 + 32, h: b.y1 - b.y0 + top + 16 };
        w = Math.max(w, box.x + box.w + 16); h = Math.max(h, box.y + box.h + 16);
        box.x += zp.x; box.y += zp.y; return box;
      });
      g.zones[z.id] = { z: z, x: zp.x, y: zp.y, w: w, h: h, groups: list };
    });
    return g;
  }
  function pack(sizes) {
    // Shelf packing: edge and engine first (top-left), then by height, "unknown" last; the shelf
    // width is the one whose overall shape is closest to the board's.
    var list = sizes.slice().sort(function (a, b) {
      var fa = a.id === 'edge' ? 0 : a.id === 'engine' ? 1 : a.id === 'c:unknown' ? 4 : 2;
      var fb = b.id === 'edge' ? 0 : b.id === 'engine' ? 1 : b.id === 'c:unknown' ? 4 : 2;
      return fa - fb || (fa === 2 ? b.h - a.h : 0);
    });
    if (!list.length) return {};
    var maxW = 0, sumW = 0;
    list.forEach(function (s) { maxW = Math.max(maxW, s.w); sumW += s.w + ZONE_GAP; });
    var aspect = Math.max(0.3, view.clientWidth / Math.max(1, view.clientHeight));
    function run(limit) {
      var pos = {}, x = 0, y = 0, rowH = 0, W = 0;
      list.forEach(function (s) {
        if (x > 0 && x + s.w > limit) { x = 0; y += rowH + ZONE_GAP; rowH = 0; }
        pos[s.id] = { x: x, y: y }; x += s.w + ZONE_GAP; rowH = Math.max(rowH, s.h); W = Math.max(W, x - ZONE_GAP);
      });
      return { pos: pos, W: W, H: y + rowH };
    }
    var best = null;
    for (var i = 0; i <= 30; i++) {
      var r = run(maxW * Math.pow(Math.max(1, sumW / maxW), i / 30));
      r.score = Math.abs(Math.log(r.W / Math.max(1, r.H)) - Math.log(aspect));
      if (!best || r.score < best.score - 1e-9) best = r;
    }
    return best.pos;
  }
  function relayout() {
    var by = nodesByZone(), sizes = [];
    cur.rel = {}; cur.zpos = {};
    data.zones.forEach(function (z) {
      var nodes = by[z.id]; if (!nodes || !nodes.length) return;
      var auto = autoZone(nodes);
      nodes.forEach(function (n) { cur.rel[n.id] = savedPos[n.id] || auto[n.id]; });
    });
    var g = geometry();
    Object.keys(g.zones).forEach(function (id) { sizes.push({ id: id, w: g.zones[id].w, h: g.zones[id].h }); });
    var spots = pack(sizes);
    Object.keys(spots).forEach(function (id) { cur.zpos[id] = savedPos['z:' + id] || spots[id]; });
  }

  // ---- drawing ----
  var NS = 'http://www.w3.org/2000/svg', svg = null;
  function dot(status) { return el('span', 'dot ' + tone(status)); }
  function card(n) {
    var c = el('div', 'card ' + n.type);
    c.dataset.id = n.id; c.tabIndex = 0; c.setAttribute('role', 'button');
    c.style.width = CARD_W + 'px';
    var head = el('div', 'c1');
    var ic = el('span', 'ico', n.type === 'database' ? 'DB' : n.type === 'service' ? 'SV' : n.type === 'edge' ? 'ED' : n.type === 'engine' ? 'EN' : n.type === 'container' ? 'CT' : 'AP');
    var nm = el('span', 'nm'); nm.appendChild(el('span', 't', n.name)); nm.appendChild(el('span', 's', n.subtitle || ''));
    nm.title = n.name;
    var st = el('span', 'st'); st.appendChild(dot(n.status)); st.appendChild(el('span', '', n.type === 'edge' ? '' : label(n.status)));
    head.appendChild(ic); head.appendChild(nm); head.appendChild(st); c.appendChild(head);
    if (n.urls && n.urls.length) {
      var a = el('a', 'url mono', n.urls[0].replace(/^https?:\/\//, ''));
      if (/^https?:\/\//.test(n.urls[0])) { a.href = n.urls[0]; a.target = '_blank'; a.rel = 'noopener noreferrer'; }
      c.appendChild(a);
    }
    if (n.owner || n.req != null) {
      c.appendChild(el('div', 'meta', [n.owner, n.req != null ? n.req + ' istek / 24 saat' : ''].filter(Boolean).join(' · ')));
    }
    if (n.children && n.children.length) {
      var ul = el('ul', 'kids');
      n.children.slice(0, 5).forEach(function (k) {
        var li = el('li'); li.appendChild(dot(k.status)); li.appendChild(el('span', 'mono', k.name)); ul.appendChild(li);
      });
      if (n.children.length > 5) ul.appendChild(el('li', 'meta', '+' + (n.children.length - 5) + ' tane daha'));
      c.appendChild(ul);
    }
    return c;
  }
  function edgePath(a, b) {
    var ax = a.x + a.w, ay = a.y + a.h / 2, bx = b.x, by = b.y + b.h / 2, c1, c2, s, t;
    if (b.x >= a.x + a.w) { s = [ax, ay]; t = [bx, by]; var o = Math.max(40, (bx - ax) / 2); c1 = [ax + o, ay]; c2 = [bx - o, by]; }
    else if (b.x + b.w <= a.x) { s = [a.x, ay]; t = [b.x + b.w, by]; var o2 = Math.max(40, (a.x - b.x - b.w) / 2); c1 = [a.x - o2, ay]; c2 = [b.x + b.w + o2, by]; }
    else if (b.y >= a.y) { s = [a.x + a.w / 2, a.y + a.h]; t = [b.x + b.w / 2, b.y]; var o3 = Math.max(40, (t[1] - s[1]) / 2); c1 = [s[0], s[1] + o3]; c2 = [t[0], t[1] - o3]; }
    else { s = [a.x + a.w / 2, a.y]; t = [b.x + b.w / 2, b.y + b.h]; var o4 = Math.max(40, (s[1] - t[1]) / 2); c1 = [s[0], s[1] - o4]; c2 = [t[0], t[1] + o4]; }
    return 'M' + s + 'C' + c1 + ' ' + c2 + ' ' + t;
  }
  function addPath(nodes, geom) {
    var p = document.createElementNS(NS, 'path');
    p.setAttribute('class', 'edge'); svg.appendChild(p);
    edgeDefs.push({ p: p, nodes: nodes, geom: geom });
  }
  function build() {
    while (world.firstChild) world.removeChild(world.firstChild);
    nodesById = {}; edgeDefs = []; els = { cards: {}, zones: {}, groups: {} };
    data.nodes.forEach(function (n) { nodesById[n.id] = n; n.h = 0; });
    svg = document.createElementNS(NS, 'svg');
    svg.setAttribute('width', 1); svg.setAttribute('height', 1); svg.setAttribute('class', 'edges');
    world.appendChild(svg);
    var zonesHere = {};
    data.nodes.forEach(function (n) { zonesHere[n.zone] = true; });
    data.zones.forEach(function (z) {
      if (!zonesHere[z.id]) return;
      var d = el('div', 'zone'); d.dataset.zone = z.id;
      var hd = el('div', 'zh'); hd.dataset.zone = z.id;
      var nm = z.link ? el('a', 'zn', z.name) : el('span', 'zn', z.name);
      if (z.link) nm.href = z.link;
      hd.appendChild(nm); hd.appendChild(el('span', 'meta', z.sub || ''));
      var counts = {};
      data.nodes.forEach(function (n) { if (n.zone === z.id && n.type !== 'edge') counts[tone(n.status)] = (counts[tone(n.status)] || 0) + 1; });
      var cs = el('span', 'zc');
      ['ok', 'busy', 'warn', 'bad', 'idle'].forEach(function (k) { if (counts[k]) { cs.appendChild(el('span', 'dot ' + k)); cs.appendChild(document.createTextNode(counts[k] + ' ')); } });
      hd.appendChild(cs); d.appendChild(hd); world.appendChild(d); els.zones[z.id] = d;
    });
    data.nodes.forEach(function (n) {
      var c = card(n); c.style.visibility = 'hidden';
      if (selected === n.id) c.classList.add('sel');
      world.appendChild(c); els.cards[n.id] = c;
    });
    // Real heights, measured once the cards are in the page.
    data.nodes.forEach(function (n) { n.h = els.cards[n.id].offsetHeight || cardHeight(n); els.cards[n.id].style.visibility = ''; });
    // Edges: application -> database of the same environment; edge -> applications through one
    // trunk per zone (into the zone's entry port, then fanning out inside it).
    var perZone = {};
    data.links.forEach(function (l) {
      if (!nodesById[l.source] || !nodesById[l.target]) return;
      if (!l.lazy) { addPath([l.source, l.target], function () { return geo.cards[l.source] && geo.cards[l.target] ? edgePath(geo.cards[l.source], geo.cards[l.target]) : ''; }); return; }
      var zone = nodesById[l.target].zone;
      (perZone[zone] = perZone[zone] || []).push(l);
    });
    var trunks = [];
    Object.keys(perZone).forEach(function (zid) {
      var ls = perZone[zid], src = ls[0].source;
      var port = function () { var z = geo.zones[zid]; return z ? { x: z.x, y: z.y + ENTRY_Y - 1, w: 0, h: 2 } : null; };
      trunks.push({ zid: zid, src: src });
      ls.forEach(function (l) {
        addPath([src, l.target], function () { var p = port(); return p && geo.cards[l.target] ? edgePath(p, geo.cards[l.target]) : ''; });
      });
    });
    if (trunks.length) {
      // One path for every trunk: overlapping parts are painted once, so they never add up to a bright wall.
      var all = [trunks[0].src].concat(Object.keys(perZone).reduce(function (a, z) { return a.concat(perZone[z].map(function (l) { return l.target; })); }, []));
      addPath(all, function () { return trunks.map(function (tr) { return trunkPath(tr); }).join(''); });
    }
  }
  // Orthogonal route in the empty gutters: out of the edge card to the spine left of the grid, down the
  // spine, along the gutter above the zone, down the gutter beside it, into its top-left port.
  function trunkPath(tr) {
    var ec = geo.cards[tr.src], ez = geo.zones[nodesById[tr.src].zone], z = geo.zones[tr.zid];
    if (!ec || !ez || !z) return '';
    var sx = ez.x - 36, gy = z.y - 36, gx = z.x - 36, ey = ec.y + ec.h / 2;
    var pts = [[ec.x, ey], [sx, ey], [sx, gy], [gx, gy], [gx, z.y + ENTRY_Y], [z.x, z.y + ENTRY_Y]];
    return roundedPath(pts, 14);
  }
  function roundedPath(pts, r) {
    var q = [pts[0]];
    pts.slice(1).forEach(function (p) { var l = q[q.length - 1]; if (p[0] !== l[0] || p[1] !== l[1]) q.push(p); });
    var d = 'M' + q[0];
    for (var i = 1; i < q.length - 1; i++) {
      var a = q[i - 1], b = q[i], c = q[i + 1];
      var l1 = Math.hypot(b[0] - a[0], b[1] - a[1]), l2 = Math.hypot(c[0] - b[0], c[1] - b[1]), k = Math.min(r, l1 / 2, l2 / 2);
      var p1 = [b[0] + (a[0] - b[0]) * k / l1, b[1] + (a[1] - b[1]) * k / l1], p2 = [b[0] + (c[0] - b[0]) * k / l2, b[1] + (c[1] - b[1]) * k / l2];
      d += 'L' + p1 + 'Q' + b + ' ' + p2;
    }
    return d + 'L' + q[q.length - 1];
  }
  function boxEl(map, key, cls) {
    if (!map[key]) { map[key] = el('div', cls); world.insertBefore(map[key], world.querySelector('.card')); }
    return map[key];
  }
  function reposition() {
    if (mode === 'edge') { treeLayout(); repositionTree(); return; }
    geo = geometry();
    var x0 = 1e9, y0 = 1e9, x1 = -1e9, y1 = -1e9;
    Object.keys(geo.zones).forEach(function (id) {
      var zb = geo.zones[id], d = els.zones[id];
      d.style.cssText = 'left:' + zb.x + 'px;top:' + zb.y + 'px;width:' + zb.w + 'px;height:' + zb.h + 'px';
      x0 = Math.min(x0, zb.x); y0 = Math.min(y0, zb.y); x1 = Math.max(x1, zb.x + zb.w); y1 = Math.max(y1, zb.y + zb.h);
      zb.groups.forEach(function (g) {
        if (!g.name) return;
        var e = boxEl(els.groups, id + '|' + g.name, 'grp');
        e.style.cssText = 'left:' + g.x + 'px;top:' + g.y + 'px;width:' + g.w + 'px;height:' + g.h + 'px';
        if (!e.firstChild) e.appendChild(el('div', 'gh', g.name));
      });
    });
    Object.keys(geo.cards).forEach(function (id) {
      var r = geo.cards[id], c = els.cards[id];
      c.style.left = r.x + 'px'; c.style.top = r.y + 'px';
    });
    bounds = x0 > x1 ? { x: 0, y: 0, w: 0, h: 0 } : { x: x0, y: y0, w: x1 - x0, h: y1 - y0 };
    edgeDefs.forEach(function (e) { e.p.setAttribute('d', e.geom()); });
    drawEdges(); applyHighlight();
  }
  function drawEdges() {
    var focus = hovered || selected;
    edgeDefs.forEach(function (e) {
      var rel = !!focus && e.nodes.indexOf(focus) >= 0;
      e.p.classList.toggle('hot', rel);
      e.p.classList.toggle('fade', !!focus && !rel);
    });
  }
  function related(id) { return function (l) { return l.source === id || l.target === id; }; }
  function applyHighlight() {
    var q = query.trim().toLowerCase();
    Object.keys(els.cards).forEach(function (id) {
      var n = nodesById[id]; if (!n) return;
      var hay = ((n.name || '') + ' ' + (n.urls || []).join(' ') + ' ' + (n.owner || '') + ' ' + (n.subtitle || '') + ' ' + (n.context || '')).toLowerCase();
      els.cards[id].classList.toggle('dim', !!q && hay.indexOf(q) < 0);
    });
  }
  function rebuild() { if (mode === 'edge') { buildTree(); repositionTree(); return; } build(); relayout(); reposition(); }

  // ---- saved positions (browser only: nothing here is ever sent anywhere) ----
  function loadPos() {
    var out = {};
    try {
      var v = JSON.parse(localStorage.getItem(posKey));
      Object.keys(v || {}).slice(0, MAX_SAVED).forEach(function (k) {
        var p = v[k];
        if (p && isFinite(p.x) && isFinite(p.y)) out[k] = { x: Math.max(-LIM, Math.min(LIM, p.x)), y: Math.max(-LIM, Math.min(LIM, p.y)) };
      });
    } catch (e) { /* nothing saved */ }
    return out;
  }
  function savePos() {
    clearTimeout(savePos.t);
    savePos.t = setTimeout(function () {
      var keys = Object.keys(savedPos);
      keys.slice(0, Math.max(0, keys.length - MAX_SAVED)).forEach(function (k) { delete savedPos[k]; });
      try { localStorage.setItem(posKey, JSON.stringify(savedPos)); } catch (e) { /* private mode */ }
    }, 300);
  }
  function resetLayout() {
    savedPos = {}; try { localStorage.removeItem(posKey); } catch (e) { /* none */ }
    touched = false; if (mode !== 'edge') relayout(); reposition(); home();
  }

  // ---- camera ----
  function apply() {
    world.style.transform = 'translate(' + cam.x + 'px,' + cam.y + 'px) scale(' + cam.z + ')';
    view.style.setProperty('--dot', Math.max(16, 20 * cam.z) + 'px'); // zoomed far out the grid would turn the board grey
    view.style.setProperty('--dx', cam.x + 'px'); view.style.setProperty('--dy', cam.y + 'px');
    if (zoomLabel) zoomLabel.textContent = Math.round(cam.z * 100) + '%';
    clearTimeout(apply.t); apply.t = setTimeout(save, 300);
  }
  function save() { if (!touched) return; try { localStorage.setItem(storeKey, JSON.stringify(cam)); } catch (e) { /* private mode */ } }
  function clamp(z) { return Math.min(MAX_Z, Math.max(floorZoom(), z)); }
  function zoomAt(px, py, z) {
    touched = true; z = clamp(z);
    cam.x = px - (px - cam.x) * (z / cam.z); cam.y = py - (py - cam.y) * (z / cam.z); cam.z = z; apply();
  }
  function zoomBy(f) { zoomAt(view.clientWidth / 2, view.clientHeight / 2, cam.z * f); }
  function fitTo(box, min) {
    var pad = 48, padB = 88, w = view.clientWidth - 2 * pad, h = view.clientHeight - pad - padB;
    if (box.w <= 0 || box.h <= 0) return;
    var z = Math.min(1.1, Math.max(min, Math.min(w / box.w, h / box.h)));
    cam.z = z;
    cam.x = box.w * z <= w ? pad + (w - box.w * z) / 2 - box.x * z : pad - box.x * z;
    cam.y = box.h * z <= h ? pad + (h - box.h * z) / 2 - box.y * z : pad - box.y * z;
    apply();
  }
  function fit(min) { fitTo(bounds, min); }
  // Opening view: all of it when that is readable, otherwise a readable zoom round the hub (the rest is a pan away;
  // the fit button shows everything).
  function fitZoom() { return Math.min(1.1, Math.max(MIN_Z, Math.min((view.clientWidth - 96) / Math.max(1, bounds.w), (view.clientHeight - 136) / Math.max(1, bounds.h)))); }
  // Zooming out ends a little past "everything fits": below that the board is a dot nobody can find.
  function floorZoom() { return Math.max(MIN_Z, fitZoom() * 0.8); }
  function home() {
    var hub = geo && geo.cards.edge;
    if (mode !== 'edge' || !hub || fitZoom() >= READ_Z) return fit(mode === 'edge' ? MIN_Z : 0.35);
    cam.z = READ_Z;
    cam.x = view.clientWidth / 2 - (hub.x + hub.w / 2) * READ_Z;
    cam.y = 48 + (view.clientHeight - 136) / 2 - (hub.y + hub.h / 2) * READ_Z;
    apply();
  }
  function focusCluster(id) {
    var b = geo.boxes.filter(function (x) { return x.key === 'f:' + id; })[0] || geo.cards[id];
    if (!b) return;
    touched = true; fitTo({ x: b.x - 24, y: b.y - 24, w: b.w + 48, h: b.h + 48 }, 0.25);
  }
  function fitMatches() {
    var q = query.trim().toLowerCase(); if (!q) return fit(MIN_Z);
    var x0 = 1e9, y0 = 1e9, x1 = -1e9, y1 = -1e9, any = false;
    Object.keys(els.cards).forEach(function (id) {
      if (els.cards[id].classList.contains('dim')) return;
      var r = geo.cards[id]; if (!r) return; any = true;
      x0 = Math.min(x0, r.x); y0 = Math.min(y0, r.y); x1 = Math.max(x1, r.x + r.w); y1 = Math.max(y1, r.y + r.h);
    });
    if (any) fitTo({ x: x0, y: y0, w: x1 - x0, h: y1 - y0 }, 0.25);
  }
  function loadCam() {
    try {
      var v = JSON.parse(localStorage.getItem(storeKey));
      if (v && isFinite(v.x) && isFinite(v.y) && v.z >= floorZoom() && v.z <= MAX_Z) { cam = v; return true; }
    } catch (e) { /* none saved */ }
    return false;
  }
  function offscreen() {
    var m = 40;
    return cam.x + (bounds.x + bounds.w) * cam.z < m || cam.y + (bounds.y + bounds.h) * cam.z < m
      || cam.x + bounds.x * cam.z > view.clientWidth - m || cam.y + bounds.y * cam.z > view.clientHeight - m;
  }

  // ---- Edge view: the hub in the middle, every customer (and every platform group) a cluster in a row on its left or
  // right, joined to the hub by a soft curve. The layout itself is pure and lives in topology-layout.js (CvLayout);
  // this file builds the cards and draws what it returns. Fixed card sizes, no measuring, no live numbers in the
  // ordering: the same data is always the same picture.
  var SZ = CvLayout.SIZE, MW = SZ.MW, CW = SZ.CW, EW = SZ.EW, TAIL_PAD = 60, READ_Z = 0.55;
  var collapsedKey = 'engine-canvas-collapsed', collapsed = {}, tree = null;
  try { (JSON.parse(localStorage.getItem(collapsedKey)) || []).slice(0, 2000).forEach(function (k) { collapsed[String(k)] = true; }); } catch (e) { /* none saved */ }
  function saveCollapsed() { try { localStorage.setItem(collapsedKey, JSON.stringify(Object.keys(collapsed))); } catch (e) { /* private mode */ } }
  function money(n) { return n >= 1e6 ? (n / 1e6).toFixed(1) + 'M' : n >= 1e3 ? (n / 1e3).toFixed(1) + 'k' : String(n); }
  function mini(n, cls, title, sub, req, status) {
    var c = el('div', 'card mini ' + cls);
    c.dataset.id = n; c.tabIndex = 0; c.setAttribute('role', 'button');
    var r1 = el('div', 'c1');
    if (status !== undefined) r1.appendChild(dot(status));
    var tt = el('span', 't', title); tt.title = title; r1.appendChild(tt);
    if (req !== undefined && req !== null && req !== '') r1.appendChild(el('span', 'rq', money(req)));
    c.appendChild(r1);
    var u = el('div', 'url mono', sub || ''); u.title = sub || ''; c.appendChild(u);
    return c;
  }
  var PLATFORM_ORDER = { DeployVera: 0, Coolify: 1, Motor: 2, 'Sunucu yardımcıları': 3 };
  function mkCluster(id, z, nodes, lane) {
    var req = 0, dbs = 0;
    nodes.forEach(function (n) { if (n.req) req += n.req; if (n.type === 'database') dbs++; });
    return { id: id, z: z, nodes: nodes, req: req, apps: nodes.length - dbs, dbs: dbs, lane: lane, unk: z.id === 'c:unknown' };
  }
  // Platform groups are clusters of their own, placed first; customers follow, biggest first (a structural
  // number: traffic changes every refresh and would reshuffle the picture), "unknown" last.
  function planTree() {
    var byZone = {}, plat = {}, list = [];
    data.nodes.forEach(function (n) { (byZone[n.zone] = byZone[n.zone] || []).push(n); });
    data.zones.forEach(function (z) {
      var nodes = byZone[z.id];
      if (z.id === 'edge' || !nodes) return;
      if (z.id === 'c:platform' || z.id === 'engine') {
        nodes.forEach(function (n) { var g = n.group || 'DeployVera'; (plat[g] = plat[g] || []).push(n); });
        return;
      }
      list.push(mkCluster('cust:' + z.id, z, nodes, false));
    });
    list.sort(function (a, b) { return (a.unk - b.unk) || (b.nodes.length - a.nodes.length) || a.z.name.localeCompare(b.z.name); });
    var lanes = Object.keys(plat).sort(function (a, b) { return (PLATFORM_ORDER[a] === undefined ? 9 : PLATFORM_ORDER[a]) - (PLATFORM_ORDER[b] === undefined ? 9 : PLATFORM_ORDER[b]) || a.localeCompare(b); })
      .map(function (g) { return mkCluster('cust:c:platform:' + g, { id: 'c:platform', name: g, sub: 'Platform', link: '' }, plat[g], true); });
    return lanes.concat(list);
  }
  function buildTree() {
    while (world.firstChild) world.removeChild(world.firstChild);
    nodesById = {}; edgeDefs = []; els = { cards: {}, zones: {}, groups: {} };
    data.nodes.forEach(function (n) { nodesById[n.id] = n; });
    svg = document.createElementNS(NS, 'svg');
    svg.setAttribute('width', 1); svg.setAttribute('height', 1); svg.setAttribute('class', 'edges');
    world.appendChild(svg);
    var edgeNode = data.nodes.filter(function (n) { return n.type === 'edge'; })[0];
    var list = planTree(), maxReq = 1;
    list.forEach(function (c) { maxReq = Math.max(maxReq, c.req); });
    tree = { edge: edgeNode, custs: list };
    if (edgeNode) {
      var e = mini('edge', 'edge', 'Edge', edgeNode.subtitle, edgeNode.req, 'running');
      e.style.width = EW + 'px'; world.appendChild(e); els.cards.edge = e;
    }
    list.forEach(function (c) {
      c.open = !!c.lane || !collapsed[c.id];
      c.items = c.open ? c.nodes.slice().sort(function (a, b) { return a.name.localeCompare(b.name); }) : [];
      nodesById[c.id] = { id: c.id, type: 'customer', name: c.z.name, subtitle: c.z.sub, status: '', req: c.req, link: c.z.link, zone: c.z.id, context: '' };
      var sub = c.lane ? c.nodes.length + ' öğe' : c.apps + ' uygulama' + (c.dbs ? ' \u00b7 ' + c.dbs + ' veritabanı' : '') + (c.open ? '' : ' \u00b7 +' + c.nodes.length);
      var d = mini(c.id, 'customer', c.z.name, (c.z.sub && !c.lane ? c.z.sub + ' \u00b7 ' : '') + sub, c.req);
      if (!c.lane) { var ch = el('span', 'chev', c.open ? '\u25be' : '\u25b8'); ch.title = c.open ? 'Kapat' : 'Aç'; d.firstChild.insertBefore(ch, d.firstChild.firstChild); }
      d.style.width = CW + 'px'; world.appendChild(d); els.cards[c.id] = d;
      c.items.forEach(function (n) {
        var m = mini(n.id, n.type, n.name, (n.urls && n.urls[0] ? n.urls[0].replace(/^https?:\/\//, '') : n.subtitle) || '', n.req, n.status);
        m.style.width = MW + 'px'; world.appendChild(m); els.cards[n.id] = m;
      });
    });
    treeLayout();
    // Paths. Spoke: Edge to the customer card, drawn thicker the more traffic it carries. Project to database: only
    // where a link exists. Every one has a path of its own; none is drawn from a customer to each of its projects,
    // the frame and the blocks already say who belongs where.
    list.forEach(function (c) {
      if (!edgeNode) return;
      var w = 1 + 1.5 * Math.log(1 + c.req) / Math.log(1 + maxReq);
      addPath(['edge', c.id].concat(c.items.map(function (n) { return n.id; })), function () { return geo.paths['s:' + c.id] || ''; });
      var sp = edgeDefs[edgeDefs.length - 1].p;
      sp.classList.add('spoke'); sp.style.setProperty('--w', w.toFixed(2) + 'px'); sp.style.setProperty('--a', (0.2 + 0.3 * (w - 1) / 1.5).toFixed(2));
    });
    data.links.forEach(function (l) {
      if (l.lazy || !els.cards[l.source] || !els.cards[l.target]) return;
      addPath([l.source, l.target], function () { return geo.paths[l.source + '>' + l.target] || ''; });
    });
  }
  function treeLayout() {
    var res = CvLayout.compute(tree.custs.map(function (c) { return { id: c.id, name: c.z.name, lane: c.lane, unk: c.unk, items: c.items }; }), data.links, !!tree.edge);
    geo = { zones: {}, cards: res.cards, boxes: res.boxes, paths: {} };
    if (res.hub) geo.cards.edge = res.hub;
    Object.keys(res.routes).forEach(function (id) { geo.paths['s:' + id] = CvLayout.toPath(res.routes[id].segs); });
    res.links.forEach(function (l) { geo.paths[l.id] = CvLayout.toPath(l.segs); });
    // breathing room round the picture, and a tail at the bottom for the floating toolbar
    bounds = { x: res.bounds.x - 40, y: res.bounds.y - 40, w: res.bounds.w + 80, h: res.bounds.h + 80 + TAIL_PAD };
  }
  function repositionTree() {
    geo.boxes.forEach(function (b) {
      var e = els.groups[b.key];
      if (!e) { e = els.groups[b.key] = el('div', b.cls); if (b.label) e.appendChild(el('div', b.cls === 'cvsvc' ? 'cvsl' : 'cvbl', b.label)); world.insertBefore(e, svg); }
      e.style.cssText = 'left:' + b.x + 'px;top:' + b.y + 'px;width:' + b.w + 'px;height:' + b.h + 'px';
    });
    Object.keys(geo.cards).forEach(function (id) {
      var r = geo.cards[id], c = els.cards[id];
      if (c) { c.style.left = r.x + 'px'; c.style.top = r.y + 'px'; if (id === 'edge') c.style.height = r.h + 'px'; }
    });
    edgeDefs.forEach(function (e) { e.p.setAttribute('d', e.geom()); });
    drawEdges(); applyHighlight();
  }
  function toggleCollapse(id) {
    if (collapsed[id]) delete collapsed[id]; else collapsed[id] = true;
    saveCollapsed(); rebuild(); if (!touched) home();
  }
  function setAllCollapsed(on) {
    tree.custs.forEach(function (c) { if (!c.lane) { if (on) collapsed[c.id] = true; else delete collapsed[c.id]; } });
    saveCollapsed(); rebuild(); if (!touched) home();
  }
  function setMode(m) {
    if (m === mode) return;
    mode = m; try { localStorage.setItem(modeKey, m); } catch (e) { /* private mode */ }
    root.querySelectorAll('[data-z^="v-"]').forEach(function (b) { b.classList.toggle('on', b.dataset.z === 'v-' + m); });
    storeKey = storeBase + (m === 'edge' ? ':edge2' : '');
    touched = false; select(null); rebuild();
    if (loadCam() && !offscreen()) { touched = true; apply(); } else home();
  }

  // ---- panel ----
  function row(parent, k, v) { if (v === undefined || v === null || v === '') return; var r = el('div', 'pr'); r.appendChild(el('span', 'meta', k)); r.appendChild(el('span', '', String(v))); parent.appendChild(r); }
  function select(id) {
    selected = id; drawEdges();
    world.querySelectorAll('.card').forEach(function (c) { c.classList.toggle('sel', c.dataset.id === id); });
    while (panel.firstChild) panel.removeChild(panel.firstChild);
    var n = id && nodesById[id];
    if (!n) { panel.hidden = true; return; }
    panel.hidden = false;
    var h = el('div', 'ph'); h.appendChild(el('b', '', n.name));
    var x = el('button', 'px', '×'); x.type = 'button'; x.setAttribute('aria-label', 'Kapat'); x.onclick = function () { select(null); };
    h.appendChild(x); panel.appendChild(h);
    var s = el('div', 'pr'); s.appendChild(el('span', 'meta', TYPE_WORDS[n.type] || n.type)); s.appendChild(dot(n.status)); s.appendChild(el('span', '', label(n.status))); panel.appendChild(s);
    row(panel, 'Ayrıntı', n.subtitle); row(panel, 'Servis', n.service); row(panel, 'Grup', n.context); row(panel, 'Sahibi', n.owner);
    row(panel, 'İstek (24 saat)', n.req); row(panel, 'İstek (7 gün)', n.req7); row(panel, '5xx (24 saat)', n.err);
    (n.urls || []).forEach(function (u) {
      var a = el('a', 'mono', u.replace(/^https?:\/\//, ''));
      if (/^https?:\/\//.test(u)) { a.href = u; a.target = '_blank'; a.rel = 'noopener noreferrer'; }
      var r = el('div', 'pr'); r.appendChild(el('span', 'meta', 'Alan adı')); r.appendChild(a); panel.appendChild(r);
    });
    if (n.children && n.children.length) {
      panel.appendChild(el('div', 'meta', 'Konteynerler'));
      n.children.forEach(function (k) { var r = el('div', 'pr'); r.appendChild(dot(k.status)); r.appendChild(el('span', 'mono', k.name)); panel.appendChild(r); });
    }
    var rel = data.links.filter(related(id));
    if (n.type === 'database' && !rel.length) panel.appendChild(el('div', 'meta', 'Bağlı uygulama kaydı yok'));
    if (rel.length) {
      panel.appendChild(el('div', 'meta', 'Bağlantılar'));
      rel.forEach(function (l) {
        var o = nodesById[l.source === id ? l.target : l.source]; if (!o) return;
        var b = el('button', 'lk', o.name + (l.via ? ' (' + l.via + ')' : '')); b.type = 'button'; b.onclick = function () { select(o.id); }; panel.appendChild(b);
      });
    }
    if (n.link) { var open = el('a', 'open', 'Aç'); open.href = n.link; panel.appendChild(open); }
  }

  // ---- input ----
  var pointers = {}, pan = null, arm = null, lastTap = null, pinch = null;
  function inCard(t) { return t.closest && t.closest('.card, .zh, .gh, a, button, input, select'); }
  view.addEventListener('pointerdown', function (e) {
    pointers[e.pointerId] = { x: e.clientX, y: e.clientY };
    var ids = Object.keys(pointers);
    if (ids.length === 2) {
      var a = pointers[ids[0]], b = pointers[ids[1]];
      pinch = { d: Math.hypot(a.x - b.x, a.y - b.y), z: cam.z }; pan = null; arm = null; return;
    }
    if (e.button === 1) {
      pan = { id: e.pointerId, sx: e.clientX, sy: e.clientY, cx: cam.x, cy: cam.y, moved: false };
      e.preventDefault(); try { view.setPointerCapture(e.pointerId); } catch (err) { /* synthetic */ } return;
    }
    if (e.button !== 0) return;
    var chev = e.target.closest && e.target.closest('.chev');
    if (chev) { toggleCollapse(chev.closest('.card').dataset.id); delete pointers[e.pointerId]; return; }
    var card = e.target.closest && e.target.closest('.card');
    var head = e.target.closest && e.target.closest('.zh');
    if (card && !e.target.closest('a')) {
      var t = Date.now();
      if (lastTap && lastTap.id === card.dataset.id && t - lastTap.t < 400 && Math.hypot(e.clientX - lastTap.x, e.clientY - lastTap.y) < 6) {
        var n = nodesById[card.dataset.id];
        if (mode === 'edge' && String(card.dataset.id).indexOf('cust:') === 0) focusCluster(card.dataset.id);
        else if (n && n.link) location.assign(n.link);
      }
      lastTap = { id: card.dataset.id, t: t, x: e.clientX, y: e.clientY };
      var r = cur.rel[card.dataset.id] || { x: 0, y: 0 };
      arm = { id: e.pointerId, kind: 'card', key: card.dataset.id, sx: e.clientX, sy: e.clientY, ox: r.x, oy: r.y, moved: false };
    } else if (head && !e.target.closest('a')) {
      var zp = cur.zpos[head.dataset.zone] || { x: 0, y: 0 };
      arm = { id: e.pointerId, kind: 'zone', key: head.dataset.zone, sx: e.clientX, sy: e.clientY, ox: zp.x, oy: zp.y, moved: false };
    } else if (!inCard(e.target)) {
      pan = { id: e.pointerId, sx: e.clientX, sy: e.clientY, cx: cam.x, cy: cam.y, moved: false };
      try { view.setPointerCapture(e.pointerId); } catch (err) { /* synthetic */ }
    }
  });
  function lim(v) { return Math.max(-LIM, Math.min(LIM, Math.round(v))); }
  view.addEventListener('pointermove', function (e) {
    if (pointers[e.pointerId]) pointers[e.pointerId] = { x: e.clientX, y: e.clientY };
    var ids = Object.keys(pointers);
    if (pinch && ids.length === 2) {
      var a = pointers[ids[0]], b = pointers[ids[1]], r = view.getBoundingClientRect();
      zoomAt((a.x + b.x) / 2 - r.left, (a.y + b.y) / 2 - r.top, pinch.z * Math.hypot(a.x - b.x, a.y - b.y) / pinch.d); return;
    }
    if (arm && arm.id === e.pointerId) {
      var dx = e.clientX - arm.sx, dy = e.clientY - arm.sy;
      if (!arm.moved && Math.hypot(dx, dy) < 4) return;
      if (mode === 'edge' && !arm.moved) { pan = { id: arm.id, sx: arm.sx, sy: arm.sy, cx: cam.x, cy: cam.y, moved: false }; arm = null; try { view.setPointerCapture(e.pointerId); } catch (err) { /* synthetic */ } return; }
      if (!arm.moved) { arm.moved = true; touched = true; view.classList.add('panning'); try { view.setPointerCapture(e.pointerId); } catch (err) { /* synthetic */ } }
      var wx = dx / cam.z, wy = dy / cam.z;
      if (arm.kind === 'card') {
        // stays inside its zone: never left of / above the zone's padding, the zone box grows instead
        cur.rel[arm.key] = { x: lim(Math.max(16, arm.ox + wx)), y: lim(Math.max(56, arm.oy + wy)) };
        savedPos[arm.key] = cur.rel[arm.key];
        els.cards[arm.key].classList.add('dragging');
      } else {
        cur.zpos[arm.key] = { x: lim(arm.ox + wx), y: lim(arm.oy + wy) };
        savedPos['z:' + arm.key] = cur.zpos[arm.key];
      }
      reposition(); return;
    }
    if (!pan || pan.id !== e.pointerId) return;
    var px = e.clientX - pan.sx, py = e.clientY - pan.sy;
    if (!pan.moved && Math.hypot(px, py) < 4) return;
    pan.moved = true; touched = true; view.classList.add('panning'); cam.x = pan.cx + px; cam.y = pan.cy + py; apply();
  });
  function up(e) {
    delete pointers[e.pointerId]; pinch = null;
    if (arm && arm.id === e.pointerId) {
      view.classList.remove('panning');
      if (arm.moved) { savePos(); var c = els.cards[arm.key]; if (c) c.classList.remove('dragging'); }
      else if (arm.kind === 'card') select(arm.key);
      else select(null);
      arm = null; return;
    }
    if (!pan || pan.id !== e.pointerId) return;
    view.classList.remove('panning');
    if (!pan.moved) select(null);
    pan = null;
  }
  view.addEventListener('pointerup', up); view.addEventListener('pointercancel', up);
  view.addEventListener('auxclick', function (e) { if (e.button === 1) e.preventDefault(); });
  view.addEventListener('wheel', function (e) {
    e.preventDefault(); touched = true;
    if (e.ctrlKey || e.metaKey) {
      var r = view.getBoundingClientRect();
      zoomAt(e.clientX - r.left, e.clientY - r.top, cam.z * Math.exp(-e.deltaY * 0.01));
    } else { cam.x -= e.shiftKey && !e.deltaX ? e.deltaY : e.deltaX; cam.y -= e.shiftKey && !e.deltaX ? 0 : e.deltaY; apply(); }
  }, { passive: false });
  world.addEventListener('mouseover', function (e) {
    var c = e.target.closest && e.target.closest('.card'); var id = c ? c.dataset.id : null;
    if (id !== hovered) { hovered = id; drawEdges(); }
  });
  world.addEventListener('mouseleave', function () { hovered = null; drawEdges(); });
  window.addEventListener('keydown', function (e) {
    if (e.key === 'Escape') { select(null); return; }
    if (!(e.ctrlKey || e.metaKey) || e.altKey) return;
    if (e.key === '+' || e.key === '=') { e.preventDefault(); zoomBy(1.2); }
    else if (e.key === '-' || e.key === '_') { e.preventDefault(); zoomBy(1 / 1.2); }
    else if (e.key === '0') { e.preventDefault(); zoomAt(view.clientWidth / 2, view.clientHeight / 2, 1); }
  });
  function setLinks(on) {
    linksOn = on; root.classList.toggle('nolinks', !on);
    var b = root.querySelector('[data-z="links"]'); if (b) b.classList.toggle('on', on);
    try { localStorage.setItem(linksKey, on ? '1' : '0'); } catch (e) { /* private mode */ }
  }
  root.querySelectorAll('[data-z]').forEach(function (b) {
    b.addEventListener('click', function () {
      var k = b.dataset.z;
      if (k === 'in') zoomBy(1.2); else if (k === 'out') zoomBy(1 / 1.2);
      else if (k === 'reset') zoomAt(view.clientWidth / 2, view.clientHeight / 2, 1);
      else if (k === 'fit') fit(MIN_Z); else if (k === 'home') home(); else if (k === 'refresh') refresh();
      else if (k === 'collapse-all') setAllCollapsed(true); else if (k === 'expand-all') setAllCollapsed(false);
      else if (k === 'v-edge') setMode('edge'); else if (k === 'v-zones') setMode('zones');
      else if (k === 'links') setLinks(!linksOn); else if (k === 'layout') resetLayout();
    });
  });
  var search = document.getElementById('cvq');
  if (search) {
    search.addEventListener('input', function () { query = search.value; applyHighlight(); });
    search.addEventListener('keydown', function (e) { if (e.key === 'Enter') { e.preventDefault(); fitMatches(); } });
  }

  // ---- live ----
  var busy = false;
  function refresh() {
    if (busy || document.visibilityState !== 'visible' || arm) return;
    busy = true;
    fetch('/canvas.json' + location.search, { credentials: 'same-origin', headers: { Accept: 'application/json' } })
      .then(function (r) { return r.ok ? r.json() : Promise.reject(); })
      .then(function (d) {
        data = d; rebuild();
        if (selected) select(nodesById[selected] ? selected : null);
        if (!touched) home();
      })
      .catch(function () { /* keep what is drawn */ })
      .then(function () { busy = false; });
  }
  setInterval(refresh, 30000);
  document.addEventListener('visibilitychange', function () { if (document.visibilityState === 'visible') setTimeout(refresh, 300); });

  // A resize re-packs the zones (their shape follows the board's) unless the person has moved
  // things; the camera is kept unless it would leave the whole board off-screen.
  var resizeTimer;
  window.addEventListener('resize', function () {
    clearTimeout(resizeTimer);
    resizeTimer = setTimeout(function () {
      if (!touched) { if (mode !== 'edge') relayout(); reposition(); home(); } else if (offscreen()) home();
    }, 150);
  });

  try { mode = new URLSearchParams(location.search).get('view') || localStorage.getItem(modeKey) || 'edge'; } catch (e) { /* default */ }
  if (mode !== 'zones') mode = 'edge';
  storeKey = storeBase + (mode === 'edge' ? ':edge2' : '');
  root.querySelectorAll('[data-z^="v-"]').forEach(function (b) { b.classList.toggle('on', b.dataset.z === 'v-' + mode); });
  savedPos = loadPos();
  try { linksOn = localStorage.getItem(linksKey) !== '0'; } catch (e) { /* default on */ }
  setLinks(linksOn);
  rebuild();
  if (loadCam() && !offscreen()) { touched = true; apply(); } else home();
  window.addEventListener('pagehide', function () { save(); try { localStorage.setItem(posKey, JSON.stringify(savedPos)); } catch (e) { /* private mode */ } });
})();
