//! Compact session metadata index.
//!
//! Session JSON files remain authoritative. The index stores [`SessionSnapshot`]
//! fields only so listing and latest-session selection do not deserialize every
//! conversation.

use nca_common::session::{SessionMeta, SessionSnapshot};
use nca_common::todo::AgentTodo;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

const INDEX_VERSION: u32 = 2;
const INDEX_FILE: &str = "sessions.idx";
const LATEST_FILE: &str = "latest.idx";
const LOCK_FILE: &str = "sessions.idx.lock";

/// On-disk index of session snapshots, ordered by the writer.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SessionIndexFile {
    version: u32,
    file_count: usize,
    sessions: Vec<SessionSnapshot>,
    #[serde(default)]
    unreadable: Vec<String>,
    #[serde(default)]
    stamps: Vec<FileStamp>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct FileStamp {
    id: String,
    modified_ns: u128,
    len: u64,
}

/// Snapshot fields read from a session file without building `messages`.
#[derive(Debug, Deserialize)]
struct SavedSnapshot {
    meta: SessionMeta,
    #[serde(default)]
    total_input_tokens: u64,
    #[serde(default)]
    total_output_tokens: u64,
    #[serde(default)]
    estimated_cost_usd: f64,
    #[serde(default)]
    todos: Vec<AgentTodo>,
}

impl SavedSnapshot {
    fn into_snapshot(self) -> SessionSnapshot {
        SessionSnapshot {
            id: self.meta.id,
            created_at: self.meta.created_at,
            updated_at: self.meta.updated_at,
            workspace: self.meta.workspace,
            model: self.meta.model,
            status: self.meta.status,
            pid: self.meta.pid,
            socket_path: self.meta.socket_path,
            worktree_path: self.meta.worktree_path,
            branch: self.meta.branch,
            base_branch: self.meta.base_branch,
            parent_session_id: self.meta.parent_session_id,
            child_session_ids: self.meta.child_session_ids,
            inherited_summary: self.meta.inherited_summary,
            spawn_reason: self.meta.spawn_reason,
            session_summary: self.meta.session_summary,
            title: self.meta.title,
            orchestration: self.meta.orchestration,
            total_input_tokens: self.total_input_tokens,
            total_output_tokens: self.total_output_tokens,
            estimated_cost_usd: self.estimated_cost_usd,
            todos: self.todos,
        }
    }
}

/// Read one session file into a snapshot without allocating the conversation.
pub fn read_snapshot_file(path: &Path) -> Result<SessionSnapshot, String> {
    let json = fs::read_to_string(path).map_err(|e| e.to_string())?;
    let saved: SavedSnapshot = serde_json::from_str(&json).map_err(|e| e.to_string())?;
    Ok(saved.into_snapshot())
}

/// Load snapshots from the index, rebuilding when the index is missing or stale.
pub fn load_snapshots(sessions_dir: &Path) -> Result<(Vec<SessionSnapshot>, Vec<String>), String> {
    if !sessions_dir.exists() {
        return Ok((Vec::new(), Vec::new()));
    }
    let _guard = IndexLock::acquire(sessions_dir)?;
    load_snapshots_locked(sessions_dir)
}

/// Latest session id by `updated_at`, using the index when it is valid.
pub fn latest_session_id(sessions_dir: &Path) -> Result<Option<String>, String> {
    if !sessions_dir.exists() {
        return Ok(None);
    }
    let _guard = IndexLock::acquire(sessions_dir)?;
    let ids = list_session_ids(sessions_dir)?;
    if let Some(index) = read_index(sessions_dir)
        && index_is_fresh(sessions_dir, &index, &ids)
        && let Some(id) = read_latest_pointer(sessions_dir)
        && newest_id(&index.sessions).as_deref() == Some(id.as_str())
        && sessions_dir.join(format!("{id}.json")).is_file()
    {
        return Ok(Some(id));
    }
    let (snapshots, _) = load_snapshots_locked(sessions_dir)?;
    Ok(newest_id(&snapshots))
}

