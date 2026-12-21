use crate::display::DisplayEvent;
use crate::{
    choice_picker::{ChoicePicker, ChoicePickerResult, ChoicePickerWidget},
    component::{Component, KeyResult},
    inline_viewport::{InlineViewport, ResetScrollRegion},
    model_picker::{ModelPicker, ModelPickerResult, ModelPickerWidget},
    quit_picker::{QuitPicker, QuitPickerResult, QuitPickerWidget},
    sanitize::strip_ansi,
    session_picker::{SessionPicker, SessionPickerResult, SessionPickerWidget},
    term_io::{EventSource, TermOut},
    text_input::{TextInput, TextInputWidget},
};
use ratatui::{
    crossterm::{
        cursor,
        event::{self, Event, KeyCode, KeyModifiers},
        queue,
    },
    layout::{Constraint, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders},
};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io::Write;
use tokio::sync::mpsc;
use tokio::time::Instant;

/// The current UI mode determines which component is active.
#[derive(PartialEq, Eq)]
enum UiMode {
    /// Normal input mode. When `choice_focused` is true, keystrokes go to the
    /// choice picker instead of the text input.
    Normal { choice_focused: bool },
    /// Session picker overlay is visible.
    SessionPicker,
    /// Model picker overlay is visible.
    ModelPicker,
    /// Quit/switch picker overlay is visible.
    QuitPicker,
}

/// Spinner animation state — only affected by root-thread events.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum SpinnerState {
    /// After StartOutput but before any thinking/text/tool call.
    LoadingContext,
    /// Model is thinking or emitting text.
    Thinking,
    /// Waiting for a tool call result.
    WaitingToolCall,
}

type BoxError = Box<dyn std::error::Error + Send + Sync>;

const VIEWPORT_HEIGHT: u16 = 2;

/// Slash commands available for autocomplete hints.
const SLASH_COMMANDS: &[(&str, &str)] = &[
    ("/help", "Show help"),
    ("/quit", "Exit"),
    ("/new", "New session"),
    ("/load", "Load session"),
    ("/model", "Switch model"),
    ("/compact", "Trigger compaction"),
    ("/stop", "Stop agent"),
    ("/archive", "Archive session"),
];

pub struct SessionChanged {
    pub session_id: infinity_protocol::ThreadRef,
    pub title: Option<String>,
    pub total_tokens_used: usize,
    /// Display name of the model associated with the session's root thread.
    pub model_name: String,
    /// Context window of that model, used for the token-usage gauge.
    pub context_window: usize,
    /// Provider id for the active model.
    pub provider_id: String,
}

/// Daemon confirmation that a thread's model was switched (see
/// [`infinity_protocol::DaemonMessage::ModelSwitched`]). Updates the status
/// line when it targets the thread currently being viewed.
pub struct ModelSwitched {
    pub thread_id: infinity_protocol::ThreadRef,
    pub model_name: String,
    pub provider_id: String,
    pub context_window: usize,
}

/// The daemon's favorite models changed (see
/// [`infinity_protocol::DaemonMessage::FavoriteModelsUpdated`]), along with
/// the resulting default model for new sessions.
pub struct FavoritesUpdated {
    pub favorite_models: Vec<infinity_protocol::ModelRef>,
    pub default_model_name: String,
    pub default_provider_id: String,
    pub default_context_window: usize,
}

/// Result of a SoftDetach attempt, sent back from daemon_client to terminal.
pub enum DetachResult {
    /// Agent was idle — session already detached, proceed directly.
    Idle,
    /// Agent is not idle — show the quit picker.
    NotIdle,
}

enum SoftDetachAction {
    Quit,
    SwitchSession(Option<infinity_protocol::ThreadRef>),
}

/// A queued user choice request waiting to be shown in the TUI.
struct PendingChoice {
    id: infinity_protocol::ChoiceId,
    prompt: String,
    choices: Vec<String>,
    default: usize,
}

