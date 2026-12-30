//! Saved agent conversations: what the panel showed, plus the agent's own
//! session id so the conversation can go on in a new process. Same
//! threading rule as `session.rs`: one thread owns the connection.
//! Private windows have no agent chat, so nothing of theirs lands here.

use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread::JoinHandle;

use anyhow::Result;
use rusqlite::{Connection, OptionalExtension};

use super::panel_ipc::PanelEvent;
use crate::acp::client::ModelItem;
use crate::i18n::tr;

const SCHEMA_V1: &str = "\
CREATE TABLE IF NOT EXISTS chats (
    id TEXT PRIMARY KEY,
    agent_id TEXT NOT NULL,
    session_id TEXT,
    title TEXT NOT NULL,
    updated_at INTEGER NOT NULL,
    events TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS models (
    agent_id TEXT PRIMARY KEY,
    value TEXT NOT NULL,
    name TEXT NOT NULL
);";

/// shortcut: older conversations stay saved but are not listed; add
/// search when someone has more than this.
const LISTED: usize = 200;

#[derive(Debug, Clone, PartialEq)]
pub struct Chat {
    pub id: String,
    pub agent_id: String,
    pub session_id: Option<String>,
    pub title: String,
    pub events: Vec<PanelEvent>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChatInfo {
    pub id: String,
    pub agent_id: String,
    pub title: String,
    /// Milliseconds since the epoch.
    pub updated_at: i64,
}

impl Chat {
    pub fn new(agent_id: &str) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            agent_id: agent_id.to_string(),
            session_id: None,
            title: String::new(),
            events: Vec::new(),
        }
    }

    /// Keep what the panel must show again when the chat is reopened.
    pub fn record(&mut self, event: &PanelEvent) {
        match event {
            PanelEvent::UserMessage { text, .. } => {
                self.set_title(text);
                self.events.push(event.clone());
            }
            PanelEvent::SummaryRequested { chip_label } => {
                self.set_title(chip_label.strip_prefix(tr("For: ")).unwrap_or(chip_label));
                self.events.push(PanelEvent::UserMessage {
                    text: tr("Summarize this page").into(),
                    chip: chip_label.clone(),
                });
            }
            PanelEvent::AssistantMarkdown {
                seq,
                message_id,
                nodes,
                ..
            } => {
                let new = PanelEvent::AssistantMarkdown {
                    seq: *seq,
                    message_id: message_id.clone(),
                    complete: true,
                    nodes: nodes.clone(),
                };
                self.upsert(new, |old| {
                    matches!(old, PanelEvent::AssistantMarkdown { message_id: m, .. } if m == message_id)
                });
            }
            PanelEvent::ToolLine { call_id, .. } => {
                self.upsert(
                    event.clone(),
                    |old| matches!(old, PanelEvent::ToolLine { call_id: c, .. } if c == call_id),
                );
            }
            PanelEvent::SystemLine { text, .. } => self.events.push(PanelEvent::SystemLine {
                text: text.clone(),
                // Its button belongs to a live conversation.
                allow_line_id: None,
            }),
            PanelEvent::TurnStopped { .. } | PanelEvent::NewConversationStarted => {
                self.events.push(event.clone());
            }
            _ => {}
        }
    }

    fn set_title(&mut self, text: &str) {
        if self.title.is_empty() {
            let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
            self.title = line.chars().take(80).collect();
        }
    }

    /// Message and call ids repeat across agent processes, so only the
    /// current turn is searched for an earlier version of the same item.
    fn upsert(&mut self, event: PanelEvent, same: impl Fn(&PanelEvent) -> bool) {
        let old = self
            .events
            .iter_mut()
            .rev()
            .take_while(|e| !matches!(e, PanelEvent::UserMessage { .. }))
            .find(|e| same(e));
        match old {
            Some(old) => *old = event,
            None => self.events.push(event),
        }
    }
}

enum Job {
    Save(Chat, i64),
    Delete(String),
    List(mpsc::Sender<Vec<ChatInfo>>),
    Load(String, mpsc::Sender<Option<Chat>>),
    SaveModel(String, ModelItem),
    DeleteModel(String),
    Models(mpsc::Sender<Vec<(String, ModelItem)>>),
}

/// Strictly a canonical 36-character UUID (no slashes, dots, or path components).
pub fn is_valid_session_uuid(id: &str) -> bool {
    id.len() == 36
        && id.is_ascii()
        && uuid::Uuid::parse_str(id)
            .is_ok_and(|u| u.hyphenated().to_string().eq_ignore_ascii_case(id))
}

/// Delete `<app_data_dir>/api-sessions/<session_id>.json` only if `session_id`
/// is a valid UUID. Returns true when a file was deleted.
pub fn delete_api_session_file(app_data_dir: &Path, session_id: &str) -> bool {
    if !is_valid_session_uuid(session_id) {
        return false;
    }
    let path = app_data_dir
        .join("api-sessions")
        .join(format!("{session_id}.json"));
    std::fs::remove_file(path).is_ok()
}

