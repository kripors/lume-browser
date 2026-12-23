"use strict";
// Chrome behaviour. Page-derived strings are only ever assigned via
// textContent / value properties, never innerHTML (T-01-03).
const $ = (id) => document.getElementById(id);
const addressEl = $("address");
const tabsEl = $("tabs");
const insertEl = $("insert-indicator");
const progressEl = $("progress");
const progressFill = $("progress-fill");
const reloadStopBtn = $("reload-stop-btn");
const reloadIcon = $("reload-icon");
const stopIcon = $("stop-icon");
const lockIcon = $("lock-icon");
const notSecure = $("not-secure-label");
const zoomBtn = $("zoom-indicator");
const privatePill = $("private-pill");
function applyPrivate(isPrivate) {
  document.body.classList.toggle("private", !!isPrivate);
  if (privatePill) privatePill.hidden = !isPrivate;
}
// Initial payload: host puts ?private=1 on the chrome URL for private
// windows, so theme + pill are correct before any IPC event arrives.
applyPrivate(new URLSearchParams(location.search).has("private"));
const trustedNoticeEl = $("trusted-notice");
if ($("trusted-notice-close")) {
  $("trusted-notice-close").addEventListener("click", () => { trustedNoticeEl.hidden = true; });
}
const cheatEl = $("cheat-sheet");
const cheatRowsEl = $("cheat-rows");

let tabs = new Map(); // id -> TabInfo snapshot from host
let activeId = null;
let loading = false;
let progress = null;
// Per-tab unsubmitted address text (T-02-03): keyed by TabId, cleared on
// Enter/Esc/navigation in that tab. In-memory chrome state only.
const drafts = new Map();
let dragId = null;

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
  const isHttps = url.startsWith("https://");
  // SVGElement has no `hidden` IDL property; toggle the attribute.
  lockIcon.toggleAttribute("hidden", !isHttps);
  notSecure.hidden = !(isHttp && url);
  lockIcon.setAttribute("aria-label", "Secure connection");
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
  reloadStopBtn.setAttribute("aria-label", loading ? "Stop" : "Reload");
  reloadStopBtn.title = loading ? "Stop" : "Reload";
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
  if (tab.favicon) {
    const img = document.createElement("img");
    img.width = 16; img.height = 16; img.alt = "";
    img.onerror = () => { img.replaceWith(globeNode()); };
    img.src = tab.favicon;
    wrap.appendChild(img);
    return wrap;
  }
  // Fallback chain: globe (new-tab/error) -> first-letter tile (real page).
  if (!tab.url || tab.title === "Can't reach this page") {
    wrap.appendChild(globeNode());
  } else {
    const host = displayOf(tab.url).split("/")[0] || tab.title || "?";
    const tile = document.createElement("span");
    tile.className = "letter-tile";
    tile.textContent = (host[0] || "?").toUpperCase();
    wrap.appendChild(tile);
  }
  return wrap;
}

function globeNode() {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 16 16"); svg.setAttribute("width", "16"); svg.setAttribute("height", "16");
  const c = document.createElementNS("http://www.w3.org/2000/svg", "circle");
  c.setAttribute("cx", "8"); c.setAttribute("cy", "8"); c.setAttribute("r", "6.5");
  c.setAttribute("fill", "none"); c.setAttribute("stroke", "currentColor");
  svg.appendChild(c); return svg;
}

function renderTabs() {
  tabsEl.textContent = "";
  let activeEl = null;
  for (const tab of tabs.values()) {
    const el = document.createElement("div");
    el.className = "tab" + (tab.id === activeId ? " active" : "") + (tab.sleeping ? " sleeping" : "");
    el.setAttribute("role", "tab");
    el.setAttribute("aria-selected", tab.id === activeId ? "true" : "false");
    el.draggable = true;
    el.dataset.tabId = String(tab.id);
    el.title = (tab.title || "") + (tab.sleeping ? " (sleeping)" : "");
    el.appendChild(faviconNode(tab));
    const t = document.createElement("span");
    t.className = "tab-title";
    t.textContent = tab.title || "New Tab";
    el.appendChild(t);
    const close = document.createElement("button");
    close.className = "tab-close";
    close.setAttribute("aria-label", "Close tab");
    close.title = "Close tab";
    const x = document.createElementNS("http://www.w3.org/2000/svg", "svg");
    x.setAttribute("viewBox", "0 0 16 16"); x.setAttribute("width", "10"); x.setAttribute("height", "10");
    const p = document.createElementNS("http://www.w3.org/2000/svg", "path");
    p.setAttribute("d", "M4 4l8 8M12 4l-8 8");
    p.setAttribute("stroke", "currentColor"); p.setAttribute("stroke-width", "1.8");
    p.setAttribute("fill", "none"); p.setAttribute("stroke-linecap", "round");
    x.appendChild(p);
    close.appendChild(x);
    close.addEventListener("click", (e) => { e.stopPropagation(); send({ type: "close_tab", tab_id: tab.id }); });
    el.appendChild(close);
    el.addEventListener("click", () => send({ type: "activate_tab", tab_id: tab.id }));
    el.addEventListener("auxclick", (e) => { if (e.button === 1) send({ type: "close_tab", tab_id: tab.id }); });
    el.addEventListener("mousedown", (e) => { if (e.button === 1) e.preventDefault(); });
    el.addEventListener("dragstart", (e) => {
      dragId = tab.id;
      e.dataTransfer.effectAllowed = "move";
      try { e.dataTransfer.setData("text/plain", String(tab.id)); } catch (_) {}
    });
    el.addEventListener("dragend", () => { dragId = null; insertEl.hidden = true; });
    el.addEventListener("dragover", (e) => {
      if (dragId == null || dragId === tab.id) return;
      e.preventDefault();
      const r = el.getBoundingClientRect();
      const strip = $("tab-strip").getBoundingClientRect();
      insertEl.hidden = false;
      insertEl.style.left = (e.clientX < r.left + r.width / 2 ? r.left : r.right) - strip.left + "px";
      insertEl.dataset.beforeId = String(tab.id);
      insertEl.dataset.after = e.clientX < r.left + r.width / 2 ? "1" : "0";
    });
    el.addEventListener("drop", (e) => {
      e.preventDefault();
      const ids = [...tabs.keys()];
      const from = ids.indexOf(dragId);
      let to = ids.indexOf(tab.id);
      if (e.clientX >= r_left(el) + el.getBoundingClientRect().width / 2) to += 1;
      if (from < to) to -= 1;
      insertEl.hidden = true;
      if (from >= 0 && to >= 0) send({ type: "move_tab", tab_id: dragId, to_index: to });
      dragId = null;
    });
    tabsEl.appendChild(el);
    if (tab.id === activeId) activeEl = el;
  }
  if (activeEl) activeEl.scrollIntoView({ block: "nearest", inline: "nearest" });
}

