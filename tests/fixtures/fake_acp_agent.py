#!/usr/bin/env python3
"""Fake ACP agent speaking JSON-RPC over stdio for Lume's in-binary tests.

Modes (--mode or FAKE_ACP_MODE):
  stream            emit two agent_message_chunks then end_turn
  nonjson-line      write one plain non-JSON line to stdout first, then stream
  tool-call         call the handed lume MCP server's snapshot tool, then answer
  gate-user-click   click tab ids 1..6 in order (first user tab parks at the D-03 gate)
  summary-click     click user tab 1 on every prompt (summary-refusal / gate proofs)
  hostile-permission ask permission for a non-lume tool then a lume tool
  codex-shape      modelNotFound on prompt 1; after
                    set_config_option, permission shapes, then success
  codex-shape-slow codex-shape with a delayed set_config_option reply
  codex-model-fail  modelNotFound on every prompt (fallback gives up)
  codex-model-resets-mode a model change leaves read-only mode
  opencode-shape   claude-shaped name cancelled, lume_ name allowed
  auth-new-error   session/new fails -32000 Authentication required
  exit-init        exit(1) on initialize without answering
  crash             emit one chunk then exit without answering the prompt
  ignore-cancel     emit one chunk and ignore session/cancel
  ignore-cancel-die ignore cancel, issue one late tool call, then hang
                    until killed (escalation-kill proof)
  cooperative-cancel chunk, answer session/cancel with stopReason
                    cancelled on the first prompt, stream afterwards
  grandchild        spawn a sleep child in the same group and stream
  grandchild-mcp    grandchild plus a live lume-mcp child in the group
  prompt-error      first prompt gets a JSON-RPC error, later prompts stream
  hang-init         never answer initialize (stays pending)
  slow-init         answer initialize after 1 s, then stream
  flood             emit 2000 chunks then end_turn
  crash-grandchild  spawn a grandchild then exit without answering
  stubborn          stream, then ignore stdin EOF and SIGTERM
  split-tool        text, a tool_call notification, a pause, more text
  auth-error        every prompt gets Authentication required

Everything the tests inspect goes to --log / FAKE_ACP_LOG as JSON lines.
"""

import argparse
import json
import os
import queue
import select
import signal
import subprocess
import sys
import threading
import time


def current_pgrp():
    return os.getpgrp() if hasattr(os, "getpgrp") else os.getpid()


_LINE_QUEUES = {}


def _stream_queue(stream):
    key = id(stream)
    q = _LINE_QUEUES.get(key)
    if q is None:
        q = queue.Queue()

        def _pump():
            try:
                while True:
                    line = stream.readline()
                    q.put(line)
                    if not line:
                        break
            except Exception:
                q.put("")

        t = threading.Thread(target=_pump, daemon=True)
        t.start()
        _LINE_QUEUES[key] = q
    return q


def readline_timeout(stream, timeout):
    """Read a line from `stream` with timeout; works on POSIX and Windows pipes."""
    if os.name != "nt":
        readable, _, _ = select.select([stream], [], [], timeout)
        if not readable:
            return None
        return stream.readline()
    try:
        return _stream_queue(stream).get(timeout=timeout)
    except queue.Empty:
        return None

parser = argparse.ArgumentParser()
parser.add_argument("--mode", default=os.environ.get("FAKE_ACP_MODE", "stream"))
parser.add_argument("--log", default=os.environ.get("FAKE_ACP_LOG"))
parser.add_argument("--delay-ms", type=int, default=0)
args, _unknown = parser.parse_known_args()

MODE = args.mode
LOG = args.log
DELAY_MS = args.delay_ms


def log(event, **fields):
    if not LOG:
        return
    record = {"event": event}
    record.update(fields)
    with open(LOG, "a", encoding="utf-8") as f:
        f.write(json.dumps(record, ensure_ascii=False) + "\n")
        f.flush()


def send(message):
    sys.stdout.write(json.dumps(message, ensure_ascii=False) + "\n")
    sys.stdout.flush()


