"use strict";
// Lume page: history, bookmarks, downloads and settings.
// Site text (titles, addresses, file names, sites) only ever enters the DOM
// through textContent. Messages are the ones fixed in 06-CONTRACT.md.
const $ = (id) => document.getElementById(id);
const SECTIONS = ["history", "bookmarks", "downloads", "settings"];
const COLOR_THEMES = new Set(["lume", "graphite", "forest", "sunset", "rose"]);
const WALLPAPERS = new Set(["", "aurora", "dunes", "mist", "night"]);
const SETTINGS_ANCHORS = {
  agent: "settings-agent",
  "new-tab": "settings-new-tab",
  "clear-data": "clear-data",
};
const IS_WINDOWS = typeof LUME_WINDOWS !== "undefined" && !!LUME_WINDOWS;
if (IS_WINDOWS) {
  for (const id of [
    "set-block-ads-row",
    "ads-allowed-block",
    "settings-cookies",
    "settings-extensions",
    "import-bookmarks-btn",
  ]) {
    const el = $(id);
    if (el) el.hidden = true;
  }
  const bmEmpty = $("bookmark-empty");
  if (bmEmpty) bmEmpty.textContent = tr("No bookmarks yet. Use the star in the address bar.");
}
const PAGE_LANG = document.documentElement.lang || undefined;

function normalizeColorTheme(value) {
  return typeof value === "string" && COLOR_THEMES.has(value) ? value : "lume";
}
function normalizeWallpaper(value) {
  return typeof value === "string" && WALLPAPERS.has(value) ? value : "";
}
function applyAppearance(event) {
  document.documentElement.dataset.color = normalizeColorTheme(event.color_theme);
}

function send(msg) {
  window.ipc.postMessage(JSON.stringify(msg));
}

function elem(tag, cls, text) {
  const node = document.createElement(tag);
  if (cls) node.className = cls;
  if (text != null) node.textContent = text;
  return node;
}

function focusableList(root) {
  return [...root.querySelectorAll("button, input, select, textarea, a[href], [tabindex]")]
    .filter((el) => !el.disabled && !el.hidden && el.offsetParent !== null);
}

// Rebuild a container's content but land focus (and caret) on the same
// control, or the next row if the row is gone, and keep its scroll.
function preserveFocus(container, render, opts = {}) {
  const active = document.activeElement;
  const scrollTop = container.scrollTop;
  let saved = null;
  if (active && container.contains(active)) {
    const row = active.closest("[data-row]");
    const rows = [...container.querySelectorAll("[data-row]")];
    let selection = null;
    if (active.tagName === "INPUT" && typeof active.selectionStart === "number") {
      try { selection = [active.selectionStart, active.selectionEnd]; } catch (e) { selection = null; }
    }
    saved = {
      rowKey: row ? row.dataset.row : null,
      rowIndex: row ? rows.indexOf(row) : -1,
      action: active.dataset.focus || active.dataset.action || null,
      selection,
    };
  }
  render();
  if (saved) {
    const rows = [...container.querySelectorAll("[data-row]")];
    let row = null;
    if (saved.rowKey != null) {
      row = rows.find((r) => r.dataset.row === saved.rowKey) || null;
      if (!row && saved.rowIndex >= 0 && rows.length) {
        row = rows[Math.min(saved.rowIndex, rows.length - 1)];
      }
    }
    let target = null;
    if (row && saved.action) target = row.querySelector('[data-focus="' + saved.action + '"]');
    if (!target && row) target = row.querySelector("[data-focus]");
    if (!target && saved.action && saved.rowKey == null) {
      target = container.querySelector('[data-focus="' + saved.action + '"]');
    }
    if (target && (target.disabled || target.hidden)) {
      target = (row && focusableList(row)[0]) || (opts.fallback ? opts.fallback() : null);
    }
    if (target && (target.disabled || target.hidden)) target = null;
    if (!target) target = (opts.fallback ? opts.fallback() : null) || focusableList(container)[0] || null;
    if (target && typeof target.focus === "function" && !target.disabled && !target.hidden) {
      target.focus({ preventScroll: true });
      if (saved.selection && target.tagName === "INPUT" && typeof target.setSelectionRange === "function") {
        try { target.setSelectionRange(saved.selection[0], saved.selection[1]); } catch (e) { /* number input */ }
      }
    }
  }
  container.scrollTop = scrollTop;
}

/* ---------- formatting ---------- */

