// The Host board's camera, the same way the Canvas page moves: the content is one element moved
// with translate and scale. Left-drag on empty space (4 px threshold) and middle-drag pan, the
// wheel / a trackpad pans both axes (shift + wheel is horizontal), ctrl/cmd + wheel and pinch zoom
// around the cursor, the buttons and + - 0 keys step it. The content is laid out `width / zoom`
// wide, so zooming out shows more columns instead of just smaller ones. The camera is kept per
// page in localStorage, so the 5 s live reload does not lose it.
(function () {
  var board = document.querySelector('.board');
  var ctl = document.querySelector('.zoomctl');
  if (!board || !ctl || !board.firstElementChild) return;
  var inner = board.firstElementChild;
  var MIN = 0.25, MAX = 2, MARGIN = 40;
  var key = 'engine-host-view:' + location.pathname;
  var label = ctl.querySelector('.zv');
  var cam = { x: 0, y: 0, z: 1 };
  board.classList.add('cam');

  function clampZ(z) { return Math.min(MAX, Math.max(MIN, z)); }
  function clampPan() {
    // Some of the content always stays in view, so it cannot be lost off-screen.
    var w = inner.offsetWidth * cam.z, h = inner.offsetHeight * cam.z;
    cam.x = Math.min(board.clientWidth - MARGIN, Math.max(MARGIN - w, cam.x));
    cam.y = Math.min(board.clientHeight - MARGIN, Math.max(MARGIN - h, cam.y));
  }
  function apply(save) {
    inner.style.width = board.clientWidth / cam.z + 'px';
    clampPan();
    inner.style.transform = 'translate(' + cam.x + 'px,' + cam.y + 'px) scale(' + cam.z + ')';
    board.style.backgroundPosition = cam.x + 'px ' + cam.y + 'px';
    board.style.backgroundSize = 22 * cam.z + 'px ' + 22 * cam.z + 'px';
    label.textContent = Math.round(cam.z * 100) + '%';
    if (save !== false) {
      clearTimeout(apply.t);
      apply.t = setTimeout(function () { try { localStorage.setItem(key, JSON.stringify(cam)); } catch (e) {} }, 300);
    }
  }
  function zoomAt(px, py, z) {
    z = clampZ(z);
    var wx = (px - cam.x) / cam.z, wy = (py - cam.y) / cam.z;
    cam.z = z;
    inner.style.width = board.clientWidth / z + 'px'; // the columns reflow before the anchor is read
    cam.x = px - wx * z; cam.y = py - wy * z;
    apply();
  }
  function zoomBy(f) { zoomAt(board.clientWidth / 2, board.clientHeight / 2, cam.z * f); }
  function fit() {
    var z = 1;
    for (; z > MIN; z -= 0.05) {
      inner.style.width = board.clientWidth / z + 'px';
      if (inner.offsetHeight * z <= board.clientHeight) break;
    }
    cam.z = clampZ(z); cam.x = 0; cam.y = 0; apply();
  }

  ctl.hidden = false;
  ctl.addEventListener('click', function (e) {
    var b = e.target.closest('button');
    if (!b) return;
    var k = b.getAttribute('data-z');
    if (k === 'in') zoomBy(1.2); else if (k === 'out') zoomBy(1 / 1.2);
    else if (k === 'reset') zoomAt(board.clientWidth / 2, board.clientHeight / 2, 1); else if (k === 'fit') fit();
  });
  board.addEventListener('wheel', function (e) {
    e.preventDefault();
    if (e.ctrlKey || e.metaKey) {
      var r = board.getBoundingClientRect();
      zoomAt(e.clientX - r.left, e.clientY - r.top, cam.z * Math.exp(-e.deltaY * 0.01));
      return;
    }
    var dx = e.deltaX, dy = e.deltaY;
    if (e.shiftKey && dx === 0) { dx = dy; dy = 0; }
    cam.x -= dx; cam.y -= dy; apply();
  }, { passive: false });
  document.addEventListener('keydown', function (e) {
    if (e.altKey) return;
    var t = e.target;
    if (t && (/^(INPUT|TEXTAREA|SELECT)$/.test(t.tagName) || t.isContentEditable)) return;
    if (e.key === '+' || e.key === '=') { e.preventDefault(); zoomBy(1.2); }
    else if (e.key === '-' || e.key === '_') { e.preventDefault(); zoomBy(1 / 1.2); }
    else if (e.key === '0') { e.preventDefault(); zoomAt(board.clientWidth / 2, board.clientHeight / 2, 1); }
  });

  var pointers = {}, pan = null, pinch = null;
  board.addEventListener('pointerdown', function (e) {
    pointers[e.pointerId] = { x: e.clientX, y: e.clientY };
    var ids = Object.keys(pointers);
    if (ids.length === 2) {
      var a = pointers[ids[0]], b = pointers[ids[1]];
      pinch = { d: Math.hypot(a.x - b.x, a.y - b.y), z: cam.z }; pan = null; return;
    }
    var middle = e.button === 1;
    if (!middle && (e.button !== 0 || e.target.closest('a, button, input, select, textarea'))) return;
    pan = { id: e.pointerId, sx: e.clientX, sy: e.clientY, cx: cam.x, cy: cam.y, moved: false };
    if (middle) e.preventDefault();
    try { board.setPointerCapture(e.pointerId); } catch (err) { /* synthetic event */ }
  });
  board.addEventListener('pointermove', function (e) {
    if (pointers[e.pointerId]) pointers[e.pointerId] = { x: e.clientX, y: e.clientY };
    var ids = Object.keys(pointers);
    if (pinch && ids.length === 2) {
      var a = pointers[ids[0]], b = pointers[ids[1]], r = board.getBoundingClientRect();
      zoomAt((a.x + b.x) / 2 - r.left, (a.y + b.y) / 2 - r.top, pinch.z * Math.hypot(a.x - b.x, a.y - b.y) / pinch.d);
      return;
    }
    if (!pan || pan.id !== e.pointerId) return;
    var dx = e.clientX - pan.sx, dy = e.clientY - pan.sy;
    if (!pan.moved && Math.hypot(dx, dy) < 4) return;
    pan.moved = true; board.classList.add('drag');
    cam.x = pan.cx + dx; cam.y = pan.cy + dy; apply();
  });
  function up(e) {
    delete pointers[e.pointerId]; pinch = null;
    if (pan && pan.id === e.pointerId) { pan = null; board.classList.remove('drag'); }
  }
  board.addEventListener('pointerup', up);
  board.addEventListener('pointercancel', up);
  board.addEventListener('auxclick', function (e) { if (e.button === 1) e.preventDefault(); });

  var timer;
  window.addEventListener('resize', function () { clearTimeout(timer); timer = setTimeout(function () { apply(false); }, 150); });
  var saved = null;
  try { saved = JSON.parse(localStorage.getItem(key)); } catch (e) {}
  if (saved && isFinite(saved.x) && isFinite(saved.y) && saved.z >= MIN && saved.z <= MAX) {
    cam = saved; apply(false);
  } else {
    apply(false);
  }
})();

