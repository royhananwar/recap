# M0 Task 0.3 Spike — bsqlite / sql.sqlite against the Recap SQLite DB

- **Branch:** `spike-bsqlite`
- **Toolchain:** Blood `0.0.28` (`#43475fb3`, store vintage `#b6a0044a`)
- **Deliverables:** `src/spike_bsqlite.blood`, `src/spike_bsqlite_tests.blood`
- **Status:** all 7 spike tests pass; `blood check` and `blood lint` clean (0 findings).

## Result summary

Proven against a temp-dir snapshot copy of the real `~/.local/share/recap/recap.db`
(never opened by the test; source size + mtime asserted unchanged):

- `PRAGMA user_version` = `1` via bsqlite, `sql.sqlite.Sqlite.pragma_i64`, and stock `sqlite3` CLI.
- `SELECT count(*) FROM events` = `6296`, identical across bsqlite, `sql`/`sql.sqlite`, and `sqlite3` (3.43.2 on this machine).
- `PRAGMA journal_mode` = `wal` (the existing DB is already WAL mode); bsqlite opens the main file cleanly.
- The exact v1 migration DDL from the rewrite plan (§3.2) runs as a no-op on the existing v1 DB: `user_version` stays 1, event count stays 6296, `sqlite_master` object count unchanged (17 objects).
- Insert / update / delete inside one transaction works and is visible after reopening; a failing transaction rolls back.
- WAL-mode write then close/reopen works for both direct bsqlite and `sql.sqlite` (`wal_checkpoint` + reopen verify value).
- `ON CONFLICT(id) DO UPDATE SET ... excluded.*` (the exact `upsert_events` shape from `src/db.rs`) works through both APIs, including setting nullable columns back to `NULL`.
- Nullable columns decode to `Option<str>` = `.None` with `@derive(sql.Row)` on SQL `NULL`, and to `OwnedVal.Null` / `as_str() == None` on the raw bsqlite API.

## Manifest change (strictly required)

To call the bsqlite API directly, `bsqlite` must be a direct dependency instead of
only a transitive dependency of `sql.sqlite`. Exact change in `package.blood`:

```diff
     deps: [
+        Dep { name: "bsqlite", source: .Blood, caps: [.Clock, .Fs, .Random, .Stdio] }
         Dep { name: "sql", source: .Blood, caps: [.Clock] }
```
and removed the now-redundant transitive grant:
```diff
     grants: [
-        Grant { via: ["sql.sqlite", "bsqlite"], source: .Blood, caps: [.Clock, .Fs, .Random, .Stdio] }
         Grant { via: ["http", "schedule"], source: .Blood, caps: [.Clock] }
```
`blood pkg lock --offline` also added `ref: "refs/tags/v0.0.28"` to the existing
`bsqlite` entry in `package.lock` (one line). No versions/hashes changed.

## Build-environment gotcha (blocker for `blood test` on this machine)

The default PATH uses `/usr/bin/clang` = **Apple clang 16.0.0** (CommandLineTools).
Large bsqlite functions (e.g. `Database.open_with_key`, 7 KB+ stack frame) get
LLVM `probe-stack="inline-asm"`. Apple clang 16 compiles that to an undefined
Mach-O symbol `_inline-asm`, so native link fails:

```
Undefined symbols for architecture arm64:
  "_inline-asm", referenced from:
      _blood$bsqlite_bsqlite.Database.open_with_key_... in ...
```

Xcode's clang 17 (`/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/clang`)
compiles it correctly (`probe-stack="__chkstk_darwin"`), and Blood honors `BLOOD_CC`:

```sh
export PATH="$HOME/.blood/bin:$PATH"
export BLOOD_CC=/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/clang
blood check
blood test
```

Without `BLOOD_CC` pointing at Clang 17+, every native test/build touching bsqlite
fails to link. `--engine vm` refuses host effects (`host effects require native execution`).
This is an environment/toolchain requirement, not a package bug; CI/dev docs should
require Clang 17+ (or export `BLOOD_CC`) for this repo.

## Working snippets (exact APIs)

### 1. Snapshot copy (never open the original)

```blood
// std.sys.Fs.copy_file(from, to) -> u64 copied bytes, fails std.sys.IoError
let dest = std.path.join(dest_dir, "recap.db")
let _ = std.sys.Fs.copy_file(source, dest)?
```

