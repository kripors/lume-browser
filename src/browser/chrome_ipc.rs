use serde::{Deserialize, Serialize};

/// Chrome -> host commands (T-01-01: serde-decoded, unknown variants rejected).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChromeCommand {
    Navigate { input: String },
    Reload,
    Stop,
    Back,
    Forward,
    FocusAddressBar,
    Retry,
}

/// Host -> chrome events, pushed via `evaluate_script`.
#[allow(clippy::enum_variant_names)] // variant names are the plan-mandated IPC contract
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ChromeEvent {
    TitleChanged { title: String },
    /// `None` = load finished/stopped (hide bar, show reload).
    ProgressChanged { progress: Option<f64> },
    FaviconChanged { url: Option<String> },
    SecureStateChanged { secure: bool },
    UrlChanged { url: String },
    NavigationStateChanged { can_go_back: bool, can_go_forward: bool },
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
            parse_command(r#"{"type":"navigate","input":"example.com"}"#),
            Some(ChromeCommand::Navigate { input: "example.com".into() })
        );
        assert_eq!(parse_command(r#"{"type":"reload"}"#), Some(ChromeCommand::Reload));
        assert_eq!(parse_command(r#"{"type":"stop"}"#), Some(ChromeCommand::Stop));
    }

    #[test]
    fn unknown_or_malformed_rejected() {
        assert_eq!(parse_command(r#"{"type":"__pwned"}"#), None);
        assert_eq!(parse_command(r#"{"type":"navigate"}"#), None);
        assert_eq!(parse_command("not json"), None);
        assert_eq!(parse_command(""), None);
    }

    #[test]
    fn events_round_trip() {
        let json = serde_json::to_string(&ChromeEvent::ProgressChanged { progress: Some(0.5) }).unwrap();
        assert_eq!(json, r#"{"type":"progress_changed","progress":0.5}"#);
    }
}
