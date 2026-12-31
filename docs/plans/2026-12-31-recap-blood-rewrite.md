# Recap → Blood Rewrite + GitHub + All-Agent Collectors + Generic LLM — Design & Implementation Plan

> **For the implementer:** REQUIRED SUB-SKILL: use `executing-plans` / `subagent-driven-development`. Before writing any Blood, install the toolchain, read the Blood skill from https://github.com/anomalyco/blood and run `blood guide language`, `blood guide ownership`, `blood guide effects`, `blood guide concurrency`, `blood guide packages`, `blood guide http`, `blood guide testing`, `blood guide traps`. Blood is early pre-alpha: pin the toolchain in `package.blood`, verify syntax against the installed guides, never assume Rust idioms carry over.

**Goal:** Replace the Rust `recap` CLI with a native Blood implementation at full feature parity (same CLI, config path, SQLite schema, reports, LLM compose, verbose traces, concurrency), adding a GitHub (`gh`) collector, a generic OpenAI-compatible LLM layer driven by endpoint + API key only, and local collectors for all major AI agents/IDEs.

**Architecture:** Big-bang rewrite on branch `blood-rewrite` (Rust `main` tagged `rust-final`, replaced on merge). Single Blood package at repo root (`package.blood`, modules under `src/`), reusing the existing SQLite schema and config so `~/.config/recap/config.toml` and `~/.local/share/recap/recap.db` carry over unchanged. Collectors run concurrently; results are applied to SQLite in a fixed order for deterministic output. LLM compose goes through a provider abstraction (OpenCode Go preset + any OpenAI-compatible endpoint).

**Tech stack:** Blood 0.0.28 (pinned via `toolchain` in `package.blood`), first-party packages `sql`, `sql.sqlite` (bsqlite), `toml`, `time`, `regex`, `http` + `crypto.awslc` + `tls.awslc`, `std.Json`; macOS Keychain via the `security` CLI (process spawn); fake `glab`/`gh`/`git`/`security` shims for tests.

**Source-of-truth tag:** `rust-final` (last Rust commit, HEAD `d1f4d10` at plan time). Rust files listed below are the behavioral spec; port tests alongside code.

---

## 1. Approved Design Decisions

| Topic | Decision |
|---|---|
| Rewrite | Big-bang: `blood-rewrite` branch from `main`; Rust tree removed in that branch; `main` replaced at cutover; tag `rust-final` keeps Rust recoverable. |
| Parity | Full parity: every command/flag, deterministic + LLM compose, `llm connect/status/disconnect`, `--verbose` trace, concurrency, deterministic fallback, token/cost line. |
| Layout | Single Blood package at repo root; modules under `src/`; same config/DB paths and identical SQLite schema (`user_version` migrations). |
| GitHub | Events-only mirror of the GitLab collector: `gh api /user/events` (authenticated, private included) + parallel `gh api repos/<full_name>` metadata lookups (4 workers, cached), origin-remote → project alias inference, `doctor` section, fake-`gh` tests. `[collectors.github] enabled = false` default (network opt-in). |
| Agents/IDEs | Tiered: 13 collectors total (see §5). Tier 1 validated on real local data: Copilot CLI + VS Code Copilot Chat, Cursor, Windsurf, Claude Desktop. Tier 2 built from documented formats + fixtures: Codex CLI, Gemini CLI, Aider, Cline/Roo/Kilo, Continue, Amp, Zed. Excluded: JetBrains AI/Junie. Existing Claude Code + OpenCode stay. |
| LLM | Provider-agnostic OpenAI-compatible Chat Completions. OpenCode Go is the default preset. Users add only endpoint + API key via `recap llm connect`; model auto-discovered from `GET {base}/models` (sole → auto-pick; several → numbered picker; `--model` skips; unsupported → prompt for id). Keys stored per endpoint (Keychain → env → 0600 file); legacy `recap-opencode-go` key/env/file keep working. |
| Chrome | Stays inert; config keys preserved, no collector. |
| Prereqs | Install Blood (`curl -fsSL https://blood-lang.org/install.sh | sh`; Xcode CLT present, macOS 15 arm64). Re-auth `gh`: `gh auth login -h github.com` (current keyring token is invalid). |

---

## 2. Porting Conventions

