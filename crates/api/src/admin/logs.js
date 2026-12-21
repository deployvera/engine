// Follows a workload's log: the page already holds the last lines; this replaces them with the
// server-sent event stream of the same origin (nothing is sent anywhere else, nothing is stored).
(function () {
  var pre = document.getElementById('log');
  var state = document.getElementById('logstate');
  if (!pre || !window.EventSource) return;
  var MAX = 400000;
  var source = new EventSource(pre.getAttribute('data-stream'));
  function say(text) { if (state) state.textContent = text; }
  source.onopen = function () { pre.textContent = ''; say('Following live.'); };
  source.onmessage = function (event) {
    var doc = document.documentElement;
    var atEnd = window.innerHeight + window.scrollY >= doc.scrollHeight - 40;
    pre.appendChild(document.createTextNode(event.data));
    if (pre.textContent.length > MAX) pre.textContent = pre.textContent.slice(-MAX / 2);
    if (atEnd) window.scrollTo(0, doc.scrollHeight);
  };
  source.onerror = function () { say('Stream ended or unavailable; reload the page to try again.'); };
})();
