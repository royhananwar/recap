//! `recap reindex [--since D] [--until D]`.

use crate::commands::{build_day_report, local_day_window, validate_range, QueryOpts};
use crate::config::Config;
use crate::db::Db;
use crate::summarize::Summarizer;
use crate::util::format_rfc3339;
use anyhow::Result;
use chrono::NaiveDate;
use std::collections::BTreeMap;

pub async fn run(
    cfg: &Config,
    db: &mut Db,
    summarizer: &dyn Summarizer,
    opts: &QueryOpts,
    today: NaiveDate,
) -> Result<()> {
    let (since, until) = validate_range(
        opts.since.as_deref(),
        opts.until.as_deref(),
        30,
        today,
    )?;

    let mut days: i64 = 0;
    let mut total_events: usize = 0;
    let mut total_sessions: usize = 0;
    let mut per_source: BTreeMap<String, usize> = BTreeMap::new();

    let mut date = since;
    loop {
        let win = local_day_window(date, cfg)?;
        // `build_day_report` collects, sessionizes, re-summarizes, replaces the
        // day's sessions and stores the daily summary — all idempotently.
        let (_report, events, warnings) =
            build_day_report(cfg, db, &win, summarizer, None).await?;
        for warning in &warnings {
            eprintln!("warning: {warning}");
        }

        let start_s = format_rfc3339(win.start_utc);
        let end_s = format_rfc3339(win.end_utc);
        let session_count = db.sessions_between(&start_s, &end_s)?.len();

        days += 1;
        total_events += events.len();
        total_sessions += session_count;
        for ev in &events {
            *per_source.entry(ev.source.clone()).or_insert(0) += 1;
        }

        if date == until {
            break;
        }
        date = date
            .succ_opt()
            .ok_or_else(|| anyhow::anyhow!("date out of range: {date}"))?;
    }

    println!(
        "Reindexed {days} day(s) from {since} to {until}: {total_events} events, {total_sessions} sessions"
    );
    for (source, count) in per_source {
        println!("  {source}: {count}");
    }

    Ok(())
}
