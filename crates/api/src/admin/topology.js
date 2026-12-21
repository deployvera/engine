// SPDX-License-Identifier: AGPL-3.0-only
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

  var CARD_W = 260, STRIDE = 308, GAP = 24, ZONE_GAP = 72, GROUP_GAP = 32, PER_ROW = 3, MAX_Z = 2, MIN_Z = 0.25;
  var data = JSON.parse(dataEl.textContent);
  var cam = { x: 40, y: 40, z: 1 };
  var storeKey = 'engine-canvas-view:' + location.pathname;
  var selected = null, hovered = null, query = '';
  var rects = {}, nodesById = {}, edgeEls = [];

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
  function label(status) {
    var p = (status || '').split(':');
    var w = p[0] ? p[0].charAt(0).toUpperCase() + p[0].slice(1) : 'Unknown';
    return p[1] ? w + ' (' + p[1] + ')' : w;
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
    var pos = {}, y = 0, maxX = 0;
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
      var cols = {};
      comp.forEach(function (n) { (cols[level[n.id]] = cols[level[n.id]] || []).push(n); });
      var compH = 0;
      Object.keys(cols).forEach(function (lv) {
        var cy = y;
        cols[lv].forEach(function (n) {
          pos[n.id] = { x: lv * STRIDE, y: cy };
          cy += n.h + GAP;
          maxX = Math.max(maxX, lv * STRIDE + CARD_W);
        });
        compH = Math.max(compH, cy - y);
      });
      y += compH;
    });
    var flat = [].concat.apply([], singles).sort(function (a, b) {
      return (ORDER[a.type] || 0) - (ORDER[b.type] || 0) || a.name.localeCompare(b.name);
    });
    for (i = 0; i < flat.length; i += PER_ROW) {
      var row = flat.slice(i, i + PER_ROW), rh = 0;
      row.forEach(function (n, j) {
        pos[n.id] = { x: j * STRIDE, y: y };
        rh = Math.max(rh, n.h);
        maxX = Math.max(maxX, j * STRIDE + CARD_W);
      });
      y += rh + GAP;
    }
    return { pos: pos, w: maxX, h: Math.max(0, y - GAP) };
  }
  function layout() {
    var byZone = {};
    data.nodes.forEach(function (n) { n.h = cardHeight(n); (byZone[n.zone] = byZone[n.zone] || []).push(n); });
    var zy = 0, out = { zones: [], groups: [], cards: {}, w: 0, h: 0 };
    data.zones.forEach(function (z) {
      var nodes = byZone[z.id] || [];
      if (!nodes.length) return;
      var groups = {};
      nodes.forEach(function (n) { (groups[n.context || ''] = groups[n.context || ''] || []).push(n); });
      var names = Object.keys(groups).sort();
      var x = 16, rowTop = 56, rowH = 0, col = 0, zoneW = 0, last = 0;
      names.forEach(function (g) {
        var lay = layoutGroup(groups[g], data.links);
        var gw = lay.w + 32, gh = lay.h + 64;
        if (col === PER_ROW) { x = 16; rowTop += rowH + GROUP_GAP; rowH = 0; col = 0; }
        out.groups.push({ name: g, x: x, y: zy + rowTop, w: gw, h: gh });
        groups[g].forEach(function (n) {
          out.cards[n.id] = { x: x + 16 + lay.pos[n.id].x, y: zy + rowTop + 48 + lay.pos[n.id].y, w: CARD_W, h: n.h };
        });
        x += gw + GROUP_GAP; rowH = Math.max(rowH, gh); col++;
        zoneW = Math.max(zoneW, x - GROUP_GAP + 16); last = rowTop + rowH;
      });
      var zh = last + 16;
      out.zones.push({ z: z, x: 0, y: zy, w: Math.max(zoneW, 512), h: zh });
      zy += zh + ZONE_GAP; out.w = Math.max(out.w, zoneW);
    });
    out.h = Math.max(0, zy - ZONE_GAP);
    return out;
  }

  // ---- drawing ----
  function dot(status) { return el('span', 'dot ' + tone(status)); }
  function card(n, box) {
    var c = el('div', 'card ' + n.type);
    c.dataset.id = n.id; c.tabIndex = 0; c.setAttribute('role', 'button');
    c.style.left = box.x + 'px'; c.style.top = box.y + 'px'; c.style.width = box.w + 'px';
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
      c.appendChild(el('div', 'meta', [n.owner, n.req != null ? n.req + ' req / 24h' : ''].filter(Boolean).join(' · ')));
    }
    if (n.children && n.children.length) {
      var ul = el('ul', 'kids');
      n.children.slice(0, 5).forEach(function (k) {
        var li = el('li'); li.appendChild(dot(k.status)); li.appendChild(el('span', 'mono', k.name)); ul.appendChild(li);
      });
      if (n.children.length > 5) ul.appendChild(el('li', 'meta', '+' + (n.children.length - 5) + ' more'));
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
  var NS = 'http://www.w3.org/2000/svg';
  function render() {
    while (world.firstChild) world.removeChild(world.firstChild);
    nodesById = {}; edgeEls = [];
    data.nodes.forEach(function (n) { nodesById[n.id] = n; });
    var L = layout();
    rects = L.cards;
    var svg = document.createElementNS(NS, 'svg');
    svg.setAttribute('width', 1); svg.setAttribute('height', 1); svg.setAttribute('class', 'edges');
    world.appendChild(svg);
    L.zones.forEach(function (zb) {
      var d = el('div', 'zone'); d.style.cssText = 'left:' + zb.x + 'px;top:' + zb.y + 'px;width:' + zb.w + 'px;height:' + zb.h + 'px';
      var hd = el('div', 'zh');
      var nm = zb.z.link ? el('a', 'zn', zb.z.name) : el('span', 'zn', zb.z.name);
      if (zb.z.link) nm.href = zb.z.link;
      hd.appendChild(nm); hd.appendChild(el('span', 'meta', zb.z.sub || ''));
      var counts = {};
      data.nodes.forEach(function (n) { if (n.zone === zb.z.id && n.type !== 'edge') counts[tone(n.status)] = (counts[tone(n.status)] || 0) + 1; });
      var cs = el('span', 'zc');
      ['ok', 'busy', 'warn', 'bad', 'idle'].forEach(function (k) { if (counts[k]) { cs.appendChild(el('span', 'dot ' + k)); cs.appendChild(document.createTextNode(counts[k] + ' ')); } });
      hd.appendChild(cs); d.appendChild(hd); world.appendChild(d);
    });
    L.groups.forEach(function (g) {
      if (!g.name) return;
      var d = el('div', 'grp'); d.style.cssText = 'left:' + g.x + 'px;top:' + g.y + 'px;width:' + g.w + 'px;height:' + g.h + 'px';
      d.appendChild(el('div', 'gh', g.name)); world.appendChild(d);
    });
    data.links.forEach(function (l) {
      var a = rects[l.source], b = rects[l.target];
      if (!a || !b) return;
      var p = document.createElementNS(NS, 'path');
      p.setAttribute('d', edgePath(a, b)); p.setAttribute('class', 'edge' + (l.lazy ? ' lazy' : ''));
      svg.appendChild(p); edgeEls.push({ p: p, l: l });
    });
    data.nodes.forEach(function (n) {
      if (!rects[n.id]) return;
      var c = card(n, rects[n.id]);
      if (selected === n.id) c.classList.add('sel');
      world.appendChild(c);
    });
    // measured heights differ a little from the computed ones: relayout once with them.
    var changed = false;
    world.querySelectorAll('.card').forEach(function (c) {
      var n = nodesById[c.dataset.id];
      if (n && Math.abs(c.offsetHeight - n.h) > 2) { measured[n.id] = c.offsetHeight; changed = true; }
    });
    world.__bounds = { w: L.w, h: L.h };
    if (changed && !render.again) { render.again = true; render(); render.again = false; return; }
    applyHighlight(); drawEdges();
  }
  function related(id) { return function (l) { return l.source === id || l.target === id; }; }
  function drawEdges() {
    var focus = hovered || selected;
    edgeEls.forEach(function (e) {
      var rel = focus && related(focus)(e.l);
      e.p.classList.toggle('hot', !!rel);
      e.p.classList.toggle('fade', !!focus && !rel);
      e.p.classList.toggle('show', !!rel && e.l.lazy);
    });
  }
  function applyHighlight() {
    var q = query.trim().toLowerCase();
    world.querySelectorAll('.card').forEach(function (c) {
      var n = nodesById[c.dataset.id];
      var hay = (n.name + ' ' + (n.urls || []).join(' ') + ' ' + (n.owner || '') + ' ' + (n.subtitle || '') + ' ' + (n.context || '')).toLowerCase();
      c.classList.toggle('dim', !!q && hay.indexOf(q) < 0);
    });
  }

  // ---- camera ----
  function apply() {
    world.style.transform = 'translate(' + cam.x + 'px,' + cam.y + 'px) scale(' + cam.z + ')';
    view.style.setProperty('--dot', (20 * cam.z) + 'px');
    view.style.setProperty('--dx', cam.x + 'px'); view.style.setProperty('--dy', cam.y + 'px');
    if (zoomLabel) zoomLabel.textContent = Math.round(cam.z * 100) + '%';
    clearTimeout(apply.t); apply.t = setTimeout(save, 300);
  }
  function save() { try { localStorage.setItem(storeKey, JSON.stringify(cam)); } catch (e) { /* private mode */ } }
  function clamp(z) { return Math.min(MAX_Z, Math.max(MIN_Z, z)); }
  function zoomAt(px, py, z) {
    z = clamp(z);
    cam.x = px - (px - cam.x) * (z / cam.z); cam.y = py - (py - cam.y) * (z / cam.z); cam.z = z; apply();
  }
  function zoomBy(f) { zoomAt(view.clientWidth / 2, view.clientHeight / 2, cam.z * f); }
  function fitTo(box, min) {
    var pad = 48, w = view.clientWidth - 2 * pad, h = view.clientHeight - 2 * pad;
    if (box.w <= 0 || box.h <= 0) return;
    var z = Math.min(1.1, Math.max(min, Math.min(w / box.w, h / box.h)));
    cam.z = z;
    cam.x = box.w * z <= w ? pad + (w - box.w * z) / 2 - box.x * z : pad - box.x * z;
    cam.y = box.h * z <= h ? pad + (h - box.h * z) / 2 - box.y * z : pad - box.y * z;
    apply();
  }
  function fit(min) { var b = world.__bounds || { w: 0, h: 0 }; fitTo({ x: 0, y: 0, w: b.w, h: b.h }, min); }
  function fitMatches() {
    var q = query.trim().toLowerCase(); if (!q) return fit(0.25);
    var x0 = 1e9, y0 = 1e9, x1 = -1e9, y1 = -1e9, any = false;
    world.querySelectorAll('.card:not(.dim)').forEach(function (c) {
      var r = rects[c.dataset.id]; if (!r) return; any = true;
      x0 = Math.min(x0, r.x); y0 = Math.min(y0, r.y); x1 = Math.max(x1, r.x + r.w); y1 = Math.max(y1, r.y + r.h);
    });
    if (any) fitTo({ x: x0, y: y0, w: x1 - x0, h: y1 - y0 }, 0.25);
  }
  function loadCam() {
    try {
      var v = JSON.parse(localStorage.getItem(storeKey));
      if (v && isFinite(v.x) && isFinite(v.y) && v.z >= MIN_Z && v.z <= MAX_Z) { cam = v; return true; }
    } catch (e) { /* none saved */ }
    return false;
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
    var x = el('button', 'px', '×'); x.type = 'button'; x.setAttribute('aria-label', 'Close'); x.onclick = function () { select(null); };
    h.appendChild(x); panel.appendChild(h);
    var s = el('div', 'pr'); s.appendChild(el('span', 'meta', n.type)); s.appendChild(dot(n.status)); s.appendChild(el('span', '', label(n.status))); panel.appendChild(s);
    row(panel, 'Details', n.subtitle); row(panel, 'Group', n.context); row(panel, 'Owner', n.owner);
    row(panel, 'Requests 24h', n.req); row(panel, 'Requests 7d', n.req7); row(panel, '5xx 24h', n.err);
    (n.urls || []).forEach(function (u) {
      var a = el('a', 'mono', u.replace(/^https?:\/\//, ''));
      if (/^https?:\/\//.test(u)) { a.href = u; a.target = '_blank'; a.rel = 'noopener noreferrer'; }
      var r = el('div', 'pr'); r.appendChild(el('span', 'meta', 'Domain')); r.appendChild(a); panel.appendChild(r);
    });
    if (n.children && n.children.length) {
      panel.appendChild(el('div', 'meta', 'Containers'));
      n.children.forEach(function (k) { var r = el('div', 'pr'); r.appendChild(dot(k.status)); r.appendChild(el('span', 'mono', k.name)); panel.appendChild(r); });
    }
    var rel = data.links.filter(related(id));
    if (rel.length) {
      panel.appendChild(el('div', 'meta', 'Links'));
      rel.forEach(function (l) {
        var o = nodesById[l.source === id ? l.target : l.source]; if (!o) return;
        var b = el('button', 'lk', o.name); b.type = 'button'; b.onclick = function () { select(o.id); }; panel.appendChild(b);
      });
    }
    if (n.link) { var open = el('a', 'open', 'Open'); open.href = n.link; panel.appendChild(open); }
  }

  // ---- input ----
  var pointers = {}, pan = null, lastTap = null, pinch = null;
  function inCard(t) { return t.closest && t.closest('.card, .zh, .gh, a, button, input, select'); }
  view.addEventListener('pointerdown', function (e) {
    pointers[e.pointerId] = { x: e.clientX, y: e.clientY };
    var ids = Object.keys(pointers);
    if (ids.length === 2) {
      var a = pointers[ids[0]], b = pointers[ids[1]];
      pinch = { d: Math.hypot(a.x - b.x, a.y - b.y), z: cam.z }; pan = null; return;
    }
    var card = e.target.closest && e.target.closest('.card');
    if (card && !e.target.closest('a')) {
      var t = Date.now();
      if (lastTap && lastTap.id === card.dataset.id && t - lastTap.t < 400 && Math.hypot(e.clientX - lastTap.x, e.clientY - lastTap.y) < 6) {
        var n = nodesById[card.dataset.id]; if (n && n.link) location.assign(n.link);
      }
      lastTap = { id: card.dataset.id, t: t, x: e.clientX, y: e.clientY };
      pan = { id: e.pointerId, sx: e.clientX, sy: e.clientY, cx: cam.x, cy: cam.y, moved: false, card: card.dataset.id, passive: e.button !== 1 };
      if (e.button !== 1) { return; }
    }
    if (e.button === 1 || (e.button === 0 && !inCard(e.target))) {
      pan = { id: e.pointerId, sx: e.clientX, sy: e.clientY, cx: cam.x, cy: cam.y, moved: false };
      if (e.button === 1) e.preventDefault();
      try { view.setPointerCapture(e.pointerId); } catch (err) { /* synthetic event */ }
    }
  });
  view.addEventListener('pointermove', function (e) {
    if (pointers[e.pointerId]) pointers[e.pointerId] = { x: e.clientX, y: e.clientY };
    var ids = Object.keys(pointers);
    if (pinch && ids.length === 2) {
      var a = pointers[ids[0]], b = pointers[ids[1]], r = view.getBoundingClientRect();
      zoomAt((a.x + b.x) / 2 - r.left, (a.y + b.y) / 2 - r.top, pinch.z * Math.hypot(a.x - b.x, a.y - b.y) / pinch.d); return;
    }
    if (!pan || pan.id !== e.pointerId || pan.passive) return;
    var dx = e.clientX - pan.sx, dy = e.clientY - pan.sy;
    if (!pan.moved && Math.hypot(dx, dy) < 4) return;
    pan.moved = true; view.classList.add('panning'); cam.x = pan.cx + dx; cam.y = pan.cy + dy; apply();
  });
  function up(e) {
    delete pointers[e.pointerId]; pinch = null;
    if (!pan || pan.id !== e.pointerId) return;
    view.classList.remove('panning');
    if (!pan.moved) { if (pan.card) select(pan.card); else select(null); }
    pan = null;
  }
  view.addEventListener('pointerup', up); view.addEventListener('pointercancel', up);
  view.addEventListener('auxclick', function (e) { if (e.button === 1) e.preventDefault(); });
  view.addEventListener('wheel', function (e) {
    e.preventDefault();
    if (e.ctrlKey || e.metaKey) {
      var r = view.getBoundingClientRect();
      zoomAt(e.clientX - r.left, e.clientY - r.top, cam.z * Math.exp(-e.deltaY * 0.01));
    } else { cam.x -= e.deltaX; cam.y -= e.deltaY; apply(); }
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
  root.querySelectorAll('[data-z]').forEach(function (b) {
    b.addEventListener('click', function () {
      var k = b.dataset.z;
      if (k === 'in') zoomBy(1.2); else if (k === 'out') zoomBy(1 / 1.2);
      else if (k === 'reset') zoomAt(view.clientWidth / 2, view.clientHeight / 2, 1);
      else if (k === 'fit') fit(0.25); else if (k === 'refresh') refresh();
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
    if (busy || document.visibilityState !== 'visible') return;
    busy = true;
    fetch('/canvas.json' + location.search, { credentials: 'same-origin', headers: { Accept: 'application/json' } })
      .then(function (r) { return r.ok ? r.json() : Promise.reject(); })
      .then(function (d) { data = d; render(); if (selected) select(nodesById[selected] ? selected : null); })
      .catch(function () { /* keep what is drawn */ })
      .then(function () { busy = false; });
  }
  setInterval(refresh, 30000);
  document.addEventListener('visibilitychange', function () { if (document.visibilityState === 'visible') setTimeout(refresh, 300); });

  // A resize keeps the camera unless it would leave the whole board off-screen.
  var resizeTimer;
  window.addEventListener('resize', function () {
    clearTimeout(resizeTimer);
    resizeTimer = setTimeout(function () {
      var b = world.__bounds || { w: 0, h: 0 }, m = 40;
      var off = cam.x + b.w * cam.z < m || cam.y + b.h * cam.z < m || cam.x > view.clientWidth - m || cam.y > view.clientHeight - m;
      if (off) fit(0.6);
    }, 150);
  });

  render();
  if (loadCam()) apply(); else fit(0.6);
  window.addEventListener('pagehide', save);
})();
