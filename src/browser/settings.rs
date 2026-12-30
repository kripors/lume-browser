//! User settings, stored as one JSON object. Each key is validated on its
//! own, so a broken value never takes the other settings down with it.

use std::path::Path;

use serde::{Deserialize, Deserializer, Serialize};
use url::{Host, Url};

const MAX_SITES: usize = 500;
const MAX_TEXT_CHARS: usize = 200;

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Settings {
    pub search_engine: String,
    pub theme: String,
    pub tabs_side: bool,
    pub reopen_tabs: bool,
    pub color_theme: String,
    pub wallpaper: String,
    pub sleep_minutes: i64,
    pub never_sleep: Vec<String>,
    pub agent: String,
    pub block_ads: bool,
    pub ads_allowed_sites: Vec<String>,
    pub block_autoplay: bool,
    pub cookies_blocked_sites: Vec<String>,
    pub download_dir: String,
    pub ask_where_to_save: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            search_engine: "google".into(),
            theme: "system".into(),
            tabs_side: false,
            reopen_tabs: true,
            color_theme: "lume".into(),
            wallpaper: String::new(),
            sleep_minutes: 10,
            never_sleep: Vec::new(),
            agent: "claude".into(),
            block_ads: true,
            ads_allowed_sites: Vec::new(),
            block_autoplay: false,
            cookies_blocked_sites: Vec::new(),
            download_dir: String::new(),
            ask_where_to_save: false,
        }
    }
}

impl<'de> Deserialize<'de> for Settings {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        let mut settings = Self::default();
        if let serde_json::Value::Object(map) = value {
            for (key, value) in map {
                settings.set(&key, value);
            }
        }
        Ok(settings)
    }
}

impl Settings {
    /// Apply one value from the page. Returns false and changes nothing if
    /// the key, type, range or value is not allowed.
    pub fn set(&mut self, key: &str, value: serde_json::Value) -> bool {
        match key {
            "search_engine" => set_choice(
                &mut self.search_engine,
                value,
                &["google", "duckduckgo", "bing", "brave"],
            ),
            "theme" => set_choice(&mut self.theme, value, &["system", "light", "dark"]),
            "tabs_side" => set_bool(&mut self.tabs_side, value),
            "reopen_tabs" => set_bool(&mut self.reopen_tabs, value),
            "color_theme" => set_text(&mut self.color_theme, value),
            "wallpaper" => set_text(&mut self.wallpaper, value),
            "sleep_minutes" => {
                let Some(minutes) = value.as_i64() else {
                    return false;
                };
                if !(0..=1440).contains(&minutes) {
                    return false;
                }
                self.sleep_minutes = minutes;
                true
            }
            "never_sleep" => set_sites(&mut self.never_sleep, value),
            "agent" => set_choice(&mut self.agent, value, &["claude", "codex", "opencode"]),
            "block_ads" => set_bool(&mut self.block_ads, value),
            "ads_allowed_sites" => set_sites(&mut self.ads_allowed_sites, value),
            "block_autoplay" => set_bool(&mut self.block_autoplay, value),
            "cookies_blocked_sites" => set_sites(&mut self.cookies_blocked_sites, value),
            "download_dir" => {
                let serde_json::Value::String(dir) = value else {
                    return false;
                };
                if !dir.is_empty() && (dir.contains('\0') || !Path::new(&dir).is_absolute()) {
                    return false;
                }
                self.download_dir = dir;
                true
            }
            "ask_where_to_save" => set_bool(&mut self.ask_where_to_save, value),
            _ => false,
        }
    }
}

fn set_choice(slot: &mut String, value: serde_json::Value, choices: &[&str]) -> bool {
    let serde_json::Value::String(choice) = value else {
        return false;
    };
    if !choices.contains(&choice.as_str()) {
        return false;
    }
    *slot = choice;
    true
}

fn set_bool(slot: &mut bool, value: serde_json::Value) -> bool {
    let serde_json::Value::Bool(on) = value else {
        return false;
    };
    *slot = on;
    true
}

