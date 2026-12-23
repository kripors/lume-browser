//! WKWebView backend for `PageDriver`.
//!
//! Threading (Q1 spike): `snapshot`/`evaluate` may be called from any
//! thread. The command is queued to the window; `BrowserWindow::poll`
//! drains it on the tao main thread, wakes sleeping tabs (D-14), and
//! calls `evaluate_script_with_callback` there. The wry callback only
//! sends its JSON string over the reply channel — it never touches wry.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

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
        self.tx
            .send(DriverCommand { tab, script, reply })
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

impl PageDriver for JsPageDriver {
    fn snapshot(&self, tab: TabId) -> Result<Snapshot, DriverError> {
        // Ensure the prelude exists even if the init script missed this
        // document (error pages aside, those surface as CspBlocked).
        let script = format!(
            "if(!window.__lume_page_driver){{{PRELUDE_JS}}}\nwindow.__lume_page_driver.snapshot()"
        );
        tracing::info!(verb = "snapshot", tab = %tab, "page driver call");
        let body = self.dispatch(tab, script)?;
        let snap = decode_snapshot(&body)?;
        if snap
            .unseen
            .iter()
            .any(|u| matches!(u, super::Unseen::CspBlocked { .. }))
        {
            tracing::info!(verb = "snapshot", tab = %tab, "csp_blocked unseen");
        }
        self.bump_generation(tab);
        Ok(snap)
    }
}
