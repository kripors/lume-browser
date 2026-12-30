//! Downloads. wry can start one but not report progress or cancel it, so its
//! two "became a download" methods are replaced and Lume drives `WKDownload`.
//!
//! A download first waits for its window to say who asked for it (`claim`),
//! then for WebKit to ask where the file goes. Only then is it decided.

use std::cell::{Cell, RefCell};
use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;

use block2::{DynBlock, RcBlock};
use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Imp, NSObject, NSObjectProtocol, ProtocolObject, Sel};
use objc2::{MainThreadMarker, MainThreadOnly, Message, define_class, msg_send, sel};
use objc2_app_kit::{NSModalResponseOK, NSSavePanel, NSWindow, NSWorkspace};
use objc2_foundation::{
    NSArray, NSData, NSError, NSFileManager, NSProgressReporting, NSRunLoop, NSString, NSTimer,
    NSURL, NSURLResponse,
};
use objc2_web_kit::{WKDownload, WKDownloadDelegate, WKWebView};

use crate::i18n::tr;

pub const MENU_PREFIX: &str = "lume-dl-";
/// A page can start downloads by itself; more than this at once are refused.
const MAX_RUNNING: usize = 10;
/// File systems allow 255 bytes; leaves room for " (12)".
const MAX_NAME_BYTES: usize = 200;
const MENU_ROWS: usize = 10;

type Answer = RcBlock<dyn Fn(*mut NSURL)>;

/// Who a download belongs to.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Origin {
    pub private: bool,
    pub agent: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum State {
    Waiting,
    Running,
    Done,
    Failed,
    Cancelled,
}

impl State {
    /// As stored in the library.
    fn name(self) -> &'static str {
        match self {
            State::Waiting | State::Running => "running",
            State::Done => "done",
            State::Failed => "failed",
            State::Cancelled => "cancelled",
        }
    }
}

struct Entry {
    /// Library row, or negative for a private window, which leaves no row.
    id: i64,
    download: Retained<WKDownload>,
    webview: Retained<WKWebView>,
    origin: Option<Origin>,
    offer: Option<(String, Answer)>,
    path: PathBuf,
    state: State,
}

impl Drop for Entry {
    fn drop(&mut self) {
        // WebKit throws if a question is dropped without an answer.
        if let Some((_, answer)) = self.offer.take() {
            answer.call((null_mut(),));
        }
    }
}

thread_local! {
    static LIST: RefCell<Vec<Entry>> = const { RefCell::new(Vec::new()) };
    static DELEGATE: RefCell<Option<Retained<Delegate>>> = const { RefCell::new(None) };
    static TIMER: RefCell<Option<Retained<NSTimer>>> = const { RefCell::new(None) };
    static NEXT_PRIVATE: Cell<i64> = const { Cell::new(-1) };
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    unsafe impl WKDownloadDelegate for Delegate {
        #[unsafe(method(download:decideDestinationUsingResponse:suggestedFilename:completionHandler:))]
        fn decide(
            &self,
            download: &WKDownload,
            _response: &NSURLResponse,
            name: &NSString,
            answer: &DynBlock<dyn Fn(*mut NSURL)>,
        ) {
            let mut offer = Some((name.to_string(), answer.copy()));
            with_entry(download, |e| e.offer = offer.take());
            if let Some((_, answer)) = offer {
                answer.call((null_mut(),));
            }
        }

        #[unsafe(method(downloadDidFinish:))]
        fn finished(&self, download: &WKDownload) {
            end(download, State::Done);
        }

        #[unsafe(method(download:didFailWithError:resumeData:))]
        fn failed(&self, download: &WKDownload, error: &NSError, _resume: Option<&NSData>) {
            tracing::warn!("download failed: {}", error.localizedDescription());
            end(download, State::Failed);
        }
    }
);

fn with_entry<T>(download: &WKDownload, f: impl FnOnce(&mut Entry) -> T) -> Option<T> {
    LIST.with_borrow_mut(|list| {
        list.iter_mut()
            .find(|e| std::ptr::eq(&*e.download, download))
            .map(f)
    })
}