// Host page: search filter and a 5 s poll of /host.json (same origin, same session).
(function () {
  var board = document.querySelector('.board[data-live]');
  if (!board) return;
  var input = document.getElementById('q');
  function reload() { location.reload(); }
  function filter() {
    var term = (input ? input.value : '').trim().toLowerCase();
    board.querySelectorAll('.ct').forEach(function (card) {
      card.hidden = term !== '' && (card.getAttribute('data-q') || '').indexOf(term) === -1;
    });
  }
  if (input) input.addEventListener('input', filter);
  var age = document.getElementById('host-age');
  function paint(data) {
    var seen = {};
    data.containers.forEach(function (c) {
      seen[c.id] = true;
      var card = board.querySelector('.ct[data-id="' + c.id + '"]');
      if (!card) { reload(); return; }
      var pill = card.querySelector('.js-state');
      pill.className = 'pill js-state ' + c.class;
      pill.textContent = c.label;
      card.querySelector('.js-stats').textContent = c.stats;
    });
    board.querySelectorAll('.ct').forEach(function (card) {
      if (!seen[card.getAttribute('data-id')]) reload();
    });
    if (age) {
      var p = age.firstElementChild;
      if (p) {
        p.className = 'pill ' + (data.stale ? 'bad' : 'ok');
        var ago = Math.round(data.age) + ' sn önce toplandı';
        p.textContent = data.age === null ? 'henüz anlık görüntü yok' : (data.stale ? 'eski veri: ' : '') + ago;
      }
    }
  }
  function poll() {
    fetch('/host.json', { credentials: 'same-origin', cache: 'no-store' })
      .then(function (r) { return r.ok ? r.json() : null; })
      .then(function (data) { if (data) paint(data); })
      .catch(function () {});
  }
  setInterval(poll, 5000);
})();
