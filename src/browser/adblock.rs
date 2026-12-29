//! Ad and tracker blocker. The public EasyList filter lists are downloaded,
//! converted to WebKit content rules and compiled once; WebKit then blocks
//! without telling Lume or the page. Sites the user turned it off for load
//! without the rules.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use adblock::lists::{FilterSet, ParseOptions};
use anyhow::{Context, Result, ensure};
use block2::RcBlock;
use objc2::rc::{Retained, Weak};
use objc2::runtime::{AnyClass, Imp, Sel};
use objc2::{MainThreadMarker, sel};
use objc2_foundation::{NSError, NSObjectProtocol, NSOperationQueue, NSString, NSURL};
use objc2_web_kit::{WKContentRuleList, WKContentRuleListStore, WKNavigation, WKWebView};

/// Name on disk and address. Raise `RULES` when `to_rules` changes, so
/// lists compiled by an older Lume are converted again.
const LISTS: [(&str, &str); 3] = [
    ("easylist", "https://easylist.to/easylist/easylist.txt"),
    (
        "easyprivacy",
        "https://easylist.to/easylist/easyprivacy.txt",
    ),
    (
        "easylist-portuguese",
        "https://easylist-downloads.adblockplus.org/easylistportuguese.txt",
    ),
];
const RULES: u32 = 1;

/// The lists ask to be refreshed every four days.
const MAX_AGE: Duration = Duration::from_secs(4 * 24 * 3600);

#[derive(Default)]
struct Blocker {
    dir: PathBuf,
    store: Option<Retained<WKContentRuleListStore>>,
    lists: [Option<Retained<WKContentRuleList>>; LISTS.len()],
    off: HashSet<String>,
    /// Choices made in private windows: never written, and only for them.
    private: HashMap<String, bool>,
    pages: Vec<Weak<WKWebView>>,
}

thread_local! {
    static BLOCKER: RefCell<Blocker> = RefCell::default();
}

/// Load what is on disk and keep the lists fresh. Call once, before any page.
pub fn start() {
    let Some(mtm) = MainThreadMarker::new() else {
        return;
    };
    let Some(dir) = dirs::data_dir().map(|d| d.join("lume").join("adblock")) else {
        return;
    };
    let compiled = dir.join("compiled");
    if let Err(e) = std::fs::create_dir_all(&compiled) {
        tracing::warn!("ad blocker is off, no folder: {e}");
        return;
    }
    let url = NSURL::fileURLWithPath(&NSString::from_str(&compiled.to_string_lossy()));
    let store = unsafe { WKContentRuleListStore::storeWithURL(Some(&url), mtm) };
    BLOCKER.with_borrow_mut(|b| {
        b.off = read_sites(&dir);
        b.dir = dir.clone();
        b.store = store.clone();
    });
    let Some(store) = store else { return };
    for index in 0..LISTS.len() {
        let dir = dir.clone();
        let done = RcBlock::new(move |list: *mut WKContentRuleList, _: *mut NSError| {
            let list = unsafe { Retained::retain(list) };
            let compiled = list.is_some();
            if let Some(list) = list {
                use_list(index, list);
            }
            let dir = dir.clone();
            std::thread::spawn(move || keep_fresh(index, &dir, compiled));
        });
        unsafe {
            store.lookUpContentRuleListForIdentifier_completionHandler(
                Some(&identifier(index)),
                Some(&done),
            )
        };
    }
}

/// Apply the blocker to a new page, now and on each of its navigations.
pub fn install(webview: &WKWebView) {
    hook_navigation(webview);
    BLOCKER.with_borrow_mut(|b| {
        b.pages.retain(|p| p.load().is_some());
        b.pages.push(Weak::new(webview));
        b.apply(webview);
    });
}

/// Whether the blocker acts on `url`; `None` while no list is loaded or
/// when the page is not a website.
pub fn status(url: &str, private: bool) -> Option<bool> {
    let site = site_of(url)?;
    BLOCKER.with_borrow(|b| {
        b.lists
            .iter()
            .any(Option::is_some)
            .then(|| !b.is_off(&site, private))
    })
}

/// Turn the blocker on or off for the site of `url`. Open pages of that
/// site change at once, but what they already loaded stays until a reload.
pub fn toggle(url: &str, private: bool) {
    let Some(site) = site_of(url) else { return };
    BLOCKER.with_borrow_mut(|b| {
        let off = !b.is_off(&site, private);
        if private {
            b.private.insert(site, off);
        } else {
            if off {
                b.off.insert(site);
            } else {
                b.off.remove(&site);
            }
            if let Err(e) = write_sites(&b.dir, &b.off) {
                tracing::warn!("ad blocker choice not saved: {e}");
            }
        }
        b.apply_all();
    });
}

/// Forget the choices of private windows.
pub fn forget_private() {
    BLOCKER.with_borrow_mut(|b| b.private.clear());
}

impl Blocker {
    fn is_off(&self, site: &str, private: bool) -> bool {
        let choice = private.then(|| self.private.get(site)).flatten();
        choice.copied().unwrap_or_else(|| self.off.contains(site))
    }

