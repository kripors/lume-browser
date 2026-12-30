//! History, bookmarks and the downloads list in one SQLite file, owned by
//! one thread (same pattern as `chats.rs`).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, anyhow};
use rusqlite::{Connection, OptionalExtension, params};
use url::Url;

const DAY_MS: i64 = 86_400_000;
const RETENTION_MS: i64 = 90 * DAY_MS;
const REVISIT_MS: i64 = 30 * 60 * 1000;
const MAX_IMPORT_DEPTH: usize = 50;
const MAX_BOOKMARK_ICON_BYTES: usize = 64 * 1024;

const SCHEMA_V1: &str = "\
CREATE TABLE IF NOT EXISTS history (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    url TEXT NOT NULL,
    title TEXT NOT NULL,
    at INTEGER NOT NULL,
    url_fold TEXT NOT NULL,
    url_key TEXT NOT NULL,
    title_fold TEXT NOT NULL,
    title_words TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_history_url_key ON history(url_key);
CREATE INDEX IF NOT EXISTS idx_history_url_at ON history(url, at);
CREATE TABLE IF NOT EXISTS history_words (
    history_id INTEGER NOT NULL,
    word TEXT NOT NULL,
    PRIMARY KEY (history_id, word)
) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS idx_history_words_word ON history_words(word);
CREATE TABLE IF NOT EXISTS bookmarks (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    parent INTEGER,
    title TEXT NOT NULL,
    url TEXT,
    position INTEGER NOT NULL,
    url_key TEXT NOT NULL DEFAULT '',
    title_fold TEXT NOT NULL DEFAULT '',
    title_words TEXT NOT NULL DEFAULT ''
);
CREATE INDEX IF NOT EXISTS idx_bookmarks_parent ON bookmarks(parent, position);
CREATE INDEX IF NOT EXISTS idx_bookmarks_url ON bookmarks(url);
CREATE TABLE IF NOT EXISTS bookmark_icons (
    host TEXT PRIMARY KEY,
    icon TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS downloads (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    name TEXT NOT NULL,
    url TEXT NOT NULL,
    path TEXT NOT NULL,
    state TEXT NOT NULL,
    received INTEGER NOT NULL DEFAULT 0,
    total INTEGER,
    at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_downloads_at ON downloads(at);
CREATE VIRTUAL TABLE IF NOT EXISTS history_fts USING fts5(
    url_key, title_fold,
    content='history', content_rowid='id',
    tokenize='trigram'
);
CREATE TRIGGER IF NOT EXISTS history_ai AFTER INSERT ON history BEGIN
    INSERT INTO history_fts(rowid, url_key, title_fold)
    VALUES (new.id, new.url_key, new.title_fold);
END;
CREATE TRIGGER IF NOT EXISTS history_ad AFTER DELETE ON history BEGIN
    INSERT INTO history_fts(history_fts, rowid, url_key, title_fold)
    VALUES ('delete', old.id, old.url_key, old.title_fold);
END;
CREATE TRIGGER IF NOT EXISTS history_au AFTER UPDATE ON history BEGIN
    INSERT INTO history_fts(history_fts, rowid, url_key, title_fold)
    VALUES ('delete', old.id, old.url_key, old.title_fold);
    INSERT INTO history_fts(rowid, url_key, title_fold)
    VALUES (new.id, new.url_key, new.title_fold);
END;
CREATE VIRTUAL TABLE IF NOT EXISTS history_vocab USING fts5vocab(history_fts, row);
CREATE TRIGGER IF NOT EXISTS history_words_ad AFTER DELETE ON history BEGIN
    DELETE FROM history_words WHERE history_id = old.id;
END;
CREATE TRIGGER IF NOT EXISTS history_words_au AFTER UPDATE ON history BEGIN
    DELETE FROM history_words WHERE history_id = old.id;
END;";

#[derive(Debug, Clone, PartialEq)]
pub struct HistoryItem {
    pub id: i64,
    pub url: String,
    pub title: String,
    pub at: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Bookmark {
    pub id: i64,
    pub parent: Option<i64>,
    pub title: String,
    pub url: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Suggestion {
    pub url: String,
    pub title: String,
    pub bookmarked: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct DownloadItem {
    pub id: i64,
    pub name: String,
    pub url: String,
    pub path: String,
    pub state: String,
    pub received: i64,
    pub total: Option<i64>,
    pub at: i64,
}

enum Job {
    /// Address, title and when it happened.
    Visit(String, String, i64),
    SetTitle(String, String),
    History {
        query: String,
        before: Option<i64>,
        limit: usize,
        reply: mpsc::Sender<Vec<HistoryItem>>,
    },
    DeleteVisit(i64),
    ClearHistory(Option<i64>),
    Bookmarks(mpsc::Sender<Vec<Bookmark>>),
    BookmarkById {
        id: i64,
        reply: mpsc::Sender<Option<Bookmark>>,
    },
    BookmarksWithIcons(mpsc::Sender<(Vec<Bookmark>, HashMap<String, String>)>),
    SetBookmarkIcon {
        page_url: String,
        icon: String,
        reply: mpsc::Sender<bool>,
    },
    SaveBookmark {
        id: Option<i64>,
        parent: Option<i64>,
        title: String,
        url: Option<String>,
        reply: mpsc::Sender<Option<i64>>,
    },
    MoveBookmark {
        id: i64,
        parent: Option<i64>,
        index: usize,
        reply: mpsc::Sender<bool>,
    },
    DeleteBookmark(i64),
    Bookmarked {
        url: String,
        reply: mpsc::Sender<Option<i64>>,
    },
    Flush(mpsc::Sender<()>),
    Import {
        path: PathBuf,
        reply: mpsc::Sender<Result<usize>>,
    },
    Suggest {
        text: String,
        limit: usize,
        reply: mpsc::Sender<Vec<Suggestion>>,
    },
    SuggestBookmarks {
        text: String,
        limit: usize,
        reply: mpsc::Sender<Vec<Suggestion>>,
    },
    AddDownload {
        name: String,
        url: String,
        path: String,
        at: i64,
        reply: mpsc::Sender<i64>,
    },
    FinishDownload {
        id: i64,
        state: String,
        received: i64,
        total: Option<i64>,
    },
    Downloads {
        limit: usize,
        reply: mpsc::Sender<Vec<DownloadItem>>,
    },
    DownloadPath {
        id: i64,
        reply: mpsc::Sender<Option<String>>,
    },
    RemoveDownload(i64),
    ClearFinished,
}

/// Jobs run in order on one thread. Dropping the store finishes the queued
/// jobs first. If the file cannot be opened, the thread logs once and every
/// call answers empty.
pub struct LibraryStore {
    tx: Option<mpsc::Sender<Job>>,
    handle: Option<JoinHandle<()>>,
    downloads_version: AtomicU64,
}

/// The one store of the app. It is never dropped: `flush` before quitting.
pub fn shared() -> &'static LibraryStore {
    static STORE: std::sync::OnceLock<LibraryStore> = std::sync::OnceLock::new();
    STORE.get_or_init(|| {
        let dir = dirs::data_dir().unwrap_or_else(std::env::temp_dir);
        LibraryStore::spawn(dir.join("lume").join("library.db"))
    })
}

impl LibraryStore {
    pub fn spawn(path: PathBuf) -> Self {
        let (tx, rx) = mpsc::channel();
        let handle = std::thread::Builder::new()
            .name("lume-library".into())
            .spawn(move || {
                let conn = match open_or_recover(&path) {
                    Ok(conn) => conn,
                    Err(e) => {
                        tracing::error!("library: cannot open {path:?}: {e}");
                        return;
                    }
                };
                let mut last_purge = now_ms();
                if let Err(e) = purge_history(&conn, last_purge) {
                    tracing::error!("library: purge: {e}");
                }
                for job in rx {
                    let now = now_ms();
                    if now - last_purge >= DAY_MS {
                        if let Err(e) = purge_history(&conn, now) {
                            tracing::error!("library: purge: {e}");
                        }
                        last_purge = now;
                    }
                    if let Err(e) = run(&conn, job) {
                        tracing::error!("library: {e}");
                    }
                }
            })
            .expect("spawn library thread");
        Self {
            tx: Some(tx),
            handle: Some(handle),
            downloads_version: AtomicU64::new(0),
        }
    }

    pub fn downloads_version(&self) -> u64 {
        self.downloads_version.load(Ordering::Relaxed)
    }

    fn send(&self, job: Job) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(job);
        }
    }

    fn ask<T>(&self, make: impl FnOnce(mpsc::Sender<T>) -> Job, default: T) -> T {
        let (reply, rx) = mpsc::channel();
        self.send(make(reply));
        rx.recv().unwrap_or(default)
    }

    /// Wait until everything asked so far is in the file.
    pub fn flush(&self) {
        self.ask(Job::Flush, ());
    }

    pub fn visit(&self, url: &str, title: &str) {
        self.send(Job::Visit(url.into(), title.into(), now_ms()));
    }

    pub fn set_title(&self, url: &str, title: &str) {
        self.send(Job::SetTitle(url.into(), title.into()));
    }

    pub fn history(&self, query: &str, before: Option<i64>, limit: usize) -> Vec<HistoryItem> {
        self.ask(
            |reply| Job::History {
                query: query.into(),
                before,
                limit,
                reply,
            },
            Vec::new(),
        )
    }

    pub fn delete_visit(&self, id: i64) {
        self.send(Job::DeleteVisit(id));
    }

    pub fn clear_history(&self, since: Option<i64>) {
        self.send(Job::ClearHistory(since));
    }

    pub fn bookmarks(&self) -> Vec<Bookmark> {
        self.ask(Job::Bookmarks, Vec::new())
    }

    pub fn bookmark(&self, id: i64) -> Option<Bookmark> {
        self.ask(|reply| Job::BookmarkById { id, reply }, None)
    }

    pub fn bookmarks_with_icons(&self) -> (Vec<Bookmark>, HashMap<String, String>) {
        self.ask(Job::BookmarksWithIcons, (Vec::new(), HashMap::new()))
    }

    /// Store `icon` for `page_url`'s host when a bookmark with that host exists.
    /// Returns true when the stored icon was inserted or updated.
    pub fn set_bookmark_icon(&self, page_url: &str, icon: &str) -> bool {
        self.ask(
            |reply| Job::SetBookmarkIcon {
                page_url: page_url.into(),
                icon: icon.into(),
                reply,
            },
            false,
        )
    }

    pub fn save_bookmark(
        &self,
        id: Option<i64>,
        parent: Option<i64>,
        title: &str,
        url: Option<&str>,
    ) -> Option<i64> {
        self.ask(
            |reply| Job::SaveBookmark {
                id,
                parent,
                title: title.into(),
                url: url.map(Into::into),
                reply,
            },
            None,
        )
    }

    pub fn move_bookmark(&self, id: i64, parent: Option<i64>, index: usize) -> bool {
        self.ask(
            |reply| Job::MoveBookmark {
                id,
                parent,
                index,
                reply,
            },
            false,
        )
    }

    pub fn delete_bookmark(&self, id: i64) {
        self.send(Job::DeleteBookmark(id));
    }

    pub fn bookmarked(&self, url: &str) -> Option<i64> {
        self.ask(
            |reply| Job::Bookmarked {
                url: url.into(),
                reply,
            },
            None,
        )
    }

    pub fn import_chromium(&self, path: &Path) -> Result<usize> {
        let path = path.to_path_buf();
        let mut out = Err(anyhow!("library store unavailable"));
        let (reply, rx) = mpsc::channel();
        self.send(Job::Import { path, reply });
        if let Ok(result) = rx.recv() {
            out = result;
        }
        out
    }

    pub fn suggest(&self, text: &str, limit: usize) -> Vec<Suggestion> {
        self.ask(
            |reply| Job::Suggest {
                text: text.into(),
                limit,
                reply,
            },
            Vec::new(),
        )
    }

    pub fn suggest_bookmarks(&self, text: &str, limit: usize) -> Vec<Suggestion> {
        self.ask(
            |reply| Job::SuggestBookmarks {
                text: text.into(),
                limit,
                reply,
            },
            Vec::new(),
        )
    }

    pub fn add_download(&self, name: &str, url: &str, path: &str, at: i64) -> i64 {
        let id = self.ask(
            |reply| Job::AddDownload {
                name: name.into(),
                url: url.into(),
                path: path.into(),
                at,
                reply,
            },
            0,
        );
        if id > 0 {
            self.downloads_version.fetch_add(1, Ordering::Relaxed);
        }
        id
    }

    pub fn finish_download(&self, id: i64, state: &str, received: i64, total: Option<i64>) {
        self.downloads_version.fetch_add(1, Ordering::Relaxed);
        self.send(Job::FinishDownload {
            id,
            state: state.into(),
            received,
            total,
        });
    }

    pub fn downloads(&self, limit: usize) -> Vec<DownloadItem> {
        self.ask(|reply| Job::Downloads { limit, reply }, Vec::new())
    }

    /// Path kept for a download row; never shown to the page.
    pub fn download_path(&self, id: i64) -> Option<String> {
        self.ask(|reply| Job::DownloadPath { id, reply }, None)
    }

    pub fn remove_download(&self, id: i64) {
        self.downloads_version.fetch_add(1, Ordering::Relaxed);
        self.send(Job::RemoveDownload(id));
    }

    pub fn clear_finished_downloads(&self) {
        self.downloads_version.fetch_add(1, Ordering::Relaxed);
        self.send(Job::ClearFinished);
    }
}

impl Drop for LibraryStore {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn is_corrupt_sqlite_error(err: &anyhow::Error) -> bool {
    err.downcast_ref::<rusqlite::Error>().is_some_and(|e| {
        matches!(
            e.sqlite_error_code(),
            Some(rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase)
        )
    })
}

fn path_absent(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_err()
}

/// Move a corrupt database and its `-wal`/`-shm` sidecars to an unused
/// `.corrupt` name without deleting anything or overwriting earlier backups.
fn quarantine_corrupt_db(path: &Path) -> std::io::Result<PathBuf> {
    let mut backup = None;
    for n in 0u64..10_000 {
        let candidate = if n == 0 {
            append_suffix(path, ".corrupt")
        } else {
            append_suffix(path, &format!(".corrupt.{n}"))
        };
        if path_absent(&candidate)
            && path_absent(&append_suffix(&candidate, "-wal"))
            && path_absent(&append_suffix(&candidate, "-shm"))
        {
            backup = Some(candidate);
            break;
        }
    }
    let backup = backup
        .unwrap_or_else(|| append_suffix(path, &format!(".corrupt.{}", uuid::Uuid::new_v4())));
    for suffix in ["", "-wal", "-shm"] {
        let src = if suffix.is_empty() {
            path.to_path_buf()
        } else {
            append_suffix(path, suffix)
        };
        let dst = if suffix.is_empty() {
            backup.clone()
        } else {
            append_suffix(&backup, suffix)
        };
        match std::fs::rename(&src, &dst) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(backup)
}

/// Probe an existing database read-only first so SQLite never checkpoints or
/// unlinks a corrupt database's `-wal`/`-shm` sidecars before we rename them.
fn probe_existing_db(path: &Path) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let conn = Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(()))?;
    Ok(())
}

fn open_or_recover(path: &Path) -> Result<Connection> {
    let attempt = probe_existing_db(path).and_then(|()| open(path));
    match attempt {
        Ok(conn) => Ok(conn),
        Err(err) if is_corrupt_sqlite_error(&err) => {
            let backup = quarantine_corrupt_db(path)?;
            tracing::warn!(
                "library: corrupt database moved to {backup:?}; creating fresh database ({err})"
            );
            open(path)
        }
        Err(err) => Err(err),
    }
}

fn open(path: &Path) -> Result<Connection> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let conn = Connection::open(path)?;
    conn.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))?;
    // Cleared history must leave the file, not only the list.
    conn.query_row("PRAGMA secure_delete=ON", [], |_| Ok(()))?;
    conn.execute_batch(SCHEMA_V1)?;
    conn.execute(
        "INSERT INTO history_fts(history_fts, rank) VALUES ('secure-delete', 1)",
        [],
    )?;
    conn.execute(
        "UPDATE downloads SET state = 'failed' WHERE state = 'running'",
        [],
    )?;
    Ok(conn)
}

