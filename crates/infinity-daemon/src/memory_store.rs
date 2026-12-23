//! The daemon's stores: the core in-memory stores wrapped with crash-safe
//! per-thread file persistence and daemon-only bookkeeping.
//!
//! All shared [`ConversationStore`] / [`StateStore`] semantics (spawn orders,
//! ancestor chains, compaction cutoffs, dedup sets, subscriptions, metadata)
//! live in `infinity_agent_core::stores` — the trait impls here are pure
//! delegation. This module layers on top:
//!
//! - lazy per-thread loading from and saving to the files below,
//! - daemon-only per-thread extras ([`ThreadExtras`]: title, children,
//!   token totals, timestamps, the selected model),
//! - transient and persisted views,
//! - session serialization for migration.
//!
//! # On-disk layout
//!
//! Under the threads directory (`{state_dir}/threads`):
//!
//! | file | contents | write pattern |
//! |---|---|---|
//! | `{thread_id}.jsonl` | conversation log: messages (inputs with their dedup ids) and compaction summaries | append-only ([`ThreadLog`]) |
//! | `{thread_id}.meta.json` | [`ThreadMeta`]: core thread info + daemon extras | atomic replace |
//! | `{thread_id}.views.json` | RAP views (`view_type → content`) | atomic replace |
//!
//! Under the state directory (`{state_dir}/state`):
//!
//! | file | contents | write pattern |
//! |---|---|---|
//! | `{thread_id}.state.json` | subscriptions, pending user choices, session metadata | atomic replace |
//!
//! The conversation log is the single source of truth for everything that is
//! derived from the conversation. In particular processed (dedup) message ids
//! are *not* stored separately: each input entry carries its dedup id, and
//! [`ConversationStore::is_message_processed`] looks ids up in the loaded
//! log, so an input and its dedup id are always written together.
//!
//! Every file is versioned (see [`crate::persist`]). Threads persisted by
//! older daemons (a whole-snapshot `{thread_id}.json` instead of the log, and
//! unversioned metadata/state files) are migrated on first load; the legacy
//! snapshot file is left in place and ignored once the log exists.

use async_trait::async_trait;
use infinity_agent_core::ThreadId;
use infinity_agent_core::message::{InfinityMessage, InputMessage};
use infinity_agent_core::stores::{
    self as core_stores, CompactionSummary, ThreadInfo, ThreadState,
};
use infinity_agent_core::system::UserChoice;
use infinity_agent_core::traits::{ConversationStore, PendingInputs, StateStore, ThreadSpawn};
use infinity_protocol::ModelRef;
use infinity_provider_protocol::message::Message;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[cfg(test)]
use crate::persist::THREAD_LOG_VERSION;
use crate::persist::{
    self, LoadedThreadLog, PersistError, THREAD_META_VERSION, THREAD_STATE_VERSION,
    THREAD_VIEWS_VERSION, ThreadLog, ThreadLogEntry,
};

// ── Error type ──

#[derive(Debug)]
pub struct MemoryError(pub String);
impl std::fmt::Display for MemoryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::error::Error for MemoryError {}

impl From<core_stores::InMemoryStoreError> for MemoryError {
    fn from(e: core_stores::InMemoryStoreError) -> Self {
        MemoryError(e.to_string())
    }
}

impl From<PersistError> for MemoryError {
    fn from(e: PersistError) -> Self {
        MemoryError(e.to_string())
    }
}

// ── File paths ──

fn log_path(dir: &Path, thread_id: &ThreadId<str>) -> PathBuf {
    dir.join(format!("{thread_id}.jsonl"))
}

/// The pre-log whole-snapshot file written by older daemons.
fn legacy_snapshot_path(dir: &Path, thread_id: &ThreadId<str>) -> PathBuf {
    dir.join(format!("{thread_id}.json"))
}

fn meta_path(dir: &Path, thread_id: &ThreadId<str>) -> PathBuf {
    dir.join(format!("{thread_id}.meta.json"))
}

fn views_path(dir: &Path, thread_id: &ThreadId<str>) -> PathBuf {
    dir.join(format!("{thread_id}.views.json"))
}

fn state_path(dir: &Path, thread_id: &ThreadId<str>) -> PathBuf {
    dir.join(format!("{thread_id}.state.json"))
}

/// Decode a document whose version has already been checked into its typed
/// layout, reporting a mismatch as corruption.
fn decode<T: serde::de::DeserializeOwned>(
    path: &Path,
    value: serde_json::Value,
) -> Result<T, MemoryError> {
    serde_json::from_value(value)
        .map_err(|e| MemoryError(format!("{}: corrupt: {e}", path.display())))
}

// ── Persistent conversation store backed by shared in-memory semantics ──

#[derive(Clone)]
pub struct PersistentConversationStore {
    /// The shared store semantics (threads, messages, compaction summaries).
    core: core_stores::InMemoryConversationStore,
    /// Daemon-only per-thread bookkeeping. Invariant: a thread has an entry
    /// here iff it has one in `core` (both are created together by the
    /// spawn/load/import paths of this wrapper).
    extras: Arc<Mutex<HashMap<ThreadId, ThreadExtras>>>,
    /// Directory where per-thread files are stored. `None` disables persistence.
    dir: Option<PathBuf>,
    /// Tracks which thread IDs have had their conversation log loaded.
    loaded: Arc<Mutex<HashSet<ThreadId>>>,
    /// Tracks which thread IDs have had their metadata loaded from disk.
    metadata_loaded: Arc<Mutex<HashSet<ThreadId>>>,
    /// Tracks which thread IDs have had their views loaded from disk. Views
    /// are tracked separately from the conversation so an unreadable views
    /// file can only affect views, never the conversation.
    views_loaded: Arc<Mutex<HashSet<ThreadId>>>,
    /// Optional sender to notify session store of changes (for SessionsUpdated broadcasts).
    change_tx: Option<tokio::sync::mpsc::UnboundedSender<ThreadId>>,
    /// Per-thread active views, keyed by thread_id → (view_type → content).
    /// Persisted separately to `{thread_id}.views.json`.
    views: Arc<Mutex<HashMap<ThreadId, HashMap<String, serde_json::Value>>>>,
    /// The global default model, used for new threads and backfilled into
    /// metadata serialized before models were tracked per-thread.
    default_model: ModelRef,
    /// Source of new thread ids (deterministic in tests).
    id_source: Arc<dyn crate::ids::IdSource>,
}

/// Daemon-only per-thread bookkeeping, layered on top of the core store's
/// [`ThreadInfo`].
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct ThreadExtras {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    children: Vec<ThreadId>,
    #[serde(default)]
    total_tokens_used: usize,
    #[serde(default)]
    last_updated: String,
    /// The model selected for this specific thread. There is no parent-thread
    /// fallback: every thread gets the global default at creation time.
    /// Metadata serialized before models were tracked per-thread lacks this
    /// field; it is backfilled with the store's default model on load (see
    /// [`PersistentConversationStore::backfill_selected_model`]).
    #[serde(default = "unset_model_ref")]
    selected_model: ModelRef,
}

impl ThreadExtras {
    fn new(selected_model: ModelRef) -> Self {
        Self {
            title: None,
            children: Vec::new(),
            total_tokens_used: 0,
            last_updated: String::new(),
            selected_model,
        }
    }
}

/// The serialization shape of a thread's metadata (the body of
/// `{thread_id}.meta.json` and the `metadata` field of [`SerializedThread`]):
/// the core [`ThreadInfo`] and the daemon's [`ThreadExtras`] flattened into
/// one object, byte-compatible with the format written before the
/// core/daemon store split.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct ThreadMeta {
    #[serde(flatten)]
    pub(crate) info: ThreadInfo,
    #[serde(flatten)]
    pub(crate) extras: ThreadExtras,
}

/// `{thread_id}.meta.json`: a [`ThreadMeta`] plus the format version. Files
/// written before versioning lack the field (version
/// [`persist::LEGACY_VERSION`]); the layout is otherwise identical.
#[derive(Serialize, Deserialize)]
struct ThreadMetaFile {
    /// Read and checked by [`persist::read_versioned_json`] before the rest
    /// of the file is interpreted.
    #[serde(default)]
    version: u32,
    #[serde(flatten)]
    meta: ThreadMeta,
}

/// `{thread_id}.views.json`. Files written before versioning (version
/// [`persist::LEGACY_VERSION`]) were the bare `views` map; see
/// [`PersistentConversationStore::ensure_views_loaded`].
#[derive(Serialize, Deserialize)]
struct ViewsFile {
    version: u32,
    views: HashMap<String, serde_json::Value>,
}

/// `{thread_id}.state.json`: a thread's [`ThreadState`] plus the format
/// version. Files written before versioning carried a `processed_message_ids`
/// field; it is ignored on load (processed ids are looked up in the
/// conversation log, see the module docs).
#[derive(Serialize, Deserialize)]
struct ThreadStateFile {
    /// Read and checked by [`persist::read_versioned_json`] before the rest
    /// of the file is interpreted.
    #[serde(default)]
    version: u32,
    #[serde(default)]
    metadata: Option<serde_json::Value>,
    #[serde(default)]
    subscriptions: HashSet<rap_protocol::ToolCallId>,
    #[serde(default)]
    pending_user_choices: Vec<UserChoice>,
}

/// Serde default marking `selected_model` as absent in old serialized
/// metadata; replaced with the store's default model on load. The empty
/// provider id is a safe sentinel because the daemon's `ModelCatalog` asserts
/// that registered provider ids are never empty.
fn unset_model_ref() -> ModelRef {
    ModelRef {
        provider_id: String::new(),
        model_id: String::new(),
    }
}

/// A thread's full conversation, as exchanged in [`SerializedThread`] (the
/// daemon-to-daemon migration wire format) and as read from the legacy
/// whole-snapshot `{thread_id}.json` file.
#[derive(Serialize)]
pub(crate) struct ThreadSnapshot {
    /// Entries with their dedup ids (`None` for content the runtime created
    /// itself; files and peers predating optional ids always carry one).
    messages: Vec<(InfinityMessage, Option<String>)>,
    #[serde(default)]
    compaction_summaries: Vec<CompactionSummary>,
}

impl From<ThreadSnapshot> for LoadedThreadLog {
    fn from(s: ThreadSnapshot) -> Self {
        LoadedThreadLog {
            messages: s.messages,
            compaction_summaries: s.compaction_summaries,
            pending_inputs: PendingInputs::default(),
        }
    }
}

/// Helper struct for deserializing the new format directly.
#[derive(Deserialize)]
struct NewThreadSnapshot {
    messages: Vec<(InfinityMessage, Option<String>)>,
    #[serde(default)]
    compaction_summaries: Vec<CompactionSummary>,
}

/// Helper struct for deserializing the old format (legacy bare Messages + display_as sidecar).
#[derive(Deserialize)]
struct OldThreadSnapshot {
    #[serde(default)]
    messages: Vec<(Message, String)>,
    #[serde(default, deserialize_with = "deserialize_legacy_display_as_map")]
    display_as: HashMap<String, Vec<rap_protocol::DisplaySegment>>,
    #[serde(default)]
    compaction_summaries: Vec<CompactionSummary>,
}

/// Custom deserializer for ThreadSnapshot that handles both old format
/// (legacy bare Messages + display_as map) and new format (InfinityMessage).
impl<'de> Deserialize<'de> for ThreadSnapshot {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw: serde_json::Value = Deserialize::deserialize(deserializer)?;

        // Try new format first, fall back to old format
        if let Ok(new) = serde_json::from_value::<NewThreadSnapshot>(raw.clone()) {
            return Ok(ThreadSnapshot {
                messages: new.messages,
                compaction_summaries: new.compaction_summaries,
            });
        }

        let old: OldThreadSnapshot =
            serde_json::from_value(raw).map_err(serde::de::Error::custom)?;

        let messages = old
            .messages
            .into_iter()
            .map(|(msg, id)| {
                let mut inf = InfinityMessage::from_message(msg);
                if let InfinityMessage::ToolResult {
                    ref result,
                    ref mut display_segments,
                } = inf
                    && let Some(segs) = old.display_as.get(&result.id)
                {
                    *display_segments = Some(segs.clone());
                }
                (inf, Some(id))
            })
            .collect();

        Ok(ThreadSnapshot {
            messages,
            compaction_summaries: old.compaction_summaries,
        })
    }
}

