use std::collections::HashMap;
use std::collections::HashSet;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, Multipart, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use serde::Deserialize;
use tokio::io::AsyncReadExt;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use tracing;

use rap_protocol::{
    CallbackClient, DiffContent, DisplaySegment, RapCallback, RapInvocation, RapToolResult,
    RapToolResultContent, ThreadId, ToolDef, ToolsetManifest, send_subscription_event,
    send_tool_result, send_user_choice,
};

type DisplayResult = Result<(String, Option<Vec<DisplaySegment>>), SandboxError>;

/// The outcome of a tool operation dispatched by [`invoke_handler`].
///
/// A tool provides either plain `text` or structured `content` (e.g. images);
/// `display_as` is an optional set of UI-facing display segments.
#[derive(Default)]
struct ToolOutput {
    /// Model-facing plain text. Used as the tool result when `content` is
    /// `None`; ignored (superseded) when `content` is present.
    text: String,
    /// Optional display segments for human-facing UIs.
    display_as: Option<Vec<DisplaySegment>>,
    /// Optional structured content (text and images) for multimodal results.
    content: Option<Vec<RapToolResultContent>>,
}

impl ToolOutput {
    /// A plain-text result with no display or structured content.
    fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            display_as: None,
            content: None,
        }
    }
}

type ContentResult = Result<ToolOutput, SandboxError>;

use crate::error::SandboxError;
use crate::git;
use crate::jj::run_jj;
use crate::metadata::MetadataStore;
use crate::sandbox::{CloneContext, SandboxBackend};
use crate::types::{
    CloneRepoArgs, CreateFileArgs, DescribeOverallChangesArgs, EditFileArgs, ExecuteCommandArgs,
    GrepArgs, OpenSandboxDirectArgs, ReadFileArgs, RepoState, SandboxMode, SquashSandboxArgs,
};

/// Events produced by the stdout/stderr readers and process exit waiter.
enum OutputEvent {
    Stdout(String),
    Stderr(String),
    Exit(i32),
}

type PendingTasks = Arc<Mutex<Vec<JoinHandle<()>>>>;

/// In-flight cancellable commands, keyed by tool_call_id.
///
/// The sender is created in `invoke_handler` (synchronously, before the task
/// is spawned) and the receiver is passed into the command handler.  The
/// `cancel_tool_call_handler` removes the sender and sends `()` to signal
/// cancellation; the handler receives it and sends SIGTERM to the process.
type InFlightMap = Arc<Mutex<HashMap<rap_protocol::ToolCallId, tokio::sync::oneshot::Sender<()>>>>;

/// Send SIGTERM to a process group by PID.
///
/// The spawned command is expected to have set its PGID to its own PID
/// (via the `exec` sub-entrypoint of the sandbox-local binary), so
/// sending the signal to the negative PID targets the entire group.
#[cfg(unix)]
fn kill_process(pid: Option<u32>) {
    if let Some(pid) = pid {
        use nix::sys::signal::{self, Signal};
        use nix::unistd::Pid;
        let _ = signal::kill(Pid::from_raw(-(pid as i32)), Signal::SIGTERM);
        tracing::info!(pid, "sent SIGTERM to process group");
    }
}

struct AppState<B: SandboxBackend, M: MetadataStore, C: CallbackClient> {
    backend: B,
    metadata: M,
    callback_client: C,
    pending_tasks: PendingTasks,
    in_flight: InFlightMap,
    /// Pending user choice responses, keyed by tool call ID.
    /// The sender delivers the user's selected index.
    pending_choices:
        Arc<Mutex<HashMap<rap_protocol::ToolCallId, tokio::sync::oneshot::Sender<usize>>>>,
    /// Server base URL, set from the first request's Host header.
    server_base_url: std::sync::OnceLock<String>,
    /// Whether this server advertises migration support.
    needs_migration: bool,
    /// Optional repo root for migration import. When set, the import handler
    /// uses this path instead of `std::env::current_dir()`.
    repo_root: Option<PathBuf>,
    /// Reusable HTTP client for outbound requests (e.g. migration).
    http_client: reqwest::Client,
}

/// Shared handle to pending background tasks and in-flight commands.
#[derive(Clone)]
pub struct TaskTracker {
    pending_tasks: PendingTasks,
    in_flight: InFlightMap,
}

impl TaskTracker {
    /// Cancel all in-flight commands by sending the cancel signal,
    /// which triggers SIGTERM to child processes.
    pub async fn cancel_all_in_flight(&self) {
        let senders: Vec<_> = {
            let mut map = self.in_flight.lock().await;
            map.drain().map(|(_, tx)| tx).collect()
        };
        for tx in senders {
            let _ = tx.send(());
        }
    }

    pub async fn drain(&self) {
        let tasks: Vec<JoinHandle<()>> = {
            let mut pending = self.pending_tasks.lock().await;
            std::mem::take(&mut *pending)
        };
        for handle in tasks {
            if let Err(e) = handle.await {
                tracing::error!("background task panicked: {e}");
            }
        }
    }
}

/// Build the axum Router for the sandbox RAP server.
pub fn build_router<B, M, C>(
    backend: B,
    metadata: M,
    callback_client: C,
    needs_migration: bool,
    repo_root: Option<PathBuf>,
) -> (Router, TaskTracker)
where
    B: SandboxBackend + 'static,
    M: MetadataStore + 'static,
    C: CallbackClient + 'static,
{
    let pending_tasks: PendingTasks = Arc::new(Mutex::new(Vec::new()));
    let in_flight: InFlightMap = Arc::new(Mutex::new(HashMap::new()));

    let tracker = TaskTracker {
        pending_tasks,
        in_flight: in_flight.clone(),
    };

    let state = Arc::new(AppState {
        backend,
        metadata,
        callback_client,
        pending_tasks: tracker.pending_tasks.clone(),
        in_flight,
        pending_choices: Arc::new(Mutex::new(HashMap::new())),
        server_base_url: std::sync::OnceLock::new(),
        needs_migration,
        repo_root,
        http_client: reqwest::Client::new(),
    });

    let router = Router::new()
        .route("/.well-known/rap-toolset", get(toolset_handler::<B, M, C>))
        .route("/invoke", post(invoke_handler::<B, M, C>))
        .route("/close_thread", post(close_thread_handler::<B, M, C>))
        .route(
            "/cancel_tool_call",
            post(cancel_tool_call_handler::<B, M, C>),
        )
        .route(
            "/user_choice_response",
            post(user_choice_response_handler::<B, M, C>),
        )
        .route("/migrate", post(migrate_handler::<B, M, C>))
        .route(
            "/migrate/import",
            post(migrate_import_handler::<B, M, C>).layer(DefaultBodyLimit::disable()),
        )
        .with_state(state);

    (router, tracker)
}

async fn toolset_handler<
    B: SandboxBackend + 'static,
    M: MetadataStore + 'static,
    C: CallbackClient + 'static,
>(
    headers: HeaderMap,
    State(state): State<Arc<AppState<B, M, C>>>,
) -> Json<ToolsetManifest> {
    let host = headers
        .get("host")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("localhost");
    let scheme = if host.starts_with("localhost") || host.starts_with("127.0.0.1") {
        "http"
    } else {
        "https"
    };
    let base_url = format!("{scheme}://{host}");
    let _ = state.server_base_url.set(base_url);
    let endpoint = format!("{scheme}://{host}/invoke");
    Json(build_manifest(&endpoint, state.needs_migration))
}

async fn invoke_handler<
    B: SandboxBackend + 'static,
    M: MetadataStore + 'static,
    C: CallbackClient + 'static,
>(
    State(state): State<Arc<AppState<B, M, C>>>,
    Json(invocation): Json<RapInvocation>,
) -> StatusCode {
    // For execute_command, register the cancellation channel synchronously
    // (before spawning the task) so that cancel_tool_call always finds an
    // entry — even if the cancel arrives before the command starts.
    if invocation.operation == "execute_command" {
        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
        state
            .in_flight
            .lock()
            .await
            .insert(invocation.id.clone(), cancel_tx);

        let state_clone = state.clone();
        let handle = tokio::spawn(async move {
            handle_execute_command_streaming(&state_clone, &invocation, cancel_rx).await;
        });
        state.pending_tasks.lock().await.push(handle);
        return StatusCode::OK;
    }

    let state_clone = state.clone();
    let handle = tokio::spawn(async move {
        let result = match invocation.operation.as_str() {
            "clone_repo" => handle_clone_repo(&state_clone, &invocation)
                .await
                .map(ToolOutput::text),
            "open_sandbox_direct" => handle_open_sandbox_direct(&state_clone, &invocation)
                .await
                .map(ToolOutput::text),
            "read_file" => handle_read_file(&state_clone, &invocation).await,
            "edit_file" => with_content(handle_edit_file(&state_clone, &invocation).await),
            "create_file" => with_content(handle_create_file(&state_clone, &invocation).await),
            "grep" => with_content(handle_grep(&state_clone, &invocation).await),
            "describe_overall_changes" => {
                with_content(handle_describe_overall_changes(&state_clone, &invocation).await)
            }
            "squash_sandbox" => {
                with_content(handle_squash_sandbox(&state_clone, &invocation).await)
            }
            _ => Err(SandboxError::Other(format!(
                "unknown operation: {}",
                invocation.operation
            ))),
        };

        let ToolOutput {
            text,
            display_as,
            content,
        } = result.unwrap_or_else(|e| ToolOutput::text(format!("Error: {e}")));

        // A tool result carries either `text` or `content`; when structured
        // content is present it supersedes the plain text.
        let text = content.is_none().then_some(text);

        let tool_result = RapCallback::ToolResult(RapToolResult {
            group_id: invocation.group_id.clone(),
            id: invocation.id.clone(),
            call_id: invocation.call_id.clone(),
            text,
            content,
            display_as,
            subscription: None,
        });

        let body =
            serde_json::to_string(&tool_result).expect("bug: failed to serialize tool result");
        if let Err(e) = state_clone
            .callback_client
            .post_json(&invocation.callback_url, &body)
            .await
        {
            tracing::error!("failed to send tool result to callback: {e}");
        }
    });

    state.pending_tasks.lock().await.push(handle);

    StatusCode::OK
}

/// Lift a [`DisplayResult`] into a [`ContentResult`] with no structured content.
fn with_content(result: DisplayResult) -> ContentResult {
    result.map(|(text, display_as)| ToolOutput {
        text,
        display_as,
        content: None,
    })
}

/// Request payload for the `/close_thread` RAP protocol endpoint.
#[derive(Debug, Deserialize)]
struct CloseThreadRequest {
    thread_id: ThreadId,
}

/// Best-effort notification endpoint for thread closure.
///
/// When the leader closes a thread it POSTs `{"thread_id": "..."}` to every
/// tool server. The server uses this to clean up thread-specific resources
/// (e.g. cached sandboxes). The response is always 200 OK — the leader does
/// not retry on failure, and tool servers are free to ignore this entirely.
async fn close_thread_handler<
    B: SandboxBackend + 'static,
    M: MetadataStore + 'static,
    C: CallbackClient + 'static,
>(
    State(state): State<Arc<AppState<B, M, C>>>,
    Json(request): Json<CloseThreadRequest>,
) -> StatusCode {
    let thread_id = request.thread_id;
    tracing::info!(thread_id = %thread_id, "received close_thread notification");

    let state_clone = state.clone();
    let handle = tokio::spawn(async move {
        if let Err(e) = state_clone
            .backend
            .cleanup_sandbox_permanently(&thread_id)
            .await
        {
            tracing::warn!(
                thread_id = %thread_id,
                "failed to permanently clean up sandbox: {e}"
            );
        }
    });

    state.pending_tasks.lock().await.push(handle);

    StatusCode::OK
}

