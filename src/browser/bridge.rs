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
use std::net::Shutdown;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::fs::OpenOptionsExt;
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
use uuid::Uuid;

pub const MAX_CONNECTIONS: usize = 8;
pub const MAX_INFLIGHT: usize = 4;
/// Agent tabs open at once, across sessions (D-04).
pub const MAX_AGENT_TABS: usize = 5;
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
pub const MAX_LINE: usize = 256 * 1024;
/// A client that stops reading for this long loses its connection.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// One conversation per window (D-05). Minted with its launched token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConversationId(Uuid);

/// What kind of turn is active: a user message or a page summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // Summary turns begin in 04-03
pub enum TurnKind {
    Message,
    Summary,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActiveTurn {
    pub n: u64,
    pub kind: TurnKind,
}

/// Token kind in the host-side registry (D-10: the host decides a
/// session's kind from the token presented, never from client claims).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TokenKind {
    Launched { conversation: ConversationId },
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
    fn not_owner() -> Self {
        Self::new("not_owner", "tab is not owned by this session")
    }
    fn tab_asleep() -> Self {
        Self::new("tab_asleep", "user tab is asleep; ask the user to open it")
    }
    fn no_active_turn() -> Self {
        Self::new("no_active_turn", "the agent is not in a turn")
    }
    fn approval_required() -> Self {
        Self::new("approval_required", "changing a user tab requires approval")
    }
}

/// What a call intends to do with the tab (Close is stricter, D-01).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    PageOps,
    Close,
}

impl std::fmt::Display for BridgeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}
impl std::error::Error for BridgeError {}

/// The ONE enforcement point (D-01/D-02/D-10). Check order matters:
/// (a) lookup only in normal-window tabs (private/missing -> identical
/// `tab_not_found`); (b) kind/ownership — External sees only its own
/// agent tabs, every other id is byte-identical `tab_not_found`;
/// Launched may operate any visible tab but Close requires ownership
/// (`not_owner`); (c) sleeping USER tabs are `tab_asleep` for both
/// kinds (never woken here), sleeping agent tabs pass to the driver
/// wake path (D-08).
pub fn resolve_tab(
    kind: SessionKind,
    tabs: &[BridgeTabInfo],
    tab: TabId,
    access: Access,
) -> Result<BridgeTabInfo, BridgeError> {
    let info = tabs
        .iter()
        .find(|t| t.id == tab)
        .ok_or_else(BridgeError::not_found)?;
    let mine = TabOwner::Agent(kind.session());
    if kind.is_external() {
        if info.owner != mine {
            return Err(BridgeError::not_found());
        }
    } else if access == Access::Close && info.owner != mine {
        return Err(BridgeError::not_owner());
    }
    if info.owner.is_user() && info.sleeping {
        return Err(BridgeError::tab_asleep());
    }
    Ok(info.clone())
}

/// One page operation, routed to the owning window's driver.
#[derive(Debug, Clone)]
pub enum PageOp {
    Click {
        reference: RefId,
        trusted: bool,
    },
    Fill {
        reference: RefId,
        text: String,
        trusted: bool,
    },
    Navigate {
        url: String,
    },
    Back,
    Forward,
    Wait {
        condition: WaitCondition,
        timeout_ms: u64,
    },
    Scroll {
        target: ScrollTarget,
    },
    Extract {
        max_chars: Option<usize>,
    },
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
    /// Current revocation generation for a session (stamped on every
    /// bridge command; the drain re-validates it). Default 1.
    fn bridge_generation(&self, _session: u64) -> u64 {
        1
    }
    /// Revoke a session everywhere (generation bump + cancel token).
    fn revoke_session(&self, _session: u64) {}
    /// Mirror the conversation's active turn (0 = none) so queued
    /// commands stamped with a stale turn are refused at drain time.
    fn set_bridge_turn(&self, _session: u64, _turn: u64) {}
    /// Drop the turn mirror entry for a detached session.
    fn clear_bridge_turn(&self, session: u64) {
        self.set_bridge_turn(session, 0);
    }
}

/// Atomic slot counter for the 5-agent-tab limit (D-04): the count is
/// model agent tabs PLUS outstanding reservations. A reservation is
/// taken under this lock BEFORE dispatching create (the lock is
/// dropped before the create call), converts when the tab exists in
/// the model, and is released on any failure before insertion.
#[derive(Default)]
struct CreateLimiter {
    outstanding: Mutex<usize>,
}

type LiveSessions = Arc<Mutex<std::collections::HashSet<u64>>>;

fn agent_tab_count(tabs: &[BridgeTabInfo]) -> usize {
    tabs.iter()
        .filter(|t| matches!(t.owner, TabOwner::Agent(_)))
        .count()
}

fn limit_error(kind: SessionKind, tabs: &[BridgeTabInfo], live: &LiveSessions) -> BridgeError {
    if kind.is_external() {
        // No counts for External: one generic text (no oracle).
        BridgeError::new(
            "agent_tab_limit",
            "agent tab limit reached; close an agent tab first",
        )
    } else {
        let live = live.lock().unwrap();
        let ended = tabs
            .iter()
            .filter(|t| match t.owner {
                TabOwner::Agent(s) => !live.contains(&s),
                TabOwner::User => false,
            })
            .count();
        BridgeError::new(
            "agent_tab_limit",
            format!(
                "agent tab limit reached: 5 agent tabs open ({ended} from ended sessions); ask the user to close an agent tab"
            ),
        )
    }
}

impl CreateLimiter {
    fn reserve(
        &self,
        windows: &Arc<dyn BridgeWindows>,
        kind: SessionKind,
        live: &LiveSessions,
    ) -> Result<(), BridgeError> {
        let mut outstanding = self.outstanding.lock().unwrap();
        let tabs = windows.tabs();
        if agent_tab_count(&tabs) + *outstanding >= MAX_AGENT_TABS {
            return Err(limit_error(kind, &tabs, live));
        }
        *outstanding += 1;
        Ok(())
    }

