//! Host bridge: Unix-socket server between the `lume-mcp` forwarder
//! and the page driver (03-01 tracer; Plan 02 completes enforcement).
//!
//! Threading: std threads only (accept + per-connection reader, one
//! worker thread per in-flight call). The bridge never touches
//! `State` directly and never blocks the tao main thread: every page
//! action goes through `JsPageDriver`, whose enqueue wakes the loop
//! via `request_redraw`. No State lock crosses a driver call.

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use super::driver::js::{BridgeAccess, BridgeCtx, JsPageDriver};
use super::driver::{
    DriverError, ExtractLimits, PageDriver, RefId, ScrollTarget, Snapshot, WaitCondition,
    navigation_url_allowed,
};
use super::tabs::{TabId, TabOwner};

pub const MAX_CONNECTIONS: usize = 8;
pub const MAX_INFLIGHT: usize = 4;
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
pub const MAX_LINE: usize = 256 * 1024;

/// Token kind in the host-side registry (D-10: the host decides a
/// session's kind from the token presented, never from client claims).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // External constructed via register_external_token (Plan 03)
enum TokenKind {
    Launched,
    External,
}

/// One connection = one session for its whole lifetime (addendum #1).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionKind {
    Launched { session: u64 },
    External { session: u64 },
}

impl SessionKind {
    pub fn session(self) -> u64 {
        match self {
            SessionKind::Launched { session } | SessionKind::External { session } => session,
        }
    }
    pub fn is_external(self) -> bool {
        matches!(self, SessionKind::External { .. })
    }
}

#[derive(Debug, Clone)]
pub struct BridgeTabInfo {
    pub id: TabId,
    pub owner: TabOwner,
    pub sleeping: bool,
    pub title: String,
    pub url: String,
}

pub fn bridge_tab_info(t: &super::tabs::TabState) -> BridgeTabInfo {
    BridgeTabInfo {
        id: t.id,
        owner: t.owner,
        sleeping: t.sleeping,
        title: t.title.clone(),
        url: t.url.clone(),
    }
}

/// Typed bridge error (wire `code`), mapped from DriverError codes.
#[derive(Debug, Clone)]
pub struct BridgeError {
    pub code: String,
    pub message: String,
}

impl BridgeError {
    fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
        }
    }
    fn from_driver(e: &DriverError) -> Self {
        Self::new(e.code(), e.to_string())
    }
    fn not_found() -> Self {
        // One message for every hidden/foreign tab: no existence oracle.
        Self::new("tab_not_found", "tab not found")
    }
}

impl std::fmt::Display for BridgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}
impl std::error::Error for BridgeError {}

/// The ONE enforcement point (D-10): External sessions see only their
/// own agent tabs; anything else is indistinguishable from absent.
pub fn resolve_tab(
    kind: SessionKind,
    tabs: &[BridgeTabInfo],
    tab: TabId,
) -> Result<BridgeTabInfo, BridgeError> {
    let info = tabs
        .iter()
        .find(|t| t.id == tab)
        .ok_or_else(BridgeError::not_found)?;
    if kind.is_external() && info.owner != TabOwner::Agent(kind.session()) {
        return Err(BridgeError::not_found());
    }
    Ok(info.clone())
}

/// One page operation, routed to the owning window's driver.
#[derive(Debug, Clone)]
pub enum PageOp {
    Click { reference: RefId, trusted: bool },
    Fill {
        reference: RefId,
        text: String,
        trusted: bool,
    },
    Navigate { url: String },
    Back,
    Forward,
    Wait {
        condition: WaitCondition,
        timeout_ms: u64,
    },
    Scroll { target: ScrollTarget },
    Extract { max_chars: Option<usize> },
}

/// Window surface the bridge dispatches through. Production impl is
/// [`WindowRegistry`]; tests use fakes. No State lock is held across
/// these calls (snapshots are clone-and-drop).
pub trait BridgeWindows: Send + Sync {
    fn tabs(&self) -> Vec<BridgeTabInfo>;
    fn snapshot(&self, tab: TabId, ctx: BridgeCtx) -> Result<Snapshot, BridgeError>;
    fn page_op(&self, tab: TabId, ctx: BridgeCtx, op: PageOp) -> Result<Value, BridgeError>;
    fn create_background(
        &self,
        owner_session: u64,
        url: Option<String>,
        ctx: BridgeCtx,
    ) -> Result<TabId, BridgeError>;
    fn close_tab(&self, tab: TabId, ctx: BridgeCtx) -> Result<(), BridgeError>;
}

struct WindowEntry {
    id: u64,
    driver: JsPageDriver,
    snapshot: Arc<dyn Fn() -> Vec<BridgeTabInfo> + Send + Sync>,
}

/// Production registry of normal windows (private never registered).
#[derive(Default)]
pub struct WindowRegistry {
    entries: Mutex<Vec<WindowEntry>>,
    next_entry: AtomicU64,
}

impl WindowRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(
        &self,
        driver: JsPageDriver,
        snapshot: Arc<dyn Fn() -> Vec<BridgeTabInfo> + Send + Sync>,
    ) -> u64 {
        let id = self.next_entry.fetch_add(1, Ordering::Relaxed);
        self.entries.lock().unwrap().push(WindowEntry {
            id,
            driver,
            snapshot,
        });
        id
    }

    pub fn unregister(&self, id: u64) {
        self.entries.lock().unwrap().retain(|e| e.id != id);
    }

    fn entry_for(&self, tab: TabId) -> Option<JsPageDriver> {
        let entries = self.entries.lock().unwrap();
        entries
            .iter()
            .find(|e| (e.snapshot)().iter().any(|t| t.id == tab))
            .map(|e| e.driver.clone())
    }
}

