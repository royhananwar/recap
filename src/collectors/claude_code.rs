//! Claude Code JSONL transcript collector (implemented by Task 2).

use super::{CollectOutcome, CollectRequest};
use crate::config::Config;
use anyhow::Result;

pub fn collect(_cfg: &Config, _req: &CollectRequest) -> Result<CollectOutcome> {
    anyhow::bail!("claude_code collector not implemented yet")
}