    fn apply(&self, webview: &WKWebView) {
        let (url, config) = unsafe { (webview.URL(), webview.configuration()) };
        let private = !unsafe { config.websiteDataStore().isPersistent() };
        let off = url
            .and_then(|u| u.absoluteString())
            .and_then(|u| site_of(&u.to_string()))
            .is_some_and(|site| self.is_off(&site, private));
        let controller = unsafe { config.userContentController() };
        // Not all lists: extensions may have added theirs.
        for list in self.lists.iter().flatten() {
            unsafe {
                controller.removeContentRuleList(list);
                if !off {
                    controller.addContentRuleList(list);
                }
            }
        }
    }

    fn apply_all(&self) {
        for page in self.pages.iter().filter_map(Weak::load) {
            self.apply(&page);
        }
    }
}

fn use_list(index: usize, list: Retained<WKContentRuleList>) {
    BLOCKER.with_borrow_mut(|b| {
        if let Some(old) = b.lists[index].replace(list) {
            for page in b.pages.iter().filter_map(Weak::load) {
                unsafe {
                    let controller = page.configuration().userContentController();
                    controller.removeContentRuleList(&old);
                }
            }
        }
        b.apply_all();
    });
    // The toolbar button follows on the next pass of the main loop.
    if let Some(proxy) = super::window::LOOP_PROXY.get() {
        let _ = proxy.send_event(());
    }
}

/// The site a choice applies to: the host, with "www." left out.
fn site_of(url: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?;
    Some(host.strip_prefix("www.").unwrap_or(host).to_owned())
}

/// wry's navigation delegate says nothing when a page starts to load, and
/// the rules must be right before the first request. Both calls below come
/// only for the main frame.
fn hook_navigation(webview: &WKWebView) {
    unsafe extern "C-unwind" fn starting(
        _this: &objc2::runtime::AnyObject,
        _cmd: Sel,
        webview: &WKWebView,
        _navigation: *mut WKNavigation,
    ) {
        BLOCKER.with_borrow(|b| b.apply(webview));
    }
    let Some(delegate) = (unsafe { webview.navigationDelegate() }) else {
        return;
    };
    let object: &objc2::runtime::AnyObject = delegate.as_ref();
    let class: *const AnyClass = object.class();
    for method in [
        sel!(webView:didStartProvisionalNavigation:),
        sel!(webView:didReceiveServerRedirectForProvisionalNavigation:),
    ] {
        // No-op once added.
        unsafe {
            let imp: Imp = std::mem::transmute::<
                unsafe extern "C-unwind" fn(
                    &objc2::runtime::AnyObject,
                    Sel,
                    &WKWebView,
                    *mut WKNavigation,
                ),
                Imp,
            >(starting);
            objc2::ffi::class_addMethod(class.cast_mut(), method, imp, c"v@:@@".as_ptr());
        }
        debug_assert!(delegate.respondsToSelector(method));
    }
    // WebKit asks which methods exist only when the delegate is set.
    unsafe {
        webview.setNavigationDelegate(None);
        webview.setNavigationDelegate(Some(&delegate));
    }
}

fn identifier(index: usize) -> Retained<NSString> {
    NSString::from_str(&format!("{}-{RULES}", LISTS[index].0))
}

/// Runs for as long as Lume does, on its own thread.
fn keep_fresh(index: usize, dir: &Path, compiled: bool) {
    let (name, url) = LISTS[index];
    let path = dir.join(format!("{name}.txt"));
    // A macOS update can invalidate the compiled list; the text still serves.
    if !compiled && let Ok(text) = std::fs::read_to_string(&path) {
        compile(index, &text);
    }
    loop {
        let fresh = std::fs::metadata(&path)
            .and_then(|m| m.modified())
            .is_ok_and(|at| at.elapsed().is_ok_and(|age| age < MAX_AGE));
        let wait = if fresh {
            6 * 3600
        } else {
            match download(url, &path) {
                Ok(text) => {
                    compile(index, &text);
                    6 * 3600
                }
                Err(e) => {
                    tracing::warn!("ad blocker list {name} not updated: {e}");
                    5 * 60
                }
            }
        };
        std::thread::sleep(Duration::from_secs(wait));
    }
}

/// curl ships with macOS, so Lume needs no HTTP library for three files.
fn download(url: &str, path: &Path) -> Result<String> {
    let out = Command::new("/usr/bin/curl")
        .args(["-fsSL", "--compressed", "--proto", "=https"])
        .args(["--max-time", "120", "--max-filesize", "30000000", url])
        .output()?;
    ensure!(
        out.status.success(),
        "curl: {}",
        String::from_utf8_lossy(&out.stderr).trim()
    );
    let text = String::from_utf8(out.stdout)?;
    // A login page of a public Wi-Fi is not a filter list.
    ensure!(text.starts_with("[Adblock"), "not a filter list");
    let partial = path.with_extension("part");
    std::fs::write(&partial, &text)?;
    std::fs::rename(&partial, path)?;
    Ok(text)
}

