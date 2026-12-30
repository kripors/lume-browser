//! Ad and tracker blocker. The public EasyList filter lists are downloaded,
//! converted to WebKit content rules and compiled once; WebKit then blocks
//! without telling Lume or the page. Sites the user turned it off for load
//! without the rules.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::Path;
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

struct Blocker {
    store: Option<Retained<WKContentRuleListStore>>,
    lists: [Option<Retained<WKContentRuleList>>; LISTS.len()],
    block_ads: bool,
    /// Sites where ads are allowed (from `Settings::ads_allowed_sites`).
    allowed: HashSet<String>,
    /// Choices made in private windows: never written, and only for them.
    /// `true` means the blocker is off for the site.
    private: HashMap<String, bool>,
    cookie_list: Option<Retained<WKContentRuleList>>,
    cookie_json: String,
    cookie_gen: u64,
    cookie_pending: bool,
    pages: Vec<Weak<WKWebView>>,
}

impl Default for Blocker {
    fn default() -> Self {
        Self {
            store: None,
            lists: [None, None, None],
            block_ads: true,
            allowed: HashSet::new(),
            private: HashMap::new(),
            cookie_list: None,
            cookie_json: "[]".into(),
            cookie_gen: 0,
            cookie_pending: false,
            pages: Vec::new(),
        }
    }
}

struct PolicySnapshot {
    lists: [Option<Retained<WKContentRuleList>>; LISTS.len()],
    cookie_list: Option<Retained<WKContentRuleList>>,
    block_ads: bool,
    allowed: HashSet<String>,
    private: HashMap<String, bool>,
}

impl PolicySnapshot {
    fn is_off(&self, site: &str, private: bool) -> bool {
        if let Some(off) = private.then(|| self.private.get(site)).flatten() {
            return *off;
        }
        !self.block_ads
            || self
                .allowed
                .iter()
                .any(|s| super::sleep::site_matches(site, s))
    }

    fn apply(&self, webview: &WKWebView) {
        let (url, config) = unsafe { (webview.URL(), webview.configuration()) };
        let private = !unsafe { config.websiteDataStore().isPersistent() };
        let off = !self.block_ads
            || url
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
        if let Some(list) = &self.cookie_list {
            unsafe {
                controller.removeContentRuleList(list);
                controller.addContentRuleList(list);
            }
        }
    }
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
    BLOCKER.with_borrow_mut(|b| b.store = store.clone());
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
    let policy = BLOCKER.with_borrow_mut(|b| {
        b.pages.retain(|p| p.load().is_some());
        b.pages.push(Weak::new(webview));
        b.snapshot_policy()
    });
    policy.apply(webview);
}

/// Whether the blocker acts on `url`; `None` while no list is loaded or
/// when the page is not a website.
pub fn status(url: &str, private: bool) -> Option<bool> {
    let site = site_of(url)?;
    BLOCKER.with_borrow(|b| {
        if !b.block_ads {
            return Some(false);
        }
        if let Some(off) = private.then(|| b.private.get(&site)).flatten() {
            return Some(!*off);
        }
        if b.allowed
            .iter()
            .any(|s| super::sleep::site_matches(&site, s))
        {
            return Some(false);
        }
        b.lists.iter().any(Option::is_some).then_some(true)
    })
}

/// Take the blocker policy from the settings. Open pages update at once.
pub fn configure(block_ads: bool, allowed_sites: &[String]) {
    let allowed = allowed_sites
        .iter()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| !s.is_empty())
        .collect::<HashSet<_>>();
    let work = BLOCKER.with_borrow_mut(|b| {
        let changed = b.block_ads != block_ads || b.allowed != allowed;
        b.block_ads = block_ads;
        b.allowed = allowed;
        changed.then(|| (b.live_pages(), b.snapshot_policy()))
    });
    if let Some((pages, policy)) = work {
        for page in &pages {
            policy.apply(page);
        }
        wake();
    }
}