fn run(conn: &Connection, job: Job) -> Result<()> {
    match job {
        Job::Visit(url, title, at) => visit_at(conn, &url, &title, at)?,
        Job::SetTitle(url, title) => set_title(conn, &url, &title)?,
        Job::History {
            query,
            before,
            limit,
            reply,
        } => {
            let _ = reply.send(history(conn, &query, before, limit)?);
        }
        Job::DeleteVisit(id) => {
            conn.execute("DELETE FROM history WHERE id = ?1", [id])?;
        }
        Job::ClearHistory(since) => {
            conn.execute("DELETE FROM history WHERE at >= ?1", [since.unwrap_or(0)])?;
            // The write-ahead log still holds the old pages.
            conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        }
        Job::Bookmarks(reply) => {
            let _ = reply.send(bookmarks(conn)?);
        }
        Job::BookmarkById { id, reply } => {
            let _ = reply.send(bookmark_by_id(conn, id)?);
        }
        Job::BookmarksWithIcons(reply) => {
            let items = bookmarks(conn)?;
            let icons = bookmark_icons(conn)?;
            let _ = reply.send((items, icons));
        }
        Job::SetBookmarkIcon {
            page_url,
            icon,
            reply,
        } => {
            let changed = set_bookmark_icon(conn, &page_url, &icon)?;
            let _ = reply.send(changed);
        }
        Job::SaveBookmark {
            id,
            parent,
            title,
            url,
            reply,
        } => {
            let result = save_bookmark(conn, id, parent, &title, url.as_deref())?;
            let _ = reply.send(result);
        }
        Job::MoveBookmark {
            id,
            parent,
            index,
            reply,
        } => {
            let tx = conn.unchecked_transaction()?;
            let result = move_bookmark(&tx, id, parent, index)?;
            tx.commit()?;
            let _ = reply.send(result);
        }
        Job::DeleteBookmark(id) => delete_bookmark(conn, id)?,
        Job::Bookmarked { url, reply } => {
            let result = bookmarked(conn, &url)?;
            let _ = reply.send(result);
        }
        Job::Flush(reply) => {
            let _ = reply.send(());
        }
        Job::Import { path, reply } => {
            let result = import_chromium(conn, &path);
            let _ = reply.send(result);
        }
        Job::Suggest { text, limit, reply } => {
            let _ = reply.send(suggest(conn, &text, limit)?);
        }
        Job::SuggestBookmarks { text, limit, reply } => {
            let _ = reply.send(suggest_bookmarks(conn, &text, limit)?);
        }
        Job::AddDownload {
            name,
            url,
            path,
            at,
            reply,
        } => {
            conn.execute(
                "INSERT INTO downloads (name, url, path, state, received, total, at) \
                 VALUES (?1, ?2, ?3, 'running', 0, NULL, ?4)",
                params![name, url, path, at],
            )?;
            let _ = reply.send(conn.last_insert_rowid());
        }
        Job::FinishDownload {
            id,
            state,
            received,
            total,
        } => {
            conn.execute(
                "UPDATE downloads SET state = ?2, received = ?3, total = ?4 WHERE id = ?1",
                params![id, state, received, total],
            )?;
        }
        Job::Downloads { limit, reply } => {
            let _ = reply.send(downloads(conn, limit)?);
        }
        Job::DownloadPath { id, reply } => {
            let path = conn
                .query_row("SELECT path FROM downloads WHERE id = ?1", [id], |r| {
                    r.get(0)
                })
                .optional()?;
            let _ = reply.send(path);
        }
        Job::RemoveDownload(id) => {
            conn.execute("DELETE FROM downloads WHERE id = ?1", [id])?;
        }
        Job::ClearFinished => {
            conn.execute("DELETE FROM downloads WHERE state <> 'running'", [])?;
        }
    }
    Ok(())
}

