//! Crash-safe file primitives for the daemon's on-disk state.
//!
//! Two write patterns cover every file the daemon persists:
//!
//! - **Append-only logs** ([`ThreadLog`]): a thread's conversation history is
//!   a JSONL file whose first line is a [`ThreadLogEntry::Header`] and whose
//!   remaining lines are appended, never rewritten. A crash mid-append can
//!   only tear the *last* line, so loading recovers the longest valid prefix
//!   and truncates the torn tail before anything new is appended.
//! - **Atomic replacement** ([`write_atomic`]): small "last writer wins"
//!   documents (thread metadata, tool state, views, the session index) are
//!   written to a temporary file in the same directory, fsynced, and renamed
//!   over the destination, so readers only ever see the old or the new
//!   contents, never a partial write.
//!
//! Every file carries a format version so future layout changes can migrate
//! old files explicitly instead of guessing from their shape. The version is
//! always read and checked **before** the rest of a file is interpreted (see
//! [`read_versioned_json`] and [`ThreadLog::load`]): a file written by a newer
//! daemon is refused outright, never parsed as some older layout it happens
//! to resemble, never truncated, and never rewritten. Files written before
//! versioning was introduced have no `version` field and read as
//! [`LEGACY_VERSION`] (`0`).

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::FileExt;
use std::path::Path;

use infinity_agent_core::ThreadId;
use infinity_agent_core::message::{InfinityMessage, InputMessage};
use infinity_agent_core::stores::CompactionSummary;
use infinity_agent_core::traits::PendingInputs;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// The version deserialized for files written before format versioning
/// existed (the `version` field is absent).
pub const LEGACY_VERSION: u32 = 0;

/// Current format version of a thread's conversation log (`{thread_id}.jsonl`).
///
/// * 1: `message` and `compaction_summary` entries.
/// * 2: adds `input`, `folded` and `dropped` entries (the pending-input
///   journal). A version-1 log is upgraded in place the first time it is
///   loaded.
pub const THREAD_LOG_VERSION: u32 = 2;
/// Current format version of a thread's metadata file (`{thread_id}.meta.json`).
pub const THREAD_META_VERSION: u32 = 1;
/// Current format version of a thread's views file (`{thread_id}.views.json`).
pub const THREAD_VIEWS_VERSION: u32 = 1;
/// Current format version of a thread's tool-state file (`{thread_id}.state.json`).
pub const THREAD_STATE_VERSION: u32 = 1;
/// Current format version of the session index (`sessions.json`).
pub const SESSIONS_VERSION: u32 = 1;

/// Errors from reading or writing persisted state.
#[derive(Debug)]
pub enum PersistError {
    Io {
        path: String,
        source: io::Error,
    },
    /// The file is well-formed but was written by a newer format version
    /// than this daemon understands. Refusing to read (and therefore to
    /// write) it is deliberate: appending in the old format would corrupt
    /// the newer file.
    UnsupportedVersion {
        path: String,
        found: u32,
        supported: u32,
    },
    /// A complete, newline-terminated log line (or a whole JSON document)
    /// failed to parse. This is not a torn write — torn tails are repaired
    /// transparently — so it is surfaced rather than silently truncated.
    Corrupt {
        path: String,
        detail: String,
    },
}

impl std::fmt::Display for PersistError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PersistError::Io { path, source } => write!(f, "{path}: {source}"),
            PersistError::UnsupportedVersion {
                path,
                found,
                supported,
            } => write!(
                f,
                "{path}: format version {found} is newer than the supported version {supported} \
                 (was this file written by a newer daemon?)"
            ),
            PersistError::Corrupt { path, detail } => write!(f, "{path}: corrupt: {detail}"),
        }
    }
}

impl std::error::Error for PersistError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            PersistError::Io { source, .. } => Some(source),
            _ => None,
        }
    }
}

fn io_err(path: &Path, source: io::Error) -> PersistError {
    PersistError::Io {
        path: path.display().to_string(),
        source,
    }
}

/// Fail if `found` is a version this daemon cannot read.
pub fn check_version(path: &Path, found: u32, supported: u32) -> Result<(), PersistError> {
    if found > supported {
        return Err(PersistError::UnsupportedVersion {
            path: path.display().to_string(),
            found,
            supported,
        });
    }
    Ok(())
}