/// Take over the downloads of wry's navigation delegate. The page must be
/// built with a download handler, or wry cancels instead of downloading.
pub fn install(webview: &WKWebView) {
    unsafe extern "C-unwind" fn became(
        _this: &AnyObject,
        _cmd: Sel,
        webview: &WKWebView,
        _from: *mut AnyObject,
        download: &WKDownload,
    ) {
        begin(webview, download);
    }
    unsafe extern "C-unwind" fn from_menu(
        _this: &AnyObject,
        _cmd: Sel,
        webview: &WKWebView,
        download: &WKDownload,
    ) {
        begin(webview, download);
    }
    let Some(delegate) = (unsafe { webview.navigationDelegate() }) else {
        return;
    };
    let object: &AnyObject = delegate.as_ref();
    let class: *const AnyClass = object.class();
    unsafe {
        let imp: Imp = std::mem::transmute::<
            unsafe extern "C-unwind" fn(&AnyObject, Sel, &WKWebView, *mut AnyObject, &WKDownload),
            Imp,
        >(became);
        for method in [
            sel!(webView:navigationAction:didBecomeDownload:),
            sel!(webView:navigationResponse:didBecomeDownload:),
        ] {
            objc2::ffi::class_replaceMethod(class.cast_mut(), method, imp, c"v@:@@@".as_ptr());
        }
        // "Download Linked File" and "Download Image" report here only.
        let imp: Imp = std::mem::transmute::<
            unsafe extern "C-unwind" fn(&AnyObject, Sel, &WKWebView, &WKDownload),
            Imp,
        >(from_menu);
        objc2::ffi::class_addMethod(
            class.cast_mut(),
            sel!(_webView:contextMenuDidCreateDownload:),
            imp,
            c"v@:@@".as_ptr(),
        );
        // WebKit asks which methods exist only when the delegate is set.
        webview.setNavigationDelegate(None);
        webview.setNavigationDelegate(Some(&delegate));
    }
}

fn begin(webview: &WKWebView, download: &WKDownload) {
    use objc2::Message;
    let mtm = MainThreadMarker::from(webview);
    let delegate = DELEGATE.with_borrow_mut(|d| {
        d.get_or_insert_with(|| unsafe { msg_send![Delegate::alloc(mtm), init] })
            .clone()
    });
    LIST.with_borrow_mut(|list| {
        list.push(Entry {
            id: 0,
            download: download.retain(),
            webview: webview.retain(),
            origin: None,
            offer: None,
            path: PathBuf::new(),
            state: State::Waiting,
        });
    });
    // Weak; `DELEGATE` keeps it alive.
    unsafe { download.setDelegate(Some(ProtocolObject::from_ref(&*delegate))) };
    keep_time();
}

/// Pages with a new download, for the window that owns them to `claim`.
pub fn unclaimed() -> Vec<Retained<WKWebView>> {
    LIST.with_borrow(|list| {
        list.iter()
            .filter(|e| e.origin.is_none())
            .map(|e| e.webview.clone())
            .collect()
    })
}

pub fn claim(webview: &WKWebView, origin: Origin) {
    LIST.with_borrow_mut(|list| {
        for e in list.iter_mut() {
            if e.origin.is_none() && std::ptr::eq(&*e.webview, webview) {
                e.origin = Some(origin);
            }
        }
    });
}

/// Answer every download that is ready. Called from the window's poll.
pub fn decide_ready() {
    let mut refused = Vec::new();
    let mut ready = Vec::new();
    LIST.with_borrow_mut(|list| {
        let mut running = list.iter().filter(|e| e.state == State::Running).count();
        let mut i = 0;
        while i < list.len() {
            let e = &mut list[i];
            // The tab closed before any window claimed the download.
            let orphan = e.origin.is_none() && e.webview.window().is_none();
            // Fail closed: an agent's download needs an approval that does
            // not exist yet (plan 06-07).
            let agent = e.origin.is_some_and(|o| o.agent);
            if e.state == State::Waiting && (orphan || agent) {
                refused.push(list.remove(i));
                continue;
            }
            if e.state == State::Waiting
                && let Some(origin) = e.origin
                && e.offer.is_some()
            {
                if running >= MAX_RUNNING {
                    refused.push(list.remove(i));
                    continue;
                }
                running += 1;
                e.state = State::Running;
                ready.extend(e.offer.take().map(|o| (e.download.clone(), o, origin)));
            }
            i += 1;
        }
    });
    // Outside the borrow: WebKit may call the delegate back at once.
    for e in &refused {
        tracing::info!("download refused");
        // Not asked for a place yet: nothing to answer, so stop it.
        if e.offer.is_none() {
            unsafe { e.download.cancel(None) };
        }
    }
    drop(refused);
    for (download, (suggested, answer), origin) in ready {
        accept(&download, &suggested, &answer, origin);
    }
}

