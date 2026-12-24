//! Project seeding + inference (implemented by Task 5).

use crate::config::Config;
use crate::db::Db;
use crate::models::{Event, Project};
use anyhow::Result;
use std::path::PathBuf;

pub fn seed_projects(_db: &Db, _events: &[Event], _cfg: &Config) -> Result<Vec<Project>> {
    Ok(Vec::new())
}

pub fn git_roots_of_projects(_projects: &[Project]) -> Vec<PathBuf> {
    Vec::new()
}

/// Returns `(event_id, project_id, confidence)` for each event.
pub fn infer_projects(_db: &Db, _events: &mut [Event]) -> Result<Vec<(String, Option<String>, f64)>> {
    Ok(Vec::new())
}
