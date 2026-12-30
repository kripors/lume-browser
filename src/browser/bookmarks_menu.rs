//! Native menus for the bookmarks bar: folder contents (with nested submenus),
//! top-bar overflow ("»"), and right-click context menu. Follows the same
//! `muda::Menu` + `NSRunLoop::performBlock` + `extensions::pop_up` pattern as
//! `downloads.rs`.

use std::collections::{HashMap, HashSet};

use super::library::Bookmark;
use crate::i18n::tr;

pub const MENU_PREFIX: &str = "lume-bm-";
const MAX_MENU_DEPTH: usize = 32;
const MAX_TITLE_CHARS: usize = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BookmarkMenuAction {
    Open(i64),
    OpenNewTab(i64),
    Delete(i64),
    Manage,
}

/// Parse the suffix after `MENU_PREFIX` from a `muda::MenuEvent`.
pub fn parse_menu_action(what: &str) -> Option<BookmarkMenuAction> {
    let (verb, raw_id) = what.split_once(':')?;
    if verb == "manage" {
        return Some(BookmarkMenuAction::Manage);
    }
    let id = raw_id.parse::<i64>().ok()?;
    match verb {
        "open" => Some(BookmarkMenuAction::Open(id)),
        "newtab" => Some(BookmarkMenuAction::OpenNewTab(id)),
        "delete" => Some(BookmarkMenuAction::Delete(id)),
        _ => None,
    }
}

fn menu_title(raw: &str, is_folder: bool) -> String {
    let clean: String = raw.chars().filter(|c| !c.is_control()).collect();
    let trimmed = clean.trim();
    let base = if trimmed.is_empty() {
        tr(if is_folder {
            "Untitled folder"
        } else {
            "Untitled bookmark"
        })
    } else {
        trimmed
    };
    let chars: Vec<char> = base.chars().collect();
    let shortened = if chars.len() <= MAX_TITLE_CHARS {
        base.to_owned()
    } else {
        let head: String = chars[..MAX_TITLE_CHARS - 1].iter().collect();
        format!("{head}…")
    };
    // `&` marks a shortcut letter in muda menu titles.
    shortened.replace('&', "&&")
}

#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
fn group_by_parent(bookmarks: &[Bookmark]) -> HashMap<Option<i64>, Vec<&Bookmark>> {
    let mut map: HashMap<Option<i64>, Vec<&Bookmark>> = HashMap::new();
    for bm in bookmarks {
        map.entry(bm.parent).or_default().push(bm);
    }
    map
}

thread_local! {
    /// Window that opened the most recent bookmarks bar menu, so clicks
    /// always open in that window (including private windows).
    static TARGET_WINDOW: std::cell::RefCell<Option<tao::window::WindowId>> =
        const { std::cell::RefCell::new(None) };
}

pub fn take_target_window() -> Option<tao::window::WindowId> {
    TARGET_WINDOW.with_borrow_mut(Option::take)
}

pub fn command_key_held() -> bool {
    #[cfg(target_os = "macos")]
    {
        use objc2_app_kit::{NSEvent, NSEventModifierFlags};
        NSEvent::modifierFlags_class().contains(NSEventModifierFlags::Command)
    }
    #[cfg(windows)]
    {
        super::windows::control_key_held()
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        false
    }
}

#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
fn append_children_to_submenu(
    sub: &muda::Submenu,
    folder_id: i64,
    by_parent: &HashMap<Option<i64>, Vec<&Bookmark>>,
    seen: &mut HashSet<i64>,
    depth: usize,
) {
    let Some(children) = by_parent.get(&Some(folder_id)) else {
        let _ = sub.append(&muda::MenuItem::new(tr("Empty folder"), false, None));
        return;
    };
    if children.is_empty() {
        let _ = sub.append(&muda::MenuItem::new(tr("Empty folder"), false, None));
        return;
    }
    for child in children {
        if child.url.is_none() {
            let nested = muda::Submenu::new(menu_title(&child.title, true), true);
            if depth < MAX_MENU_DEPTH && seen.insert(child.id) {
                append_children_to_submenu(&nested, child.id, by_parent, seen, depth + 1);
            } else {
                let _ = nested.append(&muda::MenuItem::new(tr("Empty folder"), false, None));
            }
            let _ = sub.append(&nested);
        } else {
            let item = muda::MenuItem::with_id(
                format!("{MENU_PREFIX}open:{}", child.id),
                menu_title(&child.title, false),
                true,
                None,
            );
            let _ = sub.append(&item);
        }
    }
}