/// Record or replace one snapshot after a successful session save.
pub fn upsert_snapshot(sessions_dir: &Path, snapshot: SessionSnapshot) -> Result<(), String> {
    fs::create_dir_all(sessions_dir).map_err(|e| e.to_string())?;
    let _guard = IndexLock::acquire(sessions_dir)?;
    let (mut snapshots, mut unreadable) = load_snapshots_locked(sessions_dir)?;
    unreadable.retain(|id| id != &snapshot.id);
    if let Some(existing) = snapshots.iter_mut().find(|item| item.id == snapshot.id) {
        *existing = snapshot.clone();
    } else {
        snapshots.push(snapshot.clone());
    }
    snapshots.sort_by(|left, right| {
        right
            .updated_at
            .cmp(&left.updated_at)
            .then_with(|| left.id.cmp(&right.id))
    });
    write_index_locked(sessions_dir, &snapshots, &unreadable)?;
    match newest_id(&snapshots) {
        Some(id) => write_latest_locked(sessions_dir, &id)?,
        None => {
            let _ = fs::remove_file(sessions_dir.join(LATEST_FILE));
        }
    }
    Ok(())
}

/// Drop one session from the index after delete.
pub fn remove_snapshot(sessions_dir: &Path, session_id: &str) -> Result<(), String> {
    if !sessions_dir.exists() {
        return Ok(());
    }
    let _guard = IndexLock::acquire(sessions_dir)?;
    let (mut snapshots, mut unreadable) = load_snapshots_locked(sessions_dir)?;
    snapshots.retain(|item| item.id != session_id);
    unreadable.retain(|id| id != session_id);
    write_index_locked(sessions_dir, &snapshots, &unreadable)?;
    if read_latest_pointer(sessions_dir).as_deref() == Some(session_id) {
        match newest_id(&snapshots) {
            Some(id) => write_latest_locked(sessions_dir, &id)?,
            None => {
                let _ = fs::remove_file(sessions_dir.join(LATEST_FILE));
            }
        }
    }
    Ok(())
}

fn load_snapshots_locked(
    sessions_dir: &Path,
) -> Result<(Vec<SessionSnapshot>, Vec<String>), String> {
    let ids = list_session_ids(sessions_dir)?;
    if let Some(index) = read_index(sessions_dir)
        && index_is_fresh(sessions_dir, &index, &ids)
    {
        return Ok((index.sessions, index.unreadable));
    }
    rebuild_locked(sessions_dir, &ids)
}

fn rebuild_locked(
    sessions_dir: &Path,
    ids: &[String],
) -> Result<(Vec<SessionSnapshot>, Vec<String>), String> {
    let mut snapshots = Vec::with_capacity(ids.len());
    let mut unreadable = Vec::new();
    for id in ids {
        let path = sessions_dir.join(format!("{id}.json"));
        match read_snapshot_file(&path) {
            Ok(snapshot) => snapshots.push(snapshot),
            Err(_) => unreadable.push(id.clone()),
        }
    }
    snapshots.sort_by(|left, right| {
        right
            .updated_at
            .cmp(&left.updated_at)
            .then_with(|| left.id.cmp(&right.id))
    });
    write_index_locked(sessions_dir, &snapshots, &unreadable)?;
    if let Some(id) = newest_id(&snapshots) {
        write_latest_locked(sessions_dir, &id)?;
    }
    Ok((snapshots, unreadable))
}

fn write_index_locked(
    sessions_dir: &Path,
    snapshots: &[SessionSnapshot],
    unreadable: &[String],
) -> Result<(), String> {
    let file_count = list_session_ids(sessions_dir)?.len();
    let payload = SessionIndexFile {
        version: INDEX_VERSION,
        file_count,
        sessions: snapshots.to_vec(),
        unreadable: unreadable.to_vec(),
        stamps: collect_stamps(sessions_dir)?,
    };
    let json = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
    atomic_write(&sessions_dir.join(INDEX_FILE), &json)
}

fn write_latest_locked(sessions_dir: &Path, session_id: &str) -> Result<(), String> {
    atomic_write(&sessions_dir.join(LATEST_FILE), session_id.as_bytes())
}