let numberFmt = null;
let timeFmt = null;
let dateFmt = null;
function byteNumberFormat() {
  if (!numberFmt) {
    try { numberFmt = new Intl.NumberFormat(PAGE_LANG, { maximumFractionDigits: 1 }); }
    catch (e) { numberFmt = { format: (n) => String(Math.round(n * 10) / 10) }; }
  }
  return numberFmt;
}
function formatBytes(bytes) {
  if (typeof bytes !== "number" || !Number.isFinite(bytes) || bytes < 0) return "";
  if (bytes < 1024) return Math.round(bytes) + " B";
  const units = ["KB", "MB", "GB", "TB"];
  let value = bytes / 1024;
  let unit = 0;
  while (value >= 1024 && unit < units.length - 1) { value /= 1024; unit++; }
  return byteNumberFormat().format(value) + " " + units[unit];
}
function timeLabel(at) {
  const date = new Date(at);
  if (!timeFmt) {
    try {
      timeFmt = new Intl.DateTimeFormat(PAGE_LANG, { hour: "2-digit", minute: "2-digit" });
    } catch (e) { timeFmt = { format: (d) => d.toLocaleTimeString() }; }
  }
  try { return timeFmt.format(date); } catch (e) { return ""; }
}
function startOfDay(ms) {
  const d = new Date(ms);
  return new Date(d.getFullYear(), d.getMonth(), d.getDate()).getTime();
}
function dayKey(at) {
  const d = new Date(at);
  return d.getFullYear() + "-" + d.getMonth() + "-" + d.getDate();
}
function dayLabel(at) {
  const now = new Date();
  const diff = Math.round((startOfDay(now.getTime()) - startOfDay(at)) / 86400000);
  if (diff === 0) return tr("Today");
  if (diff === 1) return tr("Yesterday");
  if (!dateFmt) {
    try {
      dateFmt = new Intl.DateTimeFormat(PAGE_LANG, { year: "numeric", month: "short", day: "numeric" });
    } catch (e) { dateFmt = { format: (d) => d.toLocaleDateString() }; }
  }
  try { return dateFmt.format(new Date(at)); } catch (e) { return ""; }
}
function siteFromUrl(url) {
  if (typeof url !== "string" || !url) return "";
  try { return new URL(url).hostname || ""; } catch (e) { return ""; }
}
function normalizeSite(raw) {
  let site = String(raw || "").trim().toLowerCase();
  site = site.replace(/^[a-z][a-z0-9+.-]*:\/\//, "");
  site = site.split("/")[0].split("?")[0].split("#")[0];
  site = site.replace(/:\d+$/, "");
  if (site.startsWith("www.") && site.slice(4).includes(".")) site = site.slice(4);
  if (!site || /\s/.test(site)) return "";
  return site;
}

/* ---------- section menu ---------- */

let currentSection = null;

function setSection(name, syncHash = true, anchor = null) {
  if (!SECTIONS.includes(name)) name = "history";
  const changed = currentSection !== name;
  currentSection = name;
  for (const sec of document.querySelectorAll(".page-section")) {
    sec.hidden = sec.dataset.section !== name;
  }
  for (const item of document.querySelectorAll(".menu-item")) {
    if (item.dataset.section === name) item.setAttribute("aria-current", "page");
    else item.removeAttribute("aria-current");
  }
  if (syncHash && location.hash !== "#" + name) {
    try { history.replaceState(null, "", "#" + name); } catch (e) { location.hash = name; }
  }
  if (name === "history") ensureHistory();
  if (name === "settings" && !IS_WINDOWS && (changed || !sitesRequested)) {
    sitesRequested = true;
    send({ type: "sites_get" });
  }
  if (name === "settings" && anchor && Object.hasOwn(SETTINGS_ANCHORS, anchor)) {
    const target = $(SETTINGS_ANCHORS[anchor]);
    if (target) {
      target.scrollIntoView({ block: "start" });
      const focusEl = target.querySelector('input:checked:not(:disabled), input:not(:disabled), [tabindex="-1"]');
      if (focusEl && typeof focusEl.focus === "function") focusEl.focus({ preventScroll: true });
    }
  }
}

window.addEventListener("hashchange", () => {
  const name = location.hash.slice(1);
  if (SECTIONS.includes(name) && name !== currentSection) setSection(name, false);
});

/* ---------- history ---------- */

let historyStarted = false;
let historyStale = false;
let historyLoaded = false;
let historyQuery = "";
let historyMore = false;
let historyLoading = false;
let historyResetScroll = false;
let historyItems = [];
let historyIds = new Set();
let historyDays = new Map();
let lastHistoryReq = null;
let searchTimer = null;

function requestHistory(query, before) {
  lastHistoryReq = { query, before };
  historyLoading = true;
  send({ type: "history_query", query, before });
}

function ensureHistory() {
  if (historyStarted && !historyStale) return;
  historyStarted = true;
  historyStale = false;
  historyResetScroll = historyItems.length === 0;
  requestHistory(historyQuery, null);
}

function buildHistoryRow(item) {
  const row = elem("div", "row history-row");
  row.dataset.row = String(item.id);
  const time = elem("span", "history-time", timeLabel(item.at));
  const main = elem("div", "history-main");
  const open = elem("button", "link-btn", item.title && item.title.trim() ? item.title : tr("Untitled page"));
  open.type = "button";
  open.dataset.action = "open";
  open.dataset.focus = "open";
  open.addEventListener("click", (e) => {
    if (!item.url) return;
    send({ type: "open", url: item.url, new_tab: !!(IS_WINDOWS ? e.ctrlKey : e.metaKey) });
  });
  const url = elem("div", "history-url", item.url || "");
  main.append(open, url);
  const remove = elem("button", "btn small plain", tr("Remove"));
  remove.type = "button";
  remove.dataset.action = "remove";
  remove.dataset.focus = "remove";
  remove.setAttribute("aria-label", tr("Remove from history"));
  remove.addEventListener("click", () => send({ type: "history_delete", id: item.id }));
  row.append(time, main, remove);
  return row;
}

function appendHistoryRow(item) {
  if (!item || typeof item !== "object") return;
  if (item.id != null && historyIds.has(item.id)) return;
  if (item.id != null) historyIds.add(item.id);
  historyItems.push(item);
  const list = $("history-list");
  const key = dayKey(item.at);
  let group = historyDays.get(key);
  if (!group) {
    const wrap = elem("div", "day-group");
    wrap.appendChild(elem("h2", "day-label", dayLabel(item.at)));
    const rows = elem("div", "day-rows");
    wrap.appendChild(rows);
    list.appendChild(wrap);
    group = { rows };
    historyDays.set(key, group);
  }
  group.rows.appendChild(buildHistoryRow(item));
}

function onHistory(event) {
  const req = lastHistoryReq;
  if (!req || event.query !== req.query || event.before !== req.before) return;
  historyLoading = false;
  historyLoaded = true;
  const items = Array.isArray(event.items) ? event.items : [];
  if (event.before === null) {
    const main = $("main");
    const scroll = main.scrollTop;
    preserveFocus($("history-list"), () => {
      $("history-list").textContent = "";
      historyDays = new Map();
      historyIds = new Set();
      historyItems = [];
      for (const item of items) appendHistoryRow(item);
    }, { fallback: () => $("history-search") });
    main.scrollTop = historyResetScroll ? 0 : scroll;
    historyResetScroll = false;
  } else {
    for (const item of items) appendHistoryRow(item);
  }
  historyMore = !!event.more;
  const empty = $("history-empty");
  if (historyItems.length === 0) {
    empty.hidden = false;
    empty.textContent = historyQuery ? tr("No history items match your search.") : tr("No history yet.");
  } else {
    empty.hidden = true;
  }
  if (currentSection === "history") checkHistoryEnd();
}

function loadMoreHistory() {
  if (!historyMore || historyLoading || !historyLoaded) return;
  const last = historyItems[historyItems.length - 1];
  if (!last) return;
  historyResetScroll = false;
  requestHistory(historyQuery, last.at);
}

function checkHistoryEnd() {
  if (currentSection !== "history" || !historyMore || historyLoading || !historyLoaded) return;
  const sentinel = $("history-sentinel");
  const main = $("main");
  const rect = sentinel.getBoundingClientRect();
  const mainRect = main.getBoundingClientRect();
  if (rect.top <= mainRect.bottom + 200) loadMoreHistory();
}

function onHistoryChanged() {
  historyStale = true;
  if (currentSection === "history") {
    historyStale = false;
    historyResetScroll = false;
    requestHistory(historyQuery, null);
  }
}

$("history-search").addEventListener("input", () => {
  clearTimeout(searchTimer);
  searchTimer = setTimeout(() => {
    historyQuery = $("history-search").value.trim();
    historyStarted = true;
    historyStale = false;
    historyResetScroll = true;
    requestHistory(historyQuery, null);
  }, 200);
});
$("main").addEventListener("scroll", () => {
  if (currentSection === "history") checkHistoryEnd();
}, { passive: true });
if ("IntersectionObserver" in window) {
  new IntersectionObserver((entries) => {
    if (entries.some((e) => e.isIntersecting)) {
      if (currentSection === "history") checkHistoryEnd();
    }
  }, { root: $("main"), rootMargin: "200px" }).observe($("history-sentinel"));
}
$("clear-history-link").addEventListener("click", () => {
  setSection("settings", true);
  $("clear-data").scrollIntoView({ block: "start" });
  $("clear-history").focus({ preventScroll: true });
});

/* ---------- confirm dialog ---------- */

let confirmAction = null;
let confirmOpener = null;

function restoreConfirmFocus() {
  const opener = confirmOpener;
  confirmOpener = null;
  if (opener && opener.isConnected && !opener.disabled && opener.offsetParent !== null) {
    opener.focus({ preventScroll: true });
    return;
  }
  const heading = document.querySelector(".page-section:not([hidden]) h1");
  if (heading) heading.focus({ preventScroll: true });
}

function askConfirm(opts) {
  const dialog = $("confirm-dialog");
  if (dialog.open) dialog.close();
  const active = document.activeElement;
  confirmOpener = opts.opener || (active && active !== document.body ? active : null);
  $("confirm-title").textContent = opts.title;
  $("confirm-message").textContent = opts.message;
  $("confirm-ok").textContent = opts.okLabel;
  confirmAction = opts.onOk;
  if (typeof dialog.showModal === "function") dialog.showModal();
  else dialog.setAttribute("open", "");
  $("confirm-cancel").focus();
}

$("confirm-cancel").addEventListener("click", () => {
  const dialog = $("confirm-dialog");
  if (dialog.open) dialog.close();
});
$("confirm-ok").addEventListener("click", () => {
  const action = confirmAction;
  confirmAction = null;
  const dialog = $("confirm-dialog");
  if (dialog.open) dialog.close();
  if (action) action();
});
$("confirm-dialog").addEventListener("close", () => {
  confirmAction = null;
  restoreConfirmFocus();
});

/* ---------- bookmarks ---------- */

let bookmarkItems = [];
let openFolders = new Set();
let bookmarkEditor = null;

function normParent(parent) {
  return parent == null ? null : parent;
}
function isFolderItem(item) {
  return item.url == null;
}
function childrenOf(parentId) {
  return bookmarkItems.filter((it) => normParent(it.parent) === parentId);
}
function folderName(item) {
  return item.title && item.title.trim() ? item.title : tr("Untitled folder");
}

function chevronSvg() {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 16 16");
  svg.setAttribute("width", "10");
  svg.setAttribute("height", "10");
  svg.setAttribute("aria-hidden", "true");
  const path = document.createElementNS("http://www.w3.org/2000/svg", "path");
  path.setAttribute("d", "M5 3l6 5-6 5");
  path.setAttribute("fill", "none");
  path.setAttribute("stroke", "currentColor");
  path.setAttribute("stroke-width", "1.5");
  path.setAttribute("stroke-linecap", "round");
  path.setAttribute("stroke-linejoin", "round");
  svg.appendChild(path);
  return svg;
}

function bookmarkButton(label, action, onClick) {
  const btn = elem("button", "btn small", label);
  btn.type = "button";
  btn.dataset.action = action;
  btn.dataset.focus = action;
  btn.addEventListener("click", onClick);
  return btn;
}

function descendantIds(id) {
  const out = new Set();
  const stack = [id];
  while (stack.length) {
    const cur = stack.pop();
    for (const it of bookmarkItems) {
      if (normParent(it.parent) === cur && isFolderItem(it)) {
        out.add(it.id);
        stack.push(it.id);
      }
    }
  }
  return out;
}

function buildMoveSelect(item, currentParent) {
  const select = elem("select");
  select.name = "move";
  select.dataset.action = "move";
  select.dataset.focus = "move";
  select.setAttribute("aria-label", tr("Move to folder"));
  const placeholder = elem("option", null, tr("Move to…"));
  placeholder.value = "";
  select.appendChild(placeholder);
  if (currentParent !== null) {
    const top = elem("option", null, tr("Top level"));
    top.value = "top";
    select.appendChild(top);
  }
  const excluded = descendantIds(item.id);
  excluded.add(item.id);
  for (const it of bookmarkItems) {
    if (!isFolderItem(it)) continue;
    if (excluded.has(it.id) || it.id === currentParent) continue;
    const opt = elem("option", null, folderName(it));
    opt.value = String(it.id);
    select.appendChild(opt);
  }
  if (select.options.length <= 1) select.disabled = true;
  select.value = "";
  select.addEventListener("change", () => {
    if (select.value === "") return;
    const target = select.value === "top" ? null : Number(select.value);
    if (target !== null && !Number.isFinite(target)) { select.value = ""; return; }
    const targetSiblings = childrenOf(target);
    send({ type: "bookmark_move", id: item.id, parent: target, index: targetSiblings.length });
  });
  return select;
}

function buildBookmarkEditor() {
  const ed = bookmarkEditor;
  const box = elem("div", "bm-editor");
  box.dataset.editor = "1";

  const titleLabel = elem("label", "bm-field");
  titleLabel.appendChild(document.createTextNode(tr("Title")));
  const titleInput = elem("input");
  titleInput.type = "text";
  titleInput.value = ed.title;
  titleInput.dataset.focus = "title";
  titleInput.addEventListener("input", () => { ed.title = titleInput.value; });
  titleInput.addEventListener("keydown", (e) => {
    if (e.key === "Enter") { e.preventDefault(); saveBookmarkEditor(); }
  });
  titleLabel.appendChild(titleInput);
  box.appendChild(titleLabel);

  if (!ed.folder) {
    const urlLabel = elem("label", "bm-field");
    urlLabel.appendChild(document.createTextNode(tr("Address")));
    const urlInput = elem("input");
    urlInput.type = "text";
    urlInput.value = ed.url;
    urlInput.dataset.focus = "url";
    urlInput.addEventListener("input", () => { ed.url = urlInput.value; });
    urlInput.addEventListener("keydown", (e) => {
      if (e.key === "Enter") { e.preventDefault(); saveBookmarkEditor(); }
    });
    urlLabel.appendChild(urlInput);
    box.appendChild(urlLabel);
  }

  const buttons = elem("div", "bm-editor-buttons");
  const save = bookmarkButton(tr("Save"), "save", () => saveBookmarkEditor());
  const cancel = bookmarkButton(tr("Cancel"), "cancel", () => cancelBookmarkEditor());
  buttons.append(save, cancel);
  box.appendChild(buttons);

  box.addEventListener("keydown", (e) => {
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopPropagation();
      cancelBookmarkEditor();
    }
  });
  return box;
}

