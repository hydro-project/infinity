use crate::component::{Component, KeyResult, is_cancel};
use infinity_protocol::ModelRef;
use ratatui::{
    buffer::Buffer,
    crossterm::event::{KeyCode, KeyEvent, KeyModifiers},
    layout::Rect,
    style::{Color, Modifier, Style},
    widgets::Widget,
};

/// Models shown in the picker are described by the protocol's `ModelInfo`
/// (provider id + model id + display metadata).
pub use infinity_protocol::ModelInfo;

/// Maximum visible rows in the model picker.
pub const MAX_VISIBLE_ROWS: u16 = 5;

/// Key hint for the favorites controls, shown in the border above the picker.
pub const FAVORITES_HINT: &str = " f favorite · shift+↑↓ reorder ";

/// Marker shown in front of favorite models.
const FAVORITE_MARKER: char = '★';

/// Result of the model picker interaction.
pub enum ModelPickerResult {
    /// User selected a model.
    Selected(ModelInfo),
    /// User cancelled (Escape).
    Cancelled,
}

/// A scrollable model picker overlay.
///
/// Favorite models are listed first (in favorites order) and marked with a
/// star. `f` toggles the highlighted model's favorite status, and
/// Shift+Up/Down (or Alt+Up/Down) moves a favorite up or down within the
/// favorites. Each change is queued as the new full favorites list, to be
/// collected with [`ModelPicker::take_favorites_change`] and sent to the
/// daemon (which owns and persists the list).
pub struct ModelPicker {
    /// Models in catalog order, which non-favorites are listed in.
    catalog: Vec<ModelInfo>,
    /// Models in display order (favorites first).
    models: Vec<ModelInfo>,
    /// The full ordered favorites list. May include models that are not in
    /// `models` (e.g. favorites from another daemon's catalog); those are
    /// preserved across edits.
    favorites: Vec<ModelRef>,
    /// Index of the currently highlighted model.
    selected: usize,
    /// Scroll offset for the visible window.
    scroll_offset: usize,
    /// Pending result to be consumed by the caller.
    result: Option<ModelPickerResult>,
    /// Pending favorites change to be sent to the daemon.
    favorites_change: Option<Vec<ModelRef>>,
}

impl ModelPicker {
    pub fn new(models: Vec<ModelInfo>, favorites: Vec<ModelRef>) -> Self {
        let mut picker = Self {
            catalog: models.clone(),
            models,
            favorites,
            selected: 0,
            scroll_offset: 0,
            result: None,
            favorites_change: None,
        };
        picker.resort(None);
        picker
    }

    /// Take the pending result, if any.
    pub fn take_result(&mut self) -> Option<ModelPickerResult> {
        self.result.take()
    }

    /// Take the new favorites list if the user changed it since the last
    /// call.
    pub fn take_favorites_change(&mut self) -> Option<Vec<ModelRef>> {
        self.favorites_change.take()
    }

    /// Replace the favorites list (e.g. after another client changed it),
    /// keeping the highlight on the same model.
    pub fn set_favorites(&mut self, favorites: Vec<ModelRef>) {
        let highlighted = self.highlighted_ref();
        self.favorites = favorites;
        self.resort(highlighted.as_ref());
    }

    /// The number of rows this picker wants to display (capped at MAX_VISIBLE_ROWS).
    pub fn visible_rows(&self) -> u16 {
        (self.models.len() as u16).min(MAX_VISIBLE_ROWS)
    }

    /// Total height including the top border row.
    pub fn preferred_height(&self) -> u16 {
        self.visible_rows() + 1 // +1 for border
    }

    fn highlighted_ref(&self) -> Option<ModelRef> {
        self.models.get(self.selected).map(ModelInfo::model_ref)
    }

    fn is_favorite(&self, model: &ModelInfo) -> bool {
        self.favorites.iter().any(|f| model.is(f))
    }

    /// Re-sort the models by the favorites, moving the highlight to
    /// `follow` (if given and present) and scrolling it into view.
    fn resort(&mut self, follow: Option<&ModelRef>) {
        self.models = self.catalog.clone();
        infinity_protocol::sort_by_favorites(&mut self.models, &self.favorites);
        if let Some(pos) = follow.and_then(|f| self.models.iter().position(|m| m.is(f))) {
            self.selected = pos;
        }
        self.selected = self.selected.min(self.models.len().saturating_sub(1));
        self.scroll_into_view();
    }

    fn scroll_into_view(&mut self) {
        let visible = MAX_VISIBLE_ROWS as usize;
        if self.selected < self.scroll_offset {
            self.scroll_offset = self.selected;
        } else if self.selected >= self.scroll_offset + visible {
            self.scroll_offset = self.selected + 1 - visible;
        }
    }

    fn move_up(&mut self) {
        if self.selected > 0 {
            self.selected -= 1;
            self.scroll_into_view();
        }
    }

    fn move_down(&mut self) {
        if self.selected + 1 < self.models.len() {
            self.selected += 1;
            self.scroll_into_view();
        }
    }

