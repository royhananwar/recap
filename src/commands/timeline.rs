//! `recap timeline [--since D] [--until D]`.
//!
//! Collects the whole range once, then prints per-day sessions with event and
//! commit counts (and evidence lines under `--raw`).

use crate::commands::{collect_range, local_day_window, validate_range, QueryOpts};
use crate::config::Config;
use crate::db::Db;
use crate::models::{Event, Session};
use crate::pipeline::sessionize::sessionize;
use crate::trace::trace;
use crate::util::{basename, format_rfc3339, local_hhmm, one_line, short_id, truncate_chars};
use anyhow::Result;
use chrono::NaiveDate;
use std::collections::HashMap;
use std::path::Path;

pub async fn run(cfg: &Config, db: &mut Db, opts: &QueryOpts, today: NaiveDate) -> Result<()> {
    let (since, until) = validate_range(
        opts.since.as_deref(),
        opts.until.as_deref(),
        1,
        today,
    )?;
    let day_count = (until - since).num_days() + 1;
    trace(
        "timeline",
        format!("range {since} → {until} ({day_count} day(s))"),
    );

    let after_until = until
        .succ_opt()
        .ok_or_else(|| anyhow::anyhow!("date out of range: {until}"))?;
    let range_start = local_day_window(since, cfg)?.start_utc;
    let range_end = local_day_window(after_until, cfg)?.start_utc;
    let warnings = collect_range(cfg, db, range_start, range_end).await?;
    for warning in &warnings {
        eprintln!("warning: {warning}");
    }

    // Resolve the project filter after collection: on a fresh DB the project may
    // only have been seeded by this run's collectors.
    let filter_id: Option<String> = match opts.project.as_deref() {
        Some(name) => match db.find_project(name)? {
            Some(project) => Some(project.id),
            None => anyhow::bail!("project '{name}' not found (try `recap projects`)"),
        },
        None => None,
    };

    let mut json_days: Vec<serde_json::Value> = Vec::new();
    let mut printed_any = false;
    let mut total_sessions = 0usize;
    let mut days_with_sessions = 0usize;
    let mut date = since;

    loop {
        let win = local_day_window(date, cfg)?;
        let start_s = format_rfc3339(win.start_utc);
        let end_s = format_rfc3339(win.end_utc);
        let events = db.events_between(&start_s, &end_s)?;
        let by_id: HashMap<String, Event> = events
            .iter()
            .map(|ev| (ev.id.clone(), ev.clone()))
            .collect();
        let names: HashMap<String, String> = db
            .list_projects()?
            .into_iter()
            .map(|p| (p.id, p.name))
            .collect();

        let mut sessions = sessionize(&events, cfg.general.session_gap_minutes);
        trace(
            "sessionize",
            format!(
                "{}: {} session(s) from {} event(s) (gap {} min)",
                date.format("%Y-%m-%d"),
                sessions.len(),
                events.len(),
                cfg.general.session_gap_minutes
            ),
        );
        if let Some(id) = filter_id.as_deref() {
            sessions.retain(|s| s.project_id.as_deref() == Some(id));
        }
        if !sessions.is_empty() {
            days_with_sessions += 1;
        }
        total_sessions += sessions.len();

        let date_str = date.format("%Y-%m-%d").to_string();

        if opts.json {
            let sessions_json: Vec<serde_json::Value> = sessions
                .iter()
                .map(|session| {
                    let sess_events = events_in_order(session, &by_id);
                    let project = project_label(session, &names);
                    let goal = session_goal(&sess_events);
                    let event_count = session.event_ids.len();
                    let commit_count = commit_count(&sess_events);
                    let events_json: Vec<serde_json::Value> = sess_events
                        .iter()
                        .map(|ev| {
                            serde_json::json!({
                                "id": ev.id,
                                "kind": ev.kind,
                                "started_at": ev.started_at,
                                "title": ev.title,
                                "source": ev.source,
                            })
                        })
                        .collect();
                    serde_json::json!({
                        "id": session.id,
                        "started_at": session.started_at,
                        "ended_at": session.ended_at,
                        "project": project,
                        "goal": goal,
                        "event_ids": session.event_ids,
                        "events": events_json,
                        "event_count": event_count,
                        "commit_count": commit_count,
                    })
                })
                .collect();
            json_days.push(serde_json::json!({
                "date": date_str,
                "sessions": sessions_json,
            }));
        } else if !sessions.is_empty() {
            printed_any = true;
            println!("## {date_str}");
            for session in &sessions {
                let sess_events = events_in_order(session, &by_id);
                let project = project_label(session, &names);
                let goal = session_goal(&sess_events);
                let start = local_hhmm(&session.started_at, win.tz);
                let end = local_hhmm(&session.ended_at, win.tz);
                let event_count = session.event_ids.len();
                let commits = commit_count(&sess_events);
                println!(
                    "{}–{}  {}  {}  ({} events, {} commits)  [{}]",
                    start,
                    end,
                    project,
                    goal,
                    event_count,
                    commits,
                    short_id(&session.id)
                );
                if opts.raw {
                    for ev in &sess_events {
                        println!(
                            "    [{}] {} {}: {}",
                            ev.id,
                            local_hhmm(&ev.started_at, win.tz),
                            ev.kind,
                            ev.title.as_deref().unwrap_or("")
                        );
                    }
                }
            }
        }

        if date == until {
            break;
        }
        date = date
            .succ_opt()
            .ok_or_else(|| anyhow::anyhow!("date out of range: {date}"))?;
    }

    trace(
        "timeline",
        format!("{total_sessions} session(s) across {days_with_sessions} day(s)"),
    );
    if opts.json {
        let payload = serde_json::json!({ "days": json_days });
        println!("{}", serde_json::to_string_pretty(&payload)?);
    } else if !printed_any {
        println!("No activity recorded for this range.");
    }

    Ok(())
}

fn events_in_order(session: &Session, by_id: &HashMap<String, Event>) -> Vec<Event> {
    session
        .event_ids
        .iter()
        .filter_map(|id| by_id.get(id).cloned())
        .collect()
}

/// Number of commit events in a session.
fn commit_count(events: &[Event]) -> usize {
    events.iter().filter(|e| e.kind == "git_commit").count()
}

fn project_label(session: &Session, names: &HashMap<String, String>) -> String {
    session
        .project_id
        .as_ref()
        .and_then(|id| names.get(id))
        .cloned()
        .unwrap_or_else(|| "Unassigned".to_string())
}

fn session_goal(events: &[Event]) -> String {
    if let Some(ev) = events.iter().find(|e| e.kind == "prompt") {
        if let Some(title) = &ev.title {
            let title = one_line(title);
            if !title.is_empty() {
                return truncate_chars(&title, 70);
            }
        }
    }
    if let Some(ev) = events.iter().find(|e| e.kind == "file_write") {
        let path = ev
            .payload_str("file_path")
            .or_else(|| ev.payload_str("notebook_path"))
            .or_else(|| ev.payload_str("file"))
            .or_else(|| ev.title.clone());
        if let Some(path) = path {
            let base = basename(Path::new(&path));
            if !base.is_empty() {
                return truncate_chars(&format!("Edit {base}"), 70);
            }
        }
    }
    if let Some(ev) = events.iter().find(|e| e.kind == "git_commit") {
        if let Some(title) = &ev.title {
            let title = one_line(title);
            if !title.is_empty() {
                return truncate_chars(&title, 70);
            }
        }
    }
    events
        .first()
        .map(|e| e.kind.clone())
        .unwrap_or_else(|| "activity".to_string())
}