fn accept(download: &WKDownload, suggested: &str, answer: &Answer, origin: Origin) {
    if super::window::settings_snapshot().ask_where_to_save
        && let Some(window) = with_entry(download, |e| e.webview.clone()).and_then(|wv| wv.window())
    {
        show_save_panel(download, &window, suggested, answer, origin);
        return;
    }
    match place_in_folder(suggested) {
        Some(path) => finish_accept(download, path, answer, origin),
        None => {
            end(download, State::Failed);
            answer.call((null_mut(),));
        }
    }
}

fn place_in_folder(suggested: &str) -> Option<PathBuf> {
    let taken = LIST.with_borrow(|list| list.iter().map(|e| e.path.clone()).collect::<Vec<_>>());
    folder().and_then(|dir| {
        std::fs::create_dir_all(&dir).ok()?;
        Some(free_path(&dir, &safe_name(suggested), |p| {
            taken.iter().any(|t| t == p) || p.symlink_metadata().is_ok()
        }))
    })
}

fn finish_accept(download: &WKDownload, path: PathBuf, answer: &Answer, origin: Origin) {
    let name = path
        .file_name()
        .map_or_else(|| "download".into(), |n| n.to_string_lossy().into_owned());
    let id = if origin.private {
        NEXT_PRIVATE.replace(NEXT_PRIVATE.get() - 1)
    } else {
        let url = unsafe { download.originalRequest() }
            .and_then(|r| r.URL())
            .and_then(|u| u.absoluteString())
            .map_or_else(String::new, |s| s.to_string());
        // A `data:` address is the whole file.
        let url: String = url.chars().take(2048).collect();
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64);
        super::library::shared().add_download(&name, &url, &path.to_string_lossy(), at)
    };
    with_entry(download, |e| {
        e.id = id;
        e.path = path.clone();
    });
    let url =
        NSURL::fileURLWithPath_isDirectory(&NSString::from_str(&path.to_string_lossy()), false);
    answer.call((Retained::as_ptr(&url).cast_mut(),));
}

fn show_save_panel(
    download: &WKDownload,
    window: &NSWindow,
    suggested: &str,
    answer: &Answer,
    origin: Origin,
) {
    let Some(mtm) = MainThreadMarker::new() else {
        end(download, State::Cancelled);
        answer.call((null_mut(),));
        return;
    };
    let panel = NSSavePanel::savePanel(mtm);
    panel.setNameFieldStringValue(&NSString::from_str(&safe_name(suggested)));
    if let Some(dir) = folder() {
        let dir_url =
            NSURL::fileURLWithPath_isDirectory(&NSString::from_str(&dir.to_string_lossy()), true);
        panel.setDirectoryURL(Some(&dir_url));
    }
    let download = download.retain();
    let answer = answer.copy();
    let panel_keep = panel.clone();
    let handler = RcBlock::new(move |response: objc2_app_kit::NSModalResponse| {
        let _ = &panel_keep;
        if response == NSModalResponseOK
            && let Some(url) = panel_keep.URL()
            && let Some(path) = url.path().map(|p| PathBuf::from(p.to_string()))
            && let Some(path) = sanitize_panel_path(&path)
            && make_room(&path)
        {
            finish_accept(&download, path, &answer, origin);
            return;
        }
        end(&download, State::Cancelled);
        answer.call((null_mut(),));
    });
    panel.beginSheetModalForWindow_completionHandler(window, &handler);
}

