//! Connection data, address rules and key redaction for lume-agent.

use std::fmt;
use std::path::PathBuf;

use url::{Host, Url};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApiErrorKind {
    Auth,
    RateLimit,
    Model,
    Unreachable,
    BadResponse,
    Service,
}

impl ApiErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auth => "auth",
            Self::RateLimit => "rate_limit",
            Self::Model => "model",
            Self::Unreachable => "unreachable",
            Self::BadResponse => "bad_response",
            Self::Service => "service",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ApiError {
    pub kind: ApiErrorKind,
    pub message: String,
}

impl ApiError {
    pub fn new(kind: ApiErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
    pub fn model(message: impl Into<String>) -> Self {
        Self::new(ApiErrorKind::Model, message)
    }
    pub fn unreachable(message: impl Into<String>) -> Self {
        Self::new(ApiErrorKind::Unreachable, message)
    }
    pub fn bad_response(message: impl Into<String>) -> Self {
        Self::new(ApiErrorKind::BadResponse, message)
    }
    pub fn service(message: impl Into<String>) -> Self {
        Self::new(ApiErrorKind::Service, message)
    }
}

/// ACP error data for every failure from session/new, session/resume or a
/// prompt: `data.lumeApi` is the kind string.
pub fn acp_error(error: &ApiError) -> agent_client_protocol::Error {
    let mut acp = agent_client_protocol::Error::internal_error()
        .data(serde_json::json!({ "lumeApi": error.kind.as_str() }));
    acp.message = clean_error_message(&error.message, "");
    acp
}

/// One readable line, at most 280 characters, with the key removed.
pub fn clean_error_message(raw: &str, key: &str) -> String {
    let without_key = if key.is_empty() {
        raw.to_string()
    } else {
        raw.replace(key, "[removed]")
    };
    let cleaned: String = without_key
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = collapsed.chars();
    let mut out: String = chars.by_ref().take(280).collect();
    if chars.next().is_some() {
        out = out.chars().take(279).collect();
        out.push('…');
    }
    if out.is_empty() {
        "The service could not complete the request.".into()
    } else {
        out
    }
}

/// Stream-safe redaction: never sends a key, even when the service splits it
/// across chunks, and does not delay ordinary text.
pub struct StreamRedactor {
    key: String,
    pending: String,
}

impl StreamRedactor {
    pub fn new(key: &str) -> Self {
        Self {
            key: key.to_string(),
            pending: String::new(),
        }
    }

    pub fn push(&mut self, delta: &str) -> String {
        if self.key.is_empty() {
            return delta.to_string();
        }
        self.pending.push_str(delta);
        self.pending = self.pending.replace(&self.key, "[removed]");
        // Hold back only a suffix that could be the start of a key split
        // across the next chunk.
        let mut hold = 0usize;
        for (i, ch) in self.key.char_indices() {
            let n = i + ch.len_utf8();
            if n >= self.key.len() {
                break;
            }
            let prefix = &self.key[..n];
            if self.pending.ends_with(prefix)
                && prefix.len() > hold
                && self.pending.is_char_boundary(self.pending.len() - n)
            {
                hold = n;
            }
        }
        if hold == 0 {
            return std::mem::take(&mut self.pending);
        }
        let split = self.pending.len() - hold;
        let out = self.pending[..split].to_string();
        self.pending = self.pending[split..].to_string();
        out
    }

    pub fn finish(&mut self) -> String {
        let rest = std::mem::take(&mut self.pending);
        if self.key.is_empty() {
            rest
        } else {
            rest.replace(&self.key, "[removed]")
        }
    }
}

#[derive(Clone)]
pub struct ApiConfig {
    pub base_url: String,
    pub key: String,
    pub model: String,
    pub sessions_dir: PathBuf,
    /// True only for opencode.ai; controls `x-opencode-session`.
    pub is_opencode: bool,
}

impl fmt::Debug for ApiConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiConfig")
            .field("base_url", &self.base_url)
            .field("key", &"<redacted>")
            .field("model", &self.model)
            .field("sessions_dir", &self.sessions_dir)
            .field("is_opencode", &self.is_opencode)
            .finish()
    }
}

