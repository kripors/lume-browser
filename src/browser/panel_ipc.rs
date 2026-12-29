//! Panel wire types (copied shape from chrome_ipc.rs): internally
//! tagged serde enums; unknown commands parse to None and are dropped.
//! The panel handler closure's identity decides the source — a page
//! webview can never reach these commands (T-04-04).

use serde::{Deserialize, Serialize};

/// Panel -> host commands.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PanelCommand {
    /// Link click in agent text: host validates http/https and opens
    /// a new user tab. The panel never navigates itself.
    OpenUserTab {
        url: String,
    },
    /// Restart the agent after a crash (new conversation, D-03 reset).
    RestartAgent,
    /// Retry the last failed launch/prompt once.
    RetryLast,
    /// Dismiss the error card (host keeps no card state; for symmetry).
    DismissError,
    /// panel.js finished loading and can receive events.
    Ready,
    SendMessage {
        text: String,
        #[serde(default)]
        mentions: Vec<Mention>,
        /// Sent from the new-tab start view: begins a new conversation.
        #[serde(default)]
        fresh: bool,
    },
    /// Reopen a saved conversation (new-tab list).
    OpenChat {
        id: String,
    },
    DeleteChat {
        id: String,
    },
    /// The user typed "@": the host answers with `MentionTabs`.
    ListMentionTabs,
    Stop,
    NewConversation,
    /// Gate card answer (host-issued pending id only).
    /// `remember` defaults to false for backwards compatibility and is
    /// ignored for kinds `tab` and `wake` (and `pay`).
    AnswerPermission {
        pending_id: u64,
        allow: bool,
        #[serde(default)]
        remember: bool,
    },
    /// Per-conversation read-only switch (S-06).
    SetReadOnly {
        on: bool,
    },
    /// Pause the launched agent in this conversation (S-09).
    PauseAgent,
    /// Pause the launched agent and bring its current tab to the front (S-09).
    TakeOverAgent,
    /// Resume a paused agent (S-09).
    ResumeAgent,
    /// Open the audit drawer and stream recent entries (S-10).
    OpenAudit,
    /// Close the audit drawer and stop periodic refreshes (S-10).
    CloseAudit,
    /// "Allow this tab" by host-issued line id (never a tab id).
    AllowTabByLine {
        line_id: u64,
    },
    /// Esc in the composer: close the panel (draft/turn kept).
    ClosePanel,
    /// Drag-resize: host clamps stored width 280..480 (never persisted);
    /// panel JS never decides bounds.
    ResizePanel {
        width: f64,
    },
    /// Agent picker changed (host decides silent switch vs the
    /// switch warning bar; the picker is not authoritative).
    PickAgent {
        id: String,
        /// Picked on the start view, where no conversation is on screen:
        /// nothing to warn about.
        #[serde(default)]
        fresh: bool,
    },
    /// The model list was opened and nothing is known yet: the host
    /// starts the agent to ask it and answers with `Models`.
    ListModels,
    /// Use this model from now on (host-issued value only).
    PickModel {
        value: String,
    },
    /// Warning-bar confirmation: end the current agent process
    /// group and start the picked agent's conversation.
    ConfirmSwitch,
    /// Warning-bar cancel (Keep button or Esc): keep the conversation.
    CancelSwitch,
}

/// One picker option, rendered from the host's AgentDef registry.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentOption {
    pub id: String,
    pub name: String,
}

/// An "@tab" in a message: the tab it points to and the name shown.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Mention {
    pub id: u64,
    pub label: String,
}

/// One tab offered by the "@" list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MentionTab {
    pub id: u64,
    pub label: String,
    pub host: String,
}

/// One saved conversation in the new-tab list.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatItem {
    pub id: String,
    pub title: String,
    pub agent: String,
    pub updated_at: i64,
}