function buildBookmarkItem(item, siblings, index, parentId) {
  const folder = isFolderItem(item);
  const wrap = elem("div", "bm-item");
  wrap.dataset.row = String(item.id);
  const line = elem("div", "bm-line");
  const main = elem("div", "bm-main");

  if (folder) {
    const open = openFolders.has(item.id);
    const toggle = elem("button", "bm-toggle");
    toggle.type = "button";
    toggle.dataset.action = "toggle";
    toggle.dataset.focus = "toggle";
    toggle.setAttribute("aria-expanded", open ? "true" : "false");
    toggle.setAttribute("aria-label", tr(open ? "Close folder" : "Open folder"));
    toggle.appendChild(chevronSvg());
    toggle.addEventListener("click", () => {
      if (openFolders.has(item.id)) openFolders.delete(item.id);
      else openFolders.add(item.id);
      renderBookmarks();
    });
    main.appendChild(toggle);
  }

  const title = elem("span", "bm-title",
    item.title && item.title.trim() ? item.title
      : tr(folder ? "Untitled folder" : "Untitled bookmark"));
  main.appendChild(title);
  line.appendChild(main);

  if (!folder) {
    line.appendChild(elem("span", "bm-url", item.url || ""));
  }

  const actions = elem("div", "bm-actions");
  actions.appendChild(bookmarkButton(tr("Edit"), "edit", () => openBookmarkEditor(item)));
  const up = bookmarkButton(tr("Up"), "up", () => {
    send({ type: "bookmark_move", id: item.id, parent: parentId, index: index - 1 });
  });
  up.disabled = index === 0;
  const down = bookmarkButton(tr("Down"), "down", () => {
    send({ type: "bookmark_move", id: item.id, parent: parentId, index: index + 1 });
  });
  down.disabled = index >= siblings.length - 1;
  actions.append(up, down, buildMoveSelect(item, parentId));
  const del = bookmarkButton(tr("Delete"), "delete", (e) => deleteBookmark(item, e.currentTarget));
  del.classList.add("danger");
  actions.appendChild(del);
  line.appendChild(actions);
  wrap.appendChild(line);

  if (bookmarkEditor && !bookmarkEditor.isNew && bookmarkEditor.id === item.id) {
    wrap.appendChild(buildBookmarkEditor());
  }
  if (folder && openFolders.has(item.id)) {
    const kids = elem("div", "bm-children");
    const childItems = childrenOf(item.id);
    childItems.forEach((child, i) => {
      kids.appendChild(buildBookmarkItem(child, childItems, i, item.id));
    });
    wrap.appendChild(kids);
  }
  return wrap;
}