`Fs.copy_file` is available directly on `std.sys.Fs` (no need to read+write 7.7 MB manually).
Check presence with `try std.sys.Fs.lstat(source)` (`IoKind.NotFound` when absent); `Stat`
exposes `.len` and `.modified.ns` if you want to assert the source was untouched.

### 2. Direct bsqlite: read, pragmas, params, nullable cells

```blood
let db = bsqlite.Database.open(path)?        // read-only snapshot + catalog
defer bsqlite.Database.close(move db)
let rs = db.query("PRAGMA user_version")?     // RowSet
let .Some(cell) = rs.cell(0, 0) else { fail bsqlite.Error.Corrupt }
let .Some(n) = cell.as_i64() else { fail bsqlite.Error.Corrupt }

let rs = db.query_params(
    "SELECT ended_at, title FROM events WHERE id = ?",
    [bsqlite.OwnedVal.text(id)],
)?
// SQL NULL: cell.is_null() == true, cell.as_str() == .None
// OwnedVal variants: Null, Int(i64), Real(f64), Text(Vec<u8>), Blob(Vec<u8>)
// Constructors: OwnedVal.text(str), OwnedVal.Int(i64), OwnedVal.Real(f64),
//               OwnedVal.Null, OwnedVal.blob([u8]), OwnedVal.bool(bool)
```

`Database.open_rw(path)` opens a writer (creates on first commit; creates parent dirs);
`Database.open_writer(path, scratch)` uses an explicit spill directory (use `""` for the DB
parent). Writers refuse `Database.open` DML; readers accept no-op `IF [NOT] EXISTS` DDL.

### 3. Direct bsqlite: transaction + upsert + verification

```blood
let db = bsqlite.Database.open_rw(path)?
defer bsqlite.Database.close(move db)
let proof = db.transaction_immediate(|mut tx: bsqlite.Database| -> i64 {
    let ins = tx.exec_params(
        "INSERT INTO events (id, source, kind, started_at, ended_at, project_id, title, payload_json, confidence, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) ON CONFLICT(id) DO UPDATE SET source = excluded.source, kind = excluded.kind, started_at = excluded.started_at, ended_at = excluded.ended_at, project_id = excluded.project_id, title = excluded.title, payload_json = excluded.payload_json, confidence = excluded.confidence",
        [bsqlite.OwnedVal.text(id), bsqlite.OwnedVal.text("codex"), bsqlite.OwnedVal.text("prompt"),
         bsqlite.OwnedVal.text("2026-12-31T09:00:00Z"), bsqlite.OwnedVal.Null,
         bsqlite.OwnedVal.text("proj-spike"), bsqlite.OwnedVal.Null,
         bsqlite.OwnedVal.text("{}"), bsqlite.OwnedVal.Real(0.75),
         bsqlite.OwnedVal.text("2026-12-31T09:00:01Z")],
    )?
    let upd = tx.exec_params("UPDATE events SET title = ? WHERE id = ?",
        [bsqlite.OwnedVal.text("updated"), bsqlite.OwnedVal.text(id)])?
    let del = tx.exec_params("DELETE FROM events WHERE id = ?", [bsqlite.OwnedVal.text(other_id)])?
    ins + upd + del
})?
```

- `Database.transaction` is `BEGIN` (deferred); `transaction_immediate` is `BEGIN IMMEDIATE`.
- Both commit on normal return and roll back when the closure returns an error; nested
  `transaction` fails `Error.Transaction` without rolling back the outer tx.
- `exec` accepts a multi-statement script and returns `Outcome` (`outcome.changes`),
  does not auto-wrap in a transaction and does not roll back at end of input.
- `exec_params` returns `i64` changed rows; `query_params` returns `RowSet`;
  `returning_params`/`returning` return a `RowSet` for `RETURNING`.
- Parameter slots: `?`, `?NNN` (1-based), and named bindings; arity mismatch = `Error.Usage`.

### 4. sql / sql.sqlite: typed rows, nullable columns, interpolation, transactions

