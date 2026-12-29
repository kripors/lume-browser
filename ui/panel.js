"use strict";
// Panel behaviour. Agent/page text is only ever assigned via
// textContent/createTextNode — DOM is built exclusively with
// createElement — so message content can never become markup.
// The panel never navigates and never loads remote content
// (strict CSP in panel.html); links ask the host to open a tab.
const $ = (id) => document.getElementById(id);
const messagesEl = $("messages");
const emptyEl = $("empty-state");
const inputEl = $("composer-input");
const sendBtn = $("send-btn");
const sendIcon = $("send-icon");
const stopIcon = $("stop-icon");
const jumpBtn = $("jump-latest");

let running = false;
let stopping = false;
let gateWaiting = false;
let pendingId = null;
let chipLabel = tr("No page attached");
const cardEl = $("permission-card");
const chipEl = $("context-chip");
const readonlyBtn = $("readonly-toggle");
const activityBtn = $("activity-btn");
const statusEl = $("agent-status");
const auditView = $("audit-view");
let readOnly = false;
let controlKnown = false;
let agentState = "hidden";
let auditOpen = false;
let auditEntries = [];
let thinkingEl = null;
let startingEl = null;
let composing = false;
let stuckToBottom = true;
// message_id -> {turn, content, caret, copyBtn, complete, json}
const agentBlocks = new Map();
// call_id -> {line, icon, phraseEl, state, donePhrase}
const toolCalls = new Map();

function send(cmd) {
  window.ipc.postMessage(JSON.stringify(cmd));
}

function hideEmpty() {
  if (emptyEl) emptyEl.hidden = true;
}

function distanceFromBottom() {
  return messagesEl.scrollHeight - messagesEl.scrollTop - messagesEl.clientHeight;
}

function scrollToBottom() {
  messagesEl.scrollTop = messagesEl.scrollHeight;
}

function afterAppend() {
  if (stuckToBottom) scrollToBottom();
  jumpBtn.hidden = stuckToBottom;
}

function setStuck(next) {
  stuckToBottom = next;
  jumpBtn.hidden = next;
  if (next) scrollToBottom();
}

// The status strip, the card and the composer change the height of the
// list. That is not the user scrolling up, so keep following the end.
let listHeight = messagesEl.clientHeight;
function listResized() {
  if (messagesEl.clientHeight === listHeight) return false;
  listHeight = messagesEl.clientHeight;
  if (stuckToBottom) scrollToBottom();
  return true;
}
new ResizeObserver(listResized).observe(messagesEl);
messagesEl.addEventListener("scroll", () => {
  if (!listResized()) setStuck(distanceFromBottom() <= 48);
});
jumpBtn.addEventListener("click", () => setStuck(true));

// Insert a top-level block by event sequence (null seq appends).
function insertBySeq(el, seq) {
  if (seq == null) {
    messagesEl.appendChild(el);
    return;
  }
  el.dataset.seq = String(seq);
  // Only a later event goes above: user messages and system lines carry
  // no sequence and keep their place.
  for (const child of messagesEl.children) {
    if (child.dataset.seq && Number(child.dataset.seq) > seq) {
      child.before(el);
      return;
    }
  }
  messagesEl.appendChild(el);
}

// ---- small DOM helpers (no markup parsing anywhere) ----

function makeSvg(paths, cls) {
  const svg = document.createElementNS("http://www.w3.org/2000/svg", "svg");
  svg.setAttribute("viewBox", "0 0 16 16");
  svg.setAttribute("width", "16");
  svg.setAttribute("height", "16");
  if (cls) svg.setAttribute("class", cls);
  for (const d of paths) {
    const path = document.createElementNS("http://www.w3.org/2000/svg", "path");
    path.setAttribute("d", d);
    path.setAttribute("fill", "none");
    path.setAttribute("stroke", "currentColor");
    path.setAttribute("stroke-width", "1.4");
    path.setAttribute("stroke-linecap", "round");
    path.setAttribute("stroke-linejoin", "round");
    svg.appendChild(path);
  }
  return svg;
}

function toolIcon(state) {
  if (state === "running") return makeSvg(["M13.5 8a5.5 5.5 0 1 1-1.6-3.9M13.5 2v3h-3"], "spin");
  if (state === "failed") return makeSvg(["M8 2.5 14 13H2Z", "M8 7v3.2", "M8 11.6v.1"], "destructive");
  return makeSvg(["M3 8.5 6.5 12 13 4.5"]);
}

function makeCopyButton(label, getText) {
  const btn = document.createElement("button");
  btn.type = "button";
  btn.className = "copy-btn";
  btn.setAttribute("aria-label", label);
  btn.textContent = tr("Copy");
  btn.addEventListener("click", () => {
    const text = getText();
    const done = () => {
      btn.textContent = tr("Copied");
      setTimeout(() => {
        btn.textContent = tr("Copy");
      }, 1500);
    };
    if (navigator.clipboard && navigator.clipboard.writeText) {
      navigator.clipboard.writeText(text).then(done, () => fallbackCopy(text, done));
    } else {
      fallbackCopy(text, done);
    }
  });
  return btn;
}

function fallbackCopy(text, done) {
  const ta = document.createElement("textarea");
  ta.value = text;
  ta.style.position = "fixed";
  ta.style.opacity = "0";
  document.body.appendChild(ta);
  ta.select();
  try {
    document.execCommand("copy");
  } catch (e) {
    // Clipboard unavailable; leave the label unchanged.
    ta.remove();
    return;
  }
  ta.remove();
  done();
}

// ---- markdown node tree -> DOM (host-parsed, inert by construction) ----

function buildNodes(nodes, parent) {
  for (const node of nodes || []) buildNode(node, parent);
}

function buildNode(node, parent) {
  const t = node.t || "text";
  if (t === "text") {
    parent.appendChild(document.createTextNode(node.text || ""));
    return;
  }
  if (t === "code") {
    const el = document.createElement("code");
    el.textContent = node.text || plainOf(node);
    parent.appendChild(el);
    return;
  }
  if (t === "pre") {
    const wrap = document.createElement("div");
    wrap.className = "code-block";
    const pre = document.createElement("pre");
    pre.textContent = node.text != null ? node.text : plainOf(node);
    const copy = makeCopyButton(tr("Copy code"), () => pre.textContent);
    wrap.appendChild(pre);
    wrap.appendChild(copy);
    parent.appendChild(wrap);
    return;
  }
  if (t === "a") {
    const href = node.href || "";
    // Defense in depth: the host only emits http/https anchors.
    if (/^https?:\/\//i.test(href) && href.includes("://")) {
      const a = document.createElement("a");
      a.setAttribute("href", href);
      a.setAttribute("title", href);
      a.addEventListener("click", (e) => {
        e.preventDefault();
        send({ type: "open_user_tab", url: href });
      });
      buildNodes(node.c, a);
      parent.appendChild(a);
    } else {
      buildNodes(node.c, parent);
    }
    return;
  }
  if (t === "table") {
    const wrap = document.createElement("div");
    wrap.className = "table-scroll";
    const table = document.createElement("table");
    buildNodes(node.c, table);
    wrap.appendChild(table);
    parent.appendChild(wrap);
    return;
  }
  const tagByType = {
    p: "p", strong: "strong", em: "em", ul: "ul", ol: "ol", li: "li",
    h1: "h1", h2: "h2", h3: "h3", blockquote: "blockquote",
    tr: "tr", th: "th", td: "td",
  };
  const tag = tagByType[t] || "span";
  const el = document.createElement(tag);
  if (t === "ol" && node.start != null && node.start !== 1) {
    el.setAttribute("start", String(node.start));
  }
  buildNodes(node.c, el);
  parent.appendChild(el);
}

