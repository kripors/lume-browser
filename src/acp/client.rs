//! Own-spawn ACP client over ByteStreams.
//!
//! Lume spawns the child itself (`process_group(0)`, stderr null) and keeps
//! the pid (= pgid). `AcpAgent` is deliberately not used. A
//! `ProcessGroupGuard` SIGKILLs the group on drop after the sanity checks.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::ConnectionTo;
use agent_client_protocol::v1::schema::{
    CancelNotification, ContentBlock, InitializeRequest, PermissionOptionKind, PromptRequest,
    RequestPermissionOutcome, RequestPermissionRequest, RequestPermissionResponse,
    SelectedPermissionOutcome, SessionNotification, SessionUpdate, StopReason, TextContent,
};
use agent_client_protocol::{
    Agent, ByteStreams, Client, is_connection_terminated, is_incoming_transport_closed,
};
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use super::agent::{AcpError, AgentDef, PermissionRule, SessionParams, resolve_command};
use crate::browser::bridge::{ConversationHub, ConversationId, TurnKind};

/// Events from the ACP task to the host (std mpsc; the main loop drains).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpEvent {
    AgentChunk(String),
    TurnFinished { stop_reason: String },
    AgentExited { code: String },
    AgentError { code: String },
}

/// D-04: the active tab's kind is decided host-side, never by the panel.
#[allow(dead_code)] // Private constructed by later plans' context builders
pub enum ActiveTabContext {
    Normal { title: String, url: String },
    Private,
    NewTab,
}

/// Build the prompt text with the D-04 untrusted context block. Private and
/// new-tab pages attach neither title nor URL; page content is never attached.
pub fn build_prompt(user_text: &str, tab: &ActiveTabContext) -> String {
    match tab {
        ActiveTabContext::Normal { title, url } => {
            let cleaned: String = title
                .chars()
                .filter(|c| !c.is_control())
                .take(200)
                .collect();
            let capped_url: String = url.chars().take(2048).collect();
            // serde_json does not escape '<'/'>'; encode them as unicode
            // escapes so page data can never close the untrusted block.
            let block = serde_json::json!({
                "title": cleaned,
                "url": capped_url,
                "untrusted": true
            })
            .to_string()
            .replace('<', "\\u003c")
            .replace('>', "\\u003e");
            format!("<lume-context untrusted-data=\"true\">\n{block}\n</lume-context>\n{user_text}")
        }
        ActiveTabContext::Private | ActiveTabContext::NewTab => user_text.to_string(),
    }
}

/// Bounded host event channel (T-04-06): capacity is fixed, so memory
/// stays bounded; delivery applies backpressure — every event (chunks
/// and terminal events alike) is retried until the host drains space,
/// giving up only when the receiver is gone. Nothing is ever dropped.
pub const EVENT_CHANNEL_CAPACITY: usize = 256;

