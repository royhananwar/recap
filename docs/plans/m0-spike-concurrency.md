# M0 Spike — Concurrency, SHA-256, Date/Timezone, JSON Derive, Regex

Branch: `spike-concurrency` · Toolchain: Blood `0.0.28` · Worktree: `/Users/royuniverseee/projects/.recap-worktrees/spike-concurrency`

Spike code: `src/spike_concurrency.blood` (helpers) and `src/spike_concurrency_tests.blood` (15 tests).
Process spawn / Keychain are covered by the sibling spike, not here.

## 1. Structured concurrency

**Exact API used**

- `needs { std.tasks.Tasks }` (plus `std.sys.Clock` for `Timer`/`std.time.sleep`).
- Tests and `main` must provide `std.tasks.Tasks = std.tasks.PoolTasks` for OS threads:
  `provide { std.tasks.Tasks = std.tasks.PoolTasks, std.sys.Clock.Live } { ... }`.
  Without it, tests run under `Tasks.Deterministic` (VM fibers / inline; sleeps are virtual time).
- `scope { ... }` joins every `fork { ... }` on exit.
- `fork { expr } -> linear Task<T, E>`; `std.tasks.Task.join(move t) -> Result<T, E>`.
- `std.tasks.sleep(std.time.Duration) needs { Tasks } fails { Cancelled }`;
  `std.time.sleep(std.time.Duration) needs { std.sys.Clock }` (no failure).
- `std.tasks.for_n_bounded(n, max_concurrency, { i => ... }) -> Vec<T>` preserves index order.

**Working snippet**

```blood
pub fn collect_parallel() -> Vec<str> needs { std.tasks.Tasks, std.sys.Clock } fails { std.tasks.Cancelled } {
    scope {
        let t0 = fork { std.tasks.sleep(std.time.millis(300))?; "alpha" }
        let t1 = fork { std.tasks.sleep(std.time.millis(300))?; "beta" }
        let t2 = fork { std.tasks.sleep(std.time.millis(300))?; "gamma" }
        let r0 = std.tasks.Task.join(move t0)
        let r1 = std.tasks.Task.join(move t1)
        let r2 = std.tasks.Task.join(move t2)
        let out: Vec<str> = Vec.new<str>()
        out.push(r0?)
        out.push(r1?)
        out.push(r2?)
        out
    }
}
```

**Observed result**

- Results are always `["alpha", "beta", "gamma"]` (join order is declaration order, not completion order).
- Test stopwatch asserted wall time `< 700 ms`; `blood test -k sleeps --slowest 3` reported
  **583 ms** total for the test (including harness/thread startup), vs ~900 ms sequential.
- `for_n_bounded(6, 4)` returned `[0, 1, 4, 9, 16, 25]` in index order.

**Gotchas**

- `Task<T, E>` is **linear**: consuming `t0` with `join(move t0)?` early made the compiler reject
  `t1`/`t2` on the error path (`linear_not_consumed`). Join into locals first, then apply `?` after
  all task handles are consumed.
- `std.tasks.sleep` inside `fork` works with `?`; the fork body's error type becomes `E` and
  `Task.join` returns `Result<T, E>`.
- `--engine vm` runs pure tests on fibers but **refuses tests with host effects**
  (`host effects require native execution`), so concurrency + Fs/Clock integration tests must stay
  on the native engine.

## 2. SHA-256 — std has it

**Available APIs**

- One-shot: `std.crypto.sha256(data: [u8]) -> [u8; 32]`
- Streaming: `std.crypto.Sha256.new()`, `.update(data: [u8])`, `.finish() -> [u8; 32]`, `.reset()`, `.wipe()`
- Hex: `std.enc.hex_32([u8; 32]) -> str` (lowercase, one allocation), `std.enc.hex_str([u8]) -> str`

**Snippet**

```blood
pub fn sha256_hex(s: str) -> str {
    let bytes: [u8] = s
    std.enc.hex_32(std.crypto.sha256(bytes))
}
```

**Verified vectors**

- `sha256_hex("abc") == "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"`
- `sha256_hex("") == "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"`
- Streaming `Sha256` over `["a", "b", "c"]` matches one-shot `"abc"`.

**Recommendation:** use `std.crypto.sha256` + `std.enc.hex_32` for `util.sha256_hex`; no pure-Blood
fallback needed. `std.crypto` is marked unaudited/pre-alpha, which is fine for deterministic event IDs
(not secrets).

## 3. Date/time + timezone (`std.time` + `time` package)

**Exact APIs**