fn read_latest_pointer(sessions_dir: &Path) -> Option<String> {
    let raw = fs::read_to_string(sessions_dir.join(LATEST_FILE)).ok()?;
    let id = raw.trim();
    if id.is_empty() {
        None
    } else {
        Some(id.to_string())
    }
}

fn read_index(sessions_dir: &Path) -> Option<SessionIndexFile> {
    let json = fs::read(sessions_dir.join(INDEX_FILE)).ok()?;
    serde_json::from_slice(&json).ok()
}

fn index_is_fresh(sessions_dir: &Path, index: &SessionIndexFile, ids: &[String]) -> bool {
    index.version == INDEX_VERSION
        && index.file_count == ids.len()
        && index.sessions.len() + index.unreadable.len() == ids.len()
        && stamps_match(sessions_dir, &index.stamps, ids)
}

fn collect_stamps(sessions_dir: &Path) -> Result<Vec<FileStamp>, String> {
    let mut stamps = Vec::new();
    for id in list_session_ids(sessions_dir)? {
        if let Some(stamp) = file_stamp(sessions_dir, &id) {
            stamps.push(stamp);
        }
    }
    stamps.sort_by(|left, right| left.id.cmp(&right.id));
    Ok(stamps)
}

fn stamps_match(sessions_dir: &Path, stamps: &[FileStamp], ids: &[String]) -> bool {
    if stamps.len() != ids.len() {
        return false;
    }
    let mut current = Vec::with_capacity(ids.len());
    for id in ids {
        let Some(stamp) = file_stamp(sessions_dir, id) else {
            return false;
        };
        current.push(stamp);
    }
    current.sort_by(|left, right| left.id.cmp(&right.id));
    current == stamps
}

fn file_stamp(sessions_dir: &Path, id: &str) -> Option<FileStamp> {
    let meta = fs::metadata(sessions_dir.join(format!("{id}.json"))).ok()?;
    let modified_ns = meta
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos();
    Some(FileStamp {
        id: id.to_string(),
        modified_ns,
        len: meta.len(),
    })
}

fn newest_id(snapshots: &[SessionSnapshot]) -> Option<String> {
    snapshots
        .iter()
        .max_by(|left, right| {
            left.updated_at
                .cmp(&right.updated_at)
                .then_with(|| right.id.cmp(&left.id))
        })
        .map(|snapshot| snapshot.id.clone())
}

/// Session ids from `*.json` files. Index files do not use that suffix.
pub fn list_session_ids(sessions_dir: &Path) -> Result<Vec<String>, String> {
    let mut ids = Vec::new();
    if !sessions_dir.exists() {
        return Ok(ids);
    }
    let entries = fs::read_dir(sessions_dir).map_err(|e| e.to_string())?;
    for entry in entries {
        let entry = entry.map_err(|e| e.to_string())?;
        if let Some(name) = entry.file_name().to_str()
            && let Some(id) = name.strip_suffix(".json")
            && !id.is_empty()
        {
            ids.push(id.to_string());
        }
    }
    Ok(ids)
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = path.with_extension("tmp");
    {
        let mut file = File::create(&tmp).map_err(|e| e.to_string())?;
        file.write_all(bytes).map_err(|e| e.to_string())?;
    }
    fs::rename(&tmp, path).map_err(|e| e.to_string())?;
    Ok(())
}

struct IndexLock {
    file: File,
}

impl IndexLock {
    fn acquire(sessions_dir: &Path) -> Result<Self, String> {
        fs::create_dir_all(sessions_dir).map_err(|e| e.to_string())?;
        let path = sessions_dir.join(LOCK_FILE);
        let file = open_lock_file(&path)?;
        lock_exclusive(&file)?;
        Ok(Self { file })
    }
}

impl Drop for IndexLock {
    fn drop(&mut self) {
        unlock_exclusive(&self.file);
    }
}

