// SPDX-License-Identifier: FSL-1.1-ALv2
// The Edge view's layout (src/admin/topology-layout.js) on synthetic data at the size of a real board: 70 customers,
// about 300 nodes, one customer with 45 projects, services, linked and unlinked databases. Run by
// `cargo test -p api --test layout_js`, or by hand: `node --test crates/api/tests/js/`.
'use strict';
const test = require('node:test');
const assert = require('node:assert/strict');
const L = require('../../src/admin/topology-layout.js');

// A tiny deterministic generator: the test must not depend on Math.random either.
function rng(seed) { let s = seed; return () => (s = (s * 1664525 + 1013904223) % 4294967296) / 4294967296; }

function board(withServices, customers = 70) {
  const r = rng(11), clusters = [], links = [];
  const SERVICES = ['Storefront', 'Blog', 'Internal API', 'Staging', 'Docs', 'Portal'];
  const sizes = [1, 1, 1, 2, 2, 2, 3, 3, 3, 3, 4, 4, 5, 5, 6, 8];
  const mk = (id, name, lane, items) => ({ id, name, lane, unk: false, items });
  ['DeployVera', 'Coolify', 'Sunucu yardımcıları'].forEach((g) => {
    const items = [];
    for (let j = 0; j < 6; j++) items.push({ id: g + j, type: j < 5 ? 'container' : 'database', name: g + '-' + j });
    clusters.push(mk('plat:' + g, g, true, items));
  });
  for (let ci = 0; ci < customers; ci++) {
    const n = ci === 3 ? 45 : sizes[Math.floor(r() * sizes.length)], items = [], apps = [];
    const svcs = withServices && ci % 5 !== 2 ? (ci === 3 ? ['Docs'] : SERVICES.slice(ci % 3, ci % 3 + 1 + (ci % 2))) : [null];
    for (let j = 0; j < n; j++) {
      const big = n > 20, isDb = big ? j >= n - 5 : j % 3 === 2;
      const sv = big ? svcs[0] : svcs[j % svcs.length];
      const node = { id: 'u' + ci + '-' + j, type: isDb ? 'database' : 'application', name: (isDb ? 'db-' : 'app-') + ci + '-' + j, service: sv };
      if (sv && ci % 7 === 0 && j === 0) delete node.service; // a few without a service next to services
      items.push(node);
      if (!isDb) apps.push(node);
      else {
        const mine = apps.filter((a) => a.service === node.service);
        if (mine.length && r() < 0.7) {
          links.push({ id: mine[mine.length - 1].id + '>' + node.id, source: mine[mine.length - 1].id, target: node.id });
          if (mine.length > 1 && r() < 0.3) links.push({ id: mine[mine.length - 2].id + '>' + node.id, source: mine[mine.length - 2].id, target: node.id });
        }
      }
    }
    clusters.push(mk('cust:c' + ci, 'customer-' + String(ci + 1).padStart(3, '0'), false, items));
  }
  return { clusters, links };
}

const inside = (p, b, pad = 0) => p.x >= b.x - pad && p.y >= b.y - pad && p.x + p.w <= b.x + b.w + pad && p.y + p.h <= b.y + b.h + pad;
const overlap = (a, b) => a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h;
function routesOf(res) {
  const all = [];
  Object.keys(res.routes).forEach((id) => all.push({ id: 's:' + id, to: id, pts: L.sample(res.routes[id].segs, 60) }));
  res.links.forEach((l) => all.push({ id: l.id, ends: [l.source, l.target], pts: L.sample(l.segs, 40) }));
  return all;
}

const withSvc = board(true), plain = board(false);
const resSvc = L.compute(withSvc.clusters, withSvc.links, true);
const resPlain = L.compute(plain.clusters, plain.links, true);

test('about 300 nodes, 70 customers, one with 45 projects: sizes the test is about', () => {
  const n = withSvc.clusters.reduce((s, c) => s + c.items.length, 0);
  assert.ok(n >= 220 && withSvc.clusters.length === 73, 'nodes ' + n);
  assert.ok(withSvc.clusters.some((c) => c.items.length === 45));
});

