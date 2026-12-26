use crate::session_index;
use nca_common::session::{SessionSnapshot, SessionState};
use std::path::{Path, PathBuf};

/// Persists and loads session state to/from disk.
pub struct SessionStore {
    sessions_dir: PathBuf,
}

fn session_save_lock(_session_id: &str) -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

impl SessionStore {
    pub fn new(sessions_dir: impl AsRef<Path>) -> Self {
        Self {
            sessions_dir: sessions_dir.as_ref().to_path_buf(),
        }
    }

    pub fn sessions_dir(&self) -> &Path {
        &self.sessions_dir
    }

    pub async fn save(&self, session: &SessionState) -> Result<(), SessionStoreError> {
        let dir = self.sessions_dir.clone();
        let session = session.clone();
        tokio::task::spawn_blocking(move || SessionStore::new(dir).save_sync(&session))
            .await
            .map_err(|e| SessionStoreError::Io(e.to_string()))?
    }

    /// Synchronous save used by the store and by read-only CLI helpers' writers.
    pub fn save_sync(&self, session: &SessionState) -> Result<(), SessionStoreError> {
        let _guard = session_save_lock(&session.meta.id);
        let path = self.sessions_dir.join(format!("{}.json", session.meta.id));
        let json = serde_json::to_string(session)
            .map_err(|e| SessionStoreError::Serialize(e.to_string()))?;

        std::fs::create_dir_all(&self.sessions_dir)
            .map_err(|e| SessionStoreError::Io(e.to_string()))?;

        // Capture index pre-state before creating the events file below, so
        // the pre-state still matches `recent` as last written.
        let pre = session_index::capture_pre_state(&self.sessions_dir, &session.meta.id);

        // The event pump creates `<id>.events.jsonl` when it starts, which
        // is after a new session's first save. Create it up front so that
        // later creation cannot move the sessions directory stamp out from
        // under the index update below.
        let events_path = self
            .sessions_dir
            .join(format!("{}.events.jsonl", session.meta.id));
        let _ = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&events_path);

        // Atomic replace (temp file + rename in the same directory) so a
        // crash never leaves a truncated session file, then one O(1) index
        // append. The index update is best-effort: the file just written is
        // the truth and a stale index only costs a full check next listing.

