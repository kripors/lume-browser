//! Chrome extensions on WebKit's own extension support (macOS 15.4+).
//! They run in the user's tabs only: private windows and the agent's own
//! tabs are created without the controller, so WebKit keeps them out, and
//! extension pages are never listed to an agent.

use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use anyhow::Result;
use block2::{DynBlock, RcBlock};
use objc2::rc::{Retained, Weak};
use objc2::runtime::{AnyClass, NSObject, ProtocolObject};
use objc2::{AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send};
use objc2_app_kit::{
    NSBackingStoreType, NSBitmapImageFileType, NSBitmapImageRep, NSImage, NSWindow,
    NSWindowDelegate, NSWindowStyleMask,
};
use objc2_foundation::{
    NSArray, NSDataBase64EncodingOptions, NSDictionary, NSError, NSNotification, NSObjectProtocol,
    NSPoint, NSRect, NSRectEdge, NSRunLoop, NSSize, NSString, NSURL, NSURLRequest, NSUUID,
};
use objc2_web_kit::*;

mod install;
mod native;

/// Extensions Lume was tested with, by Chrome Web Store id.
/// shortcut: a fixed list; open it up when there is a Settings page.
pub const KNOWN: [(&str, &str); 2] = [
    ("nngceckbapebfimnlniiiahkandclblb", "Bitwarden"),
    (WEB_PKI, "Web PKI"),
];
const WEB_PKI: &str = "dcngeagmmhegagicpcmpinaoklddcgon";
/// Prefix of the menu item ids that turn an extension on or off; the suffix
/// is its id. The menu bar and the toolbar list share them.
pub const MENU_PREFIX: &str = "lume-ext-";

const UPDATE_EVERY: Duration = Duration::from_secs(24 * 3600);

/// A user tab as extensions see it.
pub struct TabInfo {
    pub id: u64,
    pub url: String,
    pub title: String,
    pub loading: bool,
    pub view: Retained<WKWebView>,
}

/// Answers an extension with the tab it asked for, if it was opened.
pub type OnOpened = Box<dyn Fn(Option<&LumeTab>)>;

/// What an extension asked the window to do, carried out by `poll`.
pub enum Request {
    Open {
        url: String,
        active: bool,
        done: OnOpened,
    },
    Load(u64, String),
    Reload(u64),
    Activate(u64),
    Close(u64),
}

/// A toolbar button.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Button {
    pub id: String,
    pub name: String,
    pub icon: String,
    pub badge: String,
}

struct Loaded {
    id: &'static str,
    context: Retained<WKWebExtensionContext>,
}

struct Extensions {
    controller: Retained<WKWebExtensionController>,
    _delegate: Retained<Delegate>,
    window: Retained<LumeWindow>,
    /// Small windows extensions opened for themselves.
    popups: Vec<Retained<LumeWindow>>,
    loaded: Vec<Loaded>,
    /// Where the next popup opens, in the toolbar webview, plus preferred edge.
    anchor: Option<(Retained<WKWebView>, NSRect, NSRectEdge)>,
}

thread_local! {
    static EXTENSIONS: RefCell<Option<Extensions>> = const { RefCell::new(None) };
    static REQUESTS: RefCell<Vec<Request>> = const { RefCell::new(Vec::new()) };
    /// Toolbar buttons and menu marks need a refresh.
    static SHOWN: RefCell<Vec<Button>> = const { RefCell::new(Vec::new()) };
    static CHANGED: Cell<(bool, bool)> = const { Cell::new((false, false)) };
}

/// Results of the installs, for the main loop.
static READY: Mutex<Vec<(&str, PathBuf)>> = Mutex::new(Vec::new());
static PENDING: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
static FAILED: Mutex<Vec<&str>> = Mutex::new(Vec::new());

// ---- what WebKit asks about tabs and the window ----

#[derive(Default)]
pub struct TabState {
    id: Cell<u64>,
    url: RefCell<String>,
    title: RefCell<String>,
    loading: Cell<bool>,
    active: Cell<bool>,
    index: Cell<usize>,
    view: RefCell<Option<Weak<WKWebView>>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = TabState]
    pub struct LumeTab;

    unsafe impl NSObjectProtocol for LumeTab {}

    unsafe impl WKWebExtensionTab for LumeTab {
        #[unsafe(method_id(windowForWebExtensionContext:))]
        fn window(
            &self,
            _: &WKWebExtensionContext,
        ) -> Option<Retained<ProtocolObject<dyn WKWebExtensionWindow>>> {
            self.popup()
                .or_else(window)
                .map(ProtocolObject::from_retained)
        }

        #[unsafe(method(indexInWindowForWebExtensionContext:))]
        fn index(&self, _: &WKWebExtensionContext) -> usize {
            self.ivars().index.get()
        }

        #[unsafe(method_id(webViewForWebExtensionContext:))]
        fn web_view(&self, _: &WKWebExtensionContext) -> Option<Retained<WKWebView>> {
            self.ivars().view.borrow().as_ref().and_then(Weak::load)
        }

        #[unsafe(method_id(titleForWebExtensionContext:))]
        fn title(&self, _: &WKWebExtensionContext) -> Option<Retained<NSString>> {
            Some(NSString::from_str(&self.ivars().title.borrow()))
        }

        #[unsafe(method_id(urlForWebExtensionContext:))]
        fn url(&self, _: &WKWebExtensionContext) -> Option<Retained<NSURL>> {
            NSURL::URLWithString(&NSString::from_str(&self.ivars().url.borrow()))
        }

        #[unsafe(method(isLoadingCompleteForWebExtensionContext:))]
        fn is_complete(&self, _: &WKWebExtensionContext) -> bool {
            !self.ivars().loading.get()
        }

        #[unsafe(method(isSelectedForWebExtensionContext:))]
        fn is_selected(&self, _: &WKWebExtensionContext) -> bool {
            self.ivars().active.get()
        }

        #[unsafe(method(loadURL:forWebExtensionContext:completionHandler:))]
        fn load(
            &self,
            url: &NSURL,
            _: &WKWebExtensionContext,
            done: &DynBlock<dyn Fn(*mut NSError)>,
        ) {
            if let Some(url) = url.absoluteString() {
                self.request(Request::Load(self.ivars().id.get(), url.to_string()), done);
            }
        }

        #[unsafe(method(reloadFromOrigin:forWebExtensionContext:completionHandler:))]
        fn reload(
            &self,
            _: bool,
            _: &WKWebExtensionContext,
            done: &DynBlock<dyn Fn(*mut NSError)>,
        ) {
            self.request(Request::Reload(self.ivars().id.get()), done);
        }

        #[unsafe(method(activateForWebExtensionContext:completionHandler:))]
        fn activate(&self, _: &WKWebExtensionContext, done: &DynBlock<dyn Fn(*mut NSError)>) {
            self.request(Request::Activate(self.ivars().id.get()), done);
        }

        #[unsafe(method(closeForWebExtensionContext:completionHandler:))]
        fn close(&self, _: &WKWebExtensionContext, done: &DynBlock<dyn Fn(*mut NSError)>) {
            self.request(Request::Close(self.ivars().id.get()), done);
        }
    }
);

