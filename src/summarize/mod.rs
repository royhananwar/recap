//! Summarization providers (implemented by Tasks 6 and later M5).

pub mod deterministic;

use crate::config::Config;
use crate::models::{Event, Project, Session, SessionSummary};
use anyhow::Result;
use async_trait::async_trait;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct SessionInput {
    pub session: Session,
    pub events: Vec<Event>,
}

#[derive(Debug, Clone)]
pub struct ReportInput {
    pub date: String,
    pub timezone: String,
    pub period_start: String,
    pub period_end: String,
    pub projects: Vec<Project>,
    pub sessions: Vec<SessionInput>,
}

#[async_trait]
pub trait Summarizer: Send + Sync {
    async fn summarize_session(&self, input: SessionInput) -> Result<SessionSummary>;
    async fn summarize_report(&self, input: ReportInput) -> Result<String>;
}

pub fn build_summarizer(cfg: &Config) -> Arc<dyn Summarizer> {
    deterministic::build(cfg)
}