```blood
@derive(sql.Row)
pub struct EventRow {
    pub id: str,
    pub source: str,
    pub kind: str,
    pub started_at: str,
    pub ended_at: Option<str>,
    pub project_id: Option<str>,
    pub title: Option<str>,
    pub payload_json: str,
    pub confidence: f64,
    pub created_at: str,
}

provide { std.sys.SystemFs, std.sys.Clock.Live, std.sys.Random.Live } {
    provide { sql.sqlite.Open(db_path, .{}) } {
        // sql.Db and sql.sqlite.Sqlite are both provided by Open.
        let n = sql.scalar<i64>("SELECT count(*) FROM events", [])?   // function form: SQL text + [Val]
        let row = sql"SELECT id, title, ended_at FROM events WHERE id = ${id}".query_opt<EventRow>()?
        // row.title is Option<str>: .None for SQL NULL, .Some(str) for TEXT.

        let proof = sql.tx_write(|mut tx: sql.Tx| -> i64 {
            let a = tx.exec(
                sql"INSERT INTO events (id, source, kind, started_at, ended_at, project_id, title, payload_json, confidence, created_at) VALUES (${id_a}, ${"codex"}, ${"prompt"}, ${"2026-12-31T10:00:00Z"}, ${sql.null()}, ${"proj-spike"}, ${sql.null()}, ${"{}"}, ${0.5f64}, ${"2026-12-31T10:00:01Z"})",
            )?
            let u = tx.exec(sql"UPDATE events SET title = ${"updated"} WHERE id = ${id_a}")?
            let d = tx.exec(sql"DELETE FROM events WHERE id = ${id_b}")?
            a + u + d
        })?
    }
}
```

- `sql"..."` is a `Query`; run it with methods: `.exec() -> i64`,
  `.query_as<T>() -> Vec<T>`, `.query_one<T>()`, `.query_opt<T>()`,
  `.scalar<T>()`, `.scalar_opt<T>()`, `.returning_one/opt/all<T>()`.
  (Top-level `sql.exec(str, [Val])` takes SQL **text** + values, not a `Query`.)
- Inside `sql"..."`: `$name` / `${expr}` are bound parameters (never interpolated);
  `sql.null()`, `sql.int(i64)`, `sql.real(f64)`, `sql.text(str)`, `sql.bool(bool)`,
  `sql.bytes([u8])`, `sql.list(xs)`, `sql.ident(name)`, `sql.frag(text)`.
- `@derive(sql.Row)` matches by column name (all fields listed in SELECT must match
  field names or use `@sql.Row(column: "ord")`); extra columns ignored; missing column =
  `sql.Error.Decode`; `Option<T>` decodes SQL `NULL` to `.None`; `bool` maps SQLite 0/1.
- `query_one` fails `sql.Error.NotFound` on 0 rows and `sql.Error.Decode` on >1 row;
  `query_opt` returns `.None` on 0 rows.
- Text columns are UTF-8 validated on read: invalid UTF-8 is `sql.Error.Decode` (unlike
  bsqlite `OwnedVal.as_str()` returning `.None`).
- `sql.tx` = deferred, `sql.tx_write` = `BEGIN IMMEDIATE`, `sql.tx_with(mode, ...)`;
  return commits, failure rolls back. Nested transactions must be inside
  `provide { sql.InTx(tx.id()) } { ... }` at a `needs { sql.Db }` function boundary.
- `Tx.exec(Query)` returns `i64`; a closure returning `()` needs `let _ = tx.exec(...)?`
  on the last call (or trailing `()`), otherwise type mismatch expected `()` found `i64`.

### 5. Migration (PG `user_version`, not `sql.migrate`)

Do **not** use `sql.migrate`: it creates/checks a `schema_migrations` table with checksums
and does not read/write Recap's `PRAGMA user_version`; it is incompatible with the
existing Recap DB format.

Exact v1 DDL runs as a no-op through both layers:
```blood
// direct bsqlite
let db = bsqlite.Database.open_rw(path)?
defer bsqlite.Database.close(move db)
let outcome = db.exec(V1_MIGRATION_SQL)?   // CREATE TABLE/INDEX IF NOT EXISTS all no-op
assert outcome.changes == 0

// sql layer (outside a transaction)
provide { sql.sqlite.Open(path, .{}) } {
    sql.exec_script(V1_MIGRATION_SQL)?      // bsqlite db.exec; each statement autocommits
    sql.sqlite.Sqlite.pragma_exec("user_version = 1")?
}
```
`sql.exec_script` runs the script via bsqlite `exec`; it is **not atomic** (statements
autocommit individually; `BEGIN` in the script fails/rolls back with `Transaction`), so
it is fine for idempotent `IF NOT EXISTS` DDL but not a true transactional migration.

