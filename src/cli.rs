//! Command-line interface definitions and argument preprocessing.

use clap::{Parser, Subcommand};
use std::ffi::OsString;

#[derive(Parser, Debug)]
#[command(
    name = "recap",
    version,
    about = "Reconstruct your workday from local tool history",
    after_help = "Examples:\n  recap today\n  recap 2026-12-18\n  recap today --raw\n  recap timeline --since 2026-12-01 --until 2026-12-07\n  recap week --project billing-api"
)]
pub struct Cli {
    /// Show supporting events (with IDs)
    #[arg(long, global = true)]
    pub raw: bool,
    /// Limit to one project
    #[arg(long, global = true, value_name = "NAME")]
    pub project: Option<String>,
    /// Force deterministic summaries only (default when no endpoint)
    #[arg(long = "no-llm", global = true)]
    pub no_llm: bool,
    /// Machine-readable output
    #[arg(long, global = true)]
    pub json: bool,
    /// Show what the optional LLM phrasing provider is doing (provider, each request/outcome, timing, fallbacks) on stderr
    #[arg(long, short = 'v', global = true)]
    pub verbose: bool,
    /// Start date (YYYY-MM-DD) for range commands
    #[arg(long, global = true, value_name = "DATE")]
    pub since: Option<String>,
    /// End date (YYYY-MM-DD, inclusive) for range commands
    #[arg(long, global = true, value_name = "DATE")]
    pub until: Option<String>,
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand, Debug)]
pub enum Command {
    /// Summarize today
    Today,
    /// Summarize a specific date (recap YYYY-MM-DD)
    #[command(hide = true)]
    Day { date: String },
    /// Chronological list of sessions (default: today; use --since/--until for ranges)
    Timeline,
    /// List known projects
    Projects,
    /// Manage projects
    Project {
        #[command(subcommand)]
        command: ProjectCommand,
    },
    /// Rebuild events and sessions for a date range (default: last 30 days)
    Reindex,
    /// Check configuration, resolved source paths and database status
    Doctor,
    /// Print the active configuration
    Config,
    /// Manage the optional LLM phrasing provider (OpenCode Go)
    Llm {
        #[command(subcommand)]
        command: LlmCommand,
    },
    /// Delete collected activity older than a date (local midnight, configured timezone)
    Purge {
        /// Delete events, sessions and summaries strictly before this date (YYYY-MM-DD)
        #[arg(long, value_name = "DATE")]
        before: Option<String>,
    },
    /// Weekly report grouped by project and outcome (default: this week, Mon–Sun)
    Week,
    /// Standup summary: yesterday, today and blockers
    Standup,
    /// Export a report as markdown (default: today's report to stdout)
    Export {
        /// Output format (only "markdown" is supported)
        #[arg(long, default_value = "markdown")]
        format: String,
        /// Date to export (YYYY-MM-DD; default: today). With --since/--until exports each day in the range.
        #[arg(value_name = "DATE")]
        date: Option<String>,
        /// Write the markdown to a file instead of stdout
        #[arg(long, short = 'o', value_name = "FILE")]
        output: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
pub enum ProjectCommand {
    /// Add an alias to a project
    Alias { project: String, alias: String },
    /// Rename a project
    Rename { project: String, name: String },
}

#[derive(Subcommand, Debug)]
pub enum LlmCommand {
    /// Store an OpenCode Go API key and enable phrased summaries
    Connect {
        /// Model ID to use (default: deepseek-v4.1-flash). Can also be changed later in config.toml.
        #[arg(long)]
        model: Option<String>,
    },
    /// Show provider, model, key source and OpenCode Go usage limits
    Status,
    /// Remove the stored API key and switch back to deterministic summaries
    Disconnect,
}

const KNOWN_SUBCOMMANDS: &[&str] = &[
    "today",
    "day",
    "timeline",
    "projects",
    "project",
    "reindex",
    "doctor",
    "config",
    "llm",
    "week",
    "standup",
    "export",
    "help",
];

const VALUE_FLAGS: &[&str] = &["--project", "--since", "--until"];

/// Preprocess argv so a bare date (`recap 2026-12-18`, `recap --raw 2026-12-18`)
/// becomes the hidden `day <date>` subcommand.
pub fn preprocess_args<I: IntoIterator<Item = OsString>>(args: I) -> Vec<OsString> {
    let mut out: Vec<OsString> = Vec::new();
    let mut iter = args.into_iter();
    if let Some(prog) = iter.next() {
        out.push(prog);
    }
    let rest: Vec<OsString> = iter.collect();
    let mut i = 0;
    let mut inserted = false;
    while i < rest.len() {
        let arg = &rest[i];
        let s = arg.to_string_lossy();
        if s == "--" {
            out.extend_from_slice(&rest[i..]);
            break;
        }
        if s.starts_with('-') {
            out.push(arg.clone());
            if VALUE_FLAGS.contains(&s.as_ref()) {
                if let Some(v) = rest.get(i + 1) {
                    out.push(v.clone());
                    i += 1;
                }
            }
            i += 1;
            continue;
        }
        if !inserted && !KNOWN_SUBCOMMANDS.contains(&s.as_ref()) && crate::util::parse_date(&s).is_some() {
            out.push(OsString::from("day"));
            out.push(arg.clone());
            inserted = true;
            i += 1;
            continue;
        }
        out.push(arg.clone());
        i += 1;
    }
    out
}

pub fn parse() -> Cli {
    let args = preprocess_args(std::env::args_os());
    Cli::parse_from(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(v: &[&str]) -> Vec<OsString> {
        v.iter().map(OsString::from).collect()
    }

    #[test]
    fn bare_date_is_rewritten_to_day() {
        let out = preprocess_args(os(&["recap", "2026-12-18"]));
        let strs: Vec<String> = out.iter().map(|s| s.to_string_lossy().into_owned()).collect();
        assert_eq!(strs, vec!["recap", "day", "2026-12-18"]);
    }

    #[test]
    fn flags_before_date_are_preserved() {
        let out = preprocess_args(os(&["recap", "--raw", "--project", "billing", "2026-12-18"]));
        let strs: Vec<String> = out.iter().map(|s| s.to_string_lossy().into_owned()).collect();
        assert_eq!(strs, vec!["recap", "--raw", "--project", "billing", "day", "2026-12-18"]);
    }

    #[test]
    fn known_subcommands_are_untouched() {
        for argv in [
            vec!["recap", "today"],
            vec!["recap", "timeline", "--since", "2026-12-01"],
            vec!["recap", "project", "alias", "billing-api", "acme/billing"],
        ] {
            let out = preprocess_args(os(&argv));
            let strs: Vec<String> = out.iter().map(|s| s.to_string_lossy().into_owned()).collect();
            assert_eq!(strs, argv);
        }
    }

    #[test]
    fn clap_parses_rewritten_date() {
        let args = preprocess_args(os(&["recap", "2026-12-18", "--json"]));
        let cli = Cli::try_parse_from(args).unwrap();
        assert!(cli.json);
        match cli.command {
            Some(Command::Day { date }) => assert_eq!(date, "2026-12-18"),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn clap_parses_global_flags_after_subcommand() {
        let args = preprocess_args(os(&[
            "recap", "timeline", "--since", "2026-12-01", "--until", "2026-12-07", "--raw",
        ]));
        let cli = Cli::try_parse_from(args).unwrap();
        assert!(cli.raw);
        assert_eq!(cli.since.as_deref(), Some("2026-12-01"));
        assert_eq!(cli.until.as_deref(), Some("2026-12-07"));
        assert!(matches!(cli.command, Some(Command::Timeline)));
    }
}
