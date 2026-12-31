# PRD v0.2 → what was built (delta)

**Date:** 2026-12-25
**Scope:** Divergences between `PRD-Recap-v0.2` and the shipped M1–M6 implementation.

## Milestones

| Milestone | Status | What shipped |
|---|---|---|
| M1 — CLI, config, SQLite, Claude Code + Git collectors, deterministic summaries | ✅ | `today`/`day`/`timeline`/`projects`/`project`/`config`/`doctor`, owner-only SQLite store, evidence-backed deterministic daily reports. |
| M2 — OpenCode collector, project inference, sessionization, `--raw`/`--json` | ✅ | OpenCode legacy + v2 DB readers (read-only, snapshot fallback), PRD project scoring with session-level inheritance for ambient agent events, evidence expansion in plain/raw/JSON output. |
| M3 — GitLab (narrow) | ✅ (GitLab via `glab` only) | Push/MR/issue/comment/other activity through the local `glab` CLI. **Chrome history deferred; Jira deferred.** |
| M4 — Week, standup, export, timeline polish | ✅ | `week` (Mon–Sun default, `--since/--until`, `--project`, `--json`, `--raw`), `standup` (yesterday + today + blockers), `export` (markdown to stdout or `--output FILE`), timeline session lines with event/commit counts, single-pass range collection. (Note: week and standup now also compose via LLM — see the Blood rewrite appendix.) |
| M5 — Optional LLM recap | ✅ | OpenCode Go collated recap composition: deterministic pipeline runs first, one model call composes the human-language recap from structured session facts with validated citations and deterministic fallback (today/week/standup); `--no-llm`, `--verbose`, `recap llm connect/status/disconnect`. |
| M6 — Operations | ✅ | `doctor`, `reindex` (single range fetch, deterministic, idempotent), `purge --before DATE`, `export`, secret redaction on stored titles/payloads and rendered output. |

## Config deltas

- **`[collectors.gitlab]`** (new, opt-in): `enabled`, `host`, `binary` (default `glab`). Uses the existing `glab` login; Recap never stores GitLab tokens.
- **`[summarizer]`** (new): `provider` (`deterministic` default | `opencode-go` | `local` | `openai-compatible` | `disabled`), `endpoint` (default `https://opencode.ai/inference/go/openai/v1`), `model` (default `deepseek-v4.1-flash`), `fallback` (default `deterministic`), optional `api_key_env` (defaults to `OPENCODE_API_KEY` for `opencode-go`). The API key itself lives in the OS Keychain (or env / `0600` key file), never in `config.toml`.
- **`[collectors.chrome]`**: settings are parsed and preserved for forward compatibility but **inert** — Chrome history is not read in this build.

## Privacy summary

**Stays local (always):** Claude Code transcripts, OpenCode DB, git metadata, all derived events/sessions/summaries in `~/.local/share/recap/recap.db`. No network call is made by the default configuration.

**Leaves the machine only when explicitly enabled:**

- **GitLab** (`[collectors.gitlab] enabled = true`): `glab api events` calls to your GitLab host return your own activity events; no repository contents are fetched.
- **OpenCode Go / local LLM** (`[summarizer] provider = "opencode-go" | "local"`): only structured session facts (session ids, time ranges, goal/outcome text, commit subjects, file basenames, commands, GitLab activity titles, blockers, open questions) are sent. **No raw transcripts, prompts, file contents, or event payloads.** `--no-llm` disables the call per run; any failure falls back to deterministic output.

Secrets (API keys, tokens, bearer headers, passwords, URL credentials, private keys) are redacted before storage and rendering.

## Data retention

- Database: `~/.local/share/recap/recap.db` (WAL mode), file mode `0600`, directory `0700`.
- `recap purge --before YYYY-MM-DD`: cutoff is local midnight of that date in the configured timezone. Deletes, in one transaction: `events` with `started_at < cutoff` and their `session_events`; sessions that ended before the cutoff or have no events left (plus their orphaned `session_events`); and `summaries` with `period_end <= cutoff`. Idempotent; `--json` prints the deleted counts (`events`, `sessions`, `summaries`, `session_events`).
- No interactive confirmation: the explicit `--before` date is the confirmation.

