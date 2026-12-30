//! The single shortcuts table (SHELL-06). Key handling (muda menu + tao
//! Command events) and the cheat-sheet both derive from `SHORTCUTS`:
//! nothing is advertised that is not in the table, and vice versa
//! (unit-tested, T-02-02: key handling is host-side only).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutAction {
    NewTab,
    CloseTab,
    FocusAddressBar,
    Reload,
    SwitchToTab(u8),
    PreviousTab,
    NextTab,
    ZoomIn,
    ZoomOut,
    ActualSize,
    /// Advertised in the table; wired in Plan 04 (WindowKind::Private).
    NewPrivateWindow,
    ToggleCheatSheet,
    SummarizeThisPage,
    ToggleAgentChat,
    ToggleTabLayout,
    ToggleBookmark,
    TogglePinTab,
    ToggleBookmarksBar,
    OpenBookmarks,
    OpenHistory,
    OpenDownloads,
    OpenSettings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shortcut {
    pub action: ShortcutAction,
    pub label: &'static str,
    pub glyph: &'static str,
}

const fn s(action: ShortcutAction, label: &'static str, glyph: &'static str) -> Shortcut {
    Shortcut {
        action,
        label,
        glyph,
    }
}

/// Exactly the UI-SPEC cheat-sheet rows. SwitchToTab(1..=9) is nine table
/// entries collapsing to the single "Tab 1–9 ⌘1…⌘9" cheat-sheet row.
pub const SHORTCUTS: &[Shortcut] = &[
    s(ShortcutAction::NewTab, "New Tab", "⌘T"),
    s(ShortcutAction::CloseTab, "Close Tab", "⌘W"),
    s(ShortcutAction::FocusAddressBar, "Address Bar", "⌘L"),
    s(ShortcutAction::Reload, "Reload", "⌘R"),
    s(ShortcutAction::SwitchToTab(1), "Tab 1–9", "⌘1"),
    s(ShortcutAction::SwitchToTab(2), "Tab 1–9", "⌘2"),
    s(ShortcutAction::SwitchToTab(3), "Tab 1–9", "⌘3"),
    s(ShortcutAction::SwitchToTab(4), "Tab 1–9", "⌘4"),
    s(ShortcutAction::SwitchToTab(5), "Tab 1–9", "⌘5"),
    s(ShortcutAction::SwitchToTab(6), "Tab 1–9", "⌘6"),
    s(ShortcutAction::SwitchToTab(7), "Tab 1–9", "⌘7"),
    s(ShortcutAction::SwitchToTab(8), "Tab 1–9", "⌘8"),
    s(ShortcutAction::SwitchToTab(9), "Tab 1–9", "⌘9"),
    s(ShortcutAction::PreviousTab, "Previous Tab", "⌘["),
    s(ShortcutAction::NextTab, "Next Tab", "⌘]"),
    s(ShortcutAction::ZoomIn, "Zoom In", "⌘+"),
    s(ShortcutAction::ZoomOut, "Zoom Out", "⌘−"),
    s(ShortcutAction::ActualSize, "Actual Size", "⌘0"),
    s(ShortcutAction::ToggleBookmark, "Bookmark This Page", "⌘D"),
    s(ShortcutAction::TogglePinTab, "Pin Tab", "⌘⇧D"),
    s(
        ShortcutAction::ToggleBookmarksBar,
        "Show Bookmarks Bar",
        "⌘⇧B",
    ),
    s(ShortcutAction::OpenBookmarks, "Manage Bookmarks", "⌘⌥B"),
    s(ShortcutAction::OpenHistory, "History", "⌘Y"),
    s(ShortcutAction::OpenDownloads, "Downloads", "⌘⇧J"),
    s(ShortcutAction::OpenSettings, "Settings", "⌘,"),
    s(
        ShortcutAction::NewPrivateWindow,
        "New Private Window",
        "⌘⇧N",
    ),
    s(
        ShortcutAction::SummarizeThisPage,
        "Summarize This Page",
        "⌘⇧S",
    ),
    s(ShortcutAction::ToggleAgentChat, "Agent Chat", "⌘⇧A"),
    s(ShortcutAction::ToggleTabLayout, "Tabs on the side", "⌘⇧L"),
    s(ShortcutAction::ToggleCheatSheet, "Keyboard Shortcuts", "⌘/"),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheatSheetRow {
    pub glyph: String,
    pub label: String,
}

/// Format a macOS shortcut glyph (e.g. `⌘⇧L`, `⌘1…⌘9`, `⌘⌥B`) for the
/// target platform. On macOS the glyph stays verbatim; on Windows `⌘` becomes
/// `Ctrl+`, `⇧` becomes `Shift+`, `⌥` becomes `Alt+`, and `−` becomes `-`.
pub fn format_glyph(glyph: &str, windows: bool) -> String {
    if !windows {
        return glyph.to_owned();
    }
    if glyph == "⌘1…⌘9" {
        return "Ctrl+1…9".into();
    }
    let mut out = String::with_capacity(glyph.len() + 8);
    for ch in glyph.chars() {
        match ch {
            '⌘' => out.push_str("Ctrl+"),
            '⇧' => out.push_str("Shift+"),
            '⌥' => out.push_str("Alt+"),
            '−' => out.push('-'),
            other => out.push(other),
        }
    }
    out
}

/// Replace every macOS shortcut glyph from `SHORTCUTS` inside `text` with its
/// Windows counterpart when `windows` is true. Longest glyphs match first so
/// `⌘⇧L` is replaced before `⌘L`.
pub fn replace_glyphs_for_platform(text: &str, windows: bool) -> String {
    if !windows || !text.contains('⌘') {
        return text.to_owned();
    }
    let mut pairs: Vec<(&'static str, String)> = SHORTCUTS
        .iter()
        .map(|sc| (sc.glyph, format_glyph(sc.glyph, true)))
        .collect();
    pairs.sort_by_key(|(mac, _)| std::cmp::Reverse(mac.len()));
    let mut out = text.to_owned();
    for (mac, win) in pairs {
        if out.contains(mac) {
            out = out.replace(mac, &win);
        }
    }
    out
}

/// Mapping of `(mac_glyph, win_glyph)` pairs derived from `SHORTCUTS`, sorted
/// longest-first for UI tooltip translation on Windows.
pub fn windows_glyph_pairs() -> Vec<(&'static str, String)> {
    let mut pairs: Vec<(&'static str, String)> = SHORTCUTS
        .iter()
        .map(|sc| (sc.glyph, format_glyph(sc.glyph, true)))
        .collect();
    pairs.sort_by_key(|(mac, _)| std::cmp::Reverse(mac.len()));
    pairs
}

/// Display rows derived from `SHORTCUTS` (the same data the key handler
/// executes): ⌘1…⌘9 collapse into one row at the position of ⌘1.
pub fn cheat_sheet_rows_for(windows: bool) -> Vec<CheatSheetRow> {
    let mut rows: Vec<CheatSheetRow> = Vec::new();
    for sc in SHORTCUTS {
        if matches!(sc.action, ShortcutAction::SwitchToTab(1)) {
            rows.push(CheatSheetRow {
                glyph: format_glyph("⌘1…⌘9", windows),
                label: crate::i18n::tr(sc.label).into(),
            });
        } else if matches!(sc.action, ShortcutAction::SwitchToTab(n) if n > 1) {
            continue;
        } else {
            rows.push(CheatSheetRow {
                glyph: format_glyph(sc.glyph, windows),
                label: crate::i18n::tr(sc.label).into(),
            });
        }
    }
    rows
}

/// Display rows derived from `SHORTCUTS` for the current platform.
pub fn cheat_sheet_rows() -> Vec<CheatSheetRow> {
    cheat_sheet_rows_for(cfg!(windows))
}

/// Host-side Command-key lookup. `key` is the unmodified character the
/// host mapped from the physical key (e.g. `t`, `9`, `[`, `+`, `/`).
/// Without the Command modifier nothing fires.
pub fn lookup(key: char, command: bool, shift: bool, alt: bool) -> Option<ShortcutAction> {
    if !command {
        return None;
    }
    if alt {
        let action = match key.to_ascii_lowercase() {
            'b' if !shift => ShortcutAction::OpenBookmarks,
            _ => return None,
        };
        return SHORTCUTS
            .iter()
            .any(|sc| sc.action == action)
            .then_some(action);
    }
    let action = match key.to_ascii_lowercase() {
        't' => {
            if shift {
                ShortcutAction::NewPrivateWindow
            } else {
                ShortcutAction::NewTab
            }
        }
        'n' if shift => return Some(ShortcutAction::NewPrivateWindow),
        'w' => ShortcutAction::CloseTab,
        'l' => {
            if shift {
                ShortcutAction::ToggleTabLayout
            } else {
                ShortcutAction::FocusAddressBar
            }
        }
        'r' => ShortcutAction::Reload,
        '1'..='9' => ShortcutAction::SwitchToTab(key as u8 - b'0'),
        '[' => ShortcutAction::PreviousTab,
        ']' => ShortcutAction::NextTab,
        '+' | '=' => ShortcutAction::ZoomIn,
        '-' | '_' => ShortcutAction::ZoomOut,
        '0' => ShortcutAction::ActualSize,
        'd' => {
            if shift {
                ShortcutAction::TogglePinTab
            } else {
                ShortcutAction::ToggleBookmark
            }
        }
        'b' if shift => ShortcutAction::ToggleBookmarksBar,
        'y' => ShortcutAction::OpenHistory,
        'j' if shift => ShortcutAction::OpenDownloads,
        ',' => ShortcutAction::OpenSettings,
        's' if shift => ShortcutAction::SummarizeThisPage,
        'a' if shift => ShortcutAction::ToggleAgentChat,
        '/' => ShortcutAction::ToggleCheatSheet,
        _ => return None,
    };
    // Every returned action must exist in the table.
    SHORTCUTS
        .iter()
        .any(|sc| sc.action == action)
        .then_some(action)
}

/// Decision for a Windows `AcceleratorKeyPressed` event.
#[cfg(any(windows, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsKeyDecision {
    /// Run this Lume shortcut (on key-down) and mark the WebView2 event handled.
    Action(ShortcutAction),
    /// Mark the WebView2 event handled without running an action (used for
    /// browser shortcuts that would bypass Lume, or key-up of a Lume shortcut).
    Block,
    /// Leave the event unhandled so the page or WebView2 receives it.
    PassToPage,
}

/// Modifier state snapshot for Windows key classification.
#[cfg(any(windows, test))]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WindowsModifiers {
    pub ctrl: bool,
    pub shift: bool,
    pub left_alt: bool,
    pub right_alt: bool,
    pub win: bool,
}

#[cfg(any(windows, test))]
impl WindowsModifiers {
    /// On Brazilian (ABNT2) and European keyboards, AltGr sets both Ctrl and
    /// right Alt (`VK_RMENU`). Never hijack AltGr combinations.
    pub fn is_alt_gr(self) -> bool {
        self.right_alt
    }
}

/// Map a Win32 virtual-key code (`VK_*`) to the unmodified character
/// `lookup` expects, or `'\t'` for `VK_TAB`.
#[cfg(any(windows, test))]
pub fn windows_vk_to_char(vk: u32, shift: bool) -> Option<char> {
    match vk {
        0x09 => Some('\t'),                             // VK_TAB
        0x30..=0x39 => Some((vk as u8) as char),        // '0'..='9'
        0x41..=0x5A => Some(((vk as u8) + 32) as char), // 'a'..='z'
        0x60 => Some('0'),                              // VK_NUMPAD0
        0x6B => Some('+'),                              // VK_ADD
        0x6D => Some('-'),                              // VK_SUBTRACT
        0x6F => Some('/'),                              // VK_DIVIDE
        0xBB => Some(if shift { '+' } else { '=' }),    // VK_OEM_PLUS
        0xBC => Some(','),                              // VK_OEM_COMMA
        0xBD => Some(if shift { '_' } else { '-' }),    // VK_OEM_MINUS
        0xBF | 0xC1 => Some('/'),                       // VK_OEM_2 | VK_ABNT_C1
        0xDB => Some('['),                              // VK_OEM_4
        0xDD => Some(']'),                              // VK_OEM_6
        _ => None,
    }
}

/// Classify a Windows WebView2 `AcceleratorKeyPressed` event.
///
/// - `is_key_down`: true for `KEY_DOWN` / `SYSTEM_KEY_DOWN`, false for `KEY_UP` / `SYSTEM_KEY_UP`.
/// - `cheat_open`: true when the keyboard-shortcuts overlay is open (Esc closes it).
/// - `devtools_enabled`: false in release builds (blocks F12 / Ctrl+Shift+I / Ctrl+Shift+C).
///
/// Pure function so the full matrix (shortcuts, AltGr, text editing, browser bypasses,
/// handled-once on key-down vs key-up) is unit-tested on both macOS and Windows.
#[cfg(any(windows, test))]
pub fn classify_windows_key(
    vk: u32,
    mods: WindowsModifiers,
    is_key_down: bool,
    cheat_open: bool,
    devtools_enabled: bool,
) -> WindowsKeyDecision {
    const VK_ESCAPE: u32 = 0x1B;
    const VK_DELETE: u32 = 0x2E;
    const VK_F12: u32 = 0x7B;

    // Never touch Win-key shortcuts or AltGr combinations (Ctrl + Right Alt).
    if mods.win || mods.is_alt_gr() {
        return WindowsKeyDecision::PassToPage;
    }

    // Escape closes the cheat-sheet overlay when open.
    if vk == VK_ESCAPE && cheat_open && !mods.ctrl && !mods.left_alt && !mods.shift {
        return if is_key_down {
            WindowsKeyDecision::Action(ShortcutAction::ToggleCheatSheet)
        } else {
            WindowsKeyDecision::Block
        };
    }

    // DevTools shortcuts are blocked in release builds.
    if !devtools_enabled {
        let is_devtools = (vk == VK_F12 && !mods.ctrl && !mods.left_alt)
            || (mods.ctrl && mods.shift && !mods.left_alt && matches!(vk, 0x49 | 0x43)); // I, C
        if is_devtools {
            return WindowsKeyDecision::Block;
        }
    }

    if !mods.ctrl {
        return WindowsKeyDecision::PassToPage;
    }

    // Back / forward tab with Ctrl+Tab and Ctrl+Shift+Tab.
    if vk == 0x09 && !mods.left_alt {
        let action = if mods.shift {
            ShortcutAction::PreviousTab
        } else {
            ShortcutAction::NextTab
        };
        return if is_key_down {
            WindowsKeyDecision::Action(action)
        } else {
            WindowsKeyDecision::Block
        };
    }

    // Standard shortcuts from the single table (Ctrl in place of Cmd, Left Alt in place of Option).
    if let Some(ch) = windows_vk_to_char(vk, mods.shift)
        && let Some(action) = lookup(ch, true, mods.shift, mods.left_alt)
    {
        // Note: `lookup('t', true, true, false)` returns NewPrivateWindow on macOS;
        // on Windows keep Ctrl+Shift+N as NewPrivateWindow and block Ctrl+Shift+T
        // so Edge does not try to reopen a closed tab outside Lume.
        if ch == 't' && mods.shift && !mods.left_alt {
            return WindowsKeyDecision::Block;
        }
        return if is_key_down {
            WindowsKeyDecision::Action(action)
        } else {
            WindowsKeyDecision::Block
        };
    }

    // Browser shortcuts that would bypass Lume (Edge new window, downloads, history,
    // favorites, clear data, open file). Text editing (Ctrl+C/V/X/A/Z), Ctrl+F,
    // and Ctrl+P stay with the page.
    let bypasses_lume = !mods.left_alt
        && ((!mods.shift && matches!(vk, 0x4E | 0x4A | 0x48 | 0x4F)) // Ctrl+N, J, H, O
            || (mods.shift && matches!(vk, 0x4F | 0x54 | VK_DELETE))); // Ctrl+Shift+O, T, Delete
    if bypasses_lume {
        return WindowsKeyDecision::Block;
    }

    WindowsKeyDecision::PassToPage
}

/// Whether a key pressed with a page focused acts on that page (D-11).
/// Scrolling, Esc, copy and app shortcuts only look at it. `key_code` is
/// the macOS virtual key code, `key` the character without modifiers.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn key_acts_on_page(
    key_code: u16,
    key: Option<char>,
    command: bool,
    shift: bool,
    alt: bool,
) -> bool {
    // Esc, Home, Page Up, End, Page Down, arrows.
    if matches!(key_code, 53 | 115 | 116 | 119 | 121 | 123..=126) {
        return false;
    }
    match key {
        // ⌘C/⌘A copy; ⌘Q/⌘H/⌘M are the system's.
        Some(c) if command => {
            lookup(c, true, shift, alt).is_none()
                && !(!alt && "caqhm".contains(c.to_ascii_lowercase()))
        }
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cheat_sheet_equals_ui_spec_rows_exactly() {
        let expected: Vec<(&str, &str)> = vec![
            ("⌘T", "New Tab"),
            ("⌘W", "Close Tab"),
            ("⌘L", "Address Bar"),
            ("⌘R", "Reload"),
            ("⌘1…⌘9", "Tab 1–9"),
            ("⌘[", "Previous Tab"),
            ("⌘]", "Next Tab"),
            ("⌘+", "Zoom In"),
            ("⌘−", "Zoom Out"),
            ("⌘0", "Actual Size"),
            ("⌘D", "Bookmark This Page"),
            ("⌘⇧D", "Pin Tab"),
            ("⌘⇧B", "Show Bookmarks Bar"),
            ("⌘⌥B", "Manage Bookmarks"),
            ("⌘Y", "History"),
            ("⌘⇧J", "Downloads"),
            ("⌘,", "Settings"),
            ("⌘⇧N", "New Private Window"),
            ("⌘⇧S", "Summarize This Page"),
            ("⌘⇧A", "Agent Chat"),
            ("⌘⇧L", "Tabs on the side"),
            ("⌘/", "Keyboard Shortcuts"),
        ];
        let rows = cheat_sheet_rows_for(false);
        let got: Vec<(&str, &str)> = rows
            .iter()
            .map(|r| (r.glyph.as_str(), r.label.as_str()))
            .collect();
        assert_eq!(got, expected);

        let win_rows = cheat_sheet_rows_for(true);
        assert_eq!(win_rows.len(), expected.len());
        assert!(win_rows.iter().all(|r| !r.glyph.contains('⌘')));
        assert!(
            win_rows
                .iter()
                .any(|r| r.glyph == "Ctrl+Shift+L" && r.label == "Tabs on the side")
        );
        assert!(
            win_rows
                .iter()
                .any(|r| r.glyph == "Ctrl+Alt+B" && r.label == "Manage Bookmarks")
        );
        assert!(
            win_rows
                .iter()
                .any(|r| r.glyph == "Ctrl+1…9" && r.label == "Tab 1–9")
        );
        assert_eq!(
            replace_glyphs_for_platform("Tabs on the side (⌘⇧L)", true),
            "Tabs on the side (Ctrl+Shift+L)"
        );
        assert_eq!(
            replace_glyphs_for_platform("Tabs on the side (⌘⇧L)", false),
            "Tabs on the side (⌘⇧L)"
        );
    }

    #[test]
    fn every_table_action_is_represented_in_rows() {
        // Tab 1–9 collapses 9 entries into 1 row; all others map 1:1.
        let switch_entries = SHORTCUTS
            .iter()
            .filter(|s| matches!(s.action, ShortcutAction::SwitchToTab(_)))
            .count();
        assert_eq!(switch_entries, 9);
        assert_eq!(
            cheat_sheet_rows().len(),
            SHORTCUTS.len() - switch_entries + 1
        );
        for sc in SHORTCUTS {
            if matches!(sc.action, ShortcutAction::SwitchToTab(_)) {
                assert!(cheat_sheet_rows().iter().any(|r| r.label == sc.label));
            } else {
                assert!(
                    cheat_sheet_rows()
                        .iter()
                        .any(|r| r.glyph == format_glyph(sc.glyph, cfg!(windows))
                            && r.label == sc.label),
                    "table entry {:?} missing from cheat-sheet rows",
                    sc.action
                );
            }
        }
    }

    #[test]
    fn windows_shortcut_classification_handles_once_altgr_and_editing() {
        use ShortcutAction::*;
        let ctrl = WindowsModifiers {
            ctrl: true,
            ..Default::default()
        };
        let ctrl_shift = WindowsModifiers {
            ctrl: true,
            shift: true,
            ..Default::default()
        };
        let ctrl_left_alt = WindowsModifiers {
            ctrl: true,
            left_alt: true,
            ..Default::default()
        };
        let alt_gr = WindowsModifiers {
            ctrl: true,
            right_alt: true,
            ..Default::default()
        };

        // Lume shortcuts fire on key-down and block (no second run) on key-up.
        assert_eq!(
            classify_windows_key(0x54, ctrl, true, false, false),
            WindowsKeyDecision::Action(NewTab)
        );
        assert_eq!(
            classify_windows_key(0x54, ctrl, false, false, false),
            WindowsKeyDecision::Block
        );
        assert_eq!(
            classify_windows_key(0x4C, ctrl_shift, true, false, false),
            WindowsKeyDecision::Action(ToggleTabLayout)
        );
        assert_eq!(
            classify_windows_key(0x4E, ctrl_shift, true, false, false),
            WindowsKeyDecision::Action(NewPrivateWindow)
        );
        assert_eq!(
            classify_windows_key(0x42, ctrl_left_alt, true, false, false),
            WindowsKeyDecision::Action(OpenBookmarks)
        );

        // Ctrl+Tab and Ctrl+Shift+Tab switch tabs.
        assert_eq!(
            classify_windows_key(0x09, ctrl, true, false, false),
            WindowsKeyDecision::Action(NextTab)
        );
        assert_eq!(
            classify_windows_key(0x09, ctrl_shift, true, false, false),
            WindowsKeyDecision::Action(PreviousTab)
        );
        assert_eq!(
            classify_windows_key(0x09, ctrl, false, false, false),
            WindowsKeyDecision::Block
        );

        // Text editing keys and Ctrl+P / Ctrl+F reach the page.
        for vk in [0x43, 0x56, 0x58, 0x41, 0x5A, 0x50, 0x46] {
            // C, V, X, A, Z, P, F
            assert_eq!(
                classify_windows_key(vk, ctrl, true, false, false),
                WindowsKeyDecision::PassToPage,
                "vk=0x{vk:02X}"
            );
        }
        // Ctrl+Shift+Z (redo) reaches the page.
        assert_eq!(
            classify_windows_key(0x5A, ctrl_shift, true, false, false),
            WindowsKeyDecision::PassToPage
        );

        // AltGr (Ctrl + Right Alt) always reaches the page on Brazilian & European keyboards.
        for vk in [0x51, 0x57, 0x45, 0x42, 0x31, 0x37, 0xDB, 0xDD, 0xBB, 0xBF] {
            assert_eq!(
                classify_windows_key(vk, alt_gr, true, false, false),
                WindowsKeyDecision::PassToPage,
                "AltGr vk=0x{vk:02X}"
            );
        }

        // Browser shortcuts that would bypass Lume are blocked.
        assert_eq!(
            classify_windows_key(0x4E, ctrl, true, false, false), // Ctrl+N
            WindowsKeyDecision::Block
        );
        assert_eq!(
            classify_windows_key(0x4A, ctrl, true, false, false), // Ctrl+J
            WindowsKeyDecision::Block
        );
        assert_eq!(
            classify_windows_key(0x48, ctrl, true, false, false), // Ctrl+H
            WindowsKeyDecision::Block
        );

        // DevTools blocked in release, allowed in debug.
        assert_eq!(
            classify_windows_key(0x7B, WindowsModifiers::default(), true, false, false),
            WindowsKeyDecision::Block
        );
        assert_eq!(
            classify_windows_key(0x49, ctrl_shift, true, false, false),
            WindowsKeyDecision::Block
        );
        assert_eq!(
            classify_windows_key(0x7B, WindowsModifiers::default(), true, false, true),
            WindowsKeyDecision::PassToPage
        );

        // Escape closes cheat sheet only when open.
        assert_eq!(
            classify_windows_key(0x1B, WindowsModifiers::default(), true, true, false),
            WindowsKeyDecision::Action(ToggleCheatSheet)
        );
        assert_eq!(
            classify_windows_key(0x1B, WindowsModifiers::default(), true, false, false),
            WindowsKeyDecision::PassToPage
        );
    }

    #[test]
    fn shortcut_table_has_no_duplicates() {
        let mut glyphs = std::collections::HashSet::new();
        let mut actions = Vec::new();
        for sc in SHORTCUTS {
            assert!(glyphs.insert(sc.glyph), "duplicate glyph: {}", sc.glyph);
            assert!(
                !actions.contains(&sc.action),
                "duplicate action: {:?}",
                sc.action
            );
            actions.push(sc.action);
        }
    }

    #[test]
    fn lookup_covers_the_table() {
        use ShortcutAction::*;
        assert_eq!(lookup('t', true, false, false), Some(NewTab));
        assert_eq!(lookup('w', true, false, false), Some(CloseTab));
        assert_eq!(lookup('l', true, false, false), Some(FocusAddressBar));
        assert_eq!(lookup('r', true, false, false), Some(Reload));
        assert_eq!(lookup('1', true, false, false), Some(SwitchToTab(1)));
        assert_eq!(lookup('9', true, false, false), Some(SwitchToTab(9)));
        assert_eq!(lookup('[', true, false, false), Some(PreviousTab));
        assert_eq!(lookup(']', true, false, false), Some(NextTab));
        assert_eq!(lookup('+', true, true, false), Some(ZoomIn));
        assert_eq!(lookup('-', true, false, false), Some(ZoomOut));
        assert_eq!(lookup('0', true, false, false), Some(ActualSize));
        assert_eq!(lookup('d', true, false, false), Some(ToggleBookmark));
        assert_eq!(lookup('d', true, true, false), Some(TogglePinTab));
        assert_eq!(lookup('d', true, false, true), None);
        assert_eq!(lookup('b', true, true, false), Some(ToggleBookmarksBar));
        assert_eq!(lookup('b', true, false, true), Some(OpenBookmarks));
        assert_eq!(lookup('b', true, false, false), None);
        assert_eq!(lookup('b', true, true, true), None);
        assert_eq!(lookup('y', true, false, false), Some(OpenHistory));
        assert_eq!(lookup('j', true, true, false), Some(OpenDownloads));
        assert_eq!(lookup('j', true, false, false), None);
        assert_eq!(lookup(',', true, false, false), Some(OpenSettings));
        assert_eq!(lookup('n', true, true, false), Some(NewPrivateWindow));
        assert_eq!(lookup('/', true, false, false), Some(ToggleCheatSheet));
        assert_eq!(lookup('s', true, true, false), Some(SummarizeThisPage));
        assert_eq!(lookup('a', true, true, false), Some(ToggleAgentChat));
        assert_eq!(lookup('l', true, true, false), Some(ToggleTabLayout));
        assert_eq!(lookup('s', true, false, false), None);
        assert_eq!(lookup('a', true, false, false), None);
    }

    #[test]
    fn typing_and_pasting_act_on_the_page_but_looking_does_not() {
        for (code, key, command, shift, alt, acts) in [
            (0, Some('a'), false, false, false, true),
            (36, Some('\r'), false, false, false, true),
            (9, Some('v'), true, false, false, true),
            (7, Some('x'), true, false, false, true),
            (36, Some('\r'), true, false, false, true),
            (0, None, false, false, false, true), // dead key
            (8, Some('c'), true, false, false, false),
            (18, Some('1'), true, false, false, false),
            (13, Some('w'), true, false, false, false),
            (12, Some('Q'), true, true, false, false),
            (11, Some('b'), true, true, false, false),
            (11, Some('b'), true, false, true, false),
            (125, Some('\u{f701}'), false, false, false, false),
            (121, None, false, false, false, false),
            (53, Some('\u{1b}'), false, false, false, false),
        ] {
            assert_eq!(
                key_acts_on_page(code, key, command, shift, alt),
                acts,
                "code {code} key {key:?} command {command} shift {shift} alt {alt}"
            );
        }
    }

    #[test]
    fn lookup_requires_command_and_ignores_unknown() {
        assert_eq!(lookup('t', false, false, false), None);
        assert_eq!(lookup('9', false, false, false), None);
        assert_eq!(lookup('x', true, false, false), None);
        assert_eq!(lookup('n', true, false, false), None);
        assert_eq!(lookup('t', true, false, true), None);
    }
}