For atomic DDL + version bump, `sql.tx_write` with one `sql.frag(statement)` per DDL
statement plus `PRAGMA user_version = 1` works (verified: rollback on error removes both
the table and the version change):
```blood
sql.tx_write(|mut tx: sql.Tx| -> () {
    let _ = tx.exec(sql.frag("CREATE TABLE IF NOT EXISTS events (...)"))?
    let _ = tx.exec(sql.frag("CREATE TABLE IF NOT EXISTS sessions (...)"))?
    // ... remaining v1 statements ...
    let _ = tx.exec(sql.frag("PRAGMA user_version = 1"))?
})?
```
`Sqlite.pragma_i64("user_version")` / `pragma_str("journal_mode")` / `pragma_exec(...)`
take a pragma name/body **without** the leading `PRAGMA` keyword and must be called
outside an open `sql.tx`/`Db.begin` (they acquire the sole writer pool connection).

`sql.sqlite.Open(path, .{})` sets `journal_mode = WAL`, `synchronous = NORMAL`,
`foreign_keys = ON`, `busy_timeout = 5000` — matching `src/db.rs::Db::open` exactly.
`Open` options: trailing labeled args or `.{}` (`readers: u64 = 0`, `busy_ms: u64 = 5000`,
`stmt_cache: .Lru { cap: 64 } | .Off`, `trusted: false`, `scratch: .None`). Use
`trusted: true` only for caller-vouched local files (skips full B-tree/freelist admission;
not needed for a 7.7 MB DB).

### 6. WAL-mode write then reopen

```blood
// direct bsqlite
{
    let db = bsqlite.Database.open_rw(path)?
    defer bsqlite.Database.close(move db)
    let _ = db.exec("PRAGMA journal_mode=WAL")?
    let _ = db.exec("CREATE TABLE wal_probe(k INTEGER PRIMARY KEY, v TEXT NOT NULL)")?
    let _ = db.exec_params("INSERT INTO wal_probe(k, v) VALUES (?, ?)",
        [bsqlite.OwnedVal.Int(1), bsqlite.OwnedVal.text("wal-direct")])?
} // last-connection close checkpoints WAL into main and removes -wal/-shm
let db2 = bsqlite.Database.open(path)?
// journal_mode still "wal"; SELECT v FROM wal_probe works
```
`sql.sqlite.Open` always uses WAL (`Sqlite.pragma_str("journal_mode")` returns `"wal"`),
supports `Sqlite.wal_checkpoint()` / `wal_checkpoint_mode(.Passive|.Full|.Restart|.Truncate)`.

## Clock and random seeding requirements

### Direct bsqlite
- **Clock:** stopped at `2026-12-15 16:00:00 UTC` until you call
  `db.set_clock_wall_ns(std.sys.Clock.wall().ns)`. Affects `'now'`, `CURRENT_DATE`,
  `CURRENT_TIME`, `CURRENT_TIMESTAMP`, and column defaults. Call it before **each**
  statement that needs current time (the clock stays at the value you set). `'localtime'`
  is UTC unless `db.set_zone_offset_s(offset_s)` is called. Observed: default
  `SELECT CURRENT_TIMESTAMP` = `"2026-12-15 16:00:00"`; after `set_clock_wall_ns` with
  `std.sys.Clock.Fixed` = `"1970-01-01 00:00:00"`.
- **Random:** connection starts unseeded; `SELECT random()` fails
  `bsqlite.Error.UnseededRandom` until `db.seed_random()?` (needs `std.sys.Random`) or
  `db.set_random_seed([u8; 32])` (explicit 32-byte seed, e.g. deterministic tests/Wasm).
  `seed_random` draws 32 bytes from `std.sys.Random`.

### sql.sqlite
- `Open` / `Memory` / `OpenBytes` / `MemoryWith` **require** `std.sys.Clock` and
  `std.sys.Random` (in `main` auto-wired to `Live`; in tests/non-main provide
  `std.sys.Clock.Fixed`/`.Live` and `std.sys.Random.Fixed`/`.Live` or declare `needs`).
- The layer stamps UTC wall from `std.sys.Clock.wall()` before each statement/run/batch op,
  `commit`, and once on entry to `exec_script`, and seeds every opened/reopened
  connection with 32 fresh bytes from `std.sys.Random`. Test with `Clock.Fixed`:
  `SELECT CURRENT_TIMESTAMP` = `"1970-01-01 00:00:00"`.
- `'localtime'` / `'utc'` modifiers remain at UTC offset 0 (same as bsqlite real-clock
  mode; the layer does not call `set_zone_offset_s`). Recap timestamps are formatted in
  Rust/Blood (`src/util.blood`) and stored as strings, so keep timezone conversion in
  `util`, not in SQL `'localtime'`.

