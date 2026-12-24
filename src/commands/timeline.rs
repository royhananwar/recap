//! `recap timeline [--since D] [--until D]`.

use crate::commands::{collect_window, local_day_window, validate_range, QueryOpts};
use crate::config::Config;
use crate::db::Db;
use crate::models::{Event, Session};
use crate::pipeline::sessionize::sessionize;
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

    // Resolve the project filter lazily: on a fresh DB the project may only be
    // seeded by the first day's collection.
    let mut filter_id: Option<String> = None;
    let mut filter_resolved = opts.project.is_none();
    if let Some(name) = opts.project.as_deref() {
        if let Some(project) = db.find_project(name)? {
            filter_id = Some(project.id);
            filter_resolved = true;
        }
    }

    let mut json_days: Vec<serde_json::Value> = Vec::new();
    let mut printed_any = false;
    let mut date = since;

    loop {
        let win = local_day_window(date, cfg)?;
        let warnings = collect_window(cfg, db, win.start_utc, win.end_utc).await?;
        for warning in &warnings {
            eprintln!("warning: {warning}");
        }

        if !filter_resolved {
            let name = opts.project.as_deref().unwrap_or_default();
            match db.find_project(name)? {
                Some(project) => {
                    filter_id = Some(project.id);
                    filter_resolved = true;
                }
                None => {
                    anyhow::bail!("project '{name}' not found (try `recap projects`)");
                }
            }
        }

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
        if let Some(id) = filter_id.as_deref() {
            sessions.retain(|s| s.project_id.as_deref() == Some(id));
        }

        let date_str = date.format("%Y-%m-%d").to_string();

        if opts.json {
            let sessions_json: Vec<serde_json::Value> = sessions
                .iter()
                .map(|session| {
                    let sess_events = events_in_order(session, &by_id);
                    let project = project_label(session, &names);
                    let goal = session_goal(&sess_events);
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
                println!(
                    "{}–{}  {}  {}  [{}]",
                    start,
                    end,
                    project,
                    goal,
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
