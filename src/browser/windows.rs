//! Windows window-layer support: WebView2 environments/profiles, DPI-aligned
//! bounds, accelerator keys, deferred popup menus, native Win32 dialogs,
//! WebView2 off-lock helpers, and downloads.
//!
//! Pure DPI layout math lives at the top so its unit tests run on both macOS
//! and Windows; all Win32/WebView2 calls live under `#[cfg(windows)]`.

#[cfg(any(windows, test))]
use tao::dpi::{PhysicalPosition, PhysicalSize};
#[cfg(any(windows, test))]
use wry::Rect;

#[cfg(any(windows, test))]
use super::driver::DriverError;
#[cfg(any(windows, test))]
use super::window::{
    CARD_GAP, CARD_INSET, PANEL_MAX_WIDTH, SIDE_MIN_WINDOW_WIDTH, SIDE_WIDTH, TabLayout,
    chrome_height,
};

#[cfg(any(windows, test))]
const MIN_PAGE_WIDTH_LOGICAL: f64 = 160.0;

/// Compute pixel-aligned physical bounds for chrome, page, and panel on Windows
/// given the window's physical inner size and DPI scale factor (e.g. 1.0, 1.25,
/// 1.5, 2.0). Using physical coordinates directly avoids independent rounding
/// drift between adjacent child HWNDs when `scale_factor` is fractional.
#[cfg(any(windows, test))]
#[allow(clippy::too_many_arguments)]
pub(crate) fn physical_window_bounds(
    physical_size: PhysicalSize<u32>,
    scale_factor: f64,
    choice: TabLayout,
    bookmarks_bar: bool,
    panel_open: bool,
    panel_width: f64,
    home: bool,
    chrome_expanded: bool,
) -> (Rect, Rect, Rect, TabLayout) {
    let scale = if scale_factor.is_finite() && scale_factor > 0.0 {
        scale_factor
    } else {
        1.0
    };
    let w = physical_size.width as i32;
    let h = physical_size.height as i32;
    let logical_w = (f64::from(physical_size.width) / scale).round() as u32;
    let layout = match choice {
        TabLayout::Side if logical_w >= SIDE_MIN_WINDOW_WIDTH => TabLayout::Side,
        _ => TabLayout::Top,
    };

    let px = |logical: f64| -> i32 { (logical * scale).round().max(0.0) as i32 };
    let inset = px(CARD_INSET);
    let gap = px(CARD_GAP);
    let min_page = px(MIN_PAGE_WIDTH_LOGICAL);

    let phys_rect = |x: i32, y: i32, rw: i32, rh: i32| -> Rect {
        Rect {
            position: PhysicalPosition::new(x.max(0), y.max(0)).into(),
            size: PhysicalSize::new(rw.max(0) as u32, rh.max(0) as u32).into(),
        }
    };

    let chrome_rect = if chrome_expanded {
        phys_rect(0, 0, w, h)
    } else {
        match layout {
            TabLayout::Top => {
                phys_rect(0, 0, w, px(f64::from(chrome_height(bookmarks_bar))).min(h))
            }
            TabLayout::Side => phys_rect(0, 0, px(f64::from(SIDE_WIDTH)).min(w), h),
        }
    };

    let left_overhead = match layout {
        TabLayout::Top => inset,
        TabLayout::Side => px(f64::from(SIDE_WIDTH)).min(w),
    };
    let max_panel = (w - left_overhead - gap - inset - min_page).max(0);
    let panel_w = if panel_open {
        px(panel_width.clamp(0.0, PANEL_MAX_WIDTH)).min(max_panel)
    } else {
        0
    };
    let active_gap = if panel_w > 0 { gap } else { 0 };

    let (top, content_h) = match layout {
        TabLayout::Top => {
            let t = px(f64::from(chrome_height(bookmarks_bar))).min(h);
            (t, (h - t - inset).max(0))
        }
        TabLayout::Side => (inset.min(h), (h - 2 * inset).max(0)),
    };

    let page_x = left_overhead.min(w);
    let page_w = (w - page_x - inset - panel_w - active_gap).max(0);
    let page_rect = phys_rect(page_x, top, page_w, content_h);

    let panel_rect = if home {
        let home_w = (w - page_x - inset).max(0);
        phys_rect(page_x, top, home_w, content_h)
    } else {
        let panel_x = (w - inset - panel_w).max(0);
        phys_rect(panel_x, top, panel_w, content_h)
    };

    (chrome_rect, page_rect, panel_rect, layout)
}

// ---- Pure CDP protocol helpers (tested on macOS and Windows) ----

/// Build JSON parameters for `Page.createIsolatedWorld`.
#[cfg(any(windows, test))]
pub(crate) fn cdp_create_isolated_world_params(frame_id: &str, world_name: &str) -> String {
    serde_json::json!({
        "frameId": frame_id,
        "worldName": world_name,
    })
    .to_string()
}

/// Build JSON parameters for `Runtime.evaluate` in an isolated execution context.
/// Never passes `userGesture: true` and always JSON-encodes the script.
#[cfg(any(windows, test))]
pub(crate) fn cdp_runtime_evaluate_params(script: &str, context_id: i64) -> String {
    serde_json::json!({
        "expression": script,
        "contextId": context_id,
        "returnByValue": true,
    })
    .to_string()
}

/// Parse the main frame ID from a `Page.getFrameTree` response.
#[cfg(any(windows, test))]
pub(crate) fn parse_cdp_main_frame_id(raw_json: &str) -> Result<String, DriverError> {
    let v: serde_json::Value = serde_json::from_str(raw_json)
        .map_err(|e| DriverError::Js(format!("isolated eval: bad frame tree: {e}")))?;
    let id = v
        .get("frameTree")
        .and_then(|ft| ft.get("frame"))
        .and_then(|f| f.get("id"))
        .and_then(|id| id.as_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| DriverError::Js("isolated eval: missing main frame id".into()))?;
    Ok(id.to_owned())
}

/// Parse `executionContextId` from a `Page.createIsolatedWorld` response.
#[cfg(any(windows, test))]
pub(crate) fn parse_cdp_execution_context_id(raw_json: &str) -> Result<i64, DriverError> {
    let v: serde_json::Value = serde_json::from_str(raw_json)
        .map_err(|e| DriverError::Js(format!("isolated eval: bad world reply: {e}")))?;
    let id = v
        .get("executionContextId")
        .and_then(|x| x.as_i64())
        .filter(|&id| id > 0)
        .ok_or_else(|| DriverError::Js("isolated eval: missing executionContextId".into()))?;
    Ok(id)
}

/// Outcome of one CDP `Runtime.evaluate` call.
#[cfg(any(windows, test))]
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum CdpEvalOutcome {
    /// JSON text of the value, or empty string for null, undefined, or thrown script.
    Value(String),
    /// The execution context ID did not exist before the script started running
    /// (`Cannot find context with specified id`). Safe for a single fresh retry.
    StaleContextNotRun,
    /// Protocol error, mid-run context destruction, or value serialization failure.
    /// Must never be retried because the script may have run.
    Error(String),
}

/// True ONLY when the CDP error explicitly proves V8 could not locate the
/// execution context before compiling or running the script.
///
/// Explicitly false for `"Execution context was destroyed"` (which can occur
/// while the script is already running), empty errors, or generic failures.
#[cfg(any(windows, test))]
pub(crate) fn is_stale_context_not_run(msg: &str) -> bool {
    msg.to_ascii_lowercase()
        .contains("cannot find context with specified id")
}

/// Extract a CDP error message from a top-level `{"code":..,"message":..}` or
/// nested `{"error":{"code":..,"message":..}}` payload, if present.
#[cfg(any(windows, test))]
fn extract_cdp_error_message(v: &serde_json::Value) -> Option<&str> {
    if let Some(err) = v.get("error") {
        return err
            .get("message")
            .and_then(|m| m.as_str())
            .or_else(|| err.as_str());
    }
    if v.get("code").is_some() {
        return v.get("message").and_then(|m| m.as_str());
    }
    None
}

/// Decode a `Runtime.evaluate` reply into the exact macOS `eval_in_world` shape:
/// JSON text of the value, empty string for `null` / `undefined` / throwing
/// scripts, `StaleContextNotRun` only when the context was missing before run,
/// and a typed `DriverError::Js` when serialization or CDP fails.
#[cfg(any(windows, test))]
pub(crate) fn parse_cdp_eval_reply(hr_ok: bool, raw_json: &str) -> CdpEvalOutcome {
    let parsed = serde_json::from_str::<serde_json::Value>(raw_json);
    if let Ok(ref v) = parsed
        && let Some(msg) = extract_cdp_error_message(v)
    {
        if is_stale_context_not_run(msg) {
            return CdpEvalOutcome::StaleContextNotRun;
        }
        return CdpEvalOutcome::Error(format!("isolated eval: {msg}"));
    }
    if !hr_ok {
        if is_stale_context_not_run(raw_json) {
            return CdpEvalOutcome::StaleContextNotRun;
        }
        let detail = if raw_json.trim().is_empty() {
            "cdp call failed"
        } else {
            raw_json.trim()
        };
        return CdpEvalOutcome::Error(format!("isolated eval: {detail}"));
    }
    let v = match parsed {
        Ok(v) => v,
        Err(e) => {
            return CdpEvalOutcome::Error(format!("isolated eval: invalid reply json: {e}"));
        }
    };
    // Thrown JS exception: matches macOS eval_in_world (empty body).
    if v.get("exceptionDetails").is_some_and(|e| !e.is_null()) {
        return CdpEvalOutcome::Value(String::new());
    }
    let Some(result) = v.get("result").and_then(|r| r.as_object()) else {
        return CdpEvalOutcome::Error("isolated eval: missing result".into());
    };
    let ty = result.get("type").and_then(|t| t.as_str()).unwrap_or("");
    let subtype = result.get("subtype").and_then(|s| s.as_str()).unwrap_or("");
    if ty == "undefined" || subtype == "null" {
        return CdpEvalOutcome::Value(String::new());
    }
    if result.contains_key("unserializableValue") {
        return CdpEvalOutcome::Error("isolated eval: result serialization failed".into());
    }
    match result.get("value") {
        Some(serde_json::Value::Null) => CdpEvalOutcome::Value(String::new()),
        Some(val) => match serde_json::to_string(val) {
            Ok(s) => CdpEvalOutcome::Value(s),
            Err(_) => CdpEvalOutcome::Error("isolated eval: result serialization failed".into()),
        },
        None => CdpEvalOutcome::Error("isolated eval: result serialization failed".into()),
    }
}

/// Stale-context retry rule: allow at most ONE fresh attempt, and ONLY when the
/// error proves the script certainly did not run.
#[cfg(any(windows, test))]
pub(crate) fn should_retry_stale_context(outcome: &CdpEvalOutcome, already_retried: bool) -> bool {
    matches!(outcome, CdpEvalOutcome::StaleContextNotRun) && !already_retried
}

/// Whether a failed evaluation should drop the cached execution context ID so
/// the next call creates a fresh world (without retrying the current call).
#[cfg(any(windows, test))]
pub(crate) fn should_invalidate_cached_context(outcome: &CdpEvalOutcome, hr_ok: bool) -> bool {
    if !hr_ok {
        return true;
    }
    match outcome {
        CdpEvalOutcome::StaleContextNotRun => true,
        CdpEvalOutcome::Error(msg) => {
            let lower = msg.to_ascii_lowercase();
            lower.contains("context") || lower.contains("destroyed") || lower.contains("detached")
        }
        _ => false,
    }
}

/// Convert a DOM client coordinate (`getBoundingClientRect`, in zoomed CSS px)
/// into the CDP viewport coordinate space (unzoomed viewport CSS px / DIPs,
/// never physical Windows DPI pixels).
#[cfg(any(windows, test))]
pub(crate) fn cdp_viewport_point(client_x: f64, client_y: f64, zoom: f64) -> (f64, f64) {
    let z = if zoom.is_finite() && zoom > 0.0 {
        zoom
    } else {
        1.0
    };
    super::driver::trusted::webview_point(client_x, client_y, z)
}

/// One CDP `Input.*` command to execute in sequence.
#[cfg(any(windows, test))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CdpInputStep {
    pub method: &'static str,
    pub params: String,
}

/// Build the ordered CDP `Input.dispatchMouseEvent` sequence for a left click.
#[cfg(any(windows, test))]
pub(crate) fn cdp_click_steps(client_x: f64, client_y: f64, zoom: f64) -> Vec<CdpInputStep> {
    let (x, y) = cdp_viewport_point(client_x, client_y, zoom);
    vec![
        CdpInputStep {
            method: "Input.dispatchMouseEvent",
            params: serde_json::json!({
                "type": "mouseMoved",
                "x": x,
                "y": y,
                "button": "none",
                "buttons": 0,
            })
            .to_string(),
        },
        CdpInputStep {
            method: "Input.dispatchMouseEvent",
            params: serde_json::json!({
                "type": "mousePressed",
                "x": x,
                "y": y,
                "button": "left",
                "buttons": 1,
                "clickCount": 1,
            })
            .to_string(),
        },
        CdpInputStep {
            method: "Input.dispatchMouseEvent",
            params: serde_json::json!({
                "type": "mouseReleased",
                "x": x,
                "y": y,
                "button": "left",
                "buttons": 0,
                "clickCount": 1,
            })
            .to_string(),
        },
    ]
}

/// Build the ordered CDP `Input.dispatchKeyEvent` sequence for Backspace.
#[cfg(any(windows, test))]
pub(crate) fn cdp_backspace_steps() -> Vec<CdpInputStep> {
    vec![
        CdpInputStep {
            method: "Input.dispatchKeyEvent",
            params: serde_json::json!({
                "type": "rawKeyDown",
                "key": "Backspace",
                "code": "Backspace",
                "windowsVirtualKeyCode": 8,
                "nativeVirtualKeyCode": 8,
            })
            .to_string(),
        },
        CdpInputStep {
            method: "Input.dispatchKeyEvent",
            params: serde_json::json!({
                "type": "keyUp",
                "key": "Backspace",
                "code": "Backspace",
                "windowsVirtualKeyCode": 8,
                "nativeVirtualKeyCode": 8,
            })
            .to_string(),
        },
    ]
}

/// Build the ordered CDP `Input.insertText` / `Input.dispatchKeyEvent` sequence
/// for typing sanitized text into the focused field. All text is JSON-encoded.
#[cfg(any(windows, test))]
pub(crate) fn cdp_type_steps(text: &str, allow_newline: bool) -> Vec<CdpInputStep> {
    let filtered = super::driver::trusted::sanitize_trusted_text(text, allow_newline);
    if filtered.is_empty() {
        return Vec::new();
    }
    let mut steps = Vec::new();
    let mut parts = filtered.split('\n').peekable();
    while let Some(seg) = parts.next() {
        if !seg.is_empty() {
            steps.push(CdpInputStep {
                method: "Input.insertText",
                params: serde_json::json!({ "text": seg }).to_string(),
            });
        }
        if parts.peek().is_some() {
            steps.push(CdpInputStep {
                method: "Input.dispatchKeyEvent",
                params: serde_json::json!({
                    "type": "keyDown",
                    "key": "Enter",
                    "code": "Enter",
                    "windowsVirtualKeyCode": 13,
                    "nativeVirtualKeyCode": 13,
                    "text": "\r",
                    "unmodifiedText": "\r",
                })
                .to_string(),
            });
            steps.push(CdpInputStep {
                method: "Input.dispatchKeyEvent",
                params: serde_json::json!({
                    "type": "keyUp",
                    "key": "Enter",
                    "code": "Enter",
                    "windowsVirtualKeyCode": 13,
                    "nativeVirtualKeyCode": 13,
                })
                .to_string(),
            });
        }
    }
    steps
}

/// Maximum characters shown from a page's `alert`/`confirm`/`prompt` message.
#[cfg(windows)]
pub(crate) const SCRIPT_DIALOG_MAX_MESSAGE_CHARS: usize = 1000;
/// Maximum characters accepted for a `prompt` default text field.
#[cfg(windows)]
pub(crate) const SCRIPT_DIALOG_MAX_DEFAULT_CHARS: usize = 2000;