/// Jobs run in order, so a list or load sees every earlier save. Dropping
/// the store finishes the queued jobs first.
pub struct ChatStore {
    tx: Option<mpsc::Sender<Job>>,
    handle: Option<JoinHandle<()>>,
}

pub fn default_db_path() -> Option<PathBuf> {
    dirs::data_dir().map(|d| d.join("lume").join("chats.db"))
}

impl ChatStore {
    pub fn spawn(path: PathBuf) -> Self {
        let (tx, rx) = mpsc::channel();
        let app_data_dir = path.parent().map(Path::to_path_buf);
        let handle = std::thread::Builder::new()
            .name("lume-chats".into())
            .spawn(move || {
                let conn = match open(&path) {
                    Ok(conn) => conn,
                    Err(e) => {
                        tracing::error!("chats: cannot open {path:?}: {e}");
                        return;
                    }
                };
                for job in rx {
                    if let Err(e) = run(&conn, app_data_dir.as_deref(), job) {
                        tracing::error!("chats: {e}");
                    }
                }
            })
            .expect("spawn chats thread");
        Self {
            tx: Some(tx),
            handle: Some(handle),
        }
    }

    fn send(&self, job: Job) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(job);
        }
    }

    pub fn save(&self, chat: Chat) {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64);
        self.send(Job::Save(chat, now));
    }

    pub fn delete(&self, id: String) {
        self.send(Job::Delete(id));
    }

    pub fn list(&self) -> Vec<ChatInfo> {
        let (tx, rx) = mpsc::channel();
        self.send(Job::List(tx));
        rx.recv().unwrap_or_default()
    }

    pub fn load(&self, id: String) -> Option<Chat> {
        let (tx, rx) = mpsc::channel();
        self.send(Job::Load(id, tx));
        rx.recv().ok().flatten()
    }

    /// Remember the model the user picked for an agent.
    pub fn save_model(&self, agent_id: String, model: ModelItem) {
        self.send(Job::SaveModel(agent_id, model));
    }

    /// Forget the remembered model for an agent (e.g. edited/removed connection).
    pub fn delete_model(&self, agent_id: String) {
        self.send(Job::DeleteModel(agent_id));
    }

    /// The picked model of each agent, by agent id.
    pub fn models(&self) -> Vec<(String, ModelItem)> {
        let (tx, rx) = mpsc::channel();
        self.send(Job::Models(tx));
        rx.recv().unwrap_or_default()
    }
}

impl Drop for ChatStore {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn open(path: &Path) -> Result<Connection> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let conn = Connection::open(path)?;
    conn.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))?;
    // A deleted conversation must not stay readable in the file.
    conn.pragma_update(None, "secure_delete", true)?;
    conn.execute_batch(SCHEMA_V1)?;
    Ok(conn)
}

