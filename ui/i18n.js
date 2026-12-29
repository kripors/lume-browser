"use strict";
// Loaded before chrome.js/panel.js. The host fills in the language and
// its table (src/i18n.rs); English text is the key and the fallback.
const STRINGS = Object.assign(Object.create(null), __LUME_STRINGS__);

// Translate, then put each value in its {name}.
function tr(text, values = {}) {
  return (STRINGS[text] || text).replace(/\{(\w+)\}/g, (all, name) =>
    Object.hasOwn(values, name) ? values[name] : all);
}

document.documentElement.lang = "__LUME_LANG__";
for (const el of document.querySelectorAll("body *")) {
  for (const attr of ["aria-label", "title", "placeholder"]) {
    if (el.hasAttribute(attr)) el.setAttribute(attr, tr(el.getAttribute(attr)));
  }
  for (const node of el.childNodes) {
    if (node.nodeType === Node.TEXT_NODE && node.data.trim()) node.data = tr(node.data.trim());
  }
}
