//! Downloads. wry can start one but not report progress or cancel it, so its
//! two "became a download" methods are replaced and Lume drives `WKDownload`.
//!
//! A download first waits for its window to say who asked for it (`claim`),
//! then for WebKit to ask where the file goes. Only then is it decided.

#[cfg(target_os = "macos")]
use std::cell::{Cell, RefCell};
#[cfg(unix)]
use std::ffi::CString;
use std::path::{Path, PathBuf};
#[cfg(target_os = "macos")]
use std::ptr::null_mut;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

#[cfg(target_os = "macos")]
use block2::{DynBlock, RcBlock};
#[cfg(target_os = "macos")]
use objc2::rc::Retained;
#[cfg(target_os = "macos")]
use objc2::runtime::{AnyClass, AnyObject, Imp, NSObject, NSObjectProtocol, ProtocolObject, Sel};
#[cfg(target_os = "macos")]
use objc2::{MainThreadMarker, MainThreadOnly, Message, define_class, msg_send, sel};
#[cfg(target_os = "macos")]
use objc2_app_kit::{NSModalResponseOK, NSSavePanel, NSWindow, NSWorkspace};
#[cfg(target_os = "macos")]
use objc2_foundation::{
    NSArray, NSData, NSError, NSFileManager, NSProgressReporting, NSRunLoop, NSString, NSTimer,
    NSURL, NSURLResponse,
};
#[cfg(target_os = "macos")]
use objc2_web_kit::{WKDownload, WKDownloadDelegate, WKWebView};

use super::audit::{AuditRecord, AuditStream, Phase};
use super::bridge::{AuditDecision, BridgeError, ConversationHub, ConversationId, now_epoch_ms};
#[cfg(target_os = "macos")]
use super::bridge::{DownloadAsk, next_audit_call_id};
use super::tabs::TabId;
#[cfg(target_os = "macos")]
use crate::i18n::tr;

pub const MENU_PREFIX: &str = "lume-dl-";
/// A page can start downloads by itself; more than this at once are refused.
pub(crate) const MAX_RUNNING: usize = 10;
/// File systems allow 255 bytes; leaves room for " (12)".
const MAX_NAME_BYTES: usize = 200;
pub(crate) const MENU_ROWS: usize = 10;

#[cfg(target_os = "macos")]
type Answer = RcBlock<dyn Fn(*mut NSURL)>;

/// Who a download belongs to.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Origin {
    pub private: bool,
    pub agent: bool,
}

/// The conversation that caused an agent download, snapshotted at claim.
#[derive(Clone)]
pub struct AgentDownload {
    pub hub: ConversationHub,
    /// None: no live conversation (external agent, ended, no panel, wrong window).
    pub conversation: Option<ConversationId>,
    pub stops: u64,
    pub tab: TabId,
    pub title: String,
    pub agent: String,
}

/// WebKit's pending decision for one file, fixed when its response arrived.
#[cfg(target_os = "macos")]
struct Offer {
    name: String,
    host: String,
    answer: Answer,
}

/// Audit metadata kept on the main thread while the gate waits elsewhere.
#[derive(Clone)]
pub(crate) struct AuditInfo {
    pub(crate) hub: ConversationHub,
    pub(crate) tab: TabId,
    pub(crate) title: String,
    pub(crate) host: String,
    pub(crate) file_name: String,
    pub(crate) agent: String,
    pub(crate) call_id: u64,
}

#[cfg(target_os = "macos")]
struct Pending {
    ask_id: u64,
    conversation: ConversationId,
    stops: u64,
    pause_epoch: u64,
    info: AuditInfo,
}

pub(crate) type AskResult = Result<AuditDecision, (BridgeError, AuditDecision)>;
static NEXT_ASK: AtomicU64 = AtomicU64::new(1);
static RESULTS: Mutex<Vec<(u64, AskResult)>> = Mutex::new(Vec::new());

pub(crate) fn next_ask_id() -> u64 {
    NEXT_ASK.fetch_add(1, Ordering::Relaxed)
}

pub(crate) fn push_ask_result(ask_id: u64, result: AskResult) {
    RESULTS.lock().unwrap().push((ask_id, result));
}

pub(crate) fn take_ask_results() -> Vec<(u64, AskResult)> {
    let mut guard = RESULTS.lock().unwrap();
    std::mem::take(&mut *guard)
}

/// Pure initial classification for a download offer (shared by macOS and Windows).
#[derive(Debug)]
pub(crate) enum DownloadStartDecision {
    /// Unclear origin or user download over `MAX_RUNNING`: cancel silently.
    RefuseSilent,
    /// User-initiated download within running limit: proceed to save.
    AcceptUser,
    /// Agent download refused before showing a card (closed tab or no live
    /// conversation): cancel and audit refusal.
    RefuseAgent {
        decision: AuditDecision,
        error: BridgeError,
    },
    /// Agent download with a live conversation: ask the user off-lock.
    AskAgent { conversation: ConversationId },
}

/// Pure start-of-download decision shared by macOS and Windows.
pub(crate) fn decide_download_start(
    origin: Option<Origin>,
    tab_alive: bool,
    running: usize,
    agent: Option<&AgentDownload>,
) -> DownloadStartDecision {
    let Some(origin) = origin else {
        return DownloadStartDecision::RefuseSilent;
    };
    if !origin.agent {
        return if running >= MAX_RUNNING {
            DownloadStartDecision::RefuseSilent
        } else {
            DownloadStartDecision::AcceptUser
        };
    }
    let Some(ctx) = agent else {
        return DownloadStartDecision::RefuseSilent;
    };
    if !tab_alive {
        return DownloadStartDecision::RefuseAgent {
            decision: AuditDecision::Cancelled,
            error: BridgeError::user_cancelled(),
        };
    }
    match ctx.conversation {
        Some(conversation) => DownloadStartDecision::AskAgent { conversation },
        None => DownloadStartDecision::RefuseAgent {
            decision: AuditDecision::Refused,
            error: BridgeError::approval_unavailable(),
        },
    }
}