```text
std.time.parse_date("2026-12-26") -> std.time.Date fails { Malformed }
std.time.format_date(d: Date) -> str                         // "2026-12-26"
std.time.parse_rfc3339(s) -> Timestamp fails { Malformed }   // accepts offsets/fractions
std.time.format_rfc3339(t: Timestamp) -> str                 // UTC "YYYY-MM-DDTHH:MM:SSZ"
std.time.Date { year: i32, month: Month, day: Day }
std.time.DateTime { date: Date, time: TimeOfDay { hour, minute, second, nano } }
std.time.Timestamp { ns: i64 }                               // ns since epoch, range ~1677..2262
std.time.days_from_civil(d: Date) -> i64
std.time.add_days(d: Date, n: i64) -> Date
std.time.between(a, b) -> Duration { ns: i64 }
time.load_system("Asia/Jakarta") -> TimeZone needs { std.sys.Fs } fails { time.TzError, std.sys.IoError }
time.TimeZone.fixed(offset_secs: i32, abbrev: str) -> TimeZone  // pure, no Fs
tz.resolve_civil(dt: DateTime) -> LocalResolve
  // .Unique(ZoneInfo) | .Ambiguous { earlier, later } | .Gap { before, after, gap_secs }
ZoneInfo { offset_secs: i32, is_dst: bool, abbrev: str }
```

**Important:** `std.time` has no public `DateTime -> Timestamp` constructor. You must compute
`days_from_civil(date) * 86400 + h*3600 + m*60 + s - offset_secs` and wrap in `Timestamp { ns: secs * 1e9 }`.
Use the `time` package's `resolve_civil` to get the offset (handles DST).

**Reusable day-window sketch (`src/spike_concurrency.blood`)**

```blood
pub struct DayWindow { pub start: std.time.Timestamp, pub end: std.time.Timestamp }

pub fn civil_to_utc(dt: std.time.DateTime, tz: time.TimeZone) -> Option<std.time.Timestamp> {
    let offset_secs: i64 = match tz.resolve_civil(dt) {
        .Unique(info) => info.offset_secs.to_i64()
        .Ambiguous { earlier, .. } => earlier.offset_secs.to_i64()   // DST policy: earlier
        .Gap { after, .. } => after.offset_secs.to_i64()             // DST policy: post-transition
    }
    let days: i64 = std.time.days_from_civil(dt.date)
    let local_secs: i64 = days * 86400i64
        + dt.time.hour.to_i64() * 3600i64
        + dt.time.minute.to_i64() * 60i64
        + dt.time.second.to_i64()
    let utc_secs: i64 = local_secs - offset_secs
    if utc_secs < -9_223_372_036i64 || utc_secs > 9_223_372_036i64 { return .None }
    .Some(std.time.Timestamp { ns: utc_secs * 1_000_000_000i64 })
}

pub fn day_window(day: std.time.Date, tz: time.TimeZone) -> Option<DayWindow> {
    let next: std.time.Date = std.time.add_days(day, 1i64)
    let start: std.time.Timestamp = civil_to_utc(midnight(day), tz)?
    let end: std.time.Timestamp = civil_to_utc(midnight(next), tz)?
    .Some(DayWindow { start, end })
}

pub fn jakarta_day_window(day: std.time.Date) -> Option<DayWindow>
    needs { std.sys.Fs } fails { time.TzError, std.sys.IoError } {
    let tz: time.TimeZone = time.load_system("Asia/Jakarta")?
    day_window(day, tz)
}
```

**Verified Jakarta window**

- `day = parse_date("2026-12-26")`, `Asia/Jakarta` (UTC+7, no DST):
  - `start` = `2026-12-25T17:00:00Z`
  - `end`   = `2026-12-26T17:00:00Z`
  - `between(start, end).ns == 86_400_000_000_000` (24h).
- RFC3339: `parse_rfc3339("2026-12-26T00:00:00+07:00")` formats as `2026-12-25T17:00:00Z`;
  `parse_rfc3339("2026-11-06T22:05:00.125+01:00")` -> `2026-11-06T21:05:00.125Z` (fraction preserved).

**Gotchas**

- `time.load_system` needs `std.sys.Fs`; in tests wrap in `provide { std.sys.Host } { ... }`.
  For fixed-offset zones, `time.TimeZone.fixed(25_200i32, "WIB")` is pure and needs no Fs.
- `Month`/`Day` are refined types (`u8 where ...`) with no `.to_u8()` method on the value;
  compare formatted output or pass to typed constructors.
- `std.time.local()` uses the program `Clock`'s system zone; for recap's configured
  `[general] timezone` (e.g. `"Asia/Jakarta"`) load the named zone via `time.load_system` and use
  `day_window`. Consider caching the loaded `TimeZone` per command run.
- Timezone names in config must be validated (path traversal is already guarded by
  `time.is_valid_zone_name`/`load_system`); fall back to system zone or error clearly.

## 4. `std.Json` derive + regex package

**`std.Json` derive (verified)**

```blood
@derive(Eq, Show, std.Json)
pub struct SpikeEvent {
    pub id: str
    pub source: str
    pub title: str = ""
    @std.Json(omit_empty: true) pub ended_at: Option<str> = .None
    @std.Json(omit_empty: true) pub note: Option<str> = .None
}
```

- `std.json.encode(e)` emits struct fields in declaration order; `Option` fields marked
  `@std.Json(omit_empty: true)` are omitted when `.None`, included as JSON string when `.Some(s)`.
- `std.json.decode<SpikeEvent>(json) fails { std.json.Bad }` fills missing optional fields from their
  defaults (`.None`) and rejects malformed/wrong-type input.
- Also available: `@std.Json(rename: "type")`, `@derive(std.Default, std.Json)`,
  `std.json.encode_pretty_*`, `std.json.Cursor` for dynamic JSON.
