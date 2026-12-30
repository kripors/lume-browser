//! Host bridge: Unix-socket server between the `lume-mcp` forwarder
//! and the page driver (03-01 tracer; Plan 02 completes enforcement).
//!
//! Threading: std threads only (accept + per-connection reader, one
//! worker thread per in-flight call). The bridge never touches
//! `State` directly and never blocks the tao main thread: every page
//! action goes through `JsPageDriver`, whose enqueue wakes the loop
//! via `request_redraw`. No State lock crosses a driver call.

use std::collections::HashMap;
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Write};
use std::net::Shutdown;
#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{Value, json};
#[cfg(windows)]
use uds_windows::{UnixListener, UnixStream};

use super::audit::{AuditLog, AuditRecord, AuditStream, Phase, clean_host, is_mutating_action};
use super::driver::js::{BridgeAccess, BridgeCtx, JsPageDriver};
use super::driver::safety::is_invisible_format_char;
use super::driver::{
    ActionClass, ActionFacts, DriverError, ExtractLimits, PageDriver, RefId, ScrollTarget,
    Snapshot, WaitCondition, classify_click, classify_fill,
};
use super::tabs::{TabId, TabOwner};
use crate::i18n::{tr, trf};
use uuid::Uuid;

pub const MAX_CONNECTIONS: usize = 8;
pub const MAX_INFLIGHT: usize = 4;
/// Agent tabs open at once, across sessions (D-04).
pub const MAX_AGENT_TABS: usize = 5;
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(5);
pub const MAX_LINE: usize = 256 * 1024;
/// D-03 gate clocks (pinned budget, Task 1): queue wait 20 s + visible
/// 60 s + admission 5 s + driver 10 s = 95 s host hard deadline,
/// inside the lume-mcp forwarder's 100 s CALL_TIMEOUT.
#[allow(dead_code)] // pinned by the budget test; documentation constant
pub const GATE_QUEUE_MAX_WAIT: Duration = Duration::from_secs(20);
pub const GATE_VISIBLE: Duration = Duration::from_secs(60);
pub const GATE_TOTAL_CAP: Duration = Duration::from_secs(80);
pub const GATE_ADMISSION_WAIT: Duration = Duration::from_secs(5);
pub const GATE_HARD_DEADLINE: Duration = Duration::from_secs(95);
/// Mirror of lume-mcp's CALL_TIMEOUT (the forwarder budget).
#[allow(dead_code)] // pinned by the budget test
pub const CALL_TIMEOUT: Duration = Duration::from_secs(100);
/// Parked (visible + queued) calls per conversation; the 9th arrival
/// is refused immediately with `gate_queue_full`.
pub const MAX_PARKED_PER_CONVERSATION: usize = 8;
/// Waiting agent downloads per conversation; the next one is refused.
pub const MAX_WAITING_DOWNLOADS: usize = 3;
/// An answer (card or Allow-this-tab line) is ignored for this long
/// after it becomes visible (and after each guard restart).
pub const GATE_GUARD: Duration = Duration::from_millis(500);
/// Maximum time a call arriving while paused waits for Continue (S-09).
pub const PAUSE_WAIT_LIMIT: Duration = Duration::from_secs(60);

/// Audit log decision codes (Phase 5 wire contract).
/// Returned directly as a typed value from the gate and host checks —
/// never guessed from error strings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditDecision {
    None,
    AllowedOnce,
    AllowedTask,
    AllowedTab,
    Denied,
    Expired,
    Cancelled,
    Refused,
}

impl AuditDecision {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::AllowedOnce => "allowed_once",
            Self::AllowedTask => "allowed_task",
            Self::AllowedTab => "allowed_tab",
            Self::Denied => "denied",
            Self::Expired => "expired",
            Self::Cancelled => "cancelled",
            Self::Refused => "refused",
        }
    }
}

/// Changing tools gated by D-03 when aimed at a user tab by a launched
/// session. `close_tab` is deliberately absent: ownership refuses
/// user tabs with `not_owner` before the gate, and closing an agent
/// tab is ungated. Reads (`list_tabs`, `snapshot`, `extract`, `scroll`,
/// `wait`), `create_tab` and `select_tab` never gate.
pub fn is_changing_tool(tool: &str) -> bool {
    matches!(tool, "click" | "type" | "navigate" | "back" | "forward")
}

/// Outcome of the gate classification / wait for one changing call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateDecision {
    /// No question needed (recorded answer, agent tab, read, External,
    /// or the debug harness allow-all).
    Proceed,
    /// Park until the user answers, the clock decides, or Stop cancels.
    Ask,
    /// Summary turn in progress: refused at once, nothing recorded.
    RefuseSummary,
    /// Read-only mode is on for this conversation: refused at once.
    RefuseReadOnly,
    /// Recorded "no" already on file for the key/tab (refused without card).
    RefuseNoAnswer,
    /// User explicitly clicked "Don't allow" on the card.
    RefuseDenied,
    /// Visible card timed out after 60 s (records no).
    RefuseExpired,
    /// Stop (or revocation / turn end) cancelled the wait; nothing recorded.
    RefuseCancelled,
    /// Tab was closed while asking.
    RefuseTabClosed,
    /// User paused the agent while a question was open; nothing recorded.
    RefuseUserTookOver,
    /// Queue already holds MAX_PARKED_PER_CONVERSATION calls.
    RefuseQueueFull,
    /// Promoted too late to get a full 60 s question.
    RefuseUserBusy,
    /// Host hard deadline (arrival + 95 s); nothing recorded.
    RefuseHardDeadline,
}

impl GateDecision {
    fn refusal(self) -> Option<BridgeError> {
        Some(match self {
            GateDecision::RefuseSummary => BridgeError::summary_read_only(),
            GateDecision::RefuseReadOnly => BridgeError::read_only(),
            GateDecision::RefuseNoAnswer
            | GateDecision::RefuseDenied
            | GateDecision::RefuseExpired
            | GateDecision::RefuseTabClosed
            | GateDecision::RefuseHardDeadline => BridgeError::user_did_not_allow(),
            GateDecision::RefuseCancelled => BridgeError::user_cancelled(),
            GateDecision::RefuseUserTookOver => BridgeError::user_took_over(),
            GateDecision::RefuseQueueFull => BridgeError::new(
                "gate_queue_full",
                "too many questions are already waiting for the user",
            ),
            GateDecision::RefuseUserBusy => BridgeError::new(
                "user_busy",
                "the user was busy with another question; you may ask again later",
            ),
            GateDecision::Proceed | GateDecision::Ask => return None,
        })
    }

    fn audit_decision(self) -> AuditDecision {
        match self {
            GateDecision::Proceed | GateDecision::Ask => AuditDecision::None,
            GateDecision::RefuseSummary
            | GateDecision::RefuseReadOnly
            | GateDecision::RefuseNoAnswer
            | GateDecision::RefuseQueueFull => AuditDecision::Refused,
            GateDecision::RefuseDenied => AuditDecision::Denied,
            GateDecision::RefuseExpired
            | GateDecision::RefuseHardDeadline
            | GateDecision::RefuseUserBusy => AuditDecision::Expired,
            GateDecision::RefuseCancelled
            | GateDecision::RefuseTabClosed
            | GateDecision::RefuseUserTookOver => AuditDecision::Cancelled,
        }
    }
}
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
    pub(crate) fn new(code: &str, message: impl Into<String>) -> Self {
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
    pub(crate) fn summary_read_only() -> Self {
        Self::new(
            "summary_read_only",
            "this turn is summarising the page and cannot change it",
        )
    }
    fn user_did_not_allow() -> Self {
        Self::new(
            "user_did_not_allow",
            "the user did not allow this change; do not retry asking the user",
        )
    }
    fn gate_invalidated() -> Self {
        Self::new(
            "gate_invalidated",
            "the tab changed while waiting for permission; nothing was changed",
        )
    }
    pub(crate) fn read_only() -> Self {
        Self::new("read_only", "read-only mode is on")
    }
    fn tab_awake() -> Self {
        Self::new(
            "tab_awake",
            "the tab is now awake; look at the page again and retry if you still need to act",
        )
    }
    pub(crate) fn approval_unavailable() -> Self {
        Self::new(
            "approval_unavailable",
            "this action needs the user's approval, which is not available to external agents",
        )
    }
    fn action_changed() -> Self {
        Self::new(
            "action_changed",
            "the target element changed before the action ran",
        )
    }
    pub(crate) fn user_cancelled() -> Self {
        Self::new("user_cancelled", "the user stopped the reply")
    }
    pub(crate) fn user_took_over() -> Self {
        Self::new("user_took_over", "the user paused the agent to take over")
    }
    fn user_resumed() -> Self {
        Self::new(
            "user_resumed",
            "the user resumed the agent; take a new snapshot before acting again",
        )
    }
    fn agent_paused() -> Self {
        Self::new(
            "agent_paused",
            "the agent is paused; stop and tell the user you are waiting",
        )
    }
    fn audit_unavailable() -> Self {
        Self::new(
            "audit_unavailable",
            "the audit log could not be written, so this action was refused",
        )
    }
    fn secret_unavailable() -> Self {
        Self::new(
            "secret_unavailable",
            "no secret vault is available to resolve secrets",
        )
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

/// Resolve a tab for a page tool: identical to `resolve_tab`, except that a
/// sleeping user tab returns `Ok(info)` for Launched sessions so the S-07
/// wake gate can ask the user instead of failing immediately. External
/// sessions still receive `tab_not_found`.
fn resolve_tab_for_page(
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
    Click {
        reference: RefId,
        trusted: bool,
        expected: Option<ActionFacts>,
    },
    Fill {
        reference: RefId,
        text: String,
        trusted: bool,
        expected: Option<ActionFacts>,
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
    fn action_facts(
        &self,
        tab: TabId,
        ctx: BridgeCtx,
        reference: &RefId,
    ) -> Result<ActionFacts, BridgeError>;
    fn wake_tab(&self, tab: TabId, ctx: BridgeCtx) -> Result<(), BridgeError>;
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
    /// Mirror the conversation's read-only flag (S-06) so queued mutating
    /// commands are refused at drain time with `read_only`.
    fn set_bridge_read_only(&self, _session: u64, _on: bool) {}
    /// Drop the read-only mirror entry for a detached session.
    fn clear_bridge_read_only(&self, session: u64) {
        self.set_bridge_read_only(session, false);
    }
    /// Mirror the conversation's pause epoch (S-09) so pre-pause queued
    /// mutating commands are refused at drain even after Continue.
    fn set_bridge_pause_epoch(&self, _session: u64, _epoch: u64) {}
    /// Drop the pause epoch mirror entry for a detached session.
    fn clear_bridge_pause_epoch(&self, session: u64) {
        self.set_bridge_pause_epoch(session, 0);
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

    fn action_facts(
        &self,
        tab: TabId,
        ctx: BridgeCtx,
        reference: &RefId,
    ) -> Result<ActionFacts, BridgeError> {
        let driver = self.entry_for(tab).ok_or_else(BridgeError::not_found)?;
        driver
            .with_bridge_ctx(ctx)
            .action_facts(tab, reference)
            .map_err(|e| BridgeError::from_driver(&e))
    }

    fn wake_tab(&self, tab: TabId, ctx: BridgeCtx) -> Result<(), BridgeError> {
        let driver = self.entry_for(tab).ok_or_else(BridgeError::not_found)?;
        driver
            .with_bridge_ctx(ctx)
            .wake(tab)
            .map_err(|e| BridgeError::from_driver(&e))
    }

    fn page_op(&self, tab: TabId, ctx: BridgeCtx, op: PageOp) -> Result<Value, BridgeError> {
        let driver = self.entry_for(tab).ok_or_else(BridgeError::not_found)?;
        let driver = driver.with_bridge_ctx(ctx);
        let de = |e: DriverError| BridgeError::from_driver(&e);
        let value = match op {
            PageOp::Click {
                reference,
                trusted,
                expected,
            } => serde_json::to_value(
                driver
                    .click_checked(tab, &reference, trusted, expected.as_ref())
                    .map_err(de)?,
            )
            .unwrap_or(Value::Null),
            PageOp::Fill {
                reference,
                text,
                trusted,
                expected,
            } => serde_json::to_value(
                driver
                    .fill_checked(tab, &reference, &text, trusted, expected.as_ref())
                    .map_err(de)?,
            )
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

    fn set_bridge_read_only(&self, session: u64, on: bool) {
        let entries = self.entries.lock().unwrap();
        for e in entries.iter() {
            e.driver.set_bridge_read_only(session, on);
        }
    }

    fn clear_bridge_read_only(&self, session: u64) {
        let entries = self.entries.lock().unwrap();
        for e in entries.iter() {
            e.driver.clear_bridge_read_only(session);
        }
    }

    fn set_bridge_pause_epoch(&self, session: u64, epoch: u64) {
        let entries = self.entries.lock().unwrap();
        for e in entries.iter() {
            e.driver.set_bridge_pause_epoch(session, epoch);
        }
    }

    fn clear_bridge_pause_epoch(&self, session: u64) {
        let entries = self.entries.lock().unwrap();
        for e in entries.iter() {
            e.driver.clear_bridge_pause_epoch(session);
        }
    }
}

/// Per-user runtime directory for the bridge socket and `external.json`.
/// Unix: `$TMPDIR/lume-bridge-<uid>` (fixed per user, addendum #5).
/// Windows: `%LOCALAPPDATA%\lume` (private to the user profile, short
/// enough for AF_UNIX's 108-byte sun_path limit).
/// Must match `lume_mcp.rs`'s copy.
pub fn bridge_runtime_dir() -> PathBuf {
    #[cfg(unix)]
    {
        let base = std::env::var_os("TMPDIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/tmp"));
        let uid = unsafe { libc::getuid() };
        base.join(format!("lume-bridge-{uid}"))
    }
    #[cfg(windows)]
    {
        let base = std::env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(dirs::data_local_dir)
            .unwrap_or_else(std::env::temp_dir);
        base.join("lume")
    }
    #[cfg(not(any(unix, windows)))]
    {
        std::env::temp_dir().join("lume-bridge")
    }
}

/// Maximum byte length of an AF_UNIX socket path excluding the NUL terminator
/// (Windows `sockaddr_un.sun_path` is 108 bytes, so at most 107 bytes).
#[cfg(any(windows, test))]
pub(crate) const WINDOWS_MAX_SOCKET_PATH_BYTES: usize = 107;

#[cfg(any(windows, test))]
fn validate_windows_socket_path(path: &std::path::Path) -> std::io::Result<()> {
    let s = path.to_str().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "bridge socket path is not valid UTF-8",
        )
    })?;
    if s.len() > WINDOWS_MAX_SOCKET_PATH_BYTES {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "bridge socket path exceeds 108-byte AF_UNIX limit ({} bytes)",
                s.len()
            ),
        ));
    }
    Ok(())
}

pub fn bridge_socket_path() -> PathBuf {
    bridge_runtime_dir().join("bridge.sock")
}

#[allow(dead_code)] // Plan 03 external-access discovery seam
pub fn external_json_path() -> PathBuf {
    bridge_runtime_dir().join("external.json")
}

type TokenRegistry = Arc<Mutex<HashMap<String, TokenKind>>>;

/// Host-built status strip state for a conversation (Phase 5 contract).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentStatus {
    pub state: String,
    pub tab: String,
    pub step: String,
}

impl AgentStatus {
    pub fn hidden() -> Self {
        Self {
            state: "hidden".into(),
            tab: String::new(),
            step: String::new(),
        }
    }
}

#[derive(Default)]
struct ConversationState {
    active_turn: Option<ActiveTurn>,
    last_turn: u64,
    /// Debug-only harness exemption; never settable from IPC or config.
    #[cfg(debug_assertions)]
    allow_all: bool,
    /// Host-set summary-turn flag (04-03): set by AcpClient when it
    /// sends the summary prompt, cleared when that prompt resolves.
    summary_flag: bool,
    /// Per-conversation read-only switch (S-06): starts off, survives Stop
    /// and panel close, refuses all mutating tools across every tab.
    read_only: bool,
    /// S-09 pause state: ends with the turn; new user message starts running.
    paused: bool,
    /// Monotonic epoch incremented on each pause (S-09): refuses pre-pause
    /// queued mutating commands at drain even if the user resumes first.
    pause_epoch: u64,
    /// How many times the user stopped the agent here. A waiting download
    /// outlives the turn that caused it, but not a Stop.
    stops: u64,
    /// Tab of the agent's last or running call (for Take over).
    last_tab: Option<TabId>,
    /// True once at least one tool call ran in the active turn (status strip).
    status_has_tool_call: bool,
    /// Cleaned title of the tab of the current/last call in the active turn.
    status_tab: String,
    /// Existing running phrase of the current/last tool line in the active turn.
    status_step: String,
    /// Display name of the launched agent for audit entries.
    agent_name: String,
}

#[derive(Default)]
struct HubInner {
    conversations: HashMap<ConversationId, ConversationState>,
    sessions: HashMap<u64, ConversationId>,
}

type RevokeHook = Arc<dyn Fn(Vec<u64>) + Send + Sync>;

/// Strip control characters, bidi overrides and zero-width runes,
/// collapse whitespace, truncate to 40 chars + `…`: a hostile page
/// title cannot change the card's meaning (T-04-14).
pub fn sanitize_card_title(title: &str) -> String {
    clean_title(title, 40)
}

pub fn clean_title(title: &str, max: usize) -> String {
    let cleaned: String = title
        .chars()
        .filter(|c| !c.is_control() && !is_invisible_format_char(*c))
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = collapsed.chars().take(max).collect();
    if collapsed.chars().count() > max {
        out.push('…');
    }
    out
}

/// Bare host for the card, snapshotted from the tab URL (`url` crate
/// gives the punycode host, never userinfo/port).
pub fn card_host(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
        .unwrap_or_default()
}

/// Unified key for gate answers, epochs and queued calls (Phase 5):
/// - `Tab(tab)`: D-03 user-tab changes, lasts for the conversation.
/// - `Wake(tab)`: S-07 sleeping user tab wake, lasts for the conversation.
/// - `Action { class, host, tab }`: S-02/S-03 consequential actions,
///   lasts at most one task (`pay` is never remembered).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum GateKey {
    Tab(TabId),
    Wake(TabId),
    Action {
        class: ActionClass,
        host: String,
        tab: TabId,
    },
}

impl GateKey {
    pub fn tab(&self) -> TabId {
        match self {
            Self::Tab(t) | Self::Wake(t) | Self::Action { tab: t, .. } => *t,
        }
    }

    pub fn kind_str(&self) -> &'static str {
        match self {
            Self::Tab(_) => "tab",
            Self::Wake(_) => "wake",
            Self::Action { class, .. } => class.as_str(),
        }
    }

    pub fn can_remember(&self) -> bool {
        match self {
            Self::Action { class, .. } => class.can_remember(),
            Self::Tab(_) | Self::Wake(_) => false,
        }
    }

    pub fn is_task_scoped(&self) -> bool {
        matches!(self, Self::Action { .. })
    }
}

/// Downloads never keep an answer: every file asks again, even after a
/// denial or an expiry.
fn never_remembered(key: &GateKey) -> bool {
    matches!(
        key,
        GateKey::Action {
            class: ActionClass::Download,
            ..
        }
    )
}

/// Snapshot of the currently visible gate question (re-rendered on panel reopen).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisibleGateQuestion {
    pub pending_id: u64,
    pub tab: TabId,
    pub tool: String,
    pub title: String,
    pub host: String,
    pub kind: String,
    pub target: String,
    pub can_remember: bool,
}

/// One parked call. Outcomes land in `GateConv::outcomes` (keyed by entry id)
/// so the waiting thread can read its result after the entry leaves the
/// visible slot / queue.
#[derive(Clone)]
struct GateCall {
    id: u64,
    key: GateKey,
    tool: String,
    title: String,
    host: String,
    target: String,
    is_changing: bool,
    /// Arrival at the gate queue (for GATE_TOTAL_CAP promotion check).
    arrived: Instant,
    /// Original arrival of the tool call (before any pause wait) so pause +
    /// question together respect the 95 s hard deadline.
    call_arrived: Instant,
    visible_since: Option<Instant>,
    guard_since: Instant,
}

/// A recorded-no line the user may turn into an allow ("Allow this
/// tab"). Keyed by host-issued line id; the panel never sends a tab id.
#[derive(Clone)]
struct GateLine {
    tab: TabId,
    title: String,
    host: String,
    guard_since: Instant,
}

/// Host event for the owning window's panel, queued per conversation
/// and drained by that window's poll loop (routing key = conversation).
#[derive(Debug, Clone)]
pub enum GateNotification {
    Asked {
        pending_id: u64,
        tool: String,
        title: String,
        host: String,
        kind: String,
        target: String,
        can_remember: bool,
    },
    Resolved {
        pending_id: u64,
    },
    /// A no-answer / Don't allow line was created for this tab.
    NoAnswerLine {
        line_id: u64,
        title: String,
        expired: bool,
    },
    /// The visible question's tab was closed: counts as no for that
    /// tab, card disappears, thread line with no Allow button.
    TabClosed,
}

#[derive(Default)]
struct GateConv {
    answers: HashMap<GateKey, bool>,
    epochs: HashMap<GateKey, u64>,
    visible: Option<GateCall>,
    queue: VecDeque<GateCall>,
    lines: HashMap<u64, GateLine>,
    outcomes: HashMap<u64, (GateDecision, u64, AuditDecision)>,
    notifications: VecDeque<GateNotification>,
    tool_lines: VecDeque<ToolLineEvent>,
}

/// Shared host sequence for panel-bound events (ACP text and bridge
/// tool lines): stamped at enqueue in arrival order so the window
/// drain can merge both streams strictly by it.
pub(crate) fn next_panel_seq() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// One bridge tool call's panel line, emitted at dispatch start
/// (running) and at outcome (done/failed, refusals included).
/// Carries only the host-mapped phrase and tab label — never tool
/// arguments (above all never typed text).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolLineEvent {
    pub seq: u64,
    pub call_id: u64,
    pub phrase: String,
    pub done_phrase: String,
    pub state: ToolLineState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolLineState {
    Running,
    Done,
    Failed,
}

/// Host phrase mapping by bridge tool name (UI-SPEC Tool Activity).
/// `{tab}` is the resolved tab label, `{host}` a bare hostname.
pub fn tool_phrase(tool: &str, done: bool, tab: &str, host: &str) -> Option<String> {
    let (running, finished) = match tool {
        "snapshot" | "extract" => ("Looking at {tab}", "Looked at {tab}"),
        "click" => ("Clicking in {tab}", "Clicked in {tab}"),
        "type" => ("Typing in {tab}", "Typed in {tab}"),
        "navigate" => ("Opening {host} in {tab}", "Opened {host} in {tab}"),
        "back" => ("Going back in {tab}", "Went back in {tab}"),
        "forward" => ("Going forward in {tab}", "Went forward in {tab}"),
        "scroll" => ("Scrolling in {tab}", "Scrolled in {tab}"),
        "wait" => ("Waiting in {tab}", "Waited in {tab}"),
        "list_tabs" => ("Listing tabs", "Listed tabs"),
        "create_tab" => ("Opening a new tab", "Opened a new tab"),
        "select_tab" => ("Selecting a tab", "Selected a tab"),
        "close_tab" => ("Closing a tab", "Closed a tab"),
        _ => return None,
    };
    let phrase = if done { finished } else { running };
    Some(trf(phrase, &[("tab", tab), ("host", host)]))
}

/// Tab label for a tool line: cleaned title (24 chars), else bare
/// hostname, prefixed for agent tabs. Never raw page text beyond that.
fn tool_tab_label(info: &BridgeTabInfo) -> String {
    let clean = clean_title(&info.title, 24);
    let mut base = if clean.is_empty() {
        card_host(&info.url)
    } else {
        clean
    };
    if base.is_empty() {
        base = tr("this tab").into();
    }
    if info.owner.is_user() {
        base
    } else {
        trf("Agent tab · {title}", &[("title", &base)])
    }
}

/// Question and line ids are unique across conversations: old lines
/// stay in the transcript after a crash, and their buttons must never
/// match a line of the next conversation.
fn next_gate_id() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Plain data for one agent download waiting for the user's approval.
/// Carries no WebKit objects: the calling thread only passes a snapshot.
#[derive(Debug, Clone)]
pub struct DownloadAsk {
    pub conversation: ConversationId,
    /// `ConversationHub::stops` when the download was claimed.
    pub stops: u64,
    pub tab: TabId,
    pub title: String,
    pub host: String,
    pub file_name: String,
}