impl BridgeWindows for WindowRegistry {
    fn tabs(&self) -> Vec<BridgeTabInfo> {
        let entries = self.entries.lock().unwrap();
        let mut out = Vec::new();
        for e in entries.iter() {
            out.extend((e.snapshot)());
        }
        out
    }

    fn snapshot(&self, tab: TabId, ctx: BridgeCtx) -> Result<Snapshot, BridgeError> {
        let driver = self.entry_for(tab).ok_or_else(BridgeError::not_found)?;
        driver
            .with_bridge_ctx(ctx)
            .snapshot(tab)
            .map_err(|e| BridgeError::from_driver(&e))
    }

    fn page_op(&self, tab: TabId, ctx: BridgeCtx, op: PageOp) -> Result<Value, BridgeError> {
        let driver = self.entry_for(tab).ok_or_else(BridgeError::not_found)?;
        let driver = driver.with_bridge_ctx(ctx);
        let de = |e: DriverError| BridgeError::from_driver(&e);
        let value = match op {
            PageOp::Click { reference, trusted } => {
                serde_json::to_value(driver.click(tab, &reference, trusted).map_err(de)?)
                    .unwrap_or(Value::Null)
            }
            PageOp::Fill {
                reference,
                text,
                trusted,
            } => serde_json::to_value(
                driver
                    .fill(tab, &reference, &text, trusted)
                    .map_err(de)?,
            )
            .unwrap_or(Value::Null),
            PageOp::Navigate { url } => {
                serde_json::to_value(driver.navigate(tab, &url).map_err(de)?)
                    .unwrap_or(Value::Null)
            }
            PageOp::Back => {
                serde_json::to_value(driver.back(tab).map_err(de)?).unwrap_or(Value::Null)
            }
            PageOp::Forward => {
                serde_json::to_value(driver.forward(tab).map_err(de)?).unwrap_or(Value::Null)
            }
            PageOp::Wait {
                condition,
                timeout_ms,
            } => {
                driver
                    .wait(tab, condition, Duration::from_millis(timeout_ms))
                    .map_err(de)?;
                json!({"waited": true})
            }
            PageOp::Scroll { target } => {
                serde_json::to_value(driver.scroll(tab, target).map_err(de)?)
                    .unwrap_or(Value::Null)
            }
            PageOp::Extract { max_chars } => serde_json::to_value(
                driver
                    .extract(
                        tab,
                        ExtractLimits {
                            max_chars: max_chars.unwrap_or(0),
                        },
                    )
                    .map_err(de)?,
            )
            .unwrap_or(Value::Null),
        };
        Ok(value)
    }

    fn create_background(
        &self,
        owner_session: u64,
        url: Option<String>,
        ctx: BridgeCtx,
    ) -> Result<TabId, BridgeError> {
        let driver = {
            let entries = self.entries.lock().unwrap();
            entries.first().map(|e| e.driver.clone())
        }
        .ok_or_else(|| BridgeError::new("no_window", "no normal window available"))?;
        driver
            .with_bridge_ctx(ctx)
            .open_background(owner_session, url)
            .map_err(|e| BridgeError::from_driver(&e))
    }

    fn close_tab(&self, tab: TabId, ctx: BridgeCtx) -> Result<(), BridgeError> {
        let driver = self.entry_for(tab).ok_or_else(BridgeError::not_found)?;
        driver
            .with_bridge_ctx(ctx)
            .close_tab(tab)
            .map_err(|e| BridgeError::from_driver(&e))
    }
}