/// Deserialize the legacy display_as map, handling both old String and new Vec<DisplaySegment> formats.
fn deserialize_legacy_display_as_map<'de, D>(
    deserializer: D,
) -> Result<HashMap<String, Vec<rap_protocol::DisplaySegment>>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw: HashMap<String, serde_json::Value> = HashMap::deserialize(deserializer)?;
    let mut result = HashMap::new();
    for (k, v) in raw {
        let segments = match v {
            serde_json::Value::String(s) => vec![rap_protocol::DisplaySegment::Text(s)],
            serde_json::Value::Array(_) => {
                serde_json::from_value(v).map_err(serde::de::Error::custom)?
            }
            _ => continue,
        };
        result.insert(k, segments);
    }
    Ok(result)
}

#[derive(Serialize, Deserialize)]
pub(crate) struct SerializedThread {
    pub metadata: ThreadMeta,
    pub snapshot: ThreadSnapshot,
    #[serde(default)]
    pub views: HashMap<String, serde_json::Value>,
}

impl PersistentConversationStore {
    /// Create a store that persists each thread to its own files under `dir`.
    /// `default_model` is assigned to new threads and backfilled into metadata
    /// that predates per-thread model tracking. `id_source` generates ids for
    /// newly spawned threads (deterministic in tests).
    pub fn new_with_dir(
        dir: impl AsRef<Path>,
        default_model: ModelRef,
        id_source: Arc<dyn crate::ids::IdSource>,
    ) -> Self {
        let dir = dir.as_ref().to_path_buf();
        if let Err(error) = std::fs::create_dir_all(&dir) {
            tracing::error!(dir = %dir.display(), %error, "failed to create threads directory");
        }
        Self {
            core: core_stores::InMemoryConversationStore::new(),
            extras: Arc::new(Mutex::new(HashMap::new())),
            dir: Some(dir),
            loaded: Arc::new(Mutex::new(HashSet::new())),
            metadata_loaded: Arc::new(Mutex::new(HashSet::new())),
            views_loaded: Arc::new(Mutex::new(HashSet::new())),
            change_tx: None,
            views: Arc::new(Mutex::new(HashMap::new())),
            default_model,
            id_source,
        }
    }

    /// Replace an unset `selected_model` (from metadata serialized before
    /// models were tracked per-thread) with the store's default model.
    fn backfill_selected_model(&self, extras: &mut ThreadExtras) {
        if extras.selected_model.provider_id.is_empty() {
            extras.selected_model = self.default_model.clone();
        }
    }

    /// Set the change notification sender. Called after construction.
    pub fn set_change_tx(&mut self, tx: tokio::sync::mpsc::UnboundedSender<ThreadId>) {
        self.change_tx = Some(tx);
    }

    /// Migration: if a thread's last_updated / total_tokens_used is empty, try to
    /// restore them from the legacy `sessions.json` (parent of the threads dir).
    fn migrate_from_session_store(&self, thread_id: &ThreadId<str>, threads_dir: &Path) {
        {
            let extras = self.extras.lock().expect("bug: mutex poisoned");
            match extras.get(thread_id) {
                Some(e) if e.last_updated.is_empty() => {}
                _ => return,
            }
        }

        let sessions_path = threads_dir.join("../sessions.json");
        let Ok(json) = std::fs::read_to_string(&sessions_path) else {
            return;
        };
        let Ok(val) = serde_json::from_str::<serde_json::Value>(&json) else {
            return;
        };
        let Some(entry) = val.get("sessions").and_then(|s| s.get(thread_id.as_str())) else {
            return;
        };

        let last_updated = entry
            .get("last_updated")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();
        let total_tokens_used = entry
            .get("total_tokens_used")
            .and_then(|v| v.as_u64())
            .unwrap_or(0) as usize;

        if last_updated.is_empty() && total_tokens_used == 0 {
            return;
        }

        {
            let mut extras = self.extras.lock().expect("bug: mutex poisoned");
            if let Some(e) = extras.get_mut(thread_id) {
                e.last_updated = last_updated;
                e.total_tokens_used = total_tokens_used;
            }
        }
        self.save_thread_metadata_logged(thread_id);
    }

    /// Notify that a session's thread tree changed.
    fn notify_session(&self, thread_id: &ThreadId<str>) {
        if let Some(ref tx) = self.change_tx {
            let root = self.get_root_thread_id(thread_id);
            let _ = tx.send(root);
        }
    }

    /// Combine the core store's info and the daemon extras into the
    /// serialization shape, if the thread exists in both.
    fn thread_meta(&self, thread_id: &ThreadId<str>) -> Option<ThreadMeta> {
        let info = self.core.thread_info(thread_id)?;
        let extras = self
            .extras
            .lock()
            .expect("bug: mutex poisoned")
            .get(thread_id)
            .cloned()?;
        Some(ThreadMeta { info, extras })
    }

    /// Restore a thread's metadata from its serialization shape (splitting
    /// it between the core store and the daemon extras).
    fn restore_thread_meta(&self, thread_id: &ThreadId<str>, mut meta: ThreadMeta) {
        self.backfill_selected_model(&mut meta.extras);
        self.core.set_thread_info(thread_id, meta.info);
        self.extras
            .lock()
            .expect("bug: mutex poisoned")
            .insert(thread_id.to_owned(), meta.extras);
    }

    /// Atomically write a single thread's metadata to `{dir}/{thread_id}.meta.json`.
    fn save_thread_metadata(&self, thread_id: &ThreadId<str>) -> Result<(), MemoryError> {
        let Some(ref dir) = self.dir else {
            return Ok(());
        };
        let Some(meta) = self.thread_meta(thread_id) else {
            return Ok(());
        };
        persist::write_json_atomic(
            &meta_path(dir, thread_id),
            &ThreadMetaFile {
                version: THREAD_META_VERSION,
                meta,
            },
        )?;
        Ok(())
    }

    /// [`Self::save_thread_metadata`] for synchronous callers that cannot
    /// propagate the error: it is logged instead (the in-memory state stays
    /// authoritative and the next successful save catches up).
    fn save_thread_metadata_logged(&self, thread_id: &ThreadId<str>) {
        if let Err(error) = self.save_thread_metadata(thread_id) {
            tracing::error!(%thread_id, %error, "failed to persist thread metadata");
        }
    }

    /// Append committed conversation entries to the thread's log.
    fn append_log(
        &self,
        thread_id: &ThreadId<str>,
        entries: &[ThreadLogEntry],
    ) -> Result<(), MemoryError> {
        let Some(ref dir) = self.dir else {
            return Ok(());
        };
        ThreadLog {
            path: &log_path(dir, thread_id),
            thread_id,
        }
        .append(entries)?;
        Ok(())
    }

    /// Replace the thread's whole conversation log with the in-memory
    /// contents (import/migration only; ordinary writes append).
    fn rewrite_log(&self, thread_id: &ThreadId<str>) -> Result<(), MemoryError> {
        let Some(ref dir) = self.dir else {
            return Ok(());
        };
        let contents = LoadedThreadLog {
            messages: self.core.thread_messages(thread_id).unwrap_or_default(),
            compaction_summaries: self.core.thread_compaction_summaries(thread_id),
            pending_inputs: self.core.thread_pending_inputs(thread_id),
        };
        ThreadLog {
            path: &log_path(dir, thread_id),
            thread_id,
        }
        .rewrite(&contents)?;
        Ok(())
    }

    /// Ensure a thread's metadata (core info + extras) is loaded from disk.
    /// Tries `.meta.json` first; falls back to extracting from the legacy
    /// `.json` snapshot and writes the `.meta.json` for future fast loads.
    ///
    /// On failure the thread is *not* marked loaded (so nothing is saved over
    /// the unreadable file) and the error is returned.
    fn ensure_thread_metadata_loaded(&self, thread_id: &ThreadId<str>) -> Result<(), MemoryError> {
        let Some(ref dir) = self.dir else {
            return Ok(());
        };

        let mut meta_loaded = self.metadata_loaded.lock().expect("bug: mutex poisoned");
        if meta_loaded.contains(thread_id) {
            return Ok(());
        }

        // Never overwrite a thread that already exists in memory (e.g. it
        // was created via ensure_root_thread before anything was persisted).
        let already_in_memory = self.core.thread_info(thread_id).is_some();

        let meta_file = meta_path(dir, thread_id);
        match persist::read_versioned_json(&meta_file, THREAD_META_VERSION)? {
            Some((version, value)) => {
                // Versions 0 and 1 share a layout (1 only adds the field).
                let file: ThreadMetaFile = decode(&meta_file, value)?;
                if !already_in_memory {
                    let outdated = version < THREAD_META_VERSION;
                    self.restore_thread_meta(thread_id, file.meta);
                    if outdated {
                        // Upgrade eagerly so every file on disk is at the
                        // current version once it has been read.
                        self.save_thread_metadata(thread_id)?;
                    }
                }
            }
            None => {
                // Fall back: extract thread_info from the legacy snapshot file.
                let full_path = legacy_snapshot_path(dir, thread_id);
                if let Some(mut val) = persist::read_json::<serde_json::Value>(&full_path)?
                    && let Some(info_val) = val.get_mut("thread_info")
                    && !already_in_memory
                {
                    let meta: ThreadMeta = decode(&full_path, info_val.take())?;
                    self.restore_thread_meta(thread_id, meta);
                    // Migrate: write the .meta.json for next time.
                    self.save_thread_metadata(thread_id)?;
                }
            }
        }

        // Migration: restore title/last_updated from legacy sessions.json
        self.migrate_from_session_store(thread_id, dir);

        meta_loaded.insert(thread_id.to_owned());
        Ok(())
    }

    /// [`Self::ensure_thread_metadata_loaded`] for synchronous getters that
    /// cannot propagate the error: it is logged and `false` returned, so the
    /// caller falls back to its "unknown thread" answer and skips any save.
    fn metadata_loaded_or_log(&self, thread_id: &ThreadId<str>) -> bool {
        match self.ensure_thread_metadata_loaded(thread_id) {
            Ok(()) => true,
            Err(error) => {
                tracing::error!(%thread_id, %error, "failed to load thread metadata");
                false
            }
        }
    }

    /// Ensure a thread's conversation (messages, compaction summaries) is
    /// loaded. Calls `ensure_thread_metadata_loaded` first.
    ///
    /// Loads the thread's log, recovering the longest valid prefix after a
    /// crash (see [`ThreadLog::load`]). A thread with no log but a legacy
    /// whole-snapshot `{thread_id}.json` is migrated: the log is written
    /// (atomically) from the snapshot and used from then on.
    fn ensure_thread_loaded(&self, thread_id: &ThreadId<str>) -> Result<(), MemoryError> {
        self.ensure_thread_metadata_loaded(thread_id)?;

        let Some(ref dir) = self.dir else {
            return Ok(());
        };

        let mut loaded = self.loaded.lock().expect("bug: mutex poisoned");
        if loaded.contains(thread_id) {
            return Ok(());
        }

        let path = log_path(dir, thread_id);
        let log = ThreadLog {
            path: &path,
            thread_id,
        };
        let contents = match log.load()? {
            Some(contents) => Some(contents),
            None => self.migrate_legacy_snapshot(dir, &log)?,
        };
        if let Some(contents) = contents {
            assert!(
                !self.core.set_thread_messages(thread_id, contents.messages),
                "bug: thread {thread_id} messages loaded twice"
            );
            assert!(
                !self
                    .core
                    .set_thread_compaction_summaries(thread_id, contents.compaction_summaries),
                "bug: thread {thread_id} compaction summaries loaded twice"
            );
            assert!(
                !self
                    .core
                    .set_thread_pending_inputs(thread_id, contents.pending_inputs),
                "bug: thread {thread_id} pending inputs loaded twice"
            );
        }

        loaded.insert(thread_id.to_owned());
        Ok(())
    }

    /// If a legacy whole-snapshot `{thread_id}.json` exists, convert it into
    /// the thread's log (written atomically, so a crash mid-migration simply
    /// retries next time) and return its contents. The legacy file is left
    /// in place; it is never read again once the log exists.
    fn migrate_legacy_snapshot(
        &self,
        dir: &Path,
        log: &ThreadLog<'_>,
    ) -> Result<Option<LoadedThreadLog>, MemoryError> {
        let legacy = legacy_snapshot_path(dir, log.thread_id);
        let Some(snapshot) = persist::read_json::<ThreadSnapshot>(&legacy)? else {
            return Ok(None);
        };
        let contents = LoadedThreadLog::from(snapshot);
        log.rewrite(&contents)?;
        tracing::info!(
            thread_id = %log.thread_id,
            messages = contents.messages.len(),
            "migrated legacy thread snapshot to the conversation log"
        );
        Ok(Some(contents))
    }