/// Remove `id` from whichever pending stage it is in (committed or dropped).
fn settle_pending(pending: &mut PendingInputs, id: &str) {
    pending.queued.retain(|(_, q)| q != id);
    pending.folded.retain(|(_, f)| f != id);
}

/// Flush a directory so a rename (or new file) inside it is durable.
fn sync_dir(dir: &Path) -> io::Result<()> {
    // Directory fsync is a no-op or unsupported on some platforms/filesystems;
    // those report an error we can safely ignore after logging.
    match File::open(dir).and_then(|d| d.sync_all()) {
        Ok(()) => Ok(()),
        Err(e) if cfg!(windows) => {
            tracing::debug!(dir = %dir.display(), error = %e, "directory fsync unsupported");
            Ok(())
        }
        Err(e) => Err(e),
    }
}

/// Atomically replace the file at `path` with `bytes`: write to a uniquely
/// named temporary file in the same directory, fsync it, rename it over
/// `path`, and fsync the directory. A crash at any point leaves either the
/// previous contents or the new ones; the temporary file is removed on every
/// failure path (it is dropped unless persisted).
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), PersistError> {
    let dir = path.parent().unwrap_or_else(|| Path::new("."));
    (|| -> io::Result<()> {
        let mut tmp = tempfile::Builder::new()
            .prefix(".")
            .suffix(".tmp")
            .tempfile_in(dir)?;
        tmp.write_all(bytes)?;
        tmp.as_file().sync_all()?;
        tmp.persist(path).map_err(|e| e.error)?;
        sync_dir(dir)
    })()
    .map_err(|e| io_err(path, e))
}

/// Serialize `value` as pretty JSON and [`write_atomic`] it to `path`.
pub fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<(), PersistError> {
    let json = serde_json::to_vec_pretty(value).map_err(|e| PersistError::Corrupt {
        path: path.display().to_string(),
        detail: format!("serialization failed: {e}"),
    })?;
    write_atomic(path, &json)
}

/// Read and parse a JSON document, returning `Ok(None)` if the file does not
/// exist. Parse failures are reported as [`PersistError::Corrupt`].
pub fn read_json<T: DeserializeOwned>(path: &Path) -> Result<Option<T>, PersistError> {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(io_err(path, e)),
    };
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|e| PersistError::Corrupt {
            path: path.display().to_string(),
            detail: e.to_string(),
        })
}

/// Read a versioned JSON document, returning `Ok(None)` if the file does not
/// exist. The top-level `version` field is read and checked against
/// `supported` *before* the caller interprets the rest of the document, so
/// the caller can pick the layout by version instead of by trial parsing. An
/// absent `version` (a file written before versioning) reads as
/// [`LEGACY_VERSION`].
pub fn read_versioned_json(
    path: &Path,
    supported: u32,
) -> Result<Option<(u32, serde_json::Value)>, PersistError> {
    let Some(value) = read_json::<serde_json::Value>(path)? else {
        return Ok(None);
    };
    let version = document_version(path, &value)?;
    check_version(path, version, supported)?;
    Ok(Some((version, value)))
}

/// The `version` field of a JSON object ([`LEGACY_VERSION`] if absent).
fn document_version(path: &Path, value: &serde_json::Value) -> Result<u32, PersistError> {
    let corrupt = |detail: String| PersistError::Corrupt {
        path: path.display().to_string(),
        detail,
    };
    let serde_json::Value::Object(map) = value else {
        return Err(corrupt("expected a JSON object".to_owned()));
    };
    match map.get("version") {
        None => Ok(LEGACY_VERSION),
        Some(v) => v
            .as_u64()
            .and_then(|v| u32::try_from(v).ok())
            .ok_or_else(|| corrupt(format!("invalid version {v}"))),
    }
}

// ── Thread conversation log ──