/// `$TMPDIR/lume-bridge-<uid>` — fixed per user so external clients
/// can find it (addendum #5). Must match lume_mcp.rs's copy.
pub fn bridge_runtime_dir() -> PathBuf {
    let base = std::env::var_os("TMPDIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    #[cfg(unix)]
    let uid = unsafe { libc::getuid() };
    #[cfg(not(unix))]
    let uid = 0;
    base.join(format!("lume-bridge-{uid}"))
}

pub fn bridge_socket_path() -> PathBuf {
    bridge_runtime_dir().join("bridge.sock")
}

#[allow(dead_code)] // Plan 03 external-access discovery seam
pub fn external_json_path() -> PathBuf {
    bridge_runtime_dir().join("external.json")
}

type TokenRegistry = Arc<Mutex<HashMap<String, TokenKind>>>;

pub struct BridgeServer {
    socket_path: PathBuf,
    tokens: TokenRegistry,
    windows: Arc<dyn BridgeWindows>,
    registry: Option<Arc<WindowRegistry>>,
    shutdown: Arc<AtomicBool>,
    accept_handle: Option<std::thread::JoinHandle<()>>,
}

/// Register a launched-agent token (Phase 4 launching entry point).
/// Returns the token; it is never logged.
#[allow(dead_code)] // Phase 4 launching seam (method below is used today)
pub fn mint_launched_token(server: &BridgeServer) -> String {
    server.mint_launched_token()
}

impl BridgeServer {
    pub fn start() -> std::io::Result<Self> {
        let registry = Arc::new(WindowRegistry::new());
        Self::start_with(registry.clone(), bridge_socket_path(), HELLO_TIMEOUT).map(|mut s| {
            s.registry = Some(registry);
            s
        })
    }

    pub fn start_with(
        windows: Arc<dyn BridgeWindows>,
        socket_path: PathBuf,
        hello_timeout: Duration,
    ) -> std::io::Result<Self> {
        if let Some(dir) = socket_path.parent() {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .recursive(true)
                .create(dir)?;
        }
        // Stale-socket probe: only unlink when nobody answers.
        if socket_path.exists() {
            match UnixStream::connect(&socket_path) {
                Ok(_) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::AddrInUse,
                        "another Lume instance owns the bridge socket",
                    ));
                }
                Err(_) => {
                    let _ = std::fs::remove_file(&socket_path);
                }
            }
        }
        let listener = UnixListener::bind(&socket_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600));
        }
        let server = Self {
            socket_path: socket_path.clone(),
            tokens: Arc::new(Mutex::new(HashMap::new())),
            windows,
            registry: None,
            shutdown: Arc::new(AtomicBool::new(false)),
            accept_handle: None,
        };
        let tokens = server.tokens.clone();
        let windows = server.windows.clone();
        let shutdown = server.shutdown.clone();
        let next_session = Arc::new(AtomicU64::new(1));
        let conns = Arc::new(AtomicUsize::new(0));
        let handle = std::thread::Builder::new()
            .name("lume-bridge-accept".into())
            .spawn(move || {
                accept_loop(
                    listener,
                    tokens,
                    windows,
                    next_session,
                    conns,
                    shutdown,
                    hello_timeout,
                )
            })
            .ok();
        let mut server = server;
        server.accept_handle = handle;
        Ok(server)
    }

    #[allow(dead_code)] // debug harness print (cfg(debug)) + Plan 03 seam
    pub fn socket_path(&self) -> &std::path::Path {
        &self.socket_path
    }

    pub fn mint_launched_token(&self) -> String {
        let token = uuid::Uuid::new_v4().to_string();
        self.tokens
            .lock()
            .unwrap()
            .insert(token.clone(), TokenKind::Launched);
        token
    }

    /// Plan 03's external-access toggle registers its token here.
    #[allow(dead_code)] // Plan 03 seam (tested in bridge::tests)
    pub fn register_external_token(&self, token: impl Into<String>) {
        self.tokens
            .lock()
            .unwrap()
            .insert(token.into(), TokenKind::External);
    }

    pub fn register_window(
        &self,
        driver: JsPageDriver,
        snapshot: Arc<dyn Fn() -> Vec<BridgeTabInfo> + Send + Sync>,
    ) -> Option<u64> {
        self.registry.as_ref().map(|r| r.register(driver, snapshot))
    }

    pub fn unregister_window(&self, id: u64) {
        if let Some(r) = &self.registry {
            r.unregister(id);
        }
    }
}

impl Drop for BridgeServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        let _ = UnixStream::connect(&self.socket_path);
        if let Some(h) = self.accept_handle.take() {
            let _ = h.join();
        }
        let _ = std::fs::remove_file(&self.socket_path);
    }
}

fn accept_loop(
    listener: UnixListener,
    tokens: TokenRegistry,
    windows: Arc<dyn BridgeWindows>,
    next_session: Arc<AtomicU64>,
    conns: Arc<AtomicUsize>,
    shutdown: Arc<AtomicBool>,
    hello_timeout: Duration,
) {
    for stream in listener.incoming() {
        if shutdown.load(Ordering::Relaxed) {
            break;
        }
        let Ok(stream) = stream else { continue };
        if conns.load(Ordering::Relaxed) >= MAX_CONNECTIONS {
            drop(stream); // 9th concurrent connection: closed immediately.
            continue;
        }
        conns.fetch_add(1, Ordering::Relaxed);
        let tokens = tokens.clone();
        let windows = windows.clone();
        let next_session = next_session.clone();
        let conns = conns.clone();
        let _ = std::thread::Builder::new()
            .name("lume-bridge-conn".into())
            .spawn(move || {
                handle_connection(stream, tokens, windows, next_session, hello_timeout);
                conns.fetch_sub(1, Ordering::Relaxed);
            });
    }
}

/// Read one capped line. Returns None on EOF/over-cap (drop conn).
fn read_capped(reader: &mut impl BufRead) -> Option<String> {
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let avail = reader.fill_buf().ok()?;
        if avail.is_empty() {
            return if buf.is_empty() || buf.len() > MAX_LINE {
                None
            } else {
                String::from_utf8(buf).ok()
            };
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            buf.extend_from_slice(&avail[..=pos]);
            reader.consume(pos + 1);
            break;
        }
        let n = avail.len();
        buf.extend_from_slice(avail);
        reader.consume(n);
        if buf.len() > MAX_LINE {
            return None;
        }
    }
    if buf.len() > MAX_LINE {
        return None;
    }
    String::from_utf8(buf).ok()
}

