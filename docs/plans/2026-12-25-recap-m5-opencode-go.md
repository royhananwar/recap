> **Historical — Rust implementation (tag `rust-final`).** Kept for design history; current implementation is Blood (`docs/plans/2026-12-31-recap-blood-rewrite.md`).

# Recap M5 (OpenCode Go LLM phrasing) Implementation Plan

> **For Claude:** REQUIRED SUB-SKILL: Use superpowers:executing-plans to implement this plan task-by-task.

**Goal:** Paste an OpenCode Go API key once (`recap llm connect`); Recap then uses Go's OpenAI-compatible Chat Completions endpoint to rephrase deterministic session summaries and report bullets, with strict JSON validation + one repair retry + deterministic fallback.

**Architecture:** `src/summarize/llm.rs` holds the HTTP client (reqwest), key storage/resolution (env → macOS Keychain via `security` → 0600 key file), prompt builders/parsers, `LlmSummarizer` implementing `Summarizer` + `phrase_report`. `src/commands/llm.rs` implements `recap llm connect|status|disconnect` (config text patch, model choice, usage display). The pipeline (`commands/mod.rs`) builds deterministic reports then calls `phrase_report`; any failure keeps deterministic text.

**Design:** `docs/plans/2026-12-25-recap-m5-opencode-go-design.md`

**Tech Stack:** adds `reqwest` (json, rustls-tls, no default features); tests use a std `TcpListener` mock server (no new dev deps).

---

## Task 0: Docs + scaffold (lead, on `main`)

- Commit design + plan.
- `Cargo.toml`: `reqwest = { version = "0.12", default-features = false, features = ["json", "rustls-tls"] }`.
- `src/config.rs`: `SummarizerConfig.api_key_env: Option<String>`; defaults endpoint `https://opencode.ai/inference/go/openai/v1`, model `deepseek-v4.1-flash` (the only model used); template updated; tests updated.
- `src/cli.rs`: `Command::Llm { command: LlmCommand }` with `LlmCommand::{Connect { model: Option<String> }, Status, Disconnect}`; `"llm"` in `KNOWN_SUBCOMMANDS`.
- `src/summarize/mod.rs`: `pub mod llm;`; `Summarizer::phrase_report(&self, &mut DailyReport) -> Result<bool>` default `Ok(false)`; `build_summarizer_with(cfg, force_deterministic)`; `build_summarizer(cfg)` delegates `false`; opencode-go/local → `LlmSummarizer::from_config`.
- `src/summarize/llm.rs` stub with the public contract (compiles; deterministic behavior).
- `src/commands/llm.rs` stub (`connect`, `status`, `disconnect` → bail); `commands/mod.rs`: `pub mod llm;`, dispatch arm for `Command::Llm`, `run()` uses `build_summarizer_with(&cfg, cli.no_llm)`; `build_day_report` sets the project on the session before summarizing and calls `phrase_report`, model label = provider (`deterministic`/`opencode-go`/`local`/`disabled`).
- `cargo test` green; commit; create worktrees `m5-core` and `m5-commands`.

## Task L: `src/summarize/llm.rs` (parallel agent, worktree `m5-core`)

Implement the full contract from the design:

```rust
pub const OPENCODE_GO_DEFAULT_ENDPOINT: &str = "https://opencode.ai/inference/go/openai/v1";
pub fn opencode_go_base() -> String;                 // RECAP_OPENCODE_GO_BASE override or default
pub enum KeySource { Env(String), Keychain, KeyFile }
impl KeySource { pub fn label(&self) -> String; }   // "env OPENCODE_API_KEY", "macOS Keychain (service recap-opencode-go)", "key file ~/.config/recap/opencode-go.key"
pub struct KeyInfo { pub key: String, pub source: KeySource }
pub fn resolve_api_key(cfg: &Config) -> Option<KeyInfo>;
pub fn store_opencode_go_key(key: &str) -> anyhow::Result<KeySource>;
pub fn delete_opencode_go_key() -> anyhow::Result<bool>;
pub struct Meter { pub status: String, pub percent: u32, pub resets_at: String }
pub struct Usage { pub rolling: Meter, pub weekly: Meter, pub monthly: Meter }
pub async fn fetch_usage(base: &str, api_key: &str) -> anyhow::Result<Usage>;
pub struct ModelInfo { pub id: String, pub name: String, pub kind: String, pub zdr: Option<bool>, pub training: Option<bool> }
pub async fn fetch_models(base: &str, api_key: Option<&str>) -> anyhow::Result<Vec<ModelInfo>>;
pub struct LlmSummarizer { .. }
impl LlmSummarizer { pub fn from_config(cfg: &Config) -> Self; }
impl Summarizer for LlmSummarizer { summarize_session, summarize_report, phrase_report }
```