impl LumeTab {
    fn new(mtm: MainThreadMarker, id: u64) -> Retained<Self> {
        let state = TabState::default();
        state.id.set(id);
        let this = Self::alloc(mtm).set_ivars(state);
        unsafe { msg_send![super(this), init] }
    }

    fn request(&self, request: Request, done: &DynBlock<dyn Fn(*mut NSError)>) {
        match self.popup() {
            Some(popup) => popup.carry_out(request),
            None => push(request),
        }
        done.call((std::ptr::null_mut(),));
    }

    /// The extension's own window, when this is its page and not a user tab.
    fn popup(&self) -> Option<Retained<LumeWindow>> {
        let popups = EXTENSIONS.with_borrow(|e| e.as_ref().map(|e| e.popups.clone()))?;
        popups.into_iter().find(|p| {
            let tabs = p.ivars().tabs.borrow();
            tabs.iter().any(|t| std::ptr::eq(&**t, self))
        })
    }

    fn proto(&self) -> &ProtocolObject<dyn WKWebExtensionTab> {
        ProtocolObject::from_ref(self)
    }
}

/// A small window an extension opened to show one of its own pages.
struct Popup {
    window: Retained<NSWindow>,
    context: Retained<WKWebExtensionContext>,
}

#[derive(Default)]
struct WindowState {
    tabs: RefCell<Vec<Retained<LumeTab>>>,
    /// Unset for the normal window.
    popup: Option<Popup>,
}

