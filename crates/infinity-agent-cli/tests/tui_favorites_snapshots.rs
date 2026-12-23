//! Snapshot tests for favorite models in the `/model` picker: favorites are
//! listed first (in order) with a star, `f` toggles the highlighted model's
//! favorite status, and Shift+Up/Down reorders favorites. Every edit is
//! forwarded to the daemon as the new full favorites list. See
//! `common/mod.rs` for the harness.

mod common;

use common::{HarnessOptions, TuiHarness};
use infinity_agent_cli::terminal::FavoritesUpdated;
use infinity_protocol::{ModelInfo, ModelRef};
use ratatui::crossterm::event::{KeyCode, KeyModifiers};

fn model(model_id: &str, display_name: &str, context_window: usize) -> ModelInfo {
    ModelInfo {
        display_name: display_name.to_owned(),
        provider_id: "mock".to_owned(),
        model_id: model_id.to_owned(),
        context_window,
    }
}

fn mock_ref(model_id: &str) -> ModelRef {
    ModelRef {
        provider_id: "mock".to_owned(),
        model_id: model_id.to_owned(),
    }
}

/// Six models — more than the picker shows at once (5 rows), so favorites
/// moving to the top is visible even for models initially scrolled out.
fn six_models() -> Vec<ModelInfo> {
    vec![
        model("alpha", "Alpha", 100_000),
        model("bravo", "Bravo", 200_000),
        model("charlie", "Charlie", 32_000),
        model("delta", "Delta", 1_000_000),
        model("echo", "Echo", 8_000),
        model("foxtrot", "Foxtrot", 64_000),
    ]
}

async fn spawn(favorites: Vec<ModelRef>) -> TuiHarness {
    TuiHarness::spawn_with(HarnessOptions {
        rows: 16,
        model_name: "Alpha".to_owned(),
        available_models: six_models(),
        favorites,
        ..HarnessOptions::default()
    })
    .await
}

async fn open_picker(h: &TuiHarness) {
    h.type_str("/model");
    h.key(KeyCode::Enter);
    h.settle().await;
}

/// The favorites lists the UI sent to the daemon so far.
fn sent_favorites(h: &mut TuiHarness) -> Vec<Vec<String>> {
    let mut sent = Vec::new();
    while let Ok(list) = h.favorites_rx.try_recv() {
        sent.push(list.into_iter().map(|m| m.model_id).collect());
    }
    sent
}

/// Favorites from the daemon are listed first, in favorites order, with a
/// star; the rest keep the catalog order. Favorites the picker's catalog
/// does not offer are skipped.
#[tokio::test(start_paused = true)]
async fn favorites_listed_first_with_stars() {
    let h = spawn(vec![
        mock_ref("foxtrot"),
        ModelRef {
            provider_id: "elsewhere".to_owned(),
            model_id: "gone".to_owned(),
        },
        mock_ref("charlie"),
    ])
    .await;
    open_picker(&h).await;
    insta::assert_snapshot!("favorites_listed_first", h.screen_with_bg());
}

