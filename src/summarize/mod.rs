//! Summarization providers: deterministic (M1-M2) and disabled; LLM arrives in M5.

pub mod deterministic;
pub mod llm;

use crate::config::Config;
use crate::models::{Event, Project, Session, SessionSummary};
use crate::util::{clean_title, local_hhmm, parse_tz, redact_secrets};
use anyhow::Result;
use async_trait::async_trait;
use chrono_tz::Tz;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct SessionInput {
    pub session: Session,
    pub events: Vec<Event>,
}

#[derive(Debug, Clone)]
#[allow(dead_code)] // used by the M5 report phrasing provider
pub struct ReportInput {
    pub date: String,
    pub timezone: String,
    pub period_start: String,
    pub period_end: String,
    pub projects: Vec<Project>,
    pub sessions: Vec<SessionInput>,
}

#[async_trait]
#[allow(dead_code)] // summarize_report is consumed by the M5 phrasing provider
pub trait Summarizer: Send + Sync {
    async fn summarize_session(&self, input: SessionInput) -> Result<SessionSummary>;
    /// PRD §8.6 trait. `phrase_report` is the M5 phrasing upgrade: an optional
    /// in-place rewrite of already-built report bullet text (evidence ids and
    /// structure must stay untouched). Providers that only produce deterministic
    /// text keep the default (`Ok(false)` = nothing changed).
    async fn phrase_report(&self, _report: &mut crate::models::DailyReport) -> Result<bool> {
        Ok(false)
    }

    /// Compose the human-language daily recap from all collected session facts
    /// in one go. When the provider returns `Ok(true)`, `report` has been
    /// rewritten in place from the model's collated summary; deterministic text
    /// stays in place on `Ok(false)`/errors. Default: no-op.
    async fn compose_report(
        &self,
        _report: &mut crate::models::DailyReport,
        _inputs: &[SessionInput],
    ) -> Result<bool> {
        Ok(false)
    }

    async fn summarize_report(&self, input: ReportInput) -> Result<String>;
}

/// Timeline-only summarizer used when `summarizer.provider = "disabled"`.
pub struct DisabledSummarizer;

#[async_trait]
impl Summarizer for DisabledSummarizer {
    async fn summarize_session(&self, _input: SessionInput) -> Result<SessionSummary> {
        Ok(SessionSummary {
            goal: "Timeline only".to_string(),
            outcome: "Summarization disabled".to_string(),
            project: "Timeline only".to_string(),
            confidence: 0.0,
            ..Default::default()
        })
    }

    async fn summarize_report(&self, input: ReportInput) -> Result<String> {
        let tz = parse_tz(&input.timezone).unwrap_or(Tz::UTC);
        let mut out = format!("# Recap — {}\n\n", input.date);
        if input.sessions.is_empty() {
            out.push_str("No activity recorded for this day.\n");
            return Ok(out);
        }
        for s in &input.sessions {
            let project = if s.session.project_id.is_none() {
                "Unassigned".to_string()
            } else {
                s.session
                    .summary
                    .as_ref()
                    .map(|sum| sum.project.trim().to_string())
                    .filter(|p| !p.is_empty())
                    .unwrap_or_else(|| "Unassigned".to_string())
            };
            let goal = s
                .events
                .iter()
                .find(|e| e.kind == "prompt")
                .and_then(|e| e.title.as_deref())
                .map(|t| t.trim())
                .filter(|t| !t.is_empty())
                .or_else(|| {
                    s.events
                        .iter()
                        .filter_map(|e| e.title.as_deref())
                        .map(str::trim)
                        .find(|t| !t.is_empty())
                })
                .map(|t| clean_title(t, 120))
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| "Worked on session".to_string());
            let hhmm = local_hhmm(&s.session.started_at, tz);
            out.push_str(&format!(
                "- {} {}: {}\n",
                hhmm,
                redact_secrets(&project),
                redact_secrets(&goal)
            ));
        }
        Ok(out)
    }
}

/// Build the summarizer selected by `[summarizer] provider`.
///
/// `force_deterministic` is the `--no-llm` switch: it bypasses any phrasing
/// provider (including `opencode-go` / `local`) and uses deterministic output.
pub fn build_summarizer_with(
    cfg: &Config,
    force_deterministic: bool,
    verbose: bool,
) -> Arc<dyn Summarizer> {
    if force_deterministic {
        return deterministic::build(cfg);
    }
    match cfg.summarizer.provider.trim().to_ascii_lowercase().as_str() {
        "opencode-go" | "local" | "openai-compatible" => {
            Arc::new(llm::LlmSummarizer::from_config_verbose(cfg, verbose))
        }
        // "deterministic", "disabled" and unknown providers keep the offline behavior.
        _ => deterministic::build(cfg),
    }
}