1. **Behavior parity first.** For each module, read the Rust source on `rust-final` and port its unit tests one-to-one into sibling `*_tests.blood` files. Port test names meaningfully (e.g. `config_parses_default_toml`).
2. **Output parity.** `stdout` for reports/commands must match Rust byte-for-byte for the same DB state + deterministic mode. `stderr` trace lines keep the exact prefixes/formats already documented in `README.md` and tested in Rust `tests/cli.rs`, plus new prefixes `gh:` and one per agent source (`copilot:`, `cursor:`, `windsurf:`, `claude_desktop:`, `codex:`, `gemini:`, `aider:`, `cline:`, `continue:`, `amp:`, `zed:`).
3. **IDs parity.** Event IDs are derived deterministically from source + native session + index using the same `sha256` construction as Rust (`src/util.rs::sha256_hex`, `src/collectors/*.rs`). Confirm `std.crypto` SHA-256 in M0; if absent, implement SHA-256 in `src/util.blood` and test against known vectors. Identical IDs ensure re-collection is idempotent and Rust↔Blood DB comparisons match.
4. **Read-only inputs.** Agent/IDE stores are read like OpenCode: read-only open first, snapshot copy fallback for locked/WAL DBs (port the existing helper approach). Never modify source tool data.
5. **Secrets & privacy.** API keys never in config, trace lines, logs, or report output. Trace lines contain counts, paths, endpoints, timings only.
6. **Commits.** One commit per task (`feat(blood): …` / `test(blood): …`), `blood check --all-targets` equivalent warning-free, `blood test` green before committing.
7. **Toolchain pin.** After M0, commit the pinned `toolchain` in `package.blood` and never auto-upgrade mid-rewrite; upgrades are separate commits with full test runs.

---

## 3. Reference Data

### 3.1 CLI surface to preserve (`src/cli.rs`)

Global flags: `--raw`, `--project NAME`, `--no-llm`, `--json`, `-v/--verbose`, `--since DATE`, `--until DATE`.
Subcommands: `today`, `day DATE` (hidden), `timeline`, `projects`, `project alias <project> <alias>`, `project rename <project> <name>`, `reindex`, `doctor`, `config`, `llm connect [--model] [--endpoint URL] [--key-stdin]`, `llm status`, `llm disconnect`, `purge --before DATE`, `week`, `standup`, `export [--format markdown] [DATE] [-o/--output FILE]`, `help`.
Preprocessing: bare date as first positional → `day <date>`; known subcommands stop rewriting; value flags `--project --since --until --before --format --output -o --model` (plus new `--endpoint`) consume the next arg; `--` stops parsing. Exact help/version text parity is desirable, not critical.

### 3.2 SQLite schema to preserve (`src/db.rs`, `user_version = 1`)

```sql
CREATE TABLE IF NOT EXISTS events (
    id TEXT PRIMARY KEY, source TEXT NOT NULL, kind TEXT NOT NULL,
    started_at TEXT NOT NULL, ended_at TEXT, project_id TEXT, title TEXT,
    payload_json TEXT NOT NULL, confidence REAL NOT NULL DEFAULT 0.0,
    created_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS sessions (
    id TEXT PRIMARY KEY, started_at TEXT NOT NULL, ended_at TEXT NOT NULL,
    project_id TEXT, summary_json TEXT, created_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS session_events (
    session_id TEXT NOT NULL, event_id TEXT NOT NULL,
    PRIMARY KEY (session_id, event_id));
CREATE TABLE IF NOT EXISTS projects (
    id TEXT PRIMARY KEY, name TEXT NOT NULL, root_path TEXT,
    aliases_json TEXT NOT NULL DEFAULT '[]', created_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS summaries (
    id TEXT PRIMARY KEY, period_start TEXT NOT NULL, period_end TEXT NOT NULL,
    kind TEXT NOT NULL, markdown TEXT NOT NULL, model TEXT, created_at TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS collector_state (
    source TEXT PRIMARY KEY, last_cursor TEXT, last_run_at TEXT);
CREATE INDEX IF NOT EXISTS idx_events_started_at ON events(started_at);
CREATE INDEX IF NOT EXISTS idx_events_project ON events(project_id);
CREATE INDEX IF NOT EXISTS idx_sessions_started_at ON sessions(started_at);
CREATE INDEX IF NOT EXISTS idx_session_events_event ON session_events(event_id);
CREATE UNIQUE INDEX IF NOT EXISTS idx_projects_root ON projects(root_path) WHERE root_path IS NOT NULL;
```

Forward-only migrations: index + 1 == resulting `PRAGMA user_version`. No new tables required for GitHub/agent collectors (new `source`/`kind` values only).

### 3.3 Config to preserve (`src/config.rs`) + additions

Existing sections: `[general]` (`timezone`, `session_gap_minutes=25`, `merge_same_project_minutes=10`, `chrome_lookback_days=14`), `[collectors.claude_code]` (`enabled`, `path`), `[collectors.opencode]` (`enabled`, `path`), `[collectors.gitlab]` (`enabled=false`, `host`, `binary`), `[collectors.chrome]` (inert), `[collectors.git]` (`enabled`, `scan_roots=["~/Code","~/Projects"]`), `[summarizer]` (`provider`, `endpoint`, `model`, `fallback`, `api_key_env`).

New sections (defaults; unknown keys ignored):