/// `f` favorites the highlighted model (appending it to the favorites) and
/// un-favorites it again; Shift+Up/Down moves a favorite within the
/// favorites. The highlight follows the edited model, and each edit sends
/// the full new list to the daemon.
#[tokio::test(start_paused = true)]
async fn toggle_and_reorder_favorites() {
    let mut h = spawn(Vec::new()).await;
    open_picker(&h).await;

    // Favorite "Delta" (4th row): it moves to the top, still highlighted.
    for _ in 0..3 {
        h.key(KeyCode::Down);
    }
    h.key(KeyCode::Char('f'));
    h.settle().await;
    assert_eq!(sent_favorites(&mut h), [vec!["delta"]]);
    insta::assert_snapshot!("favorite_toggled_on", h.screen_with_bg());

    // Favorite "Foxtrot" (scrolled out of view, last row): appended after
    // "Delta".
    for _ in 0..5 {
        h.key(KeyCode::Down);
    }
    h.key(KeyCode::Char('f'));
    h.settle().await;
    assert_eq!(sent_favorites(&mut h), [vec!["delta", "foxtrot"]]);

    // Move "Foxtrot" above "Delta"; moving it further up is a no-op.
    h.key_with(KeyCode::Up, KeyModifiers::SHIFT);
    h.settle().await;
    assert_eq!(sent_favorites(&mut h), [vec!["foxtrot", "delta"]]);
    h.key_with(KeyCode::Up, KeyModifiers::SHIFT);
    h.settle().await;
    assert!(
        sent_favorites(&mut h).is_empty(),
        "moving the first favorite up must not change the list"
    );
    insta::assert_snapshot!("favorites_reordered", h.screen_with_bg());

    // Shift+Down moves it back; non-favorites cannot be moved.
    h.key_with(KeyCode::Down, KeyModifiers::SHIFT);
    h.settle().await;
    assert_eq!(sent_favorites(&mut h), [vec!["delta", "foxtrot"]]);
    h.key(KeyCode::Down); // "Alpha", not a favorite
    h.key_with(KeyCode::Up, KeyModifiers::SHIFT);
    h.settle().await;
    assert!(
        sent_favorites(&mut h).is_empty(),
        "non-favorites cannot be reordered"
    );

    // Un-favorite "Delta" (two rows up): it returns to its catalog position.
    h.key(KeyCode::Up);
    h.key(KeyCode::Up);
    h.key(KeyCode::Char('f'));
    h.settle().await;
    assert_eq!(sent_favorites(&mut h), [vec!["foxtrot"]]);
    insta::assert_snapshot!("favorite_toggled_off", h.screen_with_bg());

    // Enter still selects the highlighted model.
    h.key(KeyCode::Enter);
    h.settle().await;
    let picked = h
        .model_switch_rx
        .try_recv()
        .expect("model switch should be forwarded");
    assert_eq!(picked.model_id, "delta");
}

/// Editing favorites keeps favorites the picker does not show (e.g. models
/// of another daemon) in the list, in place.
#[tokio::test(start_paused = true)]
async fn edits_preserve_favorites_not_in_picker() {
    let remote_only = ModelRef {
        provider_id: "remote-prov".to_owned(),
        model_id: "remote-large".to_owned(),
    };
    let mut h = spawn(vec![remote_only.clone(), mock_ref("bravo")]).await;
    open_picker(&h).await;

    // Rows: Bravo★, Alpha, ... — favorite "Alpha", then move it up.
    h.key(KeyCode::Down);
    h.key(KeyCode::Char('f'));
    h.key_with(KeyCode::Up, KeyModifiers::SHIFT);
    h.settle().await;
    let sent: Vec<Vec<ModelRef>> = std::iter::from_fn(|| h.favorites_rx.try_recv().ok()).collect();
    assert_eq!(
        sent,
        [
            vec![remote_only.clone(), mock_ref("bravo"), mock_ref("alpha")],
            vec![remote_only, mock_ref("alpha"), mock_ref("bravo")],
        ]
    );
}

/// A favorites update from the daemon (e.g. made by another client)
/// re-sorts an open picker, keeping the highlight on the same model, and —
/// while no session is loaded — shows the new default in the status line.
/// Once the user picks a model explicitly, the default no longer applies.
#[tokio::test(start_paused = true)]
async fn favorites_update_from_daemon() {
    let h = spawn(Vec::new()).await;
    open_picker(&h).await;
    h.key(KeyCode::Down); // highlight "Bravo"

    h.favorites_updated_tx
        .send(FavoritesUpdated {
            favorite_models: vec![mock_ref("echo")],
            default_model_name: "Echo".to_owned(),
            default_provider_id: "mock".to_owned(),
            default_context_window: 8_000,
        })
        .expect("bug: UI task dropped favorites channel");
    h.settle().await;
    insta::assert_snapshot!("favorites_update_from_daemon", h.screen_with_bg());

    // Pick "Charlie" explicitly (Echo★, Alpha, Bravo, Charlie, ...).
    h.key(KeyCode::Down);
    h.key(KeyCode::Enter);
    h.settle().await;
    h.favorites_updated_tx
        .send(FavoritesUpdated {
            favorite_models: vec![mock_ref("delta")],
            default_model_name: "Delta".to_owned(),
            default_provider_id: "mock".to_owned(),
            default_context_window: 1_000_000,
        })
        .expect("bug: UI task dropped favorites channel");
    h.settle().await;
    let screen = h.screen();
    assert!(
        screen.contains("mock: Charlie"),
        "an explicit pick must not be replaced by the default:\n{screen}"
    );
}