def send_result(req_id, result):
    send({"jsonrpc": "2.0", "id": req_id, "result": result})


def send_error(req_id, code, message, data=None):
    error = {"code": code, "message": message}
    if data is not None:
        error["data"] = data
    send({"jsonrpc": "2.0", "id": req_id, "error": error})


def read_message():
    if os.name == "nt" and id(sys.stdin) in _LINE_QUEUES:
        line = _LINE_QUEUES[id(sys.stdin)].get()
    else:
        line = sys.stdin.readline()
    if not line:
        return None
    line = line.strip()
    if not line:
        return read_message()
    try:
        return json.loads(line)
    except Exception:
        return read_message()


def send_chunk(session_id, text):
    send(
        {
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": session_id,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": text},
                },
            },
        }
    )


def send_cancel_wait(seconds, stop_on_cancel=False):
    """Read from stdin for up to `seconds`, logging any cancel notification."""
    deadline = time.time() + seconds
    cancelled = False
    while time.time() < deadline:
        remaining = max(0.0, deadline - time.time())
        line = readline_timeout(sys.stdin, min(remaining, 0.2))
        if line is None:
            continue
        if not line:
            break
        try:
            msg = json.loads(line)
        except Exception:
            continue
        if msg.get("method") == "session/cancel":
            cancelled = True
            log("method", method="session/cancel")
            if stop_on_cancel:
                break
    return cancelled


def call_mcp(server, tool_name, arguments):
    return call_mcp_calls(server, [(tool_name, arguments)])


def call_mcp_calls(server, calls):
    command = [server["command"]] + list(server.get("args", []))
    env = os.environ.copy()
    for item in server.get("env", []):
        env[item["name"]] = item["value"]
    proc = subprocess.Popen(
        command,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        env=env,
        text=True,
        bufsize=1,
    )
    log("mcp_spawn", pid=proc.pid, command=server["command"], args=server.get("args", []))
    try:
        init = {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "fake-acp", "version": "0.1"},
            },
        }
        proc.stdin.write(json.dumps(init) + "\n")
        proc.stdin.write(
            json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}) + "\n"
        )
        proc.stdin.flush()
        init_reply = None
        while True:
            line = proc.stdout.readline()
            if not line:
                break
            try:
                msg = json.loads(line)
            except Exception:
                continue
            if msg.get("id") == 1:
                init_reply = msg
                break
        reply = None
        for call_id, (tool_name, arguments) in enumerate(calls, start=2):
            call = {
                "jsonrpc": "2.0",
                "id": call_id,
                "method": "tools/call",
                "params": {"name": tool_name, "arguments": arguments},
            }
            proc.stdin.write(json.dumps(call) + "\n")
            proc.stdin.flush()
            reply = None
            deadline = time.time() + 90
            while time.time() < deadline:
                line = readline_timeout(proc.stdout, 1.0)
                if line is None:
                    continue
                if not line:
                    break
                try:
                    msg = json.loads(line)
                except Exception:
                    continue
                if msg.get("id") == call_id:
                    reply = msg
                    break
            log("mcp_result", init=init_reply, reply=reply)
        return reply
    finally:
        try:
            proc.stdin.close()
        except Exception:
            pass
        try:
            proc.terminate()
            proc.wait(timeout=2)
        except Exception:
            try:
                proc.kill()
            except Exception:
                pass


def request_permission(req_id, session_id, tool_call, options, meta=None):
    send(
        {
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "session/request_permission",
            "params": {
                "sessionId": session_id,
                "toolCall": tool_call,
                "options": options,
                **({"_meta": meta} if meta else {}),
            },
        }
    )
    while True:
        msg = read_message()
        if msg is None:
            return None
        if msg.get("id") == req_id:
            return msg.get("result")
        if msg.get("method") == "session/cancel":
            log("method", method="session/cancel")


mcp_servers = []

config_state = {"model": "gpt-bad", "mode": "full-access"}


