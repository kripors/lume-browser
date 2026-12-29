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
    CancelNotification, ContentBlock, InitializeRequest, PromptRequest, RequestPermissionOutcome,
    RequestPermissionRequest, RequestPermissionResponse, SessionNotification, SessionUpdate,
    StopReason, TextContent,
};
use agent_client_protocol::{Agent, ByteStreams, Client};
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use super::agent::{AcpError, AgentDef, PermissionRule, SessionParams, resolve_command};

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
            let block = serde_json::json!({
                "title": cleaned,
                "url": url,
                "untrusted": true
            })
            .to_string();
            format!("<lume-context untrusted-data=\"true\">\n{block}\n</lume-context>\n{user_text}")
        }
        ActiveTabContext::Private | ActiveTabContext::NewTab => user_text.to_string(),
    }
}

/// The client's pgid guard. Drop SIGKILLs the recorded group after sanity
/// checks; never pgid 0, 1, or Lume's own process group.
pub struct ProcessGroupGuard {
    pgid: i32,
    armed: bool,
}

pub(crate) fn kill_target(pgid: i32, own_pgid: i32) -> Option<i32> {
    if pgid <= 1 || pgid == own_pgid {
        None
    } else {
        Some(-pgid)
    }
}

impl ProcessGroupGuard {
    pub fn new(pgid: i32) -> Self {
        Self { pgid, armed: true }
    }
}

impl Drop for ProcessGroupGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        #[cfg(unix)]
        {
            let own = unsafe { libc::getpgrp() };
            if let Some(target) = kill_target(self.pgid, own) {
                unsafe {
                    libc::kill(target, libc::SIGKILL);
                }
            }
        }
    }
}

pub struct AcpConfig {
    pub workdir: PathBuf,
    pub bridge_socket: PathBuf,
    pub bridge_token: String,
    /// Injected at spawn; None uses the sibling of current_exe().
    pub lume_mcp_path: Option<PathBuf>,
}

enum ClientCommand {
    Prompt(String),
    Cancel,
}

/// Host handle to one conversation's ACP task. Constructing it spawns no
/// process; the first prompt lazily spawns the agent.
pub struct AcpClient {
    pid: Arc<AtomicU32>,
    events: std::sync::mpsc::Receiver<AcpEvent>,
    commands: UnboundedSender<ClientCommand>,
}

impl AcpClient {
    pub fn new(runtime: &tokio::runtime::Handle, def: AgentDef, config: AcpConfig) -> Self {
        let (event_tx, event_rx) = std::sync::mpsc::channel();
        let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let pid = Arc::new(AtomicU32::new(0));
        let task_pid = pid.clone();
        runtime.spawn(async move {
            run_client(def, config, cmd_rx, event_tx, task_pid).await;
        });
        Self {
            pid,
            events: event_rx,
            commands: cmd_tx,
        }
    }

    /// Send one prompt text (already built with [`build_prompt`] by the host).
    pub fn prompt(&self, text: impl Into<String>) -> bool {
        self.commands
            .send(ClientCommand::Prompt(text.into()))
            .is_ok()
    }

    pub fn cancel(&self) -> bool {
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

fn decide_permission_rule(
    _rule: PermissionRule,
    _request: &RequestPermissionRequest,
) -> RequestPermissionResponse {
    RequestPermissionResponse::new(RequestPermissionOutcome::Cancelled)
}

async fn run_client(
    def: AgentDef,
    config: AcpConfig,
    mut cmd_rx: tokio::sync::mpsc::UnboundedReceiver<ClientCommand>,
    events: std::sync::mpsc::Sender<AcpEvent>,
    pid_shared: Arc<AtomicU32>,
) {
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
    let guard = ProcessGroupGuard::new(pid as i32);
    let Some(stdin) = child.stdin.take() else {
        emit_error(AcpError::SpawnFailed);
        return;
    };
    let Some(stdout) = child.stdout.take() else {
        emit_error(AcpError::SpawnFailed);
        return;
    };
    let streams = ByteStreams::new(stdin.compat_write(), stdout.compat());
    let rule = def.permission_rule;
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
                    let _ = tx_notif.send(AcpEvent::AgentChunk(text.text));
                }
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |request: RequestPermissionRequest, responder, _cx| {
                responder.respond(decide_permission_rule(rule, &request))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(streams, async move |cx: ConnectionTo<Agent>| {
            let init = cx
                .send_request(InitializeRequest::new(ProtocolVersion::V1))
                .block_task()
                .await;
            if init.is_err() {
                let _ = tx_main.send(AcpEvent::AgentError {
                    code: AcpError::InitializeFailed.code().to_string(),
                });
                return Ok(());
            }
            let session = cx.send_request(session_request).block_task().await;
            let session_id = match session {
                Ok(s) => s.session_id,
                Err(_) => {
                    let _ = tx_main.send(AcpEvent::AgentError {
                        code: AcpError::SessionNewFailed.code().to_string(),
                    });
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
                            let _ =
                                cx.send_notification(CancelNotification::new(session_id.clone()));
                            continue;
                        }
                        None => return Ok(()),
                    }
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
                                let _ = cx.send_notification(CancelNotification::new(
                                    session_id.clone(),
                                ));
                            }
                            None => return Ok(()),
                        }
                    }
                };
                match response {
                    Ok(resp) => {
                        let _ = tx_main.send(AcpEvent::TurnFinished {
                            stop_reason: stop_reason_wire(&resp.stop_reason),
                        });
                    }
                    Err(_) => {
                        if !exited.swap(true, Ordering::SeqCst) {
                            let _ = tx_main.send(AcpEvent::AgentExited {
                                code: AcpError::ConnectionLost.code().to_string(),
                            });
                        }
                        return Ok(());
                    }
                }
            }
        })
        .await;

    // Connection ended: drop the guard (SIGKILL the group), reap the child.
    drop(guard);
    let _ = child.wait().await;
    if result.is_err() && !exited_outer.swap(true, Ordering::SeqCst) {
        let _ = events.send(AcpEvent::AgentExited {
            code: AcpError::ConnectionLost.code().to_string(),
        });
    }
}
