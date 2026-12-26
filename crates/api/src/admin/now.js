// The top bar of every page: the host's load and the running builds, from /now.json. The last
// answer is kept for the tab, so moving between pages does not blink. Text only, never HTML.
(function () {
  var box = document.getElementById('now');
  if (!box) return;
  var KEY = 'now', last = null;
  function el(tag, cls, text) {
    var node = document.createElement(tag);
    if (cls) node.className = cls;
    if (text != null) node.textContent = text;
    return node;
  }
  var menu = el('details', 'nd'), menuHead = el('summary'), list = el('div', 'nb');
  menu.append(menuHead, list);
  box.replaceChildren(menu);
  document.addEventListener('click', function (e) { if (!menu.contains(e.target)) menu.open = false; });
  menu.addEventListener('keydown', function (e) { if (e.key === 'Escape') { menu.open = false; menuHead.focus(); } });
  function gb(bytes) { return (bytes / 1073741824).toFixed(bytes > 1e11 ? 0 : 1) + ' GB'; }
  function meter(label, percent, title) {
    var row = el('a', 'nm' + (percent >= 90 ? ' bad' : percent >= 75 ? ' warn' : ''));
    row.href = '/server'; row.title = title;
    row.append(el('span', '', label), el('b', '', '%' + percent));
    var bar = el('i'); bar.style.setProperty('--p', Math.min(100, percent) + '%');
    row.append(bar);
    return row;
  }
  function age(since) {
    var start = typeof since === 'number' ? since * 1000 : Date.parse(since);
    if (!start) return '';
    var s = Math.max(0, Math.round((Date.now() - start) / 1000));
    return s < 3600 ? Math.floor(s / 60) + ':' + ('0' + s % 60).slice(-2) : Math.floor(s / 3600) + ' sa ' + Math.floor(s % 3600 / 60) + ' dk';
  }
  function badge(count) {
    var link = document.querySelector('.side nav a[href="/suan"]');
    if (!link) return;
    var mark = link.querySelector('.badge');
    if (!count) { if (mark) mark.remove(); return; }
    if (!mark) { mark = el('b', 'badge'); link.append(mark); }
    mark.textContent = count;
  }
  function draw() {
    if (!last) return;
    badge(last.problems);
    var parts = [], builds = last.builds || [];
    if (last.coolify_down) parts.push(el('p', 'nh warn', 'Coolify yanıt vermiyor'));
    else if (!builds.length) parts.push(el('p', 'nh', 'Süren derleme yok'));
    menu.hidden = !builds.length;
    if (builds.length) {
      menuHead.textContent = 'Derlemeler (' + builds.length + ')';
      list.replaceChildren();
      builds.forEach(function (b) {
        var row = el(b.href ? 'a' : 'span', b.waiting ? 'wait' : 'run');
        if (b.href) row.href = b.href;
        row.title = b.name;
        row.append(el('span', 'nn', b.name), el('small', '', (b.waiting ? 'sırada ' : '') + age(b.since)));
        list.append(row);
      });
    }
    if (last.load) parts.push(meter('İşlemci', last.load.percent, last.load.cpus + ' çekirdeğin dolu olan kısmı. Son 1 dakikada ortalama ' + last.load.one + ' iş çalışıyor ya da sıra bekliyordu'));
    var l = last.load;
    // An answer kept from before the three averages has no `five`.
    if (l && l.five != null) {
      var yuk = el('a', 'nm ld' + (l.one > 2 * l.cpus ? ' bad' : l.one > l.cpus ? ' warn' : ''));
      yuk.href = '/server';
      yuk.title = 'Son 1, 5 ve 15 dakikada ortalama çalışan ya da sıra bekleyen iş. Sunucuda ' + l.cpus + ' çekirdek var';
      yuk.append(el('span', '', 'Yük'), el('b', '', [l.one, l.five, l.fifteen].map(function (n) { return n.toFixed(1); }).join(' · ')));
      parts.push(yuk);
    }
    if (last.memory) parts.push(meter('Bellek', last.memory.percent, gb(last.memory.used) + ' / ' + gb(last.memory.total)));
    (last.disks || []).forEach(function (d) {
      parts.push(meter(d.mount === '/' ? 'Disk' : 'Docker diski', d.percent, d.mount + ': ' + gb(d.used) + ' / ' + gb(d.total)));
    });
    // The menu itself stays in place: rebuilding it would close it every second.
    while (menu.nextSibling) menu.nextSibling.remove();
    box.append.apply(box, parts);
    box.hidden = false;
  }
  function ask() {
    if (document.hidden) return setTimeout(ask, 2000);
    fetch('/now.json', { credentials: 'same-origin', redirect: 'error' })
      .then(function (answer) { return answer.ok ? answer.json() : Promise.reject(); })
      .then(function (json) {
        last = json;
        box.classList.remove('old');
        try { sessionStorage.setItem(KEY, JSON.stringify(json)); } catch (e) { /* private mode */ }
      })
      .catch(function () { box.classList.add('old'); })
      .then(function () { draw(); setTimeout(ask, 5000); });
  }
  try { last = JSON.parse(sessionStorage.getItem(KEY)); } catch (e) { /* the first answer draws it */ }
  draw();
  ask();
  setInterval(function () { if (!document.hidden && last && last.builds.length) draw(); }, 1000);
})();