define_class!(
    /// The one normal window, listing the user's tabs only, or a `Popup`.
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[ivars = WindowState]
    struct LumeWindow;

    unsafe impl NSObjectProtocol for LumeWindow {}

    unsafe impl NSWindowDelegate for LumeWindow {
        #[unsafe(method(windowDidBecomeKey:))]
        fn became_key(&self, _: &NSNotification) {
            if let Some(popup) = &self.ivars().popup {
                unsafe { popup.context.didFocusWindow(Some(self.proto())) };
            }
        }

        #[unsafe(method(windowDidResignKey:))]
        fn resigned_key(&self, _: &NSNotification) {
            if let (Some(popup), Some(main)) = (&self.ivars().popup, window()) {
                unsafe { popup.context.didFocusWindow(Some(main.proto())) };
            }
        }

        // Closed by the user or by the extension, which waits to hear of it.
        #[unsafe(method(windowWillClose:))]
        fn will_close(&self, _: &NSNotification) {
            let gone = EXTENSIONS.with_borrow_mut(|e| {
                let popups = &mut e.as_mut()?.popups;
                let at = popups.iter().position(|p| std::ptr::eq(&**p, self))?;
                Some(popups.remove(at))
            });
            let (Some(gone), Some(popup)) = (gone, &self.ivars().popup) else {
                return;
            };
            unsafe {
                for tab in self.ivars().tabs.borrow().iter() {
                    popup.context.didCloseTab_windowIsClosing(tab.proto(), true);
                }
                popup.context.didCloseWindow(self.proto());
                if let Some(main) = window() {
                    popup.context.didFocusWindow(Some(main.proto()));
                }
            }
            // AppKit still uses the window until this event ends.
            let release = RcBlock::new(move || {
                let _ = &gone;
            });
            unsafe { NSRunLoop::mainRunLoop().performBlock(&release) };
        }
    }

    unsafe impl WKWebExtensionWindow for LumeWindow {
        #[unsafe(method_id(tabsForWebExtensionContext:))]
        fn tabs(
            &self,
            _: &WKWebExtensionContext,
        ) -> Retained<NSArray<ProtocolObject<dyn WKWebExtensionTab>>> {
            let tabs: Vec<_> = self
                .ivars()
                .tabs
                .borrow()
                .iter()
                .cloned()
                .map(ProtocolObject::from_retained)
                .collect();
            NSArray::from_retained_slice(&tabs)
        }

        #[unsafe(method_id(activeTabForWebExtensionContext:))]
        fn active_tab(
            &self,
            _: &WKWebExtensionContext,
        ) -> Option<Retained<ProtocolObject<dyn WKWebExtensionTab>>> {
            self.active().map(ProtocolObject::from_retained)
        }

        // Bitwarden places its own window from this.
        #[unsafe(method(frameForWebExtensionContext:))]
        fn frame(&self, _: &WKWebExtensionContext) -> NSRect {
            self.on_screen().map_or(NSRect::ZERO, |w| w.frame())
        }

        #[unsafe(method(windowTypeForWebExtensionContext:))]
        fn window_type(&self, _: &WKWebExtensionContext) -> WKWebExtensionWindowType {
            match self.ivars().popup {
                Some(_) => WKWebExtensionWindowType::Popup,
                None => WKWebExtensionWindowType::Normal,
            }
        }

        // Without an answer Bitwarden's page stays blank.
        #[unsafe(method(setFrame:forWebExtensionContext:completionHandler:))]
        fn set_frame(
            &self,
            frame: NSRect,
            _: &WKWebExtensionContext,
            done: &DynBlock<dyn Fn(*mut NSError)>,
        ) {
            // The user's own window stays where the user put it.
            if let Some(popup) = &self.ivars().popup {
                place(&popup.window, frame);
            }
            done.call((std::ptr::null_mut(),));
        }

        #[unsafe(method(focusForWebExtensionContext:completionHandler:))]
        fn focus(&self, _: &WKWebExtensionContext, done: &DynBlock<dyn Fn(*mut NSError)>) {
            if let Some(popup) = &self.ivars().popup {
                popup.window.makeKeyAndOrderFront(None);
            }
            done.call((std::ptr::null_mut(),));
        }

        // Bitwarden opens a window per passkey request and closes it here.
        #[unsafe(method(closeForWebExtensionContext:completionHandler:))]
        fn close(&self, _: &WKWebExtensionContext, done: &DynBlock<dyn Fn(*mut NSError)>) {
            // An extension may not close the user's own window.
            if let Some(popup) = &self.ivars().popup {
                popup.window.close();
            }
            done.call((std::ptr::null_mut(),));
        }

        #[unsafe(method(screenFrameForWebExtensionContext:))]
        fn screen_frame(&self, _: &WKWebExtensionContext) -> NSRect {
            self.on_screen()
                .and_then(|w| w.screen())
                .map_or(NSRect::ZERO, |s| s.frame())
        }
    }
);

impl LumeWindow {
    fn new(mtm: MainThreadMarker, popup: Option<Popup>) -> Retained<Self> {
        let state = WindowState {
            popup,
            ..Default::default()
        };
        let this = Self::alloc(mtm).set_ivars(state);
        unsafe { msg_send![super(this), init] }
    }

    /// What an extension asked of the page in this popup.
    fn carry_out(&self, request: Request) {
        let Some(popup) = &self.ivars().popup else {
            return;
        };
        let view = || self.active()?.ivars().view.borrow().as_ref()?.load();
        match request {
            Request::Close(_) => popup.window.close(),
            Request::Activate(_) => popup.window.makeKeyAndOrderFront(None),
            Request::Reload(_) => {
                if let Some(view) = view() {
                    unsafe { view.reload() };
                }
            }
            // Popups show pages of their extension, nothing else.
            Request::Load(_, url) => {
                if let (Some(view), Some(url)) =
                    (view(), NSURL::URLWithString(&NSString::from_str(&url)))
                    && unsafe { popup.context.webExtensionController() }
                        .and_then(|c| unsafe { c.extensionContextForURL(&url) })
                        .is_some_and(|c| c == popup.context)
                {
                    unsafe { view.loadRequest(&NSURLRequest::requestWithURL(&url)) };
                }
            }
            Request::Open { .. } => {}
        }
    }

    fn active(&self) -> Option<Retained<LumeTab>> {
        let tabs = self.ivars().tabs.borrow();
        tabs.iter().find(|t| t.ivars().active.get()).cloned()
    }

    fn on_screen(&self) -> Option<Retained<NSWindow>> {
        if let Some(popup) = &self.ivars().popup {
            return Some(popup.window.clone());
        }
        let view = self.active()?.ivars().view.borrow().as_ref()?.load()?;
        view.window()
    }

    fn proto(&self) -> &ProtocolObject<dyn WKWebExtensionWindow> {
        ProtocolObject::from_ref(self)
    }
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    struct Delegate;

    unsafe impl NSObjectProtocol for Delegate {}

    // Not answered on purpose: WebKit then refuses permissions asked for
    // later. What the user accepted at install is granted at load.
    unsafe impl WKWebExtensionControllerDelegate for Delegate {
        #[unsafe(method_id(webExtensionController:openWindowsForExtensionContext:))]
        fn open_windows(
            &self,
            _: &WKWebExtensionController,
            context: &WKWebExtensionContext,
        ) -> Retained<NSArray<ProtocolObject<dyn WKWebExtensionWindow>>> {
            // WebKit wants the one in front first.
            let mut windows: Vec<_> = popups(context).into_iter().chain(window()).collect();
            windows.sort_by_key(|w| w.on_screen().is_none_or(|w| !w.isKeyWindow()));
            let windows: Vec<_> = windows
                .into_iter()
                .map(ProtocolObject::from_retained)
                .collect();
            NSArray::from_retained_slice(&windows)
        }