/// Pure post-approval decision for an agent download (shared by macOS and Windows).
#[derive(Debug)]
pub(crate) enum AgentFinishDecision {
    Allow(AuditDecision),
    Refuse {
        decision: AuditDecision,
        error: BridgeError,
    },
}

/// Re-check every gate after `gate_wait_download` finishes, in the exact
/// macOS order: Stop, summary read-only, read-only, pause/takeover, running
/// download limit, and tab-still-open.
pub(crate) fn decide_agent_download_finish(
    gate_result: AskResult,
    hub: &ConversationHub,
    conversation: ConversationId,
    expected_stops: u64,
    expected_pause_epoch: u64,
    running: usize,
    tab_alive: bool,
) -> AgentFinishDecision {
    let decision = match gate_result {
        Ok(decision) => decision,
        Err((error, decision)) => {
            return AgentFinishDecision::Refuse { decision, error };
        }
    };
    if hub.stops(conversation) != Some(expected_stops) {
        return AgentFinishDecision::Refuse {
            decision: AuditDecision::Cancelled,
            error: BridgeError::user_cancelled(),
        };
    }
    if hub.is_summary_turn(conversation) {
        return AgentFinishDecision::Refuse {
            decision: AuditDecision::Refused,
            error: BridgeError::summary_read_only(),
        };
    }
    if hub.is_read_only(conversation) {
        return AgentFinishDecision::Refuse {
            decision: AuditDecision::Refused,
            error: BridgeError::read_only(),
        };
    }
    if hub.is_paused(conversation) || hub.pause_epoch(conversation) != expected_pause_epoch {
        return AgentFinishDecision::Refuse {
            decision: AuditDecision::Cancelled,
            error: BridgeError::user_took_over(),
        };
    }
    if running >= MAX_RUNNING {
        return AgentFinishDecision::Refuse {
            decision: AuditDecision::Refused,
            error: BridgeError::new("download_limit", "too many downloads are running"),
        };
    }
    if !tab_alive {
        return AgentFinishDecision::Refuse {
            decision: AuditDecision::Cancelled,
            error: BridgeError::user_cancelled(),
        };
    }
    AgentFinishDecision::Allow(decision)
}

#[cfg(target_os = "macos")]
#[derive(Debug, Clone, Copy, PartialEq)]
enum State {
    Waiting,
    Running,
    Done,
    Failed,
    Cancelled,
}

#[cfg(target_os = "macos")]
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

#[cfg(target_os = "macos")]
struct Entry {
    /// Library row, or negative when there is none (private window).
    id: i64,
    download: Retained<WKDownload>,
    /// None once the download ended, so a closed tab can go away.
    webview: Option<Retained<WKWebView>>,
    origin: Option<Origin>,
    /// Approval context for an agent download, taken when the ask starts.
    agent: Option<AgentDownload>,
    pending: Option<Pending>,
    offer: Option<Offer>,
    /// Empty until the file has a place.
    path: PathBuf,
    state: State,
}

#[cfg(target_os = "macos")]
impl Entry {
    fn private(&self) -> bool {
        self.origin.is_some_and(|o| o.private)
    }
    /// Shown in the toolbar and menu of that kind of window.
    fn listed(&self, private: bool) -> bool {
        self.private() == private && !self.path.as_os_str().is_empty()
    }
    fn in_window(&self) -> bool {
        self.webview.as_ref().is_some_and(|w| w.window().is_some())
    }
}

#[cfg(target_os = "macos")]
impl Drop for Entry {
    fn drop(&mut self) {
        // WebKit throws if a question is dropped without an answer.
        if let Some(offer) = self.offer.take() {
            offer.answer.call((null_mut(),));
        }
    }
}

#[cfg(target_os = "macos")]
thread_local! {
    static LIST: RefCell<Vec<Entry>> = const { RefCell::new(Vec::new()) };
    static DELEGATE: RefCell<Option<Retained<Delegate>>> = const { RefCell::new(None) };
    static TIMER: RefCell<Option<Retained<NSTimer>>> = const { RefCell::new(None) };
    static NEXT_PRIVATE: Cell<i64> = const { Cell::new(-1) };
}

