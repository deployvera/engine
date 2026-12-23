// While a release is under way ([data-busy]) and the page is visible: fetches this page again and
// swaps the parts marked data-follow for the server's new ones. Stops when nothing is busy.
(function () {
  // Once: a swapped part carries this script's tag again.
  if (window.following || !document.querySelector('[data-busy]')) return;
  window.following = true;
  // A page that always watches says how often (data-every, ms).
  function again() {
    var busy = document.querySelector('[data-busy]');
    setTimeout(tick, (busy && +busy.dataset.every) || 4000);
  }
  function tick() {
    // An open dialog is left alone.
    var open = false;
    try { open = !!document.querySelector('[popover]:popover-open'); } catch (e) { /* older browser */ }
    if (document.hidden || open) return again();
    fetch(location.pathname + location.search, { credentials: 'same-origin', redirect: 'error' })
      .then(function (answer) { return answer.ok ? answer.text() : Promise.reject(); })
      .then(function (html) {
        var next = new DOMParser().parseFromString(html, 'text/html');
        document.querySelectorAll('[data-follow]').forEach(function (old) {
          var fresh = next.querySelector('[data-follow="' + old.dataset.follow + '"]');
          if (fresh && fresh.innerHTML !== old.innerHTML) old.replaceWith(document.importNode(fresh, true));
        });
        if (next.querySelector('[data-busy]')) again();
      })
      .catch(again);
  }
  again();
})();
