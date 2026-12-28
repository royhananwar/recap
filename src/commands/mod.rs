//! CLI command implementations and shared pipeline helpers.

pub mod config_cmd;
pub mod day;
pub mod doctor;
pub mod export;
pub mod llm;
pub mod projects;
pub mod purge;
pub mod reindex;
pub mod standup;
pub mod timeline;
pub mod week;

use crate::cli::{Cli, Command, ProjectCommand};
use crate::collectors::{self, CollectOutcome, CollectRequest};
use crate::config::{self, Config};
use crate::db::Db;
use crate::models::{DailyReport, Event};
use crate::pipeline::project::{infer_projects, seed_projects};
use crate::pipeline::sessionize::sessionize;
use crate::report::daily::{build_daily_report, render_plain};
use crate::summarize::{build_summarizer_with, ReportInput, SessionInput, Summarizer};
use crate::trace::{trace, trace_timed};
use crate::util::{
    format_rfc3339, local_day_start_utc, local_hhmm, normalize_path, one_line, parse_date,
    parse_tz, short_id, truncate_chars,
};
use anyhow::Result;
use chrono::{DateTime, NaiveDate, Utc};
use chrono_tz::Tz;
use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Global options shared by all command handlers.
#[derive(Debug, Clone, Default)]
pub struct QueryOpts {
    pub raw: bool,
    pub json: bool,
    pub project: Option<String>,
    pub no_llm: bool,
    pub since: Option<String>,
    pub until: Option<String>,
    pub verbose: bool,
}

/// Half-open UTC window `[start_utc, end_utc)` covering one local calendar day.
#[derive(Debug, Clone)]
pub struct DayWindow {
    pub date: NaiveDate,
    pub start_utc: DateTime<Utc>,
    pub end_utc: DateTime<Utc>,
    pub tz_name: String,
    pub tz: Tz,
}

/// Local calendar day of `date` in the configured timezone, expressed in UTC.
pub fn local_day_window(date: NaiveDate, cfg: &Config) -> Result<DayWindow> {
    let tz_name = cfg.resolved_timezone_name();
    let tz = parse_tz(&tz_name).map_err(|e| anyhow::anyhow!(e))?;
    let start_utc = local_day_start_utc(date, tz);
    let next = date
        .succ_opt()
        .ok_or_else(|| anyhow::anyhow!("date out of range: {date}"))?;
    let end_utc = local_day_start_utc(next, tz);
    Ok(DayWindow {
        date,
        start_utc,
        end_utc,
        tz_name,
        tz,
    })
}

/// Resolve `--since`/`--until` into an inclusive date range.
///
/// Defaults: `until = today`; `since = until - (default_days - 1)`.
pub fn validate_range(
    since: Option<&str>,
    until: Option<&str>,
    default_days: i64,
    today: NaiveDate,
) -> Result<(NaiveDate, NaiveDate)> {
    let until_date = match until {
        Some(raw) => parse_date(raw)
            .ok_or_else(|| anyhow::anyhow!("invalid --until date '{raw}' (expected YYYY-MM-DD)"))?,
        None => today,
    };
    let since_date = match since {
        Some(raw) => parse_date(raw)
            .ok_or_else(|| anyhow::anyhow!("invalid --since date '{raw}' (expected YYYY-MM-DD)"))?,
        None => {
            let span = default_days.max(1) - 1;
            until_date
                .checked_sub_signed(chrono::Duration::days(span))
                .ok_or_else(|| anyhow::anyhow!("date range underflow for --until {until_date}"))?
        }
    };
    if since_date > until_date {
        anyhow::bail!("--since {since_date} is after --until {until_date}");
    }
    Ok((since_date, until_date))
}

/// Today's date in the configured timezone.
pub fn today_local(cfg: &Config) -> Result<NaiveDate> {
    let tz = cfg.resolved_timezone()?;
    Ok(Utc::now().with_timezone(&tz).date_naive())
}

type CollectorFn = fn(&Config, &CollectRequest) -> Result<CollectOutcome>;