#[expect(clippy::too_many_arguments, reason = "complex rendering logic")]
pub async fn run<T, E>(
    mut term: T,
    mut events: E,
    input_tx: mpsc::UnboundedSender<String>,
    mut display_rx: mpsc::UnboundedReceiver<(Option<infinity_protocol::ThreadRef>, DisplayEvent)>,
    mut model_name: String,
    mut provider_id: String,
    mut context_window: usize,
    initial_sessions: std::collections::HashMap<
        infinity_protocol::ThreadRef,
        infinity_protocol::SessionInfo,
    >,
    load_session_tx: mpsc::UnboundedSender<(Option<infinity_protocol::ThreadRef>, bool)>,
    model_switch_tx: mpsc::UnboundedSender<infinity_protocol::ModelRef>,
    // Models offered by the local daemon. Used for the picker when no session
    // is loaded or the loaded session is local.
    available_models: Vec<crate::model_picker::ModelInfo>,
    // The daemon's ordered favorite models (listed first in the picker); kept
    // current via `favorites_updated_rx`.
    initial_favorites: Vec<infinity_protocol::ModelRef>,
    // Sends the new full favorites list when the user edits it in the picker.
    favorites_tx: mpsc::UnboundedSender<Vec<infinity_protocol::ModelRef>>,
    mut favorites_updated_rx: mpsc::UnboundedReceiver<FavoritesUpdated>,
    // Remotes (and their model lists) known at startup; kept current via
    // `remotes_updated_rx`.
    initial_remotes: Vec<infinity_protocol::RemoteInfo>,
    initial_message: Option<String>,
    mut session_rx: mpsc::UnboundedReceiver<SessionChanged>,
    mut model_switched_rx: mpsc::UnboundedReceiver<ModelSwitched>,
    mut sessions_updated_rx: mpsc::UnboundedReceiver<
        std::collections::HashMap<infinity_protocol::ThreadRef, infinity_protocol::SessionInfo>,
    >,
    mut remotes_updated_rx: mpsc::UnboundedReceiver<Vec<infinity_protocol::RemoteInfo>>,
    soft_detach_tx: mpsc::UnboundedSender<()>,
    mut detach_result_rx: mpsc::UnboundedReceiver<DetachResult>,
    choice_answered_tx: mpsc::UnboundedSender<(infinity_protocol::ChoiceId, usize)>,
) -> Result<bool, BoxError>
where
    T: TermOut,
    E: EventSource,
{
    term.enable_raw_mode()?;

    // Enable bracketed paste so multi-line pastes arrive as a single
    // Event::Paste rather than a stream of individual key events (which
    // would submit on the first newline).
    queue!(term, event::EnableBracketedPaste)?;
    term.flush()?;

    let mut viewport = InlineViewport::new(term, VIEWPORT_HEIGHT)?;
    let has_sessions = !initial_sessions.is_empty();
    let mut thread_id = None;

    viewport.print_above(|w| {
        write!(w, "\r\nInfinity Agent CLI\r\n")?;
        write!(
            w,
            "Type your messages below. /help for commands. Ctrl+C to exit.\r\n"
        )
    })?;
    if has_sessions {
        viewport.print_line_above(Line::from(Span::styled(
            "Existing sessions found, /load or Ctrl+L to load.",
            Style::default()
                .fg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        )))?;
    }

    let mut input = TextInput::new();
    let mut ui_mode = UiMode::Normal {
        choice_focused: false,
    };
    let mut session_picker: Option<SessionPicker> = None;
    let mut model_picker: Option<ModelPicker> = None;
    let mut quit_picker: Option<QuitPicker> = None;
    let mut choice_picker: Option<ChoicePicker> = None;
    let mut choice_queue: VecDeque<PendingChoice> = VecDeque::new();
    let mut sessions = initial_sessions;
    let mut remotes = initial_remotes;
    let mut favorites = initial_favorites;
    // Whether the user picked a model explicitly. Until then, new sessions
    // use the daemon's default (the first favorite), so the status line
    // tracks that default while no session is loaded.
    let mut model_picked = false;
    let mut mid_stream = false;
    let mut stream_start = true;
    let mut spinner_state: Option<SpinnerState> = None;
    let mut thinking_start = Instant::now();
    let mut total_tokens_used = 0;
    let mut thread_buffers: BTreeMap<infinity_protocol::ThreadRef, String> = BTreeMap::new();
    let mut thread_tool_call_active: HashSet<infinity_protocol::ThreadRef> = HashSet::new();
    let mut thinking_text_buffer = String::new();
    // Number of root-thread tool calls still awaiting their result; the
    // "waiting for tool call result" spinner text is cleared when it hits 0.
    let mut root_tool_calls_pending: usize = 0;
    // Tab-completion state: (prefix that was typed, current selection index)
    let mut tab_complete: Option<(String, usize)> = None;
    let mut pending_soft_detach: Option<SoftDetachAction> = None;

    draw_viewport(
        &mut viewport,
        &input,
        &session_picker,
        &model_picker,
        &quit_picker,
        &choice_picker,
        &ui_mode,
        spinner_state,
        &thinking_start,
        &model_name,
        &provider_id,
        total_tokens_used,
        context_window,
        &thread_buffers,
        &thinking_text_buffer,
        &tab_complete,
        &thread_id,
    )?;

    // Send the initial message if provided via --message/-m.
    if let Some(text) = initial_message {
        let trimmed = text.trim().to_owned();
        if !trimmed.is_empty() {
            let _ = input_tx.send(trimmed);
        }
    }

    loop {
        tokio::select! {
            biased;

            change = session_rx.recv() => {
                let Some(change) = change else {
                    viewport.print_line_above(Line::from(vec![
                        Span::styled("Connection to daemon dropped unexpectedly, exiting", Style::default().fg(Color::Red)),
                    ]))?;

                    tracing::error!("Session channel closed, exiting");
                    cleanup(viewport.term_mut())?;
                    return Ok(true);
                };

                thread_id = Some(change.session_id.clone());
                total_tokens_used = change.total_tokens_used;
                model_name = change.model_name;
                provider_id = change.provider_id;
                context_window = change.context_window;
                thread_buffers.clear(); // for now, we can't properly restore themn
                set_terminal_title(viewport.term_mut(), change.title.as_deref().unwrap_or(""));
                viewport.print_line_above(Line::from(""))?;
                viewport.print_line_above(Line::from(Span::styled(
                    format!("✦ Loading session — thread {}", change.session_id),
                    Style::default().fg(Color::Cyan),
                )))?;
                draw_viewport(&mut viewport, &input, &session_picker, &model_picker, &quit_picker, &choice_picker, &ui_mode, spinner_state, &thinking_start, &model_name, &provider_id, total_tokens_used, context_window, &thread_buffers, &thinking_text_buffer, &tab_complete, &thread_id)?;
            }

            switched = model_switched_rx.recv() => {
                let Some(switched) = switched else {
                    viewport.print_line_above(Line::from(vec![
                        Span::styled("Connection to daemon dropped unexpectedly, exiting", Style::default().fg(Color::Red)),
                    ]))?;

                    tracing::error!("Model-switched channel closed, exiting");
                    cleanup(viewport.term_mut())?;
                    return Ok(true);
                };

                // Only the currently viewed thread's model is shown in the
                // status line; switches on other threads don't affect it.
                if thread_id.as_ref() == Some(&switched.thread_id) {
                    model_name = switched.model_name;
                    provider_id = switched.provider_id;
                    context_window = switched.context_window;
                    draw_viewport(&mut viewport, &input, &session_picker, &model_picker, &quit_picker, &choice_picker, &ui_mode, spinner_state, &thinking_start, &model_name, &provider_id, total_tokens_used, context_window, &thread_buffers, &thinking_text_buffer, &tab_complete, &thread_id)?;
                }
            }

            updates = sessions_updated_rx.recv() => {
                let Some(updates) = updates else {
                    viewport.print_line_above(Line::from(vec![
                        Span::styled("Connection to daemon dropped unexpectedly, exiting", Style::default().fg(Color::Red)),
                    ]))?;

                    tracing::error!("Sessions-updated channel closed, exiting");
                    cleanup(viewport.term_mut())?;
                    return Ok(true);
                };

                // Update terminal title if the current session's title changed
                if let Some(ref tid) = thread_id
                    && let Some(info) = updates.get(tid)
                        && let Some(ref title) = info.title {
                            set_terminal_title(viewport.term_mut(), title);
                        }

                sessions.extend(updates);

                if let Some(session_picker) = session_picker.as_mut() {
                    let last_picked_id = session_picker.sessions.get(session_picker.selected).map(|s| s.0.clone());

                    let mut all_sessions: Vec<(infinity_protocol::ThreadRef, infinity_protocol::SessionInfo)> = sessions.iter()
                        .map(|(id, info)| (id.clone(), info.clone()))
                        .collect();
                    all_sessions.sort_by(|a, b| b.1.last_updated.cmp(&a.1.last_updated));

                    session_picker.sessions = all_sessions;
                    if let Some(found) = last_picked_id.and_then(|id| session_picker.sessions.iter().position(|s| s.0 == id)) {
                        session_picker.selected = found;
                    }
                }

                draw_viewport(&mut viewport, &input, &session_picker, &model_picker, &quit_picker, &choice_picker, &ui_mode, spinner_state, &thinking_start, &model_name, &provider_id, total_tokens_used, context_window, &thread_buffers, &thinking_text_buffer, &tab_complete, &thread_id)?;
            }

            updated = remotes_updated_rx.recv() => {
                let Some(updated) = updated else {
                    viewport.print_line_above(Line::from(vec![
                        Span::styled("Connection to daemon dropped unexpectedly, exiting", Style::default().fg(Color::Red)),
                    ]))?;

                    tracing::error!("Remotes-updated channel closed, exiting");
                    cleanup(viewport.term_mut())?;
                    return Ok(true);
                };
                // Only affects which models the next `/model` picker lists;
                // an already-open picker keeps its snapshot.
                remotes = updated;
            }

            updated = favorites_updated_rx.recv() => {
                let Some(updated) = updated else {
                    viewport.print_line_above(Line::from(vec![
                        Span::styled("Connection to daemon dropped unexpectedly, exiting", Style::default().fg(Color::Red)),
                    ]))?;

                    tracing::error!("Favorites-updated channel closed, exiting");
                    cleanup(viewport.term_mut())?;
                    return Ok(true);
                };
                favorites = updated.favorite_models;
                if let Some(picker) = model_picker.as_mut() {
                    picker.set_favorites(favorites.clone());
                }
                // A new session would start on the (possibly new) default.
                if thread_id.is_none() && !model_picked {
                    model_name = updated.default_model_name;
                    provider_id = updated.default_provider_id;
                    context_window = updated.default_context_window;
                }
                draw_viewport(&mut viewport, &input, &session_picker, &model_picker, &quit_picker, &choice_picker, &ui_mode, spinner_state, &thinking_start, &model_name, &provider_id, total_tokens_used, context_window, &thread_buffers, &thinking_text_buffer, &tab_complete, &thread_id)?;
            }

            result = detach_result_rx.recv() => {
                let Some(result) = result else {
                    viewport.print_line_above(Line::from(vec![
                        Span::styled("Connection to daemon dropped unexpectedly, exiting", Style::default().fg(Color::Red)),
                    ]))?;

                    tracing::error!("Detach-result channel closed, exiting");
                    cleanup(viewport.term_mut())?;
                    return Ok(true);
                };

                let action = pending_soft_detach.take();
                match (result, action) {
                    (DetachResult::Idle, Some(SoftDetachAction::Quit)) => {
                        cleanup(viewport.term_mut())?;
                        return Ok(true);
                    }
                    (DetachResult::Idle, Some(SoftDetachAction::SwitchSession(target))) => {
                        let _ = load_session_tx.send((target.clone(), false));
                        if target.is_none() {
                            viewport.print_line_above(Line::from(vec![
                                Span::styled(
                                    "✦ Lazily creating a new session",
                                    Style::default().fg(Color::Yellow),
                                ),
                            ]))?;
                            // The lazily-created session has no title yet;
                            // drop the previous session's terminal title.
                            set_terminal_title(viewport.term_mut(), "");
                        }
                        total_tokens_used = 0;
                        thread_buffers.clear();
                        thread_id = None;
                        spinner_state = None;
                        root_tool_calls_pending = 0;
                    }
                    (DetachResult::NotIdle, Some(SoftDetachAction::Quit)) => {
                        quit_picker = Some(QuitPicker::new());
                        ui_mode = UiMode::QuitPicker;
                    }
                    (DetachResult::NotIdle, Some(SoftDetachAction::SwitchSession(target))) => {
                        let _ = load_session_tx.send((target.clone(), false));
                        if target.is_none() {
                            viewport.print_line_above(Line::from(vec![
                                Span::styled(
                                    "✦ Lazily creating a new session",
                                    Style::default().fg(Color::Yellow),
                                ),
                            ]))?;
                            set_terminal_title(viewport.term_mut(), "");
                        }
                        total_tokens_used = 0;
                        thread_buffers.clear();
                        thread_id = None;
                        spinner_state = None;
                        root_tool_calls_pending = 0;
                        ui_mode = UiMode::Normal { choice_focused: false };
                    }
                    _ => {}
                }
                draw_viewport(&mut viewport, &input, &session_picker, &model_picker, &quit_picker, &choice_picker, &ui_mode, spinner_state, &thinking_start, &model_name, &provider_id, total_tokens_used, context_window, &thread_buffers, &thinking_text_buffer, &tab_complete, &thread_id)?;
            }

            evt = display_rx.recv() => {
                let Some((evt_thread_id, evt)) = evt else {
                    if pending_soft_detach.is_none() {
                        viewport.print_line_above(Line::from(vec![
                            Span::styled("Connection to daemon dropped unexpectedly, exiting", Style::default().fg(Color::Red)),
                        ]))?;

                        tracing::error!("Display channel closed, exiting");
                    }
                    cleanup(viewport.term_mut())?;
                    return Ok(true);
                };
                let is_root = evt_thread_id.is_none() || evt_thread_id.as_ref() == thread_id.as_ref();
                // For non-root events, the thread_id is always Some; root
                // events never consult `child_tid`, so a placeholder is fine.
                let child_tid =
                    evt_thread_id.unwrap_or_else(|| infinity_protocol::ThreadRef::local("".into()));
                match evt {
                    DisplayEvent::ThinkingStart => {
                        if is_root {
                            spinner_state = Some(SpinnerState::Thinking);
                            thinking_start = Instant::now();
                            thinking_text_buffer.clear();
                        }
                    }
                    DisplayEvent::ThinkingEnd => {
                        if is_root {
                            thinking_text_buffer.clear();
                        }
                    }
                    DisplayEvent::ThinkingChunk { chunk } => {
                        if is_root {
                            thinking_text_buffer.push_str(&strip_ansi(&chunk));
                        } else {
                            thread_buffers.entry(child_tid).or_default().push_str(&strip_ansi(&chunk));
                        }
                    }
                    DisplayEvent::StartOutput => {
                        if is_root {
                            end_stream(&mut viewport, &mut mid_stream)?;
                            stream_start = true;

                            thinking_text_buffer.clear();
                            root_tool_calls_pending = 0;
                            if matches!(
                                spinner_state,
                                Some(SpinnerState::WaitingToolCall | SpinnerState::Thinking)
                            ) {
                                spinner_state = Some(SpinnerState::Thinking);
                            } else {
                                spinner_state = Some(SpinnerState::LoadingContext);
                            }
                            thinking_start = Instant::now();
                        } else {
                            thread_buffers.entry(child_tid).or_default();
                        }
                    }
                    DisplayEvent::TextChunk {
                        chunk
                    } => {
                        if is_root {
                            if spinner_state.is_none() {
                                thinking_start = Instant::now();
                            }

                            spinner_state = Some(SpinnerState::Thinking);

                            let chunk = strip_ansi(&chunk);
                            let chunk = if stream_start {
                                stream_start = false;
                                chunk.trim_start()
                            } else {
                                &chunk
                            };

                            if !chunk.is_empty() {
                                let first_chunk = !mid_stream;
                                mid_stream = true;
                                let sanitized = chunk.replace('\n', "\r\n");
                                viewport.print_above(|w| {
                                    if first_chunk {
                                        write!(w, "\r\n")?;
                                    }
                                    write!(w, "{}", sanitized)
                                })?;
                            }
                        } else {
                            thread_buffers.entry(child_tid).or_default().push_str(&strip_ansi(&chunk));
                        }
                    }
                    DisplayEvent::ResponseDone(usage) => {
                        if is_root {
                            // Only update the counter when the response actually
                            // reports usage: a usage-less ResponseDone (e.g. the
                            // marker appended after a session replay, or a provider
                            // that omitted usage metadata) must not reset the
                            // context indicator to zero.
                            if let Some(u) = usage {
                                total_tokens_used = u.total_tokens as usize;
                            }
                            if spinner_state != Some(SpinnerState::WaitingToolCall) {
                                spinner_state = None;
                            }
                        } else if !thread_tool_call_active.contains(&child_tid) {
                                thread_buffers.remove(&child_tid);
                            }
                    }
                    DisplayEvent::ToolCall { name, args, display_as } => {
                        end_stream(&mut viewport, &mut mid_stream)?;
                        thinking_text_buffer.clear();

                        let display_text = display_as
                            .unwrap_or_else(|| format!("{}({})", name, args));
                        let display_text = strip_ansi(&display_text);

                        if is_root {
                            spinner_state = Some(SpinnerState::WaitingToolCall);
                            thinking_text_buffer.push_str("waiting for tool call result");
                            root_tool_calls_pending += 1;
                            thinking_start = Instant::now();
                            viewport.print_line_above(Line::from(vec![
                                Span::styled(format!("◆ {}", display_text), Style::default().fg(Color::Blue)),
                            ]))?;
                            mid_stream = true;
                        } else {
                            *thread_buffers.entry(child_tid.clone()).or_default() = format!("\n◆ {}", display_text);

                            if name != "close_thread" { // never gets a response
                                thread_tool_call_active.insert(child_tid);
                            } else {
                                thread_buffers.remove(&child_tid);
                            }
                        }
                    }
                    DisplayEvent::ToolResult { segments } => {
                        if is_root {
                            // The result arrived: once no more tool calls are
                            // pending, stop showing "waiting for tool call
                            // result" and switch the spinner back to thinking
                            // (the model immediately continues its turn).
                            root_tool_calls_pending = root_tool_calls_pending.saturating_sub(1);
                            if root_tool_calls_pending == 0
                                && spinner_state == Some(SpinnerState::WaitingToolCall)
                            {
                                spinner_state = Some(SpinnerState::Thinking);
                                thinking_text_buffer.clear();
                                thinking_start = Instant::now();
                            }
                            // Find the first supported segment type.
                            // Terminal supports both "text" and "diff";
                            // unsupported types (e.g. "image") are skipped.
                            let first = segments.iter().find(|s| {
                                matches!(
                                    s,
                                    rap_protocol::DisplaySegment::Text(_)
                                        | rap_protocol::DisplaySegment::Diff(_)
                                )
                            });
                            match first {
                                Some(rap_protocol::DisplaySegment::Diff(diff)) => {
                                    mid_stream = false;
                                    viewport.print_spans_above(Line::from(vec![
                                        Span::styled(" ✓", Style::default().fg(Color::Green)),
                                    ]))?;
                                    let patch = strip_ansi(&diff.patch);
                                    let lines: Vec<&str> = patch.lines().collect();
                                    print_continuation_lines(
                                        &mut viewport,
                                        &lines,
                                        2,
                                        Style::default().fg(Color::DarkGray),
                                    )?;
                                    viewport.print_line_above(Line::from(vec![]))?;
                                }
                                Some(rap_protocol::DisplaySegment::Text(t)) => {
                                    let t = strip_ansi(t);
                                    let lines: Vec<&str> = t.lines().collect();
                                    if lines.len() <= 1 {
                                        let first = lines.first().copied().unwrap_or("");
                                        viewport.print_spans_above(Line::from(vec![
                                            Span::styled(format!(" ✓ {}", first), Style::default().fg(Color::Green)),
                                        ]))?;
                                        mid_stream = false;
                                    } else {
                                        mid_stream = false;
                                        let first_line = lines.first().copied().unwrap_or("");
                                        viewport.print_line_above(Line::from(vec![
                                            Span::styled("✓ ", Style::default().fg(Color::Green)),
                                            Span::styled(first_line.to_owned(), Style::default().fg(Color::DarkGray)),
                                        ]))?;
                                        print_continuation_lines(
                                            &mut viewport,
                                            &lines[1..],
                                            2,
                                            Style::default().fg(Color::DarkGray),
                                        )?;
                                        viewport.print_line_above(Line::from(vec![]))?;
                                    }
                                }
                                // No text/diff segment. If an image segment is
                                // present, say so (the terminal can't render
                                // images); otherwise just a bare checkmark.
                                _ => {
                                    let has_image = segments.iter().any(|s| {
                                        matches!(s, rap_protocol::DisplaySegment::Image(_))
                                    });
                                    let line = if has_image {
                                        Line::from(vec![Span::styled(
                                            " ✓ [image — not displayable in terminal]",
                                            Style::default().fg(Color::Green),
                                        )])
                                    } else {
                                        Line::from(vec![Span::styled(
                                            " ✓",
                                            Style::default().fg(Color::Green),
                                        )])
                                    };
                                    viewport.print_spans_above(line)?;
                                    mid_stream = false;
                                }
                            }
                        } else {
                            thread_tool_call_active.remove(&child_tid);
                        }
                    }
                    DisplayEvent::Info(text) => {
                        end_stream(&mut viewport, &mut mid_stream)?;
                        // Print each line separately: ratatui `Line` drops
                        // embedded newlines, and raw LF would not return the
                        // cursor to column 0 in raw mode anyway.
                        let text = strip_ansi(&text);
                        for line in text.lines() {
                            viewport.print_line_above(Line::from(line.to_owned()))?;
                        }
                    }
                    DisplayEvent::CompactionApplied => {
                        if is_root {
                            end_stream(&mut viewport, &mut mid_stream)?;
                            viewport.print_line_above(Line::from(vec![
                                Span::styled("✦ Compaction applied", Style::default().fg(Color::Magenta)),
                            ]))?;
                            // The pre-compaction usage is stale; reset the
                            // context indicator until the next response
                            // reports fresh usage.
                            total_tokens_used = 0;
                        }
                    }
                    DisplayEvent::UserInput(text) => {
                        let sanitized = strip_ansi(&text).replace('\n', "\r\n");
                        end_stream(&mut viewport, &mut mid_stream)?;
                        viewport.print_line_above(Line::from(vec![
                            Span::styled(format!("> {}", sanitized), Style::default().add_modifier(Modifier::BOLD)),
                        ]))?;

                        spinner_state = Some(SpinnerState::LoadingContext);
                        thinking_start = Instant::now();
                        stream_start = true; // any new assistant output is a start
                    }
                    DisplayEvent::SubscriptionEvent { name, text } => {
                        end_stream(&mut viewport, &mut mid_stream)?;
                        let pfx = if !is_root {
                            let rendered = child_tid.to_string();
                            format!("[{}] ", &rendered[..rendered.floor_char_boundary(8)])
                        } else {
                            String::new()
                        };
                        let name = strip_ansi(&name);
                        let text = strip_ansi(&text);
                        let lines: Vec<&str> = text.lines().collect();
                        if lines.len() <= 1 {
                            // Single line: print inline
                            let first = lines.first().copied().unwrap_or("");
                            viewport.print_line_above(Line::from(vec![
                                Span::raw(pfx),
                                Span::styled(format!("⚡{}: ", name), Style::default().fg(Color::Indexed(208))),
                                Span::styled(first.to_owned(), Style::default().fg(Color::DarkGray)),
                            ]))?;
                        } else {
                            // Multi line: print header, then all lines from next line
                            viewport.print_line_above(Line::from(vec![
                                Span::raw(pfx),
                                Span::styled(format!("⚡{}:", name), Style::default().fg(Color::Indexed(208))),
                            ]))?;
                            print_continuation_lines(
                                &mut viewport,
                                &lines,
                                2,
                                Style::default().fg(Color::DarkGray),
                            )?;
                        }

                        spinner_state = Some(SpinnerState::LoadingContext);
                        thinking_start = Instant::now();
                    }
                    DisplayEvent::OAuthRequired { auth_url } => {
                        end_stream(&mut viewport, &mut mid_stream)?;
                        // Two separate prints: a raw LF inside a span would
                        // not return to column 0 in raw mode (staircase).
                        viewport.print_line_above(Line::from(vec![Span::styled(
                            "OAuth required — open this URL:",
                            Style::default().fg(Color::Yellow),
                        )]))?;
                        viewport.print_line_above(Line::from(vec![Span::styled(
                            format!("  {}", auth_url),
                            Style::default().fg(Color::Yellow),
                        )]))?;
                    }
                    DisplayEvent::UserChoiceRequired { id, prompt, choices, default, .. } => {
                        choice_queue.push_back(PendingChoice { id, prompt, choices, default });
                        // Show the first queued choice if no picker is active
                        if choice_picker.is_none()
                            && let Some(pending) = choice_queue.front() {
                                choice_picker = Some(ChoicePicker::new(pending.prompt.clone(), pending.choices.clone(), pending.default));
                                ui_mode = UiMode::Normal { choice_focused: true };
                            }
                    }
                    DisplayEvent::UserChoiceComplete { choice_id } => {
                        let was_front = choice_queue.front().is_some_and(|c| c.id == choice_id);
                        choice_queue.retain(|c| c.id != choice_id);
                        if was_front && choice_picker.is_some() {
                            if let Some(next) = choice_queue.front() {
                                choice_picker = Some(ChoicePicker::new(next.prompt.clone(), next.choices.clone(), next.default));
                                ui_mode = UiMode::Normal { choice_focused: true };
                            } else {
                                choice_picker = None;
                                ui_mode = UiMode::Normal { choice_focused: false };
                            }
                        }
                    }
                }
                draw_viewport(&mut viewport, &input, &session_picker, &model_picker, &quit_picker, &choice_picker, &ui_mode, spinner_state, &thinking_start, &model_name, &provider_id, total_tokens_used, context_window, &thread_buffers, &thinking_text_buffer, &tab_complete, &thread_id)?;
            }

            _ = events.wait_for_event() => {
                let mut got_resize = false;
                let mut any_change = false;
                while let Some(event) = events.try_read_event()? {
                    any_change = true;
                    if got_resize {
                        if matches!(event, Event::Resize(_, _)) {
                            continue;
                        } else {
                            viewport.handle_resize()?;
                            got_resize = false;
                        }
                    }

                    match event {
                        Event::Resize(_, _) => {
                            got_resize = true;
                        }
                        Event::Paste(text) => {
                            if matches!(ui_mode, UiMode::Normal { .. }) {
                                input.insert_str(&text);
                            }
                        }
                        Event::Key(key) => {
                            // Route keystrokes based on the current UI mode.
                            match ui_mode {
                                UiMode::SessionPicker => {
                                    if let Some(ref mut picker) = session_picker {
                                        picker.handle_keystroke(key);
                                        // Check if the picker produced a result.
                                        if let Some(result) = picker.take_result() {
                                            match result {
                                                SessionPickerResult::Selected(session_id) => {
                                                    if thread_id.is_some() {
                                                        pending_soft_detach = Some(SoftDetachAction::SwitchSession(Some(session_id)));
                                                        let _ = soft_detach_tx.send(());
                                                    } else {
                                                        let _ = load_session_tx.send((Some(session_id), false));
                                                    }
                                                }
                                                SessionPickerResult::Cancelled => {
                                                    ui_mode = UiMode::Normal { choice_focused: false };
                                                }
                                            }
                                            session_picker = None;
                                            if ui_mode == UiMode::SessionPicker {
                                                ui_mode = UiMode::Normal { choice_focused: false };
                                            }
                                        }
                                    }
                                }
                                UiMode::ModelPicker => {
                                    if let Some(ref mut picker) = model_picker {
                                        picker.handle_keystroke(key);
                                        if let Some(changed) = picker.take_favorites_change() {
                                            favorites = changed.clone();
                                            let _ = favorites_tx.send(changed);
                                        }
                                        if let Some(result) = picker.take_result() {
                                            match result {
                                                ModelPickerResult::Selected(entry) => {
                                                    model_picked = true;
                                                    model_name = entry.display_name.clone();
                                                    provider_id = entry.provider_id.clone();
                                                    context_window = entry.context_window;
                                                    let _ = model_switch_tx.send(infinity_protocol::ModelRef {
                                                        provider_id: entry.provider_id,
                                                        model_id: entry.model_id,
                                                    });
                                                    viewport.print_line_above(Line::from(vec![
                                                        Span::styled(
                                                            format!("✦ Switched to model: {model_name}"),
                                                            Style::default().fg(Color::Yellow),
                                                        ),
                                                    ]))?;
                                                }
                                                ModelPickerResult::Cancelled => {}
                                            }
                                            model_picker = None;
                                            ui_mode = UiMode::Normal { choice_focused: false };
                                        }
                                    }
                                }
                                UiMode::QuitPicker => {
                                    if let Some(ref mut picker) = quit_picker {
                                        picker.handle_keystroke(key);
                                        if let Some(result) = picker.take_result() {
                                            quit_picker = None;
                                            match result {
                                                QuitPickerResult::ShutDown => {
                                                    cleanup(viewport.term_mut())?;
                                                    return Ok(false);
                                                }
                                                QuitPickerResult::KeepRunning => {
                                                    cleanup(viewport.term_mut())?;
                                                    return Ok(true);
                                                }
                                                QuitPickerResult::Cancelled => {
                                                    ui_mode = UiMode::Normal { choice_focused: false };
                                                }
                                            }
                                        }
                                    }
                                }
                                UiMode::Normal { choice_focused: cf } => {
                                    // Route to choice picker when it has focus.
                                    if cf && choice_picker.is_some() {
                                        let picker = choice_picker.as_mut().expect("bug: choice_focused but no picker");
                                        let kr = picker.handle_keystroke(key);
                                        if matches!(kr, KeyResult::NotCaptured) {
                                            // Down past last choice → move focus to input
                                            ui_mode = UiMode::Normal { choice_focused: false };
                                        }
                                        if let Some(result) = picker.take_result() {
                                            let ChoicePickerResult::Selected(idx) = result;
                                            if let Some(pending) = choice_queue.pop_front() {
                                                let _ = choice_answered_tx.send((pending.id, idx));
                                            }
                                            choice_picker = None;
                                            if let Some(next) = choice_queue.front() {
                                                choice_picker = Some(ChoicePicker::new(next.prompt.clone(), next.choices.clone(), next.default));
                                                ui_mode = UiMode::Normal { choice_focused: true };
                                            } else {
                                                ui_mode = UiMode::Normal { choice_focused: false };
                                            }
                                        }
                                    } else {
                                    // Handle Tab for autocomplete cycling.
                                    if key.code == KeyCode::Tab {
                                        let prefix = tab_complete.as_ref().map(|(p, _)| p.clone())
                                            .unwrap_or_else(|| input.text().trim().to_owned());
                                        if prefix.starts_with('/') && !prefix.contains(' ') && !prefix.is_empty() {
                                            let matches: Vec<&str> = SLASH_COMMANDS
                                                .iter()
                                                .filter(|(cmd, _)| cmd.starts_with(&prefix))
                                                .map(|(cmd, _)| *cmd)
                                                .collect();
                                            if !matches.is_empty() {
                                                let idx = tab_complete.as_ref().map(|(_, i)| (i + 1) % matches.len()).unwrap_or(0);
                                                input.set_text(matches[idx]);
                                                tab_complete = Some((prefix, idx));
                                            }
                                        }
                                    } else {
                                    // Let the input area handle the keystroke first.
                                    let captured = input.handle_keystroke(key);
                                    if matches!(captured, KeyResult::Captured) {
                                        tab_complete = None;
                                    }
                                    if matches!(captured, KeyResult::NotCaptured) {
                                        // Up at top of input → shift focus to choice picker
                                        if key.code == KeyCode::Up && choice_picker.is_some() {
                                            ui_mode = UiMode::Normal { choice_focused: true };
                                        } else {
                                        // Map both Ctrl shortcuts and slash commands to a
                                        // canonical command, then handle in one place.
                                        let (command, user_text): (Option<&str>, Option<String>) = match (key.code, key.modifiers) {
                                            (KeyCode::Char('c') | KeyCode::Char('d'), m) if m.contains(KeyModifiers::CONTROL) => (Some("/quit"), None),
                                            (KeyCode::Char('h'), m) if m.contains(KeyModifiers::CONTROL) => (Some("/help"), None),
                                            (KeyCode::Char('l'), m) if m.contains(KeyModifiers::CONTROL) => (Some("/load"), None),
                                            (KeyCode::Char('m'), m) if m.contains(KeyModifiers::CONTROL) => (Some("/model"), None),
                                            (KeyCode::Char('n'), m) if m.contains(KeyModifiers::CONTROL) => (Some("/new"), None),
                                            (KeyCode::Char('s'), m) if m.contains(KeyModifiers::CONTROL) => (Some("/stop"), None),
                                            (KeyCode::Enter, _) if !input.is_empty() => {
                                                tab_complete = None;
                                                let trimmed = input.take_text().trim().to_owned();
                                                match trimmed.as_str() {
                                                    "/help" | "/h" => (Some("/help"), None),
                                                    "/quit" | "/exit" | "/q" => (Some("/quit"), None),
                                                    "/new" | "/n" => (Some("/new"), None),
                                                    "/load" | "/l" => (Some("/load"), None),
                                                    "/model" | "/m" => (Some("/model"), None),
                                                    "/compact" => (Some("/compact"), None),
                                                    "/stop" | "/s" => (Some("/stop"), None),
                                                    "/archive" | "/a" => (Some("/archive"), None),
                                                    _ => (None, Some(trimmed)),
                                                }
                                            }
                                            _ => (None, None),
                                        };

                                        match command {
                                            Some("/help") => {
                                                show_help(&mut viewport)?;
                                            }
                                            Some("/quit") => {
                                                if thread_id.is_some() {
                                                    pending_soft_detach = Some(SoftDetachAction::Quit);
                                                    let _ = soft_detach_tx.send(());
                                                } else {
                                                    cleanup(viewport.term_mut())?;
                                                    return Ok(true);
                                                }
                                            }
                                            Some("/new") => {
                                                if thread_id.is_some() {
                                                    pending_soft_detach = Some(SoftDetachAction::SwitchSession(None));
                                                    let _ = soft_detach_tx.send(());
                                                } else {
                                                    let _ = load_session_tx.send((None, false));
                                                    viewport.print_line_above(Line::from(vec![
                                                        Span::styled(
                                                            "✦ Lazily creating a new session",
                                                            Style::default().fg(Color::Yellow),
                                                        ),
                                                    ]))?;
                                                    total_tokens_used = 0;
                                                    thread_buffers.clear();
                                                    thread_id = None;
                                                    spinner_state = None;
                                                    root_tool_calls_pending = 0;
                                                }
                                            }
                                            Some("/load") => {
                                                let mut all_sessions: Vec<(infinity_protocol::ThreadRef, infinity_protocol::SessionInfo)> = sessions.iter()
                                                    .filter(|(_, info)| info.status != infinity_protocol::SessionStatus::Archived)
                                                    .map(|(id, info)| (id.clone(), info.clone()))
                                                    .collect();
                                                all_sessions.sort_by(|a, b| b.1.last_updated.cmp(&a.1.last_updated));
                                                session_picker = Some(SessionPicker::new(all_sessions, thread_id.clone()));
                                                ui_mode = UiMode::SessionPicker;
                                            }
                                            Some("/model") => {
                                                // List the models of the daemon hosting the
                                                // current session: a remote daemon may have a
                                                // different catalog than the local one.
                                                let models = match thread_id.as_ref().and_then(|t| t.remote.as_ref()) {
                                                    Some(remote_name) => {
                                                        use infinity_protocol::RemoteStatus;
                                                        let status = remotes.iter()
                                                            .find(|r| &r.name == remote_name)
                                                            .map(|r| &r.status);
                                                        let unavailable = match status {
                                                            Some(RemoteStatus::Connected { available_models, failed_providers }) => {
                                                                for failure in failed_providers {
                                                                    viewport.print_line_above(Line::from(vec![
                                                                        Span::styled(
                                                                            format!(
                                                                                "✦ Provider '{}' on remote '{remote_name}' is unavailable: {}",
                                                                                failure.provider_id, failure.error
                                                                            ),
                                                                            Style::default().fg(Color::Yellow),
                                                                        ),
                                                                    ]))?;
                                                                }
                                                                Ok(available_models.clone())
                                                            }
                                                            Some(RemoteStatus::Connecting) => Err("still connecting".to_owned()),
                                                            Some(RemoteStatus::Disconnected { reason }) => Err(format!("disconnected: {reason}")),
                                                            None => Err("unknown remote".to_owned()),
                                                        };
                                                        match unavailable {
                                                            Ok(models) => models,
                                                            Err(why) => {
                                                                viewport.print_line_above(Line::from(vec![
                                                                    Span::styled(
                                                                        format!("✦ Cannot list models for remote '{remote_name}': {why}"),
                                                                        Style::default().fg(Color::Yellow),
                                                                    ),
                                                                ]))?;
                                                                Vec::new()
                                                            }
                                                        }
                                                    }
                                                    None => available_models.clone(),
                                                };
                                                if !models.is_empty() {
                                                    model_picker = Some(ModelPicker::new(models, favorites.clone()));
                                                    ui_mode = UiMode::ModelPicker;
                                                }
                                            }
                                            Some("/compact") => {
                                                let _ = input_tx.send("__compact__".to_owned());
                                                viewport.print_line_above(Line::from(vec![
                                                    Span::styled("✦ Compaction triggered", Style::default().fg(Color::Yellow)),
                                                ]))?;
                                            }
                                            Some("/stop") => {
                                                if thread_id.is_some() {
                                                    let _ = load_session_tx.send((None, true));
                                                    viewport.print_line_above(Line::from(vec![
                                                        Span::styled("✦ Agent stopped — send a message to resume", Style::default().fg(Color::Yellow)),
                                                    ]))?;
                                                    thread_buffers.clear();
                                                    spinner_state = None;
                                                    root_tool_calls_pending = 0;
                                                } else {
                                                    viewport.print_line_above(Line::from(vec![
                                                        Span::styled("No active session to stop", Style::default().fg(Color::DarkGray)),
                                                    ]))?;
                                                }
                                            }
                                            Some("/archive") => {
                                                if thread_id.is_some() {
                                                    let _ = input_tx.send("__archive__".to_owned());
                                                    viewport.print_line_above(Line::from(vec![
                                                        Span::styled("✦ Session archived", Style::default().fg(Color::Yellow)),
                                                    ]))?;
                                                    total_tokens_used = 0;
                                                    thread_buffers.clear();
                                                    thread_id = None;
                                                    spinner_state = None;
                                                    root_tool_calls_pending = 0;
                                                    set_terminal_title(viewport.term_mut(), "");
                                                } else {
                                                    viewport.print_line_above(Line::from(vec![
                                                        Span::styled("No active session to archive", Style::default().fg(Color::DarkGray)),
                                                    ]))?;
                                                }
                                            }
                                            _ => {
                                                if let Some(trimmed) = user_text {
                                                    let _ = input_tx.send(trimmed);
                                                }
                                            }
                                        }
                                        } // else (not Up→choice)
                                    }
                                    }
                                    } // else (input focused)
                                }
                            }
                        }
                        _ => {}
                    }
                }

                if got_resize {
                    viewport.handle_resize()?;
                }

                if got_resize || any_change || spinner_state.is_some() || ui_mode == UiMode::SessionPicker {
                    draw_viewport(&mut viewport, &input, &session_picker, &model_picker, &quit_picker, &choice_picker, &ui_mode, spinner_state, &thinking_start, &model_name, &provider_id, total_tokens_used, context_window, &thread_buffers, &thinking_text_buffer, &tab_complete, &thread_id)?;
                }
            }
        }
    }
}