fn handle_connection(
    stream: UnixStream,
    tokens: TokenRegistry,
    windows: Arc<dyn BridgeWindows>,
    next_session: Arc<AtomicU64>,
    hello_timeout: Duration,
) {
    let _ = stream.set_read_timeout(Some(hello_timeout));
    let writer = match stream.try_clone() {
        Ok(w) => Arc::new(Mutex::new(w)),
        Err(_) => return,
    };
    let mut reader = BufReader::new(stream);
    // Hello: exactly one, within the deadline, token decides kind.
    let Some(first) = read_capped(&mut reader) else {
        return;
    };
    let hello: Value = match serde_json::from_str(&first) {
        Ok(v) => v,
        Err(_) => return,
    };
    let Some(token) = hello
        .get("hello")
        .and_then(|h| h.get("token"))
        .and_then(|t| t.as_str())
    else {
        return;
    };
    let kind_tag = tokens.lock().unwrap().get(token).copied();
    let Some(kind_tag) = kind_tag else {
        return; // unknown token: closed, no distinguishing error (T-03-01)
    };
    let session_id = next_session.fetch_add(1, Ordering::Relaxed);
    let kind = match kind_tag {
        TokenKind::Launched => SessionKind::Launched {
            session: session_id,
        },
        TokenKind::External => SessionKind::External {
            session: session_id,
        },
    };
    let _ = reader.get_ref().set_read_timeout(None);
    {
        let mut w = writer.lock().unwrap();
        let _ = writeln!(
            w,
            "{}",
            json!({"ok":true,"session":session_id,"kind":if kind.is_external(){"external"}else{"launched"}})
        );
        let _ = w.flush();
    }
    let mut conn = ConnectionState {
        kind,
        current: None,
        generation: 0,
    };
    let shared_current = Arc::new(Mutex::new(conn.current));
    let inflight = Arc::new(AtomicUsize::new(0));
    while let Some(line) = read_capped(&mut reader) {
        let req: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(_) => break, // malformed input drops only this connection
        };
        if req.get("hello").is_some() {
            // One session per connection: a second hello is rejected.
            write_line(
                &writer,
                json!({"id":req.get("id").cloned().unwrap_or(Value::Null),
                       "error":{"code":"already_helloed","message":"one hello per connection"}}),
            );
            break;
        }
        let id = req.get("id").cloned().unwrap_or(Value::Null);
        if inflight.load(Ordering::Relaxed) >= MAX_INFLIGHT {
            write_line(
                &writer,
                json!({"id":id,"error":{"code":"too_many_inflight","message":"too many in-flight calls"}}),
            );
            continue;
        }
        inflight.fetch_add(1, Ordering::Relaxed);
        let windows = windows.clone();
        let writer2 = writer.clone();
        let inflight2 = inflight.clone();
        let current = *shared_current.lock().unwrap();
        let generation = conn.generation;
        let shared_current2 = shared_current.clone();
        let spawned = std::thread::Builder::new()
            .name("lume-bridge-call".into())
            .spawn(move || {
                let (reply, update) = dispatch(&windows, conn.kind, &req, current, generation);
                // Selection changes (create/select/close) land BEFORE
                // the reply goes out, so a sequential client's next
                // default-tab call sees them.
                match update {
                    CurrentUpdate::Set(id) => *shared_current2.lock().unwrap() = Some(id),
                    CurrentUpdate::Clear(id) => {
                        let mut cur = shared_current2.lock().unwrap();
                        if *cur == Some(id) {
                            *cur = None;
                        }
                    }
                    CurrentUpdate::Keep => {}
                }
                write_line(&writer2, reply);
                inflight2.fetch_sub(1, Ordering::Relaxed);
            })
            .is_ok();
        if !spawned {
            inflight.fetch_sub(1, Ordering::Relaxed);
            write_line(
                &writer,
                json!({"id":id,"error":{"code":"internal","message":"worker spawn failed"}}),
            );
            continue;
        }
    }
    let _ = &mut conn;
}

fn write_line(writer: &Arc<Mutex<UnixStream>>, v: Value) {
    let mut w = writer.lock().unwrap();
    let _ = writeln!(w, "{v}");
    let _ = w.flush();
}

struct ConnectionState {
    kind: SessionKind,
    current: Option<TabId>,
    generation: u64,
}

fn ctx_for(kind: SessionKind, generation: u64, access: BridgeAccess) -> BridgeCtx {
    BridgeCtx {
        generation,
        no_wake: false,
        session: kind.session(),
        access,
    }
}

fn ok_reply(id: Value, value: Value) -> Value {
    json!({"id":id,"result":{"untrusted_page_data":true,"value":value}})
}

fn err_reply(id: Value, e: &BridgeError) -> Value {
    json!({"id":id,"error":{"code":e.code,"message":e.message}})
}

/// Session-current update returned by dispatch and applied by the
/// worker before the reply is written.
#[derive(Debug, Clone, Copy)]
enum CurrentUpdate {
    Keep,
    Set(TabId),
    Clear(TabId),
}

fn invalid(message: impl Into<String>) -> BridgeError {
    BridgeError::new("invalid_params", message)
}

fn no_tab_selected() -> BridgeError {
    BridgeError::new(
        "no_tab_selected",
        "no tab selected; create or select a tab first",
    )
}

/// Args tab (explicit wins over the session's selected tab).
fn pick_tab(req: &Value, current: Option<TabId>) -> Result<TabId, BridgeError> {
    req.get("args")
        .and_then(|a| a.get("tab"))
        .and_then(|t| t.as_u64())
        .map(TabId)
        .or(current)
        .ok_or_else(no_tab_selected)
}

fn resolve_page(
    windows: &Arc<dyn BridgeWindows>,
    kind: SessionKind,
    req: &Value,
    current: Option<TabId>,
) -> Result<TabId, BridgeError> {
    let tab = pick_tab(req, current)?;
    resolve_tab(kind, &windows.tabs(), tab)?;
    Ok(tab)
}