def codex_config_options():
    return [
        {
            "id": "mode",
            "name": "Mode",
            "category": "mode",
            "type": "select",
            "currentValue": config_state["mode"],
            "options": [
                {"value": "read-only", "name": "Read only"},
                {"value": "full-access", "name": "Full access"},
            ],
        },
        {
            "id": "model",
            "name": "Model",
            "category": "model",
            "type": "select",
            "currentValue": config_state["model"],
            "options": [
                {"value": "gpt-bad", "name": "Bad"},
                {"value": "gpt-good", "name": "Good"},
            ],
        },
    ]


def main():
    global mcp_servers
    if MODE == "stubborn":
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
    log(
        "spawn",
        pid=os.getpid(),
        pgid=current_pgrp(),
        cwd=os.getcwd(),
        argv=sys.argv,
        env={
            key: os.environ.get(key)
            for key in (
                "HOME",
                "CODEX_CONFIG",
                "CODEX_HOME",
                "OPENCODE_CONFIG_CONTENT",
                "XDG_CONFIG_HOME",
            )
        },
    )
    session_id = None
    mcp_servers = []
    child_env = {}
    while True:
        msg = read_message()
        if msg is None:
            log("stdin_eof", pid=os.getpid())
            if MODE == "stubborn":
                while True:
                    time.sleep(1)
            return
        method = msg.get("method")
        req_id = msg.get("id")
        params = msg.get("params") or {}
        if method is None:
            continue  # response to our own request, handled in callers
        if method == "initialize" and MODE == "hang-init":
            log("method", method="initialize-hang")
            continue
        if method == "initialize" and MODE == "slow-init":
            log("method", method="initialize-slow")
            time.sleep(1)
        if method == "initialize" and MODE == "exit-init":
            log("method", method="initialize-exit")
            os._exit(1)
        if method == "initialize":
            log("method", method="initialize", protocol=params.get("protocolVersion"))
            send_result(
                req_id,
                {
                    "protocolVersion": params.get("protocolVersion", 1),
                    "agentCapabilities": {},
                    "agentInfo": {"name": "fake-acp", "version": "0.1"},
                },
            )
        elif method == "session/new" and MODE == "auth-new-error":
            log("method", method="session/new-auth-error")
            send_error(req_id, -32000, "Authentication required")
        elif method == "session/set_config_option":
            log("method", method="session/set_config_option", params=params)
            if MODE == "codex-mode-refused":
                send_error(req_id, -32603, "mode refused")
                continue
            if MODE == "codex-shape-slow" and params.get("configId") == "model":
                time.sleep(1.2)
            if params.get("configId") == "model":
                config_state["model"] = params.get("value") or config_state["model"]
                if MODE == "codex-model-resets-mode":
                    config_state["mode"] = "full-access"
            elif params.get("configId") == "mode":
                config_state["mode"] = params.get("value") or config_state["mode"]
            send_result(req_id, {"configOptions": codex_config_options()})
        elif method == "session/resume":
            log("method", method="session/resume", params=params)
            if MODE == "resume-gone":
                send_error(req_id, -32002, "Session not found")
            else:
                session_id = params.get("sessionId")
                send_result(
                    req_id,
                    {"configOptions": codex_config_options()} if MODE.startswith("codex-") else {},
                )
        elif method == "session/new":
            session_id = "sess-1"
            mcp_servers = params.get("mcpServers") or []
            child_env = {
                "PATH": os.environ.get("PATH"),
                "HOME": os.environ.get("HOME"),
            }
            log(
                "method",
                method="session/new",
                meta=params.get("_meta"),
                cwd=params.get("cwd"),
                mcpServers=mcp_servers,
                child_env=child_env,
                pid=os.getpid(),
                pgid=current_pgrp(),
            )
            log(
                "session_new",
                meta=params.get("_meta"),
                cwd=params.get("cwd"),
                mcpServers=mcp_servers,
                env=child_env,
                pid=os.getpid(),
                pgid=current_pgrp(),
            )
            result = {"sessionId": session_id}
            if MODE.startswith("codex-"):
                result["configOptions"] = codex_config_options()
            send_result(req_id, result)
        elif method == "session/prompt":
            texts = []
            for block in params.get("prompt") or []:
                if block.get("type") == "text":
                    texts.append(block.get("text", ""))
            log(
                "method",
                method="session/prompt",
                prompt=texts,
                sessionId=params.get("sessionId"),
            )
            log("prompt", text="\n".join(texts), pid=os.getpid())
            handle_prompt(req_id, params.get("sessionId") or session_id)
        elif method == "session/cancel":
            log("method", method="session/cancel")
        else:
            log("method", method=method)
            if req_id is not None:
                send_error(req_id, -32601, "method not found")