        #[unsafe(method_id(webExtensionController:focusedWindowForExtensionContext:))]
        fn focused_window(
            &self,
            _: &WKWebExtensionController,
            context: &WKWebExtensionContext,
        ) -> Option<Retained<ProtocolObject<dyn WKWebExtensionWindow>>> {
            popups(context)
                .into_iter()
                .find(|p| p.on_screen().is_some_and(|w| w.isKeyWindow()))
                .or_else(window)
                .map(ProtocolObject::from_retained)
        }

        #[unsafe(method(webExtensionController:openNewTabUsingConfiguration:forExtensionContext:completionHandler:))]
        fn open_tab(
            &self,
            _: &WKWebExtensionController,
            config: &WKWebExtensionTabConfiguration,
            _: &WKWebExtensionContext,
            done: &DynBlock<dyn Fn(*mut ProtocolObject<dyn WKWebExtensionTab>, *mut NSError)>,
        ) {
            let done = done.copy();
            let (url, active) = unsafe { (config.url(), config.shouldBeActive()) };
            open(url, active, move |tab| {
                let tab = tab.map_or(std::ptr::null(), |t| std::ptr::from_ref(t.proto()));
                done.call((tab.cast_mut(), std::ptr::null_mut()));
            });
        }

        // An extension's own page gets a small window. Lume has one normal
        // window, so any other "new window" is a tab in it.
        #[unsafe(method(webExtensionController:openNewWindowUsingConfiguration:forExtensionContext:completionHandler:))]
        fn open_window(
            &self,
            _: &WKWebExtensionController,
            config: &WKWebExtensionWindowConfiguration,
            context: &WKWebExtensionContext,
            done: &DynBlock<dyn Fn(*mut ProtocolObject<dyn WKWebExtensionWindow>, *mut NSError)>,
        ) {
            if let Some(popup) = open_popup(config, context) {
                let popup = std::ptr::from_ref(popup.proto());
                done.call((popup.cast_mut(), std::ptr::null_mut()));
                return;
            }
            let done = done.copy();
            open(unsafe { config.tabURLs() }.firstObject(), true, move |_| {
                let window = window();
                let window = window
                    .as_ref()
                    .map_or(std::ptr::null(), |w| std::ptr::from_ref(w.proto()));
                done.call((window.cast_mut(), std::ptr::null_mut()));
            });
        }

        #[unsafe(method(webExtensionController:didUpdateAction:forExtensionContext:))]
        fn action_changed(
            &self,
            _: &WKWebExtensionController,
            _: &WKWebExtensionAction,
            _: &WKWebExtensionContext,
        ) {
            mark_changed();
        }

        #[unsafe(method(webExtensionController:presentPopupForAction:forExtensionContext:completionHandler:))]
        fn showlast_popup(
            &self,
            _: &WKWebExtensionController,
            action: &WKWebExtensionAction,
            _: &WKWebExtensionContext,
            done: &DynBlock<dyn Fn(*mut NSError)>,
        ) {
            let anchor = EXTENSIONS.with_borrow(|e| e.as_ref().and_then(|e| e.anchor.clone()));
            if let (Some((view, rect, edge)), Some(popover)) =
                (anchor, unsafe { action.popupPopover() })
            {
                popover.showRelativeToRect_ofView_preferredEdge(rect, &view, edge);
            }
            done.call((std::ptr::null_mut(),));
        }

        #[unsafe(method(webExtensionController:connectUsingMessagePort:forExtensionContext:completionHandler:))]
        fn connect(
            &self,
            _: &WKWebExtensionController,
            port: &WKWebExtensionMessagePort,
            context: &WKWebExtensionContext,
            done: &DynBlock<dyn Fn(*mut NSError)>,
        ) {
            let id = unsafe { context.uniqueIdentifier() }.to_string();
            match native::connect(port, &id) {
                Ok(()) => done.call((std::ptr::null_mut(),)),
                Err(e) => {
                    tracing::warn!("extension {id} cannot reach its program: {e}");
                    let error = NSError::new(1, &NSString::from_str("LumeNativeMessaging"));
                    done.call((Retained::as_ptr(&error).cast_mut(),));
                }
            }
        }
    }
);

fn window() -> Option<Retained<LumeWindow>> {
    EXTENSIONS.with_borrow(|e| e.as_ref().map(|e| e.window.clone()))
}

/// The windows this extension opened. Others do not hear of them.
fn popups(context: &WKWebExtensionContext) -> Vec<Retained<LumeWindow>> {
    let mut all = EXTENSIONS
        .with_borrow(|e| e.as_ref().map(|e| e.popups.clone()))
        .unwrap_or_default();
    all.retain(|p| {
        let popup = p.ivars().popup.as_ref();
        popup.is_some_and(|p| std::ptr::eq(&*p.context, context))
    });
    all
}

/// Move a popup, when the extension gave a usable place and size.
fn place(window: &NSWindow, frame: NSRect) {
    let NSRect { origin, size } = frame;
    if size.width >= 1.0 && size.height >= 1.0 {
        window.setContentSize(size);
    }
    if origin.x.is_finite() && origin.y.is_finite() {
        let at = NSRect::new(origin, window.frame().size);
        let screen = window.screen();
        // Never where the user cannot reach it.
        window.setFrame_display(
            window.constrainFrameRect_toScreen(at, screen.as_deref()),
            true,
        );
    }
}

