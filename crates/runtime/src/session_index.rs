//! Append-only session metadata index with a recent page.
//!
//! Session JSON files remain authoritative. Derived index data lives in a
//! sibling `<sessions>-index/` directory (never inside the sessions directory,
//! whose own stamp index writes would otherwise churn):
//!
//! - `log`: append-only framed records (`len`, CRC32, JSON row), one per
//!   change, last record per id wins, deletes are tombstones.
//! - `recent`: the newest 256 rows plus provenance (log stamp, directory
//!   stamp, and a digest of all session filenames/inodes) so a short listing
//!   can verify the page with per-row `stat`s instead of scanning every file.
//! - `lock`: flock serializing index writers.
//!
//! Losing or corrupting the index costs one full rebuild from the session
//! files; it is never required for correctness.

use nca_common::session::{SessionMeta, SessionSnapshot, SessionState};
use nca_common::todo::AgentTodo;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const INDEX_VERSION: u32 = 6;
const LOG_FILE: &str = "log";
const RECENT_FILE: &str = "recent";
const LOCK_FILE: &str = "lock";

/// Rows held on the `recent` page; short listings never need more.
pub const RECENT_PAGE_CAP: usize = 256;
/// At or above this many session files a full check scans on 4 threads.
const PARALLEL_THRESHOLD: usize = 2048;
const FRAME_HEADER_LEN: usize = 8;

/// A stamp proves nothing about a write that lands within the clock step in which it was taken.
/// Rows read this soon after their file changed are read again next time. Git treats its index
/// the same way: <https://git-scm.com/docs/racy-git>.
const SETTLE_NS: u64 = 20_000_000;

/// Index directory sibling to the sessions directory.
pub(crate) fn index_dir(sessions_dir: &Path) -> PathBuf {
    let mut name = sessions_dir
        .file_name()
        .map(|name| name.to_os_string())
        .unwrap_or_else(|| "sessions".into());
    name.push("-index");
    match sessions_dir.parent() {
        Some(parent) => parent.join(name),
        None => PathBuf::from(name),
    }
}

fn log_path(sessions_dir: &Path) -> PathBuf {
    index_dir(sessions_dir).join(LOG_FILE)
}

fn recent_path(sessions_dir: &Path) -> PathBuf {
    index_dir(sessions_dir).join(RECENT_FILE)
}

/// One session file's place in the index.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct IndexRow {
    id: String,
    stamp: FileStamp,
    settled: bool,
    /// `None` when the session file could not be read. Boxed so that rows are cheap to move.
    snapshot: Option<Box<SessionSnapshot>>,
}

/// The change time cannot be set by a program, so a file with the same stamp was not written to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct FileStamp {
    inode: u64,
    len: u64,
    modified_ns: u64,
    changed_ns: u64,
}

const ZERO_STAMP: FileStamp = FileStamp {
    inode: 0,
    len: 0,
    modified_ns: 0,
    changed_ns: 0,
};

impl FileStamp {
    fn newest_ns(&self) -> u64 {
        self.modified_ns.max(self.changed_ns)
    }
}

/// Newest snapshot rows plus provenance, written by every full check and
/// maintained in O(1) by saves/deletes.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct RecentFile {
    version: u32,
    log_inode: u64,
    log_len: u64,
    dir_stamp: FileStamp,
    /// Precise-clock time this provenance snapshot was taken. The racy
    /// window is also measured from here: filesystem stamps come from a
    /// coarse clock (Linux inode timestamps lag realtime by up to a tick,
    /// worse on some filesystems), so stamp age alone can leave the window
    /// before the directory has actually settled.
    written_ns: u64,
    /// Commutative digest of (filename, inode) over all session files:
    /// xor of per-entry hashes plus the entry count. Commutative so a save
    /// renaming one file can adjust it without rescanning the directory.
    names_xor: u64,
    names_count: u64,
    snapshot_count: u64,
    /// Snapshot rows only, newest first, at most [`RECENT_PAGE_CAP`].
    rows: Vec<IndexRow>,
    unreadable: Vec<String>,
}

/// The `recent` page served to short listings.
#[derive(Debug, Clone)]
pub struct RecentPage {
    pub snapshots: Vec<SessionSnapshot>,
    pub unreadable: Vec<String>,
    /// Snapshot rows in the full set (the page is complete iff this is
    /// at most [`RECENT_PAGE_CAP`]).
    pub snapshot_count: u64,
}

/// One append-only log record: framed length + CRC32 around this JSON.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct LogRecord {
    id: String,
    stamp: FileStamp,
    stamp_read_ns: u64,
    settled: bool,
    #[serde(default)]
    deleted: bool,
    #[serde(default)]
    updated_at_ns: Option<i64>,
    snapshot: Option<Box<SessionSnapshot>>,
}

impl LogRecord {
    fn from_row(row: &IndexRow, stamp_read_ns: u64) -> Self {
        Self {
            id: row.id.clone(),
            stamp: row.stamp,
            stamp_read_ns,
            settled: row.settled,
            deleted: false,
            updated_at_ns: row
                .snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.updated_at.timestamp_nanos_opt()),
            snapshot: row.snapshot.clone(),
        }
    }

    fn tombstone(id: &str, stamp_read_ns: u64) -> Self {
        Self {
            id: id.to_string(),
            stamp: ZERO_STAMP,
            stamp_read_ns,
            settled: true,
            deleted: true,
            updated_at_ns: None,
            snapshot: None,
        }
    }

    fn into_row(self) -> Option<IndexRow> {
        if self.deleted {
            return None;
        }
        Some(IndexRow {
            id: self.id,
            stamp: self.stamp,
            settled: self.settled,
            snapshot: self.snapshot,
        })
    }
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

