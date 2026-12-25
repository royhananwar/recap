//! Weekly report builder + plain/raw renderers (M4).

use crate::models::{DailyReport, Event, ProjectReport, ReportBullet};
use crate::summarize::SessionInput;
use crate::util::{local_hhmm, one_line, parse_tz, redact_secrets, short_id};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

const MAX_OUTCOMES: usize = 6;
const MAX_NEXT_ITEMS: usize = 8;
const UNASSIGNED: &str = "Unassigned";
const EMPTY_OUTCOMES_LINE: &str = "- (no completed work recorded)";

/// A `Blocked:` loose end that recurred on two or more days of the week.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RecurringBlocker {
    pub text: String,
    pub days: u32,
}

/// Carry-over item for next week. `kind` is `"continue"` or `"follow_up"`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct NextItem {
    pub text: String,
    pub kind: String,
}

/// One project's weekly rollup.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WeekProject {
    pub project: String,
    pub sessions: usize,
    pub commits: usize,
    pub days: u32,
    pub outcomes: Vec<ReportBullet>,
}

/// The weekly report model rendered by `recap week`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct WeekReport {
    pub range_start: String,
    pub range_end: String,
    pub timezone: String,
    pub themes: Vec<String>,
    pub projects: Vec<WeekProject>,
    pub recurring_blockers: Vec<RecurringBlocker>,
    pub next_week: Vec<NextItem>,
    pub markdown: String,
}

#[derive(Default)]
struct ProjectAgg {
    outcomes: Vec<ReportBullet>,
    seen_outcomes: HashSet<String>,
    session_ids: HashSet<String>,
    dates: BTreeSet<String>,
}

