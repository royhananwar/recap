//! Daily report builder + plain/raw renderers.

use crate::models::{DailyReport, Event, ProjectReport, ReportBullet};
use crate::summarize::deterministic::{
    is_subagent_event, is_tool_activity, session_title, truncate_words,
};
use crate::summarize::SessionInput;
use crate::util::{local_hhmm, now_rfc3339, one_line, parse_tz, redact_secrets, short_id};
use chrono_tz::Tz;
use std::collections::{HashMap, HashSet};

const UNASSIGNED: &str = "Unassigned";

fn first_line(s: &str) -> String {
    s.lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .to_string()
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

#[allow(dead_code)] // shared helper for future report formats
fn event_file(e: &Event) -> Option<String> {
    e.payload_str("file_path")
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| title_of(e))
}

/// Unique file paths for a slice of file events, preserving first-seen order.
#[allow(dead_code)] // shared helper for future report formats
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

/// Event ids of events matching `include`, in chronological order, deduplicated.
fn evidence(events: &[Event], mut include: impl FnMut(&Event) -> bool) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for e in events {
        if include(e) && seen.insert(e.id.clone()) {
            out.push(e.id.clone());
        }
    }
    out
}

fn make_bullet(text: &str, session_id: &str, event_ids: Vec<String>) -> ReportBullet {
    ReportBullet {
        text: one_line(&redact_secrets(text)),
        session_ids: vec![session_id.to_string()],
        event_ids,
    }
}

fn project_name_for(input: &SessionInput) -> String {
    if input.session.project_id.is_none() {
        return UNASSIGNED.to_string();
    }
    input
        .session
        .summary
        .as_ref()
        .map(|s| s.project.trim().to_string())
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| UNASSIGNED.to_string())
}

struct SessionBullets {
    completed: Vec<ReportBullet>,
    in_progress: Vec<ReportBullet>,
    loose_ends: Vec<ReportBullet>,
}

/// Build completed / in-progress / loose-end bullets for one session.
///
/// `goal_time_range` is `Some((start, end))` when the session's goal repeats
/// within its project section; the range is appended to the goal text used in
/// bullets so identical titles stay distinguishable.
fn session_bullets(
    input: &SessionInput,
    goal_time_range: Option<(String, String)>,
) -> SessionBullets {
    let session = &input.session;
    let events = &input.events;
    let sid = session.id.as_str();

    // Trivial sessions (no prompt, commit, assistant text, edit, or tool
    // activity — e.g. a lone failed glob or a few file reads) contribute
    // nothing to the report.
    let trivial = !events.iter().any(|e| {
        matches!(
            e.kind.as_str(),
            "prompt" | "git_commit" | "assistant_text" | "file_write"
        ) || is_tool_activity(e)
    });
    if trivial {
        return SessionBullets {
            completed: Vec::new(),
            in_progress: Vec::new(),
            loose_ends: Vec::new(),
        };
    }

    let commits: Vec<&Event> = events.iter().filter(|e| e.kind == "git_commit").collect();
    let statuses: Vec<&Event> = events.iter().filter(|e| e.kind == "git_status").collect();
    let writes: Vec<&Event> = events.iter().filter(|e| e.kind == "file_write").collect();
    let texts: Vec<&Event> = events.iter().filter(|e| e.kind == "assistant_text").collect();
    let prompts: Vec<&Event> = events.iter().filter(|e| e.kind == "prompt").collect();

    let summary = session.summary.clone().unwrap_or_default();

    let goal = {
        let from_summary = summary.goal.trim();
        let raw = if !from_summary.is_empty() {
            from_summary.to_string()
        } else if let Some(title) = session_title(events) {
            title
        } else if let Some(t) = prompts
            .iter()
            .filter(|e| !is_subagent_event(e))
            .find_map(|e| prompt_text(e))
        {
            truncate_words(&one_line(&redact_secrets(&first_line(&t))), 160)
        } else if let Some(t) = events
            .iter()
            .filter(|e| is_tool_activity(e))
            .find_map(|e| title_of(e))
        {
            truncate_words(&one_line(&redact_secrets(&first_line(&t))), 160)
        } else {
            "Worked on session".to_string()
        };
        one_line(&redact_secrets(&raw))
    };
    let display_goal = match &goal_time_range {
        Some((start, end)) => format!("{goal} ({start}–{end})"),
        None => goal.clone(),
    };
    let outcome = summary.outcome.trim().to_string();
    let blockers: Vec<String> = summary
        .blockers
        .iter()
        .map(|b| b.trim().to_string())
        .filter(|b| !b.is_empty())
        .collect();
    let open_questions: Vec<String> = summary
        .open_questions
        .iter()
        .map(|q| q.trim().to_string())
        .filter(|q| !q.is_empty())
        .collect();

    let first_prompt_id = prompts
        .iter()
        .find(|e| !is_subagent_event(e))
        .or_else(|| prompts.first())
        .map(|e| e.id.clone());

    // ---- Completed ----
    let mut completed = Vec::new();
    // Edit-only sessions have no completion signal (no commit, no final
    // assistant text), so they are reported as in-progress instead. A session
    // with unrecovered blockers is not reported as completed.
    if !commits.is_empty() || (!texts.is_empty() && blockers.is_empty()) {
        if !commits.is_empty() {
            let subjects: Vec<String> = commits
                .iter()
                .filter_map(|e| title_of(e))
                .map(|t| one_line(&redact_secrets(&first_line(&t))))
                .filter(|s| !s.is_empty())
                .collect();
            let raw = if subjects.is_empty() {
                format!("{} — committed {}", display_goal, commits.len())
            } else {
                format!(
                    "{} — committed {}: {}",
                    display_goal,
                    commits.len(),
                    subjects.join("; ")
                )
            };
            let text = truncate_words(&one_line(&redact_secrets(&raw)), 180);
            let ev = evidence(events, |e| {
                e.kind == "git_commit" || Some(&e.id) == first_prompt_id.as_ref()
            });
            completed.push(make_bullet(&text, sid, ev));
        } else if !texts.is_empty() {
            let outcome_first = first_line(&outcome);
            let text = if outcome.is_empty()
                || outcome_first.is_empty()
                || one_line(&outcome) == one_line(&goal)
            {
                display_goal.clone()
            } else {
                format!("{} — {}", display_goal, truncate_words(&outcome_first, 140))
            };
            let ev = evidence(events, |e| {
                e.kind == "assistant_text"
                    || e.kind == "file_write"
                    || Some(&e.id) == first_prompt_id.as_ref()
            });
            completed.push(make_bullet(&truncate_words(&text, 200), sid, ev));
        }
    }

    // Tool activity (GitLab / Jira) from external collectors: append up to 5
    // bullets in chronological order, each evidenced by its own event. Shown
    // even when the session has blockers, since the activity itself completed.
    let activity: Vec<&Event> = events.iter().filter(|e| is_tool_activity(e)).collect();
    let mut seen_activity: HashSet<String> = HashSet::new();
    let mut emitted_activity = 0usize;
    for e in activity {
        if emitted_activity >= 5 {
            break;
        }
        let label = if e.kind.starts_with("gitlab_") {
            "GitLab"
        } else if e.kind.starts_with("jira_") {
            "Jira"
        } else {
            "Activity"
        };
        let title = title_of(e)
            .map(|t| one_line(&redact_secrets(&first_line(&t))))
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| {
                if label == "Activity" {
                    e.kind.clone()
                } else {
                    format!("{label} activity")
                }
            });
        let text = truncate_words(&format!("{label}: {title}"), 180);
        // Identical activity (e.g. several pushes to the same branch with the
        // same commit title) is collapsed to one bullet to keep the report readable.
        if !seen_activity.insert(text.clone()) {
            continue;
        }
        completed.push(make_bullet(&text, sid, vec![e.id.clone()]));
        emitted_activity += 1;
    }

    // ---- In progress ----
    // Blockers live only in Loose ends, never here.
    let mut in_progress = Vec::new();
    let pure_edits = commits.is_empty() && texts.is_empty() && !writes.is_empty();
    if let Some(st) = statuses.last() {
        let files_len = st
            .payload()
            .get("files")
            .and_then(|v| v.as_array())
            .map(|a| a.len());
        let text = match files_len {
            Some(1) => "Uncommitted changes in 1 file".to_string(),
            Some(n) if n > 1 => format!("Uncommitted changes in {} files", n),
            _ => match title_of(st) {
                Some(t) => t,
                None => "Uncommitted changes".to_string(),
            },
        };
        let ev = evidence(events, |e| e.kind == "git_status");
        in_progress.push(make_bullet(&text, sid, ev));
    } else if pure_edits {
        let text = format!("In progress: {}", display_goal);
        let ev = evidence(events, |e| e.kind == "prompt" || e.kind == "file_write");
        in_progress.push(make_bullet(&text, sid, ev));
    }

    // ---- Loose ends ----
    let mut loose_ends = Vec::new();
    for b in blockers.iter().take(3) {
        let b = one_line(&redact_secrets(b));
        if b.is_empty() {
            continue;
        }
        let text = truncate_words(&format!("Blocked: {}", b), 160);
        let ev = evidence(events, |e| {
            e.kind == "tool_error" || Some(&e.id) == first_prompt_id.as_ref()
        });
        loose_ends.push(make_bullet(&text, sid, ev));
    }
    let question_prompt_ids: HashSet<String> = prompts
        .iter()
        .filter(|e| !is_subagent_event(e))
        .filter(|e| {
            prompt_text(e)
                .map(|t| t.contains('?'))
                .unwrap_or(false)
        })
        .map(|e| e.id.clone())
        .collect();
    for q in open_questions.iter().take(3) {
        let q = one_line(&redact_secrets(q));
        if q.is_empty() {
            continue;
        }
        let text = truncate_words(&format!("Open: {}", q), 120);
        let ev = if question_prompt_ids.is_empty() {
            evidence(events, |e| e.kind == "prompt")
        } else {
            evidence(events, |e| question_prompt_ids.contains(&e.id))
        };
        loose_ends.push(make_bullet(&text, sid, ev));
    }

    SessionBullets {
        completed,
        in_progress,
        loose_ends,
    }
}

