//! Compact session metadata index.
//!
//! Session JSON files remain authoritative. The index stores [`SessionSnapshot`]
//! fields only so listing and latest-session selection do not deserialize every
//! conversation.

use nca_common::session::{SessionMeta, SessionSnapshot};
use nca_common::todo::AgentTodo;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

const INDEX_VERSION: u32 = 4;
const INDEX_FILE: &str = "sessions.idx";
const LOCK_FILE: &str = "sessions.idx.lock";

/// A stamp proves nothing about a write that lands within the clock step in which it was taken.
/// Rows read this soon after their file changed are read again next time. Git treats its index
/// the same way: <https://git-scm.com/docs/racy-git>.
const SETTLE_NS: u64 = 20_000_000;

/// Derived data, kept by readers: a save never touches it, and the next listing reads again only
/// the files that changed. Losing it costs one full listing.
#[derive(Debug, Default, Serialize, Deserialize)]
struct SessionIndexFile {
    version: u32,
    rows: Vec<IndexRow>,
}

#[derive(Debug, Serialize, Deserialize)]
struct IndexRow {
    id: String,
    stamp: FileStamp,
    settled: bool,
    /// `None` when the session file could not be read. Boxed so that rows are cheap to move.
    snapshot: Option<Box<SessionSnapshot>>,
}

/// The change time cannot be set by a program, so a file with the same stamp was not written to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct FileStamp {
    inode: u64,
    len: u64,
    modified_ns: u64,
    changed_ns: u64,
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

/// Snapshots of every saved session, newest first, and the ids of files that cannot be read.
pub fn load_snapshots(sessions_dir: &Path) -> Result<(Vec<SessionSnapshot>, Vec<String>), String> {
    let mut snapshots = Vec::new();
    let mut unreadable = Vec::new();
    for row in current_rows(sessions_dir)? {
        match row.snapshot {
            Some(snapshot) => snapshots.push(snapshot),
            None => unreadable.push(row.id),
        }
    }
    snapshots.sort_by(|left, right| {
        right
            .updated_at
            .cmp(&left.updated_at)
            .then_with(|| left.id.cmp(&right.id))
    });
    unreadable.sort();
    Ok((snapshots.into_iter().map(|row| *row).collect(), unreadable))
}

/// Latest session id by `updated_at`.
pub fn latest_session_id(sessions_dir: &Path) -> Result<Option<String>, String> {
    Ok(current_rows(sessions_dir)?
        .into_iter()
        .filter_map(|row| row.snapshot)
        .max_by(|left, right| {
            left.updated_at
                .cmp(&right.updated_at)
                .then_with(|| right.id.cmp(&left.id))
        })
        .map(|snapshot| snapshot.id))
}

/// One row per session file, reading only the files whose stamp differs from the index.
fn current_rows(sessions_dir: &Path) -> Result<Vec<IndexRow>, String> {
    if !sessions_dir.exists() {
        return Ok(Vec::new());
    }
    // Without the lock (a read-only directory) the index can still be used, just not updated.
    let guard = IndexLock::acquire(sessions_dir);
    let mut known: HashMap<String, IndexRow> = read_index(sessions_dir)
        .into_iter()
        .flat_map(|index| index.rows)
        .map(|row| (row.id.clone(), row))
        .collect();
    let mut rows = Vec::with_capacity(known.len());
    let mut changed = false;
    for entry in fs::read_dir(sessions_dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let Some(id) = session_id_of(&entry.file_name()) else {
            continue;
        };
        // The stamp is taken before the file is read, so a write in between shows up next time.
        let now = nanos(SystemTime::now());
        let Some(stamp) = file_stamp(&entry) else {
            // A dangling symlink or a file whose metadata cannot be read is still a
            // session entry. Report it as unreadable instead of dropping the id.
            changed = true;
            rows.push(IndexRow {
                snapshot: None,
                settled: true,
                id,
                stamp: FileStamp {
                    inode: 0,
                    len: 0,
                    modified_ns: 0,
                    changed_ns: 0,
                },
            });
            continue;
        };
        match known.remove(&id) {
            Some(row) if row.settled && row.stamp == stamp => rows.push(row),
            _ => {
                changed = true;
                rows.push(IndexRow {
                    snapshot: read_snapshot_file(&entry.path()).ok().map(Box::new),
                    settled: stamp.modified_ns.max(stamp.changed_ns) + SETTLE_NS < now,
                    id,
                    stamp,
                });
            }
        }
    }
    // What is left in `known` belongs to deleted sessions.
    if (changed || !known.is_empty()) && guard.is_ok() {
        // The session files are the truth. A failed index write only makes the next listing slower.
        let _ = write_index(sessions_dir, &rows);
    }
    Ok(rows)
}