/// Distinguishes a collector's own `Err` from a panic/join failure of its
/// blocking task so traces and warnings keep their original wording.
enum CollectorError {
    Failed(String),
    TaskFailed(String),
}

/// Run one collector on the blocking pool without awaiting it, so callers can
/// drive several of these concurrently with `tokio::join!`.
async fn run_collector_task(
    cfg: &Config,
    req: &CollectRequest,
    collect: CollectorFn,
) -> (Result<CollectOutcome, CollectorError>, Duration) {
    let cfg = cfg.clone();
    let req = req.clone();
    let started = Instant::now();
    let result = match tokio::task::spawn_blocking(move || collect(&cfg, &req)).await {
        Ok(Ok(outcome)) => Ok(outcome),
        Ok(Err(err)) => Err(CollectorError::Failed(format!("{err:#}"))),
        Err(err) => Err(CollectorError::TaskFailed(err.to_string())),
    };
    (result, started.elapsed())
}

/// Apply one collector result to the DB and warnings. Called sequentially in a
/// fixed source order after the parallel run phase so state writes, warning
/// order and traces stay deterministic.
fn apply_collector_result(
    source: &str,
    result: Result<CollectOutcome, CollectorError>,
    elapsed: Duration,
    db: &mut Db,
    warnings: &mut Vec<String>,
) -> Result<()> {
    match result {
        Ok(outcome) => {
            let event_count = outcome.events.len();
            if !outcome.events.is_empty() {
                db.upsert_events(&outcome.events)?;
                trace("db", format!("upsert {source}: {event_count} event(s)"));
            }
            db.set_collector_state(source, outcome.cursor.as_deref())?;
            trace_timed(
                "collect",
                format!("{source}: {event_count} event(s)"),
                elapsed,
            );
            let warning_count = outcome.warnings.len();
            let first_warning = outcome.warnings.first().cloned();
            warnings.extend(outcome.warnings);
            if let Some(first) = first_warning {
                trace(
                    "collect",
                    format!(
                        "{source}: {warning_count} warning(s) (first: {})",
                        truncate_chars(&one_line(&first), 120)
                    ),
                );
            }
        }
        Err(CollectorError::Failed(err)) => {
            let short = truncate_chars(&one_line(&err), 160);
            trace_timed("collect", format!("{source}: failed: {short}"), elapsed);
            warnings.push(format!("{source}: {err}"));
        }
        Err(CollectorError::TaskFailed(err)) => {
            trace_timed(
                "collect",
                format!("{source}: collector task failed: {err}"),
                elapsed,
            );
            warnings.push(format!("{source}: collector task failed: {err}"));
        }
    }
    Ok(())
}

