//! Deterministic summarizer: rule-based session summaries, no network calls.

use super::{DisabledSummarizer, ReportInput, SessionInput, Summarizer};
use crate::config::Config;
use crate::models::{Event, Session, SessionSummary};
use crate::report::daily::build_daily_report;
use crate::util::{basename, one_line, redact_secrets, truncate_chars};
use anyhow::Result;
use async_trait::async_trait;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

pub struct DeterministicSummarizer {
    #[allow(dead_code)] // kept for the M5 phrasing upgrade
    pub timezone: String,
}

/// First non-empty line of `s`, trimmed.
fn first_line(s: &str) -> String {
    s.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .to_string()
}

/// Single-line, redacted, truncated text.
fn clean(s: &str, max: usize) -> String {
    truncate_chars(&one_line(&redact_secrets(s)), max)
}

/// Single-line, redacted, word-boundary-truncated text.
fn clean_words(s: &str, max: usize) -> String {
    truncate_words(&one_line(&redact_secrets(s)), max)
}

/// Truncate to at most `max` characters without cutting a word in half.
/// Prefers cutting back to the last whitespace (and trimming trailing
/// punctuation) before appending `…`; falls back to char truncation when the
/// text has no whitespace within the limit.
pub(crate) fn truncate_words(s: &str, max: usize) -> String {
    if max == 0 {
        return String::new();
    }
    if s.chars().count() <= max {
        return s.to_string();
    }
    let head: String = s.chars().take(max - 1).collect();
    match head.rfind(char::is_whitespace) {
        Some(idx) => {
            let cut = head[..idx]
                .trim_end_matches(|c: char| c == ';' || c == ',' || c == '.' || c.is_whitespace());
            if cut.is_empty() {
                // Only leading whitespace before the limit: fall back to chars.
                let mut out = head;
                out.push('…');
                out
            } else {
                format!("{cut}…")
            }
        }
        None => {
            let mut out = head;
            out.push('…');
            out
        }
    }
}

/// True when the event comes from a subagent transcript/session.
pub(crate) fn is_subagent_event(e: &Event) -> bool {
    e.payload()
        .get("is_subagent")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// True for tool-activity events from external work-tool collectors
/// (GitLab today, Jira in the future).
pub(crate) fn is_tool_activity(e: &Event) -> bool {
    e.kind.starts_with("gitlab_") || e.kind.starts_with("jira_")
}

/// True when the session has no commits, file writes, git-status snapshots or
/// external tool activity — i.e. it was discussion, questions, research,
/// reading and commands only. Such sessions are still real work: asks, plans
/// and decisions.
pub(crate) fn is_discussion_only(events: &[Event]) -> bool {
    !events.iter().any(|e| {
        matches!(e.kind.as_str(), "git_commit" | "file_write" | "git_status")
            || is_tool_activity(e)
    })
}

/// First non-empty `session_title` payload string across events, cleaned.
pub(crate) fn session_title(events: &[Event]) -> Option<String> {
    events
        .iter()
        .filter_map(|e| e.payload_str("session_title"))
        .map(|s| clean(&s, 160))
        .find(|s| !s.is_empty())
}

fn title_of(e: &Event) -> Option<String> {
    e.title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
}

fn prompt_text(e: &Event) -> Option<String> {
    title_of(e).or_else(|| {
        e.payload_str("text")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    })
}

fn assistant_text(e: &Event) -> Option<String> {
    title_of(e).or_else(|| {
        e.payload_str("text")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
    })
}

/// File path from a file event's payload, falling back to its title.
fn event_file(e: &Event) -> Option<String> {
    e.payload_str("file_path")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| title_of(e))
}

fn base_name(path: &str) -> String {
    let b = basename(Path::new(path));
    if b.is_empty() {
        path.to_string()
    } else {
        b
    }
}

/// Event kinds that indicate productive work followed a tool error.
fn is_success_work_kind(kind: &str) -> bool {
    matches!(
        kind,
        "file_write" | "file_read" | "command" | "tool_call" | "git_commit" | "assistant_text"
    )
}

/// Unique file paths contributed by `events`, preserving first-seen order.
fn unique_files(events: &[&Event]) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for e in events {
        if let Some(f) = event_file(e) {
            if seen.insert(f.clone()) {
                out.push(f);
            }
        }
    }
    out
}

