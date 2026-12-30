//! Integration tests for lume-agent against local fake HTTP and MCP servers.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const TIMEOUT: Duration = Duration::from_secs(15);

fn temp_dir(tag: &str) -> PathBuf {
    let mut path = std::env::temp_dir();
    let uniq = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    path.push(format!("lume-agent-{tag}-{}-{uniq}", std::process::id()));
    std::fs::create_dir_all(&path).unwrap();
    path
}

// ---------------- fake HTTP ----------------

#[derive(Clone, Debug)]
struct RecordedRequest {
    method: String,
    path: String,
    headers: HashMap<String, String>,
    body: String,
}

impl RecordedRequest {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).map(|s| s.as_str())
    }
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap()
    }
}

struct HttpServer {
    port: u16,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl HttpServer {
    fn start<F>(handler: F) -> Self
    where
        F: Fn(RecordedRequest, usize, TcpStream) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        listener.set_nonblocking(true).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let requests_thread = requests.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let handler = Arc::new(handler);
        let handle = thread::spawn(move || {
            while !stop_thread.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let requests = requests_thread.clone();
                        let handler = handler.clone();
                        thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                            let Some(req) = read_request(&stream) else {
                                return;
                            };
                            let idx = {
                                let mut list = requests.lock().unwrap();
                                list.push(req.clone());
                                list.len() - 1
                            };
                            handler(req, idx, stream);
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
            requests,
            stop,
            handle: Some(handle),
        }
    }

    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}/v1", self.port)
    }

    fn requests_for(&self, suffix: &str) -> Vec<RecordedRequest> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r.path.ends_with(suffix))
            .cloned()
            .collect()
    }
}

impl Drop for HttpServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(format!("127.0.0.1:{}", self.port));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn read_request(stream: &TcpStream) -> Option<RecordedRequest> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut first = String::new();
    if reader.read_line(&mut first).ok()? == 0 {
        return None;
    }
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut headers = HashMap::new();
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let len = headers
        .get("content-length")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0u8; len];
    if len > 0 {
        reader.read_exact(&mut body).ok()?;
    }
    Some(RecordedRequest {
        method,
        path,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    })
}

#[derive(Clone)]
enum Reply {
    Json { status: u16, body: String },
    Sse { body: String, bytewise: bool },
    SlowSse { first: String, sleep_ms: u64 },
    Redirect { location: String },
}

impl Reply {
    fn json(status: u16, value: Value) -> Self {
        Self::Json {
            status,
            body: value.to_string(),
        }
    }

    fn send(self, mut stream: TcpStream) {
        match self {
            Self::Json { status, body } => {
                let reason = match status {
                    200 => "OK",
                    400 => "Bad Request",
                    401 => "Unauthorized",
                    404 => "Not Found",
                    429 => "Too Many Requests",
                    500 => "Internal Server Error",
                    _ => "Status",
                };
                let head = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body.as_bytes());
                let _ = stream.flush();
            }
            Self::Sse { body, bytewise } => {
                let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(head.as_bytes());
                if bytewise {
                    let _ = stream.set_nodelay(true);
                    for byte in body.bytes() {
                        if stream.write_all(&[byte]).is_err() {
                            return;
                        }
                        let _ = stream.flush();
                        thread::sleep(Duration::from_millis(1));
                    }
                } else {
                    let _ = stream.write_all(body.as_bytes());
                    let _ = stream.flush();
                }
            }
            Self::SlowSse { first, sleep_ms } => {
                let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(first.as_bytes());
                let _ = stream.flush();
                thread::sleep(Duration::from_millis(sleep_ms));
            }
            Self::Redirect { location } => {
                let head = format!(
                    "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.flush();
            }
        }
    }
}

struct OpenAiMock {
    server: HttpServer,
}

impl OpenAiMock {
    fn start(models: Vec<Reply>, chat: Vec<Reply>) -> Self {
        let chat = Arc::new(Mutex::new(VecDeque::from(chat)));
        let models = Arc::new(Mutex::new(VecDeque::from(models)));
        let chat_handler = chat.clone();
        let models_handler = models.clone();
        let server = HttpServer::start(move |req, _idx, stream| {
            let reply = if req.path.ends_with("/models") {
                models_handler
                    .lock()
                    .unwrap()
                    .pop_front()
                    .unwrap_or_else(|| {
                        Reply::json(500, json!({"error":{"message":"no models script"}}))
                    })
            } else if req.path.ends_with("/chat/completions") {
                chat_handler.lock().unwrap().pop_front().unwrap_or_else(|| {
                    Reply::json(500, json!({"error":{"message":"no chat script"}}))
                })
            } else {
                Reply::json(404, json!({"error":{"message":"not found"}}))
            };
            reply.send(stream);
        });
        Self { server }
    }
}

fn models_ok(entries: Value) -> Reply {
    Reply::json(200, json!({"data": entries}))
}

fn default_models() -> Reply {
    models_ok(json!([{"id":"test-model","name":"Test Model","type":"chat"}]))
}

fn sse(events: &[Value], done: bool) -> String {
    let mut out = String::new();
    for event in events {
        out.push_str("data: ");
        out.push_str(&event.to_string());
        out.push_str("\n\n");
    }
    if done {
        out.push_str("data: [DONE]\n\n");
    }
    out
}

fn text_chunk(text: &str) -> Value {
    json!({"choices":[{"delta":{"content": text}}]})
}

fn tool_chunk(index: u64, id: &str, name: &str, args: &str) -> Value {
    json!({"choices":[{"delta":{"tool_calls":[{"index":index,"id":id,"type":"function","function":{"name":name,"arguments":args}}]}}]})
}

// ---------------- fake MCP ----------------

