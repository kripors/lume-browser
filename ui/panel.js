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
let chipLabel = "No page attached";
const cardEl = $("permission-card");
const chipEl = $("context-chip");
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

messagesEl.addEventListener("scroll", () => {
  setStuck(distanceFromBottom() <= 48);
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
    path.setAttribute("stroke-width", "1.6");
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
  btn.textContent = "Copy";
  btn.addEventListener("click", () => {
    const text = getText();
    const done = () => {
      btn.textContent = "Copied";
      setTimeout(() => {
        btn.textContent = "Copy";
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
    const copy = makeCopyButton("Copy code", () => pre.textContent);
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
    const copyBtn = makeCopyButton("Copy message", () => plainText(block.nodes));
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
  if (frozenChip && frozenChip !== "No page attached") {
    const chip = document.createElement("span");
    chip.className = "frozen-chip";
    chip.textContent = frozenChip;
    turn.appendChild(chip);
  }
  turn.appendChild(makeCopyButton("Copy message", () => bubble.textContent));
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
  inputEl.placeholder = `Message ${agentName()}…`;
}

// Empty state + composer placeholder name the picked agent (E3).
function updateAgentChrome(name) {
  const heading = $("empty-heading");
  const body = $("empty-body");
  if (heading) heading.textContent = `Chat with ${name}`;
  if (body) {
    body.textContent = `Ask ${name} to look at or change the page you're viewing. Type @ to mention another open tab. It only starts when you send your first message.`;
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
      `Start a new conversation with ${event.to_name || "the picked agent"}? The current conversation will end.`;
  }
  const keep = $("switch-keep");
  if (keep) keep.textContent = `Keep ${event.from_name || ""}`;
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
  const reason = busy ? "Stop the current reply before switching agent" : "";
  if (pickerWrapEl) pickerWrapEl.title = reason;
  if (pickerReasonEl) pickerReasonEl.textContent = reason;
  if (newConvBtn) {
    newConvBtn.setAttribute("aria-disabled", busy ? "true" : "false");
    newConvBtn.title = busy
      ? "New conversation — wait for the current reply to finish"
      : "New conversation";
  }
}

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
  thinkingEl = appendStatus("Thinking…", false);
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
  primary.textContent = event.primary_label || "Try again";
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
  dismiss.textContent = "Dismiss error";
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
  inputEl.placeholder = `Starting ${agentName()}…`;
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
    span.textContent = " — failed";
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
  label.textContent = `Used ${lines.length} page actions`;
  head.appendChild(icon);
  head.appendChild(label);
  if (failed > 0 && !anyRunning) {
    const span = document.createElement("span");
    span.className = "failed-word";
    span.textContent = ` · ${failed} failed`;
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
const homeNewBtn = $("home-new");

function onStart() {
  return homeTab != null && !shownIn.has(homeTab);
}

function updateHome() {
  // A running reply is always shown: it can ask a question.
  if (homeTab != null && running) shownIn.add(homeTab);
  document.body.classList.toggle("home", homeTab != null);
  document.body.classList.toggle("start", onStart());
  autogrowComposer();
  const reason = running ? "Stop the current reply first" : "";
  for (const btn of [homeNewBtn, ...chatListEl.querySelectorAll("button")]) {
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
    open.textContent = chat.title;
    open.dataset.hint = `${chat.title}\n${chat.agent} · ${new Date(chat.updated_at).toLocaleString()}`;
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
      del.textContent = sure ? "Delete?" : "×";
      del.setAttribute("aria-label", `${sure ? "Confirm: delete" : "Delete"} ${chat.title}`);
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

homeNewBtn.addEventListener("click", newConversation);

// ---- run state / composer ----

function setRunning(next) {
  running = next;
  if (next) hideSwitchBar();
  if (!next) stopping = false;
  sendIcon.toggleAttribute("hidden", running);
  stopIcon.toggleAttribute("hidden", !running);
  sendBtn.classList.toggle("running", running);
  sendBtn.classList.toggle("stopping", stopping);
  sendBtn.title = stopping ? "Stopping…" : running ? "Stop reply" : errorCardPresent ? "Try again (Enter)" : "Send (Enter)";
  sendBtn.setAttribute(
    "aria-label",
    stopping ? "Stopping…" : running ? "Stop reply" : "Send"
  );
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
    sendBtn.title = gateWaiting
      ? "Answer the question above first"
      : errorCardPresent
        ? "Try again (Enter)"
        : "Send (Enter)";
    sendBtn.setAttribute("aria-label", gateWaiting ? "Answer the question above first" : "Send");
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

function showCard(event) {
  pendingId = event.pending_id;
  const heading = `Let ${event.agent} change this tab?`;
  const host = cleanCardText(event.host, 40);
  const body =
    `${event.agent} wants to ${event.verb} in “${cleanCardText(event.tab_title, 40)}”${host ? ` (${host})` : ""}. ` +
    `Allow changes to this tab for this conversation?`;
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

function answerCard(allow, ev) {
  if (pendingId == null) return;
  const keyboard = !ev || ev.detail === 0;
  focusComposerAfterAnswer = keyboard && cardEl.contains(document.activeElement);
  send({ type: "answer_permission", pending_id: pendingId, allow });
}

$("permission-allow").addEventListener("click", (e) => answerCard(true, e));
$("permission-deny").addEventListener("click", (e) => answerCard(false, e));
cardEl.addEventListener("keydown", (e) => {
  if (e.key === "Escape" && pendingId != null && !imeActiveNow(e)) {
    e.preventDefault();
    focusComposerAfterAnswer = true;
    send({ type: "answer_permission", pending_id: pendingId, allow: false });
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
  if (homeTab == null) send({ type: "close_panel" });
});
document.addEventListener("compositionstart", () => { composing = true; });
document.addEventListener("compositionend", () => { composing = false; });

function autogrowComposer() {
  inputEl.style.height = "auto";
  inputEl.style.height = Math.min(inputEl.scrollHeight, 120) + "px";
}

// ---- "@" tab mentions (the host lists the tabs and resolves the ids) ----
const mentionEl = $("mention-list");
const picked = new Map(); // label -> tab id, for the current draft
let mentionTabs = null; // the host's list while an "@" is being typed
let mentionStart = -1; // where that "@" is; -1 when there is none
let mentionDismissed = -1; // an "@" the user closed with Esc
let mentionIndex = 0;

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
    const option = document.createElement("div");
    option.className = "mention-option";
    option.id = `mention-${tab.id}`;
    option.setAttribute("role", "option");
    for (const [cls, text] of [["mention-title", tab.label], ["mention-host", tab.host]]) {
      const line = document.createElement("div");
      line.className = cls;
      line.textContent = text;
      option.appendChild(line);
    }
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
  const options = [...mentionEl.children];
  mentionIndex = (mentionIndex + step + options.length) % options.length;
  options.forEach((o, i) => o.setAttribute("aria-selected", String(i === mentionIndex)));
  options[mentionIndex].scrollIntoView({ block: "nearest" });
  inputEl.setAttribute("aria-activedescendant", options[mentionIndex].id);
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
  sendBtn.title = "Stopping…";
  sendBtn.setAttribute("aria-label", "Stopping…");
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
      appendStatus("You stopped this reply.", false);
      break;
    case "new_conversation_started":
      appendStatus("New conversation started.", false);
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
      chipLabel = event.label || "No page attached";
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
        btn.textContent = "Allow this tab";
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
    case "switch_warning":
      showSwitchWarning(event);
      break;
    case "summary_requested":
      appendUserBubble("Summarize this page", event.chip_label || chipLabel);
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