fn write_index(sessions_dir: &Path, rows: &[IndexRow]) -> Result<(), String> {
    #[derive(Serialize)]
    struct Borrowed<'a> {
        version: u32,
        rows: &'a [IndexRow],
    }
    let json = serde_json::to_vec(&Borrowed {
        version: INDEX_VERSION,
        rows,
    })
    .map_err(|e| e.to_string())?;
    atomic_write(&sessions_dir.join(INDEX_FILE), &json)
}

fn read_index(sessions_dir: &Path) -> Option<SessionIndexFile> {
    let json = fs::read(sessions_dir.join(INDEX_FILE)).ok()?;
    serde_json::from_slice(&json)
        .ok()
        .filter(|index: &SessionIndexFile| index.version == INDEX_VERSION)
}

fn nanos(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |elapsed| {
        u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
    })
}

fn file_stamp(entry: &fs::DirEntry) -> Option<FileStamp> {
    let mut meta = entry.metadata().ok()?;
    if meta.file_type().is_symlink() {
        meta = fs::metadata(entry.path()).ok()?;
    }
    let modified_ns = nanos(meta.modified().ok()?);
    #[cfg(unix)]
    let (inode, changed_ns) = {
        use std::os::unix::fs::MetadataExt;
        let seconds = u64::try_from(meta.ctime()).unwrap_or(0);
        let nanos = u64::try_from(meta.ctime_nsec()).unwrap_or(0);
        (
            meta.ino(),
            seconds.saturating_mul(1_000_000_000).saturating_add(nanos),
        )
    };
    #[cfg(not(unix))]
    let (inode, changed_ns) = (0, modified_ns);
    Some(FileStamp {
        inode,
        len: meta.len(),
        modified_ns,
        changed_ns,
    })
}

fn session_id_of(file_name: &std::ffi::OsStr) -> Option<String> {
    let id = file_name.to_str()?.strip_suffix(".json")?;
    (!id.is_empty()).then(|| id.to_string())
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
        ids.extend(session_id_of(&entry.file_name()));
    }
    Ok(ids)
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let tmp = unique_tmp_path(path);
    // No fsync: a torn index fails to parse and is rebuilt.
    fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        e.to_string()
    })?;
    Ok(())
}

