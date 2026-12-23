use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use tao::dpi::{LogicalSize, PhysicalSize};
use tao::event_loop::EventLoopWindowTarget;
#[cfg(any(
    target_os = "linux",
    target_os = "dragonfly",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd"
))]
use tao::platform::unix::WindowExtUnix;
use tao::window::{Window, WindowBuilder, WindowId};
use wry::http::{Request, Response};
use wry::{Rect, WebView, WebViewBuilder};

#[cfg(any(
    target_os = "linux",
    target_os = "dragonfly",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd"
))]
use wry::WebViewBuilderExtUnix;

use super::address::{display_url, is_secure, resolve_input};
use super::chrome_ipc::{ChromeCommand, ChromeEvent, ShortcutRow, TabInfo, parse_command};
use super::driver::js::{DriverCommand, PRELUDE_JS};
use super::session::{
    Debouncer, SessionSnapshot, SessionWriter, TabRow, default_db_path, load_snapshot_from,
    mark_dirty as session_mark_dirty, spawn_session_writer,
};
use super::shortcuts::{ShortcutAction, cheat_sheet_rows};
use super::sleep::{
    PROBE_JS, SCROLL_JS, decode_probe, decode_scroll, is_sleep_eligible, sleep_threshold,
};
use super::tabs::{TabId, TabModel};
use super::zoom::{ACTUAL_SIZE, next_zoom_in, next_zoom_out, snap_zoom, zoom_factor};

pub const CHROME_HEIGHT: u32 = 80;

const CHROME_HTML: &str = include_str!("../../ui/chrome.html");
const CHROME_CSS: &str = include_str!("../../ui/chrome.css");
const CHROME_JS: &str = include_str!("../../ui/chrome.js");
const ERROR_HTML: &str = include_str!("../../ui/error.html");

/// wry 0.58 exposes no navigation-failure callback (provisional or committed),
/// so a load that never commits within this window is treated as failed.
const COMMIT_TIMEOUT: Duration = Duration::from_secs(10);

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