/// WebKit refuses to write over a file. The user already agreed to replace
/// this one; the Trash keeps it in case the download fails.
fn make_room(path: &Path) -> bool {
    if path.symlink_metadata().is_err() {
        return true;
    }
    let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
    NSFileManager::defaultManager()
        .trashItemAtURL_resultingItemURL_error(&url, None)
        .inspect_err(|e| tracing::warn!("file not replaced: {e}"))
        .is_ok()
}

fn sanitize_panel_path(path: &Path) -> Option<PathBuf> {
    let parent = path.parent()?;
    let raw = path.file_name()?.to_string_lossy();
    let safe = safe_name(&raw);
    let target = parent.join(&safe);
    if safe == raw || target.symlink_metadata().is_err() {
        Some(target)
    } else {
        Some(free_path(parent, &safe, |p| p.symlink_metadata().is_ok()))
    }
}

pub(crate) fn resolve_download_folder(
    configured: &str,
    default: Option<PathBuf>,
    usable: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    if !configured.is_empty() {
        let dir = PathBuf::from(configured);
        if dir.is_absolute() && usable(&dir) {
            return Some(dir);
        }
    }
    default
}

fn folder_usable(path: &Path) -> bool {
    if !path.is_dir() {
        return false;
    }
    #[cfg(unix)]
    {
        let Ok(c) = CString::new(path.as_os_str().as_encoded_bytes()) else {
            return false;
        };
        unsafe { libc::access(c.as_ptr(), libc::W_OK) == 0 }
    }
    #[cfg(not(unix))]
    {
        !std::fs::metadata(path)
            .map(|m| m.permissions().readonly())
            .unwrap_or(true)
    }
}

fn folder() -> Option<PathBuf> {
    let settings = super::window::settings_snapshot();
    resolve_download_folder(&settings.download_dir, dirs::download_dir(), folder_usable)
}

pub(crate) fn effective_download_folder() -> Option<PathBuf> {
    folder()
}

/// Received bytes and, when the server told, the size.
fn progress(download: &WKDownload) -> (i64, Option<i64>) {
    let p = download.progress();
    (
        p.completedUnitCount().max(0),
        Some(p.totalUnitCount()).filter(|t| *t > 0),
    )
}

/// The first end counts: a cancelled download may still report a failure.
fn end(download: &WKDownload, state: State) {
    let ended = with_entry(download, |e| {
        if e.state != State::Running {
            return None;
        }
        e.state = state;
        Some((e.id, e.path.clone()))
    });
    let Some(Some((id, path))) = ended else {
        // Failed before it was accepted.
        LIST.with_borrow_mut(|list| {
            let at = list
                .iter()
                .position(|e| std::ptr::eq(&*e.download, download) && e.state == State::Waiting);
            at.map(|i| list.remove(i))
        });
        return;
    };
    let (received, total) = progress(download);
    if state == State::Done {
        quarantine(&path);
    } else if !path.as_os_str().is_empty() {
        // WebKit leaves what it received so far.
        let _ = std::fs::remove_file(&path);
    }
    if id > 0 {
        super::library::shared().finish_download(id, state.name(), received, total);
    }
}

pub fn cancel_download(id: i64) {
    cancel(id);
}

fn cancel(id: i64) {
    let download = LIST.with_borrow(|list| {
        list.iter()
            .find(|e| e.id == id && e.state == State::Running)
            .map(|e| (e.download.clone(), e.path.clone()))
    });
    let Some((download, path)) = download else {
        return;
    };
    end(&download, State::Cancelled);
    // It may still write between the call and the end of the transfer.
    let stopped = RcBlock::new(move |_resume: *mut NSData| {
        let _ = std::fs::remove_file(&path);
    });
    unsafe { download.cancel(Some(&stopped)) };
}

/// The private downloads list goes with its window.
pub fn forget_private() {
    let running = LIST.with_borrow(|list| {
        list.iter()
            .filter(|e| e.id < 0 && e.state == State::Running)
            .map(|e| e.id)
            .collect::<Vec<_>>()
    });
    for id in running {
        cancel(id);
    }
    let gone = LIST.with_borrow_mut(|list| {
        list.extract_if(.., |e| e.id < 0 || e.origin.is_some_and(|o| o.private))
            .collect::<Vec<_>>()
    });
    drop(gone);
}

