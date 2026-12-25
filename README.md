# Recap

Reconstruct your workday from tools you already use. Recap reads local Claude Code and OpenCode sessions, Git activity, and (opt-in) GitLab activity, groups them into work sessions, infers projects, and generates concise, evidence-backed daily summaries — local-first, no API key, no LLM required.

This build covers **M1 + M2 + M3 (narrow)**: CLI, config, SQLite store, Claude Code + OpenCode + Git collectors, GitLab activity via `glab` (opt-in), project inference, sessionization, and deterministic daily summaries with evidence IDs. Chrome history and Jira are deferred.

## Install

Requires macOS, Rust (`cargo`/`rustc` from https://rustup.rs) and `git`.

```bash
cd ~/projects/recap
make install                  # builds release and installs to ~/.local/bin/recap
recap --version
recap doctor
```

`make install` runs `./install.sh`, which builds with `cargo build --release --locked`
and installs the binary with mode 0755. To install elsewhere:

```bash
make install INSTALL_DIR=/usr/local/bin     # any directory on your PATH
./install.sh --prefix /path/to/bin          # or call the script directly
```

To remove it:

```bash
make uninstall                              # removes the binary only
make uninstall UNINSTALL_ARGS=--purge       # also deletes ~/.config/recap and ~/.local/share/recap
```

`make build`, `make test` and `make check` wrap the cargo commands. Running
`./target/release/recap` without installing also works.

## Usage

```bash
recap today                     # short, evidence-backed bullets for today
recap 2026-12-18                # any specific date
recap today --raw               # expand each bullet into its source events (with IDs)
recap today --json              # machine-readable report with session_ids / event_ids
recap today --project recap     # limit to one project

recap timeline                  # chronological sessions for today
recap timeline --since 2026-12-01 --until 2026-12-07

recap projects                  # list inferred/seeded projects
recap project alias billing-api acme/billing
recap project rename proj_123 "Billing API"

recap reindex                   # rebuild the last 30 days (idempotent)
recap reindex --since 2026-12-01 --until 2026-12-25
recap doctor                    # resolved source paths, DB status, collector state
recap config                    # effective configuration
```

Global flags: `--raw`, `--project <name>`, `--no-llm`, `--json`, `--since <date>`, `--until <date>`.

`[summarizer] provider = "disabled"` switches to timeline-only output (no session summaries or report bullets).

`recap week`, `recap standup`, and `recap export` are planned for later milestones (M4/M6) and currently exit with a notice. The optional local-LLM phrasing upgrade is M5; summaries are always deterministic in this build.

**M3 (GitLab):** GitLab activity is collected through your existing `glab` CLI login (`glab api events` + `glab api projects/<id>`), producing `gitlab_push`, `gitlab_mr`, `gitlab_issue`, `gitlab_comment` and `gitlab_other` events that appear as `GitLab: …` bullets under each project. It is **opt-in** because it uses the network:

```toml
[collectors.gitlab]
enabled = true
# host = "gitlab.com"   # omit to use glab's default host
# binary = "glab"
```

Projects are matched to GitLab via the repo's `origin` remote path (learned automatically as an alias, e.g. `royhananwar/ledgerly`) or any manual `recap project alias`. Chrome history and Jira are not part of this build (Chrome is deferred; Jira needs further design).

## How it works

1. A command computes a UTC window for the requested local day(s) in the configured timezone.
2. Enabled collectors read local history for that window (in parallel, failures isolated):
   - **Claude Code** — JSONL transcripts under `$CLAUDE_CONFIG_DIR/projects` (default `~/.claude/projects`), including `<session>/subagents/*.jsonl`. Prompts, assistant text excerpts, tool calls (read/edit/command/other), failed tool results.
   - **OpenCode** — the SQLite DB (`$OPENCODE_DB`, `$XDG_DATA_HOME/opencode/opencode.db`, `~/.local/share/opencode/opencode.db`, or macOS Application Support). Opens read-only and falls back to a temp snapshot copy when locked. Supports both the legacy (`session`/`message`/`part`) and v2 (`session_v2`/`session_message`/`session_part`) schemas.
   - **Git** — repositories of projects touched in the window plus repos under `scan_roots`. Commits in the window (`git_commit`); a dirty-tree snapshot (`git_status`) is emitted only for repos you actually touched in the window or that have commits in the window, and only when the requested day contains the present (historical days never get a fabricated snapshot). Linked worktrees collapse into the main repository.
   - **GitLab** (opt-in) — `glab api` events feed for the window: pushes (`gitlab_push`), merge requests (`gitlab_mr`), issues (`gitlab_issue`), comments (`gitlab_comment`) and other project activity (`gitlab_other`), with project path, URL and action details. Failures (no `glab`, auth, network) are isolated warnings.
3. Events are stored in SQLite (`~/.local/share/recap/recap.db`, WAL mode, owner-only permissions) with deterministic IDs, so re-running never duplicates anything.
4. Projects are seeded from git roots, agent working directories, and `scan_roots`; each repo's `origin` remote path is learned as an alias. Events are scored against projects using the PRD weights (cwd/project folder 5, git root 5, GitLab project path 5, git remote 4, edited file 4, branch 3, title 3, search query 2, doc domain 1). Confidence is `top / (top + runner_up)`; events are assigned only at ≥ 0.6.
5. Events are grouped into sessions per project (new session after `session_gap_minutes` of inactivity, default 25).
6. A deterministic summarizer builds a structured session summary (`goal`, `outcome`, `project`, `files_touched`, `commands_run`, `open_questions`, `blockers`, `confidence`) and a daily report grouped by project (Completed / In progress / Loose ends). Every bullet carries the session and event IDs behind it.

## Configuration

`~/.config/recap/config.toml` is created on first run. See that file for all options: timezone, session gap, collector enable flags/paths (Claude Code, OpenCode, GitLab, Git), Chrome work-only settings (kept for forward compatibility, unused), git `scan_roots`, and summarizer provider.

Environment overrides: `RECAP_CONFIG_DIR`, `RECAP_DATA_DIR`, `CLAUDE_CONFIG_DIR`, `OPENCODE_DB`, `XDG_DATA_HOME`, `RECAP_LOG` (tracing filter, default `warn`).

## Privacy

- No network calls are made unless the opt-in GitLab collector is enabled (`[collectors.gitlab] enabled = true`).
- Recap reads only what it needs from each source:
  - Claude Code: only `user`/`assistant` transcript lines; `thinking` blocks, system prompts, tool definitions, and model parameters are ignored.
  - OpenCode: `project`, sessions, messages, and tool/text parts; credentials and other tables are never read.
  - Git: `git log` (metadata + changed files), `git status`, and the `origin` remote URL.
  - GitLab (opt-in): only your own activity events via `glab api` — no repository contents; the `glab` CLI supplies the credentials from its own keyring/config, Recap never stores tokens.
  - Chrome and Jira are not read at all in this build.
- Common secrets (API keys, tokens, bearer headers, passwords, URL credentials, private keys) are redacted from stored titles/payloads and from rendered output.
- Chrome history, cookies, passwords, form data, downloads, and private browsing are never touched.
- To delete collected data, remove `~/.local/share/recap/recap.db*` (a purge command is planned for M6).

## Development

```bash
cargo test                      # unit + integration tests
cargo test --test cli           # end-to-end CLI tests (isolated temp HOME/env)
```

Design and plan: `docs/plans/2026-12-25-recap-m1-m2-design.md`, `docs/plans/2026-12-25-recap-m1-m2.md`.
