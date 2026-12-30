//! Integration test: real `lume-mcp` binary against an in-test fake
//! host that ENFORCES one session per connection (second hello, or a
//! second connection claiming the same live session, is rejected),
//! speaking raw MCP JSON-RPC over stdio.

use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};
#[cfg(windows)]
use uds_windows::{UnixListener, UnixStream};

fn short_dir(tag: &str) -> PathBuf {
    let uniq = format!(
        "{}{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
            % 1_000_000
    );
    #[cfg(unix)]
    let base = PathBuf::from("/tmp");
    #[cfg(not(unix))]
    let base = std::env::temp_dir();
    let dir = base.join(format!("lbt-{tag}-{uniq}"));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Fake host: one session per connection, enforced. `create_tab`
/// mints ids from 100; snapshot of tab 42 sleeps 1.5 s ("slow").
type Recorded = std::sync::Arc<std::sync::Mutex<Vec<Value>>>;
type StreamRegistry = std::sync::Arc<std::sync::Mutex<Vec<UnixStream>>>;

fn spawn_fake_host(
    sock: PathBuf,
    expected_token: &str,
) -> std::sync::Arc<std::sync::Mutex<Vec<Value>>> {
    spawn_fake_host_inner(sock, expected_token, None).0
}

/// Same fake host, plus a registry of live accepted streams the test
/// can shut down to simulate socket close / token revocation.
fn spawn_fake_host_closable(sock: PathBuf, expected_token: &str) -> (Recorded, StreamRegistry) {
    let registry = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = spawn_fake_host_inner(sock, expected_token, Some(registry.clone())).0;
    (recorded, registry)
}

fn spawn_fake_host_inner(
    sock: PathBuf,
    expected_token: &str,
    registry: Option<StreamRegistry>,
) -> (Recorded, StreamRegistry) {
    let listener = UnixListener::bind(&sock).unwrap();
    let token = expected_token.to_string();
    let recorded = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded_outer = recorded.clone();
    let registry = registry.unwrap_or_default();
    let registry_outer = registry.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            if let Ok(shutdown_handle) = stream.try_clone() {
                registry_outer.lock().unwrap().push(shutdown_handle);
            }
            let token = token.clone();
            let recorded_outer = recorded_outer.clone();
            std::thread::spawn(move || -> Option<()> {
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let writer = std::sync::Arc::new(std::sync::Mutex::new(stream));
                let read_line = |reader: &mut BufReader<UnixStream>| -> Option<String> {
                    let mut line = String::new();
                    match reader.read_line(&mut line) {
                        Ok(0) | Err(_) => None,
                        Ok(_) => Some(line),
                    }
                };
                // Hello must come first, exactly once.
                let first = read_line(&mut reader)?;
                let hello: Value = serde_json::from_str(&first).ok()?;
                if hello
                    .get("hello")
                    .and_then(|h| h.get("token"))
                    .and_then(|t| t.as_str())
                    != Some(token.as_str())
                {
                    return None;
                }
                writeln!(
                    writer.lock().unwrap(),
                    "{}",
                    json!({"ok":true,"session":1,"kind":"launched"})
                )
                .ok()?;
                let created_next = std::sync::Arc::new(std::sync::Mutex::new(100u64));
                loop {
                    let line = read_line(&mut reader)?;
                    let req: Value = serde_json::from_str(&line).ok()?;
                    if req.get("hello").is_some() {
                        writeln!(
                            writer.lock().unwrap(),
                            "{}",
                            json!({"id":req.get("id").cloned().unwrap_or(Value::Null),
                                   "error":{"code":"already_helloed","message":"second hello rejected"}})
                        )
                        .ok()?;
                        return None; // drop: one session per connection
                    }
                    // One worker per call: slow+fast overlap, like the real bridge.
                    let writer2 = writer.clone();
                    let created2 = created_next.clone();
                    let recorded2 = recorded_outer.clone();
                    std::thread::spawn(move || {
                        let id = req.get("id").cloned().unwrap_or(Value::Null);
                        let tool = req
                            .get("tool")
                            .and_then(|t| t.as_str())
                            .unwrap_or("")
                            .to_string();
                        let args = req.get("args").cloned().unwrap_or(json!({}));
                        recorded2
                            .lock()
                            .unwrap()
                            .push(json!({"tool": tool, "args": args}));
                        let mut w = writer2.lock().unwrap();
                        let reply = match tool.as_str() {
                            "list_tabs" => {
                                json!({"id":id,"result":{"untrusted_page_data":true,"value":{"tabs":[{"id":7,"owner":"user","sleeping":false,"title":"Example","url":"https://example.com/"}]}}})
                            }
                            "create_tab" => {
                                let mut n = created2.lock().unwrap();
                                let v = *n;
                                *n += 1;
                                json!({"id":id,"result":{"untrusted_page_data":true,"value":{"tab":v}}})
                            }
                            "snapshot" => {
                                let tab = args.get("tab").and_then(|t| t.as_u64()).unwrap_or(0);
                                drop(w);
                                if tab == 42 {
                                    std::thread::sleep(Duration::from_millis(1500));
                                }
                                w = writer2.lock().unwrap();
                                if tab == 999 {
                                    json!({"id":id,"error":{"code":"stale_ref","message":"stale ref"}})
                                } else {
                                    json!({"id":id,"result":{"untrusted_page_data":true,"value":{"tab":tab,"nodes":[],"truncated":null,"unseen":[]}}})
                                }
                            }
                            _ if tool == "evaluate" => {
                                json!({"id":id,"error":{"code":"unknown_tool","message":"no evaluate tool"}})
                            }
                            _ => {
                                json!({"id":id,"result":{"untrusted_page_data":true,"value":{"tool":tool,"args":args}}})
                            }
                        };
                        let _ = writeln!(w, "{reply}");
                        let _ = w.flush();
                    });
                }
            });
        }
    });
    (recorded, registry)
}