        let stamp_read_ns = session_index::now_ns();
        session_index::atomic_write(&path, json.as_bytes()).map_err(SessionStoreError::Io)?;
        session_index::record_saved(&self.sessions_dir, session, &pre, stamp_read_ns);
        Ok(())
    }

    pub async fn load(&self, session_id: &str) -> Result<SessionState, SessionStoreError> {
        self.read(session_id).await
    }

    async fn read<T: serde::de::DeserializeOwned>(
        &self,
        session_id: &str,
    ) -> Result<T, SessionStoreError> {
        let path = self.sessions_dir.join(format!("{session_id}.json"));
        let json = tokio::fs::read_to_string(&path).await.map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                SessionStoreError::NotFound(session_id.to_string())
            } else {
                SessionStoreError::Io(e.to_string())
            }
        })?;

        serde_json::from_str(&json).map_err(|e| SessionStoreError::Deserialize(e.to_string()))
    }

    /// Child sessions recorded on a saved session, read without building its messages.
    pub async fn child_session_ids(
        &self,
        session_id: &str,
    ) -> Result<Vec<String>, SessionStoreError> {
        #[derive(serde::Deserialize)]
        struct Saved {
            meta: SavedMeta,
        }
        #[derive(serde::Deserialize)]
        struct SavedMeta {
            #[serde(default)]
            child_session_ids: Vec<String>,
        }
        self.read::<Saved>(session_id)
            .await
            .map(|saved| saved.meta.child_session_ids)
    }

    pub async fn load_snapshot(
        &self,
        session_id: &str,
    ) -> Result<SessionSnapshot, SessionStoreError> {
        let dir = self.sessions_dir.clone();
        let session_id = session_id.to_string();
        tokio::task::spawn_blocking(move || SessionStore::new(dir).load_snapshot_sync(&session_id))
            .await
            .map_err(|e| SessionStoreError::Io(e.to_string()))?
    }

    /// Load listing metadata without deserializing conversation messages.
    pub fn load_snapshot_sync(
        &self,
        session_id: &str,
    ) -> Result<SessionSnapshot, SessionStoreError> {
        let path = self.sessions_dir.join(format!("{session_id}.json"));
        if !path.exists() {
            return Err(SessionStoreError::NotFound(session_id.to_string()));
        }
        session_index::read_snapshot_file(&path).map_err(|e| {
            if path.exists() {
                SessionStoreError::Deserialize(e)
            } else {
                SessionStoreError::NotFound(session_id.to_string())
            }
        })
    }

    pub async fn list(&self) -> Result<Vec<String>, SessionStoreError> {
        let dir = self.sessions_dir.clone();
        tokio::task::spawn_blocking(move || SessionStore::new(dir).list_sync())
            .await
            .map_err(|e| SessionStoreError::Io(e.to_string()))?
    }

    pub fn list_sync(&self) -> Result<Vec<String>, SessionStoreError> {
        session_index::list_session_ids(&self.sessions_dir).map_err(SessionStoreError::Io)
    }

    /// Snapshots for listing, using the metadata index when it is valid.
    pub fn list_snapshots_sync(
        &self,
    ) -> Result<(Vec<SessionSnapshot>, Vec<String>), SessionStoreError> {
        session_index::load_snapshots(&self.sessions_dir).map_err(SessionStoreError::Io)
    }

    /// Newest snapshots from the recent page, when that page still provably
    /// matches the session files. `None` means the caller must fall back to
    /// [`Self::list_snapshots_sync`].
    pub fn list_snapshots_recent_sync(&self, limit: usize) -> Option<session_index::RecentPage> {
        session_index::load_recent_page(&self.sessions_dir, limit)
    }

    /// Session with the newest `updated_at`, without loading conversations.
    pub fn latest_session_id_sync(&self) -> Result<Option<String>, SessionStoreError> {
        session_index::latest_session_id(&self.sessions_dir).map_err(SessionStoreError::Io)
    }

    /// Remove the persisted state and event log for one session. Missing files
    /// are fine: deleting a session that was never saved is a no-op.
    pub async fn delete(&self, session_id: &str) -> Result<(), SessionStoreError> {
        let dir = self.sessions_dir.clone();
        let id = session_id.to_string();
        let pre = tokio::task::spawn_blocking({
            let dir = dir.clone();
            let id = id.clone();
            move || session_index::capture_pre_state(&dir, &id)
        })
        .await
        .map_err(|e| SessionStoreError::Io(e.to_string()))?;
        for suffix in [".json", ".events.jsonl"] {
            let path = self.sessions_dir.join(format!("{session_id}{suffix}"));
            match tokio::fs::remove_file(&path).await {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => {
                    return Err(SessionStoreError::Io(format!(
                        "cannot delete {}: {error}",
                        path.display()
                    )));
                }
            }
        }
        // Best-effort tombstone so short listings stay on the fast path.
        let _ = tokio::task::spawn_blocking(move || {
            session_index::record_deleted(&dir, &id, &pre);
        })
        .await;
        Ok(())
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SessionStoreError {
    #[error("session '{0}' not found; run `nca sessions` to list saved sessions")]
    NotFound(String),
    #[error("IO error: {0}")]
    Io(String),
    #[error("Serialization error: {0}")]
    Serialize(String),
    #[error("Deserialization error: {0}")]
    Deserialize(String),
}

#[cfg(test)]
mod not_found_tests {
    use super::*;

    #[tokio::test]
    async fn missing_session_reports_not_found_with_a_next_step() {
        let dir = tempfile::tempdir().expect("dir");
        let store = SessionStore::new(dir.path());
        let error = store.load("nope-1").await.expect_err("missing session");
        assert!(matches!(error, SessionStoreError::NotFound(ref id) if id == "nope-1"));
        assert!(error.to_string().contains("nca sessions"), "{error}");
    }
}

#[cfg(test)]
mod index_tests {
    use super::*;
    use chrono::{TimeZone, Utc};
    use nca_common::session::{SessionMeta, SessionStatus};

    fn state(dir: &Path, id: &str, secs: i64) -> SessionState {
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
                session_summary: None,
                title: None,
                orchestration: None,
            },
            messages: vec![nca_common::message::Message::user("hi")],
            total_input_tokens: 0,
            total_output_tokens: 0,
            estimated_cost_usd: 0.0,
            todos: Vec::new(),
        }
    }

    #[tokio::test]
    async fn save_then_delete_round_trips_through_the_index() {
        let dir = tempfile::tempdir().expect("dir");
        let store = SessionStore::new(dir.path());
        store
            .save(&state(dir.path(), "a", 10))
            .await
            .expect("save a");
        store
            .save(&state(dir.path(), "b", 20))
            .await
            .expect("save b");
        assert_eq!(
            store.latest_session_id_sync().expect("latest"),
            Some("b".to_string())
        );
        let page = store
            .list_snapshots_recent_sync(256)
            .expect("recent page after saves");
        assert_eq!(page.snapshots.len(), 2);
        assert_eq!(page.snapshots[0].id, "b");

        store.delete("b").await.expect("delete b");
        assert_eq!(
            store.latest_session_id_sync().expect("latest"),
            Some("a".to_string())
        );
        let (snapshots, _) = store.list_snapshots_sync().expect("list");
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].id, "a");
    }
}
