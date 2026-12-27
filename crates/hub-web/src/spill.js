(() => {
  const doc = document.documentElement.cloneNode(true);
  for (const node of doc.querySelectorAll("input,textarea,select,[contenteditable],[data-sensitive],script,style,iframe,meta")) {
    node.removeAttribute("value");
    node.removeAttribute("content");
    node.removeAttribute("srcdoc");
    node.textContent = "";
  }
  return doc.outerHTML;
})()
