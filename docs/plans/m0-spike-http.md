# M0 Spike — HTTP/HTTPS + JSON + Process Spawn (Tasks 0.4, part of 0.5)

Branch: `spike-http` · Toolchain: Blood `0.0.28` (`~/.blood/bin/blood`) · Package manifest **unchanged**.

Files added:
- `src/spike_http.blood` — live HTTPS + keychain + process spawn + local mock HTTP server (`recap.spike_http`).
- `src/spike_http_tests.blood` — 14 deterministic tests (JSON/usage, Stub errors, loopback mock over both `ClientFetch` and `Client.Reactor`, git/security/timeout spawns).

Verification:
- `blood check` → `ok: check`
- `blood test` → `ok listed=0 picked=14 executed=… passed=14 failed=0 skipped=0 refused=0`
- `blood lint` → `ok: 0 lint findings`
- `blood build recap.spike_http.main -o /tmp/spike_http_bin` → built (with `ld: warning: ignoring duplicate libraries: '-lpthread'`).
- Live run (`/tmp/spike_http_bin`, Keychain key present) printed:
  ```
  process: git --version exit=0 stdout=git version 2.39.5 (Apple Git-154)
  process: security missing service -> None (nonzero handled cleanly)
  models: 2 model(s): deepseek-v4.1-flash glm-5.3
  chat: content=pong finish=stop
  usage: 15 in · 3 out · cost $0.000000 · Go allowance $0.000002 · list $0.000004 · billing go
  ```
- Fallback run (`RECAP_KEYCHAIN_DISABLE=1 /tmp/spike_http_bin`) printed:
  ```
  spike_http: no Keychain key; using local mock
  models: 2 model(s): deepseek-v4.1-flash glm-5.4
  chat: content=pong finish=stop
  usage: 12 in · 1 out · cost $0.000000 · Go allowance $0.000001 · billing go
  ```
  The key is never printed, logged, or embedded in errors. `GET https://opencode.ai/inference/go/openai/v1/models` returned 200 live (also `/inference/go/v1/models` returned 200; use the task-specified `/openai/v1/models` base for this spike).

---

## 1. Manifest / capability wiring

`package.blood` was already sufficient; **no manifest changes were needed**:

```blood
deps: [
    Dep { name: "http", source: .Blood, caps: [.Clock, .Fs, .Net, .Process, .Random, .Scheduler] }
    Dep { name: "crypto.awslc", source: .Blood, caps: [.Fs, .Random], allow_ffi: true }
    Dep { name: "tls.awslc", source: .Blood, caps: [.Fs, .Random], allow_ffi: true }
]
grants: [
    Grant { via: ["http", "schedule"], source: .Blood, caps: [.Clock] }
    Grant { via: ["http", "tls"], source: .Blood, caps: [.Fs] }
    Grant { via: ["http", "tls.io"], source: .Blood, caps: [.Fs, .Net] }
]
```

Notes:
- `tls.awslc` needs `allow_ffi: true` on its direct `Dep`; `grants` cover the transitive `http -> tls` / `tls.io` edges. `http` also pulls `schedule`, so the `schedule` grant is required.
- `crypto.awslc` is not referenced directly by this spike. `tls.awslc` statically links the shared `awslc` archives (same cache entry as `crypto.awslc`). Keep `crypto.awslc` in the manifest for later `std.crypto`/FFI work, but do not provide a `crypto.awslc` layer for TLS.
- Providing `tls.awslc.Sys` + `tls.awslc.Live` is required; `tls.Tls` has no default layer. `http.TlsNone` does not work for HTTPS.
- Tests get `test_caps` / `provide` at the test root; `http.Client.Stub(.empty())` needs no host services at all.

## 2. HTTPS wiring — and a 0.0.28 link bug

The README's exact live wiring is:

```blood
provide { http.Client.Host, tls.awslc.Sys, tls.awslc.Live } {
    // http.Client.Host = { std.sys.Host, std.tasks.PoolTasks, http.DnsLookup, http.Client.Live }
}
```

