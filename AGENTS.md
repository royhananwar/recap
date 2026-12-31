# Notes for coding agents

This is a Blood package (`package.blood`, pinned to Blood 0.0.28). Run `blood check`, `blood test` and `blood lint` after edits; build with `blood build recap.main -o target/recap`.

## Build environment (required)

Apple clang 16 from CommandLineTools fails native links with `_inline-asm` on large functions, regex and bsqlite. On macOS always use Xcode's Clang 17+; on Linux use the system Clang 16+ (`sudo apt-get install -y clang sqlite3`):

```sh
export PATH="$HOME/.blood/bin:$PATH"
# macOS:
export BLOOD_CC=/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/clang
# Linux:
# export BLOOD_CC=$(command -v clang)
```

## Blood 0.0.28 notes

- No `let mut` (locals are mutable until borrowed); no `+` on `str`; no `if let` (use `is .Some(x)` or `let .Some(x) = v else { ... }`).
- All files share namespace `recap`, so every top-level function/type name must be unique across the package — prefix private helpers.
- Use the typed `sql` + `sql.sqlite` layer for the database, `http.ClientFetch` for HTTPS in main, and avoid `regex.Matcher` in native code paths (hand-parse instead).
- The Rust implementation is preserved at tag `rust-final` and is the behavioral spec; it is not in the working tree.