fn set_text(slot: &mut String, value: serde_json::Value) -> bool {
    let serde_json::Value::String(text) = value else {
        return false;
    };
    if text.chars().count() > MAX_TEXT_CHARS {
        return false;
    }
    *slot = text;
    true
}

fn set_sites(slot: &mut Vec<String>, value: serde_json::Value) -> bool {
    let serde_json::Value::Array(items) = value else {
        return false;
    };
    let mut sites = Vec::with_capacity(items.len());
    for item in items {
        let serde_json::Value::String(text) = item else {
            return false;
        };
        let Some(normal) = site(&text) else {
            return false;
        };
        sites.push(normal);
    }
    sites.sort();
    sites.dedup();
    if sites.len() > MAX_SITES {
        return false;
    }
    *slot = sites;
    true
}

/// Strip a leading `www.` only when the remainder still contains a dot,
/// so `www.com` stays `www.com` instead of collapsing to the bare TLD `com`.
pub(crate) fn strip_www(host: &str) -> &str {
    match host.strip_prefix("www.") {
        Some(rest) if rest.contains('.') => rest,
        _ => host,
    }
}

/// A site is a lower-case host without scheme, port, path or leading `www.`.
pub fn site(input: &str) -> Option<String> {
    let s = input.trim();
    if s.is_empty() || s.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return None;
    }
    let lower = s.to_ascii_lowercase();
    let target = if lower.starts_with("http://") || lower.starts_with("https://") {
        s.to_string()
    } else if s.contains("://") {
        return None;
    } else {
        let looks_like_scheme = s
            .split(['/', '?', '#'])
            .next()
            .and_then(|head| {
                let colon = head.find(':')?;
                let scheme = &head[..colon];
                let rest = &head[colon + 1..];
                let host_port = scheme.starts_with('[')
                    || ((scheme.eq_ignore_ascii_case("localhost") || scheme.contains('.'))
                        && !rest.is_empty()
                        && rest.chars().all(|c| c.is_ascii_digit()));
                Some(
                    !host_port
                        && scheme
                            .chars()
                            .next()
                            .is_some_and(|c| c.is_ascii_alphabetic())
                        && scheme
                            .chars()
                            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')),
                )
            })
            .unwrap_or(false);
        if looks_like_scheme {
            return None;
        }
        format!("https://{s}")
    };
    let url = Url::parse(&target).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    if !url.username().is_empty() || url.password().is_some() {
        return None;
    }
    let host = match url.host()? {
        Host::Domain(domain) => {
            if domain != "localhost" {
                if !domain.contains('.') {
                    return None;
                }
                if !domain
                    .split('.')
                    .all(|label| !label.is_empty() && label.len() <= 63)
                {
                    return None;
                }
            }
            domain.to_string()
        }
        Host::Ipv4(_) | Host::Ipv6(_) => url.host_str()?.to_ascii_lowercase(),
    };
    let host = strip_www(&host).to_string();
    if host.is_empty() {
        return None;
    }
    Some(host)
}

/// A missing or broken file gives the defaults.
pub fn load(path: &Path) -> Settings {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str::<Settings>(&text).ok())
        .unwrap_or_default()
}

/// Load `settings_path`, or move the old `layout.txt` and blocker exception
/// list into it once. Old files are removed only after the new file was
/// written; if writing fails they stay for the next try.
pub fn load_or_migrate(
    settings_path: &Path,
    legacy_layout: &Path,
    legacy_adblock_off: &Path,
) -> Settings {
    if settings_path.exists() {
        return load(settings_path);
    }
    let mut settings = Settings::default();
    match std::fs::read_to_string(legacy_layout) {
        Ok(text) => settings.tabs_side = text.trim() == "side",
        Err(_) => settings.tabs_side = false,
    }
    let mut sites = Vec::new();
    if let Ok(text) = std::fs::read_to_string(legacy_adblock_off) {
        for line in text.lines() {
            if let Some(site) = site(line) {
                sites.push(site);
            }
        }
    }
    sites.sort();
    sites.dedup();
    sites.truncate(MAX_SITES);
    settings.ads_allowed_sites = sites;
    match save(settings_path, &settings) {
        Ok(()) => {
            let _ = std::fs::remove_file(legacy_layout);
            let _ = std::fs::remove_file(legacy_adblock_off);
        }
        Err(e) => tracing::warn!("settings not saved after moving old files: {e}"),
    }
    settings
}

