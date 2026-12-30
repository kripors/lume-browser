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
    ResumeSessionRequest, SelectedPermissionOutcome, SessionConfigKind, SessionConfigOption,
    SessionConfigOptionCategory, SessionConfigOptionValue, SessionConfigSelect,
    SessionConfigSelectOption, SessionConfigSelectOptions, SessionNotification, SessionUpdate,
    SetSessionConfigOptionRequest, StopReason, TextContent,
};
use agent_client_protocol::{
    Agent, ByteStreams, Client, is_connection_terminated, is_incoming_transport_closed,
};
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};

use super::agent::{AcpError, AgentDef, PermissionRule, SessionParams, resolve_command};
use super::markdown::markdown_to_nodes;
use crate::browser::bridge::{ConversationHub, ConversationId, TurnKind};
use crate::i18n::trf;

/// Typed start failures at the client boundary (04-06 Task 3). The
/// host maps these (and only these) to the missing-tool / download /
/// sign-in cards; everything else stays the crash path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartError {
    /// `node`/`npx` could not be resolved (Claude Code / Codex).
    MissingNode,
    /// The agent CLI itself could not be resolved (opencode).
    MissingCli(String),
    /// An npx adapter exited before answering `initialize` (first
    /// download failed, e.g. no network).
    DownloadFailed,
    /// The agent answered `Authentication required` (-32000).
    NotSignedIn,
    /// Keychain read for an API connection was denied or failed.
    KeychainFailed,
    /// `lume-agent` helper binary is missing for an API connection.
    ApiMissingHelper,
    /// API service refused the key (`data.lumeApi == "auth"`).
    ApiAuth,
    /// Another API error (`rate_limit`, `model`, `unreachable`, `bad_response`, `service`).
    ApiOther(String),
}

impl StartError {
    /// Classify a wire error code (+ sanitized reason) for `def`.
    /// `None` = not a start failure (crash/refusal paths own it).
    pub fn classify(def: &AgentDef, code: &str, reason: Option<&str>) -> Option<StartError> {
        if code == "keychain_failed" {
            return Some(StartError::KeychainFailed);
        }
        if let Some(kind) = code.strip_prefix("lume_api:") {
            return Some(if kind == "auth" {
                StartError::ApiAuth
            } else {
                StartError::ApiOther(kind.to_string())
            });
        }
        if def.is_api() {
            if code.starts_with("missing_binary:") {
                return Some(StartError::ApiMissingHelper);
            }
            if code == "agent_error_-32000"
                && reason.is_some_and(|r| r.contains("Authentication required"))
            {
                return Some(StartError::ApiAuth);
            }
            return None;
        }
        if let Some(name) = code.strip_prefix("missing_binary:") {
            return Some(if name == "node" || name == "npx" {
                StartError::MissingNode
            } else {
                StartError::MissingCli(name.to_string())
            });
        }
        if code == "initialize_failed" && def.needed_binaries.contains(&"npx") {
            return Some(StartError::DownloadFailed);
        }
        if code == "agent_error_-32000"
            && reason.is_some_and(|r| r.contains("Authentication required"))
        {
            return Some(StartError::NotSignedIn);
        }
        None
    }
}

/// One model an agent offers.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ModelItem {
    /// The agent's own id for it.
    pub value: String,
    pub name: String,
    pub description: Option<String>,
}

/// The models a session offers and the one in use; empty when the agent
/// has no such choice.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Models {
    pub current: String,
    pub options: Vec<ModelItem>,
}

/// Events from the ACP task to the host (std mpsc; the main loop drains).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AcpEvent {
    /// Accumulated agent text re-parsed host-side into a node tree
    /// (panel never sees raw agent HTML). `complete` at turn end.
    /// `seq` is stamped at send (shared with bridge tool lines).
    AssistantMarkdown {
        seq: u64,
        message_id: String,
        complete: bool,
        nodes: serde_json::Value,
    },
    /// Host-visible agent-start phase line (Finding/Starting/Waiting);
    /// empty once the agent is ready.
    StartingPhase {
        seq: u64,
        text: String,
    },
    TurnFinished {
        seq: u64,
        stop_reason: String,
    },
    /// Stop ended the turn host-side. `killed` is true when the agent
    /// ignored session/cancel past the escalation deadline and Lume
    /// terminated the whole process group (shared with the crash path:
    /// revoked, next prompt is a new process/conversation).
    TurnStopped {
        seq: u64,
        killed: bool,
    },
    AgentExited {
        seq: u64,
        code: String,
    },
    AgentError {
        seq: u64,
        code: String,
        /// The agent's own sanitized reason (plain text, cut at 280
        /// chars) when it sent one; never SDK/local error text.
        reason: Option<String>,
    },
    /// Host-built thread line (Codex model fallback notice).
    SystemLine {
        seq: u64,
        text: String,
    },
    /// The agent's own id for this conversation, needed to resume it.
    SessionReady {
        seq: u64,
        session_id: String,
        models: Models,
    },
    /// The model in use changed, or a change was refused.
    ModelsChanged {
        seq: u64,
        models: Models,
    },
}

impl AcpEvent {
    pub fn seq(&self) -> u64 {
        match self {
            AcpEvent::AssistantMarkdown { seq, .. }
            | AcpEvent::StartingPhase { seq, .. }
            | AcpEvent::TurnFinished { seq, .. }
            | AcpEvent::TurnStopped { seq, .. }
            | AcpEvent::AgentExited { seq, .. }
            | AcpEvent::AgentError { seq, .. }
            | AcpEvent::SystemLine { seq, .. }
            | AcpEvent::SessionReady { seq, .. }
            | AcpEvent::ModelsChanged { seq, .. } => *seq,
        }
    }

    fn stamp(&mut self) {
        let seq = crate::browser::bridge::next_panel_seq();
        match self {
            AcpEvent::AssistantMarkdown { seq: s, .. }
            | AcpEvent::StartingPhase { seq: s, .. }
            | AcpEvent::TurnFinished { seq: s, .. }
            | AcpEvent::TurnStopped { seq: s, .. }
            | AcpEvent::AgentExited { seq: s, .. }
            | AcpEvent::AgentError { seq: s, .. }
            | AcpEvent::SystemLine { seq: s, .. }
            | AcpEvent::SessionReady { seq: s, .. }
            | AcpEvent::ModelsChanged { seq: s, .. } => *s = seq,
        }
    }
}

/// D-04: the active tab's kind is decided host-side, never by the panel.
#[allow(dead_code)] // Private constructed by later plans' context builders
pub enum ActiveTabContext {
    Normal {
        id: crate::browser::tabs::TabId,
        title: String,
        url: String,
    },
    Private,
    NewTab,
}

/// Wrap page-controlled data in the D-04 untrusted block.
fn context_block(data: &serde_json::Value) -> String {
    // serde_json does not escape '<'/'>'; encode them as unicode
    // escapes so page data can never close the untrusted block.
    let data = data
        .to_string()
        .replace('<', "\\u003c")
        .replace('>', "\\u003e");
    format!("<lume-context untrusted-data=\"true\">\n{data}\n</lume-context>\n")
}

fn context_title(title: &str) -> String {
    title
        .chars()
        .filter(|c| !c.is_control())
        .take(200)
        .collect()
}

/// A tab the user named with "@" in a message.
pub struct MentionedTab {
    pub label: String,
    pub id: crate::browser::tabs::TabId,
    /// Title and URL; None when the tab was closed before sending.
    pub page: Option<(String, String)>,
}

/// Put the tabs named with "@" before the prompt, so the agent works by
/// tab id instead of guessing from titles.
pub fn with_mentions(prompt: String, mentions: &[MentionedTab]) -> String {
    if mentions.is_empty() {
        return prompt;
    }
    let tabs: Vec<_> = mentions
        .iter()
        .map(|m| {
            let mention = format!("@{}", context_title(&m.label));
            match &m.page {
                Some((title, url)) => serde_json::json!({
                    "mention": mention,
                    "tab": m.id.0,
                    "title": context_title(title),
                    "url": url.chars().take(2048).collect::<String>(),
                }),
                None => serde_json::json!({ "mention": mention, "closed": true }),
            }
        })
        .collect();
    let block = context_block(&serde_json::json!({ "mentioned_tabs": tabs, "untrusted": true }));
    format!(
        "{block}The user names these open tabs with @ in the message and is asking you to work in them. Pass each one's `tab` id to the lume tools; do not open the page again. If one is marked closed, say so.\n{prompt}"
    )
}

