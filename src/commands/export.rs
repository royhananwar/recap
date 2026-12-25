//! `recap export` — markdown export (M4/M6, implemented in the M4 task).

use crate::commands::QueryOpts;
use crate::config::Config;
use crate::db::Db;
use crate::summarize::Summarizer;
use anyhow::{bail, Result};
use chrono::NaiveDate;

#[allow(clippy::too_many_arguments)]
pub async fn run(
    _cfg: &Config,
    _db: &mut Db,
    _summarizer: &dyn Summarizer,
    _opts: &QueryOpts,
    _format: &str,
    _date: Option<&str>,
    _output: Option<&str>,
    _today: NaiveDate,
) -> Result<()> {
    bail!("recap export is not implemented yet")
}