fn open_popup(
    config: &WKWebExtensionWindowConfiguration,
    context: &WKWebExtensionContext,
) -> Option<Retained<LumeWindow>> {
    let mtm = MainThreadMarker::new()?;
    if unsafe { config.windowType() } != WKWebExtensionWindowType::Popup {
        return None;
    }
    let url = unsafe { config.tabURLs() }.firstObject()?;
    let owner = unsafe { controller()?.extensionContextForURL(&url) }?;
    if !std::ptr::eq(&*owner, context) {
        return None;
    }
    let size = NSRect::new(NSPoint::ZERO, NSSize::new(380.0, 630.0));
    let view = unsafe {
        let web = context.webViewConfiguration()?;
        WKWebView::initWithFrame_configuration(WKWebView::alloc(mtm), size, &web)
    };
    let own = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            size,
            NSWindowStyleMask::Titled | NSWindowStyleMask::Closable | NSWindowStyleMask::Resizable,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    // `Retained` releases it.
    unsafe { own.setReleasedWhenClosed(false) };
    let id = unsafe { context.uniqueIdentifier() }.to_string();
    let name = KNOWN.iter().find(|k| k.0 == id).map_or("Lume", |k| k.1);
    own.setTitle(&NSString::from_str(name));
    own.setContentView(Some(&view));
    own.center();
    place(&own, unsafe { config.frame() });

    let tab = LumeTab::new(mtm, 0);
    let state = tab.ivars();
    state.active.set(true);
    state.title.replace(name.to_owned());
    if let Some(url) = url.absoluteString() {
        state.url.replace(url.to_string());
    }
    state.view.replace(Some(Weak::from_retained(&view)));
    let popup = LumeWindow::new(
        mtm,
        Some(Popup {
            window: own.clone(),
            context: owner,
        }),
    );
    popup.ivars().tabs.replace(vec![tab.clone()]);
    EXTENSIONS.with_borrow_mut(|e| {
        if let Some(e) = e {
            e.popups.push(popup.clone());
        }
    });
    own.setDelegate(Some(ProtocolObject::from_ref(&*popup)));
    unsafe {
        context.didOpenWindow(popup.proto());
        context.didOpenTab(tab.proto());
        view.loadRequest(&NSURLRequest::requestWithURL(&url));
    }
    if unsafe { config.shouldBeFocused() } {
        own.makeKeyAndOrderFront(None);
    } else {
        own.orderFront(None);
    }
    Some(popup)
}

/// Close the extension window in front, if one is. ⌘W must not reach the tab
/// behind it.
pub fn close_focused_popup() -> bool {
    let popups = EXTENSIONS
        .with_borrow(|e| e.as_ref().map(|e| e.popups.clone()))
        .unwrap_or_default();
    let focused = popups
        .iter()
        .filter_map(|p| p.on_screen())
        .find(|w| w.isKeyWindow());
    if let Some(window) = &focused {
        window.close();
    }
    focused.is_some()
}

fn controller() -> Option<Retained<WKWebExtensionController>> {
    EXTENSIONS.with_borrow(|e| e.as_ref().map(|e| e.controller.clone()))
}

fn push(request: Request) {
    REQUESTS.with_borrow_mut(|r| r.push(request));
    wake();
}

fn open(url: Option<Retained<NSURL>>, active: bool, done: impl Fn(Option<&LumeTab>) + 'static) {
    push(Request::Open {
        url: url
            .and_then(|u| u.absoluteString())
            .map(|u| u.to_string())
            .unwrap_or_default(),
        active,
        done: Box::new(done),
    });
}

fn mark_changed() {
    CHANGED.set((true, true));
    wake();
}

fn wake() {
    if let Some(proxy) = super::window::LOOP_PROXY.get() {
        let _ = proxy.send_event(());
    }
}

// ---- start, install, load ----

/// Load the extensions the user turned on. Call once, before any page.
pub fn start() {
    // The classes exist since macOS 15.4.
    if AnyClass::get(c"WKWebExtensionController").is_none() {
        return;
    }
    let (Some(mtm), Some(root)) = (MainThreadMarker::new(), install::root()) else {
        return;
    };
    let profile = profile_id(&root);
    let config = unsafe {
        WKWebExtensionControllerConfiguration::configurationWithIdentifier(&profile, mtm)
    };
    unsafe {
        let store = WKWebsiteDataStore::dataStoreForIdentifier(&profile, mtm);
        keep_workers(&store);
        config.setDefaultWebsiteDataStore(Some(&store));
        // Bitwarden refuses to start in a browser it does not know.
        let web = config.webViewConfiguration();
        web.setApplicationNameForUserAgent(Some(&NSString::from_str(&format!(
            "Chrome/{} Safari/537.36",
            install::CHROME_VERSION
        ))));
        config.setWebViewConfiguration(Some(&web));
    }
    let controller = unsafe {
        WKWebExtensionController::initWithConfiguration(
            WKWebExtensionController::alloc(mtm),
            &config,
        )
    };
    let delegate: Retained<Delegate> =
        unsafe { msg_send![super(Delegate::alloc(mtm).set_ivars(())), init] };
    unsafe { controller.setDelegate(Some(ProtocolObject::from_ref(&*delegate))) };
    let window = LumeWindow::new(mtm, None);
    EXTENSIONS.set(Some(Extensions {
        controller: controller.clone(),
        _delegate: delegate,
        window: window.clone(),
        popups: Vec::new(),
        loaded: Vec::new(),
        anchor: None,
    }));
    unsafe {
        controller.didOpenWindow(window.proto());
        controller.didFocusWindow(Some(window.proto()));
    }
    let on = read_on(&root);
    for (id, _) in KNOWN {
        install::remove_old(&root, id);
        if on.contains(id)
            && let Some(dir) = install::installed(&root, id)
        {
            load(id, &dir);
        }
    }
    std::thread::spawn(move || {
        loop {
            // An update is used the next time Lume starts.
            for id in read_on(&root) {
                if let Err(e) = install::install_latest(&root, &id) {
                    tracing::warn!("extension {id} not updated: {e}");
                }
            }
            std::thread::sleep(UPDATE_EVERY);
        }
    });
}