const NEW_TAB_HTML: &str = r##"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>New Tab</title>
<style>
  :root { --dominant:#ECECEC; --text:#1D1D1F; --text-secondary:#6E6E73; }
  @media (prefers-color-scheme: dark) { :root { --dominant:#232325; --text:#F5F5F7; --text-secondary:#AEAEB2; } }
  body { margin:0; height:100vh; display:flex; flex-direction:column; align-items:center; justify-content:center; gap:8px;
    background:var(--dominant); color:var(--text); font-family:-apple-system,"SF Pro Text","Helvetica Neue",sans-serif; text-align:center; }
  h1 { font-size:20px; font-weight:600; line-height:1.2; margin:0; }
  p { font-size:13px; line-height:1.5; color:var(--text-secondary); margin:0; }
</style></head><body>
<h1>New Tab</h1>
<p>Search or enter an address to get started. Press ⌘L to jump to the address bar.</p>
</body></html>"##;

pub use super::session::WindowKind;

/// One shared non-persistent store per private window (D-15), created once
/// at Shared construction on macOS. Spike finding (01-04 Task 1): wry 0.58.2
/// has NO builder hook to inject a specific WKWebsiteDataStore —
/// `with_incognito(true)` maps to a fresh `nonPersistentDataStore()` per
/// webview (wkwebview/mod.rs match on `attributes.incognito`), and
/// `with_data_store_identifier` is ignored when incognito is on. So private
/// page webviews are built with `with_incognito(true)` (structural guarantee:
/// never the default persistent store). On macOS this shared store is handed
/// to every page webview of the window through a fresh WKWebViewConfiguration
/// (`with_webview_configuration`) at creation; WebKit ignores a store swapped
/// in after init (UAT 2026-12-22).
#[cfg(target_os = "macos")]
type PrivateStore = objc2::rc::Retained<objc2_web_kit::WKWebsiteDataStore>;

/// Store-kind predicate (T-04-02): chosen once per BrowserWindow from its
/// WindowKind, applied to every page builder it spawns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StoreKind {
    DefaultPersistent,
    NonPersistent,
}

pub fn store_kind_for(kind: WindowKind) -> StoreKind {
    match kind {
        WindowKind::Normal => StoreKind::DefaultPersistent,
        WindowKind::Private => StoreKind::NonPersistent,
    }
}

/// Page-webview builder with the store kind for `kind` baked in — no
/// per-tab flag a future edit can forget (reversibility gate 1).
fn page_builder(kind: WindowKind) -> WebViewBuilder<'static> {
    let builder = WebViewBuilder::new();
    match store_kind_for(kind) {
        StoreKind::NonPersistent => builder.with_incognito(true),
        StoreKind::DefaultPersistent => builder,
    }
}

/// Chrome URL carries the window kind as the initial payload so the
/// .private theme/pill are right from first paint, before any IPC event.
fn chrome_url(kind: WindowKind) -> String {
    match kind {
        WindowKind::Private => "lume://chrome/chrome.html?private=1".into(),
        WindowKind::Normal => "lume://chrome/chrome.html".into(),
    }
}

pub fn chrome_bounds(size: PhysicalSize<u32>) -> Rect {
    Rect {
        position: tao::dpi::LogicalPosition::new(0, 0).into(),
        size: tao::dpi::LogicalSize::new(size.width, CHROME_HEIGHT.min(size.height)).into(),
    }
}

/// Cheat-sheet open: chrome grows to full window (page webview NOT resized).
pub fn full_bounds(size: PhysicalSize<u32>) -> Rect {
    Rect {
        position: tao::dpi::LogicalPosition::new(0, 0).into(),
        size: tao::dpi::LogicalSize::new(size.width, size.height).into(),
    }
}

/// D-01/D-03: the page area is the window minus the 80px chrome rect.
pub fn page_bounds(size: PhysicalSize<u32>) -> Rect {
    Rect {
        position: tao::dpi::LogicalPosition::new(0, CHROME_HEIGHT.min(size.height)).into(),
        size: tao::dpi::LogicalSize::new(size.width, size.height.saturating_sub(CHROME_HEIGHT))
            .into(),
    }
}

#[derive(Default)]
struct PageRuntime {
    view: Option<WebView>,
    committed: bool,
    failed_url: Option<String>,
    showing_error: bool,
    load_started: Option<Instant>,
    last_progress: f64,
    last_probe_at: Option<Instant>,
    restore_scroll: Option<f64>,
}

struct State {
    chrome: Option<WebView>,
    window: Option<Arc<Window>>,
    size: PhysicalSize<u32>,
    model: TabModel,
    pages: HashMap<TabId, PageRuntime>,
    cheat_open: bool,
    address_focused: bool,
    close_requested: bool,
    kind: WindowKind,
    #[cfg(target_os = "macos")]
    private_store: Option<PrivateStore>,
    window_id: String,
    writer_tx: Option<std::sync::mpsc::Sender<SessionSnapshot>>,
    debouncer: Debouncer,
    driver_tx: std::sync::mpsc::Sender<DriverCommand>,
    driver_rx: std::sync::mpsc::Receiver<DriverCommand>,
    driver_pending: Vec<PendingDriverCmd>,
    driver_shared: std::sync::Arc<super::driver::js::DriverShared>,
    harness_started: bool,
}

struct PendingDriverCmd {
    cmd: DriverCommand,
    woke: bool,
}

#[derive(Clone)]
struct Shared(Arc<Mutex<State>>);

impl Shared {
    // State is main-thread-affine (wry WebViews are !Send); every access is
    // on the tao main thread, so Arc is used purely as a shared handle.
    #[allow(clippy::arc_with_non_send_sync)]
    fn new(
        window: Arc<Window>,
        size: PhysicalSize<u32>,
        kind: WindowKind,
        writer_tx: Option<std::sync::mpsc::Sender<SessionSnapshot>>,
    ) -> Self {
        let (driver_tx, driver_rx) = std::sync::mpsc::channel();
        Self(Arc::new(Mutex::new(State {
            chrome: None,
            window: Some(window),
            size,
            model: TabModel::new(),
            pages: HashMap::new(),
            cheat_open: false,
            address_focused: false,
            close_requested: false,
            kind,
            #[cfg(target_os = "macos")]
            private_store: make_private_store(kind),
            window_id: uuid::Uuid::new_v4().to_string(),
            writer_tx,
            debouncer: Debouncer::new(Duration::from_secs(1)),
            driver_tx,
            driver_rx,
            driver_pending: Vec::new(),
            driver_shared: std::sync::Arc::new(super::driver::js::DriverShared::default()),
            harness_started: false,
        })))
    }

    fn build_snapshot(state: &State) -> SessionSnapshot {
        let active = state.model.active_id();
        SessionSnapshot {
            window_id: state.window_id.clone(),
            active_tab_id: active.map(|i| i.0),
            tabs: state
                .model
                .tabs()
                .iter()
                .enumerate()
                .map(|(i, t)| TabRow {
                    tab_id: t.id.0,
                    position: i as u64,
                    url: t.url.clone(),
                    title: t.title.clone(),
                    favicon: t.favicon_bytes.clone(),
                    favicon_url: t.favicon.clone(),
                    scroll_y: t.scroll_y,
                    was_active: Some(t.id) == active,
                })
                .collect(),
        }
    }

    /// Single persistence choke point: every mutation site calls this; it
    /// builds the snapshot and goes through the debouncer + private guard
    /// in session.rs. Dispatch happens off-lock (channel send only).
    fn mark_dirty(&self) {
        let dispatch = {
            let mut state = self.0.lock().unwrap();
            if state.kind == WindowKind::Private {
                return;
            }
            let snapshot = Self::build_snapshot(&state);
            let kind = state.kind;
            session_mark_dirty(&mut state.debouncer, kind, snapshot, Instant::now())
        };
        if let Some(snapshot) = dispatch {
            self.dispatch(snapshot);
        }
    }

    fn dispatch(&self, snapshot: SessionSnapshot) {
        if let Some(tx) = self.0.lock().unwrap().writer_tx.clone() {
            let _ = tx.send(snapshot);
        }
    }

    /// Flush any debounced snapshot now (quit path via BrowserWindow::drop).
    fn flush_pending(&self) {
        if self.0.lock().unwrap().kind == WindowKind::Private {
            return; // private windows never had anything enqueued; belt-and-braces
        }
        let pending = self.0.lock().unwrap().debouncer.take_pending();
        if let Some(snapshot) = pending {
            self.dispatch(snapshot);
        }
    }

    fn dispatch_due(&self) {
        let due = self.0.lock().unwrap().debouncer.take_due(Instant::now());
        if let Some(snapshot) = due {
            self.dispatch(snapshot);
        }
    }

    fn emit(&self, event: &ChromeEvent) {
        let Ok(json) = serde_json::to_string(event) else {
            return;
        };
        let state = self.0.lock().unwrap();
        if let Some(chrome) = &state.chrome {
            let _ = chrome.evaluate_script(&format!("window.__lume_receive({json})"));
        }
    }

    fn emit_tabs(&self) {
        let (tabs, active_id) = {
            let state = self.0.lock().unwrap();
            let tabs = state
                .model
                .tabs()
                .iter()
                .map(|t| TabInfo {
                    id: t.id.0,
                    url: t.url.clone(),
                    title: t.title.clone(),
                    favicon: t.favicon.clone(),
                    loading: t.loading,
                    secure: t.secure,
                    zoom: t.zoom,
                    can_go_back: t.can_go_back,
                    can_go_forward: t.can_go_forward,
                    sleeping: t.sleeping,
                })
                .collect();
            (tabs, state.model.active_id().map(|id| id.0))
        };
        self.emit(&ChromeEvent::TabsChanged { tabs, active_id });
    }

    /// Mirror the active tab into the legacy address-bar/progress events.
    fn emit_active(&self) {
        let snapshot = {
            let state = self.0.lock().unwrap();
            let Some(tab) = state.model.active_tab() else {
                return;
            };
            let progress = state.pages.get(&tab.id).map_or(0.0, |p| {
                if p.last_progress < 0.0 {
                    0.0
                } else {
                    p.last_progress
                }
            });
            (
                tab.url.clone(),
                tab.secure,
                tab.title.clone(),
                tab.favicon.clone(),
                tab.loading,
                progress,
                tab.can_go_back,
                tab.can_go_forward,
                tab.zoom,
            )
        };
        let (url, secure, title, favicon, loading, progress, back, forward, zoom) = snapshot;
        self.emit(&ChromeEvent::UrlChanged { url });
        self.emit(&ChromeEvent::SecureStateChanged { secure });
        self.emit(&ChromeEvent::TitleChanged { title });
        self.emit(&ChromeEvent::FaviconChanged { url: favicon });
        self.emit(&ChromeEvent::ProgressChanged {
            progress: loading.then_some(progress),
        });
        self.emit(&ChromeEvent::NavigationStateChanged {
            can_go_back: back,
            can_go_forward: forward,
        });
        self.emit(&ChromeEvent::ZoomChanged { zoom });
    }

    fn sync_visibility(&self) {
        let state = self.0.lock().unwrap();
        let active = state.model.active_id();
        for (id, page) in &state.pages {
            if let Some(view) = &page.view {
                let _ = view.set_visible(Some(*id) == active);
            }
        }
    }

    fn active_id(&self) -> Option<TabId> {
        self.0.lock().unwrap().model.active_id()
    }

    fn tab(&self, id: TabId) -> bool {
        self.0.lock().unwrap().model.get(id).is_some()
    }

    fn tab_url(&self, id: TabId) -> String {
        self.0
            .lock()
            .unwrap()
            .model
            .get(id)
            .map(|t| t.url.clone())
            .unwrap_or_default()
    }

    // ---- tab lifecycle ----

    fn open_tab(&self, focus_address: bool) {
        let (window, size) = {
            let mut state = self.0.lock().unwrap();
            let id = state.model.open();
            state.pages.insert(id, PageRuntime::default());
            (state.window.clone(), state.size)
        };
        let Some(id) = self.active_id() else { return };
        let Some(window) = window else { return };
        match self.create_page(&window, size, id) {
            Ok(view) => {
                let _ = view.set_visible(true);
                self.0.lock().unwrap().pages.get_mut(&id).unwrap().view = Some(view);
            }
            Err(e) => self.log_create_error("failed to create tab webview", e),
        }
        self.sync_visibility();
        self.emit(&ChromeEvent::TabActivated { tab_id: id.0 });
        self.emit_tabs();
        self.emit_active();
        if focus_address {
            self.focus_address_js();
        }
        self.mark_dirty();
    }

    fn create_page(&self, window: &Window, size: PhysicalSize<u32>, id: TabId) -> Result<WebView> {
        let started = self.clone();
        let finished = self.clone();
        let title = self.clone();
        let ipc = self.clone();
        let kind = self.0.lock().unwrap().kind;
        let builder = page_builder(kind);
        // D-15: all tabs of one private window share its non-persistent store. WebKit
        // only honours the store at creation time, so it rides in a fresh configuration.
        #[cfg(target_os = "macos")]
        let builder = match self.0.lock().unwrap().private_store.clone() {
            Some(store) => {
                use wry::WebViewBuilderExtMacos;
                let mtm = objc2::MainThreadMarker::new()
                    .ok_or_else(|| anyhow::anyhow!("page webview created off the main thread"))?;
                let config = unsafe { objc2_web_kit::WKWebViewConfiguration::new(mtm) };
                unsafe { config.setWebsiteDataStore(&store) };
                builder.with_webview_configuration(config)
            }
            None => builder,
        };
        let view = build_child(
            builder
                .with_initialization_script(PRELUDE_JS)
                .with_html(NEW_TAB_HTML)
                .with_background_color((255, 255, 255, 255))
                .with_navigation_handler(|url| {
                    url.starts_with("http://")
                        || url.starts_with("https://")
                        || url.starts_with("file://")
                        || url.starts_with("about:")
                        || url.starts_with("data:")
                })
                .with_document_title_changed_handler(move |t| title.on_title_changed(id, t))
                .with_on_page_load_handler(move |event, _url| match event {
                    wry::PageLoadEvent::Started => started.on_started(id),
                    wry::PageLoadEvent::Finished => finished.on_finished(id),
                })
                .with_ipc_handler(move |request: Request<String>| {
                    ipc.on_page_message(id, request.body());
                }),
            window,
            page_bounds(size),
        )?;
        Ok(view)
    }

    fn close_tab(&self, id: TabId) {
        let outcome = {
            let mut state = self.0.lock().unwrap();
            if state.model.get(id).is_none() {
                return; // T-02-01: unknown ids never reach a wry call.
            }
            state.pages.remove(&id);
            state.model.close(id)
        };
        let _ = outcome;
        if self.0.lock().unwrap().model.should_close_window() {
            // Closing the last tab closes the window; main loop exits on poll.
            self.0.lock().unwrap().close_requested = true;
            self.mark_dirty();
            return;
        }
        self.sync_visibility();
        if let Some(active) = self.active_id() {
            self.emit(&ChromeEvent::TabActivated { tab_id: active.0 });
        }
        self.emit_tabs();
        self.emit_active();
        self.mark_dirty();
    }

    fn activate_tab(&self, id: TabId) {
        // Focus loss: capture the outgoing tab's scroll position (D-14).
        if let Some(prev) = self.active_id().filter(|p| *p != id) {
            self.with_page(prev, |view| {
                let _ = view.evaluate_script(SCROLL_JS);
            });
        }
        // Activating a sleeping tab recreates its webview (SHELL-04).
        if self
            .0
            .lock()
            .unwrap()
            .model
            .get(id)
            .is_some_and(|t| t.sleeping)
        {
            self.wake_tab(id);
        }
        {
            let mut state = self.0.lock().unwrap();
            if !state.model.activate(id) {
                return;
            }
        }
        self.sync_visibility();
        // Reapply stored zoom to the freshly shown webview (sleep/wake path).
        // Bind first: an `if let` scrutinee keeps the guard alive into the body, and with_page re-locks.
        let zoom = self.0.lock().unwrap().model.get(id).map(|t| t.zoom);
        if let Some(z) = zoom {
            self.with_page(id, |view| {
                let _ = view.zoom(zoom_factor(z));
            });
        }
        self.emit(&ChromeEvent::TabActivated { tab_id: id.0 });
        self.emit_tabs();
        self.emit_active();
        self.mark_dirty();
    }

    fn move_tab(&self, id: TabId, to_index: usize) {
        let ok = self.0.lock().unwrap().model.move_tab(id, to_index);
        if ok {
            self.emit_tabs();
            self.mark_dirty();
        }
    }

    fn with_page(&self, id: TabId, f: impl FnOnce(&WebView)) {
        let state = self.0.lock().unwrap();
        if let Some(page) = state.pages.get(&id)
            && let Some(view) = &page.view
        {
            f(view);
        }
    }

    // ---- navigation (active tab unless stated) ----

    /// Private-window errors log the window kind only — never a URL/title
    /// or a wry error that could embed one (T-04-01).
    fn log_create_error(&self, what: &str, e: anyhow::Error) {
        if self.0.lock().unwrap().kind == WindowKind::Private {
            tracing::error!("{what} (private window)");
        } else {
            tracing::error!("{what}: {e}");
        }
    }

    fn navigate(&self, input: &str) {
        let Some(id) = self.active_id() else { return };
        let url = resolve_input(input);
        self.navigate_to(id, url);
    }

    fn navigate_to(&self, id: TabId, url: String) {
        self.load_into(id, url, false);
    }

    /// `from_cache`: wake path — reuse cached document and subresources so a
    /// slept tab paints without waiting on the network (busy links made it seconds).
    fn load_into(&self, id: TabId, url: String, from_cache: bool) {
        let is_active = self.active_id() == Some(id);
        {
            let mut state = self.0.lock().unwrap();
            let Some(tab) = state.model.get_mut(id) else {
                return;
            };
            tab.url = url.clone();
            tab.secure = is_secure(&url);
            tab.loading = true;
            tab.favicon = None;
            tab.title = url::Url::parse(&url)
                .ok()
                .and_then(|u| u.host_str().map(str::to_string))
                .unwrap_or_else(|| display_url(&url));
            if let Some(page) = state.pages.get_mut(&id) {
                page.failed_url = None;
                page.showing_error = false;
                page.committed = false;
                page.load_started = Some(Instant::now());
                page.last_progress = -1.0;
            }
        }
        self.0
            .lock()
            .unwrap()
            .driver_shared
            .note_nav_started(id, &url);
        self.with_page(id, |view| {
            if from_cache {
                load_cached(view, &url);
            } else {
                let _ = view.load_url(&url);
            }
        });
        self.emit_tabs();
        if is_active {
            self.emit_active();
        }
        self.mark_dirty();
    }

    fn reload_tab(&self, id: TabId) {
        if !self.tab(id) {
            return;
        }
        let is_active = self.active_id() == Some(id);
        let failed = {
            let state = self.0.lock().unwrap();
            state
                .pages
                .get(&id)
                .filter(|p| p.showing_error)
                .and_then(|p| p.failed_url.clone())
        };
        if let Some(url) = failed {
            self.navigate_to(id, url);
            return;
        }
        {
            let mut state = self.0.lock().unwrap();
            if let Some(tab) = state.model.get_mut(id) {
                tab.loading = true;
            }
            if let Some(page) = state.pages.get_mut(&id) {
                page.committed = false;
                page.load_started = Some(Instant::now());
                page.last_progress = -1.0;
            }
        }
        let cur = self.tab_url(id);
        self.0
            .lock()
            .unwrap()
            .driver_shared
            .note_nav_started(id, &cur);
        self.with_page(id, |view| {
            let _ = view.reload();
        });
        self.emit_tabs();
        if is_active {
            self.emit_active();
        }
    }

    fn stop_tab(&self, id: TabId) {
        if !self.tab(id) {
            return;
        }
        {
            let state = self.0.lock().unwrap();
            stop_page(state.pages.get(&id).and_then(|p| p.view.as_ref()));
        }
        self.set_loading(id, false);
    }

    fn set_loading(&self, id: TabId, loading: bool) {
        {
            let mut state = self.0.lock().unwrap();
            if let Some(tab) = state.model.get_mut(id) {
                tab.loading = loading;
            }
        }
        self.emit_tabs();
        if self.active_id() == Some(id) {
            self.emit(&ChromeEvent::ProgressChanged {
                progress: loading.then_some(0.0),
            });
        }
    }

    fn fail(&self, id: TabId) {
        let failed = {
            let mut state = self.0.lock().unwrap();
            let Some(tab) = state.model.get_mut(id) else {
                return;
            };
            tab.loading = false;
            tab.title = "Can't reach this page".into();
            tab.favicon = None;
            tab.can_go_back = false;
            tab.can_go_forward = false;
            let url = tab.url.clone();
            if let Some(page) = state.pages.get_mut(&id) {
                page.showing_error = true;
                page.failed_url = Some(url.clone());
                page.load_started = None;
            }
            state.driver_shared.note_load_failed(id);
            url
        };
        let host = url::Url::parse(&failed)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
            .unwrap_or_else(|| failed.clone());
        let html = ERROR_HTML.replace("__LUME_HOST__", &escape_html(&host));
        self.with_page(id, |view| {
            let _ = view.load_html(&html);
        });
        self.emit_tabs();
        if self.active_id() == Some(id) {
            self.emit_active();
            self.emit(&ChromeEvent::ProgressChanged { progress: None });
        }
    }

    fn on_started(&self, id: TabId) {
        if let Some(page) = self.0.lock().unwrap().pages.get_mut(&id) {
            page.committed = true;
        }
    }

    fn on_finished(&self, id: TabId) {
        let is_active = self.active_id() == Some(id);
        {
            let mut state = self.0.lock().unwrap();
            let page = state.pages.get(&id);
            let live_url = page
                .and_then(|p| p.view.as_ref())
                .and_then(|v| v.url().ok())
                .filter(|u| !u.is_empty() && u != "about:blank");
            let (back, forward) = page
                .and_then(|p| p.view.as_ref())
                .map_or((false, false), |v| {
                    (
                        v.can_go_back().unwrap_or(false),
                        v.can_go_forward().unwrap_or(false),
                    )
                });
            let Some(tab) = state.model.get_mut(id) else {
                return;
            };
            tab.loading = false;
            if let Some(url) = live_url {
                tab.secure = is_secure(&url);
                tab.url = url;
            }
            tab.can_go_back = back;
            tab.can_go_forward = forward;
            let finished_url = tab.url.clone();
            if let Some(page) = state.pages.get_mut(&id) {
                page.load_started = None;
            }
            // TOOL-04/05: publish observed Finished to the driver seam.
            state
                .driver_shared
                .note_finished(id, &finished_url, back, forward);
        }
        self.emit_tabs();
        if is_active {
            self.emit_active();
        }
        // Wake/restore: re-apply the saved scroll position once committed.
        let restore = self
            .0
            .lock()
            .unwrap()
            .pages
            .get_mut(&id)
            .and_then(|p| p.restore_scroll.take());
        if let Some(y) = restore {
            self.with_page(id, |view| {
                let _ = view.evaluate_script(&format!("window.scrollTo(0,{y})"));
            });
        }
        self.extract_favicon(id);
        self.mark_dirty();
    }

    fn on_title_changed(&self, id: TabId, title: String) {
        if title.is_empty() {
            return;
        }
        {
            let mut state = self.0.lock().unwrap();
            let Some(tab) = state.model.get_mut(id) else {
                return;
            };
            tab.title = title.clone();
        }
        self.emit_tabs();
        if self.active_id() == Some(id) {
            self.emit(&ChromeEvent::TitleChanged { title });
        }
        self.mark_dirty();
    }

    fn extract_favicon(&self, id: TabId) {
        let script = r#"(()=>{try{const l=document.querySelector('link[rel="icon"],link[rel="shortcut icon"],link[rel="apple-touch-icon"]');window.ipc.postMessage(JSON.stringify({type:"favicon",url:l?l.href:null}));}catch(e){try{window.ipc.postMessage(JSON.stringify({type:"favicon",url:null}));}catch(_){}}})()"#;
        self.with_page(id, |view| {
            let _ = view.evaluate_script(script);
        });
    }

    /// Page IPC dispatch: favicon extraction, sleep probe, scroll capture.
    /// Probe/scroll payloads are hints only — decoded defensively, and a
    /// failed probe simply never sleeps that tab this sweep.
    fn on_page_message(&self, id: TabId, body: &str) {
        #[derive(serde::Deserialize)]
        struct FaviconMsg {
            #[serde(rename = "type")]
            kind: String,
            url: Option<String>,
        }
        if let Ok(msg) = serde_json::from_str::<FaviconMsg>(body)
            && msg.kind == "favicon"
        {
            self.on_favicon_message(id, msg.url);
            return;
        }
        if body.contains("sleep_probe") {
            self.on_probe_result(id, decode_probe(body));
            return;
        }
        if body.contains("scroll_y")
            && let Some(y) = decode_scroll(body)
        {
            {
                let mut state = self.0.lock().unwrap();
                if let Some(tab) = state.model.get_mut(id) {
                    tab.scroll_y = y;
                }
            }
            self.mark_dirty();
            return;
        }
        if parse_command(body) == Some(ChromeCommand::Retry) || body.trim() == "retry" {
            self.reload_tab(id);
        }
    }

    fn on_probe_result(&self, id: TabId, probe: Option<super::sleep::SleepProbe>) {
        let now = Instant::now();
        let eligible = {
            let state = self.0.lock().unwrap();
            let Some(tab) = state.model.get(id) else {
                return;
            };
            let probe = probe.as_ref();
            // Probe is advisory only; its scroll value is a hint (already
            // captured before any drop, order per reversibility gate 2).
            // D-14: a tab being driven is exempt while work is in flight.
            is_sleep_eligible(tab, state.model.active_id(), probe, now)
                && !super::driver::js::blocks_sleep(state.driver_shared.is_driven(id))
                && !state.driver_pending.iter().any(|p| p.cmd.tab == id)
        };
        if let Some(probe) = probe {
            let mut state = self.0.lock().unwrap();
            if let Some(tab) = state.model.get_mut(id) {
                tab.scroll_y = probe.scroll_y;
            }
        }
        if eligible {
            self.sleep_tab(id);
        }
    }

    /// Sleep = drop the WebView (never `set_visible(false)` — that is only
    /// tab-switch flicker). URL/title/favicon/scroll are already in TabState
    /// (probe just refreshed scroll) before the drop.
    fn sleep_tab(&self, id: TabId) {
        let mut state = self.0.lock().unwrap();
        if state.model.active_id() == Some(id) {
            return;
        }
        let Some(tab) = state.model.get_mut(id) else {
            return;
        };
        if tab.sleeping {
            return;
        }
        tab.mark_sleeping();
        tab.loading = false;
        if let Some(page) = state.pages.get_mut(&id) {
            page.view = None; // dropping the WebView is the sleep
            page.committed = false;
            page.load_started = None;
            page.last_probe_at = None;
            page.restore_scroll = None;
        }
        drop(state);
        self.emit_tabs();
        self.mark_dirty();
    }

    /// Recreate a sleeping tab's webview at its saved URL; scroll is
    /// restored after the load commits (on_finished).
    fn wake_tab(&self, id: TabId) {
        let (window, size, url, scroll_y) = {
            let state = self.0.lock().unwrap();
            let Some(tab) = state.model.get(id) else {
                return;
            };
            if !tab.sleeping {
                return;
            }
            (
                state.window.clone(),
                state.size,
                tab.url.clone(),
                tab.scroll_y,
            )
        };
        let Some(window) = window else { return };
        match self.create_page(&window, size, id) {
            Ok(view) => {
                let _ = view.set_visible(false);
                let mut state = self.0.lock().unwrap();
                if let Some(t) = state.model.get_mut(id) {
                    t.mark_awake();
                }
                let page = state.pages.entry(id).or_default();
                page.view = Some(view);
                if scroll_y > 0.0 && !url.is_empty() {
                    page.restore_scroll = Some(scroll_y);
                }
            }
            Err(e) => self.log_create_error("failed to recreate sleeping tab webview", e),
        }
        if !url.is_empty() {
            // Waking reloads the same page: keep its known title/favicon instead of
            // navigate_to's host placeholder, which stuck if the tab slept again first.
            let saved = self
                .0
                .lock()
                .unwrap()
                .model
                .get(id)
                .map(|t| (t.title.clone(), t.favicon.clone()));
            self.load_into(id, url, true);
            if let Some((title, favicon)) = saved
                && let Some(tab) = self.0.lock().unwrap().model.get_mut(id)
            {
                tab.title = title;
                tab.favicon = favicon;
            }
            if self.active_id() == Some(id) {
                self.emit_active();
            }
        }
        self.sync_visibility();
        self.emit_tabs();
    }

    /// Periodic sweep (main thread, from poll): probe tabs inactive past
    /// the threshold. Media/dirty tabs are re-probed at most every 5s;
    /// clean eligible tabs sleep on the probe reply.
    fn sweep_sleep_eligible(&self) {
        let now = Instant::now();
        let threshold = sleep_threshold();
        let candidates: Vec<TabId> = {
            let state = self.0.lock().unwrap();
            let active = state.model.active_id();
            state
                .model
                .tabs()
                .iter()
                .filter(|t| {
                    !t.sleeping
                        && t.live
                        && Some(t.id) != active
                        && now.duration_since(t.last_active_at) >= threshold
                        // D-14: never probe-sleep a tab being driven.
                        && !state.driver_shared.is_driven(t.id)
                        && !state.driver_pending.iter().any(|p| p.cmd.tab == t.id)
                })
                .filter(|t| {
                    state.pages.get(&t.id).is_some_and(|p| {
                        p.view.is_some()
                            && p.last_probe_at
                                .is_none_or(|at| now.duration_since(at) >= Duration::from_secs(5))
                    })
                })
                .map(|t| t.id)
                .collect()
        };
        for id in candidates {
            if let Some(page) = self.0.lock().unwrap().pages.get_mut(&id) {
                page.last_probe_at = Some(now);
            }
            self.with_page(id, |view| {
                let _ = view.evaluate_script(PROBE_JS);
            });
        }
    }

    fn on_favicon_message(&self, id: TabId, url: Option<String>) {
        {
            let mut state = self.0.lock().unwrap();
            let Some(tab) = state.model.get_mut(id) else {
                return;
            };
            tab.favicon = url.filter(|s| !s.is_empty());
        }
        self.emit_tabs();
        if self.active_id() == Some(id) {
            let fav = self
                .0
                .lock()
                .unwrap()
                .model
                .get(id)
                .and_then(|t| t.favicon.clone());
            self.emit(&ChromeEvent::FaviconChanged { url: fav });
        }
    }

    // ---- zoom ----

    fn set_zoom(&self, id: TabId, percent: f64) {
        if !percent.is_finite() {
            return;
        }
        let snapped = snap_zoom(percent);
        {
            let mut state = self.0.lock().unwrap();
            let Some(tab) = state.model.get_mut(id) else {
                return;
            };
            tab.zoom = snapped;
        }
        self.with_page(id, |view| {
            let _ = view.zoom(zoom_factor(snapped));
        });
        self.emit_tabs();
        if self.active_id() == Some(id) {
            self.emit(&ChromeEvent::ZoomChanged { zoom: snapped });
        }
    }

    fn zoom_step(&self, in_step: bool) {
        let (Some(id), Some(current)) = (
            self.active_id(),
            self.active_id()
                .and_then(|id| self.0.lock().unwrap().model.get(id).map(|t| t.zoom)),
        ) else {
            return;
        };
        let next = if in_step {
            next_zoom_in(current)
        } else {
            next_zoom_out(current)
        };
        self.set_zoom(id, next);
    }

    // ---- cheat sheet ----

    pub fn is_cheat_open(&self) -> bool {
        self.0.lock().unwrap().cheat_open
    }

    fn toggle_cheat_sheet(&self) {
        if self.is_cheat_open() {
            self.close_cheat_sheet();
        } else {
            self.open_cheat_sheet();
        }
    }

    fn open_cheat_sheet(&self) {
        let size = {
            let mut state = self.0.lock().unwrap();
            if state.cheat_open {
                return;
            }
            state.cheat_open = true;
            state.size
        };
        {
            let state = self.0.lock().unwrap();
            if let Some(chrome) = &state.chrome {
                let _ = chrome.set_bounds(full_bounds(size));
            }
        }
        // Child webviews stack page-over-chrome; hide the page so the grown chrome overlay is visible.
        if let Some(id) = self.active_id() {
            self.with_page(id, |view| {
                let _ = view.set_visible(false);
            });
        }
        let rows = cheat_sheet_rows()
            .into_iter()
            .map(|r| ShortcutRow {
                glyph: r.glyph,
                label: r.label,
            })
            .collect();
        self.emit(&ChromeEvent::CheatSheetOpened { rows });
    }

    fn close_cheat_sheet(&self) {
        let (size, was_address_focus) = {
            let mut state = self.0.lock().unwrap();
            if !state.cheat_open {
                return;
            }
            state.cheat_open = false;
            (state.size, state.address_focused)
        };
        {
            let state = self.0.lock().unwrap();
            if let Some(chrome) = &state.chrome {
                let _ = chrome.set_bounds(chrome_bounds(size));
            }
        }
        self.emit(&ChromeEvent::CheatSheetClosed);
        if let Some(id) = self.active_id() {
            self.with_page(id, |view| {
                let _ = view.set_visible(true);
            });
        }
        if was_address_focus {
            self.focus_address_js();
        } else if let Some(id) = self.active_id() {
            self.with_page(id, |view| {
                let _ = view.focus();
            });
        }
    }

    fn focus_address_js(&self) {
        let state = self.0.lock().unwrap();
        if let Some(chrome) = &state.chrome {
            let _ = chrome
                .evaluate_script("window.__lume_focus_address && window.__lume_focus_address()");
        }
    }

    // ---- command dispatch ----

    fn handle_command(&self, cmd: ChromeCommand) {
        match cmd {
            ChromeCommand::Navigate { input } => self.navigate(&input),
            ChromeCommand::Reload | ChromeCommand::Retry => {
                if let Some(id) = self.active_id() {
                    self.reload_tab(id);
                }
            }
            ChromeCommand::Stop => {
                if let Some(id) = self.active_id() {
                    self.stop_tab(id);
                }
            }
            ChromeCommand::Back => {
                if let Some(id) = self.active_id() {
                    self.with_page(id, |v| {
                        let _ = v.go_back();
                    });
                }
            }
            ChromeCommand::Forward => {
                if let Some(id) = self.active_id() {
                    self.with_page(id, |v| {
                        let _ = v.go_forward();
                    });
                }
            }
            ChromeCommand::FocusAddressBar => self.focus_address_js(),
            ChromeCommand::NewTab => self.open_tab(true),
            ChromeCommand::CloseTab { tab_id } => self.close_tab(TabId(tab_id)),
            ChromeCommand::ActivateTab { tab_id } => self.activate_tab(TabId(tab_id)),
            ChromeCommand::MoveTab { tab_id, to_index } => self.move_tab(TabId(tab_id), to_index),
            ChromeCommand::PreviousTab => self.step_tab(false),
            ChromeCommand::NextTab => self.step_tab(true),
            ChromeCommand::ZoomIn => self.zoom_step(true),
            ChromeCommand::ZoomOut => self.zoom_step(false),
            ChromeCommand::SetZoom { percent } => {
                if let Some(id) = self.active_id() {
                    self.set_zoom(id, percent);
                }
            }
            ChromeCommand::ToggleShortcuts => self.toggle_cheat_sheet(),
            ChromeCommand::CloseShortcuts => self.close_cheat_sheet(),
            ChromeCommand::AddressFocusChanged { focused } => {
                self.0.lock().unwrap().address_focused = focused;
            }
        }
    }

    fn step_tab(&self, next: bool) {
        let next_id = {
            let mut state = self.0.lock().unwrap();
            if next {
                state.model.activate_next()
            } else {
                state.model.activate_previous()
            }
        };
        if let Some(id) = next_id {
            self.activate_tab(id);
        }
    }

    pub fn execute_action(&self, action: ShortcutAction) {
        match action {
            ShortcutAction::NewTab => self.open_tab(true),
            ShortcutAction::CloseTab => {
                if let Some(id) = self.active_id() {
                    self.close_tab(id);
                }
            }
            ShortcutAction::FocusAddressBar => self.focus_address_js(),
            ShortcutAction::Reload => {
                if let Some(id) = self.active_id() {
                    self.reload_tab(id);
                }
            }
            ShortcutAction::SwitchToTab(n) => {
                let id = self.0.lock().unwrap().model.tab_for_index(n as usize);
                if let Some(id) = id {
                    self.activate_tab(id);
                }
            }
            ShortcutAction::PreviousTab => self.step_tab(false),
            ShortcutAction::NextTab => self.step_tab(true),
            ShortcutAction::ZoomIn => self.zoom_step(true),
            ShortcutAction::ZoomOut => self.zoom_step(false),
            ShortcutAction::ActualSize => {
                if let Some(id) = self.active_id() {
                    self.set_zoom(id, ACTUAL_SIZE);
                }
            }
            // Handled in main.rs (needs the event-loop target to build a
            // whole new tao window); here it is a deliberate no-op.
            ShortcutAction::NewPrivateWindow => {}
            ShortcutAction::ToggleCheatSheet => self.toggle_cheat_sheet(),
        }
    }

    /// True when this window is key and the tab's page webview is its
    /// first responder (trusted-typing precondition, 02-04 fix).
    /// Non-macOS: no CGEvent path exists (AX gate already failed).
    fn page_is_key_first_responder(&self, tab: TabId, window: &Window) -> bool {
        #[cfg(target_os = "macos")]
        {
            use std::ffi::c_void;
            use tao::platform::macos::WindowExtMacOS;
            use wry::WebViewExtMacOS;
            let ns_ptr = window.ns_window() as *const objc2_app_kit::NSWindow;
            if ns_ptr.is_null() {
                return false;
            }
            let ns_window = unsafe { &*ns_ptr };
            if !ns_window.isKeyWindow() {
                return false;
            }
            let Some(first) = ns_window.firstResponder() else {
                return false;
            };
            let first_ptr = objc2::rc::Retained::as_ptr(&first) as *const c_void;
            let mut is_page = false;
            self.with_page(tab, |view| {
                let wv = view.webview();
                let page_ptr = objc2::rc::Retained::as_ptr(&wv) as *const c_void;
                if first_ptr == page_ptr {
                    is_page = true;
                    return;
                }
                // WKWebView may report an internal focus view: accept
                // the first responder when its superview chain reaches
                // the page webview.
                let mut cur = first.downcast::<objc2_app_kit::NSView>().ok();
                while let Some(v) = cur {
                    if objc2::rc::Retained::as_ptr(&v) as *const c_void == page_ptr {
                        is_page = true;
                        break;
                    }
                    // SAFETY: superview() only reads the view hierarchy.
                    cur = unsafe { v.superview() };
                }
            });
            is_page
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (tab, window);
            false
        }
    }

    /// Execute one trusted post on the main thread: re-check the
    /// visible-active-tab and AX gates immediately before posting
    /// (the user can switch tabs between prepare and post), convert
    /// client coords, and post CGEvent input to Lume's own pid only.
    /// Never wakes a sleeping tab.
    fn execute_trusted_post(
        &self,
        tab: TabId,
        post: &super::driver::js::TrustedPost,
    ) -> Result<(), super::driver::DriverError> {
        use super::driver::js::TrustedPost;
        let (visible_active, zoom_percent, size, window) = {
            let state = self.0.lock().unwrap();
            let tab_state = state.model.get(tab);
            let visible = state.model.active_id() == Some(tab)
                && tab_state.is_some_and(|t| !t.sleeping)
                && state.pages.get(&tab).is_some_and(|pg| pg.view.is_some());
            (
                visible,
                tab_state.map(|t| t.zoom).unwrap_or(100.0),
                state.size,
                state.window.clone(),
            )
        };
        if !super::driver::trusted::is_accessibility_trusted() {
            // D-07 explanation in the chrome UI (dismissible notice);
            // the verb still fails typed below with nothing posted.
            self.emit(&ChromeEvent::TrustedInputExplanation);
        }
        super::driver::js::trusted_gate(
            true,
            visible_active,
            super::driver::trusted::is_accessibility_trusted(),
        )?;
        match post {
            TrustedPost::Click { client_x, client_y } => {
                let Some(window) = window else {
                    return Err(super::driver::DriverError::TabNotVisible);
                };
                let origin = window
                    .outer_position()
                    .unwrap_or(tao::dpi::PhysicalPosition::new(0, 0));
                let scale = window.scale_factor();
                let bounds = page_bounds(size).position.to_physical::<f64>(scale);
                let point = super::driver::trusted::client_to_screen(
                    *client_x,
                    *client_y,
                    (bounds.x, bounds.y),
                    (f64::from(origin.x), f64::from(origin.y)),
                    scale,
                    zoom_factor(zoom_percent),
                );
                #[cfg(debug_assertions)]
                eprintln!(
                    "lume trusted click: client=({client_x},{client_y}) bounds=({},{}) origin=({},{}) scale={scale} zoom={} -> point={point:?}",
                    bounds.x,
                    bounds.y,
                    origin.x,
                    origin.y,
                    zoom_factor(zoom_percent),
                );
                // A click posted to an inactive window only activates
                // it (observed: no hit lands); focus our own window
                // and page webview first. Trusted posts only run on
                // the visible active tab, never another app's window.
                window.set_focus();
                self.with_page(tab, |view| {
                    let _ = view.focus();
                });
                super::driver::trusted::trusted_click(point)
            }
            TrustedPost::Type {
                text,
                allow_newline,
            } => {
                let Some(window) = window else {
                    return Err(super::driver::DriverError::TabNotVisible);
                };
                // Keys go to the key window's first responder: focus
                // our window + page webview, then confirm immediately
                // before posting that this window is key and the page
                // webview is first responder. Otherwise post nothing
                // (the text must never land in the address bar or
                // another window).
                window.set_focus();
                self.with_page(tab, |view| {
                    let _ = view.focus();
                });
                if !self.page_is_key_first_responder(tab, &window) {
                    return Err(super::driver::DriverError::TrustedInputUnavailable);
                }
                super::driver::trusted::trusted_type(text, *allow_newline)
            }
        }
    }

    /// Drain queued PageDriver commands on the tao main thread (the
    /// only thread allowed to touch wry). Sleeping tabs are woken
    /// first (D-14) and the command stays pending until the load
    /// settles; trusted posts bypass waking (D-08) and re-check their
    /// gates in `execute_trusted_post`.
    fn run_driver_commands(&self) {
        if self.0.lock().unwrap().driver_shared.take_explain_pending() {
            self.emit(&ChromeEvent::TrustedInputExplanation);
        }
        {
            let mut state = self.0.lock().unwrap();
            state.driver_shared.note_active(state.model.active_id());
            while let Ok(cmd) = state.driver_rx.try_recv() {
                state
                    .driver_pending
                    .push(PendingDriverCmd { cmd, woke: false });
            }
        }
        let pending = std::mem::take(&mut self.0.lock().unwrap().driver_pending);
        let mut keep: Vec<PendingDriverCmd> = Vec::new();
        let mut wake_ids: Vec<TabId> = Vec::new();
        let mut ready: Vec<DriverCommand> = Vec::new();
        let mut trusted_ready: Vec<DriverCommand> = Vec::new();
        for mut p in pending {
            // Expired while queued (sleeping/loading/channel wait): the
            // caller already got Timeout from dispatch, so this command
            // must never reach evaluate_script_with_callback.
            if super::driver::js::deadline_passed(p.cmd.deadline, Instant::now()) {
                let _ = p.cmd.reply.send(Err(super::driver::DriverError::Timeout));
                continue;
            }
            // Trusted posts never wake a sleeping tab (D-08): the
            // main-thread handler re-checks visibility itself.
            if p.cmd.trusted.is_some() {
                trusted_ready.push(p.cmd);
                continue;
            }
            let tab = p.cmd.tab;
            let (exists, sleeping, loading, has_view) = {
                let state = self.0.lock().unwrap();
                match state.model.get(tab) {
                    None => (false, false, false, false),
                    Some(t) => (
                        true,
                        t.sleeping,
                        t.loading,
                        state.pages.get(&tab).is_some_and(|pg| pg.view.is_some()),
                    ),
                }
            };
            if !exists || !has_view && !sleeping {
                let _ = p
                    .cmd
                    .reply
                    .send(Err(super::driver::DriverError::TabNotFound));
                continue;
            }
            if sleeping && !p.woke {
                p.woke = true;
                wake_ids.push(tab);
                keep.push(p);
                continue;
            }
            // Stay pending while asleep (post-wake) or loading: evaluating
            // mid-load hits the interim document and its callback may
            // never fire. The deadline check above bounds this wait.
            if sleeping || loading {
                keep.push(p);
                continue;
            }
            ready.push(p.cmd);
        }
        for id in wake_ids {
            self.wake_tab(id);
        }
        for cmd in trusted_ready {
            let result = match &cmd.trusted {
                Some(post) => self.execute_trusted_post(cmd.tab, post),
                None => Err(super::driver::DriverError::TabNotFound),
            };
            let _ = cmd
                .reply
                .send(result.map(|()| "trusted:posted".to_string()));
        }
        for cmd in ready {
            if let Some(nav) = &cmd.nav {
                // TOOL-04: host navigation on the main thread, reusing the
                // Phase 1 load/back/forward paths. Reply once dispatched;
                // the driver then waits on NavShared for Finished.
                let reply_url = match nav {
                    super::driver::js::NavAction::Load(url) => {
                        self.load_into(cmd.tab, url.clone(), false);
                        url.clone()
                    }
                    super::driver::js::NavAction::LoadSameDoc(url) => {
                        self.0
                            .lock()
                            .unwrap()
                            .driver_shared
                            .note_nav_started(cmd.tab, url);
                        let script =
                            format!("location.href = {}", serde_json::to_string(url).unwrap());
                        self.with_page(cmd.tab, |v| {
                            let _ = v.evaluate_script(&script);
                        });
                        url.clone()
                    }
                    super::driver::js::NavAction::Back => {
                        let cur = self.tab_url(cmd.tab);
                        self.0
                            .lock()
                            .unwrap()
                            .driver_shared
                            .note_nav_started(cmd.tab, &cur);
                        self.with_page(cmd.tab, |v| {
                            let _ = v.go_back();
                        });
                        cur
                    }
                    super::driver::js::NavAction::Forward => {
                        let cur = self.tab_url(cmd.tab);
                        self.0
                            .lock()
                            .unwrap()
                            .driver_shared
                            .note_nav_started(cmd.tab, &cur);
                        self.with_page(cmd.tab, |v| {
                            let _ = v.go_forward();
                        });
                        cur
                    }
                };
                let _ = cmd.reply.send(Ok(reply_url));
                continue;
            }
            let err_tx = cmd.reply.clone();
            let reply = cmd.reply;
            self.with_page(cmd.tab, |view| {
                if let Err(e) = view.evaluate_script_with_callback(&cmd.script, move |json| {
                    let _ = reply.send(Ok(json));
                }) {
                    let _ = err_tx.send(Err(super::driver::DriverError::Js(e.to_string())));
                }
            });
        }
        self.0.lock().unwrap().driver_pending = keep;
    }

    /// Returns true when the last tab was closed and the window must close.
    fn poll(&self) -> bool {
        self.run_driver_commands();
        #[cfg(debug_assertions)]
        if super::driver::harness::harness_enabled() && !self.0.lock().unwrap().harness_started {
            self.0.lock().unwrap().harness_started = true;
            let (tx, window, shared) = {
                let state = self.0.lock().unwrap();
                (
                    state.driver_tx.clone(),
                    state.window.clone(),
                    state.driver_shared.clone(),
                )
            };
            if let Some(window) = window {
                let driver = super::driver::JsPageDriver::with_shared(tx, window, shared);
                std::thread::spawn(move || super::driver::harness::run_harness(driver));
            }
        }
        self.dispatch_due();
        self.sweep_sleep_eligible();
        let tab_ids: Vec<TabId> = self.0.lock().unwrap().model.order();
        for id in tab_ids {
            let (deadline_hit, committed) = {
                let mut s = self.0.lock().unwrap();
                let loading = s.model.get(id).is_some_and(|t| t.loading);
                let Some(page) = s.pages.get_mut(&id) else {
                    continue;
                };
                let hit = loading
                    && page
                        .load_started
                        .is_some_and(|t| t.elapsed() >= COMMIT_TIMEOUT);
                if hit && page.committed {
                    page.load_started = Some(Instant::now());
                }
                let committed_now = page.committed;
                // TOOL-04: keep driver history bounds fresh across
                // same-document moves (no Finished event fires there).
                let bounds = page.view.as_ref().map(|view| {
                    (
                        view.can_go_back().unwrap_or(false),
                        view.can_go_forward().unwrap_or(false),
                    )
                });
                if let Some((back, forward)) = bounds {
                    s.driver_shared.note_history_bounds(id, back, forward);
                }
                (hit, committed_now)
            };
            if deadline_hit && !committed {
                self.fail(id);
            }
        }
        // Progress only while loading: estimatedProgress keeps changing after didFinish and would re-arm stop.
        #[cfg(target_os = "macos")]
        if let Some(id) = self.active_id().filter(|id| {
            self.0
                .lock()
                .unwrap()
                .model
                .get(*id)
                .is_some_and(|t| t.loading)
        }) {
            use wry::WebViewExtMacOS;
            let last = self
                .0
                .lock()
                .unwrap()
                .pages
                .get(&id)
                .map_or(-1.0, |p| p.last_progress);
            let progress = {
                let state = self.0.lock().unwrap();
                state
                    .pages
                    .get(&id)
                    .and_then(|p| p.view.as_ref())
                    .map(|page| unsafe { page.webview().estimatedProgress() })
            };
            if let Some(p) = progress
                && (p - last).abs() > 0.01
            {
                if let Some(page) = self.0.lock().unwrap().pages.get_mut(&id) {
                    page.last_progress = p;
                }
                self.emit(&ChromeEvent::ProgressChanged { progress: Some(p) });
            }
        }
        let mut state = self.0.lock().unwrap();
        std::mem::replace(&mut state.close_requested, false)
    }
}

#[cfg(target_os = "macos")]
fn stop_page(page: Option<&WebView>) {
    use wry::WebViewExtMacOS;
    if let Some(page) = page {
        unsafe { page.webview().stopLoading() };
    }
}

/// Load preferring the HTTP cache; WebKit extends the policy to subresources.
#[cfg(target_os = "macos")]
fn load_cached(page: &WebView, url: &str) {
    use objc2_foundation::{NSString, NSURL, NSURLRequest, NSURLRequestCachePolicy};
    use wry::WebViewExtMacOS;
    let Some(ns_url) = NSURL::URLWithString(&NSString::from_str(url)) else {
        let _ = page.load_url(url);
        return;
    };
    let request = NSURLRequest::requestWithURL_cachePolicy_timeoutInterval(
        &ns_url,
        NSURLRequestCachePolicy::ReturnCacheDataElseLoad,
        60.0,
    );
    unsafe { page.webview().loadRequest(&request) };
}

#[cfg(not(target_os = "macos"))]
fn load_cached(page: &WebView, url: &str) {
    // shortcut: no cache-policy load in wry; waking refetches on Windows/Linux until a platform seam exists.
    let _ = page.load_url(url);
}

#[cfg(not(target_os = "macos"))]
fn stop_page(page: Option<&WebView>) {
    // shortcut: wry exposes no stop on this platform yet; about:blank cancels the load.
    if let Some(page) = page {
        let _ = page.load_url("about:blank");
    }
}

/// The one shared non-persistent store for a private window (macOS seam;
/// other platforms rely on wry's per-webview incognito store — see the
/// spike note on [`PrivateStore`]).
#[cfg(target_os = "macos")]
fn make_private_store(kind: WindowKind) -> Option<PrivateStore> {
    if kind != WindowKind::Private {
        return None;
    }
    let mtm = objc2::MainThreadMarker::new()?;
    Some(unsafe { objc2_web_kit::WKWebsiteDataStore::nonPersistentDataStore(mtm) })
}

fn build_child(builder: WebViewBuilder, window: &Window, bounds: Rect) -> Result<WebView> {
    #[cfg(any(
        target_os = "linux",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    ))]
    {
        let _ = bounds;
        let vbox = window
            .default_vbox()
            .expect("tao window must have a default vbox on Unix");
        builder.build_gtk(vbox).map_err(Into::into)
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "dragonfly",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd"
    )))]
    {
        builder
            .with_bounds(bounds)
            .build_as_child(window)
            .map_err(Into::into)
    }
}

