//! Right-click menu of pages. WebKit builds and translates it; this puts
//! "new tab" first, names it for what Lume does, and adds a private window.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use objc2::rc::Retained;
use objc2::runtime::{AnyClass, AnyObject, Imp, NSObject, Sel};
use objc2::{MainThreadMarker, MainThreadOnly, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApplication, NSEvent, NSMenu, NSMenuItem, NSUserInterfaceItemIdentification,
};
use objc2_foundation::NSString;
use objc2_web_kit::WKWebView;

use crate::i18n::tr;

thread_local! {
    /// Webview whose next opened link goes to a private window. WebKit only
    /// tells the link's address when it asks for the new window.
    static PRIVATE_FROM: RefCell<Option<(*const WKWebView, Instant)>> = const { RefCell::new(None) };
    /// Links waiting for the main loop, the only place that can build a window.
    static PRIVATE_LINKS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    static OPENER: RefCell<Option<Retained<PrivateOpener>>> = const { RefCell::new(None) };
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    struct PrivateOpener;

    impl PrivateOpener {
        #[unsafe(method(openInPrivateWindow:))]
        fn open(&self, item: &NSMenuItem) {
            // The represented object is WebKit's own "new window" item.
            let Some(original) = item
                .representedObject()
                .and_then(|o| o.downcast::<NSMenuItem>().ok())
            else {
                return;
            };
            PRIVATE_FROM.with_borrow_mut(|p| {
                *p = Some((item.tag() as *const WKWebView, Instant::now()));
            });
            if let Some(action) = original.action() {
                let target = original.target();
                unsafe {
                    NSApplication::sharedApplication(self.mtm()).sendAction_to_from(
                        action,
                        target.as_deref(),
                        Some(&original),
                    )
                };
            }
        }
    }
);

/// True once when this open was asked for with "Open Link in Private Window".
pub fn take_private(webview: &WKWebView, url: &str) -> bool {
    let asked = PRIVATE_FROM.with_borrow_mut(|p| {
        p.take_if(|(from, at)| {
            std::ptr::eq(*from, webview) || at.elapsed() > Duration::from_secs(2)
        })
    });
    let ours = asked.is_some_and(|(from, at)| {
        std::ptr::eq(from, webview) && at.elapsed() <= Duration::from_secs(2)
    });
    if ours {
        PRIVATE_LINKS.with_borrow_mut(|links| links.push(url.to_owned()));
    }
    ours
}

pub fn drain_private_links() -> Vec<String> {
    PRIVATE_LINKS.take()
}

/// Add `willOpenMenu:withEvent:` to wry's webview class. No-op once added.
pub fn install(webview: &WKWebView) {
    unsafe extern "C-unwind" fn will_open(
        this: &WKWebView,
        _cmd: Sel,
        menu: &NSMenu,
        event: &NSEvent,
    ) {
        let superclass = <WKWebView as objc2::ClassType>::class();
        let _: () =
            unsafe { msg_send![super(this, superclass), willOpenMenu: menu, withEvent: event] };
        arrange(this, menu);
    }
    let object: &AnyObject = webview.as_ref();
    let class: *const AnyClass = object.class();
    unsafe {
        let imp: Imp = std::mem::transmute::<
            unsafe extern "C-unwind" fn(&WKWebView, Sel, &NSMenu, &NSEvent),
            Imp,
        >(will_open);
        objc2::ffi::class_addMethod(
            class.cast_mut(),
            sel!(willOpenMenu:withEvent:),
            imp,
            c"v@:@@".as_ptr(),
        );
    }
}

fn arrange(webview: &WKWebView, menu: &NSMenu) {
    for item in menu.itemArray() {
        let Some(id) = item.identifier().map(|i| i.to_string()) else {
            continue;
        };
        match id.as_str() {
            "WKMenuItemIdentifierOpenLinkInNewWindow" => {
                item.setTitle(&NSString::from_str(tr("Open Link in New Tab")));
                menu.removeItem(&item);
                menu.insertItem_atIndex(&item, 0);
                let persistent =
                    unsafe { webview.configuration().websiteDataStore().isPersistent() };
                if persistent {
                    menu.insertItem_atIndex(
                        &private_item(webview, &item),
                        2.min(menu.numberOfItems()),
                    );
                }
            }
            // shortcut: Lume has no downloads yet and these would do nothing;
            // keep them once it does (Phase 6).
            "WKMenuItemIdentifierDownloadLinkedFile"
            | "WKMenuItemIdentifierDownloadImage"
            | "WKMenuItemIdentifierDownloadMedia" => menu.removeItem(&item),
            "WKMenuItemIdentifierOpenImageInNewWindow" => {
                item.setTitle(&NSString::from_str(tr("Open Image in New Tab")));
            }
            "WKMenuItemIdentifierOpenMediaInNewWindow" => {
                item.setTitle(&NSString::from_str(tr("Open Video in New Tab")));
            }
            "WKMenuItemIdentifierOpenFrameInNewWindow" => {
                item.setTitle(&NSString::from_str(tr("Open Frame in New Tab")));
            }
            _ => {}
        }
    }
}

fn private_item(webview: &WKWebView, original: &NSMenuItem) -> Retained<NSMenuItem> {
    let mtm = MainThreadMarker::from(webview);
    let opener = OPENER.with_borrow_mut(|o| {
        o.get_or_insert_with(|| unsafe { msg_send![PrivateOpener::alloc(mtm), init] })
            .clone()
    });
    let item = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str(tr("Open Link in Private Window")),
            Some(sel!(openInPrivateWindow:)),
            &NSString::new(),
        )
    };
    unsafe {
        item.setTarget(Some(&opener));
        item.setRepresentedObject(Some(original));
    }
    // Compared, never dereferenced.
    item.setTag(std::ptr::from_ref(webview) as isize);
    item
}