/// Mirror of `daily::project_name_for`: the report section a session belongs to.
fn input_project_name(input: &SessionInput) -> String {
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

fn project_has_bullets(p: &ProjectReport) -> bool {
    !p.completed.is_empty() || !p.in_progress.is_empty() || !p.loose_ends.is_empty()
}

fn theme_line(p: &WeekProject) -> String {
    format!(
        "{}: {} session(s), {} commit(s) across {} day(s)",
        p.project, p.sessions, p.commits, p.days
    )
}

/// Aggregate the week's per-day reports and session inputs into a `WeekReport`.
///
/// `days` may be passed in any order; `days`/`dates` sets and the "last active
/// day" selection compare ISO date strings, so output is deterministic.
pub fn build_week_report(
    range_start: &str,
    range_end: &str,
    timezone: &str,
    days: &[(String, DailyReport, Vec<SessionInput>)],
) -> WeekReport {
    let mut aggs: BTreeMap<String, ProjectAgg> = BTreeMap::new();
    // Normalized blocker key -> (original text, distinct dates).
    let mut blocker_dates: BTreeMap<String, (String, BTreeSet<String>)> = BTreeMap::new();
    let mut last_active: Option<(String, &DailyReport)> = None;

    for (date, report, _inputs) in days {
        if report.projects.iter().any(project_has_bullets) {
            let newer = match &last_active {
                Some((prev, _)) => date.as_str() > prev.as_str(),
                None => true,
            };
            if newer {
                last_active = Some((date.clone(), report));
            }
        }
        for p in &report.projects {
            let agg = aggs.entry(p.project.clone()).or_default();
            agg.dates.insert(date.clone());
            for b in p
                .completed
                .iter()
                .chain(p.in_progress.iter())
                .chain(p.loose_ends.iter())
            {
                agg.session_ids.extend(b.session_ids.iter().cloned());
            }
            for b in &p.completed {
                if agg.outcomes.len() >= MAX_OUTCOMES {
                    break;
                }
                if agg.seen_outcomes.insert(b.text.clone()) {
                    agg.outcomes.push(b.clone());
                }
            }
            for b in &p.loose_ends {
                if !b.text.starts_with("Blocked:") {
                    continue;
                }
                let key = b.text.trim().to_lowercase();
                let entry = blocker_dates
                    .entry(key)
                    .or_insert_with(|| (b.text.clone(), BTreeSet::new()));
                entry.1.insert(date.clone());
            }
        }
    }

    // Commits per project: count `git_commit` events across that project's
    // sessions (all days' inputs belong to the week's local day windows).
    let mut commit_counts: BTreeMap<String, usize> = BTreeMap::new();
    for (_date, _report, inputs) in days {
        for input in inputs {
            let commits = input
                .events
                .iter()
                .filter(|e| e.kind == "git_commit")
                .count();
            if commits > 0 {
                *commit_counts
                    .entry(input_project_name(input))
                    .or_insert(0) += commits;
            }
        }
    }

    let mut projects: Vec<WeekProject> = aggs
        .into_iter()
        .map(|(project, agg)| WeekProject {
            commits: commit_counts.get(&project).copied().unwrap_or(0),
            sessions: agg.session_ids.len(),
            days: agg.dates.len() as u32,
            outcomes: agg.outcomes,
            project,
        })
        .collect();
    projects.sort_by(|a, b| {
        b.commits
            .cmp(&a.commits)
            .then_with(|| b.sessions.cmp(&a.sessions))
            .then_with(|| a.project.cmp(&b.project))
    });

    let themes: Vec<String> = projects.iter().map(theme_line).collect();

    let mut recurring_blockers: Vec<RecurringBlocker> = blocker_dates
        .into_values()
        .filter(|(_, dates)| dates.len() >= 2)
        .map(|(text, dates)| RecurringBlocker {
            text,
            days: dates.len() as u32,
        })
        .collect();
    recurring_blockers.sort_by(|a, b| b.days.cmp(&a.days).then_with(|| a.text.cmp(&b.text)));

    // Next week: continue items from the last active day, then open questions
    // from any day of the week; deduplicated and capped at 8 total.
    let mut next_week: Vec<NextItem> = Vec::new();
    let mut seen_next: HashSet<String> = HashSet::new();
    if let Some((_, last)) = last_active {
        for p in &last.projects {
            for b in &p.in_progress {
                if next_week.len() >= MAX_NEXT_ITEMS {
                    break;
                }
                if seen_next.insert(b.text.clone()) {
                    next_week.push(NextItem {
                        text: b.text.clone(),
                        kind: "continue".to_string(),
                    });
                }
            }
        }
    }
    'days: for (_date, report, _inputs) in days {
        for p in &report.projects {
            for b in &p.loose_ends {
                if !b.text.starts_with("Open:") {
                    continue;
                }
                if next_week.len() >= MAX_NEXT_ITEMS {
                    break 'days;
                }
                if seen_next.insert(b.text.clone()) {
                    next_week.push(NextItem {
                        text: b.text.clone(),
                        kind: "follow_up".to_string(),
                    });
                }
            }
        }
    }

    let mut report = WeekReport {
        range_start: range_start.to_string(),
        range_end: range_end.to_string(),
        timezone: timezone.to_string(),
        themes,
        projects,
        recurring_blockers,
        next_week,
        markdown: String::new(),
    };
    report.markdown = render_week_plain(&report);
    report
}

/// Keep only `project` (case-insensitive) in `projects`, recompute `themes`
/// and `markdown`. Recurring blockers and next-week items are left unfiltered.
pub fn filter_week_report(report: &mut WeekReport, project: &str) {
    report
        .projects
        .retain(|p| p.project.eq_ignore_ascii_case(project));
    report.themes = report.projects.iter().map(theme_line).collect();
    report.markdown = render_week_plain(report);
}

