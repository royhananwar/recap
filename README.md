# Recap

Recap is a local-first work journal for developers. It reads the history your tools already keep — AI coding agents, IDEs, git, GitHub and GitLab — groups it into work sessions, works out which project each one belongs to, and writes a short, evidence-backed recap of your day (or week, or standup notes).

Everything stays on your machine by default. The only network calls are the ones you turn on: GitHub/GitLab activity, or an LLM that writes the recap.

## Status

Still early (0.x). macOS 15+ on Apple Silicon only right now, and Recap is built on Blood 0.0.28, which is itself pre-alpha — so expect the occasional rough edge. The test suite and a Rust↔Blood parity check run on every push.

## Install

You'll need macOS 15+, Xcode (for Clang 17+), and git.

```bash
# 1. Blood toolchain
curl -fsSL https://blood-lang.org/install.sh -o /tmp/install-blood.sh && bash /tmp/install-blood.sh
export PATH="$HOME/.blood/bin:$PATH"

# 2. Get Recap and install it
git clone https://github.com/royhananwar/recap.git && cd recap
make install
recap --version
```

`make install` builds with Blood and copies the binary to `~/.local/bin/recap`. Blood 0.0.28 needs Clang 17+ to link; `install.sh` picks Xcode's clang automatically. If linking fails with `_inline-asm`, set it yourself:

```bash
export BLOOD_CC=$(xcrun --find clang)
make install
```

Install elsewhere with `make install INSTALL_DIR=/usr/local/bin`. Remove with `make uninstall` (add `UNINSTALL_ARGS=--purge` to also delete your config and database).

## Quick start

```bash
recap doctor                         # see what Recap can find
recap today                          # today's recap
recap reindex --since 2026-12-01     # backfill earlier days
```

Optional extras:

```bash
gh auth login                    # then enable [collectors.github] in config
glab auth login                  # then enable [collectors.gitlab] in config
recap llm connect                # endpoint URL -> API key -> model id (any OpenAI-compatible API)
```

`recap doctor` shows each collector's path and what's missing. Agent and IDE collectors are on by default and quietly skip anything that isn't installed.

## What it reads

- **Agents and IDEs (local only):** Claude Code, OpenCode, GitHub Copilot CLI, VS Code Copilot Chat, Cursor, Windsurf, Claude Desktop, Codex CLI, Gemini CLI, Aider, Cline/Roo Code/Kilo Code, Continue, Amp, Zed.
- **Git:** commits you authored (matched against your git `user.email`/`user.name`) in repos you touched or that live under `scan_roots`.
- **Optional, opt-in network:** GitHub activity via `gh`, GitLab activity via `glab`.
- **Never:** Chrome history or Jira. Source-tool stores are only ever read, or copied to a temp snapshot when SQLite is locked.

## Commands

```bash
recap today | recap 2026-12-18 | recap week | recap standup
recap timeline [--since DATE] [--until DATE]
recap export [DATE] [--format markdown] [-o FILE]
recap projects | recap project alias <project> <alias> | recap project rename <project> <name>
recap reindex [--since DATE] [--until DATE]
recap purge --before DATE
recap doctor | recap config
recap llm connect [--endpoint URL] [--model ID] | recap llm status | recap llm disconnect
```

Useful flags: `--raw` (show the events behind each bullet), `--json`, `--project NAME`, `--no-llm`, `--verbose` / `-v` (pipeline trace on stderr), `--since`, `--until`.

## Reports and evidence

Each bullet comes from stored sessions and carries the session and event IDs behind it, so `--raw` and `--json` can show exactly where it came from. If you'd rather just see what you did, `provider = "disabled"` gives a plain timeline.

## LLM recap (optional)

Recap works fine without an LLM. If you connect one, it sends the day's structured facts — goals, outcomes, commit subjects, changed files, commands, GitHub/GitLab activity, blockers, and short prompt/reply excerpts (no full transcripts or file contents) — and asks for the human-language recap in one call. Citations are checked, and anything that fails falls back to the deterministic report.

Any OpenAI-compatible Chat Completions API works (OpenAI, OpenRouter, Groq, Together, Ollama, LM Studio, vLLM, …). `recap llm connect` asks for the endpoint URL, API key, and model id manually, validates with one tiny chat call, and saves them to your config. The key is stored per endpoint via your environment, macOS Keychain, or a `0600` file — never into `config.toml`. `--no-llm` skips the LLM for a single run.

## Configuration

Config lives at `~/.config/recap/config.toml` and is created with sensible defaults on first run. `recap config` prints the effective settings, including every collector section. Most people only touch:

```toml
[general]
timezone = "Asia/Jakarta"      # optional; defaults to the system timezone

[collectors.github]
enabled = true                 # opt-in network calls via gh

[collectors.gitlab]
enabled = true                 # opt-in network calls via glab

[summarizer]
provider = "deterministic"     # "disabled" gives a timeline; "openai-compatible" uses an LLM
# endpoint = "https://api.openai.com/v1"   # any OpenAI-compatible base or full /chat/completions URL
# model = "gpt-4o-mini"
fallback = "deterministic"
# api_key_env = "MY_LLM_API_KEY"
```

`RECAP_CONFIG_DIR`, `RECAP_DATA_DIR`, `CLAUDE_CONFIG_DIR`, `OPENCODE_DB` and `XDG_DATA_HOME` override the default paths.

## Privacy

- Local-first: no network calls unless you enable GitHub/GitLab or connect an LLM.
- Your history lives in `~/.local/share/recap/recap.db` (owner-only, WAL). `recap purge --before DATE` deletes older data.
- Common secrets (API keys, tokens, passwords, bearer headers, private keys) are redacted before storage and before anything is printed.
- LLM keys never go into the config file, logs, or output.
- What leaves the machine: the `gh`/`glab` API calls you opted into, and one request per report to the LLM endpoint you configured.

## Development

```bash
export PATH="$HOME/.blood/bin:$PATH"
export BLOOD_CC=$(xcrun --find clang)     # Clang 17+
make check     # blood check
make test      # 437 tests
make lint      # advice/warnings
make build     # target/recap
make parity    # compare against the Rust reference (tag rust-final)
```

The Rust version Recap was rewritten from is kept at tag `rust-final` (`git worktree add ../recap-rust rust-final`). Code lives in `src/collectors/`, `src/pipeline/`, `src/report/`, `src/summarize/` and `src/commands/`, with tests next to the code (`*_tests.blood`).

Contributions are welcome — see [CONTRIBUTING.md](CONTRIBUTING.md). For security issues, please follow [SECURITY.md](SECURITY.md) and report privately rather than in a public issue. By participating you agree to [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).

## License

MIT — see [LICENSE](LICENSE). Third-party notices: [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md).
