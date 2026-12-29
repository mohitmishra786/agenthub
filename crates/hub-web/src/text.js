(() => {
  // Lines of visible text outside of controls. Those are in the refs, and what was
  // typed into them is nobody's business.
  const skip = 'input,textarea,select,script,style,noscript,template,iframe,svg,head,[contenteditable],[data-sensitive],[aria-hidden="true"],[hidden]';
  const live = 'status,alert,log,timer,progressbar'.split(',');
  const secrets = [...document.querySelectorAll('input[type=password],[autocomplete^="cc-"],[autocomplete="one-time-code"],[data-sensitive]')]
    .map(e => e.value).filter(v => v && v.length > 2);
  const lines = [];
  let left = 6000;
  const name = e => {
    const role = e.getAttribute('role');
    if (live.includes(role)) return role;
    const mode = e.getAttribute('aria-live');
    return mode && mode !== 'off' ? 'live' : '';
  };
  const walk = (e, region) => {
    if (left-- < 0 || lines.length >= 400 || e.matches(skip)) return;
    const style = getComputedStyle(e);
    if (style && (style.display === 'none' || style.visibility === 'hidden')) return;
    region = name(e) || region;
    let own = '';
    const flush = () => {
      let text = own.replace(/\s+/g, ' ').trim();
      own = '';
      for (const s of secrets) text = text.split(s).join('[REDACTED]');
      if (text) lines.push((region ? region + ': ' : '') + text.slice(0, 200));
    };
    for (const node of e.childNodes) {
      if (node.nodeType === 3) own += node.data;
      else if (node.nodeType === 1) {
        // Emphasis and links belong to the sentence around them.
        const inline = /^(A|ABBR|B|CODE|EM|I|KBD|MARK|S|SMALL|SPAN|STRONG|SUB|SUP|TIME|U)$/.test(node.tagName)
          && !node.children.length && !name(node) && !node.matches(skip)
          && getComputedStyle(node)?.display !== 'none';
        if (inline) own += node.textContent;
        else { flush(); walk(node, region); }
      }
    }
    flush();
    const value = e.getAttribute('aria-valuetext') ?? e.getAttribute('aria-valuenow');
    if (region === 'progressbar' && value) lines.push('progressbar: ' + value.slice(0, 100));
  };
  if (document.title) lines.push('title: ' + document.title.slice(0, 200));
  if (document.body) walk(document.body, '');
  return lines;
})()
