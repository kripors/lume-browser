#!/usr/bin/env python3
"""Remote-controlled fake ACP agent for Windows live smoke testing.

Plain Python 3 stdlib only; works on Windows and POSIX (uses a background
reader thread for stdin instead of POSIX-only select()).

Environment:
  FAKE_REMOTE  Base path prefix for control files:
                 <base>.cmd  JSON lines appended by smoke.py (MCP requests or {"end": true})
                 <base>.res  JSON lines written from lume-mcp stdout
                 <base>.turn appended with a line each time session/prompt starts
                 <base>.log  JSON lines debug log
"""

import json
import os
import queue
import subprocess
import sys
import threading
import time

BASE = os.environ.get("FAKE_REMOTE", "")
CMD_PATH = BASE + ".cmd"
RES_PATH = BASE + ".res"
TURN_PATH = BASE + ".turn"
LOG_PATH = BASE + ".log"

_STDIN_Q = queue.Queue()
_MCP = {"proc": None, "pos": 0}
_MCP_SERVERS = []


def log(event, **fields):
    if not BASE:
        return
    rec = {"event": event, "ts": time.time()}
    rec.update(fields)
    with open(LOG_PATH, "a", encoding="utf-8") as f:
        f.write(json.dumps(rec, ensure_ascii=False) + "\n")
        f.flush()


def send(msg):
    sys.stdout.write(json.dumps(msg, ensure_ascii=False) + "\n")
    sys.stdout.flush()


def send_result(req_id, result):
    send({"jsonrpc": "2.0", "id": req_id, "result": result})


def send_error(req_id, code, message):
    send({"jsonrpc": "2.0", "id": req_id, "error": {"code": code, "message": message}})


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


def _stdin_reader():
    try:
        for line in sys.stdin:
            _STDIN_Q.put(line)
    finally:
        _STDIN_Q.put(None)


def read_msg(timeout=None):
    try:
        line = _STDIN_Q.get(timeout=timeout)
    except queue.Empty:
        return "TIMEOUT"
    if line is None:
        return None
    line = line.strip()
    if not line:
        return read_msg(timeout=timeout)
    try:
        return json.loads(line)
    except Exception:
        return "INVALID"


def ensure_mcp():
    if _MCP["proc"] is not None:
        return
    if not _MCP_SERVERS:
        raise RuntimeError("no mcpServers passed in session/new")
    server = _MCP_SERVERS[0]
    env = os.environ.copy()
    for item in server.get("env", []):
        env[item["name"]] = item["value"]
    cmd = [server["command"]] + list(server.get("args", []))
    proc = subprocess.Popen(
        cmd,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        env=env,
        text=True,
        encoding="utf-8",
        bufsize=1,
    )
    _MCP["proc"] = proc
    log("mcp_spawn", pid=proc.pid, cmd=cmd)

    def _write(obj):
        proc.stdin.write(json.dumps(obj, ensure_ascii=False) + "\n")
        proc.stdin.flush()

    _write(
        {
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": "2025-06-18",
                "capabilities": {},
                "clientInfo": {"name": "win-smoke", "version": "0.1"},
            },
        }
    )
    _write({"jsonrpc": "2.0", "method": "notifications/initialized"})

    def _pump_res():
        try:
            for line in proc.stdout:
                with open(RES_PATH, "a", encoding="utf-8") as f:
                    f.write(line)
                    f.flush()
        except Exception as exc:
            log("mcp_stdout_err", error=repr(exc))

    threading.Thread(target=_pump_res, daemon=True).start()


def remote_loop(session_id, req_id):
    ensure_mcp()
    with open(TURN_PATH, "a", encoding="utf-8") as f:
        f.write("turn\n")
        f.flush()
    log("turn_start", req_id=req_id, session_id=session_id)

    while True:
        # Check for stdin EOF or session/cancel without blocking long.
        msg = read_msg(timeout=0.05)
        if msg is None:
            log("stdin_eof")
            return
        if isinstance(msg, dict) and msg.get("method") == "session/cancel":
            log("turn_cancelled", req_id=req_id)
            send_result(req_id, {"stopReason": "cancelled"})
            return

        # Read newly appended commands from smoke.py.
        try:
            with open(CMD_PATH, "r", encoding="utf-8") as f:
                data = f.read()
        except FileNotFoundError:
            continue

        pos = _MCP["pos"]
        if len(data) <= pos:
            continue
        chunk = data[pos:]
        # Only consume complete lines.
        if not chunk.endswith("\n"):
            last_nl = chunk.rfind("\n")
            if last_nl < 0:
                continue
            chunk = chunk[: last_nl + 1]
        _MCP["pos"] = pos + len(chunk)

        for line in chunk.splitlines():
            line = line.strip()
            if not line:
                continue
            cmd = json.loads(line)
            if cmd.get("end"):
                log("turn_end", req_id=req_id)
                send_chunk(session_id, "done")
                send_result(req_id, {"stopReason": "end_turn"})
                return
            proc = _MCP["proc"]
            proc.stdin.write(json.dumps(cmd, ensure_ascii=False) + "\n")
            proc.stdin.flush()
            log("mcp_send", id=cmd.get("id"), method=cmd.get("method"))


def main():
    global _MCP_SERVERS
    log("start", pid=os.getpid(), cwd=os.getcwd())
    threading.Thread(target=_stdin_reader, daemon=True).start()
    session_id = "smoke-sess-1"
    while True:
        msg = read_msg(timeout=None)
        if msg is None:
            break
        if not isinstance(msg, dict):
            continue
        method = msg.get("method")
        req_id = msg.get("id")
        params = msg.get("params") or {}
        if method == "initialize":
            send_result(
                req_id,
                {
                    "protocolVersion": params.get("protocolVersion", 1),
                    "agentCapabilities": {},
                    "agentInfo": {"name": "win-smoke", "version": "0.1"},
                },
            )
        elif method == "session/new":
            _MCP_SERVERS = params.get("mcpServers") or []
            log("session_new", servers=len(_MCP_SERVERS))
            send_result(req_id, {"sessionId": session_id})
        elif method == "session/prompt":
            remote_loop(params.get("sessionId") or session_id, req_id)
        elif method == "session/cancel":
            log("cancel_outside_turn")
        elif req_id is not None:
            send_error(req_id, -32601, "method not found")

    proc = _MCP["proc"]
    if proc is not None:
        try:
            proc.stdin.close()
            proc.terminate()
        except Exception:
            pass


if __name__ == "__main__":
    main()