/// Normalized (trimmed, lowercase, non-empty) goal key used to detect
/// repeated goal titles within a project section.
fn goal_key(input: &SessionInput) -> Option<String> {
    input
        .session
        .summary
        .as_ref()
        .map(|s| s.goal.trim().to_lowercase())
        .filter(|g| !g.is_empty())
}

pub fn build_daily_report(date: &str, timezone: &str, sessions: &[SessionInput]) -> DailyReport {
    let tz = parse_tz(timezone).unwrap_or(Tz::UTC);
    let mut groups: HashMap<String, Vec<&SessionInput>> = HashMap::new();
    for input in sessions {
        groups
            .entry(project_name_for(input))
            .or_default()
            .push(input);
    }

    let mut built: Vec<(ProjectReport, usize)> = Vec::new();
    for (project, group) in groups {
        let mut goal_counts: HashMap<String, usize> = HashMap::new();
        for input in &group {
            if let Some(key) = goal_key(input) {
                *goal_counts.entry(key).or_default() += 1;
            }
        }
        let mut count = 0usize;
        let mut pr = ProjectReport {
            project,
            completed: Vec::new(),
            in_progress: Vec::new(),
            loose_ends: Vec::new(),
        };
        for input in group {
            let goal_time_range = goal_key(input).and_then(|key| {
                if goal_counts.get(&key).copied().unwrap_or(0) < 2 {
                    return None;
                }
                let s = &input.session;
                Some((
                    local_hhmm(&s.started_at, tz),
                    local_hhmm(&s.ended_at, tz),
                ))
            });
            let b = session_bullets(input, goal_time_range);
            // Trivial / empty sessions do not contribute a project section or count.
            if b.completed.is_empty() && b.in_progress.is_empty() && b.loose_ends.is_empty() {
                continue;
            }
            count += 1;
            pr.completed.extend(b.completed);
            pr.in_progress.extend(b.in_progress);
            pr.loose_ends.extend(b.loose_ends);
        }
        if count > 0 {
            built.push((pr, count));
        }
    }

    // Order: projects with a completed bullet first, then session count desc,
    // then "Unassigned" last among ties, then name asc.
    built.sort_by(|(a, ac), (b, bc)| {
        let a_has = !a.completed.is_empty();
        let b_has = !b.completed.is_empty();
        b_has.cmp(&a_has)
            .then_with(|| bc.cmp(ac))
            .then_with(|| {
                (a.project == UNASSIGNED).cmp(&(b.project == UNASSIGNED))
            })
            .then_with(|| a.project.cmp(&b.project))
    });

    let projects: Vec<ProjectReport> = built.into_iter().map(|(p, _)| p).collect();
    let mut report = DailyReport {
        date: date.to_string(),
        timezone: timezone.to_string(),
        generated_at: now_rfc3339(),
        projects,
        markdown: String::new(),
    };
    report.markdown = render_plain(&report);
    report
}

fn bullet_line(b: &ReportBullet) -> String {
    if b.session_ids.is_empty() {
        format!("- {}", b.text)
    } else {
        let ids: Vec<String> = b
            .session_ids
            .iter()
            .map(|id| format!("[{}]", short_id(id)))
            .collect();
        format!("- {} {}", b.text, ids.join(" "))
    }
}

pub fn render_plain(report: &DailyReport) -> String {
    let mut out = format!("# Recap — {} ({})\n", report.date, report.timezone);
    let has_activity = report.projects.iter().any(|p| {
        !p.completed.is_empty() || !p.in_progress.is_empty() || !p.loose_ends.is_empty()
    });
    if !has_activity {
        out.push_str("\nNo activity recorded for this day.\n");
        return out;
    }

    for p in &report.projects {
        if p.completed.is_empty() && p.in_progress.is_empty() && p.loose_ends.is_empty() {
            continue;
        }
        let heading = project_heading(&p.project);
        out.push_str(&format!("\n## {}\n", heading));
        if heading == UNASSIGNED {
            for b in p
                .completed
                .iter()
                .chain(p.in_progress.iter())
                .chain(p.loose_ends.iter())
            {
                out.push_str(&bullet_line(b));
                out.push('\n');
            }
            continue;
        }
        let sections: [(&str, &Vec<ReportBullet>); 3] = [
            ("Completed", &p.completed),
            ("In progress", &p.in_progress),
            ("Loose ends", &p.loose_ends),
        ];
        for (title, bullets) in sections {
            if bullets.is_empty() {
                continue;
            }
            out.push_str(&format!("\n### {}\n", title));
            for b in bullets {
                out.push_str(&bullet_line(b));
                out.push('\n');
            }
        }
    }
    out
}

/// Sanitized project heading: project names are user-controlled (renames) or
/// derived from folder names, so keep them single-line and redacted.
fn project_heading(name: &str) -> String {
    let clean = one_line(&redact_secrets(name));
    if clean.is_empty() {
        "Unassigned".to_string()
    } else {
        clean
    }
}