/// Request payload for the `/cancel_tool_call` RAP protocol endpoint.
#[derive(Debug, Deserialize)]
struct CancelToolCallRequest {
    tool_call_id: String,
    thread_id: ThreadId,
}

/// Best-effort notification endpoint for tool call cancellation.
///
/// When the runtime interrupts a tool call (e.g. because of a new user
/// message), it POSTs `{"thread_id":"…","tool_call_id":"…"}` to every
/// tool server. The server uses this to abort in-flight operations — for
/// example, killing a long-running `execute_command` process. The
/// response is always 200 OK regardless of whether anything was actually
/// cancelled.
async fn cancel_tool_call_handler<
    B: SandboxBackend + 'static,
    M: MetadataStore + 'static,
    C: CallbackClient + 'static,
>(
    State(state): State<Arc<AppState<B, M, C>>>,
    Json(request): Json<CancelToolCallRequest>,
) -> StatusCode {
    tracing::info!(
        tool_call_id = %request.tool_call_id,
        thread_id = %request.thread_id,
        "received cancel_tool_call notification"
    );

    let sender = state
        .in_flight
        .lock()
        .await
        .remove(rap_protocol::ToolCallId::from_ref(&request.tool_call_id));

    if let Some(sender) = sender {
        // Signal the command handler to SIGTERM the process and clean up.
        let _ = sender.send(());
        tracing::info!(
            tool_call_id = %request.tool_call_id,
            "sent cancel signal to command handler"
        );
    } else {
        tracing::info!(
            tool_call_id = %request.tool_call_id,
            "no in-flight command found for tool call (may have already completed)"
        );
    }

    StatusCode::OK
}

/// Request payload for the `/user_choice_response` endpoint.
#[derive(Debug, Deserialize)]
struct UserChoiceResponse {
    id: String,
    selected: usize,
}

/// Endpoint that receives the user's choice selection from the runtime.
async fn user_choice_response_handler<
    B: SandboxBackend + 'static,
    M: MetadataStore + 'static,
    C: CallbackClient + 'static,
>(
    State(state): State<Arc<AppState<B, M, C>>>,
    Json(response): Json<UserChoiceResponse>,
) -> StatusCode {
    tracing::info!(
        id = %response.id,
        selected = response.selected,
        "received user_choice_response"
    );

    let sender = state
        .pending_choices
        .lock()
        .await
        .remove(rap_protocol::ToolCallId::from_ref(&response.id));

    if let Some(sender) = sender {
        let _ = sender.send(response.selected);
    }

    StatusCode::OK
}

/// Build the full thread chain: ancestors (if any) + current group_id.
fn thread_chain(invocation: &RapInvocation) -> Vec<ThreadId> {
    let mut chain: Vec<ThreadId> = invocation
        .thread_ancestors
        .as_deref()
        .unwrap_or_default()
        .to_vec();
    chain.push(invocation.group_id.clone());
    chain
}

/// Check if write-orig is granted on any thread in the chain.
async fn is_write_orig_granted<M: MetadataStore>(metadata: &M, chain: &[ThreadId]) -> bool {
    for id in chain {
        if let Ok(Some(s)) = metadata.get(id).await
            && s.write_orig_granted
        {
            return true;
        }
    }
    false
}

/// Return the set of paths already granted across the thread chain.
async fn granted_write_paths<M: MetadataStore>(
    metadata: &M,
    chain: &[ThreadId],
) -> HashSet<String> {
    let mut granted = HashSet::new();
    for id in chain {
        if let Ok(Some(s)) = metadata.get(id).await {
            granted.extend(s.write_path_grants.iter().cloned());
        }
    }
    granted
}

/// Build per-thread-level "Yes" choices from root to current thread.
/// Returns `(choices, thread_ids)` where `choices[i]` is the label and
/// `thread_ids[i]` is the group_id to persist the grant on.
fn build_grant_choices(chain: &[ThreadId]) -> (Vec<String>, Vec<ThreadId>) {
    let mut choices = Vec::new();
    let mut ids = Vec::new();
    for id in chain {
        choices.push(format!("Yes ({id} and all children)"));
        ids.push(id.clone());
    }
    (choices, ids)
}

async fn handle_clone_repo<B: SandboxBackend, M: MetadataStore, C: CallbackClient>(
    state: &AppState<B, M, C>,
    invocation: &RapInvocation,
) -> Result<String, SandboxError> {
    let args: CloneRepoArgs = serde_json::from_value(invocation.arguments.clone())
        .map_err(|e| SandboxError::Other(format!("invalid arguments: {e}")))?;

    // Reject re-initialization unless upgrading from Direct mode.
    if let Some(existing) = state.metadata.get(&invocation.group_id).await?
        && !matches!(existing.mode, SandboxMode::Direct)
    {
        return Err(SandboxError::Other(
            "A repository has already been initialized for this thread. \
             Re-initializing with a different repository is not supported."
                .to_owned(),
        ));
    }

    let bookmark = format!("sandbox-{}", invocation.group_id);

    // The backend sets up the repository (resolving the root locally, or
    // mirroring a remote URL), then consults its mode providers in order.
    // The built-in jj and git providers are registered last, with git acting
    // as the fallback for any repository not claimed earlier.
    let base_bookmark = args
        .base_thread_id
        .as_ref()
        .map(|id| format!("sandbox-{id}"));
    let ctx = CloneContext {
        group_id: &invocation.group_id,
        requested_path: &args.repo,
        bookmark: &bookmark,
        base_bookmark: base_bookmark.as_deref(),
    };
    let Some(init) = state.backend.detect_mode(&ctx).await? else {
        return Err(SandboxError::Other(
            "No sandbox mode provider claimed this repository.".to_owned(),
        ));
    };

    // The provider resolved the repo root itself; it is authoritative.
    let remote_uri = init.repo_root.to_string_lossy().into_owned();
    let repo_state = RepoState {
        group_id: invocation.group_id.clone(),
        remote_uri: remote_uri.clone(),
        bookmark: bookmark.clone(),
        mode: init.mode,
        sandbox_path: None,
        write_orig_granted: false,
        write_path_grants: Default::default(),
        root_thread_id: Some(
            invocation
                .thread_ancestors
                .as_ref()
                .and_then(|a| a.first().cloned())
                .unwrap_or_else(|| invocation.group_id.clone()),
        ),
    };
    state.metadata.put(&repo_state).await?;
    if init.precreate {
        state.backend.create_sandbox(&repo_state).await?;
    }
    tracing::info!(group_id = %invocation.group_id, remote = %remote_uri, "repo cloned");

    // If the requested path was nested inside the repository (rather than
    // being the repo root itself), note the detected root in the response.
    let mut msg = init.message;
    if let Some(note) = repo_root_note(&args.repo, &init.repo_root) {
        msg.push_str(&note);
    }
    Ok(msg)
}

/// If `requested` is a local path nested inside the resolved repository
/// `root`, return a note for the tool response pointing at the root.
/// Returns `None` when the requested path is the root itself, or when it
/// is not a resolvable local path (e.g. a git remote URI).
fn repo_root_note(requested: &str, root: &Path) -> Option<String> {
    let requested_abs = Path::new(requested).canonicalize().ok()?;
    if requested_abs != root && requested_abs.starts_with(root) {
        Some(format!(
            " Note: the requested path `{requested}` is inside a repository rooted at `{}`; \
             the sandbox operates on the whole repository, and file paths are relative to \
             that root.",
            root.display()
        ))
    } else {
        None
    }
}

async fn handle_open_sandbox_direct<B: SandboxBackend, M: MetadataStore, C: CallbackClient>(
    state: &AppState<B, M, C>,
    invocation: &RapInvocation,
) -> Result<String, SandboxError> {
    let args: OpenSandboxDirectArgs = serde_json::from_value(invocation.arguments.clone())
        .map_err(|e| SandboxError::Other(format!("invalid arguments: {e}")))?;

    let remote_uri = state.backend.init_direct(&args.repo).await?;

    let repo_state = RepoState {
        group_id: invocation.group_id.clone(),
        remote_uri: remote_uri.clone(),
        bookmark: format!("sandbox-{}", invocation.group_id),
        mode: SandboxMode::Direct,
        sandbox_path: None,
        write_orig_granted: false,
        write_path_grants: Default::default(),
        root_thread_id: Some(
            invocation
                .thread_ancestors
                .as_ref()
                .and_then(|a| a.first().cloned())
                .unwrap_or_else(|| invocation.group_id.clone()),
        ),
    };

    state.metadata.put(&repo_state).await?;

    tracing::info!(group_id = %invocation.group_id, remote = %remote_uri, "opened direct sandbox");
    let mut msg = "Repository initialized (Direct mode — file edits require approval, commands run without file write access unless write-orig is granted).".to_owned();
    // `args.repo` is the path as requested by the caller, while `remote_uri`
    // is the backend-resolved repository root (canonicalized, walked up to
    // the nearest `.jj`/`.git`). For a directory with no VCS at all, the
    // backend falls back to the requested path itself, so Direct mode still
    // works on non-VCS directories and no note is emitted.
    if let Some(note) = repo_root_note(&args.repo, Path::new(&remote_uri)) {
        msg.push_str(&note);
    }
    Ok(msg)
}

use crate::{DEFAULT_SANDBOX_EMAIL, DEFAULT_SANDBOX_NAME};

/// Append a `Co-authored-by` trailer for the default sandbox identity.
fn append_co_author_trailer(description: &str) -> String {
    format!("{description}\n\nCo-authored-by: {DEFAULT_SANDBOX_NAME} <{DEFAULT_SANDBOX_EMAIL}>")
}

/// Run an action inside a sandbox: create → action → push → cleanup.
///
/// The closure receives the sandbox directory path and returns `(text, extra)`,
/// where `text` is the full result sent to the model and `extra` carries any
/// additional payload (typically the optional `display_as` segments, but
/// handlers with structured content use a wider tuple).
async fn with_sandbox<B, M, C, F, Fut, T>(
    state: &AppState<B, M, C>,
    invocation: &RapInvocation,
    description: Option<&str>,
    action: F,
    modifies: bool,
) -> Result<(String, T), SandboxError>
where
    B: SandboxBackend,
    M: MetadataStore,
    C: CallbackClient,
    F: FnOnce(PathBuf) -> Fut,
    Fut: Future<Output = Result<(String, T), SandboxError>>,
{
    let group_id = &invocation.group_id;
    let repo_state = state
        .metadata
        .get(group_id)
        .await?
        .ok_or_else(|| SandboxError::RepoNotFound(group_id.to_owned()))?;

    let sandbox_dir = state.backend.create_sandbox(&repo_state).await?;

    let description_with_trailer = description.map(append_co_author_trailer);
    let description_ref = description_with_trailer.as_deref();

    if let Some(description) = description_ref {
        state
            .backend
            .describe_sandbox(&sandbox_dir, &repo_state, description)
            .await?;
    }

    let result = action(sandbox_dir.clone()).await;

    // Detect external changes (e.g. bookmark moves) before push overwrites them.
    let push_warning = if modifies && result.is_ok() {
        state
            .backend
            .detect_external_change(&sandbox_dir, &repo_state)
            .await
    } else {
        None
    };

    if modifies {
        state
            .backend
            .push_sandbox(&sandbox_dir, group_id, description_ref)
            .await?;
    }

    if modifies {
        push_diff_view(state, invocation, &sandbox_dir).await;
    }

    if let Err(e) = state.backend.cleanup_sandbox(&sandbox_dir).await {
        tracing::warn!("failed to cleanup sandbox: {e}");
    }

    tracing::info!(group_id = %group_id, "sandbox operation complete");

    // Prepend push warning to the result text if present.
    match (push_warning, result) {
        (Some(warning), Ok((text, display))) => Ok((format!("{warning}\n{text}"), display)),
        (_, result) => result,
    }
}