## API comparison: `bsqlite` direct vs `sql` + `sql.sqlite`

| Concern | `bsqlite` direct | `sql` / `sql.sqlite` |
|---|---|---|
| Open file | `Database.open(path)` reader; `open_rw(path)` / `open_writer(path, scratch)` writer; no built-in WAL/synchronous/FK pragmas (must `exec` them yourself) | `provide { sql.sqlite.Open(path, .{}) }` sets WAL + `synchronous=NORMAL` + `foreign_keys=ON` + `busy_ms=5000`, matches Rust `Db::open`; provides `sql.Db` + `sql.sqlite.Sqlite`; closes/rolls back on scope exit |
| Params | `[OwnedVal]` arrays, `?` / `?NNN` / named; `OwnedVal.Text` is raw bytes; manual `.Null` | `sql"..."` with `$x`/`${expr}` or text+`[sql.Val]`; auto typed constructors; `sql.null()`; bool binds 1/0 |
| Reading rows | `RowSet.cell(row,col) -> Option<view OwnedVal>` + `.as_i64/as_f64/as_str/as_blob`; manual null checks; `as_str` returns `None` on ill-formed UTF-8 | `@derive(sql.Row)` structs matched by column name; `Option<T>` for nullable; `query_one/query_opt/query_as/scalar_opt`; UTF-8 invalid = `Decode`; extra cols ignored, missing col = `Decode` |
| Writing | `exec_params` -> `i64` changes; `exec` multi-statement script; `returning_params` for RETURNING; `ON CONFLICT ... excluded.*` works | `sql.exec(str, [Val])` / `sql"..." .exec()` -> `i64`; `tx.exec`/`returning_*`; same `ON CONFLICT ... excluded.*` verified with bound params |
| Transactions | `Database.transaction` (deferred) / `transaction_immediate` (`BEGIN IMMEDIATE`), closure returns value, rollback on failure, non-nesting; savepoints via manual SQL | `sql.tx`/`sql.tx_write`/`sql.tx_with(mode, ...)`; commits/rolls back; nested via `provide { sql.InTx(tx.id()) }`; `sql.tx_retry(attempts, ...)` retries Busy/Timeout; errors classified (`UniqueViolation`, `ForeignKeyViolation`, `NotFound`, `Decode`) |
| Errors | `bsqlite.Error` enum (`Io`, `Corrupt`, `Sql { at }`, `Constraint`, `Busy`, `UnseededRandom`, ...); constraints all `Constraint` unless check `last_constraint_kind()` | `sql.Error` enum (`Connection`, `Busy`, `Timeout`, `UniqueViolation`, `ForeignKeyViolation`, `Constraint`, `Syntax`, `NotFound`, `Decode`, ...) — maps cleanly to Recap failures |
| Pragmas | `query("PRAGMA user_version")` or `exec` | `Sqlite.pragma_i64("user_version")`, `pragma_str("journal_mode")`, `pragma_exec("user_version = 1")` (outside tx), `wal_checkpoint*` |
| Migration | `db.exec` script; transaction via `Database.transaction_immediate` around script + `PRAGMA user_version = 1` (true atomic) | `sql.exec_script(V1_DDL)` (non-atomic, statements autocommit) or `sql.tx_write` with per-statement `sql.frag(...)` + `PRAGMA user_version = 1` (atomic, verified); do **not** use `sql.migrate` |
| Clock/random | must call `set_clock_wall_ns` & `seed_random`/`set_random_seed` manually | clock + random wired from `std.sys.Clock`/`std.sys.Random` automatically |

## Recommendation for `src/db.blood` (porting ~980-line `src/db.rs`)

**Use the typed `sql` + `sql.sqlite` layer, not raw `bsqlite`, for `src/db.blood`.**

Rationale:
1. `src/db.rs` is almost entirely CRUD/selects with named params (`upsert_events`,
   `events_between`, `sessions_between`, `save_summary`, `collector_state`, etc.).
   `@derive(sql.Row)` row structs (`Event`, `Session`, `Project`, `Summary`,
   `CollectorState`) + `Option<str>` map the existing `rusqlite` row mapping almost 1:1,
   with far less boilerplate than `RowSet.cell` + `OwnedVal` matching.