test('the same data gives the same picture', () => {
  const again = L.compute(board(true).clusters, board(true).links, true);
  assert.deepEqual(JSON.stringify(again), JSON.stringify(resSvc));
});

test('frames never overlap and no frame is taller than twice its width', () => {
  [resSvc, resPlain].forEach((res) => {
    const ids = Object.keys(res.frames);
    ids.forEach((a, i) => {
      const f = res.frames[a];
      assert.ok(f.h <= 2 * f.w + 1e-6, a + ' is ' + Math.round(f.h) + ' x ' + Math.round(f.w));
      for (let j = i + 1; j < ids.length; j++) assert.ok(!overlap(f, res.frames[ids[j]]), a + ' overlaps ' + ids[j]);
    });
  });
  const wide = withSvc.clusters.find((c) => c.items.length === 45), f = resSvc.frames[wide.id];
  assert.ok(f.h < 1100 && f.w > 600, 'the 45 projects wrapped into columns: ' + Math.round(f.w) + ' x ' + Math.round(f.h));
});

test('every card sits inside its cluster frame and no two cards overlap', () => {
  [resSvc, resPlain].forEach((res, k) => {
    const src = k ? plain : withSvc, seen = [];
    src.clusters.forEach((c) => {
      const f = res.frames[c.id];
      [c.id].concat(c.items.map((n) => n.id)).forEach((id) => {
        assert.ok(res.cards[id] && inside(res.cards[id], f), id + ' outside its frame');
        seen.push(res.cards[id]);
      });
    });
    seen.push(res.hub);
    for (let i = 0; i < seen.length; i++) for (let j = i + 1; j < seen.length; j++) assert.ok(!overlap(seen[i], seen[j]), 'cards overlap');
  });
});

test('no link runs over a card, on either board', () => {
  [resSvc, resPlain].forEach((res) => {
    const rects = Object.keys(res.cards).map((id) => Object.assign({ id }, res.cards[id])).concat([Object.assign({ id: 'hub' }, res.hub)]);
    let n = 0;
    routesOf(res).forEach((rt) => {
      rects.forEach((c) => {
        if (c.id === 'hub' || (rt.ends && rt.ends.includes(c.id)) || rt.to === c.id) return;
        for (let i = 1; i < rt.pts.length; i++) {
          const [x0, y0] = rt.pts[i - 1], [x1, y1] = rt.pts[i];
          assert.ok(!(Math.max(x0, x1) > c.x + 1 && Math.min(x0, x1) < c.x + c.w - 1 && Math.max(y0, y1) > c.y + 1 && Math.min(y0, y1) < c.y + c.h - 1), rt.id + ' runs over ' + c.id);
        }
      });
      n++;
    });
    assert.ok(n > 100, 'routes checked: ' + n);
  });
});

test('no two links lie on top of each other (they may cross)', () => {
  [resSvc, resPlain].forEach((res) => {
    const routes = routesOf(res).map((rt) => ({ id: rt.id, pts: rt.pts }));
    // spatial hash of 4 px cells; two routes sharing more than a few neighbouring samples run together
    const cell = new Map();
    routes.forEach((rt, k) => {
      const dense = [];
      for (let i = 1; i < rt.pts.length; i++) {
        const [x0, y0] = rt.pts[i - 1], [x1, y1] = rt.pts[i], steps = Math.max(1, Math.ceil(Math.hypot(x1 - x0, y1 - y0) / 2));
        for (let s = 0; s <= steps; s++) dense.push([x0 + (x1 - x0) * s / steps, y0 + (y1 - y0) * s / steps]);
      }
      dense.forEach((p) => {
        const key = Math.round(p[0] / 4) + ':' + Math.round(p[1] / 4);
        if (!cell.has(key)) cell.set(key, new Map());
        cell.get(key).set(k, (cell.get(key).get(k) || 0) + 1);
      });
    });
    const together = new Map();
    cell.forEach((m) => {
      const ks = [...m.keys()];
      for (let a = 0; a < ks.length; a++) for (let b = a + 1; b < ks.length; b++) together.set(ks[a] + ',' + ks[b], (together.get(ks[a] + ',' + ks[b]) || 0) + 1);
    });
    together.forEach((count, pair) => {
      const [a, b] = pair.split(',').map(Number);
      // a crossing shares a cell or two; running together shares dozens
      assert.ok(count <= 6, routes[a].id + ' and ' + routes[b].id + ' run together over ' + count + ' cells');
    });
  });
});

