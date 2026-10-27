use infinity_agent_core::ThreadId;
use std::path::Path;
use std::{collections::HashMap, path::PathBuf};

use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::persist::{self, PersistError, SESSIONS_VERSION};

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SessionEntry {
    pub cwd: PathBuf,
    /// When true, only user text input should re-awaken the agent.
    #[serde(default)]
    pub shut_down: bool,
    /// When true, the agent is idle (no active work).
    #[serde(default)]
    pub idle: bool,
    /// When true, the session has been migrated away and should not be displayed.
    #[serde(default)]
    pub archived: bool,
}

impl SessionEntry {
    pub fn status(&self, has_pending_choices: bool) -> infinity_protocol::SessionStatus {
        if self.archived {
            infinity_protocol::SessionStatus::Archived
        } else if has_pending_choices {
            infinity_protocol::SessionStatus::WaitingForChoice
        } else if self.idle {
            infinity_protocol::SessionStatus::Idle
        } else if self.shut_down {
            infinity_protocol::SessionStatus::Stopped
        } else {
            infinity_protocol::SessionStatus::Running
        }
    }
}

/// The session index (`{state_dir}/sessions.json`): every session's working
/// directory and lifecycle flags, keyed by root thread id. Written atomically
/// (see [`crate::persist::write_atomic`]) so a crash mid-save never leaves a
/// truncated index.
#[derive(Serialize, Deserialize)]
pub struct SessionStore {
    /// Format version (see [`SESSIONS_VERSION`]); absent in files written
    /// before versioning. Read and checked by
    /// [`persist::read_versioned_json`] before the rest of the file is
    /// interpreted.
    #[serde(default)]
    pub version: u32,
    pub sessions: HashMap<ThreadId, SessionEntry>,
    #[serde(skip)]
    path: String,
    #[serde(skip)]
    change_tx: Option<mpsc::UnboundedSender<ThreadId>>,
}

impl SessionStore {
    /// Load the index from `path`. A missing file yields an empty store.
    ///
    /// Any other failure — an unreadable or corrupt file, or one written by a
    /// newer daemon — is an error rather than an empty store: the next
    /// [`save`](Self::save) would otherwise replace the file and lose every
    /// session in it.
    pub fn load(
        path: &str,
        change_tx: mpsc::UnboundedSender<ThreadId>,
    ) -> Result<Self, PersistError> {
        Ok(Self {
            version: SESSIONS_VERSION,
            sessions: Self::read_sessions(Path::new(path))?,
            path: path.to_owned(),
            change_tx: Some(change_tx),
        })
    }

    fn read_sessions(path: &Path) -> Result<HashMap<ThreadId, SessionEntry>, PersistError> {
        let Some((version, mut value)) = persist::read_versioned_json(path, SESSIONS_VERSION)?
        else {
            return Ok(HashMap::new());
        };
        let corrupt = |e: serde_json::Error| PersistError::Corrupt {
            path: path.display().to_string(),
            detail: e.to_string(),
        };
        // Pre-versioning files came in two layouts, told apart by the shape
        // of `sessions`: the original list of entries, and the map that
        // versioning kept (version 1 only adds the field).
        if version == persist::LEGACY_VERSION && value.get("sessions").is_some_and(|s| s.is_array())
        {
            #[derive(Deserialize)]
            struct LegacyEntry {
                thread_id: ThreadId,
            }
            let legacy: Vec<LegacyEntry> =
                serde_json::from_value(value["sessions"].take()).map_err(corrupt)?;
            let cwd = std::env::current_dir().expect("failed to get current directory");
            return Ok(legacy
                .into_iter()
                .map(|e| {
                    (
                        e.thread_id,
                        SessionEntry {
                            cwd: cwd.clone(),
                            shut_down: false,
                            idle: false,
                            archived: false,
                        },
                    )
                })
                .collect());
        }
        Ok(serde_json::from_value::<Self>(value)
            .map_err(corrupt)?
            .sessions)
    }

