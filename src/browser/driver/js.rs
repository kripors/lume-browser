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
use super::{DriverError, PageDriver, Snapshot, decode_snapshot};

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

/// Cloneable handle: command sender + window for redraw-waking the loop.
#[derive(Clone)]
pub struct JsPageDriver {
    tx: mpsc::Sender<DriverCommand>,
    window: Arc<Window>,
    generations: Arc<Mutex<HashMap<TabId, u64>>>,
}

impl JsPageDriver {
    pub fn new(tx: mpsc::Sender<DriverCommand>, window: Arc<Window>) -> Self {
        Self {
            tx,
            window,
            generations: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    #[allow(dead_code)] // 02-02 verb surface
    /// Current snapshot generation for a tab (0 before any snapshot).
    /// Later verbs compare refs against this: older generation = stale.
    pub fn generation(&self, tab: TabId) -> u64 {
        self.generations
            .lock()
            .unwrap()
            .get(&tab)
            .copied()
            .unwrap_or(0)
    }

    fn dispatch(&self, tab: TabId, script: String) -> Result<String, DriverError> {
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

    /// Raw host evaluation (harness `eval` verb; Q1 spike probes).
    /// Returns the JSON string wry delivered for the script result.
    pub fn evaluate(&self, tab: TabId, script: &str) -> Result<String, DriverError> {
        self.dispatch(tab, script.to_string())
    }

    fn bump_generation(&self, tab: TabId) {
        let mut g = self.generations.lock().unwrap();
        *g.entry(tab).or_insert(0) += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deadline_passed_only_at_or_after_deadline() {
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs(10);
        assert!(!deadline_passed(deadline, t0));
        assert!(!deadline_passed(deadline, deadline - Duration::from_millis(1)));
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
        self.bump_generation(tab);
        Ok(snap)
    }
}