    /// Whether metadata exists for this thread (in memory or on disk).
    pub fn has_thread(&self, thread_id: &ThreadId<str>) -> bool {
        self.metadata_loaded_or_log(thread_id);
        self.core.thread_info(thread_id).is_some()
    }

    /// Resolve a thread ID to its root thread ID (i.e. the session ID).
    pub fn get_root_thread_id(&self, thread_id: &ThreadId<str>) -> ThreadId {
        self.metadata_loaded_or_log(thread_id);
        self.core
            .thread_info(thread_id)
            .map(|t| t.root_thread_id)
            .unwrap_or_else(|| thread_id.to_owned())
    }

    /// Get the parent thread ID, if any.
    pub fn get_thread_parent_id(&self, thread_id: &ThreadId<str>) -> Option<ThreadId> {
        self.metadata_loaded_or_log(thread_id);
        self.core
            .thread_info(thread_id)
            .and_then(|t| t.parent_thread_id)
    }

    /// Set the title for a thread.
    pub fn set_thread_title(&self, thread_id: &ThreadId<str>, title: &str) {
        if !self.metadata_loaded_or_log(thread_id) {
            return;
        }
        {
            let mut extras = self.extras.lock().expect("bug: mutex poisoned");
            if let Some(e) = extras.get_mut(thread_id) {
                e.title = Some(title.to_owned());
            }
        }
        self.save_thread_metadata_logged(thread_id);
        self.notify_session(thread_id);
    }

    /// Get the model selected for this specific thread. Does NOT fall back to
    /// the parent thread — every thread is assigned a model at creation time.
    pub fn get_thread_model(&self, thread_id: &ThreadId<str>) -> ModelRef {
        self.metadata_loaded_or_log(thread_id);
        let extras = self.extras.lock().expect("bug: mutex poisoned");
        extras
            .get(thread_id)
            .map(|e| e.selected_model.clone())
            .expect("bug: thread metadata missing in get_thread_model")
    }

    /// Set the model selected for a thread.
    pub fn set_thread_model(&self, thread_id: &ThreadId<str>, model: ModelRef) {
        if !self.metadata_loaded_or_log(thread_id) {
            return;
        }
        {
            let mut extras = self.extras.lock().expect("bug: mutex poisoned");
            if let Some(e) = extras.get_mut(thread_id) {
                e.selected_model = model;
            }
        }
        self.save_thread_metadata_logged(thread_id);
    }

    /// List every thread in a session, including the root and descendants that
    /// are closed or used for compaction. Session-level state must still account
    /// for those threads even though they are omitted from the visible thread
    /// list.
    pub fn get_session_thread_ids(&self, root_id: &ThreadId<str>) -> Vec<ThreadId> {
        let mut result = Vec::new();
        let mut queue = vec![root_id.to_owned()];
        let mut visited = HashSet::new();

        while let Some(thread_id) = queue.pop() {
            if !visited.insert(thread_id.to_owned()) {
                continue;
            }
            self.metadata_loaded_or_log(&thread_id);
            let children = {
                let extras = self.extras.lock().expect("bug: mutex poisoned");
                extras
                    .get(&thread_id)
                    .map(|entry| entry.children.clone())
                    .unwrap_or_default()
            };
            result.push(thread_id);
            queue.extend(children);
        }

        result
    }

    /// List open (non-closed) subthreads that are descendants of `parent_id`
    /// within the given session. Walks the children tree via metadata.
    pub fn get_open_subthreads(
        &self,
        parent_id: &ThreadId<str>,
    ) -> Vec<infinity_protocol::SubthreadInfo> {
        self.metadata_loaded_or_log(parent_id);
        let mut result = Vec::new();
        let mut queue = vec![parent_id.to_owned()];
        while let Some(pid) = queue.pop() {
            let children = {
                let extras = self.extras.lock().expect("bug: mutex poisoned");
                extras
                    .get(&pid)
                    .map(|e| e.children.clone())
                    .unwrap_or_default()
            };
            for child_id in children {
                self.metadata_loaded_or_log(&child_id);
                let Some(info) = self.core.thread_info(&child_id) else {
                    continue;
                };
                if !info.closed && !info.is_compaction {
                    let title = {
                        let extras = self.extras.lock().expect("bug: mutex poisoned");
                        extras.get(&child_id).and_then(|e| e.title.clone())
                    };
                    result.push(infinity_protocol::SubthreadInfo {
                        thread_id: infinity_protocol::ThreadRef::local(child_id.clone()),
                        parent_thread_id: infinity_protocol::ThreadRef::local(pid.clone()),
                        title,
                    });
                    queue.push(child_id);
                }
            }
        }
        result
    }

    pub fn get_total_tokens_used(&self, thread_id: &ThreadId<str>) -> usize {
        self.metadata_loaded_or_log(thread_id);
        self.extras
            .lock()
            .expect("bug: mutex poisoned")
            .get(thread_id)
            .map(|e| e.total_tokens_used)
            .unwrap_or(0)
    }

    pub fn set_total_tokens_used(&self, thread_id: &ThreadId<str>, tokens: usize) {
        if !self.metadata_loaded_or_log(thread_id) {
            return;
        }
        if let Some(e) = self
            .extras
            .lock()
            .expect("bug: mutex poisoned")
            .get_mut(thread_id)
        {
            e.total_tokens_used = tokens;
        }
        self.save_thread_metadata_logged(thread_id);
        self.notify_session(thread_id);
    }

    /// Record a finished completion: the provider-reported token total (if
    /// any) and the update timestamp, persisted with a single metadata write.
    pub fn record_completion(
        &self,
        thread_id: &ThreadId<str>,
        total_tokens: Option<usize>,
        last_updated: &str,
    ) {
        if !self.metadata_loaded_or_log(thread_id) {
            return;
        }
        if let Some(e) = self
            .extras
            .lock()
            .expect("bug: mutex poisoned")
            .get_mut(thread_id)
        {
            if let Some(tokens) = total_tokens {
                e.total_tokens_used = tokens;
            }
            e.last_updated = last_updated.to_owned();
        }
        self.save_thread_metadata_logged(thread_id);
        self.notify_session(thread_id);
    }

    pub fn get_last_updated(&self, thread_id: &ThreadId<str>) -> String {
        self.metadata_loaded_or_log(thread_id);
        self.extras
            .lock()
            .expect("bug: mutex poisoned")
            .get(thread_id)
            .map(|e| e.last_updated.clone())
            .unwrap_or_default()
    }

    pub fn set_last_updated(&self, thread_id: &ThreadId<str>, ts: &str) {
        if !self.metadata_loaded_or_log(thread_id) {
            return;
        }
        if let Some(e) = self
            .extras
            .lock()
            .expect("bug: mutex poisoned")
            .get_mut(thread_id)
        {
            e.last_updated = ts.to_owned();
        }
        self.save_thread_metadata_logged(thread_id);
    }