fn snapshot_from_parts(
    meta: SessionMeta,
    total_input_tokens: u64,
    total_output_tokens: u64,
    estimated_cost_usd: f64,
    todos: Vec<AgentTodo>,
) -> SessionSnapshot {
    SessionSnapshot {
        id: meta.id,
        created_at: meta.created_at,
        updated_at: meta.updated_at,
        workspace: meta.workspace,
        model: meta.model,
        status: meta.status,
        pid: meta.pid,
        socket_path: meta.socket_path,
        worktree_path: meta.worktree_path,
        branch: meta.branch,
        base_branch: meta.base_branch,
        parent_session_id: meta.parent_session_id,
        child_session_ids: meta.child_session_ids,
        inherited_summary: meta.inherited_summary,
        spawn_reason: meta.spawn_reason,
        session_summary: meta.session_summary,
        title: meta.title,
        orchestration: meta.orchestration,
        total_input_tokens,
        total_output_tokens,
        estimated_cost_usd,
        todos,
    }
}

impl SavedSnapshot {
    fn into_snapshot(self) -> SessionSnapshot {
        snapshot_from_parts(
            self.meta,
            self.total_input_tokens,
            self.total_output_tokens,
            self.estimated_cost_usd,
            self.todos,
        )
    }
}

/// Snapshot of an in-memory state, for the O(1) index update after a save.
pub(crate) fn snapshot_from_state(state: &SessionState) -> SessionSnapshot {
    snapshot_from_parts(
        state.meta.clone(),
        state.total_input_tokens,
        state.total_output_tokens,
        state.estimated_cost_usd,
        state.todos.clone(),
    )
}

/// Read one session file into a snapshot without allocating the conversation.
pub fn read_snapshot_file(path: &Path) -> Result<SessionSnapshot, String> {
    let json = fs::read_to_string(path).map_err(|e| e.to_string())?;
    let saved: SavedSnapshot = serde_json::from_str(&json).map_err(|e| e.to_string())?;
    Ok(saved.into_snapshot())
}

/// Snapshots of every saved session, newest first, and the ids of files that cannot be read.
/// This is the full check: it trusts `log` rows whose stamps still match and
/// re-reads only new/changed/unsettled files.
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

/// The recent page, if it still provably matches the session files.
///
/// Falls back (`None`) when `recent` is missing/damaged, the log or sessions
/// directory stamp moved, the names digest differs inside the racy window,
/// or any page row's file stamp changed.
pub fn load_recent_page(sessions_dir: &Path, max_rows: usize) -> Option<RecentPage> {
    load_recent_page_at(sessions_dir, max_rows, now_ns())
}

fn load_recent_page_at(sessions_dir: &Path, max_rows: usize, now: u64) -> Option<RecentPage> {
    if !sessions_dir.exists() {
        return None;
    }
    let recent = read_recent(sessions_dir)?;
    let log_stamp = stamp_of_path(&log_path(sessions_dir))?;
    if log_stamp.inode != recent.log_inode || log_stamp.len != recent.log_len {
        return None;
    }
    let dir_stamp = stamp_of_path(sessions_dir)?;
    if dir_stamp != recent.dir_stamp {
        return None;
    }
    // Inside the settle window the directory stamp may not have ticked yet
    // for a just-added/removed/renamed file, so compare the full digest.
    // Measure the window from the provenance write time as well as the
    // stamp: both are precise-clock deltas here, whereas stamp age mixes
    // the precise clock with the filesystem's coarse timestamp clock.
    let recently_written = now.saturating_sub(recent.written_ns) < SETTLE_NS;
    let stamp_young = now.saturating_sub(dir_stamp.newest_ns()) < SETTLE_NS;
    if recently_written || stamp_young {
        let (names_xor, names_count) = scan_names_digest(sessions_dir)?;
        if names_xor != recent.names_xor || names_count != recent.names_count {
            return None;
        }
    }
    for row in &recent.rows {
        let path = sessions_dir.join(format!("{}.json", row.id));
        if stamp_of_path(&path) != Some(row.stamp) {
            return None;
        }
    }
    let snapshots = recent
        .rows
        .iter()
        .filter_map(|row| row.snapshot.clone().map(|snapshot| *snapshot))
        .take(max_rows)
        .collect();
    Some(RecentPage {
        snapshots,
        unreadable: recent.unreadable,
        snapshot_count: recent.snapshot_count,
    })
}

/// Latest session id by `updated_at`, via the recent page when it is valid.
pub fn latest_session_id(sessions_dir: &Path) -> Result<Option<String>, String> {
    if let Some(page) = load_recent_page(sessions_dir, 1) {
        return Ok(page.snapshots.first().map(|snapshot| snapshot.id.clone()));
    }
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

/// One row per session file, reading only the files whose stamp differs from the log.
fn current_rows(sessions_dir: &Path) -> Result<Vec<IndexRow>, String> {
    if !sessions_dir.exists() {
        return Ok(Vec::new());
    }
    let idx_dir = index_dir(sessions_dir);
    // Without the lock (a read-only parent directory) the index can still be
    // read, just not updated.
    let guard = IndexLock::acquire(&idx_dir).ok();
    let log = read_log(&idx_dir.join(LOG_FILE));
    let total_valid = log.records.len() as u64;
    let damaged = !log.present || log.valid_len != log.file_len;
    let mut known: HashMap<String, IndexRow> = HashMap::new();
    for record in log.records {
        let id = record.id.clone();
        match record.into_row() {
            Some(row) => {
                known.insert(id, row);
            }
            None => {
                known.remove(&id);
            }
        }
    }
    let scan = scan_sessions(sessions_dir, &mut known)?;
    let rows = scan.rows;
    let mut new_records = scan.records;

    // What is absent from disk belongs to deleted sessions.
    let mut deleted_ids = scan.deleted_ids;
    deleted_ids.sort();
    let now = now_ns();
    for id in &deleted_ids {
        new_records.push(LogRecord::tombstone(id, now));
    }

    if guard.is_some() {
        // The session files are the truth. A failed index write only makes
        // the next listing slower.
        persist_after_full_check(
            sessions_dir,
            &idx_dir,
            &rows,
            new_records,
            PersistMeta {
                damaged,
                total_valid,
                names_xor: scan.names_xor,
                names_count: scan.names_count,
            },
        );
    }
    Ok(rows)
}

struct ScanOutcome {
    rows: Vec<IndexRow>,
    /// Records for fresh/changed rows, in scan order.
    records: Vec<LogRecord>,
    deleted_ids: Vec<String>,
    names_xor: u64,
    names_count: u64,
}

enum ChunkItem {
    /// Row taken unchanged from the log; moved out of the known map by the caller.
    Reused(String),
    Fresh(IndexRow),
}

struct ChunkOutcome {
    items: Vec<ChunkItem>,
    records: Vec<LogRecord>,
    names_xor: u64,
    names_count: u64,
}

fn scan_sessions(
    sessions_dir: &Path,
    known: &mut HashMap<String, IndexRow>,
) -> Result<ScanOutcome, String> {
    let mut entries: Vec<(String, fs::DirEntry)> = Vec::new();
    for entry in fs::read_dir(sessions_dir).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        if let Some(id) = session_id_of(&entry.file_name()) {
            entries.push((id, entry));
        }
    }
    // Known ids with no file on disk are deleted sessions. Computed after
    // assembly (below) from what assembly leaves in the map, minus the ids
    // whose fresh rows replaced their known rows.
    let chunks: Vec<ChunkOutcome> = if entries.len() >= PARALLEL_THRESHOLD {
        let chunk_size = entries.len().div_ceil(4);
        std::thread::scope(|scope| {
            let handles: Vec<_> = entries
                .chunks(chunk_size)
                .map(|chunk| scope.spawn(|| scan_chunk(chunk, known)))
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join().expect("scan thread panicked"))
                .collect()
        })
    } else {
        vec![scan_chunk(&entries, known)]
    };
    let mut rows = Vec::with_capacity(entries.len());
    let mut records = Vec::new();
    let (mut names_xor, mut names_count) = (0u64, 0u64);
    for chunk in chunks {
        records.extend(chunk.records);
        names_xor ^= chunk.names_xor;
        names_count += chunk.names_count;
        for item in chunk.items {
            match item {
                ChunkItem::Fresh(row) => rows.push(row),
                ChunkItem::Reused(id) => {
                    if let Some(row) = known.remove(&id) {
                        rows.push(row);
                    }
                }
            }
        }
    }
    let fresh_ids: HashSet<&str> = records.iter().map(|record| record.id.as_str()).collect();
    let deleted_ids: Vec<String> = known
        .keys()
        .filter(|id| !fresh_ids.contains(id.as_str()))
        .cloned()
        .collect();
    Ok(ScanOutcome {
        rows,
        records,
        deleted_ids,
        names_xor,
        names_count,
    })
}

