use std::borrow::Cow;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Result;
use tao::dpi::{LogicalSize, PhysicalSize};
use tao::event_loop::EventLoopWindowTarget;
use tao::window::{Window, WindowBuilder, WindowId};
#[cfg(any(target_os = "linux", target_os = "dragonfly", target_os = "freebsd", target_os = "netbsd", target_os = "openbsd"))]
use tao::platform::unix::WindowExtUnix;
use wry::http::{Request, Response};
use wry::{Rect, WebView, WebViewBuilder};

#[cfg(any(target_os = "linux", target_os = "dragonfly", target_os = "freebsd", target_os = "netbsd", target_os = "openbsd"))]
use wry::WebViewBuilderExtUnix;

use super::address::{display_url, is_secure, resolve_input};
use super::chrome_ipc::{ChromeCommand, ChromeEvent, parse_command};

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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowKind {
    Normal,
}

pub fn chrome_bounds(size: PhysicalSize<u32>) -> Rect {
    Rect {
        position: tao::dpi::LogicalPosition::new(0, 0).into(),
        size: tao::dpi::LogicalSize::new(size.width, CHROME_HEIGHT.min(size.height)).into(),
    }
}

/// D-01/D-03: the page area is the window minus the 80px chrome rect.
/// Phase 4's chat column will shrink this further; nothing else computes bounds.
pub fn page_bounds(size: PhysicalSize<u32>) -> Rect {
    Rect {
        position: tao::dpi::LogicalPosition::new(0, CHROME_HEIGHT.min(size.height)).into(),
        size: tao::dpi::LogicalSize::new(
            size.width,
            size.height.saturating_sub(CHROME_HEIGHT),
        )
        .into(),
    }
}

struct State {
    chrome: Option<WebView>,
    page: Option<WebView>,
    loading: bool,
    committed: bool,
    current_url: String,
    failed_url: Option<String>,
    showing_error: bool,
    load_started: Option<Instant>,
    last_progress: f64,
}

#[derive(Clone)]
struct Shared(Arc<Mutex<State>>);

impl Shared {
    // State is main-thread-affine (wry WebViews are !Send); every access is
    // on the tao main thread, so Arc is used purely as a shared handle.
    #[allow(clippy::arc_with_non_send_sync)]
    fn new() -> Self {
        Self(Arc::new(Mutex::new(State {
            chrome: None,
            page: None,
            loading: false,
            committed: false,
            current_url: String::new(),
            failed_url: None,
            showing_error: false,
            load_started: None,
            last_progress: -1.0,
        })))
    }

    fn emit(&self, event: &ChromeEvent) {
        let Ok(json) = serde_json::to_string(event) else { return };
        let state = self.0.lock().unwrap();
        if let Some(chrome) = &state.chrome {
            let _ = chrome.evaluate_script(&format!("window.__lume_receive({json})"));
        }
    }

    fn set_loading(&self, loading: bool, progress: Option<f64>) {
        self.0.lock().unwrap().loading = loading;
        self.emit(&ChromeEvent::ProgressChanged { progress });
    }

    fn navigate(&self, input: &str) {
        let url = resolve_input(input);
        self.navigate_to(url);
    }

    /// E5 error state: keep the failed URL in the address bar, title becomes
    /// "Can't reach this page" with the globe favicon, stop reverts to reload.
    fn fail(&self) {
        let failed = {
            let mut state = self.0.lock().unwrap();
            state.loading = false;
            state.load_started = None;
            state.showing_error = true;
            state.failed_url = Some(state.current_url.clone());
            state.current_url.clone()
        };
        self.emit(&ChromeEvent::ProgressChanged { progress: None });
        self.emit(&ChromeEvent::UrlChanged { url: failed.clone() });
        self.emit(&ChromeEvent::SecureStateChanged { secure: is_secure(&failed) });
        self.emit(&ChromeEvent::TitleChanged { title: "Can't reach this page".into() });
        self.emit(&ChromeEvent::FaviconChanged { url: None });
        let host = url::Url::parse(&failed)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
            .unwrap_or_else(|| failed.clone());
        let html = ERROR_HTML.replace("__LUME_HOST__", &escape_html(&host));
        if let Some(page) = self.0.lock().unwrap().page.as_ref() {
            let _ = page.load_html(&html);
        }
    }