function renderBookmarks() {
  const tree = $("bookmark-tree");
  const main = $("main");
  const scroll = main.scrollTop;
  preserveFocus(tree, () => {
    tree.textContent = "";
    const top = childrenOf(null);
    top.forEach((item, i) => tree.appendChild(buildBookmarkItem(item, top, i, null)));
    if (bookmarkEditor && bookmarkEditor.isNew && bookmarkEditor.parent === null) {
      tree.appendChild(buildBookmarkEditor());
    }
  }, { fallback: () => $("new-folder-btn") });
  main.scrollTop = scroll;
  const empty = $("bookmark-empty");
  empty.hidden = bookmarkItems.length > 0 || !!bookmarkEditor;
}

function focusEditorTitle() {
  const input = $("bookmark-tree").querySelector('.bm-editor input[data-focus="title"]');
  if (input) {
    input.focus({ preventScroll: true });
    try { input.select(); } catch (e) { /* ignore */ }
  }
}

function openBookmarkEditor(item) {
  bookmarkEditor = {
    id: item.id,
    isNew: false,
    parent: normParent(item.parent),
    folder: isFolderItem(item),
    title: item.title || "",
    url: isFolderItem(item) ? "" : (item.url || ""),
  };
  renderBookmarks();
  focusEditorTitle();
}

function closeEditorFocus(ed) {
  if (ed && ed.id != null) {
    const tree = $("bookmark-tree");
    const rows = [...tree.querySelectorAll("[data-row]")];
    const row = rows.find((r) => r.dataset.row === String(ed.id));
    const btn = row && row.querySelector('[data-focus="edit"]');
    if (btn) {
      btn.focus({ preventScroll: true });
      return;
    }
  }
  const newBtn = $("new-folder-btn");
  if (newBtn) newBtn.focus({ preventScroll: true });
}

function cancelBookmarkEditor() {
  if (!bookmarkEditor) return;
  const ed = bookmarkEditor;
  bookmarkEditor = null;
  renderBookmarks();
  closeEditorFocus(ed);
}

function saveBookmarkEditor() {
  if (!bookmarkEditor) return;
  const ed = bookmarkEditor;
  const title = ed.title.trim();
  const url = ed.folder ? null : ed.url.trim();
  if (!title) {
    const input = $("bookmark-tree").querySelector('.bm-editor input[data-focus="title"]');
    if (input) input.focus();
    return;
  }
  if (!ed.folder && !url) {
    const input = $("bookmark-tree").querySelector('.bm-editor input[data-focus="url"]');
    if (input) input.focus();
    return;
  }
  send({ type: "bookmark_save", id: ed.id, parent: ed.parent, title, url });
  bookmarkEditor = null;
  renderBookmarks();
  closeEditorFocus(ed);
}

function deleteBookmark(item, opener) {
  const folder = isFolderItem(item);
  const hasChildren = bookmarkItems.some((it) => normParent(it.parent) === item.id);
  if (folder && hasChildren) {
    askConfirm({
      title: tr("Delete folder"),
      message: tr("Delete “{title}” and everything in it?", { title: folderName(item) }),
      okLabel: tr("Delete"),
      opener,
      onOk: () => send({ type: "bookmark_delete", id: item.id }),
    });
    return;
  }
  send({ type: "bookmark_delete", id: item.id });
}

function onImportDone(event) {
  const status = $("import-status");
  if (event.error) {
    status.textContent = tr("Couldn't import from Comet: {error}", { error: String(event.error) });
    return;
  }
  const added = typeof event.added === "number" ? event.added : 0;
  if (added === 1) status.textContent = tr("Added 1 bookmark.");
  else if (added > 1) status.textContent = tr("Added {n} bookmarks.", { n: added });
  else status.textContent = tr("No new bookmarks in Comet.");
}

$("new-folder-btn").addEventListener("click", () => {
  bookmarkEditor = { id: null, isNew: true, parent: null, folder: true, title: "", url: "" };
  renderBookmarks();
  focusEditorTitle();
});
$("import-bookmarks-btn").addEventListener("click", () => {
  $("import-status").textContent = tr("Importing from Comet…");
  send({ type: "bookmarks_import" });
});

/* ---------- downloads ---------- */

const downloadRows = new Map();

function createDownloadRow(id) {
  const row = elem("div", "row dl-row");
  row.dataset.row = String(id);
  const main = elem("div", "dl-main");
  const name = elem("div", "dl-name");
  const site = elem("div", "dl-site");
  main.append(name, site);

  const progress = elem("div", "dl-progress");
  progress.setAttribute("role", "progressbar");
  progress.setAttribute("aria-valuemin", "0");
  progress.setAttribute("aria-valuemax", "100");
  progress.setAttribute("aria-label", tr("Download progress"));
  const bar = elem("div", "dl-bar");
  progress.appendChild(bar);

  const meta = elem("div", "dl-meta");
  const status = elem("span", "dl-status");
  const size = elem("span", "dl-size");
  meta.append(status, size);

  const mk = (action, label) => {
    const btn = elem("button", "btn small", tr(label));
    btn.type = "button";
    btn.dataset.action = action;
    btn.dataset.focus = action;
    btn.addEventListener("click", () => send({ type: "download_action", id, action }));
    return btn;
  };
  const cancel = mk("cancel", "Cancel");
  const open = mk("open", "Open");
  const reveal = mk("reveal", IS_WINDOWS ? "Show in File Explorer" : "Show in Finder");
  const remove = mk("remove", "Remove");
  const actions = elem("div", "dl-actions");
  actions.append(cancel, open, reveal, remove);

  row.append(main, progress, meta, actions);
  return { el: row, name, site, progress, bar, status, size, cancel, open, reveal, remove };
}