fn fake_mcp_script(dir: &Path) -> PathBuf {
    let path = dir.join("fake_mcp.py");
    let script = r#"#!/usr/bin/env python3
import json, os, sys, time

log_path = os.environ.get("FAKE_MCP_LOG")
release = os.environ.get("FAKE_MCP_RELEASE")
instructions = os.environ.get("FAKE_MCP_INSTRUCTIONS", "")

def log(**fields):
    if not log_path:
        return
    with open(log_path, "a", encoding="utf-8") as f:
        f.write(json.dumps(fields, ensure_ascii=False) + "\n")
        f.flush()

def send(obj):
    sys.stdout.write(json.dumps(obj, ensure_ascii=False) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    try:
        msg = json.loads(line)
    except Exception:
        continue
    method = msg.get("method")
    req_id = msg.get("id")
    params = msg.get("params") or {}
    if req_id is None:
        continue
    if method == "initialize":
        log(event="initialize", probe_env=os.environ.get("FAKE_MCP_PROBE_ENV"), instructions=instructions)
        send({"jsonrpc":"2.0","id":req_id,"result":{
            "protocolVersion": params.get("protocolVersion", "2025-11-25"),
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "fake-mcp", "version": "0.1.0"},
            "instructions": instructions,
        }})
    elif method == "tools/list":
        log(event="tools/list")
        send({"jsonrpc":"2.0","id":req_id,"result":{"tools":[
            {"name":"snapshot","description":"Take a snapshot","inputSchema":{"type":"object","properties":{"tab":{"type":"number"}}}},
            {"name":"image_tool","description":"Return an image","inputSchema":{"type":"object","properties":{}}},
            {"name":"slow_tool","description":"Wait","inputSchema":{"type":"object","properties":{}}}
        ]}})
    elif method == "tools/call":
        name = params.get("name")
        args = params.get("arguments") or {}
        log(event="call", name=name, args=args)
        if name == "snapshot":
            text = json.dumps({"tab": args.get("tab", 1), "nodes": [{"ref": "e1", "role": "button", "name": "Go"}]})
            send({"jsonrpc":"2.0","id":req_id,"result":{"content":[{"type":"text","text":text}],"isError":False}})
        elif name == "image_tool":
            send({"jsonrpc":"2.0","id":req_id,"result":{"content":[{"type":"image","data":"QUFBQQ==","mimeType":"image/png"}],"isError":False}})
        elif name == "slow_tool":
            deadline = time.time() + 5
            while release and not os.path.exists(release) and time.time() < deadline:
                time.sleep(0.02)
            if not release:
                time.sleep(2)
            send({"jsonrpc":"2.0","id":req_id,"result":{"content":[{"type":"text","text":"slow done"}],"isError":False}})
        else:
            send({"jsonrpc":"2.0","id":req_id,"result":{"content":[{"type":"text","text":"unknown"}],"isError":True}})
    else:
        send({"jsonrpc":"2.0","id":req_id,"result":{}})
"#;
    std::fs::write(&path, script).unwrap();
    path
}

fn mcp_servers(dir: &Path, instructions: &str, log: &Path, release: Option<&Path>) -> Value {
    let script = fake_mcp_script(dir);
    let mut env = vec![
        json!({"name":"FAKE_MCP_INSTRUCTIONS","value":instructions}),
        json!({"name":"FAKE_MCP_LOG","value":log.to_string_lossy()}),
        json!({"name":"FAKE_MCP_PROBE_ENV","value":"probe-value"}),
    ];
    if let Some(release) = release {
        env.push(json!({"name":"FAKE_MCP_RELEASE","value":release.to_string_lossy()}));
    }
    #[cfg(windows)]
    let python = "python";
    #[cfg(not(windows))]
    let python = "python3";
    json!([{
        "name":"lume",
        "command":python,
        "args":[script.to_string_lossy()],
        "env": env,
    }])
}

fn log_events(path: &Path) -> Vec<Value> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    raw.lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

// ---------------- ACP agent process ----------------

struct AgentProcess {
    child: Child,
    stdin: Option<ChildStdin>,
    rx: Receiver<String>,
    raw: Arc<Mutex<Vec<String>>>,
    next_id: u64,
    pending: Vec<Value>,
}

