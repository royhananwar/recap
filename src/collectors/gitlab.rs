//! GitLab activity collector via the `glab` CLI (implemented by M3 Task A).

use super::{CollectOutcome, CollectRequest};
use crate::config::Config;
use anyhow::Result;

pub fn collect(_cfg: &Config, _req: &CollectRequest) -> Result<CollectOutcome> {
    Ok(CollectOutcome::default())
}