fn scan_chunk(
    entries: &[(String, fs::DirEntry)],
    known: &HashMap<String, IndexRow>,
) -> ChunkOutcome {
    let mut items = Vec::with_capacity(entries.len());
    let mut records = Vec::new();
    let (mut names_xor, mut names_count) = (0u64, 0u64);
    for (id, entry) in entries {
        names_xor ^= entry_hash(id, entry_inode(entry));
        names_count += 1;
        // The stamp is taken before the file is read, so a write in between shows up next time.
        let stamp_read_ns = now_ns();
        let stamp = file_stamp(entry).unwrap_or(ZERO_STAMP);
        let reusable = known
            .get(id)
            .filter(|row| row.settled && row.stamp == stamp);
        if reusable.is_some() {
            items.push(ChunkItem::Reused(id.clone()));
            continue;
        }
        let snapshot = if stamp == ZERO_STAMP {
            None
        } else {
            read_snapshot_file(&entry.path()).ok().map(Box::new)
        };
        let settled = stamp != ZERO_STAMP && stamp.newest_ns() + SETTLE_NS < stamp_read_ns;
        let row = IndexRow {
            id: id.clone(),
            stamp,
            settled,
            snapshot,
        };
        records.push(LogRecord::from_row(&row, stamp_read_ns));
        items.push(ChunkItem::Fresh(row));
    }
    ChunkOutcome {
        items,
        records,
        names_xor,
        names_count,
    }
}

struct PersistMeta {
    damaged: bool,
    total_valid: u64,
    names_xor: u64,
    names_count: u64,
}

fn persist_after_full_check(
    sessions_dir: &Path,
    idx_dir: &Path,
    rows: &[IndexRow],
    new_records: Vec<LogRecord>,
    meta: PersistMeta,
) {
    let PersistMeta {
        damaged,
        total_valid,
        names_xor,
        names_count,
    } = meta;
    let log_file = idx_dir.join(LOG_FILE);
    let active = rows.len() as u64;
    let total = if damaged {
        // Rebuild cleanly: one record per current row.
        let records: Vec<LogRecord> = rows
            .iter()
            .map(|row| LogRecord::from_row(row, now_ns()))
            .collect();
        if write_log_fresh(idx_dir, &records).is_err() {
            return;
        }
        active
    } else {
        if !new_records.is_empty() && append_records(&log_file, &new_records).is_err() {
            return;
        }
        total_valid + new_records.len() as u64
    };
    if total > 2 * active + 64 {
        let records: Vec<LogRecord> = rows
            .iter()
            .map(|row| LogRecord::from_row(row, now_ns()))
            .collect();
        if write_log_fresh(idx_dir, &records).is_err() {
            return;
        }
    }
    let Some(log_stamp) = stamp_of_path(&log_file) else {
        return;
    };
    let dir_stamp = stamp_of_path(sessions_dir).unwrap_or(ZERO_STAMP);
    let written_ns = now_ns();
    let recent = build_recent(
        rows,
        log_stamp,
        dir_stamp,
        written_ns,
        names_xor,
        names_count,
    );
    let _ = write_recent(idx_dir, &recent);
}

fn build_recent(
    rows: &[IndexRow],
    log_stamp: FileStamp,
    dir_stamp: FileStamp,
    written_ns: u64,
    names_xor: u64,
    names_count: u64,
) -> RecentFile {
    let mut refs: Vec<&IndexRow> = rows.iter().filter(|row| row.snapshot.is_some()).collect();
    let snapshot_count = refs.len() as u64;
    refs.sort_by(|left, right| cmp_rows(left, right));
    let snapshot_rows: Vec<IndexRow> = refs
        .iter()
        .take(RECENT_PAGE_CAP)
        .map(|row| (*row).clone())
        .collect();
    let mut unreadable: Vec<String> = rows
        .iter()
        .filter(|row| row.snapshot.is_none())
        .map(|row| row.id.clone())
        .collect();
    unreadable.sort();
    RecentFile {
        version: INDEX_VERSION,
        log_inode: log_stamp.inode,
        log_len: log_stamp.len,
        dir_stamp,
        written_ns,
        names_xor,
        names_count,
        snapshot_count,
        rows: snapshot_rows,
        unreadable,
    }
}

