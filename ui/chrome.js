"use strict";
// Chrome behaviour. Page-derived strings are only ever assigned via
// textContent / value properties, never innerHTML (T-01-03).
const $ = (id) => document.getElementById(id);
const addressEl = $("address");
const tabStripEl = $("tab-strip");
const pinnedTabsEl = $("pinned-tabs");
const tabsEl = $("tabs");
const newTabBtn = $("new-tab-btn");
const navGroupEl = $("nav-group");
const insertEl = $("insert-indicator");
const layoutBtn = $("layout-btn");
const progressEl = $("progress");
const progressFill = $("progress-fill");
const reloadStopBtn = $("reload-stop-btn");
const reloadIcon = $("reload-icon");
const stopIcon = $("stop-icon");
const searchIcon = $("search-icon");
const lockIcon = $("lock-icon");
const notSecure = $("not-secure-label");
const zoomBtn = $("zoom-indicator");
const bookmarkBtn = $("bookmark-btn");
const bookmarksBarEl = $("bookmarks-bar");
const bookmarksSideToggle = $("bookmarks-side-toggle");
const bookmarksListEl = $("bookmarks-list");
const bookmarksOverflowBtn = $("bookmarks-overflow-btn");
const privatePill = $("private-pill");
const externalPill = $("external-pill");
const chatBtn = $("chat-btn");
const blockerBtn = $("blocker-btn");
const extensionsBtn = $("extensions-btn");
const downloadsBtn = $("downloads-btn");
const menuBtn = $("menu-btn");
if (typeof LUME_WINDOWS !== "undefined" && LUME_WINDOWS && menuBtn) {
  menuBtn.hidden = false;
}
const summarizeBtn = $("summarize-btn");
const summarizeReason = $("summarize-reason");
const chatReason = $("chat-reason");
const waitingDot = $("waiting-dot");
let panelOpen = false;
let panelWaiting = false;
let sideMode = false;
let suggestOpen = false; // applyLayout reads it while this script starts
let bookmarksVisible = false;
let bookmarksSideOpen = false;
let bookmarkItems = [];
let bookmarkOverflowIds = [];
let bmFocusIndex = 0;
function syncBookmarksSideVisibility() {
  if (bookmarksSideToggle) {
    bookmarksSideToggle.setAttribute("aria-expanded", bookmarksSideOpen ? "true" : "false");
  }
  if (bookmarksListEl) {
    bookmarksListEl.hidden = sideMode && !bookmarksSideOpen;
  }
  if (bookmarksBarEl) {
    if (sideMode) bookmarksBarEl.removeAttribute("role");
    else bookmarksBarEl.setAttribute("role", "toolbar");
  }
}
function applyBookmarksSideOpen(open) {
  bookmarksSideOpen = !!open;
  syncBookmarksSideVisibility();
  syncBookmarkTabIndex();
}
function applyBookmarksBarVisible(visible) {
  bookmarksVisible = !!visible;
  document.body.classList.toggle("has-bookmarks-bar", bookmarksVisible);
  if (bookmarksBarEl) bookmarksBarEl.hidden = !bookmarksVisible;
}
function applyLayout(isSide) {
  sideMode = !!isSide;
  document.body.classList.toggle("side", sideMode);
  if (tabStripEl) tabStripEl.setAttribute("aria-orientation", sideMode ? "vertical" : "horizontal");
  if (layoutBtn) {
    const label = tr(sideMode ? "Tabs on top" : "Tabs on the side");
    layoutBtn.setAttribute("aria-label", label);
    layoutBtn.title = tr(sideMode ? "Tabs on top (⌘⇧L)" : "Tabs on the side (⌘⇧L)");
  }
  // Pinned tiles sit between navigation and Bookmarks in side mode, and first
  // in the tab strip in top mode. Status pills move between rows too.
  if (sideMode) {
    if (pinnedTabsEl && bookmarksBarEl && bookmarksBarEl.parentNode) {
      bookmarksBarEl.parentNode.insertBefore(pinnedTabsEl, bookmarksBarEl);
    }
    if (navGroupEl) {
      if (privatePill) navGroupEl.appendChild(privatePill);
      if (externalPill) navGroupEl.appendChild(externalPill);
    }
  } else if (tabStripEl) {
    if (pinnedTabsEl && tabsEl) tabStripEl.insertBefore(pinnedTabsEl, tabsEl);
    if (newTabBtn) {
      if (privatePill) tabStripEl.insertBefore(privatePill, newTabBtn);
      if (externalPill) tabStripEl.insertBefore(externalPill, newTabBtn);
    }
  }
  insertEl.hidden = true;
  insertEl.style.left = "";
  insertEl.style.top = "";
  insertEl.style.width = "";
  insertEl.style.height = "";
  const activeEl = document.querySelector(".tab.active");
  if (activeEl) activeEl.scrollIntoView({ block: "nearest", inline: "nearest" });
  syncBookmarksSideVisibility();
  layoutBookmarksOverflow();
  if (suggestOpen) {
    positionSuggestions();
    requestAnimationFrame(positionSuggestions);
  }
}
function applySummarizeState(enabled, reason) {
  if (!summarizeBtn) return;
  summarizeBtn.setAttribute("aria-disabled", enabled ? "false" : "true");
  summarizeBtn.classList.toggle("disabled", !enabled);
  if (reason) {
    summarizeBtn.title = reason;
    if (summarizeReason) summarizeReason.textContent = reason;
  } else {
    summarizeBtn.title = tr("Summarize this page (⌘⇧S)");
    if (summarizeReason) summarizeReason.textContent = "";
  }
}
function applyPanelWaiting() {
  if (waitingDot) waitingDot.hidden = !(panelWaiting && !panelOpen);
  if (chatBtn && chatBtn.getAttribute("aria-disabled") !== "true") {
    chatBtn.setAttribute("aria-label", tr(panelWaiting ? "Agent chat: waiting for your answer" : "Agent chat"));
    chatBtn.title = tr(panelWaiting ? "Agent chat: waiting for your answer (⌘⇧A)" : "Agent chat (⌘⇧A)");
  }
}
const COLOR_THEMES = new Set(["lume", "graphite", "forest", "sunset", "rose"]);
function applyAppearance(event) {
  const color = typeof event.color_theme === "string" && COLOR_THEMES.has(event.color_theme)
    ? event.color_theme
    : "lume";
  document.documentElement.dataset.color = color;
}
function applyPrivate(isPrivate) {
  document.body.classList.toggle("private", !!isPrivate);
  if (privatePill) privatePill.hidden = !isPrivate;
  extensionsBtn.setAttribute("aria-disabled", isPrivate ? "true" : "false");
  extensionsBtn.title = tr(isPrivate ? "Extensions are not available in a private window" : "Extensions");
  if (summarizeBtn) {
    summarizeBtn.setAttribute("aria-disabled", isPrivate ? "true" : "false");
    if (isPrivate) {
      summarizeBtn.title = tr("Summarize is not available in a private window");
      if (summarizeReason) summarizeReason.textContent = summarizeBtn.title;
    }
  }
  if (chatBtn) {
    // No `disabled` attribute: the tooltip reason must still show.
    chatBtn.setAttribute("aria-disabled", isPrivate ? "true" : "false");
    if (isPrivate) {
      chatBtn.setAttribute("aria-pressed", "false");
      chatBtn.title = tr("Agent chat is not available in a private window");
      if (chatReason) chatReason.textContent = chatBtn.title;
    } else {
      if (chatReason) chatReason.textContent = "";
      applyPanelWaiting();
    }
  }
}
// Initial payload: host puts ?private=1, ?side=1, and ?bar=1 on the chrome URL
// so theme, pill, layout, and bookmarks bar height are right before any IPC event arrives.
const initParams = new URLSearchParams(location.search);
applyPrivate(initParams.has("private"));
applyBookmarksBarVisible(initParams.has("bar"));
applyLayout(initParams.has("side"));
const cheatEl = $("cheat-sheet");
const cheatRowsEl = $("cheat-rows");
const suggestionsEl = $("suggestions");

const SUGGEST_INTERVAL_MS = 60;
let suggestItems = [];
let suggestIndex = -1;
let suggestTyped = "";
let suggestReqId = 0;
let suggestTimer = null;
let suggestPendingText = null;
let suggestLastSentAt = 0;
let suggestHostActive = false;
let suggestComposing = false;
let suggestJustEndedComp = false;

let tabs = new Map(); // id -> TabInfo snapshot from host
let groups = new Map(); // id -> GroupInfo snapshot from host
let canPin = false;
let activeId = null;
let loading = false;
let progress = null;
// Per-tab unsubmitted address text (T-02-03): keyed by TabId, cleared on
// Enter/Esc/navigation in that tab. In-memory chrome state only.
const drafts = new Map();
// UI-only collapsed state for agent groups (keyed by owner session id).
const collapsedAgentGroups = new Set();
let dragId = null;
let renamingGroupId = null;
let renameInputEl = null;
let renameOrigName = "";
let isRerendering = false;

