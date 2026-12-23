// Every log on the site ([data-log]): starts at its end, search, colours, copy, download, full
// screen. data-live: asks this page again every 4 s and adds the new lines. data-stream: follows a
// server-sent stream. data-refresh: a build log that still grows. "Daha eski satırlar" is fetched
// while scrolling up. The server has escaped every line; here text only becomes text nodes.
(function () {
  var MAX = 5000, PAINT = 4000;
  var BAD = /\b(error|err|fatal|panic|exception|traceback|uncaught|unhandled|failed|failure|critical)\b|"level":\s*"?(50|60)\b/i;
  var FINE = /\b(0|no) (errors?|failures?|failed)\b/gi;
  var WARN = /\b(warn|warning|deprecated)\b|"level":\s*"?40\b/i;
  var GOOD = /\b(success|successful|successfully|succeeded|ready|listening|started|done|completed|healthy)\b/i;
  var DIM = /\b(debug|trace|verbose)\b/i;
  var METHOD = /\b(GET|POST|PUT|PATCH|DELETE|HEAD|OPTIONS)\b/;
  var TOKEN = /("(?:[^"\\]|\\.)*")(\s*:)?|(https?:\/\/[^\s"'<>]+)|\b(GET|POST|PUT|PATCH|DELETE|HEAD|OPTIONS)\b|(<\/?[A-Za-z][\w:-]*|\/?>)|\b(true|false|null|undefined)\b|(\b\d+(?:\.\d+)?(?:ms|s|MB|kB|KB|GB)?\b)/g;

  function el(tag, cls, text) {
    var node = document.createElement(tag);
    if (cls) node.className = cls;
    if (text != null) node.textContent = text;
    return node;
  }
  function paint(li) {
    var node = li.querySelector('.t'), text = node.textContent, plain = text.replace(FINE, '');
    li.classList.add(BAD.test(plain) ? 'lbad' : WARN.test(plain) ? 'lwarn' : DIM.test(plain) ? 'ldim' : GOOD.test(plain) ? 'lgood' : 'lplain');
    if (text.length > PAINT) return;
    var http = METHOD.test(text), out = document.createDocumentFragment(), at = 0, m;
    TOKEN.lastIndex = 0;
    while ((m = TOKEN.exec(text))) {
      var cls = m[1] ? (m[2] ? 'k-key' : 'k-str') : m[3] ? 'k-url' : m[4] ? 'k-verb' : m[5] ? 'k-tag' : m[6] ? 'k-lit' : 'k-num';
      var word = m[1] || m[0];
      if (cls === 'k-num' && http && /^[1-5]\d\d$/.test(word)) cls = 'k-s' + word[0];
      out.append(text.slice(at, m.index), el('span', cls, word));
      at = m.index + word.length;
      TOKEN.lastIndex = at;
    }
    out.append(text.slice(at));
    node.replaceChildren(out);
  }
  function button(text, title, act) {
    var b = el('button', '', text);
    b.type = 'button'; b.title = title;
    b.addEventListener('click', act);
    return b;
  }

  function setup(root) {
    var box = root.querySelector('.lb-box'), pre = box.querySelector('pre'), list = box.querySelector('ol.rl');
    var query = '', open = false, busy = false;
    if (pre) {
      list = el('ol', 'rl plain');
      addText(pre.textContent);
      pre.replaceWith(list);
    } else if (list) {
      Array.prototype.forEach.call(list.querySelectorAll('li:not(.day)'), paint);
    }

    function lines() { return list ? Array.prototype.slice.call(list.querySelectorAll('li:not(.day)')) : []; }
    function atEnd() { return box.scrollHeight - box.scrollTop - box.clientHeight < 40; }
    function end() { box.scrollTop = box.scrollHeight; down.hidden = true; }
    function filter(li) { li.hidden = !!query && li.textContent.toLowerCase().indexOf(query) < 0; }
    function textLine(text) {
      var li = el('li'); li.append(el('span', 't', text)); paint(li); filter(li);
      return li;
    }
    // `open`: the last line has not ended yet, the next piece goes on in it.
    function addText(text) {
      var parts = text.split('\n'), tail = parts.pop(), add = [];
      if (open && list.lastChild) {
        parts.length ? parts[0] = list.lastChild.textContent + parts[0] : tail = list.lastChild.textContent + tail;
        list.lastChild.remove();
      }
      parts.forEach(function (one) { add.push(textLine(one)); });
      open = tail !== '';
      if (open) add.push(textLine(tail));
      add.forEach(function (li) { list.append(li); });
    }
    function trim() { while (list.children.length > MAX) list.firstChild.remove(); }

    var state = el('span', 'lb-state'), found = el('span', 'lb-state');
    var search = el('input');
    search.type = 'search'; search.placeholder = 'Kayıtta ara'; search.setAttribute('aria-label', 'Kayıtta ara');
    search.addEventListener('input', function () {
      query = search.value.trim().toLowerCase();
      var all = lines(); all.forEach(filter);
      found.textContent = query ? all.filter(function (li) { return !li.hidden; }).length + ' satır' : '';
      if (!query) end();
    });
    function text() {
      return lines().filter(function (li) { return !li.hidden; }).map(function (li) {
        var time = li.querySelector('time');
        return (time ? time.dateTime + ' ' + li.querySelector('b').title + ' ' : '') + li.querySelector('.t').textContent;
      }).join('\n');
    }
    // The page is plain http on a private address: navigator.clipboard is not there.
    function copy() {
      var area = el('textarea'); area.value = text(); area.style.position = 'fixed'; area.style.opacity = '0';
      root.append(area); area.select();
      var ok = document.execCommand('copy');
      area.remove();
      copied.textContent = ok ? 'Kopyalandı' : 'Olmadı';
      setTimeout(function () { copied.textContent = 'Kopyala'; }, 1500);
    }
    function save() {
      var a = el('a'); a.href = URL.createObjectURL(new Blob([text()], { type: 'text/plain' }));
      a.download = 'kayit-' + new Date().toISOString().slice(0, 19).replace(/:/g, '') + '.log';
      a.click();
      setTimeout(function () { URL.revokeObjectURL(a.href); }, 1000);
    }
    function full(on) {
      var end_ = atEnd();
      root.classList.toggle('full', on);
      document.documentElement.classList.toggle('lb-lock', on);
      big.textContent = on ? 'Küçült' : 'Tam ekran';
      if (end_) end();
    }
    var copied = button('Kopyala', 'Görünen satırları kopyala', copy);
    var big = button('Tam ekran', 'Tam ekran (çıkmak için Esc)', function () { full(!root.classList.contains('full')); });
    var down = button('En alta ↓', 'Son satıra git', end); down.className = 'lb-down'; down.hidden = true;
    var bar = el('div', 'lb-bar');
    bar.append(search, found, state,
      button('Satır kaydır', 'Uzun satırları kaydır ya da tek satırda tut', function () { root.classList.toggle('nowrap'); }),
      copied, button('İndir', 'Görünen satırları indir', save), big);
    root.prepend(bar);
    root.append(down);
    document.addEventListener('keydown', function (event) {
      if (event.key === 'Escape' && root.classList.contains('full')) full(false);
    });

    function page(address) {
      return fetch(address, { credentials: 'same-origin', redirect: 'error' })
        .then(function (answer) { return answer.ok ? answer.text() : Promise.reject(); })
        .then(function (html) { return new DOMParser().parseFromString(html, 'text/html'); });
    }
    function older() {
      var link = box.querySelector('.lb-older');
      if (busy || !link || !list) return;
      busy = true;
      link.textContent = 'Yükleniyor…';
      page(link.href).then(function (doc) {
        var more = doc.querySelector('.lb-box ol.rl'), next = doc.querySelector('.lb-older');
        var height = box.scrollHeight, top = box.scrollTop;
        if (!more) { link.replaceWith(el('p', 'lb-start', 'Kaydın başı')); return; }
        var days = more.querySelectorAll('.day'), first = list.querySelector('.day');
        if (first && days.length && first.textContent === days[0].textContent) first.remove();
        Array.prototype.forEach.call(more.querySelectorAll('li:not(.day)'), function (li) { paint(li); filter(li); });
        list.prepend.apply(list, Array.prototype.slice.call(more.children));
        if (next) { link.href = next.href; link.textContent = 'Daha eski satırlar'; } else link.remove();
        box.scrollTop = top + box.scrollHeight - height;
      }).catch(function () { link.textContent = 'Yüklenemedi, tekrar dene'; }).then(function () { busy = false; });
    }
    box.addEventListener('click', function (event) {
      if (event.target.classList.contains('lb-older')) { event.preventDefault(); older(); }
    });
    box.addEventListener('scroll', function () {
      down.hidden = atEnd();
      if (box.scrollTop < 200) older();
    });

    function key(li) { return li.querySelector('time').dateTime + li.textContent; }
    function live() {
      var seen = {};
      lines().slice(-2000).forEach(function (li) { seen[key(li)] = true; });
      return page(location.href).then(function (doc) {
        var next = doc.querySelector('.lb-box ol.rl');
        if (!next) return;
        if (!list) return location.reload();
        var fresh = Array.prototype.filter.call(next.querySelectorAll('li:not(.day)'), function (li) { return !seen[key(li)]; });
        if (!fresh.length) return;
        var stay = atEnd(), day = next.querySelector('.day'), days = list.querySelectorAll('.day');
        // Everything is new: lines were missed in between, so start over from the new page.
        if (fresh.length === next.querySelectorAll('li:not(.day)').length) {
          list.replaceChildren(day);
          var link = box.querySelector('.lb-older'), from = doc.querySelector('.lb-older');
          if (link && from) link.href = from.href;
        } else if (day && days.length && day.textContent !== days[days.length - 1].textContent) list.append(day);
        fresh.forEach(function (li) { paint(li); filter(li); list.append(li); });
        if (stay) end();
      });
    }
    function grown() {
      return page(location.href).then(function (doc) {
        var next = doc.querySelector('[data-log] pre');
        if (!next) return;
        var stay = atEnd(), top = box.scrollTop;
        list.replaceChildren(); open = false;
        addText(next.textContent);
        if (stay) end(); else box.scrollTop = top;
        if (!doc.querySelector('[data-log][data-refresh]')) location.reload();
      });
    }
    function every(ms, label, ask) {
      state.textContent = label;
      (function again() {
        setTimeout(function () {
          // Scrolled up: what is on the screen stays where it is.
          if (document.hidden || busy || !atEnd()) return again();
          ask().then(function () { state.textContent = label; }, function () { state.textContent = 'Bağlantı yok, yeniden deneniyor'; }).then(again);
        }, ms);
      })();
    }
    if (root.hasAttribute('data-live')) every(4000, 'Canlı', live);
    if (root.hasAttribute('data-refresh')) every(3000, 'Sürüyor', grown);
    if (root.dataset.stream && window.EventSource) {
      var source = new EventSource(root.dataset.stream);
      source.onopen = function () { list.replaceChildren(); open = false; state.textContent = 'Canlı'; };
      source.onmessage = function (event) {
        var stay = atEnd();
        addText(event.data);
        if (stay) { trim(); end(); }
      };
      source.onerror = function () { state.textContent = 'Canlı akış kesildi'; };
    }
    end();
  }
  Array.prototype.forEach.call(document.querySelectorAll('[data-log]'), setup);
})();
