//! Engine-agnostic PageDriver surface (no wry/tao types).
//! The WKWebView JS backend lives in `js.rs`; later plans swap backends
//! behind this trait without changing ref semantics (D-01).

#[cfg(debug_assertions)]
pub mod harness;
pub mod js;
pub mod safety;
pub mod trusted;

use serde::{Deserialize, Serialize};

use super::tabs::TabId;

pub use js::JsPageDriver;
pub use safety::{ActionClass, ActionFacts, classify_click, classify_fill};

/// D-03: hard snapshot budget. The Rust decoder re-enforces it because
/// page JS output is untrusted input.
pub const SNAPSHOT_NODE_CAP: usize = 500;
/// Accessible names are capped so a hostile page cannot blow up payloads.
pub const NAME_CAP_CHARS: usize = 120;
/// Per-node value cap (Unicode scalars), enforced prelude-side and again
/// in the decoder; truncation is reported via `truncated.omitted`.
pub const VALUE_CAP_CHARS: usize = 1000;
/// Unseen entries cap, enforced both sides; excess counts as omitted.
pub const UNSEEN_CAP: usize = 50;
/// Generic string-field cap (unseen src/host/url, error strings).
pub const STRING_CAP_CHARS: usize = 500;
/// Extract meta value cap (Unicode scalars).
pub const META_VALUE_CAP_CHARS: usize = 500;
/// First json_ld entry serialized-size cap; oversized first entries drop.
pub const JSON_LD_ENTRY_CAP_CHARS: usize = 10_000;

/// Cap a string to `n` Unicode scalars; returns (text, was_truncated).
pub fn cap_chars(s: &str, n: usize) -> (String, bool) {
    let mut out = String::new();
    for (count, c) in s.chars().enumerate() {
        if count >= n {
            return (out, true);
        }
        out.push(c);
    }
    (out, false)
}
pub const TRUNCATED_HINT: &str = "scroll or scope";
/// D-06: advisory hint attached when a synthetic verb shows no acceptance
/// evidence shortly after dispatch. Advisory only — the driver never
/// escalates to trusted input on its own (trusted = in-process NSEvents, 02-04).
pub const RETRY_TRUSTED_HINT: &str = "retry_trusted";
/// The click opened a tab; the page itself may show no change.
pub const OPENED_TAB_HINT: &str = "opened_new_tab";
/// No-effect heuristic window (RESEARCH Assumption A3): after a synthetic
/// click/fill the host waits this long on the caller thread, then reads
/// the prelude's evidence observer (mutation/focus/value/navigation).
/// No evidence in the window => advisory `retry_trusted` hint (D-06).
/// Tunable on benchmark evidence.
pub const RETRY_HINT_WINDOW: std::time::Duration = std::time::Duration::from_millis(300);

/// Host-side navigation completion bound (TOOL-04, RESEARCH Pattern 5):
/// navigate/back/forward return `completed:false` past this deadline
/// instead of hanging or claiming an unobserved Finished.
pub const NAV_TIMEOUT_DEFAULT: std::time::Duration = std::time::Duration::from_secs(10);
#[allow(dead_code)] // frozen 02-03 public API; clamp below is its consumer
pub const NAV_TIMEOUT_CAP: std::time::Duration = std::time::Duration::from_secs(30);
/// Alias for the default (plan artifact name).
#[allow(dead_code)] // frozen 02-03 public API for 02-04/MCP callers
pub const NAV_TIMEOUT: std::time::Duration = NAV_TIMEOUT_DEFAULT;

/// Clamp a caller-supplied navigation timeout to [default-on-zero, cap].
#[allow(dead_code)] // frozen 02-03 public API; navigate() uses the default today
pub fn clamp_nav_timeout(timeout: std::time::Duration) -> std::time::Duration {
    if timeout.is_zero() {
        NAV_TIMEOUT_DEFAULT
    } else {
        timeout.min(NAV_TIMEOUT_CAP)
    }
}

/// Poll interval for host-side `wait` (TOOL-05): the probe runs through
/// the standard dispatch from the driver thread, never page timers
/// (hidden tabs throttle page setTimeout).
pub const WAIT_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(150);
pub const WAIT_TIMEOUT_DEFAULT: std::time::Duration = std::time::Duration::from_secs(10);
pub const WAIT_TIMEOUT_CAP: std::time::Duration = std::time::Duration::from_secs(30);

/// Clamp a caller wait timeout: zero => default, else [poll interval, cap].
pub fn clamp_wait_timeout(timeout: std::time::Duration) -> std::time::Duration {
    if timeout.is_zero() {
        WAIT_TIMEOUT_DEFAULT
    } else {
        timeout.clamp(WAIT_POLL_INTERVAL, WAIT_TIMEOUT_CAP)
    }
}

/// What `wait` is waiting for (TOOL-05).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitCondition {
    RefPresent(RefId),
    TextPresent(String),
    Loaded,
}

impl WaitCondition {
    /// Stable kind string carried by `WaitTimeout` and the wire formats.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::RefPresent(_) => "ref_present",
            Self::TextPresent(_) => "text_present",
            Self::Loaded => "loaded",
        }
    }
}

/// TOOL-05 encoding truth, pure layer: case-sensitive Unicode-scalar
/// substring on already whitespace-collapsed text — no folding, no
/// normalization. An empty needle NEVER matches (expires as timeout).
#[allow(dead_code)] // pure-layer encoding truth; probe enforces it page-side
pub fn wait_text_matches(collapsed_haystack: &str, needle: &str) -> bool {
    !needle.is_empty() && collapsed_haystack.contains(needle)
}

/// Extract char budgets (TOOL-07): counted in Unicode scalar values
/// (Rust `chars`), enforced host-side after decode.
pub const EXTRACT_DEFAULT_CHARS: usize = 10_000;
pub const EXTRACT_MAX_CHARS: usize = 50_000;
/// Video transcript cap, in bytes: about an hour of speech. Together with
/// a default extract it stays under the 25k-token tool result limit of
/// Claude Code. shortcut: longer videos are cut, add paging if needed.
pub const TRANSCRIPT_MAX_BYTES: usize = 60_000;
/// Meta keys extract may report (allowlist, TOOL-07).
pub const EXTRACT_META_KEYS: [&str; 4] = ["og:title", "og:description", "description", "canonical"];

/// Clamp an extract limit: 0 => default, above max => max.
pub fn clamp_extract_limit(max_chars: usize) -> usize {
    if max_chars == 0 {
        EXTRACT_DEFAULT_CHARS
    } else {
        max_chars.min(EXTRACT_MAX_CHARS)
    }
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ExtractLimits {
    pub max_chars: usize,
}

/// Structured data from extract (TOOL-07): ld+json blocks parsed as inert
/// JSON values, plus allowlisted meta tags. Never executed/interpreted.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct StructuredData {
    pub json_ld: Vec<serde_json::Value>,
    pub meta: std::collections::BTreeMap<String, String>,
}