/// Whether an extension is on or about to be, so tabs must be kept in sync.
pub fn needs_tabs() -> bool {
    !READY.lock().unwrap().is_empty()
        || EXTENSIONS.with_borrow(|e| e.as_ref().is_some_and(|e| !e.loaded.is_empty()))
}

/// Tracking prevention clears the data of sites nobody visits. It takes an
/// extension for one and removes its background worker seconds after the
/// start. Extensions get a store of their own so that it can be off there
/// and stay on for the pages.
fn keep_workers(store: &WKWebsiteDataStore) {
    let selector = objc2::sel!(_setResourceLoadStatisticsEnabled:);
    if store.respondsToSelector(selector) {
        let _: () = unsafe { msg_send![store, _setResourceLoadStatisticsEnabled: false] };
    } else {
        tracing::warn!("extensions may stop answering: tracking prevention cannot be set");
    }
}

/// False on a macOS without extension support.
pub fn available() -> bool {
    EXTENSIONS.with_borrow(Option::is_some)
}

pub fn is_on(id: &str) -> bool {
    EXTENSIONS.with_borrow(|e| {
        e.as_ref()
            .is_some_and(|e| e.loaded.iter().any(|l| l.id == id))
    })
}

/// Download if needed, then load. Failures land in `take_failures`.
pub fn turn_on(id: &'static str) {
    let Some(root) = install::root() else { return };
    PENDING.lock().unwrap().push(id);
    wake();
    std::thread::spawn(move || {
        match install::install_latest(&root, id) {
            Ok(dir) => READY.lock().unwrap().push((id, dir)),
            Err(e) => {
                tracing::warn!("extension {id} not installed: {e}");
                FAILED.lock().unwrap().push(id);
            }
        }
        PENDING.lock().unwrap().retain(|p| *p != id);
        wake();
    });
}

pub fn is_busy(id: &str) -> bool {
    let pending = PENDING.lock().unwrap().contains(&id);
    pending || READY.lock().unwrap().iter().any(|(rid, _)| *rid == id)
}

/// Load what `turn_on` downloaded. The window calls it right after `sync`:
/// WebKit runs an extension in the open pages at once, and Bitwarden never
/// recovers from a page whose tab it cannot find.
pub fn load_ready() {
    let ready = std::mem::take(&mut *READY.lock().unwrap());
    for (id, dir) in ready {
        load(id, &dir);
    }
}

/// Stop the extension. Its files and data stay for the next time.
pub fn turn_off(id: &str) {
    let context = EXTENSIONS.with_borrow_mut(|e| {
        let e = e.as_mut()?;
        let at = e.loaded.iter().position(|l| l.id == id)?;
        Some((e.controller.clone(), e.loaded.remove(at).context))
    });
    if let Some((controller, context)) = context {
        for popup in popups(&context) {
            if let Some(window) = popup.on_screen() {
                window.close();
            }
        }
        let _ = unsafe { controller.unloadExtensionContext_error(&context) };
        save_on(id, false);
    }
    mark_changed();
}

/// Names of extensions that could not be turned on.
pub fn take_failures() -> Vec<&'static str> {
    let failed = std::mem::take(&mut *FAILED.lock().unwrap());
    let known = |id: &&str| KNOWN.iter().find(|k| k.0 == *id);
    failed.iter().filter_map(known).map(|k| k.1).collect()
}

fn load(id: &'static str, dir: &Path) {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    if let Err(e) = install::remove_worker_sockets(dir) {
        tracing::warn!("extension {id} may hang: {e}");
    }
    let url = NSURL::fileURLWithPath_isDirectory(&NSString::from_str(&dir.to_string_lossy()), true);
    let done = RcBlock::new(move |extension: *mut WKWebExtension, error: *mut NSError| {
        let result = match unsafe { extension.as_ref() } {
            Some(extension) => load_context(id, extension),
            None => Err(anyhow::anyhow!("{:?}", unsafe { error.as_ref() })),
        };
        match result {
            Ok(()) => {
                save_on(id, true);
                mark_changed();
            }
            Err(e) => {
                tracing::warn!("extension {id} not loaded: {e}");
                FAILED.lock().unwrap().push(id);
                wake();
            }
        }
    });
    unsafe {
        WKWebExtension::extensionWithResourceBaseURL_completionHandler(&url, &done, mtm);
    }
}

