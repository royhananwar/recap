//! `recap today` / `recap YYYY-MM-DD` rendering.

use crate::commands::{build_day_report, local_day_window, QueryOpts};
use crate::config::Config;
use crate::db::Db;
use crate::models::Event;
use crate::report::daily::{render_plain, render_raw};
use crate::summarize::Summarizer;
use anyhow::Result;
use chrono::NaiveDate;
use std::collections::HashMap;

pub async fn run(
    cfg: &Config,
    db: &mut Db,
    summarizer: &dyn Summarizer,
    date: NaiveDate,
    opts: &QueryOpts,
) -> Result<()> {
    let win = local_day_window(date, cfg)?;
    let (report, events, warnings) = build_day_report(
        cfg,
        db,
        &win,
        summarizer,
        opts.project.as_deref(),
    )
    .await?;

    for warning in &warnings {
        eprintln!("warning: {warning}");
    }

    if opts.json {
        // `--json` wins over `--raw`; the report JSON already carries ids.
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else if opts.raw {
        let events_by_id: HashMap<String, Event> = events
            .into_iter()
            .map(|ev| (ev.id.clone(), ev))
            .collect();
        print!("{}", render_raw(&report, &events_by_id, &win.tz_name));
    } else {
        print!("{}", render_plain(&report));
    }

    Ok(())
}