#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
fn append_children_to_menu(
    menu: &muda::Menu,
    folder_id: i64,
    by_parent: &HashMap<Option<i64>, Vec<&Bookmark>>,
    seen: &mut HashSet<i64>,
) {
    let Some(children) = by_parent.get(&Some(folder_id)) else {
        let _ = menu.append(&muda::MenuItem::new(tr("Empty folder"), false, None));
        return;
    };
    if children.is_empty() {
        let _ = menu.append(&muda::MenuItem::new(tr("Empty folder"), false, None));
        return;
    }
    for child in children {
        if child.url.is_none() {
            let nested = muda::Submenu::new(menu_title(&child.title, true), true);
            if seen.insert(child.id) {
                append_children_to_submenu(&nested, child.id, by_parent, seen, 1);
            } else {
                let _ = nested.append(&muda::MenuItem::new(tr("Empty folder"), false, None));
            }
            let _ = menu.append(&nested);
        } else {
            let item = muda::MenuItem::with_id(
                format!("{MENU_PREFIX}open:{}", child.id),
                menu_title(&child.title, false),
                true,
                None,
            );
            let _ = menu.append(&item);
        }
    }
}

#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
fn build_folder_menu(folder_id: i64, bookmarks: &[Bookmark]) -> muda::Menu {
    let menu = muda::Menu::new();
    let by_parent = group_by_parent(bookmarks);
    let mut seen = HashSet::new();
    seen.insert(folder_id);
    append_children_to_menu(&menu, folder_id, &by_parent, &mut seen);
    menu
}

#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
fn build_overflow_menu(ids: &[i64], bookmarks: &[Bookmark]) -> muda::Menu {
    let menu = muda::Menu::new();
    let by_parent = group_by_parent(bookmarks);
    let by_id: HashMap<i64, &Bookmark> = bookmarks.iter().map(|b| (b.id, b)).collect();
    let mut seen = HashSet::new();
    for id in ids {
        let Some(bm) = by_id.get(id) else {
            continue;
        };
        if bm.url.is_none() {
            let sub = muda::Submenu::new(menu_title(&bm.title, true), true);
            if seen.insert(bm.id) {
                append_children_to_submenu(&sub, bm.id, &by_parent, &mut seen, 1);
            } else {
                let _ = sub.append(&muda::MenuItem::new(tr("Empty folder"), false, None));
            }
            let _ = menu.append(&sub);
        } else {
            let item = muda::MenuItem::with_id(
                format!("{MENU_PREFIX}open:{}", bm.id),
                menu_title(&bm.title, false),
                true,
                None,
            );
            let _ = menu.append(&item);
        }
    }
    menu
}

#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
fn build_context_menu(bookmark_id: i64, is_folder: bool) -> muda::Menu {
    let menu = muda::Menu::new();
    let _ = menu.append(&muda::MenuItem::with_id(
        format!("{MENU_PREFIX}newtab:{bookmark_id}"),
        tr("Open in New Tab"),
        !is_folder,
        None,
    ));
    // A folder can hold hundreds of bookmarks: delete it on the page only.
    if !is_folder {
        let _ = menu.append(&muda::MenuItem::with_id(
            format!("{MENU_PREFIX}delete:{bookmark_id}"),
            tr("Delete"),
            true,
            None,
        ));
    }
    let _ = menu.append(&muda::PredefinedMenuItem::separator());
    let _ = menu.append(&muda::MenuItem::with_id(
        format!("{MENU_PREFIX}manage:0"),
        tr("Manage Bookmarks"),
        true,
        None,
    ));
    menu
}

#[cfg(target_os = "macos")]
mod macos {
    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2_foundation::NSRunLoop;
    use objc2_web_kit::WKWebView;

    use super::*;

    /// Open a native menu listing the contents of `folder_id`.
    pub fn show_folder_menu(
        toolbar: Retained<WKWebView>,
        rect: [f64; 4],
        window_id: tao::window::WindowId,
        folder_id: i64,
        bookmarks: Vec<Bookmark>,
    ) {
        let show = RcBlock::new(move || {
            TARGET_WINDOW.set(Some(window_id));
            let menu = build_folder_menu(folder_id, &bookmarks);
            super::super::extensions::pop_up(&menu, &toolbar, rect, false);
        });
        unsafe { NSRunLoop::mainRunLoop().performBlock(&show) };
    }