pub fn render_raw(
    report: &DailyReport,
    events: &HashMap<String, Event>,
    timezone: &str,
) -> String {
    let tz = parse_tz(timezone).unwrap_or(Tz::UTC);
    let has_activity = report.projects.iter().any(|p| {
        !p.completed.is_empty() || !p.in_progress.is_empty() || !p.loose_ends.is_empty()
    });
    let mut out = format!("# Recap — {} ({})\n", report.date, report.timezone);
    if !has_activity {
        out.push_str("\nNo activity recorded for this day.\n");
        return out;
    }

    // Walk the report structure directly (same order as `render_plain`) so
    // identical-looking bullets in different sections keep their own evidence.
    let push_bullet = |out: &mut String, b: &ReportBullet| {
        out.push_str(&bullet_line(b));
        out.push('\n');
        for id in &b.event_ids {
            if let Some(ev) = events.get(id) {
                let title = ev
                    .title
                    .as_deref()
                    .map(|t| one_line(&redact_secrets(t)))
                    .filter(|t| !t.is_empty())
                    .unwrap_or_else(|| "(no title)".to_string());
                out.push_str(&format!(
                    "  - [{}] {} {}: {}\n",
                    ev.id,
                    local_hhmm(&ev.started_at, tz),
                    ev.kind,
                    title
                ));
            }
        }
    };

    for p in &report.projects {
        if p.completed.is_empty() && p.in_progress.is_empty() && p.loose_ends.is_empty() {
            continue;
        }
        let heading = project_heading(&p.project);
        out.push_str(&format!("\n## {}\n", heading));
        if heading == UNASSIGNED {
            for b in p
                .completed
                .iter()
                .chain(p.in_progress.iter())
                .chain(p.loose_ends.iter())
            {
                push_bullet(&mut out, b);
            }
            continue;
        }
        let sections: [(&str, &Vec<ReportBullet>); 3] = [
            ("Completed", &p.completed),
            ("In progress", &p.in_progress),
            ("Loose ends", &p.loose_ends),
        ];
        for (title, bullets) in sections {
            if bullets.is_empty() {
                continue;
            }
            out.push_str(&format!("\n### {}\n", title));
            for b in bullets {
                push_bullet(&mut out, b);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Session, SessionSummary};
    use serde_json::json;

    fn mk_event(
        id: &str,
        kind: &str,
        title: &str,
        started_at: &str,
        payload: serde_json::Value,
        project: Option<&str>,
    ) -> Event {
        Event {
            id: id.to_string(),
            source: "test".to_string(),
            kind: kind.to_string(),
            started_at: started_at.to_string(),
            ended_at: None,
            project_id: project.map(|s| s.to_string()),
            title: if title.is_empty() {
                None
            } else {
                Some(title.to_string())
            },
            payload_json: payload.to_string(),
            confidence: 0.0,
            created_at: "2026-12-25T00:00:00Z".to_string(),
        }
    }

    fn mk_session(id: &str, project_id: Option<&str>, summary: SessionSummary) -> Session {
        Session {
            id: id.to_string(),
            started_at: "2026-12-25T02:00:00Z".to_string(),
            ended_at: "2026-12-25T03:00:00Z".to_string(),
            project_id: project_id.map(|s| s.to_string()),
            summary: Some(summary),
            created_at: "2026-12-25T00:00:00Z".to_string(),
            event_ids: Vec::new(),
        }
    }

    fn summary(project: &str, goal: &str, outcome: &str) -> SessionSummary {
        SessionSummary {
            goal: goal.to_string(),
            outcome: outcome.to_string(),
            project: project.to_string(),
            confidence: 1.0,
            ..Default::default()
        }
    }

    fn commit_session() -> SessionInput {
        let events = vec![
            mk_event("evt_p1", "prompt", "Fix the login bug", "2026-12-25T02:00:00Z", json!({}), Some("proj_a")),
            mk_event("evt_w1", "file_write", "/repo/src/login.rs", "2026-12-25T02:10:00Z", json!({"file_path": "/repo/src/login.rs"}), Some("proj_a")),
            mk_event("evt_c1", "git_commit", "fix: login redirect", "2026-12-25T02:30:00Z", json!({"hash": "abc"}), Some("proj_a")),
        ];
        SessionInput {
            session: mk_session(
                "ses_aaaa11112222",
                Some("proj_a"),
                summary("acme", "Fix the login bug", "Committed 1: fix: login redirect"),
            ),
            events,
        }
    }

    fn assistant_session() -> SessionInput {
        let events = vec![
            mk_event("evt_p2", "prompt", "Refactor parser", "2026-12-25T03:00:00Z", json!({}), Some("proj_a")),
            mk_event("evt_t1", "assistant_text", "Refactored parser\nAdded tests", "2026-12-25T03:10:00Z", json!({"text": "Refactored parser\nAdded tests"}), Some("proj_a")),
            mk_event("evt_w2", "file_write", "/repo/src/parser.rs", "2026-12-25T03:15:00Z", json!({"file_path": "/repo/src/parser.rs"}), Some("proj_a")),
        ];
        SessionInput {
            session: mk_session(
                "ses_bbbb33334444",
                Some("proj_a"),
                summary("acme", "Refactor parser", "Refactored parser"),
            ),
            events,
        }
    }

    fn edit_only_session() -> SessionInput {
        let events = vec![
            mk_event("evt_p3", "prompt", "Tweak styles", "2026-12-25T04:00:00Z", json!({}), Some("proj_b")),
            mk_event("evt_w3", "file_write", "/repo/src/a.css", "2026-12-25T04:05:00Z", json!({"file_path": "/repo/src/a.css"}), Some("proj_b")),
            mk_event("evt_w4", "file_write", "/repo/src/b.css", "2026-12-25T04:06:00Z", json!({"file_path": "/repo/src/b.css"}), Some("proj_b")),
        ];
        SessionInput {
            session: mk_session(
                "ses_cccc55556666",
                Some("proj_b"),
                summary("beta", "Tweak styles", "Modified 2 files: a.css, b.css"),
            ),
            events,
        }
    }

    fn error_question_session() -> SessionInput {
        let mut s = summary("beta", "Why does auth fail?", "Worked on beta");
        s.blockers = vec!["permission denied".to_string()];
        s.open_questions = vec!["Why does auth fail?".to_string()];
        let events = vec![
            mk_event("evt_p4", "prompt", "Why does auth fail?", "2026-12-25T05:00:00Z", json!({}), Some("proj_b")),
            mk_event("evt_e1", "tool_error", "permission denied", "2026-12-25T05:05:00Z", json!({}), Some("proj_b")),
            mk_event("evt_w5", "file_write", "/repo/src/auth.rs", "2026-12-25T05:06:00Z", json!({"file_path": "/repo/src/auth.rs"}), Some("proj_b")),
        ];
        SessionInput {
            session: mk_session("ses_dddd77778888", Some("proj_b"), s),
            events,
        }
    }

    fn status_session() -> SessionInput {
        let events = vec![
            mk_event("evt_p5", "prompt", "Add feature", "2026-12-25T06:00:00Z", json!({}), Some("proj_c")),
            mk_event("evt_c2", "git_commit", "wip: partial", "2026-12-25T06:10:00Z", json!({}), Some("proj_c")),
            mk_event("evt_s1", "git_status", "Uncommitted changes in 2 files", "2026-12-25T06:30:00Z", json!({"files": ["a.rs", "b.rs"]}), Some("proj_c")),
        ];
        SessionInput {
            session: mk_session(
                "ses_eeee99990000",
                Some("proj_c"),
                summary("gamma", "Add feature", "Committed 1: wip: partial"),
            ),
            events,
        }
    }

    #[test]
    fn commit_led_completed_bullet_and_evidence() {
        let input = commit_session();
        let report = build_daily_report("2026-12-25", "UTC", std::slice::from_ref(&input));
        assert_eq!(report.projects.len(), 1);
        let p = &report.projects[0];
        assert_eq!(p.project, "acme");
        assert_eq!(p.completed.len(), 1);
        assert_eq!(
            p.completed[0].text,
            "Fix the login bug — committed 1: fix: login redirect"
        );
        assert_eq!(p.completed[0].session_ids, vec!["ses_aaaa11112222"]);
        assert_eq!(p.completed[0].event_ids, vec!["evt_p1", "evt_c1"]);
        assert!(p.in_progress.is_empty());
        assert!(p.loose_ends.is_empty());
        assert!(!report.markdown.is_empty());
        assert!(!report.generated_at.is_empty());
        assert_eq!(report.date, "2026-12-25");
        assert_eq!(report.timezone, "UTC");
    }

    #[test]
    fn assistant_led_completed_without_in_progress() {
        let input = assistant_session();
        let report = build_daily_report("2026-12-25", "UTC", std::slice::from_ref(&input));
        let p = &report.projects[0];
        assert_eq!(p.completed.len(), 1);
        assert_eq!(p.completed[0].text, "Refactor parser — Refactored parser");
        assert_eq!(
            p.completed[0].event_ids,
            vec!["evt_p2", "evt_t1", "evt_w2"]
        );
        assert!(p.in_progress.is_empty());
    }

    #[test]
    fn assistant_completed_avoids_duplicating_goal() {
        let events = vec![
            mk_event("evt_p", "prompt", "Ship it", "2026-12-25T02:00:00Z", json!({}), Some("p")),
            mk_event("evt_t", "assistant_text", "ok", "2026-12-25T02:01:00Z", json!({}), Some("p")),
        ];
        let input = SessionInput {
            session: mk_session("ses_1", Some("p"), summary("acme", "Ship it", "Ship it")),
            events,
        };
        let report = build_daily_report("2026-12-25", "UTC", &[input]);
        assert_eq!(report.projects[0].completed[0].text, "Ship it");
    }

    #[test]
    fn edit_only_is_in_progress_only() {
        let input = edit_only_session();
        let report = build_daily_report("2026-12-25", "UTC", std::slice::from_ref(&input));
        let p = &report.projects[0];
        assert_eq!(p.project, "beta");
        assert!(p.completed.is_empty());
        assert_eq!(p.in_progress.len(), 1);
        assert_eq!(p.in_progress[0].text, "In progress: Tweak styles");
        assert_eq!(
            p.in_progress[0].event_ids,
            vec!["evt_p3", "evt_w3", "evt_w4"]
        );
        assert!(p.loose_ends.is_empty());
    }

    #[test]
    fn error_and_question_produce_blocked_and_open_bullets() {
        let input = error_question_session();
        let report = build_daily_report("2026-12-25", "UTC", std::slice::from_ref(&input));
        let p = &report.projects[0];
        // No completed bullet because the session has blockers and no completion signal.
        assert!(p.completed.is_empty());
        // In progress only carries the pure-edit bullet, never the blocker.
        assert_eq!(p.in_progress.len(), 1);
        assert_eq!(p.in_progress[0].text, "In progress: Why does auth fail?");
        assert_eq!(p.in_progress[0].event_ids, vec!["evt_p4", "evt_w5"]);
        assert!(!p.in_progress.iter().any(|b| b.text.starts_with("Blocked:")));
        assert_eq!(p.loose_ends.len(), 2);
        assert_eq!(p.loose_ends[0].text, "Blocked: permission denied");
        assert_eq!(
            p.loose_ends[0].event_ids,
            vec!["evt_p4", "evt_e1"]
        );
        assert_eq!(p.loose_ends[1].text, "Open: Why does auth fail?");
        assert_eq!(p.loose_ends[1].event_ids, vec!["evt_p4"]);
    }

    #[test]
    fn status_adds_in_progress_alongside_completed_commit() {
        let input = status_session();
        let report = build_daily_report("2026-12-25", "UTC", std::slice::from_ref(&input));
        let p = &report.projects[0];
        assert_eq!(p.completed.len(), 1);
        assert_eq!(p.completed[0].text, "Add feature — committed 1: wip: partial");
        assert_eq!(p.in_progress.len(), 1);
        assert_eq!(p.in_progress[0].text, "Uncommitted changes in 2 files");
        assert_eq!(p.in_progress[0].event_ids, vec!["evt_s1"]);
    }

    #[test]
    fn status_falls_back_to_title_without_payload_files() {
        let events = vec![
            mk_event("evt_p", "prompt", "Work", "2026-12-25T02:00:00Z", json!({}), Some("p")),
            mk_event("evt_c", "git_commit", "feat: at least a commit", "2026-12-25T02:10:00Z", json!({}), Some("p")),
            mk_event("evt_s", "git_status", "Uncommitted changes in 3 files", "2026-12-25T02:20:00Z", json!({}), Some("p")),
        ];
        let input = SessionInput {
            session: mk_session("ses_1", Some("p"), summary("acme", "Work", "Committed 1: feat: at least a commit")),
            events,
        };
        let report = build_daily_report("2026-12-25", "UTC", &[input]);
        assert_eq!(
            report.projects[0].in_progress[0].text,
            "Uncommitted changes in 3 files"
        );
    }

    #[test]
    fn unassigned_grouping_and_goal_fallback() {
        let events = vec![
            mk_event("evt_p", "prompt", "Fix build", "2026-12-25T02:00:00Z", json!({}), None),
            mk_event("evt_w", "file_write", "/tmp/x.rs", "2026-12-25T02:05:00Z", json!({}), None),
        ];
        let input = SessionInput {
            session: mk_session(
                "ses_1",
                None,
                SessionSummary {
                    project: "acme".to_string(), // ignored: project_id is None
                    ..Default::default()
                },
            ),
            events,
        };
        let report = build_daily_report("2026-12-25", "UTC", &[input]);
        assert_eq!(report.projects.len(), 1);
        let p = &report.projects[0];
        assert_eq!(p.project, "Unassigned");
        // Goal falls back to the first prompt title since summary.goal is empty.
        // A prompt + file edit with no completion signal is in-progress work.
        assert!(p.completed.is_empty());
        assert!(p.in_progress[0].text.starts_with("In progress: Fix build"));
    }

    #[test]
    fn projects_order_completed_first_then_count_then_name() {
        let mut no_complete = SessionInput {
            session: mk_session("ses_n1", Some("p_none"), summary("alpha", "Only notes", "Worked on alpha")),
            events: vec![mk_event(
                "evt_n1",
                "prompt",
                "Only notes",
                "2026-12-25T02:00:00Z",
                json!({}),
                Some("p_none"),
            )],
        };
        no_complete.session.summary.as_mut().unwrap().blockers = vec!["stuck".to_string()];
        let mut no_complete2 = no_complete.clone();
        no_complete2.session.id = "ses_n2".to_string();

        let one_commit = commit_session();
        let two_commit_sessions = crate::summarize::SessionInput {
            session: {
                let mut s = commit_session().session;
                s.id = "ses_aaaa99990000".to_string();
                s
            },
            events: commit_session().events,
        };

        let sessions = vec![
            no_complete,
            no_complete2,
            one_commit,
            two_commit_sessions,
        ];
        let report = build_daily_report("2026-12-25", "UTC", &sessions);
        let names: Vec<&str> = report.projects.iter().map(|p| p.project.as_str()).collect();
        // acme has completed bullets (2 sessions) → first; alpha has no completed bullets → last.
        assert_eq!(names, vec!["acme", "alpha"]);
    }

    #[test]
    fn projects_order_ties_put_unassigned_last() {
        let prompt_and_text = |id: &str, title: &str, project: Option<&str>| {
            vec![
                mk_event(id, "prompt", title, "2026-12-25T02:00:00Z", json!({}), project),
                mk_event(
                    &format!("{id}_t"),
                    "assistant_text",
                    "Done",
                    "2026-12-25T02:01:00Z",
                    json!({}),
                    project,
                ),
            ]
        };
        let s1 = SessionInput {
            session: mk_session("ses_1", Some("p1"), summary("zeta", "Do z", "Worked on zeta")),
            events: prompt_and_text("evt_1", "Do z", Some("p1")),
        };
        let s2 = SessionInput {
            session: mk_session("ses_2", None, summary("ignored", "Do a", "Worked on a")),
            events: prompt_and_text("evt_2", "Do a", None),
        };
        let s3 = SessionInput {
            session: mk_session("ses_3", Some("p3"), summary("alpha", "Do b", "Worked on b")),
            events: prompt_and_text("evt_3", "Do b", Some("p3")),
        };
        let report = build_daily_report("2026-12-25", "UTC", &[s1, s2, s3]);
        let names: Vec<&str> = report.projects.iter().map(|p| p.project.as_str()).collect();
        assert_eq!(names, vec!["alpha", "zeta", "Unassigned"]);

        // Same session count, completed-first tiebreak.
        let s4 = SessionInput {
            session: mk_session("ses_4", Some("p4"), summary("beta", "Do c", "Worked on c")),
            events: prompt_and_text("evt_4", "Do c", Some("p4")),
        };
        let s5 = SessionInput {
            session: mk_session("ses_5", Some("p5"), summary("delta", "Do d", "Worked on d")),
            events: prompt_and_text("evt_5", "Do d", Some("p5")),
        };
        let report2 = build_daily_report("2026-12-25", "UTC", &[s4, s5]);
        assert_eq!(report2.projects.len(), 2);
    }

    #[test]
    fn all_evidence_ids_exist_in_events() {
        let inputs = vec![
            commit_session(),
            assistant_session(),
            edit_only_session(),
            error_question_session(),
            status_session(),
        ];
        let mut all_events = HashMap::new();
        for input in &inputs {
            for e in &input.events {
                all_events.insert(e.id.clone(), e.clone());
            }
        }
        let report = build_daily_report("2026-12-25", "UTC", &inputs);
        for p in &report.projects {
            for b in p.completed.iter().chain(p.in_progress.iter()).chain(p.loose_ends.iter()) {
                assert!(!b.session_ids.is_empty());
                for id in &b.event_ids {
                    assert!(all_events.contains_key(id), "missing event id {id}");
                }
            }
        }
        // Raw render shows all evidence lines.
        let raw = render_raw(&report, &all_events, "UTC");
        assert!(raw.contains("  - [evt_c1] 02:30 git_commit: fix: login redirect"), "{raw}");
        assert!(raw.contains("  - [evt_e1] 05:05 tool_error: permission denied"), "{raw}");
    }

    #[test]
    fn render_plain_structure() {
        let sessions = vec![commit_session(), error_question_session()];
        let report = build_daily_report("2026-12-25", "UTC", &sessions);
        let md = render_plain(&report);
        assert_eq!(md, report.markdown);
        assert!(md.starts_with("# Recap — 2026-12-25 (UTC)\n"), "{md}");
        let expected = concat!(
            "# Recap — 2026-12-25 (UTC)\n",
            "\n",
            "## acme\n",
            "\n",
            "### Completed\n",
            "- Fix the login bug — committed 1: fix: login redirect [aaaa1111]\n",
            "\n",
            "## beta\n",
            "\n",
            "### In progress\n",
            "- In progress: Why does auth fail? [dddd7777]\n",
            "\n",
            "### Loose ends\n",
            "- Blocked: permission denied [dddd7777]\n",
            "- Open: Why does auth fail? [dddd7777]\n",
        );
        assert_eq!(md, expected);
        assert!(md.ends_with('\n'));
        // Omitted empty sections must not appear for acme.
        let acme_block = md.split("## beta").next().unwrap();
        assert!(!acme_block.contains("### In progress"));
        assert!(!acme_block.contains("### Loose ends"));
    }

    #[test]
    fn render_plain_no_activity() {
        let report = build_daily_report("2026-12-25", "Asia/Jakarta", &[]);
        assert!(report.projects.is_empty());
        let md = render_plain(&report);
        assert_eq!(
            md,
            "# Recap — 2026-12-25 (Asia/Jakarta)\n\nNo activity recorded for this day.\n"
        );
        assert_eq!(report.markdown, md);
    }

    #[test]
    fn render_plain_empty_sections_are_no_activity() {
        let report = DailyReport {
            date: "2026-12-25".to_string(),
            timezone: "UTC".to_string(),
            generated_at: "2026-12-25T00:00:00Z".to_string(),
            projects: vec![ProjectReport {
                project: "acme".to_string(),
                completed: Vec::new(),
                in_progress: Vec::new(),
                loose_ends: Vec::new(),
            }],
            markdown: String::new(),
        };
        assert_eq!(
            render_plain(&report),
            "# Recap — 2026-12-25 (UTC)\n\nNo activity recorded for this day.\n"
        );
    }

    #[test]
    fn render_plain_multiple_session_ids() {
        let report = DailyReport {
            date: "2026-12-25".to_string(),
            timezone: "UTC".to_string(),
            generated_at: "2026-12-25T00:00:00Z".to_string(),
            projects: vec![ProjectReport {
                project: "acme".to_string(),
                completed: vec![ReportBullet {
                    text: "Shared bullet".to_string(),
                    session_ids: vec!["ses_aaaa11112222".to_string(), "ses_bbbb33334444".to_string()],
                    event_ids: vec![],
                }],
                in_progress: Vec::new(),
                loose_ends: Vec::new(),
            }],
            markdown: String::new(),
        };
        let md = render_plain(&report);
        assert!(md.contains("- Shared bullet [aaaa1111] [bbbb3333]\n"), "{md}");
    }

    #[test]
    fn render_raw_converts_timezones() {
        let inputs = vec![commit_session()];
        let mut events = HashMap::new();
        for e in &inputs[0].events {
            events.insert(e.id.clone(), e.clone());
        }
        let report = build_daily_report("2026-12-25", "UTC", &inputs);

        let raw_utc = render_raw(&report, &events, "UTC");
        assert!(raw_utc.contains("  - [evt_p1] 02:00 prompt: Fix the login bug\n"), "{raw_utc}");
        assert!(raw_utc.contains("  - [evt_c1] 02:30 git_commit: fix: login redirect\n"), "{raw_utc}");
        // Writes are not evidence for a commit-led completed bullet.
        assert!(!raw_utc.contains("evt_w1"), "{raw_utc}");

        let raw_jkt = render_raw(&report, &events, "Asia/Jakarta");
        assert!(raw_jkt.contains("  - [evt_p1] 09:00 prompt: Fix the login bug\n"), "{raw_jkt}");
        assert!(raw_jkt.contains("  - [evt_c1] 09:30 git_commit: fix: login redirect\n"), "{raw_jkt}");

        // Plain bullet lines are preserved before evidence lines.
        let plain = render_plain(&report);
        let first_bullet_line = plain
            .lines()
            .find(|l| l.starts_with("- "))
            .unwrap();
        assert!(raw_utc.contains(first_bullet_line), "{raw_utc}");
        assert!(raw_utc.ends_with('\n'));

        // Missing events and invalid timezone are tolerated (UTC fallback).
        let empty = HashMap::new();
        let raw_missing = render_raw(&report, &empty, "Not/AZone");
        assert!(!raw_missing.contains("  - [evt_"), "{raw_missing}");
        assert!(raw_missing.contains(first_bullet_line));
        assert!(raw_missing.ends_with('\n'));
    }

    #[test]
    fn render_raw_skips_missing_and_handles_no_title() {
        let mut events = HashMap::new();
        events.insert(
            "evt_p1".to_string(),
            mk_event("evt_p1", "prompt", "", "2026-12-25T02:00:00Z", json!({}), Some("proj_a")),
        );
        events.insert(
            "evt_c1".to_string(),
            mk_event("evt_c1", "git_commit", "fix: login redirect", "2026-12-25T02:30:00Z", json!({}), Some("proj_a")),
        );
        let input = commit_session();
        let report = build_daily_report("2026-12-25", "UTC", &[input]);
        let raw = render_raw(&report, &events, "UTC");
        assert!(raw.contains("  - [evt_p1] 02:00 prompt: (no title)\n"), "{raw}");
        assert!(raw.contains("  - [evt_c1] 02:30 git_commit: fix: login redirect\n"), "{raw}");
        // evt_w1 is not in the map so it is skipped entirely.
        assert!(!raw.contains("evt_w1"), "{raw}");
    }

    #[test]
    fn bullet_text_is_redacted() {
        let events = vec![
            mk_event("evt_p", "prompt", "Use token=abcdefghijklmnop", "2026-12-25T02:00:00Z", json!({}), Some("p")),
            mk_event("evt_t", "assistant_text", "done", "2026-12-25T02:01:00Z", json!({}), Some("p")),
        ];
        let input = SessionInput {
            session: mk_session("ses_1", Some("p"), summary("acme", "Use token=abcdefghijklmnop", "done")),
            events,
        };
        let report = build_daily_report("2026-12-25", "UTC", &[input]);
        let text = &report.projects[0].completed[0].text;
        assert!(!text.contains("abcdefghijklmnop"), "{text}");
        assert!(text.contains("[REDACTED]"), "{text}");
    }

    #[test]
    fn trivial_sessions_are_skipped_entirely() {
        let mut error_summary = summary("ghost", "Run glob", "Worked on ghost");
        error_summary.blockers = vec!["glob failed".to_string()];
        let error_only = SessionInput {
            session: mk_session("ses_t1", Some("p_t1"), error_summary),
            events: vec![mk_event(
                "evt_t1",
                "tool_error",
                "glob failed",
                "2026-12-25T07:00:00Z",
                json!({}),
                Some("p_t1"),
            )],
        };
        let reads_only = SessionInput {
            session: mk_session("ses_t2", Some("p_t2"), summary("ghost2", "Read files", "Worked on ghost2")),
            events: vec![mk_event(
                "evt_t2",
                "file_read",
                "/repo/a.rs",
                "2026-12-25T07:10:00Z",
                json!({"file_path": "/repo/a.rs"}),
                Some("p_t2"),
            )],
        };
        let status_only = SessionInput {
            session: mk_session("ses_t3", Some("p_t3"), summary("ghost3", "Check status", "Worked on ghost3")),
            events: vec![mk_event(
                "evt_t3",
                "git_status",
                "Uncommitted changes in 1 file",
                "2026-12-25T07:20:00Z",
                json!({"files": ["a.rs"]}),
                Some("p_t3"),
            )],
        };

        // Only trivial sessions → no projects and the no-activity line.
        let report = build_daily_report(
            "2026-12-25",
            "UTC",
            &[error_only.clone(), reads_only.clone(), status_only.clone()],
        );
        assert!(report.projects.is_empty());
        assert_eq!(
            report.markdown,
            "# Recap — 2026-12-25 (UTC)\n\nNo activity recorded for this day.\n"
        );

        // Trivial sessions are not counted or shown alongside real ones.
        let report = build_daily_report(
            "2026-12-25",
            "UTC",
            &[commit_session(), error_only, reads_only, status_only],
        );
        let names: Vec<&str> = report.projects.iter().map(|p| p.project.as_str()).collect();
        assert_eq!(names, vec!["acme"]);
    }

    #[test]
    fn blocked_bullets_only_appear_in_loose_ends() {
        let mut s = summary("beta", "Fix auth", "Worked on beta");
        s.blockers = vec!["permission denied".to_string()];
        let input = SessionInput {
            session: mk_session("ses_blk1", Some("p_b"), s),
            events: vec![
                mk_event("evt_pb", "prompt", "Fix auth", "2026-12-25T08:00:00Z", json!({}), Some("p_b")),
                mk_event("evt_eb", "tool_error", "permission denied", "2026-12-25T08:05:00Z", json!({}), Some("p_b")),
            ],
        };
        let report = build_daily_report("2026-12-25", "UTC", &[input]);
        let p = &report.projects[0];
        assert!(p.completed.is_empty());
        assert!(p.in_progress.is_empty());
        assert_eq!(p.loose_ends.len(), 1);
        assert_eq!(p.loose_ends[0].text, "Blocked: permission denied");
        assert_eq!(p.loose_ends[0].event_ids, vec!["evt_pb", "evt_eb"]);
        assert_eq!(report.markdown.matches("Blocked: permission denied").count(), 1);
        assert!(!report.markdown.contains("### In progress"));
    }

    #[test]
    fn assistant_text_with_blocker_is_not_completed() {
        let mut s = summary("beta", "Fix auth", "Done");
        s.blockers = vec!["tests failed".to_string()];
        let input = SessionInput {
            session: mk_session("ses_blk2", Some("p_b"), s),
            events: vec![
                mk_event("evt_pb2", "prompt", "Fix auth", "2026-12-25T08:00:00Z", json!({}), Some("p_b")),
                mk_event("evt_tb2", "assistant_text", "Done", "2026-12-25T08:02:00Z", json!({}), Some("p_b")),
                mk_event("evt_eb2", "tool_error", "tests failed", "2026-12-25T08:05:00Z", json!({}), Some("p_b")),
            ],
        };
        let report = build_daily_report("2026-12-25", "UTC", &[input]);
        let p = &report.projects[0];
        assert!(p.completed.is_empty());
        assert!(p.in_progress.is_empty());
        assert_eq!(p.loose_ends.len(), 1);
        assert_eq!(p.loose_ends[0].text, "Blocked: tests failed");
        assert_eq!(report.markdown.matches("Blocked: tests failed").count(), 1);
    }

    #[test]
    fn commit_session_with_blocker_is_completed_and_loose_end() {
        let mut input = commit_session();
        input.events.push(mk_event(
            "evt_err_last",
            "tool_error",
            "push rejected",
            "2026-12-25T02:40:00Z",
            json!({}),
            Some("proj_a"),
        ));
        input.session.summary.as_mut().unwrap().blockers = vec!["push rejected".to_string()];
        let report = build_daily_report("2026-12-25", "UTC", &[input]);
        let p = &report.projects[0];
        assert_eq!(p.completed.len(), 1);
        assert_eq!(
            p.completed[0].text,
            "Fix the login bug — committed 1: fix: login redirect"
        );
        assert!(p.in_progress.is_empty());
        assert_eq!(p.loose_ends.len(), 1);
        assert_eq!(p.loose_ends[0].text, "Blocked: push rejected");
    }

    #[test]
    fn single_file_status_uses_singular() {
        let events = vec![
            mk_event("evt_p_s", "prompt", "Work", "2026-12-25T02:00:00Z", json!({}), Some("p")),
            mk_event("evt_c_s", "git_commit", "feat: base", "2026-12-25T02:10:00Z", json!({}), Some("p")),
            mk_event(
                "evt_s_s",
                "git_status",
                "Uncommitted changes in 1 file",
                "2026-12-25T02:20:00Z",
                json!({"files": ["a.rs"]}),
                Some("p"),
            ),
        ];
        let input = SessionInput {
            session: mk_session("ses_1", Some("p"), summary("acme", "Work", "Committed 1: feat: base")),
            events,
        };
        let report = build_daily_report("2026-12-25", "UTC", &[input]);
        assert_eq!(
            report.projects[0].in_progress[0].text,
            "Uncommitted changes in 1 file"
        );
    }

    #[test]
    fn completed_outcome_truncates_at_word_boundary() {
        let outcome = "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu nu xi omicron pi rho sigma tau upsilon phi chi psi omega one two three four five six seven eight nine ten";
        let events = vec![
            mk_event("evt_p_w", "prompt", "Fix", "2026-12-25T02:00:00Z", json!({}), Some("p")),
            mk_event("evt_t_w", "assistant_text", outcome, "2026-12-25T02:01:00Z", json!({}), Some("p")),
        ];
        let input = SessionInput {
            session: mk_session("ses_w", Some("p"), summary("acme", "Fix", outcome)),
            events,
        };
        let report = build_daily_report("2026-12-25", "UTC", &[input]);
        let text = &report.projects[0].completed[0].text;
        assert!(text.chars().count() <= 200, "{text}");
        assert!(text.ends_with('…'), "{text}");
        let last_word = text.trim_end_matches('…').split_whitespace().last().unwrap();
        assert!(outcome.split_whitespace().any(|w| w == last_word), "cut word {last_word:?} in {text}");
    }

    // ------------------------------------------------------ tool activity bullets

    fn activity_only_session() -> SessionInput {
        let events = vec![
            mk_event(
                "evt_g1",
                "gitlab_push",
                "pushed to royhananwar/ledgerly:main",
                "2026-12-25T09:00:00Z",
                json!({"project_path": "royhananwar/ledgerly"}),
                Some("p_ledgerly"),
            ),
            mk_event(
                "evt_g2",
                "gitlab_mr",
                "accepted MR !7: Add billing retry",
                "2026-12-25T09:10:00Z",
                json!({"project_path": "royhananwar/ledgerly"}),
                Some("p_ledgerly"),
            ),
        ];
        SessionInput {
            session: mk_session(
                "ses_act1",
                Some("p_ledgerly"),
                summary("ledgerly", "pushed to royhananwar/ledgerly:main", "2 tool activity items"),
            ),
            events,
        }
    }

    #[test]
    fn activity_only_session_produces_completed_bullets() {
        let input = activity_only_session();
        let report = build_daily_report("2026-12-25", "UTC", std::slice::from_ref(&input));
        assert_eq!(report.projects.len(), 1);
        let p = &report.projects[0];
        assert_eq!(p.completed.len(), 2);
        assert_eq!(p.completed[0].text, "GitLab: pushed to royhananwar/ledgerly:main");
        assert_eq!(p.completed[0].event_ids, vec!["evt_g1"]);
        assert_eq!(p.completed[0].session_ids, vec!["ses_act1"]);
        assert_eq!(p.completed[1].text, "GitLab: accepted MR !7: Add billing retry");
        assert_eq!(p.completed[1].event_ids, vec!["evt_g2"]);
        assert!(p.in_progress.is_empty());
        assert!(p.loose_ends.is_empty());
        assert!(report.markdown.contains("- GitLab: pushed to royhananwar/ledgerly:main [act1"));
    }

    #[test]
    fn identical_activity_bullets_are_collapsed() {
        let events: Vec<Event> = (0..4)
            .map(|i| {
                mk_event(
                    &format!("evt_dup{i}"),
                    "gitlab_push",
                    "pushed to royhananwar/ledgerly:main",
                    &format!("2026-12-25T09:0{i}:00Z"),
                    json!({"project_path": "royhananwar/ledgerly"}),
                    Some("p_ledgerly"),
                )
            })
            .collect();
        let input = SessionInput {
            session: mk_session(
                "ses_dup",
                Some("p_ledgerly"),
                summary("ledgerly", "pushed to royhananwar/ledgerly:main", "4 tool activity items"),
            ),
            events,
        };
        let report = build_daily_report("2026-12-25", "UTC", &[input]);
        let p = &report.projects[0];
        assert_eq!(p.completed.len(), 1);
        assert_eq!(p.completed[0].text, "GitLab: pushed to royhananwar/ledgerly:main");
        // The first occurrence is kept as evidence.
        assert_eq!(p.completed[0].event_ids, vec!["evt_dup0"]);
    }

    #[test]
    fn activity_bullets_cap_at_five() {
        let events: Vec<Event> = (0..7)
            .map(|i| {
                mk_event(
                    &format!("evt_cap{i}"),
                    "gitlab_issue",
                    &format!("opened issue #{i}: Fix thing {i}"),
                    &format!("2026-12-25T10:0{i}:00Z"),
                    json!({"project_path": "royhananwar/ledgerly"}),
                    Some("p_ledgerly"),
                )
            })
            .collect();
        let input = SessionInput {
            session: mk_session(
                "ses_cap",
                Some("p_ledgerly"),
                summary("ledgerly", "opened issue #0: Fix thing 0", "7 tool activity items"),
            ),
            events,
        };
        let report = build_daily_report("2026-12-25", "UTC", &[input]);
        let p = &report.projects[0];
        assert_eq!(p.completed.len(), 5);
        assert_eq!(p.completed[0].text, "GitLab: opened issue #0: Fix thing 0");
        assert_eq!(p.completed[4].text, "GitLab: opened issue #4: Fix thing 4");
        assert!(p.in_progress.is_empty());
    }

    #[test]
    fn mixed_session_commit_bullet_then_activity_bullets() {
        let mut input = commit_session();
        input.events.push(mk_event(
            "evt_g_mix",
            "gitlab_push",
            "pushed to royhananwar/ledgerly:main",
            "2026-12-25T02:40:00Z",
            json!({"project_path": "royhananwar/ledgerly"}),
            Some("proj_a"),
        ));
        let report = build_daily_report("2026-12-25", "UTC", &[input]);
        let p = &report.projects[0];
        assert_eq!(p.completed.len(), 2);
        assert_eq!(
            p.completed[0].text,
            "Fix the login bug — committed 1: fix: login redirect"
        );
        assert_eq!(p.completed[0].event_ids, vec!["evt_p1", "evt_c1"]);
        assert_eq!(p.completed[1].text, "GitLab: pushed to royhananwar/ledgerly:main");
        assert_eq!(p.completed[1].event_ids, vec!["evt_g_mix"]);
        assert!(p.in_progress.is_empty());
    }

    #[test]
    fn jira_activity_uses_jira_label() {
        let input = SessionInput {
            session: mk_session(
                "ses_jira",
                Some("p_ledgerly"),
                SessionSummary::default(),
            ),
            events: vec![mk_event(
                "evt_j1",
                "jira_issue",
                "moved LED-12 to In Progress",
                "2026-12-25T11:00:00Z",
                json!({}),
                Some("p_ledgerly"),
            )],
        };
        let report = build_daily_report("2026-12-25", "UTC", &[input]);
        let p = &report.projects[0];
        assert_eq!(p.completed.len(), 1);
        assert_eq!(p.completed[0].text, "Jira: moved LED-12 to In Progress");
        assert_eq!(p.completed[0].event_ids, vec!["evt_j1"]);
        assert!(p.in_progress.is_empty());
    }

    #[test]
    fn activity_title_is_redacted_truncated_and_has_fallback() {
        let long = format!("pushed to royhananwar/ledgerly: {}", "word ".repeat(60));
        let input = SessionInput {
            session: mk_session("ses_long", Some("p_le"), summary("ledgerly", "", "")),
            events: vec![
                mk_event(
                    "evt_l1",
                    "gitlab_push",
                    &long,
                    "2026-12-25T11:00:00Z",
                    json!({}),
                    Some("p_le"),
                ),
                mk_event(
                    "evt_l2",
                    "gitlab_other",
                    "use token=abcdefghijklmnop",
                    "2026-12-25T11:05:00Z",
                    json!({}),
                    Some("p_le"),
                ),
                mk_event(
                    "evt_l3",
                    "gitlab_push",
                    "",
                    "2026-12-25T11:10:00Z",
                    json!({}),
                    Some("p_le"),
                ),
            ],
        };
        let report = build_daily_report("2026-12-25", "UTC", &[input]);
        let p = &report.projects[0];
        assert_eq!(p.completed.len(), 3);
        assert!(p.completed[0].text.chars().count() <= 180, "{}", p.completed[0].text);
        assert!(p.completed[0].text.ends_with('…'), "{}", p.completed[0].text);
        assert_eq!(p.completed[1].text, "GitLab: use token=[REDACTED]");
        assert_eq!(p.completed[2].text, "GitLab: GitLab activity");
    }

    #[test]
    fn failed_glob_tool_error_only_session_remains_trivial() {
        let input = SessionInput {
            session: mk_session(
                "ses_glob",
                Some("p_glob"),
                {
                    let mut s = summary("ghost", "glob", "Worked on ghost");
                    s.blockers = vec!["glob failed".to_string()];
                    s
                },
            ),
            events: vec![mk_event(
                "evt_glob",
                "tool_error",
                "glob failed",
                "2026-12-25T12:00:00Z",
                json!({}),
                Some("p_glob"),
            )],
        };
        let report = build_daily_report("2026-12-25", "UTC", &[input]);
        assert!(report.projects.is_empty());
        assert_eq!(
            report.markdown,
            "# Recap — 2026-12-25 (UTC)\n\nNo activity recorded for this day.\n"
        );
    }

    // ------------------------------------------------- Unassigned flat rendering

    fn unassigned_completed() -> SessionInput {
        let events = vec![
            mk_event("evt_u1", "prompt", "Do alpha", "2026-12-25T02:00:00Z", json!({}), None),
            mk_event("evt_u2", "assistant_text", "Done alpha", "2026-12-25T02:10:00Z", json!({}), None),
        ];
        SessionInput {
            session: mk_session(
                "ses_uaaa1111",
                None,
                summary("ignored", "Do alpha", "Done alpha"),
            ),
            events,
        }
    }

    fn unassigned_edit_only() -> SessionInput {
        let events = vec![
            mk_event("evt_u3", "prompt", "Do beta", "2026-12-25T02:20:00Z", json!({}), None),
            mk_event(
                "evt_u4",
                "file_write",
                "/tmp/lib.rs",
                "2026-12-25T02:25:00Z",
                json!({"file_path": "/tmp/lib.rs"}),
                None,
            ),
        ];
        SessionInput {
            session: mk_session("ses_ubbb2222", None, summary("ignored", "Do beta", "")),
            events,
        }
    }

    fn unassigned_blocked() -> SessionInput {
        let mut s = summary("ignored", "Do gamma", "Done gamma");
        s.blockers = vec!["stuck".to_string()];
        let events = vec![
            mk_event("evt_u5", "prompt", "Do gamma", "2026-12-25T02:40:00Z", json!({}), None),
            mk_event("evt_u6", "assistant_text", "Done gamma", "2026-12-25T02:45:00Z", json!({}), None),
        ];
        SessionInput {
            session: mk_session("ses_ucccc3333", None, s),
            events,
        }
    }

    #[test]
    fn unassigned_only_renders_flat_without_subheadings() {
        let sessions = vec![unassigned_completed(), unassigned_edit_only(), unassigned_blocked()];
        let report = build_daily_report("2026-12-25", "UTC", &sessions);
        let md = render_plain(&report);
        assert_eq!(md, report.markdown);
        assert!(md.contains("\n## Unassigned\n- "), "{md}");
        assert!(!md.contains("###"), "Unassigned must not use subheadings:\n{md}");

        let unassigned = md.split("## Unassigned\n").nth(1).unwrap();
        let lines: Vec<&str> = unassigned.lines().filter(|l| l.starts_with("- ")).collect();
        assert_eq!(lines.len(), 3, "{md}");
        assert!(lines[0].starts_with("- Do alpha — Done alpha"), "{md}");
        assert_eq!(lines[1], "- In progress: Do beta [ubbb2222]");
        assert!(lines[2].starts_with("- Blocked: stuck"), "{md}");
    }

    #[test]
    fn mixed_report_keeps_subheadings_outside_unassigned() {
        let sessions = vec![commit_session(), unassigned_completed()];
        let report = build_daily_report("2026-12-25", "UTC", &sessions);
        let md = render_plain(&report);
        assert_eq!(md, report.markdown);

        let (before_unassigned, unassigned) = md.split_once("## Unassigned\n").unwrap();
        assert!(before_unassigned.contains("### Completed\n"), "{md}");
        assert!(before_unassigned.contains("- Fix the login bug — committed 1: fix: login redirect"), "{md}");
        assert!(unassigned.starts_with("- Do alpha — Done alpha"), "{md}");
        assert!(!unassigned.contains("###"), "Unassigned must stay flat:\n{md}");
    }

    #[test]
    fn render_raw_unassigned_is_flat_with_evidence() {
        let session = unassigned_completed();
        let mut events = HashMap::new();
        for e in &session.events {
            events.insert(e.id.clone(), e.clone());
        }
        let report = build_daily_report("2026-12-25", "UTC", &[session]);
        let raw = render_raw(&report, &events, "UTC");
        assert!(raw.contains("\n## Unassigned\n- Do alpha — Done alpha [uaaa1111]\n"), "{raw}");
        assert!(!raw.contains("###"), "{raw}");
        assert!(raw.contains("  - [evt_u1] 02:00 prompt: Do alpha\n"), "{raw}");
        assert!(raw.contains("  - [evt_u2] 02:10 assistant_text: Done alpha\n"), "{raw}");

        // Mixed report: normal project keeps its headings, Unassigned stays flat.
        let commit = commit_session();
        let mut mixed_events = events;
        for e in &commit.events {
            mixed_events.insert(e.id.clone(), e.clone());
        }
        let mixed = build_daily_report("2026-12-25", "UTC", &[commit, unassigned_completed()]);
        let mixed_raw = render_raw(&mixed, &mixed_events, "UTC");
        let (before_unassigned, unassigned_raw) = mixed_raw.split_once("## Unassigned\n").unwrap();
        assert!(before_unassigned.contains("### Completed\n"), "{mixed_raw}");
        assert!(!unassigned_raw.contains("###"), "{mixed_raw}");
        assert!(unassigned_raw.contains("  - [evt_u2] 02:10 assistant_text: Done alpha\n"), "{mixed_raw}");
    }

    // ---------------------------------------------------- repeated goal titles

    fn session_with_goal(
        id: &str,
        project_id: Option<&str>,
        project: &str,
        goal: &str,
        started_at: &str,
        ended_at: &str,
        events: Vec<Event>,
    ) -> SessionInput {
        let mut session = mk_session(id, project_id, summary(project, goal, "Done"));
        session.started_at = started_at.to_string();
        session.ended_at = ended_at.to_string();
        SessionInput { session, events }
    }

    fn commit_events(prefix: &str, project_id: Option<&str>) -> Vec<Event> {
        vec![
            mk_event(&format!("{prefix}_p"), "prompt", "Work", "2026-12-25T06:27:00Z", json!({}), project_id),
            mk_event(
                &format!("{prefix}_c"),
                "git_commit",
                "feat: done",
                "2026-12-25T06:40:00Z",
                json!({}),
                project_id,
            ),
        ]
    }

    fn edit_events(prefix: &str, project_id: Option<&str>) -> Vec<Event> {
        vec![
            mk_event(&format!("{prefix}_p"), "prompt", "Work", "2026-12-25T06:27:00Z", json!({}), project_id),
            mk_event(
                &format!("{prefix}_w"),
                "file_write",
                "/repo/a.rs",
                "2026-12-25T06:30:00Z",
                json!({"file_path": "/repo/a.rs"}),
                project_id,
            ),
        ]
    }

    #[test]
    fn duplicate_goals_in_project_get_time_ranges_on_completed_bullets() {
        let sessions = vec![
            session_with_goal(
                "ses_dup1",
                Some("p_a"),
                "acme",
                "Fix auth",
                "2026-12-25T06:27:00Z",
                "2026-12-25T07:15:00Z",
                commit_events("d1", Some("p_a")),
            ),
            session_with_goal(
                "ses_dup2",
                Some("p_a"),
                "acme",
                "Fix auth",
                "2026-12-25T08:00:00Z",
                "2026-12-25T08:45:00Z",
                commit_events("d2", Some("p_a")),
            ),
        ];
        let report = build_daily_report("2026-12-25", "UTC", &sessions);
        let p = &report.projects[0];
        assert_eq!(p.project, "acme");
        assert_eq!(p.completed.len(), 2);
        assert_eq!(
            p.completed[0].text,
            "Fix auth (06:27–07:15) — committed 1: feat: done"
        );
        assert_eq!(
            p.completed[1].text,
            "Fix auth (08:00–08:45) — committed 1: feat: done"
        );
        assert!(report.markdown.contains("Fix auth (06:27–07:15) — committed 1"), "{}", report.markdown);
        assert!(report.markdown.contains("Fix auth (08:00–08:45) — committed 1"), "{}", report.markdown);
    }

    #[test]
    fn duplicate_goals_match_trimmed_case_insensitive_and_apply_to_assistant_bullets() {
        let assistant_events = |prefix: &str| {
            vec![
                mk_event(&format!("{prefix}_p"), "prompt", "Work", "2026-12-25T06:27:00Z", json!({}), Some("p_a")),
                mk_event(
                    &format!("{prefix}_t"),
                    "assistant_text",
                    "Shipped it",
                    "2026-12-25T06:50:00Z",
                    json!({"text": "Shipped it"}),
                    Some("p_a"),
                ),
            ]
        };
        let mut first = session_with_goal(
            "ses_case1",
            Some("p_a"),
            "acme",
            "  Fix Auth  ",
            "2026-12-25T06:27:00Z",
            "2026-12-25T07:15:00Z",
            assistant_events("a1"),
        );
        first.session.summary.as_mut().unwrap().outcome = "Shipped it".to_string();
        let mut second = session_with_goal(
            "ses_case2",
            Some("p_a"),
            "acme",
            "fix auth",
            "2026-12-25T08:00:00Z",
            "2026-12-25T08:45:00Z",
            assistant_events("a2"),
        );
        second.session.summary.as_mut().unwrap().outcome = "Shipped it".to_string();
        let report = build_daily_report("2026-12-25", "UTC", &[first, second]);
        let p = &report.projects[0];
        assert_eq!(p.completed.len(), 2);
        assert_eq!(p.completed[0].text, "Fix Auth (06:27–07:15) — Shipped it");
        assert_eq!(p.completed[1].text, "fix auth (08:00–08:45) — Shipped it");
    }

    #[test]
    fn duplicate_goals_apply_to_in_progress_edit_bullets() {
        let sessions = vec![
            session_with_goal(
                "ses_edit1",
                Some("p_b"),
                "beta",
                "Tweak styles",
                "2026-12-25T06:27:00Z",
                "2026-12-25T07:15:00Z",
                edit_events("e1", Some("p_b")),
            ),
            session_with_goal(
                "ses_edit2",
                Some("p_b"),
                "beta",
                "Tweak styles",
                "2026-12-25T08:00:00Z",
                "2026-12-25T08:45:00Z",
                edit_events("e2", Some("p_b")),
            ),
        ];
        let report = build_daily_report("2026-12-25", "UTC", &sessions);
        let p = &report.projects[0];
        assert_eq!(p.in_progress.len(), 2);
        assert_eq!(p.in_progress[0].text, "In progress: Tweak styles (06:27–07:15)");
        assert_eq!(p.in_progress[1].text, "In progress: Tweak styles (08:00–08:45)");
    }

    #[test]
    fn duplicate_goal_suffix_uses_report_timezone() {
        let sessions = vec![
            session_with_goal(
                "ses_tz1",
                Some("p_a"),
                "acme",
                "Fix auth",
                "2026-12-25T06:27:00Z",
                "2026-12-25T07:15:00Z",
                commit_events("tz1", Some("p_a")),
            ),
            session_with_goal(
                "ses_tz2",
                Some("p_a"),
                "acme",
                "Fix auth",
                "2026-12-25T08:00:00Z",
                "2026-12-25T08:45:00Z",
                commit_events("tz2", Some("p_a")),
            ),
        ];
        // UTC 06:27–07:15 is 13:27–14:15 in Asia/Jakarta.
        let report = build_daily_report("2026-12-25", "Asia/Jakarta", &sessions);
        let p = &report.projects[0];
        assert_eq!(
            p.completed[0].text,
            "Fix auth (13:27–14:15) — committed 1: feat: done"
        );
        assert_eq!(
            p.completed[1].text,
            "Fix auth (15:00–15:45) — committed 1: feat: done"
        );
    }

    #[test]
    fn unique_goals_stay_unchanged() {
        let sessions = vec![
            session_with_goal(
                "ses_uniq1",
                Some("p_a"),
                "acme",
                "Fix auth",
                "2026-12-25T06:27:00Z",
                "2026-12-25T07:15:00Z",
                commit_events("u1", Some("p_a")),
            ),
            session_with_goal(
                "ses_uniq2",
                Some("p_a"),
                "acme",
                "Refactor parser",
                "2026-12-25T08:00:00Z",
                "2026-12-25T08:45:00Z",
                commit_events("u2", Some("p_a")),
            ),
        ];
        let report = build_daily_report("2026-12-25", "UTC", &sessions);
        let p = &report.projects[0];
        assert_eq!(p.completed[0].text, "Fix auth — committed 1: feat: done");
        assert_eq!(p.completed[1].text, "Refactor parser — committed 1: feat: done");
    }

    #[test]
    fn duplicate_goals_in_unassigned_project_get_time_ranges() {
        let sessions = vec![
            session_with_goal(
                "ses_un1",
                None,
                "ignored",
                "Fix auth",
                "2026-12-25T06:27:00Z",
                "2026-12-25T07:15:00Z",
                commit_events("un1", None),
            ),
            session_with_goal(
                "ses_un2",
                None,
                "ignored",
                "Fix auth",
                "2026-12-25T08:00:00Z",
                "2026-12-25T08:45:00Z",
                commit_events("un2", None),
            ),
        ];
        let report = build_daily_report("2026-12-25", "UTC", &sessions);
        let p = &report.projects[0];
        assert_eq!(p.project, "Unassigned");
        assert_eq!(
            p.completed[0].text,
            "Fix auth (06:27–07:15) — committed 1: feat: done"
        );
        assert_eq!(
            p.completed[1].text,
            "Fix auth (08:00–08:45) — committed 1: feat: done"
        );
    }

    #[test]
    fn same_goal_in_different_projects_is_not_suffixed() {
        let sessions = vec![
            session_with_goal(
                "ses_proj1",
                Some("p_a"),
                "acme",
                "Fix auth",
                "2026-12-25T06:27:00Z",
                "2026-12-25T07:15:00Z",
                commit_events("pr1", Some("p_a")),
            ),
            session_with_goal(
                "ses_proj2",
                Some("p_b"),
                "beta",
                "Fix auth",
                "2026-12-25T08:00:00Z",
                "2026-12-25T08:45:00Z",
                commit_events("pr2", Some("p_b")),
            ),
        ];
        let report = build_daily_report("2026-12-25", "UTC", &sessions);
        assert_eq!(report.projects.len(), 2);
        for p in &report.projects {
            assert_eq!(p.completed[0].text, "Fix auth — committed 1: feat: done");
        }
    }

    #[test]
    fn blocked_session_with_gitlab_activity_shows_both() {
        let mut s = summary("beta", "Fix auth", "Worked on beta");
        s.blockers = vec!["push rejected".to_string()];
        let input = SessionInput {
            session: mk_session("ses_blk_gitlab", Some("p_bg"), s),
            events: vec![
                mk_event(
                    "evt_bg_p",
                    "prompt",
                    "Fix auth",
                    "2026-12-25T08:00:00Z",
                    json!({}),
                    Some("p_bg"),
                ),
                mk_event(
                    "evt_bg_g",
                    "gitlab_mr",
                    "opened MR !9: Fix auth retry",
                    "2026-12-25T08:02:00Z",
                    json!({"project_path": "royhananwar/beta"}),
                    Some("p_bg"),
                ),
                mk_event(
                    "evt_bg_e",
                    "tool_error",
                    "push rejected",
                    "2026-12-25T08:05:00Z",
                    json!({}),
                    Some("p_bg"),
                ),
            ],
        };
        let report = build_daily_report("2026-12-25", "UTC", &[input]);
        let p = &report.projects[0];
        assert_eq!(p.completed.len(), 1);
        assert_eq!(p.completed[0].text, "GitLab: opened MR !9: Fix auth retry");
        assert_eq!(p.completed[0].event_ids, vec!["evt_bg_g"]);
        assert!(p.in_progress.is_empty());
        assert_eq!(p.loose_ends.len(), 1);
        assert_eq!(p.loose_ends[0].text, "Blocked: push rejected");
    }
}