    pub fn save(&self) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        persist::write_json_atomic(Path::new(&self.path), self)?;
        Ok(())
    }

    pub fn notify(&self, session_id: &ThreadId<str>) {
        if let Some(ref tx) = self.change_tx {
            let _ = tx.send(session_id.to_owned());
        }
    }

    pub fn create(&mut self, session_id: &ThreadId<str>, cwd: PathBuf) {
        self.sessions.insert(
            session_id.to_owned(),
            SessionEntry {
                cwd,
                shut_down: false,
                idle: false,
                archived: false,
            },
        );
        self.notify(session_id);
    }

    pub fn get_cwd(&self, session_id: &ThreadId<str>) -> &PathBuf {
        &self
            .sessions
            .get(session_id)
            .expect("bug: session not found in store")
            .cwd
    }

    pub fn mark_shut_down(&mut self, session_id: &ThreadId<str>) {
        if let Some(entry) = self.sessions.get_mut(session_id) {
            entry.shut_down = true;
            self.notify(session_id);
        }
    }

    pub fn clear_shut_down(&mut self, session_id: &ThreadId<str>) -> bool {
        tracing::trace!("Clearing shut down status for {}", session_id);
        if let Some(entry) = self.sessions.get_mut(session_id)
            && entry.shut_down
        {
            entry.shut_down = false;
            self.notify(session_id);
            return true;
        }
        false
    }

    pub fn mark_idle(&mut self, session_id: &ThreadId<str>) {
        if let Some(entry) = self.sessions.get_mut(session_id)
            && !entry.idle
        {
            entry.idle = true;
            self.notify(session_id);
        }
    }

    pub fn clear_idle(&mut self, session_id: &ThreadId<str>) -> bool {
        if let Some(entry) = self.sessions.get_mut(session_id)
            && entry.idle
        {
            entry.idle = false;
            self.notify(session_id);
            return true;
        }
        false
    }

    pub fn is_idle(&self, session_id: &ThreadId<str>) -> bool {
        self.sessions
            .get(session_id)
            .map(|e| e.idle)
            .unwrap_or(false)
    }

    pub fn is_shut_down(&self, session_id: &ThreadId<str>) -> bool {
        self.sessions
            .get(session_id)
            .map(|e| e.shut_down)
            .unwrap_or(false)
    }

    pub fn mark_archived(&mut self, session_id: &ThreadId<str>) {
        if let Some(entry) = self.sessions.get_mut(session_id) {
            entry.archived = true;
            self.notify(session_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(path: &Path) -> Result<SessionStore, PersistError> {
        let (tx, _rx) = mpsc::unbounded_channel();
        SessionStore::load(&path.to_string_lossy(), tx)
    }

    /// Both pre-versioning layouts load; saving writes the versioned one.
    #[test]
    fn legacy_layouts_load() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("sessions.json");

        std::fs::write(&path, br#"{"sessions": [{"thread_id": "a"}]}"#).expect("write");
        let store = load(&path).expect("legacy list");
        assert!(store.sessions.contains_key(ThreadId::from_ref("a")));

        std::fs::write(
            &path,
            br#"{"sessions": {"b": {"cwd": "/x", "shut_down": true}}}"#,
        )
        .expect("write");
        let store = load(&path).expect("legacy map");
        assert!(store.is_shut_down(ThreadId::from_ref("b")));
        store.save().expect("save");
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).expect("read")).expect("parse");
        assert_eq!(saved["version"], serde_json::json!(SESSIONS_VERSION));
    }

    /// An index the daemon cannot interpret — corrupt, or from a newer
    /// daemon in a layout it does not recognize — fails to load instead of
    /// yielding an empty store whose next save would erase it.
    #[test]
    fn unreadable_index_is_an_error_not_an_empty_store() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("sessions.json");
        for contents in [
            "{ torn".to_owned(),
            format!(
                r#"{{"version": {}, "sessions": [{{"id": "a"}}]}}"#,
                SESSIONS_VERSION + 1
            ),
        ] {
            std::fs::write(&path, &contents).expect("write");
            assert!(load(&path).is_err(), "{contents}");
            assert_eq!(std::fs::read_to_string(&path).expect("read"), contents);
        }
    }
}