// ── Scroll-region helpers ───────────────────────────────────────────────────

/// Print continuation lines with consistent indentation and diff-aware coloring.
fn print_continuation_lines<T: TermOut>(
    viewport: &mut InlineViewport<T>,
    lines: &[&str],
    indent: usize,
    base_style: Style,
) -> Result<(), BoxError> {
    for line in lines {
        let style = if line.starts_with('-') {
            Style::default().fg(Color::Red)
        } else if line.starts_with('+') {
            Style::default().fg(Color::Green)
        } else if line.starts_with("@@") {
            Style::default().fg(Color::Cyan)
        } else {
            base_style
        };
        viewport.print_line_above(Line::from(vec![
            Span::raw(" ".repeat(indent)),
            Span::styled(line.to_string(), style),
        ]))?;
    }
    Ok(())
}

fn end_stream<T: TermOut>(
    viewport: &mut InlineViewport<T>,
    mid_stream: &mut bool,
) -> Result<(), BoxError> {
    if *mid_stream {
        viewport.print_above(|w| write!(w, "\r\n"))?;
        *mid_stream = false;
    }
    Ok(())
}

fn show_help<T: TermOut>(viewport: &mut InlineViewport<T>) -> Result<(), BoxError> {
    const W: usize = 55;
    // Clamp the box to the terminal width so the rows don't wrap (wrapped
    // box rows corrupt the scroll region on narrow terminals).
    let width = viewport.area().width as usize;
    let w = W.min(width.saturating_sub(2)).max(1);
    let bar: String = "─".repeat(w);
    let rows = [
        "",
        "  Slash Commands",
        "    /help, /h          Show this help",
        "    /quit, /q          Exit",
        "    /new, /n           New session",
        "    /load, /l          Load session",
        "    /model, /m         Switch model",
        "    /compact           Trigger compaction",
        "    /stop, /s          Stop agent",
        "    /archive, /a       Archive session",
        "",
        "  Keyboard Shortcuts",
        "    Ctrl+C / Ctrl+D    Exit",
        "    Ctrl+N             New session",
        "    Ctrl+L             Load session",
        "    Ctrl+M             Switch model",
        "    Ctrl+S             Stop agent",
        "    Ctrl+H             Show this help",
        "    Enter              Send message",
        "",
        "  Model Picker",
        "    f                  Toggle favorite",
        "    Shift+Up / Down    Reorder favorites",
        "    (the first favorite is the default)",
        "",
        "  Editing",
        "    Alt+Enter/Ctrl+J   Insert newline",
        "    Up / Down          Move cursor up/down a line",
        "    Ctrl+A / Ctrl+E    Move to line start/end",
        "    Alt+Left / Alt+B   Move word left",
        "    Alt+Right / Alt+F  Move word right",
        "    Alt+Backspace      Delete word left",
        "    Ctrl+C             Clear input (non-empty)",
        "",
    ];
    let mut help: Vec<String> = Vec::new();
    help.push(format!("╭{bar}╮"));
    for row in rows {
        // Truncate rows that don't fit the clamped width.
        let truncated: String = row.chars().take(w).collect();
        help.push(format!("│{:<w$}│", truncated));
    }
    help.push(format!("╰{bar}╯"));
    for line in &help {
        viewport.print_line_above(Line::from(vec![Span::styled(
            line.clone(),
            Style::default().fg(Color::Cyan),
        )]))?;
    }
    Ok(())
}