// ── Streaming execute_command handler ──

/// Check if a command tries to `cd` into the original repo directory.
///
/// The agent sometimes emits commands like
///   `cd /Users/foo/my-repo && cargo build`
/// which escapes the sandbox and can hang on file locks. This function
/// detects such patterns and returns a user-friendly error message.
fn detect_cd_to_original_repo(command: &str, remote_uri: &str) -> Option<String> {
    // Only relevant for local paths (remote URIs like s3:// won't match).
    if !remote_uri.starts_with('/') {
        return None;
    }

    let trimmed = command.trim();

    // Must start with `cd `.
    if !trimmed.starts_with("cd ") {
        return None;
    }

    let after_cd = trimmed[3..].trim_start();

    // Strip optional quotes around the path.
    let (path_str, _rest) = if let Some(stripped) = after_cd.strip_prefix('"') {
        let end = stripped.find('"')?;
        (&stripped[..end], &after_cd[2 + end..])
    } else if let Some(stripped) = after_cd.strip_prefix('\'') {
        let end = stripped.find('\'')?;
        (&stripped[..end], &after_cd[2 + end..])
    } else {
        // Unquoted: take until whitespace, `&&`, or `;`.
        let end = after_cd
            .find(|c: char| c.is_whitespace() || c == '&' || c == ';')
            .unwrap_or(after_cd.len());
        (&after_cd[..end], &after_cd[end..])
    };

    let path_normalized = path_str.trim_end_matches('/');
    let uri_normalized = remote_uri.trim_end_matches('/');

    // Exact match or the cd target is a subdirectory of the original repo.
    if path_normalized == uri_normalized
        || path_normalized.starts_with(&format!("{uri_normalized}/"))
    {
        Some(format!(
            "Error: Do not `cd` to the absolute path `{path_str}`. \
             Commands are already executed in a sandboxed copy of that repository. \
             Run your commands directly in the current working directory \
             (e.g., `cargo build` instead of `cd {remote_uri} && cargo build`). \
             If you need to enter a subdirectory, use a relative path \
             (e.g., `cd src && ...`)."
        ))
    } else {
        None
    }
}

/// Format command output in the same style as the original non-streaming handler.
fn format_exec_output(stdout: &str, stderr: &str, exit_code: i32) -> String {
    let mut result = String::new();
    if !stdout.is_empty() {
        result.push_str(stdout);
    }
    if !stderr.is_empty() {
        if !result.is_empty() {
            result.push('\n');
        }
        result.push_str("[stderr]\n");
        result.push_str(stderr);
    }
    if result.is_empty() {
        result = format!("Command completed with exit code {exit_code}");
    } else {
        result.push_str(&format!("\n[exit code: {exit_code}]"));
    }
    result
}

/// Top-level streaming handler for execute_command. Manages its own callbacks.
async fn handle_execute_command_streaming<
    B: SandboxBackend + 'static,
    M: MetadataStore,
    C: CallbackClient,
>(
    state: &Arc<AppState<B, M, C>>,
    invocation: &RapInvocation,
    cancel_rx: tokio::sync::oneshot::Receiver<()>,
) {
    if let Err(e) = handle_execute_command_streaming_inner(state, invocation, cancel_rx).await {
        send_tool_result(
            &state.callback_client,
            invocation,
            &format!("Error: {e}"),
            None,
            false,
        )
        .await;
    }
}

/// Inner implementation: creates sandbox, spawns process, streams output.
///
/// Cancellation is handled via `cancel_rx`: when the oneshot fires the handler
/// sends SIGTERM to the child process and returns a cancellation result.
/// Because the oneshot sender is registered in `invoke_handler` *before* the
/// task is spawned, there is no window where a cancel can be lost.
async fn handle_execute_command_streaming_inner<
    B: SandboxBackend + 'static,
    M: MetadataStore,
    C: CallbackClient,
>(
    state: &Arc<AppState<B, M, C>>,
    invocation: &RapInvocation,
    mut cancel_rx: tokio::sync::oneshot::Receiver<()>,
) -> Result<(), SandboxError> {
    let args: ExecuteCommandArgs = serde_json::from_value(invocation.arguments.clone())
        .map_err(|e| SandboxError::Other(format!("invalid arguments: {e}")))?;

    let repo_state = state
        .metadata
        .get(&invocation.group_id)
        .await?
        .ok_or_else(|| SandboxError::RepoNotFound(invocation.group_id.clone()))?;

    let chain = thread_chain(invocation);

    // Check if write-orig permission is requested
    let needs_write_orig = args
        .additional_permissions
        .as_ref()
        .is_some_and(|p| p.iter().any(|s| s == "write-orig"));

    // Collect write:/path permissions
    let write_paths: Vec<String> = args
        .additional_permissions
        .as_ref()
        .map(|perms| {
            perms
                .iter()
                .filter_map(|s| s.strip_prefix("write:").map(|p| p.to_owned()))
                .collect()
        })
        .unwrap_or_default();

    // Check grants across the full ancestor chain
    let needs_write_orig_approval =
        needs_write_orig && !is_write_orig_granted(&state.metadata, &chain).await;
    let already_granted_paths = granted_write_paths(&state.metadata, &chain).await;
    let unapproved_paths: Vec<String> = write_paths
        .iter()
        .filter(|p| !already_granted_paths.contains(*p))
        .cloned()
        .collect();

    if needs_write_orig_approval || !unapproved_paths.is_empty() {
        // Build a single batch prompt for all unapproved permissions
        let mut prompt_parts = Vec::new();
        if needs_write_orig_approval {
            prompt_parts.push("the original repository directory".to_owned());
        }
        for p in &unapproved_paths {
            prompt_parts.push(p.to_string());
        }
        let prompt = format!("Allow writing to {}?", prompt_parts.join(", "));

        // Build per-thread-level choices
        let (mut choices, grant_ids) = build_grant_choices(&chain);
        let yes_once_idx = choices.len();
        let no_idx = yes_once_idx + 1;
        choices.push("Yes once".to_owned());
        choices.push("No".to_owned());

        let base_url = state
            .server_base_url
            .get()
            .cloned()
            .unwrap_or_else(|| "http://localhost".to_owned());
        let response_url = format!("{base_url}/user_choice_response");

        let (choice_tx, choice_rx) = tokio::sync::oneshot::channel();
        state
            .pending_choices
            .lock()
            .await
            .insert(invocation.id.clone(), choice_tx);

        send_user_choice(
            &state.callback_client,
            invocation,
            &prompt,
            choices,
            no_idx,
            &response_url,
        )
        .await;

        let selected = choice_rx.await.unwrap_or(no_idx);

        if selected < grant_ids.len() {
            // Persist grant on the chosen thread
            let target_id = &grant_ids[selected];
            let mut target = state
                .metadata
                .get(target_id)
                .await?
                .unwrap_or_else(|| repo_state.clone());
            if needs_write_orig_approval {
                target.write_orig_granted = true;
            }
            for p in &unapproved_paths {
                target.write_path_grants.insert(p.clone());
            }
            if let Err(e) = state.metadata.put(&target).await {
                tracing::warn!("failed to persist grants: {e}");
            }
        } else if selected == yes_once_idx {
            // Yes once — no persistence
        } else {
            state.in_flight.lock().await.remove(&invocation.id);
            send_tool_result(
                &state.callback_client,
                invocation,
                "Error: write permission denied by user.",
                None,
                false,
            )
            .await;
            return Ok(());
        }
    }

    // Reject commands that `cd` to the original repo directory — this escapes
    // the sandbox and can hang on file locks (e.g. cargo build competing for
    // the same target directory).
    if !needs_write_orig
        && write_paths.is_empty()
        && let Some(error_msg) = detect_cd_to_original_repo(&args.command, &repo_state.remote_uri)
    {
        state.in_flight.lock().await.remove(&invocation.id);
        send_tool_result(&state.callback_client, invocation, &error_msg, None, false).await;
        return Ok(());
    }

    let sandbox_dir = state.backend.create_sandbox(&repo_state).await?;

    // Check for early cancellation before spawning the process.
    if cancel_rx.try_recv().is_ok() {
        let _ = state
            .backend
            .push_sandbox(&sandbox_dir, &invocation.group_id, None)
            .await;
        if let Err(e) = state.backend.cleanup_sandbox(&sandbox_dir).await {
            tracing::warn!("failed to cleanup sandbox: {e}");
        }
        send_tool_result(
            &state.callback_client,
            invocation,
            "Command cancelled.",
            None,
            false,
        )
        .await;
        return Ok(());
    }

    // Spawn the process
    let is_direct = matches!(repo_state.mode, SandboxMode::Direct);
    let orig_path = PathBuf::from(&repo_state.remote_uri);
    let write_path_bufs: Vec<PathBuf> = write_paths.iter().map(PathBuf::from).collect();
    let mut extra_writable: Vec<&Path> = if needs_write_orig {
        vec![orig_path.as_path()]
    } else {
        vec![]
    };
    for p in &write_path_bufs {
        extra_writable.push(p.as_path());
    }
    let mut spawned = match state
        .backend
        .spawn_command(
            &sandbox_dir,
            &["bash", "-c", &args.command],
            &extra_writable,
            !is_direct,
        )
        .await
    {
        Ok(s) => s,
        Err(e) => {
            state.in_flight.lock().await.remove(&invocation.id);
            let _ = state
                .backend
                .push_sandbox(&sandbox_dir, &invocation.group_id, None)
                .await;
            if let Err(ce) = state.backend.cleanup_sandbox(&sandbox_dir).await {
                tracing::warn!("failed to cleanup sandbox: {ce}");
            }
            return Err(e);
        }
    };

    let child_pid = spawned.child.id();

    let stdout = spawned
        .child
        .stdout
        .take()
        .ok_or_else(|| SandboxError::Other("failed to capture stdout".to_owned()))?;
    let stderr = spawned
        .child
        .stderr
        .take()
        .ok_or_else(|| SandboxError::Other("failed to capture stderr".to_owned()))?;

    // Channel for output events from reader tasks
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<OutputEvent>();

    // Spawn stdout reader
    let tx_out = tx.clone();
    let out_handle = tokio::spawn(async move {
        let mut stdout = stdout;
        let mut buf = vec![0u8; 8192];
        loop {
            match stdout.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let _ = tx_out.send(OutputEvent::Stdout(
                        String::from_utf8_lossy(&buf[..n]).to_string(),
                    ));
                }
            }
        }
    });

    // Spawn stderr reader
    let tx_err = tx.clone();
    let err_handle = tokio::spawn(async move {
        let mut stderr = stderr;
        let mut buf = vec![0u8; 8192];
        loop {
            match stderr.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    let _ = tx_err.send(OutputEvent::Stderr(
                        String::from_utf8_lossy(&buf[..n]).to_string(),
                    ));
                }
            }
        }
    });

    // Spawn exit waiter — waits for process exit AND for readers to finish,
    // so by the time we receive Exit all stdout/stderr data is already in the channel.
    tokio::spawn(async move {
        let status = spawned.child.wait().await;
        let code = status.map(|s| s.code().unwrap_or(-1)).unwrap_or(-1);
        let _ = out_handle.await;
        let _ = err_handle.await;
        let _ = tx.send(OutputEvent::Exit(code));
    });

    // ── Phase 1: Wait up to 5 seconds for process completion ──
    let mut stdout_buf = String::new();
    let mut stderr_buf = String::new();
    let mut exit_code: Option<i32> = None;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);

    loop {
        tokio::select! {
            biased;
            _ = &mut cancel_rx => {
                tracing::info!(tool_call_id = %invocation.id, "command cancelled during phase 1");
                #[cfg(unix)]
                kill_process(child_pid);
                  // let text = format_cancel_output(&stdout_buf, &stderr_buf);
                  let _ = state.backend.push_sandbox(&sandbox_dir, &invocation.group_id, None).await;
                // TODO: determine if sending this would be in-spec
                // send_subscription_event(&state.callback_client, invocation, &text, true).await;
                if let Err(e) = state.backend.cleanup_sandbox(&sandbox_dir).await {
                    tracing::warn!("failed to cleanup sandbox: {e}");
                }
                return Ok(());
            }
            _ = tokio::time::sleep_until(deadline) => {
                break;
            }
            event = rx.recv() => {
                match event {
                    Some(OutputEvent::Stdout(s)) => stdout_buf.push_str(&s),
                    Some(OutputEvent::Stderr(s)) => stderr_buf.push_str(&s),
                    Some(OutputEvent::Exit(code)) => {
                        exit_code = Some(code);
                        break;
                    }
                    None => break,
                }
            }
        }
    }

    if let Some(code) = exit_code {
        // Process finished within 5 seconds — return a normal tool_result.
        state.in_flight.lock().await.remove(&invocation.id);
        let text = format_exec_output(&stdout_buf, &stderr_buf, code);
        let _ = state
            .backend
            .push_sandbox(&sandbox_dir, &invocation.group_id, None)
            .await;
        send_tool_result(&state.callback_client, invocation, &text, None, false).await;
        push_diff_view(state, invocation, &sandbox_dir).await;
        if let Err(e) = state.backend.cleanup_sandbox(&sandbox_dir).await {
            tracing::warn!("failed to cleanup sandbox: {e}");
        }
        return Ok(());
    }

    // ── Phase 2: Process still running — send initial result, start streaming ──
    let mut initial_text = format!(
        "Command is still running. Output will be streamed via subscription events. Subscription ID: {}",
        invocation.id
    );
    if !stdout_buf.is_empty() || !stderr_buf.is_empty() {
        initial_text.push_str("\nOutput so far:\n");
        initial_text.push_str(&stdout_buf);
        if !stderr_buf.is_empty() {
            if !stdout_buf.is_empty() {
                initial_text.push('\n');
            }
            initial_text.push_str("[stderr]\n");
            initial_text.push_str(&stderr_buf);
        }
    }
    send_tool_result(
        &state.callback_client,
        invocation,
        &initial_text,
        None,
        true,
    )
    .await;

    // ── Fixed-interval subscription event loop ──
    let mut accumulated = String::new();
    let mut interval = tokio::time::interval(std::time::Duration::from_secs(10));
    interval.tick().await; // consume first immediate tick

    loop {
        tokio::select! {
            biased;
            _ = &mut cancel_rx => {
                tracing::info!(tool_call_id = %invocation.id, "command cancelled during streaming");
                #[cfg(unix)]
                kill_process(child_pid);

                if !accumulated.is_empty() {
                    accumulated.push_str("\n[cancelled]");
                } else {
                  accumulated.push_str("[cancelled]");
                  }

                  let _ = state.backend.push_sandbox(
                    &sandbox_dir,
                    &invocation.group_id,
                    None,
                )
                .await;
                push_diff_view(state, invocation, &sandbox_dir).await;
                send_subscription_event(
                    &state.callback_client,
                    &invocation.callback_url,
                    invocation.group_id.clone(),
                    invocation.id.clone(),
                    &accumulated,
                    true,
                    true,
                )
                .await;
                if let Err(e) = state.backend.cleanup_sandbox(&sandbox_dir).await {
                    tracing::warn!("failed to cleanup sandbox: {e}");
                }
                return Ok(());
            }
            _ = interval.tick() => {
                if !accumulated.is_empty() {
                    send_subscription_event(
                        &state.callback_client,
                        &invocation.callback_url,
                    invocation.group_id.clone(),
                    invocation.id.clone(),
                        &accumulated,
                        true,
                        false,
                    )
                    .await;
                    accumulated.clear();
                }
            }
            event = rx.recv() => {
                match event {
                    Some(OutputEvent::Stdout(s) | OutputEvent::Stderr(s)) => {
                        accumulated.push_str(&s);
                    }
                    Some(OutputEvent::Exit(code)) => {
                        state.in_flight.lock().await.remove(&invocation.id);

                        if accumulated.is_empty() {
                            accumulated.push_str(&format!("[exit code: {code}]"));
                        } else {
                          accumulated.push_str(&format!("\n[exit code: {code}]"));
                          }

                          let _ = state.backend.push_sandbox(
                            &sandbox_dir,
                            &invocation.group_id,
                            None,
                        )
                        .await;
                        push_diff_view(state, invocation, &sandbox_dir).await;
                        send_subscription_event(
                            &state.callback_client,
                            &invocation.callback_url,
                            invocation.group_id.clone(),
                            invocation.id.clone(),
                            &accumulated,
                            true,
                            true,
                        )
                        .await;
                        if let Err(e) = state.backend.cleanup_sandbox(&sandbox_dir).await {
                            tracing::warn!("failed to cleanup sandbox: {e}");
                        }
                        return Ok(());
                    }
                    None => {
                        state.in_flight.lock().await.remove(&invocation.id);

                        let _ = state.backend.push_sandbox(
                            &sandbox_dir,
                            &invocation.group_id,
                            None,
                        )
                        .await;
                        push_diff_view(state, invocation, &sandbox_dir).await;
                        if !accumulated.is_empty() {
                            send_subscription_event(
                                &state.callback_client,
                                &invocation.callback_url,
                    invocation.group_id.clone(),
                    invocation.id.clone(),
                                &accumulated,
                                true,
                                true,
                            )
                            .await;
                        }
                        if let Err(e) = state.backend.cleanup_sandbox(&sandbox_dir).await {
                            tracing::warn!("failed to cleanup sandbox: {e}");
                        }
                        return Ok(());
                    }
                }
            }
        }
    }
}