**Gotcha in Blood 0.0.28 on macOS arm64:** `blood build recap.spike_http.main` failed to link whenever the **main binary** included `http.Client.Host` / `http.Client.Live` / `http.Client.Reactor` (even with only the mock branch using Reactor):

```
Undefined symbols for architecture arm64:
  "_inline-asm", referenced from:
      _blood$http_http.reactor_open_once_… in …
      _blood$http_http.reactor_wait_from_step_… in …
```

This is a compiler/LLVM stack-probe lowering issue in the generated reactor functions (`"probe-stack"="inline-asm"`), not an API mistake. The same `http.Client.Reactor` code links and passes inside `blood test --engine native`, but fails in a built `main` binary. `blood build --dev` fails the same way.

**Working main wiring (used in `spike_http.blood`):** `http.ClientFetch`, which is single-hop buffered HTTP/1.1 over TLS and also exposes the `http.Client` seam:

```blood
provide {
    std.sys.Host,
    http.DnsLookup,
    tls.awslc.Sys,
    tls.awslc.Live,
    http.ClientFetch(http.ClientFetchConfig.default()), // fail-closed: allow_http=false, allow_private_ips=false
} {
    // http.Client.execute / ClientRequest builders work unchanged.
}
```

For the local loopback mock, opt in explicitly (tests use both providers):

```blood
http.ClientFetchConfig { allow_http: true, allow_private_ips: true }
// or:
http.ClientReactorConfig.default().with_allow_http(true).with_allow_private_ips(true)
```

Both `ClientFetchConfig` fields are public; there is **no** `with_allow_private_ips` on `ClientFetchConfig` (only `.with_allow_http` exists). Use a struct literal.

For `http.Client.Reactor` (tests) you also need `std.tasks.PoolTasks` provided because the layer `needs { std.tasks.Tasks }`:

```blood
provide {
    std.sys.Host, std.tasks.PoolTasks, http.DnsLookup,
    tls.awslc.Sys, tls.awslc.Live,
} {
    provide { http.Client.Reactor(http.ClientReactorConfig.default().with_allow_http(true).with_allow_private_ips(true)) } { … }
}
```

## 3. Request builder, headers, timeouts, errors

Exact working snippets (from `src/spike_http.blood`):

```blood
pub fn api_timeout() -> http.ClientTimeout {
    http.ClientTimeout { connect_ms: 5_000, headers_ms: 30_000, total_ms: 30_000, idle_ms: 30_000 }
}

let r = http.ClientRequest.get("${base}/models")
    .with_timeout(api_timeout())
    .with_max_response_bytes(2 * 1024 * 1024)
    .with_header("User-Agent", "recap/0.1.0")?
    .with_header("x-opencode-session", "recap-spike-http")?
// Authorization: use .with_bearer(key)? (preferred) or .with_header("Authorization", "Bearer $key")?
match api_key { .Some(key) => r.with_bearer(key)?, .None => r }

let r = http.ClientRequest.post("${base}/chat/completions")
    .with_timeout(api_timeout())
    .with_max_response_bytes(2 * 1024 * 1024)
    .with_header("User-Agent", "recap/0.1.0")?
    .with_header("x-opencode-session", "recap-spike-http")?
    .with_header("Content-Type", "application/json")?
    .with_json_body(body) // body is pre-encoded JSON text; implies content-type if absent
```

- `http.Client.execute(req)` returns buffered `http.ClientResponse { status, headers, body, method, url }`; `resp.text()` / `resp.json<T>()` / `resp.filter_status_ok()` consume it. Save `resp.status` before moving it into `.text()`.
- Timeouts: `http.ClientTimeout` phases are `Connect`, `Header`, `Idle`, `Total` (`http.TimeoutPhase`). `ClientTimeout.default()` is 10s/30s/60s/30s; `ClientTimeout.streaming()` is 10s/120s/0/60s. `0` disables a phase. `with_timeout` is per request; `with_max_response_bytes` caps the buffered body (default 8 MiB).
- `http.Client` is a `shareable service`; helper functions only declare `needs { http.Client }`.
- `http.RequestOptions` also exists for `Client.get(url, options)`: `{ bearer: Option<str>, headers: Vec<(str,str)>, timeout: Option<ClientTimeout>, max_response_bytes: Option<u64> }`. The `ClientRequest` builder is more explicit.
- Default transport policy is fail-closed: cleartext `http://` fails `RequestError.Insecure`; loopback/private IPs fail `RequestError.PrivateAddress` unless opted in.