```toml
[collectors.github]
enabled = false
# host = "github.com"
# binary = "gh"

[collectors.copilot]        # GitHub Copilot CLI (~/.copilot/session-state)
enabled = true
[collectors.copilot_chat]   # VS Code Copilot Chat (chatSessions JSON)
enabled = true
[collectors.cursor]
enabled = true
[collectors.windsurf]
enabled = true
[collectors.claude_desktop]
enabled = true
[collectors.codex]
enabled = true
[collectors.gemini]
enabled = true
[collectors.aider]
enabled = true
[collectors.cline]          # Cline + Roo Code + Kilo Code
enabled = true
[collectors.continue]
enabled = true
[collectors.amp]
enabled = true
[collectors.zed]
enabled = true
```

Each agent collector accepts optional `path` to override the default store root. Missing stores are a quiet skip (`<source>: store not found (…)` trace, zero warnings).

`[summarizer]` semantics: `provider` ∈ `deterministic | disabled | opencode-go | local | openai-compatible` (`local`/`openai-compatible` mean generic endpoint). `endpoint` accepts base (`https://host/v1`) or full (`https://host/v1/chat/completions`), normalized. Empty/absent endpoint + `opencode-go` → OpenCode Go default `https://opencode.ai/inference/go/openai/v1`, model `deepseek-v4.1-flash`.

---

## 4. Target Blood Layout

```
package.blood                  # name recap, entry main, deps/grants, toolchain pin
workspace.blood                # only if needed (default: none)
src/
  main.blood                   # entry: parse args, dispatch, exit codes
  cli.blood                    # arg parsing + preprocess_args + help/version text
  config.blood                 # config structs, TOML via `toml` package, defaults, paths, perms
  models.blood                 # Event, Session, SessionSummary, Project, CollectRequest/Outcome, Warning
  trace.blood                  # verbose-gated stderr: trace(), trace_timed()
  util.blood                   # dates/timezone, ISO8601, sha256_hex, basename, path expansion, JSON helpers
  db.blood                     # schema/migrations, upsert/load/purge/project/session/summary/collector_state
  collectors/
    mod.blood                  # CollectOutcome, collector registry, shared snapshot/read-only DB + JSONL helpers
    claude_code.blood
    opencode.blood
    git.blood
    gitlab.blood
    github.blood               # NEW
    copilot.blood              # NEW (Copilot CLI)
    copilot_chat.blood         # NEW (VS Code Copilot Chat + Cline/Roo/Kilo share VS Code storage reader)
    cursor.blood               # NEW
    windsurf.blood             # NEW
    claude_desktop.blood       # NEW
    codex.blood                # NEW
    gemini.blood               # NEW
    aider.blood                # NEW
    cline.blood                # NEW
    continue.blood             # NEW
    amp.blood                  # NEW
    zed.blood                  # NEW
  pipeline/
    project.blood              # seed, infer, inheritance, aliases, origin remote matching
    sessionize.blood           # sessions from events, gap, native session ids
  summarize/
    deterministic.blood        # goal/outcome, discussion-only, tool activity, subagent, session text
    digest.blood               # LLM digest JSON builder (ported from llm.rs)
    llm.blood                  # providers, HTTP, key store, usage/cost, compose, repair, fallback
  report/
    daily.blood                # build + render_plain/render_raw/json
    weekly.blood               # week + standup rendering helpers
  commands/
    mod.blood                  # collect_range (concurrent), summarize_day_from_db, build_day_report
    day.blood, timeline.blood, week.blood, standup.blood, export.blood,
    reindex.blood, purge.blood, projects.blood, doctor.blood, config_cmd.blood, llm.blood
tests/
  cli_tests.blood              # integration tests invoking built binary
  fixtures/                    # JSONL/JSON/SQLite stores, repos, config, snapshots
  shims/                       # fake glab, gh, git, security executables
  mock_llm.py                  # OpenAI-compatible mock server (discovery, chat, usage, errors)
docs/plans/                    # this plan + design docs copied here during M7
```

Actual file/module naming must be reconciled with Blood's package/entry rules in M0 (`blood new` template; `entry: "<module>.main"`). Keep the module boundaries above.

---

## 5. New Collector Specs

Shared normalization: emit events whose `source` is the collector name and whose `kind`/payload match what `pipeline/*`, `summarize/deterministic.rs`, and the LLM digest already consume for Claude/OpenCode sessions (e.g. `prompt`/`assistant_text`/`tool_call`/`tool_result` with tool name; raw payload preserved in `payload_json`). Preserve native thread IDs so sessions map to real chats. Every collector exposes `name()`, `default_root()`, `collect(cfg, req) -> CollectOutcome`.