// ── Viewport drawing ────────────────────────────────────────────────────────

#[expect(clippy::too_many_arguments, reason = "complex rendering logic")]
fn draw_viewport<T: TermOut>(
    viewport: &mut InlineViewport<T>,
    input: &TextInput,
    session_picker: &Option<SessionPicker>,
    model_picker: &Option<ModelPicker>,
    quit_picker: &Option<QuitPicker>,
    choice_picker: &Option<ChoicePicker>,
    ui_mode: &UiMode,
    spinner_state: Option<SpinnerState>,
    thinking_start: &Instant,
    model_name: &str,
    provider_id: &str,
    total_tokens_used: usize,
    context_window: usize,
    thread_buffers: &BTreeMap<infinity_protocol::ThreadRef, String>,
    thinking_text: &str,
    tab_complete: &Option<(String, usize)>,
    thread_id: &Option<infinity_protocol::ThreadRef>,
) -> Result<(), BoxError> {
    let max_context = context_window;
    let current_width = viewport.area().width;
    let thread_rows = thread_buffers.len() as u16;
    let choice_focused = matches!(
        ui_mode,
        UiMode::Normal {
            choice_focused: true
        }
    );

    // Determine status bar text based on mode.
    let pct = if max_context > 0 {
        ((total_tokens_used as f64 / max_context as f64) * 100.0).min(100.0)
    } else {
        0.0
    };
    let status_right = format!(
        "{}: {} \u{00b7} {:.0}% context",
        provider_id, model_name, pct
    );
    let status_left = match ui_mode {
        UiMode::SessionPicker | UiMode::ModelPicker | UiMode::QuitPicker => {
            "↑↓ navigate  enter select  esc cancel".to_owned()
        }
        UiMode::Normal { .. } if choice_picker.is_some() => {
            "↑↓ navigate  enter select  esc default".to_owned()
        }
        UiMode::Normal { .. } => {
            if let Some(tid) = thread_id {
                let tid = tid.to_string();
                let short_id = &tid[..tid.floor_char_boundary(8)];
                format!("{} | /help for commands", short_id)
            } else {
                "/help for commands".to_owned()
            }
        }
    };

    // Snapshot thread lines for the closure.
    let thread_lines: Vec<Line<'_>> = thread_buffers
        .iter()
        .map(|(id, buf)| {
            let prefix_len = unicode_width::UnicodeWidthStr::width(id.to_string().as_str()) + 1;
            let avail = (current_width as usize).saturating_sub(prefix_len);
            let tail = wrap_tail(buf, avail);
            Line::from(vec![
                Span::styled(
                    format!("{} ", id),
                    Style::default().fg(Color::Rgb(130, 90, 200)),
                ),
                Span::styled(tail, Style::default().fg(Color::DarkGray)),
            ])
        })
        .collect();

    // Compute desired height based on mode.
    let choice_height = choice_picker
        .as_ref()
        .map(|p| p.preferred_height())
        .unwrap_or(0);
    let (content_height, is_picker) = match ui_mode {
        UiMode::SessionPicker => {
            let picker_height = session_picker
                .as_ref()
                .map(|p| p.preferred_height())
                .unwrap_or(1);
            (picker_height, true)
        }
        UiMode::ModelPicker => {
            let picker_height = model_picker
                .as_ref()
                .map(|p| p.preferred_height())
                .unwrap_or(1);
            (picker_height, true)
        }
        UiMode::QuitPicker => {
            let picker_height = quit_picker
                .as_ref()
                .map(|p| p.preferred_height())
                .unwrap_or(1);
            (picker_height, true)
        }
        UiMode::Normal { .. } => (choice_height + input.preferred_height(current_width), false),
    };

    // Compute autocomplete hints for slash commands.
    let (autocomplete, ac_selected): (Vec<(&str, &str)>, Option<usize>) =
        if matches!(ui_mode, UiMode::Normal { .. }) {
            let prefix = tab_complete
                .as_ref()
                .map(|(p, _)| p.as_str())
                .unwrap_or_else(|| input.text().trim());
            if prefix.starts_with('/') && !prefix.contains(' ') && !prefix.is_empty() {
                let matches: Vec<(&str, &str)> = SLASH_COMMANDS
                    .iter()
                    .filter(|(cmd, _)| cmd.starts_with(prefix))
                    .copied()
                    .collect();
                let sel = tab_complete.as_ref().map(|(_, i)| *i);
                (matches, sel)
            } else {
                (Vec::new(), None)
            }
        } else {
            (Vec::new(), None)
        };
    // Layout autocomplete as a table: multiple columns per row.
    const AC_COL_WIDTH: usize = 30; // fixed width per command cell
    let ac_cols = (current_width as usize / AC_COL_WIDTH).max(1);
    let ac_data_rows = autocomplete.len().div_ceil(ac_cols);
    let autocomplete_rows = if autocomplete.is_empty() {
        0u16
    } else {
        ac_data_rows as u16 + 1
    }; // +1 for blank line

    let mut desired_lines = 1 + thread_rows + 1 + autocomplete_rows + content_height + 1; // gap + threads + border + autocomplete + content + status
    if spinner_state.is_some() {
        desired_lines += 1;
    }

    viewport.draw(desired_lines, |frame| {
        let area = frame.area();

        // The viewport may be clamped shorter than desired on tiny terminals;
        // shed the decorative rows (gap, then spinner, then border) before
        // letting the layout squeeze the input or status rows.
        let needed = 1
            + u16::from(spinner_state.is_some())
            + thread_rows
            + 1
            + autocomplete_rows
            + content_height
            + 1;
        let mut deficit = needed.saturating_sub(area.height);
        let mut show_gap = true;
        let mut show_spinner = spinner_state.is_some();
        let mut show_border = true;
        if deficit > 0 {
            show_gap = false;
            deficit -= 1;
        }
        if deficit > 0 && show_spinner {
            show_spinner = false;
            deficit -= 1;
        }
        if deficit > 0 {
            show_border = false;
        }

        // Build constraints dynamically
        let mut constraints: Vec<Constraint> = Vec::new();
        if show_gap {
            constraints.push(Constraint::Length(1));
        }
        if show_spinner {
            constraints.push(Constraint::Length(1));
        }
        if thread_rows > 0 {
            constraints.push(Constraint::Length(thread_rows));
        }
        if show_border {
            constraints.push(Constraint::Length(1)); // border
        }
        if autocomplete_rows > 0 {
            constraints.push(Constraint::Length(autocomplete_rows));
        }
        constraints.push(Constraint::Min(1)); // content (input or picker)
        constraints.push(Constraint::Length(1)); // status

        let areas = Layout::vertical(constraints).split(area);
        let mut idx = usize::from(show_gap); // skip gap

        // Thinking bar
        if show_spinner {
            render_thinking_bar(
                frame,
                areas[idx],
                thinking_start,
                thinking_text,
                spinner_state.expect("bug: show_spinner implies spinner_state"),
            );
            idx += 1;
        }

        // Thread rows
        if thread_rows > 0 {
            let threads_area = areas[idx];
            idx += 1;
            for (i, line) in thread_lines.iter().enumerate() {
                if (i as u16) < threads_area.height {
                    let row = ratatui::layout::Rect {
                        x: threads_area.x,
                        y: threads_area.y + i as u16,
                        width: threads_area.width,
                        height: 1,
                    };
                    frame.render_widget(line.clone(), row);
                }
            }
        }

        // Border (titled with the favorites key hint in the model picker)
        if show_border {
            let mut border = Block::default().borders(Borders::TOP);
            if matches!(ui_mode, UiMode::ModelPicker) {
                border = border.title(Span::styled(
                    crate::model_picker::FAVORITES_HINT,
                    Style::default().fg(Color::DarkGray),
                ));
            }
            frame.render_widget(border, areas[idx]);
            idx += 1;
        }

        // Autocomplete hints (table layout)
        if autocomplete_rows > 0 {
            let ac_area = areas[idx];
            idx += 1;
            for row_i in 0..ac_data_rows {
                if (row_i as u16) >= ac_area.height {
                    break;
                }
                let rect = ratatui::layout::Rect {
                    x: ac_area.x,
                    y: ac_area.y + row_i as u16,
                    width: ac_area.width,
                    height: 1,
                };
                let mut spans = Vec::new();
                for col_i in 0..ac_cols {
                    let entry_idx = row_i * ac_cols + col_i;
                    if entry_idx >= autocomplete.len() {
                        break;
                    }
                    let (cmd, desc) = autocomplete[entry_idx];
                    let selected = ac_selected == Some(entry_idx);
                    let cmd_w = 10;
                    let desc_w = AC_COL_WIDTH - cmd_w;
                    let cmd_style = if selected {
                        Style::default()
                            .fg(Color::Yellow)
                            .bg(Color::DarkGray)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(Color::Cyan)
                    };
                    let desc_style = if selected {
                        Style::default().fg(Color::White).bg(Color::DarkGray)
                    } else {
                        Style::default().fg(Color::DarkGray)
                    };
                    spans.push(Span::styled(format!("{:<cmd_w$}", cmd), cmd_style));
                    spans.push(Span::styled(format!("{:<desc_w$}", desc), desc_style));
                }
                frame.render_widget(Line::from(spans), rect);
            }
            // blank line is the last row of ac_area, left empty
        }

        // Content area — either session picker, model picker, quit picker, or choice+input
        if is_picker {
            if let Some(picker) = session_picker {
                frame.render_widget(SessionPickerWidget::new(picker), areas[idx]);
            } else if let Some(picker) = model_picker {
                frame.render_widget(ModelPickerWidget::new(picker), areas[idx]);
            } else if let Some(picker) = quit_picker {
                frame.render_widget(QuitPickerWidget::new(picker), areas[idx]);
            }
            // No cursor in picker mode
        } else if choice_height > 0 {
            // Split content area: choice picker on top, input below
            let content_area = areas[idx];
            let splits = Layout::vertical([Constraint::Length(choice_height), Constraint::Min(1)])
                .split(content_area);
            if let Some(picker) = choice_picker {
                frame.render_widget(ChoicePickerWidget::new(picker), splits[0]);
            }
            let mut cursor_pos = None;
            frame.render_widget(TextInputWidget::new(input, &mut cursor_pos), splits[1]);
            if !choice_focused && let Some(pos) = cursor_pos {
                frame.set_cursor_position(pos);
            }
        } else {
            let mut cursor_pos = None;
            frame.render_widget(TextInputWidget::new(input, &mut cursor_pos), areas[idx]);
            if let Some(pos) = cursor_pos {
                frame.set_cursor_position(pos);
            }
        }
        idx += 1;

        // Status
        render_status_row(frame, areas[idx], &status_left, &status_right);
    })?;
    Ok(())
}