function nextDownloadFocus(el) {
  const parent = el.parentElement;
  if (!parent) return null;
  const rows = [...parent.children];
  const idx = rows.indexOf(el);
  const nextRow = rows[idx + 1] || rows[idx - 1] || null;
  const btn = nextRow && nextRow.querySelector("button:not([hidden])");
  return btn || $("clear-downloads");
}

function updateDownloadRow(entry, item) {
  const active = document.activeElement;
  const hadFocus = entry.el.contains(active);
  entry.name.textContent = item.name || tr("Untitled file");
  entry.site.textContent = siteFromUrl(item.url);
  const state = typeof item.state === "string" ? item.state : "";
  entry.el.dataset.state = state;
  const running = state === "running" || state === "paused";
  const done = state === "done";
  const received = typeof item.received === "number" ? item.received : 0;
  const total = typeof item.total === "number" ? item.total : null;

  let statusText = "";
  if (state === "running") statusText = tr("Downloading");
  else if (state === "paused") statusText = tr("Paused");
  else if (state === "done") statusText = tr("Done");
  else if (state === "failed") statusText = tr("Download failed.");
  else if (state === "cancelled") statusText = tr("Cancelled");
  else if (state === "missing") statusText = tr("The file was moved or deleted.");
  else statusText = state;
  entry.status.textContent = statusText;

  entry.cancel.hidden = !running;
  entry.open.hidden = !done;
  entry.reveal.hidden = !done;
  entry.remove.hidden = running;
  entry.progress.hidden = !running;

  if (running) {
    if (total != null && total > 0) {
      const pct = Math.max(0, Math.min(100, Math.round(received * 100 / total)));
      entry.progress.classList.remove("indeterminate");
      entry.progress.setAttribute("aria-valuenow", String(pct));
      const text = tr("{size} of {total}", { size: formatBytes(received), total: formatBytes(total) });
      entry.progress.setAttribute("aria-valuetext", text);
      entry.bar.style.width = pct + "%";
      entry.size.textContent = text;
    } else {
      entry.progress.classList.add("indeterminate");
      entry.progress.removeAttribute("aria-valuenow");
      entry.progress.setAttribute("aria-valuetext", formatBytes(received));
      entry.bar.style.width = "100%";
      entry.size.textContent = tr("{size} downloaded", { size: formatBytes(received) });
    }
  } else {
    entry.progress.classList.remove("indeterminate");
    entry.progress.removeAttribute("aria-valuenow");
    const finalSize = total != null ? total : received;
    entry.size.textContent = finalSize > 0 ? formatBytes(finalSize) : "";
  }

  if (hadFocus && active.hidden) {
    const next = entry.el.querySelector("button:not([hidden])") || nextDownloadFocus(entry.el);
    if (next) next.focus({ preventScroll: true });
  }
}

function onDownloads(event) {
  const items = Array.isArray(event.items) ? event.items : [];
  const list = $("download-list");
  const seen = new Set();
  let removedFocus = null;

  items.forEach((item, idx) => {
    if (!item || typeof item !== "object" || item.id == null) return;
    seen.add(item.id);
    let entry = downloadRows.get(item.id);
    if (!entry) {
      entry = createDownloadRow(item.id);
      downloadRows.set(item.id, entry);
    }
    updateDownloadRow(entry, item);
    const current = list.children[idx] || null;
    if (current !== entry.el) list.insertBefore(entry.el, current);
  });

  for (const [id, entry] of [...downloadRows]) {
    if (seen.has(id)) continue;
    const rows = [...list.children];
    const idx = rows.indexOf(entry.el);
    if (entry.el.contains(document.activeElement)) removedFocus = { idx };
    entry.el.remove();
    downloadRows.delete(id);
  }

  if (removedFocus) {
    const rows = [...list.children];
    const target = rows[Math.min(removedFocus.idx, rows.length - 1)];
    const btn = target && target.querySelector("button:not([hidden])");
    const fallback = btn || $("clear-downloads") || $("downloads-heading");
    if (fallback && typeof fallback.focus === "function") fallback.focus({ preventScroll: true });
  }

  $("downloads-empty").hidden = items.length > 0;
}

$("clear-downloads").addEventListener("click", () => send({ type: "downloads_clear" }));

/* ---------- settings ---------- */

let lastSettings = {};
let sitesRequested = false;
// Other tabs store data while this one is in the back.
document.addEventListener("visibilitychange", () => {
  if (!document.hidden && !IS_WINDOWS && currentSection === "settings") send({ type: "sites_get" });
});
let sitesItems = [];
let agentSig = null;
let extSig = null;
const siteCache = {};
let lastAgents = [];
let lastApiConnections = [];
let apiEditor = null; // { mode: "add"|"edit", preset, id, origUrl, hasKey, opener }

const API_PRESETS = {
  opencode_go: {
    name: "OpenCode Go",
    base_url: "https://opencode.ai/inference/go/openai/v1",
    keyMode: "required",
  },
  ollama: {
    name: "Ollama",
    base_url: "http://127.0.0.1:11434/v1",
    keyMode: "none",
  },
  other: {
    name: "",
    base_url: "",
    keyMode: "optional",
  },
};

function apiUrlOrigin(raw) {
  try {
    const url = new URL(String(raw || "").trim());
    if (url.protocol !== "http:" && url.protocol !== "https:") return null;
    return url.origin;
  } catch (e) {
    return null;
  }
}

function apiHostLabel(raw) {
  try {
    const url = new URL(raw);
    return url.host || raw;
  } catch (e) {
    return raw || "";
  }
}

const SITE_LISTS = {
  never_sleep: { list: "never-sleep-list", input: "never-sleep-input" },
  ads_allowed_sites: { list: "ads-allowed-list", input: "ads-allowed-input" },
  cookies_blocked_sites: { list: "cookies-blocked-list", input: "cookies-blocked-input" },
};
const CLEAR_LABELS = {
  history: "browsing history",
  cookies: "cookies and site data",
  cache: "cache",
};

function currentSites(key) {
  const value = lastSettings ? lastSettings[key] : null;
  return Array.isArray(value) ? value.slice() : [];
}

function renderSiteList(key, sites) {
  const container = $(SITE_LISTS[key].list);
  const sig = JSON.stringify(sites);
  if (siteCache[key] === sig) return;
  siteCache[key] = sig;
  preserveFocus(container, () => {
    container.textContent = "";
    if (!sites.length) {
      container.appendChild(elem("div", "hint", tr("No sites in this list.")));
      return;
    }
    sites.forEach((site, i) => {
      const row = elem("div", "site-row");
      row.dataset.row = String(i);
      row.appendChild(elem("span", "site-name", String(site)));
      const btn = elem("button", "btn small", tr("Remove"));
      btn.type = "button";
      btn.dataset.action = "remove";
      btn.dataset.focus = "remove";
      btn.setAttribute("aria-label", tr("Remove site"));
      btn.addEventListener("click", () => {
        const next = currentSites(key).filter((s) => s !== site);
        send({ type: "settings_set", key, value: next });
      });
      row.appendChild(btn);
      container.appendChild(row);
    });
  }, { fallback: () => $(SITE_LISTS[key].input) });
}