pub fn validate_base_url(raw: &str) -> Result<(String, bool), ApiError> {
    let authority = raw
        .split_once("://")
        .map_or("", |(_, rest)| rest)
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("");
    if raw.chars().any(|c| c.is_whitespace() || c.is_control())
        || authority.is_empty()
        || authority.contains('@')
    {
        return Err(ApiError::service("The service address is not allowed."));
    }
    let parsed =
        Url::parse(raw).map_err(|_| ApiError::service("The service address is not allowed."))?;
    let https = parsed.scheme() == "https";
    let loopback = parsed.host().is_some_and(|host| match host {
        Host::Domain(name) => name.eq_ignore_ascii_case("localhost"),
        Host::Ipv4(ip) => ip.is_loopback(),
        Host::Ipv6(ip) => ip.is_loopback(),
    });
    if !(https || (parsed.scheme() == "http" && loopback)) {
        return Err(ApiError::service(
            "The service address must use https, or http on localhost.",
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err(ApiError::service(
            "The service address must not include a user or password.",
        ));
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        return Err(ApiError::service(
            "The service address must not include a query or fragment.",
        ));
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err(ApiError::service("The service address has no host."));
    }
    let base_url = parsed.as_str().trim_end_matches('/').to_string();
    let is_opencode = parsed
        .host_str()
        .is_some_and(|h| h.eq_ignore_ascii_case("opencode.ai"));
    Ok((base_url, is_opencode))
}

impl ApiConfig {
    pub fn from_meta(
        meta: Option<&serde_json::Map<String, serde_json::Value>>,
    ) -> Result<Self, ApiError> {
        let api = meta
            .and_then(|m| m.get("lumeApi"))
            .and_then(|v| v.as_object())
            .ok_or_else(|| ApiError::service("The API connection details are missing."))?;
        let field = |name: &str| -> Result<&str, ApiError> {
            api.get(name)
                .and_then(|v| v.as_str())
                .ok_or_else(|| ApiError::service("The API connection details are incomplete."))
        };
        let base_raw = field("baseUrl")?;
        let key = field("key")?.to_string();
        let model = field("model")?.to_string();
        let sessions = field("sessionsDir")?;
        let (base_url, is_opencode) = validate_base_url(base_raw)?;
        let sessions_dir = PathBuf::from(sessions);
        if !sessions_dir.is_absolute() || sessions.contains('\0') {
            return Err(ApiError::service(
                "The conversation history folder must be an absolute path.",
            ));
        }
        Ok(Self {
            base_url,
            key,
            model,
            sessions_dir,
            is_opencode,
        })
    }

    pub fn redact(&self, text: &str) -> String {
        if self.key.is_empty() {
            text.to_string()
        } else {
            text.replace(&self.key, "[removed]")
        }
    }

    /// Service text for a one-line label: no key, no control characters and
    /// none of the marks that reorder text.
    pub fn clean_label(&self, text: &str) -> String {
        self.redact(text)
            .chars()
            .filter(|c| {
                !c.is_control() && !matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
            })
            .take(200)
            .collect()
    }

    pub fn error(&self, error: ApiError) -> ApiError {
        ApiError {
            kind: error.kind,
            message: clean_error_message(&error.message, &self.key),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_url_rules() {
        assert!(validate_base_url("https://opencode.ai/inference/go/openai/v1").is_ok());
        assert!(
            validate_base_url("https://opencode.ai/inference/go/openai/v1")
                .unwrap()
                .1
        );
        assert!(!validate_base_url("http://localhost:1234/v1").unwrap().1);
        assert_eq!(
            validate_base_url("https://opencode.ai/inference/go/openai/v1/")
                .unwrap()
                .0,
            "https://opencode.ai/inference/go/openai/v1"
        );
        for ok in [
            "http://localhost:1234/v1",
            "http://127.0.0.1:9",
            "http://127.5.6.7/v1",
            "http://[::1]:8080/v1",
        ] {
            assert!(validate_base_url(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "ftp://localhost/v1",
            "http://example.com/v1",
            "https://user:pass@example.com/v1",
            "https://example.com/v1?x=1",
            "https://example.com/v1#frag",
            " https://example.com/v1",
            "https://@example.com/v1",
            "https://example.com/v1\t/sub",
            "http://localhost\\@evil.com/v1",
        ] {
            assert!(validate_base_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn redactor_handles_split_key_and_ordinary_text() {
        let mut r = StreamRedactor::new("sk-secret");
        let mut out = String::new();
        out.push_str(&r.push("hello world "));
        assert_eq!(out, "hello world ");
        out.push_str(&r.push("sk-sec"));
        out.push_str(&r.push("ret done"));
        out.push_str(&r.finish());
        assert_eq!(out, "hello world [removed] done");
    }

    #[test]
    fn error_message_is_one_line_bounded_and_without_key() {
        let raw = format!("bad key sk-123\nsecond {}", "x".repeat(400));
        let clean = clean_error_message(&raw, "sk-123");
        assert!(!clean.contains("sk-123"));
        assert!(!clean.contains('\n'));
        assert!(clean.chars().count() <= 280);
    }
}