Error shapes (exact):

```blood
pub enum http.ClientError {
    Request { method: http.Method, url: str, kind: http.RequestError }
    Response { method: http.Method, url: str, status: u16, headers: http.ClientHeaders, body: Vec<u8>, kind: http.ResponseError }
}
// RequestError variants: InvalidUrl{detail}, InvalidHeader{err}, Insecure, PrivateAddress{host,addr},
//   Downgrade{target}, BadRedirect{detail}, TooManyRedirects{max}, Connect{detail}, Dns{host,detail},
//   Tls{kind: TlsErrorKind, detail}, Timeout{phase: TimeoutPhase}, Cancelled, Transport{detail}, BodyRead{detail}
// TlsErrorKind: Disabled | Handshake | BadCert | UnknownCa | HostnameMismatch | Expired | Protocol | Closed
// ResponseError: Status | BodyTooLarge{seen,max} | Decode{detail} | Malformed{detail}
```

`http.ClientResponse.json<T>()` fails `ClientError.Response { kind: .Decode { detail } }`; `.text()` fails `.Decode` on invalid UTF-8. `http.ClientError.status()` returns `Option<u16>`, `.is_retryable()`, `.describe()` are available.

The spike wraps these into `ApiError { Transport{detail}, Http{status,detail}, Decode{detail}, MissingContent{finish_reason}, MissingModelsList }` (`@derive(Eq, Show)`); `map_client_error` shows how to inspect `.Timeout { phase }`, `.Tls { kind, detail }`, `.Dns`, `.Connect`, etc. Use `match move err` when moving string payloads out of `ClientError` to avoid `view_escapes`.

## 4. JSON + usage parsing

`@derive(std.Json)` supports defaults, `Option<T>`, unknown-field skipping, and field attrs:

```blood
@derive(std.Json, Eq, Show)
pub struct ChatRequest {
    model: str
    messages: Vec<ChatMessageIn>
    temperature: f64
    max_tokens: u64
    stream: bool
    @std.Json(omit_empty)   // omit key when None
    reasoning_effort: Option<str>
}
```