| Collector (`source`) | Default store root (macOS) | Notes |
|---|---|---|
| `copilot` | `~/.copilot/session-state/<uuid>/` | Copilot CLI sessions; inspect real files first (workspace.yaml + checkpoint/events files), then fixture. |
| `copilot_chat` | `~/Library/Application Support/Code/User/workspaceStorage/*/chatSessions/*.json` + `workspace.json` (folder) and `globalStorage/github.copilot-chat` | VS Code chat session JSON; workspace folder gives project path. |
| `cursor` | `~/.cursor/ai-tracking/ai-code-tracking.db`, `~/.cursor/projects/**`, `~/Library/Application Support/Cursor/User/**/state.vscdb` | Inspect artifacts first; Cursor stores composer/chat in `state.vscdb` and per-project agent transcripts under `~/.cursor/projects`. |
| `windsurf` | `~/Library/Application Support/Windsurf/User/{globalStorage,workspaceStorage}/*/state.vscdb` | Cascade chat state in SQLite `ItemTable` JSON blobs; snapshot copy when locked. |
| `claude_desktop` | `~/Library/Application Support/Claude/local-agent-mode-sessions` | Cowork/local agent sessions; inspect JSON layout first. |
| `codex` | `~/.codex/sessions/YYYY/MM/DD/rollout-*.jsonl` (+ `~/.codex/history.jsonl`) | JSONL rollouts; cwd in session meta → project path. |
| `gemini` | `~/.gemini/tmp/<project-hash>/chats/session-*.json` (+ logs/project root mapping) | JSON per conversation; map hash → project dir from `.project_root`/logs. |
| `aider` | `~/.aider.chat.history.md`, `~/.aider.input.history` | No cwd stored: infer project from content/git hints, else Unassigned; document limitation. |
| `cline` | VS Code-family `User/globalStorage/{saoudrizwan.claude-dev,rooveterinaryinc.roo-cline,kilocode.kilo-code}/tasks/<id>/api_conversation_history.json` (+ `ui_messages.json`, `task_metadata.json`) | Scan VSCode, Cursor, Windsurf, VSCodium user dirs. |
| `continue` | `~/.continue/sessions/*.json` | workspaceDirectory in session → project. |
| `amp` | `~/.local/share/amp/threads/*.json` | Thread JSON; workspace/cwd when present. |
| `zed` | `~/Library/Application Support/Zed/threads/threads.db` (SQLite) + legacy conversation JSON | Inspect current Zed schema; fixture from docs. |

GitHub details: `gh api /user/events?per_page=100&page=N` with `--hostname <host>` when configured; window filter on `created_at` with lookahead like GitLab; event kinds: Push (commit list), PullRequest (opened/closed/merged), PullRequestReview, Issues, IssueComment, Create/Delete, Release; repo full name from `repo.name`; `gh api repos/<full_name>` lookups parallel (4 workers, cached per run, sorted-id fallback warnings), fallback path = repo full name, no web URL. Trace: `gh: gh api …`, `gh: <endpoint> → N byte(s) (Xs)`, `gh: events: … fetched, … in window`, `gh: repos: … distinct, … resolved, … fallback`, `gh: collect: N event(s)`, failures. `git.rs` detects GitHub origin remotes (`git@github.com:owner/repo.git`, `https://github.com/owner/repo`) and records the path as a project alias when host matches configured GitHub host.

---

# Implementation Plan (M0–M7)

> Each task: write the failing test first (port the named Rust tests or write the described assertion), run it red, implement minimally, run green, run `blood check` warning-free, commit.

## M0 — Bootstrap & Risk Spikes

### Task 0.1: Install toolchain, read the Blood skill
- Run: `curl -fsSL https://blood-lang.org/install.sh | sh && export PATH="$HOME/.blood/bin:$PATH" && blood --version`.
- Read the Blood skill + `blood guide language ownership effects concurrency testing packages http traps bytes resilience`.
- Record the version string and install path. Commit nothing yet.

### Task 0.2: Branch, tag, scaffold
- **Files:** create `.gitignore` entries for Blood build dirs; create `package.blood` (replacing nothing yet on the branch — Rust files remain until M7 for reference; they are removed in Task 7.4).
- Run: `cd ~/projects/recap && git tag rust-final && git switch -c blood-rewrite`, `blood new` style scaffold at root or copy the template layout.
- Add deps with capability-grant fixes: `blood pkg add sql`, `blood pkg add sql.sqlite`, `blood pkg add http` (+ `crypto.awslc`, `tls.awslc`), plus any regex/json helper the guides recommend; pin `toolchain` in `package.blood`.
- Verify: `blood check`, `blood test`, `blood build <entry> -o /tmp/recap-blood` all succeed. Commit `chore(blood): scaffold recap package on blood-rewrite`.

