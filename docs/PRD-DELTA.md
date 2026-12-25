# PRD v0.2 → what was built (delta)

**Date:** 2026-12-25
**Scope:** Divergences between `PRD-Recap-v0.2` and the shipped M1–M6 implementation.

## Milestones

| Milestone | Status | What shipped |
|---|---|---|
| M1 — CLI, config, SQLite, Claude Code + Git collectors, deterministic summaries | ✅ | `today`/`day`/`timeline`/`projects`/`project`/`config`/`doctor`, owner-only SQLite store, evidence-backed deterministic daily reports. |
| M2 — OpenCode collector, project inference, sessionization, `--raw`/`--json` | ✅ | OpenCode legacy + v2 DB readers (read-only, snapshot fallback), PRD project scoring with session-level inheritance for ambient agent events, evidence expansion in plain/raw/JSON output. |
| M3 — GitLab (narrow) | ✅ (GitLab via `glab` only) | Push/MR/issue/comment/other activity through the local `glab` CLI. **Chrome history deferred; Jira deferred.** |
| M4 — Week, standup, export, timeline polish | ✅ | `week` (Mon–Sun default, `--since/--until`, `--project`, `--json`, `--raw`), `standup` (yesterday + today + blockers), `export` (markdown to stdout or `--output FILE`), timeline session lines with event/commit counts, single-pass range collection. |
| M5 — Optional LLM recap | ✅ | OpenCode Go collated recap composition: deterministic pipeline runs first, one model call composes the human-language recap from structured session facts with validated citations and deterministic fallback; `--no-llm`, `--verbose`, `recap llm connect/status/disconnect`. |
| M6 — Operations | ✅ | `doctor`, `reindex` (single range fetch, deterministic, idempotent), `purge --before DATE`, `export`, secret redaction on stored titles/payloads and rendered output. |

## Config deltas

- **`[collectors.gitlab]`** (new, opt-in): `enabled`, `host`, `binary` (default `glab`). Uses the existing `glab` login; Recap never stores GitLab tokens.
- **`[summarizer]`** (new): `provider` (`deterministic` default | `opencode-go` | `local` | `disabled`), `endpoint` (default `https://opencode.ai/inference/go/openai/v1`), `model` (default `deepseek-v4.1-flash`), `fallback` (default `deterministic`), optional `api_key_env` (defaults to `OPENCODE_API_KEY` for `opencode-go`). The API key itself lives in the OS Keychain (or env / `0600` key file), never in `config.toml`.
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