fn chrome_protocol(_id: wry::WebViewId, request: Request<Vec<u8>>) -> Response<Cow<'static, [u8]>> {
    let path = request.uri().path();
    let (body, mime) = if path.ends_with("chrome.css") {
        (CHROME_CSS, "text/css")
    } else if path.ends_with("chrome.js") {
        (CHROME_JS, "text/javascript")
    } else {
        (CHROME_HTML, "text/html")
    };
    Response::builder()
        .header("Content-Type", mime)
        .body(Cow::Borrowed(body.as_bytes()))
        .expect("static response headers are valid")
}

/// T-03-03: a restored URL is loadable only if it re-validates as an
/// http/https/file URL with a host (or is empty = new-tab). Anything else
/// (crafted DB rows, `javascript:`…) is skipped, never loaded.
fn valid_restored_url(url: &str) -> bool {
    if url.is_empty() {
        return true;
    }
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    match parsed.scheme() {
        "http" | "https" => parsed.host().is_some(),
        "file" => true,
        _ => false,
    }
}

/// Pure restore planning: order preserved, corrupt/duplicate rows skipped,
/// every tab starts sleeping (caller wakes only the active one, D-13).
fn restore_plan(snapshot: &SessionSnapshot) -> (Vec<super::tabs::TabState>, Option<TabId>) {
    let mut tabs: Vec<super::tabs::TabState> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut rows: Vec<&TabRow> = snapshot.tabs.iter().collect();
    rows.sort_by_key(|r| r.position);
    for row in rows {
        if !seen.insert(row.tab_id) || !valid_restored_url(&row.url) {
            continue;
        }
        let mut tab = super::tabs::TabState::new(TabId(row.tab_id));
        tab.url = row.url.clone();
        tab.title = if row.title.is_empty() {
            "New Tab".into()
        } else {
            row.title.clone()
        };
        tab.favicon = row.favicon_url.clone();
        tab.favicon_bytes = row.favicon.clone();
        tab.scroll_y = if row.scroll_y.is_finite() {
            row.scroll_y.max(0.0)
        } else {
            0.0
        };
        tab.secure = is_secure(&tab.url);
        tab.mark_sleeping();
        tabs.push(tab);
    }
    let active = snapshot
        .active_tab_id
        .map(TabId)
        .filter(|id| tabs.iter().any(|t| t.id == *id))
        .or_else(|| {
            snapshot
                .tabs
                .iter()
                .find(|r| r.was_active)
                .map(|r| TabId(r.tab_id))
                .filter(|id| tabs.iter().any(|t| t.id == *id))
        })
        .or_else(|| tabs.first().map(|t| t.id));
    (tabs, active)
}

