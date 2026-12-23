// "Kopyala" next to a read-only field. The page is plain HTTP inside the VPN, where browsers give
// no clipboard API, so the field is selected and copied the old way; without the script the field
// can still be selected by hand.
document.addEventListener("click", (event) => {
  const button = event.target.closest("button[data-copy]");
  if (!button) return;
  const field = button.parentElement.querySelector("input");
  field.select();
  button.textContent = document.execCommand("copy") ? "Kopyalandı" : "Seçildi";
  setTimeout(() => (button.textContent = "Kopyala"), 2000);
});