function send(cmd) {
  window.ipc.postMessage(JSON.stringify(cmd));
}

function activeTab() { return activeId == null ? null : tabs.get(activeId) || null; }

function displayOf(url) {
  if (!url) return "";
  let rest = url;
  if (rest.startsWith("https://")) {
    rest = rest.slice("https://".length);
    if (rest.startsWith("www.")) rest = rest.slice(4);
    return rest;
  }
  return rest;
}

function renderAddress() {
  const tab = activeTab();
  const url = tab ? tab.url : "";
  const focused = document.activeElement === addressEl;
  const draft = activeId == null ? undefined : drafts.get(activeId);
  if (draft !== undefined) {
    if (!focused) addressEl.value = draft;
  } else if (focused) {
    addressEl.value = url;
  } else {
    addressEl.value = displayOf(url);
  }
  const isHttp = url.startsWith("http://");
  // Host-owned: false on the error page, where no connection was made.
  const isHttps = !!(tab && tab.secure);
  const showNotSecure = !!(isHttp && url);
  // SVGElement has no `hidden` IDL property; toggle the attribute.
  lockIcon.toggleAttribute("hidden", !isHttps);
  notSecure.hidden = !showNotSecure;
  if (searchIcon) searchIcon.toggleAttribute("hidden", isHttps || showNotSecure);
  lockIcon.setAttribute("aria-label", tr("Secure connection"));
  const zoom = tab ? tab.zoom : 100;
  zoomBtn.hidden = !(zoom && zoom !== 100);
  zoomBtn.textContent = zoomBtn.hidden ? "" : Math.round(zoom) + "%";
}

function renderProgress() {
  progressEl.hidden = !loading;
  progressEl.classList.toggle("indeterminate", loading && progress == null);
  if (loading && progress != null) {
    progressFill.style.width = Math.round(Math.min(1, Math.max(0, progress)) * 100) + "%";
  }
  reloadIcon.toggleAttribute("hidden", loading);
  stopIcon.toggleAttribute("hidden", !loading);
  reloadStopBtn.title = tr(loading ? "Stop" : "Reload");
  reloadStopBtn.setAttribute("aria-label", reloadStopBtn.title);
}

function letterTile(label) {
  const tile = document.createElement("span");
  tile.className = "letter-tile";
  const text = (label || "").trim();
  const first = text ? [...text][0] : "?";
  tile.textContent = (first || "?").toUpperCase();
  return tile;
}

function faviconNode(tab) {
  const wrap = document.createElement("span");
  wrap.className = "favicon";
  wrap.setAttribute("aria-hidden", "true");
  if (tab.loading) {
    const s = document.createElement("span");
    s.className = "spinner";
    wrap.appendChild(s);
    return wrap;
  }
  const fallback = () => {
    if (tab.isBookmark) {
      return letterTile(tab.title || "?");
    }
    if (!tab.url || tab.title === tr("Can't reach this page")) {
      return globeNode();
    }
    const host = displayOf(tab.url).split("/")[0] || tab.title || "?";
    return letterTile(host);
  };
  if (tab.favicon) {
    const img = document.createElement("img");
    img.width = 16; img.height = 16; img.alt = "";
    img.onerror = () => { img.replaceWith(fallback()); };
    img.src = tab.favicon;
    wrap.appendChild(img);
    return wrap;
  }
  wrap.appendChild(fallback());
  return wrap;
}

function folderIconNode() {
  const wrap = document.createElement("span");
  wrap.className = "favicon";
  wrap.setAttribute("aria-hidden", "true");
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 16 16");
  svg.setAttribute("width", "16");
  svg.setAttribute("height", "16");
  const p = document.createElementNS("http://www.w3.org/2000/svg", "path");
  p.setAttribute("d", "M2.2 4.5A1.2 1.2 0 0 1 3.4 3.3h3l1.3 1.5h4.9a1.2 1.2 0 0 1 1.2 1.2v5.8a1.2 1.2 0 0 1-1.2 1.2H3.4a1.2 1.2 0 0 1-1.2-1.2z");
  p.setAttribute("fill", "none");
  p.setAttribute("stroke", "currentColor");
  p.setAttribute("stroke-width", "1.4");
  p.setAttribute("stroke-linecap", "round");
  p.setAttribute("stroke-linejoin", "round");
  svg.appendChild(p);
  wrap.appendChild(svg);
  return wrap;
}

function visibleBookmarkControls() {
  if (!bookmarksListEl) return [];
  const controls = [...bookmarksListEl.children].filter((el) => !el.hidden);
  if (bookmarksOverflowBtn && !bookmarksOverflowBtn.hidden) {
    controls.push(bookmarksOverflowBtn);
  }
  return controls;
}

function syncBookmarkTabIndex() {
  if (!bookmarksListEl) return;
  if (sideMode) {
    for (const el of bookmarksListEl.children) {
      el.tabIndex = 0;
    }
    return;
  }
  const controls = visibleBookmarkControls();
  if (!controls.length) {
    bmFocusIndex = 0;
    return;
  }
  if (bmFocusIndex >= controls.length) bmFocusIndex = controls.length - 1;
  if (bmFocusIndex < 0) bmFocusIndex = 0;
  for (let i = 0; i < controls.length; i++) {
    controls[i].tabIndex = i === bmFocusIndex ? 0 : -1;
  }
}

function layoutBookmarksOverflow() {
  if (!bookmarksBarEl || !bookmarksListEl || !bookmarksOverflowBtn) return;
  const nodes = [...bookmarksListEl.children];
  if (!bookmarksVisible || !nodes.length) {
    bookmarkOverflowIds = [];
    bookmarksOverflowBtn.hidden = true;
    syncBookmarkTabIndex();
    return;
  }
  if (sideMode) {
    for (const node of nodes) node.hidden = false;
    bookmarkOverflowIds = [];
    bookmarksOverflowBtn.hidden = true;
    syncBookmarkTabIndex();
    return;
  }
  for (const node of nodes) node.hidden = false;
  bookmarksOverflowBtn.hidden = true;
  const available = bookmarksListEl.clientWidth;
  if (available <= 0) {
    bookmarkOverflowIds = [];
    syncBookmarkTabIndex();
    return;
  }
  const gap = 2;
  const widths = nodes.map((n) => Math.ceil(n.getBoundingClientRect().width));
  let total = 0;
  for (let i = 0; i < widths.length; i++) {
    total += widths[i] + (i > 0 ? gap : 0);
  }
  if (total <= available) {
    bookmarkOverflowIds = [];
    bookmarksOverflowBtn.hidden = true;
    syncBookmarkTabIndex();
    return;
  }
  // Reserve space for the "»" overflow button (26px + 2px flex gap).
  const budget = Math.max(0, available - 28);
  let used = 0;
  let cutoff = nodes.length;
  for (let i = 0; i < nodes.length; i++) {
    const need = widths[i] + (i > 0 ? gap : 0);
    if (used + need <= budget) {
      used += need;
    } else {
      cutoff = i;
      break;
    }
  }
  for (let i = cutoff; i < nodes.length; i++) {
    nodes[i].hidden = true;
  }
  bookmarkOverflowIds = bookmarkItems.slice(cutoff).map((item) => item.id);
  bookmarksOverflowBtn.hidden = bookmarkOverflowIds.length === 0;
  syncBookmarkTabIndex();
}

