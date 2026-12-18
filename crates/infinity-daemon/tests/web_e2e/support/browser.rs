//! Headless Chromium with a deterministic context.

use playwright_rs::{Browser, BrowserContext, Page, Playwright};

use super::BoxError;

pub(crate) struct BrowserHarness {
    #[expect(dead_code, reason = "owns the driver process")]
    playwright: Playwright,
    browser: Browser,
    context: BrowserContext,
}

impl BrowserHarness {
    /// Launch headless Chromium with a deterministic context: fixed
    /// viewport, light theme, `prefers-reduced-motion: reduce`, en-US/UTC.
    pub(crate) async fn launch() -> Result<Self, BoxError> {
        let playwright = Playwright::launch().await?;
        let browser = playwright.chromium().launch().await?;
        let context = browser
            .new_context_with_options(
                playwright_rs::protocol::BrowserContextOptions::builder()
                    .viewport(playwright_rs::Viewport {
                        width: 1280,
                        height: 800,
                    })
                    .device_scale_factor(1.0)
                    .locale("en-US".to_owned())
                    .timezone_id("UTC".to_owned())
                    .reduced_motion("reduce".to_owned())
                    .build(),
            )
            .await?;
        // Fixed theme regardless of the host's color-scheme preference.
        context
            .add_init_script("window.localStorage.setItem('infinity-theme', 'light');")
            .await?;
        Ok(Self {
            playwright,
            browser,
            context,
        })
    }

    pub(crate) async fn open(&self, port: u16) -> Result<Page, BoxError> {
        self.open_page(port).await
    }

    /// Like [`Self::open`], with the page's `Date.now()` frozen at `time_ms`
    /// (milliseconds since the Unix epoch) — e.g. relative to
    /// [`super::DAEMON_TIME_MS`] for deterministic elapsed-time rendering.
    /// Timers still run in real time.
    pub(crate) async fn open_at(&self, port: u16, time_ms: i64) -> Result<Page, BoxError> {
        let time_ms = u64::try_from(time_ms).map_err(|e| format!("invalid time: {e}"))?;
        self.context.clock().set_fixed_time(time_ms).await?;
        self.open_page(port).await
    }

    async fn open_page(&self, port: u16) -> Result<Page, BoxError> {
        let page = self.context.new_page().await?;
        page.goto(&format!("http://127.0.0.1:{port}/"), None)
            .await?;
        // Wait for the Google-Fonts webfonts before any assertions:
        // `display=swap` renders fallback fonts first, which would race
        // screenshots. `FontFaceSet::load` also *triggers* loads for
        // weights not yet used by the page, and resolves (never rejects)
        // even on network failure — so verify with `check()` afterwards
        // that the families really became available.
        let fonts_loaded: bool = page
            .evaluate::<(), bool>(
                r#"async () => {
                    const faces = [
                        "400 14px Inter",
                        "500 14px Inter",
                        "600 14px Inter",
                        "700 14px Inter",
                        "400 14px 'JetBrains Mono'",
                        "500 14px 'JetBrains Mono'",
                        "700 14px 'JetBrains Mono'",
                    ];
                    await Promise.all(faces.map((f) => document.fonts.load(f)));
                    await document.fonts.ready;
                    return faces.every((f) => document.fonts.check(f));
                }"#,
                None,
            )
            .await?;
        if !fonts_loaded {
            return Err("webfonts (Inter / JetBrains Mono) failed to load — \
                        is fonts.googleapis.com reachable?"
                .into());
        }
        Ok(page)
    }

    pub(crate) async fn close(self) -> Result<(), BoxError> {
        self.browser.close().await?;
        Ok(())
    }
}