/// Turn the blocker on or off for the site of `url` in a private window.
/// That choice stays in memory only.
pub fn toggle_private(url: &str) {
    let Some(site) = site_of(url) else { return };
    let (pages, policy) = BLOCKER.with_borrow_mut(|b| {
        let off = !b.is_off(&site, true);
        b.private.insert(site, off);
        (b.live_pages(), b.snapshot_policy())
    });
    for page in &pages {
        policy.apply(page);
    }
}

/// Forget the choices of private windows.
pub fn forget_private() {
    let work = BLOCKER.with_borrow_mut(|b| {
        if b.private.is_empty() {
            return None;
        }
        b.private.clear();
        Some((b.live_pages(), b.snapshot_policy()))
    });
    if let Some((pages, policy)) = work {
        for page in &pages {
            policy.apply(page);
        }
    }
}

/// True while a startup or settings cookie-rule compile callback is still in flight.
pub fn cookie_rules_pending() -> bool {
    BLOCKER.with_borrow(|b| b.cookie_pending)
}

/// JSON content rule blocking cookies for each valid site. Bad entries are
/// skipped without affecting the others.
pub fn cookie_rule_json(sites: &[String]) -> String {
    let mut seen = HashSet::new();
    let mut rules = Vec::new();
    for raw in sites {
        let Some(site) = super::settings::site(raw) else {
            continue;
        };
        let labels_ok = site.len() <= 253
            && site.split('.').all(|label| {
                !label.is_empty()
                    && label.len() <= 63
                    && !label.starts_with('-')
                    && !label.ends_with('-')
                    && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
            });
        if !labels_ok || !seen.insert(site.clone()) {
            continue;
        }
        rules.push(serde_json::json!({
            "trigger": {
                "url-filter": ".*",
                "if-domain": [format!("*{site}")]
            },
            "action": { "type": "block-cookies" }
        }));
    }
    serde_json::to_string(&rules).unwrap_or_else(|_| "[]".into())
}

/// Compile and apply the cookie rule for `cookies_blocked_sites`.
pub fn set_cookie_sites(sites: &[String]) {
    enum CookieAction {
        Clear {
            pages: Vec<Retained<WKWebView>>,
            old: Option<Retained<WKContentRuleList>>,
        },
        Compile {
            generation: u64,
            json: String,
            store: Retained<WKContentRuleListStore>,
        },
    }

    let json = cookie_rule_json(sites);
    let action = BLOCKER.with_borrow_mut(|b| {
        if b.cookie_json == json {
            return None;
        }
        b.cookie_json = json.clone();
        b.cookie_gen += 1;
        if json == "[]" {
            b.cookie_pending = false;
            let old = b.cookie_list.take();
            let pages = b.live_pages();
            return Some(CookieAction::Clear { pages, old });
        }
        let Some(store) = b.store.clone() else {
            b.cookie_pending = false;
            tracing::warn!("cookie rule not compiled: no content rule store");
            return None;
        };
        b.cookie_pending = true;
        Some(CookieAction::Compile {
            generation: b.cookie_gen,
            json,
            store,
        })
    });
    match action {
        None => {}
        Some(CookieAction::Clear { pages, old }) => {
            if let Some(old) = old {
                for page in &pages {
                    unsafe {
                        page.configuration()
                            .userContentController()
                            .removeContentRuleList(&old);
                    }
                }
            }
            wake();
        }
        Some(CookieAction::Compile {
            generation,
            json,
            store,
        }) => {
            let done = RcBlock::new(move |list: *mut WKContentRuleList, error: *mut NSError| {
                let new = unsafe { Retained::retain(list) };
                let work = BLOCKER.with_borrow_mut(|b| {
                    if b.cookie_gen != generation {
                        return None;
                    }
                    b.cookie_pending = false;
                    let old = b.cookie_list.take();
                    if let Some(ref list) = new {
                        b.cookie_list = Some(list.clone());
                    } else {
                        tracing::warn!("cookie rule not compiled: {:?}", unsafe { error.as_ref() });
                    }
                    Some((b.live_pages(), old, new))
                });
                if let Some((pages, old, new)) = work {
                    for page in &pages {
                        let controller = unsafe { page.configuration().userContentController() };
                        if let Some(ref old) = old {
                            unsafe { controller.removeContentRuleList(old) };
                        }
                        if let Some(ref list) = new {
                            unsafe { controller.addContentRuleList(list) };
                        }
                    }
                }
                wake();
            });
            unsafe {
                store.compileContentRuleListForIdentifier_encodedContentRuleList_completionHandler(
                    Some(&NSString::from_str(&format!("lume-cookies-{generation}"))),
                    Some(&NSString::from_str(&json)),
                    Some(&done),
                )
            };
        }
    }
}