fn cmp_rows(left: &IndexRow, right: &IndexRow) -> Ordering {
    let left_updated = left.snapshot.as_ref().map(|snapshot| snapshot.updated_at);
    let right_updated = right.snapshot.as_ref().map(|snapshot| snapshot.updated_at);
    right_updated
        .cmp(&left_updated)
        .then_with(|| left.id.cmp(&right.id))
}

struct LogRead {
    records: Vec<LogRecord>,
    valid_len: u64,
    file_len: u64,
    present: bool,
}

/// Read framed records until the first torn/corrupt one; the rest is dropped.
fn read_log(path: &Path) -> LogRead {
    let Ok(bytes) = fs::read(path) else {
        return LogRead {
            records: Vec::new(),
            valid_len: 0,
            file_len: 0,
            present: false,
        };
    };
    let file_len = bytes.len() as u64;
    let mut records = Vec::with_capacity(bytes.len() / 128);
    let mut offset = 0usize;
    while offset < bytes.len() {
        if bytes.len() - offset < FRAME_HEADER_LEN {
            break;
        }
        let len = u32::from_le_bytes([
            bytes[offset],
            bytes[offset + 1],
            bytes[offset + 2],
            bytes[offset + 3],
        ]) as usize;
        let crc = u32::from_le_bytes([
            bytes[offset + 4],
            bytes[offset + 5],
            bytes[offset + 6],
            bytes[offset + 7],
        ]);
        let Some(end) = offset
            .checked_add(FRAME_HEADER_LEN)
            .and_then(|start| start.checked_add(len))
        else {
            break;
        };
        if end > bytes.len() {
            break;
        }
        let payload = &bytes[offset + FRAME_HEADER_LEN..end];
        if crc32_ieee(payload) != crc {
            break;
        }
        let Ok(record) = serde_json::from_slice::<LogRecord>(payload) else {
            break;
        };
        records.push(record);
        offset = end;
    }
    LogRead {
        records,
        valid_len: offset as u64,
        file_len,
        present: true,
    }
}

fn encode_record(record: &LogRecord) -> Vec<u8> {
    let payload = serde_json::to_vec(record).expect("log record serializes");
    let mut framed = Vec::with_capacity(FRAME_HEADER_LEN + payload.len());
    framed.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    framed.extend_from_slice(&crc32_ieee(&payload).to_le_bytes());
    framed.extend_from_slice(&payload);
    framed
}

fn append_records(log_file: &Path, records: &[LogRecord]) -> Result<(), String> {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_file)
        .map_err(|e| e.to_string())?;
    for record in records {
        file.write_all(&encode_record(record))
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn write_log_fresh(idx_dir: &Path, records: &[LogRecord]) -> Result<(), String> {
    let mut bytes = Vec::new();
    for record in records {
        bytes.extend_from_slice(&encode_record(record));
    }
    atomic_write(&idx_dir.join(LOG_FILE), &bytes)
}

fn read_recent(sessions_dir: &Path) -> Option<RecentFile> {
    let json = fs::read(recent_path(sessions_dir)).ok()?;
    serde_json::from_slice(&json)
        .ok()
        .filter(|recent: &RecentFile| recent.version == INDEX_VERSION)
}

fn write_recent(idx_dir: &Path, recent: &RecentFile) -> Result<(), String> {
    let json = serde_json::to_vec(recent).map_err(|e| e.to_string())?;
    atomic_write(&idx_dir.join(RECENT_FILE), &json)
}

/// Digest over the session files currently in the directory, as
/// (xor of per-entry hashes, entry count).
fn scan_names_digest(sessions_dir: &Path) -> Option<(u64, u64)> {
    let mut names_xor = 0u64;
    let mut names_count = 0u64;
    for entry in fs::read_dir(sessions_dir).ok()? {
        let entry = entry.ok()?;
        if let Some(id) = session_id_of(&entry.file_name()) {
            names_xor ^= entry_hash(&id, entry_inode(&entry));
            names_count += 1;
        }
    }
    Some((names_xor, names_count))
}

fn entry_hash(name: &str, inode: u64) -> u64 {
    // FNV-1a over the name, mixed with the inode and finalized splitmix-style.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in name.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash ^= inode.wrapping_mul(0x9e37_79b9_7f4a_7c15);
    hash ^= hash >> 30;
    hash = hash.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    hash ^= hash >> 27;
    hash = hash.wrapping_mul(0x94d0_49bb_1331_11eb);
    hash ^= hash >> 31;
    hash
}

/// IEEE CRC32. `crc32fast` is already in `Cargo.lock` (via flate2), so this
/// adds no new crate; its hashing is far faster than a byte-wise table over
/// a multi-megabyte log.
fn crc32_ieee(data: &[u8]) -> u32 {
    crc32fast::hash(data)
}

/// State captured before a save/delete rename, for the O(1) index update.
#[derive(Debug, Clone, Default)]
pub(crate) struct PreState {
    existed_inode: Option<u64>,
    log_inode: u64,
    log_len: u64,
    dir_stamp: Option<FileStamp>,
}

pub(crate) fn capture_pre_state(sessions_dir: &Path, session_id: &str) -> PreState {
    let target = sessions_dir.join(format!("{session_id}.json"));
    let existed_inode = stamp_of_path(&target).map(|stamp| stamp.inode);
    let log_stamp = stamp_of_path(&log_path(sessions_dir));
    PreState {
        existed_inode,
        log_inode: log_stamp.map_or(0, |stamp| stamp.inode),
        log_len: log_stamp.map_or(0, |stamp| stamp.len),
        dir_stamp: stamp_of_path(sessions_dir),
    }
}

pub(crate) fn now_ns() -> u64 {
    nanos(SystemTime::now())
}

fn nanos(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |elapsed| {
        u64::try_from(elapsed.as_nanos()).unwrap_or(u64::MAX)
    })
}

