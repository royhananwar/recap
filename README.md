# Recap

Recap is a local-first work journal for developers. It reads the history your tools already keep — AI coding agents, IDEs, git, GitHub and GitLab — groups it into work sessions, works out which project each one belongs to, and writes a short, evidence-backed recap of your day (or week, or standup notes).

Everything stays on your machine by default. The only network calls are the ones you turn on: GitHub/GitLab activity, or an LLM that writes the recap.

## Install

**macOS 15+ (Apple Silicon) or Linux (x86_64, arm64):**

```bash
curl -fsSL https://raw.githubusercontent.com/royhananwar/recap/main/install.sh | bash
```

The installer downloads the right prebuilt binary for your system, verifies its checksum, installs it to `~/.local/bin/recap`, and offers to run `recap setup`.

- Install elsewhere: `curl … | bash -s -- --prefix /usr/local/bin`
- Pin a version: `--version 0.2.2`; skip the setup prompt: `--no-setup`
- Linux binaries need glibc 2.35+ (Ubuntu 22.04+, Debian 12+, Fedora 36+) and a modern x86-64 CPU (Haswell 2013+ / AMD Zen+) or arm64.
- No prebuilt for your platform, or you want to hack on Recap? See [Build from source](#build-from-source).
- Remove it later with `uninstall.sh` (in this repo); add `--purge` to delete your config and database.

## Quick start

```bash
recap setup          # find your tools, pick sources, backfill 30 days, show a recap
recap today          # today's recap
recap week           # this week
recap doctor         # check paths, config and database
```

`recap setup` looks for local agent/IDE stores, offers GitHub/GitLab when `gh`/`glab` is already logged in, and can connect an LLM (endpoint → API key → model). Run it again any time to change what is tracked. `recap setup --yes` accepts the defaults non-interactively.

You can skip setup entirely: `recap today` works on a fresh install and collects from whatever tools it finds.

## What it reads

- **Agents and IDEs (local only):** Claude Code, OpenCode, GitHub Copilot CLI, VS Code Copilot Chat, Cursor, Windsurf, Claude Desktop (macOS only), Codex CLI, Gemini CLI, Aider, Cline/Roo Code/Kilo Code, Continue, Amp, Zed.
- **Git:** commits you authored (matched against your git `user.email`/`user.name`) in repos you touched or that live under `scan_roots`.
- **Optional, opt-in network:** GitHub activity via `gh`, GitLab activity via `glab`.
- **Never:** Chrome history or Jira. Source-tool stores are only ever read, or copied to a temp snapshot when SQLite is locked.

## Commands

```bash
recap setup [--yes] [--github|--no-github] [--gitlab|--no-gitlab] [--llm|--no-llm] [--reindex DAYS|--no-reindex]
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

Any OpenAI-compatible Chat Completions API works (OpenAI, OpenRouter, Groq, Together, Ollama, LM Studio, vLLM, …). `recap llm connect` asks for three things — endpoint URL, API key, model id — validates them with one tiny chat call, and saves the config. The key is stored per endpoint in `RECAP_LLM_API_KEY`, your own `api_key_env`, the macOS Keychain (macOS only), or a `0600` file under `~/.config/recap/llm-keys/` — never in `config.toml`. On Linux use the environment variable or key file. `--no-llm` skips the LLM for a single run.

## Configuration

Config lives at `~/.config/recap/config.toml` and is created with sensible defaults on first run. On Linux, `XDG_CONFIG_HOME` and `XDG_DATA_HOME` are honoured (`$XDG_CONFIG_HOME/recap`, `$XDG_DATA_HOME/recap`). `recap config` prints the effective settings, including every collector section. Most people only touch:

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
- Your history lives in `~/.local/share/recap/recap.db` (owner-only, WAL); on Linux it follows `XDG_DATA_HOME`. `recap purge --before DATE` deletes older data.
- Common secrets (API keys, tokens, passwords, bearer headers, private keys) are redacted before storage and before anything is printed.
- LLM keys never go into the config file, logs, or output.
- What leaves the machine: the `gh`/`glab` API calls you opted into, and one request per report to the LLM endpoint you configured.

## Build from source

For contributors and unsupported platforms. You need git, the [Blood](https://blood-lang.org) 0.0.30 toolchain, and Clang 16+ (Clang 18+ on arm64) — on macOS use Xcode's Clang 17+ (Apple's Command Line Tools clang 16 fails to link).

```bash
curl -fsSL https://blood-lang.org/install.sh -o /tmp/install-blood.sh && bash /tmp/install-blood.sh --version 0.0.30
export PATH="$HOME/.blood/bin:$PATH"
git clone https://github.com/royhananwar/recap.git && cd recap
make install          # builds with Blood and installs to ~/.local/bin/recap
```

On macOS the Makefile picks Xcode's clang automatically, or set `BLOOD_CC=$(xcrun --find clang)`. On Linux it uses `clang` from `PATH` (Clang 18+ on arm64; on Ubuntu 22.04 install `clang-18`/`lld-18` from apt.llvm.org and set `BLOOD_CC=/usr/bin/clang-18`).

```bash
make check     # blood check
make test      # blood test
make lint      # advice/warnings
make build     # target/recap
```

Code lives in `src/collectors/`, `src/pipeline/`, `src/report/`, `src/summarize/` and `src/commands/`, with tests next to the code (`*_tests.blood`).

Contributions are welcome — see [CONTRIBUTING.md](CONTRIBUTING.md). For security issues, follow [SECURITY.md](SECURITY.md) and report privately rather than in a public issue. By participating you agree to [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).

## License

MIT — see [LICENSE](LICENSE). Third-party notices: [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md).