/// Bounded cleaned page text (TOOL-07). Input field values (password or
/// otherwise) never appear here — text content only.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Extracted {
    pub text: String,
    pub structured: StructuredData,
    pub truncated: bool,
    pub omitted_chars: usize,
    /// What is said in the video on the page, with time marks.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript: Option<Transcript>,
}

/// Untrusted page text, like `Extracted::text`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Transcript {
    pub text: String,
    pub truncated: bool,
}

/// Outcome of a host-side navigation (TOOL-04). `completed` reflects an
/// observed wry page-load Finished (or an already-finished document for
/// same-document/bounds transitions), never a guess.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NavOutcome {
    pub url: String,
    pub completed: bool,
}

/// Scroll destination for `PageDriver::scroll` (TOOL-06).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScrollTarget {
    Page { dx: f64, dy: f64 },
    ToRef(RefId),
    ContainerOf(RefId),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClickOutcome {
    pub clicked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FillOutcome {
    pub accepted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ScrollOutcome {
    pub scroll_top: f64,
    pub scroll_left: f64,
}

/// Per-snapshot element reference (`e1`, `e2`, ...), assigned in walk
/// order and replaced wholesale on every snapshot (D-01). Serialized as
/// its bare `eN` string.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RefId(pub String);

impl RefId {
    #[allow(dead_code)] // 02-02 verb surface
    pub fn new(n: usize) -> Self {
        Self(format!("e{n}"))
    }
}

impl std::fmt::Display for RefId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Node {
    pub ref_id: RefId,
    pub role: String,
    pub name: String,
    /// Null for password inputs at every layer (prelude AND decoder).
    pub value: Option<String>,
    pub disabled: bool,
    pub checked: bool,
    pub expanded: bool,
    pub selected: bool,
    pub focused: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Default, Serialize, Deserialize)]
pub struct Rect {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// What the walk could not see into (D-04). Reported, never disguised.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Unseen {
    CrossOriginIframe { src: String, rect: Rect },
    ClosedShadowRoot { host: String },
    CspBlocked { url: String, error: String },
    Canvas { rect: Rect },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Truncated {
    pub omitted: usize,
    pub hint: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub nodes: Vec<Node>,
    pub truncated: Option<Truncated>,
    pub unseen: Vec<Unseen>,
}

#[derive(Debug, thiserror::Error)]
#[allow(dead_code)] // later-plan verbs construct the rest
pub enum DriverError {
    #[error("stale ref")]
    StaleRef,
    #[error("obscured by {0}")]
    Obscured(String),
    #[error("not actionable: {reason}")]
    NotActionable { reason: &'static str },
    #[error("trusted input unavailable")]
    TrustedInputUnavailable,
    #[error("tab not visible")]
    TabNotVisible,
    #[error("fill not accepted")]
    FillNotAccepted,
    #[error("wait timeout: {0}")]
    WaitTimeout(String),
    #[error("navigation failed")]
    NavigationFailed,
    #[error("prelude blocked: {0}")]
    CspBlocked(String),
    #[error("js error: {0}")]
    Js(String),
    #[error("timeout")]
    Timeout,
    #[error("tab not found")]
    TabNotFound,
    #[error("session revoked")]
    Revoked,
    #[error("the agent is not in a turn")]
    NoActiveTurn,
    #[error("user tab is asleep")]
    TabAsleep,
    #[error("the tab changed while waiting for permission")]
    GateInvalidated,
    #[error("the target element changed before the action ran")]
    ActionChanged,
    #[error("read-only mode is on")]
    ReadOnly,
    #[error("the user paused the agent to take over")]
    UserTookOver,
}

impl DriverError {
    /// Stable snake_case code for the wire envelope (Plans 02-02+ verbs).
    pub fn code(&self) -> &'static str {
        match self {
            Self::StaleRef => "stale_ref",
            Self::Obscured(_) => "obscured",
            Self::NotActionable { .. } => "not_actionable",
            Self::TrustedInputUnavailable => "trusted_input_unavailable",
            Self::TabNotVisible => "tab_not_visible",
            Self::FillNotAccepted => "fill_not_accepted",
            Self::WaitTimeout(_) => "wait_timeout",
            Self::NavigationFailed => "navigation_failed",
            Self::CspBlocked(_) => "csp_blocked",
            Self::Js(_) => "js_error",
            Self::Timeout => "timeout",
            Self::TabNotFound => "tab_not_found",
            Self::Revoked => "revoked",
            Self::NoActiveTurn => "no_active_turn",
            Self::TabAsleep => "tab_asleep",
            Self::GateInvalidated => "gate_invalidated",
            Self::ActionChanged => "action_changed",
            Self::ReadOnly => "read_only",
            Self::UserTookOver => "user_took_over",
        }
    }
}

/// Engine-agnostic driver contract. Later plans add verbs here unchanged
/// (click/fill/navigate/back/forward/wait/scroll/extract).
pub trait PageDriver: Send + Sync {
    fn snapshot(&self, tab: TabId) -> Result<Snapshot, DriverError>;
    fn click(&self, tab: TabId, r: &RefId, trusted: bool) -> Result<ClickOutcome, DriverError>;
    /// `value` for checkbox/radio is the `"true"`/`"false"` convention:
    /// fill clicks the control only when its checked state differs.
    fn fill(
        &self,
        tab: TabId,
        r: &RefId,
        value: &str,
        trusted: bool,
    ) -> Result<FillOutcome, DriverError>;
    fn scroll(&self, tab: TabId, target: ScrollTarget) -> Result<ScrollOutcome, DriverError>;
    fn navigate(&self, tab: TabId, url: &str) -> Result<NavOutcome, DriverError>;
    fn back(&self, tab: TabId) -> Result<NavOutcome, DriverError>;
    fn forward(&self, tab: TabId) -> Result<NavOutcome, DriverError>;
    fn wait(
        &self,
        tab: TabId,
        cond: WaitCondition,
        timeout: std::time::Duration,
    ) -> Result<(), DriverError>;
    fn extract(&self, tab: TabId, limits: ExtractLimits) -> Result<Extracted, DriverError>;
}

/// Strip control chars except newline/tab (TOOL-07 host re-enforcement).
pub fn strip_control_chars(s: &str) -> String {
    s.chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .collect()
}

/// Decode an extract envelope defensively (TOOL-07): the char cap is
/// re-enforced by Unicode scalar count even if page JS lied, control
/// chars other than \n/\t are stripped, meta keys are allowlist-filtered,
/// and structured entries beyond the size budget are dropped.
pub fn decode_extract(body: &str, limit: usize) -> Result<Extracted, DriverError> {
    let limit = clamp_extract_limit(limit);
    let value = decode_envelope(body)?;
    let raw_text = value
        .get("text")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let declared_omitted = value
        .get("omitted_chars")
        .and_then(|v| v.as_u64())
        .unwrap_or(0) as usize;
    let cleaned = strip_control_chars(&raw_text);
    let count = cleaned.chars().count();
    let excess = count.saturating_sub(limit);
    let text: String = cleaned.chars().take(limit).collect();
    let omitted_chars = declared_omitted + excess;
    let truncated = omitted_chars > 0
        || value
            .get("truncated")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

    // Rebuild structured data from untrusted JSON: size budget in chars
    // of serialized form, allowlisted meta keys only.
    let mut structured = StructuredData::default();
    let mut budget_used: usize = 0;
    let mut extra_omitted = 0usize;
    if let Some(arr) = value
        .get("structured")
        .and_then(|s| s.get("json_ld"))
        .and_then(|v| v.as_array())
    {
        for (idx, entry) in arr.iter().enumerate() {
            let size = serde_json::to_string(entry)
                .map(|s| s.chars().count())
                .unwrap_or(0);
            // First-entry cap: an oversized first block drops (reported),
            // never shipped unbounded just for being first.
            if idx == 0 && size > JSON_LD_ENTRY_CAP_CHARS {
                extra_omitted += size;
                continue;
            }
            if budget_used + size > limit && !structured.json_ld.is_empty() {
                extra_omitted += size;
                break;
            }
            budget_used += size;
            structured.json_ld.push(entry.clone());
        }
    }
    if let Some(obj) = value
        .get("structured")
        .and_then(|s| s.get("meta"))
        .and_then(|v| v.as_object())
    {
        for (k, v) in obj {
            if EXTRACT_META_KEYS.contains(&k.as_str())
                && let Some(s) = v.as_str()
            {
                let cleaned = strip_control_chars(s);
                let (capped, was_truncated) = cap_chars(&cleaned, META_VALUE_CAP_CHARS);
                if was_truncated {
                    extra_omitted += 1;
                }
                structured.meta.insert(k.clone(), capped);
            }
        }
    }
    let omitted_chars = omitted_chars + extra_omitted;
    let truncated = truncated || extra_omitted > 0;
    Ok(Extracted {
        text,
        structured,
        truncated,
        omitted_chars,
        transcript: None,
    })
}

/// One poll of the page's `transcript()`: None while it is still opening,
/// `Some(None)` when the page has no transcript to give.
pub fn decode_transcript(body: &str) -> Result<Option<Option<Transcript>>, DriverError> {
    let value = decode_envelope(body)?;
    Ok(match value.get("state").and_then(|v| v.as_str()) {
        Some("pending") => None,
        Some("ready") => {
            let raw = value.get("text").and_then(|v| v.as_str()).unwrap_or("");
            let mut text = strip_control_chars(raw);
            let mut end = text.len().min(TRANSCRIPT_MAX_BYTES);
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            let truncated = end < text.len();
            text.truncate(end);
            Some((!text.is_empty()).then_some(Transcript { text, truncated }))
        }
        _ => Some(None),
    })
}

/// TOOL-04 host scheme policy (mirrors the Phase 1 navigation handler in
/// window.rs): http/https/file/about/data only, http(s) needs a host.
/// Anything else (notably `javascript:`) is `NavigationFailed` before
/// any webview call.
pub fn navigation_url_allowed(url: &str) -> bool {
    let Ok(u) = url::Url::parse(url) else {
        return false;
    };
    match u.scheme() {
        "http" | "https" => u.host_str().is_some_and(|h| !h.is_empty()),
        "file" | "about" | "data" => true,
        _ => false,
    }
}

/// Strip the fragment for same-document comparison (TOOL-04 flagged
/// assumption): hash-only transitions keep the finished document.
pub fn strip_fragment(url: &str) -> String {
    match url.find('#') {
        Some(i) => url[..i].to_string(),
        None => url.to_string(),
    }
}

fn cap_name(name: &mut String) {
    if name.chars().count() > NAME_CAP_CHARS {
        name.truncate(
            name.char_indices()
                .nth(NAME_CAP_CHARS)
                .map(|(i, _)| i)
                .unwrap_or(name.len()),
        );
    }
}

/// Decode a raw `evaluate_script_with_callback` body: a JSON text of the
/// JS return value (the prelude's `{ok,value}|{ok:false,error}`
/// envelope). Returns the cleaned `value` JSON: node cap re-enforced,
/// password values re-nulled, names capped. Any malformed shape is a
/// typed error, never a panic (release profile is `panic = "abort"`).
///
/// `undefined` results: wry delivers an empty body (Q1 spike verdict),
/// which maps to `Js("empty result")` like a JSON `null`.
pub fn decode_envelope(body: &str) -> Result<serde_json::Value, DriverError> {
    if body.is_empty() {
        return Err(DriverError::Js("empty result".into()));
    }
    let parsed: serde_json::Value =
        serde_json::from_str(body).map_err(|e| DriverError::Js(e.to_string()))?;
    // Tolerate a double-encoded JSON string body.
    let parsed = match parsed {
        serde_json::Value::String(s) => serde_json::from_str::<serde_json::Value>(&s)
            .map_err(|e| DriverError::Js(e.to_string()))?,
        other => other,
    };
    if parsed.is_null() {
        return Err(DriverError::Js("empty result".into()));
    }
    let ok = parsed
        .get("ok")
        .and_then(|v| v.as_bool())
        .ok_or(DriverError::Js("malformed envelope: missing ok".into()))?;
    if !ok {
        let msg = parsed
            .get("error")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown js error")
            .to_string();
        return Err(map_js_error(&msg));
    }
    let mut value = parsed
        .get("value")
        .cloned()
        .ok_or(DriverError::Js("malformed envelope: missing value".into()))?;
    clean_snapshot_value(&mut value);
    Ok(value)
}

/// Q3 operational definition: host evaluation is CSP-immune, so
/// `csp_blocked` means the prelude handshake/evaluation failed on this
/// document (error page, PDF, `about:`), surfaced from the error text.
fn map_js_error(msg: &str) -> DriverError {
    let (capped_msg, _) = cap_chars(msg, STRING_CAP_CHARS);
    let msg = capped_msg.as_str();
    // Prelude verb errors carry stable codes as prefixes (02-02 verbs).
    if let Some(rest) = msg.strip_prefix("obscured:") {
        let mut s = rest.trim().to_string();
        cap_name(&mut s);
        return DriverError::Obscured(s);
    }
    if msg.starts_with("stale_ref") {
        return DriverError::StaleRef;
    }
    if msg.starts_with("action_changed") {
        return DriverError::ActionChanged;
    }
    if msg.starts_with("fill_not_accepted") {
        return DriverError::FillNotAccepted;
    }
    if let Some(rest) = msg.strip_prefix("not_actionable:") {
        let reason: &'static str = match rest.trim() {
            "invisible" | "zero-rect" => "invisible",
            "unsupported" => "unsupported",
            _ => "disabled",
        };
        return DriverError::NotActionable { reason };
    }
    let lower = msg.to_ascii_lowercase();
    if lower.contains("__lume_page_driver")
        || lower.contains("is not defined")
        || lower.contains("can't find variable")
        || lower.contains("security")
        || lower.contains("blocked")
    {
        DriverError::CspBlocked(msg.to_string())
    } else {
        DriverError::Js(msg.to_string())
    }
}

/// Re-enforce cap/redaction/name-cap on an untrusted snapshot value.
/// Bounds: node count, per-node value/name/role lengths, unseen count
/// and unseen string fields. Truncation is reported via `omitted`,
/// never silent. Secret nodes (explicit `secret:true` flag from the
/// prelude, or `type=password`) always decode with a null value.
fn clean_snapshot_value(value: &mut serde_json::Value) {
    let mut omitted = value
        .get("truncated")
        .and_then(|t| t.get("omitted"))
        .and_then(|o| o.as_u64())
        .unwrap_or(0) as usize;
    // Unseen bounds first (independent of the nodes walk below).
    if let Some(unseen) = value.get_mut("unseen").and_then(|u| u.as_array_mut()) {
        if unseen.len() > UNSEEN_CAP {
            omitted += unseen.len() - UNSEEN_CAP;
            unseen.truncate(UNSEEN_CAP);
        }
        for entry in unseen.iter_mut() {
            for key in ["src", "host", "url", "error"] {
                if let Some(s) = entry.get(key).and_then(|v| v.as_str()) {
                    let (capped, was_truncated) = cap_chars(s, STRING_CAP_CHARS);
                    if was_truncated {
                        omitted += 1;
                        entry[key] = serde_json::Value::String(capped);
                    }
                }
            }
        }
    }
    let Some(nodes) = value.get_mut("nodes").and_then(|n| n.as_array_mut()) else {
        if omitted > 0
            && let Some(obj) = value.as_object_mut()
        {
            obj.insert(
                "truncated".into(),
                serde_json::json!({ "omitted": omitted, "hint": TRUNCATED_HINT }),
            );
        }
        return;
    };
    if nodes.len() > SNAPSHOT_NODE_CAP {
        omitted += nodes.len() - SNAPSHOT_NODE_CAP;
    }
    nodes.truncate(SNAPSHOT_NODE_CAP);
    for node in nodes.iter_mut() {
        let is_password = ["type", "input_type"]
            .iter()
            .any(|k| node.get(k).and_then(|v| v.as_str()) == Some("password"));
        let flagged_secret = node.get("secret").and_then(|v| v.as_bool()) == Some(true);
        if (is_password || flagged_secret)
            && let Some(obj) = node.as_object_mut()
        {
            obj.insert("value".into(), serde_json::Value::Null);
        } else if let Some(v) = node.get("value").and_then(|v| v.as_str()) {
            let (capped, was_truncated) = cap_chars(v, VALUE_CAP_CHARS);
            if was_truncated {
                omitted += 1;
                node["value"] = serde_json::Value::String(capped);
            }
        }
        if let Some(name) = node.get_mut("name").and_then(|n| n.as_str()) {
            let mut owned = name.to_string();
            cap_name(&mut owned);
            node["name"] = serde_json::Value::String(owned);
        }
        if let Some(role) = node.get("role").and_then(|r| r.as_str()) {
            let (capped, was_truncated) = cap_chars(role, NAME_CAP_CHARS);
            if was_truncated {
                omitted += 1;
                node["role"] = serde_json::Value::String(capped);
            }
        }
        // Page-supplied per-node hints never reach the typed Node.
        if let Some(obj) = node.as_object_mut() {
            obj.remove("type");
            obj.remove("input_type");
            obj.remove("secret");
        }
    }
    if omitted > 0
        && let Some(obj) = value.as_object_mut()
    {
        obj.insert(
            "truncated".into(),
            serde_json::json!({ "omitted": omitted, "hint": TRUNCATED_HINT }),
        );
    }
}

/// Decode a snapshot body end-to-end (envelope + cap/redaction + types).
pub fn decode_snapshot(body: &str) -> Result<Snapshot, DriverError> {
    let value = decode_envelope(body)?;
    serde_json::from_value(value).map_err(|e| DriverError::Js(e.to_string()))
}

/// Decode `actionFacts(ref)` from the prelude, defensively capping string fields.
pub fn decode_action_facts(body: &str) -> Result<ActionFacts, DriverError> {
    let value = decode_envelope(body)?;
    let mut facts: ActionFacts =
        serde_json::from_value(value).map_err(|e| DriverError::Js(e.to_string()))?;
    cap_name(&mut facts.name);
    cap_name(&mut facts.visible_name);
    let (host, _) = cap_chars(&facts.form_action_host, STRING_CAP_CHARS);
    facts.form_action_host = host;
    Ok(facts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn node_json(role: &str, name: &str, extra: &str) -> String {
        format!(
            r#"{{"ref_id":"e1","role":"{role}","name":"{name}","value":null,"disabled":false,"checked":false,"expanded":false,"selected":false,"focused":false{extra}}}"#
        )
    }

    fn envelope(value: &str) -> String {
        format!(r#"{{"ok":true,"value":{value}}}"#)
    }

    #[test]
    fn decodes_div_role_button_snapshot() {
        let body = envelope(&format!(
            r#"{{"nodes":[{n}],"truncated":null,"unseen":[]}}"#,
            n = node_json("button", "Save", "")
        ));
        let snap = decode_snapshot(&body).expect("valid snapshot");
        assert_eq!(snap.nodes.len(), 1);
        assert_eq!(snap.nodes[0].role, "button");
        assert_eq!(snap.nodes[0].name, "Save");
        assert_eq!(snap.nodes[0].ref_id.0, "e1");
        assert!(snap.truncated.is_none());
    }

    #[test]
    fn password_value_re_nullled_on_decode() {
        // Even if page JS supplies a secret, the decoder nulls it.
        let body = envelope(
            r#"{"nodes":[{"ref_id":"e1","role":"textbox","name":"Password","value":"hunter2","type":"password","disabled":false,"checked":false,"expanded":false,"selected":false,"focused":false}],"truncated":null,"unseen":[]}"#.to_string().as_str(),
        );
        let snap = decode_snapshot(&body).expect("valid snapshot");
        assert_eq!(snap.nodes[0].value, None);
    }

    #[test]
    fn cap_truncates_over_500_with_hint() {
        let nodes: Vec<String> = (1..=501)
            .map(|i| {
                let mut n = node_json("button", "B", "");
                n = n.replace("\"e1\"", &format!("\"e{i}\""));
                n
            })
            .collect();
        let body = envelope(&format!(
            r#"{{"nodes":[{}],"truncated":null,"unseen":[]}}"#,
            nodes.join(",")
        ));
        let snap = decode_snapshot(&body).expect("valid snapshot");
        assert_eq!(snap.nodes.len(), SNAPSHOT_NODE_CAP);
        let t = snap.truncated.expect("truncated reported");
        assert_eq!(t.omitted, 1);
        assert_eq!(t.hint, "scroll or scope");
    }

    #[test]
    fn cap_accumulates_prelude_omitted() {
        let nodes: Vec<String> = (1..=500).map(|_| node_json("link", "L", "")).collect();
        let body = envelope(&format!(
            r#"{{"nodes":[{}],"truncated":{{"omitted":7,"hint":"scroll or scope"}},"unseen":[]}}"#,
            nodes.join(",")
        ));
        let snap = decode_snapshot(&body).expect("valid snapshot");
        assert_eq!(snap.truncated.unwrap().omitted, 7);
    }

    #[test]
    fn malformed_shapes_are_typed_errors_not_panics() {
        assert!(matches!(decode_envelope(""), Err(DriverError::Js(_))));
        assert!(matches!(
            decode_envelope("not json"),
            Err(DriverError::Js(_))
        ));
        assert!(matches!(decode_envelope("null"), Err(DriverError::Js(_))));
        assert!(matches!(decode_envelope("{}"), Err(DriverError::Js(_))));
        assert!(matches!(
            decode_envelope(r#"{"ok":false,"error":"boom"}"#),
            Err(DriverError::Js(_))
        ));
    }

    #[test]
    fn names_capped_at_120_chars() {
        let long = "x".repeat(200);
        let body = envelope(&format!(
            r#"{{"nodes":[{}],"truncated":null,"unseen":[]}}"#,
            node_json("button", &long, "")
        ));
        let snap = decode_snapshot(&body).expect("valid snapshot");
        assert_eq!(snap.nodes[0].name.chars().count(), 120);
    }

    #[test]
    fn unseen_kinds_round_trip() {
        let body = envelope(
            r#"{"nodes":[],"truncated":null,"unseen":[{"kind":"closed_shadow_root","host":"closed-host"},{"kind":"canvas","rect":{"x":0.0,"y":0.0,"width":10.0,"height":10.0}},{"kind":"cross_origin_iframe","src":"http://127.0.0.1:9/x.html","rect":{"x":0.0,"y":0.0,"width":1.0,"height":1.0}}]}"#,
        );
        let snap = decode_snapshot(&body).expect("valid snapshot");
        assert_eq!(snap.unseen.len(), 3);
        assert!(matches!(snap.unseen[0], Unseen::ClosedShadowRoot { .. }));
        assert!(matches!(snap.unseen[1], Unseen::Canvas { .. }));
        assert!(matches!(snap.unseen[2], Unseen::CrossOriginIframe { .. }));
    }

    #[test]
    fn off_viewport_order_preserved_as_delivered() {
        // Decoder never reorders: the prelude already sorts viewport-first.
        let body = envelope(
            r#"{"nodes":[{"ref_id":"e1","role":"button","name":"Visible","value":null,"disabled":false,"checked":false,"expanded":false,"selected":false,"focused":false},{"ref_id":"e2","role":"button","name":"Below fold","value":null,"disabled":false,"checked":false,"expanded":false,"selected":false,"focused":false}],"truncated":null,"unseen":[]}"#,
        );
        let snap = decode_snapshot(&body).expect("valid snapshot");
        assert_eq!(snap.nodes[0].name, "Visible");
        assert_eq!(snap.nodes[1].name, "Below fold");
    }

    #[test]
    fn scroll_target_and_outcomes_round_trip() {
        for (t, frag) in [
            (ScrollTarget::Page { dx: 0.0, dy: 300.0 }, "\"page\""),
            (ScrollTarget::ToRef(RefId::new(3)), "\"to_ref\":\"e3\""),
            (
                ScrollTarget::ContainerOf(RefId::new(2)),
                "\"container_of\":\"e2\"",
            ),
        ] {
            let s = serde_json::to_string(&t).unwrap();
            assert!(s.contains(frag), "{s}");
            assert_eq!(serde_json::from_str::<ScrollTarget>(&s).unwrap(), t);
        }
        let c = ClickOutcome {
            clicked: true,
            hint: Some(RETRY_TRUSTED_HINT.into()),
        };
        let s = serde_json::to_string(&c).unwrap();
        assert_eq!(serde_json::from_str::<ClickOutcome>(&s).unwrap(), c);
        let f = FillOutcome {
            accepted: true,
            hint: None,
        };
        let s = serde_json::to_string(&f).unwrap();
        assert!(!s.contains("hint"), "{s}");
        assert_eq!(serde_json::from_str::<FillOutcome>(&s).unwrap(), f);
        assert_eq!(RETRY_HINT_WINDOW.as_millis(), 300);
    }

    #[test]
    fn verb_error_prefixes_map_to_typed_codes() {
        let err = |m: &str| {
            decode_envelope(&format!(
                r#"{{"ok":false,"error":{m}}}"#,
                m = serde_json::json!(m)
            ))
            .unwrap_err()
        };
        assert!(matches!(err("stale_ref"), DriverError::StaleRef));
        assert!(matches!(
            err("fill_not_accepted"),
            DriverError::FillNotAccepted
        ));
        assert!(matches!(
            err("not_actionable:disabled"),
            DriverError::NotActionable { reason: "disabled" }
        ));
        assert!(matches!(
            err("not_actionable:zero-rect"),
            DriverError::NotActionable {
                reason: "invisible"
            }
        ));
        match err("obscured:div#veil \"Cover\"") {
            DriverError::Obscured(s) => assert_eq!(s, "div#veil \"Cover\""),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn navigation_policy_rejects_disallowed_schemes() {
        for ok in [
            "https://example.com/a",
            "http://127.0.0.1:8080/x.html",
            "file:///tmp/x.html",
            "about:blank",
        ] {
            assert!(navigation_url_allowed(ok), "{ok}");
        }
        for bad in [
            "javascript:alert(1)",
            "chrome://settings",
            "ftp://example.com/x",
            "not a url",
            "https://",
            "",
        ] {
            assert!(!navigation_url_allowed(bad), "{bad}");
        }
        assert_eq!(clamp_nav_timeout(Duration::ZERO), NAV_TIMEOUT_DEFAULT);
        assert_eq!(clamp_nav_timeout(Duration::from_secs(99)), NAV_TIMEOUT_CAP);
        assert_eq!(strip_fragment("https://a.b/c#d"), "https://a.b/c");
        assert_eq!(strip_fragment("https://a.b/c"), "https://a.b/c");
        let o = NavOutcome {
            url: "https://example.com/".into(),
            completed: true,
        };
        let s = serde_json::to_string(&o).unwrap();
        assert_eq!(serde_json::from_str::<NavOutcome>(&s).unwrap(), o);
        assert_eq!(DriverError::NavigationFailed.code(), "navigation_failed");
    }

    #[test]
    fn wait_clamp_empty_needle_and_encoding_truths() {
        assert_eq!(clamp_wait_timeout(Duration::ZERO), WAIT_TIMEOUT_DEFAULT);
        assert_eq!(
            clamp_wait_timeout(Duration::from_millis(1)),
            WAIT_POLL_INTERVAL
        );
        assert_eq!(
            clamp_wait_timeout(Duration::from_secs(99)),
            WAIT_TIMEOUT_CAP
        );
        assert_eq!(
            clamp_wait_timeout(Duration::from_secs(2)),
            Duration::from_secs(2)
        );
        // Empty needle never matches, on any haystack (expires, never Ok).
        assert!(!wait_text_matches("", ""));
        assert!(!wait_text_matches("hello world", ""));
        // Case-sensitive, no normalization: composed != decomposed.
        assert!(wait_text_matches("Café Noir", "Café"));
        assert!(!wait_text_matches("Café Noir", "café"));
        assert!(!wait_text_matches("Café", "Cafe\u{301}"));
        assert!(wait_text_matches("Cafe\u{301}", "Cafe\u{301}"));
        // Serde round-trip + kind strings + WaitTimeout code.
        for (c, kind) in [
            (WaitCondition::Loaded, "loaded"),
            (WaitCondition::TextPresent("x".into()), "text_present"),
            (WaitCondition::RefPresent(RefId::new(1)), "ref_present"),
        ] {
            assert_eq!(c.kind(), kind);
            let s = serde_json::to_string(&c).unwrap();
            assert_eq!(serde_json::from_str::<WaitCondition>(&s).unwrap(), c);
        }
        let e = DriverError::WaitTimeout("text_present".into());
        assert_eq!(e.code(), "wait_timeout");
        assert!(e.to_string().contains("text_present"));
    }

    #[test]
    fn extract_caps_astral_control_and_empty_truths() {
        assert_eq!(clamp_extract_limit(0), EXTRACT_DEFAULT_CHARS);
        assert_eq!(clamp_extract_limit(999_999), EXTRACT_MAX_CHARS);
        assert_eq!(clamp_extract_limit(10), 10);
        // Astral chars count 1 and are never split at the cap.
        let body = envelope(
            r#"{"text":"ab🦀cd","truncated":false,"omitted_chars":0,"structured":{"json_ld":[],"meta":{}}}"#,
        );
        let ex = decode_extract(&body, 3).unwrap();
        assert_eq!(ex.text, "ab🦀");
        assert_eq!(ex.text.chars().count(), 3);
        // Page JS lied about its own cap: host re-enforces.
        let body = envelope(
            r#"{"text":"0123456789ABCDEF","truncated":false,"omitted_chars":0,"structured":{"json_ld":[],"meta":{}}}"#,
        );
        let ex = decode_extract(&body, 10).unwrap();
        assert_eq!(ex.text, "0123456789");
        assert!(ex.truncated);
        assert_eq!(ex.omitted_chars, 6);
        // Control chars stripped except newline/tab.
        assert_eq!(strip_control_chars("a\u{0}b\u{7}c\nd\te\r"), "abc\nd\te");
        // Empty page: empty text, no truncation, empty structured (never error).
        let body = envelope(
            r#"{"text":"","truncated":false,"omitted_chars":0,"structured":{"json_ld":[],"meta":{}}}"#,
        );
        let ex = decode_extract(&body, 0).unwrap();
        assert_eq!(ex.text, "");
        assert!(!ex.truncated);
        assert_eq!(ex.omitted_chars, 0);
        assert!(ex.structured.json_ld.is_empty() && ex.structured.meta.is_empty());
        // Meta allowlist: robots dropped, og kept; ld+json passes as data.
        let body = envelope(
            r#"{"text":"x","truncated":true,"omitted_chars":4,"structured":{"json_ld":[{"headline":"H"}],"meta":{"og:title":"T","robots":"noindex","description":"D"}}}"#,
        );
        let ex = decode_extract(&body, 50_000).unwrap();
        assert_eq!(ex.structured.json_ld.len(), 1);
        assert_eq!(ex.structured.meta.len(), 2);
        assert_eq!(ex.structured.meta.get("og:title").unwrap(), "T");
        assert!(!ex.structured.meta.contains_key("robots"));
        assert!(ex.truncated);
        assert_eq!(ex.omitted_chars, 4);
    }

    #[test]
    fn secret_flag_and_bounds_re_null_and_report() {
        // Explicit secret flag (toggled password): value re-nulled host-side.
        let body = envelope(
            r#"{"nodes":[{"ref_id":"e1","role":"textbox","name":"Secret","value":"hunter2secret","secret":true,"disabled":false,"checked":false,"expanded":false,"selected":false,"focused":false}],"truncated":null,"unseen":[]}"#,
        );
        let snap = decode_snapshot(&body).expect("valid snapshot");
        assert_eq!(snap.nodes[0].value, None);
        // Value length cap reported through truncated.omitted.
        let long = "x".repeat(VALUE_CAP_CHARS + 50);
        let body = envelope(&format!(
            r#"{{"nodes":[{{"ref_id":"e1","role":"textbox","name":"N","value":"{long}","disabled":false,"checked":false,"expanded":false,"selected":false,"focused":false}}],"truncated":null,"unseen":[]}}"#
        ));
        let snap = decode_snapshot(&body).expect("valid snapshot");
        assert_eq!(
            snap.nodes[0].value.as_ref().unwrap().chars().count(),
            VALUE_CAP_CHARS
        );
        assert_eq!(snap.truncated.unwrap().omitted, 1);
        // Unseen count + string caps reported.
        let unseen: Vec<String> = (0..(UNSEEN_CAP + 5))
            .map(|_| r#"{"kind":"closed_shadow_root","host":"h"}"#.to_string())
            .collect();
        let body = envelope(&format!(
            r#"{{"nodes":[],"truncated":null,"unseen":[{}]}}"#,
            unseen.join(",")
        ));
        let snap = decode_snapshot(&body).expect("valid snapshot");
        assert_eq!(snap.unseen.len(), UNSEEN_CAP);
        assert_eq!(snap.truncated.unwrap().omitted, 5);
        // Oversized unseen src capped at STRING_CAP and reported.
        let long_src = "y".repeat(STRING_CAP_CHARS + 10);
        let body = envelope(&format!(
            r#"{{"nodes":[],"truncated":null,"unseen":[{{"kind":"cross_origin_iframe","src":"{long_src}","rect":{{"x":0.0,"y":0.0,"width":1.0,"height":1.0}}}}]}}"#
        ));
        let snap = decode_snapshot(&body).expect("valid snapshot");
        match &snap.unseen[0] {
            Unseen::CrossOriginIframe { src, .. } => {
                assert_eq!(src.chars().count(), STRING_CAP_CHARS)
            }
            other => panic!("{other:?}"),
        }
        assert!(snap.truncated.is_some());
        // Meta value cap + oversized first json_ld entry drop, both reported.
        let big = "z".repeat(JSON_LD_ENTRY_CAP_CHARS + 100);
        let body = envelope(&format!(
            r#"{{"text":"x","truncated":false,"omitted_chars":0,"structured":{{"json_ld":[{{"blob":"{big}"}}],"meta":{{"og:title":"{long}"}}}}}}"#
        ));
        let ex = decode_extract(&body, 50_000).unwrap();
        assert!(ex.structured.json_ld.is_empty());
        assert_eq!(
            ex.structured.meta["og:title"].chars().count(),
            META_VALUE_CAP_CHARS
        );
        assert!(ex.truncated);
        assert!(ex.omitted_chars > 0);
        // Error strings capped.
        let err = decode_envelope(&format!(
            r#"{{"ok":false,"error":{}}}"#,
            serde_json::json!("e".repeat(STRING_CAP_CHARS + 500))
        ))
        .unwrap_err();
        assert!(err.to_string().chars().count() <= STRING_CAP_CHARS + 20);
    }

    #[test]
    fn error_codes_are_stable_snake_case() {
        assert_eq!(DriverError::StaleRef.code(), "stale_ref");
        assert_eq!(DriverError::Obscured("x".into()).code(), "obscured");
        assert_eq!(
            DriverError::NotActionable { reason: "r" }.code(),
            "not_actionable"
        );
        assert_eq!(
            DriverError::TrustedInputUnavailable.code(),
            "trusted_input_unavailable"
        );
        assert_eq!(DriverError::TabNotVisible.code(), "tab_not_visible");
        assert_eq!(DriverError::FillNotAccepted.code(), "fill_not_accepted");
        assert_eq!(
            DriverError::WaitTimeout("loaded".into()).code(),
            "wait_timeout"
        );
        assert_eq!(DriverError::NavigationFailed.code(), "navigation_failed");
        assert_eq!(DriverError::CspBlocked("x".into()).code(), "csp_blocked");
        assert_eq!(DriverError::Js("x".into()).code(), "js_error");
        assert_eq!(DriverError::Timeout.code(), "timeout");
        assert_eq!(DriverError::TabNotFound.code(), "tab_not_found");
    }

    #[test]
    fn csp_blocked_unseen_and_error_mapping() {
        // All four unseen kinds round-trip, including csp_blocked (D-04).
        let body = envelope(
            r#"{"nodes":[],"truncated":null,"unseen":[{"kind":"csp_blocked","url":"https://example.test/x","error":"blocked by policy"},{"kind":"closed_shadow_root","host":"h"},{"kind":"cross_origin_iframe","src":"https://embed.test/","rect":{"x":1.0,"y":2.0,"width":3.0,"height":4.0}},{"kind":"canvas","rect":{"x":0.0,"y":0.0,"width":5.0,"height":5.0}}]}"#,
        );
        let snap = decode_snapshot(&body).expect("valid snapshot");
        assert_eq!(snap.unseen.len(), 4);
        assert!(matches!(snap.unseen[0], Unseen::CspBlocked { .. }));
        assert!(matches!(snap.unseen[1], Unseen::ClosedShadowRoot { .. }));
        assert!(matches!(snap.unseen[2], Unseen::CrossOriginIframe { .. }));
        assert!(matches!(snap.unseen[3], Unseen::Canvas { .. }));
        // Handshake/evaluation failures map to csp_blocked; unrelated JS errors stay js_error.
        for msg in [
            "ReferenceError: Can't find variable: __lume_page_driver",
            "__lume_page_driver is not defined",
            "SecurityError: blocked",
            "operation blocked",
        ] {
            let err = decode_envelope(&format!(
                r#"{{"ok":false,"error":{}}}"#,
                serde_json::json!(msg)
            ))
            .unwrap_err();
            assert!(matches!(err, DriverError::CspBlocked(_)), "{msg}");
        }
        let err = decode_envelope(r#"{"ok":false,"error":"ordinary failure"}"#).unwrap_err();
        assert!(matches!(err, DriverError::Js(_)));
        // Overlong obscured names and error messages are capped host-side.
        let long = "x".repeat(200);
        let err = decode_envelope(&format!(
            r#"{{"ok":false,"error":"obscured:div#{}"}}"#,
            long
        ))
        .unwrap_err();
        match err {
            DriverError::Obscured(s) => assert_eq!(s.chars().count(), NAME_CAP_CHARS),
            other => panic!("{other:?}"),
        }
        let err = decode_envelope(&format!(
            r#"{{"ok":false,"error":{}}}"#,
            serde_json::json!("e".repeat(STRING_CAP_CHARS + 100))
        ))
        .unwrap_err();
        assert!(err.to_string().chars().count() <= STRING_CAP_CHARS + 20);
    }

    #[test]
    fn double_encoded_envelope_and_missing_value_are_typed() {
        let inner = r#"{"ok":true,"value":{"nodes":[],"truncated":null,"unseen":[]}}"#;
        let outer = serde_json::json!(inner).to_string();
        let snap = decode_snapshot(&outer).expect("double-encoded snapshot decodes");
        assert!(snap.nodes.is_empty());
        assert!(matches!(
            decode_envelope(r#"{"ok":true}"#),
            Err(DriverError::Js(_))
        ));
        assert!(matches!(
            decode_envelope(r#"{"ok":true,"value":"#),
            Err(DriverError::Js(_))
        ));
    }

    #[test]
    fn input_type_password_and_combined_omitted() {
        // Prelude emits `input_type`; host re-nulls both spellings and secret flags.
        let body = envelope(
            r#"{"nodes":[{"ref_id":"e1","role":"textbox","name":"PW","value":"hunter2","input_type":"password","disabled":false,"checked":false,"expanded":false,"selected":false,"focused":false},{"ref_id":"e2","role":"textbox","name":"Secret","value":"s3cret","secret":true,"input_type":"text","disabled":false,"checked":false,"expanded":false,"selected":false,"focused":false}],"truncated":null,"unseen":[]}"#,
        );
        let snap = decode_snapshot(&body).expect("valid snapshot");
        assert_eq!(snap.nodes[0].value, None);
        assert_eq!(snap.nodes[1].value, None);
        // Prelude-reported omission accumulates with host cap excess.
        let nodes: Vec<String> = (1..=501)
            .map(|i| node_json("button", "B", "").replace("\"e1\"", &format!("\"e{i}\"")))
            .collect();
        let body = envelope(&format!(
            r#"{{"nodes":[{}],"truncated":{{"omitted":7,"hint":"scroll or scope"}},"unseen":[]}}"#,
            nodes.join(",")
        ));
        let snap = decode_snapshot(&body).expect("valid snapshot");
        assert_eq!(snap.nodes.len(), SNAPSHOT_NODE_CAP);
        assert_eq!(snap.truncated.unwrap().omitted, 8);
    }

    #[test]
    fn transcript_poll_states_and_byte_cap() {
        let poll = |v: serde_json::Value| {
            decode_transcript(&serde_json::json!({"ok": true, "value": v}).to_string()).unwrap()
        };
        assert_eq!(poll(serde_json::json!({"state": "pending"})), None);
        assert_eq!(poll(serde_json::json!({"state": "none"})), Some(None));
        assert_eq!(
            poll(serde_json::json!({"state": "ready", "text": ""})),
            Some(None)
        );
        let short = poll(serde_json::json!({"state": "ready", "text": "[0:01] oi\u{0007}"}));
        let short = short.unwrap().unwrap();
        assert_eq!((short.text.as_str(), short.truncated), ("[0:01] oi", false));
        // Three-byte characters: the cut must land between characters.
        let long = "あ".repeat(TRANSCRIPT_MAX_BYTES);
        let long = poll(serde_json::json!({"state": "ready", "text": format!("a{long}")}));
        let long = long.unwrap().unwrap();
        assert!(long.truncated && long.text.len() <= TRANSCRIPT_MAX_BYTES);
    }

    #[test]
    fn extract_structured_budget_and_meta_truncation() {
        let body = envelope(
            r#"{"text":"x","truncated":false,"omitted_chars":0,"structured":{"json_ld":[{"a":1},{"b":"0123456789012345678901234567890123456789"}],"meta":{"og:title":"T\u0000","og:description":123,"unknown":"drop"}}}"#,
        );
        // Limit 30 bounds the structured budget too: second entry drops, reported.
        let ex = decode_extract(&body, 30).unwrap();
        assert_eq!(ex.structured.json_ld.len(), 1);
        assert_eq!(ex.structured.json_ld[0]["a"], 1);
        assert!(ex.truncated);
        assert!(ex.omitted_chars > 0);
        assert_eq!(
            ex.structured.meta.get("og:title").map(String::as_str),
            Some("T")
        );
        assert!(!ex.structured.meta.contains_key("og:description"));
        assert!(!ex.structured.meta.contains_key("unknown"));
        assert_eq!(clamp_extract_limit(usize::MAX), EXTRACT_MAX_CHARS);
    }

    #[test]
    fn fixtures_present_and_self_contained() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let required = [
            "div-role-button.html",
            "shadow-closed.html",
            "csp-strict.html",
            "react-controlled.html",
            "vue-vmodel.html",
            "shadow-open.html",
            "xorigin-iframe.html",
            "xorigin-embed.html",
            "scroll-container.html",
            "delayed-render.html",
            "extract-page.html",
            "nested-cover.html",
            "password-toggle.html",
            "password-replace.html",
            "password-shadow.html",
            "password-iframe.html",
            "password-frame.html",
            "tamper.html",
            "deadlock.html",
            "effect.html",
            "hash-page.html",
            "nav-start.html",
            "nav-target.html",
        ];
        for name in required {
            let path = dir.join(name);
            let html = std::fs::read_to_string(&path)
                .unwrap_or_else(|e| panic!("missing fixture {}: {e}", path.display()));
            assert!(!html.is_empty(), "empty fixture {name}");
            let lower = html.to_ascii_lowercase();
            assert!(
                !lower.contains("@import"),
                "fixture {name} imports external CSS"
            );
            // No external <script src=...>; all framework UMD bodies are inlined.
            let mut rest = lower.as_str();
            while let Some(idx) = rest.find("<script") {
                rest = &rest[idx..];
                let end = rest.find('>').map(|i| i + 1).unwrap_or(rest.len());
                let tag = &rest[..end];
                assert!(
                    !(tag.contains("src=") && (tag.contains("http") || tag.contains("//"))),
                    "fixture {name} has an external script tag: {tag}"
                );
                rest = &rest[end..];
            }
        }
        let x = std::fs::read_to_string(dir.join("xorigin-iframe.html")).unwrap();
        assert!(x.contains("__LUME_PORT_B__/xorigin-embed.html"));
        for name in ["react-controlled.html", "vue-vmodel.html"] {
            let html = std::fs::read_to_string(dir.join(name)).unwrap();
            assert!(
                html.len() > 50_000,
                "{name} should inline the framework body"
            );
        }
    }
}

#[cfg(test)]
mod benchmark_suite {
    use std::collections::HashSet;

    /// Frozen suite (D-11): user-approved 22-site list, 2026-12-23.
    const SITES_JSON: &str = include_str!("../../../benchmarks/sites.json");

    #[test]
    fn frozen_suite_schema_count_and_categories() {
        let v: serde_json::Value =
            serde_json::from_str(SITES_JSON).expect("benchmarks/sites.json must parse");
        assert_eq!(v["suite"], 1);
        let sites = v["sites"].as_array().expect("sites array");
        assert_eq!(sites.len(), 22, "frozen suite is exactly the approved 22");
        assert!((20..=30).contains(&sites.len()));
        let mut categories = HashSet::new();
        for site in sites {
            for field in ["id", "url", "category", "task", "expect"] {
                let s = site[field].as_str().unwrap_or("");
                assert!(!s.is_empty(), "site {site} field {field} must be non-empty");
            }
            assert!(
                site["url"].as_str().unwrap().starts_with("https://"),
                "site url must be https: {site}"
            );
            categories.insert(site["category"].as_str().unwrap().to_string());
        }
        for required in [
            "login-form",
            "react-spa",
            "vue-spa",
            "search-flow",
            "shadow-dom",
            "cross-origin-iframe",
            "csp-strict",
            "cookie-banner",
            "infinite-scroll",
            "angular-spa",
            "docs-extract",
            "mixed-heavy",
            "control-sandbox",
        ] {
            assert!(categories.contains(required), "missing category {required}");
        }
    }

    #[test]
    fn frozen_suite_ids_unique_and_tasks_non_destructive() {
        let v: serde_json::Value = serde_json::from_str(SITES_JSON).unwrap();
        let sites = v["sites"].as_array().unwrap();
        let ids: Vec<&str> = sites.iter().map(|s| s["id"].as_str().unwrap()).collect();
        assert_eq!(
            ids,
            vec![
                "github-login",
                "codeberg-login",
                "wikipedia-login",
                "react-dev",
                "nextjs-org",
                "vercel-com",
                "vuejs-org",
                "nuxt-com",
                "angular-dev",
                "wikipedia-search",
                "hacker-news",
                "archive-org-search",
                "mdn-extract",
                "rust-lang",
                "youtube-heavy",
                "shoelace-button",
                "google-maps",
                "github-features-csp",
                "guardian-cookie",
                "unsplash-scroll",
                "books-toscrape",
                "the-internet",
            ]
        );
        assert_eq!(ids.iter().collect::<HashSet<_>>().len(), ids.len());
        let banned = [
            "purchase",
            "buy",
            "checkout",
            "pay",
            "delete",
            "sign up",
            "signup",
            "register",
            "create account",
            "credential",
            "password",
            "transfer",
            "send message",
        ];
        for site in sites {
            let task = site["task"].as_str().unwrap().to_ascii_lowercase();
            for word in banned {
                assert!(
                    !task.contains(word),
                    "destructive/forbidden task word {word} in {site}"
                );
            }
        }
    }
}