    fn release(&self) {
        let mut outstanding = self.outstanding.lock().unwrap();
        *outstanding = outstanding.saturating_sub(1);
    }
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
            } => serde_json::to_value(driver.fill(tab, &reference, &text, trusted).map_err(de)?)
                .unwrap_or(Value::Null),
            PageOp::Navigate { url } => {
                serde_json::to_value(driver.navigate(tab, &url).map_err(de)?).unwrap_or(Value::Null)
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
                serde_json::to_value(driver.scroll(tab, target).map_err(de)?).unwrap_or(Value::Null)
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

    fn bridge_generation(&self, session: u64) -> u64 {
        let entries = self.entries.lock().unwrap();
        entries
            .first()
            .map(|e| e.driver.bridge_generation(session))
            .unwrap_or(1)
    }

    fn revoke_session(&self, session: u64) {
        let entries = self.entries.lock().unwrap();
        for e in entries.iter() {
            e.driver.revoke_bridge_session(session);
        }
    }

    fn set_bridge_turn(&self, session: u64, turn: u64) {
        let entries = self.entries.lock().unwrap();
        for e in entries.iter() {
            e.driver.set_bridge_turn(session, turn);
        }
    }

    fn clear_bridge_turn(&self, session: u64) {
        let entries = self.entries.lock().unwrap();
        for e in entries.iter() {
            e.driver.clear_bridge_turn(session);
        }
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

#[derive(Default)]
struct ConversationState {
    active_turn: Option<ActiveTurn>,
    /// D-03 answers per user tab (filled in 04-03).
    #[allow(dead_code)]
    answers: HashMap<TabId, bool>,
    last_turn: u64,
    /// Debug-only harness exemption; never settable from IPC or config.
    #[cfg(debug_assertions)]
    allow_all: bool,
}

#[derive(Default)]
struct HubInner {
    conversations: HashMap<ConversationId, ConversationState>,
    sessions: HashMap<u64, ConversationId>,
}

type RevokeHook = Arc<dyn Fn(Vec<u64>) + Send + Sync>;

/// Shared conversation state: baked into the bridge server and cloned to
/// the ACP client so both see the same active turn and token binding.
#[derive(Clone, Default)]
pub struct ConversationHub {
    inner: Arc<Mutex<HubInner>>,
    tokens: TokenRegistry,
    windows: Arc<Mutex<Option<Arc<dyn BridgeWindows>>>>,
    /// Set by BridgeServer: called with the revoked session ids so
    /// every attached launched connection is closed (socket EOF makes
    /// a revoked lume-mcp exit on its own, even in a foreign group).
    on_revoke: Arc<Mutex<Option<RevokeHook>>>,
}

impl ConversationHub {
    /// Write the mirror for one conversation. MUST be called with the
    /// inner lock held: state change + mirror write are one ordered
    /// step, so a concurrent begin/stop can never leave an older value
    /// written last. Lock order: inner > windows-registry entries >
    /// driver shared maps; no path holding those locks calls the hub.
    fn write_mirror_locked(&self, inner: &HubInner, conversation: ConversationId) {
        let Some(windows) = self.windows.lock().unwrap().clone() else {
            return;
        };
        let turn = inner
            .conversations
            .get(&conversation)
            .and_then(|s| s.active_turn)
            .map(|t| t.n)
            .unwrap_or(0);
        for (session, conv) in inner.sessions.iter() {
            if *conv == conversation {
                windows.set_bridge_turn(*session, turn);
            }
        }
    }

    /// Sync every attached session's mirror to `windows` (used when a
    /// window registers after turns have already begun).
    fn mirror_all(&self, windows: &Arc<dyn BridgeWindows>) {
        let inner = self.inner.lock().unwrap();
        for (session, conv) in inner.sessions.iter() {
            let turn = inner
                .conversations
                .get(conv)
                .and_then(|s| s.active_turn)
                .map(|t| t.n)
                .unwrap_or(0);
            windows.set_bridge_turn(*session, turn);
        }
    }
    pub fn mint_launched(&self) -> (ConversationId, String) {
        let conversation = ConversationId(Uuid::new_v4());
        let token = Uuid::new_v4().to_string();
        self.tokens
            .lock()
            .unwrap()
            .insert(token.clone(), TokenKind::Launched { conversation });
        self.inner
            .lock()
            .unwrap()
            .conversations
            .insert(conversation, ConversationState::default());
        (conversation, token)
    }

    fn attach_session(&self, session: u64, conversation: ConversationId) -> bool {
        let mut inner = self.inner.lock().unwrap();
        if !inner.conversations.contains_key(&conversation) {
            return false;
        }
        inner.sessions.insert(session, conversation);
        self.write_mirror_locked(&inner, conversation);
        true
    }

    fn detach_session(&self, session: u64) {
        self.inner.lock().unwrap().sessions.remove(&session);
        if let Some(windows) = self.windows.lock().unwrap().clone() {
            windows.clear_bridge_turn(session);
        }
    }

    pub fn conversation_for(&self, session: u64) -> Option<ConversationId> {
        self.inner.lock().unwrap().sessions.get(&session).copied()
    }

    pub fn begin_turn(
        &self,
        conversation: ConversationId,
        kind: TurnKind,
    ) -> Result<u64, BridgeError> {
        let mut inner = self.inner.lock().unwrap();
        let state = inner
            .conversations
            .get_mut(&conversation)
            .ok_or_else(|| BridgeError::new("internal", "unknown conversation"))?;
        if let Some(active) = state.active_turn {
            return Err(BridgeError::new(
                "internal",
                format!("turn {} already active", active.n),
            ));
        }
        state.last_turn += 1;
        let n = state.last_turn;
        state.active_turn = Some(ActiveTurn { n, kind });
        self.write_mirror_locked(&inner, conversation);
        Ok(n)
    }

    pub fn end_turn(&self, conversation: ConversationId, n: u64) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(state) = inner.conversations.get_mut(&conversation)
            && state.active_turn.map(|t| t.n) == Some(n)
        {
            state.active_turn = None;
        }
        self.write_mirror_locked(&inner, conversation);
    }

    pub fn clear_turn_on_stop(&self, conversation: ConversationId) {
        let mut inner = self.inner.lock().unwrap();
        if let Some(state) = inner.conversations.get_mut(&conversation) {
            state.active_turn = None;
        }
        self.write_mirror_locked(&inner, conversation);
    }

    pub fn active_turn(&self, conversation: ConversationId) -> Option<ActiveTurn> {
        self.inner
            .lock()
            .unwrap()
            .conversations
            .get(&conversation)
            .and_then(|s| s.active_turn)
    }

    /// Summary flag helper (04-03 uses the kind for summary-turn refusal).
    #[allow(dead_code)]
    pub fn active_turn_kind(&self, conversation: ConversationId) -> Option<TurnKind> {
        self.active_turn(conversation).map(|t| t.kind)
    }

    /// Revalidation helper: a call stamped with `turn` is stale when the
    /// conversation has no active turn or a different one.
    #[allow(dead_code)] // test-fake revalidation; production checks live in DriverShared
    pub fn turn_refusal(&self, session: u64, turn: u64) -> Option<BridgeError> {
        let conversation = self.conversation_for(session)?;
        match self.active_turn(conversation) {
            Some(active) if active.n == turn => None,
            _ => Some(BridgeError::no_active_turn()),
        }
    }

    /// True only for the debug-only harness conversation (allow-all flag).
    pub fn allows_user_changes(&self, conversation: ConversationId) -> bool {
        #[cfg(debug_assertions)]
        {
            self.inner
                .lock()
                .unwrap()
                .conversations
                .get(&conversation)
                .is_some_and(|s| s.allow_all)
        }
        #[cfg(not(debug_assertions))]
        {
            let _ = conversation;
            false
        }
    }

    #[cfg(debug_assertions)]
    pub fn set_allow_all(&self, conversation: ConversationId) {
        if let Some(state) = self
            .inner
            .lock()
            .unwrap()
            .conversations
            .get_mut(&conversation)
        {
            state.allow_all = true;
        }
    }

    fn revoke(&self, conversation: ConversationId) -> Vec<u64> {
        self.tokens.lock().unwrap().retain(
            |_, k| !matches!(k, TokenKind::Launched { conversation: c } if *c == conversation),
        );
        let mut inner = self.inner.lock().unwrap();
        inner.conversations.remove(&conversation);
        let sessions: Vec<u64> = inner
            .sessions
            .iter()
            .filter(|(_, c)| **c == conversation)
            .map(|(s, _)| *s)
            .collect();
        for s in &sessions {
            inner.sessions.remove(s);
        }
        sessions
    }

    /// Full revocation: token + state dropped (above), then every
    /// attached session's generation bumped and mirror cleared via the
    /// windows surface. Idempotent.
    pub fn revoke_full(&self, conversation: ConversationId) -> Vec<u64> {
        let sessions = self.revoke(conversation);
        if let Some(windows) = self.windows.lock().unwrap().clone() {
            for session in &sessions {
                windows.clear_bridge_turn(*session);
                windows.revoke_session(*session);
            }
        }
        if let Some(hook) = self.on_revoke.lock().unwrap().clone() {
            hook(sessions.clone());
        }
        sessions
    }

    pub fn set_revoke_hook(&self, hook: RevokeHook) {
        *self.on_revoke.lock().unwrap() = Some(hook);
    }
}

pub struct BridgeServer {
    socket_path: PathBuf,
    tokens: TokenRegistry,
    conversations: ConversationHub,
    windows: Arc<dyn BridgeWindows>,
    registry: Option<Arc<WindowRegistry>>,
    shutdown: Arc<AtomicBool>,
    accept_handle: Option<std::thread::JoinHandle<()>>,
    limiter: Arc<CreateLimiter>,
    live_sessions: LiveSessions,
    /// False on a second instance when a live host already owns the
    /// socket: never bind/unlink/write external.json (T-03-08).
    owns_socket: bool,
    external_on: Arc<AtomicBool>,
    external_token: Arc<Mutex<Option<String>>>,
    /// Live External connections (session -> shutdown handle) so
    /// toggle-off can close them immediately (D-09).
    external_conns: Arc<Mutex<HashMap<u64, UnixStream>>>,
    /// Live Launched connections (session -> shutdown handle) so
    /// conversation revocation closes them (socket EOF -> lume-mcp
    /// exits within 1 s, no group kill needed).
    launched_conns: Arc<Mutex<HashMap<u64, UnixStream>>>,
    /// Discovery file path (sibling of the socket: runtime dir in prod).
    external_path: PathBuf,
}

fn external_path_for(socket_path: &std::path::Path) -> PathBuf {
    socket_path
        .parent()
        .map(|d| d.join("external.json"))
        .unwrap_or_else(|| PathBuf::from("external.json"))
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
        // Stale-socket probe: a live host answering means this is a
        // second instance — do not bind, unlink, or touch its files.
        if socket_path.exists() && UnixStream::connect(&socket_path).is_ok() {
            let tokens: TokenRegistry = Arc::new(Mutex::new(HashMap::new()));
            return Ok(Self {
                external_path: external_path_for(&socket_path),
                socket_path,
                conversations: ConversationHub {
                    inner: Arc::default(),
                    tokens: tokens.clone(),
                    windows: Arc::default(),
                    on_revoke: Arc::default(),
                },
                tokens,
                windows,
                registry: None,
                shutdown: Arc::new(AtomicBool::new(false)),
                accept_handle: None,
                limiter: Arc::new(CreateLimiter::default()),
                live_sessions: Arc::new(Mutex::new(std::collections::HashSet::new())),
                owns_socket: false,
                external_on: Arc::new(AtomicBool::new(false)),
                external_token: Arc::new(Mutex::new(None)),
                external_conns: Arc::new(Mutex::new(HashMap::new())),
                launched_conns: Arc::new(Mutex::new(HashMap::new())),
            });
        }
        let _ = std::fs::remove_file(&socket_path);
        // Access starts off every launch (D-09): a stale discovery
        // file from a crashed owner must not survive into this launch.
        let _ = std::fs::remove_file(external_path_for(&socket_path));
        let listener = UnixListener::bind(&socket_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600));
        }
        let tokens: TokenRegistry = Arc::new(Mutex::new(HashMap::new()));
        let server = Self {
            socket_path: socket_path.clone(),
            conversations: ConversationHub {
                inner: Arc::default(),
                tokens: tokens.clone(),
                windows: Arc::default(),
                on_revoke: Arc::default(),
            },
            tokens,
            windows,
            registry: None,
            shutdown: Arc::new(AtomicBool::new(false)),
            accept_handle: None,
            limiter: Arc::new(CreateLimiter::default()),
            live_sessions: Arc::new(Mutex::new(std::collections::HashSet::new())),
            owns_socket: true,
            external_on: Arc::new(AtomicBool::new(false)),
            external_token: Arc::new(Mutex::new(None)),
            external_conns: Arc::new(Mutex::new(HashMap::new())),
            launched_conns: Arc::new(Mutex::new(HashMap::new())),
            external_path: external_path_for(&socket_path),
        };
        *server.conversations.windows.lock().unwrap() = Some(server.windows.clone());
        {
            let launched_conns = server.launched_conns.clone();
            server
                .conversations
                .set_revoke_hook(Arc::new(move |sessions| {
                    for session in sessions {
                        if let Some(stream) = launched_conns.lock().unwrap().remove(&session) {
                            let _ = stream.shutdown(Shutdown::Both);
                        }
                    }
                }));
        }
        let tokens = server.tokens.clone();
        let conversations = server.conversations.clone();
        let windows = server.windows.clone();
        let limiter = server.limiter.clone();
        let live_sessions = server.live_sessions.clone();
        let external_conns = server.external_conns.clone();
        let launched_conns = server.launched_conns.clone();
        let shutdown = server.shutdown.clone();
        let next_session = Arc::new(AtomicU64::new(1));
        let conns = Arc::new(AtomicUsize::new(0));
        let handle = std::thread::Builder::new()
            .name("lume-bridge-accept".into())
            .spawn(move || {
                accept_loop(
                    listener,
                    tokens,
                    conversations,
                    windows,
                    limiter,
                    live_sessions,
                    external_conns,
                    launched_conns,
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

    /// True only for the instance that bound the socket (Plan 03
    /// external-toggle seam reads this flag).
    #[allow(dead_code)] // Plan 03 seam (debug harness print uses it today)
    pub fn owns_socket(&self) -> bool {
        self.owns_socket
    }

    /// Revoke a session: bump its generation + flip its cancellation
    /// token in every window driver, and forget it as live. Queued
    /// commands stamped with the old generation never execute.
    #[allow(dead_code)] // Plan 03 toggle-off / token-expiry seam
    pub fn revoke_session(&self, session: u64) {
        self.windows.revoke_session(session);
        self.live_sessions.lock().unwrap().remove(&session);
    }

    /// Mint a launched conversation: creates the conversation state, binds a
    /// fresh token to it, and returns both (the token is never logged).
    #[allow(dead_code)] // debug harness (main.rs) + tests; hub path used in release
    pub fn mint_launched_conversation(&self) -> (ConversationId, String) {
        self.conversations.mint_launched()
    }

    #[allow(dead_code)] // 04-02 window wiring seam
    pub fn conversation_hub(&self) -> ConversationHub {
        self.conversations.clone()
    }

    #[allow(dead_code)] // debug harness (main.rs) + tests
    pub fn begin_turn(
        &self,
        conversation: ConversationId,
        kind: TurnKind,
    ) -> Result<u64, BridgeError> {
        self.conversations.begin_turn(conversation, kind)
    }

    #[allow(dead_code)]
    pub fn end_turn(&self, conversation: ConversationId, n: u64) {
        self.conversations.end_turn(conversation, n);
    }

    #[allow(dead_code)] // 04-02 Stop wiring calls these via the hub/server
    pub fn clear_turn_on_stop(&self, conversation: ConversationId) {
        self.conversations.clear_turn_on_stop(conversation);
    }

    #[allow(dead_code)]
    pub fn active_turn(&self, conversation: ConversationId) -> Option<ActiveTurn> {
        self.conversations.active_turn(conversation)
    }

    #[cfg(debug_assertions)]
    pub fn set_harness_allow_all(&self, conversation: ConversationId) {
        self.conversations.set_allow_all(conversation);
    }

    /// Revoke a conversation: delete its token, drop its state, and revoke
    /// every bridge session attached to it.
    #[allow(dead_code)] // 04-02 teardown hooks call this
    pub fn revoke_conversation(&self, conversation: ConversationId) {
        let sessions = self.conversations.revoke_full(conversation);
        for session in sessions {
            self.live_sessions.lock().unwrap().remove(&session);
        }
    }

    /// Plan 03's external-access toggle registers its token here.
    #[allow(dead_code)] // release: debug harness is the only caller
    pub fn register_external_token(&self, token: impl Into<String>) {
        self.tokens
            .lock()
            .unwrap()
            .insert(token.into(), TokenKind::External);
    }

    #[allow(dead_code)] // test/UAT seam
    pub fn external_access_on(&self) -> bool {
        self.external_on.load(Ordering::Relaxed)
    }

    /// Discovery file path (owner-written only; `external.json`).
    #[allow(dead_code)] // test/UAT seam
    pub fn external_path(&self) -> &std::path::Path {
        &self.external_path
    }

    /// D-09/D-10 toggle. Owner only: a non-owner is a no-op returning
    /// false. Enable mints a fresh token and writes external.json
    /// 0600 from creation. Disable revokes every External token,
    /// bumps live External sessions' generations (queued actions
    /// never execute), closes live External connections, and deletes
    /// the file. Created agent tabs stay open (D-08).
    pub fn set_external_access(&self, on: bool) -> bool {
        if !self.owns_socket {
            return false;
        }
        if on {
            if self.external_on.load(Ordering::Relaxed) {
                return true;
            }
            let token = uuid::Uuid::new_v4().to_string();
            // 0600 from the start: create_new with mode, never a
            // wider-permission window holding the token.
            let _ = std::fs::remove_file(&self.external_path);
            let body = json!({
                "socket": self.socket_path.to_string_lossy(),
                "token": token,
            })
            .to_string();
            let written = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&self.external_path)
                .and_then(|mut f| f.write_all(body.as_bytes()));
            match written {
                Ok(()) => {
                    self.tokens
                        .lock()
                        .unwrap()
                        .insert(token.clone(), TokenKind::External);
                    *self.external_token.lock().unwrap() = Some(token);
                    self.external_on.store(true, Ordering::Relaxed);
                    true
                }
                Err(e) => {
                    tracing::warn!("external.json write failed: {e}");
                    let _ = std::fs::remove_file(&self.external_path);
                    false
                }
            }
        } else {
            self.external_on.store(false, Ordering::Relaxed);
            *self.external_token.lock().unwrap() = None;
            self.tokens
                .lock()
                .unwrap()
                .retain(|_, k| *k != TokenKind::External);
            // Revoke first (generation bump stops queued page
            // actions), then close the connections.
            let conns: Vec<(u64, UnixStream)> =
                self.external_conns.lock().unwrap().drain().collect();
            for (session, stream) in conns {
                self.revoke_session(session);
                let _ = stream.shutdown(Shutdown::Both);
            }
            let _ = std::fs::remove_file(&self.external_path);
            false
        }
    }

    pub fn register_window(
        &self,
        driver: JsPageDriver,
        snapshot: Arc<dyn Fn() -> Vec<BridgeTabInfo> + Send + Sync>,
    ) -> Option<u64> {
        let id = self.registry.as_ref().map(|r| r.register(driver, snapshot));
        if id.is_some() {
            // A window registering after turns began starts with
            // mirror 0 in its drivers; sync all sessions now.
            self.conversations.mirror_all(&self.windows);
        }
        id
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
        // Wake the accept thread. If the socket file is gone nothing can
        // wake it, so joining would hang the quit: let process exit end it.
        if self.owns_socket
            && UnixStream::connect(&self.socket_path).is_ok()
            && let Some(h) = self.accept_handle.take()
        {
            let _ = h.join();
        }
        // Only the owner ever unlinks the socket (T-03-08) or
        // deletes the discovery file.
        if self.owns_socket {
            let _ = std::fs::remove_file(&self.socket_path);
            let _ = std::fs::remove_file(&self.external_path);
        }
    }
}

#[allow(clippy::too_many_arguments)] // one Arc per shared bridge state
fn accept_loop(
    listener: UnixListener,
    tokens: TokenRegistry,
    conversations: ConversationHub,
    windows: Arc<dyn BridgeWindows>,
    limiter: Arc<CreateLimiter>,
    live_sessions: LiveSessions,
    external_conns: Arc<Mutex<HashMap<u64, UnixStream>>>,
    launched_conns: Arc<Mutex<HashMap<u64, UnixStream>>>,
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
        let conversations = conversations.clone();
        let windows = windows.clone();
        let limiter = limiter.clone();
        let live_sessions = live_sessions.clone();
        let external_conns = external_conns.clone();
        let launched_conns = launched_conns.clone();
        let next_session = next_session.clone();
        let conns = conns.clone();
        let _ = std::thread::Builder::new()
            .name("lume-bridge-conn".into())
            .spawn(move || {
                handle_connection(
                    stream,
                    tokens,
                    conversations,
                    windows,
                    limiter,
                    live_sessions,
                    external_conns,
                    launched_conns,
                    next_session,
                    hello_timeout,
                );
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

#[allow(clippy::too_many_arguments)] // one Arc per shared bridge state
fn handle_connection(
    stream: UnixStream,
    tokens: TokenRegistry,
    conversations: ConversationHub,
    windows: Arc<dyn BridgeWindows>,
    limiter: Arc<CreateLimiter>,
    live_sessions: LiveSessions,
    external_conns: Arc<Mutex<HashMap<u64, UnixStream>>>,
    launched_conns: Arc<Mutex<HashMap<u64, UnixStream>>>,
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
        TokenKind::Launched { conversation } => {
            // A second connection presenting the same token shares the
            // conversation; a revoked conversation's token authenticates
            // nothing (token is removed on revoke).
            if !conversations.attach_session(session_id, conversation) {
                return;
            }
            SessionKind::Launched {
                session: session_id,
            }
        }
        TokenKind::External => SessionKind::External {
            session: session_id,
        },
    };
    let _ = reader.get_ref().set_read_timeout(None);
    let _ = reader.get_ref().set_write_timeout(Some(WRITE_TIMEOUT));
    {
        let mut w = writer.lock().unwrap();
        let _ = writeln!(
            w,
            "{}",
            json!({"ok":true,"session":session_id,"kind":if kind.is_external(){"external"}else{"launched"}})
        );
        let _ = w.flush();
    }
    if !kind.is_external()
        && let Ok(shutdown_stream) = reader.get_ref().try_clone()
    {
        // Revocation closes launched connections (socket EOF), so a
        // revoked lume-mcp exits on its own within 1 s.
        launched_conns
            .lock()
            .unwrap()
            .insert(session_id, shutdown_stream);
    }
    if kind.is_external() {
        // No shutdown handle means toggle-off could not cut this
        // connection, so refuse it.
        let Ok(shutdown_stream) = reader.get_ref().try_clone() else {
            return;
        };
        external_conns
            .lock()
            .unwrap()
            .insert(session_id, shutdown_stream);
        // Toggle-off drops the tokens BEFORE draining external_conns: a
        // hello that raced it registers too late to be drained, but
        // then finds its token gone here.
        if !tokens.lock().unwrap().contains_key(token) {
            external_conns.lock().unwrap().remove(&session_id);
            return;
        }
    }
    live_sessions.lock().unwrap().insert(session_id);
    let mut conn = ConnectionState {
        kind,
        current: None,
        generation: windows.bridge_generation(session_id),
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
        let conversations = conversations.clone();
        let limiter = limiter.clone();
        let live_sessions = live_sessions.clone();
        let writer2 = writer.clone();
        let inflight2 = inflight.clone();
        let current = *shared_current.lock().unwrap();
        let generation = conn.generation;
        let shared_current2 = shared_current.clone();
        let spawned = std::thread::Builder::new()
            .name("lume-bridge-call".into())
            .spawn(move || {
                let (reply, update) = dispatch(
                    &windows,
                    &limiter,
                    &live_sessions,
                    &conversations,
                    conn.kind,
                    &req,
                    current,
                    generation,
                );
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
    // Disconnect cleanup revokes the session: queued commands stamped
    // with its generation are refused at drain time, never executed.
    windows.revoke_session(session_id);
    live_sessions.lock().unwrap().remove(&session_id);
    conversations.detach_session(session_id);
    external_conns.lock().unwrap().remove(&session_id);
    launched_conns.lock().unwrap().remove(&session_id);
    let _ = &mut conn;
}

fn write_line(writer: &Arc<Mutex<UnixStream>>, v: Value) {
    let mut w = writer.lock().unwrap();
    // A failed write may have sent half a line: the stream is unusable,
    // and closing it also ends the reader loop, freeing the slot.
    if writeln!(w, "{v}").is_err() {
        let _ = w.shutdown(Shutdown::Both);
    }
}

struct ConnectionState {
    kind: SessionKind,
    current: Option<TabId>,
    generation: u64,
}

fn ctx_for(
    kind: SessionKind,
    generation: u64,
    turn: u64,
    access: BridgeAccess,
    no_wake: bool,
) -> BridgeCtx {
    BridgeCtx {
        generation,
        turn,
        no_wake,
        session: kind.session(),
        access,
        external: kind.is_external(),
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
) -> Result<(TabId, BridgeTabInfo), BridgeError> {
    let tab = pick_tab(req, current)?;
    let info = resolve_tab(kind, &windows.tabs(), tab, Access::PageOps)?;
    Ok((tab, info))
}

fn check_url(kind: SessionKind, url: &str) -> Result<(), BridgeError> {
    let external_file =
        kind.is_external() && url::Url::parse(url).is_ok_and(|u| u.scheme() == "file");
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

#[allow(clippy::too_many_arguments)]
fn dispatch(
    windows: &Arc<dyn BridgeWindows>,
    limiter: &Arc<CreateLimiter>,
    live_sessions: &LiveSessions,
    hub: &ConversationHub,
    kind: SessionKind,
    req: &Value,
    current: Option<TabId>,
    generation: u64,
) -> (Value, CurrentUpdate) {
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    match dispatch_inner(
        windows,
        limiter,
        live_sessions,
        hub,
        kind,
        req,
        current,
        generation,
    ) {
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

/// The user may take an external agent's tab over while a call runs
/// (D-11): its result, or error, may then describe the user's page.
fn recheck_owner(
    windows: &Arc<dyn BridgeWindows>,
    kind: SessionKind,
    tab: TabId,
) -> Result<(), BridgeError> {
    if kind.is_external() {
        resolve_tab(kind, &windows.tabs(), tab, Access::PageOps)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn dispatch_inner(
    windows: &Arc<dyn BridgeWindows>,
    limiter: &Arc<CreateLimiter>,
    live_sessions: &LiveSessions,
    hub: &ConversationHub,
    kind: SessionKind,
    req: &Value,
    current: Option<TabId>,
    generation: u64,
) -> Result<(Value, CurrentUpdate), BridgeError> {
    // Launched sessions only act inside an active turn; ctx_for stamps the
    // conversation's active turn generation, never a blind "current" one.
    // External sessions keep today's stamping (turn 0) unchanged.
    let launched = if kind.is_external() {
        None
    } else {
        let conversation = hub
            .conversation_for(kind.session())
            .ok_or_else(BridgeError::no_active_turn)?;
        let active = hub
            .active_turn(conversation)
            .ok_or_else(BridgeError::no_active_turn)?;
        Some((conversation, active.n))
    };
    let turn = launched.map(|(_, n)| n).unwrap_or(0);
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
            // Reserve BEFORE dispatch (guard dropped inside reserve);
            // the reservation converts once the tab exists in the
            // model and is released on pre-insert failure. A timeout
            // AFTER insertion leaves the model count carrying the tab,
            // so releasing the reservation neither leaks nor doubles.
            limiter.reserve(windows, kind, live_sessions)?;
            let ctx = ctx_for(kind, generation, turn, BridgeAccess::PageOps, false);
            let result = windows.create_background(kind.session(), url, ctx);
            limiter.release();
            let id = result?;
            Ok((json!({"tab": id.0}), CurrentUpdate::Set(id)))
        }
        "select_tab" => {
            let tab = pick_tab(req, current)?;
            resolve_tab(kind, &windows.tabs(), tab, Access::PageOps)?;
            Ok((json!({"selected": tab.0}), CurrentUpdate::Set(tab)))
        }
        "snapshot" => {
            let (tab, info) = resolve_page(windows, kind, req, current)?;
            let ctx = ctx_for(
                kind,
                generation,
                turn,
                BridgeAccess::PageOps,
                info.owner.is_user(),
            );
            let snap = windows.snapshot(tab, ctx);
            recheck_owner(windows, kind, tab)?;
            let snap = snap?;
            Ok((
                serde_json::to_value(&snap).unwrap_or(Value::Null),
                CurrentUpdate::Keep,
            ))
        }
        "click" | "type" | "navigate" | "back" | "forward" | "wait" | "scroll" | "extract" => {
            let (tab, info) = resolve_page(windows, kind, req, current)?;
            let changing = matches!(tool, "click" | "type" | "navigate" | "back" | "forward");
            if changing && !kind.is_external() && info.owner.is_user() {
                let (conversation, _) = launched.expect("launched checked above");
                if !hub.allows_user_changes(conversation) {
                    // 04-03 replaces this refusal with the D-03 question.
                    return Err(BridgeError::approval_required());
                }
            }
            let args = req.get("args").cloned().unwrap_or(Value::Null);
            let trusted = args
                .get("trusted")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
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
                    timeout_ms: args.get("timeout_ms").and_then(|t| t.as_u64()).unwrap_or(0),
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
                    max_chars: args
                        .get("max_chars")
                        .and_then(|m| m.as_u64())
                        .map(|m| m as usize),
                },
            };
            let ctx = ctx_for(
                kind,
                generation,
                turn,
                BridgeAccess::PageOps,
                info.owner.is_user(),
            );
            let value = windows.page_op(tab, ctx, op);
            recheck_owner(windows, kind, tab)?;
            Ok((value?, CurrentUpdate::Keep))
        }
        "close_tab" => {
            let tab = pick_tab(req, current)?;
            let tabs = windows.tabs();
            resolve_tab(kind, &tabs, tab, Access::Close)?;
            let ctx = ctx_for(kind, generation, turn, BridgeAccess::Close, false);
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
        slow_ms: AtomicU64,
        evals: Mutex<Vec<String>>,
        big_extract: AtomicBool,
        fail_create: AtomicBool,
        insert_then_fail_create: AtomicBool,
        slow_create: AtomicBool,
        gens: Mutex<HashMap<u64, u64>>,
        hub: Mutex<Option<ConversationHub>>,
        seen_turns: Mutex<Vec<u64>>,
        turn_mirror: Mutex<HashMap<u64, u64>>,
    }

    struct FakeWindows {
        state: Arc<FakeState>,
    }

    impl BridgeWindows for FakeWindows {
        fn tabs(&self) -> Vec<BridgeTabInfo> {
            self.state.tabs.lock().unwrap().clone()
        }
        fn snapshot(&self, tab: TabId, _ctx: BridgeCtx) -> Result<Snapshot, BridgeError> {
            if self.state.slow_ms.load(Ordering::Relaxed) > 0 && tab.0 == 42 {
                std::thread::sleep(Duration::from_millis(
                    self.state.slow_ms.load(Ordering::Relaxed),
                ));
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
        fn bridge_generation(&self, session: u64) -> u64 {
            *self.state.gens.lock().unwrap().entry(session).or_insert(1)
        }
        fn revoke_session(&self, session: u64) {
            *self.state.gens.lock().unwrap().entry(session).or_insert(1) += 1;
        }
        fn set_bridge_turn(&self, session: u64, turn: u64) {
            self.state.turn_mirror.lock().unwrap().insert(session, turn);
        }
        fn clear_bridge_turn(&self, session: u64) {
            self.state.turn_mirror.lock().unwrap().remove(&session);
        }
        fn page_op(&self, tab: TabId, ctx: BridgeCtx, op: PageOp) -> Result<Value, BridgeError> {
            if !self.tabs().iter().any(|t| t.id == tab) {
                return Err(BridgeError::not_found());
            }
            // Slow ops model time queued before the drain evaluates:
            // revocation landing meanwhile refuses before any eval.
            if self.state.slow_ms.load(Ordering::Relaxed) > 0 {
                std::thread::sleep(Duration::from_millis(
                    self.state.slow_ms.load(Ordering::Relaxed),
                ));
            }
            if ctx.generation != self.bridge_generation(ctx.session) {
                return Err(BridgeError::new("revoked", "session revoked"));
            }
            if !ctx.external
                && let Some(hub) = self.state.hub.lock().unwrap().clone()
                && let Some(e) = hub.turn_refusal(ctx.session, ctx.turn)
            {
                return Err(e);
            }
            self.state.seen_turns.lock().unwrap().push(ctx.turn);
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
            if self.state.slow_create.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(150));
            }
            let id = TabId(100 + self.state.tabs.lock().unwrap().len() as u64);
            self.state.tabs.lock().unwrap().push(BridgeTabInfo {
                id,
                owner: TabOwner::Agent(owner_session),
                sleeping: false,
                title: "New Tab".into(),
                url: String::new(),
            });
            if self.state.insert_then_fail_create.load(Ordering::Relaxed) {
                return Err(BridgeError::new("timeout", "timed out"));
            }
            Ok(id)
        }
        fn close_tab(&self, tab: TabId, _ctx: BridgeCtx) -> Result<(), BridgeError> {
            self.state.tabs.lock().unwrap().retain(|t| t.id != tab);
            Ok(())
        }
    }

    fn fake_server(slow_ms: u64) -> (BridgeServer, Arc<FakeState>, PathBuf) {
        fake_server_with_hello(slow_ms, Duration::from_millis(300))
    }

    fn fake_server_with_hello(
        slow_ms: u64,
        hello_timeout: Duration,
    ) -> (BridgeServer, Arc<FakeState>, PathBuf) {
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
            slow_ms: AtomicU64::new(slow_ms),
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
            hello_timeout,
        )
        .unwrap();
        *state.hub.lock().unwrap() = Some(server.conversation_hub());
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

    fn bt(id: u64, owner: TabOwner, sleeping: bool) -> BridgeTabInfo {
        BridgeTabInfo {
            id: TabId(id),
            owner,
            sleeping,
            title: String::new(),
            url: String::new(),
        }
    }

    #[test]
    fn resolve_matrix_launched_and_external() {
        // ids: 1 user, 2 agent(5)=ext-own/launched-foreign, 3 agent(1),
        // 4 sleeping user, 5 sleeping agent(5), 9 missing (private ids
        // are simply absent from the normal-window registry).
        let tabs = vec![
            bt(1, TabOwner::User, false),
            bt(2, TabOwner::Agent(5), false),
            bt(3, TabOwner::Agent(1), false),
            bt(4, TabOwner::User, true),
            bt(5, TabOwner::Agent(5), true),
        ];
        let ext = SessionKind::External { session: 5 };
        let launched = SessionKind::Launched { session: 1 };
        // External: own tabs only (incl. sleeping own agent tab).
        for access in [Access::PageOps, Access::Close] {
            assert!(resolve_tab(ext, &tabs, TabId(2), access).is_ok());
            assert!(resolve_tab(ext, &tabs, TabId(5), access).is_ok());
        }
        // External non-owned: byte-identical code AND message.
        let mut messages = Vec::new();
        for id in [1u64, 3, 4, 9] {
            for access in [Access::PageOps, Access::Close] {
                let e = resolve_tab(ext, &tabs, TabId(id), access).unwrap_err();
                assert_eq!(e.code, "tab_not_found", "ext id={id} {access:?}");
                messages.push(e.message.clone());
            }
        }
        assert!(
            messages.iter().all(|m| *m == messages[0]),
            "external messages differ: {messages:?}"
        );
        // External probing one-past-a-real-id changes nothing.
        let a = resolve_tab(ext, &tabs, TabId(2), Access::PageOps).unwrap();
        assert_eq!(a.id, TabId(2));
        // Launched: page-ops on any visible tab except sleeping user.
        for id in [1u64, 2, 3, 5] {
            assert!(
                resolve_tab(launched, &tabs, TabId(id), Access::PageOps).is_ok(),
                "launched page-op id={id}"
            );
        }
        assert_eq!(
            resolve_tab(launched, &tabs, TabId(4), Access::PageOps)
                .unwrap_err()
                .code,
            "tab_asleep"
        );
        assert_eq!(
            resolve_tab(ext, &tabs, TabId(4), Access::PageOps)
                .unwrap_err()
                .code,
            "tab_not_found",
            "external must not learn a user tab is asleep"
        );
        assert_eq!(
            resolve_tab(launched, &tabs, TabId(9), Access::PageOps)
                .unwrap_err()
                .code,
            "tab_not_found"
        );
        // Launched Close: only own agent tabs; distinct not_owner.
        assert!(resolve_tab(launched, &tabs, TabId(3), Access::Close).is_ok());
        for id in [1u64, 2, 4] {
            assert_eq!(
                resolve_tab(launched, &tabs, TabId(id), Access::Close)
                    .unwrap_err()
                    .code,
                "not_owner",
                "launched close id={id}"
            );
        }
        assert_eq!(
            resolve_tab(launched, &tabs, TabId(9), Access::Close)
                .unwrap_err()
                .code,
            "tab_not_found"
        );
    }

    #[test]
    fn list_create_snapshot_roundtrip_and_second_hello_rejected() {
        let (server, _state, sock) = fake_server(0);
        let (conversation, token) = server.mint_launched_conversation();
        server.begin_turn(conversation, TurnKind::Message).unwrap();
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
        server.end_turn(conversation, 1);
    }

    #[test]
    fn takeover_during_a_call_hides_its_result_from_external_only() {
        for (kind, hidden) in [
            (SessionKind::External { session: 5 }, true),
            (SessionKind::Launched { session: 5 }, false),
        ] {
            let (fake, state, hub, _conv) = direct_fake(vec![bt(3, TabOwner::Agent(5), false)]);
            let windows: Arc<dyn BridgeWindows> = fake;
            state.slow_ms.store(200, Ordering::Relaxed);
            let taker = {
                let state = state.clone();
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(60));
                    state.tabs.lock().unwrap()[0].owner = TabOwner::User;
                })
            };
            let req =
                json!({"id":1,"tool":"navigate","args":{"tab":3,"url":"https://example.com/"}});
            let (v, _) = dispatch(
                &windows,
                &Arc::new(CreateLimiter::default()),
                &LiveSessions::default(),
                &hub,
                kind,
                &req,
                None,
                1,
            );
            taker.join().unwrap();
            assert_eq!(v["error"]["code"] == "tab_not_found", hidden, "{v}");
            assert_eq!(v.to_string().contains("example.com"), !hidden, "{v}");
        }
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
        let (conversation, token) = server.mint_launched_conversation();
        server.begin_turn(conversation, TurnKind::Message).unwrap();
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
        server.end_turn(conversation, 1);
    }

    #[test]
    fn fifth_inflight_is_too_many_inflight() {
        let (server, _state, sock) = fake_server(600);
        let (conversation, token) = server.mint_launched_conversation();
        server.begin_turn(conversation, TurnKind::Message).unwrap();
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
        server.end_turn(conversation, 1);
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
        let (conversation, token) = server.mint_launched_conversation();
        server.begin_turn(conversation, TurnKind::Message).unwrap();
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
        let mut call_tool =
            |s: &mut UnixStream, r: &mut BufReader<UnixStream>, tool: &str, args: Value| {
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
            (
                "scroll",
                json!({"tab":77,"target":{"page":{"dx":0,"dy":10}}}),
            ),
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
        server.end_turn(conversation, 1);
    }

    fn direct_fake(
        tabs: Vec<BridgeTabInfo>,
    ) -> (
        Arc<FakeWindows>,
        Arc<FakeState>,
        ConversationHub,
        ConversationId,
    ) {
        let state = Arc::new(FakeState {
            tabs: Mutex::new(tabs),
            ..FakeState::default()
        });
        let hub = ConversationHub::default();
        let fake = Arc::new(FakeWindows {
            state: state.clone(),
        });
        *hub.windows.lock().unwrap() = Some(fake.clone());
        let (conv, _) = hub.mint_launched();
        for session in 1..=16 {
            assert!(hub.attach_session(session, conv));
        }
        hub.begin_turn(conv, TurnKind::Message).unwrap();
        *state.hub.lock().unwrap() = Some(hub.clone());
        (fake, state, hub, conv)
    }

    #[allow(clippy::too_many_arguments)]
    fn dispatch_req(
        windows: &Arc<dyn BridgeWindows>,
        limiter: &Arc<CreateLimiter>,
        live: &LiveSessions,
        hub: &ConversationHub,
        kind: SessionKind,
        req: Value,
        current: Option<TabId>,
        generation: u64,
    ) -> Value {
        dispatch(windows, limiter, live, hub, kind, &req, current, generation).0
    }

    #[test]
    fn concurrent_creates_exactly_five_succeed() {
        let (fake, state, hub, _conv) = direct_fake(vec![bt(1, TabOwner::User, false)]);
        state.slow_create.store(true, Ordering::Relaxed);
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let limiter = Arc::new(CreateLimiter::default());
        let live: LiveSessions = Arc::new(Mutex::new([1u64].into_iter().collect()));
        let mut handles = Vec::new();
        for i in 0..8 {
            let windows = windows.clone();
            let limiter = limiter.clone();
            let live = live.clone();
            let hub = hub.clone();
            handles.push(std::thread::spawn(move || {
                dispatch_req(
                    &windows,
                    &limiter,
                    &live,
                    &hub,
                    SessionKind::Launched { session: 1 },
                    json!({"id": i, "tool": "create_tab", "args": {}}),
                    None,
                    1,
                )
            }));
        }
        let mut ok = 0;
        let mut limited = 0;
        for h in handles {
            let v = h.join().unwrap();
            if v.get("result").is_some() {
                ok += 1;
            } else {
                assert_eq!(v["error"]["code"], "agent_tab_limit", "{v}");
                limited += 1;
            }
        }
        assert_eq!((ok, limited), (5, 3));
        assert_eq!(agent_tab_count(&state.tabs.lock().unwrap()), 5);
    }

    #[test]
    fn limit_lifecycle_close_frees_and_failures_release() {
        let (fake, state, hub, _conv) = direct_fake(vec![bt(1, TabOwner::User, false)]);
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let limiter = Arc::new(CreateLimiter::default());
        let live: LiveSessions = Arc::new(Mutex::new([1u64].into_iter().collect()));
        let launched = SessionKind::Launched { session: 1 };
        let create = |windows: &Arc<dyn BridgeWindows>,
                      limiter: &Arc<CreateLimiter>,
                      live: &LiveSessions,
                      kind: SessionKind|
         -> Value {
            dispatch_req(
                windows,
                limiter,
                live,
                &hub,
                kind,
                json!({"id": 1, "tool": "create_tab", "args": {}}),
                None,
                1,
            )
        };
        // Failed create (before insert) frees its reservation.
        state.fail_create.store(true, Ordering::Relaxed);
        let v = create(&windows, &limiter, &live, launched);
        assert_eq!(v["error"]["code"], "timeout", "{v}");
        state.fail_create.store(false, Ordering::Relaxed);
        // Timeout AFTER insert: reservation converts, no leak/double.
        state.insert_then_fail_create.store(true, Ordering::Relaxed);
        let v = create(&windows, &limiter, &live, launched);
        assert_eq!(v["error"]["code"], "timeout", "{v}");
        assert_eq!(agent_tab_count(&state.tabs.lock().unwrap()), 1);
        state
            .insert_then_fail_create
            .store(false, Ordering::Relaxed);
        let mut ids = Vec::new();
        for _ in 0..4 {
            let v = create(&windows, &limiter, &live, launched);
            assert!(v.get("result").is_some(), "{v}");
            ids.push(v["result"]["value"]["tab"].as_u64().unwrap());
        }
        // 6th simultaneous: refused; Launched text names ended count
        // (session 1 still live here, so 0 ended).
        let v = create(&windows, &limiter, &live, launched);
        assert_eq!(v["error"]["code"], "agent_tab_limit", "{v}");
        assert!(
            v["error"]["message"]
                .as_str()
                .unwrap()
                .contains("0 from ended"),
            "{v}"
        );
        // Once session 1 ends, its 5 tabs are the ended ones.
        live.lock().unwrap().remove(&1);
        let v = create(
            &windows,
            &limiter,
            &live,
            SessionKind::Launched { session: 2 },
        );
        assert!(
            v["error"]["message"]
                .as_str()
                .unwrap()
                .contains("5 from ended"),
            "{v}"
        );
        // External limit text is generic (no counts at all).
        let v = create(
            &windows,
            &limiter,
            &live,
            SessionKind::External { session: 9 },
        );
        assert_eq!(
            v["error"]["message"], "agent tab limit reached; close an agent tab first",
            "{v}"
        );
        // Closing one agent tab frees the slot again.
        let first = TabId(ids[0]);
        let v = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            json!({"id": 2, "tool": "close_tab", "args": {"tab": first.0}}),
            None,
            1,
        );
        assert!(v.get("result").is_some(), "{v}");
        let v = create(&windows, &limiter, &live, launched);
        assert!(v.get("result").is_some(), "create after close: {v}");
        // No tab was auto-closed along the way beyond our explicit one:
        // 5 created by insert-fail+4, minus 1 closed, plus 1 new = 5.
        assert_eq!(agent_tab_count(&state.tabs.lock().unwrap()), 5);
    }

    #[test]
    fn revoke_after_enqueue_zero_evaluations() {
        let (fake, state, hub, _conv) = direct_fake(vec![bt(77, TabOwner::Agent(1), false)]);
        state.slow_ms.store(300, Ordering::Relaxed);
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let limiter = Arc::new(CreateLimiter::default());
        let live: LiveSessions = Arc::new(Mutex::new([1u64].into_iter().collect()));
        let generation = fake.bridge_generation(1);
        let handle = {
            let windows = windows.clone();
            let limiter = limiter.clone();
            let live = live.clone();
            let hub = hub.clone();
            std::thread::spawn(move || {
                dispatch_req(
                    &windows,
                    &limiter,
                    &live,
                    &hub,
                    SessionKind::Launched { session: 1 },
                    json!({"id": 1, "tool": "click", "args": {"tab": 77, "ref": "e1"}}),
                    None,
                    generation,
                )
            })
        };
        std::thread::sleep(Duration::from_millis(50));
        fake.revoke_session(1);
        let v = handle.join().unwrap();
        assert_eq!(v["error"]["code"], "revoked", "{v}");
        assert!(
            state.evals.lock().unwrap().is_empty(),
            "revoked click must never evaluate: {:?}",
            state.evals.lock().unwrap()
        );
    }

    #[test]
    fn second_instance_neither_binds_nor_unlinks() {
        let (server, _state, sock) = fake_server(0);
        assert!(server.owns_socket());
        let other_state = Arc::new(FakeState::default());
        let second = BridgeServer::start_with(
            Arc::new(FakeWindows { state: other_state }),
            sock.clone(),
            Duration::from_millis(300),
        )
        .unwrap();
        assert!(!second.owns_socket());
        drop(second);
        assert!(sock.exists(), "non-owner drop must leave the socket");
        // First instance still answers.
        let (conversation, token) = server.mint_launched_conversation();
        server.begin_turn(conversation, TurnKind::Message).unwrap();
        let (mut s, mut r) = connect(&sock, &token);
        let v = call(&mut s, &mut r, json!({"id":1,"tool":"list_tabs","args":{}}));
        assert!(v.get("result").is_some(), "{v}");
        // Stale socket (nobody answers) is unlinked and rebound.
        let stale_dir = sock.parent().unwrap().join("stale.sock");
        {
            let _l = UnixListener::bind(&stale_dir).unwrap();
        }
        assert!(stale_dir.exists());
        let rebound = BridgeServer::start_with(
            Arc::new(FakeWindows {
                state: Arc::new(FakeState::default()),
            }),
            stale_dir.clone(),
            Duration::from_millis(300),
        )
        .unwrap();
        assert!(rebound.owns_socket());
        server.end_turn(conversation, 1);
    }

    #[test]
    fn sleeping_user_tab_asleep_over_socket() {
        let (server, state, sock) = fake_server(0);
        state
            .tabs
            .lock()
            .unwrap()
            .push(bt(88, TabOwner::User, true));
        let (conversation, token) = server.mint_launched_conversation();
        server.begin_turn(conversation, TurnKind::Message).unwrap();
        let (mut s, mut r) = connect(&sock, &token);
        let v = call(
            &mut s,
            &mut r,
            json!({"id":1,"tool":"snapshot","args":{"tab":88}}),
        );
        assert_eq!(v["error"]["code"], "tab_asleep", "{v}");
        // Still listed (sleeping flag), never hidden.
        let v = call(&mut s, &mut r, json!({"id":2,"tool":"list_tabs","args":{}}));
        let tabs = v["result"]["value"]["tabs"].as_array().unwrap();
        assert!(tabs.iter().any(|t| t["id"] == 88 && t["sleeping"] == true));
        server.end_turn(conversation, 1);
    }

    #[test]
    fn drop_does_not_hang_when_socket_file_is_gone() {
        let (server, _state, sock) = fake_server(0);
        std::fs::remove_file(&sock).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            drop(server);
            let _ = tx.send(());
        });
        assert!(rx.recv_timeout(Duration::from_secs(5)).is_ok());
    }

    #[test]
    fn external_toggle_file_token_and_connection_lifecycle() {
        use std::os::unix::fs::PermissionsExt;
        let (server, state, sock) = fake_server(0);
        let path = server.external_path().to_path_buf();
        assert!(!path.exists(), "off by default: no discovery file");
        assert!(!server.external_access_on());

        assert!(server.set_external_access(true));
        assert!(server.external_access_on());
        assert!(path.exists(), "on: discovery file written");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600,
            "external.json must be 0600"
        );
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let token1 = doc["token"].as_str().unwrap().to_string();
        assert_eq!(doc["socket"].as_str().unwrap(), sock.to_string_lossy());
        let (mut s, mut r) = connect(&sock, &token1);
        let v = call(&mut s, &mut r, json!({"id":1,"tool":"list_tabs","args":{}}));
        assert!(v.get("result").is_some(), "{v}");

        // Toggle off: file gone, live connection closed, session revoked.
        assert!(!server.set_external_access(false));
        assert!(!path.exists(), "off: discovery file deleted");
        let mut line = String::new();
        assert_eq!(
            r.read_line(&mut line).unwrap(),
            0,
            "live external conn closed"
        );
        assert!(
            state.gens.lock().unwrap().values().all(|g| *g > 1),
            "toggle-off must revoke live external sessions: {:?}",
            state.gens.lock().unwrap()
        );
        // Old token refused.
        {
            let mut raw = UnixStream::connect(&sock).unwrap();
            raw.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            writeln!(raw, "{}", json!({"hello":{"token":token1}})).unwrap();
            let mut rr = BufReader::new(raw);
            let mut l = String::new();
            let _ = rr.read_line(&mut l);
            assert!(l.is_empty(), "old token must be refused: {l}");
        }
        // Re-enable mints a fresh token.
        assert!(server.set_external_access(true));
        let doc: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        let token2 = doc["token"].as_str().unwrap().to_string();
        assert_ne!(token1, token2, "re-enable must mint a new token");
        let (mut s2, mut r2) = connect(&sock, &token2);
        let v = call(
            &mut s2,
            &mut r2,
            json!({"id":1,"tool":"list_tabs","args":{}}),
        );
        assert!(v.get("result").is_some(), "{v}");
    }

    #[test]
    fn non_owner_toggle_is_noop_and_quit_leaves_files_intact() {
        let (server, _state, sock) = fake_server(0);
        assert!(server.set_external_access(true));
        let path = server.external_path().to_path_buf();
        let before = std::fs::read(&path).unwrap();
        let token = serde_json::from_slice::<Value>(&before).unwrap()["token"]
            .as_str()
            .unwrap()
            .to_string();

        let second = BridgeServer::start_with(
            Arc::new(FakeWindows {
                state: Arc::new(FakeState::default()),
            }),
            sock.clone(),
            Duration::from_millis(300),
        )
        .unwrap();
        assert!(!second.owns_socket());
        assert!(!second.set_external_access(false), "non-owner toggle no-op");
        assert!(!second.set_external_access(true), "non-owner toggle no-op");
        drop(second);
        assert!(sock.exists(), "non-owner quit leaves socket");
        assert_eq!(
            std::fs::read(&path).unwrap(),
            before,
            "non-owner quit leaves external.json byte-identical"
        );
        // Owner's token still works.
        let (mut s, mut r) = connect(&sock, &token);
        let v = call(&mut s, &mut r, json!({"id":1,"tool":"list_tabs","args":{}}));
        assert!(v.get("result").is_some(), "{v}");
        // Owner quit deletes the discovery file.
        drop(server);
        assert!(!path.exists(), "owner quit deletes external.json");
    }

    fn click_req(tab: u64) -> Value {
        json!({"id": 1, "tool": "click", "args": {"tab": tab, "ref": "e1"}})
    }

    #[test]
    fn queued_call_before_stop_refused_at_drain_zero_evals() {
        let (fake, state, hub, conv) = direct_fake(vec![bt(77, TabOwner::Agent(1), false)]);
        state.slow_ms.store(300, Ordering::Relaxed);
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let limiter = Arc::new(CreateLimiter::default());
        let live: LiveSessions = Arc::new(Mutex::new([1u64].into_iter().collect()));
        let generation = fake.bridge_generation(1);
        let handle = {
            let windows = windows.clone();
            let limiter = limiter.clone();
            let live = live.clone();
            let hub = hub.clone();
            std::thread::spawn(move || {
                dispatch_req(
                    &windows,
                    &limiter,
                    &live,
                    &hub,
                    SessionKind::Launched { session: 1 },
                    click_req(77),
                    None,
                    generation,
                )
            })
        };
        std::thread::sleep(Duration::from_millis(50));
        hub.clear_turn_on_stop(conv);
        let v = handle.join().unwrap();
        assert_eq!(v["error"]["code"], "no_active_turn", "{v}");
        assert!(
            state.evals.lock().unwrap().is_empty(),
            "stop must not evaluate"
        );
    }

    #[test]
    fn calls_outside_turn_refused_and_next_turn_stamps_late_call() {
        let (fake, state, hub, conv) = direct_fake(vec![bt(77, TabOwner::Agent(1), false)]);
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let limiter = Arc::new(CreateLimiter::default());
        let live = LiveSessions::default();
        let launched = SessionKind::Launched { session: 1 };
        let generation = 1;
        // After Stop: no active turn.
        hub.clear_turn_on_stop(conv);
        let v = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            click_req(77),
            None,
            generation,
        );
        assert_eq!(v["error"]["code"], "no_active_turn", "{v}");
        // Between turns: turn 1 ended, next not begun.
        let n = hub.begin_turn(conv, TurnKind::Message).unwrap();
        assert_eq!(n, 2);
        hub.end_turn(conv, n);
        let v = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            click_req(77),
            None,
            generation,
        );
        assert_eq!(v["error"]["code"], "no_active_turn", "{v}");
        // After a Summary turn ended.
        let n = hub.begin_turn(conv, TurnKind::Summary).unwrap();
        hub.end_turn(conv, n);
        let v = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            click_req(77),
            None,
            generation,
        );
        assert_eq!(v["error"]["code"], "no_active_turn", "{v}");
        assert!(
            state.evals.lock().unwrap().is_empty(),
            "refusals must not evaluate"
        );
        // During turn N+1 a late call counts as N+1 (documented limit).
        let n = hub.begin_turn(conv, TurnKind::Message).unwrap();
        // A second begin while active is refused.
        assert!(hub.begin_turn(conv, TurnKind::Message).is_err());
        let v = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            click_req(77),
            None,
            generation,
        );
        assert!(v.get("result").is_some(), "{v}");
        assert_eq!(*state.seen_turns.lock().unwrap(), vec![n]);
        assert_eq!(state.evals.lock().unwrap().len(), 1);
        hub.end_turn(conv, n);
    }

    #[test]
    fn interim_approval_required_for_user_tab_changes_only() {
        let (fake, state, hub, conv) = direct_fake(vec![
            bt(77, TabOwner::User, false),
            bt(78, TabOwner::Agent(1), false),
        ]);
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let limiter = Arc::new(CreateLimiter::default());
        let live = LiveSessions::default();
        let launched = SessionKind::Launched { session: 1 };
        let v = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            click_req(77),
            None,
            1,
        );
        assert_eq!(v["error"]["code"], "approval_required", "{v}");
        assert!(state.evals.lock().unwrap().is_empty());
        // Reads on the user tab proceed.
        let v = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            json!({"id": 2, "tool": "snapshot", "args": {"tab": 77}}),
            None,
            1,
        );
        assert!(v.get("result").is_some(), "{v}");
        // Changing an agent-owned tab proceeds.
        let v = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            click_req(78),
            None,
            1,
        );
        assert!(v.get("result").is_some(), "{v}");
        assert_eq!(state.evals.lock().unwrap().len(), 1);
        #[cfg(debug_assertions)]
        {
            hub.set_allow_all(conv);
            let v = dispatch_req(
                &windows,
                &limiter,
                &live,
                &hub,
                launched,
                click_req(77),
                None,
                1,
            );
            assert!(v.get("result").is_some(), "harness allow-all: {v}");
            assert_eq!(state.evals.lock().unwrap().len(), 2);
        }
        hub.end_turn(conv, 1);
    }

    #[test]
    fn second_connection_shares_turn_and_reconnect_reattaches() {
        let (server, state, sock) = fake_server(0);
        let (conversation, token) = server.mint_launched_conversation();
        server.begin_turn(conversation, TurnKind::Message).unwrap();
        let (_sa, _ra) = connect(&sock, &token);
        let (mut sb, mut rb) = connect(&sock, &token);
        // Call on conn B dispatches under the turn begun for the conversation.
        let v = call(&mut sb, &mut rb, click_req(42));
        assert!(v.get("result").is_some(), "{v}");
        assert_eq!(state.evals.lock().unwrap().len(), 1);
        assert_eq!(*state.seen_turns.lock().unwrap(), vec![1]);
        drop(sb);
        drop(rb);
        // After the turn ends, a reconnected conn A is refused.
        server.end_turn(conversation, 1);
        let (mut s2, mut r2) = connect(&sock, &token);
        let v = call(&mut s2, &mut r2, click_req(42));
        assert_eq!(v["error"]["code"], "no_active_turn", "{v}");
        assert_eq!(
            state.evals.lock().unwrap().len(),
            1,
            "refusal must not evaluate"
        );
        // Reconnect attaches again for the next turn.
        server.begin_turn(conversation, TurnKind::Message).unwrap();
        let v = call(&mut s2, &mut r2, click_req(42));
        assert!(v.get("result").is_some(), "{v}");
        assert_eq!(state.evals.lock().unwrap().len(), 2);
        server.end_turn(conversation, 2);
    }

    #[test]
    fn revoke_conversation_old_token_authenticates_nothing() {
        let (server, _state, sock) = fake_server(0);
        let (conversation, token) = server.mint_launched_conversation();
        server.begin_turn(conversation, TurnKind::Message).unwrap();
        let (mut s, mut r) = connect(&sock, &token);
        let v = call(&mut s, &mut r, json!({"id":1,"tool":"list_tabs","args":{}}));
        assert!(v.get("result").is_some(), "{v}");
        drop(s);
        drop(r);
        server.revoke_conversation(conversation);
        assert!(server.active_turn(conversation).is_none());
        assert!(server.begin_turn(conversation, TurnKind::Message).is_err());
        // Old token: connection closed without a hello reply.
        let mut raw = UnixStream::connect(&sock).unwrap();
        raw.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        writeln!(raw, "{}", json!({"hello":{"token":token}})).unwrap();
        let mut reader = BufReader::new(raw);
        let line = read_line_timeout(&mut reader);
        assert!(
            line.is_none(),
            "revoked token must authenticate nothing, got {line:?}"
        );
    }

    fn read_line_timeout(reader: &mut impl BufRead) -> Option<String> {
        let mut buf = String::new();
        match reader.read_line(&mut buf) {
            Ok(0) | Err(_) => None,
            Ok(_) => Some(buf),
        }
    }

    #[test]
    fn turn_mirror_stress_matches_state_and_stop_refuses_old_turn() {
        let (fake, state, hub, conv) = direct_fake(vec![bt(77, TabOwner::Agent(1), false)]);
        hub.end_turn(conv, 1);
        let mut handles = Vec::new();
        for _ in 0..4 {
            let hub = hub.clone();
            handles.push(std::thread::spawn(move || {
                for _ in 0..200 {
                    if let Ok(n) = hub.begin_turn(conv, TurnKind::Message) {
                        hub.end_turn(conv, n);
                    }
                    hub.clear_turn_on_stop(conv);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        // Quiescent: mirror equals state.
        let want = hub.active_turn(conv).map(|t| t.n).unwrap_or(0);
        assert_eq!(state.turn_mirror.lock().unwrap().get(&1), Some(&want));
        hub.clear_turn_on_stop(conv);
        assert_eq!(state.turn_mirror.lock().unwrap().get(&1), Some(&0));
        // After Stop returns, no older turn is accepted at dispatch.
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let v = dispatch_req(
            &windows,
            &Arc::new(CreateLimiter::default()),
            &LiveSessions::default(),
            &hub,
            SessionKind::Launched { session: 1 },
            click_req(77),
            None,
            1,
        );
        assert_eq!(v["error"]["code"], "no_active_turn", "{v}");
        assert!(state.evals.lock().unwrap().is_empty());
        // Mirror follows begin/end exactly.
        let n = hub.begin_turn(conv, TurnKind::Message).unwrap();
        assert_eq!(state.turn_mirror.lock().unwrap().get(&1), Some(&n));
        hub.end_turn(conv, n);
        assert_eq!(state.turn_mirror.lock().unwrap().get(&1), Some(&0));
    }

    #[test]
    fn detach_clears_mirror_entry_and_register_sync_writes_current_turn() {
        let (_fake, state, hub, conv) = direct_fake(vec![bt(77, TabOwner::Agent(1), false)]);
        assert_eq!(state.turn_mirror.lock().unwrap().get(&1), Some(&1));
        hub.detach_session(1);
        assert!(
            !state.turn_mirror.lock().unwrap().contains_key(&1),
            "detach removes the mirror entry"
        );
        assert_eq!(hub.conversation_for(1), None);
        let _ = conv;
        // Register sync: a fresh windows surface gets the current turn.
        let hub2 = ConversationHub::default();
        let state2 = Arc::new(FakeState::default());
        let fake2: Arc<dyn BridgeWindows> = Arc::new(FakeWindows {
            state: state2.clone(),
        });
        let (conv2, _) = hub2.mint_launched();
        assert!(hub2.attach_session(3, conv2));
        let n = hub2.begin_turn(conv2, TurnKind::Message).unwrap();
        assert!(!state2.turn_mirror.lock().unwrap().contains_key(&3));
        hub2.mirror_all(&fake2);
        assert_eq!(state2.turn_mirror.lock().unwrap().get(&3), Some(&n));
    }

    fn fake_acp_def(mode: &str, log: &std::path::Path) -> crate::acp::agent::AgentDef {
        use crate::acp::agent::{AgentDef, PermissionRule, SessionParams, claude_session_options};
        fn no_env(_: &SessionParams) -> Vec<(String, String)> {
            Vec::new()
        }
        let fixture = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("fake_acp_agent.py");
        AgentDef {
            id: "fake",
            display_name: "Fake ACP",
            command: vec![
                fixture.to_string_lossy().into_owned(),
                "--mode".to_string(),
                mode.to_string(),
                "--log".to_string(),
                log.to_string_lossy().into_owned(),
                "--delay-ms".to_string(),
                "0".to_string(),
            ],
            needed_binaries: Vec::new(),
            env: no_env,
            session_options: claude_session_options,
            permission_rule: PermissionRule::ClaudeNamePrefix,
        }
    }

    fn token_from_fake_log(log: &std::path::Path) -> String {
        // Latest session_new wins (new-conversation test reads token2).
        let body = std::fs::read_to_string(log).unwrap();
        let mut found = None;
        for line in body.lines() {
            let v: Value = serde_json::from_str(line).unwrap_or(Value::Null);
            if v["event"] == "session_new" {
                for e in v["mcpServers"][0]["env"].as_array().unwrap() {
                    if e["name"] == "LUME_BRIDGE_TOKEN" {
                        found = Some(e["value"].as_str().unwrap().to_string());
                    }
                }
            }
        }
        found.unwrap_or_else(|| panic!("no token in fake log {log:?}"))
    }

    fn hello_ok(sock: &std::path::Path, token: &str) -> bool {
        let Ok(mut s) = UnixStream::connect(sock) else {
            return false;
        };
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        if writeln!(s, "{}", json!({"hello":{"token":token}})).is_err() {
            return false;
        }
        let mut reader = BufReader::new(s);
        let mut buf = String::new();
        matches!(reader.read_line(&mut buf), Ok(n) if n > 0)
    }

    #[test]
    fn client_drop_and_agent_death_revoke_token() {
        use crate::acp::client::{AcpClient, AcpConfig, AcpEvent};
        for mode in ["stream", "crash"] {
            let (server, _state, sock) = fake_server(0);
            let dir = PathBuf::from("/tmp").join(format!(
                "lbr{}",
                &uuid::Uuid::new_v4().simple().to_string()[..8]
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let log = dir.join("fake.log");
            let exe = std::env::current_exe().unwrap();
            let lume_mcp = exe.parent().unwrap().parent().unwrap().join("lume-mcp");
            assert!(lume_mcp.is_file(), "run cargo build --bins first");
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            let client = AcpClient::new(
                rt.handle(),
                fake_acp_def(mode, &log),
                AcpConfig {
                    workdir: dir.join("work"),
                    bridge_socket: sock.clone(),
                    bridge_token: "unused".to_string(),
                    lume_mcp_path: Some(lume_mcp),
                    hub: Some(server.conversation_hub()),
                    wake: None,
                    cancel_escalation: Duration::from_secs(5),
                },
            );
            assert!(client.prompt("hello"));
            let deadline = Instant::now() + Duration::from_secs(15);
            loop {
                match client.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(AcpEvent::TurnFinished { .. }) | Ok(AcpEvent::AgentExited { .. }) => break,
                    Ok(_) => {}
                    Err(e) => panic!("{mode}: {e:?}"),
                }
            }
            let token = token_from_fake_log(&log);
            if mode == "stream" {
                assert!(hello_ok(&sock, &token), "stream: token live before drop");
            }
            // In crash mode the wrapper may already have revoked by
            // the time AgentExited is observed above; the polls below
            // assert the token ends up refused either way.
            if mode == "stream" {
                drop(client);
            } else {
                let deadline = Instant::now() + Duration::from_secs(10);
                while !client.is_ended() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(10));
                }
                assert!(client.is_ended(), "crash: client ended");
                drop(client);
            }
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                if !hello_ok(&sock, &token) {
                    break;
                }
                assert!(Instant::now() < deadline, "{mode}: token still live");
                std::thread::sleep(Duration::from_millis(20));
            }
            drop(rt);
            drop(server);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    fn hub_client(
        server: &BridgeServer,
        sock: &std::path::Path,
        dir: &std::path::Path,
        mode: &str,
    ) -> (tokio::runtime::Runtime, crate::acp::client::AcpClient) {
        hub_client_esc(server, sock, dir, mode, Duration::from_secs(5))
    }

    fn hub_client_esc(
        server: &BridgeServer,
        sock: &std::path::Path,
        dir: &std::path::Path,
        mode: &str,
        cancel_escalation: Duration,
    ) -> (tokio::runtime::Runtime, crate::acp::client::AcpClient) {
        use crate::acp::client::{AcpClient, AcpConfig};
        let exe = std::env::current_exe().unwrap();
        let lume_mcp = exe.parent().unwrap().parent().unwrap().join("lume-mcp");
        assert!(lume_mcp.is_file(), "run cargo build --bins first");
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let client = AcpClient::new(
            rt.handle(),
            fake_acp_def(mode, &dir.join("fake.log")),
            AcpConfig {
                workdir: dir.join("work"),
                bridge_socket: sock.to_path_buf(),
                bridge_token: "unused".to_string(),
                lume_mcp_path: Some(lume_mcp),
                hub: Some(server.conversation_hub()),
                wake: None,
                cancel_escalation,
            },
        );
        (rt, client)
    }

    fn prompt_until_finished(client: &crate::acp::client::AcpClient) {
        use crate::acp::client::AcpEvent;
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match client.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(AcpEvent::TurnFinished { .. }) => return,
                Ok(AcpEvent::AgentExited { code }) => panic!("agent exited: {code}"),
                Ok(_) => {}
                Err(e) => panic!("prompt timed out: {e:?}"),
            }
        }
    }

    fn mcp_replies(log: &std::path::Path) -> Vec<Value> {
        let body = std::fs::read_to_string(log).unwrap();
        body.lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|v| v["event"] == "mcp_result")
            .map(|v| v["reply"].clone())
            .collect()
    }

    #[test]
    fn tool_call_snapshot_on_agent_tab_and_user_tab_click_refused() {
        // Agent tab: create + snapshot through real lume-mcp completes.
        // (Generous hello timeout: real lume-mcp startup under parallel
        // test load can exceed the usual 300 ms fake-server deadline.)
        {
            let (server, state, sock) = fake_server_with_hello(0, Duration::from_secs(10));
            let dir = PathBuf::from("/tmp").join(format!(
                "lbt{}",
                &uuid::Uuid::new_v4().simple().to_string()[..8]
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let (rt, client) = hub_client(&server, &sock, &dir, "tool-call");
            assert!(client.prompt("look"));
            prompt_until_finished(&client);
            let replies = mcp_replies(&dir.join("fake.log"));
            assert_eq!(replies.len(), 2, "create+snapshot: {replies:?}");
            for reply in &replies {
                assert!(reply.get("error").is_none(), "mcp reply error: {reply}");
            }
            let snapshot = serde_json::to_string(&replies[1]).unwrap();
            assert!(snapshot.contains("nodes"), "snapshot result: {snapshot}");
            assert!(
                state
                    .tabs
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|t| !t.owner.is_user()),
                "agent tab created"
            );
            drop(client);
            drop(rt);
            let _ = std::fs::remove_dir_all(&dir);
        }
        // User tab: changing call refused approval_required, zero evals.
        {
            let (server, state, sock) = fake_server_with_hello(0, Duration::from_secs(10));
            let dir = PathBuf::from("/tmp").join(format!(
                "lbt{}",
                &uuid::Uuid::new_v4().simple().to_string()[..8]
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let (rt, client) = hub_client(&server, &sock, &dir, "tool-call-user-click");
            assert!(client.prompt("click"));
            prompt_until_finished(&client);
            let replies = mcp_replies(&dir.join("fake.log"));
            assert_eq!(replies.len(), 1, "{replies:?}");
            let wire = serde_json::to_string(&replies[0]).unwrap();
            assert!(wire.contains("approval_required"), "reply: {wire}");
            assert!(state.evals.lock().unwrap().is_empty(), "zero page ops");
            drop(client);
            drop(rt);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn new_conversation_drops_process_revokes_token_fresh_session() {
        let (server, _state, sock) = fake_server(0);
        let dir = PathBuf::from("/tmp").join(format!(
            "lbn{}",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("fake.log");
        let (rt, client1) = hub_client(&server, &sock, &dir, "stream");
        assert!(client1.prompt("first"));
        prompt_until_finished(&client1);
        let token1 = token_from_fake_log(&log);
        let pid1 = client1.pid().expect("spawned");
        drop(client1);
        // Old process group dead.
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let gone = unsafe { libc::kill(pid1 as i32, 0) } == -1
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
            if gone {
                break;
            }
            assert!(Instant::now() < deadline, "old agent {pid1} survived");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!hello_ok(&sock, &token1), "old token revoked");
        // Fresh client + conversation: second session/new, new token.
        let (rt2, client2) = hub_client(&server, &sock, &dir, "stream");
        assert!(client2.prompt("second"));
        prompt_until_finished(&client2);
        let token2 = token_from_fake_log(&log);
        assert_ne!(token1, token2, "fresh token minted");
        assert!(hello_ok(&sock, &token2), "new token authenticates");
        let spawns = {
            let body = std::fs::read_to_string(&log).unwrap();
            body.lines()
                .filter(|l| l.contains("\"event\": \"spawn\""))
                .count()
        };
        assert_eq!(
            spawns, 2,
            "exactly two agent processes over both conversations"
        );
        drop(client2);
        drop(rt2);
        drop(rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn pid_dead_b(pid: u32) -> bool {
        (unsafe { libc::kill(pid as i32, 0) } == -1)
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }

    fn wait_pid_dead_b(pid: u32, what: &str) {
        let deadline = Instant::now() + Duration::from_secs(15);
        while !pid_dead_b(pid) {
            assert!(Instant::now() < deadline, "{what} {pid} survived");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn spawn_pids(log: &std::path::Path) -> Vec<u64> {
        let body = std::fs::read_to_string(log).unwrap_or_default();
        body.lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(|v| v["event"] == "spawn")
            .filter_map(|v| v["pid"].as_u64())
            .collect()
    }

    #[test]
    fn revoke_conversation_closes_launched_connection() {
        let (server, _state, sock) = fake_server(0);
        let (conversation, token) = server.mint_launched_conversation();
        server.begin_turn(conversation, TurnKind::Message).unwrap();
        let (mut s, mut r) = connect(&sock, &token);
        let v = call(&mut s, &mut r, json!({"id":1,"tool":"list_tabs","args":{}}));
        assert!(v.get("result").is_some(), "{v}");
        server.revoke_conversation(conversation);
        // Socket EOF reaches the client (lume-mcp exits on this).
        let line = read_line_timeout(&mut r);
        assert!(
            line.is_none(),
            "revoked connection must close, got {line:?}"
        );
        server.end_turn(conversation, 1);
    }

    #[test]
    fn crash_exactly_one_agent_exited_token_dead_new_process() {
        use crate::acp::client::AcpEvent;
        let (server, state, sock) = fake_server_with_hello(0, Duration::from_secs(10));
        let dir = PathBuf::from("/tmp").join(format!(
            "lbc{}",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("fake.log");
        let (rt, client) = hub_client(&server, &sock, &dir, "crash");
        assert!(client.prompt("boom"));
        let mut exited_count = 0;
        let deadline = Instant::now() + Duration::from_secs(20);
        while !client.is_ended() && Instant::now() < deadline {
            match client.recv_timeout(Duration::from_millis(200)) {
                Ok(AcpEvent::AgentExited { .. }) => exited_count += 1,
                Ok(_) => {}
                Err(_) => {}
            }
        }
        assert!(client.is_ended(), "crash ends the client");
        // A trailing event may still be queued; count what remains.
        while let Ok(ev) = client.try_recv() {
            if matches!(ev, AcpEvent::AgentExited { .. }) {
                exited_count += 1;
            }
        }
        assert_eq!(exited_count, 1, "exactly one AgentExited reaches the panel");
        assert!(
            state.evals.lock().unwrap().is_empty(),
            "no evaluations from the crashed turn"
        );
        let token = token_from_fake_log(&log);
        assert!(!hello_ok(&sock, &token), "old token authenticates nothing");
        let old_pid = spawn_pids(&log)[0];
        drop(client);
        // Next prompt: fresh process, fresh conversation.
        let (rt2, client2) = hub_client(&server, &sock, &dir, "stream");
        assert!(client2.prompt("again"));
        prompt_until_finished(&client2);
        let pids = spawn_pids(&log);
        assert_eq!(pids.len(), 2, "two agent processes: {pids:?}");
        assert_ne!(pids[1], old_pid, "new process after crash");
        drop(client2);
        drop(rt2);
        drop(rt);
        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn escalation_kill_late_call_refused_and_new_process() {
        use crate::acp::client::AcpEvent;
        let (server, state, sock) = fake_server_with_hello(0, Duration::from_secs(10));
        let dir = PathBuf::from("/tmp").join(format!(
            "lbe{}",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let log = dir.join("fake.log");
        let (rt, client) = hub_client_esc(
            &server,
            &sock,
            &dir,
            "ignore-cancel-die",
            Duration::from_millis(1500),
        );
        assert!(client.prompt("first"));
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            match client.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(AcpEvent::AgentChunk(t)) if t == "working " => break,
                Ok(_) => {}
                Err(e) => panic!("{e:?}"),
            }
        }
        assert!(client.cancel_turn());
        let mut killed = false;
        while !killed && Instant::now() < deadline {
            match client.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(AcpEvent::TurnStopped { killed: k }) => killed = k,
                Ok(AcpEvent::AgentExited { .. }) => panic!("escalation is TurnStopped"),
                Ok(_) => {}
                Err(e) => panic!("{e:?}"),
            }
        }
        assert!(killed, "TurnStopped{{killed:true}} after escalation");
        // The fake's late tool call (issued after cancel, racing the
        // kill) is refused no_active_turn and never evaluates.
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let replies = if log.exists() {
                mcp_replies(&log)
            } else {
                Vec::new()
            };
            let refused = replies.iter().any(|r| {
                r["error"]["code"] == "no_active_turn"
                    || serde_json::to_string(r).unwrap().contains("no_active_turn")
            });
            if refused {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "late call never refused; replies: {replies:?}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            state.evals.lock().unwrap().is_empty(),
            "late call after Stop evaluated nothing"
        );
        while !client.is_ended() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(client.is_ended());
        let token1 = token_from_fake_log(&log);
        assert!(!hello_ok(&sock, &token1), "killed conversation revoked");
        assert!(server.active_turn(client.conversation().unwrap()).is_none());
        let pids1 = spawn_pids(&log);
        drop(client);
        // Next prompt spawns a NEW process (new-conversation line is
        // the window's job; spawn proof here).
        let (rt2, client2) = hub_client(&server, &sock, &dir, "stream");
        assert!(client2.prompt("second"));
        prompt_until_finished(&client2);
        let pids = spawn_pids(&log);
        assert_eq!(
            pids.len(),
            2,
            "exactly one new process: {pids:?} vs {pids1:?}"
        );
        assert_ne!(pids[1], pids1[0]);
        drop(client2);
        drop(rt2);
        drop(rt);
        drop(server);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn grandchild_and_mcp_child_dead_after_shutdown_and_drop() {
        for use_shutdown in [true, false] {
            let (server, _state, sock) = fake_server_with_hello(0, Duration::from_secs(10));
            let dir = PathBuf::from("/tmp").join(format!(
                "lbgs{}",
                &uuid::Uuid::new_v4().simple().to_string()[..8]
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let log = dir.join("fake.log");
            let (rt, client) = hub_client(&server, &sock, &dir, "grandchild-mcp");
            assert!(client.prompt("hello"));
            prompt_until_finished(&client);
            let body = std::fs::read_to_string(&log).unwrap();
            let events: Vec<Value> = body
                .lines()
                .filter_map(|l| serde_json::from_str::<Value>(l).ok())
                .collect();
            let gc = events
                .iter()
                .find(|v| v["event"] == "grandchild")
                .expect("grandchild event")["pid"]
                .as_u64()
                .expect("grandchild pid") as u32;
            let mcp = events
                .iter()
                .find(|v| v["event"] == "mcp_spawn")
                .expect("mcp_spawn event")["pid"]
                .as_u64()
                .expect("mcp pid") as u32;
            let leader = client.pid().expect("leader");
            if use_shutdown {
                client.shutdown();
                client.shutdown();
                let deadline = Instant::now() + Duration::from_secs(15);
                while !client.is_ended() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(20));
                }
                assert!(client.is_ended(), "shutdown ends the client");
            }
            drop(client);
            wait_pid_dead_b(leader, "leader");
            wait_pid_dead_b(gc, "grandchild");
            // Reaped-or-zombie: lume-mcp is the fake's child; after the
            // fake dies it is reparented and reaped by init on expiry.
            wait_pid_dead_b(mcp, "lume-mcp child");
            drop(rt);
            drop(server);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn snapshot_without_tab_or_current_is_no_tab_selected() {
        let (server, _state, sock) = fake_server(0);
        let (conversation, token) = server.mint_launched_conversation();
        server.begin_turn(conversation, TurnKind::Message).unwrap();
        let (mut s, mut r) = connect(&sock, &token);
        let v = call(&mut s, &mut r, json!({"id":1,"tool":"snapshot","args":{}}));
        assert_eq!(v["error"]["code"], "no_tab_selected");
        server.end_turn(conversation, 1);
    }
}