impl GateConv {
    fn parked(&self) -> usize {
        self.queue.len() + usize::from(self.visible.is_some())
    }
    fn download_waiting(&self) -> usize {
        let visible = usize::from(self.visible.as_ref().is_some_and(|v| {
            matches!(
                v.key,
                GateKey::Action {
                    class: ActionClass::Download,
                    ..
                }
            )
        }));
        visible
            + self
                .queue
                .iter()
                .filter(|c| {
                    matches!(
                        c.key,
                        GateKey::Action {
                            class: ActionClass::Download,
                            ..
                        }
                    )
                })
                .count()
    }
    fn waiting(&self) -> bool {
        self.visible.is_some() || !self.queue.is_empty()
    }
    fn record(&mut self, key: GateKey, allow: bool) -> u64 {
        self.answers.insert(key.clone(), allow);
        let epoch = self.epochs.entry(key).or_insert(0);
        *epoch += 1;
        *epoch
    }
    fn epoch(&self, key: &GateKey) -> u64 {
        self.epochs.get(key).copied().unwrap_or(0)
    }
    fn finish(&mut self, call: GateCall, decision: GateDecision, audit: AuditDecision) {
        let epoch = self.epoch(&call.key);
        self.outcomes.insert(call.id, (decision, epoch, audit));
    }
    fn push_asked(&mut self, call: &GateCall) {
        self.notifications.push_back(GateNotification::Asked {
            pending_id: call.id,
            tool: call.tool.clone(),
            title: call.title.clone(),
            host: call.host.clone(),
            kind: call.key.kind_str().to_string(),
            target: call.target.clone(),
            can_remember: call.key.can_remember(),
        });
    }
    /// Release every queued call matching `key` under its recorded answer.
    /// Under S-04, recording a D-03 "no" on `GateKey::Tab(t)` also refuses
    /// any queued consequential action on tab `t` without showing a card.
    fn release_same_key(&mut self, key: &GateKey, deny_decision: GateDecision) {
        let Some(answer) = self.answers.get(key).copied() else {
            return;
        };
        let (decision, audit) = if answer {
            let audit = match key {
                GateKey::Tab(_) | GateKey::Wake(_) => AuditDecision::AllowedTab,
                GateKey::Action { .. } => AuditDecision::AllowedTask,
            };
            (GateDecision::Proceed, audit)
        } else {
            (deny_decision, deny_decision.audit_decision())
        };
        let denied_tab = if !answer {
            match key {
                GateKey::Tab(t) => Some(*t),
                _ => None,
            }
        } else {
            None
        };
        let mut keep = VecDeque::new();
        for call in std::mem::take(&mut self.queue) {
            if call.key == *key {
                self.finish(call, decision, audit);
            } else if let Some(t) = denied_tab
                && matches!(call.key, GateKey::Action { tab, .. } if tab == t)
            {
                self.finish(call, GateDecision::RefuseNoAnswer, AuditDecision::Refused);
            } else {
                keep.push_back(call);
            }
        }
        self.queue = keep;
    }
    fn issue_line(&mut self, call: &GateCall, now: Instant) -> u64 {
        let line_id = next_gate_id();
        self.lines.insert(
            line_id,
            GateLine {
                tab: call.key.tab(),
                title: call.title.clone(),
                host: call.host.clone(),
                guard_since: now,
            },
        );
        line_id
    }
    /// Drop all task-scoped (`Action`) answers and epochs (S-01: turn end / Stop).
    fn clear_task_answers(&mut self) {
        self.answers.retain(|k, _| !k.is_task_scoped());
        self.epochs.retain(|k, _| !k.is_task_scoped());
    }
    /// S-06: refuse every parked changing call immediately with `read_only`
    /// without recording any answer; read-tool wake cards stay.
    fn refuse_changing_read_only(&mut self, now: Instant) {
        if let Some(vis) = self.visible.as_ref()
            && vis.is_changing
        {
            let vis = self.visible.take().expect("checked");
            self.notifications
                .push_back(GateNotification::Resolved { pending_id: vis.id });
            self.finish(vis, GateDecision::RefuseReadOnly, AuditDecision::Refused);
        }
        let mut keep = VecDeque::new();
        for call in std::mem::take(&mut self.queue) {
            if call.is_changing {
                self.finish(call, GateDecision::RefuseReadOnly, AuditDecision::Refused);
            } else {
                keep.push_back(call);
            }
        }
        self.queue = keep;
        self.promote(now);
    }
    /// S-09: pausing resolves visible and queued questions for those calls
    /// only (`user_took_over`, audit `cancelled`) without recording any answer.
    fn pause_cancel_all(&mut self) {
        if let Some(vis) = self.visible.take() {
            self.notifications
                .push_back(GateNotification::Resolved { pending_id: vis.id });
            self.finish(
                vis,
                GateDecision::RefuseUserTookOver,
                AuditDecision::Cancelled,
            );
        }
        for call in std::mem::take(&mut self.queue) {
            self.finish(
                call,
                GateDecision::RefuseUserTookOver,
                AuditDecision::Cancelled,
            );
        }
    }
    /// Promote queued calls until one is visible or the queue drains.
    fn promote(&mut self, now: Instant) {
        while self.visible.is_none() {
            let Some(front) = self.queue.front() else {
                return;
            };
            let front = front.clone();
            if now.duration_since(front.call_arrived) >= GATE_HARD_DEADLINE {
                self.queue.pop_front();
                self.finish(
                    front,
                    GateDecision::RefuseHardDeadline,
                    AuditDecision::Expired,
                );
                continue;
            }
            // S-04: recorded D-03 "no" refuses any consequential action on that tab.
            if let GateKey::Action { tab, .. } = &front.key
                && self.answers.get(&GateKey::Tab(*tab)) == Some(&false)
            {
                self.queue.pop_front();
                self.finish(front, GateDecision::RefuseNoAnswer, AuditDecision::Refused);
                continue;
            }
            if self.answers.contains_key(&front.key) {
                let key = front.key.clone();
                self.release_same_key(&key, GateDecision::RefuseNoAnswer);
                continue;
            }
            // Full 60 s visible question or refuse user_busy now.
            let remaining = (front.arrived + GATE_TOTAL_CAP)
                .checked_duration_since(now)
                .unwrap_or(Duration::ZERO);
            if remaining < GATE_VISIBLE {
                self.queue.pop_front();
                self.finish(front, GateDecision::RefuseUserBusy, AuditDecision::Expired);
                continue;
            }
            let mut call = self.queue.pop_front().expect("front checked");
            call.visible_since = Some(now);
            call.guard_since = now;
            self.push_asked(&call);
            self.visible = Some(call);
        }
    }
    /// Time-driven transitions, run on every gate event and every
    /// wait-loop tick: hard deadline (call_arrived + 95 s), visible expiry
    /// (60 s, records no + issues an Allow-this-tab line for Tab), promotion.
    fn sweep(&mut self, now: Instant) {
        // Hard deadline first: in continuous time the 5 ms tick fires
        // expiry at 60 s long before 95 s; a discrete jump past both
        // resolves as the hard deadline (records nothing).
        if let Some(vis) = self.visible.clone()
            && now.duration_since(vis.call_arrived) >= GATE_HARD_DEADLINE
        {
            self.visible = None;
            self.finish(
                vis.clone(),
                GateDecision::RefuseHardDeadline,
                AuditDecision::Expired,
            );
            self.notifications
                .push_back(GateNotification::Resolved { pending_id: vis.id });
        }
        let mut keep = VecDeque::new();
        for call in std::mem::take(&mut self.queue) {
            if now.duration_since(call.call_arrived) >= GATE_HARD_DEADLINE {
                self.finish(
                    call,
                    GateDecision::RefuseHardDeadline,
                    AuditDecision::Expired,
                );
            } else {
                keep.push_back(call);
            }
        }
        self.queue = keep;
        if let Some(vis) = self.visible.clone()
            && vis
                .visible_since
                .is_some_and(|since| now.duration_since(since) >= GATE_VISIBLE)
        {
            self.visible = None;
            if !never_remembered(&vis.key) {
                self.record(vis.key.clone(), false);
            }
            self.finish(
                vis.clone(),
                GateDecision::RefuseExpired,
                AuditDecision::Expired,
            );
            self.notifications
                .push_back(GateNotification::Resolved { pending_id: vis.id });
            if matches!(vis.key, GateKey::Tab(_)) {
                let line_id = self.issue_line(&vis, now);
                self.notifications
                    .push_back(GateNotification::NoAnswerLine {
                        line_id,
                        title: vis.title.clone(),
                        expired: true,
                    });
            }
            self.release_same_key(&vis.key, GateDecision::RefuseExpired);
        }
        self.promote(now);
    }
}

type GateClock = Arc<dyn Fn() -> Instant + Send + Sync>;

struct GateInner {
    convs: Mutex<HashMap<ConversationId, GateConv>>,
    cv: Condvar,
    clock: Mutex<GateClock>,
    wakes: Mutex<HashMap<ConversationId, Arc<dyn Fn() + Send + Sync>>>,
}

impl Default for GateInner {
    fn default() -> Self {
        Self {
            convs: Mutex::new(HashMap::new()),
            cv: Condvar::new(),
            clock: Mutex::new(Arc::new(Instant::now) as GateClock),
            wakes: Mutex::new(HashMap::new()),
        }
    }
}

impl GateInner {
    fn now(&self) -> Instant {
        (self.clock.lock().unwrap())()
    }
    fn wake(&self, conversation: ConversationId) {
        if let Some(w) = self.wakes.lock().unwrap().get(&conversation) {
            w();
        }
    }
    fn wake_all(&self) {
        let wakes: Vec<_> = self.wakes.lock().unwrap().values().cloned().collect();
        for w in wakes {
            w();
        }
    }
}

/// Shared conversation state: baked into the bridge server and cloned to
/// the ACP client so both see the same active turn and token binding.
#[derive(Clone, Default)]
pub struct ConversationHub {
    inner: Arc<Mutex<HubInner>>,
    gate: Arc<GateInner>,
    tokens: TokenRegistry,
    windows: Arc<Mutex<Option<Arc<dyn BridgeWindows>>>>,
    /// Set by BridgeServer: called with the revoked session ids so
    /// every attached launched connection is closed (socket EOF makes
    /// a revoked lume-mcp exit on its own, even in a foreign group).
    on_revoke: Arc<Mutex<Option<RevokeHook>>>,
    /// App-wide append-only audit log (S-10). Never locked across I/O.
    audit: Arc<Mutex<Option<Arc<AuditLog>>>>,
    /// Incremented on every finished audited call so open audit views refresh.
    audit_version: Arc<AtomicU64>,
}

impl ConversationHub {
    #[cfg(test)]
    pub(crate) fn attach_session_for_test(
        &self,
        session: u64,
        conversation: ConversationId,
    ) -> bool {
        self.attach_session(session, conversation)
    }

    #[cfg(test)]
    pub(crate) fn record_tab_grant_for_test(&self, conversation: ConversationId, tab: TabId) {
        let mut convs = self.gate.convs.lock().unwrap();
        convs
            .entry(conversation)
            .or_default()
            .record(GateKey::Tab(tab), true);
    }

    #[cfg(test)]
    pub fn set_audit_log(&self, log: Option<Arc<AuditLog>>) {
        *self.audit.lock().unwrap() = log;
    }

    pub fn audit_log(&self) -> Option<Arc<AuditLog>> {
        self.audit.lock().unwrap().clone()
    }

    pub fn audit_version(&self) -> u64 {
        self.audit_version.load(Ordering::Relaxed)
    }

    /// Append one audit record to an explicit stream outside any hub lock.
    pub(crate) fn audit_append_to(&self, stream: AuditStream, record: &AuditRecord) -> bool {
        let Some(log) = self.audit_log() else {
            return false;
        };
        let ok = log.append_to(stream, record).is_ok();
        if ok && record.phase == Phase::End {
            self.audit_version.fetch_add(1, Ordering::Relaxed);
            self.gate.wake_all();
        }
        ok
    }

    /// Write the mirror for one conversation. MUST be called with the
    /// inner lock held: state change + mirror write are one ordered
    /// step, so a concurrent begin/stop can never leave an older value
    /// written last. Lock order: inner > windows-registry entries >
    /// driver shared maps; no path holding those locks calls the hub.
    fn write_mirror_locked(&self, inner: &HubInner, conversation: ConversationId) {
        let Some(windows) = self.windows.lock().unwrap().clone() else {
            return;
        };
        let state = inner.conversations.get(&conversation);
        let turn = state.and_then(|s| s.active_turn).map(|t| t.n).unwrap_or(0);
        let read_only = state.is_some_and(|s| s.read_only);
        let pause_epoch = state.map(|s| s.pause_epoch).unwrap_or(0);
        for (session, conv) in inner.sessions.iter() {
            if *conv == conversation {
                windows.set_bridge_turn(*session, turn);
                windows.set_bridge_read_only(*session, read_only);
                windows.set_bridge_pause_epoch(*session, pause_epoch);
            }
        }
    }

    /// Sync every attached session's mirror to `windows` (used when a
    /// window registers after turns have already begun).
    fn mirror_all(&self, windows: &Arc<dyn BridgeWindows>) {
        let inner = self.inner.lock().unwrap();
        for (session, conv) in inner.sessions.iter() {
            let state = inner.conversations.get(conv);
            let turn = state.and_then(|s| s.active_turn).map(|t| t.n).unwrap_or(0);
            let read_only = state.is_some_and(|s| s.read_only);
            let pause_epoch = state.map(|s| s.pause_epoch).unwrap_or(0);
            windows.set_bridge_turn(*session, turn);
            windows.set_bridge_read_only(*session, read_only);
            windows.set_bridge_pause_epoch(*session, pause_epoch);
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
            windows.clear_bridge_read_only(session);
            windows.clear_bridge_pause_epoch(session);
        }
    }

    pub fn conversation_for(&self, session: u64) -> Option<ConversationId> {
        self.inner.lock().unwrap().sessions.get(&session).copied()
    }

    pub fn set_agent_name(&self, conversation: ConversationId, name: impl Into<String>) {
        if let Some(state) = self
            .inner
            .lock()
            .unwrap()
            .conversations
            .get_mut(&conversation)
        {
            state.agent_name = name.into();
        }
    }

    pub fn agent_name(&self, conversation: ConversationId) -> String {
        self.inner
            .lock()
            .unwrap()
            .conversations
            .get(&conversation)
            .map(|s| s.agent_name.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "agent".into())
    }

    /// Display name for an agent session, if known and non-empty.
    pub fn session_agent_name(&self, session: u64) -> Option<String> {
        let inner = self.inner.lock().unwrap();
        let conv = inner.sessions.get(&session)?;
        let name = inner.conversations.get(conv)?.agent_name.trim();
        (!name.is_empty()).then(|| name.to_string())
    }

    pub fn begin_turn(
        &self,
        conversation: ConversationId,
        kind: TurnKind,
    ) -> Result<u64, BridgeError> {
        let n = {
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
            // S-09: a new user message always starts running; status strip
            // stays hidden until a tool call actually runs in this turn.
            state.paused = false;
            state.status_has_tool_call = false;
            state.status_tab.clear();
            state.status_step.clear();
            self.write_mirror_locked(&inner, conversation);
            n
        };
        self.gate.wake(conversation);
        Ok(n)
    }

    pub fn end_turn(&self, conversation: ConversationId, n: u64) {
        {
            let mut inner = self.inner.lock().unwrap();
            let Some(state) = inner.conversations.get_mut(&conversation) else {
                return;
            };
            if state.active_turn.map(|t| t.n) != Some(n) {
                return;
            }
            state.active_turn = None;
            state.paused = false;
            state.status_has_tool_call = false;
            state.status_tab.clear();
            state.status_step.clear();
            self.write_mirror_locked(&inner, conversation);
        }
        // The agent gave up on a call that was still asking: its card
        // must not outlive the turn. S-01: task-scoped answers drop here.
        // S-09: pause ends with the turn and releases any pause waiters.
        // A download is no call: the agent often replies right after the
        // click, so its card stays until answered, expired or stopped.
        self.cancel_gate_and_clear_task(conversation, true);
    }

    pub fn clear_turn_on_stop(&self, conversation: ConversationId) {
        {
            let mut inner = self.inner.lock().unwrap();
            if let Some(state) = inner.conversations.get_mut(&conversation) {
                state.active_turn = None;
                state.stops += 1;
                state.summary_flag = false;
                state.paused = false;
                state.status_has_tool_call = false;
                state.status_tab.clear();
                state.status_step.clear();
            }
            self.write_mirror_locked(&inner, conversation);
        }
        // Stop resolves every parked question as cancelled (nothing
        // recorded), drops task-scoped action answers (S-01), and ends
        // any pause (S-09). Read-only survives Stop (S-06).
        self.cancel_gate_and_clear_task(conversation, false);
    }

    /// S-09: pause the launched agent in this conversation. Resolves any
    /// open/queued questions as `user_took_over` without recording an answer,
    /// and bumps `pause_epoch` so pre-pause queued mutating calls are refused
    /// at drain even if the user clicks Continue before they drain.
    pub fn pause_agent(&self, conversation: ConversationId) -> bool {
        let changed = {
            let mut inner = self.inner.lock().unwrap();
            let Some(state) = inner.conversations.get_mut(&conversation) else {
                return false;
            };
            if state.active_turn.is_none() {
                return false;
            }
            let was = state.paused;
            state.paused = true;
            if !was {
                state.pause_epoch += 1;
            }
            self.write_mirror_locked(&inner, conversation);
            !was
        };
        {
            let mut convs = self.gate.convs.lock().unwrap();
            if let Some(state) = convs.get_mut(&conversation) {
                state.pause_cancel_all();
            }
        }
        self.gate.cv.notify_all();
        self.gate.wake(conversation);
        changed
    }

    /// S-09: continue a paused agent. Waiting reads proceed; waiting changing
    /// calls receive `user_resumed`. `pause_epoch` stays bumped.
    pub fn resume_agent(&self, conversation: ConversationId) -> bool {
        let changed = {
            let mut inner = self.inner.lock().unwrap();
            let Some(state) = inner.conversations.get_mut(&conversation) else {
                return false;
            };
            if !state.paused {
                return false;
            }
            state.paused = false;
            self.write_mirror_locked(&inner, conversation);
            true
        };
        if changed {
            self.gate.cv.notify_all();
            self.gate.wake(conversation);
        }
        changed
    }

    pub fn is_paused(&self, conversation: ConversationId) -> bool {
        self.inner
            .lock()
            .unwrap()
            .conversations
            .get(&conversation)
            .is_some_and(|s| s.paused)
    }

    pub fn pause_epoch(&self, conversation: ConversationId) -> u64 {
        self.inner
            .lock()
            .unwrap()
            .conversations
            .get(&conversation)
            .map(|s| s.pause_epoch)
            .unwrap_or(0)
    }

    #[cfg(test)]
    pub fn pause_epoch_refusal(&self, session: u64, stamped_epoch: u64) -> Option<BridgeError> {
        let conversation = self.conversation_for(session)?;
        (self.pause_epoch(conversation) != stamped_epoch).then(BridgeError::user_took_over)
    }

    /// Record the agent's current/last tab and step for status strip and Take over.
    fn note_tool_activity(
        &self,
        conversation: ConversationId,
        tab: Option<TabId>,
        tab_title: Option<String>,
        step: Option<String>,
    ) {
        let woke = {
            let mut inner = self.inner.lock().unwrap();
            let Some(state) = inner.conversations.get_mut(&conversation) else {
                return;
            };
            if state.active_turn.is_none() {
                return;
            }
            state.status_has_tool_call = true;
            if let Some(t) = tab {
                state.last_tab = Some(t);
            }
            if let Some(title) = tab_title {
                state.status_tab = title;
            }
            if let Some(s) = step {
                state.status_step = s;
            }
            true
        };
        if woke {
            self.gate.wake(conversation);
        }
    }

    pub fn current_agent_tab(&self, conversation: ConversationId) -> Option<TabId> {
        self.inner
            .lock()
            .unwrap()
            .conversations
            .get(&conversation)
            .and_then(|s| s.last_tab)
    }

    pub fn agent_status(&self, conversation: ConversationId) -> AgentStatus {
        let inner = self.inner.lock().unwrap();
        let Some(state) = inner.conversations.get(&conversation) else {
            return AgentStatus::hidden();
        };
        if state.active_turn.is_none() {
            return AgentStatus::hidden();
        }
        if state.paused {
            return AgentStatus {
                state: "paused".into(),
                tab: state.status_tab.clone(),
                step: state.status_step.clone(),
            };
        }
        if state.status_has_tool_call {
            return AgentStatus {
                state: "working".into(),
                tab: state.status_tab.clone(),
                step: state.status_step.clone(),
            };
        }
        AgentStatus::hidden()
    }

    /// S-09: if paused, wait up to 60 s (holding no admission slot).
    /// - Continue: reads run (returning current `pause_epoch`); changing calls
    ///   return `user_resumed` (audit `cancelled`).
    /// - 60 s elapsed: returns `agent_paused` (audit `expired`).
    /// - Stop / turn end / revocation: returns `user_cancelled` (audit `cancelled`).
    fn wait_while_paused(
        &self,
        conversation: ConversationId,
        turn: u64,
        is_mutating: bool,
        call_arrived: Instant,
    ) -> Result<u64, (BridgeError, AuditDecision)> {
        // One read of both: a pause landing between two separate reads would
        // hand this call the post-pause epoch and let it run while paused.
        let (paused, epoch) = self
            .inner
            .lock()
            .unwrap()
            .conversations
            .get(&conversation)
            .map_or((false, 0), |s| (s.paused, s.pause_epoch));
        if !paused {
            return Ok(epoch);
        }
        let mut convs = self.gate.convs.lock().unwrap();
        loop {
            if self.active_turn(conversation).map(|t| t.n) != Some(turn) {
                return Err((BridgeError::user_cancelled(), AuditDecision::Cancelled));
            }
            if is_mutating {
                if self.is_summary_turn(conversation) {
                    return Err((BridgeError::summary_read_only(), AuditDecision::Refused));
                }
                if self.is_read_only(conversation) {
                    return Err((BridgeError::read_only(), AuditDecision::Refused));
                }
            }
            if !self.is_paused(conversation) {
                return if is_mutating {
                    Err((BridgeError::user_resumed(), AuditDecision::Cancelled))
                } else {
                    Ok(self.pause_epoch(conversation))
                };
            }
            let now = self.gate.now();
            if now.duration_since(call_arrived) >= PAUSE_WAIT_LIMIT {
                return Err((BridgeError::agent_paused(), AuditDecision::Expired));
            }
            let (guard, _) = self
                .gate
                .cv
                .wait_timeout(convs, Duration::from_millis(20))
                .unwrap();
            convs = guard;
        }
    }

    /// S-06: set per-conversation read-only switch. Takes effect immediately,
    /// including queued calls in the gate and driver drain.
    pub fn set_read_only(&self, conversation: ConversationId, on: bool) {
        {
            let mut inner = self.inner.lock().unwrap();
            if let Some(state) = inner.conversations.get_mut(&conversation) {
                state.read_only = on;
            }
            self.write_mirror_locked(&inner, conversation);
        }
        if on {
            let now = self.gate.now();
            {
                let mut convs = self.gate.convs.lock().unwrap();
                if let Some(state) = convs.get_mut(&conversation) {
                    state.refuse_changing_read_only(now);
                }
            }
            self.gate.cv.notify_all();
            self.gate.wake(conversation);
        }
    }

    pub fn is_read_only(&self, conversation: ConversationId) -> bool {
        self.inner
            .lock()
            .unwrap()
            .conversations
            .get(&conversation)
            .is_some_and(|s| s.read_only)
    }