struct McpClient {
    child: Child,
    stdin: Option<std::process::ChildStdin>,
    lines: std::sync::mpsc::Receiver<String>,
}

impl McpClient {
    fn spawn(sock: &PathBuf, token: &str) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_lume-mcp"))
            .env("LUME_BRIDGE_SOCK", sock)
            .env("LUME_BRIDGE_TOKEN", token)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        let _ = tx.send(line.trim().to_string());
                    }
                }
            }
        });
        Self {
            child,
            stdin: Some(stdin),
            lines: rx,
        }
    }

    fn send(&mut self, v: Value) {
        let stdin = self.stdin.as_mut().expect("stdin already closed");
        writeln!(stdin, "{v}").unwrap();
        stdin.flush().unwrap();
    }

    fn close_stdin(&mut self) {
        drop(self.stdin.take());
    }

    /// Poll try_wait until exit or the deadline; returns the status.
    fn wait_exit(&mut self, timeout: Duration) -> Option<std::process::ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => return Some(status),
                Ok(None) => {
                    if Instant::now() >= deadline {
                        return None;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => return None,
            }
        }
    }

    /// Drain any stdout lines until the reader thread ends (bounded).
    fn drain_lines(&self, timeout: Duration) -> Vec<String> {
        let mut lines = Vec::new();
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break;
            }
            match self.lines.recv_timeout(remaining) {
                Ok(line) => lines.push(line),
                Err(_) => break,
            }
        }
        lines
    }

    fn recv(&self) -> Value {
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(10))
            .expect("timed out waiting for lume-mcp reply");
        serde_json::from_str(&line).unwrap_or_else(|_| panic!("bad JSON from lume-mcp: {line}"))
    }

    fn request(&mut self, id: u64, method: &str, params: Value) -> Value {
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
        self.recv()
    }

    fn call_tool(&mut self, id: u64, name: &str, arguments: Value) -> Value {
        self.request(
            id,
            "tools/call",
            json!({"name": name, "arguments": arguments}),
        )
    }

    fn tool_text(reply: &Value) -> String {
        reply["result"]["content"][0]["text"]
            .as_str()
            .expect("tool result text")
            .to_string()
    }

    fn shutdown(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn stdio_roundtrip_list_create_snapshot_and_concurrency() {
    let dir = short_dir("host");
    let sock = dir.join("b.sock");
    let recorded = spawn_fake_host(sock.clone(), "test-token");
    let mut client = McpClient::spawn(&sock, "test-token");

    let init = client.request(
        1,
        "initialize",
        json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "bridge-stdio-test", "version": "0"}
        }),
    );
    assert!(init.get("result").is_some(), "initialize failed: {init}");
    client.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));

    let tools = client.request(2, "tools/list", json!({}));
    let names: Vec<&str> = tools["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    let mut sorted = names.clone();
    sorted.sort_unstable();
    assert_eq!(
        sorted,
        vec![
            "back",
            "click",
            "close_tab",
            "create_tab",
            "extract",
            "forward",
            "list_tabs",
            "navigate",
            "scroll",
            "select_tab",
            "snapshot",
            "type",
            "wait"
        ]
    );
    assert_eq!(names.len(), 13);
    assert!(!names.contains(&"evaluate"), "no evaluate tool: {names:?}");

    let listed = client.call_tool(3, "list_tabs", json!({}));
    let listed_text = McpClient::tool_text(&listed);
    assert!(
        listed_text.contains("\"untrusted_page_data\":true"),
        "{listed_text}"
    );
    assert!(listed_text.contains("example.com"), "{listed_text}");

    let created = client.call_tool(4, "create_tab", json!({}));
    let created_text = McpClient::tool_text(&created);
    let created_v: Value = serde_json::from_str(&created_text).unwrap();
    let new_tab = created_v["result"]["value"]["tab"]
        .as_u64()
        .expect("created tab id");

    let snapped = client.call_tool(5, "snapshot", json!({"tab": new_tab}));
    let snapped_text = McpClient::tool_text(&snapped);
    assert!(
        snapped_text.contains(&format!("\"tab\":{new_tab}")),
        "{snapped_text}"
    );

    // Remaining tools round-trip with mapped args to the fake driver.
    for (id, tool, args) in [
        (10u64, "select_tab", json!({"tab": new_tab})),
        (11, "click", json!({"ref": "e1", "trusted": true})),
        (12, "type", json!({"ref": "e2", "text": "hello"})),
        (13, "navigate", json!({"url": "https://example.com/"})),
        (14, "back", json!({})),
        (15, "forward", json!({})),
        (
            16,
            "wait",
            json!({"condition": {"kind": "text_present", "value": "x"}, "timeout_ms": 500}),
        ),
        (
            17,
            "scroll",
            json!({"target": {"page": {"dx": 0, "dy": 10}}}),
        ),
        (18, "extract", json!({"max_chars": 50})),
        (19, "close_tab", json!({"tab": new_tab})),
    ] {
        let reply = client.call_tool(id, tool, args);
        let text = McpClient::tool_text(&reply);
        let v: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(v["result"]["value"]["tool"], tool, "{tool}: {text}");
    }
    {
        let seen = recorded.lock().unwrap();
        let find = |tool: &str| {
            seen.iter()
                .find(|r| r["tool"] == tool)
                .unwrap_or_else(|| panic!("{tool} not forwarded: {seen:?}"))
                .clone()
        };
        assert_eq!(find("click")["args"]["ref"], "e1");
        assert_eq!(find("click")["args"]["trusted"], true);
        assert_eq!(find("type")["args"]["text"], "hello");
        assert_eq!(find("navigate")["args"]["url"], "https://example.com/");
        assert_eq!(find("wait")["args"]["condition"]["kind"], "text_present");
        assert_eq!(find("wait")["args"]["timeout_ms"], 500);
        assert_eq!(find("scroll")["args"]["target"]["page"]["dy"], 10);
        assert_eq!(find("extract")["args"]["max_chars"], 50);
        assert_eq!(find("select_tab")["args"]["tab"], new_tab);
    }
    // Bridge error surfaces as isError text carrying the typed code.
    let stale = client.call_tool(20, "snapshot", json!({"tab": 999}));
    assert_eq!(stale["result"]["isError"], true, "{stale}");
    let stale_text = McpClient::tool_text(&stale);
    assert!(stale_text.contains("\"stale_ref\""), "{stale_text}");
    assert!(
        stale_text.contains("\"untrusted_page_data\":true"),
        "{stale_text}"
    );

    // Concurrent slow (tab 42, 1.5 s host delay) + fast list: the fast
    // reply must arrive first and total time must stay near the slow
    // leg alone (proof of overlap/demultiplexing, not serialization).
    let t0 = Instant::now();
    client.send(json!({"jsonrpc":"2.0","id":6,"method":"tools/call",
        "params":{"name":"snapshot","arguments":{"tab":42}}}));
    client.send(json!({"jsonrpc":"2.0","id":7,"method":"tools/call",
        "params":{"name":"list_tabs","arguments":{}}}));
    let first = client.recv();
    let second = client.recv();
    let elapsed = t0.elapsed();
    assert_eq!(first["id"], 7, "fast reply first: {first} then {second}");
    assert_eq!(second["id"], 6);
    assert!(
        elapsed < Duration::from_millis(2400),
        "calls serialized: {elapsed:?}"
    );

    client.shutdown();
}

