//! `recap llm connect|status|disconnect` (M5 commands) — scaffold stub, Task C fills this in.

use crate::config::Config;
use anyhow::{bail, Result};
use std::path::Path;

pub async fn connect(_cfg: &Config, _cfg_path: &Path, _model: Option<String>) -> Result<()> {
    bail!("llm connect not implemented yet")
}

pub async fn status(_cfg: &Config) -> Result<()> {
    bail!("llm status not implemented yet")
}

pub fn disconnect(_cfg_path: &Path) -> Result<()> {
    bail!("llm disconnect not implemented yet")
}
