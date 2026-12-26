# Recap

Reconstruct your workday from tools you already use. Recap reads local Claude Code and OpenCode sessions, Git activity, and (opt-in) GitLab activity, groups them into work sessions, infers projects, and generates concise, evidence-backed daily summaries — local-first by default, no API key needed, no LLM required (optional LLM phrasing via OpenCode Go when you add a key).

This build covers **Phase 1 (M1–M6)**: CLI, config, SQLite store, Claude Code + OpenCode + Git collectors, GitLab activity via `glab` (opt-in, narrowed M3), project inference, sessionization, deterministic daily/weekly/standup reports with evidence IDs, optional OpenCode Go LLM-composed recaps, timeline, export, purge, doctor, and the installer. Chrome history, Jira and Lark are deferred — see `docs/PRD-DELTA.md` for every divergence from the PRD.

## Install

**Requirements:** macOS, `git`, and Rust (`cargo`/`rustc` via [rustup](https://rustup.rs)). Optional: [`glab`](https://gitlab.com/gitlab-org/cli) for GitLab activity, `make` (Xcode Command Line Tools).

```bash
# 1. Rust (skip if `cargo --version` already works)
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh && source "$HOME/.cargo/env"

# 2. Get Recap (private repo — authenticate with glab, SSH, or a GitLab PAT)
glab repo clone royhananwar/recap && cd recap     # with glab installed + `glab auth login`
# or: git clone git@gitlab.com:royhananwar/recap.git && cd recap
# or: git clone https://gitlab.com/royhananwar/recap.git  (username + personal access token)

# 3. Build + install to ~/.local/bin/recap (no sudo needed)
make install
recap --version
recap doctor
```

`make install` runs `./install.sh`, which builds with `cargo build --release --locked` and installs the binary with mode `0755` into `~/.local/bin` (make sure that directory is on your `PATH`; the installer warns otherwise). To install elsewhere:

```bash
make install INSTALL_DIR=/usr/local/bin     # any directory on your PATH
./install.sh --prefix /path/to/bin          # or call the script directly
```

Update later with `git pull && make install`. Remove with:

```bash
make uninstall                              # removes the binary only
make uninstall UNINSTALL_ARGS=--purge       # also deletes ~/.config/recap and ~/.local/share/recap
```

`make build`, `make test` and `make check` wrap the cargo commands. Running `./target/release/recap` without installing also works.

## Try it on a work laptop

A complete first-run path on a fresh macOS machine (nothing leaves the laptop unless you enable GitLab or the LLM — see [Privacy](#privacy)):

```bash
# 1. Tools
xcode-select --install                       # git + make
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh && source "$HOME/.cargo/env"

# 2. Optional: GitLab activity via your existing glab login
brew install glab && glab auth login         # use `glab auth login --hostname gitlab.company.com` for self-hosted

# 3. Install (private repo: `glab repo clone` after `glab auth login`, or git clone via SSH/PAT)
glab repo clone royhananwar/recap && cd recap
make install                                 # → ~/.local/bin/recap
export PATH="$HOME/.local/bin:$PATH"         # add to ~/.zshrc if not already there

# 4. Check what Recap can see
recap doctor                                 # config path, DB, resolved Claude/OpenCode/GitLab paths, glab version

# 5. Optional: let OpenCode Go write the human-language recaps (otherwise everything stays deterministic)
recap llm connect                            # paste your OpenCode Go API key (hidden input)
recap llm status                             # provider, model, key source, usage meters

# 6. First collection + report
recap reindex --since 2026-12-01             # one collector pass for the range (deterministic, no LLM calls)
recap today                                  # today's report; try `recap today --raw`, `--json`, `--verbose`, `--no-llm`
recap week                                   # weekly report: themes, outcomes, recurring blockers, next week
recap standup                                # yesterday / today / blockers
```

### Work-laptop checklist

- **`recap doctor` first.** It prints the resolved paths for Claude Code, OpenCode, GitLab and every repo under `scan_roots`, plus the DB path and collector state. Missing sources are reported there and never break a run — collectors that fail become `warning:` lines on stderr.
- **Claude Code data** lives at `$CLAUDE_CONFIG_DIR/projects` when that variable is set, otherwise `~/.claude/projects`. If your work setup uses a custom Claude config directory, export `CLAUDE_CONFIG_DIR` before running `recap` (or set `[collectors.claude_code] path`).
- **OpenCode data** is auto-detected from `$OPENCODE_DB`, config path, `$XDG_DATA_HOME/opencode/opencode.db`, `~/.local/share/opencode/opencode.db`, and macOS Application Support locations. If none is found, set `[collectors.opencode] path = "…/opencode.db"`.
- **Repos:** put your work code under `~/Code`, `~/Projects` (defaults) or set `[collectors.git] scan_roots = ["~/work", …]`. Repos are only scanned for commits in the window; untouched dirty repos are not reported.
- **Self-hosted GitLab:** `glab auth login --hostname gitlab.company.com`, then set `[collectors.gitlab] host = "gitlab.company.com"` and `enabled = true`. Recap only calls `glab api` as your user — it never stores tokens or reads repository contents.
- **Timezone:** set `[general] timezone = "Asia/Jakarta"` (any IANA name) if the laptop's system timezone isn't the one your workday should be grouped in. Reports use local days in that zone.
- **Company policy on AI/network:** with the default config (`provider = "deterministic"`, `gitlab.enabled = false`) Recap makes **zero network calls**. `--no-llm` forces deterministic output on any run; `recap llm disconnect` removes a stored key. For a fully local phrasing model use `provider = "local"` with an OpenAI-compatible endpoint such as Ollama (`endpoint = "http://localhost:11434/v1"`, `model = "…"`).
- **Data stays in your user account:** config `~/.config/recap/config.toml`, database `~/.local/share/recap/recap.db` (owner-only permissions, WAL). `recap purge --before <date>` deletes older activity; `make uninstall UNINSTALL_ARGS=--purge` removes everything.
- **If a report looks empty:** run `recap doctor`, confirm the day/timezone, make sure the tools were actually used that day (Recap reads history windows, not the whole machine), and try `recap reindex --since <date>` to backfill.

## Usage

```bash
recap today                     # short, evidence-backed bullets for today
recap 2026-12-18                # any specific date
recap today --raw               # expand each bullet into its source events (with IDs)
recap today --json              # machine-readable report with session_ids / event_ids
recap today --project recap     # limit to one project

recap week                      # weekly report: themes, projects/outcomes, recurring blockers, next week
recap week --since 2026-12-01 --until 2026-12-07
recap standup                   # yesterday, today and blockers
recap export                    # today's markdown report to stdout
recap export 2026-12-18 -o recap-2026-12-18.md
recap export --since 2026-12-22 --until 2026-12-28 -o week.md

recap timeline                  # chronological sessions for today (events + commits per session)
recap timeline --since 2026-12-01 --until 2026-12-07

recap projects                  # list inferred/seeded projects
recap project alias billing-api acme/billing
recap project rename proj_123 "Billing API"

recap reindex                   # rebuild the last 30 days (idempotent; one collector pass, no LLM calls)
recap reindex --since 2026-12-01 --until 2026-12-25
recap purge --before 2026-11-01 # delete events, sessions and summaries older than a date
recap doctor                    # resolved source paths, DB status, collector state
recap config                    # effective configuration
```

Range commands (`week`, `timeline`, `reindex`, ranged `export`) run every collector **once** for the whole range, so GitLab/Claude/OpenCode are queried a single time. `week` and `standup` build their deterministic reports first and, when an LLM provider is connected, compose the human-language recap in one call each — the same collated-facts + evidence-preserving + deterministic-fallback model as `today` (with an 8000-token compose budget). Deterministic providers and `--no-llm` never call a model; `export` of a single day uses the LLM recap when enabled. `purge --before <date>` deletes activity strictly before local midnight of that date in the configured timezone.

Global flags: `--raw`, `--project <name>`, `--no-llm`, `--json`, `--verbose` (`-v`), `--since <date>`, `--until <date>`.

`--verbose` (`-v`) traces what happens while a report is generated, on **stderr only** (stdout stays the clean report; nothing extra is printed without the flag):

- **Pipeline trace** — `config:` (resolved config), `range:`, `collect:` per collector (events found, timings, failures/warnings), `claude_code:` (files scanned/parsed/skipped, events), `opencode:` (resolved DB path, read-only vs snapshot copy, events), `glab:` (each `glab api` endpoint called with host prefix, bytes returned, timing, errors — e.g. `glab: glab api events?after=…&before=…&per_page=100&page=1`, `glab: glab api projects/90700960`), `git:` (per repo: commits in window, dirty/clean/skipped status), `db:` (window/day loads, event upserts, session replacement with link counts, saved summaries), `infer:` (seed projects, inference assigned/unassigned counts + timing, session inheritance), `sessionize:` (session count and per-session project/events/time range), `summarize:`, `report:` (project/bullet counts for the day), plus command-specific lines for `week:`, `standup:`, `timeline:`, `reindex:`, `export:`.
- **LLM recap trace** — `llm: provider …`, `llm: compose: N project(s), M session(s) of facts …`, a token/cost line after every successful call (including repair retries), `llm: compose ok in X.XXs …`, or the exact fallback reason when a call fails. Example token line:
  `llm: tokens: 1,876 in · 412 out (cached 256, reasoning 0) · cost $0.000000 · Go allowance $0.000520 · billing go`
  (cost is what is charged to balance — 0 within Go limits; `Go allowance` is how much counted toward the Go plan's monthly limit; `list` appears when it differs; numbers come straight from the API `usage` block and are omitted if a provider does not send them).
- When no LLM is used it says why (`--no-llm`, deterministic, or disabled provider). Trace lines never contain prompt text, file contents, or secrets — only counts, paths, endpoints and timings.

`[summarizer] provider = "disabled"` switches to timeline-only output (no session summaries or report bullets).

**Optional LLM recap — OpenCode Go (M5):** summaries are deterministic by default. Add an OpenCode Go API key once and Recap hands the model the whole day's collated facts, so it writes the daily recap in human language itself:

```bash
recap llm connect                 # paste your key (hidden input; piped input works too)
recap llm status                  # provider, model, key source, Go usage meters (5h / weekly / monthly)
recap today                       # phrased summaries (deterministic text if anything fails)
recap today --no-llm              # force deterministic output for this run
recap today --verbose             # show LLM activity on stderr (provider, per-call timings, fallbacks)
recap llm disconnect              # remove the stored key, back to deterministic
```

- **Model:** `deepseek-v4.1-flash` by default (zero data retention, no training, Chat Completions). Change it by editing `[summarizer] model` in `~/.config/recap/config.toml`, or `recap llm connect --model <id>` on connect.
- **Key storage:** macOS Keychain (service `recap-opencode-go`), or `OPENCODE_API_KEY` in the environment; a `0600` key file in `~/.config/recap/` is used when Keychain is unavailable (`RECAP_KEYCHAIN_DISABLE=1` disables Keychain). The key never appears in config.toml, logs, or output.
- **How it's used:** the deterministic pipeline always runs first (sessions, summaries, evidence). With a provider enabled, Recap sends **one request per report** containing the collated facts per project — each session's `goal`/`outcome`, commit subjects, files touched, commands, GitLab activity, blockers, open questions, `discussion_only` flag, up to 4 top-level user prompt excerpts, last assistant reply excerpt and time range — and asks for the recap itself: 1–4 short standup-style bullets per project that group related commits/files into themes. Discussion and decision-only sessions (questions, research, plans with no commits or edits) are first-class recap content: their prompts and last reply are included so the model writes bullets for them even with zero commits, and the prompt instructions require decisions from the user to be captured explicitly. This applies to `today` (one day of facts), `week` (all sessions of the week grouped by project, with date per session, plus themes, recurring blockers and next-week items) and `standup` (yesterday + today sessions plus blockers). The model returns JSON bullets with the session IDs they came from; Recap validates the citations, attaches the matching session + event evidence IDs, and replaces the deterministic bullets with the composed ones. Anything the model leaves out or gets wrong falls back to deterministic text. Compose calls use an 8000-token output budget on OpenCode Go (3000 on local endpoints).
- **What is sent:** only those structured facts (per project: session ids, date/time ranges, goal/outcome text, a `discussion_only` flag, up to 4 top-level user prompt excerpts (redacted, ≤160 chars each), the last assistant reply excerpt (redacted, ≤400 chars), up to 12 commit subjects, up to 10 file basenames, up to 5 commands, up to 8 GitLab activity titles, blockers, questions; week/standup digests cap at 28 sessions per project). No raw transcripts, file contents, or event payloads. Requests use `User-Agent: recap/<version>` and `x-opencode-session` as OpenCode Go requires. Reasoning is disabled (`reasoning_effort: "none"`) so the model answers directly.
- **Fallback:** any failure (no key, 401/403, 429 limits, timeout, bad JSON twice) prints one `warning: llm: …` line and keeps the deterministic report; commands never fail because of the LLM. `--no-llm` skips the call entirely. `week --verbose` and `standup --verbose` print the same `llm:` compose lines on stderr (provider, digest size, timings, repair retries, fallback reason).
- **Config:** `[summarizer] provider = "opencode-go"` (or `"local"` for any OpenAI-compatible endpoint such as Ollama/LM Studio with `endpoint` + `model`), `endpoint`, `model`, optional `api_key_env`. `provider = "deterministic"` (default) never makes network calls.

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
6. A deterministic summarizer builds a structured session summary (`goal`, `outcome`, `project`, `files_touched`, `commands_run`, `open_questions`, `blockers`, `confidence`) and a daily report grouped by project (Completed / In progress / Loose ends). Every bullet carries the session and event IDs behind it. Discussion/decision-only sessions (no commits, file edits or tool activity — just questions, research, plans and choices) are first-class content: the deterministic summarizer uses the user's first prompt as the goal instead of the session title, appends a trailing user prompt (e.g. "let's go with X") to the outcome, and the LLM prompt rules require such sessions to be written up even with zero commits.

## Configuration

`~/.config/recap/config.toml` is created on first run (0600). Full reference:

```toml
[general]
# timezone = "Asia/Jakarta"        # IANA name; omit to use the system timezone
session_gap_minutes = 25           # new session after this much inactivity
merge_same_project_minutes = 10    # kept for forward compatibility
chrome_lookback_days = 14          # unused (Chrome collector deferred)

[collectors.claude_code]
enabled = true
# path = "~/.claude/projects"      # default: $CLAUDE_CONFIG_DIR/projects or ~/.claude/projects

[collectors.opencode]
enabled = true
# path = "~/.local/share/opencode/opencode.db"   # default: auto-detected

[collectors.gitlab]
enabled = false                    # opt-in: makes network calls via `glab api`
# host = "gitlab.com"              # omit for glab's default host; bare hostname only
# binary = "glab"

[collectors.git]
enabled = true
scan_roots = ["~/Code", "~/Projects"]

[collectors.chrome]
# Inert in this build (Chrome collector is deferred); kept for forward compatibility.
enabled = true
profile = "Default"
work_only = true
work_domains = ["github.com", "mail.google.com", "docs.google.com"]
exclude_domains = ["localhost", "127.0.0.1"]
work_hours_only = false

[summarizer]
provider = "deterministic"         # deterministic | disabled | opencode-go | local
endpoint = "https://opencode.ai/inference/go/openai/v1"
model = "deepseek-v4.1-flash"      # used when provider = "opencode-go"
fallback = "deterministic"
# api_key_env = "OPENCODE_API_KEY" # optional override of the env var holding the key
```

- `recap llm connect` patches `provider`, `endpoint`, `model` and `fallback` for you (comments in the rest of the file are preserved); `recap llm disconnect` sets `provider = "deterministic"`.
- Change the LLM model by editing `[summarizer] model` (read on every run) or with `recap llm connect --model <id>`.
- `provider = "disabled"` switches reports to a timeline-only view; `local` targets any OpenAI-compatible endpoint (`endpoint` + `model`, optional `api_key_env`, no Keychain use).
- `~/.config/recap/opencode-go.key` (0600) is only used when macOS Keychain is disabled/unavailable; `OPENCODE_API_KEY` in the environment takes precedence over both.

Environment overrides: `RECAP_CONFIG_DIR`, `RECAP_DATA_DIR` (isolated config/data dirs), `CLAUDE_CONFIG_DIR`, `OPENCODE_DB`, `XDG_DATA_HOME`, `RECAP_LOG` (log filter, default `warn`). Testing/self-host hooks: `RECAP_OPENCODE_GO_BASE` (alternate Go-compatible base URL), `RECAP_KEYCHAIN_DISABLE=1`.

## Privacy

- No network calls are made unless the opt-in GitLab collector is enabled (`[collectors.gitlab] enabled = true`) or an LLM phrasing provider is connected (`[summarizer] provider = "opencode-go" | "local"`).
- Recap reads only what it needs from each source:
  - Claude Code: only `user`/`assistant` transcript lines; `thinking` blocks, system prompts, tool definitions, and model parameters are ignored.
  - OpenCode: `project`, sessions, messages, and tool/text parts; credentials and other tables are never read.
  - Git: `git log` (metadata + changed files), `git status`, and the `origin` remote URL.
  - GitLab (opt-in): only your own activity events via `glab api` — no repository contents; the `glab` CLI supplies the credentials from its own keyring/config, Recap never stores tokens.
  - LLM phrasing (opt-in, OpenCode Go): only structured summaries (goal, outcome, project, session date/time, `discussion_only` flag, up to 4 top-level user prompt excerpts (redacted, ≤160 chars each) and the last assistant reply excerpt (redacted, ≤400 chars) so discussion/decision-only sessions are captured, short file/command lists, blockers, open questions; for today/week/standup composed recaps) are sent to `https://opencode.ai/inference/go`. No raw transcripts, payloads, or file contents. The API key is stored in macOS Keychain (or env / 0600 key file), never in config.toml or logs; `recap llm disconnect` removes it, `--no-llm` disables phrasing per run.
  - Chrome and Jira are not read at all in this build.
- Common secrets (API keys, tokens, bearer headers, passwords, URL credentials, private keys) are redacted from stored titles/payloads and from rendered output.
- Chrome history, cookies, passwords, form data, downloads, and private browsing are never touched.
- **What leaves the machine:** only two opt-in paths — (1) `glab api` calls to your GitLab host when `[collectors.gitlab] enabled = true`, sending only your own events feed request; (2) one HTTPS request per composed report to your configured LLM endpoint (`opencode.ai` for `opencode-go`, or your own `local` endpoint) with structured facts only. Nothing else is ever sent.
- **Data retention:** `recap purge --before <date>` deletes events, sessions and summaries older than that local date (printed counts; `--json` for scripts). Deleting `~/.local/share/recap/recap.db*` also resets everything; the DB is recreated on the next run.

## Development

```bash
make test                       # 351 tests: unit + end-to-end CLI integration (isolated temp HOME/env, mock LLM server)
cargo test --test cli           # CLI integration tests only
make check                      # cargo check (warning-free)
```

Layout: `src/collectors/{claude_code,opencode,gitlab,git}.rs`, `src/pipeline/{project,sessionize}.rs`, `src/summarize/{deterministic,llm}.rs`, `src/report/{daily,weekly}.rs`, `src/commands/*.rs`, `tests/cli.rs` + `tests/common/mod.rs`.

Design/status docs:

- `docs/plans/2026-12-25-recap-m1-m2-design.md` + `…-m1-m2.md` — foundation, collectors, inference, daily deterministic reports
- `docs/plans/2026-12-25-recap-m3-gitlab-design.md` + `…-m3-gitlab.md` — M3 (narrowed): GitLab via `glab`
- `docs/plans/2026-12-25-recap-m5-opencode-go-design.md` + `…-m5-opencode-go.md` — OpenCode Go LLM recap composition
- `docs/plans/2026-12-25-recap-m4-m6-design.md` — M4 (week/standup/export), M6 (purge), quality debt
- `docs/PRD-DELTA.md` — what was built vs. PRD v0.2 (M3 narrowed, Chrome/Jira/Lark deferred, config/privacy deltas, limitations)

## License

MIT — see [LICENSE](LICENSE).