    /// Atomically write views to `{dir}/{thread_id}.views.json` (or remove
    /// the file when there are none).
    fn save_views(&self, thread_id: &ThreadId<str>) -> Result<(), MemoryError> {
        let Some(ref dir) = self.dir else {
            return Ok(());
        };
        let views = self.views.lock().expect("bug: mutex poisoned");
        let path = views_path(dir, thread_id);
        match views.get(thread_id) {
            Some(v) if !v.is_empty() => {
                persist::write_json_atomic(
                    &path,
                    &ViewsFile {
                        version: THREAD_VIEWS_VERSION,
                        views: v.clone(),
                    },
                )?;
            }
            _ => match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(MemoryError(format!(
                        "failed to remove {}: {e}",
                        path.display()
                    )));
                }
            },
        }
        Ok(())
    }

    /// Ensure a thread's views are loaded from `{dir}/{thread_id}.views.json`,
    /// choosing the layout by version (the versioned [`ViewsFile`], or the
    /// pre-versioning bare map). On failure nothing is installed and the
    /// thread's views stay unloaded, so no later write can replace the
    /// unreadable file.
    fn ensure_views_loaded(&self, thread_id: &ThreadId<str>) -> Result<(), MemoryError> {
        let Some(ref dir) = self.dir else {
            return Ok(());
        };
        let mut views_loaded = self.views_loaded.lock().expect("bug: mutex poisoned");
        if views_loaded.contains(thread_id) {
            return Ok(());
        }

        let path = views_path(dir, thread_id);
        let mut version = THREAD_VIEWS_VERSION;
        if let Some((file_version, value)) =
            persist::read_versioned_json(&path, THREAD_VIEWS_VERSION)?
        {
            version = file_version;
            let views = if version == persist::LEGACY_VERSION {
                decode::<HashMap<String, serde_json::Value>>(&path, value)?
            } else {
                decode::<ViewsFile>(&path, value)?.views
            };
            self.views
                .lock()
                .expect("bug: mutex poisoned")
                .insert(thread_id.to_owned(), views);
        }
        views_loaded.insert(thread_id.to_owned());

        if version < THREAD_VIEWS_VERSION {
            // Upgrade eagerly so every file on disk is at the current
            // version once it has been read.
            self.save_views(thread_id)?;
        }
        Ok(())
    }

    /// Update a view for a thread and persist. The thread's existing views
    /// are loaded first, so the write merges into them rather than replacing
    /// the file; if they cannot be loaded, the update is dropped (and logged)
    /// instead of overwriting the unreadable file.
    pub fn set_view(&self, thread_id: &ThreadId<str>, view_type: &str, content: serde_json::Value) {
        if let Err(error) = self.ensure_views_loaded(thread_id) {
            tracing::error!(%thread_id, %error, "failed to load views; dropping view update");
            return;
        }
        {
            let mut views = self.views.lock().expect("bug: mutex poisoned");
            views
                .entry(thread_id.to_owned())
                .or_default()
                .insert(view_type.to_owned(), content);
        }
        if let Err(error) = self.save_views(thread_id) {
            tracing::error!(%thread_id, %error, "failed to persist views");
        }
    }

    /// Get all views for a thread.
    pub fn get_views(&self, thread_id: &ThreadId<str>) -> HashMap<String, serde_json::Value> {
        if let Err(error) = self.ensure_views_loaded(thread_id) {
            tracing::error!(%thread_id, %error, "failed to load views");
        }
        self.views
            .lock()
            .expect("bug: mutex poisoned")
            .get(thread_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn get_thread_title(&self, thread_id: &ThreadId<str>) -> Option<String> {
        self.metadata_loaded_or_log(thread_id);
        self.extras
            .lock()
            .expect("bug: mutex poisoned")
            .get(thread_id)
            .and_then(|e| e.title.clone())
    }

    /// Serialize all threads in a session tree to a JSON string.
    ///
    /// Fails if any thread in the tree cannot be loaded (its metadata,
    /// conversation or views), so a migration is aborted rather than moving
    /// a partial session and archiving the source.
    pub fn serialize_session(&self, root_thread_id: &ThreadId<str>) -> Result<String, MemoryError> {
        let mut threads: HashMap<ThreadId, SerializedThread> = HashMap::new();
        let mut queue = vec![root_thread_id.to_owned()];
        while let Some(tid) = queue.pop() {
            self.ensure_thread_loaded(&tid)?;
            self.ensure_views_loaded(&tid)?;
            let metadata = self
                .thread_meta(&tid)
                .ok_or_else(|| MemoryError(format!("thread {tid} not found")))?;
            queue.extend(metadata.extras.children.clone());
            let snapshot = ThreadSnapshot {
                messages: self.core.thread_messages(&tid).unwrap_or_default(),
                compaction_summaries: self.core.thread_compaction_summaries(&tid),
            };
            let views = self
                .views
                .lock()
                .expect("bug: mutex poisoned")
                .get(&tid)
                .cloned()
                .unwrap_or_default();
            threads.insert(
                tid,
                SerializedThread {
                    metadata,
                    snapshot,
                    views,
                },
            );
        }
        Ok(serde_json::to_string(&threads).expect("bug: serde serialization failed"))
    }

    /// Import a serialized session into the store.
    pub fn import_session(&self, data: &str) -> Result<(), MemoryError> {
        let threads: HashMap<ThreadId, SerializedThread> = serde_json::from_str(data)
            .map_err(|e| MemoryError(format!("failed to deserialize session: {e}")))?;
        for (tid, st) in threads {
            self.restore_thread_meta(&tid, st.metadata);
            self.core.set_thread_messages(&tid, st.snapshot.messages);
            self.core
                .set_thread_compaction_summaries(&tid, st.snapshot.compaction_summaries);
            if !st.views.is_empty() {
                self.views
                    .lock()
                    .expect("bug: mutex poisoned")
                    .insert(tid.clone(), st.views);
            }
            self.loaded
                .lock()
                .expect("bug: mutex poisoned")
                .insert(tid.clone());
            self.metadata_loaded
                .lock()
                .expect("bug: mutex poisoned")
                .insert(tid.clone());
            self.views_loaded
                .lock()
                .expect("bug: mutex poisoned")
                .insert(tid.clone());
            self.rewrite_log(&tid)?;
            self.save_thread_metadata(&tid)?;
            self.save_views(&tid)?;
        }
        Ok(())
    }
}

#[async_trait]
impl ConversationStore for PersistentConversationStore {
    type Error = MemoryError;

    async fn ensure_root_thread(&self, thread_id: &ThreadId<str>) -> Result<(), MemoryError> {
        self.ensure_thread_loaded(thread_id)?;
        let inserted = self.core.thread_info(thread_id).is_none();
        if inserted {
            self.core.ensure_root_thread(thread_id).await?;
            self.extras.lock().expect("bug: mutex poisoned").insert(
                thread_id.to_owned(),
                ThreadExtras::new(self.default_model.clone()),
            );
            // The conversation log is created by the first append.
            self.save_thread_metadata(thread_id)?;
        }
        Ok(())
    }

    async fn thread_exists(&self, thread_id: &ThreadId<str>) -> Result<bool, MemoryError> {
        self.ensure_thread_metadata_loaded(thread_id)?;
        Ok(self.core.thread_info(thread_id).is_some())
    }

    async fn load_history_up_to(
        &self,
        session_id: &ThreadId<str>,
        start_from: Option<i64>,
        up_to: Option<i64>,
    ) -> Result<Vec<InfinityMessage>, MemoryError> {
        self.ensure_thread_loaded(session_id)?;
        Ok(self
            .core
            .load_history_up_to(session_id, start_from, up_to)
            .await?)
    }

    async fn append_messages(
        &self,
        session_id: &ThreadId<str>,
        messages: Vec<(InfinityMessage, Option<String>)>,
    ) -> Result<(), MemoryError> {
        self.ensure_thread_loaded(session_id)?;
        tracing::trace!("Appending messages to store");
        // Durable first, then in memory: a failed append must not leave the
        // in-memory history ahead of the log.
        let entries: Vec<ThreadLogEntry> = messages
            .iter()
            .map(|(message, id)| ThreadLogEntry::Message {
                id: id.clone(),
                message: message.clone(),
            })
            .collect();
        self.append_log(session_id, &entries)?;
        self.core.append_messages(session_id, messages).await?;
        Ok(())
    }

    fn journals_pending_inputs(&self) -> bool {
        true
    }

    async fn journal_inputs(
        &self,
        thread_id: &ThreadId<str>,
        inputs: &[(InputMessage, String)],
    ) -> Result<(), MemoryError> {
        self.ensure_thread_loaded(thread_id)?;
        // Only ids not already pending: a redelivery is recorded once.
        let already = self.core.thread_pending_inputs(thread_id);
        let entries: Vec<ThreadLogEntry> = inputs
            .iter()
            .filter(|(_, id)| {
                !already.queued.iter().any(|(_, q)| q == id)
                    && !already.folded.iter().any(|(_, f)| f == id)
            })
            .map(|(message, id)| ThreadLogEntry::Input {
                id: id.clone(),
                message: message.clone(),
            })
            .collect();
        if entries.is_empty() {
            return Ok(());
        }
        // Durable first, then in memory (as for `append_messages`).
        self.append_log(thread_id, &entries)?;
        self.core.journal_inputs(thread_id, inputs).await?;
        Ok(())
    }

    async fn journal_folded(
        &self,
        thread_id: &ThreadId<str>,
        entries: &[(InfinityMessage, String)],
    ) -> Result<(), MemoryError> {
        self.ensure_thread_loaded(thread_id)?;
        // The whole unvalidated tail is reported at every commit barrier;
        // only record what changed (a newly folded input, or a replaced
        // body) so an input that stays unvalidated across rounds does not
        // grow the log.
        let already = self.core.thread_pending_inputs(thread_id);
        let unchanged = |entry: &InfinityMessage, id: &str| {
            already
                .folded
                .iter()
                .find(|(_, f)| f == id)
                .is_some_and(|(recorded, _)| {
                    serde_json::to_value(recorded).ok() == serde_json::to_value(entry).ok()
                })
        };
        let log_entries: Vec<ThreadLogEntry> = entries
            .iter()
            .filter(|(entry, id)| !unchanged(entry, id))
            .map(|(entry, id)| ThreadLogEntry::Folded {
                id: id.clone(),
                entry: entry.clone(),
            })
            .collect();
        if !log_entries.is_empty() {
            self.append_log(thread_id, &log_entries)?;
        }
        self.core.journal_folded(thread_id, entries).await?;
        Ok(())
    }

    async fn discard_input(
        &self,
        thread_id: &ThreadId<str>,
        dedup_id: &str,
    ) -> Result<(), MemoryError> {
        self.ensure_thread_loaded(thread_id)?;
        let pending = self.core.thread_pending_inputs(thread_id);
        if !pending.queued.iter().any(|(_, id)| id == dedup_id)
            && !pending.folded.iter().any(|(_, id)| id == dedup_id)
        {
            // Not pending (never journaled, or already settled): nothing to
            // record.
            return Ok(());
        }
        self.append_log(
            thread_id,
            &[ThreadLogEntry::Dropped {
                id: dedup_id.to_owned(),
            }],
        )?;
        self.core.discard_input(thread_id, dedup_id).await?;
        Ok(())
    }

    async fn pending_inputs(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<PendingInputs, MemoryError> {
        self.ensure_thread_loaded(thread_id)?;
        Ok(self.core.thread_pending_inputs(thread_id))
    }

    async fn is_message_processed(
        &self,
        thread_id: &ThreadId<str>,
        message_id: &str,
    ) -> Result<bool, MemoryError> {
        self.ensure_thread_loaded(thread_id)?;
        Ok(self
            .core
            .is_message_processed(thread_id, message_id)
            .await?)
    }

    async fn spawn_thread(&self, spawn: ThreadSpawn) -> Result<ThreadId, MemoryError> {
        let parent_thread_id = spawn.parent_thread_id.clone();
        self.ensure_thread_loaded(&parent_thread_id)?;

        // Idempotency: a spawn that already happened resolves to its child.
        // Children are reached through the parent's list, which is exactly
        // the set of children that count as existing (see below).
        let children = {
            let extras = self.extras.lock().expect("bug: mutex poisoned");
            extras
                .get(&parent_thread_id)
                .map(|e| e.children.clone())
                .unwrap_or_default()
        };
        for child in children {
            self.ensure_thread_metadata_loaded(&child)?;
            if self
                .core
                .thread_info(&child)
                .is_some_and(|info| info.spawn_key.as_deref() == Some(spawn.spawn_key.as_str()))
            {
                tracing::info!(
                    %parent_thread_id, %child, spawn_key = %spawn.spawn_key,
                    "spawn already happened; returning the existing child"
                );
                return Ok(child);
            }
        }

        let new_id = self.id_source.generate();
        {
            // Hold the load-tracking locks while creating the thread so a
            // concurrent load cannot interleave with the creation.
            let mut loaded = self.loaded.lock().expect("bug: mutex poisoned");
            let mut meta_loaded = self.metadata_loaded.lock().expect("bug: mutex poisoned");

            // The spawn-order and root-resolution semantics live in the core
            // store; the daemon only picks the ID and layers its extras.
            self.core.spawn_thread_with_id(&new_id, spawn);
            {
                let mut extras = self.extras.lock().expect("bug: mutex poisoned");
                // The child inherits the parent's model selection.
                let parent_model = extras
                    .get(&parent_thread_id)
                    .map(|e| e.selected_model.clone())
                    .unwrap_or_else(|| self.default_model.clone());
                extras.insert(new_id.clone(), ThreadExtras::new(parent_model));
            }

            loaded.insert(new_id.clone());
            meta_loaded.insert(new_id.clone());
        }

        // ── Content before link ──
        // The child's own files first: its seeded log, then its metadata.
        // Nothing references the child yet, and a thread is only ever loaded
        // by walking the hierarchy from the roots, so a crash anywhere up to
        // here leaves unreferenced files that are never loaded — not a
        // reachable child missing its seed, and not a child the parent does
        // not know about.
        let seed: Vec<ThreadLogEntry> = self
            .core
            .thread_messages(&new_id)
            .unwrap_or_default()
            .into_iter()
            .map(|(message, id)| ThreadLogEntry::Message { id, message })
            .collect();
        self.append_log(&new_id, &seed)?;
        self.save_thread_metadata(&new_id)?;

        // Only now does the child exist: linking it into the parent's
        // children list is the single step that makes it reachable, and the
        // parent's hierarchy is the record a repeated spawn consults above.
        {
            let mut extras = self.extras.lock().expect("bug: mutex poisoned");
            if let Some(parent) = extras.get_mut(&parent_thread_id) {
                parent.children.push(new_id.clone());
            }
        }
        self.save_thread_metadata(&parent_thread_id)?;
        self.notify_session(&parent_thread_id);
        Ok(new_id)
    }

    async fn is_thread_closed(&self, thread_id: &ThreadId<str>) -> Result<bool, MemoryError> {
        self.ensure_thread_metadata_loaded(thread_id)?;
        Ok(self.core.is_thread_closed(thread_id).await?)
    }

    async fn close_thread(&self, thread_id: &ThreadId<str>) -> Result<(), MemoryError> {
        self.ensure_thread_metadata_loaded(thread_id)?;
        self.core.close_thread(thread_id).await?;
        self.save_thread_metadata(thread_id)?;
        self.notify_session(thread_id);
        Ok(())
    }

    async fn is_subscription_event_thread(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<bool, MemoryError> {
        self.ensure_thread_metadata_loaded(thread_id)?;
        Ok(self.core.is_subscription_event_thread(thread_id).await?)
    }

    async fn is_fresh_context_thread(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<bool, MemoryError> {
        self.ensure_thread_metadata_loaded(thread_id)?;
        Ok(self.core.is_fresh_context_thread(thread_id).await?)
    }

    async fn get_thread_parent_info(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<Option<(ThreadId, rap_protocol::ToolCallId)>, MemoryError> {
        self.ensure_thread_metadata_loaded(thread_id)?;
        Ok(self.core.get_thread_parent_info(thread_id).await?)
    }

    async fn get_open_child_threads(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<Vec<ThreadId>, MemoryError> {
        // The children list is daemon-side bookkeeping (the core store only
        // knows the threads loaded so far); each child's closed flag lives in
        // the core store once its metadata is loaded.
        self.ensure_thread_metadata_loaded(thread_id)?;
        let children = {
            let extras = self.extras.lock().expect("bug: mutex poisoned");
            extras
                .get(thread_id)
                .map(|e| e.children.clone())
                .unwrap_or_default()
        };
        let mut open = Vec::with_capacity(children.len());
        for child in children {
            self.ensure_thread_metadata_loaded(&child)?;
            if !self.core.is_thread_closed(&child).await? {
                open.push(child);
            }
        }
        Ok(open)
    }

    async fn get_ancestor_chain(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<Vec<(ThreadId, i64)>, MemoryError> {
        // Lazily load the metadata of every ancestor, then delegate the walk
        // (and its ordering semantics) to the core store.
        let mut current = thread_id.to_owned();
        loop {
            self.ensure_thread_metadata_loaded(&current)?;
            match self
                .core
                .thread_info(&current)
                .and_then(|t| t.parent_thread_id)
            {
                Some(parent) => current = parent,
                None => break,
            }
        }
        Ok(self.core.get_ancestor_chain(thread_id).await?)
    }

    async fn save_compaction_summary(
        &self,
        thread_id: &ThreadId<str>,
        summary: &str,
        up_to_order: i64,
        system_prompt: Option<&str>,
    ) -> Result<(), MemoryError> {
        self.ensure_thread_loaded(thread_id)?;
        // One log line carries the summary and its prompt snapshot.
        self.append_log(
            thread_id,
            &[ThreadLogEntry::CompactionSummary {
                summary: summary.to_owned(),
                up_to_order,
                system_prompt: system_prompt.map(str::to_owned),
            }],
        )?;
        self.core
            .save_compaction_summary(thread_id, summary, up_to_order, system_prompt)
            .await?;
        Ok(())
    }

    async fn load_latest_compaction_summary_up_to(
        &self,
        thread_id: &ThreadId<str>,
        up_to_order: Option<i64>,
    ) -> Result<Option<CompactionSummary>, MemoryError> {
        self.ensure_thread_loaded(thread_id)?;
        Ok(self
            .core
            .load_latest_compaction_summary_up_to(thread_id, up_to_order)
            .await?)
    }

    async fn is_compaction_thread(&self, thread_id: &ThreadId<str>) -> Result<bool, MemoryError> {
        self.ensure_thread_metadata_loaded(thread_id)?;
        Ok(self.core.is_compaction_thread(thread_id).await?)
    }

    async fn get_thread_spawn_order(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<Option<i64>, MemoryError> {
        self.ensure_thread_metadata_loaded(thread_id)?;
        Ok(self.core.get_thread_spawn_order(thread_id).await?)
    }
}

// ── Persistent state store backed by shared in-memory semantics ──

#[derive(Clone)]
pub struct PersistentStateStore {
    /// The shared store semantics (metadata, subscriptions, pending choices).
    core: core_stores::InMemoryStateStore,
    /// Directory where per-thread state JSON files are stored.
    dir: PathBuf,
    /// Tracks which keys have already been loaded from disk.
    loaded: Arc<Mutex<HashSet<ThreadId>>>,
    // Used to resolve child threads for stopped-session policy.
    conversation_store: PersistentConversationStore,
    session_store: Arc<tokio::sync::Mutex<crate::session_store::SessionStore>>,
}

impl PersistentStateStore {
    pub fn new(
        dir: impl AsRef<Path>,
        conversation_store: PersistentConversationStore,
        session_store: Arc<tokio::sync::Mutex<crate::session_store::SessionStore>>,
    ) -> Self {
        let dir = dir.as_ref().to_path_buf();
        if let Err(error) = std::fs::create_dir_all(&dir) {
            tracing::error!(dir = %dir.display(), %error, "failed to create state directory");
        }
        Self {
            core: core_stores::InMemoryStateStore::new(),
            dir,
            loaded: Arc::new(Mutex::new(HashSet::new())),
            conversation_store,
            session_store,
        }
    }

    pub fn has_pending_choices(&self, thread_id: &ThreadId<str>) -> bool {
        self.loaded_or_log(thread_id);
        !self
            .core
            .thread_state(thread_id)
            .pending_user_choices
            .is_empty()
    }

    /// Whether any thread in the session rooted at `session_id` has a pending
    /// user choice.
    pub fn has_pending_choices_for_session(&self, session_id: &ThreadId<str>) -> bool {
        self.conversation_store
            .get_session_thread_ids(session_id)
            .iter()
            .any(|thread_id| self.has_pending_choices(thread_id))
    }

    pub fn pending_choice(
        &self,
        thread_id: &ThreadId<str>,
        choice_id: &rap_protocol::ChoiceId<str>,
    ) -> Option<UserChoice> {
        self.loaded_or_log(thread_id);
        self.core
            .thread_state(thread_id)
            .pending_user_choices
            .into_iter()
            .find(|choice| choice.id == *choice_id)
    }

    pub fn pending_choice_for_session(
        &self,
        session_id: &ThreadId<str>,
        choice_id: &rap_protocol::ChoiceId<str>,
    ) -> Option<UserChoice> {
        self.conversation_store
            .get_session_thread_ids(session_id)
            .iter()
            .find_map(|thread_id| self.pending_choice(thread_id, choice_id))
    }

    pub async fn clear_pending_choices(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<(), MemoryError> {
        let choices = self.get_pending_user_choices(thread_id).await?;
        for choice in choices {
            self.remove_pending_user_choice(thread_id, &choice.id)
                .await?;
        }
        Ok(())
    }

    /// Clear pending choices from the root and every descendant, including
    /// closed and compaction threads that are not shown in the session UI.
    pub async fn clear_pending_choices_for_session(
        &self,
        session_id: &ThreadId<str>,
    ) -> Result<(), MemoryError> {
        for thread_id in self.conversation_store.get_session_thread_ids(session_id) {
            self.clear_pending_choices(&thread_id).await?;
        }
        Ok(())
    }

    /// Atomically write a single key's state to `{dir}/{key}.state.json`.
    fn save_key(&self, key: &ThreadId<str>) -> Result<(), MemoryError> {
        let state = self.core.thread_state(key);
        persist::write_json_atomic(
            &state_path(&self.dir, key),
            &ThreadStateFile {
                version: THREAD_STATE_VERSION,
                metadata: state.metadata,
                subscriptions: state.subscriptions,
                pending_user_choices: state.pending_user_choices,
            },
        )?;
        Ok(())
    }

    /// Ensure a key's data is loaded from disk into the core store. On
    /// failure the key is not marked loaded (so nothing is saved over the
    /// unreadable file) and the error is returned.
    fn ensure_loaded(&self, key: &ThreadId<str>) -> Result<(), MemoryError> {
        let mut loaded = self.loaded.lock().expect("bug: mutex poisoned");
        if loaded.contains(key) {
            return Ok(());
        }

        let path = state_path(&self.dir, key);
        let mut outdated = false;
        if let Some((version, value)) = persist::read_versioned_json(&path, THREAD_STATE_VERSION)? {
            // Version 0 differs only by an extra `processed_message_ids`
            // field, which the v1 layout ignores.
            let file: ThreadStateFile = decode(&path, value)?;
            outdated = version < THREAD_STATE_VERSION;
            self.core.set_thread_state(
                key,
                ThreadState {
                    metadata: file.metadata,
                    subscriptions: file.subscriptions,
                    pending_user_choices: file.pending_user_choices,
                },
            );
        }

        loaded.insert(key.to_owned());
        if outdated {
            // Upgrade eagerly (this also drops the legacy
            // `processed_message_ids` field).
            self.save_key(key)?;
        }
        Ok(())
    }

    /// [`Self::ensure_loaded`] for synchronous getters that cannot propagate
    /// the error: it is logged instead.
    fn loaded_or_log(&self, key: &ThreadId<str>) {
        if let Err(error) = self.ensure_loaded(key) {
            tracing::error!(thread_id = %key, %error, "failed to load thread state");
        }
    }
}

#[async_trait]
impl StateStore for PersistentStateStore {
    type Error = MemoryError;

    async fn get_metadata(
        &self,
        root_thread_id: &ThreadId<str>,
    ) -> Result<Option<serde_json::Value>, MemoryError> {
        self.ensure_loaded(root_thread_id)?;
        Ok(self.core.get_metadata(root_thread_id).await?)
    }

    async fn set_metadata(
        &self,
        root_thread_id: &ThreadId<str>,
        metadata: serde_json::Value,
    ) -> Result<(), MemoryError> {
        self.ensure_loaded(root_thread_id)?;
        self.core.set_metadata(root_thread_id, metadata).await?;
        self.save_key(root_thread_id)
    }

    async fn get_active_subscriptions(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<Vec<rap_protocol::ToolCallId>, MemoryError> {
        self.ensure_loaded(thread_id)?;
        Ok(self.core.get_active_subscriptions(thread_id).await?)
    }

    async fn add_active_subscription(
        &self,
        thread_id: &ThreadId<str>,
        tool_call_id: &rap_protocol::ToolCallId<str>,
    ) -> Result<(), MemoryError> {
        self.ensure_loaded(thread_id)?;
        self.core
            .add_active_subscription(thread_id, tool_call_id)
            .await?;
        self.save_key(thread_id)
    }

    async fn remove_active_subscription(
        &self,
        thread_id: &ThreadId<str>,
        tool_call_id: &rap_protocol::ToolCallId<str>,
    ) -> Result<(), MemoryError> {
        self.ensure_loaded(thread_id)?;
        self.core
            .remove_active_subscription(thread_id, tool_call_id)
            .await?;
        self.save_key(thread_id)
    }

    async fn add_pending_user_choice(
        &self,
        thread_id: &ThreadId<str>,
        choice: UserChoice,
    ) -> Result<(), MemoryError> {
        self.ensure_loaded(thread_id)?;
        self.core.add_pending_user_choice(thread_id, choice).await?;
        self.save_key(thread_id)?;
        self.conversation_store.notify_session(thread_id);
        Ok(())
    }

    async fn remove_pending_user_choice(
        &self,
        thread_id: &ThreadId<str>,
        choice_id: &rap_protocol::ChoiceId<str>,
    ) -> Result<(), MemoryError> {
        self.ensure_loaded(thread_id)?;
        self.core
            .remove_pending_user_choice(thread_id, choice_id)
            .await?;
        self.save_key(thread_id)?;
        self.conversation_store.notify_session(thread_id);
        Ok(())
    }

    async fn get_pending_user_choices(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<Vec<UserChoice>, MemoryError> {
        self.ensure_loaded(thread_id)?;
        Ok(self.core.get_pending_user_choices(thread_id).await?)
    }

    async fn is_thread_stopped(&self, thread_id: &ThreadId<str>) -> Result<bool, MemoryError> {
        let session_id = self.conversation_store.get_root_thread_id(thread_id);
        Ok(self.session_store.lock().await.is_shut_down(&session_id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use infinity_agent_core::traits::{ConversationStore, SpawnContext, SpawnKind};
    use infinity_provider_protocol::message::{AssistantContent, Message, UserContent};

    fn test_model() -> ModelRef {
        ModelRef {
            provider_id: "test".to_owned(),
            model_id: "test-model".to_owned(),
        }
    }

    fn user_msg(text: &str) -> InfinityMessage {
        InfinityMessage::from_message(Message::User {
            content: vec![UserContent::text(text)],
        })
    }

    /// The `.meta.json` format written before the core/daemon store split
    /// (all fields in one flat object) must keep deserializing, and the
    /// flattened [`ThreadMeta`] must serialize the same flat key set.
    #[test]
    fn thread_meta_format_is_flat_and_backward_compatible() {
        let old_json = serde_json::json!({
            "parent_thread_id": "p",
            "root_thread_id": "r",
            "spawn_message_order": 3,
            "spawn_tool_call_id": "tc",
            "closed": false,
            "is_subscription_event": false,
            "title": "t",
            "is_compaction": false,
            "children": ["c1"],
            "total_tokens_used": 42,
            "last_updated": "2024",
            "selected_model": {"provider_id": "prov", "model_id": "m"}
        });
        let meta: ThreadMeta =
            serde_json::from_value(old_json.clone()).expect("old flat format parses");
        assert_eq!(meta.info.root_thread_id.as_str(), "r");
        assert_eq!(meta.info.spawn_message_order, Some(3));
        assert!(!meta.info.fresh_context, "missing fresh_context defaults");
        assert_eq!(meta.extras.total_tokens_used, 42);
        assert_eq!(meta.extras.selected_model.provider_id, "prov");
        let round = serde_json::to_value(&meta).expect("serialize ThreadMeta");
        // Re-serialization keeps the flat key set, plus later-added fields
        // (with their defaults).
        let mut expected = old_json;
        expected["fresh_context"] = serde_json::json!(false);
        assert_eq!(
            round, expected,
            "flattened ThreadMeta must keep the flat on-disk format"
        );
    }
    fn asst_msg(text: &str) -> InfinityMessage {
        InfinityMessage::from_message(Message::Assistant {
            content: vec![AssistantContent::text(text)],
        })
    }

    // ── Pending-input journal ──

    /// Journaled inputs survive a reload until committed (a message with the
    /// same dedup id) or discarded; a redelivered id is recorded once.
    #[tokio::test]
    async fn journaled_inputs_are_pending_until_committed_or_discarded() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let input = |id: &str, text: &str| (InputMessage::user_text("root", text), id.to_owned());
        {
            let store = PersistentConversationStore::new_with_dir(
                dir.path(),
                test_model(),
                Arc::new(crate::ids::UuidIdSource),
            );
            store
                .ensure_root_thread(ThreadId::from_ref("root"))
                .await
                .expect("ensure root thread");
            store
                .journal_inputs(
                    ThreadId::from_ref("root"),
                    &[
                        input("a", "first"),
                        input("b", "second"),
                        input("c", "third"),
                    ],
                )
                .await
                .expect("journal");
            // A redelivery is recorded once.
            store
                .journal_inputs(ThreadId::from_ref("root"), &[input("a", "first")])
                .await
                .expect("journal again");
            // `b` is committed, `a` is discarded, `c` stays pending.
            store
                .append_messages(
                    ThreadId::from_ref("root"),
                    vec![(user_msg("second"), Some("b".to_owned()))],
                )
                .await
                .expect("commit b");
            store
                .discard_input(ThreadId::from_ref("root"), "a")
                .await
                .expect("discard a");
            // Discarding something that is not pending records nothing.
            store
                .discard_input(ThreadId::from_ref("root"), "never-journaled")
                .await
                .expect("discard unknown");
        }

        let reloaded = PersistentConversationStore::new_with_dir(
            dir.path(),
            test_model(),
            Arc::new(crate::ids::UuidIdSource),
        );
        let pending = reloaded
            .pending_inputs(ThreadId::from_ref("root"))
            .await
            .expect("pending inputs");
        assert_eq!(
            pending
                .queued
                .iter()
                .map(|(_, id)| id.as_str())
                .collect::<Vec<_>>(),
            ["c"],
            "only the uncommitted, undiscarded input survives: {pending:?}"
        );
        assert!(pending.folded.is_empty());
        assert!(matches!(
            &pending.queued[0].0.content,
            infinity_agent_core::message::InputMessageContent::User(UserContent::Text(t))
                if t.text == "third"
        ));
    }

    /// Spawning twice with the same identity returns the same child and
    /// creates nothing new: re-executing a spawn after a crash or a
    /// redelivered dispatch can never leave the parent with a duplicate.
    #[tokio::test]
    async fn spawn_is_idempotent_per_spawn_key() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let store = PersistentConversationStore::new_with_dir(
            dir.path(),
            test_model(),
            Arc::new(crate::ids::UuidIdSource),
        );
        store
            .ensure_root_thread(ThreadId::from_ref("root"))
            .await
            .expect("ensure root thread");
        let spawn = || {
            ThreadSpawn::new(
                ThreadId::from_ref("root"),
                rap_protocol::ToolCallId::from_ref("tc-spawn"),
                SpawnKind::Child,
                SpawnContext::InheritUpTo(0),
            )
            .with_seed(vec![(user_msg("seed"), None)])
        };

        let first = store.spawn_thread(spawn()).await.expect("first spawn");
        let second = store.spawn_thread(spawn()).await.expect("second spawn");
        assert_eq!(
            first, second,
            "the repeated spawn must resolve to the existing child"
        );
        assert_eq!(
            store.get_open_subthreads(ThreadId::from_ref("root")).len(),
            1,
            "exactly one child must exist"
        );

        // A different identity under the same parent is a different child —
        // this is how one subscription spawns a child per event.
        let other = store
            .spawn_thread(
                ThreadSpawn::new(
                    ThreadId::from_ref("root"),
                    rap_protocol::ToolCallId::from_ref("tc-spawn"),
                    SpawnKind::SubscriptionEvent,
                    SpawnContext::InheritUpTo(0),
                )
                .with_spawn_key("event-1"),
            )
            .await
            .expect("spawn with another key");
        assert_ne!(other, first);
    }

    /// The child's seed is written as part of creating it, and the child is
    /// reachable from a fresh store (a reload) with its seed in place and its
    /// kind recorded — the spawn is complete before it is linked.
    #[tokio::test]
    async fn spawned_child_is_complete_on_reload() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let child = {
            let store = PersistentConversationStore::new_with_dir(
                dir.path(),
                test_model(),
                Arc::new(crate::ids::UuidIdSource),
            );
            store
                .ensure_root_thread(ThreadId::from_ref("root"))
                .await
                .expect("ensure root thread");
            store
                .spawn_thread(
                    ThreadSpawn::new(
                        ThreadId::from_ref("root"),
                        rap_protocol::ToolCallId::from_ref("tc-compact"),
                        SpawnKind::Compaction,
                        SpawnContext::InheritUpTo(0),
                    )
                    .with_seed_fn(|id| vec![(user_msg(&format!("seed for {id}")), None)]),
                )
                .await
                .expect("spawn child")
        };

        let reloaded = PersistentConversationStore::new_with_dir(
            dir.path(),
            test_model(),
            Arc::new(crate::ids::UuidIdSource),
        );
        let children = reloaded.get_session_thread_ids(ThreadId::from_ref("root"));
        assert!(
            children.contains(&child),
            "the child must be reachable from the parent after a reload: {children:?}"
        );
        assert!(
            reloaded
                .is_compaction_thread(&child)
                .await
                .expect("compaction flag"),
            "the spawn kind is part of the child's identity"
        );
        let history = reloaded
            .load_history_up_to(&child, None, None)
            .await
            .expect("load child history");
        assert!(
            matches!(
                history.as_slice(),
                [InfinityMessage::User { content: UserContent::Text(t) }] if t.text == format!("seed for {child}")
            ),
            "the seed (built from the child's id) must be in the child's log: {history:?}"
        );
        // And the repeated spawn still resolves to it after the reload.
        let again = reloaded
            .spawn_thread(ThreadSpawn::new(
                ThreadId::from_ref("root"),
                rap_protocol::ToolCallId::from_ref("tc-compact"),
                SpawnKind::Compaction,
                SpawnContext::InheritUpTo(0),
            ))
            .await
            .expect("respawn");
        assert_eq!(again, child);
    }

    /// On disk, the child's log and metadata exist before the parent's
    /// children list references it: a crash between the two leaves an
    /// unreferenced child that is never loaded, never a known child without
    /// content. Checked by observing the files a spawn produces.
    #[tokio::test]
    async fn spawn_writes_child_content_before_linking_it() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let store = PersistentConversationStore::new_with_dir(
            dir.path(),
            test_model(),
            Arc::new(crate::ids::UuidIdSource),
        );
        store
            .ensure_root_thread(ThreadId::from_ref("root"))
            .await
            .expect("ensure root thread");
        let child = store
            .spawn_thread(
                ThreadSpawn::new(
                    ThreadId::from_ref("root"),
                    rap_protocol::ToolCallId::from_ref("tc-1"),
                    SpawnKind::Child,
                    SpawnContext::InheritUpTo(0),
                )
                .with_seed(vec![(user_msg("seed"), None)]),
            )
            .await
            .expect("spawn child");

        // Modification order: child log <= child meta <= parent meta. mtimes
        // are coarse, so only assert the ordering constraint, not strictness.
        let mtime = |p: PathBuf| {
            std::fs::metadata(p)
                .expect("file exists")
                .modified()
                .expect("mtime")
        };
        let child_log = mtime(log_path(dir.path(), &child));
        let child_meta = mtime(meta_path(dir.path(), &child));
        let parent_meta = mtime(meta_path(dir.path(), ThreadId::from_ref("root")));
        assert!(child_log <= child_meta && child_meta <= parent_meta);

        // Simulate the crash window: a child whose files exist but which the
        // parent does not reference is not part of the session.
        let orphan = ThreadId::from("orphan");
        std::fs::copy(log_path(dir.path(), &child), log_path(dir.path(), &orphan))
            .expect("copy log");
        let reloaded = PersistentConversationStore::new_with_dir(
            dir.path(),
            test_model(),
            Arc::new(crate::ids::UuidIdSource),
        );
        let ids = reloaded.get_session_thread_ids(ThreadId::from_ref("root"));
        assert!(ids.contains(&child));
        assert!(
            !ids.contains(&orphan),
            "an unreferenced child must never be loaded"
        );
    }

    /// Parent has messages, child spawned at index 2. load_history_with_ancestors
    /// should return parent[0..2] + child messages.
    #[tokio::test]
    async fn ancestors_basic_cutoff() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let store = PersistentConversationStore::new_with_dir(
            dir.path(),
            test_model(),
            Arc::new(crate::ids::UuidIdSource),
        );
        store
            .ensure_root_thread(ThreadId::from_ref("root"))
            .await
            .expect("ensure root thread");
        store
            .append_messages(
                ThreadId::from_ref("root"),
                vec![
                    (user_msg("p1"), Some("m1".into())),
                    (asst_msg("p2"), Some("m2".into())),
                ],
            )
            .await
            .expect("append root messages");

        let child = store
            .spawn_thread(ThreadSpawn::new(
                ThreadId::from_ref("root"),
                rap_protocol::ToolCallId::from_ref("tc-1"),
                SpawnKind::Child,
                SpawnContext::InheritUpTo(2),
            ))
            .await
            .expect("spawn child thread");

        store
            .append_messages(
                ThreadId::from_ref("root"),
                vec![
                    (user_msg("p3"), Some("m3".into())),
                    (asst_msg("p4"), Some("m4".into())),
                ],
            )
            .await
            .expect("append root messages after spawn");

        store
            .append_messages(&child, vec![(user_msg("c1"), Some("m5".into()))])
            .await
            .expect("append child messages");

        let (history, _, _) = store
            .load_history_with_ancestors(&child)
            .await
            .expect("load history with ancestors");
        assert_eq!(history.len(), 3);
        if let InfinityMessage::User {
            content: UserContent::Text(t),
        } = &history[0]
        {
            assert_eq!(t.text, "p1");
        }
        if let InfinityMessage::User {
            content: UserContent::Text(t),
        } = &history[2]
        {
            assert_eq!(t.text, "c1");
        }
    }

    /// Three-level chain: root → child → grandchild.
    #[tokio::test]
    async fn ancestors_three_levels() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let store = PersistentConversationStore::new_with_dir(
            dir.path(),
            test_model(),
            Arc::new(crate::ids::UuidIdSource),
        );
        store
            .ensure_root_thread(ThreadId::from_ref("root"))
            .await
            .expect("ensure root thread");
        store
            .append_messages(
                ThreadId::from_ref("root"),
                vec![(user_msg("r1"), Some("m1".into()))],
            )
            .await
            .expect("append root messages");

        let child = store
            .spawn_thread(ThreadSpawn::new(
                ThreadId::from_ref("root"),
                rap_protocol::ToolCallId::from_ref("tc-1"),
                SpawnKind::Child,
                SpawnContext::InheritUpTo(1),
            ))
            .await
            .expect("spawn child thread");
        store
            .append_messages(
                &child,
                vec![
                    (user_msg("c1"), Some("m2".into())),
                    (asst_msg("c2"), Some("m3".into())),
                ],
            )
            .await
            .expect("append child messages");

        let grandchild = store
            .spawn_thread(ThreadSpawn::new(
                &child,
                rap_protocol::ToolCallId::from_ref("tc-2"),
                SpawnKind::Child,
                SpawnContext::InheritUpTo(2),
            ))
            .await
            .expect("spawn grandchild thread");
        store
            .append_messages(&grandchild, vec![(user_msg("g1"), Some("m4".into()))])
            .await
            .expect("append grandchild messages");

        let (history, _, _) = store
            .load_history_with_ancestors(&grandchild)
            .await
            .expect("load history with ancestors");
        assert_eq!(history.len(), 4);
    }

    /// Compaction on root: should return [summary] + messages after compaction point.
    #[tokio::test]
    async fn ancestors_with_compaction_on_self() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let store = PersistentConversationStore::new_with_dir(
            dir.path(),
            test_model(),
            Arc::new(crate::ids::UuidIdSource),
        );
        store
            .ensure_root_thread(ThreadId::from_ref("root"))
            .await
            .expect("ensure root thread");
        store
            .append_messages(
                ThreadId::from_ref("root"),
                vec![
                    (user_msg("old1"), Some("m1".into())),
                    (asst_msg("old2"), Some("m2".into())),
                    (user_msg("new1"), Some("m3".into())),
                    (asst_msg("new2"), Some("m4".into())),
                ],
            )
            .await
            .expect("append root messages");

        store
            .save_compaction_summary(ThreadId::from_ref("root"), "summary of old stuff", 2, None)
            .await
            .expect("save compaction summary");

        let (history, compacted_up_to, _) = store
            .load_history_with_ancestors(ThreadId::from_ref("root"))
            .await
            .expect("load history with ancestors");
        assert_eq!(history.len(), 3);
        assert_eq!(compacted_up_to, Some(2));
        if let InfinityMessage::Assistant {
            content: AssistantContent::Text(t),
            ..
        } = &history[0]
        {
            assert!(t.text.contains("summary of old stuff"));
        }
    }

    /// Compaction on parent: child should use parent's compaction summary.
    #[tokio::test]
    async fn ancestors_with_compaction_on_parent() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let store = PersistentConversationStore::new_with_dir(
            dir.path(),
            test_model(),
            Arc::new(crate::ids::UuidIdSource),
        );
        store
            .ensure_root_thread(ThreadId::from_ref("root"))
            .await
            .expect("ensure root thread");
        store
            .append_messages(
                ThreadId::from_ref("root"),
                vec![
                    (user_msg("old1"), Some("m1".into())),
                    (asst_msg("old2"), Some("m2".into())),
                    (user_msg("recent"), Some("m3".into())),
                ],
            )
            .await
            .expect("append root messages");

        store
            .save_compaction_summary(ThreadId::from_ref("root"), "compacted root", 2, None)
            .await
            .expect("save compaction summary");

        let child = store
            .spawn_thread(ThreadSpawn::new(
                ThreadId::from_ref("root"),
                rap_protocol::ToolCallId::from_ref("tc-1"),
                SpawnKind::Child,
                SpawnContext::InheritUpTo(3),
            ))
            .await
            .expect("spawn child thread");
        store
            .append_messages(&child, vec![(user_msg("c1"), Some("m4".into()))])
            .await
            .expect("append child messages");

        let (history, _, _) = store
            .load_history_with_ancestors(&child)
            .await
            .expect("load history with ancestors");
        assert_eq!(history.len(), 3);
        if let InfinityMessage::Assistant {
            content: AssistantContent::Text(t),
            ..
        } = &history[0]
        {
            assert!(t.text.contains("compacted root"));
        }
    }

    /// Two compactions on root — should pick the latest that fits within cutoff.
    #[tokio::test]
    async fn ancestors_multiple_compactions_picks_latest() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let store = PersistentConversationStore::new_with_dir(
            dir.path(),
            test_model(),
            Arc::new(crate::ids::UuidIdSource),
        );
        store
            .ensure_root_thread(ThreadId::from_ref("root"))
            .await
            .expect("ensure root thread");
        store
            .append_messages(
                ThreadId::from_ref("root"),
                vec![
                    (user_msg("a"), Some("m1".into())),
                    (asst_msg("b"), Some("m2".into())),
                    (user_msg("c"), Some("m3".into())),
                    (asst_msg("d"), Some("m4".into())),
                    (user_msg("e"), Some("m5".into())),
                ],
            )
            .await
            .expect("append root messages");

        store
            .save_compaction_summary(ThreadId::from_ref("root"), "early summary", 2, None)
            .await
            .expect("save early compaction summary");
        store
            .save_compaction_summary(ThreadId::from_ref("root"), "later summary", 4, None)
            .await
            .expect("save later compaction summary");

        let child = store
            .spawn_thread(ThreadSpawn::new(
                ThreadId::from_ref("root"),
                rap_protocol::ToolCallId::from_ref("tc-1"),
                SpawnKind::Child,
                SpawnContext::InheritUpTo(5),
            ))
            .await
            .expect("spawn child thread");
        store
            .append_messages(&child, vec![(user_msg("c1"), Some("m6".into()))])
            .await
            .expect("append child messages");

        let (history, _, _) = store
            .load_history_with_ancestors(&child)
            .await
            .expect("load history with ancestors");
        assert_eq!(history.len(), 3);
        if let InfinityMessage::Assistant {
            content: AssistantContent::Text(t),
            ..
        } = &history[0]
        {
            assert!(t.text.contains("later summary"));
        }
    }

    /// Both parent and leaf have compactions. The leaf's compaction should be
    /// used exclusively — ancestors are skipped entirely.
    #[tokio::test]
    async fn leaf_compaction_takes_priority_over_ancestor() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let store = PersistentConversationStore::new_with_dir(
            dir.path(),
            test_model(),
            Arc::new(crate::ids::UuidIdSource),
        );
        store
            .ensure_root_thread(ThreadId::from_ref("root"))
            .await
            .expect("ensure root thread");
        store
            .append_messages(
                ThreadId::from_ref("root"),
                vec![
                    (user_msg("r1"), Some("m1".into())),
                    (asst_msg("r2"), Some("m2".into())),
                ],
            )
            .await
            .expect("append root messages");
        store
            .save_compaction_summary(ThreadId::from_ref("root"), "root compaction", 2, None)
            .await
            .expect("save root compaction summary");

        let child = store
            .spawn_thread(ThreadSpawn::new(
                ThreadId::from_ref("root"),
                rap_protocol::ToolCallId::from_ref("tc-1"),
                SpawnKind::Child,
                SpawnContext::InheritUpTo(2),
            ))
            .await
            .expect("spawn child thread");
        store
            .append_messages(
                &child,
                vec![
                    (user_msg("c1"), Some("m3".into())),
                    (asst_msg("c2"), Some("m4".into())),
                    (user_msg("c3"), Some("m5".into())),
                    (asst_msg("c4"), Some("m6".into())),
                ],
            )
            .await
            .expect("append child messages");
        store
            .save_compaction_summary(&child, "child compaction", 2, None)
            .await
            .expect("save child compaction summary");

        let (history, compacted_up_to, _) = store
            .load_history_with_ancestors(&child)
            .await
            .expect("load history with ancestors");
        // Should be: [child compaction summary] + c3 + c4 = 3
        // No ancestor messages at all — leaf compaction short-circuits.
        assert_eq!(history.len(), 3);
        assert_eq!(compacted_up_to, Some(2));
        if let InfinityMessage::Assistant {
            content: AssistantContent::Text(t),
            ..
        } = &history[0]
        {
            assert!(
                t.text.contains("child compaction"),
                "should use child's compaction, got: {}",
                t.text
            );
            assert!(
                !t.text.contains("root compaction"),
                "should NOT contain root compaction"
            );
        }
        // The remaining messages should be the child's post-compaction messages
        if let InfinityMessage::User {
            content: UserContent::Text(t),
        } = &history[1]
        {
            assert_eq!(t.text, "c3");
        }
    }

    // ── Durability ──

    fn open_store(dir: &Path) -> PersistentConversationStore {
        PersistentConversationStore::new_with_dir(
            dir,
            test_model(),
            Arc::new(crate::ids::UuidIdSource),
        )
    }

    fn texts(history: &[InfinityMessage]) -> Vec<String> {
        history
            .iter()
            .map(|m| match m {
                InfinityMessage::User {
                    content: UserContent::Text(t),
                } => t.text.clone(),
                InfinityMessage::Assistant {
                    content: AssistantContent::Text(t),
                    ..
                } => t.text.clone(),
                other => panic!("unexpected message {other:?}"),
            })
            .collect()
    }

    /// A fresh store over the same directory (a daemon restart) sees every
    /// committed message, compaction summary, metadata field and view.
    #[tokio::test]
    async fn restart_reloads_everything_from_disk() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let root = ThreadId::from_ref("root");
        let child = {
            let store = open_store(dir.path());
            store.ensure_root_thread(root).await.expect("root");
            store
                .append_messages(
                    root,
                    vec![
                        (user_msg("hi"), Some("m1".into())),
                        (asst_msg("hello"), Some("m2".into())),
                    ],
                )
                .await
                .expect("append");
            store
                .append_messages(root, vec![(user_msg("more"), Some("m3".into()))])
                .await
                .expect("append again");
            store
                .save_compaction_summary(root, "summary", 2, None)
                .await
                .expect("compaction");
            store.set_thread_title(root, "My session");
            store.set_total_tokens_used(root, 1234);
            store.set_view(root, "diff", serde_json::json!({"files": 1}));
            let child = store
                .spawn_thread(ThreadSpawn::new(
                    root,
                    rap_protocol::ToolCallId::from_ref("tc-1"),
                    SpawnKind::Child,
                    SpawnContext::InheritUpTo(3),
                ))
                .await
                .expect("spawn");
            store
                .append_messages(&child, vec![(user_msg("child"), Some("c1".into()))])
                .await
                .expect("append child");
            child
        };

        // Only the new file kinds exist; nothing writes the legacy snapshot.
        let names: Vec<String> = std::fs::read_dir(dir.path())
            .expect("list")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert!(names.contains(&"root.jsonl".to_owned()), "{names:?}");
        assert!(names.contains(&"root.meta.json".to_owned()), "{names:?}");
        assert!(names.contains(&"root.views.json".to_owned()), "{names:?}");
        assert!(!names.contains(&"root.json".to_owned()), "{names:?}");

        let store = open_store(dir.path());
        let own = store
            .load_history_up_to(root, None, None)
            .await
            .expect("load");
        assert_eq!(texts(&own), vec!["hi", "hello", "more"]);
        let (history, compacted, _) = store
            .load_history_with_ancestors(root)
            .await
            .expect("load with ancestors");
        assert_eq!(compacted, Some(2));
        assert_eq!(history.len(), 2, "summary + the one message after it");
        assert_eq!(store.get_thread_title(root), Some("My session".to_owned()));
        assert_eq!(store.get_total_tokens_used(root), 1234);
        assert_eq!(
            store.get_views(root).get("diff"),
            Some(&serde_json::json!({"files": 1}))
        );
        assert_eq!(store.get_thread_parent_id(&child), Some(root.to_owned()));
        assert_eq!(store.get_open_subthreads(root).len(), 1);
        assert_eq!(
            texts(
                &store
                    .load_history_up_to(&child, None, None)
                    .await
                    .expect("load child")
            ),
            vec!["child"]
        );
    }

    /// Each append adds lines to the log rather than rewriting it, so the
    /// per-completion write cost is proportional to the new content.
    #[tokio::test]
    async fn appends_are_append_only() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let root = ThreadId::from_ref("root");
        let store = open_store(dir.path());
        store.ensure_root_thread(root).await.expect("root");
        let path = dir.path().join("root.jsonl");

        store
            .append_messages(root, vec![(user_msg("a"), Some("m1".into()))])
            .await
            .expect("append");
        let first = std::fs::read(&path).expect("read");
        store
            .append_messages(root, vec![(user_msg("b"), Some("m2".into()))])
            .await
            .expect("append");
        let second = std::fs::read(&path).expect("read");
        assert!(
            second.starts_with(&first),
            "the earlier contents are a byte prefix of the later file"
        );
        assert_eq!(
            std::str::from_utf8(&second).expect("utf8").lines().count(),
            3,
            "header + two messages"
        );
    }

    /// A crash mid-append leaves a torn last line; on restart the thread
    /// loads the complete prefix and keeps working.
    #[tokio::test]
    async fn torn_append_recovers_prefix_on_restart() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let root = ThreadId::from_ref("root");
        {
            let store = open_store(dir.path());
            store.ensure_root_thread(root).await.expect("root");
            store
                .append_messages(
                    root,
                    vec![
                        (user_msg("a"), Some("m1".into())),
                        (asst_msg("b"), Some("m2".into())),
                    ],
                )
                .await
                .expect("append");
        }
        // Simulate the crash: the third message was only partially written.
        let path = dir.path().join("root.jsonl");
        let mut torn = std::fs::read(&path).expect("read");
        let full_line = serde_json::to_vec(&ThreadLogEntry::Message {
            id: Some("m3".to_owned()),
            message: user_msg("c"),
        })
        .expect("serialize");
        torn.extend_from_slice(&full_line[..full_line.len() / 2]);
        std::fs::write(&path, &torn).expect("write torn");

        let store = open_store(dir.path());
        let history = store
            .load_history_up_to(root, None, None)
            .await
            .expect("load");
        assert_eq!(texts(&history), vec!["a", "b"]);

        // The thread keeps working after recovery, and a further restart sees
        // the repaired log plus the new message.
        store
            .append_messages(root, vec![(user_msg("d"), Some("m4".into()))])
            .await
            .expect("append after recovery");
        let store = open_store(dir.path());
        let history = store
            .load_history_up_to(root, None, None)
            .await
            .expect("load");
        assert_eq!(texts(&history), vec!["a", "b", "d"]);
    }

    /// A thread persisted by an older daemon as a whole-snapshot `.json`
    /// (with unversioned `.meta.json`) is migrated into the log on first
    /// load, and the migrated log is what later loads use.
    #[tokio::test]
    async fn legacy_snapshot_is_migrated_to_log() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let root = ThreadId::from_ref("root");
        let legacy_snapshot = serde_json::json!({
            "messages": [
                [serde_json::to_value(user_msg("old hi")).expect("ser"), "m1"],
                [serde_json::to_value(asst_msg("old hello")).expect("ser"), "m2"],
            ],
            "compaction_summaries": [{"summary": "old summary", "up_to_order": 1}],
        });
        std::fs::write(
            dir.path().join("root.json"),
            serde_json::to_vec(&legacy_snapshot).expect("ser"),
        )
        .expect("write legacy snapshot");
        std::fs::write(
            dir.path().join("root.meta.json"),
            serde_json::to_vec(&serde_json::json!({
                "parent_thread_id": null,
                "root_thread_id": "root",
                "spawn_message_order": null,
                "spawn_tool_call_id": null,
                "closed": false,
                "is_subscription_event": false,
                "title": "legacy title",
                "children": [],
                "total_tokens_used": 7,
                "last_updated": "2024",
            }))
            .expect("ser"),
        )
        .expect("write legacy meta");

        let store = open_store(dir.path());
        let history = store
            .load_history_up_to(root, None, None)
            .await
            .expect("load");
        assert_eq!(texts(&history), vec!["old hi", "old hello"]);
        assert_eq!(
            store
                .load_latest_compaction_summary_up_to(root, None)
                .await
                .expect("compaction")
                .map(|c| (c.summary, c.up_to_order)),
            Some(("old summary".to_owned(), 1))
        );
        assert_eq!(
            store.get_thread_title(root),
            Some("legacy title".to_owned())
        );
        assert_eq!(
            store.get_thread_model(root),
            test_model(),
            "missing selected_model is backfilled"
        );
        assert!(dir.path().join("root.jsonl").exists(), "log written");
        assert!(
            dir.path().join("root.json").exists(),
            "legacy snapshot left in place"
        );

        // Appends go to the log; the legacy snapshot is never consulted again.
        store
            .append_messages(root, vec![(user_msg("new"), Some("m3".into()))])
            .await
            .expect("append");
        std::fs::remove_file(dir.path().join("root.json")).expect("remove legacy");
        let store = open_store(dir.path());
        let history = store
            .load_history_up_to(root, None, None)
            .await
            .expect("load");
        assert_eq!(texts(&history), vec!["old hi", "old hello", "new"]);
        // The rewritten metadata is versioned.
        let meta: serde_json::Value = serde_json::from_slice(
            &std::fs::read(dir.path().join("root.meta.json")).expect("read meta"),
        )
        .expect("parse meta");
        assert_eq!(meta["version"], serde_json::json!(THREAD_META_VERSION));
        assert_eq!(meta["title"], serde_json::json!("legacy title"));
    }

    /// Processed-id lookups are answered from the log itself, so they
    /// survive a restart with no separate file to fall out of sync.
    #[tokio::test]
    async fn processed_ids_are_looked_up_in_the_log() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let root = ThreadId::from_ref("root");
        let conv = open_store(dir.path());
        conv.ensure_root_thread(root).await.expect("root");
        conv.append_messages(
            root,
            vec![
                (user_msg("u"), Some("user-1".into())),
                (asst_msg("a"), Some("asst-1".into())),
                (InfinityMessage::Interrupt, None),
            ],
        )
        .await
        .expect("append");

        for store in [conv, open_store(dir.path())] {
            for id in ["user-1", "asst-1"] {
                assert!(
                    store.is_message_processed(root, id).await.expect("lookup"),
                    "{id} is persisted"
                );
            }
            assert!(
                !store
                    .is_message_processed(root, "user-2")
                    .await
                    .expect("lookup")
            );
            assert!(
                !store
                    .is_message_processed(ThreadId::from_ref("other"), "user-1")
                    .await
                    .expect("lookup"),
                "ids are scoped per thread"
            );
        }
        assert!(
            !dir.path().join("root.state.json").exists(),
            "no state file is written for processed ids"
        );
    }

    /// A pre-versioning views file (the bare `view_type → content` map)
    /// loads, and is rewritten in the versioned shape on first load.
    #[tokio::test]
    async fn legacy_views_file_is_upgraded() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let root = ThreadId::from_ref("root");
        std::fs::write(
            dir.path().join("root.views.json"),
            serde_json::to_vec(&serde_json::json!({"legacy": {"x": 2}})).expect("ser"),
        )
        .expect("write legacy views");

        let store = open_store(dir.path());
        assert_eq!(
            store.get_views(root).get("legacy"),
            Some(&serde_json::json!({"x": 2}))
        );
        let upgraded: serde_json::Value = serde_json::from_slice(
            &std::fs::read(dir.path().join("root.views.json")).expect("read"),
        )
        .expect("parse");
        assert_eq!(upgraded["version"], serde_json::json!(THREAD_VIEWS_VERSION));
        assert_eq!(upgraded["views"]["legacy"], serde_json::json!({"x": 2}));
    }

    /// Every versioned per-thread file from a newer daemon is refused
    /// before its layout is interpreted — even when that layout happens to
    /// parse as an older one (a views file with a single top-level map field
    /// looks like the legacy bare map) — and is never rewritten.
    #[tokio::test]
    async fn newer_versioned_files_are_never_reinterpreted_or_rewritten() {
        let newer = |v: u32| v + 1;
        let cases = [
            (
                "root.views.json",
                serde_json::json!({"version": newer(THREAD_VIEWS_VERSION), "entries": {"v": 1}}),
            ),
            (
                "root.meta.json",
                serde_json::json!({"version": newer(THREAD_META_VERSION), "thread": {}}),
            ),
        ];
        for (file, contents) in cases {
            let dir = tempfile::tempdir().expect("create temp dir");
            let root = ThreadId::from_ref("root");
            let path = dir.path().join(file);
            let bytes = serde_json::to_vec(&contents).expect("ser");
            std::fs::write(&path, &bytes).expect("write");

            let store = open_store(dir.path());
            // Writes that would rewrite the file are refused.
            store.set_view(root, "v", serde_json::json!(2));
            store.set_thread_title(root, "t");
            assert_eq!(
                std::fs::read(&path).expect("read"),
                bytes,
                "{file} untouched"
            );
        }

        let dir = tempfile::tempdir().expect("create temp dir");
        let state_dir = dir.path().join("state");
        std::fs::create_dir_all(&state_dir).expect("mkdir");
        let path = state_dir.join("root.state.json");
        let bytes = serde_json::to_vec(
            &serde_json::json!({"version": THREAD_STATE_VERSION + 1, "subs": []}),
        )
        .expect("ser");
        std::fs::write(&path, &bytes).expect("write");
        let (change_tx, _change_rx) = tokio::sync::mpsc::unbounded_channel();
        let session_store = Arc::new(tokio::sync::Mutex::new(
            crate::session_store::SessionStore::load(
                &dir.path().join("sessions.json").to_string_lossy(),
                change_tx,
            )
            .expect("load session index"),
        ));
        let state = PersistentStateStore::new(
            &state_dir,
            open_store(&dir.path().join("threads")),
            session_store,
        );
        let root = ThreadId::from_ref("root");
        assert!(
            state
                .add_active_subscription(root, rap_protocol::ToolCallId::from_ref("s"))
                .await
                .is_err()
        );
        assert_eq!(
            std::fs::read(&path).expect("read"),
            bytes,
            "state untouched"
        );
    }

    /// An unreadable views file affects only views: the conversation still
    /// loads, appends and answers dedup lookups.
    #[tokio::test]
    async fn unreadable_views_do_not_block_the_conversation() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let root = ThreadId::from_ref("root");
        {
            let store = open_store(dir.path());
            store.ensure_root_thread(root).await.expect("root");
            store
                .append_messages(root, vec![(user_msg("a"), Some("m1".into()))])
                .await
                .expect("append");
        }
        std::fs::write(dir.path().join("root.views.json"), b"{ torn").expect("corrupt views");

        let store = open_store(dir.path());
        assert!(
            store
                .is_message_processed(root, "m1")
                .await
                .expect("lookup")
        );
        store
            .append_messages(root, vec![(user_msg("b"), Some("m2".into()))])
            .await
            .expect("append despite unreadable views");
        assert_eq!(
            texts(
                &store
                    .load_history_up_to(root, None, None)
                    .await
                    .expect("load")
            ),
            vec!["a", "b"]
        );
        assert!(store.get_views(root).is_empty());
    }

    /// A legacy snapshot whose `thread_info` does not parse is an error,
    /// not a thread that silently does not exist.
    #[tokio::test]
    async fn unparseable_legacy_thread_info_is_an_error() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let root = ThreadId::from_ref("root");
        std::fs::write(
            dir.path().join("root.json"),
            serde_json::to_vec(&serde_json::json!({
                "messages": [],
                "thread_info": {"root_thread_id": 42},
            }))
            .expect("ser"),
        )
        .expect("write legacy snapshot");
        let store = open_store(dir.path());
        assert!(store.thread_exists(root).await.is_err());
    }

    /// A thread that cannot be loaded fails the whole session export instead
    /// of being left out (with its subtree), so a migration aborts rather
    /// than moving a partial session.
    #[tokio::test]
    async fn serialize_session_fails_on_an_unreadable_thread() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let root = ThreadId::from_ref("root");
        let child = {
            let store = open_store(dir.path());
            store.ensure_root_thread(root).await.expect("root");
            store
                .spawn_thread(ThreadSpawn::new(
                    root,
                    rap_protocol::ToolCallId::from_ref("tc-1"),
                    SpawnKind::Child,
                    SpawnContext::Fresh,
                ))
                .await
                .expect("spawn")
        };
        std::fs::write(dir.path().join(format!("{child}.views.json")), b"{ torn")
            .expect("corrupt child views");

        let err = open_store(dir.path())
            .serialize_session(root)
            .expect_err("an unreadable child fails the export");
        assert!(err.to_string().contains(child.as_str()), "{err}");
    }

    /// The first view update in a process merges into the views already on
    /// disk instead of replacing the file with just the new view.
    #[tokio::test]
    async fn set_view_merges_into_persisted_views() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let root = ThreadId::from_ref("root");
        {
            let store = open_store(dir.path());
            store.ensure_root_thread(root).await.expect("root");
            store.set_view(root, "diff", serde_json::json!({"files": 1}));
        }
        let store = open_store(dir.path());
        store.set_view(root, "status", serde_json::json!("ok"));
        let views = open_store(dir.path()).get_views(root);
        assert_eq!(views.get("diff"), Some(&serde_json::json!({"files": 1})));
        assert_eq!(views.get("status"), Some(&serde_json::json!("ok")));
    }

    /// A log written by a newer daemon is refused (never appended to in the
    /// old format), and the refusal surfaces as an error rather than an
    /// empty thread.
    #[tokio::test]
    async fn newer_log_version_is_refused() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let root = ThreadId::from_ref("root");
        std::fs::write(
            dir.path().join("root.jsonl"),
            format!(
                "{{\"kind\":\"header\",\"version\":{},\"thread_id\":\"root\"}}\n",
                THREAD_LOG_VERSION + 1
            ),
        )
        .expect("write");
        let store = open_store(dir.path());
        let err = store
            .append_messages(root, vec![(user_msg("x"), Some("m1".into()))])
            .await
            .expect_err("newer version must be refused");
        assert!(err.to_string().contains("newer"), "{err}");
        assert_eq!(
            std::fs::read_to_string(dir.path().join("root.jsonl"))
                .expect("read")
                .lines()
                .count(),
            1,
            "nothing was appended"
        );
    }

    /// A pre-versioning state file (which carried processed ids) loads, is
    /// rewritten in the versioned shape without them, and its subscriptions
    /// and pending choices survive.
    #[tokio::test]
    async fn legacy_state_file_is_upgraded() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let root = ThreadId::from_ref("root");
        let (change_tx, _change_rx) = tokio::sync::mpsc::unbounded_channel();
        let session_store = Arc::new(tokio::sync::Mutex::new(
            crate::session_store::SessionStore::load(
                &dir.path().join("sessions.json").to_string_lossy(),
                change_tx,
            )
            .expect("load session index"),
        ));
        let state_dir = dir.path().join("state");
        std::fs::create_dir_all(&state_dir).expect("mkdir");
        std::fs::write(
            state_dir.join("root.state.json"),
            serde_json::to_vec(&serde_json::json!({
                "processed_message_ids": ["stale-1"],
                "metadata": {"user_id": "u1"},
                "subscriptions": ["sub-1"],
                "pending_user_choices": [],
            }))
            .expect("ser"),
        )
        .expect("write legacy state");

        let conv = open_store(&dir.path().join("threads"));
        let state = PersistentStateStore::new(&state_dir, conv.clone(), session_store);
        assert_eq!(
            state.get_active_subscriptions(root).await.expect("subs"),
            vec![rap_protocol::ToolCallId::from("sub-1")]
        );
        assert_eq!(
            state.get_metadata(root).await.expect("metadata"),
            Some(serde_json::json!({"user_id": "u1"}))
        );
        let upgraded: serde_json::Value = serde_json::from_slice(
            &std::fs::read(state_dir.join("root.state.json")).expect("read"),
        )
        .expect("parse");
        assert_eq!(upgraded["version"], serde_json::json!(THREAD_STATE_VERSION));
        assert!(
            upgraded.get("processed_message_ids").is_none(),
            "processed ids are no longer stored: {upgraded}"
        );
    }
}
