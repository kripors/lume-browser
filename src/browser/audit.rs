//! Append-only audit log (S-10).
//!
//! One JSON object per line in private (0600) files, one write per record.
//! Fields are cleaned here, so no typed text, URL path/query or token lands on
//! disk. Changing actions stay in `audit.jsonl` (rotating to `audit.1.jsonl`);
//! reads go to `audit-reads.jsonl` (rotating to `audit-reads.1.jsonl`), each
//! with its own 5 MB cap so reads can never push out changing actions.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use super::bridge::{card_host, clean_title};

pub const MAX_FILE_BYTES: u64 = 5 * 1024 * 1024;
const MAX_LABEL_CHARS: usize = 60;

/// Which on-disk audit file receives a record.
/// `Changing` -> `audit.jsonl` (executed changing actions + visible-card refusals).
/// `Other` -> `audit-reads.jsonl` (reads + changing calls that did not run for other reasons).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuditStream {
    Changing,
    Other,
}

/// Actions that change browser or page state; these stay in `audit.jsonl`
/// while reads go to `audit-reads.jsonl`.
pub fn is_mutating_action(action: &str) -> bool {
    matches!(
        action,
        "click"
            | "type"
            | "navigate"
            | "back"
            | "forward"
            | "create_tab"
            | "close_tab"
            | "download"
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Start,
    End,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditRecord {
    pub time_ms: u64,
    pub call_id: u64,
    pub phase: Phase,
    pub agent: String,
    pub session_kind: String,
    pub tab_id: u64,
    pub tab_title: String,
    pub host: String,
    pub action: String,
    pub target: String,
    pub decision: String,
    pub outcome: String,
    pub error_code: String,
}

/// Shape sent to the panel as `audit_log.entries`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEntry {
    pub time_ms: u64,
    pub agent: String,
    pub tab: String,
    pub host: String,
    pub action: String,
    pub target: String,
    pub decision: String,
    pub outcome: String,
}

impl AuditRecord {
    fn cleaned(&self) -> AuditRecord {
        AuditRecord {
            time_ms: self.time_ms,
            call_id: self.call_id,
            phase: self.phase,
            agent: clean_title(&self.agent, MAX_LABEL_CHARS),
            session_kind: clean_title(&self.session_kind, MAX_LABEL_CHARS),
            tab_id: self.tab_id,
            tab_title: clean_title(&self.tab_title, MAX_LABEL_CHARS),
            host: clean_host(&self.host),
            action: clean_title(&self.action, MAX_LABEL_CHARS),
            target: clean_title(&self.target, MAX_LABEL_CHARS),
            decision: clean_title(&self.decision, MAX_LABEL_CHARS),
            outcome: clean_title(&self.outcome, MAX_LABEL_CHARS),
            error_code: clean_title(&self.error_code, MAX_LABEL_CHARS),
        }
    }
}

/// Never a full URL: a URL is reduced to its host by `card_host`, a bare
/// host loses any path, query, fragment or userinfo.
pub(crate) fn clean_host(raw: &str) -> String {
    let raw = raw.trim();
    if raw.is_empty() {
        return String::new();
    }
    let host = if raw.contains("://") {
        card_host(raw)
    } else {
        raw.split(['/', '?', '#'])
            .next()
            .unwrap_or("")
            .rsplit('@')
            .next()
            .unwrap_or("")
            .to_string()
    };
    clean_title(&host, MAX_LABEL_CHARS)
}

fn reads_path(path: &Path) -> PathBuf {
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("audit");
    let name = match path.extension().and_then(|e| e.to_str()) {
        Some(ext) => format!("{stem}-reads.{ext}"),
        None => format!("{stem}-reads"),
    };
    path.with_file_name(name)
}

fn rotated_path(path: &Path) -> PathBuf {
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("audit");
    let name = match path.extension().and_then(|e| e.to_str()) {
        Some(ext) => format!("{stem}.1.{ext}"),
        None => format!("{stem}.1"),
    };
    path.with_file_name(name)
}

fn open_append(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    opts.mode(0o600);
    opts.open(path)
}

struct LogStream {
    path: PathBuf,
    file: File,
}

impl LogStream {
    fn open(path: PathBuf) -> io::Result<Self> {
        let file = open_append(&path)?;
        Ok(Self { path, file })
    }

    fn append_line(&mut self, line: &[u8]) -> io::Result<()> {
        let len = self.file.metadata().map(|m| m.len()).unwrap_or(0);
        if len > 0 && len + line.len() as u64 > MAX_FILE_BYTES {
            fs::rename(&self.path, rotated_path(&self.path))?;
            self.file = open_append(&self.path)?;
        }
        self.file.write_all(line)
    }

    fn read_entries(&self) -> io::Result<Vec<AuditEntry>> {
        let mut pending: HashMap<u64, Vec<AuditRecord>> = HashMap::new();
        let mut entries: Vec<AuditEntry> = Vec::new();
        for path in [rotated_path(&self.path), self.path.clone()] {
            let bytes = match fs::read(&path) {
                Ok(bytes) => bytes,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            for raw in bytes.split(|b| *b == b'\n') {
                if raw.is_empty() {
                    continue;
                }
                let Ok(record) = serde_json::from_slice::<AuditRecord>(raw) else {
                    continue;
                };
                match record.phase {
                    Phase::Start => pending.entry(record.call_id).or_default().push(record),
                    Phase::End => {
                        let start = pending
                            .get_mut(&record.call_id)
                            .and_then(|stack| stack.pop());
                        entries.push(merge(start, record));
                    }
                }
            }
        }
        for start in pending.into_values().flatten() {
            entries.push(entry_from(start, "unfinished"));
        }
        Ok(entries)
    }
}

struct AuditStreams {
    changing: LogStream,
    reads: LogStream,
}

pub struct AuditLog {
    path: PathBuf,
    reads: PathBuf,
    streams: Mutex<AuditStreams>,
    #[cfg(test)]
    fail_writes: std::sync::atomic::AtomicBool,
}

impl AuditLog {
    /// Default path inside Lume's data directory (`<data_dir>/lume/audit.jsonl`).
    pub fn default_path() -> Option<PathBuf> {
        dirs::data_dir().map(|d| d.join("lume").join("audit.jsonl"))
    }

    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent)?;
        }
        let reads = reads_path(&path);
        let changing = LogStream::open(path.clone())?;
        let read_stream = LogStream::open(reads.clone())?;
        Ok(Self {
            path,
            reads,
            streams: Mutex::new(AuditStreams {
                changing,
                reads: read_stream,
            }),
            #[cfg(test)]
            fail_writes: std::sync::atomic::AtomicBool::new(false),
        })
    }

    #[cfg(test)]
    pub fn set_fail_writes(&self, on: bool) {
        self.fail_writes
            .store(on, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    #[cfg(test)]
    pub fn reads_path(&self) -> &Path {
        &self.reads
    }

    /// One JSON line, one write. Changing actions go to `audit.jsonl`, reads
    /// to `audit-reads.jsonl`, each rotating independently at `MAX_FILE_BYTES`.
    pub fn append(&self, record: &AuditRecord) -> io::Result<()> {
        let stream = if is_mutating_action(&record.action) {
            AuditStream::Changing
        } else {
            AuditStream::Other
        };
        self.append_to(stream, record)
    }

    /// Append one JSON line to an explicit stream (`audit.jsonl` or `audit-reads.jsonl`).
    pub fn append_to(&self, stream: AuditStream, record: &AuditRecord) -> io::Result<()> {
        #[cfg(test)]
        if self.fail_writes.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "injected audit write failure",
            ));
        }
        let cleaned = record.cleaned();
        let mut line = serde_json::to_vec(&cleaned)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        line.push(b'\n');
        let mut streams = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        match stream {
            AuditStream::Changing => streams.changing.append_line(&line),
            AuditStream::Other => streams.reads.append_line(&line),
        }
    }

    /// Newest first, merging changing actions and reads by time. Reads are
    /// capped at `limit / 3` whenever changing actions could fill the rest.
    /// Start and end records pair by call id (LIFO). Damaged lines are skipped.
    pub fn recent(&self, limit: usize) -> io::Result<Vec<AuditEntry>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let streams = self.streams.lock().unwrap_or_else(|e| e.into_inner());
        let mut changing = streams.changing.read_entries()?;
        let mut reads = streams.reads.read_entries()?;
        changing.sort_by_key(|a| std::cmp::Reverse(a.time_ms));
        reads.sort_by_key(|a| std::cmp::Reverse(a.time_ms));
        // Reserve at least two thirds of `limit` for changing actions whenever they exist.
        let max_reads = (limit / 3).max(limit.saturating_sub(changing.len()));
        reads.truncate(max_reads);
        changing.extend(reads);
        changing.sort_by_key(|a| std::cmp::Reverse(a.time_ms));
        changing.truncate(limit);
        Ok(changing)
    }
}

