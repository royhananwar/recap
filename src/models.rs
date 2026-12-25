use serde::{Deserialize, Serialize};

/// A normalized activity event stored in the `events` table.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Event {
    pub id: String,
    pub source: String,
    pub kind: String,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub project_id: Option<String>,
    pub title: Option<String>,
    pub payload_json: String,
    pub confidence: f64,
    pub created_at: String,
}

impl Event {
    /// Parse `payload_json` as a JSON value, returning `Value::Null` when invalid.
    pub fn payload(&self) -> serde_json::Value {
        serde_json::from_str(&self.payload_json).unwrap_or(serde_json::Value::Null)
    }

    /// Convenience accessor for a string field inside the payload.
    pub fn payload_str(&self, key: &str) -> Option<String> {
        self.payload()
            .get(key)
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
    }
}

/// Deterministic summary of one work session (PRD §8.5 required schema).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SessionSummary {
    pub goal: String,
    pub outcome: String,
    pub project: String,
    pub files_touched: Vec<String>,
    pub commands_run: Vec<String>,
    pub open_questions: Vec<String>,
    pub blockers: Vec<String>,
    pub confidence: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Project {
    pub id: String,
    pub name: String,
    pub root_path: Option<String>,
    pub aliases: Vec<String>,
    pub created_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Session {
    pub id: String,
    pub started_at: String,
    pub ended_at: String,
    pub project_id: Option<String>,
    pub summary: Option<SessionSummary>,
    pub created_at: String,
    pub event_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReportBullet {
    pub text: String,
    pub session_ids: Vec<String>,
    pub event_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProjectReport {
    pub project: String,
    pub completed: Vec<ReportBullet>,
    pub in_progress: Vec<ReportBullet>,
    pub loose_ends: Vec<ReportBullet>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DailyReport {
    pub date: String,
    pub timezone: String,
    /// Wall-clock generation time. Skipped in serialized output so `--json`
    /// reports are byte-identical across runs.
    #[serde(skip_serializing)]
    pub generated_at: String,
    pub projects: Vec<ProjectReport>,
    pub markdown: String,
}