// Text for Copy: one blank line between blocks, one line per list item
// or table row. Never read from the DOM, which also holds buttons.
function plainText(nodes) {
  const inline = new Set(["text", "code", "strong", "em", "a", "td", "th"]);
  const lines = (list) => {
    let out = "";
    for (const node of list || []) {
      if (inline.has(node.t)) {
        out += plainOf(node);
        if (node.t === "td" || node.t === "th") out += "\t";
      } else {
        const body = node.t === "pre" ? node.text || "" : lines(node.c);
        out += (out && !out.endsWith("\n") ? "\n" : "") + body.replace(/[\t\n]+$/, "") + "\n";
      }
    }
    return out;
  };
  return (nodes || []).map((n) => lines([n]).trimEnd()).join("\n\n");
}

function plainOf(node) {
  let out = "";
  if (node.t === "code" && node.text) out += node.text;
  if (node.t === "text" && node.text) out += node.text;
  for (const c of node.c || []) out += plainOf(c);
  return out;
}

// Selection save/restore across a streaming rebuild of one block.
function offsetWithin(root, container, offset) {
  const pre = document.createRange();
  pre.selectNodeContents(root);
  pre.setEnd(container, offset);
  return pre.toString().length;
}

function selectionOffsetsWithin(root) {
  const sel = window.getSelection();
  if (!sel || sel.rangeCount === 0) return null;
  const range = sel.getRangeAt(0);
  if (!root.contains(range.startContainer) || !root.contains(range.endContainer)) {
    return null;
  }
  return [
    offsetWithin(root, range.startContainer, range.startOffset),
    offsetWithin(root, range.endContainer, range.endOffset),
  ];
}

function restoreSelection(root, offsets) {
  if (!offsets) return;
  const locate = (offset) => {
    const walker = document.createTreeWalker(root, NodeFilter.SHOW_TEXT);
    let remaining = offset;
    let node;
    let last = null;
    while ((node = walker.nextNode())) {
      last = node;
      if (remaining <= node.textContent.length) return [node, remaining];
      remaining -= node.textContent.length;
    }
    return last ? [last, last.textContent.length] : null;
  };
  const start = locate(offsets[0]);
  const end = locate(offsets[1]);
  if (!start || !end) return;
  const range = document.createRange();
  range.setStart(start[0], start[1]);
  range.setEnd(end[0], end[1]);
  const sel = window.getSelection();
  sel.removeAllRanges();
  sel.addRange(range);
}

function renderAssistant(event) {
  hideEmpty();
  clearThinking();
  clearStarting();
  let block = agentBlocks.get(event.message_id);
  if (!block) {
    const turn = document.createElement("div");
    turn.className = "turn agent-turn";
    const content = document.createElement("div");
    content.className = "agent-content";
    turn.appendChild(content);
    const copyBtn = makeCopyButton(tr("Copy message"), () => plainText(block.nodes));
    turn.appendChild(copyBtn);
    insertBySeq(turn, event.seq);
    block = { turn, content, copyBtn, complete: false, json: "", nodes: [] };
    agentBlocks.set(event.message_id, block);
  }
  const json = JSON.stringify(event.nodes);
  if (json !== block.json) {
    const offsets = selectionOffsetsWithin(block.content);
    block.content.textContent = "";
    buildNodes(event.nodes && event.nodes.c, block.content);
    block.json = json;
    block.nodes = (event.nodes && event.nodes.c) || [];
    restoreSelection(block.content, offsets);
  }
  block.complete = !!event.complete;
  // Streaming caret lives in the copy-free content flow.
  let caret = block.content.querySelector(".stream-caret");
  if (!event.complete) {
    if (!caret) {
      caret = document.createElement("span");
      caret.className = "stream-caret";
      block.content.appendChild(caret);
    }
  } else if (caret) {
    caret.remove();
  }
  afterAppend();
}

function appendUserBubble(text, frozenChip) {
  hideEmpty();
  const turn = document.createElement("div");
  turn.className = "turn user-turn";
  const bubble = document.createElement("div");
  bubble.className = "bubble user";
  bubble.textContent = text;
  turn.appendChild(bubble);
  // A saved conversation keeps the chip in the language of its day.
  if (frozenChip && ![tr("No page attached"), "No page attached"].includes(frozenChip)) {
    const chip = document.createElement("span");
    chip.className = "frozen-chip";
    chip.textContent = frozenChip;
    turn.appendChild(chip);
  }
  turn.appendChild(makeCopyButton(tr("Copy message"), () => bubble.textContent));
  messagesEl.appendChild(turn);
  return turn;
}

function announcePolite(text) {
  const live = $("live-polite");
  if (live && text) live.textContent = text;
}

// Thread lines carry no live role of their own: the message list is
// aria-live=off and the single polite region above announces status
// and system lines exactly once (no double announcement).
function appendStatus(text, isError) {
  hideEmpty();
  const el = document.createElement("div");
  el.className = "status-line" + (isError ? " error" : "");
  el.textContent = text;
  messagesEl.appendChild(el);
  announcePolite(text);
  afterAppend();
  return el;
}

function clearThinking() {
  if (thinkingEl) {
    thinkingEl.remove();
    thinkingEl = null;
  }
}

const pickerEl = $("agent-picker");
const pickerWrapEl = $("agent-picker-wrap");
const pickerReasonEl = $("agent-picker-reason");
const newConvBtn = $("new-conversation-btn");
let starting = false;

function agentName() {
  const opt = pickerEl && pickerEl.selectedOptions && pickerEl.selectedOptions[0];
  return opt ? opt.textContent : "Claude Code";
}

function restorePlaceholder() {
  inputEl.placeholder = tr("Message {agent}…", { agent: agentName() });
}

// Empty state + composer placeholder name the picked agent (E3).
function updateAgentChrome(name) {
  const heading = $("empty-heading");
  const body = $("empty-body");
  if (heading) heading.textContent = tr("Chat with {agent}", { agent: name });
  if (body) {
    body.textContent = tr("Ask {agent} to look at or change the page you're viewing. Type @ to mention another open tab. It only starts when you send your first message or open the model list.", { agent: name });
  }
  if (!starting) restorePlaceholder();
}

// Picker options render from the host's AgentDef registry list, so
// options and definitions cannot drift. The host owns the active id:
// an AgentList for a different agent than a pending switch is the
// revert render (bar stays); for the pending target it is the
// confirmation render (bar hides).
let switchPendingTo = null;
function renderAgentList(event) {
  if (!pickerEl) return;
  while (pickerEl.firstChild) pickerEl.removeChild(pickerEl.firstChild);
  for (const opt of event.options || []) {
    const el = document.createElement("option");
    el.value = opt.id;
    el.textContent = opt.name;
    pickerEl.appendChild(el);
  }
  pickerEl.value = event.active_id || "";
  const opt = pickerEl.selectedOptions && pickerEl.selectedOptions[0];
  if (opt) updateAgentChrome(opt.textContent);
  if (switchPendingTo && event.active_id === switchPendingTo) {
    hideSwitchBar();
  }
  applyHeaderDisabled();
}

function hideSwitchBar() {
  const bar = $("switch-bar");
  const move = bar.contains(document.activeElement);
  bar.hidden = true;
  if (move) inputEl.focus();
  switchPendingTo = null;
}