/// Facts snapshotted when `ScriptDialogOpening` fires on a page tab.
#[cfg(any(windows, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ScriptDialogFacts {
    /// Tab is owned by an agent (`!tab.owner.is_user()`).
    pub agent_tab: bool,
    /// A driver command is running or pending on this tab.
    pub driven: bool,
    /// The bridge acted on this tab more recently than the user (`bridge_last > user_last`).
    pub bridge_acted_last: bool,
    /// Whether the conversation that last touched this tab currently has an active turn.
    /// `None` means unclear (e.g. missing hub/conversation).
    pub turn_active: Option<bool>,
}

/// Per-dialog action decided at `ScriptDialogOpening`.
#[cfg(any(windows, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ScriptDialogAction {
    /// Dismiss immediately with no UI and without calling `Accept()`.
    Dismiss,
    /// Defer and show a native modal dialog owned by Lume on the main loop.
    ShowToUser,
}

/// Pure per-dialog decision:
/// - Missing/unclear tab state (`None`): dismiss fail-closed.
/// - Agent tab, currently driven tab, or bridge acted last while its turn is
///   active (or turn state is unclear): dismiss with no UI.
/// - Otherwise (user tab, or the agent turn already ended): show to the user.
#[cfg(any(windows, test))]
pub(crate) fn decide_script_dialog(facts: Option<ScriptDialogFacts>) -> ScriptDialogAction {
    let Some(f) = facts else {
        return ScriptDialogAction::Dismiss;
    };
    if f.agent_tab || f.driven {
        return ScriptDialogAction::Dismiss;
    }
    if f.bridge_acted_last && f.turn_active != Some(false) {
        return ScriptDialogAction::Dismiss;
    }
    ScriptDialogAction::ShowToUser
}

/// Build the native dialog title from the event URI so a page can never pose
/// as Lume or Windows.
#[cfg(any(windows, test))]
pub(crate) fn format_script_dialog_title(uri: &str) -> String {
    let host = super::bridge::card_host(uri);
    if host.is_empty() {
        crate::i18n::tr("This page says").to_owned()
    } else {
        crate::i18n::trf("{host} says", &[("host", &host)])
    }
}

/// Sanitize a page-supplied dialog message into bounded plain text:
/// normalizes line breaks, removes control and invisible bidi chars, and caps
/// to `max_chars` code points.
#[cfg(any(windows, test))]
pub(crate) fn sanitize_script_dialog_message(raw: &str, max_chars: usize) -> String {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut out = String::new();
    let mut count = 0usize;
    let mut truncated = false;
    for ch in normalized.chars() {
        if ch != '\n'
            && ch != '\t'
            && (ch.is_control() || super::driver::safety::is_invisible_format_char(ch))
        {
            continue;
        }
        if count >= max_chars {
            truncated = true;
            break;
        }
        out.push(ch);
        count += 1;
    }
    if truncated {
        out.push('…');
    }
    out
}

/// Sanitize a `prompt()` default value for a single-line Win32 edit control.
#[cfg(any(windows, test))]
pub(crate) fn sanitize_script_dialog_default(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .filter(|&ch| !ch.is_control() && !super::driver::safety::is_invisible_format_char(ch))
        .take(max_chars)
        .collect()
}

#[cfg(windows)]
mod platform {
    use std::cell::{Cell, RefCell};
    use std::path::{Path, PathBuf};
    use std::rc::Rc;
    use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::{Duration, Instant};