function renderBookmarks(visible, items) {
  const prevFocusedId =
    document.activeElement && document.activeElement.dataset
      ? document.activeElement.dataset.bmId
      : null;
  const prevFocusedOverflow = document.activeElement === bookmarksOverflowBtn;
  bookmarkItems = Array.isArray(items) ? items : [];
  applyBookmarksBarVisible(!!visible && bookmarkItems.length > 0);
  if (!bookmarksListEl) return;
  bookmarksListEl.textContent = "";
  for (const item of bookmarkItems) {
    const btn = document.createElement("button");
    btn.type = "button";
    btn.className = "bm-item";
    btn.dataset.bmId = String(item.id);
    if (item.is_folder) {
      btn.dataset.bmFolder = "1";
      btn.setAttribute("aria-haspopup", "menu");
    }
    const label = (item.title || "").trim()
      || tr(item.is_folder ? "Untitled folder" : "Untitled bookmark");
    btn.title = label;
    btn.setAttribute("aria-label", label);
    btn.appendChild(
      item.is_folder
        ? folderIconNode()
        : faviconNode({ favicon: item.icon || null, title: label, url: null, isBookmark: true })
    );
    const titleSpan = document.createElement("span");
    titleSpan.className = "bm-title";
    titleSpan.textContent = label;
    btn.appendChild(titleSpan);
    btn.addEventListener("mousedown", (e) => {
      if (e.button === 1) e.preventDefault();
    });
    btn.addEventListener("click", (e) => {
      if (item.is_folder) {
        const r = btn.getBoundingClientRect();
        send({ type: "bookmark_folder_menu", id: item.id, rect: [r.x, r.y, r.width, r.height] });
      } else {
        send({ type: "bookmark_open", id: item.id, new_tab: !!(e.metaKey || e.ctrlKey) });
      }
    });
    btn.addEventListener("auxclick", (e) => {
      if (e.button === 1 && !item.is_folder) {
        e.preventDefault();
        send({ type: "bookmark_open", id: item.id, new_tab: true });
      }
    });
    btn.addEventListener("contextmenu", (e) => {
      e.preventDefault();
      send({ type: "bookmark_context_menu", id: item.id, rect: [e.clientX, e.clientY, 0, 0] });
    });
    bookmarksListEl.appendChild(btn);
  }
  syncBookmarksSideVisibility();
  layoutBookmarksOverflow();
  requestAnimationFrame(layoutBookmarksOverflow);
  if (bookmarksVisible) {
    if (prevFocusedId) {
      const target = bookmarksListEl.querySelector(`[data-bm-id="${CSS.escape(prevFocusedId)}"]`);
      if (!bookmarksListEl.hidden && target && !target.hidden) target.focus();
      else if (!bookmarksOverflowBtn.hidden) bookmarksOverflowBtn.focus();
    } else if (prevFocusedOverflow && !bookmarksOverflowBtn.hidden) {
      bookmarksOverflowBtn.focus();
    }
  }
  if (suggestOpen) {
    positionSuggestions();
    requestAnimationFrame(positionSuggestions);
  }
}

function globeNode() {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 16 16"); svg.setAttribute("width", "16"); svg.setAttribute("height", "16");
  const c = document.createElementNS("http://www.w3.org/2000/svg", "circle");
  c.setAttribute("cx", "8"); c.setAttribute("cy", "8"); c.setAttribute("r", "6");
  c.setAttribute("fill", "none"); c.setAttribute("stroke", "currentColor");
  c.setAttribute("stroke-width", "1.4"); c.setAttribute("stroke-linecap", "round");
  c.setAttribute("stroke-linejoin", "round");
  svg.appendChild(c); return svg;
}

function agentChip() {
  const wrap = document.createElement("span");
  wrap.className = "agent-chip";
  wrap.setAttribute("aria-hidden", "true");
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 16 16"); svg.setAttribute("width", "16"); svg.setAttribute("height", "16");
  svg.setAttribute("aria-hidden", "true");
  const head = document.createElementNS("http://www.w3.org/2000/svg", "rect");
  head.setAttribute("x", "2.5"); head.setAttribute("y", "5"); head.setAttribute("width", "11"); head.setAttribute("height", "8");
  head.setAttribute("rx", "2"); head.setAttribute("fill", "none");
  head.setAttribute("stroke", "currentColor"); head.setAttribute("stroke-width", "1.4");
  head.setAttribute("stroke-linecap", "round"); head.setAttribute("stroke-linejoin", "round");
  svg.appendChild(head);
  const ant = document.createElementNS("http://www.w3.org/2000/svg", "path");
  ant.setAttribute("d", "M8 5V2.5M5.5 2.5h5");
  ant.setAttribute("stroke", "currentColor"); ant.setAttribute("stroke-width", "1.4");
  ant.setAttribute("fill", "none"); ant.setAttribute("stroke-linecap", "round");
  ant.setAttribute("stroke-linejoin", "round");
  svg.appendChild(ant);
  for (const cx of ["5.5", "10.5"]) {
    const eye = document.createElementNS("http://www.w3.org/2000/svg", "circle");
    eye.setAttribute("cx", cx); eye.setAttribute("cy", "9"); eye.setAttribute("r", "1");
    eye.setAttribute("fill", "currentColor");
    svg.appendChild(eye);
  }
  wrap.appendChild(svg);
  return wrap;
}

function groupChevronNode() {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("class", "group-chevron");
  svg.setAttribute("viewBox", "0 0 16 16");
  svg.setAttribute("width", "12");
  svg.setAttribute("height", "12");
  svg.setAttribute("aria-hidden", "true");
  const p = document.createElementNS("http://www.w3.org/2000/svg", "path");
  p.setAttribute("d", "M6 4l4 4-4 4");
  p.setAttribute("fill", "none");
  p.setAttribute("stroke", "currentColor");
  p.setAttribute("stroke-width", "1.6");
  p.setAttribute("stroke-linecap", "round");
  p.setAttribute("stroke-linejoin", "round");
  svg.appendChild(p);
  return svg;
}

