//! `recap standup [--json] [--raw]` — yesterday, today and blockers.
//!
//! One `collect_range` covers yesterday 00:00 through the end of today (local
//! time); both days are summarized deterministically with `persist = true` so
//! sessions and summaries stay fresh.

use crate::commands::{collect_range, local_day_window, summarize_day_from_db, QueryOpts};
use crate::config::Config;
use crate::db::Db;
use crate::models::{Event, ProjectReport, ReportBullet};
use crate::summarize::deterministic::DeterministicSummarizer;
use crate::trace::trace;
use crate::util::{local_hhmm, one_line, parse_tz, redact_secrets, short_id};
use anyhow::Result;
use chrono::NaiveDate;
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// One day of a standup: its date and the day's per-project report sections.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DaySection {
    pub date: String,
    pub projects: Vec<ProjectReport>,
}

/// A `Blocked:` / `Open:` loose end surfaced in the standup blockers list.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct BlockerItem {
    pub project: String,
    pub text: String,
    pub session_ids: Vec<String>,
    pub event_ids: Vec<String>,
}

/// The standup report model (`--json` output).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StandupReport {
    pub date: String,
    pub timezone: String,
    pub yesterday: DaySection,
    pub today: DaySection,
    pub blockers: Vec<BlockerItem>,
}

/// `(yesterday, today)` for a given local today date.
fn standup_dates(today: NaiveDate) -> Result<(NaiveDate, NaiveDate)> {
    let yesterday = today
        .pred_opt()
        .ok_or_else(|| anyhow::anyhow!("date underflow for {today}"))?;
    Ok((yesterday, today))
}

/// Bullets shown for a project in a day section: completed first; when none,
/// fall back to in-progress, then loose ends (so blocked-only projects show).
fn section_bullets(p: &ProjectReport) -> &[ReportBullet] {
    if !p.completed.is_empty() {
        &p.completed
    } else if !p.in_progress.is_empty() {
        &p.in_progress
    } else {
        &p.loose_ends
    }
}

/// All `Blocked:` / `Open:` loose ends from the given day sections, in day and
/// project order.
fn collect_blockers(days: &[&DaySection]) -> Vec<BlockerItem> {
    let mut out = Vec::new();
    for day in days {
        for p in &day.projects {
            for b in &p.loose_ends {
                if b.text.starts_with("Blocked:") || b.text.starts_with("Open:") {
                    out.push(BlockerItem {
                        project: p.project.clone(),
                        text: b.text.clone(),
                        session_ids: b.session_ids.clone(),
                        event_ids: b.event_ids.clone(),
                    });
                }
            }
        }
    }
    out
}