/// Append the saved session's record and, when `recent` was valid before the
/// rename, fold the row into it. Best-effort: the session file is already
/// saved, and a stale index only costs a full check next listing.
pub(crate) fn record_saved(
    sessions_dir: &Path,
    state: &SessionState,
    pre: &PreState,
    stamp_read_ns: u64,
) {
    let id = state.meta.id.clone();
    let path = sessions_dir.join(format!("{id}.json"));
    let Some(stamp) = stamp_of_path(&path) else {
        return;
    };
    let row = IndexRow {
        id: id.clone(),
        stamp,
        settled: stamp.newest_ns() + SETTLE_NS < stamp_read_ns,
        snapshot: Some(Box::new(snapshot_from_state(state))),
    };
    let idx_dir = index_dir(sessions_dir);
    let Ok(_guard) = IndexLock::acquire(&idx_dir) else {
        return;
    };
    let record = LogRecord::from_row(&row, stamp_read_ns);
    if append_records(&log_path(sessions_dir), &[record]).is_err() {
        return;
    }
    let Some(mut recent) = read_recent(sessions_dir) else {
        return;
    };
    // The digest `recent` must carry after this save: our file was renamed
    // (new inode) or created.
    let new_hash = entry_hash(&id, stamp.inode);
    let (adjusted_xor, adjusted_count) = match pre.existed_inode {
        Some(old_inode) => (
            recent.names_xor ^ entry_hash(&id, old_inode) ^ new_hash,
            recent.names_count,
        ),
        None => (recent.names_xor ^ new_hash, recent.names_count + 1),
    };
    if !recent_digest_matches(&recent, pre, sessions_dir, adjusted_xor, adjusted_count) {
        return;
    }
    recent.names_xor = adjusted_xor;
    recent.names_count = adjusted_count;
    let was_unreadable = remove_id(&mut recent.unreadable, &id);
    match recent.rows.iter_mut().find(|existing| existing.id == id) {
        Some(existing) => *existing = row,
        None => {
            // Not on the page: it either was a snapshot beyond the page
            // (file existed and was readable), was unreadable, or is new.
            let was_snapshot = pre.existed_inode.is_some() && !was_unreadable;
            if !was_snapshot {
                recent.snapshot_count += 1;
            }
            recent.rows.push(row);
        }
    }
    recent.rows.sort_by(cmp_rows);
    recent.rows.truncate(RECENT_PAGE_CAP);
    refresh_recent_provenance(sessions_dir, &mut recent);
    let _ = write_recent(&idx_dir, &recent);
}

/// Append a tombstone for a deleted session and fold it into `recent` when
/// that is safe without the row that would backfill a full page.
pub(crate) fn record_deleted(sessions_dir: &Path, session_id: &str, pre: &PreState) {
    let Some(old_inode) = pre.existed_inode else {
        // Nothing was on disk, so nothing to tombstone.
        return;
    };
    let idx_dir = index_dir(sessions_dir);
    let Ok(_guard) = IndexLock::acquire(&idx_dir) else {
        return;
    };
    let record = LogRecord::tombstone(session_id, now_ns());
    if append_records(&log_path(sessions_dir), &[record]).is_err() {
        return;
    }
    let Some(mut recent) = read_recent(sessions_dir) else {
        return;
    };
    // Digest after removing this entry, as in `record_saved`.
    let adjusted_xor = recent.names_xor ^ entry_hash(session_id, old_inode);
    let adjusted_count = recent.names_count.saturating_sub(1);
    if !recent_digest_matches(&recent, pre, sessions_dir, adjusted_xor, adjusted_count) {
        return;
    }
    recent.names_xor = adjusted_xor;
    recent.names_count = adjusted_count;
    if remove_id(&mut recent.unreadable, session_id) {
        // Was unreadable only; the snapshot page is unchanged.
    } else if let Some(position) = recent.rows.iter().position(|row| row.id == session_id) {
        if recent.rows.len() >= RECENT_PAGE_CAP {
            // Removing this row needs a backfill row we do not have; leave
            // `recent` stale so the next listing does a full check.
            return;
        }
        recent.rows.remove(position);
        recent.snapshot_count = recent.snapshot_count.saturating_sub(1);
    } else if recent.rows.len() >= RECENT_PAGE_CAP {
        // Beyond the page; the page itself is unchanged.
        recent.snapshot_count = recent.snapshot_count.saturating_sub(1);
    } else {
        // A complete page missing a supposedly-readable session: do not
        // guess. Leave `recent` stale for the next full check.
        return;
    }
    refresh_recent_provenance(sessions_dir, &mut recent);
    let _ = write_recent(&idx_dir, &recent);
}

fn recent_matches_pre(recent: &RecentFile, pre: &PreState) -> bool {
    recent.log_inode == pre.log_inode
        && recent.log_len == pre.log_len
        && pre
            .dir_stamp
            .is_some_and(|dir_stamp| recent.dir_stamp == dir_stamp)
}

/// Whether `recent` may be folded by the change whose adjusted names digest
/// is `(adjusted_xor, adjusted_count)`. The cheap path is stamp equality
/// with the pre-change state; when only the directory stamp moved (e.g. an
/// event-log file created next to the session file after `recent` was
/// written) the adjusted digest must still match the directory exactly. Any
/// other drift means outside changes we cannot fold in.
fn recent_digest_matches(
    recent: &RecentFile,
    pre: &PreState,
    sessions_dir: &Path,
    adjusted_xor: u64,
    adjusted_count: u64,
) -> bool {
    if recent_matches_pre(recent, pre) {
        return true;
    }
    if recent.log_inode != pre.log_inode || recent.log_len != pre.log_len {
        return false;
    }
    scan_names_digest(sessions_dir).is_some_and(|actual| actual == (adjusted_xor, adjusted_count))
}

fn refresh_recent_provenance(sessions_dir: &Path, recent: &mut RecentFile) {
    if let Some(log_stamp) = stamp_of_path(&log_path(sessions_dir)) {
        recent.log_inode = log_stamp.inode;
        recent.log_len = log_stamp.len;
    }
    if let Some(dir_stamp) = stamp_of_path(sessions_dir) {
        recent.dir_stamp = dir_stamp;
    }
    recent.written_ns = now_ns();
}

