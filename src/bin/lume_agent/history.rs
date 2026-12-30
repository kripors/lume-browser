//! Session history: only user and assistant text, atomic 0600 files.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

const MAX_HISTORY_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredMessage {
    pub role: String,
    pub text: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct HistoryFile {
    messages: Vec<StoredMessage>,
}

/// Validate a resume id and produce its canonical path-safe form.
pub fn canonical_session_id(raw: &str) -> Option<String> {
    if raw.is_empty() || raw.len() > 64 {
        return None;
    }
    Uuid::parse_str(raw).ok().map(|u| u.to_string())
}

pub fn session_path(sessions_dir: &Path, session_id: &str) -> Option<PathBuf> {
    let id = canonical_session_id(session_id)?;
    Some(sessions_dir.join(format!("{id}.json")))
}

pub fn prepare_dir(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub fn load(sessions_dir: &Path, session_id: &str) -> Result<Vec<StoredMessage>, String> {
    let path = session_path(sessions_dir, session_id)
        .ok_or_else(|| "That conversation could not be reopened.".to_string())?;
    let meta =
        fs::symlink_metadata(&path).map_err(|_| "That conversation could not be reopened.")?;
    if !meta.is_file() || meta.len() > MAX_HISTORY_BYTES {
        return Err("That conversation could not be reopened.".into());
    }
    let raw = fs::read_to_string(&path).map_err(|_| "That conversation could not be reopened.")?;
    let file: HistoryFile =
        serde_json::from_str(&raw).map_err(|_| "That conversation could not be reopened.")?;
    if file
        .messages
        .iter()
        .any(|m| !matches!(m.role.as_str(), "user" | "assistant"))
    {
        return Err("That conversation could not be reopened.".into());
    }
    Ok(file.messages)
}

pub fn save(
    sessions_dir: &Path,
    session_id: &str,
    messages: &[StoredMessage],
) -> std::io::Result<()> {
    let path = session_path(sessions_dir, session_id)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "bad session id"))?;
    prepare_dir(sessions_dir)?;
    // Drop the oldest messages until the file can be read back.
    let mut file = HistoryFile {
        messages: messages.to_vec(),
    };
    let mut body = serde_json::to_vec(&file)?;
    while body.len() as u64 > MAX_HISTORY_BYTES && !file.messages.is_empty() {
        file.messages.drain(..file.messages.len().div_ceil(4));
        body = serde_json::to_vec(&file)?;
    }
    let tmp = sessions_dir.join(format!(".tmp-{}-{}", Uuid::new_v4(), std::process::id()));
    let write_result = (|| -> std::io::Result<()> {
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut file = opts.open(&tmp)?;
        file.write_all(&body)?;
        file.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        drop(file);
        fs::rename(&tmp, &path)?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bad_resume_ids_are_rejected() {
        for bad in ["../x", "../../etc/passwd", "", "not-a-uuid", "8675309"] {
            assert!(canonical_session_id(bad).is_none(), "{bad}");
            assert!(session_path(Path::new("/tmp/s"), bad).is_none(), "{bad}");
        }
        assert!(canonical_session_id("550e8400-e29b-41d4-a716-446655440000").is_some());
    }

    #[test]
    fn a_huge_history_keeps_its_newest_part() {
        let dir = std::env::temp_dir().join(format!("lume-agent-hist-{}", Uuid::new_v4()));
        let id = Uuid::new_v4().to_string();
        let msgs: Vec<_> = (0..12)
            .map(|i| StoredMessage {
                role: "assistant".into(),
                text: format!("{i}{}", "x".repeat(1_000_000)),
            })
            .collect();
        save(&dir, &id, &msgs).unwrap();
        let back = load(&dir, &id).unwrap();
        assert!(back.len() < 12);
        assert_eq!(back.last(), msgs.last());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn saves_only_messages_with_private_modes() {
        let dir = std::env::temp_dir().join(format!("lume-agent-hist-{}", Uuid::new_v4()));
        let id = Uuid::new_v4().to_string();
        let msgs = vec![StoredMessage {
            role: "user".into(),
            text: "hi".into(),
        }];
        save(&dir, &id, &msgs).unwrap();
        let path = session_path(&dir, &id).unwrap();
        let raw = fs::read_to_string(&path).unwrap();
        assert!(raw.contains("hi"));
        assert_eq!(load(&dir, &id).unwrap(), msgs);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        let _ = fs::remove_dir_all(dir);
    }
}