fn project_heading(name: &str) -> String {
    let clean = one_line(&redact_secrets(name));
    if clean.is_empty() {
        "Unassigned".to_string()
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

fn blocker_line(b: &BlockerItem) -> String {
    let mut line = format!("- [{}] {}", project_heading(&b.project), b.text);
    for id in &b.session_ids {
        line.push_str(&format!(" [{}]", short_id(id)));
    }
    line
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

/// Render the standup markdown, optionally appending evidence lines under each
/// bullet line (`--raw`).
fn render_standup(report: &StandupReport, events: Option<&HashMap<String, Event>>) -> String {
    let tz = parse_tz(&report.timezone).unwrap_or(Tz::UTC);
    let mut out = format!("# Standup — {} ({})\n", report.date, report.timezone);

    for (label, section) in [("Yesterday", &report.yesterday), ("Today", &report.today)] {
        out.push_str(&format!("\n## {} — {}\n", label, section.date));
        let mut wrote_any = false;
        for p in &section.projects {
            let bullets = section_bullets(p);
            if bullets.is_empty() {
                continue;
            }
            wrote_any = true;
            out.push_str(&format!("\n### {}\n", project_heading(&p.project)));
            for b in bullets {
                out.push_str(&bullet_line(b));
                out.push('\n');
                if let Some(events) = events {
                    push_evidence(&mut out, &b.event_ids, events, tz);
                }
            }
        }
        if !wrote_any {
            out.push_str("\nNo activity recorded.\n");
        }
    }

    out.push_str("\n## Blockers\n");
    if report.blockers.is_empty() {
        out.push_str("No blockers recorded.\n");
    } else {
        for b in &report.blockers {
            out.push_str(&blocker_line(b));
            out.push('\n');
            if let Some(events) = events {
                push_evidence(&mut out, &b.event_ids, events, tz);
            }
        }
    }

    out
}

pub fn render_standup_plain(report: &StandupReport) -> String {
    render_standup(report, None)
}

fn render_standup_raw(report: &StandupReport, events: &HashMap<String, Event>) -> String {
    render_standup(report, Some(events))
}

pub async fn run(cfg: &Config, db: &mut Db, opts: &QueryOpts, today: NaiveDate) -> Result<()> {
    let (yesterday, today) = standup_dates(today)?;
    trace("standup", format!("yesterday {yesterday} · today {today}"));
    let start = local_day_window(yesterday, cfg)?.start_utc;
    let after_today = today
        .succ_opt()
        .ok_or_else(|| anyhow::anyhow!("date out of range: {today}"))?;
    let end = local_day_window(after_today, cfg)?.start_utc;
    let warnings = collect_range(cfg, db, start, end).await?;
    for warning in &warnings {
        eprintln!("warning: {warning}");
    }

    let tz_name = cfg.resolved_timezone_name();
    let det = DeterministicSummarizer {
        timezone: tz_name.clone(),
    };
    let (y_report, y_inputs, y_events) =
        summarize_day_from_db(cfg, db, yesterday, &det, true).await?;
    let (t_report, t_inputs, t_events) =
        summarize_day_from_db(cfg, db, today, &det, true).await?;

    let mut yesterday_section = DaySection {
        date: yesterday.format("%Y-%m-%d").to_string(),
        projects: y_report.projects,
    };
    let mut today_section = DaySection {
        date: today.format("%Y-%m-%d").to_string(),
        projects: t_report.projects,
    };

    if let Some(filter) = opts.project.as_deref() {
        let project = db.find_project(filter)?.ok_or_else(|| {
            anyhow::anyhow!("project '{filter}' not found (try `recap projects`)")
        })?;
        yesterday_section
            .projects
            .retain(|p| p.project.eq_ignore_ascii_case(&project.name));
        today_section
            .projects
            .retain(|p| p.project.eq_ignore_ascii_case(&project.name));
    }

    let blockers = collect_blockers(&[&yesterday_section, &today_section]);
    let mut report = StandupReport {
        date: today.format("%Y-%m-%d").to_string(),
        timezone: tz_name,
        yesterday: yesterday_section,
        today: today_section,
        blockers,
    };

    // One-call LLM standup recap over both days' collated facts. Deterministic
    // providers and `--no-llm` skip this silently; failures keep the report.
    if !opts.no_llm {
        let _ = crate::summarize::llm::compose_standup(
            cfg,
            &mut report,
            &y_inputs,
            &t_inputs,
            opts.verbose,
        )
        .await;
    }
    trace(
        "report",
        format!(
            "standup: yesterday {} project(s), today {} project(s), {} blocker(s)",
            report.yesterday.projects.len(),
            report.today.projects.len(),
            report.blockers.len()
        ),
    );

    if opts.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else if opts.raw {
        let mut events: HashMap<String, Event> = HashMap::new();
        for ev in y_events.into_iter().chain(t_events) {
            events.insert(ev.id.clone(), ev);
        }
        print!("{}", render_standup_raw(&report, &events));
    } else {
        print!("{}", render_standup_plain(&report));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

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

    fn section(date: &str, projects: Vec<ProjectReport>) -> DaySection {
        DaySection {
            date: date.to_string(),
            projects,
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

    #[test]
    fn dates_compute_yesterday_across_boundaries() {
        assert_eq!(
            standup_dates(date(2026, 12, 25)).unwrap(),
            (date(2026, 12, 24), date(2026, 12, 25))
        );
        assert_eq!(
            standup_dates(date(2026, 1, 1)).unwrap(),
            (date(2025, 12, 31), date(2026, 1, 1))
        );
        // Leap day.
        assert_eq!(
            standup_dates(date(2024, 3, 1)).unwrap(),
            (date(2024, 2, 29), date(2024, 3, 1))
        );
    }

    #[test]
    fn day_section_prefers_completed_then_in_progress_then_loose_ends() {
        let completed_and_more = proj(
            "acme",
            vec![bullet("done", "ses_1", &[])],
            vec![bullet("wip", "ses_1", &[])],
            vec![bullet("Blocked: x", "ses_1", &[])],
        );
        let texts: Vec<&str> = section_bullets(&completed_and_more)
            .iter()
            .map(|b| b.text.as_str())
            .collect();
        assert_eq!(texts, vec!["done"]);

        let wip_and_loose = proj(
            "acme",
            vec![],
            vec![bullet("wip", "ses_1", &[])],
            vec![bullet("Blocked: x", "ses_1", &[])],
        );
        let texts: Vec<&str> = section_bullets(&wip_and_loose)
            .iter()
            .map(|b| b.text.as_str())
            .collect();
        assert_eq!(texts, vec!["wip"]);

        let loose_only = proj(
            "acme",
            vec![],
            vec![],
            vec![bullet("Blocked: x", "ses_1", &[])],
        );
        let texts: Vec<&str> = section_bullets(&loose_only)
            .iter()
            .map(|b| b.text.as_str())
            .collect();
        assert_eq!(texts, vec!["Blocked: x"]);

        let empty = proj("acme", vec![], vec![], vec![]);
        assert!(section_bullets(&empty).is_empty());
    }

    #[test]
    fn blockers_collect_blocked_and_open_loose_ends_from_both_days() {
        let yesterday = section(
            "2026-12-24",
            vec![
                proj(
                    "acme",
                    vec![bullet("Done", "ses_1", &["evt_done"])],
                    vec![],
                    vec![
                        bullet("Blocked: CI flake", "ses_1", &["evt_err"]),
                        bullet("Open: Why auth?", "ses_1", &[]),
                    ],
                ),
                proj(
                    "beta",
                    vec![],
                    vec![],
                    vec![bullet("Note: not a blocker", "ses_2", &[])],
                ),
            ],
        );
        let today = section(
            "2026-12-25",
            vec![proj(
                "beta",
                vec![],
                vec![],
                vec![
                    bullet("Open: Ship?", "ses_3", &["evt_p"]),
                    bullet("Blocked: permissions", "ses_3", &[]),
                ],
            )],
        );
        let blockers = collect_blockers(&[&yesterday, &today]);
        assert_eq!(
            blockers,
            vec![
                BlockerItem {
                    project: "acme".to_string(),
                    text: "Blocked: CI flake".to_string(),
                    session_ids: vec!["ses_1".to_string()],
                    event_ids: vec!["evt_err".to_string()],
                },
                BlockerItem {
                    project: "acme".to_string(),
                    text: "Open: Why auth?".to_string(),
                    session_ids: vec!["ses_1".to_string()],
                    event_ids: vec![],
                },
                BlockerItem {
                    project: "beta".to_string(),
                    text: "Open: Ship?".to_string(),
                    session_ids: vec!["ses_3".to_string()],
                    event_ids: vec!["evt_p".to_string()],
                },
                BlockerItem {
                    project: "beta".to_string(),
                    text: "Blocked: permissions".to_string(),
                    session_ids: vec!["ses_3".to_string()],
                    event_ids: vec![],
                },
            ]
        );
    }

    fn sample_report() -> StandupReport {
        StandupReport {
            date: "2026-12-25".to_string(),
            timezone: "UTC".to_string(),
            yesterday: section(
                "2026-12-24",
                vec![proj(
                    "acme",
                    vec![bullet("Ship billing", "ses_aaaa1111", &["evt_c1"])],
                    vec![],
                    vec![bullet("Blocked: CI flake", "ses_aaaa1111", &["evt_err1"])],
                )],
            ),
            today: section(
                "2026-12-25",
                vec![proj(
                    "beta",
                    vec![bullet("Fix login", "ses_bbbb2222", &["evt_c2"])],
                    vec![],
                    vec![],
                )],
            ),
            blockers: vec![BlockerItem {
                project: "acme".to_string(),
                text: "Blocked: CI flake".to_string(),
                session_ids: vec!["ses_aaaa1111".to_string()],
                event_ids: vec!["evt_err1".to_string()],
            }],
        }
    }

    #[test]
    fn render_plain_structure() {
        let report = sample_report();
        let expected = concat!(
            "# Standup — 2026-12-25 (UTC)\n",
            "\n",
            "## Yesterday — 2026-12-24\n",
            "\n",
            "### acme\n",
            "- Ship billing [aaaa1111]\n",
            "\n",
            "## Today — 2026-12-25\n",
            "\n",
            "### beta\n",
            "- Fix login [bbbb2222]\n",
            "\n",
            "## Blockers\n",
            "- [acme] Blocked: CI flake [aaaa1111]\n",
        );
        assert_eq!(render_standup_plain(&report), expected);
    }

    #[test]
    fn render_plain_no_activity_and_no_blockers() {
        let report = StandupReport {
            date: "2026-12-25".to_string(),
            timezone: "UTC".to_string(),
            yesterday: section("2026-12-24", vec![]),
            today: section("2026-12-25", vec![]),
            blockers: vec![],
        };
        let md = render_standup_plain(&report);
        assert_eq!(
            md,
            concat!(
                "# Standup — 2026-12-25 (UTC)\n",
                "\n",
                "## Yesterday — 2026-12-24\n",
                "\n",
                "No activity recorded.\n",
                "\n",
                "## Today — 2026-12-25\n",
                "\n",
                "No activity recorded.\n",
                "\n",
                "## Blockers\n",
                "No blockers recorded.\n",
            )
        );
    }

    #[test]
    fn render_plain_falls_back_to_in_progress_and_loose_ends() {
        let report = StandupReport {
            date: "2026-12-25".to_string(),
            timezone: "UTC".to_string(),
            yesterday: section(
                "2026-12-24",
                vec![proj(
                    "acme",
                    vec![],
                    vec![bullet("Uncommitted changes in 2 files", "ses_1", &[])],
                    vec![bullet("Blocked: CI flake", "ses_1", &[])],
                )],
            ),
            today: section(
                "2026-12-25",
                vec![proj(
                    "beta",
                    vec![],
                    vec![],
                    vec![bullet("Blocked: permissions", "ses_2", &[])],
                )],
            ),
            blockers: vec![],
        };
        let md = render_standup_plain(&report);
        assert!(
            md.contains("### acme\n- Uncommitted changes in 2 files [1]\n")
                || md.contains("- Uncommitted changes in 2 files ["),
            "{md}"
        );
        // In-progress takes precedence over loose ends in the day section.
        assert!(!md.contains("### acme\n- Blocked: CI flake"), "{md}");
        assert!(md.contains("### beta\n- Blocked: permissions"), "{md}");
    }

    #[test]
    fn render_raw_adds_evidence_under_bullets_and_blockers() {
        let report = sample_report();
        let mut events = HashMap::new();
        events.insert(
            "evt_c1".to_string(),
            mk_event("evt_c1", "git_commit", "feat: billing", "2026-12-24T02:30:00Z"),
        );
        events.insert(
            "evt_c2".to_string(),
            mk_event("evt_c2", "git_commit", "fix: login", "2026-12-25T03:00:00Z"),
        );
        events.insert(
            "evt_err1".to_string(),
            mk_event("evt_err1", "tool_error", "CI flake", "2026-12-24T02:45:00Z"),
        );
        let raw = render_standup_raw(&report, &events);
        assert!(
            raw.contains(
                "- Ship billing [aaaa1111]\n  - [evt_c1] 02:30 git_commit: feat: billing\n"
            ),
            "{raw}"
        );
        assert!(
            raw.contains(
                "- Fix login [bbbb2222]\n  - [evt_c2] 03:00 git_commit: fix: login\n"
            ),
            "{raw}"
        );
        assert!(
            raw.contains(
                "- [acme] Blocked: CI flake [aaaa1111]\n  - [evt_err1] 02:45 tool_error: CI flake\n"
            ),
            "{raw}"
        );
        // Missing events are skipped; invalid timezone falls back to UTC.
        let raw_missing = render_standup_raw(&report, &HashMap::new());
        assert!(!raw_missing.contains("  - [evt_"), "{raw_missing}");
        let mut report_bad_tz = report.clone();
        report_bad_tz.timezone = "Not/AZone".to_string();
        let raw_bad = render_standup_raw(&report_bad_tz, &events);
        assert!(raw_bad.contains("[evt_c1] 02:30 git_commit: feat: billing"), "{raw_bad}");
        // Title-less events get a placeholder.
        let mut events_no_title = HashMap::new();
        events_no_title.insert(
            "evt_c1".to_string(),
            mk_event("evt_c1", "git_commit", "", "2026-12-24T02:30:00Z"),
        );
        let raw_no_title = render_standup_raw(&report, &events_no_title);
        assert!(raw_no_title.contains("[evt_c1] 02:30 git_commit: (no title)"), "{raw_no_title}");
    }

    #[test]
    fn json_shape_matches_standup_contract() {
        let report = sample_report();
        let v = serde_json::to_value(&report).unwrap();
        assert_eq!(v["date"], "2026-12-25");
        assert_eq!(v["timezone"], "UTC");
        assert_eq!(v["yesterday"]["date"], "2026-12-24");
        assert_eq!(v["today"]["date"], "2026-12-25");
        assert_eq!(v["yesterday"]["projects"][0]["project"], "acme");
        assert_eq!(v["blockers"][0]["project"], "acme");
        assert_eq!(v["blockers"][0]["text"], "Blocked: CI flake");
        assert_eq!(v["blockers"][0]["session_ids"][0], "ses_aaaa1111");
        assert_eq!(v["blockers"][0]["event_ids"][0], "evt_err1");
    }
}