### Task 0.3: Spike A — bsqlite against the real Recap DB
- **Files:** `spikes/bsqlite_spike.blood` (or a test in `tests/spikes_tests.blood`, deleted/kept as a regression test).
- Copy `~/.local/share/recap/recap.db` to a temp dir; open with bsqlite; assert `PRAGMA user_version` = 1, `SELECT count(*) FROM events` equals `sqlite3 <copy> 'select count(*) from events'`, insert/update/delete inside a transaction, run the exact migration script and confirm it is a no-op on an existing DB, and write to a WAL-mode DB + reopen.
- If locked/read issues arise, document the snapshot-copy pattern to reuse. Commit is not required for a pure spike unless promoted to a test.

### Task 0.4: Spike B — HTTPS + JSON to OpenCode Go (or mock)
- Using the `http` client with `crypto.awslc`/`tls.awslc` provider wiring, GET the models endpoint / POST a minimal chat to `https://opencode.ai/inference/go/openai/v1/chat/completions` (key from `security find-generic-password -s recap-opencode-go -a "$USER" -w`) or a local mock. Confirm TLS, headers (`Authorization`, `User-Agent: recap/0.1.0`, `x-opencode-session`), `reasoning_effort: "none"`, and JSON decode of `choices[0].message.content` + `usage`.
- Note exact API/capability syntax found in the guides for reuse.

### Task 0.5: Spike C — process spawn, keychain, concurrency, sha256, clock/timezone
- Spawn `git --version` capturing stdout/exit code; spawn `/usr/bin/security find-generic-password -s recap-opencode-go -a "$USER" -w` (failure path returns None without crashing); run 3 sleep tasks concurrently via Blood structured concurrency and confirm wall time ≈ max; confirm std has SHA-256 (else plan `util.sha256_hex` implementation); compute `Asia/Jakarta` day boundaries for a fixed instant and compare with Rust `recap day` expectations.
- Summarize findings in `docs/plans/blood-rewrite-notes.md` (capabilities/grants snippets, gotchas, toolchain version). Commit `docs(blood): record M0 toolchain spikes`.

## M1 — Foundation (CLI, config, trace, DB)

### Task 1.1: `util.blood` — dates, timezone, ids, JSON helpers
- **Spec:** `src/util.rs` (`parse_date`, RFC3339 formatting, local-day window conversion using `[general] timezone` or system zone, `sha256_hex`, `basename`, `expand_tilde`, duration formatting, JSON helpers).
- **Tests:** port `src/util.rs` tests + fixed-instant Jakarta day-window vectors captured from Rust.

### Task 1.2: `config.blood` — TOML + defaults + write
- **Spec:** `src/config.rs`; fields from §3.3 incl. new collectors and `[summarizer]` semantics. Use the `toml` package (comments-preserving parse/edit) for reading/writing, keeping unknown keys; create default file with 0600/0700 perms; env overrides where Rust has them.
- **Tests:** port config tests; assert default TOML round-trips to defaults; new sections present with defaults; unknown keys ignored; legacy config (`provider = "opencode-go"`, no new sections) loads unchanged.

### Task 1.3: `trace.blood`
- **Spec:** `src/trace.rs` — `set_verbose`, `trace(prefix, msg)` → `eprintln!("{prefix}: {msg}")`, `trace_timed(prefix, msg, dur)` → `msg (X.XXs)`. Nothing emitted when off.
- **Tests:** capture stderr, assert format and off-by-default behavior.

### Task 1.4: `models.blood` + `db.blood`
- **Spec:** `src/models.rs`, `src/db.rs`. Exact schema from §3.2; `open`/migrate; `upsert_events` (same conflict update semantics); window loads; replace sessions for range (`session_events` links); summaries save/load; collector_state get/set; project alias/rename; purge_before counts; timeline helpers.
- **Tests:** port all DB tests (`src/db.rs` tests) + test opening a DB file created by Rust (fixture committed in `tests/fixtures/recap_v1.db`) with `user_version` preserved.

### Task 1.5: `cli.blood` + `main.blood` dispatch skeleton
- **Spec:** `src/cli.rs` incl. `preprocess_args` and value flags + `--endpoint`. Parse global + subcommand flags into `Cli`. Dispatch stubs for every subcommand; `--version` prints `recap 0.1.0`; unknown command exits 2 with usage.
- **Tests:** port all `src/cli.rs` tests (bare date rewrite, flag preservation, known subcommands untouched, export/purge parsing).

### Task 1.6: DB-only commands — `config`, `projects`, `project alias|rename`, basic `doctor`
- **Spec:** `src/commands/config_cmd.rs`, `projects.rs`, related parts of `doctor.rs` (existing sections for config, DB, collectors presence; LLM/GitHub/agent sections come later).
- **Tests:** CLI tests covering `config` output, `projects` list, alias/rename effects persisted.

## M2 — Existing Collectors, Pipeline, Deterministic Reports

### Task 2.1: `pipeline/project.blood`
- **Spec:** `src/pipeline/project.rs` — seed projects from events, inference assign/unassigned counts, strict-majority session inheritance (confidence 0.6), path/alias matching, origin-remote aliases.
- **Tests:** port unit tests.

