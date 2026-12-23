// "Kolay kullanım": the command palette (Ctrl/Cmd+K), forms that keep what was typed when they
// are refused, the unsaved-changes warning, list search and the .env preview. Every page works
// without it. Text from the server is only ever set with textContent or imported from a parsed,
// already escaped page of this same origin.
(function () {
  'use strict';

  // Turkish-insensitive: ı i İ I are one letter, ş s, ç c, ğ g, ö o, ü u.
  function fold(text) {
    return String(text).replace(/[İIı]/g, 'i').toLowerCase()
      .normalize('NFD').replace(/[\u0300-\u036f]/g, '');
  }

  var TABS = {
    general: 'Ayarlar', environment: 'Ortam değişkenleri', deployments: 'Yayınlar', logs: 'Çalışma kaydı',
    events: 'Geçmiş', service: 'Servis', parts: 'Parçalar', git: 'Git', tasks: 'Görevler ve komutlar',
    volumes: 'Diskler', backups: 'Yedekler',
    traffic: 'Trafik', danger: 'Uygulamayı sil'
  };
  var KINDS = { app: 'uygulama', db: 'veritabanı', service: 'servis' };
  var ACTIONS = { deploy: 'Yayınla', restart: 'Yeniden başlat', logs: 'Kayıtları aç' };

  // The small index of /palette.json as a flat list: what is shown, where it goes, what is searched.
  function entries(data) {
    var out = [];
    function add(label, note, url, extra) {
      out.push({ label: label, note: note, url: url, key: fold([label, note, extra || ''].join(' ')), head: fold(label) });
    }
    (data.pages || []).forEach(function (p) { add(p[0], 'sayfa', p[1]); });
    (data.apps || []).forEach(function (w) {
      var base = '/workloads/' + w.i;
      add(w.i, KINDS[w.k] || w.k, base, (w.h || []).join(' '));
      (w.h || []).forEach(function (host) { add(host, 'alan adı · ' + w.i, base); });
      (w.t || []).forEach(function (tab) {
        var url = tab === 'logs' || tab === 'events' ? base + '/' + tab : base + '?tab=' + tab;
        add(w.i + ' · ' + (TABS[tab] || tab), 'sekme', url);
      });
      (w.a || []).forEach(function (act) {
        var url = act === 'logs' ? base + '/logs' : base + '#' + act;
        add((ACTIONS[act] || act) + ': ' + w.i, 'işlem', url);
      });
    });
    (data.other || []).forEach(function (o) { add(o[0], o[1], o[2], o[3]); });
    (data.customers || []).forEach(function (c) { add(c[0], 'müşteri · ' + c[1], '/customers/' + encodeURIComponent(c[0])); });
    return out;
  }

  // Every word must be there; a label that starts with the query comes first, then one holding it.
  function search(list, query, limit) {
    var q = fold(query).trim();
    var words = q.split(/\s+/).filter(Boolean);
    var found = [];
    list.forEach(function (entry, order) {
      if (!words.every(function (word) { return entry.key.indexOf(word) >= 0; })) return;
      var rank = !q || entry.head.indexOf(q) === 0 ? 0 : entry.head.indexOf(q) > 0 ? 1 : 2;
      found.push([rank, order, entry]);
    });
    found.sort(function (a, b) { return a[0] - b[0] || a[1] - b[1]; });
    return found.slice(0, limit).map(function (f) { return f[2]; });
  }

  if (typeof module !== 'undefined') { module.exports = { fold: fold, entries: entries, search: search }; return; }

  // --- palette --------------------------------------------------------------------------------
  var dialog, input, listbox, count, list = null, shown = [], at = 0;

  function node(tag, attrs) {
    var el = document.createElement(tag);
    Object.keys(attrs || {}).forEach(function (name) { el.setAttribute(name, attrs[name]); });
    return el;
  }

  function mark(next) {
    var options = listbox.children;
    if (!options.length) { input.removeAttribute('aria-activedescendant'); return; }
    at = (next + options.length) % options.length;
    Array.prototype.forEach.call(options, function (o, i) { o.setAttribute('aria-selected', i === at ? 'true' : 'false'); });
    input.setAttribute('aria-activedescendant', options[at].id);
    options[at].scrollIntoView({ block: 'nearest' });
  }

  function draw() {
    if (!list) return;
    shown = search(list, input.value, 40);
    listbox.textContent = '';
    shown.forEach(function (entry, i) {
      var option = node('li', { id: 'pal-' + i, role: 'option' });
      var label = node('span'); label.textContent = entry.label;
      var note = node('small'); note.textContent = entry.note;
      option.appendChild(label); option.appendChild(note);
      option.addEventListener('click', function () { go(entry.url); });
      listbox.appendChild(option);
    });
    count.textContent = shown.length ? shown.length + ' sonuç' : 'Sonuç yok';
    mark(0);
  }

  function build() {
    dialog = node('dialog', { class: 'pal', 'aria-label': 'Ara' });
    input = node('input', {
      type: 'text', role: 'combobox', 'aria-expanded': 'true', 'aria-controls': 'pal-list',
      'aria-autocomplete': 'list', 'aria-label': 'Uygulama, sayfa, müşteri veya işlem ara',
      placeholder: 'Ara: uygulama, alan adı, müşteri, sayfa…', autocomplete: 'off', spellcheck: 'false'
    });
    listbox = node('ul', { id: 'pal-list', role: 'listbox', 'aria-label': 'Sonuçlar' });
    count = node('p', { role: 'status', class: 'pal-count' });
    var close = node('button', { type: 'button', class: 'quiet' });
    close.textContent = 'Kapat';
    close.addEventListener('click', function () { dialog.close(); });
    [input, listbox, count, close].forEach(function (el) { dialog.appendChild(el); });
    input.addEventListener('input', draw);
    input.addEventListener('keydown', function (e) {
      if (e.key === 'ArrowDown') mark(at + 1);
      else if (e.key === 'ArrowUp') mark(at - 1);
      else if (e.key === 'Enter' && shown[at]) go(shown[at].url);
      else return;
      e.preventDefault();
    });
    dialog.addEventListener('click', function (e) { if (e.target === dialog) dialog.close(); });
    document.body.appendChild(dialog);
  }

  function openPalette() {
    if (!dialog) build();
    if (dialog.open) return;
    dialog.showModal();
    input.value = '';
    input.focus();
    if (list) return draw();
    count.textContent = 'Yükleniyor…';
    // Once per page load, on first open.
    fetch('/palette.json', { credentials: 'same-origin', redirect: 'error' })
      .then(function (r) { return r.ok ? r.json() : Promise.reject(); })
      .then(function (data) { list = entries(data); draw(); })
      .catch(function () { count.textContent = 'Liste alınamadı. Sayfayı yenileyip tekrar dene.'; });
  }

  function go(url) {
    var target = new URL(url, location.href);
    if (dialog && dialog.open) dialog.close();
    if (target.pathname + target.search === location.pathname + location.search) {
      // The same page: only open the dialog asked for, or load it again.
      if (target.hash) { location.hash = target.hash; openFromHash(); return; }
      if (location.hash) history.replaceState(null, '', target.href);
      location.reload();
      return;
    }
    location.assign(target.href);
  }

  // "Yayınla: app" opens the page's own dialog; nothing is ever started from here.
  function openFromHash() {
    var id = location.hash.slice(1);
    if (id !== 'deploy' && id !== 'restart') return;
    var el = document.getElementById(id);
    if (el && el.showPopover) { try { el.showPopover(); } catch (e) { /* already open */ } }
  }

  var opener = document.getElementById('pal-open');
  if (opener && window.HTMLDialogElement) {
    opener.hidden = false;
    document.body.classList.add('has-pal');
    opener.addEventListener('click', openPalette);
    document.addEventListener('keydown', function (e) {
      if ((e.ctrlKey || e.metaKey) && !e.altKey && e.key.toLowerCase() === 'k') { e.preventDefault(); openPalette(); }
    });
  }
  window.addEventListener('hashchange', openFromHash);
  openFromHash();

  // --- forms that keep what was typed ----------------------------------------------------------
  var dirty = new Set();
  // Pages that answer with something to look at, not a redirect: the browser's own submit.
  var NATIVE = /\/(reveal|git\/[a-z-]+|tokens)$/;

  function clearError(form) {
    form.querySelectorAll('.form-err').forEach(function (el) { el.remove(); });
    form.querySelectorAll('[aria-invalid]').forEach(function (el) {
      el.removeAttribute('aria-invalid'); el.removeAttribute('aria-describedby');
    });
  }

  function showError(form, text, field) {
    clearError(form);
    var note = node('p', { class: 'bad form-err', role: 'alert', id: 'form-err', tabindex: '-1' });
    note.textContent = text;
    var found = field ? form.elements.namedItem(field) : null;
    if (found && !found.tagName) found = found[0];
    if (found && found.type !== 'hidden') {
      var box = found.closest('details');
      while (box) { box.open = true; box = box.parentElement.closest('details'); }
      (found.closest('label') || found).after(note);
      found.setAttribute('aria-invalid', 'true');
      found.setAttribute('aria-describedby', 'form-err');
      found.focus();
    } else {
      form.prepend(note);
      note.focus();
    }
  }

  function send(form, url, submitter) {
    var body = new URLSearchParams(new FormData(form));
    if (submitter && submitter.name) body.append(submitter.name, submitter.value);
    return fetch(url, { method: 'POST', body: body, credentials: 'same-origin' }).then(function (r) {
      return r.text().then(function (html) {
        return { ok: r.ok, redirected: r.redirected, url: r.url, doc: new DOMParser().parseFromString(html, 'text/html') };
      });
    });
  }

  document.addEventListener('submit', function (e) {
    var form = e.target;
    dirty.delete(form);
    if (e.defaultPrevented || !form.matches('form.act, form.ops-form')) return;
    // getAttribute: a field named "action" or "method" would hide the property.
    if ((form.getAttribute('method') || '').toLowerCase() !== 'post' || form.getAttribute('enctype')) return;
    var url = new URL(form.getAttribute('action') || location.href, location.href);
    if (NATIVE.test(url.pathname)) return;
    e.preventDefault();
    if (form.dataset.sending) return;
    form.dataset.sending = '1';
    send(form, url.href, e.submitter).then(function (answer) {
      if (answer.ok && answer.redirected) { dirty.clear(); go(answer.url); return; }
      var main = answer.doc.querySelector('main');
      if (answer.ok && main) {
        dirty.clear();
        document.querySelector('main').replaceWith(document.importNode(main, true));
        return;
      }
      var why = answer.doc.querySelector('main [role="alert"]') || answer.doc.querySelector('main p.bad');
      dirty.add(form);
      showError(form, why ? why.textContent : 'Sunucu isteği kabul etmedi (çok büyük olabilir). Yazdıkların duruyor.',
        why ? why.getAttribute('data-field') : null);
    }).catch(function () {
      showError(form, 'Sunucuya ulaşılamadı. Yazdıkların duruyor; tekrar dene.', null);
    }).then(function () { delete form.dataset.sending; });
  });

  function track(e) {
    var form = e.target.form;
    if (form && (form.classList.contains('ops-form') || form.querySelector('textarea'))) dirty.add(form);
  }
  document.addEventListener('input', track);
  window.addEventListener('beforeunload', function (e) {
    var unsaved = Array.from(dirty).some(function (form) { return form.isConnected; });
    if (unsaved) { e.preventDefault(); e.returnValue = ''; }
  });

  // --- search in a list, .env preview, e-mail field --------------------------------------------
  document.querySelectorAll('input[data-filter]').forEach(function (box) {
    box.hidden = false;
  });
  document.addEventListener('input', function (e) {
    var box = e.target;
    if (!box.matches || !box.matches('input[data-filter]')) return;
    var q = fold(box.value);
    document.querySelectorAll(box.getAttribute('data-filter') + ' > li').forEach(function (row) {
      var name = row.querySelector('.mono');
      row.hidden = fold((name || row).textContent).indexOf(q) < 0;
    });
  });

  document.querySelectorAll('button[data-preview]').forEach(function (button) { button.hidden = false; });
  document.addEventListener('click', function (e) {
    var button = e.target.closest && e.target.closest('button[data-preview]');
    if (!button) return;
    var form = button.form;
    var out = form.querySelector('.env-preview');
    send(form, button.getAttribute('data-preview')).then(function (answer) {
      out.textContent = '';
      var found = answer.doc.querySelector('.env-diff, p.bad');
      if (found) out.appendChild(document.importNode(found, true));
      else out.textContent = 'Önizleme alınamadı.';
    }).catch(function () { out.textContent = 'Sunucuya ulaşılamadı.'; });
  });

  document.addEventListener('change', function (e) {
    var select = e.target;
    if (!select.matches || !select.matches('select[name="kind"]') || !select.form) return;
    var target = select.form.elements.namedItem('target');
    if (target) target.type = select.value === 'email' ? 'email' : 'password';
  });

  // --- the open tab is in view on a narrow screen ----------------------------------------------
  document.querySelectorAll('.tabbar a.on, .sidemenu a.on, .tabs a.on').forEach(function (link) {
    var bar = link.parentElement;
    var left = link.getBoundingClientRect().left - bar.getBoundingClientRect().left;
    bar.scrollLeft += left - (bar.clientWidth - link.offsetWidth) / 2;
  });
})();