/// Render a 10-column animated spinner bar with state-dependent visuals.
///
/// - **LoadingContext**: orange/red bars bouncing up and down (warming up).
/// - **Thinking**: full-height bars with a sliding hydro-color gradient (swimming).
/// - **WaitingToolCall**: slow breathing dark-to-light blue bars.
///
/// Thinking text from the root thread is shown to the right of the spinner.
pub(crate) fn render_thinking_bar(
    frame: &mut crate::inline_viewport::ViewportFrame,
    area: ratatui::layout::Rect,
    thinking_start: &Instant,
    thinking_text: &str,
    state: SpinnerState,
) {
    use ratatui::buffer::Buffer;
    use ratatui::widgets::Widget;

    const NUM_COLS: usize = 10;
    const BLOCKS: [char; 5] = ['▁', '▂', '▄', '▆', '█'];

    // Hydro gradient: smooth loop from #0096FF to #0FDBA2 and back (16 stops)
    const HYDRO: [(u8, u8, u8); 16] = [
        (0, 150, 255),
        (1, 158, 243),
        (3, 167, 231),
        (5, 175, 220),
        (7, 184, 208),
        (9, 193, 196),
        (11, 201, 185),
        (13, 210, 173),
        (15, 219, 162),
        (13, 210, 173),
        (11, 201, 185),
        (9, 193, 196),
        (7, 184, 208),
        (5, 175, 220),
        (3, 167, 231),
        (1, 158, 243),
    ];

    if area.width == 0 {
        return;
    }

    let elapsed_s = thinking_start.elapsed().as_secs_f64();
    let spinner_width = (NUM_COLS as u16).min(area.width);
    let areas = Layout::horizontal([
        Constraint::Length(spinner_width),
        Constraint::Length(1),
        Constraint::Min(0),
    ])
    .split(area);
    let spinner_area = areas[0];
    let text_area = areas[2];

    struct SpinnerWidget {
        elapsed_s: f64,
        state: SpinnerState,
    }

    impl Widget for SpinnerWidget {
        fn render(self, area: ratatui::layout::Rect, buf: &mut Buffer) {
            let cols = (area.width as usize).min(NUM_COLS);
            let y = area.y;

            for col in 0..cols {
                let (ch, r, g, b) = match self.state {
                    SpinnerState::LoadingContext => {
                        // Orange/red bars bouncing up and down — fast, like warming up
                        const WARM: [(u8, u8, u8); 8] = [
                            (180, 60, 20),
                            (210, 80, 25),
                            (240, 120, 40),
                            (255, 160, 60),
                            (255, 180, 80),
                            (255, 160, 60),
                            (240, 120, 40),
                            (210, 80, 25),
                        ];
                        let phase = self.elapsed_s * std::f64::consts::TAU / 0.8;
                        let wave = (phase.sin() * 0.5 + 0.5) as f32;
                        let idx = (wave * (BLOCKS.len() - 1) as f32).round() as usize;
                        let ch = BLOCKS[idx.min(BLOCKS.len() - 1)];
                        let (br, bg, bb) = WARM
                            [std::cmp::min((phase * WARM.len() as f64) as usize, WARM.len() - 1)];
                        let dim = 0.3_f32;
                        let t = dim + (1.0 - dim) * wave;
                        (
                            ch,
                            (br as f32 * t) as u8,
                            (bg as f32 * t) as u8,
                            (bb as f32 * t) as u8,
                        )
                    }
                    SpinnerState::Thinking => {
                        // Full-height bars — small sliding window into gradient
                        // 0.4 step per column
                        let pos = col as f64 * 0.5 + self.elapsed_s * 12.0;
                        let len = HYDRO.len() as f64;
                        let pos = ((pos % len) + len) % len;
                        let idx_a = pos.floor() as usize % HYDRO.len();
                        let idx_b = (idx_a + 1) % HYDRO.len();
                        let frac = (pos - pos.floor()) as f32;
                        let (ar, ag, ab) = HYDRO[idx_a];
                        let (br2, bg2, bb2) = HYDRO[idx_b];
                        let hr = (ar as f32 + (br2 as f32 - ar as f32) * frac) as u8;
                        let hg = (ag as f32 + (bg2 as f32 - ag as f32) * frac) as u8;
                        let hb = (ab as f32 + (bb2 as f32 - ab as f32) * frac) as u8;
                        ('█', hr, hg, hb)
                    }
                    SpinnerState::WaitingToolCall => {
                        // Slow breath cycle (~3s)
                        let phase = self.elapsed_s * std::f64::consts::TAU / 3.0;
                        let wave = (phase.sin() * 0.5 + 0.5) as f32;
                        let (dr, dg, db) = (25, 0, 150);
                        let (lr, lg, lb) = (125, 100, 225);
                        let r = (dr as f32 + (lr as f32 - dr as f32) * wave) as u8;
                        let g = (dg as f32 + (lg as f32 - dg as f32) * wave) as u8;
                        let b = (db as f32 + (lb as f32 - db as f32) * wave) as u8;
                        ('█', r, g, b)
                    }
                };

                let x = area.x + col as u16;
                buf[(x, y)].set_char(ch).set_fg(Color::Rgb(r, g, b));
            }
        }
    }

    frame.render_widget(SpinnerWidget { elapsed_s, state }, spinner_area);

    // Render thinking text in the text area
    if text_area.width > 0 && !thinking_text.is_empty() {
        let tail = wrap_tail(thinking_text, text_area.width as usize);
        let line = Line::from(Span::styled(tail, Style::default().fg(Color::DarkGray)));
        frame.render_widget(line, text_area);
    }
}

