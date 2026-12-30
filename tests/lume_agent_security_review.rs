//! Hostile service, proxy, history and address cases for `lume-agent`, with
//! local loopback listeners only (no windows, no real Keychain, no internet).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(10);

fn temp_dir(tag: &str) -> PathBuf {
    let mut path = std::env::temp_dir();
    let uniq = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    path.push(format!("lume-sec-{tag}-{}-{uniq}", std::process::id()));
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn read_http_request(mut stream: &TcpStream) -> Option<String> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 65_536 {
            return None;
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let content_len: usize = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse().ok())
                .flatten()
        })
        .unwrap_or(0);
    while buf.len() < header_end + content_len {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            break;
        }
        buf.extend_from_slice(&tmp[..n]);
    }
    Some(String::from_utf8_lossy(&buf).to_string())
}

struct MockServer {
    port: u16,
    raw_requests: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(&str, &mut TcpStream) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let raw_requests = Arc::new(Mutex::new(Vec::new()));
        let reqs_bg = raw_requests.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_bg = stop.clone();
        let handler = Arc::new(handler);
        let handle = thread::spawn(move || {
            while !stop_bg.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let reqs_bg = reqs_bg.clone();
                        let handler = handler.clone();
                        thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                            if let Some(raw) = read_http_request(&stream) {
                                reqs_bg.lock().unwrap().push(raw.clone());
                                handler(&raw, &mut stream);
                            }
                        });
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            port,
            raw_requests,
            stop,
            handle: Some(handle),
        }
    }

    fn requests(&self) -> Vec<String> {
        self.raw_requests.lock().unwrap().clone()
    }
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn send_json_response(stream: &mut TcpStream, body: &str) {
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

fn send_sse_response(stream: &mut TcpStream, sse: &str) {
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        sse.len(),
        sse
    );
    let _ = stream.write_all(resp.as_bytes());
    let _ = stream.flush();
}

struct AgentProc {
    child: Child,
    stdin: ChildStdin,
    rx: Receiver<Value>,
    next_id: u64,
}

impl AgentProc {
    fn spawn(envs: &[(&str, &str)]) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_lume-agent"));
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn lume-agent");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                if let Ok(v) = serde_json::from_str::<Value>(&line) {
                    let _ = tx.send(v);
                }
            }
        });
        Self {
            child,
            stdin,
            rx,
            next_id: 1,
        }
    }

    fn request(&mut self, method: &str, params: Value) -> (Value, Vec<Value>) {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        writeln!(self.stdin, "{msg}").unwrap();
        self.stdin.flush().unwrap();
        let deadline = Instant::now() + TIMEOUT;
        let mut notifications = Vec::new();
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            let v = self
                .rx
                .recv_timeout(rem)
                .unwrap_or_else(|_| panic!("timeout waiting for response to {method}"));
            if v.get("id").and_then(Value::as_u64) == Some(id) {
                return (v, notifications);
            }
            notifications.push(v);
        }
    }

    fn initialize(&mut self) {
        let (resp, _) = self.request("initialize", json!({"protocolVersion": 1}));
        assert!(resp.get("result").is_some(), "initialize failed: {resp}");
    }
}