impl Shared {
    /// SHELL-05 restore: rebuild the model in stored order; recreate a
    /// webview ONLY for the previously active tab, all others stay sleeping.
    fn restore_session(&self, snapshot: SessionSnapshot) {
        use super::tabs::TabState;
        let (tabs, active): (Vec<TabState>, Option<TabId>) = restore_plan(&snapshot);
        if tabs.is_empty() {
            self.open_tab(false);
            return;
        }
        {
            let mut state = self.0.lock().unwrap();
            for tab in &tabs {
                state.pages.entry(tab.id).or_default();
            }
            state.model.restore(tabs, active);
        }
        if let Some(id) = active {
            self.wake_tab(id);
            let _ = self.0.lock().unwrap().model.activate(id);
            self.emit(&ChromeEvent::TabActivated { tab_id: id.0 });
        }
        self.sync_visibility();
        self.emit_tabs();
        self.emit_active();
        self.mark_dirty();
    }
}

pub struct BrowserWindow {
    #[allow(dead_code)]
    kind: WindowKind,
    window: Arc<Window>,
    shared: Shared,
    writer: Option<SessionWriter>,
}

impl Drop for BrowserWindow {
    fn drop(&mut self) {
        // Quit path: flush the debounced snapshot before the writer joins,
        // so relaunch sees the last state (kill -9 bound: ~1s, see session.rs).
        self.shared.flush_pending();
        if let Some(writer) = self.writer.take() {
            writer.shutdown();
        }
        // Webview handlers hold `Shared`, and `State` holds the webviews: an
        // Arc cycle. Break it so the webviews, private store and tao window
        // are actually freed (the window closes when its last Arc drops).
        // Dropped after unlocking: webview teardown may re-enter handlers.
        let teardown = {
            let mut s = self.shared.0.lock().unwrap();
            #[cfg(target_os = "macos")]
            let store = s.private_store.take();
            #[cfg(not(target_os = "macos"))]
            let store = ();
            (
                s.chrome.take(),
                std::mem::take(&mut s.pages),
                s.window.take(),
                store,
            )
        };
        drop(teardown);
    }
}

