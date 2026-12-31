# Contributing to Recap

Thanks for wanting to help! Bug reports, new collectors, docs fixes and platform improvements are all welcome.

A few ground rules:

- Be decent to each other — see [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).
- Report security issues privately per [SECURITY.md](SECURITY.md), not in a public issue.
- Never put real API keys, tokens, private transcripts or personal data in issues, tests or fixtures. Use fake values like `sk-test123...` and paths like `/Users/demo/...`.
- Recap is local-first: new features shouldn't add network calls unless they're opt-in and documented in the README.

## Setting up

You'll need macOS 15+ on Apple Silicon (Xcode's Clang 17+ links Blood 0.0.28) or Linux x86_64/arm64 (Clang 16+, e.g. `apt-get install clang sqlite3`), plus the Blood toolchain:

```bash
curl -fsSL https://blood-lang.org/install.sh -o /tmp/install-blood.sh && bash /tmp/install-blood.sh
export PATH="$HOME/.blood/bin:$PATH"
# macOS only: the Makefile picks Xcode's clang automatically, or:
# export BLOOD_CC=$(xcrun --find clang)

git clone https://github.com/royhananwar/recap.git && cd recap
make check
make test
make lint
make build
```

CI runs the same checks and the parity harness on macOS 15 and Ubuntu 24.04. `./install.sh --from-source` builds and installs from your checkout.

`AGENTS.md` has the short list of Blood 0.0.28 quirks we hit while building this (no `let mut`, names are package-wide, how to talk to SQLite/HTTP). `make parity` runs the same deterministic checks against the Blood binary and the Rust reference at tag `rust-final`.

## Making a change

1. Open an issue first for anything non-trivial so the approach can be agreed on.
2. Add or update tests next to the code (`*_tests.blood`), then run them and the full `make test`.
3. Keep stdout clean: reports go to stdout, diagnostics and `--verbose` go to stderr, and secrets never appear in either.
4. Update the README if behavior, config keys or privacy-relevant data flows change.
5. Run `make check`, `make test` and `make parity` before opening a PR, and mention what you ran.

## Adding a collector

- Add `src/collectors/<name>.blood` with `collect_<name>(cfg: AgentConfig, req: CollectRequest, tr: Trace) -> CollectOutcome needs { ... } fails { CollectorError }`, following the quiet-skip and trace style of the existing agent collectors.
- Add a `[collectors.<name>]` section in `src/config.blood` (defaults, parsing, `to_toml`), wire it into the concurrent collection block in `src/commands/mod.blood`, and add a `doctor` section.
- Add synthetic fixtures and tests. Don't commit data from a real personal store.
- Emit normalized events (`prompt`, `assistant_text`, `file_read`, `file_write`, `command`, `tool_error`) with the native `session_id` and `cwd` in the payload so project inference and session inheritance work.

Short, imperative commit subjects (like `fix(git): only collect commits authored by the current user`) are appreciated.
