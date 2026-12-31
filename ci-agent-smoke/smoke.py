#!/usr/bin/env python3
"""Live Windows WebView2 agent smoke test for Lume (06.3-03C).

Runs on Windows (e.g. GitHub Actions windows-latest runner).
Uses only Python 3 stdlib (+ PowerShell UIAutomationClient for webview buttons).

NOTE: LUME_ACP_FAKE only works in DEBUG builds of lume.exe.

Usage:
  python smoke.py --lume C:\\path\\to\\debug\\lume.exe [--out C:\\path\\to\\screenshots]
"""

import argparse
import http.server
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse

import win32_helper as win32

SCRIPT_DIR = os.path.dirname(os.path.abspath(__file__))
FAKE_AGENT = os.path.join(SCRIPT_DIR, "fake_remote_agent.py")

# English + Portuguese labels from src/i18n.rs and ui/panel.html / ui/panel.js.
ALLOW_LABELS = (
    "Allow once",
    "Permitir uma vez",
    "Allow in this conversation",
    "Permitir nesta conversa",
    "Allow",
    "Permitir",
)
DENY_LABELS = ("Don't allow", "Não permitir")
STOP_LABELS = ("Stop", "Parar")
READ_ONLY_LABELS = ("Read only", "Somente leitura")
OK_LABELS = ("OK",)
CANCEL_LABELS = ("Cancel", "Cancelar")

DL_PAYLOAD = b"lume-windows-agent-smoke-payload\n"

REPORTS = []
LUME_STDERR = ""
REPORTS_LOCK = threading.Lock()

TEST_PAGES = {
    "/a.html": """<!doctype html>
<html><head><title>Smoke A</title></head>
<body>
  <h1>Smoke Page A</h1>
  <button id="btn">Click Me</button>
  <input id="field" type="text" aria-label="Single input" placeholder="type here">
  <textarea id="area" aria-label="Multi area"></textarea>
  <textarea id="area2" aria-label="Multi area 2"></textarea>
  <a id="navlink" href="/b.html">Go B</a>
  <div style="height:1400px"></div>
  <button id="scrolled-btn">Scrolled Click</button>
  <script>
    const hasDriver = Boolean(window.__lume_page_driver);
    const leakedNames = Object.getOwnPropertyNames(window).filter((n) => /lume_page_driver|__lume_ref/i.test(n));
    fetch('/report?page=a&hasDriver=' + hasDriver + '&leaked=' + encodeURIComponent(leakedNames.join(',')));
    function sendEvt(label, e, el) {
      const r = el && el.getBoundingClientRect ? el.getBoundingClientRect() : null;
      const rect = r ? [r.x, r.y, r.width, r.height].map((n) => Math.round(n * 10) / 10).join(',') : '';
      const q = new URLSearchParams({
        event: label,
        type: e.type,
        isTrusted: String(Boolean(e.isTrusted)),
        target: (e.target && e.target.id) || (e.target && e.target.tagName) || '',
        cx: typeof e.clientX === 'number' ? String(Math.round(e.clientX * 10) / 10) : '',
        cy: typeof e.clientY === 'number' ? String(Math.round(e.clientY * 10) / 10) : '',
        rect,
        dpr: String(window.devicePixelRatio || 1),
        iw: String(window.innerWidth || 0),
        ih: String(window.innerHeight || 0),
        sy: String(Math.round(window.scrollY || 0)),
      });
      if (e.target && 'value' in e.target) q.set('value', e.target.value);
      fetch('/report?' + q.toString());
    }
    for (const t of ['pointerdown', 'mousedown', 'pointerup', 'mouseup', 'click']) {
      document.addEventListener(t, (e) => {
        if (e.target && (e.target.id === 'btn' || e.target.id === 'scrolled-btn')) {
          sendEvt(t === 'click' ? 'click' : 'dom_mouse', e, e.target);
        } else {
          sendEvt('dom_mouse_other', e, e.target);
        }
      }, true);
    }
    for (const t of ['keydown', 'beforeinput', 'input']) {
      document.getElementById('field').addEventListener(t, (e) => {
        sendEvt(t === 'input' ? 'field' : 'dom_key', e, e.target);
      }, true);
      document.getElementById('area').addEventListener(t, (e) => {
        sendEvt(t === 'input' ? 'area' : 'dom_key', e, e.target);
      }, true);
      document.getElementById('area2').addEventListener(t, (e) => {
        sendEvt(t === 'input' ? 'area2' : 'dom_key', e, e.target);
      }, true);
    }
  </script>
</body></html>
""",
    "/b.html": """<!doctype html>
<html><head><title>Smoke B</title></head>
<body>
  <h1>Smoke Page B</h1>
  <p id="marker">arrived-at-b</p>
  <button id="b-btn">B Button</button>
  <script>
    fetch('/report?page=b&loaded=true');
  </script>
</body></html>
""",
    "/dialogs.html": """<!doctype html>
<html><head><title>Smoke Dialogs</title></head>
<body>
  <h1>Dialog Test</h1>
  <button id="trigger">Open Dialogs</button>
  <button id="user-confirm">User Confirm</button>
  <button id="user-alert">User Alert</button>
  <button id="user-prompt">User Prompt</button>
  <script>
    document.getElementById('trigger').addEventListener('click', () => {
      alert('Agent alert should dismiss');
      const ok = confirm('Agent confirm should return false');
      fetch('/report?event=agent_dialog&confirm=' + ok);
    });
    document.getElementById('user-confirm').addEventListener('click', () => {
      const ok = confirm('User confirm should show dialog');
      fetch('/report?event=user_confirm&confirm=' + ok);
    });
    document.getElementById('user-alert').addEventListener('click', () => {
      alert('User alert should show dialog');
      fetch('/report?event=user_alert&done=true');
    });
    document.getElementById('user-prompt').addEventListener('click', () => {
      const val = prompt('Enter smoke text', 'default-val');
      fetch('/report?event=user_prompt&value=' + encodeURIComponent(val === null ? '__NULL__' : val));
    });
  </script>
</body></html>
""",
    "/dl.html": """<!doctype html>
<html><head><title>Smoke Download</title></head>
<body>
  <h1>Download Test</h1>
  <a id="dl" href="/file/smoke-test.txt" download="smoke-test.txt">Download File</a>
</body></html>
""",
}


# ---- Pure helpers (tested on macOS without opening any window) ----


def parse_tool_text(reply):
    """Extract the first text block from an MCP tool reply."""
    content = (reply.get("result") or {}).get("content") or []
    for item in content:
        if item.get("type") == "text":
            return item.get("text", "")
    return ""


def parse_tool_reply(reply):
    """Unwrap Lume's MCP reply shape: {"result":{"value":...}} or {"error":{...}}.

    Returns `(value_dict_or_any, error_dict_or_None)`.
    Never swallows errors so failures stay visible in PASS/FAIL output.
    """
    if not isinstance(reply, dict):
        return None, {"code": "bad_reply", "message": repr(reply)}
    if "error" in reply and reply["error"]:
        return None, reply["error"]
    text = parse_tool_text(reply)
    if not text:
        return None, {"code": "empty_reply", "message": "no text content"}
    try:
        parsed = json.loads(text)
    except Exception as exc:
        return None, {"code": "bad_json", "message": f"{exc}: {text[:200]}"}
    if not isinstance(parsed, dict):
        return parsed, None
    if parsed.get("error"):
        return None, parsed["error"]
    res = parsed.get("result")
    if isinstance(res, dict) and "value" in res:
        return res["value"], None
    return parsed, None


