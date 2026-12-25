//! `recap purge --before <date>` — delete old activity (M6, implemented in the M6 task).

use crate::config::Config;
use crate::db::Db;
use anyhow::{bail, Result};

pub fn run(_cfg: &Config, _db: &Db, _before: Option<&str>, _json: bool) -> Result<()> {
    bail!("recap purge is not implemented yet")
}