function showSwitchWarning(event) {
  const bar = $("switch-bar");
  if (!bar) return;
  const text = $("switch-bar-text");
  if (text) {
    text.textContent =
      tr("Start a new conversation with {agent}? The current conversation will end.", { agent: event.to_name });
  }
  const keep = $("switch-keep");
  if (keep) keep.textContent = tr("Keep {agent}", { agent: event.from_name });
  bar.hidden = false;
  switchPendingTo = event.to_id || null;
  const start = $("switch-start");
  if (start) start.focus();
}

function cancelSwitch() {
  hideSwitchBar();
  send({ type: "cancel_switch" });
  if (pickerEl) pickerEl.focus();
}

window.__lume_switch_bar_present = () => {
  const bar = $("switch-bar");
  return !!(bar && !bar.hidden);
};

// Header states: while starting/running the picker carries the real
// disabled attribute (reason on wrapper title + describedby span)
// and new-conversation goes aria-disabled with appended tooltip.
function applyHeaderDisabled() {
  const busy = running || starting;
  if (pickerEl) pickerEl.disabled = busy;
  const reason = busy ? tr("Stop the current reply before switching agent") : "";
  modelBtn.disabled = busy;
  if (busy) closeModels();
  if (pickerWrapEl) pickerWrapEl.title = reason;
  if (pickerReasonEl) pickerReasonEl.textContent = reason;
  if (newConvBtn) {
    newConvBtn.setAttribute("aria-disabled", busy ? "true" : "false");
    newConvBtn.title = busy
      ? tr("New conversation — wait for the current reply to finish")
      : tr("New conversation");
  }
}

// ---- model picker (the agent lists its models; the host asks it) ----
const modelBtn = $("model-btn");
const modelMenu = $("model-menu");
const modelSearch = $("model-search");
const modelStatus = $("model-status");
const modelList = $("model-list");
let models = { current: "", name: "", options: null }; // options: null = not asked yet
let modelIndex = 0;

function renderModelButton() {
  const name = tr(models.name);
  $("model-name").textContent = name || tr("Model");
  modelBtn.title = name ? tr("Model: {name}", { name }) : tr("Model");
  modelBtn.setAttribute("aria-label", modelBtn.title);
}

function renderModelList() {
  modelList.textContent = "";
  modelSearch.removeAttribute("aria-activedescendant");
  const all = models.options || [];
  const query = foldText(modelSearch.value.trim());
  const found = all.filter((m) => foldText(`${m.name} ${tr(m.name)} ${m.value}`).includes(query));
  found.forEach((model, i) => {
    const option = optionRow(`model-${i}`, tr(model.name), tr(model.description || ""));
    option.classList.toggle("current", model.value === models.current);
    option.addEventListener("click", () => pickModel(model));
    option.model = model;
    modelList.appendChild(option);
  });
  modelStatus.textContent = !models.options
    ? tr("Loading models…")
    : !all.length
      ? tr("This agent does not offer a choice of model")
      : found.length ? "" : tr("No model found");
  modelIndex = highlight(modelList, modelSearch, query ? 0 : Math.max(0, found.findIndex((m) => m.value === models.current)));
}

function openModels() {
  modelMenu.hidden = false;
  modelBtn.setAttribute("aria-expanded", "true");
  modelSearch.value = "";
  renderModelList();
  modelSearch.focus();
  if (!models.options) send({ type: "list_models" });
}

function closeModels() {
  if (modelMenu.hidden) return;
  // A hidden field cannot keep the keyboard.
  const move = modelMenu.contains(document.activeElement);
  modelMenu.hidden = true;
  modelBtn.setAttribute("aria-expanded", "false");
  if (move) inputEl.focus();
}

function pickModel(model) {
  closeModels();
  if (model.value !== models.current) send({ type: "pick_model", value: model.value });
}

// Keep the cursor where it is while clicking: leaving the field closes
// the list.
modelBtn.addEventListener("mousedown", (e) => e.preventDefault());
modelMenu.addEventListener("mousedown", (e) => {
  if (e.target !== modelSearch) e.preventDefault();
});
modelBtn.addEventListener("click", () => (modelMenu.hidden ? openModels() : closeModels()));
modelSearch.addEventListener("input", renderModelList);
modelSearch.addEventListener("blur", closeModels);
modelSearch.addEventListener("keydown", (e) => {
  if (imeActiveNow(e)) return;
  if (e.key === "ArrowDown") modelIndex = highlight(modelList, modelSearch, modelIndex + 1);
  else if (e.key === "ArrowUp") modelIndex = highlight(modelList, modelSearch, modelIndex - 1);
  else if (e.key === "Enter") {
    if (modelList.children.length) pickModel(modelList.children[modelIndex].model);
  } else if (e.key === "Escape") closeModels();
  else return;
  e.preventDefault();
  e.stopPropagation(); // Esc closes the list, not the panel
});

function clearStarting() {
  if (startingEl) {
    startingEl.remove();
    startingEl = null;
  }
  if (starting) {
    starting = false;
    restorePlaceholder();
    applyHeaderDisabled();
  }
}

function showThinking() {
  clearThinking();
  thinkingEl = appendStatus(tr("Thinking…"), false);
}

function removeErrorCard() {
  // A removed button cannot keep the keyboard.
  const move = document.activeElement?.closest(".error-card") != null;
  for (const card of messagesEl.querySelectorAll(".error-card")) card.remove();
  if (move) inputEl.focus();
  errorCardPresent = false;
  applyGateWaiting();
}

function renderErrorCard(event) {
  hideEmpty();
  clearThinking();
  clearStarting();
  closeModels();
  failRunningTools();
  setRunning(false);
  // One card at a time: a new failure replaces the old card node.
  removeErrorCard();
  if (homeTab != null) shownIn.add(homeTab);
  updateHome();
  const card = document.createElement("div");
  card.className = "error-card";
  card.setAttribute("role", "alert");
  const heading = document.createElement("h3");
  heading.textContent = event.heading || "";
  card.appendChild(heading);
  if (event.reason) {
    const reason = document.createElement("div");
    reason.className = "error-reason";
    reason.textContent = event.reason;
    card.appendChild(reason);
  }
  const body = document.createElement("div");
  body.textContent = event.body || "";
  card.appendChild(body);
  if (event.link_url) {
    const link = document.createElement("a");
    link.href = event.link_url;
    link.textContent = event.link_label || event.link_url;
    link.addEventListener("click", (e) => {
      e.preventDefault();
      send({ type: "open_user_tab", url: event.link_url });
    });
    card.appendChild(link);
  }
  const buttons = document.createElement("div");
  buttons.className = "error-card-buttons";
  const primary = document.createElement("button");
  primary.type = "button";
  primary.textContent = event.primary_label || tr("Try again");
  primary.addEventListener("click", () => {
    const wasCrash = event.kind === "crash";
    removeErrorCard();
    if (wasCrash) {
      send({ type: "restart_agent" });
    } else {
      setRunning(true);
      showThinking();
      send({ type: "retry_last" });
    }
  });
  buttons.appendChild(primary);
  const dismiss = document.createElement("button");
  dismiss.type = "button";
  dismiss.className = "plain";
  dismiss.textContent = tr("Dismiss error");
  dismiss.addEventListener("click", () => {
    removeErrorCard();
    send({ type: "dismiss_error" });
  });
  buttons.appendChild(dismiss);
  card.appendChild(buttons);
  messagesEl.appendChild(card);
  errorCardPresent = true;
  applyGateWaiting();
  afterAppend();
}

