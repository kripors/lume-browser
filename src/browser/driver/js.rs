//! WKWebView backend for `PageDriver`.
//!
//! Threading (Q1 spike): `snapshot`/`evaluate` may be called from any
//! thread. The command is queued to the window; `BrowserWindow::poll`
//! drains it on the tao main thread, wakes sleeping tabs (D-14), and
//! calls `evaluate_script_with_callback` there. The wry callback only
//! sends its JSON string over the reply channel — it never touches wry.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use tao::window::Window;

use super::super::tabs::TabId;
use super::{
    ActionFacts, ClickOutcome, DriverError, ExtractLimits, Extracted, FillOutcome,
    NAV_TIMEOUT_DEFAULT, NavOutcome, OPENED_TAB_HINT, PageDriver, RETRY_HINT_WINDOW,
    RETRY_TRUSTED_HINT, RefId, ScrollOutcome, ScrollTarget, Snapshot, WAIT_POLL_INTERVAL,
    WaitCondition, clamp_extract_limit, clamp_wait_timeout, decode_action_facts, decode_envelope,
    decode_extract, decode_snapshot, navigation_url_allowed, strip_fragment,
};

/// Document-start prelude. On macOS this runs ONLY in the dedicated
/// named WKContentWorld (`lume-page-driver`, installed in window.rs);
/// elsewhere it is the wry page-world init script, frozen and
/// closure-state (see prelude.js header).
pub const PRELUDE_JS: &str = include_str!("prelude.js");

/// Name of the isolated content world the driver prelude runs in on
/// macOS. Page scripts live in the page world and cannot read or
/// overwrite anything in this world.
pub const CONTENT_WORLD_NAME: &str = "lume-page-driver";

/// Minimal page-world recorder (macOS): the isolated world cannot
/// observe the page world's `attachShadow` calls, so closed-root hosts
/// are flagged in the shared DOM with one attribute. This is an
/// untrusted hint: it can only add bounded `unseen` entries. Open-root
/// hosts get `data-lume-shadow-host` so the isolated prelude can
/// attach its secret-field observer to the new root in time (a reveal
/// toggle inside a not-yet-observed shadow root would otherwise leak).
pub const RECORDER_JS: &str = r#"(()=>{try{const o=Element.prototype.attachShadow;if(o&&!o.__lume_rec){const w=function(init){const r=o.call(this,init);try{if(init&&init.mode==='closed'){this.setAttribute('data-lume-closed-shadow','');}else{this.setAttribute('data-lume-shadow-host','');}}catch(e){}return r;};w.__lume_rec=true;Element.prototype.attachShadow=w;}}catch(e){}})()"#;

/// Per-call deadline for the main-thread reply (T-02-03).
pub const DRIVER_TIMEOUT: Duration = Duration::from_secs(10);

/// Host-side navigation action carried on the driver queue (TOOL-04):
/// executed on the tao main thread by window.rs, never via page JS.
#[derive(Clone)]
pub enum NavAction {
    Load(String),
    /// Same-document fragment change: executed as a page-side
    /// `location.href` assignment on the main thread. `load_url` for a
    /// fragment-only change starts a load that never emits Finished and
    /// wedges the tab in `loading`, starving position polls (observed live).
    LoadSameDoc(String),
    Back,
    Forward,
}

/// Host-side trusted post (Task 2): executed on the tao main thread by
/// window.rs, which re-checks the active-tab gate immediately
/// before delivering NSEvents to the page webview.
#[derive(Clone)]
pub enum TrustedPost {
    Click {
        client_x: f64,
        client_y: f64,
    },
    Type {
        text: String,
        allow_newline: bool,
    },
    /// Backspace key event: clears the selection made by focusTrusted
    /// when the requested trusted fill value is empty (typing "" would
    /// be a no-op and read back the old text).
    Backspace,
    /// Hand keyboard first responder back to its prior owner after trusted
    /// fill read-back completes, if the page webview still holds it.
    RestoreResponder,
}

/// Pure trusted-fill post decision: empty effective text posts a
/// Backspace (after select-all), anything else posts typed text.
pub fn trusted_fill_post(effective: &str, allow_newline: bool) -> TrustedPost {
    if effective.is_empty() {
        TrustedPost::Backspace
    } else {
        TrustedPost::Type {
            text: effective.to_string(),
            allow_newline,
        }
    }
}

/// Pure trusted-click select refusal: refuse when the hit element is a
/// `<select>` OR is inside one (native popup tracking risk).
pub fn trusted_click_select_refused(tag: &str, in_select: bool) -> bool {
    tag == "select" || in_select
}

/// Bridge stamp on every bridge-originated DriverCommand (Plan 02
/// checks generation / no_wake at drain execution time). None for
/// harness/debug commands, which behave exactly as before.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BridgeCtx {
    pub generation: u64,
    /// Active turn generation stamped by ctx_for (0 for External).
    pub turn: u64,
    pub no_wake: bool,
    pub session: u64,
    pub access: BridgeAccess,
    /// External sessions reach only tabs they own (D-10, D-11).
    pub external: bool,
    /// D-03 answer epoch for (conversation, tab) at gate release;
    /// 0 = ungated. Re-checked at drain time in window.rs.
    pub gate_epoch: u64,
    /// True for changing/create/close commands that read-only mode refuses.
    pub mutating: bool,
    /// Monotonic pause epoch (S-09): incremented on every pause so queued
    /// mutating commands are refused at drain even if the user resumed first.
    pub pause_epoch: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BridgeAccess {
    PageOps,
    Close,
}

/// Host-side tab operations: executed on the main thread by
/// window.rs. `OpenBackground`/`CloseTab` are the release bridge path
/// (ungated); `Open`/`Activate`/`SetZoom` are debug-harness only and
/// stay cfg-gated on the variants.
#[derive(Debug, Clone)]
pub enum TabCmd {
    OpenBackground {
        owner_session: u64,
        url: Option<String>,
    },
    CloseTab {
        tab: TabId,
    },
    #[cfg(debug_assertions)]
    Open,
    #[cfg(debug_assertions)]
    Activate(TabId),
    /// Debug-harness zoom (percent) for Q6 calibration.
    #[cfg(debug_assertions)]
    SetZoom(f64),
}

pub struct DriverCommand {
    pub tab: TabId,
    pub script: String,
    /// When set, window.rs performs this tab operation instead of
    /// evaluating `script` (which is then empty).
    pub tab_cmd: Option<TabCmd>,
    /// When set, window.rs performs this trusted post instead of
    /// evaluating `script` (which is then empty).
    pub trusted: Option<TrustedPost>,
    /// When set, window.rs performs this navigation instead of evaluating
    /// `script` (which is then empty).
    pub nav: Option<NavAction>,
    /// Debug harness only: evaluate in the PAGE world instead of the
    /// isolated driver world (page-side repro scripts). Always false
    /// for driver verbs; in release no sender sets it.
    pub page_world: bool,
    /// Bridge stamp (Plan 01 defines the shape; Plan 02 fills semantics).
    pub bridge_ctx: Option<BridgeCtx>,
    pub reply: mpsc::Sender<Result<String, DriverError>>,
    /// Caller deadline (enqueue time + DRIVER_TIMEOUT). A command drained
    /// after this instant must never be evaluated: the caller has already
    /// been told it timed out, so evaluating would fire its side effects
    /// (e.g. a click) after a reported failure.
    pub deadline: Instant,
    pub diag_id: u64,
    pub diag_queued_ms: u128,
}

/// Pure expiry decision, unit-tested below.
pub fn deadline_passed(deadline: Instant, now: Instant) -> bool {
    now >= deadline
}

/// Pure same-document completion decision (TOOL-04): given the document
/// position (`href\nstate`) before dispatch and after, return the observed
/// href when the position changed. For navigate (`requested = Some(url)`)
/// the new href must be that URL modulo fragment — a fragment-only move;
/// for history moves (`None`) any observed change counts. Unchanged
/// position never completes (no unobserved claims).
pub fn same_doc_href(before_pos: &str, now_pos: &str, requested: Option<&str>) -> Option<String> {
    if before_pos == now_pos {
        return None;
    }
    let href_now = now_pos.lines().next().unwrap_or("");
    let href_before = before_pos.lines().next().unwrap_or("");
    if href_now.is_empty() {
        return None;
    }
    // State-only change (same href) counts only for history moves.
    if requested.is_some() && href_now == href_before {
        return None;
    }
    if let Some(r) = requested
        && super::strip_fragment(href_now) != super::strip_fragment(r)
    {
        return None;
    }
    Some(href_now.to_string())
}

/// Per-tab host navigation state (TOOL-04): written by window.rs on the
/// main thread (load start / on_finished / fail), read by the driver
/// caller thread while it waits for completion. `finished_seq` only
/// advances on an observed Finished for the current `seq`.
#[derive(Clone, Default)]
pub struct NavShared {
    pub seq: u64,
    pub finished_seq: u64,
    pub finished: bool,
    pub failed: bool,
    pub url: String,
    /// URL the current seq was started for (driver- or page-initiated);
    /// dedupes the wry Started event for driver-initiated loads.
    pub started_url: String,
    pub can_back: bool,
    pub can_forward: bool,
}

/// State shared between every handle for one window (harness + window
/// `page_driver()`), so the sleep sweep sees real in-flight work (D-14).
#[derive(Default)]
pub struct DriverShared {
    generations: Mutex<HashMap<TabId, u64>>,
    ref_sets: Mutex<HashMap<TabId, Vec<RefId>>>,
    in_flight: Mutex<HashMap<TabId, usize>>,
    nav: Mutex<HashMap<TabId, NavShared>>,
    /// Window's active tab, synced by window.rs on the main thread at
    /// every command drain; caller-side trusted gate reads it, and the
    /// main thread re-checks the model itself before posting.
    active: Mutex<Option<TabId>>,
    /// When each tab's page last opened another tab.
    opened_tab: Mutex<HashMap<TabId, Instant>>,
    /// Per-session bridge generation cells (Plan 02 revocation): the
    /// map lock is taken only to fetch the cell; reads are lock-free
    /// atomic loads, so the drain never takes the bridge registry lock.
    bridge_gens: Mutex<HashMap<u64, Arc<std::sync::atomic::AtomicU64>>>,
    bridge_cancelled: Mutex<HashMap<u64, Arc<std::sync::atomic::AtomicBool>>>,
    /// Active turn per launched bridge session (0 = no active turn);
    /// queued commands stamped with another turn are refused at drain.
    bridge_turns: Mutex<HashMap<u64, Arc<std::sync::atomic::AtomicU64>>>,
    /// Read-only flag per launched bridge session (S-06); queued mutating
    /// commands are refused at drain time with `ReadOnly`.
    bridge_read_only: Mutex<HashMap<u64, Arc<std::sync::atomic::AtomicBool>>>,
    /// Pause epoch per launched bridge session (S-09); incremented on pause
    /// so queued mutating commands are refused even after Continue.
    bridge_pause_epochs: Mutex<HashMap<u64, Arc<std::sync::atomic::AtomicU64>>>,
}