function addSite(key) {
  const input = $(SITE_LISTS[key].input);
  const site = normalizeSite(input.value);
  if (!site) { input.focus(); return; }
  input.value = "";
  input.focus();
  const sites = currentSites(key);
  if (sites.includes(site)) return;
  sites.push(site);
  send({ type: "settings_set", key, value: sites });
}

function renderAgents(agents, apiConnections, selected) {
  const container = $("agent-options");
  const list = Array.isArray(agents) ? agents : [];
  const conns = Array.isArray(apiConnections) ? apiConnections : [];
  lastAgents = list;
  lastApiConnections = conns;

  // Close editor if the edited connection was removed from another window.
  if (apiEditor && apiEditor.mode === "edit" && !conns.some((c) => c.id === apiEditor.id)) {
    closeApiEditor(false);
  }
  const addBtn = $("add-api-conn-btn");
  if (addBtn) addBtn.disabled = conns.length >= 20;

  const sig =
    JSON.stringify(list.map((a) => [a.id, a.name, !!a.found])) +
    "|" +
    JSON.stringify(conns.map((c) => [c.id, c.name, c.base_url, c.model, !!c.has_key])) +
    "|" +
    String(selected);
  if (agentSig === sig) {
    for (const input of container.querySelectorAll('input[type="radio"]')) {
      input.checked = input.value === selected;
    }
    return;
  }
  agentSig = sig;
  preserveFocus(container, () => {
    container.textContent = "";
    list.forEach((agent, i) => {
      const label = elem("label", "radio-row");
      label.dataset.row = String(agent.id);
      const input = elem("input");
      input.type = "radio";
      input.name = "agent";
      input.value = String(agent.id);
      input.id = "agent-opt-" + i;
      input.dataset.focus = "agent";
      input.checked = agent.id === selected;
      input.disabled = !agent.found;
      label.appendChild(input);
      label.appendChild(elem("span", null, agent.name || String(agent.id)));
      if (!agent.found) {
        label.appendChild(elem("span", "hint", tr("Not installed")));
      }
      container.appendChild(label);
    });
    conns.forEach((conn, idx) => {
      const row = elem("div", "agent-conn-row");
      row.dataset.row = String(conn.id);

      const label = elem("label", "radio-row agent-conn-label");
      const input = elem("input");
      input.type = "radio";
      input.name = "agent";
      input.value = String(conn.id);
      input.id = "agent-api-" + idx;
      input.dataset.focus = "agent";
      input.checked = conn.id === selected;
      label.appendChild(input);

      const meta = elem("span", "agent-conn-meta");
      meta.appendChild(elem("span", null, conn.name || String(conn.id)));
      const parts = [apiHostLabel(conn.base_url)];
      if (conn.model) parts.push(conn.model);
      parts.push(tr(conn.has_key ? "Key saved" : "No key"));
      meta.appendChild(elem("span", "agent-conn-sub", parts.filter(Boolean).join(" · ")));
      label.appendChild(meta);
      row.appendChild(label);

      const btns = elem("div", "agent-conn-btns");
      const editBtn = elem("button", "btn small", tr("Edit"));
      editBtn.type = "button";
      editBtn.dataset.focus = "edit";
      editBtn.setAttribute("aria-label", tr("Edit {name}", { name: conn.name }));
      editBtn.addEventListener("click", (e) => openApiEditorEdit(conn, e.currentTarget));

      const removeBtn = elem("button", "btn small danger", tr("Remove"));
      removeBtn.type = "button";
      removeBtn.dataset.focus = "remove";
      removeBtn.setAttribute("aria-label", tr("Remove {name}", { name: conn.name }));
      removeBtn.addEventListener("click", (e) => {
        askConfirm({
          title: tr("Remove connection"),
          message: tr("Remove “{name}”? Its saved key will be deleted.", { name: conn.name }),
          okLabel: tr("Remove"),
          opener: e.currentTarget,
          onOk: () => send({ type: "api_connection_delete", id: conn.id }),
        });
      });

      btns.append(editBtn, removeBtn);
      row.appendChild(btns);
      container.appendChild(row);
    });
  }, { fallback: () => $("add-api-conn-btn") || container });
  $("agent-empty").hidden = list.length > 0 || conns.length > 0;
}

function setApiEditorError(msg) {
  const el = $("api-conn-error");
  if (!msg) {
    el.textContent = "";
    el.hidden = true;
  } else {
    el.textContent = msg;
    el.hidden = false;
  }
}

function updateApiOriginWarning() {
  const warn = $("api-conn-origin-warn");
  const keyInput = $("api-conn-key");
  const clearWrap = $("api-conn-clear-wrap");
  if (!apiEditor || apiEditor.mode !== "edit" || !apiEditor.hasKey) {
    warn.hidden = true;
    warn.textContent = "";
    return;
  }
  const orig = apiUrlOrigin(apiEditor.origUrl);
  const next = apiUrlOrigin($("api-conn-url").value);
  const changed = !!(orig && next && orig !== next);
  if (changed) {
    warn.textContent = tr(
      "Changing the address origin deletes the saved key. Paste the key again for the new address."
    );
    warn.hidden = false;
    keyInput.placeholder = tr("Paste API key");
    clearWrap.hidden = true;
    $("api-conn-clear-key").checked = false;
  } else {
    warn.hidden = true;
    warn.textContent = "";
    keyInput.placeholder = tr("Leave blank to keep saved key");
    clearWrap.hidden = false;
  }
}

function applyApiPreset(presetKey) {
  if (!apiEditor || apiEditor.mode !== "add") return;
  const preset = API_PRESETS[presetKey] || API_PRESETS.other;
  apiEditor.preset = presetKey;
  for (const btn of document.querySelectorAll("[data-api-preset]")) {
    btn.setAttribute("aria-pressed", btn.dataset.apiPreset === presetKey ? "true" : "false");
  }
  $("api-conn-name").value = preset.name;
  $("api-conn-url").value = preset.base_url;
  $("api-conn-key").value = "";
  $("api-conn-model").value = "";
  $("api-conn-clear-key").checked = false;
  $("api-conn-clear-wrap").hidden = true;
  $("api-conn-origin-warn").hidden = true;
  setApiEditorError("");

  const noKey = preset.keyMode === "none";
  $("api-conn-key-wrap").hidden = noKey;
  $("api-conn-no-key-hint").hidden = !noKey;
  const keyHint = $("api-conn-key-hint");
  const keyStoreHint = tr(
    IS_WINDOWS ? "Stored in Windows Credential Manager." : "Stored in macOS Keychain."
  );
  if (preset.keyMode === "required") {
    $("api-conn-key-label").textContent = tr("API key");
    $("api-conn-key").placeholder = tr("Paste API key");
    keyHint.textContent = keyStoreHint;
    keyHint.hidden = false;
  } else if (preset.keyMode === "optional") {
    $("api-conn-key-label").textContent = tr("API key (optional)");
    $("api-conn-key").placeholder = tr("Optional");
    keyHint.textContent = keyStoreHint;
    keyHint.hidden = false;
  } else {
    keyHint.hidden = true;
  }
}