## Known limitations

- Sessions are computed per day: an activity spanning local midnight is split into two sessions.
- GitLab-only work (no local repo) needs a project alias (`recap project alias`) to appear under a project; otherwise it stays unassigned.
- LLM usage is one call per composed daily report; weeks/standups remain deterministic, and `reindex` never calls the LLM.
- Range commands (`reindex`, `timeline`, and range week/standup/export) fetch GitLab once for the whole range instead of once per day.

## Blood rewrite (2026-12-31)

> This appendix supersedes earlier statements where they conflict: week and standup compose via LLM too; LLM requests include redacted prompt excerpts (up to 4, ≤160 chars) and the last assistant reply excerpt (≤400 chars) alongside structured facts; `provider` also accepts `openai-compatible`; GitHub and the 12 agent/IDE collectors read their own local stores; range commands collect GitHub as well as GitLab.

The implementation was rewritten in Blood 0.0.28 (pinned in `package.blood`); the last Rust commit is tagged `rust-final`. CLI, config path and SQLite schema are unchanged, so existing `~/.config/recap/config.toml` and `~/.local/share/recap/recap.db` carry over.

| Addition | What shipped |
|---|---|
| GitHub collector (`gh`, opt-in) | Events-only mirror of GitLab: authenticated `gh api /user/events` (private included, paginated, window-filtered) + parallel `gh api repos/<full_name>` lookups (4 workers, cached, sorted fallbacks); `github_push`/`github_pr`/`github_review`/`github_issue`/`github_issue_comment`/`github_create`/`github_delete`/`github_release`; `[collectors.github]` (`enabled=false` default, `host`, `binary`); `doctor` section; origin remotes of any host are learned as project aliases. |
| Agent/IDE collectors | 12 local-only collectors (enabled by default, quiet skip when store absent, optional `path`): Copilot CLI, VS Code Copilot Chat, Cursor, Windsurf, Claude Desktop, Codex CLI, Gemini CLI, Aider, Cline/Roo/Kilo, Continue, Amp, Zed. Tier 1 validated on real local stores; Tier 2 from documented formats + fixtures. JetBrains AI/Junie excluded (no reliable structured local history). |
| Generic LLM providers | Any OpenAI-compatible Chat Completions endpoint connects with just an endpoint URL and an API key: `recap llm connect` prompts endpoint (Enter = OpenCode Go) + key (hidden/`--key-stdin`), discovers models from `GET {base}/models` (single → auto, several → numbered picker, `--model` skips, missing `/models` prompts for an id), validates with a tiny chat call and saves provider/endpoint/model without the key. Per-endpoint key store: `RECAP_LLM_API_KEY` → legacy OpenCode Go env/`recap-opencode-go` Keychain/`opencode-go.key` → Keychain `recap-llm-<host>-<hash8>` → `~/.config/recap/llm-keys/<slug>.key` (0600). Generic requests send portable `model`/`messages`/`max_tokens` (auto-retry with `max_completion_tokens` when rejected), parse string or content-parts replies, and show usage/cost only when the API returns it. OpenCode Go remains the default preset (`reasoning_effort: "none"`, session header, Go usage/allowance line, 8000-token compose budget; 3000 for local endpoints). |
| Concurrency | All 16 agent collectors (Claude Code, OpenCode, GitLab, GitHub + 12 agent/IDE) run concurrently; results are applied in fixed order. GitLab/GitHub project lookups run 4-wide; git repo scans run 8-wide. |
| Toolchain notes | Blood 0.0.28 requires Clang 17+ for linking (`BLOOD_CC` = Xcode clang); `sql`/`sql.sqlite` typed layer for storage; `http.ClientFetch` + AWS-LC TLS for HTTPS; secret redaction is hand-written (no regex). See `docs/plans/m0-spike-*.md` and `AGENTS.md`. |

- **Git author filter (Blood):** `git_commit` events include only commits whose author matches the repository's configured git identity (`user.email`, else `user.name`); commits by other authors in the same window (upstream/colleague commits in shared or cloned repos) are ignored, and `git_status` snapshots follow the same "my work" rule.