/// Given a text buffer and an available column width, flatten newlines and
/// return the trailing tail that fits. Measures display width (CJK/emoji are
/// 2 columns), and snaps to the nearest word boundary so the display never
/// starts mid-word. Shared by thread buffer lines and the thinking text
/// display.
fn wrap_tail(text: &str, avail: usize) -> String {
    use unicode_width::UnicodeWidthChar;

    let avail = avail.max(1);
    let flat = text.replace('\n', " ");
    let chars: Vec<char> = flat.chars().collect();
    let widths: Vec<usize> = chars.iter().map(|c| c.width().unwrap_or(0)).collect();
    let total_width: usize = widths.iter().sum();
    if total_width <= avail {
        return flat;
    }

    // Find the start of the longest suffix that fits in `avail` columns.
    let mut cut = chars.len();
    let mut used = 0;
    while cut > 0 && used + widths[cut - 1] <= avail {
        used += widths[cut - 1];
        cut -= 1;
    }

    // Scan forward from the cut to the next space so we don't start mid-word.
    let mut start = cut;
    while start < chars.len() && chars[start] != ' ' {
        start += 1;
    }
    // Skip past the space(s).
    while start < chars.len() && chars[start] == ' ' {
        start += 1;
    }

    // If we couldn't find a boundary (one giant word), hard-cut.
    if start >= chars.len() {
        return chars[cut..].iter().collect();
    }
    chars[start..].iter().collect()
}

