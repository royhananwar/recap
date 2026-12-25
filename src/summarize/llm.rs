//! OpenCode Go / OpenAI-compatible LLM phrasing provider (M5).
//!
//! Scaffold contract only: the full implementation lands in Task L.
#![allow(dead_code, unused_imports)]

use super::deterministic::summarize_session_rule;
use super::{ReportInput, SessionInput, Summarizer};
use crate::config::Config;
use crate::models::{DailyReport, SessionSummary};
use anyhow::{bail, Result};
use async_trait::async_trait;

/// Default OpenAI-compatible base URL for OpenCode Go.
pub const OPENCODE_GO_DEFAULT_ENDPOINT: &str = "https://opencode.ai/inference/go/openai/v1";
/// Model Recap uses unless `[summarizer] model` says otherwise.
pub const OPENCODE_GO_DEFAULT_MODEL: &str = "deepseek-v4.1-flash";
/// macOS Keychain service name for the stored Go API key.
pub const OPENCODE_GO_KEYCHAIN_SERVICE: &str = "recap-opencode-go";
/// Environment variable checked first for the Go API key.
pub const OPENCODE_GO_DEFAULT_ENV: &str = "OPENCODE_API_KEY";

/// Base URL for Go calls: `RECAP_OPENCODE_GO_BASE` (tests/proxies) or the default Go endpoint.
pub fn opencode_go_base() -> String {
    std::env::var("RECAP_OPENCODE_GO_BASE")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| OPENCODE_GO_DEFAULT_ENDPOINT.to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeySource {
    Env(String),
    Keychain,
    KeyFile,
}

impl KeySource {
    pub fn label(&self) -> String {
        match self {
            KeySource::Env(name) => format!("env {name}"),
            KeySource::Keychain => format!("macOS Keychain (service {OPENCODE_GO_KEYCHAIN_SERVICE})"),
            KeySource::KeyFile => "key file ~/.config/recap/opencode-go.key".to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct KeyInfo {
    pub key: String,
    pub source: KeySource,
}

pub fn resolve_api_key(_cfg: &Config) -> Option<KeyInfo> {
    None
}

pub fn store_opencode_go_key(_key: &str) -> Result<KeySource> {
    bail!("llm key storage not implemented yet")
}

pub fn delete_opencode_go_key() -> Result<bool> {
    Ok(false)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Meter {
    pub status: String,
    pub percent: u32,
    pub resets_at: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Usage {
    pub rolling: Meter,
    pub weekly: Meter,
    pub monthly: Meter,
}

pub async fn fetch_usage(_base: &str, _api_key: &str) -> Result<Usage> {
    bail!("llm usage fetch not implemented yet")
}

#[derive(Debug, Clone, PartialEq)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub zdr: Option<bool>,
    pub training: Option<bool>,
}

pub async fn fetch_models(_base: &str, _api_key: Option<&str>) -> Result<Vec<ModelInfo>> {
    bail!("llm model list not implemented yet")
}

#[allow(dead_code)]
pub struct LlmSummarizer {
    provider: String,
    model: String,
}

impl LlmSummarizer {
    pub fn from_config(cfg: &Config) -> Self {
        let provider = cfg.summarizer.provider.trim().to_ascii_lowercase();
        let model = cfg
            .summarizer
            .model
            .clone()
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| OPENCODE_GO_DEFAULT_MODEL.to_string());
        LlmSummarizer { provider, model }
    }
}

#[async_trait]
impl Summarizer for LlmSummarizer {
    async fn summarize_session(&self, input: SessionInput) -> Result<SessionSummary> {
        let project = input
            .session
            .summary
            .as_ref()
            .map(|s| s.project.trim().to_string())
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| "Unassigned".to_string());
        Ok(summarize_session_rule(&input.session, &input.events, &project))
    }

    async fn summarize_report(&self, input: ReportInput) -> Result<String> {
        Ok(crate::report::daily::build_daily_report(&input.date, &input.timezone, &input.sessions).markdown)
    }
}
