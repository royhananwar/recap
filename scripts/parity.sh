#!/usr/bin/env bash
# Rust (tag rust-final) <-> Blood parity harness.
#
# Builds both binaries from fixed inputs and runs a deterministic fixture
# matrix (a tiny git repo + empty agent stores + deterministic provider) in two
# identical temp HOMEs, then diffs stdout, exit codes and SQLite state.
#
# Usage: scripts/parity.sh [--keep]
#   RUST_BIN=/path/to/rust/recap   reuse a prebuilt Rust binary (skips cargo)
#   BLOOD_BIN=/path/to/recap       reuse a prebuilt Blood binary
set -euo pipefail

REPO="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
KEEP=0
[ "${1:-}" = "--keep" ] && KEEP=1

export PATH="$HOME/.blood/bin:$PATH"
XCODE_CLANG="/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/clang"
if [ -z "${BLOOD_CC:-}" ] && [ -x "$XCODE_CLANG" ]; then
  export BLOOD_CC="$XCODE_CLANG"
fi

if [ -d /private/tmp ]; then _PARITY_TMP=/private/tmp; else _PARITY_TMP="${TMPDIR:-/tmp}"; fi
# Avoid macOS TMPDIR (/var/folders): /var is a symlink to /private/var and the
# reference Rust binary stores the un-resolved /var path while Blood stores the
# canonical /private/var path, which changes project ids for the fixture only.
WORK="$(mktemp -d "${_PARITY_TMP%/}/recap-parity.XXXXXX")"
cleanup() {
  if [ "$KEEP" -eq 1 ]; then
    echo "kept: $WORK"
  else
    rm -rf "$WORK"
    for wt in "$WORK/rust-src"; do
      [ -d "$wt" ] && git -C "$REPO" worktree remove --force "$wt" >/dev/null 2>&1 || true
    done
    git -C "$REPO" worktree prune >/dev/null 2>&1 || true
  fi
}
trap cleanup EXIT

RUST_BIN="${RUST_BIN:-}"
if [ -z "$RUST_BIN" ]; then
  if ! command -v cargo >/dev/null 2>&1; then
    echo "parity: cargo not found; set RUST_BIN=/path/to/rust/recap (built from tag rust-final)" >&2
    exit 2
  fi
  echo "parity: building Rust reference from tag rust-final (cached worktree)..."
  git -C "$REPO" worktree add --detach "$WORK/rust-src" rust-final >/dev/null 2>&1
  (cd "$WORK/rust-src" && cargo build --release --locked >/dev/null 2>&1) || {
    echo "parity: failed to build Rust binary from rust-final" >&2
    exit 2
  }
  RUST_BIN="$WORK/rust-src/target/release/recap"
fi

if [ -z "${BLOOD_BIN:-}" ]; then
  echo "parity: building Blood binary..."
  (cd "$REPO" && blood build recap.main -o "$WORK/recap-blood" >/dev/null 2>&1) || {
    echo "parity: failed to build Blood binary" >&2
    exit 2
  }
  BLOOD_BIN="$WORK/recap-blood"
fi

make_home() {
  local home="$1"
  mkdir -p "$home/code/demo" "$home/.claude/projects"
  local repo="$home/code/demo"
  git -C "$repo" init -q -b main
  git -C "$repo" config user.email "demo@example.com"
  git -C "$repo" config user.name "Demo"
  printf 'fn main() {}\n' > "$repo/main.rs"
  git -C "$repo" add main.rs
  GIT_AUTHOR_DATE="2026-12-26T02:00:00Z" GIT_COMMITTER_DATE="2026-12-26T02:00:00Z" \
    git -C "$repo" commit -q -m "Add parser"
  printf 'fn parse() {}\n' >> "$repo/main.rs"
  git -C "$repo" add main.rs
  GIT_AUTHOR_DATE="2026-12-26T04:30:00Z" GIT_COMMITTER_DATE="2026-12-26T04:30:00Z" \
    git -C "$repo" commit -q -m "Wire up parser"
}

make_cfg() {
  local home="$1" cfg="$2"
  mkdir -p "$cfg"
  cat > "$cfg/config.toml" <<TOML
[general]
timezone = "Asia/Jakarta"
session_gap_minutes = 25
merge_same_project_minutes = 10
chrome_lookback_days = 14

[collectors.claude_code]
enabled = true
path = "$home/.claude/projects"

[collectors.opencode]
enabled = false

[collectors.gitlab]
enabled = false

[collectors.github]
enabled = false

[collectors.git]
enabled = true
scan_roots = ["$home/code"]

[collectors.copilot]
enabled = false
[collectors.copilot_chat]
enabled = false
[collectors.cursor]
enabled = false
[collectors.windsurf]
enabled = false
[collectors.claude_desktop]
enabled = false
[collectors.codex]
enabled = false
[collectors.gemini]
enabled = false
[collectors.aider]
enabled = false
[collectors.cline]
enabled = false
[collectors.continue]
enabled = false
[collectors.amp]
enabled = false
[collectors.zed]
enabled = false

[summarizer]
provider = "deterministic"
endpoint = "https://opencode.ai/inference/go/openai/v1"
model = "deepseek-v4.1-flash"
fallback = "deterministic"
TOML
}

# One shared fixture HOME (same repo path for both binaries so project ids and
# session ids derive from identical inputs); separate config/data dirs.
FIX_HOME="$WORK/home"
make_home "$FIX_HOME"
make_cfg "$FIX_HOME" "$WORK/rust-cfg"
make_cfg "$FIX_HOME" "$WORK/blood-cfg"
mkdir -p "$WORK/rust-data" "$WORK/blood-data"

