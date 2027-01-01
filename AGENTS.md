# Notes for coding agents

This is a Blood package (`package.blood`, pinned to Blood 0.0.30). Run `blood check`, `blood test` and `blood lint` after edits; build with `blood build recap.main -o target/recap`.

## Build environment (required)

Apple clang 16 from CommandLineTools fails native links with `_inline-asm` on large functions, regex and bsqlite. On macOS always use Xcode's Clang 17+; on Linux use the system Clang 16+ (Clang 18+ on arm64; `sudo apt-get install -y clang sqlite3` on Ubuntu 24.04; Ubuntu 22.04 needs `clang-18`/`lld-18` from apt.llvm.org):

```sh
export PATH="$HOME/.blood/bin:$PATH"
# macOS:
export BLOOD_CC=/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/clang
# Linux:
# export BLOOD_CC=$(command -v clang)
```

## Blood 0.0.30 notes

- No `let mut` (locals are mutable until borrowed); no `+` on `str`; no `if let` (use `is .Some(x)` or `let .Some(x) = v else { ... }`).
- All files share namespace `recap`, so every top-level function/type name must be unique across the package — prefix private helpers.
- Use the typed `sql` + `sql.sqlite` layer for the database, `http.ClientFetch` for HTTPS in main, and avoid `regex.Matcher` in native code paths (hand-parse instead).
- `priv` is file-scoped: functions in another file can only call `pub` items, even though every file shares namespace `recap`.
- `std.sys.Stdio.is_tty(0)` works for terminal detection; there is no visible-prompt helper in `std.sys.Tty` (only `prompt_no_echo` for secrets). For normal question prompts read stdin byte-by-byte while it is a TTY (see `read_visible_line`).
- `time.load_system("UTC")` fails on minimal Linux containers without tzdata; `parse_tz` special-cases UTC/GMT so it never needs a zoneinfo file. Named zones (Asia/Jakarta, …) still need the `tzdata` package: install it before running `blood test` in a bare container (otherwise 8 timezone tests fail; Ubuntu 24.04 runners/images include it, minimal Ubuntu 22.04 does not).

## Verification: test the real thing, not the mock

- Passing tests, green CI and a clean grep only show the code matches our tests and assumptions — not that the product works. Our fake `gh` shim accepted `user/events` because we wrote both sides; real GitHub returned 404 on the first fresh `recap setup` run, and we had already called the release verified.
- Before calling a user-facing change done or cutting a release, run the actual journey from a clean state: fresh `HOME`/config/data, real tools (`gh`, `glab`, the real LLM endpoint), a real terminal and a real shell pipe. For install/setup that means the real `curl … | bash` → `recap setup` → first recap, reading stdout, stderr warnings and exit codes.
- Exercise every default path you changed. If setup auto-enables GitHub/GitLab/LLM when authenticated, run it once with those services live — don't rely on temp homes where they fail auth or are disabled.
- Don't outsource verification. A passing suite from CI or a subagent proves the tests pass, not that the feature works. Run the product yourself and read its output.
- State evidence precisely: "I ran X and saw Y" (command + result). Never write "verified end-to-end" for something you only unit-tested; if you didn't run it, say so.
- When a bug is reported, reproduce it on the real path first, then fix it and add a check that would have caught it (a real pipe/TTY or real endpoint smoke test, not another mock).
- `setup` has end-to-end tests in `src/commands/setup_e2e_tests.blood` (temp HOME, real git repo, real SQLite, captured stdio, `--yes` and piped interactive answers). In tests, `Env.Overlay` only changes `std.sys.Env`; child processes still see the host `PATH`, so pass a config whose GitHub/GitLab `binary` paths do not exist when testing the "not logged in" paths.