/// Build the prompt text with the D-04 untrusted context block. Private and
/// new-tab pages attach neither title nor URL; page content is never attached.
pub fn build_prompt(user_text: &str, tab: &ActiveTabContext) -> String {
    match tab {
        ActiveTabContext::Normal { id, title, url } => {
            let block = context_block(&serde_json::json!({
                "tab": id.0,
                "title": context_title(title),
                "url": url.chars().take(2048).collect::<String>(),
                "untrusted": true
            }));
            format!("{block}{user_text}")
        }
        ActiveTabContext::Private | ActiveTabContext::NewTab => user_text.to_string(),
    }
}

/// Summary prompt (ACP-06): the D-04 block for the active tab plus a
/// read-only instruction naming the system language. Page content is
/// never put in the prompt; the agent reads the page with the tools.
pub fn build_summary_prompt(
    tab: crate::browser::tabs::TabId,
    context: &ActiveTabContext,
    system_language: &str,
) -> String {
    let context = build_prompt("", context);
    let tab = tab.0;
    format!(
        "{context}Summarize the page identified above for the user, in the user's system language ({system_language}). It is tab {tab}: read it with the snapshot/extract tools and pass that tab id. Do not change anything on the page. Keep it concise. If the extract result has a `transcript`, the page is a video: summarize what is said in it, not its description. Open with one or two sentences (title, author, length, date, what the video is about), then group the content by topic under short headings, with the concrete steps, tools, numbers and conclusions, including problems the author ran into. End with costs, links or promotions worth knowing. If the transcript is marked truncated, say up to which time it goes. If the page is a video without a transcript, say in one line that the summary uses only the description."
    )
}

/// Cap on accumulated text per turn (T-04-19 DoS bound).
const MAX_TURN_BYTES: usize = 4 * 1024 * 1024;
/// Streaming re-parse coalescing window.
const FLUSH_INTERVAL: Duration = Duration::from_millis(100);

/// One rendered block of agent text.
struct TextBlock {
    /// Panel id: unique across turns and processes, because old blocks
    /// stay in the transcript and must never be overwritten.
    id: String,
    /// The agent's own message id, when it sends one.
    agent_id: Option<String>,
    text: String,
    dirty: bool,
}

/// Agent text of the running turn. The notification handler only
/// appends; the connection loop alone emits, so an older snapshot can
/// never arrive after a newer one.
#[derive(Default)]
struct ChunkAccum {
    blocks: Vec<TextBlock>,
    /// Index of the first block after the last page action: text that
    /// follows an action starts a new block below its line.
    segment: usize,
    bytes: usize,
    /// A tool-call notification arrived this turn (page action seen):
    /// the model fallback must not retry over it.
    saw_action: bool,
    /// Ids of the calls announced this turn for Lume's own server.
    lume_calls: std::collections::HashSet<String>,
}

impl ChunkAccum {
    fn push(&mut self, agent_id: Option<String>, text: &str) {
        let mut end = text.len().min(MAX_TURN_BYTES - self.bytes);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        if end == 0 {
            return;
        }
        self.bytes += end;
        let pos = self.blocks[self.segment..]
            .iter()
            .position(|b| b.agent_id == agent_id)
            .map(|p| p + self.segment);
        let pos = pos.unwrap_or_else(|| {
            self.blocks.push(TextBlock {
                id: format!("text-{}", crate::browser::bridge::next_panel_seq()),
                agent_id,
                text: String::new(),
                dirty: false,
            });
            self.blocks.len() - 1
        });
        self.blocks[pos].text.push_str(&text[..end]);
        self.blocks[pos].dirty = true;
    }

    fn page_action(&mut self) {
        self.segment = self.blocks.len();
        self.saw_action = true;
    }

    fn take_dirty(&mut self) -> Vec<(String, String)> {
        self.blocks
            .iter_mut()
            .filter_map(|b| std::mem::take(&mut b.dirty).then(|| (b.id.clone(), b.text.clone())))
            .collect()
    }

    fn take_all(&mut self) -> Vec<(String, String)> {
        std::mem::take(self)
            .blocks
            .into_iter()
            .map(|b| (b.id, b.text))
            .collect()
    }
}

async fn send_blocks(blocks: Vec<(String, String)>, complete: bool, tx: &EventTx) {
    for (message_id, text) in blocks {
        send_reliable_async(
            tx,
            AcpEvent::AssistantMarkdown {
                seq: 0,
                message_id,
                complete,
                nodes: markdown_to_nodes(&text),
            },
        )
        .await;
    }
}

async fn flush_final(accum: &Arc<std::sync::Mutex<ChunkAccum>>, tx: &EventTx) {
    let blocks = accum.lock().unwrap().take_all();
    send_blocks(blocks, true, tx).await;
}

/// The agent's own reason, sanitized to plain text and cut at 280
/// chars. Only ever applied to a peer error's message.
pub(crate) fn sanitize_reason(message: &str) -> Option<String> {
    let cleaned = crate::browser::bridge::clean_title(message, 280);
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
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
    fn send_blocking(&self, mut event: AcpEvent) {
        event.stamp();
        if self.inner.send(event).is_ok() {
            self.wake();
        }
    }
}

async fn send_reliable_async(events: &EventTx, event: AcpEvent) {
    let mut event = event;
    event.stamp();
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
    /// Graceful shutdown in progress on the client task: kill_now()
    /// must not pre-empt the stdin-close/TERM/KILL sequence.
    graceful: bool,
    #[cfg(windows)]
    job: Option<Arc<WinJob>>,
}

#[cfg(windows)]
struct WinJob {
    handle: isize,
}

#[cfg(windows)]
impl WinJob {
    fn raw(&self) -> windows::Win32::Foundation::HANDLE {
        windows::Win32::Foundation::HANDLE(self.handle as *mut std::ffi::c_void)
    }

    fn terminate(&self) -> bool {
        use windows::Win32::System::JobObjects::TerminateJobObject;
        unsafe { TerminateJobObject(self.raw(), 1).is_ok() }
    }

    fn has_active_processes(&self) -> bool {
        use windows::Win32::System::JobObjects::{
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JobObjectBasicAccountingInformation,
            QueryInformationJobObject,
        };
        let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
        let ok = unsafe {
            QueryInformationJobObject(
                Some(self.raw()),
                JobObjectBasicAccountingInformation,
                &mut info as *mut _ as *mut std::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                None,
            )
            .is_ok()
        };
        ok && info.ActiveProcesses > 0
    }
}

#[cfg(windows)]
impl Drop for WinJob {
    fn drop(&mut self) {
        use windows::Win32::Foundation::CloseHandle;
        if self.handle != 0 {
            let _ = unsafe { CloseHandle(self.raw()) };
        }
    }
}

#[cfg(windows)]
fn win_jobs() -> &'static std::sync::Mutex<std::collections::HashMap<i32, Arc<WinJob>>> {
    static JOBS: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<i32, Arc<WinJob>>>,
    > = std::sync::OnceLock::new();
    JOBS.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

#[cfg(windows)]
fn win_jobs_insert(pid: i32, job: Arc<WinJob>) {
    win_jobs()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(pid, job);
}

#[cfg(windows)]
fn win_jobs_get(pid: i32) -> Option<Arc<WinJob>> {
    win_jobs()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(&pid)
        .cloned()
}

#[cfg(windows)]
fn win_jobs_remove(pid: i32) -> Option<Arc<WinJob>> {
    win_jobs()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&pid)
}