def extract_tab_id(create_tab_reply):
    """Return `(tab_id, error)` from a `create_tab` MCP reply."""
    val, err = parse_tool_reply(create_tab_reply)
    if err:
        return None, err
    if isinstance(val, dict) and "tab" in val:
        return val["tab"], None
    return None, {"code": "missing_tab", "message": f"unexpected create_tab value: {val!r}"}


def find_ref(snapshot_value, role=None, name_contains=None):
    """Find a ref_id inside an unwrapped `snapshot` value (`value.nodes[]`)."""
    nodes = (snapshot_value or {}).get("nodes") if isinstance(snapshot_value, dict) else None
    for node in nodes or []:
        if role and node.get("role") != role:
            continue
        if name_contains and name_contains.lower() not in (node.get("name") or "").lower():
            continue
        return node.get("ref_id")
    return None


def match_report(reports, **expected):
    """Return the last report matching every expected key=value pair."""
    for item in reversed(reports):
        if all(item.get(k) == v for k, v in expected.items()):
            return item
    return None


def find_download_audit(records, decisions=None, error_codes=None):
    """Return matching download audit records filtered by decision/error_code."""
    out = []
    for rec in records:
        if rec.get("action") != "download":
            continue
        if decisions and rec.get("decision") not in decisions:
            continue
        if error_codes and rec.get("error_code") not in error_codes:
            continue
        out.append(rec)
    return out


# ---- HTTP test server & remote MCP driver ----


class SmokeHandler(http.server.BaseHTTPRequestHandler):
    def log_message(self, format, *args):
        pass

    def do_GET(self):
        parsed = urllib.parse.urlparse(self.path)
        if parsed.path == "/report":
            params = {k: v[0] for k, v in urllib.parse.parse_qs(parsed.query).items()}
            with REPORTS_LOCK:
                REPORTS.append(params)
            self.send_response(204)
            self.end_headers()
            return
        if parsed.path.startswith("/file/"):
            name = os.path.basename(parsed.path)
            self.send_response(200)
            self.send_header("Content-Type", "application/octet-stream")
            self.send_header("Content-Disposition", f'attachment; filename="{name}"')
            self.send_header("Content-Length", str(len(DL_PAYLOAD)))
            self.end_headers()
            self.wfile.write(DL_PAYLOAD)
            return
        html = TEST_PAGES.get(parsed.path)
        if html is None:
            self.send_response(404)
            self.end_headers()
            return
        data = html.encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "text/html; charset=utf-8")
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)


def start_server():
    httpd = http.server.ThreadingHTTPServer(("127.0.0.1", 0), SmokeHandler)
    port = httpd.server_address[1]
    t = threading.Thread(target=httpd.serve_forever, daemon=True)
    t.start()
    return httpd, port


class RemoteDriver:
    def __init__(self, base_path):
        self.base = base_path
        self.cmd_path = base_path + ".cmd"
        self.res_path = base_path + ".res"
        self.turn_path = base_path + ".turn"
        self.next_id = 10
        self.res_pos = 0
        self.results = {}
        self.timings = []

    def turn_count(self):
        if not os.path.exists(self.turn_path):
            return 0
        with open(self.turn_path, "r", encoding="utf-8") as f:
            return len(f.read().splitlines())

    def wait_for_turn(self, count, timeout=20.0):
        deadline = time.time() + timeout
        while time.time() < deadline:
            if self.turn_count() >= count:
                return True
            time.sleep(0.1)
        return False

    def send_raw(self, obj):
        with open(self.cmd_path, "a", encoding="utf-8") as f:
            f.write(json.dumps(obj, ensure_ascii=False) + "\n")
            f.flush()

    def end_turn(self):
        self.send_raw({"end": True})

    def call_tool(self, name, arguments, timeout=30.0):
        t0 = time.monotonic()
        req_id = self.send_tool_async(name, arguments)
        reply = self.wait_reply(req_id, timeout=timeout)
        elapsed_ms = (time.monotonic() - t0) * 1000.0
        _, err = parse_tool_reply(reply)
        self.timings.append((name, elapsed_ms, err))
        if elapsed_ms >= 2000.0:
            print(f"WARN slow_call name={name} id={req_id} elapsed={elapsed_ms:.0f}ms err={err}", flush=True)
        return reply

    def send_tool_async(self, name, arguments):
        req_id = self.next_id
        self.next_id += 1
        self.send_raw(
            {
                "jsonrpc": "2.0",
                "id": req_id,
                "method": "tools/call",
                "params": {"name": name, "arguments": arguments},
            }
        )
        return req_id

    def wait_reply(self, req_id, timeout=30.0):
        deadline = time.time() + timeout
        while time.time() < deadline:
            if req_id in self.results:
                return self.results.pop(req_id)
            if os.path.exists(self.res_path):
                with open(self.res_path, "r", encoding="utf-8") as f:
                    data = f.read()
                chunk = data[self.res_pos :]
                if chunk.endswith("\n"):
                    self.res_pos = len(data)
                    for line in chunk.splitlines():
                        line = line.strip()
                        if not line:
                            continue
                        try:
                            msg = json.loads(line)
                        except Exception:
                            continue
                        if "id" in msg:
                            self.results[msg["id"]] = msg
            if req_id in self.results:
                return self.results.pop(req_id)
            time.sleep(0.1)
        raise TimeoutError(f"timed out waiting for MCP reply id={req_id}")


def clear_reports():
    with REPORTS_LOCK:
        REPORTS.clear()


def wait_report(timeout=10.0, **expected):
    deadline = time.time() + timeout
    while time.time() < deadline:
        with REPORTS_LOCK:
            hit = match_report(REPORTS, **expected)
            if hit is not None:
                return hit
        time.sleep(0.1)
    return None


def read_audit_by_file(lume_data_dir):
    out = {}
    for name in ("audit.jsonl", "audit-reads.jsonl"):
        rows = []
        p = os.path.join(lume_data_dir, name)
        if os.path.exists(p):
            with open(p, "r", encoding="utf-8") as f:
                for line in f:
                    line = line.strip()
                    if line:
                        try:
                            rows.append(json.loads(line))
                        except Exception:
                            pass
        out[name] = rows
    return out


def read_audit_counts(lume_data_dir):
    by_file = read_audit_by_file(lume_data_dir)
    return {name: len(rows) for name, rows in by_file.items()}


def clear_dir(path):
    if not os.path.isdir(path):
        return
    for name in os.listdir(path):
        full = os.path.join(path, name)
        try:
            if os.path.isdir(full):
                shutil.rmtree(full)
            else:
                os.remove(full)
        except Exception:
            pass


def make_agent_shim(tmp_dir):
    if os.name == "nt":
        shim = os.path.join(tmp_dir, "fake_agent.cmd")
        with open(shim, "w", encoding="utf-8") as f:
            f.write(f'@echo off\r\n"{sys.executable}" "{FAKE_AGENT}"\r\n')
        return shim
    return FAKE_AGENT


