//! Sleeping-tab eligibility (SHELL-04, D-05..D-08).
//!
//! The probe result is a hint only (RESEARCH Security Domain): page JS can
//! spoof it, so it is used solely for sleep timing/exemptions, never for
//! anything security-relevant. A probe failure means "do not sleep".

use std::time::{Duration, Instant};

use super::tabs::{TabId, TabState};

/// Default 10-minute inactivity timeout (Settings::sleep_minutes default).
#[allow(dead_code)]
pub const SLEEP_AFTER: Duration = Duration::from_secs(600);

/// Default threshold helper kept for older callers/tests.
#[allow(dead_code)]
pub fn sleep_threshold() -> Duration {
    threshold_from_env(
        std::env::var("LUME_SLEEP_AFTER_SECS").ok().as_deref(),
        cfg!(debug_assertions),
    )
}

#[allow(dead_code)]
fn threshold_from_env(raw: Option<&str>, debug: bool) -> Duration {
    if !debug {
        return SLEEP_AFTER;
    }
    raw.and_then(|s| s.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or(SLEEP_AFTER)
}

/// Threshold from the `sleep_minutes` setting. 0 means never (`None`). The
/// debug-only env variable still wins when it holds a valid number.
pub fn sleep_threshold_for(minutes: i64, raw_env: Option<&str>, debug: bool) -> Option<Duration> {
    if debug && let Some(secs) = raw_env.and_then(|s| s.trim().parse::<u64>().ok()) {
        return Some(Duration::from_secs(secs));
    }
    if minutes <= 0 {
        None
    } else {
        Some(Duration::from_secs(minutes as u64 * 60))
    }
}

/// A site in `never_sleep` covers its subdomains, never a child of a
/// look-alike suffix (`notexample.com` is not `example.com`).
pub fn site_matches(host: &str, site: &str) -> bool {
    let host = host.to_ascii_lowercase();
    let host = host.strip_prefix("www.").unwrap_or(&host);
    let site = site.to_ascii_lowercase();
    let site = site.strip_prefix("www.").unwrap_or(&site);
    host == site || host.ends_with(&format!(".{site}"))
}

pub fn never_sleeps(url: &str, sites: &[String]) -> bool {
    let Some(host) = url::Url::parse(url)
        .ok()
        .and_then(|u| u.host_str().map(str::to_string))
    else {
        return false;
    };
    sites.iter().any(|site| site_matches(&host, site))
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SleepProbe {
    pub playing_media: bool,
    pub dirty_form: bool,
    pub scroll_y: f64,
}

/// Pure predicate with injected clock: inactive >= threshold, not the active
/// tab, and a clean probe. Probe absent/failed (None) => ineligible.
#[allow(dead_code)]
pub fn is_sleep_eligible(
    tab: &TabState,
    active: Option<TabId>,
    probe: Option<&SleepProbe>,
    now: Instant,
) -> bool {
    is_sleep_eligible_with(tab, active, probe, now, sleep_threshold())
}

pub fn is_sleep_eligible_with(
    tab: &TabState,
    active: Option<TabId>,
    probe: Option<&SleepProbe>,
    now: Instant,
    threshold: Duration,
) -> bool {
    if tab.sleeping || !tab.live || active == Some(tab.id) {
        return false;
    }
    if now.duration_since(tab.last_active_at) < threshold {
        return false;
    }
    match probe {
        Some(p) => !p.playing_media && !p.dirty_form,
        None => false,
    }
}

/// Document-start recorder of fields the user (or agent) edited. Comparing
/// `value` with `defaultValue` instead misreads select/checkbox/range as
/// always dirty, misses contenteditable, and React syncs the default.
/// shortcut: main frame only, so iframe drafts are missed; record in subframes if that loses data.
pub const EDITED_JS: &str = r#"(()=>{const edited=new Set();Object.defineProperty(window,'__lume_edited',{value:edited});addEventListener('input',e=>{const el=e.composedPath()[0];if(el instanceof Element)edited.add(el);},true);addEventListener('reset',e=>{for(const el of edited)if(el.form===e.target)edited.delete(el);},true);})()"#;

/// Injected probe (try/catch-enveloped): reports playing media, edited
/// fields that still hold content and scroll Y back over page IPC as
/// `{type:"sleep_probe", ok:true, value:{...}} | {type:"sleep_probe", ok:false, error}`.
pub const PROBE_JS: &str = r#"(()=>{try{const media=[...document.querySelectorAll('audio,video')].some(m=>!m.paused&&!m.muted&&m.readyState>2);const edited=window.__lume_edited;for(const el of edited)if(!el.isConnected)edited.delete(el);const dirty=[...edited].some(el=>el.isContentEditable?!!el.textContent.trim():!!(el.value||el.defaultValue));window.ipc.postMessage(JSON.stringify({type:'sleep_probe',ok:true,value:{playing_media:media,dirty_form:dirty,scroll_y:window.scrollY||0}}));}catch(e){try{window.ipc.postMessage(JSON.stringify({type:'sleep_probe',ok:false,error:String(e)}));}catch(_){}}})()"#;

/// Scroll capture on focus loss (D-14): same IPC envelope, value is scrollY.
pub const SCROLL_JS: &str = r#"(()=>{try{window.ipc.postMessage(JSON.stringify({type:'scroll_y',ok:true,value:window.scrollY||0}));}catch(_){}} )()"#;

/// Defensively decode a probe IPC body. Failure/foreign shapes => None.
pub fn decode_probe(body: &str) -> Option<SleepProbe> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    if v.get("type")?.as_str()? != "sleep_probe" || !v.get("ok")?.as_bool()? {
        return None;
    }
    let value = v.get("value")?;
    Some(SleepProbe {
        playing_media: value.get("playing_media")?.as_bool()?,
        dirty_form: value.get("dirty_form")?.as_bool()?,
        scroll_y: value
            .get("scroll_y")
            .and_then(|s| s.as_f64())
            .unwrap_or(0.0),
    })
}

/// Defensively decode a scroll-capture IPC body.
pub fn decode_scroll(body: &str) -> Option<f64> {
    let v: serde_json::Value = serde_json::from_str(body).ok()?;
    if v.get("type")?.as_str()? != "scroll_y" || !v.get("ok")?.as_bool()? {
        return None;
    }
    let y = v.get("value")?.as_f64()?;
    y.is_finite().then_some(y.max(0.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idle_tab(inactive_for: Duration) -> TabState {
        let mut tab = TabState::new(TabId(7));
        tab.last_active_at = Instant::now() - inactive_for;
        tab
    }

    #[test]
    fn eligible_at_10min_clean() {
        let now = Instant::now();
        let mut tab = idle_tab(Duration::from_secs(600));
        tab.last_active_at = now - Duration::from_secs(600);
        let probe = SleepProbe::default();
        assert!(is_sleep_eligible(&tab, Some(TabId(1)), Some(&probe), now));
    }

    #[test]
    fn ineligible_cases() {
        let now = Instant::now();
        let clean = SleepProbe::default();
        // too recent
        let mut tab = idle_tab(Duration::ZERO);
        tab.last_active_at = now;
        assert!(!is_sleep_eligible(&tab, Some(TabId(1)), Some(&clean), now));
        // media playing / dirty form
        let mut tab = idle_tab(Duration::from_secs(3600));
        tab.last_active_at = now - Duration::from_secs(3600);
        assert!(!is_sleep_eligible(
            &tab,
            Some(TabId(1)),
            Some(&SleepProbe {
                playing_media: true,
                ..clean
            }),
            now
        ));
        assert!(!is_sleep_eligible(
            &tab,
            Some(TabId(1)),
            Some(&SleepProbe {
                dirty_form: true,
                ..clean
            }),
            now
        ));
        // active tab never sleeps
        assert!(!is_sleep_eligible(&tab, Some(tab.id), Some(&clean), now));
        // probe absent/failed => ineligible
        assert!(!is_sleep_eligible(&tab, Some(TabId(1)), None, now));
        // already sleeping
        tab.mark_sleeping();
        assert!(!is_sleep_eligible(&tab, Some(TabId(1)), Some(&clean), now));
    }

    #[test]
    fn threshold_env_debug_only() {
        assert_eq!(threshold_from_env(Some("5"), true), Duration::from_secs(5));
        assert_eq!(threshold_from_env(Some("5"), false), SLEEP_AFTER);
        assert_eq!(threshold_from_env(Some("junk"), true), SLEEP_AFTER);
        assert_eq!(threshold_from_env(None, true), SLEEP_AFTER);
        assert_eq!(SLEEP_AFTER, Duration::from_secs(600));
    }

    #[test]
    fn decode_probe_envelopes() {
        let ok = r#"{"type":"sleep_probe","ok":true,"value":{"playing_media":true,"dirty_form":false,"scroll_y":12.5}}"#;
        assert_eq!(
            decode_probe(ok),
            Some(SleepProbe {
                playing_media: true,
                dirty_form: false,
                scroll_y: 12.5
            })
        );
        assert_eq!(
            decode_probe(r#"{"type":"sleep_probe","ok":false,"error":"x"}"#),
            None
        );
        assert_eq!(decode_probe("not json"), None);
        assert_eq!(decode_probe(r#"{"type":"favicon","url":null}"#), None);
        assert_eq!(
            decode_scroll(r#"{"type":"scroll_y","ok":true,"value":99}"#),
            Some(99.0)
        );
        assert_eq!(
            decode_scroll(r#"{"type":"scroll_y","ok":true,"value":-3}"#),
            Some(0.0)
        );
    }

    #[test]
    fn sleeping_tab_live_invariant() {
        let mut tab = TabState::new(TabId(3));
        assert!(tab.live && !tab.sleeping);
        tab.mark_sleeping();
        assert!(!tab.live && tab.sleeping);
        tab.mark_awake();
        assert!(tab.live && !tab.sleeping);
    }
    #[test]
    fn settings_minutes_and_never_sleep_cover_subdomains_not_lookalikes() {
        assert_eq!(
            sleep_threshold_for(10, None, false),
            Some(Duration::from_secs(600))
        );
        assert_eq!(sleep_threshold_for(0, None, false), None);
        assert_eq!(
            sleep_threshold_for(0, Some("5"), true),
            Some(Duration::from_secs(5))
        );
        assert_eq!(sleep_threshold_for(0, Some("5"), false), None);
        assert_eq!(
            sleep_threshold_for(1, Some("junk"), true),
            Some(Duration::from_secs(60))
        );
        let sites = vec!["example.com".to_string(), "localhost".to_string()];
        assert!(never_sleeps("https://example.com/a", &sites));
        assert!(never_sleeps("https://www.example.com/a", &sites));
        assert!(never_sleeps("https://mail.example.com/a", &sites));
        assert!(!never_sleeps("https://notexample.com/a", &sites));
        assert!(!never_sleeps("https://example.com.evil.test/a", &sites));
        assert!(never_sleeps("http://localhost:3000/", &sites));
        assert!(!never_sleeps("file:///tmp/x", &sites));
        assert!(site_matches("deep.sub.example.com", "example.com"));
        assert!(!site_matches("badexample.com", "example.com"));
    }
}