fn merge(start: Option<AuditRecord>, end: AuditRecord) -> AuditEntry {
    let base = start.unwrap_or_else(|| end.clone());
    let pick = |a: &str, b: &str| {
        if a.is_empty() {
            b.to_string()
        } else {
            a.to_string()
        }
    };
    AuditEntry {
        time_ms: base.time_ms,
        agent: pick(&base.agent, &end.agent),
        tab: pick(&base.tab_title, &end.tab_title),
        host: pick(&base.host, &end.host),
        action: pick(&base.action, &end.action),
        target: pick(&base.target, &end.target),
        decision: pick(&end.decision, &base.decision),
        outcome: pick(&end.outcome, &base.outcome),
    }
}

fn entry_from(record: AuditRecord, outcome: &str) -> AuditEntry {
    AuditEntry {
        time_ms: record.time_ms,
        agent: record.agent,
        tab: record.tab_title,
        host: record.host,
        action: record.action,
        target: record.target,
        decision: record.decision,
        outcome: outcome.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;
    use std::thread;

    fn temp_dir() -> PathBuf {
        std::env::temp_dir().join(format!("lume-audit-{}", uuid::Uuid::new_v4()))
    }

    fn record(call_id: u64, phase: Phase, time_ms: u64) -> AuditRecord {
        AuditRecord {
            time_ms,
            call_id,
            phase,
            agent: "claude".into(),
            session_kind: "agent".into(),
            tab_id: 1,
            tab_title: "Example".into(),
            host: "example.com".into(),
            action: "click".into(),
            target: "".into(),
            decision: "".into(),
            outcome: "".into(),
            error_code: "".into(),
        }
    }

    #[test]
    fn open_creates_folder_and_private_file() {
        let dir = temp_dir();
        let path = dir.join("nested").join("audit.jsonl");
        let log = AuditLog::open(&path).unwrap();
        assert!(log.path().exists());
        #[cfg(unix)]
        {
            let mode = fs::metadata(log.path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_appends_write_whole_lines() {
        let dir = temp_dir();
        let log = Arc::new(AuditLog::open(dir.join("audit.jsonl")).unwrap());
        let mut handles = Vec::new();
        for thread_idx in 0..8u64 {
            let log = Arc::clone(&log);
            handles.push(thread::spawn(move || {
                for i in 0..50u64 {
                    let call_id = thread_idx * 100 + i;
                    log.append(&record(call_id, Phase::Start, call_id)).unwrap();
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        let content = fs::read_to_string(log.path()).unwrap();
        let lines: Vec<&str> = content.lines().collect();
        assert_eq!(lines.len(), 400);
        for line in &lines {
            let parsed: AuditRecord = serde_json::from_str(line).unwrap();
            assert_eq!(parsed.phase, Phase::Start);
        }
        let entries = log.recent(1000).unwrap();
        assert_eq!(entries.len(), 400);
        assert!(entries.iter().all(|e| e.outcome == "unfinished"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recent_merges_start_and_end_newest_first() {
        let dir = temp_dir();
        let log = AuditLog::open(dir.join("audit.jsonl")).unwrap();
        let mut start = record(1, Phase::Start, 100);
        start.decision = "allowed_once".into();
        start.target = "Sign in".into();
        log.append(&start).unwrap();
        let mut end = record(1, Phase::End, 200);
        end.outcome = "ok".into();
        log.append(&end).unwrap();
        log.append(&record(2, Phase::Start, 300)).unwrap();
        log.append(&record(3, Phase::Start, 150)).unwrap();

        let entries = log.recent(10).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].outcome, "unfinished");
        assert_eq!(entries[0].time_ms, 300);
        let merged = entries.iter().find(|e| e.time_ms == 100).unwrap();
        assert_eq!(merged.decision, "allowed_once");
        assert_eq!(merged.target, "Sign in");
        assert_eq!(merged.outcome, "ok");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn damaged_line_is_skipped() {
        let dir = temp_dir();
        let log = AuditLog::open(dir.join("audit.jsonl")).unwrap();
        log.append(&record(1, Phase::Start, 100)).unwrap();
        log.append(&record(2, Phase::Start, 200)).unwrap();
        let mut content = fs::read_to_string(log.path()).unwrap();
        content.push_str("{\"time_ms\":300,\"call_id\":3");
        fs::write(log.path(), content).unwrap();
        let entries = log.recent(10).unwrap();
        assert_eq!(entries.len(), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn restart_does_not_join_old_start_with_new_end() {
        let dir = temp_dir();
        let path = dir.join("audit.jsonl");
        let log = AuditLog::open(&path).unwrap();
        log.append(&record(1, Phase::Start, 100)).unwrap();
        drop(log);

        let log = AuditLog::open(&path).unwrap();
        let mut new_start = record(1, Phase::Start, 500);
        new_start.tab_title = "New run".into();
        log.append(&new_start).unwrap();
        let mut new_end = record(1, Phase::End, 600);
        new_end.outcome = "ok".into();
        log.append(&new_end).unwrap();

        let entries = log.recent(10).unwrap();
        assert_eq!(entries.len(), 2);
        let unfinished = entries.iter().find(|e| e.outcome == "unfinished").unwrap();
        assert_eq!(unfinished.time_ms, 100);
        let joined = entries.iter().find(|e| e.outcome == "ok").unwrap();
        assert_eq!(joined.time_ms, 500);
        assert_eq!(joined.tab, "New run");
        let _ = fs::remove_dir_all(&dir);
    }

    fn pad_over_cap(path: &Path) {
        let mut padded = fs::read(path).unwrap();
        padded.extend_from_slice(&vec![b'x'; MAX_FILE_BYTES as usize + 10]);
        padded.push(b'\n');
        fs::write(path, padded).unwrap();
    }

    #[test]
    fn rotates_at_limit_keeping_one_older_file() {
        let dir = temp_dir();
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("audit.jsonl");
        // Pad past the cap so the first append rotates the file.
        fs::write(
            &path,
            format!("{}\n", "x".repeat(MAX_FILE_BYTES as usize + 10)),
        )
        .unwrap();
        let log = AuditLog::open(&path).unwrap();
        log.append(&record(1, Phase::Start, 100)).unwrap();
        let rotated = rotated_path(&path);
        assert!(rotated.exists(), "expected audit.1.jsonl after rotation");
        assert_eq!(log.recent(10).unwrap().len(), 1);

        // Two more capped rounds: the second rotation replaces the older file,
        // so the first record falls off while the last two remain readable.
        drop(log);
        pad_over_cap(&path);
        let log = AuditLog::open(&path).unwrap();
        log.append(&record(2, Phase::Start, 200)).unwrap();
        drop(log);
        pad_over_cap(&path);
        let log = AuditLog::open(&path).unwrap();
        log.append(&record(3, Phase::Start, 300)).unwrap();
        let entries = log.recent(10).unwrap();
        assert!(entries.iter().any(|e| e.time_ms == 200));
        assert!(entries.iter().any(|e| e.time_ms == 300));
        assert!(!entries.iter().any(|e| e.time_ms == 100));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_cleans_title_target_and_host() {
        let dir = temp_dir();
        let log = AuditLog::open(dir.join("audit.jsonl")).unwrap();
        let mut r = record(1, Phase::Start, 100);
        r.tab_title = "A".repeat(100);
        r.target = "B".repeat(100);
        r.host = "https://user:secret@example.com/path?q=token#frag".into();
        log.append(&r).unwrap();
        let entries = log.recent(10).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].host, "example.com");
        assert!(entries[0].tab.chars().count() <= 61);
        assert!(entries[0].target.chars().count() <= 61);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_cannot_evict_changing_records_across_rotation() {
        let dir = temp_dir();
        let path = dir.join("audit.jsonl");
        let log = AuditLog::open(&path).unwrap();
        #[cfg(unix)]
        {
            let reads_mode = fs::metadata(log.reads_path()).unwrap().permissions().mode() & 0o777;
            assert_eq!(reads_mode, 0o600);
        }

        // Write one changing record.
        let mut click = record(1, Phase::Start, 100);
        click.action = "click".into();
        click.target = "Pay".into();
        log.append(&click).unwrap();
        let mut click_end = record(1, Phase::End, 110);
        click_end.action = "click".into();
        click_end.outcome = "ok".into();
        log.append(&click_end).unwrap();

        // Rotate audit-reads.jsonl three times with read records.
        drop(log);
        for round in 0..3u64 {
            pad_over_cap(&reads_path(&path));
            let reopened = AuditLog::open(&path).unwrap();
            let mut snap = record(100 + round, Phase::Start, 1000 + round * 10);
            snap.action = "snapshot".into();
            reopened.append(&snap).unwrap();
            let mut snap_end = record(100 + round, Phase::End, 1005 + round * 10);
            snap_end.action = "snapshot".into();
            snap_end.outcome = "ok".into();
            reopened.append(&snap_end).unwrap();
        }
        let log = AuditLog::open(&path).unwrap();
        assert!(rotated_path(log.reads_path()).exists());
        assert!(!rotated_path(log.path()).exists());
        let entries = log.recent(20).unwrap();
        assert!(
            entries
                .iter()
                .any(|e| e.action == "click" && e.target == "Pay"),
            "changing record must survive multiple read rotations: {entries:?}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recent_caps_reads_at_one_third_when_changing_can_fill_rest() {
        let dir = temp_dir();
        let log = AuditLog::open(dir.join("audit.jsonl")).unwrap();

        // 25 older changing actions (time 1..=25) and 25 newer reads (time 101..=125).
        for i in 1..=25u64 {
            let mut s = record(i, Phase::Start, i);
            s.action = "click".into();
            log.append(&s).unwrap();
            let mut e = record(i, Phase::End, i);
            e.action = "click".into();
            e.outcome = "ok".into();
            log.append(&e).unwrap();
        }
        for i in 1..=25u64 {
            let id = 100 + i;
            let mut s = record(id, Phase::Start, id);
            s.action = "snapshot".into();
            log.append(&s).unwrap();
            let mut e = record(id, Phase::End, id);
            e.action = "snapshot".into();
            e.outcome = "ok".into();
            log.append(&e).unwrap();
        }

        // For n=30, reads are capped at 30 / 3 = 10 so 20 changing actions remain.
        let entries = log.recent(30).unwrap();
        assert_eq!(entries.len(), 30);
        let read_count = entries.iter().filter(|e| e.action == "snapshot").count();
        let change_count = entries.iter().filter(|e| e.action == "click").count();
        assert_eq!(read_count, 10);
        assert_eq!(change_count, 20);
        assert!(entries.windows(2).all(|w| w[0].time_ms >= w[1].time_ms));
        let _ = fs::remove_dir_all(&dir);
    }
}
