use serde::{Deserialize, Serialize};

/// Chrome -> host commands (T-01-01: serde-decoded, unknown variants rejected).
/// Tab ids are validated against the TabModel host-side before any wry call
/// (T-02-01); zoom percents are clamped/snapped to the ladder host-side.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChromeCommand {
    /// chrome.js finished loading and can receive events.
    Ready,
    Navigate {
        input: String,
    },
    Reload,
    Stop,
    Back,
    Forward,
    FocusAddressBar,
    Retry,
    NewTab,
    CloseTab {
        tab_id: u64,
    },
    ActivateTab {
        tab_id: u64,
    },
    MoveTab {
        tab_id: u64,
        to_index: usize,
    },
    PinTab {
        tab_id: u64,
        #[serde(default)]
        to_index: Option<usize>,
    },
    UnpinTab {
        tab_id: u64,
        #[serde(default)]
        to_index: Option<usize>,
    },
    TogglePinTab,
    ReturnToPin {
        tab_id: u64,
    },
    MoveToGroup {
        tab_id: u64,
        group_id: u64,
    },
    UngroupTab {
        tab_id: u64,
    },
    RenameGroup {
        group_id: u64,
        name: String,
    },
    SetGroupColor {
        group_id: u64,
        color: String,
    },
    ToggleGroupCollapsed {
        group_id: u64,
    },
    TabContextMenu {
        tab_id: u64,
        rect: [f64; 4],
    },
    GroupContextMenu {
        group_id: u64,
        rect: [f64; 4],
    },
    PreviousTab,
    NextTab,
    ZoomIn,
    ZoomOut,
    /// Reset-to-100 click on the zoom indicator (D-02); host snaps anyway.
    SetZoom {
        percent: f64,
    },
    ToggleShortcuts,
    CloseShortcuts,
    AddressFocusChanged {
        focused: bool,
    },
    /// Balloon click: toggle the agent panel (normal windows only).
    TogglePanel,
    /// Summarize button click (host re-checks every guard).
    SummarizeClicked,
    /// Shield click: ad blocker on or off for the active tab's site.
    ToggleBlocker,
    /// Extension button click; `rect` is where it is in the toolbar.
    ExtensionClicked {
        id: String,
        rect: [f64; 4],
    },
    /// Puzzle-piece click: show the list that turns extensions on and off.
    ExtensionsMenu {
        rect: [f64; 4],
    },
    /// Downloads button click: show the recent downloads.
    DownloadsMenu {
        rect: [f64; 4],
    },
    /// Windows-only toolbar Menu button: open the application menu as a popup.
    AppMenu {
        rect: [f64; 4],
    },
    /// Drag the window from empty space in the tab strip or toolbar.
    DragWindow,
    /// Double-click on empty space in the tab strip or toolbar.
    TitlebarDoubleClick,
    /// Switch between tabs on top and tabs in the side column.
    ToggleTabLayout,
    /// Star button click or ⌘D: add or remove the active page's bookmark.
    ToggleBookmark,
    /// Show or hide the bookmarks bar (⌘⇧B).
    ToggleBookmarksBar,
    /// Expand or collapse the Bookmarks list in the side layout.
    SetBookmarksSideOpen {
        open: bool,
    },
    /// Open the Bookmarks manager section (⌘⌥B).
    OpenBookmarks,
    /// Open a bookmark by library id (host looks up and validates URL).
    BookmarkOpen {
        id: i64,
        new_tab: bool,
    },
    /// Open a native menu showing a bookmark folder's contents.
    BookmarkFolderMenu {
        id: i64,
        rect: [f64; 4],
    },
    /// Open a native menu showing overflowed root bookmarks.
    BookmarkOverflowMenu {
        ids: Vec<i64>,
        rect: [f64; 4],
    },
    /// Open a native right-click menu for a bookmark or folder.
    BookmarkContextMenu {
        id: i64,
        rect: [f64; 4],
    },
    OpenHistory,
    OpenDownloads,
    OpenSettings,
    /// Address-bar suggestions request (empty text closes the overlay).
    Suggest {
        id: u64,
        text: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PinInfo {
    pub title: String,
    pub favicon: Option<String>,
    pub host: String,
    pub away: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentGroupInfo {
    pub id: u64,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GroupInfo {
    pub id: u64,
    pub name: String,
    pub color: String,
    pub collapsed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TabInfo {
    pub id: u64,
    pub url: String,
    pub title: String,
    pub favicon: Option<String>,
    pub loading: bool,
    pub secure: bool,
    pub zoom: f64,
    pub can_go_back: bool,
    pub can_go_forward: bool,
    pub sleeping: bool,
    /// "user" | "agent" (D-01/D-05).
    pub owner: String,
    pub pin: Option<PinInfo>,
    pub group: Option<u64>,
    pub agent_group: Option<AgentGroupInfo>,
    pub waiting_approval: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShortcutRow {
    pub glyph: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BookmarkBarItem {
    pub id: i64,
    pub title: String,
    pub is_folder: bool,
    pub icon: Option<String>,
}

/// Host -> chrome events, pushed via `evaluate_script`.
/// `TabsChanged` is the full tab-strip snapshot (every tab); the legacy
/// per-field events mirror the *active* tab only (address bar, progress,
/// nav buttons) and are re-emitted on tab activation.
#[allow(clippy::enum_variant_names)] // variant names are the plan-mandated IPC contract
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChromeEvent {
    /// Window kind payload (Task 04-2): drives the .private chrome class
    /// and the Private pill. Sent once at build; JS also reads the initial
    /// `?private=1` URL param so the theme is correct before any event.
    WindowKindChanged {
        private: bool,
    },
    /// Native macOS full-screen state: hides traffic-light padding when true.
    WindowFullscreenChanged {
        fullscreen: bool,
    },
    /// Active tab bar placement (after narrow-window fallback).
    LayoutChanged {
        side: bool,
    },
    /// External-agent access pill state (D-09); resent on Ready.
    ExternalAccessChanged {
        on: bool,
    },
    TitleChanged {
        title: String,
    },
    /// `None` = load finished/stopped (hide bar, show reload).
    ProgressChanged {
        progress: Option<f64>,
    },
    FaviconChanged {
        url: Option<String>,
    },
    SecureStateChanged {
        secure: bool,
    },
    UrlChanged {
        url: String,
    },
    NavigationStateChanged {
        can_go_back: bool,
        can_go_forward: bool,
    },
    TabsChanged {
        tabs: Vec<TabInfo>,
        active_id: Option<u64>,
        groups: Vec<GroupInfo>,
        can_pin: bool,
    },
    StartRenameGroup {
        group_id: u64,
    },
    TabActivated {
        tab_id: u64,
    },
    ZoomChanged {
        zoom: f64,
    },
    CheatSheetOpened {
        rows: Vec<ShortcutRow>,
    },
    CheatSheetClosed,
    /// Agent panel open state (balloon pressed state).
    PanelOpenChanged {
        open: bool,
    },
    /// D-03 question waiting (balloon waiting dot + tooltip).
    PanelWaitingChanged {
        waiting: bool,
    },
    /// Summarize button state (aria-disabled + reason; never the
    /// disabled attribute, so the reason stays announced).
    SummarizeState {
        enabled: bool,
        reason: Option<String>,
    },
    /// Ad blocker on the active tab's site. `on: None` = nothing to block
    /// here, or the lists are not loaded yet.
    BlockerState {
        on: Option<bool>,
    },
    /// Downloads button: hidden until `any`; a bar while one runs.
    DownloadsState {
        any: bool,
        running: usize,
        progress: Option<f64>,
    },
    /// Address-bar star: hidden when the tab has no http/https page or in
    /// a private window; sent only when the state changes.
    BookmarkState {
        visible: bool,
        bookmarked: bool,
    },
    /// Bookmarks bar visibility and root items (no URLs sent to the UI).
    Bookmarks {
        visible: bool,
        items: Vec<BookmarkBarItem>,
    },
    /// Whether the collapsible Bookmarks list in the side layout is open.
    BookmarksSideOpen {
        open: bool,
    },
    /// Interface color theme and new-tab wallpaper (panel/chrome/page).
    Appearance {
        color_theme: String,
        wallpaper: String,
    },
    /// Address-bar suggestions answer; ignored if `id` is not the latest.
    Suggestions {
        id: u64,
        items: Vec<super::suggest::SuggestionItem>,
    },
    /// Buttons of the extensions that are on.
    #[cfg(target_os = "macos")]
    ExtensionsChanged {
        items: Vec<super::extensions::Button>,
    },
}

pub fn parse_command(body: &str) -> Option<ChromeCommand> {
    serde_json::from_str(body).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_variants_parse() {
        assert_eq!(
            parse_command(r#"{"type":"ready"}"#),
            Some(ChromeCommand::Ready)
        );
        assert_eq!(
            parse_command(r#"{"type":"navigate","input":"example.com"}"#),
            Some(ChromeCommand::Navigate {
                input: "example.com".into()
            })
        );
        assert_eq!(
            parse_command(r#"{"type":"reload"}"#),
            Some(ChromeCommand::Reload)
        );
        assert_eq!(
            parse_command(r#"{"type":"stop"}"#),
            Some(ChromeCommand::Stop)
        );
        assert_eq!(
            parse_command(r#"{"type":"close_tab","tab_id":3}"#),
            Some(ChromeCommand::CloseTab { tab_id: 3 })
        );
        assert_eq!(
            parse_command(r#"{"type":"move_tab","tab_id":2,"to_index":0}"#),
            Some(ChromeCommand::MoveTab {
                tab_id: 2,
                to_index: 0
            })
        );
        assert_eq!(
            parse_command(r#"{"type":"set_zoom","percent":150.0}"#),
            Some(ChromeCommand::SetZoom { percent: 150.0 })
        );
        assert_eq!(
            parse_command(r#"{"type":"drag_window"}"#),
            Some(ChromeCommand::DragWindow)
        );
        assert_eq!(
            parse_command(r#"{"type":"titlebar_double_click"}"#),
            Some(ChromeCommand::TitlebarDoubleClick)
        );
        assert_eq!(
            parse_command(r#"{"type":"toggle_tab_layout"}"#),
            Some(ChromeCommand::ToggleTabLayout)
        );
        assert_eq!(
            parse_command(r#"{"type":"suggest","id":7,"text":"rust"}"#),
            Some(ChromeCommand::Suggest {
                id: 7,
                text: "rust".into()
            })
        );
        assert_eq!(
            parse_command(r#"{"type":"bookmark_open","id":7,"new_tab":true}"#),
            Some(ChromeCommand::BookmarkOpen {
                id: 7,
                new_tab: true
            })
        );
        assert_eq!(
            parse_command(r#"{"type":"bookmark_folder_menu","id":3,"rect":[1,2,3,4]}"#),
            Some(ChromeCommand::BookmarkFolderMenu {
                id: 3,
                rect: [1.0, 2.0, 3.0, 4.0]
            })
        );
        assert_eq!(
            parse_command(r#"{"type":"bookmark_overflow_menu","ids":[4,5],"rect":[1,2,3,4]}"#),
            Some(ChromeCommand::BookmarkOverflowMenu {
                ids: vec![4, 5],
                rect: [1.0, 2.0, 3.0, 4.0]
            })
        );
        assert_eq!(
            parse_command(r#"{"type":"bookmark_context_menu","id":9,"rect":[1,2,0,0]}"#),
            Some(ChromeCommand::BookmarkContextMenu {
                id: 9,
                rect: [1.0, 2.0, 0.0, 0.0]
            })
        );
        assert_eq!(
            parse_command(r#"{"type":"toggle_bookmarks_bar"}"#),
            Some(ChromeCommand::ToggleBookmarksBar)
        );
        assert_eq!(
            parse_command(r#"{"type":"set_bookmarks_side_open","open":true}"#),
            Some(ChromeCommand::SetBookmarksSideOpen { open: true })
        );
        assert_eq!(
            parse_command(r#"{"type":"open_bookmarks"}"#),
            Some(ChromeCommand::OpenBookmarks)
        );
        assert_eq!(
            parse_command(r#"{"type":"pin_tab","tab_id":4}"#),
            Some(ChromeCommand::PinTab {
                tab_id: 4,
                to_index: None
            })
        );
        assert_eq!(
            parse_command(r#"{"type":"pin_tab","tab_id":4,"to_index":1}"#),
            Some(ChromeCommand::PinTab {
                tab_id: 4,
                to_index: Some(1)
            })
        );
        assert_eq!(
            parse_command(r#"{"type":"unpin_tab","tab_id":4,"to_index":2}"#),
            Some(ChromeCommand::UnpinTab {
                tab_id: 4,
                to_index: Some(2)
            })
        );
        assert_eq!(
            parse_command(r#"{"type":"toggle_pin_tab"}"#),
            Some(ChromeCommand::TogglePinTab)
        );
        assert_eq!(
            parse_command(r#"{"type":"return_to_pin","tab_id":4}"#),
            Some(ChromeCommand::ReturnToPin { tab_id: 4 })
        );
        assert_eq!(
            parse_command(r#"{"type":"move_to_group","tab_id":4,"group_id":2}"#),
            Some(ChromeCommand::MoveToGroup {
                tab_id: 4,
                group_id: 2
            })
        );
        assert_eq!(
            parse_command(r#"{"type":"ungroup_tab","tab_id":4}"#),
            Some(ChromeCommand::UngroupTab { tab_id: 4 })
        );
        assert_eq!(
            parse_command(r#"{"type":"rename_group","group_id":2,"name":"Work"}"#),
            Some(ChromeCommand::RenameGroup {
                group_id: 2,
                name: "Work".into()
            })
        );
        assert_eq!(
            parse_command(r#"{"type":"set_group_color","group_id":2,"color":"purple"}"#),
            Some(ChromeCommand::SetGroupColor {
                group_id: 2,
                color: "purple".into()
            })
        );
        assert_eq!(
            parse_command(r#"{"type":"toggle_group_collapsed","group_id":2}"#),
            Some(ChromeCommand::ToggleGroupCollapsed { group_id: 2 })
        );
        assert_eq!(
            parse_command(r#"{"type":"tab_context_menu","tab_id":4,"rect":[1,2,3,4]}"#),
            Some(ChromeCommand::TabContextMenu {
                tab_id: 4,
                rect: [1.0, 2.0, 3.0, 4.0]
            })
        );
        assert_eq!(
            parse_command(r#"{"type":"group_context_menu","group_id":2,"rect":[5,6,0,0]}"#),
            Some(ChromeCommand::GroupContextMenu {
                group_id: 2,
                rect: [5.0, 6.0, 0.0, 0.0]
            })
        );
    }

    #[test]
    fn unknown_or_malformed_rejected() {
        assert_eq!(parse_command(r#"{"type":"__pwned"}"#), None);
        assert_eq!(parse_command(r#"{"type":"navigate"}"#), None);
        assert_eq!(parse_command(r#"{"type":"close_tab"}"#), None);
        assert_eq!(parse_command(r#"{"type":"suggest","id":1}"#), None);
        assert_eq!(parse_command(r#"{"type":"suggest","text":"a"}"#), None);
        assert_eq!(parse_command(r#"{"type":"pin_tab"}"#), None);
        assert_eq!(
            parse_command(r#"{"type":"move_to_group","tab_id":1}"#),
            None
        );
        assert_eq!(
            parse_command(r#"{"type":"rename_group","group_id":1}"#),
            None
        );
        assert_eq!(
            parse_command(r#"{"type":"group_context_menu","group_id":1}"#),
            None
        );
        assert_eq!(parse_command("not json"), None);
        assert_eq!(parse_command(""), None);
    }

    #[test]
    fn events_round_trip() {
        let json = serde_json::to_string(&ChromeEvent::ProgressChanged {
            progress: Some(0.5),
        })
        .unwrap();
        assert_eq!(json, r#"{"type":"progress_changed","progress":0.5}"#);
        let json = serde_json::to_string(&ChromeEvent::TabActivated { tab_id: 3 }).unwrap();
        assert_eq!(json, r#"{"type":"tab_activated","tab_id":3}"#);
        let json =
            serde_json::to_string(&ChromeEvent::WindowFullscreenChanged { fullscreen: true })
                .unwrap();
        assert_eq!(
            json,
            r#"{"type":"window_fullscreen_changed","fullscreen":true}"#
        );
        let json = serde_json::to_string(&ChromeEvent::LayoutChanged { side: true }).unwrap();
        assert_eq!(json, r#"{"type":"layout_changed","side":true}"#);
        let json = serde_json::to_string(&ChromeEvent::BookmarkState {
            visible: true,
            bookmarked: false,
        })
        .unwrap();
        assert_eq!(
            json,
            r#"{"type":"bookmark_state","visible":true,"bookmarked":false}"#
        );
        let json = serde_json::to_string(&ChromeEvent::Bookmarks {
            visible: true,
            items: vec![BookmarkBarItem {
                id: 1,
                title: "Rust".into(),
                is_folder: false,
                icon: Some("https://rust-lang.org/favicon.ico".into()),
            }],
        })
        .unwrap();
        assert_eq!(
            json,
            r#"{"type":"bookmarks","visible":true,"items":[{"id":1,"title":"Rust","is_folder":false,"icon":"https://rust-lang.org/favicon.ico"}]}"#
        );
        let json = serde_json::to_string(&ChromeEvent::BookmarksSideOpen { open: true }).unwrap();
        assert_eq!(json, r#"{"type":"bookmarks_side_open","open":true}"#);
        let json = serde_json::to_string(&ChromeEvent::Suggestions {
            id: 4,
            items: vec![super::super::suggest::SuggestionItem {
                kind: super::super::suggest::SuggestionKind::Tab,
                title: "Rust".into(),
                url: "https://rust-lang.org/".into(),
                tab: Some(2),
            }],
        })
        .unwrap();
        assert_eq!(
            json,
            r#"{"type":"suggestions","id":4,"items":[{"kind":"tab","title":"Rust","url":"https://rust-lang.org/","tab":2}]}"#
        );
        let json = serde_json::to_string(&ChromeEvent::StartRenameGroup { group_id: 3 }).unwrap();
        assert_eq!(json, r#"{"type":"start_rename_group","group_id":3}"#);
        let json = serde_json::to_string(&ChromeEvent::TabsChanged {
            tabs: vec![TabInfo {
                id: 1,
                url: "https://other.example/".into(),
                title: "Other".into(),
                favicon: None,
                loading: false,
                secure: true,
                zoom: 100.0,
                can_go_back: false,
                can_go_forward: false,
                sleeping: false,
                owner: "user".into(),
                pin: Some(PinInfo {
                    title: "Pin".into(),
                    favicon: Some("https://pin.example/i.png".into()),
                    host: "pin.example".into(),
                    away: true,
                }),
                group: None,
                agent_group: None,
                waiting_approval: false,
            }],
            active_id: Some(1),
            groups: vec![GroupInfo {
                id: 2,
                name: "Work".into(),
                color: "blue".into(),
                collapsed: false,
            }],
            can_pin: true,
        })
        .unwrap();
        let parsed: ChromeEvent = serde_json::from_str(&json).unwrap();
        assert!(matches!(
            parsed,
            ChromeEvent::TabsChanged {
                active_id: Some(1),
                can_pin: true,
                ..
            }
        ));
    }

    #[test]
    fn app_menu_command_parses() {
        let cmd = parse_command(r#"{"type":"app_menu","rect":[10,20,30,40]}"#).unwrap();
        assert_eq!(
            cmd,
            ChromeCommand::AppMenu {
                rect: [10.0, 20.0, 30.0, 40.0],
            }
        );
    }
}
