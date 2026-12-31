> **Historical — Rust implementation (tag `rust-final`).** Kept for design history; current implementation is Blood (`docs/plans/2026-12-31-recap-blood-rewrite.md`).

# Recap — M5 Design: optional LLM phrasing via OpenCode Go

**Date:** 2026-12-25
**Status:** Approved by the user
**Provider:** OpenCode Go (`https://opencode.ai/inference/go`), OpenAI-compatible Chat Completions.

## Goal

A user pastes an OpenCode Go API key once (`recap llm connect`); from then on `recap today` / date reports use the model to **rephrase** the deterministic summaries into cleaner prose. The LLM never decides content, never blocks a command, and any failure silently falls back to deterministic output. `--no-llm` forces deterministic. Deterministic remains the default until a key is connected.

## Verified upstream API facts (docs + live probe)

| Item | Value |
|---|---|
| Base (Go) | `https://opencode.ai/inference/go` |
| Chat Completions | `POST https://opencode.ai/inference/go/openai/v1/chat/completions` |
| Models | `GET https://opencode.ai/inference/go/v1/models` (public; 42 models incl. `glm-5.3`, `glm-5.4`, `kimi-k3`, `deepseek-v4.1-flash`, …) |
| Usage | `GET https://opencode.ai/inference/go/v1/usage` (401 without key) → `rolling`, `weekly`, `monthly` `{status, percent, resetsAt}` |
| Auth | `Authorization: Bearer oc_sk_…` (personal API key). 401 bad key, 403 no Go subscription/entitlement, 429 limits. |
| Required headers | `x-opencode-session: ses_…` (stable per conversation), custom `User-Agent` (`recap/<version>`). |
| Error envelope | `{"error":{"type":"authentication_error","message":"…"}}` or `{"type":"error","error":{…}}` |

Model metadata (`/v1/models`) includes `type` (`chat`/`decision`/`embedding`) and `go: { monthly_usage, training, zdr, limited_regions }` — used to prefer zero-retention, non-training, featured chat models for the default.

## Design

### 1. Key handling (`recap llm …`)

- `recap llm connect [--model ID]`: reads the key from the terminal without echo (or a piped line: `echo oc_sk_… | recap llm connect`), validates it with `GET /v1/usage` (401/403 → clear error, nothing stored), fetches `/v1/models`, verifies the chosen model is in the live list, stores the key, and writes `provider = "opencode-go"`, `endpoint = …`, `model = <chosen>` to config.
- **Model is configurable.** The default is `deepseek-v4.1-flash` (Chat-Completions, `go.zdr == true`, `go.training == false`, featured, $100/month Go allowance). `[summarizer] model` in `~/.config/recap/config.toml` is the source of truth for every run (empty → `deepseek-v4.1-flash`), so editing the config changes the model; `recap llm connect --model ID` is the shortcut that writes it for you. `connect` never auto-picks another model: without `--model` it always uses `deepseek-v4.1-flash`, and if Go's live model list no longer contains the chosen id it errors with a clear message instead of silently substituting.
  Then stores the key and updates `~/.config/recap/config.toml` (text-level patch of the `[summarizer]` keys, preserving comments): `provider = "opencode-go"`, `endpoint = "https://opencode.ai/inference/go/openai/v1"`, `model = <chosen>`, `fallback = "deterministic"`.
- Key storage order / resolution:
  1. env var — `api_key_env` if configured, else `OPENCODE_API_KEY` (for `opencode-go` only);
  2. macOS Keychain generic password: service `recap-opencode-go`, account `$USER` (`security add-generic-password -U …`, `find-generic-password … -w`, `delete-generic-password`); skipped when `RECAP_KEYCHAIN_DISABLE=1` or non-macOS;
  3. key file `~/.config/recap/opencode-go.key` (0600) — written when Keychain is unavailable; used as fallback.
  The key is never written into config.toml, logs, DB, or stdout (status prints only the source label).
- `recap llm status`: provider, model, endpoint, key source label, and (for `opencode-go` with a key) live usage meters + reset times; on any error prints `usage: unavailable (<reason>)`; always exit 0.
- `recap llm disconnect`: deletes Keychain item + key file, sets `provider = "deterministic"`.
- Test/self-host override: `RECAP_OPENCODE_GO_BASE` replaces the Go base URL (e.g. `http://127.0.0.1:PORT/openai/v1`); endpoints are derived by stripping a trailing `/openai/v1` → root, then `{root}/v1/models|usage`, `{base}/chat/completions`.

### 2. Phrasing pipeline (`src/summarize/llm.rs`)

`LlmSummarizer` implements `Summarizer` and wraps deterministic logic:

- **Always deterministic first**: `summarize_session_rule` / `build_daily_report` produce the structure; LLM only rewrites text.
- **Session summary**: rephrase `goal` + `outcome`; prompt includes deterministic goal, outcome, project, ≤8 files, ≤5 commands, blockers, open questions (no raw prompts/payloads). Response must be JSON `{"goal","outcome"}` (single-line, non-empty, ≤200/≤240 chars after clean/redact). Invalid → append assistant reply + repair instruction and retry once → still invalid/error → keep deterministic for that session.
- **Report**: `phrase_report(&mut DailyReport)` flattens bullet texts in render order (cap 40), sends `{"bullets":[{"i":0,"text":"…"}]}` and requires a JSON reply with exactly the same indices, each single-line, non-empty, ≤400 raw chars (applied clipped to 180 by word boundary + redacted). Only `text` is replaced; `session_ids`/`event_ids` are untouched and `markdown` is re-rendered with `render_plain`, so plain and `--json` output carry the same phrased bullets and evidence stays valid. Failure → deterministic texts, `Ok(false)`.
- **Requests**: `POST {base}/chat/completions`, body `{model, messages, temperature: 0.2, max_tokens: 700, stream: false}`; headers `Authorization: Bearer …` (when key), `x-opencode-session: ses_recap_<sha256(date)[..16]>` (one stable id per day, reused across calls for prompt caching), `User-Agent: recap/<version>`; timeouts connect 5 s / total 30 s.
- **Error handling**: never returns Err to the pipeline for phrasing; prints one `warning: llm: <reason> — using deterministic text` per failure category per run (e.g. missing key, HTTP 401/403/429/5xx, timeout, invalid JSON after retry). Warnings never include the key or prompt contents.
- No key + `provider = "opencode-go"` → deterministic output with one warning (no network call).
- `provider = "local"` / `"openai-compatible"`: same client against `summarizer.endpoint` + `model`, optional key from `api_key_env`; no Keychain use.
- `provider = "deterministic"` (default): current behavior, no network. `provider = "disabled"`: timeline-only, unchanged.
- `build_summarizer_with(cfg, force_deterministic)`: `--no-llm` → deterministic; otherwise dispatch on provider.
- `commands::build_day_report`: sets the project name on the session before summarizing (so prompts see it), builds the deterministic `DailyReport`, then calls `summarizer.phrase_report(&mut report)` (default impl returns false); stores the resulting markdown in `summaries` with model label `deterministic` / `opencode-go` / `local` / `disabled`.

### 3. Config

```toml
[summarizer]
provider = "deterministic"   # deterministic | disabled | opencode-go | local
endpoint = "https://opencode.ai/inference/go/openai/v1"
model = "deepseek-v4.1-flash"   # default model; edit to use another OpenCode Go model
fallback = "deterministic"
# api_key_env = "OPENCODE_API_KEY"
```
Defaults for a fresh config change from Ollama/`qwen2.5-coder` to the Go defaults (endpoint + `deepseek-v4.1-flash`); `provider` stays `deterministic`. `recap llm connect` writes provider/endpoint/model (default `deepseek-v4.1-flash`, or `--model ID`). After that, `[summarizer] model` is read on every run, so users can switch models by editing the config.

### 4. Privacy

- Sends only structured summaries (goal, outcome, project, short file/command lists, blockers, questions, bullet texts) — never raw prompts, transcripts, payloads, file contents, or evidence ids.
- **Default model: `deepseek-v4.1-flash`, configurable via `[summarizer] model`** (`recap llm connect --model ID` writes it). Documented in README; default model prefers `go.zdr == true, training == false`; `recap llm disconnect` + `--no-llm` opt-outs; `provider = "deterministic"` keeps everything local.

## Testing

- `llm.rs` unit tests with a local `TcpListener` mock server: request shape (auth header, `x-opencode-session`, `User-Agent: recap/…`, model, JSON body contains no raw payload), valid rephrase applies, invalid JSON → repair retry → success, invalid twice → deterministic + one warning, 401/429/500 → deterministic, timeout/short body → deterministic, report bullet structure/evidence preserved, `phrase_report` cap, key resolution env vs key file (keychain disabled).
- `commands/llm.rs` unit tests: config text patcher preserves comments/other sections; model choice preference list.
- CLI integration tests: `llm status` with no key; `llm connect` via piped fake key against mock base with `RECAP_KEYCHAIN_DISABLE=1` (key written 0600 to key file, config updated, usage shown); `recap today` against the mock → phrased bullets with original evidence ids; `--no-llm` bypasses the mock; `llm disconnect` removes key + resets provider; `doctor` shows LLM section.
- Live check: `recap --no-llm` unaffected; after the user runs `recap llm connect` with a real Go key, `recap llm status` shows usage and `recap today` shows phrased bullets with deterministic fallback on any error.