/// Detect an image's MIME type from its leading magic bytes. Only formats
/// commonly accepted by multimodal models are recognized. Content-based
/// detection (rather than by file extension) means a mislabeled or
/// extension-less file is still classified correctly.
fn detect_image_media_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && bytes[0..4] == *b"RIFF" && bytes[8..12] == *b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

async fn handle_read_file<B: SandboxBackend, M: MetadataStore, C: CallbackClient>(
    state: &AppState<B, M, C>,
    invocation: &RapInvocation,
) -> ContentResult {
    let args: ReadFileArgs = serde_json::from_value(invocation.arguments.clone())
        .map_err(|e| SandboxError::Other(format!("invalid arguments: {e}")))?;

    let (text, (display, content)) = with_sandbox(
        state,
        invocation,
        None,
        |sandbox_dir| async move {
            let file_path = sandbox_dir.join(&args.path);
            let bytes = tokio::fs::read(&file_path)
                .await
                .map_err(SandboxError::Io)?;

            // Detect images by content (not extension) so mislabeled or
            // extension-less files are still classified correctly. Image
            // files are returned as structured content so multimodal models
            // can see them.
            if let Some(media_type) = detect_image_media_type(&bytes) {
                let encoded = base64::engine::general_purpose::STANDARD.encode(&bytes);
                let text = format!(
                    "Read image file \"{}\" ({media_type}, {} bytes). The image is attached.",
                    args.path,
                    bytes.len()
                );
                // Image segment first for clients that can render it, with a
                // text summary fallback for those that can't.
                let display = vec![
                    DisplaySegment::Image(rap_protocol::ImageContent {
                        data: encoded.clone(),
                        media_type: media_type.to_owned(),
                    }),
                    DisplaySegment::Text(format!(
                        "Read image ({media_type}, {} bytes);",
                        bytes.len()
                    )),
                ];
                let content = vec![
                    RapToolResultContent::Text { text: text.clone() },
                    RapToolResultContent::Image {
                        data: encoded,
                        media_type: media_type.to_owned(),
                    },
                ];
                return Ok((text, (Some(display), Some(content))));
            }

            let content = String::from_utf8(bytes)
                .map_err(|e| SandboxError::Other(format!("file is not valid UTF-8: {e}")))?;

            let lines: Vec<&str> = content.lines().collect();
            let total_lines = lines.len();

            let start = args.start_line.unwrap_or(1).max(1);
            let end = args.end_line.unwrap_or(total_lines).min(total_lines);

            if start > total_lines {
                let msg = format!("File has {total_lines} lines, but start_line is {start}");
                return Ok((msg.clone(), (Some(vec![DisplaySegment::Text(msg)]), None)));
            }

            let selected: Vec<String> = lines[start - 1..end]
                .iter()
                .enumerate()
                .map(|(i, line)| format!("{:>4}  {}", start + i, line))
                .collect();

            let read_count = end - start + 1;
            let display = vec![DisplaySegment::Text(format!("Read {} lines;", read_count))];

            let text = format!(
                "<file name=\"{}\" lines=\"{total_lines}\">\n{}\n</file>",
                args.path,
                selected.join("\n")
            );

            Ok((text, (Some(display), None)))
        },
        false,
    )
    .await?;

    Ok(ToolOutput {
        text,
        display_as: display,
        content,
    })
}

/// Request user approval for a Direct-mode file write.
/// Returns `true` if the user approved, `false` otherwise.
async fn request_direct_write_approval<B: SandboxBackend, M: MetadataStore, C: CallbackClient>(
    state: &AppState<B, M, C>,
    invocation: &RapInvocation,
    path: &str,
) -> bool {
    let chain = thread_chain(invocation);

    if is_write_orig_granted(&state.metadata, &chain).await {
        return true;
    }

    let (mut choices, grant_ids) = build_grant_choices(&chain);
    let yes_once_idx = choices.len();
    let no_idx = yes_once_idx + 1;
    choices.push("Yes once".to_owned());
    choices.push("No".to_owned());

    let base_url = state
        .server_base_url
        .get()
        .cloned()
        .unwrap_or_else(|| "http://localhost".to_owned());
    let response_url = format!("{base_url}/user_choice_response");

    let (choice_tx, choice_rx) = tokio::sync::oneshot::channel();
    state
        .pending_choices
        .lock()
        .await
        .insert(invocation.id.clone(), choice_tx);

    send_user_choice(
        &state.callback_client,
        invocation,
        &format!("Direct mode: allow writing to {path}?"),
        choices,
        no_idx,
        &response_url,
    )
    .await;

    let selected = choice_rx.await.unwrap_or(no_idx);

    if selected < grant_ids.len() {
        let target_id = &grant_ids[selected];
        if let Ok(Some(mut target)) = state.metadata.get(target_id).await {
            target.write_orig_granted = true;
            if let Err(e) = state.metadata.put(&target).await {
                tracing::warn!("failed to persist grants: {e}");
            }
        }
        true
    } else {
        selected == yes_once_idx
    }
}

