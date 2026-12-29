(() => {
  const refs = [...document.querySelectorAll('a[href],button,input,select,textarea,[role],[tabindex],[contenteditable]')]
    .filter(e => !e.hidden && e.getAttribute('aria-hidden') !== 'true')
    .slice(0, 160);
  window.__hubRefs = refs;
  return window.__hubLabels = refs.map((e,i) => {
    const name = e.getAttribute('aria-label') || e.getAttribute('placeholder') ||
      e.labels?.[0]?.textContent || e.innerText || e.getAttribute('title') || '';
    return '@e' + (i+1) + ' ' + (e.getAttribute('role') || e.tagName.toLowerCase()) +
      ' ' + name.trim().replace(/\s+/g,' ').slice(0,100) + (e.disabled ? ' disabled' : '') +
      (e.checked ? ' checked' : '') +
      ['expanded','selected','pressed','checked','invalid','busy','current'].map(state => {
        const value = e.getAttribute('aria-' + state);
        return !value || value === 'false' && state !== 'expanded' ? '' : ' ' + state + '=' + value.slice(0,20);
      }).join('');
  });
})()