fn unique_tmp_path(path: &Path) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("index");
    path.with_file_name(format!(
        "{name}.tmp.{}.{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ))
}

struct IndexLock {
    file: File,
}

impl IndexLock {
    fn acquire(sessions_dir: &Path) -> Result<Self, String> {
        if !sessions_dir.exists() {
            fs::create_dir_all(sessions_dir).map_err(|e| e.to_string())?;
        }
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
                Err(error) if error.raw_os_error() == Some(32) => {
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
    fn new_and_deleted_sessions_show_up_without_index_updates() {
        let dir = tempfile::tempdir().unwrap();
        write_session(dir.path(), "a", 10);
        assert_eq!(latest_session_id(dir.path()).unwrap().as_deref(), Some("a"));
        write_session(dir.path(), "b", 30);
        assert_eq!(latest_session_id(dir.path()).unwrap().as_deref(), Some("b"));
        fs::remove_file(dir.path().join("b.json")).unwrap();
        assert_eq!(latest_session_id(dir.path()).unwrap().as_deref(), Some("a"));
        assert_eq!(load_snapshots(dir.path()).unwrap().0.len(), 1);
    }

    #[test]
    fn only_changed_files_are_read_again() {
        let dir = tempfile::tempdir().unwrap();
        for index in 0..20 {
            write_session(dir.path(), &format!("s{index}"), index);
        }
        std::thread::sleep(std::time::Duration::from_nanos(2 * SETTLE_NS));
        load_snapshots(dir.path()).unwrap();
        let rows = read_index(dir.path()).unwrap().rows;
        assert!(rows.iter().all(|row| row.settled));

        // Mark every row so that a row taken from the index can be told from one read again.
        let mut marked = rows;
        for row in &mut marked {
            row.snapshot.as_mut().unwrap().title = Some("from the index".into());
        }
        write_index(dir.path(), &marked).unwrap();
        write_session(dir.path(), "s7", 700);
        let (snapshots, _) = load_snapshots(dir.path()).unwrap();
        assert_eq!(snapshots[0].id, "s7");
        assert_eq!(snapshots[0].title, None);
        assert!(
            snapshots[1..]
                .iter()
                .all(|snapshot| snapshot.title.is_some())
        );
    }

    /// Same length, same inode, modification time put back: only the change time differs.
    #[cfg(unix)]
    #[test]
    fn edit_that_keeps_length_and_modification_time_is_seen() {
        let dir = tempfile::tempdir().unwrap();
        write_session(dir.path(), "chat", 10);
        let path = dir.path().join("chat.json");
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_nanos(2 * SETTLE_NS));
        load_snapshots(dir.path()).unwrap();
        // The cost sits behind the messages, far outside any fixed-size prefix.
        let edited = fs::read_to_string(&path)
            .unwrap()
            .replace("\"total_output_tokens\":2", "\"total_output_tokens\":9");
        fs::write(&path, edited).unwrap();
        File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        assert_eq!(
            load_snapshots(dir.path()).unwrap().0[0].total_output_tokens,
            9
        );
    }

    /// Edits that land in the same clock step as the listing before them.
    #[test]
    fn rapid_edits_are_never_missed() {
        let dir = tempfile::tempdir().unwrap();
        for round in 0..300 {
            write_session(dir.path(), "chat", 100 + round % 800);
            let (snapshots, _) = load_snapshots(dir.path()).unwrap();
            assert_eq!(snapshots[0].updated_at.timestamp(), 100 + round % 800);
        }
    }

    #[test]
    fn in_place_session_edit_rebuilds_the_index() {
        let dir = tempfile::tempdir().unwrap();
        write_session(dir.path(), "chat", 10);
        let (before, _) = load_snapshots(dir.path()).unwrap();
        assert_eq!(before[0].session_summary.as_deref(), Some("summary chat"));

        write_session(dir.path(), "chat", 40);
        let (after, _) = load_snapshots(dir.path()).unwrap();
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].updated_at.timestamp(), 40);
        assert_eq!(
            latest_session_id(dir.path()).unwrap().as_deref(),
            Some("chat")
        );
    }

    #[test]
    fn failed_index_write_does_not_hide_session_files() {
        let dir = tempfile::tempdir().unwrap();
        write_session(dir.path(), "chat", 10);
        fs::write(dir.path().join(INDEX_FILE), "{not-an-index").unwrap();
        let (snapshots, unreadable) = load_snapshots(dir.path()).unwrap();
        assert!(unreadable.is_empty());
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].id, "chat");
    }

    #[cfg(unix)]
    #[test]
    fn dangling_session_symlink_is_reported_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        write_session(dir.path(), "good", 10);
        std::os::unix::fs::symlink(
            dir.path().join("missing.json"),
            dir.path().join("gone.json"),
        )
        .unwrap();
        let (snapshots, unreadable) = load_snapshots(dir.path()).unwrap();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(unreadable, vec!["gone".to_string()]);
        let (_, again) = load_snapshots(dir.path()).unwrap();
        assert_eq!(again, vec!["gone".to_string()]);
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_session_file_does_not_disable_the_index() {
        let dir = tempfile::tempdir().unwrap();
        write_session(dir.path(), "good", 10);
        fs::write(dir.path().join("bad.json"), "{not json").unwrap();
        let (first, unreadable) = load_snapshots(dir.path()).unwrap();
        assert_eq!(first.len(), 1);
        assert_eq!(unreadable, vec!["bad".to_string()]);
        let (second, unreadable_again) = load_snapshots(dir.path()).unwrap();
        assert_eq!(second.len(), 1);
        assert_eq!(unreadable_again, vec!["bad".to_string()]);
        assert!(dir.path().join(INDEX_FILE).is_file());
    }

    #[cfg(unix)]
    #[test]
    fn read_only_listing_succeeds_without_writing_the_index() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        write_session(dir.path(), "chat", 10);
        let mut perms = fs::metadata(dir.path()).unwrap().permissions();
        perms.set_mode(0o555);
        fs::set_permissions(dir.path(), perms).unwrap();

        let listed = load_snapshots(dir.path());
        let latest = latest_session_id(dir.path());

        let mut restore = fs::metadata(dir.path()).unwrap().permissions();
        restore.set_mode(0o755);
        fs::set_permissions(dir.path(), restore).unwrap();

        let (snapshots, _) = listed.unwrap();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(latest.unwrap().as_deref(), Some("chat"));
        assert!(!dir.path().join(INDEX_FILE).exists());
    }
}