def print_lume_log_tail(lume_data_dir, local_data_dir="", fake_roaming_dir="", lines=60):
    seen = set()
    for label, d in (
        ("roaming", lume_data_dir),
        ("fake_roaming", fake_roaming_dir),
        ("local", local_data_dir),
    ):
        if d and d not in seen and os.path.isdir(d):
            seen.add(d)
            print(f"--- dir {label} ({d}): {sorted(os.listdir(d))} ---", flush=True)
            for name in ("audit.jsonl", "audit-reads.jsonl"):
                ap = os.path.join(d, name)
                if os.path.exists(ap):
                    print(f"--- tail {ap} ({os.path.getsize(ap)} bytes) ---", flush=True)
                    with open(ap, "r", encoding="utf-8", errors="replace") as f:
                        for line in f.read().splitlines()[-20:]:
                            print(line[:400], flush=True)
    for path in (LUME_STDERR, os.environ.get("LUME_DIAG_LOG", ""), os.environ.get("FAKE_REMOTE_LOG", "")):
        if path and os.path.exists(path):
            print(f"--- tail {path} ({os.path.getsize(path)} bytes) ---", flush=True)
            with open(path, "r", encoding="utf-8", errors="replace") as f:
                all_lines = f.read().splitlines()
            if path == os.environ.get("LUME_DIAG_LOG", ""):
                slow = [ln for ln in all_lines if "SLOW_" in ln or "KEPT " in ln]
                if slow:
                    print(f"--- diag SLOW/KEPT ({len(slow)} lines) ---", flush=True)
                    for ln in slow[:80]:
                        print(ln[:400], flush=True)
            for line in all_lines[-lines:]:
                print(line[:400], flush=True)
    candidates = [
        os.path.join(lume_data_dir, "lume.log"),
        os.path.join(lume_data_dir, "logs", "lume.log"),
    ]
    for path in candidates:
        if os.path.exists(path):
            print(f"--- tail {path} ---", flush=True)
            with open(path, "r", encoding="utf-8", errors="replace") as f:
                tail = f.read().splitlines()[-lines:]
            for line in tail:
                print(line, flush=True)
            return
    print(f"--- no lume log found under {lume_data_dir} ---", flush=True)


def configure_settings(fake_appdata, downloads_dir):
    """Set download_dir via Lume's settings.json.

    On Windows `dirs` uses SHGetKnownFolderPath(FOLDERID_RoamingAppData), which
    ignores APPDATA. Write to the real %APPDATA%\\lume\\settings.json when it
    differs, backing up any existing file to restore on exit.
    """
    real_appdata = win32.get_real_appdata() or fake_appdata
    used_appdata = real_appdata
    lume_data_dir = os.path.join(used_appdata, "lume")
    os.makedirs(lume_data_dir, exist_ok=True)
    settings_path = os.path.join(lume_data_dir, "settings.json")
    backup = None
    if os.path.exists(settings_path):
        with open(settings_path, "rb") as f:
            backup = f.read()
    try:
        current = json.loads(backup.decode("utf-8")) if backup else {}
    except Exception:
        current = {}
    current["download_dir"] = downloads_dir
    with open(settings_path, "w", encoding="utf-8") as f:
        json.dump(current, f, indent=2)
    print(f"INFO settings.json: {settings_path} -> download_dir={downloads_dir}", flush=True)
    print(f"INFO lume_data_dir (audit/logs): {lume_data_dir}", flush=True)
    if os.path.normcase(fake_appdata) != os.path.normcase(real_appdata):
        print(
            f"INFO dirs crate uses real APPDATA ({real_appdata}) rather than overridden ({fake_appdata})",
            flush=True,
        )
    return lume_data_dir, settings_path, backup