/// Open a new private window (⌘⇧N): its own tao window, its own shared
/// non-persistent store, no session writer, no restore (D-15). Called
/// repeatedly for independent private windows.
pub fn open_private_window<T: 'static>(target: &EventLoopWindowTarget<T>) -> Result<BrowserWindow> {
    BrowserWindow::new_with_kind(target, WindowKind::Private)
}

impl BrowserWindow {
    pub fn new<T: 'static>(target: &EventLoopWindowTarget<T>) -> Result<Self> {
        Self::new_with_kind(target, WindowKind::Normal)
    }

    /// Kind is chosen once here and drives store selection, session
    /// persistence, restore, chrome payload and title for the window's
    /// whole life (T-04-02).
    pub fn new_with_kind<T: 'static>(
        target: &EventLoopWindowTarget<T>,
        kind: WindowKind,
    ) -> Result<Self> {
        let title = match kind {
            WindowKind::Normal => "Lume",
            WindowKind::Private => "Lume — Private",
        };
        let window = Arc::new(
            WindowBuilder::new()
                .with_title(title)
                .with_inner_size(LogicalSize::new(1024.0, 768.0))
                .with_min_inner_size(LogicalSize::new(480.0, 320.0))
                .build(target)?,
        );
        let size = window.inner_size();
        // Writer thread spawn + launch restore are NORMAL-window only
        // (tao has no `resumed` handler in 0.38 — see 01-01 deviation;
        // BrowserWindow::new runs at launch). A private window never
        // spawns a writer and never reads the session DB.
        let (writer, db_path) = match kind {
            WindowKind::Normal => {
                let db_path = default_db_path();
                (db_path.clone().map(spawn_session_writer), db_path)
            }
            WindowKind::Private => (None, None),
        };
        let writer_tx = writer.as_ref().and_then(|w| w.sender());
        let shared = Shared::new(window.clone(), size, kind, writer_tx);

        let ipc = shared.clone();
        let chrome = build_child(
            WebViewBuilder::new()
                .with_custom_protocol("lume".into(), chrome_protocol)
                .with_url(chrome_url(kind))
                .with_background_color((236, 236, 236, 255))
                .with_ipc_handler(move |request: Request<String>| {
                    if let Some(cmd) = parse_command(request.body()) {
                        ipc.handle_command(cmd);
                    }
                }),
            &window,
            chrome_bounds(size),
        )?;
        shared.0.lock().unwrap().chrome = Some(chrome);
        shared.emit(&ChromeEvent::WindowKindChanged {
            private: kind == WindowKind::Private,
        });

        let win = Self {
            kind,
            window,
            shared,
            writer,
        };
        if kind == WindowKind::Private {
            win.shared.open_tab(false);
            return Ok(win);
        }
        let restored = db_path
            .as_deref()
            .and_then(load_snapshot_from)
            .filter(|s| !s.tabs.is_empty());
        match restored {
            Some(snapshot) => win.shared.restore_session(snapshot),
            None => win.shared.open_tab(false),
        }
        Ok(win)
    }

    /// Close this tao window without a confirmation (D-15: closing a
    /// private window discards it immediately). tao 0.38 has no
    /// `Window::close`, so macOS closes via the NSWindow seam; other
    /// platforms hide (registry removal + drop finish the job there).
    pub fn request_close(&self) {
        #[cfg(target_os = "macos")]
        {
            use tao::platform::macos::WindowExtMacOS;
            let ns_ptr = self.window.ns_window() as *const objc2_app_kit::NSWindow;
            if !ns_ptr.is_null() {
                let ns_window: &objc2_app_kit::NSWindow = unsafe { &*ns_ptr };
                ns_window.close();
            }
        }
        #[cfg(not(target_os = "macos"))]
        self.window.set_visible(false);
    }

    pub fn window_id(&self) -> WindowId {
        self.window.id()
    }

    pub fn is_focused(&self) -> bool {
        self.window.is_focused()
    }

    pub fn execute_action(&self, action: ShortcutAction) {
        self.shared.execute_action(action);
    }

    pub fn is_cheat_open(&self) -> bool {
        self.shared.is_cheat_open()
    }

    #[allow(dead_code)] // plan-mandated seam for later plans
    pub fn navigate_active(&self, input: &str) {
        self.shared.navigate(input);
    }

    pub fn apply_bounds(&self, size: PhysicalSize<u32>) {
        let mut state = self.shared.0.lock().unwrap();
        state.size = size;
        if let Some(chrome) = &state.chrome {
            let bounds = if state.cheat_open {
                full_bounds(size)
            } else {
                chrome_bounds(size)
            };
            let _ = chrome.set_bounds(bounds);
        }
        for page in state.pages.values() {
            if let Some(view) = &page.view {
                let _ = view.set_bounds(page_bounds(size));
            }
        }
    }

    /// Window-bound PageDriver handle (per-window TabIds).
    #[allow(dead_code)] // 02-02 verb surface
    pub fn page_driver(&self) -> super::driver::JsPageDriver {
        let state = self.shared.0.lock().unwrap();
        super::driver::JsPageDriver::with_shared(
            state.driver_tx.clone(),
            self.window.clone(),
            state.driver_shared.clone(),
        )
    }

    pub fn poll(&self) -> bool {
        self.shared.poll()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounds_math() {
        use tao::dpi::{Position, Size};
        let size = PhysicalSize::new(1024, 768);
        let page = page_bounds(size);
        let (y, w, h) = match (page.position, page.size) {
            (Position::Logical(p), Size::Logical(s)) => (p.y, s.width, s.height),
            _ => panic!("logical bounds expected"),
        };
        assert_eq!((y, w, h), (80.0, 1024.0, 688.0));
        let tiny = page_bounds(PhysicalSize::new(480, 40));
        assert!(matches!(tiny.size, Size::Logical(s) if s.height == 0.0));
        assert!(matches!(chrome_bounds(size).size, Size::Logical(s) if s.height == 80.0));
        assert!(matches!(full_bounds(size).size, Size::Logical(s) if s.height == 768.0));
    }

    fn row(tab_id: u64, position: u64, url: &str, was_active: bool) -> TabRow {
        TabRow {
            tab_id,
            position,
            url: url.into(),
            title: format!("t{tab_id}"),
            favicon: Vec::new(),
            favicon_url: None,
            scroll_y: 10.0,
            was_active,
        }
    }

    #[test]
    fn store_kind_predicate_per_window_kind() {
        // T-04-02: private never gets the persistent store, normal never
        // gets the non-persistent one — decided by kind alone.
        assert_eq!(
            store_kind_for(WindowKind::Private),
            StoreKind::NonPersistent
        );
        assert_eq!(
            store_kind_for(WindowKind::Normal),
            StoreKind::DefaultPersistent
        );
        assert_eq!(
            chrome_url(WindowKind::Private),
            "lume://chrome/chrome.html?private=1"
        );
        assert_eq!(chrome_url(WindowKind::Normal), "lume://chrome/chrome.html");
    }

    #[test]
    fn restore_plan_order_active_and_validation() {
        let snap = SessionSnapshot {
            window_id: "w".into(),
            active_tab_id: Some(2),
            tabs: vec![
                row(2, 1, "https://b.example/", true),
                row(1, 0, "https://a.example/", false),
                row(3, 2, "javascript:alert(1)", false), // corrupt: skipped
                row(1, 3, "https://dup.example/", false), // duplicate id: skipped
                row(4, 4, "", false),                    // new-tab row: kept
            ],
        };
        let (tabs, active) = restore_plan(&snap);
        assert_eq!(
            tabs.iter().map(|t| t.id).collect::<Vec<_>>(),
            vec![TabId(1), TabId(2), TabId(4)]
        );
        assert_eq!(active, Some(TabId(2)));
        // All start sleeping; only the active is woken by the caller.
        assert!(tabs.iter().all(|t| t.sleeping && !t.live));
        assert_eq!(tabs[0].scroll_y, 10.0);
    }

    #[test]
    fn restore_plan_active_fallbacks() {
        // active_tab_id pointing at a skipped row -> was_active row wins.
        let snap = SessionSnapshot {
            window_id: "w".into(),
            active_tab_id: Some(9),
            tabs: vec![
                row(1, 0, "https://a.example/", true),
                row(2, 1, "https://b.example/", false),
            ],
        };
        assert_eq!(restore_plan(&snap).1, Some(TabId(1)));
        // Neither -> first tab.
        let snap2 = SessionSnapshot {
            window_id: "w".into(),
            active_tab_id: None,
            tabs: vec![row(5, 0, "https://a.example/", false)],
        };
        assert_eq!(restore_plan(&snap2).1, Some(TabId(5)));
        // Empty snapshot -> no tabs (caller opens a fresh new-tab).
        let snap3 = SessionSnapshot {
            window_id: "w".into(),
            active_tab_id: None,
            tabs: vec![],
        };
        assert!(restore_plan(&snap3).0.is_empty());
    }
}