fn fold_latin(c: char) -> char {
    match c {
        'á' | 'à' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => 'a',
        'é' | 'è' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => 'e',
        'í' | 'ì' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' => 'i',
        'ó' | 'ò' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => 'o',
        'ú' | 'ù' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => 'u',
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => 'c',
        'ñ' | 'ń' | 'ņ' | 'ň' => 'n',
        'ý' | 'ÿ' | 'ŷ' => 'y',
        'ś' | 'ŝ' | 'ş' | 'š' => 's',
        'ź' | 'ż' | 'ž' => 'z',
        other => other,
    }
}

/// Lower-case and strip Latin accents so search ignores both.
pub(super) fn fold_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if ('\u{0300}'..='\u{036f}').contains(&ch) {
            continue;
        }
        if ch == 'ß' || ch == 'ẞ' {
            out.push_str("ss");
            continue;
        }
        for lower in ch.to_lowercase() {
            out.push(fold_latin(lower));
        }
    }
    out
}

pub(super) fn fold_words(s: &str) -> String {
    let folded = fold_text(s);
    let mut words = Vec::new();
    let mut cur = String::new();
    for ch in folded.chars() {
        if ch.is_alphanumeric() {
            cur.push(ch);
        } else if !cur.is_empty() {
            words.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words.join(" ")
}

pub(super) fn url_key(url: &str) -> String {
    let folded = fold_text(url.trim());
    let rest = folded
        .strip_prefix("https://")
        .or_else(|| folded.strip_prefix("http://"))
        .unwrap_or(&folded);
    rest.strip_prefix("www.").unwrap_or(rest).to_string()
}

pub(super) fn fold_query(text: &str) -> String {
    url_key(text.trim())
}

fn is_http(url: &str) -> bool {
    Url::parse(url)
        .map(|u| matches!(u.scheme(), "http" | "https") && u.host().is_some())
        .unwrap_or(false)
}

/// Lower-case host for an http/https bookmark address.
pub fn bookmark_host(url: &str) -> Option<String> {
    let parsed = Url::parse(url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    parsed.host_str().map(str::to_ascii_lowercase)
}

/// Allowed bookmark icon values: http/https URL or `data:image/`, at most 64 KB.
pub fn valid_bookmark_icon(icon: &str) -> bool {
    if icon.is_empty()
        || icon.len() > MAX_BOOKMARK_ICON_BYTES
        || icon.chars().any(|c| c.is_control())
    {
        return false;
    }
    is_http(icon)
        || icon
            .as_bytes()
            .get(..11)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"data:image/"))
}

fn escape_like(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '!' | '%' | '_' => {
                out.push('!');
                out.push(ch);
            }
            other => out.push(other),
        }
    }
    out
}

fn prefix_upper(s: &str) -> String {
    let mut chars: Vec<char> = s.chars().collect();
    for i in (0..chars.len()).rev() {
        if let Some(next) = char::from_u32(chars[i] as u32 + 1) {
            chars[i] = next;
            chars.truncate(i + 1);
            return chars.into_iter().collect();
        }
    }
    format!("{s}\u{10ffff}")
}

// ---------- history ----------

fn purge_history(conn: &Connection, now: i64) -> Result<()> {
    conn.execute("DELETE FROM history WHERE at < ?1", [now - RETENTION_MS])?;
    Ok(())
}