function showStarting(text) {
  clearThinking();
  starting = true;
  inputEl.placeholder = tr("Starting {agent}…", { agent: agentName() });
  applyHeaderDisabled();
  if (!startingEl) {
    startingEl = appendStatus(text, false);
  } else {
    startingEl.textContent = text;
    announcePolite(text);
  }
  afterAppend();
}

// ---- tool lines and grouping ----

function setLineState(entry, state, phrase) {
  entry.state = state;
  entry.phraseEl.textContent = phrase;
  const old = entry.iconEl;
  const fresh = toolIcon(state);
  old.replaceWith(fresh);
  entry.iconEl = fresh;
  entry.line.classList.toggle("failed", state === "failed");
  entry.line.dataset.state = state;
  const word = entry.line.querySelector(".failed-word");
  if (word) word.remove();
  if (state === "failed") {
    const span = document.createElement("span");
    span.className = "failed-word";
    span.textContent = tr(" — failed");
    entry.line.appendChild(span);
  }
}

function renderToolLine(event) {
  hideEmpty();
  clearThinking();
  clearStarting();
  let entry = toolCalls.get(event.call_id);
  if (entry) {
    setLineState(entry, event.state, event.phrase);
  } else {
    const line = document.createElement("div");
    line.className = "tool-line";
    line.dataset.callId = String(event.call_id);
    const icon = toolIcon(event.state);
    const phraseEl = document.createElement("span");
    phraseEl.className = "tool-phrase";
    phraseEl.textContent = event.phrase;
    line.appendChild(icon);
    line.appendChild(phraseEl);
    entry = {
      line,
      iconEl: icon,
      phraseEl,
      state: event.state,
      donePhrase: event.done_phrase || event.phrase,
    };
    toolCalls.set(event.call_id, entry);
    if (event.state === "failed") setLineState(entry, "failed", event.phrase);
    insertBySeq(line, event.seq);
  }
  regroupTools();
  afterAppend();
}

function failRunningTools() {
  for (const entry of toolCalls.values()) {
    if (entry.state === "running") {
      setLineState(entry, "failed", entry.donePhrase);
    }
  }
  regroupTools();
}

function groupLines(group) {
  const box = group.querySelector(".tool-group-lines");
  return box ? [...box.querySelectorAll(".tool-line")] : [];
}

function refreshGroup(group) {
  const lines = groupLines(group);
  const failed = lines.filter((l) => l.dataset.state === "failed").length;
  const anyRunning = lines.some((l) => l.dataset.state === "running");
  const head = group.querySelector(".tool-group-head");
  head.textContent = "";
  const icon = toolIcon(anyRunning ? "running" : failed ? "failed" : "done");
  const label = document.createElement("span");
  label.textContent = tr("Used {n} page actions", { n: lines.length });
  head.appendChild(icon);
  head.appendChild(label);
  if (failed > 0 && !anyRunning) {
    const span = document.createElement("span");
    span.className = "failed-word";
    span.textContent = tr(" · {n} failed", { n: failed });
    head.appendChild(span);
  }
  const chev = document.createElement("span");
  chev.className = "chevron";
  chev.textContent = group.dataset.expanded === "true" ? "▾" : "▸";
  head.appendChild(chev);
}

function makeGroup(firstLines) {
  const group = document.createElement("div");
  group.className = "tool-group";
  group.dataset.expanded = "false";
  group.dataset.seq = firstLines[0].dataset.seq || "";
  const head = document.createElement("button");
  head.type = "button";
  head.className = "tool-group-head";
  head.setAttribute("aria-expanded", "false");
  head.addEventListener("click", () => {
    const expanded = group.dataset.expanded !== "true";
    group.dataset.expanded = String(expanded);
    head.setAttribute("aria-expanded", String(expanded));
    group.querySelector(".tool-group-lines").hidden = !expanded;
    refreshGroup(group);
    afterAppend();
  });
  const box = document.createElement("div");
  box.className = "tool-group-lines";
  box.hidden = true;
  group.appendChild(head);
  group.appendChild(box);
  return group;
}

// Collapse every run of 3+ consecutive tool lines (loose or already
// grouped) into one group; runs never merge across other blocks.
function regroupTools() {
  let runUnits = [];
  const flush = () => {
    if (runUnits.length === 0) return;
    let lines = [];
    let group = null;
    for (const unit of runUnits) {
      if (unit.classList.contains("tool-group")) {
        if (!group) group = unit;
        lines.push(...groupLines(unit));
      } else {
        lines.push(unit);
      }
    }
    // Remove any extra group shells merged into the first.
    for (const unit of runUnits) {
      if (unit.classList.contains("tool-group") && unit !== group) unit.remove();
    }
    if (lines.length >= 3) {
      if (!group) {
        group = makeGroup(lines);
        runUnits[0].before(group);
      }
      const box = group.querySelector(".tool-group-lines");
      for (const line of lines) box.appendChild(line);
      refreshGroup(group);
    } else if (group) {
      // Fell below 3 (not expected in practice): unwrap.
      const box = group.querySelector(".tool-group-lines");
      for (const line of [...box.children]) group.before(line);
      group.remove();
    }
    runUnits = [];
  };
  for (const child of [...messagesEl.children]) {
    if (child.classList.contains("tool-line") || child.classList.contains("tool-group")) {
      runUnits.push(child);
    } else {
      flush();
    }
  }
  flush();
  // Refresh counts on existing groups after state updates.
  for (const g of messagesEl.querySelectorAll(".tool-group")) refreshGroup(g);
}

// ---- new tab: the chat fills the page area ----
let homeTab = null; // id of the new tab in front, or null beside a page
const shownIn = new Set(); // new tabs showing the conversation, not the start view
const chatListEl = $("chat-list");
const homeRecentEl = $("home-recent");
const agentControlsEl = $("agent-controls");
const headEl = $("panel-head");
const composerFooterEl = $("composer-footer");

function dayLabel(ts) {
  const d = new Date(ts);
  const now = new Date();
  const startOf = (x) => new Date(x.getFullYear(), x.getMonth(), x.getDate()).getTime();
  const days = Math.round((startOf(now) - startOf(d)) / 86400000);
  if (days === 0) return tr("Today");
  if (days === 1) return tr("Yesterday");
  return d.toLocaleDateString(document.documentElement.lang, { day: "numeric", month: "short" });
}

function onStart() {
  return homeTab != null && !shownIn.has(homeTab);
}

function updateHome() {
  // A running reply is always shown: it can ask a question.
  if (homeTab != null && running) shownIn.add(homeTab);
  document.body.classList.toggle("home", homeTab != null);
  document.body.classList.toggle("start", onStart());
  // Agent pills live inside the composer on the new tab and in the head beside a page.
  if (homeTab != null) {
    if (agentControlsEl.parentElement !== composerFooterEl) {
      composerFooterEl.insertBefore(agentControlsEl, composerFooterEl.firstChild);
    }
  } else if (agentControlsEl.parentElement !== headEl) {
    headEl.insertBefore(agentControlsEl, headEl.firstChild);
  }
  autogrowComposer();
  const reason = running ? tr("Stop the current reply first") : "";
  for (const btn of chatListEl.querySelectorAll("button")) {
    btn.setAttribute("aria-disabled", String(running));
    btn.title = reason || btn.dataset.hint || "";
  }
  if (!onStart() && stuckToBottom) scrollToBottom();
}