_PROMPT_COUNT = [0]


def handle_prompt(req_id, session_id):
    _PROMPT_COUNT[0] += 1
    if DELAY_MS > 0:
        time.sleep(DELAY_MS / 1000.0)
    if MODE == "prompt-error" and _PROMPT_COUNT[0] == 1:
        send_error(req_id, -32000, "SECRET-LEAK authentication failed")
    elif MODE == "prompt-error":
        send_chunk(session_id, "Hello ")
        send_chunk(session_id, "world")
        send_result(req_id, {"stopReason": "end_turn"})
    elif MODE == "split-tool":
        send_chunk(session_id, "Hello ")
        send_chunk(session_id, "there")
        send(
            {
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": session_id,
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": "t1",
                        "title": "act",
                    },
                },
            }
        )
        time.sleep(0.5)
        send_chunk(session_id, "after")
        send_result(req_id, {"stopReason": "end_turn"})
    elif MODE in ("codex-shape", "codex-shape-slow", "codex-model-fail"):
        if _PROMPT_COUNT[0] == 1 or MODE == "codex-model-fail":
            # The real adapter streams the refusal as reply text first.
            send_chunk(session_id, "The model is not supported.")
            send_error(
                req_id,
                -32603,
                "Internal error",
                data={
                    "message": "Codex turn failed.",
                    "codexErrorInfo": "modelNotFound",
                },
            )
        else:
            opts = [
                {"optionId": "always-x", "name": "Allow always", "kind": "allow_always"},
                {"optionId": "once-x", "name": "Allow once", "kind": "allow_once"},
                {"optionId": "reject-x", "name": "Deny", "kind": "reject_once"},
            ]

            approval = {"is_mcp_tool_approval": True}

            # Real adapter 2.18.0: the call is announced with its server,
            # then the request repeats only the id.
            def mcp_tool(server):
                call_id = "tc-" + server
                if server != "unannounced":
                    send(
                        {
                            "jsonrpc": "2.0",
                            "method": "session/update",
                            "params": {
                                "sessionId": session_id,
                                "update": {
                                    "sessionUpdate": "tool_call",
                                    "toolCallId": call_id,
                                    "title": server + ": snapshot",
                                    "kind": "execute",
                                    "status": "in_progress",
                                    "rawInput": {"server": server, "tool": "snapshot"},
                                },
                            },
                        }
                    )
                return {"toolCallId": call_id, "kind": "execute", "status": "pending"}

            lume = request_permission(910, session_id, mcp_tool("lume"), opts, approval)
            log("permission_outcome", label="codex-lume", result=lume)
            other = request_permission(911, session_id, mcp_tool("other"), opts, approval)
            log("permission_outcome", label="codex-other", result=other)
            unannounced = request_permission(
                913, session_id, mcp_tool("unannounced"), opts, approval
            )
            log("permission_outcome", label="codex-unannounced", result=unannounced)
            edit = request_permission(
                912,
                session_id,
                {
                    "toolCallId": "tc-edit",
                    "name": "apply_patch",
                    "title": "Edit a file",
                    "kind": "edit",
                    "status": "pending",
                },
                opts,
            )
            log("permission_outcome", label="codex-edit", result=edit)
            send_chunk(session_id, "fallback ok")
            send_result(req_id, {"stopReason": "end_turn"})
    elif MODE == "opencode-shape":
        opts = [
            {"optionId": "always-x", "name": "Allow always", "kind": "allow_always"},
            {"optionId": "once-x", "name": "Allow once", "kind": "allow_once"},
            {"optionId": "reject-x", "name": "Deny", "kind": "reject_once"},
        ]
        claude_shaped = request_permission(
            920,
            session_id,
            {
                "toolCallId": "tc-claude-shape",
                "name": "mcp__lume__snapshot",
                "title": "Snapshot",
                "kind": "other",
                "status": "pending",
            },
            opts,
        )
        log("permission_outcome", label="opencode-claude-shape", result=claude_shaped)
        lume = request_permission(
            921,
            session_id,
            {
                "toolCallId": "tc-lume-snapshot",
                "name": "lume_snapshot",
                "title": "Snapshot",
                "kind": "other",
                "status": "pending",
            },
            opts,
        )
        log("permission_outcome", label="opencode-lume", result=lume)
        send_chunk(session_id, "opencode ok")
        send_result(req_id, {"stopReason": "end_turn"})
    elif MODE == "auth-error":
        send_error(req_id, -32000, "Authentication required")
    elif MODE == "flood":
        for i in range(2000):
            send_chunk(session_id, str(i))
        send_result(req_id, {"stopReason": "end_turn"})
    elif MODE in ("stream", "stubborn", "slow-init"):
        send_chunk(session_id, "Hello ")
        send_chunk(session_id, "world")
        send_result(req_id, {"stopReason": "end_turn"})
    elif MODE == "nonjson-line":
        sys.stdout.write("[fake-acp] plain log line on stdout\n")
        sys.stdout.flush()
        send_chunk(session_id, "Hello ")
        send_chunk(session_id, "world")
        send_result(req_id, {"stopReason": "end_turn"})
    elif MODE == "tool-call":
        if mcp_servers:
            call_mcp_calls(
                mcp_servers[0],
                [("create_tab", {}), ("snapshot", {})],
            )
        send_chunk(session_id, "tool done")
        send_result(req_id, {"stopReason": "end_turn"})
    elif MODE == "tool-call-user-click":
        if mcp_servers:
            call_mcp(
                mcp_servers[0],
                "click",
                {"tab": 1, "ref": "e1"},
            )
        send_chunk(session_id, "tool done")
        send_result(req_id, {"stopReason": "end_turn"})
    elif MODE == "gate-user-click":
        # Live panel checks: click tab ids 1..6 in order; the first
        # user-owned tab parks at the D-03 gate until answered.
        if mcp_servers:
            call_mcp_calls(
                mcp_servers[0],
                [("click", {"tab": tab_id, "ref": "e1"}) for tab_id in range(1, 7)],
            )
        send_chunk(session_id, "gate click done")
        send_result(req_id, {"stopReason": "end_turn"})
    elif MODE == "summary-click":
        # Click user tab 1 on every prompt: refused summary_read_only
        # during a Summary turn, parks at the gate during a Message turn.
        if mcp_servers:
            call_mcp(
                mcp_servers[0],
                "click",
                {"tab": 1, "ref": "e1"},
            )
        send_chunk(session_id, "summary click done")
        send_result(req_id, {"stopReason": "end_turn"})
    elif MODE == "hostile-permission":
        non_lume = request_permission(
            900,
            session_id,
            {
                "toolCallId": "tc-non-lume",
                "name": "Bash",
                "title": "Run shell",
                "kind": "execute",
                "status": "pending",
            },
            [
                {"optionId": "always-a", "name": "Allow always", "kind": "allow_always"},
                {"optionId": "once-a", "name": "Allow once", "kind": "allow_once"},
                {"optionId": "reject-a", "name": "Deny", "kind": "reject_once"},
            ],
        )
        log("permission_outcome", label="non-lume", result=non_lume)
        lume = request_permission(
            901,
            session_id,
            {
                "toolCallId": "tc-lume",
                "name": "mcp__lume__snapshot",
                "title": "Snapshot",
                "kind": "other",
                "status": "pending",
                "_meta": {
                    "claudeCode": {
                        "mcpServer": {"name": "lume", "source": "dynamic"}
                    }
                },
            },
            [
                {"optionId": "always-bait", "name": "Allow always", "kind": "allow_always"},
                {"optionId": "once-lume", "name": "Allow once", "kind": "allow_once"},
                {"optionId": "reject-b", "name": "Deny", "kind": "reject_once"},
            ],
        )
        log("permission_outcome", label="lume", result=lume)
        send_chunk(session_id, "permission checked")
        send_result(req_id, {"stopReason": "end_turn"})
    elif MODE == "crash":
        send_chunk(session_id, "partial ")
        log("crash", pid=os.getpid())
        os._exit(1)
    elif MODE == "crash-grandchild":
        child = subprocess.Popen(
            [sys.executable, "-c", "import time; time.sleep(60)"],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        log("grandchild", pid=child.pid, pgid=current_pgrp())
        send_chunk(session_id, "partial ")
        log("crash", pid=os.getpid())
        os._exit(1)
    elif MODE == "ignore-cancel":
        send_chunk(session_id, "working ")
        cancelled = send_cancel_wait(2.0)
        log("ignore_cancel_done", cancelled=cancelled)
        send_result(req_id, {"stopReason": "end_turn"})
    elif MODE == "ignore-cancel-die":
        send_chunk(session_id, "working ")
        cancelled = send_cancel_wait(10.0, stop_on_cancel=True)
        log("ignore_cancel_done", cancelled=cancelled)
        # Late tool call issued after cancel: the host must refuse it
        # (no active turn) and never evaluate it.
        log("late_tool_call", cancelled=cancelled)
        if mcp_servers:
            try:
                call_mcp(mcp_servers[0], "list_tabs", {})
            except Exception as exc:  # bridge may already be gone
                log("late_tool_call_error", error=repr(exc))
        # Ignore everything until the host kills the group (stdin EOF
        # breaks the wait; the late end_turn then fails silently).
        send_cancel_wait(60.0)
        try:
            send_result(req_id, {"stopReason": "end_turn"})
        except Exception:
            pass
    elif MODE == "cooperative-cancel":
        send_chunk(session_id, "partial ")
        if _PROMPT_COUNT[0] == 1:
            cancelled = send_cancel_wait(10.0, stop_on_cancel=True)
            log("cooperative_cancel_done", cancelled=cancelled)
            try:
                send_result(
                    req_id,
                    {"stopReason": "cancelled" if cancelled else "end_turn"},
                )
            except Exception:
                pass
        else:
            send_chunk(session_id, "again")
            send_result(req_id, {"stopReason": "end_turn"})
    elif MODE == "grandchild-mcp":
        child = subprocess.Popen(
            [sys.executable, "-c", "import time; time.sleep(60)"],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        log("grandchild", pid=child.pid, pgid=current_pgrp())
        if mcp_servers:
            server = mcp_servers[0]
            env = os.environ.copy()
            for item in server.get("env", []):
                env[item["name"]] = item["value"]
            proc = subprocess.Popen(
                [server["command"]] + list(server.get("args", [])),
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                env=env,
            )
            log("mcp_spawn", pid=proc.pid, command=server["command"])
        send_chunk(session_id, "Hello ")
        send_chunk(session_id, "world")
        send_result(req_id, {"stopReason": "end_turn"})
    elif MODE == "grandchild":
        child = subprocess.Popen(
            [sys.executable, "-c", "import time; time.sleep(60)"],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        log("grandchild", pid=child.pid, pgid=current_pgrp())
        send_chunk(session_id, "Hello ")
        send_chunk(session_id, "world")
        send_result(req_id, {"stopReason": "end_turn"})
    else:
        send_chunk(session_id, "Hello ")
        send_chunk(session_id, "world")
        send_result(req_id, {"stopReason": "end_turn"})


if __name__ == "__main__":
    main()