test('links leave and enter horizontally', () => {
  const h = (p, q) => Math.abs(p[1] - q[1]) < 1e-6;
  Object.keys(resSvc.routes).forEach((id) => {
    const segs = resSvc.routes[id].segs, first = segs[0], last = segs[segs.length - 1];
    assert.ok(h(first.p[0], first.p[1]), id + ' leaves the hub sideways');
    const end = last.k === 'C' ? [last.p[2], last.p[3]] : last.p;
    assert.ok(h(end[0], end[1]), id + ' enters its customer card sideways');
  });
  resSvc.links.forEach((l) => {
    const s = l.segs[0];
    if (s.k === 'C' && Math.abs(s.p[0][0] - s.p[3][0]) > 1) { assert.ok(h(s.p[0], s.p[1]) && h(s.p[2], s.p[3]), l.id); }
  });
});

test('services: one labelled block per service holding its projects and databases, links stay inside', () => {
  const boxes = resSvc.boxes.filter((b) => b.cls === 'cvsvc');
  let checked = 0;
  withSvc.clusters.forEach((c) => {
    if (c.lane) return;
    const label = (n) => (n.service ? n.service : L.NO_SERVICE), any = c.items.some((n) => n.service);
    const mine = boxes.filter((b) => inside(b, resSvc.frames[c.id]) && overlap(b, resSvc.frames[c.id]));
    if (!any) { assert.equal(mine.length, 0, c.name + ' has no service: no service block'); return; }
    const labels = [...new Set(c.items.map(label))];
    assert.deepEqual(mine.map((b) => b.label).sort(), labels.slice().sort(), c.name);
    c.items.forEach((n) => {
      const box = mine.find((b) => b.label === label(n)), others = mine.filter((b) => b !== box);
      assert.ok(inside(resSvc.cards[n.id], box), n.name + ' is in its service block');
      others.forEach((o) => assert.ok(!overlap(resSvc.cards[n.id], o), n.name + ' is not in another block'));
      checked++;
    });
  });
  assert.ok(checked > 100, 'checked ' + checked);
  resSvc.links.forEach((l) => {
    const a = resSvc.cards[l.source], b = resSvc.cards[l.target];
    const box = boxes.find((x) => inside(a, x));
    if (box) assert.ok(inside(b, box), l.id + ' leaves its service block');
  });
  assert.ok(boxes.some((b) => b.label === L.NO_SERVICE), 'what has no service sits in a block of its own');
});

test('without any service field nothing is grouped and the labels are the plain ones', () => {
  assert.equal(resPlain.boxes.filter((b) => b.cls === 'cvsvc').length, 0);
  assert.ok(resPlain.boxes.some((b) => b.label === 'Projeler') && resPlain.boxes.some((b) => b.label === 'Veritabanları'));
});

test('the board comes out wide rather than a tall strip', () => {
  const b = resSvc.bounds, ratio = b.w / b.h;
  assert.ok(ratio > 1.2 && ratio < 2.4, 'aspect ' + ratio.toFixed(2));
  assert.ok(resSvc.K >= 2, 'several clusters per row and side');
});

test('a filtered board (no hub) is plain rows without routes', () => {
  const res = L.compute(withSvc.clusters.slice(3, 9), withSvc.links, false);
  assert.equal(res.hub, null);
  assert.equal(Object.keys(res.routes).length, 0);
  assert.ok(Object.keys(res.frames).length === 6);
});

test('a collapsed customer is just its card', () => {
  const one = [{ id: 'x', name: 'x', lane: false, unk: false, items: [] }];
  const res = L.compute(one, [], true);
  assert.ok(res.cards.x && res.frames.x.h < 100);
});