function newConversation() {
  if (running) return;
  send({ type: "new_conversation" });
  inputEl.focus();
}

function renderChats(event) {
  chatListEl.textContent = "";
  for (const chat of event.items) {
    const item = document.createElement("div");
    item.className = "chat-item";
    item.setAttribute("role", "listitem");
    const current = chat.id === event.current;
    if (current) item.setAttribute("aria-current", "true");
    const open = document.createElement("button");
    open.type = "button";
    open.className = "chat-open";
    const titleEl = document.createElement("span");
    titleEl.className = "chat-title";
    titleEl.textContent = chat.title;
    const dayEl = document.createElement("span");
    dayEl.className = "chat-day";
    dayEl.textContent = dayLabel(chat.updated_at);
    open.append(titleEl, dayEl);
    open.dataset.hint = `${chat.title}\n${chat.agent} · ${new Date(chat.updated_at).toLocaleString(document.documentElement.lang)}`;
    open.addEventListener("click", () => {
      if (running) return;
      if (current) {
        shownIn.add(homeTab);
        updateHome();
      } else send({ type: "open_chat", id: chat.id });
      inputEl.focus();
    });
    const del = document.createElement("button");
    del.type = "button";
    del.className = "chat-delete";
    del.textContent = "×";
    // Deleting cannot be undone: the first press only asks.
    const ask = (sure) => {
      del.classList.toggle("sure", sure);
      del.textContent = sure ? tr("Delete?") : "×";
      del.setAttribute("aria-label", tr(sure ? "Confirm: delete {title}" : "Delete {title}", { title: chat.title }));
    };
    ask(false);
    del.addEventListener("click", () => {
      if (running) return;
      if (!del.classList.contains("sure")) return ask(true);
      send({ type: "delete_chat", id: chat.id });
      inputEl.focus();
    });
    del.addEventListener("blur", () => ask(false));
    item.addEventListener("mouseleave", () => ask(false));
    item.append(open, del);
    chatListEl.appendChild(item);
  }
  homeRecentEl.hidden = event.items.length === 0;
  updateHome();
}

function resetConversation() {
  hideCard();
  hideSwitchBar();
  gateWaiting = false;
  applyGateWaiting();
  clearThinking();
  clearStarting();
  stopping = false;
  setRunning(false);
  agentBlocks.clear();
  toolCalls.clear();
  removeErrorCard();
  setStuck(true);
  messagesEl.textContent = "";
  if (emptyEl) {
    emptyEl.hidden = false;
    messagesEl.appendChild(emptyEl);
  }
  shownIn.clear();
  updateHome();
}

// Show a saved conversation again. Its numbering belongs to an old
// process: without it, everything new lands below.
function openChat(events) {
  resetConversation();
  for (const event of events) window.__lume_receive({ ...event, seq: null });
  failRunningTools();
  agentBlocks.clear();
  toolCalls.clear();
  if (homeTab != null) shownIn.add(homeTab);
  updateHome();
  setStuck(true);
}

// ---- run state / composer ----

function setRunning(next) {
  running = next;
  if (next) hideSwitchBar();
  if (!next) stopping = false;
  sendIcon.toggleAttribute("hidden", running);
  stopIcon.toggleAttribute("hidden", !running);
  sendBtn.classList.toggle("running", running);
  sendBtn.classList.toggle("stopping", stopping);
  sendBtn.title = tr(stopping ? "Stopping…" : running ? "Stop reply" : errorCardPresent ? "Try again (Enter)" : "Send (Enter)");
  sendBtn.setAttribute("aria-label", tr(stopping ? "Stopping…" : running ? "Stop reply" : "Send"));
  applyHeaderDisabled();
  updateHome();
}

let errorCardPresent = false;

function applyGateWaiting() {
  if (!running) {
    sendBtn.setAttribute(
      "aria-disabled",
      gateWaiting || !inputEl.value.trim() ? "true" : "false"
    );
    sendBtn.title = tr(gateWaiting
      ? "Answer the question above first"
      : errorCardPresent
        ? "Try again (Enter)"
        : "Send (Enter)");
    sendBtn.setAttribute("aria-label", tr(gateWaiting ? "Answer the question above first" : "Send"));
  }
}

// Defence in depth over the host snapshot: strip control/bidi
// characters, collapse whitespace, cut at 40 chars + ellipsis.
function cleanCardText(s, limit) {
  const cleaned = String(s == null ? "" : s)
    .replace(/[\u0000-\u001F\u007F-\u009F\u200E\u200F\u202A-\u202E\u2066-\u2069\uFEFF]/g, " ")
    .replace(/\s+/g, " ")
    .trim();
  const chars = [...cleaned];
  return chars.length > limit ? chars.slice(0, limit).join("") + "…" : cleaned;
}

let announcedCardId = null;

// Non-tab card wordings. Keys are the action kind from the host contract;
// each value holds English i18n keys so tr() translates them in place.
const CARD_KINDS = {
  wake: {
    heading: "Let {agent} open a sleeping tab?",
    body: "{agent} wants to open a sleeping tab: “{title}”{host}.",
    allow: "Open the tab",
    deny: "Don't open",
  },
  submit: {
    heading: "Let {agent} submit this form?",
    body: "{agent} wants to submit a form in “{title}”{host}.",
    allow: "Allow once",
    deny: "Don't allow",
  },
  pay: {
    heading: "Let {agent} pay?",
    body: "{agent} wants to pay in “{title}”{host}.",
    allow: "Allow once",
    deny: "Don't allow",
  },
  delete: {
    heading: "Let {agent} delete?",
    body: "{agent} wants to delete something in “{title}”{host}.",
    allow: "Allow once",
    deny: "Don't allow",
  },
  send: {
    heading: "Let {agent} send this?",
    body: "{agent} wants to send something in “{title}”{host}.",
    allow: "Allow once",
    deny: "Don't allow",
  },
};

function showCard(event) {
  pendingId = event.pending_id;
  // The activity view would cover the question until it expired.
  closeAudit(false);
  const kind = Object.prototype.hasOwnProperty.call(CARD_KINDS, event.kind) ? event.kind : "tab";
  const agent = cleanCardText(event.agent, 40);
  const title = cleanCardText(event.tab_title, 40);
  const hostName = cleanCardText(event.host, 40);
  const host = hostName && ` (${hostName})`;
  let heading;
  let body;
  let allowLabel;
  let denyLabel;
  if (kind === "tab") {
    heading = tr("Let {agent} change this tab?", { agent });
    body = tr(
      "{agent} wants to {verb} in “{title}”{host}. Allow changes to this tab for this conversation?",
      { agent, verb: event.verb, title, host }
    );
    allowLabel = tr("Allow in this conversation");
    denyLabel = tr("Don't allow");
  } else {
    const words = CARD_KINDS[kind];
    heading = tr(words.heading, { agent });
    body = tr(words.body, { agent, title, host });
    // The element's label comes from the page, so keep it quoted on its
    // own line: it must never read like Lume's own sentence.
    const target = cleanCardText(event.target, 60);
    if (target) body += `\n“${target}”`;
    allowLabel = tr(words.allow);
    denyLabel = tr(words.deny);
  }
  const rememberBtn = $("permission-remember");
  const showRemember = !!(event.can_remember && kind !== "tab" && kind !== "wake");
  rememberBtn.hidden = !showRemember;
  rememberBtn.textContent = tr("Allow until this task ends");
  $("permission-allow").textContent = allowLabel;
  $("permission-deny").textContent = denyLabel;
  $("permission-heading").textContent = heading;
  $("permission-body").textContent = body;
  cardEl.hidden = false;
  // Assertive announcement once per appearance; re-shows of the
  // same pending question (reopen/cheat-close/window-key) do not
  // re-announce. Focus never moves here.
  if (announcedCardId !== event.pending_id) {
    announcedCardId = event.pending_id;
    const live = $("card-live");
    if (live) live.textContent = `${heading} ${body}`;
  }
  afterAppend();
}