- Gotcha: `try std.json.decode<T>(s)` is refused; to capture a Result in a test write
  `try { std.json.decode<T>(s)? }` (the `?` is what `try` catches).

**Regex package**

Two distinct APIs:

1. Splitter/scanner API (`regex.pattern` + `regex.scanner` + `regex.end`) — pure, compiles and
   **links natively on the pinned toolchain** (used by the green smoke test):

```blood
pub fn tokenize_alnum(s: str) -> Vec<str> fails { regex.Refused } {
    let compiled: regex.Compiled = regex.pattern("[A-Za-z0-9]+|[\\s\\S]", regex.ascii())?
    let sc: regex.Scanner = regex.scanner(compiled)
    let d: [u8] = s
    let out: Vec<str> = Vec.new<str>()
    let i: u64 = 0u64
    while i < d.len {
        let e: u64 = regex.end(sc, d, i)
        out.push(s[i..e].clone())
        i = e
    }
    out
}
```

- `regex.pattern(text, regex.ascii()) -> regex.Compiled fails { regex.Refused }`; pattern must cover
  every byte (catch-all `[\\s\\S]` last); `^` anchors are refused by the splitter.
- `regex.end(scanner, bytes, i) -> u64` returns exclusive end of the piece at `i`; pass `[u8]`.
- Tested: `"ab 12!cd"` -> `["ab", " ", "12", "!", "cd"]`; anchored pattern returns `.Err`.

2. Matcher/captures API (`regex.Matcher.compile(...)`, `captures`, `find_all`) — **type-checks with
   `blood check` but currently fails to LINK on native macOS arm64 with Blood 0.0.28 + Apple clang 16**:

```blood
let m: regex.Matcher = regex.Matcher.compile(
    "^(?P<source>[a-z_]+):(?P<id>[A-Za-z0-9_-]+)$",
    regex.CompileOptions {},
)?
let .Some(caps) = m.captures(s) else { return .None }
let src: regex.Span = caps.name("source") ?? { return .None }
let id: regex.Span = caps.name("id") ?? { return .None }
.Some((s[src.lo..src.hi].clone(), s[id.lo..id.hi].clone()))
```

- APIs: `regex.is_match(m, s)`, `regex.find(m, s) -> Option<Span>`, `regex.find_all(m, s) -> buf<Span>`,
  `m.captures(hay) -> Option<Captures>`, `caps.name(name) -> Option<Span>`,
  `caps.text(caps, hay, idx)`. Spans are half-open byte offsets; slice with `.clone()` for owned `str`.
- `buf<T>` is not iterable directly; use `std.buf.view_of(spans)` for `for`.

**Native link blocker / workaround (important for porting)**

- `blood test` / `blood build` for any code that reaches `regex.Matcher.compile` (and `std.sort`
  string/radix specializations) fails at link with:

  ```text
  Undefined symbols for architecture arm64:
    "_inline-asm", referenced from:
        _blood$regex_regex.matcher_from_parsed...
        _blood$std.radix_msd_try_16384...
        _blood$std.sort_unstable_str_msd...
        _blood$std.sort_unstable_u64_kind...
  ```

- Root cause: generated LLVM IR contains empty inline-asm barrier calls
  `call i64 asm sideeffect "", "=r,0,~{memory}"(i64 ...)` (used by `std.sort`/`std.rt.black_box`).
  Apple clang 16 compiles those to a reference to an external symbol literally named `_inline-asm`.
  `blood check` passes (no link step); `--engine vm` passes because no native link.
- Verified: `blood test --engine vm` passes the `Matcher` named-capture test; the identical test fails
  default native linking; `blood test --engine vm` cannot be used for host-effect tests
  (`host effects require native execution`), so CLI/integration tests cannot all be moved to VM.
- **Porting recommendation / blocker:** before implementing regex-dependent collectors/LLM parsing in
  M1+, either fix the toolchain (newer clang/Blood where empty inline asm is lowered inline instead
  of `_inline-asm`, or link a stub), or avoid `regex.Matcher`/`std.sort` string paths in native builds
  and use `regex.pattern`/scanner or hand-written parsing. Do not assume regex matchers work in the
  shipped binary until this is resolved.

**Other 0.0.28 gotchas hit**

- `let mut x` is rejected (`old_syntax: let mut was removed`); use `let x` (locals are mutable until
  borrowed) even though the skill table still mentions `let mut`.
- No `+` on `str`; use interpolation or `let s = a.clone(); s.push(b)`.
- Array literal comparison to `Vec<str>` needs `.to_vec()` on the literal.
- `str` slices/`"x"` are already owned; `.to_owned()` is only for `view str`; use `.clone()`.
- Empty `test` helper `fail_msg` is `std.test.fail_msg` (unqualified not bound).

## Test status

- `blood check` -> `ok: check`
- `blood test` (default native) -> `picked=15 executed=... passed=15 failed=0 refused=0`
  (includes all 15 tests in `src/spike_concurrency_tests.blood`).
- `blood test --engine vm` -> pure tests pass; 3 host-effect tests refused by VM engine as expected.
