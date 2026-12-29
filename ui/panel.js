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
  sendIcon.toggleAttribute("hidden", running);
  stopIcon.toggleAttribute("hidden", !running);
  sendBtn.classList.toggle("running", running);
  sendBtn.title = running ? "Stop reply" : "Send (Enter)";
  sendBtn.setAttribute("aria-label", running ? "Stop reply" : "Send");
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
  appendBubble("user", text);
  inputEl.value = "";
  setRunning(true);
  showThinking();
  send({ type: "send_message", text });
}

function stopReply() {
  if (!running) return;
  clearThinking();
  setRunning(false);
  appendStatus("You stopped this reply.", false);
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
    case "conversation_reset":
      clearThinking();
      streamingBubble = null;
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
  if (running) stopReply();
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
    if (!running) sendMessage();
  } else if (e.key === "Escape" && !imeActive) {
    send({ type: "close_panel" });
  }
});
inputEl.addEventListener("input", () => {
  const empty = !inputEl.value.trim();
  sendBtn.setAttribute("aria-disabled", empty && !running ? "true" : "false");
});

setRunning(false);
inputEl.focus();
send({ type: "ready" });