#[allow(dead_code)] // used by tests/builders; CLI uses build_summarizer_with
pub fn build_summarizer(cfg: &Config) -> Arc<dyn Summarizer> {
    build_summarizer_with(cfg, false, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Event;
    use serde_json::json;

    fn mk_event(id: &str, kind: &str, title: &str) -> Event {
        Event {
            id: id.to_string(),
            source: "test".to_string(),
            kind: kind.to_string(),
            started_at: "2026-12-25T02:00:00Z".to_string(),
            ended_at: None,
            project_id: None,
            title: Some(title.to_string()),
            payload_json: json!({}).to_string(),
            confidence: 0.0,
            created_at: "2026-12-25T02:00:00Z".to_string(),
        }
    }

    fn mk_session(id: &str, project_id: Option<&str>, summary: Option<SessionSummary>) -> Session {
        Session {
            id: id.to_string(),
            started_at: "2026-12-25T02:00:00Z".to_string(),
            ended_at: "2026-12-25T03:00:00Z".to_string(),
            project_id: project_id.map(|s| s.to_string()),
            summary,
            created_at: "2026-12-25T02:00:00Z".to_string(),
            event_ids: Vec::new(),
        }
    }

    #[tokio::test]
    async fn disabled_summarizer_session_summary() {
        let s = DisabledSummarizer
            .summarize_session(SessionInput {
                session: mk_session("ses_1", None, None),
                events: vec![mk_event("evt_1", "prompt", "Do work")],
            })
            .await
            .unwrap();
        assert_eq!(s.goal, "Timeline only");
        assert_eq!(s.outcome, "Summarization disabled");
        assert_eq!(s.project, "Timeline only");
        assert_eq!(s.confidence, 0.0);
        assert!(s.files_touched.is_empty());
        assert!(s.blockers.is_empty());
    }

    #[tokio::test]
    async fn disabled_summarizer_report_is_timeline() {
        let md = DisabledSummarizer
            .summarize_report(ReportInput {
                date: "2026-12-25".to_string(),
                timezone: "Asia/Jakarta".to_string(),
                period_start: "2026-12-24T17:00:00Z".to_string(),
                period_end: "2026-12-25T17:00:00Z".to_string(),
                projects: Vec::new(),
                sessions: vec![
                    SessionInput {
                        session: mk_session("ses_1", Some("p1"), None),
                        events: vec![mk_event("evt_1", "prompt", "Fix login bug")],
                    },
                    SessionInput {
                        session: mk_session("ses_2", None, None),
                        events: vec![mk_event("evt_2", "file_write", "/tmp/a.rs")],
                    },
                    SessionInput {
                        session: mk_session("ses_3", Some("p2"), None),
                        events: vec![mk_event("evt_3", "command", "ls")],
                    },
                ],
            })
            .await
            .unwrap();
        assert!(md.starts_with("# Recap — 2026-12-25\n"), "{md}");
        // 02:00Z is 09:00 in Asia/Jakarta.
        assert!(md.contains("- 09:00 Unassigned: Fix login bug"), "{md}");
        assert!(md.contains("- 09:00 Unassigned: /tmp/a.rs"), "{md}");
        assert!(md.contains("- 09:00 Unassigned: ls"), "{md}");
    }

    #[tokio::test]
    async fn disabled_summarizer_empty_report() {
        let md = DisabledSummarizer
            .summarize_report(ReportInput {
                date: "2026-12-25".to_string(),
                timezone: "Not/AZone".to_string(),
                period_start: String::new(),
                period_end: String::new(),
                projects: Vec::new(),
                sessions: Vec::new(),
            })
            .await
            .unwrap();
        assert!(md.contains("No activity recorded for this day."));
    }

    #[tokio::test]
    async fn build_summarizer_picks_disabled() {
        let mut cfg = Config::default();
        cfg.summarizer.provider = "Disabled".to_string();
        let summarizer = build_summarizer(&cfg);
        let s = summarizer
            .summarize_session(SessionInput {
                session: mk_session("ses_1", None, None),
                events: vec![mk_event("evt_1", "prompt", "Do work")],
            })
            .await
            .unwrap();
        assert_eq!(s.goal, "Timeline only");
        assert_eq!(s.outcome, "Summarization disabled");
    }

    #[tokio::test]
    async fn build_summarizer_picks_deterministic_by_default() {
        let mut cfg = Config::default();
        cfg.general.timezone = Some("UTC".to_string());
        cfg.summarizer.provider = "local".to_string();
        // No endpoint → immediate deterministic fallback, no network attempt.
        cfg.summarizer.endpoint = None;
        let summarizer = build_summarizer(&cfg);
        let s = summarizer
            .summarize_session(SessionInput {
                session: mk_session("ses_1", None, None),
                events: vec![mk_event("evt_1", "prompt", "Do work")],
            })
            .await
            .unwrap();
        assert_eq!(s.goal, "Do work");
        // A discussion-only session with a single unanswered prompt keeps the
        // plain generic outcome (the prompt is already the goal).
        assert_eq!(s.outcome, "Worked on Unassigned");
    }
}
