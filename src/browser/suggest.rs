//! Address-bar suggestions: pure ranking/deduplication and off-main-thread
//! lookup over open tabs, bookmarks and history.

use std::collections::HashSet;
use std::sync::Arc;
use std::sync::mpsc;

use serde::{Deserialize, Serialize};
use url::Url;

use super::library::{self, LibraryStore, Suggestion};
use super::tabs::TabState;

pub const MAX_SUGGESTIONS: usize = 6;
pub const MAX_TAB_SUGGESTIONS: usize = 2;
const LIBRARY_FETCH_LIMIT: usize = 12;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuggestionKind {
    Tab,
    Bookmark,
    History,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuggestionItem {
    pub kind: SuggestionKind,
    pub title: String,
    pub url: String,
    pub tab: Option<u64>,
}

/// Snapshot of a tab in the current window used to build suggestions off the
/// main thread without holding `State`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabCandidate {
    pub id: u64,
    pub url: String,
    pub title: String,
    pub is_user: bool,
    pub is_lume_page: bool,
}

/// Snapshot the current window's tabs into plain data.
pub fn tab_candidates(tabs: &[TabState]) -> Vec<TabCandidate> {
    tabs.iter()
        .map(|t| TabCandidate {
            id: t.id.0,
            url: t.url.clone(),
            title: t.title.clone(),
            is_user: t.owner.is_user(),
            is_lume_page: t.lume_page,
        })
        .collect()
}

fn is_extension_url(url: &str) -> bool {
    url.starts_with("webkit-extension://")
}

fn is_lume_url(url: &str) -> bool {
    url.starts_with("lume://")
}

fn is_suggestible_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty() || is_extension_url(trimmed) || is_lume_url(trimmed) {
        return false;
    }
    Url::parse(trimmed)
        .map(|u| matches!(u.scheme(), "http" | "https") && u.host().is_some())
        .unwrap_or(false)
}

fn fold_latin(c: char) -> char {
    match c {
        'á' | 'à' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => 'a',
        'é' | 'è' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => 'e',
        'í' | 'ì' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' => 'i',
        'ó' | 'ò' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => 'o',
        'ú' | 'ù' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => 'u',
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => 'c',
        'ñ' | 'ń' | 'ņ' | 'ň' => 'n',
        'ý' | 'ÿ' | 'ŷ' => 'y',
        'ś' | 'ŝ' | 'ş' | 'š' => 's',
        'ź' | 'ż' | 'ž' => 'z',
        other => other,
    }
}

fn fold_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if ('\u{0300}'..='\u{036f}').contains(&ch) {
            continue;
        }
        if ch == 'ß' || ch == 'ẞ' {
            out.push_str("ss");
            continue;
        }
        for lower in ch.to_lowercase() {
            out.push(fold_latin(lower));
        }
    }
    out
}