fn visit_at(conn: &Connection, url: &str, title: &str, now: i64) -> Result<()> {
    if !is_http(url) {
        return Ok(());
    }
    let url_fold = fold_text(url);
    let url_key = url_key(url);
    let title_fold = fold_text(title);
    let title_words = fold_words(title);
    let recent: Option<(i64, i64)> = conn
        .query_row(
            "SELECT id, at FROM history WHERE url = ?1 ORDER BY at DESC, id DESC LIMIT 1",
            [url],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    if let Some((id, at)) = recent
        && now - at <= REVISIT_MS
    {
        conn.execute(
            "UPDATE history SET title = ?2, at = ?3, url_fold = ?4, url_key = ?5, \
             title_fold = ?6, title_words = ?7 WHERE id = ?1",
            params![id, title, now, url_fold, url_key, title_fold, title_words],
        )?;
        set_words(conn, id, &title_words)?;
        return Ok(());
    }
    conn.execute(
        "INSERT INTO history (url, title, at, url_fold, url_key, title_fold, title_words) \
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![url, title, now, url_fold, url_key, title_fold, title_words],
    )?;
    let id = conn.last_insert_rowid();
    set_words(conn, id, &title_words)?;
    Ok(())
}

fn set_words(conn: &Connection, id: i64, title_words: &str) -> Result<()> {
    let mut stmt =
        conn.prepare("INSERT OR IGNORE INTO history_words (history_id, word) VALUES (?1, ?2)")?;
    for word in title_words.split_whitespace() {
        stmt.execute(params![id, word])?;
    }
    Ok(())
}

fn set_title(conn: &Connection, url: &str, title: &str) -> Result<()> {
    let id: Option<i64> = conn
        .query_row(
            "SELECT id FROM history WHERE url = ?1 ORDER BY at DESC, id DESC LIMIT 1",
            [url],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(id) = id {
        let words = fold_words(title);
        conn.execute(
            "UPDATE history SET title = ?2, title_fold = ?3, title_words = ?4 WHERE id = ?1",
            params![id, title, fold_text(title), words],
        )?;
        set_words(conn, id, &words)?;
    }
    Ok(())
}

fn history(
    conn: &Connection,
    query: &str,
    before: Option<i64>,
    limit: usize,
) -> Result<Vec<HistoryItem>> {
    let mut sql = String::from("SELECT id, url, title, at FROM history WHERE 1 = 1");
    let words = query
        .split_whitespace()
        .map(fold_text)
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>();
    let mut args: Vec<Box<dyn rusqlite::ToSql>> = Vec::new();
    for word in &words {
        let pattern = format!("%{}%", escape_like(word));
        sql.push_str(" AND (title_fold LIKE ? ESCAPE '!' OR url_fold LIKE ? ESCAPE '!')");
        args.push(Box::new(pattern.clone()));
        args.push(Box::new(pattern));
    }
    if let Some(before) = before {
        sql.push_str(" AND at < ?");
        args.push(Box::new(before));
    }
    sql.push_str(" ORDER BY at DESC, id DESC LIMIT ?");
    args.push(Box::new(limit as i64));
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(
        rusqlite::params_from_iter(args.iter().map(|a| a.as_ref())),
        |r| {
            Ok(HistoryItem {
                id: r.get(0)?,
                url: r.get(1)?,
                title: r.get(2)?,
                at: r.get(3)?,
            })
        },
    )?;
    Ok(rows.filter_map(Result::ok).collect())
}

// ---------- bookmarks ----------

fn next_position(conn: &Connection, parent: Option<i64>) -> Result<i64> {
    let pos: i64 = conn.query_row(
        "SELECT COALESCE(MAX(position) + 1, 0) FROM bookmarks WHERE parent IS ?1",
        [parent],
        |r| r.get(0),
    )?;
    Ok(pos)
}

fn parent_exists_as_folder(conn: &Connection, parent: i64) -> Result<bool> {
    let row: Option<Option<String>> = conn
        .query_row("SELECT url FROM bookmarks WHERE id = ?1", [parent], |r| {
            r.get(0)
        })
        .optional()?;
    Ok(matches!(row, Some(None)))
}

fn parent_has(conn: &Connection, id: i64, of: Option<i64>) -> Result<bool> {
    let mut cur = of;
    for _ in 0..100_000 {
        let Some(parent) = cur else {
            return Ok(false);
        };
        if parent == id {
            return Ok(true);
        }
        cur = conn
            .query_row(
                "SELECT parent FROM bookmarks WHERE id = ?1",
                [parent],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
    }
    Ok(true)
}

fn save_bookmark(
    conn: &Connection,
    id: Option<i64>,
    parent: Option<i64>,
    title: &str,
    url: Option<&str>,
) -> Result<Option<i64>> {
    let url = match url {
        Some(u) if is_http(u) => Some(u.to_string()),
        Some(_) => return Ok(None),
        None => None,
    };
    if let Some(parent_id) = parent
        && !parent_exists_as_folder(conn, parent_id)?
    {
        return Ok(None);
    }
    let url_key = url.as_deref().map(url_key).unwrap_or_default();
    let title_fold = fold_text(title);
    let title_words = fold_words(title);
    match id {
        Some(id) => {
            let old: Option<(Option<i64>, Option<String>)> = conn
                .query_row(
                    "SELECT parent, url FROM bookmarks WHERE id = ?1",
                    [id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((old_parent, old_url)) = old else {
                return Ok(None);
            };
            if parent != old_parent && parent_has(conn, id, parent)? {
                return Ok(None);
            }
            if old_url.is_none() && url.is_some() {
                let children: i64 = conn.query_row(
                    "SELECT COUNT(*) FROM bookmarks WHERE parent = ?1",
                    [id],
                    |r| r.get(0),
                )?;
                if children > 0 {
                    return Ok(None);
                }
            }
            let position = if parent == old_parent {
                conn.query_row("SELECT position FROM bookmarks WHERE id = ?1", [id], |r| {
                    r.get(0)
                })?
            } else {
                next_position(conn, parent)?
            };
            conn.execute(
                "UPDATE bookmarks SET parent = ?2, title = ?3, url = ?4, position = ?5, \
                 url_key = ?6, title_fold = ?7, title_words = ?8 WHERE id = ?1",
                params![
                    id,
                    parent,
                    title,
                    url,
                    position,
                    url_key,
                    title_fold,
                    title_words
                ],
            )?;
            if old_url != url {
                prune_unused_bookmark_icons(conn)?;
            }
            Ok(Some(id))
        }
        None => {
            let position = next_position(conn, parent)?;
            conn.execute(
                "INSERT INTO bookmarks (parent, title, url, position, url_key, title_fold, title_words) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    parent,
                    title,
                    url,
                    position,
                    url_key,
                    title_fold,
                    title_words
                ],
            )?;
            Ok(Some(conn.last_insert_rowid()))
        }
    }
}

fn bookmarks(conn: &Connection) -> Result<Vec<Bookmark>> {
    let mut stmt =
        conn.prepare("SELECT id, parent, title, url FROM bookmarks ORDER BY position, id")?;
    let rows = stmt
        .query_map([], |r| {
            Ok(Bookmark {
                id: r.get(0)?,
                parent: r.get(1)?,
                title: r.get(2)?,
                url: r.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut children: HashMap<Option<i64>, Vec<Bookmark>> = HashMap::new();
    for row in rows {
        children.entry(row.parent).or_default().push(row);
    }
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    fn walk(
        parent: Option<i64>,
        children: &HashMap<Option<i64>, Vec<Bookmark>>,
        out: &mut Vec<Bookmark>,
        seen: &mut HashSet<i64>,
    ) {
        let Some(list) = children.get(&parent) else {
            return;
        };
        for item in list {
            if !seen.insert(item.id) {
                continue;
            }
            let id = item.id;
            out.push(item.clone());
            walk(Some(id), children, out, seen);
        }
    }
    walk(None, &children, &mut out, &mut seen);
    // Broken cycles or orphans still show up instead of disappearing.
    let mut rest = children.into_values().flatten().collect::<Vec<_>>();
    rest.sort_by_key(|b| b.id);
    for item in rest {
        if seen.insert(item.id) {
            out.push(item);
        }
    }
    Ok(out)
}

fn sibling_ids(conn: &Connection, parent: Option<i64>, skip: Option<i64>) -> Result<Vec<i64>> {
    let mut stmt =
        conn.prepare("SELECT id FROM bookmarks WHERE parent IS ?1 ORDER BY position, id")?;
    let ids = stmt
        .query_map([parent], |r| r.get::<_, i64>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(ids.into_iter().filter(|id| Some(*id) != skip).collect())
}

fn renumber(conn: &Connection, ids: &[i64]) -> Result<()> {
    for (pos, id) in ids.iter().enumerate() {
        conn.execute(
            "UPDATE bookmarks SET position = ?2 WHERE id = ?1",
            params![id, pos as i64],
        )?;
    }
    Ok(())
}

fn move_bookmark(conn: &Connection, id: i64, parent: Option<i64>, index: usize) -> Result<bool> {
    let old_parent: Option<Option<i64>> = conn
        .query_row("SELECT parent FROM bookmarks WHERE id = ?1", [id], |r| {
            r.get(0)
        })
        .optional()?;
    let Some(old_parent) = old_parent else {
        return Ok(false);
    };
    if let Some(parent_id) = parent {
        if !parent_exists_as_folder(conn, parent_id)? {
            return Ok(false);
        }
        if parent_id == id || parent_has(conn, id, Some(parent_id))? {
            return Ok(false);
        }
    }
    if old_parent == parent {
        let mut ids = sibling_ids(conn, parent, Some(id))?;
        let at = index.min(ids.len());
        ids.insert(at, id);
        renumber(conn, &ids)?;
    } else {
        let old_ids = sibling_ids(conn, old_parent, Some(id))?;
        renumber(conn, &old_ids)?;
        let mut new_ids = sibling_ids(conn, parent, Some(id))?;
        let at = index.min(new_ids.len());
        new_ids.insert(at, id);
        renumber(conn, &new_ids)?;
        conn.execute(
            "UPDATE bookmarks SET parent = ?2 WHERE id = ?1",
            params![id, parent],
        )?;
    }
    Ok(true)
}

fn delete_bookmark(conn: &Connection, id: i64) -> Result<()> {
    let parent: Option<Option<i64>> = conn
        .query_row("SELECT parent FROM bookmarks WHERE id = ?1", [id], |r| {
            r.get(0)
        })
        .optional()?;
    let Some(parent) = parent else {
        return Ok(());
    };
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "WITH RECURSIVE sub(id) AS ( \
             SELECT id FROM bookmarks WHERE id = ?1 \
             UNION \
             SELECT b.id FROM bookmarks b JOIN sub s ON b.parent = s.id \
         ) DELETE FROM bookmarks WHERE id IN (SELECT id FROM sub)",
        [id],
    )?;
    let ids = sibling_ids(&tx, parent, None)?;
    renumber(&tx, &ids)?;
    prune_unused_bookmark_icons(&tx)?;
    tx.commit()?;
    Ok(())
}

fn bookmark_by_id(conn: &Connection, id: i64) -> Result<Option<Bookmark>> {
    let row = conn
        .query_row(
            "SELECT id, parent, title, url FROM bookmarks WHERE id = ?1",
            [id],
            |r| {
                Ok(Bookmark {
                    id: r.get(0)?,
                    parent: r.get(1)?,
                    title: r.get(2)?,
                    url: r.get(3)?,
                })
            },
        )
        .optional()?;
    Ok(row)
}

fn bookmark_icons(conn: &Connection) -> Result<HashMap<String, String>> {
    let mut stmt = conn.prepare("SELECT host, icon FROM bookmark_icons")?;
    let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    let mut map = HashMap::new();
    for row in rows {
        let (host, icon) = row?;
        map.insert(host, icon);
    }
    Ok(map)
}

fn has_bookmark_for_host(conn: &Connection, host: &str) -> Result<bool> {
    let mut stmt = conn.prepare("SELECT url FROM bookmarks WHERE url IS NOT NULL")?;
    let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
    for row in rows {
        if bookmark_host(&row?).as_deref() == Some(host) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn set_bookmark_icon(conn: &Connection, page_url: &str, icon: &str) -> Result<bool> {
    if !valid_bookmark_icon(icon) {
        return Ok(false);
    }
    let Some(host) = bookmark_host(page_url) else {
        return Ok(false);
    };
    if !has_bookmark_for_host(conn, &host)? {
        return Ok(false);
    }
    let current: Option<String> = conn
        .query_row(
            "SELECT icon FROM bookmark_icons WHERE host = ?1",
            [&host],
            |r| r.get(0),
        )
        .optional()?;
    if current.as_deref() == Some(icon) {
        return Ok(false);
    }
    conn.execute(
        "INSERT INTO bookmark_icons (host, icon) VALUES (?1, ?2) \
         ON CONFLICT(host) DO UPDATE SET icon = excluded.icon",
        params![host, icon],
    )?;
    Ok(true)
}

fn prune_unused_bookmark_icons(conn: &Connection) -> Result<()> {
    let mut active = HashSet::new();
    {
        let mut stmt = conn.prepare("SELECT url FROM bookmarks WHERE url IS NOT NULL")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        for row in rows {
            if let Some(host) = bookmark_host(&row?) {
                active.insert(host);
            }
        }
    }
    let stored: Vec<String> = {
        let mut stmt = conn.prepare("SELECT host FROM bookmark_icons")?;
        stmt.query_map([], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    for host in stored {
        if !active.contains(&host) {
            conn.execute("DELETE FROM bookmark_icons WHERE host = ?1", [host])?;
        }
    }
    Ok(())
}

fn bookmarked(conn: &Connection, url: &str) -> Result<Option<i64>> {
    let id = conn
        .query_row(
            "SELECT id FROM bookmarks WHERE url = ?1 ORDER BY id LIMIT 1",
            [url],
            |r| r.get(0),
        )
        .optional()?;
    Ok(id)
}

// ---------- Chromium import ----------

fn find_child_folder(conn: &Connection, parent: i64, title: &str) -> Result<Option<i64>> {
    let id = conn
        .query_row(
            "SELECT id FROM bookmarks WHERE parent = ?1 AND url IS NULL AND title = ?2 \
             ORDER BY position, id LIMIT 1",
            params![parent, title],
            |r| r.get(0),
        )
        .optional()?;
    Ok(id)
}

fn import_node(
    conn: &Connection,
    node: &serde_json::Value,
    parent: i64,
    depth: usize,
    urls: &mut HashSet<String>,
    added: &mut usize,
) -> Result<()> {
    if depth > MAX_IMPORT_DEPTH {
        return Ok(());
    }
    let kind = node.get("type").and_then(|v| v.as_str()).unwrap_or("");
    match kind {
        "url" => {
            let Some(url) = node.get("url").and_then(|v| v.as_str()) else {
                return Ok(());
            };
            if !is_http(url) || !urls.insert(url.to_string()) {
                return Ok(());
            }
            let title = node.get("name").and_then(|v| v.as_str()).unwrap_or("");
            let position = next_position(conn, Some(parent))?;
            conn.execute(
                "INSERT INTO bookmarks (parent, title, url, position, url_key, title_fold, title_words) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    parent,
                    title,
                    url,
                    position,
                    url_key(url),
                    fold_text(title),
                    fold_words(title)
                ],
            )?;
            *added += 1;
        }
        "folder" => {
            let title = node
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("Folder");
            let folder = match find_child_folder(conn, parent, title)? {
                Some(id) => id,
                None => {
                    let position = next_position(conn, Some(parent))?;
                    conn.execute(
                        "INSERT INTO bookmarks (parent, title, url, position) \
                         VALUES (?1, ?2, NULL, ?3)",
                        params![parent, title, position],
                    )?;
                    conn.last_insert_rowid()
                }
            };
            if depth == MAX_IMPORT_DEPTH {
                return Ok(());
            }
            if let Some(children) = node.get("children").and_then(|v| v.as_array()) {
                for child in children {
                    import_node(conn, child, folder, depth + 1, urls, added)?;
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn import_chromium(conn: &Connection, path: &Path) -> Result<usize> {
    let text = std::fs::read_to_string(path)?;
    let value: serde_json::Value = serde_json::from_str(&text)?;
    let Some(roots) = value.get("roots").and_then(|v| v.as_object()) else {
        return Ok(0);
    };
    let mut root_nodes = Vec::new();
    for key in ["bookmark_bar", "other", "synced"] {
        if let Some(node) = roots.get(key).filter(|v| !v.is_null()) {
            root_nodes.push(node);
        }
    }
    if root_nodes.is_empty() {
        return Ok(0);
    }
    let tx = conn.unchecked_transaction()?;
    let existing_comet: Option<i64> = tx
        .query_row(
            "SELECT id FROM bookmarks WHERE parent IS NULL AND url IS NULL AND title = 'Comet' \
             ORDER BY position, id LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    let mut urls = HashSet::new();
    let comet = match existing_comet {
        Some(id) => {
            let mut stmt = tx.prepare(
                "WITH RECURSIVE sub(id) AS ( \
                     SELECT ?1 \
                     UNION \
                     SELECT b.id FROM bookmarks b JOIN sub s ON b.parent = s.id \
                 ) SELECT url FROM bookmarks WHERE url IS NOT NULL AND id IN (SELECT id FROM sub)",
            )?;
            let rows = stmt.query_map([id], |r| r.get::<_, String>(0))?;
            for url in rows {
                urls.insert(url?);
            }
            id
        }
        None => {
            let position = next_position(&tx, None)?;
            tx.execute(
                "INSERT INTO bookmarks (parent, title, url, position) \
                 VALUES (NULL, 'Comet', NULL, ?1)",
                [position],
            )?;
            tx.last_insert_rowid()
        }
    };
    let mut added = 0;
    for node in root_nodes {
        import_node(&tx, node, comet, 1, &mut urls, &mut added)?;
    }
    tx.commit()?;
    Ok(added)
}

// ---------- suggestions ----------

fn quoted_fts(term: &str) -> String {
    format!("\"{}\"", term.replace('"', "\"\""))
}

/// Pick the trigram with the fewest rows so a common trigram in the query
/// does not make the search scan half the table.
fn rare_trigram(conn: &Connection, q: &str) -> Option<String> {
    let chars = q.chars().collect::<Vec<_>>();
    if chars.len() < 3 {
        return None;
    }
    let mut stmt = conn
        .prepare("SELECT doc FROM history_vocab WHERE term = ?1")
        .ok()?;
    let mut best: Option<(String, i64)> = None;
    let mut seen = HashSet::new();
    for window in chars.windows(3) {
        let term = window.iter().collect::<String>();
        if !seen.insert(term.clone()) {
            continue;
        }
        let doc: Option<i64> = stmt.query_row([&term], |r| r.get(0)).optional().ok()?;
        let Some(doc) = doc else {
            // This trigram is not in any row, so the full text cannot match.
            return None;
        };
        if best.as_ref().is_none_or(|(_, d)| doc < *d) {
            best = Some((term, doc));
        }
    }
    best.map(|(term, _)| term)
}

fn group_rank(
    conn: &Connection,
    sql: &str,
    args: &[&dyn rusqlite::ToSql],
    limit: usize,
    out: &mut Vec<Suggestion>,
    seen: &mut HashSet<String>,
) -> Result<()> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map(args, map_suggestion)?;
    for row in rows {
        if out.len() >= limit {
            break;
        }
        let item = row?;
        if seen.insert(item.url.clone()) {
            out.push(item);
        }
    }
    Ok(())
}

fn suggest(conn: &Connection, text: &str, limit: usize) -> Result<Vec<Suggestion>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let q = fold_query(text);
    let esc = escape_like(&q);
    let any = format!("%{esc}%");
    let hi = prefix_upper(&q);
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    // Group 0: address or host starts with the text.
    let group0 = "SELECT h.url, h.title, \
         EXISTS(SELECT 1 FROM bookmarks b WHERE b.url = h.url) AS bm, \
         MAX(h.at) AS recent, COUNT(*) AS visits \
         FROM history h WHERE h.url_key >= ?1 AND h.url_key < ?2 \
         GROUP BY h.url ORDER BY bm DESC, visits DESC, recent DESC LIMIT ?3";
    group_rank(
        conn,
        group0,
        &[&q, &hi, &(limit as i64)],
        limit,
        &mut out,
        &mut seen,
    )?;
    if out.len() >= limit || q.is_empty() {
        return Ok(out);
    }

    // Group 1: a word in the title starts with the text.
    let want = limit + seen.len();
    let group1 = "SELECT h.url, h.title, \
         EXISTS(SELECT 1 FROM bookmarks b WHERE b.url = h.url) AS bm, \
         MAX(h.at) AS recent, COUNT(*) AS visits \
         FROM history h \
         WHERE h.id IN (SELECT history_id FROM history_words WHERE word >= ?1 AND word < ?2) \
         GROUP BY h.url ORDER BY bm DESC, visits DESC, recent DESC LIMIT ?3";
    group_rank(
        conn,
        group1,
        &[&q, &hi, &(want as i64)],
        limit,
        &mut out,
        &mut seen,
    )?;
    if out.len() >= limit {
        return Ok(out);
    }

    // Group 2: the text appears anywhere.
    let want = limit + seen.len();
    let group2_tail = "SELECT h.url, h.title, \
         EXISTS(SELECT 1 FROM bookmarks b WHERE b.url = h.url) AS bm, \
         MAX(h.at) AS recent, COUNT(*) AS visits \
         FROM history h WHERE ";
    let order = " GROUP BY h.url ORDER BY bm DESC, visits DESC, recent DESC LIMIT ?";
    if q.chars().count() >= 3 {
        let Some(term) = rare_trigram(conn, &q) else {
            return Ok(out);
        };
        let fts_term = quoted_fts(&term);
        let sql = format!(
            "{group2_tail} h.id IN (SELECT rowid FROM history_fts WHERE history_fts MATCH ?1) \
             AND (h.url_key LIKE ?2 ESCAPE '!' OR h.title_fold LIKE ?2 ESCAPE '!'){order}"
        );
        let result = group_rank(
            conn,
            &sql,
            &[&fts_term, &any, &(want as i64)],
            limit,
            &mut out,
            &mut seen,
        );
        if result.is_err() {
            let sql = format!(
                "{group2_tail} (h.url_key LIKE ?1 ESCAPE '!' OR h.title_fold LIKE ?1 ESCAPE '!'){order}"
            );
            group_rank(
                conn,
                &sql,
                &[&any, &(want as i64)],
                limit,
                &mut out,
                &mut seen,
            )?;
        }
    } else {
        let sql = format!(
            "{group2_tail} (h.url_key LIKE ?1 ESCAPE '!' OR h.title_fold LIKE ?1 ESCAPE '!'){order}"
        );
        group_rank(
            conn,
            &sql,
            &[&any, &(want as i64)],
            limit,
            &mut out,
            &mut seen,
        )?;
    }
    Ok(out)
}

fn map_suggestion(r: &rusqlite::Row<'_>) -> rusqlite::Result<Suggestion> {
    Ok(Suggestion {
        url: r.get(0)?,
        title: r.get(1)?,
        bookmarked: r.get::<_, i64>(2)? != 0,
    })
}

fn suggest_bookmarks(conn: &Connection, text: &str, limit: usize) -> Result<Vec<Suggestion>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let q = fold_query(text);
    let esc = escape_like(&q);
    let word = format!("% {esc}%");
    let any = format!("%{esc}%");
    let hi = prefix_upper(&q);
    let mut stmt = conn.prepare(
        "SELECT url, title FROM bookmarks \
         WHERE url IS NOT NULL \
           AND (url_key LIKE ? ESCAPE '!' OR title_fold LIKE ? ESCAPE '!' OR title_words LIKE ? ESCAPE '!') \
         ORDER BY CASE WHEN url_key >= ? AND url_key < ? THEN 0 \
                       WHEN (' ' || title_words || ' ') LIKE ? ESCAPE '!' THEN 1 \
                       ELSE 2 END, \
                  id \
         LIMIT ?",
    )?;
    let rows = stmt.query_map(
        rusqlite::params![any, any, any, q, hi, word, limit as i64],
        |r| {
            Ok(Suggestion {
                url: r.get(0)?,
                title: r.get(1)?,
                bookmarked: true,
            })
        },
    )?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

// ---------- downloads ----------

fn downloads(conn: &Connection, limit: usize) -> Result<Vec<DownloadItem>> {
    let mut stmt = conn.prepare(
        "SELECT id, name, url, path, state, received, total, at FROM downloads \
         ORDER BY at DESC, id DESC LIMIT ?1",
    )?;
    let rows = stmt.query_map([limit as i64], |r| {
        Ok(DownloadItem {
            id: r.get(0)?,
            name: r.get(1)?,
            url: r.get(2)?,
            path: r.get(3)?,
            state: r.get(4)?,
            received: r.get(5)?,
            total: r.get(6)?,
            at: r.get(7)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

// Keep Duration available for the ignored benchmark's timing.
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn temp_path(name: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "lume-library-{}-{}-{}",
            name,
            std::process::id(),
            TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("library.db");
        (dir, path)
    }

    fn store(name: &str) -> (LibraryStore, PathBuf, PathBuf) {
        let (dir, path) = temp_path(name);
        let lib = LibraryStore::spawn(path.clone());
        (lib, dir, path)
    }

    #[test]
    fn cleared_history_leaves_no_trace_in_the_files() {
        let (lib, dir, path) = store("clear-trace");
        for i in 0..50 {
            lib.visit(
                &format!("https://segredozinho.example/{i}"),
                "Segredozinho visitado",
            );
        }
        assert_eq!(lib.history("segredozinho", None, 100).len(), 50);
        lib.clear_history(None);
        assert!(lib.history("", None, 100).is_empty());
        for file in [path.clone(), path.with_extension("db-wal")] {
            let text =
                String::from_utf8_lossy(&std::fs::read(&file).unwrap_or_default()).to_lowercase();
            assert!(!text.contains("segredozinho"), "{file:?}");
        }
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn visit_reuses_within_30_minutes_and_keeps_http_only() {
        let base = now_ms();
        let (dir, path) = temp_path("visit");
        let conn = open(&path).unwrap();
        visit_at(&conn, "https://example.com/a", "First", base - 62 * 60_000).unwrap();
        visit_at(&conn, "https://example.com/a", "Second", base - 2 * 60_000).unwrap();
        visit_at(&conn, "https://example.com/a", "Third", base + 10 * 60_000).unwrap();
        visit_at(&conn, "file:///tmp/x", "File", base).unwrap();
        visit_at(&conn, "javascript:void(0)", "JS", base).unwrap();
        visit_at(&conn, "http://ok.com/", "OK", base).unwrap();
        let rows = history(&conn, "", None, 10).unwrap();
        assert_eq!(rows.len(), 3);
        let example = rows
            .iter()
            .filter(|r| r.url == "https://example.com/a")
            .collect::<Vec<_>>();
        assert_eq!(example.len(), 2);
        assert_eq!(example[0].title, "Third");
        assert_eq!(example[0].at, base + 10 * 60_000);
        assert!(rows.iter().any(|r| r.url == "http://ok.com/"));
        assert!(!rows.iter().any(|r| r.url.starts_with("file:")));
        assert!(!rows.iter().any(|r| r.url.starts_with("javascript:")));
        drop(conn);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn visit_and_set_title_through_the_store() {
        let (lib, dir, _) = store("store-visit");
        lib.visit("https://example.com/a", "First title");
        lib.visit("https://example.com/a", "Second title");
        lib.visit("ftp://example.com/x", "skip");
        let rows = lib.history("", None, 10);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, "Second title");
        lib.set_title("https://example.com/a", "Better title");
        let rows = lib.history("", None, 10);
        assert_eq!(rows[0].title, "Better title");
        assert_eq!(rows[0].url, "https://example.com/a");
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn set_title_updates_the_newest_row() {
        let base = now_ms();
        let (dir, path) = temp_path("set-title");
        let conn = open(&path).unwrap();
        visit_at(&conn, "https://example.com/a", "Old", base - 120 * 60_000).unwrap();
        visit_at(&conn, "https://example.com/a", "New", base - 60 * 60_000).unwrap();
        set_title(&conn, "https://example.com/a", "Renamed").unwrap();
        let rows = history(&conn, "renamed", None, 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, "Renamed");
        let old = history(&conn, "old", None, 10).unwrap();
        assert_eq!(old.len(), 1);
        assert_eq!(old[0].title, "Old");
        drop(conn);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn history_matches_words_ignoring_case_and_accents_and_escapes_wildcards() {
        let base = now_ms();
        let (dir, path) = temp_path("history-search");
        let conn = open(&path).unwrap();
        visit_at(
            &conn,
            "https://example.com/coracao",
            "Coração do Mar",
            base - 3000,
        )
        .unwrap();
        visit_at(
            &conn,
            "https://youtube.com/watch",
            "100% Free_video",
            base - 2000,
        )
        .unwrap();
        visit_at(&conn, "https://other.com/", "Plain page", base - 1000).unwrap();
        let rows = history(&conn, "CORACAO", None, 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].url, "https://example.com/coracao");
        let rows = history(&conn, "mar coracao", None, 10).unwrap();
        assert_eq!(rows.len(), 1);
        let rows = history(&conn, "coração", None, 10).unwrap();
        assert_eq!(rows.len(), 1);
        let rows = history(&conn, "%", None, 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, "100% Free_video");
        let rows = history(&conn, "_", None, 10).unwrap();
        assert_eq!(rows.len(), 1);
        let rows = history(&conn, "100%", None, 10).unwrap();
        assert_eq!(rows.len(), 1);
        let rows = history(&conn, "free_", None, 10).unwrap();
        assert_eq!(rows.len(), 1);
        let rows = history(&conn, "", None, 10).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].title, "Plain page");
        let rows = history(&conn, "", Some(base - 1500), 10).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.at < base - 1500));
        let rows = history(&conn, "", None, 2).unwrap();
        assert_eq!(rows.len(), 2);
        drop(conn);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn delete_visit_clear_history_and_purge() {
        let base = now_ms();
        let (lib, dir, path) = store("purge");
        lib.visit("https://a.com/", "A");
        std::thread::sleep(Duration::from_millis(2));
        lib.visit("https://b.com/", "B");
        std::thread::sleep(Duration::from_millis(2));
        lib.visit("https://c.com/", "C");
        std::thread::sleep(Duration::from_millis(2));
        let rows = lib.history("", None, 10);
        assert_eq!(rows.len(), 3);
        let deleted = rows[1].id;
        lib.delete_visit(deleted);
        let rows = lib.history("", None, 10);
        assert_eq!(rows.len(), 2);
        assert!(!rows.iter().any(|r| r.id == deleted));
        assert!(rows.iter().any(|r| r.title == "A"));
        assert!(rows.iter().any(|r| r.title == "C"));
        let cutoff = rows[0].at;
        lib.clear_history(Some(cutoff));
        let rows = lib.history("", None, 10);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].at < cutoff);
        drop(lib);

        let conn = open(&path).unwrap();
        conn.execute("DELETE FROM history", []).unwrap();
        visit_at(&conn, "https://old.com/", "Old", base - RETENTION_MS - 1).unwrap();
        visit_at(&conn, "https://fresh.com/", "Fresh", base).unwrap();
        let before = history(&conn, "", None, 10).unwrap();
        assert_eq!(before.len(), 2);
        purge_history(&conn, base).unwrap();
        let after = history(&conn, "", None, 10).unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].title, "Fresh");
        drop(conn);

        // Opening the store purges the old row too.
        let conn = open(&path).unwrap();
        visit_at(&conn, "https://old2.com/", "Old2", base - RETENTION_MS - 1).unwrap();
        drop(conn);
        let lib = LibraryStore::spawn(path);
        let rows = lib.history("", None, 10);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, "Fresh");
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bookmarks_crud_folders_order_and_links() {
        let (lib, dir, _) = store("bookmarks");
        assert_eq!(
            lib.save_bookmark(None, None, "Bad", Some("ftp://x.com")),
            None
        );
        assert_eq!(lib.save_bookmark(None, Some(999), "Orphan", None), None);
        let folder = lib
            .save_bookmark(None, None, "Folder", None)
            .expect("folder");
        let child = lib
            .save_bookmark(None, Some(folder), "Child", Some("https://child.com/"))
            .expect("child");
        let top = lib
            .save_bookmark(None, None, "Top", Some("https://top.com/"))
            .expect("top");
        let items = lib.bookmarks();
        assert_eq!(
            items.iter().map(|b| b.title.as_str()).collect::<Vec<_>>(),
            vec!["Folder", "Child", "Top"]
        );
        assert_eq!(items[0].url, None);
        assert_eq!(items[1].parent, Some(folder));
        assert_eq!(items[1].url.as_deref(), Some("https://child.com/"));
        assert_eq!(lib.bookmarked("https://child.com/"), Some(child));
        assert_eq!(lib.bookmarked("https://nope.com/"), None);

        // Editing keeps the id; non-http is refused and changes nothing.
        assert_eq!(
            lib.save_bookmark(Some(child), Some(folder), "Renamed", Some("file:///x")),
            None
        );
        assert_eq!(
            lib.save_bookmark(
                Some(child),
                Some(folder),
                "Renamed",
                Some("https://child.com/")
            ),
            Some(child)
        );
        assert_eq!(lib.bookmarks()[1].title, "Renamed");
        assert_eq!(lib.save_bookmark(Some(999), None, "Missing", None), None);

        // Order changes inside the folder.
        let child2 = lib
            .save_bookmark(None, Some(folder), "Child2", Some("https://child2.com/"))
            .unwrap();
        let child3 = lib
            .save_bookmark(None, Some(folder), "Child3", Some("https://child3.com/"))
            .unwrap();
        assert!(lib.move_bookmark(child3, Some(folder), 0));
        let titles = lib
            .bookmarks()
            .into_iter()
            .filter(|b| b.parent == Some(folder))
            .map(|b| b.title)
            .collect::<Vec<_>>();
        assert_eq!(titles, vec!["Child3", "Renamed", "Child2"]);

        // Moving a link to top and to another folder.
        assert!(lib.move_bookmark(child2, None, 0));
        let items = lib.bookmarks();
        assert_eq!(items[0].id, child2);
        assert!(lib.move_bookmark(top, Some(folder), 1));
        assert_eq!(
            lib.bookmarks().iter().find(|b| b.id == top).unwrap().parent,
            Some(folder)
        );

        // Cycles and unknown parents are refused.
        assert!(!lib.move_bookmark(folder, Some(folder), 0));
        assert!(!lib.move_bookmark(folder, Some(child), 0));
        assert!(!lib.move_bookmark(folder, Some(999), 0));
        assert!(!lib.move_bookmark(folder, Some(child2), 0));
        assert!(!lib.move_bookmark(999, None, 0));
        // A link cannot hold children.
        assert!(!lib.move_bookmark(top, Some(child), 0));
        lib.delete_bookmark(child3);
        let ids = lib.bookmarks().iter().map(|b| b.id).collect::<Vec<_>>();
        assert!(!ids.contains(&child3));

        // Deleting a folder deletes everything inside it.
        lib.delete_bookmark(folder);
        let items = lib.bookmarks();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, child2);
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn import_chromium_keeps_folders_order_and_is_idempotent() {
        let (dir, path) = temp_path("import");
        let fixture = dir.join("Bookmarks");
        let json = serde_json::json!({
            "roots": {
                "bookmark_bar": {
                    "type": "folder",
                    "name": "Bookmarks bar",
                    "children": [
                        {"type": "url", "name": "Example", "url": "https://example.com/"},
                        {"type": "url", "name": "Script", "url": "javascript:void(0)"},
                        {"type": "folder", "name": "Nested", "children": [
                            {"type": "url", "name": "Second", "url": "http://second.com/"},
                            {"type": "url", "name": "Dup", "url": "https://example.com/"}
                        ]}
                    ]
                },
                "other": {
                    "type": "folder",
                    "name": "Other bookmarks",
                    "children": [
                        {"type": "url", "name": "Third", "url": "https://third.com/"}
                    ]
                },
                "synced": {"type": "folder", "name": "Mobile bookmarks", "children": []}
            }
        });
        let text = json.to_string();
        std::fs::write(&fixture, &text).unwrap();
        let lib = LibraryStore::spawn(path.clone());
        assert_eq!(lib.import_chromium(&fixture).unwrap(), 3);
        assert_eq!(std::fs::read_to_string(&fixture).unwrap(), text);
        let items = lib.bookmarks();
        let comet = items
            .iter()
            .find(|b| b.parent.is_none() && b.title == "Comet")
            .expect("Comet folder");
        assert!(comet.url.is_none());
        let titles = items.iter().map(|b| b.title.as_str()).collect::<Vec<_>>();
        assert_eq!(
            titles,
            vec![
                "Comet",
                "Bookmarks bar",
                "Example",
                "Nested",
                "Second",
                "Other bookmarks",
                "Third",
                "Mobile bookmarks"
            ]
        );
        let urls = items
            .iter()
            .filter_map(|b| b.url.as_deref())
            .collect::<Vec<_>>();
        assert_eq!(
            urls,
            vec![
                "https://example.com/",
                "http://second.com/",
                "https://third.com/"
            ]
        );

        assert_eq!(lib.import_chromium(&fixture).unwrap(), 0);
        let json2 = serde_json::json!({
            "roots": {
                "bookmark_bar": {
                    "type": "folder",
                    "name": "Bookmarks bar",
                    "children": [
                        {"type": "url", "name": "Example", "url": "https://example.com/"},
                        {"type": "url", "name": "New", "url": "https://new.com/"}
                    ]
                }
            }
        });
        std::fs::write(&fixture, json2.to_string()).unwrap();
        assert_eq!(lib.import_chromium(&fixture).unwrap(), 1);
        let items = lib.bookmarks();
        let comet_ids = items
            .iter()
            .filter(|b| b.title == "Comet")
            .collect::<Vec<_>>();
        assert_eq!(comet_ids.len(), 1);
        assert_eq!(
            items
                .iter()
                .filter_map(|b| b.url.as_deref())
                .collect::<Vec<_>>(),
            vec![
                "https://example.com/",
                "http://second.com/",
                "https://new.com/",
                "https://third.com/"
            ]
        );
        // Bad JSON is an error, not panic, and changes nothing.
        std::fs::write(&fixture, "{ broken").unwrap();
        assert!(lib.import_chromium(&fixture).is_err());
        assert_eq!(lib.bookmarks().len(), items.len());

        // Deep nesting is cut at 50 levels.
        let mut node = serde_json::json!({
            "type": "url", "name": "Deep", "url": "https://deep.com/"
        });
        for i in 0..60 {
            node = serde_json::json!({
                "type": "folder", "name": format!("L{i}"), "children": [node]
            });
        }
        let deep = serde_json::json!({"roots": {"bookmark_bar": node}});
        std::fs::write(&fixture, deep.to_string()).unwrap();
        assert_eq!(lib.import_chromium(&fixture).unwrap(), 0);
        let items = lib.bookmarks();
        let mut depth: HashMap<i64, usize> = HashMap::new();
        for b in &items {
            let d = b.parent.and_then(|p| depth.get(&p).copied()).unwrap_or(0);
            depth.insert(b.id, d + 1);
        }
        let max_depth = depth.values().copied().max().unwrap_or(0);
        assert!(max_depth <= MAX_IMPORT_DEPTH + 1, "max depth {max_depth}");
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn suggestions_rank_groups_bookmarks_visits_and_recent() {
        let base = now_ms();
        let (dir, path) = temp_path("suggest");
        let conn = open(&path).unwrap();
        let add = |url: &str, title: &str, at: i64| {
            visit_at(&conn, url, title, at).unwrap();
        };
        // Group 0: address starts with "rust".
        add("https://rustacean.net/", "Other", base - 5000);
        add("https://rust-lang.org/", "Rust Language", base - 4000);
        add("https://rust-lang.org/", "Rust Language", base - 3000);
        // Group 1: a title word starts with "rust".
        add("https://foo.com/", "Rust stuff", base - 2000);
        add("https://bar.com/", "Rustacean guide", base - 1000);
        // Group 2: text anywhere.
        add("https://baz.com/", "Learn about crust today", base - 500);
        // Bookmark one in each group.
        let bm = save_bookmark(
            &conn,
            None,
            None,
            "Rustacean",
            Some("https://rustacean.net/"),
        )
        .unwrap()
        .unwrap();
        assert!(bm > 0);
        save_bookmark(&conn, None, None, "Rust guide", Some("https://bar.com/")).unwrap();
        let rows = suggest(&conn, "rust", 10).unwrap();
        let urls = rows.iter().map(|s| s.url.as_str()).collect::<Vec<_>>();
        // Group 0: bookmarked first (rustacean), then more visits (rust-lang).
        assert_eq!(urls[0], "https://rustacean.net/");
        assert_eq!(urls[1], "https://rust-lang.org/");
        // Group 1: bookmarked first (bar), then foo.
        assert_eq!(urls[2], "https://bar.com/");
        assert_eq!(urls[3], "https://foo.com/");
        // Group 2.
        assert_eq!(urls[4], "https://baz.com/");
        assert_eq!(rows.len(), 5);
        assert!(rows[0].bookmarked);
        assert!(!rows[1].bookmarked);
        assert!(rows[2].bookmarked);
        // One row per address.
        assert_eq!(
            urls.iter()
                .filter(|u| **u == "https://rust-lang.org/")
                .count(),
            1
        );
        // Short queries still work.
        let rows = suggest(&conn, "ru", 10).unwrap();
        assert!(
            rows.iter()
                .all(|s| s.url.contains("rust") || s.title.to_lowercase().contains("ru"))
        );
        assert!(!rows.is_empty());
        let rows = suggest(&conn, "rust", 2).unwrap();
        assert_eq!(rows.len(), 2);
        // Bookmarks-only suggestions never include history-only addresses.
        let rows = suggest_bookmarks(&conn, "rust", 10).unwrap();
        let urls = rows.iter().map(|s| s.url.as_str()).collect::<Vec<_>>();
        assert_eq!(urls, vec!["https://rustacean.net/", "https://bar.com/"]);
        assert!(rows.iter().all(|s| s.bookmarked));
        // Accent/case folding in suggestions.
        visit_at(&conn, "https://coração.com/", "Coração", base - 100).unwrap();
        let rows = suggest(&conn, "CORACAO", 10).unwrap();
        assert_eq!(rows[0].url, "https://coração.com/");
        drop(conn);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn downloads_list_lifecycle_and_never_deletes_files() {
        let (lib, dir, path) = store("downloads");
        let file = dir.join("file.bin");
        std::fs::write(&file, b"data").unwrap();
        let first = lib.add_download("a.bin", "https://a.com/a", file.to_str().unwrap(), 100);
        let second = lib.add_download("b.bin", "https://b.com/b", "/tmp/b", 200);
        assert!(first > 0 && second > first);
        let rows = lib.downloads(10);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id, second);
        assert_eq!(rows[0].state, "running");
        assert_eq!(rows[0].received, 0);
        assert_eq!(rows[0].total, None);
        assert_eq!(rows[0].name, "b.bin");
        assert_eq!(rows[0].url, "https://b.com/b");
        assert_eq!(rows[0].path, "/tmp/b");
        assert_eq!(
            lib.download_path(first),
            Some(file.to_string_lossy().into_owned())
        );
        lib.finish_download(first, "done", 50, Some(100));
        let rows = lib.downloads(10);
        let done = rows.iter().find(|r| r.id == first).unwrap();
        assert_eq!(done.state, "done");
        assert_eq!(done.received, 50);
        assert_eq!(done.total, Some(100));
        drop(lib);

        // A running row becomes failed when the store opens again.
        let lib = LibraryStore::spawn(path.clone());
        let rows = lib.downloads(10);
        assert_eq!(
            rows.iter().find(|r| r.id == second).unwrap().state,
            "failed"
        );
        assert_eq!(rows.iter().find(|r| r.id == first).unwrap().state, "done");

        // Removing and clearing rows leaves the files alone.
        lib.remove_download(first);
        assert_eq!(lib.downloads(10).len(), 1);
        let third = lib.add_download("c.bin", "https://c.com/c", "/tmp/c", 300);
        lib.finish_download(third, "cancelled", 0, None);
        lib.clear_finished_downloads();
        assert!(lib.downloads(10).is_empty());
        assert!(file.exists());
        assert_eq!(std::fs::read(&file).unwrap(), b"data");

        let running = lib.add_download("d.bin", "https://d.com/d", "/tmp/d", 400);
        lib.clear_finished_downloads();
        let rows = lib.downloads(10);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].id, running);
        assert_eq!(rows[0].state, "running");
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn store_that_cannot_open_answers_empty_and_never_panics() {
        let (dir, _) = temp_path("broken");
        let blocker = dir.join("not-a-dir");
        std::fs::write(&blocker, b"x").unwrap();
        let path = blocker.join("library.db");
        let lib = LibraryStore::spawn(path.clone());
        assert!(lib.history("", None, 10).is_empty());
        assert!(lib.bookmarks().is_empty());
        assert!(lib.suggest("a", 10).is_empty());
        assert!(lib.suggest_bookmarks("a", 10).is_empty());
        assert_eq!(lib.bookmarked("https://a.com/"), None);
        assert_eq!(lib.save_bookmark(None, None, "x", None), None);
        assert!(!lib.move_bookmark(1, None, 0));
        assert!(lib.downloads(10).is_empty());
        assert_eq!(lib.add_download("a", "https://a.com/", "/tmp/a", 1), 0);
        assert!(lib.import_chromium(&dir.join("Bookmarks")).is_err());
        lib.visit("https://a.com/", "x");
        lib.delete_bookmark(1);
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    #[ignore = "50k-row timing benchmark; run with --release --ignored"]
    fn suggest_50k_rows_under_10_ms() {
        let base = now_ms();
        let (dir, path) = temp_path("bench");
        let conn = open(&path).unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        for i in 0..50_000 {
            let url = format!("https://site{i}.example.com/page/{i}");
            let title = format!("Page number {i} about topic{}", i % 100);
            visit_at(&tx, &url, &title, base - i as i64).unwrap();
        }
        tx.commit().unwrap();
        drop(conn);

        let lib = LibraryStore::spawn(path.clone());
        let warm = lib.suggest("topic42", 8);
        assert!(!warm.is_empty());
        let mut best = Duration::from_secs(60);
        for _ in 0..5 {
            let start = std::time::Instant::now();
            let rows = lib.suggest("topic42", 8);
            let elapsed = start.elapsed();
            assert!(!rows.is_empty());
            best = best.min(elapsed);
        }
        eprintln!("suggest 50k best: {:.2} ms", best.as_secs_f64() * 1000.0);
        assert!(
            best < Duration::from_millis(10),
            "suggest took {:.2} ms",
            best.as_secs_f64() * 1000.0
        );
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn review_proof_corrupt_library_db_recovers_instead_of_returning_zero_ids() {
        let (dir, path) = temp_path("corrupt");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, b"not a valid sqlite database").unwrap();
        let lib = LibraryStore::spawn(path.clone());
        let dl_id = lib.add_download(
            "file.bin",
            "https://example.com/file.bin",
            "/tmp/file.bin",
            1,
        );
        let bm_id = lib.save_bookmark(None, None, "Example", Some("https://example.com"));
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
        assert!(
            dl_id > 0,
            "corrupt library.db caused add_download to return 0 (collides with all other downloads)"
        );
        assert!(
            bm_id.is_some(),
            "corrupt library.db left bookmarks permanently unwritable"
        );
    }

    #[test]
    fn review_proof_cyclic_bookmarks_do_not_hang_delete_bookmark() {
        let (dir, path) = temp_path("cycle");
        let conn = open(&path).unwrap();
        conn.execute(
            "INSERT INTO bookmarks (id, parent, title, url, position) VALUES (1, 2, 'A', NULL, 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO bookmarks (id, parent, title, url, position) VALUES (2, 1, 'B', NULL, 0)",
            [],
        )
        .unwrap();
        let interrupt = conn.get_interrupt_handle();
        let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done_flag = done.clone();
        let watchdog = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            if !done_flag.load(std::sync::atomic::Ordering::SeqCst) {
                interrupt.interrupt();
            }
        });
        let result = delete_bookmark(&conn, 1);
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = watchdog.join();
        drop(conn);
        let _ = std::fs::remove_dir_all(dir);
        assert!(
            result.is_ok(),
            "delete_bookmark hung on cyclic bookmarks and had to be interrupted: {result:?}"
        );
    }

    #[test]
    fn corrupt_db_is_renamed_with_wal_and_shm_and_never_overwrites_earlier_backup() {
        let (dir, path) = temp_path("corrupt-rename");
        let wal = append_suffix(&path, "-wal");
        let shm = append_suffix(&path, "-shm");
        // Full-page corrupt files so SQLite does not treat a <1-page file as empty.
        let mut first_db = b"first corrupt db".to_vec();
        first_db.resize(8192, b'1');
        let mut second_db = b"second corrupt db".to_vec();
        second_db.resize(8192, b'2');
        std::fs::write(&path, &first_db).unwrap();
        std::fs::write(&wal, b"first wal").unwrap();
        std::fs::write(&shm, b"first shm").unwrap();

        let lib = LibraryStore::spawn(path.clone());
        assert!(
            lib.save_bookmark(None, None, "First", Some("https://a.example/"))
                .is_some()
        );
        drop(lib);

        let first_backup = append_suffix(&path, ".corrupt");
        assert_eq!(std::fs::read(&first_backup).unwrap(), first_db);
        assert_eq!(
            std::fs::read(append_suffix(&first_backup, "-wal")).unwrap(),
            b"first wal"
        );
        assert!(append_suffix(&first_backup, "-shm").exists());

        // Corrupt a second time: earlier backup must stay intact.
        std::fs::write(&path, &second_db).unwrap();
        std::fs::write(&wal, b"second wal").unwrap();
        std::fs::write(&shm, b"second shm").unwrap();
        let lib = LibraryStore::spawn(path.clone());
        assert!(
            lib.save_bookmark(None, None, "Second", Some("https://b.example/"))
                .is_some()
        );
        drop(lib);

        let second_backup = append_suffix(&path, ".corrupt.1");
        assert_eq!(std::fs::read(&first_backup).unwrap(), first_db);
        assert_eq!(
            std::fs::read(append_suffix(&first_backup, "-wal")).unwrap(),
            b"first wal"
        );
        assert_eq!(std::fs::read(&second_backup).unwrap(), second_db);
        assert_eq!(
            std::fs::read(append_suffix(&second_backup, "-wal")).unwrap(),
            b"second wal"
        );
        assert!(append_suffix(&second_backup, "-shm").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn locked_db_is_not_renamed_or_replaced() {
        let (dir, path) = temp_path("locked-no-rename");
        let conn = open(&path).unwrap();
        conn.execute(
            "INSERT INTO bookmarks (parent, title, url, position) VALUES (NULL, 'Keep', 'https://keep.example/', 0)",
            [],
        )
        .unwrap();
        // Hold an exclusive lock so opening fails with SQLITE_BUSY.
        conn.execute_batch("PRAGMA locking_mode = EXCLUSIVE; BEGIN EXCLUSIVE;")
            .unwrap();

        let lib = LibraryStore::spawn(path.clone());
        // Flush waits until the worker thread exits on the open error.
        lib.flush();
        drop(lib);

        assert!(path_absent(&append_suffix(&path, ".corrupt")));
        assert!(path_absent(&append_suffix(&path, ".corrupt.1")));

        conn.execute_batch("COMMIT; PRAGMA locking_mode = NORMAL;")
            .unwrap();
        drop(conn);

        // Original database and its bookmark are completely intact.
        let lib = LibraryStore::spawn(path.clone());
        let bms = lib.bookmarks();
        assert_eq!(bms.len(), 1);
        assert_eq!(bms[0].title, "Keep");
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bookmark_icons_stored_only_for_bookmarked_hosts_and_validated() {
        let (lib, dir, _) = store("bm-icons");
        // No bookmark for host: never stored.
        assert!(!lib.set_bookmark_icon("https://example.com/a", "https://example.com/icon.png"));
        assert!(lib.bookmarks_with_icons().1.is_empty());

        let id = lib
            .save_bookmark(None, None, "Example", Some("https://Example.com/page"))
            .unwrap();
        assert_eq!(lib.bookmark(id).unwrap().title, "Example");
        assert_eq!(lib.bookmark(999_999), None);

        // Invalid icon values are rejected.
        for bad in [
            "",
            "javascript:alert(1)",
            "file:///tmp/icon.png",
            "data:text/html,<script>alert(1)</script>",
            "ftp://example.com/icon.png",
            &format!("data:image/png;base64,{}", "A".repeat(64 * 1024)),
        ] {
            assert!(
                !lib.set_bookmark_icon("https://example.com/other", bad),
                "bad icon accepted: len={}",
                bad.len()
            );
        }
        assert!(lib.bookmarks_with_icons().1.is_empty());

        // Valid https and data:image/ values under 64 KB are stored and deduplicated.
        assert!(lib.set_bookmark_icon("https://example.com/other", "https://cdn.example/i.png"));
        assert!(!lib.set_bookmark_icon("https://example.com/other", "https://cdn.example/i.png"));
        assert_eq!(
            lib.bookmarks_with_icons()
                .1
                .get("example.com")
                .map(String::as_str),
            Some("https://cdn.example/i.png")
        );
        let data_icon = "data:image/png;base64,iVBORw0KGgo=";
        assert!(lib.set_bookmark_icon("https://example.com/x", data_icon));
        assert_eq!(
            lib.bookmarks_with_icons()
                .1
                .get("example.com")
                .map(String::as_str),
            Some(data_icon)
        );
        // Unbookmarked host still rejected.
        assert!(!lib.set_bookmark_icon("https://other.example/", data_icon));
        assert!(!lib.bookmarks_with_icons().1.contains_key("other.example"));

        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bookmark_icon_removed_when_last_bookmark_for_host_goes() {
        let (lib, dir, _) = store("bm-icons-prune");
        let a = lib
            .save_bookmark(None, None, "A", Some("https://docs.rs/a"))
            .unwrap();
        let folder = lib.save_bookmark(None, None, "Docs", None).unwrap();
        let b = lib
            .save_bookmark(None, Some(folder), "B", Some("https://docs.rs/b"))
            .unwrap();
        let c = lib
            .save_bookmark(None, None, "C", Some("https://rust-lang.org/"))
            .unwrap();

        assert!(lib.set_bookmark_icon("https://docs.rs/a", "https://docs.rs/favicon.png"));
        assert!(lib.set_bookmark_icon("https://rust-lang.org/", "https://rust-lang.org/f.png"));

        // Deleting one of two bookmarks for docs.rs keeps its icon.
        lib.delete_bookmark(a);
        assert!(lib.bookmarks_with_icons().1.contains_key("docs.rs"));

        // Deleting the folder containing the last docs.rs bookmark removes the icon.
        let _ = b;
        lib.delete_bookmark(folder);
        let icons = lib.bookmarks_with_icons().1;
        assert!(!icons.contains_key("docs.rs"));
        assert!(icons.contains_key("rust-lang.org"));

        // Editing the last rust-lang.org bookmark to another host removes rust-lang.org's icon.
        assert!(
            lib.save_bookmark(Some(c), None, "Moved", Some("https://crates.io/"))
                .is_some()
        );
        assert!(!lib.bookmarks_with_icons().1.contains_key("rust-lang.org"));

        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn old_database_without_bookmark_icons_gains_table_on_open() {
        let (dir, path) = temp_path("old-db-icons");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE bookmarks (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    parent INTEGER,
                    title TEXT NOT NULL,
                    url TEXT,
                    position INTEGER NOT NULL,
                    url_key TEXT NOT NULL DEFAULT '',
                    title_fold TEXT NOT NULL DEFAULT '',
                    title_words TEXT NOT NULL DEFAULT ''
                );
                INSERT INTO bookmarks (parent, title, url, position)
                VALUES (NULL, 'Old', 'https://old.example/', 0);",
            )
            .unwrap();
            let has_table: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='bookmark_icons'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(has_table, 0);
        }

        let lib = LibraryStore::spawn(path.clone());
        let (bms, icons) = lib.bookmarks_with_icons();
        assert_eq!(bms.len(), 1);
        assert_eq!(bms[0].title, "Old");
        assert!(icons.is_empty());
        assert!(lib.set_bookmark_icon("https://old.example/x", "https://old.example/i.png"));
        assert_eq!(
            lib.bookmarks_with_icons()
                .1
                .get("old.example")
                .map(String::as_str),
            Some("https://old.example/i.png")
        );
        drop(lib);
        let _ = std::fs::remove_dir_all(dir);
    }
}
