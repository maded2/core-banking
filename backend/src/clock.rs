//! Domain clock (R8).
//!
//! Date-cutoff rules ("today", quote expiry, schedule amend/cancel window,
//! fraud velocity day) must be deterministic in tests. Services take a
//! `&dyn Clock` where they previously read `Utc::now()`; `SystemClock` is
//! the production default and `FixedClock` pins time for acceptance tests.

use chrono::{DateTime, NaiveDate, Utc};

/// The clock the domain reads "now"/"today" from.
pub trait Clock: Send + Sync {
    fn now(&self) -> DateTime<Utc>;

    fn today(&self) -> NaiveDate {
        self.now().date_naive()
    }
}

/// Wall-clock implementation — the production default.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> DateTime<Utc> {
        Utc::now()
    }
}

/// A clock frozen at an instant, for deterministic tests.
#[derive(Debug, Clone, Copy)]
pub struct FixedClock {
    at: DateTime<Utc>,
}

impl FixedClock {
    pub fn at(at: DateTime<Utc>) -> Self {
        Self { at }
    }
}

impl Clock for FixedClock {
    fn now(&self) -> DateTime<Utc> {
        self.at
    }
}
