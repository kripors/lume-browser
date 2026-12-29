//! Append-only audit log (S-10).
//!
//! One JSON object per line in a private (0600) file, one write per record.
//! Fields are cleaned here, so no typed text, URL path/query or token lands on
//! disk. The file rotates at 5 MB to `audit.1.jsonl`, keeping one older file.
//! Plan 05-03 connects this module to the permission gate and the panel.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use super::bridge::{card_host, clean_title};

pub const MAX_FILE_BYTES: u64 = 5 * 1024 * 1024;
const MAX_LABEL_CHARS: usize = 60;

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
fn clean_host(raw: &str) -> String {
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

fn rotated_path(path: &Path) -> PathBuf {
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("audit");
    let name = match path.extension().and_then(|e| e.to_str()) {
        Some(ext) => format!("{stem}.1.{ext}"),
        None => format!("{stem}.1"),
    };
    path.with_file_name(name)
}

fn open_append(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(path)
}

pub struct AuditLog {
    path: PathBuf,
    file: Mutex<File>,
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
        let file = open_append(&path)?;
        Ok(Self {
            path,
            file: Mutex::new(file),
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

    /// One JSON line, one write. Rotates to `audit.1.jsonl` at the size cap.
    pub fn append(&self, record: &AuditRecord) -> io::Result<()> {
        #[cfg(test)]
        if self.fail_writes.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "injected audit write failure",
            ));
        }
        let mut line = serde_json::to_vec(&record.cleaned())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        line.push(b'\n');
        let mut file = self.file.lock().unwrap_or_else(|e| e.into_inner());
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        if len > 0 && len + line.len() as u64 > MAX_FILE_BYTES {
            fs::rename(&self.path, rotated_path(&self.path))?;
            *file = open_append(&self.path)?;
        }
        file.write_all(&line)
    }

    /// Newest first. Start and end records pair by call id (LIFO, so records
    /// from a previous run with the same ids are not joined to a new run).
    /// A start without an end becomes `unfinished`. Damaged lines are skipped.
    pub fn recent(&self, limit: usize) -> io::Result<Vec<AuditEntry>> {
        let _guard = self.file.lock().unwrap_or_else(|e| e.into_inner());
        let records = self.read_records()?;
        let mut pending: HashMap<u64, Vec<AuditRecord>> = HashMap::new();
        let mut entries: Vec<AuditEntry> = Vec::new();
        for record in records {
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
        for start in pending.into_values().flatten() {
            entries.push(entry_from(start, "unfinished"));
        }
        entries.sort_by_key(|a| std::cmp::Reverse(a.time_ms));
        entries.truncate(limit);
        Ok(entries)
    }

    fn read_records(&self) -> io::Result<Vec<AuditRecord>> {
        let mut out = Vec::new();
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
                if let Ok(record) = serde_json::from_slice::<AuditRecord>(raw) {
                    out.push(record);
                }
            }
        }
        Ok(out)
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
        assert!(path.exists());
        let mode = fs::metadata(log.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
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
}
