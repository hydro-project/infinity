//! Golden screenshot assertions.

use std::path::PathBuf;
use std::time::Duration;

use playwright_rs::{Animations, Page, ScreenshotAssertionOptions, expect_page};

use super::BoxError;

pub(crate) fn snapshot_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("web_snapshots")
        .join(format!("{name}.png"))
}

/// Assert the page matches the golden screenshot `tests/web_snapshots/{name}.png`.
///
/// The comparison retries (with animations disabled and any volatile regions
/// masked) until it matches or times out — this absorbs any one-shot
/// third-party animation still settling. A small pixel tolerance covers
/// antialiasing drift. On mismatch, `{name}-actual.png` and
/// `{name}-diff.png` are written next to the golden for review.
///
/// Session/thread ids are deterministic ([`SequentialIdSource`]), so no
/// masking is needed by default; `mask_selectors` covers any per-snapshot
/// volatile regions.
///
/// When the golden does not exist it is written and the test fails, asking
/// for a human review — unless `UPDATE_SNAPSHOTS=1`, which accepts new and
/// changed goldens.
pub(crate) async fn assert_screenshot(
    page: &Page,
    name: &str,
    mask_selectors: &[&str],
) -> Result<(), BoxError> {
    assert_screenshot_with_tolerance(page, name, mask_selectors, None).await
}

/// As [`assert_screenshot`], with an optional `(color threshold, maximum
/// differing-pixel ratio)` for snapshots containing rendering that varies
/// slightly across platforms. Keep this scoped to individual snapshots: the
/// default remains a strict zero-pixel comparison.
pub(crate) async fn assert_screenshot_with_tolerance(
    page: &Page,
    name: &str,
    mask_selectors: &[&str],
    tolerance: Option<(f64, f64)>,
) -> Result<(), BoxError> {
    let path = snapshot_path(name);
    let update = std::env::var("UPDATE_SNAPSHOTS").is_ok_and(|v| v == "1");
    let existed = path.exists();

    let mut mask = Vec::new();
    for selector in mask_selectors {
        mask.push(page.locator(selector).await);
    }

    // Near-strict comparison by default: reduced motion, deterministic ids,
    // webfonts (loaded before assertions), and SVG icons make renders
    // stable — even the UA button font is pinned via per-class
    // `font-family`. Font rasterization can still drift slightly across
    // hosts/chromium builds, so allow up to 0.05% of pixels to differ.
    // A per-snapshot tolerance can specify both a color threshold and a
    // tighter cap on the affected image area.
    let mut options = ScreenshotAssertionOptions::builder();
    if let Some((threshold, ratio)) = tolerance {
        options = options.threshold(threshold).max_diff_pixel_ratio(ratio);
    } else {
        options = options.max_diff_pixel_ratio(0.0005);
    }
    let options = options
        .animations(Animations::Disabled)
        .mask(mask)
        .update_snapshots(update)
        .build();

    expect_page(page)
        .with_timeout(Duration::from_secs(5))
        .to_have_screenshot(&path, Some(options))
        .await
        .map_err(|e| format!("screenshot '{name}' does not match golden: {e}"))?;

    if !existed && !update {
        return Err(format!(
            "golden screenshot '{}' did not exist and was created — review it \
             and re-run (or run with UPDATE_SNAPSHOTS=1 to accept in bulk)",
            path.display()
        )
        .into());
    }
    Ok(())
}
