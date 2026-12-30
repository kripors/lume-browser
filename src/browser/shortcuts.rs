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

/// Display rows derived from `SHORTCUTS` (the same data the key handler
/// executes): ⌘1…⌘9 collapse into one row at the position of ⌘1.
pub fn cheat_sheet_rows() -> Vec<CheatSheetRow> {
    let mut rows: Vec<CheatSheetRow> = Vec::new();
    for sc in SHORTCUTS {
        if matches!(sc.action, ShortcutAction::SwitchToTab(1)) {
            rows.push(CheatSheetRow {
                glyph: "⌘1…⌘9".into(),
                label: crate::i18n::tr(sc.label).into(),
            });
        } else if matches!(sc.action, ShortcutAction::SwitchToTab(n) if n > 1) {
            continue;
        } else {
            rows.push(CheatSheetRow {
                glyph: sc.glyph.into(),
                label: crate::i18n::tr(sc.label).into(),
            });
        }
    }
    rows
}

/// Host-side Command-key lookup. `key` is the unmodified character the
/// host mapped from the physical key (e.g. `t`, `9`, `[`, `+`, `/`).
/// Without the Command modifier nothing fires.
pub fn lookup(key: char, command: bool, shift: bool) -> Option<ShortcutAction> {
    if !command {
        return None;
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
        'd' => ShortcutAction::ToggleBookmark,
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

/// Whether a key pressed with a page focused acts on that page (D-11).
/// Scrolling, Esc, copy and app shortcuts only look at it. `key_code` is
/// the macOS virtual key code, `key` the character without modifiers.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub fn key_acts_on_page(key_code: u16, key: Option<char>, command: bool, shift: bool) -> bool {
    // Esc, Home, Page Up, End, Page Down, arrows.
    if matches!(key_code, 53 | 115 | 116 | 119 | 121 | 123..=126) {
        return false;
    }
    match key {
        // ⌘C/⌘A copy; ⌘Q/⌘H/⌘M are the system's.
        Some(c) if command => {
            lookup(c, true, shift).is_none() && !"caqhm".contains(c.to_ascii_lowercase())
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
            ("⌘Y", "History"),
            ("⌘⇧J", "Downloads"),
            ("⌘,", "Settings"),
            ("⌘⇧N", "New Private Window"),
            ("⌘⇧S", "Summarize This Page"),
            ("⌘⇧A", "Agent Chat"),
            ("⌘⇧L", "Tabs on the side"),
            ("⌘/", "Keyboard Shortcuts"),
        ];
        let rows = cheat_sheet_rows();
        let got: Vec<(&str, &str)> = rows
            .iter()
            .map(|r| (r.glyph.as_str(), r.label.as_str()))
            .collect();
        assert_eq!(got, expected);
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
                        .any(|r| r.glyph == sc.glyph && r.label == sc.label),
                    "table entry {:?} missing from cheat-sheet rows",
                    sc.action
                );
            }
        }
    }

    #[test]
    fn lookup_covers_the_table() {
        use ShortcutAction::*;
        assert_eq!(lookup('t', true, false), Some(NewTab));
        assert_eq!(lookup('w', true, false), Some(CloseTab));
        assert_eq!(lookup('l', true, false), Some(FocusAddressBar));
        assert_eq!(lookup('r', true, false), Some(Reload));
        assert_eq!(lookup('1', true, false), Some(SwitchToTab(1)));
        assert_eq!(lookup('9', true, false), Some(SwitchToTab(9)));
        assert_eq!(lookup('[', true, false), Some(PreviousTab));
        assert_eq!(lookup(']', true, false), Some(NextTab));
        assert_eq!(lookup('+', true, true), Some(ZoomIn));
        assert_eq!(lookup('-', true, false), Some(ZoomOut));
        assert_eq!(lookup('0', true, false), Some(ActualSize));
        assert_eq!(lookup('d', true, false), Some(ToggleBookmark));
        assert_eq!(lookup('y', true, false), Some(OpenHistory));
        assert_eq!(lookup('j', true, true), Some(OpenDownloads));
        assert_eq!(lookup('j', true, false), None);
        assert_eq!(lookup(',', true, false), Some(OpenSettings));
        assert_eq!(lookup('n', true, true), Some(NewPrivateWindow));
        assert_eq!(lookup('/', true, false), Some(ToggleCheatSheet));
        assert_eq!(lookup('s', true, true), Some(SummarizeThisPage));
        assert_eq!(lookup('a', true, true), Some(ToggleAgentChat));
        assert_eq!(lookup('l', true, true), Some(ToggleTabLayout));
        assert_eq!(lookup('s', true, false), None);
        assert_eq!(lookup('a', true, false), None);
    }

    #[test]
    fn typing_and_pasting_act_on_the_page_but_looking_does_not() {
        for (code, key, command, shift, acts) in [
            (0, Some('a'), false, false, true),
            (36, Some('\r'), false, false, true),
            (9, Some('v'), true, false, true),
            (7, Some('x'), true, false, true),
            (36, Some('\r'), true, false, true),
            (0, None, false, false, true), // dead key
            (8, Some('c'), true, false, false),
            (18, Some('1'), true, false, false),
            (13, Some('w'), true, false, false),
            (12, Some('Q'), true, true, false),
            (125, Some('\u{f701}'), false, false, false),
            (121, None, false, false, false),
            (53, Some('\u{1b}'), false, false, false),
        ] {
            assert_eq!(
                key_acts_on_page(code, key, command, shift),
                acts,
                "code {code} key {key:?} command {command}"
            );
        }
    }

    #[test]
    fn lookup_requires_command_and_ignores_unknown() {
        assert_eq!(lookup('t', false, false), None);
        assert_eq!(lookup('9', false, false), None);
        assert_eq!(lookup('x', true, false), None);
        assert_eq!(lookup('n', true, false), None);
    }
}
