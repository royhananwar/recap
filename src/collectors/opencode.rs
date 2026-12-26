//! OpenCode SQLite collector supporting both schema generations (v2 and legacy).
//!
//! The database is opened read-only first; if it is locked/busy/unreadable, the
//! database plus its `-wal`/`-shm` siblings are snapshot-copied into a temp dir
//! and opened there. Collectors never write to the source database.

use super::{CollectOutcome, CollectRequest};
use crate::config::Config;
use crate::models::Event;
use crate::trace::trace;
use crate::util::{
    clean_title, format_rfc3339, now_rfc3339, redact_secrets, sha256_hex, truncate_chars,
};
use anyhow::{Context, Result};
use chrono::{TimeZone, Utc};
use rusqlite::{params, Connection, OpenFlags};
use serde_json::{Map, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tempfile::TempDir;

const BUSY_TIMEOUT: Duration = Duration::from_secs(2);
const PROMPT_TITLE_MAX: usize = 200;
const ASSISTANT_TITLE_MAX: usize = 280;
const PATH_OR_COMMAND_MAX: usize = 120;
const PAYLOAD_TEXT_MAX: usize = 2000;
const SESSION_TITLE_MAX: usize = 160;

pub fn collect(cfg: &Config, req: &CollectRequest) -> Result<CollectOutcome> {
    let path = cfg.opencode_db_path().ok_or_else(|| {
        anyhow::anyhow!(
            "opencode database not found (checked $OPENCODE_DB, collectors.opencode.path, \
             $XDG_DATA_HOME/opencode/opencode.db, ~/.local/share/opencode/opencode.db \
             and macOS Application Support)"
        )
    })?;
    collect_from_path(&path, req)
}

fn collect_from_path(path: &Path, req: &CollectRequest) -> Result<CollectOutcome> {
    let (conn, snapshot) = open_db(path)?;
    trace(
        "opencode",
        format!(
            "db {} ({} mode)",
            path.display(),
            if snapshot.is_some() {
                "snapshot copy"
            } else {
                "read-only"
            }
        ),
    );
    let tables = table_names(&conn)?;
    let has_v2 = tables.contains("session_v2") && tables.contains("session_message");
    let has_legacy =
        tables.contains("session") && tables.contains("message") && tables.contains("part");
    if !has_v2 && !has_legacy {
        anyhow::bail!(
            "unrecognized opencode database schema at {}",
            path.display()
        );
    }

    let start_ms = req.start.timestamp_millis();
    let end_ms = req.end.timestamp_millis();
    let mut acc = Accumulator::new(start_ms, end_ms);
    if has_v2 {
        collect_v2(&conn, &tables, &mut acc)?;
    }
    if has_legacy {
        collect_legacy(&conn, &tables, &mut acc)?;
    }
    let outcome = acc.finish();
    trace(
        "opencode",
        format!("{} event(s) in window", outcome.events.len()),
    );
    Ok(outcome)
}

// ---------------------------------------------------------------------------
// Database opening / snapshot fallback
// ---------------------------------------------------------------------------

fn sibling_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn open_readonly(path: &Path) -> Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_URI
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags)
        .with_context(|| format!("failed to open opencode database {}", path.display()))?;
    let _ = conn.busy_timeout(BUSY_TIMEOUT);
    conn.query_row("SELECT count(*) FROM sqlite_master", [], |row| {
        row.get::<_, i64>(0)
    })
    .context("opencode database is locked or unreadable")?;
    Ok(conn)
}

fn copy_db_to_temp(path: &Path) -> Result<(Connection, TempDir)> {
    let dir = tempfile::Builder::new()
        .prefix("recap-opencode-")
        .tempdir()
        .context("failed to create temp directory for opencode snapshot")?;
    let dest = dir.path().join("opencode.db");
    std::fs::copy(path, &dest)
        .with_context(|| format!("failed to copy opencode database {}", path.display()))?;
    for suffix in ["-wal", "-shm"] {
        let src = sibling_with_suffix(path, suffix);
        if src.is_file() {
            let dst = sibling_with_suffix(&dest, suffix);
            std::fs::copy(&src, &dst)
                .with_context(|| format!("failed to copy {} into snapshot", src.display()))?;
        }
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(&dest, flags)
        .with_context(|| format!("failed to open opencode snapshot at {}", dest.display()))?;
    let _ = conn.busy_timeout(BUSY_TIMEOUT);
    conn.query_row("SELECT count(*) FROM sqlite_master", [], |row| {
        row.get::<_, i64>(0)
    })
    .context("opencode snapshot is not readable")?;
    Ok((conn, dir))
}

fn open_db(path: &Path) -> Result<(Connection, Option<TempDir>)> {
    if !path.is_file() {
        anyhow::bail!("opencode database not found at {}", path.display());
    }
    match open_readonly(path) {
        Ok(conn) => Ok((conn, None)),
        Err(direct_err) => match copy_db_to_temp(path) {
            Ok((conn, dir)) => Ok((conn, Some(dir))),
            Err(copy_err) => Err(direct_err.context(format!(
                "snapshot fallback also failed: {copy_err:#}"
            ))),
        },
    }
}

// ---------------------------------------------------------------------------
// Schema inspection helpers
// ---------------------------------------------------------------------------

fn table_names(conn: &Connection) -> Result<HashSet<String>> {
    let mut stmt =
        conn.prepare("SELECT name FROM sqlite_master WHERE type IN ('table', 'view')")?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(0))?;
    let mut names = HashSet::new();
    for row in rows {
        names.insert(row?);
    }
    Ok(names)
}

fn table_columns(conn: &Connection, table: &str) -> Result<HashSet<String>> {
    let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
    let rows = stmt.query_map([], |row| row.get::<_, String>(1))?;
    let mut cols = HashSet::new();
    for row in rows {
        cols.insert(row?);
    }
    Ok(cols)
}

// ---------------------------------------------------------------------------
// Accumulator + event construction
// ---------------------------------------------------------------------------

struct Accumulator {
    start_ms: i64,
    end_ms: i64,
    events: Vec<Event>,
    warnings: Vec<String>,
    v2_sessions: HashSet<String>,
}

impl Accumulator {
    fn new(start_ms: i64, end_ms: i64) -> Self {
        Self {
            start_ms,
            end_ms,
            events: Vec::new(),
            warnings: Vec::new(),
            v2_sessions: HashSet::new(),
        }
    }

    fn in_window(&self, ts_ms: i64) -> bool {
        ts_ms >= self.start_ms && ts_ms < self.end_ms
    }

    /// Part time wins when it is inside the window; otherwise fall back to the
    /// message time when that is inside the window. `None` means both are out.
    fn resolve_ts(&self, msg_ts: i64, part_ts: Option<i64>) -> Option<i64> {
        // Canonical timestamp: the part's own time when it has one, else the
        // message time. The same value is used for window filtering, so an
        // event's timestamp never depends on which window happened to collect it.
        let ts = part_ts.unwrap_or(msg_ts);
        if self.in_window(ts) {
            Some(ts)
        } else {
            None
        }
    }

    fn warn(&mut self, msg: String) {
        if self.warnings.len() < 50 {
            self.warnings.push(msg);
        }
    }

    fn finish(mut self) -> CollectOutcome {
        self.events.sort_by(|a, b| a.started_at.cmp(&b.started_at));
        let cursor = self.events.last().map(|e| e.started_at.clone());
        CollectOutcome {
            events: self.events,
            cursor,
            warnings: self.warnings,
        }
    }
}

struct SessionCtx {
    session_id: String,
    directory: String,
    project_dir: String,
    /// Redacted, single-line, ≤160-char session title; empty when absent.
    session_title: String,
    /// True when the session has a non-empty parent (delegated/subagent).
    is_subagent: bool,
}

impl SessionCtx {
    fn new(session_id: String, directory: String, worktree: String) -> Self {
        let mut directory = directory.trim().to_string();
        let worktree = worktree.trim().to_string();
        if directory.is_empty() {
            directory = worktree.clone();
        }
        let project_dir = if worktree.is_empty() {
            directory.clone()
        } else {
            worktree
        };
        Self {
            session_id,
            directory,
            project_dir,
            session_title: String::new(),
            is_subagent: false,
        }
    }

    /// Attach session metadata read from the `session`/`session_v2` row.
    /// `title` is redacted and truncated; `parent_id` only matters as non-empty.
    fn with_session_meta(mut self, title: Option<&str>, parent_id: Option<&str>) -> Self {
        self.session_title = clean_title(title.unwrap_or(""), SESSION_TITLE_MAX);
        self.is_subagent = parent_id
            .map(|p| !p.trim().is_empty())
            .unwrap_or(false);
        self
    }
}

fn format_event_time(ts_ms: i64) -> String {
    Utc.timestamp_millis_opt(ts_ms)
        .single()
        .map(format_rfc3339)
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_string())
}