// Focus after an answer: only an answer given from inside the card
// (keyboard activation while focus is in it) moves focus to the
// composer; a mouse answer leaves focus where it was.
let focusComposerAfterAnswer = false;
function hideCard() {
  // A hidden button cannot keep the keyboard (expiry, closed tab).
  const move = focusComposerAfterAnswer || cardEl.contains(document.activeElement);
  focusComposerAfterAnswer = false;
  cardEl.hidden = true;
  pendingId = null;
  announcedCardId = null;
  if (move) inputEl.focus();
}

function answerCard(allow, ev, remember) {
  if (pendingId == null) return;
  const keyboard = !ev || ev.detail === 0;
  focusComposerAfterAnswer = keyboard && cardEl.contains(document.activeElement);
  send({ type: "answer_permission", pending_id: pendingId, allow, remember: !!remember });
}

$("permission-allow").addEventListener("click", (e) => answerCard(true, e, false));
$("permission-remember").addEventListener("click", (e) => answerCard(true, e, true));
$("permission-deny").addEventListener("click", (e) => answerCard(false, e, false));
cardEl.addEventListener("keydown", (e) => {
  if (e.key === "Escape" && pendingId != null && !imeActiveNow(e)) {
    e.preventDefault();
    focusComposerAfterAnswer = true;
    send({ type: "answer_permission", pending_id: pendingId, allow: false, remember: false });
  }
});

function imeActiveNow(e) {
  return composing || e.isComposing || e.keyCode === 229;
}

// Esc priority (UI-SPEC): IME composition first (Esc belongs to the
// input method), then the agent-switch bar (present bar: Esc cancels
// the switch back to the picker and never closes), then the card
// only when focus is inside it (handled above), else close the
// panel. Esc never stops a running reply.
document.addEventListener("keydown", (e) => {
  if (e.key !== "Escape" || imeActiveNow(e)) return;
  if (typeof dragState !== "undefined" && dragState) return;
  if (window.__lume_switch_bar_present && window.__lume_switch_bar_present()) {
    cancelSwitch();
    return;
  }
  if (cardEl.contains(document.activeElement)) return;
  if (auditOpen) {
    e.preventDefault();
    closeAudit(true);
    return;
  }
  if (homeTab == null) send({ type: "close_panel" });
});
document.addEventListener("compositionstart", () => { composing = true; });
document.addEventListener("compositionend", () => { composing = false; });

function autogrowComposer() {
  inputEl.style.height = "auto";
  inputEl.style.height = Math.min(inputEl.scrollHeight, 120) + "px";
}
// The first measure can run before the panel has its width.
window.addEventListener("resize", autogrowComposer);

// ---- "@" tab mentions (the host lists the tabs and resolves the ids) ----
const mentionEl = $("mention-list");
const picked = new Map(); // label -> tab id, for the current draft
let mentionTabs = null; // the host's list while an "@" is being typed
let mentionStart = -1; // where that "@" is; -1 when there is none
let mentionDismissed = -1; // an "@" the user closed with Esc
let mentionIndex = 0;

// ---- option lists under a text field ("@" tabs, models) ----

function optionRow(id, title, detail) {
  const option = document.createElement("div");
  option.className = "mention-option";
  option.id = id;
  option.setAttribute("role", "option");
  for (const [cls, text] of [["mention-title", title], ["mention-host", detail]]) {
    if (!text) continue;
    const line = document.createElement("div");
    line.className = cls;
    line.textContent = text;
    option.appendChild(line);
  }
  return option;
}

// Mark option `index` (wrapping around) and return where it landed.
function highlight(list, field, index) {
  const options = [...list.children];
  if (!options.length) return 0;
  const at = (index + options.length) % options.length;
  options.forEach((o, i) => o.setAttribute("aria-selected", String(i === at)));
  options[at].scrollIntoView({ block: "nearest" });
  field.setAttribute("aria-activedescendant", options[at].id);
  return at;
}

const foldText = (s) => s.normalize("NFD").replace(/\p{M}/gu, "").toLowerCase();

// The "@…" being typed at the cursor, or null.
function mentionToken() {
  const caret = inputEl.selectionStart;
  if (caret !== inputEl.selectionEnd) return null;
  const m = /(?:^|\s)@([^@\n]{0,40})$/.exec(inputEl.value.slice(0, caret));
  if (!m) return null;
  for (const label of picked.keys()) if (m[1].startsWith(label)) return null;
  return { start: caret - m[1].length - 1, end: caret, query: foldText(m[1].trim()) };
}

function hideMentions() {
  mentionEl.hidden = true;
  mentionEl.textContent = "";
  inputEl.removeAttribute("aria-activedescendant");
}

function updateMentions() {
  const token = composing ? null : mentionToken();
  if (!token) {
    mentionStart = mentionDismissed = -1;
    mentionTabs = null;
    hideMentions();
    return;
  }
  if (token.start === mentionDismissed) return;
  if (token.start !== mentionStart) {
    mentionStart = token.start;
    mentionTabs = null;
    send({ type: "list_mention_tabs" });
  }
  mentionIndex = 0;
  renderMentions(token);
}

function renderMentions(token) {
  hideMentions();
  const found = (mentionTabs || []).filter((t) => foldText(`${t.label} ${t.host}`).includes(token.query));
  for (const tab of found) {
    const option = optionRow(`mention-${tab.id}`, tab.label, tab.host);
    // Keep the cursor in the composer while clicking.
    option.addEventListener("mousedown", (e) => e.preventDefault());
    option.addEventListener("click", () => pickMention(tab));
    option.mentionTab = tab;
    mentionEl.appendChild(option);
  }
  mentionEl.hidden = !found.length;
  if (found.length) selectMention(0);
}

function selectMention(step) {
  mentionIndex = highlight(mentionEl, inputEl, mentionIndex + step);
}

function pickMention(tab) {
  const token = mentionToken();
  if (!token) return;
  picked.set(tab.label, tab.id);
  inputEl.focus();
  inputEl.setRangeText(`@${tab.label} `, token.start, token.end, "end");
  autogrowComposer();
  applyGateWaiting();
  updateMentions();
}

// Keys the open list takes; true when it used the key.
function mentionKey(e) {
  if (mentionEl.hidden) return false;
  if (e.key === "ArrowDown") selectMention(1);
  else if (e.key === "ArrowUp") selectMention(-1);
  else if ((e.key === "Enter" && !e.shiftKey) || e.key === "Tab") {
    pickMention(mentionEl.children[mentionIndex].mentionTab);
  } else if (e.key === "Escape") {
    mentionDismissed = mentionStart;
    hideMentions();
  } else return false;
  e.preventDefault();
  e.stopPropagation(); // Esc closes the list, not the panel
  return true;
}