fn remove_id(ids: &mut Vec<String>, id: &str) -> bool {
    let Some(position) = ids.iter().position(|existing| existing == id) else {
        return false;
    };
    ids.remove(position);
    true
}

fn stamp_of_path(path: &Path) -> Option<FileStamp> {
    stamp_from_metadata(&fs::metadata(path).ok()?)
}

fn stamp_from_metadata(meta: &fs::Metadata) -> Option<FileStamp> {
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

fn file_stamp(entry: &fs::DirEntry) -> Option<FileStamp> {
    let mut meta = entry.metadata().ok()?;
    if meta.file_type().is_symlink() {
        meta = fs::metadata(entry.path()).ok()?;
    }
    stamp_from_metadata(&meta)
}

#[cfg(unix)]
fn entry_inode(entry: &fs::DirEntry) -> u64 {
    use std::os::unix::fs::DirEntryExt;
    entry.ino()
}

#[cfg(not(unix))]
fn entry_inode(_entry: &fs::DirEntry) -> u64 {
    0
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

/// Write via a temp file in the same directory + rename, so a crash never
/// leaves a truncated target.
pub(crate) fn atomic_write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let tmp = unique_tmp_path(path);
    // No fsync: a torn index fails to parse and is rebuilt.
    fs::write(&tmp, bytes).map_err(|e| e.to_string())?;
    fs::rename(&tmp, path).map_err(|e| {
        let _ = fs::remove_file(&tmp);
        e.to_string()
    })?;
    Ok(())
}

fn unique_tmp_path(path: &Path) -> PathBuf {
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
    fn acquire(idx_dir: &Path) -> Result<Self, String> {
        fs::create_dir_all(idx_dir).map_err(|e| e.to_string())?;
        let path = idx_dir.join(LOCK_FILE);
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

    fn make_state(dir: &Path, id: &str, secs: i64) -> SessionState {
        let updated = Utc.timestamp_opt(secs, 0).unwrap();
        SessionState {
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
        }
    }

    fn write_session(dir: &Path, id: &str, secs: i64) {
        let state = make_state(dir, id, secs);
        fs::write(
            dir.join(format!("{id}.json")),
            serde_json::to_string(&state).unwrap(),
        )
        .unwrap();
    }

    fn save_via_store(dir: &Path, id: &str, secs: i64) {
        let state = make_state(dir, id, secs);
        let pre = capture_pre_state(dir, id);
        let stamp_read_ns = now_ns();
        atomic_write(
            &dir.join(format!("{id}.json")),
            serde_json::to_string(&state).unwrap().as_bytes(),
        )
        .unwrap();
        record_saved(dir, &state, &pre, stamp_read_ns);
    }

    fn jsons(snapshots: &[SessionSnapshot]) -> Vec<String> {
        snapshots
            .iter()
            .map(|snapshot| serde_json::to_string(snapshot).unwrap())
            .collect()
    }

    /// Ground truth: parse every session file directly, index bypassed.
    fn ground_truth(dir: &Path) -> (Vec<SessionSnapshot>, Vec<String>) {
        let mut snapshots = Vec::new();
        let mut unreadable = Vec::new();
        for entry in fs::read_dir(dir).unwrap() {
            let entry = entry.unwrap();
            let Some(id) = session_id_of(&entry.file_name()) else {
                continue;
            };
            match read_snapshot_file(&entry.path()) {
                Ok(snapshot) => snapshots.push(snapshot),
                Err(_) => unreadable.push(id),
            }
        }
        snapshots.sort_by(|left, right| {
            right
                .updated_at
                .cmp(&left.updated_at)
                .then_with(|| left.id.cmp(&right.id))
        });
        unreadable.sort();
        (snapshots, unreadable)
    }

    fn assert_matches_ground_truth(dir: &Path) {
        let (expected, expected_unreadable) = ground_truth(dir);
        let (snapshots, unreadable) = load_snapshots(dir).unwrap();
        assert_eq!(jsons(&snapshots), jsons(&expected));
        assert_eq!(unreadable, expected_unreadable);
        // A full check heals `recent`, and the fast page must agree with it.
        let page = load_recent_page(dir, RECENT_PAGE_CAP).expect("recent healed");
        assert_eq!(page.snapshots.len(), expected.len().min(RECENT_PAGE_CAP));
        assert_eq!(
            jsons(&page.snapshots),
            jsons(&expected[..expected.len().min(RECENT_PAGE_CAP)])
        );
        assert_eq!(page.unreadable, expected_unreadable);
        assert_eq!(page.snapshot_count as usize, expected.len());
        let expected_latest = expected.first().map(|snapshot| snapshot.id.clone());
        assert_eq!(latest_session_id(dir).unwrap(), expected_latest);
    }

    #[test]
    fn crc32_ieee_matches_known_vector() {
        assert_eq!(crc32_ieee(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32_ieee(b""), 0);
    }

    #[test]
    fn index_lives_in_sibling_directory() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        write_session(&sessions, "chat", 10);
        let (snapshots, _) = load_snapshots(&sessions).unwrap();
        assert_eq!(snapshots.len(), 1);
        let idx = dir.path().join("sessions-index");
        assert!(idx.join(LOG_FILE).is_file());
        assert!(idx.join(RECENT_FILE).is_file());
        // Nothing index-like inside the sessions directory.
        let names: Vec<String> = fs::read_dir(&sessions)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["chat.json".to_string()]);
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
        assert!(log_path(dir.path()).is_file());
        assert!(recent_path(dir.path()).is_file());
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
        // Mark every log row so a row taken from the log can be told from one read again.
        let log = read_log(&log_path(dir.path()));
        let mut marked: Vec<IndexRow> = log
            .records
            .into_iter()
            .filter_map(|record| record.into_row())
            .collect();
        for row in &mut marked {
            row.snapshot.as_mut().unwrap().title = Some("from the index".into());
        }
        let records: Vec<LogRecord> = marked
            .iter()
            .map(|row| LogRecord::from_row(row, now_ns()))
            .collect();
        write_log_fresh(&index_dir(dir.path()), &records).unwrap();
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
        // The fast path must see it too (ctime moved the stamp).
        let page = load_recent_page(dir.path(), RECENT_PAGE_CAP).expect("healed recent");
        assert_eq!(page.snapshots[0].total_output_tokens, 9);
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
        fs::create_dir_all(index_dir(dir.path())).unwrap();
        fs::write(log_path(dir.path()), "{not-a-log").unwrap();
        fs::write(recent_path(dir.path()), "{not-a-recent").unwrap();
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
        let page = load_recent_page(dir.path(), RECENT_PAGE_CAP).expect("recent page");
        assert_eq!(page.unreadable, vec!["gone".to_string()]);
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
        assert!(log_path(dir.path()).is_file());
    }

    #[cfg(unix)]
    #[test]
    fn read_only_listing_succeeds_without_writing_the_index() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        // The sessions dir sits inside a read-only parent, so the sibling
        // index directory cannot be created either.
        let parent = dir.path().join("ws");
        let sessions = parent.join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        write_session(&sessions, "chat", 10);
        let mut perms = fs::metadata(&parent).unwrap().permissions();
        perms.set_mode(0o555);
        fs::set_permissions(&parent, perms).unwrap();

        let listed = load_snapshots(&sessions);
        let latest = latest_session_id(&sessions);

        let mut restore = fs::metadata(&parent).unwrap().permissions();
        restore.set_mode(0o755);
        fs::set_permissions(&parent, restore).unwrap();

        let (snapshots, _) = listed.unwrap();
        assert_eq!(snapshots.len(), 1);
        assert_eq!(latest.unwrap().as_deref(), Some("chat"));
        assert!(!parent.join("sessions-index").exists());
    }

    #[test]
    fn save_appends_one_record_and_updates_recent_without_rescan() {
        let dir = tempfile::tempdir().unwrap();
        for index in 0..5 {
            write_session(dir.path(), &format!("s{index}"), 100 + index);
        }
        load_snapshots(dir.path()).unwrap();
        let before = read_log(&log_path(dir.path())).records.len();

        save_via_store(dir.path(), "s2", 900);
        // Exactly one appended record, no compaction/rewrite.
        let log = read_log(&log_path(dir.path()));
        assert_eq!(log.records.len(), before + 1);
        assert_eq!(log.records.last().unwrap().id, "s2");
        assert!(log.records.last().unwrap().updated_at_ns.is_some());

        // The fast page already reflects the save, including the new inode
        // from the atomic rename in its per-row stamps.
        let page = load_recent_page(dir.path(), RECENT_PAGE_CAP).expect("recent page");
        assert_eq!(page.snapshots[0].id, "s2");
        assert_eq!(page.snapshot_count, 5);
        assert_eq!(
            latest_session_id(dir.path()).unwrap().as_deref(),
            Some("s2")
        );

        // A brand-new session saved the same way joins the page.
        save_via_store(dir.path(), "fresh", 950);
        let page = load_recent_page(dir.path(), RECENT_PAGE_CAP).expect("recent page");
        assert_eq!(page.snapshots[0].id, "fresh");
        assert_eq!(page.snapshot_count, 6);
        assert_matches_ground_truth(dir.path());
    }

    #[test]
    fn save_recovers_recent_after_directory_disturbance() {
        let dir = tempfile::tempdir().unwrap();
        write_session(dir.path(), "a", 10);
        write_session(dir.path(), "b", 20);
        load_snapshots(dir.path()).unwrap();
        // An event-log file appears next to the session files (as the event
        // pump does for a new session): the directory stamp moves, but the
        // session set does not.
        fs::write(dir.path().join("a.events.jsonl"), "").unwrap();
        save_via_store(dir.path(), "a", 900);
        let page = load_recent_page(dir.path(), RECENT_PAGE_CAP).expect("recent page");
        assert_eq!(page.snapshots[0].id, "a");
        assert_eq!(page.snapshot_count, 2);
        assert_matches_ground_truth(dir.path());
    }

    #[test]
    fn save_leaves_no_temp_files_and_replaces_the_target() {
        let dir = tempfile::tempdir().unwrap();
        save_via_store(dir.path(), "chat", 10);
        save_via_store(dir.path(), "chat", 20);
        let names: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".json"))
            .collect();
        assert_eq!(names, vec!["chat.json".to_string()]);
        // No temp files linger anywhere in the sessions directory.
        let all: Vec<String> = fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(all.iter().all(|name| !name.contains(".tmp.")), "{all:?}");
        assert_eq!(
            read_snapshot_file(&dir.path().join("chat.json"))
                .unwrap()
                .updated_at
                .timestamp(),
            20
        );
    }

    #[test]
    fn delete_appends_tombstone_and_updates_recent() {
        let dir = tempfile::tempdir().unwrap();
        write_session(dir.path(), "a", 10);
        write_session(dir.path(), "b", 20);
        load_snapshots(dir.path()).unwrap();

        let pre = capture_pre_state(dir.path(), "b");
        fs::remove_file(dir.path().join("b.json")).unwrap();
        record_deleted(dir.path(), "b", &pre);

        let log = read_log(&log_path(dir.path()));
        let last = log.records.last().unwrap();
        assert_eq!(last.id, "b");
        assert!(last.deleted);
        let page = load_recent_page(dir.path(), RECENT_PAGE_CAP).expect("recent page");
        assert_eq!(page.snapshots.len(), 1);
        assert_eq!(page.snapshot_count, 1);
        assert_matches_ground_truth(dir.path());
    }

    #[test]
    fn torn_log_tail_is_dropped_and_healed() {
        let dir = tempfile::tempdir().unwrap();
        write_session(dir.path(), "a", 10);
        write_session(dir.path(), "b", 20);
        load_snapshots(dir.path()).unwrap();
        // Simulate a crash mid-append: partial frame at the tail.
        let mut bytes = fs::read(log_path(dir.path())).unwrap();
        bytes.extend_from_slice(&[0xff, 0xff, 0xff]);
        fs::write(log_path(dir.path()), bytes).unwrap();
        assert_matches_ground_truth(dir.path());
        // And a corrupt payload byte in the trailing record.
        let mut bytes = fs::read(log_path(dir.path())).unwrap();
        let last = bytes.len() - 1;
        bytes[last] ^= 0xff;
        fs::write(log_path(dir.path()), bytes).unwrap();
        assert_matches_ground_truth(dir.path());
    }

    #[test]
    fn corrupt_recent_falls_back_to_full_check() {
        let dir = tempfile::tempdir().unwrap();
        write_session(dir.path(), "a", 10);
        load_snapshots(dir.path()).unwrap();
        fs::write(recent_path(dir.path()), "{garbage").unwrap();
        assert!(load_recent_page(dir.path(), RECENT_PAGE_CAP).is_none());
        assert_eq!(latest_session_id(dir.path()).unwrap().as_deref(), Some("a"));
        assert_matches_ground_truth(dir.path());
    }

    #[test]
    fn racy_window_digest_mismatch_rejects_recent() {
        let dir = tempfile::tempdir().unwrap();
        write_session(dir.path(), "a", 10);
        load_snapshots(dir.path()).unwrap();
        // Make the directory stamp young again without changing the session
        // set (create+remove a non-session file), then tamper with the
        // stored digest while keeping provenance stamps current. Only the
        // racy-window digest comparison can reject this page.
        fs::write(dir.path().join("scratch.tmp"), "x").unwrap();
        fs::remove_file(dir.path().join("scratch.tmp")).unwrap();
        let mut recent = read_recent(dir.path()).unwrap();
        recent.dir_stamp = stamp_of_path(dir.path()).unwrap();
        recent.names_count += 1;
        write_recent(&index_dir(dir.path()), &recent).unwrap();
        // Evaluate at the provenance write time, deterministically inside
        // the racy window. The wall clock here is not usable: filesystem
        // stamps come from a coarse clock that can lag realtime, and a
        // busy runner can pause this test for longer than the settle
        // window between the operations above and the assertion.
        assert!(load_recent_page_at(dir.path(), RECENT_PAGE_CAP, recent.written_ns).is_none());
        assert_matches_ground_truth(dir.path());
    }

    #[test]
    fn outside_add_replace_and_delete_are_seen_by_fast_path() {
        let dir = tempfile::tempdir().unwrap();
        write_session(dir.path(), "a", 10);
        load_snapshots(dir.path()).unwrap();
        // Added outside.
        write_session(dir.path(), "b", 50);
        assert_eq!(latest_session_id(dir.path()).unwrap().as_deref(), Some("b"));
        // Replaced outside (new inode, different content).
        fs::remove_file(dir.path().join("b.json")).unwrap();
        write_session(dir.path(), "b", 5);
        assert_eq!(latest_session_id(dir.path()).unwrap().as_deref(), Some("a"));
        // Deleted outside.
        fs::remove_file(dir.path().join("a.json")).unwrap();
        assert_eq!(latest_session_id(dir.path()).unwrap().as_deref(), Some("b"));
        assert_matches_ground_truth(dir.path());
    }

    #[test]
    fn log_compacts_when_records_exceed_twice_active_plus_64() {
        let dir = tempfile::tempdir().unwrap();
        write_session(dir.path(), "only", 10);
        load_snapshots(dir.path()).unwrap();
        // Churn the same session through the save path; each save appends.
        for round in 0..200 {
            save_via_store(dir.path(), "only", 100 + round);
        }
        load_snapshots(dir.path()).unwrap();
        let log = read_log(&log_path(dir.path()));
        // Threshold is 2*1+64 = 66 records; compaction keeps it bounded.
        assert!(
            log.records.len() <= 66 + 1,
            "records: {}",
            log.records.len()
        );
        assert_matches_ground_truth(dir.path());
    }

    struct XorShift(u64);

    impl XorShift {
        fn next(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }

        fn below(&mut self, bound: u64) -> u64 {
            self.next() % bound
        }
    }

    #[test]
    fn randomized_consistency_against_full_parse() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path();
        let mut rng = XorShift(0x9e37_79b9_7f4a_7c15);
        for index in 0..15 {
            write_session(sessions, &format!("s{index}"), 1_700_000_000 + index as i64);
        }
        load_snapshots(sessions).unwrap();

        for _round in 0..180 {
            let id = format!("s{}", rng.below(30));
            let secs = 1_700_000_000 + rng.below(10_000) as i64;
            match rng.below(10) {
                // Save through the store path (atomic rename + index append).
                0 => save_via_store(sessions, &id, secs),
                // Outside write.
                1 => write_session(sessions, &id, secs),
                // Outside delete.
                2 => {
                    let _ = fs::remove_file(sessions.join(format!("{id}.json")));
                }
                // Store-style delete: capture, remove, tombstone.
                3 => {
                    let pre = capture_pre_state(sessions, &id);
                    let _ = fs::remove_file(sessions.join(format!("{id}.json")));
                    record_deleted(sessions, &id, &pre);
                }
                // In-place edit (same inode, same length).
                4 => {
                    let path = sessions.join(format!("{id}.json"));
                    if let Ok(text) = fs::read_to_string(&path) {
                        let edited =
                            text.replace("\"total_output_tokens\":2", "\"total_output_tokens\":7");
                        let _ = fs::write(&path, edited);
                    }
                }
                // Replaced outside (remove + write).
                5 => {
                    let _ = fs::remove_file(sessions.join(format!("{id}.json")));
                    write_session(sessions, &id, secs);
                }
                // Torn/corrupt log tail.
                6 => {
                    if let Ok(mut bytes) = fs::read(log_path(sessions)) {
                        bytes.extend_from_slice(&[0xde, 0xad, 0xbe, 0xef, 0x42]);
                        let _ = fs::write(log_path(sessions), bytes);
                    }
                }
                // Corrupt recent.
                7 => {
                    let _ = fs::write(recent_path(sessions), "{corrupt");
                }
                // Event-log creation next to the session files: moves the
                // directory stamp without changing the session set.
                9 => {
                    let _ = fs::write(sessions.join(format!("{id}.events.jsonl")), "");
                }
                // Unreadable session file / truncated log.
                _ => {
                    if rng.below(2) == 0 {
                        let _ = fs::write(sessions.join(format!("{id}.json")), "{bad json");
                    } else if let Ok(bytes) = fs::read(log_path(sessions)) {
                        let _ = fs::write(log_path(sessions), &bytes[..bytes.len() / 2]);
                    }
                }
            }
            assert_matches_ground_truth(sessions);
        }
    }
}