function openApiEditorAdd(opener) {
  apiEditor = {
    mode: "add",
    preset: "opencode_go",
    id: null,
    origUrl: "",
    hasKey: false,
    opener: opener || $("add-api-conn-btn"),
  };
  $("api-conn-status").textContent = "";
  $("api-presets-row").hidden = false;
  applyApiPreset("opencode_go");
  $("api-conn-editor").hidden = false;
  $("api-conn-key").focus({ preventScroll: true });
}

function openApiEditorEdit(conn, opener) {
  apiEditor = {
    mode: "edit",
    preset: null,
    id: conn.id,
    origUrl: conn.base_url,
    hasKey: !!conn.has_key,
    opener: opener || null,
  };
  $("api-conn-status").textContent = "";
  $("api-presets-row").hidden = true;
  $("api-conn-key-wrap").hidden = false;
  $("api-conn-no-key-hint").hidden = true;
  $("api-conn-name").value = conn.name || "";
  $("api-conn-url").value = conn.base_url || "";
  $("api-conn-key").value = "";
  $("api-conn-model").value = conn.model || "";
  $("api-conn-clear-key").checked = false;
  $("api-conn-key-label").textContent = tr("API key (optional)");
  setApiEditorError("");

  const keyHint = $("api-conn-key-hint");
  if (conn.has_key) {
    keyHint.textContent = tr(
      "Key saved. A key belongs to one origin: changing scheme, host or port deletes it."
    );
    keyHint.hidden = false;
    $("api-conn-key").placeholder = tr("Leave blank to keep saved key");
    $("api-conn-clear-wrap").hidden = false;
  } else {
    keyHint.textContent = tr("No key saved.");
    keyHint.hidden = false;
    $("api-conn-key").placeholder = tr("Optional");
    $("api-conn-clear-wrap").hidden = true;
  }
  updateApiOriginWarning();
  $("api-conn-editor").hidden = false;
  $("api-conn-name").focus({ preventScroll: true });
}

function closeApiEditor(restoreFocus = true) {
  const ed = apiEditor;
  apiEditor = null;
  endApiSaving();
  $("api-conn-key").value = "";
  $("api-conn-clear-key").checked = false;
  setApiEditorError("");
  $("api-conn-origin-warn").hidden = true;
  $("api-conn-editor").hidden = true;
  if (restoreFocus && ed) {
    let target = ed.opener;
    if ((!target || !target.isConnected || target.disabled) && ed.id) {
      const row = $("agent-options").querySelector('[data-row="' + ed.id + '"]');
      target = row && row.querySelector('[data-focus="edit"]');
    }
    if (!target || !target.isConnected || target.disabled) target = $("add-api-conn-btn");
    if (target && typeof target.focus === "function") target.focus({ preventScroll: true });
  }
}

function saveApiEditor() {
  if (!apiEditor) return;
  const name = $("api-conn-name").value.trim();
  const baseUrl = $("api-conn-url").value.trim();
  const model = $("api-conn-model").value.trim();
  const rawKey = $("api-conn-key").value.trim();
  const clearKey = $("api-conn-clear-key").checked;

  if (!name) {
    setApiEditorError(tr("Enter a name."));
    $("api-conn-name").focus();
    return;
  }
  if (!baseUrl) {
    setApiEditorError(tr("Enter an https:// address (or http:// for localhost)."));
    $("api-conn-url").focus();
    return;
  }
  if (apiEditor.mode === "add" && apiEditor.preset === "opencode_go" && !rawKey) {
    setApiEditorError(tr("Paste your API key."));
    $("api-conn-key").focus();
    return;
  }
  setApiEditorError("");
  const msg = {
    type: "api_connection_save",
    id: apiEditor.mode === "edit" ? apiEditor.id : null,
    name,
    base_url: baseUrl,
    model,
    clear_key: apiEditor.mode === "edit" ? clearKey : false,
  };
  if (apiEditor.mode === "add" && apiEditor.preset === "ollama") {
    msg.key = null;
  } else if (rawKey) {
    msg.key = rawKey;
  } else {
    msg.key = null;
  }
  // macOS may be asking for permission; the result event ends this state.
  $("api-conn-save").disabled = true;
  $("api-conn-save").textContent = tr("Saving…");
  send(msg);
}

function endApiSaving() {
  $("api-conn-save").disabled = false;
  $("api-conn-save").textContent = tr("Save");
}

function onApiConnectionResult(event) {
  endApiSaving();
  if (event.ok) {
    $("api-conn-key").value = "";
    closeApiEditor(true);
    if (event.origin_changed && event.key_cleared) {
      $("api-conn-status").textContent = tr(
        "Saved. The old key was deleted because the address origin changed."
      );
    } else {
      $("api-conn-status").textContent = tr("Saved.");
    }
  } else {
    setApiEditorError(event.error || tr("Check the connection details."));
  }
}

function renderExtensions(extensions) {
  const container = $("extension-options");
  const list = Array.isArray(extensions) ? extensions : [];
  const sig = JSON.stringify(list.map((x) => [x.id, x.name, !!x.on, !!x.busy]));
  if (extSig === sig) return;
  extSig = sig;
  preserveFocus(container, () => {
    container.textContent = "";
    list.forEach((ext, i) => {
      const label = elem("label", "check-row");
      label.dataset.row = String(i);
      const input = elem("input");
      input.type = "checkbox";
      input.id = "ext-opt-" + i;
      input.value = String(ext.id);
      input.dataset.focus = "ext";
      input.checked = !!ext.on;
      input.disabled = !!ext.busy;
      label.appendChild(input);
      label.appendChild(elem("span", null, ext.name || String(ext.id)));
      container.appendChild(label);
    });
  }, { fallback: () => container });
  $("extension-empty").hidden = list.length > 0;
}

function renderSites() {
  const container = $("sites-data-list");
  const filter = $("sites-filter");
  const q = filter.value.trim().toLowerCase();
  preserveFocus(container, () => {
    container.textContent = "";
    const shown = sitesItems.filter((s) => typeof s === "string" && s.toLowerCase().includes(q));
    if (!shown.length) {
      container.appendChild(elem("div", "hint",
        sitesItems.length ? tr("No sites match the filter.") : tr("No sites with data.")));
      return;
    }
    shown.forEach((site, i) => {
      const row = elem("div", "site-row");
      row.dataset.row = String(i);
      row.appendChild(elem("span", "site-name", site));
      const btn = elem("button", "btn small", tr("Delete"));
      btn.type = "button";
      btn.dataset.action = "remove";
      btn.dataset.focus = "remove";
      btn.setAttribute("aria-label", tr("Delete site data"));
      btn.addEventListener("click", () => send({ type: "site_delete", site }));
      row.appendChild(btn);
      container.appendChild(row);
    });
  }, { fallback: () => filter });
}

function revertSetting(key, el) {
  const value = lastSettings ? lastSettings[key] : undefined;
  if (value === undefined) return;
  if (el.type === "checkbox") el.checked = !!value;
  else el.value = String(value);
}