fn check_url(kind: SessionKind, url: &str) -> Result<(), BridgeError> {
    let external_file = kind.is_external()
        && url::Url::parse(url).is_ok_and(|u| u.scheme() == "file");
    if external_file || !navigation_url_allowed(url) {
        return Err(invalid("url not allowed"));
    }
    Ok(())
}

fn parse_condition(req: &Value) -> Result<WaitCondition, BridgeError> {
    let args = req.get("args").cloned().unwrap_or(Value::Null);
    let c = args.get("condition").cloned().unwrap_or(Value::Null);
    if let Some(s) = c.as_str() {
        return if s == "loaded" {
            Ok(WaitCondition::Loaded)
        } else {
            Err(invalid("condition: unknown kind"))
        };
    }
    if let Some(obj) = c.as_object() {
        if let Some(kind) = obj.get("kind").and_then(|v| v.as_str()) {
            return match kind {
                "loaded" => Ok(WaitCondition::Loaded),
                "text_present" => obj
                    .get("value")
                    .and_then(|v| v.as_str())
                    .map(|s| WaitCondition::TextPresent(s.to_string()))
                    .ok_or_else(|| invalid("condition: text_present needs a value")),
                "ref_present" => obj
                    .get("value")
                    .and_then(|v| v.as_str())
                    .map(|s| WaitCondition::RefPresent(RefId(s.to_string())))
                    .ok_or_else(|| invalid("condition: ref_present needs a value")),
                _ => Err(invalid("condition: unknown kind")),
            };
        }
        if obj.contains_key("loaded") {
            return Ok(WaitCondition::Loaded);
        }
        if let Some(s) = obj.get("text_present").and_then(|v| v.as_str()) {
            return Ok(WaitCondition::TextPresent(s.to_string()));
        }
        if let Some(s) = obj.get("ref_present").and_then(|v| v.as_str()) {
            return Ok(WaitCondition::RefPresent(RefId(s.to_string())));
        }
    }
    Err(invalid("condition is required"))
}

fn dispatch(
    windows: &Arc<dyn BridgeWindows>,
    kind: SessionKind,
    req: &Value,
    current: Option<TabId>,
    generation: u64,
) -> (Value, CurrentUpdate) {
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    match dispatch_inner(windows, kind, req, current, generation) {
        Ok((v, update)) => {
            let reply = ok_reply(id.clone(), v);
            // Serialized replies are capped at 256 KiB.
            if serde_json::to_string(&reply).map(|s| s.len()).unwrap_or(0) > MAX_LINE {
                let e = BridgeError::new("result_too_large", "result too large");
                (err_reply(id, &e), CurrentUpdate::Keep)
            } else {
                (reply, update)
            }
        }
        Err(e) => (err_reply(id, &e), CurrentUpdate::Keep),
    }
}