/// Lume is quitting: leave no half files.
pub fn shutdown() {
    let ids = LIST.with_borrow(|list| list.iter().map(|e| e.id).collect::<Vec<_>>());
    for id in ids {
        cancel(id);
    }
    drop(LIST.take());
    super::library::shared().flush();
}

/// What the toolbar button shows.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Summary {
    pub any: bool,
    pub running: usize,
    /// 0 to 1; None while no size is known.
    pub progress: Option<f64>,
}

pub fn summary(private: bool) -> Summary {
    let (any, running) = LIST.with_borrow(|list| {
        let mine = || {
            list.iter()
                .filter(|e| e.state != State::Waiting && (e.id < 0) == private)
        };
        let running = mine()
            .filter(|e| e.state == State::Running)
            .map(|e| e.download.clone())
            .collect::<Vec<_>>();
        (mine().next().is_some(), running)
    });
    let sizes = running.iter().map(|d| progress(d)).collect::<Vec<_>>();
    Summary {
        any,
        running: running.len(),
        progress: overall(&sizes),
    }
}

/// Whole percents, so the toolbar is not redrawn for every packet.
fn overall(sizes: &[(i64, Option<i64>)]) -> Option<f64> {
    let known = sizes
        .iter()
        .filter_map(|(got, total)| Some((*got, (*total)?)));
    let (got, total) = known.fold((0, 0), |(a, b), (got, total)| {
        (a + got.min(total), b + total)
    });
    (total > 0).then(|| (got as f64 / total as f64 * 100.0).floor() / 100.0)
}

/// Live state and bytes of a download owned by this run, by library id.
pub fn live(id: i64) -> Option<(&'static str, i64, Option<i64>)> {
    let found = LIST.with_borrow(|list| {
        list.iter()
            .find(|e| e.id == id && e.state != State::Waiting)
            .map(|e| (e.state, e.download.clone()))
    });
    let (state, download) = found?;
    let (received, total) = progress(&download);
    Some((state.name(), received, total))
}

