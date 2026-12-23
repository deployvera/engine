// A "Kopyala" button next to every field marked data-copy. Without this script the field is
// still there to select by hand.
'use strict';
document.querySelectorAll('input[data-copy]').forEach(function (input) {
  var button = document.createElement('button');
  button.type = 'button';
  button.textContent = 'Kopyala';
  button.addEventListener('click', function () {
    // Plain http on a private address: navigator.clipboard is not there.
    input.select();
    button.textContent = document.execCommand('copy') ? 'Kopyalandı' : 'Olmadı';
    setTimeout(function () { button.textContent = 'Kopyala'; }, 1500);
  });
  input.after(button);
});
