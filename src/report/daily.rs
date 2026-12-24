//! Daily report builder + renderers (implemented by Task 6).

use crate::models::{DailyReport, Event};
use crate::summarize::SessionInput;
use std::collections::HashMap;

pub fn build_daily_report(_date: &str, timezone: &str, _sessions: &[SessionInput]) -> DailyReport {
    DailyReport {
        date: String::new(),
        timezone: timezone.to_string(),
        generated_at: String::new(),
        projects: Vec::new(),
        markdown: String::new(),
    }
}

pub fn render_plain(report: &DailyReport) -> String {
    report.markdown.clone()
}

pub fn render_raw(_report: &DailyReport, _events: &HashMap<String, Event>, _timezone: &str) -> String {
    String::new()
}