/// Resolve `path` (relative to `root`, or absolute) to the location a write
/// would actually land, and verify that location is inside `root`.
///
/// Walks the components left to right, mimicking kernel path resolution:
///
/// * Whenever the prefix built so far exists on disk (checked with `lstat`,
///   so a dangling symlink counts as existing), it is `canonicalize`d. That
///   is `realpath`, which follows every symlink in every component, so no
///   manual symlink recursion is needed. A dangling symlink makes
///   `canonicalize` fail and is rejected.
/// * `..` pops the last component. On an existing prefix this is correct
///   because the prefix is canonical (symlink-free); on a not-yet-existing
///   tail it is correct because those components will be created by us as
///   real directories. Doing this lexically on the *original* path would be
///   wrong (`link/../x` with `link -> /outside/dir` resolves to
///   `/outside/x`), and walking up with `Path::parent` would be wrong too
///   (`a/../../x` with `a` missing has no meaningful "existing ancestor").
///
/// Callers must perform the write on the returned path, not the original,
/// so that what was checked is what is written. A caller creating the final
/// component should still open it with `create_new(true)`
/// (`O_CREAT|O_EXCL`), which refuses to follow a symlink in the final
/// component even if one appears between this check and the open.
///
/// Absolute paths are handled naturally: `Path::join` replaces the base, and
/// the resolved result is simply compared against `root`.
///
/// Reads are intentionally *not* subject to this check, matching
/// `execute_command`, which may read anywhere on the filesystem.
fn resolve_write_path(
    root: &Path,
    path: &str,
    display_path: &str,
) -> Result<ResolvedWritePath, SandboxError> {
    let canonical_root = root.canonicalize().map_err(SandboxError::Io)?;

    let full = canonical_root.join(path);
    let mut cur = PathBuf::new();
    for component in full.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => cur.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                cur.pop();
            }
            Component::Normal(name) => {
                cur.push(name);
                if cur.symlink_metadata().is_ok() {
                    cur = cur.canonicalize().map_err(|e| {
                        SandboxError::Other(format!(
                            "cannot write to {display_path}: failed to resolve {}: {e}",
                            cur.display()
                        ))
                    })?;
                }
            }
        }
    }

    let relative = cur
        .strip_prefix(&canonical_root)
        .map_err(|_| {
            SandboxError::Other(format!(
                "cannot write to {display_path}: it resolves to {} which is outside the sandbox ({})",
                cur.display(),
                canonical_root.display()
            ))
        })?
        .to_path_buf();

    Ok(ResolvedWritePath {
        absolute: cur,
        relative,
    })
}

/// The fully resolved location of a write, as returned by
/// [`resolve_write_path`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedWritePath {
    /// Canonical absolute path; all I/O must use this.
    absolute: PathBuf,
    /// The same location relative to the (canonical) sandbox root. Suitable
    /// for showing to the user, e.g. in the Direct-mode approval prompt, so a
    /// symlink or `..` cannot disguise where the write actually lands.
    relative: PathBuf,
}

/// In Direct mode, ask the user to approve a write to `resolved`, showing the
/// repo-relative resolved path (not the raw argument). Returns `Ok(false)` if
/// the user denied the write; outside Direct mode returns `Ok(true)` without
/// prompting.
async fn approve_direct_write<B: SandboxBackend, M: MetadataStore, C: CallbackClient>(
    state: &AppState<B, M, C>,
    invocation: &RapInvocation,
    is_direct: bool,
    resolved: &ResolvedWritePath,
) -> bool {
    if !is_direct {
        return true;
    }
    request_direct_write_approval(state, invocation, &resolved.relative.to_string_lossy()).await
}

const WRITE_DENIED: &str = "Error: file write denied by user.";

async fn handle_edit_file<B: SandboxBackend, M: MetadataStore, C: CallbackClient>(
    state: &AppState<B, M, C>,
    invocation: &RapInvocation,
) -> DisplayResult {
    let args: EditFileArgs = serde_json::from_value(invocation.arguments.clone())
        .map_err(|e| SandboxError::Other(format!("invalid arguments: {e}")))?;

    let repo_state = state.metadata.get(&invocation.group_id).await?;
    let is_direct = matches!(
        repo_state.as_ref().map(|s| &s.mode),
        Some(SandboxMode::Direct)
    );

    with_sandbox(
        state,
        invocation,
        None,
        |sandbox_dir| async move {
            // Resolve symlinks / `..` / absolute paths and reject anything that
            // lands outside the sandbox. All I/O below uses the resolved path.
            let resolved = resolve_write_path(&sandbox_dir, &args.path, &args.path)?;

            // In Direct mode, ask the user — showing the *resolved* target.
            if !approve_direct_write(state, invocation, is_direct, &resolved).await {
                return Ok((WRITE_DENIED.to_owned(), None));
            }

            let file_path = &resolved.absolute;
            let content = tokio::fs::read_to_string(file_path)
                .await
                .map_err(SandboxError::Io)?;

            let matches: Vec<_> = content.match_indices(&args.old_str).collect();

            let new_content = if matches.len() == 1 {
                content.replacen(&args.old_str, &args.new_str, 1)
            } else if matches.len() > 1 {
                return Err(SandboxError::Other(format!(
                    "old_str matches {} locations in {} — must be unique",
                    matches.len(),
                    args.path
                )));
            } else {
                // Fallback: try whitespace-insensitive line matching
                let content_lines: Vec<&str> = content.lines().collect();
                let old_lines: Vec<&str> = args.old_str.lines().collect();
                let old_trimmed: Vec<&str> = old_lines.iter().map(|l| l.trim()).collect();
                let mut ws_match: Option<usize> = None;
                let mut ambiguous = false;
                if !old_lines.is_empty() && content_lines.len() >= old_lines.len() {
                    for i in 0..=content_lines.len() - old_lines.len() {
                        if content_lines[i..i + old_lines.len()]
                            .iter()
                            .zip(&old_trimmed)
                            .all(|(a, b)| a.trim() == *b)
                        {
                            if ws_match.is_some() {
                                ambiguous = true;
                                break;
                            }
                            ws_match = Some(i);
                        }
                    }
                }
                if ambiguous {
                    return Err(SandboxError::Other(format!(
                        "old_str matches multiple locations in {} (by whitespace-insensitive match) — must be unique",
                        args.path
                    )));
                }
                if let Some(start) = ws_match {
                    let mut result_lines: Vec<&str> = content_lines[..start].to_vec();
                    let new_lines: Vec<&str> = args.new_str.lines().collect();
                    result_lines.extend(&new_lines);
                    result_lines.extend(&content_lines[start + old_lines.len()..]);
                    let mut result = result_lines.join("\n");
                    if content.ends_with('\n') {
                        result.push('\n');
                    }
                    result
                } else {
                    return Err(SandboxError::Other(format!(
                        "old_str not found in {}",
                        args.path
                    )));
                }
            };
            tokio::fs::write(file_path, &new_content)
                .await
                .map_err(SandboxError::Io)?;

            // Build a unified diff for display (use full file contents so line numbers are correct)
            let display = build_edit_diff(&args.path, &content, &new_content);

            Ok((format!("Replaced text in {}", args.path), Some(display)))
        },
        true,
    )
    .await
}

async fn handle_create_file<B: SandboxBackend, M: MetadataStore, C: CallbackClient>(
    state: &AppState<B, M, C>,
    invocation: &RapInvocation,
) -> DisplayResult {
    let args: CreateFileArgs = serde_json::from_value(invocation.arguments.clone())
        .map_err(|e| SandboxError::Other(format!("invalid arguments: {e}")))?;

    let repo_state = state.metadata.get(&invocation.group_id).await?;
    let is_direct = matches!(
        repo_state.as_ref().map(|s| &s.mode),
        Some(SandboxMode::Direct)
    );

    with_sandbox(
        state,
        invocation,
        None,
        |sandbox_dir| async move {
            // Resolve symlinks / `..` / absolute paths and reject anything that
            // lands outside the sandbox *before* create_dir_all, which would
            // otherwise happily mkdir through a symlink or `..`. All I/O below
            // uses the resolved path so what was checked is what is written.
            let resolved = resolve_write_path(&sandbox_dir, &args.path, &args.path)?;

            // In Direct mode, ask the user — showing the *resolved* target.
            if !approve_direct_write(state, invocation, is_direct, &resolved).await {
                return Ok((WRITE_DENIED.to_owned(), None));
            }

            let file_path = &resolved.absolute;

            // Create parent directories if needed
            if let Some(parent) = file_path.parent() {
                tokio::fs::create_dir_all(parent)
                    .await
                    .map_err(SandboxError::Io)?;
            }

            // O_CREAT|O_EXCL: fails if the final component exists in any form,
            // including a (possibly dangling) symlink, without following it.
            // This replaces a racy `exists()` check, which follows symlinks
            // and reports `false` for dangling ones.
            let mut file = match tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(file_path)
                .await
            {
                Ok(file) => file,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    return Err(SandboxError::Other(format!(
                        "file already exists: {}. Use edit_file to modify existing files.",
                        args.path
                    )));
                }
                Err(e) => return Err(SandboxError::Io(e)),
            };

            use tokio::io::AsyncWriteExt as _;
            file.write_all(args.content.as_bytes())
                .await
                .map_err(SandboxError::Io)?;
            file.flush().await.map_err(SandboxError::Io)?;

            let display = build_edit_diff(&args.path, "", &args.content);

            Ok((format!("Created file {}", args.path), Some(display)))
        },
        true,
    )
    .await
}

async fn handle_grep<B: SandboxBackend, M: MetadataStore, C: CallbackClient>(
    state: &AppState<B, M, C>,
    invocation: &RapInvocation,
) -> DisplayResult {
    let args: GrepArgs = serde_json::from_value(invocation.arguments.clone())
        .map_err(|e| SandboxError::Other(format!("invalid arguments: {e}")))?;

    let query_for_display = args.query.clone();

    // Verify that ripgrep is installed before creating a sandbox.
    if which::which("rg").is_err() {
        return Err(SandboxError::Other(
            "ripgrep (rg) is not installed or not found in PATH. \
             Please install it: https://github.com/BurntSushi/ripgrep#installation"
                .to_owned(),
        ));
    }

    with_sandbox(
        state,
        invocation,
        None,
        |sandbox_dir| async move {
            let exclude_glob: Option<String>;
            let mut cmd_parts = vec!["rg", "--line-number"];
            // Context lines
            cmd_parts.extend(["-C", "2"]);
            // Max count to avoid huge output
            cmd_parts.extend(["--max-count", "50"]);
            // Limit line length to avoid destroying context with minified files
            cmd_parts.extend(["--max-columns", "200", "--max-columns-preview"]);

            if args.case_sensitive != Some(true) {
                cmd_parts.push("--ignore-case");
            }

            if let Some(ref pattern) = args.include_pattern {
                cmd_parts.push("--glob");
                cmd_parts.push(pattern);
            }

            if let Some(ref pattern) = args.exclude_pattern {
                exclude_glob = Some(format!("!{pattern}"));
                cmd_parts.push("--glob");
                cmd_parts.push(
                    exclude_glob
                        .as_ref()
                        .expect("bug: exclude_glob was just set"),
                );
            }

            cmd_parts.push("--");
            cmd_parts.push(&args.query);

            let rg_output = tokio::process::Command::new(cmd_parts[0])
                .args(&cmd_parts[1..])
                .current_dir(&sandbox_dir)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .output()
                .await
                .map_err(|e| SandboxError::CommandError(format!("failed to run rg: {e}")))?;

            let stdout = String::from_utf8_lossy(&rg_output.stdout).to_string();
            let stderr = String::from_utf8_lossy(&rg_output.stderr).to_string();
            let exit_code = rg_output.status.code().unwrap_or(-1);

            if stdout.is_empty() && exit_code == 1 {
                let display = vec![DisplaySegment::Text(format!(
                    "Searched for '{}' — no matches",
                    query_for_display
                ))];
                return Ok(("No matches found.".to_owned(), Some(display)));
            }

            // Build summary: count matching files and match lines
            let mut files = HashSet::new();
            let mut match_count = 0usize;
            for line in stdout.lines() {
                // Match lines have the format "file:line:content" (colon after line number)
                // Context lines have "file-line-content" (dash after line number)
                if let Some(colon1) = line.find(':') {
                    let rest = &line[colon1 + 1..];
                    if let Some(colon2) = rest.find(':')
                        && rest[..colon2].parse::<usize>().is_ok()
                    {
                        files.insert(&line[..colon1]);
                        match_count += 1;
                    }
                }
            }

            let display = vec![DisplaySegment::Text(format!(
                "Searched for '{}' — {} match(es) across {} file(s)",
                query_for_display,
                match_count,
                files.len()
            ))];

            let mut output = stdout;
            if !stderr.is_empty() {
                output.push_str("\n[stderr]\n");
                output.push_str(&stderr);
            }
            Ok((output, Some(display)))
        },
        false,
    )
    .await
}