fn open_lock_file(path: &Path) -> Result<File, String> {
    let mut options = OpenOptions::new();
    options.create(true).write(true).truncate(false);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // share_mode 0 keeps the handle exclusive until it is dropped, including
        // after a crash. Retry briefly while another process holds the lock.
        options.share_mode(0);
        let start = std::time::Instant::now();
        loop {
            match options.open(path) {
                Ok(file) => return Ok(file),
                Err(error)
                    if error.kind() == io::ErrorKind::PermissionDenied
                        || error.raw_os_error() == Some(32) =>
                {
                    if start.elapsed() > std::time::Duration::from_secs(5) {
                        return Err(error.to_string());
                    }
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                Err(error) => return Err(error.to_string()),
            }
        }
    }
    #[cfg(not(windows))]
    {
        options.open(path).map_err(|e| e.to_string())
    }
}

fn lock_exclusive(file: &File) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc != 0 {
            return Err(io::Error::last_os_error().to_string());
        }
    }
    #[cfg(not(unix))]
    {
        let _ = file;
    }
    Ok(())
}

fn unlock_exclusive(file: &File) {
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        unsafe {
            libc::flock(file.as_raw_fd(), libc::LOCK_UN);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = file;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};
    use nca_common::session::{SessionState, SessionStatus};

    fn write_session(dir: &Path, id: &str, secs: i64) {
        let updated = Utc.timestamp_opt(secs, 0).unwrap();
        let state = SessionState {
            meta: SessionMeta {
                id: id.into(),
                created_at: updated,
                updated_at: updated,
                workspace: dir.to_path_buf(),
                model: "m".into(),
                status: SessionStatus::Completed,
                pid: None,
                socket_path: None,
                worktree_path: None,
                branch: None,
                base_branch: None,
                parent_session_id: None,
                child_session_ids: Vec::new(),
                inherited_summary: None,
                spawn_reason: None,
                session_summary: Some(format!("summary {id}")),
                title: None,
                orchestration: None,
            },
            messages: vec![nca_common::message::Message::user(
                "hello world ".repeat(50),
            )],
            total_input_tokens: 1,
            total_output_tokens: 2,
            estimated_cost_usd: 0.0,
            todos: Vec::new(),
        };
        fs::write(
            dir.join(format!("{id}.json")),
            serde_json::to_string(&state).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn rebuilds_from_session_files_and_selects_latest() {
        let dir = tempfile::tempdir().unwrap();
        write_session(dir.path(), "older", 10);
        write_session(dir.path(), "newer", 20);
        let (snapshots, unreadable) = load_snapshots(dir.path()).unwrap();
        assert!(unreadable.is_empty());
        assert_eq!(snapshots.len(), 2);
        assert_eq!(
            latest_session_id(dir.path()).unwrap().as_deref(),
            Some("newer")
        );
        assert!(dir.path().join(INDEX_FILE).is_file());
    }

    #[test]
    fn snapshot_read_skips_unreadable_files() {
        let dir = tempfile::tempdir().unwrap();
        write_session(dir.path(), "good", 10);
        fs::write(dir.path().join("bad.json"), "{not json").unwrap();
        let (snapshots, unreadable) = load_snapshots(dir.path()).unwrap();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(unreadable, vec!["bad".to_string()]);
    }

    #[test]
    fn upsert_and_delete_keep_latest_pointer() {
        let dir = tempfile::tempdir().unwrap();
        write_session(dir.path(), "a", 10);
        let snapshot = read_snapshot_file(&dir.path().join("a.json")).unwrap();
        upsert_snapshot(dir.path(), snapshot).unwrap();
        write_session(dir.path(), "b", 30);
        let snapshot = read_snapshot_file(&dir.path().join("b.json")).unwrap();
        upsert_snapshot(dir.path(), snapshot).unwrap();
        assert_eq!(latest_session_id(dir.path()).unwrap().as_deref(), Some("b"));
        fs::remove_file(dir.path().join("b.json")).unwrap();
        remove_snapshot(dir.path(), "b").unwrap();
        assert_eq!(latest_session_id(dir.path()).unwrap().as_deref(), Some("a"));
    }
}