function syncSwatchGroup(key, value) {
  const group = document.querySelector(`[data-swatch-group="${key}"]`);
  if (!group) return;
  for (const input of group.querySelectorAll('input[type="radio"]')) {
    input.checked = input.value === value;
  }
}

function onSettings(event) {
  lastSettings = event.values && typeof event.values === "object" ? event.values : {};
  const values = lastSettings;
  for (const el of document.querySelectorAll("[data-setting]")) {
    const key = el.dataset.setting;
    if (!Object.hasOwn(values, key)) continue;
    if (el.type === "checkbox") el.checked = !!values[key];
    else el.value = String(values[key]);
  }
  syncSwatchGroup("color_theme", normalizeColorTheme(values.color_theme));
  syncSwatchGroup("wallpaper", normalizeWallpaper(values.wallpaper));
  const shownDir = typeof event.download_dir_shown === "string" ? event.download_dir_shown : "";
  $("download-dir-shown").textContent = shownDir || tr("Default folder");
  renderAgents(event.agents || [], event.api_connections || [], values.agent);
  renderExtensions(event.extensions || []);
  renderSiteList("never_sleep", Array.isArray(values.never_sleep) ? values.never_sleep : []);
  renderSiteList("ads_allowed_sites", Array.isArray(values.ads_allowed_sites) ? values.ads_allowed_sites : []);
  renderSiteList("cookies_blocked_sites", Array.isArray(values.cookies_blocked_sites) ? values.cookies_blocked_sites : []);
}

function onSites(event) {
  sitesItems = Array.isArray(event.items) ? event.items : [];
  renderSites();
}

function onDataCleared(event) {
  const status = $("clear-status");
  status.textContent = event.ok ? tr("Cleared.") : tr("Couldn't clear. Try again.");
  if (event.ok) {
    historyStale = true;
    if (!IS_WINDOWS) send({ type: "sites_get" });
  }
}

for (const el of document.querySelectorAll("[data-setting]")) {
  const key = el.dataset.setting;
  el.addEventListener("change", () => {
    let value;
    if (el.type === "checkbox") {
      value = el.checked;
    } else if (el.type === "number") {
      let n = Number(el.value);
      if (el.value === "" || !Number.isFinite(n)) { revertSetting(key, el); return; }
      n = Math.round(n);
      if (n < 0) n = 0;
      if (n > 1440) n = 1440;
      if (el.value !== String(n)) el.value = String(n);
      value = n;
    } else {
      value = el.value;
    }
    send({ type: "settings_set", key, value });
  });
}

for (const btn of document.querySelectorAll("[data-site-add]")) {
  const key = btn.dataset.siteAdd;
  btn.addEventListener("click", () => addSite(key));
}
for (const input of document.querySelectorAll("[data-site-input]")) {
  const key = input.dataset.siteInput;
  input.addEventListener("keydown", (e) => {
    if (e.key === "Enter") {
      e.preventDefault();
      addSite(key);
    }
  });
}

for (const group of document.querySelectorAll("[data-swatch-group]")) {
  const key = group.dataset.swatchGroup;
  group.addEventListener("change", (e) => {
    const input = e.target.closest('input[type="radio"]');
    if (!input || input.disabled) return;
    send({ type: "settings_set", key, value: input.value });
  });
}

$("agent-options").addEventListener("change", (e) => {
  const input = e.target.closest('input[type="radio"]');
  if (!input || input.disabled) return;
  send({ type: "settings_set", key: "agent", value: input.value });
});
$("add-api-conn-btn").addEventListener("click", (e) => openApiEditorAdd(e.currentTarget));
for (const btn of document.querySelectorAll("[data-api-preset]")) {
  btn.addEventListener("click", () => {
    applyApiPreset(btn.dataset.apiPreset);
    if (btn.dataset.apiPreset === "opencode_go") $("api-conn-key").focus();
    else if (btn.dataset.apiPreset === "other") $("api-conn-name").focus();
    else $("api-conn-model").focus();
  });
}
$("api-conn-url").addEventListener("input", () => updateApiOriginWarning());
$("api-conn-save").addEventListener("click", () => saveApiEditor());
$("api-conn-cancel").addEventListener("click", () => closeApiEditor(true));
$("api-conn-editor").addEventListener("keydown", (e) => {
  if (e.key === "Escape") {
    e.preventDefault();
    e.stopPropagation();
    closeApiEditor(true);
  } else if (e.key === "Enter" && e.target.tagName === "INPUT" && e.target.type !== "checkbox") {
    e.preventDefault();
    saveApiEditor();
  }
});
$("extension-options").addEventListener("change", (e) => {
  const input = e.target.closest('input[type="checkbox"]');
  if (!input || input.disabled) return;
  send({ type: "extension_set", id: input.value, on: input.checked });
});
$("choose-download-dir").addEventListener("click", () => send({ type: "choose_download_dir" }));
$("sites-filter").addEventListener("input", () => renderSites());

$("clear-data-btn").addEventListener("click", (e) => {
  const boxes = [...document.querySelectorAll("[data-clear]")].filter((b) => b.checked);
  const status = $("clear-status");
  if (!boxes.length) {
    status.textContent = tr("Choose what to clear first.");
    $("clear-history").focus();
    return;
  }
  const what = boxes.map((b) => b.dataset.clear);
  const period = $("clear-period").value;
  const labels = what.map((w) => tr(CLEAR_LABELS[w] || w));
  const opt = $("clear-period").selectedOptions[0];
  const periodLabel = opt ? opt.textContent : period;
  askConfirm({
    title: tr("Clear data"),
    message: tr("Clear {what}? Period: {period}. This cannot be undone.", {
      what: labels.join(", "),
      period: periodLabel,
    }),
    okLabel: tr("Clear"),
    opener: e.currentTarget,
    onOk: () => {
      $("clear-status").textContent = "";
      send({ type: "clear_data", what, period });
    },
  });
});

/* ---------- host messages ---------- */

window.__lume_receive = (event) => {
  if (!event || typeof event !== "object") return;
  switch (event.type) {
    case "section":
      setSection(
        typeof event.name === "string" ? event.name : "history",
        true,
        typeof event.anchor === "string" ? event.anchor : null
      );
      break;
    case "appearance":
      applyAppearance(event);
      break;
    case "history":
      onHistory(event);
      break;
    case "history_changed":
      onHistoryChanged();
      break;
    case "bookmarks":
      bookmarkItems = Array.isArray(event.items) ? event.items.filter((i) => i && typeof i === "object") : [];
      renderBookmarks();
      break;
    case "import_done":
      onImportDone(event);
      break;
    case "downloads":
      onDownloads(event);
      break;
    case "settings":
      onSettings(event);
      break;
    case "api_connection_result":
      onApiConnectionResult(event);
      break;
    case "sites":
      onSites(event);
      break;
    case "data_cleared":
      onDataCleared(event);
      break;
  }
};

send({ type: "ready" });
const initialHash = location.hash.slice(1);
if (SECTIONS.includes(initialHash)) setSection(initialHash, false);
else setSection("history", true);
