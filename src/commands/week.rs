//! `recap week [--since D] [--until D] [--project P] [--json] [--raw]`.
//!
//! Default range: the Monday–Sunday local week containing today. One
//! `collect_range` covers the whole range; each day is summarized
//! deterministically (`persist = false` so weeks do not mutate session rows).

use crate::commands::{
    collect_range, local_day_window, summarize_day_from_db, validate_range, QueryOpts,
};
use crate::config::Config;
use crate::db::Db;
use crate::models::Event;
use crate::report::weekly::{
    build_week_report, filter_week_report, render_week_plain, render_week_raw,
};
use crate::summarize::deterministic::DeterministicSummarizer;
use crate::summarize::{llm, SessionInput};
use crate::trace::trace;
use anyhow::Result;
use chrono::{Datelike, Duration, NaiveDate};
use std::collections::HashMap;

/// Resolve the inclusive week range.
///
/// No `--since`/`--until` → the Monday–Sunday local week containing `today`.
/// Otherwise `--since`/`--until` are parsed with `parse_date`; one missing side
/// defaults as `validate_range` does with a 7-day window (until = today,
/// since = until − 6 days). Inverted ranges are rejected.
pub fn week_range(
    since: Option<&str>,
    until: Option<&str>,
    today: NaiveDate,
) -> Result<(NaiveDate, NaiveDate)> {
    if since.is_none() && until.is_none() {
        let offset = i64::from(today.weekday().num_days_from_monday());
        let monday = today
            .checked_sub_signed(Duration::days(offset))
            .ok_or_else(|| anyhow::anyhow!("date underflow for week containing {today}"))?;
        let sunday = monday
            .checked_add_signed(Duration::days(6))
            .ok_or_else(|| anyhow::anyhow!("date overflow for week containing {today}"))?;
        return Ok((monday, sunday));
    }
    validate_range(since, until, 7, today)
}