/// The list under the toolbar button.
pub fn show_menu(toolbar: Retained<WKWebView>, rect: [f64; 4], side: bool, private: bool) {
    // The menu runs its own event loop, so it opens after this event ends.
    let show = RcBlock::new(move || {
        let menu = muda::Menu::new();
        let rows = LIST.with_borrow(|list| {
            list.iter()
                .rev()
                .filter(|e| e.state != State::Waiting && (e.id < 0) == private)
                .take(MENU_ROWS)
                .map(|e| (e.id, e.state, e.path.clone(), e.download.clone()))
                .collect::<Vec<_>>()
        });
        for (id, state, path, download) in rows {
            let there = path.exists();
            let status = match state {
                State::Done if there => String::new(),
                State::Done => format!(" ({})", tr("file moved or deleted")),
                State::Failed => format!(" ({})", tr("failed")),
                State::Cancelled => format!(" ({})", tr("cancelled")),
                State::Waiting | State::Running => match progress(&download) {
                    (got, Some(total)) => format!(" ({}%)", got.min(total) * 100 / total),
                    (got, None) => format!(" ({:.1} MB)", got as f64 / 1e6),
                },
            };
            let name = path
                .file_name()
                .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
            // `&` marks a shortcut letter in a menu title.
            let title = format!("{}{status}", shorten(&name)).replace('&', "&&");
            let item = |action: &str, text: &str| {
                muda::MenuItem::with_id(format!("{MENU_PREFIX}{action}:{id}"), tr(text), true, None)
            };
            if state == State::Running {
                let sub = muda::Submenu::new(title, true);
                let _ = sub.append(&item("cancel", "Cancel Download"));
                let _ = menu.append(&sub);
            } else if state == State::Done && there {
                let sub = muda::Submenu::new(title, true);
                let _ = sub.append(&item("open", "Open"));
                let _ = sub.append(&item("reveal", "Show in Finder"));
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
        super::extensions::pop_up(&menu, &toolbar, rect, side);
    });
    unsafe { NSRunLoop::mainRunLoop().performBlock(&show) };
}

/// Run a click in the list; `what` is the menu id after `MENU_PREFIX`.
pub fn menu_action(what: &str) {
    let Some((action, id)) = what.split_once(':') else {
        return;
    };
    let id = id.parse::<i64>().unwrap_or(0);
    let path = LIST.with_borrow(|list| {
        list.iter()
            .find(|e| e.id == id && e.state == State::Done)
            .map(|e| e.path.clone())
    });
    match action {
        "cancel" => cancel(id),
        "open" => {
            if let Some(path) = path {
                open(&path);
            }
        }
        "reveal" => {
            if let Some(path) = path {
                reveal(&path);
            }
        }
        "folder" => {
            if let Some(dir) = folder() {
                open(&dir);
            }
        }
        _ => {}
    }
}

pub fn open_path(path: &Path) {
    open(path);
}

fn open(path: &Path) {
    let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
    NSWorkspace::sharedWorkspace().openURL(&url);
}

pub fn reveal_path(path: &Path) {
    reveal(path);
}

fn reveal(path: &Path) {
    let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
    NSWorkspace::sharedWorkspace()
        .activateFileViewerSelectingURLs(&NSArray::from_retained_slice(&[url]));
}

/// WebKit reports progress to nobody, so wake the main loop while one runs.
fn keep_time() {
    if TIMER.with_borrow(Option::is_some) {
        return;
    }
    let tick = RcBlock::new(|timer: std::ptr::NonNull<NSTimer>| {
        let busy = LIST.with_borrow(|list| {
            list.iter()
                .any(|e| matches!(e.state, State::Waiting | State::Running))
        });
        if !busy {
            unsafe { timer.as_ref() }.invalidate();
            TIMER.set(None);
        } else if let Some(proxy) = super::window::LOOP_PROXY.get() {
            let _ = proxy.send_event(());
        }
    });
    let timer = unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(0.25, true, &tick) };
    TIMER.set(Some(timer));
}

/// macOS checks a file marked like this before it first runs.
fn quarantine(path: &Path) {
    let Ok(file) = CString::new(path.as_os_str().as_encoded_bytes()) else {
        return;
    };
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let value = format!("0081;{at:08x};Lume;{}", uuid::Uuid::new_v4());
    let done = unsafe {
        libc::setxattr(
            file.as_ptr(),
            c"com.apple.quarantine".as_ptr(),
            value.as_ptr().cast(),
            value.len(),
            0,
            0,
        )
    };
    if done != 0 {
        tracing::warn!(
            "downloaded file not marked: {}",
            std::io::Error::last_os_error()
        );
    }
}

/// The site picks the name, so it may not pick a folder, a hidden file or
/// text that reads in another direction ("exe.pdf" for "fdp.exe").
fn safe_name(suggested: &str) -> String {
    let clean: String = suggested
        .chars()
        .map(|c| if matches!(c, '/' | '\\' | ':') { '_' } else { c })
        .filter(|c| {
            !c.is_control()
                && !matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
        .collect();
    let clean = clean.trim().trim_start_matches('.').trim();
    if clean.is_empty() {
        return "download".into();
    }
    let (stem, ext) = split_ext(clean);
    let mut keep = MAX_NAME_BYTES.saturating_sub(ext.len()).min(stem.len());
    while !stem.is_char_boundary(keep) {
        keep -= 1;
    }
    format!("{}{ext}", &stem[..keep])
}

/// "a.tar.gz" is "a" and ".tar.gz"; an "extension" too long to be one stays
/// in the stem.
fn split_ext(name: &str) -> (&str, &str) {
    let at = name.rfind('.').filter(|i| *i > 0 && name.len() - i <= 20);
    let at = at.map(|i| {
        if name[..i].ends_with(".tar") && i > 4 {
            i - 4
        } else {
            i
        }
    });
    name.split_at(at.unwrap_or(name.len()))
}

fn free_path(dir: &Path, name: &str, taken: impl Fn(&Path) -> bool) -> PathBuf {
    let (stem, ext) = split_ext(name);
    let mut path = dir.join(name);
    let mut n = 1;
    while taken(&path) {
        path = dir.join(format!("{stem} ({n}){ext}"));
        n += 1;
    }
    path
}

fn shorten(name: &str) -> String {
    let chars = name.chars().collect::<Vec<_>>();
    if chars.len() <= 48 {
        return name.to_owned();
    }
    let head: String = chars[..30].iter().collect();
    let tail: String = chars[chars.len() - 15..].iter().collect();
    format!("{head}…{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_site_cannot_pick_a_folder_or_hide_the_file() {
        assert_eq!(
            safe_name("../../.ssh/authorized_keys"),
            "_.._.ssh_authorized_keys"
        );
        assert_eq!(safe_name(".zshrc"), "zshrc");
        assert_eq!(safe_name("a\\b:c.txt"), "a_b_c.txt");
        assert_eq!(safe_name("nota\u{202e}fdp.exe"), "notafdp.exe");
        assert_eq!(safe_name("a\0\nb.txt"), "ab.txt");
        for empty in ["", "  ", "...", "\u{202e}"] {
            assert_eq!(safe_name(empty), "download");
        }
    }

    #[test]
    fn long_names_keep_the_extension_and_whole_characters() {
        let name = safe_name(&format!("{}.pdf", "ã".repeat(300)));
        assert!(name.len() <= MAX_NAME_BYTES);
        assert!(name.ends_with("ã.pdf"));
        assert!(safe_name(&".x".repeat(400)).len() <= MAX_NAME_BYTES);
    }

    #[test]
    fn a_taken_name_gets_a_number_before_the_extension() {
        let dir = Path::new("/d");
        let used =
            |list: &'static [&'static str]| move |p: &Path| list.iter().any(|u| p == dir.join(u));
        assert_eq!(free_path(dir, "a.pdf", used(&[])), dir.join("a.pdf"));
        assert_eq!(
            free_path(dir, "a.pdf", used(&["a.pdf", "a (1).pdf"])),
            dir.join("a (2).pdf")
        );
        assert_eq!(
            free_path(dir, "a.tar.gz", used(&["a.tar.gz"])),
            dir.join("a (1).tar.gz")
        );
        assert_eq!(
            free_path(dir, "LEIA", used(&["LEIA"])),
            dir.join("LEIA (1)")
        );
    }

    #[test]
    fn progress_ignores_downloads_of_unknown_size() {
        assert_eq!(overall(&[]), None);
        assert_eq!(overall(&[(5, None)]), None);
        assert_eq!(overall(&[(5, None), (50, Some(200))]), Some(0.25));
        assert_eq!(overall(&[(300, Some(200)), (0, Some(200))]), Some(0.5));
    }
    #[test]
    fn download_folder_falls_back_when_configured_is_missing_or_unusable() {
        let dir = std::env::temp_dir().join(format!("lume-dl-dir-{}", uuid::Uuid::new_v4()));
        let good = dir.join("chosen");
        let fallback = dir.join("Downloads");
        assert_eq!(
            resolve_download_folder(good.to_str().unwrap(), Some(fallback.clone()), |p| p
                == good),
            Some(good.clone())
        );
        assert_eq!(
            resolve_download_folder(
                dir.join("gone").to_str().unwrap(),
                Some(fallback.clone()),
                |p| p == good
            ),
            Some(fallback.clone())
        );
        assert_eq!(
            resolve_download_folder("", Some(fallback.clone()), |_| false),
            Some(fallback.clone())
        );
        assert_eq!(
            resolve_download_folder("relative/path", Some(fallback.clone()), |_| true),
            Some(fallback)
        );
    }

    #[test]
    fn panel_path_is_stripped_and_never_overwrites_a_renamed_file() {
        let dir = std::env::temp_dir().join(format!("lume-dl-path-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let raw = dir.join("a.pdf");
        assert_eq!(sanitize_panel_path(&raw), Some(raw.clone()));
        let bad = dir.join(".hidden");
        assert_eq!(sanitize_panel_path(&bad), Some(dir.join("hidden")));
        std::fs::write(dir.join("hidden"), b"x").unwrap();
        assert_eq!(sanitize_panel_path(&bad), Some(dir.join("hidden (1)")));
        let _ = std::fs::remove_dir_all(dir);
    }
}