    fn navigate_to(&self, url: String) {
        {
            let mut state = self.0.lock().unwrap();
            state.current_url = url.clone();
            state.failed_url = None;
            state.showing_error = false;
            state.committed = false;
            state.load_started = Some(Instant::now());
            state.last_progress = -1.0;
        }
        self.set_loading(true, Some(0.0));
        self.emit(&ChromeEvent::UrlChanged { url: url.clone() });
        self.emit(&ChromeEvent::SecureStateChanged { secure: is_secure(&url) });
        let host = url::Url::parse(&url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
            .unwrap_or_else(|| display_url(&url));
        self.emit(&ChromeEvent::TitleChanged { title: host });
        self.emit(&ChromeEvent::FaviconChanged { url: None });
        if let Some(page) = &self.0.lock().unwrap().page {
            let _ = page.load_url(&url);
        }
    }

    fn reload(&self) {
        // From the error page: retry the retained failed URL. The error page
        // stays visible until the new load commits (native WKWebView behaviour);
        // a repeat failure re-renders it via poll()'s commit timeout.
        let failed = {
            let state = self.0.lock().unwrap();
            if state.showing_error { state.failed_url.clone() } else { None }
        };
        if let Some(url) = failed {
            self.navigate_to(url);
            return;
        }
        let mut state = self.0.lock().unwrap();
        state.committed = false;
        state.load_started = Some(Instant::now());
        state.last_progress = -1.0;
        drop(state);
        self.set_loading(true, Some(0.0));
        if let Some(page) = &self.0.lock().unwrap().page {
            let _ = page.reload();
        }
    }

    fn stop(&self) {
        stop_page(&self.0.lock().unwrap().page);
        self.on_load_stopped();
    }

    fn on_load_stopped(&self) {
        self.set_loading(false, None);
    }

    fn on_started(&self) {
        self.0.lock().unwrap().committed = true;
    }

    fn on_finished(&self) {
        {
            let mut state = self.0.lock().unwrap();
            state.loading = false;
            state.load_started = None;
            if let Some(page) = &state.page
                && let Ok(url) = page.url()
                && !url.is_empty()
                && url != "about:blank"
            {
                // Internal surfaces report about:blank for load_html pages;
                // keep the host-tracked URL for those.
                state.current_url = url;
            }
        }
        self.emit(&ChromeEvent::ProgressChanged { progress: None });
        let url = self.0.lock().unwrap().current_url.clone();
        self.emit(&ChromeEvent::UrlChanged { url: url.clone() });
        self.emit(&ChromeEvent::SecureStateChanged { secure: is_secure(&url) });
        self.emit_nav_state();
        self.extract_favicon();
    }

    fn on_title_changed(&self, title: String) {
        if !title.is_empty() {
            self.emit(&ChromeEvent::TitleChanged { title });
        }
    }

    fn emit_nav_state(&self) {
        let state = self.0.lock().unwrap();
        let (back, forward) = state.page.as_ref().map_or((false, false), |p| {
            (
                p.can_go_back().unwrap_or(false),
                p.can_go_forward().unwrap_or(false),
            )
        });
        drop(state);
        self.emit(&ChromeEvent::NavigationStateChanged {
            can_go_back: back,
            can_go_forward: forward,
        });
    }

    fn extract_favicon(&self) {
        // Result returns through the page IPC handler: wry's
        // evaluate_script_with_callback requires a Send closure, but the
        // main-thread-affine WebView state is deliberately not Send.
        let script = r#"(()=>{try{const l=document.querySelector('link[rel="icon"],link[rel="shortcut icon"],link[rel="apple-touch-icon"]');window.ipc.postMessage(JSON.stringify({type:"favicon",url:l?l.href:null}));}catch(e){try{window.ipc.postMessage(JSON.stringify({type:"favicon",url:null}));}catch(_){}}})()"#;
        if let Some(page) = self.0.lock().unwrap().page.as_ref() {
            let _ = page.evaluate_script(script);
        }
    }

    fn on_favicon_message(&self, url: Option<String>) {
        self.emit(&ChromeEvent::FaviconChanged {
            url: url.filter(|s| !s.is_empty()),
        });
    }

    fn handle_command(&self, cmd: ChromeCommand) {
        match cmd {
            ChromeCommand::Navigate { input } => self.navigate(&input),
            ChromeCommand::Reload | ChromeCommand::Retry => self.reload(),
            ChromeCommand::Stop => self.stop(),
            ChromeCommand::Back => {
                if let Some(page) = &self.0.lock().unwrap().page {
                    let _ = page.go_back();
                }
            }
            ChromeCommand::Forward => {
                if let Some(page) = &self.0.lock().unwrap().page {
                    let _ = page.go_forward();
                }
            }
            ChromeCommand::FocusAddressBar => {
                if let Some(chrome) = &self.0.lock().unwrap().chrome {
                    let _ = chrome.evaluate_script("window.__lume_focus_address && window.__lume_focus_address()");
                }
            }
        }
    }

    /// Per-tick hook from the main loop: estimated-progress polling on macOS,
    /// plus the navigation-failure timeout (see COMMIT_TIMEOUT).
    fn poll(&self) {
        let (deadline_hit, committed) = {
            let mut s = self.0.lock().unwrap();
            let hit = s.loading
                && s.load_started.is_some_and(|t| t.elapsed() >= COMMIT_TIMEOUT);
            if hit && s.committed {
                // Content committed; give a slow load another window.
                s.load_started = Some(Instant::now());
            }
            (hit, s.committed)
        };
        if deadline_hit && !committed {
            self.fail();
            return;
        }
        let (loading, last) = {
            let s = self.0.lock().unwrap();
            (s.loading, s.last_progress)
        };
        if !loading {
            return;
        }
        #[cfg(target_os = "macos")]
        {
            use wry::WebViewExtMacOS;
            let progress = {
                let state = self.0.lock().unwrap();
                state.page.as_ref().map(|page| unsafe { page.webview().estimatedProgress() })
            };
            if let Some(p) = progress
                && (p - last).abs() > 0.01
            {
                self.0.lock().unwrap().last_progress = p;
                self.emit(&ChromeEvent::ProgressChanged { progress: Some(p) });
            }
        }
        #[cfg(not(target_os = "macos"))]
        let _ = last;
    }
}

#[cfg(target_os = "macos")]
fn stop_page(page: &Option<WebView>) {
    use wry::WebViewExtMacOS;
    if let Some(page) = page {
        unsafe { page.webview().stopLoading() };
    }
}

#[cfg(not(target_os = "macos"))]
fn stop_page(page: &Option<WebView>) {
    // shortcut: wry exposes no stop on this platform yet; about:blank cancels the load.
    if let Some(page) = page {
        let _ = page.load_url("about:blank");
    }
}

fn build_child(
    builder: WebViewBuilder,
    window: &Window,
    bounds: Rect,
) -> Result<WebView> {
    #[cfg(any(target_os = "linux", target_os = "dragonfly", target_os = "freebsd", target_os = "netbsd", target_os = "openbsd"))]
    {
        let _ = bounds;
        let vbox = window
            .default_vbox()
            .expect("tao window must have a default vbox on Unix");
        builder.build_gtk(vbox).map_err(Into::into)
    }
    #[cfg(not(any(target_os = "linux", target_os = "dragonfly", target_os = "freebsd", target_os = "netbsd", target_os = "openbsd")))]
    {
        builder.with_bounds(bounds).build_as_child(window).map_err(Into::into)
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

pub struct BrowserWindow {
    #[allow(dead_code)]
    kind: WindowKind,
    window: Window,
    shared: Shared,
}

impl BrowserWindow {
    pub fn new<T: 'static>(target: &EventLoopWindowTarget<T>) -> Result<Self> {
        let window = WindowBuilder::new()
            .with_title("Lume")
            .with_inner_size(LogicalSize::new(1024.0, 768.0))
            .with_min_inner_size(LogicalSize::new(480.0, 320.0))
            .build(target)?;
        let size = window.inner_size();
        let shared = Shared::new();

        let ipc = shared.clone();
        let chrome = build_child(
            WebViewBuilder::new()
                .with_custom_protocol("lume".into(), chrome_protocol)
                .with_url("lume://chrome/chrome.html")
                .with_background_color((236, 236, 236, 255))
                .with_ipc_handler(move |request: Request<String>| {
                    if let Some(cmd) = parse_command(request.body()) {
                        ipc.handle_command(cmd);
                    }
                }),
            &window,
            chrome_bounds(size),
        )?;

        let page_shared = shared.clone();
        let title_shared = shared.clone();
        let page_ipc = shared.clone();
        let page = build_child(
            WebViewBuilder::new()
                .with_html(NEW_TAB_HTML)
                .with_background_color((255, 255, 255, 255))
                .with_navigation_handler(|url| {
                    // Bundled surfaces and real navigations only; block odd schemes.
                    url.starts_with("http://")
                        || url.starts_with("https://")
                        || url.starts_with("file://")
                        || url.starts_with("about:")
                        || url.starts_with("data:")
                })
                .with_document_title_changed_handler(move |title| {
                    title_shared.on_title_changed(title);
                })
                .with_on_page_load_handler(move |event, _url| match event {
                    wry::PageLoadEvent::Started => page_shared.on_started(),
                    wry::PageLoadEvent::Finished => page_shared.on_finished(),
                })
                .with_ipc_handler(move |request: Request<String>| {
                    #[derive(serde::Deserialize)]
                    struct FaviconMsg {
                        #[serde(rename = "type")]
                        kind: String,
                        url: Option<String>,
                    }
                    if let Ok(msg) = serde_json::from_str::<FaviconMsg>(request.body())
                        && msg.kind == "favicon"
                    {
                        page_ipc.on_favicon_message(msg.url);
                        return;
                    }
                    if parse_command(request.body()) == Some(ChromeCommand::Retry)
                        || request.body().trim() == "retry"
                    {
                        page_ipc.reload();
                    }
                }),
            &window,
            page_bounds(size),
        )?;

        {
            let mut state = shared.0.lock().unwrap();
            state.chrome = Some(chrome);
            state.page = Some(page);
        }
        Ok(Self {
            kind: WindowKind::Normal,
            window,
            shared,
        })
    }

    pub fn window_id(&self) -> WindowId {
        self.window.id()
    }

    pub fn handle_chrome_command(&self, cmd: ChromeCommand) {
        self.shared.handle_command(cmd);
    }

    #[allow(dead_code)] // plan-mandated seam for later plans
    pub fn navigate_active(&self, input: &str) {
        self.shared.navigate(input);
    }

    pub fn apply_bounds(&self, size: PhysicalSize<u32>) {
        let state = self.shared.0.lock().unwrap();
        if let Some(chrome) = &state.chrome {
            let _ = chrome.set_bounds(chrome_bounds(size));
        }
        if let Some(page) = &state.page {
            let _ = page.set_bounds(page_bounds(size));
        }
    }

    pub fn focus_address_bar(&self) {
        self.shared.handle_command(ChromeCommand::FocusAddressBar);
    }

    pub fn poll(&self) {
        self.shared.poll();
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
    }
}
