(action => {
  const el = window.__hubRefs?.[Number(action.ref.slice(2))-1];
  if (!el?.isConnected || el.disabled) return false;
  el.scrollIntoView?.({block:'center'});
  const box = el.getBoundingClientRect();
  const x = box.x + box.width/2, y = box.y + box.height/2;
  if (box.width && box.height && !el.contains(document.elementFromPoint(x,y))) return false;
  switch (action.op) {
    case 'click': el.click(); break;
    case 'focus': el.focus(); break;
    case 'hover': return {x,y};
    case 'fill': {
      const setter = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(el),'value')?.set;
      if (!setter) return false;
      setter.call(el,action.value);
      el.dispatchEvent(new Event('input',{bubbles:true}));
      el.dispatchEvent(new Event('change',{bubbles:true}));
      // The page may show this value elsewhere, so the caller has to hide it.
      if (el.matches('[type=password],[autocomplete^="cc-"],[autocomplete="one-time-code"],[data-sensitive]'))
        return 'secret';
      break;
    }
    case 'drag': {
      const target = window.__hubRefs?.[Number(action.value.slice(2))-1];
      if (!target) return false;
      const dataTransfer = new DataTransfer();
      for (const [event,node] of [['dragstart',el],['dragover',target],['drop',target],['dragend',el]])
        node.dispatchEvent(new DragEvent(event,{bubbles:true,dataTransfer}));
      break;
    }
    default: return false;
  }
  return true;
})
