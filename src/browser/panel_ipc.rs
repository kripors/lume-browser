//! Panel wire types (copied shape from chrome_ipc.rs): internally
//! tagged serde enums; unknown commands parse to None and are dropped.
//! The panel handler closure's identity decides the source — a page
//! webview can never reach these commands (T-04-04).

use serde::{Deserialize, Serialize};

/// Panel -> host commands.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PanelCommand {
    /// panel.js finished loading and can receive events.
    Ready,
    SendMessage {
        text: String,
    },
    Stop,
    NewConversation,
    /// Esc in the composer: close the panel (draft/turn kept).
    ClosePanel,
}

/// Host -> panel events, pushed via `evaluate_script`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PanelEvent {
    AssistantChunk {
        text: String,
    },
    TurnFinished {
        stop_reason: String,
    },
    /// Stop ended the turn (partial text kept). `killed`: the agent
    /// ignored cancel and its process group was terminated.
    TurnStopped {
        killed: bool,
    },
    /// Previous process died (crash or escalation kill): the next
    /// prompt started a new process/new conversation.
    NewConversationStarted,
    AgentError {
        code: String,
    },
    AgentExited {
        code: String,
    },
    /// The user opened the panel: the composer takes the cursor.
    PanelOpened,
    /// Transcript cleared host-side (new conversation): panel resets.
    ConversationReset,
}

pub fn parse_panel_command(body: &str) -> Option<PanelCommand> {
    serde_json::from_str(body).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn panel_command_roundtrip_and_unknown_rejected() {
        assert_eq!(
            parse_panel_command(r#"{"type":"send_message","text":"hi"}"#),
            Some(PanelCommand::SendMessage {
                text: "hi".to_string()
            })
        );
        assert_eq!(
            parse_panel_command(r#"{"type":"stop"}"#),
            Some(PanelCommand::Stop)
        );
        let wire = serde_json::to_string(&PanelEvent::TurnStopped { killed: true }).unwrap();
        assert_eq!(wire, r#"{"type":"turn_stopped","killed":true}"#);
        let wire = serde_json::to_string(&PanelEvent::NewConversationStarted).unwrap();
        assert_eq!(wire, r#"{"type":"new_conversation_started"}"#);
        assert_eq!(
            parse_panel_command(r#"{"type":"new_conversation"}"#),
            Some(PanelCommand::NewConversation)
        );
        assert_eq!(
            parse_panel_command(r#"{"type":"navigate","input":"x"}"#),
            None
        );
        assert_eq!(parse_panel_command("not json"), None);
        let wire = serde_json::to_string(&PanelEvent::AssistantChunk {
            text: "hi".to_string(),
        })
        .unwrap();
        assert_eq!(wire, r#"{"type":"assistant_chunk","text":"hi"}"#);
    }
}
