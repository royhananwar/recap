# Contributing to Recap

Thanks for considering a contribution! Recap is a local-first work journal written in [Blood](https://github.com/anomalyco/blood) 0.0.28. Bug reports, collector additions, docs fixes and platform improvements are all welcome.

## Ground rules

- Be respectful — see [CODE_OF_CONDUCT.md](CODE_OF_CONDUCT.md).
- Report security problems privately via [SECURITY.md](SECURITY.md), never in a public issue.
- Never include real API keys, tokens, private transcripts or personal data in issues, tests or fixtures. Use obviously fake values such as `sk-test123...` and synthetic `/Users/demo/...` paths.
- Recap is local-first: new behavior must not add network calls unless it is opt-in (like the GitHub/GitLab collectors and the LLM provider) and documented in the README.

## Development setup

Requirements: macOS 15+ on Apple Silicon, Xcode (for Clang 17+, required by Blood 0.0.28 linking), and the Blood toolchain.

```bash
# 1. Blood 0.0.28
curl -fsSL https://blood-lang.org/install.sh -o /tmp/install-blood.sh && bash /tmp/install-blood.sh
export PATH="$HOME/.blood/bin:$PATH"

# 2. Clang 17+ (Apple clang 16 from CommandLineTools fails linking with `_inline-asm`)
export BLOOD_CC=/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/clang

# 3. Clone and verify
git clone https://github.com/royhananwar/recap.git && cd recap
make check       # blood check
make test        # blood test (400+ tests)
make lint        # blood lint (advice/warnings only)
make build       # target/recap
```

Useful entry points:

- `AGENTS.md` and `docs/plans/m0-spike-*.md` — Blood 0.0.28 rules and toolchain gotchas discovered while porting (no `let mut`, unique package-wide names, `sql`/`sql.sqlite` layer, `http.ClientFetch`, avoid `regex.Matcher`).
- `docs/plans/2026-12-31-recap-blood-rewrite.md` — architecture and implementation plan.
- `src/collectors/` — one file per source with sibling `*_tests.blood`; fixtures live under `tests/fixtures/`.
- `scripts/parity.sh` (`make parity`) — runs the deterministic fixture matrix against both the current Blood binary and the Rust reference built from tag `rust-final`, diffing stdout, exit codes, normalized verbose trace and SQLite rows.

## Making a change

1. Open an issue for anything non-trivial so the approach can be agreed first.
2. Add or update tests next to the code (`*_tests.blood`); run the targeted test file and then the full `make test`.
3. Keep stdout clean: reports and command output go to stdout, diagnostics and `--verbose` trace go to stderr, secrets never appear in either.
4. Update `README.md` and `docs/PRD-DELTA.md` when behavior, config keys or privacy-relevant data flows change.
5. Run `make check`, `make test`, and `make parity` before opening a PR. Mention the commands you ran in the PR description.

## Adding a collector

- Add `src/collectors/<name>.blood` exporting `collect_<name>(cfg: AgentConfig, req: CollectRequest, tr: Trace) -> CollectOutcome needs { ... } fails { CollectorError }`, following the quiet-skip + trace convention of the existing agent collectors.
- Add a `[collectors.<name>]` section to `src/config.blood` (defaults + parsing + `to_toml`), wire it into the concurrent collection block in `src/commands/mod.blood`, and add a `doctor` section.
- Add synthetic fixtures and tests; never commit data from a real personal store.
- Keep events normalized (`prompt`, `assistant_text`, `file_read`, `file_write`, `command`, `tool_error`) with the native `session_id` and `cwd` in the payload so project inference and session inheritance work.

## Commit style

Short imperative subjects are preferred (e.g. `fix(git): only collect commits authored by the current user`). Keep unrelated changes in separate commits.