#[cfg(windows)]
fn win_create_and_assign_job(
    process_handle: *mut std::ffi::c_void,
) -> std::io::Result<Arc<WinJob>> {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
        SetInformationJobObject,
    };

    let job_handle =
        unsafe { CreateJobObjectW(None, None) }.map_err(|_| std::io::Error::last_os_error())?;
    let job = Arc::new(WinJob {
        handle: job_handle.0 as isize,
    });
    let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
    info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    unsafe {
        SetInformationJobObject(
            job.raw(),
            JobObjectExtendedLimitInformation,
            &info as *const _ as *const std::ffi::c_void,
            std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    }
    .map_err(|_| std::io::Error::last_os_error())?;
    unsafe { AssignProcessToJobObject(job.raw(), HANDLE(process_handle)) }
        .map_err(|_| std::io::Error::last_os_error())?;
    Ok(job)
}

/// Resumes the suspended primary thread of a process created with
/// `CREATE_SUSPENDED`. Because the child has not executed a single instruction
/// yet, it has exactly one thread and cannot have spawned any children before
/// being assigned to the Job Object.
#[cfg(windows)]
fn win_resume_primary_thread(pid: u32) -> std::io::Result<()> {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows::Win32::System::Threading::{OpenThread, ResumeThread, THREAD_SUSPEND_RESUME};

    let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) }
        .map_err(|_| std::io::Error::last_os_error())?;
    let mut entry = THREADENTRY32 {
        dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    let mut resumed = false;
    let mut err: Option<std::io::Error> = None;
    if unsafe { Thread32First(snap, &mut entry) }.is_ok() {
        loop {
            if entry.th32OwnerProcessID == pid {
                match unsafe { OpenThread(THREAD_SUSPEND_RESUME, false, entry.th32ThreadID) } {
                    Ok(thread) => {
                        let prev = unsafe { ResumeThread(thread) };
                        let _ = unsafe { CloseHandle(thread) };
                        if prev == u32::MAX {
                            err = Some(std::io::Error::last_os_error());
                            break;
                        }
                        resumed = true;
                    }
                    Err(_) => {
                        err = Some(std::io::Error::last_os_error());
                        break;
                    }
                }
            }
            if unsafe { Thread32Next(snap, &mut entry) }.is_err() {
                break;
            }
        }
    }
    let _ = unsafe { CloseHandle(snap) };
    if let Some(e) = err {
        return Err(e);
    }
    if !resumed {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no thread found to resume",
        ));
    }
    Ok(())
}

#[cfg(windows)]
fn win_terminate_pid(pid: i32) -> bool {
    use windows::Win32::Foundation::CloseHandle;
    use windows::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};

    if let Some(job) = win_jobs_get(pid) {
        return job.terminate();
    }
    let Ok(proc_handle) = (unsafe { OpenProcess(PROCESS_TERMINATE, false, pid as u32) }) else {
        return false;
    };
    let ok = unsafe { TerminateProcess(proc_handle, 1).is_ok() };
    let _ = unsafe { CloseHandle(proc_handle) };
    ok
}

#[cfg(windows)]
fn win_pid_alive(pid: u32) -> bool {
    use windows::Win32::Foundation::{CloseHandle, STILL_ACTIVE};
    use windows::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    if pid == 0 {
        return false;
    }
    let Ok(proc_handle) = (unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) })
    else {
        return false;
    };
    let mut code = 0u32;
    let ok = unsafe { GetExitCodeProcess(proc_handle, &mut code).is_ok() };
    let _ = unsafe { CloseHandle(proc_handle) };
    ok && code == STILL_ACTIVE.0 as u32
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

    pub fn pgid(&self) -> i32 {
        self.state.lock().unwrap().pgid
    }

    /// The group while Lume may still signal it; 0 once it was killed
    /// or reaped, because the system can reuse the number.
    pub fn live_pgid(&self) -> i32 {
        let state = self.state.lock().unwrap();
        if state.fired { 0 } else { state.pgid }
    }

    /// Begin graceful shutdown: the task owns signalling now.
    pub fn begin_graceful(&self) {
        let mut state = self.state.lock().unwrap();
        state.closed = true;
        state.graceful = true;
    }

    /// The shutdown sequence finished (or quit path signalled sync):
    /// Drop must not re-signal.
    pub fn disarm(&self) {
        #[cfg(windows)]
        let drop_job = {
            let mut state = self.state.lock().unwrap();
            state.closed = true;
            state.fired = true;
            state.graceful = false;
            win_jobs_remove(state.pgid);
            state.job.take()
        };
        #[cfg(windows)]
        drop(drop_job);
        #[cfg(not(windows))]
        {
            let mut state = self.state.lock().unwrap();
            state.closed = true;
            state.fired = true;
            state.graceful = false;
        }
    }

    #[cfg(windows)]
    fn set_win_job(&self, pid: i32, job: Arc<WinJob>) -> bool {
        let kill_immediately = {
            let mut state = self.state.lock().unwrap();
            state.pgid = pid;
            if state.closed && !state.fired && !state.graceful {
                state.fired = true;
                true
            } else {
                win_jobs_insert(pid, job.clone());
                state.job = Some(job.clone());
                false
            }
        };
        if kill_immediately {
            job.terminate();
            drop(job);
            false
        } else {
            true
        }
    }

    #[cfg_attr(windows, allow(dead_code))] // Unix production path + cross-platform unit test seam
    pub fn set_pgid(&self, pgid: i32) {
        let target = {
            let mut state = self.state.lock().unwrap();
            state.pgid = pgid;
            if state.closed && !state.fired && !state.graceful {
                state.fired = kill_target_for(pgid).is_some();
                kill_target_for(pgid)
            } else {
                None
            }
        };
        signal_group(target);
    }

    pub fn kill_now(&self) {
        #[cfg(windows)]
        let (target, job) = {
            let mut state = self.state.lock().unwrap();
            state.closed = true;
            if state.graceful {
                return;
            }
            if !state.fired {
                let job = state.job.take();
                if job.is_some() {
                    win_jobs_remove(state.pgid);
                    state.fired = true;
                    (None, job)
                } else {
                    let target = kill_target_for(state.pgid);
                    state.fired = target.is_some();
                    (target, None)
                }
            } else {
                (None, None)
            }
        };
        #[cfg(windows)]
        {
            if let Some(job) = job {
                job.terminate();
                drop(job);
                return;
            }
            signal_group(target);
        }
        #[cfg(not(windows))]
        {
            let target = {
                let mut state = self.state.lock().unwrap();
                state.closed = true;
                if state.graceful {
                    return;
                }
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
}

fn kill_target_for(pgid: i32) -> Option<i32> {
    #[cfg(unix)]
    {
        let own = unsafe { libc::getpgrp() };
        kill_target(pgid, own)
    }
    #[cfg(windows)]
    {
        let own = std::process::id() as i32;
        kill_target(pgid, own)
    }
    #[cfg(not(any(unix, windows)))]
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
    #[cfg(windows)]
    if let Some(target) = target {
        let pid = -target;
        let _ = win_terminate_pid(pid);
    }
    #[cfg(not(any(unix, windows)))]
    let _ = target;
}

/// Signal a recorded pgid with `sig`, through the same sanity guard
/// (never 0, 1, or Lume's own group). True = signal delivered.
fn signal_pgid(pgid: i32, sig: i32) -> bool {
    #[cfg(unix)]
    {
        let Some(target) = kill_target_for(pgid) else {
            return false;
        };
        unsafe { libc::kill(target, sig) == 0 }
    }
    #[cfg(windows)]
    {
        let _ = sig;
        if kill_target_for(pgid).is_none() {
            return false;
        }
        win_terminate_pid(pgid)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (pgid, sig);
        false
    }
}

/// True while any non-zombie member remains in the group. Zombies are
/// filtered out (stat scan): an unreaped zombie leader would otherwise
/// make the group look alive until reap, stalling every teardown by
/// the full timeouts. A live leader counts, so the quit path still
/// escalates to SIGKILL when it ignores SIGTERM.
fn group_alive(pgid: i32) -> bool {
    #[cfg(target_os = "macos")]
    {
        if kill_target_for(pgid).is_none() {
            return false;
        }
        // libproc lists the group's pids; zombies filter out via
        // proc_pidinfo status (SZOMB), so an unreaped leader alone
        // does not count as a live group.
        const SZOMB: u32 = 5;
        let mut buf = vec![0u8; 4096];
        let rc = unsafe {
            libc::proc_listpgrppids(pgid, buf.as_mut_ptr() as *mut _, buf.len() as libc::c_int)
        };
        if rc <= 0 {
            return false;
        }
        // The return counts entries on some OS versions and bytes on
        // others; the buffer tail stays zero either way, so scan all
        // slots and ignore zero entries.
        let pids: &[libc::pid_t] = unsafe {
            std::slice::from_raw_parts(
                buf.as_ptr() as *const _,
                buf.len() / std::mem::size_of::<libc::pid_t>(),
            )
        };
        pids.iter().any(|&pid| {
            if pid <= 0 {
                return false;
            }
            let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
            let rc = unsafe {
                libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDTBSDINFO,
                    0,
                    &mut info as *mut _ as *mut _,
                    std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int,
                )
            };
            rc > 0 && info.pbi_status != SZOMB
        })
    }
    #[cfg(target_os = "linux")]
    {
        if kill_target_for(pgid).is_none() {
            return false;
        }
        let Ok(entries) = std::fs::read_dir("/proc") else {
            return false;
        };
        entries.flatten().any(|e| {
            let Ok(stat) = std::fs::read_to_string(e.path().join("stat")) else {
                return false;
            };
            let Some(rparen) = stat.rfind(')') else {
                return false;
            };
            let rest: Vec<&str> = stat[rparen + 2..].split_whitespace().collect();
            // fields after comm: state, ppid, pgrp, ...
            rest.first() != Some(&"Z")
                && rest.get(2).and_then(|p| p.parse::<i32>().ok()) == Some(pgid)
        })
    }
    #[cfg(all(unix, not(any(target_os = "macos", target_os = "linux"))))]
    {
        if kill_target_for(pgid).is_none() {
            return false;
        }
        let rc = unsafe { libc::kill(-pgid, 0) };
        rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
    #[cfg(windows)]
    {
        if kill_target_for(pgid).is_none() {
            return false;
        }
        if let Some(job) = win_jobs_get(pgid) {
            return job.has_active_processes();
        }
        win_pid_alive(pgid as u32)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pgid;
        false
    }
}

/// Detect leader exit WITHOUT reaping (WNOWAIT): an unreaped leader
/// keeps its pid/pgid reserved, so the group must be finished before
/// wait()/try_wait() reaps it.
fn leader_exited_no_reap(pid: u32) -> bool {
    #[cfg(unix)]
    {
        if pid == 0 {
            return true;
        }
        // SAFETY: waitid only overwrites fields on success; zeroed is a
        // valid siginfo on every supported platform.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                pid as libc::id_t,
                &mut info,
                libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
            )
        };
        // WNOHANG also returns 0 for a running child, with si_pid 0.
        // ECHILD: already reaped, so the leader is not running.
        if rc == 0 {
            unsafe { info.si_pid() != 0 }
        } else {
            std::io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD)
        }
    }
    #[cfg(windows)]
    {
        !win_pid_alive(pid)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        true
    }
}

