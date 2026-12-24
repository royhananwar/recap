//! Collectors turn local tool history into normalized events.
//! They never touch the database; the command pipeline applies their output.

pub mod claude_code;
pub mod git;
pub mod opencode;

use crate::config::Config;
use crate::models::Event;
use anyhow::Result;
use chrono::{DateTime, Utc};

/// Half-open UTC window `[start, end)` to collect.
#[derive(Debug, Clone)]
pub struct CollectRequest {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
}

/// Result of running one collector. Failures are reported via `Err` for
/// collectors that can fail as a whole; per-item problems go into `warnings`.
#[derive(Debug, Default, Clone)]
pub struct CollectOutcome {
    pub events: Vec<Event>,
    pub cursor: Option<String>,
    pub warnings: Vec<String>,
}

pub type CollectorFn = fn(&Config, &CollectRequest) -> Result<CollectOutcome>;
