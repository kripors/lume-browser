//! Native right-click menus for tabs and user tab groups.
//! Follows the same `muda::Menu` + `NSRunLoop::performBlock` + `extensions::pop_up`
//! pattern as `bookmarks_menu.rs`.

use super::tabs::GroupColor;
use crate::i18n::{tr, trf};

pub const MENU_PREFIX: &str = "lume-tabs-ctx-";
const MAX_TITLE_CHARS: usize = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TabMenuAction {
    Pin(u64),
    Unpin(u64),
    ReturnToPin(u64),
    NewGroup(u64),
    MoveToGroup { tab_id: u64, group_id: u64 },
    RemoveFromGroup(u64),
    CloseTab(u64),
    RenameGroup(u64),
    SetGroupColor { group_id: u64, color: GroupColor },
    NewTabInGroup(u64),
    Ungroup(u64),
    CloseGroup(u64),
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
#[derive(Debug, Clone)]
pub struct TabMenuInfo {
    pub tab_id: u64,
    pub is_agent: bool,
    pub is_pinned: bool,
    pub can_pin: bool,
    pub return_host: Option<String>,
    pub current_group: Option<u64>,
    pub groups: Vec<(u64, String)>,
}

/// Parse the suffix after `MENU_PREFIX` from a `muda::MenuEvent`.
pub fn parse_menu_action(what: &str) -> Option<TabMenuAction> {
    let (verb, rest) = what.split_once(':')?;
    match verb {
        "pin" => Some(TabMenuAction::Pin(rest.parse().ok()?)),
        "unpin" => Some(TabMenuAction::Unpin(rest.parse().ok()?)),
        "return" => Some(TabMenuAction::ReturnToPin(rest.parse().ok()?)),
        "newgroup" => Some(TabMenuAction::NewGroup(rest.parse().ok()?)),
        "movegroup" => {
            let (t, g) = rest.split_once(':')?;
            Some(TabMenuAction::MoveToGroup {
                tab_id: t.parse().ok()?,
                group_id: g.parse().ok()?,
            })
        }
        "ungrouptab" => Some(TabMenuAction::RemoveFromGroup(rest.parse().ok()?)),
        "close" => Some(TabMenuAction::CloseTab(rest.parse().ok()?)),
        "renamegroup" => Some(TabMenuAction::RenameGroup(rest.parse().ok()?)),
        "groupcolor" => {
            let (g, c) = rest.split_once(':')?;
            Some(TabMenuAction::SetGroupColor {
                group_id: g.parse().ok()?,
                color: GroupColor::from_wire(c)?,
            })
        }
        "newtabgroup" => Some(TabMenuAction::NewTabInGroup(rest.parse().ok()?)),
        "dissolvegroup" => Some(TabMenuAction::Ungroup(rest.parse().ok()?)),
        "closegroup" => Some(TabMenuAction::CloseGroup(rest.parse().ok()?)),
        _ => None,
    }
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn menu_title(raw: &str, fallback: &str) -> String {
    let clean: String = raw.chars().filter(|c| !c.is_control()).collect();
    let trimmed = clean.trim();
    let base = if trimmed.is_empty() {
        fallback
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

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn return_to_label(host: &str) -> String {
    let clean_host = menu_title(host, host);
    // `trf` may substitute into the translated template; avoid double-escaping `&`.
    let clean_plain = clean_host.replace("&&", "&");
    trf("Return to {host}", &[("host", &clean_plain)]).replace('&', "&&")
}

#[cfg(target_os = "macos")]
mod macos {
    use std::cell::RefCell;

    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2_foundation::NSRunLoop;
    use objc2_web_kit::WKWebView;

    use super::*;

    thread_local! {
        /// Window that opened the most recent tab/group context menu, so
        /// actions always apply to that window (including private windows).
        static TARGET_WINDOW: RefCell<Option<tao::window::WindowId>> = const { RefCell::new(None) };
    }

    pub fn take_target_window() -> Option<tao::window::WindowId> {
        TARGET_WINDOW.with_borrow_mut(Option::take)
    }

    pub fn show_tab_menu(
        toolbar: Retained<WKWebView>,
        rect: [f64; 4],
        window_id: tao::window::WindowId,
        info: TabMenuInfo,
    ) {
        let show = RcBlock::new(move || {
            TARGET_WINDOW.set(Some(window_id));
            let menu = muda::Menu::new();
            let id = info.tab_id;
            if info.is_agent {
                let _ = menu.append(&muda::MenuItem::with_id(
                    format!("{MENU_PREFIX}close:{id}"),
                    tr("Close tab"),
                    true,
                    None,
                ));
                super::super::extensions::pop_up(&menu, &toolbar, rect, false);
                return;
            }
            if info.is_pinned {
                let _ = menu.append(&muda::MenuItem::with_id(
                    format!("{MENU_PREFIX}unpin:{id}"),
                    tr("Unpin Tab"),
                    true,
                    None,
                ));
                if let Some(host) = &info.return_host {
                    let _ = menu.append(&muda::MenuItem::with_id(
                        format!("{MENU_PREFIX}return:{id}"),
                        return_to_label(host),
                        true,
                        None,
                    ));
                }
                let _ = menu.append(&muda::PredefinedMenuItem::separator());
                let _ = menu.append(&muda::MenuItem::with_id(
                    format!("{MENU_PREFIX}close:{id}"),
                    tr("Close tab"),
                    true,
                    None,
                ));
                super::super::extensions::pop_up(&menu, &toolbar, rect, false);
                return;
            }
            if info.can_pin {
                let _ = menu.append(&muda::MenuItem::with_id(
                    format!("{MENU_PREFIX}pin:{id}"),
                    tr("Pin Tab"),
                    true,
                    None,
                ));
            }
            let _ = menu.append(&muda::MenuItem::with_id(
                format!("{MENU_PREFIX}newgroup:{id}"),
                tr("New Group"),
                true,
                None,
            ));
            let target_groups: Vec<&(u64, String)> = info
                .groups
                .iter()
                .filter(|(gid, _)| Some(*gid) != info.current_group)
                .collect();
            if !target_groups.is_empty() {
                let sub = muda::Submenu::new(tr("Move to Group"), true);
                for (gid, name) in target_groups {
                    let _ = sub.append(&muda::MenuItem::with_id(
                        format!("{MENU_PREFIX}movegroup:{id}:{gid}"),
                        menu_title(name, tr("Group")),
                        true,
                        None,
                    ));
                }
                let _ = menu.append(&sub);
            }
            if info.current_group.is_some() {
                let _ = menu.append(&muda::MenuItem::with_id(
                    format!("{MENU_PREFIX}ungrouptab:{id}"),
                    tr("Remove from Group"),
                    true,
                    None,
                ));
            }
            let _ = menu.append(&muda::PredefinedMenuItem::separator());
            let _ = menu.append(&muda::MenuItem::with_id(
                format!("{MENU_PREFIX}close:{id}"),
                tr("Close tab"),
                true,
                None,
            ));
            super::super::extensions::pop_up(&menu, &toolbar, rect, false);
        });
        unsafe { NSRunLoop::mainRunLoop().performBlock(&show) };
    }

    pub fn show_group_menu(
        toolbar: Retained<WKWebView>,
        rect: [f64; 4],
        window_id: tao::window::WindowId,
        group_id: u64,
        current_color: GroupColor,
    ) {
        let show = RcBlock::new(move || {
            TARGET_WINDOW.set(Some(window_id));
            let menu = muda::Menu::new();
            let _ = menu.append(&muda::MenuItem::with_id(
                format!("{MENU_PREFIX}renamegroup:{group_id}"),
                tr("Rename"),
                true,
                None,
            ));
            let color_sub = muda::Submenu::new(tr("Color"), true);
            for color in GroupColor::ALL {
                let _ = color_sub.append(&muda::CheckMenuItem::with_id(
                    format!("{MENU_PREFIX}groupcolor:{group_id}:{}", color.as_str()),
                    tr(color.label()),
                    true,
                    color == current_color,
                    None,
                ));
            }
            let _ = menu.append(&color_sub);
            let _ = menu.append(&muda::MenuItem::with_id(
                format!("{MENU_PREFIX}newtabgroup:{group_id}"),
                tr("New Tab in Group"),
                true,
                None,
            ));
            let _ = menu.append(&muda::PredefinedMenuItem::separator());
            let _ = menu.append(&muda::MenuItem::with_id(
                format!("{MENU_PREFIX}dissolvegroup:{group_id}"),
                tr("Ungroup"),
                true,
                None,
            ));
            let _ = menu.append(&muda::MenuItem::with_id(
                format!("{MENU_PREFIX}closegroup:{group_id}"),
                tr("Close Group"),
                true,
                None,
            ));
            super::super::extensions::pop_up(&menu, &toolbar, rect, false);
        });
        unsafe { NSRunLoop::mainRunLoop().performBlock(&show) };
    }
}

#[cfg(target_os = "macos")]
pub use macos::{show_group_menu, show_tab_menu, take_target_window};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_all_tab_and_group_actions_and_reject_invalid() {
        assert_eq!(parse_menu_action("pin:3"), Some(TabMenuAction::Pin(3)));
        assert_eq!(parse_menu_action("unpin:4"), Some(TabMenuAction::Unpin(4)));
        assert_eq!(
            parse_menu_action("return:5"),
            Some(TabMenuAction::ReturnToPin(5))
        );
        assert_eq!(
            parse_menu_action("newgroup:6"),
            Some(TabMenuAction::NewGroup(6))
        );
        assert_eq!(
            parse_menu_action("movegroup:6:2"),
            Some(TabMenuAction::MoveToGroup {
                tab_id: 6,
                group_id: 2
            })
        );
        assert_eq!(
            parse_menu_action("ungrouptab:6"),
            Some(TabMenuAction::RemoveFromGroup(6))
        );
        assert_eq!(
            parse_menu_action("close:7"),
            Some(TabMenuAction::CloseTab(7))
        );
        assert_eq!(
            parse_menu_action("renamegroup:8"),
            Some(TabMenuAction::RenameGroup(8))
        );
        assert_eq!(
            parse_menu_action("groupcolor:8:purple"),
            Some(TabMenuAction::SetGroupColor {
                group_id: 8,
                color: GroupColor::Purple
            })
        );
        assert_eq!(
            parse_menu_action("newtabgroup:8"),
            Some(TabMenuAction::NewTabInGroup(8))
        );
        assert_eq!(
            parse_menu_action("dissolvegroup:8"),
            Some(TabMenuAction::Ungroup(8))
        );
        assert_eq!(
            parse_menu_action("closegroup:8"),
            Some(TabMenuAction::CloseGroup(8))
        );
        assert_eq!(parse_menu_action("groupcolor:8:neon"), None);
        assert_eq!(parse_menu_action("movegroup:8"), None);
        assert_eq!(parse_menu_action("pin:abc"), None);
        assert_eq!(parse_menu_action("unknown:1"), None);
        assert_eq!(parse_menu_action("bad"), None);
    }

    #[test]
    fn menu_title_and_return_label_escape_ampersands() {
        assert_eq!(menu_title("R&D\nTeam", "Group"), "R&&DTeam");
        assert_eq!(menu_title("  ", "Group"), "Group");
        assert_eq!(return_to_label("a&b.test"), "Return to a&&b.test");
    }
}
