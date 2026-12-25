//! `recap purge --before <date>` — delete old activity (M6).
//!
//! The explicit `--before` date is the confirmation: nothing is interactive,
//! and a second run over the same cutoff purges zero rows.

use crate::config::Config;
use crate::db::Db;
use crate::util::{format_rfc3339, local_day_start_utc, parse_date};
use anyhow::{bail, Result};

pub fn run(cfg: &Config, db: &Db, before: Option<&str>, json: bool) -> Result<()> {
    let Some(raw) = before else {
        bail!("missing --before <date> (e.g. `recap purge --before 2026-11-01`)");
    };
    let date = parse_date(raw).ok_or_else(|| {
        anyhow::anyhow!("invalid --before date '{raw}' (expected YYYY-MM-DD)")
    })?;

    // Cutoff is local midnight of `date` in the configured timezone, as UTC.
    let tz = cfg.resolved_timezone()?;
    let tz_name = cfg.resolved_timezone_name();
    let cutoff = format_rfc3339(local_day_start_utc(date, tz));

    let counts = db.purge_before(&cutoff)?;

    if json {
        println!("{}", serde_json::to_string_pretty(&counts)?);
    } else {
        println!(
            "Purged {} event(s), {} session(s), {} summary(ies) before {} ({}).",
            counts.events, counts.sessions, counts.summaries, date, tz_name
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_before_is_a_clear_error() {
        let cfg = Config::default();
        let db = Db::open_in_memory().unwrap();
        let err = run(&cfg, &db, None, false).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("missing --before"), "unexpected message: {msg}");
        assert!(msg.contains("recap purge --before"), "unexpected message: {msg}");
    }

    #[test]
    fn invalid_before_date_is_a_clear_error() {
        let cfg = Config::default();
        let db = Db::open_in_memory().unwrap();
        let err = run(&cfg, &db, Some("2026-13-40"), false).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("invalid --before date"), "unexpected message: {msg}");
        assert!(msg.contains("YYYY-MM-DD"), "unexpected message: {msg}");
    }

    #[test]
    fn purge_with_no_matching_rows_succeeds() {
        let cfg = Config::default();
        let db = Db::open_in_memory().unwrap();
        run(&cfg, &db, Some("2026-11-01"), false).unwrap();
        // Idempotent second run also succeeds.
        run(&cfg, &db, Some("2026-11-01"), true).unwrap();
    }
}