async fn handle_describe_overall_changes<B: SandboxBackend, M: MetadataStore, C: CallbackClient>(
    state: &AppState<B, M, C>,
    invocation: &RapInvocation,
) -> DisplayResult {
    let args: DescribeOverallChangesArgs = serde_json::from_value(invocation.arguments.clone())
        .map_err(|e| SandboxError::Other(format!("invalid arguments: {e}")))?;

    let display = Some(vec![DisplaySegment::Text(args.message.clone())]);
    with_sandbox(
        state,
        invocation,
        Some(&args.message),
        |_sandbox_dir| async move { Ok(("Edits described.".to_owned(), display)) },
        true,
    )
    .await
}

async fn handle_squash_sandbox<B: SandboxBackend, M: MetadataStore, C: CallbackClient>(
    state: &AppState<B, M, C>,
    invocation: &RapInvocation,
) -> DisplayResult {
    let args: SquashSandboxArgs = serde_json::from_value(invocation.arguments.clone())
        .map_err(|e| SandboxError::Other(format!("invalid arguments: {e}")))?;

    let from_bookmark = format!("sandbox-{}", args.from_thread_id);

    let repo_state = state
        .metadata
        .get(&invocation.group_id)
        .await?
        .ok_or_else(|| SandboxError::RepoNotFound(invocation.group_id.clone()))?;

    let result = match &repo_state.mode {
        SandboxMode::Direct => Err(SandboxError::Other(
            "squash_sandbox is not supported in Direct mode".to_owned(),
        )),
        _ => {
            let sandbox_dir = state.backend.create_sandbox(&repo_state).await?;
            state
                .backend
                .squash_sandbox(&sandbox_dir, &repo_state, &from_bookmark)
                .await?;
            push_diff_view(state, invocation, &sandbox_dir).await;
            if let Err(e) = state.backend.cleanup_sandbox(&sandbox_dir).await {
                tracing::warn!("failed to cleanup sandbox: {e}");
            }
            Ok((
                format!("Squashed changes from {from_bookmark}."),
                Some(vec![DisplaySegment::Text(format!(
                    "Squashed from {from_bookmark}"
                ))]),
            ))
        }
    };

    // Remove the child's metadata so migration doesn't try to bundle a deleted bookmark.
    if result.is_ok() {
        let _ = state.metadata.delete(&args.from_thread_id).await;
    }

    result
}

/// Compute the overall diff for a sandbox and send a `view_update` callback.
/// Sends old/new file contents for each changed file so the frontend can render
/// expandable diffs.
async fn push_diff_view<B: SandboxBackend, M: MetadataStore, C: CallbackClient>(
    state: &AppState<B, M, C>,
    invocation: &RapInvocation,
    sandbox_dir: &Path,
) {
    let Ok(Some(repo_state)) = state.metadata.get(&invocation.group_id).await else {
        return;
    };

    let files: Vec<serde_json::Value> = match &repo_state.mode {
        SandboxMode::Direct => return,
        _ => {
            let Ok(changed) = state.backend.diff_files(sandbox_dir, &repo_state).await else {
                return;
            };
            changed
                .into_iter()
                .map(|c| {
                    serde_json::json!({
                        "path": c.path,
                        "status": c.status,
                        "oldContents": c.old_contents,
                        "newContents": c.new_contents,
                    })
                })
                .collect()
        }
    };

    rap_protocol::send_view_update(
        &state.callback_client,
        &invocation.callback_url,
        invocation.group_id.clone(),
        "diff",
        serde_json::json!({ "files": files }),
    )
    .await;
}

/// Build a pretty-printed unified diff for display in the CLI.
fn build_edit_diff(path: &str, old_str: &str, new_str: &str) -> Vec<DisplaySegment> {
    use similar::TextDiff;

    let diff = TextDiff::from_lines(old_str, new_str);
    let mut patch = diff
        .unified_diff()
        .context_radius(3)
        .header(path, path)
        .to_string();
    // Trim trailing whitespace but keep the structure intact
    patch.truncate(patch.trim_end().len());
    vec![DisplaySegment::Diff(DiffContent {
        path: path.to_owned(),
        patch,
    })]
}

// ── Migration handlers ──

#[derive(Debug, Deserialize)]
struct MigrateRequest {
    session_id: ThreadId,
    destination_url: String,
}

/// Resolve the git directory for a repo path.
/// For colocated jj repos (.jj + .git both exist): use the repo path itself.
/// For non-colocated jj repos (.jj only): use `.jj/repo/store/git`.
/// For plain git repos: use the repo path itself.
fn git_dir_for(repo_path: &Path) -> PathBuf {
    if repo_path.join(".jj").is_dir() && !repo_path.join(".git").exists() {
        repo_path.join(".jj").join("repo").join("store").join("git")
    } else {
        repo_path.to_path_buf()
    }
}

/// Source-side migration handler: bundles sandbox state and sends to destination.
async fn migrate_handler<
    B: SandboxBackend + 'static,
    M: MetadataStore + 'static,
    C: CallbackClient + 'static,
>(
    State(state): State<Arc<AppState<B, M, C>>>,
    Json(request): Json<MigrateRequest>,
) -> (StatusCode, String) {
    tracing::info!(
        session_id = %request.session_id,
        destination = %request.destination_url,
        "received migrate request"
    );
    match migrate_inner(&state, &request).await {
        Ok(()) => (StatusCode::OK, "migration complete".to_owned()),
        Err(e) => {
            tracing::error!("migration failed: {e}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("migration failed: {e}"),
            )
        }
    }
}

async fn migrate_inner<B: SandboxBackend, M: MetadataStore, C: CallbackClient>(
    state: &AppState<B, M, C>,
    request: &MigrateRequest,
) -> Result<(), SandboxError> {
    let all_states: Vec<RepoState> = state
        .metadata
        .list_all()
        .await?
        .into_iter()
        .filter(|s| s.root_thread_id.as_ref() == Some(&request.session_id))
        .collect();
    if all_states.is_empty() {
        return Err(SandboxError::Other(
            "nothing to migrate: no sandboxes found for this session".into(),
        ));
    }

    // Validate modes and collect unique repo URIs
    let mut repo_uris = HashSet::new();
    let mut is_jj = false;
    for s in &all_states {
        match &s.mode {
            SandboxMode::Direct => {
                return Err(SandboxError::Other(
                    "cannot migrate Direct mode sandboxes".into(),
                ));
            }
            SandboxMode::Custom { .. } => {
                return Err(SandboxError::Other(
                    "cannot migrate custom mode sandboxes".into(),
                ));
            }
            SandboxMode::Jj { .. } => {
                is_jj = true;
            }
            SandboxMode::Git { .. } => {}
        }
        repo_uris.insert(s.remote_uri.clone());
    }
    if repo_uris.len() > 1 {
        return Err(SandboxError::Other(
            "migration across multiple repositories is not supported".into(),
        ));
    }
    let repo_uri = repo_uris
        .into_iter()
        .next()
        .expect("bug: checked non-empty above");
    let repo_path = PathBuf::from(&repo_uri);

    // For jj repos, ensure all sandbox workspaces are loaded so their
    // bookmarks exist before exporting. Without this, empty sandboxes
    // (no changes yet) won't have their bookmark in git after export.
    if is_jj {
        for s in &all_states {
            state.backend.create_sandbox(s).await?;
        }
        run_jj(&repo_path, &["git", "export"]).await?;
    }

    // Collect bookmark names
    let bookmarks: Vec<&str> = all_states.iter().map(|s| s.bookmark.as_str()).collect();

    // Create git bundle
    let tmp = tempfile::NamedTempFile::new().map_err(SandboxError::Io)?;
    let bundle_path = tmp.path().to_string_lossy().to_string();
    let git_dir = git_dir_for(&repo_path);
    let mut args: Vec<&str> = vec!["bundle", "create", &bundle_path];
    args.extend(bookmarks.iter());
    git::run_git(&git_dir, &args).await?;

    // Read bundle bytes
    let bundle_bytes = tokio::fs::read(tmp.path())
        .await
        .map_err(SandboxError::Io)?;

    // Serialize metadata
    let metadata_json = serde_json::to_string(&all_states)
        .map_err(|e| SandboxError::Other(format!("failed to serialize metadata: {e}")))?;

    // POST multipart to destination with retries (destination server may still be starting)
    let dest = format!(
        "{}/migrate/import",
        request.destination_url.trim_end_matches('/')
    );
    tracing::info!(destination = %dest, "sending migration bundle");

    let mut last_err = None;
    for attempt in 1..=5u32 {
        let form = reqwest::multipart::Form::new()
            .text("metadata", metadata_json.clone())
            .part(
                "bundle",
                reqwest::multipart::Part::bytes(bundle_bytes.clone()).file_name("migrate.bundle"),
            );

        match state.http_client.post(&dest).multipart(form).send().await {
            Ok(resp) if resp.status().is_success() => {
                last_err = None;
                break;
            }
            Ok(resp) => {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                last_err = Some(format!("destination returned {status}: {body}"));
                break;
            }
            Err(e) if e.is_connect() && attempt < 5 => {
                tracing::warn!(attempt, "connection refused, retrying in 5s");
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                last_err = Some(format!("failed to send bundle to destination: {e}"));
            }
            Err(e) => {
                last_err = Some(format!("failed to send bundle to destination: {e}"));
                break;
            }
        }
    }

    if let Some(err) = last_err {
        return Err(SandboxError::Other(err));
    }

    tracing::info!("migration bundle sent successfully");

    // Clean up cached sandbox worktrees/workspaces on the source side —
    // they are no longer needed after a successful migration.
    for s in &all_states {
        if let Err(e) = state.backend.cleanup_sandbox_permanently(&s.group_id).await {
            tracing::warn!(
                group_id = %s.group_id,
                "failed to clean up sandbox after migration: {e}"
            );
        }
    }

    Ok(())
}

/// Destination-side import handler: receives bundle + metadata and applies them.
async fn migrate_import_handler<
    B: SandboxBackend + 'static,
    M: MetadataStore + 'static,
    C: CallbackClient + 'static,
>(
    State(state): State<Arc<AppState<B, M, C>>>,
    mut multipart: Multipart,
) -> (StatusCode, String) {
    match migrate_import_inner(&state, &mut multipart).await {
        Ok(()) => (StatusCode::OK, "import complete".to_owned()),
        Err(e) => {
            tracing::error!("migration import failed: {e}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("import failed: {e}"),
            )
        }
    }
}