2. `sql.sqlite.Open(path, .{})` reproduces Rust `Db::open`'s exact setup
   (WAL, `synchronous = NORMAL`, `foreign_keys = ON`, 5 s busy timeout) and auto-wires
   clock/random, eliminating two manual bsqlite pitfalls that would otherwise need
   per-statement handling.
3. Transactions and typed errors (`UniqueViolation`, `ForeignKeyViolation`, `NotFound`,
   `Decode`, `Busy`) make porting `Db` methods + tests more direct; `sql.tx_write`
   matches `conn.transaction()` semantics.
4. `Sqlite` peer service covers the pragmas/migration (`user_version`) and checkpoint
   operations db.rs needs; `sql.exec_script` runs the exact v1 DDL unchanged.

Porting notes / caveats for `db.blood`:
- Implement `migrate()` manually (do **not** call `sql.migrate`): read
  `Sqlite.pragma_i64("user_version")`, reject > 1, and for v0 run either
  `sql.exec_script(V1_DDL)` + `Sqlite.pragma_exec("user_version = 1")` (idempotent DDL,
  simple) or the atomic `sql.tx_write` per-statement `sql.frag` variant above. Keep
  `V1_MIGRATION_SQL` as a constant; tests in `src/spike_bsqlite_tests.blood` show both
  forms and the transactional rollback behavior.
- Wrap connection lifetime in `provide { sql.sqlite.Open(path, .{}) }` (db.apis need
  `needs { sql.Db }` / `needs { sql.sqlite.Sqlite }`; in `main` clock/random auto-wire to
  Live, in tests provide `Clock.Fixed`/`Random.Fixed` or use `Live`). If you want concurrent
  readers later, `readers: N` enables a read-only WAL pool; default `0` matches Rust's
  single connection.
- Explicitly list columns in SELECTs so `@derive(sql.Row)` names always match (db.rs
  already does this). Use `Option<str>` for `ended_at`, `project_id`, `title`,
  `summary_json`, `model`, `root_path`, `last_cursor`, `last_run_at`, `aliases_json`
  nullable aside — note `aliases_json` is `NOT NULL DEFAULT '[]'` so `str`.
- `confidence: f64`; SQLite REAL affinity returns `REAL`; `sql.Row` handles `f64` and
  `Option<f64>` if ever nullable.
- `upsert_events` can stay a single SQL string with `?` params via `sql.exec(sql_text,
  [sql.text(ev.id), ...])` or `tx.exec(...)`; verified `ON CONFLICT(id) DO UPDATE SET
  ... = excluded.*` works through the sql layer. For bulk upserts keep one `tx_write`
  around the loop (matches Rust `upsert_events` single transaction).
- `exec_script` inside `provide { sql.InTx(tx.id()) }` fails `Usage`; use `tx.exec` with
  `sql.frag` or run scripts outside transactions.
- Snapshot-copy helper for read-only locked/WAL source DBs (agent collectors later):
  copy the main file while no writer is active. **Caveat:** this spike copies only
  `recap.db` (source had no `-wal` data at copy time). If a foreign writer has a non-empty
  `-wal`, copying only the main file misses uncheckpointed frames; snapshot the main +
  `-wal` consistently or prefer a quiet/read-only snapshot mechanism (documented for M5
  collector work). bsqlite on POSIX can read main + `-wal` without `-shm`, but never
  fabricate an inconsistent `-shm`.
- If a future helper truly needs direct `bsqlite` (raw bytes/non-UTF8 blobs, TSV export,
  fine-grained statement control), open it only while the `sql.sqlite` pool is closed;
  don't hold simultaneous writer leases on the same file.

## Spike test inventory (`src/spike_bsqlite_tests.blood`)

All pass with `BLOOD_CC` set to Xcode clang 17 (native engine):

1. `bsqlite direct API: v1 fixture, transactional insert/update/delete, rollback, no-op DDL`
2. `sql layer: v1 schema, pragma user_version, typed rows, nullables, and transactions`
3. `sql layer creates a fresh v1 database, sets user_version, and reopen preserves it`
4. `bsqlite WAL-mode write then reopen; sql layer writes WAL and reopens`
5. `bsqlite clock and random seeding: stopped clock by default, UnseededRandom until seeded`
6. `real Recap DB snapshot copy: user_version, event count vs sqlite3 CLI, no-op v1 DDL`
7. `sql layer migration pattern: DDL and user_version in one tx_write transaction`

Run:
```sh
export PATH="$HOME/.blood/bin:$PATH"
export BLOOD_CC=/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/clang
blood check
blood test
```