#[test]
fn no_env_no_external_json_exits_nonzero_with_clear_message() {
    let dir = short_dir("empty");
    let child = Command::new(env!("CARGO_BIN_EXE_lume-mcp"))
        .env("TMPDIR", &dir)
        .env("LOCALAPPDATA", &dir)
        .env_remove("LUME_BRIDGE_SOCK")
        .env_remove("LUME_BRIDGE_TOKEN")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let started = Instant::now();
    let out = wait_child(child, Duration::from_secs(10));
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(!out.status.success(), "must exit non-zero");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("Lume external access is off"),
        "stderr must say external access is off: {stderr}"
    );
    assert!(
        out.stdout.is_empty(),
        "nothing on stdout beyond protocol: {:?}",
        out.stdout
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn discovers_external_json_from_shared_runtime_dir() {
    let base = short_dir("disc");
    #[cfg(unix)]
    let runtime_dir = {
        let uid = unsafe { libc::getuid() };
        base.join(format!("lume-bridge-{uid}"))
    };
    #[cfg(windows)]
    let runtime_dir = base.join("lume");
    std::fs::create_dir_all(&runtime_dir).unwrap();
    let sock = runtime_dir.join("bridge.sock");
    let _recorded = spawn_fake_host(sock.clone(), "disc-token");
    std::fs::write(
        runtime_dir.join("external.json"),
        json!({
            "socket": sock.to_string_lossy(),
            "token": "disc-token",
        })
        .to_string(),
    )
    .unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_lume-mcp"))
        .env("TMPDIR", &base)
        .env("LOCALAPPDATA", &base)
        .env_remove("LUME_BRIDGE_SOCK")
        .env_remove("LUME_BRIDGE_TOKEN")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let _ = tx.send(line.trim().to_string());
                }
            }
        }
    });
    let mut client = McpClient {
        child,
        stdin: Some(stdin),
        lines: rx,
    };
    let init = client.request(
        1,
        "initialize",
        json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "shared-dir-test", "version": "0"}
        }),
    );
    assert!(init.get("result").is_some(), "initialize failed: {init}");
    client.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    let listed = client.call_tool(2, "list_tabs", json!({}));
    assert!(McpClient::tool_text(&listed).contains("example.com"));
    client.shutdown();
    let _ = std::fs::remove_dir_all(&base);
}