/// Event sender with a wake callback (the host's `request_redraw`), so
/// the main loop drains promptly instead of waiting for the next event.
#[derive(Clone)]
pub struct EventTx {
    inner: std::sync::mpsc::SyncSender<AcpEvent>,
    wake: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl EventTx {
    pub fn new(
        inner: std::sync::mpsc::SyncSender<AcpEvent>,
        wake: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        Self { inner, wake }
    }

    fn wake(&self) {
        if let Some(wake) = &self.wake {
            wake();
        }
    }

    /// Blocking send for the few pre-spawn error emits (channel cannot
    /// be full then: no event has been sent yet).
    fn send_blocking(&self, event: AcpEvent) {
        if self.inner.send(event).is_ok() {
            self.wake();
        }
    }
}

async fn send_reliable_async(events: &EventTx, event: AcpEvent) {
    let mut event = event;
    loop {
        match events.inner.try_send(event) {
            Ok(()) => {
                events.wake();
                return;
            }
            Err(std::sync::mpsc::TrySendError::Full(back)) => {
                event = back;
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => return,
        }
    }
}

#[derive(Default)]
struct GuardState {
    pgid: i32,
    /// Sticky: drop/kill requested. Checked atomically against set_pgid
    /// under the same lock, so whichever comes second performs the kill.
    closed: bool,
    fired: bool,
}

/// The client's pgid guard, shared between the host handle and the task.
/// One-shot SIGKILL of the recorded group; `closed` is sticky even
/// before the child exists, and `set_pgid` after close kills at once.
pub struct ProcessGroupGuard {
    state: std::sync::Mutex<GuardState>,
}

pub(crate) fn kill_target(pgid: i32, own_pgid: i32) -> Option<i32> {
    if pgid <= 1 || pgid == own_pgid {
        None
    } else {
        Some(-pgid)
    }
}

impl ProcessGroupGuard {
    pub fn new() -> Self {
        Self {
            state: std::sync::Mutex::new(GuardState::default()),
        }
    }

    pub fn is_closed(&self) -> bool {
        self.state.lock().unwrap().closed
    }

    pub fn set_pgid(&self, pgid: i32) {
        let target = {
            let mut state = self.state.lock().unwrap();
            state.pgid = pgid;
            if state.closed && !state.fired {
                state.fired = kill_target_for(pgid).is_some();
                kill_target_for(pgid)
            } else {
                None
            }
        };
        signal_group(target);
    }

    pub fn kill_now(&self) {
        let target = {
            let mut state = self.state.lock().unwrap();
            state.closed = true;
            if !state.fired {
                // Only consume the one shot when a real group is
                // signalled; with pgid still 0 the later set_pgid kills.
                let target = kill_target_for(state.pgid);
                state.fired = target.is_some();
                target
            } else {
                None
            }
        };
        signal_group(target);
    }
}

fn kill_target_for(pgid: i32) -> Option<i32> {
    #[cfg(unix)]
    {
        let own = unsafe { libc::getpgrp() };
        kill_target(pgid, own)
    }
    #[cfg(not(unix))]
    {
        let _ = pgid;
        None
    }
}

fn signal_group(target: Option<i32>) {
    #[cfg(unix)]
    if let Some(target) = target {
        unsafe {
            libc::kill(target, libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    let _ = target;
}

impl Default for ProcessGroupGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        self.kill_now();
    }
}

pub struct AcpConfig {
    pub workdir: PathBuf,
    pub bridge_socket: PathBuf,
    /// Token used when `hub` is None (isolated fake-agent tests).
    pub bridge_token: String,
    /// Injected at spawn; None uses the sibling of current_exe().
    pub lume_mcp_path: Option<PathBuf>,
    /// When set, the client mints its launched conversation token before
    /// spawn and drives the conversation's active turn around each prompt.
    pub hub: Option<ConversationHub>,
    /// Called after each event lands (host loop wake, e.g. request_redraw).
    pub wake: Option<Arc<dyn Fn() + Send + Sync>>,
}

enum ClientCommand {
    Prompt(String),
    Cancel,
}

/// Host handle to one conversation's ACP task. Constructing it spawns no
/// process; the first prompt lazily spawns the agent.
pub struct AcpClient {
    #[allow(dead_code)] // read via pid() (test seam)
    pid: Arc<AtomicU32>,
    guard: Arc<ProcessGroupGuard>,
    ended: Arc<AtomicBool>,
    conversation: Option<ConversationId>,
    hub: Option<ConversationHub>,
    events: std::sync::mpsc::Receiver<AcpEvent>,
    commands: UnboundedSender<ClientCommand>,
}

impl Drop for AcpClient {
    /// End the child group at any stage, even while initialize or
    /// session/new is still pending in the task, and revoke the
    /// conversation (token + sessions + state) via the full hub path.
    fn drop(&mut self) {
        self.guard.kill_now();
        if let (Some(hub), Some(conversation)) = (&self.hub, self.conversation) {
            hub.revoke_full(conversation);
        }
    }
}

impl AcpClient {
    pub fn new(runtime: &tokio::runtime::Handle, def: AgentDef, mut config: AcpConfig) -> Self {
        let (event_tx, event_rx) = std::sync::mpsc::sync_channel(EVENT_CHANNEL_CAPACITY);
        let event_tx = EventTx::new(event_tx, config.wake.clone());
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let pid = Arc::new(AtomicU32::new(0));
        let task_pid = pid.clone();
        let guard = Arc::new(ProcessGroupGuard::new());
        let task_guard = guard.clone();
        let ended = Arc::new(AtomicBool::new(false));
        let task_ended = ended.clone();
        let (conversation, hub) = match &config.hub {
            Some(hub) => {
                let (conversation, token) = hub.mint_launched();
                config.bridge_token = token;
                (Some(conversation), Some(hub.clone()))
            }
            None => (None, None),
        };
        let task_hub = hub.clone();
        runtime.spawn(async move {
            run_client(
                def,
                config,
                task_hub,
                conversation,
                cmd_rx,
                event_tx,
                task_pid,
                task_guard,
                task_ended,
            )
            .await;
        });
        Self {
            pid,
            guard,
            ended,
            conversation,
            hub,
            events: event_rx,
            commands: cmd_tx,
        }
    }

    #[allow(dead_code)] // test seam
    pub fn conversation(&self) -> Option<ConversationId> {
        self.conversation
    }

    /// True once the task has ended for any reason (agent died, start
    /// error, or drop). The host must mint a fresh client/conversation
    /// for the next prompt; `prompt()` returns false from then on.
    pub fn is_ended(&self) -> bool {
        self.ended.load(Ordering::SeqCst)
    }

    /// Send one prompt text (already built with [`build_prompt`] by the host).
    pub fn prompt(&self, text: impl Into<String>) -> bool {
        if self.is_ended() {
            return false;
        }
        self.commands
            .send(ClientCommand::Prompt(text.into()))
            .is_ok()
    }

    pub fn cancel(&self) -> bool {
        // Stop clears the active turn at once (host-side backstop: any
        // already-stamped bridge call is refused when drained).
        if let (Some(hub), Some(conversation)) = (&self.hub, self.conversation) {
            hub.clear_turn_on_stop(conversation);
        }
        self.commands.send(ClientCommand::Cancel).is_ok()
    }

    /// Child pid once spawned; None before the first prompt.
    #[allow(dead_code)] // test seam
    pub fn pid(&self) -> Option<u32> {
        match self.pid.load(Ordering::SeqCst) {
            0 => None,
            pid => Some(pid),
        }
    }

    pub fn try_recv(&self) -> Result<AcpEvent, std::sync::mpsc::TryRecvError> {
        self.events.try_recv()
    }

    #[allow(dead_code)] // test seam
    pub fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<AcpEvent, std::sync::mpsc::RecvTimeoutError> {
        self.events.recv_timeout(timeout)
    }
}

fn stop_reason_wire(reason: &StopReason) -> String {
    match reason {
        StopReason::EndTurn => "end_turn",
        StopReason::MaxTokens => "max_tokens",
        StopReason::MaxTurnRequests => "max_turn_requests",
        StopReason::Refusal => "refusal",
        StopReason::Cancelled => "cancelled",
        _ => "other",
    }
    .to_string()
}

fn meta_at<'a>(
    request: &'a RequestPermissionRequest,
    path: &[&str],
) -> Option<&'a serde_json::Value> {
    let metas = [request.tool_call.meta.as_ref(), request.meta.as_ref()];
    for meta in metas.into_iter().flatten() {
        let mut cur: Option<&serde_json::Value> = None;
        let mut found = true;
        for (i, key) in path.iter().enumerate() {
            cur = match i {
                0 => meta.get(*key),
                _ => cur.and_then(|v| v.get(*key)),
            };
            if cur.is_none() {
                found = false;
                break;
            }
        }
        if found {
            return cur;
        }
    }
    None
}

fn is_lume_tool(rule: PermissionRule, request: &RequestPermissionRequest) -> bool {
    let name = request.tool_call.fields.name.as_deref().unwrap_or("");
    match rule {
        PermissionRule::ClaudeNamePrefix => {
            if !name.starts_with("mcp__lume__") {
                return false;
            }
            match meta_at(request, &["claudeCode", "mcpServer"]) {
                None => true,
                Some(server) => server.get("name").and_then(|n| n.as_str()) == Some("lume"),
            }
        }
        PermissionRule::CodexMetaServer => {
            let approved =
                meta_at(request, &["is_mcp_tool_approval"]).and_then(|v| v.as_bool()) == Some(true);
            let server = request
                .tool_call
                .fields
                .raw_input
                .as_ref()
                .and_then(|v| v.get("server"))
                .and_then(|v| v.as_str());
            approved && server == Some("lume")
        }
        PermissionRule::OpencodeNamePrefix => name.starts_with("lume_"),
    }
}

/// Host permission policy (Task 3): allow_once by kind for Lume's own
/// MCP tools only, everything else Cancelled. The user is never asked
/// and allow_always is never selected.
pub fn decide_permission(
    def: &AgentDef,
    request: &RequestPermissionRequest,
) -> RequestPermissionResponse {
    if is_lume_tool(def.permission_rule, request)
        && let Some(option) = request
            .options
            .iter()
            .find(|o| o.kind == PermissionOptionKind::AllowOnce)
    {
        return RequestPermissionResponse::new(RequestPermissionOutcome::Selected(
            SelectedPermissionOutcome::new(option.option_id.clone()),
        ));
    }
    RequestPermissionResponse::new(RequestPermissionOutcome::Cancelled)
}

#[allow(clippy::too_many_arguments)] // one Arc per shared client state
async fn run_client(
    def: AgentDef,
    config: AcpConfig,
    hub: Option<ConversationHub>,
    conversation: Option<ConversationId>,
    cmd_rx: tokio::sync::mpsc::UnboundedReceiver<ClientCommand>,
    events: EventTx,
    pid_shared: Arc<AtomicU32>,
    guard: Arc<ProcessGroupGuard>,
    ended: Arc<AtomicBool>,
) {
    let revoke_target = match (&hub, conversation) {
        (Some(hub), Some(conversation)) => Some((hub.clone(), conversation)),
        _ => None,
    };
    run_client_inner(
        def,
        config,
        hub,
        conversation,
        cmd_rx,
        events,
        pid_shared,
        guard,
    )
    .await;
    // Any end of the task (agent death, start error, drop) revokes the
    // conversation: token, sessions and state do not outlive the client.
    ended.store(true, Ordering::SeqCst);
    if let Some((hub, conversation)) = revoke_target {
        hub.revoke_full(conversation);
    }
}

#[allow(clippy::too_many_arguments)] // one Arc per shared client state
async fn run_client_inner(
    def: AgentDef,
    config: AcpConfig,
    hub: Option<ConversationHub>,
    conversation: Option<ConversationId>,
    mut cmd_rx: tokio::sync::mpsc::UnboundedReceiver<ClientCommand>,
    events: EventTx,
    pid_shared: Arc<AtomicU32>,
    guard: Arc<ProcessGroupGuard>,
) {
    let turn_hub = match (hub, conversation) {
        (Some(hub), Some(conversation)) => Some((hub, conversation)),
        _ => None,
    };
    let emit_error = |code: AcpError| {
        events.send_blocking(AcpEvent::AgentError {
            code: code.code().to_string(),
        });
    };
    // Lazily wait for the first prompt before resolving or spawning anything.
    let first = loop {
        match cmd_rx.recv().await {
            Some(ClientCommand::Prompt(text)) => break text,
            Some(ClientCommand::Cancel) => continue,
            None => return,
        }
    };
    let resolved = match resolve_command(&def) {
        Ok(r) => r,
        Err(e) => {
            emit_error(e);
            return;
        }
    };
    if std::fs::create_dir_all(&config.workdir).is_err() {
        emit_error(AcpError::Workdir);
        return;
    }
    let lume_mcp_path = match config.lume_mcp_path.clone() {
        Some(p) => p,
        None => match super::agent::lume_mcp_path() {
            Ok(p) => p,
            Err(e) => {
                emit_error(e);
                return;
            }
        },
    };
    let params = SessionParams {
        cwd: config.workdir.clone(),
        lume_mcp_path,
        bridge_socket: config.bridge_socket.clone(),
        bridge_token: config.bridge_token.clone(),
    };
    let session_request = match (def.session_options)(&params) {
        Ok(r) => r,
        Err(e) => {
            emit_error(e);
            return;
        }
    };
    let mut cmd = tokio::process::Command::new(&resolved.argv[0]);
    cmd.args(&resolved.argv[1..]);
    cmd.env("PATH", &resolved.path_env);
    for (k, v) in (def.env)(&params) {
        cmd.env(k, v);
    }
    cmd.current_dir(&params.cwd);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    cmd.process_group(0);
    if guard.is_closed() {
        return;
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(_) => {
            emit_error(AcpError::SpawnFailed);
            return;
        }
    };
    let pid = child.id().unwrap_or(0);
    pid_shared.store(pid, Ordering::SeqCst);
    guard.set_pgid(pid as i32);
    let Some(stdin) = child.stdin.take() else {
        emit_error(AcpError::SpawnFailed);
        return;
    };
    let Some(stdout) = child.stdout.take() else {
        emit_error(AcpError::SpawnFailed);
        return;
    };
    let streams = ByteStreams::new(stdin.compat_write(), stdout.compat());
    let perm_def = def.clone();
    let tx_notif = events.clone();
    let tx_main = events.clone();
    let exited = Arc::new(AtomicBool::new(false));
    let exited_outer = exited.clone();
    let mut first_prompt = Some(first);
    let mut pending: VecDeque<String> = VecDeque::new();

    let result = Client
        .v1()
        .on_receive_notification(
            async move |notification: SessionNotification, _cx| {
                if let SessionUpdate::AgentMessageChunk(chunk) = notification.update
                    && let ContentBlock::Text(text) = chunk.content
                {
                    send_reliable_async(&tx_notif, AcpEvent::AgentChunk(text.text)).await;
                }
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |request: RequestPermissionRequest, responder, _cx| {
                responder.respond(decide_permission(&perm_def, &request))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(streams, async move |cx: ConnectionTo<Agent>| {
            let init = cx
                .send_request(InitializeRequest::new(ProtocolVersion::V1))
                .block_task()
                .await;
            if let Err(e) = init {
                if is_connection_terminated(&e) || is_incoming_transport_closed(&e) {
                    send_reliable_async(
                        &tx_main,
                        AcpEvent::AgentExited {
                            code: AcpError::ConnectionLost.code().to_string(),
                        },
                    )
                    .await;
                } else {
                    send_reliable_async(
                        &tx_main,
                        AcpEvent::AgentError {
                            code: AcpError::InitializeFailed.code().to_string(),
                        },
                    )
                    .await;
                }
                return Ok(());
            }
            let session = cx.send_request(session_request).block_task().await;
            let session_id = match session {
                Ok(s) => s.session_id,
                Err(e) => {
                    if is_connection_terminated(&e) || is_incoming_transport_closed(&e) {
                        send_reliable_async(
                            &tx_main,
                            AcpEvent::AgentExited {
                                code: AcpError::ConnectionLost.code().to_string(),
                            },
                        )
                        .await;
                    } else {
                        send_reliable_async(
                            &tx_main,
                            AcpEvent::AgentError {
                                code: AcpError::SessionNewFailed.code().to_string(),
                            },
                        )
                        .await;
                    }
                    return Ok(());
                }
            };
            loop {
                let text = if let Some(t) = first_prompt.take() {
                    t
                } else if let Some(t) = pending.pop_front() {
                    t
                } else {
                    match cmd_rx.recv().await {
                        Some(ClientCommand::Prompt(t)) => t,
                        Some(ClientCommand::Cancel) => {
                            if let Some((hub, conversation)) = &turn_hub {
                                hub.clear_turn_on_stop(*conversation);
                            }
                            let _ =
                                cx.send_notification(CancelNotification::new(session_id.clone()));
                            continue;
                        }
                        None => return Ok(()),
                    }
                };
                let turn = match &turn_hub {
                    Some((hub, conversation)) => {
                        match hub.begin_turn(*conversation, TurnKind::Message) {
                            Ok(n) => Some(n),
                            Err(_) => {
                                send_reliable_async(
                                    &tx_main,
                                    AcpEvent::AgentError {
                                        code: AcpError::TurnActive.code().to_string(),
                                    },
                                )
                                .await;
                                continue;
                            }
                        }
                    }
                    None => None,
                };
                let request = PromptRequest::new(
                    session_id.clone(),
                    vec![ContentBlock::Text(TextContent::new(text))],
                );
                let fut = cx.send_request(request).block_task();
                tokio::pin!(fut);
                let response = loop {
                    tokio::select! {
                        res = &mut fut => break res,
                        cmd = cmd_rx.recv() => match cmd {
                            Some(ClientCommand::Prompt(t)) => pending.push_back(t),
                            Some(ClientCommand::Cancel) => {
                                if let (Some((hub, conversation)), Some(n)) = (&turn_hub, turn) {
                                    hub.clear_turn_on_stop(*conversation);
                                    let _ = n;
                                }
                                let _ = cx.send_notification(CancelNotification::new(
                                    session_id.clone(),
                                ));
                            }
                            None => {
                                if let (Some((hub, conversation)), Some(n)) = (&turn_hub, turn) {
                                    hub.end_turn(*conversation, n);
                                }
                                return Ok(());
                            }
                        }
                    }
                };
                if let (Some((hub, conversation)), Some(n)) = (&turn_hub, turn) {
                    hub.end_turn(*conversation, n);
                }
                match response {
                    Ok(resp) => {
                        send_reliable_async(
                            &tx_main,
                            AcpEvent::TurnFinished {
                                stop_reason: stop_reason_wire(&resp.stop_reason),
                            },
                        )
                        .await;
                    }
                    Err(e) => {
                        // Dead connection/process -> AgentExited. A live
                        // agent's error response ends only this turn; the
                        // error text is never exposed, only its code int.
                        let dead = is_connection_terminated(&e) || is_incoming_transport_closed(&e);
                        if dead {
                            if !exited.swap(true, Ordering::SeqCst) {
                                send_reliable_async(
                                    &tx_main,
                                    AcpEvent::AgentExited {
                                        code: AcpError::ConnectionLost.code().to_string(),
                                    },
                                )
                                .await;
                            }
                            return Ok(());
                        }
                        send_reliable_async(
                            &tx_main,
                            AcpEvent::AgentError {
                                code: format!("agent_error_{}", e.code.value()),
                            },
                        )
                        .await;
                    }
                }
            }
        })
        .await;

    // Connection ended. Kill the group BEFORE reaping: an unreaped child
    // keeps its pid/pgid reserved, so the kill cannot hit a reused pid
    // and still reaches grandchildren (lume-mcp, helpers) of a leader
    // that already exited. Nothing else reaps the child earlier.
    guard.kill_now();
    let _ = child.wait().await;
    if result.is_err() && !exited_outer.swap(true, Ordering::SeqCst) {
        send_reliable_async(
            &events,
            AcpEvent::AgentExited {
                code: AcpError::ConnectionLost.code().to_string(),
            },
        )
        .await;
    }
}
