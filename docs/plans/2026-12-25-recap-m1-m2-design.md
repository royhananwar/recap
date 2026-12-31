> **Historical — Rust implementation (tag `rust-final`).** Kept for design history; current implementation is Blood (`docs/plans/2026-12-31-recap-blood-rewrite.md`).

# Recap — M1 + M2 Design (Claude Code, OpenCode, Git, project inference)

**Date:** 2026-12-25
**Status:** Approved by the user
**PRD:** `PRD-Recap-v0.2.md` (v0.2) — this build covers milestones M1 and M2 only.

## Scope

- **M1:** CLI skeleton, configuration loading, SQLite schema + forward-only migrations, Claude Code collector, normalized event storage, deterministic daily bullets with evidence IDs.
- **M2:** OpenCode collector (legacy + v2 schema), Git collector, project seeding + inference, `recap project alias|rename`, improved deterministic summaries.
- **Out of scope (stubbed or deferred):** Chrome collector and Chrome-aware sessionization (M3), `week` / `standup` / `export` (M4/M6), local LLM provider (M5). `recap week`, `recap standup`, `recap export` print a clear "planned for later milestone" message and exit non-zero.

## Key decisions

1. **PRD-faithful modular crate** at `~/projects/recap` following the PRD §9 module layout. `tokio` + `async-trait` from day one so the `Summarizer` trait matches the PRD; collectors are synchronous functions invoked via `spawn_blocking`. Collectors never touch the database; they return `Vec<Event>` and the command pipeline applies them.
2. **Git via shelling out** to the `git` binary (`std::process::Command`), not `git2`.
3. **Windowed, on-demand collection.** Each command computes a UTC window, runs enabled collectors for that window, upserts events idempotently (deterministic IDs), then runs seed → infer → sessionize → summarize for that window. `recap reindex` is the same pipeline over a wider range (default 30 days). No global crawl on every run.
4. **Config** at `~/.config/recap/config.toml` (created with documented defaults on first run, 0600). Env overrides for testability: `RECAP_CONFIG_DIR`, `RECAP_DATA_DIR`. `timezone` unset → system local timezone.
5. **DB** at `~/.local/share/recap/recap.db`, dir 0700 / file 0600, WAL, `PRAGMA user_version` migrations, PRD §8.2 schema + indexes.
6. **Work filter & Chrome:** Chrome config section is parsed and preserved but the collector is not implemented in this build.

## Data model

Events are atomic actions with kind:

| kind | sources | payload highlights |
|---|---|---|
| `prompt` | claude_code, opencode | `text`, `session_id`, `cwd`, `git_branch` |
| `file_read` | claude_code, opencode | `file_path`, `session_id`, `cwd`, `git_branch` |
| `file_write` | claude_code, opencode | `file_path`, `session_id`, `cwd`, `git_branch` |
| `command` | claude_code, opencode | `command`, `session_id`, `cwd`, `git_branch` |
| `tool_call` | claude_code, opencode | `tool`, `summary`, `session_id`, `cwd` |
| `tool_error` | claude_code, opencode | `tool`, `error`, `session_id`, `cwd` |
| `assistant_text` | claude_code, opencode | `text` (excerpt only) |
| `git_commit` | git | `hash`, `short_hash`, `message`, `body`, `branch`, `files`, `repo_root`, `remote_url`, `author` |
| `git_status` | git | `files`, `repo_root` |

Event IDs: `evt_` + first 16 hex chars of `sha256("{source}|{native_key}")`. `session_id` in payload is the source-native agent session ID (used to group prompts with their outcomes). Timestamps are RFC 3339 UTC strings. `assistant_text` and prompt titles are redacted (API keys, tokens, passwords, bearer headers, URL credentials) and truncated.

## Collectors

- **Claude Code:** root `CLAUDE_CONFIG_DIR` (then `<dir>/projects`) or config `path`, default `~/.claude/projects`. Recursively walk `*.jsonl`, including `<session>/subagents/*.jsonl`. Ignore `system`, `progress`, `file-history-snapshot`, `queue-operation`, `last-prompt`, `thinking` blocks, and `isMeta` user messages. `user` string content → `prompt`; list content text → `prompt`; `tool_result` with `is_error` → `tool_error`. `assistant` `tool_use`: `Read` → `file_read`; `Write`/`Edit`/`MultiEdit`/`NotebookEdit` → `file_write`; `Bash` → `command`; anything else → `tool_call`. Assistant `text` → `assistant_text` (redacted, ≤ 280 chars stored). `cwd` and `gitBranch` are carried into payload for project inference.
- **OpenCode:** resolve DB via `$OPENCODE_DB`, `$XDG_DATA_HOME/opencode/opencode.db`, `~/.local/share/opencode/opencode.db`, macOS Application Support variants, or config `path` (if set and exists). Open read-only; if that fails (locked), copy `opencode.db` + `-wal` + `-shm` into a `tempfile::TempDir` and open the copy. Support both schemas:
  - v2: `session_v2` + `session_message` (`type` user/assistant, `data.text`, `data.content[]`) + `session_part` (`type='tool'`, `data.name`, `data.state.status|input|error`).
  - legacy: `session` + `message` (`data.role`) + `part` (`data.type` text/tool, `data.tool`, `data.state`).
  - Prefer v2 for a session id present in both. Tool name mapping: `read` → `file_read` (`state.input.filePath` or `.path`), `write`/`edit`/`apply_patch` → `file_write`, `bash`/`shell` → `command` (`state.input.command`), others → `tool_call`; `state.status == "error"` → `tool_error` instead.
