(() => {
  const style = document.createElement('style');
  style.id = '__hub_mask';
  style.textContent = 'input, textarea, [contenteditable], iframe, [data-sensitive], [autocomplete^="cc-"], [name*="token" i] { visibility: hidden !important; }';
  document.documentElement.appendChild(style);
  return Array.from(document.querySelectorAll('input,textarea,iframe,[contenteditable],[data-sensitive]'))
    .every(el => getComputedStyle(el).visibility === 'hidden' || !el.getClientRects().length);
})()
