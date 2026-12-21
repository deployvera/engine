// Zoom the board like Coolify's canvas: pinch or ctrl/cmd + wheel around the cursor, the buttons,
// and + / - / 0 on the keyboard. CSS `zoom` on the inner content (not a transform), so flowing
// columns reflow and zooming out shows more of them. The level is kept per page in localStorage;
// the scroll position survives the page reloads the live poll sometimes needs.
(function () {
  var board = document.querySelector('.board');
  var ctl = document.querySelector('.zoomctl');
  if (!board || !ctl || !board.firstElementChild) return;
  var inner = board.firstElementChild;
  var MIN = 0.25, MAX = 2, STEP = 0.1;
  var zkey = 'engine-zoom:' + location.pathname, skey = 'engine-scroll:' + location.pathname;
  var label = ctl.querySelector('.zv');
  var z = 1;
  function clamp(v) { return Math.min(MAX, Math.max(MIN, Math.round(v * 1000) / 1000)); }
  function save() { try { localStorage.setItem(zkey, String(z)); } catch (e) {} }
  function apply(next, cx, cy) {
    next = clamp(next);
    if (next === z) return;
    // The point of the content under (cx, cy) stays under it.
    var px = (board.scrollLeft + cx) / z, py = (board.scrollTop + cy) / z;
    z = next;
    inner.style.zoom = String(z);
    board.scrollLeft = px * z - cx;
    board.scrollTop = py * z - cy;
    label.textContent = Math.round(z * 100) + '%';
    save();
  }
  function center() { return [board.clientWidth / 2, board.clientHeight / 2]; }
  function by(delta) { var c = center(); apply(Math.round((z + delta) * 10) / 10, c[0], c[1]); }
  function fit() {
    var f = 1;
    for (; f > MIN; f -= 0.05) {
      inner.style.zoom = String(f);
      if (board.scrollWidth <= board.clientWidth + 1 && board.scrollHeight <= board.clientHeight + 1) break;
    }
    inner.style.zoom = String(z);
    var c = center();
    apply(Math.max(MIN, f), c[0], c[1]);
    board.scrollLeft = 0; board.scrollTop = 0;
  }
  ctl.hidden = false;
  ctl.addEventListener('click', function (e) {
    var b = e.target.closest('button');
    if (!b) return;
    var c = center(), k = b.getAttribute('data-z');
    if (k === 'in') by(STEP); else if (k === 'out') by(-STEP);
    else if (k === 'reset') apply(1, c[0], c[1]); else if (k === 'fit') fit();
  });
  board.addEventListener('wheel', function (e) {
    if (!(e.ctrlKey || e.metaKey)) return; // a plain wheel scrolls (pans) as usual
    e.preventDefault();
    var r = board.getBoundingClientRect();
    apply(z * Math.exp(-e.deltaY * 0.01), e.clientX - r.left, e.clientY - r.top);
  }, { passive: false });
  document.addEventListener('keydown', function (e) {
    if (e.ctrlKey || e.metaKey || e.altKey) return;
    var t = e.target;
    if (t && (/^(INPUT|TEXTAREA|SELECT)$/.test(t.tagName) || t.isContentEditable)) return;
    if (e.key === '+' || e.key === '=') by(STEP);
    else if (e.key === '-') by(-STEP);
    else if (e.key === '0') { var c = center(); apply(1, c[0], c[1]); }
  });
  var saved = NaN;
  try { saved = parseFloat(localStorage.getItem(zkey)); } catch (e) {}
  if (saved >= MIN && saved <= MAX) { z = saved; inner.style.zoom = String(z); label.textContent = Math.round(z * 100) + '%'; }
  try {
    var s = JSON.parse(sessionStorage.getItem(skey) || 'null');
    sessionStorage.removeItem(skey);
    if (s) { board.scrollLeft = s.l; board.scrollTop = s.t; }
  } catch (e) {}
  // Reloads (a container appeared or vanished) keep both the zoom and the scroll position.
  window.engineKeepScroll = function () {
    try { sessionStorage.setItem(skey, JSON.stringify({ l: board.scrollLeft, t: board.scrollTop })); } catch (e) {}
  };
})();

// Pan the Canvas board by dragging empty space. Without this script the board still scrolls.
(function () {
  var board = document.querySelector('.board');
  if (!board) return;
  board.classList.add('pan');
  var start = null;
  board.addEventListener('pointerdown', function (e) {
    if (e.button !== 0 || e.target.closest('a')) return;
    start = { x: e.clientX, y: e.clientY, l: board.scrollLeft, t: board.scrollTop };
    board.setPointerCapture(e.pointerId);
    board.classList.add('drag');
  });
  board.addEventListener('pointermove', function (e) {
    if (!start) return;
    board.scrollLeft = start.l - (e.clientX - start.x);
    board.scrollTop = start.t - (e.clientY - start.y);
  });
  function stop() { start = null; board.classList.remove('drag'); }
  board.addEventListener('pointerup', stop);
  board.addEventListener('pointercancel', stop);
})();

// Host page: search filter and a 5 s poll of /host.json (same origin, same session).
(function () {
  var board = document.querySelector('.board[data-live]');
  if (!board) return;
  var input = document.getElementById('q');
  function reload() { if (window.engineKeepScroll) window.engineKeepScroll(); location.reload(); }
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
        p.textContent = data.age === null ? 'no snapshot yet'
          : (data.stale ? 'stale: ' : 'collected ') + Math.round(data.age) + ' s ago';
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
