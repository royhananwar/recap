//! Deterministic summarizer (implemented by Task 6).

use super::{ReportInput, SessionInput, Summarizer};
use crate::config::Config;
use crate::models::{Event, Session, SessionSummary};
use anyhow::Result;
use async_trait::async_trait;
use std::sync::Arc;

pub struct DeterministicSummarizer {
    pub timezone: String,
}

pub fn summarize_session_rule(_session: &Session, _events: &[Event], _project_name: &str) -> SessionSummary {
    SessionSummary::default()
}

pub fn build(_cfg: &Config) -> Arc<dyn Summarizer> {
    Arc::new(DeterministicSummarizer {
        timezone: "UTC".to_string(),
    })
}

#[async_trait]
impl Summarizer for DeterministicSummarizer {
    async fn summarize_session(&self, input: SessionInput) -> Result<SessionSummary> {
        Ok(summarize_session_rule(&input.session, &input.events, "Unassigned"))
    }

    async fn summarize_report(&self, _input: ReportInput) -> Result<String> {
        Ok(String::new())
    }
}