    /// Open a native menu listing the overflowed root bookmarks (`ids` in order).
    pub fn show_overflow_menu(
        toolbar: Retained<WKWebView>,
        rect: [f64; 4],
        window_id: tao::window::WindowId,
        ids: Vec<i64>,
        bookmarks: Vec<Bookmark>,
    ) {
        let show = RcBlock::new(move || {
            TARGET_WINDOW.set(Some(window_id));
            let menu = build_overflow_menu(&ids, &bookmarks);
            if menu.items().is_empty() {
                return;
            }
            super::super::extensions::pop_up(&menu, &toolbar, rect, false);
        });
        unsafe { NSRunLoop::mainRunLoop().performBlock(&show) };
    }

    /// Open a native right-click menu for a bookmark or folder on the bar.
    pub fn show_context_menu(
        toolbar: Retained<WKWebView>,
        rect: [f64; 4],
        window_id: tao::window::WindowId,
        bookmark_id: i64,
        is_folder: bool,
    ) {
        let show = RcBlock::new(move || {
            TARGET_WINDOW.set(Some(window_id));
            let menu = build_context_menu(bookmark_id, is_folder);
            super::super::extensions::pop_up(&menu, &toolbar, rect, false);
        });
        unsafe { NSRunLoop::mainRunLoop().performBlock(&show) };
    }
}

#[cfg(target_os = "macos")]
pub use macos::{show_context_menu, show_folder_menu, show_overflow_menu};

#[cfg(windows)]
pub fn show_folder_menu(
    hwnd: isize,
    rect: [f64; 4],
    window_id: tao::window::WindowId,
    folder_id: i64,
    bookmarks: Vec<Bookmark>,
) {
    TARGET_WINDOW.set(Some(window_id));
    let menu = build_folder_menu(folder_id, &bookmarks);
    super::windows::queue_popup_menu(hwnd, rect, false, menu);
}

#[cfg(windows)]
pub fn show_overflow_menu(
    hwnd: isize,
    rect: [f64; 4],
    window_id: tao::window::WindowId,
    ids: Vec<i64>,
    bookmarks: Vec<Bookmark>,
) {
    TARGET_WINDOW.set(Some(window_id));
    let menu = build_overflow_menu(&ids, &bookmarks);
    if menu.items().is_empty() {
        return;
    }
    super::windows::queue_popup_menu(hwnd, rect, false, menu);
}

#[cfg(windows)]
pub fn show_context_menu(
    hwnd: isize,
    rect: [f64; 4],
    window_id: tao::window::WindowId,
    bookmark_id: i64,
    is_folder: bool,
) {
    TARGET_WINDOW.set(Some(window_id));
    let menu = build_context_menu(bookmark_id, is_folder);
    super::windows::queue_popup_menu(hwnd, rect, false, menu);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_actions_parse_and_reject_invalid() {
        assert_eq!(
            parse_menu_action("open:42"),
            Some(BookmarkMenuAction::Open(42))
        );
        assert_eq!(
            parse_menu_action("newtab:7"),
            Some(BookmarkMenuAction::OpenNewTab(7))
        );
        assert_eq!(
            parse_menu_action("delete:9"),
            Some(BookmarkMenuAction::Delete(9))
        );
        assert_eq!(
            parse_menu_action("manage:0"),
            Some(BookmarkMenuAction::Manage)
        );
        assert_eq!(parse_menu_action("open:notanumber"), None);
        assert_eq!(parse_menu_action("unknown:1"), None);
        assert_eq!(parse_menu_action("bad"), None);
    }

    #[test]
    fn menu_title_escapes_ampersands_strips_controls_and_truncates() {
        assert_eq!(menu_title("R&D\nDocs", false), "R&&DDocs");
        assert_eq!(menu_title("   ", false), "Untitled bookmark");
        assert_eq!(menu_title("", true), "Untitled folder");
        let long = "a".repeat(80);
        let title = menu_title(&long, false);
        assert!(title.ends_with('…'));
        assert_eq!(title.chars().count(), MAX_TITLE_CHARS);
    }
}
