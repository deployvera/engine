// Copy buttons and "Dalları getir" of the Git tab, the deploy dialog and the source form. The
// buttons are hidden markup until this runs. Text only, never HTML.
(function () {
  if (window.gitReady) return; // a page may name this script more than once
  window.gitReady = true;
  document.querySelectorAll('[data-copy]').forEach(function (button) {
    button.hidden = false;
    button.addEventListener('click', function () {
      // The page is plain http on a private address: navigator.clipboard is not there.
      document.getElementById(button.dataset.copy).select();
      button.textContent = document.execCommand('copy') ? 'Kopyalandı' : 'Seçildi, elle kopyala';
    });
  });
  document.querySelectorAll('[data-branches]').forEach(function (button) {
    var list = document.getElementById(button.dataset.branches);
    var state = document.getElementById(button.dataset.branches + '-state');
    var form = button.closest('form');
    button.hidden = false;
    button.addEventListener('click', function () {
      var url = form.elements.url;
      button.disabled = true;
      state.textContent = 'Depoya soruluyor…';
      fetch('/git/branches', {
        method: 'POST',
        body: new URLSearchParams({
          csrf: form.elements.csrf.value,
          id: button.dataset.workload,
          url: url ? url.value : ''
        })
      }).then(function (answer) { return answer.json(); }).then(function (found) {
        if (found.error) { state.textContent = found.error; return; }
        list.replaceChildren.apply(list, found.branches.map(function (name) {
          var option = document.createElement('option');
          option.value = name;
          return option;
        }));
        state.textContent = found.branches.length + ' dal bulundu. Kutuya tıklayıp seç.' +
          (found.default ? ' Varsayılan: ' + found.default : '');
      }).catch(function () {
        state.textContent = 'Dallar alınamadı. Sayfayı yenileyip yeniden dene.';
      }).finally(function () { button.disabled = false; });
    });
  });
})();