async fn migrate_import_inner<B: SandboxBackend, M: MetadataStore, C: CallbackClient>(
    state: &AppState<B, M, C>,
    multipart: &mut Multipart,
) -> Result<(), SandboxError> {
    let mut metadata_json: Option<String> = None;
    let mut bundle_bytes: Option<Vec<u8>> = None;

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|e| SandboxError::Other(format!("multipart error: {e}")))?
    {
        match field.name() {
            Some("metadata") => {
                metadata_json = Some(field.text().await.map_err(|e| {
                    SandboxError::Other(format!("failed to read metadata field: {e}"))
                })?);
            }
            Some("bundle") => {
                bundle_bytes = Some(
                    field
                        .bytes()
                        .await
                        .map_err(|e| {
                            SandboxError::Other(format!("failed to read bundle field: {e}"))
                        })?
                        .to_vec(),
                );
            }
            _ => {}
        }
    }

    let metadata_json =
        metadata_json.ok_or_else(|| SandboxError::Other("missing metadata field".into()))?;
    let bundle_bytes =
        bundle_bytes.ok_or_else(|| SandboxError::Other("missing bundle field".into()))?;

    let states: Vec<RepoState> = serde_json::from_str(&metadata_json)
        .map_err(|e| SandboxError::Other(format!("invalid metadata JSON: {e}")))?;

    if states.is_empty() {
        return Err(SandboxError::Other("no states in metadata".into()));
    }

    // Discover local repo from repo_root or cwd
    let cwd = state.repo_root.clone().unwrap_or_else(|| {
        std::env::current_dir()
            .expect("bug: failed to get cwd")
            .parent()
            .expect("expected cwd to be inside .infinity")
            .to_path_buf()
    });
    let local_repo = cwd
        .canonicalize()
        .map_err(|e| SandboxError::Other(format!("failed to canonicalize cwd: {e}")))?;

    // Walk up to the repository root so a cwd nested inside the repo
    // (including subdirectories of jj repos) is detected correctly.
    let local_repo = crate::find_repo_root(&local_repo)
        .ok_or_else(|| SandboxError::Other("cwd is not inside a git or jj repository".into()))?;

    let is_jj = local_repo.join(".jj").is_dir();

    // Write bundle to temp file
    let tmp = tempfile::NamedTempFile::new().map_err(SandboxError::Io)?;
    tokio::fs::write(tmp.path(), &bundle_bytes)
        .await
        .map_err(SandboxError::Io)?;
    let bundle_path = tmp.path().to_string_lossy().to_string();

    // Fetch from bundle into the local repo's git dir, mapping each bookmark to a local ref
    let git_dir = git_dir_for(&local_repo);
    let refspecs: Vec<String> = states
        .iter()
        .map(|s| format!("+{}:{}", s.bookmark, s.bookmark))
        .collect();
    let mut args: Vec<&str> = vec!["fetch", &bundle_path];
    args.extend(refspecs.iter().map(|s| s.as_str()));
    git::run_git(&git_dir, &args).await?;

    // For jj repos, import the git refs
    if is_jj {
        run_jj(&local_repo, &["git", "import"]).await?;
    }

    // Write metadata with updated remote_uri
    let local_uri = local_repo.to_string_lossy().to_string();
    for mut s in states {
        s.remote_uri = local_uri.clone();
        s.sandbox_path = None;
        state.metadata.put(&s).await?;
    }

    tracing::info!("migration import complete");
    Ok(())
}