### Task 2.2: `pipeline/sessionize.blood`
- **Spec:** `src/pipeline/sessionize.rs` — gap (default 25 min), merge-same-project, native session ids, per-session project/event/time.
- **Tests:** port unit tests.

### Task 2.3: `summarize/deterministic.blood`
- **Spec:** `src/summarize/deterministic.rs` — goal/outcome rules, discussion/decision-only sessions (first prompt as goal; trailing follow-up as outcome), tool activity filtration, subagent handling, session summaries.
- **Tests:** port unit tests and fixture-based cases.

### Task 2.4: `collectors/claude_code.blood`
- **Spec:** `src/collectors/claude_code.rs` — scan `~/.claude/projects/**/*.jsonl`, mtime skip, parse prompts/replies/tools, trace `claude_code: <root>: N jsonl file(s), P parsed, S skipped (mtime), E event(s) in window`.
- **Tests:** fixture JSONL ported from Rust tests; trace assertions.

### Task 2.5: `collectors/opencode.blood`
- **Spec:** `src/collectors/opencode.rs` — v2 + legacy schema reads from `opencode.db` (read-only or snapshot copy), session/project extraction, ambient inheritance, trace lines. Largest collector: port with its unit tests (fixtures for both schemas).
- **Tests:** port schema fixture tests (existing `tests/common` builders translate to fixture SQL).

### Task 2.6: `collectors/git.blood`
- **Spec:** `src/collectors/git.rs` — candidate roots from `scan_roots` + touched roots, per-root `collect_root` (commits, status when `now_in_window && (touched || commits>0)`, remote detection, canonical root), parallel scan capped at 8 workers, fragment merge in root order, commit dedupe in root order, final sort `(started_at, id)`, warnings in root order. Add GitHub origin detection hook (alias emitted during M3 Task 3.4).

### Task 2.7: `collectors/gitlab.blood`
- **Spec:** `src/collectors/gitlab.rs` — `glab api events?...` pagination/window, distinct project ids resolved via `glab api projects/<id>` on 4 workers with AtomicUsize index, per-run cache, fallback `target_title` path, warnings sorted by id, identical event normalization/sort/cursor; trace lines unchanged; 2 concurrency/ordering tests using the overlap shim approach (never wall-clock upper bounds).

### Task 2.8: `commands/mod.blood` collect pipeline
- **Spec:** `src/commands/mod.rs` — parallel agent collectors via structured tasks (claude_code, opencode, gitlab, later github + all agent collectors), `run_collector_task`/`apply_collector_result`, sequential apply fixed order, `collect: agent collectors ran concurrently (N enabled) (Xs)`, git after seeding, inference + inheritance, day report build, summaries save. Port trace test fixtures.
- **Tests:** CLI tests `verbose_traces_pipeline_interactions`, `verbose_trace_is_off_by_default` adapted with fake shims.

### Task 2.9: Reports — `report/daily.blood`, `report/weekly.blood`
- **Spec:** `src/report/daily.rs`, `src/report/weekly.rs` — plain/raw/JSON renderers, flat `## Unassigned`, duplicate-goal time suffix, evidence IDs, project filter.
- **Tests:** golden outputs captured from Rust on fixture DBs; diff byte-for-byte.

### Task 2.10: Commands — today/day, timeline, week, standup, export, reindex, purge
- **Spec:** `src/commands/{day,timeline,week,standup,export,reindex,purge}.rs` (deterministic mode) incl. `collect_range` single-fetch, timeline lines, reindex summary, export format/path handling, purge confirmation/`--before`. `doctor` full existing sections.
- **Tests:** port `tests/cli.rs` deterministic integration tests with fixture HOME/DB and shims.

### Task 2.11: Rust↔Blood deterministic parity checkpoint
- Run both binaries on the fixture matrix (temp HOME + committed fixture DB): `today`, `day`, `timeline`, `week`, `standup`, `export`, `projects`, `reindex`, `purge`, `doctor`, `--json`, `--raw`, `--project`, `-v` trace prefixes. Fix all diffs. Commit `test(blood): deterministic parity checkpoint`.

## M3 — GitHub Collector (`gh`)

### Task 3.1: Fake `gh` shim + fixtures + config/doctor
- **Files:** `tests/shims/gh` (script; logs invocations, serves fixture JSON per endpoint, supports error/sleep/overlap modes like the glab shim), `tests/fixtures/github/*.json`; `config.blood` `[collectors.github]`; `doctor` GitHub section (gh present, `gh auth status` OK, enabled state).
- **Tests:** config default disabled; doctor output with/without shim.