fn project_heading(name: &str) -> String {
    let clean = one_line(&redact_secrets(name));
    if clean.is_empty() {
        UNASSIGNED.to_string()
    } else {
        clean
    }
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

fn push_evidence(
    out: &mut String,
    event_ids: &[String],
    events: &HashMap<String, Event>,
    tz: Tz,
) {
    for id in event_ids {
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
}

/// Render the weekly markdown, optionally appending evidence lines under the
/// bullet lines that carry event ids (outcome bullets in `--raw` mode).
fn render_week(report: &WeekReport, events: Option<&HashMap<String, Event>>) -> String {
    let tz = parse_tz(&report.timezone).unwrap_or(Tz::UTC);
    let mut out = format!(
        "# Recap — Week {} → {} ({})\n",
        report.range_start, report.range_end, report.timezone
    );
    if report.projects.is_empty() {
        out.push_str("\nNo activity recorded for this week.\n");
        return out;
    }

    out.push_str("\n## Themes\n");
    for theme in &report.themes {
        out.push_str(&format!("- {}\n", one_line(&redact_secrets(theme))));
    }

    out.push_str("\n## Projects\n");
    for p in &report.projects {
        out.push_str(&format!("\n### {}\n", project_heading(&p.project)));
        if p.outcomes.is_empty() {
            out.push_str(EMPTY_OUTCOMES_LINE);
            out.push('\n');
        } else {
            for b in &p.outcomes {
                out.push_str(&bullet_line(b));
                out.push('\n');
                if let Some(events) = events {
                    push_evidence(&mut out, &b.event_ids, events, tz);
                }
            }
        }
    }

    if !report.recurring_blockers.is_empty() {
        out.push_str("\n## Recurring blockers\n");
        for b in &report.recurring_blockers {
            out.push_str(&format!("- {} ({} days)\n", b.text, b.days));
        }
    }

    out.push_str("\n## Next week\n");
    if report.next_week.is_empty() {
        out.push_str("No carry-over items recorded.\n");
    } else {
        for item in &report.next_week {
            let label = if item.kind == "follow_up" {
                "Follow up"
            } else {
                "Continue"
            };
            out.push_str(&format!("- {}: {}\n", label, item.text));
        }
    }

    out
}

/// Plain (non-raw) weekly markdown.
pub fn render_week_plain(report: &WeekReport) -> String {
    render_week(report, None)
}

/// Weekly markdown with evidence lines under each outcome bullet.
pub fn render_week_raw(report: &WeekReport, events: &HashMap<String, Event>) -> String {
    render_week(report, Some(events))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Session, SessionSummary};
    use serde_json::json;

    fn bullet(text: &str, sid: &str, eids: &[&str]) -> ReportBullet {
        ReportBullet {
            text: text.to_string(),
            session_ids: vec![sid.to_string()],
            event_ids: eids.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn proj(
        name: &str,
        completed: Vec<ReportBullet>,
        in_progress: Vec<ReportBullet>,
        loose_ends: Vec<ReportBullet>,
    ) -> ProjectReport {
        ProjectReport {
            project: name.to_string(),
            completed,
            in_progress,
            loose_ends,
        }
    }

    fn daily(date: &str, projects: Vec<ProjectReport>) -> DailyReport {
        DailyReport {
            date: date.to_string(),
            timezone: "UTC".to_string(),
            generated_at: "2026-12-25T00:00:00Z".to_string(),
            projects,
            markdown: String::new(),
        }
    }

    fn mk_event(id: &str, kind: &str, title: &str, started_at: &str) -> Event {
        Event {
            id: id.to_string(),
            source: "test".to_string(),
            kind: kind.to_string(),
            started_at: started_at.to_string(),
            ended_at: None,
            project_id: Some("proj_x".to_string()),
            title: if title.is_empty() {
                None
            } else {
                Some(title.to_string())
            },
            payload_json: json!({}).to_string(),
            confidence: 0.0,
            created_at: "2026-12-25T00:00:00Z".to_string(),
        }
    }

    fn session_input(project: &str, sid: &str, commits: usize) -> SessionInput {
        let events: Vec<Event> = (0..commits)
            .map(|i| {
                mk_event(
                    &format!("evt_{sid}_{i}"),
                    "git_commit",
                    "fix: something",
                    "2026-12-21T02:00:00Z",
                )
            })
            .collect();
        SessionInput {
            session: Session {
                id: sid.to_string(),
                started_at: "2026-12-21T02:00:00Z".to_string(),
                ended_at: "2026-12-21T03:00:00Z".to_string(),
                project_id: Some(format!("proj_{project}")),
                summary: Some(SessionSummary {
                    project: project.to_string(),
                    ..Default::default()
                }),
                created_at: "2026-12-21T00:00:00Z".to_string(),
                event_ids: Vec::new(),
            },
            events,
        }
    }

    fn day(
        date: &str,
        projects: Vec<ProjectReport>,
        inputs: Vec<SessionInput>,
    ) -> (String, DailyReport, Vec<SessionInput>) {
        (date.to_string(), daily(date, projects), inputs)
    }

    #[test]
    fn themes_ordering_and_commit_counts() {
        let days = vec![
            day(
                "2026-12-21",
                vec![
                    proj(
                        "acme",
                        vec![bullet("Ship billing", "ses_aaaa1111", &["evt_c1"])],
                        vec![],
                        vec![],
                    ),
                    proj(
                        "beta",
                        vec![],
                        vec![bullet("In progress: tweak styles", "ses_bbbb2222", &[])],
                        vec![],
                    ),
                ],
                vec![
                    session_input("acme", "ses_aaaa1111", 1),
                    session_input("beta", "ses_bbbb2222", 0),
                ],
            ),
            day(
                "2026-12-22",
                vec![proj(
                    "acme",
                    vec![
                        bullet("Ship billing", "ses_aaaa3333", &["evt_c2"]),
                        bullet("Fix login", "ses_aaaa4444", &["evt_c3"]),
                    ],
                    vec![],
                    vec![],
                )],
                vec![
                    session_input("acme", "ses_aaaa3333", 1),
                    session_input("acme", "ses_aaaa4444", 1),
                ],
            ),
        ];
        let report = build_week_report("2026-12-21", "2026-12-27", "UTC", &days);
        assert_eq!(report.range_start, "2026-12-21");
        assert_eq!(report.range_end, "2026-12-27");
        assert_eq!(report.timezone, "UTC");
        let names: Vec<&str> = report.projects.iter().map(|p| p.project.as_str()).collect();
        assert_eq!(names, vec!["acme", "beta"]);
        let acme = &report.projects[0];
        assert_eq!(acme.sessions, 3);
        assert_eq!(acme.commits, 3);
        assert_eq!(acme.days, 2);
        // Duplicate completed text collapsed, order preserved, evidence kept.
        let texts: Vec<&str> = acme.outcomes.iter().map(|o| o.text.as_str()).collect();
        assert_eq!(texts, vec!["Ship billing", "Fix login"]);
        assert_eq!(acme.outcomes[0].session_ids, vec!["ses_aaaa1111"]);
        assert_eq!(acme.outcomes[0].event_ids, vec!["evt_c1"]);
        let beta = &report.projects[1];
        assert_eq!(beta.sessions, 1);
        assert_eq!(beta.commits, 0);
        assert_eq!(beta.days, 1);
        assert!(beta.outcomes.is_empty());
        assert_eq!(
            report.themes,
            vec![
                "acme: 3 session(s), 3 commit(s) across 2 day(s)".to_string(),
                "beta: 1 session(s), 0 commit(s) across 1 day(s)".to_string(),
            ]
        );
    }

    #[test]
    fn ordering_ties_break_by_sessions_then_name() {
        let days = vec![day(
            "2026-12-21",
            vec![
                proj(
                    "zeta",
                    vec![bullet("z", "ses_z1", &[])],
                    vec![],
                    vec![],
                ),
                proj(
                    "alpha",
                    vec![bullet("a", "ses_a1", &[])],
                    vec![],
                    vec![],
                ),
                proj(
                    "beta",
                    vec![
                        bullet("b1", "ses_b1", &[]),
                        bullet("b2", "ses_b2", &[]),
                    ],
                    vec![],
                    vec![],
                ),
            ],
            vec![],
        )];
        let report = build_week_report("2026-12-21", "2026-12-27", "UTC", &days);
        let names: Vec<&str> = report.projects.iter().map(|p| p.project.as_str()).collect();
        // beta has more sessions; alpha and zeta tie on 0 commits, 1 session → name asc.
        assert_eq!(names, vec!["beta", "alpha", "zeta"]);
    }

    #[test]
    fn outcomes_dedupe_and_cap_at_six() {
        let mut bullets = Vec::new();
        let texts = [
            "o0", "o1", "o1", "o2", "o3", "o4", "o5", "o6", "o7",
        ];
        for (i, t) in texts.iter().enumerate() {
            bullets.push(bullet(t, &format!("ses_{i}"), &[]));
        }
        let days = vec![day(
            "2026-12-21",
            vec![proj("acme", bullets, vec![], vec![])],
            vec![],
        )];
        let report = build_week_report("2026-12-21", "2026-12-27", "UTC", &days);
        let p = &report.projects[0];
        let out: Vec<&str> = p.outcomes.iter().map(|o| o.text.as_str()).collect();
        assert_eq!(out, vec!["o0", "o1", "o2", "o3", "o4", "o5"]);
        // o1's first occurrence (ses_1) is kept as evidence.
        assert_eq!(p.outcomes[1].session_ids, vec!["ses_1"]);
    }

    #[test]
    fn recurring_blockers_need_two_distinct_days() {
        let days = vec![
            day(
                "2026-12-21",
                vec![proj(
                    "acme",
                    vec![],
                    vec![],
                    vec![
                        bullet("Blocked: CI flake", "ses_1", &[]),
                        bullet("Blocked: CI flake", "ses_2", &[]),
                        bullet("Blocked: one-off", "ses_1", &[]),
                        bullet("Open: something", "ses_1", &[]),
                    ],
                )],
                vec![],
            ),
            day(
                "2026-12-22",
                vec![proj(
                    "acme",
                    vec![],
                    vec![],
                    vec![
                        bullet("Blocked: CI flake", "ses_3", &[]),
                        bullet("Blocked: other", "ses_3", &[]),
                    ],
                )],
                vec![],
            ),
            day(
                "2026-12-23",
                vec![proj(
                    "beta",
                    vec![],
                    vec![],
                    vec![bullet("Blocked: other", "ses_4", &[])],
                )],
                vec![],
            ),
        ];
        let report = build_week_report("2026-12-21", "2026-12-27", "UTC", &days);
        assert_eq!(
            report.recurring_blockers,
            vec![
                RecurringBlocker {
                    text: "Blocked: CI flake".to_string(),
                    days: 2,
                },
                RecurringBlocker {
                    text: "Blocked: other".to_string(),
                    days: 2,
                },
            ]
        );
        // One-off blocker and Open items are not recurring blockers.
        assert!(!report
            .recurring_blockers
            .iter()
            .any(|b| b.text.contains("one-off")));
    }

    #[test]
    fn recurring_blocker_normalizes_case_and_sorts_by_days() {
        let days = vec![
            day(
                "2026-12-21",
                vec![proj(
                    "acme",
                    vec![],
                    vec![],
                    vec![bullet("Blocked: Flaky CI", "ses_1", &[])],
                )],
                vec![],
            ),
            day(
                "2026-12-22",
                vec![proj(
                    "acme",
                    vec![],
                    vec![],
                    vec![
                        bullet("Blocked: flaky ci", "ses_2", &[]),
                        bullet("Blocked: Rare", "ses_2", &[]),
                    ],
                )],
                vec![],
            ),
            day(
                "2026-12-23",
                vec![proj(
                    "acme",
                    vec![],
                    vec![],
                    vec![bullet("Blocked: Rare", "ses_3", &[])],
                )],
                vec![],
            ),
            day(
                "2026-12-24",
                vec![proj(
                    "acme",
                    vec![],
                    vec![],
                    vec![bullet("Blocked: Rare", "ses_4", &[])],
                )],
                vec![],
            ),
        ];
        let report = build_week_report("2026-12-21", "2026-12-27", "UTC", &days);
        assert_eq!(
            report.recurring_blockers,
            vec![
                RecurringBlocker {
                    text: "Blocked: Rare".to_string(),
                    days: 3,
                },
                RecurringBlocker {
                    text: "Blocked: Flaky CI".to_string(),
                    days: 2,
                },
            ]
        );
    }

    #[test]
    fn next_week_continue_from_last_active_day_and_followups() {
        let days = vec![
            day(
                "2026-12-21",
                vec![proj(
                    "acme",
                    vec![],
                    vec![bullet("Uncommitted changes in 1 file", "ses_1", &[])],
                    vec![bullet("Open: Why does auth fail?", "ses_1", &[])],
                )],
                vec![],
            ),
            day(
                "2026-12-22",
                vec![proj(
                    "acme",
                    vec![],
                    vec![bullet("Uncommitted changes in 2 files", "ses_2", &[])],
                    vec![
                        bullet("Open: Why does auth fail?", "ses_2", &[]),
                        bullet("Blocked: ignored", "ses_2", &[]),
                    ],
                )],
                vec![],
            ),
            day("2026-12-23", vec![], vec![]),
        ];
        let report = build_week_report("2026-12-21", "2026-12-27", "UTC", &days);
        assert_eq!(
            report.next_week,
            vec![
                NextItem {
                    text: "Uncommitted changes in 2 files".to_string(),
                    kind: "continue".to_string(),
                },
                NextItem {
                    text: "Open: Why does auth fail?".to_string(),
                    kind: "follow_up".to_string(),
                },
            ]
        );
    }

    #[test]
    fn next_week_caps_at_eight_across_both_kinds() {
        let continues: Vec<ReportBullet> = (0..6)
            .map(|i| bullet(&format!("In progress {i}"), &format!("ses_c{i}"), &[]))
            .collect();
        let opens: Vec<ReportBullet> = (0..5)
            .map(|i| bullet(&format!("Open: q{i}"), &format!("ses_o{i}"), &[]))
            .collect();
        let days = vec![day(
            "2026-12-21",
            vec![proj("acme", vec![], continues, opens)],
            vec![],
        )];
        let report = build_week_report("2026-12-21", "2026-12-27", "UTC", &days);
        assert_eq!(report.next_week.len(), 8);
        assert_eq!(
            report
                .next_week
                .iter()
                .filter(|i| i.kind == "continue")
                .count(),
            6
        );
        assert_eq!(
            report
                .next_week
                .iter()
                .filter(|i| i.kind == "follow_up")
                .count(),
            2
        );
        assert_eq!(report.next_week[6].text, "Open: q0");
        assert_eq!(report.next_week[7].text, "Open: q1");
    }

    #[test]
    fn empty_week_markdown() {
        let report = build_week_report("2026-12-21", "2026-12-27", "UTC", &[]);
        assert!(report.projects.is_empty());
        assert!(report.themes.is_empty());
        assert!(report.recurring_blockers.is_empty());
        assert!(report.next_week.is_empty());
        assert_eq!(
            report.markdown,
            "# Recap — Week 2026-12-21 → 2026-12-27 (UTC)\n\nNo activity recorded for this week.\n"
        );
        // Trivial day reports with no project bullets are also an empty week.
        let days = vec![day("2026-12-21", vec![], vec![])];
        let report = build_week_report("2026-12-21", "2026-12-27", "UTC", &days);
        assert_eq!(
            report.markdown,
            "# Recap — Week 2026-12-21 → 2026-12-27 (UTC)\n\nNo activity recorded for this week.\n"
        );
    }

    #[test]
    fn markdown_structure_full() {
        let days = vec![
            day(
                "2026-12-21",
                vec![
                    proj(
                        "acme",
                        vec![bullet("Ship billing", "ses_aaaa1111", &["evt_c1"])],
                        vec![],
                        vec![
                            bullet("Blocked: CI flake", "ses_aaaa1111", &[]),
                            bullet("Open: Why does auth fail?", "ses_aaaa1111", &[]),
                        ],
                    ),
                    proj(
                        "beta",
                        vec![],
                        vec![bullet("In progress: tweak styles", "ses_bbbb2222", &[])],
                        vec![],
                    ),
                ],
                vec![],
            ),
            day(
                "2026-12-22",
                vec![proj(
                    "acme",
                    vec![],
                    vec![bullet("Uncommitted changes in 1 file", "ses_aaaa3333", &[])],
                    vec![bullet("Blocked: CI flake", "ses_aaaa3333", &[])],
                )],
                vec![],
            ),
        ];
        let report = build_week_report("2026-12-21", "2026-12-27", "UTC", &days);
        let expected = concat!(
            "# Recap — Week 2026-12-21 → 2026-12-27 (UTC)\n",
            "\n",
            "## Themes\n",
            "- acme: 2 session(s), 0 commit(s) across 2 day(s)\n",
            "- beta: 1 session(s), 0 commit(s) across 1 day(s)\n",
            "\n",
            "## Projects\n",
            "\n",
            "### acme\n",
            "- Ship billing [aaaa1111]\n",
            "\n",
            "### beta\n",
            "- (no completed work recorded)\n",
            "\n",
            "## Recurring blockers\n",
            "- Blocked: CI flake (2 days)\n",
            "\n",
            "## Next week\n",
            "- Continue: Uncommitted changes in 1 file\n",
            "- Follow up: Open: Why does auth fail?\n",
        );
        assert_eq!(report.markdown, expected);
    }

    #[test]
    fn markdown_omits_recurring_blockers_when_empty_and_shows_none_next_week() {
        let days = vec![day(
            "2026-12-21",
            vec![proj(
                "acme",
                vec![bullet("Ship billing", "ses_aaaa1111", &[])],
                vec![],
                vec![],
            )],
            vec![],
        )];
        let report = build_week_report("2026-12-21", "2026-12-27", "UTC", &days);
        assert!(!report.markdown.contains("## Recurring blockers"));
        assert!(report.markdown.contains("\n## Next week\nNo carry-over items recorded.\n"));
        assert!(report.markdown.ends_with("No carry-over items recorded.\n"));
    }

    #[test]
    fn render_raw_inserts_evidence_under_outcomes_only() {
        let days = vec![day(
            "2026-12-21",
            vec![proj(
                "acme",
                vec![bullet(
                    "Fix login — committed 1: fix: login",
                    "ses_aaaa1111",
                    &["evt_c1", "evt_missing"],
                )],
                vec![],
                vec![],
            )],
            vec![],
        )];
        let report = build_week_report(
            "2026-12-21",
            "2026-12-27",
            "Asia/Jakarta",
            &days,
        );
        let mut events = HashMap::new();
        events.insert(
            "evt_c1".to_string(),
            mk_event(
                "evt_c1",
                "git_commit",
                "fix: login",
                "2026-12-21T02:30:00Z",
            ),
        );
        let raw = render_week_raw(&report, &events);
        assert!(
            raw.contains(
                "- Fix login — committed 1: fix: login [aaaa1111]\n  - [evt_c1] 09:30 git_commit: fix: login\n"
            ),
            "{raw}"
        );
        // Missing evidence ids are skipped.
        assert!(!raw.contains("evt_missing"), "{raw}");
        // Themes and next-week lines never gain evidence lines.
        assert!(raw.contains("## Themes\n- acme: 1 session(s)"));
        // Plain render has no evidence lines.
        assert!(!render_week_plain(&report).contains("  - ["));
        // Invalid timezone falls back to UTC.
        let mut report_bad_tz = report.clone();
        report_bad_tz.timezone = "Not/AZone".to_string();
        let raw_bad = render_week_raw(&report_bad_tz, &events);
        assert!(raw_bad.contains("[evt_c1] 02:30 git_commit: fix: login"), "{raw_bad}");
        // Missing title gets a placeholder.
        let mut events_no_title = HashMap::new();
        events_no_title.insert(
            "evt_c1".to_string(),
            mk_event("evt_c1", "git_commit", "", "2026-12-21T02:30:00Z"),
        );
        let raw_no_title = render_week_raw(&report, &events_no_title);
        assert!(raw_no_title.contains("git_commit: (no title)"), "{raw_no_title}");
    }

    #[test]
    fn filter_week_report_keeps_project_and_rebuilds_markdown() {
        let days = vec![day(
            "2026-12-21",
            vec![
                proj(
                    "acme",
                    vec![bullet("Ship billing", "ses_aaaa1111", &[])],
                    vec![],
                    vec![],
                ),
                proj(
                    "beta",
                    vec![bullet("Tweak styles", "ses_bbbb2222", &[])],
                    vec![],
                    vec![],
                ),
            ],
            vec![],
        )];
        let mut report = build_week_report("2026-12-21", "2026-12-27", "UTC", &days);
        filter_week_report(&mut report, "ACME");
        assert_eq!(report.projects.len(), 1);
        assert_eq!(report.projects[0].project, "acme");
        assert_eq!(report.themes, vec!["acme: 1 session(s), 0 commit(s) across 1 day(s)"]);
        assert!(report.markdown.contains("### acme"));
        assert!(!report.markdown.contains("### beta"));
        assert!(report.markdown.contains("- Ship billing [aaaa1111]"));

        filter_week_report(&mut report, "nope");
        assert!(report.projects.is_empty());
        assert!(report.themes.is_empty());
        assert_eq!(
            report.markdown,
            "# Recap — Week 2026-12-21 → 2026-12-27 (UTC)\n\nNo activity recorded for this week.\n"
        );
    }

    #[test]
    fn json_shape_contains_expected_fields() {
        let days = vec![day(
            "2026-12-21",
            vec![proj(
                "acme",
                vec![bullet("Ship billing", "ses_aaaa1111", &["evt_c1"])],
                vec![],
                vec![],
            )],
            vec![],
        )];
        let report = build_week_report("2026-12-21", "2026-12-27", "UTC", &days);
        let v = serde_json::to_value(&report).unwrap();
        for key in [
            "range_start",
            "range_end",
            "timezone",
            "themes",
            "projects",
            "recurring_blockers",
            "next_week",
            "markdown",
        ] {
            assert!(v.get(key).is_some(), "missing key {key} in {v}");
        }
        assert_eq!(v["projects"][0]["sessions"], 1);
        assert_eq!(v["projects"][0]["commits"], 0);
        assert_eq!(v["projects"][0]["days"], 1);
    }
}
