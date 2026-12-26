//! `recap export [DATE] [--format markdown] [--output FILE]`.
//!
//! Single day (default: today) uses the standard day pipeline so the LLM recap
//! applies when enabled; `--since/--until` exports each day deterministically
//! (one `collect_range` for the whole range) joined with `\n---\n`.

use crate::commands::{
    build_day_report, collect_range, local_day_window, summarize_day_from_db, validate_range,
    QueryOpts,
};
use crate::config::Config;
use crate::db::Db;
use crate::summarize::deterministic::DeterministicSummarizer;
use crate::summarize::Summarizer;
use crate::trace::trace;
use crate::util::parse_date;
use anyhow::{bail, Context, Result};
use chrono::NaiveDate;
use std::fs;
use std::path::Path;

/// What `run` will export.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ExportSelection {
    Day(NaiveDate),
    Range(NaiveDate, NaiveDate),
}

/// Only `markdown` is supported in this build.
fn validate_format(format: &str) -> Result<()> {
    let normalized = format.trim().to_ascii_lowercase();
    if normalized != "markdown" {
        bail!("unsupported export format '{format}' (supported: markdown)");
    }
    Ok(())
}

/// Decide between a single day and a multi-day range.
///
/// Order of precedence: positional `date` > `--since/--until` > today.
/// Range defaults follow `validate_range` with a 7-day window: missing `until`
/// → today; missing `since` → until − 6 days.
fn select_export(
    date: Option<&str>,
    since: Option<&str>,
    until: Option<&str>,
    today: NaiveDate,
) -> Result<ExportSelection> {
    if let Some(raw) = date {
        let day = parse_date(raw)
            .ok_or_else(|| anyhow::anyhow!("invalid date '{raw}' (expected YYYY-MM-DD)"))?;
        return Ok(ExportSelection::Day(day));
    }
    if since.is_some() || until.is_some() {
        let (start, end) = validate_range(since, until, 7, today)?;
        return Ok(ExportSelection::Range(start, end));
    }
    Ok(ExportSelection::Day(today))
}

/// Ensure the exported markdown ends with a newline without altering content.
fn ensure_trailing_newline(mut markdown: String) -> String {
    if !markdown.ends_with('\n') {
        markdown.push('\n');
    }
    markdown
}