/// Run every enabled collector ONCE for `[start, end)`, seed projects, infer
/// project assignments (plus session-level inheritance for ambient agent
/// events) and record collector state. Range commands (reindex, timeline,
/// week, standup, export ranges) call this once for the whole range instead of
/// per day, so network collectors such as GitLab are queried a single time.
/// Returns warnings; per-source failures are isolated.
pub async fn collect_range(
    cfg: &Config,
    db: &mut Db,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Result<Vec<String>> {
    let req = CollectRequest { start, end };
    let mut warnings: Vec<String> = Vec::new();
    let start_s = format_rfc3339(start);
    let end_s = format_rfc3339(end);
    trace("range", format!("{start_s} → {end_s}"));
    trace(
        "config",
        format!(
            "provider={} gitlab.enabled={} git.enabled={} claude_code.enabled={} opencode.enabled={}",
            cfg.summarizer.provider,
            cfg.collectors.gitlab.enabled,
            cfg.collectors.git.enabled,
            cfg.collectors.claude_code.enabled,
            cfg.collectors.opencode.enabled
        ),
    );

    // Run phase: independent agent collectors start together on the blocking
    // pool. Each future yields `None` when its collector is disabled.
    let collect_started = Instant::now();
    let claude_code = async {
        if cfg.collectors.claude_code.enabled {
            Some((
                "claude_code",
                run_collector_task(cfg, &req, collectors::claude_code::collect).await,
            ))
        } else {
            None
        }
    };
    let opencode = async {
        if cfg.collectors.opencode.enabled {
            Some((
                "opencode",
                run_collector_task(cfg, &req, collectors::opencode::collect).await,
            ))
        } else {
            None
        }
    };
    let gitlab = async {
        if cfg.collectors.gitlab.enabled {
            Some((
                "gitlab",
                run_collector_task(cfg, &req, collectors::gitlab::collect).await,
            ))
        } else {
            None
        }
    };
    let (claude_res, opencode_res, gitlab_res) = tokio::join!(claude_code, opencode, gitlab);

    // Apply phase: sequential in fixed source order so DB writes, warnings and
    // trace lines stay deterministic regardless of completion order.
    let enabled_agents = [&claude_res, &opencode_res, &gitlab_res]
        .iter()
        .filter(|res| res.is_some())
        .count();
    for entry in [claude_res, opencode_res, gitlab_res].into_iter().flatten() {
        let (source, (result, elapsed)) = entry;
        apply_collector_result(source, result, elapsed, db, &mut warnings)?;
    }
    trace_timed(
        "collect",
        format!("agent collectors ran concurrently ({enabled_agents} enabled)"),
        collect_started.elapsed(),
    );

    // Git candidates: repos touched by this window's agent activity plus repos
    // under `scan_roots` (the latter may contribute commits, but only get a
    // dirty-tree snapshot when touched or when they have commits in the window).
    let window_events = db.events_between(&start_s, &end_s)?;
    trace(
        "db",
        format!("loaded {} event(s) from the window", window_events.len()),
    );
    let seed_started = Instant::now();
    let projects = seed_projects(db, &window_events, cfg)?;
    trace_timed(
        "infer",
        format!(
            "seed_projects: {} candidate event(s) → {} project(s) known",
            window_events.len(),
            projects.len()
        ),
        seed_started.elapsed(),
    );
    let touched = collectors::git::touched_repo_roots(&window_events);
    let touched_set: BTreeSet<PathBuf> = touched.iter().cloned().collect();

    let mut roots: BTreeSet<PathBuf> = touched_set.iter().cloned().collect();
    for root in collectors::git::discover_repos(&cfg.git_scan_roots()) {
        roots.insert(normalize_path(&root));
    }
    let roots: Vec<PathBuf> = roots
        .into_iter()
        .filter(|root| root.join(".git").exists())
        .collect();
    trace(
        "git",
        format!(
            "{} candidate repo(s) ({} touched by this window's events)",
            roots.len(),
            touched.len()
        ),
    );

    if cfg.collectors.git.enabled && !roots.is_empty() {
        let cfg2 = cfg.clone();
        let req2 = req.clone();
        let touched2 = touched.clone();
        let n_repos = roots.len();
        let git_started = Instant::now();
        let outcome = match tokio::task::spawn_blocking(move || {
            collectors::git::collect(&cfg2, &req2, &roots, &touched2)
        })
        .await
        {
            Ok(outcome) => outcome,
            Err(err) => {
                warnings.push(format!("git: collector task failed: {err}"));
                CollectOutcome::default()
            }
        };
        if !outcome.events.is_empty() {
            let n = outcome.events.len();
            db.upsert_events(&outcome.events)?;
            trace(
                "db",
                format!(
                    "upsert git: {} event(s) (total window events: {})",
                    n,
                    db.count_events_between(&start_s, &end_s).unwrap_or(0)
                ),
            );
        }
        db.set_collector_state("git", outcome.cursor.as_deref())?;
        trace_timed(
            "collect",
            format!(
                "git: {} event(s) across {} repo(s)",
                outcome.events.len(),
                n_repos
            ),
            git_started.elapsed(),
        );
        warnings.extend(outcome.warnings);
    }

    // `infer_projects` persists assignments to the DB itself; reload later to see them.
    let mut events = db.events_between(&start_s, &end_s)?;
    let infer_started = Instant::now();
    let results = infer_projects(db, &mut events)?;
    let assigned = results.iter().filter(|(_, pid, _)| pid.is_some()).count();
    let unassigned = results.len().saturating_sub(assigned);
    trace_timed(
        "infer",
        format!(
            "inference: {} event(s) → {} assigned, {} unassigned",
            events.len(),
            assigned,
            unassigned
        ),
        infer_started.elapsed(),
    );
    // Ambient events (e.g. prose replies from an OpenCode session launched in
    // ~/projects that otherwise edits a repo) inherit the project most of
    // their native session belongs to.
    let inherit_started = Instant::now();
    let inherited = crate::pipeline::project::inherit_session_projects(db, &mut events)?;
    trace_timed(
        "infer",
        format!(
            "session inheritance: {inherited} ambient event(s) assigned to their session's project"
        ),
        inherit_started.elapsed(),
    );

    trace("collect", format!("done: {} warning(s)", warnings.len()));
    Ok(warnings)
}

/// One-day alias of [`collect_range`] (kept for the day pipeline and old callers).
#[allow(dead_code)]
pub async fn collect_window(
    cfg: &Config,
    db: &mut Db,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
) -> Result<Vec<String>> {
    collect_range(cfg, db, start, end).await
}

/// Sessionize and summarize one local day from events already stored in the
/// DB (no collection). `summarizer` drives session summaries and the optional
/// LLM recap composition (`compose_report` is a no-op for deterministic
/// providers). With `persist`, the day's session rows are replaced in the DB.
/// `summaries` rows are left to the caller (canonical `daily_{date}` upsert).
///
/// Returns `(report, session inputs, day events)`.
pub async fn summarize_day_from_db(
    cfg: &Config,
    db: &mut Db,
    date: NaiveDate,
    summarizer: &dyn Summarizer,
    persist: bool,
) -> Result<(DailyReport, Vec<SessionInput>, Vec<Event>)> {
    let win = local_day_window(date, cfg)?;
    let start_s = format_rfc3339(win.start_utc);
    let end_s = format_rfc3339(win.end_utc);
    let events = db.events_between(&start_s, &end_s)?;
    trace(
        "db",
        format!(
            "day {date}: loaded {} event(s) from {} → {}",
            events.len(),
            start_s,
            end_s
        ),
    );

    let project_names: HashMap<String, String> = db
        .list_projects()?
        .into_iter()
        .map(|p| (p.id, p.name))
        .collect();
    let by_id: HashMap<String, Event> = events
        .iter()
        .map(|ev| (ev.id.clone(), ev.clone()))
        .collect();

    let mut sessions = sessionize(&events, cfg.general.session_gap_minutes);
    trace(
        "sessionize",
        format!(
            "{} session(s) from {} event(s) (gap {} min)",
            sessions.len(),
            events.len(),
            cfg.general.session_gap_minutes
        ),
    );
    let tz = parse_tz(&win.tz_name).unwrap_or(Tz::UTC);
    let mut inputs: Vec<SessionInput> = Vec::with_capacity(sessions.len());
    for session in &mut sessions {
        let session_events: Vec<Event> = session
            .event_ids
            .iter()
            .filter_map(|id| by_id.get(id).cloned())
            .collect();
        let project_name = session
            .project_id
            .as_ref()
            .and_then(|id| project_names.get(id))
            .cloned();
        // Hand the resolved project name to the summarizer before summarizing.
        let mut session_for_input = session.clone();
        if let Some(name) = &project_name {
            session_for_input.summary = Some(crate::models::SessionSummary {
                project: name.clone(),
                ..Default::default()
            });
        }
        let mut summary = summarizer
            .summarize_session(SessionInput {
                session: session_for_input,
                events: session_events.clone(),
            })
            .await?;
        if let Some(name) = project_name {
            summary.project = name;
        } else if summary.project.trim().is_empty() {
            summary.project = "Unassigned".to_string();
        }
        session.summary = Some(summary);
        if let Some(summary) = &session.summary {
            trace(
                "sessionize",
                format!(
                    "session {} [{}] {} event(s) {}–{}",
                    short_id(&session.id),
                    summary.project,
                    session.event_ids.len(),
                    local_hhmm(&session.started_at, tz),
                    local_hhmm(&session.ended_at, tz)
                ),
            );
        }
        inputs.push(SessionInput {
            session: session.clone(),
            events: session_events,
        });
    }

    let provider_label = {
        let lowered = cfg.summarizer.provider.trim().to_ascii_lowercase();
        if lowered.is_empty() {
            "deterministic".to_string()
        } else {
            lowered
        }
    };
    trace(
        "summarize",
        format!(
            "{} session summaries ({} provider)",
            sessions.len(),
            provider_label
        ),
    );

    if persist {
        db.replace_sessions_for_range(&start_s, &end_s, &sessions)?;
        let links: usize = sessions.iter().map(|s| s.event_ids.len()).sum();
        trace(
            "db",
            format!(
                "replace sessions for range: {} session(s), {} event link(s)",
                sessions.len(),
                links
            ),
        );
    }

    let date_str = date.format("%Y-%m-%d").to_string();
    let mut report = build_daily_report(&date_str, &win.tz_name, &inputs);
    let bullets: usize = report
        .projects
        .iter()
        .map(|p| p.completed.len() + p.in_progress.len() + p.loose_ends.len())
        .sum();
    trace(
        "report",
        format!(
            "daily {date_str}: {} project(s), {} bullet(s)",
            report.projects.len(),
            bullets
        ),
    );
    // M5: the LLM collates ALL session facts for the day and writes the
    // human-language recap in one call (evidence refs preserved). Deterministic
    // providers are a no-op here; any failure keeps the deterministic report.
    let _ = summarizer.compose_report(&mut report, &inputs).await;
    Ok((report, inputs, events))
}

/// Collect, sessionize, summarize and persist one day, then build its report.
///
/// Returns `(report, window_events, warnings)`. When `project_filter` is set,
/// only that project's section remains in the returned report and its markdown.
pub async fn build_day_report(
    cfg: &Config,
    db: &mut Db,
    win: &DayWindow,
    summarizer: &dyn Summarizer,
    project_filter: Option<&str>,
) -> Result<(DailyReport, Vec<Event>, Vec<String>)> {
    let warnings = collect_range(cfg, db, win.start_utc, win.end_utc).await?;
    let date_str = win.date.format("%Y-%m-%d").to_string();
    trace(
        "report",
        format!(
            "day {date_str} report: {} warning(s) from collection",
            warnings.len()
        ),
    );

    let start_s = format_rfc3339(win.start_utc);
    let end_s = format_rfc3339(win.end_utc);
    let is_disabled = cfg.summarizer.provider.eq_ignore_ascii_case("disabled");
    let model_label = if is_disabled {
        "disabled"
    } else {
        match cfg.summarizer.provider.trim().to_ascii_lowercase().as_str() {
            "opencode-go" => "opencode-go",
            "local" | "openai-compatible" => "local",
            _ => "deterministic",
        }
    };

    let (mut report, events) = if is_disabled {
        // Disabled mode only generates a timeline, phrased by the summarizer.
        let events = db.events_between(&start_s, &end_s)?;
        let sessions = sessionize(&events, cfg.general.session_gap_minutes);
        let by_id: HashMap<String, Event> = events
            .iter()
            .map(|ev| (ev.id.clone(), ev.clone()))
            .collect();
        let inputs: Vec<SessionInput> = sessions
            .into_iter()
            .map(|session| {
                let session_events: Vec<Event> = session
                    .event_ids
                    .iter()
                    .filter_map(|id| by_id.get(id).cloned())
                    .collect();
                SessionInput {
                    session,
                    events: session_events,
                }
            })
            .collect();
        let projects = db.list_projects()?;
        let markdown = summarizer
            .summarize_report(ReportInput {
                date: date_str.clone(),
                timezone: win.tz_name.clone(),
                period_start: start_s.clone(),
                period_end: end_s.clone(),
                projects,
                sessions: inputs,
            })
            .await?;
        (
            DailyReport {
                date: date_str.clone(),
                timezone: win.tz_name.clone(),
                generated_at: crate::util::now_rfc3339(),
                projects: Vec::new(),
                markdown,
            },
            events,
        )
    } else {
        let (report, _inputs, events) =
            summarize_day_from_db(cfg, db, win.date, summarizer, true).await?;
        (report, events)
    };

    if let Some(filter) = project_filter {
        let project = db.find_project(filter)?.ok_or_else(|| {
            anyhow::anyhow!("project '{filter}' not found (try `recap projects`)")
        })?;
        report
            .projects
            .retain(|p| p.project.eq_ignore_ascii_case(&project.name));
        report.markdown = render_plain(&report);
        trace(
            "report",
            format!("filtered to project '{}'", project.name),
        );
    }

    // Only the full, unfiltered report is persisted under `daily_{date}` so a
    // `--project` view never clobbers the canonical summary.
    if project_filter.is_none() {
        db.upsert_summary(
            &format!("daily_{date_str}"),
            "daily",
            &start_s,
            &end_s,
            &report.markdown,
            Some(model_label),
        )?;
        trace("db", format!("saved summary daily_{date_str}"));
    }

    Ok((report, events, warnings))
}

/// Dispatch a parsed CLI invocation.
pub async fn run(cli: Cli) -> Result<()> {
    // `--verbose`: trace pipeline interactions (collectors, glab/git calls, DB,
    // inference, LLM usage) to stderr; stdout stays the clean report.
    crate::trace::set_verbose(cli.verbose);
    let (cfg, cfg_path, cfg_created) = config::load()?;
    trace(
        "config",
        format!(
            "loaded {} ({})",
            cfg_path.display(),
            if cfg_created {
                "created default"
            } else {
                "existing"
            }
        ),
    );
    let opts = QueryOpts {
        raw: cli.raw,
        json: cli.json,
        project: cli.project.clone(),
        no_llm: cli.no_llm,
        since: cli.since.clone(),
        until: cli.until.clone(),
        verbose: cli.verbose,
    };
    // `--no-llm` is accepted and effectively always on: this build only ships
    // the deterministic summarizer, so the flag never errors.
    let _ = opts.no_llm;

    match cli.command {
        Some(Command::Config) => config_cmd::run(&cfg, &cfg_path),
        Some(Command::Purge { before }) => {
            let db = Db::open(&config::db_path())?;
            purge::run(&cfg, &db, before.as_deref(), opts.json)
        }
        Some(Command::Doctor) => {
            let db = Db::open(&config::db_path())?;
            doctor::run(&cfg, &cfg_path, cfg_created, &db)
        }
        Some(Command::Llm { command }) => {
            let cfg_path = config::config_path();
            match command {
                crate::cli::LlmCommand::Connect { model } => {
                    llm::connect(&cfg, &cfg_path, model).await
                }
                crate::cli::LlmCommand::Status => llm::status(&cfg).await,
                crate::cli::LlmCommand::Disconnect => llm::disconnect(&cfg_path),
            }
        }
        Some(Command::Projects) => {
            let db = Db::open(&config::db_path())?;
            projects::list_projects(&db, opts.json)
        }
        Some(Command::Project { command }) => {
            let db = Db::open(&config::db_path())?;
            match command {
                ProjectCommand::Alias { project, alias } => {
                    projects::alias(&db, &cfg, &project, &alias)
                }
                ProjectCommand::Rename { project, name } => projects::rename(&db, &project, &name),
            }
        }
        other => {
            let mut db = Db::open(&config::db_path())?;
            let summarizer = build_summarizer_with(&cfg, opts.no_llm, cli.verbose);
            // With --verbose, say why no LLM activity lines will follow when the
            // selected provider never calls a model (or `--no-llm` skipped it).
            if cli.verbose
                && matches!(
                    &other,
                    None | Some(Command::Today)
                        | Some(Command::Day { .. })
                        | Some(Command::Reindex)
                        | Some(Command::Week)
                        | Some(Command::Standup)
                )
            {
                if opts.no_llm {
                    eprintln!("llm: skipped (--no-llm; using deterministic summaries)");
                } else {
                    match cfg.summarizer.provider.trim().to_ascii_lowercase().as_str() {
                        "deterministic" => eprintln!(
                            "llm: provider deterministic (no LLM calls; run `recap llm connect` to enable phrasing)"
                        ),
                        "disabled" => eprintln!("llm: provider disabled (timeline only)"),
                        _ => {}
                    }
                }
            }
            match other {
                None | Some(Command::Today) => {
                    let today = today_local(&cfg)?;
                    day::run(&cfg, &mut db, summarizer.as_ref(), today, &opts).await
                }
                Some(Command::Day { date }) => {
                    let parsed = parse_date(&date).ok_or_else(|| {
                        anyhow::anyhow!("invalid date '{date}' (expected YYYY-MM-DD)")
                    })?;
                    day::run(&cfg, &mut db, summarizer.as_ref(), parsed, &opts).await
                }
                Some(Command::Timeline) => {
                    let today = today_local(&cfg)?;
                    timeline::run(&cfg, &mut db, &opts, today).await
                }
                Some(Command::Reindex) => {
                    let today = today_local(&cfg)?;
                    reindex::run(&cfg, &mut db, summarizer.as_ref(), &opts, today).await
                }
                Some(Command::Week) => {
                    let today = today_local(&cfg)?;
                    week::run(&cfg, &mut db, &opts, today).await
                }
                Some(Command::Standup) => {
                    let today = today_local(&cfg)?;
                    standup::run(&cfg, &mut db, &opts, today).await
                }
                Some(Command::Export {
                    format,
                    date,
                    output,
                }) => {
                    let today = today_local(&cfg)?;
                    export::run(
                        &cfg,
                        &mut db,
                        summarizer.as_ref(),
                        &opts,
                        &format,
                        date.as_deref(),
                        output.as_deref(),
                        today,
                    )
                    .await
                }
                Some(Command::Config)
                | Some(Command::Doctor)
                | Some(Command::Projects)
                | Some(Command::Project { .. })
                | Some(Command::Llm { .. })
                | Some(Command::Purge { .. }) => unreachable!("handled above"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn date(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    #[test]
    fn validate_range_defaults_to_last_n_days() {
        let today = date(2026, 12, 25);
        let (since, until) = validate_range(None, None, 30, today).unwrap();
        assert_eq!(until, today);
        assert_eq!(since, date(2026, 11, 26));

        let (since, until) = validate_range(None, None, 1, today).unwrap();
        assert_eq!((since, until), (today, today));
    }

    #[test]
    fn validate_range_overrides_one_side() {
        let today = date(2026, 12, 25);
        let (since, until) = validate_range(Some("2026-12-01"), None, 30, today).unwrap();
        assert_eq!((since, until), (date(2026, 12, 1), today));

        let (since, until) = validate_range(None, Some("2026-12-10"), 30, today).unwrap();
        assert_eq!((since, until), (date(2026, 11, 11), date(2026, 12, 10)));
    }

    #[test]
    fn validate_range_rejects_inverted_and_invalid() {
        let today = date(2026, 12, 25);
        let err = validate_range(Some("2026-12-20"), Some("2026-12-10"), 30, today).unwrap_err();
        assert!(err.to_string().contains("after"),
            "unexpected message: {err}");

        let err = validate_range(Some("not-a-date"), None, 30, today).unwrap_err();
        assert!(err.to_string().contains("--since"), "unexpected message: {err}");
        let err = validate_range(None, Some("2026-13-40"), 30, today).unwrap_err();
        assert!(err.to_string().contains("--until"), "unexpected message: {err}");
    }

    #[test]
    fn local_day_window_uses_configured_timezone() {
        let mut cfg = Config::default();
        cfg.general.timezone = Some("Asia/Jakarta".to_string());
        let win = local_day_window(date(2026, 12, 25), &cfg).unwrap();
        assert_eq!(win.tz_name, "Asia/Jakarta");
        assert_eq!(format_rfc3339(win.start_utc), "2026-12-24T17:00:00Z");
        assert_eq!(format_rfc3339(win.end_utc), "2026-12-25T17:00:00Z");
        assert_eq!(win.tz, parse_tz("Asia/Jakarta").unwrap());
        assert_eq!(win.date, date(2026, 12, 25));
    }
}
