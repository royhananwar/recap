This is a Blood package (`package.blood` + `.blood` files).
Run `blood guide` for syntax/laws, `blood guide std` for typed stdlib signatures, and `blood guide list` for all topics.
Run `blood check` and `blood test` after edits (both auto-sync disk).

## Build environment (required)

Blood 0.0.28 (`~/.blood/bin/blood`) is pinned in `package.blood`. Always export the Xcode clang 17 as the C compiler: Apple clang 16 from CommandLineTools fails native links with `_inline-asm` on large functions, regex and bsqlite.

```sh
export PATH="$HOME/.blood/bin:$PATH"
export BLOOD_CC=/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/clang
blood check
blood test
```

Notes from the M0 spikes (`docs/plans/m0-spike-*.md`):
- Use the typed `sql` + `sql.sqlite` layer for `src/db.blood` (`@derive(sql.Row)` rows, `sql.tx_write`, `sql.sqlite.Sqlite.pragma_*`).
- Use `http.ClientFetch` for HTTPS in main binaries (`http.Client.Host`/`Reactor` hit the same `_inline-asm` link issue on 0.0.28; retry with clang 17 if needed).
- Avoid `regex.Matcher.compile` in native code paths; hand-parse instead (link risk).
- The Rust implementation is preserved at tag `rust-final` and is the behavioral spec; it is no longer in the working tree. Spikes live in `spikes/` (excluded from compilation).