// Picked tabs still named in the text. Longest first: "@Inbox (2)"
// must not count as "@Inbox" too.
function takeMentions(text) {
  const out = [];
  for (const [label, id] of [...picked].sort((a, b) => b[0].length - a[0].length)) {
    if (!text.includes(`@${label}`)) continue;
    text = text.replaceAll(`@${label}`, " ");
    out.push({ id, label });
  }
  picked.clear();
  return out;
}

function sendMessage() {
  const text = inputEl.value;
  if (!text.trim()) return;
  if (gateWaiting) return;
  // From the start view a message begins a new conversation; the one
  // before it stays in the list.
  const fresh = onStart();
  if (fresh) {
    resetConversation();
    shownIn.add(homeTab);
  }
  removeErrorCard();
  appendUserBubble(text, chipLabel);
  inputEl.value = "";
  const mentions = takeMentions(text);
  updateMentions();
  autogrowComposer();
  setStuck(true);
  setRunning(true);
  showThinking();
  send({ type: "send_message", text, mentions, fresh });
}

function stopReply() {
  if (!running || stopping) return;
  stopping = true;
  clearThinking();
  setRunning(true);
  send({ type: "stop" });
}

window.__lume_receive = (event) => {
  switch (event.type) {
    case "assistant_markdown":
      renderAssistant(event);
      break;
    case "tool_line":
      renderToolLine(event);
      break;
    case "turn_finished":
      clearThinking();
      clearStarting();
      failRunningTools();
      setRunning(false);
      break;
    case "turn_stopped":
      clearThinking();
      clearStarting();
      failRunningTools();
      setRunning(false);
      appendStatus(tr("You stopped this reply."), false);
      break;
    case "new_conversation_started":
      appendStatus(tr("New conversation started."), false);
      break;
    case "starting_phase":
      if (event.text) {
        showStarting(event.text);
      } else {
        clearStarting();
        if (running && !stopping) showThinking();
      }
      break;
    case "error_card":
      renderErrorCard(event);
      break;
    case "agent_replied": {
      const live = $("live-polite");
      if (live) live.textContent = event.text || "";
      break;
    }
    case "panel_opened":
      inputEl.focus();
      break;
    case "permission_asked":
      showCard(event);
      break;
    case "permission_resolved":
      hideCard();
      break;
    case "read_only_state":
      if (!controlKnown) {
        controlKnown = true;
        readonlyBtn.hidden = false;
        activityBtn.hidden = false;
      }
      readOnly = !!event.on;
      applyReadOnly();
      break;
    case "agent_status":
      onAgentStatus(event);
      break;
    case "audit_log":
      auditEntries = Array.isArray(event.entries) ? event.entries : [];
      renderAudit();
      break;
    case "gate_waiting":
      gateWaiting = !!event.waiting;
      if (!gateWaiting) hideCard();
      applyGateWaiting();
      break;
    case "home_state":
      homeTab = event.tab;
      updateHome();
      break;
    case "chats":
      renderChats(event);
      break;
    case "chat_opened":
      openChat(event.events);
      break;
    case "user_message":
      appendUserBubble(event.text, event.chip);
      break;
    case "chip_state":
      chipLabel = event.label || tr("No page attached");
      if (chipEl) chipEl.textContent = chipLabel;
      break;
    case "mention_tabs": {
      mentionTabs = event.tabs || [];
      const token = mentionToken();
      if (token && token.start === mentionStart && token.start !== mentionDismissed) renderMentions(token);
      break;
    }
    case "allow_tab_confirmed": {
      for (const btn of messagesEl.querySelectorAll("[data-allow-line]")) {
        if (btn.dataset.allowLine !== String(event.line_id)) continue;
        // A removed button cannot keep the keyboard.
        const move = btn === document.activeElement;
        btn.remove();
        if (move) inputEl.focus();
      }
      break;
    }
    case "system_line": {
      const line = appendStatus(event.text || "", false);
      line.classList.add("system-line");
      // Replace the status role wiring: system lines are thread lines.
      if (event.allow_line_id != null) {
        const btn = document.createElement("button");
        btn.type = "button";
        btn.className = "allow-this-tab-btn";
        btn.dataset.allowLine = String(event.allow_line_id);
        btn.textContent = tr("Allow this tab");
        btn.addEventListener("click", () => {
          send({ type: "allow_tab_by_line", line_id: event.allow_line_id });
        });
        line.appendChild(btn);
      }
      break;
    }
    case "agent_list":
      renderAgentList(event);
      break;
    case "models":
      models = event;
      renderModelButton();
      if (!modelMenu.hidden) renderModelList();
      break;
    case "switch_warning":
      showSwitchWarning(event);
      break;
    case "summary_requested":
      appendUserBubble(tr("Summarize this page"), event.chip_label || chipLabel);
      setStuck(true);
      setRunning(true);
      showThinking();
      messagesEl.focus();
      break;
    case "conversation_reset":
      resetConversation();
      break;
  }
};

sendBtn.addEventListener("click", () => {
  if (stopping) {
    // Already stopping: a second press must not cancel the next turn.
  } else if (running) stopReply();
  else sendMessage();
  inputEl.focus();
});
if (newConvBtn) {
  newConvBtn.addEventListener("click", () => {
    if (newConvBtn.getAttribute("aria-disabled") === "true") return;
    newConversation();
  });
}
const closePanelBtn = $("close-panel-btn");
if (closePanelBtn) {
  closePanelBtn.addEventListener("click", () => {
    send({ type: "close_panel" });
  });
}
if (pickerEl) {
  // The host decides silent switch vs warning bar and owns the
  // active id; it answers with AgentList (revert or confirm).
  pickerEl.addEventListener("change", () => {
    send({ type: "pick_agent", id: pickerEl.value, fresh: onStart() });
  });
}
const switchStartBtn = $("switch-start");
if (switchStartBtn) {
  switchStartBtn.addEventListener("click", () => {
    hideSwitchBar();
    send({ type: "confirm_switch" });
  });
}
const switchKeepBtn = $("switch-keep");
if (switchKeepBtn) {
  switchKeepBtn.addEventListener("click", () => {
    cancelSwitch();
  });
}
inputEl.addEventListener("compositionstart", () => { composing = true; });
inputEl.addEventListener("compositionend", () => { composing = false; });
inputEl.addEventListener("keydown", (e) => {
  const imeActive = composing || e.isComposing || e.keyCode === 229;
  if (!imeActive && mentionKey(e)) return;
  if (e.key === "Enter" && !e.shiftKey) {
    // IME confirmation Enter must never send.
    if (imeActive) return;
    e.preventDefault();
    if (!running) sendMessage();
  }
  // Esc here is handled by the document-level priority handler
  // (IME → switch bar → card → close), draft kept either way.
});
inputEl.addEventListener("input", () => {
  autogrowComposer();
  applyGateWaiting();
  updateMentions();
});
inputEl.addEventListener("blur", hideMentions);

// ---- read-only, agent status, activity log (05-02) ----

function applyReadOnly() {
  readonlyBtn.setAttribute("aria-pressed", String(readOnly));
}