### Task 3.2: `collectors/github.blood`
- **Spec:** §5 GitHub details. Event parsing for Push/PullRequest/PullRequestReview/Issues/IssueComment/Create/Delete/Release; normalized events with deterministic ids; window filter; pagination stop rules; warnings; trace prefix `gh:`.
- **Tests (red first):** fixture test per event kind; window exclusion; pagination across 2 pages; unresolved repo fallback + sorted warnings; project lookups parallel overlap proof (shim writes per-PID in-flight files around 0.2s sleep; assert max overlap ≥ 2) and identical event payloads vs sequential.

### Task 3.3: Wire into `collect_range`
- Run github concurrently with claude/opencode/gitlab/agents; apply order fixed: `claude_code → opencode → gitlab → github → agents…` (document order; trace lines fixed). Enabled count in `agent collectors ran concurrently (N enabled)`. Update trace tests.

### Task 3.4: GitHub origin aliasing + doctor live check
- **Spec:** `git.blood` remote parsing → when remote host == configured GitHub host (or github.com when enabled), record `owner/repo` as project alias (mirrors `origin_project_path` in GitLab). `doctor` shows recent event count via shim/mock.
- **Verify:** with user-run `gh auth login`, `recap doctor` shows authenticated; `recap today --verbose` shows `gh:` lines.

## M4 — Generic LLM Layer (any OpenAI-compatible API)

### Task 4.1: Provider abstraction + URL normalization
- **Files:** `src/summarize/llm.blood`.
- **Spec:** providers `opencode-go` (default endpoint/model, extra headers, `reasoning_effort:"none"`, Go usage/cost) and generic (`local`/`openai-compatible`: endpoint required, portable body). Normalize endpoint: trim slashes; if path ends `/chat/completions` keep; else append `/chat/completions`; derive `base` for `/models` (strip trailing `/chat/completions`; if base lacks `/v1` still try `{base}/models`).
- **Tests:** URL cases (base with/without `/v1`, full URL, whitespace), provider resolution for legacy configs.

### Task 4.2: Model discovery + `llm connect` flow
- **Spec:** `GET {base}/models` with Bearer key → parse `data[].id` (also tolerate `models[].name`); sole → auto-select; multiple → numbered picker on stdin (non-TTY without `--model` → error listing ids); 404/unsupported → prompt for model id / require `--model`; `--endpoint URL`, `--model ID`, `--key-stdin`; validate chosen model with a tiny chat call before saving; update `[summarizer]` (`provider`, `endpoint`, `model`) without touching the key. OpenCode Go prompt path keeps today's UX.
- **Tests:** mock server cases: single/multi/404/401; piped stdin picker; non-interactive flags; config written correctly; key never in config.

### Task 4.3: Per-endpoint key store
- **Spec:** lookup order for endpoint E: env `RECAP_LLM_API_KEY` → legacy env (`OPENCODE_API_KEY` / config `api_key_env`) → Keychain service (legacy `recap-opencode-go` for the OpenCode Go default endpoint; else `recap-llm-<host>-<hash8>` via `security find/add/delete-generic-password`) → 0600 file (legacy `~/.config/recap/opencode-go.key` for preset; else `~/.config/recap/llm-keys/<slug>.key`). `llm status` shows provider, endpoint host, model, key source; `disconnect` removes the stored key for the configured endpoint.
- **Tests:** env temp HOME + `RECAP_KEYCHAIN_DISABLE=1` round-trips; legacy key pickup with zero config changes; key never printed in status/trace.

### Task 4.4: Chat call, usage/cost, retries
- **Spec:** POST body for preset vs generic; on 400 mentioning `max_completion_tokens`, retry once with that field; parse `choices[0].message.content` (string or parts array); parse usage: generic OpenAI (`prompt_tokens`, `completion_tokens`, `prompt_tokens_details.cached_tokens`, `completion_tokens_details.reasoning_tokens`) and Go extras (`cost`, `opencode.list_cost/allowance/billing_source`); reuse exact `layout`/format of `llm: tokens: …` (thousands separators, segments omitted when absent, `list` only when differing). Timeouts: connect 5s, chat 30s.
- **Tests:** mock server assertions for each body shape, retry, usage variants, error statuses.

### Task 4.5: Compose pipeline (parity)
- **Spec:** port from `src/summarize/llm.rs` + digest builder: digest JSON (projects/sessions, `discussion_only`, `prompts` up to 4, `last_reply`), prompts for today/week/standup verbatim, 8000-token budget, evidence ID validation + session→event mapping, repair retry, deterministic fallback, verbose lines (`llm: provider …`, `llm: compose: …`, `llm: compose ok in X.XXs …`, fallback reason).
- **Tests:** mock-server golden tests for compose response/citation mapping + fallback; trace lines.

### Task 4.6: Commands `llm`, LLM section in `doctor`
- Wire `llm connect/status/disconnect`, doctor LLM status; test end-to-end with mock server and `--no-llm`. Live check with OpenCode Go key from Keychain (today/week/standup + verbose token line), plus a second mock OpenAI-compatible endpoint.

