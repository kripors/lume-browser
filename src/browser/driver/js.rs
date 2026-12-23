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
    ClickOutcome, DriverError, FillOutcome, PageDriver, RETRY_TRUSTED_HINT, RefId, ScrollOutcome,
    ScrollTarget, Snapshot, decode_envelope, decode_snapshot,
};

/// Document-start prelude (init script + attachShadow recorder).
pub const PRELUDE_JS: &str = include_str!("prelude.js");

/// Per-call deadline for the main-thread reply (T-02-03).
pub const DRIVER_TIMEOUT: Duration = Duration::from_secs(10);

pub struct DriverCommand {
    pub tab: TabId,
    pub script: String,
    pub reply: mpsc::Sender<Result<String, DriverError>>,
    /// Caller deadline (enqueue time + DRIVER_TIMEOUT). A command drained
    /// after this instant must never be evaluated: the caller has already
    /// been told it timed out, so evaluating would fire its side effects
    /// (e.g. a click) after a reported failure.
    pub deadline: Instant,
}

/// Pure expiry decision, unit-tested below.
pub fn deadline_passed(deadline: Instant, now: Instant) -> bool {
    now >= deadline
}

/// State shared between every handle for one window (harness + window
/// `page_driver()`), so the sleep sweep sees real in-flight work (D-14).
#[derive(Default)]
pub struct DriverShared {
    generations: Mutex<HashMap<TabId, u64>>,
    ref_sets: Mutex<HashMap<TabId, Vec<RefId>>>,
    in_flight: Mutex<HashMap<TabId, usize>>,
}

impl DriverShared {
    pub fn is_driven(&self, tab: TabId) -> bool {
        self.in_flight
            .lock()
            .unwrap()
            .get(&tab)
            .copied()
            .unwrap_or(0)
            > 0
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

/// D-14 sleep predicate: a tab with driver work in flight is never
/// sleep-eligible. Pure, table-tested below.
pub fn blocks_sleep(in_flight: bool) -> bool {
    in_flight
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
impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.shared.dec(self.tab);
    }
}

/// Cloneable handle: command sender + window for redraw-waking the loop.
#[derive(Clone)]
pub struct JsPageDriver {
    tx: mpsc::Sender<DriverCommand>,
    window: Arc<Window>,
    shared: Arc<DriverShared>,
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
        Self { tx, window, shared }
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
        self.shared.inc(tab);
        let _guard = InFlightGuard {
            shared: self.shared.clone(),
            tab,
        };
        let (reply, rx) = mpsc::channel();
        let deadline = Instant::now() + DRIVER_TIMEOUT;
        self.tx
            .send(DriverCommand {
                tab,
                script,
                reply,
                deadline,
            })
            .map_err(|_| DriverError::TabNotFound)?;
        // Wake the tao loop so poll() drains the queue on the main thread.
        self.window.request_redraw();
        rx.recv_timeout(DRIVER_TIMEOUT)
            .map_err(|_| DriverError::Timeout)?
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

    fn decode_verb<T: serde::de::DeserializeOwned>(&self, body: &str) -> Result<T, DriverError> {
        let value = decode_envelope(body)?;
        serde_json::from_value(value).map_err(|e| DriverError::Js(e.to_string()))
    }

    /// Raw host evaluation (harness `eval` verb; Q1 spike probes).
    /// Returns the JSON string wry delivered for the script result.
    pub fn evaluate(&self, tab: TabId, script: &str) -> Result<String, DriverError> {
        self.dispatch(tab, script.to_string())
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
}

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
        // D-06: no path to CGEvent in this plan; Plan 04 wires it.
        if trusted {
            return Err(DriverError::TrustedInputUnavailable);
        }
        self.check_ref(tab, r)?;
        let call = format!("click({})", serde_json::to_string(&r.0).unwrap());
        let body = self.dispatch(tab, self.verb_script(call))?;
        self.decode_verb(&body)
    }

    fn fill(
        &self,
        tab: TabId,
        r: &RefId,
        value: &str,
        trusted: bool,
    ) -> Result<FillOutcome, DriverError> {
        if trusted {
            return Err(DriverError::TrustedInputUnavailable);
        }
        self.check_ref(tab, r)?;
        let call = format!(
            "fill({}, {})",
            serde_json::to_string(&r.0).unwrap(),
            serde_json::to_string(value).unwrap()
        );
        let body = self.dispatch(tab, self.verb_script(call))?;
        let v = decode_envelope(&body)?;
        let readback = v
            .get("readback")
            .and_then(|x| x.as_str())
            .ok_or(DriverError::Js("fill: missing readback".into()))?;
        let evidence = v.get("evidence").and_then(|x| x.as_bool()).unwrap_or(false);
        check_fill_readback(value, readback, evidence)
    }

    fn scroll(&self, tab: TabId, target: ScrollTarget) -> Result<ScrollOutcome, DriverError> {
        if let ScrollTarget::ToRef(r) | ScrollTarget::ContainerOf(r) = &target {
            self.check_ref(tab, r)?;
        }
        let arg = serde_json::to_string(&serde_json::to_value(&target).unwrap()).unwrap();
        let body = self.dispatch(tab, self.verb_script(format!("scroll({arg})")))?;
        self.decode_verb(&body)
    }
}
