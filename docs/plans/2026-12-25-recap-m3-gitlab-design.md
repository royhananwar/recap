> **Historical — Rust implementation (tag `rust-final`).** Kept for design history; current implementation is Blood (`docs/plans/2026-12-31-recap-blood-rewrite.md`).

# Recap — M3 Design: GitLab activity via `glab` (narrow M3)

**Date:** 2026-12-25
**Status:** Approved by the user
**Supersedes for M3:** PRD §8.1 Chrome collector + the Chrome-first M3 milestone.

## Decision

M3 is narrowed to **GitLab activity collected automatically through the `glab` CLI**. Chrome history, Jira, Gmail/Docs and all browser scraping are **out of scope for M3** and deferred.

Rationale (verified on the user's laptop):

- `glab` 1.141.0 is installed and authenticated to `gitlab.com` (token in the OS keyring). `glab api user`, `glab api "events?per_page=100"` and `glab api projects/<id>` work, and the events feed contains `pushed to` / `pushed new`, `opened` / `accepted` / `closed` MergeRequest events, project events, etc. One page of 100 events covers months, so a window fits in 1–2 calls.
- Work-tool activity gives state changes (MRs, pushes) rather than page visits; no personal browsing exposure; project attribution via GitLab project path.
- Chrome was dropped: no `Default` profile on this machine, fragile History DB, weak semantics.
- Jira was dropped: limited access / no admin — not worth blocking M3 on. A future `recap ingest` path (agent-assisted, e.g. via browser MCP) or a Jira REST collector can reuse the same event contract.

## Scope

### 1. GitLab collector (`src/collectors/gitlab.rs`, source `"gitlab"`)

- Opt-in network collector: `[collectors.gitlab] enabled = false` by default, `binary = "glab"`, optional `host` (passed as `glab api --hostname <host> <endpoint>`; omit for glab's default host).
- Sync signature like the others: `collect(cfg: &Config, req: &CollectRequest) -> Result<CollectOutcome>`; run through `run_fallible_collector` in `collect_window` (missing binary / auth / network errors → isolated warning, never abort).
- Calls `glab api "events?after=<start-1d>&before=<end+1d>&per_page=100&page=N"` (date-only `after`/`before`, widened one day and filtered exactly by `created_at` in `[start, end)`); paginate while a page returns 100 items, max 5 pages. Env: `GLAB_CHECK_UPDATE=false`, `NO_COLOR=1`.
- Resolve `project_id → path_with_namespace, web_url` once per distinct id via `glab api projects/<id>` (in-memory cache); on failure fall back to `target_title` as path and push one warning.
- Normalized events (source `"gitlab"`, ID `evt_` + sha256(`"gitlab|{event.id}"`)[..16], `started_at = created_at`):

| GitLab event | kind | title | payload keys |
|---|---|---|---|
| pushed to / pushed new (Project) | `gitlab_push` | `pushed to {project_path}:{ref}` | `action`, `project_id`, `project_path`, `project_name`, `ref`, `commit_count`, `commit_title`, `commit_to`, `url` |
| MergeRequest action | `gitlab_mr` | `{action} MR !{iid}: {target_title}` | `action`, `iid`, `project_id`, `project_path`, `project_name`, `url` |
| Issue action | `gitlab_issue` | `{action} issue #{iid}: {target_title}` | same shape with issue URL |
| comment-like (Note/DiffNote/…) | `gitlab_comment` | `commented on {target_type}: {target_title}` | `action`, `noteable_type`, project keys, `url` |
| anything else | `gitlab_other` | `{action} {target_type}: {target_title}` | `action`, `target_type`, `target_id`, `target_title`, project keys |

  `url` = project `web_url` + `/-/merge_requests/{iid}`, `/-/issues/{iid}` or `/-/commit/{commit_to}` when known (omitted otherwise). Titles/payload strings are redacted; title ≤ 160 chars.
- Events sorted by `started_at`; `cursor` = latest `started_at`.

### 2. Project inference

- New weight `W_GITLAB_PROJECT = 5.0`. In `score_event`: when the payload has `project_path`, award +5 once per project whose name/alias (slugified) equals the full path slug or its last segment slug (e.g. `royhananwar/ledgerly` → `ledgerly`). Existing title matching still applies. GitLab-only projects without a local checkout stay unassigned (documented).

### 3. Report + summary integration

- Tool-activity events: kinds starting with `gitlab_` or `jira_` (`is_tool_activity`).
- Session summary: goal fallback chain gains "first tool-activity title" before the generic `Work on N events`; outcome fallback `"{n} activity item(s)"` when only activity exists.
- Daily report: sessions whose only content is tool activity are **not** trivial. Under **Completed**, after the commit / assistant-text bullet, append up to 5 activity bullets: `GitLab: {title}` (or `Jira: …`), evidence = that event's id. No activity bullet when a session has none.
- `recap today --raw` / `--json` therefore show GitLab activity with evidence ids.

### 4. Commands

- `collect_window` runs the GitLab collector when enabled (after claude/opencode, before git), upserts events, sets `collector_state("gitlab", cursor)`, collects warnings.
- `recap doctor`: new GitLab section — enabled flag, resolved `glab` binary + version (`glab --version`, local only), configured host (or "glab default"); network/auth problems are not probed by doctor.
- Reindex/timeline pick up GitLab automatically via `collect_window`.

### 5. Deferred (not M3)

Chrome history, any browser scraping in `recap` itself, Jira, Gmail/Docs, Lark (Phase 2), `recap ingest` (only if/when Jira or agent-assisted sources are added).

## Config

```toml
[collectors.gitlab]
enabled = false
# host = "gitlab.com"     # omit to use glab's default host
# binary = "glab"
```

`Config::default()` uses `enabled = false`, `binary = "glab"`, `host = None`. The user's `~/.config/recap/config.toml` gets `enabled = true` after install.

## Testing

- Unit tests in `gitlab.rs` with a fake `glab` shim script (temp executable configured via `binary`): events fixture → normalized kinds/titles/payloads/URLs/ids; project-id resolution + cache (shim call count) + fallback on failure; window filtering; pagination (two pages); non-zero exit → Err with stderr; missing binary → Err.
- Project inference tests: `project_path` full/last segment, case-insensitive, slugified; unknown path → unassigned.
- Summarizer/report tests: activity-only session not trivial; activity bullets text + evidence; cap 5; goal fallback.
- Integration tests (tests/cli.rs): fake `glab` shim on config; `recap today --raw` shows GitLab bullet + `evt_` evidence; rerun idempotent; `glab` failure isolated (warning on stderr, other sources still reported).
- Real smoke: enable gitlab in user config, `recap reindex --since 2026-12-01`, check ledgerly/recap GitLab pushes/MRs appear in today's/Dec 24 report.