fn push_event(
    acc: &mut Accumulator,
    ctx: &SessionCtx,
    schema: &'static str,
    kind: &str,
    ts_ms: i64,
    title: String,
    message_id: &str,
    part_key: &str,
    extra: Vec<(&str, Value)>,
) {
    let title = if title.trim().is_empty() {
        kind.to_string()
    } else {
        title
    };
    let mut payload = Map::new();
    payload.insert(
        "session_id".to_string(),
        Value::String(ctx.session_id.clone()),
    );
    payload.insert(
        "directory".to_string(),
        Value::String(ctx.directory.clone()),
    );
    payload.insert(
        "project_dir".to_string(),
        Value::String(ctx.project_dir.clone()),
    );
    payload.insert("cwd".to_string(), Value::String(ctx.directory.clone()));
    payload.insert(
        "opencode_schema".to_string(),
        Value::String(schema.to_string()),
    );
    payload.insert(
        "session_title".to_string(),
        Value::String(ctx.session_title.clone()),
    );
    payload.insert(
        "is_subagent".to_string(),
        Value::Bool(ctx.is_subagent),
    );
    for (key, value) in extra {
        payload.insert(key.to_string(), value);
    }

    let id_source = format!("opencode|{}|{}|{}", ctx.session_id, message_id, part_key);
    let id = format!("evt_{}", &sha256_hex(&id_source)[..16]);
    acc.events.push(Event {
        id,
        source: "opencode".to_string(),
        kind: kind.to_string(),
        started_at: format_event_time(ts_ms),
        ended_at: None,
        project_id: None,
        title: Some(title),
        payload_json: Value::Object(payload).to_string(),
        confidence: 0.0,
        created_at: now_rfc3339(),
    });
}

fn emit_prompt(
    acc: &mut Accumulator,
    ctx: &SessionCtx,
    schema: &'static str,
    ts_ms: i64,
    message_id: &str,
    part_key: &str,
    text: &str,
) {
    if text.trim().is_empty() {
        return;
    }
    let title = clean_title(text, PROMPT_TITLE_MAX);
    let body = truncate_chars(&redact_secrets(text), PAYLOAD_TEXT_MAX);
    push_event(
        acc,
        ctx,
        schema,
        "prompt",
        ts_ms,
        title,
        message_id,
        part_key,
        vec![("text", Value::String(body))],
    );
}

fn emit_assistant_text(
    acc: &mut Accumulator,
    ctx: &SessionCtx,
    schema: &'static str,
    ts_ms: i64,
    message_id: &str,
    part_key: &str,
    text: &str,
) {
    if text.trim().is_empty() {
        return;
    }
    let title = clean_title(text, ASSISTANT_TITLE_MAX);
    let body = truncate_chars(&redact_secrets(text), PAYLOAD_TEXT_MAX);
    push_event(
        acc,
        ctx,
        schema,
        "assistant_text",
        ts_ms,
        title,
        message_id,
        part_key,
        vec![("text", Value::String(body))],
    );
}

/// Interpret a state/input value that may have been stored as a JSON string.
fn parse_maybe_json(value: &Value) -> Value {
    if let Value::String(s) = value {
        let trimmed = s.trim();
        if trimmed.starts_with('{') || trimmed.starts_with('[') {
            if let Ok(parsed) = serde_json::from_str::<Value>(trimmed) {
                return parsed;
            }
        }
    }
    value.clone()
}

fn input_str<'a>(input: &'a Value, keys: &[&str]) -> Option<&'a str> {
    let obj = input.as_object()?;
    for key in keys {
        if let Some(s) = obj.get(*key).and_then(|v| v.as_str()) {
            if !s.trim().is_empty() {
                return Some(s);
            }
        }
    }
    None
}

fn tool_use_id_from(data: &Value, fallback: Option<&str>) -> Option<String> {
    for key in ["id", "callID", "callId", "call_id"] {
        if let Some(s) = data.get(key).and_then(|v| v.as_str()) {
            if !s.trim().is_empty() {
                return Some(s.to_string());
            }
        }
    }
    fallback
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

fn error_message(err: &Value) -> String {
    match err {
        Value::String(s) => s.clone(),
        Value::Object(_) => {
            for path in [&["message"][..], &["data", "message"][..], &["error"][..]] {
                let mut cur = err;
                let mut found = true;
                for key in path {
                    match cur.get(*key) {
                        Some(v) => cur = v,
                        None => {
                            found = false;
                            break;
                        }
                    }
                }
                if found {
                    if let Some(s) = cur.as_str() {
                        if !s.trim().is_empty() {
                            return s.to_string();
                        }
                    }
                }
            }
            "tool failed".to_string()
        }
        _ => "tool failed".to_string(),
    }
}

fn emit_tool(
    acc: &mut Accumulator,
    ctx: &SessionCtx,
    schema: &'static str,
    ts_ms: i64,
    message_id: &str,
    part_key: &str,
    name: &str,
    raw_state: &Value,
    tool_use_id: Option<&str>,
) {
    let raw_name = name.trim();
    if raw_name.is_empty() {
        return;
    }
    let name_l = raw_name.to_ascii_lowercase();
    let state = parse_maybe_json(raw_state);
    let status = state.get("status").and_then(|v| v.as_str()).unwrap_or("");
    let input = parse_maybe_json(state.get("input").unwrap_or(&Value::Null));
    let error_val = state.get("error").filter(|v| {
        !v.is_null() && !(v.is_string() && v.as_str().map(str::trim).unwrap_or("").is_empty())
    });
    let is_error = status == "error" || error_val.is_some();

    let mut extra: Vec<(&str, Value)> = vec![("tool", Value::String(raw_name.to_string()))];
    if let Some(id) = tool_use_id.map(str::trim).filter(|s| !s.is_empty()) {
        extra.push(("tool_use_id", Value::String(id.to_string())));
    }

    if is_error {
        let error_text = error_val
            .map(error_message)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "tool failed".to_string());
        let title = clean_title(&format!("{raw_name} failed: {error_text}"), PATH_OR_COMMAND_MAX);
        extra.push((
            "error",
            Value::String(truncate_chars(&redact_secrets(&error_text), PAYLOAD_TEXT_MAX)),
        ));
        push_event(
            acc,
            ctx,
            schema,
            "tool_error",
            ts_ms,
            title,
            message_id,
            part_key,
            extra,
        );
        return;
    }

    let path = input_str(&input, &["filePath", "path"]);
    let command = input_str(&input, &["command"]);
    let kind = match name_l.as_str() {
        "read" => "file_read",
        "write" | "edit" | "apply_patch" => "file_write",
        "bash" | "shell" => "command",
        _ => "tool_call",
    };
    if matches!(kind, "file_read" | "file_write") {
        if let Some(p) = path {
            extra.push(("file_path", Value::String(redact_secrets(p))));
        }
    }
    if kind == "command" {
        if let Some(c) = command {
            extra.push((
                "command",
                Value::String(truncate_chars(&redact_secrets(c), PAYLOAD_TEXT_MAX)),
            ));
        }
    }
    let title = match kind {
        "file_read" | "file_write" => path
            .map(|p| clean_title(p, PATH_OR_COMMAND_MAX))
            .unwrap_or_else(|| clean_title(raw_name, PATH_OR_COMMAND_MAX)),
        "command" => command
            .map(|c| clean_title(c, PATH_OR_COMMAND_MAX))
            .unwrap_or_else(|| clean_title(raw_name, PATH_OR_COMMAND_MAX)),
        _ => clean_title(raw_name, PATH_OR_COMMAND_MAX),
    };
    push_event(acc, ctx, schema, kind, ts_ms, title, message_id, part_key, extra);
}

fn parse_data(raw: Option<&str>) -> Value {
    raw.and_then(|s| serde_json::from_str::<Value>(s).ok())
        .unwrap_or(Value::Null)
}

// ---------------------------------------------------------------------------
// v2 schema
// ---------------------------------------------------------------------------

struct PartRow {
    id: String,
    part_type: String,
    call_id: Option<String>,
    time_created: Option<i64>,
    data: Value,
}