def run_smoke(lume_exe, out_dir):
    os.makedirs(out_dir, exist_ok=True)
    tmp = tempfile.mkdtemp(prefix="lume-win-smoke-")
    fake_appdata = os.path.join(tmp, "AppData", "Roaming")
    localappdata = os.path.join(tmp, "AppData", "Local")
    downloads = os.path.join(tmp, "Downloads")
    for d in (fake_appdata, localappdata, downloads):
        os.makedirs(d, exist_ok=True)

    lume_data_dir, settings_path, settings_backup = configure_settings(fake_appdata, downloads)
    audit_data_dir = os.path.join(fake_appdata, "lume")
    print(f"INFO audit_data_dir: {audit_data_dir}", flush=True)
    remote_base = os.path.join(tmp, "remote")
    shim = make_agent_shim(tmp)
    httpd, port = start_server()
    base_url = f"http://127.0.0.1:{port}"
    results = []

    def check(label, ok, detail=""):
        status = "PASS" if ok else "FAIL"
        print(f"{status} {label}" + (f": {detail}" if detail else ""), flush=True)
        results.append((label, ok, detail))

    def shot(name, hwnd=None):
        try:
            win32.capture_screen_png(os.path.join(out_dir, f"{name}.png"), hwnd=hwnd)
        except Exception as exc:
            print(f"WARN screenshot {name}: {exc}", flush=True)

    def start_fresh_turn(hwnd, driver, label):
        prev = driver.turn_count()
        win32.focus_window(hwnd)
        # Click the chat composer directly via UIA if the panel is already open;
        # only press Ctrl+Shift+A when the composer is not found (avoids toggling
        # an open panel closed).
        composer = win32.uia_click_button(
            hwnd,
            ("Message the agent", "Mensagem para o agente", "Enviar mensagem ao agente"),
            timeout=2.5,
            control_types=("Edit", "Document"),
        )
        if not composer:
            win32.press_combo(win32.VK_CONTROL, 0x31)
            time.sleep(0.5)
            win32.press_combo(win32.VK_CONTROL, win32.VK_SHIFT, win32.VK_A)
            time.sleep(0.6)
            composer = win32.uia_click_button(
                hwnd,
                ("Message the agent", "Mensagem para o agente", "Enviar mensagem ao agente"),
                timeout=2.5,
                control_types=("Edit", "Document"),
            )
        time.sleep(0.15)
        win32.send_unicode_text(f"turn {label}")
        win32.press_combo(win32.VK_RETURN)
        ok = driver.wait_for_turn(prev + 1, timeout=6.0)
        if not ok:
            # Fallback: click the Send button in case Enter wasn't dispatched to composer.
            sent = win32.uia_click_button(hwnd, ("Send", "Enviar"), timeout=2.0)
            ok = driver.wait_for_turn(prev + 1, timeout=6.0)
            if not ok:
                # One retry: re-focus composer, type again, and click Send.
                win32.focus_window(hwnd)
                composer2 = win32.uia_click_button(
                    hwnd,
                    ("Message the agent", "Mensagem para o agente", "Enviar mensagem ao agente"),
                    timeout=2.5,
                    control_types=("Edit", "Document"),
                )
                time.sleep(0.2)
                win32.send_unicode_text(f"turn {label} retry")
                win32.press_combo(win32.VK_RETURN)
                ok = driver.wait_for_turn(prev + 1, timeout=4.0)
                if not ok:
                    sent = win32.uia_click_button(hwnd, ("Send", "Enviar"), timeout=2.0) or sent
                    ok = driver.wait_for_turn(prev + 1, timeout=8.0)
                composer = composer or composer2
            if not ok:
                check(
                    f"{label}_turn_start",
                    False,
                    f"turn count stayed {driver.turn_count()} composer={composer} sent={sent}",
                )
                shot(f"fail_{label}_turn", hwnd)
        return ok

    def end_turn_quiet(driver):
        try:
            driver.end_turn()
            time.sleep(0.4)
        except Exception:
            pass

    def open_agent_dl_tab(driver):
        val, err = parse_tool_reply(driver.call_tool("create_tab", {"url": f"{base_url}/dl.html"}))
        if err or not isinstance(val, dict) or "tab" not in val:
            return None, None, err or {"code": "missing_tab", "message": repr(val)}
        tid = val["tab"]
        driver.call_tool("wait", {"tab": tid, "condition": {"kind": "loaded"}})
        snap, serr = parse_tool_reply(driver.call_tool("snapshot", {"tab": tid}))
        if serr:
            return tid, None, serr
        ref = find_ref(snap, role="link", name_contains="Download File")
        return tid, ref, None

    def new_audit_slice(before_counts):
        by_file = read_audit_by_file(audit_data_dir)
        out = []
        for name in ("audit.jsonl", "audit-reads.jsonl"):
            start = before_counts.get(name, 0) if isinstance(before_counts, dict) else 0
            out.extend(by_file[name][start:])
        return out

    def wait_audit(before_counts, timeout=3.0, decisions=None, error_codes=None):
        deadline = time.time() + timeout
        last = []
        while time.time() < deadline:
            last = new_audit_slice(before_counts)
            hits = find_download_audit(last, decisions=decisions, error_codes=error_codes)
            if hits:
                return hits, last
            time.sleep(0.15)
        return [], last

    def snapshot_events(limit=12):
        with REPORTS_LOCK:
            return list(REPORTS[-limit:])

    def ensure_read_only(hwnd, want_on):
        want_state = "On" if want_on else "Off"
        info = win32.uia_find_rect(hwnd, READ_ONLY_LABELS, timeout=5.0)
        if not info:
            return False, "not_found"
        _, _, _, cur = info
        if cur == want_state:
            return True, cur
        win32.uia_click_button(hwnd, READ_ONLY_LABELS, timeout=5.0)
        time.sleep(0.4)
        after = win32.uia_find_rect(hwnd, READ_ONLY_LABELS, timeout=5.0)
        state = after[3] if after else "missing"
        if state != want_state:
            win32.uia_find_and_invoke(hwnd, READ_ONLY_LABELS, timeout=3.0)
            time.sleep(0.4)
            after2 = win32.uia_find_rect(hwnd, READ_ONLY_LABELS, timeout=3.0)
            state = after2[3] if after2 else "missing"
        return state == want_state, f"{cur}->{state}"

    def dismiss_any_open_card(hwnd):
        if win32.uia_exists(hwnd, DENY_LABELS, timeout=0.6):
            time.sleep(0.6)
            win32.uia_click_button(hwnd, DENY_LABELS, timeout=2.0)
            time.sleep(0.3)

    PAUSE_LABELS = ("Pause", "Pausar")
    ADDRESS_LABELS = ("Address and search bar", "Address", "Search or enter address", "Barra de endereço")

    env = os.environ.copy()
    env["APPDATA"] = fake_appdata
    env["LOCALAPPDATA"] = localappdata
    env["USERPROFILE"] = tmp
    env["LUME_ACP_FAKE"] = shim
    env["FAKE_ACP_MODE"] = "remote"
    env["FAKE_REMOTE"] = remote_base
    # Verify wake_loop() eliminates lost wake-ups (06.3-03E).
    env["RUST_LOG"] = "lume=info"
    diag_log_path = os.path.join(out_dir, "diag.log")
    env["LUME_DIAG_LOG"] = diag_log_path
    os.environ["LUME_DIAG_LOG"] = diag_log_path

    global LUME_STDERR
    LUME_STDERR = os.path.join(out_dir, "lume-stderr.log")
    lume_err = open(LUME_STDERR, "wb")
    os.environ["FAKE_REMOTE_LOG"] = remote_base + ".log"
    proc = subprocess.Popen([lume_exe], env=env, stdout=lume_err, stderr=lume_err)
    driver = RemoteDriver(remote_base)
    try:
        hwnd = win32.find_main_window(proc.pid, timeout=25.0)
        time.sleep(25)  # the first WebView2 start on a fresh machine is slow
        win32.focus_window(hwnd)
        shot("01_launched", hwnd)

        # --- Case (a): snapshot + isolation ---
        try:
            if start_fresh_turn(hwnd, driver, "a"):
                clear_reports()
                for _ in range(10):
                    _, werr = parse_tool_reply(driver.call_tool("list_tabs", {}, timeout=10.0))
                    if werr is None:
                        break
                    time.sleep(1.0)
                time.sleep(2.0)
                tab_id, err = extract_tab_id(
                    driver.call_tool("create_tab", {"url": f"{base_url}/a.html"})
                )
                if err:
                    check("a_snapshot_and_isolation", False, f"create_tab err={err}")
                else:
                    driver.call_tool("wait", {"tab": tab_id, "condition": {"kind": "loaded"}})
                    snap, serr = parse_tool_reply(driver.call_tool("snapshot", {"tab": tab_id}))
                    btn_ref = find_ref(snap, role="button", name_contains="Click Me")
                    scrolled_ref = find_ref(snap, role="button", name_contains="Scrolled Click")
                    field_ref = find_ref(snap, name_contains="Single input")
                    area_ref = find_ref(snap, name_contains="Multi area")
                    area2_ref = find_ref(snap, name_contains="Multi area 2")
                    rep_a = wait_report(timeout=5.0, page="a")
                    check(
                        "a_snapshot_and_isolation",
                        serr is None
                        and bool(btn_ref and field_ref and area_ref and area2_ref and rep_a)
                        and rep_a.get("hasDriver") == "false"
                        and rep_a.get("leaked", "") == "",
                        f"err={serr} refs=({btn_ref},{field_ref},{area_ref},{area2_ref},{scrolled_ref}) report={rep_a}",
                    )
                    shot("02_case_a_snapshot", hwnd)

                    # Activate tab (Ctrl+2) and verify focus/paint before trusted input.
                    win32.focus_window(hwnd)
                    win32.press_combo(win32.VK_CONTROL, win32.VK_2)
                    time.sleep(0.5)

                    # --- Case (b1): trusted click & multiline type at 100% zoom ---
                    try:
                        clear_reports()
                        _, cerr = parse_tool_reply(
                            driver.call_tool(
                                "click", {"tab": tab_id, "ref": btn_ref, "trusted": True}, timeout=15.0
                            )
                        )
                        rep_click = wait_report(timeout=5.0, event="click", target="btn")
                        evts_b1 = snapshot_events()
                        check(
                            "b1_trusted_click_zoom100",
                            cerr is None and bool(rep_click and rep_click.get("isTrusted") == "true"),
                            f"err={cerr} report={rep_click} evts={evts_b1}",
                        )
                    except Exception as exc:
                        check("b1_trusted_click_zoom100", False, f"exc={exc!r} evts={snapshot_events(12)}")

                    try:
                        clear_reports()
                        _, terr1 = parse_tool_reply(
                            driver.call_tool(
                                "type",
                                {"tab": tab_id, "ref": field_ref, "text": "hello world", "trusted": True},
                                timeout=20.0,
                            )
                        )
                        rep_field = wait_report(timeout=5.0, event="field", value="hello world")
                        evts_field = snapshot_events(12)
                        check(
                            "b1_type_field",
                            terr1 is None and bool(rep_field),
                            f"err={terr1} field={rep_field} evts={evts_field}",
                        )
                    except Exception as exc:
                        check("b1_type_field", False, f"exc={exc!r} evts={snapshot_events(12)}")

                    try:
                        clear_reports()
                        req_ml = driver.send_tool_async(
                            "type",
                            {"tab": tab_id, "ref": area_ref, "text": "line1\nline2", "trusted": True},
                        )
                        card_ml = win32.uia_exists(hwnd, ALLOW_LABELS, timeout=6.0)
                        rep_before = wait_report(timeout=0.5, event="area")
                        shot("03_case_b1_multiline_card", hwnd)
                        # Wait >500ms answer guard, then real mouse click Allow once.
                        time.sleep(1.1)
                        clicked_ml = win32.uia_click_button(hwnd, ALLOW_LABELS, timeout=6.0)
                        _, terr2 = parse_tool_reply(driver.wait_reply(req_ml, timeout=10.0))
                        rep_area = wait_report(timeout=5.0, event="area", value="line1\nline2")
                        evts_area = snapshot_events(12)
                        check(
                            "b1_type_multiline",
                            card_ml
                            and rep_before is None
                            and bool(clicked_ml)
                            and terr2 is None
                            and bool(rep_area),
                            f"card={card_ml} before={rep_before} clicked={clicked_ml} err={terr2} area={rep_area} evts={evts_area}",
                        )
                    except Exception as exc:
                        check("b1_type_multiline", False, f"exc={exc!r} evts={snapshot_events(20)}")

                    try:
                        clear_reports()
                        req_deny = driver.send_tool_async(
                            "type",
                            {"tab": tab_id, "ref": area2_ref, "text": "deny1\ndeny2", "trusted": True},
                        )
                        card_deny = win32.uia_exists(hwnd, DENY_LABELS, timeout=6.0)
                        rep_deny_before = wait_report(timeout=0.5, event="area2")
                        time.sleep(1.1)
                        clicked_deny = win32.uia_click_button(hwnd, DENY_LABELS, timeout=6.0)
                        _, terr_deny = parse_tool_reply(driver.wait_reply(req_deny, timeout=10.0))
                        rep_area2 = wait_report(timeout=0.8, event="area2")
                        check(
                            "b1_type_multiline_deny",
                            card_deny
                            and rep_deny_before is None
                            and bool(clicked_deny)
                            and terr_deny is not None
                            and rep_area2 is None,
                            f"card={card_deny} before={rep_deny_before} clicked={clicked_deny} err={terr_deny} area2={rep_area2}",
                        )
                    except Exception as exc:
                        check("b1_type_multiline_deny", False, f"exc={exc!r} evts={snapshot_events(20)}")
                    shot("03_case_b1_zoom100", hwnd)

                    # --- Case (b2): trusted click at 150% zoom ---
                    try:
                        win32.focus_window(hwnd)
                        win32.press_combo(win32.VK_CONTROL, win32.VK_PLUS)
                        win32.press_combo(win32.VK_CONTROL, win32.VK_PLUS)
                        time.sleep(0.3)
                        snap_z, _ = parse_tool_reply(driver.call_tool("snapshot", {"tab": tab_id}))
                        btn_ref_z = find_ref(snap_z, role="button", name_contains="Click Me") or btn_ref
                        clear_reports()
                        _, cerr_z = parse_tool_reply(
                            driver.call_tool(
                                "click", {"tab": tab_id, "ref": btn_ref_z, "trusted": True}, timeout=15.0
                            )
                        )
                        rep_click_z = wait_report(timeout=5.0, event="click", target="btn")
                        evts_b2 = snapshot_events()
                        check(
                            "b2_trusted_click_zoom150",
                            cerr_z is None and bool(rep_click_z and rep_click_z.get("isTrusted") == "true"),
                            f"err={cerr_z} report={rep_click_z} evts={evts_b2}",
                        )
                    except Exception as exc:
                        check("b2_trusted_click_zoom150", False, f"exc={exc!r} evts={snapshot_events(12)}")
                    shot("03_case_b2_zoom150", hwnd)

                    # --- Case (b3): trusted click on scrolled page ---
                    try:
                        win32.focus_window(hwnd)
                        win32.press_combo(win32.VK_CONTROL, 0x30)  # Ctrl+0 reset zoom to 100%
                        time.sleep(0.2)
                        driver.call_tool("scroll", {"tab": tab_id, "target": {"page": {"dx": 0, "dy": 1400}}})
                        time.sleep(0.2)
                        snap_s, _ = parse_tool_reply(driver.call_tool("snapshot", {"tab": tab_id}))
                        s_ref = find_ref(snap_s, role="button", name_contains="Scrolled Click") or scrolled_ref
                        clear_reports()
                        _, cerr_s = parse_tool_reply(
                            driver.call_tool(
                                "click", {"tab": tab_id, "ref": s_ref, "trusted": True}, timeout=15.0
                            )
                        )
                        rep_click_s = wait_report(timeout=5.0, event="click", target="scrolled-btn")
                        evts_b3 = snapshot_events()
                        check(
                            "b3_trusted_click_scrolled",
                            cerr_s is None and bool(rep_click_s and rep_click_s.get("isTrusted") == "true"),
                            f"err={cerr_s} report={rep_click_s} evts={evts_b3}",
                        )
                    except Exception as exc:
                        check("b3_trusted_click_scrolled", False, f"exc={exc!r} evts={snapshot_events(12)}")
                    shot("03_case_b3_scrolled", hwnd)

                    # --- Case (f): navigate between two agent calls ---
                    try:
                        clear_reports()
                        _, nerr = parse_tool_reply(
                            driver.call_tool("navigate", {"tab": tab_id, "url": f"{base_url}/b.html"})
                        )
                        driver.call_tool("wait", {"tab": tab_id, "condition": {"kind": "loaded"}})
                        snap_b, sberr = parse_tool_reply(driver.call_tool("snapshot", {"tab": tab_id}))
                        b_ref = find_ref(snap_b, role="button", name_contains="B Button")
                        check(
                            "f_navigate_isolated_world",
                            nerr is None and sberr is None and bool(b_ref),
                            f"nav_err={nerr} snap_err={sberr} b_ref={b_ref}",
                        )
                    except Exception as exc:
                        check("f_navigate_isolated_world", False, f"exc={exc!r}")
                    shot("04_case_f_navigated", hwnd)
                    try:
                        driver.call_tool("close_tab", {"tab": tab_id})
                    except Exception:
                        pass
                end_turn_quiet(driver)
        except Exception as exc:
            check("a_b_f_exception", False, repr(exc))
            end_turn_quiet(driver)

        # --- Case (c): alert/confirm fired by agent click (synthetic + trusted: true) ---
        try:
            if start_fresh_turn(hwnd, driver, "c"):
                tab_id, err = extract_tab_id(
                    driver.call_tool("create_tab", {"url": f"{base_url}/dialogs.html"})
                )
                if err:
                    check("c_agent_dialogs", False, f"create_tab err={err}")
                else:
                    driver.call_tool("wait", {"tab": tab_id, "condition": {"kind": "loaded"}})
                    snap_d, _ = parse_tool_reply(driver.call_tool("snapshot", {"tab": tab_id}))
                    trig_ref = find_ref(snap_d, role="button", name_contains="Open Dialogs")
                    clear_reports()
                    _, cerr = parse_tool_reply(
                        driver.call_tool("click", {"tab": tab_id, "ref": trig_ref})
                    )
                    rep_syn = wait_report(timeout=5.0, event="agent_dialog")
                    check(
                        "c_agent_dialog_synthetic",
                        cerr is None and bool(rep_syn and rep_syn.get("confirm") == "false"),
                        f"err={cerr} report={rep_syn}",
                    )
                    # Trusted click must also return within 5s and dismiss confirm -> false.
                    win32.focus_window(hwnd)
                    win32.press_combo(win32.VK_CONTROL, win32.VK_2)
                    time.sleep(0.2)
                    clear_reports()
                    t0 = time.time()
                    _, tcerr = parse_tool_reply(
                        driver.call_tool(
                            "click",
                            {"tab": tab_id, "ref": trig_ref, "trusted": True},
                            timeout=5.0,
                        )
                    )
                    elapsed = time.time() - t0
                    rep_tr = wait_report(timeout=5.0, event="agent_dialog")
                    check(
                        "c_agent_dialog_trusted_within_5s",
                        tcerr is None
                        and elapsed < 5.0
                        and bool(rep_tr and rep_tr.get("confirm") == "false"),
                        f"elapsed={elapsed:.2f}s err={tcerr} report={rep_tr}",
                    )
                    shot("05_case_c_agent_dialog", hwnd)
                    driver.call_tool("close_tab", {"tab": tab_id})
                end_turn_quiet(driver)
        except Exception as exc:
            check("c_agent_dialogs_exception", False, repr(exc))
            end_turn_quiet(driver)

        # --- Case (e1 + e2): no file before Allow, then Allow saves right bytes ---
        try:
            clear_dir(downloads)
            before = read_audit_counts(audit_data_dir)
            if start_fresh_turn(hwnd, driver, "e12"):
                tid, ref, err = open_agent_dl_tab(driver)
                if err or not ref:
                    check("e1_no_file_before_allow", False, f"err={err} ref={ref}")
                else:
                    driver.send_tool_async("click", {"tab": tid, "ref": ref})
                    card_shown = win32.uia_exists(hwnd, ALLOW_LABELS, timeout=6.0)
                    files_before = os.listdir(downloads)
                    check(
                        "e1_no_file_before_allow",
                        card_shown and len(files_before) == 0,
                        f"card={card_shown} files={files_before}",
                    )
                    shot("06_case_e1_card_open", hwnd)
                    # Wait >500ms answer guard before doing a real mouse click on the card button.
                    time.sleep(1.1)
                    invoked = win32.uia_click_button(hwnd, ALLOW_LABELS, timeout=6.0)
                    time.sleep(1.5)
                    target = os.path.join(downloads, "smoke-test.txt")
                    ok_bytes = (
                        os.path.exists(target) and open(target, "rb").read() == DL_PAYLOAD
                    )
                    aud, raw_aud = wait_audit(before, timeout=3.0, decisions={"allowed_once"})
                    check(
                        "e2_allow_saves_bytes",
                        bool(invoked) and ok_bytes and bool(aud),
                        f"clicked={invoked} ok_bytes={ok_bytes} audit={len(aud)} raw={raw_aud}",
                    )
                    shot("07_case_e2_allowed", hwnd)
                    driver.call_tool("close_tab", {"tab": tid})
                end_turn_quiet(driver)
        except Exception as exc:
            check("e12_exception", False, repr(exc))
            end_turn_quiet(driver)

        # --- Case (e3): Don't allow saves nothing + audit denied ---
        try:
            clear_dir(downloads)
            before = read_audit_counts(audit_data_dir)
            if start_fresh_turn(hwnd, driver, "e3"):
                tid, ref, err = open_agent_dl_tab(driver)
                if err or not ref:
                    check("e3_deny_saves_nothing", False, f"err={err} ref={ref}")
                else:
                    driver.send_tool_async("click", {"tab": tid, "ref": ref})
                    win32.uia_exists(hwnd, DENY_LABELS, timeout=6.0)
                    time.sleep(1.1)
                    invoked = win32.uia_click_button(hwnd, DENY_LABELS, timeout=6.0)
                    files = os.listdir(downloads)
                    aud, raw_aud = wait_audit(
                        before,
                        timeout=3.0,
                        decisions={"denied"},
                        error_codes={"user_did_not_allow"},
                    )
                    check(
                        "e3_deny_saves_nothing",
                        bool(invoked) and len(files) == 0 and bool(aud),
                        f"clicked={invoked} files={files} audit={aud} raw={raw_aud}",
                    )
                    shot("08_case_e3_denied", hwnd)
                    driver.call_tool("close_tab", {"tab": tid})
                end_turn_quiet(driver)
        except Exception as exc:
            check("e3_exception", False, repr(exc))
            end_turn_quiet(driver)

        # --- Case (e4): open tab & snapshot first, then Read only ON -> refused, no card, no file ---
        try:
            clear_dir(downloads)
            before = read_audit_counts(audit_data_dir)
            if start_fresh_turn(hwnd, driver, "e4"):
                tid, ref, err = open_agent_dl_tab(driver)
                if err or not ref:
                    check("e4_read_only_refused", False, f"err={err} ref={ref}")
                else:
                    ro_on, ro_detail = ensure_read_only(hwnd, True)
                    _, cerr = parse_tool_reply(
                        driver.call_tool("click", {"tab": tid, "ref": ref})
                    )
                    card_shown = win32.uia_exists(hwnd, ALLOW_LABELS, timeout=1.5)
                    files = os.listdir(downloads)
                    aud, raw_aud = wait_audit(
                        before,
                        timeout=2.0,
                        decisions={"refused"},
                        error_codes={"read_only"},
                    )
                    check(
                        "e4_read_only_refused",
                        ro_on
                        and (cerr is not None or bool(aud))
                        and not card_shown
                        and len(files) == 0,
                        f"ro_on={ro_on}({ro_detail}) err={cerr} card={card_shown} files={files} audit={aud} raw={raw_aud}",
                    )
                    shot("09_case_e4_readonly", hwnd)
                    if card_shown:
                        dismiss_any_open_card(hwnd)
                    ro_off, ro_off_detail = ensure_read_only(hwnd, False)
                    check("e4_read_only_restored_off", ro_off, ro_off_detail)
                    driver.call_tool("close_tab", {"tab": tid})
                end_turn_quiet(driver)
                time.sleep(0.8)
        except Exception as exc:
            check("e4_exception", False, repr(exc))
            dismiss_any_open_card(hwnd)
            ensure_read_only(hwnd, False)
            end_turn_quiet(driver)

        # --- Case (e5): Stop while card is open -> card gone, no file ---
        try:
            clear_dir(downloads)
            before = read_audit_counts(audit_data_dir)
            turn_cancelled = False
            if start_fresh_turn(hwnd, driver, "e5"):
                tid, ref, err = open_agent_dl_tab(driver)
                if err or not ref:
                    check("e5_stop_cancels_card", False, f"err={err} ref={ref}")
                else:
                    driver.send_tool_async("click", {"tab": tid, "ref": ref})
                    card_before = win32.uia_exists(hwnd, ALLOW_LABELS, timeout=6.0)
                    time.sleep(0.5)
                    stopped = win32.uia_click_button(hwnd, STOP_LABELS, timeout=5.0)
                    turn_cancelled = bool(stopped)
                    time.sleep(1.0)
                    card_after = win32.uia_exists(hwnd, ALLOW_LABELS, timeout=1.0)
                    files = os.listdir(downloads)
                    aud, raw_aud = wait_audit(
                        before,
                        timeout=3.0,
                        decisions={"cancelled"},
                        error_codes={"user_cancelled"},
                    )
                    check(
                        "e5_stop_cancels_card",
                        card_before
                        and bool(stopped)
                        and not card_after
                        and len(files) == 0
                        and bool(aud),
                        f"before={card_before} stopped={stopped} after={card_after} files={files} audit={aud} raw={raw_aud}",
                    )
                    shot("10_case_e5_stopped", hwnd)
                    if turn_cancelled:
                        # Stop ended the turn via session/cancel, so close the tab
                        # via Ctrl+W instead of writing a stale MCP call into cmd_path.
                        win32.focus_window(hwnd)
                        win32.press_combo(win32.VK_CONTROL, win32.VK_2)
                        time.sleep(0.2)
                        win32.press_combo(win32.VK_CONTROL, ord("W"))
                        time.sleep(0.3)
                    else:
                        driver.call_tool("close_tab", {"tab": tid})
                if not turn_cancelled:
                    end_turn_quiet(driver)
        except Exception as exc:
            check("e5_exception", False, repr(exc))
            end_turn_quiet(driver)

        # --- Case (e6): closing tab while card is open -> no file ---
        try:
            clear_dir(downloads)
            before = read_audit_counts(audit_data_dir)
            if start_fresh_turn(hwnd, driver, "e6"):
                tid, ref, err = open_agent_dl_tab(driver)
                if err or not ref:
                    check("e6_close_tab_cancels_card", False, f"err={err} ref={ref}")
                else:
                    driver.send_tool_async("click", {"tab": tid, "ref": ref})
                    card_before = win32.uia_exists(hwnd, ALLOW_LABELS, timeout=6.0)
                    driver.call_tool("close_tab", {"tab": tid})
                    aud, raw_aud = wait_audit(
                        before,
                        timeout=3.0,
                        decisions={"cancelled"},
                        error_codes={"user_cancelled", "user_did_not_allow"},
                    )
                    files = os.listdir(downloads)
                    check(
                        "e6_close_tab_cancels_card",
                        card_before and len(files) == 0 and bool(aud),
                        f"before={card_before} files={files} audit={aud} raw={raw_aud}",
                    )
                    shot("11_case_e6_closed_tab", hwnd)
                end_turn_quiet(driver)
        except Exception as exc:
            check("e6_exception", False, repr(exc))
            end_turn_quiet(driver)

        # --- Case (i): user types in address bar while agent types in visible tab ---
        try:
            if start_fresh_turn(hwnd, driver, "i"):
                tid, err = extract_tab_id(
                    driver.call_tool("create_tab", {"url": f"{base_url}/a.html"})
                )
                if err:
                    check("i_address_bar_no_mix", False, f"create_tab err={err}")
                else:
                    driver.call_tool("wait", {"tab": tid, "condition": {"kind": "loaded"}})
                    snap, _ = parse_tool_reply(driver.call_tool("snapshot", {"tab": tid}))
                    f_ref = find_ref(snap, name_contains="Single input")
                    win32.focus_window(hwnd)
                    win32.press_combo(win32.VK_CONTROL, win32.VK_2)
                    time.sleep(0.3)
                    win32.press_combo(win32.VK_CONTROL, win32.VK_L)
                    win32.send_unicode_text("USER_ADDR_")
                    clear_reports()
                    req = driver.send_tool_async(
                        "type",
                        {"tab": tid, "ref": f_ref, "text": "AGENT_FIELD", "trusted": True},
                    )
                    time.sleep(0.05)
                    win32.send_unicode_text("END")
                    _, terr = parse_tool_reply(driver.wait_reply(req, timeout=15.0))
                    addr_val = win32.uia_read_text(hwnd, ADDRESS_LABELS, timeout=2.0) or ""
                    rep_f = wait_report(timeout=3.0, event="field")
                    page_val = rep_f.get("value", "") if rep_f else ""
                    mixed = ("AGENT_FIELD" in addr_val) or ("USER_ADDR" in page_val)
                    check(
                        "i_address_bar_no_mix",
                        not mixed and (terr is not None or page_val == "AGENT_FIELD"),
                        f"err={terr} addr={addr_val!r} page={page_val!r}",
                    )
                    shot("11b_case_i_addr_mix", hwnd)
                    driver.call_tool("close_tab", {"tab": tid})
                end_turn_quiet(driver)
        except Exception as exc:
            check("i_exception", False, repr(exc))
            end_turn_quiet(driver)

        # --- Case (j): pause while a trusted action is queued -> does not run ---
        try:
            if start_fresh_turn(hwnd, driver, "j"):
                tid, err = extract_tab_id(
                    driver.call_tool("create_tab", {"url": f"{base_url}/a.html"})
                )
                if err:
                    check("j_pause_blocks_trusted", False, f"create_tab err={err}")
                else:
                    driver.call_tool("wait", {"tab": tid, "condition": {"kind": "loaded"}})
                    snap, _ = parse_tool_reply(driver.call_tool("snapshot", {"tab": tid}))
                    b_ref = find_ref(snap, role="button", name_contains="Click Me")
                    win32.focus_window(hwnd)
                    win32.press_combo(win32.VK_CONTROL, win32.VK_2)
                    time.sleep(0.3)
                    paused = win32.uia_click_button(hwnd, PAUSE_LABELS, timeout=2.0)
                    clear_reports()
                    req_p = driver.send_tool_async(
                        "click",
                        {"tab": tid, "ref": b_ref, "trusted": True},
                    )
                    rep_p = wait_report(timeout=2.5, event="click")
                    shot("11c_case_j_pause", hwnd)
                    # Stop cancels the paused turn without running the queued click.
                    stopped_j = win32.uia_click_button(hwnd, STOP_LABELS, timeout=4.0)
                    perr = None
                    try:
                        _, perr = parse_tool_reply(driver.wait_reply(req_p, timeout=8.0))
                    except Exception as exc:
                        perr = {"code": "client_timeout", "message": repr(exc)}
                    check(
                        "j_pause_blocks_trusted",
                        bool(paused) and rep_p is None and perr is not None,
                        f"paused={paused} stopped={stopped_j} err={perr} report={rep_p}",
                    )
                    if stopped_j:
                        win32.focus_window(hwnd)
                        win32.press_combo(win32.VK_CONTROL, win32.VK_2)
                        time.sleep(0.2)
                        win32.press_combo(win32.VK_CONTROL, ord("W"))
                        time.sleep(0.3)
                    else:
                        driver.call_tool("close_tab", {"tab": tid})
                        end_turn_quiet(driver)
        except Exception as exc:
            check("j_exception", False, repr(exc))
            end_turn_quiet(driver)

        # --- Benchmark: 20 rounds NO UIA vs 20 rounds WITH UIA polling ---
        def _stats(vals):
            if not vals:
                return (0.0, 0.0)
            s = sorted(vals)
            mid = len(s) // 2
            med = s[mid] if len(s) % 2 == 1 else (s[mid - 1] + s[mid]) / 2.0
            return (med, s[-1])

        def _run_bench(label, with_uia):
            stop_ev = threading.Event()
            uia_polls = [0]
            uia_thread = None
            if with_uia:
                def _poll_uia():
                    while not stop_ev.is_set():
                        try:
                            win32.uia_exists(hwnd, ALLOW_LABELS, timeout=0.5)
                            uia_polls[0] += 1
                        except Exception:
                            pass
                uia_thread = threading.Thread(target=_poll_uia, daemon=True)
                uia_thread.start()
            creates, snaps, closes, totals = [], [], [], []
            errs = []
            try:
                if start_fresh_turn(hwnd, driver, label):
                    for i in range(20):
                        t_round = time.monotonic()
                        t0 = time.monotonic()
                        tid, cerr = extract_tab_id(
                            driver.call_tool("create_tab", {"url": f"{base_url}/a.html"})
                        )
                        c_ms = (time.monotonic() - t0) * 1000.0
                        creates.append(c_ms)
                        if cerr or tid is None:
                            errs.append((i, "create_tab", cerr))
                            continue
                        t1 = time.monotonic()
                        _, serr = parse_tool_reply(driver.call_tool("snapshot", {"tab": tid}))
                        s_ms = (time.monotonic() - t1) * 1000.0
                        snaps.append(s_ms)
                        if serr:
                            errs.append((i, "snapshot", serr))
                        t2 = time.monotonic()
                        _, xerr = parse_tool_reply(driver.call_tool("close_tab", {"tab": tid}))
                        x_ms = (time.monotonic() - t2) * 1000.0
                        closes.append(x_ms)
                        if xerr:
                            errs.append((i, "close_tab", xerr))
                        totals.append((time.monotonic() - t_round) * 1000.0)
                    end_turn_quiet(driver)
            finally:
                stop_ev.set()
                if uia_thread is not None:
                    uia_thread.join(timeout=5.0)
            cm, cx = _stats(creates)
            sm, sx = _stats(snaps)
            xm, xx = _stats(closes)
            tm, tx = _stats(totals)
            detail = (
                f"rounds={len(totals)} uia_polls={uia_polls[0]} errs={len(errs)} "
                f"create(med={cm:.0f}ms max={cx:.0f}ms) "
                f"snap(med={sm:.0f}ms max={sx:.0f}ms) "
                f"close(med={xm:.0f}ms max={xx:.0f}ms) "
                f"round(med={tm:.0f}ms max={tx:.0f}ms) "
                f"err_detail={errs[:5]}"
            )
            print(f"INFO {label}: {detail}", flush=True)
            check(label, len(errs) == 0 and len(totals) == 20, detail)

        try:
            _run_bench("bench_no_uia", False)
            _run_bench("bench_with_uia", True)
        except Exception as exc:
            check("bench_exception", False, repr(exc))

        # --- Cases (d & h): user tab confirm Cancel/OK, prompt OK, alert stays usable ---
        try:
            win32.focus_window(hwnd)
            win32.press_combo(win32.VK_CONTROL, win32.VK_1)
            time.sleep(0.2)
            win32.press_combo(win32.VK_CONTROL, win32.VK_L)
            win32.send_unicode_text(f"{base_url}/dialogs.html")
            win32.press_combo(win32.VK_RETURN)
            time.sleep(1.0)

            # confirm() -> Cancel gives false.
            clear_reports()
            win32.uia_find_and_invoke(hwnd, ("User Confirm",), timeout=5.0)
            dlg = win32.find_dialog_window(proc.pid, "127.0.0.1 says", timeout=6.0)
            if dlg:
                shot("12_case_d_confirm_cancel", dlg[0])
                win32.press_dialog_button(dlg[0], win32.IDCANCEL, CANCEL_LABELS)
            rep_c_cancel = wait_report(timeout=4.0, event="user_confirm")
            check(
                "d_user_confirm_cancel",
                bool(dlg) and bool(rep_c_cancel and rep_c_cancel.get("confirm") == "false"),
                f"dlg={dlg} report={rep_c_cancel}",
            )

            # confirm() -> OK gives true.
            clear_reports()
            win32.uia_find_and_invoke(hwnd, ("User Confirm",), timeout=5.0)
            dlg = win32.find_dialog_window(proc.pid, "127.0.0.1 says", timeout=6.0)
            if dlg:
                win32.press_dialog_button(dlg[0], win32.IDOK, OK_LABELS)
            rep_c_ok = wait_report(timeout=4.0, event="user_confirm")
            check(
                "d_user_confirm_ok",
                bool(dlg) and bool(rep_c_ok and rep_c_ok.get("confirm") == "true"),
                f"dlg={dlg} report={rep_c_ok}",
            )

            # prompt() -> type text, OK returns typed text.
            clear_reports()
            win32.uia_find_and_invoke(hwnd, ("User Prompt",), timeout=5.0)
            dlg = win32.find_dialog_window(proc.pid, "127.0.0.1 says", timeout=6.0)
            if dlg:
                win32.set_dialog_edit_text(dlg[0], "smoke-prompt-ok")
                shot("13_case_d_prompt", dlg[0])
                win32.press_dialog_button(dlg[0], win32.IDOK, OK_LABELS)
            rep_p = wait_report(timeout=4.0, event="user_prompt")
            check(
                "d_user_prompt_ok",
                bool(dlg) and bool(rep_p and rep_p.get("value") == "smoke-prompt-ok"),
                f"dlg={dlg} report={rep_p}",
            )

            # Case (h): alert() on user's tab closes and Lume stays usable.
            clear_reports()
            win32.uia_find_and_invoke(hwnd, ("User Alert",), timeout=5.0)
            dlg = win32.find_dialog_window(proc.pid, "127.0.0.1 says", timeout=6.0)
            if dlg:
                shot("14_case_h_alert", dlg[0])
                win32.press_dialog_button(dlg[0], win32.IDOK, OK_LABELS)
            rep_a = wait_report(timeout=4.0, event="user_alert")
            check(
                "h_user_alert_usable",
                bool(dlg) and bool(rep_a and rep_a.get("done") == "true") and proc.poll() is None,
                f"dlg={dlg} report={rep_a}",
            )
        except Exception as exc:
            check("d_h_exception", False, repr(exc))

        # --- Clean exit ---
        slow_calls = [
            (n, round(ms), e) for (n, ms, e) in driver.timings if ms >= 2000.0
        ]
        top_calls = sorted(driver.timings, key=lambda x: x[1], reverse=True)[:10]
        print(
            f"INFO top_10_calls={[(n, round(ms), e) for (n, ms, e) in top_calls]}",
            flush=True,
        )
        check(
            "no_action_over_2s",
            len(slow_calls) == 0,
            f"slow_calls={slow_calls}",
        )
        win32.close_window(hwnd)
        try:
            exit_code = proc.wait(timeout=10.0)
            check("clean_exit", exit_code == 0, f"exit_code={exit_code}")
        except subprocess.TimeoutExpired:
            proc.kill()
            check("clean_exit", False, "timed out waiting for exit")
    finally:
        if proc.poll() is None:
            proc.kill()
        try:
            lume_err.flush()
            lume_err.close()
        except Exception:
            pass
        httpd.shutdown()
        if settings_backup is not None:
            with open(settings_path, "wb") as f:
                f.write(settings_backup)
        print_lume_log_tail(
            lume_data_dir,
            os.path.join(localappdata, "lume"),
            os.path.join(fake_appdata, "lume"),
        )
        shutil.rmtree(tmp, ignore_errors=True)
    return results


def print_summary(results):
    passed = sum(1 for _, ok, _ in results if ok)
    failed = sum(1 for _, ok, _ in results if not ok)
    print(f"\n=== SUMMARY: {passed} passed, {failed} failed ===", flush=True)
    for label, ok, detail in results:
        if not ok:
            print(f"  FAIL {label}: {detail}", flush=True)
    return failed


def main():
    parser = argparse.ArgumentParser(
        description="Live Windows WebView2 agent smoke test. NOTE: requires a DEBUG lume.exe (LUME_ACP_FAKE is debug-only)."
    )
    parser.add_argument("--lume", required=True, help="Path to DEBUG lume.exe")
    parser.add_argument("--out", default=os.path.join(SCRIPT_DIR, "shots"))
    args = parser.parse_args()
    if not win32.IS_WINDOWS:
        print("FAIL platform: smoke.py must be executed on Windows", flush=True)
        sys.exit(2)
    results = run_smoke(args.lume, args.out)
    failed = print_summary(results)
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