fn load_context(id: &'static str, extension: &WKWebExtension) -> Result<()> {
    if is_on(id) {
        return Ok(());
    }
    let Some(controller) = controller() else {
        return Ok(());
    };
    let context = unsafe { WKWebExtensionContext::contextForExtension(extension) };
    unsafe {
        // Saved data hangs on this name.
        context.setUniqueIdentifier(&NSString::from_str(id));
        let granted = WKWebExtensionContextPermissionStatus::GrantedExplicitly;
        for permission in extension.requestedPermissions() {
            context.setPermissionStatus_forPermission(granted, &permission);
        }
        for pattern in extension.allRequestedMatchPatterns() {
            context.setPermissionStatus_forMatchPattern(granted, &pattern);
        }
        #[cfg(debug_assertions)]
        context.setInspectable(true);
        controller
            .loadExtensionContext_error(&context)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        // It knows only what it is told after loading.
        if let Some(window) = window() {
            context.didOpenWindow(window.proto());
            context.didFocusWindow(Some(window.proto()));
            for tab in window.ivars().tabs.borrow().clone() {
                context.didOpenTab(tab.proto());
            }
            if let Some(tab) = window.active() {
                context.didActivateTab_previousActiveTab(tab.proto(), None);
            }
        }
        let started = RcBlock::new(move |error: *mut NSError| {
            if let Some(error) = error.as_ref() {
                tracing::warn!("extension {id} background did not start: {error}");
            }
        });
        context.loadBackgroundContentWithCompletionHandler(&started);
    }
    EXTENSIONS.with_borrow_mut(|e| {
        if let Some(e) = e {
            e.loaded.push(Loaded { id, context });
            // The order of the list, not of the downloads.
            e.loaded
                .sort_by_key(|l| KNOWN.iter().position(|k| k.0 == l.id));
        }
    });
    Ok(())
}

// ---- called by the window ----

/// Let extensions work in a page made from this configuration.
pub fn attach(config: &WKWebViewConfiguration) {
    if let Some(controller) = controller() {
        unsafe { config.setWebExtensionController(Some(&controller)) };
    }
}

/// Configuration for a tab that shows a page of an extension.
pub fn page_config(url: &str) -> Option<Retained<WKWebViewConfiguration>> {
    let url = NSURL::URLWithString(&NSString::from_str(url))?;
    let context = unsafe { controller()?.extensionContextForURL(&url) }?;
    unsafe { context.webViewConfiguration() }
}

/// Tell extensions what changed in the user's tabs since the last call.
pub fn sync(tabs: Vec<TabInfo>, active: Option<u64>) {
    let (Some(mtm), Some(controller), Some(window)) =
        (MainThreadMarker::new(), controller(), window())
    else {
        return;
    };
    let before = window.ivars().tabs.borrow().clone();
    let was_active = window.active();
    let mut opened = Vec::new();
    let mut changed = Vec::new();
    let mut now = Vec::with_capacity(tabs.len());
    for (index, info) in tabs.into_iter().enumerate() {
        let known = before.iter().find(|t| t.ivars().id.get() == info.id);
        let tab = known.cloned().unwrap_or_else(|| LumeTab::new(mtm, info.id));
        let state = tab.ivars();
        let mut what = WKWebExtensionTabChangedProperties::empty();
        if *state.url.borrow() != info.url {
            state.url.replace(info.url);
            what |= WKWebExtensionTabChangedProperties::URL;
        }
        if *state.title.borrow() != info.title {
            state.title.replace(info.title);
            what |= WKWebExtensionTabChangedProperties::Title;
        }
        if state.loading.replace(info.loading) != info.loading {
            what |= WKWebExtensionTabChangedProperties::Loading;
        }
        state.index.set(index);
        state.active.set(active == Some(info.id));
        state.view.replace(Some(Weak::from_retained(&info.view)));
        match known {
            None => opened.push(tab.clone()),
            Some(_) if !what.is_empty() => changed.push((tab.clone(), what)),
            Some(_) => {}
        }
        now.push(tab);
    }
    let closed: Vec<_> = before
        .into_iter()
        .filter(|old| !now.iter().any(|t| std::ptr::eq(&**t, &**old)))
        .collect();
    window.ivars().tabs.replace(now);
    let is_active = window.active();
    unsafe {
        for tab in &opened {
            controller.didOpenTab(tab.proto());
        }
        for (tab, what) in &changed {
            controller.didChangeTabProperties_forTab(*what, tab.proto());
        }
        if let Some(tab) = &is_active
            && was_active
                .as_ref()
                .is_none_or(|was| !std::ptr::eq(&**was, &**tab))
        {
            controller.didActivateTab_previousActiveTab(
                tab.proto(),
                was_active.as_ref().map(|t| t.proto()),
            );
            mark_changed();
        }
        for tab in &closed {
            tab.ivars().active.set(false);
            controller.didCloseTab_windowIsClosing(tab.proto(), false);
        }
    }
}

pub fn tab(id: u64) -> Option<Retained<LumeTab>> {
    let window = window()?;
    let tabs = window.ivars().tabs.borrow();
    tabs.iter().find(|t| t.ivars().id.get() == id).cloned()
}

pub fn take_requests() -> Vec<Request> {
    REQUESTS.take()
}

/// Buttons to show, when they changed since the last call.
pub fn take_buttons() -> Option<Vec<Button>> {
    let (buttons, menu) = CHANGED.get();
    CHANGED.set((false, menu));
    if !buttons {
        return None;
    }
    // Drawing the same buttons again would take the focus of a screen reader.
    let shown = SHOWN.take();
    Some(self::buttons()).filter(|new| *new != shown)
}

/// Whether the menu marks may have changed since the last call.
pub fn take_menu_change() -> bool {
    let (buttons, menu) = CHANGED.get();
    CHANGED.set((buttons, false));
    menu
}

pub fn buttons() -> Vec<Button> {
    let buttons = current_buttons();
    SHOWN.set(buttons.clone());
    buttons
}