fn write_markdown(output: Option<&str>, markdown: &str) -> Result<()> {
    match output {
        Some(path) => {
            if let Some(parent) = Path::new(path).parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent).with_context(|| {
                        format!("failed to create directory {}", parent.display())
                    })?;
                }
            }
            fs::write(path, markdown)
                .with_context(|| format!("failed to write {path}"))?;
            trace(
                "export",
                format!("wrote {} byte(s) to {}", markdown.len(), path),
            );
            eprintln!("wrote {path}");
        }
        None => print!("{markdown}"),
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn run(
    cfg: &Config,
    db: &mut Db,
    summarizer: &dyn Summarizer,
    opts: &QueryOpts,
    format: &str,
    date: Option<&str>,
    output: Option<&str>,
    today: NaiveDate,
) -> Result<()> {
    validate_format(format)?;
    if opts.json {
        bail!("`--json` is not supported with export; use `recap today --json` instead");
    }
    let selection = select_export(date, opts.since.as_deref(), opts.until.as_deref(), today)?;
    let target_desc = match &selection {
        ExportSelection::Day(day) => format!("today {day}"),
        ExportSelection::Range(since, until) => format!("range {since}..{until}"),
    };
    trace(
        "export",
        format!(
            "format {format} · {} → {}",
            target_desc,
            output.unwrap_or("stdout")
        ),
    );

    let markdown = match selection {
        ExportSelection::Day(day) => {
            let win = local_day_window(day, cfg)?;
            let (report, _events, warnings) =
                build_day_report(cfg, db, &win, summarizer, None).await?;
            for warning in &warnings {
                eprintln!("warning: {warning}");
            }
            report.markdown
        }
        ExportSelection::Range(since, until) => {
            let start = local_day_window(since, cfg)?.start_utc;
            let after_until = until
                .succ_opt()
                .ok_or_else(|| anyhow::anyhow!("date out of range: {until}"))?;
            let end = local_day_window(after_until, cfg)?.start_utc;
            let warnings = collect_range(cfg, db, start, end).await?;
            for warning in &warnings {
                eprintln!("warning: {warning}");
            }
            let det = DeterministicSummarizer {
                timezone: cfg.resolved_timezone_name(),
            };
            let mut parts: Vec<String> = Vec::new();
            let mut day = since;
            loop {
                let (report, _inputs, _events) =
                    summarize_day_from_db(cfg, db, day, &det, false).await?;
                parts.push(report.markdown);
                if day == until {
                    break;
                }
                day = day
                    .succ_opt()
                    .ok_or_else(|| anyhow::anyhow!("date out of range: {day}"))?;
            }
            parts.join("\n---\n")
        }
    };

    let markdown = ensure_trailing_newline(markdown);
    write_markdown(output, &markdown)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    #[test]
    fn format_validation_accepts_only_markdown() {
        assert!(validate_format("markdown").is_ok());
        assert!(validate_format(" Markdown ").is_ok());
        assert!(validate_format("MARKDOWN").is_ok());
        let err = validate_format("json").unwrap_err();
        assert_eq!(
            err.to_string(),
            "unsupported export format 'json' (supported: markdown)"
        );
        assert!(validate_format("").is_err());
    }

    #[test]
    fn positional_date_wins_over_range_flags() {
        let today = date(2026, 12, 25);
        assert_eq!(
            select_export(
                Some("2026-12-01"),
                Some("2026-12-02"),
                Some("2026-12-03"),
                today
            )
            .unwrap(),
            ExportSelection::Day(date(2026, 12, 1))
        );
    }

    #[test]
    fn range_flags_default_missing_sides() {
        let today = date(2026, 12, 25);
        // since only → until = today.
        assert_eq!(
            select_export(None, Some("2026-12-01"), None, today).unwrap(),
            ExportSelection::Range(date(2026, 12, 1), today)
        );
        // until only → since = until - 6 days.
        assert_eq!(
            select_export(None, None, Some("2026-12-10"), today).unwrap(),
            ExportSelection::Range(date(2026, 12, 4), date(2026, 12, 10))
        );
        // both set.
        assert_eq!(
            select_export(None, Some("2026-12-01"), Some("2026-12-07"), today).unwrap(),
            ExportSelection::Range(date(2026, 12, 1), date(2026, 12, 7))
        );
    }

    #[test]
    fn no_date_flags_defaults_to_today() {
        assert_eq!(
            select_export(None, None, None, date(2026, 12, 25)).unwrap(),
            ExportSelection::Day(date(2026, 12, 25))
        );
    }

    #[test]
    fn invalid_and_inverted_dates_are_rejected() {
        let today = date(2026, 12, 25);
        let err = select_export(Some("bogus"), None, None, today).unwrap_err();
        assert_eq!(err.to_string(), "invalid date 'bogus' (expected YYYY-MM-DD)");

        let err = select_export(None, Some("2026-12-10"), Some("2026-12-01"), today).unwrap_err();
        assert!(err.to_string().contains("after"), "{err}");

        let err = select_export(None, Some("nope"), None, today).unwrap_err();
        assert!(err.to_string().contains("--since"), "{err}");
        let err = select_export(None, None, Some("2026-13-40"), today).unwrap_err();
        assert!(err.to_string().contains("--until"), "{err}");
    }

    #[test]
    fn trailing_newline_is_ensured_without_stripping() {
        assert_eq!(ensure_trailing_newline("abc".to_string()), "abc\n");
        assert_eq!(ensure_trailing_newline("abc\n".to_string()), "abc\n");
        assert_eq!(ensure_trailing_newline("abc\n\n".to_string()), "abc\n\n");
        assert_eq!(ensure_trailing_newline(String::new()), "\n");
    }
}
