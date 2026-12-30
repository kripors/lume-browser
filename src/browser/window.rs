use std::borrow::Cow;
use std::collections::{HashMap, VecDeque};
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

use super::address::{display_url, is_secure, resolve_input_with};
use super::chrome_ipc::{
    AgentGroupInfo, BookmarkBarItem, ChromeCommand, ChromeEvent, GroupInfo, PinInfo, ShortcutRow,
    TabInfo, parse_command,
};
#[cfg(target_os = "macos")]
use super::driver::js::CONTENT_WORLD_NAME;
use super::driver::js::DriverCommand;
#[cfg(not(windows))]
use super::driver::js::PRELUDE_JS;
#[cfg(any(target_os = "macos", windows))]
use super::driver::js::RECORDER_JS;
use super::pages_ipc::{
    self, AgentItem, ApiConnectionItem, BookmarkItem, DownloadAction, ExtensionItem, PageCommand,
    PageEvent, Section,
};
use super::session::{
    Debouncer, SessionSnapshot, SessionWriter, TabRow, default_db_path, load_snapshot_from,
    mark_dirty as session_mark_dirty, spawn_session_writer,
};
use super::settings::Settings;
use super::shortcuts::{ShortcutAction, cheat_sheet_rows};
use super::sleep::{
    EDITED_JS, PROBE_JS, SCROLL_JS, decode_probe, decode_scroll, is_sleep_eligible_with,
    never_sleeps, sleep_threshold_for,
};
use super::tab_menu::TabMenuAction;
#[cfg(any(target_os = "macos", windows))]
use super::tab_menu::TabMenuInfo;
use super::tabs::{GroupColor, GroupId, Pin, TabGroup, TabId, TabModel};
use super::zoom::{ACTUAL_SIZE, next_zoom_in, next_zoom_out, snap_zoom, zoom_factor};
use crate::i18n::{tr, trf};

pub const CHROME_HEIGHT: u32 = 88;
pub const BOOKMARKS_BAR_HEIGHT: u32 = 32;
pub const SIDE_WIDTH: u32 = 236;

/// Single source of truth for top-mode chrome height, with or without the
/// bookmarks bar.
pub fn chrome_height(bookmarks_bar: bool) -> u32 {
    if bookmarks_bar {
        CHROME_HEIGHT + BOOKMARKS_BAR_HEIGHT
    } else {
        CHROME_HEIGHT
    }
}

pub fn bookmarks_bar_enabled() -> bool {
    settings_snapshot().bookmarks_bar
}
pub const SIDE_MIN_WINDOW_WIDTH: u32 = 760;
pub const CARD_INSET: f64 = 8.0;
pub const CARD_GAP: f64 = 8.0;
#[cfg(target_os = "macos")]
pub const CARD_RADIUS: f64 = 10.0;
#[cfg(any(not(windows), test))]
const MIN_PAGE_WIDTH: f64 = 160.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TabLayout {
    #[default]
    Top,
    Side,
}

/// Under 760px window width, side mode falls back to tabs on top without
/// changing the stored choice.
pub fn effective_layout(choice: TabLayout, size: PhysicalSize<u32>) -> TabLayout {
    match choice {
        TabLayout::Side if size.width >= SIDE_MIN_WINDOW_WIDTH => TabLayout::Side,
        _ => TabLayout::Top,
    }
}

/// Layout choice lives in `Settings::tabs_side` now.
pub fn load_tab_layout() -> TabLayout {
    if settings_snapshot().tabs_side {
        TabLayout::Side
    } else {
        TabLayout::Top
    }
}

const FRAME_LIGHT: (u8, u8, u8, u8) = (0xE6, 0xE9, 0xF5, 255);
const FRAME_DARK: (u8, u8, u8, u8) = (0x14, 0x18, 0x29, 255);
const FRAME_PRIVATE: (u8, u8, u8, u8) = (0x2E, 0x22, 0x38, 255);

fn effective_ui_theme(setting: &str, system: tao::window::Theme) -> tao::window::Theme {
    match setting {
        "dark" => tao::window::Theme::Dark,
        "light" => tao::window::Theme::Light,
        _ => system,
    }
}

/// Chrome (and native frame) `--dominant` from `ui/themes.css`.
fn chrome_dominant(color_theme: &str, theme: tao::window::Theme) -> (u8, u8, u8, u8) {
    let dark = theme == tao::window::Theme::Dark;
    match (color_theme, dark) {
        ("graphite", false) => (0xE4, 0xE6, 0xEB, 255),
        ("graphite", true) => (0x11, 0x13, 0x17, 255),
        ("forest", false) => (0xDF, 0xEC, 0xE4, 255),
        ("forest", true) => (0x0D, 0x15, 0x11, 255),
        ("sunset", false) => (0xF2, 0xE5, 0xD7, 255),
        ("sunset", true) => (0x17, 0x10, 0x0C, 255),
        ("rose", false) => (0xF1, 0xE1, 0xE8, 255),
        ("rose", true) => (0x17, 0x0F, 0x14, 255),
        (_, false) => FRAME_LIGHT,
        (_, true) => FRAME_DARK,
    }
}

/// Panel and Lume page `--dominant` from `ui/themes.css`.
fn content_dominant(color_theme: &str, theme: tao::window::Theme) -> (u8, u8, u8, u8) {
    let dark = theme == tao::window::Theme::Dark;
    match (color_theme, dark) {
        ("graphite", true) => (0x17, 0x19, 0x1E, 255),
        ("forest", true) => (0x12, 0x1C, 0x17, 255),
        ("sunset", true) => (0x20, 0x17, 0x12, 255),
        ("rose", true) => (0x20, 0x16, 0x1C, 255),
        (_, false) => (0xFF, 0xFF, 0xFF, 255),
        (_, true) => (0x1C, 0x21, 0x36, 255),
    }
}

/// Native window, chrome and frame color for a window kind, color theme and
/// effective interface theme.
pub fn frame_color_for(
    kind: WindowKind,
    color_theme: &str,
    theme: tao::window::Theme,
) -> (u8, u8, u8, u8) {
    match kind {
        WindowKind::Private => FRAME_PRIVATE,
        WindowKind::Normal => chrome_dominant(color_theme, theme),
    }
}

#[cfg(test)]
fn frame_color(kind: WindowKind, theme: tao::window::Theme) -> (u8, u8, u8, u8) {
    frame_color_for(kind, "lume", theme)
}

#[cfg(target_os = "macos")]
fn apply_interface_appearance(wv: &objc2_web_kit::WKWebView, theme: &str) {
    use objc2_app_kit::{
        NSAppearance, NSAppearanceCustomization, NSAppearanceNameAqua, NSAppearanceNameDarkAqua,
    };
    let appearance = match theme {
        "dark" => unsafe { NSAppearance::appearanceNamed(NSAppearanceNameDarkAqua) },
        "light" => unsafe { NSAppearance::appearanceNamed(NSAppearanceNameAqua) },
        _ => None,
    };
    match appearance {
        Some(appearance) => wv.setAppearance(Some(&appearance)),
        None => wv.setAppearance(None),
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
fn apply_interface_appearance(_wv: &(), _theme: &str) {}

#[cfg(target_os = "macos")]
fn set_webview_background(wv: &objc2_web_kit::WKWebView, rgba: (u8, u8, u8, u8)) {
    use objc2_app_kit::NSColor;
    let (r, g, b, a) = rgba;
    let color = NSColor::colorWithSRGBRed_green_blue_alpha(
        f64::from(r) / 255.0,
        f64::from(g) / 255.0,
        f64::from(b) / 255.0,
        f64::from(a) / 255.0,
    );
    let sel = objc2::sel!(setUnderPageBackgroundColor:);
    if wv.respondsToSelector(sel) {
        unsafe {
            let _: () = objc2::msg_send![wv, setUnderPageBackgroundColor: &*color];
        }
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
fn set_webview_background(_wv: &(), _rgba: (u8, u8, u8, u8)) {}

#[cfg(target_os = "macos")]
fn theme_of_appearance(appearance: &objc2_app_kit::NSAppearance) -> tao::window::Theme {
    use objc2_app_kit::{NSAppearanceNameAqua, NSAppearanceNameDarkAqua};
    use objc2_foundation::NSArray;
    let slice = unsafe { [NSAppearanceNameAqua, NSAppearanceNameDarkAqua] };
    let names = NSArray::from_slice(&slice);
    match appearance.bestMatchFromAppearancesWithNames(&names) {
        Some(best) if best.to_string() == "NSAppearanceNameDarkAqua" => tao::window::Theme::Dark,
        _ => tao::window::Theme::Light,
    }
}

#[cfg(target_os = "macos")]
fn initial_macos_theme() -> tao::window::Theme {
    use objc2_app_kit::NSApplication;
    let Some(mtm) = objc2::MainThreadMarker::new() else {
        return tao::window::Theme::Light;
    };
    let appearance = NSApplication::sharedApplication(mtm).effectiveAppearance();
    theme_of_appearance(&appearance)
}

#[cfg(target_os = "macos")]
fn apply_native_window_bg(window: &Window, rgba: (u8, u8, u8, u8)) {
    use tao::platform::macos::WindowExtMacOS;
    let ns_ptr = window.ns_window() as *const objc2_app_kit::NSWindow;
    if ns_ptr.is_null() {
        return;
    }
    let ns_window = unsafe { &*ns_ptr };
    let (r, g, b, a) = rgba;
    let color = objc2_app_kit::NSColor::colorWithSRGBRed_green_blue_alpha(
        f64::from(r) / 255.0,
        f64::from(g) / 255.0,
        f64::from(b) / 255.0,
        f64::from(a) / 255.0,
    );
    ns_window.setBackgroundColor(Some(&color));
}

#[cfg(not(target_os = "macos"))]
fn apply_native_window_bg(window: &Window, rgba: (u8, u8, u8, u8)) {
    window.set_background_color(Some(rgba));
}

/// Clip a WKWebView's backing CALayer to rounded card corners (radius 0 clears clipping).
#[cfg(target_os = "macos")]
fn set_webview_corner_radius(wv: &objc2_web_kit::WKWebView, radius: f64) {
    use objc2_foundation::NSObjectProtocol;
    wv.setWantsLayer(true);
    if let Some(layer) = wv.layer() {
        let _: () = unsafe { objc2::msg_send![&*layer, setCornerRadius: radius] };
        let _: () = unsafe { objc2::msg_send![&*layer, setMasksToBounds: radius > 0.0] };
        if layer.respondsToSelector(objc2::sel!(setCornerCurve:)) {
            let curve = objc2_foundation::ns_string!("continuous");
            let _: () = unsafe { objc2::msg_send![&*layer, setCornerCurve: curve] };
        }
    }
}

fn is_window_fullscreen(window: &Window) -> bool {
    #[cfg(target_os = "macos")]
    {
        use tao::platform::macos::WindowExtMacOS;
        let ns_ptr = window.ns_window() as *const objc2_app_kit::NSWindow;
        let native = if !ns_ptr.is_null() {
            let ns_window = unsafe { &*ns_ptr };
            ns_window
                .styleMask()
                .contains(objc2_app_kit::NSWindowStyleMask::FullScreen)
        } else {
            false
        };
        native || window.fullscreen().is_some() || window.simple_fullscreen()
    }
    #[cfg(not(target_os = "macos"))]
    {
        window.fullscreen().is_some()
    }
}

/// Follow the macOS System Settings preference for title-bar double-click.
#[cfg(target_os = "macos")]
fn perform_titlebar_double_click(ns_window: &objc2_app_kit::NSWindow) {
    use objc2_foundation::{NSString, NSUserDefaults};
    let action = NSUserDefaults::standardUserDefaults()
        .stringForKey(&NSString::from_str("AppleActionOnDoubleClick"))
        .map(|s| s.to_string());
    match action.as_deref() {
        Some("None") => {}
        Some("Minimize") => ns_window.miniaturize(None),
        _ => ns_window.performZoom(None),
    }
}

#[cfg(target_os = "macos")]
use objc2::DefinedClass as _;
#[cfg(target_os = "macos")]
use objc2_foundation::NSObjectProtocol;

#[cfg(target_os = "macos")]
struct AppearanceObserverIvars {
    window: objc2::rc::Retained<objc2_app_kit::NSWindow>,
    shared: Shared,
}

#[cfg(target_os = "macos")]
objc2::define_class!(
    #[unsafe(super(objc2::runtime::NSObject))]
    #[thread_kind = objc2::MainThreadOnly]
    #[ivars = AppearanceObserverIvars]
    struct AppearanceObserver;

    unsafe impl NSObjectProtocol for AppearanceObserver {}

    impl AppearanceObserver {
        #[unsafe(method(observeValueForKeyPath:ofObject:change:context:))]
        fn observe(
            &self,
            key_path: Option<&objc2_foundation::NSString>,
            _object: Option<&objc2::runtime::AnyObject>,
            _change: Option<
                &objc2_foundation::NSDictionary<
                    objc2_foundation::NSKeyValueChangeKey,
                    objc2::runtime::AnyObject,
                >,
            >,
            _context: *mut std::ffi::c_void,
        ) {
            use objc2_app_kit::NSAppearanceCustomization;
            if key_path.is_some_and(|k| {
                k.isEqualToString(objc2_foundation::ns_string!("effectiveAppearance"))
            }) {
                let theme = theme_of_appearance(&self.ivars().window.effectiveAppearance());
                self.ivars().shared.apply_theme(theme);
            }
        }
    }
);

#[cfg(target_os = "macos")]
impl AppearanceObserver {
    fn new(window: &Window, shared: Shared) -> Option<objc2::rc::Retained<Self>> {
        use objc2::MainThreadOnly;
        use objc2_foundation::{
            NSKeyValueObservingOptions, NSObjectNSKeyValueObserverRegistration, ns_string,
        };
        use tao::platform::macos::WindowExtMacOS;

        let mtm = objc2::MainThreadMarker::new()?;
        let ns_ptr = window.ns_window() as *mut objc2_app_kit::NSWindow;
        let ns_window = unsafe { objc2::rc::Retained::retain(ns_ptr) }?;
        let observer = Self::alloc(mtm).set_ivars(AppearanceObserverIvars {
            window: ns_window,
            shared,
        });
        let observer: objc2::rc::Retained<Self> =
            unsafe { objc2::msg_send![super(observer), init] };
        unsafe {
            observer
                .ivars()
                .window
                .addObserver_forKeyPath_options_context(
                    &observer,
                    ns_string!("effectiveAppearance"),
                    NSKeyValueObservingOptions::New,
                    std::ptr::null_mut(),
                );
        }
        Some(observer)
    }
}

#[cfg(target_os = "macos")]
impl Drop for AppearanceObserver {
    fn drop(&mut self) {
        use objc2_foundation::{NSObjectNSKeyValueObserverRegistration, ns_string};
        unsafe {
            self.ivars()
                .window
                .removeObserver_forKeyPath(self, ns_string!("effectiveAppearance"));
        }
    }
}

#[cfg(target_os = "macos")]
struct FullscreenObserverIvars {
    webview: objc2::rc::Retained<objc2_web_kit::WKWebView>,
    tab_id: TabId,
    shared: Shared,
}

#[cfg(target_os = "macos")]
objc2::define_class!(
    #[unsafe(super(objc2::runtime::NSObject))]
    #[thread_kind = objc2::MainThreadOnly]
    #[ivars = FullscreenObserverIvars]
    struct FullscreenObserver;

    unsafe impl NSObjectProtocol for FullscreenObserver {}

    impl FullscreenObserver {
        #[unsafe(method(observeValueForKeyPath:ofObject:change:context:))]
        fn observe(
            &self,
            key_path: Option<&objc2_foundation::NSString>,
            _object: Option<&objc2::runtime::AnyObject>,
            _change: Option<
                &objc2_foundation::NSDictionary<
                    objc2_foundation::NSKeyValueChangeKey,
                    objc2::runtime::AnyObject,
                >,
            >,
            _context: *mut std::ffi::c_void,
        ) {
            if key_path
                .is_some_and(|k| k.isEqualToString(objc2_foundation::ns_string!("fullscreenState")))
            {
                let fs_state = unsafe { self.ivars().webview.fullscreenState() };
                self.ivars()
                    .shared
                    .on_page_fullscreen_changed(self.ivars().tab_id, fs_state);
            }
        }
    }
);

#[cfg(target_os = "macos")]
impl FullscreenObserver {
    fn new(
        webview: objc2::rc::Retained<objc2_web_kit::WKWebView>,
        tab_id: TabId,
        shared: Shared,
    ) -> Option<objc2::rc::Retained<Self>> {
        use objc2::MainThreadOnly;
        use objc2_foundation::{
            NSKeyValueObservingOptions, NSObjectNSKeyValueObserverRegistration, NSObjectProtocol,
            ns_string,
        };

        let mtm = objc2::MainThreadMarker::new()?;
        if !webview.respondsToSelector(objc2::sel!(fullscreenState)) {
            return None;
        }
        let observer = Self::alloc(mtm).set_ivars(FullscreenObserverIvars {
            webview,
            tab_id,
            shared,
        });
        let observer: objc2::rc::Retained<Self> =
            unsafe { objc2::msg_send![super(observer), init] };
        unsafe {
            observer
                .ivars()
                .webview
                .addObserver_forKeyPath_options_context(
                    &observer,
                    ns_string!("fullscreenState"),
                    NSKeyValueObservingOptions::New,
                    std::ptr::null_mut(),
                );
        }
        Some(observer)
    }
}

#[cfg(target_os = "macos")]
impl Drop for FullscreenObserver {
    fn drop(&mut self) {
        use objc2_foundation::{NSObjectNSKeyValueObserverRegistration, ns_string};
        unsafe {
            self.ivars()
                .webview
                .removeObserver_forKeyPath(self, ns_string!("fullscreenState"));
        }
    }
}

/// Idle time after the last bridge call before an agent tab parks
/// (hidden, occlusion detection on) — measured in the addendum.
pub const AGENT_PARK_IDLE: Duration = Duration::from_secs(30);

/// Private WebKit occlusion switch, sent to the WKWebView ONLY (never
/// the NSWindow), behind respondsToSelector:.
#[cfg(target_os = "macos")]
fn set_occlusion_detection(wv: &objc2_web_kit::WKWebView, enabled: bool) {
    use objc2_foundation::NSObjectProtocol;
    let sel = objc2::sel!(_setWindowOcclusionDetectionEnabled:);
    if wv.respondsToSelector(sel) {
        let _: () = unsafe { objc2::msg_send![wv, _setWindowOcclusionDetectionEnabled: enabled] };
    }
}

/// Private WebKit switch: when on, `element.focus()` in the page (page
/// scripts or driver verbs) no longer makes this webview the window's
/// first responder. Refusing in acceptsFirstResponder is not enough:
/// AppKit then hands the keyboard to the window, away from the user.
#[cfg(target_os = "macos")]
fn suppress_page_focus(wv: &objc2_web_kit::WKWebView, suppress: bool) {
    use objc2_foundation::NSObjectProtocol;
    let sel = objc2::sel!(_setShouldSuppressFirstResponderChanges:);
    if wv.respondsToSelector(sel) {
        let _: () =
            unsafe { objc2::msg_send![wv, _setShouldSuppressFirstResponderChanges: suppress] };
    }
}

/// Whether this webview is its window's first responder.
#[cfg(target_os = "macos")]
fn holds_keyboard(wv: &objc2_web_kit::WKWebView) -> bool {
    wv.window()
        .and_then(|w| w.firstResponder())
        .is_some_and(|r| std::ptr::addr_eq(&*r, wv))
}

#[cfg(target_os = "macos")]
fn wkwebview_url(wv: &objc2_web_kit::WKWebView) -> Option<String> {
    unsafe { wv.URL() }
        .and_then(|u| u.absoluteString())
        .map(|s| s.to_string())
}

#[cfg(target_os = "macos")]
fn set_wkwebview_bounds(wv: &objc2_web_kit::WKWebView, bounds: Rect) {
    use objc2_foundation::{NSPoint, NSRect, NSSize};
    let Some(window) = wv.window() else { return };
    let Some(parent) = (unsafe { wv.superview() }) else {
        return;
    };
    let scale = window.backingScaleFactor();
    let (x, y): (i32, i32) = bounds.position.to_logical::<f64>(scale).into();
    let (width, height): (f64, f64) = bounds.size.to_logical::<i32>(scale).into();
    let origin = if parent.isFlipped() {
        NSPoint::new(x as f64, y as f64)
    } else {
        let parent_frame = parent.frame();
        NSPoint::new(x as f64, parent_frame.size.height - y as f64 - height)
    };
    wv.setFrame(NSRect::new(origin, NSSize::new(width, height)));
}

/// What `bridge_last` a linked tab opened by `opener` starts with: agent tabs
/// get `now`, and a user tab whose opener was last acted on by an agent
/// inherits the opener's `bridge_last` (same rule as `run_downloads`, with no
/// 5-second limit).
fn linked_tab_bridge_last(
    for_agent: bool,
    opener_bridge_last: Option<Instant>,
    opener_user_last: Option<Instant>,
    now: Instant,
) -> Option<Instant> {
    if for_agent {
        Some(now)
    } else if opener_bridge_last.is_some() && opener_bridge_last > opener_user_last {
        opener_bridge_last
    } else {
        None
    }
}

/// Decide whether `poll_lume_page` should read the downloads list while the
/// Downloads section is the one shown. Returns `Some(force)` to read or `None`
/// to skip.
fn should_poll_page_downloads(
    was_shown: bool,
    prev_running: usize,
    now_running: usize,
    prev_ver: u64,
    now_ver: u64,
    last_at: Option<Instant>,
) -> Option<bool> {
    if !was_shown {
        return Some(true);
    }
    if now_running == 0 && prev_running > 0 {
        return Some(false);
    }
    if now_running != prev_running || now_ver != prev_ver {
        return Some(false);
    }
    if now_running > 0 && last_at.is_none_or(|at| at.elapsed() >= Duration::from_millis(250)) {
        return Some(false);
    }
    None
}

/// Configuration/environment handed over for a page-opened window; the new
/// webview must be built from it to keep `window.opener`.
#[cfg(target_os = "macos")]
type PopupConfig = objc2::rc::Retained<objc2_web_kit::WKWebViewConfiguration>;
#[cfg(windows)]
type PopupConfig = webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Environment;
#[cfg(not(any(target_os = "macos", windows)))]
type PopupConfig = std::convert::Infallible;

/// Schemes a page may load at top level.
fn page_may_load(url: &str) -> bool {
    ["http://", "https://", "file://", "about:", "data:", "blob:"]
        .iter()
        .any(|scheme| url.starts_with(scheme))
        // Asked for frames too, such as Bitwarden's menu inside a page.
        // WebKit decides which extension pages a site may reach.
        || is_extension_url(url)
}

/// A page that belongs to an extension, like the Bitwarden vault. Agents
/// never see these tabs, and they are not restored.
fn is_extension_url(url: &str) -> bool {
    #[cfg(target_os = "macos")]
    {
        url.starts_with("webkit-extension://")
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = url;
        false
    }
}

/// The tab's own record decides this, set by the host at creation. Never
/// inferred from a URL or anything a page says.
fn is_lume_tab(tab: &super::tabs::TabState) -> bool {
    tab.lume_page
}

fn is_http_url(url: &str) -> bool {
    url::Url::parse(url)
        .map(|u| matches!(u.scheme(), "http" | "https") && u.host().is_some())
        .unwrap_or(false)
}

fn can_pin_in_window(kind: WindowKind, has_writer: bool) -> bool {
    kind == WindowKind::Normal && has_writer
}

fn pin_host(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|u| {
            u.host_str()
                .map(|h| super::settings::strip_www(h).to_string())
        })
        .unwrap_or_else(|| display_url(url))
}

fn pin_away(pin_url: &str, current_url: &str) -> bool {
    let host_of = |s: &str| {
        url::Url::parse(s).ok().and_then(|u| {
            u.host_str()
                .map(|h| super::settings::strip_www(&h.to_ascii_lowercase()).to_string())
        })
    };
    match (host_of(pin_url), host_of(current_url)) {
        (Some(a), Some(b)) => a != b,
        _ => true,
    }
}

fn pin_page_differs(pin_url: &str, current_url: &str) -> bool {
    match (url::Url::parse(pin_url), url::Url::parse(current_url)) {
        (Ok(a), Ok(b)) => a != b,
        _ => pin_url != current_url,
    }
}

fn agent_group_name(
    hub: Option<&super::bridge::ConversationHub>,
    remembered: &HashMap<u64, String>,
    session: u64,
) -> String {
    hub.and_then(|h| h.session_agent_name(session))
        .or_else(|| remembered.get(&session).cloned())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| tr("Agent").to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClosePlan {
    Ignore,
    UnloadPin {
        open_new_tab: bool,
        activate_first: Option<TabId>,
    },
    Remove {
        open_new_tab: bool,
        close_window_keep_pins: bool,
    },
}

/// Pure close decision for a tab: pinned tabs unload instead of removing,
/// and sleeping pinned tabs do not count as open tabs.
fn plan_close_tab(model: &TabModel, id: TabId) -> ClosePlan {
    let Some(tab) = model.get(id) else {
        return ClosePlan::Ignore;
    };
    let other_open_users = model
        .tabs()
        .iter()
        .filter(|t| t.id != id && t.owner.is_user() && !(t.pin.is_some() && t.sleeping))
        .count();
    let agents = model.tabs().iter().filter(|t| !t.owner.is_user()).count();
    let sleeping_pins = model
        .tabs()
        .iter()
        .filter(|t| t.id != id && t.owner.is_user() && t.pin.is_some() && t.sleeping)
        .count();

    if tab.pin.is_some() {
        if other_open_users == 0 {
            return ClosePlan::UnloadPin {
                open_new_tab: true,
                activate_first: None,
            };
        }
        let activate_first = if model.active_id() == Some(id) {
            model.next_after_sleep_pin(id)
        } else {
            None
        };
        return ClosePlan::UnloadPin {
            open_new_tab: false,
            activate_first,
        };
    }

    if tab.owner.is_user() {
        let is_blank_new_tab = tab.url.is_empty() && !is_lume_tab(tab);
        if other_open_users == 0 {
            if agents > 0 {
                return ClosePlan::Remove {
                    open_new_tab: true,
                    close_window_keep_pins: false,
                };
            }
            if sleeping_pins > 0 {
                if is_blank_new_tab {
                    return ClosePlan::Remove {
                        open_new_tab: false,
                        close_window_keep_pins: true,
                    };
                }
                return ClosePlan::Remove {
                    open_new_tab: true,
                    close_window_keep_pins: false,
                };
            }
        }
    }

    ClosePlan::Remove {
        open_new_tab: false,
        close_window_keep_pins: false,
    }
}

/// Tabs an agent may list or touch; extension and Lume page tabs are invisible.
fn agent_sees_tab(tab: &super::tabs::TabState) -> bool {
    !is_extension_url(&tab.url) && !is_lume_tab(tab)
}

fn agent_may_drive(tab: &super::tabs::TabState) -> bool {
    agent_sees_tab(tab)
}

/// Tabs kept in the session file.
fn session_tab_allowed(tab: &super::tabs::TabState) -> bool {
    tab.owner.is_user() && !is_extension_url(&tab.url) && !is_lume_tab(tab)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct VisitFacts {
    private: bool,
    user_tab: bool,
    lume_page: bool,
    extension: bool,
    error_page: bool,
    restored_or_woken: bool,
}

/// Whether a finished load or a same-document move goes into history.
fn should_record_visit(facts: VisitFacts, url: &str) -> bool {
    if facts.private
        || !facts.user_tab
        || facts.lume_page
        || facts.extension
        || facts.error_page
        || facts.restored_or_woken
    {
        return false;
    }
    is_http_url(url)
}

fn page_download_state(state: &str, exists: bool) -> String {
    if state == "done" && !exists {
        "missing".into()
    } else {
        state.into()
    }
}

fn section_title(section: Section) -> String {
    let key = match section {
        Section::History => "History",
        Section::Bookmarks => "Bookmarks",
        Section::Downloads => "Downloads",
        Section::Settings => "Settings",
    };
    tr(key).to_string()
}

fn lume_page_url(section: Section) -> String {
    format!("lume://chrome/pages.html#{}", section.key())
}

#[cfg(target_os = "macos")]
#[derive(Clone)]
struct ResponderRef(objc2::rc::Retained<objc2_app_kit::NSResponder>);

#[cfg(target_os = "macos")]
impl PartialEq for ResponderRef {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::addr_eq(
            objc2::rc::Retained::as_ptr(&self.0),
            objc2::rc::Retained::as_ptr(&other.0),
        )
    }
}

#[cfg(target_os = "macos")]
thread_local! {
    /// Webviews whose page called `window.close()`, drained by `poll`.
    static CLOSED_BY_PAGE: std::cell::RefCell<Vec<objc2::rc::Retained<objc2_web_kit::WKWebView>>> =
        const { std::cell::RefCell::new(Vec::new()) };
    /// Saved keyboard owner per window while a trusted fill holds first responder.
    static SAVED_TRUSTED_RESPONDERS: std::cell::RefCell<
        HashMap<String, super::driver::trusted::SavedResponder<ResponderRef>>,
    > = std::cell::RefCell::new(HashMap::new());
}

/// wry's UI delegate ignores `window.close()`, which would leave sign-in
/// popups open for good. Adds the missing method to its class.
#[cfg(target_os = "macos")]
fn watch_page_close(wv: &objc2_web_kit::WKWebView) {
    use objc2::runtime::{AnyClass, AnyObject, Imp, Sel};
    unsafe extern "C-unwind" fn did_close(
        _this: *mut AnyObject,
        _cmd: Sel,
        wv: *mut objc2_web_kit::WKWebView,
    ) {
        if let Some(wv) = unsafe { objc2::rc::Retained::retain(wv) } {
            CLOSED_BY_PAGE.with_borrow_mut(|closed| closed.push(wv));
        }
    }
    let Some(delegate) = (unsafe { wv.UIDelegate() }) else {
        return;
    };
    let object: &AnyObject = (*delegate).as_ref();
    let class: *const AnyClass = object.class();
    unsafe {
        let imp: Imp = std::mem::transmute::<
            unsafe extern "C-unwind" fn(*mut AnyObject, Sel, *mut objc2_web_kit::WKWebView),
            Imp,
        >(did_close);
        // No-op once added. WebKit caches which methods a delegate has
        // when it is set, so set it again.
        objc2::ffi::class_addMethod(
            class.cast_mut(),
            objc2::sel!(webViewDidClose:),
            imp,
            c"v@:@".as_ptr(),
        );
        wv.setUIDelegate(None);
        wv.setUIDelegate(Some(&delegate));
    }
}

const CHROME_HTML: &str = include_str!("../../ui/chrome.html");
const CHROME_CSS: &str = include_str!("../../ui/chrome.css");
const CHROME_JS: &str = include_str!("../../ui/chrome.js");
const PANEL_HTML: &str = include_str!("../../ui/panel.html");
const PANEL_CSS: &str = include_str!("../../ui/panel.css");
const PANEL_JS: &str = include_str!("../../ui/panel.js");
const ERROR_HTML: &str = include_str!("../../ui/error.html");
const PAGES_HTML: &str = include_str!("../../ui/pages.html");
const PAGES_CSS: &str = include_str!("../../ui/pages.css");
const PAGES_JS: &str = include_str!("../../ui/pages.js");
const THEMES_CSS: &str = include_str!("../../ui/themes.css");

/// wry 0.58 exposes no navigation-failure callback (provisional or committed),
/// so off macOS a load that never commits within this window counts as failed.
#[cfg(not(target_os = "macos"))]
const COMMIT_TIMEOUT: Duration = Duration::from_secs(60);

/// `isLoading` drops for about 1 ms when one load replaces another (every
/// tab wake), so WebKit must stay idle this long before a load counts as over.
#[cfg(any(target_os = "macos", windows))]
const IDLE_GRACE: Duration = Duration::from_millis(250);

/// True once a pending load is over. If it never committed, it failed.
/// WebKit keeps `isLoading` true while a slow server is still answering.
#[cfg(target_os = "macos")]
fn load_ended(page: &mut PageRuntime) -> bool {
    use wry::WebViewExtMacOS;
    let idle = page
        .view
        .as_ref()
        .is_some_and(|v| unsafe { !v.webview().isLoading() });
    if !idle {
        page.idle_since = None;
        return false;
    }
    page.idle_since.get_or_insert_with(Instant::now).elapsed() >= IDLE_GRACE
}

/// The address of the document on screen. None while a load runs: WebKit
/// then reports the address being loaded, not the one being shown.
#[cfg(not(windows))]
fn settled_url(view: &WebView) -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        use wry::WebViewExtMacOS;
        if unsafe { view.webview().isLoading() } {
            return None;
        }
    }
    view.url()
        .ok()
        .filter(|u| !u.is_empty() && u != "about:blank")
}

#[cfg(windows)]
fn load_ended(page: &mut PageRuntime) -> bool {
    if page
        .load_started
        .is_some_and(|t| t.elapsed() >= COMMIT_TIMEOUT)
    {
        return true;
    }
    if page.nav_flags.is_loading() {
        page.idle_since = None;
        return false;
    }
    page.idle_since.get_or_insert_with(Instant::now).elapsed() >= IDLE_GRACE
}

#[cfg(not(any(target_os = "macos", windows)))]
fn load_ended(page: &mut PageRuntime) -> bool {
    page.load_started
        .is_some_and(|t| t.elapsed() >= COMMIT_TIMEOUT)
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// A built-in page with these texts in the interface language.
fn translate_page(html: &str, texts: &[&str]) -> String {
    texts
        .iter()
        .fold(html.to_string(), |html, text| html.replace(text, tr(text)))
}

const NEW_TAB_HTML: &str = r##"<!doctype html>
<html lang="en"><head><meta charset="utf-8"><title>New Tab</title>
<style>
  :root { --dominant:#FFFFFF; --text:#171A2B; --text-secondary:#5C6280; }
  @media (prefers-color-scheme: dark) { :root { --dominant:#1C2136; --text:#EEF0FA; --text-secondary:#A2A9C6; } }
  body { margin:0; height:100vh; display:flex; flex-direction:column; align-items:center; justify-content:center; gap:8px;
    background:var(--dominant); color:var(--text); font-family:-apple-system,"SF Pro Text","Segoe UI","Helvetica Neue",sans-serif; text-align:center; }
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

/// macOS: install the driver prelude as a document-start WKUserScript
/// in the dedicated named content world. Page scripts (page world)
/// cannot read or overwrite anything installed here.
#[cfg(target_os = "macos")]
fn install_driver_world(view: &WebView) {
    use objc2::MainThreadOnly as _;
    use objc2_foundation::NSString;
    use objc2_web_kit::{WKContentWorld, WKUserScript, WKUserScriptInjectionTime};
    use wry::WebViewExtMacOS;
    let Some(mtm) = objc2::MainThreadMarker::new() else {
        return;
    };
    let world =
        unsafe { WKContentWorld::worldWithName(&NSString::from_str(CONTENT_WORLD_NAME), mtm) };
    let userscript = WKUserScript::alloc(mtm);
    let script = unsafe {
        WKUserScript::initWithSource_injectionTime_forMainFrameOnly_inContentWorld(
            userscript,
            &NSString::from_str(PRELUDE_JS),
            WKUserScriptInjectionTime::AtDocumentStart,
            false,
            &world,
        )
    };
    unsafe { view.manager().addUserScript(&script) };
}

/// macOS: evaluate in the isolated driver content world (main frame)
/// and deliver the wry-shaped body: JSON text of the result, or the
/// empty body for null/undefined/throwing scripts (Q1 semantics:
/// `decode_envelope("")` is `Js("empty result")`). Serialization
/// failure is a typed error, never a panic.
#[cfg(target_os = "macos")]
fn eval_in_world(
    wv: &objc2_web_kit::WKWebView,
    script: &str,
    reply: std::sync::mpsc::Sender<Result<String, super::driver::DriverError>>,
    isolated: bool,
    done: impl Fn() + 'static,
) {
    use block2::RcBlock;
    use objc2::AnyThread as _;
    use objc2::runtime::AnyObject;
    use objc2_foundation::{
        NSError, NSJSONSerialization, NSJSONWritingOptions, NSString, NSUTF8StringEncoding,
    };
    use objc2_web_kit::WKContentWorld;
    let Some(mtm) = objc2::MainThreadMarker::new() else {
        let _ = reply.send(Err(super::driver::DriverError::Js(
            "isolated eval: off main thread".into(),
        )));
        return;
    };
    let world =
        unsafe { WKContentWorld::worldWithName(&NSString::from_str(CONTENT_WORLD_NAME), mtm) };
    let handler = RcBlock::new(move |val: *mut AnyObject, _err: *mut NSError| {
        done();
        if val.is_null() {
            let _ = reply.send(Ok(String::new()));
            return;
        }
        let result = unsafe {
            NSJSONSerialization::dataWithJSONObject_options_error(
                &*val,
                NSJSONWritingOptions::FragmentsAllowed,
            )
        };
        match result {
            Ok(data) => {
                let converted =
                    NSString::initWithData_encoding(NSString::alloc(), &data, NSUTF8StringEncoding);
                match converted {
                    Some(s) => {
                        let _ = reply.send(Ok(s.to_string()));
                    }
                    None => {
                        let _ = reply.send(Err(super::driver::DriverError::Js(
                            "isolated eval: result not utf8".into(),
                        )));
                    }
                }
            }
            Err(_) => {
                let _ = reply.send(Err(super::driver::DriverError::Js(
                    "isolated eval: result serialization failed".into(),
                )));
            }
        }
    });
    unsafe {
        if isolated {
            wv.evaluateJavaScript_inFrame_inContentWorld_completionHandler(
                &NSString::from_str(script),
                None,
                &world,
                Some(&handler),
            );
        } else {
            // Debug harness `eval_page`: page's own JS world.
            wv.evaluateJavaScript_completionHandler(&NSString::from_str(script), Some(&handler));
        }
    }
}

/// Chrome URL carries the window kind, initial layout, and initial bookmarks
/// bar state so the theme, layout, and chrome height are right from first paint.
fn chrome_url(kind: WindowKind, layout: TabLayout, bookmarks_bar: bool) -> String {
    let mut params = Vec::new();
    if kind == WindowKind::Private {
        params.push("private=1");
    }
    if layout == TabLayout::Side {
        params.push("side=1");
    }
    if bookmarks_bar {
        params.push("bar=1");
    }
    if params.is_empty() {
        "lume://chrome/chrome.html".into()
    } else {
        format!("lume://chrome/chrome.html?{}", params.join("&"))
    }
}

#[cfg(any(not(windows), test))]
pub fn chrome_bounds(size: PhysicalSize<u32>, layout: TabLayout, bookmarks_bar: bool) -> Rect {
    match effective_layout(layout, size) {
        TabLayout::Top => Rect {
            position: tao::dpi::LogicalPosition::new(0, 0).into(),
            size: tao::dpi::LogicalSize::new(
                size.width,
                chrome_height(bookmarks_bar).min(size.height),
            )
            .into(),
        },
        TabLayout::Side => Rect {
            position: tao::dpi::LogicalPosition::new(0, 0).into(),
            size: tao::dpi::LogicalSize::new(SIDE_WIDTH.min(size.width), size.height).into(),
        },
    }
}

/// Cheat-sheet open: chrome grows to full window (page webview NOT resized).
#[cfg(any(not(windows), test))]
pub fn full_bounds(size: PhysicalSize<u32>) -> Rect {
    Rect {
        position: tao::dpi::LogicalPosition::new(0, 0).into(),
        size: tao::dpi::LogicalSize::new(size.width, size.height).into(),
    }
}

pub const PANEL_MIN_WIDTH: f64 = 280.0;
pub const PANEL_MAX_WIDTH: f64 = 480.0;
pub const PANEL_DEFAULT_WIDTH: f64 = 360.0;

/// Stored-width clamp applied only when the user drags; the narrow-
/// window display clamp below never writes back to the stored width.
fn clamp_panel_width(width: f64) -> f64 {
    if width.is_finite() {
        width.clamp(PANEL_MIN_WIDTH, PANEL_MAX_WIDTH)
    } else {
        PANEL_DEFAULT_WIDTH
    }
}

/// Displayed panel width: stored clamped to keep ≥160px of page plus
/// frame insets and 8px gap between page and panel; the clamp never
/// writes back to the stored width. 0 when closed.
#[cfg(any(not(windows), test))]
fn displayed_panel_width(
    size: PhysicalSize<u32>,
    panel_open: bool,
    panel_width: f64,
    layout: TabLayout,
) -> f64 {
    if !panel_open {
        return 0.0;
    }
    let left_overhead = match effective_layout(layout, size) {
        TabLayout::Top => CARD_INSET,
        TabLayout::Side => f64::from(SIDE_WIDTH),
    };
    let max =
        (f64::from(size.width) - left_overhead - CARD_GAP - CARD_INSET - MIN_PAGE_WIDTH).max(0.0);
    panel_width.clamp(0.0, PANEL_MAX_WIDTH).min(max)
}

/// Z-order rule for the asserted stacking (test-only path): the panel
/// sits above every page view and directly below chrome.
#[cfg_attr(not(all(target_os = "macos", debug_assertions)), allow(dead_code))]
fn panel_order_ok(panel_pos: usize, chrome_pos: usize, page_positions: &[usize]) -> bool {
    panel_pos + 1 == chrome_pos && page_positions.iter().all(|&p| p < panel_pos)
}

/// The single page-bounds computation (plan Task 4): every tab —
/// active, background agent, woken, popup — goes through here.
/// In top mode, framed by 8px on left/right/bottom below the 88px chrome;
/// in side mode, starts at x=236, y=8 with 8px right/bottom frame inset.
#[cfg(any(not(windows), test))]
pub fn page_bounds_for(
    size: PhysicalSize<u32>,
    panel_open: bool,
    panel_width: f64,
    layout: TabLayout,
    bookmarks_bar: bool,
) -> Rect {
    let layout = effective_layout(layout, size);
    let w = f64::from(size.width);
    let h = f64::from(size.height);
    let panel_w = displayed_panel_width(size, panel_open, panel_width, layout);
    let gap = if panel_w > 0.0 { CARD_GAP } else { 0.0 };
    match layout {
        TabLayout::Top => {
            let top = chrome_height(bookmarks_bar);
            let content_h = (f64::from(size.height.saturating_sub(top)) - CARD_INSET).max(0.0);
            Rect {
                position: tao::dpi::LogicalPosition::new(
                    CARD_INSET.min(w),
                    f64::from(top.min(size.height)),
                )
                .into(),
                size: tao::dpi::LogicalSize::new(
                    (w - 2.0 * CARD_INSET - panel_w - gap).max(0.0),
                    content_h,
                )
                .into(),
            }
        }
        TabLayout::Side => {
            let left = f64::from(SIDE_WIDTH).min(w);
            let content_h = (h - 2.0 * CARD_INSET).max(0.0);
            Rect {
                position: tao::dpi::LogicalPosition::new(left, CARD_INSET.min(h)).into(),
                size: tao::dpi::LogicalSize::new(
                    (w - left - CARD_INSET - panel_w - gap).max(0.0),
                    content_h,
                )
                .into(),
            }
        }
    }
}

/// Panel docked right as a rounded card, with 8px right/bottom frame inset
/// and an 8px gap separating it from the page.
#[cfg(any(not(windows), test))]
pub fn panel_bounds(
    size: PhysicalSize<u32>,
    panel_open: bool,
    panel_width: f64,
    layout: TabLayout,
    bookmarks_bar: bool,
) -> Rect {
    let layout = effective_layout(layout, size);
    let w = f64::from(size.width);
    let h = f64::from(size.height);
    let panel_w = displayed_panel_width(size, panel_open, panel_width, layout);
    let (top, content_h) = match layout {
        TabLayout::Top => {
            let top = chrome_height(bookmarks_bar);
            (
                f64::from(top.min(size.height)),
                (f64::from(size.height.saturating_sub(top)) - CARD_INSET).max(0.0),
            )
        }
        TabLayout::Side => (CARD_INSET.min(h), (h - 2.0 * CARD_INSET).max(0.0)),
    };
    Rect {
        position: tao::dpi::LogicalPosition::new((w - CARD_INSET - panel_w).max(0.0), top).into(),
        size: tao::dpi::LogicalSize::new(panel_w, content_h).into(),
    }
}

impl State {
    fn effective_layout(&self) -> TabLayout {
        #[cfg(windows)]
        {
            let scale = if self.scale_factor.is_finite() && self.scale_factor > 0.0 {
                self.scale_factor
            } else {
                1.0
            };
            let logical = PhysicalSize::new(
                (f64::from(self.size.width) / scale).round() as u32,
                (f64::from(self.size.height) / scale).round() as u32,
            );
            effective_layout(self.tab_layout, logical)
        }
        #[cfg(not(windows))]
        {
            effective_layout(self.tab_layout, self.size)
        }
    }

    fn chrome_expanded(&self) -> bool {
        self.cheat_open || self.suggest.is_open()
    }

    #[cfg(windows)]
    fn windows_rects(&self) -> (Rect, Rect, Rect, TabLayout) {
        super::windows::physical_window_bounds(
            self.size,
            self.scale_factor,
            self.tab_layout,
            self.bookmarks_bar,
            self.panel_open,
            self.panel_width,
            self.home.is_some(),
            self.chrome_expanded(),
        )
    }

    /// The user's own blank tab in front, if any. A page's popup starts
    /// blank too, but belongs to that page.
    fn home_tab(&self) -> Option<TabId> {
        let tab = self.model.active_tab()?;
        let page = self.pages.get(&tab.id)?;
        (self.kind == WindowKind::Normal
            && tab.owner.is_user()
            && !is_lume_tab(tab)
            && (tab.url.is_empty() || tab.url == "about:blank")
            && page.opener.is_none()
            && page.failed_url.is_none())
        .then_some(tab.id)
    }

    fn panel_shown(&self) -> bool {
        self.panel_open || self.home.is_some()
    }

    fn panel_rect(&self) -> Rect {
        #[cfg(windows)]
        {
            self.windows_rects().2
        }
        #[cfg(not(windows))]
        {
            let layout = self.effective_layout();
            if self.home.is_some() {
                page_bounds_for(self.size, false, 0.0, layout, self.bookmarks_bar)
            } else {
                panel_bounds(
                    self.size,
                    self.panel_open,
                    self.panel_width,
                    layout,
                    self.bookmarks_bar,
                )
            }
        }
    }
}

impl PageRuntime {
    fn begin_load(&mut self) {
        self.committed = false;
        self.load_started = Some(Instant::now());
        self.last_progress = -1.0;
        self.history_skip = false;
        #[cfg(any(target_os = "macos", windows))]
        {
            self.idle_since = None;
        }
        #[cfg(windows)]
        {
            self.nav_flags.reset();
        }
    }
}

#[derive(Default)]
struct PageRuntime {
    /// Declared before `view` so Drop unregisters KVO before the WebView drops.
    #[cfg(target_os = "macos")]
    fullscreen_observer: Option<objc2::rc::Retained<FullscreenObserver>>,
    view: Option<WebView>,
    /// True while a video or HTML element inside this page is full screen.
    html_fullscreen: bool,
    /// The webview was made with the extension controller.
    #[cfg(target_os = "macos")]
    extensions: bool,
    committed: bool,
    failed_url: Option<String>,
    showing_error: bool,
    load_started: Option<Instant>,
    /// macOS / Windows: when the engine went idle during an uncommitted load.
    #[cfg(any(target_os = "macos", windows))]
    idle_since: Option<Instant>,
    #[cfg(windows)]
    nav_flags: Arc<super::windows::PageNavFlags>,
    last_progress: f64,
    last_probe_at: Option<Instant>,
    restore_scroll: Option<f64>,
    /// Last bridge call touching this tab (agent stacking/park clock).
    bridge_last: Option<Instant>,
    /// Conversation whose bridge call last touched this tab (for user tabs).
    bridge_conversation: Option<super::bridge::ConversationId>,
    /// Last real click or key press in the page.
    user_last: Option<Instant>,
    /// The tab whose page opened this one.
    opener: Option<TabId>,
    /// Currently stacked un-hidden below the active page (agent tabs).
    stacked: bool,
    /// One load must not enter history (wake, restore).
    history_skip: bool,
}

/// How the panel was opened (focus-return memory, per open).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PanelOpener {
    /// Balloon button click.
    Balloon,
    /// ⌘⇧A shortcut.
    Shortcut,
    /// Summarize button click.
    SummarizeClick,
    /// ⌘⇧S shortcut.
    SummarizeKeyboard,
    /// No opener recorded (close-only paths).
    None,
}

/// Element holding the keyboard when the panel opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PanelPrevFocus {
    Address,
    Page,
    Chrome,
    None,
}

/// Clicking a toolbar button hands the keyboard to the chrome before
/// the panel opens; the user came from the page.
fn focus_before_open(opener: PanelOpener, now: PanelPrevFocus) -> PanelPrevFocus {
    match (opener, now) {
        (PanelOpener::Balloon | PanelOpener::SummarizeClick, PanelPrevFocus::Chrome) => {
            PanelPrevFocus::Page
        }
        _ => now,
    }
}

struct State {
    chrome: Option<WebView>,
    panel: Option<WebView>,
    /// Docked beside the page. On a new tab (`home`) the panel shows
    /// either way and fills the page area.
    panel_open: bool,
    home: Option<TabId>,
    chats: Option<super::chats::ChatStore>,
    /// The conversation on screen, once it has a message.
    chat: Option<super::chats::Chat>,
    /// `chat` was reopened: the next agent process continues its session.
    resume_chat: bool,
    panel_opener: PanelOpener,
    panel_prev_focus: PanelPrevFocus,
    panel_ready: bool,
    panel_early: Vec<String>,
    panel_width: f64,
    /// Per-conversation read-only switch held before the first AcpClient
    /// is spawned, and synced into the new conversation on spawn (S-06).
    pending_read_only: bool,
    /// Last `agent_status` emitted to the panel (deduplicated; re-sent on Ready).
    last_agent_status: Option<super::bridge::AgentStatus>,
    /// Audit drawer state (S-10): refreshes at most once per second while open.
    audit_open: bool,
    audit_last_sent_version: u64,
    audit_last_sent_at: Option<Instant>,
    audit_in_flight: bool,
    audit_tx: std::sync::mpsc::Sender<(u64, Vec<super::audit::AuditEntry>)>,
    audit_rx: std::sync::mpsc::Receiver<(u64, Vec<super::audit::AuditEntry>)>,
    acp_client: Option<crate::acp::client::AcpClient>,
    /// (id, display name) of the agent the live `acp_client` was
    /// spawned with: text emitted for that client's in-flight events
    /// keeps naming that agent, never a newly picked one.
    acp_client_agent: Option<(String, String)>,
    connection: ConnectionState,
    /// What each agent offers and uses, by agent id, once it was asked.
    models: HashMap<String, crate::acp::client::Models>,
    /// The model the user picked for each agent (saved).
    picked_models: HashMap<String, crate::acp::client::ModelItem>,
    acp_runs: AcpRunTracker,
    /// Last prompt that failed to launch (retry-and-send source).
    last_failed_prompt: Option<(String, super::bridge::TurnKind)>,
    runtime: Option<tokio::runtime::Handle>,
    bridge_hub: Option<super::bridge::ConversationHub>,
    bridge_socket: Option<std::path::PathBuf>,
    window: Option<Arc<Window>>,
    size: PhysicalSize<u32>,
    #[cfg(windows)]
    scale_factor: f64,
    #[cfg(windows)]
    private_profile: Option<String>,
    #[cfg(windows)]
    html_fullscreen_entered_window: bool,
    tab_layout: TabLayout,
    bookmarks_bar: bool,
    bookmarks_side_open: bool,
    theme: tao::window::Theme,
    window_fullscreen: bool,
    #[cfg(target_os = "macos")]
    last_mouse_down: Option<objc2::rc::Retained<objc2_app_kit::NSEvent>>,
    model: TabModel,
    pages: HashMap<TabId, PageRuntime>,
    /// Last known display name for each agent owner session.
    agent_names: HashMap<u64, String>,
    cheat_open: bool,
    suggest: super::suggest::SuggestState,
    external_access: bool,
    address_focused: bool,
    close_requested: bool,
    kind: WindowKind,
    #[cfg(target_os = "macos")]
    private_store: Option<PrivateStore>,
    /// Last blocker state sent to the toolbar; `None` sends it again.
    #[cfg(target_os = "macos")]
    blocker_sent: Option<Option<bool>>,
    #[cfg(any(target_os = "macos", windows))]
    downloads_sent: Option<super::downloads::Summary>,
    /// The one Lume page tab of this window and the section it shows.
    lume_page: Option<(TabId, Section)>,
    /// Optional Settings anchor to scroll to on the next section message.
    lume_anchor: Option<String>,
    /// Last star state sent to the chrome.
    bookmark_sent: Option<(bool, bool)>,
    /// Last bookmarks bar snapshot sent to the chrome.
    bookmarks_bar_sent: Option<(bool, Vec<BookmarkBarItem>)>,
    lume_ext_sent: Option<Vec<ExtensionItem>>,
    lume_downloads_sig: Option<String>,
    lume_downloads_at: Option<Instant>,
    lume_downloads_shown: bool,
    lume_downloads_running: usize,
    lume_downloads_ver: u64,
    /// Address the Lume page asked to open in its own place. It waits for
    /// the main loop: the swap drops the webview that is still calling.
    lume_open: Option<(TabId, String)>,
    window_id: String,
    writer_tx: Option<std::sync::mpsc::Sender<SessionSnapshot>>,
    debouncer: Debouncer,
    driver_tx: std::sync::mpsc::Sender<DriverCommand>,
    driver_rx: std::sync::mpsc::Receiver<DriverCommand>,
    driver_pending: Vec<PendingDriverCmd>,
    driver_shared: std::sync::Arc<super::driver::js::DriverShared>,
    /// Plain-data tab mirror for bridge threads (never touches wry).
    bridge_tabs: std::sync::Arc<std::sync::Mutex<Vec<super::bridge::BridgeTabInfo>>>,
    #[cfg(debug_assertions)]
    harness_started: bool,
}

/// Per-window count of prompts handed to the current ACP client and
/// their terminal events. Terminal events arrive in prompt order, so
/// a stale TurnStopped/TurnFinished for turn N must not flip the
/// panel out of turn N+1 (sent during Stopping): when a newer prompt
/// is already outstanding the stale terminal event is suppressed
/// host-side. Texts of prompts still outstanding when the process
/// dies (escalation kill, crash) are relaunched on a fresh client so
/// a message sent during Stopping is never lost.
#[derive(Default)]
struct AcpRunTracker {
    sent: u64,
    done: u64,
    /// Highest terminal sequence processed: tool/text events at or
    /// below it belong to a finished turn and are dropped even when
    /// they arrive in a later drain batch.
    seq_floor: u64,
    /// (prompt text, turn kind): a summary prompt relaunched after
    /// process death keeps its Summary kind.
    texts: VecDeque<(String, super::bridge::TurnKind)>,
    new_line_pending: bool,
}

impl AcpRunTracker {
    fn on_send(&mut self, text: String, kind: super::bridge::TurnKind) {
        self.sent += 1;
        self.texts.push_back((text, kind));
    }

    /// A turn (message or summary) is currently running.
    fn running(&self) -> bool {
        self.sent > self.done
    }

    /// Record one terminal event; true = suppress (a newer prompt is
    /// already outstanding, this end belongs to an older turn).
    fn on_terminal(&mut self) -> bool {
        if self.done < self.sent {
            self.done += 1;
            self.texts.pop_front();
            self.done < self.sent
        } else {
            false
        }
    }

    /// A newer prompt waits behind the running one, so text arriving
    /// now belongs to the older, stopped turn.
    fn is_stale_text(&self) -> bool {
        self.sent - self.done > 1
    }

    fn reset(&mut self) {
        self.sent = 0;
        self.done = 0;
        self.texts.clear();
        self.new_line_pending = false;
        self.seq_floor = 0;
    }

    /// Texts whose prompts never terminated (process died under them);
    /// also resets the counters for the fresh client.
    fn take_leftovers_reset(&mut self) -> Vec<(String, super::bridge::TurnKind)> {
        let leftovers: Vec<(String, super::bridge::TurnKind)> = self.texts.drain(..).collect();
        self.sent = 0;
        self.done = 0;
        leftovers
    }
}

/// Which agent the current conversation uses. The `agent` setting decides
/// the next new conversation; an open conversation or an old chat keeps
/// the agent it started with.
#[derive(Clone, PartialEq, Eq, Debug)]
struct ConnectionState {
    active_id: String,
    has_messages: bool,
}

impl ConnectionState {
    fn new(default_agent: &str) -> Self {
        Self {
            active_id: default_agent.to_string(),
            has_messages: false,
        }
    }

    /// Returns true when an empty conversation takes the new setting.
    fn agent_setting_changed(&mut self, agent: &str) -> bool {
        if !self.has_messages && self.active_id != agent {
            self.active_id = agent.to_string();
            true
        } else {
            false
        }
    }

    fn reset(&mut self, setting_agent: &str) {
        self.active_id = setting_agent.to_string();
        self.has_messages = false;
    }

    fn open_chat(&mut self, agent_id: &str, known: bool) {
        if known {
            self.active_id = agent_id.to_string();
        }
        self.has_messages = true;
    }

    fn mark_conversation(&mut self) {
        self.has_messages = true;
    }
}

struct PendingDriverCmd {
    cmd: DriverCommand,
    woke: bool,
}

/// Set once in `main`; lets other threads wake the event loop.
pub static LOOP_PROXY: std::sync::OnceLock<tao::event_loop::EventLoopProxy<()>> =
    std::sync::OnceLock::new();

/// Wake the loop, which polls every window. Agent tasks must use this:
/// `Window::request_redraw`, and dropping the last `Window`, wait for the
/// main thread, and at quit the main thread waits for those tasks.
pub(crate) fn wake_loop() {
    if let Some(proxy) = LOOP_PROXY.get() {
        let _ = proxy.send_event(());
    }
}

fn settings_file_path() -> Option<std::path::PathBuf> {
    dirs::data_dir().map(|d| d.join("lume").join("settings.json"))
}

#[cfg(not(test))]
fn legacy_layout_path() -> Option<std::path::PathBuf> {
    dirs::data_dir().map(|d| d.join("lume").join("layout.txt"))
}

#[cfg(not(test))]
fn legacy_adblock_off_path() -> Option<std::path::PathBuf> {
    dirs::data_dir().map(|d| d.join("lume").join("adblock").join("off.txt"))
}

static SETTINGS_WRITE: Mutex<()> = Mutex::new(());

fn settings_mutex() -> &'static Mutex<Settings> {
    static SETTINGS: std::sync::OnceLock<Mutex<Settings>> = std::sync::OnceLock::new();
    SETTINGS.get_or_init(|| {
        #[cfg(test)]
        let loaded = Settings::default();
        #[cfg(not(test))]
        let loaded = settings_file_path()
            .map(|p| {
                let layout = legacy_layout_path().unwrap_or_default();
                let off = legacy_adblock_off_path().unwrap_or_default();
                super::settings::load_or_migrate(&p, &layout, &off)
            })
            .unwrap_or_default();
        Mutex::new(loaded)
    })
}

/// One settings instance for the whole app, loaded once on first use.
fn app_settings() -> std::sync::MutexGuard<'static, Settings> {
    settings_mutex().lock().unwrap_or_else(|e| e.into_inner())
}

/// Load (and migrate) settings before the menu and blocker start.
pub fn init_settings() {
    drop(app_settings());
}

pub(crate) fn settings_snapshot() -> Settings {
    app_settings().clone()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct SettingsChanges {
    theme: bool,
    colors: bool,
    layout: bool,
    bookmarks_bar: bool,
    bookmarks_side_open: bool,
    agent: bool,
    api_connections: bool,
    ads: bool,
    cookies: bool,
    search: bool,
    sleep: bool,
    downloads: bool,
    reopen: bool,
    autoplay: bool,
}

impl SettingsChanges {
    fn any(self) -> bool {
        self.theme
            || self.colors
            || self.layout
            || self.bookmarks_bar
            || self.bookmarks_side_open
            || self.agent
            || self.api_connections
            || self.ads
            || self.cookies
            || self.search
            || self.sleep
            || self.downloads
            || self.reopen
            || self.autoplay
    }
}

/// Which settings actually differ between two snapshots.
fn diff_settings(old: &Settings, new: &Settings) -> SettingsChanges {
    SettingsChanges {
        theme: old.theme != new.theme,
        colors: old.color_theme != new.color_theme || old.wallpaper != new.wallpaper,
        layout: old.tabs_side != new.tabs_side,
        bookmarks_bar: old.bookmarks_bar != new.bookmarks_bar,
        bookmarks_side_open: old.bookmarks_side_open != new.bookmarks_side_open,
        agent: old.agent != new.agent,
        api_connections: old.api_connections != new.api_connections,
        ads: old.block_ads != new.block_ads || old.ads_allowed_sites != new.ads_allowed_sites,
        cookies: old.cookies_blocked_sites != new.cookies_blocked_sites,
        search: old.search_engine != new.search_engine,
        sleep: old.sleep_minutes != new.sleep_minutes || old.never_sleep != new.never_sleep,
        downloads: old.download_dir != new.download_dir
            || old.ask_where_to_save != new.ask_where_to_save,
        reopen: old.reopen_tabs != new.reopen_tabs,
        autoplay: old.block_autoplay != new.block_autoplay,
    }
}

/// Serialize updates with `write_lock` so consecutive changes never lose one,
/// keep `settings` unlocked while `save` writes to disk, skip `save` when
/// nothing changed, and commit to memory only after `save` succeeds.
fn update_settings_with(
    settings: &Mutex<Settings>,
    write_lock: &Mutex<()>,
    change: impl FnOnce(&mut Settings),
    save: impl FnOnce(&Settings) -> std::io::Result<()>,
) -> std::io::Result<Option<(Settings, Settings)>> {
    let _writing = write_lock.lock().unwrap_or_else(|e| e.into_inner());
    let old = settings.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let mut new = old.clone();
    change(&mut new);
    if new == old {
        return Ok(None);
    }
    save(&new)?;
    *settings.lock().unwrap_or_else(|e| e.into_inner()) = new.clone();
    Ok(Some((old, new)))
}

/// Change one or more settings through the single save + apply path.
fn update_settings(change: impl FnOnce(&mut Settings)) -> bool {
    match update_settings_with(settings_mutex(), &SETTINGS_WRITE, change, save_app_settings) {
        Ok(Some((old, new))) => {
            apply_settings(&old, &new);
            true
        }
        Ok(None) => false,
        Err(e) => {
            tracing::error!("settings not saved: {e}");
            false
        }
    }
}

/// The one place a settings change takes effect. Runs once at startup too.
fn apply_settings(old: &Settings, new: &Settings) {
    let changes = diff_settings(old, new);
    if !changes.any() {
        return;
    }
    #[cfg(target_os = "macos")]
    {
        if changes.ads {
            super::adblock::configure(new.block_ads, &new.ads_allowed_sites);
        }
        if changes.cookies {
            super::adblock::set_cookie_sites(&new.cookies_blocked_sites);
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = changes;
    let bar = changes.bookmarks_bar.then(fetch_bookmarks_bar_state);
    for window in all_windows() {
        window.apply_settings(old, new, changes, bar.as_ref());
    }
    wake_loop();
}

fn build_bookmarks_bar_items(
    bookmarks: &[super::library::Bookmark],
    icons: &HashMap<String, String>,
) -> Vec<BookmarkBarItem> {
    bookmarks
        .iter()
        .filter(|b| b.parent.is_none())
        .map(|b| {
            let is_folder = b.url.is_none();
            let icon = b
                .url
                .as_deref()
                .and_then(super::library::bookmark_host)
                .and_then(|host| icons.get(&host).cloned());
            BookmarkBarItem {
                id: b.id,
                title: b.title.clone(),
                is_folder,
                icon,
            }
        })
        .collect()
}

fn fetch_bookmarks_bar_state() -> (bool, Vec<BookmarkBarItem>) {
    let enabled = settings_snapshot().bookmarks_bar;
    let (bookmarks, icons) = super::library::shared().bookmarks_with_icons();
    let root = build_bookmarks_bar_items(&bookmarks, &icons);
    let visible = enabled && !root.is_empty();
    let items = if visible { root } else { Vec::new() };
    (visible, items)
}

/// Validate a bookmark target looked up by ID: only http/https may open.
fn resolve_bookmark_open(store: &super::library::LibraryStore, id: i64) -> Option<String> {
    let bookmark = store.bookmark(id)?;
    let url = bookmark.url?;
    if !is_http_url(&url) {
        return None;
    }
    let parsed = url::Url::parse(&url).ok()?;
    (matches!(parsed.scheme(), "http" | "https") && parsed.host().is_some())
        .then(|| parsed.to_string())
}

/// Store a favicon for a bookmarked host; never writes from a private window.
fn record_favicon_for_bookmark(
    store: &super::library::LibraryStore,
    private: bool,
    page_url: &str,
    icon: Option<&str>,
) -> bool {
    if private {
        return false;
    }
    let Some(icon) = icon else {
        return false;
    };
    store.set_bookmark_icon(page_url, icon)
}

/// Notify every open window (normal and private) after bookmarks or icons change.
fn broadcast_bookmarks_changed() {
    let (visible, items) = fetch_bookmarks_bar_state();
    for window in all_windows() {
        window.send_page_bookmarks_to_current();
        window.emit_bookmark_state();
        window.sync_bookmarks_bar(visible, &items);
    }
}

/// Apply the loaded settings once before the first window is built.
pub fn apply_startup_settings() {
    let settings = settings_snapshot();
    apply_settings(&Settings::default(), &settings);
}

enum SiteDataResult {
    Sites {
        window_id: String,
        items: Vec<String>,
    },
    Cleared {
        window_id: String,
        ok: bool,
    },
    Refresh {
        window_id: String,
    },
}

static SITE_DATA_RESULTS: Mutex<Vec<SiteDataResult>> = Mutex::new(Vec::new());

fn push_site_result(result: SiteDataResult) {
    SITE_DATA_RESULTS.lock().unwrap().push(result);
    wake_loop();
}

fn take_site_results(window_id: &str) -> Vec<SiteDataResult> {
    let mut all = SITE_DATA_RESULTS.lock().unwrap();
    let mut mine = Vec::new();
    let mut rest = Vec::new();
    for result in all.drain(..) {
        let is_mine = match &result {
            SiteDataResult::Sites { window_id: id, .. }
            | SiteDataResult::Cleared { window_id: id, .. }
            | SiteDataResult::Refresh { window_id: id } => id == window_id,
        };
        if is_mine {
            mine.push(result);
        } else {
            rest.push(result);
        }
    }
    *all = rest;
    mine
}

fn now_epoch_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// Clear the normal persistent store's cookies/site storage or caches.
#[cfg(target_os = "macos")]
fn clear_site_data(window_id: String, cookies: bool, cache: bool, since_ms: Option<i64>) {
    use block2::RcBlock;
    use objc2_foundation::{NSDate, NSSet, NSString};
    use objc2_web_kit::{
        WKWebsiteDataStore, WKWebsiteDataTypeCookies, WKWebsiteDataTypeDiskCache,
        WKWebsiteDataTypeFetchCache, WKWebsiteDataTypeFileSystem,
        WKWebsiteDataTypeIndexedDBDatabases, WKWebsiteDataTypeLocalStorage,
        WKWebsiteDataTypeMemoryCache, WKWebsiteDataTypeOfflineWebApplicationCache,
        WKWebsiteDataTypeServiceWorkerRegistrations, WKWebsiteDataTypeSessionStorage,
        WKWebsiteDataTypeWebSQLDatabases,
    };
    let Some(mtm) = objc2::MainThreadMarker::new() else {
        push_site_result(SiteDataResult::Cleared {
            window_id,
            ok: true,
        });
        return;
    };
    let mut types: Vec<&'static NSString> = Vec::new();
    if cookies {
        types.extend(unsafe {
            [
                WKWebsiteDataTypeCookies,
                WKWebsiteDataTypeSessionStorage,
                WKWebsiteDataTypeLocalStorage,
                WKWebsiteDataTypeWebSQLDatabases,
                WKWebsiteDataTypeIndexedDBDatabases,
                WKWebsiteDataTypeFileSystem,
                WKWebsiteDataTypeServiceWorkerRegistrations,
            ]
        });
    }
    if cache {
        types.extend(unsafe {
            [
                WKWebsiteDataTypeMemoryCache,
                WKWebsiteDataTypeDiskCache,
                WKWebsiteDataTypeOfflineWebApplicationCache,
                WKWebsiteDataTypeFetchCache,
            ]
        });
    }
    if types.is_empty() {
        push_site_result(SiteDataResult::Cleared {
            window_id,
            ok: true,
        });
        return;
    }
    let types = NSSet::from_slice(&types);
    let date = NSDate::dateWithTimeIntervalSince1970(since_ms.map_or(0.0, |ms| ms as f64 / 1000.0));
    let store = unsafe { WKWebsiteDataStore::defaultDataStore(mtm) };
    let done = RcBlock::new(move || {
        push_site_result(SiteDataResult::Cleared {
            window_id: window_id.clone(),
            ok: true,
        });
    });
    unsafe {
        store.removeDataOfTypes_modifiedSince_completionHandler(&types, &date, &done);
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
fn clear_site_data(window_id: String, _cookies: bool, _cache: bool, _since_ms: Option<i64>) {
    push_site_result(SiteDataResult::Cleared {
        window_id,
        ok: false,
    });
}

#[cfg(target_os = "macos")]
fn fetch_site_records(window_id: String) {
    use block2::RcBlock;
    use objc2_foundation::NSArray;
    use objc2_web_kit::{WKWebsiteDataRecord, WKWebsiteDataStore};
    let Some(mtm) = objc2::MainThreadMarker::new() else {
        push_site_result(SiteDataResult::Sites {
            window_id,
            items: Vec::new(),
        });
        return;
    };
    let store = unsafe { WKWebsiteDataStore::defaultDataStore(mtm) };
    let types = unsafe { WKWebsiteDataStore::allWebsiteDataTypes(mtm) };
    let handler = RcBlock::new(
        move |records: std::ptr::NonNull<NSArray<WKWebsiteDataRecord>>| {
            let records = unsafe { records.as_ref() };
            let mut items = Vec::new();
            for record in records.iter() {
                let name = unsafe { record.displayName() }.to_string();
                if !name.is_empty() {
                    items.push(name);
                }
            }
            items.sort();
            items.dedup();
            push_site_result(SiteDataResult::Sites {
                window_id: window_id.clone(),
                items,
            });
        },
    );
    unsafe {
        store.fetchDataRecordsOfTypes_completionHandler(&types, &handler);
    }
}

#[cfg(not(target_os = "macos"))]
fn fetch_site_records(window_id: String) {
    push_site_result(SiteDataResult::Sites {
        window_id,
        items: Vec::new(),
    });
}

#[cfg(target_os = "macos")]
fn delete_site_record(window_id: String, site: String) {
    use block2::RcBlock;
    use objc2_foundation::NSArray;
    use objc2_web_kit::{WKWebsiteDataRecord, WKWebsiteDataStore};
    let Some(mtm) = objc2::MainThreadMarker::new() else {
        push_site_result(SiteDataResult::Refresh { window_id });
        return;
    };
    let store = unsafe { WKWebsiteDataStore::defaultDataStore(mtm) };
    let all_types = unsafe { WKWebsiteDataStore::allWebsiteDataTypes(mtm) };
    let store_cb = store.clone();
    let types_cb = all_types.clone();
    let handler = RcBlock::new(
        move |records: std::ptr::NonNull<NSArray<WKWebsiteDataRecord>>| {
            let records = unsafe { records.as_ref() };
            let matching = records
                .iter()
                .filter(|r| unsafe { r.displayName() }.to_string() == site)
                .collect::<Vec<_>>();
            if matching.is_empty() {
                push_site_result(SiteDataResult::Refresh {
                    window_id: window_id.clone(),
                });
                return;
            }
            let array =
                NSArray::from_slice(&matching.iter().map(|r| r.as_ref()).collect::<Vec<_>>());
            let w = window_id.clone();
            let done = RcBlock::new(move || {
                push_site_result(SiteDataResult::Refresh {
                    window_id: w.clone(),
                });
            });
            unsafe {
                store_cb
                    .removeDataOfTypes_forDataRecords_completionHandler(&types_cb, &array, &done);
            }
        },
    );
    unsafe {
        store.fetchDataRecordsOfTypes_completionHandler(&all_types, &handler);
    }
}

#[cfg(not(target_os = "macos"))]
fn delete_site_record(window_id: String, _site: String) {
    push_site_result(SiteDataResult::Refresh { window_id });
}

fn save_app_settings(settings: &Settings) -> std::io::Result<()> {
    let path = settings_file_path()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no settings path"))?;
    super::settings::save(&path, settings)
}

struct AgentsCache {
    values: Option<Vec<AgentItem>>,
    rx: Option<std::sync::mpsc::Receiver<Vec<AgentItem>>>,
}

static AGENTS: Mutex<AgentsCache> = Mutex::new(AgentsCache {
    values: None,
    rx: None,
});

fn default_agent_items() -> Vec<AgentItem> {
    crate::acp::agent::builtin_agent_registry()
        .into_iter()
        .map(|def| AgentItem {
            id: def.id,
            name: def.display_name,
            found: false,
        })
        .collect()
}

/// Looked up off the main thread once; false until the lookup answers.
fn agent_items() -> Vec<AgentItem> {
    let mut cache = AGENTS.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(values) = &cache.values {
        return values.clone();
    }
    if cache.rx.is_none() {
        let (tx, rx) = std::sync::mpsc::channel();
        cache.rx = Some(rx);
        std::thread::spawn(move || {
            let items = crate::acp::agent::builtin_agent_registry()
                .into_iter()
                .map(|def| AgentItem {
                    found: crate::acp::agent::resolve_command(&def).is_ok(),
                    id: def.id,
                    name: def.display_name,
                })
                .collect::<Vec<_>>();
            let _ = tx.send(items);
            wake_loop();
        });
    }
    default_agent_items()
}

enum ApiKeyJob {
    CheckAll {
        connections: Vec<super::settings::ApiConnection>,
    },
    Save {
        window_id: String,
        tab_id: TabId,
        is_edit: bool,
        conn: super::settings::ApiConnection,
        old_account: Option<String>,
        new_key: Option<crate::acp::keychain::SecretKey>,
        clear_key: bool,
    },
    Delete(super::settings::ApiConnection),
}

enum ApiKeyResult {
    StatusUpdated,
    Saved {
        window_id: String,
        tab_id: TabId,
        is_edit: bool,
        conn: super::settings::ApiConnection,
        origin_changed: bool,
        key_cleared: bool,
    },
    SaveFailed {
        window_id: String,
        tab_id: TabId,
        error: String,
    },
}

static API_KEY_STATUS: std::sync::OnceLock<Mutex<HashMap<String, bool>>> =
    std::sync::OnceLock::new();
static API_KEY_RESULTS: Mutex<Vec<ApiKeyResult>> = Mutex::new(Vec::new());

fn api_key_status_map() -> &'static Mutex<HashMap<String, bool>> {
    API_KEY_STATUS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn push_api_key_result(result: ApiKeyResult) {
    API_KEY_RESULTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .push(result);
    wake_loop();
}

fn take_api_key_results() -> Vec<ApiKeyResult> {
    std::mem::take(&mut *API_KEY_RESULTS.lock().unwrap_or_else(|e| e.into_inner()))
}

/// Keychain update for saving an API connection, off the main thread.
/// `old_account` is the key's previous place when the origin changed: the new
/// key is stored first, then the old one goes. Returns `(has_key, key_cleared)`.
fn apply_api_key_mutation(
    store: &dyn crate::acp::keychain::KeyStore,
    account: &str,
    old_account: Option<&str>,
    new_key: Option<&crate::acp::keychain::SecretKey>,
    clear_key: bool,
) -> Result<(bool, bool), crate::acp::keychain::KeychainError> {
    if let Some(secret) = new_key {
        store.set(account, secret)?;
    } else if clear_key {
        store.delete(account)?;
    }
    if let Some(old) = old_account {
        store.delete(old)?;
    }
    if new_key.is_some() {
        return Ok((true, false));
    }
    if clear_key || old_account.is_some() {
        return Ok((false, true));
    }
    Ok((store.has(account).unwrap_or(false), false))
}

fn api_key_worker() -> &'static std::sync::mpsc::Sender<ApiKeyJob> {
    static TX: std::sync::OnceLock<std::sync::mpsc::Sender<ApiKeyJob>> = std::sync::OnceLock::new();
    TX.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<ApiKeyJob>();
        std::thread::Builder::new()
            .name("lume-keychain".into())
            .spawn(move || {
                let store = crate::acp::keychain::default_key_store();
                for job in rx {
                    match job {
                        ApiKeyJob::CheckAll { connections } => {
                            let next: HashMap<_, _> = connections
                                .into_iter()
                                .map(|c| {
                                    let has = store.has(&c.key_account()).unwrap_or(false);
                                    (c.id, has)
                                })
                                .collect();
                            let mut status = api_key_status_map()
                                .lock()
                                .unwrap_or_else(|e| e.into_inner());
                            if *status != next {
                                *status = next;
                                drop(status);
                                push_api_key_result(ApiKeyResult::StatusUpdated);
                            }
                        }
                        ApiKeyJob::Save {
                            window_id,
                            tab_id,
                            is_edit,
                            conn,
                            old_account,
                            new_key,
                            clear_key,
                        } => {
                            match apply_api_key_mutation(
                                store.as_ref(),
                                &conn.key_account(),
                                old_account.as_deref(),
                                new_key.as_ref(),
                                clear_key,
                            ) {
                                Ok((has_key, key_cleared)) => {
                                    api_key_status_map()
                                        .lock()
                                        .unwrap_or_else(|e| e.into_inner())
                                        .insert(conn.id.clone(), has_key);
                                    push_api_key_result(ApiKeyResult::Saved {
                                        window_id,
                                        tab_id,
                                        is_edit,
                                        conn,
                                        origin_changed: old_account.is_some(),
                                        key_cleared,
                                    });
                                }
                                Err(_) => {
                                    #[cfg(windows)]
                                    let msg =
                                        tr("Couldn't save the key in Windows Credential Manager.");
                                    #[cfg(not(windows))]
                                    let msg = tr("Couldn't save the key in Keychain.");
                                    push_api_key_result(ApiKeyResult::SaveFailed {
                                        window_id,
                                        tab_id,
                                        error: msg.into(),
                                    });
                                }
                            }
                        }
                        ApiKeyJob::Delete(conn) => {
                            if store.delete(&conn.key_account()).is_err() {
                                tracing::error!("keychain: could not delete a key");
                            }
                            api_key_status_map()
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .remove(&conn.id);
                            push_api_key_result(ApiKeyResult::StatusUpdated);
                        }
                    }
                }
            })
            .expect("spawn keychain thread");
        tx
    })
}

fn request_api_key_status(connections: &[super::settings::ApiConnection]) {
    let _ = api_key_worker().send(ApiKeyJob::CheckAll {
        connections: connections.to_vec(),
    });
}

fn api_connection_items(connections: &[super::settings::ApiConnection]) -> Vec<ApiConnectionItem> {
    let status = api_key_status_map()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    connections
        .iter()
        .map(|c| ApiConnectionItem {
            id: c.id.clone(),
            name: c.name.clone(),
            base_url: c.base_url.clone(),
            model: c.model.clone(),
            has_key: status.get(&c.id).copied().unwrap_or(false),
        })
        .collect()
}

fn agents_updated() -> bool {
    let mut cache = AGENTS.lock().unwrap_or_else(|e| e.into_inner());
    let received = cache.rx.as_ref().and_then(|rx| rx.try_recv().ok());
    match received {
        Some(values) => {
            cache.values = Some(values);
            cache.rx = None;
            true
        }
        None => false,
    }
}

#[cfg(target_os = "macos")]
fn extension_items() -> Vec<ExtensionItem> {
    super::extensions::KNOWN
        .iter()
        .map(|(id, name)| ExtensionItem {
            id: (*id).to_string(),
            name: (*name).to_string(),
            on: super::extensions::is_on(id),
            busy: super::extensions::is_busy(id),
        })
        .collect()
}

#[cfg(not(target_os = "macos"))]
fn extension_items() -> Vec<ExtensionItem> {
    Vec::new()
}

thread_local! {
    static NORMAL_WINDOWS: std::cell::RefCell<Vec<std::sync::Weak<Mutex<State>>>> =
        const { std::cell::RefCell::new(Vec::new()) };
    static ALL_WINDOWS: std::cell::RefCell<Vec<std::sync::Weak<Mutex<State>>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

fn all_windows() -> Vec<Shared> {
    ALL_WINDOWS.with(|list| {
        let mut list = list.borrow_mut();
        list.retain(|w| w.strong_count() > 0);
        list.iter()
            .filter_map(|w| w.upgrade())
            .map(Shared)
            .collect()
    })
}

#[derive(Clone)]
struct Shared(Arc<Mutex<State>>);

/// System language name for the summary prompt (host locale via
/// NSLocale on macOS, LANG fallback).
/// Pure summarize guard matrix (UI-SPEC Toolbar Buttons): the exact
/// disabled reason per state, None = enabled.
fn summarize_reason_for(
    private: bool,
    tab_url: Option<&str>,
    loading: bool,
    failed: bool,
    running: bool,
) -> Option<String> {
    if private {
        return Some(tr("Summarize is not available in a private window").into());
    }
    if running {
        return Some(tr("Wait for the current reply to finish").into());
    }
    match tab_url {
        None => Some(tr("Nothing to summarize on a new tab").into()),
        Some(url) if url.is_empty() || url == "about:blank" => {
            Some(tr("Nothing to summarize on a new tab").into())
        }
        Some(url) if is_extension_url(url) => {
            Some(tr("Extension pages are not shared with the agent").into())
        }
        Some(_) if loading => Some(tr("Wait for the page to finish loading").into()),
        Some(_) if failed => Some(tr("Nothing to summarize on an error page").into()),
        Some(_) => None,
    }
}

/// Tabs offered by "@": every tab with a page, each under its own name.
fn mention_tabs(tabs: &[super::tabs::TabState]) -> Vec<super::panel_ipc::MentionTab> {
    let mut out: Vec<super::panel_ipc::MentionTab> = Vec::new();
    for tab in tabs {
        if tab.url.is_empty() || tab.url == "about:blank" || !agent_sees_tab(tab) {
            continue;
        }
        let host = super::bridge::card_host(&tab.url);
        let title = super::bridge::clean_title(&tab.title, 32);
        let base = if title.is_empty() {
            host.clone()
        } else {
            title
        };
        let mut label = base.clone();
        let mut n = 2;
        while out.iter().any(|t| t.label == label) {
            label = format!("{base} ({n})");
            n += 1;
        }
        out.push(super::panel_ipc::MentionTab {
            id: tab.id.0,
            label,
            host,
        });
    }
    out
}

/// Pure context-chip label (UI-SPEC Composer table); None in private.
fn chip_label_for(private: bool, tab: Option<(&str, &str, Option<&str>)>) -> Option<String> {
    if private {
        return None;
    }
    let page = match tab {
        None => return Some(tr("No page attached").into()),
        Some((_, url, _)) if url.is_empty() || url == "about:blank" => {
            return Some(tr("No page attached").into());
        }
        Some((_, _, Some(failed_url))) if !failed_url.is_empty() => {
            super::bridge::card_host(failed_url)
        }
        Some((title, url, _)) => {
            let clean = super::bridge::clean_title(title, 32);
            if clean.is_empty() {
                super::bridge::card_host(url)
            } else {
                clean
            }
        }
    };
    Some(format!("{}{page}", tr("For: ")))
}

/// Plain verb for the permission card body (UI-SPEC template).
fn gate_verb(tool: &str, kind: &str) -> String {
    if kind == "wake" {
        return tr("wake").to_string();
    }
    tr(match tool {
        "navigate" => "open a page",
        "back" => "go back",
        "forward" => "go forward",
        other => other,
    })
    .to_string()
}

fn system_language() -> String {
    #[cfg(target_os = "macos")]
    {
        use objc2_foundation::NSLocale;
        let code = NSLocale::currentLocale().languageCode();
        let s = code.to_string();
        if !s.is_empty() {
            return s;
        }
    }
    match std::env::var("LANG") {
        Ok(lang) if !lang.is_empty() => lang.split(['.', '@']).next().unwrap_or("en").to_string(),
        _ => "en".to_string(),
    }
}

/// Agent for this window: Claude Code by default. Debug builds accept
/// LUME_ACP_FAKE=<absolute path> to use that command instead (live panel
/// checks without the user's quota); the variable does not exist in
/// release builds.
/// Host-built error card copy (UI-SPEC States, exact strings).
struct ErrorCardData {
    kind: &'static str,
    heading: String,
    body: String,
    reason: Option<String>,
    primary_label: String,
    /// Optional install link, opened host-side as a user tab.
    link: Option<(&'static str, &'static str)>,
}

fn crash_card_data(agent: &str) -> ErrorCardData {
    let named = |text| trf(text, &[("agent", agent)]);
    ErrorCardData {
        kind: "crash",
        heading: named("{agent} stopped unexpectedly."),
        body: named(
            "Your page work so far is unchanged. Restart {agent} to keep chatting — the conversation will start over.",
        ),
        reason: None,
        primary_label: named("Restart {agent}"),
        link: None,
    }
}

fn sign_in_command(agent_id: &str) -> &'static str {
    match agent_id {
        "claude" => "claude auth login",
        "codex" => "codex login",
        "opencode" => "opencode auth login",
        _ => "",
    }
}

/// Map an agent failure code to its card; None = inline refusal line.
/// `reason` is the agent's own sanitized text (already cut at 280).
fn error_card_data(
    code: &str,
    reason: Option<String>,
    agent: &str,
    agent_id: &str,
) -> Option<ErrorCardData> {
    let def = crate::acp::agent::agent_def_by_id(agent_id).unwrap_or_else(|| {
        if agent_id.starts_with("api-") {
            crate::acp::agent::api_agent_def(&super::settings::ApiConnection {
                id: agent_id.to_string(),
                name: agent.to_string(),
                base_url: "https://example.invalid".to_string(),
                model: String::new(),
            })
        } else {
            crate::acp::agent::claude_code()
        }
    });
    error_card_data_for_def(&def, code, reason, agent)
}

fn error_card_data_for_def(
    def: &crate::acp::agent::AgentDef,
    code: &str,
    reason: Option<String>,
    agent: &str,
) -> Option<ErrorCardData> {
    use crate::acp::client::StartError;
    let named = |text| trf(text, &[("agent", agent)]);
    // lume-agent's own reasons are English; the service's pass through.
    let reason = if def.is_api() {
        reason.map(|r| tr(&r).to_string())
    } else {
        reason
    };
    match StartError::classify(def, code, reason.as_deref()) {
        Some(StartError::KeychainFailed) => {
            #[cfg(windows)]
            let (heading, body) = (
                tr("Couldn't read the key from Windows Credential Manager."),
                tr("Check Windows Credential Manager for Lume, then try again."),
            );
            #[cfg(not(windows))]
            let (heading, body) = (
                tr("Couldn't read the key from Keychain."),
                tr("Allow Keychain access for Lume, then try again."),
            );
            return Some(ErrorCardData {
                kind: "retry",
                heading: heading.into(),
                body: body.into(),
                reason: None,
                primary_label: tr("Try again").into(),
                link: None,
            });
        }
        Some(StartError::ApiMissingHelper) => {
            return Some(ErrorCardData {
                kind: "retry",
                heading: named("{agent} couldn't start."),
                body: tr("Lume couldn't find its API agent helper.").into(),
                reason: None,
                primary_label: tr("Try again").into(),
                link: None,
            });
        }
        Some(StartError::ApiAuth) => {
            return Some(ErrorCardData {
                kind: "settings",
                heading: tr("The key was refused").into(),
                body: tr("Check or replace the key in Settings.").into(),
                reason,
                primary_label: tr("Open Settings").into(),
                link: None,
            });
        }
        Some(StartError::ApiOther(kind)) => {
            let heading = match kind.as_str() {
                "rate_limit" => named("{agent} hit a rate limit."),
                "unreachable" => named("Couldn't reach {agent}."),
                "model" => named("{agent} couldn't use that model."),
                _ => named("{agent} couldn't do that."),
            };
            return Some(ErrorCardData {
                kind: "retry",
                heading,
                body: tr("Check the connection or try again.").into(),
                reason,
                primary_label: tr("Try again").into(),
                link: None,
            });
        }
        Some(StartError::MissingNode) => {
            return Some(ErrorCardData {
                kind: "retry",
                heading: named("Node.js is needed by {agent}."),
                body: named(
                    "Lume couldn't find Node.js, which {agent} runs on. Install Node 22 or later, then try again. Check in Terminal: `node --version`",
                ),
                reason: None,
                primary_label: tr("Try again").into(),
                link: Some(("https://nodejs.org", "https://nodejs.org")),
            });
        }
        Some(StartError::MissingCli(name)) => {
            let link = (name == "opencode")
                .then_some(("https://opencode.ai/docs/", "https://opencode.ai/docs/"));
            return Some(ErrorCardData {
                kind: "retry",
                heading: trf("Lume couldn't find {name}.", &[("name", &name)]),
                body: trf(
                    "Install {agent}, then try again. Check in Terminal: `{name} --version`",
                    &[("agent", agent), ("name", &name)],
                ),
                reason: None,
                primary_label: tr("Try again").into(),
                link,
            });
        }
        Some(StartError::DownloadFailed) => {
            return Some(ErrorCardData {
                kind: "retry",
                heading: named("Lume couldn't download the {agent} connector."),
                body: tr("Check your connection, then try again.").into(),
                reason: None,
                primary_label: tr("Try again").into(),
                link: None,
            });
        }
        Some(StartError::NotSignedIn) => {
            let cmd = sign_in_command(&def.id);
            let body = if cmd.is_empty() {
                named(
                    "Sign in with {agent}'s own command in Terminal, then try again. Lume never asks for your password or key.",
                )
            } else {
                trf(
                    "Sign in with {agent}'s own command in Terminal ({cmd}), then try again. Lume never asks for your password or key.",
                    &[("agent", agent), ("cmd", cmd)],
                )
            };
            return Some(ErrorCardData {
                kind: "retry",
                heading: named("{agent} is not signed in."),
                body,
                reason: None,
                primary_label: tr("Try again").into(),
                link: None,
            });
        }
        None => {}
    }
    // An adapter-less agent (opencode, API agent) that never answers initialize
    // is a crash, not a failed download.
    if code == "initialize_failed" || (code == "session_new_failed" && reason.is_none()) {
        return Some(crash_card_data(agent));
    }
    // Refusal/quota with the agent's own reason: card with reason shown.
    if let Some(reason) = reason.filter(|r| !r.is_empty()) {
        return Some(ErrorCardData {
            kind: "retry",
            heading: named("{agent} couldn't do that."),
            body: tr("You can try again later, or pick another agent above.").into(),
            reason: Some(reason),
            primary_label: tr("Try again").into(),
            link: None,
        });
    }
    None
}

/// The definition for a picker id (registry row), with the debug
/// fake command substituted when LUME_ACP_FAKE is set: the picked
/// agent's recipe/rule/name stay, only the command is the fixture.
fn agent_def_for_id(id: &str) -> crate::acp::agent::AgentDef {
    let base =
        crate::acp::agent::agent_def_by_id(id).unwrap_or_else(crate::acp::agent::claude_code);
    #[cfg(debug_assertions)]
    if let Ok(path) = std::env::var("LUME_ACP_FAKE")
        && std::path::Path::new(&path).is_absolute()
    {
        return crate::acp::agent::env_fake_agent_def(&path, &base);
    }
    #[allow(unreachable_code)]
    base
}

impl Shared {
    // State is main-thread-affine (wry WebViews are !Send); every access is
    // on the tao main thread, so Arc is used purely as a shared handle.
    #[allow(clippy::arc_with_non_send_sync, clippy::too_many_arguments)]
    fn new(
        window: Arc<Window>,
        size: PhysicalSize<u32>,
        tab_layout: TabLayout,
        bookmarks_bar: bool,
        theme: tao::window::Theme,
        kind: WindowKind,
        writer_tx: Option<std::sync::mpsc::Sender<SessionSnapshot>>,
        runtime: Option<tokio::runtime::Handle>,
    ) -> Self {
        let (driver_tx, driver_rx) = std::sync::mpsc::channel();
        let (audit_tx, audit_rx) = std::sync::mpsc::channel();
        let chats = (kind == WindowKind::Normal)
            .then(super::chats::default_db_path)
            .flatten()
            .map(super::chats::ChatStore::spawn);
        let picked_models = chats
            .as_ref()
            .map(|c| c.models().into_iter().collect())
            .unwrap_or_default();
        Self(Arc::new(Mutex::new(State {
            chrome: None,
            panel: None,
            panel_open: false,
            home: None,
            chats,
            chat: None,
            resume_chat: false,
            panel_opener: PanelOpener::None,
            panel_prev_focus: PanelPrevFocus::None,
            panel_ready: false,
            panel_early: Vec::new(),
            panel_width: PANEL_DEFAULT_WIDTH,
            pending_read_only: false,
            last_agent_status: None,
            audit_open: false,
            audit_last_sent_version: 0,
            audit_last_sent_at: None,
            audit_in_flight: false,
            audit_tx,
            audit_rx,
            acp_client: None,
            acp_client_agent: None,
            connection: ConnectionState::new(&settings_snapshot().agent),
            models: HashMap::new(),
            picked_models,
            acp_runs: AcpRunTracker::default(),
            last_failed_prompt: None,
            runtime,
            bridge_hub: None,
            bridge_socket: None,
            window: Some(window),
            size,
            #[cfg(windows)]
            scale_factor: 1.0,
            #[cfg(windows)]
            private_profile: (kind == WindowKind::Private)
                .then(super::windows::new_private_profile_name),
            #[cfg(windows)]
            html_fullscreen_entered_window: false,
            tab_layout,
            bookmarks_bar,
            bookmarks_side_open: settings_snapshot().bookmarks_side_open,
            theme,
            window_fullscreen: false,
            #[cfg(target_os = "macos")]
            last_mouse_down: None,
            model: TabModel::new(),
            pages: HashMap::new(),
            agent_names: HashMap::new(),
            cheat_open: false,
            suggest: super::suggest::SuggestState::new(),
            external_access: false,
            address_focused: false,
            close_requested: false,
            kind,
            #[cfg(target_os = "macos")]
            private_store: make_private_store(kind),
            #[cfg(target_os = "macos")]
            blocker_sent: None,
            #[cfg(any(target_os = "macos", windows))]
            downloads_sent: None,
            lume_page: None,
            bookmark_sent: None,
            bookmarks_bar_sent: None,
            lume_ext_sent: None,
            lume_downloads_sig: None,
            lume_downloads_at: None,
            lume_downloads_shown: false,
            lume_downloads_running: 0,
            lume_downloads_ver: 0,
            lume_open: None,
            lume_anchor: None,
            window_id: uuid::Uuid::new_v4().to_string(),
            writer_tx,
            debouncer: Debouncer::new(Duration::from_secs(1)),
            driver_tx,
            driver_rx,
            driver_pending: Vec::new(),
            driver_shared: std::sync::Arc::new(super::driver::js::DriverShared::default()),
            bridge_tabs: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            #[cfg(debug_assertions)]
            harness_started: false,
        })))
    }

    /// Rows persisted to session restore: user tabs only — agent tabs
    /// are never persisted or restored (D-01, Pitfall 6).
    fn persisted_tabs(tabs: &[super::tabs::TabState]) -> Vec<&super::tabs::TabState> {
        tabs.iter().filter(|t| session_tab_allowed(t)).collect()
    }

    fn build_snapshot(state: &State) -> SessionSnapshot {
        if state.kind == WindowKind::Private {
            return SessionSnapshot {
                window_id: state.window_id.clone(),
                active_tab_id: None,
                tabs: Vec::new(),
                groups: Vec::new(),
            };
        }
        let active = state
            .model
            .active_tab()
            .filter(|t| session_tab_allowed(t))
            .map(|t| t.id);
        let persisted = Self::persisted_tabs(state.model.tabs());
        let used_groups: std::collections::HashSet<u64> = persisted
            .iter()
            .filter_map(|t| t.group.map(|g| g.0))
            .collect();
        SessionSnapshot {
            window_id: state.window_id.clone(),
            active_tab_id: active.map(|i| i.0),
            tabs: persisted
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
                    pin_url: t.pin.as_ref().map(|p| p.url.clone()),
                    pin_title: t.pin.as_ref().map(|p| p.title.clone()),
                    pin_favicon: t.pin.as_ref().and_then(|p| p.favicon.clone()),
                    group_id: t.group.map(|g| g.0),
                })
                .collect(),
            groups: state
                .model
                .groups()
                .iter()
                .filter(|g| used_groups.contains(&g.id.0))
                .cloned()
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
        let script = format!("window.__lume_receive({json})");
        #[cfg(target_os = "macos")]
        {
            use wry::WebViewExtMacOS;
            let wv = self.0.lock().unwrap().chrome.as_ref().map(|v| v.webview());
            if let Some(wv) = wv {
                use objc2_foundation::NSString;
                unsafe {
                    wv.evaluateJavaScript_completionHandler(&NSString::from_str(&script), None);
                }
            }
        }
        #[cfg(windows)]
        {
            use wry::WebViewExtWindows;
            let wv = self.0.lock().unwrap().chrome.as_ref().map(|v| v.webview());
            if let Some(wv) = wv {
                super::windows::eval_script(&wv, &script);
            }
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            let state = self.0.lock().unwrap();
            if let Some(chrome) = &state.chrome {
                let _ = chrome.evaluate_script(&script);
            }
        }
    }

    fn emit_tabs(&self) {
        let (hub, agent_sessions) = {
            let state = self.0.lock().unwrap();
            let sessions: Vec<u64> = state
                .model
                .tabs()
                .iter()
                .filter_map(|t| match t.owner {
                    super::tabs::TabOwner::Agent(session) => Some(session),
                    super::tabs::TabOwner::User => None,
                })
                .collect();
            (state.bridge_hub.clone(), sessions)
        };
        let waiting = hub.as_ref().map(|h| h.waiting_tabs()).unwrap_or_default();
        let mut fresh_names: HashMap<u64, String> = HashMap::new();
        if let Some(hub) = &hub {
            for &session in &agent_sessions {
                if !fresh_names.contains_key(&session)
                    && let Some(name) = hub.session_agent_name(session)
                {
                    fresh_names.insert(session, name);
                }
            }
        }
        let (tabs, active_id, groups, can_pin, bridge_infos, mirror) = {
            let mut state = self.0.lock().unwrap();
            let active_sessions: std::collections::HashSet<u64> =
                agent_sessions.iter().copied().collect();
            state
                .agent_names
                .retain(|session, _| active_sessions.contains(session));
            for (session, name) in fresh_names {
                state.agent_names.insert(session, name);
            }
            let bridge_infos: Vec<super::bridge::BridgeTabInfo> = state
                .model
                .tabs()
                .iter()
                .filter(|t| agent_sees_tab(t))
                .map(super::bridge::bridge_tab_info)
                .collect();
            let can_pin = can_pin_in_window(state.kind, state.writer_tx.is_some());
            let tabs = state
                .model
                .tabs()
                .iter()
                .map(|t| {
                    let pin = t.pin.as_ref().map(|p| PinInfo {
                        title: if p.title.is_empty() {
                            pin_host(&p.url)
                        } else {
                            p.title.clone()
                        },
                        favicon: p.favicon.clone(),
                        host: pin_host(&p.url),
                        away: pin_away(&p.url, &t.url),
                    });
                    let agent_group = match t.owner {
                        super::tabs::TabOwner::Agent(session) => Some(AgentGroupInfo {
                            id: session,
                            name: agent_group_name(None, &state.agent_names, session),
                        }),
                        super::tabs::TabOwner::User => None,
                    };
                    TabInfo {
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
                        owner: t.owner.wire().to_string(),
                        pin,
                        group: t.group.map(|g| g.0),
                        agent_group,
                        waiting_approval: waiting.contains(&t.id),
                    }
                })
                .collect();
            let groups = state
                .model
                .groups()
                .iter()
                .map(|g| GroupInfo {
                    id: g.id.0,
                    name: g.name.clone(),
                    color: g.color.as_str().to_string(),
                    collapsed: g.collapsed,
                })
                .collect();
            (
                tabs,
                state.model.active_id().map(|id| id.0),
                groups,
                can_pin,
                bridge_infos,
                state.bridge_tabs.clone(),
            )
        };
        *mirror.lock().unwrap() = bridge_infos;
        self.emit(&ChromeEvent::TabsChanged {
            tabs,
            active_id,
            groups,
            can_pin,
        });
    }

    /// Pill state for normal windows only (private chrome never shows it);
    /// resent on Ready because pre-ready emits are dropped.
    fn emit_external_access(&self) {
        let (on, private) = {
            let state = self.0.lock().unwrap();
            (state.external_access, state.kind == WindowKind::Private)
        };
        if !private {
            self.emit(&ChromeEvent::ExternalAccessChanged { on });
        }
    }

    fn set_external_access(&self, on: bool) {
        {
            let mut state = self.0.lock().unwrap();
            if state.kind == WindowKind::Private {
                return;
            }
            state.external_access = on;
        }
        self.emit_external_access();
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
        self.emit_chip();
        self.emit_summarize_state();
        self.sync_home();
        self.emit_bookmark_state();
    }

    /// The chat fills a new tab and steps aside once a page is there.
    fn sync_home(&self) {
        let (home, was_shown) = {
            let mut state = self.0.lock().unwrap();
            let home = state.home_tab();
            if home == state.home {
                return;
            }
            let was_shown = state.panel_shown();
            state.home = home;
            (home, was_shown)
        };
        if home.is_some() {
            self.ensure_panel();
        }
        let shown = self.0.lock().unwrap().panel_shown();
        #[cfg(target_os = "macos")]
        {
            use wry::WebViewExtMacOS;
            let panel_wv = self.0.lock().unwrap().panel.as_ref().map(|v| v.webview());
            if let Some(wv) = panel_wv {
                suppress_page_focus(&wv, !shown);
            }
            // Takes the keyboard back from a panel that just closed.
            self.guard_keyboard_focus(std::iter::empty());
        }
        #[cfg(windows)]
        {
            self.guard_keyboard_focus_windows(std::iter::empty());
        }
        self.reapply_panel_bounds();
        self.emit_home();
        if shown != was_shown {
            self.emit(&ChromeEvent::PanelOpenChanged { open: shown });
        }
    }

    fn emit_home(&self) {
        let home = self.0.lock().unwrap().home;
        self.emit_panel(&super::panel_ipc::PanelEvent::HomeState {
            tab: home.map(|id| id.0),
        });
        if home.is_some() {
            self.emit_agent_list();
            self.emit_chats();
        }
    }

    fn emit_chats(&self) {
        let (items, current) = {
            let state = self.0.lock().unwrap();
            let Some(chats) = &state.chats else { return };
            (chats.list(), state.chat.as_ref().map(|c| c.id.clone()))
        };
        let items = items
            .into_iter()
            .map(|c| super::panel_ipc::ChatItem {
                agent: crate::acp::agent::agent_def_by_id(&c.agent_id)
                    .map(|def| def.display_name)
                    .unwrap_or_else(|| {
                        if c.agent_id.starts_with("api-") {
                            tr("Removed connection").to_string()
                        } else {
                            c.agent_id
                        }
                    }),
                id: c.id,
                title: c.title,
                updated_at: c.updated_at,
            })
            .collect();
        self.emit_panel(&super::panel_ipc::PanelEvent::Chats { items, current });
    }

    fn save_chat(&self) {
        let at_home = {
            let state = self.0.lock().unwrap();
            let (Some(chats), Some(chat)) = (&state.chats, &state.chat) else {
                return;
            };
            chats.save(chat.clone());
            state.home.is_some()
        };
        if at_home {
            self.emit_chats();
        }
    }

    /// Record `event` in the conversation on screen, starting one if
    /// `begin` is set.
    fn record_chat(&self, event: &super::panel_ipc::PanelEvent, begin: bool) {
        let mut state = self.0.lock().unwrap();
        if begin && state.chat.is_none() {
            let mut chat = super::chats::Chat::new(&state.connection.active_id);
            // Already known when the agent was started to list its models.
            chat.session_id = state.acp_client.as_ref().and_then(|c| c.session_id.clone());
            state.chat = Some(chat);
        }
        if let Some(chat) = &mut state.chat {
            chat.record(event);
        }
    }

    /// Leave the current conversation: its agent process ends, its saved
    /// copy stays. The panel is told by the caller.
    fn end_conversation(&self) {
        let setting_agent = settings_snapshot().agent;
        let client = {
            let mut state = self.0.lock().unwrap();
            state.acp_runs.reset();
            state.last_failed_prompt = None;
            state.connection.reset(&setting_agent);
            state.acp_client_agent = None;
            state.chat = None;
            state.resume_chat = false;
            state.pending_read_only = false;
            state.acp_client.take()
        };
        // Graceful group shutdown on the client task (stdin
        // close, TERM, KILL), never a bare handle drop.
        if let Some(client) = client {
            client.shutdown();
            drop(client);
        }
    }

    fn new_conversation(&self) {
        self.end_conversation();
        self.emit_panel(&super::panel_ipc::PanelEvent::ConversationReset);
        self.emit_gate_waiting(false);
        self.emit_read_only_state(false);
        self.emit_agent_status_if_changed(false);
        self.emit_summarize_state();
        self.emit_agent_list();
        self.emit_chats();
    }

    fn open_chat(&self, id: String) {
        let chat = {
            let state = self.0.lock().unwrap();
            // The panel turns the list off meanwhile; a running reply is
            // never ended by a click there.
            if state.acp_runs.running() || state.chat.as_ref().is_some_and(|c| c.id == id) {
                return;
            }
            state.chats.as_ref().and_then(|chats| chats.load(id))
        };
        let Some(chat) = chat else {
            self.emit_chats();
            return;
        };
        self.end_conversation();
        let events = chat.events.clone();
        {
            let mut state = self.0.lock().unwrap();
            let known = crate::acp::agent::agent_def_by_id(&chat.agent_id).is_some();
            state.connection.open_chat(&chat.agent_id, known);
            state.resume_chat = known && chat.session_id.is_some();
            state.chat = Some(chat);
            // Stays beside the page when the user browses on from here.
            state.panel_open = true;
        }
        self.emit_agent_list();
        self.emit_panel(&super::panel_ipc::PanelEvent::ChatOpened { events });
        self.emit_gate_waiting(false);
        self.emit_read_only_state(false);
        self.emit_agent_status_if_changed(false);
        self.emit_summarize_state();
        self.emit_chats();
    }

    fn delete_chat(&self, id: String) {
        let current = {
            let state = self.0.lock().unwrap();
            let current = state.chat.as_ref().is_some_and(|c| c.id == id);
            if current && state.acp_runs.running() {
                return;
            }
            if let Some(chats) = &state.chats {
                chats.delete(id);
            }
            current
        };
        if current {
            self.new_conversation();
        }
        self.emit_chats();
    }

    /// Window became key: the card/lines become visible again, so the
    /// 500 ms answer guard restarts (60 s expiry clock does not).
    pub fn restart_gate_guards_on_key(&self) {
        self.restart_my_gate_guards();
    }

    /// Restart the 500 ms gate guard for this window's conversation
    /// (panel reopen / cheat-sheet close / window key).
    fn restart_my_gate_guards(&self) {
        let (hub, conversation) = {
            let state = self.0.lock().unwrap();
            (
                state.bridge_hub.clone(),
                state.acp_client.as_ref().and_then(|c| c.conversation()),
            )
        };
        if let (Some(hub), Some(c)) = (hub, conversation) {
            hub.restart_gate_guards(c);
        }
    }

    /// Agent tab is "in work": driven/pending, or a bridge call <30 s ago.
    fn agent_in_work(state: &State, tab: &super::tabs::TabState, now: Instant) -> bool {
        if tab.owner.is_user() || tab.sleeping {
            return false;
        }
        if state.driver_shared.is_driven(tab.id)
            || state.driver_pending.iter().any(|p| p.cmd.tab == tab.id)
        {
            return true;
        }
        state
            .pages
            .get(&tab.id)
            .and_then(|p| p.bridge_last)
            .is_some_and(|t| now.duration_since(t) < AGENT_PARK_IDLE)
    }

    #[allow(dead_code)] // plan-mandated seam (BrowserWindow::tab_snapshot)
    fn tab_snapshot(&self) -> Vec<super::tabs::TabState> {
        self.0.lock().unwrap().model.tabs().to_vec()
    }

    fn sync_visibility(&self) {
        let now = Instant::now();
        let decisions: Vec<(TabId, bool)> = {
            let state = self.0.lock().unwrap();
            let active = state.model.active_id();
            state
                .model
                .tabs()
                .iter()
                .map(|t| {
                    let visible = Some(t.id) == active && !state.cheat_open
                        || (!state.cheat_open && Self::agent_in_work(&state, t, now));
                    (t.id, visible)
                })
                .collect()
        };
        #[cfg(target_os = "macos")]
        self.guard_keyboard_focus(decisions.iter().map(|(id, _)| *id));
        #[cfg(windows)]
        {
            use wry::WebViewExtWindows;
            self.guard_keyboard_focus_windows(decisions.iter().map(|(id, _)| *id));
            let targets: Vec<_> = {
                let state = self.0.lock().unwrap();
                decisions
                    .iter()
                    .filter_map(|&(id, visible)| {
                        state
                            .pages
                            .get(&id)
                            .and_then(|p| p.view.as_ref())
                            .map(|v| (v.hwnd(), v.controller(), visible))
                    })
                    .collect()
            };
            for (hwnd, controller, visible) in targets {
                super::windows::set_controller_visible(hwnd, &controller, visible);
            }
        }
        #[cfg(not(windows))]
        for (id, visible) in decisions {
            self.with_page(id, |view| {
                let _ = view.set_visible(visible);
            });
        }
        self.restack_agent_tabs();
    }

    /// The keyboard belongs to the tab the user is viewing: background
    /// pages may not take it, and one that still holds it (a stacked
    /// agent tab the user just left stays un-hidden) hands it over.
    #[cfg(target_os = "macos")]
    fn guard_keyboard_focus(&self, ids: impl Iterator<Item = TabId>) {
        let active = self.active_id();
        let mut held_in_background = false;
        for id in ids {
            self.with_cloned_wkwebview(id, |wv| {
                suppress_page_focus(wv, Some(id) != active);
                held_in_background |= Some(id) != active && holds_keyboard(wv);
            });
        }
        // A hidden panel must never hold the keyboard either: if it is
        // still first responder while closed, hand the keyboard to the
        // active page (typing/clicking in a closed panel is not input).
        {
            use wry::WebViewExtMacOS;
            let (panel_wv, panel_open) = {
                let state = self.0.lock().unwrap();
                (
                    state.panel.as_ref().map(|v| v.webview()),
                    state.panel_shown(),
                )
            };
            if let Some(panel_wv) = panel_wv
                && !panel_open
            {
                suppress_page_focus(&panel_wv, true);
                if let Some(responder) = panel_wv.window().and_then(|w| w.firstResponder())
                    && std::ptr::addr_eq(&*responder, &*panel_wv)
                {
                    held_in_background = true;
                }
            }
        }
        if held_in_background && let Some(active) = active {
            self.with_cloned_wkwebview(active, |wv| {
                if let Some(window) = wv.window() {
                    window.makeFirstResponder(Some(wv));
                }
            });
        }
    }

    /// Which surface currently holds the keyboard (focus-return memory
    /// captured when the panel opens).
    #[cfg(target_os = "macos")]
    fn current_keyboard_focus(&self) -> PanelPrevFocus {
        use wry::WebViewExtMacOS;
        let (address, chrome_wv, panel_wv) = {
            let state = self.0.lock().unwrap();
            (
                state.address_focused,
                state.chrome.as_ref().map(|v| v.webview()),
                state.panel.as_ref().map(|v| v.webview()),
            )
        };
        if address {
            return PanelPrevFocus::Address;
        }
        let responder = chrome_wv
            .as_ref()
            .and_then(|w| w.window())
            .and_then(|w| w.firstResponder());
        let Some(responder) = responder else {
            return PanelPrevFocus::None;
        };
        if let Some(chrome) = &chrome_wv
            && std::ptr::addr_eq(&*responder, &**chrome)
        {
            return PanelPrevFocus::Chrome;
        }
        if let Some(panel) = &panel_wv
            && std::ptr::addr_eq(&*responder, &**panel)
        {
            return PanelPrevFocus::None;
        }
        PanelPrevFocus::Page
    }

    #[cfg(windows)]
    fn guard_keyboard_focus_windows(&self, ids: impl Iterator<Item = TabId>) {
        use wry::WebViewExtWindows;
        let active = self.active_id();
        let (bg_hwnds, panel_closed_hwnd, active_ctrl) = {
            let state = self.0.lock().unwrap();
            let bg: Vec<_> = ids
                .filter(|id| Some(*id) != active)
                .filter_map(|id| {
                    state
                        .pages
                        .get(&id)
                        .and_then(|p| p.view.as_ref())
                        .map(|v| v.hwnd())
                })
                .collect();
            let panel = (!state.panel_shown())
                .then(|| state.panel.as_ref().map(|v| v.hwnd()))
                .flatten();
            let active_ctrl = active
                .and_then(|id| state.pages.get(&id))
                .and_then(|p| p.view.as_ref())
                .map(|v| v.controller());
            (bg, panel, active_ctrl)
        };
        let mut held_in_background = bg_hwnds.into_iter().any(super::windows::hwnd_has_focus);
        if let Some(panel_hwnd) = panel_closed_hwnd {
            held_in_background |= super::windows::hwnd_has_focus(panel_hwnd);
        }
        if held_in_background && let Some(ctrl) = active_ctrl {
            super::windows::focus_controller(&ctrl);
        }
    }

    #[cfg(windows)]
    fn current_keyboard_focus(&self) -> PanelPrevFocus {
        use wry::WebViewExtWindows;
        let (address, chrome_hwnd, panel_hwnd) = {
            let state = self.0.lock().unwrap();
            (
                state.address_focused,
                state.chrome.as_ref().map(|v| v.hwnd()),
                state.panel.as_ref().map(|v| v.hwnd()),
            )
        };
        if address {
            return PanelPrevFocus::Address;
        }
        if chrome_hwnd.is_some_and(super::windows::hwnd_has_focus) {
            return PanelPrevFocus::Chrome;
        }
        if panel_hwnd.is_some_and(super::windows::hwnd_has_focus) {
            return PanelPrevFocus::None;
        }
        PanelPrevFocus::Page
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    fn current_keyboard_focus(&self) -> PanelPrevFocus {
        if self.0.lock().unwrap().address_focused {
            PanelPrevFocus::Address
        } else {
            PanelPrevFocus::Page
        }
    }

    /// Give the window's keyboard to the chrome webview, then run a
    /// chrome-side focus script (balloon / address bar).
    #[cfg(target_os = "macos")]
    fn focus_chrome_js(&self, script: &str) {
        use wry::WebViewExtMacOS;
        let chrome_wv = {
            let state = self.0.lock().unwrap();
            state.chrome.as_ref().map(|v| v.webview())
        };
        if let Some(wv) = &chrome_wv
            && let Some(window) = wv.window()
        {
            window.makeFirstResponder(Some(wv));
        }
        let state = self.0.lock().unwrap();
        if let Some(chrome) = &state.chrome {
            let _ = chrome.evaluate_script(script);
        }
    }

    #[cfg(windows)]
    fn focus_chrome_js(&self, script: &str) {
        use wry::WebViewExtWindows;
        let chrome = {
            let state = self.0.lock().unwrap();
            state.chrome.as_ref().map(|v| (v.controller(), v.webview()))
        };
        if let Some((ctrl, wv)) = chrome {
            super::windows::focus_controller(&ctrl);
            super::windows::eval_script(&wv, script);
        }
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    fn focus_chrome_js(&self, script: &str) {
        let state = self.0.lock().unwrap();
        if let Some(chrome) = &state.chrome {
            let _ = chrome.evaluate_script(script);
        }
    }

    fn focus_chat_js(&self) {
        self.focus_chrome_js("window.__lume_focus_chat && window.__lume_focus_chat()");
    }

    /// In-work agent webviews: same bounds as the active page, ordered
    /// below it, occlusion detection off (WKWebView only). Never
    /// touches first responder. No State lock held across the calls.
    fn restack_agent_tabs(&self) {
        let now = Instant::now();
        let (candidates, active, size, cheat_open, panel_open, panel_width, layout, bookmarks_bar) = {
            let state = self.0.lock().unwrap();
            let candidates = state
                .model
                .tabs()
                .iter()
                .filter(|t| {
                    Self::agent_in_work(&state, t, now) && Some(t.id) != state.model.active_id()
                })
                .map(|t| t.id)
                .collect::<Vec<_>>();
            (
                candidates,
                state.model.active_id(),
                state.size,
                state.cheat_open,
                state.panel_open,
                state.panel_width,
                state.effective_layout(),
                state.bookmarks_bar,
            )
        };
        if cheat_open {
            return;
        }
        #[cfg(windows)]
        let _ = (active, size, panel_open, panel_width, layout, bookmarks_bar);
        for id in candidates {
            #[cfg(windows)]
            {
                use wry::WebViewExtWindows;
                let info = {
                    let state = self.0.lock().unwrap();
                    let html_fs = state.pages.get(&id).is_some_and(|p| p.html_fullscreen);
                    (!html_fs)
                        .then(|| {
                            state
                                .pages
                                .get(&id)
                                .and_then(|p| p.view.as_ref())
                                .map(|v| (v.hwnd(), v.controller(), state.windows_rects().1))
                        })
                        .flatten()
                };
                if let Some((hwnd, ctrl, rect)) = info {
                    super::windows::set_controller_bounds(hwnd, &ctrl, rect);
                    super::windows::set_controller_visible(hwnd, &ctrl, true);
                }
            }
            #[cfg(not(windows))]
            {
                let html_fs = self
                    .0
                    .lock()
                    .unwrap()
                    .pages
                    .get(&id)
                    .is_some_and(|p| p.html_fullscreen);
                if !html_fs {
                    self.with_page(id, |view| {
                        let _ = view.set_bounds(page_bounds_for(
                            size,
                            panel_open,
                            panel_width,
                            layout,
                            bookmarks_bar,
                        ));
                        let _ = view.set_visible(true);
                    });
                }
            }
            #[cfg(target_os = "macos")]
            if let Some(active_id) = active.filter(|a| *a != id) {
                self.with_cloned_wkwebview(active_id, |active_wv| {
                    self.with_cloned_wkwebview(id, |wv| {
                        set_occlusion_detection(wv, false);
                        if let Some(parent) = unsafe { wv.superview() } {
                            parent.addSubview_positioned_relativeTo(
                                wv,
                                objc2_app_kit::NSWindowOrderingMode::Below,
                                Some(active_wv),
                            );
                        }
                    });
                });
            }
            self.0.lock().unwrap().pages.entry(id).or_default().stacked = true;
        }
        self.order_panel();
    }

    /// Z-order: pages < panel < chrome. Re-asserted after restacks
    /// and webview creation (trap 1): panel directly below chrome.
    #[cfg(target_os = "macos")]
    fn order_panel(&self) {
        use wry::WebViewExtMacOS;
        let (panel_wv, chrome_wv) = {
            let state = self.0.lock().unwrap();
            (
                state.panel.as_ref().map(|v| v.webview()),
                state.chrome.as_ref().map(|v| v.webview()),
            )
        };
        if let (Some(panel_wv), Some(chrome_wv)) = (panel_wv, chrome_wv)
            && let Some(parent) = unsafe { panel_wv.superview() }
        {
            let views = parent.subviews();
            let position = |wv: &objc2_web_kit::WKWebView| {
                views.iter().position(|v| std::ptr::addr_eq(&*v, wv))
            };
            if let (Some(panel), Some(chrome)) = (position(&panel_wv), position(&chrome_wv))
                && panel + 1 == chrome
            {
                return;
            }
            // Re-adding a view takes the keyboard from it: this runs on
            // every restack, so move only when needed and hand it back.
            let had_keyboard = self.panel_has_keyboard();
            parent.addSubview_positioned_relativeTo(
                &panel_wv,
                objc2_app_kit::NSWindowOrderingMode::Below,
                Some(&chrome_wv),
            );
            if had_keyboard && let Some(window) = panel_wv.window() {
                window.makeFirstResponder(Some(&panel_wv));
            }
            // Asserted, not incidental (test-only path, no logging):
            // after the move the panel sits directly below chrome.
            #[cfg(debug_assertions)]
            {
                let views = parent.subviews();
                let pos = |wv: &objc2_web_kit::WKWebView| {
                    views.iter().position(|v| std::ptr::addr_eq(&*v, wv))
                };
                if let (Some(panel), Some(chrome)) = (pos(&panel_wv), pos(&chrome_wv)) {
                    // Page views are bounds-disjoint from the panel
                    // (exact tiling), so the asserted invariant here
                    // is panel directly below chrome.
                    debug_assert!(
                        panel_order_ok(panel, chrome, &[]),
                        "panel must sit directly below chrome"
                    );
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn panel_has_keyboard(&self) -> bool {
        use wry::WebViewExtMacOS;
        let panel = self.0.lock().unwrap().panel.as_ref().map(|v| v.webview());
        panel.is_some_and(|wv| {
            wv.window()
                .and_then(|w| w.firstResponder())
                .is_some_and(|r| std::ptr::addr_eq(&*r, &*wv))
        })
    }

    #[cfg(windows)]
    fn panel_has_keyboard(&self) -> bool {
        use wry::WebViewExtWindows;
        let panel = self.0.lock().unwrap().panel.as_ref().map(|v| v.hwnd());
        panel.is_some_and(super::windows::hwnd_has_focus)
    }

    #[cfg(windows)]
    fn order_panel(&self) {
        use wry::WebViewExtWindows;
        let (chrome, panel, active, bg_pages, fs_page) = {
            let state = self.0.lock().unwrap();
            let active_id = state.model.active_id();
            let chrome = state.chrome.as_ref().map(|v| v.hwnd());
            let panel = state.panel.as_ref().map(|v| v.hwnd());
            let active = active_id
                .and_then(|id| state.pages.get(&id))
                .and_then(|p| p.view.as_ref())
                .map(|v| v.hwnd());
            let fs_page = state
                .pages
                .values()
                .find(|p| p.html_fullscreen)
                .and_then(|p| p.view.as_ref())
                .map(|v| v.hwnd());
            let bg_pages: Vec<_> = state
                .pages
                .iter()
                .filter(|(id, p)| Some(**id) != active_id && p.stacked)
                .filter_map(|(_, p)| p.view.as_ref().map(|v| v.hwnd()))
                .collect();
            (chrome, panel, active, bg_pages, fs_page)
        };
        super::windows::order_child_windows(chrome, panel, active, &bg_pages, fs_page);
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    fn order_panel(&self) {}

    /// Park idle agent tabs: hidden again, occlusion detection back on.
    /// The tab the user is looking at only gets its occlusion detection
    /// back; hiding it would blank the window.
    fn park_due_agent_tabs(&self) {
        let now = Instant::now();
        let (due, active): (Vec<TabId>, Option<TabId>) = {
            let state = self.0.lock().unwrap();
            let due = state
                .model
                .tabs()
                .iter()
                .filter(|t| {
                    !t.owner.is_user()
                        && state.pages.get(&t.id).is_some_and(|p| p.stacked)
                        && !Self::agent_in_work(&state, t, now)
                })
                .map(|t| t.id)
                .collect();
            (due, state.model.active_id())
        };
        for id in due {
            if Some(id) != active {
                #[cfg(windows)]
                self.with_cloned_controller2(id, |hwnd, ctrl| {
                    super::windows::set_controller_visible(hwnd, ctrl, false);
                });
                #[cfg(not(windows))]
                self.with_page(id, |view| {
                    let _ = view.set_visible(false);
                });
            }
            #[cfg(target_os = "macos")]
            self.with_cloned_wkwebview(id, |wv| set_occlusion_detection(wv, true));
            self.0.lock().unwrap().pages.entry(id).or_default().stacked = false;
        }
    }

    /// Next park deadline across stacked agent tabs, plus any throttled
    /// audit-drawer refresh waiting for its 1 s window.
    fn next_park_deadline(&self) -> Option<Instant> {
        let state = self.0.lock().unwrap();
        let park = state
            .model
            .tabs()
            .iter()
            .filter(|t| !t.owner.is_user())
            .filter_map(|t| {
                let page = state.pages.get(&t.id)?;
                if !page.stacked {
                    return None;
                }
                if state.driver_shared.is_driven(t.id) {
                    return Some(Instant::now() + AGENT_PARK_IDLE);
                }
                page.bridge_last.map(|t0| t0 + AGENT_PARK_IDLE)
            })
            .min();
        let audit_due = if state.audit_open && !state.audit_in_flight {
            let cur_ver = state
                .bridge_hub
                .as_ref()
                .map(|h| h.audit_version())
                .unwrap_or(0);
            if cur_ver != state.audit_last_sent_version {
                state
                    .audit_last_sent_at
                    .map(|t0| t0 + Duration::from_secs(1))
            } else {
                None
            }
        } else {
            None
        };
        match (park, audit_due) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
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
        let _ = self.spawn_user_tab(focus_address, "");
    }

    /// `url` is only noted, not loaded: the webview of an extension page
    /// must know from the start.
    fn spawn_user_tab(&self, focus_address: bool, url: &str) -> Option<TabId> {
        self.close_suggestions();
        let (window, size, id) = {
            let mut state = self.0.lock().unwrap();
            let id = state.model.open();
            if !url.is_empty()
                && let Some(tab) = state.model.get_mut(id)
            {
                tab.url = url.to_owned();
            }
            state.pages.insert(id, PageRuntime::default());
            (state.window.clone(), state.size, id)
        };
        let window = window?;
        match self.create_page(&window, size, id, None) {
            Ok(view) => {
                let _ = view.set_visible(true);
                self.attach_page_view(id, view);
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
        Some(id)
    }

    /// Bridge agent tab (D-06): appended, never activated, no address
    /// focus. Load is fire-and-forget; returns the id immediately.
    /// Hidden until the first bridge call restacks it (Task 3 state).
    fn open_background_tab(
        &self,
        owner_session: u64,
        url: Option<String>,
        external: bool,
    ) -> Option<TabId> {
        let (window, size, id) = {
            let mut state = self.0.lock().unwrap();
            let id = state.model.open_background(owner_session);
            if let Some(tab) = state.model.get_mut(id) {
                tab.external = external;
            }
            state.pages.insert(
                id,
                PageRuntime {
                    bridge_last: Some(Instant::now()),
                    ..PageRuntime::default()
                },
            );
            (state.window.clone(), state.size, id)
        };
        let window = window?;
        match self.create_page(&window, size, id, None) {
            Ok(view) => {
                let _ = view.set_visible(false);
                self.attach_page_view(id, view);
            }
            Err(e) => {
                self.log_create_error("failed to create agent tab webview", e);
                let mut state = self.0.lock().unwrap();
                state.pages.remove(&id);
                state.model.close(id);
                return None;
            }
        }
        // bridge_last is now: the creating call restacks it on return.
        self.restack_agent_tabs();
        if let Some(url) = url {
            self.load_into(id, url, false);
        }
        self.emit_tabs();
        self.mark_dirty();
        Some(id)
    }

    /// A page asked for a new window (`target=_blank`, `window.open`): it
    /// becomes a tab beside `opener`, with the same owner. WebKit loads
    /// the URL itself. In front only when the user, not an agent, acted
    /// last in the tab they are viewing (D-06).
    /// shortcut: a sleeping opener loses its link to the popup; exempt it
    /// from sleep if long sign-ins break.
    fn open_linked_tab(
        &self,
        opener: TabId,
        url: &str,
        features: wry::NewWindowFeatures,
    ) -> wry::NewWindowResponse {
        use wry::NewWindowResponse::Deny;
        if !url.is_empty() && !page_may_load(url) {
            return Deny;
        }
        #[cfg(target_os = "macos")]
        {
            use wry::WebViewExtMacOS;
            let from = {
                let state = self.0.lock().unwrap();
                let page = state.pages.get(&opener);
                page.and_then(|p| p.view.as_ref()).map(|v| v.webview())
            };
            if from.is_some_and(|wv| super::context_menu::take_private(&wv, url)) {
                return Deny;
            }
        }
        let (window, size, id, in_front) = {
            let mut state = self.0.lock().unwrap();
            let Some(window) = state.window.clone() else {
                return Deny;
            };
            let Some(for_agent) = state.model.get(opener).map(|t| !t.owner.is_user()) else {
                return Deny;
            };
            let agent_tabs = state.model.tabs().iter().filter(|t| !t.owner.is_user());
            if for_agent && agent_tabs.count() >= super::bridge::MAX_AGENT_TABS {
                return Deny;
            }
            let opener_page = state.pages.get(&opener);
            let agent_acted_last = opener_page.is_some_and(|p| {
                p.bridge_last > p.user_last
                    && p.bridge_last
                        .is_some_and(|t| t.elapsed() < Duration::from_secs(5))
            });
            let opener_conversation = state.pages.get(&opener).and_then(|p| p.bridge_conversation);
            let in_front = state.model.active_id() == Some(opener) && !agent_acted_last;
            let bridge_last = linked_tab_bridge_last(
                for_agent,
                opener_page.and_then(|p| p.bridge_last),
                opener_page.and_then(|p| p.user_last),
                Instant::now(),
            );
            let Some(id) = state.model.open_linked(opener) else {
                return Deny;
            };
            state.pages.insert(
                id,
                PageRuntime {
                    opener: Some(opener),
                    bridge_last,
                    // The question about its downloads goes to that conversation.
                    bridge_conversation: bridge_last.and(opener_conversation),
                    ..PageRuntime::default()
                },
            );
            (window, state.size, id, in_front)
        };
        #[cfg(target_os = "macos")]
        let config = Some(features.opener.target_configuration);
        #[cfg(windows)]
        let config = Some(features.opener.environment);
        #[cfg(not(any(target_os = "macos", windows)))]
        let config = {
            let _ = features;
            None
        };
        let view = match self.create_page(&window, size, id, config) {
            Ok(view) => view,
            Err(e) => {
                self.log_create_error("failed to create linked tab webview", e);
                let mut state = self.0.lock().unwrap();
                state.pages.remove(&id);
                state.model.close(id);
                return Deny;
            }
        };
        let _ = view.set_visible(false);
        #[cfg(target_os = "macos")]
        let response = {
            use wry::WebViewExtMacOS;
            let webview = view.webview();
            watch_page_close(&webview);
            wry::NewWindowResponse::Create {
                webview: objc2::rc::Retained::into_super(webview),
            }
        };
        #[cfg(windows)]
        let response = {
            use wry::WebViewExtWindows;
            wry::NewWindowResponse::Create {
                webview: view.webview(),
            }
        };
        // shortcut: no window.opener here; return the platform webview when Linux ships.
        #[cfg(not(any(target_os = "macos", windows)))]
        let response = {
            let _ = view.load_url(url);
            Deny
        };
        self.attach_page_view(id, view);
        self.0.lock().unwrap().driver_shared.note_opened_tab(opener);
        if url.starts_with("http") {
            self.mark_loading(id, url);
        }
        if in_front {
            self.activate_tab(id);
        } else {
            self.restack_agent_tabs();
            self.emit_tabs();
            self.mark_dirty();
        }
        response
    }

    /// `window.close()` in a tab a page opened: back to the opener if the
    /// user was viewing it. Tabs the user opened never close themselves.
    #[cfg(target_os = "macos")]
    fn close_page_closed_tabs(&self) {
        // A view without a window belongs to an already closed tab.
        let closed = CLOSED_BY_PAGE.take();
        for wv in closed.into_iter().filter(|wv| wv.window().is_some()) {
            let Some(id) = self.tab_of_view(objc2::rc::Retained::into_super(wv.clone())) else {
                // Another window's tab.
                CLOSED_BY_PAGE.with_borrow_mut(|closed| closed.push(wv));
                continue;
            };
            let opener = self.0.lock().unwrap().pages.get(&id).and_then(|p| p.opener);
            let Some(opener) = opener else { continue };
            if self.active_id() == Some(id) && self.tab(opener) {
                self.activate_tab(opener);
            }
            self.close_tab(id);
        }
    }

    #[cfg(windows)]
    fn close_page_closed_tabs(&self) {
        let Some(window_id) = self.0.lock().unwrap().window.as_ref().map(|w| w.id()) else {
            return;
        };
        for id in super::windows::take_page_closed_tabs(window_id) {
            let opener = self.0.lock().unwrap().pages.get(&id).and_then(|p| p.opener);
            let Some(opener) = opener else { continue };
            if self.active_id() == Some(id) && self.tab(opener) {
                self.activate_tab(opener);
            }
            self.close_tab(id);
        }
    }

    #[cfg(windows)]
    fn windows_env_and_profile(
        &self,
    ) -> Result<(
        webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Environment,
        Option<String>,
    )> {
        let (kind, profile) = {
            let state = self.0.lock().unwrap();
            (state.kind, state.private_profile.clone())
        };
        let env = match kind {
            WindowKind::Normal => super::windows::normal_environment()?,
            WindowKind::Private => super::windows::private_environment()?,
        };
        Ok((env, profile))
    }

    /// `popup`: set when a page opened this tab; WebKit then loads it.
    fn create_page(
        &self,
        window: &Window,
        size: PhysicalSize<u32>,
        id: TabId,
        popup: Option<PopupConfig>,
    ) -> Result<WebView> {
        // An extension page needs the configuration of its extension, and
        // none of the scripts that serve the agent, who never sees it.
        let extension = is_extension_url(&self.tab_url(id));
        #[cfg(target_os = "macos")]
        let popup = popup.or_else(|| {
            extension
                .then(|| super::extensions::page_config(&self.tab_url(id)))
                .flatten()
        });
        let blank = popup.is_none();
        let linked = self.clone();
        let started = self.clone();
        let finished = self.clone();
        let title = self.clone();
        let ipc = self.clone();
        let kind = self.0.lock().unwrap().kind;
        let builder = page_builder(kind);
        #[cfg(windows)]
        let block_autoplay = settings_snapshot().block_autoplay;
        #[cfg(windows)]
        let builder = {
            use wry::WebViewBuilderExtWindows;
            let (env, profile) = match popup {
                Some(env) => {
                    let profile = self.0.lock().unwrap().private_profile.clone();
                    (env, profile)
                }
                None => self.windows_env_and_profile()?,
            };
            let mut b = builder
                .with_environment(env)
                .with_autoplay(!block_autoplay)
                .with_devtools(cfg!(debug_assertions));
            if let Some(profile) = profile {
                b = b.with_profile_name(profile);
            }
            b
        };
        // D-15: all tabs of one private window share its non-persistent store. WebKit
        // only honours the store at creation time, so it rides in a fresh configuration.
        #[cfg(target_os = "macos")]
        let builder = {
            use objc2_web_kit::{WKUserContentController, WKWebViewConfiguration};
            use wry::WebViewBuilderExtMacos;
            let mtm = objc2::MainThreadMarker::new()
                .ok_or_else(|| anyhow::anyhow!("page webview created off the main thread"))?;
            let (store, users) = {
                let state = self.0.lock().unwrap();
                let users = state.model.get(id).is_some_and(|t| t.owner.is_user());
                (state.private_store.clone(), users)
            };
            let config = match (popup, store) {
                (Some(config), _) => {
                    // The opener's store rides along, but so does its content
                    // controller, whose messages would reach the wrong tab.
                    unsafe {
                        config.setUserContentController(&WKUserContentController::new(mtm));
                    }
                    config
                }
                (None, Some(store)) => {
                    let config = unsafe { WKWebViewConfiguration::new(mtm) };
                    unsafe { config.setWebsiteDataStore(&store) };
                    config
                }
                (None, None) => {
                    let config = unsafe { WKWebViewConfiguration::new(mtm) };
                    // Not in the agent's tabs: an extension there would fill
                    // in passwords or sign for the agent.
                    if users {
                        super::extensions::attach(&config);
                    }
                    config
                }
            };
            let block_autoplay = settings_snapshot().block_autoplay;
            if block_autoplay {
                use objc2_web_kit::WKAudiovisualMediaTypes;
                unsafe {
                    config.setMediaTypesRequiringUserActionForPlayback(
                        WKAudiovisualMediaTypes::Audio,
                    );
                }
            }
            // A tab that wakes up has no entry yet.
            self.0
                .lock()
                .unwrap()
                .pages
                .entry(id)
                .or_default()
                .extensions = unsafe { config.webExtensionController() }.is_some();
            // wry's own autoplay switch would reset the line above.
            builder
                .with_webview_configuration(config)
                .with_autoplay(!block_autoplay)
        };
        let builder = if blank {
            let html = translate_page(
                NEW_TAB_HTML,
                &[
                    "New Tab",
                    "Search or enter an address to get started. Press ⌘L to jump to the address bar.",
                ],
            );
            let html = super::shortcuts::replace_glyphs_for_platform(&html, cfg!(windows));
            builder.with_html(html)
        } else {
            builder
        };
        // macOS & Windows: page world gets ONLY the minimal closed-shadow
        // recorder; the driver prelude runs in the isolated content world
        // (WKContentWorld on macOS, CDP isolated world on Windows). Elsewhere
        // the frozen prelude is the init script (page world; closure state).
        #[cfg(any(target_os = "macos", windows))]
        let init_js = RECORDER_JS;
        #[cfg(not(any(target_os = "macos", windows)))]
        let init_js = PRELUDE_JS;
        #[cfg(windows)]
        let bounds = self.0.lock().unwrap().windows_rects().1;
        #[cfg(not(windows))]
        let bounds = {
            let state = self.0.lock().unwrap();
            page_bounds_for(
                size,
                state.panel_open,
                state.panel_width,
                state.effective_layout(),
                state.bookmarks_bar,
            )
        };
        let builder = if extension {
            builder
        } else {
            builder
                .with_initialization_script(init_js)
                .with_initialization_script(EDITED_JS)
        };
        let builder = builder
            // No with_background_color: on macOS wry then turns off WebKit's own
            // white canvas, and unstyled pages go black-on-dark in dark mode.
            .with_navigation_handler(|url| page_may_load(&url));
        // On macOS `downloads::install` takes over from wry's delegate; without
        // this wry cancels. On Windows we register `add_DownloadStarting`
        // directly below, so setting wry's cancelling handler would cancel first.
        #[cfg(not(windows))]
        let builder = builder.with_download_started_handler(|_, _| false);
        let view = build_child(
            builder
                .with_new_window_req_handler(move |url, features| {
                    linked.open_linked_tab(id, &url, features)
                })
                .with_document_title_changed_handler(move |t| title.on_title_changed(id, t))
                .with_on_page_load_handler(move |event, url| match event {
                    wry::PageLoadEvent::Started => started.on_started(id, &url),
                    // Windows: `attach_page_events` calls it, once it knows
                    // whether the load failed.
                    wry::PageLoadEvent::Finished => {
                        #[cfg(not(windows))]
                        finished.on_finished(id);
                    }
                })
                .with_ipc_handler(move |request: Request<String>| {
                    ipc.on_page_message(id, request.body());
                }),
            window,
            bounds,
        )?;
        #[cfg(windows)]
        {
            use tao::platform::windows::WindowExtWindows;
            use wry::WebViewExtWindows;
            let nav_flags = {
                let mut state = self.0.lock().unwrap();
                state.pages.entry(id).or_default().nav_flags.clone()
            };
            let wv = view.webview();
            let ctrl = view.controller();
            let win_id = window.id();
            let weak_cheat = Arc::downgrade(&self.0);
            super::windows::attach_accelerator_handler(
                &ctrl,
                win_id,
                Box::new(move || {
                    weak_cheat
                        .upgrade()
                        .is_some_and(|s| s.lock().unwrap().cheat_open)
                }),
            );
            let weak_dlg = Arc::downgrade(&self.0);
            super::windows::attach_page_events(
                &wv,
                win_id,
                id,
                nav_flags.clone(),
                block_autoplay,
                Box::new(move || finished.on_finished(id)),
                Box::new(move || {
                    let arc = weak_dlg.upgrade()?;
                    let (hwnd, agent_tab, driven, bridge_acted_last, hub, page_conv) = {
                        let state = arc.lock().unwrap();
                        let tab = state.model.get(id)?;
                        let hwnd = state.window.as_ref()?.hwnd();
                        let agent_tab = !tab.owner.is_user();
                        let driven = state.driver_shared.is_driven(id)
                            || state.driver_pending.iter().any(|p| p.cmd.tab == id);
                        let page = state.pages.get(&id);
                        let bridge_acted_last = page
                            .is_none_or(|p| p.bridge_last.is_some() && p.bridge_last > p.user_last);
                        let page_conv = page.and_then(|p| p.bridge_conversation);
                        (
                            hwnd,
                            agent_tab,
                            driven,
                            bridge_acted_last,
                            state.bridge_hub.clone(),
                            page_conv,
                        )
                    };
                    let turn_active = if bridge_acted_last {
                        hub.zip(page_conv).map(|(h, c)| h.active_turn(c).is_some())
                    } else {
                        Some(false)
                    };
                    let weak_alive = Arc::downgrade(&arc);
                    let tab_alive: Box<dyn Fn() -> bool> = Box::new(move || {
                        let Some(arc) = weak_alive.upgrade() else {
                            return false;
                        };
                        let state = arc.lock().unwrap();
                        state.window.is_some()
                            && state.model.get(id).is_some()
                            && state.pages.get(&id).is_some_and(|p| p.view.is_some())
                    });
                    Some(super::windows::ScriptDialogContext {
                        facts: super::windows::ScriptDialogFacts {
                            agent_tab,
                            driven,
                            bridge_acted_last,
                            turn_active,
                        },
                        hwnd,
                        tab_alive,
                    })
                }),
            );
            let weak_dl = Arc::downgrade(&self.0);
            super::downloads::install(
                &wv,
                win_id,
                id,
                nav_flags,
                Box::new(move || {
                    let arc = weak_dl.upgrade()?;
                    let (origin, hwnd, shown_in, raw) = {
                        let state = arc.lock().unwrap();
                        let tab = state.model.get(id)?;
                        let hwnd = state.window.as_ref()?.hwnd();
                        let opener = state
                            .pages
                            .get(&id)
                            .filter(|p| !p.committed && !p.showing_error)
                            .and_then(|p| p.opener);
                        let opener_has_view = opener
                            .and_then(|o| state.pages.get(&o))
                            .is_some_and(|p| p.view.is_some());
                        let shown_in = opener.filter(|_| opener_has_view).unwrap_or(id);
                        let agent_tab = !tab.owner.is_user();
                        let agent_last = state
                            .pages
                            .get(&id)
                            .is_none_or(|p| p.bridge_last.is_some() && p.bridge_last > p.user_last);
                        let driven = state.driver_shared.is_driven(id)
                            || state.driver_pending.iter().any(|p| p.cmd.tab == id);
                        let agent = agent_tab || agent_last || driven;
                        let origin = super::downloads::Origin {
                            private: state.kind == WindowKind::Private,
                            agent,
                        };
                        let raw = if agent {
                            let owner_session = match tab.owner {
                                super::tabs::TabOwner::Agent(session) => Some(session),
                                _ => None,
                            };
                            let page_conv =
                                state.pages.get(&id).and_then(|p| p.bridge_conversation);
                            let title = state
                                .model
                                .get(shown_in)
                                .map(|t| t.title.clone())
                                .unwrap_or_default();
                            let current_conv = state
                                .acp_client
                                .as_ref()
                                .filter(|c| !c.is_ended())
                                .and_then(|c| c.conversation());
                            Some((
                                state.bridge_hub.clone(),
                                current_conv,
                                owner_session,
                                page_conv,
                                title,
                            ))
                        } else {
                            None
                        };
                        (origin, hwnd, shown_in, raw)
                    };
                    let agent = if origin.agent {
                        match raw {
                            Some((Some(hub), current_conv, owner_session, page_conv, title)) => {
                                let resolved = match owner_session {
                                    Some(session) => hub.conversation_for(session),
                                    None => page_conv,
                                };
                                // Only the live conversation of this window may ask.
                                let conversation = resolved.filter(|c| Some(*c) == current_conv);
                                let agent_name = conversation
                                    .map(|c| hub.agent_name(c))
                                    .unwrap_or_else(|| Shared(arc.clone()).current_agent().1);
                                let stops = conversation.and_then(|c| hub.stops(c)).unwrap_or(0);
                                Some(super::downloads::AgentDownload {
                                    hub,
                                    conversation,
                                    stops,
                                    tab: shown_in,
                                    title,
                                    agent: agent_name,
                                })
                            }
                            _ => None,
                        }
                    } else {
                        None
                    };
                    let weak_alive = Arc::downgrade(&arc);
                    let tab_alive: Box<dyn Fn() -> bool> = Box::new(move || {
                        let Some(arc) = weak_alive.upgrade() else {
                            return false;
                        };
                        let state = arc.lock().unwrap();
                        if state.window.is_none() {
                            return false;
                        }
                        let shown_ok = state.model.get(shown_in).is_some()
                            && state.pages.get(&shown_in).is_some_and(|p| p.view.is_some());
                        let source_ok = id == shown_in
                            || (state.model.get(id).is_some()
                                && state.pages.get(&id).is_some_and(|p| p.view.is_some()));
                        shown_ok && source_ok
                    });
                    Some(super::windows::downloads::DownloadClassification {
                        origin,
                        hwnd,
                        agent,
                        tab_alive,
                    })
                }),
            );
            let _ = size;
        }
        // A new view lands on top; on a new tab the panel covers the page.
        #[cfg(target_os = "macos")]
        {
            use wry::WebViewExtMacOS;
            let above = {
                let state = self.0.lock().unwrap();
                state
                    .panel
                    .as_ref()
                    .or(state.chrome.as_ref())
                    .map(|v| v.webview())
            };
            let page_wv = view.webview();
            if let Some(above) = above
                && let Some(parent) = unsafe { page_wv.superview() }
            {
                parent.addSubview_positioned_relativeTo(
                    &page_wv,
                    objc2_app_kit::NSWindowOrderingMode::Below,
                    Some(&above),
                );
            }
        }
        self.order_panel();
        // macOS: install the driver prelude in the dedicated named
        // content world for every future document in this webview.
        // The on-demand verb ensure (js.rs) also covers documents that
        // loaded before this ran.
        #[cfg(target_os = "macos")]
        {
            use wry::WebViewExtMacOS;
            set_webview_corner_radius(&view.webview(), CARD_RADIUS);
            if !extension {
                install_driver_world(&view);
            }
            super::context_menu::install(&view.webview());
            super::downloads::install(&view.webview());
            super::adblock::install(&view.webview());
            suppress_page_focus(&view.webview(), self.active_id() != Some(id));
            // Popup blocker: window.open needs a click or key press.
            unsafe {
                view.webview()
                    .configuration()
                    .preferences()
                    .setJavaScriptCanOpenWindowsAutomatically(false);
            }
        }
        Ok(view)
    }

    // ---- Lume page ----

    fn lume_page_id(&self) -> Option<TabId> {
        let state = self.0.lock().unwrap();
        let (id, _) = state.lume_page?;
        state.model.get(id).is_some_and(is_lume_tab).then_some(id)
    }

    fn eval_lume(&self, id: TabId, script: &str) {
        #[cfg(target_os = "macos")]
        {
            use wry::WebViewExtMacOS;
            let wv = {
                let state = self.0.lock().unwrap();
                state
                    .pages
                    .get(&id)
                    .and_then(|p| p.view.as_ref())
                    .map(|v| v.webview())
            };
            if let Some(wv) = wv {
                use objc2_foundation::NSString;
                unsafe {
                    wv.evaluateJavaScript_completionHandler(&NSString::from_str(script), None);
                }
            }
        }
        #[cfg(windows)]
        {
            use wry::WebViewExtWindows;
            let wv = {
                let state = self.0.lock().unwrap();
                state
                    .pages
                    .get(&id)
                    .and_then(|p| p.view.as_ref())
                    .map(|v| v.webview())
            };
            if let Some(wv) = wv {
                super::windows::eval_script(&wv, script);
            }
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            let state = self.0.lock().unwrap();
            if let Some(view) = state.pages.get(&id).and_then(|p| p.view.as_ref()) {
                let _ = view.evaluate_script(script);
            }
        }
    }

    fn send_page_event_to(&self, id: TabId, event: &PageEvent) {
        let valid = {
            let state = self.0.lock().unwrap();
            state.lume_page.map(|(tab, _)| tab) == Some(id)
                && state.model.get(id).is_some_and(is_lume_tab)
                && state.pages.get(&id).is_some_and(|p| p.view.is_some())
        };
        if !valid {
            return;
        }
        let Ok(json) = serde_json::to_string(event) else {
            return;
        };
        self.eval_lume(id, &format!("window.__lume_receive({json})"));
    }

    fn notify_lume_page(&self, event: &PageEvent) {
        if let Some(id) = self.lume_page_id() {
            self.send_page_event_to(id, event);
        }
    }

    fn notify_history_changed(&self) {
        self.notify_lume_page(&PageEvent::HistoryChanged);
    }

    fn send_page_settings_to_current(&self) {
        let Some(id) = self.lume_page_id() else {
            return;
        };
        let values = app_settings().clone();
        let download_dir_shown = effective_download_dir();
        let extensions = extension_items();
        let agents = agent_items();
        let api_connections = api_connection_items(&values.api_connections);
        {
            let mut state = self.0.lock().unwrap();
            if state.lume_page.map(|(tab, _)| tab) == Some(id) {
                state.lume_ext_sent = Some(extensions.clone());
            }
        }
        self.send_page_event_to(
            id,
            &PageEvent::Settings {
                values,
                download_dir_shown,
                extensions,
                agents,
                api_connections,
            },
        );
    }

    fn send_page_bookmarks_to_current(&self) {
        let Some(id) = self.lume_page_id() else {
            return;
        };
        let items = super::library::shared()
            .bookmarks()
            .into_iter()
            .map(|b| BookmarkItem {
                id: b.id,
                parent: b.parent,
                title: b.title,
                url: b.url,
            })
            .collect();
        self.send_page_event_to(id, &PageEvent::Bookmarks { items });
    }

    fn refresh_bookmarks(&self) {
        broadcast_bookmarks_changed();
    }

    fn sync_bookmarks_bar(&self, visible: bool, items: &[BookmarkBarItem]) {
        let (vis_changed, should_emit) = {
            let mut state = self.0.lock().unwrap();
            let vis_changed = state.bookmarks_bar != visible;
            state.bookmarks_bar = visible;
            let next = (visible, items.to_vec());
            let should_emit = state.bookmarks_bar_sent.as_ref() != Some(&next);
            if should_emit {
                state.bookmarks_bar_sent = Some(next);
            }
            (vis_changed, should_emit)
        };
        if vis_changed {
            self.relayout();
        }
        if should_emit {
            self.emit(&ChromeEvent::Bookmarks {
                visible,
                items: items.to_vec(),
            });
        }
    }

    fn toggle_bookmarks_bar(&self) {
        update_settings(|s| s.bookmarks_bar = !s.bookmarks_bar);
    }

    fn set_bookmarks_side_open(&self, open: bool) {
        let private = self.0.lock().unwrap().kind == WindowKind::Private;
        if private {
            self.0.lock().unwrap().bookmarks_side_open = open;
            self.emit(&ChromeEvent::BookmarksSideOpen { open });
        } else {
            update_settings(|s| s.bookmarks_side_open = open);
        }
    }

    fn open_bookmark_by_id(&self, id: i64, new_tab: bool) {
        let Some(href) = resolve_bookmark_open(super::library::shared(), id) else {
            return;
        };
        if new_tab {
            if let Some(tab) = self.spawn_user_tab(false, "") {
                self.load_into(tab, href, false);
            }
        } else {
            self.close_suggestions();
            let Some(tab_id) = self.active_id() else {
                return;
            };
            self.take_over(tab_id);
            self.navigate_to(tab_id, href);
        }
    }

    fn delete_bookmark_by_id(&self, id: i64) {
        super::library::shared().delete_bookmark(id);
        broadcast_bookmarks_changed();
    }

    fn build_page_downloads(&self) -> Vec<pages_ipc::DownloadItem> {
        super::library::shared()
            .downloads(500)
            .into_iter()
            .map(|item| {
                let mut state = item.state;
                let mut received = item.received;
                let mut total = item.total;
                if state == "running"
                    && let Some((live_state, got, size)) = live_download(item.id)
                {
                    state = live_state.to_string();
                    received = got;
                    total = size;
                }
                state = page_download_state(&state, std::path::Path::new(&item.path).exists());
                pages_ipc::DownloadItem {
                    id: item.id,
                    name: item.name,
                    url: item.url,
                    state,
                    received,
                    total,
                    at: item.at,
                }
            })
            .collect()
    }

    fn send_page_downloads_event(&self, force: bool) {
        let Some(id) = self.lume_page_id() else {
            return;
        };
        let ver = super::library::shared().downloads_version();
        let running = {
            let state = self.0.lock().unwrap();
            #[cfg(any(target_os = "macos", windows))]
            {
                state.downloads_sent.map_or(0, |s| s.running)
            }
            #[cfg(not(any(target_os = "macos", windows)))]
            {
                let _ = &state;
                0
            }
        };
        let items = self.build_page_downloads();
        let event = PageEvent::Downloads { items };
        let sig = serde_json::to_string(&event).unwrap_or_default();
        {
            let mut state = self.0.lock().unwrap();
            if state.lume_page.map(|(tab, _)| tab) != Some(id) {
                return;
            }
            state.lume_downloads_at = Some(Instant::now());
            state.lume_downloads_running = running;
            state.lume_downloads_ver = ver;
            if state.lume_page == Some((id, Section::Downloads))
                && state.model.active_id() == Some(id)
            {
                state.lume_downloads_shown = true;
            }
            if !force && state.lume_downloads_sig.as_ref() == Some(&sig) {
                return;
            }
            state.lume_downloads_sig = Some(sig);
        }
        self.send_page_event_to(id, &event);
    }

    fn open_page_section(&self, section: Section) {
        self.open_page_section_anchor(section, None);
    }

    fn open_page_section_anchor(&self, section: Section, anchor: Option<String>) {
        let private = self.0.lock().unwrap().kind == WindowKind::Private;
        if private {
            let target = NORMAL_WINDOWS.with(|list| {
                let mut list = list.borrow_mut();
                list.retain(|w| w.strong_count() > 0);
                list.iter().find_map(|w| w.upgrade())
            });
            if let Some(arc) = target {
                let normal = Shared(arc);
                normal.open_page_section_anchor(section, anchor);
                let window = normal.0.lock().unwrap().window.clone();
                if let Some(window) = window {
                    window.set_focus();
                }
            }
            return;
        }
        self.open_page_section_normal(section, anchor);
    }

    fn open_settings_from_panel(&self, section: &str) {
        match section {
            "agent" | "new-tab" | "clear-data" => {
                self.open_page_section_anchor(Section::Settings, Some(section.to_string()));
            }
            "history" | "bookmarks" | "downloads" | "settings" => {
                if let Some(section) = Section::from_key(section) {
                    self.open_page_section_anchor(section, None);
                }
            }
            _ => {}
        }
    }

    fn open_page_section_normal(&self, section: Section, anchor: Option<String>) {
        let existing = {
            let state = self.0.lock().unwrap();
            state
                .lume_page
                .map(|(id, _)| id)
                .filter(|id| state.model.get(*id).is_some_and(is_lume_tab))
        };
        if let Some(id) = existing {
            {
                let mut state = self.0.lock().unwrap();
                state.lume_page = Some((id, section));
                state.lume_anchor = anchor.clone();
                if let Some(tab) = state.model.get_mut(id) {
                    tab.title = section_title(section);
                }
            }
            if self.active_id() != Some(id) {
                self.activate_tab(id);
            } else {
                self.emit_tabs();
                self.emit_active();
            }
            self.send_page_event_to(
                id,
                &PageEvent::Section {
                    name: section,
                    anchor,
                },
            );
            #[cfg(windows)]
            self.with_cloned_controller2(id, |_, ctrl| {
                super::windows::focus_controller(ctrl);
            });
            #[cfg(not(windows))]
            self.with_page(id, |view| {
                let _ = view.focus();
            });
            return;
        }
        let Some(id) = self.spawn_lume_tab(section, anchor) else {
            return;
        };
        #[cfg(windows)]
        self.with_cloned_controller2(id, |_, ctrl| {
            super::windows::focus_controller(ctrl);
        });
        #[cfg(not(windows))]
        self.with_page(id, |view| {
            let _ = view.focus();
        });
    }

    fn spawn_lume_tab(&self, section: Section, anchor: Option<String>) -> Option<TabId> {
        let (window, size, id) = {
            let mut state = self.0.lock().unwrap();
            let id = state.model.open();
            if let Some(tab) = state.model.get_mut(id) {
                tab.lume_page = true;
                tab.url = String::new();
                tab.title = section_title(section);
                tab.loading = false;
            }
            state.pages.insert(id, PageRuntime::default());
            state.lume_page = Some((id, section));
            state.lume_anchor = anchor;
            state.lume_ext_sent = None;
            state.lume_downloads_sig = None;
            state.lume_downloads_at = None;
            state.lume_downloads_shown = false;
            state.lume_downloads_running = 0;
            state.lume_downloads_ver = 0;
            (state.window.clone(), state.size, id)
        };
        let window = window?;
        match self.create_lume_page(&window, size, id, section) {
            Ok(view) => {
                let _ = view.set_visible(true);
                self.attach_page_view(id, view);
            }
            Err(e) => {
                self.log_create_error("failed to create Lume page webview", e);
                let mut state = self.0.lock().unwrap();
                state.pages.remove(&id);
                state.model.close(id);
                state.lume_page = None;
                return None;
            }
        }
        self.sync_visibility();
        self.emit(&ChromeEvent::TabActivated { tab_id: id.0 });
        self.emit_tabs();
        self.emit_active();
        self.mark_dirty();
        Some(id)
    }

    fn create_lume_page(
        &self,
        window: &Window,
        size: PhysicalSize<u32>,
        id: TabId,
        section: Section,
    ) -> Result<WebView> {
        let ipc = self.clone();
        let (panel_open, panel_width, layout, bookmarks_bar) = {
            let state = self.0.lock().unwrap();
            (
                state.panel_open,
                state.panel_width,
                state.effective_layout(),
                state.bookmarks_bar,
            )
        };
        let settings = settings_snapshot();
        let (system_theme, kind) = {
            let state = self.0.lock().unwrap();
            (state.theme, state.kind)
        };
        let effective = effective_ui_theme(&settings.theme, system_theme);
        let bg = if kind == WindowKind::Private {
            FRAME_PRIVATE
        } else {
            content_dominant(&settings.color_theme, effective)
        };
        #[cfg(windows)]
        let bounds = self.0.lock().unwrap().windows_rects().1;
        #[cfg(not(windows))]
        let bounds = page_bounds_for(size, panel_open, panel_width, layout, bookmarks_bar);
        let builder = WebViewBuilder::new()
            .with_custom_protocol("lume".into(), chrome_protocol)
            .with_url(lume_page_url(section))
            .with_background_color(bg)
            .with_navigation_handler(|url| {
                url == "lume://chrome/pages.html"
                    || url.starts_with("lume://chrome/pages.html#")
                    || url == "http://lume.chrome/pages.html"
                    || url.starts_with("http://lume.chrome/pages.html#")
            })
            .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny)
            .with_ipc_handler(move |request: Request<String>| {
                if let Some(cmd) = pages_ipc::parse_command(request.body()) {
                    ipc.handle_page_command(id, cmd);
                }
            });
        #[cfg(windows)]
        let builder = {
            use wry::WebViewBuilderExtWindows;
            let (env, profile) = self.windows_env_and_profile()?;
            let mut b = builder
                .with_environment(env)
                .with_devtools(cfg!(debug_assertions));
            if let Some(profile) = profile {
                b = b.with_profile_name(profile);
            }
            b
        };
        let view = build_child(builder, window, bounds)?;
        #[cfg(windows)]
        {
            use wry::WebViewExtWindows;
            let wv = view.webview();
            let ctrl = view.controller();
            let weak_cheat = Arc::downgrade(&self.0);
            super::windows::attach_accelerator_handler(
                &ctrl,
                window.id(),
                Box::new(move || {
                    weak_cheat
                        .upgrade()
                        .is_some_and(|s| s.lock().unwrap().cheat_open)
                }),
            );
            super::windows::apply_interface_appearance(&wv, &settings.theme);
            super::windows::set_webview_background(&ctrl, bg);
            let _ = (size, panel_open, panel_width, layout, bookmarks_bar);
        }
        #[cfg(target_os = "macos")]
        {
            use wry::WebViewExtMacOS;
            let above = {
                let state = self.0.lock().unwrap();
                state
                    .panel
                    .as_ref()
                    .or(state.chrome.as_ref())
                    .map(|v| v.webview())
            };
            let page_wv = view.webview();
            if let Some(above) = above
                && let Some(parent) = unsafe { page_wv.superview() }
            {
                parent.addSubview_positioned_relativeTo(
                    &page_wv,
                    objc2_app_kit::NSWindowOrderingMode::Below,
                    Some(&above),
                );
            }
            let wv = view.webview();
            set_webview_corner_radius(&wv, CARD_RADIUS);
            suppress_page_focus(&wv, self.active_id() != Some(id));
            apply_interface_appearance(&wv, &settings.theme);
            set_webview_background(&wv, bg);
        }
        self.order_panel();
        Ok(view)
    }

    fn replace_lume_tab(&self, id: TabId, url: String) {
        let (window, size, prev_extensions) = {
            let state = self.0.lock().unwrap();
            let is_lume = state.model.get(id).is_some_and(is_lume_tab);
            if !is_lume {
                return;
            }
            #[cfg(target_os = "macos")]
            let prev_extensions = state.pages.get(&id).is_some_and(|p| p.extensions);
            #[cfg(not(target_os = "macos"))]
            let prev_extensions = false;
            (state.window.clone(), state.size, prev_extensions)
        };
        let Some(window) = window else { return };
        let view = match self.create_page(&window, size, id, None) {
            Ok(view) => view,
            Err(e) => {
                #[cfg(target_os = "macos")]
                if let Some(page) = self.0.lock().unwrap().pages.get_mut(&id) {
                    page.extensions = prev_extensions;
                }
                #[cfg(not(target_os = "macos"))]
                let _ = prev_extensions;
                self.log_create_error("failed to replace Lume page tab", e);
                return;
            }
        };
        let _ = view.set_visible(true);
        #[cfg(target_os = "macos")]
        let observer = {
            use wry::WebViewExtMacOS;
            FullscreenObserver::new(
                objc2::rc::Retained::into_super(view.webview()),
                id,
                self.clone(),
            )
        };
        let (replaced, dropped) = {
            let mut state = self.0.lock().unwrap();
            if !state.model.get(id).is_some_and(is_lume_tab) {
                #[cfg(target_os = "macos")]
                let dropped = (observer, Some(view));
                #[cfg(not(target_os = "macos"))]
                let dropped = ((), Some(view));
                (false, dropped)
            } else {
                if state.lume_page.map(|(tab, _)| tab) == Some(id) {
                    state.lume_page = None;
                }
                state.lume_ext_sent = None;
                state.lume_downloads_sig = None;
                state.lume_downloads_at = None;
                state.lume_downloads_shown = false;
                state.lume_downloads_running = 0;
                state.lume_downloads_ver = 0;
                if let Some(tab) = state.model.get_mut(id) {
                    tab.lume_page = false;
                    tab.url = url.clone();
                    tab.secure = is_secure(&url);
                    tab.loading = true;
                }
                let old = state.pages.get_mut(&id).map(|page| {
                    #[cfg(target_os = "macos")]
                    let old_observer = std::mem::replace(&mut page.fullscreen_observer, observer);
                    #[cfg(not(target_os = "macos"))]
                    let old_observer = ();
                    page.html_fullscreen = false;
                    let old_view = page.view.replace(view);
                    (old_observer, old_view)
                });
                let dropped = match old {
                    Some(d) => d,
                    None => {
                        #[cfg(target_os = "macos")]
                        let d = (None, None);
                        #[cfg(not(target_os = "macos"))]
                        let d = ((), None);
                        d
                    }
                };
                (true, dropped)
            }
        };
        drop(dropped);
        if replaced {
            self.load_into(id, url, false);
        }
    }

    fn record_visit_if_allowed(&self, id: TabId, consume_skip: bool) {
        let info = {
            let mut state = self.0.lock().unwrap();
            let kind = state.kind;
            let Some(tab) = state.model.get(id) else {
                return;
            };
            let user_tab = tab.owner.is_user();
            let lume = is_lume_tab(tab);
            let extension = is_extension_url(&tab.url);
            let url = tab.url.clone();
            let title = tab.title.clone();
            let Some(page) = state.pages.get_mut(&id) else {
                return;
            };
            #[cfg(target_os = "macos")]
            let wv = {
                use wry::WebViewExtMacOS;
                page.view.as_ref().map(|v| v.webview())
            };
            #[cfg(windows)]
            let wv = {
                use wry::WebViewExtWindows;
                page.view.as_ref().map(|v| v.webview())
            };
            let skip = page.history_skip;
            if consume_skip {
                page.history_skip = false;
            }
            let error_page =
                page.showing_error || page.failed_url.as_ref().is_some_and(|u| !u.is_empty());
            let facts = VisitFacts {
                private: kind == WindowKind::Private,
                user_tab,
                lume_page: lume,
                extension,
                error_page,
                restored_or_woken: skip,
            };
            #[cfg(any(target_os = "macos", windows))]
            let out = (facts, url, title, wv);
            #[cfg(not(any(target_os = "macos", windows)))]
            let out = (facts, url, title);
            out
        };
        if should_record_visit(info.0, &info.1) {
            #[cfg(target_os = "macos")]
            let title = match info.3 {
                // The tab keeps the last title on a page without one.
                Some(wv) => unsafe { wv.title() }.map_or_else(String::new, |t| t.to_string()),
                None => info.2,
            };
            #[cfg(windows)]
            let title = match info.3 {
                Some(wv) => super::windows::webview_title(&wv).unwrap_or(info.2),
                None => info.2,
            };
            #[cfg(not(any(target_os = "macos", windows)))]
            let title = info.2;
            super::library::shared().visit(&info.1, &title);
            self.notify_history_changed();
        }
    }

    fn emit_bookmark_state(&self) {
        let url = {
            let state = self.0.lock().unwrap();
            if state.kind == WindowKind::Private {
                None
            } else {
                state
                    .model
                    .active_tab()
                    .filter(|t| !is_lume_tab(t) && is_http_url(&t.url))
                    .map(|t| t.url.clone())
            }
        };
        let visible = url.is_some();
        let bookmarked = url
            .as_deref()
            .is_some_and(|u| super::library::shared().bookmarked(u).is_some());
        let next = (visible, bookmarked);
        let should_send = {
            let mut state = self.0.lock().unwrap();
            if state.bookmark_sent == Some(next) {
                false
            } else {
                state.bookmark_sent = Some(next);
                true
            }
        };
        if should_send {
            self.emit(&ChromeEvent::BookmarkState {
                visible,
                bookmarked,
            });
        }
    }

    fn toggle_bookmark(&self) {
        let info = {
            let state = self.0.lock().unwrap();
            if state.kind == WindowKind::Private {
                return;
            }
            let Some(tab) = state.model.active_tab() else {
                return;
            };
            if is_lume_tab(tab) || !is_http_url(&tab.url) {
                return;
            }
            let title = if tab.title.trim().is_empty() {
                tab.url.clone()
            } else {
                tab.title.clone()
            };
            (tab.url.clone(), title, tab.favicon.clone())
        };
        let (url, title, favicon) = info;
        let library = super::library::shared();
        if let Some(id) = library.bookmarked(&url) {
            library.delete_bookmark(id);
        } else if library
            .save_bookmark(None, None, &title, Some(&url))
            .is_some()
        {
            record_favicon_for_bookmark(library, false, &url, favicon.as_deref());
        }
        self.refresh_bookmarks();
    }

    fn handle_page_command(&self, id: TabId, cmd: PageCommand) {
        let current = {
            let state = self.0.lock().unwrap();
            state.lume_page.map(|(tab, _)| tab) == Some(id)
                && state.model.get(id).is_some_and(is_lume_tab)
        };
        if !current {
            return;
        }
        match cmd {
            PageCommand::Ready => {
                let (section, anchor) = {
                    let mut state = self.0.lock().unwrap();
                    let section = state
                        .lume_page
                        .filter(|(tab, _)| *tab == id)
                        .map(|(_, section)| section)
                        .unwrap_or(Section::History);
                    let anchor = state.lume_anchor.take();
                    (section, anchor)
                };
                self.send_page_event_to(
                    id,
                    &PageEvent::Section {
                        name: section,
                        anchor,
                    },
                );
                let settings = settings_snapshot();
                if !settings.api_connections.is_empty() {
                    request_api_key_status(&settings.api_connections);
                }
                self.emit_page_appearance(&settings);
                self.send_page_settings_to_current();
                self.send_page_bookmarks_to_current();
                if section == Section::Downloads {
                    self.send_page_downloads_event(true);
                }
            }
            PageCommand::Open { url, new_tab } => {
                if !is_http_url(&url) {
                    return;
                }
                let Ok(parsed) = url::Url::parse(&url) else {
                    return;
                };
                let href = parsed.to_string();
                if new_tab {
                    if let Some(tab) = self.spawn_user_tab(false, "") {
                        self.load_into(tab, href, false);
                    }
                } else {
                    self.0.lock().unwrap().lume_open = Some((id, href));
                    wake_loop();
                }
            }
            PageCommand::HistoryQuery { query, before } => {
                let rows = super::library::shared().history(&query, before, 101);
                let more = rows.len() > 100;
                let items = rows
                    .into_iter()
                    .take(100)
                    .map(|h| pages_ipc::HistoryItem {
                        id: h.id,
                        url: h.url,
                        title: h.title,
                        at: h.at,
                    })
                    .collect();
                self.send_page_event_to(
                    id,
                    &PageEvent::History {
                        query,
                        before,
                        items,
                        more,
                    },
                );
            }
            PageCommand::HistoryDelete { id: visit_id } => {
                super::library::shared().delete_visit(visit_id);
                self.notify_history_changed();
            }
            PageCommand::BookmarksGet => self.send_page_bookmarks_to_current(),
            PageCommand::BookmarkSave {
                id: bookmark_id,
                parent,
                title,
                url,
            } => {
                super::library::shared().save_bookmark(bookmark_id, parent, &title, url.as_deref());
                self.refresh_bookmarks();
            }
            PageCommand::BookmarkMove {
                id: bookmark_id,
                parent,
                index,
            } => {
                super::library::shared().move_bookmark(bookmark_id, parent, index.max(0) as usize);
                self.refresh_bookmarks();
            }
            PageCommand::BookmarkDelete { id: bookmark_id } => {
                super::library::shared().delete_bookmark(bookmark_id);
                self.refresh_bookmarks();
            }
            PageCommand::BookmarksImport => {
                #[cfg(windows)]
                let event = PageEvent::ImportDone {
                    added: 0,
                    error: Some(tr("Comet import is not available on Windows.").into()),
                };
                #[cfg(not(windows))]
                let event = {
                    let path = dirs::home_dir()
                        .map(|h| h.join("Library/Application Support/Comet/Default/Bookmarks"));
                    match path {
                        Some(path) if path.exists() => {
                            match super::library::shared().import_chromium(&path) {
                                Ok(added) => {
                                    self.refresh_bookmarks();
                                    PageEvent::ImportDone { added, error: None }
                                }
                                Err(e) => {
                                    tracing::warn!("bookmarks import: {e}");
                                    PageEvent::ImportDone {
                                        added: 0,
                                        error: Some(
                                            tr("Comet bookmarks file is not valid.").into(),
                                        ),
                                    }
                                }
                            }
                        }
                        _ => PageEvent::ImportDone {
                            added: 0,
                            error: Some(tr("Comet bookmarks file not found.").into()),
                        },
                    }
                };
                self.send_page_event_to(id, &event);
            }
            PageCommand::DownloadAction { id: dl_id, action } => {
                match action {
                    DownloadAction::Open => {
                        if let Some(path) = super::library::shared().download_path(dl_id) {
                            let path = std::path::PathBuf::from(path);
                            if path.exists() {
                                open_download_path(&path);
                            }
                        }
                    }
                    DownloadAction::Reveal => {
                        if let Some(path) = super::library::shared().download_path(dl_id) {
                            let path = std::path::PathBuf::from(path);
                            if path.exists() {
                                reveal_download_path(&path);
                            }
                        }
                    }
                    DownloadAction::Cancel => cancel_download(dl_id),
                    DownloadAction::Remove => super::library::shared().remove_download(dl_id),
                }
                self.send_page_downloads_event(true);
            }
            PageCommand::DownloadsClear => {
                super::library::shared().clear_finished_downloads();
                self.send_page_downloads_event(true);
            }
            PageCommand::SettingsSet { key, value } => {
                let changed = update_settings(|settings| {
                    settings.set(&key, value);
                });
                if !changed {
                    self.send_page_settings_to_current();
                }
            }
            PageCommand::ExtensionSet { id: ext_id, on } => {
                #[cfg(target_os = "macos")]
                if let Some((known, name)) = super::extensions::KNOWN
                    .iter()
                    .find(|(known, _)| *known == ext_id.as_str())
                {
                    if on {
                        self.confirm_extension(known, name);
                    } else {
                        super::extensions::turn_off(known);
                    }
                    self.send_page_settings_to_current();
                }
                #[cfg(not(target_os = "macos"))]
                let _ = (ext_id, on);
            }
            PageCommand::ApiConnectionSave {
                id: conn_id,
                name,
                base_url,
                model,
                key,
                clear_key,
            } => {
                self.handle_api_connection_save(id, conn_id, name, base_url, model, key, clear_key);
            }
            PageCommand::ApiConnectionDelete { id: conn_id } => {
                let old = settings_snapshot().api_connection(&conn_id).cloned();
                let removed = update_settings(|settings| {
                    settings.remove_api_connection(&conn_id);
                });
                if let Some(conn) = old.filter(|_| removed) {
                    let _ = api_key_worker().send(ApiKeyJob::Delete(conn));
                } else {
                    self.send_page_settings_to_current();
                }
            }
            PageCommand::ChooseDownloadDir => self.choose_download_dir(),
            PageCommand::SitesGet => self.request_sites(),
            PageCommand::SiteDelete { site } => self.delete_site(&site),
            PageCommand::ClearData { what, period } => {
                use super::pages_ipc::{ClearPeriod, ClearWhat};
                let invalid = what.is_empty()
                    || what.iter().any(|w| matches!(w, ClearWhat::Unknown))
                    || matches!(period, ClearPeriod::Unknown);
                if invalid {
                    self.send_page_event_to(id, &PageEvent::DataCleared { ok: false });
                    return;
                }
                let now = now_epoch_ms();
                let since = match period {
                    ClearPeriod::Hour => Some(now - 3_600_000),
                    ClearPeriod::Day => Some(now - 86_400_000),
                    ClearPeriod::Week => Some(now - 7 * 86_400_000),
                    ClearPeriod::Month => Some(now - 30 * 86_400_000),
                    ClearPeriod::All | ClearPeriod::Unknown => None,
                };
                let mut history = false;
                let mut cookies = false;
                let mut cache = false;
                for item in &what {
                    match item {
                        ClearWhat::History => history = true,
                        ClearWhat::Cookies => cookies = true,
                        ClearWhat::Cache => cache = true,
                        ClearWhat::Unknown => {}
                    }
                }
                if history {
                    super::library::shared().clear_history(since);
                }
                if cookies || cache {
                    #[cfg(windows)]
                    {
                        use wry::WebViewExtWindows;
                        let (window_id, wv) = {
                            let state = self.0.lock().unwrap();
                            let wv = state
                                .pages
                                .get(&id)
                                .and_then(|p| p.view.as_ref())
                                .or(state.chrome.as_ref())
                                .map(|v| v.webview());
                            (state.window_id.clone(), wv)
                        };
                        super::windows::clear_site_data(
                            wv,
                            cookies,
                            cache,
                            since,
                            now,
                            move |ok| {
                                push_site_result(SiteDataResult::Cleared {
                                    window_id: window_id.clone(),
                                    ok,
                                });
                            },
                        );
                    }
                    #[cfg(not(windows))]
                    {
                        let window_id = self.0.lock().unwrap().window_id.clone();
                        clear_site_data(window_id, cookies, cache, since);
                    }
                } else {
                    self.send_page_event_to(id, &PageEvent::DataCleared { ok: true });
                    self.notify_history_changed();
                    self.request_sites();
                }
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn confirm_extension(&self, id: &'static str, name: &str) {
        let window = self.0.lock().unwrap().window.clone();
        let Some(window) = window else { return };
        let name = [("name", name)];
        sheet(
            &window,
            &trf("Turn on {name}?", &name),
            &trf(
                "{name} will be downloaded from the Chrome Web Store. It can read and change the pages you visit, like in Chrome. It does not work in private windows or in the agent's own tabs, and the agent cannot see it. Reload pages that are already open.",
                &name,
            ),
            &[tr("Turn on"), tr("Cancel")],
            move |yes| {
                if yes {
                    super::extensions::turn_on(id);
                }
            },
        );
    }

    fn request_sites(&self) {
        let window_id = self.0.lock().unwrap().window_id.clone();
        fetch_site_records(window_id);
    }

    fn delete_site(&self, site: &str) {
        let window_id = self.0.lock().unwrap().window_id.clone();
        delete_site_record(window_id, site.to_string());
    }

    fn choose_download_dir(&self) {
        #[cfg(windows)]
        {
            use tao::platform::windows::WindowExtWindows;
            let hwnd = self.0.lock().unwrap().window.as_ref().map(|w| w.hwnd());
            if let Some(hwnd) = hwnd {
                let initial = super::downloads::effective_download_folder();
                super::windows::queue_folder_picker(hwnd, initial);
            }
        }
        #[cfg(target_os = "macos")]
        {
            use block2::RcBlock;
            use objc2_app_kit::{NSModalResponseOK, NSOpenPanel, NSWindow};
            use tao::platform::macos::WindowExtMacOS;
            let window = self.0.lock().unwrap().window.clone();
            let Some(window) = window else { return };
            let ns_ptr = window.ns_window() as *const NSWindow;
            if ns_ptr.is_null() {
                return;
            }
            let ns_window: &NSWindow = unsafe { &*ns_ptr };
            let Some(mtm) = objc2::MainThreadMarker::new() else {
                return;
            };
            let panel = NSOpenPanel::openPanel(mtm);
            panel.setCanChooseDirectories(true);
            panel.setCanChooseFiles(false);
            panel.setAllowsMultipleSelection(false);
            panel.setCanCreateDirectories(true);
            let panel_keep = panel.clone();
            let handler = RcBlock::new(move |response: objc2_app_kit::NSModalResponse| {
                if response != NSModalResponseOK {
                    return;
                }
                let Some(url) = panel_keep.URL() else { return };
                let Some(path) = url.path() else { return };
                let path = path.to_string();
                let changed = update_settings(|s| {
                    s.set("download_dir", serde_json::json!(path));
                });
                if !changed {
                    for w in all_windows() {
                        if w.lume_page_id().is_some() {
                            w.send_page_settings_to_current();
                        }
                    }
                }
            });
            panel.beginSheetModalForWindow_completionHandler(ns_window, &handler);
        }
    }

    /// The page's own side menu changes only the address after the `#`.
    fn follow_page_section(&self, id: TabId) {
        #[cfg(target_os = "macos")]
        let live = {
            use wry::WebViewExtMacOS;
            let wv = {
                let state = self.0.lock().unwrap();
                state
                    .pages
                    .get(&id)
                    .and_then(|p| p.view.as_ref())
                    .map(|v| v.webview())
            };
            wv.and_then(|wv| wkwebview_url(&wv))
                .and_then(|u| Section::from_key(u.split_once('#')?.1))
        };
        #[cfg(windows)]
        let live = {
            use wry::WebViewExtWindows;
            let wv = {
                let state = self.0.lock().unwrap();
                state
                    .pages
                    .get(&id)
                    .and_then(|p| p.view.as_ref())
                    .map(|v| v.webview())
            };
            wv.and_then(|wv| super::windows::webview_url(&wv))
                .and_then(|u| Section::from_key(u.split_once('#')?.1))
        };
        let changed = {
            let mut state = self.0.lock().unwrap();
            #[cfg(not(any(target_os = "macos", windows)))]
            let live = state
                .pages
                .get(&id)
                .and_then(|p| p.view.as_ref())
                .and_then(|v| v.url().ok())
                .and_then(|u| Section::from_key(u.split_once('#')?.1));
            match (live, state.lume_page) {
                (Some(live), Some((tab, shown))) if tab == id && live != shown => {
                    state.lume_page = Some((id, live));
                    state.lume_anchor = None;
                    if let Some(tab) = state.model.get_mut(id) {
                        tab.title = section_title(live);
                    }
                    true
                }
                _ => false,
            }
        };
        if changed {
            self.emit_tabs();
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_api_connection_save(
        &self,
        tab_id: TabId,
        conn_id: Option<String>,
        name: String,
        base_url: String,
        model: String,
        key: Option<crate::acp::keychain::SecretKey>,
        clear_key: bool,
    ) {
        use super::settings::{
            ApiConnection, MAX_API_CONNECTIONS, new_api_connection_id, validate_api_base_url,
        };
        let fail = |msg: &str| {
            self.send_page_event_to(
                tab_id,
                &PageEvent::ApiConnectionResult {
                    ok: false,
                    error: Some(tr(msg).into()),
                    origin_changed: false,
                    key_cleared: false,
                },
            );
        };
        let trimmed_name = name.trim();
        if trimmed_name.is_empty()
            || trimmed_name.chars().count() > 200
            || trimmed_name.chars().any(|c| c.is_control())
        {
            fail("Enter a name.");
            return;
        }
        if validate_api_base_url(&base_url).is_none() {
            fail("Enter an https:// address (or http:// for localhost).");
            return;
        }
        let trimmed_model = model.trim();
        if trimmed_model.chars().count() > 200 || trimmed_model.chars().any(|c| c.is_control()) {
            fail("Enter a valid model name.");
            return;
        }
        let clean_key = match key {
            None => None,
            Some(secret) => {
                let trimmed = secret.expose().trim();
                if trimmed.is_empty() {
                    None
                } else if trimmed.chars().any(|c| c.is_control()) {
                    fail("Key contains invalid characters.");
                    return;
                } else {
                    Some(crate::acp::keychain::SecretKey::new(trimmed.to_string()))
                }
            }
        };
        let snapshot = settings_snapshot();
        let (is_edit, target_id, old) = match conn_id {
            None => {
                if snapshot.api_connections.len() >= MAX_API_CONNECTIONS {
                    fail("You can add at most 20 connections.");
                    return;
                }
                (false, new_api_connection_id(), None)
            }
            Some(existing_id) => {
                let Some(old) = snapshot.api_connection(&existing_id) else {
                    fail("Connection no longer exists.");
                    self.send_page_settings_to_current();
                    return;
                };
                (true, existing_id, Some(old.clone()))
            }
        };
        let Some(conn) =
            ApiConnection::validate(&target_id, trimmed_name, &base_url, trimmed_model)
        else {
            fail("Check the connection details.");
            return;
        };
        let old_account = old
            .map(|c| c.key_account())
            .filter(|account| *account != conn.key_account());
        let window_id = self.0.lock().unwrap().window_id.clone();
        let _ = api_key_worker().send(ApiKeyJob::Save {
            window_id,
            tab_id,
            is_edit,
            conn,
            old_account,
            new_key: clean_key,
            clear_key,
        });
    }

    fn poll_lume_page(&self) {
        let agents_changed = agents_updated();
        let key_results = take_api_key_results();
        for res in key_results {
            match res {
                ApiKeyResult::StatusUpdated => {
                    for win in all_windows() {
                        win.send_page_settings_to_current();
                    }
                }
                ApiKeyResult::Saved {
                    window_id,
                    tab_id,
                    is_edit,
                    conn,
                    origin_changed,
                    key_cleared,
                } => {
                    let conn_id = conn.id.clone();
                    let saved = conn.clone();
                    let changed = update_settings(|settings| {
                        if is_edit {
                            let _ = settings.update_api_connection(conn);
                        } else {
                            let _ = settings.add_api_connection(conn);
                        }
                    });
                    if settings_snapshot().api_connection(&conn_id).is_none() {
                        // Removed while the key was being saved.
                        let _ = api_key_worker().send(ApiKeyJob::Delete(saved));
                    }
                    if !changed {
                        for win in all_windows() {
                            let idle_client = {
                                let mut state = win.0.lock().unwrap();
                                state.models.remove(&conn_id);
                                if !state.connection.has_messages
                                    && !state.acp_runs.running()
                                    && state
                                        .acp_client_agent
                                        .as_ref()
                                        .is_some_and(|(id, _)| id == &conn_id)
                                {
                                    state.acp_client_agent = None;
                                    state.last_failed_prompt = None;
                                    state.acp_client.take()
                                } else {
                                    None
                                }
                            };
                            if let Some(client) = idle_client {
                                client.shutdown();
                                drop(client);
                            }
                            win.emit_models();
                            win.send_page_settings_to_current();
                        }
                    }
                    for win in all_windows() {
                        if win.0.lock().unwrap().window_id == window_id {
                            win.send_page_event_to(
                                tab_id,
                                &PageEvent::ApiConnectionResult {
                                    ok: true,
                                    error: None,
                                    origin_changed,
                                    key_cleared,
                                },
                            );
                        }
                    }
                }
                ApiKeyResult::SaveFailed {
                    window_id,
                    tab_id,
                    error,
                } => {
                    for win in all_windows() {
                        if win.0.lock().unwrap().window_id == window_id {
                            win.send_page_event_to(
                                tab_id,
                                &PageEvent::ApiConnectionResult {
                                    ok: false,
                                    error: Some(error.clone()),
                                    origin_changed: false,
                                    key_cleared: false,
                                },
                            );
                        }
                    }
                }
            }
        }
        let window_id = self.0.lock().unwrap().window_id.clone();
        let results = take_site_results(&window_id);
        let open = self.0.lock().unwrap().lume_open.take();
        if let Some((id, url)) = open
            && self.lume_page_id() == Some(id)
        {
            self.load_into(id, url, false);
        }
        if agents_changed {
            for win in all_windows() {
                win.send_page_settings_to_current();
            }
        }
        let Some(id) = self.lume_page_id() else {
            return;
        };
        for result in results {
            match result {
                SiteDataResult::Sites { items, .. } => {
                    self.send_page_event_to(id, &PageEvent::Sites { items });
                }
                SiteDataResult::Cleared { ok, .. } => {
                    self.send_page_event_to(id, &PageEvent::DataCleared { ok });
                    self.notify_history_changed();
                    self.request_sites();
                }
                SiteDataResult::Refresh { .. } => self.request_sites(),
            }
        }
        let active = self.active_id() == Some(id);
        if active {
            self.follow_page_section(id);
        }
        let section = {
            let state = self.0.lock().unwrap();
            state
                .lume_page
                .and_then(|(tab, sec)| (tab == id).then_some(sec))
        };
        if active && section == Some(Section::Settings) {
            let extensions = extension_items();
            let ext_changed = {
                let mut state = self.0.lock().unwrap();
                if state.lume_page.map(|(tab, _)| tab) != Some(id) {
                    return;
                }
                if state.lume_ext_sent.as_ref() == Some(&extensions) {
                    false
                } else {
                    state.lume_ext_sent = Some(extensions);
                    true
                }
            };
            if ext_changed {
                self.send_page_settings_to_current();
            }
        }
        if active && section == Some(Section::Downloads) {
            let now_ver = super::library::shared().downloads_version();
            let poll = {
                let state = self.0.lock().unwrap();
                #[cfg(any(target_os = "macos", windows))]
                let now_running = state.downloads_sent.map_or(0, |s| s.running);
                #[cfg(not(any(target_os = "macos", windows)))]
                let now_running = 0;
                should_poll_page_downloads(
                    state.lume_downloads_shown,
                    state.lume_downloads_running,
                    now_running,
                    state.lume_downloads_ver,
                    now_ver,
                    state.lume_downloads_at,
                )
            };
            if let Some(force) = poll {
                self.send_page_downloads_event(force);
            }
        } else {
            self.0.lock().unwrap().lume_downloads_shown = false;
        }
    }

    /// Store a newly built page webview and watch its HTML/video fullscreen state.
    fn attach_page_view(&self, id: TabId, view: WebView) {
        #[cfg(target_os = "macos")]
        let observer = {
            use wry::WebViewExtMacOS;
            FullscreenObserver::new(
                objc2::rc::Retained::into_super(view.webview()),
                id,
                self.clone(),
            )
        };
        let mut state = self.0.lock().unwrap();
        let old = state.pages.get_mut(&id).and_then(|page| {
            #[cfg(target_os = "macos")]
            {
                page.fullscreen_observer = observer;
            }
            page.html_fullscreen = false;
            page.view.replace(view)
        });
        // Dropping a webview can call back into this window.
        drop(state);
        drop(old);
    }

    #[cfg(target_os = "macos")]
    fn on_page_fullscreen_changed(&self, id: TabId, fs_state: objc2_web_kit::WKFullscreenState) {
        use objc2_web_kit::WKFullscreenState;
        use tao::platform::macos::WindowExtMacOS;

        let in_fs = matches!(
            fs_state,
            WKFullscreenState::EnteringFullscreen | WKFullscreenState::InFullscreen
        );
        let exited = fs_state == WKFullscreenState::NotInFullscreen;
        let (size, panel_open, panel_width, layout, bookmarks_bar, window) = {
            let mut state = self.0.lock().unwrap();
            if let Some(page) = state.pages.get_mut(&id) {
                page.html_fullscreen = in_fs;
            }
            (
                state.size,
                state.panel_open,
                state.panel_width,
                state.effective_layout(),
                state.bookmarks_bar,
                state.window.clone(),
            )
        };
        let main_ns_ptr = window
            .as_ref()
            .map(|w| w.ns_window() as *const objc2_app_kit::NSWindow);
        let same_window = |wv: &objc2_web_kit::WKWebView| {
            main_ns_ptr.is_some_and(|ptr| {
                !ptr.is_null() && wv.window().is_some_and(|w| std::ptr::addr_eq(&*w, ptr))
            })
        };
        if in_fs {
            let mut in_main = false;
            self.with_cloned_wkwebview(id, |wv| {
                set_webview_corner_radius(wv, 0.0);
                in_main = same_window(wv);
            });
            if in_main {
                self.with_page(id, |view| {
                    let _ = view.set_bounds(full_bounds(size));
                });
            }
        } else if exited {
            self.with_cloned_wkwebview(id, |wv| {
                set_webview_corner_radius(wv, CARD_RADIUS);
            });
            self.with_page(id, |view| {
                let _ = view.set_bounds(page_bounds_for(
                    size,
                    panel_open,
                    panel_width,
                    layout,
                    bookmarks_bar,
                ));
            });
            self.order_panel();
            self.restack_agent_tabs();
        }
    }

    #[cfg(windows)]
    fn poll_windows_fullscreen(&self) {
        use wry::WebViewExtWindows;
        let Some(window_id) = self.0.lock().unwrap().window.as_ref().map(|w| w.id()) else {
            return;
        };
        let events = super::windows::take_fullscreen_events(window_id);
        for (id, in_fs) in events {
            let (window, size, already_win_fs, target_view) = {
                let mut state = self.0.lock().unwrap();
                let Some(page) = state.pages.get_mut(&id) else {
                    continue;
                };
                if page.html_fullscreen == in_fs {
                    continue;
                }
                page.html_fullscreen = in_fs;
                let view = page.view.as_ref().map(|v| (v.hwnd(), v.controller()));
                (
                    state.window.clone(),
                    state.size,
                    state.html_fullscreen_entered_window,
                    view,
                )
            };
            if in_fs {
                if let Some(window) = &window
                    && window.fullscreen().is_none()
                {
                    self.0.lock().unwrap().html_fullscreen_entered_window = true;
                    window.set_fullscreen(Some(tao::window::Fullscreen::Borderless(None)));
                }
                let fs_size = window.as_ref().map(|w| w.inner_size()).unwrap_or(size);
                if let Some((hwnd, ctrl)) = target_view {
                    let full = Rect {
                        position: tao::dpi::PhysicalPosition::new(0, 0).into(),
                        size: fs_size.into(),
                    };
                    super::windows::set_controller_bounds(hwnd, &ctrl, full);
                }
                self.order_panel();
            } else {
                if already_win_fs && let Some(window) = &window {
                    self.0.lock().unwrap().html_fullscreen_entered_window = false;
                    window.set_fullscreen(None);
                }
                self.relayout();
                self.order_panel();
            }
        }
    }

    fn toggle_tab_layout(&self) {
        let (kind, next) = {
            let state = self.0.lock().unwrap();
            let next = match state.effective_layout() {
                TabLayout::Top => TabLayout::Side,
                TabLayout::Side => TabLayout::Top,
            };
            (state.kind, next)
        };
        if kind == WindowKind::Private {
            // A private window never stores the layout choice.
            self.apply_layout_state(next == TabLayout::Side);
        } else {
            update_settings(|s| s.tabs_side = next == TabLayout::Side);
        }
    }

    fn relayout(&self) -> TabLayout {
        #[cfg(target_os = "macos")]
        let effective = {
            use wry::WebViewExtMacOS;
            let (layout, chrome, chrome_rect, pages, page_rect, panel, panel_rect) = {
                let state = self.0.lock().unwrap();
                let layout = state.effective_layout();
                let chrome_rect = if state.chrome_expanded() {
                    full_bounds(state.size)
                } else {
                    chrome_bounds(state.size, layout, state.bookmarks_bar)
                };
                let page_rect = page_bounds_for(
                    state.size,
                    state.panel_open,
                    state.panel_width,
                    layout,
                    state.bookmarks_bar,
                );
                let panel_rect = state.panel_rect();
                let chrome = state.chrome.as_ref().map(|v| v.webview());
                let pages = state
                    .pages
                    .values()
                    .filter(|p| !p.html_fullscreen)
                    .filter_map(|p| p.view.as_ref().map(|v| v.webview()))
                    .collect::<Vec<_>>();
                let panel = state.panel.as_ref().map(|v| v.webview());
                (
                    layout,
                    chrome,
                    chrome_rect,
                    pages,
                    page_rect,
                    panel,
                    panel_rect,
                )
            };
            if let Some(chrome) = chrome {
                set_wkwebview_bounds(&chrome, chrome_rect);
            }
            for page in pages {
                set_wkwebview_bounds(&page, page_rect);
            }
            if let Some(panel) = panel {
                set_wkwebview_bounds(&panel, panel_rect);
            }
            layout
        };
        #[cfg(windows)]
        let effective = {
            use wry::WebViewExtWindows;
            let (layout, chrome, chrome_rect, pages, page_rect, panel, panel_rect) = {
                let state = self.0.lock().unwrap();
                let (chrome_rect, page_rect, panel_rect, layout) = state.windows_rects();
                let chrome = state.chrome.as_ref().map(|v| (v.hwnd(), v.controller()));
                let pages = state
                    .pages
                    .values()
                    .filter(|p| !p.html_fullscreen)
                    .filter_map(|p| p.view.as_ref().map(|v| (v.hwnd(), v.controller())))
                    .collect::<Vec<_>>();
                let panel = state.panel.as_ref().map(|v| (v.hwnd(), v.controller()));
                (
                    layout,
                    chrome,
                    chrome_rect,
                    pages,
                    page_rect,
                    panel,
                    panel_rect,
                )
            };
            if let Some((hwnd, ctrl)) = chrome {
                super::windows::set_controller_bounds(hwnd, &ctrl, chrome_rect);
            }
            for (hwnd, ctrl) in pages {
                super::windows::set_controller_bounds(hwnd, &ctrl, page_rect);
            }
            if let Some((hwnd, ctrl)) = panel {
                super::windows::set_controller_bounds(hwnd, &ctrl, panel_rect);
            }
            layout
        };
        #[cfg(not(any(target_os = "macos", windows)))]
        let effective = {
            let state = self.0.lock().unwrap();
            let layout = state.effective_layout();
            if let Some(chrome) = &state.chrome {
                let bounds = if state.chrome_expanded() {
                    full_bounds(state.size)
                } else {
                    chrome_bounds(state.size, layout, state.bookmarks_bar)
                };
                let _ = chrome.set_bounds(bounds);
            }
            let bounds = page_bounds_for(
                state.size,
                state.panel_open,
                state.panel_width,
                layout,
                state.bookmarks_bar,
            );
            for page in state.pages.values() {
                if !page.html_fullscreen
                    && let Some(view) = &page.view
                {
                    let _ = view.set_bounds(bounds);
                }
            }
            if let Some(panel) = &state.panel {
                let _ = panel.set_bounds(state.panel_rect());
            }
            layout
        };
        self.restack_agent_tabs();
        effective
    }

    fn apply_layout_state(&self, side: bool) {
        {
            let mut state = self.0.lock().unwrap();
            state.tab_layout = if side {
                TabLayout::Side
            } else {
                TabLayout::Top
            };
        }
        let effective = self.relayout();
        self.emit(&ChromeEvent::LayoutChanged {
            side: effective == TabLayout::Side,
        });
    }

    fn apply_interface_look(&self, settings: &Settings) {
        #[cfg(target_os = "macos")]
        {
            use wry::WebViewExtMacOS;
            let (system_theme, kind) = {
                let state = self.0.lock().unwrap();
                (state.theme, state.kind)
            };
            let effective = effective_ui_theme(&settings.theme, system_theme);
            let frame = frame_color_for(kind, &settings.color_theme, effective);
            let content = if kind == WindowKind::Private {
                FRAME_PRIVATE
            } else {
                content_dominant(&settings.color_theme, effective)
            };
            let (window, chrome_wv, panel_wv, lume_wv) = {
                let state = self.0.lock().unwrap();
                let lume_wv = state
                    .lume_page
                    .and_then(|(id, _)| state.pages.get(&id))
                    .and_then(|p| p.view.as_ref())
                    .map(|v| v.webview());
                (
                    state.window.clone(),
                    state.chrome.as_ref().map(|v| v.webview()),
                    state.panel.as_ref().map(|v| v.webview()),
                    lume_wv,
                )
            };
            // The toolbar stays clear: the window behind it has the color.
            if let Some(wv) = &chrome_wv {
                apply_interface_appearance(wv, &settings.theme);
            }
            if let Some(wv) = &panel_wv {
                apply_interface_appearance(wv, &settings.theme);
                set_webview_background(wv, content);
            }
            if let Some(wv) = &lume_wv {
                apply_interface_appearance(wv, &settings.theme);
                set_webview_background(wv, content);
            }
            if let Some(window) = window {
                apply_native_window_bg(&window, frame);
            }
        }
        #[cfg(windows)]
        {
            use tao::platform::windows::WindowExtWindows;
            use wry::WebViewExtWindows;
            let (system_theme, kind) = {
                let state = self.0.lock().unwrap();
                (state.theme, state.kind)
            };
            let effective = effective_ui_theme(&settings.theme, system_theme);
            let frame = frame_color_for(kind, &settings.color_theme, effective);
            let content = if kind == WindowKind::Private {
                FRAME_PRIVATE
            } else {
                content_dominant(&settings.color_theme, effective)
            };
            let dark_titlebar =
                kind == WindowKind::Private || effective == tao::window::Theme::Dark;
            let (window, chrome, panel, lume) = {
                let state = self.0.lock().unwrap();
                let lume = state
                    .lume_page
                    .and_then(|(id, _)| state.pages.get(&id))
                    .and_then(|p| p.view.as_ref())
                    .map(|v| (v.webview(), v.controller()));
                (
                    state.window.clone(),
                    state.chrome.as_ref().map(|v| (v.webview(), v.controller())),
                    state.panel.as_ref().map(|v| (v.webview(), v.controller())),
                    lume,
                )
            };
            if let Some((wv, ctrl)) = &chrome {
                super::windows::apply_interface_appearance(wv, &settings.theme);
                super::windows::set_webview_background(ctrl, (0, 0, 0, 0));
            }
            if let Some((wv, ctrl)) = &panel {
                super::windows::apply_interface_appearance(wv, &settings.theme);
                super::windows::set_webview_background(ctrl, content);
            }
            if let Some((wv, ctrl)) = &lume {
                super::windows::apply_interface_appearance(wv, &settings.theme);
                super::windows::set_webview_background(ctrl, content);
            }
            if let Some(window) = window {
                apply_native_window_bg(&window, frame);
                super::windows::apply_titlebar_dark_mode(window.hwnd(), dark_titlebar);
            }
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            let (system_theme, kind) = {
                let state = self.0.lock().unwrap();
                (state.theme, state.kind)
            };
            let effective = effective_ui_theme(&settings.theme, system_theme);
            let frame = frame_color_for(kind, &settings.color_theme, effective);
            let state = self.0.lock().unwrap();
            if let Some(chrome) = &state.chrome {
                let _ = chrome.set_background_color((0, 0, 0, 0));
            }
            if let Some(panel) = &state.panel {
                let _ = panel.set_background_color(frame);
            }
        }
    }

    fn emit_chrome_appearance(&self, settings: &Settings) {
        self.emit(&ChromeEvent::Appearance {
            color_theme: settings.color_theme.clone(),
            wallpaper: settings.wallpaper.clone(),
        });
    }

    fn emit_panel_appearance(&self, settings: &Settings) {
        self.emit_panel(&super::panel_ipc::PanelEvent::Appearance {
            color_theme: settings.color_theme.clone(),
            wallpaper: settings.wallpaper.clone(),
        });
    }

    fn emit_page_appearance(&self, settings: &Settings) {
        if let Some(id) = self.lume_page_id() {
            self.send_page_event_to(
                id,
                &PageEvent::Appearance {
                    color_theme: settings.color_theme.clone(),
                    wallpaper: settings.wallpaper.clone(),
                },
            );
        }
    }

    fn send_all_appearance(&self, settings: &Settings) {
        self.emit_chrome_appearance(settings);
        self.emit_panel_appearance(settings);
        self.emit_page_appearance(settings);
    }

    fn on_agent_setting_changed(&self, agent: &str) {
        let (changed, client) = {
            let mut state = self.0.lock().unwrap();
            if state.acp_runs.running() {
                (false, None)
            } else if state.connection.agent_setting_changed(agent) {
                state.acp_client_agent = None;
                state.last_failed_prompt = None;
                (true, state.acp_client.take())
            } else {
                (false, None)
            }
        };
        if let Some(client) = client {
            client.shutdown();
            drop(client);
        }
        if changed {
            self.emit_agent_list();
        }
    }

    fn on_api_connections_changed(
        &self,
        old: &[super::settings::ApiConnection],
        new: &[super::settings::ApiConnection],
    ) {
        let mut invalidated: Vec<String> = Vec::new();
        for prev in old {
            match new.iter().find(|c| c.id == prev.id) {
                None => invalidated.push(prev.id.clone()),
                Some(cur) if cur.base_url != prev.base_url || cur.model != prev.model => {
                    invalidated.push(prev.id.clone());
                }
                Some(_) => {}
            }
        }
        let (idle_client, at_home) = {
            let mut state = self.0.lock().unwrap();
            for id in &invalidated {
                state.models.remove(id);
                state.picked_models.remove(id);
                if let Some(chats) = &state.chats {
                    chats.delete_model(id.clone());
                }
            }
            // Changes apply to the next new conversation; an open conversation
            // keeps its process. Only an idle model-listing client (no messages)
            // for an invalidated connection is dropped.
            let idle_client = if !state.connection.has_messages
                && !state.acp_runs.running()
                && state
                    .acp_client_agent
                    .as_ref()
                    .is_some_and(|(id, _)| invalidated.contains(id))
            {
                state.acp_client_agent = None;
                state.last_failed_prompt = None;
                state.acp_client.take()
            } else {
                None
            };
            (idle_client, state.home.is_some())
        };
        if let Some(client) = idle_client {
            client.shutdown();
            drop(client);
        }
        let active = self.0.lock().unwrap().connection.active_id.clone();
        if invalidated.contains(&active) && !new.iter().any(|c| c.id == active) {
            // Its connection is gone: never go on with another agent unseen.
            self.new_conversation();
            return;
        }
        self.emit_agent_list();
        if at_home {
            self.emit_chats();
        }
    }

    fn apply_settings(
        &self,
        old: &Settings,
        new: &Settings,
        changes: SettingsChanges,
        bookmarks_bar: Option<&(bool, Vec<BookmarkBarItem>)>,
    ) {
        if changes.layout {
            self.apply_layout_state(new.tabs_side);
        }
        if let Some((visible, items)) = bookmarks_bar {
            self.sync_bookmarks_bar(*visible, items);
        }
        if changes.bookmarks_side_open {
            self.0.lock().unwrap().bookmarks_side_open = new.bookmarks_side_open;
            self.emit(&ChromeEvent::BookmarksSideOpen {
                open: new.bookmarks_side_open,
            });
        }
        if changes.theme || old.color_theme != new.color_theme {
            self.apply_interface_look(new);
        }
        if old.color_theme != new.color_theme || old.wallpaper != new.wallpaper {
            self.send_all_appearance(new);
        }
        if changes.agent {
            self.on_agent_setting_changed(&new.agent);
        }
        if changes.api_connections {
            self.on_api_connections_changed(&old.api_connections, &new.api_connections);
        }
        if changes.ads {
            #[cfg(target_os = "macos")]
            self.emit_blocker_state();
        }
        if self.lume_page_id().is_some() {
            self.send_page_settings_to_current();
        }
    }

    fn apply_theme(&self, theme: tao::window::Theme) {
        {
            let mut state = self.0.lock().unwrap();
            state.theme = theme;
        }
        let settings = settings_snapshot();
        if settings.theme == "system" {
            self.apply_interface_look(&settings);
        }
    }

    fn sync_window_fullscreen(&self) {
        let window = self.0.lock().unwrap().window.clone();
        let Some(window) = window else { return };
        let fullscreen = is_window_fullscreen(&window);
        let changed = {
            let mut state = self.0.lock().unwrap();
            if state.window_fullscreen == fullscreen {
                false
            } else {
                state.window_fullscreen = fullscreen;
                true
            }
        };
        if changed {
            self.emit(&ChromeEvent::WindowFullscreenChanged { fullscreen });
        }
    }

    #[cfg(target_os = "macos")]
    fn record_mouse_down(&self, event: &objc2_app_kit::NSEvent) {
        use tao::platform::macos::WindowExtMacOS;
        let mut state = self.0.lock().unwrap();
        let matches_window = state.window.as_ref().is_some_and(|w| {
            let ptr = w.ns_window() as *const objc2_app_kit::NSWindow;
            !ptr.is_null() && unsafe { &*ptr }.windowNumber() == event.windowNumber()
        });
        if matches_window {
            state.last_mouse_down =
                unsafe { objc2::rc::Retained::retain(std::ptr::from_ref(event).cast_mut()) };
        }
    }

    fn drag_window(&self) {
        #[cfg(target_os = "macos")]
        {
            use tao::platform::macos::WindowExtMacOS;
            if objc2_app_kit::NSEvent::pressedMouseButtons() & 1 == 0 {
                return;
            }
            let (window, event) = {
                let mut state = self.0.lock().unwrap();
                (state.window.clone(), state.last_mouse_down.take())
            };
            let Some(window) = window else { return };
            if is_window_fullscreen(&window) {
                return;
            }
            let ns_ptr = window.ns_window() as *const objc2_app_kit::NSWindow;
            if ns_ptr.is_null() {
                return;
            }
            let ns_window = unsafe { &*ns_ptr };
            if let Some(ev) = event
                && ev.windowNumber() == ns_window.windowNumber()
                && ev.clickCount() == 1
            {
                ns_window.performWindowDragWithEvent(&ev);
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            let window = self.0.lock().unwrap().window.clone();
            if let Some(window) = window {
                let _ = window.drag_window();
            }
        }
    }

    fn titlebar_double_click(&self) {
        let window = self.0.lock().unwrap().window.clone();
        let Some(window) = window else { return };
        if is_window_fullscreen(&window) {
            return;
        }
        #[cfg(target_os = "macos")]
        {
            use tao::platform::macos::WindowExtMacOS;
            let ns_ptr = window.ns_window() as *const objc2_app_kit::NSWindow;
            if !ns_ptr.is_null() {
                perform_titlebar_double_click(unsafe { &*ns_ptr });
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            window.set_maximized(!window.is_maximized());
        }
    }

    fn close_tab(&self, id: TabId) {
        let plan = {
            let state = self.0.lock().unwrap();
            plan_close_tab(&state.model, id)
        };
        match plan {
            ClosePlan::Ignore => {}
            ClosePlan::UnloadPin {
                open_new_tab,
                activate_first,
            } => {
                if open_new_tab {
                    let _ = self.spawn_user_tab(false, "");
                } else if let Some(next) = activate_first {
                    self.activate_tab(next);
                }
                self.unload_pinned_tab(id);
            }
            ClosePlan::Remove {
                open_new_tab,
                close_window_keep_pins,
            } => {
                if open_new_tab {
                    let _ = self.spawn_user_tab(false, "");
                }
                let (dropped, hub, was_active) = {
                    let mut state = self.0.lock().unwrap();
                    if state.model.get(id).is_none() {
                        return;
                    }
                    let was_active = state.model.active_id() == Some(id);
                    if state.lume_page.map(|(tab, _)| tab) == Some(id) {
                        state.lume_page = None;
                        state.lume_ext_sent = None;
                        state.lume_downloads_sig = None;
                        state.lume_downloads_at = None;
                        state.lume_downloads_shown = false;
                        state.lume_downloads_running = 0;
                        state.lume_downloads_ver = 0;
                    }
                    let dropped = state.pages.remove(&id);
                    let _ = state.model.close(id);
                    (dropped, state.bridge_hub.clone(), was_active)
                };
                drop(dropped);
                if let Some(hub) = hub {
                    hub.forget_gate_tab(id);
                }
                #[cfg(windows)]
                wake_loop();
                let should_close =
                    close_window_keep_pins || self.0.lock().unwrap().model.should_close_window();
                if should_close {
                    // Closing the last unpinned tab closes the window; pins remain saved.
                    self.0.lock().unwrap().close_requested = true;
                    self.mark_dirty();
                    return;
                }
                if was_active && let Some(next) = self.active_id() {
                    // The tab that takes over may be asleep; this wakes it.
                    self.activate_tab(next);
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
        }
    }

    /// Explicit close of a pinned tab: always unloads its webview, resets it
    /// to the pinned address/title/icon, and drops its approval grants.
    /// Caller must switch the active tab away from `id` first.
    fn unload_pinned_tab(&self, id: TabId) {
        let (dropped, hub) = {
            let mut state = self.0.lock().unwrap();
            if state.model.active_id() == Some(id) {
                return;
            }
            let Some(tab) = state.model.get_mut(id) else {
                return;
            };
            let Some(pin) = tab.pin.clone() else {
                return;
            };
            tab.mark_sleeping();
            tab.loading = false;
            tab.url = pin.url.clone();
            tab.title = if pin.title.is_empty() {
                pin_host(&pin.url)
            } else {
                pin.title
            };
            tab.favicon = pin.favicon;
            tab.secure = is_secure(&tab.url);
            tab.can_go_back = false;
            tab.can_go_forward = false;
            tab.scroll_y = 0.0;
            let dropped = state.pages.get_mut(&id).map(|page| {
                #[cfg(target_os = "macos")]
                let observer = page.fullscreen_observer.take();
                #[cfg(not(target_os = "macos"))]
                let observer = ();
                page.html_fullscreen = false;
                let view = page.view.take();
                page.committed = false;
                page.load_started = None;
                page.last_probe_at = None;
                page.restore_scroll = None;
                page.failed_url = None;
                page.showing_error = false;
                (observer, view)
            });
            (dropped, state.bridge_hub.clone())
        };
        drop(dropped);
        if let Some(hub) = hub {
            hub.forget_gate_tab(id);
        }
        self.sync_visibility();
        self.emit_tabs();
        self.emit_active();
        self.mark_dirty();
    }

    fn pin_tab(&self, id: TabId, to_index: Option<usize>) -> bool {
        let ok = {
            let mut state = self.0.lock().unwrap();
            if !can_pin_in_window(state.kind, state.writer_tx.is_some()) {
                return false;
            }
            if !state.model.pin(id) {
                return false;
            }
            if let Some(idx) = to_index {
                state.model.move_tab(id, idx);
            }
            true
        };
        if ok {
            self.emit_tabs();
            self.mark_dirty();
        }
        ok
    }

    fn unpin_tab(&self, id: TabId, to_index: Option<usize>) -> bool {
        let ok = {
            let mut state = self.0.lock().unwrap();
            if !can_pin_in_window(state.kind, state.writer_tx.is_some()) {
                return false;
            }
            if !state.model.unpin(id) {
                return false;
            }
            if let Some(idx) = to_index {
                state.model.move_tab(id, idx);
            }
            true
        };
        if ok {
            self.emit_tabs();
            self.mark_dirty();
        }
        ok
    }

    fn toggle_pin_active(&self) {
        let target = {
            let state = self.0.lock().unwrap();
            state.model.active_tab().map(|t| (t.id, t.pin.is_some()))
        };
        if let Some((id, is_pinned)) = target {
            if is_pinned {
                self.unpin_tab(id, None);
            } else {
                self.pin_tab(id, None);
            }
        }
    }

    fn return_to_pin(&self, id: TabId) {
        let info = {
            let state = self.0.lock().unwrap();
            state.model.get(id).and_then(|t| {
                let pin = t.pin.as_ref()?;
                is_http_url(&pin.url).then(|| (pin.clone(), t.sleeping))
            })
        };
        let Some((pin, sleeping)) = info else {
            return;
        };
        self.close_suggestions();
        if sleeping {
            {
                let mut state = self.0.lock().unwrap();
                if let Some(tab) = state.model.get_mut(id) {
                    tab.url = pin.url.clone();
                    tab.title = if pin.title.is_empty() {
                        pin_host(&pin.url)
                    } else {
                        pin.title
                    };
                    tab.favicon = pin.favicon;
                    tab.secure = is_secure(&tab.url);
                    tab.scroll_y = 0.0;
                }
            }
            self.emit_tabs();
            self.mark_dirty();
            return;
        }
        {
            let mut state = self.0.lock().unwrap();
            if let Some(tab) = state.model.get_mut(id) {
                tab.scroll_y = 0.0;
            }
        }
        self.take_over(id);
        self.navigate_to(id, pin.url);
    }

    fn create_group_for_tab(&self, id: TabId) -> Option<GroupId> {
        let gid = {
            let mut state = self.0.lock().unwrap();
            let color = state.model.next_group_color();
            state.model.group_tab(id, tr("Group"), color)?
        };
        self.emit_tabs();
        self.mark_dirty();
        self.emit(&ChromeEvent::StartRenameGroup { group_id: gid.0 });
        Some(gid)
    }

    fn move_tab_to_group(&self, id: TabId, group: GroupId) -> bool {
        let ok = self.0.lock().unwrap().model.move_to_group(id, group);
        if ok {
            self.emit_tabs();
            self.mark_dirty();
        }
        ok
    }

    fn ungroup_tab(&self, id: TabId) -> bool {
        let ok = self.0.lock().unwrap().model.ungroup_tab(id);
        if ok {
            self.emit_tabs();
            self.mark_dirty();
        }
        ok
    }

    fn rename_group(&self, group: GroupId, name: &str) -> bool {
        let ok = self
            .0
            .lock()
            .unwrap()
            .model
            .edit_group(group, Some(name), None, None);
        if ok {
            self.emit_tabs();
            self.mark_dirty();
        }
        ok
    }

    fn set_group_color(&self, group: GroupId, color: GroupColor) -> bool {
        let ok = self
            .0
            .lock()
            .unwrap()
            .model
            .edit_group(group, None, Some(color), None);
        if ok {
            self.emit_tabs();
            self.mark_dirty();
        }
        ok
    }

    fn toggle_group_collapsed(&self, group: GroupId) -> bool {
        enum Action {
            None,
            Changed,
            ActivateThenCollapsed(TabId),
        }
        let action = {
            let mut state = self.0.lock().unwrap();
            let Some(collapsed) = state
                .model
                .groups()
                .iter()
                .find(|g| g.id == group)
                .map(|g| g.collapsed)
            else {
                return false;
            };
            if collapsed {
                if state.model.edit_group(group, None, None, Some(false)) {
                    Action::Changed
                } else {
                    Action::None
                }
            } else {
                let active_in_group = state
                    .model
                    .active_tab()
                    .is_some_and(|t| t.group == Some(group));
                if active_in_group {
                    let Some(next) = state.model.nearest_visible_outside_group(group) else {
                        return false;
                    };
                    state.model.edit_group(group, None, None, Some(true));
                    Action::ActivateThenCollapsed(next)
                } else if state.model.edit_group(group, None, None, Some(true)) {
                    Action::Changed
                } else {
                    Action::None
                }
            }
        };
        match action {
            Action::None => false,
            Action::Changed => {
                self.emit_tabs();
                self.mark_dirty();
                true
            }
            Action::ActivateThenCollapsed(next) => {
                self.activate_tab(next);
                true
            }
        }
    }

    fn open_tab_in_group(&self, group: GroupId) -> Option<TabId> {
        self.close_suggestions();
        let (window, size, id) = {
            let mut state = self.0.lock().unwrap();
            let id = state.model.open_in_group(group)?;
            state.pages.insert(id, PageRuntime::default());
            (state.window.clone(), state.size, id)
        };
        let window = window?;
        match self.create_page(&window, size, id, None) {
            Ok(view) => {
                let _ = view.set_visible(true);
                self.attach_page_view(id, view);
            }
            Err(e) => self.log_create_error("failed to create group tab webview", e),
        }
        self.sync_visibility();
        self.emit(&ChromeEvent::TabActivated { tab_id: id.0 });
        self.emit_tabs();
        self.emit_active();
        self.focus_address_js();
        self.mark_dirty();
        Some(id)
    }

    fn dissolve_group(&self, group: GroupId) -> bool {
        let ok = self.0.lock().unwrap().model.dissolve_group(group);
        if ok {
            self.emit_tabs();
            self.mark_dirty();
        }
        ok
    }

    fn close_group(&self, group: GroupId) {
        let mut ids = {
            let state = self.0.lock().unwrap();
            let active = state.model.active_id();
            let mut ids = state.model.group_tabs(group);
            if let Some(pos) = active.and_then(|a| ids.iter().position(|id| *id == a)) {
                let last = ids.len() - 1;
                ids.swap(pos, last);
            }
            ids
        };
        for id in ids.drain(..) {
            if self.0.lock().unwrap().close_requested {
                break;
            }
            self.close_tab(id);
        }
    }

    fn handle_tab_menu_action(&self, action: TabMenuAction) {
        match action {
            TabMenuAction::Pin(id) => {
                self.pin_tab(TabId(id), None);
            }
            TabMenuAction::Unpin(id) => {
                self.unpin_tab(TabId(id), None);
            }
            TabMenuAction::ReturnToPin(id) => {
                self.return_to_pin(TabId(id));
            }
            TabMenuAction::NewGroup(id) => {
                let _ = self.create_group_for_tab(TabId(id));
            }
            TabMenuAction::MoveToGroup { tab_id, group_id } => {
                self.move_tab_to_group(TabId(tab_id), GroupId(group_id));
            }
            TabMenuAction::RemoveFromGroup(id) => {
                self.ungroup_tab(TabId(id));
            }
            TabMenuAction::CloseTab(id) => {
                self.close_tab(TabId(id));
            }
            TabMenuAction::RenameGroup(gid) => {
                let exists = self
                    .0
                    .lock()
                    .unwrap()
                    .model
                    .groups()
                    .iter()
                    .any(|g| g.id == GroupId(gid));
                if exists {
                    self.emit(&ChromeEvent::StartRenameGroup { group_id: gid });
                }
            }
            TabMenuAction::SetGroupColor { group_id, color } => {
                self.set_group_color(GroupId(group_id), color);
            }
            TabMenuAction::NewTabInGroup(gid) => {
                let _ = self.open_tab_in_group(GroupId(gid));
            }
            TabMenuAction::Ungroup(gid) => {
                self.dissolve_group(GroupId(gid));
            }
            TabMenuAction::CloseGroup(gid) => {
                self.close_group(GroupId(gid));
            }
        }
    }

    fn activate_tab(&self, id: TabId) {
        self.close_suggestions();
        // Focus loss: capture the outgoing tab's scroll position (D-14).
        if let Some(prev) = self.active_id().filter(|p| *p != id) {
            #[cfg(windows)]
            self.with_cloned_webview2(prev, |wv| {
                super::windows::eval_script(wv, SCROLL_JS);
            });
            #[cfg(not(windows))]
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
            #[cfg(windows)]
            self.with_cloned_controller2(id, |_, ctrl| {
                super::windows::set_controller_zoom(ctrl, zoom_factor(z));
            });
            #[cfg(not(windows))]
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

    #[cfg(not(windows))]
    fn with_page(&self, id: TabId, f: impl FnOnce(&WebView)) {
        let state = self.0.lock().unwrap();
        if let Some(page) = state.pages.get(&id)
            && let Some(view) = &page.view
        {
            f(view);
        }
    }

    /// Windows: clone the COM `ICoreWebView2` out of `State`, RELEASE the lock,
    /// then run `f`. WebView2 calls can pump messages and re-enter handlers that
    /// lock `State`.
    #[cfg(windows)]
    fn with_cloned_webview2(
        &self,
        id: TabId,
        f: impl FnOnce(&webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2),
    ) -> bool {
        use wry::WebViewExtWindows;
        let wv = {
            let state = self.0.lock().unwrap();
            state
                .pages
                .get(&id)
                .and_then(|p| p.view.as_ref())
                .map(|v| v.webview())
        };
        if let Some(wv) = wv {
            f(&wv);
            true
        } else {
            false
        }
    }

    /// Windows: clone `(HWND, ICoreWebView2Controller)` out of `State`, RELEASE
    /// the lock, then run `f`.
    #[cfg(windows)]
    fn with_cloned_controller2(
        &self,
        id: TabId,
        f: impl FnOnce(
            windows::Win32::Foundation::HWND,
            &webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Controller,
        ),
    ) -> bool {
        use wry::WebViewExtWindows;
        let pair = {
            let state = self.0.lock().unwrap();
            state
                .pages
                .get(&id)
                .and_then(|p| p.view.as_ref())
                .map(|v| (v.hwnd(), v.controller()))
        };
        if let Some((hwnd, ctrl)) = pair {
            f(hwnd, &ctrl);
            true
        } else {
            false
        }
    }

    /// macOS: clone the Retained WKWebView out of State, RELEASE the
    /// lock, then run `f`. WebKit delivery (trusted NSEvents,
    /// isolated-world evaluate) can synchronously re-enter wry
    /// handlers that lock State (alert, ipc, navigation): holding the
    /// lock across the call deadlocks. Returns whether a view existed.
    #[cfg(target_os = "macos")]
    fn with_cloned_wkwebview(&self, id: TabId, f: impl FnOnce(&objc2_web_kit::WKWebView)) -> bool {
        use wry::WebViewExtMacOS;
        let wv = {
            let state = self.0.lock().unwrap();
            state
                .pages
                .get(&id)
                .and_then(|p| p.view.as_ref())
                .map(|v| v.webview())
        };
        match wv {
            Some(wv) => {
                f(&wv);
                true
            }
            None => false,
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

    /// D-11: the user acted in an external agent's tab, so it is theirs
    /// from now on. Runs before the action lands: the bridge tab mirror
    /// must stop listing the tab before its URL or content can change.
    fn take_over(&self, id: TabId) {
        {
            let mut state = self.0.lock().unwrap();
            if !state.model.take_over(id) {
                return;
            }
            if let Some(page) = state.pages.get_mut(&id) {
                page.stacked = false;
                page.bridge_last = None;
            }
        }
        #[cfg(target_os = "macos")]
        self.with_cloned_wkwebview(id, |wv| set_occlusion_detection(wv, true));
        self.emit_tabs();
        self.mark_dirty();
    }

    /// The tab whose page webview is `view` or contains it.
    #[cfg(target_os = "macos")]
    fn tab_of_view(&self, view: objc2::rc::Retained<objc2_app_kit::NSView>) -> Option<TabId> {
        use wry::WebViewExtMacOS;
        let state = self.0.lock().unwrap();
        let mut next = Some(view);
        while let Some(view) = next {
            let hit = state.pages.iter().find(|(_, page)| {
                page.view
                    .as_ref()
                    .is_some_and(|v| std::ptr::addr_eq(&*v.webview(), &*view))
            });
            if let Some((id, _)) = hit {
                return Some(*id);
            }
            next = unsafe { view.superview() };
        }
        None
    }

    /// Handle one app-local NSEvent for this window (called from the single
    /// app-wide monitor). Never holds `State` across any AppKit/WebKit call
    /// and does no heap allocation on the hot path.
    #[cfg(target_os = "macos")]
    fn handle_app_input_event(
        &self,
        ev: &objc2_app_kit::NSEvent,
        window: &objc2_app_kit::NSWindow,
    ) {
        use objc2_app_kit::{NSEventModifierFlags, NSEventType, NSView};
        use wry::WebViewExtMacOS;

        let ev_type = ev.r#type();
        if ev_type == NSEventType::LeftMouseDown {
            self.record_mouse_down(ev);
        }
        if self.0.lock().unwrap().kind != WindowKind::Normal {
            return;
        }
        let is_key = ev_type == NSEventType::KeyDown;
        let view: Option<objc2::rc::Retained<NSView>> = if is_key {
            window
                .firstResponder()
                .and_then(|r| r.downcast::<NSView>().ok())
        } else {
            window.contentView().and_then(|content| {
                let parent = unsafe { content.superview() }?;
                content.hitTest(parent.convertPoint_fromView(ev.locationInWindow(), None))
            })
        };
        let Some(view) = view else { return };

        // Walk the superview chain outside any State lock into a fixed stack
        // buffer (zero heap allocation per event).
        let mut ptrs = [0usize; 32];
        let mut count = 0usize;
        let mut next = Some(view);
        while let Some(v) = next {
            if count < ptrs.len() {
                ptrs[count] = (&*v as *const NSView) as usize;
                count += 1;
            }
            next = unsafe { v.superview() };
        }

        // Single brief State lock: classify which surface the event hit,
        // stamp `user_last` on page hits, and snapshot hub/conversation.
        let (surface, tab_hit, hub, conversation) = {
            let mut state = self.0.lock().unwrap();
            let page_tab = state.pages.iter().find_map(|(id, page)| {
                let wv = page.view.as_ref()?;
                let addr = std::ptr::from_ref(&*wv.webview()) as usize;
                ptrs[..count].contains(&addr).then_some(*id)
            });
            let (surface, tab_hit) = if let Some(id) = page_tab {
                if let Some(page) = state.pages.get_mut(&id) {
                    page.user_last = Some(Instant::now());
                }
                if let Some(tab) = state.model.get(id) {
                    (
                        InputSurface::PageTab {
                            owner: tab.owner,
                            external_tab: tab.external,
                        },
                        Some((id, tab.owner, tab.external)),
                    )
                } else {
                    (InputSurface::MenuOrOther, None)
                }
            } else if state.chrome.as_ref().is_some_and(|c| {
                let addr = std::ptr::from_ref(&*c.webview()) as usize;
                ptrs[..count].contains(&addr)
            }) {
                (InputSurface::Chrome, None)
            } else if state.panel.as_ref().is_some_and(|p| {
                let addr = std::ptr::from_ref(&*p.webview()) as usize;
                ptrs[..count].contains(&addr)
            }) {
                (InputSurface::Panel, None)
            } else {
                (InputSurface::MenuOrOther, None)
            };
            (
                surface,
                tab_hit,
                state.bridge_hub.clone(),
                state.acp_client.as_ref().and_then(|c| c.conversation()),
            )
        };

        let input_kind = if is_key {
            let flags = ev.modifierFlags();
            let command_held = flags.contains(NSEventModifierFlags::Command);
            let shift = flags.contains(NSEventModifierFlags::Shift);
            let alt = flags.contains(NSEventModifierFlags::Option);
            if let Some((id, _, true)) = tab_hit {
                let key = ev
                    .charactersIgnoringModifiers()
                    .and_then(|s| s.to_string().chars().next());
                if super::shortcuts::key_acts_on_page(ev.keyCode(), key, command_held, shift, alt) {
                    self.take_over(id);
                }
            }
            UserInputKind::KeyDown { command_held }
        } else {
            if let Some((id, _, true)) = tab_hit {
                self.take_over(id);
            }
            UserInputKind::MouseDown
        };

        if let (Some(hub), Some(conv)) = (hub, conversation) {
            let turn_active = hub.active_turn(conv).is_some();
            let launched_owner_matches = matches!(
                tab_hit,
                Some((_, super::tabs::TabOwner::Agent(sess), false))
                    if hub.conversation_for(sess) == Some(conv)
            );
            if should_pause_on_user_input(surface, input_kind, turn_active, launched_owner_matches)
            {
                hub.pause_agent(conv);
            }
        }
    }

    /// Register this window with the single app-wide NSEvent monitor
    /// (installed once, removed never; S-09 + D-11).
    #[cfg(target_os = "macos")]
    fn register_for_input_monitor(&self, window: &Window) {
        use tao::platform::macos::WindowExtMacOS;
        let ptr = window.ns_window() as usize;
        if ptr == 0 {
            return;
        }
        INPUT_WINDOWS.with(|cell| {
            let mut list = cell.borrow_mut();
            list.retain(|(_, w)| w.strong_count() > 0);
            list.push((ptr, Arc::downgrade(&self.0)));
        });
        ensure_app_input_monitor();
    }

    fn navigate(&self, input: &str) {
        self.close_suggestions();
        let Some(id) = self.active_id() else { return };
        self.take_over(id);
        let engine = settings_snapshot().search_engine;
        let url = resolve_input_with(input, &engine);
        self.navigate_to(id, url);
    }

    fn navigate_to(&self, id: TabId, url: String) {
        self.load_into(id, url, false);
    }

    /// `from_cache`: wake path — reuse cached document and subresources so a
    /// slept tab paints without waiting on the network (busy links made it seconds).
    fn load_into(&self, id: TabId, url: String, from_cache: bool) {
        if self
            .0
            .lock()
            .unwrap()
            .model
            .get(id)
            .is_some_and(is_lume_tab)
        {
            self.replace_lume_tab(id, url);
            return;
        }
        let is_active = self.active_id() == Some(id);
        if !self.mark_loading(id, &url) {
            return;
        }
        #[cfg(windows)]
        {
            let _ = from_cache;
            self.with_cloned_webview2(id, |wv| {
                super::windows::webview_navigate(wv, &url);
            });
        }
        #[cfg(not(windows))]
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

    /// Tab, page and driver state for a load of `url` that starts now.
    /// False when the tab is gone.
    fn mark_loading(&self, id: TabId, url: &str) -> bool {
        let mut state = self.0.lock().unwrap();
        let Some(tab) = state.model.get_mut(id) else {
            return false;
        };
        tab.url = url.to_string();
        tab.secure = is_secure(url);
        tab.loading = true;
        tab.favicon = None;
        tab.title = url::Url::parse(url)
            .ok()
            .and_then(|u| u.host_str().map(str::to_string))
            .unwrap_or_else(|| display_url(url));
        if let Some(page) = state.pages.get_mut(&id) {
            page.failed_url = None;
            page.showing_error = false;
            page.begin_load();
        }
        state.driver_shared.note_nav_started(id, url);
        true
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
                page.begin_load();
            }
        }
        let cur = self.tab_url(id);
        self.0
            .lock()
            .unwrap()
            .driver_shared
            .note_nav_started(id, &cur);
        #[cfg(windows)]
        self.with_cloned_webview2(id, |wv| {
            super::windows::webview_reload(wv);
        });
        #[cfg(not(windows))]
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
        #[cfg(windows)]
        self.with_cloned_webview2(id, |wv| {
            super::windows::webview_stop(wv);
        });
        #[cfg(not(windows))]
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
            tab.title = tr("Can't reach this page").into();
            tab.secure = false;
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
        let html = translate_page(
            ERROR_HTML,
            &[
                "Can't reach this page",
                "Lume couldn't load",
                "Check your connection and try again.",
                "Try again",
            ],
        )
        .replace("__LUME_HOST__", &escape_html(&host));
        #[cfg(windows)]
        self.with_cloned_webview2(id, |wv| {
            super::windows::webview_navigate_to_string(wv, &html);
        });
        #[cfg(not(windows))]
        self.with_page(id, |view| {
            let _ = view.load_html(&html);
        });
        self.emit_tabs();
        if self.active_id() == Some(id) {
            self.emit_active();
            self.emit(&ChromeEvent::ProgressChanged { progress: None });
        }
    }

    fn on_started(&self, id: TabId, url: &str) {
        {
            let mut state = self.0.lock().unwrap();
            let lume = state.model.get(id).is_some_and(is_lume_tab);
            if let Some(page) = state.pages.get_mut(&id) {
                page.committed = true;
            }
            if lume {
                return;
            }
            // Page-initiated navigations reset host nav state here;
            // the error document never clears a failure (see js.rs).
            state.driver_shared.note_page_started(id, url);
        }
    }

    fn on_finished(&self, id: TabId) {
        let is_active = self.active_id() == Some(id);
        let lume = self
            .0
            .lock()
            .unwrap()
            .model
            .get(id)
            .is_some_and(is_lume_tab);
        if lume {
            {
                let mut state = self.0.lock().unwrap();
                let Some(tab) = state.model.get_mut(id) else {
                    return;
                };
                tab.loading = false;
                if let Some(page) = state.pages.get_mut(&id) {
                    page.load_started = None;
                }
            }
            self.emit_tabs();
            if is_active {
                self.emit_active();
            }
            return;
        }
        #[cfg(windows)]
        {
            use wry::WebViewExtWindows;
            // Failed loads never get here: `poll` shows them.
            let wv = {
                let state = self.0.lock().unwrap();
                let page = state.pages.get(&id);
                page.and_then(|p| p.view.as_ref()).map(|v| v.webview())
            };
            let live_url = wv
                .as_ref()
                .and_then(super::windows::webview_url)
                .filter(|u| !u.is_empty() && u != "about:blank");
            let (back, forward) = wv
                .as_ref()
                .map_or((false, false), super::windows::webview_can_go_back_forward);
            {
                let mut state = self.0.lock().unwrap();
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
                state
                    .driver_shared
                    .note_finished(id, &finished_url, back, forward);
            }
        }
        #[cfg(not(windows))]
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
        self.record_visit_if_allowed(id, true);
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
            let js = format!("window.scrollTo(0,{y})");
            #[cfg(windows)]
            self.with_cloned_webview2(id, |wv| {
                super::windows::eval_script(wv, &js);
            });
            #[cfg(not(windows))]
            self.with_page(id, |view| {
                let _ = view.evaluate_script(&js);
            });
        }
        self.extract_favicon(id);
        self.mark_dirty();
    }

    fn on_title_changed(&self, id: TabId, title: String) {
        if title.is_empty() {
            return;
        }
        #[cfg(target_os = "macos")]
        let live = {
            use wry::WebViewExtMacOS;
            let wv = {
                let state = self.0.lock().unwrap();
                if state.model.get(id).is_some_and(is_lume_tab) {
                    return;
                }
                state
                    .pages
                    .get(&id)
                    .and_then(|p| p.view.as_ref())
                    .map(|v| v.webview())
            };
            wv.and_then(|wv| wkwebview_url(&wv))
        };
        #[cfg(windows)]
        let live = {
            use wry::WebViewExtWindows;
            let wv = {
                let state = self.0.lock().unwrap();
                if state.model.get(id).is_some_and(is_lume_tab) {
                    return;
                }
                state
                    .pages
                    .get(&id)
                    .and_then(|p| p.view.as_ref())
                    .map(|v| v.webview())
            };
            wv.and_then(|wv| super::windows::webview_url(&wv))
        };
        let title_url = {
            let mut state = self.0.lock().unwrap();
            if state.model.get(id).is_some_and(is_lume_tab) {
                return;
            }
            let normal = state.kind == WindowKind::Normal;
            let page_ok = state.pages.get(&id).is_none_or(|p| {
                !p.showing_error && p.failed_url.as_ref().is_none_or(|u| u.is_empty())
            });
            // A new title can arrive before the tab follows the new address.
            #[cfg(not(any(target_os = "macos", windows)))]
            let live = state
                .pages
                .get(&id)
                .and_then(|p| p.view.as_ref())
                .and_then(|v| v.url().ok());
            let Some(tab) = state.model.get_mut(id) else {
                return;
            };
            tab.title = title.clone();
            let record = normal
                && tab.owner.is_user()
                && !is_extension_url(&tab.url)
                && live.as_deref() == Some(tab.url.as_str())
                && is_http_url(&tab.url)
                && page_ok;
            record.then(|| tab.url.clone())
        };
        self.emit_tabs();
        if self.active_id() == Some(id) {
            self.emit(&ChromeEvent::TitleChanged {
                title: title.clone(),
            });
        }
        if let Some(url) = title_url {
            super::library::shared().set_title(&url, &title);
            self.notify_history_changed();
        }
        self.mark_dirty();
    }

    fn extract_favicon(&self, id: TabId) {
        let script = r#"(()=>{try{const l=document.querySelector('link[rel="icon"],link[rel="shortcut icon"],link[rel="apple-touch-icon"]');window.ipc.postMessage(JSON.stringify({type:"favicon",url:l?l.href:null}));}catch(e){try{window.ipc.postMessage(JSON.stringify({type:"favicon",url:null}));}catch(_){}}})()"#;
        #[cfg(windows)]
        self.with_cloned_webview2(id, |wv| {
            super::windows::eval_script(wv, script);
        });
        #[cfg(not(windows))]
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
        let settings = settings_snapshot();
        let env = std::env::var("LUME_SLEEP_AFTER_SECS").ok();
        let threshold = sleep_threshold_for(
            settings.sleep_minutes,
            env.as_deref(),
            cfg!(debug_assertions),
        );
        let eligible = threshold.is_some_and(|threshold| {
            let state = self.0.lock().unwrap();
            let Some(tab) = state.model.get(id) else {
                return false;
            };
            let probe = probe.as_ref();
            // Probe is advisory only; its scroll value is a hint (already
            // captured before any drop, order per reversibility gate 2).
            // D-14: a tab being driven is exempt while work is in flight.
            is_sleep_eligible_with(tab, state.model.active_id(), probe, now, threshold)
                && !never_sleeps(&tab.url, &settings.never_sleep)
                && !super::driver::js::blocks_sleep(state.driver_shared.is_driven(id))
                && !state.driver_pending.iter().any(|p| p.cmd.tab == id)
        });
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
        if tab.sleeping || is_lume_tab(tab) {
            return;
        }
        tab.mark_sleeping();
        tab.loading = false;
        let dropped = state.pages.get_mut(&id).map(|page| {
            #[cfg(target_os = "macos")]
            let observer = page.fullscreen_observer.take();
            #[cfg(not(target_os = "macos"))]
            let observer = ();
            page.html_fullscreen = false;
            let view = page.view.take(); // dropping the WebView is the sleep
            page.committed = false;
            page.load_started = None;
            page.last_probe_at = None;
            page.restore_scroll = None;
            (observer, view)
        });
        drop(state);
        drop(dropped);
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
        match self.create_page(&window, size, id, None) {
            Ok(view) => {
                let _ = view.set_visible(false);
                #[cfg(target_os = "macos")]
                let observer = {
                    use wry::WebViewExtMacOS;
                    FullscreenObserver::new(
                        objc2::rc::Retained::into_super(view.webview()),
                        id,
                        self.clone(),
                    )
                };
                let mut state = self.0.lock().unwrap();
                if let Some(t) = state.model.get_mut(id) {
                    t.mark_awake();
                }
                let page = state.pages.entry(id).or_default();
                #[cfg(target_os = "macos")]
                {
                    page.fullscreen_observer = observer;
                }
                page.html_fullscreen = false;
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
            if let Some(page) = self.0.lock().unwrap().pages.get_mut(&id) {
                page.history_skip = true;
            }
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
        let settings = settings_snapshot();
        let env = std::env::var("LUME_SLEEP_AFTER_SECS").ok();
        let Some(threshold) = sleep_threshold_for(
            settings.sleep_minutes,
            env.as_deref(),
            cfg!(debug_assertions),
        ) else {
            return;
        };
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
                        && !is_extension_url(&t.url)
                        && !is_lume_tab(t)
                        && !never_sleeps(&t.url, &settings.never_sleep)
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
            #[cfg(windows)]
            self.with_cloned_webview2(id, |wv| {
                super::windows::eval_script(wv, PROBE_JS);
            });
            #[cfg(not(windows))]
            self.with_page(id, |view| {
                let _ = view.evaluate_script(PROBE_JS);
            });
        }
    }

    fn on_favicon_message(&self, id: TabId, url: Option<String>) {
        let (private, page_url, fav) = {
            let mut state = self.0.lock().unwrap();
            let private = state.kind == WindowKind::Private;
            let Some(tab) = state.model.get_mut(id) else {
                return;
            };
            let fav = url.filter(|s| !s.is_empty());
            tab.favicon = fav.clone();
            (private, tab.url.clone(), fav)
        };
        self.emit_tabs();
        if self.active_id() == Some(id) {
            self.emit(&ChromeEvent::FaviconChanged { url: fav.clone() });
        }
        if record_favicon_for_bookmark(super::library::shared(), private, &page_url, fav.as_deref())
        {
            broadcast_bookmarks_changed();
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
        #[cfg(windows)]
        self.with_cloned_controller2(id, |_, ctrl| {
            super::windows::set_controller_zoom(ctrl, zoom_factor(snapped));
        });
        #[cfg(not(windows))]
        self.with_page(id, |view| {
            let _ = view.zoom(zoom_factor(snapped));
        });
        self.restack_agent_tabs();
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
            state.suggest.close();
            state.suggest.set_open(false);
            state.size
        };
        #[cfg(windows)]
        {
            use wry::WebViewExtWindows;
            let chrome = {
                let state = self.0.lock().unwrap();
                state
                    .chrome
                    .as_ref()
                    .map(|c| (c.hwnd(), c.controller(), state.windows_rects().0))
            };
            if let Some((hwnd, ctrl, bounds)) = chrome {
                super::windows::set_controller_bounds(hwnd, &ctrl, bounds);
            }
            let _ = size;
        }
        #[cfg(not(windows))]
        {
            let state = self.0.lock().unwrap();
            if let Some(chrome) = &state.chrome {
                let _ = chrome.set_bounds(full_bounds(size));
            }
        }
        // Child webviews stack page-over-chrome; hide pages (active and
        // stacked agents alike) so the grown chrome overlay is visible.
        self.sync_visibility();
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
        // The card becomes visible again under the cheat sheet: the
        // 500 ms answers guard restarts (60 s clock does not).
        self.restart_my_gate_guards();
        #[cfg(windows)]
        {
            use wry::WebViewExtWindows;
            let chrome = {
                let state = self.0.lock().unwrap();
                state
                    .chrome
                    .as_ref()
                    .map(|c| (c.hwnd(), c.controller(), state.windows_rects().0))
            };
            if let Some((hwnd, ctrl, bounds)) = chrome {
                super::windows::set_controller_bounds(hwnd, &ctrl, bounds);
            }
            let _ = size;
        }
        #[cfg(not(windows))]
        {
            let state = self.0.lock().unwrap();
            if let Some(chrome) = &state.chrome {
                let _ = chrome.set_bounds(chrome_bounds(
                    size,
                    state.effective_layout(),
                    state.bookmarks_bar,
                ));
            }
        }
        self.emit(&ChromeEvent::CheatSheetClosed);
        self.sync_visibility();
        if was_address_focus {
            self.focus_address_js();
        } else if let Some(id) = self.active_id() {
            #[cfg(windows)]
            {
                use wry::WebViewExtWindows;
                let ctrl = self
                    .0
                    .lock()
                    .unwrap()
                    .pages
                    .get(&id)
                    .and_then(|p| p.view.as_ref())
                    .map(|v| v.controller());
                if let Some(ctrl) = ctrl {
                    super::windows::focus_controller(&ctrl);
                }
            }
            #[cfg(not(windows))]
            self.with_page(id, |view| {
                let _ = view.focus();
            });
        }
    }

    fn focus_address_js(&self) {
        self.focus_chrome_js("window.__lume_focus_address && window.__lume_focus_address()");
    }

    // ---- address-bar suggestions ----

    fn handle_suggest(&self, id: u64, text: String) {
        let dispatched = {
            let mut state = self.0.lock().unwrap();
            if state.cheat_open {
                state.suggest.close();
                false
            } else {
                let private = state.kind == WindowKind::Private;
                let active = state.model.active_tab().map(|t| t.id);
                let tabs = super::suggest::tab_candidates(state.model.tabs(), active);
                state
                    .suggest
                    .request(id, text, private, tabs, Arc::new(wake_loop))
            }
        };
        if !dispatched {
            self.set_suggest_open(false);
        }
    }

    fn set_suggest_open(&self, open: bool) {
        #[cfg(target_os = "macos")]
        {
            use wry::WebViewExtMacOS;
            let work = {
                let mut state = self.0.lock().unwrap();
                let next = open && !state.cheat_open;
                if !state.suggest.set_open(next) {
                    return;
                }
                if state.cheat_open {
                    None
                } else {
                    state.chrome.as_ref().map(|chrome| {
                        let bounds = if next {
                            full_bounds(state.size)
                        } else {
                            chrome_bounds(state.size, state.effective_layout(), state.bookmarks_bar)
                        };
                        (chrome.webview(), bounds)
                    })
                }
            };
            if let Some((chrome, bounds)) = work {
                set_wkwebview_bounds(&chrome, bounds);
            }
        }
        #[cfg(windows)]
        {
            use wry::WebViewExtWindows;
            let work = {
                let mut state = self.0.lock().unwrap();
                let next = open && !state.cheat_open;
                if !state.suggest.set_open(next) {
                    return;
                }
                if state.cheat_open {
                    None
                } else {
                    let bounds = state.windows_rects().0;
                    state
                        .chrome
                        .as_ref()
                        .map(|c| (c.hwnd(), c.controller(), bounds))
                }
            };
            if let Some((hwnd, ctrl, bounds)) = work {
                super::windows::set_controller_bounds(hwnd, &ctrl, bounds);
                self.order_panel();
            }
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            let mut state = self.0.lock().unwrap();
            let next = open && !state.cheat_open;
            if !state.suggest.set_open(next) {
                return;
            }
            if !state.cheat_open
                && let Some(chrome) = &state.chrome
            {
                let bounds = if next {
                    full_bounds(state.size)
                } else {
                    chrome_bounds(state.size, state.effective_layout(), state.bookmarks_bar)
                };
                let _ = chrome.set_bounds(bounds);
            }
        }
    }

    fn close_suggestions(&self) {
        self.0.lock().unwrap().suggest.close();
        self.set_suggest_open(false);
    }

    fn poll_suggestions(&self) {
        let ready = {
            let mut state = self.0.lock().unwrap();
            let allow = state.address_focused && !state.cheat_open;
            state.suggest.take_ready(allow)
        };
        if let Some((id, items)) = ready {
            self.set_suggest_open(!items.is_empty());
            self.emit(&ChromeEvent::Suggestions { id, items });
        }
    }

    // ---- agent panel ----

    fn set_bridge(&self, hub: super::bridge::ConversationHub, socket: std::path::PathBuf) {
        let mut state = self.0.lock().unwrap();
        state.bridge_hub = Some(hub);
        state.bridge_socket = Some(socket);
    }

    /// Emit the host-built error surface for a failure code: a card
    /// when the mapping has one, else the inline refusal line.
    fn emit_error(&self, code: &str, reason: Option<String>) {
        let (agent_id, agent_name) = self.current_agent();
        match error_card_data(code, reason, &agent_name, &agent_id) {
            Some(card) => self.emit_panel(&super::panel_ipc::PanelEvent::ErrorCard {
                kind: card.kind.to_string(),
                heading: card.heading,
                body: card.body,
                reason: card.reason,
                primary_label: card.primary_label,
                link_url: card.link.map(|(url, _label)| url.to_string()),
                link_label: card.link.map(|(_url, label)| label.to_string()),
            }),
            None => self.emit_panel(&super::panel_ipc::PanelEvent::SystemLine {
                text: trf(
                    "{agent} refused this request. Try again later, or pick another agent above.",
                    &[("agent", agent_name.as_str())],
                ),
                allow_line_id: None,
            }),
        }
    }

    /// (id, name) for text emitted now: the live client's agent when
    /// one exists (its in-flight events keep its name), else the
    /// picked agent.
    fn current_agent(&self) -> (String, String) {
        let state = self.0.lock().unwrap();
        if let Some(agent) = &state.acp_client_agent {
            return agent.clone();
        }
        let def = crate::acp::agent::agent_def_by_id(&state.connection.active_id)
            .unwrap_or_else(crate::acp::agent::claude_code);
        (def.id, def.display_name)
    }

    /// Definition to spawn next: the picked agent (fake-wrapped in
    /// debug when LUME_ACP_FAKE is set).
    fn active_agent_def(&self) -> crate::acp::agent::AgentDef {
        let id = self.0.lock().unwrap().connection.active_id.clone();
        agent_def_for_id(&id)
    }

    fn emit_agent_list(&self) {
        let active_id = self.0.lock().unwrap().connection.active_id.clone();
        let options = crate::acp::agent::agent_registry()
            .into_iter()
            .map(|def| super::panel_ipc::AgentOption {
                id: def.id,
                name: def.display_name,
            })
            .collect();
        self.emit_panel(&super::panel_ipc::PanelEvent::AgentList { options, active_id });
        self.emit_models();
    }

    fn emit_models(&self) {
        let event = {
            let state = self.0.lock().unwrap();
            let id = &state.connection.active_id;
            let known = state.models.get(id);
            let picked = state.picked_models.get(id);
            let current = known
                .map(|m| m.current.clone())
                .or_else(|| picked.map(|p| p.value.clone()))
                .unwrap_or_default();
            let name = known
                .and_then(|m| m.options.iter().find(|o| o.value == current))
                .or(picked)
                .map(|m| m.name.clone())
                .unwrap_or_default();
            super::panel_ipc::PanelEvent::Models {
                current,
                name,
                options: known.map(|m| m.options.clone()),
            }
        };
        self.emit_panel(&event);
    }

    /// Start the agent without a prompt: only a running session can say
    /// which models it offers. The first message then uses this session.
    fn load_models(&self) {
        self.drain_acp_events();
        let (hub, socket, runtime) = {
            let state = self.0.lock().unwrap();
            if state.acp_client.is_some() || state.kind == WindowKind::Private {
                return;
            }
            (
                state.bridge_hub.clone(),
                state.bridge_socket.clone(),
                state.runtime.clone(),
            )
        };
        let (Some(hub), Some(socket), Some(runtime)) = (hub, socket, runtime) else {
            self.emit_error("bridge_unavailable", None);
            return;
        };
        let Some(client) = self.make_acp_client(&hub, &socket, &runtime) else {
            self.emit_error("connection_lost", None);
            return;
        };
        if let Some(conversation) = client.conversation() {
            hub.register_gate_wake(conversation, Arc::new(wake_loop));
        }
        client.start();
        self.0.lock().unwrap().acp_client = Some(client);
    }

    /// The model is kept for this agent's later conversations too. The
    /// panel turns the list off during a reply; so does the host.
    fn pick_model(&self, value: String) {
        {
            let mut state = self.0.lock().unwrap();
            let state = &mut *state;
            let id = &state.connection.active_id;
            if !state.acp_runs.running()
                && let Some(models) = state.models.get_mut(id)
                && let Some(item) = models.options.iter().find(|o| o.value == value)
            {
                models.current = value.clone();
                state.picked_models.insert(id.clone(), item.clone());
                if let Some(chats) = &state.chats {
                    chats.save_model(id.clone(), item.clone());
                }
                if let Some(client) = &state.acp_client {
                    client.set_model(value);
                }
            }
        }
        self.emit_models();
    }

    /// The live agent said which models it offers. After a `changed` the
    /// one in use replaces the user's pick, which may have been refused.
    fn on_models(&self, models: crate::acp::client::Models, changed: bool) {
        {
            let mut state = self.0.lock().unwrap();
            let state = &mut *state;
            let Some((id, _)) = state.acp_client_agent.clone() else {
                return;
            };
            if changed && let Some(item) = models.options.iter().find(|o| o.value == models.current)
            {
                state.picked_models.insert(id.clone(), item.clone());
                if let Some(chats) = &state.chats {
                    chats.save_model(id.clone(), item.clone());
                }
            }
            state.models.insert(id, models);
        }
        self.emit_models();
    }

    fn emit_panel(&self, event: &super::panel_ipc::PanelEvent) {
        self.record_chat(event, false);
        self.show_panel(event);
    }

    fn show_panel(&self, event: &super::panel_ipc::PanelEvent) {
        let Ok(json) = serde_json::to_string(event) else {
            return;
        };
        let script = format!("window.__lume_receive({json})");
        {
            // The first Summarize opens the panel and sends to it at
            // once: keep events until its page has loaded.
            let mut state = self.0.lock().unwrap();
            if state.panel.is_some() && !state.panel_ready {
                state.panel_early.push(script);
                return;
            }
        }
        self.eval_panel(&script);
    }

    fn eval_panel(&self, script: &str) {
        // Clone the Retained WKWebView out, release the lock, then
        // deliver (trap 4). Off macOS wry::WebView has no clone; the
        // chrome `emit` pattern (evaluate under lock) is the fallback
        // there, safe because panel JS never posts back synchronously.
        #[cfg(target_os = "macos")]
        {
            use wry::WebViewExtMacOS;
            let wv = {
                let state = self.0.lock().unwrap();
                state.panel.as_ref().map(|v| v.webview())
            };
            if let Some(wv) = wv {
                use objc2_foundation::NSString;
                unsafe {
                    wv.evaluateJavaScript_completionHandler(&NSString::from_str(script), None);
                }
            }
        }
        #[cfg(windows)]
        {
            use wry::WebViewExtWindows;
            let wv = {
                let state = self.0.lock().unwrap();
                state.panel.as_ref().map(|v| v.webview())
            };
            if let Some(wv) = wv {
                super::windows::eval_script(&wv, script);
            }
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            let state = self.0.lock().unwrap();
            if let Some(panel) = &state.panel {
                let _ = panel.evaluate_script(script);
            }
        }
    }

    fn ensure_panel(&self) {
        let settings = settings_snapshot();
        let (exists, window, open, bounds, system_theme, kind) = {
            let state = self.0.lock().unwrap();
            (
                state.panel.is_some(),
                state.window.clone(),
                state.panel_shown(),
                state.panel_rect(),
                state.theme,
                state.kind,
            )
        };
        if exists {
            return;
        }
        let Some(window) = window else { return };
        let effective = effective_ui_theme(&settings.theme, system_theme);
        let bg = if kind == WindowKind::Private {
            FRAME_PRIVATE
        } else {
            content_dominant(&settings.color_theme, effective)
        };
        let panel_ipc = self.clone();
        let builder = WebViewBuilder::new()
            .with_custom_protocol("lume".into(), chrome_protocol)
            .with_url("lume://chrome/panel.html")
            .with_background_color(bg)
            .with_navigation_handler(|url| {
                url.starts_with("lume://chrome/panel")
                    || url.starts_with("http://lume.chrome/panel")
            })
            .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny)
            .with_ipc_handler(move |request: Request<String>| {
                if let Some(cmd) = super::panel_ipc::parse_panel_command(request.body()) {
                    panel_ipc.handle_panel_command(cmd);
                }
            });
        #[cfg(windows)]
        let builder = {
            use wry::WebViewBuilderExtWindows;
            let Ok((env, profile)) = self.windows_env_and_profile() else {
                return;
            };
            let mut b = builder
                .with_environment(env)
                .with_devtools(cfg!(debug_assertions));
            if let Some(profile) = profile {
                b = b.with_profile_name(profile);
            }
            b
        };
        let built = build_child(builder, &window, bounds);
        match built {
            Ok(view) => {
                let _ = view.set_visible(open);
                #[cfg(target_os = "macos")]
                {
                    use wry::WebViewExtMacOS;
                    let wv = view.webview();
                    set_webview_corner_radius(&wv, CARD_RADIUS);
                    suppress_page_focus(&wv, !open);
                    apply_interface_appearance(&wv, &settings.theme);
                    set_webview_background(&wv, bg);
                }
                #[cfg(windows)]
                {
                    use wry::WebViewExtWindows;
                    let wv = view.webview();
                    let ctrl = view.controller();
                    let weak_cheat = Arc::downgrade(&self.0);
                    super::windows::attach_accelerator_handler(
                        &ctrl,
                        window.id(),
                        Box::new(move || {
                            weak_cheat
                                .upgrade()
                                .is_some_and(|s| s.lock().unwrap().cheat_open)
                        }),
                    );
                    super::windows::apply_interface_appearance(&wv, &settings.theme);
                    super::windows::set_webview_background(&ctrl, bg);
                }
                self.0.lock().unwrap().panel = Some(view);
                self.order_panel();
            }
            Err(e) => self.log_create_error("panel webview creation failed", e),
        }
    }

    fn reapply_panel_bounds(&self) {
        #[cfg(windows)]
        {
            use wry::WebViewExtWindows;
            let (pages, page_rect, panel, panel_rect, panel_shown) = {
                let state = self.0.lock().unwrap();
                let (_, page_rect, panel_rect, _) = state.windows_rects();
                let pages: Vec<_> = state
                    .pages
                    .values()
                    .filter(|p| !p.html_fullscreen)
                    .filter_map(|p| p.view.as_ref().map(|v| (v.hwnd(), v.controller())))
                    .collect();
                let panel = state.panel.as_ref().map(|v| (v.hwnd(), v.controller()));
                (pages, page_rect, panel, panel_rect, state.panel_shown())
            };
            for (hwnd, ctrl) in pages {
                super::windows::set_controller_bounds(hwnd, &ctrl, page_rect);
            }
            if let Some((hwnd, ctrl)) = panel {
                super::windows::set_controller_bounds(hwnd, &ctrl, panel_rect);
                super::windows::set_controller_visible(hwnd, &ctrl, panel_shown);
            }
        }
        #[cfg(not(windows))]
        {
            let state = self.0.lock().unwrap();
            let bounds = page_bounds_for(
                state.size,
                state.panel_open,
                state.panel_width,
                state.effective_layout(),
                state.bookmarks_bar,
            );
            for page in state.pages.values() {
                if !page.html_fullscreen
                    && let Some(view) = &page.view
                {
                    let _ = view.set_bounds(bounds);
                }
            }
            if let Some(panel) = &state.panel {
                let _ = panel.set_bounds(state.panel_rect());
                let _ = panel.set_visible(state.panel_shown());
            }
        }
        self.restack_agent_tabs();
    }

    fn toggle_panel(&self, force: Option<bool>) {
        self.toggle_panel_from(force, PanelOpener::None);
    }

    /// Open/close with focus memory: on a closed→open transition the
    /// opener and the previously focused surface are remembered; on
    /// close, keyboard openers return focus to the balloon, others to
    /// the remembered surface (address bar / page / chrome).
    fn toggle_panel_from(&self, force: Option<bool>, opener: PanelOpener) {
        // On a new tab the chat is the page: there is nothing to open or
        // close, so asking for it puts the cursor there.
        if self.0.lock().unwrap().home.is_some() {
            if force != Some(false) {
                #[cfg(target_os = "macos")]
                {
                    use wry::WebViewExtMacOS;
                    let panel_wv = self.0.lock().unwrap().panel.as_ref().map(|v| v.webview());
                    if let Some(wv) = panel_wv
                        && let Some(window) = wv.window()
                    {
                        window.makeFirstResponder(Some(&wv));
                    }
                }
                #[cfg(windows)]
                {
                    use wry::WebViewExtWindows;
                    let ctrl = self
                        .0
                        .lock()
                        .unwrap()
                        .panel
                        .as_ref()
                        .map(|v| v.controller());
                    if let Some(ctrl) = ctrl {
                        super::windows::focus_controller(&ctrl);
                    }
                }
                self.emit_panel(&super::panel_ipc::PanelEvent::PanelOpened);
            }
            return;
        }
        let prev_focus_now = self.current_keyboard_focus();
        let open = {
            let mut state = self.0.lock().unwrap();
            if state.kind == WindowKind::Private {
                return;
            }
            let was_open = state.panel_open;
            state.panel_open = force.unwrap_or(!state.panel_open);
            let open = state.panel_open;
            if open && !was_open {
                state.panel_opener = opener;
                state.panel_prev_focus = focus_before_open(opener, prev_focus_now);
            }
            open
        };
        if open {
            self.ensure_panel();
        }
        #[cfg(any(target_os = "macos", windows))]
        let had_keyboard = self.panel_has_keyboard();
        #[cfg(target_os = "macos")]
        let panel_wv = {
            use wry::WebViewExtMacOS;
            self.0.lock().unwrap().panel.as_ref().map(|v| v.webview())
        };
        #[cfg(target_os = "macos")]
        if let Some(wv) = &panel_wv {
            suppress_page_focus(wv, !open);
        }
        self.reapply_panel_bounds();
        // The user opened the panel to type in it; closing it from
        // inside gives the keyboard back to the page.
        #[cfg(any(target_os = "macos", windows))]
        if open {
            #[cfg(target_os = "macos")]
            if let Some(wv) = &panel_wv
                && let Some(window) = wv.window()
            {
                window.makeFirstResponder(Some(wv));
            }
            #[cfg(windows)]
            {
                use wry::WebViewExtWindows;
                let ctrl = self
                    .0
                    .lock()
                    .unwrap()
                    .panel
                    .as_ref()
                    .map(|v| v.controller());
                if let Some(ctrl) = ctrl {
                    super::windows::focus_controller(&ctrl);
                }
            }
            self.emit_panel(&super::panel_ipc::PanelEvent::PanelOpened);
            self.emit_agent_list();
            // Reopen restarts the card/line 500 ms guard and re-shows
            // any pending card (60 s clock keeps running).
            self.restart_my_gate_guards();
            self.emit_gate_state();
            self.emit_chip();
        } else if !matches!(
            prev_focus_now,
            PanelPrevFocus::Page | PanelPrevFocus::Address
        ) {
            // The user typing in the page or the address bar keeps the
            // keyboard when the panel closes.
            // Focus return (UI-SPEC): keyboard openers → balloon;
            // otherwise the surface focused when the panel opened.
            // The legacy had-keyboard page hand-back covers the
            // unrecorded case.
            let (opener, prev) = {
                let state = self.0.lock().unwrap();
                (state.panel_opener, state.panel_prev_focus)
            };
            match opener {
                PanelOpener::Shortcut | PanelOpener::SummarizeKeyboard => {
                    self.focus_chat_js();
                }
                _ => match prev {
                    PanelPrevFocus::Address => {
                        self.focus_chrome_js(
                            "window.__lume_focus_address && window.__lume_focus_address()",
                        );
                    }
                    PanelPrevFocus::Chrome => self.focus_chat_js(),
                    PanelPrevFocus::Page => {
                        #[cfg(target_os = "macos")]
                        if let Some(active) = self.active_id() {
                            self.with_cloned_wkwebview(active, |wv| {
                                if let Some(window) = wv.window() {
                                    window.makeFirstResponder(Some(wv));
                                }
                            });
                        }
                        #[cfg(windows)]
                        if let Some(active) = self.active_id() {
                            use wry::WebViewExtWindows;
                            let ctrl = self
                                .0
                                .lock()
                                .unwrap()
                                .pages
                                .get(&active)
                                .and_then(|p| p.view.as_ref())
                                .map(|v| v.controller());
                            if let Some(ctrl) = ctrl {
                                super::windows::focus_controller(&ctrl);
                            }
                        }
                        #[cfg(not(any(target_os = "macos", windows)))]
                        let _ = prev;
                    }
                    PanelPrevFocus::None => {
                        #[cfg(target_os = "macos")]
                        if had_keyboard && let Some(active) = self.active_id() {
                            self.with_cloned_wkwebview(active, |wv| {
                                if let Some(window) = wv.window() {
                                    window.makeFirstResponder(Some(wv));
                                }
                            });
                        }
                        #[cfg(windows)]
                        if had_keyboard && let Some(active) = self.active_id() {
                            use wry::WebViewExtWindows;
                            let ctrl = self
                                .0
                                .lock()
                                .unwrap()
                                .pages
                                .get(&active)
                                .and_then(|p| p.view.as_ref())
                                .map(|v| v.controller());
                            if let Some(ctrl) = ctrl {
                                super::windows::focus_controller(&ctrl);
                            }
                        }
                    }
                },
            }
        }
        self.emit(&ChromeEvent::PanelOpenChanged { open });
    }

    fn handle_panel_command(&self, cmd: super::panel_ipc::PanelCommand) {
        use super::panel_ipc::PanelCommand;
        match cmd {
            PanelCommand::Ready => {
                let early = {
                    let mut state = self.0.lock().unwrap();
                    state.panel_ready = true;
                    std::mem::take(&mut state.panel_early)
                };
                for script in early {
                    self.eval_panel(&script);
                }
                let settings = settings_snapshot();
                self.emit_panel_appearance(&settings);
                self.emit_chip();
                self.emit_gate_state();
                self.emit_agent_list();
                self.emit_home();
            }
            PanelCommand::OpenChat { id } => self.open_chat(id),
            PanelCommand::DeleteChat { id } => self.delete_chat(id),
            PanelCommand::OpenSettings { section } => self.open_settings_from_panel(&section),
            PanelCommand::ListModels => self.load_models(),
            PanelCommand::PickModel { value } => self.pick_model(value),
            PanelCommand::AnswerPermission {
                pending_id,
                allow,
                remember,
            } => {
                let (hub, conversation) = {
                    let state = self.0.lock().unwrap();
                    (
                        state.bridge_hub.clone(),
                        state.acp_client.as_ref().and_then(|c| c.conversation()),
                    )
                };
                if let (Some(hub), Some(conversation)) = (hub, conversation) {
                    hub.answer_permission(conversation, pending_id, allow, remember);
                }
            }
            PanelCommand::SetReadOnly { on } => {
                let (hub, conversation) = {
                    let mut state = self.0.lock().unwrap();
                    state.pending_read_only = on;
                    (
                        state.bridge_hub.clone(),
                        state.acp_client.as_ref().and_then(|c| c.conversation()),
                    )
                };
                if let (Some(hub), Some(conversation)) = (hub, conversation) {
                    hub.set_read_only(conversation, on);
                }
                self.emit_read_only_state(on);
            }
            PanelCommand::PauseAgent => {
                let (hub, conversation) = {
                    let state = self.0.lock().unwrap();
                    (
                        state.bridge_hub.clone(),
                        state.acp_client.as_ref().and_then(|c| c.conversation()),
                    )
                };
                if let (Some(hub), Some(conversation)) = (hub, conversation) {
                    hub.pause_agent(conversation);
                }
                self.emit_agent_status_if_changed(false);
            }
            PanelCommand::TakeOverAgent => {
                let (hub, conversation) = {
                    let state = self.0.lock().unwrap();
                    (
                        state.bridge_hub.clone(),
                        state.acp_client.as_ref().and_then(|c| c.conversation()),
                    )
                };
                if let (Some(hub), Some(conversation)) = (hub, conversation) {
                    hub.pause_agent(conversation);
                    if let Some(tab) = hub.current_agent_tab(conversation) {
                        let exists = self.0.lock().unwrap().model.get(tab).is_some();
                        if exists {
                            self.activate_tab(tab);
                        }
                    }
                }
                self.emit_agent_status_if_changed(false);
            }
            PanelCommand::ResumeAgent => {
                let (hub, conversation) = {
                    let state = self.0.lock().unwrap();
                    (
                        state.bridge_hub.clone(),
                        state.acp_client.as_ref().and_then(|c| c.conversation()),
                    )
                };
                if let (Some(hub), Some(conversation)) = (hub, conversation) {
                    hub.resume_agent(conversation);
                }
                self.emit_agent_status_if_changed(false);
            }
            PanelCommand::OpenAudit => {
                {
                    let mut state = self.0.lock().unwrap();
                    state.audit_open = true;
                    state.audit_last_sent_at = None;
                }
                self.refresh_audit_log(true);
            }
            PanelCommand::CloseAudit => {
                self.0.lock().unwrap().audit_open = false;
            }
            PanelCommand::AllowTabByLine { line_id } => {
                let (hub, conversation) = {
                    let state = self.0.lock().unwrap();
                    (
                        state.bridge_hub.clone(),
                        state.acp_client.as_ref().and_then(|c| c.conversation()),
                    )
                };
                if let (Some(hub), Some(conversation)) = (hub, conversation) {
                    // The tab must still exist (host check before the
                    // line resolves); unknown/stale line ids ignored.
                    let info = hub.gate_line_info(conversation, line_id);
                    let tab_live = info.as_ref().is_some_and(|(tab, _, _)| {
                        self.0
                            .lock()
                            .unwrap()
                            .model
                            .get(*tab)
                            .is_some_and(|t| t.owner.is_user())
                    });
                    if tab_live
                        && let Some((_, title, _)) = hub.allow_tab_by_line(conversation, line_id)
                    {
                        self.emit_panel(&super::panel_ipc::PanelEvent::AllowTabConfirmed {
                            line_id,
                        });
                        let agent_name = self.current_agent().1;
                        self.emit_panel(&super::panel_ipc::PanelEvent::SystemLine {
                            text: trf(
                                "You allowed {agent} to change “{title}” in this conversation.",
                                &[("agent", agent_name.as_str()), ("title", &title)],
                            ),
                            allow_line_id: None,
                        });
                    }
                }
            }
            PanelCommand::SendMessage {
                text,
                mentions,
                fresh,
            } => {
                let old_conversation = {
                    let state = self.0.lock().unwrap();
                    // Without messages the agent is only up from listing
                    // its models: the new conversation uses it.
                    state.connection.has_messages && !state.acp_runs.running()
                };
                if fresh && old_conversation {
                    self.end_conversation();
                }
                self.panel_send_message(text, mentions);
            }
            PanelCommand::ListMentionTabs => {
                let tabs = mention_tabs(self.0.lock().unwrap().model.tabs());
                self.emit_panel(&super::panel_ipc::PanelEvent::MentionTabs { tabs });
            }
            PanelCommand::Stop => {
                let state = self.0.lock().unwrap();
                if let Some(client) = &state.acp_client {
                    client.cancel_turn();
                }
            }
            PanelCommand::NewConversation => self.new_conversation(),
            PanelCommand::ClosePanel => self.toggle_panel(Some(false)),
            PanelCommand::ResizePanel { width } => {
                {
                    let mut state = self.0.lock().unwrap();
                    state.panel_width = clamp_panel_width(width);
                }
                self.reapply_panel_bounds();
            }
            PanelCommand::OpenUserTab { url } => self.open_user_tab_url(&url),
            PanelCommand::RestartAgent => self.restart_agent(),
            PanelCommand::RetryLast => self.retry_last_prompt(),
            PanelCommand::DismissError => {}
        }
    }

    /// Open a validated http/https link as a new user tab (never the
    /// popup path, never the agent's tab, never the panel itself).
    fn open_user_tab_url(&self, url: &str) {
        if self.0.lock().unwrap().kind == WindowKind::Private {
            return;
        }
        let Ok(parsed) = url::Url::parse(url) else {
            return;
        };
        if !((parsed.scheme() == "http" || parsed.scheme() == "https")
            && parsed.host_str().is_some_and(|h| !h.is_empty())
            && url.contains("://"))
        {
            return;
        }
        let href = parsed.to_string();
        if let Some(id) = self.spawn_user_tab(false, "") {
            self.load_into(id, href, false);
        }
    }

    /// Restart after a crash: transcript stays, D-03 answers reset
    /// (the ended client drops via revoke_full), new conversation.
    fn restart_agent(&self) {
        let client = {
            let mut state = self.0.lock().unwrap();
            state.acp_runs.reset();
            state.last_failed_prompt = None;
            // Transcript stays visible on restart: messages remain.
            state.acp_client_agent = None;
            // Read-only stays: the user never turned it off.
            state.acp_client.take()
        };
        if let Some(client) = client {
            client.shutdown();
            drop(client);
        }
        self.emit_panel(&super::panel_ipc::PanelEvent::NewConversationStarted);
        self.emit_gate_waiting(false);
        self.emit_agent_status_if_changed(false);
        self.emit_summarize_state();
    }

    /// Try again: resend the last prompt that failed to launch, once.
    fn retry_last_prompt(&self) {
        let stored = self.0.lock().unwrap().last_failed_prompt.clone();
        let Some((prompt_text, kind)) = stored else {
            self.emit_panel(&super::panel_ipc::PanelEvent::TurnFinished {
                stop_reason: "nothing_to_retry".into(),
            });
            // Without a prompt, what failed was listing the models.
            self.load_models();
            return;
        };
        let (hub, socket, runtime) = {
            let state = self.0.lock().unwrap();
            (
                state.bridge_hub.clone(),
                state.bridge_socket.clone(),
                state.runtime.clone(),
            )
        };
        let (Some(hub), Some(socket), Some(runtime)) = (hub, socket, runtime) else {
            return;
        };
        if self.prompt_agent(&hub, &socket, &runtime, prompt_text, kind) {
            self.0.lock().unwrap().last_failed_prompt = None;
        } else {
            self.emit_error("connection_lost", None);
        }
    }

    /// The tabs named with "@", awake and ready for the agent: naming a
    /// tab is the user's own request, so a sleeping one may be woken.
    fn mentioned_tabs(
        &self,
        mentions: Vec<super::panel_ipc::Mention>,
    ) -> Vec<crate::acp::client::MentionedTab> {
        mentions
            .into_iter()
            .filter_map(|m| {
                let id = TabId(m.id);
                if self
                    .0
                    .lock()
                    .unwrap()
                    .model
                    .get(id)
                    .is_some_and(is_lume_tab)
                {
                    return None;
                }
                self.wake_tab(id);
                let mut state = self.0.lock().unwrap();
                let page = state.model.get_mut(id).map(|tab| {
                    // Restart the sleep clock, or it sleeps again at once.
                    tab.last_active_at = Instant::now();
                    (tab.title.clone(), tab.url.clone())
                });
                Some(crate::acp::client::MentionedTab {
                    label: m.label,
                    id,
                    page,
                })
            })
            .collect()
    }

    fn panel_send_message(&self, text: String, mentions: Vec<super::panel_ipc::Mention>) {
        use crate::acp::client::{ActiveTabContext, build_prompt, with_mentions};
        let (private, hub, socket, runtime, context) = {
            let state = self.0.lock().unwrap();
            let context = match state.model.active_tab() {
                Some(tab) if tab.url.is_empty() || tab.url == "about:blank" || is_lume_tab(tab) => {
                    ActiveTabContext::NewTab
                }
                Some(tab) => ActiveTabContext::Normal {
                    id: tab.id,
                    title: tab.title.clone(),
                    url: tab.url.clone(),
                },
                None => ActiveTabContext::NewTab,
            };
            (
                state.kind == WindowKind::Private,
                state.bridge_hub.clone(),
                state.bridge_socket.clone(),
                state.runtime.clone(),
                context,
            )
        };
        if private {
            return;
        }
        // The panel already shows the user bubble: from here on the
        // conversation has messages (even if this launch fails).
        self.0.lock().unwrap().connection.mark_conversation();
        let (Some(hub), Some(socket), Some(runtime)) = (hub, socket, runtime) else {
            self.emit_error("bridge_unavailable", None);
            return;
        };
        // Host backstop: while a D-03 question waits, sending is off
        // (panel.js mirrors this; the draft stays in the composer).
        let gate_blocked = {
            let state = self.0.lock().unwrap();
            match (&state.acp_client, &state.bridge_hub) {
                (Some(client), Some(hub)) => {
                    client.conversation().is_some_and(|c| hub.gate_waiting(c))
                }
                _ => false,
            }
        };
        if gate_blocked {
            return;
        }
        self.record_chat(
            &super::panel_ipc::PanelEvent::UserMessage {
                text: text.clone(),
                chip: self.chip_label().unwrap_or_default(),
            },
            true,
        );
        {
            let mut state = self.0.lock().unwrap();
            // Stays beside the page when the user browses on from here.
            state.panel_open |= state.home.is_some();
        }
        self.save_chat();
        let prompt_text = with_mentions(
            build_prompt(&text, &context),
            &self.mentioned_tabs(mentions),
        );
        let retry_text = prompt_text.clone();
        if !self.prompt_agent(
            &hub,
            &socket,
            &runtime,
            prompt_text,
            super::bridge::TurnKind::Message,
        ) {
            self.0.lock().unwrap().last_failed_prompt =
                Some((retry_text, super::bridge::TurnKind::Message));
            self.emit_error("connection_lost", None);
        }
    }

    /// Send one prompt (message or summary) on this window's client,
    /// starting the agent if needed. Records the run (kind included,
    /// so a relaunch after process death keeps it) and registers the
    /// gate wake for the conversation's window.
    fn prompt_agent(
        &self,
        hub: &super::bridge::ConversationHub,
        socket: &std::path::Path,
        runtime: &tokio::runtime::Handle,
        prompt_text: String,
        kind: super::bridge::TurnKind,
    ) -> bool {
        // An ended client leaves here, with its events shown and its
        // unanswered prompts already on a new process.
        self.drain_acp_events();
        let existing = self.0.lock().unwrap().acp_client.take();
        let mut client = existing.or_else(|| self.make_acp_client(hub, socket, runtime));
        if client
            .as_ref()
            .is_some_and(|c| !c.prompt_kind(prompt_text.clone(), kind))
        {
            // Its process is already ending. Drop it with its late end
            // event, which would count as the end of this prompt, and
            // send everything still unanswered on a new one.
            drop(client.take());
            let leftovers = {
                let mut state = self.0.lock().unwrap();
                state.acp_runs.new_line_pending = true;
                state.acp_runs.take_leftovers_reset()
            };
            client = self.make_acp_client(hub, socket, runtime);
            if let Some(client) = &client {
                for (text, kind) in leftovers {
                    client.prompt_kind(text.clone(), kind);
                    self.0.lock().unwrap().acp_runs.on_send(text, kind);
                }
                client.prompt_kind(prompt_text.clone(), kind);
            }
        }
        let sent = client.is_some();
        let fresh_line = if sent {
            let mut state = self.0.lock().unwrap();
            state.acp_runs.on_send(prompt_text, kind);
            std::mem::take(&mut state.acp_runs.new_line_pending)
        } else {
            false
        };
        if let Some(c) = &client
            && let Some(conversation) = c.conversation()
        {
            hub.register_gate_wake(conversation, Arc::new(wake_loop));
        }
        self.0.lock().unwrap().acp_client = client;
        if fresh_line {
            self.emit_panel(&super::panel_ipc::PanelEvent::NewConversationStarted);
        }
        self.emit_summarize_state();
        sent
    }

    /// Why Summarize is disabled right now (None = enabled), host-side
    /// from tab kind/load/error + running state. Exact UI-SPEC copy.
    fn summarize_reason(&self) -> Option<String> {
        let (private, url, loading, failed, running, lume) = {
            let state = self.0.lock().unwrap();
            let tab = state.model.active_tab();
            (
                state.kind == WindowKind::Private,
                tab.map(|t| t.url.clone()),
                tab.is_some_and(|t| t.loading),
                tab.is_some_and(|t| {
                    state
                        .pages
                        .get(&t.id)
                        .and_then(|p| p.failed_url.as_ref())
                        .is_some_and(|u| !u.is_empty())
                }),
                state.acp_runs.running(),
                tab.is_some_and(is_lume_tab),
            )
        };
        if lume {
            return Some(tr("The Lume page is not shared with the agent").into());
        }
        summarize_reason_for(private, url.as_deref(), loading, failed, running)
    }

    #[cfg(target_os = "macos")]
    fn emit_extensions(&self, items: Vec<super::extensions::Button>) {
        if self.0.lock().unwrap().kind == WindowKind::Normal {
            self.emit(&ChromeEvent::ExtensionsChanged { items });
        }
    }

    /// Show extensions the user's tabs. The agent's tabs are left out, and
    /// so is a tab the user took over from it, until it is opened again.
    /// A sleeping tab has no page: Bitwarden would wait for it forever.
    #[cfg(target_os = "macos")]
    fn sync_extensions(&self) {
        use wry::WebViewExtMacOS;
        let (tabs, active) = {
            let state = self.0.lock().unwrap();
            let tabs: Vec<_> = state
                .model
                .tabs()
                .iter()
                .filter(|t| t.owner.is_user() && !is_lume_tab(t))
                .filter_map(|t| {
                    let page = state.pages.get(&t.id)?;
                    let view = page.view.as_ref().filter(|_| page.extensions)?.webview();
                    Some(super::extensions::TabInfo {
                        id: t.id.0,
                        url: if t.url.is_empty() {
                            "about:blank".into()
                        } else {
                            t.url.clone()
                        },
                        title: t.title.clone(),
                        loading: t.loading,
                        view: objc2::rc::Retained::into_super(view),
                    })
                })
                .collect();
            (tabs, state.model.active_id().map(|id| id.0))
        };
        super::extensions::sync(tabs, active);
    }

    /// Carry out what extensions asked for and tell them what changed.
    #[cfg(target_os = "macos")]
    fn run_extensions(&self) {
        use super::extensions::{self, Request};
        if self.0.lock().unwrap().kind == WindowKind::Private {
            return;
        }
        if let Some(items) = extensions::take_buttons() {
            self.emit_extensions(items);
        }
        if !extensions::needs_tabs() {
            return;
        }
        self.sync_extensions();
        extensions::load_ready();
        for request in extensions::take_requests() {
            match request {
                Request::Open { url, active, done } => {
                    let id = self.open_for_extension(&url, active);
                    self.sync_extensions();
                    let tab = id.and_then(|id| extensions::tab(id.0));
                    done(tab.as_deref());
                }
                Request::Load(id, url) if page_may_load(&url) => {
                    self.load_into(TabId(id), url, false);
                }
                Request::Load(..) => {}
                Request::Reload(id) => self.reload_tab(TabId(id)),
                Request::Activate(id) => self.activate_tab(TabId(id)),
                Request::Close(id) => self.close_tab(TabId(id)),
            }
        }
    }

    #[cfg(target_os = "macos")]
    fn open_for_extension(&self, url: &str, active: bool) -> Option<TabId> {
        if !url.is_empty() && !page_may_load(url) {
            return None;
        }
        let before = self.active_id();
        let id = self.spawn_user_tab(false, url)?;
        if !url.is_empty() {
            self.load_into(id, url.to_owned(), false);
        }
        if !active && let Some(before) = before {
            self.activate_tab(before);
        }
        Some(id)
    }

    /// Say who asked for new downloads in this window's tabs and keep the
    /// toolbar button current.
    #[cfg(target_os = "macos")]
    fn run_downloads(&self) {
        use super::downloads;
        use wry::WebViewExtMacOS;
        for wv in downloads::unclaimed() {
            let Some(id) = self.tab_of_view(objc2::rc::Retained::into_super(wv.clone())) else {
                // Another window's tab, or one already closed.
                continue;
            };
            let (origin, raw, shown_in, opener_view) = {
                let state = self.0.lock().unwrap();
                // A blank tab that a link opened closes below, so its
                // download belongs to the page with the link.
                let opener = state
                    .pages
                    .get(&id)
                    .filter(|p| !p.committed && !p.showing_error)
                    .and_then(|p| p.opener);
                let opener_view = opener
                    .and_then(|o| state.pages.get(&o))
                    .and_then(|p| p.view.as_ref())
                    .map(|v| objc2::rc::Retained::into_super(v.webview()));
                let shown_in = opener.filter(|_| opener_view.is_some()).unwrap_or(id);
                let agent_tab = state.model.get(id).is_none_or(|t| !t.owner.is_user());
                // The agent acted here after the user last did: treat what
                // the page does now as the agent's doing.
                let agent_last = state
                    .pages
                    .get(&id)
                    .is_none_or(|p| p.bridge_last.is_some() && p.bridge_last > p.user_last);
                let agent = agent_tab || agent_last;
                let origin = downloads::Origin {
                    private: state.kind == WindowKind::Private,
                    agent,
                };
                let raw = if agent {
                    let owner_session = state.model.get(id).and_then(|t| match t.owner {
                        super::tabs::TabOwner::Agent(session) => Some(session),
                        _ => None,
                    });
                    let page_conv = state.pages.get(&id).and_then(|p| p.bridge_conversation);
                    let title = state
                        .model
                        .get(shown_in)
                        .map(|t| t.title.clone())
                        .unwrap_or_default();
                    let current_conv = state
                        .acp_client
                        .as_ref()
                        .filter(|c| !c.is_ended())
                        .and_then(|c| c.conversation());
                    Some((
                        state.bridge_hub.clone(),
                        current_conv,
                        owner_session,
                        page_conv,
                        title,
                    ))
                } else {
                    None
                };
                (origin, raw, shown_in, opener_view)
            };
            let agent = if origin.agent {
                match raw {
                    Some((Some(hub), current_conv, owner_session, page_conv, title)) => {
                        let resolved = match owner_session {
                            Some(session) => hub.conversation_for(session),
                            None => page_conv,
                        };
                        // Only the live conversation of this window may ask.
                        let conversation = resolved.filter(|c| Some(*c) == current_conv);
                        let agent = conversation
                            .map(|c| hub.agent_name(c))
                            .unwrap_or_else(|| self.current_agent().1.to_string());
                        let stops = conversation.and_then(|c| hub.stops(c)).unwrap_or(0);
                        Some(downloads::AgentDownload {
                            hub,
                            conversation,
                            stops,
                            tab: shown_in,
                            title,
                            agent,
                        })
                    }
                    _ => None,
                }
            } else {
                None
            };
            downloads::claim(&wv, origin, agent, opener_view);
            self.settle_after_download(id);
        }
        downloads::decide_ready();
        let now = {
            let mut state = self.0.lock().unwrap();
            let now = downloads::summary(state.kind == WindowKind::Private);
            if state.downloads_sent == Some(now) {
                return;
            }
            state.downloads_sent = Some(now);
            now
        };
        self.emit(&ChromeEvent::DownloadsState {
            any: now.any,
            running: now.running,
            progress: now.progress,
        });
    }

    /// A load that became a download never commits. Without this the tab
    /// would report a failed page, or stay blank if a link opened it.
    #[cfg(target_os = "macos")]
    fn settle_after_download(&self, id: TabId) {
        use wry::WebViewExtMacOS;
        let (shown, title, back, forward, opener) = {
            let state = self.0.lock().unwrap();
            let Some(page) = state.pages.get(&id) else {
                return;
            };
            if page.committed || page.showing_error {
                return;
            }
            let Some(view) = page.view.as_ref() else {
                return;
            };
            let wv = view.webview();
            let shown = unsafe { wv.backForwardList().currentItem() }
                .and_then(|item| unsafe { item.URL() }.absoluteString())
                .map(|s| s.to_string())
                .filter(|u| u != "about:blank")
                .unwrap_or_default();
            (
                shown,
                unsafe { wv.title() }.map_or_else(String::new, |t| t.to_string()),
                view.can_go_back().unwrap_or(false),
                view.can_go_forward().unwrap_or(false),
                page.opener,
            )
        };
        if shown.is_empty()
            && let Some(opener) = opener
        {
            if self.active_id() == Some(id) && self.tab(opener) {
                self.activate_tab(opener);
            }
            self.close_tab(id);
            return;
        }
        {
            let mut state = self.0.lock().unwrap();
            if let Some(tab) = state.model.get_mut(id) {
                tab.loading = false;
                tab.secure = is_secure(&shown);
                tab.url = shown;
                tab.title = title;
                tab.can_go_back = back;
                tab.can_go_forward = forward;
            }
            if let Some(page) = state.pages.get_mut(&id) {
                page.load_started = None;
                page.committed = true;
            }
            state.driver_shared.note_load_failed(id);
        }
        self.emit_tabs();
        if self.active_id() == Some(id) {
            self.emit_active();
            self.emit(&ChromeEvent::ProgressChanged { progress: None });
        }
        self.mark_dirty();
    }

    #[cfg(windows)]
    fn run_downloads(&self) {
        use super::downloads;
        let window_id = self.0.lock().unwrap().window.as_ref().map(|w| w.id());
        if let Some(win_id) = window_id {
            for id in super::windows::take_download_settles(win_id) {
                self.settle_after_download_windows(id);
            }
        }
        downloads::decide_ready();
        let now = {
            let mut state = self.0.lock().unwrap();
            let now = downloads::summary(state.kind == WindowKind::Private);
            if state.downloads_sent == Some(now) {
                return;
            }
            state.downloads_sent = Some(now);
            now
        };
        self.emit(&ChromeEvent::DownloadsState {
            any: now.any,
            running: now.running,
            progress: now.progress,
        });
    }

    #[cfg(windows)]
    fn settle_after_download_windows(&self, id: TabId) {
        use wry::WebViewExtWindows;
        let (wv, opener) = {
            let state = self.0.lock().unwrap();
            let Some(page) = state.pages.get(&id) else {
                return;
            };
            if page.committed || page.showing_error {
                return;
            }
            let Some(view) = page.view.as_ref() else {
                return;
            };
            (view.webview(), page.opener)
        };
        let shown = super::windows::webview_url(&wv)
            .filter(|u| u != "about:blank")
            .unwrap_or_default();
        if shown.is_empty()
            && let Some(opener) = opener
        {
            if self.active_id() == Some(id) && self.tab(opener) {
                self.activate_tab(opener);
            }
            self.close_tab(id);
            return;
        }
        let title = super::windows::webview_title(&wv).unwrap_or_default();
        let (back, forward) = super::windows::webview_can_go_back_forward(&wv);
        {
            let mut state = self.0.lock().unwrap();
            if let Some(tab) = state.model.get_mut(id) {
                tab.loading = false;
                tab.secure = is_secure(&shown);
                tab.url = shown;
                tab.title = title;
                tab.can_go_back = back;
                tab.can_go_forward = forward;
            }
            if let Some(page) = state.pages.get_mut(&id) {
                page.load_started = None;
                page.committed = true;
            }
            state.driver_shared.note_load_failed(id);
        }
        self.emit_tabs();
        if self.active_id() == Some(id) {
            self.emit_active();
            self.emit(&ChromeEvent::ProgressChanged { progress: None });
        }
        self.mark_dirty();
    }

    /// Tell the toolbar when the blocker state of the active tab changed.
    #[cfg(target_os = "macos")]
    fn emit_blocker_state(&self) {
        let on = {
            let mut state = self.0.lock().unwrap();
            let private = state.kind == WindowKind::Private;
            let on = state
                .model
                .active_tab()
                .and_then(|t| super::adblock::status(&t.url, private));
            if state.blocker_sent == Some(on) {
                return;
            }
            state.blocker_sent = Some(on);
            on
        };
        self.emit(&ChromeEvent::BlockerState { on });
    }

    fn emit_summarize_state(&self) {
        let reason = self.summarize_reason();
        self.emit(&super::chrome_ipc::ChromeEvent::SummarizeState {
            enabled: reason.is_none(),
            reason,
        });
    }

    /// Live context chip label for the next message (D-04), or None in
    /// a private window (no chip exists there).
    fn chip_label(&self) -> Option<String> {
        let state = self.0.lock().unwrap();
        let owned = state
            .model
            .active_tab()
            .filter(|t| !is_lume_tab(t))
            .map(|t| {
                (
                    t.title.clone(),
                    t.url.clone(),
                    state.pages.get(&t.id).and_then(|p| p.failed_url.clone()),
                )
            });
        chip_label_for(
            state.kind == WindowKind::Private,
            owned
                .as_ref()
                .map(|(t, u, f)| (t.as_str(), u.as_str(), f.as_deref())),
        )
    }

    fn emit_chip(&self) {
        if let Some(label) = self.chip_label() {
            self.emit_panel(&super::panel_ipc::PanelEvent::ChipState { label });
        }
    }

    /// Summarize the active tab into this conversation (D-07/D-08).
    /// Every guard is re-checked host-side; a disabled state is a
    /// no-op (the button already shows the reason).
    fn request_summary(&self, from_keyboard: bool) {
        use crate::acp::client::{ActiveTabContext, build_summary_prompt};
        if self.summarize_reason().is_some() {
            self.emit_summarize_state();
            return;
        }
        let chip = self.chip_label();
        let (hub, socket, runtime, tab, context) = {
            let state = self.0.lock().unwrap();
            if state.kind == WindowKind::Private {
                return;
            }
            let Some(tab) = state.model.active_tab() else {
                return;
            };
            let context = ActiveTabContext::Normal {
                id: tab.id,
                title: tab.title.clone(),
                url: tab.url.clone(),
            };
            (
                state.bridge_hub.clone(),
                state.bridge_socket.clone(),
                state.runtime.clone(),
                tab.id,
                context,
            )
        };
        let (Some(hub), Some(socket), Some(runtime)) = (hub, socket, runtime) else {
            return;
        };
        let chip_label = chip.unwrap_or_else(|| tr("No page attached").into());
        self.0.lock().unwrap().connection.mark_conversation();
        let prompt_text = build_summary_prompt(tab, &context, &system_language());
        let was_open = self.0.lock().unwrap().panel_open;
        if !was_open {
            self.toggle_panel_from(
                Some(true),
                if from_keyboard {
                    PanelOpener::SummarizeKeyboard
                } else {
                    PanelOpener::SummarizeClick
                },
            );
        }
        let requested = super::panel_ipc::PanelEvent::SummaryRequested { chip_label };
        self.record_chat(&requested, true);
        self.save_chat();
        self.show_panel(&requested);
        let retry_text = prompt_text.clone();
        if !self.prompt_agent(
            &hub,
            &socket,
            &runtime,
            prompt_text,
            super::bridge::TurnKind::Summary,
        ) {
            self.0.lock().unwrap().last_failed_prompt =
                Some((retry_text, super::bridge::TurnKind::Summary));
            self.emit_error("connection_lost", None);
        }
    }

    fn make_acp_client(
        &self,
        hub: &super::bridge::ConversationHub,
        socket: &std::path::Path,
        runtime: &tokio::runtime::Handle,
    ) -> Option<crate::acp::client::AcpClient> {
        use crate::acp::client::AcpConfig;
        let workdir = crate::acp::agent::lume_workdir().ok()?;
        let wake: Option<Arc<dyn Fn() + Send + Sync>> = Some(Arc::new(wake_loop));
        let def = self.active_agent_def();
        let agent_display_name = def.display_name.clone();
        let (resume, model, read_only) = {
            let mut state = self.0.lock().unwrap();
            state.acp_client_agent = Some((def.id.clone(), def.display_name.clone()));
            let resume = state
                .chat
                .as_ref()
                .filter(|_| state.resume_chat)
                .and_then(|c| c.session_id.clone());
            let model = state.picked_models.get(&def.id).map(|m| m.value.clone());
            (resume, model, state.pending_read_only)
        };
        let client = crate::acp::client::AcpClient::new(
            runtime,
            def,
            AcpConfig {
                workdir,
                bridge_socket: socket.to_path_buf(),
                bridge_token: String::new(),
                lume_mcp_path: None,
                hub: Some(hub.clone()),
                wake,
                cancel_escalation: Duration::from_secs(5),
                resume,
                model,
                app_data_dir: None,
                key_store: None,
            },
        );
        if let Some(conv) = client.conversation() {
            hub.set_agent_name(conv, agent_display_name);
            if read_only {
                hub.set_read_only(conv, true);
            }
        }
        Some(client)
    }

    /// Drain ACP events and bridge tool lines into the panel (main
    /// loop, beside confirm_rx). Both streams carry the shared panel
    /// sequence stamped at enqueue; the merged batch is processed in
    /// strict sequence order so tool lines land between the text
    /// flushes that preceded and follow the call.
    fn drain_acp_events(&self) {
        use crate::acp::client::AcpEvent;
        enum Item {
            Acp(AcpEvent),
            Tool(super::bridge::ToolLineEvent),
        }
        impl Item {
            fn seq(&self) -> u64 {
                match self {
                    Item::Acp(ev) => ev.seq(),
                    Item::Tool(ev) => ev.seq,
                }
            }
        }
        let (mut items, ended, parts) = {
            let state = self.0.lock().unwrap();
            let Some(client) = &state.acp_client else {
                return;
            };
            // Read before draining: an event sent just before the end
            // must not be dropped with the client.
            let ended = client.is_ended();
            let mut items: Vec<Item> = Vec::new();
            while let Ok(ev) = client.try_recv() {
                items.push(Item::Acp(ev));
            }
            let parts = (
                state.bridge_hub.clone(),
                state.bridge_socket.clone(),
                state.runtime.clone(),
                client.conversation(),
            );
            (items, ended, parts)
        };
        let (hub, _, _, conversation) = &parts;
        if let (Some(hub), Some(conversation)) = (hub, conversation) {
            for ev in hub.drain_tool_lines(*conversation) {
                items.push(Item::Tool(ev));
            }
        }
        items.sort_by_key(Item::seq);
        let mut saw_exit = false;
        let mut saw_terminal = false;
        for item in items {
            // Tool lines share the stopped-turn suppression: a stale
            // line must never land in the next reply.
            if let Item::Tool(ev) = &item {
                let suppress = {
                    let state = self.0.lock().unwrap();
                    ev.seq <= state.acp_runs.seq_floor || state.acp_runs.is_stale_text()
                };
                if suppress {
                    continue;
                }
                let panel_ev = super::panel_ipc::PanelEvent::ToolLine {
                    seq: ev.seq,
                    call_id: ev.call_id,
                    phrase: ev.phrase.clone(),
                    done_phrase: ev.done_phrase.clone(),
                    state: match ev.state {
                        super::bridge::ToolLineState::Running => "running".into(),
                        super::bridge::ToolLineState::Done => "done".into(),
                        super::bridge::ToolLineState::Failed => "failed".into(),
                    },
                };
                self.emit_panel(&panel_ev);
                continue;
            }
            let Item::Acp(ev) = item else { unreachable!() };
            if let AcpEvent::SessionReady {
                session_id, models, ..
            } = ev
            {
                let mut state = self.0.lock().unwrap();
                state.resume_chat = false;
                if let Some(client) = &mut state.acp_client {
                    client.session_id = Some(session_id.clone());
                }
                if let Some(chat) = &mut state.chat {
                    chat.session_id = Some(session_id);
                }
                drop(state);
                self.save_chat();
                self.on_models(models, false);
                continue;
            }
            if let AcpEvent::ModelsChanged { models, .. } = ev {
                self.on_models(models, true);
                continue;
            }
            // No reply is waited for: the agent starts to list its models,
            // and the list itself shows that.
            if matches!(ev, AcpEvent::StartingPhase { .. })
                && !self.0.lock().unwrap().acp_runs.running()
            {
                continue;
            }
            let ev_seq = ev.seq();
            let terminal = matches!(
                ev,
                AcpEvent::TurnFinished { .. }
                    | AcpEvent::TurnStopped { .. }
                    | AcpEvent::AgentError { .. }
                    | AcpEvent::AgentExited { .. }
            );
            let fresh_process = matches!(
                ev,
                AcpEvent::TurnStopped { killed: true, .. } | AcpEvent::AgentExited { .. }
            );
            if matches!(ev, AcpEvent::AgentExited { .. }) {
                saw_exit = true;
            }
            if terminal {
                saw_terminal = true;
                let mut state = self.0.lock().unwrap();
                state.acp_runs.seq_floor = state.acp_runs.seq_floor.max(ev_seq);
            }
            // A late end from an older turn must not flip the panel out
            // of a newer prompt already sent (e.g. during Stopping).
            let suppress = {
                let mut state = self.0.lock().unwrap();
                if matches!(ev, AcpEvent::AgentError { .. }) {
                    // `Try again` on its card resends this prompt.
                    state.last_failed_prompt = state.acp_runs.texts.front().cloned();
                }
                if terminal {
                    state.acp_runs.on_terminal()
                } else {
                    state.acp_runs.is_stale_text() || ev_seq <= state.acp_runs.seq_floor
                }
            };
            if fresh_process {
                self.0.lock().unwrap().acp_runs.new_line_pending = true;
            }
            if suppress {
                continue;
            }
            if let AcpEvent::AgentError { code, reason, .. } = &ev {
                self.emit_error(code, reason.clone());
                if code == "lume_api:auth" {
                    // The process holds the refused key. End it: the next
                    // message starts with the saved key and resumes the chat.
                    saw_exit = true;
                    let mut state = self.0.lock().unwrap();
                    state.resume_chat = state.chat.as_ref().is_some_and(|c| c.session_id.is_some());
                }
                continue;
            }
            if let AcpEvent::AgentExited { .. } = &ev {
                let agent_name = self.current_agent().1;
                let card = crash_card_data(&agent_name);
                self.emit_panel(&super::panel_ipc::PanelEvent::ErrorCard {
                    kind: card.kind.to_string(),
                    heading: card.heading,
                    body: card.body,
                    reason: card.reason,
                    primary_label: card.primary_label,
                    link_url: None,
                    link_label: None,
                });
                continue;
            }
            let replied = if let AcpEvent::AssistantMarkdown {
                complete: true,
                nodes,
                ..
            } = &ev
            {
                let plain = crate::acp::markdown::plain_text_of(nodes);
                let collapsed: String = plain.split_whitespace().collect::<Vec<_>>().join(" ");
                let agent_name = self.current_agent().1;
                Some(trf(
                    "{agent} replied. {text}",
                    &[("agent", agent_name.as_str()), ("text", &collapsed)],
                ))
            } else {
                None
            };
            let panel_ev = match ev {
                AcpEvent::AssistantMarkdown {
                    seq,
                    message_id,
                    complete,
                    nodes,
                } => super::panel_ipc::PanelEvent::AssistantMarkdown {
                    seq,
                    message_id,
                    complete,
                    nodes,
                },
                AcpEvent::StartingPhase { text, .. } => {
                    super::panel_ipc::PanelEvent::StartingPhase { text }
                }
                AcpEvent::TurnFinished { stop_reason, .. } => {
                    super::panel_ipc::PanelEvent::TurnFinished { stop_reason }
                }
                AcpEvent::TurnStopped { killed, .. } => {
                    super::panel_ipc::PanelEvent::TurnStopped { killed }
                }
                AcpEvent::SystemLine { text, .. } => super::panel_ipc::PanelEvent::SystemLine {
                    text,
                    allow_line_id: None,
                },
                AcpEvent::AgentError { .. }
                | AcpEvent::AgentExited { .. }
                | AcpEvent::SessionReady { .. }
                | AcpEvent::ModelsChanged { .. } => {
                    unreachable!("handled above")
                }
            };
            self.emit_panel(&panel_ev);
            if let Some(text) = replied {
                self.emit_panel(&super::panel_ipc::PanelEvent::AgentReplied { text });
            }
        }
        if saw_terminal {
            self.emit_summarize_state();
            self.save_chat();
        }
        if ended || saw_exit {
            let (client, leftovers) = {
                let mut state = self.0.lock().unwrap();
                let leftovers = state.acp_runs.take_leftovers_reset();
                state.acp_client_agent = None;
                (state.acp_client.take(), leftovers)
            };
            if let Some(client) = client {
                client.shutdown();
                drop(client);
                // Its open question died with it. Read-only stays: the
                // leftover prompts below relaunch on their own.
                self.emit_gate_waiting(false);
                self.emit_agent_status_if_changed(false);
            }
            // Prompts still outstanding when the process died (sent
            // during Stopping, then escalation kill/crash) are not
            // lost: relaunch them once on a fresh process.
            if !leftovers.is_empty() {
                let (Some(hub), Some(socket), Some(runtime), _) = parts else {
                    return;
                };
                let mut new_client = self.make_acp_client(&hub, &socket, &runtime);
                let mut fresh_line = false;
                for (text, kind) in leftovers {
                    let Some(c) = new_client.as_ref() else {
                        break;
                    };
                    if c.prompt_kind(text.clone(), kind) {
                        let mut state = self.0.lock().unwrap();
                        state.acp_runs.on_send(text, kind);
                        fresh_line |= std::mem::take(&mut state.acp_runs.new_line_pending);
                    } else {
                        new_client = None;
                        break;
                    }
                }
                if let Some(c) = new_client {
                    self.0.lock().unwrap().acp_client = Some(c);
                }
                if fresh_line {
                    self.emit_panel(&super::panel_ipc::PanelEvent::NewConversationStarted);
                }
            }
        }
    }

    fn emit_read_only_state(&self, on: bool) {
        self.emit_panel(&super::panel_ipc::PanelEvent::ReadOnlyState { on });
    }

    fn emit_agent_status_if_changed(&self, force: bool) {
        let cur = {
            let state = self.0.lock().unwrap();
            match (
                state.bridge_hub.as_ref(),
                state
                    .acp_client
                    .as_ref()
                    .filter(|c| !c.is_ended())
                    .and_then(|c| c.conversation()),
            ) {
                (Some(hub), Some(conv)) => hub.agent_status(conv),
                _ => super::bridge::AgentStatus::hidden(),
            }
        };
        let should_send = {
            let mut state = self.0.lock().unwrap();
            if force || state.last_agent_status.as_ref() != Some(&cur) {
                state.last_agent_status = Some(cur.clone());
                true
            } else {
                false
            }
        };
        if should_send {
            self.emit_panel(&super::panel_ipc::PanelEvent::AgentStatus {
                state: cur.state,
                tab: cur.tab,
                step: cur.step,
            });
        }
    }

    /// Spawn a background read of the newest 300 audit entries (never blocks
    /// the main thread). Throttled to at most once per second unless `force`.
    fn refresh_audit_log(&self, force: bool) {
        let (log, version, tx) = {
            let mut state = self.0.lock().unwrap();
            if !state.audit_open || state.audit_in_flight {
                return;
            }
            let Some(hub) = state.bridge_hub.as_ref() else {
                if force {
                    state.audit_last_sent_at = Some(Instant::now());
                    drop(state);
                    self.emit_panel(&super::panel_ipc::PanelEvent::AuditLog {
                        entries: Vec::new(),
                    });
                }
                return;
            };
            let version = hub.audit_version();
            if !force {
                if version == state.audit_last_sent_version {
                    return;
                }
                if state
                    .audit_last_sent_at
                    .is_some_and(|t| t.elapsed() < Duration::from_secs(1))
                {
                    return;
                }
            }
            let Some(log) = hub.audit_log() else {
                state.audit_last_sent_version = version;
                state.audit_last_sent_at = Some(Instant::now());
                drop(state);
                self.emit_panel(&super::panel_ipc::PanelEvent::AuditLog {
                    entries: Vec::new(),
                });
                return;
            };
            state.audit_in_flight = true;
            (log, version, state.audit_tx.clone())
        };
        std::thread::spawn(move || {
            let entries = log.recent(300).unwrap_or_default();
            let _ = tx.send((version, entries));
            wake_loop();
        });
    }

    fn poll_audit_log(&self) {
        let mut latest: Option<(u64, Vec<super::audit::AuditEntry>)> = None;
        let open = {
            let mut state = self.0.lock().unwrap();
            while let Ok(item) = state.audit_rx.try_recv() {
                latest = Some(item);
                state.audit_in_flight = false;
            }
            if let Some((ver, _)) = &latest {
                state.audit_last_sent_version = *ver;
                state.audit_last_sent_at = Some(Instant::now());
            }
            state.audit_open
        };
        if open && let Some((_, entries)) = latest {
            self.emit_panel(&super::panel_ipc::PanelEvent::AuditLog { entries });
        }
        if open {
            self.refresh_audit_log(false);
        }
    }

    /// Drain finished; summarize availability follows the turn state.
    fn emit_gate_state(&self) {
        let (hub, conversation, pending_ro) = {
            let state = self.0.lock().unwrap();
            (
                state.bridge_hub.clone(),
                state.acp_client.as_ref().and_then(|c| c.conversation()),
                state.pending_read_only,
            )
        };
        let (waiting, read_only) = match (&hub, conversation) {
            (Some(hub), Some(c)) => (hub.gate_waiting(c), hub.is_read_only(c)),
            _ => (false, pending_ro),
        };
        self.emit_gate_waiting(waiting);
        self.emit_read_only_state(read_only);
        self.emit_agent_status_if_changed(true);
        if let (Some(hub), Some(c)) = (hub, conversation)
            && let Some(vis) = hub.gate_visible(c)
        {
            self.emit_panel(&super::panel_ipc::PanelEvent::PermissionAsked {
                pending_id: vis.pending_id,
                agent: self.current_agent().1.to_string(),
                verb: gate_verb(&vis.tool, &vis.kind),
                tab_title: vis.title,
                host: vis.host,
                kind: vis.kind,
                target: vis.target,
                can_remember: vis.can_remember,
            });
        }
    }

    /// Drain D-03 / Phase 5 gate notifications for this window's conversation
    /// (the conversation's own window owns its questions).
    fn drain_gate_events(&self) {
        let (hub, conversation) = {
            let state = self.0.lock().unwrap();
            (
                state.bridge_hub.clone(),
                state.acp_client.as_ref().and_then(|c| c.conversation()),
            )
        };
        let (Some(hub), Some(conversation)) = (hub, conversation) else {
            return;
        };
        let notifications = hub.drain_gate_notifications(conversation);
        if notifications.is_empty() {
            return;
        }
        let agent = self.current_agent().1.to_string();
        for n in notifications {
            match n {
                super::bridge::GateNotification::Asked {
                    pending_id,
                    tool,
                    title,
                    host,
                    kind,
                    target,
                    can_remember,
                } => {
                    self.emit_panel(&super::panel_ipc::PanelEvent::PermissionAsked {
                        pending_id,
                        agent: agent.clone(),
                        verb: gate_verb(&tool, &kind),
                        tab_title: title,
                        host,
                        kind,
                        target,
                        can_remember,
                    });
                }
                super::bridge::GateNotification::Resolved { pending_id } => {
                    self.emit_panel(&super::panel_ipc::PanelEvent::PermissionResolved {
                        pending_id,
                    });
                }
                super::bridge::GateNotification::TabClosed => {
                    self.emit_panel(&super::panel_ipc::PanelEvent::SystemLine {
                        text: tr("That tab was closed, so nothing changed.").into(),
                        allow_line_id: None,
                    });
                }
                super::bridge::GateNotification::NoAnswerLine {
                    line_id,
                    title,
                    expired,
                    ..
                } => {
                    let text = if expired {
                        "{agent} didn't change “{title}” because there was no answer in time."
                    } else {
                        "You didn't allow {agent} to change “{title}”."
                    };
                    let text = trf(text, &[("agent", &agent), ("title", &title)]);
                    self.emit_panel(&super::panel_ipc::PanelEvent::SystemLine {
                        text,
                        allow_line_id: Some(line_id),
                    });
                }
            }
        }
        self.emit_gate_waiting(hub.gate_waiting(conversation));
        self.emit_tabs();
    }

    fn emit_gate_waiting(&self, waiting: bool) {
        self.emit_panel(&super::panel_ipc::PanelEvent::GateWaiting { waiting });
        self.emit(&super::chrome_ipc::ChromeEvent::PanelWaitingChanged { waiting });
    }

    // ---- command dispatch ----

    fn handle_command(&self, cmd: ChromeCommand) {
        match cmd {
            // Events emitted before chrome.js ran were dropped: resend all state.
            ChromeCommand::Ready => {
                {
                    let mut state = self.0.lock().unwrap();
                    state.bookmark_sent = None;
                    state.bookmarks_bar_sent = None;
                }
                let settings = settings_snapshot();
                self.emit_chrome_appearance(&settings);
                self.emit_tabs();
                self.emit_active();
                self.emit_external_access();
                let (open, fullscreen, side, side_bm_open) = {
                    let state = self.0.lock().unwrap();
                    (
                        state.panel_shown(),
                        state.window_fullscreen,
                        state.effective_layout() == TabLayout::Side,
                        state.bookmarks_side_open,
                    )
                };
                self.emit(&ChromeEvent::PanelOpenChanged { open });
                self.emit(&ChromeEvent::WindowFullscreenChanged { fullscreen });
                self.emit(&ChromeEvent::LayoutChanged { side });
                self.emit(&ChromeEvent::BookmarksSideOpen { open: side_bm_open });
                let (bar_visible, bar_items) = fetch_bookmarks_bar_state();
                self.sync_bookmarks_bar(bar_visible, &bar_items);
                #[cfg(target_os = "macos")]
                {
                    {
                        let mut state = self.0.lock().unwrap();
                        state.blocker_sent = None;
                        state.downloads_sent = None;
                    }
                    self.emit_blocker_state();
                    self.emit_extensions(super::extensions::buttons());
                }
            }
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
                    self.take_over(id);
                    #[cfg(windows)]
                    self.with_cloned_webview2(id, |wv| {
                        super::windows::webview_go_back(wv);
                    });
                    #[cfg(not(windows))]
                    self.with_page(id, |v| {
                        let _ = v.go_back();
                    });
                }
            }
            ChromeCommand::Forward => {
                if let Some(id) = self.active_id() {
                    self.take_over(id);
                    #[cfg(windows)]
                    self.with_cloned_webview2(id, |wv| {
                        super::windows::webview_go_forward(wv);
                    });
                    #[cfg(not(windows))]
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
            ChromeCommand::PinTab { tab_id, to_index } => {
                self.pin_tab(TabId(tab_id), to_index);
            }
            ChromeCommand::UnpinTab { tab_id, to_index } => {
                self.unpin_tab(TabId(tab_id), to_index);
            }
            ChromeCommand::TogglePinTab => self.toggle_pin_active(),
            ChromeCommand::ReturnToPin { tab_id } => self.return_to_pin(TabId(tab_id)),
            ChromeCommand::MoveToGroup { tab_id, group_id } => {
                self.move_tab_to_group(TabId(tab_id), GroupId(group_id));
            }
            ChromeCommand::UngroupTab { tab_id } => {
                self.ungroup_tab(TabId(tab_id));
            }
            ChromeCommand::RenameGroup { group_id, name } => {
                self.rename_group(GroupId(group_id), &name);
            }
            ChromeCommand::SetGroupColor { group_id, color } => {
                if let Some(color) = GroupColor::from_wire(&color) {
                    self.set_group_color(GroupId(group_id), color);
                }
            }
            ChromeCommand::ToggleGroupCollapsed { group_id } => {
                self.toggle_group_collapsed(GroupId(group_id));
            }
            #[cfg(target_os = "macos")]
            ChromeCommand::TabContextMenu { tab_id, rect } => {
                use wry::WebViewExtMacOS;
                let target = {
                    let state = self.0.lock().unwrap();
                    let Some(tab) = state.model.get(TabId(tab_id)) else {
                        return;
                    };
                    let can_pin = can_pin_in_window(state.kind, state.writer_tx.is_some())
                        && tab.owner.is_user()
                        && !is_lume_tab(tab)
                        && is_http_url(&tab.url)
                        && tab.pin.is_none();
                    let return_host = tab
                        .pin
                        .as_ref()
                        .filter(|p| pin_page_differs(&p.url, &tab.url))
                        .map(|p| pin_host(&p.url));
                    let info = TabMenuInfo {
                        tab_id,
                        is_agent: !tab.owner.is_user(),
                        is_pinned: tab.pin.is_some(),
                        can_pin,
                        return_host,
                        current_group: tab.group.map(|g| g.0),
                        groups: state
                            .model
                            .groups()
                            .iter()
                            .map(|g| (g.id.0, g.name.clone()))
                            .collect(),
                    };
                    match (state.chrome.as_ref(), state.window.as_ref()) {
                        (Some(chrome), Some(win)) => Some((chrome.webview(), win.id(), info)),
                        _ => None,
                    }
                };
                if let Some((toolbar, win_id, info)) = target {
                    let toolbar = objc2::rc::Retained::into_super(toolbar);
                    super::tab_menu::show_tab_menu(toolbar, rect, win_id, info);
                }
            }
            #[cfg(target_os = "macos")]
            ChromeCommand::GroupContextMenu { group_id, rect } => {
                use wry::WebViewExtMacOS;
                let target = {
                    let state = self.0.lock().unwrap();
                    let Some(color) = state
                        .model
                        .groups()
                        .iter()
                        .find(|g| g.id == GroupId(group_id))
                        .map(|g| g.color)
                    else {
                        return;
                    };
                    match (state.chrome.as_ref(), state.window.as_ref()) {
                        (Some(chrome), Some(win)) => Some((chrome.webview(), win.id(), color)),
                        _ => None,
                    }
                };
                if let Some((toolbar, win_id, color)) = target {
                    let toolbar = objc2::rc::Retained::into_super(toolbar);
                    super::tab_menu::show_group_menu(toolbar, rect, win_id, group_id, color);
                }
            }
            #[cfg(windows)]
            ChromeCommand::TabContextMenu { tab_id, rect } => {
                use tao::platform::windows::WindowExtWindows;
                let target = {
                    let state = self.0.lock().unwrap();
                    let Some(tab) = state.model.get(TabId(tab_id)) else {
                        return;
                    };
                    let can_pin = can_pin_in_window(state.kind, state.writer_tx.is_some())
                        && tab.owner.is_user()
                        && !is_lume_tab(tab)
                        && is_http_url(&tab.url);
                    let return_host = tab
                        .pin
                        .as_ref()
                        .filter(|p| pin_page_differs(&p.url, &tab.url))
                        .map(|p| pin_host(&p.url));
                    let info = TabMenuInfo {
                        tab_id,
                        is_agent: !tab.owner.is_user(),
                        is_pinned: tab.pin.is_some(),
                        can_pin,
                        return_host,
                        current_group: tab.group.map(|g| g.0),
                        groups: state
                            .model
                            .groups()
                            .iter()
                            .map(|g| (g.id.0, g.name.clone()))
                            .collect(),
                    };
                    state
                        .window
                        .as_ref()
                        .map(|win| (win.hwnd(), win.id(), info))
                };
                if let Some((hwnd, win_id, info)) = target {
                    super::tab_menu::show_tab_menu(hwnd, rect, win_id, info);
                }
            }
            #[cfg(windows)]
            ChromeCommand::GroupContextMenu { group_id, rect } => {
                use tao::platform::windows::WindowExtWindows;
                let target = {
                    let state = self.0.lock().unwrap();
                    let Some(color) = state
                        .model
                        .groups()
                        .iter()
                        .find(|g| g.id == GroupId(group_id))
                        .map(|g| g.color)
                    else {
                        return;
                    };
                    state
                        .window
                        .as_ref()
                        .map(|win| (win.hwnd(), win.id(), color))
                };
                if let Some((hwnd, win_id, color)) = target {
                    super::tab_menu::show_group_menu(hwnd, rect, win_id, group_id, color);
                }
            }
            #[cfg(not(any(target_os = "macos", windows)))]
            ChromeCommand::TabContextMenu { .. } | ChromeCommand::GroupContextMenu { .. } => {}
            ChromeCommand::PreviousTab => self.step_tab(false),
            ChromeCommand::NextTab => self.step_tab(true),
            ChromeCommand::ZoomIn => self.zoom_step(true),
            ChromeCommand::ZoomOut => self.zoom_step(false),
            ChromeCommand::SetZoom { percent } => {
                if let Some(id) = self.active_id() {
                    self.set_zoom(id, percent);
                }
            }
            ChromeCommand::TogglePanel => self.toggle_panel_from(None, PanelOpener::Balloon),
            ChromeCommand::SummarizeClicked => self.request_summary(false),
            #[cfg(target_os = "macos")]
            ChromeCommand::ExtensionClicked { id, rect } => {
                use wry::WebViewExtMacOS;
                let (toolbar, side) = {
                    let state = self.0.lock().unwrap();
                    (
                        state.chrome.as_ref().map(|c| c.webview()),
                        state.effective_layout() == TabLayout::Side,
                    )
                };
                if let Some(toolbar) = toolbar {
                    let toolbar = objc2::rc::Retained::into_super(toolbar);
                    super::extensions::click(&id, toolbar, rect, side);
                }
            }
            #[cfg(target_os = "macos")]
            ChromeCommand::ExtensionsMenu { rect } => {
                use wry::WebViewExtMacOS;
                let (toolbar, side) = {
                    let state = self.0.lock().unwrap();
                    (
                        state.chrome.as_ref().map(|c| c.webview()),
                        state.effective_layout() == TabLayout::Side,
                    )
                };
                if let Some(toolbar) = toolbar {
                    super::extensions::show_menu(
                        objc2::rc::Retained::into_super(toolbar),
                        rect,
                        side,
                    );
                }
            }
            #[cfg(target_os = "macos")]
            ChromeCommand::DownloadsMenu { rect } => {
                use wry::WebViewExtMacOS;
                let (toolbar, side, private) = {
                    let state = self.0.lock().unwrap();
                    (
                        state.chrome.as_ref().map(|c| c.webview()),
                        state.effective_layout() == TabLayout::Side,
                        state.kind == WindowKind::Private,
                    )
                };
                if let Some(toolbar) = toolbar {
                    let toolbar = objc2::rc::Retained::into_super(toolbar);
                    super::downloads::show_menu(toolbar, rect, side, private);
                }
            }
            #[cfg(windows)]
            ChromeCommand::DownloadsMenu { rect } => {
                use tao::platform::windows::WindowExtWindows;
                let target = {
                    let state = self.0.lock().unwrap();
                    state.window.as_ref().map(|w| {
                        (
                            w.hwnd(),
                            state.effective_layout() == TabLayout::Side,
                            state.kind == WindowKind::Private,
                        )
                    })
                };
                if let Some((hwnd, side, private)) = target {
                    super::downloads::show_menu(hwnd, rect, side, private);
                }
            }
            #[cfg(windows)]
            ChromeCommand::AppMenu { rect } => {
                use tao::platform::windows::WindowExtWindows;
                let target = {
                    let state = self.0.lock().unwrap();
                    state
                        .window
                        .as_ref()
                        .map(|w| (w.hwnd(), state.effective_layout() == TabLayout::Side))
                };
                if let Some((hwnd, side)) = target {
                    super::windows::queue_app_menu(hwnd, rect, side);
                }
            }
            #[cfg(not(windows))]
            ChromeCommand::AppMenu { .. } => {}
            #[cfg(not(target_os = "macos"))]
            ChromeCommand::ExtensionClicked { .. } | ChromeCommand::ExtensionsMenu { .. } => {}
            #[cfg(not(any(target_os = "macos", windows)))]
            ChromeCommand::DownloadsMenu { .. } => {}
            ChromeCommand::ToggleBlocker =>
            {
                #[cfg(target_os = "macos")]
                if let Some(id) = self.active_id() {
                    let private = self.0.lock().unwrap().kind == WindowKind::Private;
                    let url = self.tab_url(id);
                    if private {
                        super::adblock::toggle_private(&url);
                        self.reload_tab(id);
                    } else if let Some(site) = super::adblock::site_of(&url)
                        && let Some(blocked) = super::adblock::status(&url, false)
                    {
                        let settings = settings_snapshot();
                        let mut list = settings.ads_allowed_sites.clone();
                        if blocked {
                            list.push(site);
                            list.sort();
                            list.dedup();
                        } else {
                            list.retain(|s| !super::sleep::site_matches(&site, s));
                        }
                        let turn_on = !settings.block_ads && !blocked;
                        if update_settings(|s| {
                            if turn_on {
                                s.block_ads = true;
                            }
                            s.set("ads_allowed_sites", serde_json::json!(list));
                        }) {
                            self.reload_tab(id);
                        }
                    }
                }
            }
            ChromeCommand::ToggleShortcuts => self.toggle_cheat_sheet(),
            ChromeCommand::CloseShortcuts => self.close_cheat_sheet(),
            ChromeCommand::AddressFocusChanged { focused } => {
                self.0.lock().unwrap().address_focused = focused;
                if !focused {
                    self.close_suggestions();
                }
            }
            ChromeCommand::DragWindow => self.drag_window(),
            ChromeCommand::TitlebarDoubleClick => self.titlebar_double_click(),
            ChromeCommand::ToggleTabLayout => self.toggle_tab_layout(),
            ChromeCommand::ToggleBookmark => self.toggle_bookmark(),
            ChromeCommand::ToggleBookmarksBar => self.toggle_bookmarks_bar(),
            ChromeCommand::SetBookmarksSideOpen { open } => self.set_bookmarks_side_open(open),
            ChromeCommand::OpenBookmarks => self.open_page_section(Section::Bookmarks),
            ChromeCommand::BookmarkOpen { id, new_tab } => self.open_bookmark_by_id(id, new_tab),
            #[cfg(target_os = "macos")]
            ChromeCommand::BookmarkFolderMenu { id, rect } => {
                use wry::WebViewExtMacOS;
                let bookmarks = super::library::shared().bookmarks();
                let target = {
                    let state = self.0.lock().unwrap();
                    match (state.chrome.as_ref(), state.window.as_ref()) {
                        (Some(chrome), Some(win)) => Some((chrome.webview(), win.id())),
                        _ => None,
                    }
                };
                if let Some((toolbar, win_id)) = target {
                    let toolbar = objc2::rc::Retained::into_super(toolbar);
                    super::bookmarks_menu::show_folder_menu(toolbar, rect, win_id, id, bookmarks);
                }
            }
            #[cfg(target_os = "macos")]
            ChromeCommand::BookmarkOverflowMenu { ids, rect } => {
                use wry::WebViewExtMacOS;
                let bookmarks = super::library::shared().bookmarks();
                let target = {
                    let state = self.0.lock().unwrap();
                    match (state.chrome.as_ref(), state.window.as_ref()) {
                        (Some(chrome), Some(win)) => Some((chrome.webview(), win.id())),
                        _ => None,
                    }
                };
                if let Some((toolbar, win_id)) = target {
                    let toolbar = objc2::rc::Retained::into_super(toolbar);
                    super::bookmarks_menu::show_overflow_menu(
                        toolbar, rect, win_id, ids, bookmarks,
                    );
                }
            }
            #[cfg(target_os = "macos")]
            ChromeCommand::BookmarkContextMenu { id, rect } => {
                use wry::WebViewExtMacOS;
                let Some(bm) = super::library::shared().bookmark(id) else {
                    return;
                };
                let target = {
                    let state = self.0.lock().unwrap();
                    match (state.chrome.as_ref(), state.window.as_ref()) {
                        (Some(chrome), Some(win)) => Some((chrome.webview(), win.id())),
                        _ => None,
                    }
                };
                if let Some((toolbar, win_id)) = target {
                    let toolbar = objc2::rc::Retained::into_super(toolbar);
                    super::bookmarks_menu::show_context_menu(
                        toolbar,
                        rect,
                        win_id,
                        id,
                        bm.url.is_none(),
                    );
                }
            }
            #[cfg(windows)]
            ChromeCommand::BookmarkFolderMenu { id, rect } => {
                use tao::platform::windows::WindowExtWindows;
                let bookmarks = super::library::shared().bookmarks();
                let target = self
                    .0
                    .lock()
                    .unwrap()
                    .window
                    .as_ref()
                    .map(|win| (win.hwnd(), win.id()));
                if let Some((hwnd, win_id)) = target {
                    super::bookmarks_menu::show_folder_menu(hwnd, rect, win_id, id, bookmarks);
                }
            }
            #[cfg(windows)]
            ChromeCommand::BookmarkOverflowMenu { ids, rect } => {
                use tao::platform::windows::WindowExtWindows;
                let bookmarks = super::library::shared().bookmarks();
                let target = self
                    .0
                    .lock()
                    .unwrap()
                    .window
                    .as_ref()
                    .map(|win| (win.hwnd(), win.id()));
                if let Some((hwnd, win_id)) = target {
                    super::bookmarks_menu::show_overflow_menu(hwnd, rect, win_id, ids, bookmarks);
                }
            }
            #[cfg(windows)]
            ChromeCommand::BookmarkContextMenu { id, rect } => {
                use tao::platform::windows::WindowExtWindows;
                let Some(bm) = super::library::shared().bookmark(id) else {
                    return;
                };
                let target = self
                    .0
                    .lock()
                    .unwrap()
                    .window
                    .as_ref()
                    .map(|win| (win.hwnd(), win.id()));
                if let Some((hwnd, win_id)) = target {
                    super::bookmarks_menu::show_context_menu(
                        hwnd,
                        rect,
                        win_id,
                        id,
                        bm.url.is_none(),
                    );
                }
            }
            #[cfg(not(any(target_os = "macos", windows)))]
            ChromeCommand::BookmarkFolderMenu { .. }
            | ChromeCommand::BookmarkOverflowMenu { .. }
            | ChromeCommand::BookmarkContextMenu { .. } => {}
            ChromeCommand::OpenHistory => self.open_page_section(Section::History),
            ChromeCommand::OpenDownloads => self.open_page_section(Section::Downloads),
            ChromeCommand::OpenSettings => self.open_page_section(Section::Settings),
            ChromeCommand::Suggest { id, text } => self.handle_suggest(id, text),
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
            ShortcutAction::SummarizeThisPage => self.request_summary(true),
            ShortcutAction::ToggleAgentChat => self.toggle_panel_from(None, PanelOpener::Shortcut),
            ShortcutAction::ToggleTabLayout => self.toggle_tab_layout(),
            ShortcutAction::ToggleBookmark => self.toggle_bookmark(),
            ShortcutAction::TogglePinTab => self.toggle_pin_active(),
            ShortcutAction::ToggleBookmarksBar => self.toggle_bookmarks_bar(),
            ShortcutAction::OpenBookmarks => self.open_page_section(Section::Bookmarks),
            ShortcutAction::OpenHistory => self.open_page_section(Section::History),
            ShortcutAction::OpenDownloads => self.open_page_section(Section::Downloads),
            ShortcutAction::OpenSettings => self.open_page_section(Section::Settings),
        }
    }

    /// Execute one trusted post on the main thread (D-08 rechecked
    /// here immediately before delivery; never wakes a sleeping tab).
    /// macOS delivery is direct NSEvents on the page WKWebView —
    /// no activation, no window raising, no Accessibility.
    #[cfg(not(windows))]
    fn execute_trusted_post(
        &self,
        tab: TabId,
        post: &super::driver::js::TrustedPost,
    ) -> Result<(), super::driver::DriverError> {
        if matches!(post, super::driver::js::TrustedPost::RestoreResponder) {
            #[cfg(target_os = "macos")]
            self.restore_trusted_responder_macos(tab);
            return Ok(());
        }
        let (visible_active, zoom_percent, window, window_id) = {
            let state = self.0.lock().unwrap();
            let tab_state = state.model.get(tab);
            let visible = state.model.active_id() == Some(tab)
                && tab_state.is_some_and(|t| !t.sleeping)
                && state.pages.get(&tab).is_some_and(|pg| pg.view.is_some());
            (
                visible,
                tab_state.map(|t| t.zoom).unwrap_or(100.0),
                state.window.clone(),
                state.window_id.clone(),
            )
        };
        super::driver::js::trusted_gate(true, visible_active)?;
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (post, zoom_percent, window, window_id);
            Err(super::driver::DriverError::TrustedInputUnavailable)
        }
        #[cfg(target_os = "macos")]
        self.execute_trusted_post_macos(tab, post, zoom_percent, window, window_id)
    }

    /// Windows: deliver one trusted post asynchronously through CDP
    /// `Input.dispatchMouseEvent`, `Input.dispatchKeyEvent`, and
    /// `Input.insertText` on the page's own `ICoreWebView2`, off any lock.
    #[cfg(windows)]
    fn execute_trusted_post_windows(
        &self,
        tab: TabId,
        post: &super::driver::js::TrustedPost,
        deadline: Instant,
        reply: std::sync::mpsc::Sender<Result<String, super::driver::DriverError>>,
    ) {
        use super::driver::DriverError;
        use super::driver::js::TrustedPost;
        use wry::WebViewExtWindows;

        if matches!(post, TrustedPost::RestoreResponder) {
            let _ = reply.send(Ok("trusted:posted".into()));
            return;
        }
        let (visible_active, loading, zoom_percent, window, pair) = {
            let state = self.0.lock().unwrap();
            let tab_state = state.model.get(tab);
            let page = state.pages.get(&tab);
            let visible = state.model.active_id() == Some(tab)
                && tab_state.is_some_and(|t| !t.sleeping)
                && page.is_some_and(|pg| pg.view.is_some());
            let loading = tab_state.is_some_and(|t| t.loading)
                || page.is_some_and(|pg| pg.nav_flags.is_loading());
            let pair = page
                .and_then(|pg| pg.view.as_ref())
                .map(|v| (v.webview(), v.controller()));
            (
                visible,
                loading,
                tab_state.map(|t| t.zoom).unwrap_or(100.0),
                state.window.clone(),
                pair,
            )
        };
        if let Err(e) = super::driver::js::trusted_gate(true, visible_active) {
            let _ = reply.send(Err(e));
            return;
        }
        let Some(window) = window else {
            let _ = reply.send(Err(DriverError::TabNotVisible));
            return;
        };
        if !window.is_visible() || window.is_minimized() {
            let _ = reply.send(Err(DriverError::TabNotVisible));
            return;
        }
        if loading {
            let _ = reply.send(Err(DriverError::ActionChanged));
            return;
        }
        let Some((wv, ctrl)) = pair else {
            let _ = reply.send(Err(DriverError::TabNotVisible));
            return;
        };
        super::windows::deliver_trusted_post(
            &wv,
            &ctrl,
            zoom_factor(zoom_percent),
            post,
            deadline,
            reply,
        );
    }

    #[cfg(target_os = "macos")]
    fn execute_trusted_post_macos(
        &self,
        tab: TabId,
        post: &super::driver::js::TrustedPost,
        zoom_percent: f64,
        window: Option<Arc<Window>>,
        window_id: String,
    ) -> Result<(), super::driver::DriverError> {
        use objc2_app_kit::NSResponder;
        use objc2_foundation::NSPoint;
        use tao::platform::macos::WindowExtMacOS;

        use super::driver::DriverError;
        use super::driver::js::TrustedPost;

        let Some(window) = window else {
            return Err(DriverError::TabNotVisible);
        };
        let ns_ptr = window.ns_window() as *const objc2_app_kit::NSWindow;
        if ns_ptr.is_null() {
            return Err(DriverError::TabNotVisible);
        }
        // SAFETY: ns_window() is this window's live NSWindow on the
        // main thread (execute runs only from run_driver_commands).
        let ns_window = unsafe { &*ns_ptr };
        if !ns_window.isVisible() || ns_window.isMiniaturized() {
            return Err(DriverError::TabNotVisible);
        }
        let window_number = ns_window.windowNumber();
        let zoom = zoom_factor(zoom_percent);
        let mut result = Err(DriverError::TabNotFound);
        // Clone the Retained webview and RELEASE the State lock before
        // delivering: WebKit handling of the events can synchronously
        // re-enter wry handlers (alert, ipc, navigation) that lock
        // State — holding it here would deadlock.
        let ran = self.with_cloned_wkwebview(tab, |wv| {
            result = match post {
                TrustedPost::Click { client_x, client_y } => {
                    let (x, y) = super::driver::trusted::webview_point(*client_x, *client_y, zoom);
                    let location = wv.convertPoint_toView(NSPoint::new(x, y), None);
                    super::driver::trusted::deliver_click(wv, window_number, location)
                }
                TrustedPost::Type { .. } | TrustedPost::Backspace => {
                    // Hold first responder on the page until fill_checked
                    // finishes read-back (restored via RestoreResponder), so
                    // async WebKit key handling never leaks into the chat.
                    let current = ns_window.firstResponder().map(ResponderRef);
                    let responder: &NSResponder = wv;
                    let page_ref = ResponderRef(objc2::Message::retain(responder));
                    SAVED_TRUSTED_RESPONDERS.with(|map| {
                        let mut m = map.borrow_mut();
                        let saved = m.remove(&window_id);
                        if let Some(next) = super::driver::trusted::take_responder_for_type(
                            saved, current, page_ref,
                        ) {
                            m.insert(window_id.clone(), next);
                        }
                    });
                    let _ = ns_window.makeFirstResponder(Some(responder));
                    let location = wv.convertPoint_toView(NSPoint::new(0.0, 0.0), None);
                    match post {
                        TrustedPost::Type {
                            text,
                            allow_newline,
                        } => {
                            let filtered =
                                super::driver::trusted::sanitize_trusted_text(text, *allow_newline);
                            super::driver::trusted::deliver_type(
                                wv,
                                window_number,
                                location,
                                &filtered,
                            )
                        }
                        _ => super::driver::trusted::deliver_backspace(wv, window_number, location),
                    }
                }
                TrustedPost::RestoreResponder => Ok(()),
            };
        });
        // `wv` here is the cloned Retained; dropping it after delivery
        // is safe (the State-held webview is untouched).
        if !ran {
            return Err(DriverError::TabNotVisible);
        }
        result
    }

    /// Return keyboard first responder after trusted fill read-back ends, only
    /// if the page webview is still first responder and the window/tab live.
    #[cfg(target_os = "macos")]
    fn restore_trusted_responder_macos(&self, tab: TabId) {
        use objc2_app_kit::NSResponder;
        use tao::platform::macos::WindowExtMacOS;

        let (window_id, window) = {
            let state = self.0.lock().unwrap();
            (state.window_id.clone(), state.window.clone())
        };
        let Some(window) = window else {
            SAVED_TRUSTED_RESPONDERS.with(|m| {
                m.borrow_mut().remove(&window_id);
            });
            return;
        };
        let ns_ptr = window.ns_window() as *const objc2_app_kit::NSWindow;
        if ns_ptr.is_null() {
            SAVED_TRUSTED_RESPONDERS.with(|m| {
                m.borrow_mut().remove(&window_id);
            });
            return;
        }
        // SAFETY: ns_window() is this window's live NSWindow on the main thread.
        let ns_window = unsafe { &*ns_ptr };
        let current = ns_window.firstResponder().map(ResponderRef);
        let mut page_ref = None;
        self.with_cloned_wkwebview(tab, |wv| {
            let responder: &NSResponder = wv;
            page_ref = Some(ResponderRef(objc2::Message::retain(responder)));
        });
        let restore = SAVED_TRUSTED_RESPONDERS.with(|map| {
            let mut m = map.borrow_mut();
            let saved = m.remove(&window_id);
            let (restore, keep) =
                super::driver::trusted::finish_responder_for_type(saved, current, page_ref);
            if let Some(keep) = keep {
                m.insert(window_id.clone(), keep);
            }
            restore
        });
        if let Some(target) = restore {
            let _ = ns_window.makeFirstResponder(Some(&target.0));
        }
    }

    /// Drain queued PageDriver commands on the tao main thread (the
    /// only thread allowed to touch wry). Sleeping tabs are woken
    /// first (D-14) and the command stays pending until the load
    /// settles; trusted posts bypass waking (D-08) and re-check their
    /// gates in `execute_trusted_post`.
    fn run_driver_commands(&self) {
        let diag_loop_seq = crate::diag_tmp::current_loop_seq();
        {
            let mut state = self.0.lock().unwrap();
            state.driver_shared.note_active(state.model.active_id());
            while let Ok(cmd) = state.driver_rx.try_recv() {
                let wait_ms = crate::diag_tmp::ms_now().saturating_sub(cmd.diag_queued_ms);
                let kind = if cmd.tab_cmd.is_some() {
                    "tab_cmd"
                } else if cmd.trusted.is_some() {
                    "trusted"
                } else if cmd.nav.is_some() {
                    "nav"
                } else {
                    "eval"
                };
                crate::diag_tmp::log(format!(
                    "CMD#{} PICKED loop={diag_loop_seq} wait={wait_ms}ms kind={kind} tab={}",
                    cmd.diag_id, cmd.tab.0
                ));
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
        let mut tab_ready: Vec<DriverCommand> = Vec::new();
        for mut p in pending {
            // Expired while queued (sleeping/loading/channel wait): the
            // caller already got Timeout from dispatch, so this command
            // must never reach evaluate_script_with_callback.
            if super::driver::js::deadline_passed(p.cmd.deadline, Instant::now()) {
                let _ = p.cmd.reply.send(Err(super::driver::DriverError::Timeout));
                continue;
            }
            // Execution-time re-validation for bridge commands (Plan
            // 02): generation still current (not revoked), tab still
            // exists here, Close still targets this session's tab, and
            // a sleeping USER tab is refused asleep WITHOUT waking it
            // (no_wake runs before the wake path below). Refused
            // commands are never evaluated. Harness commands carry
            // bridge_ctx=None and behave exactly as before.
            if let Some(ctx) = p.cmd.bridge_ctx {
                // D-03 execution-time re-check: the answer epoch stamped
                // at gate release must still be current (a takeover or
                // close during the wait cannot retroactively authorize).
                let gate_refusal = if ctx.gate_epoch > 0 {
                    let hub = self.0.lock().unwrap().bridge_hub.clone();
                    let stale = match hub {
                        None => false,
                        Some(hub) => match hub.conversation_for(ctx.session) {
                            None => true,
                            Some(conv) => hub.gate_epoch(conv, p.cmd.tab) != ctx.gate_epoch,
                        },
                    };
                    stale.then_some(super::driver::DriverError::GateInvalidated)
                } else {
                    None
                };
                let refusal = gate_refusal.or_else(|| {
                    let state = self.0.lock().unwrap();
                    if let Some(e) = state.driver_shared.bridge_refusal(&ctx) {
                        Some(e)
                    } else if matches!(
                        p.cmd.tab_cmd,
                        Some(super::driver::js::TabCmd::OpenBackground { .. })
                    ) {
                        None // new tab: no target to re-validate yet
                    } else {
                        match state.model.get(p.cmd.tab) {
                            None => Some(super::driver::DriverError::TabNotFound),
                            Some(t) if !agent_may_drive(t) => {
                                Some(super::driver::DriverError::TabNotFound)
                            }
                            Some(t) if ctx.no_wake && t.owner.is_user() && t.sleeping => {
                                Some(super::driver::DriverError::TabAsleep)
                            }
                            Some(t)
                                if (ctx.external
                                    || ctx.access == super::driver::js::BridgeAccess::Close)
                                    && t.owner != super::tabs::TabOwner::Agent(ctx.session) =>
                            {
                                Some(super::driver::DriverError::TabNotFound)
                            }
                            Some(t) if ctx.gate_epoch > 0 && !t.owner.is_user() => {
                                Some(super::driver::DriverError::GateInvalidated)
                            }
                            Some(_) => None,
                        }
                    }
                });
                if let Some(e) = refusal {
                    let _ = p.cmd.reply.send(Err(e));
                    continue;
                }
            }
            if p.cmd.tab_cmd.is_some() {
                tab_ready.push(p.cmd);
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
                    Some(t) if !agent_may_drive(t) => (false, false, false, false),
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
            // Host-side navigation evaluates nothing and must be able to
            // replace a load stuck on a slow server.
            let replaces_load = matches!(
                p.cmd.nav,
                Some(
                    super::driver::js::NavAction::Load(_)
                        | super::driver::js::NavAction::Back
                        | super::driver::js::NavAction::Forward
                )
            );
            if sleeping || loading && !replaces_load {
                crate::diag_tmp::log(format!(
                    "CMD#{} KEPT loop={diag_loop_seq} tab={} sleeping={sleeping} loading={loading} woke={}",
                    p.cmd.diag_id, p.cmd.tab.0, p.woke
                ));
                keep.push(p);
                continue;
            }
            ready.push(p.cmd);
        }
        // Stamp the park clock for bridge commands BEFORE wake/restack
        // so a woken agent tab restacks in this same pass, after
        // wake_tab's sync_visibility (never before it).
        {
            let mut bridge_tabs: Vec<(TabId, u64)> = Vec::new();
            bridge_tabs.extend(
                keep.iter()
                    .filter_map(|p| p.cmd.bridge_ctx.map(|c| (p.cmd.tab, c.session))),
            );
            bridge_tabs.extend(
                ready
                    .iter()
                    .filter_map(|c| c.bridge_ctx.map(|ctx| (c.tab, ctx.session))),
            );
            bridge_tabs.extend(
                trusted_ready
                    .iter()
                    .filter_map(|c| c.bridge_ctx.map(|ctx| (c.tab, ctx.session))),
            );
            bridge_tabs.extend(
                tab_ready
                    .iter()
                    .filter_map(|c| c.bridge_ctx.map(|ctx| (c.tab, ctx.session))),
            );
            if !bridge_tabs.is_empty() {
                let mut state = self.0.lock().unwrap();
                let hub = state.bridge_hub.clone();
                for (tab, session) in bridge_tabs {
                    let conversation = hub.as_ref().and_then(|hub| hub.conversation_for(session));
                    if let Some(page) = state.pages.get_mut(&tab) {
                        page.bridge_last = Some(Instant::now());
                        page.bridge_conversation = conversation;
                    }
                }
            }
        }
        for id in wake_ids {
            self.wake_tab(id);
        }
        self.restack_agent_tabs();
        for cmd in tab_ready {
            let _diag_tab_t0 = Instant::now();
            crate::diag_tmp::log(format!(
                "CMD#{} TAB_START loop={diag_loop_seq} cmd={:?}",
                cmd.diag_id, cmd.tab_cmd
            ));
            let result = match &cmd.tab_cmd {
                Some(super::driver::js::TabCmd::OpenBackground { owner_session, url }) => {
                    let external = cmd.bridge_ctx.is_some_and(|c| c.external);
                    match self.open_background_tab(*owner_session, url.clone(), external) {
                        Some(id) => Ok(id.0.to_string()),
                        None => Err(super::driver::DriverError::TabNotFound),
                    }
                }
                Some(super::driver::js::TabCmd::CloseTab { tab }) => {
                    let allowed = self
                        .0
                        .lock()
                        .unwrap()
                        .model
                        .get(*tab)
                        .is_some_and(agent_may_drive);
                    if allowed {
                        self.close_tab(*tab);
                        Ok("ok".to_string())
                    } else {
                        Err(super::driver::DriverError::TabNotFound)
                    }
                }
                #[cfg(debug_assertions)]
                Some(super::driver::js::TabCmd::Open) => {
                    self.open_tab(false);
                    match self.active_id() {
                        Some(id) => Ok(id.0.to_string()),
                        None => Err(super::driver::DriverError::TabNotFound),
                    }
                }
                #[cfg(debug_assertions)]
                Some(super::driver::js::TabCmd::SetZoom(pct)) => {
                    self.set_zoom(cmd.tab, *pct);
                    Ok("ok".to_string())
                }
                #[cfg(debug_assertions)]
                Some(super::driver::js::TabCmd::Activate(id)) => {
                    let allowed = self
                        .0
                        .lock()
                        .unwrap()
                        .model
                        .get(*id)
                        .is_some_and(agent_may_drive);
                    if allowed {
                        self.activate_tab(*id);
                        Ok("ok".to_string())
                    } else {
                        Err(super::driver::DriverError::TabNotFound)
                    }
                }
                None => Err(super::driver::DriverError::TabNotFound),
            };
            let _diag_tab_dt = _diag_tab_t0.elapsed().as_millis();
            let _diag_total = crate::diag_tmp::ms_now().saturating_sub(cmd.diag_queued_ms);
            crate::diag_tmp::log(format!(
                "CMD#{} TAB_END dur={_diag_tab_dt}ms total={_diag_total}ms ok={}",
                cmd.diag_id,
                result.is_ok()
            ));
            let _ = cmd.reply.send(result);
        }
        for cmd in trusted_ready {
            #[cfg(windows)]
            {
                match &cmd.trusted {
                    Some(post) => {
                        self.execute_trusted_post_windows(cmd.tab, post, cmd.deadline, cmd.reply)
                    }
                    None => {
                        let _ = cmd.reply.send(Err(super::driver::DriverError::TabNotFound));
                    }
                }
            }
            #[cfg(not(windows))]
            {
                let result = match &cmd.trusted {
                    Some(post) => self.execute_trusted_post(cmd.tab, post),
                    None => Err(super::driver::DriverError::TabNotFound),
                };
                let _ = cmd
                    .reply
                    .send(result.map(|()| "trusted:posted".to_string()));
            }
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
                        #[cfg(target_os = "macos")]
                        {
                            let (tx, _rx) = std::sync::mpsc::channel();
                            self.with_cloned_wkwebview(cmd.tab, |wv| {
                                eval_in_world(wv, &script, tx.clone(), true, || {});
                            });
                        }
                        #[cfg(windows)]
                        {
                            use wry::WebViewExtWindows;
                            let target = {
                                let state = self.0.lock().unwrap();
                                state.pages.get(&cmd.tab).and_then(|p| {
                                    p.view.as_ref().map(|v| (v.webview(), p.nav_flags.clone()))
                                })
                            };
                            if let Some((wv, nav_flags)) = target {
                                let (tx, _rx) = std::sync::mpsc::channel();
                                super::windows::eval_in_isolated_world(&wv, nav_flags, script, tx);
                            }
                        }
                        #[cfg(not(any(target_os = "macos", windows)))]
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
                        #[cfg(windows)]
                        self.with_cloned_webview2(cmd.tab, |wv| {
                            super::windows::webview_go_back(wv);
                        });
                        #[cfg(not(windows))]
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
                        #[cfg(windows)]
                        self.with_cloned_webview2(cmd.tab, |wv| {
                            super::windows::webview_go_forward(wv);
                        });
                        #[cfg(not(windows))]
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
            // macOS: evaluate in the isolated driver world on the
            // cloned Retained webview (State lock released during the
            // call, so synchronous WebKit re-entry cannot deadlock).
            #[cfg(target_os = "macos")]
            if !self.with_cloned_wkwebview(cmd.tab, |wv| {
                // The agent focuses fields in the tab the user views too:
                // what the user types elsewhere must not land in them.
                let guard = !holds_keyboard(wv);
                if guard {
                    suppress_page_focus(wv, true);
                }
                // Afterwards the page in view may take the keyboard again.
                let (shared, tab, view) = (self.clone(), cmd.tab, objc2::Message::retain(wv));
                eval_in_world(wv, &cmd.script, reply, !cmd.page_world, move || {
                    if guard && shared.active_id() == Some(tab) {
                        suppress_page_focus(&view, false);
                    }
                });
            }) {
                let _ = err_tx.send(Err(super::driver::DriverError::TabNotFound));
            }
            #[cfg(windows)]
            {
                if !cmd.page_world {
                    use wry::WebViewExtWindows;
                    let target = {
                        let state = self.0.lock().unwrap();
                        state.pages.get(&cmd.tab).and_then(|p| {
                            p.view.as_ref().map(|v| (v.webview(), p.nav_flags.clone()))
                        })
                    };
                    if let Some((wv, nav_flags)) = target {
                        super::windows::eval_in_isolated_world(&wv, nav_flags, cmd.script, reply);
                    } else {
                        let _ = err_tx.send(Err(super::driver::DriverError::TabNotFound));
                    }
                    continue;
                }
                if !self.with_cloned_webview2(cmd.tab, |wv| {
                    if let Err(e) =
                        super::windows::eval_script_with_callback(wv, &cmd.script, move |json| {
                            let _ = reply.send(Ok(json));
                        })
                    {
                        let _ = err_tx.send(Err(super::driver::DriverError::Js(e.to_string())));
                    }
                }) {
                    let _ = err_tx.send(Err(super::driver::DriverError::TabNotFound));
                }
            }
            #[cfg(not(any(target_os = "macos", windows)))]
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
        let diag_seq = crate::diag_tmp::current_loop_seq();
        macro_rules! diag_step {
            ($name:expr, $body:expr) => {{
                let _t = Instant::now();
                let _r = $body;
                let _d = _t.elapsed().as_millis();
                if _d >= 500 {
                    crate::diag_tmp::log(format!(
                        "SLOW_STEP loop={diag_seq} step={} dur={_d}ms",
                        $name
                    ));
                }
                _r
            }};
        }
        diag_step!("sync_fullscreen", self.sync_window_fullscreen());
        diag_step!("drain_acp", self.drain_acp_events());
        diag_step!("drain_gate", self.drain_gate_events());
        diag_step!("emit_status", self.emit_agent_status_if_changed(false));
        diag_step!("poll_audit", self.poll_audit_log());
        diag_step!("park_due", self.park_due_agent_tabs());
        #[cfg(target_os = "macos")]
        {
            self.close_page_closed_tabs();
            self.run_downloads();
        }
        #[cfg(windows)]
        {
            diag_step!("win_fullscreen", self.poll_windows_fullscreen());
            diag_step!("close_page_closed", self.close_page_closed_tabs());
            diag_step!("run_downloads", self.run_downloads());
        }
        diag_step!("poll_lume_page", self.poll_lume_page());
        diag_step!("poll_suggestions", self.poll_suggestions());
        diag_step!("run_driver_commands", self.run_driver_commands());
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
            #[cfg(windows)]
            let (win_bounds, win_live_url) = {
                use wry::WebViewExtWindows;
                let probe = {
                    let s = self.0.lock().unwrap();
                    let lume = s.model.get(id).is_some_and(is_lume_tab);
                    s.pages.get(&id).and_then(|page| {
                        let wv = page.view.as_ref()?.webview();
                        let check_url =
                            !page.showing_error && !lume && !page.nav_flags.is_loading();
                        Some((wv, check_url))
                    })
                };
                match probe {
                    Some((wv, check_url)) => {
                        let bounds = Some(super::windows::webview_can_go_back_forward(&wv));
                        let url = check_url
                            .then(|| super::windows::webview_url(&wv))
                            .flatten()
                            .filter(|u| !u.is_empty() && u != "about:blank");
                        (bounds, url)
                    }
                    None => (None, None),
                }
            };
            let (failed, moved, moved_url) = {
                let mut s = self.0.lock().unwrap();
                let loading = s.model.get(id).is_some_and(|t| t.loading);
                let lume = s.model.get(id).is_some_and(is_lume_tab);
                let old_url = s.model.get(id).map(|t| t.url.clone());
                let Some(page) = s.pages.get_mut(&id) else {
                    continue;
                };
                let failed = !lume
                    && loading
                    && !page.committed
                    && page.load_started.is_some()
                    && load_ended(page);
                #[cfg(windows)]
                let failed = failed || (!lume && page.nav_flags.take_failed());
                // TOOL-04: keep driver history bounds fresh across
                // same-document moves (no Finished event fires there).
                #[cfg(windows)]
                let (bounds, live_url) = (win_bounds, win_live_url);
                #[cfg(not(windows))]
                let (bounds, live_url) = (
                    page.view.as_ref().map(|view| {
                        (
                            view.can_go_back().unwrap_or(false),
                            view.can_go_forward().unwrap_or(false),
                        )
                    }),
                    // The error page keeps its own address and history state.
                    page.view
                        .as_ref()
                        .filter(|_| !page.showing_error && !lume)
                        .and_then(settled_url),
                );
                if let Some((back, forward)) = bounds {
                    s.driver_shared.note_history_bounds(id, back, forward);
                }
                // Sites like YouTube change page without a load, so the
                // Back button and address follow the live view here.
                let mut moved_url = false;
                let moved = !failed
                    && live_url.is_some_and(|url| {
                        let changed_url = old_url.as_deref() != Some(url.as_str());
                        s.model.get_mut(id).is_some_and(|tab| {
                            let (back, forward) = bounds.unwrap_or_default();
                            let changed = tab.follow_live(url, back, forward);
                            if changed {
                                moved_url = changed_url;
                            }
                            changed
                        })
                    });
                (failed, moved, moved_url)
            };
            if failed {
                self.fail(id);
            }
            if moved {
                if moved_url {
                    self.record_visit_if_allowed(id, false);
                }
                self.emit_tabs();
                if self.active_id() == Some(id) {
                    self.emit_active();
                }
                self.mark_dirty();
            }
        }
        #[cfg(target_os = "macos")]
        {
            self.emit_blocker_state();
            self.run_extensions();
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

fn effective_download_dir() -> String {
    #[cfg(any(target_os = "macos", windows))]
    {
        super::downloads::effective_download_folder()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        settings_snapshot().download_dir
    }
}

fn live_download(id: i64) -> Option<(&'static str, i64, Option<i64>)> {
    #[cfg(any(target_os = "macos", windows))]
    {
        super::downloads::live(id)
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = id;
        None
    }
}

fn open_download_path(path: &std::path::Path) {
    #[cfg(any(target_os = "macos", windows))]
    super::downloads::open_path(path);
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = path;
}

fn reveal_download_path(path: &std::path::Path) {
    #[cfg(any(target_os = "macos", windows))]
    super::downloads::reveal_path(path);
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = path;
}

fn cancel_download(id: i64) {
    #[cfg(any(target_os = "macos", windows))]
    super::downloads::cancel_download(id);
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = id;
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

#[cfg(not(any(target_os = "macos", windows)))]
fn load_cached(page: &WebView, url: &str) {
    // shortcut: no cache-policy load in wry; waking refetches on Linux until a platform seam exists.
    let _ = page.load_url(url);
}

#[cfg(not(any(target_os = "macos", windows)))]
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
    if path.ends_with("i18n.js") {
        return Response::builder()
            .header("Content-Type", "text/javascript")
            .body(Cow::Owned(crate::i18n::page_script().into_bytes()))
            .expect("static response headers are valid");
    }
    // Panel assets matched BEFORE the chrome fallback (plan Task 4).
    let (body, mime) = if path.ends_with("panel.css") {
        (PANEL_CSS, "text/css")
    } else if path.ends_with("panel.js") {
        (PANEL_JS, "text/javascript")
    } else if path.ends_with("panel.html") {
        (PANEL_HTML, "text/html")
    } else if path.ends_with("pages.css") {
        (PAGES_CSS, "text/css")
    } else if path.ends_with("pages.js") {
        (PAGES_JS, "text/javascript")
    } else if path.ends_with("pages.html") {
        (PAGES_HTML, "text/html")
    } else if path.ends_with("themes.css") {
        (THEMES_CSS, "text/css")
    } else if path.ends_with("chrome.css") {
        (CHROME_CSS, "text/css")
    } else if path.ends_with("chrome.js") {
        (CHROME_JS, "text/javascript")
    } else {
        (CHROME_HTML, "text/html")
    };
    #[cfg(windows)]
    let bytes: Cow<'static, [u8]> = if mime == "text/html" {
        // wry serves `lume://chrome/...` at `http://lume.chrome/...` on WebView2;
        // subresource `<link>`/`<script>` tags must match that origin for both
        // wry's filter and pages/panel CSP `'self'`.
        Cow::Owned(
            body.replace("lume://chrome/", "http://lume.chrome/")
                .into_bytes(),
        )
    } else {
        Cow::Borrowed(body.as_bytes())
    };
    #[cfg(not(windows))]
    let bytes: Cow<'static, [u8]> = Cow::Borrowed(body.as_bytes());
    Response::builder()
        .header("Content-Type", mime)
        .body(bytes)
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
/// A pinned row reopens at its pin address, not at the last page.
fn restore_plan(
    snapshot: &SessionSnapshot,
) -> (Vec<super::tabs::TabState>, Option<TabId>, Vec<TabGroup>) {
    let mut tabs: Vec<super::tabs::TabState> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut rows: Vec<&TabRow> = snapshot.tabs.iter().collect();
    rows.sort_by_key(|r| r.position);
    for row in rows {
        let pin = row
            .pin_url
            .as_deref()
            .filter(|url| is_http_url(url))
            .map(|url| Pin {
                url: url.to_string(),
                title: row.pin_title.clone().unwrap_or_default(),
                favicon: row.pin_favicon.clone(),
            });
        let effective_url = pin.as_ref().map_or(row.url.as_str(), |p| p.url.as_str());
        if !seen.insert(row.tab_id) || !valid_restored_url(effective_url) {
            continue;
        }
        let mut tab = super::tabs::TabState::new(TabId(row.tab_id));
        tab.url = effective_url.to_string();
        let pin_title = pin
            .as_ref()
            .map(|p| p.title.as_str())
            .filter(|t| !t.is_empty());
        let raw_title = pin_title.unwrap_or(row.title.as_str());
        // A new tab is saved with its title in the language of that day.
        tab.title = if raw_title.is_empty() || effective_url.is_empty() {
            tr("New Tab").into()
        } else {
            raw_title.to_string()
        };
        tab.favicon = pin
            .as_ref()
            .and_then(|p| p.favicon.clone())
            .or_else(|| row.favicon_url.clone());
        tab.favicon_bytes = row.favicon.clone();
        let pin_other_page = pin
            .as_ref()
            .is_some_and(|p| pin_page_differs(&p.url, &row.url));
        tab.scroll_y = if !pin_other_page && row.scroll_y.is_finite() {
            row.scroll_y.max(0.0)
        } else {
            0.0
        };
        tab.secure = is_secure(&tab.url);
        let is_pinned = pin.is_some();
        tab.pin = pin;
        tab.group = if is_pinned {
            None
        } else {
            row.group_id.map(GroupId)
        };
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
    (tabs, active, snapshot.groups.clone())
}

/// Reopen setting: off still brings pinned tabs back; other tabs and
/// groups stay behind.
fn snapshot_for_startup(snapshot: SessionSnapshot, reopen_tabs: bool) -> Option<SessionSnapshot> {
    if reopen_tabs {
        return (!snapshot.tabs.is_empty()).then_some(snapshot);
    }
    let tabs: Vec<TabRow> = snapshot
        .tabs
        .into_iter()
        .filter(|row| row.pin_url.as_deref().is_some_and(is_http_url))
        .collect();
    if tabs.is_empty() {
        return None;
    }
    Some(SessionSnapshot {
        window_id: snapshot.window_id,
        active_tab_id: snapshot.active_tab_id,
        tabs,
        groups: Vec::new(),
    })
}

impl Shared {
    /// SHELL-05 restore: rebuild the model in stored order; recreate a
    /// webview ONLY for the previously active tab, all others stay sleeping.
    fn restore_session(&self, snapshot: SessionSnapshot) {
        use super::tabs::TabState;
        let (tabs, active, groups): (Vec<TabState>, Option<TabId>, Vec<TabGroup>) =
            restore_plan(&snapshot);
        if tabs.is_empty() {
            self.open_tab(false);
            return;
        }
        {
            let mut state = self.0.lock().unwrap();
            for tab in &tabs {
                state.pages.entry(tab.id).or_default();
            }
            state.model.restore(tabs, active, groups);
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

/// Surface hit by a real user input event (pure input to `should_pause_on_user_input`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputSurface {
    PageTab {
        owner: super::tabs::TabOwner,
        external_tab: bool,
    },
    Chrome,
    Panel,
    MenuOrOther,
}

/// Kind of real user input event seen by the app-local NSEvent monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserInputKind {
    MouseDown,
    KeyDown { command_held: bool },
}

/// Pure S-09 decision: should this user input pause the window's launched agent?
/// - Only real clicks or non-Command keys inside a page webview owned by this
///   window's launched agent pause, and only while a turn is active.
/// - Chrome (including clicking an agent tab in the tab strip), chat panel,
///   menus, user tabs, external agent tabs, and Command shortcuts never pause.
pub fn should_pause_on_user_input(
    surface: InputSurface,
    input: UserInputKind,
    turn_active: bool,
    launched_owner_matches: bool,
) -> bool {
    if !turn_active {
        return false;
    }
    if matches!(input, UserInputKind::KeyDown { command_held: true }) {
        return false;
    }
    match surface {
        InputSurface::PageTab {
            owner: super::tabs::TabOwner::Agent(_),
            external_tab: false,
        } => launched_owner_matches,
        _ => false,
    }
}

#[cfg(target_os = "macos")]
thread_local! {
    static INPUT_WINDOWS: std::cell::RefCell<Vec<(usize, std::sync::Weak<Mutex<State>>)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(target_os = "macos")]
static INPUT_MONITOR_INSTALLED: std::sync::OnceLock<()> = std::sync::OnceLock::new();

/// Install the single app-local NSEvent monitor once (never removed).
/// Sees only real user events dequeued by AppKit (agent trusted input calls
/// webview mouseDown/keyDown directly in driver/trusted.rs), returns every
/// event unchanged, never blocks, and never locks State across WebKit.
#[cfg(target_os = "macos")]
fn ensure_app_input_monitor() {
    use objc2_app_kit::{NSEvent, NSEventMask, NSWindow};
    INPUT_MONITOR_INSTALLED.get_or_init(|| {
        let handler = block2::RcBlock::new(move |event: std::ptr::NonNull<NSEvent>| {
            let ev = unsafe { event.as_ref() };
            if let Some(mtm) = objc2::MainThreadMarker::new()
                && let Some(window) = ev.window(mtm)
            {
                let win_ptr = (&*window as *const NSWindow) as usize;
                let shared = INPUT_WINDOWS.with(|cell| {
                    cell.borrow()
                        .iter()
                        .find(|(p, _)| *p == win_ptr)
                        .and_then(|(_, w)| w.upgrade())
                        .map(Shared)
                });
                if let Some(shared) = shared {
                    shared.handle_app_input_event(ev, &window);
                }
            }
            event.as_ptr()
        });
        let monitor = unsafe {
            NSEvent::addLocalMonitorForEventsMatchingMask_handler(
                NSEventMask::LeftMouseDown
                    | NSEventMask::RightMouseDown
                    | NSEventMask::OtherMouseDown
                    | NSEventMask::KeyDown,
                &handler,
            )
        };
        // Intentionally kept for the entire lifetime of the app (never removed).
        std::mem::forget(monitor);
    });
}

pub struct BrowserWindow {
    #[allow(dead_code)]
    kind: WindowKind,
    window: Arc<Window>,
    shared: Shared,
    writer: Option<SessionWriter>,
    #[cfg(target_os = "macos")]
    appearance_observer: Option<objc2::rc::Retained<AppearanceObserver>>,
}

impl Drop for BrowserWindow {
    fn drop(&mut self) {
        #[cfg(target_os = "macos")]
        drop(self.appearance_observer.take());
        #[cfg(windows)]
        {
            super::windows::cancel_script_dialogs_for_window(self.window.id());
            super::windows::downloads::cancel_for_window(self.window.id());
            super::windows::forget_keyboard_focus(self.window.id());
        }
        // Quit path: flush the debounced snapshot before the writer joins,
        // so relaunch sees the last state (kill -9 bound: ~1s, see session.rs).
        self.shared.flush_pending();
        if let Some(writer) = self.writer.take() {
            writer.shutdown();
        }
        // The reply so far, when quitting in the middle of one. Dropping
        // the store waits for the write.
        self.shared.save_chat();
        let chats = self.shared.0.lock().unwrap().chats.take();
        drop(chats);
        // Webview handlers hold `Shared`, and `State` holds the webviews: an
        // Arc cycle. Break it so the webviews, private store and tao window
        // are actually freed (the window closes when its last Arc drops).
        // Dropped after unlocking: webview teardown may re-enter handlers.
        // The ACP client is taken out after unlocking too: shutdown()
        // runs the Lume-owned group sequence on the client task and
        // revokes the conversation (LoopDestroyed pre-terminates
        // synchronously and disarms before this drop).
        let (teardown, acp_client) = {
            let mut s = self.shared.0.lock().unwrap();
            #[cfg(target_os = "macos")]
            SAVED_TRUSTED_RESPONDERS.with(|m| {
                m.borrow_mut().remove(&s.window_id);
            });
            #[cfg(windows)]
            if s.kind == WindowKind::Private
                && let Some(chrome) = s.chrome.as_ref()
            {
                use wry::WebViewExtWindows;
                super::windows::delete_webview_profile(&chrome.webview());
            }
            #[cfg(target_os = "macos")]
            let store = (s.private_store.take(), s.last_mouse_down.take());
            #[cfg(not(target_os = "macos"))]
            let store = ();
            (
                (
                    s.chrome.take(),
                    s.panel.take(),
                    std::mem::take(&mut s.pages),
                    s.window.take(),
                    store,
                ),
                s.acp_client.take(),
            )
        };
        if let Some(client) = acp_client {
            client.shutdown();
            drop(client);
        }
        drop(teardown);
    }
}

/// Open a new private window (⌘⇧N): its own tao window, its own shared
/// non-persistent store, no session writer, no restore (D-15). Called
/// repeatedly for independent private windows.
pub fn open_private_window<T: 'static>(
    target: &EventLoopWindowTarget<T>,
    runtime: Option<tokio::runtime::Handle>,
) -> Result<BrowserWindow> {
    let win = BrowserWindow::new_with_kind(target, WindowKind::Private, runtime)?;
    // Creating the webviews can take seconds, and Windows may give the
    // keyboard to another window meanwhile.
    #[cfg(windows)]
    {
        win.window.set_focus();
        win.restore_keyboard();
    }
    Ok(win)
}

impl BrowserWindow {
    /// Kind is chosen once here and drives store selection, session
    /// persistence, restore, chrome payload and title for the window's
    /// whole life (T-04-02).
    pub fn new_with_kind<T: 'static>(
        target: &EventLoopWindowTarget<T>,
        kind: WindowKind,
        runtime: Option<tokio::runtime::Handle>,
    ) -> Result<Self> {
        let title = match kind {
            WindowKind::Normal => "Lume",
            WindowKind::Private => tr("Lume — Private"),
        };
        let settings = settings_snapshot();
        #[cfg(target_os = "macos")]
        let initial_theme = initial_macos_theme();
        #[cfg(not(target_os = "macos"))]
        let initial_theme = tao::window::Theme::Light;
        let effective_initial = effective_ui_theme(&settings.theme, initial_theme);
        let initial_bg = frame_color_for(kind, &settings.color_theme, effective_initial);
        #[allow(unused_mut)]
        let mut builder = WindowBuilder::new()
            .with_title(title)
            .with_inner_size(LogicalSize::new(1024.0, 768.0))
            .with_min_inner_size(LogicalSize::new(480.0, 320.0))
            .with_background_color(initial_bg);
        #[cfg(target_os = "macos")]
        {
            use tao::platform::macos::WindowBuilderExtMacOS;
            builder = builder
                .with_titlebar_transparent(true)
                .with_fullsize_content_view(true)
                .with_title_hidden(true)
                // Vertically center traffic lights with the 32px tabs (y=8..40, center=24px).
                .with_traffic_light_inset(tao::dpi::LogicalPosition::new(14.0, 26.0));
        }
        #[cfg(windows)]
        {
            use tao::platform::windows::{IconExtWindows, WindowBuilderExtWindows};
            use tao::window::Icon;
            // Resource 1 is the icon `build.rs` puts in lume.exe.
            let icon = |px| Icon::from_resource(1, Some(PhysicalSize::new(px, px))).ok();
            builder = builder
                .with_window_icon(icon(32))
                .with_taskbar_icon(icon(256));
        }
        let window = Arc::new(builder.build(target)?);
        let theme = window.theme();
        let effective_theme = effective_ui_theme(&settings.theme, theme);
        let bg = frame_color_for(kind, &settings.color_theme, effective_theme);
        apply_native_window_bg(&window, bg);
        #[cfg(windows)]
        {
            use tao::platform::windows::WindowExtWindows;
            let dark_titlebar =
                kind == WindowKind::Private || effective_theme == tao::window::Theme::Dark;
            super::windows::apply_titlebar_dark_mode(window.hwnd(), dark_titlebar);
        }
        let size = window.inner_size();
        #[cfg(windows)]
        let scale_factor = window.scale_factor();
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
        let tab_layout = if settings.tabs_side {
            TabLayout::Side
        } else {
            TabLayout::Top
        };
        #[cfg(windows)]
        let initial_layout = {
            let logical = PhysicalSize::new(
                (f64::from(size.width) / scale_factor.max(0.5)).round() as u32,
                (f64::from(size.height) / scale_factor.max(0.5)).round() as u32,
            );
            effective_layout(tab_layout, logical)
        };
        #[cfg(not(windows))]
        let initial_layout = effective_layout(tab_layout, size);
        let (initial_bookmarks_bar, _) = fetch_bookmarks_bar_state();
        let shared = Shared::new(
            window.clone(),
            size,
            tab_layout,
            initial_bookmarks_bar,
            theme,
            kind,
            writer_tx,
            runtime,
        );
        #[cfg(windows)]
        {
            shared.0.lock().unwrap().scale_factor = scale_factor;
        }
        ALL_WINDOWS.with(|list| {
            let mut list = list.borrow_mut();
            list.retain(|w| w.strong_count() > 0);
            list.push(Arc::downgrade(&shared.0));
        });
        if kind == WindowKind::Normal {
            NORMAL_WINDOWS.with(|list| {
                let mut list = list.borrow_mut();
                list.retain(|w| w.strong_count() > 0);
                list.push(Arc::downgrade(&shared.0));
            });
        }

        let ipc = shared.clone();
        let chrome_builder = WebViewBuilder::new()
            .with_custom_protocol("lume".into(), chrome_protocol)
            .with_url(chrome_url(kind, initial_layout, initial_bookmarks_bar))
            .with_transparent(true)
            .with_ipc_handler(move |request: Request<String>| {
                if let Some(cmd) = parse_command(request.body()) {
                    ipc.handle_command(cmd);
                }
            });
        #[cfg(windows)]
        let chrome_builder = {
            use wry::WebViewBuilderExtWindows;
            let (env, profile) = shared.windows_env_and_profile()?;
            let mut b = chrome_builder
                .with_environment(env)
                .with_incognito(kind == WindowKind::Private)
                .with_devtools(cfg!(debug_assertions));
            if let Some(profile) = profile {
                b = b.with_profile_name(profile);
            }
            b
        };
        #[cfg(windows)]
        let initial_chrome_bounds = shared.0.lock().unwrap().windows_rects().0;
        #[cfg(not(windows))]
        let initial_chrome_bounds = chrome_bounds(size, initial_layout, initial_bookmarks_bar);
        let chrome = build_child(chrome_builder, &window, initial_chrome_bounds)?;
        let _ = chrome.set_background_color((0, 0, 0, 0));
        #[cfg(target_os = "macos")]
        {
            use wry::WebViewExtMacOS;
            apply_interface_appearance(&chrome.webview(), &settings.theme);
        }
        #[cfg(windows)]
        {
            use wry::WebViewExtWindows;
            let wv = chrome.webview();
            let ctrl = chrome.controller();
            let weak_cheat = Arc::downgrade(&shared.0);
            super::windows::attach_accelerator_handler(
                &ctrl,
                window.id(),
                Box::new(move || {
                    weak_cheat
                        .upgrade()
                        .is_some_and(|s| s.lock().unwrap().cheat_open)
                }),
            );
            super::windows::apply_interface_appearance(&wv, &settings.theme);
            super::windows::set_webview_background(&ctrl, (0, 0, 0, 0));
        }
        shared.0.lock().unwrap().chrome = Some(chrome);
        shared.emit(&ChromeEvent::WindowKindChanged {
            private: kind == WindowKind::Private,
        });

        // Register with the single app-wide monitor so empty chrome space
        // drags both normal and private windows, while takeover/pause stay
        // normal-only.
        #[cfg(target_os = "macos")]
        shared.register_for_input_monitor(&window);
        #[cfg(target_os = "macos")]
        let appearance_observer = (kind == WindowKind::Normal)
            .then(|| AppearanceObserver::new(&window, shared.clone()))
            .flatten();
        let win = Self {
            kind,
            window,
            shared,
            writer,
            #[cfg(target_os = "macos")]
            appearance_observer,
        };
        if kind == WindowKind::Private {
            win.shared.open_tab(false);
            return Ok(win);
        }
        let restored = db_path
            .as_deref()
            .and_then(load_snapshot_from)
            .and_then(|snapshot| snapshot_for_startup(snapshot, settings.reopen_tabs));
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
        #[cfg(windows)]
        {
            use tao::platform::windows::WindowExtWindows;
            super::windows::is_foreground(self.window.hwnd())
        }
        #[cfg(not(windows))]
        self.window.is_focused()
    }

    /// The window came to the front: give the keyboard back to its content.
    #[cfg(windows)]
    pub fn restore_keyboard(&self) {
        use wry::WebViewExtWindows;
        // A late event: another window has the user now. Taking the keyboard
        // back would make the two windows fight for it.
        if !self.is_focused() {
            return;
        }
        if super::windows::restore_keyboard_focus(self.window.id()) {
            return;
        }
        let controller = {
            let state = self.shared.0.lock().unwrap();
            if state.home.is_some() {
                state.panel.as_ref()
            } else {
                state
                    .model
                    .active_id()
                    .and_then(|id| state.pages.get(&id))
                    .and_then(|p| p.view.as_ref())
            }
            .map(|v| v.controller())
        };
        if let Some(controller) = controller {
            super::windows::focus_controller(&controller);
        }
    }

    pub fn execute_action(&self, action: ShortcutAction) {
        self.shared.execute_action(action);
    }

    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn handle_tab_menu_action(&self, action: TabMenuAction) {
        self.shared.handle_tab_menu_action(action);
    }

    pub fn open_bookmark_by_id(&self, id: i64, new_tab: bool) {
        self.shared.open_bookmark_by_id(id, new_tab);
    }

    pub fn delete_bookmark_by_id(&self, id: i64) {
        self.shared.delete_bookmark_by_id(id);
    }

    pub fn restart_gate_guards_on_key(&self) {
        self.shared.restart_gate_guards_on_key();
    }

    pub fn is_cheat_open(&self) -> bool {
        self.shared.is_cheat_open()
    }

    pub fn navigate_active(&self, input: &str) {
        self.shared.navigate(input);
    }

    /// Open a link delivered by the system (e.g. macOS `openURLs`), reusing a
    /// single blank new tab or opening a fresh user tab.
    pub fn open_system_url(&self, url: &str) {
        if url.is_empty() || !valid_restored_url(url) {
            return;
        }
        let reuse = {
            let state = self.shared.0.lock().unwrap();
            if state.model.tabs().len() == 1 {
                state
                    .model
                    .active_tab()
                    .filter(|t| t.owner.is_user() && !is_lume_tab(t) && t.url.is_empty())
                    .map(|t| t.id)
            } else {
                None
            }
        };
        let target = reuse.or_else(|| self.shared.spawn_user_tab(false, ""));
        if let Some(id) = target {
            self.shared.load_into(id, url.to_owned(), false);
        }
    }

    pub fn apply_theme(&self, theme: tao::window::Theme) {
        self.shared.apply_theme(theme);
    }

    pub fn tab_layout_is_side(&self) -> bool {
        self.shared.0.lock().unwrap().tab_layout == TabLayout::Side
    }

    pub fn apply_bounds(&self, size: PhysicalSize<u32>) {
        self.shared.sync_window_fullscreen();
        #[cfg(windows)]
        let layout_changed = {
            let mut state = self.shared.0.lock().unwrap();
            let prev = state.effective_layout();
            state.size = size;
            state.scale_factor = self.window.scale_factor();
            let layout = state.effective_layout();
            (prev != layout).then_some(layout)
        };
        #[cfg(windows)]
        {
            self.shared.relayout();
            self.on_moved();
        }
        #[cfg(not(windows))]
        let layout_changed = {
            let mut state = self.shared.0.lock().unwrap();
            let prev = state.effective_layout();
            state.size = size;
            let layout = state.effective_layout();
            if let Some(chrome) = &state.chrome {
                let bounds = if state.chrome_expanded() {
                    full_bounds(size)
                } else {
                    chrome_bounds(size, layout, state.bookmarks_bar)
                };
                let _ = chrome.set_bounds(bounds);
            }
            let bounds = page_bounds_for(
                size,
                state.panel_open,
                state.panel_width,
                layout,
                state.bookmarks_bar,
            );
            for page in state.pages.values() {
                if !page.html_fullscreen
                    && let Some(view) = &page.view
                {
                    let _ = view.set_bounds(bounds);
                }
            }
            if let Some(panel) = &state.panel {
                let _ = panel.set_bounds(state.panel_rect());
            }
            (prev != layout).then_some(layout)
        };
        if let Some(layout) = layout_changed {
            self.shared.emit(&ChromeEvent::LayoutChanged {
                side: layout == TabLayout::Side,
            });
        }
        #[cfg(not(windows))]
        self.shared.restack_agent_tabs();
    }

    /// Notify child WebView2 controllers that the window moved so dropdowns,
    /// popups, and DPI scaling stay aligned with the window.
    #[cfg(windows)]
    pub fn on_moved(&self) {
        use wry::WebViewExtWindows;
        let controllers: Vec<_> = {
            let state = self.shared.0.lock().unwrap();
            let mut list = Vec::new();
            if let Some(c) = &state.chrome {
                list.push(c.controller());
            }
            if let Some(p) = &state.panel {
                list.push(p.controller());
            }
            for page in state.pages.values() {
                if let Some(v) = &page.view {
                    list.push(v.controller());
                }
            }
            list
        };
        for ctrl in controllers {
            super::windows::notify_position_changed(&ctrl);
        }
    }

    #[cfg(windows)]
    pub fn on_scale_factor_changed(&self, scale_factor: f64, size: PhysicalSize<u32>) {
        {
            let mut state = self.shared.0.lock().unwrap();
            state.scale_factor = scale_factor;
        }
        self.apply_bounds(size);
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

    #[allow(dead_code)] // later-plan seams (Plan 02/03)
    pub fn is_private(&self) -> bool {
        self.kind == WindowKind::Private
    }

    /// Clone-and-drop tab snapshot for the bridge (lock released
    /// before any driver/WebKit call by the caller).
    #[allow(dead_code)] // plan artifact seam; mirror serves the bridge today
    pub fn tab_snapshot(&self) -> Vec<super::tabs::TabState> {
        self.shared.tab_snapshot()
    }

    pub fn next_park_deadline(&self) -> Option<Instant> {
        self.shared.next_park_deadline()
    }

    /// Bridge snapshot closure over the plain-data mirror (Send+Sync;
    /// bridge threads never touch State or wry).
    pub fn bridge_snapshot_fn(
        &self,
    ) -> std::sync::Arc<dyn Fn() -> Vec<super::bridge::BridgeTabInfo> + Send + Sync> {
        let mirror = self.shared.0.lock().unwrap().bridge_tabs.clone();
        std::sync::Arc::new(move || mirror.lock().unwrap().clone())
    }

    #[allow(dead_code)] // Plan 03 toggle wake seam
    pub fn request_redraw(&self) {
        self.window.request_redraw();
    }

    /// Clone of the tao window handle (debug toggle wake seam).
    #[allow(dead_code)] // release builds have no debug-toggle caller
    pub fn redraw_handle(&self) -> std::sync::Arc<Window> {
        self.window.clone()
    }

    /// Set the external-access pill (normal windows only; no-op private).
    pub fn set_external_access(&self, on: bool) {
        self.shared.set_external_access(on);
    }

    /// Wire the bridge hub + socket for this window's agent panel
    /// (owner window only; called by main after bridge start).
    /// The live client's process-group guard, for the synchronous
    /// LoopDestroyed termination in main.rs.
    pub fn agent_guard(&self) -> Option<Arc<crate::acp::client::ProcessGroupGuard>> {
        self.shared
            .0
            .lock()
            .unwrap()
            .acp_client
            .as_ref()
            .map(|c| c.guard_arc())
    }

    pub fn set_bridge(&self, hub: super::bridge::ConversationHub, socket: std::path::PathBuf) {
        self.shared.set_bridge(hub, socket);
    }

    /// D-10 first-enable confirmation as an NSAlert sheet (never
    /// runModal: a nested loop would stall the driver drain). The
    /// answer arrives on `tx`; the caller applies it on the main loop.
    pub fn confirm_external_access(&self, tx: std::sync::mpsc::Sender<bool>) {
        #[cfg(target_os = "macos")]
        sheet(
            &self.window,
            tr("Allow external agents to control tabs?"),
            tr(
                "An external agent (for example Claude Code in a terminal) will act \
                 with your own logins across the tabs it creates. Approvals do not \
                 exist yet: the agent can open pages and follow page instructions \
                 without asking you first. A tab becomes yours, and the agent loses \
                 it, when you click, type or navigate in it. Turning this off stops \
                 access immediately.",
            ),
            &[tr("Allow"), tr("Cancel")],
            move |yes| {
                let _ = tx.send(yes);
            },
        );
        #[cfg(windows)]
        {
            use tao::platform::windows::WindowExtWindows;
            let hwnd = self.window.hwnd();
            let approved = super::windows::confirm_external_access(
                hwnd,
                tr("Allow external agents to control tabs?"),
                tr(
                    "An external agent (for example Claude Code in a terminal) will act \
                     with your own logins across the tabs it creates. Approvals do not \
                     exist yet: the agent can open pages and follow page instructions \
                     without asking you first. A tab becomes yours, and the agent loses \
                     it, when you click, type or navigate in it. Turning this off stops \
                     access immediately.",
                ),
            );
            let _ = tx.send(approved);
            wake_loop();
        }
        #[cfg(not(any(target_os = "macos", windows)))]
        {
            let _ = tx.send(false);
        }
    }

    /// Run deferred Windows folder-picker requests off-lock on the main loop.
    #[cfg(windows)]
    pub fn poll_folder_pickers() {
        for (hwnd, initial) in super::windows::drain_folder_picker_requests() {
            let Some(path) = super::windows::pick_folder(hwnd, initial.as_deref()) else {
                continue;
            };
            let path_str = path.to_string_lossy().into_owned();
            let changed = update_settings(|s| {
                s.set("download_dir", serde_json::json!(path_str));
            });
            if !changed {
                for w in all_windows() {
                    if w.lume_page_id().is_some() {
                        w.send_page_settings_to_current();
                    }
                }
            }
        }
    }

    /// Ask before an extension is downloaded and turned on.
    #[cfg(target_os = "macos")]
    pub fn confirm_extension(&self, id: &'static str, name: &str) {
        self.shared.confirm_extension(id, name);
    }

    #[cfg(target_os = "macos")]
    pub fn report_extension_failure(&self, name: &str) {
        sheet(
            &self.window,
            &trf("Couldn't turn on {name}", &[("name", name)]),
            tr("Check your connection and try again."),
            &["OK"],
            |_| {},
        );
    }
}

/// An alert attached to a window; `answer` gets whether the first button
/// was pressed.
#[cfg(target_os = "macos")]
fn sheet(
    window: &Window,
    title: &str,
    text: &str,
    buttons: &[&str],
    answer: impl Fn(bool) + 'static,
) {
    use block2::RcBlock;
    use objc2_app_kit::{NSAlert, NSAlertFirstButtonReturn, NSWindow};
    use objc2_foundation::NSString;
    use tao::platform::macos::WindowExtMacOS;
    let Some(mtm) = objc2::MainThreadMarker::new() else {
        answer(false);
        return;
    };
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str(title));
    alert.setInformativeText(&NSString::from_str(text));
    for button in buttons {
        alert.addButtonWithTitle(&NSString::from_str(button));
    }
    let ns_window: &NSWindow = unsafe { &*(window.ns_window() as *const NSWindow) };
    // The block keeps the alert alive until it is answered.
    let shown = alert.clone();
    let handler = RcBlock::new(move |response: objc2_app_kit::NSModalResponse| {
        let _ = &shown;
        answer(response == NSAlertFirstButtonReturn);
    });
    alert.beginSheetModalForWindow_completionHandler(ns_window, Some(&handler));
}

#[cfg(test)]
mod tests {
    use super::super::tabs::GroupColor;
    use super::*;

    #[test]
    fn bounds_math() {
        use tao::dpi::{Position, Size};
        let wh = |r: &Rect| match (r.position, r.size) {
            (Position::Logical(p), Size::Logical(s)) => (p.x, p.y, s.width, s.height),
            _ => panic!("logical bounds expected"),
        };
        let top = TabLayout::Top;
        let side = TabLayout::Side;
        let size = PhysicalSize::new(1024, 768);
        // Closed: single card below 88px chrome with 8px left, right, bottom insets.
        assert_eq!(
            wh(&page_bounds_for(size, false, 360.0, top, false)),
            (8.0, 88.0, 1008.0, 672.0)
        );
        assert_eq!(
            wh(&panel_bounds(size, false, 360.0, top, false)),
            (1016.0, 88.0, 0.0, 672.0)
        );
        // Open at 480 / 800 / 1024 window widths: 8px left, page (>=160px),
        // 8px gap, panel, 8px right = exact window width.
        for (w, page_w, panel_w) in [
            (480.0, 160.0, 296.0),
            (800.0, 416.0, 360.0),
            (1024.0, 640.0, 360.0),
        ] {
            let s = PhysicalSize::new(w as u32, 768);
            let page = page_bounds_for(s, true, 360.0, top, false);
            let panel = panel_bounds(s, true, 360.0, top, false);
            assert_eq!(wh(&page), (8.0, 88.0, page_w, 672.0), "page at {w}");
            assert_eq!(
                wh(&panel),
                (8.0 + page_w + 8.0, 88.0, panel_w, 672.0),
                "panel at {w}"
            );
            assert_eq!(8.0 + page_w + 8.0 + panel_w + 8.0, w, "card layout at {w}");
        }
        // Stored 480 at a 480 window: displayed clamps to min(480, 480-24-160)
        // = 296 while the stored value is untouched (pure inputs), so
        // widening the window restores the full stored width.
        let narrow = PhysicalSize::new(480, 600);
        assert_eq!(
            wh(&page_bounds_for(narrow, true, 480.0, top, false)),
            (8.0, 88.0, 160.0, 504.0)
        );
        assert_eq!(
            wh(&panel_bounds(narrow, true, 480.0, top, false)),
            (176.0, 88.0, 296.0, 504.0)
        );
        assert_eq!(
            wh(&panel_bounds(size, true, 480.0, top, false)),
            (536.0, 88.0, 480.0, 672.0)
        );
        assert_eq!(
            wh(&page_bounds_for(size, true, 480.0, top, false)),
            (8.0, 88.0, 520.0, 672.0)
        );
        // Cheat open (and HTML/video full screen): covers the full window with no insets.
        assert_eq!(wh(&full_bounds(size)), (0.0, 0.0, 1024.0, 768.0));
        assert_eq!(wh(&page_bounds_for(size, true, 360.0, top, false)).2, 640.0);
        // Minimum window size 480x320.
        let min_win = PhysicalSize::new(480, 320);
        assert_eq!(
            wh(&page_bounds_for(min_win, false, 360.0, top, false)),
            (8.0, 88.0, 464.0, 224.0)
        );
        assert_eq!(
            wh(&page_bounds_for(min_win, true, 360.0, top, false)),
            (8.0, 88.0, 160.0, 224.0)
        );
        assert_eq!(
            wh(&panel_bounds(min_win, true, 360.0, top, false)),
            (176.0, 88.0, 296.0, 224.0)
        );
        // Very small windows never produce negative dimensions or reserve an orphan gap.
        let too_narrow_for_panel = PhysicalSize::new(180, 200);
        assert_eq!(
            wh(&panel_bounds(too_narrow_for_panel, true, 360.0, top, false)),
            (172.0, 88.0, 0.0, 104.0)
        );
        assert_eq!(
            wh(&page_bounds_for(
                too_narrow_for_panel,
                true,
                360.0,
                top,
                false
            )),
            (8.0, 88.0, 164.0, 104.0)
        );
        assert_eq!(
            wh(&page_bounds_for(
                PhysicalSize::new(480, 92),
                false,
                0.0,
                top,
                false
            ))
            .3,
            0.0
        );
        assert_eq!(
            wh(&page_bounds_for(
                PhysicalSize::new(480, 40),
                false,
                0.0,
                top,
                false
            ))
            .3,
            0.0
        );
        assert_eq!(
            wh(&page_bounds_for(
                PhysicalSize::new(10, 40),
                true,
                360.0,
                top,
                false
            )),
            (8.0, 40.0, 0.0, 0.0)
        );
        assert_eq!(
            wh(&page_bounds_for(
                PhysicalSize::new(0, 0),
                true,
                360.0,
                top,
                false
            )),
            (0.0, 0.0, 0.0, 0.0)
        );
        assert_eq!(
            wh(&chrome_bounds(size, top, false)),
            (0.0, 0.0, 1024.0, 88.0)
        );

        // Side mode: 236px left chrome, page at x=236 y=8 with 8px right/bottom frame.
        assert_eq!(
            wh(&chrome_bounds(size, side, false)),
            (0.0, 0.0, 236.0, 768.0)
        );
        assert_eq!(
            wh(&page_bounds_for(size, false, 360.0, side, false)),
            (236.0, 8.0, 780.0, 752.0)
        );
        assert_eq!(
            wh(&panel_bounds(size, false, 360.0, side, false)),
            (1016.0, 8.0, 0.0, 752.0)
        );
        // Side mode with docked chat open: 8px gap between page and chat, y=8.
        assert_eq!(
            wh(&page_bounds_for(size, true, 360.0, side, false)),
            (236.0, 8.0, 412.0, 752.0)
        );
        assert_eq!(
            wh(&panel_bounds(size, true, 360.0, side, false)),
            (656.0, 8.0, 360.0, 752.0)
        );
        // Side mode at exact 760px threshold stays on the side and keeps >=160px page.
        let at_limit = PhysicalSize::new(760, 600);
        assert_eq!(effective_layout(side, at_limit), side);
        assert_eq!(
            wh(&chrome_bounds(at_limit, side, false)),
            (0.0, 0.0, 236.0, 600.0)
        );
        assert_eq!(
            wh(&page_bounds_for(at_limit, false, 360.0, side, false)),
            (236.0, 8.0, 516.0, 584.0)
        );
        assert_eq!(
            wh(&page_bounds_for(at_limit, true, 360.0, side, false)),
            (236.0, 8.0, 160.0, 584.0)
        );
        assert_eq!(
            wh(&panel_bounds(at_limit, true, 360.0, side, false)),
            (404.0, 8.0, 348.0, 584.0)
        );
        // Just under 760px (759px): falls back to tabs on top without changing stored choice.
        let below_limit = PhysicalSize::new(759, 600);
        assert_eq!(effective_layout(side, below_limit), top);
        assert_eq!(
            wh(&chrome_bounds(below_limit, side, false)),
            (0.0, 0.0, 759.0, 88.0)
        );
        assert_eq!(
            wh(&page_bounds_for(below_limit, false, 360.0, side, false)),
            (8.0, 88.0, 743.0, 504.0)
        );
        assert_eq!(
            wh(&page_bounds_for(below_limit, true, 360.0, side, false)),
            (8.0, 88.0, 375.0, 504.0)
        );
        assert_eq!(
            wh(&panel_bounds(below_limit, true, 360.0, side, false)),
            (391.0, 88.0, 360.0, 504.0)
        );
        // Very small heights in side mode (wide enough for side, tiny height) never go negative.
        let flat_side = PhysicalSize::new(800, 10);
        assert_eq!(
            wh(&page_bounds_for(flat_side, true, 360.0, side, false)),
            (236.0, 8.0, 188.0, 0.0)
        );
        assert_eq!(
            wh(&panel_bounds(flat_side, true, 360.0, side, false)),
            (432.0, 8.0, 360.0, 0.0)
        );
        assert_eq!(
            wh(&page_bounds_for(
                PhysicalSize::new(0, 0),
                true,
                360.0,
                side,
                false
            )),
            (0.0, 0.0, 0.0, 0.0)
        );

        // Bookmarks bar adds 32px in top mode (120px total) and leaves side mode unchanged.
        assert_eq!(chrome_height(false), 88);
        assert_eq!(chrome_height(true), 120);
        assert_eq!(
            wh(&chrome_bounds(size, top, true)),
            (0.0, 0.0, 1024.0, 120.0)
        );
        assert_eq!(
            wh(&page_bounds_for(size, false, 360.0, top, true)),
            (8.0, 120.0, 1008.0, 640.0)
        );
        assert_eq!(
            wh(&page_bounds_for(size, true, 360.0, top, true)),
            (8.0, 120.0, 640.0, 640.0)
        );
        assert_eq!(
            wh(&panel_bounds(size, true, 360.0, top, true)),
            (656.0, 120.0, 360.0, 640.0)
        );
        // Side mode with bookmarks bar: grid lives inside the 236px column; page and panel stay at y=8.
        assert_eq!(
            wh(&chrome_bounds(size, side, true)),
            (0.0, 0.0, 236.0, 768.0)
        );
        assert_eq!(
            wh(&page_bounds_for(size, false, 360.0, side, true)),
            (236.0, 8.0, 780.0, 752.0)
        );
        assert_eq!(
            wh(&page_bounds_for(size, true, 360.0, side, true)),
            (236.0, 8.0, 412.0, 752.0)
        );
        assert_eq!(
            wh(&panel_bounds(size, true, 360.0, side, true)),
            (656.0, 8.0, 360.0, 752.0)
        );
        // Narrow window with side choice and bookmarks bar: falls back to top mode with 120px chrome.
        assert_eq!(
            wh(&chrome_bounds(below_limit, side, true)),
            (0.0, 0.0, 759.0, 120.0)
        );
        assert_eq!(
            wh(&page_bounds_for(below_limit, false, 360.0, side, true)),
            (8.0, 120.0, 743.0, 472.0)
        );
        assert_eq!(
            wh(&page_bounds_for(below_limit, true, 360.0, side, true)),
            (8.0, 120.0, 375.0, 472.0)
        );
        assert_eq!(
            wh(&panel_bounds(below_limit, true, 360.0, side, true)),
            (391.0, 120.0, 360.0, 472.0)
        );
        // Very small height with bookmarks bar never produces negative content height.
        assert_eq!(
            wh(&page_bounds_for(
                PhysicalSize::new(480, 100),
                false,
                0.0,
                top,
                true
            )),
            (8.0, 100.0, 464.0, 0.0)
        );
        // Frame colors match light, dark, and private specs and stay distinct.
        assert_eq!(
            frame_color(WindowKind::Normal, tao::window::Theme::Light),
            (0xE6, 0xE9, 0xF5, 255)
        );
        assert_eq!(
            frame_color(WindowKind::Normal, tao::window::Theme::Dark),
            (0x14, 0x18, 0x29, 255)
        );
        assert_eq!(
            frame_color(WindowKind::Private, tao::window::Theme::Light),
            (0x2E, 0x22, 0x38, 255)
        );
        assert_eq!(
            frame_color(WindowKind::Private, tao::window::Theme::Dark),
            (0x2E, 0x22, 0x38, 255)
        );
        // Drag-store clamp: 280..480, non-finite falls back to default.
        assert_eq!(clamp_panel_width(100.0), 280.0);
        assert_eq!(clamp_panel_width(999.0), 480.0);
        assert_eq!(clamp_panel_width(f64::NAN), PANEL_DEFAULT_WIDTH);
        assert_eq!(clamp_panel_width(f64::INFINITY), PANEL_DEFAULT_WIDTH);
        // Z-order rule: panel directly below chrome, above every page.
        assert!(panel_order_ok(3, 4, &[0, 1, 2]));
        assert!(!panel_order_ok(3, 5, &[0, 1, 2]));
        assert!(!panel_order_ok(3, 4, &[0, 1, 2, 4]));
    }

    #[test]
    fn acp_run_tracker_suppresses_stale_terminal_and_keeps_leftovers() {
        let mut tracker = AcpRunTracker::default();
        tracker.on_send("one".into(), crate::browser::bridge::TurnKind::Message);
        // Second prompt sent during Stopping, before turn 1 ends.
        assert!(!tracker.is_stale_text());
        tracker.on_send("two".into(), crate::browser::bridge::TurnKind::Summary);
        assert!(tracker.is_stale_text());
        // Turn 1's late end: suppressed (turn 2 outstanding).
        assert!(tracker.on_terminal());
        assert!(!tracker.is_stale_text());
        assert!(!tracker.new_line_pending);
        tracker.new_line_pending = true;
        // Turn 2's end: delivered; nothing left over.
        assert!(!tracker.on_terminal());
        assert!(tracker.take_leftovers_reset().is_empty());
        // Process dies under a prompt sent during Stopping: the text
        // survives for relaunch on a fresh process.
        tracker.on_send("three".into(), crate::browser::bridge::TurnKind::Message);
        tracker.on_send("four".into(), crate::browser::bridge::TurnKind::Summary);
        assert!(tracker.on_terminal()); // three ended, four outstanding
        let leftovers = tracker.take_leftovers_reset();
        assert_eq!(
            leftovers,
            vec![(
                "four".to_string(),
                crate::browser::bridge::TurnKind::Summary
            )],
            "a summary prompt keeps its kind through relaunch"
        );
        assert!(tracker.new_line_pending, "caller keeps the fresh-line flag");
        // Idle terminal (no outstanding prompt) is never suppressed.
        assert!(!tracker.on_terminal());
    }

    #[test]
    fn error_card_copy_exact_and_refusal_reason_cut() {
        let crash = crash_card_data("Claude Code");
        assert_eq!(crash.kind, "crash");
        assert_eq!(crash.heading, "Claude Code stopped unexpectedly.");
        assert_eq!(
            crash.body,
            "Your page work so far is unchanged. Restart Claude Code to keep chatting — the conversation will start over."
        );
        assert_eq!(crash.primary_label, "Restart Claude Code");

        let node = error_card_data("missing_binary:node", None, "Claude Code", "claude")
            .expect("node card");
        assert_eq!(node.heading, "Node.js is needed by Claude Code.");
        assert_eq!(
            node.body,
            "Lume couldn't find Node.js, which Claude Code runs on. Install Node 22 or later, then try again. Check in Terminal: `node --version`"
        );
        assert_eq!(node.primary_label, "Try again");

        let cli = error_card_data("missing_binary:opencode", None, "opencode", "opencode")
            .expect("cli card");
        assert_eq!(cli.heading, "Lume couldn't find opencode.");
        assert_eq!(
            cli.body,
            "Install opencode, then try again. Check in Terminal: `opencode --version`"
        );

        let dl =
            error_card_data("initialize_failed", None, "Codex", "codex").expect("download card");
        assert_eq!(dl.heading, "Lume couldn't download the Codex connector.");
        assert_eq!(dl.body, "Check your connection, then try again.");

        let auth = error_card_data(
            "agent_error_-32000",
            Some("Authentication required".into()),
            "Claude Code",
            "claude",
        )
        .expect("auth card");
        assert_eq!(auth.heading, "Claude Code is not signed in.");
        assert!(auth.body.contains("claude auth login"), "{}", auth.body);
        assert!(
            auth.body.contains("never asks for your password"),
            "{}",
            auth.body
        );

        // Refusal with a reason: card carrying the (already cut) reason.
        let long = crate::acp::client::sanitize_reason(&"x".repeat(500)).unwrap();
        assert_eq!(long.chars().count(), 281, "280 chars + ellipsis");
        let refused = error_card_data("agent_error_-32000", Some(long.clone()), "Codex", "codex")
            .expect("refusal card");
        assert_eq!(refused.heading, "Codex couldn't do that.");
        assert_eq!(refused.reason.as_deref(), Some(long.as_str()));
        assert_eq!(
            refused.body,
            "You can try again later, or pick another agent above."
        );

        // No reason: no card (inline refusal line is emitted instead).
        assert!(error_card_data("agent_error_-32603", None, "Codex", "codex").is_none());
        assert!(error_card_data("turn_active", None, "Codex", "codex").is_none());

        // Install links ride the missing-tool cards only.
        assert_eq!(
            node.link,
            Some(("https://nodejs.org", "https://nodejs.org"))
        );
        assert_eq!(
            cli.link,
            Some(("https://opencode.ai/docs/", "https://opencode.ai/docs/"))
        );
        assert_eq!(dl.link, None);
        assert_eq!(auth.link, None);
        // opencode never answers initialize: crash card, not download.
        let oc_init =
            error_card_data("initialize_failed", None, "opencode", "opencode").expect("crash");
        assert_eq!(oc_init.kind, "crash");
        assert_eq!(oc_init.heading, "opencode stopped unexpectedly.");
        // Per-agent sign-in commands, exact.
        let codex_auth = error_card_data(
            "agent_error_-32000",
            Some("Authentication required".into()),
            "Codex",
            "codex",
        )
        .expect("codex auth card");
        assert_eq!(codex_auth.heading, "Codex is not signed in.");
        assert!(
            codex_auth.body.contains("codex login"),
            "{}",
            codex_auth.body
        );
        let oc_auth = error_card_data(
            "agent_error_-32000",
            Some("Authentication required".into()),
            "opencode",
            "opencode",
        )
        .expect("opencode auth card");
        assert_eq!(oc_auth.heading, "opencode is not signed in.");
        assert!(
            oc_auth.body.contains("opencode auth login"),
            "{}",
            oc_auth.body
        );
        // No card ever carries a curl-pipe-shell install line.
        for card in [&node, &cli, &dl, &auth, &codex_auth, &oc_auth, &oc_init] {
            let all = format!("{} {} {}", card.heading, card.body, card.primary_label);
            assert!(!all.contains("curl"), "{all}");
            assert!(!all.contains("| bash") && !all.contains("|bash"), "{all}");
        }
    }

    #[test]
    fn api_error_cards_map_lume_api_and_omit_terminal_copy() {
        let conn = super::super::settings::ApiConnection::validate(
            &super::super::settings::new_api_connection_id(),
            "OpenCode Go",
            "https://opencode.ai/inference/go/openai/v1",
            "deepseek-v4.1-flash",
        )
        .unwrap();
        let def = crate::acp::agent::api_agent_def(&conn);

        let auth = error_card_data_for_def(
            &def,
            "lume_api:auth",
            Some("api_key_expired: create a new key".into()),
            &conn.name,
        )
        .expect("api auth card");
        assert_eq!(auth.kind, "settings");
        assert_eq!(auth.heading, "The key was refused");
        assert_eq!(
            auth.reason.as_deref(),
            Some("api_key_expired: create a new key")
        );
        assert_eq!(auth.primary_label, "Open Settings");

        let mut cards = vec![auth];
        for (kind, reason) in [
            ("rate_limit", "Too many requests"),
            ("model", "Unknown model"),
            ("unreachable", "Connection refused"),
            ("bad_response", "Invalid JSON"),
            ("service", "Upstream 503"),
        ] {
            let card = error_card_data_for_def(
                &def,
                &format!("lume_api:{kind}"),
                Some(reason.into()),
                &conn.name,
            )
            .expect("api other card");
            assert_eq!(card.kind, "retry");
            assert_eq!(card.reason.as_deref(), Some(reason));
            assert_eq!(card.primary_label, "Try again");
            cards.push(card);
        }

        let kc = error_card_data_for_def(&def, "keychain_failed", None, &conn.name)
            .expect("keychain card");
        assert_eq!(kc.kind, "retry");
        #[cfg(windows)]
        assert!(
            kc.heading.contains("Windows Credential Manager"),
            "{}",
            kc.heading
        );
        #[cfg(not(windows))]
        assert!(kc.heading.contains("Keychain"), "{}", kc.heading);
        assert_eq!(kc.primary_label, "Try again");
        cards.push(kc);

        // Even a generic -32000 Authentication required or missing binary on an
        // API connection (or a removed api-<uuid>) must never show Terminal copy.
        let generic_auth = error_card_data(
            "agent_error_-32000",
            Some("Authentication required".into()),
            "OpenCode Go",
            &conn.id,
        )
        .expect("api generic auth");
        assert_eq!(generic_auth.kind, "settings");
        assert_eq!(generic_auth.heading, "The key was refused");
        cards.push(generic_auth);

        let missing_helper =
            error_card_data_for_def(&def, "missing_binary:lume-agent", None, &conn.name)
                .expect("missing helper card");
        cards.push(missing_helper);

        for card in &cards {
            let all = format!("{} {} {}", card.heading, card.body, card.primary_label);
            assert!(!all.contains("Terminal"), "Terminal copy leaked: {all}");
            assert!(
                !all.contains("never asks for your password")
                    && !all.contains("never asks for your key"),
                "CLI no-key copy leaked: {all}"
            );
        }
    }

    #[test]
    fn api_key_belongs_to_one_origin() {
        use super::super::settings::ApiConnection;
        use crate::acp::keychain::{KeyStore, MemoryKeyStore, SecretKey};

        let id = super::super::settings::new_api_connection_id();
        let conn = |url| ApiConnection::validate(&id, "Go", url, "").unwrap();
        let first = conn("https://a.example/v1").key_account();
        assert_eq!(first, conn("https://a.example/v2").key_account());
        let second = conn("https://a.example:8443/v1").key_account();
        let store = MemoryKeyStore::new();
        let (one, two) = (SecretKey::new("k1".into()), SecretKey::new("k2".into()));
        let save = |account: &str, old: Option<&str>, key, clear| {
            apply_api_key_mutation(&store, account, old, key, clear)
        };

        assert_eq!(save(&first, None, Some(&one), false), Ok((true, false)));
        assert_eq!(save(&first, None, None, false), Ok((true, false)));
        // New origin without a key: nothing is carried over.
        assert_eq!(save(&second, Some(&first), None, false), Ok((false, true)));
        assert_eq!(
            (store.get(&first), store.get(&second)),
            (Ok(None), Ok(None))
        );
        // New origin with a key: the old address never sees it.
        assert_eq!(save(&first, None, Some(&one), false), Ok((true, false)));
        assert_eq!(
            save(&second, Some(&first), Some(&two), false),
            Ok((true, false))
        );
        assert_eq!(
            (store.get(&first), store.get(&second)),
            (Ok(None), Ok(Some(two.clone())))
        );
        assert_eq!(save(&second, None, None, true), Ok((false, true)));
        assert_eq!(store.get(&second), Ok(None));
        // A failed save leaves the old key in place.
        assert_eq!(save(&first, None, Some(&one), false), Ok((true, false)));
        store.set_fail_writes(true);
        assert!(save(&second, Some(&first), Some(&one), false).is_err());
        assert_eq!(store.get(&first), Ok(Some(one)));
    }

    #[test]
    fn mention_list_skips_blank_tabs_and_names_twins_apart() {
        use super::super::tabs::{TabId, TabState};
        let tab = |id, title: &str, url: &str| {
            let mut t = TabState::new(TabId(id));
            t.title = title.into();
            t.url = url.into();
            t
        };
        let list = super::super::window::mention_tabs(&[
            tab(1, "New Tab", ""),
            tab(2, "Inbox", "https://mail.example.com/a"),
            tab(3, "Inbox", "https://mail.example.com/b"),
            tab(4, "", "https://example.com/"),
        ]);
        let got: Vec<_> = list.iter().map(|t| (t.id, t.label.as_str())).collect();
        assert_eq!(got, [(2, "Inbox"), (3, "Inbox (2)"), (4, "example.com")]);
    }

    #[test]
    fn summarize_guard_matrix_and_chip_labels() {
        use super::super::window::{chip_label_for, summarize_reason_for};
        // Enabled on a loaded normal page.
        assert_eq!(
            summarize_reason_for(false, Some("https://example.com/"), false, false, false),
            None
        );
        // Each disabled state carries its exact UI-SPEC reason.
        assert_eq!(
            summarize_reason_for(true, Some("https://example.com/"), false, false, false)
                .as_deref(),
            Some("Summarize is not available in a private window")
        );
        assert_eq!(
            summarize_reason_for(false, Some("https://example.com/"), false, false, true)
                .as_deref(),
            Some("Wait for the current reply to finish")
        );
        assert_eq!(
            summarize_reason_for(false, Some(""), false, false, false).as_deref(),
            Some("Nothing to summarize on a new tab")
        );
        assert_eq!(
            summarize_reason_for(false, None, false, false, false).as_deref(),
            Some("Nothing to summarize on a new tab")
        );
        assert_eq!(
            summarize_reason_for(false, Some("https://example.com/"), true, false, false)
                .as_deref(),
            Some("Wait for the page to finish loading")
        );
        assert_eq!(
            summarize_reason_for(false, Some("https://example.com/"), false, true, false)
                .as_deref(),
            Some("Nothing to summarize on an error page")
        );
        // Chip table.
        assert_eq!(chip_label_for(true, Some(("T", "https://x/", None))), None);
        assert_eq!(
            chip_label_for(false, None).as_deref(),
            Some("No page attached")
        );
        assert_eq!(
            chip_label_for(false, Some(("", "about:blank", None))).as_deref(),
            Some("No page attached")
        );
        assert_eq!(
            chip_label_for(false, Some(("My Title", "https://example.com/a", None))).as_deref(),
            Some("For: My Title")
        );
        assert_eq!(
            chip_label_for(false, Some(("", "https://example.com/a", None))).as_deref(),
            Some("For: example.com")
        );
        assert_eq!(
            chip_label_for(
                false,
                Some((
                    "Error heading",
                    "https://example.com/a",
                    Some("https://bad.example.org/x")
                ))
            )
            .as_deref(),
            Some("For: bad.example.org")
        );
        // Long titles truncate at 32 chars + ellipsis.
        let long = "a".repeat(50);
        let label = chip_label_for(false, Some((&long, "https://example.com/", None))).unwrap();
        assert_eq!(label, format!("For: {}…", "a".repeat(32)));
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
            pin_url: None,
            pin_title: None,
            pin_favicon: None,
            group_id: None,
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
            chrome_url(WindowKind::Private, TabLayout::Top, false),
            "lume://chrome/chrome.html?private=1"
        );
        assert_eq!(
            chrome_url(WindowKind::Private, TabLayout::Side, false),
            "lume://chrome/chrome.html?private=1&side=1"
        );
        assert_eq!(
            chrome_url(WindowKind::Normal, TabLayout::Top, false),
            "lume://chrome/chrome.html"
        );
        assert_eq!(
            chrome_url(WindowKind::Normal, TabLayout::Side, false),
            "lume://chrome/chrome.html?side=1"
        );
        assert_eq!(
            chrome_url(WindowKind::Normal, TabLayout::Top, true),
            "lume://chrome/chrome.html?bar=1"
        );
        assert_eq!(
            chrome_url(WindowKind::Private, TabLayout::Side, true),
            "lume://chrome/chrome.html?private=1&side=1&bar=1"
        );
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
            groups: Vec::new(),
        };
        let (tabs, active, groups) = restore_plan(&snap);
        assert!(groups.is_empty());
        assert_eq!(
            tabs.iter().map(|t| t.id).collect::<Vec<_>>(),
            vec![TabId(1), TabId(2), TabId(4)]
        );
        assert_eq!(active, Some(TabId(2)));
        // All start sleeping; only the active is woken by the caller.
        assert!(tabs.iter().all(|t| t.sleeping && !t.live));
        assert_eq!(tabs[0].scroll_y, 10.0);
    }

    /// Both switches are private WebKit API behind respondsToSelector: if
    /// a macOS update drops one, agent tabs would silently take the
    /// user's keyboard or freeze while covered. Fail here instead.
    #[cfg(target_os = "macos")]
    #[test]
    fn private_webkit_switches_still_exist() {
        use objc2::ClassType;
        let class = objc2_web_kit::WKWebView::class();
        for sel in [
            objc2::sel!(_setShouldSuppressFirstResponderChanges:),
            objc2::sel!(_setWindowOcclusionDetectionEnabled:),
        ] {
            assert!(class.instance_method(sel).is_some(), "WKWebView lost {sel}");
        }
    }

    #[test]
    fn persisted_tabs_exclude_agent_owned_rows() {
        use super::super::tabs::{TabOwner, TabState};
        let mut user = TabState::new(TabId(1));
        user.owner = TabOwner::User;
        let mut agent = TabState::new(TabId(2));
        agent.owner = TabOwner::Agent(9);
        let mut user2 = TabState::new(TabId(3));
        user2.owner = TabOwner::User;
        let tabs = vec![user, agent, user2];
        let kept: Vec<u64> = Shared::persisted_tabs(&tabs)
            .iter()
            .map(|t| t.id.0)
            .collect();
        assert_eq!(kept, vec![1, 3]);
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
            groups: Vec::new(),
        };
        assert_eq!(restore_plan(&snap).1, Some(TabId(1)));
        // Neither -> first tab.
        let snap2 = SessionSnapshot {
            window_id: "w".into(),
            active_tab_id: None,
            tabs: vec![row(5, 0, "https://a.example/", false)],
            groups: Vec::new(),
        };
        assert_eq!(restore_plan(&snap2).1, Some(TabId(5)));
        // Empty snapshot -> no tabs (caller opens a fresh new-tab).
        let snap3 = SessionSnapshot {
            window_id: "w".into(),
            active_tab_id: None,
            tabs: vec![],
            groups: Vec::new(),
        };
        assert!(restore_plan(&snap3).0.is_empty());
    }

    #[test]
    fn user_input_pause_decision_table() {
        use super::super::tabs::TabOwner;
        let launched_tab = InputSurface::PageTab {
            owner: TabOwner::Agent(7),
            external_tab: false,
        };
        let external_tab = InputSurface::PageTab {
            owner: TabOwner::Agent(7),
            external_tab: true,
        };
        let user_tab = InputSurface::PageTab {
            owner: TabOwner::User,
            external_tab: false,
        };
        let cases: &[(&str, InputSurface, UserInputKind, bool, bool, bool)] = &[
            (
                "mouse down in own launched agent tab during active turn pauses",
                launched_tab,
                UserInputKind::MouseDown,
                true,
                true,
                true,
            ),
            (
                "plain key down in own launched agent tab during active turn pauses",
                launched_tab,
                UserInputKind::KeyDown {
                    command_held: false,
                },
                true,
                true,
                true,
            ),
            (
                "Command shortcut in agent tab does not pause",
                launched_tab,
                UserInputKind::KeyDown { command_held: true },
                true,
                true,
                false,
            ),
            (
                "idle conversation (no active turn) does not pause",
                launched_tab,
                UserInputKind::MouseDown,
                false,
                true,
                false,
            ),
            (
                "agent tab belonging to another conversation does not pause",
                launched_tab,
                UserInputKind::MouseDown,
                true,
                false,
                false,
            ),
            (
                "external agent tab does not pause (D-11 handles it)",
                external_tab,
                UserInputKind::MouseDown,
                true,
                true,
                false,
            ),
            (
                "user tab does not pause",
                user_tab,
                UserInputKind::MouseDown,
                true,
                true,
                false,
            ),
            (
                "chrome / tab strip click does not pause",
                InputSurface::Chrome,
                UserInputKind::MouseDown,
                true,
                true,
                false,
            ),
            (
                "chat panel click does not pause",
                InputSurface::Panel,
                UserInputKind::MouseDown,
                true,
                true,
                false,
            ),
            (
                "menu or other window click does not pause",
                InputSurface::MenuOrOther,
                UserInputKind::MouseDown,
                true,
                true,
                false,
            ),
        ];
        for (name, surface, kind, turn_active, owner_matches, want) in cases {
            assert_eq!(
                should_pause_on_user_input(*surface, *kind, *turn_active, *owner_matches),
                *want,
                "case '{name}' failed"
            );
        }
    }

    #[test]
    fn visit_rule_matrix_and_private_window_never_records() {
        let normal = VisitFacts {
            private: false,
            user_tab: true,
            lume_page: false,
            extension: false,
            error_page: false,
            restored_or_woken: false,
        };
        assert!(should_record_visit(normal, "https://example.com/a"));
        assert!(should_record_visit(normal, "http://example.com/a"));
        for url in [
            "file:///tmp/x",
            "about:blank",
            "javascript:void(0)",
            "lume://chrome/pages.html",
            "",
        ] {
            assert!(!should_record_visit(normal, url), "url={url}");
        }
        let blocked = [
            VisitFacts {
                private: true,
                ..normal
            },
            VisitFacts {
                user_tab: false,
                ..normal
            },
            VisitFacts {
                lume_page: true,
                ..normal
            },
            VisitFacts {
                extension: true,
                ..normal
            },
            VisitFacts {
                error_page: true,
                ..normal
            },
            VisitFacts {
                restored_or_woken: true,
                ..normal
            },
        ];
        for facts in blocked {
            assert!(
                !should_record_visit(facts, "https://example.com/a"),
                "{facts:?}"
            );
        }
        // The private window rule alone keeps every address out.
        assert!(!should_record_visit(
            VisitFacts {
                private: true,
                ..normal
            },
            "https://private.example/"
        ));
    }

    #[test]
    fn lume_page_tab_record_is_authoritative_and_hidden_from_agent_and_session() {
        use super::super::tabs::{TabOwner, TabState};
        let mut lume = TabState::new(TabId(7));
        lume.lume_page = true;
        lume.title = "History".into();
        assert!(is_lume_tab(&lume));
        assert!(!agent_sees_tab(&lume));
        assert!(!agent_may_drive(&lume));
        assert!(!session_tab_allowed(&lume));
        assert!(mention_tabs(&[lume.clone()]).is_empty());
        let mut user = TabState::new(TabId(8));
        user.url = "https://example.com/".into();
        assert!(agent_sees_tab(&user));
        assert!(agent_may_drive(&user));
        assert!(session_tab_allowed(&user));
        // A URL that merely looks like the Lume page is not the record.
        let mut fake = TabState::new(TabId(9));
        fake.url = "lume://chrome/pages.html#history".into();
        assert!(!is_lume_tab(&fake));
        // A real record with a blank address still wins.
        let mut blank_lume = TabState::new(TabId(10));
        blank_lume.lume_page = true;
        blank_lume.url = String::new();
        assert!(is_lume_tab(&blank_lume));
        assert!(!agent_may_drive(&blank_lume));

        let mut agent = TabState::new(TabId(11));
        agent.owner = TabOwner::Agent(3);
        agent.url = "https://agent.example/".into();
        let tabs = vec![user.clone(), lume.clone(), agent];
        let kept: Vec<u64> = Shared::persisted_tabs(&tabs)
            .iter()
            .map(|t| t.id.0)
            .collect();
        assert_eq!(kept, vec![8]);
    }

    #[test]
    fn missing_state_only_for_finished_files_that_are_gone() {
        assert_eq!(page_download_state("done", true), "done");
        assert_eq!(page_download_state("done", false), "missing");
        assert_eq!(page_download_state("failed", false), "failed");
        assert_eq!(page_download_state("cancelled", false), "cancelled");
        assert_eq!(page_download_state("running", false), "running");
    }
    #[test]
    fn settings_change_diff_marks_only_changed_fields() {
        let base = Settings::default();
        assert!(!diff_settings(&base, &base.clone()).any());
        type Change = fn(&mut Settings);
        let cases: Vec<(&str, Change)> = vec![
            ("theme", |s| s.theme = "dark".into()),
            ("colors", |s| s.color_theme = "forest".into()),
            ("colors", |s| s.wallpaper = "mist".into()),
            ("layout", |s| s.tabs_side = true),
            ("bookmarks_bar", |s| s.bookmarks_bar = false),
            ("bookmarks_side_open", |s| s.bookmarks_side_open = true),
            ("agent", |s| s.agent = "codex".into()),
            ("ads", |s| s.block_ads = false),
            ("ads", |s| s.ads_allowed_sites = vec!["example.com".into()]),
            ("cookies", |s| {
                s.cookies_blocked_sites = vec!["example.com".into()]
            }),
            ("search", |s| s.search_engine = "bing".into()),
            ("sleep", |s| s.sleep_minutes = 0),
            ("sleep", |s| s.never_sleep = vec!["example.com".into()]),
            ("downloads", |s| s.ask_where_to_save = true),
            ("downloads", |s| s.download_dir = "/tmp".into()),
            ("reopen", |s| s.reopen_tabs = false),
            ("autoplay", |s| s.block_autoplay = true),
        ];
        for (field, change) in cases {
            let mut next = base.clone();
            change(&mut next);
            let diff = diff_settings(&base, &next);
            let flags = [
                ("theme", diff.theme),
                ("colors", diff.colors),
                ("layout", diff.layout),
                ("bookmarks_bar", diff.bookmarks_bar),
                ("bookmarks_side_open", diff.bookmarks_side_open),
                ("agent", diff.agent),
                ("ads", diff.ads),
                ("cookies", diff.cookies),
                ("search", diff.search),
                ("sleep", diff.sleep),
                ("downloads", diff.downloads),
                ("reopen", diff.reopen),
                ("autoplay", diff.autoplay),
            ];
            for (name, set) in flags {
                assert_eq!(set, name == field, "field {field} changed; {name} flag");
            }
        }
    }

    #[test]
    fn bookmark_open_rejects_non_http_folder_and_unknown_ids() {
        let dir = std::env::temp_dir().join(format!("lume-bm-open-{}", uuid::Uuid::new_v4()));
        let path = dir.join("library.db");
        let lib = crate::browser::library::LibraryStore::spawn(path.clone());
        let ok_id = lib
            .save_bookmark(None, None, "Rust", Some("https://rust-lang.org/"))
            .unwrap();
        let folder_id = lib.save_bookmark(None, None, "Folder", None).unwrap();
        lib.flush();
        // Insert dangerous schemes directly as an old or imported database might hold.
        let (js_id, file_id) = {
            let conn = rusqlite::Connection::open(&path).unwrap();
            conn.execute(
                "INSERT INTO bookmarks (parent, title, url, position) VALUES (NULL, 'JS', 'javascript:alert(1)', 2)",
                [],
            )
            .unwrap();
            let js_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO bookmarks (parent, title, url, position) VALUES (NULL, 'File', 'file:///etc/passwd', 3)",
                [],
            )
            .unwrap();
            let file_id = conn.last_insert_rowid();
            (js_id, file_id)
        };
        assert_eq!(
            resolve_bookmark_open(&lib, ok_id).as_deref(),
            Some("https://rust-lang.org/")
        );
        assert_eq!(resolve_bookmark_open(&lib, folder_id), None);
        assert_eq!(resolve_bookmark_open(&lib, js_id), None);
        assert_eq!(resolve_bookmark_open(&lib, file_id), None);
        assert_eq!(resolve_bookmark_open(&lib, 999_999), None);
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn favicon_recording_ignores_private_windows_and_unbookmarked_hosts() {
        let dir = std::env::temp_dir().join(format!("lume-bm-priv-{}", uuid::Uuid::new_v4()));
        let path = dir.join("library.db");
        let lib = crate::browser::library::LibraryStore::spawn(path);
        lib.save_bookmark(None, None, "Rust", Some("https://rust-lang.org/"))
            .unwrap();
        // Private window must never write icons, even for a bookmarked host.
        assert!(!record_favicon_for_bookmark(
            &lib,
            true,
            "https://rust-lang.org/",
            Some("https://rust-lang.org/favicon.png")
        ));
        assert!(lib.bookmarks_with_icons().1.is_empty());
        // Normal window skips unbookmarked host.
        assert!(!record_favicon_for_bookmark(
            &lib,
            false,
            "https://other.example/",
            Some("https://other.example/favicon.png")
        ));
        assert!(lib.bookmarks_with_icons().1.is_empty());
        // Normal window stores icon for bookmarked host.
        assert!(record_favicon_for_bookmark(
            &lib,
            false,
            "https://rust-lang.org/learn",
            Some("https://rust-lang.org/favicon.png")
        ));
        assert_eq!(
            lib.bookmarks_with_icons()
                .1
                .get("rust-lang.org")
                .map(String::as_str),
            Some("https://rust-lang.org/favicon.png")
        );
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn connection_rule_empty_open_and_old_chat() {
        let mut conn = ConnectionState::new("claude");
        assert_eq!(conn.active_id, "claude");
        // Empty conversation follows the setting at once.
        assert!(conn.agent_setting_changed("codex"));
        assert_eq!(conn.active_id, "codex");
        assert!(!conn.agent_setting_changed("codex"));
        // Open conversation keeps its agent.
        conn.mark_conversation();
        assert!(!conn.agent_setting_changed("opencode"));
        assert_eq!(conn.active_id, "codex");
        // Ending it starts the next conversation with the setting.
        conn.reset("opencode");
        assert_eq!(conn.active_id, "opencode");
        assert!(!conn.has_messages);
        // An old chat opens with its own agent, then the setting wins again.
        conn.open_chat("claude", true);
        assert_eq!(conn.active_id, "claude");
        assert!(conn.has_messages);
        assert!(!conn.agent_setting_changed("opencode"));
        conn.reset("opencode");
        assert_eq!(conn.active_id, "opencode");
        // Unknown chat agent does not replace the current one.
        conn.open_chat("ghost", false);
        assert_eq!(conn.active_id, "opencode");
        assert!(conn.has_messages);
    }

    #[test]
    fn linked_tab_inherits_opener_bridge_last_when_agent_acted_last() {
        let now = Instant::now();
        let old_bridge = now - Duration::from_secs(60);
        let older_user = now - Duration::from_secs(120);
        let newer_user = now - Duration::from_secs(10);

        // User tab with agent last (even >5s ago): inherits opener's bridge_last.
        assert_eq!(
            linked_tab_bridge_last(false, Some(old_bridge), None, now),
            Some(old_bridge)
        );
        assert_eq!(
            linked_tab_bridge_last(false, Some(old_bridge), Some(older_user), now),
            Some(old_bridge)
        );
        // User acted more recently or at the same time: no inheritance.
        assert_eq!(
            linked_tab_bridge_last(false, Some(old_bridge), Some(newer_user), now),
            None
        );
        assert_eq!(
            linked_tab_bridge_last(false, Some(old_bridge), Some(old_bridge), now),
            None
        );
        assert_eq!(linked_tab_bridge_last(false, None, None, now), None);
        assert_eq!(
            linked_tab_bridge_last(false, None, Some(older_user), now),
            None
        );
        // Agent-owned tab always gets `now`.
        assert_eq!(linked_tab_bridge_last(true, None, None, now), Some(now));
        assert_eq!(
            linked_tab_bridge_last(true, Some(old_bridge), Some(newer_user), now),
            Some(now)
        );
    }

    #[test]
    fn failed_settings_save_keeps_old_value_and_unlocks_settings_during_write() {
        let settings = std::sync::Arc::new(Mutex::new(Settings::default()));
        let write_lock = std::sync::Arc::new(Mutex::new(()));

        // 1) Failed save leaves memory untouched and does not hold `settings` during save.
        let s_ref = settings.clone();
        let err = update_settings_with(
            &settings,
            &write_lock,
            |s| {
                s.set("theme", serde_json::json!("dark"));
            },
            move |_candidate| {
                // Readers must not block while disk I/O is running.
                let guard = s_ref
                    .try_lock()
                    .expect("settings lock must not be held while writing");
                assert_eq!(guard.theme, "system");
                drop(guard);
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "read-only disk",
                ))
            },
        );
        assert!(err.is_err());
        assert_eq!(settings.lock().unwrap().theme, "system");

        // 2) Two concurrent changes in a row must not lose either update.
        let dir = std::env::temp_dir().join(format!("lume-settings-seq-{}", uuid::Uuid::new_v4()));
        let path = dir.join("settings.json");
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();

        let s1 = settings.clone();
        let w1 = write_lock.clone();
        let p1 = path.clone();
        let t1 = std::thread::spawn(move || {
            update_settings_with(
                &s1,
                &w1,
                |s| {
                    s.set("theme", serde_json::json!("dark"));
                },
                move |candidate| {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                    super::super::settings::save(&p1, candidate)
                },
            )
            .unwrap()
        });

        entered_rx.recv().unwrap();
        let s2 = settings.clone();
        let w2 = write_lock.clone();
        let p2 = path.clone();
        let t2 = std::thread::spawn(move || {
            update_settings_with(
                &s2,
                &w2,
                |s| {
                    s.set("tabs_side", serde_json::json!(true));
                },
                move |candidate| super::super::settings::save(&p2, candidate),
            )
            .unwrap()
        });

        std::thread::sleep(Duration::from_millis(20));
        let _ = release_tx.send(());
        assert!(t1.join().unwrap().is_some());
        assert!(t2.join().unwrap().is_some());

        let final_mem = settings.lock().unwrap().clone();
        let final_disk = super::super::settings::load(&path);
        assert_eq!(final_mem.theme, "dark");
        assert!(final_mem.tabs_side);
        assert_eq!(final_disk, final_mem);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unchanged_settings_skip_disk_write() {
        let settings = Mutex::new(Settings::default());
        let write_lock = Mutex::new(());
        let mut writes = 0usize;

        // No-op valid value: no write.
        let res = update_settings_with(
            &settings,
            &write_lock,
            |s| {
                s.set("theme", serde_json::json!("system"));
            },
            |_| {
                writes += 1;
                Ok(())
            },
        )
        .unwrap();
        assert!(res.is_none());
        assert_eq!(writes, 0);

        // Rejected invalid value: no write.
        let res = update_settings_with(
            &settings,
            &write_lock,
            |s| {
                s.set("theme", serde_json::json!("neon"));
            },
            |_| {
                writes += 1;
                Ok(())
            },
        )
        .unwrap();
        assert!(res.is_none());
        assert_eq!(writes, 0);

        // Real change: writes once.
        let res = update_settings_with(
            &settings,
            &write_lock,
            |s| {
                s.set("theme", serde_json::json!("dark"));
            },
            |_| {
                writes += 1;
                Ok(())
            },
        )
        .unwrap();
        assert!(res.is_some());
        assert_eq!(writes, 1);
    }

    #[test]
    fn downloads_poll_runs_on_open_while_running_and_once_on_end() {
        let now = Instant::now();
        let stale = now - Duration::from_millis(300);
        // Opening Downloads section always reads once (forced).
        assert_eq!(
            should_poll_page_downloads(false, 0, 0, 0, 0, Some(now)),
            Some(true)
        );
        // Idle with no changes does not poll.
        assert_eq!(
            should_poll_page_downloads(true, 0, 0, 1, 1, Some(stale)),
            None
        );
        // Download starts while section is open: reads immediately.
        assert_eq!(
            should_poll_page_downloads(true, 0, 1, 1, 2, Some(now)),
            Some(false)
        );
        // While running: skips inside 250ms, polls once 250ms passes.
        assert_eq!(
            should_poll_page_downloads(true, 1, 1, 2, 2, Some(now)),
            None
        );
        assert_eq!(
            should_poll_page_downloads(true, 1, 1, 2, 2, Some(stale)),
            Some(false)
        );
        // Download ends: reads once more immediately, then stops.
        assert_eq!(
            should_poll_page_downloads(true, 1, 0, 2, 3, Some(now)),
            Some(false)
        );
        assert_eq!(
            should_poll_page_downloads(true, 0, 0, 3, 3, Some(stale)),
            None
        );
        // A very fast download that starts and finishes between polls still appears.
        assert_eq!(
            should_poll_page_downloads(true, 0, 0, 3, 4, Some(now)),
            Some(false)
        );
    }
    #[test]
    fn restore_plan_pinned_opens_at_pin_address_and_keeps_group() {
        let groups = vec![TabGroup {
            id: GroupId(1),
            name: "Work".into(),
            color: GroupColor::Purple,
            collapsed: false,
        }];
        let mut pinned = row(1, 0, "https://last-page.example/", false);
        pinned.title = "Last Page".into();
        pinned.pin_url = Some("https://pinned.example/".into());
        pinned.pin_title = Some("Pinned".into());
        pinned.pin_favicon = Some("https://pinned.example/icon.png".into());
        pinned.group_id = Some(1);
        let mut grouped = row(2, 1, "https://grouped.example/", true);
        grouped.group_id = Some(1);
        let snap = SessionSnapshot {
            window_id: "w".into(),
            active_tab_id: Some(2),
            tabs: vec![pinned, grouped],
            groups: groups.clone(),
        };
        let (tabs, active, restored_groups) = restore_plan(&snap);
        assert_eq!(tabs.len(), 2);
        assert_eq!(tabs[0].url, "https://pinned.example/");
        assert_eq!(tabs[0].title, "Pinned");
        assert!(tabs[0].pin.is_some());
        assert!(tabs[0].group.is_none());
        assert_eq!(tabs[1].group, Some(GroupId(1)));
        assert_eq!(active, Some(TabId(2)));
        assert_eq!(restored_groups, groups);
        let mut model = super::super::tabs::TabModel::new();
        model.restore(tabs, active, restored_groups);
        assert_eq!(model.get(TabId(1)).unwrap().url, "https://pinned.example/");
    }

    #[test]
    fn reopen_tabs_off_restores_only_pinned_tabs_and_no_groups() {
        let mut pinned = row(1, 0, "https://last.example/", false);
        pinned.pin_url = Some("https://pin.example/".into());
        pinned.pin_title = Some("Pin".into());
        let mut normal = row(2, 1, "https://grouped.example/", true);
        normal.group_id = Some(1);
        let snap = SessionSnapshot {
            window_id: "w".into(),
            active_tab_id: Some(2),
            tabs: vec![pinned, normal],
            groups: vec![TabGroup {
                id: GroupId(1),
                name: "G".into(),
                color: GroupColor::Green,
                collapsed: false,
            }],
        };
        let only_pins = snapshot_for_startup(snap.clone(), false).unwrap();
        assert_eq!(only_pins.tabs.len(), 1);
        assert_eq!(only_pins.tabs[0].tab_id, 1);
        assert!(only_pins.tabs[0].pin_url.is_some());
        assert!(only_pins.groups.is_empty());
        let (tabs, active, groups) = restore_plan(&only_pins);
        assert_eq!(tabs.len(), 1);
        assert_eq!(tabs[0].url, "https://pin.example/");
        assert_eq!(active, Some(TabId(1)));
        assert!(groups.is_empty());
        let all = snapshot_for_startup(snap, true).unwrap();
        assert_eq!(all.tabs.len(), 2);
        assert_eq!(all.groups.len(), 1);
        let empty = SessionSnapshot {
            window_id: "w".into(),
            active_tab_id: None,
            tabs: vec![row(3, 0, "https://plain.example/", true)],
            groups: Vec::new(),
        };
        assert!(snapshot_for_startup(empty, false).is_none());
    }

    #[test]
    fn restore_plan_reopen_off_without_pins_is_empty() {
        let snap = SessionSnapshot {
            window_id: "w".into(),
            active_tab_id: Some(1),
            tabs: vec![row(1, 0, "https://plain.example/", true)],
            groups: Vec::new(),
        };
        assert!(snapshot_for_startup(snap, false).is_none());
    }

    fn headless_shared(
        kind: WindowKind,
        with_writer: bool,
        hub: Option<super::super::bridge::ConversationHub>,
    ) -> (Shared, Option<std::sync::mpsc::Receiver<SessionSnapshot>>) {
        let (driver_tx, driver_rx) = std::sync::mpsc::channel();
        let (audit_tx, audit_rx) = std::sync::mpsc::channel();
        let (writer_tx, writer_rx) = if with_writer {
            let (tx, rx) = std::sync::mpsc::channel();
            (Some(tx), Some(rx))
        } else {
            (None, None)
        };
        #[allow(clippy::arc_with_non_send_sync)]
        let shared = Shared(Arc::new(Mutex::new(State {
            chrome: None,
            panel: None,
            panel_open: false,
            home: None,
            chats: None,
            chat: None,
            resume_chat: false,
            panel_opener: PanelOpener::None,
            panel_prev_focus: PanelPrevFocus::None,
            panel_ready: false,
            panel_early: Vec::new(),
            panel_width: PANEL_DEFAULT_WIDTH,
            pending_read_only: false,
            last_agent_status: None,
            audit_open: false,
            audit_last_sent_version: 0,
            audit_last_sent_at: None,
            audit_in_flight: false,
            audit_tx,
            audit_rx,
            acp_client: None,
            acp_client_agent: None,
            connection: ConnectionState::new("claude"),
            models: HashMap::new(),
            picked_models: HashMap::new(),
            acp_runs: AcpRunTracker::default(),
            last_failed_prompt: None,
            runtime: None,
            bridge_hub: hub,
            bridge_socket: None,
            window: None,
            size: PhysicalSize::new(1024, 768),
            #[cfg(windows)]
            scale_factor: 1.0,
            #[cfg(windows)]
            private_profile: None,
            #[cfg(windows)]
            html_fullscreen_entered_window: false,
            tab_layout: TabLayout::Top,
            bookmarks_bar: false,
            bookmarks_side_open: false,
            theme: tao::window::Theme::Light,
            window_fullscreen: false,
            #[cfg(target_os = "macos")]
            last_mouse_down: None,
            model: TabModel::new(),
            pages: HashMap::new(),
            agent_names: HashMap::new(),
            cheat_open: false,
            suggest: super::super::suggest::SuggestState::new(),
            external_access: false,
            address_focused: false,
            close_requested: false,
            kind,
            #[cfg(target_os = "macos")]
            private_store: None,
            #[cfg(target_os = "macos")]
            blocker_sent: None,
            #[cfg(any(target_os = "macos", windows))]
            downloads_sent: None,
            lume_page: None,
            lume_anchor: None,
            bookmark_sent: None,
            bookmarks_bar_sent: None,
            lume_ext_sent: None,
            lume_downloads_sig: None,
            lume_downloads_at: None,
            lume_downloads_shown: false,
            lume_downloads_running: 0,
            lume_downloads_ver: 0,
            lume_open: None,
            window_id: "test-win".into(),
            writer_tx,
            debouncer: Debouncer::new(Duration::from_secs(1)),
            driver_tx,
            driver_rx,
            driver_pending: Vec::new(),
            driver_shared: Arc::new(super::super::driver::js::DriverShared::default()),
            bridge_tabs: Arc::new(Mutex::new(Vec::new())),
            #[cfg(debug_assertions)]
            harness_started: false,
        })));
        (shared, writer_rx)
    }

    fn add_test_tab(shared: &Shared, url: &str, title: &str) -> TabId {
        let mut s = shared.0.lock().unwrap();
        let id = s.model.open();
        if let Some(t) = s.model.get_mut(id) {
            t.url = url.into();
            t.title = title.into();
            t.secure = is_secure(url);
        }
        s.pages.insert(id, PageRuntime::default());
        id
    }

    #[test]
    fn close_pinned_tab_keeps_it_resets_address_and_drops_grant() {
        let hub = super::super::bridge::ConversationHub::default();
        let (conv, _tok) = hub.mint_launched();
        let (shared, _rx) = headless_shared(WindowKind::Normal, true, Some(hub.clone()));
        let pin_id = add_test_tab(&shared, "https://pinned.example/", "Pinned");
        {
            let mut s = shared.0.lock().unwrap();
            s.model.get_mut(pin_id).unwrap().favicon =
                Some("https://pinned.example/icon.png".into());
        }
        assert!(shared.pin_tab(pin_id, None));
        let other_id = add_test_tab(&shared, "https://other.example/", "Other");
        {
            let mut s = shared.0.lock().unwrap();
            s.model.activate(pin_id);
            let t = s.model.get_mut(pin_id).unwrap();
            t.url = "https://away.example/article".into();
            t.title = "Away Article".into();
            t.favicon = Some("https://away.example/a.ico".into());
            t.scroll_y = 320.0;
        }
        hub.record_tab_grant_for_test(conv, pin_id);
        assert_eq!(hub.recorded_answer(conv, pin_id), Some(true));

        shared.close_tab(pin_id);

        let s = shared.0.lock().unwrap();
        let pin_tab = s.model.get(pin_id).expect("pinned tab must stay");
        assert!(pin_tab.pin.is_some());
        assert!(pin_tab.sleeping && !pin_tab.live);
        assert_eq!(pin_tab.url, "https://pinned.example/");
        assert_eq!(pin_tab.title, "Pinned");
        assert_eq!(
            pin_tab.favicon.as_deref(),
            Some("https://pinned.example/icon.png")
        );
        assert_eq!(pin_tab.scroll_y, 0.0);
        assert_eq!(s.model.active_id(), Some(other_id));
        assert!(!s.close_requested);
        drop(s);
        assert_eq!(
            hub.recorded_answer(conv, pin_id),
            None,
            "approval grant dropped"
        );
    }

    #[test]
    fn close_last_awake_tab_with_only_pins_left_opens_new_tab_then_closes_window() {
        let (shared, _rx) = headless_shared(WindowKind::Normal, true, None);
        let p1 = add_test_tab(&shared, "https://p1.example/", "P1");
        let p2 = add_test_tab(&shared, "https://p2.example/", "P2");
        assert!(shared.pin_tab(p1, None));
        assert!(shared.pin_tab(p2, None));
        {
            let mut s = shared.0.lock().unwrap();
            s.model.get_mut(p2).unwrap().mark_sleeping();
            s.model.activate(p1);
        }

        // Closing the only awake pin opens a New Tab and sleeps the pin.
        shared.close_tab(p1);
        let blank_id = {
            let s = shared.0.lock().unwrap();
            assert!(!s.close_requested);
            assert!(s.model.get(p1).unwrap().sleeping);
            assert!(s.model.get(p2).unwrap().sleeping);
            let active = s.model.active_tab().expect("new tab active");
            assert!(active.url.is_empty());
            assert!(active.pin.is_none());
            active.id
        };

        // Navigating that tab to a page and closing it opens a fresh New Tab instead of closing.
        {
            let mut s = shared.0.lock().unwrap();
            s.model.get_mut(blank_id).unwrap().url = "https://site.example/".into();
        }
        shared.close_tab(blank_id);
        let second_blank = {
            let s = shared.0.lock().unwrap();
            assert!(!s.close_requested);
            assert!(s.model.get(blank_id).is_none());
            let active = s.model.active_tab().expect("fresh new tab active");
            assert!(active.url.is_empty());
            active.id
        };

        // Closing the blank New Tab when only sleeping pins remain closes the window and keeps pins.
        shared.close_tab(second_blank);
        let s = shared.0.lock().unwrap();
        assert!(s.close_requested);
        assert!(s.model.get(second_blank).is_none());
        let snap = Shared::build_snapshot(&s);
        assert_eq!(snap.tabs.len(), 2);
        assert!(snap.tabs.iter().all(|r| r.pin_url.is_some()));
    }

    #[test]
    fn pin_refused_in_private_without_writer_and_for_lume_pages() {
        let (priv_win, _) = headless_shared(WindowKind::Private, false, None);
        let pt = add_test_tab(&priv_win, "https://example.com/", "Example");
        assert!(!priv_win.pin_tab(pt, None));
        assert!(
            priv_win
                .0
                .lock()
                .unwrap()
                .model
                .get(pt)
                .unwrap()
                .pin
                .is_none()
        );

        let (no_writer, _) = headless_shared(WindowKind::Normal, false, None);
        let nt = add_test_tab(&no_writer, "https://example.com/", "Example");
        assert!(!no_writer.pin_tab(nt, None));
        assert!(
            no_writer
                .0
                .lock()
                .unwrap()
                .model
                .get(nt)
                .unwrap()
                .pin
                .is_none()
        );

        let (normal, _) = headless_shared(WindowKind::Normal, true, None);
        let lume = add_test_tab(&normal, "https://lume.internal/", "Settings");
        normal
            .0
            .lock()
            .unwrap()
            .model
            .get_mut(lume)
            .unwrap()
            .lume_page = true;
        assert!(!normal.pin_tab(lume, None));
        assert!(
            normal
                .0
                .lock()
                .unwrap()
                .model
                .get(lume)
                .unwrap()
                .pin
                .is_none()
        );

        let blank = add_test_tab(&normal, "", "New Tab");
        assert!(!normal.pin_tab(blank, None));

        let ok_tab = add_test_tab(&normal, "https://rust-lang.org/", "Rust");
        assert!(normal.pin_tab(ok_tab, None));
        assert!(
            normal
                .0
                .lock()
                .unwrap()
                .model
                .get(ok_tab)
                .unwrap()
                .pin
                .is_some()
        );
    }

    #[test]
    fn pin_and_group_commands_with_unknown_ids_do_nothing() {
        let (shared, _) = headless_shared(WindowKind::Normal, true, None);
        let t = add_test_tab(&shared, "https://example.com/", "Example");
        for cmd in [
            ChromeCommand::PinTab {
                tab_id: 9999,
                to_index: Some(0),
            },
            ChromeCommand::UnpinTab {
                tab_id: 9999,
                to_index: Some(0),
            },
            ChromeCommand::ReturnToPin { tab_id: 9999 },
            ChromeCommand::MoveToGroup {
                tab_id: t.0,
                group_id: 9999,
            },
            ChromeCommand::MoveToGroup {
                tab_id: 9999,
                group_id: 9999,
            },
            ChromeCommand::UngroupTab { tab_id: 9999 },
            ChromeCommand::RenameGroup {
                group_id: 9999,
                name: "X".into(),
            },
            ChromeCommand::SetGroupColor {
                group_id: 9999,
                color: "blue".into(),
            },
            ChromeCommand::SetGroupColor {
                group_id: 1,
                color: "neon".into(),
            },
            ChromeCommand::ToggleGroupCollapsed { group_id: 9999 },
            ChromeCommand::TabContextMenu {
                tab_id: 9999,
                rect: [0.0; 4],
            },
            ChromeCommand::GroupContextMenu {
                group_id: 9999,
                rect: [0.0; 4],
            },
        ] {
            shared.handle_command(cmd);
        }
        for action in [
            TabMenuAction::Pin(9999),
            TabMenuAction::Unpin(9999),
            TabMenuAction::ReturnToPin(9999),
            TabMenuAction::NewGroup(9999),
            TabMenuAction::MoveToGroup {
                tab_id: 9999,
                group_id: 9999,
            },
            TabMenuAction::RemoveFromGroup(9999),
            TabMenuAction::RenameGroup(9999),
            TabMenuAction::SetGroupColor {
                group_id: 9999,
                color: GroupColor::Red,
            },
            TabMenuAction::NewTabInGroup(9999),
            TabMenuAction::Ungroup(9999),
            TabMenuAction::CloseGroup(9999),
        ] {
            shared.handle_tab_menu_action(action);
        }
        let s = shared.0.lock().unwrap();
        assert_eq!(s.model.tabs().len(), 1);
        assert!(s.model.groups().is_empty());
        assert!(s.model.get(t).unwrap().pin.is_none());
    }

    #[test]
    fn collapse_group_with_active_tab_activates_nearest_visible_or_refuses() {
        let (shared, _) = headless_shared(WindowKind::Normal, true, None);
        let a = add_test_tab(&shared, "https://a.example/", "A");
        let b = add_test_tab(&shared, "https://b.example/", "B");
        let g = shared.create_group_for_tab(a).unwrap();
        assert!(shared.move_tab_to_group(b, g));
        // Only tabs in group `g`: no visible tab outside -> must NOT collapse.
        shared.0.lock().unwrap().model.activate(a);
        assert!(!shared.toggle_group_collapsed(g));
        assert!(!shared.0.lock().unwrap().model.groups()[0].collapsed);
        assert_eq!(shared.active_id(), Some(a));

        // Add a visible tab outside the group -> collapsing activates it.
        let c = add_test_tab(&shared, "https://c.example/", "C");
        shared.0.lock().unwrap().model.activate(a);
        assert!(shared.toggle_group_collapsed(g));
        assert!(shared.0.lock().unwrap().model.groups()[0].collapsed);
        assert_eq!(shared.active_id(), Some(c));

        // Expanding works again.
        assert!(shared.toggle_group_collapsed(g));
        assert!(!shared.0.lock().unwrap().model.groups()[0].collapsed);
    }

    #[test]
    fn agent_group_names_resolve_known_remembered_and_fallback() {
        let hub = super::super::bridge::ConversationHub::default();
        let (conv, _tok) = hub.mint_launched();
        assert!(hub.attach_session_for_test(42, conv));
        let mut remembered = HashMap::new();
        // Empty agent name falls back to "Agent".
        assert_eq!(agent_group_name(Some(&hub), &remembered, 42), "Agent");
        hub.set_agent_name(conv, "Claude");
        assert_eq!(agent_group_name(Some(&hub), &remembered, 42), "Claude");
        // Unknown session without remembered name falls back to "Agent".
        assert_eq!(agent_group_name(Some(&hub), &remembered, 99), "Agent");
        // Remembered name persists when hub no longer has the session.
        remembered.insert(99, "Codex".into());
        assert_eq!(agent_group_name(Some(&hub), &remembered, 99), "Codex");
        assert_eq!(agent_group_name(None, &remembered, 99), "Codex");
    }

    #[test]
    fn snapshot_of_private_window_is_empty_of_tabs_and_groups() {
        let (priv_win, _) = headless_shared(WindowKind::Private, false, None);
        let a = add_test_tab(&priv_win, "https://secret.example/", "Secret");
        let b = add_test_tab(&priv_win, "https://secret2.example/", "Secret 2");
        let g = priv_win.create_group_for_tab(a).unwrap();
        assert!(priv_win.move_tab_to_group(b, g));
        let s = priv_win.0.lock().unwrap();
        assert_eq!(s.model.groups().len(), 1);
        let snap = Shared::build_snapshot(&s);
        assert!(snap.tabs.is_empty());
        assert!(snap.groups.is_empty());
        assert_eq!(snap.active_tab_id, None);
    }

    #[test]
    fn restore_plan_drops_scroll_from_other_page_on_pinned_tab() {
        let mut away_pin = row(1, 0, "https://other.example/deep", false);
        away_pin.scroll_y = 450.0;
        away_pin.pin_url = Some("https://pinned.example/".into());
        away_pin.pin_title = Some("Pinned".into());
        let mut home_pin = row(2, 1, "https://pinned2.example/", true);
        home_pin.scroll_y = 180.0;
        home_pin.pin_url = Some("https://pinned2.example/".into());
        home_pin.pin_title = Some("Pinned 2".into());
        let snap = SessionSnapshot {
            window_id: "w".into(),
            active_tab_id: Some(2),
            tabs: vec![away_pin, home_pin],
            groups: Vec::new(),
        };
        let (tabs, _, _) = restore_plan(&snap);
        assert_eq!(tabs[0].scroll_y, 0.0, "other page scroll must not apply");
        assert_eq!(tabs[1].scroll_y, 180.0, "same page scroll preserved");
        assert!(tabs[0].sleeping && tabs[1].sleeping);
    }
}