#[derive(Clone, Copy, Debug)]
enum ExitTrigger {
    StdinClose,
    SocketClose,
    /// Fake host closes the connection on revoke, mirroring the real
    /// bridge (revoke_conversation closes launched connections).
    Revoke,
}

fn exit_case(trigger: ExitTrigger, mid_call: bool) {
    let tag = match trigger {
        ExitTrigger::StdinClose => "stdin",
        ExitTrigger::SocketClose => "sock",
        ExitTrigger::Revoke => "revoke",
    };
    let dir = short_dir(&format!(
        "exit-{tag}-{}",
        if mid_call { "mid" } else { "idle" }
    ));
    let sock = dir.join("b.sock");
    let (recorded, registry) = spawn_fake_host_closable(sock.clone(), "test-token");
    let mut client = McpClient::spawn(&sock, "test-token");
    let init = client.request(
        1,
        "initialize",
        json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "exit-test", "version": "0"}
        }),
    );
    assert!(init.get("result").is_some(), "initialize failed: {init}");
    client.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}));

    if mid_call {
        // Slow host reply (snapshot tab 42, 1.5 s): the call is in
        // flight at the bridge when the trigger fires.
        client.send(json!({"jsonrpc":"2.0","id":9,"method":"tools/call",
            "params":{"name":"snapshot","arguments":{"tab":42}}}));
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let seen = recorded
                .lock()
                .unwrap()
                .iter()
                .any(|r| r["tool"] == "snapshot");
            if seen {
                break;
            }
            assert!(Instant::now() < deadline, "slow call never reached host");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    match trigger {
        ExitTrigger::StdinClose => client.close_stdin(),
        ExitTrigger::SocketClose | ExitTrigger::Revoke => {
            for stream in registry.lock().unwrap().iter() {
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
        }
    }

    let status = client.wait_exit(Duration::from_secs(1));
    assert!(
        status.is_some(),
        "lume-mcp survived past 1 s ({trigger:?}, mid_call={mid_call})"
    );
    if mid_call {
        // The still-running call must never deliver its real result
        // late (a synthetic bridge_closed error inside the grace is
        // fine; the success payload carries "nodes").
        let lines = client.drain_lines(Duration::from_secs(2));
        assert!(
            !lines.iter().any(|l| l.contains("\"nodes\"")),
            "late result delivered after exit trigger: {lines:?}"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn stdin_close_idle_exits_within_1s() {
    exit_case(ExitTrigger::StdinClose, false);
}

#[test]
fn stdin_close_mid_call_exits_within_1s() {
    exit_case(ExitTrigger::StdinClose, true);
}

#[test]
fn socket_close_idle_exits_within_1s() {
    exit_case(ExitTrigger::SocketClose, false);
}

#[test]
fn socket_close_mid_call_exits_within_1s() {
    exit_case(ExitTrigger::SocketClose, true);
}

#[test]
fn token_revocation_idle_exits_within_1s() {
    exit_case(ExitTrigger::Revoke, false);
}

#[test]
fn token_revocation_mid_call_exits_within_1s() {
    exit_case(ExitTrigger::Revoke, true);
}

fn wait_child(child: Child, timeout: Duration) -> std::process::Output {
    // wait_with_output in a thread; recv_timeout bounds the wait.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    rx.recv_timeout(timeout)
        .expect("lume-mcp did not exit in time")
        .unwrap()
}
