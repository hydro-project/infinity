//! Wall-clock time for timestamps shown to users.
//!
//! Production code reads the system clock ([`SystemClock`]); tests inject a
//! fixed time ([`FixedClock`]) so timestamps rendered in UIs (e.g. how long a
//! remote has been in its current connection state) are deterministic, which
//! keeps screenshot snapshots stable.
//!
//! Holders share a clock via `Arc<dyn Clock>`, like [`crate::ids::IdSource`].

use chrono::{DateTime, Utc};

/// A source of the current wall-clock time.
pub trait Clock: Send + Sync {
    /// The current time.
    fn now(&self) -> DateTime<Utc>;
}

/// The system clock — the production default.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

/// A clock frozen at a fixed time, for tests.
#[derive(Debug, Clone, Copy)]
pub struct FixedClock(pub DateTime<Utc>);

impl Clock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        self.0
    }
}