fn wake() {
    if let Some(proxy) = super::window::LOOP_PROXY.get() {
        let _ = proxy.send_event(());
    }
}

impl Blocker {
    fn is_off(&self, site: &str, private: bool) -> bool {
        if let Some(off) = private.then(|| self.private.get(site)).flatten() {
            return *off;
        }
        !self.block_ads
            || self
                .allowed
                .iter()
                .any(|s| super::sleep::site_matches(site, s))
    }

    fn snapshot_policy(&self) -> PolicySnapshot {
        PolicySnapshot {
            lists: self.lists.clone(),
            cookie_list: self.cookie_list.clone(),
            block_ads: self.block_ads,
            allowed: self.allowed.clone(),
            private: self.private.clone(),
        }
    }

    fn live_pages(&mut self) -> Vec<Retained<WKWebView>> {
        let mut live = Vec::new();
        self.pages.retain(|p| match p.load() {
            Some(wv) => {
                live.push(wv);
                true
            }
            None => false,
        });
        live
    }
}

fn use_list(index: usize, list: Retained<WKContentRuleList>) {
    let (pages, old, policy) = BLOCKER.with_borrow_mut(|b| {
        let old = b.lists[index].replace(list);
        (b.live_pages(), old, b.snapshot_policy())
    });
    for page in &pages {
        if let Some(ref old) = old {
            unsafe {
                page.configuration()
                    .userContentController()
                    .removeContentRuleList(old);
            }
        }
        policy.apply(page);
    }
    // The toolbar button follows on the next pass of the main loop.
    wake();
}

/// The site a choice applies to: the host, with "www." left out.
pub fn site_of(url: &str) -> Option<String> {
    let url = url::Url::parse(url).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?;
    Some(super::settings::strip_www(host).to_owned())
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
        let policy = BLOCKER.with_borrow(Blocker::snapshot_policy);
        policy.apply(webview);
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
    fn cookie_rule_keeps_good_sites_and_skips_bad_entries() {
        let json = cookie_rule_json(&[
            "example.com".into(),
            "bad site".into(),
            "https://www.other.example/x".into(),
            "bad\"quote.com".into(),
            "not a host".into(),
            "example.com".into(),
        ]);
        let rules: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap();
        assert_eq!(rules.len(), 2, "{json}");
        assert!(rules.iter().all(|r| r["action"]["type"] == "block-cookies"));
        assert_eq!(rules[0]["trigger"]["if-domain"][0], "*example.com");
        assert_eq!(rules[1]["trigger"]["if-domain"][0], "*other.example");
        assert_eq!(cookie_rule_json(&["bad site".into()]), "[]");
        assert_eq!(site_of("https://www.com/").as_deref(), Some("www.com"));
        assert_eq!(
            site_of("https://www.example.com/").as_deref(),
            Some("example.com")
        );
    }

    #[test]
    fn policy_uses_settings_list_and_private_overrides_stay_in_memory() {
        let mut b = Blocker {
            allowed: HashSet::from(["example.com".to_owned()]),
            ..Blocker::default()
        };
        assert!(b.is_off("example.com", false));
        assert!(b.is_off("sub.example.com", false));
        assert!(!b.is_off("notexample.com", false));
        assert!(!b.is_off("other.com", false));
        b.block_ads = false;
        assert!(b.is_off("other.com", false));
        b.block_ads = true;
        b.private.insert("secret.example".into(), true);
        assert!(b.is_off("secret.example", true));
        assert!(!b.is_off("secret.example", false));
    }
}
