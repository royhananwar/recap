//! `recap reindex [--since D] [--until D]`.
//!
//! Collects the whole range in ONE pass (so network collectors such as GitLab
//! are queried once, not per day), then deterministically re-sessionizes and
//! re-summarizes each day from the stored events. No LLM recap composition runs
//! during reindex — it is a local, idempotent rebuild.

use crate::commands::{
    collect_range, local_day_window, summarize_day_from_db, validate_range, QueryOpts,
};
use crate::config::Config;
use crate::db::Db;
use crate::summarize::deterministic::DeterministicSummarizer;
use crate::summarize::Summarizer;
use crate::trace::trace;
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
    // Reindex never calls the LLM: session summaries are deterministic and
    // `compose_report` (the LLM path) is a no-op for the deterministic provider.
    let _ = summarizer;

    let (since, until) = validate_range(
        opts.since.as_deref(),
        opts.until.as_deref(),
        30,
        today,
    )?;
    let day_count = (until - since).num_days() + 1;
    trace(
        "reindex",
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

    let det = DeterministicSummarizer {
        timezone: cfg.resolved_timezone_name(),
    };

    let mut days: i64 = 0;
    let mut total_events: usize = 0;
    let mut total_sessions: usize = 0;
    let mut per_source: BTreeMap<String, usize> = BTreeMap::new();

    let mut date = since;
    loop {
        let win = local_day_window(date, cfg)?;
        // Sessionizes the stored events, summarizes deterministically, replaces
        // the day's session rows (`persist = true`) and builds the day report.
        let (report, inputs, day_events) =
            summarize_day_from_db(cfg, db, date, &det, true).await?;

        let start_s = format_rfc3339(win.start_utc);
        let end_s = format_rfc3339(win.end_utc);
        let date_str = date.format("%Y-%m-%d").to_string();
        // Same canonical daily summary row `build_day_report` writes.
        db.upsert_summary(
            &format!("daily_{date_str}"),
            "daily",
            &start_s,
            &end_s,
            &report.markdown,
            Some("deterministic"),
        )?;

        days += 1;
        total_events += day_events.len();
        total_sessions += inputs.len();
        for ev in &day_events {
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