fn run(conn: &Connection, app_data_dir: Option<&Path>, job: Job) -> Result<()> {
    match job {
        Job::Save(chat, now) => {
            conn.execute(
                "INSERT OR REPLACE INTO chats (id, agent_id, session_id, title, updated_at, events) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    chat.id,
                    chat.agent_id,
                    chat.session_id,
                    chat.title,
                    now,
                    serde_json::to_string(&chat.events)?,
                ],
            )?;
        }
        Job::Delete(id) => {
            let session_id: Option<Option<String>> = conn
                .query_row("SELECT session_id FROM chats WHERE id = ?1", [&id], |r| {
                    r.get(0)
                })
                .optional()?;
            conn.execute("DELETE FROM chats WHERE id = ?1", [&id])?;
            if let (Some(dir), Some(Some(sid))) = (app_data_dir, session_id) {
                delete_api_session_file(dir, &sid);
            }
        }
        Job::List(reply) => {
            let mut stmt = conn.prepare(
                "SELECT id, agent_id, title, updated_at FROM chats ORDER BY updated_at DESC LIMIT ?1",
            )?;
            let rows = stmt.query_map([LISTED as i64], |r| {
                Ok(ChatInfo {
                    id: r.get(0)?,
                    agent_id: r.get(1)?,
                    title: r.get(2)?,
                    updated_at: r.get(3)?,
                })
            })?;
            let _ = reply.send(rows.filter_map(Result::ok).collect());
        }
        Job::Load(id, reply) => {
            let row = conn
                .query_row(
                    "SELECT id, agent_id, session_id, title, events FROM chats WHERE id = ?1",
                    [id],
                    |r| {
                        Ok((
                            Chat {
                                id: r.get(0)?,
                                agent_id: r.get(1)?,
                                session_id: r.get(2)?,
                                title: r.get(3)?,
                                events: Vec::new(),
                            },
                            r.get::<_, String>(4)?,
                        ))
                    },
                )
                .optional()?;
            let chat = row.map(|(mut chat, events)| {
                // An event this version cannot read is skipped, not fatal.
                chat.events = serde_json::from_str::<Vec<serde_json::Value>>(&events)
                    .unwrap_or_default()
                    .into_iter()
                    .filter_map(|v| serde_json::from_value(v).ok())
                    .collect();
                chat
            });
            let _ = reply.send(chat);
        }
        Job::SaveModel(agent_id, model) => {
            conn.execute(
                "INSERT OR REPLACE INTO models (agent_id, value, name) VALUES (?1, ?2, ?3)",
                [agent_id, model.value, model.name],
            )?;
        }
        Job::DeleteModel(agent_id) => {
            conn.execute("DELETE FROM models WHERE agent_id = ?1", [agent_id])?;
        }
        Job::Models(reply) => {
            let mut stmt = conn.prepare("SELECT agent_id, value, name FROM models")?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get(0)?,
                    ModelItem {
                        value: r.get(1)?,
                        name: r.get(2)?,
                        description: None,
                    },
                ))
            })?;
            let _ = reply.send(rows.filter_map(Result::ok).collect());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn user(text: &str) -> PanelEvent {
        PanelEvent::UserMessage {
            text: text.into(),
            chip: "No page attached".into(),
        }
    }

    fn reply(id: &str, text: &str, complete: bool) -> PanelEvent {
        PanelEvent::AssistantMarkdown {
            seq: 1,
            message_id: id.into(),
            complete,
            nodes: serde_json::json!({ "t": "root", "c": [{ "t": "text", "text": text }] }),
        }
    }

    #[test]
    fn a_saved_chat_reopens_as_it_was_shown_and_can_be_deleted() {
        let dir = std::env::temp_dir().join(format!("lume-chats-{}", uuid::Uuid::new_v4()));
        let path = dir.join("chats.db");
        let mut chat = Chat::new("codex");
        chat.record(&user("  quantos\n ovos? "));
        chat.record(&reply("m1", "qu", false));
        chat.record(&reply("m1", "quatro", false));
        chat.record(&PanelEvent::TurnFinished {
            stop_reason: "end_turn".into(),
        });
        chat.record(&user("e cenouras?"));
        // A new process numbers its messages from the start again.
        chat.record(&reply("m1", "tres", true));
        chat.session_id = Some("sess-9".into());
        assert_eq!(chat.title, "quantos ovos?");
        assert_eq!(
            chat.events,
            vec![
                user("  quantos\n ovos? "),
                reply("m1", "quatro", true),
                user("e cenouras?"),
                reply("m1", "tres", true),
            ]
        );

        let store = ChatStore::spawn(path.clone());
        store.save(chat.clone());
        let model = |value: &str| ModelItem {
            value: value.into(),
            name: value.to_uppercase(),
            description: None,
        };
        store.save_model("codex".into(), model("old"));
        store.save_model("codex".into(), model("new"));
        drop(store); // quitting right after a save must not lose it
        let store = ChatStore::spawn(path);
        assert_eq!(store.models(), vec![("codex".to_string(), model("new"))]);
        assert_eq!(store.load(chat.id.clone()), Some(chat.clone()));
        let listed = store.list();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].title, "quantos ovos?");
        store.delete(chat.id.clone());
        assert_eq!(store.load(chat.id), None);
        assert!(store.list().is_empty());
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn chat_deletion_removes_uuid_api_session_and_rejects_hostile_ids() {
        let dir = std::env::temp_dir().join(format!("lume-chats-api-{}", uuid::Uuid::new_v4()));
        let sessions = dir.join("api-sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let db = dir.join("chats.db");

        // Victim files that must never be touched by hostile session ids.
        let outside_victim = dir.join("settings.json");
        std::fs::write(&outside_victim, b"{}").unwrap();
        let non_uuid_victim = sessions.join("not-a-uuid.json");
        std::fs::write(&non_uuid_victim, b"[]").unwrap();

        let valid_sid = uuid::Uuid::new_v4().to_string();
        let valid_file = sessions.join(format!("{valid_sid}.json"));
        std::fs::write(&valid_file, b"[]").unwrap();

        let store = ChatStore::spawn(db);
        let mut good_chat = Chat::new("api-550e8400-e29b-41d4-a716-446655440000");
        good_chat.session_id = Some(valid_sid.clone());
        store.save(good_chat.clone());

        let hostile_ids = [
            "../settings",
            "../../settings",
            "not-a-uuid",
            "/tmp/evil",
            &format!("{valid_sid}/../../settings"),
            "550e8400e29b41d4a716446655440000", // missing hyphens
        ];
        let mut hostile_chat_ids = Vec::new();
        for sid in hostile_ids {
            assert!(!is_valid_session_uuid(sid), "should reject {sid}");
            let mut chat = Chat::new("api-550e8400-e29b-41d4-a716-446655440000");
            chat.session_id = Some(sid.to_string());
            hostile_chat_ids.push(chat.id.clone());
            store.save(chat);
        }

        store.delete(good_chat.id.clone());
        for cid in hostile_chat_ids {
            store.delete(cid);
        }
        // Flush the store thread before asserting filesystem state.
        assert!(store.list().is_empty());
        drop(store);

        assert!(
            !valid_file.exists(),
            "valid UUID api-session file must be deleted"
        );
        assert!(
            outside_victim.exists(),
            "hostile traversal must not delete settings.json"
        );
        assert!(
            non_uuid_victim.exists(),
            "non-UUID file must not be deleted"
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