fn collect_v2(conn: &Connection, tables: &HashSet<String>, acc: &mut Accumulator) -> Result<()> {
    let has_project = tables.contains("project");
    let has_part = tables.contains("session_part");
    let session_cols = table_columns(conn, "session_v2")?;
    let title_expr = if session_cols.contains("title") {
        "COALESCE(s.title, '')"
    } else {
        "''"
    };
    let parent_expr = if session_cols.contains("parent_id") {
        "COALESCE(s.parent_id, '')"
    } else {
        "''"
    };
    let (dir_expr, worktree_expr, join_clause) = if has_project {
        (
            "COALESCE(s.directory, '')",
            "COALESCE(pr.worktree, '')",
            "LEFT JOIN project pr ON pr.id = s.project_id",
        )
    } else {
        ("COALESCE(s.directory, '')", "''", "")
    };

    let session_sql = format!(
        "SELECT s.id, {dir_expr}, {worktree_expr}, {title_expr}, {parent_expr} \
         FROM session_v2 s {join_clause} \
         WHERE s.time_updated >= ?1 AND s.time_created < ?2 \
         ORDER BY s.time_created ASC, s.id ASC"
    );
    let sessions: Vec<(String, String, String, String, String)> = {
        let mut stmt = conn.prepare(&session_sql)?;
        let rows = stmt.query_map(params![acc.start_ms, acc.end_ms], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    for (session_id, directory, worktree, title, parent_id) in sessions {
        acc.v2_sessions.insert(session_id.clone());
        let ctx = SessionCtx::new(session_id, directory, worktree)
            .with_session_meta(Some(&title), Some(&parent_id));
        collect_v2_session(conn, has_part, &ctx, acc)?;
    }
    Ok(())
}

fn collect_v2_session(
    conn: &Connection,
    has_part: bool,
    ctx: &SessionCtx,
    acc: &mut Accumulator,
) -> Result<()> {
    let start_ms = acc.start_ms;
    let end_ms = acc.end_ms;
    let message_sql = if has_part {
        "SELECT m.id, m.type, m.time_created, m.data FROM session_message m \
         WHERE m.session_id = ?1 AND m.type IN ('user', 'assistant') \
           AND ((m.time_created >= ?2 AND m.time_created < ?3) \
                OR EXISTS (SELECT 1 FROM session_part sp WHERE sp.message_id = m.id \
                           AND sp.time_created >= ?2 AND sp.time_created < ?3)) \
         ORDER BY COALESCE(m.seq, 0) ASC, m.time_created ASC, m.id ASC"
    } else {
        "SELECT m.id, m.type, m.time_created, m.data FROM session_message m \
         WHERE m.session_id = ?1 AND m.type IN ('user', 'assistant') \
           AND m.time_created >= ?2 AND m.time_created < ?3 \
         ORDER BY COALESCE(m.seq, 0) ASC, m.time_created ASC, m.id ASC"
    };
    let messages: Vec<(String, String, i64, Option<String>)> = {
        let mut stmt = conn.prepare(message_sql)?;
        let rows = stmt.query_map(params![ctx.session_id, start_ms, end_ms], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    for (message_id, msg_type, msg_ts, raw_data) in messages {
        let data = parse_data(raw_data.as_deref());
        if data.is_null() && raw_data.is_some() {
            acc.warn(format!("opencode: skipped malformed message data in {message_id}"));
            continue;
        }
        match msg_type.as_str() {
            "user" => {
                let Some(ts) = acc.resolve_ts(msg_ts, None) else {
                    continue;
                };
                if let Some(text) = data.get("text").and_then(|v| v.as_str()) {
                    emit_prompt(acc, ctx, "v2", ts, &message_id, "user", text);
                }
            }
            "assistant" => {
                let parts = if has_part {
                    load_v2_parts(conn, &message_id)?
                } else {
                    Vec::new()
                };
                emit_v2_assistant(acc, ctx, &message_id, msg_ts, &parts, &data);
            }
            _ => {}
        }
    }
    Ok(())
}

fn load_v2_parts(conn: &Connection, message_id: &str) -> Result<Vec<PartRow>> {
    // The real `session_part` table has no `id` column (PK is message_id + ordinal).
    let mut stmt = conn.prepare(
        "SELECT ordinal, type, call_id, time_created, data FROM session_part \
         WHERE message_id = ?1 \
         ORDER BY COALESCE(ordinal, 0) ASC, time_created ASC",
    )?;
    let rows = stmt.query_map(params![message_id], |row| {
        Ok((
            row.get::<_, Option<i64>>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, Option<i64>>(3)?,
            row.get::<_, Option<String>>(4)?,
        ))
    })?;
    let mut parts = Vec::new();
    for row in rows {
        let (ordinal, part_type, call_id, time_created, raw_data) = row?;
        let data = parse_data(raw_data.as_deref());
        let id = data
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(|s| s.to_string())
            .or_else(|| call_id.clone().filter(|s| !s.is_empty()))
            .unwrap_or_else(|| format!("ord{}", ordinal.unwrap_or(0)));
        let part_type = part_type.unwrap_or_default();
        let effective = if part_type.is_empty() {
            data.get("type")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string()
        } else {
            part_type
        };
        parts.push(PartRow {
            id,
            part_type: effective,
            call_id,
            time_created,
            data,
        });
    }
    Ok(parts)
}

fn emit_v2_tool_part(
    acc: &mut Accumulator,
    ctx: &SessionCtx,
    message_id: &str,
    part: &PartRow,
    ts: i64,
) {
    let name = part
        .data
        .get("name")
        .and_then(|v| v.as_str())
        .or_else(|| part.data.get("tool").and_then(|v| v.as_str()))
        .unwrap_or("");
    let state = part.data.get("state").unwrap_or(&Value::Null);
    let tool_use_id = tool_use_id_from(&part.data, part.call_id.as_deref());
    emit_tool(
        acc,
        ctx,
        "v2",
        ts,
        message_id,
        &part.id,
        name,
        state,
        tool_use_id.as_deref(),
    );
}

fn emit_v2_assistant(
    acc: &mut Accumulator,
    ctx: &SessionCtx,
    message_id: &str,
    msg_ts: i64,
    parts: &[PartRow],
    data: &Value,
) {
    let non_empty_text = |p: &PartRow| {
        p.data
            .get("text")
            .and_then(|v| v.as_str())
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false)
    };
    let part_tools: Vec<&PartRow> = parts.iter().filter(|p| p.part_type == "tool").collect();
    let part_texts: Vec<&PartRow> = parts
        .iter()
        .filter(|p| p.part_type == "text" && non_empty_text(p))
        .collect();
    let content_blocks = data.get("content").and_then(|v| v.as_array());

    if !part_tools.is_empty() {
        for part in &part_tools {
            let Some(ts) = acc.resolve_ts(msg_ts, part.time_created) else {
                continue;
            };
            emit_v2_tool_part(acc, ctx, message_id, part, ts);
        }
    } else if let Some(blocks) = content_blocks {
        for (idx, block) in blocks.iter().enumerate() {
            if block.get("type").and_then(|v| v.as_str()) != Some("tool") {
                continue;
            }
            let Some(ts) = acc.resolve_ts(msg_ts, None) else {
                continue;
            };
            let key = format!("content-{idx}");
            let name = block
                .get("name")
                .and_then(|v| v.as_str())
                .or_else(|| block.get("tool").and_then(|v| v.as_str()))
                .unwrap_or("");
            let state = block.get("state").unwrap_or(&Value::Null);
            let tool_use_id = tool_use_id_from(block, None);
            emit_tool(
                acc,
                ctx,
                "v2",
                ts,
                message_id,
                &key,
                name,
                state,
                tool_use_id.as_deref(),
            );
        }
    }

    if !part_texts.is_empty() {
        for part in &part_texts {
            let Some(ts) = acc.resolve_ts(msg_ts, part.time_created) else {
                continue;
            };
            let text = part
                .data
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            emit_assistant_text(acc, ctx, "v2", ts, message_id, &part.id, text);
        }
    } else if let Some(blocks) = content_blocks {
        for (idx, block) in blocks.iter().enumerate() {
            if block.get("type").and_then(|v| v.as_str()) != Some("text") {
                continue;
            }
            let Some(ts) = acc.resolve_ts(msg_ts, None) else {
                continue;
            };
            let text = block.get("text").and_then(|v| v.as_str()).unwrap_or("");
            if text.trim().is_empty() {
                continue;
            }
            let key = format!("content-{idx}");
            emit_assistant_text(acc, ctx, "v2", ts, message_id, &key, text);
        }
    }
}

// ---------------------------------------------------------------------------
// Legacy schema
// ---------------------------------------------------------------------------

fn collect_legacy(
    conn: &Connection,
    tables: &HashSet<String>,
    acc: &mut Accumulator,
) -> Result<()> {
    let session_cols = table_columns(conn, "session")?;
    let part_cols = table_columns(conn, "part")?;

    let join_project = tables.contains("project") && session_cols.contains("project_id");
    let dir_expr = if session_cols.contains("directory") {
        "COALESCE(s.directory, '')"
    } else if join_project {
        "COALESCE(pr.worktree, '')"
    } else {
        "''"
    };
    let wt_expr = if join_project {
        "COALESCE(pr.worktree, '')"
    } else {
        "''"
    };
    let title_expr = if session_cols.contains("title") {
        "COALESCE(s.title, '')"
    } else {
        "''"
    };
    let parent_expr = if session_cols.contains("parent_id") {
        "COALESCE(s.parent_id, '')"
    } else {
        "''"
    };
    let join_clause = if join_project {
        "LEFT JOIN project pr ON pr.id = s.project_id"
    } else {
        ""
    };
    let session_sql = format!(
        "SELECT s.id, {dir_expr}, {wt_expr}, {title_expr}, {parent_expr} FROM session s {join_clause} \
         WHERE s.time_updated >= ?1 AND s.time_created < ?2 \
         ORDER BY s.time_created ASC, s.id ASC"
    );
    let sessions: Vec<(String, String, String, String, String)> = {
        let mut stmt = conn.prepare(&session_sql)?;
        let rows = stmt.query_map(params![acc.start_ms, acc.end_ms], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };

    let session_filter = if part_cols.contains("session_id") {
        "p.session_id = ?1"
    } else {
        "m.session_id = ?1"
    };

    for (session_id, directory, worktree, title, parent_id) in sessions {
        if acc.v2_sessions.contains(&session_id) {
            continue;
        }
        let ctx = SessionCtx::new(session_id, directory, worktree)
            .with_session_meta(Some(&title), Some(&parent_id));
        collect_legacy_session(conn, session_filter, &ctx, acc)?;
    }
    Ok(())
}

fn collect_legacy_session(
    conn: &Connection,
    session_filter: &str,
    ctx: &SessionCtx,
    acc: &mut Accumulator,
) -> Result<()> {
    let start_ms = acc.start_ms;
    let end_ms = acc.end_ms;

    // User prompts come from text parts on messages whose role is `user`.
    let prompt_sql = format!(
        "SELECT p.id, p.message_id, p.time_created, p.data \
         FROM part p JOIN message m ON m.id = p.message_id \
         WHERE {session_filter} \
           AND json_valid(m.data) AND json_extract(m.data, '$.role') = 'user' \
           AND p.time_created >= ?2 AND p.time_created < ?3 \
         ORDER BY p.time_created ASC, p.id ASC"
    );
    let prompts: Vec<(String, String, i64, Option<String>)> = {
        let mut stmt = conn.prepare(&prompt_sql)?;
        let rows = stmt.query_map(params![ctx.session_id, start_ms, end_ms], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (part_id, message_id, ts, raw_data) in prompts {
        if !acc.in_window(ts) {
            continue;
        }
        let data = parse_data(raw_data.as_deref());
        if data.get("type").and_then(|v| v.as_str()) != Some("text") {
            continue;
        }
        if let Some(text) = data.get("text").and_then(|v| v.as_str()) {
            emit_prompt(acc, ctx, "legacy", ts, &message_id, &part_id, text);
        }
    }

    // Tool parts (any role) and assistant text parts.
    let part_sql = format!(
        "SELECT p.id, p.message_id, p.time_created, p.data, \
                CASE WHEN json_valid(m.data) THEN json_extract(m.data, '$.role') END \
         FROM part p JOIN message m ON m.id = p.message_id \
         WHERE {session_filter} \
           AND p.time_created >= ?2 AND p.time_created < ?3 \
         ORDER BY p.time_created ASC, p.id ASC"
    );
    let parts: Vec<(String, String, i64, Option<String>, Option<String>)> = {
        let mut stmt = conn.prepare(&part_sql)?;
        let rows = stmt.query_map(params![ctx.session_id, start_ms, end_ms], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for (part_id, message_id, ts, raw_data, role) in parts {
        if !acc.in_window(ts) {
            continue;
        }
        let data = parse_data(raw_data.as_deref());
        let dtype = data.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match dtype {
            "tool" => {
                let name = data
                    .get("tool")
                    .and_then(|v| v.as_str())
                    .or_else(|| data.get("name").and_then(|v| v.as_str()))
                    .unwrap_or("");
                let state = data.get("state").unwrap_or(&Value::Null);
                let tool_use_id = tool_use_id_from(&data, None);
                emit_tool(
                    acc,
                    ctx,
                    "legacy",
                    ts,
                    &message_id,
                    &part_id,
                    name,
                    state,
                    tool_use_id.as_deref(),
                );
            }
            "text" if role.as_deref() == Some("assistant") => {
                if let Some(text) = data.get("text").and_then(|v| v.as_str()) {
                    emit_assistant_text(acc, ctx, "legacy", ts, &message_id, &part_id, text);
                }
            }
            _ => {}
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    const PROJECT_DDL: &str = "CREATE TABLE project (id TEXT PRIMARY KEY, worktree TEXT);";
    const V2_DDL: &str = r#"
        CREATE TABLE session_v2 (
            id TEXT PRIMARY KEY, project_id TEXT, parent_id TEXT, directory TEXT, title TEXT,
            time_created INTEGER, time_updated INTEGER
        );
        CREATE TABLE session_message (
            id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER,
            time_created INTEGER, time_updated INTEGER, data TEXT
        );
        CREATE TABLE session_part (
            id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, ordinal INTEGER,
            type TEXT, call_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT
        );
    "#;
    const LEGACY_DDL: &str = r#"
        CREATE TABLE session (
            id TEXT PRIMARY KEY, project_id TEXT, parent_id TEXT, directory TEXT, title TEXT,
            time_created INTEGER, time_updated INTEGER
        );
        CREATE TABLE message (
            id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER,
            time_updated INTEGER, data TEXT
        );
        CREATE TABLE part (
            id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT,
            time_created INTEGER, time_updated INTEGER, data TEXT
        );
    "#;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    fn ms(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> i64 {
        Utc.with_ymd_and_hms(y, mo, d, h, mi, 0)
            .unwrap()
            .timestamp_millis()
    }

    fn day_req(y: i32, mo: u32, d: u32) -> CollectRequest {
        let start = Utc.with_ymd_and_hms(y, mo, d, 0, 0, 0).unwrap();
        let end = start + chrono::Duration::days(1);
        CollectRequest { start, end }
    }

    fn rfc(y: i32, mo: u32, d: u32, h: u32, mi: u32) -> String {
        format_rfc3339(Utc.with_ymd_and_hms(y, mo, d, h, mi, 0).unwrap())
    }

    fn open_temp_db(name: &str, ddl: &str) -> (TempDir, PathBuf, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(ddl).unwrap();
        (dir, path, conn)
    }

    fn insert_project(conn: &Connection, id: &str, worktree: &str) {
        conn.execute(
            "INSERT INTO project (id, worktree) VALUES (?1, ?2)",
            params![id, worktree],
        )
        .unwrap();
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_v2_session(
        conn: &Connection,
        id: &str,
        project_id: Option<&str>,
        directory: &str,
        created: i64,
        updated: i64,
    ) {
        conn.execute(
            "INSERT INTO session_v2 (id, project_id, directory, time_created, time_updated) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, project_id, directory, created, updated],
        )
        .unwrap();
    }

    fn insert_v2_message(
        conn: &Connection,
        id: &str,
        session_id: &str,
        typ: &str,
        seq: i64,
        ts: i64,
        data: &Value,
    ) {
        conn.execute(
            "INSERT INTO session_message (id, session_id, type, seq, time_created, time_updated, data) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6)",
            params![id, session_id, typ, seq, ts, data.to_string()],
        )
        .unwrap();
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_v2_part(
        conn: &Connection,
        id: &str,
        message_id: &str,
        session_id: &str,
        ordinal: i64,
        typ: &str,
        call_id: Option<&str>,
        ts: i64,
        data: &Value,
    ) {
        conn.execute(
            "INSERT INTO session_part \
             (id, message_id, session_id, ordinal, type, call_id, time_created, time_updated, data) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8)",
            params![id, message_id, session_id, ordinal, typ, call_id, ts, data.to_string()],
        )
        .unwrap();
    }

    fn insert_legacy_session(
        conn: &Connection,
        id: &str,
        project_id: Option<&str>,
        directory: &str,
        created: i64,
        updated: i64,
    ) {
        conn.execute(
            "INSERT INTO session (id, project_id, directory, time_created, time_updated) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, project_id, directory, created, updated],
        )
        .unwrap();
    }

    fn set_session_meta(
        conn: &Connection,
        table: &str,
        id: &str,
        title: Option<&str>,
        parent_id: Option<&str>,
    ) {
        assert!(matches!(table, "session_v2" | "session"));
        conn.execute(
            &format!("UPDATE {table} SET title = ?1, parent_id = ?2 WHERE id = ?3"),
            params![title, parent_id, id],
        )
        .unwrap();
    }

    fn insert_legacy_message(conn: &Connection, id: &str, session_id: &str, role: &str, ts: i64) {
        let data = json!({ "role": role }).to_string();
        conn.execute(
            "INSERT INTO message (id, session_id, time_created, time_updated, data) \
             VALUES (?1, ?2, ?3, ?3, ?4)",
            params![id, session_id, ts, data],
        )
        .unwrap();
    }

    fn insert_legacy_part(
        conn: &Connection,
        id: &str,
        message_id: &str,
        session_id: &str,
        ts: i64,
        data: &Value,
    ) {
        conn.execute(
            "INSERT INTO part (id, message_id, session_id, time_created, time_updated, data) \
             VALUES (?1, ?2, ?3, ?4, ?4, ?5)",
            params![id, message_id, session_id, ts, data.to_string()],
        )
        .unwrap();
    }

    fn find_kind<'a>(events: &'a [Event], kind: &str) -> Vec<&'a Event> {
        events.iter().filter(|e| e.kind == kind).collect()
    }

    struct EnvRestore(Vec<(&'static str, Option<std::ffi::OsString>)>);

    impl EnvRestore {
        fn set(vars: &[(&'static str, Option<&str>)]) -> Self {
            let mut saved = Vec::new();
            for (key, value) in vars {
                saved.push((*key, std::env::var_os(key)));
                match value {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
            Self(saved)
        }
    }

    impl Drop for EnvRestore {
        fn drop(&mut self) {
            for (key, value) in self.0.drain(..) {
                match value {
                    Some(v) => std::env::set_var(key, v),
                    None => std::env::remove_var(key),
                }
            }
        }
    }

    #[test]
    fn v2_only_db_emits_expected_events() {
        let (_dir, path, conn) = open_temp_db("opencode.db", &format!("{PROJECT_DDL}\n{V2_DDL}"));
        insert_project(&conn, "prj1", "/work/recap");
        // Overlapping day window (created yesterday, updated today).
        insert_v2_session(
            &conn,
            "ses_v2",
            Some("prj1"),
            "/work/recap/sub",
            ms(2026, 12, 24, 23, 0),
            ms(2026, 12, 25, 12, 0),
        );
        // Entirely yesterday: never selected.
        insert_v2_session(
            &conn,
            "ses_old",
            Some("prj1"),
            "/work/recap/sub",
            ms(2026, 12, 24, 8, 0),
            ms(2026, 12, 24, 9, 0),
        );

        insert_v2_message(
            &conn,
            "msg_u1",
            "ses_v2",
            "user",
            1,
            ms(2026, 12, 25, 9, 30),
            &json!({
                "text": "Fix login bug\nuse sk-abcdefghijklmnopqrstuvwxyz123456 please",
                "time": {}
            }),
        );
        insert_v2_message(
            &conn,
            "msg_u_old",
            "ses_v2",
            "user",
            0,
            ms(2026, 12, 24, 23, 30),
            &json!({ "text": "old prompt" }),
        );
        insert_v2_message(
            &conn,
            "msg_syn",
            "ses_v2",
            "system",
            2,
            ms(2026, 12, 25, 9, 40),
            &json!({ "text": "system noise" }),
        );

        // Assistant message with empty content: tools/text live in session_part.
        insert_v2_message(
            &conn,
            "msg_a1",
            "ses_v2",
            "assistant",
            3,
            ms(2026, 12, 25, 10, 0),
            &json!({ "content": [] }),
        );
        insert_v2_part(
            &conn,
            "prt_shell",
            "msg_a1",
            "ses_v2",
            1,
            "tool",
            Some("call_shell"),
            ms(2026, 12, 25, 10, 1),
            &json!({
                "type": "tool", "id": "call_shell", "name": "shell",
                "state": { "status": "completed", "input": { "command": "cargo test" } }
            }),
        );
        insert_v2_part(
            &conn,
            "prt_read",
            "msg_a1",
            "ses_v2",
            2,
            "tool",
            Some("call_read"),
            ms(2026, 12, 25, 10, 2),
            &json!({
                "type": "tool", "id": "call_read", "name": "read",
                "state": { "status": "completed", "input": { "filePath": "/work/recap/src/main.rs" } }
            }),
        );
        insert_v2_part(
            &conn,
            "prt_write",
            "msg_a1",
            "ses_v2",
            3,
            "tool",
            Some("call_write"),
            ms(2026, 12, 25, 10, 3),
            &json!({
                "type": "tool", "id": "call_write", "name": "write",
                "state": { "status": "completed", "input": { "path": "/work/recap/src/util.rs" } }
            }),
        );
        insert_v2_part(
            &conn,
            "prt_edit",
            "msg_a1",
            "ses_v2",
            4,
            "tool",
            Some("call_edit"),
            ms(2026, 12, 25, 10, 4),
            &json!({
                "type": "tool", "id": "call_edit", "name": "edit",
                "state": { "status": "completed", "input": { "filePath": "/work/recap/src/config.rs" } }
            }),
        );
        insert_v2_part(
            &conn,
            "prt_err",
            "msg_a1",
            "ses_v2",
            5,
            "tool",
            Some("call_err"),
            ms(2026, 12, 25, 10, 5),
            &json!({
                "type": "tool", "id": "call_err", "name": "shell",
                "state": {
                    "status": "error",
                    "input": { "command": "rm -rf /" },
                    "error": { "message": "permission denied" }
                }
            }),
        );
        insert_v2_part(
            &conn,
            "prt_text",
            "msg_a1",
            "ses_v2",
            6,
            "text",
            None,
            ms(2026, 12, 25, 10, 6),
            &json!({ "type": "text", "text": "Fixed the login bug and ran the tests." }),
        );
        insert_v2_part(
            &conn,
            "prt_reason",
            "msg_a1",
            "ses_v2",
            7,
            "reasoning",
            None,
            ms(2026, 12, 25, 10, 7),
            &json!({ "type": "reasoning", "text": "internal reasoning" }),
        );

        // Assistant message with no session_part rows: falls back to data.content.
        insert_v2_message(
            &conn,
            "msg_a2",
            "ses_v2",
            "assistant",
            4,
            ms(2026, 12, 25, 11, 0),
            &json!({
                "content": [
                    {
                        "type": "tool", "id": "call_patch", "name": "apply_patch",
                        "state": { "status": "completed", "input": { "filePath": "/work/recap/patch.rs" } }
                    },
                    { "type": "text", "text": "Applied the patch from content." },
                    { "type": "reasoning", "text": "ignored" }
                ]
            }),
        );
        insert_v2_message(
            &conn,
            "msg_a3",
            "ses_v2",
            "assistant",
            5,
            ms(2026, 12, 25, 11, 30),
            &json!({ "content": [ { "type": "text", "text": "   " } ] }),
        );

        // Yesterday session with a message inside its own day: unseen.
        insert_v2_message(
            &conn,
            "msg_old_day",
            "ses_old",
            "user",
            1,
            ms(2026, 12, 24, 8, 30),
            &json!({ "text": "yesterday prompt" }),
        );
        drop(conn);

        let req = day_req(2026, 12, 25);
        let outcome = collect_from_path(&path, &req).unwrap();
        let events = &outcome.events;

        // Ascending started_at order.
        let times: Vec<&str> = events.iter().map(|e| e.started_at.as_str()).collect();
        let mut sorted = times.clone();
        sorted.sort();
        assert_eq!(times, sorted);

        let prompts = find_kind(events, "prompt");
        assert_eq!(prompts.len(), 1);
        let prompt = prompts[0];
        assert_eq!(prompt.source, "opencode");
        assert_eq!(prompt.project_id, None);
        assert_eq!(prompt.confidence, 0.0);
        assert_eq!(prompt.ended_at, None);
        let title = prompt.title.as_deref().unwrap();
        assert!(!title.contains('\n'), "prompt title must be single-line: {title}");
        assert!(title.contains("[REDACTED]"), "prompt title must be redacted: {title}");
        assert!(!title.contains("sk-abcdefghijklmnopqrstuvwxyz123456"));
        assert!(title.chars().count() <= 200);
        let payload = prompt.payload();
        assert_eq!(payload["session_id"], "ses_v2");
        assert_eq!(payload["directory"], "/work/recap/sub");
        assert_eq!(payload["project_dir"], "/work/recap");
        assert_eq!(payload["cwd"], "/work/recap/sub");
        assert_eq!(payload["opencode_schema"], "v2");
        let text = payload["text"].as_str().unwrap();
        assert!(text.contains("[REDACTED]"));
        assert!(!text.contains("sk-abcdefghijklmnopqrstuvwxyz123456"));
        assert!(text.chars().count() <= 2000);
        assert_eq!(prompt.started_at, rfc(2026, 12, 25, 9, 30));

        let commands = find_kind(events, "command");
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].title.as_deref(), Some("cargo test"));
        assert_eq!(commands[0].payload_str("command").as_deref(), Some("cargo test"));
        assert_eq!(commands[0].payload_str("tool").as_deref(), Some("shell"));
        assert_eq!(commands[0].payload_str("tool_use_id").as_deref(), Some("call_shell"));

        let reads = find_kind(events, "file_read");
        assert_eq!(reads.len(), 1);
        assert_eq!(reads[0].title.as_deref(), Some("/work/recap/src/main.rs"));
        assert_eq!(
            reads[0].payload_str("file_path").as_deref(),
            Some("/work/recap/src/main.rs")
        );

        let writes = find_kind(events, "file_write");
        let write_paths: Vec<String> = writes
            .iter()
            .map(|e| e.payload_str("file_path").unwrap())
            .collect();
        assert_eq!(writes.len(), 3);
        assert!(write_paths.contains(&"/work/recap/src/util.rs".to_string()));
        assert!(write_paths.contains(&"/work/recap/src/config.rs".to_string()));
        assert!(write_paths.contains(&"/work/recap/patch.rs".to_string()));
        let patch = writes
            .iter()
            .find(|e| e.payload_str("file_path").as_deref() == Some("/work/recap/patch.rs"))
            .unwrap();
        assert_eq!(patch.payload_str("tool").as_deref(), Some("apply_patch"));
        assert_eq!(patch.payload_str("tool_use_id").as_deref(), Some("call_patch"));

        let errors = find_kind(events, "tool_error");
        assert_eq!(errors.len(), 1);
        let err = errors[0];
        assert_eq!(err.title.as_deref(), Some("shell failed: permission denied"));
        assert_eq!(err.payload_str("tool").as_deref(), Some("shell"));
        assert_eq!(err.payload_str("error").as_deref(), Some("permission denied"));
        assert_eq!(err.payload_str("tool_use_id").as_deref(), Some("call_err"));

        let texts = find_kind(events, "assistant_text");
        let text_titles: Vec<&str> = texts
            .iter()
            .map(|e| e.title.as_deref().unwrap())
            .collect();
        assert_eq!(text_titles.len(), 2);
        assert!(text_titles.contains(&"Fixed the login bug and ran the tests."));
        assert!(text_titles.contains(&"Applied the patch from content."));
        for t in &texts {
            assert!(t.title.as_deref().unwrap().chars().count() <= 280);
            assert_eq!(t.payload_str("session_id").as_deref(), Some("ses_v2"));
        }

        // Nothing from yesterday, system noise, reasoning, or whitespace-only text.
        assert!(events
            .iter()
            .all(|e| e.payload_str("session_id").as_deref() == Some("ses_v2")));
        assert!(!events
            .iter()
            .any(|e| e.title.as_deref().unwrap_or("").contains("system noise")));
        assert!(!events
            .iter()
            .any(|e| e.title.as_deref().unwrap_or("").contains("internal reasoning")));
        assert_eq!(events.len(), 9);

        // Deterministic ids + cursor.
        let again = collect_from_path(&path, &req).unwrap();
        let ids: Vec<&str> = events.iter().map(|e| e.id.as_str()).collect();
        let ids_again: Vec<&str> = again.events.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids, ids_again);
        for id in &ids {
            assert!(id.starts_with("evt_"));
            assert_eq!(id.len(), 20);
        }
        assert_eq!(
            outcome.cursor.as_deref(),
            events.last().map(|e| e.started_at.as_str())
        );
        assert!(outcome.warnings.is_empty());
    }

    #[test]
    fn v2_part_timestamps_are_clamped_into_window() {
        let (_dir, path, conn) = open_temp_db("opencode.db", &format!("{PROJECT_DDL}\n{V2_DDL}"));
        insert_project(&conn, "prj1", "/work/recap");
        insert_v2_session(
            &conn,
            "ses_clamp",
            Some("prj1"),
            "/work/recap",
            ms(2026, 12, 24, 23, 0),
            ms(2026, 12, 25, 1, 0),
        );
        // Message inside window, part timestamp is yesterday.
        // Canonical time = part time (23:50), so it belongs to Dec 24, not Dec 25.
        insert_v2_message(
            &conn,
            "m_in",
            "ses_clamp",
            "assistant",
            1,
            ms(2026, 12, 25, 0, 30),
            &json!({ "content": [] }),
        );
        insert_v2_part(
            &conn,
            "p_late",
            "m_in",
            "ses_clamp",
            1,
            "tool",
            None,
            ms(2026, 12, 24, 23, 50),
            &json!({
                "type": "tool", "name": "read",
                "state": { "status": "completed", "input": { "filePath": "/work/recap/src/a.rs" } }
            }),
        );
        // Message outside window (yesterday), part timestamp inside today -> emit at part time.
        insert_v2_message(
            &conn,
            "m_prev",
            "ses_clamp",
            "assistant",
            0,
            ms(2026, 12, 24, 23, 55),
            &json!({ "content": [] }),
        );
        insert_v2_part(
            &conn,
            "p_early",
            "m_prev",
            "ses_clamp",
            1,
            "tool",
            None,
            ms(2026, 12, 25, 0, 10),
            &json!({
                "type": "tool", "name": "write",
                "state": { "status": "completed", "input": { "path": "/work/recap/src/b.rs" } }
            }),
        );
        // Both outside window -> nothing.
        insert_v2_message(
            &conn,
            "m_way_old",
            "ses_clamp",
            "assistant",
            -1,
            ms(2026, 12, 23, 22, 0),
            &json!({ "content": [] }),
        );
        insert_v2_part(
            &conn,
            "p_way_old",
            "m_way_old",
            "ses_clamp",
            1,
            "tool",
            None,
            ms(2026, 12, 23, 22, 5),
            &json!({
                "type": "tool", "name": "read",
                "state": { "status": "completed", "input": { "filePath": "/work/recap/src/old.rs" } }
            }),
        );
        drop(conn);

        let outcome = collect_from_path(&path, &day_req(2026, 12, 25)).unwrap();
        // p_late's canonical time (23:50 on Dec 24) is outside this window.
        assert!(find_kind(&outcome.events, "file_read").is_empty());
        let writes = find_kind(&outcome.events, "file_write");
        assert_eq!(writes.len(), 1);
        assert_eq!(writes[0].started_at, rfc(2026, 12, 25, 0, 10));
        assert!(!outcome
            .events
            .iter()
            .any(|e| e.payload_str("file_path").as_deref() == Some("/work/recap/src/old.rs")));

        // The same event is collected on Dec 24 at its canonical part time,
        // independent of which window collected it.
        let prev_day = collect_from_path(&path, &day_req(2026, 12, 24)).unwrap();
        let reads = find_kind(&prev_day.events, "file_read");
        assert_eq!(reads.len(), 1);
        assert_eq!(
            reads[0].payload_str("file_path").as_deref(),
            Some("/work/recap/src/a.rs")
        );
        assert_eq!(reads[0].started_at, rfc(2026, 12, 24, 23, 50));
        assert!(find_kind(&prev_day.events, "file_write").is_empty());
    }

    #[test]
    fn legacy_only_db_emits_expected_events() {
        let (_dir, path, conn) =
            open_temp_db("opencode.db", &format!("{PROJECT_DDL}\n{LEGACY_DDL}"));
        insert_project(&conn, "prjL", "/work/legacy");
        insert_legacy_session(
            &conn,
            "ses_legacy",
            Some("prjL"),
            "/work/legacy/app",
            ms(2026, 12, 25, 9, 0),
            ms(2026, 12, 25, 11, 0),
        );
        insert_legacy_session(
            &conn,
            "ses_legacy_old",
            Some("prjL"),
            "/work/legacy/app",
            ms(2026, 12, 24, 9, 0),
            ms(2026, 12, 24, 11, 0),
        );

        insert_legacy_message(&conn, "ml_u1", "ses_legacy", "user", ms(2026, 12, 25, 9, 30));
        insert_legacy_message(&conn, "ml_a1", "ses_legacy", "assistant", ms(2026, 12, 25, 10, 0));
        insert_legacy_message(&conn, "ml_u_old", "ses_legacy", "user", ms(2026, 12, 24, 23, 30));
        insert_legacy_message(
            &conn,
            "ml_u_other",
            "ses_legacy_old",
            "user",
            ms(2026, 12, 24, 9, 30),
        );

        insert_legacy_part(
            &conn,
            "pl_prompt",
            "ml_u1",
            "ses_legacy",
            ms(2026, 12, 25, 9, 30),
            &json!({ "type": "text", "text": "Refactor the legacy parser" }),
        );
        insert_legacy_part(
            &conn,
            "pl_bash",
            "ml_a1",
            "ses_legacy",
            ms(2026, 12, 25, 10, 1),
            &json!({
                "type": "tool", "tool": "bash", "callID": "call_legacy_bash",
                "state": { "status": "completed", "input": { "command": "cargo build" } }
            }),
        );
        insert_legacy_part(
            &conn,
            "pl_read",
            "ml_a1",
            "ses_legacy",
            ms(2026, 12, 25, 10, 2),
            &json!({
                "type": "tool", "tool": "read",
                "state": { "status": "completed", "input": { "filePath": "/work/legacy/src/lib.rs" } }
            }),
        );
        insert_legacy_part(
            &conn,
            "pl_write",
            "ml_a1",
            "ses_legacy",
            ms(2026, 12, 25, 10, 3),
            &json!({
                "type": "tool", "tool": "write",
                "state": { "status": "completed", "input": { "path": "/work/legacy/src/new.rs" } }
            }),
        );
        insert_legacy_part(
            &conn,
            "pl_glob",
            "ml_a1",
            "ses_legacy",
            ms(2026, 12, 25, 10, 4),
            &json!({
                "type": "tool", "tool": "glob",
                "state": { "status": "completed", "input": { "pattern": "**/*.rs" } }
            }),
        );
        insert_legacy_part(
            &conn,
            "pl_err",
            "ml_a1",
            "ses_legacy",
            ms(2026, 12, 25, 10, 5),
            &json!({
                "type": "tool", "tool": "bash",
                "state": {
                    "status": "error",
                    "input": { "command": "false" },
                    "error": "Tool execution aborted"
                }
            }),
        );
        insert_legacy_part(
            &conn,
            "pl_text",
            "ml_a1",
            "ses_legacy",
            ms(2026, 12, 25, 10, 30),
            &json!({ "type": "text", "text": "Legacy parser refactored." }),
        );
        insert_legacy_part(
            &conn,
            "pl_old",
            "ml_u_old",
            "ses_legacy",
            ms(2026, 12, 24, 23, 30),
            &json!({ "type": "text", "text": "Yesterday prompt" }),
        );
        insert_legacy_part(
            &conn,
            "pl_other_session",
            "ml_u_other",
            "ses_legacy_old",
            ms(2026, 12, 24, 9, 30),
            &json!({ "type": "text", "text": "Other session prompt" }),
        );
        insert_legacy_part(
            &conn,
            "pl_bash_old",
            "ml_a1",
            "ses_legacy",
            ms(2026, 12, 24, 10, 0),
            &json!({
                "type": "tool", "tool": "bash",
                "state": { "status": "completed", "input": { "command": "echo old" } }
            }),
        );
        drop(conn);

        let outcome = collect_from_path(&path, &day_req(2026, 12, 25)).unwrap();
        let events = &outcome.events;

        let prompts = find_kind(events, "prompt");
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0].title.as_deref(), Some("Refactor the legacy parser"));
        let p = prompts[0].payload();
        assert_eq!(p["session_id"], "ses_legacy");
        assert_eq!(p["directory"], "/work/legacy/app");
        assert_eq!(p["project_dir"], "/work/legacy");
        assert_eq!(p["cwd"], "/work/legacy/app");
        assert_eq!(p["opencode_schema"], "legacy");
        assert_eq!(p["text"], "Refactor the legacy parser");

        let commands = find_kind(events, "command");
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].title.as_deref(), Some("cargo build"));
        assert_eq!(commands[0].payload_str("command").as_deref(), Some("cargo build"));
        assert_eq!(
            commands[0].payload_str("tool_use_id").as_deref(),
            Some("call_legacy_bash")
        );

        let reads = find_kind(events, "file_read");
        assert_eq!(reads.len(), 1);
        assert_eq!(
            reads[0].payload_str("file_path").as_deref(),
            Some("/work/legacy/src/lib.rs")
        );

        let writes = find_kind(events, "file_write");
        assert_eq!(writes.len(), 1);
        assert_eq!(
            writes[0].payload_str("file_path").as_deref(),
            Some("/work/legacy/src/new.rs")
        );

        let calls = find_kind(events, "tool_call");
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].title.as_deref(), Some("glob"));
        assert_eq!(calls[0].payload_str("tool").as_deref(), Some("glob"));

        let errors = find_kind(events, "tool_error");
        assert_eq!(errors.len(), 1);
        assert_eq!(
            errors[0].title.as_deref(),
            Some("bash failed: Tool execution aborted")
        );
        assert_eq!(
            errors[0].payload_str("error").as_deref(),
            Some("Tool execution aborted")
        );

        let texts = find_kind(events, "assistant_text");
        assert_eq!(texts.len(), 1);
        assert_eq!(texts[0].title.as_deref(), Some("Legacy parser refactored."));
        assert_eq!(
            texts[0].payload_str("opencode_schema").as_deref(),
            Some("legacy")
        );

        assert!(events
            .iter()
            .all(|e| e.payload_str("session_id").as_deref() == Some("ses_legacy")));
        assert!(!events
            .iter()
            .any(|e| e.title.as_deref().unwrap_or("").contains("echo old")));
        assert!(!events
            .iter()
            .any(|e| e.title.as_deref().unwrap_or("").contains("Yesterday")));
        assert_eq!(events.len(), 7);
    }

    #[test]
    fn same_session_in_v2_and_legacy_prefers_v2() {
        let ddl = format!("{PROJECT_DDL}\n{V2_DDL}\n{LEGACY_DDL}");
        let (_dir, path, conn) = open_temp_db("opencode.db", &ddl);
        insert_project(&conn, "prj1", "/work/shared");

        insert_v2_session(
            &conn,
            "ses_shared",
            Some("prj1"),
            "/work/shared",
            ms(2026, 12, 25, 9, 0),
            ms(2026, 12, 25, 10, 0),
        );
        insert_v2_message(
            &conn,
            "mv_u",
            "ses_shared",
            "user",
            1,
            ms(2026, 12, 25, 9, 10),
            &json!({ "text": "v2 prompt wins" }),
        );

        insert_legacy_session(
            &conn,
            "ses_shared",
            Some("prj1"),
            "/work/shared",
            ms(2026, 12, 25, 9, 0),
            ms(2026, 12, 25, 10, 0),
        );
        insert_legacy_message(&conn, "ml_u", "ses_shared", "user", ms(2026, 12, 25, 9, 10));
        insert_legacy_part(
            &conn,
            "pl_u",
            "ml_u",
            "ses_shared",
            ms(2026, 12, 25, 9, 10),
            &json!({ "type": "text", "text": "legacy duplicate" }),
        );
        insert_legacy_part(
            &conn,
            "pl_tool",
            "ml_u",
            "ses_shared",
            ms(2026, 12, 25, 9, 20),
            &json!({
                "type": "tool", "tool": "bash",
                "state": { "status": "completed", "input": { "command": "echo duplicate" } }
            }),
        );

        insert_legacy_session(
            &conn,
            "ses_legacy_only",
            Some("prj1"),
            "/work/shared",
            ms(2026, 12, 25, 9, 0),
            ms(2026, 12, 25, 10, 0),
        );
        insert_legacy_message(
            &conn,
            "ml_only",
            "ses_legacy_only",
            "user",
            ms(2026, 12, 25, 9, 30),
        );
        insert_legacy_part(
            &conn,
            "pl_only",
            "ml_only",
            "ses_legacy_only",
            ms(2026, 12, 25, 9, 30),
            &json!({ "type": "text", "text": "legacy only prompt" }),
        );
        drop(conn);

        let outcome = collect_from_path(&path, &day_req(2026, 12, 25)).unwrap();
        let prompts = find_kind(&outcome.events, "prompt");
        let titles: Vec<&str> = prompts
            .iter()
            .map(|e| e.title.as_deref().unwrap())
            .collect();
        assert_eq!(titles.len(), 2);
        assert!(titles.contains(&"v2 prompt wins"));
        assert!(titles.contains(&"legacy only prompt"));
        assert!(!titles.contains(&"legacy duplicate"));

        let shared: Vec<&Event> = outcome
            .events
            .iter()
            .filter(|e| e.payload_str("session_id").as_deref() == Some("ses_shared"))
            .collect();
        assert_eq!(shared.len(), 1);
        assert_eq!(
            shared[0].payload_str("opencode_schema").as_deref(),
            Some("v2")
        );
        assert!(!outcome
            .events
            .iter()
            .any(|e| e.title.as_deref().unwrap_or("").contains("echo duplicate")));
        let legacy_only = prompts
            .iter()
            .find(|e| e.payload_str("session_id").as_deref() == Some("ses_legacy_only"))
            .unwrap();
        assert_eq!(
            legacy_only.payload_str("opencode_schema").as_deref(),
            Some("legacy")
        );
    }

    #[test]
    fn collect_missing_database_returns_error() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let home = tempfile::tempdir().unwrap();
        let missing = home.path().join("no-such-dir").join("opencode.db");
        let _env = EnvRestore::set(&[
            ("OPENCODE_DB", Some(missing.to_str().unwrap())),
            ("XDG_DATA_HOME", Some(home.path().to_str().unwrap())),
            ("HOME", Some(home.path().to_str().unwrap())),
        ]);
        let cfg = Config::default();
        let err = collect(&cfg, &day_req(2026, 12, 25)).unwrap_err();
        assert!(
            err.to_string().contains("opencode database not found"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn collect_public_uses_configured_path() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let (_dir, path, conn) =
            open_temp_db("opencode.db", &format!("{PROJECT_DDL}\n{V2_DDL}"));
        insert_project(&conn, "prj1", "/work/recap");
        insert_v2_session(
            &conn,
            "ses_cfg",
            Some("prj1"),
            "/work/recap",
            ms(2026, 12, 25, 9, 0),
            ms(2026, 12, 25, 10, 0),
        );
        insert_v2_message(
            &conn,
            "m_cfg",
            "ses_cfg",
            "user",
            1,
            ms(2026, 12, 25, 9, 5),
            &json!({ "text": "configured path works" }),
        );
        drop(conn);

        let home = tempfile::tempdir().unwrap();
        let _env = EnvRestore::set(&[
            ("OPENCODE_DB", None),
            ("XDG_DATA_HOME", Some(home.path().to_str().unwrap())),
            ("HOME", Some(home.path().to_str().unwrap())),
        ]);
        let mut cfg = Config::default();
        cfg.collectors.opencode.path = Some(path.to_string_lossy().into_owned());
        let outcome = collect(&cfg, &day_req(2026, 12, 25)).unwrap();
        assert_eq!(outcome.events.len(), 1);
        assert_eq!(
            outcome.events[0].title.as_deref(),
            Some("configured path works")
        );
    }

    #[test]
    fn missing_file_at_path_returns_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.db");
        let err = collect_from_path(&path, &day_req(2026, 12, 25)).unwrap_err();
        assert!(
            err.to_string().contains("not found"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn unrecognized_schema_returns_error() {
        let (_dir, path, conn) = open_temp_db("opencode.db", "CREATE TABLE unrelated (id TEXT);");
        drop(conn);
        let err = collect_from_path(&path, &day_req(2026, 12, 25)).unwrap_err();
        assert!(
            err.to_string()
                .contains("unrecognized opencode database schema"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn copy_db_to_temp_copies_wal_and_opens() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("opencode.db");
        let conn = Connection::open(&db_path).unwrap();
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
        conn.execute_batch("CREATE TABLE t (x INTEGER); INSERT INTO t VALUES (42);")
            .unwrap();
        let wal = sibling_with_suffix(&db_path, "-wal");
        assert!(wal.is_file(), "wal file should exist while connection is open");

        let (copy_conn, tmp) = copy_db_to_temp(&db_path).unwrap();
        let tmp_path = tmp.path().to_path_buf();
        assert!(tmp_path.join("opencode.db").is_file());
        assert!(tmp_path.join("opencode.db-wal").is_file());
        let value: i64 = copy_conn
            .query_row("SELECT x FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(value, 42);
        drop(copy_conn);
        drop(tmp);
        assert!(!tmp_path.exists());
        drop(conn);
    }

    #[test]
    fn open_db_reads_directly_then_falls_back_when_locked() {
        let (_dir, path, conn) =
            open_temp_db("opencode.db", "CREATE TABLE t (x INTEGER); INSERT INTO t VALUES (7);");
        drop(conn);

        let (direct, snap) = open_db(&path).unwrap();
        assert!(snap.is_none());
        let value: i64 = direct
            .query_row("SELECT x FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(value, 7);
        drop(direct);

        // Hold an exclusive lock so the direct read-only probe fails with SQLITE_BUSY.
        let holder = Connection::open(&path).unwrap();
        holder.execute_batch("BEGIN EXCLUSIVE;").unwrap();
        holder.execute("INSERT INTO t VALUES (8)", []).unwrap();

        let (copy, snap) = open_db(&path).unwrap();
        assert!(snap.is_some());
        let value: i64 = copy
            .query_row("SELECT x FROM t", [], |r| r.get(0))
            .unwrap();
        assert_eq!(value, 7);
        drop(copy);
        drop(holder);
    }

    #[test]
    fn v2_session_title_and_subagent_flag_are_stamped_on_all_events() {
        let (_dir, path, conn) = open_temp_db("opencode.db", &format!("{PROJECT_DDL}\n{V2_DDL}"));
        insert_project(&conn, "prj1", "/work/recap");

        // Main session with a title and no parent.
        insert_v2_session(
            &conn,
            "ses_main",
            Some("prj1"),
            "/work/recap",
            ms(2026, 12, 25, 9, 0),
            ms(2026, 12, 25, 10, 0),
        );
        set_session_meta(&conn, "session_v2", "ses_main", Some("Building PRD-Recap v0.2"), None);
        insert_v2_message(
            &conn,
            "m_main_u",
            "ses_main",
            "user",
            1,
            ms(2026, 12, 25, 9, 5),
            &json!({ "text": "Main prompt" }),
        );
        insert_v2_message(
            &conn,
            "m_main_a",
            "ses_main",
            "assistant",
            2,
            ms(2026, 12, 25, 9, 6),
            &json!({
                "content": [
                    {"type": "tool", "id": "call_main", "name": "read",
                     "state": {"status": "completed", "input": {"filePath": "/work/recap/a.rs"}}},
                    {"type": "text", "text": "Main reply"}
                ]
            }),
        );

        // Delegated/subagent session: non-empty parent_id, no title.
        insert_v2_session(
            &conn,
            "ses_sub",
            Some("prj1"),
            "/work/recap",
            ms(2026, 12, 25, 9, 0),
            ms(2026, 12, 25, 10, 0),
        );
        set_session_meta(&conn, "session_v2", "ses_sub", None, Some("ses_main"));
        insert_v2_message(
            &conn,
            "m_sub_u",
            "ses_sub",
            "user",
            1,
            ms(2026, 12, 25, 9, 10),
            &json!({ "text": "Delegated prompt" }),
        );

        // Title containing a fake secret must be redacted; long titles capped at 160 chars.
        insert_v2_session(
            &conn,
            "ses_long_title",
            Some("prj1"),
            "/work/recap",
            ms(2026, 12, 25, 9, 0),
            ms(2026, 12, 25, 10, 0),
        );
        let long_title = format!("Building {}", "very long title ".repeat(30));
        set_session_meta(&conn, "session_v2", "ses_long_title", Some(&long_title), None);
        insert_v2_message(
            &conn,
            "m_long_u",
            "ses_long_title",
            "user",
            1,
            ms(2026, 12, 25, 9, 20),
            &json!({ "text": "long title prompt" }),
        );
        drop(conn);

        let outcome = collect_from_path(&path, &day_req(2026, 12, 25)).unwrap();
        assert!(outcome.warnings.is_empty());

        let main_events: Vec<&Event> = outcome
            .events
            .iter()
            .filter(|e| e.payload_str("session_id").as_deref() == Some("ses_main"))
            .collect();
        assert_eq!(main_events.len(), 3);
        for ev in &main_events {
            assert_eq!(
                ev.payload_str("session_title").as_deref(),
                Some("Building PRD-Recap v0.2"),
                "kind={}",
                ev.kind
            );
            assert_eq!(ev.payload()["is_subagent"], false);
        }

        let sub_events: Vec<&Event> = outcome
            .events
            .iter()
            .filter(|e| e.payload_str("session_id").as_deref() == Some("ses_sub"))
            .collect();
        assert_eq!(sub_events.len(), 1);
        assert_eq!(sub_events[0].payload()["is_subagent"], true);
        assert_eq!(sub_events[0].payload_str("session_title").as_deref(), Some(""));

        let long_prompt = find_kind(&outcome.events, "prompt")
            .into_iter()
            .find(|e| e.payload_str("session_id").as_deref() == Some("ses_long_title"))
            .unwrap();
        let long_title_payload = long_prompt.payload_str("session_title").unwrap();
        assert_eq!(long_title_payload.chars().count(), SESSION_TITLE_MAX);
    }

    #[test]
    fn v2_secret_session_title_is_redacted_on_events() {
        let (_dir, path, conn) = open_temp_db("opencode.db", &format!("{PROJECT_DDL}\n{V2_DDL}"));
        insert_project(&conn, "prj1", "/work/recap");
        insert_v2_session(
            &conn,
            "ses_secret",
            Some("prj1"),
            "/work/recap",
            ms(2026, 12, 25, 9, 0),
            ms(2026, 12, 25, 10, 0),
        );
        let secret = "sk-abcdefghijklmnopqrstuvwxyz123456";
        set_session_meta(
            &conn,
            "session_v2",
            "ses_secret",
            Some(&format!("Fix auth with {secret} right now")),
            None,
        );
        insert_v2_message(
            &conn,
            "m_sec_u",
            "ses_secret",
            "user",
            1,
            ms(2026, 12, 25, 9, 5),
            &json!({ "text": "Prompt" }),
        );
        drop(conn);

        let outcome = collect_from_path(&path, &day_req(2026, 12, 25)).unwrap();
        assert_eq!(outcome.events.len(), 1);
        let title = outcome.events[0].payload_str("session_title").unwrap();
        assert!(!title.contains(secret), "secret leaked in session_title: {title}");
        assert_eq!(title, "Fix auth with [REDACTED] right now");
    }

    #[test]
    fn legacy_session_title_and_parent_flag_are_stamped() {
        let (_dir, path, conn) =
            open_temp_db("opencode.db", &format!("{PROJECT_DDL}\n{LEGACY_DDL}"));
        insert_project(&conn, "prjL", "/work/legacy");
        insert_legacy_session(
            &conn,
            "ses_legacy",
            Some("prjL"),
            "/work/legacy/app",
            ms(2026, 12, 25, 9, 0),
            ms(2026, 12, 25, 11, 0),
        );
        set_session_meta(&conn, "session", "ses_legacy", Some("Refactor legacy parser"), None);
        insert_legacy_message(&conn, "ml_u", "ses_legacy", "user", ms(2026, 12, 25, 9, 30));
        insert_legacy_part(
            &conn,
            "pl_prompt",
            "ml_u",
            "ses_legacy",
            ms(2026, 12, 25, 9, 30),
            &json!({ "type": "text", "text": "Refactor the legacy parser" }),
        );

        insert_legacy_session(
            &conn,
            "ses_legacy_sub",
            Some("prjL"),
            "/work/legacy/app",
            ms(2026, 12, 25, 9, 0),
            ms(2026, 12, 25, 11, 0),
        );
        let secret = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        set_session_meta(
            &conn,
            "session",
            "ses_legacy_sub",
            Some(&format!("Sub task {secret}")),
            Some("ses_legacy"),
        );
        insert_legacy_message(&conn, "ml_sub", "ses_legacy_sub", "user", ms(2026, 12, 25, 9, 40));
        insert_legacy_part(
            &conn,
            "pl_sub_prompt",
            "ml_sub",
            "ses_legacy_sub",
            ms(2026, 12, 25, 9, 40),
            &json!({ "type": "text", "text": "Sub prompt" }),
        );
        drop(conn);

        let outcome = collect_from_path(&path, &day_req(2026, 12, 25)).unwrap();
        let prompts = find_kind(&outcome.events, "prompt");
        assert_eq!(prompts.len(), 2);

        let main = prompts
            .iter()
            .find(|e| e.payload_str("session_id").as_deref() == Some("ses_legacy"))
            .unwrap();
        assert_eq!(main.payload_str("session_title").as_deref(), Some("Refactor legacy parser"));
        assert_eq!(main.payload()["is_subagent"], false);
        assert_eq!(main.payload()["opencode_schema"], "legacy");

        let sub = prompts
            .iter()
            .find(|e| e.payload_str("session_id").as_deref() == Some("ses_legacy_sub"))
            .unwrap();
        assert_eq!(sub.payload()["is_subagent"], true);
        let sub_title = sub.payload_str("session_title").unwrap();
        assert!(!sub_title.contains(secret), "secret leaked in legacy session_title: {sub_title}");
        assert_eq!(sub_title, "Sub task [REDACTED]");
    }

    #[test]
    fn missing_session_meta_columns_fall_back_to_empty_title_and_main_flag() {
        let v2_without_meta = r#"
            CREATE TABLE session_v2 (
                id TEXT PRIMARY KEY, project_id TEXT, directory TEXT,
                time_created INTEGER, time_updated INTEGER
            );
            CREATE TABLE session_message (
                id TEXT PRIMARY KEY, session_id TEXT, type TEXT, seq INTEGER,
                time_created INTEGER, time_updated INTEGER, data TEXT
            );
        "#;
        let (_dir, path, conn) =
            open_temp_db("opencode.db", &format!("{PROJECT_DDL}\n{v2_without_meta}"));
        insert_project(&conn, "prj1", "/work/recap");
        insert_v2_session(
            &conn,
            "ses_nocols",
            Some("prj1"),
            "/work/recap",
            ms(2026, 12, 25, 9, 0),
            ms(2026, 12, 25, 10, 0),
        );
        insert_v2_message(
            &conn,
            "m_nocols",
            "ses_nocols",
            "user",
            1,
            ms(2026, 12, 25, 9, 5),
            &json!({ "text": "No meta columns" }),
        );
        drop(conn);

        let outcome = collect_from_path(&path, &day_req(2026, 12, 25)).unwrap();
        assert_eq!(outcome.events.len(), 1);
        assert_eq!(outcome.events[0].payload_str("session_title").as_deref(), Some(""));
        assert_eq!(outcome.events[0].payload()["is_subagent"], false);

        let legacy_without_meta = r#"
            CREATE TABLE session (
                id TEXT PRIMARY KEY, project_id TEXT, directory TEXT,
                time_created INTEGER, time_updated INTEGER
            );
            CREATE TABLE message (
                id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER,
                time_updated INTEGER, data TEXT
            );
            CREATE TABLE part (
                id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT,
                time_created INTEGER, time_updated INTEGER, data TEXT
            );
        "#;
        let (_dir2, path2, conn2) =
            open_temp_db("opencode.db", &format!("{PROJECT_DDL}\n{legacy_without_meta}"));
        insert_project(&conn2, "prj1", "/work/recap");
        insert_legacy_session(
            &conn2,
            "ses_legacy_nocols",
            Some("prj1"),
            "/work/recap",
            ms(2026, 12, 25, 9, 0),
            ms(2026, 12, 25, 10, 0),
        );
        insert_legacy_message(&conn2, "ml_nocols", "ses_legacy_nocols", "user", ms(2026, 12, 25, 9, 5));
        insert_legacy_part(
            &conn2,
            "pl_nocols",
            "ml_nocols",
            "ses_legacy_nocols",
            ms(2026, 12, 25, 9, 5),
            &json!({ "type": "text", "text": "Legacy no meta columns" }),
        );
        drop(conn2);

        let legacy_outcome = collect_from_path(&path2, &day_req(2026, 12, 25)).unwrap();
        assert_eq!(legacy_outcome.events.len(), 1);
        assert_eq!(
            legacy_outcome.events[0].payload_str("session_title").as_deref(),
            Some("")
        );
        assert_eq!(legacy_outcome.events[0].payload()["is_subagent"], false);
    }
}
