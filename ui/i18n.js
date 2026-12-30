"use strict";
// Loaded before chrome.js/panel.js. The host fills in the language, platform
// flag and its table (src/i18n.rs); English text is the key and the fallback.
const LUME_WINDOWS = __LUME_WINDOWS__;
const SHORTCUT_PAIRS = __LUME_SHORTCUTS__;
const STRINGS = Object.assign(Object.create(null), __LUME_STRINGS__);

function formatShortcuts(text) {
  if (!SHORTCUT_PAIRS.length || !text.includes("⌘")) return text;
  let out = text;
  for (const [mac, win] of SHORTCUT_PAIRS) {
    if (out.includes(mac)) out = out.split(mac).join(win);
  }
  return out;
}

// Translate, then put each value in its {name}.
function tr(text, values = {}) {
  const translated = (STRINGS[text] || text).replace(/\{(\w+)\}/g, (all, name) =>
    Object.hasOwn(values, name) ? values[name] : all);
  return formatShortcuts(translated);
}

document.documentElement.lang = "__LUME_LANG__";
if (LUME_WINDOWS) {
  document.documentElement.classList.add("windows");
  if (document.body) document.body.classList.add("windows");
}
for (const el of document.querySelectorAll("body *")) {
  for (const attr of ["aria-label", "title", "placeholder"]) {
    if (el.hasAttribute(attr)) el.setAttribute(attr, tr(el.getAttribute(attr)));
  }
  for (const node of el.childNodes) {
    if (node.nodeType === Node.TEXT_NODE && node.data.trim()) node.data = tr(node.data.trim());
  }
}