## M5 — Tier 1 Agent/IDE Collectors (real local data)

For each collector: (a) inspect the real store read-only, write a redacted fixture into `tests/fixtures/<source>/`; (b) implement parser → normalized events; (c) tests: parsing, project mapping (cwd/workspace), session IDs, locked-DB snapshot path, missing-store quiet skip; (d) wire into concurrent collection + trace prefix; (e) live run against real data and inspect sample output for false positives.

### Task 5.1: Shared agent helpers + VS Code storage reader
- `collectors/mod.blood` helpers: read-only/snapshot SQLite open, `ItemTable` value extraction, JSONL/JSON readers, project path from cwd, session-event builders with deterministic ids. Reader for VS Code-family `User` dirs (`~/Library/Application Support/{Code,Cursor,Windsurf,VSCodium}/User`, Linux `~/.config/…`) used by `copilot_chat` and `cline`.

### Task 5.2: `copilot` (GitHub Copilot CLI)
### Task 5.3: `copilot_chat` (VS Code Copilot Chat)
### Task 5.4: `cursor` (ai-tracking DB + projects transcripts + workspace/global state.vscdb)
### Task 5.5: `windsurf` (Cascade chat in state.vscdb)
### Task 5.6: `claude_desktop` (local-agent-mode-sessions)

Each ends with a live `recap today --verbose` trace line (`<source>: N file(s)/db(s) … E event(s) in window`) and a commit.

## M6 — Tier 2 Agent Collectors (fixtures + docs formats)

One task each, same pattern as M5 but fixture-driven (no real store locally): `codex` (rollout JSONL, cwd in session meta), `gemini` (chats JSON + project-root mapping), `aider` (markdown/input history; cwd heuristic, else Unassigned), `cline` (Cline/Roo/Kilo task JSON across VS Code-family dirs), `continue` (sessions JSON, workspaceDirectory), `amp` (threads JSON), `zed` (threads.db SQLite/conversations JSON). Each: fixture from documented format, parser tests, missing-store skip, trace line, config section already present. Add all to the concurrent collector set and the `--verbose` trace CLI test.

## M7 — Parity Gate & Cutover

### Task 7.1: Parity harness `scripts/parity.sh`
- Builds Blood binary; runs Rust binary (built from `rust-final`, kept in `/tmp/recap-rust`) and Blood binary against identical temp HOME + fixture DB snapshot + shims across all commands & modes (deterministic, mock LLM, `--json`, `--raw`, `-v`); diffs stdout, exit codes, and `sqlite3 .dump` of resulting DB. Exits non-zero on any diff. Commit script + fixture snapshot.

### Task 7.2: Live verification on real data
- Copy `~/.local/share/recap/recap.db`; run Blood `recap today --verbose`, `week`, `standup`, `timeline`, `export`, `doctor`, `reindex --since …`, `llm status` against the real HOME; verify OpenCode Go compose + token line; generic endpoint via mock (or user's second endpoint); GitHub after `gh auth login`; each Tier 1 agent source count plausibility; timings comparable to Rust (collectors concurrent, glab/gh 4 workers, git 8 workers).

### Task 7.3: Docs, build, install
- Update `README.md` (Blood build/install, new collectors, GitHub setup, generic LLM endpoint+key setup, parity notes), `docs/PRD-DELTA.md`, copy this design/plan to `docs/plans/`. Rewrite `Makefile`/`install.sh` for `blood build` → `~/.local/bin/recap`. Remove Rust-only tooling.

### Task 7.4: Cutover
- Remove Rust tree (`src/*.rs`, `Cargo.toml`, `Cargo.lock`, Rust tests) from `blood-rewrite`; verify `blood test` green and `scripts/parity.sh` passed beforehand.
- `git switch main && git merge --no-ff blood-rewrite` (or fast-forward per preference), `git tag rust-final` already on Rust HEAD; push `main` + tag to GitLab; reinstall binary; verify remote matches local; worktrees cleaned.

---

## Done Criteria

- `recap` binary built by Blood at `~/.local/bin/recap`, repo `main` contains only the Blood package (Rust recoverable at tag `rust-final`), pushed to GitLab.
- All existing commands/flags behave identically (parity harness green; live OpenCode Go compose works with existing Keychain key).
- `recap llm connect` works with any OpenAI-compatible endpoint + key only (model auto-discovered) and with OpenCode Go default.
- `recap doctor` reports GitHub (gh auth) and every agent/IDE store; `recap today --verbose` shows concurrency + `gh:`/agent trace lines.
- GitHub events (incl. private via authenticated `/user/events`) and all Tier 1 stores produce evidence-backed daily/weekly/standup output; Tier 2 collectors pass fixture tests.
