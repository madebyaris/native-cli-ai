use nca_common::session::{SessionSnapshot, SessionState};
use std::path::{Path, PathBuf};

/// Persists and loads session state to/from disk.
pub struct SessionStore {
    sessions_dir: PathBuf,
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
        validate_session_id(&session.meta.id)?;
        let path = self.sessions_dir.join(format!("{}.json", session.meta.id));
        let json = serde_json::to_string(session)
            .map_err(|e| SessionStoreError::Serialize(e.to_string()))?;

        tokio::fs::create_dir_all(&self.sessions_dir)
            .await
            .map_err(|e| SessionStoreError::Io(e.to_string()))?;

        tokio::fs::write(&path, json)
            .await
            .map_err(|e| SessionStoreError::Io(e.to_string()))?;

        Ok(())
    }

    pub async fn load(&self, session_id: &str) -> Result<SessionState, SessionStoreError> {
        validate_session_id(session_id)?;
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
        self.load(session_id)
            .await
            .map(|session| session.snapshot())
    }

    pub async fn list(&self) -> Result<Vec<String>, SessionStoreError> {
        let mut ids = Vec::new();
        if !self.sessions_dir.exists() {
            return Ok(ids);
        }
        let mut entries = tokio::fs::read_dir(&self.sessions_dir)
            .await
            .map_err(|e| SessionStoreError::Io(e.to_string()))?;

        while let Some(entry) = entries
            .next_entry()
            .await
            .map_err(|e| SessionStoreError::Io(e.to_string()))?
        {
            if let Some(name) = entry.file_name().to_str()
                && let Some(id) = name.strip_suffix(".json")
            {
                ids.push(id.to_string());
            }
        }

        Ok(ids)
    }

    /// Remove the persisted state and event log for one session. Missing files
    /// are fine: deleting a session that was never saved is a no-op.
    pub async fn delete(&self, session_id: &str) -> Result<(), SessionStoreError> {
        validate_session_id(session_id)?;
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
    #[error("invalid session id '{0}'")]
    InvalidId(String),
}

/// Session ids become file names. Reject path separators and `..` so a client
/// cannot read or write outside the sessions directory.
pub fn validate_session_id(session_id: &str) -> Result<(), SessionStoreError> {
    if session_id.is_empty()
        || session_id.contains('/')
        || session_id.contains('\\')
        || session_id.contains("..")
        || session_id.contains('\0')
    {
        return Err(SessionStoreError::InvalidId(session_id.to_string()));
    }
    Ok(())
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

    #[tokio::test]
    async fn rejects_session_ids_that_escape_the_sessions_directory() {
        let dir = tempfile::tempdir().expect("dir");
        let store = SessionStore::new(dir.path());
        for id in ["../etc/passwd", "a/b", "a\\b", ".."] {
            let error = store.load(id).await.expect_err(id);
            assert!(
                matches!(error, SessionStoreError::InvalidId(_)),
                "{id}: {error}"
            );
        }
    }
}
