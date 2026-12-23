// The live mode of "Çalışma kaydı": asks for this same page every few seconds and swaps the lines
// in. The server has escaped them, and a parsed document runs no script. Scrolled up: it waits.
(function () {
  var box = document.getElementById('runlog');
  if (!box || !box.hasAttribute('data-live')) return;
  var doc = document.documentElement;
  function atEnd() { return window.innerHeight + window.scrollY >= doc.scrollHeight - 80; }
  function end() { window.scrollTo(0, doc.scrollHeight); }
  function later() { setTimeout(refresh, 4000); }
  function refresh() {
    if (document.hidden || !atEnd()) return later();
    fetch(location.href, { credentials: 'same-origin', redirect: 'error' })
      .then(function (answer) { return answer.ok ? answer.text() : Promise.reject(); })
      .then(function (text) {
        var next = new DOMParser().parseFromString(text, 'text/html').getElementById('runlog');
        if (next && atEnd()) {
          box.replaceChildren.apply(box, Array.prototype.slice.call(next.childNodes));
          end();
        }
      })
      .catch(function () {})
      .then(later);
  }
  end();
  later();
})();