impl AgentProcess {
    fn spawn() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_lume-agent"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        let raw = Arc::new(Mutex::new(Vec::new()));
        let raw_thread = raw.clone();
        thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                if line.trim().is_empty() {
                    continue;
                }
                raw_thread.lock().unwrap().push(line.clone());
                let _ = tx.send(line);
            }
        });
        Self {
            child,
            stdin: Some(stdin),
            rx,
            raw,
            next_id: 1,
            pending: Vec::new(),
        }
    }

    fn send(&mut self, msg: Value) {
        let line = msg.to_string();
        let stdin = self.stdin.as_mut().expect("agent closed");
        writeln!(stdin, "{line}").unwrap();
        stdin.flush().unwrap();
    }

    fn request(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
        id
    }

    fn notification(&mut self, method: &str, params: Value) {
        self.send(json!({"jsonrpc":"2.0","method":method,"params":params}));
    }

    fn recv(&mut self, timeout: Duration) -> Option<Value> {
        if !self.pending.is_empty() {
            return Some(self.pending.remove(0));
        }
        let line = self.rx.recv_timeout(timeout).ok()?;
        Some(serde_json::from_str(&line).unwrap_or_else(|_| panic!("bad JSON from agent: {line}")))
    }

    fn wait_for(&mut self, id: u64, timeout: Duration) -> (Value, Vec<Value>) {
        let deadline = Instant::now() + timeout;
        let mut other = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let Some(msg) = self.recv(remaining) else {
                panic!("timed out waiting for response id {id}; got {other:?}");
            };
            if msg.get("id").and_then(|v| v.as_u64()) == Some(id)
                && (msg.get("result").is_some() || msg.get("error").is_some())
            {
                return (msg, other);
            }
            other.push(msg);
        }
    }

    fn wait_response(&mut self, id: u64) -> Value {
        self.wait_for(id, TIMEOUT).0
    }

    fn initialize(&mut self) {
        let id = self.request(
            "initialize",
            json!({"protocolVersion":1,"clientCapabilities":{},"clientInfo":{"name":"test","version":"0"}}),
        );
        let resp = self.wait_response(id);
        let caps = resp["result"]["agentCapabilities"]["sessionCapabilities"].clone();
        assert!(
            caps.get("resume").is_some(),
            "resume capability missing: {resp}"
        );
    }

    fn lume_api(&self, base_url: &str, key: &str, model: &str, sessions: &Path) -> Value {
        json!({"lumeApi":{
            "baseUrl": base_url,
            "key": key,
            "model": model,
            "sessionsDir": sessions.to_string_lossy(),
        }})
    }

    fn new_session(
        &mut self,
        base_url: &str,
        key: &str,
        model: &str,
        sessions: &Path,
        cwd: &Path,
        servers: Value,
    ) -> (u64, Value) {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({
            "jsonrpc":"2.0","id":id,"method":"session/new","params":{
                "cwd": cwd.to_string_lossy(),
                "mcpServers": servers,
                "_meta": self.lume_api(base_url, key, model, sessions),
            }
        }));
        (id, self.wait_response(id))
    }

    #[allow(clippy::too_many_arguments)]
    fn resume_session(
        &mut self,
        session_id: &str,
        base_url: &str,
        key: &str,
        model: &str,
        sessions: &Path,
        cwd: &Path,
        servers: Value,
    ) -> (u64, Value) {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({
            "jsonrpc":"2.0","id":id,"method":"session/resume","params":{
                "sessionId": session_id,
                "cwd": cwd.to_string_lossy(),
                "mcpServers": servers,
                "_meta": self.lume_api(base_url, key, model, sessions),
            }
        }));
        (id, self.wait_response(id))
    }

    fn start_prompt(&mut self, session_id: &str, text: &str) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({
            "jsonrpc":"2.0","id":id,"method":"session/prompt","params":{
                "sessionId": session_id,
                "prompt": [{"type":"text","text": text}],
            }
        }));
        id
    }

    fn prompt(&mut self, session_id: &str, text: &str) -> (Value, Vec<Value>) {
        let id = self.start_prompt(session_id, text);
        self.wait_for(id, TIMEOUT)
    }

    fn cancel(&mut self, session_id: &str) {
        self.notification("session/cancel", json!({"sessionId": session_id}));
    }

    fn set_model(&mut self, session_id: &str, value: &str) -> Value {
        let id = self.request(
            "session/set_config_option",
            json!({"sessionId": session_id, "configId": "model", "value": value}),
        );
        self.wait_response(id)
    }

    fn raw_lines(&self) -> Vec<String> {
        self.raw.lock().unwrap().clone()
    }

    fn close(mut self) {
        drop(self.stdin.take());
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            if Instant::now() >= deadline {
                let _ = self.child.kill();
                let _ = self.child.wait();
                return;
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for AgentProcess {
    fn drop(&mut self) {
        if let Ok(None) = self.child.try_wait() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn session_id_from(resp: &Value) -> String {
    assert!(resp.get("result").is_some(), "session failed: {resp}");
    resp["result"]["sessionId"].as_str().unwrap().to_string()
}

fn update_texts(msgs: &[Value]) -> String {
    let mut out = String::new();
    for msg in msgs {
        if msg.get("method").and_then(|v| v.as_str()) == Some("session/update")
            && msg["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
        {
            out.push_str(
                msg["params"]["update"]["content"]["text"]
                    .as_str()
                    .unwrap_or(""),
            );
        }
    }
    out
}

fn tool_updates(msgs: &[Value]) -> Vec<Value> {
    msgs.iter()
        .filter(|m| m.get("method").and_then(|v| v.as_str()) == Some("session/update"))
        .map(|m| m["params"]["update"].clone())
        .filter(|u| {
            matches!(
                u["sessionUpdate"].as_str(),
                Some("tool_call") | Some("tool_call_update")
            )
        })
        .collect()
}

// ---------------- tests ----------------

#[test]
fn streaming_split_at_every_byte_and_answer() {
    let dir = temp_dir("split");
    let mcp_log = dir.join("mcp.log");
    let sessions = dir.join("sessions");
    let body = sse(&[text_chunk(" Olá café 😀 ")], true);
    let mock = OpenAiMock::start(
        vec![default_models()],
        vec![Reply::Sse {
            body,
            bytewise: true,
        }],
    );
    let mut agent = AgentProcess::spawn();
    agent.initialize();
    let servers = mcp_servers(&dir, "Server instructions here.", &mcp_log, None);
    let (_, resp) = agent.new_session(
        &mock.server.base_url(),
        "sk-secret-key",
        "test-model",
        &sessions,
        &dir,
        servers,
    );
    let sid = session_id_from(&resp);
    let (resp, notes) = agent.prompt(&sid, "Say hello");
    assert_eq!(resp["result"]["stopReason"], "end_turn", "{resp}");
    assert_eq!(update_texts(&notes), " Olá café 😀 ");
    let chat = mock.server.requests_for("/chat/completions");
    assert_eq!(chat.len(), 1);
    assert_eq!(
        chat[0].header("authorization"),
        Some("Bearer sk-secret-key")
    );
    assert_eq!(chat[0].header("user-agent"), Some("lume/0.1.0"));
    let body = chat[0].json();
    let system = body["messages"][0]["content"].as_str().unwrap();
    assert!(system.contains("browser"));
    assert!(system.contains("Server instructions here."));
    let mcp = log_events(&mcp_log);
    assert!(
        mcp.iter()
            .any(|e| e["event"] == "initialize" && e["probe_env"] == "probe-value")
    );
    let _ = sessions;
    agent.close();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn tool_loop_reasoning_and_history_file() {
    let dir = temp_dir("tools");
    let mcp_log = dir.join("mcp.log");
    let sessions = dir.join("sessions");
    let key = "sk-tool-secret";
    let first = sse(
        &[
            json!({"choices":[{"delta":{"reasoning_content":"I should look first."}}]}),
            text_chunk("Let me look. "),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_1","type":"function","function":{"name":"snapshot","arguments":"{\"tab\":1}"}}]}}]}),
        ],
        true,
    );
    let second = sse(&[text_chunk("Done: it is a button.")], true);
    let mock = OpenAiMock::start(
        vec![default_models()],
        vec![
            Reply::Sse {
                body: first,
                bytewise: false,
            },
            Reply::Sse {
                body: second,
                bytewise: false,
            },
        ],
    );
    let mut agent = AgentProcess::spawn();
    agent.initialize();
    let servers = mcp_servers(&dir, "Use snapshots first.", &mcp_log, None);
    let (_, resp) = agent.new_session(
        &mock.server.base_url(),
        key,
        "test-model",
        &sessions,
        &dir,
        servers,
    );
    let sid = session_id_from(&resp);
    let (resp, notes) = agent.prompt(&sid, "What is on the page?");
    assert_eq!(resp["result"]["stopReason"], "end_turn", "{resp}");
    assert_eq!(update_texts(&notes), "Let me look. Done: it is a button.");
    let updates = tool_updates(&notes);
    assert!(
        updates.iter().any(|u| u["sessionUpdate"] == "tool_call"
            && u["title"] == "snapshot"
            && u.get("rawInput").is_none()),
        "{updates:?}"
    );
    assert!(
        updates
            .iter()
            .any(|u| u["sessionUpdate"] == "tool_call_update" && u["status"] == "completed"),
        "{updates:?}"
    );
    let calls = mock.server.requests_for("/chat/completions");
    assert_eq!(calls.len(), 2);
    let second_body = calls[1].json();
    let msgs = second_body["messages"].as_array().unwrap();
    let assistant = msgs.iter().find(|m| m["role"] == "assistant").unwrap();
    assert_eq!(assistant["reasoning_content"], "I should look first.");
    assert_eq!(assistant["tool_calls"][0]["id"], "call_1");
    let tool = msgs.iter().find(|m| m["role"] == "tool").unwrap();
    assert_eq!(tool["tool_call_id"], "call_1");
    assert!(tool["content"].as_str().unwrap().contains("button"));
    let mcp = log_events(&mcp_log);
    assert!(
        mcp.iter()
            .any(|e| e["event"] == "call" && e["name"] == "snapshot")
    );
    // Session file has only user and assistant text, no key, private modes.
    let session_path = sessions.join(format!("{sid}.json"));
    let saved = std::fs::read_to_string(&session_path).unwrap();
    assert!(!saved.contains(key));
    assert!(!saved.contains("call_1"));
    assert!(!saved.contains("\"nodes\""));
    assert!(saved.contains("What is on the page?"));
    assert!(saved.contains("Done: it is a button."));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&session_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        assert_eq!(
            std::fs::metadata(&sessions).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }
    agent.close();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn fragmented_and_parallel_tool_calls_image_note() {
    let dir = temp_dir("parallel");
    let mcp_log = dir.join("mcp.log");
    let sessions = dir.join("sessions");
    let first = sse(
        &[
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","type":"function","function":{"name":"snap","arguments":"{\"tab\":"}}]}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":1,"id":"b","type":"function","function":{"name":"image_tool","arguments":"{}"}}]}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"name":"shot","arguments":"2}"}}]}}]}),
        ],
        true,
    );
    let second = sse(&[text_chunk("Both done.")], true);
    let mock = OpenAiMock::start(
        vec![default_models()],
        vec![
            Reply::Sse {
                body: first,
                bytewise: true,
            },
            Reply::Sse {
                body: second,
                bytewise: false,
            },
        ],
    );
    let mut agent = AgentProcess::spawn();
    agent.initialize();
    let servers = mcp_servers(&dir, "", &mcp_log, None);
    let (_, resp) = agent.new_session(
        &mock.server.base_url(),
        "",
        "test-model",
        &sessions,
        &dir,
        servers,
    );
    let sid = session_id_from(&resp);
    let (resp, notes) = agent.prompt(&sid, "do both");
    assert_eq!(resp["result"]["stopReason"], "end_turn", "{resp}");
    assert_eq!(update_texts(&notes), "Both done.");
    let calls = mock.server.requests_for("/chat/completions");
    let msgs = calls[1].json()["messages"].as_array().unwrap().clone();
    let assistant = msgs.iter().find(|m| m["role"] == "assistant").unwrap();
    let tcs = assistant["tool_calls"].as_array().unwrap();
    assert_eq!(tcs.len(), 2);
    assert_eq!(tcs[0]["function"]["name"], "snapshot");
    assert_eq!(tcs[0]["function"]["arguments"], "{\"tab\":2}");
    assert_eq!(tcs[1]["function"]["name"], "image_tool");
    let tools: Vec<&Value> = msgs.iter().filter(|m| m["role"] == "tool").collect();
    assert_eq!(tools.len(), 2);
    assert!(
        tools[1]["content"]
            .as_str()
            .unwrap()
            .contains("image: image/png")
    );
    assert!(!tools[1]["content"].as_str().unwrap().contains("QUFBQQ"));
    let log = log_events(&mcp_log);
    let called: Vec<&str> = log
        .iter()
        .filter(|e| e["event"] == "call")
        .filter_map(|e| e["name"].as_str())
        .collect();
    assert_eq!(called, vec!["snapshot", "image_tool"]);
    agent.close();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn cancel_during_stream_and_tool_then_new_prompt_works() {
    let dir = temp_dir("cancel");
    let mcp_log = dir.join("mcp.log");
    let release = dir.join("release");
    let sessions = dir.join("sessions");
    let first_slow = sse(&[text_chunk("partial")], false);
    let second_slow = sse(&[tool_chunk(0, "slow1", "slow_tool", "{}")], true);
    let mock = OpenAiMock::start(
        vec![default_models(), default_models()],
        vec![
            Reply::SlowSse {
                first: first_slow,
                sleep_ms: 3000,
            },
            Reply::Sse {
                body: sse(&[text_chunk("after cancel")], true),
                bytewise: false,
            },
            Reply::Sse {
                body: second_slow,
                bytewise: false,
            },
            Reply::Sse {
                body: sse(&[text_chunk("tool cancelled then ok")], true),
                bytewise: false,
            },
        ],
    );
    let mut agent = AgentProcess::spawn();
    agent.initialize();
    let servers = mcp_servers(&dir, "", &mcp_log, Some(&release));
    let (_, resp) = agent.new_session(
        &mock.server.base_url(),
        "",
        "test-model",
        &sessions,
        &dir,
        servers,
    );
    let sid = session_id_from(&resp);

    // Cancel during the stream.
    let id = agent.start_prompt(&sid, "slow stream");
    let deadline = Instant::now() + TIMEOUT;
    let mut saw_chunk = false;
    let mut responses = Vec::new();
    while Instant::now() < deadline {
        let Some(msg) = agent.recv(Duration::from_secs(2)) else {
            break;
        };
        if msg.get("method") == Some(&json!("session/update"))
            && msg["params"]["update"]["sessionUpdate"] == "agent_message_chunk"
        {
            saw_chunk = true;
            agent.cancel(&sid);
        } else if msg.get("id").and_then(|v| v.as_u64()) == Some(id) {
            responses.push(msg);
            break;
        }
    }
    assert!(saw_chunk, "no stream chunk arrived before cancel");
    assert_eq!(
        responses[0]["result"]["stopReason"], "cancelled",
        "{:?}",
        responses[0]
    );
    let (resp, notes) = agent.prompt(&sid, "try again");
    assert_eq!(resp["result"]["stopReason"], "end_turn", "{resp}");
    assert_eq!(update_texts(&notes), "after cancel");

    // Cancel during a tool call.
    let id = agent.start_prompt(&sid, "slow tool");
    let deadline = Instant::now() + TIMEOUT;
    let mut saw_tool = false;
    let mut responses = Vec::new();
    while Instant::now() < deadline {
        let Some(msg) = agent.recv(Duration::from_secs(2)) else {
            break;
        };
        if msg.get("method") == Some(&json!("session/update"))
            && msg["params"]["update"]["sessionUpdate"] == "tool_call"
        {
            saw_tool = true;
            agent.cancel(&sid);
        } else if msg.get("id").and_then(|v| v.as_u64()) == Some(id) {
            responses.push(msg);
            break;
        }
    }
    assert!(saw_tool, "no tool call arrived before cancel");
    assert_eq!(
        responses[0]["result"]["stopReason"], "cancelled",
        "{:?}",
        responses[0]
    );
    let _ = std::fs::write(&release, b"go");
    let (resp, notes) = agent.prompt(&sid, "continue after tool cancel");
    assert_eq!(resp["result"]["stopReason"], "end_turn", "{resp}");
    assert_eq!(update_texts(&notes), "tool cancelled then ok");
    agent.close();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn fifty_tool_calls_then_continue_resets_and_remembers() {
    let dir = temp_dir("limit");
    let mcp_log = dir.join("mcp.log");
    let sessions = dir.join("sessions");
    let calls: Vec<Value> = (0..51)
        .map(|i| {
            json!({"index": i, "id": format!("call_{i}"), "type": "function",
                   "function": {"name": "snapshot", "arguments": format!("{{\"tab\":{i}}}")}})
        })
        .collect();
    let first = sse(
        &[json!({"choices":[{"delta":{"tool_calls": calls}}]})],
        true,
    );
    let second = sse(&[text_chunk("continued")], true);
    let mock = OpenAiMock::start(
        vec![default_models()],
        vec![
            Reply::Sse {
                body: first,
                bytewise: false,
            },
            Reply::Sse {
                body: second,
                bytewise: false,
            },
        ],
    );
    let mut agent = AgentProcess::spawn();
    agent.initialize();
    let servers = mcp_servers(&dir, "", &mcp_log, None);
    let (_, resp) = agent.new_session(
        &mock.server.base_url(),
        "",
        "test-model",
        &sessions,
        &dir,
        servers,
    );
    let sid = session_id_from(&resp);
    let (resp, notes) = agent.prompt(&sid, "do fifty");
    assert_eq!(resp["result"]["stopReason"], "end_turn", "{resp}");
    let text = update_texts(&notes);
    assert!(
        text.contains("I did 50 actions on pages. Should I continue?")
            || text.contains("Fiz 50 ações em páginas. Continuo?"),
        "{text}"
    );
    let updates = tool_updates(&notes);
    let started = updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "tool_call")
        .count();
    let finished = updates
        .iter()
        .filter(|u| u["sessionUpdate"] == "tool_call_update")
        .count();
    assert_eq!((started, finished), (50, 50));
    let log = log_events(&mcp_log);
    assert_eq!(log.iter().filter(|e| e["event"] == "call").count(), 50);
    let session_path = sessions.join(format!("{sid}.json"));
    let saved = std::fs::read_to_string(&session_path).unwrap();
    assert!(!saved.contains("call_0"));
    assert!(!saved.contains("tool"));

    let (resp, notes) = agent.prompt(&sid, "continue");
    assert_eq!(resp["result"]["stopReason"], "end_turn", "{resp}");
    assert_eq!(update_texts(&notes), "continued");
    let chat = mock.server.requests_for("/chat/completions");
    assert_eq!(chat.len(), 2);
    let body = chat[1].json();
    let msgs = body["messages"].as_array().unwrap();
    // The open conversation remembers its actions; every call has a result.
    let calls: usize = msgs
        .iter()
        .filter_map(|m| m["tool_calls"].as_array())
        .map(Vec::len)
        .sum();
    assert!(calls >= 50);
    assert_eq!(msgs.iter().filter(|m| m["role"] == "tool").count(), calls);
    assert!(
        msgs.iter()
            .any(|m| m["role"] == "user" && m["content"] == "do fifty")
    );
    assert!(msgs.iter().any(|m| {
        m["role"] == "assistant"
            && m["content"]
                .as_str()
                .is_some_and(|t| t.contains("50 actions") || t.contains("50 ações"))
    }));
    assert!(
        msgs.iter()
            .any(|m| m["role"] == "user" && m["content"] == "continue")
    );
    agent.close();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn model_filter_config_option_and_fallback() {
    let dir = temp_dir("models");
    let mcp_log = dir.join("mcp.log");
    let sessions = dir.join("sessions");
    let entries = json!([
        {"id":"alpha","type":"chat","name":"Alpha"},
        {"id":"hidden-type","type":"embedding","name":"Hidden"},
        {"id":"hidden-tools","type":"chat","name":"No Tools","capabilities":{"tools":{"supported":false}}},
        {"id":"plain","unknown_field":true},
        {"id":"fallback-name","type":"chat","name":""}
    ]);
    let chat_ok = sse(&[text_chunk("picked")], true);
    let mock = OpenAiMock::start(
        vec![models_ok(entries)],
        vec![Reply::Sse {
            body: chat_ok,
            bytewise: false,
        }],
    );
    let mut agent = AgentProcess::spawn();
    agent.initialize();
    let servers = mcp_servers(&dir, "", &mcp_log, None);
    let (_, resp) = agent.new_session(
        &mock.server.base_url(),
        "",
        "missing-model",
        &sessions,
        &dir,
        servers.clone(),
    );
    let sid = session_id_from(&resp);
    let options = resp["result"]["configOptions"].as_array().unwrap();
    assert_eq!(options.len(), 1);
    assert_eq!(options[0]["id"], "model");
    assert_eq!(options[0]["category"], "model");
    assert_eq!(options[0]["currentValue"], "missing-model");
    let vals: Vec<&str> = options[0]["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["value"].as_str().unwrap())
        .collect();
    assert_eq!(
        vals,
        vec!["alpha", "plain", "fallback-name", "missing-model"]
    );
    let names: Vec<&str> = options[0]["options"]
        .as_array()
        .unwrap()
        .iter()
        .map(|o| o["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec!["Alpha", "plain", "fallback-name", "missing-model"]
    );

    let changed = agent.set_model(&sid, "plain");
    assert!(changed.get("result").is_some(), "{changed}");
    assert_eq!(
        changed["result"]["configOptions"][0]["currentValue"],
        "plain"
    );
    let bad = agent.set_model(&sid, "hidden-type");
    assert!(bad.get("error").is_some(), "{bad}");
    let (resp, notes) = agent.prompt(&sid, "use plain");
    assert_eq!(resp["result"]["stopReason"], "end_turn", "{resp}");
    assert_eq!(update_texts(&notes), "picked");
    let chat = mock.server.requests_for("/chat/completions");
    assert_eq!(chat[0].method, "POST");
    assert_eq!(chat[0].json()["model"], "plain");
    agent.close();

    // List failure with a configured model starts with that model only.
    let dir2 = temp_dir("models-fallback");
    let mcp_log2 = dir2.join("mcp.log");
    let sessions2 = dir2.join("sessions");
    let mock2 = OpenAiMock::start(
        vec![Reply::json(
            500,
            json!({"error":{"message":"list unavailable"}}),
        )],
        vec![Reply::Sse {
            body: sse(&[text_chunk("ok")], true),
            bytewise: false,
        }],
    );
    let mut agent2 = AgentProcess::spawn();
    agent2.initialize();
    let servers2 = mcp_servers(&dir2, "", &mcp_log2, None);
    let (_, resp) = agent2.new_session(
        &mock2.server.base_url(),
        "",
        "configured-model",
        &sessions2,
        &dir2,
        servers2.clone(),
    );
    let sid2 = session_id_from(&resp);
    let opts = resp["result"]["configOptions"][0].clone();
    assert_eq!(opts["currentValue"], "configured-model");
    assert_eq!(opts["options"].as_array().unwrap().len(), 1);
    let (resp, _) = agent2.prompt(&sid2, "hello");
    assert_eq!(resp["result"]["stopReason"], "end_turn", "{resp}");
    assert_eq!(
        mock2.server.requests_for("/chat/completions")[0].json()["model"],
        "configured-model"
    );
    agent2.close();

    // List failure without a configured model fails with its kind.
    let mock3 = OpenAiMock::start(
        vec![Reply::json(
            500,
            json!({"error":{"message":"list unavailable"}}),
        )],
        vec![],
    );
    let mut agent3 = AgentProcess::spawn();
    agent3.initialize();
    let (_, resp) = agent3.new_session(
        &mock3.server.base_url(),
        "",
        "",
        &dir2.join("s3"),
        &dir2,
        servers2,
    );
    assert_eq!(resp["error"]["data"]["lumeApi"], "service", "{resp}");
    agent3.close();
    let _ = std::fs::remove_dir_all(dir);
    let _ = std::fs::remove_dir_all(dir2);
}

#[test]
fn errors_401_429_model_redirect_unreachable_and_key_redaction() {
    let dir = temp_dir("errors");
    let mcp_log = dir.join("mcp.log");
    let sessions = dir.join("sessions");
    let key = "sk-echo-secret-321";
    // 401 from models, message echoes the key.
    let mock = OpenAiMock::start(
        vec![Reply::json(
            401,
            json!({"error":{"message": format!("invalid key {key}")}}),
        )],
        vec![],
    );
    let mut agent = AgentProcess::spawn();
    agent.initialize();
    let servers = mcp_servers(&dir, "", &mcp_log, None);
    let (_, resp) = agent.new_session(
        &mock.server.base_url(),
        key,
        "test-model",
        &sessions,
        &dir,
        servers.clone(),
    );
    assert_eq!(resp["error"]["data"]["lumeApi"], "auth", "{resp}");
    let msg = resp["error"]["message"].as_str().unwrap();
    assert!(!msg.contains(key), "{msg}");
    assert!(msg.chars().count() <= 280);
    assert!(!agent.raw_lines().iter().any(|l| l.contains(key)));

    // 401 from prompt (models succeeds).
    let mock = OpenAiMock::start(
        vec![default_models()],
        vec![Reply::json(
            401,
            json!({"error":{"message": format!("bad key {key}")}}),
        )],
    );
    let (_, resp) = agent.new_session(
        &mock.server.base_url(),
        key,
        "test-model",
        &sessions,
        &dir,
        servers.clone(),
    );
    let sid = session_id_from(&resp);
    let (resp, _) = agent.prompt(&sid, "hello");
    assert_eq!(resp["error"]["data"]["lumeApi"], "auth", "{resp}");
    assert!(!resp["error"]["message"].as_str().unwrap().contains(key));
    assert!(!agent.raw_lines().iter().any(|l| l.contains(key)));
    let saved = std::fs::read_to_string(sessions.join(format!("{sid}.json"))).unwrap();
    assert!(!saved.contains(key));

    // 429.
    let mock = OpenAiMock::start(
        vec![default_models()],
        vec![Reply::json(
            429,
            json!({"error":{"message":"too many requests"}}),
        )],
    );
    let (_, resp) = agent.new_session(
        &mock.server.base_url(),
        "",
        "test-model",
        &sessions,
        &dir,
        servers.clone(),
    );
    let sid = session_id_from(&resp);
    let (resp, _) = agent.prompt(&sid, "hello");
    assert_eq!(resp["error"]["data"]["lumeApi"], "rate_limit", "{resp}");

    // Unknown model.
    let mock = OpenAiMock::start(
        vec![default_models()],
        vec![Reply::json(
            400,
            json!({"error":{"message":"Unknown model: nope"}}),
        )],
    );
    let (_, resp) = agent.new_session(
        &mock.server.base_url(),
        "",
        "test-model",
        &sessions,
        &dir,
        servers.clone(),
    );
    let sid = session_id_from(&resp);
    let (resp, _) = agent.prompt(&sid, "hello");
    assert_eq!(resp["error"]["data"]["lumeApi"], "model", "{resp}");

    // Service echoes the key in assistant text: never comes back, not saved.
    let echoed = sse(&[text_chunk(&format!("hello {key} world"))], true);
    let mock = OpenAiMock::start(
        vec![default_models()],
        vec![Reply::Sse {
            body: echoed,
            bytewise: true,
        }],
    );
    let (_, resp) = agent.new_session(
        &mock.server.base_url(),
        key,
        "test-model",
        &sessions,
        &dir,
        servers.clone(),
    );
    let sid = session_id_from(&resp);
    let (resp, notes) = agent.prompt(&sid, "echo");
    assert_eq!(resp["result"]["stopReason"], "end_turn", "{resp}");
    let text = update_texts(&notes);
    assert!(!text.contains(key), "{text}");
    assert_eq!(text, "hello [removed] world");
    assert!(!agent.raw_lines().iter().any(|l| l.contains(key)));
    let saved = std::fs::read_to_string(sessions.join(format!("{sid}.json"))).unwrap();
    assert!(!saved.contains(key));

    // Redirect is not followed and the second server receives nothing.
    let second_hits = Arc::new(Mutex::new(Vec::<RecordedRequest>::new()));
    let second_hits_thread = second_hits.clone();
    let second = HttpServer::start(move |req, _idx, stream| {
        second_hits_thread.lock().unwrap().push(req);
        Reply::json(200, json!({"data":[]})).send(stream);
    });
    let location = format!("http://127.0.0.1:{}/stolen", second.port);
    let redirect = OpenAiMock::start(vec![Reply::Redirect { location }], vec![]);
    let (_, resp) = agent.new_session(
        &redirect.server.base_url(),
        "",
        "",
        &sessions,
        &dir,
        servers.clone(),
    );
    assert_eq!(resp["error"]["data"]["lumeApi"], "unreachable", "{resp}");
    assert!(second_hits.lock().unwrap().is_empty());

    // Unreachable: a port with no listener.
    let tmp = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = tmp.local_addr().unwrap().port();
    drop(tmp);
    let (_, resp) = agent.new_session(
        &format!("http://127.0.0.1:{port}/v1"),
        "",
        "",
        &sessions,
        &dir,
        servers,
    );
    assert_eq!(resp["error"]["data"]["lumeApi"], "unreachable", "{resp}");
    agent.close();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn no_authorization_without_a_key_and_address_rules() {
    let dir = temp_dir("noauth");
    let mcp_log = dir.join("mcp.log");
    let sessions = dir.join("sessions");
    let mock = OpenAiMock::start(
        vec![default_models()],
        vec![Reply::Sse {
            body: sse(&[text_chunk("free")], true),
            bytewise: false,
        }],
    );
    let mut agent = AgentProcess::spawn();
    agent.initialize();
    let servers = mcp_servers(&dir, "", &mcp_log, None);
    let (_, resp) = agent.new_session(
        &mock.server.base_url(),
        "",
        "test-model",
        &sessions,
        &dir,
        servers.clone(),
    );
    let sid = session_id_from(&resp);
    let (resp, _) = agent.prompt(&sid, "hi");
    assert_eq!(resp["result"]["stopReason"], "end_turn", "{resp}");
    for req in mock.server.requests.lock().unwrap().iter() {
        assert!(req.header("authorization").is_none(), "{req:?}");
        assert!(req.header("x-opencode-session").is_none(), "{req:?}");
    }

    // Address rules reject before any request.
    let bad_server = OpenAiMock::start(vec![default_models()], vec![]);
    for base in [
        "http://example.com/v1".to_string(),
        "https://user:pass@example.com/v1".to_string(),
        "https://example.com/v1?x=1".to_string(),
        "https://example.com/v1#frag".to_string(),
        "ftp://localhost/v1".to_string(),
    ] {
        let (_, resp) =
            agent.new_session(&base, "", "test-model", &sessions, &dir, servers.clone());
        assert_eq!(
            resp["error"]["data"]["lumeApi"], "service",
            "{base} -> {resp}"
        );
    }
    assert!(bad_server.server.requests.lock().unwrap().is_empty());
    agent.close();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn resume_keeps_text_and_drops_tool_results_and_bad_ids_fail() {
    let dir = temp_dir("resume");
    let mcp_log = dir.join("mcp.log");
    let sessions = dir.join("sessions");
    let key = "sk-resume-secret";
    let first = sse(
        &[
            text_chunk("First look. "),
            tool_chunk(0, "call_r1", "snapshot", "{\"tab\":1}"),
        ],
        true,
    );
    let second = sse(&[text_chunk("The answer is 42.")], true);
    let mock = OpenAiMock::start(
        vec![default_models(), default_models()],
        vec![
            Reply::Sse {
                body: first,
                bytewise: false,
            },
            Reply::Sse {
                body: second,
                bytewise: false,
            },
            Reply::Sse {
                body: sse(&[text_chunk("Follow-up ok.")], true),
                bytewise: false,
            },
        ],
    );
    let mut agent = AgentProcess::spawn();
    agent.initialize();
    let servers = mcp_servers(&dir, "Resume instructions.", &mcp_log, None);
    let (_, resp) = agent.new_session(
        &mock.server.base_url(),
        key,
        "test-model",
        &sessions,
        &dir,
        servers.clone(),
    );
    let sid = session_id_from(&resp);
    let (resp, _) = agent.prompt(&sid, "First question");
    assert_eq!(resp["result"]["stopReason"], "end_turn", "{resp}");
    agent.close();

    let mut agent2 = AgentProcess::spawn();
    agent2.initialize();
    // Bad resume ids fail without touching anything outside.
    for bad in ["../x", "not-a-uuid", "../../etc/passwd"] {
        let (_, resp) = agent2.resume_session(
            bad,
            &mock.server.base_url(),
            key,
            "test-model",
            &sessions,
            &dir,
            servers.clone(),
        );
        assert!(resp.get("error").is_some(), "{bad} -> {resp}");
    }
    let (_, resp) = agent2.resume_session(
        &sid,
        &mock.server.base_url(),
        key,
        "test-model",
        &sessions,
        &dir,
        servers,
    );
    assert!(resp.get("result").is_some(), "{resp}");
    assert_eq!(
        resp["result"]["configOptions"][0]["currentValue"],
        "test-model"
    );
    let (resp, notes) = agent2.prompt(&sid, "Second question");
    assert_eq!(resp["result"]["stopReason"], "end_turn", "{resp}");
    assert_eq!(update_texts(&notes), "Follow-up ok.");
    let chat = mock.server.requests_for("/chat/completions");
    assert_eq!(chat.len(), 3);
    let body = chat[2].json();
    let msgs = body["messages"].as_array().unwrap();
    assert!(!msgs.iter().any(|m| m["role"] == "tool"));
    assert!(!body.to_string().contains("call_r1"));
    assert!(
        msgs.iter()
            .any(|m| m["role"] == "user" && m["content"] == "First question")
    );
    assert!(
        msgs.iter()
            .any(|m| m["role"] == "assistant" && m["content"] == "The answer is 42.")
    );
    assert!(
        msgs.iter()
            .any(|m| m["role"] == "user" && m["content"] == "Second question")
    );
    let system = msgs[0]["content"].as_str().unwrap();
    assert!(system.contains("Resume instructions."));
    assert!(!body.to_string().contains(key));
    assert!(!agent2.raw_lines().iter().any(|l| l.contains(key)));
    agent2.close();
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn stream_without_done_and_error_object_inside_200() {
    let dir = temp_dir("stream-errors");
    let mcp_log = dir.join("mcp.log");
    let sessions = dir.join("sessions");
    let no_done = sse(&[text_chunk("no done marker")], false);
    let error_stream = "data: {\"error\":{\"message\":\"upstream exploded\"}}\n\n".to_string();
    let mock = OpenAiMock::start(
        vec![default_models()],
        vec![
            Reply::Sse {
                body: no_done,
                bytewise: false,
            },
            Reply::Sse {
                body: error_stream,
                bytewise: false,
            },
        ],
    );
    let mut agent = AgentProcess::spawn();
    agent.initialize();
    let servers = mcp_servers(&dir, "", &mcp_log, None);
    let (_, resp) = agent.new_session(
        &mock.server.base_url(),
        "",
        "test-model",
        &sessions,
        &dir,
        servers,
    );
    let sid = session_id_from(&resp);
    let (resp, notes) = agent.prompt(&sid, "no done");
    assert_eq!(resp["result"]["stopReason"], "end_turn", "{resp}");
    assert_eq!(update_texts(&notes), "no done marker");
    let (resp, _) = agent.prompt(&sid, "error object");
    assert_eq!(resp["error"]["data"]["lumeApi"], "service", "{resp}");
    assert_eq!(resp["error"]["message"], "upstream exploded");
    agent.close();
    let _ = std::fs::remove_dir_all(dir);
}