fn current_buttons() -> Vec<Button> {
    let (Some(window), loaded) = (
        window(),
        EXTENSIONS.with_borrow(|e| -> Vec<_> {
            e.iter()
                .flat_map(|e| e.loaded.iter().map(|l| (l.id, l.context.clone())))
                .collect()
        }),
    ) else {
        return Vec::new();
    };
    let tab = window.active();
    loaded
        .into_iter()
        .filter_map(|(id, context)| {
            let action = unsafe { context.actionForTab(tab.as_ref().map(|t| t.proto())) }?;
            let icon = unsafe { action.iconForSize(NSSize::new(16.0, 16.0)) };
            Some(Button {
                id: id.to_owned(),
                name: KNOWN.iter().find(|k| k.0 == id)?.1.to_owned(),
                icon: icon.and_then(|i| data_url(&i)).unwrap_or_default(),
                badge: unsafe { action.badgeText() }.to_string(),
            })
        })
        .collect()
}

fn data_url(image: &NSImage) -> Option<String> {
    let bitmap =
        NSBitmapImageRep::initWithData(NSBitmapImageRep::alloc(), &*image.TIFFRepresentation()?)?;
    let png = unsafe {
        bitmap.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new())
    }?;
    let text = png.base64EncodedStringWithOptions(NSDataBase64EncodingOptions::empty());
    Some(format!("data:image/png;base64,{text}"))
}

/// Toolbar button click. `rect` is x, y, width, height in `toolbar`.
/// In side mode the buttons sit at the bottom of the column, so the popover
/// opens upward (`MinY` on a flipped WKWebView) instead of below (`MaxY`).
pub fn click(id: &str, toolbar: Retained<WKWebView>, rect: [f64; 4], side: bool) {
    let context = EXTENSIONS.with_borrow_mut(|e| {
        let e = e.as_mut()?;
        let [x, y, w, h] = rect;
        let edge = if side {
            NSRectEdge::MinY
        } else {
            NSRectEdge::MaxY
        };
        e.anchor = Some((
            toolbar,
            NSRect::new(NSPoint::new(x, y), NSSize::new(w, h)),
            edge,
        ));
        let loaded = e.loaded.iter().find(|l| l.id == id)?;
        Some(loaded.context.clone())
    });
    if let (Some(context), Some(window)) = (context, window()) {
        let tab = window.active();
        unsafe { context.performActionForTab(tab.as_ref().map(|t| t.proto())) };
    }
}

/// The list under the puzzle-piece button. Its items carry the same ids as
/// the Extensions menu, so the same code answers both.
pub fn show_menu(toolbar: Retained<WKWebView>, rect: [f64; 4], side: bool) {
    // The menu runs its own event loop, so it opens after this event ends.
    let show = RcBlock::new(move || {
        let menu = muda::Menu::new();
        for (id, name) in KNOWN {
            let item = muda::CheckMenuItem::with_id(
                format!("{MENU_PREFIX}{id}"),
                name,
                available(),
                is_on(id),
                None,
            );
            let _ = menu.append(&item);
        }
        pop_up(&menu, &toolbar, rect, side);
    });
    unsafe { NSRunLoop::mainRunLoop().performBlock(&show) };
}

/// Show `menu` under the toolbar button at `rect`, or above it in the side
/// column, and wait until it closes.
pub fn pop_up(menu: &muda::Menu, toolbar: &WKWebView, rect: [f64; 4], side: bool) {
    use muda::ContextMenu;
    let [x, y, _, h] = rect;
    // muda subtracts `up` from the view height; on a flipped WKWebView
    // `frame_h - target_y` places the menu's top edge at `target_y`.
    let frame_h = toolbar.frame().size.height;
    let target_y = if side {
        let ns_menu = unsafe { &*(menu.ns_menu() as *const objc2_app_kit::NSMenu) };
        (y - ns_menu.size().height - 4.0).max(4.0)
    } else {
        y + h + 4.0
    };
    let up = frame_h - target_y;
    let at = muda::dpi::LogicalPosition::new(x, up);
    unsafe {
        menu.show_context_menu_for_nsview(std::ptr::from_ref(toolbar).cast(), Some(at.into()));
    }
}

// ---- files ----

/// Names WebKit's storage for this profile's extensions.
fn profile_id(root: &Path) -> Retained<NSUUID> {
    let path = root.join("profile");
    let saved = std::fs::read_to_string(&path)
        .ok()
        .and_then(|s| NSUUID::from_string(&NSString::from_str(s.trim())));
    saved.unwrap_or_else(|| {
        let id = NSUUID::new();
        let written = std::fs::create_dir_all(root)
            .and_then(|()| std::fs::write(&path, id.UUIDString().to_string()));
        if let Err(e) = written {
            tracing::warn!("extension data will not be found again: {e}");
        }
        id
    })
}

fn read_on(root: &Path) -> BTreeSet<String> {
    let text = std::fs::read_to_string(root.join("on.txt")).unwrap_or_default();
    text.lines().map(str::to_owned).collect()
}

fn save_on(id: &str, on: bool) {
    let Some(root) = install::root() else { return };
    let mut all = read_on(&root);
    let changed = if on {
        all.insert(id.to_owned())
    } else {
        all.remove(id)
    };
    if !changed {
        return;
    }
    let text = all.into_iter().collect::<Vec<_>>().join("\n");
    let partial = root.join("on.part");
    let written = std::fs::write(&partial, text)
        .and_then(|()| std::fs::rename(&partial, root.join("on.txt")));
    if let Err(e) = written {
        tracing::warn!("extension choice not saved: {e}");
    }
}