    #[cfg(test)]
    pub fn read_only_refusal(&self, session: u64) -> Option<BridgeError> {
        let conversation = self.conversation_for(session)?;
        self.is_read_only(conversation).then(BridgeError::read_only)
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

    /// Full revocation: token + state dropped (above), gate entries and wakes
    /// removed so parked waiters wake with `user_cancelled`, then every
    /// attached session's generation bumped and mirror cleared. Idempotent.
    pub fn revoke_full(&self, conversation: ConversationId) -> Vec<u64> {
        let sessions = self.revoke(conversation);
        let wake = {
            let mut convs = self.gate.convs.lock().unwrap();
            convs.remove(&conversation);
            self.gate.wakes.lock().unwrap().remove(&conversation)
        };
        self.gate.cv.notify_all();
        if let Some(w) = wake {
            w();
        }
        if let Some(windows) = self.windows.lock().unwrap().clone() {
            for session in &sessions {
                windows.clear_bridge_turn(*session);
                windows.clear_bridge_read_only(*session);
                windows.clear_bridge_pause_epoch(*session);
                windows.revoke_session(*session);
            }
        }
        if let Some(hook) = self.on_revoke.lock().unwrap().clone() {
            hook(sessions.clone());
        }
        sessions
    }

    // ---- D-03 gate (per conversation; see GateConv) ----

    #[cfg(test)]
    pub fn set_gate_clock(&self, clock: GateClock) {
        *self.gate.clock.lock().unwrap() = clock;
    }

    pub fn gate_now(&self) -> Instant {
        self.gate.now()
    }

    /// Stops so far; `None` once the conversation ended.
    pub fn stops(&self, conversation: ConversationId) -> Option<u64> {
        self.inner
            .lock()
            .unwrap()
            .conversations
            .get(&conversation)
            .map(|s| s.stops)
    }

    /// Ask the user to allow one agent download. Called from the download
    /// approval background thread; parks there, never on the main thread.
    pub fn gate_wait_download(
        &self,
        ask: &DownloadAsk,
    ) -> Result<AuditDecision, (BridgeError, AuditDecision)> {
        if self.stops(ask.conversation).is_none() {
            return Err((BridgeError::approval_unavailable(), AuditDecision::Refused));
        }
        let host = clean_host(&ask.host);
        let url = format!("https://{host}/");
        let shown_host = card_host(&url);
        let host = if shown_host.is_empty() {
            host
        } else {
            shown_host
        };
        #[cfg(target_os = "macos")]
        let file = super::downloads::safe_name(&ask.file_name);
        #[cfg(windows)]
        let file = super::downloads::safe_windows_name(&ask.file_name);
        #[cfg(not(any(target_os = "macos", windows)))]
        let file = clean_title(&ask.file_name, 60);
        let key = GateKey::Action {
            class: ActionClass::Download,
            host: host.clone(),
            tab: ask.tab,
        };
        let info = BridgeTabInfo {
            id: ask.tab,
            owner: TabOwner::User,
            sleeping: false,
            title: ask.title.clone(),
            url: format!("https://{host}/"),
        };
        let arrived = self.gate.now();
        self.gate_wait_key(
            ask.conversation,
            key,
            "download",
            &info,
            file,
            true,
            ask.stops,
            arrived,
        )
        .map(|(_, audit)| audit)
    }

    /// Wake callback for the window owning this conversation (its
    /// poll loop drains the gate notifications).
    pub fn register_gate_wake(
        &self,
        conversation: ConversationId,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) {
        self.gate.wakes.lock().unwrap().insert(conversation, wake);
    }

    pub fn set_summary_flag(&self, conversation: ConversationId, on: bool) {
        if let Some(state) = self
            .inner
            .lock()
            .unwrap()
            .conversations
            .get_mut(&conversation)
        {
            state.summary_flag = on;
        }
    }

    /// Summary refusal applies while the host summary flag is set or
    /// the active turn is a Summary turn.
    pub fn is_summary_turn(&self, conversation: ConversationId) -> bool {
        let inner = self.inner.lock().unwrap();
        inner.conversations.get(&conversation).is_some_and(|s| {
            s.summary_flag || s.active_turn.is_some_and(|t| t.kind == TurnKind::Summary)
        })
    }

    /// Classification only (no parking): External, reads, agent tabs,
    /// recorded answers and the harness allow-all proceed; a summary
    /// turn or read-only switch refuses; anything else changing a user
    /// tab must ask.
    pub fn gate_changing_call(
        &self,
        conversation: ConversationId,
        kind: SessionKind,
        tool: &str,
        info: &BridgeTabInfo,
    ) -> GateDecision {
        if kind.is_external() || !is_changing_tool(tool) {
            return GateDecision::Proceed;
        }
        if self.is_summary_turn(conversation) {
            return GateDecision::RefuseSummary;
        }
        if self.is_read_only(conversation) {
            return GateDecision::RefuseReadOnly;
        }
        if !info.owner.is_user() || self.allows_user_changes(conversation) {
            return GateDecision::Proceed;
        }
        self.gate_decision_key(conversation, &GateKey::Tab(info.id))
    }

    pub fn gate_decision_key(&self, conversation: ConversationId, key: &GateKey) -> GateDecision {
        if let GateKey::Action { tab, .. } = key
            && self.recorded_answer_key(conversation, &GateKey::Tab(*tab)) == Some(false)
        {
            return GateDecision::RefuseNoAnswer;
        }
        match self.recorded_answer_key(conversation, key) {
            Some(true) => GateDecision::Proceed,
            Some(false) => GateDecision::RefuseNoAnswer,
            None => GateDecision::Ask,
        }
    }

    pub fn recorded_answer_key(&self, conversation: ConversationId, key: &GateKey) -> Option<bool> {
        self.gate
            .convs
            .lock()
            .unwrap()
            .get(&conversation)
            .and_then(|s| s.answers.get(key).copied())
    }

    pub fn recorded_answer(&self, conversation: ConversationId, tab: TabId) -> Option<bool> {
        self.recorded_answer_key(conversation, &GateKey::Tab(tab))
    }

    pub fn gate_epoch(&self, conversation: ConversationId, tab: TabId) -> u64 {
        self.gate
            .convs
            .lock()
            .unwrap()
            .get(&conversation)
            .map(|s| s.epoch(&GateKey::Tab(tab)))
            .unwrap_or(0)
    }

    #[cfg(test)]
    pub fn gate_parked_count(&self, conversation: ConversationId) -> usize {
        self.gate
            .convs
            .lock()
            .unwrap()
            .get(&conversation)
            .map(|s| s.parked())
            .unwrap_or(0)
    }

    pub fn gate_waiting(&self, conversation: ConversationId) -> bool {
        self.gate
            .convs
            .lock()
            .unwrap()
            .get(&conversation)
            .is_some_and(GateConv::waiting)
    }

    /// Every tab currently waiting on a user approval question.
    pub fn waiting_tabs(&self) -> std::collections::HashSet<TabId> {
        let convs = self.gate.convs.lock().unwrap();
        let mut out = std::collections::HashSet::new();
        for conv in convs.values() {
            if let Some(vis) = &conv.visible {
                out.insert(vis.key.tab());
            }
            for call in &conv.queue {
                out.insert(call.key.tab());
            }
        }
        out
    }

    /// The currently visible question (for card re-render on reopen).
    pub fn gate_visible(&self, conversation: ConversationId) -> Option<VisibleGateQuestion> {
        let now = self.gate.now();
        let mut convs = self.gate.convs.lock().unwrap();
        let state = convs.get_mut(&conversation)?;
        state.sweep(now);
        state.visible.as_ref().map(|v| VisibleGateQuestion {
            pending_id: v.id,
            tab: v.key.tab(),
            tool: v.tool.clone(),
            title: v.title.clone(),
            host: v.host.clone(),
            kind: v.key.kind_str().to_string(),
            target: v.target.clone(),
            can_remember: v.key.can_remember(),
        })
    }

    pub fn drain_gate_notifications(&self, conversation: ConversationId) -> Vec<GateNotification> {
        let now = self.gate.now();
        let mut convs = self.gate.convs.lock().unwrap();
        let Some(state) = convs.get_mut(&conversation) else {
            return Vec::new();
        };
        state.sweep(now);
        state.notifications.drain(..).collect()
    }

    /// Queue a tool line for the owning window's panel (stamps the
    /// shared panel sequence) and wake that window's poll loop.
    pub fn enqueue_tool_line(&self, conversation: ConversationId, mut ev: ToolLineEvent) {
        ev.seq = next_panel_seq();
        {
            let mut convs = self.gate.convs.lock().unwrap();
            // Do not re-create a gate entry after the conversation has been revoked.
            if !self
                .inner
                .lock()
                .unwrap()
                .conversations
                .contains_key(&conversation)
            {
                return;
            }
            convs
                .entry(conversation)
                .or_default()
                .tool_lines
                .push_back(ev);
        }
        self.gate.wake(conversation);
    }

    pub fn drain_tool_lines(&self, conversation: ConversationId) -> Vec<ToolLineEvent> {
        let mut convs = self.gate.convs.lock().unwrap();
        match convs.get_mut(&conversation) {
            Some(state) => state.tool_lines.drain(..).collect(),
            None => Vec::new(),
        }
    }

    /// Run the time-driven sweep now (tests advancing a fake clock).
    #[cfg(test)]
    pub fn gate_tick(&self, conversation: ConversationId) {
        let now = self.gate.now();
        {
            let mut convs = self.gate.convs.lock().unwrap();
            if let Some(state) = convs.get_mut(&conversation) {
                state.sweep(now);
            }
        }
        self.gate.cv.notify_all();
        self.gate.wake(conversation);
    }

    /// Convenience wrapper for a D-03 user-tab question (`GateKey::Tab`).
    #[cfg(test)]
    pub fn gate_wait(
        &self,
        conversation: ConversationId,
        tool: &str,
        info: &BridgeTabInfo,
        turn: u64,
    ) -> Result<u64, BridgeError> {
        self.gate_wait_key(
            conversation,
            GateKey::Tab(info.id),
            tool,
            info,
            String::new(),
            true,
            turn,
            self.gate.now(),
        )
        .map(|(epoch, _)| epoch)
        .map_err(|(e, _)| e)
    }

    /// Park the calling handler thread until its question resolves.
    /// Returns `(answer_epoch, AuditDecision)` on Allow, or `(BridgeError, AuditDecision)`
    /// on refusal/denial/expiry/cancellation so the audit log records the exact
    /// decision without guessing from error strings.
    /// `turn` is the turn that made the call; for a download, the stop count.
    #[allow(clippy::too_many_arguments)]
    pub fn gate_wait_key(
        &self,
        conversation: ConversationId,
        key: GateKey,
        tool: &str,
        info: &BridgeTabInfo,
        target: String,
        is_changing: bool,
        turn: u64,
        call_arrived: Instant,
    ) -> Result<(u64, AuditDecision), (BridgeError, AuditDecision)> {
        let arrived = self.gate.now();
        let id;
        {
            let mut convs = self.gate.convs.lock().unwrap();
            // Stop / revocation clears the turn before removing gate state:
            // bail before inserting into `convs` so revoked conversations never leak.
            let current = if never_remembered(&key) {
                self.stops(conversation)
            } else {
                self.active_turn(conversation).map(|t| t.n)
            };
            if current != Some(turn) {
                return Err((BridgeError::no_active_turn(), AuditDecision::Cancelled));
            }
            let state = convs.entry(conversation).or_default();
            state.sweep(arrived);
            if is_changing {
                if self.is_summary_turn(conversation) {
                    return Err((BridgeError::summary_read_only(), AuditDecision::Refused));
                }
                if self.is_read_only(conversation) {
                    return Err((BridgeError::read_only(), AuditDecision::Refused));
                }
                if self.is_paused(conversation) {
                    return Err((BridgeError::user_took_over(), AuditDecision::Cancelled));
                }
                if let GateKey::Action { tab, .. } = &key
                    && state.answers.get(&GateKey::Tab(*tab)) == Some(&false)
                {
                    return Err((BridgeError::user_did_not_allow(), AuditDecision::Refused));
                }
            }
            if let Some(answer) = state.answers.get(&key).copied() {
                let epoch = state.epoch(&key);
                return if answer {
                    let audit = match key {
                        GateKey::Tab(_) | GateKey::Wake(_) => AuditDecision::AllowedTab,
                        GateKey::Action { .. } => AuditDecision::AllowedTask,
                    };
                    Ok((epoch, audit))
                } else {
                    Err((BridgeError::user_did_not_allow(), AuditDecision::Refused))
                };
            }
            if never_remembered(&key) && state.download_waiting() >= MAX_WAITING_DOWNLOADS {
                return Err((
                    BridgeError::new(
                        "gate_queue_full",
                        "too many downloads are already waiting for the user",
                    ),
                    AuditDecision::Refused,
                ));
            }
            if state.parked() >= MAX_PARKED_PER_CONVERSATION {
                return Err((
                    GateDecision::RefuseQueueFull.refusal().unwrap(),
                    AuditDecision::Refused,
                ));
            }
            id = next_gate_id();
            let mut call = GateCall {
                id,
                key,
                tool: tool.to_string(),
                title: Some(sanitize_card_title(&info.title))
                    .filter(|t| !t.is_empty())
                    .unwrap_or_else(|| tr("Untitled page").into()),
                host: card_host(&info.url),
                target,
                is_changing,
                arrived,
                call_arrived,
                visible_since: None,
                guard_since: arrived,
            };
            if state.visible.is_none() && state.queue.is_empty() {
                call.visible_since = Some(arrived);
                state.push_asked(&call);
                state.visible = Some(call);
            } else {
                state.queue.push_back(call);
            }
        }
        self.gate.cv.notify_all();
        self.gate.wake(conversation);
        let mut convs = self.gate.convs.lock().unwrap();
        loop {
            let now = self.gate.now();
            let Some(state) = convs.get_mut(&conversation) else {
                // Revoked and removed from gate.convs: release waiter immediately.
                return Err((BridgeError::user_cancelled(), AuditDecision::Cancelled));
            };
            state.sweep(now);
            if let Some((decision, epoch, audit)) = state.outcomes.remove(&id) {
                drop(convs);
                // Expiry and promotion happen on this thread: the
                // window has to redraw the card.
                self.gate.wake(conversation);
                return match decision.refusal() {
                    None => Ok((epoch, audit)),
                    Some(e) => Err((e, audit)),
                };
            }
            let (lock_guard, _) = self
                .gate
                .cv
                .wait_timeout(convs, Duration::from_millis(100))
                .unwrap();
            convs = lock_guard;
        }
    }

    /// Host-side answer validation: pending id must match the visible
    /// slot and the 500 ms guard must have elapsed.
    /// - `Tab` / `Wake`: ignores `remember`; records for the conversation.
    /// - `Action`: `allow: false` records task-scoped deny; `allow: true`
    ///   with `remember: true` records task-scoped allow iff `can_remember`
    ///   is true (`Pay` is never remembered even if the panel sends true).
    pub fn answer_permission(
        &self,
        conversation: ConversationId,
        pending_id: u64,
        allow: bool,
        remember: bool,
    ) -> bool {
        let now = self.gate.now();
        let answered = {
            let mut convs = self.gate.convs.lock().unwrap();
            let Some(state) = convs.get_mut(&conversation) else {
                return false;
            };
            state.sweep(now);
            let Some(vis) = state.visible.clone() else {
                return false;
            };
            if vis.id != pending_id || now.duration_since(vis.guard_since) < GATE_GUARD {
                return false;
            }
            state.visible = None;
            let (should_record, audit) = if !allow {
                (true, AuditDecision::Denied)
            } else {
                match &vis.key {
                    GateKey::Tab(_) | GateKey::Wake(_) => (true, AuditDecision::AllowedTab),
                    GateKey::Action { class, .. } => {
                        if remember && class.can_remember() {
                            (true, AuditDecision::AllowedTask)
                        } else {
                            (false, AuditDecision::AllowedOnce)
                        }
                    }
                }
            };
            if should_record && !never_remembered(&vis.key) {
                state.record(vis.key.clone(), allow);
            }
            state.finish(
                vis.clone(),
                if allow {
                    GateDecision::Proceed
                } else {
                    GateDecision::RefuseDenied
                },
                audit,
            );
            state
                .notifications
                .push_back(GateNotification::Resolved { pending_id });
            if !allow && matches!(vis.key, GateKey::Tab(_)) {
                let line_id = state.issue_line(&vis, now);
                state
                    .notifications
                    .push_back(GateNotification::NoAnswerLine {
                        line_id,
                        title: vis.title.clone(),
                        expired: false,
                    });
            }
            if should_record && !never_remembered(&vis.key) {
                // Queued same-key calls were never shown a visible card: mark them Refused, not Denied.
                state.release_same_key(&vis.key, GateDecision::RefuseNoAnswer);
            }
            state.promote(now);
            true
        };
        if answered {
            self.gate.cv.notify_all();
            self.gate.wake(conversation);
        }
        answered
    }

    /// Cancel parked calls and drop task-scoped (`Action`) answers (S-01).
    fn cancel_gate_and_clear_task(&self, conversation: ConversationId, keep_downloads: bool) {
        let now = self.gate.now();
        let keep = |call: &GateCall| keep_downloads && never_remembered(&call.key);
        {
            let mut convs = self.gate.convs.lock().unwrap();
            if let Some(state) = convs.get_mut(&conversation) {
                if let Some(vis) = state.visible.take_if(|vis| !keep(vis)) {
                    state
                        .notifications
                        .push_back(GateNotification::Resolved { pending_id: vis.id });
                    state.finish(vis, GateDecision::RefuseCancelled, AuditDecision::Cancelled);
                }
                for call in std::mem::take(&mut state.queue) {
                    if keep(&call) {
                        state.queue.push_back(call);
                        continue;
                    }
                    state.finish(
                        call,
                        GateDecision::RefuseCancelled,
                        AuditDecision::Cancelled,
                    );
                }
                state.clear_task_answers();
                state.promote(now);
            }
        }
        self.gate.cv.notify_all();
        self.gate.wake(conversation);
    }

    /// Restart the 500 ms answers guard on the card and every
    /// Allow-this-tab line (panel reopen, cheat close, window key).
    pub fn restart_gate_guards(&self, conversation: ConversationId) {
        let now = self.gate.now();
        let mut convs = self.gate.convs.lock().unwrap();
        if let Some(state) = convs.get_mut(&conversation) {
            if let Some(vis) = &mut state.visible {
                vis.guard_since = now;
            }
            for line in state.lines.values_mut() {
                line.guard_since = now;
            }
        }
    }

    pub fn gate_line_info(
        &self,
        conversation: ConversationId,
        line_id: u64,
    ) -> Option<(TabId, String, String)> {
        self.gate
            .convs
            .lock()
            .unwrap()
            .get(&conversation)
            .and_then(|s| s.lines.get(&line_id))
            .map(|l| (l.tab, l.title.clone(), l.host.clone()))
    }

    /// "Allow this tab" by host line id. Validates the 500 ms guard
    /// and that no allow is already recorded; unknown/stale ids and
    /// tab ids are ignored (they simply never match a live line).
    pub fn allow_tab_by_line(
        &self,
        conversation: ConversationId,
        line_id: u64,
    ) -> Option<(TabId, String, String)> {
        let now = self.gate.now();
        let mut convs = self.gate.convs.lock().unwrap();
        let state = convs.get_mut(&conversation)?;
        let line = state.lines.get(&line_id)?.clone();
        if now.duration_since(line.guard_since) < GATE_GUARD {
            return None;
        }
        if state.answers.get(&GateKey::Tab(line.tab)) == Some(&true) {
            return None;
        }
        state.lines.remove(&line_id);
        let key = GateKey::Tab(line.tab);
        state.record(key.clone(), true);
        state.release_same_key(&key, GateDecision::RefuseNoAnswer);
        Some((line.tab, line.title, line.host))
    }

    /// A tab was closed: resolve its parked questions as no (the
    /// visible card disappears and the thread gets the closed-tab
    /// line; queued same-tab calls refuse too), then drop recorded
    /// answers/lines for the tab in every conversation (tab ids are
    /// never reused, but the answer must not outlive the tab either).
    pub fn forget_gate_tab(&self, tab: TabId) {
        let now = self.gate.now();
        let mut affected: Vec<ConversationId> = Vec::new();
        {
            let mut convs = self.gate.convs.lock().unwrap();
            for (conversation, state) in convs.iter_mut() {
                let visible_here = state.visible.as_ref().is_some_and(|v| v.key.tab() == tab);
                let queued_here = state.queue.iter().any(|c| c.key.tab() == tab);
                if visible_here {
                    let vis = state.visible.take().expect("checked above");
                    if !never_remembered(&vis.key) {
                        state.record(vis.key.clone(), false);
                    }
                    state.finish(
                        vis.clone(),
                        GateDecision::RefuseTabClosed,
                        AuditDecision::Cancelled,
                    );
                    state
                        .notifications
                        .push_back(GateNotification::Resolved { pending_id: vis.id });
                    state.notifications.push_back(GateNotification::TabClosed);
                    let mut keep = VecDeque::new();
                    for call in std::mem::take(&mut state.queue) {
                        if call.key.tab() == tab {
                            state.finish(
                                call,
                                GateDecision::RefuseTabClosed,
                                AuditDecision::Cancelled,
                            );
                        } else {
                            keep.push_back(call);
                        }
                    }
                    state.queue = keep;
                    state.promote(now);
                } else if queued_here {
                    let mut keep = VecDeque::new();
                    for call in std::mem::take(&mut state.queue) {
                        if call.key.tab() == tab {
                            state.finish(
                                call,
                                GateDecision::RefuseTabClosed,
                                AuditDecision::Cancelled,
                            );
                        } else {
                            keep.push_back(call);
                        }
                    }
                    state.queue = keep;
                }
                if visible_here || queued_here {
                    affected.push(*conversation);
                }
                state.answers.retain(|k, _| k.tab() != tab);
                state.epochs.retain(|k, _| k.tab() != tab);
                state.lines.retain(|_, l| l.tab != tab);
            }
        }
        if !affected.is_empty() {
            self.gate.cv.notify_all();
            for conversation in affected {
                self.gate.wake(conversation);
            }
        }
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
        let audit = AuditLog::default_path().and_then(|p| match AuditLog::open(&p) {
            Ok(log) => Some(Arc::new(log)),
            Err(e) => {
                tracing::warn!("audit log unavailable at {}: {e}", p.display());
                None
            }
        });
        let registry = Arc::new(WindowRegistry::new());
        Self::start_with_audit(registry.clone(), bridge_socket_path(), HELLO_TIMEOUT, audit).map(
            |mut s| {
                s.registry = Some(registry);
                s
            },
        )
    }

    #[cfg(test)]
    pub fn start_with(
        windows: Arc<dyn BridgeWindows>,
        socket_path: PathBuf,
        hello_timeout: Duration,
    ) -> std::io::Result<Self> {
        let audit = AuditLog::open(socket_path.with_file_name("audit.jsonl"))
            .ok()
            .map(Arc::new);
        Self::start_with_audit(windows, socket_path, hello_timeout, audit)
    }

    pub fn start_with_audit(
        windows: Arc<dyn BridgeWindows>,
        socket_path: PathBuf,
        hello_timeout: Duration,
        audit: Option<Arc<AuditLog>>,
    ) -> std::io::Result<Self> {
        #[cfg(windows)]
        validate_windows_socket_path(&socket_path)?;
        if let Some(dir) = socket_path.parent() {
            let mut builder = std::fs::DirBuilder::new();
            #[cfg(unix)]
            builder.mode(0o700);
            builder.recursive(true).create(dir)?;
        }
        // Stale-socket probe: a live host answering means this is a
        // second instance — do not bind, unlink, or touch its files.
        // Use symlink_metadata (not Path::exists) because Windows AF_UNIX
        // sockets are reparse points that fail metadata() without
        // FILE_FLAG_OPEN_REPARSE_POINT.
        if std::fs::symlink_metadata(&socket_path).is_ok()
            && UnixStream::connect(&socket_path).is_ok()
        {
            let tokens: TokenRegistry = Arc::new(Mutex::new(HashMap::new()));
            let conversations = ConversationHub {
                inner: Arc::default(),
                gate: Arc::default(),
                tokens: tokens.clone(),
                windows: Arc::default(),
                on_revoke: Arc::default(),
                audit: Arc::new(Mutex::new(audit)),
                audit_version: Arc::default(),
            };
            return Ok(Self {
                external_path: external_path_for(&socket_path),
                socket_path,
                conversations,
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
                gate: Arc::default(),
                tokens: tokens.clone(),
                windows: Arc::default(),
                on_revoke: Arc::default(),
                audit: Arc::new(Mutex::new(audit)),
                audit_version: Arc::default(),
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
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            opts.mode(0o600);
            let written = opts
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
        // Drop the wake-up stream before joining/unlinking so no handle
        // lingers on Windows.
        let woke = self.owns_socket && UnixStream::connect(&self.socket_path).is_ok();
        if woke && let Some(h) = self.accept_handle.take() {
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
        // Admission is taken inside dispatch_inner: a call that must
        // park at the D-03 gate holds NO in-flight slot while parked
        // (it re-checks admission after release, waiting at most
        // GATE_ADMISSION_WAIT). Reads/agent-tab calls keep the
        // immediate accounting.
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
                    &inflight2,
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
            })
            .is_ok();
        if !spawned {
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
    mutating: bool,
    pause_epoch: u64,
) -> BridgeCtx {
    BridgeCtx {
        generation,
        turn,
        no_wake,
        session: kind.session(),
        access,
        external: kind.is_external(),
        gate_epoch: 0,
        mutating,
        pause_epoch,
    }
}

/// Resolve an opaque secret reference (S-11). No password vault exists today,
/// so this always returns `None` (`secret_unavailable`). Never logs or echoes
/// the ref, length, or any hint.
fn resolve_secret(_secret_ref: &str) -> Option<String> {
    None
}

/// Process-unique monotonic audit call id: combines a random 44-bit run
/// prefix with a 20-bit counter so call ids do not collide across restarts
/// even if a Start record was dropped by rotation or a failed write.
pub(crate) fn next_audit_call_id() -> u64 {
    static RUN_PREFIX: LazyLock<u64> = LazyLock::new(|| {
        let raw = (Uuid::new_v4().as_u128() as u64) & 0xFFFF_FFFF_FFF0_0000;
        if raw == 0 { 0x0000_0000_0010_0000 } else { raw }
    });
    static SEQ: AtomicU64 = AtomicU64::new(1);
    *RUN_PREFIX | (SEQ.fetch_add(1, Ordering::Relaxed) & 0x000F_FFFF)
}

pub(crate) fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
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

/// Agent URL allowlist (launched and external alike): http, https (with host),
/// and exact `about:blank` only. The user's own address bar is separate.
fn agent_url_allowed(url: &str) -> bool {
    let Ok(u) = url::Url::parse(url) else {
        return false;
    };
    match u.scheme() {
        "http" | "https" => u.host_str().is_some_and(|h| !h.is_empty()),
        "about" => u.path() == "blank" && u.query().is_none() && u.fragment().is_none(),
        _ => false,
    }
}

fn is_file_url(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| u.scheme() == "file")
}

fn check_url(url: &str) -> Result<(), BridgeError> {
    if !agent_url_allowed(url) {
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

/// One in-flight slot (MAX_INFLIGHT accounting); released on drop.
struct AdmissionGuard(Arc<AtomicUsize>);

impl Drop for AdmissionGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

fn too_many_inflight() -> BridgeError {
    BridgeError::new("too_many_inflight", "too many in-flight calls")
}

/// Immediate admission (reads/agent-tab calls, today's accounting).
fn take_admission(inflight: &Arc<AtomicUsize>) -> Result<AdmissionGuard, BridgeError> {
    loop {
        let cur = inflight.load(Ordering::Relaxed);
        if cur >= MAX_INFLIGHT {
            return Err(too_many_inflight());
        }
        if inflight
            .compare_exchange(cur, cur + 1, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            return Ok(AdmissionGuard(inflight.clone()));
        }
    }
}

/// Post-gate admission: wait at most GATE_ADMISSION_WAIT (gate clock)
/// for a slot. The gate answer already recorded stands either way.
fn take_admission_after_gate(
    inflight: &Arc<AtomicUsize>,
    hub: &ConversationHub,
) -> Result<AdmissionGuard, BridgeError> {
    let deadline = hub.gate_now() + GATE_ADMISSION_WAIT;
    loop {
        match take_admission(inflight) {
            Ok(g) => return Ok(g),
            Err(_) => {
                if hub.gate_now() >= deadline {
                    return Err(too_many_inflight());
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }
}

struct ToolLineCtx {
    conversation: ConversationId,
    call_id: u64,
    tab_id: Option<TabId>,
    tab_title: String,
    running_phrase: String,
    done_phrase: String,
}

/// Metadata collected during `dispatch_inner` for the Audit Phase::End record.
#[derive(Default)]
struct AuditMeta {
    decision: Option<AuditDecision>,
    target: String,
    tab_id: Option<u64>,
    tab_title: Option<String>,
    host: Option<String>,
}

impl AuditMeta {
    fn decision_or_none(&self) -> AuditDecision {
        self.decision.unwrap_or(AuditDecision::None)
    }
}

/// Per-call audit context so changing actions write `Phase::Start` to
/// `audit.jsonl` only right before running, failing closed on write error.
struct AuditRun {
    call_id: u64,
    agent: String,
    session_kind: String,
    action: String,
    init_tab_id: u64,
    init_tab_title: String,
    init_host: String,
    started_changing: bool,
    start_failed: bool,
}

impl AuditRun {
    fn write_changing_start(
        &mut self,
        hub: &ConversationHub,
        meta: &AuditMeta,
    ) -> Result<(), BridgeError> {
        let record = AuditRecord {
            time_ms: now_epoch_ms(),
            call_id: self.call_id,
            phase: Phase::Start,
            agent: self.agent.clone(),
            session_kind: self.session_kind.clone(),
            tab_id: meta.tab_id.unwrap_or(self.init_tab_id),
            tab_title: meta
                .tab_title
                .clone()
                .unwrap_or_else(|| self.init_tab_title.clone()),
            host: meta.host.clone().unwrap_or_else(|| self.init_host.clone()),
            action: self.action.clone(),
            target: meta.target.clone(),
            decision: meta.decision_or_none().as_str().to_string(),
            outcome: String::new(),
            error_code: String::new(),
        };
        if hub.audit_append_to(AuditStream::Changing, &record) {
            self.started_changing = true;
            Ok(())
        } else {
            self.start_failed = true;
            Err(BridgeError::audit_unavailable())
        }
    }
}

/// Resolve the tool-line context at dispatch start (running line
/// takes its sequence here). Launched panel sessions only; the label
/// comes from the resolved tab, never from tool arguments beyond a
/// navigate target's bare hostname.
fn tool_line_ctx(
    windows: &Arc<dyn BridgeWindows>,
    hub: &ConversationHub,
    kind: SessionKind,
    req: &Value,
    current: Option<TabId>,
    tool: &str,
) -> Option<ToolLineCtx> {
    if kind.is_external() {
        return None;
    }
    let needs_tab = matches!(
        tool,
        "snapshot"
            | "extract"
            | "click"
            | "type"
            | "navigate"
            | "back"
            | "forward"
            | "wait"
            | "scroll"
    );
    let no_tab = matches!(
        tool,
        "list_tabs" | "create_tab" | "select_tab" | "close_tab"
    );
    if !needs_tab && !no_tab {
        return None;
    }
    let conversation = hub.conversation_for(kind.session())?;
    let mut label = String::new();
    let mut host = String::new();
    let mut tab_id = None;
    let mut tab_title = String::new();
    if needs_tab {
        let info = resolve_page(windows, kind, req, current)
            .map(|(_, info)| info)
            .ok()
            .or_else(|| {
                pick_tab(req, current)
                    .ok()
                    .and_then(|tab| windows.tabs().into_iter().find(|t| t.id == tab))
            });
        if let Some(ref i) = info {
            tab_id = Some(i.id);
            tab_title = clean_title(&i.title, 40);
            if tab_title.is_empty() {
                tab_title = card_host(&i.url);
            }
        }
        label = info
            .as_ref()
            .map(tool_tab_label)
            .unwrap_or_else(|| "this tab".into());
    }
    if tool == "navigate" {
        let url = req
            .get("args")
            .and_then(|a| a.get("url"))
            .and_then(|u| u.as_str())
            .unwrap_or("");
        host = card_host(url);
        if host.is_empty() {
            host = label.clone();
        }
    }
    let running_phrase = tool_phrase(tool, false, &label, &host)?;
    let done_phrase = tool_phrase(tool, true, &label, &host)?;
    Some(ToolLineCtx {
        conversation,
        call_id: next_gate_id(),
        tab_id,
        tab_title,
        running_phrase,
        done_phrase,
    })
}

fn audit_initial_tab_info(
    windows: &Arc<dyn BridgeWindows>,
    kind: SessionKind,
    req: &Value,
    current: Option<TabId>,
    tool: &str,
) -> (u64, String, String, String) {
    let mut tab_id = 0u64;
    let mut tab_title = String::new();
    let mut host = String::new();
    let mut target = String::new();
    if let Ok(tab) = pick_tab(req, current)
        && let Some(info) = windows.tabs().into_iter().find(|t| t.id == tab)
        && (!kind.is_external() || info.owner == TabOwner::Agent(kind.session()))
    {
        tab_id = info.id.0;
        tab_title = info.title;
        host = card_host(&info.url);
    }
    if tool == "navigate"
        && let Some(url) = req
            .get("args")
            .and_then(|a| a.get("url"))
            .and_then(|u| u.as_str())
    {
        let h = card_host(url);
        if !h.is_empty() {
            host = h.clone();
            target = h;
        }
    } else if tool == "create_tab"
        && let Some(url) = req
            .get("args")
            .and_then(|a| a.get("url"))
            .and_then(|u| u.as_str())
    {
        let h = card_host(url);
        if !h.is_empty() {
            host = h;
        }
    }
    (tab_id, tab_title, host, target)
}

/// The tool name for the audit log. An unknown name is text the agent
/// made up, so it is never written.
fn audit_action(tool: &str) -> &str {
    match tool {
        "list_tabs" | "create_tab" | "select_tab" | "close_tab" | "snapshot" | "click" | "type"
        | "navigate" | "back" | "forward" | "wait" | "scroll" | "extract" => tool,
        _ => "unknown",
    }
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
    inflight: &Arc<AtomicUsize>,
) -> (Value, CurrentUpdate) {
    let id = req.get("id").cloned().unwrap_or(Value::Null);
    let tool = req.get("tool").and_then(|t| t.as_str()).unwrap_or("");
    // Unturned launched calls and unknown tools write nothing to the audit log.
    if !kind.is_external() {
        let has_turn = hub
            .conversation_for(kind.session())
            .and_then(|c| hub.active_turn(c))
            .is_some();
        if !has_turn {
            return (
                err_reply(id, &BridgeError::no_active_turn()),
                CurrentUpdate::Keep,
            );
        }
    }
    if audit_action(tool) == "unknown" {
        return (
            err_reply(
                id,
                &BridgeError::new("unknown_tool", format!("unknown tool: {tool}")),
            ),
            CurrentUpdate::Keep,
        );
    }
    let is_mutating_audit = is_mutating_action(tool);
    let line_ctx = tool_line_ctx(windows, hub, kind, req, current, tool);
    if let Some(ctx) = &line_ctx {
        hub.note_tool_activity(
            ctx.conversation,
            ctx.tab_id,
            if ctx.tab_title.is_empty() {
                None
            } else {
                Some(ctx.tab_title.clone())
            },
            Some(ctx.running_phrase.clone()),
        );
        hub.enqueue_tool_line(
            ctx.conversation,
            ToolLineEvent {
                seq: 0,
                call_id: ctx.call_id,
                phrase: ctx.running_phrase.clone(),
                done_phrase: ctx.done_phrase.clone(),
                state: ToolLineState::Running,
            },
        );
    }

    // S-10: reads log Start+End to `audit-reads.jsonl` (best-effort). Changing
    // actions defer Start until right before execution (after validation,
    // read-only, summary, pause and permission answer), failing closed there.
    let audit_call_id = next_audit_call_id();
    let (agent, session_kind) = if kind.is_external() {
        ("external".to_string(), "external".to_string())
    } else {
        let name = hub
            .conversation_for(kind.session())
            .map(|c| hub.agent_name(c))
            .unwrap_or_else(|| "agent".into());
        (name, "launched".to_string())
    };
    let (init_tab_id, init_tab_title, init_host, init_target) =
        audit_initial_tab_info(windows, kind, req, current, tool);
    let action_name = audit_action(tool).to_string();
    if !is_mutating_audit {
        let start_record = AuditRecord {
            time_ms: now_epoch_ms(),
            call_id: audit_call_id,
            phase: Phase::Start,
            agent: agent.clone(),
            session_kind: session_kind.clone(),
            tab_id: init_tab_id,
            tab_title: init_tab_title.clone(),
            host: init_host.clone(),
            action: action_name.clone(),
            target: init_target.clone(),
            decision: String::new(),
            outcome: String::new(),
            error_code: String::new(),
        };
        let _ = hub.audit_append_to(AuditStream::Other, &start_record);
    }

    let mut audit_run = AuditRun {
        call_id: audit_call_id,
        agent: agent.clone(),
        session_kind: session_kind.clone(),
        action: action_name.clone(),
        init_tab_id,
        init_tab_title: init_tab_title.clone(),
        init_host: init_host.clone(),
        started_changing: false,
        start_failed: false,
    };
    let mut audit_meta = AuditMeta {
        target: init_target,
        ..AuditMeta::default()
    };
    let inner = dispatch_inner(
        windows,
        limiter,
        live_sessions,
        hub,
        kind,
        req,
        current,
        generation,
        inflight,
        &mut audit_meta,
        &mut audit_run,
    );

    // Record created tab as current agent tab for Take over / status strip.
    if let Ok((_, CurrentUpdate::Set(new_tab))) = &inner
        && let Some(ctx) = &line_ctx
    {
        hub.note_tool_activity(ctx.conversation, Some(*new_tab), None, None);
    }

    if !audit_run.start_failed {
        let (outcome_str, error_code) = match &inner {
            Ok(_) => ("ok".to_string(), String::new()),
            Err(e) => ("failed".to_string(), e.code.clone()),
        };
        let decision = audit_meta.decision_or_none().as_str().to_string();
        let end_record = AuditRecord {
            time_ms: now_epoch_ms(),
            call_id: audit_call_id,
            phase: Phase::End,
            agent,
            session_kind,
            tab_id: audit_meta.tab_id.unwrap_or(init_tab_id),
            tab_title: audit_meta.tab_title.unwrap_or(init_tab_title),
            host: audit_meta.host.unwrap_or(init_host),
            action: action_name,
            target: audit_meta.target,
            decision,
            outcome: outcome_str,
            error_code,
        };
        // `audit.jsonl` holds only changing actions that ran, plus visible-card refusals.
        let end_stream = if !is_mutating_audit {
            AuditStream::Other
        } else if audit_run.started_changing || audit_meta.decision == Some(AuditDecision::Denied) {
            AuditStream::Changing
        } else {
            AuditStream::Other
        };
        let _ = hub.audit_append_to(end_stream, &end_record);
    }

    if let Some(ctx) = &line_ctx {
        let (phrase, state) = if inner.is_ok() {
            (ctx.done_phrase.clone(), ToolLineState::Done)
        } else {
            (ctx.done_phrase.clone(), ToolLineState::Failed)
        };
        hub.enqueue_tool_line(
            ctx.conversation,
            ToolLineEvent {
                seq: 0,
                call_id: ctx.call_id,
                phrase,
                done_phrase: ctx.done_phrase.clone(),
                state,
            },
        );
    }
    match inner {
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
    inflight: &Arc<AtomicUsize>,
    audit_meta: &mut AuditMeta,
    audit_run: &mut AuditRun,
) -> Result<(Value, CurrentUpdate), BridgeError> {
    let call_arrived = hub.gate_now();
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
    // A summary or read-only switch only reads. Agent tabs count too:
    // text on the page could otherwise make the agent act of its choosing.
    let mutating_tool = is_mutating_action(tool);
    if let Some((conversation, _)) = launched
        && mutating_tool
    {
        if hub.is_summary_turn(conversation) {
            audit_meta.decision = Some(AuditDecision::Refused);
            return Err(BridgeError::summary_read_only());
        }
        if hub.is_read_only(conversation) {
            audit_meta.decision = Some(AuditDecision::Refused);
            return Err(BridgeError::read_only());
        }
    }
    // S-09: if paused, wait up to 60 s BEFORE taking any admission slot.
    let pause_epoch = if let Some((conversation, turn_n)) = launched {
        match hub.wait_while_paused(conversation, turn_n, mutating_tool, call_arrived) {
            Ok(epoch) => epoch,
            Err((e, dec)) => {
                audit_meta.decision = Some(dec);
                return Err(e);
            }
        }
    } else {
        0
    };
    let is_page_tool = matches!(
        tool,
        "snapshot"
            | "click"
            | "type"
            | "navigate"
            | "back"
            | "forward"
            | "wait"
            | "scroll"
            | "extract"
    );
    // Page tools take their admission slot after any gate wait (parked
    // calls hold none, including S-07 wake cards on read tools).
    let _admission = if is_page_tool {
        None
    } else {
        Some(take_admission(inflight)?)
    };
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
                check_url(u)?;
            }
            if let Some((conversation, _)) = launched {
                if hub.is_read_only(conversation) {
                    audit_meta.decision = Some(AuditDecision::Refused);
                    return Err(BridgeError::read_only());
                }
                if hub.pause_epoch(conversation) != pause_epoch {
                    audit_meta.decision = Some(AuditDecision::Cancelled);
                    return Err(BridgeError::user_took_over());
                }
            }
            // Reserve BEFORE dispatch (guard dropped inside reserve);
            // the reservation converts once the tab exists in the
            // model and is released on pre-insert failure. A timeout
            // AFTER insertion leaves the model count carrying the tab,
            // so releasing the reservation neither leaks nor doubles.
            limiter.reserve(windows, kind, live_sessions)?;
            if let Err(e) = audit_run.write_changing_start(hub, audit_meta) {
                limiter.release();
                return Err(e);
            }
            let ctx = ctx_for(
                kind,
                generation,
                turn,
                BridgeAccess::PageOps,
                false,
                true,
                pause_epoch,
            );
            let result = windows.create_background(kind.session(), url, ctx);
            limiter.release();
            let id = match result {
                Ok(id) => id,
                Err(e) => {
                    if let Some((conversation, _)) = launched {
                        if hub.is_read_only(conversation) {
                            audit_meta.decision = Some(AuditDecision::Refused);
                        } else if hub.pause_epoch(conversation) != pause_epoch {
                            audit_meta.decision = Some(AuditDecision::Cancelled);
                        }
                    }
                    return Err(e);
                }
            };
            audit_meta.tab_id = Some(id.0);
            Ok((json!({"tab": id.0}), CurrentUpdate::Set(id)))
        }
        "select_tab" => {
            let tab = pick_tab(req, current)?;
            resolve_tab(kind, &windows.tabs(), tab, Access::PageOps)?;
            Ok((json!({"selected": tab.0}), CurrentUpdate::Set(tab)))
        }
        "snapshot" | "click" | "type" | "navigate" | "back" | "forward" | "wait" | "scroll"
        | "extract" => {
            let tab = pick_tab(req, current)?;
            let info = resolve_tab_for_page(kind, &windows.tabs(), tab)?;
            // Refuse page tools on an agent-owned tab whose current URL is file://.
            if !info.owner.is_user()
                && matches!(
                    tool,
                    "snapshot" | "extract" | "click" | "type" | "scroll" | "wait"
                )
                && is_file_url(&info.url)
            {
                return Err(invalid("file url not allowed"));
            }
            audit_meta.tab_id = Some(info.id.0);
            audit_meta.tab_title = Some(info.title.clone());
            if tool != "navigate" {
                audit_meta.host = Some(card_host(&info.url));
            }
            let changing = is_changing_tool(tool);
            let mut parked = false;
            let mut woke_user_tab = false;

            // S-04 fast refusal: a recorded D-03 "no" for a user tab refuses
            // any changing call at once (even consequential or sleeping) with
            // no card and no page access.
            if changing
                && let Some((conversation, _)) = launched
                && info.owner.is_user()
                && !hub.allows_user_changes(conversation)
                && hub.recorded_answer(conversation, tab) == Some(false)
            {
                audit_meta.decision = Some(AuditDecision::Refused);
                return Err(BridgeError::user_did_not_allow());
            }

            // S-07: sleeping user tab wakes only with the user's approval
            // (Launched only; External already received tab_not_found above).
            if let Some((conversation, _)) = launched
                && info.owner.is_user()
                && info.sleeping
            {
                if !hub.allows_user_changes(conversation) {
                    let wake_key = GateKey::Wake(tab);
                    match hub.gate_decision_key(conversation, &wake_key) {
                        GateDecision::Proceed => {
                            audit_meta.decision = Some(AuditDecision::AllowedTab);
                        }
                        GateDecision::Ask => {
                            let (_, dec) = match hub.gate_wait_key(
                                conversation,
                                wake_key,
                                tool,
                                &info,
                                String::new(),
                                changing,
                                turn,
                                call_arrived,
                            ) {
                                Ok(v) => v,
                                Err((e, dec)) => {
                                    audit_meta.decision = Some(dec);
                                    return Err(e);
                                }
                            };
                            audit_meta.decision = Some(dec);
                            parked = true;
                            if changing {
                                if hub.is_summary_turn(conversation) {
                                    audit_meta.decision = Some(AuditDecision::Refused);
                                    return Err(BridgeError::summary_read_only());
                                }
                                if hub.is_read_only(conversation) {
                                    audit_meta.decision = Some(AuditDecision::Refused);
                                    return Err(BridgeError::read_only());
                                }
                                if hub.pause_epoch(conversation) != pause_epoch {
                                    audit_meta.decision = Some(AuditDecision::Cancelled);
                                    return Err(BridgeError::user_took_over());
                                }
                                if hub.recorded_answer(conversation, tab) == Some(false) {
                                    audit_meta.decision = Some(AuditDecision::Refused);
                                    return Err(BridgeError::user_did_not_allow());
                                }
                            }
                            let now_info = resolve_tab_for_page(kind, &windows.tabs(), tab)?;
                            if !now_info.owner.is_user() {
                                return Err(BridgeError::gate_invalidated());
                            }
                        }
                        decision => {
                            audit_meta.decision = Some(decision.audit_decision());
                            return Err(decision.refusal().expect("refusal"));
                        }
                    }
                }
                woke_user_tab = true;
                if changing {
                    let _wake_admission = if parked {
                        take_admission_after_gate(inflight, hub)?
                    } else {
                        take_admission(inflight)?
                    };
                    if hub.is_summary_turn(conversation) {
                        audit_meta.decision = Some(AuditDecision::Refused);
                        return Err(BridgeError::summary_read_only());
                    }
                    if hub.is_read_only(conversation) {
                        audit_meta.decision = Some(AuditDecision::Refused);
                        return Err(BridgeError::read_only());
                    }
                    let wake_ctx = ctx_for(
                        kind,
                        generation,
                        turn,
                        BridgeAccess::PageOps,
                        false,
                        false,
                        pause_epoch,
                    );
                    windows.wake_tab(tab, wake_ctx)?;
                    // S-07: wake does not grant changes, and never shows a
                    // second card in the same call.
                    return Err(BridgeError::tab_awake());
                }
            }

            if tool == "snapshot" {
                let _snap_admission = if parked {
                    take_admission_after_gate(inflight, hub)?
                } else {
                    take_admission(inflight)?
                };
                let ctx = ctx_for(
                    kind,
                    generation,
                    turn,
                    BridgeAccess::PageOps,
                    info.owner.is_user() && !woke_user_tab,
                    false,
                    pause_epoch,
                );
                let snap = windows.snapshot(tab, ctx);
                recheck_owner(windows, kind, tab)?;
                let snap = snap?;
                return Ok((
                    serde_json::to_value(&snap).unwrap_or(Value::Null),
                    CurrentUpdate::Keep,
                ));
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

            // S-11: for `type`, accept exactly one of `text` and `secret_ref`.
            let mut pending_secret_ref: Option<String> = None;

            // Validate tool arguments before reading facts or asking the gate.
            let mut op = match tool {
                "click" => PageOp::Click {
                    reference: reference(req)?,
                    trusted,
                    expected: None,
                },
                "type" => {
                    let has_text = args.get("text").is_some_and(|v| !v.is_null());
                    let has_secret = args.get("secret_ref").is_some_and(|v| !v.is_null());
                    if has_text == has_secret {
                        return Err(invalid("provide exactly one of text or secret_ref"));
                    }
                    let text = if has_secret {
                        let sref = args
                            .get("secret_ref")
                            .and_then(|v| v.as_str())
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| invalid("secret_ref must be a non-empty string"))?;
                        pending_secret_ref = Some(sref.to_string());
                        String::new()
                    } else {
                        args.get("text")
                            .and_then(|t| t.as_str())
                            .ok_or_else(|| invalid("text must be a string"))?
                            .to_string()
                    };
                    PageOp::Fill {
                        reference: reference(req)?,
                        text,
                        trusted,
                        expected: None,
                    }
                }
                "navigate" => {
                    let url = args
                        .get("url")
                        .and_then(|u| u.as_str())
                        .ok_or_else(|| invalid("url is required"))?;
                    check_url(url)?;
                    let h = card_host(url);
                    audit_meta.host = Some(h.clone());
                    audit_meta.target = h;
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

            // S-05: read-only facts from the page for click/type, then classify
            // on the host. If facts cannot be read, the action is not performed.
            let mut action_class: Option<ActionClass> = None;
            let mut action_target_name = String::new();
            match &mut op {
                PageOp::Click {
                    reference,
                    expected,
                    ..
                } => {
                    let facts_ctx = ctx_for(
                        kind,
                        generation,
                        turn,
                        BridgeAccess::PageOps,
                        info.owner.is_user(),
                        false,
                        pause_epoch,
                    );
                    let facts = windows.action_facts(tab, facts_ctx, reference)?;
                    recheck_owner(windows, kind, tab)?;
                    action_class = classify_click(&facts);
                    action_target_name = clean_title(facts.card_label(), 40);
                    audit_meta.target = clean_title(facts.card_label(), 60);
                    *expected = Some(facts);
                }
                PageOp::Fill {
                    reference,
                    text,
                    trusted,
                    expected,
                } => {
                    let facts_ctx = ctx_for(
                        kind,
                        generation,
                        turn,
                        BridgeAccess::PageOps,
                        info.owner.is_user(),
                        false,
                        pause_epoch,
                    );
                    let facts = windows.action_facts(tab, facts_ctx, reference)?;
                    recheck_owner(windows, kind, tab)?;
                    action_class = classify_fill(&facts, text, *trusted);
                    action_target_name = clean_title(facts.card_label(), 40);
                    audit_meta.target = clean_title(facts.card_label(), 60);
                    *expected = Some(facts);
                }
                _ => {}
            }

            // S-08: external agents have no panel to ask in.
            if kind.is_external() && action_class.is_some() {
                audit_meta.decision = Some(AuditDecision::Refused);
                return Err(BridgeError::approval_unavailable());
            }

            // S-01 / S-02 / S-03 / S-04 gate (host-side before execution).
            let mut gate_epoch = 0u64;
            if changing
                && let Some((conversation, _)) = launched
                && !hub.allows_user_changes(conversation)
            {
                if let Some(class) = action_class {
                    // S-02: consequential actions ask in EVERY tab (agent tabs included).
                    // Read live host at execution time, never from request args.
                    let live_info = resolve_tab(kind, &windows.tabs(), tab, Access::PageOps)?;
                    if info.owner.is_user() && !live_info.owner.is_user() {
                        return Err(BridgeError::gate_invalidated());
                    }
                    let live_host = card_host(&live_info.url);
                    audit_meta.host = Some(live_host.clone());
                    let key = GateKey::Action {
                        class,
                        host: live_host.clone(),
                        tab,
                    };
                    match hub.gate_decision_key(conversation, &key) {
                        GateDecision::Proceed => {
                            audit_meta.decision = Some(AuditDecision::AllowedTask);
                        }
                        GateDecision::Ask => {
                            let (_, dec) = match hub.gate_wait_key(
                                conversation,
                                key,
                                tool,
                                &live_info,
                                action_target_name,
                                true,
                                turn,
                                call_arrived,
                            ) {
                                Ok(v) => v,
                                Err((e, dec)) => {
                                    audit_meta.decision = Some(dec);
                                    return Err(e);
                                }
                            };
                            audit_meta.decision = Some(dec);
                            parked = true;
                            if hub.is_summary_turn(conversation) {
                                audit_meta.decision = Some(AuditDecision::Refused);
                                return Err(BridgeError::summary_read_only());
                            }
                            if hub.is_read_only(conversation) {
                                audit_meta.decision = Some(AuditDecision::Refused);
                                return Err(BridgeError::read_only());
                            }
                            if hub.pause_epoch(conversation) != pause_epoch {
                                audit_meta.decision = Some(AuditDecision::Cancelled);
                                return Err(BridgeError::user_took_over());
                            }
                            let now_info =
                                resolve_tab(kind, &windows.tabs(), tab, Access::PageOps)?;
                            if info.owner.is_user() && !now_info.owner.is_user() {
                                return Err(BridgeError::gate_invalidated());
                            }
                            if info.owner.is_user()
                                && hub.recorded_answer(conversation, tab) == Some(false)
                            {
                                audit_meta.decision = Some(AuditDecision::Refused);
                                return Err(BridgeError::user_did_not_allow());
                            }
                            if !now_info.owner.is_user() && is_file_url(&now_info.url) {
                                return Err(invalid("file url not allowed"));
                            }
                            if card_host(&now_info.url) != live_host {
                                return Err(BridgeError::action_changed());
                            }
                        }
                        decision => {
                            audit_meta.decision = Some(decision.audit_decision());
                            return Err(decision.refusal().expect("refusal"));
                        }
                    }
                    if info.owner.is_user() && hub.recorded_answer(conversation, tab) == Some(true)
                    {
                        gate_epoch = hub.gate_epoch(conversation, tab);
                    }
                } else if info.owner.is_user() {
                    // Non-consequential changing tool on a user tab: classic D-03.
                    match hub.gate_changing_call(conversation, kind, tool, &info) {
                        GateDecision::Proceed => {
                            gate_epoch = hub.gate_epoch(conversation, tab);
                            audit_meta.decision = Some(AuditDecision::AllowedTab);
                        }
                        GateDecision::Ask => {
                            let (ep, dec) = match hub.gate_wait_key(
                                conversation,
                                GateKey::Tab(tab),
                                tool,
                                &info,
                                String::new(),
                                true,
                                turn,
                                call_arrived,
                            ) {
                                Ok(v) => v,
                                Err((e, dec)) => {
                                    audit_meta.decision = Some(dec);
                                    return Err(e);
                                }
                            };
                            gate_epoch = ep;
                            audit_meta.decision = Some(dec);
                            parked = true;
                            if hub.is_summary_turn(conversation) {
                                audit_meta.decision = Some(AuditDecision::Refused);
                                return Err(BridgeError::summary_read_only());
                            }
                            if hub.is_read_only(conversation) {
                                audit_meta.decision = Some(AuditDecision::Refused);
                                return Err(BridgeError::read_only());
                            }
                            if hub.pause_epoch(conversation) != pause_epoch {
                                audit_meta.decision = Some(AuditDecision::Cancelled);
                                return Err(BridgeError::user_took_over());
                            }
                            // Execution-time re-check: tab still exists,
                            // still user-owned, still awake.
                            let now_info =
                                resolve_tab(kind, &windows.tabs(), tab, Access::PageOps)?;
                            if !now_info.owner.is_user() {
                                return Err(BridgeError::gate_invalidated());
                            }
                        }
                        decision => {
                            audit_meta.decision = Some(decision.audit_decision());
                            return Err(decision.refusal().expect("refusal"));
                        }
                    }
                }
            }

            let _gate_admission = if parked {
                // Gate sits before the in-flight increment; the slot
                // is taken only now, with at most GATE_ADMISSION_WAIT.
                take_admission_after_gate(inflight, hub)?
            } else {
                take_admission(inflight)?
            };

            // S-06 / S-09 execution-time re-check right before dispatching to the driver.
            if changing && let Some((conversation, _)) = launched {
                if hub.is_read_only(conversation) {
                    audit_meta.decision = Some(AuditDecision::Refused);
                    return Err(BridgeError::read_only());
                }
                if hub.pause_epoch(conversation) != pause_epoch {
                    audit_meta.decision = Some(AuditDecision::Cancelled);
                    return Err(BridgeError::user_took_over());
                }
            }

            // S-11: resolve secret_ref only after all gates pass; never echo or log it.
            if let Some(sref) = pending_secret_ref {
                let Some(resolved) = resolve_secret(&sref) else {
                    return Err(BridgeError::secret_unavailable());
                };
                if let PageOp::Fill { text, .. } = &mut op {
                    *text = resolved;
                }
            }

            if changing {
                audit_run.write_changing_start(hub, audit_meta)?;
            }
            let mut ctx = ctx_for(
                kind,
                generation,
                turn,
                BridgeAccess::PageOps,
                info.owner.is_user() && !woke_user_tab,
                changing,
                pause_epoch,
            );
            ctx.gate_epoch = gate_epoch;
            let value = windows.page_op(tab, ctx, op);
            recheck_owner(windows, kind, tab)?;
            match value {
                Ok(v) => Ok((v, CurrentUpdate::Keep)),
                Err(e) => {
                    if changing && let Some((conversation, _)) = launched {
                        if hub.is_read_only(conversation) {
                            audit_meta.decision = Some(AuditDecision::Refused);
                        } else if hub.pause_epoch(conversation) != pause_epoch {
                            audit_meta.decision = Some(AuditDecision::Cancelled);
                        }
                    }
                    Err(e)
                }
            }
        }
        "close_tab" => {
            let tab = pick_tab(req, current)?;
            let tabs = windows.tabs();
            resolve_tab(kind, &tabs, tab, Access::Close)?;
            if let Some((conversation, _)) = launched {
                if hub.is_read_only(conversation) {
                    audit_meta.decision = Some(AuditDecision::Refused);
                    return Err(BridgeError::read_only());
                }
                if hub.pause_epoch(conversation) != pause_epoch {
                    audit_meta.decision = Some(AuditDecision::Cancelled);
                    return Err(BridgeError::user_took_over());
                }
            }
            audit_run.write_changing_start(hub, audit_meta)?;
            let ctx = ctx_for(
                kind,
                generation,
                turn,
                BridgeAccess::Close,
                false,
                true,
                pause_epoch,
            );
            if let Err(e) = windows.close_tab(tab, ctx) {
                if let Some((conversation, _)) = launched {
                    if hub.is_read_only(conversation) {
                        audit_meta.decision = Some(AuditDecision::Refused);
                    } else if hub.pause_epoch(conversation) != pause_epoch {
                        audit_meta.decision = Some(AuditDecision::Cancelled);
                    }
                }
                return Err(e);
            }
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
        read_only_mirror: Mutex<HashMap<u64, bool>>,
        /// Per-(tab, ref_id) ActionFacts returned by `action_facts` and
        /// re-checked on `Click`/`Fill`. Defaults to a neutral button.
        facts: Mutex<HashMap<(TabId, String), ActionFacts>>,
        /// Optional one-shot mutation applied right after `action_facts`
        /// returns (models an element mutating between classify and click).
        mutate_after_facts: Mutex<HashMap<(TabId, String), ActionFacts>>,
        /// If true, `action_facts` returns an error (S-05 unreadable facts).
        fail_facts: AtomicBool,
    }

    struct FakeWindows {
        state: Arc<FakeState>,
    }

    impl FakeWindows {
        fn current_facts(&self, tab: TabId, reference: &RefId) -> Result<ActionFacts, BridgeError> {
            if reference.0 == "stale" {
                return Err(BridgeError::new("stale_ref", "stale ref"));
            }
            if self.state.fail_facts.load(Ordering::Relaxed) {
                return Err(BridgeError::new("csp_blocked", "facts unreadable"));
            }
            let key = (tab, reference.0.clone());
            Ok(self
                .state
                .facts
                .lock()
                .unwrap()
                .get(&key)
                .cloned()
                .unwrap_or_else(|| ActionFacts {
                    tag: "button".into(),
                    role: "button".into(),
                    name: "Next".into(),
                    ..Default::default()
                }))
        }

        fn mark_awake_if_allowed(&self, tab: TabId, ctx: BridgeCtx) -> Result<(), BridgeError> {
            let mut tabs = self.state.tabs.lock().unwrap();
            let Some(t) = tabs.iter_mut().find(|t| t.id == tab) else {
                return Err(BridgeError::not_found());
            };
            if t.sleeping {
                if ctx.no_wake && t.owner.is_user() {
                    return Err(BridgeError::tab_asleep());
                }
                t.sleeping = false;
            }
            Ok(())
        }
    }

    impl BridgeWindows for FakeWindows {
        fn tabs(&self) -> Vec<BridgeTabInfo> {
            self.state.tabs.lock().unwrap().clone()
        }
        fn snapshot(&self, tab: TabId, ctx: BridgeCtx) -> Result<Snapshot, BridgeError> {
            if self.state.slow_ms.load(Ordering::Relaxed) > 0 && tab.0 == 42 {
                std::thread::sleep(Duration::from_millis(
                    self.state.slow_ms.load(Ordering::Relaxed),
                ));
            }
            self.mark_awake_if_allowed(tab, ctx)?;
            Ok(Snapshot {
                nodes: vec![],
                truncated: None,
                unseen: vec![],
            })
        }
        fn action_facts(
            &self,
            tab: TabId,
            _ctx: BridgeCtx,
            reference: &RefId,
        ) -> Result<ActionFacts, BridgeError> {
            if !self.tabs().iter().any(|t| t.id == tab) {
                return Err(BridgeError::not_found());
            }
            let facts = self.current_facts(tab, reference)?;
            let key = (tab, reference.0.clone());
            if let Some(next) = self.state.mutate_after_facts.lock().unwrap().remove(&key) {
                self.state.facts.lock().unwrap().insert(key, next);
            }
            Ok(facts)
        }
        fn wake_tab(&self, tab: TabId, ctx: BridgeCtx) -> Result<(), BridgeError> {
            self.mark_awake_if_allowed(tab, ctx)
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
        fn set_bridge_read_only(&self, session: u64, on: bool) {
            self.state
                .read_only_mirror
                .lock()
                .unwrap()
                .insert(session, on);
        }
        fn clear_bridge_read_only(&self, session: u64) {
            self.state.read_only_mirror.lock().unwrap().remove(&session);
        }
        fn page_op(&self, tab: TabId, ctx: BridgeCtx, op: PageOp) -> Result<Value, BridgeError> {
            if !self.tabs().iter().any(|t| t.id == tab) {
                return Err(BridgeError::not_found());
            }
            // Slow ops model time queued before the drain evaluates:
            // revocation / turn end / read-only landing meanwhile refuse before any eval.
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
            {
                if let Some(e) = hub.turn_refusal(ctx.session, ctx.turn) {
                    return Err(e);
                }
                if ctx.mutating
                    && let Some(e) = hub.read_only_refusal(ctx.session)
                {
                    return Err(e);
                }
                if ctx.mutating
                    && let Some(e) = hub.pause_epoch_refusal(ctx.session, ctx.pause_epoch)
                {
                    return Err(e);
                }
            }
            self.mark_awake_if_allowed(tab, ctx)?;
            match &op {
                PageOp::Click {
                    reference,
                    expected,
                    ..
                }
                | PageOp::Fill {
                    reference,
                    expected,
                    ..
                } => {
                    if let Some(exp) = expected {
                        let cur = self.current_facts(tab, reference)?;
                        if cur != *exp {
                            return Err(BridgeError::action_changed());
                        }
                    }
                }
                _ => {}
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
            ctx: BridgeCtx,
        ) -> Result<TabId, BridgeError> {
            if self.state.fail_create.load(Ordering::Relaxed) {
                return Err(BridgeError::new("timeout", "timed out"));
            }
            if self.state.slow_create.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(150));
            }
            if !ctx.external
                && ctx.mutating
                && let Some(hub) = self.state.hub.lock().unwrap().clone()
            {
                if let Some(e) = hub.read_only_refusal(ctx.session) {
                    return Err(e);
                }
                if let Some(e) = hub.pause_epoch_refusal(ctx.session, ctx.pause_epoch) {
                    return Err(e);
                }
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
        fn close_tab(&self, tab: TabId, ctx: BridgeCtx) -> Result<(), BridgeError> {
            if !ctx.external
                && ctx.mutating
                && let Some(hub) = self.state.hub.lock().unwrap().clone()
            {
                if let Some(e) = hub.read_only_refusal(ctx.session) {
                    return Err(e);
                }
                if let Some(e) = hub.pause_epoch_refusal(ctx.session, ctx.pause_epoch) {
                    return Err(e);
                }
            }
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
        // Short path: Unix socket paths cap at ~104-108 bytes.
        let short = uuid::Uuid::new_v4().simple().to_string();
        let dir = test_temp_base().join(format!("lbt{}", &short[..8]));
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
                &Arc::new(AtomicUsize::new(0)),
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
        let audit_path =
            std::env::temp_dir().join(format!("lume-test-audit-{}.jsonl", Uuid::new_v4().simple()));
        hub.set_audit_log(AuditLog::open(&audit_path).ok().map(Arc::new));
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
        dispatch(
            windows,
            limiter,
            live,
            hub,
            kind,
            &req,
            current,
            generation,
            &Arc::new(AtomicUsize::new(0)),
        )
        .0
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
        state.slow_ms.store(1500, Ordering::Relaxed);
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
        std::thread::sleep(Duration::from_millis(500));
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
        // S-07: a sleeping user tab now asks with kind="wake" for Launched
        // sessions; denying leaves it sleeping and refuses user_did_not_allow.
        let (server, state, sock) = fake_server(0);
        state
            .tabs
            .lock()
            .unwrap()
            .push(bt(88, TabOwner::User, true));
        let (conversation, token) = server.mint_launched_conversation();
        let hub = server.conversation_hub();
        let now = gate_clock(&hub);
        server.begin_turn(conversation, TurnKind::Message).unwrap();
        let (mut s, mut r) = connect(&sock, &token);
        let handle = std::thread::spawn(move || {
            let v = call(
                &mut s,
                &mut r,
                json!({"id":1,"tool":"snapshot","args":{"tab":88}}),
            );
            (s, r, v)
        });
        let vis = wait_visible_full(&hub, conversation);
        assert_eq!(vis.kind, "wake");
        assert!(!vis.can_remember);
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conversation, vis.pending_id, false, false));
        let (mut s, mut r, v) = handle.join().unwrap();
        assert_eq!(v["error"]["code"], "user_did_not_allow", "{v}");
        // Still listed (sleeping flag), never hidden or woken.
        let v = call(&mut s, &mut r, json!({"id":2,"tool":"list_tabs","args":{}}));
        let tabs = v["result"]["value"]["tabs"].as_array().unwrap();
        assert!(tabs.iter().any(|t| t["id"] == 88 && t["sleeping"] == true));
        server.end_turn(conversation, 1);
    }

    #[test]
    fn tool_phrase_table() {
        let cases = [
            ("snapshot", false, "Looking at T"),
            ("extract", true, "Looked at T"),
            ("click", false, "Clicking in T"),
            ("type", true, "Typed in T"),
            ("navigate", false, "Opening h.example in T"),
            ("navigate", true, "Opened h.example in T"),
            ("back", false, "Going back in T"),
            ("forward", true, "Went forward in T"),
            ("scroll", false, "Scrolling in T"),
            ("wait", true, "Waited in T"),
            ("list_tabs", false, "Listing tabs"),
            ("list_tabs", true, "Listed tabs"),
            ("create_tab", false, "Opening a new tab"),
            ("select_tab", true, "Selected a tab"),
            ("close_tab", false, "Closing a tab"),
        ];
        for (tool, done, want) in cases {
            assert_eq!(
                tool_phrase(tool, done, "T", "h.example").as_deref(),
                Some(want),
                "{tool} done={done}"
            );
        }
        assert_eq!(tool_phrase("bogus", false, "T", "h"), None);
    }

    #[test]
    fn tool_lines_running_done_failed_gate_refused_and_no_typed_text() {
        let mut agent_tab = bt(3, TabOwner::Agent(1), false);
        agent_tab.title = "Agent Page".into();
        agent_tab.url = "https://agent.example/".into();
        let mut user_tab = bt(1, TabOwner::User, false);
        user_tab.title = "Example Page With A Very Long Title Indeed".into();
        user_tab.url = "https://example.com/x".into();
        let (fake, _state, hub, conv) = direct_fake(vec![user_tab, agent_tab]);
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let limiter = Arc::new(CreateLimiter::default());
        let live: LiveSessions = Arc::new(Mutex::new([1u64].into_iter().collect()));
        let kind = SessionKind::Launched { session: 1 };
        let now = gate_clock(&hub);
        let call = |req: Value| dispatch_req(&windows, &limiter, &live, &hub, kind, req, None, 1);
        // Snapshot on the agent tab: running then done, same call id.
        let v = call(json!({"id":1,"tool":"snapshot","args":{"tab":3}}));
        assert!(v.get("result").is_some(), "{v}");
        // Type on the agent tab: the typed secret must appear nowhere.
        let v = call(
            json!({"id":2,"tool":"type","args":{"tab":3,"ref":"e1","text":"SECRET-TYPED-TEXT"}}),
        );
        assert!(v.get("result").is_some(), "{v}");
        // Missing tab: running then failed.
        let v = call(json!({"id":3,"tool":"click","args":{"tab":999,"ref":"e1"}}));
        assert!(v.get("error").is_some(), "{v}");
        // Gate-refused click on the user tab: failed line, no ACP needed.
        let handle = spawn_click(&fake, &hub, 1, 1);
        let (pending_id, ..) = wait_visible(&hub, conv);
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, pending_id, false, false));
        let v = handle.join().unwrap();
        assert!(v.get("error").is_some(), "{v}");
        // List tabs: no tab suffix.
        let v = call(json!({"id":5,"tool":"list_tabs","args":{}}));
        assert!(v.get("result").is_some(), "{v}");

        let lines = hub.drain_tool_lines(conv);
        let wire = lines
            .iter()
            .map(|l| format!("{}:{:?}", l.phrase, l.state))
            .collect::<Vec<_>>()
            .join("|");
        assert!(
            !wire.contains("SECRET-TYPED-TEXT"),
            "typed text leaked: {wire}"
        );
        let phrases: Vec<(&str, ToolLineState)> =
            lines.iter().map(|l| (l.phrase.as_str(), l.state)).collect();
        assert!(
            phrases.contains(&("Looking at Agent tab · Agent Page", ToolLineState::Running)),
            "{phrases:?}"
        );
        assert!(
            phrases.contains(&("Looked at Agent tab · Agent Page", ToolLineState::Done)),
            "{phrases:?}"
        );
        assert!(
            phrases.contains(&("Typing in Agent tab · Agent Page", ToolLineState::Running)),
            "{phrases:?}"
        );
        assert!(
            phrases.contains(&("Typed in Agent tab · Agent Page", ToolLineState::Done)),
            "{phrases:?}"
        );
        assert!(
            phrases.contains(&("Clicked in this tab", ToolLineState::Failed)),
            "{phrases:?}"
        );
        // User tab label is the title cut at 24 chars + ellipsis.
        assert!(
            phrases.contains(&(
                "Clicking in Example Page With A Very…",
                ToolLineState::Running
            )),
            "{phrases:?}"
        );
        assert!(
            phrases.contains(&(
                "Clicked in Example Page With A Very…",
                ToolLineState::Failed
            )),
            "{phrases:?}"
        );
        assert!(
            phrases.contains(&("Listing tabs", ToolLineState::Running)),
            "{phrases:?}"
        );
        assert!(
            phrases.contains(&("Listed tabs", ToolLineState::Done)),
            "{phrases:?}"
        );
        // Running/done share a call id; sequences strictly increase.
        assert_eq!(lines[0].call_id, lines[1].call_id);
        assert_ne!(lines[0].call_id, lines[2].call_id);
        assert!(
            lines.windows(2).all(|w| w[0].seq < w[1].seq),
            "seq order: {:?}",
            lines.iter().map(|l| l.seq).collect::<Vec<_>>()
        );
    }

    #[test]
    fn restart_revoke_clears_gate_answers_and_next_call_asks_again() {
        let (fake, _state, hub, conv) = direct_fake(vec![bt(1, TabOwner::User, false)]);
        let now = gate_clock(&hub);
        // Allow the user tab in this conversation.
        let handle = spawn_click(&fake, &hub, 1, 1);
        let (pending_id, ..) = wait_visible(&hub, conv);
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, pending_id, true, false));
        let v = handle.join().unwrap();
        assert!(v.get("result").is_some(), "{v}");
        assert_eq!(hub.recorded_answer(conv, TabId(1)), Some(true));
        // Restart path (client drop / crash): revoke_full clears answers.
        hub.revoke_full(conv);
        assert_eq!(
            hub.recorded_answer(conv, TabId(1)),
            None,
            "gate answers empty after restart hook"
        );
        // A changing call in the next conversation parks and asks again.
        let (conv2, _) = hub.mint_launched();
        assert!(hub.attach_session(42, conv2));
        hub.begin_turn(conv2, TurnKind::Message).unwrap();
        let handle = spawn_click(&fake, &hub, 42, 1);
        let (pending_id, ..) = wait_visible(&hub, conv2);
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv2, pending_id, false, false));
        let v = handle.join().unwrap();
        assert!(v.get("error").is_some(), "{v}");
        assert_eq!(hub.recorded_answer(conv2, TabId(1)), Some(false));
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

    fn test_temp_base() -> PathBuf {
        #[cfg(unix)]
        {
            PathBuf::from("/tmp")
        }
        #[cfg(not(unix))]
        {
            std::env::temp_dir()
        }
    }

    fn lume_mcp_test_exe() -> PathBuf {
        let exe = std::env::current_exe().unwrap();
        let lume_mcp = exe
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join(format!("lume-mcp{}", std::env::consts::EXE_SUFFIX));
        assert!(lume_mcp.is_file(), "run cargo build --bins first");
        lume_mcp
    }

    #[test]
    fn shared_runtime_dir_and_windows_socket_path_limit() {
        let dir = bridge_runtime_dir();
        #[cfg(unix)]
        {
            let uid = unsafe { libc::getuid() };
            assert!(
                dir.ends_with(format!("lume-bridge-{uid}")),
                "unexpected unix runtime dir: {}",
                dir.display()
            );
        }
        #[cfg(windows)]
        {
            assert!(
                dir.ends_with("lume"),
                "unexpected windows runtime dir: {}",
                dir.display()
            );
        }
        assert_eq!(bridge_socket_path(), dir.join("bridge.sock"));
        assert_eq!(external_json_path(), dir.join("external.json"));

        // Windows AF_UNIX sun_path is 108 bytes (107 bytes + NUL terminator).
        let exact_max = PathBuf::from("a".repeat(WINDOWS_MAX_SOCKET_PATH_BYTES));
        assert!(validate_windows_socket_path(&exact_max).is_ok());
        let too_long = PathBuf::from("a".repeat(WINDOWS_MAX_SOCKET_PATH_BYTES + 1));
        assert_eq!(
            validate_windows_socket_path(&too_long).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
    }

    #[test]
    fn external_toggle_file_token_and_connection_lifecycle() {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;
        let (server, state, sock) = fake_server(0);
        let path = server.external_path().to_path_buf();
        assert!(!path.exists(), "off by default: no discovery file");
        assert!(!server.external_access_on());

        assert!(server.set_external_access(true));
        assert!(server.external_access_on());
        assert!(path.exists(), "on: discovery file written");
        #[cfg(unix)]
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

    // ---- D-03 gate helpers (fake clock, direct dispatch) ----

    fn gate_clock(hub: &ConversationHub) -> Arc<Mutex<Instant>> {
        let now = Arc::new(Mutex::new(Instant::now()));
        let c = now.clone();
        hub.set_gate_clock(Arc::new(move || *c.lock().unwrap()));
        now
    }

    fn advance(now: &Arc<Mutex<Instant>>, d: Duration) {
        *now.lock().unwrap() += d;
    }

    fn spawn_click(
        fake: &Arc<FakeWindows>,
        hub: &ConversationHub,
        session: u64,
        tab: u64,
    ) -> std::thread::JoinHandle<Value> {
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let limiter = Arc::new(CreateLimiter::default());
        let live = LiveSessions::default();
        let hub = hub.clone();
        std::thread::spawn(move || {
            dispatch_req(
                &windows,
                &limiter,
                &live,
                &hub,
                SessionKind::Launched { session },
                click_req(tab),
                None,
                1,
            )
        })
    }

    fn wait_parked(hub: &ConversationHub, conv: ConversationId, n: usize) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while hub.gate_parked_count(conv) < n {
            assert!(Instant::now() < deadline, "parked count never reached {n}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn wait_visible_full(hub: &ConversationHub, conv: ConversationId) -> VisibleGateQuestion {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(v) = hub.gate_visible(conv) {
                return v;
            }
            assert!(Instant::now() < deadline, "no visible gate question");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn wait_visible(
        hub: &ConversationHub,
        conv: ConversationId,
    ) -> (u64, TabId, String, String, String) {
        let v = wait_visible_full(hub, conv);
        (v.pending_id, v.tab, v.tool, v.title, v.host)
    }

    fn answer_visible(
        hub: &ConversationHub,
        conv: ConversationId,
        now: &Arc<Mutex<Instant>>,
        allow: bool,
    ) -> u64 {
        let (pending_id, ..) = wait_visible(hub, conv);
        advance(now, GATE_GUARD);
        assert!(
            hub.answer_permission(conv, pending_id, allow, false),
            "answer past the guard must land"
        );
        pending_id
    }

    #[test]
    fn gate_budget_constants_pin() {
        assert_eq!(GATE_QUEUE_MAX_WAIT, Duration::from_secs(20));
        assert_eq!(GATE_VISIBLE, Duration::from_secs(60));
        assert_eq!(GATE_ADMISSION_WAIT, Duration::from_secs(5));
        assert_eq!(
            crate::browser::driver::js::DRIVER_TIMEOUT,
            Duration::from_secs(10)
        );
        let total = GATE_QUEUE_MAX_WAIT
            + GATE_VISIBLE
            + GATE_ADMISSION_WAIT
            + crate::browser::driver::js::DRIVER_TIMEOUT;
        assert_eq!(total, GATE_HARD_DEADLINE);
        assert_eq!(total, Duration::from_secs(95));
        assert!(total < CALL_TIMEOUT);
        assert_eq!(CALL_TIMEOUT, Duration::from_secs(100));
        assert_eq!(GATE_TOTAL_CAP, GATE_QUEUE_MAX_WAIT + GATE_VISIBLE);
    }

    #[test]
    fn gate_classification_all_13_tools() {
        for tool in ["click", "type", "navigate", "back", "forward"] {
            assert!(is_changing_tool(tool), "{tool} must gate");
        }
        for tool in [
            "list_tabs",
            "create_tab",
            "select_tab",
            "snapshot",
            "extract",
            "scroll",
            "wait",
            "close_tab",
        ] {
            assert!(!is_changing_tool(tool), "{tool} must not gate");
        }
        // close_tab on a user tab: not_owner before any gate, no card.
        let (fake, state, hub, conv) = direct_fake(vec![bt(77, TabOwner::User, false)]);
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let v = dispatch_req(
            &windows,
            &Arc::new(CreateLimiter::default()),
            &LiveSessions::default(),
            &hub,
            SessionKind::Launched { session: 1 },
            json!({"id": 1, "tool": "close_tab", "args": {"tab": 77}}),
            None,
            1,
        );
        assert_eq!(v["error"]["code"], "not_owner", "{v}");
        assert!(hub.gate_visible(conv).is_none());
        assert!(state.evals.lock().unwrap().is_empty());
        // select_tab on a user tab proceeds, never gates.
        let v = dispatch_req(
            &windows,
            &Arc::new(CreateLimiter::default()),
            &LiveSessions::default(),
            &hub,
            SessionKind::Launched { session: 1 },
            json!({"id": 1, "tool": "select_tab", "args": {"tab": 77}}),
            None,
            1,
        );
        assert!(v.get("result").is_some(), "{v}");
        assert!(hub.gate_visible(conv).is_none());
    }

    #[test]
    fn queued_call_before_stop_refused_at_drain_zero_evals() {
        let (fake, state, hub, conv) = direct_fake(vec![bt(77, TabOwner::Agent(1), false)]);
        state.slow_ms.store(1500, Ordering::Relaxed);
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
        std::thread::sleep(Duration::from_millis(500));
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
    fn gate_allow_deny_guard_and_second_session_shares() {
        let mut user77 = bt(77, TabOwner::User, false);
        user77.title =
            "Evil\u{202e} t\u{200b}itle\nwith  spaces and a very long tail that goes on and on"
                .into();
        user77.url = "https://user:pass@sub.Example.COM:8443/path?q=1".into();
        let (fake, state, hub, conv) = direct_fake(vec![
            user77,
            bt(78, TabOwner::Agent(1), false),
            bt(79, TabOwner::User, false),
        ]);
        let now = gate_clock(&hub);
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let limiter = Arc::new(CreateLimiter::default());
        let live = LiveSessions::default();
        let launched = SessionKind::Launched { session: 1 };
        // First click on the user tab parks behind the card (no eval).
        let handle = spawn_click(&fake, &hub, 1, 77);
        let (pending_id, tab, _, title, host) = wait_visible(&hub, conv);
        assert_eq!(tab, TabId(77));
        // Hostile title snapshotted inert: no bidi/zero-width/control,
        // whitespace collapsed, truncated to 40 chars + ellipsis.
        assert!(!title.contains('\u{202e}') && !title.contains('\u{200b}'));
        assert!(!title.contains('\n'));
        assert!(title.chars().count() <= 41, "{title:?}");
        assert_eq!(
            host, "sub.example.com",
            "bare punycode host, no userinfo/port"
        );
        assert!(
            state.evals.lock().unwrap().is_empty(),
            "nothing evaluates pre-Allow"
        );
        // Wrong pending id and an answer inside the 500 ms guard are ignored.
        assert!(!hub.answer_permission(conv, pending_id + 999, true, false));
        assert!(!hub.answer_permission(conv, pending_id, true, false));
        assert!(hub.gate_visible(conv).is_some(), "still waiting");
        // Reads proceed while parked.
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
        assert!(v.get("result").is_some(), "read during park: {v}");
        // Changing an agent-owned tab proceeds unasked.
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
        // Allow past the guard: the parked call evaluates exactly once.
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, pending_id, true, false));
        let v = handle.join().unwrap();
        assert!(v.get("result").is_some(), "{v}");
        assert_eq!(state.evals.lock().unwrap().len(), 2);
        assert_eq!(hub.recorded_answer(conv, TabId(77)), Some(true));
        // Second click on the same tab: unasked, also from session 2
        // of the same conversation.
        let v = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            SessionKind::Launched { session: 2 },
            click_req(77),
            None,
            1,
        );
        assert!(v.get("result").is_some(), "second session unasked: {v}");
        assert!(hub.gate_visible(conv).is_none());
        // On tab 79: Don't allow records no; later clicks refuse cardless.
        let handle = spawn_click(&fake, &hub, 1, 79);
        let (pid79, ..) = wait_visible(&hub, conv);
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, pid79, false, false));
        let v = handle.join().unwrap();
        assert_eq!(v["error"]["code"], "user_did_not_allow", "{v}");
        let evals_before = state.evals.lock().unwrap().len();
        let v = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            click_req(79),
            None,
            1,
        );
        assert_eq!(v["error"]["code"], "user_did_not_allow", "{v}");
        assert!(
            hub.gate_visible(conv).is_none(),
            "recorded no never re-asks"
        );
        assert_eq!(state.evals.lock().unwrap().len(), evals_before);
        #[cfg(debug_assertions)]
        {
            // Harness allow-all still bypasses the gate entirely.
            let (fake2, state2, hub2, conv2) = direct_fake(vec![bt(77, TabOwner::User, false)]);
            hub2.set_allow_all(conv2);
            let windows2: Arc<dyn BridgeWindows> = fake2.clone();
            let v = dispatch_req(
                &windows2,
                &Arc::new(CreateLimiter::default()),
                &LiveSessions::default(),
                &hub2,
                SessionKind::Launched { session: 1 },
                click_req(77),
                None,
                1,
            );
            assert!(v.get("result").is_some(), "harness allow-all: {v}");
            assert_eq!(state2.evals.lock().unwrap().len(), 1);
        }
        hub.end_turn(conv, 1);
    }

    #[test]
    fn gate_expiry_records_no_line_allow_tab_by_line() {
        let (fake, state, hub, conv) = direct_fake(vec![bt(77, TabOwner::User, false)]);
        let now = gate_clock(&hub);
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let limiter = Arc::new(CreateLimiter::default());
        let live = LiveSessions::default();
        let launched = SessionKind::Launched { session: 1 };
        let handle = spawn_click(&fake, &hub, 1, 77);
        let _ = wait_visible(&hub, conv);
        advance(&now, GATE_VISIBLE);
        hub.gate_tick(conv);
        let v = handle.join().unwrap();
        assert_eq!(v["error"]["code"], "user_did_not_allow", "{v}");
        assert!(state.evals.lock().unwrap().is_empty());
        assert_eq!(hub.recorded_answer(conv, TabId(77)), Some(false));
        let notifications = hub.drain_gate_notifications(conv);
        let line_id = notifications
            .iter()
            .find_map(|n| match n {
                GateNotification::NoAnswerLine {
                    line_id, expired, ..
                } if *expired => Some(*line_id),
                _ => None,
            })
            .expect("expiry issues an Allow-this-tab line");
        // A tab id (or unknown id) is not a line id: ignored.
        assert!(hub.allow_tab_by_line(conv, 77).is_none());
        assert!(hub.allow_tab_by_line(conv, 999_999).is_none());
        assert_eq!(hub.recorded_answer(conv, TabId(77)), Some(false));
        // Inside the line's 500 ms guard: ignored. Past it: records allow.
        assert!(hub.allow_tab_by_line(conv, line_id).is_none());
        advance(&now, GATE_GUARD);
        assert!(hub.allow_tab_by_line(conv, line_id).is_some());
        assert_eq!(hub.recorded_answer(conv, TabId(77)), Some(true));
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
        assert!(v.get("result").is_some(), "allowed by line: {v}");
        assert_eq!(state.evals.lock().unwrap().len(), 1);
        hub.end_turn(conv, 1);
    }

    #[test]
    fn gate_guard_restarts_on_reshow_for_card_and_line() {
        let (fake, state, hub, conv) = direct_fake(vec![bt(77, TabOwner::User, false)]);
        let now = gate_clock(&hub);
        let handle = spawn_click(&fake, &hub, 1, 77);
        let (pending_id, ..) = wait_visible(&hub, conv);
        // 499 ms after first show: ignored; at 500 ms: accepted.
        advance(&now, Duration::from_millis(499));
        assert!(!hub.answer_permission(conv, pending_id, true, false));
        advance(&now, Duration::from_millis(1));
        assert!(hub.answer_permission(conv, pending_id, false, false));
        let v = handle.join().unwrap();
        assert_eq!(v["error"]["code"], "user_did_not_allow", "{v}");
        assert!(state.evals.lock().unwrap().is_empty());
        // The refusal line's guard restarts on re-show just like the
        // card's: past the original guard, restart, then 499 ms is
        // still ignored and 500 ms records the allow.
        let notifications = hub.drain_gate_notifications(conv);
        let line_id = notifications
            .iter()
            .find_map(|n| match n {
                GateNotification::NoAnswerLine { line_id, .. } => Some(*line_id),
                _ => None,
            })
            .expect("refusal line issued");
        advance(&now, GATE_GUARD);
        hub.restart_gate_guards(conv);
        advance(&now, Duration::from_millis(499));
        assert!(hub.allow_tab_by_line(conv, line_id).is_none());
        assert_eq!(hub.recorded_answer(conv, TabId(77)), Some(false));
        advance(&now, Duration::from_millis(1));
        assert!(hub.allow_tab_by_line(conv, line_id).is_some());
        assert_eq!(hub.recorded_answer(conv, TabId(77)), Some(true));
        hub.end_turn(conv, 1);
    }

    #[test]
    fn gate_guard_card_restart_499_500() {
        let (fake, _state, hub, conv) = direct_fake(vec![bt(77, TabOwner::User, false)]);
        let now = gate_clock(&hub);
        let handle = spawn_click(&fake, &hub, 1, 77);
        let (pending_id, ..) = wait_visible(&hub, conv);
        // Expire the first guard, restart it (re-show), boundary again.
        advance(&now, GATE_GUARD);
        hub.restart_gate_guards(conv);
        advance(&now, Duration::from_millis(499));
        assert!(!hub.answer_permission(conv, pending_id, true, false));
        assert!(hub.gate_visible(conv).is_some());
        advance(&now, Duration::from_millis(1));
        assert!(hub.answer_permission(conv, pending_id, true, false));
        let v = handle.join().unwrap();
        assert!(v.get("result").is_some(), "{v}");
        hub.end_turn(conv, 1);
    }

    #[test]
    fn gate_promotion_too_late_user_busy_records_nothing() {
        let (fake, state, hub, conv) = direct_fake(vec![
            bt(77, TabOwner::User, false),
            bt(78, TabOwner::User, false),
        ]);
        let now = gate_clock(&hub);
        let a = spawn_click(&fake, &hub, 1, 77);
        let _ = wait_visible(&hub, conv);
        let b = spawn_click(&fake, &hub, 1, 78);
        wait_parked(&hub, conv, 2);
        // A expires at 60 s; B (arrived t0, cap t0+80) has 20 s left:
        // promoted too late -> user_busy, nothing recorded for tab 78.
        advance(&now, GATE_VISIBLE);
        hub.gate_tick(conv);
        let va = a.join().unwrap();
        assert_eq!(va["error"]["code"], "user_did_not_allow", "{va}");
        let vb = b.join().unwrap();
        assert_eq!(vb["error"]["code"], "user_busy", "{vb}");
        assert!(state.evals.lock().unwrap().is_empty());
        assert_eq!(hub.recorded_answer(conv, TabId(78)), None);
        // A later call on tab 78 asks again (nothing was recorded).
        let handle = spawn_click(&fake, &hub, 1, 78);
        answer_visible(&hub, conv, &now, true);
        let v = handle.join().unwrap();
        assert!(v.get("result").is_some(), "{v}");
        assert_eq!(state.evals.lock().unwrap().len(), 1);
        hub.end_turn(conv, 1);
    }

    #[test]
    fn gate_one_answer_releases_all_parked_same_tab() {
        let (fake, state, hub, conv) = direct_fake(vec![
            bt(77, TabOwner::User, false),
            bt(78, TabOwner::User, false),
        ]);
        let now = gate_clock(&hub);
        let a = spawn_click(&fake, &hub, 1, 77);
        let _ = wait_visible(&hub, conv);
        let c = spawn_click(&fake, &hub, 1, 77); // same tab, queued
        let b = spawn_click(&fake, &hub, 1, 78); // other tab, queued
        wait_parked(&hub, conv, 3);
        answer_visible(&hub, conv, &now, true);
        assert!(a.join().unwrap().get("result").is_some());
        assert!(
            c.join().unwrap().get("result").is_some(),
            "same-tab released under the answer"
        );
        // B promoted with >=60 - epsilon left of its cap: still queued->visible.
        let (pid_b, tab_b, ..) = wait_visible(&hub, conv);
        assert_eq!(tab_b, TabId(78));
        assert_eq!(state.evals.lock().unwrap().len(), 2);
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, pid_b, false, false));
        let vb = b.join().unwrap();
        assert_eq!(vb["error"]["code"], "user_did_not_allow", "{vb}");
        assert_eq!(state.evals.lock().unwrap().len(), 2);
        hub.end_turn(conv, 1);
    }

    #[test]
    fn gate_queue_full_ninth_and_stop_cancels_all() {
        let tabs: Vec<BridgeTabInfo> = (77..85).map(|id| bt(id, TabOwner::User, false)).collect();
        let (fake, state, hub, conv) = direct_fake(tabs);
        let _now = gate_clock(&hub);
        let mut handles = vec![spawn_click(&fake, &hub, 1, 77)];
        let _ = wait_visible(&hub, conv);
        for id in 78..85 {
            handles.push(spawn_click(&fake, &hub, 1, id));
        }
        wait_parked(&hub, conv, 8);
        // The 9th arrival is refused at once, records nothing.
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
        assert_eq!(v["error"]["code"], "gate_queue_full", "{v}");
        assert!(state.evals.lock().unwrap().is_empty());
        // Stop cancels visible + queued; nothing recorded anywhere.
        hub.clear_turn_on_stop(conv);
        for h in handles {
            let v = h.join().unwrap();
            assert_eq!(v["error"]["code"], "user_cancelled", "{v}");
        }
        assert!(state.evals.lock().unwrap().is_empty());
        for id in 77..85 {
            assert_eq!(hub.recorded_answer(conv, TabId(id)), None, "tab {id}");
        }
        // Session usable afterwards: a new turn asks again.
        hub.begin_turn(conv, TurnKind::Message).unwrap();
        let now = _now;
        let handle = spawn_click(&fake, &hub, 1, 77);
        answer_visible(&hub, conv, &now, true);
        assert!(handle.join().unwrap().get("result").is_some());
        assert_eq!(state.evals.lock().unwrap().len(), 1);
    }

    #[test]
    fn gate_answer_survives_the_window_draining_first() {
        let (fake, _state, hub, conv) = direct_fake(vec![bt(77, TabOwner::User, false)]);
        let now = gate_clock(&hub);
        let handle = spawn_click(&fake, &hub, 1, 77);
        let (pending_id, ..) = wait_visible(&hub, conv);
        advance(&now, GATE_GUARD);
        // The window empties the queue as fast as it can, so the waiter
        // always finds the conversation otherwise idle.
        let done = Arc::new(AtomicBool::new(false));
        let drain = {
            let (hub, done) = (hub.clone(), done.clone());
            std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    hub.drain_gate_notifications(conv);
                }
            })
        };
        assert!(hub.answer_permission(conv, pending_id, true, false));
        assert!(handle.join().unwrap().get("result").is_some());
        done.store(true, Ordering::Relaxed);
        drain.join().unwrap();
        assert_eq!(hub.recorded_answer(conv, TabId(77)), Some(true));
    }

    #[test]
    fn gate_question_ends_with_the_turn() {
        let (fake, _state, hub, conv) = direct_fake(vec![bt(77, TabOwner::User, false)]);
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let hub_c = hub.clone();
        let call = std::thread::spawn(move || {
            dispatch_req(
                &windows,
                &Arc::new(CreateLimiter::default()),
                &LiveSessions::default(),
                &hub_c,
                SessionKind::Launched { session: 1 },
                click_req(77),
                None,
                1,
            )
        });
        let _ = wait_visible(&hub, conv);
        // The agent answers without waiting for its call.
        hub.end_turn(conv, 1);
        assert!(call.join().unwrap()["error"].is_object());
        assert!(!hub.gate_waiting(conv));
        assert_eq!(hub.recorded_answer(conv, TabId(77)), None);
    }

    #[test]
    fn gate_call_slipping_in_after_stop_never_asks() {
        let (_fake, _state, hub, conv) = direct_fake(vec![bt(77, TabOwner::User, false)]);
        // The call passed the turn check, then Stop ran, then it parks.
        hub.clear_turn_on_stop(conv);
        let err = hub
            .gate_wait(conv, "click", &bt(77, TabOwner::User, false), 1)
            .unwrap_err();
        assert_eq!(err.code, "no_active_turn");
        assert!(!hub.gate_waiting(conv));
        // Same when the next turn already runs.
        hub.begin_turn(conv, TurnKind::Message).unwrap();
        assert!(
            hub.gate_wait(conv, "click", &bt(77, TabOwner::User, false), 1)
                .is_err()
        );
        assert!(!hub.gate_waiting(conv));
    }

    #[test]
    fn gate_old_allow_button_never_matches_a_later_conversation() {
        let (fake, _state, hub, conv) = direct_fake(vec![
            bt(77, TabOwner::User, false),
            bt(78, TabOwner::User, false),
        ]);
        let now = gate_clock(&hub);
        let line_of = |conv| {
            hub.drain_gate_notifications(conv)
                .into_iter()
                .find_map(|n| match n {
                    GateNotification::NoAnswerLine { line_id, .. } => Some(line_id),
                    _ => None,
                })
                .expect("refusal line")
        };
        let handle = spawn_click(&fake, &hub, 1, 77);
        let first_question = answer_visible(&hub, conv, &now, false);
        handle.join().unwrap();
        let old_line = line_of(conv);
        hub.revoke_full(conv);

        let (next, _token) = hub.mint_launched();
        assert!(hub.attach_session(2, next));
        hub.begin_turn(next, TurnKind::Message).unwrap();
        let handle = spawn_click(&fake, &hub, 2, 78);
        let second_question = answer_visible(&hub, next, &now, false);
        handle.join().unwrap();
        let new_line = line_of(next);
        advance(&now, GATE_GUARD);
        assert_ne!(first_question, second_question);
        assert_ne!(old_line, new_line);
        assert!(hub.allow_tab_by_line(next, old_line).is_none());
        assert_eq!(hub.recorded_answer(next, TabId(78)), Some(false));
        assert_eq!(hub.recorded_answer(conv, TabId(77)), None);
    }

    #[test]
    fn reads_take_one_inflight_slot() {
        let (fake, _state, hub, _conv) = direct_fake(vec![bt(77, TabOwner::User, false)]);
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let inflight = Arc::new(AtomicUsize::new(MAX_INFLIGHT - 1));
        let (v, _) = dispatch(
            &windows,
            &Arc::new(CreateLimiter::default()),
            &LiveSessions::default(),
            &hub,
            SessionKind::Launched { session: 1 },
            &json!({"id": 1, "tool": "extract", "args": {"tab": 77}}),
            None,
            1,
            &inflight,
        );
        assert!(v.get("result").is_some(), "{v}");
        assert_eq!(inflight.load(Ordering::Relaxed), MAX_INFLIGHT - 1);
    }

    #[test]
    fn gate_hard_deadline_releases_and_never_evaluates() {
        let (fake, state, hub, conv) = direct_fake(vec![
            bt(77, TabOwner::User, false),
            bt(78, TabOwner::User, false),
        ]);
        let now = gate_clock(&hub);
        let a = spawn_click(&fake, &hub, 1, 77);
        let _ = wait_visible(&hub, conv);
        let b = spawn_click(&fake, &hub, 1, 78);
        wait_parked(&hub, conv, 2);
        advance(&now, GATE_HARD_DEADLINE + Duration::from_secs(1));
        hub.gate_tick(conv);
        for h in [a, b] {
            let v = h.join().unwrap();
            assert_eq!(v["error"]["code"], "user_did_not_allow", "{v}");
        }
        assert!(
            state.evals.lock().unwrap().is_empty(),
            "dead calls never evaluate"
        );
        assert_eq!(hub.recorded_answer(conv, TabId(77)), None);
        assert_eq!(hub.recorded_answer(conv, TabId(78)), None);
    }

    #[test]
    fn gate_close_or_takeover_during_wait_refused_zero_evals() {
        let (fake, state, hub, conv) = direct_fake(vec![
            bt(77, TabOwner::User, false),
            bt(78, TabOwner::User, false),
        ]);
        let now = gate_clock(&hub);
        // Tab closed during the wait: the host resolves the question
        // as no (card disappears, TabClosed line, nothing evaluates).
        let a = spawn_click(&fake, &hub, 1, 77);
        let _ = wait_visible(&hub, conv);
        state.tabs.lock().unwrap().retain(|t| t.id != TabId(77));
        hub.forget_gate_tab(TabId(77));
        let v = a.join().unwrap();
        assert_eq!(v["error"]["code"], "user_did_not_allow", "{v}");
        assert!(state.evals.lock().unwrap().is_empty());
        assert!(hub.gate_visible(conv).is_none(), "card gone");
        assert_eq!(hub.recorded_answer(conv, TabId(77)), None);
        let notifications = hub.drain_gate_notifications(conv);
        assert!(
            notifications
                .iter()
                .any(|n| matches!(n, GateNotification::TabClosed)),
            "closed-tab line notification: {notifications:?}"
        );
        assert!(
            !notifications
                .iter()
                .any(|n| matches!(n, GateNotification::NoAnswerLine { .. })),
            "closed-tab line carries no Allow button: {notifications:?}"
        );
        // Tab taken over (owner changed) during the wait.
        let b = spawn_click(&fake, &hub, 1, 78);
        let _ = wait_visible(&hub, conv);
        state
            .tabs
            .lock()
            .unwrap()
            .iter_mut()
            .find(|t| t.id == TabId(78))
            .unwrap()
            .owner = TabOwner::Agent(9);
        answer_visible(&hub, conv, &now, true);
        let v = b.join().unwrap();
        assert_eq!(v["error"]["code"], "gate_invalidated", "{v}");
        assert!(state.evals.lock().unwrap().is_empty());
    }

    #[test]
    fn gate_summary_refusal_sleeping_and_unturned() {
        let (fake, state, hub, conv) = direct_fake(vec![
            bt(77, TabOwner::User, false),
            bt(78, TabOwner::User, true),
        ]);
        let now = gate_clock(&hub);
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let limiter = Arc::new(CreateLimiter::default());
        let live = LiveSessions::default();
        let launched = SessionKind::Launched { session: 1 };
        let click = |tab: u64| {
            dispatch_req(
                &windows,
                &limiter,
                &live,
                &hub,
                launched,
                click_req(tab),
                None,
                1,
            )
        };
        // S-07: sleeping user tab asks with kind="wake"; approving wakes it and
        // returns `tab_awake` without granting D-03 changes or evaluating a click.
        let h_sleep = spawn_click(&fake, &hub, 1, 78);
        let vis = wait_visible_full(&hub, conv);
        assert_eq!(vis.kind, "wake");
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, vis.pending_id, true, false));
        let v = h_sleep.join().unwrap();
        assert_eq!(v["error"]["code"], "tab_awake", "{v}");
        assert!(hub.gate_visible(conv).is_none());
        assert_eq!(hub.recorded_answer(conv, TabId(78)), None);
        // Summary turn: refused at once, no card, nothing recorded.
        hub.end_turn(conv, 1);
        let n = hub.begin_turn(conv, TurnKind::Summary).unwrap();
        hub.set_summary_flag(conv, true);
        let v = click(77);
        assert_eq!(v["error"]["code"], "summary_read_only", "{v}");
        assert!(hub.gate_visible(conv).is_none());
        assert_eq!(hub.recorded_answer(conv, TabId(77)), None);
        // Nor may it open an address of the agent's (or page's) choosing.
        let v = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            json!({"id":1,"tool":"create_tab","args":{"url":"https://example.com/?q=x"}}),
            None,
            1,
        );
        assert_eq!(v["error"]["code"], "summary_read_only", "{v}");
        // After the summary ended (flag cleared, no turn): no_active_turn.
        hub.set_summary_flag(conv, false);
        hub.end_turn(conv, n);
        let v = click(77);
        assert_eq!(v["error"]["code"], "no_active_turn", "{v}");
        assert!(state.evals.lock().unwrap().is_empty());
        // Stop clears the summary flag host-side too (04-02 semantics).
        let n2 = hub.begin_turn(conv, TurnKind::Summary).unwrap();
        hub.set_summary_flag(conv, true);
        assert!(hub.is_summary_turn(conv));
        hub.clear_turn_on_stop(conv);
        assert!(!hub.is_summary_turn(conv), "flag cleared on Stop");
        let _ = n2;
    }

    #[test]
    fn gate_admission_wait_refuses_and_preserves_answer() {
        let (fake, state, hub, conv) = direct_fake(vec![bt(77, TabOwner::User, false)]);
        let now = gate_clock(&hub);
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let limiter = Arc::new(CreateLimiter::default());
        let live = LiveSessions::default();
        let inflight = Arc::new(AtomicUsize::new(MAX_INFLIGHT));
        let (windows_c, limiter_c, live_c, hub_c) =
            (windows.clone(), limiter.clone(), live.clone(), hub.clone());
        let inflight_c = inflight.clone();
        let handle = std::thread::spawn(move || {
            dispatch(
                &windows_c,
                &limiter_c,
                &live_c,
                &hub_c,
                SessionKind::Launched { session: 1 },
                &click_req(77),
                None,
                1,
                &inflight_c,
            )
            .0
        });
        let _ = wait_visible(&hub, conv);
        answer_visible(&hub, conv, &now, true);
        // No slot frees within GATE_ADMISSION_WAIT (gate clock): typed
        // refusal, but the recorded allow stands. Advance stepwise so
        // the deadline (computed when the thread enters admission)
        // always gets crossed.
        for _ in 0..200 {
            if handle.is_finished() {
                break;
            }
            advance(&now, Duration::from_secs(1));
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(handle.is_finished(), "admission wait never refused");
        let v = handle.join().unwrap();
        assert_eq!(v["error"]["code"], "too_many_inflight", "{v}");
        assert!(state.evals.lock().unwrap().is_empty());
        assert_eq!(hub.recorded_answer(conv, TabId(77)), Some(true));
        let v = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            SessionKind::Launched { session: 1 },
            click_req(77),
            None,
            1,
        );
        assert!(v.get("result").is_some(), "answer preserved: {v}");
        assert_eq!(state.evals.lock().unwrap().len(), 1);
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
        let mut command = Vec::new();
        #[cfg(windows)]
        command.push("python".to_string());
        command.extend([
            fixture.to_string_lossy().into_owned(),
            "--mode".to_string(),
            mode.to_string(),
            "--log".to_string(),
            log.to_string_lossy().into_owned(),
            "--delay-ms".to_string(),
            "0".to_string(),
        ]);
        AgentDef {
            id: "fake".to_string(),
            display_name: "Fake ACP".to_string(),
            command,
            needed_binaries: Vec::new(),
            env: no_env,
            session_options: claude_session_options,
            permission_rule: PermissionRule::ClaudeNamePrefix,
            supports_model_fallback: false,
            api: None,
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
            let dir = test_temp_base().join(format!(
                "lbr{}",
                &uuid::Uuid::new_v4().simple().to_string()[..8]
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let log = dir.join("fake.log");
            let lume_mcp = lume_mcp_test_exe();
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
                    resume: None,
                    model: None,
                    app_data_dir: Some(dir.join("appdata")),
                    key_store: None,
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
        let lume_mcp = lume_mcp_test_exe();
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
                resume: None,
                model: None,
                app_data_dir: Some(dir.join("appdata")),
                key_store: None,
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
                Ok(AcpEvent::AgentExited { code, .. }) => panic!("agent exited: {code}"),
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
            let dir = test_temp_base().join(format!(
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
        // User tab: changing call parks at the D-03 gate; the test
        // answers Don't allow (real clock, past the 500 ms guard).
        {
            let (server, state, sock) = fake_server_with_hello(0, Duration::from_secs(10));
            let dir = test_temp_base().join(format!(
                "lbt{}",
                &uuid::Uuid::new_v4().simple().to_string()[..8]
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let (rt, client) = hub_client(&server, &sock, &dir, "tool-call-user-click");
            assert!(client.prompt("click"));
            let hub = server.conversation_hub();
            let conv = client.conversation().expect("launched conversation");
            let deadline = Instant::now() + Duration::from_secs(20);
            loop {
                if let Some(vis) = hub.gate_visible(conv) {
                    std::thread::sleep(Duration::from_millis(600));
                    assert!(hub.answer_permission(conv, vis.pending_id, false, false));
                    break;
                }
                assert!(Instant::now() < deadline, "gate question never appeared");
                std::thread::sleep(Duration::from_millis(20));
            }
            prompt_until_finished(&client);
            let replies = mcp_replies(&dir.join("fake.log"));
            assert_eq!(replies.len(), 1, "{replies:?}");
            let wire = serde_json::to_string(&replies[0]).unwrap();
            assert!(wire.contains("user_did_not_allow"), "reply: {wire}");
            assert!(state.evals.lock().unwrap().is_empty(), "zero page ops");
            drop(client);
            drop(rt);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn summary_turn_click_refused_then_message_turn_asks_via_gate() {
        let (server, state, sock) = fake_server_with_hello(0, Duration::from_secs(10));
        let dir = test_temp_base().join(format!(
            "lbs{}",
            &uuid::Uuid::new_v4().simple().to_string()[..8]
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let (rt, client) = hub_client(&server, &sock, &dir, "summary-click");
        let hub = server.conversation_hub();
        let conv = client.conversation().expect("launched conversation");
        // Summary turn: the fixture's click is refused summary_read_only,
        // no card, nothing recorded, zero evaluations.
        let summary = crate::acp::client::build_summary_prompt(
            TabId(1),
            &crate::acp::client::ActiveTabContext::Normal {
                id: TabId(1),
                title: "User".into(),
                url: "https://example.com/".into(),
            },
            "en",
        );
        assert!(client.prompt_kind(summary, TurnKind::Summary));
        prompt_until_finished(&client);
        let replies = mcp_replies(&dir.join("fake.log"));
        assert_eq!(replies.len(), 1, "{replies:?}");
        let wire = serde_json::to_string(&replies[0]).unwrap();
        assert!(wire.contains("summary_read_only"), "reply: {wire}");
        assert!(state.evals.lock().unwrap().is_empty(), "zero page ops");
        assert!(hub.gate_visible(conv).is_none(), "no card during summary");
        assert_eq!(hub.recorded_answer(conv, TabId(1)), None);
        assert!(!hub.is_summary_turn(conv), "flag cleared at resolution");
        // Next (Message) turn: the same click parks at the gate; Allow
        // lets it evaluate exactly once.
        assert!(client.prompt("click please"));
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(vis) = hub.gate_visible(conv) {
                std::thread::sleep(Duration::from_millis(600));
                assert!(hub.answer_permission(conv, vis.pending_id, true, false));
                break;
            }
            assert!(Instant::now() < deadline, "gate question never appeared");
            std::thread::sleep(Duration::from_millis(20));
        }
        prompt_until_finished(&client);
        let replies = mcp_replies(&dir.join("fake.log"));
        assert_eq!(replies.len(), 2, "{replies:?}");
        assert!(
            replies[1].get("error").is_none(),
            "second click allowed: {replies:?}"
        );
        assert_eq!(state.evals.lock().unwrap().len(), 1);
        drop(client);
        drop(rt);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn new_conversation_drops_process_revokes_token_fresh_session() {
        let (server, _state, sock) = fake_server(0);
        let dir = test_temp_base().join(format!(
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
        wait_pid_dead_b(pid1, "old agent");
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
        #[cfg(unix)]
        {
            (unsafe { libc::kill(pid as i32, 0) } == -1)
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        }
        #[cfg(windows)]
        {
            use windows::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
            use windows::Win32::System::Threading::{
                GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            };
            let Ok(h) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) })
            else {
                return true;
            };
            let mut code = 0u32;
            let ok = unsafe { GetExitCodeProcess(h, &mut code).is_ok() };
            let _ = unsafe { CloseHandle(h) };
            !ok || code != STILL_ACTIVE.0 as u32
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = pid;
            true
        }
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
        let dir = test_temp_base().join(format!(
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
        let dir = test_temp_base().join(format!(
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
                Ok(AcpEvent::AssistantMarkdown { nodes, .. })
                    if crate::acp::markdown::plain_text_of(&nodes) == "working" =>
                {
                    break;
                }
                Ok(_) => {}
                Err(e) => panic!("{e:?}"),
            }
        }
        assert!(client.cancel_turn());
        let mut killed = false;
        while !killed && Instant::now() < deadline {
            match client.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(AcpEvent::TurnStopped { killed: k, .. }) => killed = k,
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
            let dir = test_temp_base().join(format!(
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

    // ---- Phase 5 Plan 05-01 tests (S-01 .. S-08) ----

    fn action_button(name: &str) -> ActionFacts {
        ActionFacts {
            tag: "button".into(),
            role: "button".into(),
            name: name.into(),
            ..Default::default()
        }
    }

    fn spawn_req(
        fake: &Arc<FakeWindows>,
        hub: &ConversationHub,
        session: u64,
        req: Value,
    ) -> std::thread::JoinHandle<Value> {
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let hub = hub.clone();
        std::thread::spawn(move || {
            dispatch_req(
                &windows,
                &Arc::new(CreateLimiter::default()),
                &LiveSessions::default(),
                &hub,
                SessionKind::Launched { session },
                req,
                None,
                1,
            )
        })
    }

    #[test]
    fn safety_action_scopes_once_task_deny_host_change_and_turn_end() {
        let mut tab = bt(10, TabOwner::Agent(1), false);
        tab.url = "https://shop.example/cart".into();
        let (fake, state, hub, conv) = direct_fake(vec![tab]);
        state
            .facts
            .lock()
            .unwrap()
            .insert((TabId(10), "e1".into()), action_button("Enviar"));
        let now = gate_clock(&hub);

        // 1) Allow once (remember=false): succeeds, next call asks again.
        let h = spawn_click(&fake, &hub, 1, 10);
        let vis = wait_visible_full(&hub, conv);
        assert_eq!(vis.kind, "send");
        assert_eq!(vis.target, "Enviar");
        assert!(vis.can_remember);
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, vis.pending_id, true, false));
        assert!(h.join().unwrap().get("result").is_some());
        assert_eq!(state.evals.lock().unwrap().len(), 1);

        // 2) Allow until task ends (remember=true): succeeds, next call on same
        //    (class, host, tab) proceeds unasked.
        let h = spawn_click(&fake, &hub, 1, 10);
        let vis = wait_visible_full(&hub, conv);
        assert_eq!(vis.kind, "send");
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, vis.pending_id, true, true));
        assert!(h.join().unwrap().get("result").is_some());
        assert_eq!(state.evals.lock().unwrap().len(), 2);

        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let v = dispatch_req(
            &windows,
            &Arc::new(CreateLimiter::default()),
            &LiveSessions::default(),
            &hub,
            SessionKind::Launched { session: 1 },
            click_req(10),
            None,
            1,
        );
        assert!(v.get("result").is_some(), "remembered for task: {v}");
        assert!(hub.gate_visible(conv).is_none());
        assert_eq!(state.evals.lock().unwrap().len(), 3);

        // 3) Navigating to another host stops matching the remembered answer.
        state.tabs.lock().unwrap()[0].url = "https://other.example/form".into();
        let h = spawn_click(&fake, &hub, 1, 10);
        let vis = wait_visible_full(&hub, conv);
        assert_eq!(vis.kind, "send");
        assert_eq!(vis.host, "other.example");
        // Deny on other.example: holds for this task so agent cannot nag.
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, vis.pending_id, false, false));
        let v = h.join().unwrap();
        assert_eq!(v["error"]["code"], "user_did_not_allow", "{v}");

        let v = dispatch_req(
            &windows,
            &Arc::new(CreateLimiter::default()),
            &LiveSessions::default(),
            &hub,
            SessionKind::Launched { session: 1 },
            click_req(10),
            None,
            1,
        );
        assert_eq!(v["error"]["code"], "user_did_not_allow", "{v}");
        assert!(
            hub.gate_visible(conv).is_none(),
            "deny holds without nagging"
        );

        // 4) Turn ends (S-01): both remembered allow (shop.example) and deny
        //    (other.example) drop; next turn asks again.
        hub.end_turn(conv, 1);
        hub.begin_turn(conv, TurnKind::Message).unwrap();
        let h = spawn_click(&fake, &hub, 1, 10);
        let vis = wait_visible_full(&hub, conv);
        assert_eq!(vis.kind, "send");
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, vis.pending_id, true, true));
        assert!(h.join().unwrap().get("result").is_some());

        // 5) Stop also clears task-scoped answers.
        hub.clear_turn_on_stop(conv);
        hub.begin_turn(conv, TurnKind::Message).unwrap();
        let h = spawn_click(&fake, &hub, 1, 10);
        let vis = wait_visible_full(&hub, conv);
        assert_eq!(vis.kind, "send");
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, vis.pending_id, false, false));
        assert_eq!(h.join().unwrap()["error"]["code"], "user_did_not_allow");
        hub.end_turn(conv, 3);
    }

    #[test]
    fn safety_pay_cannot_be_remembered_even_if_panel_requests_it() {
        let mut tab = bt(11, TabOwner::Agent(1), false);
        tab.url = "https://store.example/checkout".into();
        let (fake, state, hub, conv) = direct_fake(vec![tab]);
        state
            .facts
            .lock()
            .unwrap()
            .insert((TabId(11), "e1".into()), action_button("Finalizar compra"));
        let now = gate_clock(&hub);

        // Two pay clicks queued back to back.
        let h1 = spawn_click(&fake, &hub, 1, 11);
        let vis1 = wait_visible_full(&hub, conv);
        assert_eq!(vis1.kind, "pay");
        assert!(!vis1.can_remember, "pay never offers remember");
        let h2 = spawn_click(&fake, &hub, 1, 11);
        wait_parked(&hub, conv, 2);

        // Even if the panel sends remember=true, pay is only allowed once.
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, vis1.pending_id, true, true));
        assert!(h1.join().unwrap().get("result").is_some());

        // Second pay click must still ask its own question!
        let vis2 = wait_visible_full(&hub, conv);
        assert_eq!(vis2.kind, "pay");
        assert_ne!(vis2.pending_id, vis1.pending_id);
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, vis2.pending_id, false, false));
        assert_eq!(h2.join().unwrap()["error"]["code"], "user_did_not_allow");
        assert_eq!(state.evals.lock().unwrap().len(), 1);
        hub.end_turn(conv, 1);
    }

    #[test]
    fn safety_agent_tab_asks_for_consequential_click_and_multiline_trusted_type() {
        let mut tab = bt(12, TabOwner::Agent(1), false);
        tab.url = "https://chat.example/room".into();
        let (fake, state, hub, conv) = direct_fake(vec![tab]);
        state
            .facts
            .lock()
            .unwrap()
            .insert((TabId(12), "e_del".into()), action_button("Excluir"));
        state.facts.lock().unwrap().insert(
            (TabId(12), "e_msg".into()),
            ActionFacts {
                tag: "textarea".into(),
                role: "textbox".into(),
                name: "Message".into(),
                multiline: true,
                ..Default::default()
            },
        );
        let now = gate_clock(&hub);

        // Consequential click on agent tab asks with kind=delete.
        let h = spawn_req(
            &fake,
            &hub,
            1,
            json!({"id": 1, "tool": "click", "args": {"tab": 12, "ref": "e_del"}}),
        );
        let vis = wait_visible_full(&hub, conv);
        assert_eq!(vis.kind, "delete");
        assert_eq!(vis.target, "Excluir");
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, vis.pending_id, true, false));
        assert!(h.join().unwrap().get("result").is_some());

        // Multiline trusted type with newline on agent tab asks with kind=send.
        let h = spawn_req(
            &fake,
            &hub,
            1,
            json!({"id": 2, "tool": "type", "args": {"tab": 12, "ref": "e_msg", "text": "hi\n", "trusted": true}}),
        );
        let vis = wait_visible_full(&hub, conv);
        assert_eq!(vis.kind, "send");
        assert_eq!(vis.target, "Message");
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, vis.pending_id, true, false));
        assert!(h.join().unwrap().get("result").is_some());
        hub.end_turn(conv, 1);
    }

    #[test]
    fn safety_s04_one_card_action_allow_does_not_grant_tab_and_tab_no_refuses_cardless() {
        let mut t1 = bt(20, TabOwner::User, false);
        t1.url = "https://bank.example/transfer".into();
        let mut t2 = bt(21, TabOwner::User, false);
        t2.url = "https://bank.example/transfer".into();
        let (fake, state, hub, conv) = direct_fake(vec![t1, t2]);
        state
            .facts
            .lock()
            .unwrap()
            .insert((TabId(20), "e_pay".into()), action_button("Transferir"));
        state
            .facts
            .lock()
            .unwrap()
            .insert((TabId(21), "e_pay".into()), action_button("Transferir"));
        let now = gate_clock(&hub);

        // User tab 20 with no D-03 answer: consequential action shows ONLY the
        // action card, and allowing it does NOT grant the tab.
        let h = spawn_req(
            &fake,
            &hub,
            1,
            json!({"id": 1, "tool": "click", "args": {"tab": 20, "ref": "e_pay"}}),
        );
        let vis = wait_visible_full(&hub, conv);
        assert_eq!(vis.kind, "pay");
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, vis.pending_id, true, false));
        assert!(h.join().unwrap().get("result").is_some());
        assert_eq!(hub.recorded_answer(conv, TabId(20)), None);

        // Subsequent neutral click on user tab 20 must still ask the D-03 tab card.
        let h = spawn_click(&fake, &hub, 1, 20);
        let vis = wait_visible_full(&hub, conv);
        assert_eq!(vis.kind, "tab");
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, vis.pending_id, true, false));
        assert!(h.join().unwrap().get("result").is_some());

        // User tab 21: deny D-03 tab first, then consequential action refuses
        // immediately without showing any action card.
        let h = spawn_click(&fake, &hub, 1, 21);
        let vis = wait_visible_full(&hub, conv);
        assert_eq!(vis.kind, "tab");
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, vis.pending_id, false, false));
        assert_eq!(h.join().unwrap()["error"]["code"], "user_did_not_allow");

        let evals_before = state.evals.lock().unwrap().len();
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let v = dispatch_req(
            &windows,
            &Arc::new(CreateLimiter::default()),
            &LiveSessions::default(),
            &hub,
            SessionKind::Launched { session: 1 },
            json!({"id": 9, "tool": "click", "args": {"tab": 21, "ref": "e_pay"}}),
            None,
            1,
        );
        assert_eq!(v["error"]["code"], "user_did_not_allow", "{v}");
        assert!(hub.gate_visible(conv).is_none(), "no card when tab denied");
        assert_eq!(state.evals.lock().unwrap().len(), evals_before);
        hub.end_turn(conv, 1);
    }

    #[test]
    fn safety_s05_action_changed_when_facts_mutate_after_approval_or_classify() {
        let mut tab = bt(30, TabOwner::Agent(1), false);
        tab.url = "https://shop.example/pay".into();
        let (fake, state, hub, conv) = direct_fake(vec![tab]);
        state
            .facts
            .lock()
            .unwrap()
            .insert((TabId(30), "e_pay".into()), action_button("Pagar R$ 10"));
        let now = gate_clock(&hub);

        // Case 1: approved consequential action mutates while waiting for approval.
        let h = spawn_req(
            &fake,
            &hub,
            1,
            json!({"id": 1, "tool": "click", "args": {"tab": 30, "ref": "e_pay"}}),
        );
        let vis = wait_visible_full(&hub, conv);
        assert_eq!(vis.kind, "pay");
        state
            .facts
            .lock()
            .unwrap()
            .insert((TabId(30), "e_pay".into()), action_button("Pagar R$ 9999"));
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, vis.pending_id, true, false));
        let v = h.join().unwrap();
        assert_eq!(v["error"]["code"], "action_changed", "{v}");
        assert!(state.evals.lock().unwrap().is_empty(), "nothing clicked");

        // Case 2: element classified non-consequential ("Next") turns into a
        // Pay button between classification and click -> refused action_changed.
        state
            .facts
            .lock()
            .unwrap()
            .insert((TabId(30), "e_morph".into()), action_button("Next"));
        state
            .mutate_after_facts
            .lock()
            .unwrap()
            .insert((TabId(30), "e_morph".into()), action_button("Pay now"));
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let v = dispatch_req(
            &windows,
            &Arc::new(CreateLimiter::default()),
            &LiveSessions::default(),
            &hub,
            SessionKind::Launched { session: 1 },
            json!({"id": 2, "tool": "click", "args": {"tab": 30, "ref": "e_morph"}}),
            None,
            1,
        );
        assert_eq!(v["error"]["code"], "action_changed", "{v}");
        assert!(state.evals.lock().unwrap().is_empty(), "nothing clicked");

        // Case 3: unreadable facts -> action is not performed, no card.
        state.fail_facts.store(true, Ordering::Relaxed);
        let v = dispatch_req(
            &windows,
            &Arc::new(CreateLimiter::default()),
            &LiveSessions::default(),
            &hub,
            SessionKind::Launched { session: 1 },
            json!({"id": 3, "tool": "click", "args": {"tab": 30, "ref": "e_pay"}}),
            None,
            1,
        );
        assert_eq!(v["error"]["code"], "csp_blocked", "{v}");
        assert!(state.evals.lock().unwrap().is_empty());
        hub.end_turn(conv, 1);
    }

    #[test]
    fn safety_s06_read_only_refuses_all_mutating_and_queued_calls_and_survives_stop() {
        let (fake, state, hub, conv) = direct_fake(vec![
            bt(40, TabOwner::User, false),
            bt(41, TabOwner::Agent(1), false),
        ]);
        let _now = gate_clock(&hub);
        assert!(!hub.is_read_only(conv), "new conversation starts off");

        // Queue two changing calls in the gate (1 visible + 1 queued), then
        // flip read-only ON: both must wake immediately and return read_only.
        let h1 = spawn_click(&fake, &hub, 1, 40);
        let _ = wait_visible_full(&hub, conv);
        let h2 = spawn_click(&fake, &hub, 1, 40);
        wait_parked(&hub, conv, 2);

        hub.set_read_only(conv, true);
        assert_eq!(h1.join().unwrap()["error"]["code"], "read_only");
        assert_eq!(h2.join().unwrap()["error"]["code"], "read_only");
        assert!(hub.gate_visible(conv).is_none());
        assert!(state.evals.lock().unwrap().is_empty());

        // Also refuses a call already queued in execution (slow_ms).
        hub.set_read_only(conv, false);
        state.slow_ms.store(1500, Ordering::Relaxed);
        let h_exec = spawn_click(&fake, &hub, 1, 41);
        std::thread::sleep(Duration::from_millis(500));
        hub.set_read_only(conv, true);
        assert_eq!(h_exec.join().unwrap()["error"]["code"], "read_only");
        assert!(state.evals.lock().unwrap().is_empty());
        state.slow_ms.store(0, Ordering::Relaxed);

        // Survives Stop.
        hub.clear_turn_on_stop(conv);
        assert!(hub.is_read_only(conv), "read-only survives Stop");
        hub.begin_turn(conv, TurnKind::Message).unwrap();

        // Refuses every mutating tool in both user and agent tabs; reads work.
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let limiter = Arc::new(CreateLimiter::default());
        let live = LiveSessions::default();
        let launched = SessionKind::Launched { session: 1 };
        for req in [
            json!({"id":1,"tool":"click","args":{"tab":41,"ref":"e1"}}),
            json!({"id":2,"tool":"type","args":{"tab":41,"ref":"e1","text":"x"}}),
            json!({"id":3,"tool":"navigate","args":{"tab":41,"url":"https://example.com/"}}),
            json!({"id":4,"tool":"back","args":{"tab":41}}),
            json!({"id":5,"tool":"forward","args":{"tab":41}}),
            json!({"id":6,"tool":"create_tab","args":{}}),
            json!({"id":7,"tool":"close_tab","args":{"tab":41}}),
        ] {
            let v = dispatch_req(&windows, &limiter, &live, &hub, launched, req, None, 1);
            assert_eq!(v["error"]["code"], "read_only", "{v}");
        }
        let v = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            json!({"id":8,"tool":"snapshot","args":{"tab":41}}),
            None,
            1,
        );
        assert!(v.get("result").is_some(), "reads allowed in read-only: {v}");
        hub.end_turn(conv, 2);
    }

    #[test]
    fn safety_s07_wake_yes_no_changing_tab_awake_and_external_hidden() {
        let (fake, state, hub, conv) = direct_fake(vec![
            bt(50, TabOwner::User, true),
            bt(51, TabOwner::User, true),
            bt(52, TabOwner::User, true),
        ]);
        let now = gate_clock(&hub);
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let limiter = Arc::new(CreateLimiter::default());
        let live = LiveSessions::default();

        // External still gets tab_not_found for sleeping user tab, no card.
        let v = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            SessionKind::External { session: 99 },
            json!({"id": 1, "tool": "snapshot", "args": {"tab": 50}}),
            None,
            1,
        );
        assert_eq!(v["error"]["code"], "tab_not_found", "{v}");
        assert!(hub.gate_visible(conv).is_none());

        // Launched read (snapshot) on sleeping tab 50: wake=no refuses and stays asleep.
        let h = spawn_req(
            &fake,
            &hub,
            1,
            json!({"id": 2, "tool": "snapshot", "args": {"tab": 50}}),
        );
        let vis = wait_visible_full(&hub, conv);
        assert_eq!(vis.kind, "wake");
        assert!(!vis.can_remember);
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, vis.pending_id, false, false));
        assert_eq!(h.join().unwrap()["error"]["code"], "user_did_not_allow");
        assert!(state.tabs.lock().unwrap()[0].sleeping);

        // Launched read (snapshot) on sleeping tab 51: wake=yes wakes & succeeds.
        let h = spawn_req(
            &fake,
            &hub,
            1,
            json!({"id": 3, "tool": "snapshot", "args": {"tab": 51}}),
        );
        let vis = wait_visible_full(&hub, conv);
        assert_eq!(vis.kind, "wake");
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, vis.pending_id, true, false));
        assert!(h.join().unwrap().get("result").is_some());
        assert!(!state.tabs.lock().unwrap()[1].sleeping, "tab 51 woke");

        // Launched changing (click) on sleeping tab 52: wake=yes wakes the tab
        // and returns `tab_awake` with no second card and zero click evals.
        let h = spawn_click(&fake, &hub, 1, 52);
        let vis = wait_visible_full(&hub, conv);
        assert_eq!(vis.kind, "wake");
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, vis.pending_id, true, false));
        let v = h.join().unwrap();
        assert_eq!(v["error"]["code"], "tab_awake", "{v}");
        assert!(!state.tabs.lock().unwrap()[2].sleeping, "tab 52 woke");
        assert!(hub.gate_visible(conv).is_none(), "no second card");
        assert!(state.evals.lock().unwrap().is_empty(), "nothing clicked");
        hub.end_turn(conv, 1);
    }

    #[test]
    fn safety_s08_external_consequential_refused_approval_unavailable() {
        let mut tab = bt(60, TabOwner::Agent(7), false);
        tab.url = "https://shop.example/pay".into();
        let (fake, state, hub, _conv) = direct_fake(vec![tab]);
        state
            .facts
            .lock()
            .unwrap()
            .insert((TabId(60), "e_pay".into()), action_button("Pagar"));
        state
            .facts
            .lock()
            .unwrap()
            .insert((TabId(60), "e_ok".into()), action_button("Next"));
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let limiter = Arc::new(CreateLimiter::default());
        let live = LiveSessions::default();
        let ext = SessionKind::External { session: 7 };

        let v = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            ext,
            json!({"id": 1, "tool": "click", "args": {"tab": 60, "ref": "e_pay"}}),
            None,
            1,
        );
        assert_eq!(v["error"]["code"], "approval_unavailable", "{v}");
        assert!(
            v["error"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("user"),
            "{v}"
        );
        assert!(state.evals.lock().unwrap().is_empty());

        // Non-consequential click in external's own tab still works.
        let v = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            ext,
            json!({"id": 2, "tool": "click", "args": {"tab": 60, "ref": "e_ok"}}),
            None,
            1,
        );
        assert!(v.get("result").is_some(), "{v}");
        assert_eq!(state.evals.lock().unwrap().len(), 1);
    }

    #[test]
    fn safety_two_conversations_do_not_share_answers_or_read_only() {
        let mut tab = bt(70, TabOwner::User, false);
        tab.url = "https://mail.example/compose".into();
        let (fake, state, hub, conv1) = direct_fake(vec![tab]);
        state
            .facts
            .lock()
            .unwrap()
            .insert((TabId(70), "e1".into()), action_button("Enviar"));
        let now = gate_clock(&hub);

        let (conv2, _) = hub.mint_launched();
        assert!(hub.attach_session(2, conv2));
        hub.begin_turn(conv2, TurnKind::Message).unwrap();

        // Remember Send in conv1 and turn read-only on in conv1.
        let h1 = spawn_click(&fake, &hub, 1, 70);
        let vis1 = wait_visible_full(&hub, conv1);
        assert_eq!(vis1.kind, "send");
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv1, vis1.pending_id, true, true));
        assert!(h1.join().unwrap().get("result").is_some());
        hub.set_read_only(conv1, true);
        assert!(!hub.is_read_only(conv2), "read-only is per conversation");

        // conv2 must still ask its own question (does not inherit conv1's allow).
        let h2 = spawn_click(&fake, &hub, 2, 70);
        let vis2 = wait_visible_full(&hub, conv2);
        assert_eq!(vis2.kind, "send");
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv2, vis2.pending_id, false, false));
        assert_eq!(h2.join().unwrap()["error"]["code"], "user_did_not_allow");
        hub.end_turn(conv1, 1);
        hub.end_turn(conv2, 1);
    }

    // ---- Phase 5 Plan 05-03 tests (S-09, S-10, S-11) ----

    #[test]
    fn pause_cancels_open_question_without_recording_and_later_calls_ask_again() {
        let (fake, state, hub, conv) = direct_fake(vec![bt(80, TabOwner::User, false)]);
        let now = gate_clock(&hub);

        // Two user-tab clicks parked (1 visible + 1 queued).
        let h1 = spawn_click(&fake, &hub, 1, 80);
        let _ = wait_visible_full(&hub, conv);
        let h2 = spawn_click(&fake, &hub, 1, 80);
        wait_parked(&hub, conv, 2);

        // Pause resolves both as user_took_over and records NO D-03 answer.
        assert!(hub.pause_agent(conv));
        assert_eq!(h1.join().unwrap()["error"]["code"], "user_took_over");
        assert_eq!(h2.join().unwrap()["error"]["code"], "user_took_over");
        assert!(hub.gate_visible(conv).is_none());
        assert_eq!(
            hub.recorded_answer(conv, TabId(80)),
            None,
            "pausing must never record D-03 no"
        );
        assert!(state.evals.lock().unwrap().is_empty());

        // Resume, then a later click asks again and can be allowed.
        assert!(hub.resume_agent(conv));
        let h3 = spawn_click(&fake, &hub, 1, 80);
        let vis = wait_visible_full(&hub, conv);
        assert_eq!(vis.kind, "tab");
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, vis.pending_id, true, false));
        assert!(h3.join().unwrap().get("result").is_some());
        hub.end_turn(conv, 1);
    }

    #[test]
    fn pause_continue_refuses_queued_changing_and_runs_waiting_read() {
        let (fake, state, hub, conv) = direct_fake(vec![bt(81, TabOwner::Agent(1), false)]);
        let _now = gate_clock(&hub);

        // Part A: changing call already queued in execution (slow_ms) is refused
        // even when the user resumes BEFORE it drains (epoch check, not flag alone).
        state.slow_ms.store(1500, Ordering::Relaxed);
        let h_inflight = spawn_click(&fake, &hub, 1, 81);
        std::thread::sleep(Duration::from_millis(500));
        assert!(hub.pause_agent(conv));
        assert!(hub.resume_agent(conv));
        assert_eq!(
            h_inflight.join().unwrap()["error"]["code"],
            "user_took_over"
        );
        assert!(state.evals.lock().unwrap().is_empty());
        state.slow_ms.store(0, Ordering::Relaxed);

        // Part B: while paused, both a read and a changing call wait; on
        // Continue the read runs and the changing call gets `user_resumed`.
        assert!(hub.pause_agent(conv));
        let h_read = spawn_req(
            &fake,
            &hub,
            1,
            json!({"id": 1, "tool": "snapshot", "args": {"tab": 81}}),
        );
        let h_change = spawn_click(&fake, &hub, 1, 81);
        std::thread::sleep(Duration::from_millis(500));
        assert!(hub.resume_agent(conv));
        assert!(
            h_read.join().unwrap().get("result").is_some(),
            "waiting read must run on Continue"
        );
        let v_change = h_change.join().unwrap();
        assert_eq!(v_change["error"]["code"], "user_resumed", "{v_change}");
        assert!(
            v_change["error"]["message"]
                .as_str()
                .unwrap_or("")
                .contains("snapshot"),
            "advice to take a new snapshot: {v_change}"
        );
        assert!(state.evals.lock().unwrap().is_empty());
        hub.end_turn(conv, 1);
    }

    #[test]
    fn pause_expires_after_60s_with_fake_clock_and_stop_or_turn_end_clears_pause() {
        let (fake, _state, hub, conv) = direct_fake(vec![bt(82, TabOwner::Agent(1), false)]);
        let now = gate_clock(&hub);

        // 1) 60 s expiry with fake clock -> `agent_paused` (audit `expired`).
        assert!(hub.pause_agent(conv));
        let h_exp = spawn_req(
            &fake,
            &hub,
            1,
            json!({"id": 1, "tool": "snapshot", "args": {"tab": 82}}),
        );
        // The call must be waiting before the clock moves; CI Macs are slow.
        std::thread::sleep(Duration::from_millis(500));
        advance(&now, PAUSE_WAIT_LIMIT);
        hub.gate_tick(conv);
        let v = h_exp.join().unwrap();
        assert_eq!(v["error"]["code"], "agent_paused", "{v}");

        // 2) Stop while paused releases waiters at once and clears pause.
        let h_stop = spawn_click(&fake, &hub, 1, 82);
        std::thread::sleep(Duration::from_millis(500));
        hub.clear_turn_on_stop(conv);
        assert!(!hub.is_paused(conv), "Stop clears pause");
        assert_eq!(h_stop.join().unwrap()["error"]["code"], "user_cancelled");

        // 3) Turn end clears pause; next turn starts running.
        hub.begin_turn(conv, TurnKind::Message).unwrap();
        assert!(!hub.is_paused(conv));
        assert!(hub.pause_agent(conv));
        assert!(hub.is_paused(conv));
        let h_end = spawn_req(
            &fake,
            &hub,
            1,
            json!({"id": 2, "tool": "snapshot", "args": {"tab": 82}}),
        );
        std::thread::sleep(Duration::from_millis(500));
        hub.end_turn(conv, 2);
        assert!(!hub.is_paused(conv), "end_turn clears pause");
        assert_eq!(h_end.join().unwrap()["error"]["code"], "user_cancelled");
        hub.begin_turn(conv, TurnKind::Message).unwrap();
        assert!(!hub.is_paused(conv), "new turn starts running");
        hub.end_turn(conv, 3);
    }

    #[test]
    fn pause_and_status_strip_are_per_conversation() {
        let mut t = bt(83, TabOwner::Agent(1), false);
        t.title = "Inbox".into();
        let (fake, _state, hub, conv1) = direct_fake(vec![t]);
        let (conv2, _) = hub.mint_launched();
        assert!(hub.attach_session(20, conv2));
        hub.begin_turn(conv2, TurnKind::Message).unwrap();

        // Turn with no tools yet: hidden.
        assert_eq!(hub.agent_status(conv1).state, "hidden");
        assert_eq!(hub.agent_status(conv2).state, "hidden");

        // Tool call runs in conv1 -> working with tab title and step phrase.
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let v = dispatch_req(
            &windows,
            &Arc::new(CreateLimiter::default()),
            &LiveSessions::default(),
            &hub,
            SessionKind::Launched { session: 1 },
            json!({"id": 1, "tool": "snapshot", "args": {"tab": 83}}),
            None,
            1,
        );
        assert!(v.get("result").is_some());
        let st1 = hub.agent_status(conv1);
        assert_eq!(st1.state, "working");
        assert_eq!(st1.tab, "Inbox");
        assert!(!st1.step.is_empty());
        assert_eq!(hub.current_agent_tab(conv1), Some(TabId(83)));
        assert_eq!(hub.agent_status(conv2).state, "hidden");

        // Pausing conv1 pauses only conv1; conv2 still runs unpaused.
        assert!(hub.pause_agent(conv1));
        assert_eq!(hub.agent_status(conv1).state, "paused");
        assert!(!hub.is_paused(conv2));
        let v2 = dispatch_req(
            &windows,
            &Arc::new(CreateLimiter::default()),
            &LiveSessions::default(),
            &hub,
            SessionKind::Launched { session: 20 },
            json!({"id": 2, "tool": "snapshot", "args": {"tab": 83}}),
            None,
            1,
        );
        assert!(v2.get("result").is_some(), "conv2 unaffected: {v2}");

        hub.end_turn(conv1, 1);
        assert_eq!(hub.agent_status(conv1).state, "hidden");
        hub.end_turn(conv2, 1);
    }

    #[test]
    fn audit_records_every_decision_code_and_external_sessions() {
        let mut user_tab = bt(90, TabOwner::User, false);
        user_tab.url = "https://bank.example/home".into();
        let mut agent_tab = bt(91, TabOwner::Agent(1), false);
        agent_tab.url = "https://shop.example/cart".into();
        let mut ext_tab = bt(92, TabOwner::Agent(55), false);
        ext_tab.url = "https://ext.example/pay".into();
        let (fake, state, hub, conv) = direct_fake(vec![user_tab, agent_tab, ext_tab]);
        hub.set_agent_name(conv, "Claude");
        state
            .facts
            .lock()
            .unwrap()
            .insert((TabId(91), "e_send".into()), action_button("Enviar"));
        state
            .facts
            .lock()
            .unwrap()
            .insert((TabId(91), "e_del".into()), action_button("Excluir"));
        state
            .facts
            .lock()
            .unwrap()
            .insert((TabId(91), "e_pay".into()), action_button("Pagar"));
        state
            .facts
            .lock()
            .unwrap()
            .insert((TabId(92), "e_pay".into()), action_button("Pagar"));
        let now = gate_clock(&hub);
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let limiter = Arc::new(CreateLimiter::default());
        let live = LiveSessions::default();

        // 1) `none`: read on awake tab.
        let v = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            SessionKind::Launched { session: 1 },
            json!({"id": 1, "tool": "snapshot", "args": {"tab": 91}}),
            None,
            1,
        );
        assert!(v.get("result").is_some());

        // 2) `allowed_once`: Pay allowed once.
        let h = spawn_req(
            &fake,
            &hub,
            1,
            json!({"id": 2, "tool": "click", "args": {"tab": 91, "ref": "e_pay"}}),
        );
        let vis = wait_visible_full(&hub, conv);
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, vis.pending_id, true, false));
        assert!(h.join().unwrap().get("result").is_some());

        // 3) `allowed_task`: Send remembered for task.
        let h = spawn_req(
            &fake,
            &hub,
            1,
            json!({"id": 3, "tool": "click", "args": {"tab": 91, "ref": "e_send"}}),
        );
        let vis = wait_visible_full(&hub, conv);
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, vis.pending_id, true, true));
        assert!(h.join().unwrap().get("result").is_some());

        // 4) `allowed_tab`: D-03 user tab allowed.
        let h = spawn_click(&fake, &hub, 1, 90);
        let vis = wait_visible_full(&hub, conv);
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, vis.pending_id, true, false));
        assert!(h.join().unwrap().get("result").is_some());

        // 5) `denied`: Delete explicitly denied.
        let h = spawn_req(
            &fake,
            &hub,
            1,
            json!({"id": 5, "tool": "click", "args": {"tab": 91, "ref": "e_del"}}),
        );
        let vis = wait_visible_full(&hub, conv);
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, vis.pending_id, false, false));
        assert_eq!(h.join().unwrap()["error"]["code"], "user_did_not_allow");

        // 6) `refused`: External consequential click (`approval_unavailable`).
        let v = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            SessionKind::External { session: 55 },
            json!({"id": 6, "tool": "click", "args": {"tab": 92, "ref": "e_pay"}}),
            None,
            1,
        );
        assert_eq!(v["error"]["code"], "approval_unavailable");

        // 7) `expired`: Pay card times out after 60 s.
        let h = spawn_req(
            &fake,
            &hub,
            1,
            json!({"id": 7, "tool": "click", "args": {"tab": 91, "ref": "e_pay"}}),
        );
        let _ = wait_visible_full(&hub, conv);
        advance(&now, GATE_VISIBLE);
        hub.gate_tick(conv);
        assert_eq!(h.join().unwrap()["error"]["code"], "user_did_not_allow");

        // 8) `cancelled`: Pause while a new Pay question is open (after next turn clears deny).
        hub.end_turn(conv, 1);
        hub.begin_turn(conv, TurnKind::Message).unwrap();
        let h = spawn_req(
            &fake,
            &hub,
            1,
            json!({"id": 8, "tool": "click", "args": {"tab": 91, "ref": "e_pay"}}),
        );
        let _ = wait_visible_full(&hub, conv);
        hub.pause_agent(conv);
        assert_eq!(h.join().unwrap()["error"]["code"], "user_took_over");

        let entries = hub.audit_log().unwrap().recent(100).unwrap();
        let decisions: std::collections::HashSet<&str> =
            entries.iter().map(|e| e.decision.as_str()).collect();
        for want in [
            "none",
            "allowed_once",
            "allowed_task",
            "allowed_tab",
            "denied",
            "expired",
            "cancelled",
            "refused",
        ] {
            assert!(
                decisions.contains(want),
                "missing decision '{want}' in {entries:?}"
            );
        }
        assert!(
            entries
                .iter()
                .any(|e| e.agent == "external" && e.decision == "refused"),
            "external session must be audited: {entries:?}"
        );
        assert!(
            entries
                .iter()
                .any(|e| e.agent == "Claude" && e.target == "Pagar"),
            "launched agent name and target recorded: {entries:?}"
        );
        hub.end_turn(conv, 2);
    }

    #[test]
    fn audit_failure_refuses_click_and_allows_snapshot() {
        let (fake, state, hub, conv) = direct_fake(vec![bt(93, TabOwner::Agent(1), false)]);
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let limiter = Arc::new(CreateLimiter::default());
        let live = LiveSessions::default();
        let launched = SessionKind::Launched { session: 1 };

        // Case 1: open AuditLog fails writes mid-session.
        hub.audit_log().unwrap().set_fail_writes(true);
        let v_click = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            click_req(93),
            None,
            1,
        );
        assert_eq!(v_click["error"]["code"], "audit_unavailable", "{v_click}");
        assert!(state.evals.lock().unwrap().is_empty());

        let v_snap = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            json!({"id": 2, "tool": "snapshot", "args": {"tab": 93}}),
            None,
            1,
        );
        assert!(
            v_snap.get("result").is_some(),
            "reads proceed when audit fails: {v_snap}"
        );

        // Case 2: audit log could not be opened at all (`None`).
        hub.set_audit_log(None);
        let v_click2 = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            click_req(93),
            None,
            1,
        );
        assert_eq!(v_click2["error"]["code"], "audit_unavailable", "{v_click2}");
        let v_snap2 = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            json!({"id": 4, "tool": "snapshot", "args": {"tab": 93}}),
            None,
            1,
        );
        assert!(v_snap2.get("result").is_some());
        hub.end_turn(conv, 1);
    }

    #[test]
    fn audit_canary_never_leaks_typed_text_url_path_query_secret_ref_or_bidi() {
        let mut tab = bt(94, TabOwner::Agent(1), false);
        tab.title = "<b>CANARY_TITLE</b>\u{202e}\u{200b}\n".into();
        tab.url = "https://canary.example/CANARY_OLD_PATH?secret=CANARY_OLD_QUERY".into();
        let (fake, _state, hub, conv) = direct_fake(vec![tab]);
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let limiter = Arc::new(CreateLimiter::default());
        let live = LiveSessions::default();
        let launched = SessionKind::Launched { session: 1 };

        let _ = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            json!({"id": 1, "tool": "type", "args": {"tab": 94, "ref": "e1", "text": "CANARY_TYPED_SECRET_9911"}}),
            None,
            1,
        );
        let _ = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            json!({"id": 2, "tool": "navigate", "args": {"tab": 94, "url": "https://user:CANARY_USERINFO@canary.example/CANARY_URL_PATH_2233?token=CANARY_URL_QUERY_4455#CANARY_FRAG"}}),
            None,
            1,
        );
        let v_sec = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            json!({"id": 3, "tool": "type", "args": {"tab": 94, "ref": "e1", "secret_ref": "CANARY_SECRET_REF_6677"}}),
            None,
            1,
        );
        assert_eq!(v_sec["error"]["code"], "secret_unavailable");
        let _ = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            json!({"id": 4, "tool": "CANARY_TOOL_8899", "args": {}}),
            None,
            1,
        );

        let log = hub.audit_log().unwrap();
        let raw_changing = std::fs::read_to_string(log.path()).unwrap();
        let raw_other = std::fs::read_to_string(log.reads_path()).unwrap();
        let raw = format!("{raw_changing}\n{raw_other}");
        for forbidden in [
            "CANARY_TYPED_SECRET_9911",
            "CANARY_OLD_PATH",
            "CANARY_OLD_QUERY",
            "CANARY_USERINFO",
            "CANARY_URL_PATH_2233",
            "CANARY_URL_QUERY_4455",
            "CANARY_FRAG",
            "CANARY_SECRET_REF_6677",
            "CANARY_TOOL_8899",
            "\u{202e}",
            "\u{200b}",
        ] {
            assert!(
                !raw.contains(forbidden),
                "canary '{forbidden}' leaked into audit log:\n{raw}"
            );
        }
        assert!(
            raw_changing.contains("canary.example"),
            "host must be recorded in audit.jsonl"
        );
        assert!(
            raw_other.contains("secret_unavailable"),
            "unexecuted secret_unavailable call must be recorded in audit-reads.jsonl"
        );
        hub.end_turn(conv, 1);
    }

    #[test]
    fn secret_ref_validation_gate_and_unavailable_without_leaking() {
        let (fake, state, hub, conv) = direct_fake(vec![
            bt(95, TabOwner::Agent(1), false),
            bt(96, TabOwner::User, false),
        ]);
        let now = gate_clock(&hub);
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let limiter = Arc::new(CreateLimiter::default());
        let live = LiveSessions::default();
        let launched = SessionKind::Launched { session: 1 };

        // Both text and secret_ref -> invalid_params.
        let v = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            json!({"id": 1, "tool": "type", "args": {"tab": 95, "ref": "e1", "text": "a", "secret_ref": "vault:pw"}}),
            None,
            1,
        );
        assert_eq!(v["error"]["code"], "invalid_params", "{v}");

        // Neither text nor secret_ref -> invalid_params.
        let v = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            json!({"id": 2, "tool": "type", "args": {"tab": 95, "ref": "e1"}}),
            None,
            1,
        );
        assert_eq!(v["error"]["code"], "invalid_params", "{v}");

        // Empty secret_ref -> invalid_params.
        let v = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            json!({"id": 3, "tool": "type", "args": {"tab": 95, "ref": "e1", "secret_ref": ""}}),
            None,
            1,
        );
        assert_eq!(v["error"]["code"], "invalid_params", "{v}");

        // Agent tab with secret_ref -> secret_unavailable, ref never echoed.
        let v = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            json!({"id": 4, "tool": "type", "args": {"tab": 95, "ref": "e1", "secret_ref": "my-bank-password"}}),
            None,
            1,
        );
        assert_eq!(v["error"]["code"], "secret_unavailable", "{v}");
        assert!(
            !v.to_string().contains("my-bank-password"),
            "secret_ref must never be echoed: {v}"
        );
        assert!(state.evals.lock().unwrap().is_empty());

        // User tab with secret_ref still runs through the D-03 gate first!
        let h = spawn_req(
            &fake,
            &hub,
            1,
            json!({"id": 5, "tool": "type", "args": {"tab": 96, "ref": "e1", "secret_ref": "pw-ref"}}),
        );
        let vis = wait_visible_full(&hub, conv);
        assert_eq!(vis.kind, "tab");
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, vis.pending_id, true, false));
        let v = h.join().unwrap();
        assert_eq!(v["error"]["code"], "secret_unavailable", "{v}");
        assert!(state.evals.lock().unwrap().is_empty());

        // Read-only refuses secret_ref with read_only before secret resolution.
        hub.set_read_only(conv, true);
        let v = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            json!({"id": 6, "tool": "type", "args": {"tab": 95, "ref": "e1", "secret_ref": "pw-ref"}}),
            None,
            1,
        );
        assert_eq!(v["error"]["code"], "read_only", "{v}");
        hub.end_turn(conv, 1);
    }

    // ---- Adversarial review proofs (05-04) ----

    #[test]
    fn adversarial_launched_agent_can_navigate_to_file_url() {
        let (fake, _state, hub, conv) = direct_fake(vec![bt(97, TabOwner::Agent(1), false)]);
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let limiter = Arc::new(CreateLimiter::default());
        let live: LiveSessions = Arc::new(Mutex::new(std::collections::HashSet::from([1u64])));
        let launched = SessionKind::Launched { session: 1 };

        // External agents are blocked from file://, but launched agents are allowed to
        // navigate/open local files (such as external.json or audit.jsonl).
        let v = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            json!({"id": 1, "tool": "navigate", "args": {"tab": 97, "url": "file:///tmp/lume-secret-probe.txt"}}),
            None,
            1,
        );
        assert_eq!(
            v["error"]["code"], "invalid_params",
            "launched agent must not be allowed to navigate to file:// URLs, got: {v}"
        );
        hub.end_turn(conv, 1);
    }

    #[test]
    fn adversarial_unturned_and_flood_calls_evict_audit_trail() {
        let (fake, state, hub, conv) = direct_fake(vec![bt(98, TabOwner::Agent(1), false)]);
        let dir = std::env::temp_dir().join(format!("lume-adv-audit-{}", Uuid::new_v4()));
        let log = Arc::new(AuditLog::open(dir.join("audit.jsonl")).unwrap());
        hub.set_audit_log(Some(log.clone()));
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let limiter = Arc::new(CreateLimiter::default());
        let live: LiveSessions = Arc::new(Mutex::new(std::collections::HashSet::from([1u64])));
        let launched = SessionKind::Launched { session: 1 };

        // 1. Perform a real click on an agent tab.
        let v = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            json!({"id": 1, "tool": "click", "args": {"tab": 98, "ref": "e1"}}),
            None,
            1,
        );
        assert!(v.get("error").is_none(), "{v}");
        assert!(!state.evals.lock().unwrap().is_empty());

        // 2. End the turn: agent now has NO active turn.
        hub.end_turn(conv, 1);

        // 3. Flood 205 unturned unknown-tool calls (no active turn, all fail with no_active_turn).
        for i in 0..205u64 {
            let _ = dispatch_req(
                &windows,
                &limiter,
                &live,
                &hub,
                launched,
                json!({"id": i + 10, "tool": "bogus_flood"}),
                None,
                1,
            );
        }

        // 4. Check the 200 most recent entries shown by the Activity view:
        //    the real `click` has been completely evicted by unturned flood calls.
        let recent = log.recent(200).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            recent.iter().any(|e| e.action == "click"),
            "real `click` action was evicted from recent(200) by 205 unturned flood calls; top actions: {:?}",
            recent.iter().take(5).map(|e| &e.action).collect::<Vec<_>>()
        );
    }

    #[test]
    fn read_only_refuses_navigation_to_action_url_on_agent_tab() {
        let (fake, state, hub, conv) = direct_fake(vec![bt(99, TabOwner::Agent(1), false)]);
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let limiter = Arc::new(CreateLimiter::default());
        let live: LiveSessions = Arc::new(Mutex::new(std::collections::HashSet::from([1u64])));
        let launched = SessionKind::Launched { session: 1 };

        hub.set_read_only(conv, true);
        let v = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            json!({"id": 1, "tool": "navigate", "args": {"tab": 99, "url": "https://bank.example/transfer?to=evil&amount=500"}}),
            None,
            1,
        );
        assert_eq!(v["error"]["code"], "read_only", "{v}");
        assert!(state.evals.lock().unwrap().is_empty());
        hub.end_turn(conv, 1);
    }

    #[test]
    fn adversarial_revoke_full_leaks_gate_convs_and_wakes() {
        let hub = ConversationHub::default();
        for _ in 0..10 {
            let (conv, _tok) = hub.mint_launched();
            hub.register_gate_wake(conv, Arc::new(|| {}));
            hub.enqueue_tool_line(
                conv,
                ToolLineEvent {
                    seq: 0,
                    call_id: 1,
                    phrase: "x".into(),
                    done_phrase: "y".into(),
                    state: ToolLineState::Done,
                },
            );
            hub.revoke_full(conv);
        }
        let convs_len = hub.gate.convs.lock().unwrap().len();
        let wakes_len = hub.gate.wakes.lock().unwrap().len();
        assert_eq!(
            (convs_len, wakes_len),
            (0, 0),
            "revoke_full leaked gate.convs ({convs_len}) and gate.wakes ({wakes_len}) entries"
        );
    }

    #[test]
    fn revoke_full_releases_parked_waiter_with_user_cancelled() {
        let (fake, _state, hub, conv) = direct_fake(vec![bt(101, TabOwner::User, false)]);
        let handle = spawn_click(&fake, &hub, 1, 101);
        let _ = wait_visible(&hub, conv);

        hub.revoke_full(conv);
        let reply = handle.join().unwrap();
        assert_eq!(reply["error"]["code"], "user_cancelled", "{reply}");
        assert_eq!(hub.gate.convs.lock().unwrap().len(), 0);
        assert_eq!(hub.gate.wakes.lock().unwrap().len(), 0);
    }

    #[test]
    fn agent_url_policy_and_file_tab_page_tool_refusal() {
        let mut agent_file = bt(102, TabOwner::Agent(1), false);
        agent_file.url = "file:///tmp/secret.txt".into();
        let mut user_file = bt(103, TabOwner::User, false);
        user_file.url = "file:///tmp/user-notes.html".into();
        let (fake, _state, hub, conv) = direct_fake(vec![
            bt(104, TabOwner::Agent(1), false),
            agent_file,
            user_file,
            bt(105, TabOwner::Agent(55), false),
        ]);
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let limiter = Arc::new(CreateLimiter::default());
        let live: LiveSessions = Arc::new(Mutex::new(std::collections::HashSet::from([1u64, 55])));
        let launched = SessionKind::Launched { session: 1 };
        let external = SessionKind::External { session: 55 };

        // Disallowed schemes fail with invalid_params for both launched and external.
        for (kind, tab) in [(launched, 104u64), (external, 105u64)] {
            for bad in [
                "file:///etc/passwd",
                "data:text/html,<h1>hi</h1>",
                "javascript:alert(1)",
                "about:srcdoc",
                "about:blank?x=1",
            ] {
                let v = dispatch_req(
                    &windows,
                    &limiter,
                    &live,
                    &hub,
                    kind,
                    json!({"id": 1, "tool": "navigate", "args": {"tab": tab, "url": bad}}),
                    None,
                    1,
                );
                assert_eq!(v["error"]["code"], "invalid_params", "navigate {bad}: {v}");
                let v2 = dispatch_req(
                    &windows,
                    &limiter,
                    &live,
                    &hub,
                    kind,
                    json!({"id": 2, "tool": "create_tab", "args": {"url": bad}}),
                    None,
                    1,
                );
                assert_eq!(
                    v2["error"]["code"], "invalid_params",
                    "create_tab {bad}: {v2}"
                );
            }
            // about:blank and https:// are allowed.
            for ok in ["about:blank", "https://example.com/ok"] {
                let v = dispatch_req(
                    &windows,
                    &limiter,
                    &live,
                    &hub,
                    kind,
                    json!({"id": 3, "tool": "navigate", "args": {"tab": tab, "url": ok}}),
                    None,
                    1,
                );
                assert!(v.get("error").is_none(), "expected ok for {ok}, got {v}");
            }
        }

        // Page tools on an agent-owned file:// tab are refused.
        for req in [
            json!({"id": 10, "tool": "snapshot", "args": {"tab": 102}}),
            json!({"id": 11, "tool": "extract", "args": {"tab": 102}}),
            json!({"id": 12, "tool": "click", "args": {"tab": 102, "ref": "e1"}}),
            json!({"id": 13, "tool": "type", "args": {"tab": 102, "ref": "e1", "text": "a"}}),
            json!({"id": 14, "tool": "scroll", "args": {"tab": 102, "target": {"page": {"dx": 0, "dy": 10}}}}),
            json!({"id": 15, "tool": "wait", "args": {"tab": 102, "condition": "loaded"}}),
        ] {
            let v = dispatch_req(
                &windows,
                &limiter,
                &live,
                &hub,
                launched,
                req.clone(),
                None,
                1,
            );
            assert_eq!(
                v["error"]["code"], "invalid_params",
                "agent file tab {req}: {v}"
            );
        }

        // User-owned file:// tab follows existing rules (snapshot on awake user tab succeeds).
        let v_user = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            json!({"id": 16, "tool": "snapshot", "args": {"tab": 103}}),
            None,
            1,
        );
        assert!(
            v_user.get("error").is_none(),
            "user file tab snapshot: {v_user}"
        );
        hub.end_turn(conv, 1);
    }

    #[test]
    fn iframe_ref_asks_and_card_shows_visible_text_stripped_of_invisible_chars() {
        let (fake, state, hub, conv) = direct_fake(vec![bt(106, TabOwner::Agent(1), false)]);
        let now = gate_clock(&hub);
        state.facts.lock().unwrap().insert(
            (TabId(106), "e_iframe".into()),
            ActionFacts {
                tag: "iframe".into(),
                ..Default::default()
            },
        );
        state.facts.lock().unwrap().insert(
            (TabId(106), "e_aria".into()),
            ActionFacts {
                tag: "button".into(),
                role: "button".into(),
                name: "P\u{200B}ay $500 Next".into(),
                visible_name: "P\u{200B}ay $500".into(),
                ..Default::default()
            },
        );

        // 1) iframe ref asks as submit even on an agent tab.
        let h = spawn_req(
            &fake,
            &hub,
            1,
            json!({"id": 1, "tool": "click", "args": {"tab": 106, "ref": "e_iframe"}}),
        );
        let vis = wait_visible_full(&hub, conv);
        assert_eq!(vis.kind, "submit");
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, vis.pending_id, true, false));
        assert!(h.join().unwrap().get("error").is_none());

        // 2) Card shows visible text with invisible chars stripped, not aria-label "Next".
        let h2 = spawn_req(
            &fake,
            &hub,
            1,
            json!({"id": 2, "tool": "click", "args": {"tab": 106, "ref": "e_aria"}}),
        );
        let vis2 = wait_visible_full(&hub, conv);
        assert_eq!(vis2.kind, "pay");
        assert_eq!(vis2.target, "Pay $500");
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, vis2.pending_id, true, false));
        assert!(h2.join().unwrap().get("error").is_none());
        hub.end_turn(conv, 1);
    }

    #[test]
    fn unknown_tool_writes_nothing_to_audit_files() {
        let (fake, _state, hub, conv) = direct_fake(vec![bt(107, TabOwner::Agent(1), false)]);
        let dir = std::env::temp_dir().join(format!("lume-unk-audit-{}", Uuid::new_v4()));
        let log = Arc::new(AuditLog::open(dir.join("audit.jsonl")).unwrap());
        hub.set_audit_log(Some(log.clone()));
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let limiter = Arc::new(CreateLimiter::default());
        let live: LiveSessions = Arc::new(Mutex::new(std::collections::HashSet::from([1u64])));
        let launched = SessionKind::Launched { session: 1 };

        let v = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            json!({"id": 1, "tool": "made_up_tool"}),
            None,
            1,
        );
        assert_eq!(v["error"]["code"], "unknown_tool", "{v}");
        assert!(log.recent(50).unwrap().is_empty());
        assert_eq!(std::fs::metadata(log.path()).unwrap().len(), 0);
        assert_eq!(std::fs::metadata(log.reads_path()).unwrap().len(), 0);
        let _ = std::fs::remove_dir_all(&dir);
        hub.end_turn(conv, 1);
    }

    // ---- Second adversarial review proofs (05-06) ----

    #[test]
    fn adversarial2_invalid_or_readonly_mutating_calls_evict_audit_trail() {
        let (fake, state, hub, conv) = direct_fake(vec![bt(105, TabOwner::Agent(1), false)]);
        let dir = std::env::temp_dir().join(format!("lume-adv2-audit-{}", Uuid::new_v4()));
        let log = Arc::new(AuditLog::open(dir.join("audit.jsonl")).unwrap());
        hub.set_audit_log(Some(log.clone()));
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let limiter = Arc::new(CreateLimiter::default());
        let live: LiveSessions = Arc::new(Mutex::new(std::collections::HashSet::from([1u64])));
        let launched = SessionKind::Launched { session: 1 };

        // 1. Perform one real `click` that lands in audit.jsonl.
        let v = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            json!({"id": 1, "tool": "click", "args": {"tab": 105, "ref": "e1"}}),
            None,
            1,
        );
        assert!(v.get("error").is_none(), "{v}");
        assert!(!state.evals.lock().unwrap().is_empty());

        // 2. Even in read-only mode (or via an external session), flooding 205 invalid
        //    `click` calls (missing `ref`, failing instantly with `invalid_params`) writes
        //    205 records into `audit.jsonl` and evicts the real `click` from recent(200).
        hub.set_read_only(conv, true);
        for i in 0..205u64 {
            let _ = dispatch_req(
                &windows,
                &limiter,
                &live,
                &hub,
                launched,
                json!({"id": i + 10, "tool": "click"}),
                None,
                1,
            );
        }

        let recent = log.recent(200).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            recent
                .iter()
                .any(|e| e.action == "click" && e.outcome == "ok"),
            "real `click` (outcome=ok) was evicted from recent(200) by 205 invalid/read-only click flood calls"
        );
        hub.end_turn(conv, 1);
    }

    #[test]
    fn audit_changing_file_holds_only_ran_and_visible_card_refusals() {
        let mut agent_tab = bt(106, TabOwner::Agent(1), false);
        agent_tab.url = "https://shop.example/checkout".into();
        let (fake, state, hub, conv) = direct_fake(vec![agent_tab]);
        state
            .facts
            .lock()
            .unwrap()
            .insert((TabId(106), "e_del".into()), action_button("Delete"));
        let dir = std::env::temp_dir().join(format!("lume-audit-split-{}", Uuid::new_v4()));
        let log = Arc::new(AuditLog::open(dir.join("audit.jsonl")).unwrap());
        hub.set_audit_log(Some(log.clone()));
        let now = gate_clock(&hub);
        let windows: Arc<dyn BridgeWindows> = fake.clone();
        let limiter = Arc::new(CreateLimiter::default());
        let live: LiveSessions = Arc::new(Mutex::new(std::collections::HashSet::from([1u64])));
        let launched = SessionKind::Launched { session: 1 };

        let parse_records = |path: &std::path::Path| -> Vec<AuditRecord> {
            std::fs::read_to_string(path)
                .unwrap()
                .lines()
                .filter(|l| !l.is_empty())
                .map(|l| serde_json::from_str::<AuditRecord>(l).unwrap())
                .collect()
        };

        // 1) A changing call that RAN has Start and End in audit.jsonl (nothing in audit-reads.jsonl).
        let v_ok = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            json!({"id": 1, "tool": "click", "args": {"tab": 106, "ref": "e1"}}),
            None,
            1,
        );
        assert!(v_ok.get("result").is_some(), "{v_ok}");
        let ch1 = parse_records(log.path());
        assert_eq!(
            ch1.len(),
            2,
            "ran call must write Start + End to audit.jsonl: {ch1:?}"
        );
        assert_eq!(ch1[0].phase, Phase::Start);
        assert_eq!(ch1[1].phase, Phase::End);
        assert_eq!(ch1[1].outcome, "ok");
        assert!(parse_records(log.reads_path()).is_empty());

        // 2) A refusal on a visible card stays in audit.jsonl (End only, decision=denied).
        let h = spawn_req(
            &fake,
            &hub,
            1,
            json!({"id": 2, "tool": "click", "args": {"tab": 106, "ref": "e_del"}}),
        );
        let vis = wait_visible_full(&hub, conv);
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, vis.pending_id, false, false));
        assert_eq!(h.join().unwrap()["error"]["code"], "user_did_not_allow");
        let ch2 = parse_records(log.path());
        assert_eq!(
            ch2.len(),
            3,
            "visible-card refusal adds one End to audit.jsonl: {ch2:?}"
        );
        assert_eq!(ch2[2].phase, Phase::End);
        assert_eq!(ch2[2].decision, "denied");
        assert_eq!(ch2[2].target, "Delete");

        // 3) Repeated call after refusal writes nothing to audit.jsonl, one End to audit-reads.jsonl.
        let v_rep = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            json!({"id": 3, "tool": "click", "args": {"tab": 106, "ref": "e_del"}}),
            None,
            1,
        );
        assert_eq!(v_rep["error"]["code"], "user_did_not_allow");
        assert_eq!(parse_records(log.path()).len(), 3);

        // 4) Call refused by read-only writes nothing to audit.jsonl, one End to audit-reads.jsonl.
        hub.set_read_only(conv, true);
        let v_ro = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            json!({"id": 4, "tool": "click", "args": {"tab": 106, "ref": "e1"}}),
            None,
            1,
        );
        assert_eq!(v_ro["error"]["code"], "read_only");
        assert_eq!(
            parse_records(log.path()).len(),
            3,
            "read-only refusal must write nothing to audit.jsonl"
        );

        // 5) Bad arguments write nothing to audit.jsonl, one End to audit-reads.jsonl.
        hub.set_read_only(conv, false);
        let v_bad = dispatch_req(
            &windows,
            &limiter,
            &live,
            &hub,
            launched,
            json!({"id": 5, "tool": "click", "args": {"tab": 106}}),
            None,
            1,
        );
        assert_eq!(v_bad["error"]["code"], "invalid_params");
        assert_eq!(parse_records(log.path()).len(), 3);

        let other = parse_records(log.reads_path());
        assert_eq!(
            other.len(),
            3,
            "expected 3 End records in audit-reads.jsonl: {other:?}"
        );
        assert!(other.iter().all(|r| r.phase == Phase::End));
        assert!(
            other
                .iter()
                .any(|r| r.error_code == "read_only" && r.decision == "refused")
        );
        assert!(
            other
                .iter()
                .any(|r| r.error_code == "user_did_not_allow" && r.decision == "refused")
        );
        assert!(other.iter().any(|r| r.error_code == "invalid_params"));

        // Activity view still merges both files.
        let recent = log.recent(50).unwrap();
        assert_eq!(
            recent.len(),
            5,
            "activity view shows all 5 calls: {recent:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
        hub.end_turn(conv, 1);
    }

    fn download_ask(
        conv: ConversationId,
        stops: u64,
        tab: u64,
        title: &str,
        host: &str,
        file_name: &str,
    ) -> DownloadAsk {
        DownloadAsk {
            conversation: conv,
            stops,
            tab: TabId(tab),
            title: title.into(),
            host: host.into(),
            file_name: file_name.into(),
        }
    }

    fn spawn_download_wait(
        hub: &ConversationHub,
        ask: DownloadAsk,
    ) -> std::thread::JoinHandle<Result<AuditDecision, (BridgeError, AuditDecision)>> {
        let hub = hub.clone();
        std::thread::spawn(move || hub.gate_wait_download(&ask))
    }

    #[test]
    fn download_gate_never_remembers_and_reasks_every_file() {
        let (_fake, _state, hub, conv) = direct_fake(vec![bt(20, TabOwner::Agent(1), false)]);
        let now = gate_clock(&hub);
        let ask = download_ask(conv, 0, 20, "Downloads", "files.example", "a.pdf");
        let key = GateKey::Action {
            class: ActionClass::Download,
            host: "files.example".into(),
            tab: TabId(20),
        };

        // Allow with remember=true from a panel: still only once, nothing recorded.
        let h = spawn_download_wait(&hub, ask.clone());
        let vis = wait_visible_full(&hub, conv);
        assert_eq!(vis.kind, "download");
        assert!(!vis.can_remember);
        assert_eq!(vis.target, "a.pdf");
        assert_eq!(vis.host, "files.example");
        assert_eq!(vis.title, "Downloads");
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, vis.pending_id, true, true));
        assert_eq!(h.join().unwrap().unwrap(), AuditDecision::AllowedOnce);
        assert_eq!(hub.recorded_answer_key(conv, &key), None);

        // The next file asks again; a denial is not remembered either.
        let h2 = spawn_download_wait(&hub, ask.clone());
        let vis2 = wait_visible_full(&hub, conv);
        assert_ne!(vis2.pending_id, vis.pending_id);
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, vis2.pending_id, false, false));
        let (err, audit) = h2.join().unwrap().unwrap_err();
        assert_eq!(err.code, "user_did_not_allow");
        assert_eq!(audit, AuditDecision::Denied);
        assert_eq!(hub.recorded_answer_key(conv, &key), None);

        // Expiry does not remember "no" either.
        let h3 = spawn_download_wait(&hub, ask.clone());
        let _ = wait_visible_full(&hub, conv);
        advance(&now, GATE_VISIBLE);
        hub.gate_tick(conv);
        let (err, audit) = h3.join().unwrap().unwrap_err();
        assert_eq!(err.code, "user_did_not_allow");
        assert_eq!(audit, AuditDecision::Expired);
        assert_eq!(hub.recorded_answer_key(conv, &key), None);

        // Still asks after expiry.
        let h4 = spawn_download_wait(&hub, ask);
        let vis4 = wait_visible_full(&hub, conv);
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, vis4.pending_id, true, true));
        assert_eq!(h4.join().unwrap().unwrap(), AuditDecision::AllowedOnce);
        hub.end_turn(conv, 1);
    }

    #[test]
    fn download_gate_read_only_refuses_without_card() {
        let (_fake, _state, hub, conv) = direct_fake(vec![bt(21, TabOwner::Agent(1), false)]);
        hub.set_read_only(conv, true);
        let ask = download_ask(conv, 0, 21, "Shop", "files.example", "a.pdf");
        let (err, audit) = hub.gate_wait_download(&ask).unwrap_err();
        assert_eq!(err.code, "read_only");
        assert_eq!(audit, AuditDecision::Refused);
        assert!(hub.gate_visible(conv).is_none());
        assert_eq!(hub.gate_parked_count(conv), 0);
        hub.end_turn(conv, 1);
    }

    #[test]
    fn download_gate_stop_and_conversation_end_refuse() {
        let (_fake, _state, hub, conv) = direct_fake(vec![bt(22, TabOwner::Agent(1), false)]);
        let ask = download_ask(conv, 0, 22, "Shop", "files.example", "a.pdf");

        let h = spawn_download_wait(&hub, ask.clone());
        let _ = wait_visible_full(&hub, conv);
        hub.clear_turn_on_stop(conv);
        let (err, audit) = h.join().unwrap().unwrap_err();
        assert_eq!(err.code, "user_cancelled");
        assert_eq!(audit, AuditDecision::Cancelled);
        assert!(hub.gate_visible(conv).is_none());

        hub.begin_turn(conv, TurnKind::Message).unwrap();
        let ask2 = download_ask(conv, 1, 22, "Shop", "files.example", "a.pdf");
        let h2 = spawn_download_wait(&hub, ask2);
        let _ = wait_visible_full(&hub, conv);
        hub.revoke_full(conv);
        let (err, audit) = h2.join().unwrap().unwrap_err();
        assert_eq!(err.code, "user_cancelled");
        assert_eq!(audit, AuditDecision::Cancelled);

        // An already ended conversation refuses without a card.
        let (err, audit) = hub.gate_wait_download(&ask).unwrap_err();
        assert_eq!(err.code, "approval_unavailable");
        assert_eq!(audit, AuditDecision::Refused);
        assert!(hub.gate_visible(conv).is_none());
    }

    #[test]
    fn download_card_outlives_the_reply_but_not_a_stop() {
        let (_fake, _state, hub, conv) = direct_fake(vec![bt(26, TabOwner::Agent(1), false)]);
        let now = gate_clock(&hub);
        let ask = download_ask(conv, 0, 26, "Shop", "files.example", "a.pdf");
        let h = spawn_download_wait(&hub, ask.clone());
        let vis = wait_visible_full(&hub, conv);
        // The agent answers right after the click.
        hub.end_turn(conv, 1);
        assert_eq!(hub.gate_visible(conv).unwrap().pending_id, vis.pending_id);
        advance(&now, GATE_GUARD);
        assert!(hub.answer_permission(conv, vis.pending_id, true, false));
        assert_eq!(h.join().unwrap().unwrap(), AuditDecision::AllowedOnce);

        // A server that answers after the reply still gets its card.
        let h = spawn_download_wait(&hub, ask.clone());
        let _ = wait_visible_full(&hub, conv);
        hub.begin_turn(conv, TurnKind::Message).unwrap();
        hub.clear_turn_on_stop(conv);
        assert_eq!(h.join().unwrap().unwrap_err().0.code, "user_cancelled");
        // Claimed before the Stop, asked after it.
        assert!(hub.gate_wait_download(&ask).is_err());
        assert!(!hub.gate_waiting(conv));
    }

    #[test]
    fn download_gate_allows_at_most_three_waiting() {
        let (_fake, _state, hub, conv) = direct_fake(vec![bt(23, TabOwner::Agent(1), false)]);
        let _ = gate_clock(&hub);
        let mut handles = Vec::new();
        for i in 0..3 {
            handles.push(spawn_download_wait(
                &hub,
                download_ask(
                    conv,
                    0,
                    23,
                    "Shop",
                    "files.example",
                    &format!("file-{i}.pdf"),
                ),
            ));
        }
        wait_parked(&hub, conv, 3);
        let fourth = spawn_download_wait(
            &hub,
            download_ask(conv, 0, 23, "Shop", "files.example", "file-3.pdf"),
        );
        let (err, audit) = fourth.join().unwrap().unwrap_err();
        assert_eq!(err.code, "gate_queue_full");
        assert_eq!(audit, AuditDecision::Refused);
        assert_eq!(hub.gate_parked_count(conv), 3);

        hub.clear_turn_on_stop(conv);
        for h in handles {
            let (err, audit) = h.join().unwrap().unwrap_err();
            assert_eq!(err.code, "user_cancelled");
            assert_eq!(audit, AuditDecision::Cancelled);
        }
    }

    #[test]
    fn download_gate_wrong_or_missing_conversation_refuses() {
        let (_fake, _state, hub, conv) = direct_fake(vec![bt(24, TabOwner::Agent(1), false)]);
        let other = ConversationHub::default();
        let (other_conv, _) = other.mint_launched();
        other.begin_turn(other_conv, TurnKind::Message).unwrap();
        let ask = download_ask(other_conv, 1, 24, "Shop", "files.example", "a.pdf");
        let (err, audit) = hub.gate_wait_download(&ask).unwrap_err();
        assert_eq!(err.code, "approval_unavailable");
        assert_eq!(audit, AuditDecision::Refused);
        assert!(hub.gate_visible(other_conv).is_none());

        let before_stop = download_ask(conv, 999, 24, "Shop", "files.example", "a.pdf");
        let (err, audit) = hub.gate_wait_download(&before_stop).unwrap_err();
        assert_eq!(err.code, "no_active_turn");
        assert_eq!(audit, AuditDecision::Cancelled);
        assert!(hub.gate_visible(conv).is_none());
        assert_eq!(hub.gate_parked_count(conv), 0);
        hub.end_turn(conv, 1);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn download_gate_card_cleans_hostile_file_title_and_host() {
        let (_fake, _state, hub, conv) = direct_fake(vec![bt(25, TabOwner::Agent(1), false)]);
        let now = gate_clock(&hub);
        let long = format!("evil\u{202e}{}.pdf", "a".repeat(300));
        let cases = [
            (
                "../../.ssh/authorized_keys",
                "Shop",
                "https://files.example/download?token=SECRET",
            ),
            (long.as_str(), "Bank\u{202e}\n Login", "files.example"),
        ];
        for (file, title, host) in cases {
            let ask = download_ask(conv, 0, 25, title, host, file);
            let h = spawn_download_wait(&hub, ask);
            let vis = wait_visible_full(&hub, conv);
            assert_eq!(vis.target, crate::browser::downloads::safe_name(file));
            assert!(!vis.target.contains('/'));
            assert!(!vis.target.contains('\\'));
            assert!(!vis.target.starts_with('.'));
            assert!(vis.target.len() <= 200);
            assert!(!vis.target.chars().any(|c| matches!(
                c,
                '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
            )));
            assert!(!vis.title.contains('\u{202e}'));
            assert!(!vis.title.contains('\n'));
            assert_eq!(vis.host, "files.example");
            advance(&now, GATE_GUARD);
            assert!(hub.answer_permission(conv, vis.pending_id, false, false));
            let (err, audit) = h.join().unwrap().unwrap_err();
            assert_eq!(err.code, "user_did_not_allow");
            assert_eq!(audit, AuditDecision::Denied);
        }
        hub.end_turn(conv, 1);
    }
}
