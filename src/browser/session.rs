//! rusqlite session store (SHELL-05): the only writer of the session DB is
//! the dedicated [`SessionWriter`] thread; the tao main thread never touches
//! rusqlite, it only sends snapshots over an mpsc channel.
//!
//! Schema v1 is persisted user data: created idempotently and migrated
//! additively only (PLAN reversibility gate 1) — never drop/recreate.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::Result;
use rusqlite::Connection;

use super::tabs::{GroupColor, GroupId, TabGroup};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowKind {
    Normal,
    /// Plan 04 owns private-window creation; the guard here already keeps
    /// private windows out of the session store.
    Private,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TabRow {
    pub tab_id: u64,
    pub position: u64,
    pub url: String,
    pub title: String,
    /// Favicon bytes; empty when none were captured. The URL the chrome
    /// renders is kept alongside so a sleeping tab keeps its icon.
    pub favicon: Vec<u8>,
    pub favicon_url: Option<String>,
    pub scroll_y: f64,
    pub was_active: bool,
    pub pin_url: Option<String>,
    pub pin_title: Option<String>,
    pub pin_favicon: Option<String>,
    pub group_id: Option<u64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SessionSnapshot {
    pub window_id: String,
    pub active_tab_id: Option<u64>,
    pub tabs: Vec<TabRow>,
    pub groups: Vec<TabGroup>,
}

/// DB path via `dirs` (~/Library/Application Support/lume/session.db) —
/// never a hardcoded home-relative path.
pub fn default_db_path() -> Option<PathBuf> {
    dirs::data_dir().map(|d| d.join("lume").join("session.db"))
}

const SCHEMA_V1: &str = "\
CREATE TABLE IF NOT EXISTS session (window_id TEXT PRIMARY KEY, active_tab_id INTEGER);
CREATE TABLE IF NOT EXISTS tab_rows (
    tab_id INTEGER PRIMARY KEY,
    position INTEGER NOT NULL,
    url TEXT NOT NULL,
    title TEXT NOT NULL,
    favicon BLOB NOT NULL DEFAULT X'',
    favicon_url TEXT,
    scroll_y REAL NOT NULL DEFAULT 0,
    was_active INTEGER NOT NULL DEFAULT 0
);";

pub struct SessionStore {
    conn: Connection,
}

impl SessionStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        let mode: String = conn.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
        debug_assert!(mode.eq_ignore_ascii_case("wal"), "WAL not active: {mode}");
        let version: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version < 1 {
            conn.execute_batch(SCHEMA_V1)?;
            conn.pragma_update(None, "user_version", 1)?;
        } else {
            // Idempotent on every open too (cheap, additive-only).
            conn.execute_batch(SCHEMA_V1)?;
        }
        ensure_session_schema(&conn)?;
        Ok(Self { conn })
    }

    pub fn load_snapshot(&self) -> Result<Option<SessionSnapshot>> {
        let session = self.conn.query_row(
            "SELECT window_id, active_tab_id FROM session LIMIT 1",
            [],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?)),
        );
        let Ok((window_id, active)) = session else {
            return Ok(None);
        };
        let mut stmt = self.conn.prepare(
            "SELECT tab_id, position, url, title, favicon, favicon_url, scroll_y, was_active, \
                    pin_url, pin_title, pin_favicon, group_id \
             FROM tab_rows ORDER BY position ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            let group_id = r
                .get::<_, Option<i64>>(11)?
                .and_then(|v| u64::try_from(v).ok());
            Ok(TabRow {
                tab_id: r.get::<_, i64>(0)? as u64,
                position: r.get::<_, i64>(1)? as u64,
                url: r.get::<_, String>(2)?,
                title: r.get::<_, String>(3)?,
                favicon: r.get::<_, Vec<u8>>(4)?,
                favicon_url: r.get::<_, Option<String>>(5)?,
                scroll_y: r.get::<_, f64>(6)?,
                was_active: r.get::<_, i64>(7)? != 0,
                pin_url: r.get::<_, Option<String>>(8)?,
                pin_title: r.get::<_, Option<String>>(9)?,
                pin_favicon: r.get::<_, Option<String>>(10)?,
                group_id,
            })
        })?;
        // Corrupt rows are skipped, not fatal (T-03-03).
        let tabs: Vec<TabRow> = rows.filter_map(Result::ok).collect();
        let mut stmt = self
            .conn
            .prepare("SELECT id, name, color, collapsed FROM tab_groups ORDER BY id ASC")?;
        let group_rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)? != 0,
            ))
        })?;
        let groups: Vec<TabGroup> = group_rows
            .filter_map(Result::ok)
            .filter_map(|(id, name, color, collapsed)| {
                let id = u64::try_from(id).ok()?;
                Some(TabGroup {
                    id: GroupId(id),
                    name,
                    color: GroupColor::from_db(&color),
                    collapsed,
                })
            })
            .collect();
        Ok(Some(SessionSnapshot {
            window_id,
            active_tab_id: active.map(|i| i as u64),
            tabs,
            groups,
        }))
    }

    /// Transactional whole-snapshot replace: a kill -9 mid-apply leaves
    /// either the old or the new snapshot, never a torn mix.
    pub fn apply_snapshot(&mut self, snapshot: &SessionSnapshot) -> Result<()> {
        let tx = self.conn.transaction()?;
        tx.execute("DELETE FROM session", [])?;
        tx.execute("DELETE FROM tab_rows", [])?;
        tx.execute("DELETE FROM tab_groups", [])?;
        tx.execute(
            "INSERT INTO session (window_id, active_tab_id) VALUES (?1, ?2)",
            rusqlite::params![snapshot.window_id, snapshot.active_tab_id.map(|i| i as i64)],
        )?;
        for group in &snapshot.groups {
            tx.execute(
                "INSERT INTO tab_groups (id, name, color, collapsed) VALUES (?1, ?2, ?3, ?4)",
                rusqlite::params![
                    group.id.0 as i64,
                    group.name,
                    group.color.as_str(),
                    group.collapsed as i64,
                ],
            )?;
        }
        for tab in &snapshot.tabs {
            tx.execute(
                "INSERT INTO tab_rows (tab_id, position, url, title, favicon, favicon_url, scroll_y, was_active, \
                 pin_url, pin_title, pin_favicon, group_id) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                rusqlite::params![
                    tab.tab_id as i64,
                    tab.position as i64,
                    tab.url,
                    tab.title,
                    tab.favicon,
                    tab.favicon_url,
                    tab.scroll_y,
                    tab.was_active as i64,
                    tab.pin_url,
                    tab.pin_title,
                    tab.pin_favicon,
                    tab.group_id.map(|g| g as i64),
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

/// Additive schema repair: extra tab columns and the tab_groups table are
/// added when missing, whatever user_version says.
fn ensure_session_schema(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS tab_groups ( \
             id INTEGER PRIMARY KEY, \
             name TEXT NOT NULL, \
             color TEXT NOT NULL, \
             collapsed INTEGER NOT NULL \
         );",
    )?;
    let mut stmt = conn.prepare("PRAGMA table_info(tab_rows)")?;
    let columns: HashSet<String> = stmt
        .query_map([], |r| r.get::<_, String>(1))?
        .filter_map(Result::ok)
        .collect();
    for (name, kind) in [
        ("pin_url", "TEXT"),
        ("pin_title", "TEXT"),
        ("pin_favicon", "TEXT"),
        ("group_id", "INTEGER"),
    ] {
        if !columns.contains(name) {
            conn.execute_batch(&format!("ALTER TABLE tab_rows ADD COLUMN {name} {kind}"))?;
        }
    }
    Ok(())
}

/// Read-at-launch helper: a short-lived read connection, opened once on the
/// tao main thread before the window is shown. All writes go through
/// [`SessionWriter`].
pub fn load_snapshot_from(path: &Path) -> Option<SessionSnapshot> {
    SessionStore::open(path).ok()?.load_snapshot().ok()?
}

/// ~1s debounce coalescing on the caller side (tao main thread). The first
/// snapshot after a quiet period dispatches immediately; bursts inside the
/// window collapse to the latest snapshot, dispatched by `take_due` from
/// the main-loop poll (and flushed on quit).
#[derive(Debug)]
pub struct Debouncer {
    pending: Option<SessionSnapshot>,
    last_sent: Option<Instant>,
    interval: Duration,
}

impl Debouncer {
    pub fn new(interval: Duration) -> Self {
        Self {
            pending: None,
            last_sent: None,
            interval,
        }
    }

    fn due(&self, now: Instant) -> bool {
        self.last_sent
            .is_none_or(|t| now.duration_since(t) >= self.interval)
    }

    /// Returns the snapshot to dispatch now, if any.
    pub fn offer(
        &mut self,
        kind: WindowKind,
        snapshot: SessionSnapshot,
        now: Instant,
    ) -> Option<SessionSnapshot> {
        if kind == WindowKind::Private {
            return None; // single choke-point guard: private writes nothing
        }
        self.pending = Some(snapshot);
        self.take_due(now)
    }

    pub fn take_due(&mut self, now: Instant) -> Option<SessionSnapshot> {
        if self.pending.is_some() && self.due(now) {
            self.last_sent = Some(now);
            self.pending.take()
        } else {
            None
        }
    }

    pub fn take_pending(&mut self) -> Option<SessionSnapshot> {
        self.pending.take()
    }
}

/// The single persistence choke point (Plan 04's private guard lives here).
pub fn mark_dirty(
    debouncer: &mut Debouncer,
    kind: WindowKind,
    snapshot: SessionSnapshot,
    now: Instant,
) -> Option<SessionSnapshot> {
    debouncer.offer(kind, snapshot, now)
}

/// Owns the session DB on a dedicated std thread. `Connection` never crosses
/// threads: snapshots arrive over mpsc, the store is created and used inside
/// the thread.
pub struct SessionWriter {
    tx: Option<mpsc::Sender<SessionSnapshot>>,
    shutdown: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

pub fn spawn_session_writer(path: PathBuf) -> SessionWriter {
    let (tx, rx) = mpsc::channel::<SessionSnapshot>();
    let shutdown = Arc::new(AtomicBool::new(false));
    let flag = shutdown.clone();
    let handle = std::thread::Builder::new()
        .name("lume-session-writer".into())
        .spawn(move || {
            let mut store = match SessionStore::open(&path) {
                Ok(s) => s,
                Err(e) => {
                    tracing::error!("session writer: cannot open {path:?}: {e}");
                    return;
                }
            };
            loop {
                match rx.recv_timeout(Duration::from_millis(100)) {
                    Ok(snapshot) => {
                        if let Err(e) = store.apply_snapshot(&snapshot) {
                            tracing::error!("session writer: apply failed: {e}");
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if flag.load(Ordering::SeqCst) {
                            // Flush whatever is already queued, then exit.
                            while let Ok(snapshot) = rx.try_recv() {
                                if let Err(e) = store.apply_snapshot(&snapshot) {
                                    tracing::error!("session writer: apply failed: {e}");
                                }
                            }
                            break;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        })
        .expect("spawn session writer thread");
    SessionWriter {
        tx: Some(tx),
        shutdown,
        handle: Some(handle),
    }
}

impl SessionWriter {
    pub fn sender(&self) -> Option<mpsc::Sender<SessionSnapshot>> {
        self.tx.clone()
    }

    pub fn shutdown(mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.tx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for SessionWriter {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.tx.take();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_db() -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "lume-session-test-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("session.db");
        (dir, db)
    }

    fn sample() -> SessionSnapshot {
        SessionSnapshot {
            window_id: "win-1".into(),
            active_tab_id: Some(2),
            tabs: vec![
                TabRow {
                    tab_id: 1,
                    position: 0,
                    url: "https://example.com/".into(),
                    title: "Example".into(),
                    favicon: vec![1, 2, 3],
                    favicon_url: Some("https://example.com/favicon.ico".into()),
                    scroll_y: 42.5,
                    was_active: false,
                    pin_url: None,
                    pin_title: None,
                    pin_favicon: None,
                    group_id: None,
                },
                TabRow {
                    tab_id: 2,
                    position: 1,
                    url: "https://rust-lang.org/".into(),
                    title: "Rust".into(),
                    favicon: Vec::new(),
                    favicon_url: None,
                    scroll_y: 0.0,
                    was_active: true,
                    pin_url: None,
                    pin_title: None,
                    pin_favicon: None,
                    group_id: None,
                },
            ],
            groups: Vec::new(),
        }
    }

    #[test]
    fn round_trip_tempdir() {
        let (dir, db) = temp_db();
        let snap = sample();
        {
            let mut store = SessionStore::open(&db).unwrap();
            store.apply_snapshot(&snap).unwrap();
        }
        {
            // Reopen: schema creation must be idempotent.
            let store = SessionStore::open(&db).unwrap();
            assert_eq!(store.load_snapshot().unwrap(), Some(snap));
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn wal_mode_active() {
        let (dir, db) = temp_db();
        let store = SessionStore::open(&db).unwrap();
        let mode: String = store
            .conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert!(mode.eq_ignore_ascii_case("wal"), "mode={mode}");
        let version: i64 = store
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, 1);
        drop(store);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn writer_thread_applies_and_flushes_on_shutdown() {
        let (dir, db) = temp_db();
        let snap = sample();
        let writer = spawn_session_writer(db.clone());
        assert!(writer.sender().unwrap().send(snap.clone()).is_ok());
        writer.shutdown();
        let loaded = load_snapshot_from(&db);
        assert_eq!(loaded, Some(snap));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn private_mark_dirty_enqueues_nothing() {
        let mut deb = Debouncer::new(Duration::from_secs(1));
        let now = Instant::now();
        assert!(mark_dirty(&mut deb, WindowKind::Private, sample(), now).is_none());
        assert!(
            mark_dirty(
                &mut deb,
                WindowKind::Private,
                sample(),
                now + Duration::from_secs(5)
            )
            .is_none()
        );
        assert!(deb.take_pending().is_none());
        assert!(deb.take_due(now + Duration::from_secs(60)).is_none());
    }

    #[test]
    fn private_mutations_never_reach_writer_or_db() {
        // T-04-01 end-to-end at the persistence seam: a private window's
        // open/navigate/close mutations go through mark_dirty; assert the
        // writer receives zero snapshots and the on-disk DB bytes contain
        // no private URL/title.
        let (dir, db) = temp_db();
        let writer = spawn_session_writer(db.clone());
        let tx = writer.sender().expect("writer sender");
        let mut deb = Debouncer::new(Duration::from_secs(1));
        let mut secret = sample();
        secret.tabs[0].url = "https://private-secret.example/very-secret-path".into();
        secret.tabs[0].title = "SECRET-PRIVATE-TITLE".into();
        let now = Instant::now();
        for t in [
            now,
            now + Duration::from_secs(2),
            now + Duration::from_secs(60),
        ] {
            // Exactly what Shared::mark_dirty dispatch does with the result.
            if let Some(snap) = mark_dirty(&mut deb, WindowKind::Private, secret.clone(), t) {
                let _ = tx.send(snap);
            }
        }
        assert!(
            deb.take_pending().is_none(),
            "private snapshot was enqueued"
        );
        writer.shutdown();
        assert_eq!(
            load_snapshot_from(&db),
            None,
            "private snapshot reached the DB"
        );
        let bytes = std::fs::read(&db).unwrap_or_default();
        assert!(
            !bytes.windows(9).any(|w| w == b"PRIVATE-T"),
            "private title in DB file"
        );
        let wal = std::fs::read(db.with_extension("db-wal")).unwrap_or_default();
        assert!(
            !wal.windows(9).any(|w| w == b"PRIVATE-T"),
            "private title in WAL file"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn debounce_coalesces_bursts_to_latest() {
        let mut deb = Debouncer::new(Duration::from_secs(1));
        let t0 = Instant::now();
        let mut b = sample();
        b.active_tab_id = Some(1);
        let mut c = sample();
        c.active_tab_id = None;
        // First snapshot dispatches immediately.
        assert_eq!(
            mark_dirty(&mut deb, WindowKind::Normal, sample(), t0),
            Some(sample())
        );
        // Burst inside the window: nothing dispatched, latest kept.
        assert!(
            mark_dirty(
                &mut deb,
                WindowKind::Normal,
                b,
                t0 + Duration::from_millis(100)
            )
            .is_none()
        );
        assert!(
            mark_dirty(
                &mut deb,
                WindowKind::Normal,
                c.clone(),
                t0 + Duration::from_millis(200)
            )
            .is_none()
        );
        assert!(deb.take_due(t0 + Duration::from_millis(999)).is_none());
        assert_eq!(deb.take_due(t0 + Duration::from_secs(1)), Some(c));
    }
    #[test]
    fn round_trip_pins_and_groups_and_unknown_colour_is_gray() {
        let (dir, db) = temp_db();
        let mut snap = sample();
        snap.groups = vec![TabGroup {
            id: GroupId(1),
            name: "Work".into(),
            color: GroupColor::Purple,
            collapsed: true,
        }];
        snap.tabs[0].pin_url = Some("https://pin.example/".into());
        snap.tabs[0].pin_title = Some("Pinned".into());
        snap.tabs[0].pin_favicon = Some("https://pin.example/icon.png".into());
        snap.tabs[1].group_id = Some(1);
        {
            let mut store = SessionStore::open(&db).unwrap();
            store.apply_snapshot(&snap).unwrap();
        }
        {
            let store = SessionStore::open(&db).unwrap();
            assert_eq!(store.load_snapshot().unwrap(), Some(snap));
        }
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute("UPDATE tab_groups SET color = 'neon'", [])
                .unwrap();
        }
        let store = SessionStore::open(&db).unwrap();
        let loaded = store.load_snapshot().unwrap().unwrap();
        assert_eq!(loaded.groups.len(), 1);
        assert_eq!(loaded.groups[0].color, GroupColor::Gray);
        assert_eq!(
            loaded.tabs[0].pin_url.as_deref(),
            Some("https://pin.example/")
        );
        assert_eq!(loaded.tabs[1].group_id, Some(1));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn old_database_with_any_user_version_is_upgraded_without_losing_tabs() {
        let (dir, db) = temp_db();
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute_batch(SCHEMA_V1).unwrap();
            conn.pragma_update(None, "user_version", 7).unwrap();
            conn.execute(
                "INSERT INTO session (window_id, active_tab_id) VALUES ('old-win', 11)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO tab_rows (tab_id, position, url, title, favicon, favicon_url, scroll_y, was_active) \
                 VALUES (11, 0, 'https://old.example/', 'Old', X'0102', NULL, 12.5, 1)",
                [],
            )
            .unwrap();
        }
        let mut store = SessionStore::open(&db).unwrap();
        let columns: HashSet<String> = {
            let mut stmt = store.conn.prepare("PRAGMA table_info(tab_rows)").unwrap();
            stmt.query_map([], |r| r.get::<_, String>(1))
                .unwrap()
                .filter_map(Result::ok)
                .collect()
        };
        for col in ["pin_url", "pin_title", "pin_favicon", "group_id"] {
            assert!(columns.contains(col), "missing {col}");
        }
        let tables: HashSet<String> = {
            let mut stmt = store
                .conn
                .prepare("SELECT name FROM sqlite_master WHERE type='table'")
                .unwrap();
            stmt.query_map([], |r| r.get::<_, String>(0))
                .unwrap()
                .filter_map(Result::ok)
                .collect()
        };
        assert!(tables.contains("tab_groups"));
        let loaded = store.load_snapshot().unwrap().unwrap();
        assert_eq!(loaded.window_id, "old-win");
        assert_eq!(loaded.groups, Vec::new());
        assert_eq!(loaded.tabs.len(), 1);
        assert_eq!(loaded.tabs[0].tab_id, 11);
        assert_eq!(loaded.tabs[0].url, "https://old.example/");
        assert_eq!(loaded.tabs[0].title, "Old");
        assert_eq!(loaded.tabs[0].scroll_y, 12.5);
        assert!(loaded.tabs[0].pin_url.is_none());
        assert!(loaded.tabs[0].group_id.is_none());
        // New data can be saved into the upgraded file.
        let mut new_snap = loaded;
        new_snap.tabs[0].pin_url = Some("https://old.example/".into());
        new_snap.tabs[0].pin_title = Some("Old pin".into());
        store.apply_snapshot(&new_snap).unwrap();
        let again = SessionStore::open(&db)
            .unwrap()
            .load_snapshot()
            .unwrap()
            .unwrap();
        assert_eq!(
            again.tabs[0].pin_url.as_deref(),
            Some("https://old.example/")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn older_reader_opens_new_file_with_old_columns() {
        let (dir, db) = temp_db();
        let mut snap = sample();
        snap.tabs[0].pin_url = Some("https://example.com/".into());
        snap.tabs[0].pin_title = Some("Example".into());
        snap.groups = vec![TabGroup {
            id: GroupId(1),
            name: "G".into(),
            color: GroupColor::Blue,
            collapsed: false,
        }];
        snap.tabs[1].group_id = Some(1);
        SessionStore::open(&db)
            .unwrap()
            .apply_snapshot(&snap)
            .unwrap();
        let conn = Connection::open(&db).unwrap();
        // The old code creates its own schema idempotently and reads old columns.
        conn.execute_batch(SCHEMA_V1).unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM tab_rows WHERE tab_id = 1 AND url = ?1",
                ["https://example.com/"],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(count, 1);
        let old_row: (i64, String, String) = conn
            .query_row(
                "SELECT tab_id, url, title FROM tab_rows ORDER BY position ASC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(
            old_row,
            (1, "https://example.com/".into(), "Example".into())
        );
        let _ = std::fs::remove_dir_all(dir);
    }
}