    /// Toggle the highlighted model's favorite status. New favorites are
    /// appended to the end of the favorites list.
    fn toggle_favorite(&mut self) {
        let Some(model) = self.highlighted_ref() else {
            return;
        };
        if let Some(pos) = self.favorites.iter().position(|f| *f == model) {
            self.favorites.remove(pos);
        } else {
            self.favorites.push(model.clone());
        }
        self.favorites_change = Some(self.favorites.clone());
        self.resort(Some(&model));
    }

    /// Move the highlighted favorite one place up (`up`) or down among the
    /// favorites shown in this picker. Favorites that are not shown keep
    /// their positions in the list.
    fn move_favorite(&mut self, up: bool) {
        let Some(model) = self.highlighted_ref() else {
            return;
        };
        // Indices (into `favorites`) of the favorites shown in this picker,
        // in favorites order — i.e. in display order.
        let shown: Vec<usize> = self
            .favorites
            .iter()
            .enumerate()
            .filter(|(_, f)| self.models.iter().any(|m| m.is(f)))
            .map(|(i, _)| i)
            .collect();
        let Some(pos) = shown.iter().position(|&i| self.favorites[i] == model) else {
            return; // not a favorite
        };
        let neighbor = if up {
            pos.checked_sub(1)
        } else {
            Some(pos + 1).filter(|&p| p < shown.len())
        };
        let Some(neighbor) = neighbor else {
            return; // already at the edge
        };
        self.favorites.swap(shown[pos], shown[neighbor]);
        self.favorites_change = Some(self.favorites.clone());
        self.resort(Some(&model));
    }

    fn confirm(&mut self) {
        if let Some(model) = self.models.get(self.selected) {
            self.result = Some(ModelPickerResult::Selected(model.clone()));
        }
    }

    fn cancel(&mut self) {
        self.result = Some(ModelPickerResult::Cancelled);
    }

    /// Render the model list into the given area.
    pub fn render(&self, area: Rect, buf: &mut Buffer) {
        if area.height == 0 || area.width == 0 {
            return;
        }

        let visible = self.visible_rows() as usize;
        let end = (self.scroll_offset + visible).min(self.models.len());

        for (i, model) in self.models[self.scroll_offset..end].iter().enumerate() {
            let y = area.y + i as u16;
            if y >= area.bottom() {
                break;
            }

            let abs_idx = self.scroll_offset + i;
            let is_selected = abs_idx == self.selected;

            let (fg, bg, modifier) = if is_selected {
                (Color::Black, Color::White, Modifier::BOLD)
            } else {
                (Color::DarkGray, Color::Reset, Modifier::empty())
            };

            let ctx_str = if model.context_window >= 1_000_000 {
                format!("{}m ctx", model.context_window / 1_000_000)
            } else {
                format!("{}k ctx", model.context_window / 1_000)
            };

            let marker = if self.is_favorite(model) {
                FAVORITE_MARKER
            } else {
                ' '
            };
            let line = format!(
                " {marker} {:<10} {:<24} {:>10}",
                model.provider_id, model.display_name, ctx_str
            );

            // Fill the row background
            for x in area.x..area.right() {
                buf[(x, y)].set_char(' ').set_bg(bg);
            }

            // Write text
            for (col, ch) in line.chars().enumerate() {
                let x = area.x + col as u16;
                if x >= area.right() {
                    break;
                }
                buf[(x, y)]
                    .set_char(ch)
                    .set_fg(fg)
                    .set_bg(bg)
                    .set_style(Style::default().add_modifier(modifier));
            }
        }
    }
}

impl Component for ModelPicker {
    fn handle_keystroke(&mut self, key: KeyEvent) -> KeyResult {
        let reorder = key
            .modifiers
            .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT);
        match key.code {
            KeyCode::Up if reorder => {
                self.move_favorite(true);
                KeyResult::Captured
            }
            KeyCode::Down if reorder => {
                self.move_favorite(false);
                KeyResult::Captured
            }
            KeyCode::Char('f') if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.toggle_favorite();
                KeyResult::Captured
            }
            KeyCode::Up => {
                self.move_up();
                KeyResult::Captured
            }
            KeyCode::Down => {
                self.move_down();
                KeyResult::Captured
            }
            KeyCode::Enter => {
                self.confirm();
                KeyResult::Captured
            }
            _ if is_cancel(&key) => {
                self.cancel();
                KeyResult::Captured
            }
            _ => KeyResult::Captured, // swallow all keys while picker is open
        }
    }
}

/// Widget adapter for rendering the ModelPicker.
pub struct ModelPickerWidget<'a> {
    picker: &'a ModelPicker,
}

impl<'a> ModelPickerWidget<'a> {
    pub fn new(picker: &'a ModelPicker) -> Self {
        Self { picker }
    }
}

impl<'a> Widget for ModelPickerWidget<'a> {
    fn render(self, area: Rect, buf: &mut Buffer) {
        self.picker.render(area, buf);
    }
}
