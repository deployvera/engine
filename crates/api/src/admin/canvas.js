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
      if (!card) { location.reload(); return; }
      var pill = card.querySelector('.js-state');
      pill.className = 'pill js-state ' + c.class;
      pill.textContent = c.label;
      card.querySelector('.js-stats').textContent = c.stats;
    });
    board.querySelectorAll('.ct').forEach(function (card) {
      if (!seen[card.getAttribute('data-id')]) location.reload();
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
