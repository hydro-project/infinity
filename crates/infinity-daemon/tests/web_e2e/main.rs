//! End-to-end tests of the bundled web UI, driven through a real browser.
//!
//! The daemon's session machinery runs in-process with a deterministic mock
//! LLM provider (the protocol crate's `mock` feature), serving the bundled web assets and WebSocket
//! protocol on an OS-assigned port (so concurrent tests don't collide). A
//! headless Chromium instance driven by Playwright interacts with the UI,
//! while the test controls every model "response" through the mock's
//! controller.
//!
//! Rendering determinism: the browser context emulates
//! `prefers-reduced-motion: reduce`, which the UI honors (theme.css freezes
//! CSS animations/transitions; animated elements like the spinner declare
//! their t=0 frame as base styles, so they render it statically),
//! session/thread ids come from a deterministic sequence, and screenshot
//! assertions additionally disable animations and retry until the page
//! settles.
//!
//! Requires the `e2e-web` feature: builds the web UI via npm (bundled-web)
//! and expects Playwright 1.60 browsers to be installed
//! (`npx playwright@1.60.0 install chromium`). Golden screenshots live in
//! `tests/web_snapshots/`; set `UPDATE_SNAPSHOTS=1` to (re)generate them.
//!
//! If the playwright-rs bundled driver is unusable — its download CDN has
//! been known to 404 at build time, and its bundled node binary needs a
//! newer glibc than some hosts have (browser launch fails with "Server
//! process exited immediately") — set `PLAYWRIGHT_SKIP_DRIVER_DOWNLOAD=1`,
//! `PLAYWRIGHT_NODE_EXE=$(command -v node)`, and
//! `PLAYWRIGHT_CLI_JS=/path/to/node_modules/playwright/cli.js` (from
//! `npm i playwright@1.60.0`) on the `cargo test` invocation — cargo
//! forwards them to both the build script and the test binary.
//!
//! Layout: shared harness code (in-process daemons, the browser, screenshot
//! goldens, UI flows) lives in [`support`]; each other module is a group of
//! tests.
#![cfg(feature = "e2e-web")]

mod support;

mod chat;
mod models;
mod remote;
mod tool_results;
