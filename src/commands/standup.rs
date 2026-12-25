//! `recap standup` — yesterday/today/blockers (M4, implemented in the M4 task).

use crate::commands::QueryOpts;
use crate::config::Config;
use crate::db::Db;
use anyhow::{bail, Result};
use chrono::NaiveDate;

pub async fn run(_cfg: &Config, _db: &mut Db, _opts: &QueryOpts, _today: NaiveDate) -> Result<()> {
    bail!("recap standup is not implemented yet")
}
