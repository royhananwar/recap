> **Historical — Rust implementation (tag `rust-final`).** Kept for design history; current implementation is Blood (`docs/plans/2026-12-31-recap-blood-rewrite.md`).

# Recap M3 (GitLab via `glab`) Implementation Plan

> **For Claude:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement this plan task-by-task.

**Goal:** Add automatic GitLab activity collection through the `glab` CLI, infer projects from GitLab project paths, and surface GitLab activity as evidence-backed report bullets.

**Architecture:** Same pipeline as M1/M2. A new opt-in collector shells out to `glab api` (no tokens in Recap), returns normalized `gitlab_*` events; `collect_window` runs it like the other collectors; inference adds a `project_path` signal; the deterministic summarizer/report appends `GitLab: …` bullets under Completed. Chrome and Jira are out of scope.

**Design:** `docs/plans/2026-12-25-recap-m3-gitlab-design.md`

**Tech Stack:** existing crate only (`std::process::Command` for `glab`; no new dependencies).

---

## Task 0: Docs + scaffold (lead)

- Commit design + plan docs.
- `src/config.rs`: add `GitlabConfig { enabled: bool = false, binary: String = "glab", host: Option<String> }`, field `gitlab` in `CollectorsConfig`, `[collectors.gitlab]` block in `DEFAULT_CONFIG_TOML`, tests.
- `src/collectors/mod.rs`: `pub mod gitlab;`; `src/collectors/gitlab.rs` stub returning empty `CollectOutcome`.
- Keep `cargo test` green; commit scaffold on `main`, then branch worktrees.

## Task A: GitLab collector (parallel agent, `src/collectors/gitlab.rs`)

`pub fn collect(cfg: &Config, req: &CollectRequest) -> Result<CollectOutcome>`; see design §1 for endpoints, pagination, mapping table, payloads, URLs, IDs, caching and error handling. Add `#[cfg(test)] mod tests` with a fake `glab` shell script written to a temp dir (executable, echoes JSON fixtures; optional counter file) and `cfg.collectors.gitlab.binary = <shim path>`; test mapping of every kind, window filter, pagination, project resolution cache + fallback, non-zero exit, missing binary, deterministic ids. Commit on branch.

## Task B: Pipeline + commands + doctor (parallel agent: `src/commands/mod.rs`, `src/commands/doctor.rs` only)

- `collect_window`: after opencode, if `cfg.collectors.gitlab.enabled` → run `collectors::gitlab::collect` via `run_fallible_collector` (same helper as claude/opencode; source name `gitlab`).
- `doctor.rs`: add GitLab section (enabled, binary resolution via `Command::new(binary).arg("--version")`, configured host or "glab default"); no network calls.
- No edits to `src/collectors/**`, `src/pipeline/**`, `src/summarize/**`, `src/report/**`, `tests/**`. Commit on branch.

## Task C: Inference + summarizer + report (parallel agent: `src/pipeline/project.rs`, `src/summarize/deterministic.rs`, `src/report/daily.rs`)

- `project.rs`: `W_GITLAB_PROJECT = 5.0`; `project_path` signal (full slug or last segment slug matches project name/alias slug; awarded once per project; case-insensitive); tests.
- `deterministic.rs`: `pub(crate) fn is_tool_activity(e: &Event) -> bool` (`gitlab_*`, `jira_*`); goal fallback gains first tool-activity title before the generic fallback; outcome fallback for activity-only sessions; tests.
- `daily.rs`: trivial-session rule counts tool activity as meaningful; Completed bullets gain up to 5 activity bullets `GitLab: {title}` / `Jira: {title}` (redacted, word-boundary truncated ≤180, evidence = event id); activity-only sessions skip the generic goal bullet when there are no commits/assistant text; existing "In progress" rules unchanged (`pure_edits` only when no commits, no texts, and no writes? keep existing pure-edit rule); tests for activity-only session, cap, evidence, labels.
- Commit on branch.

## Task D: Merge + integration tests (lead + TestEngineer)

- Merge branches A, B, C into `main`; `cargo test` + `cargo check` clean.
- TestEngineer adds integration tests in `tests/` (`gitlab_activity_appears` with a shim `glab` configured in config; `gitlab_failure_is_isolated`; idempotent rerun) using `TestEnv`.
- Update README: M3 section, `[collectors.gitlab]`, what `glab` is called with, privacy note (only your GitLab events are fetched).

## Task E: Real-data verification + install (lead)

- Append `[collectors.gitlab] enabled = true` to `~/.config/recap/config.toml`.
- `make install`, then `recap reindex --since 2026-12-01`, `recap today`, `recap 2026-12-24`, `recap doctor`, `recap today --raw`, `--json`; confirm `GitLab: …` bullets with `evt_` evidence, `gitlab` collector state, and no regressions in the existing report text.
- Optional CodeReviewer pass on the diff.
