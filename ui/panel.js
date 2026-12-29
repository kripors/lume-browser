"use strict";
// Panel behaviour. Agent/page text is only ever assigned via
// textContent, never innerHTML. The panel never navigates and never
// loads remote content (strict CSP in panel.html).
const $ = (id) => document.getElementById(id);
const messagesEl = $("messages");
const emptyEl = $("empty-state");
const inputEl = $("composer-input");
const sendBtn = $("send-btn");
const sendIcon = $("send-icon");
const stopIcon = $("stop-icon");

let running = false;
let stopping = false;
let gateWaiting = false;
let pendingId = null;
let chipLabel = "No page attached";
const cardEl = $("permission-card");
const chipEl = $("context-chip");

function appendFrozenChip(label) {
  const el = document.createElement("span");
  el.className = "frozen-chip";
  el.textContent = label;
  messagesEl.appendChild(el);
  scrollToBottom();
  return el;
}

function applyGateWaiting() {
  if (!running) {
    sendBtn.setAttribute(
      "aria-disabled",
      gateWaiting || !inputEl.value.trim() ? "true" : "false"
    );
    sendBtn.title = gateWaiting ? "Answer the question above first" : "Send (Enter)";
    sendBtn.setAttribute("aria-label", gateWaiting ? "Answer the question above first" : "Send");
  }
}

function showCard(event) {
  pendingId = event.pending_id;
  $("permission-heading").textContent = `Let ${event.agent} change this tab?`;
  $("permission-body").textContent =
    `${event.agent} wants to ${event.verb} in “${event.tab_title}” (${event.host}). ` +
    `Allow changes to this tab for this conversation?`;
  cardEl.hidden = false;
  scrollToBottom();
}

function hideCard() {
  const hadFocus = cardEl.contains(document.activeElement);
  cardEl.hidden = true;
  pendingId = null;
  if (hadFocus) inputEl.focus();
}

$("permission-allow").addEventListener("click", () => {
  if (pendingId == null) return;
  send({ type: "answer_permission", pending_id: pendingId, allow: true });
});
$("permission-deny").addEventListener("click", () => {
  if (pendingId == null) return;
  send({ type: "answer_permission", pending_id: pendingId, allow: false });
});
cardEl.addEventListener("keydown", (e) => {
  if (e.key === "Escape" && pendingId != null) {
    e.preventDefault();
    send({ type: "answer_permission", pending_id: pendingId, allow: false });
  }
});
let streamingBubble = null;
let thinkingEl = null;
let composing = false;

function send(cmd) {
  window.ipc.postMessage(JSON.stringify(cmd));
}

function scrollToBottom() {
  messagesEl.scrollTop = messagesEl.scrollHeight;
}

function hideEmpty() {
  if (emptyEl) emptyEl.hidden = true;
}

function setRunning(next) {
  running = next;
  if (!next) stopping = false;
  sendIcon.toggleAttribute("hidden", running);
  stopIcon.toggleAttribute("hidden", !running);
  sendBtn.classList.toggle("running", running);
  sendBtn.classList.toggle("stopping", stopping);
  sendBtn.title = stopping ? "Stopping…" : running ? "Stop reply" : "Send (Enter)";
  sendBtn.setAttribute(
    "aria-label",
    stopping ? "Stopping…" : running ? "Stop reply" : "Send"
  );
}

function clearThinking() {
  if (thinkingEl) {
    thinkingEl.remove();
    thinkingEl = null;
  }
}

function appendBubble(cls, text) {
  hideEmpty();
  const el = document.createElement("div");
  el.className = "bubble " + cls;
  el.textContent = text;
  messagesEl.appendChild(el);
  scrollToBottom();
  return el;
}

function appendStatus(text, isError) {
  hideEmpty();
  const el = document.createElement("div");
  el.className = "status-line" + (isError ? " error" : "");
  el.textContent = text;
  messagesEl.appendChild(el);
  scrollToBottom();
  return el;
}

function showThinking() {
  clearThinking();
  thinkingEl = appendStatus("Thinking…", false);
}

function sendMessage() {
  const text = inputEl.value;
  if (!text.trim()) return;
  if (gateWaiting) return;
  appendBubble("user", text);
  appendFrozenChip(chipLabel);
  inputEl.value = "";
  // A message sent during Stopping queues host-side as the next turn;
  // the old partial bubble stays, new chunks start a fresh bubble.
  streamingBubble = null;
  stopping = false;
  setRunning(true);
  showThinking();
  send({ type: "send_message", text });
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
    case "assistant_chunk": {
      clearThinking();
      if (!streamingBubble) {
        streamingBubble = appendBubble("agent", "");
      }
      streamingBubble.textContent += event.text || "";
      scrollToBottom();
      break;
    }
    case "turn_finished":
      clearThinking();
      streamingBubble = null;
      setRunning(false);
      break;
    case "turn_stopped":
      // Partial text kept as-is; the host suppresses a stale stop
      // when a newer prompt was already sent during Stopping.
      clearThinking();
      streamingBubble = null;
      setRunning(false);
      appendStatus("You stopped this reply.", false);
      break;
    case "new_conversation_started":
      appendStatus("New conversation started.", false);
      break;
    case "agent_error":
      clearThinking();
      streamingBubble = null;
      setRunning(false);
      appendStatus("The agent couldn't complete that reply.", true);
      break;
    case "agent_exited":
      clearThinking();
      streamingBubble = null;
      setRunning(false);
      appendStatus("The agent stopped unexpectedly. Send again to restart it.", true);
      break;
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
    case "chip_state":
      chipLabel = event.label || "No page attached";
      if (chipEl) chipEl.textContent = chipLabel;
      break;
    case "system_line": {
      const line = appendStatus(event.text || "", false);
      if (event.allow_line_id != null) {
        const btn = document.createElement("button");
        btn.type = "button";
        btn.className = "allow-this-tab-btn";
        btn.textContent = "Allow this tab";
        btn.addEventListener("click", () => {
          send({ type: "allow_tab_by_line", line_id: event.allow_line_id });
        });
        line.appendChild(btn);
      }
      break;
    }
    case "summary_requested":
      appendBubble("user", "Summarize this page");
      appendFrozenChip(event.chip_label || chipLabel);
      streamingBubble = null;
      setRunning(true);
      showThinking();
      messagesEl.focus();
      break;
    case "conversation_reset":
      hideCard();
      gateWaiting = false;
      applyGateWaiting();
      clearThinking();
      streamingBubble = null;
      stopping = false;
      setRunning(false);
      messagesEl.textContent = "";
      if (emptyEl) {
        emptyEl.hidden = false;
        messagesEl.appendChild(emptyEl);
      }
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
$("new-conversation-btn").addEventListener("click", () => {
  send({ type: "new_conversation" });
});
inputEl.addEventListener("compositionstart", () => { composing = true; });
inputEl.addEventListener("compositionend", () => { composing = false; });
inputEl.addEventListener("keydown", (e) => {
  const imeActive = composing || e.isComposing || e.keyCode === 229;
  if (e.key === "Enter" && !e.shiftKey) {
    // IME confirmation Enter must never send.
    if (imeActive) return;
    e.preventDefault();
    if (!running || stopping) sendMessage();
  } else if (e.key === "Escape" && !imeActive) {
    send({ type: "close_panel" });
  }
});
inputEl.addEventListener("input", () => {
  applyGateWaiting();
});

setRunning(false);
inputEl.focus();
send({ type: "ready" });