fn build_manifest(endpoint: &str, needs_migration: bool) -> ToolsetManifest {
    ToolsetManifest {
        name: "sandbox-tools".to_owned(),
        description: Some("Sandboxed code editing and execution tools using jujutsu for filesystem versioning".to_owned()),
        endpoint: endpoint.to_owned(),
        needs_migration,
        tools: vec![
            ToolDef {
                name: "clone_repo".to_owned(),
                description: "Initialize a repository for sandboxed execution. Provide a local path to a git repo (local mode) or a git remote URI (remote mode). This must be called before execute_command.".to_owned(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "repo": {
                            "type": "string",
                            "description": "Local path to a git repository, or a git remote URI"
                        },
                        "base_thread_id": {
                            "type": "string",
                            "description": "Optional thread ID to base this sandbox on top of. The new sandbox will be rebased onto that thread's bookmark."
                        }
                    },
                    "required": ["repo"]
                }),
                annotations: None,
                display_script: None,
            },
            ToolDef {
                name: "open_sandbox_direct".to_owned(),
                description: "Open a repository in Direct mode (regular clone_repo is always preferred). Direct mode operates on the original directory with no worktrees — file edits and creation require user approval, and commands run without file write access unless write-orig is granted. Use this only when clone_repo fails (e.g. the repository has no commits yet).".to_owned(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "repo": {
                            "type": "string",
                            "description": "Local path to a git repository"
                        }
                    },
                    "required": ["repo"]
                }),
                annotations: None,
                display_script: None,
            },
            ToolDef {
                name: "execute_command".to_owned(),
                description: "Execute a bash command in a sandboxed copy of the repository. The sandbox is an isolated temporary directory with the repo's current state. There is no need to cd to the repo directory when running commands.\n\nLong-running commands: write the command exactly as you would run it in the foreground. If it finishes within 5 seconds, the full output is returned directly. If it is still running after 5 seconds, this tool automatically moves it to the background and returns immediately with any output so far plus a subscription ID; the remaining output is then streamed to you as subscription events (batched every ~10 seconds), with a final event containing the exit code when the command finishes. You can stop a backgrounded command early with cancel_subscription. Do NOT try to background commands yourself with `&`, `nohup`, `setsid`, `disown`, or similar: the sandbox is torn down as soon as the shell exits, so detached processes are killed and their output is lost. Just run the plain command and let the tool handle backgrounding.\n\nWorking-copy tracking: every non-ignored file in the sandbox working copy is automatically snapshotted into the change after each command (there is no explicit `git add`). Before running anything that writes large or generated artifacts into the repo directory (build outputs like `target/`, `dist/`, `build/`, dependency dirs like `node_modules/`, `.venv/`, downloaded archives, datasets, logs, etc.), make sure those paths are already covered by `.gitignore`; if not, add them to `.gitignore` first or direct the output to $TMPDIR instead. Otherwise the artifacts get tracked as part of your change, bloating the commit and slowing down every subsequent command.\n\n/tmp is not writable inside the sandbox; use $TMPDIR or mktemp for temporary files. $TMPDIR is stable across commands but may be garbage collected if unused for extended periods. To persist a file reliably, write it to the working copy as a tracked file. If you filter or truncate command output (e.g. with grep, tail, or head), use tee to also save the full output to a tempfile so you can inspect it later without re-running the command.".to_owned(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "command": {
                            "type": "string",
                            "description": "The bash command to execute in the sandbox"
                        },
                        "additional_permissions": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Optional additional permissions. Supported: \"write-orig\" (allow writing to the original repo directory, e.g. for git push), \"write:/path\" (allow writing to a specific path). Requires user approval."
                        }
                    },
                    "required": ["command"]
                }),
                annotations: None,
                display_script: Some(r#""$ " + args.command"#.to_owned()),
            },
            ToolDef {
                name: "read_file".to_owned(),
                description: "Read the content of a single file with optional line range specification. Returns the file content with line numbers. Use start_line and end_line to focus on specific sections of large files. Image files (PNG, JPEG, GIF, WebP) are detected by content and returned as an image attachment instead of text; line ranges are ignored for images.".to_owned(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "Path to the file to read, relative to the repository root"
                        },
                        "start_line": {
                            "type": "number",
                            "description": "Starting line number, 1-indexed (optional)"
                        },
                        "end_line": {
                            "type": "number",
                            "description": "Ending line number, 1-indexed, inclusive (optional)"
                        }
                    },
                    "required": ["path"]
                }),
                annotations: None,
                display_script: Some(r#"let s = "Read " + args.path; if args.start_line != () { s += ":" + args.start_line; if args.end_line != () { s += "-" + args.end_line; } } s"#.to_owned()),
            },
            ToolDef {
                name: "edit_file".to_owned(),
                description: "Replace text in a file. The old_str must match exactly one location in the file. The new_str will replace it. Ensure old_str is unique and includes enough context to identify a single location.".to_owned(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "Path to the file to edit, relative to the repository root"
                        },
                        "old_str": {
                            "type": "string",
                            "description": "The exact string to find in the file (must match exactly one location)"
                        },
                        "new_str": {
                            "type": "string",
                            "description": "The replacement string"
                        }
                    },
                    "required": ["path", "old_str", "new_str"]
                }),
                annotations: None,
                display_script: Some(r#"let n = args.new_str.split("\n").len(); "Edit " + args.path + " (" + n + " lines)""#.to_owned()),
            },
            ToolDef {
                name: "create_file".to_owned(),
                description: "Create a new file with the given content. Fails if the file already exists. Parent directories are created automatically if needed.".to_owned(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "Path for the new file, relative to the repository root"
                        },
                        "content": {
                            "type": "string",
                            "description": "The content to write to the new file"
                        }
                    },
                    "required": ["path", "content"]
                }),
                annotations: None,
                display_script: None,
            },
            ToolDef {
                name: "grep".to_owned(),
                description: "Fast text-based regex search that finds exact pattern matches within files using ripgrep. Search results include line numbers, file paths, and 2 lines of context around each match. Results are capped at 50 matches.".to_owned(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "The regex pattern to search for (Rust regex syntax)"
                        },
                        "includePattern": {
                            "type": "string",
                            "description": "Glob pattern for files to include (e.g. '**/*.rs')"
                        },
                        "excludePattern": {
                            "type": "string",
                            "description": "Glob pattern for files to exclude"
                        },
                        "caseSensitive": {
                            "type": "boolean",
                            "description": "Whether the search should be case sensitive (defaults to false)"
                        }
                    },
                    "required": ["query"]
                }),
                annotations: None,
                display_script: Some(r#"let s = "Grep: " + args.query; if args.includePattern != () { s += " in " + args.includePattern; } s"#.to_owned()),
            },
            ToolDef {
                name: "describe_overall_changes".to_owned(),
                description: "Set the commit message for the sandbox's current change (runs `jj describe`). Call this after finishing a coding task or subtask. IMPORTANT: the message REPLACES the existing description of the sandbox change outright — it is not appended to it and is not a changelog of your latest edits. The sandbox change accumulates every edit made since the sandbox was created (including earlier rounds of work and any child threads you have squashed in), so the message must describe the ENTIRE cumulative diff of the sandbox versus its base, not just what you changed since the last call. If you call this again after follow-up edits, rewrite the full message to cover everything. Use a git-style commit message: a short one-line summary, followed by a blank line, then detailed explanations of what was changed and why. The message will be displayed to the user automatically; do not repeat it in your response.".to_owned(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "message": {
                            "type": "string",
                            "description": "The complete commit message for the sandbox change, covering the full cumulative diff (replaces any previous description): a short one-line summary, followed by a blank line, then detailed explanations"
                        }
                    },
                    "required": ["message"]
                }),
                annotations: None,
                display_script: Some(r#"let lines = args.message.split("\n"); "Describe changes: " + lines[0]"#.to_owned()),
            },
            ToolDef {
                name: "squash_sandbox".to_owned(),
                description: "Squash changes from a child thread's sandbox into the current thread's sandbox. This runs `jj squash` to merge the child's changes. Use this after a child thread completes its work to incorporate its edits.".to_owned(),
                input_schema: serde_json::json!({
                    "type": "object",
                    "properties": {
                        "from_thread_id": {
                            "type": "string",
                            "description": "The thread ID of the child sandbox to squash from"
                        }
                    },
                    "required": ["from_thread_id"]
                }),
                annotations: None,
                display_script: None,
            },
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_cd_to_exact_repo_path() {
        let uri = "/Users/foo/my-repo";
        assert!(detect_cd_to_original_repo("cd /Users/foo/my-repo && cargo build", uri).is_some());
    }

    #[test]
    fn detects_cd_with_trailing_slash() {
        let uri = "/Users/foo/my-repo";
        assert!(detect_cd_to_original_repo("cd /Users/foo/my-repo/ && cargo build", uri).is_some());
    }

    #[test]
    fn detects_cd_with_double_quotes() {
        let uri = "/Users/foo/my-repo";
        assert!(
            detect_cd_to_original_repo("cd \"/Users/foo/my-repo\" && cargo build", uri).is_some()
        );
    }

    #[test]
    fn detects_cd_with_single_quotes() {
        let uri = "/Users/foo/my-repo";
        assert!(
            detect_cd_to_original_repo("cd '/Users/foo/my-repo' && cargo build", uri).is_some()
        );
    }

    #[test]
    fn detects_cd_with_semicolon() {
        let uri = "/Users/foo/my-repo";
        assert!(detect_cd_to_original_repo("cd /Users/foo/my-repo; ls", uri).is_some());
    }

    #[test]
    fn detects_cd_to_subdirectory() {
        let uri = "/Users/foo/my-repo";
        assert!(
            detect_cd_to_original_repo("cd /Users/foo/my-repo/src && cargo build", uri).is_some()
        );
    }

    #[test]
    fn detects_cd_alone() {
        let uri = "/Users/foo/my-repo";
        assert!(detect_cd_to_original_repo("cd /Users/foo/my-repo", uri).is_some());
    }

    #[test]
    fn allows_relative_cd() {
        let uri = "/Users/foo/my-repo";
        assert!(detect_cd_to_original_repo("cd src && cargo build", uri).is_none());
    }

    #[test]
    fn allows_different_absolute_path() {
        let uri = "/Users/foo/my-repo";
        assert!(detect_cd_to_original_repo("cd /tmp && ls", uri).is_none());
    }

    #[test]
    fn allows_non_cd_commands() {
        let uri = "/Users/foo/my-repo";
        assert!(detect_cd_to_original_repo("cargo build", uri).is_none());
    }

    #[test]
    fn allows_non_cd_command_containing_path() {
        let uri = "/Users/foo/my-repo";
        assert!(detect_cd_to_original_repo("ls /Users/foo/my-repo", uri).is_none());
    }

    #[test]
    fn ignores_s3_remote_uri() {
        let uri = "s3://bucket/my-repo";
        assert!(detect_cd_to_original_repo("cd s3://bucket/my-repo && ls", uri).is_none());
    }

    #[test]
    fn does_not_match_prefix_of_different_repo() {
        let uri = "/Users/foo/my-repo";
        assert!(
            detect_cd_to_original_repo("cd /Users/foo/my-repo-other && cargo build", uri).is_none()
        );
    }

    #[test]
    fn handles_uri_with_trailing_slash() {
        let uri = "/Users/foo/my-repo/";
        assert!(detect_cd_to_original_repo("cd /Users/foo/my-repo && cargo build", uri).is_some());
    }

    // ── ensure_write_inside_root ──

    /// Create a fresh `root/` and a sibling `outside/` under a temp dir.
    fn write_check_fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().join("root");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&root).expect("mkdir root");
        std::fs::create_dir_all(&outside).expect("mkdir outside");
        (tmp, root, outside)
    }

    fn check(root: &Path, path: &str) -> Result<PathBuf, SandboxError> {
        resolve_write_path(root, path, path).map(|r| r.absolute)
    }

    /// Like [`check`] but returns the root-relative path.
    fn check_rel(root: &Path, path: &str) -> PathBuf {
        resolve_write_path(root, path, path)
            .expect("inside")
            .relative
    }

    #[test]
    fn write_check_allows_new_file_in_root() {
        let (_tmp, root, _outside) = write_check_fixture();
        assert!(check(&root, "new.txt").is_ok());
        assert_eq!(check_rel(&root, "new.txt"), PathBuf::from("new.txt"));
    }

    #[test]
    fn write_check_allows_nested_nonexistent_dirs() {
        let (_tmp, root, _outside) = write_check_fixture();
        assert!(check(&root, "a/b/c/new.txt").is_ok());
        assert_eq!(
            check_rel(&root, "a/b/c/new.txt"),
            PathBuf::from("a/b/c/new.txt")
        );
    }

    #[test]
    fn write_check_allows_existing_file_in_root() {
        let (_tmp, root, _outside) = write_check_fixture();
        std::fs::write(root.join("f.txt"), "x").expect("write");
        assert!(check(&root, "f.txt").is_ok());
    }

    #[test]
    fn write_check_allows_dotdot_that_stays_inside() {
        let (_tmp, root, _outside) = write_check_fixture();
        std::fs::create_dir_all(root.join("sub")).expect("mkdir");
        let resolved = check(&root, "sub/../other/new.txt").expect("inside");
        assert_eq!(
            resolved,
            root.canonicalize().expect("canon").join("other/new.txt")
        );
        // The relative form is normalized too — this is what the user sees.
        assert_eq!(
            check_rel(&root, "sub/../other/new.txt"),
            PathBuf::from("other/new.txt")
        );
        // `..` through a not-yet-existing component also stays inside.
        assert!(check(&root, "missing/../other/new.txt").is_ok());
        assert_eq!(
            check_rel(&root, "./a/./b/../c.txt"),
            PathBuf::from("a/c.txt")
        );
    }

    #[test]
    fn write_check_relative_for_absolute_path_inside_root() {
        let (_tmp, root, _outside) = write_check_fixture();
        let abs = root.join("sub/new.txt");
        assert_eq!(
            check_rel(&root, &abs.to_string_lossy()),
            PathBuf::from("sub/new.txt")
        );
    }

    #[test]
    fn write_check_allows_absolute_path_inside_root() {
        let (_tmp, root, _outside) = write_check_fixture();
        let abs = root.join("sub/new.txt");
        assert!(check(&root, &abs.to_string_lossy()).is_ok());
    }

    #[test]
    fn write_check_rejects_absolute_path_outside() {
        let (_tmp, root, outside) = write_check_fixture();
        assert!(check(&root, &outside.join("x.txt").to_string_lossy()).is_err());
        assert!(check(&root, "/etc/x.txt").is_err());
    }

    #[test]
    fn write_check_rejects_dotdot_escape() {
        let (_tmp, root, _outside) = write_check_fixture();
        assert!(check(&root, "../outside/x.txt").is_err());
        // `..` after a *nonexistent* component: walking up with `parent()`
        // from the deepest existing ancestor would wrongly accept this.
        assert!(check(&root, "a/../../outside/x.txt").is_err());
        assert!(check(&root, "a/b/../../../outside/x.txt").is_err());
        // Climbing past `/` saturates at `/`, still outside.
        assert!(check(&root, "../../../../../../../../../../tmp/x.txt").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn write_check_rejects_symlinked_dir_outside() {
        let (_tmp, root, outside) = write_check_fixture();
        std::os::unix::fs::symlink(&outside, root.join("link")).expect("symlink");
        // Through the link, a not-yet-existing nested path.
        assert!(check(&root, "link/a/b/x.txt").is_err());
        // Through the link, directly.
        assert!(check(&root, "link/x.txt").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn write_check_rejects_dotdot_after_symlink() {
        // `link/../x` lexically normalizes to `root/x`, but the kernel
        // resolves `link` first, so it actually lands at `outside/../x`.
        let (tmp, root, outside) = write_check_fixture();
        let deep = outside.join("deep");
        std::fs::create_dir_all(&deep).expect("mkdir");
        std::os::unix::fs::symlink(&deep, root.join("link")).expect("symlink");
        let err = check(&root, "link/../x.txt").expect_err("must be rejected");
        // It should resolve to outside/x.txt, not root/x.txt.
        let msg = err.to_string();
        assert!(
            msg.contains(
                &tmp.path()
                    .canonicalize()
                    .expect("canon")
                    .join("outside/x.txt")
                    .to_string_lossy()
                    .to_string()
            ),
            "unexpected error: {msg}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn write_check_rejects_symlinked_file_outside() {
        let (_tmp, root, outside) = write_check_fixture();
        std::fs::write(outside.join("target.txt"), "x").expect("write");
        std::os::unix::fs::symlink(outside.join("target.txt"), root.join("link.txt"))
            .expect("symlink");
        assert!(check(&root, "link.txt").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn write_check_rejects_symlink_chain_outside() {
        let (_tmp, root, outside) = write_check_fixture();
        std::fs::write(outside.join("target.txt"), "x").expect("write");
        // a -> b -> outside/target.txt; one-hop resolution would say "b" is inside.
        std::os::unix::fs::symlink(outside.join("target.txt"), root.join("b")).expect("symlink");
        std::os::unix::fs::symlink(root.join("b"), root.join("a")).expect("symlink");
        assert!(check(&root, "a").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn write_check_rejects_relative_symlink_outside() {
        let (_tmp, root, _outside) = write_check_fixture();
        // Relative link target that climbs out of root.
        std::os::unix::fs::symlink("../outside", root.join("link")).expect("symlink");
        assert!(check(&root, "link/x.txt").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn write_check_rejects_dangling_symlink() {
        let (_tmp, root, outside) = write_check_fixture();
        // `exists()` would say false here; lstat says it exists, canonicalize fails.
        std::os::unix::fs::symlink(outside.join("not-yet-there"), root.join("dangling"))
            .expect("symlink");
        assert!(check(&root, "dangling").is_err());
        // A dangling symlink as an intermediate dir component.
        std::os::unix::fs::symlink(outside.join("no-such-dir"), root.join("dangling-dir"))
            .expect("symlink");
        assert!(check(&root, "dangling-dir/x.txt").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn write_check_allows_symlink_inside_root() {
        let (_tmp, root, _outside) = write_check_fixture();
        std::fs::create_dir_all(root.join("real")).expect("mkdir");
        std::fs::write(root.join("real/f.txt"), "x").expect("write");
        std::os::unix::fs::symlink(root.join("real"), root.join("link")).expect("symlink");
        let canon_root = root.canonicalize().expect("canon");
        assert_eq!(
            check(&root, "link/f.txt").expect("inside"),
            canon_root.join("real/f.txt")
        );
        assert_eq!(
            check(&root, "link/new/x.txt").expect("inside"),
            canon_root.join("real/new/x.txt")
        );
        // The user-facing relative path shows the real target, not the link.
        assert_eq!(check_rel(&root, "link/f.txt"), PathBuf::from("real/f.txt"));
    }

    #[cfg(unix)]
    #[test]
    fn write_check_tolerates_symlinked_root() {
        // e.g. macOS /var -> /private/var: the root itself is behind a symlink.
        let (tmp, root, _outside) = write_check_fixture();
        let root_link = tmp.path().join("root-link");
        std::os::unix::fs::symlink(&root, &root_link).expect("symlink");
        assert!(check(&root_link, "a/new.txt").is_ok());
        assert!(check(&root_link, "../outside/x.txt").is_err());
    }

    #[test]
    fn write_check_rejects_prefix_sibling() {
        // `/tmp/x/root-other` must not be treated as inside `/tmp/x/root`.
        let (tmp, root, _outside) = write_check_fixture();
        let sibling = tmp.path().join("root-other");
        std::fs::create_dir_all(&sibling).expect("mkdir");
        assert!(check(&root, &sibling.join("x.txt").to_string_lossy()).is_err());
        assert!(check(&root, "../root-other/x.txt").is_err());
    }
}
