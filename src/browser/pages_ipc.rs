//! Lume page wire types (06-CONTRACT.md). Same shape as `panel_ipc.rs`:
//! internally tagged serde enums; unknown or malformed messages are dropped.

use serde::{Deserialize, Serialize};

use super::settings::Settings;
use crate::acp::keychain::SecretKey;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Section {
    History,
    Bookmarks,
    Downloads,
    Settings,
}

impl Section {
    pub fn key(self) -> &'static str {
        match self {
            Section::History => "history",
            Section::Bookmarks => "bookmarks",
            Section::Downloads => "downloads",
            Section::Settings => "settings",
        }
    }

    pub fn from_key(key: &str) -> Option<Self> {
        [
            Self::History,
            Self::Bookmarks,
            Self::Downloads,
            Self::Settings,
        ]
        .into_iter()
        .find(|s| s.key() == key)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadAction {
    Open,
    Reveal,
    Cancel,
    Remove,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClearWhat {
    History,
    Cookies,
    Cache,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClearPeriod {
    Hour,
    Day,
    Week,
    Month,
    All,
    #[serde(other)]
    Unknown,
}

/// Page -> host commands.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum PageCommand {
    Ready,
    Open {
        url: String,
        new_tab: bool,
    },
    HistoryQuery {
        query: String,
        before: Option<i64>,
    },
    HistoryDelete {
        id: i64,
    },
    BookmarksGet,
    BookmarkSave {
        id: Option<i64>,
        parent: Option<i64>,
        title: String,
        url: Option<String>,
    },
    BookmarkMove {
        id: i64,
        parent: Option<i64>,
        index: i64,
    },
    BookmarkDelete {
        id: i64,
    },
    BookmarksImport,
    DownloadAction {
        id: i64,
        action: DownloadAction,
    },
    DownloadsClear,
    SettingsSet {
        key: String,
        value: serde_json::Value,
    },
    ChooseDownloadDir,
    SitesGet,
    SiteDelete {
        site: String,
    },
    ClearData {
        what: Vec<ClearWhat>,
        period: ClearPeriod,
    },
    ExtensionSet {
        id: String,
        on: bool,
    },
    ApiConnectionSave {
        id: Option<String>,
        name: String,
        base_url: String,
        model: String,
        #[serde(default)]
        key: Option<SecretKey>,
        #[serde(default)]
        clear_key: bool,
    },
    ApiConnectionDelete {
        id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HistoryItem {
    pub id: i64,
    pub url: String,
    pub title: String,
    pub at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BookmarkItem {
    pub id: i64,
    pub parent: Option<i64>,
    pub title: String,
    pub url: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DownloadItem {
    pub id: i64,
    pub name: String,
    pub url: String,
    pub state: String,
    pub received: i64,
    pub total: Option<i64>,
    pub at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExtensionItem {
    pub id: String,
    pub name: String,
    pub on: bool,
    pub busy: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentItem {
    pub id: String,
    pub name: String,
    pub found: bool,
}

/// API connection summary sent to the Settings page. Never includes the key,
/// only `has_key`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiConnectionItem {
    pub id: String,
    pub name: String,
    pub base_url: String,
    pub model: String,
    pub has_key: bool,
}

/// Host -> page events, delivered as `window.__lume_receive(event)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum PageEvent {
    Section {
        name: Section,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        anchor: Option<String>,
    },
    Appearance {
        color_theme: String,
        wallpaper: String,
    },
    History {
        query: String,
        before: Option<i64>,
        items: Vec<HistoryItem>,
        more: bool,
    },
    HistoryChanged,
    Bookmarks {
        items: Vec<BookmarkItem>,
    },
    ImportDone {
        added: usize,
        error: Option<String>,
    },
    Downloads {
        items: Vec<DownloadItem>,
    },
    Settings {
        values: Settings,
        download_dir_shown: String,
        extensions: Vec<ExtensionItem>,
        agents: Vec<AgentItem>,
        api_connections: Vec<ApiConnectionItem>,
    },
    ApiConnectionResult {
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        #[serde(default)]
        origin_changed: bool,
        #[serde(default)]
        key_cleared: bool,
    },
    Sites {
        items: Vec<String>,
    },
    DataCleared {
        ok: bool,
    },
}

pub fn parse_command(body: &str) -> Option<PageCommand> {
    serde_json::from_str(body).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commands_round_trip() {
        let cases = [
            (r#"{"type":"ready"}"#, PageCommand::Ready),
            (
                r#"{"type":"open","url":"https://example.com/","new_tab":true}"#,
                PageCommand::Open {
                    url: "https://example.com/".into(),
                    new_tab: true,
                },
            ),
            (
                r#"{"type":"history_query","query":"rust","before":null}"#,
                PageCommand::HistoryQuery {
                    query: "rust".into(),
                    before: None,
                },
            ),
            (
                r#"{"type":"history_query","query":"","before":123}"#,
                PageCommand::HistoryQuery {
                    query: String::new(),
                    before: Some(123),
                },
            ),
            (
                r#"{"type":"history_delete","id":7}"#,
                PageCommand::HistoryDelete { id: 7 },
            ),
            (r#"{"type":"bookmarks_get"}"#, PageCommand::BookmarksGet),
            (
                r#"{"type":"bookmark_save","id":null,"parent":3,"title":"T","url":null}"#,
                PageCommand::BookmarkSave {
                    id: None,
                    parent: Some(3),
                    title: "T".into(),
                    url: None,
                },
            ),
            (
                r#"{"type":"bookmark_move","id":2,"parent":null,"index":0}"#,
                PageCommand::BookmarkMove {
                    id: 2,
                    parent: None,
                    index: 0,
                },
            ),
            (
                r#"{"type":"bookmark_delete","id":2}"#,
                PageCommand::BookmarkDelete { id: 2 },
            ),
            (
                r#"{"type":"bookmarks_import"}"#,
                PageCommand::BookmarksImport,
            ),
            (
                r#"{"type":"download_action","id":4,"action":"reveal"}"#,
                PageCommand::DownloadAction {
                    id: 4,
                    action: DownloadAction::Reveal,
                },
            ),
            (r#"{"type":"downloads_clear"}"#, PageCommand::DownloadsClear),
            (
                r#"{"type":"settings_set","key":"theme","value":"dark"}"#,
                PageCommand::SettingsSet {
                    key: "theme".into(),
                    value: serde_json::json!("dark"),
                },
            ),
            (
                r#"{"type":"choose_download_dir"}"#,
                PageCommand::ChooseDownloadDir,
            ),
            (r#"{"type":"sites_get"}"#, PageCommand::SitesGet),
            (
                r#"{"type":"site_delete","site":"example.com"}"#,
                PageCommand::SiteDelete {
                    site: "example.com".into(),
                },
            ),
            (
                r#"{"type":"clear_data","what":["history","cache"],"period":"week"}"#,
                PageCommand::ClearData {
                    what: vec![ClearWhat::History, ClearWhat::Cache],
                    period: ClearPeriod::Week,
                },
            ),
            (
                r#"{"type":"extension_set","id":"abc","on":true}"#,
                PageCommand::ExtensionSet {
                    id: "abc".into(),
                    on: true,
                },
            ),
        ];
        for (body, expected) in cases {
            assert_eq!(parse_command(body), Some(expected), "body={body}");
        }
    }

    #[test]
    fn unknown_clear_values_parse_as_unknown_for_ok_false() {
        assert_eq!(
            parse_command(r#"{"type":"clear_data","what":["history","weird"],"period":"all"}"#),
            Some(PageCommand::ClearData {
                what: vec![ClearWhat::History, ClearWhat::Unknown],
                period: ClearPeriod::All,
            })
        );
        assert_eq!(
            parse_command(r#"{"type":"clear_data","what":["cache"],"period":"decade"}"#),
            Some(PageCommand::ClearData {
                what: vec![ClearWhat::Cache],
                period: ClearPeriod::Unknown,
            })
        );
    }

    #[test]
    fn unknown_types_wrong_fields_and_extra_fields_rejected() {
        for body in [
            r#"{"type":"__pwned"}"#,
            r#"{"type":"navigate","input":"x"}"#,
            r#"{"type":"history_query","query":"x","before":"no"}"#,
            r#"{"type":"history_query"}"#,
            r#"{"type":"history_delete","id":"7"}"#,
            r#"{"type":"open","url":"https://x/","new_tab":true,"extra":1}"#,
            r#"{"type":"bookmark_move","id":1,"parent":null,"index":"0"}"#,
            r#"{"type":"download_action","id":1,"action":"delete"}"#,
            "not json",
            "",
        ] {
            assert_eq!(parse_command(body), None, "body={body}");
        }
    }

    #[test]
    fn events_have_contract_shapes() {
        let json = serde_json::to_string(&PageEvent::Section {
            name: Section::Bookmarks,
            anchor: None,
        })
        .unwrap();
        assert_eq!(json, r#"{"type":"section","name":"bookmarks"}"#);
        let json = serde_json::to_string(&PageEvent::Section {
            name: Section::Settings,
            anchor: Some("agent".into()),
        })
        .unwrap();
        assert_eq!(
            json,
            r#"{"type":"section","name":"settings","anchor":"agent"}"#
        );
        let json = serde_json::to_string(&PageEvent::Appearance {
            color_theme: "forest".into(),
            wallpaper: "mist".into(),
        })
        .unwrap();
        assert_eq!(
            json,
            r#"{"type":"appearance","color_theme":"forest","wallpaper":"mist"}"#
        );
        let json = serde_json::to_string(&PageEvent::HistoryChanged).unwrap();
        assert_eq!(json, r#"{"type":"history_changed"}"#);
        let json = serde_json::to_string(&PageEvent::ImportDone {
            added: 2,
            error: None,
        })
        .unwrap();
        assert_eq!(json, r#"{"type":"import_done","added":2,"error":null}"#);
        let json = serde_json::to_string(&PageEvent::History {
            query: "q".into(),
            before: Some(9),
            items: vec![HistoryItem {
                id: 1,
                url: "https://x/".into(),
                title: "X".into(),
                at: 5,
            }],
            more: true,
        })
        .unwrap();
        assert_eq!(
            json,
            r#"{"type":"history","query":"q","before":9,"items":[{"id":1,"url":"https://x/","title":"X","at":5}],"more":true}"#
        );
        let json = serde_json::to_string(&PageEvent::Downloads {
            items: vec![DownloadItem {
                id: 1,
                name: "a".into(),
                url: "https://x/a".into(),
                state: "running".into(),
                received: 3,
                total: None,
                at: 6,
            }],
        })
        .unwrap();
        assert_eq!(
            json,
            r#"{"type":"downloads","items":[{"id":1,"name":"a","url":"https://x/a","state":"running","received":3,"total":null,"at":6}]}"#
        );
        let json = serde_json::to_string(&PageEvent::DataCleared { ok: true }).unwrap();
        assert_eq!(json, r#"{"type":"data_cleared","ok":true}"#);
    }

    #[test]
    fn api_connection_commands_and_redacted_debug_and_settings_event() {
        let cmd = parse_command(
            r#"{"type":"api_connection_save","id":null,"name":"Go","base_url":"https://opencode.ai/inference/go/openai/v1","model":"","key":"sk-secret-page-cmd"}"#,
        )
        .expect("api_connection_save parses");
        let dbg = format!("{cmd:?}");
        assert!(
            !dbg.contains("sk-secret-page-cmd"),
            "leaked in Debug: {dbg}"
        );
        assert!(dbg.contains("REDACTED"), "{dbg}");

        assert_eq!(
            parse_command(r#"{"type":"api_connection_delete","id":"api-1"}"#),
            Some(PageCommand::ApiConnectionDelete { id: "api-1".into() })
        );

        let ev = PageEvent::Settings {
            values: Settings::default(),
            download_dir_shown: String::new(),
            extensions: vec![],
            agents: vec![],
            api_connections: vec![ApiConnectionItem {
                id: "api-550e8400-e29b-41d4-a716-446655440000".into(),
                name: "Go".into(),
                base_url: "https://opencode.ai/inference/go/openai/v1".into(),
                model: "deepseek-v4.1-flash".into(),
                has_key: true,
            }],
        };
        let wire = serde_json::to_string(&ev).unwrap();
        assert!(wire.contains(r#""has_key":true"#), "{wire}");
        assert!(!wire.contains(r#""key":"#), "{wire}");
    }
}