// Window resizes don't re-render the strip; keep the active tab in view (UAT item 1).
window.addEventListener("resize", () => {
  const el = tabsEl.querySelector(".tab.active");
  if (el) el.scrollIntoView({ block: "nearest", inline: "nearest" });
});

function r_left(el) { return el.getBoundingClientRect().left; }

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
      tabs = next;
      activeId = event.active_id == null ? null : event.active_id;
      loading = !!(activeTab() && activeTab().loading);
      renderTabs();
      renderAddress();
      renderNav();
      break;
    }
    case "tab_activated":
      activeId = event.tab_id;
      renderTabs();
      renderAddress();
      renderNav();
      break;
    case "window_kind_changed":
      applyPrivate(!!event.private);
      break;
    case "title_changed": {
      const tab = activeTab();
      if (tab) { tab.title = event.title || "New Tab"; renderTabs(); }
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
    case "trusted_input_explanation":
      if (trustedNoticeEl) trustedNoticeEl.hidden = false;
      break;
    case "zoom_changed": {
      const tab = activeTab();
      if (tab) tab.zoom = event.zoom;
      renderAddress();
      break;
    }
    case "cheat_sheet_opened": {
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
  }
};

window.__lume_focus_address = () => {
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
  send({ type: "address_focus_changed", focused: false });
  renderAddress();
});
addressEl.addEventListener("input", () => {
  if (activeId != null) drafts.set(activeId, addressEl.value);
});
addressEl.addEventListener("keydown", (e) => {
  if (e.key === "Enter") {
    const input = addressEl.value;
    if (activeId != null) drafts.delete(activeId);
    if (input.trim()) send({ type: "navigate", input });
    addressEl.blur();
  } else if (e.key === "Escape") {
    if (activeId != null) drafts.delete(activeId);
    const tab = activeTab();
    addressEl.value = displayOf(tab ? tab.url : "");
    addressEl.blur();
  }
});
reloadStopBtn.addEventListener("click", () => send({ type: loading ? "stop" : "reload" }));
$("back-btn").addEventListener("click", () => send({ type: "back" }));
$("forward-btn").addEventListener("click", () => send({ type: "forward" }));
$("chat-btn").addEventListener("click", () => { /* D-02: inert until Phase 4 */ });
$("new-tab-btn").addEventListener("click", () => send({ type: "new_tab" }));
zoomBtn.addEventListener("click", () => send({ type: "set_zoom", percent: 100 }));
$("cheat-scrim").addEventListener("click", () => send({ type: "close_shortcuts" }));
$("cheat-close").addEventListener("click", () => send({ type: "close_shortcuts" }));
tabsEl.addEventListener("dragover", (e) => { if (dragId != null) e.preventDefault(); });

document.addEventListener("keydown", (e) => {
  if (e.key === "Escape" && !cheatEl.hidden) {
    e.preventDefault();
    send({ type: "close_shortcuts" });
    return;
  }
  const mod = e.metaKey || e.ctrlKey;
  if (!mod) return;
  const k = e.key.toLowerCase();
  if (k === "l") { e.preventDefault(); window.__lume_focus_address(); }
  else if (k === "r") { e.preventDefault(); send({ type: "reload" }); }
  else if (k === "t" && !e.shiftKey) { e.preventDefault(); send({ type: "new_tab" }); }
  else if (k === "w") { e.preventDefault(); send({ type: "close_tab", tab_id: activeId }); }
  else if (k === "1" || k === "2" || k === "3" || k === "4" || k === "5" || k === "6" || k === "7" || k === "8" || k === "9") {
    e.preventDefault();
    const ids = [...tabs.keys()];
    const idx = k === "9" && ids.length > 9 ? ids.length - 1 : Number(k) - 1;
    if (ids[idx] != null) send({ type: "activate_tab", tab_id: ids[idx] });
  }
  else if (e.key === "[") { e.preventDefault(); send({ type: "previous_tab" }); }
  else if (e.key === "]") { e.preventDefault(); send({ type: "next_tab" }); }
  else if (e.key === "+" || e.key === "=") { e.preventDefault(); send({ type: "zoom_in" }); }
  else if (e.key === "-" || e.key === "_") { e.preventDefault(); send({ type: "zoom_out" }); }
  else if (k === "0") { e.preventDefault(); send({ type: "set_zoom", percent: 100 }); }
  else if (e.key === "/") { e.preventDefault(); send({ type: "toggle_shortcuts" }); }
});

renderAddress(); renderProgress();