/// One line of a thread's conversation log.
///
/// The log is the single source of truth for a thread's conversation: its
/// messages (inputs with the dedup id they arrived under, so processed-id
/// lookups are answered from the log rather than a second file) and its
/// compaction summaries, in the order they were committed.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ThreadLogEntry {
    /// Always the first line.
    Header { version: u32, thread_id: ThreadId },
    /// A committed history entry. `id` is the dedup id it arrived under,
    /// for inputs from the input queue; see
    /// [`ConversationStore::append_messages`](infinity_agent_core::traits::ConversationStore::append_messages).
    Message {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        message: InfinityMessage,
    },
    /// A compaction summary covering the thread's first `up_to_order`
    /// messages.
    CompactionSummary {
        summary: String,
        up_to_order: i64,
        /// The system prompt snapshot recorded with the compaction (absent
        /// in logs written before it was).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        system_prompt: Option<String>,
    },
    /// An input the thread received and holds queued, not yet folded into
    /// history (see the pending-inputs notes on
    /// [`ConversationStore`](infinity_agent_core::traits::ConversationStore)).
    /// It stays pending until a [`Folded`](Self::Folded) entry with the same
    /// `id` moves it on, a [`Message`](Self::Message) with the same `id`
    /// commits it, or a [`Dropped`](Self::Dropped) names it.
    Input { id: String, message: InputMessage },
    /// An input folded into the thread's in-memory history but not yet
    /// validated by model output: the history entry it became. The latest
    /// entry for an `id` wins. Settled like [`Input`](Self::Input).
    Folded { id: String, entry: InfinityMessage },
    /// A pending input that will never be committed.
    Dropped { id: String },
}

/// The contents of a thread log after loading. Message ids follow the
/// [`ThreadLogEntry::Message`] convention; `pending_inputs` are the
/// journaled inputs neither committed nor dropped, by stage.
#[derive(Debug, Default)]
pub struct LoadedThreadLog {
    pub messages: Vec<(InfinityMessage, Option<String>)>,
    pub compaction_summaries: Vec<CompactionSummary>,
    pub pending_inputs: PendingInputs,
}

/// A thread's append-only conversation log at a fixed path.
pub struct ThreadLog<'a> {
    pub path: &'a Path,
    pub thread_id: &'a ThreadId<str>,
}