#[cfg(target_os = "macos")]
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
            response: &NSURLResponse,
            name: &NSString,
            answer: &DynBlock<dyn Fn(*mut NSURL)>,
        ) {
            let host = response
                .URL()
                .and_then(|u| u.absoluteString())
                .map(|s| super::bridge::card_host(&s.to_string()))
                .unwrap_or_default();
            let mut offer = Some(Offer {
                name: safe_name(&name.to_string()),
                host,
                answer: answer.copy(),
            });
            let accepted = with_entry(download, |e| {
                if e.state == State::Waiting && e.offer.is_none() {
                    e.offer = offer.take();
                    true
                } else {
                    false
                }
            })
            .unwrap_or(false);
            if !accepted && let Some(offer) = offer {
                offer.answer.call((null_mut(),));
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

#[cfg(target_os = "macos")]
fn with_entry<T>(download: &WKDownload, f: impl FnOnce(&mut Entry) -> T) -> Option<T> {
    LIST.with_borrow_mut(|list| {
        list.iter_mut()
            .find(|e| std::ptr::eq(&*e.download, download))
            .map(f)
    })
}

/// Take over the downloads of wry's navigation delegate. The page must be
/// built with a download handler, or wry cancels instead of downloading.
#[cfg(target_os = "macos")]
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

#[cfg(target_os = "macos")]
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
            webview: Some(webview.retain()),
            origin: None,
            agent: None,
            pending: None,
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
#[cfg(target_os = "macos")]
pub fn unclaimed() -> Vec<Retained<WKWebView>> {
    LIST.with_borrow(|list| {
        list.iter()
            .filter(|e| e.origin.is_none())
            .filter_map(|e| e.webview.clone())
            .collect()
    })
}

/// `opener` is the page with the link when `webview` is a blank tab about to
/// close: questions show there.
#[cfg(target_os = "macos")]
pub fn claim(
    webview: &WKWebView,
    origin: Origin,
    agent: Option<AgentDownload>,
    opener: Option<Retained<WKWebView>>,
) {
    LIST.with_borrow_mut(|list| {
        for e in list.iter_mut() {
            if e.origin.is_none()
                && e.webview
                    .as_deref()
                    .is_some_and(|w| std::ptr::eq(w, webview))
            {
                e.origin = Some(origin);
                e.agent = agent.clone();
                if opener.is_some() {
                    e.webview = opener.clone();
                }
            }
        }
    });
}

#[cfg(target_os = "macos")]
fn discard(entries: Vec<Entry>) {
    for e in entries {
        if e.offer.is_none() && e.state == State::Waiting {
            unsafe { e.download.cancel(None) };
        }
        drop(e);
    }
}

fn audit_record(
    info: &AuditInfo,
    phase: Phase,
    decision: AuditDecision,
    outcome: &str,
    error_code: &str,
) -> AuditRecord {
    AuditRecord {
        time_ms: now_epoch_ms(),
        call_id: info.call_id,
        phase,
        agent: info.agent.clone(),
        session_kind: "launched".into(),
        tab_id: info.tab.0,
        tab_title: info.title.clone(),
        host: info.host.clone(),
        action: "download".into(),
        target: info.file_name.clone(),
        decision: decision.as_str().into(),
        outcome: outcome.into(),
        error_code: error_code.into(),
    }
}

pub(crate) fn audit_start(info: &AuditInfo, decision: AuditDecision) -> bool {
    let record = audit_record(info, Phase::Start, decision, "", "");
    info.hub.audit_append_to(AuditStream::Changing, &record)
}

pub(crate) fn audit_allowed_end(info: &AuditInfo, decision: AuditDecision, ok: bool) {
    let (outcome, error) = if ok {
        ("ok", "")
    } else {
        ("failed", "download_failed")
    };
    let record = audit_record(info, Phase::End, decision, outcome, error);
    info.hub.audit_append_to(AuditStream::Changing, &record);
}

pub(crate) fn audit_refusal(
    info: &AuditInfo,
    decision: AuditDecision,
    error: Option<&BridgeError>,
) {
    let stream = if decision == AuditDecision::Denied {
        AuditStream::Changing
    } else {
        AuditStream::Other
    };
    let code = error.map_or("", |e| e.code.as_str());
    let record = audit_record(info, Phase::End, decision, "failed", code);
    info.hub.audit_append_to(stream, &record);
}

#[cfg(target_os = "macos")]
fn running_count() -> usize {
    LIST.with_borrow(|list| list.iter().filter(|e| e.state == State::Running).count())
}

/// Answer every download that is ready and apply finished approval answers.
/// Called from the window's poll; never blocks on the main thread.
#[cfg(target_os = "macos")]
pub fn decide_ready() {
    let results = take_ask_results();
    let mut finished_asks = Vec::new();
    if !results.is_empty() {
        LIST.with_borrow_mut(|list| {
            for (ask_id, result) in results {
                let Some(i) = list
                    .iter()
                    .position(|e| e.pending.as_ref().is_some_and(|p| p.ask_id == ask_id))
                else {
                    continue;
                };
                let pending = list[i].pending.take().expect("pending checked");
                let origin = list[i].origin.expect("claimed download");
                let download = list[i].download.clone();
                finished_asks.push((download, pending, result, origin));
            }
        });
    }

    let mut spawned = Vec::new();
    let mut ready_user = Vec::new();
    let mut immediate_audit = Vec::new();
    let mut drop_entries = Vec::new();

    for (download, pending, result, origin) in finished_asks {
        let info = pending.info;
        let tab_alive = LIST.with_borrow(|list| {
            list.iter().any(|e| {
                std::ptr::eq(&*e.download, &*download) && e.state == State::Waiting && e.in_window()
            })
        });
        let decision = match decide_agent_download_finish(
            result,
            &info.hub,
            pending.conversation,
            pending.stops,
            pending.pause_epoch,
            running_count(),
            tab_alive,
        ) {
            AgentFinishDecision::Allow(decision) => decision,
            AgentFinishDecision::Refuse { decision, error } => {
                let mut removed = Vec::new();
                LIST.with_borrow_mut(|list| {
                    if let Some(i) = list
                        .iter()
                        .position(|e| std::ptr::eq(&*e.download, &*download))
                    {
                        removed.push(list.remove(i));
                    }
                });
                discard(removed);
                audit_refusal(&info, decision, Some(&error));
                continue;
            }
        };
        if !audit_start(&info, decision) {
            let mut removed = Vec::new();
            LIST.with_borrow_mut(|list| {
                if let Some(i) = list
                    .iter()
                    .position(|e| std::ptr::eq(&*e.download, &*download))
                {
                    removed.push(list.remove(i));
                }
            });
            discard(removed);
            continue;
        }
        let taken = LIST.with_borrow_mut(|list| {
            let i = list
                .iter()
                .position(|e| std::ptr::eq(&*e.download, &*download))?;
            if list[i].state != State::Waiting {
                return None;
            }
            let offer = list[i].offer.take()?;
            list[i].state = State::Running;
            Some(offer)
        });
        let Some(offer) = taken else {
            audit_allowed_end(&info, decision, false);
            continue;
        };
        let ok = accept(&download, offer, origin);
        audit_allowed_end(&info, decision, ok);
    }

    LIST.with_borrow_mut(|list| {
        let mut running = list.iter().filter(|e| e.state == State::Running).count();
        let mut i = 0;
        while i < list.len() {
            let orphan = list[i].origin.is_none() && !list[i].in_window();
            if list[i].state == State::Waiting && orphan {
                let entry = list.remove(i);
                drop_entries.push(entry);
                continue;
            }
            let Some(origin) = list[i].origin else {
                i += 1;
                continue;
            };
            if list[i].state != State::Waiting {
                i += 1;
                continue;
            }
            if origin.agent {
                let alive = list[i].in_window();
                if list[i].pending.is_none() && !alive && list[i].offer.is_none() {
                    let entry = list.remove(i);
                    drop_entries.push(entry);
                    continue;
                }
                if list[i].pending.is_none() && list[i].offer.is_some() {
                    let decision =
                        decide_download_start(Some(origin), alive, running, list[i].agent.as_ref());
                    let ctx = list[i].agent.take();
                    let (host, file_name) = {
                        let offer = list[i].offer.as_ref().expect("offer checked");
                        (offer.host.clone(), offer.name.clone())
                    };
                    match (decision, ctx) {
                        (DownloadStartDecision::AskAgent { conversation }, Some(ctx)) => {
                            let info = AuditInfo {
                                hub: ctx.hub.clone(),
                                tab: ctx.tab,
                                title: ctx.title.clone(),
                                host: host.clone(),
                                file_name: file_name.clone(),
                                agent: ctx.agent.clone(),
                                call_id: next_audit_call_id(),
                            };
                            let ask_id = next_ask_id();
                            let pause_epoch = ctx.hub.pause_epoch(conversation);
                            let ask = DownloadAsk {
                                conversation,
                                stops: ctx.stops,
                                tab: ctx.tab,
                                title: ctx.title.clone(),
                                host,
                                file_name,
                            };
                            list[i].pending = Some(Pending {
                                ask_id,
                                conversation,
                                stops: ctx.stops,
                                pause_epoch,
                                info,
                            });
                            spawned.push((ask_id, ctx.hub.clone(), ask));
                        }
                        (DownloadStartDecision::RefuseAgent { decision, error }, Some(ctx)) => {
                            let info = AuditInfo {
                                hub: ctx.hub.clone(),
                                tab: ctx.tab,
                                title: ctx.title.clone(),
                                host,
                                file_name,
                                agent: ctx.agent.clone(),
                                call_id: next_audit_call_id(),
                            };
                            immediate_audit.push((info, decision, Some(error)));
                            let entry = list.remove(i);
                            drop_entries.push(entry);
                            continue;
                        }
                        _ => {
                            let entry = list.remove(i);
                            drop_entries.push(entry);
                            continue;
                        }
                    }
                }
            } else if list[i].offer.is_some() {
                match decide_download_start(Some(origin), true, running, None) {
                    DownloadStartDecision::AcceptUser => {
                        running += 1;
                        list[i].state = State::Running;
                        let offer = list[i].offer.take().expect("offer checked");
                        ready_user.push((list[i].download.clone(), offer, origin));
                    }
                    _ => {
                        let entry = list.remove(i);
                        drop_entries.push(entry);
                        continue;
                    }
                }
            }
            i += 1;
        }
    });

    for (ask_id, hub, ask) in spawned {
        std::thread::spawn(move || {
            let result = hub.gate_wait_download(&ask);
            push_ask_result(ask_id, result);
            super::window::wake_loop();
        });
    }
    for (download, offer, origin) in ready_user {
        let _ = accept(&download, offer, origin);
    }
    for (info, decision, err) in immediate_audit {
        audit_refusal(&info, decision, err.as_ref());
    }
    discard(drop_entries);
}

#[cfg(target_os = "macos")]
fn accept(download: &WKDownload, offer: Offer, origin: Origin) -> bool {
    if super::window::settings_snapshot().ask_where_to_save
        && let Some(window) = with_entry(download, |e| e.webview.clone())
            .flatten()
            .and_then(|wv| wv.window())
    {
        return show_save_panel(download, &window, offer, origin);
    }
    match place_in_folder(&offer.name) {
        Some(path) => {
            finish_accept(download, path, &offer.answer, origin);
            true
        }
        None => {
            end(download, State::Failed);
            offer.answer.call((null_mut(),));
            false
        }
    }
}

#[cfg(target_os = "macos")]
fn place_in_folder(suggested: &str) -> Option<PathBuf> {
    let taken = LIST.with_borrow(|list| list.iter().map(|e| e.path.clone()).collect::<Vec<_>>());
    folder().and_then(|dir| {
        std::fs::create_dir_all(&dir).ok()?;
        Some(free_path(&dir, &safe_name(suggested), |p| {
            taken.iter().any(|t| t == p) || p.symlink_metadata().is_ok()
        }))
    })
}

#[cfg(target_os = "macos")]
fn finish_accept(download: &WKDownload, path: PathBuf, answer: &Answer, origin: Origin) {
    let name = path
        .file_name()
        .map_or_else(|| "download".into(), |n| n.to_string_lossy().into_owned());
    let mut id = 0;
    if !origin.private {
        let url = unsafe { download.originalRequest() }
            .and_then(|r| r.URL())
            .and_then(|u| u.absoluteString())
            .map_or_else(String::new, |s| s.to_string());
        // A `data:` address is the whole file.
        let url: String = url.chars().take(2048).collect();
        let at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64);
        id = super::library::shared().add_download(&name, &url, &path.to_string_lossy(), at);
    }
    // Also when the library cannot store it: the menu needs its own id.
    if id <= 0 {
        id = NEXT_PRIVATE.replace(NEXT_PRIVATE.get() - 1);
    }
    with_entry(download, |e| {
        e.id = id;
        e.path = path.clone();
    });
    let url =
        NSURL::fileURLWithPath_isDirectory(&NSString::from_str(&path.to_string_lossy()), false);
    answer.call((Retained::as_ptr(&url).cast_mut(),));
}

#[cfg(target_os = "macos")]
fn show_save_panel(download: &WKDownload, window: &NSWindow, offer: Offer, origin: Origin) -> bool {
    let panel = NSSavePanel::savePanel(MainThreadMarker::from(window));
    panel.setNameFieldStringValue(&NSString::from_str(&safe_name(&offer.name)));
    if let Some(dir) = folder() {
        let dir_url =
            NSURL::fileURLWithPath_isDirectory(&NSString::from_str(&dir.to_string_lossy()), true);
        panel.setDirectoryURL(Some(&dir_url));
    }
    // The entry keeps the question: if it goes away while the panel is open
    // (window closed, Lume quits), WebKit still gets its answer.
    with_entry(download, |e| e.offer = Some(offer));
    let download = download.retain();
    let panel_keep = panel.clone();
    let handler = RcBlock::new(move |response: objc2_app_kit::NSModalResponse| {
        let Some(offer) = with_entry(&download, |e| e.offer.take()).flatten() else {
            return;
        };
        if response == NSModalResponseOK
            && let Some(url) = panel_keep.URL()
            && let Some(path) = url.path().map(|p| PathBuf::from(p.to_string()))
            && let Some(path) = sanitize_panel_path(&path)
            && make_room(&path)
        {
            finish_accept(&download, path, &offer.answer, origin);
            return;
        }
        end(&download, State::Cancelled);
        offer.answer.call((null_mut(),));
    });
    panel.beginSheetModalForWindow_completionHandler(window, &handler);
    true
}

/// WebKit refuses to write over a file. The user already agreed to replace
/// this one; the Trash keeps it in case the download fails.
#[cfg(target_os = "macos")]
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

pub(crate) fn sanitize_panel_path(path: &Path) -> Option<PathBuf> {
    let parent = path.parent()?;
    let raw = path.file_name()?.to_string_lossy();
    #[cfg(windows)]
    let safe = safe_windows_name(&raw);
    #[cfg(not(windows))]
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
#[cfg(target_os = "macos")]
fn progress(download: &WKDownload) -> (i64, Option<i64>) {
    let p = download.progress();
    (
        p.completedUnitCount().max(0),
        Some(p.totalUnitCount()).filter(|t| *t > 0),
    )
}

/// The first end counts: a cancelled download may still report a failure.
#[cfg(target_os = "macos")]
fn end(download: &WKDownload, state: State) {
    let ended = with_entry(download, |e| {
        if e.state != State::Running {
            return None;
        }
        // Never got a place: nothing to list.
        if e.path.as_os_str().is_empty() {
            e.state = State::Waiting;
            return None;
        }
        e.state = state;
        Some((e.id, e.path.clone(), e.webview.take()))
    });
    let Some(Some((id, path, page))) = ended else {
        // Failed before it was accepted.
        let removed = LIST.with_borrow_mut(|list| {
            let at = list
                .iter()
                .position(|e| std::ptr::eq(&*e.download, download) && e.state == State::Waiting);
            at.map(|i| list.remove(i))
        });
        drop(removed);
        return;
    };
    // Outside the borrow: the last use of a closed page destroys it.
    drop(page);
    drop(LIST.with_borrow_mut(forget_old));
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

/// Ended downloads the menu no longer has room for.
#[cfg(target_os = "macos")]
fn forget_old(list: &mut Vec<Entry>) -> Vec<Entry> {
    let mut old = Vec::new();
    for private in [false, true] {
        let ended = |e: &Entry| e.listed(private) && e.state != State::Running;
        let extra = list.iter().filter(|e| ended(e)).count();
        let mut extra = extra.saturating_sub(MENU_ROWS);
        old.extend(list.extract_if(.., |e| {
            let out = extra > 0 && ended(e);
            extra -= usize::from(out);
            out
        }));
    }
    old
}

#[cfg(target_os = "macos")]
pub fn cancel_download(id: i64) {
    cancel(id);
}

#[cfg(target_os = "macos")]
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
#[cfg(target_os = "macos")]
pub fn forget_private() {
    let running = LIST.with_borrow(|list| {
        list.iter()
            .filter(|e| e.listed(true) && e.state == State::Running)
            .map(|e| e.id)
            .collect::<Vec<_>>()
    });
    for id in running {
        cancel(id);
    }
    let gone =
        LIST.with_borrow_mut(|list| list.extract_if(.., |e| e.private()).collect::<Vec<_>>());
    drop(gone);
}

/// Lume is quitting: leave no half files.
#[cfg(target_os = "macos")]
pub fn shutdown() {
    let ids = LIST.with_borrow(|list| {
        list.iter()
            .filter(|e| e.id != 0)
            .map(|e| e.id)
            .collect::<Vec<_>>()
    });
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

#[cfg(target_os = "macos")]
pub fn summary(private: bool) -> Summary {
    let (any, running) = LIST.with_borrow(|list| {
        let mine = || list.iter().filter(|e| e.listed(private));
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
pub(crate) fn overall(sizes: &[(i64, Option<i64>)]) -> Option<f64> {
    let known = sizes
        .iter()
        .filter_map(|(got, total)| Some((*got, (*total)?)));
    let (got, total) = known.fold((0, 0), |(a, b), (got, total)| {
        (a + got.min(total), b + total)
    });
    (total > 0).then(|| (got as f64 / total as f64 * 100.0).floor() / 100.0)
}

/// Live state and bytes of a download owned by this run, by library id.
#[cfg(target_os = "macos")]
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
#[cfg(target_os = "macos")]
pub fn show_menu(toolbar: Retained<WKWebView>, rect: [f64; 4], side: bool, private: bool) {
    // The menu runs its own event loop, so it opens after this event ends.
    let show = RcBlock::new(move || {
        let menu = muda::Menu::new();
        let rows = LIST.with_borrow(|list| {
            list.iter()
                .rev()
                .filter(|e| e.listed(private))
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
#[cfg(target_os = "macos")]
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

#[cfg(target_os = "macos")]
pub fn open_path(path: &Path) {
    open(path);
}

#[cfg(target_os = "macos")]
fn open(path: &Path) {
    let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
    NSWorkspace::sharedWorkspace().openURL(&url);
}

#[cfg(target_os = "macos")]
pub fn reveal_path(path: &Path) {
    reveal(path);
}

#[cfg(target_os = "macos")]
fn reveal(path: &Path) {
    let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
    NSWorkspace::sharedWorkspace()
        .activateFileViewerSelectingURLs(&NSArray::from_retained_slice(&[url]));
}

/// WebKit reports progress to nobody, so wake the main loop while one runs.
#[cfg(target_os = "macos")]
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
#[cfg(target_os = "macos")]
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

#[cfg(windows)]
pub use super::windows::downloads::{
    cancel_download, decide_ready, forget_private, install, live, menu_action, show_menu, shutdown,
    summary,
};
#[cfg(windows)]
pub use super::windows::{open_path, reveal_path};

#[cfg(any(windows, test))]
fn is_windows_reserved_device(stem: &str) -> bool {
    let base = stem.trim_end_matches(' ');
    let upper = base.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

/// Windows-safe download filename: strips path separators, NTFS `:` streams,
/// illegal Windows characters (`<>:"/\|?*`), control/invisible bidi chars,
/// leading dots, trailing dots/spaces, and reserved DOS device names
/// (`CON`, `PRN`, `AUX`, `NUL`, `COM1`..`COM9`, `LPT1`..`LPT9`).
#[cfg(any(windows, test))]
pub(crate) fn safe_windows_name(suggested: &str) -> String {
    let clean: String = suggested
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | ':' | '<' | '>' | '"' | '|' | '?' | '*') {
                '_'
            } else {
                c
            }
        })
        .filter(|c| !c.is_control() && !super::driver::safety::is_invisible_format_char(*c))
        .collect();
    let mut trimmed = clean.as_str();
    loop {
        let next = trimmed
            .trim()
            .trim_start_matches('.')
            .trim_end_matches(['.', ' '])
            .trim();
        if next.len() == trimmed.len() {
            trimmed = next;
            break;
        }
        trimmed = next;
    }
    if trimmed.is_empty() {
        return "download".into();
    }
    let first_part = trimmed.split('.').next().unwrap_or(trimmed);
    let prefixed = if is_windows_reserved_device(first_part) {
        format!("_{trimmed}")
    } else {
        trimmed.to_owned()
    };
    let (stem, ext) = split_ext(&prefixed);
    let mut keep = MAX_NAME_BYTES.saturating_sub(ext.len()).min(stem.len());
    while !stem.is_char_boundary(keep) {
        keep -= 1;
    }
    let mut out = format!("{}{ext}", &stem[..keep]);
    while out.ends_with(['.', ' ']) {
        out.pop();
    }
    if out.is_empty() {
        "download".into()
    } else {
        out
    }
}

/// The site picks the name, so it may not pick a folder, a hidden file or
/// text that reads in another direction ("exe.pdf" for "fdp.exe").
#[cfg(any(target_os = "macos", test))]
pub(crate) fn safe_name(suggested: &str) -> String {
    let clean: String = suggested
        .chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | ':') {
                '_'
            } else {
                c
            }
        })
        .filter(|c| !c.is_control() && !super::driver::safety::is_invisible_format_char(*c))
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

pub(crate) fn free_path(dir: &Path, name: &str, taken: impl Fn(&Path) -> bool) -> PathBuf {
    let (stem, ext) = split_ext(name);
    let mut path = dir.join(name);
    let mut n = 1;
    while taken(&path) {
        path = dir.join(format!("{stem} ({n}){ext}"));
        n += 1;
    }
    path
}

pub(crate) fn shorten(name: &str) -> String {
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
    fn windows_names_block_reserved_devices_trailing_dots_spaces_and_streams() {
        assert_eq!(safe_windows_name("CON"), "_CON");
        assert_eq!(safe_windows_name("con.txt"), "_con.txt");
        assert_eq!(safe_windows_name("PRN.pdf"), "_PRN.pdf");
        assert_eq!(safe_windows_name("Aux"), "_Aux");
        assert_eq!(safe_windows_name("nul.tar.gz"), "_nul.tar.gz");
        assert_eq!(safe_windows_name("COM1"), "_COM1");
        assert_eq!(safe_windows_name("com9.exe"), "_com9.exe");
        assert_eq!(safe_windows_name("LPT1.doc"), "_LPT1.doc");
        assert_eq!(safe_windows_name("lpt9 .txt"), "_lpt9 .txt");
        assert_eq!(safe_windows_name("console.txt"), "console.txt");
        assert_eq!(safe_windows_name("report.pdf..."), "report.pdf");
        assert_eq!(safe_windows_name("report.pdf   "), "report.pdf");
        assert_eq!(safe_windows_name("report. . . "), "report");
        assert_eq!(safe_windows_name("doc.txt:evil.exe"), "doc.txt_evil.exe");
        assert_eq!(safe_windows_name("doc.pdf::$DATA"), "doc.pdf__$DATA");
        assert_eq!(safe_windows_name("a<b>c\"d|e?f*g.txt"), "a_b_c_d_e_f_g.txt");
        assert_eq!(safe_windows_name("..\\..\\evil.exe"), "_.._evil.exe");
        assert_eq!(safe_windows_name("nota\u{202e}fdp.exe"), "notafdp.exe");
        for empty in ["", "  ", "...", " . . ", "\u{202e}"] {
            assert_eq!(safe_windows_name(empty), "download");
        }
        let long = safe_windows_name(&format!("{}.pdf", "ã".repeat(300)));
        assert!(long.len() <= MAX_NAME_BYTES);
        assert!(long.ends_with(".pdf"));
        assert!(!long.ends_with(['.', ' ']));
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

    #[test]
    fn download_audit_records_name_host_decision_and_no_address() {
        let dir = std::env::temp_dir().join(format!("lume-dl-audit-{}", uuid::Uuid::new_v4()));
        let log = std::sync::Arc::new(
            crate::browser::audit::AuditLog::open(dir.join("audit.jsonl")).unwrap(),
        );
        let hub = ConversationHub::default();
        hub.set_audit_log(Some(log.clone()));
        let name = safe_name("../../a.pdf");
        let info = AuditInfo {
            hub: hub.clone(),
            tab: TabId(9),
            title: "Shop".into(),
            host: "https://files.example/private/path?token=SECRET".into(),
            file_name: name.clone(),
            agent: "Claude".into(),
            call_id: crate::browser::bridge::next_audit_call_id(),
        };
        assert!(audit_start(&info, AuditDecision::AllowedOnce));
        audit_allowed_end(&info, AuditDecision::AllowedOnce, true);
        let denied = AuditInfo {
            call_id: crate::browser::bridge::next_audit_call_id(),
            ..info.clone()
        };
        audit_refusal(
            &denied,
            AuditDecision::Denied,
            Some(&BridgeError::new("user_did_not_allow", "no")),
        );
        let refused = AuditInfo {
            call_id: crate::browser::bridge::next_audit_call_id(),
            ..info.clone()
        };
        audit_refusal(
            &refused,
            AuditDecision::Refused,
            Some(&BridgeError::new("read_only", "read-only")),
        );

        let parse = |path: &std::path::Path| -> Vec<AuditRecord> {
            std::fs::read_to_string(path)
                .unwrap()
                .lines()
                .map(|l| serde_json::from_str::<AuditRecord>(l).unwrap())
                .collect()
        };
        for path in [log.path(), log.reads_path()] {
            let raw = std::fs::read_to_string(path).unwrap();
            assert!(!raw.contains("SECRET"), "full address leaked: {raw}");
            assert!(!raw.contains("token"), "query leaked: {raw}");
            assert!(!raw.contains("https://"), "address leaked: {raw}");
            assert!(!raw.contains("/private"), "path leaked: {raw}");
        }
        let changing = parse(log.path());
        assert_eq!(changing.len(), 3);
        assert_eq!(changing[0].phase, Phase::Start);
        assert_eq!(changing[1].phase, Phase::End);
        for record in &changing {
            assert_eq!(record.action, "download");
            assert_eq!(record.target, name);
            assert_eq!(record.host, "files.example");
            assert_eq!(record.agent, "Claude");
        }
        assert_eq!(changing[0].decision, "allowed_once");
        assert_eq!(changing[1].decision, "allowed_once");
        assert_eq!(changing[1].outcome, "ok");
        assert_eq!(changing[2].phase, Phase::End);
        assert_eq!(changing[2].decision, "denied");
        assert_eq!(changing[2].outcome, "failed");
        assert_eq!(changing[2].error_code, "user_did_not_allow");
        let reads = parse(log.reads_path());
        assert_eq!(reads.len(), 1);
        assert_eq!(reads[0].action, "download");
        assert_eq!(reads[0].decision, "refused");
        assert_eq!(reads[0].error_code, "read_only");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn agent_download_start_and_finish_decisions_enforce_every_gate() {
        let hub = ConversationHub::default();
        let (conv, _tok) = hub.mint_launched();
        hub.begin_turn(conv, crate::browser::bridge::TurnKind::Message)
            .unwrap();
        let stops = hub.stops(conv).unwrap();
        let pause_epoch = hub.pause_epoch(conv);
        let agent_origin = Origin {
            private: false,
            agent: true,
        };
        let user_origin = Origin {
            private: false,
            agent: false,
        };
        let ctx = AgentDownload {
            hub: hub.clone(),
            conversation: Some(conv),
            stops,
            tab: TabId(3),
            title: "Docs".into(),
            agent: "Claude".into(),
        };

        // Unclear origin (None) or agent origin with missing context -> refused silently.
        assert!(matches!(
            decide_download_start(None, true, 0, None),
            DownloadStartDecision::RefuseSilent
        ));
        assert!(matches!(
            decide_download_start(Some(agent_origin), true, 0, None),
            DownloadStartDecision::RefuseSilent
        ));

        // User download respects MAX_RUNNING.
        assert!(matches!(
            decide_download_start(Some(user_origin), true, 0, None),
            DownloadStartDecision::AcceptUser
        ));
        assert!(matches!(
            decide_download_start(Some(user_origin), true, MAX_RUNNING, None),
            DownloadStartDecision::RefuseSilent
        ));

        // Agent download: live tab + live conversation -> ask user.
        assert!(matches!(
            decide_download_start(Some(agent_origin), true, 0, Some(&ctx)),
            DownloadStartDecision::AskAgent { conversation } if conversation == conv
        ));

        // Agent download: tab already closed -> cancelled.
        assert!(matches!(
            decide_download_start(Some(agent_origin), false, 0, Some(&ctx)),
            DownloadStartDecision::RefuseAgent {
                decision: AuditDecision::Cancelled,
                error,
            } if error.code == "user_cancelled"
        ));

        // Agent download: ended / missing conversation -> approval_unavailable.
        let no_conv = AgentDownload {
            conversation: None,
            ..ctx.clone()
        };
        assert!(matches!(
            decide_download_start(Some(agent_origin), true, 0, Some(&no_conv)),
            DownloadStartDecision::RefuseAgent {
                decision: AuditDecision::Refused,
                error,
            } if error.code == "approval_unavailable"
        ));

        // Finish: allowed once passes when all invariants hold.
        assert!(matches!(
            decide_agent_download_finish(
                Ok(AuditDecision::AllowedOnce),
                &hub,
                conv,
                stops,
                pause_epoch,
                0,
                true,
            ),
            AgentFinishDecision::Allow(AuditDecision::AllowedOnce)
        ));

        // Finish: denied at card -> Denied.
        assert!(matches!(
            decide_agent_download_finish(
                Err((BridgeError::new("user_did_not_allow", "no"), AuditDecision::Denied)),
                &hub,
                conv,
                stops,
                pause_epoch,
                0,
                true,
            ),
            AgentFinishDecision::Refuse {
                decision: AuditDecision::Denied,
                error,
            } if error.code == "user_did_not_allow"
        ));

        // Finish: tab closed while card was open -> Cancelled.
        assert!(matches!(
            decide_agent_download_finish(
                Ok(AuditDecision::AllowedOnce),
                &hub,
                conv,
                stops,
                pause_epoch,
                0,
                false,
            ),
            AgentFinishDecision::Refuse {
                decision: AuditDecision::Cancelled,
                error,
            } if error.code == "user_cancelled"
        ));

        // Finish: running download limit reached -> Refused.
        assert!(matches!(
            decide_agent_download_finish(
                Ok(AuditDecision::AllowedOnce),
                &hub,
                conv,
                stops,
                pause_epoch,
                MAX_RUNNING,
                true,
            ),
            AgentFinishDecision::Refuse {
                decision: AuditDecision::Refused,
                error,
            } if error.code == "download_limit"
        ));

        // Finish: read-only turned on before completion -> Refused.
        hub.set_read_only(conv, true);
        assert!(matches!(
            decide_agent_download_finish(
                Ok(AuditDecision::AllowedOnce),
                &hub,
                conv,
                stops,
                pause_epoch,
                0,
                true,
            ),
            AgentFinishDecision::Refuse {
                decision: AuditDecision::Refused,
                error,
            } if error.code == "read_only"
        ));
        hub.set_read_only(conv, false);

        // Finish: summary turn read-only -> Refused.
        hub.set_summary_flag(conv, true);
        assert!(matches!(
            decide_agent_download_finish(
                Ok(AuditDecision::AllowedOnce),
                &hub,
                conv,
                stops,
                pause_epoch,
                0,
                true,
            ),
            AgentFinishDecision::Refuse {
                decision: AuditDecision::Refused,
                error,
            } if error.code == "summary_read_only"
        ));
        hub.set_summary_flag(conv, false);

        // Finish: paused / took over -> Cancelled (user_took_over).
        assert!(hub.pause_agent(conv));
        assert!(matches!(
            decide_agent_download_finish(
                Ok(AuditDecision::AllowedOnce),
                &hub,
                conv,
                stops,
                pause_epoch,
                0,
                true,
            ),
            AgentFinishDecision::Refuse {
                decision: AuditDecision::Cancelled,
                error,
            } if error.code == "user_took_over"
        ));
        assert!(hub.resume_agent(conv));
        // Even after resuming, stale pause_epoch stays refused.
        assert!(matches!(
            decide_agent_download_finish(
                Ok(AuditDecision::AllowedOnce),
                &hub,
                conv,
                stops,
                pause_epoch,
                0,
                true,
            ),
            AgentFinishDecision::Refuse {
                decision: AuditDecision::Cancelled,
                error,
            } if error.code == "user_took_over"
        ));

        // Finish: Stop pressed -> Cancelled (user_cancelled).
        let pause_epoch2 = hub.pause_epoch(conv);
        hub.clear_turn_on_stop(conv);
        assert!(matches!(
            decide_agent_download_finish(
                Ok(AuditDecision::AllowedOnce),
                &hub,
                conv,
                stops,
                pause_epoch2,
                0,
                true,
            ),
            AgentFinishDecision::Refuse {
                decision: AuditDecision::Cancelled,
                error,
            } if error.code == "user_cancelled"
        ));

        // Finish: ended/revoked conversation -> Cancelled (stops is None != Some(stops)).
        let stops_after = hub.stops(conv).unwrap();
        let pause_epoch3 = hub.pause_epoch(conv);
        hub.revoke_full(conv);
        assert!(matches!(
            decide_agent_download_finish(
                Ok(AuditDecision::AllowedOnce),
                &hub,
                conv,
                stops_after,
                pause_epoch3,
                0,
                true,
            ),
            AgentFinishDecision::Refuse {
                decision: AuditDecision::Cancelled,
                error,
            } if error.code == "user_cancelled"
        ));
    }
}
