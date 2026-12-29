//! Own-spawn ACP client over ByteStreams.
//!
//! Lume spawns the child itself (`process_group(0)`, stderr null) and keeps
//! the pid (= pgid). `AcpAgent` is deliberately not used. A
//! `ProcessGroupGuard` SIGKILLs the group on drop after the sanity checks.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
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

/// Bounded host event channel (T-04-06): chunks are dropped when full,
/// terminal events (turn finished / exited / error) are retried until
/// delivered, so they are never lost.
pub const EVENT_CHANNEL_CAPACITY: usize = 256;

fn send_chunk(events: &std::sync::mpsc::SyncSender<AcpEvent>, event: AcpEvent) {
    let _ = events.try_send(event);
}

async fn send_terminal_async(events: &std::sync::mpsc::SyncSender<AcpEvent>, event: AcpEvent) {
    let mut event = event;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        match events.try_send(event) {
            Ok(()) => return,
            Err(std::sync::mpsc::TrySendError::Full(back)) => {
                event = back;
                if tokio::time::Instant::now() >= deadline {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => return,
        }
    }
}

fn send_terminal(events: &std::sync::mpsc::SyncSender<AcpEvent>, event: AcpEvent) {
    let mut event = event;
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        match events.try_send(event) {
            Ok(()) => return,
            Err(std::sync::mpsc::TrySendError::Full(back)) => {
                event = back;
                if std::time::Instant::now() >= deadline {
                    return;
                }
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(std::sync::mpsc::TrySendError::Disconnected(_)) => return,
        }
    }
}

/// The client's pgid guard, shared between the host handle and the task.
/// Killing is one-shot and only fires while armed: once the child has
/// been reaped the task disarms it, so a reused pid/pgid is never hit.
pub struct ProcessGroupGuard {
    pgid: AtomicI32,
    armed: AtomicBool,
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
            pgid: AtomicI32::new(0),
            armed: AtomicBool::new(true),
        }
    }

    pub fn set_pgid(&self, pgid: i32) {
        self.pgid.store(pgid, Ordering::SeqCst);
    }

    /// Never signal this group (child already reaped; pid may be reused).
    pub fn disarm(&self) {
        self.armed.store(false, Ordering::SeqCst);
    }

    pub fn kill_now(&self) {
        if !self.armed.swap(false, Ordering::SeqCst) {
            return;
        }
        #[cfg(unix)]
        {
            let own = unsafe { libc::getpgrp() };
            if let Some(target) = kill_target(self.pgid.load(Ordering::SeqCst), own) {
                unsafe {
                    libc::kill(target, libc::SIGKILL);
                }
            }
        }
    }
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
}

enum ClientCommand {
    Prompt(String),
    Cancel,
}

/// Host handle to one conversation's ACP task. Constructing it spawns no
/// process; the first prompt lazily spawns the agent.
pub struct AcpClient {
    pid: Arc<AtomicU32>,
    guard: Arc<ProcessGroupGuard>,
    conversation: Option<ConversationId>,
    hub: Option<ConversationHub>,
    events: std::sync::mpsc::Receiver<AcpEvent>,
    commands: UnboundedSender<ClientCommand>,
}

impl Drop for AcpClient {
    /// End the child group at any stage, even while initialize or
    /// session/new is still pending in the task.
    fn drop(&mut self) {
        self.guard.kill_now();
    }
}

impl AcpClient {
    pub fn new(runtime: &tokio::runtime::Handle, def: AgentDef, mut config: AcpConfig) -> Self {
        let (event_tx, event_rx) = std::sync::mpsc::sync_channel(EVENT_CHANNEL_CAPACITY);
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let pid = Arc::new(AtomicU32::new(0));
        let task_pid = pid.clone();
        let guard = Arc::new(ProcessGroupGuard::new());
        let task_guard = guard.clone();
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
            )
            .await;
        });
        Self {
            pid,
            guard,
            conversation,
            hub,
            events: event_rx,
            commands: cmd_tx,
        }
    }

    pub fn conversation(&self) -> Option<ConversationId> {
        self.conversation
    }

    /// Send one prompt text (already built with [`build_prompt`] by the host).
    pub fn prompt(&self, text: impl Into<String>) -> bool {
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
    pub fn pid(&self) -> Option<u32> {
        match self.pid.load(Ordering::SeqCst) {
            0 => None,
            pid => Some(pid),
        }
    }

    pub fn try_recv(&self) -> Result<AcpEvent, std::sync::mpsc::TryRecvError> {
        self.events.try_recv()
    }

    pub fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<AcpEvent, std::sync::mpsc::RecvTimeoutError> {
        self.events.recv_timeout(timeout)
    }
}

fn process_gone(pid: u32) -> bool {
    #[cfg(unix)]
    {
        if pid == 0 {
            return false;
        }
        match unsafe { libc::kill(pid as i32, 0) } {
            0 => false,
            _ => std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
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
    mut cmd_rx: tokio::sync::mpsc::UnboundedReceiver<ClientCommand>,
    events: std::sync::mpsc::SyncSender<AcpEvent>,
    pid_shared: Arc<AtomicU32>,
    guard: Arc<ProcessGroupGuard>,
) {
    let turn_hub = match (hub, conversation) {
        (Some(hub), Some(conversation)) => Some((hub, conversation)),
        _ => None,
    };
    let emit_error = |code: AcpError| {
        let _ = events.send(AcpEvent::AgentError {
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
    let pid_probe = pid_shared.clone();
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
                    send_chunk(&tx_notif, AcpEvent::AgentChunk(text.text));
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
                    let _ = tx_main.try_send(AcpEvent::AgentExited {
                        code: AcpError::ConnectionLost.code().to_string(),
                    });
                } else {
                    send_terminal_async(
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
                        let _ = tx_main.try_send(AcpEvent::AgentExited {
                            code: AcpError::ConnectionLost.code().to_string(),
                        });
                    } else {
                        send_terminal_async(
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
                                send_terminal_async(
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
                        send_terminal_async(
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
                        let dead = is_connection_terminated(&e)
                            || is_incoming_transport_closed(&e)
                            || process_gone(pid_probe.load(Ordering::SeqCst));
                        if dead {
                            if !exited.swap(true, Ordering::SeqCst) {
                                send_terminal_async(
                                    &tx_main,
                                    AcpEvent::AgentExited {
                                        code: AcpError::ConnectionLost.code().to_string(),
                                    },
                                )
                                .await;
                            }
                            return Ok(());
                        }
                        send_terminal_async(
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

    // Connection ended. If the child was already reaped (try_wait reports
    // an exit status) disarm the guard so a reused pid is never signalled;
    // otherwise SIGKILL the group first, then reap it ourselves.
    match child.try_wait() {
        Ok(Some(_)) => guard.disarm(),
        _ => {
            guard.kill_now();
            let _ = child.wait().await;
        }
    }
    if result.is_err() && !exited_outer.swap(true, Ordering::SeqCst) {
        send_terminal_async(
            &events,
            AcpEvent::AgentExited {
                code: AcpError::ConnectionLost.code().to_string(),
            },
        )
        .await;
    }
}