- **Git:** candidate roots = git roots of seeded projects ∪ repos found under `scan_roots` (walkdir, depth-limited, skip hidden dirs, stop descending at a repo root). For each root: `git -C root log --since=<start> --until=<end> --format=... --name-only` → `git_commit` events (timestamp = author date `%aI`), branch from `%D`, remote from `git remote get-url origin`, files from `--name-only`. If `git status --porcelain` is non-empty, emit one `git_status` event with `started_at` = window end (stable per window, so per-day snapshot id is stable).

Collector failures are isolated: the pipeline records a warning, logs it, and continues.

## Project seeding and inference

- **Seeding:** gather candidate paths from event payloads (`cwd`, `directory`, `file_path`, `repo_root`) and `scan_roots`. First pass: nearest ancestor containing `.git` → project (name = basename of root, alias = basename, id = `proj_` + sha256(root)[..12]). Second pass: non-git working directories that are not an ancestor of any seeded root and not `$HOME` or `/` → project rooted at that directory. Existing projects matched by root path keep their user-set name and aliases.
- **Scoring** (PRD weights): source project folder/cwd 5, git repo root 5, git remote URL 4, edited file path 4, branch name 3, page title 3, search query 2, doc domain 1. Path signals match by longest project-root prefix (or `git_commit.repo_root` / `remote_url` equality).
- **Confidence** = `top / (top + runner_up)` (1.0 when there is no competing project). Assign when `confidence >= 0.6`, else `project_id = NULL`.

## Sessionization (M1 baseline)

Events sorted by `started_at`, grouped by project (unassigned events form an `Unassigned` group). Within a group a new session starts when the gap between the previous event's end (`ended_at` or `started_at`) and the next event's `started_at` exceeds `session_gap_minutes` (default 25). Sessions for the queried window are replaced atomically. Chrome merge rules arrive in M3.

## Summarization (deterministic only)

`Summarizer` trait per PRD §8.6 with two impls: `DeterministicSummarizer` and a `DisabledSummarizer` (timeline-only mode, selected by `[summarizer] provider = "disabled"`). `--no-llm` is accepted; deterministic is always the effective provider in this build.

Session summary: `goal` = first prompt (or commit subject / "Edit <file>"), `outcome` = commit subjects or last assistant text or "Modified N files", `project` = project name, `files_touched` = unique write/read paths, `commands_run` = unique commands, `open_questions` = prompts containing `?`, `blockers` = tool errors, `confidence` = assigned-event fraction.

Daily report: per project — Completed, In progress (dirty tree, ended on blockers, or no outcome), Loose ends (blockers + open questions). Unassigned activity appears under "Unassigned". Every bullet carries `session_ids` + `event_ids`; `--raw` expands evidence, `--json` emits the full structure.

## CLI

Working: `recap today`, `recap <YYYY-MM-DD>`, `recap timeline`, `recap projects`, `recap project alias <project> <alias>`, `recap project rename <project> <name>`, `recap reindex`, `recap doctor`, `recap config`. Global flags: `--raw`, `--project <name>`, `--no-llm`, `--json`, `--since <date>`, `--until <date>`. Bare date is rewritten to the hidden `day <date>` subcommand before clap parsing. Stubs: `week`, `standup`, `export`.

## Testing

- Unit tests colocated per module (redaction, config, migrations, each collector against fixtures/temp DBs, scoring/confidence, seeding, sessionization, deterministic summary/report).
- Integration tests in `tests/` with assert_cmd, isolated `RECAP_CONFIG_DIR` / `RECAP_DATA_DIR` / `CLAUDE_CONFIG_DIR` / `OPENCODE_DB`, fixture transcripts and a temp git repo.
- Real-data smoke check on the developer machine: `recap doctor`, `recap today`, `recap today --raw`, `recap today --json`, `recap timeline`, `recap projects`, date queries around 2026-12-24/25, `recap reindex --since 2026-12-01`.