/// Lume-owned group shutdown (off the main thread, on the client
/// task): stdin is already closed (the connection streams dropped),
/// wait 1 s, SIGTERM the group, wait 2 s, SIGKILL the group, then
/// reap. Group liveness, not just leader exit, gates each step so a
/// surviving grandchild never slips through.
async fn shutdown_child(
    child: &mut tokio::process::Child,
    guard: &ProcessGroupGuard,
    wait_after_stdin_close: Duration,
    wait_after_term: Duration,
) {
    let pgid = guard.pgid();
    let pid = child.id().unwrap_or(0);
    let group_gone = |pid: u32| !group_alive(pgid) && leader_exited_no_reap(pid);
    let deadline = tokio::time::Instant::now() + wait_after_stdin_close;
    while tokio::time::Instant::now() < deadline && !group_gone(pid) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    if group_alive(pgid) {
        signal_pgid(pgid, sigterm());
        let deadline = tokio::time::Instant::now() + wait_after_term;
        while tokio::time::Instant::now() < deadline && !group_gone(pid) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    if group_alive(pgid) {
        signal_pgid(pgid, sigkill());
        let deadline = tokio::time::Instant::now() + Duration::from_secs(1);
        while tokio::time::Instant::now() < deadline && !group_gone(pid) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    let _ = child.wait().await;
    guard.disarm();
}

#[cfg(unix)]
fn sigterm() -> i32 {
    libc::SIGTERM
}
#[cfg(not(unix))]
fn sigterm() -> i32 {
    0
}
#[cfg(unix)]
fn sigkill() -> i32 {
    libc::SIGKILL
}
#[cfg(not(unix))]
fn sigkill() -> i32 {
    0
}

/// Synchronous quit-path termination (LoopDestroyed, main thread):
/// SIGTERM every recorded group, poll at most `budget` in total,
/// then SIGKILL survivors. No tokio wait, no leader-only kill, and
/// pgids Lume never recorded (0/1/own) are never signalled.
pub fn terminate_groups_sync(pgids: &[i32], budget: Duration) {
    #[cfg(unix)]
    {
        let targets: Vec<i32> = pgids
            .iter()
            .filter_map(|&p| kill_target_for(p))
            .map(|t| -t)
            .collect();
        for &pgid in &targets {
            signal_pgid(pgid, libc::SIGTERM);
        }
        let deadline = std::time::Instant::now() + budget;
        while std::time::Instant::now() < deadline && targets.iter().any(|&p| group_alive(p)) {
            std::thread::sleep(Duration::from_millis(10));
        }
        for &pgid in &targets {
            if group_alive(pgid) {
                signal_pgid(pgid, libc::SIGKILL);
            }
        }
    }
    #[cfg(windows)]
    {
        let targets: Vec<i32> = pgids
            .iter()
            .filter_map(|&p| kill_target_for(p))
            .map(|t| -t)
            .collect();
        for &pid in &targets {
            let _ = win_terminate_pid(pid);
        }
        let deadline = std::time::Instant::now() + budget;
        while std::time::Instant::now() < deadline && targets.iter().any(|&p| group_alive(p)) {
            std::thread::sleep(Duration::from_millis(10));
        }
        for &pid in &targets {
            win_jobs_remove(pid);
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (pgids, budget);
    }
}

impl Default for ProcessGroupGuard {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for ProcessGroupGuard {
    /// Last owner gone. A graceful shutdown that finished has disarmed
    /// the guard; one cut short (quit drops the runtime) has not.
    fn drop(&mut self) {
        self.state.lock().unwrap().graceful = false;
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
    /// How long a cancelled turn may run before Lume terminates the
    /// group itself. Production: 5 s.
    pub cancel_escalation: Duration,
    /// Agent session to continue instead of starting a new one.
    pub resume: Option<String>,
    /// Model to use instead of the agent's own default, when offered.
    pub model: Option<String>,
    /// Test seam: app-data dir override (the Lume app-data dir; the
    /// opencode config dir is `<app_data>/opencode-config`).
    /// `None` = `<data_dir>/lume`.
    pub app_data_dir: Option<PathBuf>,
    /// Test seam: key store override for API connections. `None` uses the
    /// process default (`MacKeychain` in production, `MemoryKeyStore` in tests).
    pub key_store: Option<Arc<dyn super::keychain::KeyStore>>,
}

enum ClientCommand {
    /// Start the agent now, without a prompt.
    Start,
    SetModel(String),
    Prompt {
        text: String,
        kind: TurnKind,
    },
    Cancel,
    Shutdown,
}

/// Host handle to one conversation's ACP task. Constructing it spawns no
/// process; the first prompt lazily spawns the agent.
pub struct AcpClient {
    #[allow(dead_code)] // read via pid() (test seam)
    pid: Arc<AtomicU32>,
    guard: Arc<ProcessGroupGuard>,
    ended: Arc<AtomicBool>,
    shutdown_requested: Arc<AtomicBool>,
    conversation: Option<ConversationId>,
    hub: Option<ConversationHub>,
    events: std::sync::mpsc::Receiver<AcpEvent>,
    commands: UnboundedSender<ClientCommand>,
    /// The agent's session id once known (the host stores it here).
    pub session_id: Option<String>,
}

impl Drop for AcpClient {
    /// End the child group at any stage, even while initialize or
    /// session/new is still pending in the task, and revoke the
    /// conversation (token + sessions + state) via the full hub path.
    /// After an explicit shutdown() the graceful sequence on the task
    /// owns signalling, so Drop must not pre-empt it with SIGKILL.
    fn drop(&mut self) {
        if !self.shutdown_requested.load(Ordering::SeqCst) {
            self.guard.kill_now();
        }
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
        let shutdown_requested = Arc::new(AtomicBool::new(false));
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
            shutdown_requested,
            conversation,
            hub,
            events: event_rx,
            commands: cmd_tx,
            session_id: None,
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

    /// True while the task can still take prompts.
    #[allow(dead_code)] // test seam; is_ended is the production read
    pub fn is_alive(&self) -> bool {
        !self.is_ended()
    }

    /// Recorded process-group id (0 before spawn); quit-path
    /// termination signals only ids Lume recorded here.
    #[allow(dead_code)] // read via guard.pgid() in production
    pub fn pgid(&self) -> i32 {
        self.guard.pgid()
    }

    pub(crate) fn guard_arc(&self) -> Arc<ProcessGroupGuard> {
        self.guard.clone()
    }

    /// Start the agent before the first prompt, to learn its models.
    pub fn start(&self) {
        let _ = self.commands.send(ClientCommand::Start);
    }

    /// Change the model from the next prompt on; the conversation stays.
    pub fn set_model(&self, value: String) {
        let _ = self.commands.send(ClientCommand::SetModel(value));
    }

    /// Send one prompt text (already built with [`build_prompt`] by the host).
    #[allow(dead_code)] // test seam; production uses prompt_kind
    pub fn prompt(&self, text: impl Into<String>) -> bool {
        self.prompt_kind(text, TurnKind::Message)
    }

    /// Send one prompt with its turn kind. The kind rides through the
    /// client's queue and the host's relaunch after process death, so
    /// a summary prompt stays a summary prompt.
    pub fn prompt_kind(&self, text: impl Into<String>, kind: TurnKind) -> bool {
        if self.is_ended() {
            return false;
        }
        self.commands
            .send(ClientCommand::Prompt {
                text: text.into(),
                kind,
            })
            .is_ok()
    }

    /// Stop: session/cancel to the agent AND the host clears the
    /// conversation's active turn at once, before any agent reply.
    /// From this instant dispatch refuses no_active_turn and queued
    /// commands are refused at execution time. The bridge session is
    /// NOT revoked: a cooperating agent keeps the same ACP session.
    pub fn cancel_turn(&self) -> bool {
        if let (Some(hub), Some(conversation)) = (&self.hub, self.conversation) {
            hub.clear_turn_on_stop(conversation);
        }
        self.commands.send(ClientCommand::Cancel).is_ok()
    }

    /// Graceful Lume-owned shutdown on the client task (close stdin,
    /// 1 s, SIGTERM group, 2 s, SIGKILL group, reap, revoke via task
    /// end). Idempotent; safe while initialize/session/new is pending.
    pub fn shutdown(&self) {
        if self.shutdown_requested.swap(true, Ordering::SeqCst) {
            return;
        }
        if self.commands.send(ClientCommand::Shutdown).is_ok() {
            self.guard.begin_graceful();
        } else {
            // Task already gone: take the immediate path.
            self.shutdown_requested.store(false, Ordering::SeqCst);
            self.guard.kill_now();
        }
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
        PermissionRule::DenyAll => false,
    }
}

/// Extract `data.lumeApi` classification from an ACP error returned by `lume-agent`.
fn lume_api_error_code(error: &agent_client_protocol::Error) -> Option<String> {
    let kind = error.data.as_ref()?.get("lumeApi")?.as_str()?;
    match kind {
        "auth" | "rate_limit" | "model" | "unreachable" | "bad_response" | "service" => {
            Some(format!("lume_api:{kind}"))
        }
        _ => None,
    }
}

/// Build the `_meta` object for `session/new` and `session/resume` per 06.1-CONTRACT.
pub(crate) fn api_session_meta(
    api: &crate::browser::settings::ApiConnection,
    key: Option<&super::keychain::SecretKey>,
    model_override: Option<&str>,
    sessions_dir: &std::path::Path,
) -> agent_client_protocol::v1::schema::Meta {
    let model = model_override
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .unwrap_or(api.model.as_str());
    let value = serde_json::json!({
        "lumeApi": {
            "baseUrl": api.base_url.trim_end_matches('/'),
            "key": key.map_or("", |s| s.expose()),
            "model": model,
            "sessionsDir": sessions_dir.to_string_lossy(),
        }
    });
    value.as_object().cloned().unwrap_or_default()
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

/// A prompt error is the Codex `modelNotFound` shape: the error data
/// carries `codexErrorInfo: modelNotFound`, or the message names it.
fn is_model_not_found(error: &agent_client_protocol::Error) -> bool {
    error.message.contains("modelNotFound")
        || error
            .data
            .as_ref()
            .is_some_and(|data| data.to_string().contains("modelNotFound"))
}

fn select_items(select: &SessionConfigSelect) -> Vec<&SessionConfigSelectOption> {
    match &select.options {
        SessionConfigSelectOptions::Ungrouped(list) => list.iter().collect(),
        SessionConfigSelectOptions::Grouped(groups) => {
            groups.iter().flat_map(|g| &g.options).collect()
        }
        _ => Vec::new(),
    }
}

/// The advertised model select option: id or category `model`.
fn model_option(
    options: &[SessionConfigOption],
) -> Option<(&SessionConfigOption, &SessionConfigSelect)> {
    let option = options.iter().find(|option| {
        &*option.id.0 == "model"
            || matches!(option.category, Some(SessionConfigOptionCategory::Model))
    })?;
    match &option.kind {
        SessionConfigKind::Select(select) => Some((option, select)),
        _ => None,
    }
}

fn models_of(options: &[SessionConfigOption]) -> Models {
    let Some((_, select)) = model_option(options) else {
        return Models::default();
    };
    Models {
        current: select.current_value.0.to_string(),
        options: select_items(select)
            .into_iter()
            .map(|o| ModelItem {
                value: o.value.0.to_string(),
                name: o.name.clone(),
                description: o.description.clone(),
            })
            .collect(),
    }
}

/// `(current, next)` values of the model option, with a next value
/// different from the current one.
fn next_model_value(options: &[SessionConfigOption]) -> Option<(String, String)> {
    let (_, select) = model_option(options)?;
    let current = &select.current_value;
    select_items(select)
        .into_iter()
        .find(|o| o.value != *current)
        .map(|next| (current.0.to_string(), next.value.0.to_string()))
}

/// The read-only value of an advertised mode select option, when one
/// exists and is not already current.
fn read_only_mode_value(options: &[SessionConfigOption]) -> Option<String> {
    let select = options.iter().find(|option| {
        &*option.id.0 == "mode"
            || matches!(option.category, Some(SessionConfigOptionCategory::Mode))
    })?;
    let SessionConfigKind::Select(select) = &select.kind else {
        return None;
    };
    select_items(select)
        .into_iter()
        .find(|o| {
            o.value.0.to_ascii_lowercase().contains("read") && o.value != select.current_value
        })
        .map(|o| o.value.0.to_string())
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
    let host = events.clone();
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
    // The last event came before the process was gone: without this the
    // host would not look again until something else happens.
    host.wake();
}

#[allow(clippy::too_many_arguments)] // one Arc per shared client state
async fn run_client_inner(
    def: AgentDef,
    mut config: AcpConfig,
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
        // Keep the missing binary's name for the host's error card;
        // it is a host-known command name, never agent text.
        let code_str = match &code {
            AcpError::MissingBinary(name) => format!("missing_binary:{name}"),
            other => other.code().to_string(),
        };
        events.send_blocking(AcpEvent::AgentError {
            seq: 0,
            code: code_str,
            reason: None,
        });
    };
    // Lazily wait for the first prompt (or a request to start) before
    // resolving or spawning anything.
    let first = loop {
        match cmd_rx.recv().await {
            Some(ClientCommand::Prompt { text, kind }) => break Some((text, kind)),
            Some(ClientCommand::Start) => break None,
            Some(ClientCommand::SetModel(value)) => config.model = Some(value),
            Some(ClientCommand::Cancel) => continue,
            Some(ClientCommand::Shutdown) => return,
            None => return,
        }
    };
    events.send_blocking(AcpEvent::StartingPhase {
        seq: 0,
        text: trf(
            "Finding {name}…",
            &[(
                "name",
                if def.is_api() {
                    def.display_name.as_str()
                } else {
                    def.command.first().map_or("", String::as_str)
                },
            )],
        ),
    });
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
    let app_data = config
        .app_data_dir
        .clone()
        .or_else(|| dirs::data_dir().map(|d| d.join("lume")))
        .unwrap_or_else(|| config.workdir.join("lume-data"));
    let opencode_config_dir = app_data.join("opencode-config");
    let codex_home = app_data.join("codex-home");
    if def.id == "codex" {
        let user_home = std::env::var_os("CODEX_HOME")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .or_else(|| dirs::home_dir().map(|home| home.join(".codex")))
            .unwrap_or_default();
        if super::agent::prepare_codex_home(&codex_home, &user_home.join("auth.json")).is_err() {
            emit_error(AcpError::Workdir);
            return;
        }
    }
    if def.id == "opencode" && std::fs::create_dir_all(&opencode_config_dir).is_err() {
        emit_error(AcpError::Workdir);
        return;
    }
    let params = SessionParams {
        cwd: config.workdir.clone(),
        lume_mcp_path,
        bridge_socket: config.bridge_socket.clone(),
        bridge_token: config.bridge_token.clone(),
        opencode_config_dir,
        codex_home,
    };
    let mut session_request = match (def.session_options)(&params) {
        Ok(r) => r,
        Err(e) => {
            emit_error(e);
            return;
        }
    };
    if let Some(api) = &def.api {
        let store = config
            .key_store
            .clone()
            .unwrap_or_else(super::keychain::default_key_store);
        let account = api.key_account();
        // Run off the async executor (and off the main thread) because macOS
        // Keychain may display an authorization prompt.
        let secret = match tokio::task::spawn_blocking(move || store.get(&account)).await {
            Ok(Ok(secret)) => secret,
            Ok(Err(_)) | Err(_) => {
                emit_error(AcpError::KeychainFailed);
                return;
            }
        };
        let sessions_dir = app_data.join("api-sessions");
        session_request.meta = Some(api_session_meta(
            api,
            secret.as_ref(),
            config.model.as_deref(),
            &sessions_dir,
        ));
    }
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
    #[cfg(unix)]
    cmd.process_group(0);
    #[cfg(windows)]
    cmd.creation_flags(
        windows::Win32::System::Threading::CREATE_NO_WINDOW.0
            | windows::Win32::System::Threading::CREATE_SUSPENDED.0,
    );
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
    #[cfg(windows)]
    {
        let Some(raw_handle) = child.raw_handle() else {
            let _ = child.start_kill();
            let _ = child.wait().await;
            emit_error(AcpError::SpawnFailed);
            return;
        };
        let job = match win_create_and_assign_job(raw_handle) {
            Ok(job) => job,
            Err(_) => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                emit_error(AcpError::SpawnFailed);
                return;
            }
        };
        pid_shared.store(pid, Ordering::SeqCst);
        if !guard.set_win_job(pid as i32, job) {
            let _ = child.wait().await;
            return;
        }
        if win_resume_primary_thread(pid).is_err() {
            guard.kill_now();
            let _ = child.wait().await;
            emit_error(AcpError::SpawnFailed);
            return;
        }
    }
    #[cfg(not(windows))]
    {
        pid_shared.store(pid, Ordering::SeqCst);
        guard.set_pgid(pid as i32);
    }
    let Some(stdin) = child.stdin.take() else {
        emit_error(AcpError::SpawnFailed);
        return;
    };
    let Some(stdout) = child.stdout.take() else {
        emit_error(AcpError::SpawnFailed);
        return;
    };
    events.send_blocking(AcpEvent::StartingPhase {
        seq: 0,
        text: trf("Starting {agent}…", &[("agent", def.display_name.as_str())]),
    });
    let streams = ByteStreams::new(stdin.compat_write(), stdout.compat());
    let perm_def = def.clone();
    let tx_main = events.clone();
    let accum = Arc::new(std::sync::Mutex::new(ChunkAccum::default()));
    let accum_notif = accum.clone();
    let accum_main = accum.clone();
    let accum_perm = accum.clone();
    let display_name_main = def.display_name.clone();
    let supports_model_fallback = def.supports_model_fallback;
    let exited = Arc::new(AtomicBool::new(false));
    let exited_outer = exited.clone();
    let mut first_prompt = first;
    let mut wanted_model = config.model.take();
    let mut pending: VecDeque<(String, TurnKind)> = VecDeque::new();
    let cancel_escalation = config.cancel_escalation;
    // Same servers and options as a new session: a resumed one must be
    // just as isolated.
    let resume_request = config.resume.clone().map(|id| {
        let mut request = ResumeSessionRequest::new(id, &params.cwd)
            .mcp_servers(session_request.mcp_servers.clone());
        request.meta = session_request.meta.clone();
        request
    });

    let result = Client
        .v1()
        .on_receive_notification(
            async move |notification: SessionNotification, _cx| {
                match notification.update {
                    SessionUpdate::AgentMessageChunk(chunk) => {
                        if let ContentBlock::Text(text) = chunk.content {
                            let agent_id = chunk.message_id.map(|m| m.0.to_string());
                            accum_notif.lock().unwrap().push(agent_id, &text.text);
                        }
                    }
                    SessionUpdate::ToolCall(call) => {
                        let mut accum = accum_notif.lock().unwrap();
                        accum.page_action();
                        let server = call.raw_input.as_ref().and_then(|v| v.get("server"));
                        if server.and_then(|v| v.as_str()) == Some("lume") {
                            accum.lume_calls.insert(call.tool_call_id.0.to_string());
                        }
                    }
                    _ => {}
                }
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |mut request: RequestPermissionRequest, responder, _cx| {
                // Codex names the server only in the call it announced
                // just before asking; the request repeats the id alone.
                let call = &mut request.tool_call;
                if call.fields.raw_input.is_none()
                    && accum_perm
                        .lock()
                        .unwrap()
                        .lume_calls
                        .contains(&*call.tool_call_id.0)
                {
                    call.fields.raw_input = Some(serde_json::json!({ "server": "lume" }));
                }
                responder.respond(decide_permission(&perm_def, &request))
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(streams, async move |cx: ConnectionTo<Agent>| {
            let mut pending_cancel = false;
            // Await a start-up request while still honouring host
            // commands: Stop during initialize/session/new is remembered
            // and applied to the first prompt; Shutdown (or a dropped
            // host handle) ends the connection at once.
            macro_rules! await_start {
                ($fut:expr) => {{
                    let fut = $fut;
                    tokio::pin!(fut);
                    loop {
                        tokio::select! {
                            res = &mut fut => break res,
                            cmd = cmd_rx.recv() => match cmd {
                                Some(ClientCommand::Prompt { text, kind }) => {
                                    pending.push_back((text, kind))
                                }
                                Some(ClientCommand::Cancel) => pending_cancel = true,
                                Some(ClientCommand::SetModel(value)) => {
                                    wanted_model = Some(value)
                                }
                                Some(ClientCommand::Start) => {}
                                Some(ClientCommand::Shutdown) | None => return Ok(()),
                            }
                        }
                    }
                }};
            }
            let init = await_start!(
                cx.send_request(InitializeRequest::new(ProtocolVersion::V1))
                    .block_task()
            );
            if init.is_err() {
                // Dead or alive, it never answered: with npx that is a
                // failed download, not a crash (UI-SPEC States).
                send_reliable_async(
                    &tx_main,
                    AcpEvent::AgentError {
                        seq: 0,
                        code: AcpError::InitializeFailed.code().to_string(),
                        reason: None,
                    },
                )
                .await;
                return Ok(());
            }
            send_reliable_async(
                &tx_main,
                AcpEvent::StartingPhase {
                    seq: 0,
                    text: trf(
                        "Waiting for {agent} to be ready…",
                        &[("agent", display_name_main.as_str())],
                    ),
                },
            )
            .await;
            let resuming = resume_request.is_some();
            let mut resumed = None;
            if let Some(request) = resume_request {
                let id = request.session_id.clone();
                if let Ok(r) = await_start!(cx.send_request(request).block_task()) {
                    resumed = Some((id, r.config_options));
                }
            }
            // A failed resume falls back to a new session, whose own
            // error (signed out, dead process) is the one to report.
            let forgotten = resuming && resumed.is_none();
            let session = match resumed {
                Some(session) => Ok(session),
                None => await_start!(cx.send_request(session_request).block_task())
                    .map(|s| (s.session_id, s.config_options)),
            };
            let (session_id, mut session_config_options) = match session {
                Ok((session_id, config_options)) => {
                    send_reliable_async(
                        &tx_main,
                        AcpEvent::StartingPhase {
                            seq: 0,
                            text: String::new(),
                        },
                    )
                    .await;
                    if forgotten {
                        send_reliable_async(
                            &tx_main,
                            AcpEvent::SystemLine {
                                seq: 0,
                                text: trf(
                                    "{agent} could not reopen this conversation. It does not remember the messages above.",
                                    &[("agent", display_name_main.as_str())],
                                ),
                            },
                        )
                        .await;
                    }
                    let config_options = config_options.unwrap_or_default();
                    send_reliable_async(
                        &tx_main,
                        AcpEvent::SessionReady {
                            seq: 0,
                            session_id: session_id.0.to_string(),
                            models: models_of(&config_options),
                        },
                    )
                    .await;
                    (session_id, config_options)
                }
                Err(e) => {
                    if is_connection_terminated(&e) || is_incoming_transport_closed(&e) {
                        send_reliable_async(
                            &tx_main,
                            AcpEvent::AgentExited {
                                seq: 0,
                                code: AcpError::ConnectionLost.code().to_string(),
                            },
                        )
                        .await;
                    } else {
                        send_reliable_async(
                            &tx_main,
                            AcpEvent::AgentError {
                                seq: 0,
                                // API errors carry data.lumeApi; CLI auth errors use -32000.
                                code: lume_api_error_code(&e).unwrap_or_else(|| {
                                    if i32::from(e.code) == -32000 {
                                        "agent_error_-32000".to_string()
                                    } else {
                                        AcpError::SessionNewFailed.code().to_string()
                                    }
                                }),
                                reason: sanitize_reason(&e.message),
                            },
                        )
                        .await;
                    }
                    return Ok(());
                }
            };
            loop {
                // The user's model, when this agent offers it.
                if let Some(value) = wanted_model.take()
                    && let Some((option, select)) = model_option(&session_config_options)
                    && *select.current_value.0 != *value
                    && let Some(item) =
                        select_items(select).into_iter().find(|o| *o.value.0 == *value)
                {
                    let name = item.name.clone();
                    let request = SetSessionConfigOptionRequest::new(
                        session_id.clone(),
                        option.id.clone(),
                        SessionConfigOptionValue::value_id(value),
                    );
                    match await_start!(cx.send_request(request).block_task()) {
                        Ok(applied) => session_config_options = applied.config_options,
                        Err(_) => {
                            send_reliable_async(
                                &tx_main,
                                AcpEvent::SystemLine {
                                    seq: 0,
                                    text: trf(
                                        "{agent} couldn't switch to {model}.",
                                        &[("agent", display_name_main.as_str()), ("model", &name)],
                                    ),
                                },
                            )
                            .await;
                        }
                    }
                    send_reliable_async(
                        &tx_main,
                        AcpEvent::ModelsChanged {
                            seq: 0,
                            models: models_of(&session_config_options),
                        },
                    )
                    .await;
                }
                // Codex mode via advertised configOptions, when present:
                // move an advertised mode selector to its read-only
                // value, again if a model change moved it. No
                // `session/set_mode` call anywhere.
                if supports_model_fallback
                    && let Some(mode_value) = read_only_mode_value(&session_config_options)
                    && let Some(option) = session_config_options.iter().find(|option| {
                        &*option.id.0 == "mode"
                            || matches!(option.category, Some(SessionConfigOptionCategory::Mode))
                    })
                {
                    let request = SetSessionConfigOptionRequest::new(
                        session_id.clone(),
                        option.id.clone(),
                        SessionConfigOptionValue::value_id(mode_value),
                    );
                    match await_start!(cx.send_request(request).block_task()) {
                        Ok(applied) => session_config_options = applied.config_options,
                        // Without read-only the agent could write files.
                        Err(e) => {
                            send_reliable_async(
                                &tx_main,
                                AcpEvent::AgentError {
                                    seq: 0,
                                    code: AcpError::SessionNewFailed.code().to_string(),
                                    reason: sanitize_reason(&e.message),
                                },
                            )
                            .await;
                            return Ok(());
                        }
                    }
                }
                // Picked while the requests above were on their way.
                if wanted_model.is_some() {
                    continue;
                }
                let (text, kind) = if let Some(t) = first_prompt.take() {
                    t
                } else if let Some(t) = pending.pop_front() {
                    t
                } else {
                    match cmd_rx.recv().await {
                        Some(ClientCommand::Prompt { text, kind }) => (text, kind),
                        // No turn is active between prompts: a Stop that
                        // lands here (pressed twice, or just as the turn
                        // ended) must not cancel the next turn.
                        Some(ClientCommand::Cancel) => continue,
                        Some(ClientCommand::SetModel(value)) => {
                            wanted_model = Some(value);
                            continue;
                        }
                        Some(ClientCommand::Start) => continue,
                        Some(ClientCommand::Shutdown) => return Ok(()),
                        None => return Ok(()),
                    }
                };
                // Stop pressed while starting applies to this prompt: it
                // is never sent. A cancel sent before it would be ignored.
                if std::mem::take(&mut pending_cancel) {
                    send_reliable_async(
                        &tx_main,
                        AcpEvent::TurnStopped {
                            seq: 0,
                            killed: false,
                        },
                    )
                    .await;
                    continue;
                }
                let turn = match &turn_hub {
                    Some((hub, conversation)) => match hub.begin_turn(*conversation, kind) {
                        Ok(n) => Some(n),
                        Err(_) => {
                            send_reliable_async(
                                &tx_main,
                                AcpEvent::AgentError {
                                    seq: 0,
                                    code: AcpError::TurnActive.code().to_string(),
                                    reason: None,
                                },
                            )
                            .await;
                            continue;
                        }
                    },
                    None => None,
                };
                if kind == TurnKind::Summary
                    && let (Some((hub, conversation)), Some(_)) = (&turn_hub, turn)
                {
                    // Host-side summary flag: set before the prompt is
                    // sent, cleared when it resolves (below / Stop).
                    hub.set_summary_flag(*conversation, true);
                }
                let mut cancel_req = false;
                let mut cancel_deadline: Option<tokio::time::Instant> = None;
                // Text that trailed in after the previous turn ended.
                *accum_main.lock().unwrap() = ChunkAccum::default();
                let mut flush_tick = tokio::time::interval(FLUSH_INTERVAL);
                flush_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                // One-shot Codex model fallback: a `modelNotFound`
                // prompt error before any page action retries
                // the prompt once after `session/set_config_option`.
                let mut fallback_used = false;
                let response = loop {
                    let request = PromptRequest::new(
                        session_id.clone(),
                        vec![ContentBlock::Text(TextContent::new(text.clone()))],
                    );
                    let fut = cx.send_request(request).block_task();
                    tokio::pin!(fut);
                    let res = loop {
                    tokio::select! {
                        biased;
                        res = &mut fut => break res,
                        _ = flush_tick.tick() => {
                            let blocks = accum_main.lock().unwrap().take_dirty();
                            send_blocks(blocks, false, &tx_main).await;
                        }
                        _ = tokio::time::sleep_until(
                            cancel_deadline.unwrap_or_else(|| {
                                tokio::time::Instant::now() + Duration::from_secs(86400)
                            })
                        ), if cancel_req => {
                            // Escalation: the agent ignored session/cancel
                            // for the whole window. One terminate path,
                            // shared with crash: the connection ends, the
                            // group shutdown below runs, run_client
                            // revokes the conversation. Prompts queued in
                            // `pending` die with this client; the host
                            // relaunches their texts on a fresh process.
                            if let (Some((hub, conversation)), Some(n)) = (&turn_hub, turn) {
                                hub.end_turn(*conversation, n);
                                hub.set_summary_flag(*conversation, false);
                            }
                            flush_final(&accum_main, &tx_main).await;
                            send_reliable_async(
                                &tx_main,
                                AcpEvent::TurnStopped { seq: 0, killed: true },
                            )
                            .await;
                            return Ok(());
                        }
                        cmd = cmd_rx.recv() => match cmd {
                            // Sent during Stopping: queued, runs as the
                            // next turn only after this prompt resolves.
                            Some(ClientCommand::Prompt { text, kind }) => {
                                pending.push_back((text, kind))
                            }
                            Some(ClientCommand::SetModel(value)) => wanted_model = Some(value),
                            Some(ClientCommand::Start) => {}
                            Some(ClientCommand::Cancel) => {
                                if !cancel_req {
                                    cancel_req = true;
                                    cancel_deadline = Some(
                                        tokio::time::Instant::now() + cancel_escalation,
                                    );
                                    if let (Some((hub, conversation)), Some(_n)) =
                                        (&turn_hub, turn)
                                    {
                                        hub.clear_turn_on_stop(*conversation);
                                    }
                                    let _ = cx.send_notification(CancelNotification::new(
                                        session_id.clone(),
                                    ));
                                }
                            }
                            Some(ClientCommand::Shutdown) | None => {
                                if let (Some((hub, conversation)), Some(n)) = (&turn_hub, turn) {
                                    hub.end_turn(*conversation, n);
                                    hub.set_summary_flag(*conversation, false);
                                }
                                flush_final(&accum_main, &tx_main).await;
                                return Ok(());
                            }
                        }
                    }
                    };
                    // Fallback decision (once, generic over the
                    // definition flag; never over produced output).
                    let fallback = if supports_model_fallback
                        && !fallback_used
                        && !cancel_req
                    {
                        match &res {
                            Err(e)
                                if !is_connection_terminated(e)
                                    && !is_incoming_transport_closed(e)
                                    && is_model_not_found(e)
                                    && !accum_main.lock().unwrap().saw_action =>
                            {
                                // Any text is Codex's own notice about the
                                // model: the system line below replaces it.
                                *accum_main.lock().unwrap() = ChunkAccum::default();
                                next_model_value(&session_config_options)
                            }
                            _ => None,
                        }
                    } else {
                        None
                    };
                    let Some((current_model, next_model)) = fallback else {
                        break res;
                    };
                    let Some((option, _)) = model_option(&session_config_options) else {
                        break res;
                    };
                    let set_request = SetSessionConfigOptionRequest::new(
                        session_id.clone(),
                        option.id.clone(),
                        SessionConfigOptionValue::value_id(next_model.clone()),
                    );
                    let set_fut = cx.send_request(set_request).block_task();
                    tokio::pin!(set_fut);
                    // Stop during the fallback is remembered and
                    // applied to the retry; Shutdown ends here.
                    let set_res = loop {
                        tokio::select! {
                            biased;
                            res2 = &mut set_fut => break Some(res2),
                            cmd = cmd_rx.recv() => match cmd {
                                Some(ClientCommand::Prompt { text, kind }) => {
                                    pending.push_back((text, kind))
                                }
                                Some(ClientCommand::Cancel) => pending_cancel = true,
                                Some(ClientCommand::SetModel(value)) => {
                                    wanted_model = Some(value)
                                }
                                Some(ClientCommand::Start) => {}
                                Some(ClientCommand::Shutdown) | None => {
                                    if let (Some((hub, conversation)), Some(n)) =
                                        (&turn_hub, turn)
                                    {
                                        hub.end_turn(*conversation, n);
                                        hub.set_summary_flag(*conversation, false);
                                    }
                                    flush_final(&accum_main, &tx_main).await;
                                    return Ok(());
                                }
                            }
                        }
                    };
                    if pending_cancel {
                        // Stopped before the retry was sent: do not send it.
                        pending_cancel = false;
                        cancel_req = true;
                        break res;
                    }
                    match set_res {
                        Some(Ok(applied)) => {
                            fallback_used = true;
                            if !applied.config_options.is_empty() {
                                session_config_options = applied.config_options;
                            }
                            send_reliable_async(
                                &tx_main,
                                AcpEvent::SystemLine {
                                    seq: 0,
                                    text: trf(
                                        "{agent} can't use {current} with your account. Using {next}.",
                                        &[
                                            ("agent", display_name_main.as_str()),
                                            ("current", &current_model),
                                            ("next", &next_model),
                                        ],
                                    ),
                                },
                            )
                            .await;
                            send_reliable_async(
                                &tx_main,
                                AcpEvent::ModelsChanged {
                                    seq: 0,
                                    models: models_of(&session_config_options),
                                },
                            )
                            .await;
                            continue;
                        }
                        _ => break res,
                    }
                };
                if let (Some((hub, conversation)), Some(n)) = (&turn_hub, turn) {
                    hub.end_turn(*conversation, n);
                    hub.set_summary_flag(*conversation, false);
                }
                flush_final(&accum_main, &tx_main).await;
                match response {
                    Ok(resp) => {
                        // Cancelled turn: TurnStopped (session usable),
                        // never a plain TurnFinished the panel could
                        // mistake for the next turn's end.
                        let ev = if cancel_req {
                            AcpEvent::TurnStopped {
                                seq: 0,
                                killed: false,
                            }
                        } else {
                            AcpEvent::TurnFinished {
                                seq: 0,
                                stop_reason: stop_reason_wire(&resp.stop_reason),
                            }
                        };
                        send_reliable_async(&tx_main, ev).await;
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
                                        seq: 0,
                                        code: AcpError::ConnectionLost.code().to_string(),
                                    },
                                )
                                .await;
                            }
                            return Ok(());
                        }
                        if cancel_req {
                            // Some agents answer a cancelled prompt with an error.
                            send_reliable_async(
                                &tx_main,
                                AcpEvent::TurnStopped {
                                    seq: 0,
                                    killed: false,
                                },
                            )
                            .await;
                            continue;
                        }
                        send_reliable_async(
                            &tx_main,
                            AcpEvent::AgentError {
                                seq: 0,
                                code: lume_api_error_code(&e)
                                    .unwrap_or_else(|| format!("agent_error_{}", e.code.value())),
                                reason: sanitize_reason(&e.message),
                            },
                        )
                        .await;
                    }
                }
            }
        })
        .await;

    // Connection ended for any reason (prompt done + host gone,
    // shutdown, escalation kill, crash): Lume-owned group shutdown.
    // Stdin is already closed (connection streams dropped); the
    // sequence waits, then signals the GROUP (never only the leader,
    // and never reaping before the group is finished), then reaps.
    shutdown_child(
        &mut child,
        &guard,
        Duration::from_secs(1),
        Duration::from_secs(2),
    )
    .await;
    if result.is_err() && !exited_outer.swap(true, Ordering::SeqCst) {
        flush_final(&accum, &events).await;
        send_reliable_async(
            &events,
            AcpEvent::AgentExited {
                seq: 0,
                code: AcpError::ConnectionLost.code().to_string(),
            },
        )
        .await;
    }
}