pub fn summarize_session_rule(
    session: &Session,
    events: &[Event],
    project_name: &str,
) -> SessionSummary {
    let _ = session;

    let prompts: Vec<&Event> = events.iter().filter(|e| e.kind == "prompt").collect();
    let top_prompts: Vec<&Event> = prompts
        .iter()
        .copied()
        .filter(|e| !is_subagent_event(e))
        .collect();
    let commits: Vec<&Event> = events.iter().filter(|e| e.kind == "git_commit").collect();
    let writes: Vec<&Event> = events.iter().filter(|e| e.kind == "file_write").collect();
    let reads: Vec<&Event> = events.iter().filter(|e| e.kind == "file_read").collect();
    let commands: Vec<&Event> = events.iter().filter(|e| e.kind == "command").collect();
    let texts: Vec<&Event> = events.iter().filter(|e| e.kind == "assistant_text").collect();

    let discussion_only = is_discussion_only(events);
    let first_prompt_goal = top_prompts
        .iter()
        .filter_map(|e| prompt_text(e))
        .map(|p| clean(&first_line(&p), 160))
        .find(|s| !s.is_empty());

    // Goal: for discussion-only sessions the user's first ask wins over the
    // (often stale or generated) session title; otherwise the session title
    // wins, else the first top-level prompt, else the first commit subject,
    // else the first edited file, else the first tool-activity title, else
    // generic.
    let goal = match (discussion_only, first_prompt_goal) {
        (true, Some(p)) => p,
        (_, prompt_goal) => {
            if let Some(title) = session_title(events) {
                title
            } else if let Some(p) = prompt_goal {
                p
            } else if let Some(c) = commits.iter().find_map(|e| title_of(e)) {
                clean(&c, 160)
            } else if let Some(w) = writes.first() {
                let name = event_file(w)
                    .map(|p| base_name(&p))
                    .filter(|n| !n.is_empty())
                    .unwrap_or_else(|| "file".to_string());
                clean(&format!("Edit {}", name), 160)
            } else if let Some(t) = events
                .iter()
                .filter(|e| is_tool_activity(e))
                .find_map(|e| title_of(e))
            {
                clean(&first_line(&t), 160)
            } else {
                format!("Work on {} events", events.len())
            }
        }
    };

    // Outcome: commits > assistant text > edits > generic.
    let outcome = if !commits.is_empty() {
        let subjects: Vec<String> = commits
            .iter()
            .filter_map(|e| title_of(e))
            .map(|t| clean_words(&first_line(&t), 120))
            .filter(|s| !s.is_empty())
            .collect();
        let raw = if subjects.is_empty() {
            format!("Committed {}", commits.len())
        } else {
            format!("Committed {}: {}", commits.len(), subjects.join("; "))
        };
        truncate_words(&one_line(&redact_secrets(&raw)), 160)
    } else if let Some(t) = texts.iter().rev().filter_map(|e| assistant_text(e)).next() {
        clean_words(&first_line(&t), 160)
    } else if !writes.is_empty() {
        let files = unique_files(&writes);
        let n = if files.is_empty() {
            writes.len()
        } else {
            files.len()
        };
        let names: Vec<String> = files.iter().take(3).map(|p| base_name(p)).collect();
        let raw = if names.is_empty() {
            format!("Modified {} files", n)
        } else {
            format!("Modified {} files: {}", n, names.join(", "))
        };
        truncate_words(&one_line(&redact_secrets(&raw)), 160)
    } else {
        let activity = events.iter().filter(|e| is_tool_activity(e)).count();
        if activity > 0 {
            format!(
                "{} tool activity item{}",
                activity,
                if activity == 1 { "" } else { "s" }
            )
        } else {
            format!("Worked on {}", redact_secrets(project_name))
        }
    };

    // Discussion-only sessions often end with the user's final word or
    // decision (e.g. "let's go with X", "use config instead") after the
    // assistant's reply; capture it in the outcome.
    // Only when the user is actually following up: there is an assistant reply
    // in the session or more than one top-level prompt. A lone unanswered
    // prompt is already the goal and is not repeated as "Worked on X — user: …".
    let top_prompt_count = events
        .iter()
        .filter(|e| e.kind == "prompt" && !is_subagent_event(e))
        .count();
    let has_reply_or_followup = events.iter().any(|e| e.kind == "assistant_text") || top_prompt_count >= 2;
    let outcome = if discussion_only && has_reply_or_followup {
        match events.last() {
            Some(last) if last.kind == "prompt" && !is_subagent_event(last) => {
                let user = prompt_text(last)
                    .map(|t| clean(&first_line(&t), 120))
                    .unwrap_or_default();
                if user.is_empty() {
                    outcome
                } else {
                    truncate_words(&format!("{outcome} — user: {user}"), 240)
                }
            }
            _ => outcome,
        }
    } else {
        outcome
    };

    // Files touched: writes first, then reads; unique full paths, capped at 20.
    let mut seen_files = HashSet::new();
    let mut files_touched = Vec::new();
    for e in writes.iter().chain(reads.iter()) {
        if let Some(f) = event_file(e) {
            let f = redact_secrets(&f);
            if seen_files.insert(f.clone()) {
                files_touched.push(f);
                if files_touched.len() >= 20 {
                    break;
                }
            }
        }
    }

    // Commands: unique, redacted, truncated to 100 chars, capped at 10.
    let mut seen_cmds = HashSet::new();
    let mut commands_run = Vec::new();
    for e in &commands {
        let raw = e
            .payload_str("command")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| title_of(e));
        if let Some(c) = raw {
            let c = truncate_chars(&redact_secrets(&one_line(&c)), 100);
            if !c.is_empty() && seen_cmds.insert(c.clone()) {
                commands_run.push(c);
                if commands_run.len() >= 10 {
                    break;
                }
            }
        }
    }

    // Open questions: top-level prompts containing '?' that were never followed
    // by an assistant reply in the same session. A question the agent already
    // answered is not an open question. First line ≤120, capped at 3.
    let mut seen_q = HashSet::new();
    let mut open_questions = Vec::new();
    for (idx, e) in events.iter().enumerate() {
        if e.kind != "prompt" || is_subagent_event(e) {
            continue;
        }
        let answered = events[idx + 1..]
            .iter()
            .any(|later| later.kind == "assistant_text" && !is_subagent_event(later));
        if answered {
            continue;
        }
        let text = prompt_text(e);
        let is_question = text.as_deref().map(|t| t.contains('?')).unwrap_or(false)
            || e.payload_str("text")
                .map(|t| t.contains('?'))
                .unwrap_or(false);
        if is_question {
            if let Some(t) = text {
                let q = clean(&first_line(&t), 120);
                if !q.is_empty() && seen_q.insert(q.clone()) {
                    open_questions.push(q);
                    if open_questions.len() >= 3 {
                        break;
                    }
                }
            }
        }
    }

    // Blockers: first lines of top-level tool_error events that were NOT
    // recovered — an error followed later by successful work is a retry, not
    // a blocker. Errors that end the session remain blockers.
    let mut seen_b = HashSet::new();
    let mut blockers = Vec::new();
    for (idx, e) in events.iter().enumerate() {
        if e.kind != "tool_error" || is_subagent_event(e) {
            continue;
        }
        let recovered = events[idx + 1..]
            .iter()
            .any(|later| is_success_work_kind(&later.kind));
        if recovered {
            continue;
        }
        let raw = title_of(e).or_else(|| {
            e.payload_str("error")
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        });
        if let Some(t) = raw {
            let b = clean(&first_line(&t), 120);
            if !b.is_empty() && seen_b.insert(b.clone()) {
                blockers.push(b);
                if blockers.len() >= 3 {
                    break;
                }
            }
        }
    }

    // No evidence means no confidence, not full confidence.
    let confidence = if events.is_empty() {
        0.0
    } else {
        events
            .iter()
            .filter(|e| e.project_id.is_some())
            .count() as f64
            / events.len() as f64
    };

    SessionSummary {
        goal,
        outcome,
        project: redact_secrets(project_name),
        files_touched,
        commands_run,
        open_questions,
        blockers,
        confidence,
    }
}