/// Host -> panel events, pushed via `evaluate_script`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PanelEvent {
    AssistantMarkdown {
        seq: u64,
        message_id: String,
        complete: bool,
        nodes: serde_json::Value,
    },
    /// Bridge tool line (host-mapped phrase; never tool arguments).
    ToolLine {
        seq: u64,
        call_id: u64,
        phrase: String,
        done_phrase: String,
        state: String,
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
    /// Agent-start phase line (Finding/Starting/Waiting).
    StartingPhase {
        text: String,
    },
    /// Host-built error card (exact UI-SPEC copy; one at a time).
    ErrorCard {
        kind: String,
        heading: String,
        body: String,
        reason: Option<String>,
        primary_label: String,
        /// Install link opened host-side as a user tab (never
        /// navigated to by the panel itself).
        link_url: Option<String>,
        link_label: Option<String>,
    },
    /// One polite announcement per completed agent message.
    AgentReplied {
        text: String,
    },
    /// The user opened the panel: the composer takes the cursor.
    PanelOpened,
    /// Transcript cleared host-side (new conversation): panel resets.
    ConversationReset,
    /// Gate question became visible (host-snapshotted, sanitized text).
    PermissionAsked {
        pending_id: u64,
        agent: String,
        verb: String,
        tab_title: String,
        host: String,
        kind: String,
        target: String,
        can_remember: bool,
    },
    /// Per-conversation read-only state (S-06): emitted on Ready and change.
    ReadOnlyState {
        on: bool,
    },
    /// Status strip state (S-09): `hidden`, `working`, or `paused`.
    AgentStatus {
        state: String,
        tab: String,
        step: String,
    },
    /// Recent audit log entries, newest first (S-10).
    AuditLog {
        entries: Vec<super::audit::AuditEntry>,
    },
    /// The visible question resolved (answered, expired, cancelled).
    PermissionResolved {
        pending_id: u64,
    },
    /// Any D-03 question pending (visible or queued): composer blocked.
    GateWaiting {
        waiting: bool,
    },
    /// Host-built thread line; `allow_line_id` carries the trailing
    /// "Allow this tab" button for recorded-no lines.
    SystemLine {
        text: String,
        allow_line_id: Option<u64>,
    },
    /// Host confirmed an "Allow this tab" line: its button disappears.
    AllowTabConfirmed {
        line_id: u64,
    },
    /// Live context chip label for the next message (D-04).
    ChipState {
        label: String,
    },
    /// The new tab in front, which the chat fills; None beside a page.
    HomeState {
        tab: Option<u64>,
    },
    /// Saved conversations, newest first.
    Chats {
        items: Vec<ChatItem>,
        current: Option<String>,
    },
    /// A saved conversation was reopened: show these events again.
    ChatOpened {
        events: Vec<PanelEvent>,
    },
    /// A message the user sent earlier (only inside `ChatOpened`; the
    /// panel draws a new one itself).
    UserMessage {
        text: String,
        chip: String,
    },
    /// Open tabs of this window for the "@" list.
    MentionTabs {
        tabs: Vec<MentionTab>,
    },
    /// A summary was requested host-side: panel appends the user-side
    /// "Summarize this page" line with this frozen chip label and
    /// moves focus to the message list.
    SummaryRequested {
        chip_label: String,
    },
    /// Picker options + the active agent (panel open, after any
    /// pick/confirm/cancel). The select renders from this list.
    AgentList {
        options: Vec<AgentOption>,
        active_id: String,
    },
    /// The picked agent's models. `options` is None until it was asked;
    /// `name` is the one in use, empty when unknown.
    Models {
        current: String,
        name: String,
        options: Option<Vec<crate::acp::client::ModelItem>>,
    },
    /// Inline switch warning: the conversation has messages, so the
    /// switch needs confirmation before anything ends.
    SwitchWarning {
        from_id: String,
        to_id: String,
        from_name: String,
        to_name: String,
    },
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
                text: "hi".to_string(),
                mentions: vec![],
                fresh: false,
            })
        );
        assert_eq!(
            parse_panel_command(
                r#"{"type":"send_message","text":"@A","mentions":[{"id":3,"label":"A"}]}"#
            ),
            Some(PanelCommand::SendMessage {
                text: "@A".to_string(),
                mentions: vec![Mention {
                    id: 3,
                    label: "A".to_string()
                }],
                fresh: false,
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
        let wire = serde_json::to_string(&PanelEvent::AssistantMarkdown {
            seq: 7,
            message_id: "msg-1".to_string(),
            complete: true,
            nodes: serde_json::json!({"t":"root","c":[]}),
        })
        .unwrap();
        assert_eq!(
            wire,
            r#"{"type":"assistant_markdown","seq":7,"message_id":"msg-1","complete":true,"nodes":{"t":"root","c":[]}}"#
        );
        // Phase 5 wire contract: answer_permission (with and without remember),
        // set_read_only, read_only_state, and extended permission_asked.
        assert_eq!(
            parse_panel_command(r#"{"type":"answer_permission","pending_id":9,"allow":true}"#),
            Some(PanelCommand::AnswerPermission {
                pending_id: 9,
                allow: true,
                remember: false,
            })
        );
        assert_eq!(
            parse_panel_command(
                r#"{"type":"answer_permission","pending_id":9,"allow":true,"remember":true}"#
            ),
            Some(PanelCommand::AnswerPermission {
                pending_id: 9,
                allow: true,
                remember: true,
            })
        );
        assert_eq!(
            parse_panel_command(r#"{"type":"set_read_only","on":true}"#),
            Some(PanelCommand::SetReadOnly { on: true })
        );
        assert_eq!(
            serde_json::to_string(&PanelEvent::ReadOnlyState { on: true }).unwrap(),
            r#"{"type":"read_only_state","on":true}"#
        );
        assert_eq!(
            serde_json::to_string(&PanelEvent::PermissionAsked {
                pending_id: 4,
                agent: "Claude".into(),
                verb: "click".into(),
                tab_title: "Shop".into(),
                host: "shop.example".into(),
                kind: "pay".into(),
                target: "Pay now".into(),
                can_remember: false,
            })
            .unwrap(),
            r#"{"type":"permission_asked","pending_id":4,"agent":"Claude","verb":"click","tab_title":"Shop","host":"shop.example","kind":"pay","target":"Pay now","can_remember":false}"#
        );
        // Phase 5 Plan 05-03 wire contract: pause/take_over/resume, audit open/close,
        // agent_status, and audit_log.
        assert_eq!(
            parse_panel_command(r#"{"type":"pause_agent"}"#),
            Some(PanelCommand::PauseAgent)
        );
        assert_eq!(
            parse_panel_command(r#"{"type":"take_over_agent"}"#),
            Some(PanelCommand::TakeOverAgent)
        );
        assert_eq!(
            parse_panel_command(r#"{"type":"resume_agent"}"#),
            Some(PanelCommand::ResumeAgent)
        );
        assert_eq!(
            parse_panel_command(r#"{"type":"open_audit"}"#),
            Some(PanelCommand::OpenAudit)
        );
        assert_eq!(
            parse_panel_command(r#"{"type":"close_audit"}"#),
            Some(PanelCommand::CloseAudit)
        );
        assert_eq!(
            serde_json::to_string(&PanelEvent::AgentStatus {
                state: "paused".into(),
                tab: "Shop".into(),
                step: "Clicking in Shop".into(),
            })
            .unwrap(),
            r#"{"type":"agent_status","state":"paused","tab":"Shop","step":"Clicking in Shop"}"#
        );
        assert_eq!(
            serde_json::to_string(&PanelEvent::AuditLog {
                entries: vec![super::super::audit::AuditEntry {
                    time_ms: 42,
                    agent: "Claude".into(),
                    tab: "Shop".into(),
                    host: "shop.example".into(),
                    action: "click".into(),
                    target: "Pay".into(),
                    decision: "allowed_once".into(),
                    outcome: "ok".into(),
                }],
            })
            .unwrap(),
            r#"{"type":"audit_log","entries":[{"time_ms":42,"agent":"Claude","tab":"Shop","host":"shop.example","action":"click","target":"Pay","decision":"allowed_once","outcome":"ok"}]}"#
        );
    }
}