/// Convert here, compile on the main thread (WebKit then works in the
/// background). The list in use stays until the new one is ready.
fn compile(index: usize, text: &str) {
    let rules = match to_rules(text) {
        Ok(rules) => rules,
        Err(e) => {
            tracing::warn!("ad blocker list {} not converted: {e}", LISTS[index].0);
            return;
        }
    };
    let task = RcBlock::new(move || {
        let done = RcBlock::new(move |list: *mut WKContentRuleList, error: *mut NSError| {
            match unsafe { Retained::retain(list) } {
                Some(list) => use_list(index, list),
                None => tracing::warn!(
                    "ad blocker list {} not compiled: {:?}",
                    LISTS[index].0,
                    unsafe { error.as_ref() }
                ),
            }
        });
        let store = BLOCKER.with_borrow(|b| b.store.clone());
        if let Some(store) = store {
            unsafe {
                store.compileContentRuleListForIdentifier_encodedContentRuleList_completionHandler(
                    Some(&identifier(index)),
                    Some(&NSString::from_str(&rules)),
                    Some(&done),
                )
            };
        }
    });
    unsafe { NSOperationQueue::mainQueue().addOperationWithBlock(&task) };
}

/// Filter list text to WebKit content-rule JSON.
fn to_rules(text: &str) -> Result<String> {
    let mut filters = FilterSet::new(true);
    filters.add_filter_list(text.to_owned(), ParseOptions::default());
    let (rules, _) = filters
        .into_content_blocking()
        .ok()
        .context("no rules could be read")?;
    ensure!(!rules.is_empty(), "empty list");
    let mut json = String::from("[");
    for rule in rules {
        let mut rule = serde_json::to_value(&rule)?;
        if rule["action"]["type"] == "block" {
            spare_top_page(&mut rule["trigger"]);
        }
        if json.len() > 1 {
            json.push(',');
        }
        json.push_str(&rule.to_string());
    }
    json.push(']');
    Ok(json)
}

/// Filter lists are about what a page loads. Without this, WebKit would
/// also refuse the page itself, such as a sponsored link the user clicked.
fn spare_top_page(trigger: &mut serde_json::Value) {
    match trigger
        .get_mut("resource-type")
        .and_then(|t| t.as_array_mut())
    {
        Some(types) => {
            for kind in types.iter_mut().filter(|t| *t == "document") {
                *kind = "child-document".into();
            }
        }
        None => {
            trigger["resource-type"] = serde_json::json!([
                "child-document",
                "image",
                "style-sheet",
                "script",
                "font",
                "raw",
                "svg-document",
                "media"
            ]);
        }
    }
}

fn read_sites(dir: &Path) -> HashSet<String> {
    let text = std::fs::read_to_string(dir.join("off.txt")).unwrap_or_default();
    text.lines().map(str::to_owned).collect()
}

fn write_sites(dir: &Path, sites: &HashSet<String>) -> std::io::Result<()> {
    let mut lines: Vec<&str> = sites.iter().map(String::as_str).collect();
    lines.sort_unstable();
    let partial = dir.join("off.part");
    std::fs::write(&partial, lines.join("\n"))?;
    std::fs::rename(partial, dir.join("off.txt"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_block_what_a_page_loads_but_never_the_page() {
        let json = to_rules(
            "[Adblock Plus 2.0]\n||ads.example^\n||frame.example^$subdocument\n##.ad-box\n@@||ads.example/ok.js\n",
        )
        .unwrap();
        let rules: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap();
        let blocks: Vec<_> = rules
            .iter()
            .filter(|r| r["action"]["type"] == "block")
            .map(|r| r["trigger"]["resource-type"].to_string())
            .collect();
        assert_eq!(blocks.len(), 2, "{json}");
        for types in &blocks {
            assert!(types.contains("child-document"), "{types}");
            assert!(!types.contains("\"document\""), "{types}");
        }
        // Order matters to WebKit: the exception must come last.
        assert_eq!(
            rules.last().unwrap()["action"]["type"],
            "ignore-previous-rules"
        );
        assert!(rules.iter().any(|r| r["action"]["selector"] == ".ad-box"));
        assert!(to_rules("[Adblock Plus 2.0]\n").is_err());
    }

    #[test]
    fn site_choice_survives_a_restart_and_private_choice_does_not() {
        let dir = std::env::temp_dir().join(format!("lume-adblock-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        BLOCKER.with_borrow_mut(|b| b.dir = dir.clone());

        toggle("https://www.example.com/news", false);
        toggle("https://secret.example/", true);
        toggle("lume://chrome/", false);
        assert_eq!(read_sites(&dir), HashSet::from(["example.com".to_owned()]));
        BLOCKER.with_borrow(|b| {
            assert!(b.is_off("example.com", false) && b.is_off("example.com", true));
            assert!(b.is_off("secret.example", true) && !b.is_off("secret.example", false));
        });
        // A private window can turn it back on without touching the saved choice.
        toggle("https://example.com/", true);
        BLOCKER.with_borrow(|b| {
            assert!(!b.is_off("example.com", true) && b.is_off("example.com", false));
        });
        forget_private();
        BLOCKER.with_borrow(|b| assert!(!b.is_off("secret.example", true)));

        toggle("https://example.com/", false);
        assert!(read_sites(&dir).is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