# Each case: name|args...
CASES=(
  "day|day|2026-12-26|--no-llm"
  "day_raw|day|2026-12-26|--raw|--no-llm"
  "day_json|day|2026-12-26|--json|--no-llm"
  "timeline|timeline|--since|2026-12-26|--until|2026-12-26"
  "week|week|--since|2026-12-21|--until|2026-12-27|--no-llm"
  "standup|standup|--no-llm"
  "export|export|2026-12-26|--no-llm"
  "reindex|reindex|--since|2026-12-26|--until|2026-12-26|--no-llm"
  "projects|projects"
  "alias|project|alias|demo|acme/demo"
  "projects2|projects"
  "rename|project|rename|acme/demo|Demo App"
  "projects3|projects"
  "purge_json|purge|--before|2026-12-01|--json"
  "purge|purge|--before|2026-12-01"
)

FAIL=0
run_bin() {
  local bin="$1" cfg="$2" data="$3" out="$4" err="$5"; shift 5
  (
    cd "$FIX_HOME/code/demo"
    env -i \
      HOME="$FIX_HOME" \
      PATH="/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin" \
      TZ="UTC" \
      RECAP_CONFIG_DIR="$cfg" \
      RECAP_DATA_DIR="$data" \
      RECAP_KEYCHAIN_DISABLE="1" \
      "$bin" "$@"
  ) >"$out" 2>"$err"
}

printf '%-12s %s\n' "CASE" "RESULT"
for entry in "${CASES[@]}"; do
  IFS='|' read -r -a parts <<< "$entry"
  name="${parts[0]}"
  args=("${parts[@]:1}")
  set +e
  run_bin "$RUST_BIN" "$WORK/rust-cfg" "$WORK/rust-data" "$WORK/rust-$name.out" "$WORK/rust-$name.err" "${args[@]}"
  r1=$?
  run_bin "$BLOOD_BIN" "$WORK/blood-cfg" "$WORK/blood-data" "$WORK/blood-$name.out" "$WORK/blood-$name.err" "${args[@]}"
  r2=$?
  set -e
  if [ "$r1" != "$r2" ]; then
    printf '%-12s FAIL (exit rust=%s blood=%s)\n' "$name" "$r1" "$r2"
    FAIL=1
  elif diff -u "$WORK/rust-$name.out" "$WORK/blood-$name.out" > "$WORK/diff-$name.txt"; then
    printf '%-12s OK\n' "$name"
  else
    printf '%-12s FAIL (stdout differs)\n' "$name"
    head -20 "$WORK/diff-$name.txt" | sed 's/^/    /'
    FAIL=1
  fi
done

# Verbose pipeline trace (stderr) with timings normalized.
set +e
run_bin "$RUST_BIN" "$WORK/rust-cfg" "$WORK/rust-data" "$WORK/rust-verbose.out" "$WORK/rust-verbose.err" day 2026-12-26 --no-llm --verbose
run_bin "$BLOOD_BIN" "$WORK/blood-cfg" "$WORK/blood-data" "$WORK/blood-verbose.out" "$WORK/blood-verbose.err" day 2026-12-26 --no-llm --verbose
set -e
norm_trace() { sed -E 's/\([0-9]+\.[0-9]+s\)/(Xs)/g; s/in [0-9]+\.[0-9]+s/in Xs/g; s#rust-cfg#CFG#g; s#blood-cfg#CFG#g'; }
norm_trace < "$WORK/rust-verbose.err" > "$WORK/rust-verbose.norm"
norm_trace < "$WORK/blood-verbose.err" > "$WORK/blood-verbose.norm"
if diff -u "$WORK/rust-verbose.norm" "$WORK/blood-verbose.norm" > "$WORK/diff-verbose.txt"; then
  printf '%-12s OK\n' "verbose"
else
  printf '%-12s FAIL (stderr trace differs after timing normalization)\n' "verbose"
  head -30 "$WORK/diff-verbose.txt" | sed 's/^/    /'
  FAIL=1
fi

# Database state (timestamps that depend on wall-clock creation are compared by shape).
db_dump() {
  local db="$1" out="$2"
  : > "$out"
  for q in \
    "SELECT id,source,kind,started_at,IFNULL(ended_at,''),IFNULL(project_id,''),IFNULL(title,''),payload_json,confidence FROM events ORDER BY id;" \
    "SELECT id,started_at,ended_at,IFNULL(project_id,''),IFNULL(summary_json,'') FROM sessions ORDER BY id;" \
    "SELECT session_id,event_id FROM session_events ORDER BY session_id,event_id;" \
    "SELECT id,name,IFNULL(root_path,''),aliases_json FROM projects ORDER BY id;" \
    "SELECT id,period_start,period_end,kind,markdown,IFNULL(model,'') FROM summaries ORDER BY id;" \
    "SELECT source,IFNULL(last_cursor,'') FROM collector_state ORDER BY source;"; do
    sqlite3 "$db" "$q" >> "$out" || true
    printf -- '--\n' >> "$out"
  done
}
db_dump "$WORK/rust-data/recap.db" "$WORK/rust.db.txt"
db_dump "$WORK/blood-data/recap.db" "$WORK/blood.db.txt"
if diff -u "$WORK/rust.db.txt" "$WORK/blood.db.txt" > "$WORK/diff-db.txt"; then
  printf '%-12s OK\n' "database"
else
  printf '%-12s FAIL (database rows differ)\n' "database"
  head -30 "$WORK/diff-db.txt" | sed 's/^/    /'
  FAIL=1
fi

if [ "$FAIL" -ne 0 ]; then
  echo "parity: FAILED"
  exit 1
fi
echo "parity: OK"
