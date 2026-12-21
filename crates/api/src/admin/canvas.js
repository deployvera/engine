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