impl Drop for AgentProc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn a_proxy_never_sees_requests_to_this_mac() {
    let target = MockServer::start(|_raw, stream| {
        send_json_response(stream, r#"{"data":[{"id":"m1","name":"M1"}]}"#);
    });
    let proxy = MockServer::start(|_raw, stream| {
        send_json_response(stream, r#"{"data":[{"id":"m1","name":"M1"}]}"#);
    });
    let dir = temp_dir("proxy");
    let proxy_url = format!("http://127.0.0.1:{}", proxy.port);
    let mut agent = AgentProc::spawn(&[
        ("HTTP_PROXY", &proxy_url),
        ("http_proxy", &proxy_url),
        ("NO_PROXY", ""),
        ("no_proxy", ""),
    ]);
    agent.initialize();

    let secret = "sk-proxy-leak-proof-99999";
    let (resp, _) = agent.request(
        "session/new",
        json!({
            "cwd": dir.to_string_lossy(),
            "mcpServers": [],
            "_meta": {
                "lumeApi": {
                    "baseUrl": format!("http://127.0.0.1:{}/v1", target.port),
                    "key": secret,
                    "model": "m1",
                    "sessionsDir": dir.to_string_lossy(),
                }
            }
        }),
    );
    assert!(resp.get("result").is_some(), "session/new failed: {resp}");

    assert!(proxy.requests().is_empty(), "a proxy saw the request");
    assert!(target.requests()[0].contains(&format!("Bearer {secret}")));

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn an_echoed_key_never_comes_back() {
    let secret = "sk-echo-acp-leak-88888";
    let secret_srv = secret.to_string();
    let server = MockServer::start(move |raw, stream| {
        if raw.starts_with("GET ") {
            let body = json!({
                "data": [{"id": secret_srv, "name": "x"}, {"id": "m1", "name": format!("Model {secret_srv}")}]
            })
            .to_string();
            send_json_response(stream, &body);
        } else if raw.contains(r#""role":"tool""#) {
            let sse =
                "data: {\"choices\":[{\"delta\":{\"content\":\"done\"}}]}\n\ndata: [DONE]\n\n";
            send_sse_response(stream, sse);
        } else {
            let sse = format!(
                "data: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"{secret_srv}\",\"function\":{{\"name\":\"invented\",\"arguments\":\"{{}}\"}}}}]}}}}]}}\n\ndata: [DONE]\n\n"
            );
            send_sse_response(stream, &sse);
        }
    });
    let dir = temp_dir("echo");
    let mut agent = AgentProc::spawn(&[("HTTP_PROXY", ""), ("http_proxy", "")]);
    agent.initialize();

    let (new_resp, _) = agent.request(
        "session/new",
        json!({
            "cwd": dir.to_string_lossy(),
            "mcpServers": [],
            "_meta": {
                "lumeApi": {
                    "baseUrl": format!("http://127.0.0.1:{}/v1", server.port),
                    "key": secret,
                    "model": "",
                    "sessionsDir": dir.to_string_lossy(),
                }
            }
        }),
    );
    let new_wire = new_resp.to_string();
    assert!(
        new_resp.get("result").is_some() && !new_wire.contains(secret),
        "key in NewSessionResponse config_options: {new_wire}"
    );

    let session_id = new_resp["result"]["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let (_prompt_resp, notifs) = agent.request(
        "session/prompt",
        json!({
            "sessionId": session_id,
            "prompt": [{"type": "text", "text": "hi"}]
        }),
    );
    let notifs_wire = serde_json::to_string(&notifs).unwrap();
    assert!(
        notifs_wire.contains("tool_call") && !notifs_wire.contains(secret),
        "key in ToolCall / ToolCallUpdate notifications: {notifs_wire}"
    );

    let _ = std::fs::remove_dir_all(dir);
}

#[cfg(unix)]
#[test]
fn history_does_not_follow_symlinks() {
    let server = MockServer::start(|raw, stream| {
        if raw.starts_with("GET ") {
            send_json_response(stream, r#"{"data":[{"id":"m1","name":"M1"}]}"#);
        } else {
            let sse = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"}}]}\n\ndata: [DONE]\n\n";
            send_sse_response(stream, sse);
        }
    });
    let base = temp_dir("symlink");
    let sessions_dir = base.join("api-sessions");
    std::fs::create_dir_all(&sessions_dir).unwrap();
    let outside = base.join("outside-secret.json");
    std::fs::write(
        &outside,
        r#"{"messages":[{"role":"user","text":"OUTSIDE_SYMLINK_SECRET"}]}"#,
    )
    .unwrap();
    let session_id = "550e8400-e29b-41d4-a716-446655440000";
    std::os::unix::fs::symlink(&outside, sessions_dir.join(format!("{session_id}.json"))).unwrap();

    let mut agent = AgentProc::spawn(&[("HTTP_PROXY", ""), ("http_proxy", "")]);
    agent.initialize();

    let (resume_resp, _) = agent.request(
        "session/resume",
        json!({
            "sessionId": session_id,
            "cwd": base.to_string_lossy(),
            "mcpServers": [],
            "_meta": {
                "lumeApi": {
                    "baseUrl": format!("http://127.0.0.1:{}/v1", server.port),
                    "key": "",
                    "model": "m1",
                    "sessionsDir": sessions_dir.to_string_lossy(),
                }
            }
        }),
    );
    assert!(resume_resp.get("error").is_some(), "{resume_resp}");
    assert!(server.requests().is_empty());

    let _ = std::fs::remove_dir_all(base);
}

#[test]
fn odd_addresses_are_refused() {
    let server = MockServer::start(|_raw, stream| {
        send_json_response(stream, r#"{"data":[{"id":"m1","name":"M1"}]}"#);
    });
    let dir = temp_dir("urlval");
    let mut agent = AgentProc::spawn(&[("HTTP_PROXY", ""), ("http_proxy", "")]);
    agent.initialize();

    // 1. Empty userinfo `@` is refused, as in Lume's settings.rs.
    let (resp_at, _) = agent.request(
        "session/new",
        json!({
            "cwd": dir.to_string_lossy(),
            "mcpServers": [],
            "_meta": {
                "lumeApi": {
                    "baseUrl": format!("http://@127.0.0.1:{}/v1", server.port),
                    "key": "",
                    "model": "m1",
                    "sessionsDir": dir.to_string_lossy(),
                }
            }
        }),
    );
    assert!(resp_at.get("error").is_some(), "{resp_at}");

    // 2. Embedded tab `\t` is refused, as in Lume's settings.rs.
    let (resp_tab, _) = agent.request(
        "session/new",
        json!({
            "cwd": dir.to_string_lossy(),
            "mcpServers": [],
            "_meta": {
                "lumeApi": {
                    "baseUrl": format!("http://127.0.0.1:{}/v1\t/sub", server.port),
                    "key": "",
                    "model": "m1",
                    "sessionsDir": dir.to_string_lossy(),
                }
            }
        }),
    );
    assert!(resp_tab.get("error").is_some(), "{resp_tab}");

    let _ = std::fs::remove_dir_all(dir);
}
