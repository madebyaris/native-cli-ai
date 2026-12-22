use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryNote {
    pub id: String,
    pub created_at: DateTime<Utc>,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct MemoryState {
    #[serde(default)]
    pub notes: Vec<MemoryNote>,
}

/// Serializes read-modify-write between the sessions and sub-agents of this process.
static WRITES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub struct MemoryStore {
    path: PathBuf,
}

impl MemoryStore {
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub async fn load(&self) -> Result<MemoryState, String> {
        let raw = match tokio::fs::read_to_string(&self.path).await {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(MemoryState::default());
            }
            Err(err) => return Err(err.to_string()),
        };
        serde_json::from_str(&raw).map_err(|err| err.to_string())
    }

    pub async fn save(&self, state: &MemoryState) -> Result<(), String> {
        if let Some(parent) = self.path.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|err| err.to_string())?;
        }
        let raw = serde_json::to_string_pretty(state).map_err(|err| err.to_string())?;
        // Replace the file in one step, so a reader never sees it half written.
        let staging = self
            .path
            .with_extension(format!("json.{}.tmp", std::process::id()));
        // Give the staging file the old file's permissions before any note goes into it.
        if let Ok(existing) = tokio::fs::metadata(&self.path).await {
            tokio::fs::File::create(&staging)
                .await
                .map_err(|err| err.to_string())?;
            tokio::fs::set_permissions(&staging, existing.permissions())
                .await
                .map_err(|err| err.to_string())?;
        }
        tokio::fs::write(&staging, raw)
            .await
            .map_err(|err| err.to_string())?;
        tokio::fs::rename(&staging, &self.path)
            .await
            .map_err(|err| err.to_string())
    }

    pub async fn append_note(
        &self,
        note: MemoryNote,
        max_notes: usize,
    ) -> Result<MemoryState, String> {
        let _writing = WRITES.lock().await;
        let mut state = self.load().await?;
        state.notes.push(note);
        // Automatic summaries make room first; notes the user wrote are kept.
        while state.notes.len() > max_notes {
            let oldest = state
                .notes
                .iter()
                .position(|note| note.kind == "session-summary")
                .unwrap_or(0);
            state.notes.remove(oldest);
        }
        self.save(&state).await?;
        Ok(state)
    }

    /// Delete the note with this id, or every note saved by the session with this id.
    /// Returns how many were removed.
    pub async fn forget(&self, key: &str) -> Result<usize, String> {
        let _writing = WRITES.lock().await;
        let mut state = self.load().await?;
        let before = state.notes.len();
        state
            .notes
            .retain(|note| note.id != key && note.title.as_deref() != Some(key));
        let removed = before - state.notes.len();
        if removed > 0 {
            self.save(&state).await?;
        }
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_full_store_drops_summaries_before_user_notes() {
        let dir = tempfile::tempdir().expect("dir");
        let store = MemoryStore::new(dir.path().join("memory.json"));
        for (id, kind) in [
            ("mine", "note"),
            ("s1", "session-summary"),
            ("s2", "session-summary"),
        ] {
            let note = MemoryNote {
                id: id.into(),
                created_at: Utc::now(),
                kind: kind.into(),
                title: None,
                content: "x".into(),
            };
            store.append_note(note, 2).await.expect("append");
        }

        let state = store.load().await.expect("load");
        let ids: Vec<_> = state.notes.iter().map(|note| note.id.as_str()).collect();
        assert_eq!(ids, ["mine", "s2"]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn saving_keeps_the_file_private() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("dir");
        let store = MemoryStore::new(dir.path().join("memory.json"));
        store.save(&MemoryState::default()).await.expect("create");
        std::fs::set_permissions(store.path(), std::fs::Permissions::from_mode(0o600))
            .expect("chmod");

        store.save(&MemoryState::default()).await.expect("replace");

        let mode = std::fs::metadata(store.path()).expect("stat").permissions();
        assert_eq!(mode.mode() & 0o777, 0o600);
    }

    #[tokio::test]
    async fn forget_removes_by_note_id_or_session_id() {
        let dir = tempfile::tempdir().expect("dir");
        let store = MemoryStore::new(dir.path().join("memory.json"));
        for (id, session) in [("note-1", "s1"), ("note-2", "s1"), ("note-3", "s2")] {
            let note = MemoryNote {
                id: id.into(),
                created_at: Utc::now(),
                kind: "note".into(),
                title: Some(session.into()),
                content: "x".into(),
            };
            store.append_note(note, 10).await.expect("append");
        }

        assert_eq!(store.forget("s1").await, Ok(2));
        assert_eq!(store.forget("note-3").await, Ok(1));
        assert_eq!(store.forget("note-3").await, Ok(0));
        assert!(store.load().await.expect("load").notes.is_empty());
    }
}