/// Truncate `s` to at most `max_width` display columns, returning the
/// truncated string and its actual display width.
fn truncate_to_width(s: &str, max_width: usize) -> (String, usize) {
    use unicode_width::UnicodeWidthChar;

    let mut out = String::new();
    let mut width = 0;
    for ch in s.chars() {
        let w = ch.width().unwrap_or(0);
        if width + w > max_width {
            break;
        }
        out.push(ch);
        width += w;
    }
    (out, width)
}

fn render_status_row(
    frame: &mut crate::inline_viewport::ViewportFrame,
    area: ratatui::layout::Rect,
    left: &str,
    right: &str,
) {
    use unicode_width::UnicodeWidthStr;

    let w = area.width as usize;
    if w == 0 {
        return;
    }

    // The right side (thread id / context usage) is kept whole when possible;
    // the left side is truncated (with an ellipsis) to leave at least a
    // two-space gap. All measurements are display widths, so wide characters
    // (CJK/emoji) don't unbalance the padding.
    let (right_text, right_w) = truncate_to_width(right, w);
    let left_max = w.saturating_sub(right_w + 2);
    let (left_text, left_w) = if left.width() <= left_max {
        (left.to_owned(), left.width())
    } else {
        let (mut truncated, mut tw) = truncate_to_width(left, left_max.saturating_sub(1));
        if left_max > 0 {
            truncated.push('…');
            tw += 1;
        }
        (truncated, tw)
    };
    let pad = w.saturating_sub(left_w + right_w);

    let line = Line::from(vec![
        Span::styled(left_text, Style::default().fg(Color::Rgb(140, 140, 140))),
        Span::raw(" ".repeat(pad)),
        Span::styled(right_text, Style::default().fg(Color::Rgb(140, 140, 140))),
    ]);

    frame.render_widget(line, area);
}

pub(crate) fn cleanup(term: &mut impl TermOut) -> Result<(), BoxError> {
    // Reset terminal title
    write!(term, "\x1b]0;\x07")?;
    queue!(term, event::DisableBracketedPaste)?;
    queue!(term, ResetScrollRegion)?;
    term.disable_raw_mode()?;
    let rows = term.size()?.1;
    queue!(term, cursor::MoveTo(0, rows))?;
    queue!(term, cursor::Show)?;
    writeln!(term)?;
    term.flush()?;
    Ok(())
}

fn set_terminal_title(term: &mut impl TermOut, title: &str) {
    let _ = write!(term, "\x1b]0;{}\x07", title);
    let _ = term.flush();
}