function isPinnableTab(tab) {
  return !!(tab && (tab.owner || "user") === "user" && !tab.pin && /^https?:\/\//i.test(tab.url || ""));
}

function clearDropHighlights() {
  if (pinnedTabsEl) pinnedTabsEl.classList.remove("drop-target");
  for (const h of document.querySelectorAll(".group-header.drop-target")) {
    h.classList.remove("drop-target");
  }
}

function hideInsert() {
  insertEl.hidden = true;
  insertEl.style.left = "";
  insertEl.style.top = "";
  insertEl.style.width = "";
  insertEl.style.height = "";
}

function clearDragState() {
  dragId = null;
  document.body.classList.remove("dragging-pinnable");
  hideInsert();
  clearDropHighlights();
}

function showVerticalInsert(x, top, height) {
  insertEl.hidden = false;
  insertEl.style.left = Math.round(x - 1) + "px";
  insertEl.style.top = Math.round(top) + "px";
  insertEl.style.width = "2px";
  insertEl.style.height = Math.max(16, Math.round(height)) + "px";
}

function showHorizontalInsert(left, y, width) {
  insertEl.hidden = false;
  insertEl.style.left = Math.round(left) + "px";
  insertEl.style.top = Math.round(y - 1) + "px";
  insertEl.style.width = Math.max(24, Math.round(width)) + "px";
  insertEl.style.height = "2px";
}

function finishRename(save) {
  if (renamingGroupId == null || !renameInputEl) return;
  const id = renamingGroupId;
  const orig = renameOrigName;
  const val = renameInputEl.value.trim();
  renamingGroupId = null;
  renameInputEl = null;
  renameOrigName = "";
  if (save && val.length > 0 && val !== orig) {
    send({ type: "rename_group", group_id: id, name: val });
  }
  renderTabs();
}

function startRenameGroup(groupId) {
  const group = groups.get(groupId);
  if (!group) return;
  if (renamingGroupId != null && renamingGroupId !== groupId) {
    finishRename(true);
  }
  renamingGroupId = groupId;
  renameOrigName = group.name;
  const input = document.createElement("input");
  input.type = "text";
  input.className = "group-rename-input";
  input.maxLength = 60;
  input.value = group.name;
  input.setAttribute("aria-label", tr("Rename"));
  input.addEventListener("mousedown", (e) => e.stopPropagation());
  input.addEventListener("click", (e) => e.stopPropagation());
  input.addEventListener("keydown", (e) => {
    e.stopPropagation();
    if (e.key === "Enter") {
      e.preventDefault();
      finishRename(true);
    } else if (e.key === "Escape") {
      e.preventDefault();
      finishRename(false);
    }
  });
  input.addEventListener("blur", () => {
    if (!isRerendering) finishRename(true);
  });
  renameInputEl = input;
  renderTabs();
  input.focus();
  input.select();
}

function computeDropIndex(targetTabId, after) {
  const ids = [...tabs.keys()];
  const from = ids.indexOf(dragId);
  let to = ids.indexOf(targetTabId);
  if (from < 0 || to < 0) return -1;
  if (after) to += 1;
  if (from < to) to -= 1;
  return to;
}

function buildTabNode(tab) {
  const isAgent = !!tab.owner && tab.owner !== "user";
  const isPinned = !isAgent && tab.pin != null;
  const el = document.createElement("div");
  el.className =
    "tab" +
    (tab.id === activeId ? " active" : "") +
    (tab.sleeping ? " sleeping" : "") +
    (isAgent ? " agent" : "") +
    (isPinned ? " pinned" : "");
  el.setAttribute("role", "tab");
  el.setAttribute("aria-selected", tab.id === activeId ? "true" : "false");
  el.draggable = true;
  el.dataset.tabId = String(tab.id);
  if (isPinned) {
    el.dataset.pinned = "1";
    const pinLabel = (tab.pin.title || "").trim() || tab.pin.host || tab.title || tr("New Tab");
    el.setAttribute("aria-label", pinLabel);
    el.title = pinLabel + (tab.sleeping ? " (sleeping)" : "");
    el.appendChild(
      faviconNode({
        loading: tab.loading,
        favicon: tab.pin.favicon || null,
        title: pinLabel,
        isBookmark: true,
      })
    );
    if (tab.pin.away) {
      const dot = document.createElement("span");
      dot.className = "pin-away-dot";
      dot.setAttribute("aria-hidden", "true");
      el.appendChild(dot);
    }
  } else {
    if (isAgent) el.setAttribute("aria-label", tr("Agent tab: {title}", { title: tab.title || tr("New Tab") }));
    el.title = (tab.title || "") + (tab.sleeping ? " (sleeping)" : "") + (isAgent ? " (agent)" : "");
    if (isAgent) el.appendChild(agentChip());
    el.appendChild(faviconNode(tab));
    const t = document.createElement("span");
    t.className = "tab-title";
    t.textContent = tab.title || tr("New Tab");
    el.appendChild(t);
    // Mouse only, and not a <button>: pressing a tab with VoiceOver
    // activates the first button inside it. Cmd+W closes from the keyboard.
    const close = document.createElement("span");
    close.className = "tab-close";
    close.setAttribute("aria-hidden", "true");
    close.title = tr("Close tab");
    const x = document.createElementNS("http://www.w3.org/2000/svg", "svg");
    x.setAttribute("viewBox", "0 0 16 16"); x.setAttribute("width", "12"); x.setAttribute("height", "12");
    const p = document.createElementNS("http://www.w3.org/2000/svg", "path");
    p.setAttribute("d", "M5 5l6 6M11 5l-6 6");
    p.setAttribute("stroke", "currentColor"); p.setAttribute("stroke-width", "1.4");
    p.setAttribute("fill", "none"); p.setAttribute("stroke-linecap", "round");
    p.setAttribute("stroke-linejoin", "round");
    x.appendChild(p);
    close.appendChild(x);
    close.addEventListener("click", (e) => { e.stopPropagation(); send({ type: "close_tab", tab_id: tab.id }); });
    el.appendChild(close);
  }
  el.addEventListener("click", () => send({ type: "activate_tab", tab_id: tab.id }));
  el.addEventListener("auxclick", (e) => { if (e.button === 1) send({ type: "close_tab", tab_id: tab.id }); });
  el.addEventListener("mousedown", (e) => { if (e.button === 1) e.preventDefault(); });
  el.addEventListener("contextmenu", (e) => {
    e.preventDefault();
    send({ type: "tab_context_menu", tab_id: tab.id, rect: [e.clientX, e.clientY, 0, 0] });
  });
  el.addEventListener("dragstart", (e) => {
    dragId = tab.id;
    if (canPin && isPinnableTab(tab)) {
      document.body.classList.add("dragging-pinnable");
    }
    e.dataTransfer.effectAllowed = "move";
    try { e.dataTransfer.setData("text/plain", String(tab.id)); } catch (_) {}
  });
  el.addEventListener("dragend", () => clearDragState());
  el.addEventListener("dragover", (e) => {
    if (dragId == null || dragId === tab.id) return;
    const dragTab = tabs.get(dragId);
    if (!dragTab) return;
    clearDropHighlights();
    const dragOwner = dragTab.owner || "user";
    const targetOwner = tab.owner || "user";
    if (dragOwner !== targetOwner) {
      hideInsert();
      return;
    }
    const dragPinned = !!dragTab.pin;
    // Cross-zone drag (pin or unpin) requires pinning to be allowed.
    if (dragPinned !== isPinned) {
      if (!canPin) { hideInsert(); return; }
      if (!dragPinned && !isPinnableTab(dragTab)) { hideInsert(); return; }
    }
    e.preventDefault();
    e.stopPropagation();
    const r = el.getBoundingClientRect();
    // Pinned tiles use a 3-column grid in side mode and a horizontal row in top mode:
    // vertical insert bar on left/right of the hovered tile in both layouts.
    if (isPinned || !sideMode) {
      const before = e.clientX < r.left + r.width / 2;
      showVerticalInsert(before ? r.left - (isPinned && sideMode ? 3 : 0) : r.right + (isPinned && sideMode ? 3 : 0), r.top + 2, r.height - 4);
    } else {
      const before = e.clientY < r.top + r.height / 2;
      showHorizontalInsert(r.left, before ? r.top : r.bottom, r.width);
    }
  });
  el.addEventListener("drop", (e) => {
    if (dragId == null || dragId === tab.id) return;
    const dragTab = tabs.get(dragId);
    if (!dragTab) { clearDragState(); return; }
    const dragOwner = dragTab.owner || "user";
    const targetOwner = tab.owner || "user";
    if (dragOwner !== targetOwner) { clearDragState(); return; }
    const dragPinned = !!dragTab.pin;
    if (dragPinned !== isPinned) {
      if (!canPin || (!dragPinned && !isPinnableTab(dragTab))) {
        clearDragState();
        return;
      }
    }
    e.preventDefault();
    e.stopPropagation();
    const r = el.getBoundingClientRect();
    const after = (isPinned || !sideMode)
      ? e.clientX >= r.left + r.width / 2
      : e.clientY >= r.top + r.height / 2;
    const to = computeDropIndex(tab.id, after);
    const id = dragId;
    clearDragState();
    if (to < 0) return;
    if (!dragPinned && isPinned) {
      send({ type: "pin_tab", tab_id: id, to_index: to });
    } else if (dragPinned && !isPinned) {
      send({ type: "unpin_tab", tab_id: id, to_index: to });
    } else {
      send({ type: "move_tab", tab_id: id, to_index: to });
    }
  });
  return el;
}

function renderTabs() {
  if (renamingGroupId != null && !groups.has(renamingGroupId)) {
    renamingGroupId = null;
    renameInputEl = null;
    renameOrigName = "";
  }
  isRerendering = true;
  const hadRenameFocus = !!(renameInputEl && document.activeElement === renameInputEl);
  const selStart = hadRenameFocus ? renameInputEl.selectionStart : null;
  const selEnd = hadRenameFocus ? renameInputEl.selectionEnd : null;
  if (renameInputEl && renameInputEl.parentNode) {
    renameInputEl.parentNode.removeChild(renameInputEl);
  }

  if (pinnedTabsEl) pinnedTabsEl.textContent = "";
  tabsEl.textContent = "";

  const tabList = [...tabs.values()];
  const pinnedList = [];
  const normalList = [];
  const agentRuns = [];
  const agentIndexBySession = new Map();
  const liveAgentSessions = new Set();

  for (const tab of tabList) {
    if (tab.owner && tab.owner !== "user") {
      const sid = tab.agent_group ? tab.agent_group.id : 0;
      const sname = (tab.agent_group && tab.agent_group.name) || tr("Agent");
      liveAgentSessions.add(sid);
      let idx = agentIndexBySession.get(sid);
      if (idx == null) {
        idx = agentRuns.length;
        agentIndexBySession.set(sid, idx);
        agentRuns.push({ id: sid, name: sname, tabs: [] });
      }
      agentRuns[idx].tabs.push(tab);
    } else if (tab.pin != null) {
      pinnedList.push(tab);
    } else {
      normalList.push(tab);
    }
  }
  for (const sid of [...collapsedAgentGroups]) {
    if (!liveAgentSessions.has(sid)) collapsedAgentGroups.delete(sid);
  }

  let activeEl = null;
  if (pinnedTabsEl) {
    pinnedTabsEl.hidden = pinnedList.length === 0;
    for (const tab of pinnedList) {
      const node = buildTabNode(tab);
      pinnedTabsEl.appendChild(node);
      if (tab.id === activeId) activeEl = node;
    }
  }

  // Render normal user tabs and contiguous user groups in order.
  let i = 0;
  while (i < normalList.length) {
    const tab = normalList[i];
    const gid = tab.group;
    const group = gid != null ? groups.get(gid) : null;
    if (!group) {
      const node = buildTabNode(tab);
      tabsEl.appendChild(node);
      if (tab.id === activeId) activeEl = node;
      i += 1;
      continue;
    }
    const run = [];
    while (i < normalList.length && normalList[i].group === gid) {
      run.push(normalList[i]);
      i += 1;
    }
    const wrap = document.createElement("div");
    wrap.className = "tab-group" + (group.collapsed ? " collapsed" : "");
    wrap.dataset.groupId = String(group.id);
    wrap.dataset.color = group.color || "blue";

    if (renamingGroupId === group.id && renameInputEl) {
      const renameWrap = document.createElement("div");
      renameWrap.className = "group-header-rename";
      const dot = document.createElement("span");
      dot.className = "group-dot";
      dot.setAttribute("aria-hidden", "true");
      renameWrap.appendChild(dot);
      renameWrap.appendChild(renameInputEl);
      wrap.appendChild(renameWrap);
    } else {
      const header = document.createElement("button");
      header.type = "button";
      header.className = "group-header";
      header.dataset.groupId = String(group.id);
      header.setAttribute("aria-expanded", group.collapsed ? "false" : "true");
      header.title = group.name;

      const dot = document.createElement("span");
      dot.className = "group-dot";
      dot.setAttribute("aria-hidden", "true");
      header.appendChild(dot);

      const nameEl = document.createElement("span");
      nameEl.className = "group-name";
      nameEl.textContent = group.name;
      header.appendChild(nameEl);

      if (group.collapsed) {
        const countEl = document.createElement("span");
        countEl.className = "group-count";
        countEl.textContent = String(run.length);
        header.appendChild(countEl);
      }
      header.appendChild(groupChevronNode());

      header.addEventListener("click", () => {
        send({ type: "toggle_group_collapsed", group_id: group.id });
      });
      header.addEventListener("contextmenu", (e) => {
        e.preventDefault();
        send({ type: "group_context_menu", group_id: group.id, rect: [e.clientX, e.clientY, 0, 0] });
      });
      header.addEventListener("dragover", (e) => {
        if (dragId == null) return;
        const dragTab = tabs.get(dragId);
        if (!dragTab || (dragTab.owner || "user") !== "user" || dragTab.pin != null) return;
        e.preventDefault();
        e.stopPropagation();
        hideInsert();
        clearDropHighlights();
        header.classList.add("drop-target");
      });
      header.addEventListener("dragleave", () => {
        header.classList.remove("drop-target");
      });
      header.addEventListener("drop", (e) => {
        if (dragId == null) return;
        const dragTab = tabs.get(dragId);
        if (!dragTab || (dragTab.owner || "user") !== "user" || dragTab.pin != null) {
          clearDragState();
          return;
        }
        e.preventDefault();
        e.stopPropagation();
        const id = dragId;
        clearDragState();
        send({ type: "move_to_group", tab_id: id, group_id: group.id });
      });
      wrap.appendChild(header);
    }

    const body = document.createElement("div");
    body.className = "group-tabs";
    for (const member of run) {
      const node = buildTabNode(member);
      body.appendChild(node);
      if (member.id === activeId && !group.collapsed) activeEl = node;
    }
    wrap.appendChild(body);
    tabsEl.appendChild(wrap);
  }

  // Render agent groups (one per owner session, UI-only collapsible).
  for (const ag of agentRuns) {
    const mustExpand = ag.tabs.some((t) => t.id === activeId || t.waiting_approval);
    if (mustExpand) collapsedAgentGroups.delete(ag.id);
    const isCollapsed = !mustExpand && collapsedAgentGroups.has(ag.id);

    const wrap = document.createElement("div");
    wrap.className = "tab-group agent-group" + (isCollapsed ? " collapsed" : "");
    wrap.dataset.agentGroupId = String(ag.id);

    const header = document.createElement("button");
    header.type = "button";
    header.className = "group-header agent-group-header";
    header.setAttribute("aria-expanded", isCollapsed ? "false" : "true");
    header.title = ag.name;
    header.appendChild(agentChip());

    const nameEl = document.createElement("span");
    nameEl.className = "group-name";
    nameEl.textContent = ag.name;
    header.appendChild(nameEl);

    if (isCollapsed) {
      const countEl = document.createElement("span");
      countEl.className = "group-count";
      countEl.textContent = String(ag.tabs.length);
      header.appendChild(countEl);
    }
    header.appendChild(groupChevronNode());

    header.addEventListener("click", () => {
      if (!isCollapsed && mustExpand) return;
      if (collapsedAgentGroups.has(ag.id)) collapsedAgentGroups.delete(ag.id);
      else collapsedAgentGroups.add(ag.id);
      renderTabs();
    });
    header.addEventListener("contextmenu", (e) => e.preventDefault());
    wrap.appendChild(header);

    const body = document.createElement("div");
    body.className = "group-tabs";
    for (const member of ag.tabs) {
      const node = buildTabNode(member);
      body.appendChild(node);
      if (member.id === activeId && !isCollapsed) activeEl = node;
    }
    wrap.appendChild(body);
    tabsEl.appendChild(wrap);
  }

  if (hadRenameFocus && renameInputEl && renameInputEl.isConnected) {
    renameInputEl.focus();
    if (selStart != null && selEnd != null) {
      try { renameInputEl.setSelectionRange(selStart, selEnd); } catch (_) {}
    }
  }
  isRerendering = false;
  if (!hadRenameFocus && activeEl) {
    activeEl.scrollIntoView({ block: "nearest", inline: "nearest" });
  }
}

// Window resizes don't re-render the strip; keep the active tab in view (UAT item 1).
window.addEventListener("resize", () => {
  const el = document.querySelector(".tab.active");
  if (el) el.scrollIntoView({ block: "nearest", inline: "nearest" });
  layoutBookmarksOverflow();
  if (suggestOpen) positionSuggestions();
});
if (typeof ResizeObserver === "function" && bookmarksBarEl) {
  new ResizeObserver(() => layoutBookmarksOverflow()).observe(bookmarksBarEl);
}
window.addEventListener("blur", () => closeSuggestions());

function suggestIcon(kind) {
  const wrap = document.createElement("span");
  wrap.className = "suggest-icon";
  wrap.setAttribute("aria-hidden", "true");
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 16 16");
  svg.setAttribute("width", "16");
  svg.setAttribute("height", "16");
  if (kind === "tab") {
    const r = document.createElementNS("http://www.w3.org/2000/svg", "rect");
    r.setAttribute("x", "2.5"); r.setAttribute("y", "3.5");
    r.setAttribute("width", "11"); r.setAttribute("height", "9"); r.setAttribute("rx", "1.8");
    r.setAttribute("fill", "none"); r.setAttribute("stroke", "currentColor"); r.setAttribute("stroke-width", "1.4");
    const p = document.createElementNS("http://www.w3.org/2000/svg", "path");
    p.setAttribute("d", "M2.5 6.5h11M6.5 3.5v3");
    p.setAttribute("fill", "none"); p.setAttribute("stroke", "currentColor");
    p.setAttribute("stroke-width", "1.4"); p.setAttribute("stroke-linecap", "round");
    svg.append(r, p);
  } else if (kind === "bookmark") {
    const p = document.createElementNS("http://www.w3.org/2000/svg", "path");
    p.setAttribute("d", "M8 2.2l1.8 3.7 4 .6-2.9 2.8.7 4L8 11.4l-3.6 1.9.7-4L2.2 6.5l4-.6z");
    p.setAttribute("fill", "none"); p.setAttribute("stroke", "currentColor");
    p.setAttribute("stroke-width", "1.4"); p.setAttribute("stroke-linejoin", "round");
    svg.append(p);
  } else {
    const c = document.createElementNS("http://www.w3.org/2000/svg", "circle");
    c.setAttribute("cx", "8"); c.setAttribute("cy", "8"); c.setAttribute("r", "5.5");
    c.setAttribute("fill", "none"); c.setAttribute("stroke", "currentColor"); c.setAttribute("stroke-width", "1.4");
    const p = document.createElementNS("http://www.w3.org/2000/svg", "path");
    p.setAttribute("d", "M8 5v3.2l2.2 1.4");
    p.setAttribute("fill", "none"); p.setAttribute("stroke", "currentColor");
    p.setAttribute("stroke-width", "1.4"); p.setAttribute("stroke-linecap", "round");
    p.setAttribute("stroke-linejoin", "round");
    svg.append(c, p);
  }
  wrap.appendChild(svg);
  return wrap;
}

function positionSuggestions() {
  if (!suggestOpen) return;
  const wrap = addressEl.closest("#address-wrap");
  if (!wrap) return;
  const r = wrap.getBoundingClientRect();
  const top = Math.round(r.bottom + 6);
  const left = Math.round(r.left);
  suggestionsEl.style.top = top + "px";
  suggestionsEl.style.left = left + "px";
  suggestionsEl.style.width = sideMode ? "" : Math.max(200, Math.round(r.width)) + "px";
  suggestionsEl.style.maxHeight = Math.max(80, window.innerHeight - top - 12) + "px";
}

function updateSuggestSelection(nextIndex) {
  suggestIndex = nextIndex;
  const rows = suggestionsEl.children;
  for (let i = 0; i < rows.length; i++) {
    const selected = i === suggestIndex;
    rows[i].classList.toggle("selected", selected);
    rows[i].setAttribute("aria-selected", selected ? "true" : "false");
  }
  if (suggestIndex >= 0 && suggestIndex < suggestItems.length) {
    addressEl.setAttribute("aria-activedescendant", "suggest-opt-" + suggestIndex);
    addressEl.value = suggestItems[suggestIndex].url;
    if (rows[suggestIndex]) rows[suggestIndex].scrollIntoView({ block: "nearest" });
  } else {
    addressEl.removeAttribute("aria-activedescendant");
    addressEl.value = suggestTyped;
  }
}

function closeSuggestions(notifyHost = true) {
  if (suggestTimer != null) {
    clearTimeout(suggestTimer);
    suggestTimer = null;
  }
  suggestPendingText = null;
  suggestReqId += 1;
  const wasHostActive = suggestHostActive;
  suggestHostActive = false;
  suggestOpen = false;
  suggestItems = [];
  suggestIndex = -1;
  suggestionsEl.hidden = true;
  suggestionsEl.textContent = "";
  document.body.classList.remove("suggest-open");
  addressEl.setAttribute("aria-expanded", "false");
  addressEl.removeAttribute("aria-activedescendant");
  if (notifyHost && wasHostActive) {
    send({ type: "suggest", id: suggestReqId, text: "" });
  }
}

function sendSuggestNow(text) {
  suggestLastSentAt = performance.now();
  suggestReqId += 1;
  suggestHostActive = true;
  send({ type: "suggest", id: suggestReqId, text });
}

function scheduleSuggest(text) {
  if (!text.trim()) {
    closeSuggestions();
    return;
  }
  suggestTyped = text;
  suggestPendingText = text;
  const elapsed = performance.now() - suggestLastSentAt;
  if (elapsed >= SUGGEST_INTERVAL_MS && suggestTimer == null) {
    suggestPendingText = null;
    sendSuggestNow(text);
    return;
  }
  if (suggestTimer == null) {
    const wait = Math.max(0, SUGGEST_INTERVAL_MS - elapsed);
    suggestTimer = setTimeout(() => {
      suggestTimer = null;
      if (suggestPendingText != null && !suggestComposing && document.activeElement === addressEl) {
        const next = suggestPendingText;
        suggestPendingText = null;
        if (next.trim()) sendSuggestNow(next);
      } else {
        suggestPendingText = null;
      }
    }, wait);
  }
}

function activateSuggestion(item) {
  closeSuggestions();
  if (activeId != null) drafts.delete(activeId);
  if (item.kind === "tab" && item.tab != null) {
    send({ type: "activate_tab", tab_id: item.tab });
  } else {
    send({ type: "navigate", input: item.url });
  }
  addressEl.blur();
}

function renderSuggestions(items) {
  suggestItems = items.slice(0, 6);
  suggestIndex = -1;
  addressEl.removeAttribute("aria-activedescendant");
  suggestionsEl.textContent = "";
  if (!suggestItems.length) {
    suggestHostActive = false;
    suggestOpen = false;
    suggestionsEl.hidden = true;
    document.body.classList.remove("suggest-open");
    addressEl.setAttribute("aria-expanded", "false");
    return;
  }
  suggestItems.forEach((item, i) => {
    const row = document.createElement("div");
    row.className = "suggest-row";
    row.id = "suggest-opt-" + i;
    row.setAttribute("role", "option");
    row.setAttribute("aria-selected", "false");

    row.appendChild(suggestIcon(item.kind));

    const srKind = document.createElement("span");
    srKind.className = "visually-hidden";
    srKind.textContent = tr(
      item.kind === "tab" ? "Open tab"
        : item.kind === "bookmark" ? "Bookmark"
        : "History"
    ) + ": ";
    row.appendChild(srKind);

    const shownUrl = displayOf(item.url);
    const titleText = (item.title || "").trim();
    if (titleText && titleText !== shownUrl) {
      const title = document.createElement("span");
      title.className = "suggest-title";
      title.textContent = titleText;
      row.appendChild(title);
    }

    const urlSpan = document.createElement("span");
    urlSpan.className = "suggest-url" + (!titleText || titleText === shownUrl ? " only" : "");
    urlSpan.textContent = shownUrl;
    row.appendChild(urlSpan);

    if (item.kind === "tab") {
      const badge = document.createElement("span");
      badge.className = "suggest-badge";
      badge.setAttribute("aria-hidden", "true");
      badge.textContent = tr("Switch to tab");
      row.appendChild(badge);
    }

    row.addEventListener("mousedown", (e) => e.preventDefault());
    row.addEventListener("click", (e) => {
      e.preventDefault();
      activateSuggestion(item);
    });
    suggestionsEl.appendChild(row);
  });
  suggestOpen = true;
  suggestionsEl.hidden = false;
  document.body.classList.add("suggest-open");
  addressEl.setAttribute("aria-expanded", "true");
  positionSuggestions();
  requestAnimationFrame(positionSuggestions);
}

suggestionsEl.addEventListener("mousedown", (e) => e.preventDefault());

function renderNav() {
  const tab = activeTab();
  $("back-btn").disabled = !(tab && tab.can_go_back);
  $("forward-btn").disabled = !(tab && tab.can_go_forward);
}

window.__lume_receive = (event) => {
  switch (event.type) {
    case "tabs_changed": {
      const prevUrls = new Map([...tabs.values()].map((t) => [t.id, t.url]));
      const next = new Map();
      for (const t of event.tabs || []) next.set(t.id, t);
      // Navigation in a tab replaces its draft (E3 partial).
      for (const t of next.values()) {
        if (prevUrls.has(t.id) && prevUrls.get(t.id) !== t.url) drafts.delete(t.id);
      }
      for (const id of [...drafts.keys()]) if (!next.has(id)) drafts.delete(id);
      const nextActive = event.active_id == null ? null : event.active_id;
      if (nextActive !== activeId) closeSuggestions();
      tabs = next;
      groups = new Map((event.groups || []).map((g) => [g.id, g]));
      canPin = !!event.can_pin;
      activeId = nextActive;
      loading = !!(activeTab() && activeTab().loading);
      renderTabs();
      renderAddress();
      renderNav();
      break;
    }
    case "start_rename_group":
      startRenameGroup(event.group_id);
      break;
    case "tab_activated":
      closeSuggestions();
      activeId = event.tab_id;
      renderTabs();
      renderAddress();
      renderNav();
      break;
    case "window_kind_changed":
      applyPrivate(!!event.private);
      break;
    case "window_fullscreen_changed":
      document.body.classList.toggle("fullscreen", !!event.fullscreen);
      if (suggestOpen) requestAnimationFrame(positionSuggestions);
      break;
    case "layout_changed":
      applyLayout(!!event.side);
      break;
    case "external_access_changed":
      if (externalPill) externalPill.hidden = !event.on;
      break;
    case "title_changed": {
      const tab = activeTab();
      if (tab) { tab.title = event.title || tr("New Tab"); renderTabs(); }
      break;
    }
    case "url_changed": {
      const tab = activeTab();
      if (tab) { tab.url = event.url || ""; }
      renderAddress();
      break;
    }
    case "secure_state_changed":
      renderAddress();
      break;
    case "favicon_changed": {
      const tab = activeTab();
      if (tab) { tab.favicon = event.url || null; renderTabs(); }
      break;
    }
    case "progress_changed":
      if (event.progress == null) { loading = false; progress = null; }
      else { loading = true; progress = event.progress; }
      renderProgress();
      break;
    case "navigation_state_changed":
      $("back-btn").disabled = !event.can_go_back;
      $("forward-btn").disabled = !event.can_go_forward;
      break;
    case "zoom_changed": {
      const tab = activeTab();
      if (tab) tab.zoom = event.zoom;
      renderAddress();
      break;
    }
    case "cheat_sheet_opened": {
      closeSuggestions(false);
      cheatRowsEl.textContent = "";
      for (const row of event.rows || []) {
        const line = document.createElement("div");
        line.className = "cheat-row";
        const g = document.createElement("span");
        g.className = "cheat-glyph";
        g.textContent = row.glyph;
        const l = document.createElement("span");
        l.className = "cheat-label";
        l.textContent = row.label;
        l.title = row.label;
        line.appendChild(g); line.appendChild(l);
        cheatRowsEl.appendChild(line);
      }
      cheatEl.hidden = false;
      document.body.classList.add("cheat-open");
      $("cheat-close").focus();
      break;
    }
    case "cheat_sheet_closed":
      cheatEl.hidden = true;
      document.body.classList.remove("cheat-open");
      break;
    case "panel_open_changed":
      panelOpen = !!event.open;
      if (chatBtn) chatBtn.setAttribute("aria-pressed", event.open ? "true" : "false");
      applyPanelWaiting();
      break;
    case "panel_waiting_changed":
      panelWaiting = !!event.waiting;
      applyPanelWaiting();
      break;
    case "bookmark_state": {
      if (bookmarkBtn) {
        bookmarkBtn.hidden = !event.visible;
        const on = !!event.bookmarked;
        bookmarkBtn.setAttribute("aria-pressed", on ? "true" : "false");
        bookmarkBtn.setAttribute("aria-label", tr(on ? "Remove bookmark" : "Bookmark this page"));
        bookmarkBtn.title = tr(on ? "Remove bookmark (⌘D)" : "Bookmark this page (⌘D)");
      }
      break;
    }
    case "bookmarks":
      renderBookmarks(!!event.visible, event.items || []);
      break;
    case "bookmarks_side_open":
      applyBookmarksSideOpen(!!event.open);
      break;
    case "downloads_state": {
      const percent = event.progress == null ? null : Math.floor(event.progress * 100);
      const text = !event.running ? tr("Downloads")
        : percent == null ? tr("Downloading")
        : tr("Downloading: {percent}%", { percent });
      downloadsBtn.hidden = !event.any;
      downloadsBtn.title = text;
      downloadsBtn.setAttribute("aria-label", text);
      const bar = $("downloads-bar");
      bar.hidden = !event.running;
      // No size known: a full bar says "busy" without inventing a number.
      bar.firstElementChild.style.width = `${percent == null ? 100 : percent}%`;
      break;
    }
    case "extensions_changed":
      renderExtensions(event.items);
      break;
    case "blocker_state": {
      const text = tr(event.on == null ? "Ad blocker: nothing to block here"
        : event.on ? "Ad blocker on. Click to turn it off for this site."
        : "Ad blocker off for this site. Click to turn it on.");
      blockerBtn.setAttribute("aria-pressed", event.on ? "true" : "false");
      blockerBtn.setAttribute("aria-disabled", event.on == null ? "true" : "false");
      blockerBtn.title = text;
      break;
    }
    case "summarize_state":
      applySummarizeState(!!event.enabled, event.reason || null);
      break;
    case "appearance":
      applyAppearance(event);
      break;
    case "suggestions":
      if (event.id !== suggestReqId) break;
      if (document.activeElement !== addressEl || suggestComposing || !cheatEl.hidden) break;
      renderSuggestions(event.items || []);
      break;
  }
};

function renderExtensions(items) {
  const focused = document.activeElement && document.activeElement.dataset.ext;
  $("extensions").replaceChildren(...items.map((item) => {
    const btn = document.createElement("button");
    btn.className = "icon-btn ext-btn";
    btn.dataset.ext = item.id;
    btn.title = item.name;
    btn.setAttribute("aria-label", item.badge ? `${item.name}: ${item.badge}` : item.name);
    if (item.icon) {
      const img = document.createElement("img");
      img.src = item.icon;
      img.alt = "";
      btn.append(img);
    } else {
      btn.append(item.name.slice(0, 1));
    }
    if (item.badge) {
      const badge = document.createElement("span");
      badge.className = "ext-badge";
      badge.textContent = item.badge;
      btn.append(badge);
    }
    btn.addEventListener("mousedown", (e) => e.preventDefault());
    btn.addEventListener("click", () => {
      const r = btn.getBoundingClientRect();
      send({ type: "extension_clicked", id: item.id, rect: [r.x, r.y, r.width, r.height] });
    });
    return btn;
  }));
  if (focused) document.querySelector(`[data-ext="${focused}"]`)?.focus();
}

window.__lume_focus_chat = () => {
  if (chatBtn) chatBtn.focus();
};

window.__lume_focus_address = () => {
  closeSuggestions();
  addressEl.focus();
  // Focus shows full URL (or preserved draft) with all text selected (D-11).
  const tab = activeTab();
  const draft = activeId == null ? undefined : drafts.get(activeId);
  addressEl.value = draft !== undefined ? draft : (tab ? tab.url : addressEl.value);
  addressEl.select();
};

addressEl.addEventListener("focus", () => {
  send({ type: "address_focus_changed", focused: true });
  const tab = activeTab();
  const draft = activeId == null ? undefined : drafts.get(activeId);
  addressEl.value = draft !== undefined ? draft : (tab ? tab.url : addressEl.value);
  addressEl.select();
});
addressEl.addEventListener("blur", () => {
  closeSuggestions();
  send({ type: "address_focus_changed", focused: false });
  renderAddress();
});
addressEl.addEventListener("compositionstart", () => {
  suggestComposing = true;
  closeSuggestions();
});
addressEl.addEventListener("compositionend", () => {
  suggestComposing = false;
  suggestJustEndedComp = true;
  setTimeout(() => { suggestJustEndedComp = false; }, 0);
  if (activeId != null) drafts.set(activeId, addressEl.value);
  if (document.activeElement === addressEl) scheduleSuggest(addressEl.value);
});
addressEl.addEventListener("input", (e) => {
  if (activeId != null) drafts.set(activeId, addressEl.value);
  if (e.isComposing || suggestComposing) {
    closeSuggestions();
    return;
  }
  scheduleSuggest(addressEl.value);
});
addressEl.addEventListener("keydown", (e) => {
  if (e.isComposing || suggestComposing || e.keyCode === 229) return;
  if (e.key === "Enter" && suggestJustEndedComp) return;
  if (e.key === "ArrowDown" && suggestOpen && suggestItems.length > 0) {
    e.preventDefault();
    const next = suggestIndex >= suggestItems.length - 1 ? -1 : suggestIndex + 1;
    updateSuggestSelection(next);
    return;
  }
  if (e.key === "ArrowUp" && suggestOpen && suggestItems.length > 0) {
    e.preventDefault();
    const next = suggestIndex <= -1 ? suggestItems.length - 1 : suggestIndex - 1;
    updateSuggestSelection(next);
    return;
  }
  if (e.key === "Tab") {
    closeSuggestions();
    return;
  }
  if (e.key === "Enter") {
    if (suggestOpen && suggestIndex >= 0 && suggestItems[suggestIndex]) {
      e.preventDefault();
      activateSuggestion(suggestItems[suggestIndex]);
      return;
    }
    closeSuggestions();
    const input = addressEl.value;
    if (activeId != null) drafts.delete(activeId);
    if (input.trim()) send({ type: "navigate", input });
    addressEl.blur();
  } else if (e.key === "Escape") {
    if (suggestOpen) {
      e.preventDefault();
      e.stopPropagation();
      if (activeId != null) drafts.set(activeId, addressEl.value);
      closeSuggestions();
      return;
    }
    closeSuggestions();
    if (activeId != null) drafts.delete(activeId);
    const tab = activeTab();
    addressEl.value = displayOf(tab ? tab.url : "");
    addressEl.blur();
  }
});
reloadStopBtn.addEventListener("click", () => send({ type: loading ? "stop" : "reload" }));
$("back-btn").addEventListener("click", () => send({ type: "back" }));
$("forward-btn").addEventListener("click", () => send({ type: "forward" }));
if (summarizeBtn) {
  summarizeBtn.addEventListener("click", () => {
    if (summarizeBtn.getAttribute("aria-disabled") === "true") return;
    send({ type: "summarize_clicked" });
  });
}
// The address bar keeps its focus, so closing the panel or switching layout can stay there.
for (const btn of [layoutBtn, chatBtn, summarizeBtn, blockerBtn, extensionsBtn, downloadsBtn, bookmarkBtn, menuBtn]) {
  if (btn) btn.addEventListener("mousedown", (e) => e.preventDefault());
}
if (bookmarkBtn) bookmarkBtn.addEventListener("click", () => send({ type: "toggle_bookmark" }));
if (bookmarksSideToggle) {
  bookmarksSideToggle.addEventListener("click", () => {
    const next = !bookmarksSideOpen;
    applyBookmarksSideOpen(next);
    send({ type: "set_bookmarks_side_open", open: next });
  });
}
if (bookmarksOverflowBtn) {
  bookmarksOverflowBtn.addEventListener("click", () => {
    if (!bookmarkOverflowIds.length) return;
    const r = bookmarksOverflowBtn.getBoundingClientRect();
    send({
      type: "bookmark_overflow_menu",
      ids: bookmarkOverflowIds,
      rect: [r.x, r.y, r.width, r.height],
    });
  });
}
if (bookmarksBarEl) {
  bookmarksBarEl.addEventListener("focusin", (e) => {
    if (sideMode) return;
    const controls = visibleBookmarkControls();
    const idx = controls.indexOf(e.target);
    if (idx >= 0) {
      bmFocusIndex = idx;
      syncBookmarkTabIndex();
    }
  });
  bookmarksBarEl.addEventListener("keydown", (e) => {
    if ((e.key === "ContextMenu" || (e.key === "F10" && e.shiftKey)) && document.activeElement && document.activeElement.dataset && document.activeElement.dataset.bmId) {
      e.preventDefault();
      const r = document.activeElement.getBoundingClientRect();
      send({
        type: "bookmark_context_menu",
        id: Number(document.activeElement.dataset.bmId),
        rect: [r.x, r.y, r.width, r.height],
      });
      return;
    }
    if (sideMode) return;
    const controls = visibleBookmarkControls();
    if (!controls.length) return;
    const cur = controls.indexOf(document.activeElement);
    if (cur < 0) return;
    let next = -1;
    if (e.key === "ArrowRight") next = (cur + 1) % controls.length;
    else if (e.key === "ArrowLeft") next = (cur - 1 + controls.length) % controls.length;
    else if (e.key === "Home") next = 0;
    else if (e.key === "End") next = controls.length - 1;
    else if (e.key === "ArrowDown") {
      const el = controls[cur];
      if (el === bookmarksOverflowBtn || el.dataset.bmFolder === "1") {
        e.preventDefault();
        el.click();
      }
      return;
    }
    if (next >= 0) {
      e.preventDefault();
      bmFocusIndex = next;
      syncBookmarkTabIndex();
      controls[next].focus();
    }
  });
}
if (layoutBtn) layoutBtn.addEventListener("click", () => send({ type: "toggle_tab_layout" }));
extensionsBtn.addEventListener("click", () => {
  if (extensionsBtn.getAttribute("aria-disabled") === "true") return;
  const r = extensionsBtn.getBoundingClientRect();
  send({ type: "extensions_menu", rect: [r.x, r.y, r.width, r.height] });
});
downloadsBtn.addEventListener("click", () => {
  const r = downloadsBtn.getBoundingClientRect();
  send({ type: "downloads_menu", rect: [r.x, r.y, r.width, r.height] });
});
blockerBtn.addEventListener("click", () => {
  if (blockerBtn.getAttribute("aria-disabled") !== "true") send({ type: "toggle_blocker" });
});
$("chat-btn").addEventListener("click", () => {
  if (chatBtn && chatBtn.getAttribute("aria-disabled") === "true") return;
  send({ type: "toggle_panel" });
});
$("settings-btn").addEventListener("click", () => send({ type: "open_settings" }));
if (menuBtn) {
  menuBtn.addEventListener("click", () => {
    const r = menuBtn.getBoundingClientRect();
    send({ type: "app_menu", rect: [r.x, r.y, r.width, r.height] });
  });
}
$("new-tab-btn").addEventListener("click", () => send({ type: "new_tab" }));
zoomBtn.addEventListener("click", () => send({ type: "set_zoom", percent: 100 }));
$("cheat-scrim").addEventListener("click", () => send({ type: "close_shortcuts" }));
$("cheat-close").addEventListener("click", () => send({ type: "close_shortcuts" }));
if (pinnedTabsEl) {
  pinnedTabsEl.addEventListener("dragover", (e) => {
    if (dragId == null) return;
    const dragTab = tabs.get(dragId);
    if (!dragTab || (dragTab.owner || "user") !== "user") return;
    if (!dragTab.pin && (!canPin || !isPinnableTab(dragTab))) return;
    e.preventDefault();
    hideInsert();
    clearDropHighlights();
    pinnedTabsEl.classList.add("drop-target");
  });
  pinnedTabsEl.addEventListener("dragleave", (e) => {
    if (!pinnedTabsEl.contains(e.relatedTarget)) {
      pinnedTabsEl.classList.remove("drop-target");
    }
  });
  pinnedTabsEl.addEventListener("drop", (e) => {
    if (dragId == null) return;
    const dragTab = tabs.get(dragId);
    if (!dragTab || (dragTab.owner || "user") !== "user") { clearDragState(); return; }
    e.preventDefault();
    const id = dragId;
    const wasPinned = !!dragTab.pin;
    clearDragState();
    if (!wasPinned && canPin && isPinnableTab(dragTab)) {
      send({ type: "pin_tab", tab_id: id });
    }
  });
}
tabsEl.addEventListener("dragover", (e) => {
  if (dragId == null) return;
  const dragTab = tabs.get(dragId);
  if (!dragTab) return;
  if (dragTab.pin && !canPin) return;
  e.preventDefault();
});
tabsEl.addEventListener("drop", (e) => {
  if (dragId == null) return;
  const dragTab = tabs.get(dragId);
  if (!dragTab) { clearDragState(); return; }
  if (dragTab.pin && canPin) {
    e.preventDefault();
    const id = dragId;
    clearDragState();
    send({ type: "unpin_tab", tab_id: id });
  } else {
    clearDragState();
  }
});

// Empty space in the tab strip, toolbar, or side column drags the window;
// double-click follows the macOS title bar preference. Controls and tabs never move it.
function isDragSurface(target) {
  if (!target || !target.closest) return false;
  if (document.body.classList.contains("cheat-open")) return false;
  if (suggestOpen) return false;
  if (!target.closest("#tab-strip, #toolbar, body")) return false;
  return !target.closest("button, input, a, .tab, .group-header, .group-header-rename, #address-wrap, #private-pill, #external-pill, #cheat-sheet, #suggestions");
}
document.addEventListener("mousedown", (e) => {
  if (suggestOpen && (!e.target || !e.target.closest || !e.target.closest("#address, #suggestions"))) {
    closeSuggestions();
    return;
  }
  if (e.button === 0 && e.detail === 1 && isDragSurface(e.target)) {
    send({ type: "drag_window" });
  }
});
document.addEventListener("dblclick", (e) => {
  if (e.button === 0 && isDragSurface(e.target)) {
    send({ type: "titlebar_double_click" });
  }
});

document.addEventListener("keydown", (e) => {
  if (e.key === "Escape" && !cheatEl.hidden) {
    e.preventDefault();
    send({ type: "close_shortcuts" });
    return;
  }
  if ((e.key === "ContextMenu" || (e.key === "F10" && e.shiftKey)) && document.activeElement) {
    const active = document.activeElement;
    if (active.classList && active.classList.contains("group-header") && !active.classList.contains("agent-group-header") && active.dataset.groupId) {
      e.preventDefault();
      const r = active.getBoundingClientRect();
      send({ type: "group_context_menu", group_id: Number(active.dataset.groupId), rect: [r.x, r.y, r.width, r.height] });
      return;
    }
    if (active.classList && active.classList.contains("tab") && active.dataset.tabId) {
      e.preventDefault();
      const r = active.getBoundingClientRect();
      send({ type: "tab_context_menu", tab_id: Number(active.dataset.tabId), rect: [r.x, r.y, r.width, r.height] });
      return;
    }
  }
  if (typeof e.getModifierState === "function" && e.getModifierState("AltGraph")) return;
  const mod = e.metaKey || e.ctrlKey;
  if (!mod) return;
  const k = e.key.toLowerCase();
  if (k === "l" && !e.shiftKey) { e.preventDefault(); window.__lume_focus_address(); }
  else if (k === "l" && e.shiftKey) { e.preventDefault(); send({ type: "toggle_tab_layout" }); }
  else if (k === "r") { e.preventDefault(); send({ type: "reload" }); }
  else if (k === "t" && !e.shiftKey) { e.preventDefault(); send({ type: "new_tab" }); }
  else if (k === "w") { e.preventDefault(); send({ type: "close_tab", tab_id: activeId }); }
  else if (k === "1" || k === "2" || k === "3" || k === "4" || k === "5" || k === "6" || k === "7" || k === "8" || k === "9") {
    e.preventDefault();
    const visibleIds = [...tabs.values()]
      .filter((t) => !(t.group != null && groups.get(t.group)?.collapsed))
      .map((t) => t.id);
    const idx = k === "9" && visibleIds.length > 9 ? visibleIds.length - 1 : Number(k) - 1;
    if (visibleIds[idx] != null) send({ type: "activate_tab", tab_id: visibleIds[idx] });
  }
  else if (e.key === "[") { e.preventDefault(); send({ type: "previous_tab" }); }
  else if (e.key === "]") { e.preventDefault(); send({ type: "next_tab" }); }
  else if (e.key === "+" || e.key === "=") { e.preventDefault(); send({ type: "zoom_in" }); }
  else if (e.key === "-" || e.key === "_") { e.preventDefault(); send({ type: "zoom_out" }); }
  else if (k === "0") { e.preventDefault(); send({ type: "set_zoom", percent: 100 }); }
  else if (k === "d" && !e.shiftKey && !e.altKey) { e.preventDefault(); send({ type: "toggle_bookmark" }); }
  else if (k === "d" && e.shiftKey && !e.altKey) { e.preventDefault(); send({ type: "toggle_pin_tab" }); }
  else if ((k === "b" || e.code === "KeyB") && e.shiftKey && !e.altKey) { e.preventDefault(); send({ type: "toggle_bookmarks_bar" }); }
  else if ((k === "b" || e.code === "KeyB") && e.altKey && !e.shiftKey) { e.preventDefault(); send({ type: "open_bookmarks" }); }
  else if (k === "y" && !e.shiftKey) { e.preventDefault(); send({ type: "open_history" }); }
  else if (k === "j" && e.shiftKey) { e.preventDefault(); send({ type: "open_downloads" }); }
  else if (e.key === ",") { e.preventDefault(); send({ type: "open_settings" }); }
  else if (e.key === "/") { e.preventDefault(); send({ type: "toggle_shortcuts" }); }
  else if (k === "s" && e.shiftKey) { e.preventDefault(); if (summarizeBtn && summarizeBtn.getAttribute("aria-disabled") !== "true") send({ type: "summarize_clicked" }); }
  else if (k === "a" && e.shiftKey) { e.preventDefault(); send({ type: "toggle_panel" }); }
});

renderAddress(); renderProgress();
send({ type: "ready" });