fn fold_words(s: &str) -> Vec<String> {
    let folded = fold_text(s);
    let mut words = Vec::new();
    let mut cur = String::new();
    for ch in folded.chars() {
        if ch.is_alphanumeric() {
            cur.push(ch);
        } else if !cur.is_empty() {
            words.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
}

fn url_key(url: &str) -> String {
    let folded = fold_text(url.trim());
    let rest = folded
        .strip_prefix("https://")
        .or_else(|| folded.strip_prefix("http://"))
        .unwrap_or(&folded);
    rest.strip_prefix("www.").unwrap_or(rest).to_string()
}

fn fold_query(text: &str) -> String {
    url_key(text.trim())
}

/// Canonical form used for deduplication: ignores scheme (`http` vs `https`),
/// host case, leading `www.`, default ports, and trailing slashes on the path.
pub fn canonical_url(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(parsed) = Url::parse(trimmed)
        && matches!(parsed.scheme(), "http" | "https")
        && let Some(host) = parsed.host_str()
    {
        let host = host.to_ascii_lowercase();
        let host = host.strip_prefix("www.").unwrap_or(&host);
        let mut out = String::with_capacity(trimmed.len());
        out.push_str(host);
        if let Some(port) = parsed.port() {
            out.push(':');
            out.push_str(&port.to_string());
        }
        let path = parsed.path().trim_end_matches('/');
        out.push_str(path);
        if let Some(q) = parsed.query() {
            out.push('?');
            out.push_str(q);
        }
        if let Some(f) = parsed.fragment() {
            out.push('#');
            out.push_str(f);
        }
        return out;
    }
    let lower = trimmed.to_ascii_lowercase();
    let rest = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
        .unwrap_or(&lower);
    let rest = rest.strip_prefix("www.").unwrap_or(rest);
    rest.trim_end_matches('/').to_string()
}

fn tab_match_rank(tab: &TabCandidate, q: &str) -> Option<u8> {
    let uk = url_key(&tab.url);
    if uk.starts_with(q) {
        return Some(0);
    }
    let words = fold_words(&tab.title);
    if words.iter().any(|w| w.starts_with(q)) {
        return Some(1);
    }
    let tf = fold_text(&tab.title);
    if uk.contains(q) || tf.contains(q) {
        return Some(2);
    }
    let q_words: Vec<&str> = q.split_whitespace().collect();
    if q_words.len() > 1 && q_words.iter().all(|w| uk.contains(w) || tf.contains(w)) {
        return Some(2);
    }
    None
}

/// Pure function that combines matching open tabs (first, at most 2) with
/// library results (bookmarks and history in the order provided), capped at 6
/// rows with no duplicate addresses.
pub fn build_suggestions(
    query: &str,
    tabs: &[TabCandidate],
    library_items: &[Suggestion],
    private: bool,
) -> Vec<SuggestionItem> {
    let q = fold_query(query);
    if q.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::with_capacity(MAX_SUGGESTIONS);
    let mut seen = HashSet::new();

    // 1. Open tabs first (at most 2): user tabs only, never agent/extension/Lume.
    let mut matched_tabs: Vec<(u8, usize, &TabCandidate)> = tabs
        .iter()
        .enumerate()
        .filter(|(_, t)| t.is_user && !t.is_lume_page && is_suggestible_url(&t.url))
        .filter_map(|(idx, t)| tab_match_rank(t, &q).map(|rank| (rank, idx, t)))
        .collect();
    matched_tabs.sort_by_key(|(rank, idx, _)| (*rank, *idx));

    for (_, _, tab) in matched_tabs {
        if out.len() >= MAX_TAB_SUGGESTIONS {
            break;
        }
        let key = canonical_url(&tab.url);
        if seen.insert(key) {
            out.push(SuggestionItem {
                kind: SuggestionKind::Tab,
                title: tab.title.clone(),
                url: tab.url.clone(),
                tab: Some(tab.id),
            });
        }
    }

    // 2. Bookmarks and history in the order returned by `library::suggest`
    // (or `suggest_bookmarks` in a private window).
    for item in library_items {
        if out.len() >= MAX_SUGGESTIONS {
            break;
        }
        if private && !item.bookmarked {
            continue;
        }
        if !is_suggestible_url(&item.url) {
            continue;
        }
        let key = canonical_url(&item.url);
        if seen.insert(key) {
            out.push(SuggestionItem {
                kind: if item.bookmarked {
                    SuggestionKind::Bookmark
                } else {
                    SuggestionKind::History
                },
                title: item.title.clone(),
                url: item.url.clone(),
                tab: None,
            });
        }
    }

    out
}

/// Query a `LibraryStore` off the main thread for the given mode.
/// Private windows never touch history (`suggest_bookmarks` only).
pub fn query_store(store: &LibraryStore, text: &str, private: bool) -> Vec<Suggestion> {
    if private {
        store.suggest_bookmarks(text, LIBRARY_FETCH_LIMIT)
    } else {
        let mut items = store.suggest(text, LIBRARY_FETCH_LIMIT);
        // Include bookmarks that have never been visited (e.g. imported from Comet
        // or kept after clearing history), preserving `library::suggest`'s order first.
        items.extend(store.suggest_bookmarks(text, MAX_SUGGESTIONS));
        items
    }
}

struct SuggestRequest {
    id: u64,
    text: String,
    private: bool,
    tabs: Vec<TabCandidate>,
}

struct SuggestResponse {
    id: u64,
    items: Vec<SuggestionItem>,
}

/// Per-window suggestion state + lazy single background worker thread.
pub struct SuggestState {
    open: bool,
    accepting: bool,
    latest_id: u64,
    req_tx: Option<mpsc::Sender<SuggestRequest>>,
    res_rx: Option<mpsc::Receiver<SuggestResponse>>,
}

impl SuggestState {
    pub fn new() -> Self {
        Self {
            open: false,
            accepting: false,
            latest_id: 0,
            req_tx: None,
            res_rx: None,
        }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    /// Update the open flag; returns `true` when the value changed.
    pub fn set_open(&mut self, open: bool) -> bool {
        if self.open == open {
            return false;
        }
        self.open = open;
        true
    }

    /// Stop accepting in-flight responses (e.g. blur, tab switch, Escape).
    pub fn close(&mut self) {
        self.accepting = false;
    }

    /// Record a new request from chrome. Returns `true` if the request was
    /// dispatched to the worker thread, or `false` if the text was empty (and
    /// the caller should close the overlay immediately).
    pub fn request(
        &mut self,
        id: u64,
        text: String,
        private: bool,
        tabs: Vec<TabCandidate>,
        wake: Arc<dyn Fn() + Send + Sync>,
    ) -> bool {
        self.latest_id = id;
        if fold_query(&text).is_empty() {
            self.accepting = false;
            return false;
        }
        self.accepting = true;
        self.ensure_worker(wake);
        if let Some(tx) = &self.req_tx {
            let _ = tx.send(SuggestRequest {
                id,
                text,
                private,
                tabs,
            });
        }
        true
    }

    /// Drain worker results on the main loop and return the latest response if
    /// it still matches the active request.
    pub fn take_ready(&mut self, allow: bool) -> Option<(u64, Vec<SuggestionItem>)> {
        let rx = self.res_rx.as_ref()?;
        let mut latest = None;
        while let Ok(resp) = rx.try_recv() {
            latest = Some(resp);
        }
        let resp = latest?;
        if allow && self.accepting && resp.id == self.latest_id {
            Some((resp.id, resp.items))
        } else {
            None
        }
    }

    fn ensure_worker(&mut self, wake: Arc<dyn Fn() + Send + Sync>) {
        if self.req_tx.is_some() {
            return;
        }
        let (req_tx, req_rx) = mpsc::channel::<SuggestRequest>();
        let (res_tx, res_rx) = mpsc::channel::<SuggestResponse>();
        let spawned = std::thread::Builder::new()
            .name("lume-suggest".into())
            .spawn(move || {
                while let Ok(mut req) = req_rx.recv() {
                    // Coalesce bursts: skip straight to the latest queued query.
                    while let Ok(newer) = req_rx.try_recv() {
                        req = newer;
                    }
                    let lib_items = query_store(library::shared(), &req.text, req.private);
                    let items = build_suggestions(&req.text, &req.tabs, &lib_items, req.private);
                    if res_tx.send(SuggestResponse { id: req.id, items }).is_err() {
                        break;
                    }
                    wake();
                }
            });
        if spawned.is_ok() {
            self.req_tx = Some(req_tx);
            self.res_rx = Some(res_rx);
        }
    }
}

impl Default for SuggestState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user_tab(id: u64, url: &str, title: &str) -> TabCandidate {
        TabCandidate {
            id,
            url: url.into(),
            title: title.into(),
            is_user: true,
            is_lume_page: false,
        }
    }

    fn bm(url: &str, title: &str) -> Suggestion {
        Suggestion {
            url: url.into(),
            title: title.into(),
            bookmarked: true,
        }
    }

    fn hist(url: &str, title: &str) -> Suggestion {
        Suggestion {
            url: url.into(),
            title: title.into(),
            bookmarked: false,
        }
    }

    #[test]
    fn order_tabs_first_then_library_and_caps_limits() {
        let tabs = vec![
            user_tab(1, "https://rust-lang.org/", "Rust"),
            user_tab(2, "https://rustacean.net/", "Rustacean"),
            user_tab(3, "https://rustdoc.org/", "Rustdoc"),
        ];
        let lib = vec![
            bm("https://book.rust-lang.org/", "The Rust Book"),
            hist("https://crates.io/search?q=rust", "Crates"),
            bm("https://play.rust-lang.org/", "Playground"),
            hist("https://users.rust-lang.org/", "Users"),
            hist("https://internals.rust-lang.org/", "Internals"),
        ];

        let rows = build_suggestions("rust", &tabs, &lib, false);
        assert_eq!(rows.len(), 6);
        // At most 2 open tabs first.
        assert_eq!(rows[0].kind, SuggestionKind::Tab);
        assert_eq!(rows[0].tab, Some(1));
        assert_eq!(rows[1].kind, SuggestionKind::Tab);
        assert_eq!(rows[1].tab, Some(2));
        // Followed by bookmarks and history in the order library::suggest returned.
        assert_eq!(rows[2].kind, SuggestionKind::Bookmark);
        assert_eq!(rows[2].url, "https://book.rust-lang.org/");
        assert_eq!(rows[2].tab, None);
        assert_eq!(rows[3].kind, SuggestionKind::History);
        assert_eq!(rows[3].url, "https://crates.io/search?q=rust");
        assert_eq!(rows[4].kind, SuggestionKind::Bookmark);
        assert_eq!(rows[4].url, "https://play.rust-lang.org/");
        assert_eq!(rows[5].kind, SuggestionKind::History);
        assert_eq!(rows[5].url, "https://users.rust-lang.org/");
    }

    #[test]
    fn deduplicates_with_and_without_www_and_trailing_slash_keeping_tab() {
        let tabs = vec![
            user_tab(10, "https://www.example.com/", "Example Tab"),
            user_tab(11, "https://example.com", "Duplicate Tab"),
        ];
        let lib = vec![
            bm("https://example.com", "Example Bookmark"),
            hist("http://www.example.com/", "Example History"),
            bm("https://example.com/docs/", "Docs Bookmark"),
            hist("https://www.example.com/docs", "Docs History"),
            hist("https://example.com/docs/?p=1", "Docs Query"),
            hist("https://www.example.com/docs?p=1", "Docs Query Dup"),
        ];

        let rows = build_suggestions("example", &tabs, &lib, false);
        let urls: Vec<(&str, SuggestionKind, Option<u64>)> = rows
            .iter()
            .map(|r| (r.url.as_str(), r.kind, r.tab))
            .collect();
        assert_eq!(
            urls,
            vec![
                ("https://www.example.com/", SuggestionKind::Tab, Some(10)),
                ("https://example.com/docs/", SuggestionKind::Bookmark, None),
                (
                    "https://example.com/docs/?p=1",
                    SuggestionKind::History,
                    None
                ),
            ]
        );
    }

    #[test]
    fn private_window_excludes_history_and_keeps_bookmarks_and_tabs() {
        let tabs = vec![user_tab(5, "https://private-tab.example/", "Private Tab")];
        let lib = vec![
            bm("https://bookmark.example/", "Saved Bookmark"),
            hist("https://history.example/", "Secret History"),
        ];

        let rows = build_suggestions("example", &tabs, &lib, true);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].kind, SuggestionKind::Tab);
        assert_eq!(rows[0].tab, Some(5));
        assert_eq!(rows[1].kind, SuggestionKind::Bookmark);
        assert_eq!(rows[1].url, "https://bookmark.example/");
    }

    #[test]
    fn query_store_private_never_returns_history() {
        let dir = std::env::temp_dir().join(format!(
            "lume-suggest-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let store = LibraryStore::spawn(dir.join("library.db"));
        store.visit("https://secret-history.example/", "Secret History");
        store.save_bookmark(
            None,
            None,
            "Public Bookmark",
            Some("https://saved-bookmark.example/"),
        );
        store.flush();

        let private_items = query_store(&store, "example", true);
        let private_rows = build_suggestions("example", &[], &private_items, true);
        assert_eq!(private_rows.len(), 1);
        assert_eq!(private_rows[0].kind, SuggestionKind::Bookmark);
        assert_eq!(private_rows[0].url, "https://saved-bookmark.example/");

        let normal_items = query_store(&store, "example", false);
        let normal_rows = build_suggestions("example", &[], &normal_items, false);
        assert_eq!(normal_rows.len(), 2);
        assert!(
            normal_rows
                .iter()
                .any(|r| r.url == "https://secret-history.example/")
        );
        assert!(
            normal_rows
                .iter()
                .any(|r| r.url == "https://saved-bookmark.example/")
        );

        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn excludes_agent_extension_and_lume_tabs() {
        let tabs = vec![
            TabCandidate {
                id: 1,
                url: "https://example.com/agent".into(),
                title: "Agent Example".into(),
                is_user: false,
                is_lume_page: false,
            },
            TabCandidate {
                id: 2,
                url: "webkit-extension://bitwarden/example.html".into(),
                title: "Extension Example".into(),
                is_user: true,
                is_lume_page: false,
            },
            TabCandidate {
                id: 3,
                url: "https://example.com/lume-flag".into(),
                title: "Lume Flag Example".into(),
                is_user: true,
                is_lume_page: true,
            },
            TabCandidate {
                id: 4,
                url: "lume://chrome/pages.html#settings".into(),
                title: "Settings Example".into(),
                is_user: true,
                is_lume_page: false,
            },
            user_tab(5, "https://example.com/user", "User Example"),
        ];

        let rows = build_suggestions("example", &tabs, &[], false);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].tab, Some(5));
        assert_eq!(rows[0].url, "https://example.com/user");
    }

    #[test]
    fn empty_or_scheme_only_query_returns_empty() {
        let tabs = vec![user_tab(1, "https://example.com/", "Example")];
        let lib = vec![bm("https://example.com/", "Example")];
        assert!(build_suggestions("", &tabs, &lib, false).is_empty());
        assert!(build_suggestions("   ", &tabs, &lib, false).is_empty());
        assert!(build_suggestions("https://", &tabs, &lib, false).is_empty());
        assert!(build_suggestions("www.", &tabs, &lib, false).is_empty());
    }

    #[test]
    fn tab_matching_is_accent_and_case_insensitive() {
        let tabs = vec![user_tab(7, "https://coração.example/", "Coração")];
        let rows = build_suggestions("CORACAO", &tabs, &[], false);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].tab, Some(7));
    }
}