/// Build the configured summarizer: `disabled` → timeline-only, everything else
/// (including `local`) → deterministic in this build. Never makes network calls.
pub fn build(cfg: &Config) -> Arc<dyn Summarizer> {
    if cfg.summarizer.provider.eq_ignore_ascii_case("disabled") {
        Arc::new(DisabledSummarizer)
    } else {
        Arc::new(DeterministicSummarizer {
            timezone: cfg.resolved_timezone_name(),
        })
    }
}

#[async_trait]
impl Summarizer for DeterministicSummarizer {
    async fn summarize_session(&self, input: SessionInput) -> Result<SessionSummary> {
        let project = input
            .session
            .summary
            .as_ref()
            .map(|s| s.project.trim().to_string())
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| "Unassigned".to_string());
        Ok(summarize_session_rule(
            &input.session,
            &input.events,
            &project,
        ))
    }

    async fn summarize_report(&self, input: ReportInput) -> Result<String> {
        let report = build_daily_report(&input.date, &input.timezone, &input.sessions);
        Ok(report.markdown)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn mk_event(id: &str, kind: &str, title: Option<&str>, payload: serde_json::Value, project: Option<&str>) -> Event {
        Event {
            id: id.to_string(),
            source: "test".to_string(),
            kind: kind.to_string(),
            started_at: "2026-12-25T09:00:00Z".to_string(),
            ended_at: None,
            project_id: project.map(|s| s.to_string()),
            title: title.map(|s| s.to_string()),
            payload_json: payload.to_string(),
            confidence: 0.0,
            created_at: "2026-12-25T09:00:00Z".to_string(),
        }
    }

    fn mk_session(id: &str, project_id: Option<&str>) -> Session {
        Session {
            id: id.to_string(),
            started_at: "2026-12-25T09:00:00Z".to_string(),
            ended_at: "2026-12-25T10:00:00Z".to_string(),
            project_id: project_id.map(|s| s.to_string()),
            summary: None,
            created_at: "2026-12-25T09:00:00Z".to_string(),
            event_ids: Vec::new(),
        }
    }

    #[test]
    fn commit_led_summary() {
        let events = vec![
            mk_event("evt_1", "prompt", Some("Fix the login redirect bug"), json!({}), Some("proj_a")),
            mk_event(
                "evt_2",
                "file_write",
                Some("/repo/src/login.rs"),
                json!({"file_path": "/repo/src/login.rs"}),
                Some("proj_a"),
            ),
            mk_event(
                "evt_3",
                "command",
                Some("cargo test"),
                json!({"command": "cargo test"}),
                Some("proj_a"),
            ),
            mk_event("evt_4", "git_commit", Some("fix: login redirect"), json!({}), Some("proj_a")),
        ];
        let s = summarize_session_rule(&mk_session("ses_x", Some("proj_a")), &events, "recap");

        assert_eq!(s.goal, "Fix the login redirect bug");
        assert_eq!(s.outcome, "Committed 1: fix: login redirect");
        assert_eq!(s.project, "recap");
        assert_eq!(s.files_touched, vec!["/repo/src/login.rs"]);
        assert_eq!(s.commands_run, vec!["cargo test"]);
        assert!(s.open_questions.is_empty());
        assert!(s.blockers.is_empty());
        assert_eq!(s.confidence, 1.0);
    }

    #[test]
    fn commit_goal_fallback_and_multiple_subjects() {
        let events = vec![
            mk_event("evt_1", "git_commit", Some("feat: one"), json!({}), None),
            mk_event("evt_2", "git_commit", Some("feat: two"), json!({}), None),
            mk_event("evt_3", "git_commit", Some("feat: three"), json!({}), Some("p")),
        ];
        let s = summarize_session_rule(&mk_session("ses_x", None), &events, "proj");
        assert_eq!(s.goal, "feat: one");
        assert_eq!(s.outcome, "Committed 3: feat: one; feat: two; feat: three");
        assert!((s.confidence - 1.0 / 3.0).abs() < 1e-9);
    }

    #[test]
    fn assistant_led_summary() {
        let events = vec![
            mk_event("evt_1", "prompt", Some("Refactor parser"), json!({}), Some("p")),
            mk_event("evt_2", "assistant_text", Some("first thought"), json!({}), Some("p")),
            mk_event(
                "evt_3",
                "assistant_text",
                Some("Refactored the parser\nand added tests"),
                json!({"text": "Refactored the parser\nand added tests"}),
                Some("p"),
            ),
            mk_event(
                "evt_4",
                "file_write",
                Some("/repo/src/parser.rs"),
                json!({"file_path": "/repo/src/parser.rs"}),
                Some("p"),
            ),
        ];
        let s = summarize_session_rule(&mk_session("ses_x", Some("p")), &events, "proj");
        assert_eq!(s.goal, "Refactor parser");
        assert_eq!(s.outcome, "Refactored the parser");
        assert_eq!(s.files_touched, vec!["/repo/src/parser.rs"]);
    }

    #[test]
    fn edit_only_summary() {
        let events = vec![
            mk_event("evt_1", "file_write", Some("/repo/src/a.rs"), json!({"file_path": "/repo/src/a.rs"}), Some("p")),
            mk_event("evt_2", "file_write", Some("/repo/src/b.rs"), json!({"file_path": "/repo/src/b.rs"}), Some("p")),
            mk_event("evt_3", "file_read", Some("/repo/src/c.rs"), json!({"file_path": "/repo/src/c.rs"}), Some("p")),
            mk_event("evt_4", "file_read", Some("/repo/src/a.rs"), json!({"file_path": "/repo/src/a.rs"}), Some("p")),
        ];
        let s = summarize_session_rule(&mk_session("ses_x", Some("p")), &events, "proj");
        assert_eq!(s.goal, "Edit a.rs");
        assert_eq!(s.outcome, "Modified 2 files: a.rs, b.rs");
        // Writes first, reads after; duplicates removed.
        assert_eq!(s.files_touched, vec!["/repo/src/a.rs", "/repo/src/b.rs", "/repo/src/c.rs"]);
    }

    #[test]
    fn error_and_question_summary() {
        let events = vec![
            mk_event("evt_1", "prompt", Some("Why does auth fail?"), json!({}), Some("p")),
            mk_event(
                "evt_2",
                "tool_error",
                Some("Error: permission denied\nstack trace here"),
                json!({}),
                Some("p"),
            ),
            mk_event("evt_3", "tool_error", Some("Error: permission denied"), json!({}), Some("p")),
            mk_event("evt_4", "prompt", Some("Try again?"), json!({}), None),
        ];
        let s = summarize_session_rule(&mk_session("ses_x", Some("p")), &events, "proj");
        assert_eq!(s.goal, "Why does auth fail?");
        // The session ends on a top-level user prompt (no writes/commits, so
        // discussion-only): the user's last word is appended to the outcome.
        assert_eq!(s.outcome, "Worked on proj — user: Try again?");
        assert_eq!(s.open_questions, vec!["Why does auth fail?", "Try again?"]);
        assert_eq!(s.blockers, vec!["Error: permission denied"]);
        assert_eq!(s.confidence, 0.75);
    }

    #[test]
    fn answered_question_is_not_open() {
        let events = vec![
            mk_event("evt_1", "prompt", Some("Why does auth fail?"), json!({}), Some("p")),
            mk_event(
                "evt_2",
                "assistant_text",
                Some("Because the token expired."),
                json!({}),
                Some("p"),
            ),
            mk_event("evt_3", "prompt", Some("And what about logout?"), json!({}), Some("p")),
            mk_event("evt_4", "tool_error", Some("permission denied"), json!({}), Some("p")),
        ];
        let s = summarize_session_rule(&mk_session("ses_x", Some("p")), &events, "proj");
        // The first question was answered by the agent; the second was not
        // (a trailing tool error is not an answer).
        assert_eq!(s.open_questions, vec!["And what about logout?"]);
        assert_eq!(s.blockers, vec!["permission denied"]);
    }

    #[test]
    fn no_prompt_fallback_goal() {
        let events = vec![
            mk_event("evt_1", "file_read", Some("/repo/src/a.rs"), json!({"file_path": "/repo/src/a.rs"}), None),
            mk_event("evt_2", "command", Some("ls -la"), json!({"command": "ls -la"}), None),
        ];
        let s = summarize_session_rule(&mk_session("ses_x", None), &events, "proj");
        assert_eq!(s.goal, "Work on 2 events");
        assert_eq!(s.outcome, "Worked on proj");
        assert_eq!(s.files_touched, vec!["/repo/src/a.rs"]);
        assert_eq!(s.commands_run, vec!["ls -la"]);
        assert_eq!(s.confidence, 0.0);
    }

    #[test]
    fn empty_events_confidence_is_zero() {
        let s = summarize_session_rule(&mk_session("ses_x", None), &[], "proj");
        assert_eq!(s.goal, "Work on 0 events");
        assert_eq!(s.outcome, "Worked on proj");
        assert_eq!(s.confidence, 0.0);
        assert!(s.files_touched.is_empty());
    }

    #[test]
    fn confidence_is_assigned_fraction() {
        let events = vec![
            mk_event("evt_1", "prompt", Some("Do it"), json!({}), Some("p")),
            mk_event("evt_2", "file_write", Some("/x"), json!({}), None),
            mk_event("evt_3", "command", Some("x"), json!({}), None),
            mk_event("evt_4", "prompt", Some("More"), json!({}), Some("p")),
        ];
        let s = summarize_session_rule(&mk_session("ses_x", Some("p")), &events, "proj");
        assert_eq!(s.confidence, 0.5);
    }

    #[test]
    fn limits_and_dedup_for_files_commands() {
        let mut events = Vec::new();
        for i in 0..25 {
            let path = format!("/repo/f{i}.rs");
            events.push(mk_event(
                &format!("evt_w{i}"),
                "file_write",
                Some(path.as_str()),
                json!({"file_path": path}),
                Some("p"),
            ));
        }
        // Duplicate write should not add another touched file.
        events.push(mk_event("evt_dup", "file_write", Some("/repo/f0.rs"), json!({"file_path": "/repo/f0.rs"}), Some("p")));
        for i in 0..12 {
            let cmd = format!("echo {i}");
            events.push(mk_event(&format!("evt_c{i}"), "command", Some(cmd.as_str()), json!({"command": cmd}), Some("p")));
        }
        let s = summarize_session_rule(&mk_session("ses_x", Some("p")), &events, "proj");
        assert_eq!(s.files_touched.len(), 20);
        assert_eq!(s.commands_run.len(), 10);
        assert_eq!(s.commands_run[0], "echo 0");
        assert_eq!(s.commands_run[9], "echo 9");
    }

    #[test]
    fn redacts_secrets_in_summary_fields() {
        let events = vec![
            mk_event("evt_1", "prompt", Some("Use API_KEY=supersecretvalue123 to call it"), json!({}), Some("p")),
            mk_event(
                "evt_2",
                "command",
                Some("curl -H 'Authorization: Bearer abcdefghijklmnop.qrstuv'"),
                json!({"command": "curl -H 'Authorization: Bearer abcdefghijklmnop.qrstuv'"}),
                Some("p"),
            ),
            mk_event(
                "evt_3",
                "tool_error",
                Some("failed token=abcdefghijklmnop"),
                json!({}),
                Some("p"),
            ),
        ];
        let s = summarize_session_rule(&mk_session("ses_x", Some("p")), &events, "proj");
        let all = format!("{:?} {:?} {:?} {:?}", s.goal, s.outcome, s.commands_run, s.blockers);
        assert!(!all.contains("supersecretvalue123"), "{all}");
        assert!(!all.contains("abcdefghijklmnop.qrstuv"), "{all}");
        assert!(!all.contains("token=abcdefghijklmnop"), "{all}");
        assert!(all.contains("[REDACTED]"));
    }

    #[test]
    fn outcome_truncated_to_160_chars() {
        let long_subject = "x".repeat(300);
        let events = vec![mk_event("evt_1", "git_commit", Some(long_subject.as_str()), json!({}), Some("p"))];
        let s = summarize_session_rule(&mk_session("ses_x", Some("p")), &events, "proj");
        assert!(s.outcome.chars().count() <= 160, "len {}", s.outcome.chars().count());
        assert!(s.goal.chars().count() <= 160);
    }

    #[tokio::test]
    async fn summarizer_uses_session_project_or_unassigned() {
        let summarizer = DeterministicSummarizer {
            timezone: "UTC".to_string(),
        };
        let mut session = mk_session("ses_1", Some("proj_1"));
        session.summary = Some(SessionSummary {
            project: "recap".to_string(),
            ..Default::default()
        });
        let input = SessionInput {
            session,
            events: vec![mk_event("evt_1", "prompt", Some("Do work"), json!({}), Some("proj_1"))],
        };
        let s = summarizer.summarize_session(input).await.unwrap();
        assert_eq!(s.project, "recap");

        let no_summary = SessionInput {
            session: mk_session("ses_2", None),
            events: vec![mk_event("evt_2", "prompt", Some("Do more"), json!({}), None)],
        };
        let s2 = summarizer.summarize_session(no_summary).await.unwrap();
        assert_eq!(s2.project, "Unassigned");
    }

    #[tokio::test]
    async fn summarizer_report_returns_rendered_markdown() {
        let summarizer = DeterministicSummarizer {
            timezone: "UTC".to_string(),
        };
        let mut session = mk_session("ses_abcdef012345", Some("proj_1"));
        let events = vec![
            mk_event("evt_1", "prompt", Some("Ship it"), json!({}), Some("proj_1")),
            mk_event("evt_2", "assistant_text", Some("Shipped the release"), json!({}), Some("proj_1")),
        ];
        session.summary = Some(summarize_session_rule(&session, &events, "recap"));
        let input = ReportInput {
            date: "2026-12-25".to_string(),
            timezone: "UTC".to_string(),
            period_start: "2026-12-25T00:00:00Z".to_string(),
            period_end: "2026-12-26T00:00:00Z".to_string(),
            projects: Vec::new(),
            sessions: vec![SessionInput { session, events }],
        };
        let md = summarizer.summarize_report(input).await.unwrap();
        assert!(md.starts_with("# Recap — 2026-12-25 (UTC)\n"), "{md}");
        assert!(md.contains("## recap"), "{md}");
        assert!(md.contains("- Ship it — Shipped the release [abcdef01]"), "{md}");
        assert!(md.ends_with('\n'));
    }

    #[test]
    fn session_title_wins_as_goal_for_work_sessions() {
        let events = vec![
            mk_event("evt_1", "prompt", Some("let's build this PRD"), json!({}), Some("p")),
            mk_event(
                "evt_2",
                "assistant_text",
                Some("Summary text"),
                json!({"session_title": "Refactor billing\nretry flow", "text": "Summary text"}),
                Some("p"),
            ),
            mk_event(
                "evt_3",
                "file_write",
                Some("/repo/src/billing.rs"),
                json!({"file_path": "/repo/src/billing.rs"}),
                Some("p"),
            ),
        ];
        let s = summarize_session_rule(&mk_session("ses_x", Some("p")), &events, "proj");
        assert_eq!(s.goal, "Refactor billing retry flow");
    }

    #[test]
    fn session_title_is_redacted_and_bounded() {
        let long_title = format!("Use API_KEY=supersecretvalue123 {}", "word ".repeat(60));
        let events = vec![
            mk_event("evt_1", "prompt", Some("raw prompt"), json!({}), Some("p")),
            mk_event(
                "evt_2",
                "assistant_text",
                Some("done"),
                json!({"session_title": long_title}),
                Some("p"),
            ),
            mk_event(
                "evt_3",
                "git_commit",
                Some("chore: work"),
                json!({}),
                Some("p"),
            ),
        ];
        let s = summarize_session_rule(&mk_session("ses_x", Some("p")), &events, "proj");
        assert!(s.goal.chars().count() <= 160, "{:?}", s.goal);
        assert!(!s.goal.contains("supersecretvalue123"), "{}", s.goal);
        assert!(s.goal.contains("[REDACTED]"), "{}", s.goal);
    }

    #[test]
    fn discussion_only_prefers_first_prompt_over_session_title() {
        let events = vec![
            mk_event(
                "evt_1",
                "prompt",
                Some("I was thinking to remove the commit things, will it be included?\nsecond line"),
                json!({}),
                Some("p"),
            ),
            mk_event(
                "evt_2",
                "assistant_text",
                Some("You're raising a real gap"),
                json!({"session_title": "Building PRD-Recap v0.2", "text": "You're raising a real gap"}),
                Some("p"),
            ),
        ];
        let s = summarize_session_rule(&mk_session("ses_x", Some("p")), &events, "proj");
        assert_eq!(
            s.goal,
            "I was thinking to remove the commit things, will it be included?"
        );
        assert_eq!(s.outcome, "You're raising a real gap");
    }

    #[test]
    fn discussion_only_appends_trailing_user_prompt_to_outcome() {
        let events = vec![
            mk_event("evt_1", "prompt", Some("Should we add config for retries?"), json!({}), Some("p")),
            mk_event(
                "evt_2",
                "assistant_text",
                Some("Both options work; config is more flexible."),
                json!({"session_title": "Retry tuning"}),
                Some("p"),
            ),
            mk_event("evt_3", "prompt", Some("let's go with config"), json!({}), Some("p")),
        ];
        let s = summarize_session_rule(&mk_session("ses_x", Some("p")), &events, "proj");
        assert_eq!(s.goal, "Should we add config for retries?");
        assert_eq!(
            s.outcome,
            "Both options work; config is more flexible. — user: let's go with config"
        );
    }

    #[test]
    fn discussion_only_long_trailing_prompt_outcome_is_bounded() {
        let long_prompt = "decision ".repeat(60);
        let events = vec![
            mk_event("evt_1", "prompt", Some("Plan the work"), json!({}), Some("p")),
            mk_event("evt_2", "assistant_text", Some("Here is a plan."), json!({}), Some("p")),
            mk_event("evt_3", "prompt", Some(long_prompt.as_str()), json!({}), Some("p")),
        ];
        let s = summarize_session_rule(&mk_session("ses_x", Some("p")), &events, "proj");
        assert!(s.outcome.chars().count() <= 240, "{:?}", s.outcome);
        assert!(s.outcome.contains(" — user: "), "{:?}", s.outcome);
        assert!(s.outcome.ends_with('…'), "{:?}", s.outcome);
    }

    #[test]
    fn discussion_only_last_assistant_reply_has_no_user_suffix() {
        let events = vec![
            mk_event("evt_1", "prompt", Some("How does sessionization work?"), json!({}), Some("p")),
            mk_event(
                "evt_2",
                "assistant_text",
                Some("Sessions split after a 25 minute gap."),
                json!({"session_title": "Sessionization"}),
                Some("p"),
            ),
        ];
        let s = summarize_session_rule(&mk_session("ses_x", Some("p")), &events, "proj");
        assert_eq!(s.goal, "How does sessionization work?");
        assert_eq!(s.outcome, "Sessions split after a 25 minute gap.");
        assert!(!s.outcome.contains(" — user: "), "{}", s.outcome);
    }

    #[test]
    fn work_sessions_keep_session_title_goal() {
        for work_event in [
            mk_event("evt_w", "git_commit", Some("feat: work"), json!({}), Some("p")),
            mk_event(
                "evt_w",
                "file_write",
                Some("/repo/src/a.rs"),
                json!({"file_path": "/repo/src/a.rs"}),
                Some("p"),
            ),
            mk_event(
                "evt_w",
                "gitlab_mr",
                Some("accepted MR !7: Add retry"),
                json!({"project_path": "acme/repo"}),
                Some("p"),
            ),
        ] {
            let events = vec![
                mk_event("evt_1", "prompt", Some("please fix the retry flow"), json!({}), Some("p")),
                mk_event(
                    "evt_2",
                    "assistant_text",
                    Some("Done"),
                    json!({"session_title": "Fix retry flow"}),
                    Some("p"),
                ),
                work_event,
            ];
            let s = summarize_session_rule(&mk_session("ses_x", Some("p")), &events, "proj");
            assert_eq!(s.goal, "Fix retry flow");
        }
    }

    #[test]
    fn read_only_research_session_uses_prompt_as_goal() {
        let events = vec![
            mk_event(
                "evt_1",
                "prompt",
                Some("How does the retry logic handle jitter?"),
                json!({"session_title": "Researching retry"}),
                Some("p"),
            ),
            mk_event(
                "evt_2",
                "file_read",
                Some("/repo/src/retry.rs"),
                json!({"file_path": "/repo/src/retry.rs"}),
                Some("p"),
            ),
            mk_event(
                "evt_3",
                "command",
                Some("rg jitter"),
                json!({"command": "rg jitter"}),
                Some("p"),
            ),
            mk_event(
                "evt_4",
                "assistant_text",
                Some("It adds full jitter up to the next backoff slot."),
                json!({"session_title": "Researching retry"}),
                Some("p"),
            ),
        ];
        let s = summarize_session_rule(&mk_session("ses_x", Some("p")), &events, "proj");
        assert_eq!(s.goal, "How does the retry logic handle jitter?");
        // Answered question is not open; outcome stays the assistant reply.
        assert!(s.open_questions.is_empty());
        assert_eq!(s.outcome, "It adds full jitter up to the next backoff slot.");
    }

    #[test]
    fn subagent_prompt_is_not_chosen_as_goal_for_discussion_sessions() {
        let events = vec![
            mk_event(
                "evt_1",
                "prompt",
                Some("You are a subagent spawned to explore"),
                json!({"is_subagent": true}),
                Some("p"),
            ),
            mk_event(
                "evt_2",
                "assistant_text",
                Some("Explored the repo"),
                json!({"session_title": "Explore retry module"}),
                Some("p"),
            ),
        ];
        let s = summarize_session_rule(&mk_session("ses_x", Some("p")), &events, "proj");
        assert_eq!(s.goal, "Explore retry module");
        assert!(!s.outcome.contains(" — user: "), "{}", s.outcome);
    }

    #[test]
    fn discussion_only_trailing_subagent_prompt_is_not_appended() {
        let events = vec![
            mk_event("evt_1", "prompt", Some("Explain retries"), json!({}), Some("p")),
            mk_event("evt_2", "assistant_text", Some("Sure."), json!({}), Some("p")),
            mk_event(
                "evt_3",
                "prompt",
                Some("subagent follow-up"),
                json!({"is_subagent": true}),
                Some("p"),
            ),
        ];
        let s = summarize_session_rule(&mk_session("ses_x", Some("p")), &events, "proj");
        assert_eq!(s.outcome, "Sure.");
        assert!(!s.outcome.contains("user:"), "{}", s.outcome);
    }

    #[test]
    fn subagent_prompts_are_ignored_for_goal_questions_and_blockers() {
        let events = vec![
            mk_event("evt_1", "prompt", Some("Fix login"), json!({}), Some("p")),
            mk_event(
                "evt_2",
                "prompt",
                Some("You are a subagent spawned by another session?"),
                json!({"is_subagent": true}),
                Some("p"),
            ),
            mk_event(
                "evt_3",
                "tool_error",
                Some("subagent failure"),
                json!({"is_subagent": true}),
                Some("p"),
            ),
        ];
        let s = summarize_session_rule(&mk_session("ses_x", Some("p")), &events, "proj");
        assert_eq!(s.goal, "Fix login");
        assert!(s.open_questions.is_empty(), "{:?}", s.open_questions);
        assert!(s.blockers.is_empty(), "{:?}", s.blockers);
    }

    #[test]
    fn subagent_prompt_never_becomes_goal_when_no_top_level_prompt() {
        let events = vec![mk_event(
            "evt_1",
            "prompt",
            Some("You are a subagent..."),
            json!({"is_subagent": true}),
            Some("p"),
        )];
        let s = summarize_session_rule(&mk_session("ses_x", Some("p")), &events, "proj");
        assert_eq!(s.goal, "Work on 1 events");
        assert!(s.open_questions.is_empty());
    }

    #[test]
    fn top_level_questions_only() {
        let events = vec![
            mk_event("evt_1", "prompt", Some("Why does auth fail?"), json!({}), Some("p")),
            mk_event(
                "evt_2",
                "prompt",
                Some("Subagent question?"),
                json!({"is_subagent": true}),
                Some("p"),
            ),
        ];
        let s = summarize_session_rule(&mk_session("ses_x", Some("p")), &events, "proj");
        assert_eq!(s.open_questions, vec!["Why does auth fail?"]);
    }

    #[test]
    fn recovered_mid_session_errors_are_not_blockers() {
        let events = vec![
            mk_event("evt_1", "prompt", Some("Fix parser"), json!({}), Some("p")),
            mk_event("evt_2", "tool_error", Some("edit failed: not found"), json!({}), Some("p")),
            mk_event(
                "evt_3",
                "file_write",
                Some("/repo/src/parser.rs"),
                json!({"file_path": "/repo/src/parser.rs"}),
                Some("p"),
            ),
            mk_event("evt_4", "assistant_text", Some("Fixed the parser"), json!({}), Some("p")),
        ];
        let s = summarize_session_rule(&mk_session("ses_x", Some("p")), &events, "proj");
        assert!(s.blockers.is_empty(), "{:?}", s.blockers);
        assert_eq!(s.outcome, "Fixed the parser");
    }

    #[test]
    fn terminal_error_remains_blocker() {
        let events = vec![
            mk_event("evt_1", "prompt", Some("Fix parser"), json!({}), Some("p")),
            mk_event("evt_2", "assistant_text", Some("Almost done"), json!({}), Some("p")),
            mk_event("evt_3", "tool_error", Some("Error: permission denied"), json!({}), Some("p")),
        ];
        let s = summarize_session_rule(&mk_session("ses_x", Some("p")), &events, "proj");
        assert_eq!(s.blockers, vec!["Error: permission denied"]);
        assert_eq!(s.outcome, "Almost done");
    }

    #[test]
    fn error_followed_only_by_prompt_remains_blocker() {
        let events = vec![
            mk_event("evt_1", "tool_error", Some("glob failed"), json!({}), Some("p")),
            mk_event("evt_2", "prompt", Some("Try again"), json!({}), Some("p")),
        ];
        let s = summarize_session_rule(&mk_session("ses_x", Some("p")), &events, "proj");
        assert_eq!(s.blockers, vec!["glob failed"]);
    }

    #[test]
    fn every_success_kind_recovers_an_earlier_error() {
        for kind in [
            "file_write",
            "file_read",
            "command",
            "tool_call",
            "git_commit",
            "assistant_text",
        ] {
            let events = vec![
                mk_event("evt_1", "prompt", Some("Do work"), json!({}), Some("p")),
                mk_event("evt_2", "tool_error", Some("transient failure"), json!({}), Some("p")),
                mk_event("evt_3", kind, Some("ok"), json!({}), Some("p")),
            ];
            let s = summarize_session_rule(&mk_session("ses_x", Some("p")), &events, "proj");
            assert!(s.blockers.is_empty(), "kind {kind}: {:?}", s.blockers);
        }
    }

    #[test]
    fn truncate_words_prefers_word_boundaries() {
        assert_eq!(truncate_words("hello world", 20), "hello world");
        assert_eq!(truncate_words("hello world", 8), "hello…");
        assert_eq!(truncate_words("commit fixes; tests pass", 18), "commit fixes…");
        assert_eq!(truncate_words("xxxxxxxxxx", 5), "xxxx…");
        assert_eq!(truncate_words("abc", 0), "");
        let t = truncate_words("one two three four", 12);
        assert!(t.chars().count() <= 12, "{t}");
        assert!(t.ends_with('…'), "{t}");
    }

    #[test]
    fn outcome_truncation_stays_on_word_boundary() {
        let subject = format!("feat: {}", "word ".repeat(20).trim());
        let events = vec![
            mk_event("evt_1", "git_commit", Some(subject.as_str()), json!({}), Some("p")),
            mk_event("evt_2", "git_commit", Some(subject.as_str()), json!({}), Some("p")),
        ];
        let s = summarize_session_rule(&mk_session("ses_x", Some("p")), &events, "proj");
        assert!(s.outcome.chars().count() <= 160, "{:?}", s.outcome);
        assert!(s.outcome.ends_with('…'), "{:?}", s.outcome);
        let last = s.outcome
            .trim_end_matches('…')
            .split_whitespace()
            .last()
            .unwrap();
        assert_eq!(last, "word", "{:?}", s.outcome);
    }

    #[test]
    fn is_tool_activity_kinds() {
        let activity = |kind: &str| {
            mk_event("evt_1", kind, None, json!({}), None)
        };
        assert!(is_tool_activity(&activity("gitlab_push")));
        assert!(is_tool_activity(&activity("gitlab_mr")));
        assert!(is_tool_activity(&activity("jira_issue")));
        assert!(!is_tool_activity(&activity("git_commit")));
        assert!(!is_tool_activity(&activity("prompt")));
        assert!(!is_tool_activity(&activity("gitlab")));
    }

    #[test]
    fn activity_only_session_goal_and_outcome() {
        let events = vec![
            mk_event(
                "evt_1",
                "gitlab_push",
                Some("pushed to royhananwar/ledgerly:main"),
                json!({"project_path": "royhananwar/ledgerly"}),
                Some("p"),
            ),
            mk_event(
                "evt_2",
                "gitlab_mr",
                Some("accepted MR !7: Add billing retry"),
                json!({"project_path": "royhananwar/ledgerly"}),
                Some("p"),
            ),
        ];
        let s = summarize_session_rule(&mk_session("ses_x", Some("p")), &events, "ledgerly");
        assert_eq!(s.goal, "pushed to royhananwar/ledgerly:main");
        assert_eq!(s.outcome, "2 tool activity items");
        assert_eq!(s.confidence, 1.0);
        assert!(s.blockers.is_empty());
        assert!(s.open_questions.is_empty());
        assert!(s.files_touched.is_empty());

        let one = summarize_session_rule(&mk_session("ses_x", Some("p")), &events[..1], "ledgerly");
        assert_eq!(one.outcome, "1 tool activity item");
    }

    #[test]
    fn assistant_outcome_truncates_at_word_boundary() {
        let text = "alpha ".repeat(50);
        let events = vec![
            mk_event("evt_1", "prompt", Some("Do it"), json!({}), Some("p")),
            mk_event(
                "evt_2",
                "assistant_text",
                Some(text.trim()),
                json!({"text": text.trim()}),
                Some("p"),
            ),
        ];
        let s = summarize_session_rule(&mk_session("ses_x", Some("p")), &events, "proj");
        assert!(s.outcome.chars().count() <= 160, "{:?}", s.outcome);
        assert!(s.outcome.ends_with('…'), "{:?}", s.outcome);
        assert_eq!(
            s.outcome
                .trim_end_matches('…')
                .split_whitespace()
                .last()
                .unwrap(),
            "alpha"
        );
    }
}