/// Write a temporary file next to the target, then rename it over the target.
pub fn save(path: &Path, settings: &Settings) -> std::io::Result<()> {
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty());
    if let Some(parent) = parent {
        std::fs::create_dir_all(parent)?;
    }
    let folder = parent.unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "settings.json".into());
    let temp = folder.join(format!(".{name}.tmp-{}", uuid::Uuid::new_v4()));
    let bytes =
        serde_json::to_vec_pretty(settings).map_err(|e| std::io::Error::other(e.to_string()))?;
    let result = (|| {
        use std::io::Write;
        let mut file = std::fs::File::create(&temp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        std::fs::rename(&temp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_dir() -> std::path::PathBuf {
        std::env::temp_dir().join(format!("lume-settings-{}", uuid::Uuid::new_v4()))
    }

    #[test]
    fn defaults_match_the_contract() {
        let s = Settings::default();
        assert_eq!(s.search_engine, "google");
        assert_eq!(s.theme, "system");
        assert!(!s.tabs_side);
        assert!(s.reopen_tabs);
        assert_eq!(s.color_theme, "lume");
        assert!(s.wallpaper.is_empty());
        assert_eq!(s.sleep_minutes, 10);
        assert!(s.never_sleep.is_empty());
        assert_eq!(s.agent, "claude");
        assert!(s.block_ads);
        assert!(s.ads_allowed_sites.is_empty());
        assert!(!s.block_autoplay);
        assert!(s.cookies_blocked_sites.is_empty());
        assert!(s.download_dir.is_empty());
        assert!(!s.ask_where_to_save);
        let value = serde_json::to_value(&s).unwrap();
        let keys = value
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(keys.len(), 15);
    }

    #[test]
    fn load_missing_broken_or_partial() {
        let dir = temp_dir();
        let path = dir.join("settings.json");
        assert_eq!(load(&path), Settings::default());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, "{ not json").unwrap();
        assert_eq!(load(&path), Settings::default());
        std::fs::write(&path, "[1,2,3]").unwrap();
        assert_eq!(load(&path), Settings::default());
        std::fs::write(
            &path,
            json!({
                "theme": "dark",
                "tabs_side": true,
                "sleep_minutes": 99999,
                "search_engine": "yahoo",
                "unknown_key": 1
            })
            .to_string(),
        )
        .unwrap();
        let s = load(&path);
        assert_eq!(s.theme, "dark");
        assert!(s.tabs_side);
        assert_eq!(s.sleep_minutes, 10);
        assert_eq!(s.search_engine, "google");
        assert!(s.reopen_tabs);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn save_round_trips_and_leaves_no_temp_file() {
        let dir = temp_dir();
        let path = dir.join("nested").join("settings.json");
        let mut s = Settings::default();
        assert!(s.set("theme", json!("light")));
        assert!(s.set(
            "never_sleep",
            json!(["https://www.Example.com/x", "localhost:3000"])
        ));
        save(&path, &s).unwrap();
        assert_eq!(load(&path), s);
        let names = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(names, vec!["settings.json"]);
        let mut s2 = s.clone();
        assert!(s2.set("sleep_minutes", json!(0)));
        save(&path, &s2).unwrap();
        assert_eq!(load(&path), s2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn set_validates_keys_types_ranges_and_choices() {
        let mut s = Settings::default();
        let before = s.clone();
        assert!(!s.set("nope", json!(1)));
        assert!(!s.set("search_engine", json!("yahoo")));
        assert!(!s.set("search_engine", json!(1)));
        assert!(!s.set("theme", json!("blue")));
        assert!(!s.set("tabs_side", json!("yes")));
        assert!(!s.set("sleep_minutes", json!(-1)));
        assert!(!s.set("sleep_minutes", json!(1441)));
        assert!(!s.set("sleep_minutes", json!(10.5)));
        assert!(!s.set("sleep_minutes", json!("10")));
        assert!(!s.set("download_dir", json!("relative/path")));
        assert!(!s.set("download_dir", json!(42)));
        assert!(!s.set("wallpaper", json!("x".repeat(201))));
        assert!(!s.set("color_theme", json!("x".repeat(201))));
        assert!(!s.set("never_sleep", json!("example.com")));
        assert!(!s.set("never_sleep", json!(["ok.com", 3])));
        assert_eq!(s, before);

        assert!(s.set("search_engine", json!("brave")));
        assert!(s.set("theme", json!("dark")));
        assert!(s.set("agent", json!("opencode")));
        assert!(s.set("tabs_side", json!(true)));
        assert!(s.set("reopen_tabs", json!(false)));
        assert!(s.set("block_ads", json!(false)));
        assert!(s.set("block_autoplay", json!(true)));
        assert!(s.set("ask_where_to_save", json!(true)));
        assert!(s.set("sleep_minutes", json!(0)));
        assert!(s.set("sleep_minutes", json!(1440)));
        assert!(s.set("download_dir", json!("")));
        assert!(s.set("download_dir", json!("/Users/me/Downloads")));
        assert!(s.set("wallpaper", json!("x".repeat(200))));
        assert!(s.set("color_theme", json!("x".repeat(200))));

        assert!(s.set(
            "never_sleep",
            json!(["https://www.Example.com/x", "example.com", "LOCALHOST:3000"])
        ));
        assert_eq!(s.never_sleep, vec!["example.com", "localhost"]);
        let too_many = (0..501)
            .map(|i| json!(format!("site{i}.example.com")))
            .collect::<Vec<_>>();
        assert!(!s.set("ads_allowed_sites", json!(too_many)));
        assert!(s.ads_allowed_sites.is_empty());
        let mut bad = s.clone();
        assert!(!bad.set("cookies_blocked_sites", json!(["ok.com", "not a site"])));
        assert_eq!(bad, s);
    }

    #[test]
    fn site_normalises_and_rejects() {
        assert_eq!(
            site("https://www.Example.com/x").as_deref(),
            Some("example.com")
        );
        assert_eq!(
            site("http://example.com:8080/a?b").as_deref(),
            Some("example.com")
        );
        assert_eq!(site("www.example.com").as_deref(), Some("example.com"));
        assert_eq!(site("LOCALHOST").as_deref(), Some("localhost"));
        assert_eq!(site("localhost:3000/dev").as_deref(), Some("localhost"));
        assert_eq!(site("127.0.0.1:8080").as_deref(), Some("127.0.0.1"));
        assert_eq!(site("[::1]:8080").as_deref(), Some("[::1]"));
        assert_eq!(
            site("sub.example.co.uk/a").as_deref(),
            Some("sub.example.co.uk")
        );
        for bad in [
            "",
            "   ",
            "example .com",
            "not a site",
            "ftp://example.com",
            "javascript:void(0)",
            "mailto:a@b.com",
            "file:///tmp/x",
            "plain",
            "https://",
        ] {
            assert_eq!(site(bad), None, "input={bad}");
        }
    }
    fn legacy_paths(dir: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
        (dir.join("layout.txt"), dir.join("adblock").join("off.txt"))
    }

    #[test]
    fn old_layout_and_adblock_files_move_into_settings_once() {
        let dir = std::env::temp_dir().join(format!("lume-settings-mig-{}", uuid::Uuid::new_v4()));
        let (layout, off) = legacy_paths(&dir);
        std::fs::create_dir_all(off.parent().unwrap()).unwrap();
        let path = dir.join("settings.json");
        std::fs::write(&layout, "side\n").unwrap();
        std::fs::write(&off, "example.com\nbad site\nsub.example.org\n").unwrap();
        let s = load_or_migrate(&path, &layout, &off);
        assert!(s.tabs_side);
        assert_eq!(
            s.ads_allowed_sites,
            vec!["example.com".to_string(), "sub.example.org".to_string()]
        );
        assert!(path.exists());
        assert!(!layout.exists());
        assert!(!off.exists());
        // Recreated old files are not read again.
        std::fs::write(&layout, "top\n").unwrap();
        std::fs::write(&off, "other.example\n").unwrap();
        let s2 = load_or_migrate(&path, &layout, &off);
        assert!(s2.tabs_side);
        assert_eq!(s2.ads_allowed_sites, s.ads_allowed_sites);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn old_files_stay_when_settings_cannot_be_written() {
        let dir = std::env::temp_dir().join(format!("lume-settings-fail-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (layout, off) = legacy_paths(&dir);
        std::fs::create_dir_all(off.parent().unwrap()).unwrap();
        std::fs::write(&layout, "side\n").unwrap();
        std::fs::write(&off, "example.com\n").unwrap();
        let blocker = dir.join("blocker");
        std::fs::write(&blocker, b"x").unwrap();
        let path = blocker.join("settings.json");
        let s = load_or_migrate(&path, &layout, &off);
        assert!(s.tabs_side);
        assert_eq!(s.ads_allowed_sites, vec!["example.com".to_string()]);
        assert!(layout.exists());
        assert!(off.exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn broken_or_old_settings_file_gives_defaults_per_key() {
        let dir = std::env::temp_dir().join(format!("lume-settings-old-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let (layout, off) = legacy_paths(&dir);
        std::fs::create_dir_all(off.parent().unwrap()).unwrap();
        std::fs::write(&layout, "side\n").unwrap();
        std::fs::write(&off, "example.com\n").unwrap();
        let path = dir.join("settings.json");
        std::fs::write(&path, "{ broken").unwrap();
        let s = load_or_migrate(&path, &layout, &off);
        assert_eq!(s, Settings::default());
        // Old files were not read when settings.json exists, even broken.
        assert!(layout.exists());
        std::fs::write(&path, r#"{"theme":"dark","reopen_tabs":false}"#).unwrap();
        let s = load_or_migrate(&path, &layout, &off);
        assert_eq!(s.theme, "dark");
        assert!(!s.reopen_tabs);
        assert_eq!(s.search_engine, "google");
        assert_eq!(s.sleep_minutes, 10);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn review_proof_www_dot_tld_must_not_collapse_to_bare_tld() {
        let parsed = site("www.com");
        assert_ne!(
            parsed.as_deref(),
            Some("com"),
            "www.com collapsed to bare TLD 'com', which matches every .com domain"
        );
        if let Some(s) = parsed {
            assert!(
                !crate::browser::sleep::never_sleeps("https://google.com", &[s]),
                "www.com must not exempt google.com from sleeping"
            );
        }
    }

    #[test]
    fn strip_www_requires_dot_in_remainder() {
        assert_eq!(site("www.com").as_deref(), Some("www.com"));
        assert_eq!(site("https://www.com/path").as_deref(), Some("www.com"));
        assert_eq!(site("www.localhost").as_deref(), Some("www.localhost"));
        assert_eq!(site("www.example.com").as_deref(), Some("example.com"));
        assert_eq!(site("www.co.uk").as_deref(), Some("co.uk"));
        assert!(!crate::browser::sleep::site_matches(
            "google.com",
            "www.com"
        ));
        assert!(crate::browser::sleep::site_matches("www.com", "www.com"));
        assert!(crate::browser::sleep::site_matches(
            "sub.www.com",
            "www.com"
        ));
    }
}
