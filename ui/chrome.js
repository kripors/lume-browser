"use strict";
// Chrome behaviour. Page-derived strings are only ever assigned via
// textContent / value properties, never innerHTML (T-01-03).
const $ = (id) => document.getElementById(id);
const addressEl = $("address");
const tabEl = $("active-tab");
const titleEl = $("tab-title");
const faviconEl = $("favicon");
const progressEl = $("progress");
const progressFill = $("progress-fill");
const reloadStopBtn = $("reload-stop-btn");
const reloadIcon = $("reload-icon");
const stopIcon = $("stop-icon");
const lockIcon = $("lock-icon");
const notSecure = $("not-secure-label");

let currentUrl = ""; // full URL of the active page ("" on new tab)
let displayUrl = ""; // D-11 unfocused display form
let secure = false;
let loading = false;
let progress = null;

function send(cmd) {
  window.ipc.postMessage(JSON.stringify(cmd));
}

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
  const focused = document.activeElement === addressEl;
  if (!focused) addressEl.value = displayUrl;
  const isHttp = currentUrl.startsWith("http://");
  const isHttps = currentUrl.startsWith("https://");
  lockIcon.hidden = !isHttps;
  notSecure.hidden = !(isHttp && currentUrl);
  lockIcon.setAttribute("aria-label", "Secure connection");
}

function renderProgress() {
  progressEl.hidden = !loading;
  progressEl.classList.toggle("indeterminate", loading && progress == null);
  if (loading && progress != null) {
    progressFill.style.width = Math.round(Math.min(1, Math.max(0, progress)) * 100) + "%";
  }
  reloadIcon.hidden = loading;
  stopIcon.hidden = !loading;
  reloadStopBtn.setAttribute("aria-label", loading ? "Stop" : "Reload");
  reloadStopBtn.title = loading ? "Stop" : "Reload";
}

function renderFavicon(url) {
  faviconEl.textContent = "";
  if (url) {
    const img = document.createElement("img");
    img.width = 16; img.height = 16; img.alt = "";
    img.onerror = () => renderFavicon(null);
    img.src = url;
    faviconEl.appendChild(img);
  } else {
    const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
    svg.setAttribute("viewBox", "0 0 16 16"); svg.setAttribute("width", "16"); svg.setAttribute("height", "16");
    const c = document.createElementNS("http://www.w3.org/2000/svg", "circle");
    c.setAttribute("cx", "8"); c.setAttribute("cy", "8"); c.setAttribute("r", "6.5");
    c.setAttribute("fill", "none"); c.setAttribute("stroke", "currentColor");
    svg.appendChild(c); faviconEl.appendChild(svg);
  }
}

window.__lume_receive = (event) => {
  switch (event.type) {
    case "title_changed":
      titleEl.textContent = event.title || "New Tab";
      tabEl.title = titleEl.textContent;
      break;
    case "url_changed":
      currentUrl = event.url || "";
      displayUrl = displayOf(currentUrl);
      renderAddress();
      break;
    case "secure_state_changed":
      secure = !!event.secure;
      renderAddress();
      break;
    case "favicon_changed":
      renderFavicon(event.url || null);
      break;
    case "progress_changed":
      if (event.progress == null) { loading = false; progress = null; }
      else { loading = true; progress = event.progress; }
      renderProgress();
      break;
    case "navigation_state_changed":
      $("back-btn").disabled = !event.can_go_back;
      $("forward-btn").disabled = !event.can_go_forward;
      break;
  }
};

window.__lume_focus_address = () => {
  addressEl.focus();
  addressEl.select();
};

addressEl.addEventListener("focus", () => {
  addressEl.value = currentUrl;
  addressEl.select();
});
addressEl.addEventListener("blur", renderAddress);
addressEl.addEventListener("keydown", (e) => {
  if (e.key === "Enter") {
    const input = addressEl.value;
    if (input.trim()) send({ type: "navigate", input });
    addressEl.blur();
  } else if (e.key === "Escape") {
    addressEl.value = displayUrl;
    addressEl.blur();
  }
});
reloadStopBtn.addEventListener("click", () => send({ type: loading ? "stop" : "reload" }));
$("back-btn").addEventListener("click", () => send({ type: "back" }));
$("forward-btn").addEventListener("click", () => send({ type: "forward" }));
$("chat-btn").addEventListener("click", () => { /* D-02: inert until Phase 4 */ });

document.addEventListener("keydown", (e) => {
  const mod = e.metaKey || e.ctrlKey;
  if (!mod) return;
  if (e.key.toLowerCase() === "l") { e.preventDefault(); window.__lume_focus_address(); }
  else if (e.key.toLowerCase() === "r") { e.preventDefault(); send({ type: "reload" }); }
});

renderAddress(); renderProgress(); renderFavicon(null);