impl DriverShared {
    /// Generation cell for a bridge session (created at 1 on first use).
    pub fn bridge_gen_cell(&self, session: u64) -> Arc<std::sync::atomic::AtomicU64> {
        self.bridge_gens
            .lock()
            .unwrap()
            .entry(session)
            .or_insert_with(|| Arc::new(std::sync::atomic::AtomicU64::new(1)))
            .clone()
    }

    pub fn bridge_generation(&self, session: u64) -> u64 {
        self.bridge_gen_cell(session)
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    fn bridge_cancelled_cell(&self, session: u64) -> Arc<std::sync::atomic::AtomicBool> {
        self.bridge_cancelled
            .lock()
            .unwrap()
            .entry(session)
            .or_insert_with(|| Arc::new(std::sync::atomic::AtomicBool::new(false)))
            .clone()
    }

    /// Revoke a bridge session: bump its generation and flip its
    /// cancellation token. Queued commands stamped with the old
    /// generation are refused at drain time and poll loops stop.
    pub fn revoke_bridge_session(&self, session: u64) {
        self.bridge_gen_cell(session)
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.bridge_cancelled_cell(session)
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn bridge_revoked(&self, session: u64, generation: u64) -> bool {
        self.bridge_cancelled_cell(session)
            .load(std::sync::atomic::Ordering::SeqCst)
            || self.bridge_generation(session) != generation
    }

    pub fn set_bridge_turn(&self, session: u64, turn: u64) {
        self.bridge_turn_cell(session)
            .store(turn, std::sync::atomic::Ordering::SeqCst);
    }

    fn bridge_turn_cell(&self, session: u64) -> Arc<std::sync::atomic::AtomicU64> {
        self.bridge_turns
            .lock()
            .unwrap()
            .entry(session)
            .or_insert_with(|| Arc::new(std::sync::atomic::AtomicU64::new(0)))
            .clone()
    }

    pub fn clear_bridge_turn(&self, session: u64) {
        self.bridge_turns.lock().unwrap().remove(&session);
    }

    pub fn bridge_turn(&self, session: u64) -> u64 {
        self.bridge_turn_cell(session)
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    fn bridge_read_only_cell(&self, session: u64) -> Arc<std::sync::atomic::AtomicBool> {
        self.bridge_read_only
            .lock()
            .unwrap()
            .entry(session)
            .or_insert_with(|| Arc::new(std::sync::atomic::AtomicBool::new(false)))
            .clone()
    }

    pub fn set_bridge_read_only(&self, session: u64, on: bool) {
        self.bridge_read_only_cell(session)
            .store(on, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn clear_bridge_read_only(&self, session: u64) {
        self.bridge_read_only.lock().unwrap().remove(&session);
    }

    pub fn bridge_read_only(&self, session: u64) -> bool {
        self.bridge_read_only_cell(session)
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    fn bridge_pause_epoch_cell(&self, session: u64) -> Arc<std::sync::atomic::AtomicU64> {
        self.bridge_pause_epochs
            .lock()
            .unwrap()
            .entry(session)
            .or_insert_with(|| Arc::new(std::sync::atomic::AtomicU64::new(0)))
            .clone()
    }

    pub fn set_bridge_pause_epoch(&self, session: u64, epoch: u64) {
        self.bridge_pause_epoch_cell(session)
            .store(epoch, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn clear_bridge_pause_epoch(&self, session: u64) {
        self.bridge_pause_epochs.lock().unwrap().remove(&session);
    }

    pub fn bridge_pause_epoch(&self, session: u64) -> u64 {
        self.bridge_pause_epoch_cell(session)
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Drain-time refusal for a stamped bridge command, if any.
    pub fn bridge_refusal(&self, ctx: &BridgeCtx) -> Option<DriverError> {
        if self.bridge_revoked(ctx.session, ctx.generation) {
            Some(DriverError::Revoked)
        } else if !ctx.external && self.bridge_turn(ctx.session) != ctx.turn {
            Some(DriverError::NoActiveTurn)
        } else if !ctx.external && ctx.mutating && self.bridge_read_only(ctx.session) {
            Some(DriverError::ReadOnly)
        } else if !ctx.external
            && ctx.mutating
            && self.bridge_pause_epoch(ctx.session) != ctx.pause_epoch
        {
            Some(DriverError::UserTookOver)
        } else {
            None
        }
    }

    pub fn note_active(&self, tab: Option<TabId>) {
        *self.active.lock().unwrap() = tab;
    }
    pub fn active(&self) -> Option<TabId> {
        *self.active.lock().unwrap()
    }
    pub fn note_opened_tab(&self, opener: TabId) {
        self.opened_tab
            .lock()
            .unwrap()
            .insert(opener, Instant::now());
    }
    fn opened_tab_since(&self, opener: TabId, since: Instant) -> bool {
        let opened = self.opened_tab.lock().unwrap();
        opened.get(&opener).is_some_and(|t| *t >= since)
    }
    pub fn is_driven(&self, tab: TabId) -> bool {
        self.in_flight
            .lock()
            .unwrap()
            .get(&tab)
            .copied()
            .unwrap_or(0)
            > 0
    }
    pub fn nav_snapshot(&self, tab: TabId) -> NavShared {
        self.nav
            .lock()
            .unwrap()
            .get(&tab)
            .cloned()
            .unwrap_or_default()
    }
    /// A new load (driver nav, address bar, reload, back/forward) began.
    pub fn note_nav_started(&self, tab: TabId, url: &str) {
        let mut m = self.nav.lock().unwrap();
        let e = m.entry(tab).or_default();
        e.seq += 1;
        e.finished = false;
        e.failed = false;
        e.started_url = url.to_string();
        if !url.is_empty() {
            e.url = url.to_string();
        }
    }
    /// wry PageLoadEvent::Started observed. Page-initiated navigations
    /// (link click, `location` assignment) never pass through
    /// `note_nav_started`, so without this reset `wait(Loaded)` reports
    /// the outgoing document as loaded. Driver-initiated loads dedupe
    /// by URL (already started by `note_nav_started`). The error
    /// document's Started (`about:blank` after a failure) must never
    /// clear `failed`.
    pub fn note_page_started(&self, tab: TabId, url: &str) {
        let mut m = self.nav.lock().unwrap();
        let e = m.entry(tab).or_default();
        let is_error_doc = url.is_empty() || url == "about:blank";
        if e.failed && is_error_doc {
            return;
        }
        if e.seq > 0 && e.started_url == url && !e.finished && !is_error_doc {
            return; // driver-initiated load already recorded
        }
        if e.seq == 0 && is_error_doc {
            return; // initial new-tab document; no navigation to reset
        }
        e.seq += 1;
        e.finished = false;
        e.failed = false;
        e.started_url = url.to_string();
        if !url.is_empty() {
            e.url = url.to_string();
        }
    }
    /// wry PageLoadEvent::Finished observed for the current seq.
    /// A failed seq stays failed: the error document's own Finished must
    /// never clear `failed` or report success — only the next
    /// `note_nav_started` (a real navigation) resets the state.
    pub fn note_finished(&self, tab: TabId, url: &str, can_back: bool, can_forward: bool) {
        let mut m = self.nav.lock().unwrap();
        let e = m.entry(tab).or_default();
        if e.failed {
            return;
        }
        e.finished = true;
        e.finished_seq = e.seq;
        if !url.is_empty() {
            e.url = url.to_string();
        }
        e.can_back = can_back;
        e.can_forward = can_forward;
    }
    /// The load failed before commit (window.rs fail()): completion will
    /// never be observed for this seq.
    pub fn note_load_failed(&self, tab: TabId) {
        let mut m = self.nav.lock().unwrap();
        let e = m.entry(tab).or_default();
        e.failed = true;
        e.finished = false;
    }
    /// Host Finished flag for wait(Loaded) (TOOL-05, Task 2). A failed
    /// load (error page showing) is never reported finished.
    pub fn host_finished(&self, tab: TabId) -> bool {
        let s = self.nav_snapshot(tab);
        s.finished && !s.failed
    }
    /// A same-document move completed (no Finished): record the observed
    /// URL and mark finished (the document IS loaded; only the URL
    /// moved) so later `wait(Loaded)` does not time out forever.
    pub fn note_same_doc_url(&self, tab: TabId, url: &str) {
        let mut m = self.nav.lock().unwrap();
        let e = m.entry(tab).or_default();
        if !url.is_empty() {
            e.url = url.to_string();
        }
        if !e.failed {
            e.finished = true;
            e.finished_seq = e.seq;
        }
    }
    /// Refresh history bounds from the live webview (window poll):
    /// same-document pushState/back moves emit no Finished, so bounds
    /// would otherwise go stale and back/forward could misjudge bounds.
    pub fn note_history_bounds(&self, tab: TabId, can_back: bool, can_forward: bool) {
        let mut m = self.nav.lock().unwrap();
        if let Some(e) = m.get_mut(&tab)
            && (e.can_back != can_back || e.can_forward != can_forward)
        {
            e.can_back = can_back;
            e.can_forward = can_forward;
        }
    }
    fn inc(&self, tab: TabId) {
        *self.in_flight.lock().unwrap().entry(tab).or_insert(0) += 1;
    }
    fn dec(&self, tab: TabId) {
        let mut m = self.in_flight.lock().unwrap();
        if let Some(n) = m.get_mut(&tab) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                m.remove(&tab);
            }
        }
    }
}

/// Pure trusted-gate decision (D-06/D-08; D-07 amended: no
/// Accessibility input anymore). Synthetic never consults visibility.
pub fn trusted_gate(trusted: bool, tab_visible_active: bool) -> Result<(), DriverError> {
    if !trusted {
        return Ok(());
    }
    if !tab_visible_active {
        return Err(DriverError::TabNotVisible);
    }
    Ok(())
}

pub fn blocks_sleep(in_flight: bool) -> bool {
    in_flight
}

/// Late revert check, run after `RETRY_HINT_WINDOW`: a page that
/// silently restores the pre-fill value (e.g. an `input` listener
/// clearing the field) must not leave a claimed `accepted:true`.
/// Only the exact pre-fill value counts as a revert — a page that
/// reformats to something else (input masks) is not an error here —
/// and refilling the value the field already held is never a revert.
pub fn check_late_revert(requested: &str, pre_fill: &str, late: &str) -> Result<(), DriverError> {
    if late.trim() == pre_fill.trim() && late.trim() != requested.trim() {
        return Err(DriverError::FillNotAccepted);
    }
    Ok(())
}

/// Host read-back verification for fill (TOOL-03): mismatch is a typed
/// `fill_not_accepted`, never a claimed success. A match without
/// acceptance evidence carries the advisory `retry_trusted` hint (D-06);
/// nothing is dispatched further.
pub fn check_fill_readback(
    expected: &str,
    readback: &str,
    evidence: bool,
) -> Result<FillOutcome, DriverError> {
    if readback.trim() != expected.trim() {
        return Err(DriverError::FillNotAccepted);
    }
    Ok(FillOutcome {
        accepted: true,
        hint: if evidence {
            None
        } else {
            Some(RETRY_TRUSTED_HINT.into())
        },
    })
}

struct InFlightGuard {
    shared: Arc<DriverShared>,
    tab: TabId,
}
impl InFlightGuard {
    /// The ONLY constructor: increments the in-flight count, so an
    /// outer guard held across waits/evidence windows genuinely blocks
    /// sleep (D-14) and cannot release someone else's hold on drop.
    fn new(shared: Arc<DriverShared>, tab: TabId) -> Self {
        shared.inc(tab);
        Self { shared, tab }
    }
}
impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.shared.dec(self.tab);
    }
}

/// Cloneable handle: command sender + window for redraw-waking the loop.
#[derive(Clone)]
pub struct JsPageDriver {
    tx: mpsc::Sender<DriverCommand>,
    window: Option<Arc<Window>>,
    shared: Arc<DriverShared>,
    bridge_ctx: Option<BridgeCtx>,
}

/// Restores first responder via a main-thread trusted post on every exit path
/// of `fill_checked` once a trusted Type/Backspace has been posted.
struct RestoreResponderGuard<'a> {
    driver: &'a JsPageDriver,
    tab: TabId,
}

impl<'a> RestoreResponderGuard<'a> {
    fn new(driver: &'a JsPageDriver, tab: TabId) -> Self {
        Self { driver, tab }
    }
}

impl Drop for RestoreResponderGuard<'_> {
    fn drop(&mut self) {
        self.driver.restore_trusted_responder(self.tab);
    }
}

impl JsPageDriver {
    #[allow(dead_code)] // convenience constructor; window uses with_shared
    pub fn new(tx: mpsc::Sender<DriverCommand>, window: Arc<Window>) -> Self {
        Self::with_shared(tx, window, Arc::new(DriverShared::default()))
    }

    pub fn with_shared(
        tx: mpsc::Sender<DriverCommand>,
        window: Arc<Window>,
        shared: Arc<DriverShared>,
    ) -> Self {
        Self {
            tx,
            window: Some(window),
            shared,
            bridge_ctx: None,
        }
    }

    #[cfg(test)]
    fn with_test_channel(tx: mpsc::Sender<DriverCommand>, shared: Arc<DriverShared>) -> Self {
        Self {
            tx,
            window: None,
            shared,
            bridge_ctx: None,
        }
    }

    fn wake_window(&self) {
        #[cfg(windows)]
        {
            crate::diag_tmp::log("WAKE_REQ wake_loop");
            crate::browser::window::wake_loop();
        }
        #[cfg(not(windows))]
        {
            crate::diag_tmp::log("WAKE_REQ request_redraw");
            if let Some(w) = &self.window {
                w.request_redraw();
            }
        }
    }

    /// Bridge-stamped clone: every command it sends carries `ctx`.
    pub fn with_bridge_ctx(mut self, ctx: BridgeCtx) -> Self {
        self.bridge_ctx = Some(ctx);
        self
    }

    pub fn bridge_ctx(&self) -> Option<BridgeCtx> {
        self.bridge_ctx
    }

    pub fn bridge_generation(&self, session: u64) -> u64 {
        self.shared.bridge_generation(session)
    }

    pub fn revoke_bridge_session(&self, session: u64) {
        self.shared.revoke_bridge_session(session);
    }

    pub fn shared(&self) -> Arc<DriverShared> {
        self.shared.clone()
    }

    /// Refuse to dispatch new page actions once this handle's bridge
    /// session has been revoked (generation bumped / token flipped).
    fn check_bridge_revoked(&self) -> Result<(), DriverError> {
        match self.bridge_ctx {
            Some(ctx) => match self.shared.bridge_refusal(&ctx) {
                Some(e) => Err(e),
                None => Ok(()),
            },
            _ => Ok(()),
        }
    }

    pub fn set_bridge_turn(&self, session: u64, turn: u64) {
        self.shared.set_bridge_turn(session, turn);
    }

    pub fn clear_bridge_turn(&self, session: u64) {
        self.shared.clear_bridge_turn(session);
    }

    pub fn set_bridge_read_only(&self, session: u64, on: bool) {
        self.shared.set_bridge_read_only(session, on);
    }

    pub fn clear_bridge_read_only(&self, session: u64) {
        self.shared.clear_bridge_read_only(session);
    }

    pub fn set_bridge_pause_epoch(&self, session: u64, epoch: u64) {
        self.shared.set_bridge_pause_epoch(session, epoch);
    }

    pub fn clear_bridge_pause_epoch(&self, session: u64) {
        self.shared.clear_bridge_pause_epoch(session);
    }

    /// Read-only element and form facts for S-05 classification.
    pub fn action_facts(&self, tab: TabId, r: &RefId) -> Result<ActionFacts, DriverError> {
        self.check_ref(tab, r)?;
        let call = format!("actionFacts({})", serde_json::to_string(&r.0).unwrap());
        let body = self.dispatch(tab, self.verb_script(call))?;
        decode_action_facts(&body)
    }

    /// Wake a sleeping tab through the existing driver path (`no_wake: false`)
    /// without mutating page state.
    pub fn wake(&self, tab: TabId) -> Result<(), DriverError> {
        let _guard = InFlightGuard::new(self.shared.clone(), tab);
        let _ = self.dispatch(tab, "true".into())?;
        Ok(())
    }

    /// Click with optional bound `ActionFacts` verification inside the same
    /// page call (S-05).
    pub fn click_checked(
        &self,
        tab: TabId,
        r: &RefId,
        trusted: bool,
        expected: Option<&ActionFacts>,
    ) -> Result<ClickOutcome, DriverError> {
        self.check_ref(tab, r)?;
        let ref_arg = serde_json::to_string(&r.0).unwrap();
        let exp_arg = expected.map(|f| serde_json::to_string(f).unwrap());
        if trusted {
            let _guard = InFlightGuard::new(self.shared.clone(), tab);
            // Gates in plan order; nothing is delivered on any failure.
            self.trusted_pre_gates(tab)?;
            let call = match &exp_arg {
                Some(exp) => format!("prepareTrusted({ref_arg}, {exp})"),
                None => format!("prepareTrusted({ref_arg})"),
            };
            let body = self.dispatch(tab, self.verb_script(call))?;
            let v = decode_envelope(&body)?;
            let cx = v.get("x").and_then(|x| x.as_f64()).unwrap_or(0.0);
            let cy = v.get("y").and_then(|x| x.as_f64()).unwrap_or(0.0);
            // A native <select> popup can enter a blocking tracking
            // loop inside mouseDown: refuse trusted clicks on it (or
            // inside it) and point the caller at fill instead.
            let in_select = v
                .get("in_select")
                .and_then(|x| x.as_bool())
                .unwrap_or(false);
            if trusted_click_select_refused(
                v.get("tag").and_then(|x| x.as_str()).unwrap_or(""),
                in_select,
            ) {
                return Err(DriverError::NotActionable {
                    reason: "trusted_click_select_use_fill",
                });
            }
            // Same evidence discipline as synthetic: arm a page-side
            // observer (which repeats the facts + hit check last before the
            // post), deliver, then require an observed mousedown/click at the
            // target (or a navigation) before claiming success.
            let href_before = self.top_href(tab, Duration::from_secs(3));
            let arm = match &exp_arg {
                Some(exp) => format!("armTrusted({ref_arg}, {exp})"),
                None => format!("armTrusted({ref_arg})"),
            };
            let arm_body = match self.dispatch(tab, self.verb_script(arm)) {
                Ok(b) => b,
                Err(e) => {
                    let _ = self.disarm_trusted(tab);
                    return Err(e);
                }
            };
            let arm_val = match decode_envelope(&arm_body) {
                Ok(v) => v,
                Err(e) => {
                    let _ = self.disarm_trusted(tab);
                    return Err(e);
                }
            };
            let cx = arm_val.get("x").and_then(|x| x.as_f64()).unwrap_or(cx);
            let cy = arm_val.get("y").and_then(|x| x.as_f64()).unwrap_or(cy);
            if let Err(e) = self.dispatch_trusted_post(
                tab,
                TrustedPost::Click {
                    client_x: cx,
                    client_y: cy,
                },
            ) {
                let blocked = self.disarm_trusted(tab);
                return Err(if blocked {
                    DriverError::ActionChanged
                } else {
                    e
                });
            }
            let deadline = Instant::now() + Duration::from_millis(600);
            let mut seen = false;
            loop {
                let (hit, done, blocked) = self.trusted_hit_status(tab);
                if blocked {
                    let _ = self.disarm_trusted(tab);
                    return Err(DriverError::ActionChanged);
                }
                // Stay armed until the click itself passed: a page may swap
                // the target between mousedown and click. A hit that is gone
                // again means the click already replaced the page.
                if done || (seen && !hit) {
                    break;
                }
                seen |= hit;
                if Instant::now() >= deadline {
                    // Mousedown only: the page removed the target, no click follows.
                    if seen {
                        break;
                    }
                    if self.disarm_trusted(tab) {
                        return Err(DriverError::ActionChanged);
                    }
                    if self.href_moved(tab, href_before) {
                        return Ok(ClickOutcome {
                            clicked: true,
                            hint: None,
                        });
                    }
                    return Err(DriverError::TrustedInputUnavailable);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            if self.disarm_trusted(tab) {
                return Err(DriverError::ActionChanged);
            }
            return Ok(ClickOutcome {
                clicked: true,
                hint: None,
            });
        }
        // Hold the D-14 sleep exemption across the evidence window too.
        let _guard = InFlightGuard::new(self.shared.clone(), tab);
        let href_before = self.top_href(tab, Duration::from_secs(3));
        let call = match &exp_arg {
            Some(exp) => format!("click({ref_arg}, {exp})"),
            None => format!("click({ref_arg})"),
        };
        let started = Instant::now();
        let body = self.dispatch(tab, self.verb_script(call))?;
        let mut outcome: ClickOutcome = self.decode_verb(&body)?;
        let evidence = self.wait_for_evidence(tab, href_before);
        if self.shared.opened_tab_since(tab, started) {
            outcome.hint = Some(OPENED_TAB_HINT.into());
        } else if !evidence && outcome.hint.is_none() {
            outcome.hint = Some(RETRY_TRUSTED_HINT.into());
        }
        Ok(outcome)
    }

    /// Fill with optional bound `ActionFacts` verification inside the same
    /// page call (S-05).
    pub fn fill_checked(
        &self,
        tab: TabId,
        r: &RefId,
        value: &str,
        trusted: bool,
        expected: Option<&ActionFacts>,
    ) -> Result<FillOutcome, DriverError> {
        self.check_ref(tab, r)?;
        let ref_arg = serde_json::to_string(&r.0).unwrap();
        let exp_arg = expected.map(|f| serde_json::to_string(f).unwrap());
        if trusted {
            let _guard = InFlightGuard::new(self.shared.clone(), tab);
            self.trusted_pre_gates(tab)?;
            let href_before = self.top_href(tab, Duration::from_secs(3));
            let call = match &exp_arg {
                Some(exp) => format!("focusTrusted({ref_arg}, {exp})"),
                None => format!("focusTrusted({ref_arg})"),
            };
            let body = self.dispatch(tab, self.verb_script(call)).map_err(|e| {
                tracing::warn!("trusted fill focusTrusted failed: {e:?}");
                e
            })?;
            let v = decode_envelope(&body)?;
            let multiline = v
                .get("multiline")
                .and_then(|x| x.as_bool())
                .unwrap_or(false);
            let pre_fill = v
                .get("preValue")
                .and_then(|x| x.as_str())
                .map(str::to_string);
            // Strip control chars (keeping \n and \t only in multiline fields).
            let effective = super::trusted::sanitize_trusted_text(value, multiline);
            // Empty request: typing "" is a no-op that would leave the
            // selected text in place; Backspace clears it instead.
            // Keep first responder on the page until read-back finishes so
            // async WebKit key handling never leaks into the chat composer.
            let restore_guard = RestoreResponderGuard::new(self, tab);
            if let Err(e) =
                self.dispatch_trusted_post(tab, trusted_fill_post(&effective, multiline))
            {
                tracing::warn!("trusted fill post failed (multiline={multiline}): {e:?}");
                let blocked = self.disarm_trusted(tab);
                return Err(if blocked {
                    DriverError::ActionChanged
                } else {
                    e
                });
            }
            // NSEvent delivery may be asynchronous: poll the read-back on
            // the caller thread (never the main thread) until the
            // typed text lands or the bound elapses.
            let deadline = Instant::now() + Duration::from_millis(1500);
            let mut readback = match self.read_value(tab, r) {
                Some(v) => v,
                None => {
                    let blocked = self.disarm_trusted(tab);
                    return Err(if blocked {
                        DriverError::ActionChanged
                    } else {
                        DriverError::Js("trusted fill: missing readback".into())
                    });
                }
            };
            while readback.trim() != effective.trim() && Instant::now() < deadline {
                if self.trusted_hit_status(tab).2 {
                    let _ = self.disarm_trusted(tab);
                    return Err(DriverError::ActionChanged);
                }
                std::thread::sleep(Duration::from_millis(10));
                match self.read_value(tab, r) {
                    Some(v) => readback = v,
                    None => break,
                }
            }
            if self.disarm_trusted(tab) {
                return Err(DriverError::ActionChanged);
            }
            let readback_res = check_fill_readback(&effective, &readback, true);
            // Read-back ended (success or failure): hand keyboard back now.
            drop(restore_guard);
            readback_res?;
            let evidence = self.wait_for_evidence(tab, href_before);
            if let (Some(pre), Some(late)) = (pre_fill, self.read_value(tab, r)) {
                check_late_revert(&effective, &pre, &late)?;
            }
            return Ok(FillOutcome {
                accepted: true,
                hint: if evidence {
                    None
                } else {
                    Some(RETRY_TRUSTED_HINT.into())
                },
            });
        }
        let _guard = InFlightGuard::new(self.shared.clone(), tab);
        let href_before = self.top_href(tab, Duration::from_secs(3));
        // Pre-fill value for the late-revert check after the evidence
        // window; unreadable pre-value skips that check, never the fill.
        let pre_fill = self.read_value(tab, r);
        let val_arg = serde_json::to_string(value).unwrap();
        let call = match &exp_arg {
            Some(exp) => format!("fill({ref_arg}, {val_arg}, {exp})"),
            None => format!("fill({ref_arg}, {val_arg})"),
        };
        let body = self.dispatch(tab, self.verb_script(call))?;
        let v = decode_envelope(&body)?;
        let readback = v
            .get("readback")
            .and_then(|x| x.as_str())
            .ok_or(DriverError::Js("fill: missing readback".into()))?;
        // Synchronous read-back decides acceptance; the D-06 hint is
        // decided by the post-dispatch evidence window, not by our own
        // focus()/value-set.
        check_fill_readback(value, readback, true)?;
        let evidence = self.wait_for_evidence(tab, href_before);
        // A page that reverted the value inside the evidence window
        // (back to the pre-fill value) did not accept the fill.
        if let (Some(pre), Some(late)) = (&pre_fill, self.read_value(tab, r)) {
            check_late_revert(value, pre, &late)?;
        }
        Ok(FillOutcome {
            accepted: true,
            hint: if evidence {
                None
            } else {
                Some(RETRY_TRUSTED_HINT.into())
            },
        })
    }

    /// Current snapshot generation for a tab (0 before any snapshot).
    pub fn generation(&self, tab: TabId) -> u64 {
        self.shared
            .generations
            .lock()
            .unwrap()
            .get(&tab)
            .copied()
            .unwrap_or(0)
    }

    /// Sole evaluation path: every call goes through the window queue,
    /// which wakes sleeping tabs (ensure-live) before evaluating — never
    /// against a destroyed webview (Pitfall 7).
    fn dispatch(&self, tab: TabId, script: String) -> Result<String, DriverError> {
        self.dispatch_with_timeout(tab, script, DRIVER_TIMEOUT)
    }

    fn dispatch_with_timeout(
        &self,
        tab: TabId,
        script: String,
        timeout: Duration,
    ) -> Result<String, DriverError> {
        self.dispatch_inner(tab, script, timeout, false)
    }

    #[cfg(debug_assertions)]
    fn dispatch_page_inner(
        &self,
        tab: TabId,
        script: String,
        timeout: Duration,
    ) -> Result<String, DriverError> {
        self.dispatch_inner(tab, script, timeout, true)
    }

    fn dispatch_inner(
        &self,
        tab: TabId,
        script: String,
        timeout: Duration,
        page_world: bool,
    ) -> Result<String, DriverError> {
        self.check_bridge_revoked()?;
        let _guard = InFlightGuard::new(self.shared.clone(), tab);
        let (reply, rx) = mpsc::channel();
        let deadline = Instant::now() + timeout;
        let diag_id = crate::diag_tmp::next_cmd_id();
        let diag_queued_ms = crate::diag_tmp::ms_now();
        crate::diag_tmp::log(format!("CMD#{diag_id} QUEUED kind=eval tab={}", tab.0));
        self.tx
            .send(DriverCommand {
                tab,
                script,
                trusted: None,
                tab_cmd: None,
                nav: None,
                page_world,
                bridge_ctx: self.bridge_ctx,
                reply,
                deadline,
                diag_id,
                diag_queued_ms,
            })
            .map_err(|_| DriverError::TabNotFound)?;
        // Wake the tao loop so poll() drains the queue on the main thread.
        self.wake_window();
        rx.recv_timeout(timeout).map_err(|_| DriverError::Timeout)?
    }

    /// Top-frame href via a raw (non-envelope) evaluation, for the D-06
    /// navigation-as-evidence check. None when unavailable.
    fn top_href(&self, tab: TabId, timeout: Duration) -> Option<String> {
        self.raw_string(tab, "location.href", timeout)
    }

    /// Live document position (`href + '\n' + JSON.stringify(history.state)`)
    /// for same-document move detection: hash/pushState/back/forward moves
    /// emit no Finished event but do change this string.
    fn doc_position(&self, tab: TabId, timeout: Duration) -> Option<String> {
        self.raw_string(
            tab,
            "location.href + '\\n' + JSON.stringify(history.state)",
            timeout,
        )
    }

    fn raw_string(&self, tab: TabId, script: &str, timeout: Duration) -> Option<String> {
        let body = self
            .dispatch_with_timeout(tab, script.to_string(), timeout)
            .ok()?;
        serde_json::from_str::<String>(body.trim()).ok()
    }

    /// D-06 evidence window: wait RETRY_HINT_WINDOW on the CALLER thread
    /// (never the tao main thread), then read the page-side observer.
    /// Navigation within the window is evidence: the new document has no
    /// armed state (evidence() reports true), an href change confirms it,
    /// and an evidence dispatch that cannot complete because the tab is
    /// mid-load is treated as evidence only when the href moved.
    fn wait_for_evidence(&self, tab: TabId, href_before: Option<String>) -> bool {
        std::thread::sleep(RETRY_HINT_WINDOW);
        let script = self.verb_script("evidence()".to_string());
        match self.dispatch_with_timeout(tab, script, Duration::from_secs(3)) {
            Ok(body) => match decode_envelope(&body) {
                Ok(v) => {
                    v.get("evidence").and_then(|x| x.as_bool()).unwrap_or(false)
                        || v.get("position_changed")
                            .and_then(|x| x.as_bool())
                            .unwrap_or(false)
                }
                Err(_) => self.href_moved(tab, href_before),
            },
            Err(_) => self.href_moved(tab, href_before),
        }
    }

    fn href_moved(&self, tab: TabId, href_before: Option<String>) -> bool {
        match (href_before, self.top_href(tab, Duration::from_secs(2))) {
            (Some(a), Some(b)) => a != b,
            // Href unreadable on both sides (still loading): the verb
            // dispatched events and the document is in flux — count it.
            (None, None) => true,
            _ => false,
        }
    }

    fn verb_script(&self, call: String) -> String {
        format!("if(!window.__lume_page_driver){{{PRELUDE_JS}}}\nwindow.__lume_page_driver.{call}")
    }

    /// Host stale pre-check (D-01): no snapshot yet, or the ref is not in
    /// the latest snapshot's set. The page-side map re-checks
    /// `isConnected` for refs that survive into the current generation.
    fn check_ref(&self, tab: TabId, r: &RefId) -> Result<(), DriverError> {
        if self.generation(tab) == 0 {
            return Err(DriverError::StaleRef);
        }
        let sets = self.shared.ref_sets.lock().unwrap();
        match sets.get(&tab) {
            Some(set) if !set.contains(r) => Err(DriverError::StaleRef),
            _ => Ok(()),
        }
    }

    /// Transcript of the video on the page, if it has one. A failed read
    /// never fails the extract; only a revoked call does.
    fn transcript(&self, tab: TabId) -> Result<Option<super::Transcript>, DriverError> {
        // The page gives up first (4 s for the button, 8 s for the text).
        let deadline = Instant::now() + Duration::from_secs(15);
        while Instant::now() < deadline {
            self.check_bridge_revoked()?;
            let Ok(body) = self.dispatch(tab, self.verb_script("transcript()".into())) else {
                break;
            };
            match super::decode_transcript(&body) {
                Ok(None) => std::thread::sleep(Duration::from_millis(250)),
                Ok(Some(found)) => return Ok(found),
                Err(_) => break,
            }
        }
        Ok(None)
    }

    /// Current field value by ref (late-revert check). None when the
    /// read cannot complete; never an error the caller must surface.
    fn read_value(&self, tab: TabId, r: &RefId) -> Option<String> {
        let call = format!("readValue({})", serde_json::to_string(&r.0).unwrap());
        let body = self.dispatch(tab, self.verb_script(call)).ok()?;
        let v = decode_envelope(&body).ok()?;
        v.get("value").and_then(|x| x.as_str()).map(str::to_string)
    }

    /// Whether a trusted mousedown/click was observed at the target, whether
    /// the click itself is through, and whether the capture guard blocked an
    /// event (prelude `trustedHit`).
    fn trusted_hit_status(&self, tab: TabId) -> (bool, bool, bool) {
        let body = match self.dispatch(tab, self.verb_script("trustedHit()".to_string())) {
            Ok(b) => b,
            Err(_) => return (false, false, false),
        };
        match decode_envelope(&body) {
            Ok(v) => {
                let flag = |k: &str| v.get(k).and_then(|x| x.as_bool()).unwrap_or(false);
                (flag("hit"), flag("done"), flag("blocked"))
            }
            Err(_) => (false, false, false),
        }
    }

    /// Disarm the page-side capture guard and report whether it blocked an event.
    fn disarm_trusted(&self, tab: TabId) -> bool {
        let body = match self.dispatch(tab, self.verb_script("disarmTrusted()".to_string())) {
            Ok(b) => b,
            Err(_) => return false,
        };
        match decode_envelope(&body) {
            Ok(v) => v.get("blocked").and_then(|x| x.as_bool()).unwrap_or(false),
            Err(_) => false,
        }
    }

    fn decode_verb<T: serde::de::DeserializeOwned>(&self, body: &str) -> Result<T, DriverError> {
        let value = decode_envelope(body)?;
        serde_json::from_value(value).map_err(|e| DriverError::Js(e.to_string()))
    }

    /// Queue a host navigation on the main thread; reply arrives once the
    /// load has been dispatched (not finished — see wait_nav). The queue
    /// wakes sleeping tabs first (ensure-live), exactly like evaluate.
    fn dispatch_nav(&self, tab: TabId, action: NavAction) -> Result<String, DriverError> {
        self.check_bridge_revoked()?;
        let _guard = InFlightGuard::new(self.shared.clone(), tab);
        let (reply, rx) = mpsc::channel();
        let diag_id = crate::diag_tmp::next_cmd_id();
        let diag_queued_ms = crate::diag_tmp::ms_now();
        crate::diag_tmp::log(format!("CMD#{diag_id} QUEUED kind=nav tab={}", tab.0));
        self.tx
            .send(DriverCommand {
                tab,
                script: String::new(),
                trusted: None,
                tab_cmd: None,
                nav: Some(action),
                page_world: false,
                bridge_ctx: self.bridge_ctx,
                reply,
                deadline: Instant::now() + DRIVER_TIMEOUT,
                diag_id,
                diag_queued_ms,
            })
            .map_err(|_| DriverError::TabNotFound)?;
        self.wake_window();
        rx.recv_timeout(DRIVER_TIMEOUT)
            .map_err(|_| DriverError::Timeout)?
    }

    /// Queue a trusted post for the main thread. The main thread
    /// re-checks the active-tab gate right before delivery (the user
    /// can switch tabs between prepare and post), converts the client
    /// point, and posts to Lume's own pid. Never wakes a sleeping tab.
    fn dispatch_trusted_post(&self, tab: TabId, post: TrustedPost) -> Result<(), DriverError> {
        self.check_bridge_revoked()?;
        let _guard = InFlightGuard::new(self.shared.clone(), tab);
        let (reply, rx) = mpsc::channel();
        let diag_id = crate::diag_tmp::next_cmd_id();
        let diag_queued_ms = crate::diag_tmp::ms_now();
        crate::diag_tmp::log(format!("CMD#{diag_id} QUEUED kind=trusted tab={}", tab.0));
        self.tx
            .send(DriverCommand {
                tab,
                script: String::new(),
                trusted: Some(post),
                tab_cmd: None,
                nav: None,
                page_world: false,
                bridge_ctx: self.bridge_ctx,
                reply,
                deadline: Instant::now() + DRIVER_TIMEOUT,
                diag_id,
                diag_queued_ms,
            })
            .map_err(|_| DriverError::TabNotFound)?;
        self.wake_window();
        rx.recv_timeout(DRIVER_TIMEOUT)
            .map_err(|_| DriverError::Timeout)??;
        Ok(())
    }

    /// Best-effort main-thread restore of the keyboard owner saved before a
    /// trusted Type/Backspace. Runs without bridge refusal checks so focus is
    /// still returned even if the turn ended, paused, or turned read-only.
    fn restore_trusted_responder(&self, tab: TabId) {
        let (reply, rx) = mpsc::channel();
        let timeout = Duration::from_secs(2);
        let diag_id = crate::diag_tmp::next_cmd_id();
        let diag_queued_ms = crate::diag_tmp::ms_now();
        crate::diag_tmp::log(format!("CMD#{diag_id} QUEUED kind=restore tab={}", tab.0));
        if self
            .tx
            .send(DriverCommand {
                tab,
                script: String::new(),
                trusted: Some(TrustedPost::RestoreResponder),
                tab_cmd: None,
                nav: None,
                page_world: false,
                bridge_ctx: None,
                reply,
                deadline: Instant::now() + timeout,
                diag_id,
                diag_queued_ms,
            })
            .is_ok()
        {
            self.wake_window();
            let _ = rx.recv_timeout(timeout);
        }
    }

    /// Release bridge path: create a background agent tab (D-06).
    /// Replies with the new id immediately; load is not awaited.
    pub fn open_background(
        &self,
        owner_session: u64,
        url: Option<String>,
    ) -> Result<TabId, DriverError> {
        let reply = self.send_tab_cmd(TabId(0), TabCmd::OpenBackground { owner_session, url })?;
        reply
            .trim()
            .parse::<u64>()
            .map(TabId)
            .map_err(|_| DriverError::Js("open_background: bad reply".into()))
    }

    /// Release bridge path: close a tab via the window's close_tab.
    pub fn close_tab(&self, tab: TabId) -> Result<(), DriverError> {
        self.send_tab_cmd(tab, TabCmd::CloseTab { tab })?;
        Ok(())
    }

    /// Debug-harness tab operations, executed on the main thread.
    #[cfg(debug_assertions)]
    pub fn open_tab(&self) -> Result<TabId, DriverError> {
        let reply = self.send_tab_cmd(TabId(0), TabCmd::Open)?;
        reply
            .trim()
            .parse::<u64>()
            .map(TabId)
            .map_err(|_| DriverError::Js("open_tab: bad reply".into()))
    }

    #[cfg(debug_assertions)]
    pub fn set_zoom(&self, tab: TabId, percent: f64) -> Result<(), DriverError> {
        self.send_tab_cmd(tab, TabCmd::SetZoom(percent))?;
        Ok(())
    }

    #[cfg(debug_assertions)]
    pub fn activate_tab(&self, tab: TabId) -> Result<(), DriverError> {
        self.send_tab_cmd(tab, TabCmd::Activate(tab))?;
        Ok(())
    }

    fn send_tab_cmd(&self, tab: TabId, cmd: TabCmd) -> Result<String, DriverError> {
        self.check_bridge_revoked()?;
        let (reply, rx) = mpsc::channel();
        let diag_id = crate::diag_tmp::next_cmd_id();
        let diag_queued_ms = crate::diag_tmp::ms_now();
        crate::diag_tmp::log(format!("CMD#{diag_id} QUEUED kind=tab_cmd tab={} cmd={cmd:?}", tab.0));
        self.tx
            .send(DriverCommand {
                tab,
                script: String::new(),
                trusted: None,
                tab_cmd: Some(cmd),
                nav: None,
                page_world: false,
                bridge_ctx: self.bridge_ctx,
                reply,
                deadline: Instant::now() + DRIVER_TIMEOUT,
                diag_id,
                diag_queued_ms,
            })
            .map_err(|_| DriverError::TabNotFound)?;
        self.wake_window();
        rx.recv_timeout(DRIVER_TIMEOUT)
            .map_err(|_| DriverError::Timeout)?
    }

    /// Caller-side trusted pre-gate: visible-active-tab only (D-08).
    /// The main thread re-checks immediately before delivery.
    fn trusted_pre_gates(&self, tab: TabId) -> Result<(), DriverError> {
        let visible = self.shared.active() == Some(tab);
        trusted_gate(true, visible)
    }

    /// Committed navigation invalidates refs (D-01 generation bump):
    /// every pre-navigation ref returns StaleRef from here on.
    fn invalidate_refs(&self, tab: TabId) {
        *self
            .shared
            .generations
            .lock()
            .unwrap()
            .entry(tab)
            .or_insert(0) += 1;
        self.shared.ref_sets.lock().unwrap().insert(tab, Vec::new());
    }

    /// Poll host nav state (caller thread) until this navigation's
    /// Finished is observed, it fails, or NAV_TIMEOUT_DEFAULT elapses.
    /// Never hangs, never claims completion not observed (TOOL-04).
    /// Same-document moves (hash, pushState history) emit no Finished:
    /// they are detected by polling the live document position, and the
    /// resulting URL reported is the observed one. `requested` is Some
    /// for navigate (fragment must match it) and None for history moves.
    fn wait_nav(
        &self,
        tab: TabId,
        before_finished_seq: u64,
        requested_url: &str,
        before_pos: Option<String>,
        requested: Option<&str>,
    ) -> NavOutcome {
        let deadline = Instant::now() + NAV_TIMEOUT_DEFAULT;
        let mut next_pos_poll = Instant::now();
        loop {
            let snap = self.shared.nav_snapshot(tab);
            let outcome_url = if snap.url.is_empty() {
                requested_url.to_string()
            } else {
                snap.url.clone()
            };
            // Revoked mid-navigation: dispatch no new page actions.
            if self.check_bridge_revoked().is_err() {
                return NavOutcome {
                    url: outcome_url,
                    completed: false,
                };
            }
            if snap.failed {
                return NavOutcome {
                    url: outcome_url,
                    completed: false,
                };
            }
            if snap.finished && snap.finished_seq != before_finished_seq {
                self.invalidate_refs(tab);
                return NavOutcome {
                    url: outcome_url,
                    completed: true,
                };
            }
            if Instant::now() >= deadline {
                return NavOutcome {
                    url: outcome_url,
                    completed: false,
                };
            }
            if let Some(before_pos) = &before_pos
                && Instant::now() >= next_pos_poll
            {
                next_pos_poll = Instant::now() + Duration::from_millis(150);
                if let Some(now_pos) = self.doc_position(tab, Duration::from_millis(300))
                    && let Some(href) = same_doc_href(before_pos, &now_pos, requested)
                {
                    // Re-check shared state: a cross-document load that
                    // finished meanwhile wins (and invalidates refs).
                    let snap2 = self.shared.nav_snapshot(tab);
                    if snap2.failed {
                        return NavOutcome {
                            url: if snap2.url.is_empty() {
                                requested_url.to_string()
                            } else {
                                snap2.url
                            },
                            completed: false,
                        };
                    }
                    if snap2.finished && snap2.finished_seq != before_finished_seq {
                        self.invalidate_refs(tab);
                        return NavOutcome {
                            url: if snap2.url.is_empty() {
                                href
                            } else {
                                snap2.url
                            },
                            completed: true,
                        };
                    }
                    self.shared.note_same_doc_url(tab, &href);
                    return NavOutcome {
                        url: href,
                        completed: true,
                    };
                }
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Raw host evaluation (harness `eval` verb; Q1 spike probes).
    /// Returns the JSON string wry delivered for the script result.
    /// Debug-only: release builds have no raw evaluation path.
    #[cfg(debug_assertions)]
    pub fn evaluate(&self, tab: TabId, script: &str) -> Result<String, DriverError> {
        self.dispatch(tab, script.to_string())
    }

    /// Page-world variant of `evaluate` (harness `eval_page` verb):
    /// runs the script in the page's own JS world, for page-side
    /// repros (the isolated-world `evaluate` cannot observe page
    /// globals and must not be mistaken for page execution).
    #[cfg(debug_assertions)]
    pub fn evaluate_page(&self, tab: TabId, script: &str) -> Result<String, DriverError> {
        self.dispatch_page_inner(tab, script.to_string(), DRIVER_TIMEOUT)
    }

    fn bump_generation(&self, tab: TabId, snap: &Snapshot) {
        *self
            .shared
            .generations
            .lock()
            .unwrap()
            .entry(tab)
            .or_insert(0) += 1;
        self.shared
            .ref_sets
            .lock()
            .unwrap()
            .insert(tab, snap.nodes.iter().map(|n| n.ref_id.clone()).collect());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_sleep_table() {
        // (in_flight, otherwise_eligible) -> sleep blocked?
        let cases = [
            (true, true, true),
            (true, false, true),
            (false, true, false),
            (false, false, false),
        ];
        for (in_flight, _eligible, want) in cases {
            assert_eq!(blocks_sleep(in_flight), want, "in_flight={in_flight}");
        }
    }

    #[test]
    fn fill_readback_match_mismatch_and_hint() {
        let ok = check_fill_readback("hello", "hello", true).unwrap();
        assert!(ok.accepted && ok.hint.is_none());
        let hinted = check_fill_readback("hello", "hello", false).unwrap();
        assert!(hinted.accepted);
        assert_eq!(hinted.hint.as_deref(), Some(RETRY_TRUSTED_HINT));
        assert!(matches!(
            check_fill_readback("hello", "bye", true),
            Err(DriverError::FillNotAccepted)
        ));
        // Checkbox convention: requested "true", read back "false".
        assert!(matches!(
            check_fill_readback("true", "false", true),
            Err(DriverError::FillNotAccepted)
        ));
        assert!(check_fill_readback("true", "true", true).unwrap().accepted);
    }

    #[test]
    fn trusted_gate_table() {
        // Trusted + hidden/inactive tab -> TabNotVisible (D-08).
        assert!(matches!(
            trusted_gate(true, false),
            Err(DriverError::TabNotVisible)
        ));
        // Trusted + visible active -> proceed (no AX input, D-07 amended).
        assert!(trusted_gate(true, true).is_ok());
        // Synthetic never consults visibility.
        assert!(trusted_gate(false, false).is_ok());
        assert!(trusted_gate(false, true).is_ok());
    }

    #[test]
    fn late_revert_only_exact_pre_fill_value() {
        // Page clears the field 50 ms after the fill: back to the
        // pre-fill "" while the requested value differs -> reject.
        assert!(matches!(
            check_late_revert("hello", "", ""),
            Err(DriverError::FillNotAccepted)
        ));
        // Reverted to a non-empty pre-fill value -> reject.
        assert!(matches!(
            check_late_revert("hello", "old", "old"),
            Err(DriverError::FillNotAccepted)
        ));
        // Value held -> ok.
        assert!(check_late_revert("hello", "", "hello").is_ok());
        // Input mask reformatted it to something else -> not a revert.
        assert!(check_late_revert("1234", "", "12-34").is_ok());
        // Refilling the value already held is never a revert.
        assert!(check_late_revert("same", "same", "same").is_ok());
    }

    #[test]
    fn failed_state_survives_error_page_finished() {
        let shared = DriverShared::default();
        let tab = TabId(7);
        shared.note_nav_started(tab, "http://127.0.0.1:1/");
        let before = shared.nav_snapshot(tab);
        assert_eq!(before.seq, 1);
        shared.note_load_failed(tab);
        // Error document's own Finished arrives: must NOT clear failure,
        // must NOT advance finished_seq, must NOT report finished.
        shared.note_finished(tab, "about:blank", false, false);
        let s = shared.nav_snapshot(tab);
        assert!(s.failed);
        assert!(!s.finished);
        assert_eq!(s.finished_seq, 0);
        assert!(!shared.host_finished(tab));
        // A later real navigation resets, then its Finished counts.
        shared.note_nav_started(tab, "https://example.com/");
        assert!(!shared.nav_snapshot(tab).failed);
        shared.note_finished(tab, "https://example.com/", false, false);
        let s = shared.nav_snapshot(tab);
        assert!(s.finished && !s.failed && s.finished_seq == s.seq && s.seq == 2);
        assert!(shared.host_finished(tab));
    }

    #[test]
    fn same_doc_href_decision() {
        let before = "http://a.test/spa\nnull";
        // Unchanged never completes.
        assert_eq!(same_doc_href(before, before, None), None);
        assert_eq!(
            same_doc_href(before, before, Some("http://a.test/spa#x")),
            None
        );
        // Fragment move for navigate: observed href returned.
        assert_eq!(
            same_doc_href(
                before,
                "http://a.test/spa#x\nnull",
                Some("http://a.test/spa#x")
            )
            .as_deref(),
            Some("http://a.test/spa#x")
        );
        // Fragment move to a different document does not count for navigate.
        assert_eq!(
            same_doc_href(
                before,
                "http://a.test/other#x\nnull",
                Some("http://a.test/spa#x")
            ),
            None
        );
        // History move (pushState back): any observed change counts.
        assert_eq!(
            same_doc_href("http://a.test/spa\n{\"k\":1}", "http://a.test/\nnull", None).as_deref(),
            Some("http://a.test/")
        );
        // State-only history move counts for history, not for navigate.
        assert!(same_doc_href(before, "http://a.test/spa\n{\"k\":2}", None).is_some());
        assert_eq!(
            same_doc_href(
                before,
                "http://a.test/spa\n{\"k\":2}",
                Some("http://a.test/spa")
            ),
            None
        );
    }

    #[test]
    fn guard_constructor_increments_and_drop_releases() {
        let shared = Arc::new(DriverShared::default());
        let tab = TabId(9);
        assert!(!shared.is_driven(tab));
        let outer = InFlightGuard::new(shared.clone(), tab);
        // The constructor itself increments: an outer guard held across
        // a wait/evidence window blocks sleep without any inner dispatch.
        assert!(shared.is_driven(tab));
        let inner = InFlightGuard::new(shared.clone(), tab);
        assert!(shared.is_driven(tab));
        drop(inner);
        // Inner drop must NOT release the outer hold.
        assert!(shared.is_driven(tab));
        drop(outer);
        assert!(!shared.is_driven(tab));
    }

    #[test]
    fn page_started_resets_and_error_doc_never_clears_failure() {
        let shared = DriverShared::default();
        let tab = TabId(11);
        shared.note_nav_started(tab, "https://a.test/start");
        // Driver-initiated Started for the same URL dedupes (no seq bump)
        // while the load is still in flight.
        let seq = shared.nav_snapshot(tab).seq;
        shared.note_page_started(tab, "https://a.test/start");
        assert_eq!(shared.nav_snapshot(tab).seq, seq);
        shared.note_finished(tab, "https://a.test/start", false, false);
        assert!(shared.host_finished(tab));
        // Page-initiated navigation to a new URL resets finished.
        shared.note_page_started(tab, "https://a.test/next");
        let s = shared.nav_snapshot(tab);
        assert!(!s.finished && s.seq == seq + 1 && !s.failed);
        assert!(!shared.host_finished(tab));
        shared.note_finished(tab, "https://a.test/next", false, false);
        assert!(shared.host_finished(tab));
        // Same-URL reload after finish is a new load, not a dedupe hit.
        shared.note_page_started(tab, "https://a.test/next");
        assert!(!shared.host_finished(tab));
        // Failed state survives the error document's Started + Finished.
        shared.note_page_started(tab, "https://a.test/broken");
        shared.note_load_failed(tab);
        shared.note_page_started(tab, "about:blank");
        shared.note_finished(tab, "about:blank", false, false);
        let s = shared.nav_snapshot(tab);
        assert!(s.failed && !s.finished && !shared.host_finished(tab));
        // A later real navigation still resets.
        shared.note_page_started(tab, "https://a.test/ok");
        assert!(!shared.nav_snapshot(tab).failed);
    }

    #[test]
    fn same_doc_url_marks_finished_for_later_waits() {
        let shared = DriverShared::default();
        let tab = TabId(13);
        shared.note_nav_started(tab, "https://a.test/page");
        // LoadSameDoc dispatch started a seq that never emits Finished.
        assert!(!shared.host_finished(tab));
        shared.note_same_doc_url(tab, "https://a.test/page#frag");
        let s = shared.nav_snapshot(tab);
        assert!(s.finished && s.finished_seq == s.seq);
        assert!(shared.host_finished(tab));
        assert_eq!(s.url, "https://a.test/page#frag");
    }

    #[test]
    fn trusted_select_refusal_and_empty_fill_post() {
        assert!(trusted_click_select_refused("select", false));
        assert!(trusted_click_select_refused("option", true));
        assert!(trusted_click_select_refused("div", true));
        assert!(!trusted_click_select_refused("button", false));
        assert!(matches!(
            trusted_fill_post("", false),
            TrustedPost::Backspace
        ));
        assert!(matches!(
            trusted_fill_post("", true),
            TrustedPost::Backspace
        ));
        match trusted_fill_post("héllo", false) {
            TrustedPost::Type {
                text,
                allow_newline,
            } => {
                assert_eq!(text, "héllo");
                assert!(!allow_newline);
            }
            _ => panic!("expected Type"),
        }
    }

    #[test]
    fn bridge_revoke_bumps_generation_and_refuses_stale_ctx() {
        let shared = DriverShared::default();
        let g0 = shared.bridge_generation(7);
        let ctx = BridgeCtx {
            generation: g0,
            turn: 0,
            no_wake: true,
            session: 7,
            access: BridgeAccess::PageOps,
            external: false,
            gate_epoch: 0,
            mutating: false,
            pause_epoch: 0,
        };
        assert!(shared.bridge_refusal(&ctx).is_none());
        shared.revoke_bridge_session(7);
        assert_eq!(shared.bridge_generation(7), g0 + 1);
        assert!(matches!(
            shared.bridge_refusal(&ctx),
            Some(DriverError::Revoked)
        ));
        // Other sessions are unaffected.
        let other = BridgeCtx { session: 8, ..ctx };
        assert!(shared.bridge_refusal(&other).is_none());
    }

    #[test]
    fn stale_turn_ctx_refused_at_drain() {
        // The drain's execution-time check (window.rs bridge_refusal):
        // a command stamped under turn N is refused once the mirror
        // shows no turn (Stop) or a different turn (next conversation
        // prompt) — before any wake/restack/evaluate.
        let shared = DriverShared::default();
        let g = shared.bridge_generation(9);
        let ctx = BridgeCtx {
            generation: g,
            turn: 1,
            no_wake: false,
            session: 9,
            access: BridgeAccess::PageOps,
            external: false,
            gate_epoch: 0,
            mutating: false,
            pause_epoch: 0,
        };
        shared.set_bridge_turn(9, 1);
        assert!(shared.bridge_refusal(&ctx).is_none(), "current turn runs");
        shared.set_bridge_turn(9, 0); // Stop cleared the turn
        assert!(matches!(
            shared.bridge_refusal(&ctx),
            Some(DriverError::NoActiveTurn)
        ));
        shared.set_bridge_turn(9, 2); // next turn began; stamp is stale
        assert!(matches!(
            shared.bridge_refusal(&ctx),
            Some(DriverError::NoActiveTurn)
        ));
        let fresh = BridgeCtx { turn: 2, ..ctx };
        assert!(shared.bridge_refusal(&fresh).is_none());
        // Read-only refuses mutating commands at drain, never reads.
        shared.set_bridge_read_only(9, true);
        assert!(shared.bridge_refusal(&fresh).is_none());
        let mutating = BridgeCtx {
            mutating: true,
            ..fresh
        };
        assert!(matches!(
            shared.bridge_refusal(&mutating),
            Some(DriverError::ReadOnly)
        ));
        shared.set_bridge_read_only(9, false);
        assert!(shared.bridge_refusal(&mutating).is_none());
        // Pause epoch bump refuses pre-pause mutating commands even after Continue,
        // while reads and post-pause mutating commands stamped with the new epoch run.
        shared.set_bridge_pause_epoch(9, 1);
        assert!(shared.bridge_refusal(&fresh).is_none());
        assert!(matches!(
            shared.bridge_refusal(&mutating),
            Some(DriverError::UserTookOver)
        ));
        let post_pause = BridgeCtx {
            pause_epoch: 1,
            ..mutating
        };
        assert!(shared.bridge_refusal(&post_pause).is_none());
    }

    #[test]
    fn deadline_passed_only_at_or_after_deadline() {
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs(10);
        assert!(!deadline_passed(deadline, t0));
        assert!(!deadline_passed(
            deadline,
            deadline - Duration::from_millis(1)
        ));
        assert!(deadline_passed(deadline, deadline));
        assert!(deadline_passed(deadline, deadline + Duration::from_secs(1)));
    }

    #[test]
    fn history_bounds_refresh_and_failed_same_doc_does_not_finish() {
        let shared = DriverShared::default();
        let tab = TabId(17);
        shared.note_nav_started(tab, "https://a.test/one");
        shared.note_finished(tab, "https://a.test/one", false, false);
        let s = shared.nav_snapshot(tab);
        assert!(s.finished && !s.can_back && !s.can_forward);
        // Same-document history moves emit no Finished: poll refreshes bounds.
        shared.note_history_bounds(tab, true, true);
        let s = shared.nav_snapshot(tab);
        assert!(s.can_back && s.can_forward);
        // Failed load stays failed even if a same-doc URL is noted.
        shared.note_load_failed(tab);
        shared.note_same_doc_url(tab, "https://a.test/two");
        let s = shared.nav_snapshot(tab);
        assert!(s.failed && !s.finished && !shared.host_finished(tab));
        assert_eq!(s.url, "https://a.test/two");
        // Only a new navigation resets failure.
        shared.note_nav_started(tab, "https://a.test/three");
        let s = shared.nav_snapshot(tab);
        assert!(!s.failed && !s.finished && s.url == "https://a.test/three");
    }

    #[test]
    fn trusted_fill_post_multiline_and_readback_trim_truths() {
        match trusted_fill_post("line1\nline2", true) {
            TrustedPost::Type {
                text,
                allow_newline,
            } => {
                assert_eq!(text, "line1\nline2");
                assert!(allow_newline);
            }
            _ => panic!("expected Type"),
        }
        assert!(matches!(
            trusted_fill_post("", false),
            TrustedPost::Backspace
        ));
        assert!(matches!(
            trusted_fill_post("x", true),
            TrustedPost::Type {
                allow_newline: true,
                ..
            }
        ));
        // Read-back comparison trims surrounding whitespace.
        assert!(
            check_fill_readback(" hello ", "hello", true)
                .unwrap()
                .accepted
        );
        assert!(matches!(
            check_fill_readback(" hello ", "bye", true),
            Err(DriverError::FillNotAccepted)
        ));
        // Select refusal also triggers for any target inside a <select>.
        assert!(trusted_click_select_refused("button", true));
        assert!(!trusted_click_select_refused("button", false));
    }

    #[test]
    fn arm_trusted_refusal_reaches_caller_without_posting_click() {
        let shared = Arc::new(DriverShared::default());
        let tab = TabId(31);
        shared.note_active(Some(tab));
        shared.generations.lock().unwrap().insert(tab, 1);
        shared
            .ref_sets
            .lock()
            .unwrap()
            .insert(tab, vec![RefId("e1".into())]);
        let (tx, rx) = mpsc::channel::<DriverCommand>();
        let driver = JsPageDriver::with_test_channel(tx, shared);

        let worker = std::thread::spawn(move || {
            let mut saw_click_post = false;
            let mut saw_arm = false;
            let mut saw_disarm = false;
            while let Ok(cmd) = rx.recv() {
                // The script carries the whole prelude: match the call only.
                let call = cmd.script.rsplit("__lume_page_driver.").next().unwrap();
                if let Some(TrustedPost::Click { .. }) = cmd.trusted {
                    saw_click_post = true;
                    let _ = cmd.reply.send(Ok("trusted:posted".into()));
                } else if call.starts_with("prepareTrusted(") {
                    let _ = cmd.reply.send(Ok(
                        r#"{"ok":true,"value":{"x":50,"y":60,"tag":"button","in_select":false}}"#
                            .into(),
                    ));
                } else if cmd.script == "location.href" {
                    let _ = cmd.reply.send(Ok(r#""https://shop.example/""#.into()));
                } else if call.starts_with("armTrusted(") {
                    saw_arm = true;
                    let _ = cmd
                        .reply
                        .send(Ok(r#"{"ok":false,"error":"action_changed"}"#.into()));
                } else if call.starts_with("disarmTrusted()") {
                    saw_disarm = true;
                    let _ = cmd
                        .reply
                        .send(Ok(r#"{"ok":true,"value":{"blocked":false}}"#.into()));
                } else {
                    let _ = cmd.reply.send(Ok(r#"{"ok":true,"value":{}}"#.into()));
                }
            }
            (saw_arm, saw_disarm, saw_click_post)
        });

        let expected = ActionFacts {
            tag: "button".into(),
            role: "button".into(),
            name: "Next".into(),
            ..Default::default()
        };
        let err = driver
            .click_checked(tab, &RefId("e1".into()), true, Some(&expected))
            .unwrap_err();
        drop(driver);
        let (saw_arm, saw_disarm, saw_click_post) = worker.join().unwrap();
        assert!(matches!(err, DriverError::ActionChanged), "got {err:?}");
        assert!(saw_arm, "armTrusted must run before post");
        assert!(saw_disarm, "guard must disarm on armTrusted refusal");
        assert!(
            !saw_click_post,
            "host must not post TrustedPost::Click after armTrusted refuses"
        );
    }

    #[test]
    fn trusted_fill_restores_responder_after_readback_on_all_paths() {
        #[derive(Clone, Copy)]
        enum Case {
            OkType,
            OkBackspace,
            MissingReadback,
            BlockedDuringPoll,
            PostFailed,
        }

        for case in [
            Case::OkType,
            Case::OkBackspace,
            Case::MissingReadback,
            Case::BlockedDuringPoll,
            Case::PostFailed,
        ] {
            let shared = Arc::new(DriverShared::default());
            let tab = TabId(32);
            shared.note_active(Some(tab));
            shared.generations.lock().unwrap().insert(tab, 1);
            shared
                .ref_sets
                .lock()
                .unwrap()
                .insert(tab, vec![RefId("e1".into())]);
            let (tx, rx) = mpsc::channel::<DriverCommand>();
            let driver = JsPageDriver::with_test_channel(tx, shared);

            let worker = std::thread::spawn(move || {
                let mut trace: Vec<&'static str> = Vec::new();
                while let Ok(cmd) = rx.recv() {
                    // The script carries the whole prelude: match the call only.
                    let call = cmd.script.rsplit("__lume_page_driver.").next().unwrap();
                    if let Some(post) = cmd.trusted {
                        match post {
                            TrustedPost::Type { .. } => {
                                trace.push("type");
                                if matches!(case, Case::PostFailed) {
                                    let _ = cmd.reply.send(Err(DriverError::TabNotVisible));
                                } else {
                                    let _ = cmd.reply.send(Ok("trusted:posted".into()));
                                }
                            }
                            TrustedPost::Backspace => {
                                trace.push("backspace");
                                let _ = cmd.reply.send(Ok("trusted:posted".into()));
                            }
                            TrustedPost::RestoreResponder => {
                                trace.push("restore");
                                let _ = cmd.reply.send(Ok("trusted:posted".into()));
                            }
                            TrustedPost::Click { .. } => {
                                let _ = cmd.reply.send(Ok("trusted:posted".into()));
                            }
                        }
                    } else if call.starts_with("focusTrusted(") {
                        let _ = cmd.reply.send(Ok(
                            r#"{"ok":true,"value":{"x":10,"y":10,"multiline":false,"preValue":""}}"#
                                .into(),
                        ));
                    } else if cmd.script == "location.href" {
                        let _ = cmd.reply.send(Ok(r#""https://shop.example/""#.into()));
                    } else if call.starts_with("readValue(") {
                        trace.push("read");
                        match case {
                            Case::OkType => {
                                let _ = cmd.reply.send(Ok(
                                    r#"{"ok":true,"value":{"value":"ola mundo"}}"#.into(),
                                ));
                            }
                            Case::OkBackspace => {
                                let _ = cmd
                                    .reply
                                    .send(Ok(r#"{"ok":true,"value":{"value":""}}"#.into()));
                            }
                            Case::MissingReadback => {
                                let _ = cmd
                                    .reply
                                    .send(Ok(r#"{"ok":false,"error":"stale_ref"}"#.into()));
                            }
                            Case::BlockedDuringPoll => {
                                let _ = cmd
                                    .reply
                                    .send(Ok(r#"{"ok":true,"value":{"value":"o"}}"#.into()));
                            }
                            Case::PostFailed => {
                                let _ = cmd
                                    .reply
                                    .send(Ok(r#"{"ok":true,"value":{"value":""}}"#.into()));
                            }
                        }
                    } else if call.starts_with("trustedHit()") {
                        let blocked = matches!(case, Case::BlockedDuringPoll);
                        let _ = cmd.reply.send(Ok(format!(
                            r#"{{"ok":true,"value":{{"hit":false,"done":false,"blocked":{blocked}}}}}"#
                        )));
                    } else if call.starts_with("disarmTrusted()") {
                        let _ = cmd
                            .reply
                            .send(Ok(r#"{"ok":true,"value":{"blocked":false}}"#.into()));
                    } else if call.starts_with("evidence()") {
                        let _ = cmd.reply.send(Ok(
                            r#"{"ok":true,"value":{"evidence":true,"position_changed":false}}"#
                                .into(),
                        ));
                    } else {
                        let _ = cmd.reply.send(Ok(r#"{"ok":true,"value":{}}"#.into()));
                    }
                }
                trace
            });

            let value = if matches!(case, Case::OkBackspace) {
                ""
            } else {
                "ola mundo"
            };
            let res = driver.fill_checked(tab, &RefId("e1".into()), value, true, None);
            drop(driver);
            let trace = worker.join().unwrap();

            match case {
                Case::OkType => {
                    assert!(res.is_ok(), "OkType failed: {res:?}");
                    let pos_type = trace.iter().position(|&s| s == "type").unwrap();
                    let pos_read = trace.iter().position(|&s| s == "read").unwrap();
                    let pos_restore = trace.iter().position(|&s| s == "restore").unwrap();
                    assert!(pos_type < pos_read && pos_read < pos_restore, "{trace:?}");
                }
                Case::OkBackspace => {
                    assert!(res.is_ok(), "OkBackspace failed: {res:?}");
                    let pos_bs = trace.iter().position(|&s| s == "backspace").unwrap();
                    let pos_read = trace.iter().position(|&s| s == "read").unwrap();
                    let pos_restore = trace.iter().position(|&s| s == "restore").unwrap();
                    assert!(pos_bs < pos_read && pos_read < pos_restore, "{trace:?}");
                }
                Case::MissingReadback | Case::BlockedDuringPoll | Case::PostFailed => {
                    assert!(res.is_err());
                    assert!(
                        trace.contains(&"restore"),
                        "RestoreResponder must still run on error path: {trace:?}"
                    );
                }
            }
        }
    }
}

#[allow(clippy::items_after_test_module)] // tests sit between inherent impl and trait impl (02-01 layout)
impl PageDriver for JsPageDriver {
    fn snapshot(&self, tab: TabId) -> Result<Snapshot, DriverError> {
        // Ensure the prelude exists even if the init script missed this
        // document (error pages aside, those surface as CspBlocked).
        let script = format!(
            "if(!window.__lume_page_driver){{{PRELUDE_JS}}}\nwindow.__lume_page_driver.snapshot()"
        );
        // No tracing here: values are never logged, and the harness owns
        // stdout as a pure JSON-lines protocol.
        let body = self.dispatch(tab, script)?;
        let snap = decode_snapshot(&body)?;
        self.bump_generation(tab, &snap);
        Ok(snap)
    }

    fn click(&self, tab: TabId, r: &RefId, trusted: bool) -> Result<ClickOutcome, DriverError> {
        self.click_checked(tab, r, trusted, None)
    }

    fn fill(
        &self,
        tab: TabId,
        r: &RefId,
        value: &str,
        trusted: bool,
    ) -> Result<FillOutcome, DriverError> {
        self.fill_checked(tab, r, value, trusted, None)
    }

    fn scroll(&self, tab: TabId, target: ScrollTarget) -> Result<ScrollOutcome, DriverError> {
        if let ScrollTarget::ToRef(r) | ScrollTarget::ContainerOf(r) = &target {
            self.check_ref(tab, r)?;
        }
        let arg = serde_json::to_string(&serde_json::to_value(&target).unwrap()).unwrap();
        let body = self.dispatch(tab, self.verb_script(format!("scroll({arg})")))?;
        self.decode_verb(&body)
    }

    fn navigate(&self, tab: TabId, url: &str) -> Result<NavOutcome, DriverError> {
        let _guard = InFlightGuard::new(self.shared.clone(), tab);
        if !navigation_url_allowed(url) {
            return Err(DriverError::NavigationFailed);
        }
        let before = self.shared.nav_snapshot(tab);
        // Always dispatch: even a fragment-only change is a real
        // navigation whose resulting URL must be observed (item 2).
        // wait_nav detects the same-document case via live position.
        // Mid-load the document cannot answer: do not hold up the navigation.
        let pos_timeout = if before.seq != before.finished_seq && !before.failed {
            Duration::from_millis(250)
        } else {
            Duration::from_secs(3)
        };
        let before_pos = self.doc_position(tab, pos_timeout);
        let same_doc = before_pos.as_deref().is_some_and(|p| {
            let href = p.lines().next().unwrap_or("");
            !href.is_empty() && strip_fragment(href) == strip_fragment(url) && href != url
        });
        let action = if same_doc {
            NavAction::LoadSameDoc(url.to_string())
        } else {
            NavAction::Load(url.to_string())
        };
        self.dispatch_nav(tab, action)?;
        Ok(self.wait_nav(tab, before.finished_seq, url, before_pos, Some(url)))
    }

    fn back(&self, tab: TabId) -> Result<NavOutcome, DriverError> {
        let _guard = InFlightGuard::new(self.shared.clone(), tab);
        let before = self.shared.nav_snapshot(tab);
        if !before.can_back {
            // At history bounds: observed current url, completed, no dispatch.
            let url = self
                .doc_position(tab, Duration::from_secs(3))
                .and_then(|p| p.lines().next().map(str::to_string))
                .filter(|s| !s.is_empty())
                .unwrap_or(before.url);
            return Ok(NavOutcome {
                url,
                completed: true,
            });
        }
        let requested = before.url.clone();
        let before_pos = self.doc_position(tab, Duration::from_secs(3));
        self.dispatch_nav(tab, NavAction::Back)?;
        Ok(self.wait_nav(tab, before.finished_seq, &requested, before_pos, None))
    }

    fn forward(&self, tab: TabId) -> Result<NavOutcome, DriverError> {
        let _guard = InFlightGuard::new(self.shared.clone(), tab);
        let before = self.shared.nav_snapshot(tab);
        if !before.can_forward {
            let url = self
                .doc_position(tab, Duration::from_secs(3))
                .and_then(|p| p.lines().next().map(str::to_string))
                .filter(|s| !s.is_empty())
                .unwrap_or(before.url);
            return Ok(NavOutcome {
                url,
                completed: true,
            });
        }
        let requested = before.url.clone();
        let before_pos = self.doc_position(tab, Duration::from_secs(3));
        self.dispatch_nav(tab, NavAction::Forward)?;
        Ok(self.wait_nav(tab, before.finished_seq, &requested, before_pos, None))
    }

    fn wait(&self, tab: TabId, cond: WaitCondition, timeout: Duration) -> Result<(), DriverError> {
        let _guard = InFlightGuard::new(self.shared.clone(), tab);
        // Unknown / previous-generation ref: StaleRef immediately, no polling.
        if let WaitCondition::RefPresent(r) = &cond {
            self.check_ref(tab, r)?;
        }
        let clamped = clamp_wait_timeout(timeout);
        let deadline = Instant::now() + clamped;
        let cond_json = match &cond {
            WaitCondition::RefPresent(r) => {
                serde_json::json!({"kind": "ref_present", "value": r.0})
            }
            WaitCondition::TextPresent(s) => {
                serde_json::json!({"kind": "text_present", "value": s})
            }
            WaitCondition::Loaded => serde_json::json!({"kind": "loaded"}),
        };
        let script = self.verb_script(format!("probe({cond_json})"));
        loop {
            // Revoked mid-wait: start no new poll dispatch.
            self.check_bridge_revoked()?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            let probe_timeout = remaining
                .max(Duration::from_millis(100))
                .min(DRIVER_TIMEOUT);
            match self.dispatch_with_timeout(tab, script.clone(), probe_timeout) {
                Ok(body) => match decode_envelope(&body) {
                    Ok(v) => {
                        let present = v.get("present").and_then(|x| x.as_bool()).unwrap_or(false);
                        let known = v.get("known").and_then(|x| x.as_bool()).unwrap_or(true);
                        if matches!(cond, WaitCondition::RefPresent(_)) && !known {
                            return Err(DriverError::StaleRef);
                        }
                        // Loaded additionally requires the host Finished flag.
                        let host_ok = !matches!(cond, WaitCondition::Loaded)
                            || self.shared.host_finished(tab);
                        if present && host_ok {
                            return Ok(());
                        }
                    }
                    Err(e) => {
                        if matches!(e, DriverError::StaleRef) {
                            return Err(e);
                        }
                        // Transient probe failure (mid-navigation etc.):
                        // keep polling until the deadline.
                    }
                },
                Err(_) => { /* dispatch timeout: keep polling to deadline */ }
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(DriverError::WaitTimeout(cond.kind().to_string()));
            }
            std::thread::sleep(WAIT_POLL_INTERVAL.min(remaining));
        }
    }

    fn extract(&self, tab: TabId, limits: ExtractLimits) -> Result<Extracted, DriverError> {
        let limit = clamp_extract_limit(limits.max_chars);
        let body = self.dispatch(tab, self.verb_script(format!("extract({limit})")))?;
        let mut extracted = decode_extract(&body, limit)?;
        extracted.transcript = self.transcript(tab)?;
        Ok(extracted)
    }
}