impl ThreadLog<'_> {
    fn corrupt(&self, detail: String) -> PersistError {
        PersistError::Corrupt {
            path: self.path.display().to_string(),
            detail,
        }
    }

    fn header_line(&self) -> Vec<u8> {
        let mut line = serde_json::to_vec(&ThreadLogEntry::Header {
            version: THREAD_LOG_VERSION,
            thread_id: self.thread_id.to_owned(),
        })
        .expect("bug: header serialization failed");
        line.push(b'\n');
        line
    }

    fn encode(&self, entries: &[ThreadLogEntry]) -> Result<Vec<u8>, PersistError> {
        let mut buf = Vec::new();
        for entry in entries {
            serde_json::to_writer(&mut buf, entry)
                .map_err(|e| self.corrupt(format!("serialization failed: {e}")))?;
            buf.push(b'\n');
        }
        Ok(buf)
    }

    /// Load the log, returning `Ok(None)` if it does not exist.
    ///
    /// The header's version is checked first, before anything else is
    /// parsed or repaired: a log from a newer daemon is refused untouched
    /// (its entry kinds may not parse here, and its torn tail, if any, is
    /// for that daemon to repair).
    ///
    /// Recovers the longest valid prefix: a trailing line without a
    /// terminating newline is a torn write from a crash mid-append, so it is
    /// dropped (with a warning) and the file is truncated to the last
    /// complete line, keeping the on-disk log consistent with what was
    /// loaded before anything new is appended. A complete line that fails
    /// to parse is *not* a torn write and is reported as corruption.
    pub fn load(&self) -> Result<Option<LoadedThreadLog>, PersistError> {
        let bytes = match std::fs::read(self.path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io_err(self.path, e)),
        };

        // Version first. Only a *complete* first line can identify the
        // writer; a torn first line means no entry was ever committed, so
        // there is nothing to lose by recovering it as empty below.
        if let Some(end) = bytes.iter().position(|&b| b == b'\n') {
            self.check_header_version(&bytes[..end])?;
        }

        // Split into complete lines; whatever follows the last newline is a
        // torn tail.
        let valid_len = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        let complete = &bytes[..valid_len];

        let mut loaded = LoadedThreadLog::default();
        let mut saw_header = false;
        let mut header_version = THREAD_LOG_VERSION;
        for (idx, line) in complete.split(|&b| b == b'\n').enumerate() {
            if line.is_empty() {
                // The final split element after the last '\n', or a stray
                // blank line.
                continue;
            }
            let entry: ThreadLogEntry = serde_json::from_slice(line)
                .map_err(|e| self.corrupt(format!("line {}: {e}", idx + 1)))?;
            match entry {
                ThreadLogEntry::Header { version, thread_id } => {
                    if saw_header {
                        return Err(self.corrupt(format!("line {}: duplicate header", idx + 1)));
                    }
                    check_version(self.path, version, THREAD_LOG_VERSION)?;
                    header_version = version;
                    if thread_id != *self.thread_id {
                        return Err(self.corrupt(format!(
                            "header names thread {thread_id} but file belongs to {}",
                            self.thread_id
                        )));
                    }
                    saw_header = true;
                }
                entry if !saw_header => {
                    return Err(self.corrupt(format!(
                        "line {}: expected header, found {entry:?}",
                        idx + 1
                    )));
                }
                ThreadLogEntry::Message { id, message } => {
                    // Committing an input settles its pending entry.
                    if let Some(id) = &id {
                        settle_pending(&mut loaded.pending_inputs, id);
                    }
                    loaded.messages.push((message, id));
                }
                ThreadLogEntry::CompactionSummary {
                    summary,
                    up_to_order,
                    system_prompt,
                } => loaded.compaction_summaries.push(CompactionSummary {
                    summary,
                    up_to_order,
                    system_prompt,
                }),
                ThreadLogEntry::Input { id, message } => {
                    let pending = &mut loaded.pending_inputs;
                    let known = pending.queued.iter().any(|(_, q)| *q == id)
                        || pending.folded.iter().any(|(_, f)| *f == id);
                    if !known {
                        pending.queued.push((message, id));
                    }
                }
                ThreadLogEntry::Folded { id, entry } => {
                    let pending = &mut loaded.pending_inputs;
                    pending.queued.retain(|(_, q)| *q != id);
                    match pending.folded.iter_mut().find(|(_, f)| *f == id) {
                        Some(slot) => slot.0 = entry,
                        None => pending.folded.push((entry, id)),
                    }
                }
                ThreadLogEntry::Dropped { id } => settle_pending(&mut loaded.pending_inputs, &id),
            }
        }
        // Repair only once the whole prefix has parsed, so a corrupt log is
        // always left exactly as found.
        if valid_len < bytes.len() {
            tracing::warn!(
                path = %self.path.display(),
                dropped_bytes = bytes.len() - valid_len,
                "thread log has a torn trailing line (crash mid-append?); \
                 recovering the last complete prefix"
            );
            OpenOptions::new()
                .write(true)
                .open(self.path)
                .and_then(|f| f.set_len(valid_len as u64))
                .map_err(|e| io_err(self.path, e))?;
        }
        // Upgrade an older log in place once it has been read, so every
        // file on disk is at the current version (and a daemon that is then
        // rolled back refuses it cleanly instead of tripping over entry
        // kinds it does not know). Atomic: a crash leaves the old file.
        if saw_header && header_version < THREAD_LOG_VERSION {
            tracing::info!(
                path = %self.path.display(),
                from = header_version,
                to = THREAD_LOG_VERSION,
                "upgrading thread log format"
            );
            self.rewrite(&loaded)?;
        }
        // An empty (or fully torn) file is indistinguishable from a missing
        // one: the header is written with the first append.
        Ok(Some(loaded))
    }

    /// Check the version of the (complete) first line without assuming
    /// anything else about its layout.
    fn check_header_version(&self, line: &[u8]) -> Result<(), PersistError> {
        let value: serde_json::Value =
            serde_json::from_slice(line).map_err(|e| self.corrupt(format!("line 1: {e}")))?;
        if value.get("kind").and_then(|k| k.as_str()) != Some("header") {
            return Err(self.corrupt("line 1: expected header".to_owned()));
        }
        check_version(
            self.path,
            document_version(self.path, &value)?,
            THREAD_LOG_VERSION,
        )
    }

    /// Append entries durably. Creates the file (with its header) on first
    /// use. All lines are written with a single `write_all` followed by
    /// `fdatasync`, so a crash tears at most the final line. If the write
    /// itself fails, the file is truncated back to its previous length, and
    /// appending to a log whose last line is torn is refused, so a partial
    /// line can never end up in the middle of the log.
    pub fn append(&self, entries: &[ThreadLogEntry]) -> Result<(), PersistError> {
        if entries.is_empty() {
            return Ok(());
        }
        let mut file = OpenOptions::new()
            .create(true)
            .read(true)
            .append(true)
            .open(self.path)
            .map_err(|e| io_err(self.path, e))?;
        let previous_len = file.metadata().map_err(|e| io_err(self.path, e))?.len();
        if previous_len > 0 {
            // Only ever append after a complete line. A loaded log never ends
            // torn (`load` repairs it), so a torn tail here means an earlier
            // append in this process failed and so did its rollback.
            // Appending after it would bury the torn line mid-log, where
            // `load` treats it as corruption. Retrying the repair here would
            // be the same truncation that just failed, and after an I/O error
            // the in-process view of the file is not trustworthy anyway, so
            // appends are refused until a restart reloads the log from disk.
            let mut last = [0u8; 1];
            file.read_exact_at(&mut last, previous_len - 1)
                .map_err(|e| io_err(self.path, e))?;
            if last != *b"\n" {
                return Err(self
                    .corrupt("log ends in a torn line; restart the daemon to recover".to_owned()));
            }
        }
        let mut buf = if previous_len == 0 {
            self.header_line()
        } else {
            Vec::new()
        };
        buf.extend(self.encode(entries)?);
        if let Err(e) = file.write_all(&buf).and_then(|()| file.sync_data()) {
            if let Err(truncate_err) = file.set_len(previous_len) {
                tracing::error!(
                    path = %self.path.display(),
                    error = %truncate_err,
                    "failed to roll back a partial append; further appends are \
                     refused until the daemon restarts"
                );
            }
            return Err(io_err(self.path, e));
        }
        if previous_len == 0 {
            // The file may be new: make its directory entry durable too.
            let dir = self.path.parent().unwrap_or_else(|| Path::new("."));
            sync_dir(dir).map_err(|e| io_err(self.path, e))?;
        }
        Ok(())
    }

    /// Replace the whole log (header included) atomically. Used when a thread
    /// is imported or migrated from an older on-disk format, never for
    /// ordinary appends.
    pub fn rewrite(&self, contents: &LoadedThreadLog) -> Result<(), PersistError> {
        let mut buf = self.header_line();
        let entries: Vec<ThreadLogEntry> = contents
            .messages
            .iter()
            .map(|(message, id)| ThreadLogEntry::Message {
                id: id.clone(),
                message: message.clone(),
            })
            .chain(contents.compaction_summaries.iter().map(|c| {
                ThreadLogEntry::CompactionSummary {
                    summary: c.summary.clone(),
                    up_to_order: c.up_to_order,
                    system_prompt: c.system_prompt.clone(),
                }
            }))
            .chain(contents.pending_inputs.queued.iter().map(|(message, id)| {
                ThreadLogEntry::Input {
                    id: id.clone(),
                    message: message.clone(),
                }
            }))
            .chain(contents.pending_inputs.folded.iter().map(|(entry, id)| {
                ThreadLogEntry::Folded {
                    id: id.clone(),
                    entry: entry.clone(),
                }
            }))
            .collect();
        buf.extend(self.encode(&entries)?);
        write_atomic(self.path, &buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use infinity_provider_protocol::message::UserContent;

    fn user(text: &str) -> InfinityMessage {
        InfinityMessage::User {
            content: UserContent::text(text),
        }
    }

    /// Messages as `(dedup id, JSON)` pairs, for equality assertions
    /// (`InfinityMessage` is not `PartialEq`).
    fn as_json(
        messages: &[(InfinityMessage, Option<String>)],
    ) -> Vec<(Option<String>, serde_json::Value)> {
        messages
            .iter()
            .map(|(m, id)| (id.clone(), serde_json::to_value(m).expect("serialize")))
            .collect()
    }

    fn msg_entry(id: &str, text: &str) -> ThreadLogEntry {
        ThreadLogEntry::Message {
            id: Some(id.to_owned()),
            message: user(text),
        }
    }

    fn input_entry(id: &str, text: &str) -> ThreadLogEntry {
        ThreadLogEntry::Input {
            id: id.to_owned(),
            message: InputMessage::user_text("t", text),
        }
    }

    /// The dedup ids of the queued (not yet folded) pending inputs.
    fn queued_ids(loaded: &LoadedThreadLog) -> Vec<&str> {
        loaded
            .pending_inputs
            .queued
            .iter()
            .map(|(_, id)| id.as_str())
            .collect()
    }

    /// The folded pending inputs as `(dedup id, history entry)` pairs.
    fn folded(loaded: &LoadedThreadLog) -> Vec<(&str, &InfinityMessage)> {
        loaded
            .pending_inputs
            .folded
            .iter()
            .map(|(entry, id)| (id.as_str(), entry))
            .collect()
    }

    /// A journaled input stays pending until a message with its id commits
    /// it or a `dropped` entry names it; order of arrival is preserved and a
    /// redelivered id is recorded once.
    #[test]
    fn pending_inputs_follow_commit_and_drop_entries() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("t.jsonl");
        let log = ThreadLog {
            path: &path,
            thread_id: ThreadId::from_ref("t"),
        };
        log.append(&[
            input_entry("a", "first"),
            input_entry("b", "second"),
            input_entry("c", "third"),
            input_entry("a", "first again"),
        ])
        .expect("append inputs");
        assert_eq!(
            queued_ids(&log.load().expect("load").expect("exists")),
            ["a", "b", "c"]
        );

        // `b` is committed, `a` is dropped; `c` stays pending.
        log.append(&[
            msg_entry("b", "second"),
            ThreadLogEntry::Dropped { id: "a".to_owned() },
        ])
        .expect("append settlements");
        let loaded = log.load().expect("load").expect("exists");
        assert_eq!(queued_ids(&loaded), ["c"]);
        assert_eq!(
            as_json(&loaded.messages),
            as_json(&[(user("second"), Some("b".to_owned()))])
        );

        // A rewrite (used for upgrades and imports) keeps the pending set.
        log.rewrite(&loaded).expect("rewrite");
        assert_eq!(
            queued_ids(&log.load().expect("load").expect("exists")),
            ["c"]
        );
    }

    /// A `folded` entry moves an input from the queued stage to the folded
    /// stage, carrying the history entry it became; a later `folded` entry
    /// for the same id replaces that entry (the unvalidated tail is
    /// re-reported after an overflow rewrites it). Committing or dropping
    /// the id settles it from either stage.
    #[test]
    fn folded_entries_move_inputs_between_stages_and_latest_wins() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("t.jsonl");
        let log = ThreadLog {
            path: &path,
            thread_id: ThreadId::from_ref("t"),
        };
        log.append(&[
            input_entry("a", "first"),
            input_entry("b", "second"),
            ThreadLogEntry::Folded {
                id: "a".to_owned(),
                entry: user("first"),
            },
        ])
        .expect("append");
        let loaded = log.load().expect("load").expect("exists");
        assert_eq!(queued_ids(&loaded), ["b"]);
        assert_eq!(
            folded(&loaded)
                .iter()
                .map(|(id, m)| (*id, serde_json::to_value(m).expect("serialize")))
                .collect::<Vec<_>>(),
            [("a", serde_json::to_value(user("first")).expect("serialize"))]
        );

        // The folded entry is replaced, not duplicated; a redelivered input
        // for a folded id is not re-queued.
        log.append(&[
            ThreadLogEntry::Folded {
                id: "a".to_owned(),
                entry: user("first (rewritten)"),
            },
            input_entry("a", "first"),
        ])
        .expect("append replacement");
        let loaded = log.load().expect("load").expect("exists");
        assert_eq!(queued_ids(&loaded), ["b"]);
        assert_eq!(
            folded(&loaded)
                .iter()
                .map(|(id, m)| (*id, serde_json::to_value(m).expect("serialize")))
                .collect::<Vec<_>>(),
            [(
                "a",
                serde_json::to_value(user("first (rewritten)")).expect("serialize")
            )]
        );

        // A rewrite keeps both stages.
        log.rewrite(&loaded).expect("rewrite");
        let loaded = log.load().expect("load").expect("exists");
        assert_eq!(queued_ids(&loaded), ["b"]);
        assert_eq!(folded(&loaded).len(), 1);

        // Committing `a` and dropping `b` settles both stages.
        log.append(&[
            msg_entry("a", "first (rewritten)"),
            ThreadLogEntry::Dropped { id: "b".to_owned() },
        ])
        .expect("append settlements");
        let loaded = log.load().expect("load").expect("exists");
        assert!(
            loaded.pending_inputs.is_empty(),
            "{:?}",
            loaded.pending_inputs
        );
        assert_eq!(
            as_json(&loaded.messages),
            as_json(&[(user("first (rewritten)"), Some("a".to_owned()))])
        );
    }

    /// A log written at format version 1 loads and is upgraded in place to
    /// the current version, so a later rollback refuses it cleanly rather
    /// than choking on `input` entries appended afterwards.
    #[test]
    fn version_1_log_is_upgraded_on_load() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("t.jsonl");
        let header = serde_json::json!({"kind": "header", "version": 1, "thread_id": "t"});
        let message = serde_json::to_value(msg_entry("m1", "one")).expect("serialize");
        std::fs::write(&path, format!("{header}\n{message}\n")).expect("write v1 log");

        let log = ThreadLog {
            path: &path,
            thread_id: ThreadId::from_ref("t"),
        };
        let loaded = log.load().expect("load v1").expect("exists");
        assert_eq!(
            as_json(&loaded.messages),
            as_json(&[(user("one"), Some("m1".to_owned()))])
        );
        assert!(loaded.pending_inputs.is_empty());

        let first_line = std::fs::read_to_string(&path)
            .expect("read")
            .lines()
            .next()
            .expect("header")
            .to_owned();
        let header: serde_json::Value = serde_json::from_str(&first_line).expect("parse header");
        assert_eq!(header["version"], THREAD_LOG_VERSION);

        // And the upgraded log accepts the new entry kinds.
        log.append(&[input_entry("p", "pending")])
            .expect("append input");
        assert_eq!(
            queued_ids(&log.load().expect("load").expect("exists")),
            ["p"]
        );
    }

    #[test]
    fn append_then_load_round_trips() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("t.jsonl");
        let log = ThreadLog {
            path: &path,
            thread_id: ThreadId::from_ref("t"),
        };
        assert!(log.load().expect("load missing").is_none());

        log.append(&[msg_entry("m1", "one"), msg_entry("m2", "two")])
            .expect("append");
        log.append(&[ThreadLogEntry::CompactionSummary {
            summary: "s".to_owned(),
            up_to_order: 2,
            system_prompt: None,
        }])
        .expect("append compaction");

        let loaded = log.load().expect("load").expect("exists");
        assert_eq!(
            as_json(&loaded.messages),
            as_json(&[
                (user("one"), Some("m1".to_owned())),
                (user("two"), Some("m2".to_owned()))
            ])
        );
        assert_eq!(loaded.compaction_summaries.len(), 1);
        assert_eq!(loaded.compaction_summaries[0].up_to_order, 2);

        // Exactly one header line, first.
        let text = std::fs::read_to_string(&path).expect("read");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4);
        assert!(lines[0].contains("\"kind\":\"header\""));
        assert!(lines[0].contains(&format!("\"version\":{THREAD_LOG_VERSION}")));
    }

    #[test]
    fn torn_tail_is_dropped_and_truncated() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("t.jsonl");
        let log = ThreadLog {
            path: &path,
            thread_id: ThreadId::from_ref("t"),
        };
        log.append(&[msg_entry("m1", "one"), msg_entry("m2", "two")])
            .expect("append");

        // Simulate a crash mid-append: a partial third line.
        let mut f = OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("open for append");
        f.write_all(b"{\"kind\":\"message\",\"id\":\"m3\",\"mess")
            .expect("write partial");
        drop(f);
        let torn_len = std::fs::metadata(&path).expect("stat").len();

        // Until the log is loaded again (on restart, which repairs it), appending after the
        // torn line is refused rather than burying it mid-log.
        log.append(&[msg_entry("m3", "three")])
            .expect_err("append after a torn tail");
        assert_eq!(std::fs::metadata(&path).expect("stat").len(), torn_len);

        let loaded = log.load().expect("load").expect("exists");
        assert_eq!(loaded.messages.len(), 2, "torn line is dropped");
        assert!(
            std::fs::metadata(&path).expect("stat").len() < torn_len,
            "file truncated to the last complete line"
        );

        // Appending after recovery yields a clean log.
        log.append(&[msg_entry("m3", "three")]).expect("append");
        let loaded = log.load().expect("load").expect("exists");
        assert_eq!(loaded.messages.len(), 3);
        assert_eq!(loaded.messages[2].1.as_deref(), Some("m3"));
    }

    #[test]
    fn torn_header_recovers_to_empty_log() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("t.jsonl");
        std::fs::write(&path, b"{\"kind\":\"header\",\"ver").expect("write");
        let log = ThreadLog {
            path: &path,
            thread_id: ThreadId::from_ref("t"),
        };
        let loaded = log.load().expect("load").expect("exists");
        assert!(loaded.messages.is_empty());
        // The next append rewrites the header.
        log.append(&[msg_entry("m1", "one")]).expect("append");
        let text = std::fs::read_to_string(&path).expect("read");
        assert_eq!(text.lines().count(), 2);
        assert!(text.lines().next().expect("header").contains("header"));
    }

    #[test]
    fn complete_but_corrupt_line_is_an_error_not_truncated() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("t.jsonl");
        let log = ThreadLog {
            path: &path,
            thread_id: ThreadId::from_ref("t"),
        };
        log.append(&[msg_entry("m1", "one")]).expect("append");
        let mut f = OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("open for append");
        // A corrupt complete line followed by a torn tail.
        f.write_all(b"not json\n{\"kind\":\"mess")
            .expect("write garbage");
        drop(f);
        let before = std::fs::read(&path).expect("read");
        let err = log.load().expect_err("corrupt line must fail");
        assert!(matches!(err, PersistError::Corrupt { .. }), "{err}");
        assert_eq!(
            std::fs::read(&path).expect("read"),
            before,
            "a corrupt log is left exactly as found, torn tail included"
        );
    }

    #[test]
    fn newer_version_is_rejected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("t.jsonl");
        std::fs::write(
            &path,
            format!(
                "{{\"kind\":\"header\",\"version\":{},\"thread_id\":\"t\"}}\n",
                THREAD_LOG_VERSION + 1
            ),
        )
        .expect("write");
        let log = ThreadLog {
            path: &path,
            thread_id: ThreadId::from_ref("t"),
        };
        let err = log.load().expect_err("newer version must fail");
        assert!(
            matches!(err, PersistError::UnsupportedVersion { .. }),
            "{err}"
        );
    }

    /// A log from a newer daemon is refused before any other parsing or
    /// repair: even if its header has a different shape and its tail is
    /// torn, the file is left byte-for-byte untouched.
    #[test]
    fn newer_version_with_new_layout_and_torn_tail_is_untouched() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("t.jsonl");
        let contents = format!(
            "{{\"kind\":\"header\",\"version\":{},\"thread\":{{\"id\":\"t\"}}}}\n\
             {{\"kind\":\"some_future_entry\"}}\n{{\"kind\":\"some_fu",
            THREAD_LOG_VERSION + 1
        );
        std::fs::write(&path, &contents).expect("write");
        let log = ThreadLog {
            path: &path,
            thread_id: ThreadId::from_ref("t"),
        };
        let err = log.load().expect_err("newer version must fail");
        assert!(
            matches!(err, PersistError::UnsupportedVersion { .. }),
            "{err}"
        );
        assert_eq!(
            std::fs::read_to_string(&path).expect("read"),
            contents,
            "not truncated"
        );
    }

    /// The version is read before the layout: a newer document is refused
    /// even when it does not look like any layout this daemon knows, and an
    /// unversioned document reads as the legacy version.
    #[test]
    fn read_versioned_json_checks_version_first() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("x.json");

        std::fs::write(&path, b"{\"version\": 99, \"anything\": [1, 2]}").expect("write");
        let err = read_versioned_json(&path, 1).expect_err("newer version");
        assert!(
            matches!(err, PersistError::UnsupportedVersion { found: 99, .. }),
            "{err}"
        );

        std::fs::write(&path, b"{\"a\": 1}").expect("write");
        let (version, _) = read_versioned_json(&path, 1)
            .expect("read")
            .expect("exists");
        assert_eq!(version, LEGACY_VERSION);

        std::fs::write(&path, b"{\"version\": \"two\"}").expect("write");
        let err = read_versioned_json(&path, 1).expect_err("non-integer version");
        assert!(matches!(err, PersistError::Corrupt { .. }), "{err}");
    }

    #[test]
    fn rewrite_replaces_contents() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("t.jsonl");
        let log = ThreadLog {
            path: &path,
            thread_id: ThreadId::from_ref("t"),
        };
        log.append(&[msg_entry("old", "old")]).expect("append");
        log.rewrite(&LoadedThreadLog {
            messages: vec![(user("new"), None)],
            compaction_summaries: vec![],
            pending_inputs: PendingInputs::default(),
        })
        .expect("rewrite");
        let loaded = log.load().expect("load").expect("exists");
        assert_eq!(as_json(&loaded.messages), as_json(&[(user("new"), None)]));
    }
}
