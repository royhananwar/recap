> **Historical — Rust implementation (tag `rust-final`).** Kept for design history; current implementation is Blood (`docs/plans/2026-12-31-recap-blood-rewrite.md`).

# Recap — M4 + M6 remainder + quality debt (design)

**Date:** 2026-12-25
**Status:** Approved by the user ("let's do M4 and M6, quality debt as well")

## Goal

Close the remaining planned milestones and known quality gaps:

- **M4**: `recap week`, `recap standup`, `recap export`, timeline polish, evidence expansion via `--raw`/`--json` (already in place, extended to new commands).
- **M6 remainder**: `recap purge --before <date>`, docs/PRD delta sync.
- **Quality debt**: session-level project fallback for ambient OpenCode events (kills the duplicated `Unassigned` section), time ranges for repeated goal titles, single-pass range collection (`reindex`/`timeline`/`week`/`standup` fetch GitLab once per range, not per day).

## Shared pipeline (lead scaffold in `commands/mod.rs`)

- `collect_range(cfg, db, start, end) -> Result<Vec<String>>`: runs every enabled collector **once** for the whole `[start, end)` (Claude, OpenCode, GitLab, Git), seeds projects, runs inference, then `inherit_session_projects`, then returns collector warnings. `collect_window` stays as a one-day alias.
- `summarize_day_from_db(cfg, db, date, summarizer, persist) -> Result<(DailyReport, Vec<SessionInput>, Vec<Event>)>`: sessionizes the day's stored events, summarizes sessions (pre-set project name), persists sessions when `persist`, builds the deterministic day report, calls `compose_report` (LLM recap when the summarizer is the LLM provider; no-op for deterministic), returns everything. Does not collect or write `summaries`.
- `build_day_report` = `collect_range` for the day + `summarize_day_from_db(..., persist=true)` + project filter + `summaries` upsert; disabled provider keeps its timeline-only branch.
- `reindex` uses range collection once and deterministic session summaries (no LLM recap composition during reindex); `timeline` uses range collection once.

## M4

### `recap week [--since D --until D] [--project P] [--json] [--raw]`
- Default range: the Monday–Sunday local week containing today (via `local_day_window`). With `--since/--until`: those inclusive dates (validated with `validate_range` semantics).
- One `collect_range` for the whole week; each day via `summarize_day_from_db` with `DeterministicSummarizer` (`persist = false`; weeks do not mutate session rows), reusing existing day summaries.
- `WeekReport` (new `src/report/weekly.rs`): `range_start`, `range_end`, `timezone`, `themes: Vec<String>`, `projects: Vec<WeekProject { project, sessions, commits, days, outcomes: Vec<ReportBullet> }>`, `recurring_blockers: Vec<RecurringBlocker { text, days }>`, `next_week: Vec<NextItem { text, kind }>`, `markdown`.
  - themes: per project one line — `"{project}: {sessions} sessions, {commits} commits across {days} day(s)"` (projects ordered by activity).
  - outcomes: per project, the unique completed-bullet texts collected across the week's daily reports (cap 6), evidence ids/sessions kept as produced by the daily report builder.
  - recurring_blockers: loose-end `Blocked:` items that appear on ≥2 different days (normalized text), with day counts; section omitted when empty.
  - next_week: latest-day in-progress bullets (`Continue: …`) and open questions (`Follow up: …`), cap 8; when none: `No carry-over items recorded.`
- markdown: `# Recap — Week {start} → {end} ({tz})`, `## Themes`, `## Projects` (`### {project}` + bullets with `[short]`), `## Recurring blockers`, `## Next week`; empty week → `No activity recorded for this week.`
- `--raw`: bullet lines followed by `  - [evt_id] HH:MM kind: title` evidence lines (events loaded from DB for the range); `--json`: the WeekReport serialised (without markdown duplication concerns). `--project`: filters projects/outcomes (unknown project → clear error).

### `recap standup [--json] [--raw]`
- Yesterday + today (local dates), one `collect_range` from yesterday 00:00 to end of today; both days summarized deterministically (`summarize_day_from_db`, `persist=true` so sessions/summaries stay fresh).
- markdown:
  - `# Standup — {today} ({tz})`
  - `## Yesterday — {date}`: one `### {project}` block with completed bullets (`- {text} [{short}]`); if a project has only in-progress/loose-end work, show those instead; no yesterday activity → `No activity recorded.`
  - `## Today — {date}`: same for today.
  - `## Blockers`: every loose-end `Blocked:`/`Open:` item from both days (`- [project] {text} [{short}]`); none → `No blockers recorded.`