- Request body: build typed `ChatRequest`, then `std.json.encode(req)` → `with_json_body(body)`.
- `reasoning_effort: "none"`, `model: "deepseek-v4.1-flash"`, `max_tokens: 16`, `stream: false`, `temperature: 0.2` worked live.
- Response content: `std.json.decode<ChatResponse>(text)` with `choices: Vec<ChatChoice>` / `message.content: Option<str>` / `finish_reason: Option<str>`. Use `parsed.choices.get_cloned(0)` before moving fields (get_view yields views; `Vec.get` fails/traps patterns differ). Empty/null content → `MissingContent` with `finish_reason` hint (matches Rust's `finish_reason=length` behaviour).
- Models: `std.json.Value.parse(text)` + `Value.get`/`get_view` is the right tool for tolerant parsing (Rust skips entries without a non-empty `id`; `.at_view(i)` avoids iterating `buf<Value>`). `std.json.Value.List` payload is `buf<Value>`, which `for x in items` does **not** accept.
- Usage: parse with `std.json.Value` exactly like `src/summarize/llm.rs::parse_chat_usage`:
  - `usage.prompt_tokens` / `completion_tokens` may be integers or floats → accept `as_u64()` or finite non-negative `as_f64()` rounded via `std.f64.round(f).to_u64()`.
  - Optional `total_tokens`, `prompt_tokens_details.cached_tokens`, `completion_tokens_details.reasoning_tokens`, `cost`.
  - Go extras under `usage.opencode`: `billing_source` (trim/non-empty), `list_cost`, `allowance`.
  - Return `None` when both prompt and completion token counts are absent/non-numeric.
- Formatting tokens (`format_token_usage`) matches Rust exactly:
  - Thousands separators via byte loop (`fmt_thousands`), output `1,876 in · 412 out (cached 256, reasoning 0) · cost $0.000000 · Go allowance $0.000520 · billing go`.
  - `std.text.fmt_f64_fixed(x, 6)` for 6-decimal money (there is **no** `"{:.6}"` format spec and no `+` on `str`; use `mut s.push(...)`).
  - Duplicate list price is omitted when `|allowance - list| <= 1e-9` (test covers differing list price).
- Gotchas hit while writing:
  - `let mut` does not exist (`let` locals are mutable); pass `mut x` at call sites.
  - `if let .Some(x) = v` is invalid; use `if v is .Some(x)` or `let .Some(x) = v else { … }`.
  - Inside `"${...}"` do not escape quotes; nested function calls in `${}` can render literally inside `push` — assign to a local or split into multiple `push` calls. `$$` is a literal `$`, but `$${...}` is not how you prefix an interpolated value.
  - `str` has `.trim()`, `.starts_with`, `.ends_with`, `.contains`, `.find_sub_in`, `.lines`, `.split`, `.len`; there is no `.trim_end_matches` and no `.to_owned()` on `str` (use `.clone()`; `.to_owned()` is for `view`).
  - `str` function params are read borrows; `.clone()` when storing into an owned struct/field.

## 5. Process spawning + Keychain

Working helpers (`run_captured`, `keychain_lookup`):

```blood
let cmd = std.sys.command("security")
for a in ["find-generic-password", "-s", service.clone(), "-a", account.clone(), "-w"] {
    std.sys.arg(mut cmd, a)
}
if timeout_ms > 0 { std.sys.timeout(mut cmd, timeout_ms * 1_000_000) }
let out = std.sys.Process.run_status(cmd)? // Result<Output, IoError>, never fails Nonzero
```

- Services: `needs { std.sys.Process }` (and `std.sys.Env` for `Env.var("USER")`). `std.sys.command(program)` + `std.sys.arg(mut cmd, arg)`; args are not including the program. `std.sys.in_dir(mut cmd, cwd)` sets cwd.
- Output: `std.sys.Output { status: std.sys.Exit, stdout: str, stderr: str, timed_out: bool, elapsed_ms: u64 }`. `stdout`/`stderr` are lossily UTF-8 decoded; use `std.sys.run_bytes(cmd, limit)` for exact binary bytes (`BytesOutput`).
- Exit: `std.sys.Exit.Code { code: u8 } | .Signal { number: u8 } | .Unknown`.
- `Process.run_status(cmd)` returns nonzero statuses as data (exit code in `out.status`), and timeout sets `out.timed_out = true`; `spike_http.run_captured` maps `timed_out` to `Err(std.sys.io(.TimedOut, program))` (test asserts `IoError.kind == .TimedOut` after `/bin/sleep 5` with 100 ms budget). `Process.run(cmd)` instead fails `std.sys.Nonzero { output: Output }` for nonzero exit, and `std.sys.IoError` for spawn/timeout.
- `git --version` → `status == .Code { code: 0 }`, `stdout.starts_with("git version ")`.
- Keychain pattern (parity with Rust):
  - account = `USER` trimmed, fallback `"recap"`; service `recap-opencode-go`.
  - `security find-generic-password -s recap-opencode-go -a <user> -w`, 5 s timeout; on spawn error, timeout, nonzero exit (missing item), or empty trimmed stdout → `None`.
  - `RECAP_KEYCHAIN_DISABLE=1` short-circuits to `None` (tests/fallback).
  - **Never** print/log `stdout` or the key; only presence/source is reported by callers.
  - Live check: key was present (exit 0) and used only in `Authorization: Bearer`; missing-service probe (`recap-opencode-go-missing-spike`) returned exit nonzero and `None` cleanly.

## 6. Local mock HTTP server (Blood-only fallback)

`serve_mock(listener, expected)` accepts `expected` sequential connections on a `std.sys.Net.listen(SocketAddr.localhost(0), ListenOptions { backlog: 4 })` listener, reads headers + `Content-Length` body with `Net.recv_upto`, validates:
- `Authorization: Bearer test-key`, `User-Agent: recap/0.1.0`, `x-opencode-session: recap-spike-http`,
- POST JSON `model=deepseek-v4.1-flash`, `reasoning_effort="none"`, `max_tokens=16`, `stream=false`, 2 messages,
then replies `Connection: close` with models JSON (including an entry without `id` to test skipping) or Go-style chat JSON with usage.

Concurrency pattern that compiles and links:

```blood
let listener = std.sys.Net.listen(std.sys.SocketAddr.localhost(0), std.sys.ListenOptions { backlog: 4 })?
defer std.sys.Net.close_quiet(move listener)
let port = std.sys.Net.local_port(listener)?
scope {
    let task = fork { try serve_mock(listener, 2) }   // listener is a read borrow; outer owns/closes it
    // client calls; do NOT use `?` directly here after forking —
    // a scope early-exit skips Task.join and leaves the linear Task unconsumed.
    // Store the Result with match, then join:
    let joined = std.tasks.Task.join<Result<(), std.sys.IoError>, std.tasks.NoError>(move task)
    assert joined is .Ok(.Ok(()))
}
```

- `std.os.Fd` is `linear`: `defer std.sys.Net.close_quiet(move client)` in the per-connection helper; listener closed by outer `defer` after join.
- `fork` must appear inside `scope { ... }` in a function with `needs { std.tasks.Tasks }` (or a test with `provide { std.tasks.PoolTasks }`).
- `std.sys.Net.send(fd, std.bytes.of_str(response))` accepts the borrowed bytes.

## 7. Porting recommendations for M4 (LLM) and M2/M3 process callers

1. **HTTP transport:** use `http.ClientFetch(ClientFetchConfig.default())` for the 0.0.28 main-binary path (works and links); keep `http.Client.Request`/`Client.execute`/`ClientResponse` code identical so switching to `http.Client.Host` later is a one-line `provide` change once the Reactor `_inline-asm` link bug is fixed/upgraded. For local mock tests, `ClientFetchConfig { allow_http: true, allow_private_ips: true }` or `ClientReactorConfig` + `PoolTasks`.
2. **LLM module layout:** port `api_timeout`, `models_endpoint`/`chat_endpoint`, request builders, `execute_text`, `parse_models`, `parse_chat_response`, `parse_chat_usage`, `format_token_usage`, and `ApiError` nearly verbatim from `spike_http.blood`. The live response already confirms `usage.opencode.{list_cost, allowance, billing_source}` and differing `list`/`allowance` formatting.
3. **Key store:** reuse `run_captured` + `keychain_lookup` for `security find/add/delete-generic-password` (add `-w <key>` over stdin/args carefully; never log argv containing secrets if tracing). Keep `RECAP_KEYCHAIN_DISABLE=1` honored for tests and the mock fallback.
4. **Collectors (`glab`, `gh`, `git`, `security`):** use `run_captured(program, args, timeout_ms)`; inspect `ProcessResult.status` with `exit_ok` or match `.Signal` for crashes; map timeout to `IoKind.TimedOut`. For binary output use `std.sys.run_bytes`.
5. **Mock LLM server:** the Blood loopback mock in `spike_http.blood` is enough for unit tests without network; for integration/fixture tests `tests/mock_llm.py` may still be convenient for arbitrary endpoints/ports, but the Blood server avoids Python dependency and proved header/body assertions end-to-end.
6. **Do not touch `package.blood`** for this area; existing `http` + `crypto.awslc` + `tls.awslc` deps/grants are already correct. `tls.awslc` must be provided as `tls.awslc.Sys, tls.awslc.Live` at the root (`main`/test), and the root must include `std.sys.Host`, `http.DnsLookup` (and `std.tasks.PoolTasks` for Reactor / forks).
7. **Blockers/risks to track:** the `_inline-asm` native link failure for `http.Client.Host`/`Reactor` in main binaries on 0.0.28 macOS arm64 (workaround: `ClientFetch`); no other blockers found for HTTP, TLS, JSON, process spawn, or Keychain.
