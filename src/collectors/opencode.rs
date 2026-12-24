//! OpenCode SQLite collector (implemented by Task 3).

use super::{CollectOutcome, CollectRequest};
use crate::config::Config;
use anyhow::Result;

pub fn collect(_cfg: &Config, _req: &CollectRequest) -> Result<CollectOutcome> {
    anyhow::bail!("opencode collector not implemented yet")
}
