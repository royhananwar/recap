# Recap

Reconstruct your workday from tools you already use. Recap reads local AI coding-agent and IDE sessions (Claude Code, OpenCode, GitHub Copilot CLI/Chat, Cursor, Windsurf, Claude Desktop, Codex CLI, Gemini CLI, Aider, Cline/Roo/Kilo, Continue, Amp, Zed), Git activity, and (opt-in) GitHub and GitLab activity, groups everything into work sessions, infers projects, and generates concise, evidence-backed daily, weekly and standup summaries — local-first by default, no API key needed, no LLM required.

**Status (0.x):** validated on macOS 15+ (Apple Silicon) only. Recap is written in Blood 0.0.28, which is early pre-alpha and pinned in `package.blood` — expect occasional toolchain rough edges and breaking upstream changes. Tier 1 collectors (Claude Code, OpenCode, Copilot CLI/Chat, Cursor, Windsurf, Claude Desktop) are validated against real stores; Tier 2 collectors (Codex, Gemini, Aider, Cline/Roo/Kilo, Continue, Amp, Zed) are built from documented formats and fixture-tested only. See [SECURITY.md](SECURITY.md) and [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md).

**This build is the Blood rewrite.** The CLI, store, collectors, pipeline, reports and LLM layer are written in [Blood](https://github.com/anomalyco/blood) 0.0.28 (pinned in `package.blood`) and compile to a single native binary. It keeps the same CLI surface, config path (`~/.config/recap/config.toml`) and SQLite schema as the previous Rust implementation, so existing history and configuration carry over unchanged. The last Rust commit is tagged `rust-final`.

New in this rewrite: a GitHub (`gh`) collector, twelve local agent/IDE collectors, and a provider-agnostic OpenAI-compatible LLM layer — connect any endpoint with an endpoint URL and an API key, not just OpenCode Go.

## Install

**Requirements:** macOS 15+ on Apple Silicon, Xcode Command Line Tools (git + make), the Blood toolchain 0.0.28, and a Clang 17+ C compiler for linking (Xcode's clang; CommandLineTools clang 16 cannot link some Blood 0.0.28 code). Optional: [`glab`](https://gitlab.com/gitlab-org/cli) for GitLab activity, [`gh`](https://cli.github.com) for GitHub activity.

```bash
# 1. Blood toolchain (installs to ~/.blood)
curl -fsSL https://blood-lang.org/install.sh | sh
export PATH="$HOME/.blood/bin:$PATH"

# 2. Get Recap
git clone https://github.com/royhananwar/recap.git && cd recap
# or: gh repo clone royhananwar/recap

# 3. Build + install to ~/.local/bin/recap (no sudo needed)
make install
recap --version
recap doctor
```

`make install` runs `./install.sh`: it builds with `blood build recap.main -o target/recap` and installs the binary with mode `0755` into `~/.local/bin`. The installer checks for the Blood toolchain (`~/.blood/bin/blood` or `$PATH`) and sets `BLOOD_CC` to Xcode's clang 17 when available. If linking fails with an undefined `_inline-asm` symbol, export `BLOOD_CC` to a Clang 17+ and rebuild:

```bash
export BLOOD_CC=/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/clang
make install
```

To install elsewhere:

```bash
make install INSTALL_DIR=/usr/local/bin     # any directory on your PATH
./install.sh --prefix /path/to/bin          # or call the script directly
```

Update later with `git pull && make install`. Remove with:

```bash
make uninstall                              # removes the binary only
make uninstall UNINSTALL_ARGS=--purge       # also deletes ~/.config/recap and ~/.local/share/recap
```

`make build`, `make test`, `make check` and `make lint` wrap the Blood commands.

## Try it on a work laptop

A complete first-run path on a fresh macOS machine (nothing leaves the laptop unless you enable GitHub/GitLab or connect an LLM — see [Privacy](#privacy)):

```bash
# 1. Tools
xcode-select --install                       # or install full Xcode for its Clang 17+
curl -fsSL https://blood-lang.org/install.sh | sh
export PATH="$HOME/.blood/bin:$PATH"     # if link fails with _inline-asm: export BLOOD_CC=<clang17+ path>

# 2. Optional network collectors: GitLab + GitHub via your existing CLI logins
brew install glab && glab auth login         # use `--hostname gitlab.company.com` for self-hosted
brew install gh && gh auth login              # GitHub events (including private repos) via your login
# then enable them in ~/.config/recap/config.toml:
#   [collectors.gitlab] enabled = true
#   [collectors.github] enabled = true

# 3. Get Recap and install
git clone https://github.com/royhananwar/recap.git && cd recap
make install                                 # → ~/.local/bin/recap
export PATH="$HOME/.local/bin:$PATH"         # add to ~/.zshrc if not already there

# 4. Check what Recap can see
recap doctor                                 # config, DB, collectors, binaries, LLM key source

# 5. Optional: let an LLM write the human-language recaps
recap llm connect                            # endpoint (default OpenCode Go) + API key; model is auto-discovered

# 6. First collection + report
recap reindex --since 2026-12-01             # one collector pass for the range
recap today                                  # today's report; try `recap today --raw`, `--json`, `--verbose`, `--no-llm`
recap week                                   # weekly report: themes, outcomes, recurring blockers, next week
recap standup                                # yesterday / today / blockers
```

### Work-laptop checklist

- **`recap doctor` first.** It prints the resolved paths for every collector, plus the DB path, collector state and events per source. Missing sources are reported there and never break a run — collectors that fail become `warning:` lines on stderr; absent agent/IDE stores are a quiet skip.
- **Agent/IDE collectors are on by default** (local reads only) and each accepts an optional `path` override in `[collectors.<name>]`: `copilot` (`~/.copilot/session-state`), `copilot_chat` (VS Code `workspaceStorage/*/chatSessions` + `globalStorage/github.copilot-chat`), `cursor` (`~/.cursor` + Cursor `state.vscdb`), `windsurf` (Windsurf `state.vscdb`), `claude_desktop` (`~/Library/Application Support/Claude/local-agent-mode-sessions`), `codex` (`~/.codex`), `gemini` (`~/.gemini`), `aider` (`~/.aider.*`), `cline` (Cline/Roo Code/Kilo Code tasks in VS Code-family storage), `continue` (`~/.continue`), `amp` (`~/.local/share/amp`), `zed` (Zed threads). Stores that do not exist are skipped.
- **Claude Code data** lives at `$CLAUDE_CONFIG_DIR/projects` when set, otherwise `~/.claude/projects`.
- **OpenCode data** is auto-detected from `$OPENCODE_DB`, config path, `$XDG_DATA_HOME/opencode/opencode.db`, `~/.local/share/opencode/opencode.db`, and macOS Application Support locations.
- **Repos:** put your work code under `~/Code`, `~/Projects` (defaults) or set `[collectors.git] scan_roots = ["~/work", …]`. Repos are only scanned for commits in the window; untouched dirty repos are not reported.
- **GitHub:** set `[collectors.github] enabled = true`. Recap calls `gh api /user/events` (your authenticated events, private repos included) and `gh api repos/<full_name>` for metadata — it never stores tokens or reads repository contents. Self-hosted: `gh auth login --hostname ghe.example.com` and `[collectors.github] host = "ghe.example.com"`.
- **GitLab:** set `[collectors.gitlab] enabled = true` (and `host` for self-hosted). Uses `glab api events` + `glab api projects/<id>`.
- **LLM providers:** `recap llm connect` asks for an endpoint (press Enter for OpenCode Go, or paste any OpenAI-compatible base/full URL) and an API key, then discovers models from `GET {base}/models` and lets you pick one. See [LLM providers](#llm-providers) below.
- **Timezone:** set `[general] timezone = "Asia/Jakarta"` (any IANA name) if the laptop's system timezone isn't the one your workday should be grouped in. Reports use local days in that zone.
- **Company policy on AI/network:** with the default config (`provider = "deterministic"`, `github.enabled = false`, `gitlab.enabled = false`) Recap makes **zero network calls**. `--no-llm` forces deterministic output on any run; `recap llm disconnect` removes the stored key and resets the provider to deterministic. For a fully local model use any OpenAI-compatible endpoint such as Ollama (`endpoint = "http://localhost:11434/v1"`, `model = "…"`).
- **Data stays in your user account:** config `~/.config/recap/config.toml`, database `~/.local/share/recap/recap.db` (owner-only permissions, WAL). `recap purge --before <date>` deletes older activity; `make uninstall UNINSTALL_ARGS=--purge` removes everything.
- **If a report looks empty:** run `recap doctor`, confirm the day/timezone, make sure the tools were actually used that day, and try `recap reindex --since <date>` to backfill.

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

recap reindex                   # rebuild the last 30 days (idempotent; one collector pass)
recap reindex --since 2026-12-01 --until 2026-12-25
recap purge --before 2026-11-01 # delete events, sessions and summaries older than a date
recap doctor                    # resolved source paths, DB status, collector state
recap config                    # effective configuration as TOML

recap llm connect               # endpoint + API key → discover and pick a model
recap llm connect --model gpt-x --endpoint https://api.example.com/v1
recap llm status                # provider, endpoint host, model, key source
recap llm disconnect            # remove the stored key and reset provider to deterministic
```

Range commands (`week`, `timeline`, `reindex`, ranged `export`) run every collector **once** for the whole range. `week` and `standup` build their deterministic reports first and, when an LLM provider is connected, compose the human-language recap in one call each — the same collated-facts + evidence-preserving + deterministic-fallback model as `today` (with an 8000-token compose budget on OpenCode Go / 3000 on local endpoints). Deterministic providers and `--no-llm` never call a model. `purge --before <date>` deletes activity strictly before local midnight of that date in the configured timezone.

Global flags: `--raw`, `--project <name>`, `--no-llm`, `--json`, `--verbose` (`-v`), `--since <date>`, `--until <date>`.

### Verbose trace

`--verbose` (`-v`) traces what happens while a report is generated, on **stderr only** (stdout stays the clean report; nothing extra is printed without the flag):

- **Pipeline trace** — `config:`, `range:`, `collect:` per collector (events, warnings, failures, timings), `claude_code:`, `opencode:`, `glab:` (each `glab api` endpoint, bytes, timing, errors), `gh:` (each `gh api` endpoint, bytes, timing, errors; `gh: events: …`, `gh: repos: …`), one trace prefix per agent collector (`copilot:`, `copilot_chat:`, `cursor:`, `windsurf:`, `claude_desktop:`, `codex:`, `gemini:`, `aider:`, `cline:`, `continue:`, `amp:`, `zed:` — store paths, session/event counts, quiet "store not found"), `git:` (candidate repos, per-repo commits + clean/dirty/skipped), `db:` (loads, upserts, session replacement, saved summaries), `infer:` (seed projects, assigned/unassigned, session inheritance), `sessionize:` (session count + per-session project/events/time range), `summarize:`, `report:`, plus `week:`, `standup:`, `timeline:`, `reindex:`, `export:` lines. Concurrent collectors produce one `collect: agent collectors ran concurrently (N enabled) (Xs)` line.
- **LLM recap trace** — `llm: provider …`, `llm: compose: N project(s), M session(s) of facts …`, a token/cost line after every successful call (including repair retries), `llm: compose ok in X.XXs …`, or the exact fallback reason when a call fails. Example token line:
  `llm: tokens: 1,876 in · 412 out (cached 256, reasoning 0) · cost $0.000000 · Go allowance $0.000520 · billing go`
  (cost is what is charged to balance — 0 within Go limits; `Go allowance` is how much counted toward the Go plan's monthly limit; `list` appears when it differs; generic OpenAI-compatible providers show the token segments only when the API returns usage, and cost only when returned).
- When no LLM is used it says why (`--no-llm`, deterministic, or disabled provider). Trace lines never contain prompt text, file contents, or secrets — only counts, paths, endpoints and timings.

`[summarizer] provider = "disabled"` switches to timeline-only output: one `- HH:MM Project: goal` line per session and no normal session summaries/project sections.

## LLM providers

Summaries are deterministic by default. Recap can send the whole day's (or week's / standup's) collated facts to **any OpenAI-compatible Chat Completions API** and let the model write the human-language recap. OpenCode Go is simply the default preset. You only need an endpoint and an API key.

```bash
recap llm connect       # 1) endpoint (Enter = OpenCode Go; or https://host/v1) 2) API key 3) pick a model
recap llm status        # provider, endpoint host, model, key source (never the key)
recap today             # phrased recap; deterministic text if anything fails
recap today --no-llm    # force deterministic output for this run
recap today --verbose   # LLM activity on stderr (provider, timings, tokens/cost, fallbacks)
recap llm disconnect    # remove the stored key and set provider = "deterministic"
```

- **Connect flow:** `recap llm connect` prompts for an endpoint (default OpenCode Go `https://opencode.ai/inference/go/openai/v1`; a base like `https://api.example.com/v1` or a full `…/chat/completions` URL both work), then the API key (hidden input; piped via `--key-stdin` works too), then calls the model-list endpoint (`GET {base}/models`; for the OpenCode Go preset `GET {go-root}/v1/models`, falling back to the other on 404): a single model is selected automatically, OpenCode Go auto-selects `deepseek-v4.1-flash` when offered, several models on a custom endpoint show a numbered picker, `--model <id>` skips the picker, and a server without `/models` (404, empty or malformed list) prompts for a model id. The chosen model is validated with a tiny chat call and saved to `[summarizer]` (`provider`, `endpoint`, `model`); the key is never written to config.
- **OpenCode Go preset:** default `deepseek-v4.1-flash`, `reasoning_effort: "none"`, `User-Agent: recap/0.1.0`, `x-opencode-session`, 8000-token compose budget, and Go usage parsing (`cost`, `Go allowance`, `list`, `billing`).
- **Generic endpoints (OpenAI, OpenRouter, Groq, DeepSeek, Mistral, Together, Ollama, LM Studio, vLLM, gateways):** Recap sends the portable Chat Completions body (`model`, `messages`, `max_tokens`) with `Authorization: Bearer <key>`; if a server rejects `max_tokens` in favour of `max_completion_tokens`, Recap retries once with that field. Content may be a string or content-parts array; standard OpenAI usage fields are parsed and shown when present. Compose budget is 3000 tokens on local endpoints.
- **Key storage per endpoint (in order):** `RECAP_LLM_API_KEY` in the environment; configured `[summarizer] api_key_env` (any provider); `OPENCODE_API_KEY` (OpenCode Go preset / legacy Go endpoints only); macOS Keychain (service `recap-opencode-go` for the preset; `recap-llm-<host>-<hash8>` for custom endpoints); then a `0600` file in a `0700` directory (`~/.config/recap/opencode-go.key` for the preset, `~/.config/recap/llm-keys/<slug>.key` otherwise). Existing OpenCode Go keys keep working with zero reconfiguration. `RECAP_KEYCHAIN_DISABLE=1` disables Keychain.
- **How it's used:** the deterministic pipeline always runs first (sessions, summaries, evidence). With a provider enabled, Recap sends **one request per report** containing the collated facts per project — each session's `goal`/`outcome`, commit subjects, files touched, commands, GitLab/GitHub activity, blockers, open questions, `discussion_only` flag, up to 4 top-level user prompt excerpts, last assistant reply excerpt and time range — and asks for the recap: 1–4 short standup-style bullets per project that group related commits/files into themes. Discussion and decision-only sessions (questions, research, plans with no commits or edits) are first-class recap content: their prompts and last reply are included so the model writes bullets for them even with zero commits, and the prompt requires decisions from the user to be captured explicitly. The model returns JSON bullets with the session IDs they came from; Recap validates the citations, attaches the matching session + event evidence IDs, and replaces the deterministic bullets with the composed ones. Anything the model leaves out or gets wrong falls back to deterministic text. This applies to `today`, `week` (plus themes, recurring blockers, next-week items) and `standup` (yesterday + today + blockers).
- **What is sent:** only those structured facts (per project: session ids, date/time ranges, goal/outcome text, a `discussion_only` flag, up to 4 top-level user prompt excerpts (redacted, ≤160 chars each), the last assistant reply excerpt (redacted, ≤400 chars), up to 12 commit subjects, up to 10 file basenames, up to 5 commands, up to 8 GitHub/GitLab activity titles, blockers, questions; week/standup digests cap at 28 sessions per project). No raw transcripts, file contents, or event payloads. Requests use `User-Agent: recap/<version>` (`x-opencode-session` on OpenCode Go). Reasoning is disabled on OpenCode Go (`reasoning_effort: "none"`) so the model answers directly.
- **Fallback:** any failure (no key, 401/403, 404 wrong path, 429 limits, timeout, bad JSON twice) prints one `warning: llm: …` line and keeps the deterministic report; commands never fail because of the LLM.
- **Config:** `[summarizer] provider = "opencode-go"` (preset) or `"local"` / `"openai-compatible"` (any endpoint), `endpoint`, `model`, `fallback`, optional `api_key_env`. `"deterministic"` (default) never makes network calls.

## GitHub and GitLab

**GitHub** (`gh`, opt-in — network calls): `[collectors.github] enabled = true`. Recap calls `gh api /user/events` (your authenticated events feed, paginated; private-repo activity included) and `gh api repos/<full_name>` (parallel lookups, cached, 4 workers) to produce `github_push`, `github_pr`, `github_review`, `github_issue`, `github_issue_comment`, `github_create`, `github_delete` and `github_release` events, shown as `GitHub: …` bullets under each project. Repo name → project matching uses the `owner/repo` path (also learned from a GitHub `origin` remote), or any manual `recap project alias`. `recap doctor` shows the resolved `gh` binary, version, host and auth hint.

```toml
[collectors.github]
enabled = true
# host = "github.com"   # omit to use gh's default host; bare hostname only
# binary = "gh"
```

**GitLab** (`glab`, opt-in — network calls): `[collectors.gitlab] enabled = true`. Uses `glab api events` + `glab api projects/<id>` (parallel lookups, 4 workers) to produce `gitlab_push`, `gitlab_mr`, `gitlab_issue`, `gitlab_comment` and `gitlab_other` events (`GitLab: …` bullets). Projects are matched via the repo's `origin` remote path (learned as an alias, e.g. `acme/ledgerly`) or manual aliases.

```toml
[collectors.gitlab]
enabled = true
# host = "gitlab.com"   # omit to use glab's default host
# binary = "glab"
```

Chrome history and Jira are not part of this build (Chrome is deferred; Jira needs further design).

## Agent and IDE collectors

All local-only and enabled by default; missing stores are skipped quietly. Each reads its app's own history store read-only (SQLite stores are snapshot-copied when locked) and emits normalized events (`prompt`, `assistant_text`, `file_read`, `file_write`, `command`, `tool_call`/`tool_error`) with the native session id preserved, so sessions map to real chats.

| Collector (`[collectors.<name>]`) | Default store (macOS) | Validated on real data |
|---|---|---|
| `claude_code` | `~/.claude/projects/**/*.jsonl` (or `$CLAUDE_CONFIG_DIR/projects`) | yes |
| `opencode` | `~/.local/share/opencode/opencode.db` (or `$OPENCODE_DB`, XDG, Application Support) — v2 + legacy schemas | yes |
| `copilot` | `~/.copilot/session-state/<uuid>/` (GitHub Copilot CLI) | yes |
| `copilot_chat` | `~/Library/Application Support/{Code,Code - Insiders,VSCodium,Cursor,Windsurf}/User/workspaceStorage/*/chatSessions/*.json` + `globalStorage/github.copilot-chat/session-store.db` | yes |
| `cursor` | `~/.cursor` (projects, ai-tracking DB) + Cursor `User/{workspaceStorage,globalStorage}/state.vscdb` | yes |
| `windsurf` | `~/Library/Application Support/Windsurf/User/**/state.vscdb` | yes |
| `claude_desktop` | `~/Library/Application Support/Claude/local-agent-mode-sessions` | yes |
| `codex` | `~/.codex/sessions/**/*.jsonl` + `history.jsonl` | fixture |
| `gemini` | `~/.gemini/tmp/*/chats/*.json` | fixture |
| `aider` | `~/.aider.chat.history.md`, `~/.aider.input.history` | fixture |
| `cline` | VS Code-family `globalStorage/{saoudrizwan.claude-dev,rooveterinaryinc.roo-cline,kilocode.kilo-code}/tasks/<id>/…` across Code/Code - Insiders/Cursor/Windsurf/VSCodium | fixture |
| `continue` | `~/.continue/sessions/*.json` | fixture |
| `amp` | `~/.local/share/amp/threads/*.json` | fixture |
| `zed` | `~/Library/Application Support/Zed/threads/threads.db` | fixture |

Each section accepts `enabled = false` and an optional `path = "…"` overrides the store root. JetBrains AI/Junie are not collected (no reliable structured local history).

## How it works

1. A command computes a UTC window for the requested local day(s) in the configured timezone.
2. Enabled collectors read history for that window **concurrently** (failures isolated; results applied in a fixed order so output stays deterministic):
   - **Claude Code** — JSONL transcripts under `$CLAUDE_CONFIG_DIR/projects` (default `~/.claude/projects`), including `<session>/subagents/*.jsonl`. Prompts, assistant text excerpts, tool calls (read/edit/command/other), failed tool results.
   - **OpenCode** — the SQLite DB (auto-detected). Opens read-only and falls back to a temp snapshot copy when locked. Supports both the legacy (`session`/`message`/`part`) and v2 (`session_v2`/`session_message`/`session_part`) schemas.
   - **Agent/IDE collectors** — Copilot CLI/Chat, Cursor, Windsurf, Claude Desktop, Codex, Gemini, Aider, Cline/Roo/Kilo, Continue, Amp, Zed (see table above).
   - **Git** — repositories of projects touched in the window plus repos under `scan_roots` (parallel per-repo scans). Only commits **authored by you** are collected: each repo's `git config user.email` (falling back to `user.name`, then the global identity) is matched against the commit author, so upstream/colleague commits in cloned or shared repositories are ignored. Commits in the window (`git_commit`); a dirty-tree snapshot (`git_status`) is emitted only for repos you actually touched in the window or that have your commits in the window, and only when the requested day contains the present (historical days never get a fabricated snapshot). Linked worktrees collapse into the main repository.
   - **GitHub** (opt-in) — `gh api` events feed for the window: pushes, pull requests, reviews, issues, comments, create/delete, releases; repo metadata lookups in parallel.
   - **GitLab** (opt-in) — `glab api` events feed for the window: pushes, merge requests, issues, comments and other project activity; project lookups in parallel.
3. Events are stored in SQLite (`~/.local/share/recap/recap.db`, WAL mode, owner-only permissions) with deterministic IDs, so re-running never duplicates anything.
4. Projects are seeded from git roots, agent working directories, and `scan_roots`; each repo's `origin` remote path is learned as an alias. Events are scored against projects using the PRD weights (cwd/project folder 5, git root 5, GitLab project path 5, git remote 4, edited file 4, branch 3, title 3, search query 2, doc domain 1). Confidence is `top / (top + runner_up)`; events are assigned only at ≥ 0.6.
5. Events are grouped into sessions per project (new session after `session_gap_minutes` of inactivity, default 25).
6. A deterministic summarizer builds a structured session summary (`goal`, `outcome`, `project`, `files_touched`, `commands_run`, `open_questions`, `blockers`, `confidence`) and a daily report grouped by project (Completed / In progress / Loose ends). Every bullet carries the session and event IDs behind it. Discussion/decision-only sessions (no commits, file edits or tool activity — just questions, research, plans and choices) are first-class content: the deterministic summarizer uses the user's first prompt as the goal instead of the session title, appends a trailing user prompt (e.g. "let's go with X") to the outcome, and the LLM prompt rules require such sessions to be written up even with zero commits.
7. When a provider is connected (and `--no-llm` is not set), the collated facts are sent in one call and the validated bullets replace the deterministic text; any failure keeps the deterministic report.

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

[collectors.github]
enabled = false                    # opt-in: makes network calls via `gh api`
# host = "github.com"              # omit for gh's default host; bare hostname only
# binary = "gh"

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

# Agent/IDE collectors (local-only, on by default; optional `path` overrides the store root)
[collectors.copilot]       # GitHub Copilot CLI (~/.copilot/session-state)
enabled = true
[collectors.copilot_chat]  # VS Code Copilot Chat (chatSessions JSON)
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
[collectors.cline]         # Cline + Roo Code + Kilo Code
enabled = true
[collectors.continue]
enabled = true
[collectors.amp]
enabled = true
[collectors.zed]
enabled = true

[summarizer]
provider = "deterministic"         # deterministic | disabled | opencode-go | local | openai-compatible
endpoint = "https://opencode.ai/inference/go/openai/v1"
model = "deepseek-v4.1-flash"      # OpenCode Go default; any model id for custom endpoints
fallback = "deterministic"
# api_key_env = "OPENCODE_API_KEY" # optional override of the env var holding the key
```

- `recap llm connect` patches `provider`, `endpoint`, `model` and `fallback` for you (comments in the rest of the file are preserved); `recap llm disconnect` removes the stored key for that endpoint and sets `provider = "deterministic"`.
- For a custom endpoint set `endpoint` to its base or full `/chat/completions` URL, `model` to the model id, and `provider = "local"` (or `"openai-compatible"`); `recap llm connect` does this interactively.
- `provider = "disabled"` switches reports to a timeline-only view.
- `~/.config/recap/opencode-go.key` (0600) is only used when macOS Keychain is disabled/unavailable; `OPENCODE_API_KEY` (or `RECAP_LLM_API_KEY`) in the environment takes precedence.

Environment overrides: `RECAP_CONFIG_DIR`, `RECAP_DATA_DIR` (isolated config/data dirs), `CLAUDE_CONFIG_DIR`, `OPENCODE_DB`, `XDG_DATA_HOME`. Testing/self-host hooks: `RECAP_OPENCODE_GO_BASE` (alternate Go-compatible base URL), `RECAP_LLM_API_KEY`, `RECAP_KEYCHAIN_DISABLE=1`; `RECAP_SKIP_DOCTOR=1` makes `install.sh` skip its final `recap doctor`.

## Privacy

- No network calls are made unless the opt-in GitHub/GitLab collectors are enabled (`[collectors.github] enabled = true`, `[collectors.gitlab] enabled = true`) or an LLM provider is connected (`[summarizer] provider = "opencode-go" | "local" | "openai-compatible"`).
- Recap reads only what it needs from each source:
  - **Claude Code:** only `user`/`assistant` transcript lines; `thinking` blocks, system prompts, tool definitions, and model parameters are ignored.
  - **OpenCode:** `project`, sessions, messages, and tool/text parts; credentials and other tables are never read.
  - **Agent/IDE collectors:** only the conversation/session history of each app (prompts, replies, tool calls, file paths/commands in them); stores are opened read-only or copied to a temp snapshot first; app caches, credentials and unrelated data are never read.
  - **Git:** `git log` (metadata + changed files), `git status`, and the `origin` remote URL.
  - **GitHub (opt-in):** only your own events via `gh api /user/events` and repo metadata via `gh api repos/<full_name>` — no repository contents; the `gh` CLI supplies credentials from its own keyring/config, Recap never stores tokens.
  - **GitLab (opt-in):** only your own activity events via `glab api` — no repository contents; the `glab` CLI supplies the credentials, Recap never stores tokens.
  - **LLM (opt-in):** only structured summaries (goal, outcome, project, session date/time, `discussion_only` flag, up to 4 top-level user prompt excerpts (redacted, ≤160 chars each) and the last assistant reply excerpt (redacted, ≤400 chars) so discussion/decision-only sessions are captured, short file/command lists, blockers, open questions; for today/week/standup composed recaps) are sent to your configured endpoint. No raw transcripts, payloads, or file contents. API keys are stored in macOS Keychain (or env / 0600 key file), never in config.toml or logs; `recap llm disconnect` removes the key for the configured endpoint and resets the provider to deterministic; `--no-llm` disables LLM calls per run.
  - Chrome and Jira are not read at all in this build.
- Common secrets (API keys, tokens, bearer headers, passwords, URL credentials, private keys) are redacted from stored titles/payloads and from rendered output.
- Chrome history, cookies, passwords, form data, downloads, and private browsing are never touched.
- **What leaves the machine:** only three opt-in paths — (1) `gh api` calls to GitHub when `[collectors.github] enabled = true`; (2) `glab api` calls to your GitLab host when `[collectors.gitlab] enabled = true`; (3) one HTTPS request per composed report to your configured LLM endpoint with structured facts only. Nothing else is ever sent.
- **Data retention:** `recap purge --before <date>` deletes events, sessions and summaries older than that local date (printed counts; `--json` for scripts). Deleting `~/.local/share/recap/recap.db*` also resets everything; the DB is recreated on the next run.

## Development

This repository is a Blood package (`package.blood`, pinned to toolchain 0.0.28). Apple clang 16 from CommandLineTools cannot link some generated code (`_inline-asm`); use Xcode's clang 17 via `BLOOD_CC`:

```bash
export PATH="$HOME/.blood/bin:$PATH"
export BLOOD_CC=/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/clang
make test                       # blood test (unit + fixture + shim tests; 400+ tests)
make check                      # blood check
make lint                       # blood lint
make build                      # blood build recap.main -o target/recap
```

Blood ground rules discovered in the M0 spikes live in `docs/plans/m0-spike-*.md` and `AGENTS.md` (use the typed `sql`/`sql.sqlite` layer for the DB, `http.ClientFetch` for HTTPS, avoid `regex.Matcher` in native paths, names are package-wide, no `let mut`). The Rust implementation is preserved permanently at tag `rust-final`; recover it with `git worktree add ../recap-rust rust-final` (then `cargo build --release --locked` there).

Layout: `src/collectors/*.blood` (Claude Code, OpenCode, Git, GitLab, GitHub, Copilot CLI/Chat, Cline, Cursor, Windsurf, Claude Desktop, Codex, Gemini, Aider, Continue, Amp, Zed), `src/pipeline/{project,sessionize}.blood`, `src/summarize/{deterministic,llm,compose}.blood`, `src/report/{daily,weekly,standup}.blood`, `src/commands/*.blood`, `src/{main,cli,config,db,models,trace,util}.blood`, module test files (`*_tests.blood`, covering db, collectors, pipeline, summarize, reports, CLI parser and commands helpers), `spikes/` (M0 proof code, excluded from compilation), `tests/shims/` + `tests/fixtures/`, `scripts/parity.sh` (Rust↔Blood parity harness).

Design/status docs:

- `docs/plans/2026-12-31-recap-blood-rewrite.md` — Blood rewrite design + M0–M7 implementation plan (GitHub, all agent collectors, generic LLM layer)
- `docs/plans/m0-spike-{bsqlite,http,concurrency}.md` — toolchain proofs and gotchas
- `docs/plans/2026-12-25-recap-m1-m2-design.md` + `…-m1-m2.md` — original foundation, collectors, inference, daily deterministic reports
- `docs/plans/2026-12-25-recap-m3-gitlab-design.md` + `…-m3-gitlab.md` — GitLab via `glab`
- `docs/plans/2026-12-25-recap-m5-opencode-go-design.md` + `…-m5-opencode-go.md` — OpenCode Go LLM recap composition
- `docs/plans/2026-12-25-recap-m4-m6-design.md` — week/standup/export, purge, quality debt
- `docs/PRD-DELTA.md` — what was built vs. PRD v0.2 (M3 narrowed, Chrome/Jira deferred, config/privacy deltas, limitations, Blood rewrite appendix)

## Contributing

Issues and pull requests are welcome. See [CONTRIBUTING.md](CONTRIBUTING.md) for the development setup (Blood 0.0.28 + Clang 17 `BLOOD_CC`), test commands and the Rust↔Blood parity harness, and [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md). Please report security issues privately as described in [SECURITY.md](SECURITY.md) rather than opening a public issue.

## License

MIT — see [LICENSE](LICENSE).
