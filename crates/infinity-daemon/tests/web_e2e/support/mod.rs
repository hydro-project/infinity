//! Shared harness for the web e2e tests.

mod browser;
mod daemon;
mod model;
mod remote;
mod snapshots;
mod ui;

pub(crate) use browser::*;
pub(crate) use daemon::*;
pub(crate) use model::*;
pub(crate) use remote::*;
pub(crate) use snapshots::*;
pub(crate) use ui::*;

pub(crate) type BoxError = Box<dyn std::error::Error + Send + Sync>;