pub async fn run(cfg: &Config, db: &mut Db, opts: &QueryOpts, today: NaiveDate) -> Result<()> {
    let (since, until) = week_range(opts.since.as_deref(), opts.until.as_deref(), today)?;
    let day_count = (until - since).num_days() + 1;
    trace(
        "week",
        format!("range {since} → {until} ({day_count} day(s))"),
    );

    let start_win = local_day_window(since, cfg)?;
    let after_until = until
        .succ_opt()
        .ok_or_else(|| anyhow::anyhow!("date out of range: {until}"))?;
    let end_win = local_day_window(after_until, cfg)?;
    let warnings = collect_range(cfg, db, start_win.start_utc, end_win.start_utc).await?;
    for warning in &warnings {
        eprintln!("warning: {warning}");
    }

    let tz_name = cfg.resolved_timezone_name();
    let det = DeterministicSummarizer {
        timezone: tz_name.clone(),
    };
    let mut days = Vec::new();
    let mut all_inputs: Vec<SessionInput> = Vec::new();
    let mut events_by_id: HashMap<String, Event> = HashMap::new();
    let mut date = since;
    loop {
        let (report, inputs, events) =
            summarize_day_from_db(cfg, db, date, &det, false).await?;
        for ev in events {
            events_by_id.insert(ev.id.clone(), ev);
        }
        all_inputs.extend(inputs.iter().cloned());
        days.push((date.format("%Y-%m-%d").to_string(), report, inputs));
        if date == until {
            break;
        }
        date = date
            .succ_opt()
            .ok_or_else(|| anyhow::anyhow!("date out of range: {date}"))?;
    }

    let mut report = build_week_report(
        &since.format("%Y-%m-%d").to_string(),
        &until.format("%Y-%m-%d").to_string(),
        &tz_name,
        &days,
    );
    let outcome_count: usize = report.projects.iter().map(|p| p.outcomes.len()).sum();
    trace(
        "report",
        format!(
            "week: {} project(s), {} outcome(s), {} recurring blocker(s), {} next-week item(s)",
            report.projects.len(),
            outcome_count,
            report.recurring_blockers.len(),
            report.next_week.len()
        ),
    );

    // One-call LLM weekly recap over all the week's collated facts. Deterministic
    // providers and `--no-llm` skip this silently; failures keep the report.
    let composed = if !opts.no_llm {
        llm::compose_week(cfg, &mut report, &all_inputs, opts.verbose).await
    } else {
        false
    };

    if let Some(filter) = opts.project.as_deref() {
        let project = db.find_project(filter)?.ok_or_else(|| {
            anyhow::anyhow!("project '{filter}' not found (try `recap projects`)")
        })?;
        let composed_theme = if composed {
            report
                .projects
                .iter()
                .enumerate()
                .find(|(_, p)| p.project.eq_ignore_ascii_case(&project.name))
                .and_then(|(i, _)| report.themes.get(i).cloned())
        } else {
            None
        };
        filter_week_report(&mut report, &project.name);
        // Keep the composed theme line for the filtered project instead of the
        // deterministic theme that `filter_week_report` recomputes.
        if let Some(theme) = composed_theme {
            if report.themes.len() == 1 {
                report.themes[0] = theme;
                report.markdown = render_week_plain(&report);
            }
        }
    }

    if opts.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else if opts.raw {
        print!("{}", render_week_raw(&report, &events_by_id));
    } else {
        print!("{}", report.markdown);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    #[test]
    fn default_range_is_monday_to_sunday_of_today_week() {
        // 2026-12-25 is a Friday.
        let today = date(2026, 12, 25);
        assert_eq!(today.weekday(), chrono::Weekday::Fri);
        let (since, until) = week_range(None, None, today).unwrap();
        assert_eq!(since, date(2026, 12, 21));
        assert_eq!(until, date(2026, 12, 27));
        assert_eq!(since.weekday(), chrono::Weekday::Mon);
        assert_eq!(until.weekday(), chrono::Weekday::Sun);
    }

    #[test]
    fn default_range_handles_sunday_and_monday() {
        // Sunday belongs to the week that started the previous Monday.
        let (since, until) = week_range(None, None, date(2026, 12, 27)).unwrap();
        assert_eq!((since, until), (date(2026, 12, 21), date(2026, 12, 27)));

        // Monday starts its own week.
        let (since, until) = week_range(None, None, date(2026, 12, 21)).unwrap();
        assert_eq!((since, until), (date(2026, 12, 21), date(2026, 12, 27)));

        // Crossing a month boundary: 2026-12-01 is a Tuesday.
        let (since, until) = week_range(None, None, date(2026, 12, 1)).unwrap();
        assert_eq!((since, until), (date(2026, 11, 30), date(2026, 12, 6)));
    }

    #[test]
    fn explicit_range_overrides_one_or_both_sides() {
        let today = date(2026, 12, 25);
        assert_eq!(
            week_range(Some("2026-12-01"), Some("2026-12-07"), today).unwrap(),
            (date(2026, 12, 1), date(2026, 12, 7))
        );
        // since only → until defaults to today.
        assert_eq!(
            week_range(Some("2026-12-01"), None, today).unwrap(),
            (date(2026, 12, 1), today)
        );
        // until only → since defaults to until - 6 days.
        assert_eq!(
            week_range(None, Some("2026-12-10"), today).unwrap(),
            (date(2026, 12, 4), date(2026, 12, 10))
        );
    }

    #[test]
    fn explicit_range_rejects_invalid_and_inverted_dates() {
        let today = date(2026, 12, 25);
        let err = week_range(Some("not-a-date"), None, today).unwrap_err();
        assert!(err.to_string().contains("--since"), "{err}");
        let err = week_range(None, Some("2026-13-40"), today).unwrap_err();
        assert!(err.to_string().contains("--until"), "{err}");
        let err = week_range(Some("2026-12-20"), Some("2026-12-10"), today).unwrap_err();
        assert!(
            err.to_string().contains("after") && err.to_string().contains("2026-12-20"),
            "{err}"
        );
    }
}