- `--json`: `{date, timezone, yesterday: {date, projects: [ProjectReport]}, today: {...}, blockers: [{project, text, session_ids, event_ids}]}`.
- `--raw`: each day rendered like the daily `--raw` (evidence lines under bullets) plus the blockers list with evidence lines.

### `recap export [DATE] [--format markdown] [--output FILE]`
- Default date: today; respects `--since/--until` for a multi-day range (one `collect_range`; per-day deterministic reports joined with `\n---\n`).
- Single day uses the normal day pipeline (LLM recap if enabled, deterministic fallback), same markdown as `recap today`.
- `--format`: only `markdown` supported in this build; anything else → error listing supported formats.
- `--output FILE`: write the markdown (creating parent dirs is not required; error clearly on IO failure), print `wrote {path}` on stderr and nothing else on stdout; without `--output`, markdown goes to stdout.
- `--json` with export is rejected (export writes markdown); `--raw` not applicable.

### Timeline polish (`commands/timeline.rs`, M4)
- Single `collect_range` for the whole range (no per-day collector calls).
- Session lines gain counts: `HH:MM–HH:MM  {project}  {goal}  ({events} events, {commits} commits)  [{short}]`; `--raw` unchanged (events under each session); `--json` adds `event_count`, `commit_count`, `goal` already present.

## M6 remainder

### `recap purge --before <date>`
- Cutoff = local midnight (configured timezone) of `<date>` → UTC RFC 3339. Deletes:
  - `events` with `started_at < cutoff` (cascading: their `session_events` rows),
  - `sessions` that ended before the cutoff or whose events are all gone (plus their `session_events`),
  - `summaries` whose `period_end <= cutoff`.
- `Db::purge_before(cutoff: &str) -> Result<PurgeCounts { events, sessions, summaries, session_events }>` in one transaction; `VACUUM` optional (skip; WAL).
- Output: `Purged {events} event(s), {sessions} session(s), {summaries} summary(ies) before {date} ({tz}).`; `--json` prints the counts object. Invalid date or missing `--before` → clear error, exit 1. Idempotent (second run purges 0).

### Docs sync
- `docs/PRD-DELTA.md`: table of divergences from `PRD-Recap-v0.2` (M3 = GitLab via glab, Chrome deferred, Jira deferred; M4 formats as built; M5 = OpenCode Go recap composition, deterministic-first; M6 = purge/doctor/reindex/export; privacy: what leaves the machine; data retention).
- README: new commands (week/standup/export/purge), timeline format, LLM week/standup note (deterministic), links.

## Quality debt

### Session-level project inheritance (`pipeline/project.rs`)
- `pub fn inherit_session_projects(db: &Db, events: &mut [Event]) -> Result<usize>`: for `opencode` events, group by native `session_id` (payload). Count assigned project_ids among the session's events. If a strict majority (`top * 2 > assigned_total`, or top ≥ 2 and share ≥ 0.6) exists, every **unassigned** event of that native session gets that project_id and confidence `0.6`; DB rows updated like `infer_projects`. Subagent sessions with no assigned events stay unassigned. Returns number of events changed. Called by `collect_range` right after `infer_projects`.
- Effect: in today's data the ambient `Unassigned` section disappears and those bullets fold into `recap`.

### Unassigned rendering (`report/daily.rs`)
- `render_plain` / `render_raw`: when a project section is named `Unassigned`, print its bullets directly under `## Unassigned` (order: completed, in_progress, loose_ends) **without** the `### Completed` / `### In progress` / `### Loose ends` subheadings (no more second `Completed` heading).

### Repeated goal titles (`report/daily.rs`)
- In `build_daily_report`, when one project has ≥2 sessions whose `summary.goal` (after trim/lowercase) is identical, append the local time range to the goal used in that project's bullets: `"{goal} ({HH:MM}–{HH:MM})"` using the report timezone; applies to the goal text inside completed/in-progress bullets. No change when goals are unique.
- Timeline: same disambiguation when a goal repeats.

## Testing

- Unit tests in each new/changed module (weekly/week, standup, export helpers, purge counts + DB purge, inheritance majority/tie/no-majority, Unassigned flat render, duplicate-goal time suffix, summary aggregation, recurring blockers ≥2 days, next-week items).
- CLI integration tests (TestEngineer): `week` default + `--since/--until` + `--json`/`--raw`/`--project`; `standup` with yesterday+today fixtures + blockers; `export` stdout/file/format error/date/range; `purge --before` removes old events and keeps newer, idempotent, `--json`; timeline format with counts and single gitlab fetch for a range (fake glab args log has exactly one `events?` call for a 3-day range); Unassigned folded (ambient events inherit project) — no `## Unassigned` when all sessions are project-owned; duplicate goal time ranges in daily output.
