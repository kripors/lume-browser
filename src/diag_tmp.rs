//! TEMPORARY diagnostic logger for win-agent-smoke branch ONLY (06.3-03E).
//! Must never be merged into fase63-windows-agente or main.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

static LOG_FILE: OnceLock<Option<Mutex<File>>> = OnceLock::new();
static CMD_SEQ: AtomicU64 = AtomicU64::new(1);
static LOOP_SEQ: AtomicU64 = AtomicU64::new(0);

pub fn ms_now() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

pub fn next_cmd_id() -> u64 {
    CMD_SEQ.fetch_add(1, Ordering::Relaxed)
}

pub fn next_loop_seq() -> u64 {
    LOOP_SEQ.fetch_add(1, Ordering::Relaxed) + 1
}

pub fn current_loop_seq() -> u64 {
    LOOP_SEQ.load(Ordering::Relaxed)
}

pub fn log(msg: impl AsRef<str>) {
    let slot = LOG_FILE.get_or_init(|| {
        let path = std::env::var_os("LUME_DIAG_LOG")?;
        let f = OpenOptions::new().create(true).append(true).open(path).ok()?;
        Some(Mutex::new(f))
    });
    if let Some(m) = slot
        && let Ok(mut f) = m.lock()
    {
        let _ = writeln!(f, "{} {}", ms_now(), msg.as_ref());
        let _ = f.flush();
    }
}