Details: endpoint derivation (strip `/openai/v1` suffix → root; chat `{base}/chat/completions`, models `{root}/v1/models`, usage `{root}/v1/usage`); keychain via `security` commands (`-s recap-opencode-go -a $USER`; env `RECAP_KEYCHAIN_DISABLE=1` or non-macOS → key file `<config_dir>/opencode-go.key` 0600); local provider uses `cfg.summarizer.endpoint/model` and only env key; prompts/parse/repair/fallback/warn-once exactly per design; header `x-opencode-session` stable per day; `User-Agent: recap/<version>`; timeouts; error formatting `HTTP <status>: <message ≤200 redacted>`; unit tests with a local `TcpListener` mock (see design §Testing) including key-resolution file/env tests with temp `RECAP_CONFIG_DIR`.

Commit `feat: opencode-go LLM phrasing provider (M5 core)`.

## Task C: `src/commands/llm.rs` + `src/commands/doctor.rs` (parallel agent, worktree `m5-commands`)

- `connect(cfg, cfg_path, model: Option<String>)`: read secret (TTY: hidden via `stty -echo`; piped stdin: read line); validate with `llm::fetch_usage(&llm::opencode_go_base(), &key)`; fetch models; **chosen model = `--model` if given, else `deepseek-v4.1-flash`** (never auto-picked from the list); verify the chosen id is present in the fetched list — if absent, error clearly (e.g. "model 'X' is not in the OpenCode Go model list; run `recap llm connect --model <id>` with one of: …" truncated list) and store nothing; then `llm::store_opencode_go_key`; patch config text (helper `patch_summarizer_keys(path, &[("provider","opencode-go"),("endpoint", OPENCODE_GO_DEFAULT_ENDPOINT),("model", &chosen),("fallback","deterministic")])`, preserving comments/other sections, creating `[summarizer]` if missing); print key source label, model, endpoint, usage percentages, and a note about deterministic fallback / `--no-llm` and that the model can be changed in config. `LlmSummarizer` reads `cfg.summarizer.model` on every run (empty → `deepseek-v4.1-flash`), so later config edits switch the model.
- `status(cfg)`: provider, model, endpoint, key source label or "not found"; if `opencode-go` and a key resolves → `fetch_usage` (print meters + resets; on error `usage: unavailable: <err>`); if provider is deterministic/disabled print hint `Run \`recap llm connect\` to paste an OpenCode Go API key.`; exit 0 always.
- `disconnect(cfg_path)`: delete stored key (keychain + file), patch `provider = "deterministic"`, print result.
- `doctor.rs`: add an `LLM summarizer:` section (provider, endpoint, model, api key source label or "not found (deterministic fallback)") — no network.
- Unit tests for the config text patcher (comments preserved, key replaced/inserted, section created, other sections untouched) and model selection (defaults to `deepseek-v4.1-flash`, errors when the live list lacks the chosen id, explicit `--model` override honored and written to config); CLI-safe helpers.
- Commit `feat: recap llm connect/status/disconnect + doctor summarizer section (M5 commands)`.

## Task D: Merge + integration tests (lead + TestEngineer)

- Merge L, C; `cargo test` + `cargo check` clean.
- TestEngineer adds `tests/`: mock OpenAI-compatible server helper (TcpListener) + `llm status` empty, `llm connect` piped key with mock base (`RECAP_OPENCODE_GO_BASE`, `RECAP_KEYCHAIN_DISABLE=1`, isolated `RECAP_CONFIG_DIR`), key file mode 0600 + config updated, `recap today` with mock → phrased bullet text with original `evt_` evidence ids preserved, `--no-llm` does not call the mock, mock 500/invalid JSON → deterministic text + `warning: llm:` on stderr, `llm disconnect` resets provider/removes key, doctor LLM section.
- README: LLM section (llm connect/status/disconnect, privacy — what is sent, models/ZDR default, `--no-llm`, `local` provider, config keys).

## Task E: Live verification (lead)

- `make install`; `recap llm status` (no key → deterministic, hint); `recap today` unchanged; `recap --json` unchanged.
- Confirm live endpoints: models 200 public; usage/chat 401 without key.
- Ask the user to run `recap llm connect`, paste their OpenCode Go key, then run `recap llm status` and `recap today`; check phrased output and evidence ids, and that `--no-llm` still returns deterministic output.