function onAgentStatus(event) {
  const next = event.state === "working" || event.state === "paused" ? event.state : "hidden";
  const changed = next !== agentState;
  // A button about to hide cannot keep the keyboard.
  const hadFocus = changed && statusEl.contains(document.activeElement);
  agentState = next;
  if (next === "hidden") {
    statusEl.hidden = true;
    if (hadFocus) inputEl.focus();
    return;
  }
  statusEl.hidden = false;
  const working = next === "working";
  const tabEl = $("agent-status-tab");
  const stepEl = $("agent-status-step");
  if (working) {
    const tab = cleanCardText(event.tab, 60);
    const step = cleanCardText(event.step, 80);
    // The step already names the page.
    tabEl.textContent = step ? "" : tab ? tr("Working in {tab}", { tab }) : tr("Agent is working");
    stepEl.textContent = step;
    stepEl.hidden = !step;
  } else {
    tabEl.textContent = tr("Paused. You are in control.");
    stepEl.textContent = "";
    stepEl.hidden = true;
  }
  $("status-pause").hidden = !working;
  $("status-takeover").hidden = !working;
  $("status-continue").hidden = working;
  if (hadFocus) $(working ? "status-pause" : "status-continue").focus();
  // State changes are announced politely; step text changes are not.
  if (changed) {
    announcePolite(tr(working ? "Agent is working" : "Paused. You are in control."));
  }
}

// What the agent asked for, not what happened: the line below it says that.
function auditActionText(action, target) {
  const what = cleanCardText(target, 60);
  const map = {
    click: ["Click on {target}", "Click on an element"],
    type: ["Type in {target}", "Type text"],
    navigate: ["Open a page"],
    back: ["Go back"],
    forward: ["Go forward"],
    create_tab: ["Open a new tab"],
    close_tab: ["Close a tab"],
    select_tab: ["Choose a tab"],
    list_tabs: ["See the open tabs"],
    snapshot: ["Read the page"],
    extract: ["Read the page"],
    scroll: ["Scroll the page"],
    wait: ["Wait for the page"],
  };
  const hit = Object.prototype.hasOwnProperty.call(map, action) ? map[action] : null;
  if (!hit) return tr("Other action");
  if (hit.length > 1 && what) return tr(hit[0], { target: `“${what}”` });
  return tr(hit[hit.length - 1]);
}

function auditDecisionText(decision) {
  if (!decision || decision === "none") return "";
  const map = {
    allowed_once: "You allowed it once",
    allowed_task: "You allowed it until this task ends",
    allowed_tab: "You allowed this tab",
    denied: "You said no",
    expired: "You did not answer in time",
    cancelled: "Cancelled",
    refused: "Refused",
  };
  return tr(Object.prototype.hasOwnProperty.call(map, decision) ? map[decision] : "No decision recorded");
}

function auditOutcomeText(outcome, decision) {
  if (!outcome) return "";
  if (["denied", "expired", "cancelled", "refused"].includes(decision)) return tr("Not done");
  const map = { ok: "It worked", failed: "It failed", unfinished: "It did not finish" };
  return tr(Object.prototype.hasOwnProperty.call(map, outcome) ? map[outcome] : "Ending not recorded");
}

function auditPlaceText(tab, host) {
  const t = cleanCardText(tab, 40);
  const h = cleanCardText(host, 40);
  if (t && h) return tr("in “{tab}” ({host})", { tab: t, host: h });
  if (t) return tr("in “{tab}”", { tab: t });
  if (h) return tr("on {host}", { host: h });
  return tr("in a tab");
}

function renderAudit() {
  const list = $("audit-list");
  list.textContent = "";
  let lastDay = null;
  for (const entry of auditEntries) {
    const ms = Number(entry.time_ms);
    const hasTime = Number.isFinite(ms) && ms > 0;
    if (hasTime) {
      const day = dayLabel(ms);
      if (day && day !== lastDay) {
        lastDay = day;
        const label = document.createElement("div");
        label.className = "audit-day-label";
        label.textContent = day;
        list.appendChild(label);
      }
    }
    const row = document.createElement("div");
    row.className = "audit-entry";
    const top = document.createElement("div");
    top.className = "audit-entry-top";
    const agent = document.createElement("span");
    agent.className = "audit-agent";
    agent.textContent = cleanCardText(entry.agent, 40) || tr("Agent");
    const time = document.createElement("span");
    time.textContent = hasTime
      ? new Date(ms).toLocaleTimeString(document.documentElement.lang, {
          hour: "2-digit",
          minute: "2-digit",
        })
      : "";
    top.appendChild(agent);
    top.appendChild(time);
    const action = document.createElement("div");
    action.className = "audit-action";
    action.textContent = auditActionText(entry.action, entry.target);
    const place = document.createElement("div");
    place.className = "audit-place";
    place.textContent = auditPlaceText(entry.tab, entry.host);
    row.appendChild(top);
    row.appendChild(action);
    row.appendChild(place);
    const resultLines = [auditDecisionText(entry.decision), auditOutcomeText(entry.outcome, entry.decision)].filter(Boolean);
    if (resultLines.length) {
      const result = document.createElement("div");
      result.className = "audit-result";
      result.textContent = resultLines.join(" · ");
      row.appendChild(result);
    }
    list.appendChild(row);
  }
  $("audit-empty").hidden = auditEntries.length > 0;
}

function openAudit() {
  if (auditOpen) return;
  auditOpen = true;
  auditView.hidden = false;
  renderAudit();
  send({ type: "open_audit" });
  $("audit-close").focus();
}

function closeAudit(returnFocus) {
  if (!auditOpen) return;
  auditOpen = false;
  auditView.hidden = true;
  send({ type: "close_audit" });
  if (returnFocus) activityBtn.focus();
}

applyReadOnly();
readonlyBtn.addEventListener("click", () => {
  send({ type: "set_read_only", on: !readOnly });
});
activityBtn.addEventListener("click", openAudit);
$("audit-close").addEventListener("click", () => closeAudit(true));
$("status-pause").addEventListener("click", () => send({ type: "pause_agent" }));
$("status-takeover").addEventListener("click", () => send({ type: "take_over_agent" }));
$("status-continue").addEventListener("click", () => send({ type: "resume_agent" }));
$("status-stop").addEventListener("click", () => send({ type: "stop" }));

// ---- drag-resize (host owns stored width + clamp; panel only reports) ----
// Pointer capture keeps move/up coming to the handle; blur/pointercancel
// also end the drag so it can never stick (mouse-up outside the window).
const resizeHandle = $("resize-handle");
let dragState = null;
function dragWidth(e) {
  // Screen coordinates: the panel's own left edge moves with the drag.
  return Math.round(dragState.startWidth + (dragState.startX - e.screenX));
}
function endDrag(restore) {
  if (!dragState) return;
  const startWidth = dragState.startWidth;
  dragState = null;
  if (restore) send({ type: "resize_panel", width: startWidth });
}
if (resizeHandle) {
  resizeHandle.addEventListener("pointerdown", (e) => {
    if (e.button !== undefined && e.button !== 0) return;
    dragState = { startX: e.screenX, startWidth: window.innerWidth };
    try { resizeHandle.setPointerCapture(e.pointerId); } catch (err) { /* synthetic events may lack capture */ }
    e.preventDefault();
  });
  resizeHandle.addEventListener("pointermove", (e) => {
    if (!dragState) return;
    send({ type: "resize_panel", width: dragWidth(e) });
  });
  resizeHandle.addEventListener("pointerup", () => endDrag(false));
  resizeHandle.addEventListener("pointercancel", () => endDrag(false));
  resizeHandle.addEventListener("lostpointercapture", () => endDrag(false));
}
window.addEventListener("pointerup", () => endDrag(false));
window.addEventListener("blur", () => endDrag(false));
window.addEventListener("keydown", (e) => {
  if (dragState && e.key === "Escape") endDrag(true);
});

setRunning(false);
// No focus here: on a new tab the address bar has the keyboard.
// "panel_opened" asks for it.
send({ type: "ready" });