fn dispatch_inner(
    windows: &Arc<dyn BridgeWindows>,
    kind: SessionKind,
    req: &Value,
    current: Option<TabId>,
    generation: u64,
) -> Result<(Value, CurrentUpdate), BridgeError> {
    let tool = req.get("tool").and_then(|t| t.as_str()).unwrap_or("");
    match tool {
        "list_tabs" => {
            let tabs = windows.tabs();
            let visible: Vec<Value> = tabs
                .iter()
                .filter(|t| !kind.is_external() || t.owner == TabOwner::Agent(kind.session()))
                .map(|t| {
                    json!({
                        "id": t.id.0,
                        "owner": t.owner.wire(),
                        "sleeping": t.sleeping,
                        "title": t.title,
                        "url": t.url,
                    })
                })
                .collect();
            Ok((json!({"tabs": visible}), CurrentUpdate::Keep))
        }
        "create_tab" => {
            let url = req
                .get("args")
                .and_then(|a| a.get("url"))
                .and_then(|u| u.as_str())
                .map(str::to_string);
            if let Some(u) = &url {
                check_url(kind, u)?;
            }
            let ctx = ctx_for(kind, generation, BridgeAccess::PageOps);
            let id = windows.create_background(kind.session(), url, ctx)?;
            Ok((json!({"tab": id.0}), CurrentUpdate::Set(id)))
        }
        "select_tab" => {
            let tab = pick_tab(req, current)?;
            resolve_tab(kind, &windows.tabs(), tab)?;
            Ok((json!({"selected": tab.0}), CurrentUpdate::Set(tab)))
        }
        "snapshot" => {
            let tab = resolve_page(windows, kind, req, current)?;
            let ctx = ctx_for(kind, generation, BridgeAccess::PageOps);
            let snap = windows.snapshot(tab, ctx)?;
            Ok((
                serde_json::to_value(&snap).unwrap_or(Value::Null),
                CurrentUpdate::Keep,
            ))
        }
        "click" | "type" | "navigate" | "back" | "forward" | "wait" | "scroll" | "extract" => {
            let tab = resolve_page(windows, kind, req, current)?;
            let args = req.get("args").cloned().unwrap_or(Value::Null);
            let trusted = args.get("trusted").and_then(|v| v.as_bool()).unwrap_or(false);
            let reference = |req: &Value| -> Result<RefId, BridgeError> {
                req.get("args")
                    .and_then(|a| a.get("ref"))
                    .and_then(|r| r.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| RefId(s.to_string()))
                    .ok_or_else(|| invalid("ref is required"))
            };
            let op = match tool {
                "click" => PageOp::Click {
                    reference: reference(req)?,
                    trusted,
                },
                "type" => PageOp::Fill {
                    reference: reference(req)?,
                    text: args
                        .get("text")
                        .and_then(|t| t.as_str())
                        .ok_or_else(|| invalid("text is required"))?
                        .to_string(),
                    trusted,
                },
                "navigate" => {
                    let url = args
                        .get("url")
                        .and_then(|u| u.as_str())
                        .ok_or_else(|| invalid("url is required"))?;
                    check_url(kind, url)?;
                    PageOp::Navigate {
                        url: url.to_string(),
                    }
                }
                "back" => PageOp::Back,
                "forward" => PageOp::Forward,
                "wait" => PageOp::Wait {
                    condition: parse_condition(req)?,
                    timeout_ms: args
                        .get("timeout_ms")
                        .and_then(|t| t.as_u64())
                        .unwrap_or(0),
                },
                "scroll" => {
                    let raw = args
                        .get("target")
                        .ok_or_else(|| invalid("target is required"))?
                        .clone();
                    PageOp::Scroll {
                        target: serde_json::from_value::<ScrollTarget>(raw)
                            .map_err(|_| invalid("target is invalid"))?,
                    }
                }
                _ => PageOp::Extract {
                    max_chars: args.get("max_chars").and_then(|m| m.as_u64()).map(|m| m as usize),
                },
            };
            let ctx = ctx_for(kind, generation, BridgeAccess::PageOps);
            let value = windows.page_op(tab, ctx, op)?;
            Ok((value, CurrentUpdate::Keep))
        }
        "close_tab" => {
            let tab = pick_tab(req, current)?;
            let tabs = windows.tabs();
            let info = resolve_tab(kind, &tabs, tab)?;
            // Close requires ownership of the tab by this session.
            // (External already got tab_not_found above; the distinct
            // Launched not_owner lands with the resolve matrix.)
            if info.owner != TabOwner::Agent(kind.session()) {
                return Err(BridgeError::not_found());
            }
            let ctx = ctx_for(kind, generation, BridgeAccess::Close);
            windows.close_tab(tab, ctx)?;
            Ok((json!({"closed": tab.0}), CurrentUpdate::Clear(tab)))
        }
        other => Err(BridgeError::new(
            "unknown_tool",
            format!("unknown tool: {other}"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[derive(Default)]
    struct FakeState {
        tabs: Mutex<Vec<BridgeTabInfo>>,
        slow_ms: u64,
        evals: Mutex<Vec<String>>,
        big_extract: AtomicBool,
        fail_create: AtomicBool,
    }

    struct FakeWindows {
        state: Arc<FakeState>,
    }

    impl BridgeWindows for FakeWindows {
        fn tabs(&self) -> Vec<BridgeTabInfo> {
            self.state.tabs.lock().unwrap().clone()
        }
        fn snapshot(&self, tab: TabId, _ctx: BridgeCtx) -> Result<Snapshot, BridgeError> {
            if self.state.slow_ms > 0 && tab.0 == 42 {
                std::thread::sleep(Duration::from_millis(self.state.slow_ms));
            }
            if self.tabs().iter().any(|t| t.id == tab) {
                Ok(Snapshot {
                    nodes: vec![],
                    truncated: None,
                    unseen: vec![],
                })
            } else {
                Err(BridgeError::not_found())
            }
        }
        fn page_op(&self, tab: TabId, _ctx: BridgeCtx, op: PageOp) -> Result<Value, BridgeError> {
            if !self.tabs().iter().any(|t| t.id == tab) {
                return Err(BridgeError::not_found());
            }
            self.state.evals.lock().unwrap().push(format!("{op:?}"));
            if let PageOp::Click { reference, .. } = &op
                && reference.0 == "stale"
            {
                return Err(BridgeError::new("stale_ref", "stale ref"));
            }
            Ok(match op {
                PageOp::Click { .. } => json!({"clicked": true}),
                PageOp::Fill { .. } => json!({"accepted": true}),
                PageOp::Navigate { url } => json!({"url": url, "completed": true}),
                PageOp::Back | PageOp::Forward => {
                    json!({"url": "https://example.com/", "completed": true})
                }
                PageOp::Wait { .. } => json!({"waited": true}),
                PageOp::Scroll { .. } => json!({"scroll_top": 0.0, "scroll_left": 0.0}),
                PageOp::Extract { .. } => {
                    if self.state.big_extract.load(Ordering::Relaxed) {
                        json!({"text": "x".repeat(300_000), "truncated": false})
                    } else {
                        json!({"text": "hi", "truncated": false})
                    }
                }
            })
        }
        fn create_background(
            &self,
            owner_session: u64,
            _url: Option<String>,
            _ctx: BridgeCtx,
        ) -> Result<TabId, BridgeError> {
            if self.state.fail_create.load(Ordering::Relaxed) {
                return Err(BridgeError::new("timeout", "timed out"));
            }
            let id = TabId(100 + self.state.tabs.lock().unwrap().len() as u64);
            self.state.tabs.lock().unwrap().push(BridgeTabInfo {
                id,
                owner: TabOwner::Agent(owner_session),
                sleeping: false,
                title: "New Tab".into(),
                url: String::new(),
            });
            Ok(id)
        }
        fn close_tab(&self, tab: TabId, _ctx: BridgeCtx) -> Result<(), BridgeError> {
            self.state.tabs.lock().unwrap().retain(|t| t.id != tab);
            Ok(())
        }
    }

    fn fake_server(slow_ms: u64) -> (BridgeServer, Arc<FakeState>, PathBuf) {
        let state = Arc::new(FakeState {
            tabs: Mutex::new(vec![
                BridgeTabInfo {
                    id: TabId(1),
                    owner: TabOwner::User,
                    sleeping: false,
                    title: "User".into(),
                    url: "https://example.com/".into(),
                },
                BridgeTabInfo {
                    id: TabId(42),
                    owner: TabOwner::Agent(999),
                    sleeping: false,
                    title: "Slow".into(),
                    url: String::new(),
                },
            ]),
            slow_ms,
            ..FakeState::default()
        });
        // Short path: Unix socket paths cap at ~104 bytes.
        let short = uuid::Uuid::new_v4().simple().to_string();
        let dir = PathBuf::from("/tmp").join(format!("lbt{}", &short[..8]));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("b.sock");
        let server = BridgeServer::start_with(
            Arc::new(FakeWindows {
                state: state.clone(),
            }),
            sock.clone(),
            Duration::from_millis(300),
        )
        .unwrap();
        (server, state, sock)
    }

    fn connect(sock: &std::path::Path, token: &str) -> (UnixStream, BufReader<UnixStream>) {
        let mut s = UnixStream::connect(sock).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        writeln!(s, "{}", json!({"hello":{"token":token}})).unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let mut line = String::new();
        r.read_line(&mut line).unwrap();
        assert!(line.contains("\"ok\":true"), "hello failed: {line}");
        (s, r)
    }

    fn call(s: &mut UnixStream, r: &mut BufReader<UnixStream>, req: Value) -> Value {
        writeln!(s, "{req}").unwrap();
        let mut line = String::new();
        r.read_line(&mut line).unwrap();
        serde_json::from_str(line.trim()).unwrap()
    }

    #[test]
    fn resolve_tab_external_hides_user_and_foreign_tabs() {
        let tabs = vec![
            BridgeTabInfo {
                id: TabId(1),
                owner: TabOwner::User,
                sleeping: false,
                title: String::new(),
                url: String::new(),
            },
            BridgeTabInfo {
                id: TabId(2),
                owner: TabOwner::Agent(5),
                sleeping: false,
                title: String::new(),
                url: String::new(),
            },
        ];
        let ext = SessionKind::External { session: 5 };
        assert!(resolve_tab(ext, &tabs, TabId(2)).is_ok());
        assert_eq!(
            resolve_tab(ext, &tabs, TabId(1)).unwrap_err().code,
            "tab_not_found"
        );
        assert_eq!(
            resolve_tab(ext, &tabs, TabId(9)).unwrap_err().code,
            "tab_not_found"
        );
        let launched = SessionKind::Launched { session: 1 };
        assert!(resolve_tab(launched, &tabs, TabId(1)).is_ok());
    }

    #[test]
    fn list_create_snapshot_roundtrip_and_second_hello_rejected() {
        let (server, _state, sock) = fake_server(0);
        let token = server.mint_launched_token();
        let (mut s, mut r) = connect(&sock, &token);
        let listed = call(&mut s, &mut r, json!({"id":1,"tool":"list_tabs","args":{}}));
        assert_eq!(
            listed["result"]["value"]["tabs"].as_array().unwrap().len(),
            2
        );
        assert_eq!(listed["result"]["untrusted_page_data"], true);
        let created = call(
            &mut s,
            &mut r,
            json!({"id":2,"tool":"create_tab","args":{}}),
        );
        let new_id = created["result"]["value"]["tab"].as_u64().unwrap();
        let snapped = call(
            &mut s,
            &mut r,
            json!({"id":3,"tool":"snapshot","args":{"tab":new_id}}),
        );
        assert!(snapped["result"]["value"]["nodes"].is_array());
        // Second hello on the same connection is rejected + dropped.
        writeln!(s, "{}", json!({"hello":{"token":token}})).unwrap();
        let mut line = String::new();
        let n = r.read_line(&mut line).unwrap();
        assert!(
            n > 0 && line.contains("already_helloed"),
            "second hello not rejected: {line}"
        );
        assert_eq!(
            r.read_line(&mut line).unwrap(),
            0,
            "connection must drop after 2nd hello"
        );
    }

    #[test]
    fn external_session_lists_only_own_tabs() {
        let (server, state, sock) = fake_server(0);
        server.register_external_token("ext-token");
        state.tabs.lock().unwrap().push(BridgeTabInfo {
            id: TabId(77),
            owner: TabOwner::Agent(1), // session ids start at 1 in this server
            sleeping: false,
            title: "Mine".into(),
            url: String::new(),
        });
        let (mut s, mut r) = connect(&sock, "ext-token");
        let listed = call(&mut s, &mut r, json!({"id":1,"tool":"list_tabs","args":{}}));
        let tabs = listed["result"]["value"]["tabs"].as_array().unwrap();
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs[0]["id"], 77);
        let denied = call(
            &mut s,
            &mut r,
            json!({"id":2,"tool":"snapshot","args":{"tab":1}}),
        );
        assert_eq!(denied["error"]["code"], "tab_not_found");
    }

    #[test]
    fn slow_and_fast_calls_overlap() {
        let (server, _state, sock) = fake_server(400);
        let token = server.mint_launched_token();
        let (mut s, mut r) = connect(&sock, &token);
        let t0 = Instant::now();
        writeln!(s, "{}", json!({"id":1,"tool":"snapshot","args":{"tab":42}})).unwrap();
        writeln!(s, "{}", json!({"id":2,"tool":"list_tabs","args":{}})).unwrap();
        let mut first_id = None;
        for _ in 0..2 {
            let mut line = String::new();
            r.read_line(&mut line).unwrap();
            let v: Value = serde_json::from_str(line.trim()).unwrap();
            if first_id.is_none() {
                first_id = v["id"].as_u64();
            }
        }
        assert_eq!(first_id, Some(2), "fast reply must arrive before slow");
        assert!(t0.elapsed() < Duration::from_millis(350).mul_f64(2.0));
    }

    #[test]
    fn fifth_inflight_is_too_many_inflight() {
        let (server, _state, sock) = fake_server(600);
        let token = server.mint_launched_token();
        let (mut s, mut r) = connect(&sock, &token);
        for i in 1..=5 {
            writeln!(s, "{}", json!({"id":i,"tool":"snapshot","args":{"tab":42}})).unwrap();
        }
        let mut codes = Vec::new();
        for _ in 0..5 {
            let mut line = String::new();
            if r.read_line(&mut line).unwrap() == 0 {
                break;
            }
            let v: Value = serde_json::from_str(line.trim()).unwrap();
            codes.push(
                v.get("error")
                    .and_then(|e| e.get("code"))
                    .and_then(|c| c.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| "ok".into()),
            );
        }
        assert!(
            codes.iter().any(|c| c == "too_many_inflight"),
            "codes: {codes:?}"
        );
    }

    #[test]
    fn hello_timeout_drops_connection() {
        let (_server, _state, sock) = fake_server(0);
        let s = UnixStream::connect(&sock).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut r = BufReader::new(s.try_clone().unwrap());
        let mut line = String::new();
        let t0 = Instant::now();
        let n = r.read_line(&mut line).unwrap_or(0);
        assert_eq!(n, 0, "hello-less connection must be dropped");
        assert!(t0.elapsed() >= Duration::from_millis(250));
    }

    #[test]
    fn page_tools_roundtrip_and_error_mapping() {
        let (server, state, sock) = fake_server(0);
        let token = server.mint_launched_token();
        let (mut s, mut r) = connect(&sock, &token); // session 1
        let mine = TabId(77);
        state.tabs.lock().unwrap().push(BridgeTabInfo {
            id: mine,
            owner: TabOwner::Agent(1),
            sleeping: false,
            title: "Mine".into(),
            url: String::new(),
        });
        let mut id = 0u64;
        let mut call_tool = |s: &mut UnixStream, r: &mut BufReader<UnixStream>, tool: &str, args: Value| {
            id += 1;
            call(s, r, json!({"id": id, "tool": tool, "args": args}))
        };
        for (tool, args) in [
            ("click", json!({"tab":77,"ref":"e1"})),
            ("type", json!({"tab":77,"ref":"e1","text":"hello"})),
            ("navigate", json!({"tab":77,"url":"https://example.com/"})),
            ("back", json!({"tab":77})),
            ("forward", json!({"tab":77})),
            (
                "wait",
                json!({"tab":77,"condition":{"kind":"text_present","value":"x"},"timeout_ms":1000}),
            ),
            ("scroll", json!({"tab":77,"target":{"page":{"dx":0,"dy":10}}})),
            ("extract", json!({"tab":77,"max_chars":100})),
        ] {
            let v = call_tool(&mut s, &mut r, tool, args);
            assert!(v.get("result").is_some(), "{tool}: {v}");
        }
        let evals = state.evals.lock().unwrap().clone();
        assert!(evals.iter().any(|e| e.contains("Click")), "{evals:?}");
        assert!(evals.iter().any(|e| e.contains("Fill")), "{evals:?}");
        assert!(evals.iter().any(|e| e.contains("Navigate")), "{evals:?}");
        assert!(evals.iter().any(|e| e.contains("Wait")), "{evals:?}");
        assert!(evals.iter().any(|e| e.contains("Scroll")), "{evals:?}");
        assert!(evals.iter().any(|e| e.contains("Extract")), "{evals:?}");
        // StaleRef surfaces with its driver code.
        let v = call_tool(&mut s, &mut r, "click", json!({"tab":77,"ref":"stale"}));
        assert_eq!(v["error"]["code"], "stale_ref", "{v}");
        // select_tab moves only the session pointer; snapshot defaults to it.
        let v = call_tool(&mut s, &mut r, "select_tab", json!({"tab":1}));
        assert!(v.get("result").is_some(), "{v}");
        let v = call_tool(&mut s, &mut r, "snapshot", json!({}));
        assert!(v.get("result").is_some(), "{v}");
        // Oversized reply is capped to the typed error.
        state.big_extract.store(true, Ordering::Relaxed);
        let v = call_tool(&mut s, &mut r, "extract", json!({"tab":77}));
        assert_eq!(v["error"]["code"], "result_too_large", "{v}");
    }

    #[test]
    fn snapshot_without_tab_or_current_is_no_tab_selected() {
        let (server, _state, sock) = fake_server(0);
        let token = server.mint_launched_token();
        let (mut s, mut r) = connect(&sock, &token);
        let v = call(&mut s, &mut r, json!({"id":1,"tool":"snapshot","args":{}}));
        assert_eq!(v["error"]["code"], "no_tab_selected");
    }
}