    use anyhow::Result;
    use muda::ContextMenu;
    use tao::window::WindowId;
    use webview2_com::Microsoft::Web::WebView2::Win32::*;
    use webview2_com::*;
    use windows::Win32::Foundation::{
        E_POINTER, E_UNEXPECTED, HWND, LPARAM, LRESULT, RECT, WPARAM,
    };
    use windows::Win32::Globalization::{
        GetUserDefaultUILanguage, LCIDToLocaleName, LOCALE_ALLOW_NEUTRAL_NAMES, MAX_LOCALE_NAME,
    };
    use windows::Win32::Graphics::Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute};
    use windows::Win32::Graphics::Gdi::{COLOR_3DFACE, DEFAULT_GUI_FONT, GetStockObject, HBRUSH};
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoTaskMemFree,
    };
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        EnableWindow, GetFocus, GetKeyState, SetFocus, VK_CONTROL, VK_LMENU, VK_LWIN, VK_RMENU,
        VK_RWIN, VK_SHIFT,
    };
    use windows::Win32::UI::Shell::{
        FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT,
        FOS_FORCEFILESYSTEM, FOS_NOREADONLYRETURN, FOS_OVERWRITEPROMPT, FOS_PATHMUSTEXIST,
        FOS_PICKFOLDERS, FileOpenDialog, FileSaveDialog, IFileOpenDialog, IFileSaveDialog,
        ILCreateFromPathW, ILFree, IShellItem, SHCreateItemFromParsingName, SHFILEOPSTRUCTW,
        SHFileOperationW, SHOpenFolderAndSelectItems, SIGDN_FILESYSPATH, ShellExecuteW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        BS_DEFPUSHBUTTON, BS_PUSHBUTTON, CreateWindowExW, DefWindowProcW, DestroyWindow,
        DispatchMessageW, ES_AUTOHSCROLL, GWLP_USERDATA, GetForegroundWindow, GetMessageW,
        GetSystemMetrics, GetWindowLongPtrW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
        HMENU, HWND_TOP, IDCANCEL, IDOK, IsChild, IsDialogMessageW, MB_DEFBUTTON2,
        MB_ICONINFORMATION, MB_ICONQUESTION, MB_ICONWARNING, MB_OK, MB_OKCANCEL, MSG, MessageBoxW,
        RegisterClassW, SM_CXSCREEN, SM_CYSCREEN, SW_HIDE, SW_SHOW, SW_SHOWNORMAL,
        SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE,
        SWP_NOZORDER, SendMessageW, SetForegroundWindow, SetWindowLongPtrW, SetWindowPos,
        ShowWindow, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_COMMAND,
        WM_DESTROY, WM_SETFONT, WNDCLASSW, WS_BORDER, WS_CAPTION, WS_CHILD, WS_EX_CLIENTEDGE,
        WS_EX_CONTROLPARENT, WS_EX_DLGMODALFRAME, WS_POPUP, WS_SYSMENU, WS_TABSTOP, WS_VISIBLE,
    };
    use windows::core::{BOOL, HSTRING, Interface, PCWSTR, PWSTR, w};
    use wry::Rect;

    use crate::browser::driver::DriverError;
    use crate::browser::driver::js::{CONTENT_WORLD_NAME, TrustedPost};
    use crate::browser::shortcuts::{
        ShortcutAction, WindowsKeyDecision, WindowsModifiers, classify_windows_key,
    };
    use crate::browser::tabs::TabId;
    use crate::browser::window::{settings_snapshot, wake_loop};

    // ---- WebView2 environments & profiles ----

    struct PrivateEnvState {
        env: ICoreWebView2Environment,
        dir: PathBuf,
    }

    thread_local! {
        static NORMAL_ENV: RefCell<Option<ICoreWebView2Environment>> = const { RefCell::new(None) };
        static PRIVATE_ENV: RefCell<Option<PrivateEnvState>> = const { RefCell::new(None) };
        static SHORTCUT_QUEUE: RefCell<Vec<(WindowId, ShortcutAction)>> = const { RefCell::new(Vec::new()) };
        static POPUP_QUEUE: RefCell<Vec<PendingPopup>> = const { RefCell::new(Vec::new()) };
        static SCRIPT_DIALOG_QUEUE: RefCell<Vec<PendingScriptDialog>> = const { RefCell::new(Vec::new()) };
        static IN_SCRIPT_DIALOG: Cell<bool> = const { Cell::new(false) };
        static PROMPT_CLASS_REGISTERED: Cell<bool> = const { Cell::new(false) };
        static FOLDER_PICKER_QUEUE: RefCell<Vec<(isize, Option<PathBuf>)>> = const { RefCell::new(Vec::new()) };
        static FULLSCREEN_QUEUE: RefCell<Vec<(WindowId, TabId, bool)>> = const { RefCell::new(Vec::new()) };
        static PAGE_CLOSED_QUEUE: RefCell<Vec<(WindowId, TabId)>> = const { RefCell::new(Vec::new()) };
        static DOWNLOAD_SETTLE_QUEUE: RefCell<Vec<(WindowId, TabId)>> = const { RefCell::new(Vec::new()) };
        /// The webview that last had the keyboard, per window.
        static LAST_FOCUS: RefCell<Vec<(WindowId, ICoreWebView2Controller)>> = const { RefCell::new(Vec::new()) };
    }

    /// Per-dialog snapshot gathered briefly under `State` lock when
    /// `ScriptDialogOpening` fires on a page webview.
    pub struct ScriptDialogContext {
        pub facts: super::ScriptDialogFacts,
        pub hwnd: isize,
        pub tab_alive: Box<dyn Fn() -> bool>,
    }

    struct PendingScriptDialog {
        window_id: WindowId,
        hwnd: isize,
        kind: COREWEBVIEW2_SCRIPT_DIALOG_KIND,
        uri: String,
        message: String,
        default_text: String,
        args: ICoreWebView2ScriptDialogOpeningEventArgs,
        deferral: ICoreWebView2Deferral,
        tab_alive: Box<dyn Fn() -> bool>,
        completed: bool,
    }

    impl PendingScriptDialog {
        fn finish_dismiss(&mut self) {
            if self.completed {
                return;
            }
            self.completed = true;
            let _ = unsafe { self.deferral.Complete() };
        }

        fn finish_accept(&mut self, result_text: Option<&str>) {
            if self.completed {
                return;
            }
            self.completed = true;
            if let Some(text) = result_text {
                let h = HSTRING::from(text);
                let _ = unsafe { self.args.SetResultText(&h) };
            }
            let _ = unsafe { self.args.Accept() };
            let _ = unsafe { self.deferral.Complete() };
        }
    }

    impl Drop for PendingScriptDialog {
        fn drop(&mut self) {
            self.finish_dismiss();
        }
    }

    enum PendingPopup {
        Menu {
            hwnd: isize,
            rect: [f64; 4],
            side: bool,
            menu: muda::Menu,
        },
        AppMenu {
            hwnd: isize,
            rect: [f64; 4],
            side: bool,
        },
    }

    fn lume_local_data_dir() -> PathBuf {
        dirs::data_local_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("lume")
    }

    /// Always under Lume's local data folder (`%LOCALAPPDATA%\lume\webview2`),
    /// never beside the executable (which fails in read-only install folders).
    pub fn normal_user_data_dir() -> PathBuf {
        lume_local_data_dir().join("webview2")
    }

    /// Remove any leftover `private-*` directories from an earlier crash.
    pub fn cleanup_stale_private_dirs() {
        let base = lume_local_data_dir();
        let Ok(entries) = std::fs::read_dir(&base) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with("private-") {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }

    fn create_environment(data_dir: &Path) -> Result<ICoreWebView2Environment> {
        let _ = std::fs::create_dir_all(data_dir);
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };

        let (tx, rx) = mpsc::channel::<windows::core::Result<ICoreWebView2Environment>>();
        let options = CoreWebView2EnvironmentOptions::default();
        // Omit `--autoplay-policy=no-user-gesture-required` so per-webview
        // `COREWEBVIEW2_PERMISSION_KIND_AUTOPLAY` controls media autoplay.
        unsafe {
            options.set_additional_browser_arguments(
                "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection".to_string(),
            );
            let lcid = GetUserDefaultUILanguage();
            let mut lang = [0u16; MAX_LOCALE_NAME as usize];
            let len = LCIDToLocaleName(lcid as u32, Some(&mut lang), LOCALE_ALLOW_NEUTRAL_NAMES);
            if len > 1 {
                options.set_language(String::from_utf16_lossy(&lang[..(len as usize - 1)]));
            }
            let dir_hstring = HSTRING::from(data_dir);
            CreateCoreWebView2EnvironmentWithOptions(
                PCWSTR::null(),
                &dir_hstring,
                &ICoreWebView2EnvironmentOptions::from(options),
                &CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(
                    move |error_code, environment| {
                        let result: windows::core::Result<ICoreWebView2Environment> = (|| {
                            error_code?;
                            environment.ok_or_else(|| windows::core::Error::from(E_POINTER))
                        })(
                        );
                        tx.send(result)
                            .map_err(|_| windows::core::Error::from(E_UNEXPECTED))
                    },
                )),
            )?;
        }
        webview2_com::wait_with_pump(rx)?
            .map_err(|e| anyhow::anyhow!("WebView2 environment failed: {e}"))
    }

    pub fn normal_environment() -> Result<ICoreWebView2Environment> {
        if let Some(env) = NORMAL_ENV.with_borrow(|e| e.clone()) {
            return Ok(env);
        }
        let env = create_environment(&normal_user_data_dir())?;
        NORMAL_ENV.with_borrow_mut(|slot| *slot = Some(env.clone()));
        Ok(env)
    }

    /// Separate environment rooted in a per-run temp directory under
    /// `%LOCALAPPDATA%\lume\private-<uuid>`, wiped once the last private window
    /// closes. Combined with `with_incognito(true)` and a unique profile name
    /// per private window, nothing leaks into or out of the normal profile.
    pub fn private_environment() -> Result<ICoreWebView2Environment> {
        if let Some(env) = PRIVATE_ENV.with_borrow(|e| e.as_ref().map(|p| p.env.clone())) {
            return Ok(env);
        }
        let dir = lume_local_data_dir().join(format!("private-{}", uuid::Uuid::new_v4()));
        let env = create_environment(&dir)?;
        PRIVATE_ENV.with_borrow_mut(|slot| {
            *slot = Some(PrivateEnvState {
                env: env.clone(),
                dir,
            });
        });
        Ok(env)
    }

    pub fn new_private_profile_name() -> String {
        format!("lume-priv-{}", uuid::Uuid::new_v4().simple())
    }

    pub fn delete_webview_profile(wv: &ICoreWebView2) {
        if let Ok(wv13) = wv.cast::<ICoreWebView2_13>()
            && let Ok(profile) = unsafe { wv13.Profile() }
            && let Ok(profile8) = profile.cast::<ICoreWebView2Profile8>()
        {
            let _ = unsafe { profile8.Delete() };
        }
    }

    /// Release the private environment and erase its temporary folder from disk.
    pub fn forget_private_environment() {
        let taken = PRIVATE_ENV.with_borrow_mut(Option::take);
        let Some(PrivateEnvState { env, dir }) = taken else {
            return;
        };
        drop(env);
        // msedgewebview2.exe can hold file locks briefly while shutting down;
        // remove immediately and retry asynchronously for a few seconds if busy.
        if std::fs::remove_dir_all(&dir).is_err() && dir.exists() {
            std::thread::spawn(move || {
                for _ in 0..20 {
                    std::thread::sleep(std::time::Duration::from_millis(250));
                    if std::fs::remove_dir_all(&dir).is_ok() || !dir.exists() {
                        break;
                    }
                }
            });
        }
    }

    // ---- Accelerator keys ----

    fn read_modifiers() -> WindowsModifiers {
        let down = |vk: windows::Win32::UI::Input::KeyboardAndMouse::VIRTUAL_KEY| -> bool {
            unsafe { GetKeyState(i32::from(vk.0)) < 0 }
        };
        WindowsModifiers {
            ctrl: down(VK_CONTROL),
            shift: down(VK_SHIFT),
            left_alt: down(VK_LMENU),
            right_alt: down(VK_RMENU),
            win: down(VK_LWIN) || down(VK_RWIN),
        }
    }

    pub fn control_key_held() -> bool {
        unsafe { GetKeyState(i32::from(VK_CONTROL.0)) < 0 }
    }

    pub fn attach_accelerator_handler(
        controller: &ICoreWebView2Controller,
        window_id: WindowId,
        is_cheat_open: Box<dyn Fn() -> bool + 'static>,
    ) {
        let mut token = 0i64;
        let _ = unsafe {
            controller.add_GotFocus(
                &FocusChangedEventHandler::create(Box::new(move |controller, _| {
                    if let Some(controller) = controller {
                        LAST_FOCUS.with_borrow_mut(|list| {
                            list.retain(|(id, _)| *id != window_id);
                            list.push((window_id, controller));
                        });
                    }
                    Ok(())
                })),
                &mut token,
            )
        };
        let _ = unsafe {
            controller.add_AcceleratorKeyPressed(
                &AcceleratorKeyPressedEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else {
                        return Ok(());
                    };
                    let mut kind = COREWEBVIEW2_KEY_EVENT_KIND::default();
                    args.KeyEventKind(&mut kind)?;
                    let is_key_down = matches!(
                        kind,
                        COREWEBVIEW2_KEY_EVENT_KIND_KEY_DOWN
                            | COREWEBVIEW2_KEY_EVENT_KIND_SYSTEM_KEY_DOWN
                    );
                    let mut vk = 0u32;
                    args.VirtualKey(&mut vk)?;
                    let mods = read_modifiers();
                    let decision = classify_windows_key(
                        vk,
                        mods,
                        is_key_down,
                        is_cheat_open(),
                        cfg!(debug_assertions),
                    );
                    match decision {
                        WindowsKeyDecision::Action(action) => {
                            args.SetHandled(true)?;
                            // Holding the keys down opens one window, not many.
                            let mut status = COREWEBVIEW2_PHYSICAL_KEY_STATUS::default();
                            if action == ShortcutAction::NewPrivateWindow
                                && args.PhysicalKeyStatus(&mut status).is_ok()
                                && status.WasKeyDown.as_bool()
                            {
                                return Ok(());
                            }
                            SHORTCUT_QUEUE.with_borrow_mut(|q| q.push((window_id, action)));
                            wake_loop();
                        }
                        WindowsKeyDecision::Block => {
                            args.SetHandled(true)?;
                        }
                        WindowsKeyDecision::PassToPage => {
                            args.SetHandled(false)?;
                        }
                    }
                    Ok(())
                })),
                &mut token,
            )
        };
    }

    /// Windows gives the keyboard to the window itself when the user comes
    /// back to it. Hand it to the webview that had it. False when that one is
    /// gone or hidden.
    pub fn restore_keyboard_focus(window_id: WindowId) -> bool {
        let last = LAST_FOCUS.with_borrow(|list| {
            list.iter()
                .find(|(id, _)| *id == window_id)
                .map(|(_, controller)| controller.clone())
        });
        last.is_some_and(|controller| {
            unsafe { controller.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC) }.is_ok()
        })
    }

    pub fn forget_keyboard_focus(window_id: WindowId) {
        let gone = LAST_FOCUS.with_borrow_mut(|list| {
            list.iter()
                .position(|(id, _)| *id == window_id)
                .map(|i| list.swap_remove(i))
        });
        drop(gone);
    }

    /// True also while a webview inside the window has the keyboard.
    pub fn is_foreground(hwnd: isize) -> bool {
        unsafe { GetForegroundWindow() }.0 as isize == hwnd
    }

    pub fn drain_shortcut_actions() -> Vec<(WindowId, ShortcutAction)> {
        SHORTCUT_QUEUE.with_borrow_mut(std::mem::take)
    }

    // ---- Deferred popup menus & folder picker ----

    pub fn queue_popup_menu(hwnd: isize, rect: [f64; 4], side: bool, menu: muda::Menu) {
        POPUP_QUEUE.with_borrow_mut(|q| {
            q.push(PendingPopup::Menu {
                hwnd,
                rect,
                side,
                menu,
            });
        });
        wake_loop();
    }

    pub fn queue_app_menu(hwnd: isize, rect: [f64; 4], side: bool) {
        POPUP_QUEUE.with_borrow_mut(|q| {
            q.push(PendingPopup::AppMenu { hwnd, rect, side });
        });
        wake_loop();
    }

    fn popup_position(rect: [f64; 4], side: bool) -> muda::dpi::Position {
        let [x, y, w, h] = rect;
        let (px, py) = if w == 0.0 && h == 0.0 {
            (x, y)
        } else if side {
            (x + w, y)
        } else {
            (x, y + h)
        };
        muda::dpi::LogicalPosition::new(px, py).into()
    }

    /// Run deferred popup menus on the main loop outside any State lock or COM callback.
    pub fn run_pending_popups(app_menu: &muda::Menu) {
        let pending = POPUP_QUEUE.with_borrow_mut(std::mem::take);
        for item in pending {
            match item {
                PendingPopup::Menu {
                    hwnd,
                    rect,
                    side,
                    menu,
                } => {
                    let pos = popup_position(rect, side);
                    unsafe {
                        let _ = menu.show_context_menu_for_hwnd(hwnd, Some(pos));
                    }
                }
                PendingPopup::AppMenu { hwnd, rect, side } => {
                    let pos = popup_position(rect, side);
                    unsafe {
                        let _ = app_menu.show_context_menu_for_hwnd(hwnd, Some(pos));
                    }
                }
            }
        }
    }

    pub fn queue_folder_picker(hwnd: isize, initial_dir: Option<PathBuf>) {
        FOLDER_PICKER_QUEUE.with_borrow_mut(|q| q.push((hwnd, initial_dir)));
        wake_loop();
    }

    pub fn drain_folder_picker_requests() -> Vec<(isize, Option<PathBuf>)> {
        FOLDER_PICKER_QUEUE.with_borrow_mut(std::mem::take)
    }

    // ---- Native Win32 modal script dialogs (alert / confirm / beforeunload / prompt) ----

    const PROMPT_CLASS_NAME: PCWSTR = w!("LumeScriptPromptDialog");
    const EM_SETSEL: u32 = 0x00B1;

    struct PromptState {
        edit: HWND,
        accepted: bool,
        result: String,
        done: bool,
    }

    unsafe extern "system" fn prompt_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *mut PromptState;
        match msg {
            WM_COMMAND => {
                let id = (wparam.0 & 0xFFFF) as i32;
                if id == IDOK.0 {
                    if !ptr.is_null() {
                        let st = unsafe { &mut *ptr };
                        let len = unsafe { GetWindowTextLengthW(st.edit) };
                        let mut buf = vec![0u16; (len.max(0) as usize) + 1];
                        let copied = unsafe { GetWindowTextW(st.edit, &mut buf) }.max(0) as usize;
                        st.result = String::from_utf16_lossy(&buf[..copied.min(buf.len())]);
                        st.accepted = true;
                    }
                    let _ = unsafe { DestroyWindow(hwnd) };
                    return LRESULT(0);
                }
                if id == IDCANCEL.0 {
                    let _ = unsafe { DestroyWindow(hwnd) };
                    return LRESULT(0);
                }
            }
            WM_CLOSE => {
                let _ = unsafe { DestroyWindow(hwnd) };
                return LRESULT(0);
            }
            WM_DESTROY => {
                if !ptr.is_null() {
                    let st = unsafe { &mut *ptr };
                    st.done = true;
                }
                return LRESULT(0);
            }
            _ => {}
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    fn ensure_prompt_window_class() -> bool {
        if PROMPT_CLASS_REGISTERED.get() {
            return true;
        }
        let wc = WNDCLASSW {
            lpfnWndProc: Some(prompt_wnd_proc),
            hbrBackground: HBRUSH((COLOR_3DFACE.0 + 1) as _),
            lpszClassName: PROMPT_CLASS_NAME,
            ..Default::default()
        };
        let ok = unsafe { RegisterClassW(&wc) } != 0;
        if ok {
            PROMPT_CLASS_REGISTERED.set(true);
        }
        ok
    }

    /// Show a native Win32 modal `prompt()` dialog owned by `owner`.
    /// Must run on the main UI thread with NO `State`, settings, or `RefCell` locks held.
    fn show_prompt_dialog(
        owner: Option<HWND>,
        title: &str,
        message: &str,
        default_text: &str,
        tab_alive: &dyn Fn() -> bool,
    ) -> Option<String> {
        if !ensure_prompt_window_class() {
            return None;
        }
        let dlg_w = 420;
        let dlg_h = 185;
        let (x, y) = if let Some(o) = owner {
            let mut r = RECT::default();
            if unsafe { GetWindowRect(o, &mut r) }.is_ok() {
                let ox = r.left + ((r.right - r.left) - dlg_w) / 2;
                let oy = r.top + ((r.bottom - r.top) - dlg_h) / 2;
                (ox.max(0), oy.max(0))
            } else {
                (200, 200)
            }
        } else {
            let sx = unsafe { GetSystemMetrics(SM_CXSCREEN) };
            let sy = unsafe { GetSystemMetrics(SM_CYSCREEN) };
            (((sx - dlg_w) / 2).max(0), ((sy - dlg_h) / 2).max(0))
        };

        let title_w = HSTRING::from(title);
        let Ok(dlg) = (unsafe {
            CreateWindowExW(
                WS_EX_DLGMODALFRAME | WS_EX_CONTROLPARENT,
                PROMPT_CLASS_NAME,
                &title_w,
                WS_POPUP | WS_CAPTION | WS_SYSMENU,
                x,
                y,
                dlg_w,
                dlg_h,
                owner,
                None,
                None,
                None,
            )
        }) else {
            return None;
        };

        let font = unsafe { GetStockObject(DEFAULT_GUI_FONT) };
        let apply_font = |child: HWND| unsafe {
            let _ = SendMessageW(
                child,
                WM_SETFONT,
                Some(WPARAM(font.0 as usize)),
                Some(LPARAM(1)),
            );
        };

        let msg_w = HSTRING::from(message);
        if let Ok(label) = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("STATIC"),
                &msg_w,
                WS_CHILD | WS_VISIBLE,
                16,
                14,
                372,
                48,
                Some(dlg),
                None,
                None,
                None,
            )
        } {
            apply_font(label);
        }

        let def_w = HSTRING::from(default_text);
        let Ok(edit) = (unsafe {
            CreateWindowExW(
                WS_EX_CLIENTEDGE,
                w!("EDIT"),
                &def_w,
                WS_CHILD
                    | WS_VISIBLE
                    | WS_BORDER
                    | WS_TABSTOP
                    | WINDOW_STYLE(ES_AUTOHSCROLL as u32),
                16,
                68,
                372,
                24,
                Some(dlg),
                None,
                None,
                None,
            )
        }) else {
            let _ = unsafe { DestroyWindow(dlg) };
            return None;
        };
        apply_font(edit);

        let ok_w = HSTRING::from(crate::i18n::tr("OK"));
        if let Ok(btn_ok) = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("BUTTON"),
                &ok_w,
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_DEFPUSHBUTTON as u32),
                220,
                108,
                80,
                28,
                Some(dlg),
                Some(HMENU(IDOK.0 as _)),
                None,
                None,
            )
        } {
            apply_font(btn_ok);
        }

        let cancel_w = HSTRING::from(crate::i18n::tr("Cancel"));
        if let Ok(btn_cancel) = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("BUTTON"),
                &cancel_w,
                WS_CHILD | WS_VISIBLE | WS_TABSTOP | WINDOW_STYLE(BS_PUSHBUTTON as u32),
                308,
                108,
                80,
                28,
                Some(dlg),
                Some(HMENU(IDCANCEL.0 as _)),
                None,
                None,
            )
        } {
            apply_font(btn_cancel);
        }

        let mut state = Box::new(PromptState {
            edit,
            accepted: false,
            result: String::new(),
            done: false,
        });
        unsafe {
            SetWindowLongPtrW(
                dlg,
                GWLP_USERDATA,
                (&mut *state as *mut PromptState) as isize,
            );
            if let Some(o) = owner {
                let _ = EnableWindow(o, false);
            }
            let _ = ShowWindow(dlg, SW_SHOW);
            let _ = SetFocus(Some(edit));
            let _ = SendMessageW(edit, EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(-1)));
        }

        let mut msg = MSG::default();
        while !state.done {
            if !tab_alive() {
                let _ = unsafe { DestroyWindow(dlg) };
                break;
            }
            let res = unsafe { GetMessageW(&mut msg, None, 0, 0) };
            if res.0 <= 0 {
                let _ = unsafe { DestroyWindow(dlg) };
                break;
            }
            if !unsafe { IsDialogMessageW(dlg, &msg) }.as_bool() {
                let _ = unsafe { TranslateMessage(&msg) };
                unsafe { DispatchMessageW(&msg) };
            }
        }

        unsafe {
            SetWindowLongPtrW(dlg, GWLP_USERDATA, 0);
            if let Some(o) = owner {
                let _ = EnableWindow(o, true);
                let _ = SetForegroundWindow(o);
            }
        }

        state.accepted.then_some(state.result)
    }

    /// Run deferred user script dialogs on the main loop, outside any `State`,
    /// settings, or `RefCell` borrow.
    pub fn run_pending_script_dialogs() {
        if IN_SCRIPT_DIALOG.get() {
            return;
        }
        IN_SCRIPT_DIALOG.set(true);
        loop {
            let next = SCRIPT_DIALOG_QUEUE.with_borrow_mut(|q| {
                if q.is_empty() {
                    None
                } else {
                    Some(q.remove(0))
                }
            });
            let Some(mut dlg) = next else {
                break;
            };
            if !(dlg.tab_alive)() {
                dlg.finish_dismiss();
                continue;
            }
            let owner = (dlg.hwnd != 0).then_some(HWND(dlg.hwnd as _));
            let title = super::format_script_dialog_title(&dlg.uri);
            let message = super::sanitize_script_dialog_message(
                &dlg.message,
                super::SCRIPT_DIALOG_MAX_MESSAGE_CHARS,
            );
            let outcome: Option<Option<String>> = if dlg.kind
                == COREWEBVIEW2_SCRIPT_DIALOG_KIND_ALERT
            {
                let title_w = HSTRING::from(&title);
                let text_w = HSTRING::from(&message);
                let r =
                    unsafe { MessageBoxW(owner, &text_w, &title_w, MB_OK | MB_ICONINFORMATION) };
                (r == IDOK).then_some(None)
            } else if dlg.kind == COREWEBVIEW2_SCRIPT_DIALOG_KIND_CONFIRM {
                let title_w = HSTRING::from(&title);
                let text_w = HSTRING::from(&message);
                let r = unsafe {
                    MessageBoxW(
                        owner,
                        &text_w,
                        &title_w,
                        MB_OKCANCEL | MB_ICONQUESTION | MB_DEFBUTTON2,
                    )
                };
                (r == IDOK).then_some(None)
            } else if dlg.kind == COREWEBVIEW2_SCRIPT_DIALOG_KIND_BEFOREUNLOAD {
                let title_w = HSTRING::from(&title);
                let leave = crate::i18n::tr("Leave site? Changes you made may not be saved.");
                let text_w = HSTRING::from(leave);
                let r = unsafe {
                    MessageBoxW(
                        owner,
                        &text_w,
                        &title_w,
                        MB_OKCANCEL | MB_ICONWARNING | MB_DEFBUTTON2,
                    )
                };
                (r == IDOK).then_some(None)
            } else if dlg.kind == COREWEBVIEW2_SCRIPT_DIALOG_KIND_PROMPT {
                let def = super::sanitize_script_dialog_default(
                    &dlg.default_text,
                    super::SCRIPT_DIALOG_MAX_DEFAULT_CHARS,
                );
                show_prompt_dialog(owner, &title, &message, &def, &*dlg.tab_alive).map(Some)
            } else {
                None
            };

            // Re-check after modal UI returns: if tab or window closed while
            // waiting, complete the deferral without Accept.
            if !(dlg.tab_alive)() {
                dlg.finish_dismiss();
                continue;
            }
            match outcome {
                Some(result_text) => dlg.finish_accept(result_text.as_deref()),
                None => dlg.finish_dismiss(),
            }
        }
        IN_SCRIPT_DIALOG.set(false);
    }

    /// Complete (without Accept) any queued script dialogs for a closing window.
    pub fn cancel_script_dialogs_for_window(window_id: WindowId) {
        let removed = SCRIPT_DIALOG_QUEUE.with_borrow_mut(|q| {
            let mut mine = Vec::new();
            let mut i = 0;
            while i < q.len() {
                if q[i].window_id == window_id {
                    mine.push(q.remove(i));
                } else {
                    i += 1;
                }
            }
            mine
        });
        for mut dlg in removed {
            dlg.finish_dismiss();
        }
    }

    /// Complete (without Accept) every queued script dialog on app shutdown.
    pub fn cancel_all_script_dialogs() {
        let removed = SCRIPT_DIALOG_QUEUE.with_borrow_mut(std::mem::take);
        for mut dlg in removed {
            dlg.finish_dismiss();
        }
    }

    /// Real native Win32 yes/cancel question for external agent access.
    /// Default button (`MB_DEFBUTTON2`), Escape, close button, and errors all
    /// mean `false` ("don't allow"). Caller must not hold any State/settings lock.
    pub fn confirm_external_access(hwnd: isize, title: &str, text: &str) -> bool {
        let owner = (hwnd != 0).then_some(HWND(hwnd as _));
        let title_w = HSTRING::from(title);
        let text_w = HSTRING::from(text);
        let result = unsafe {
            MessageBoxW(
                owner,
                &text_w,
                &title_w,
                MB_OKCANCEL | MB_ICONWARNING | MB_DEFBUTTON2,
            )
        };
        result == IDOK
    }

    /// Native Win32 folder picker (`IFileOpenDialog` with `FOS_PICKFOLDERS`).
    /// Must be called on the UI thread off any State/settings lock.
    pub fn pick_folder(hwnd: isize, initial_dir: Option<&Path>) -> Option<PathBuf> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let dialog: IFileOpenDialog =
                CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).ok()?;
            let opts = dialog.GetOptions().ok()?;
            dialog
                .SetOptions(opts | FOS_PICKFOLDERS | FOS_FORCEFILESYSTEM | FOS_PATHMUSTEXIST)
                .ok()?;
            if let Some(dir) = initial_dir
                && let Ok(item) =
                    SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(dir), None)
            {
                let _ = dialog.SetFolder(&item);
            }
            let owner = (hwnd != 0).then_some(HWND(hwnd as _));
            dialog.Show(owner).ok()?;
            let result = dialog.GetResult().ok()?;
            let pwstr = result.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let text = pwstr.to_string().ok();
            CoTaskMemFree(Some(pwstr.0 as _));
            text.map(PathBuf::from)
        }
    }

    /// Native Win32 save dialog (`IFileSaveDialog`).
    /// Must be called on the UI thread off any State/settings lock.
    pub fn pick_save_path(
        hwnd: isize,
        initial_dir: Option<&Path>,
        suggested_name: &str,
    ) -> Option<PathBuf> {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let dialog: IFileSaveDialog =
                CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER).ok()?;
            let opts = dialog.GetOptions().ok()?;
            dialog
                .SetOptions(
                    opts | FOS_FORCEFILESYSTEM
                        | FOS_OVERWRITEPROMPT
                        | FOS_PATHMUSTEXIST
                        | FOS_NOREADONLYRETURN,
                )
                .ok()?;
            if let Some(dir) = initial_dir
                && let Ok(item) =
                    SHCreateItemFromParsingName::<_, _, IShellItem>(&HSTRING::from(dir), None)
            {
                let _ = dialog.SetFolder(&item);
            }
            let _ = dialog.SetFileName(&HSTRING::from(suggested_name));
            let owner = (hwnd != 0).then_some(HWND(hwnd as _));
            dialog.Show(owner).ok()?;
            let result = dialog.GetResult().ok()?;
            let pwstr = result.GetDisplayName(SIGDN_FILESYSPATH).ok()?;
            let text = pwstr.to_string().ok();
            CoTaskMemFree(Some(pwstr.0 as _));
            text.map(PathBuf::from)
        }
    }

    /// Send an existing file to the Windows Recycle Bin instead of deleting it
    /// permanently. Returns true when the file no longer blocks `path`.
    pub fn move_to_recycle_bin(path: &Path) -> bool {
        if path.symlink_metadata().is_err() {
            return true;
        }
        use std::os::windows::ffi::OsStrExt;
        // SHFileOperationW requires a double-NUL-terminated UTF-16 list.
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        if wide.contains(&0) {
            return false;
        }
        wide.push(0);
        wide.push(0);
        let mut op = SHFILEOPSTRUCTW {
            hwnd: HWND::default(),
            wFunc: FO_DELETE,
            pFrom: PCWSTR(wide.as_ptr()),
            pTo: PCWSTR::null(),
            fFlags: (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_NOERRORUI | FOF_SILENT).0 as u16,
            fAnyOperationsAborted: BOOL(0),
            hNameMappings: std::ptr::null_mut(),
            lpszProgressTitle: PCWSTR::null(),
        };
        let status = unsafe { SHFileOperationW(&mut op) };
        status == 0 && !op.fAnyOperationsAborted.as_bool() && path.symlink_metadata().is_err()
    }

    /// Open a downloaded file or folder via the Windows shell (user-initiated only).
    pub fn open_path(path: &Path) {
        let target = HSTRING::from(path);
        unsafe {
            let _ = ShellExecuteW(
                None,
                w!("open"),
                &target,
                PCWSTR::null(),
                PCWSTR::null(),
                SW_SHOWNORMAL,
            );
        }
    }

    /// Reveal a file in Windows File Explorer with the file selected.
    pub fn reveal_path(path: &Path) {
        let target = HSTRING::from(path);
        let ok = unsafe {
            let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
            let pidl = ILCreateFromPathW(&target);
            if pidl.is_null() {
                false
            } else {
                let res = SHOpenFolderAndSelectItems(pidl, None, 0).is_ok();
                ILFree(Some(pidl));
                res
            }
        };
        if !ok {
            let mut arg = std::ffi::OsString::from("/select,");
            arg.push(path.as_os_str());
            let _ = std::process::Command::new("explorer.exe").arg(arg).spawn();
        }
    }

    // ---- WebView2 off-lock helpers ----

    pub fn webview_url(wv: &ICoreWebView2) -> Option<String> {
        let mut pwstr = PWSTR::null();
        unsafe { wv.Source(&mut pwstr) }.ok()?;
        let s = take_pwstr(pwstr);
        (!s.is_empty()).then_some(s)
    }

    pub fn webview_title(wv: &ICoreWebView2) -> Option<String> {
        let mut pwstr = PWSTR::null();
        unsafe { wv.DocumentTitle(&mut pwstr) }.ok()?;
        Some(take_pwstr(pwstr))
    }

    pub fn webview_can_go_back_forward(wv: &ICoreWebView2) -> (bool, bool) {
        let mut back = BOOL(0);
        let mut forward = BOOL(0);
        let _ = unsafe { wv.CanGoBack(&mut back) };
        let _ = unsafe { wv.CanGoForward(&mut forward) };
        (back.as_bool(), forward.as_bool())
    }

    pub fn webview_stop(wv: &ICoreWebView2) {
        let _ = unsafe { wv.Stop() };
    }

    pub fn webview_navigate(wv: &ICoreWebView2, url: &str) {
        let target = HSTRING::from(url);
        let _ = unsafe { wv.Navigate(&target) };
    }

    pub fn webview_navigate_to_string(wv: &ICoreWebView2, html: &str) {
        let content = HSTRING::from(html);
        let _ = unsafe { wv.NavigateToString(&content) };
    }

    pub fn webview_reload(wv: &ICoreWebView2) {
        let _ = unsafe { wv.Reload() };
    }

    pub fn webview_go_back(wv: &ICoreWebView2) {
        let _ = unsafe { wv.GoBack() };
    }

    pub fn webview_go_forward(wv: &ICoreWebView2) {
        let _ = unsafe { wv.GoForward() };
    }

    pub fn set_controller_zoom(controller: &ICoreWebView2Controller, factor: f64) {
        let _ = unsafe { controller.SetZoomFactor(factor) };
    }

    pub fn controller_zoom_factor(controller: &ICoreWebView2Controller, fallback: f64) -> f64 {
        let mut z = 0.0f64;
        if unsafe { controller.ZoomFactor(&mut z) }.is_ok() && z.is_finite() && z > 0.0 {
            z
        } else {
            fallback
        }
    }

    pub fn eval_script(wv: &ICoreWebView2, script: &str) {
        let js = HSTRING::from(script);
        let _ = unsafe {
            wv.ExecuteScript(
                &js,
                &ExecuteScriptCompletedHandler::create(Box::new(|_, _| Ok(()))),
            )
        };
    }

    pub fn eval_script_with_callback(
        wv: &ICoreWebView2,
        script: &str,
        cb: impl FnOnce(String) + Send + 'static,
    ) -> windows::core::Result<()> {
        let js = HSTRING::from(script);
        if let Ok(wv21) = wv.cast::<ICoreWebView2_21>() {
            unsafe {
                wv21.ExecuteScriptWithResult(
                    &js,
                    &ExecuteScriptWithResultCompletedHandler::create(Box::new(move |err, res| {
                        let Some(res) = res else {
                            return err;
                        };
                        let mut ok = BOOL(0);
                        if res.Succeeded(&mut ok).is_ok() && ok.as_bool() {
                            let mut pwstr = PWSTR::null();
                            let _ = res.ResultAsJson(&mut pwstr);
                            cb(take_pwstr(pwstr));
                        } else {
                            cb(String::new());
                        }
                        Ok(())
                    })),
                )
            }
        } else {
            unsafe {
                wv.ExecuteScript(
                    &js,
                    &ExecuteScriptCompletedHandler::create(Box::new(move |_, res| {
                        cb(res);
                        Ok(())
                    })),
                )
            }
        }
    }

    pub fn set_controller_bounds(hwnd: HWND, controller: &ICoreWebView2Controller, rect: Rect) {
        let pos = rect.position.to_physical::<i32>(1.0);
        let size = rect.size.to_physical::<i32>(1.0);
        unsafe {
            let _ = controller.SetBounds(RECT {
                left: 0,
                top: 0,
                right: size.width,
                bottom: size.height,
            });
            let _ = SetWindowPos(
                hwnd,
                None,
                pos.x,
                pos.y,
                size.width,
                size.height,
                SWP_ASYNCWINDOWPOS | SWP_NOACTIVATE | SWP_NOZORDER,
            );
        }
    }

    pub fn set_controller_visible(hwnd: HWND, controller: &ICoreWebView2Controller, visible: bool) {
        unsafe {
            let _ = ShowWindow(hwnd, if visible { SW_SHOW } else { SW_HIDE });
            let _ = controller.SetIsVisible(visible);
        }
    }

    pub fn notify_position_changed(controller: &ICoreWebView2Controller) {
        let _ = unsafe { controller.NotifyParentWindowPositionChanged() };
    }

    pub fn apply_interface_appearance(wv: &ICoreWebView2, theme: &str) {
        let scheme = match theme {
            "dark" => COREWEBVIEW2_PREFERRED_COLOR_SCHEME_DARK,
            "light" => COREWEBVIEW2_PREFERRED_COLOR_SCHEME_LIGHT,
            _ => COREWEBVIEW2_PREFERRED_COLOR_SCHEME_AUTO,
        };
        if let Ok(wv13) = wv.cast::<ICoreWebView2_13>()
            && let Ok(profile) = unsafe { wv13.Profile() }
        {
            let _ = unsafe { profile.SetPreferredColorScheme(scheme) };
        }
    }

    pub fn set_webview_background(controller: &ICoreWebView2Controller, rgba: (u8, u8, u8, u8)) {
        let (r, g, b, mut a) = rgba;
        if a != 0 {
            a = 255;
        }
        if let Ok(c2) = controller.cast::<ICoreWebView2Controller2>() {
            let _ = unsafe {
                c2.SetDefaultBackgroundColor(COREWEBVIEW2_COLOR {
                    R: r,
                    G: g,
                    B: b,
                    A: a,
                })
            };
        }
    }

    pub fn apply_titlebar_dark_mode(hwnd: isize, dark: bool) {
        if hwnd == 0 {
            return;
        }
        let value: BOOL = dark.into();
        unsafe {
            let _ = DwmSetWindowAttribute(
                HWND(hwnd as _),
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                std::ptr::from_ref(&value).cast(),
                std::mem::size_of::<BOOL>() as u32,
            );
        }
    }

    pub fn hwnd_has_focus(container: HWND) -> bool {
        if container.0.is_null() {
            return false;
        }
        let focused = unsafe { GetFocus() };
        if focused.0.is_null() {
            return false;
        }
        focused == container || unsafe { IsChild(container, focused) }.as_bool()
    }

    pub fn focus_controller(controller: &ICoreWebView2Controller) {
        let _ = unsafe { controller.MoveFocus(COREWEBVIEW2_MOVE_FOCUS_REASON_PROGRAMMATIC) };
    }

    /// Enforce child HWND Z-order without stealing focus:
    /// normal: chrome > panel > active_page > background agent pages.
    /// html fullscreen: fullscreen_page on top.
    pub fn order_child_windows(
        chrome: Option<HWND>,
        panel: Option<HWND>,
        active_page: Option<HWND>,
        bg_pages: &[HWND],
        fullscreen_page: Option<HWND>,
    ) {
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER;
        let mut prev: Option<HWND> = None;
        let mut place = |hwnd: HWND| {
            let insert_after = prev.unwrap_or(HWND_TOP);
            unsafe {
                let _ = SetWindowPos(hwnd, Some(insert_after), 0, 0, 0, 0, flags);
            }
            prev = Some(hwnd);
        };
        if let Some(fs) = fullscreen_page {
            place(fs);
        }
        if let Some(c) = chrome {
            place(c);
        }
        if let Some(p) = panel {
            place(p);
        }
        if let Some(a) = active_page
            && Some(a) != fullscreen_page
        {
            place(a);
        }
        for &bg in bg_pages {
            if Some(bg) != active_page && Some(bg) != fullscreen_page {
                place(bg);
            }
        }
    }

    /// Clear cookies/site data and/or cache in the chosen time range via
    /// `ICoreWebView2Profile2::ClearBrowsingDataInTimeRange`. Reports failure
    /// honestly (`done(false)`).
    pub fn clear_site_data(
        wv: Option<ICoreWebView2>,
        cookies: bool,
        cache: bool,
        since_ms: Option<i64>,
        now_ms: i64,
        done: impl FnOnce(bool) + 'static,
    ) {
        let mut bits = 0i32;
        if cookies {
            bits |= COREWEBVIEW2_BROWSING_DATA_KINDS_COOKIES.0
                | COREWEBVIEW2_BROWSING_DATA_KINDS_ALL_DOM_STORAGE.0;
        }
        if cache {
            bits |= COREWEBVIEW2_BROWSING_DATA_KINDS_DISK_CACHE.0
                | COREWEBVIEW2_BROWSING_DATA_KINDS_CACHE_STORAGE.0;
        }
        if bits == 0 {
            done(true);
            return;
        }
        let Some(wv) = wv else {
            done(false);
            return;
        };
        let profile2 = wv
            .cast::<ICoreWebView2_13>()
            .and_then(|w| unsafe { w.Profile() })
            .and_then(|p| p.cast::<ICoreWebView2Profile2>());
        let Ok(profile2) = profile2 else {
            done(false);
            return;
        };
        let start_secs = since_ms.map_or(0.0, |ms| (ms as f64 / 1000.0).max(0.0));
        let end_secs = (now_ms as f64 / 1000.0).max(start_secs) + 3600.0;
        let done = Rc::new(RefCell::new(Some(done)));
        let done_cb = Rc::clone(&done);
        let res = unsafe {
            profile2.ClearBrowsingDataInTimeRange(
                COREWEBVIEW2_BROWSING_DATA_KINDS(bits),
                start_secs,
                end_secs,
                &ClearBrowsingDataCompletedHandler::create(Box::new(move |err| {
                    if let Some(f) = done_cb.borrow_mut().take() {
                        f(err.is_ok());
                    }
                    Ok(())
                })),
            )
        };
        if res.is_err()
            && let Some(f) = done.borrow_mut().take()
        {
            f(false);
        }
    }

    // ---- Page navigation, cert errors, fullscreen, autoplay, window.close ----

    /// How long a failed load waits for a download to claim it.
    const FAIL_GRACE: Duration = Duration::from_millis(300);

    /// Shared per-page WebView2 navigation flags updated by WebView2 events
    /// without acquiring `State`.
    #[derive(Default)]
    pub struct PageNavFlags {
        loading: AtomicBool,
        /// When the newest load failed; shown after `FAIL_GRACE`.
        failed_at: Mutex<Option<Instant>>,
        /// The newest load turned into a download, which WebView2 reports
        /// as a failed navigation.
        download: AtomicBool,
        /// WebView2 id of the newest navigation.
        latest: AtomicU64,
        /// The newest navigation shows Lume's own text, not a site.
        own_text: AtomicBool,
        /// Cached CDP isolated-world `executionContextId` for `CONTENT_WORLD_NAME`
        /// (0 when none has been created yet or after a main-frame document load).
        isolated_context_id: AtomicI64,
    }

    impl PageNavFlags {
        pub fn started(&self, id: u64, uri: &str) {
            self.latest.store(id, Ordering::Release);
            self.own_text.store(
                uri.starts_with("data:") || uri.starts_with("about:"),
                Ordering::Release,
            );
            self.reset();
        }

        /// The page started a download. This event may come before or after
        /// the failed navigation it belongs to.
        pub fn became_download(&self) {
            self.download.store(true, Ordering::Release);
            *self.failed_at.lock().unwrap() = None;
        }

        /// False when there is nothing to finish: the load failed (see
        /// `take_failed`), became a download, or another load took over.
        /// Every tab starts with the "New Tab" text, and waking it cancels
        /// that text, not the site.
        pub fn completed(&self, id: u64, ok: bool, failed: bool) -> bool {
            if id != self.latest.load(Ordering::Acquire)
                || (!ok && self.own_text.load(Ordering::Acquire))
            {
                return false;
            }
            self.loading.store(false, Ordering::Release);
            if failed {
                if !self.download.load(Ordering::Acquire) {
                    *self.failed_at.lock().unwrap() = Some(Instant::now());
                }
                return false;
            }
            true
        }

        pub fn is_loading(&self) -> bool {
            self.loading.load(Ordering::Acquire)
        }

        pub fn take_failed(&self) -> bool {
            let mut at = self.failed_at.lock().unwrap();
            let due = at.is_some_and(|t| t.elapsed() >= FAIL_GRACE);
            if due {
                *at = None;
            }
            due
        }

        pub fn isolated_context_id(&self) -> i64 {
            self.isolated_context_id.load(Ordering::Acquire)
        }

        pub fn set_isolated_context_id(&self, id: i64) {
            self.isolated_context_id.store(id, Ordering::Release);
        }

        pub fn clear_isolated_world(&self) {
            self.isolated_context_id.store(0, Ordering::Release);
        }

        pub fn clear_isolated_world_if(&self, expected: i64) {
            let _ = self.isolated_context_id.compare_exchange(
                expected,
                0,
                Ordering::AcqRel,
                Ordering::Acquire,
            );
        }

        pub fn reset(&self) {
            self.loading.store(true, Ordering::Release);
            self.download.store(false, Ordering::Release);
            *self.failed_at.lock().unwrap() = None;
            self.isolated_context_id.store(0, Ordering::Release);
        }
    }

    /// Invoke one DevTools protocol method asynchronously on `wv`, off any
    /// `State` lock. Always invokes `cb` exactly once even when the synchronous
    /// COM call fails immediately.
    pub(super) fn call_cdp(
        wv: &ICoreWebView2,
        method: &str,
        params_json: &str,
        cb: impl FnOnce(bool, String) + 'static,
    ) {
        let slot = Rc::new(RefCell::new(Some(cb)));
        let cb_slot = Rc::clone(&slot);
        let method_w = HSTRING::from(method);
        let params_w = HSTRING::from(params_json);
        let res = unsafe {
            wv.CallDevToolsProtocolMethod(
                &method_w,
                &params_w,
                &CallDevToolsProtocolMethodCompletedHandler::create(Box::new(move |err, json| {
                    if let Some(f) = cb_slot.borrow_mut().take() {
                        f(err.is_ok(), json);
                    }
                    Ok(())
                })),
            )
        };
        if let Err(e) = res
            && let Some(f) = slot.borrow_mut().take()
        {
            f(false, e.to_string());
        }
    }

    /// Deliver one `TrustedPost` through CDP `Input.dispatchMouseEvent`,
    /// `Input.dispatchKeyEvent`, and `Input.insertText` on the page's own
    /// `ICoreWebView2`. Never uses Win32 `SendInput`, never steals OS focus,
    /// and never counts as user input. Stops immediately if `deadline` passes
    /// so a late CDP reply never causes a second click or second text.
    pub fn deliver_trusted_post(
        wv: &ICoreWebView2,
        controller: &ICoreWebView2Controller,
        zoom_fallback: f64,
        post: &TrustedPost,
        deadline: Instant,
        reply: mpsc::Sender<Result<String, DriverError>>,
    ) {
        if Instant::now() >= deadline {
            let _ = reply.send(Err(DriverError::Timeout));
            return;
        }
        let steps = match post {
            TrustedPost::Click { client_x, client_y } => {
                let zoom = controller_zoom_factor(controller, zoom_fallback);
                super::cdp_click_steps(*client_x, *client_y, zoom)
            }
            TrustedPost::Type {
                text,
                allow_newline,
            } => super::cdp_type_steps(text, *allow_newline),
            TrustedPost::Backspace => super::cdp_backspace_steps(),
            TrustedPost::RestoreResponder => {
                let _ = reply.send(Ok("trusted:posted".into()));
                return;
            }
        };
        run_cdp_input_steps(wv.clone(), steps, 0, deadline, reply);
    }

    fn run_cdp_input_steps(
        wv: ICoreWebView2,
        steps: Vec<super::CdpInputStep>,
        index: usize,
        deadline: Instant,
        reply: mpsc::Sender<Result<String, DriverError>>,
    ) {
        if Instant::now() >= deadline {
            let _ = reply.send(Err(DriverError::Timeout));
            return;
        }
        let Some(step) = steps.get(index) else {
            let _ = reply.send(Ok("trusted:posted".into()));
            return;
        };
        let method = step.method;
        let params = step.params.clone();
        let wv_next = wv.clone();
        call_cdp(&wv, method, &params, move |ok, json| {
            if Instant::now() >= deadline {
                let _ = reply.send(Err(DriverError::Timeout));
                return;
            }
            let proto_err = serde_json::from_str::<serde_json::Value>(&json)
                .ok()
                .and_then(|v| super::extract_cdp_error_message(&v).map(str::to_owned));
            if !ok || proto_err.is_some() {
                let detail = proto_err
                    .or_else(|| (!json.trim().is_empty()).then(|| json.trim().to_owned()))
                    .unwrap_or_else(|| format!("{method} failed"));
                tracing::warn!("cdp {method} failed: {detail}");
                let _ = reply.send(Err(DriverError::Js(format!("trusted: {detail}"))));
                return;
            }
            run_cdp_input_steps(wv_next, steps, index + 1, deadline, reply);
        });
    }

    /// Evaluate `script` inside this page's isolated CDP world (`CONTENT_WORLD_NAME`)
    /// without calling `Runtime.enable` or `Debugger.enable`.
    ///
    /// Reuses the cached `executionContextId` across calls on the same document
    /// so `prelude.js`'s closure state (`refs`, `secretEls`, `trustedGuard`,
    /// `evidenceSt`) persists. On a stale context where the script certainly
    /// did not run, invalidates the cache and retries once in a fresh world.
    pub fn eval_in_isolated_world(
        wv: &ICoreWebView2,
        nav: Arc<PageNavFlags>,
        script: String,
        reply: mpsc::Sender<Result<String, DriverError>>,
    ) {
        let cached = nav.isolated_context_id();
        if cached > 0 {
            eval_in_context(wv.clone(), nav, cached, script, reply, false);
        } else {
            create_world_and_eval(wv.clone(), nav, script, reply, false);
        }
    }

    fn create_world_and_eval(
        wv: ICoreWebView2,
        nav: Arc<PageNavFlags>,
        script: String,
        reply: mpsc::Sender<Result<String, DriverError>>,
        already_retried: bool,
    ) {
        let wv_next = wv.clone();
        call_cdp(&wv, "Page.getFrameTree", "{}", move |ok, json| {
            if !ok {
                let detail = if json.trim().is_empty() {
                    "Page.getFrameTree failed"
                } else {
                    json.trim()
                };
                let _ = reply.send(Err(DriverError::Js(format!("isolated eval: {detail}"))));
                return;
            }
            let frame_id = match super::parse_cdp_main_frame_id(&json) {
                Ok(id) => id,
                Err(e) => {
                    let _ = reply.send(Err(e));
                    return;
                }
            };
            let params = super::cdp_create_isolated_world_params(&frame_id, CONTENT_WORLD_NAME);
            let wv_eval = wv_next.clone();
            call_cdp(
                &wv_next,
                "Page.createIsolatedWorld",
                &params,
                move |ok, json| {
                    if !ok {
                        let detail = if json.trim().is_empty() {
                            "Page.createIsolatedWorld failed"
                        } else {
                            json.trim()
                        };
                        let _ =
                            reply.send(Err(DriverError::Js(format!("isolated eval: {detail}"))));
                        return;
                    }
                    let ctx_id = match super::parse_cdp_execution_context_id(&json) {
                        Ok(id) => id,
                        Err(e) => {
                            let _ = reply.send(Err(e));
                            return;
                        }
                    };
                    nav.set_isolated_context_id(ctx_id);
                    eval_in_context(wv_eval, nav, ctx_id, script, reply, already_retried);
                },
            );
        });
    }

    fn eval_in_context(
        wv: ICoreWebView2,
        nav: Arc<PageNavFlags>,
        context_id: i64,
        script: String,
        reply: mpsc::Sender<Result<String, DriverError>>,
        already_retried: bool,
    ) {
        let params = super::cdp_runtime_evaluate_params(&script, context_id);
        let wv_retry = wv.clone();
        call_cdp(&wv, "Runtime.evaluate", &params, move |ok, json| {
            let outcome = super::parse_cdp_eval_reply(ok, &json);
            if super::should_retry_stale_context(&outcome, already_retried) {
                nav.clear_isolated_world_if(context_id);
                create_world_and_eval(wv_retry, nav, script, reply, true);
                return;
            }
            if super::should_invalidate_cached_context(&outcome, ok) {
                nav.clear_isolated_world_if(context_id);
            }
            match outcome {
                super::CdpEvalOutcome::Value(val) => {
                    let _ = reply.send(Ok(val));
                }
                super::CdpEvalOutcome::StaleContextNotRun => {
                    let _ = reply.send(Err(DriverError::Js(
                        "isolated eval: stale execution context".into(),
                    )));
                }
                super::CdpEvalOutcome::Error(msg) => {
                    let _ = reply.send(Err(DriverError::Js(msg)));
                }
            }
        });
    }

    pub fn attach_page_events(
        wv: &ICoreWebView2,
        window_id: WindowId,
        tab_id: TabId,
        nav: Arc<PageNavFlags>,
        block_autoplay: bool,
        finished: Box<dyn Fn() + 'static>,
        classify_dialog: Box<dyn Fn() -> Option<ScriptDialogContext> + 'static>,
    ) {
        let mut token = 0i64;
        // A freshly created WebView2 never inherits an old isolated context.
        nav.clear_isolated_world();
        // Disable built-in Edge modal script dialogs ONCE at creation so every
        // alert/confirm/prompt/beforeunload routes through ScriptDialogOpening,
        // where we decide per dialog whether to dismiss (agent) or show UI (user).
        if let Ok(settings) = unsafe { wv.Settings() } {
            let _ = unsafe { settings.SetAreDefaultScriptDialogsEnabled(false) };
        }

        // Track real load start and end (including failures wry ignores).
        let nav_start = nav.clone();
        let _ = unsafe {
            wv.add_NavigationStarting(
                &NavigationStartingEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else {
                        return Ok(());
                    };
                    let mut id = 0u64;
                    let _ = args.NavigationId(&mut id);
                    let mut uri = PWSTR::null();
                    let _ = args.Uri(&mut uri);
                    nav_start.started(id, &take_pwstr(uri));
                    Ok(())
                })),
                &mut token,
            )
        };

        // Main-frame document commit: old isolated world dies here.
        // ContentLoading does NOT fire for same-document moves or downloads.
        let nav_content = nav.clone();
        let _ = unsafe {
            wv.add_ContentLoading(
                &ContentLoadingEventHandler::create(Box::new(move |_, _| {
                    nav_content.clear_isolated_world();
                    Ok(())
                })),
                &mut token,
            )
        };

        // Per-dialog decision: silently dismiss for agent tabs / driven tabs /
        // active agent turns; otherwise defer and show a real Win32 modal
        // dialog from the main loop (never inside this event callback).
        let _ = unsafe {
            wv.add_ScriptDialogOpening(
                &ScriptDialogOpeningEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else {
                        return Ok(());
                    };
                    let ctx = classify_dialog();
                    if super::decide_script_dialog(ctx.as_ref().map(|c| c.facts))
                        == super::ScriptDialogAction::Dismiss
                    {
                        return Ok(());
                    }
                    let Some(ctx) = ctx else {
                        return Ok(());
                    };
                    let Ok(deferral) = args.GetDeferral() else {
                        return Ok(());
                    };
                    let mut kind = COREWEBVIEW2_SCRIPT_DIALOG_KIND::default();
                    let _ = args.Kind(&mut kind);
                    let uri = {
                        let mut pw = PWSTR::null();
                        if args.Uri(&mut pw).is_ok() {
                            take_pwstr(pw)
                        } else {
                            String::new()
                        }
                    };
                    let message = {
                        let mut pw = PWSTR::null();
                        if args.Message(&mut pw).is_ok() {
                            take_pwstr(pw)
                        } else {
                            String::new()
                        }
                    };
                    let default_text = {
                        let mut pw = PWSTR::null();
                        if args.DefaultText(&mut pw).is_ok() {
                            take_pwstr(pw)
                        } else {
                            String::new()
                        }
                    };
                    SCRIPT_DIALOG_QUEUE.with_borrow_mut(|q| {
                        q.push(PendingScriptDialog {
                            window_id,
                            hwnd: ctx.hwnd,
                            kind,
                            uri,
                            message,
                            default_text,
                            args,
                            deferral,
                            tab_alive: ctx.tab_alive,
                            completed: false,
                        });
                    });
                    wake_loop();
                    Ok(())
                })),
                &mut token,
            )
        };

        let nav_done = nav;
        let _ = unsafe {
            wv.add_NavigationCompleted(
                &NavigationCompletedEventHandler::create(Box::new(move |_, args| {
                    if let Some(args) = args {
                        let mut id = 0u64;
                        let _ = args.NavigationId(&mut id);
                        let mut ok = BOOL(0);
                        let _ = args.IsSuccess(&mut ok);
                        let mut status = COREWEBVIEW2_WEB_ERROR_STATUS::default();
                        let _ = args.WebErrorStatus(&mut status);
                        // A 404 or 403 also counts as "not successful", but
                        // the server answered: show the site's own page.
                        let mut http = 0i32;
                        if let Ok(args2) = args.cast::<ICoreWebView2NavigationCompletedEventArgs2>()
                        {
                            let _ = args2.HttpStatusCode(&mut http);
                        }
                        let ok = ok.as_bool();
                        let failed = !ok
                            && http == 0
                            && status != COREWEBVIEW2_WEB_ERROR_STATUS_OPERATION_CANCELED;
                        if !nav_done.completed(id, ok, failed) {
                            if failed {
                                std::thread::spawn(|| {
                                    std::thread::sleep(FAIL_GRACE);
                                    wake_loop();
                                });
                            }
                            return Ok(());
                        }
                    }
                    finished();
                    wake_loop();
                    Ok(())
                })),
                &mut token,
            )
        };

        // Strict certificate errors: never silently allow or bypass.
        if let Ok(wv14) = wv.cast::<ICoreWebView2_14>() {
            let _ = unsafe {
                wv14.add_ServerCertificateErrorDetected(
                    &ServerCertificateErrorDetectedEventHandler::create(Box::new(
                        move |_, args| {
                            if let Some(args) = args {
                                args.SetAction(
                                    COREWEBVIEW2_SERVER_CERTIFICATE_ERROR_ACTION_CANCEL,
                                )?;
                            }
                            Ok(())
                        },
                    )),
                    &mut token,
                )
            };
        }

        // HTML / video fullscreen.
        let _ = unsafe {
            wv.add_ContainsFullScreenElementChanged(
                &ContainsFullScreenElementChangedEventHandler::create(Box::new(move |wv, _| {
                    let Some(wv) = wv else {
                        return Ok(());
                    };
                    let mut fs = BOOL(0);
                    wv.ContainsFullScreenElement(&mut fs)?;
                    FULLSCREEN_QUEUE.with_borrow_mut(|q| q.push((window_id, tab_id, fs.as_bool())));
                    wake_loop();
                    Ok(())
                })),
                &mut token,
            )
        };

        // Popup `window.close()`.
        let _ = unsafe {
            wv.add_WindowCloseRequested(
                &WindowCloseRequestedEventHandler::create(Box::new(move |_, _| {
                    PAGE_CLOSED_QUEUE.with_borrow_mut(|q| q.push((window_id, tab_id)));
                    wake_loop();
                    Ok(())
                })),
                &mut token,
            )
        };

        // Media autoplay setting.
        let _ = unsafe {
            wv.add_PermissionRequested(
                &PermissionRequestedEventHandler::create(Box::new(move |_, args| {
                    let Some(args) = args else {
                        return Ok(());
                    };
                    let mut kind = COREWEBVIEW2_PERMISSION_KIND::default();
                    args.PermissionKind(&mut kind)?;
                    if kind == COREWEBVIEW2_PERMISSION_KIND_AUTOPLAY {
                        let state = if block_autoplay {
                            COREWEBVIEW2_PERMISSION_STATE_DENY
                        } else {
                            COREWEBVIEW2_PERMISSION_STATE_ALLOW
                        };
                        args.SetState(state)?;
                    }
                    Ok(())
                })),
                &mut token,
            )
        };
    }

    pub fn take_fullscreen_events(window_id: WindowId) -> Vec<(TabId, bool)> {
        FULLSCREEN_QUEUE.with_borrow_mut(|q| {
            let mut mine = Vec::new();
            let mut rest = Vec::new();
            for item in q.drain(..) {
                if item.0 == window_id {
                    mine.push((item.1, item.2));
                } else {
                    rest.push(item);
                }
            }
            *q = rest;
            mine
        })
    }

    pub fn take_page_closed_tabs(window_id: WindowId) -> Vec<TabId> {
        PAGE_CLOSED_QUEUE.with_borrow_mut(|q| {
            let mut mine = Vec::new();
            let mut rest = Vec::new();
            for item in q.drain(..) {
                if item.0 == window_id {
                    mine.push(item.1);
                } else {
                    rest.push(item);
                }
            }
            *q = rest;
            mine
        })
    }

    pub fn take_download_settles(window_id: WindowId) -> Vec<TabId> {
        DOWNLOAD_SETTLE_QUEUE.with_borrow_mut(|q| {
            let mut mine = Vec::new();
            let mut rest = Vec::new();
            for item in q.drain(..) {
                if item.0 == window_id {
                    mine.push(item.1);
                } else {
                    rest.push(item);
                }
            }
            *q = rest;
            mine
        })
    }

    // ---- Windows Downloads Engine ----

    pub mod downloads {
        use super::*;
        use crate::browser::bridge::{
            AuditDecision, BridgeError, ConversationId, DownloadAsk, card_host, next_audit_call_id,
        };
        use crate::browser::downloads::{
            AgentDownload, AgentFinishDecision, AuditInfo, DownloadStartDecision, MENU_PREFIX,
            MENU_ROWS, Origin, Summary, audit_allowed_end, audit_refusal, audit_start,
            decide_agent_download_finish, decide_download_start, effective_download_folder,
            free_path, next_ask_id, overall, push_ask_result, safe_windows_name,
            sanitize_panel_path, shorten, take_ask_results,
        };
        use crate::i18n::tr;

        /// Classification of a starting WebView2 download, produced briefly
        /// under `State` lock and returned off-lock to `DownloadStarting`.
        pub struct DownloadClassification {
            pub origin: Origin,
            pub hwnd: isize,
            pub agent: Option<AgentDownload>,
            pub tab_alive: Box<dyn Fn() -> bool>,
        }

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum DlState {
            Running,
            Paused,
            Done,
            Failed,
            Cancelled,
        }

        impl DlState {
            fn name(self) -> &'static str {
                match self {
                    DlState::Running => "running",
                    DlState::Paused => "paused",
                    DlState::Done => "done",
                    DlState::Failed => "failed",
                    DlState::Cancelled => "cancelled",
                }
            }
        }

        struct Entry {
            id: i64,
            op: ICoreWebView2DownloadOperation,
            private: bool,
            path: PathBuf,
            state: DlState,
        }

        impl Entry {
            fn listed(&self, private: bool) -> bool {
                self.private == private && !self.path.as_os_str().is_empty()
            }
        }

        struct PendingSave {
            window_id: WindowId,
            tab_id: TabId,
            args: ICoreWebView2DownloadStartingEventArgs,
            deferral: ICoreWebView2Deferral,
            op: ICoreWebView2DownloadOperation,
            hwnd: isize,
            suggested: String,
            uri: String,
            private: bool,
            completed: bool,
        }

        impl PendingSave {
            fn complete_accepted(&mut self) {
                self.completed = true;
                let _ = unsafe { self.deferral.Complete() };
                DOWNLOAD_SETTLE_QUEUE.with_borrow_mut(|q| q.push((self.window_id, self.tab_id)));
                wake_loop();
            }

            fn cancel_and_complete(&mut self) {
                if self.completed {
                    return;
                }
                self.completed = true;
                let _ = unsafe { self.args.SetCancel(true) };
                let _ = unsafe { self.deferral.Complete() };
                DOWNLOAD_SETTLE_QUEUE.with_borrow_mut(|q| q.push((self.window_id, self.tab_id)));
                wake_loop();
            }
        }

        impl Drop for PendingSave {
            fn drop(&mut self) {
                self.cancel_and_complete();
            }
        }

        struct PendingAgentAsk {
            ask_id: u64,
            window_id: WindowId,
            tab_id: TabId,
            args: ICoreWebView2DownloadStartingEventArgs,
            deferral: ICoreWebView2Deferral,
            op: ICoreWebView2DownloadOperation,
            hwnd: isize,
            suggested: String,
            uri: String,
            private: bool,
            conversation: ConversationId,
            stops: u64,
            pause_epoch: u64,
            info: AuditInfo,
            tab_alive: Box<dyn Fn() -> bool>,
            completed: bool,
        }

        impl PendingAgentAsk {
            fn complete_accepted(&mut self) {
                self.completed = true;
                let _ = unsafe { self.deferral.Complete() };
                DOWNLOAD_SETTLE_QUEUE.with_borrow_mut(|q| q.push((self.window_id, self.tab_id)));
                wake_loop();
            }

            fn cancel_and_complete(&mut self) {
                if self.completed {
                    return;
                }
                self.completed = true;
                let _ = unsafe { self.args.SetCancel(true) };
                let _ = unsafe { self.deferral.Complete() };
                DOWNLOAD_SETTLE_QUEUE.with_borrow_mut(|q| q.push((self.window_id, self.tab_id)));
                wake_loop();
            }
        }

        impl Drop for PendingAgentAsk {
            fn drop(&mut self) {
                self.cancel_and_complete();
            }
        }

        thread_local! {
            static LIST: RefCell<Vec<Entry>> = const { RefCell::new(Vec::new()) };
            static PENDING_SAVE: RefCell<Vec<PendingSave>> = const { RefCell::new(Vec::new()) };
            static PENDING_AGENT: RefCell<Vec<PendingAgentAsk>> = const { RefCell::new(Vec::new()) };
            static NEXT_PRIVATE: Cell<i64> = const { Cell::new(-1) };
        }

        fn op_bytes(op: &ICoreWebView2DownloadOperation) -> (i64, Option<i64>) {
            let mut got = 0i64;
            let mut total = 0i64;
            let _ = unsafe { op.BytesReceived(&mut got) };
            let _ = unsafe { op.TotalBytesToReceive(&mut total) };
            (got.max(0), (total > 0).then_some(total))
        }

        fn running_count() -> usize {
            LIST.with_borrow(|list| {
                list.iter()
                    .filter(|e| matches!(e.state, DlState::Running | DlState::Paused))
                    .count()
            })
        }

        fn forget_old(list: &mut Vec<Entry>) {
            for private in [false, true] {
                let ended = |e: &Entry| {
                    e.listed(private) && !matches!(e.state, DlState::Running | DlState::Paused)
                };
                let extra = list.iter().filter(|e| ended(e)).count();
                let mut extra = extra.saturating_sub(MENU_ROWS);
                list.retain(|e| {
                    if extra > 0 && ended(e) {
                        extra -= 1;
                        false
                    } else {
                        true
                    }
                });
            }
        }

        fn place_in_folder(suggested: &str) -> Option<PathBuf> {
            let taken =
                LIST.with_borrow(|list| list.iter().map(|e| e.path.clone()).collect::<Vec<_>>());
            effective_download_folder().and_then(|dir| {
                std::fs::create_dir_all(&dir).ok()?;
                Some(free_path(&dir, &safe_windows_name(suggested), |p| {
                    taken.iter().any(|t| t == p) || p.symlink_metadata().is_ok()
                }))
            })
        }

        fn register_accepted(
            op: ICoreWebView2DownloadOperation,
            path: PathBuf,
            uri: &str,
            private: bool,
        ) -> i64 {
            let name = path
                .file_name()
                .map_or_else(|| "download".into(), |n| n.to_string_lossy().into_owned());
            let mut id = 0;
            if !private {
                let url: String = uri.chars().take(2048).collect();
                let at = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |d| d.as_millis() as i64);
                id = crate::browser::library::shared().add_download(
                    &name,
                    &url,
                    &path.to_string_lossy(),
                    at,
                );
            }
            if id <= 0 {
                id = NEXT_PRIVATE.replace(NEXT_PRIVATE.get() - 1);
            }
            let entry_id = id;
            let mut token = 0i64;
            let _ = unsafe {
                op.add_BytesReceivedChanged(
                    &BytesReceivedChangedEventHandler::create(Box::new(move |_, _| {
                        wake_loop();
                        Ok(())
                    })),
                    &mut token,
                )
            };
            let _ = unsafe {
                op.add_StateChanged(
                    &StateChangedEventHandler::create(Box::new(move |op, _| {
                        let Some(op) = op else {
                            return Ok(());
                        };
                        on_state_changed(entry_id, &op);
                        Ok(())
                    })),
                    &mut token,
                )
            };
            LIST.with_borrow_mut(|list| {
                list.push(Entry {
                    id,
                    op,
                    private,
                    path,
                    state: DlState::Running,
                });
            });
            wake_loop();
            id
        }

        fn on_state_changed(id: i64, op: &ICoreWebView2DownloadOperation) {
            let mut raw_state = COREWEBVIEW2_DOWNLOAD_STATE::default();
            if unsafe { op.State(&mut raw_state) }.is_err() {
                return;
            }
            let next_state = if raw_state == COREWEBVIEW2_DOWNLOAD_STATE_IN_PROGRESS {
                DlState::Running
            } else if raw_state == COREWEBVIEW2_DOWNLOAD_STATE_COMPLETED {
                DlState::Done
            } else {
                let mut reason = COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON::default();
                let _ = unsafe { op.InterruptReason(&mut reason) };
                let mut can_resume = BOOL(0);
                let _ = unsafe { op.CanResume(&mut can_resume) };
                if reason == COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_PAUSED
                    && can_resume.as_bool()
                {
                    DlState::Paused
                } else if reason == COREWEBVIEW2_DOWNLOAD_INTERRUPT_REASON_USER_CANCELED {
                    DlState::Cancelled
                } else {
                    DlState::Failed
                }
            };

            let finished = LIST.with_borrow_mut(|list| {
                let Some(entry) = list.iter_mut().find(|e| e.id == id) else {
                    return None;
                };
                if matches!(
                    entry.state,
                    DlState::Done | DlState::Failed | DlState::Cancelled
                ) {
                    return None;
                }
                entry.state = next_state;
                let ended = matches!(
                    next_state,
                    DlState::Done | DlState::Failed | DlState::Cancelled
                );
                let path = entry.path.clone();
                if ended {
                    forget_old(list);
                    Some(path)
                } else {
                    None
                }
            });

            if let Some(path) = finished {
                let (received, total) = op_bytes(op);
                if next_state != DlState::Done && !path.as_os_str().is_empty() {
                    let _ = std::fs::remove_file(&path);
                }
                if id > 0 {
                    crate::browser::library::shared().finish_download(
                        id,
                        next_state.name(),
                        received,
                        total,
                    );
                }
            }
            wake_loop();
        }

        fn accept_deferred_download(
            args: &ICoreWebView2DownloadStartingEventArgs,
            op: ICoreWebView2DownloadOperation,
            hwnd: isize,
            suggested: &str,
            uri: &str,
            private: bool,
        ) -> bool {
            if settings_snapshot().ask_where_to_save {
                let initial_dir = effective_download_folder();
                let chosen = pick_save_path(hwnd, initial_dir.as_deref(), suggested)
                    .and_then(|p| sanitize_panel_path(&p));
                if let Some(path) = chosen
                    && move_to_recycle_bin(&path)
                {
                    let hpath = HSTRING::from(path.as_path());
                    if unsafe { args.SetResultFilePath(&hpath) }.is_ok() {
                        register_accepted(op, path, uri, private);
                        return true;
                    }
                }
                return false;
            }
            if let Some(path) = place_in_folder(suggested) {
                let hpath = HSTRING::from(path.as_path());
                if unsafe { args.SetResultFilePath(&hpath) }.is_ok() {
                    register_accepted(op, path, uri, private);
                    return true;
                }
            }
            false
        }

        /// Attach Lume's WebView2 download handler to a page webview.
        ///
        /// `classify` returns `Some(DownloadClassification)` when the tab's
        /// origin is clearly known, or `None` when unclear (tab/window gone).
        /// Agent downloads hold a WebView2 deferral off-lock while waiting for
        /// the approval card so the site sees no file until allowed.
        pub fn install(
            wv: &ICoreWebView2,
            window_id: WindowId,
            tab_id: TabId,
            nav: Arc<PageNavFlags>,
            classify: Box<dyn Fn() -> Option<DownloadClassification> + 'static>,
        ) {
            let Ok(wv4) = wv.cast::<ICoreWebView2_4>() else {
                return;
            };
            let mut token = 0i64;
            let _ = unsafe {
                wv4.add_DownloadStarting(
                    &DownloadStartingEventHandler::create(Box::new(move |_, args| {
                        let Some(args) = args else {
                            return Ok(());
                        };
                        nav.became_download();
                        // Never let WebView2 show Edge's default download UI or auto-open files.
                        let _ = args.SetHandled(true);

                        let op = match args.DownloadOperation() {
                            Ok(op) => op,
                            Err(_) => {
                                let _ = args.SetCancel(true);
                                DOWNLOAD_SETTLE_QUEUE
                                    .with_borrow_mut(|q| q.push((window_id, tab_id)));
                                wake_loop();
                                return Ok(());
                            }
                        };
                        let uri = {
                            let mut pw = PWSTR::null();
                            if op.Uri(&mut pw).is_ok() {
                                take_pwstr(pw)
                            } else {
                                String::new()
                            }
                        };
                        let suggested_raw = {
                            let mut pw = PWSTR::null();
                            if args.ResultFilePath(&mut pw).is_ok() {
                                let raw = take_pwstr(pw);
                                Path::new(&raw)
                                    .file_name()
                                    .map(|n| n.to_string_lossy().into_owned())
                                    .unwrap_or_default()
                            } else {
                                String::new()
                            }
                        };
                        let suggested = safe_windows_name(&suggested_raw);
                        let host = card_host(&uri);

                        let class = classify();
                        let tab_alive = class.as_ref().is_some_and(|c| (c.tab_alive)());
                        let decision = decide_download_start(
                            class.as_ref().map(|c| c.origin),
                            tab_alive,
                            running_count(),
                            class.as_ref().and_then(|c| c.agent.as_ref()),
                        );

                        match decision {
                            DownloadStartDecision::RefuseSilent => {
                                let _ = args.SetCancel(true);
                                DOWNLOAD_SETTLE_QUEUE
                                    .with_borrow_mut(|q| q.push((window_id, tab_id)));
                                wake_loop();
                                Ok(())
                            }
                            DownloadStartDecision::RefuseAgent { decision, error } => {
                                let _ = args.SetCancel(true);
                                if let Some(ctx) = class.as_ref().and_then(|c| c.agent.as_ref()) {
                                    let info = AuditInfo {
                                        hub: ctx.hub.clone(),
                                        tab: ctx.tab,
                                        title: ctx.title.clone(),
                                        host,
                                        file_name: suggested,
                                        agent: ctx.agent.clone(),
                                        call_id: next_audit_call_id(),
                                    };
                                    audit_refusal(&info, decision, Some(&error));
                                }
                                DOWNLOAD_SETTLE_QUEUE
                                    .with_borrow_mut(|q| q.push((window_id, tab_id)));
                                wake_loop();
                                Ok(())
                            }
                            DownloadStartDecision::AskAgent { conversation } => {
                                let Some(class) = class else {
                                    let _ = args.SetCancel(true);
                                    return Ok(());
                                };
                                let Some(ctx) = class.agent else {
                                    let _ = args.SetCancel(true);
                                    return Ok(());
                                };
                                let info = AuditInfo {
                                    hub: ctx.hub.clone(),
                                    tab: ctx.tab,
                                    title: ctx.title.clone(),
                                    host: host.clone(),
                                    file_name: suggested.clone(),
                                    agent: ctx.agent.clone(),
                                    call_id: next_audit_call_id(),
                                };
                                let Ok(deferral) = args.GetDeferral() else {
                                    let _ = args.SetCancel(true);
                                    audit_refusal(
                                        &info,
                                        AuditDecision::Refused,
                                        Some(&BridgeError::approval_unavailable()),
                                    );
                                    DOWNLOAD_SETTLE_QUEUE
                                        .with_borrow_mut(|q| q.push((window_id, tab_id)));
                                    wake_loop();
                                    return Ok(());
                                };
                                let ask_id = next_ask_id();
                                let pause_epoch = ctx.hub.pause_epoch(conversation);
                                let ask = DownloadAsk {
                                    conversation,
                                    stops: ctx.stops,
                                    tab: ctx.tab,
                                    title: ctx.title.clone(),
                                    host,
                                    file_name: suggested.clone(),
                                };
                                let hub = ctx.hub.clone();
                                PENDING_AGENT.with_borrow_mut(|q| {
                                    q.push(PendingAgentAsk {
                                        ask_id,
                                        window_id,
                                        tab_id,
                                        args: args.clone(),
                                        deferral,
                                        op,
                                        hwnd: class.hwnd,
                                        suggested,
                                        uri,
                                        private: class.origin.private,
                                        conversation,
                                        stops: ctx.stops,
                                        pause_epoch,
                                        info,
                                        tab_alive: class.tab_alive,
                                        completed: false,
                                    });
                                });
                                std::thread::spawn(move || {
                                    let result = hub.gate_wait_download(&ask);
                                    push_ask_result(ask_id, result);
                                    wake_loop();
                                });
                                wake_loop();
                                Ok(())
                            }
                            DownloadStartDecision::AcceptUser => {
                                let Some(class) = class else {
                                    let _ = args.SetCancel(true);
                                    return Ok(());
                                };
                                if settings_snapshot().ask_where_to_save {
                                    if let Ok(deferral) = args.GetDeferral() {
                                        PENDING_SAVE.with_borrow_mut(|q| {
                                            q.push(PendingSave {
                                                window_id,
                                                tab_id,
                                                args: args.clone(),
                                                deferral,
                                                op,
                                                hwnd: class.hwnd,
                                                suggested,
                                                uri,
                                                private: class.origin.private,
                                                completed: false,
                                            });
                                        });
                                        wake_loop();
                                        return Ok(());
                                    }
                                    let _ = args.SetCancel(true);
                                    DOWNLOAD_SETTLE_QUEUE
                                        .with_borrow_mut(|q| q.push((window_id, tab_id)));
                                    wake_loop();
                                    return Ok(());
                                }

                                DOWNLOAD_SETTLE_QUEUE
                                    .with_borrow_mut(|q| q.push((window_id, tab_id)));
                                match place_in_folder(&suggested) {
                                    Some(path) => {
                                        let hpath = HSTRING::from(path.as_path());
                                        if args.SetResultFilePath(&hpath).is_ok() {
                                            register_accepted(op, path, &uri, class.origin.private);
                                        } else {
                                            let _ = args.SetCancel(true);
                                        }
                                    }
                                    None => {
                                        let _ = args.SetCancel(true);
                                    }
                                }
                                wake_loop();
                                Ok(())
                            }
                        }
                    })),
                    &mut token,
                )
            };
        }

        /// Process finished agent download approvals, cancel deferred asks for
        /// closed tabs, and run deferred "ask where to save" native dialogs —
        /// all off any `State` lock on the main loop.
        pub fn decide_ready() {
            let results = take_ask_results();
            for (ask_id, result) in results {
                let pending = PENDING_AGENT.with_borrow_mut(|list| {
                    list.iter()
                        .position(|e| e.ask_id == ask_id)
                        .map(|i| list.remove(i))
                });
                let Some(mut ask) = pending else {
                    continue;
                };
                let tab_alive = (ask.tab_alive)();
                let decision = match decide_agent_download_finish(
                    result,
                    &ask.info.hub,
                    ask.conversation,
                    ask.stops,
                    ask.pause_epoch,
                    running_count(),
                    tab_alive,
                ) {
                    AgentFinishDecision::Allow(decision) => decision,
                    AgentFinishDecision::Refuse { decision, error } => {
                        ask.cancel_and_complete();
                        audit_refusal(&ask.info, decision, Some(&error));
                        continue;
                    }
                };
                if !audit_start(&ask.info, decision) {
                    ask.cancel_and_complete();
                    continue;
                }
                let ok = accept_deferred_download(
                    &ask.args,
                    ask.op.clone(),
                    ask.hwnd,
                    &ask.suggested,
                    &ask.uri,
                    ask.private,
                );
                if ok {
                    ask.complete_accepted();
                } else {
                    ask.cancel_and_complete();
                }
                audit_allowed_end(&ask.info, decision, ok);
            }

            // If a tab closed while its approval card was still open, cancel
            // the WebView2 deferral immediately and audit the cancellation.
            let closed_asks = PENDING_AGENT.with_borrow_mut(|list| {
                let mut closed = Vec::new();
                let mut i = 0;
                while i < list.len() {
                    if !(list[i].tab_alive)() {
                        closed.push(list.remove(i));
                    } else {
                        i += 1;
                    }
                }
                closed
            });
            for mut ask in closed_asks {
                ask.cancel_and_complete();
                audit_refusal(
                    &ask.info,
                    AuditDecision::Cancelled,
                    Some(&BridgeError::user_cancelled()),
                );
            }

            let pending = PENDING_SAVE.with_borrow_mut(std::mem::take);
            for mut ask in pending {
                let accepted = accept_deferred_download(
                    &ask.args,
                    ask.op.clone(),
                    ask.hwnd,
                    &ask.suggested,
                    &ask.uri,
                    ask.private,
                );
                if accepted {
                    ask.complete_accepted();
                } else {
                    ask.cancel_and_complete();
                }
            }
        }

        /// Cancel and complete every deferred download belonging to a closing
        /// window so WebView2 never holds a deferral past teardown.
        pub fn cancel_for_window(window_id: WindowId) {
            let asks = PENDING_AGENT.with_borrow_mut(|list| {
                let mut mine = Vec::new();
                let mut i = 0;
                while i < list.len() {
                    if list[i].window_id == window_id {
                        mine.push(list.remove(i));
                    } else {
                        i += 1;
                    }
                }
                mine
            });
            for mut ask in asks {
                ask.cancel_and_complete();
                audit_refusal(
                    &ask.info,
                    AuditDecision::Cancelled,
                    Some(&BridgeError::user_cancelled()),
                );
            }
            let saves = PENDING_SAVE.with_borrow_mut(|list| {
                let mut mine = Vec::new();
                let mut i = 0;
                while i < list.len() {
                    if list[i].window_id == window_id {
                        mine.push(list.remove(i));
                    } else {
                        i += 1;
                    }
                }
                mine
            });
            for mut save in saves {
                save.cancel_and_complete();
            }
        }

        pub fn summary(private: bool) -> Summary {
            let (any, active) = LIST.with_borrow(|list| {
                let mine = || list.iter().filter(|e| e.listed(private));
                let active = mine()
                    .filter(|e| matches!(e.state, DlState::Running | DlState::Paused))
                    .map(|e| e.op.clone())
                    .collect::<Vec<_>>();
                (mine().next().is_some(), active)
            });
            let sizes = active.iter().map(op_bytes).collect::<Vec<_>>();
            Summary {
                any,
                running: active.len(),
                progress: overall(&sizes),
            }
        }

        pub fn live(id: i64) -> Option<(&'static str, i64, Option<i64>)> {
            let found = LIST.with_borrow(|list| {
                list.iter()
                    .find(|e| e.id == id)
                    .map(|e| (e.state, e.op.clone()))
            });
            let (state, op) = found?;
            let (received, total) = op_bytes(&op);
            Some((state.name(), received, total))
        }

        pub fn cancel_download(id: i64) {
            let target = LIST.with_borrow_mut(|list| {
                let entry = list.iter_mut().find(|e| {
                    e.id == id && matches!(e.state, DlState::Running | DlState::Paused)
                })?;
                entry.state = DlState::Cancelled;
                let out = (entry.op.clone(), entry.path.clone());
                forget_old(list);
                Some(out)
            });
            let Some((op, path)) = target else {
                return;
            };
            let (received, total) = op_bytes(&op);
            let _ = unsafe { op.Cancel() };
            if !path.as_os_str().is_empty() {
                let _ = std::fs::remove_file(&path);
            }
            if id > 0 {
                crate::browser::library::shared().finish_download(
                    id,
                    DlState::Cancelled.name(),
                    received,
                    total,
                );
            }
            wake_loop();
        }

        pub fn pause_download(id: i64) {
            let op = LIST.with_borrow(|list| {
                list.iter()
                    .find(|e| e.id == id && e.state == DlState::Running)
                    .map(|e| e.op.clone())
            });
            if let Some(op) = op {
                let _ = unsafe { op.Pause() };
            }
        }

        pub fn resume_download(id: i64) {
            let op = LIST.with_borrow(|list| {
                list.iter()
                    .find(|e| e.id == id && e.state == DlState::Paused)
                    .map(|e| e.op.clone())
            });
            if let Some(op) = op {
                let _ = unsafe { op.Resume() };
            }
        }

        pub fn forget_private() {
            let active_ids = LIST.with_borrow(|list| {
                list.iter()
                    .filter(|e| e.private && matches!(e.state, DlState::Running | DlState::Paused))
                    .map(|e| e.id)
                    .collect::<Vec<_>>()
            });
            for id in active_ids {
                cancel_download(id);
            }
            LIST.with_borrow_mut(|list| list.retain(|e| !e.private));
        }

        pub fn shutdown() {
            let pending_agent = PENDING_AGENT.with_borrow_mut(std::mem::take);
            for mut ask in pending_agent {
                ask.cancel_and_complete();
                audit_refusal(
                    &ask.info,
                    AuditDecision::Cancelled,
                    Some(&BridgeError::user_cancelled()),
                );
            }
            let pending = PENDING_SAVE.with_borrow_mut(std::mem::take);
            for mut ask in pending {
                ask.cancel_and_complete();
            }
            let active_ids = LIST.with_borrow(|list| {
                list.iter()
                    .filter(|e| matches!(e.state, DlState::Running | DlState::Paused))
                    .map(|e| e.id)
                    .collect::<Vec<_>>()
            });
            for id in active_ids {
                cancel_download(id);
            }
            LIST.with_borrow_mut(Vec::clear);
            crate::browser::library::shared().flush();
        }

        pub fn show_menu(hwnd: isize, rect: [f64; 4], side: bool, private: bool) {
            let menu = muda::Menu::new();
            let rows = LIST.with_borrow(|list| {
                list.iter()
                    .rev()
                    .filter(|e| e.listed(private))
                    .take(MENU_ROWS)
                    .map(|e| (e.id, e.state, e.path.clone(), e.op.clone()))
                    .collect::<Vec<_>>()
            });
            for (id, state, path, op) in rows {
                let there = path.exists();
                let status = match state {
                    DlState::Done if there => String::new(),
                    DlState::Done => format!(" ({})", tr("file moved or deleted")),
                    DlState::Failed => format!(" ({})", tr("failed")),
                    DlState::Cancelled => format!(" ({})", tr("cancelled")),
                    DlState::Paused => format!(" ({})", tr("paused")),
                    DlState::Running => match op_bytes(&op) {
                        (got, Some(total)) => format!(" ({}%)", got.min(total) * 100 / total),
                        (got, None) => format!(" ({:.1} MB)", got as f64 / 1e6),
                    },
                };
                let name = path
                    .file_name()
                    .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
                let title = format!("{}{status}", shorten(&name)).replace('&', "&&");
                let item = |action: &str, text: &str| {
                    muda::MenuItem::with_id(
                        format!("{MENU_PREFIX}{action}:{id}"),
                        tr(text),
                        true,
                        None,
                    )
                };
                if state == DlState::Running {
                    let sub = muda::Submenu::new(title, true);
                    let _ = sub.append(&item("pause", "Pause Download"));
                    let _ = sub.append(&item("cancel", "Cancel Download"));
                    let _ = menu.append(&sub);
                } else if state == DlState::Paused {
                    let sub = muda::Submenu::new(title, true);
                    let _ = sub.append(&item("resume", "Resume Download"));
                    let _ = sub.append(&item("cancel", "Cancel Download"));
                    let _ = menu.append(&sub);
                } else if state == DlState::Done && there {
                    let sub = muda::Submenu::new(title, true);
                    let _ = sub.append(&item("open", "Open"));
                    let _ = sub.append(&item("reveal", "Show in File Explorer"));
                    let _ = menu.append(&sub);
                } else {
                    let _ = menu.append(&muda::MenuItem::new(title, false, None));
                }
            }
            let _ = menu.append(&muda::PredefinedMenuItem::separator());
            let _ = menu.append(&muda::MenuItem::with_id(
                format!("{MENU_PREFIX}all:0"),
                tr("Show All Downloads"),
                true,
                None,
            ));
            let _ = menu.append(&muda::MenuItem::with_id(
                format!("{MENU_PREFIX}folder:0"),
                tr("Open Downloads Folder"),
                true,
                None,
            ));
            queue_popup_menu(hwnd, rect, side, menu);
        }

        pub fn menu_action(what: &str) {
            let Some((action, id)) = what.split_once(':') else {
                return;
            };
            let id = id.parse::<i64>().unwrap_or(0);
            let path = LIST.with_borrow(|list| {
                list.iter()
                    .find(|e| e.id == id && e.state == DlState::Done)
                    .map(|e| e.path.clone())
            });
            match action {
                "pause" => pause_download(id),
                "resume" => resume_download(id),
                "cancel" => cancel_download(id),
                "open" => {
                    if let Some(path) = path {
                        open_path(&path);
                    }
                }
                "reveal" => {
                    if let Some(path) = path {
                        reveal_path(&path);
                    }
                }
                "folder" => {
                    if let Some(dir) = effective_download_folder() {
                        open_path(&dir);
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(windows)]
pub use platform::*;

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn a_replaced_navigation_never_shows_the_error_page() {
        let nav = PageNavFlags::default();
        // Waking a tab: the "New Tab" text is cancelled by the site's load,
        // whichever of the two events comes first.
        nav.started(1, "data:text/html;charset=utf-8;base64,PGgxPg==");
        assert!(!nav.completed(1, false, true));
        nav.started(2, "https://example.com/");
        assert!(!nav.completed(1, false, true));
        assert!(nav.is_loading() && !nav.take_failed());
        assert!(nav.completed(2, true, false));
        assert!(!nav.is_loading() && !nav.take_failed());

        // A real failure of the newest load still counts, once.
        nav.started(3, "https://nope.invalid/");
        assert!(!nav.completed(3, false, true));
        assert!(!nav.take_failed(), "a download may still claim it");
        std::thread::sleep(std::time::Duration::from_millis(350));
        assert!(nav.take_failed() && !nav.take_failed());
    }

    #[cfg(windows)]
    #[test]
    fn a_download_is_not_a_failed_page_in_either_event_order() {
        for download_first in [true, false] {
            let nav = PageNavFlags::default();
            nav.started(1, "https://example.com/a.zip");
            if download_first {
                nav.became_download();
            }
            assert!(!nav.completed(1, false, true));
            if !download_first {
                nav.became_download();
            }
            std::thread::sleep(std::time::Duration::from_millis(350));
            assert!(!nav.take_failed() && !nav.is_loading());

            // The next load on the same tab can fail as usual.
            nav.started(2, "https://nope.invalid/");
            assert!(!nav.completed(2, false, true));
            std::thread::sleep(std::time::Duration::from_millis(350));
            assert!(nav.take_failed());
        }
    }

    fn phys(r: Rect) -> (i32, i32, i32, i32) {
        let p = r.position.to_physical::<i32>(1.0);
        let s = r.size.to_physical::<i32>(1.0);
        (p.x, p.y, s.width, s.height)
    }

    #[test]
    fn dpi_bounds_keep_toolbar_page_and_panel_aligned_at_fractional_scales() {
        for scale in [1.0, 1.25, 1.5, 1.75, 2.0] {
            let size = PhysicalSize::new((1280.0 * scale) as u32 + 1, (800.0 * scale) as u32 + 1);
            let inset = (CARD_INSET * scale).round() as i32;
            let gap = (CARD_GAP * scale).round() as i32;

            // Top layout with bookmarks bar and open panel.
            let (chrome, page, panel, layout) = physical_window_bounds(
                size,
                scale,
                TabLayout::Top,
                true,
                true,
                360.0,
                false,
                false,
            );
            assert_eq!(layout, TabLayout::Top);
            let (cx, cy, cw, ch) = phys(chrome);
            let (px, py, pw, ph) = phys(page);
            let (ax, ay, aw, ah) = phys(panel);
            assert_eq!((cx, cy, cw), (0, 0, size.width as i32));
            assert_eq!(py, ch, "scale={scale}: page top meets chrome bottom");
            assert_eq!(ay, ch, "scale={scale}: panel top meets chrome bottom");
            assert_eq!(ph, ah, "scale={scale}: page and panel heights match");
            assert_eq!(
                px + pw + gap,
                ax,
                "scale={scale}: exact gap between page and panel"
            );
            assert_eq!(
                ax + aw + inset,
                size.width as i32,
                "scale={scale}: panel right edge aligns with window"
            );
            assert_eq!(
                py + ph + inset,
                size.height as i32,
                "scale={scale}: page bottom aligns with window"
            );

            // Side layout with open panel.
            let (chrome, page, panel, layout) = physical_window_bounds(
                size,
                scale,
                TabLayout::Side,
                false,
                true,
                360.0,
                false,
                false,
            );
            assert_eq!(layout, TabLayout::Side);
            let (cx, cy, cw, ch) = phys(chrome);
            let (px, py, pw, ph) = phys(page);
            let (ax, ay, aw, ah) = phys(panel);
            assert_eq!((cx, cy, ch), (0, 0, size.height as i32));
            assert_eq!(px, cw, "scale={scale}: page left meets side chrome right");
            assert_eq!(py, ay, "scale={scale}: page and panel tops match");
            assert_eq!(ph, ah, "scale={scale}: page and panel heights match");
            assert_eq!(px + pw + gap, ax, "scale={scale}: exact gap in side mode");
            assert_eq!(ax + aw + inset, size.width as i32);
        }
    }

    #[test]
    fn dpi_side_layout_falls_back_by_logical_width_not_physical_pixels() {
        // 900 physical px at 150% DPI = 600 logical px (< 760) -> must fall back to Top!
        let (_, _, _, layout) = physical_window_bounds(
            PhysicalSize::new(900, 700),
            1.5,
            TabLayout::Side,
            false,
            false,
            360.0,
            false,
            false,
        );
        assert_eq!(layout, TabLayout::Top);

        // 1200 physical px at 150% DPI = 800 logical px (>= 760) -> stays Side!
        let (_, _, _, layout) = physical_window_bounds(
            PhysicalSize::new(1200, 700),
            1.5,
            TabLayout::Side,
            false,
            false,
            360.0,
            false,
            false,
        );
        assert_eq!(layout, TabLayout::Side);
    }

    #[test]
    fn cdp_messages_json_encode_scripts_and_world_names() {
        let world = cdp_create_isolated_world_params("FRAME\"1\\x", "lume-page-driver");
        let v: serde_json::Value = serde_json::from_str(&world).unwrap();
        assert_eq!(v["frameId"], "FRAME\"1\\x");
        assert_eq!(v["worldName"], "lume-page-driver");

        let tricky = "const s = \"a\\nb\\u0000</script>\";\nreturn 'ok';";
        let eval = cdp_runtime_evaluate_params(tricky, 42);
        let ev: serde_json::Value = serde_json::from_str(&eval).unwrap();
        assert_eq!(ev["expression"], tricky);
        assert_eq!(ev["contextId"], 42);
        assert_eq!(ev["returnByValue"], true);
        assert!(ev.get("userGesture").is_none());
    }

    #[test]
    fn cdp_frame_and_world_parsers_validate_shape() {
        assert_eq!(
            parse_cdp_main_frame_id(r#"{"frameTree":{"frame":{"id":"ABC123"}}}"#).unwrap(),
            "ABC123"
        );
        assert!(parse_cdp_main_frame_id(r#"{"frameTree":{"frame":{"id":""}}}"#).is_err());
        assert!(parse_cdp_main_frame_id("{}").is_err());

        assert_eq!(
            parse_cdp_execution_context_id(r#"{"executionContextId":7}"#).unwrap(),
            7
        );
        assert!(parse_cdp_execution_context_id(r#"{"executionContextId":0}"#).is_err());
        assert!(parse_cdp_execution_context_id("{}").is_err());
    }

    #[test]
    fn cdp_eval_reply_matches_macos_value_exception_and_serialization_shape() {
        // Object value -> compact JSON text.
        assert_eq!(
            parse_cdp_eval_reply(
                true,
                r#"{"result":{"type":"object","value":{"ok":true,"value":{"n":1}}}}"#
            ),
            CdpEvalOutcome::Value(r#"{"ok":true,"value":{"n":1}}"#.into())
        );
        // String value -> JSON-quoted string (matches NSJSONSerialization FragmentsAllowed).
        assert_eq!(
            parse_cdp_eval_reply(
                true,
                r#"{"result":{"type":"string","value":"https://a.test"}}"#
            ),
            CdpEvalOutcome::Value(r#""https://a.test""#.into())
        );
        // Boolean and number primitives.
        assert_eq!(
            parse_cdp_eval_reply(true, r#"{"result":{"type":"boolean","value":true}}"#),
            CdpEvalOutcome::Value("true".into())
        );
        assert_eq!(
            parse_cdp_eval_reply(true, r#"{"result":{"type":"number","value":42}}"#),
            CdpEvalOutcome::Value("42".into())
        );
        // null, undefined, and thrown exceptions -> empty string (macOS Q1 semantics).
        assert_eq!(
            parse_cdp_eval_reply(
                true,
                r#"{"result":{"type":"object","subtype":"null","value":null}}"#
            ),
            CdpEvalOutcome::Value(String::new())
        );
        assert_eq!(
            parse_cdp_eval_reply(true, r#"{"result":{"type":"undefined"}}"#),
            CdpEvalOutcome::Value(String::new())
        );
        assert_eq!(
            parse_cdp_eval_reply(
                true,
                r#"{"result":{"type":"object","subtype":"error"},"exceptionDetails":{"exceptionId":1,"text":"Uncaught"}}"#
            ),
            CdpEvalOutcome::Value(String::new())
        );
        // Unserializable values (NaN / BigInt / DOM node without value / circular error) -> typed error.
        assert!(matches!(
            parse_cdp_eval_reply(
                true,
                r#"{"result":{"type":"number","unserializableValue":"NaN"}}"#
            ),
            CdpEvalOutcome::Error(_)
        ));
        assert!(matches!(
            parse_cdp_eval_reply(
                true,
                r#"{"result":{"type":"bigint","unserializableValue":"1n"}}"#
            ),
            CdpEvalOutcome::Error(_)
        ));
        assert!(matches!(
            parse_cdp_eval_reply(true, r#"{"result":{"type":"function","objectId":"1"}}"#),
            CdpEvalOutcome::Error(_)
        ));
        assert!(matches!(
            parse_cdp_eval_reply(
                false,
                r#"{"code":-32000,"message":"Object reference chain is too long"}"#
            ),
            CdpEvalOutcome::Error(_)
        ));
    }

    #[test]
    fn cdp_stale_context_retries_once_only_when_script_certainly_did_not_run() {
        // Explicit "Cannot find context with specified id": script never started.
        let missing = parse_cdp_eval_reply(
            false,
            r#"{"code":-32000,"message":"Cannot find context with specified id"}"#,
        );
        assert_eq!(missing, CdpEvalOutcome::StaleContextNotRun);
        assert!(should_retry_stale_context(&missing, false));
        // Retry budget is strictly one fresh attempt.
        assert!(!should_retry_stale_context(&missing, true));
        assert!(should_invalidate_cached_context(&missing, false));

        // Nested {"error": ...} shape also recognized.
        let nested = parse_cdp_eval_reply(
            true,
            r#"{"error":{"code":-32000,"message":"Cannot find context with specified id"}}"#,
        );
        assert_eq!(nested, CdpEvalOutcome::StaleContextNotRun);

        // "Execution context was destroyed" can happen mid-run: NEVER retry!
        let destroyed = parse_cdp_eval_reply(
            false,
            r#"{"code":-32000,"message":"Execution context was destroyed."}"#,
        );
        assert!(matches!(destroyed, CdpEvalOutcome::Error(_)));
        assert!(!should_retry_stale_context(&destroyed, false));
        assert!(should_invalidate_cached_context(&destroyed, false));

        // Generic COM failure without clear pre-run proof: NEVER retry!
        let generic = parse_cdp_eval_reply(false, "");
        assert!(matches!(generic, CdpEvalOutcome::Error(_)));
        assert!(!should_retry_stale_context(&generic, false));
        assert!(should_invalidate_cached_context(&generic, false));

        // Thrown script exception: never retry and keep the world cached.
        let thrown = parse_cdp_eval_reply(
            true,
            r#"{"result":{"type":"object"},"exceptionDetails":{"exceptionId":1,"text":"Uncaught"}}"#,
        );
        assert!(!should_retry_stale_context(&thrown, false));
        assert!(!should_invalidate_cached_context(&thrown, true));
    }

    #[test]
    fn cdp_coordinates_account_for_page_zoom_at_50_100_and_150_percent() {
        assert_eq!(cdp_viewport_point(200.0, 120.0, 0.5), (100.0, 60.0));
        assert_eq!(cdp_viewport_point(200.0, 120.0, 1.0), (200.0, 120.0));
        assert_eq!(cdp_viewport_point(200.0, 120.0, 1.5), (300.0, 180.0));
        // Degenerate or non-finite zoom falls back to 100%.
        assert_eq!(cdp_viewport_point(50.0, 25.0, 0.0), (50.0, 25.0));
        assert_eq!(cdp_viewport_point(50.0, 25.0, f64::NAN), (50.0, 25.0));

        for (zoom, expected_x, expected_y) in
            [(0.5, 50.0, 20.0), (1.0, 100.0, 40.0), (1.5, 150.0, 60.0)]
        {
            let steps = cdp_click_steps(100.0, 40.0, zoom);
            assert_eq!(steps.len(), 3);
            let types: Vec<String> = steps
                .iter()
                .map(|s| {
                    assert_eq!(s.method, "Input.dispatchMouseEvent");
                    let v: serde_json::Value = serde_json::from_str(&s.params).unwrap();
                    assert_eq!(v["x"].as_f64().unwrap(), expected_x);
                    assert_eq!(v["y"].as_f64().unwrap(), expected_y);
                    v["type"].as_str().unwrap().to_owned()
                })
                .collect();
            assert_eq!(types, vec!["mouseMoved", "mousePressed", "mouseReleased"]);
        }
    }

    #[test]
    fn cdp_type_and_backspace_json_encode_text_and_respect_multiline() {
        let single = cdp_type_steps("a\"b\\c\nd\te\u{0000}\u{001b}🙂", false);
        assert_eq!(single.len(), 1);
        assert_eq!(single[0].method, "Input.insertText");
        let v: serde_json::Value = serde_json::from_str(&single[0].params).unwrap();
        assert_eq!(v["text"], "a\"b\\cde🙂");

        let multi = cdp_type_steps("line1\nline2\t!", true);
        assert_eq!(multi.len(), 4);
        assert_eq!(multi[0].method, "Input.insertText");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&multi[0].params).unwrap()["text"],
            "line1"
        );
        assert_eq!(multi[1].method, "Input.dispatchKeyEvent");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&multi[1].params).unwrap()["key"],
            "Enter"
        );
        assert_eq!(multi[2].method, "Input.dispatchKeyEvent");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&multi[2].params).unwrap()["type"],
            "keyUp"
        );
        assert_eq!(multi[3].method, "Input.insertText");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&multi[3].params).unwrap()["text"],
            "line2\t!"
        );

        let bs = cdp_backspace_steps();
        assert_eq!(bs.len(), 2);
        assert_eq!(bs[0].method, "Input.dispatchKeyEvent");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&bs[0].params).unwrap()["key"],
            "Backspace"
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&bs[1].params).unwrap()["type"],
            "keyUp"
        );
    }

    #[test]
    fn script_dialog_decision_covers_agent_driven_turns_and_unclear_facts() {
        // Pure user tab -> show native dialog to user.
        assert_eq!(
            decide_script_dialog(Some(ScriptDialogFacts {
                agent_tab: false,
                driven: false,
                bridge_acted_last: false,
                turn_active: Some(false),
            })),
            ScriptDialogAction::ShowToUser
        );
        assert_eq!(
            decide_script_dialog(Some(ScriptDialogFacts {
                agent_tab: false,
                driven: false,
                bridge_acted_last: false,
                turn_active: None,
            })),
            ScriptDialogAction::ShowToUser
        );

        // Agent-owned tab -> always dismiss, even after turn ends.
        assert_eq!(
            decide_script_dialog(Some(ScriptDialogFacts {
                agent_tab: true,
                driven: false,
                bridge_acted_last: false,
                turn_active: Some(false),
            })),
            ScriptDialogAction::Dismiss
        );

        // Currently driven user tab -> always dismiss.
        assert_eq!(
            decide_script_dialog(Some(ScriptDialogFacts {
                agent_tab: false,
                driven: true,
                bridge_acted_last: false,
                turn_active: Some(false),
            })),
            ScriptDialogAction::Dismiss
        );

        // User tab where bridge acted last while turn is still active -> dismiss.
        assert_eq!(
            decide_script_dialog(Some(ScriptDialogFacts {
                agent_tab: false,
                driven: false,
                bridge_acted_last: true,
                turn_active: Some(true),
            })),
            ScriptDialogAction::Dismiss
        );

        // User tab where bridge acted last AFTER turn ended -> show dialog to user!
        assert_eq!(
            decide_script_dialog(Some(ScriptDialogFacts {
                agent_tab: false,
                driven: false,
                bridge_acted_last: true,
                turn_active: Some(false),
            })),
            ScriptDialogAction::ShowToUser
        );

        // Unclear facts (None, or bridge acted last with unknown turn state) -> dismiss fail-closed.
        assert_eq!(decide_script_dialog(None), ScriptDialogAction::Dismiss);
        assert_eq!(
            decide_script_dialog(Some(ScriptDialogFacts {
                agent_tab: false,
                driven: false,
                bridge_acted_last: true,
                turn_active: None,
            })),
            ScriptDialogAction::Dismiss
        );
    }

    #[test]
    fn script_dialog_title_uses_site_host_and_message_is_bounded_plain_text() {
        assert_eq!(
            format_script_dialog_title("https://example.com:8443/path?q=1"),
            "example.com says"
        );
        assert_eq!(
            format_script_dialog_title("http://127.0.0.1:9000/test"),
            "127.0.0.1 says"
        );
        assert_eq!(format_script_dialog_title("about:blank"), "This page says");
        assert_eq!(format_script_dialog_title(""), "This page says");

        assert_eq!(
            sanitize_script_dialog_message("a\r\nb\0c\u{202e}d\te", 100),
            "a\nbcd\te"
        );
        let long = sanitize_script_dialog_message(&"x".repeat(50), 10);
        assert_eq!(long, "xxxxxxxxxx…");
        assert_eq!(
            sanitize_script_dialog_default("val\r\nue\0\u{202e}!", 20),
            "value!"
        );
    }
}
