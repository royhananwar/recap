//! Claude Code JSONL transcript collector.
//!
//! Reads `*.jsonl` transcripts recursively under the resolved Claude projects
//! directory (including `<session>/subagents/*.jsonl`) and emits normalized
//! events for lines whose timestamp falls inside the requested UTC window.

use super::{CollectOutcome, CollectRequest};
use crate::config::Config;
use crate::models::Event;
use crate::trace::trace;
use crate::util::{
    clean_title, format_rfc3339, now_rfc3339, parse_rfc3339, redact_secrets, sha256_hex,
    truncate_chars,
};
use anyhow::Result;
use chrono::{DateTime, Utc};
use serde_json::{json, Map, Value};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

const SOURCE: &str = "claude_code";

/// Collect Claude Code events within `[req.start, req.end)`.
pub fn collect(cfg: &Config, req: &CollectRequest) -> Result<CollectOutcome> {
    let root = cfg.claude_projects_dir();
    if !root.is_dir() {
        anyhow::bail!(
            "Claude Code projects directory not found: {}",
            root.display()
        );
    }

    let mut warnings: Vec<String> = Vec::new();
    let mut files: Vec<PathBuf> = Vec::new();
    for entry in WalkDir::new(&root).follow_links(false).sort_by_file_name() {
        match entry {
            Ok(e) => {
                let is_jsonl = e
                    .path()
                    .extension()
                    .and_then(|x| x.to_str())
                    .map(|x| x == "jsonl")
                    .unwrap_or(false);
                if e.file_type().is_file() && is_jsonl {
                    files.push(e.into_path());
                }
            }
            Err(err) => warnings.push(format!("{SOURCE}: skipped unreadable entry: {err}")),
        }
    }

    let mut events: Vec<Event> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut parsed_count = 0usize;
    let mut skipped_count = 0usize;

    for path in &files {
        // A transcript's mtime is its last write, which is never earlier than
        // its last event. Files untouched since before the window cannot
        // contain in-window events, so skip parsing them entirely.
        if let Ok(meta) = std::fs::metadata(path) {
            if let Ok(modified) = meta.modified() {
                let modified: chrono::DateTime<chrono::Utc> = modified.into();
                if modified < req.start {
                    skipped_count += 1;
                    continue;
                }
            }
        }
        parsed_count += 1;
        let is_subagent = path_is_subagent_transcript(path);
        collect_file(path, req, is_subagent, &mut events, &mut seen, &mut warnings);
    }

    // Stable sort keeps file/line/block order for events sharing a timestamp.
    events.sort_by(|a, b| a.started_at.cmp(&b.started_at));
    let cursor = events.last().map(|e| e.started_at.clone());
    trace(
        "claude_code",
        format!(
            "{}: {} jsonl file(s), {} parsed, {} skipped (mtime), {} event(s) in window",
            root.display(),
            files.len(),
            parsed_count,
            skipped_count,
            events.len()
        ),
    );

    Ok(CollectOutcome {
        events,
        cursor,
        warnings,
    })
}

/// A transcript is a subagent transcript when one of its ancestor directory
/// components is literally named `subagents` (real layout:
/// `<project>/<session-uuid>/subagents/agent-xxxx.jsonl`).
fn path_is_subagent_transcript(path: &Path) -> bool {
    path.parent()
        .map(|dir| {
            dir.components()
                .any(|c| c.as_os_str() == "subagents")
        })
        .unwrap_or(false)
}

fn collect_file(
    path: &Path,
    req: &CollectRequest,
    is_subagent: bool,
    events: &mut Vec<Event>,
    seen: &mut HashSet<String>,
    warnings: &mut Vec<String>,
) {
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(err) => {
            warnings.push(format!(
                "{SOURCE}: failed to read {}: {err}",
                path.display()
            ));
            return;
        }
    };
    let text = String::from_utf8_lossy(&bytes);
    let file_stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string();
    let file_string = path.to_string_lossy().into_owned();
    let mut malformed = 0usize;

    for (line_idx, line) in text.lines().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<Value>(trimmed) {
            Ok(value) => process_line(
                &value,
                line_idx,
                &file_stem,
                &file_string,
                is_subagent,
                req,
                events,
                seen,
            ),
            Err(_) => malformed += 1,
        }
    }

    if malformed > 0 {
        warnings.push(format!(
            "{SOURCE}: skipped {malformed} malformed line(s) in {}",
            path.display()
        ));
    }
}

struct LineCtx<'a> {
    session_id: &'a str,
    uuid: &'a str,
    cwd: Option<&'a str>,
    git_branch: Option<&'a str>,
    file: &'a str,
    is_subagent: bool,
    ts: DateTime<Utc>,
}

#[allow(clippy::too_many_arguments)]
fn process_line(
    value: &Value,
    line_idx: usize,
    file_stem: &str,
    file: &str,
    is_subagent: bool,
    req: &CollectRequest,
    events: &mut Vec<Event>,
    seen: &mut HashSet<String>,
) {
    let Some(line_type) = value.get("type").and_then(|v| v.as_str()) else {
        return;
    };
    if line_type != "user" && line_type != "assistant" {
        return;
    }
    if value
        .get("isMeta")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return;
    }
    let Some(ts) = value
        .get("timestamp")
        .and_then(|v| v.as_str())
        .and_then(parse_rfc3339)
    else {
        return;
    };
    if ts < req.start || ts >= req.end {
        return;
    }

    let session_id = value
        .get("sessionId")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(file_stem)
        .to_string();
    let uuid = value
        .get("uuid")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| format!("{session_id}#L{line_idx}"));
    let Some(content) = value.get("message").and_then(|m| m.get("content")) else {
        return;
    };

    let ctx = LineCtx {
        session_id: &session_id,
        uuid: &uuid,
        cwd: value.get("cwd").and_then(|v| v.as_str()),
        git_branch: value.get("gitBranch").and_then(|v| v.as_str()),
        file,
        is_subagent,
        ts,
    };

    match line_type {
        "user" => process_user(content, &ctx, events, seen),
        "assistant" => process_assistant(content, &ctx, events, seen),
        _ => {}
    }
}

fn base_payload(ctx: &LineCtx, extra: Value) -> Value {
    let mut obj = Map::new();
    obj.insert(
        "session_id".to_string(),
        Value::String(ctx.session_id.to_string()),
    );
    obj.insert("uuid".to_string(), Value::String(ctx.uuid.to_string()));
    obj.insert(
        "cwd".to_string(),
        ctx.cwd
            .map(|s| Value::String(s.to_string()))
            .unwrap_or(Value::Null),
    );
    obj.insert(
        "git_branch".to_string(),
        ctx.git_branch
            .map(|s| Value::String(s.to_string()))
            .unwrap_or(Value::Null),
    );
    obj.insert("file".to_string(), Value::String(ctx.file.to_string()));
    obj.insert("is_subagent".to_string(), Value::Bool(ctx.is_subagent));
    if let Value::Object(extra) = extra {
        for (k, v) in extra {
            obj.insert(k, v);
        }
    }
    Value::Object(obj)
}

#[allow(clippy::too_many_arguments)]
fn push_event(
    events: &mut Vec<Event>,
    seen: &mut HashSet<String>,
    ctx: &LineCtx,
    block_idx: usize,
    kind: &str,
    title: String,
    payload: Value,
) {
    let id_source = format!(
        "{SOURCE}|{}|{}|{}",
        ctx.session_id, ctx.uuid, block_idx
    );
    let id = format!("evt_{}", &sha256_hex(&id_source)[..16]);
    if !seen.insert(id.clone()) {
        return;
    }
    events.push(Event {
        id,
        source: SOURCE.to_string(),
        kind: kind.to_string(),
        started_at: format_rfc3339(ctx.ts),
        ended_at: None,
        project_id: None,
        title: Some(title),
        payload_json: payload.to_string(),
        confidence: 0.0,
        created_at: now_rfc3339(),
    });
}

fn process_user(
    content: &Value,
    ctx: &LineCtx,
    events: &mut Vec<Event>,
    seen: &mut HashSet<String>,
) {
    match content {
        Value::String(text) => {
            if !text.trim().is_empty() {
                emit_prompt(text, 0, ctx, events, seen);
            }
        }
        Value::Array(blocks) => {
            for (idx, block) in blocks.iter().enumerate() {
                match block.get("type").and_then(|t| t.as_str()) {
                    Some("text") => {
                        if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                            if !text.trim().is_empty() {
                                emit_prompt(text, idx, ctx, events, seen);
                            }
                        }
                    }
                    Some("tool_result") => {
                        let is_error = block
                            .get("is_error")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        if is_error {
                            emit_tool_error(block, idx, ctx, events, seen);
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

fn emit_prompt(
    text: &str,
    block_idx: usize,
    ctx: &LineCtx,
    events: &mut Vec<Event>,
    seen: &mut HashSet<String>,
) {
    let title = clean_title(text, 200);
    // Cap the stored prompt excerpt so long prompts (and anything redaction
    // missed) are not persisted or exported verbatim in full.
    let excerpt = truncate_chars(&redact_secrets(text), 2000);
    let payload = base_payload(ctx, json!({ "text": excerpt }));
    push_event(events, seen, ctx, block_idx, "prompt", title, payload);
}

/// Extract textual content from a `tool_result` block's `content` field.
fn extract_result_text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|item| match item {
                Value::String(s) => Some(s.clone()),
                Value::Object(obj) => obj
                    .get("text")
                    .and_then(|t| t.as_str())
                    .map(|s| s.to_string()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn emit_tool_error(
    block: &Value,
    block_idx: usize,
    ctx: &LineCtx,
    events: &mut Vec<Event>,
    seen: &mut HashSet<String>,
) {
    let raw = block
        .get("content")
        .map(extract_result_text)
        .unwrap_or_default();
    let error = redact_secrets(&raw);
    let first_line = error
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or_default();
    let title = {
        let t = clean_title(first_line, 120);
        if t.trim().is_empty() {
            "Tool error".to_string()
        } else {
            t
        }
    };
    let tool_use_id = block
        .get("tool_use_id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string());
    let payload = base_payload(
        ctx,
        json!({ "tool_use_id": tool_use_id, "error": error }),
    );
    push_event(events, seen, ctx, block_idx, "tool_error", title, payload);
}

fn process_assistant(
    content: &Value,
    ctx: &LineCtx,
    events: &mut Vec<Event>,
    seen: &mut HashSet<String>,
) {
    match content {
        Value::String(text) => {
            if !text.trim().is_empty() {
                emit_assistant_text(text, 0, ctx, events, seen);
            }
        }
        Value::Array(blocks) => {
            for (idx, block) in blocks.iter().enumerate() {
                match block.get("type").and_then(|t| t.as_str()) {
                    Some("text") => {
                        if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                            if !text.trim().is_empty() {
                                emit_assistant_text(text, idx, ctx, events, seen);
                            }
                        }
                    }
                    Some("tool_use") => emit_tool_use(block, idx, ctx, events, seen),
                    // `thinking` and any unknown block types are skipped.
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

fn emit_assistant_text(
    text: &str,
    block_idx: usize,
    ctx: &LineCtx,
    events: &mut Vec<Event>,
    seen: &mut HashSet<String>,
) {
    let excerpt = clean_title(text, 280);
    if excerpt.is_empty() {
        return;
    }
    let payload = base_payload(ctx, json!({ "text": excerpt }));
    push_event(
        events,
        seen,
        ctx,
        block_idx,
        "assistant_text",
        excerpt.clone(),
        payload,
    );
}

fn input_str(input: &Value, key: &str) -> Option<String> {
    input
        .get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

fn emit_tool_use(
    block: &Value,
    block_idx: usize,
    ctx: &LineCtx,
    events: &mut Vec<Event>,
    seen: &mut HashSet<String>,
) {
    let name = block
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("tool");
    let input = block.get("input").cloned().unwrap_or(Value::Null);
    let tool_use_id = block.get("id").and_then(|v| v.as_str()).map(|s| s.to_string());

    match name {
        "Read" => {
            let path = input_str(&input, "file_path")
                .or_else(|| input_str(&input, "path"))
                .unwrap_or_default();
            let title = clean_title(&path, 120);
            let payload = base_payload(
                ctx,
                json!({
                    "tool": name,
                    "tool_use_id": tool_use_id,
                    "file_path": redact_secrets(&path),
                }),
            );
            push_event(events, seen, ctx, block_idx, "file_read", title, payload);
        }
        "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => {
            let path = input_str(&input, "file_path")
                .or_else(|| input_str(&input, "notebook_path"))
                .or_else(|| input_str(&input, "path"))
                .unwrap_or_default();
            let title = clean_title(&path, 120);
            let payload = base_payload(
                ctx,
                json!({
                    "tool": name,
                    "tool_use_id": tool_use_id,
                    "file_path": redact_secrets(&path),
                }),
            );
            push_event(events, seen, ctx, block_idx, "file_write", title, payload);
        }
        "Bash" => {
            let command = input_str(&input, "command").unwrap_or_default();
            let title = clean_title(&command, 120);
            let payload = base_payload(
                ctx,
                json!({
                    "tool": name,
                    "tool_use_id": tool_use_id,
                    "command": redact_secrets(&command),
                }),
            );
            push_event(events, seen, ctx, block_idx, "command", title, payload);
        }
        _ => {
            let serialized = serde_json::to_string(&input).unwrap_or_default();
            let summary = clean_title(&serialized, 120);
            let title = if summary.is_empty() || summary == "null" || summary == "{}" {
                clean_title(name, 120)
            } else {
                clean_title(&format!("{name} {summary}"), 120)
            };
            let payload = base_payload(
                ctx,
                json!({
                    "tool": name,
                    "tool_use_id": tool_use_id,
                    "summary": summary,
                }),
            );
            push_event(events, seen, ctx, block_idx, "tool_call", title, payload);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use chrono::TimeZone;
    use std::fs;

    fn cfg_for(root: &Path) -> Config {
        let mut cfg = Config::default();
        cfg.collectors.claude_code.path = Some(root.to_string_lossy().into_owned());
        cfg
    }

    fn window() -> CollectRequest {
        CollectRequest {
            start: Utc.with_ymd_and_hms(2026, 1, 15, 0, 0, 0).unwrap(),
            end: Utc.with_ymd_and_hms(2026, 1, 16, 0, 0, 0).unwrap(),
        }
    }

    fn write_jsonl(root: &Path, rel: &str, lines: &[String]) {
        let p = root.join(rel);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        let mut body = lines.join("\n");
        if !body.is_empty() {
            body.push('\n');
        }
        fs::write(p, body).unwrap();
    }

    fn user_line(ts: &str, uuid: &str, sid: &str, text: &str) -> String {
        json!({
            "type": "user",
            "timestamp": ts,
            "uuid": uuid,
            "sessionId": sid,
            "cwd": "/repo",
            "gitBranch": "main",
            "isMeta": false,
            "message": {"role": "user", "content": text}
        })
        .to_string()
    }

    fn user_blocks(ts: &str, uuid: &str, sid: &str, blocks: Value) -> String {
        json!({
            "type": "user",
            "timestamp": ts,
            "uuid": uuid,
            "sessionId": sid,
            "cwd": "/repo",
            "gitBranch": "main",
            "message": {"role": "user", "content": blocks}
        })
        .to_string()
    }

    fn assistant_line(ts: &str, uuid: &str, sid: &str, blocks: Value) -> String {
        json!({
            "type": "assistant",
            "timestamp": ts,
            "uuid": uuid,
            "sessionId": sid,
            "cwd": "/repo",
            "gitBranch": "main",
            "message": {"role": "assistant", "content": blocks}
        })
        .to_string()
    }

    fn by_kind<'a>(events: &'a [Event], kind: &str) -> Vec<&'a Event> {
        events.iter().filter(|e| e.kind == kind).collect()
    }

    #[test]
    fn prompt_string_and_text_blocks() {
        let tmp = tempfile::tempdir().unwrap();
        let sid = "sess-1";
        write_jsonl(
            tmp.path(),
            "proj/sess-1.jsonl",
            &[
                user_line("2026-01-15T10:00:00Z", "u1", sid, "Fix the login bug"),
                user_blocks(
                    "2026-01-15T10:00:05Z",
                    "u2",
                    sid,
                    json!([{"type": "text", "text": "Also add a regression test"}]),
                ),
                assistant_line(
                    "2026-01-15T10:00:10Z",
                    "a1",
                    sid,
                    json!([{"type": "text", "text": "Sure, working on it.\nSecond line"}]),
                ),
            ],
        );

        let out = collect(&cfg_for(tmp.path()), &window()).unwrap();
        assert_eq!(out.events.len(), 3);
        assert!(out.warnings.is_empty());

        let prompts = by_kind(&out.events, "prompt");
        assert_eq!(prompts.len(), 2);
        assert_eq!(prompts[0].title.as_deref(), Some("Fix the login bug"));
        let p0 = prompts[0].payload();
        assert_eq!(p0["text"], "Fix the login bug");
        assert_eq!(p0["session_id"], sid);
        assert_eq!(p0["uuid"], "u1");
        assert_eq!(p0["cwd"], "/repo");
        assert_eq!(p0["git_branch"], "main");
        assert!(p0["file"].as_str().unwrap().ends_with("sess-1.jsonl"));

        assert_eq!(
            prompts[1].title.as_deref(),
            Some("Also add a regression test")
        );
        assert_eq!(prompts[1].payload()["uuid"], "u2");

        let texts = by_kind(&out.events, "assistant_text");
        assert_eq!(texts.len(), 1);
        assert_eq!(
            texts[0].title.as_deref(),
            Some("Sure, working on it. Second line")
        );
        assert_eq!(
            texts[0].payload()["text"],
            "Sure, working on it. Second line"
        );
        assert_eq!(texts[0].payload()["uuid"], "a1");
    }

    #[test]
    fn tool_use_mappings() {
        let tmp = tempfile::tempdir().unwrap();
        let sid = "sess-tools";
        let blocks = json!([
            {"type": "thinking", "thinking": "secret thoughts"},
            {"type": "tool_use", "id": "call_read", "name": "Read", "input": {"file_path": "/repo/src/main.rs"}},
            {"type": "tool_use", "id": "call_read2", "name": "Read", "input": {"path": "/repo/src/alt.rs"}},
            {"type": "tool_use", "id": "call_write", "name": "Write", "input": {"file_path": "/repo/src/new.rs", "content": "x"}},
            {"type": "tool_use", "id": "call_edit", "name": "Edit", "input": {"file_path": "/repo/src/edit.rs"}},
            {"type": "tool_use", "id": "call_multi", "name": "MultiEdit", "input": {"file_path": "/repo/src/multi.rs"}},
            {"type": "tool_use", "id": "call_nb", "name": "NotebookEdit", "input": {"notebook_path": "/repo/nb.ipynb"}},
            {"type": "tool_use", "id": "call_bash", "name": "Bash", "input": {"command": "cargo test"}},
            {"type": "tool_use", "id": "call_glob", "name": "Glob", "input": {"pattern": "src/**/*.rs"}},
            {"type": "tool_use", "id": "call_grep", "name": "Grep", "input": {"pattern": "TODO", "path": "src"}}
        ]);
        write_jsonl(
            tmp.path(),
            "proj/tools.jsonl",
            &[assistant_line("2026-01-15T11:00:00Z", "a-tools", sid, blocks)],
        );

        let out = collect(&cfg_for(tmp.path()), &window()).unwrap();
        assert!(out.warnings.is_empty());
        // thinking block is skipped: 9 tool_use blocks emitted.
        assert_eq!(out.events.len(), 9);
        assert!(by_kind(&out.events, "assistant_text").is_empty());

        let reads = by_kind(&out.events, "file_read");
        assert_eq!(reads.len(), 2);
        assert_eq!(reads[0].title.as_deref(), Some("/repo/src/main.rs"));
        assert_eq!(reads[0].payload()["file_path"], "/repo/src/main.rs");
        assert_eq!(reads[0].payload()["tool_use_id"], "call_read");
        assert_eq!(reads[0].payload()["tool"], "Read");
        assert_eq!(reads[1].payload()["file_path"], "/repo/src/alt.rs");
        assert_eq!(reads[1].payload()["tool_use_id"], "call_read2");

        let writes = by_kind(&out.events, "file_write");
        assert_eq!(writes.len(), 4);
        assert_eq!(writes[0].payload()["file_path"], "/repo/src/new.rs");
        assert_eq!(writes[0].payload()["tool_use_id"], "call_write");
        assert_eq!(writes[1].payload()["file_path"], "/repo/src/edit.rs");
        assert_eq!(writes[2].payload()["file_path"], "/repo/src/multi.rs");
        assert_eq!(writes[3].payload()["file_path"], "/repo/nb.ipynb");
        assert_eq!(writes[3].payload()["tool"], "NotebookEdit");

        let cmds = by_kind(&out.events, "command");
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0].title.as_deref(), Some("cargo test"));
        assert_eq!(cmds[0].payload()["command"], "cargo test");
        assert_eq!(cmds[0].payload()["tool_use_id"], "call_bash");

        let calls = by_kind(&out.events, "tool_call");
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].payload()["tool"], "Glob");
        assert_eq!(calls[0].payload()["tool_use_id"], "call_glob");
        assert!(calls[0].title.as_deref().unwrap().starts_with("Glob "));
        assert!(calls[0].payload()["summary"].as_str().unwrap().contains("src/**/*.rs"));
        assert!(calls[1].title.as_deref().unwrap().starts_with("Grep "));

        for ev in &out.events {
            let p = ev.payload();
            assert_eq!(p["session_id"], sid);
            assert_eq!(p["cwd"], "/repo");
            assert_eq!(p["git_branch"], "main");
            assert_eq!(p["uuid"], "a-tools");
            assert_eq!(ev.source, "claude_code");
            assert_eq!(ev.started_at, "2026-01-15T11:00:00Z");
            assert!(ev.ended_at.is_none());
            assert!(ev.project_id.is_none());
            assert_eq!(ev.confidence, 0.0);
        }
    }

    #[test]
    fn tool_error_emitted_and_non_error_tool_result_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let sid = "sess-err";
        let blocks = json!([
            {
                "type": "tool_result",
                "tool_use_id": "call_x",
                "is_error": true,
                "content": "Error: permission denied for /etc/passwd\nstack line 2"
            },
            {
                "type": "tool_result",
                "tool_use_id": "call_ok",
                "is_error": false,
                "content": "ok output"
            },
            {
                "type": "tool_result",
                "tool_use_id": "call_ok2",
                "content": "no is_error flag"
            },
            {"type": "text", "text": "Why did that fail?"}
        ]);
        write_jsonl(
            tmp.path(),
            "proj/err.jsonl",
            &[user_blocks("2026-01-15T12:00:00Z", "u-err", sid, blocks)],
        );

        let out = collect(&cfg_for(tmp.path()), &window()).unwrap();
        assert_eq!(out.events.len(), 2);
        let errs = by_kind(&out.events, "tool_error");
        assert_eq!(errs.len(), 1);
        assert_eq!(
            errs[0].title.as_deref(),
            Some("Error: permission denied for /etc/passwd")
        );
        let p = errs[0].payload();
        assert_eq!(p["tool_use_id"], "call_x");
        assert!(p["error"].as_str().unwrap().contains("stack line 2"));
        assert_eq!(p["session_id"], sid);

        let prompts = by_kind(&out.events, "prompt");
        assert_eq!(prompts.len(), 1);
        assert_eq!(prompts[0].title.as_deref(), Some("Why did that fail?"));
    }

    #[test]
    fn tool_error_array_content_and_long_first_line_truncated() {
        let tmp = tempfile::tempdir().unwrap();
        let long = format!("Boom {}", "x".repeat(300));
        let blocks = json!([
            {
                "type": "tool_result",
                "tool_use_id": "call_y",
                "is_error": true,
                "content": [{"type": "text", "text": long}, {"type": "text", "text": "more"}]
            }
        ]);
        write_jsonl(
            tmp.path(),
            "proj/err2.jsonl",
            &[user_blocks("2026-01-15T12:05:00Z", "u-err2", "sess-err2", blocks)],
        );
        let out = collect(&cfg_for(tmp.path()), &window()).unwrap();
        assert_eq!(out.events.len(), 1);
        let title = out.events[0].title.as_deref().unwrap();
        assert!(title.chars().count() <= 120);
        assert!(title.starts_with("Boom"));
        assert!(out.events[0].payload()["error"].as_str().unwrap().contains("more"));
    }

    #[test]
    fn ignores_meta_system_progress_thinking_and_malformed() {
        let tmp = tempfile::tempdir().unwrap();
        let sid = "sess-ignore";
        let meta_user = json!({
            "type": "user",
            "timestamp": "2026-01-15T10:00:00Z",
            "uuid": "meta",
            "sessionId": sid,
            "isMeta": true,
            "message": {"role": "user", "content": "Caveat: injected meta"}
        })
        .to_string();
        let lines = vec![
            meta_user,
            json!({"type": "system", "timestamp": "2026-01-15T10:00:01Z", "uuid": "sys", "sessionId": sid}).to_string(),
            json!({"type": "progress", "timestamp": "2026-01-15T10:00:02Z", "uuid": "prog", "sessionId": sid}).to_string(),
            json!({"type": "file-history-snapshot", "timestamp": "2026-01-15T10:00:03Z", "uuid": "fhs", "sessionId": sid}).to_string(),
            json!({"type": "queue-operation", "timestamp": "2026-01-15T10:00:04Z", "uuid": "qo", "sessionId": sid}).to_string(),
            json!({"type": "last-prompt", "timestamp": "2026-01-15T10:00:05Z", "uuid": "lp", "sessionId": sid}).to_string(),
            json!({"type": "surprise", "timestamp": "2026-01-15T10:00:06Z", "uuid": "unk", "sessionId": sid}).to_string(),
            json!({"type": "assistant", "timestamp": "2026-01-15T10:00:07Z", "uuid": "think", "sessionId": sid,
                   "message": {"role": "assistant", "content": [{"type": "thinking", "thinking": "hmm"}]}}).to_string(),
            "this is not json at all".to_string(),
            "{\"type\": \"user\", broken".to_string(),
        ];
        write_jsonl(tmp.path(), "proj/ignore.jsonl", &lines);

        let out = collect(&cfg_for(tmp.path()), &window()).unwrap();
        assert!(out.events.is_empty());
        assert_eq!(out.warnings.len(), 1);
        assert!(out.warnings[0].contains("2 malformed"));
        assert!(out.cursor.is_none());
    }

    #[test]
    fn window_filtering_is_half_open() {
        let tmp = tempfile::tempdir().unwrap();
        let sid = "sess-win";
        let lines = vec![
            user_line("2026-01-14T23:59:59Z", "u-before", sid, "before start"),
            user_line("2026-01-15T00:00:00Z", "u-start", sid, "at start"),
            user_line("2026-01-15T23:59:59Z", "u-late", sid, "before end"),
            user_line("2026-01-16T00:00:00Z", "u-end", sid, "at end (excluded)"),
            user_line("2026-01-17T00:00:00Z", "u-after", sid, "after end"),
            // Offset timestamp: 2026-01-15T06:00:00+07:00 == 2026-01-14T23:00:00Z (excluded).
            user_line("2026-01-15T06:00:00+07:00", "u-offset", sid, "offset excluded"),
            // Missing / bad timestamp lines are skipped.
            json!({"type": "user", "uuid": "u-nots", "sessionId": sid, "message": {"role": "user", "content": "no ts"}}).to_string(),
            json!({"type": "user", "timestamp": "not-a-timestamp", "uuid": "u-badts", "sessionId": sid, "message": {"role": "user", "content": "bad ts"}}).to_string(),
        ];
        write_jsonl(tmp.path(), "proj/win.jsonl", &lines);

        let out = collect(&cfg_for(tmp.path()), &window()).unwrap();
        let texts: Vec<_> = out
            .events
            .iter()
            .map(|e| e.title.clone().unwrap())
            .collect();
        assert_eq!(texts, vec!["at start", "before end"]);
        assert_eq!(out.cursor.as_deref(), Some("2026-01-15T23:59:59Z"));
    }

    #[test]
    fn subagent_transcript_is_included() {
        let tmp = tempfile::tempdir().unwrap();
        let sid = "sess-parent";
        let sub_session = json!({
            "type": "user",
            "timestamp": "2026-01-15T13:00:00Z",
            "uuid": "sub-u1",
            "sessionId": sid,
            "cwd": "/repo",
            "gitBranch": "main",
            "isSidechain": true,
            "message": {"role": "user", "content": "Explore the codebase"}
        })
        .to_string();
        let sub_assistant = assistant_line(
            "2026-01-15T13:00:05Z",
            "sub-a1",
            sid,
            json!([{"type": "tool_use", "id": "call_sub", "name": "Read", "input": {"file_path": "/repo/a.rs"}}]),
        );
        write_jsonl(
            tmp.path(),
            "proj/sess-parent.jsonl",
            &[user_line("2026-01-15T12:30:00Z", "main-u1", sid, "Main prompt")],
        );
        write_jsonl(
            tmp.path(),
            "proj/sess-parent/subagents/agent-abc.jsonl",
            &[sub_session, sub_assistant],
        );

        let out = collect(&cfg_for(tmp.path()), &window()).unwrap();
        assert_eq!(out.events.len(), 3);
        let titles: Vec<_> = out
            .events
            .iter()
            .map(|e| e.title.clone().unwrap())
            .collect();
        assert_eq!(titles, vec!["Main prompt", "Explore the codebase", "/repo/a.rs"]);

        let sub_prompt = out
            .events
            .iter()
            .find(|e| e.title.as_deref() == Some("Explore the codebase"))
            .unwrap();
        assert!(sub_prompt.payload()["file"]
            .as_str()
            .unwrap()
            .contains("subagents/agent-abc.jsonl"));

        let read = by_kind(&out.events, "file_read")[0];
        assert_eq!(read.payload()["tool_use_id"], "call_sub");

        // Main transcript events are not flagged; subagent transcript events are.
        let main_prompt = out
            .events
            .iter()
            .find(|e| e.title.as_deref() == Some("Main prompt"))
            .unwrap();
        assert_eq!(main_prompt.payload()["is_subagent"], false);
        assert_eq!(sub_prompt.payload()["is_subagent"], true);
        assert_eq!(read.payload()["is_subagent"], true);
    }

    #[test]
    fn subagent_flag_is_per_file_and_every_payload_has_it() {
        let tmp = tempfile::tempdir().unwrap();
        let sid = "sess-flag";
        let assistant_blocks = json!([
            {"type": "text", "text": "Every payload carries the flag."},
            {"type": "tool_use", "id": "call_flag", "name": "Bash", "input": {"command": "ls"}},
            {"type": "tool_use", "id": "call_flag_read", "name": "Read", "input": {"file_path": "/repo/x.rs"}}
        ]);
        write_jsonl(
            tmp.path(),
            "proj/sess-flag.jsonl",
            &[
                user_line("2026-01-15T10:00:00Z", "u-main", sid, "Main prompt"),
                assistant_line("2026-01-15T10:00:01Z", "a-main", sid, assistant_blocks.clone()),
            ],
        );
        write_jsonl(
            tmp.path(),
            "proj/sess-flag/subagents/agent-a.jsonl",
            &[
                user_line("2026-01-15T10:01:00Z", "u-sub", sid, "Sub prompt"),
                assistant_line("2026-01-15T10:01:01Z", "a-sub", sid, assistant_blocks),
            ],
        );

        let out = collect(&cfg_for(tmp.path()), &window()).unwrap();
        assert!(out.warnings.is_empty());
        assert_eq!(out.events.len(), 8);
        for ev in &out.events {
            let p = ev.payload();
            let is_sub_file = p["file"]
                .as_str()
                .unwrap()
                .contains("/subagents/");
            assert_eq!(
                p["is_subagent"].as_bool(),
                Some(is_sub_file),
                "unexpected is_subagent for {}",
                ev.id
            );
        }
    }

    #[test]
    fn subagents_filename_does_not_mark_transcript_as_subagent() {
        let tmp = tempfile::tempdir().unwrap();
        write_jsonl(
            tmp.path(),
            "proj/subagents.jsonl",
            &[user_line("2026-01-15T10:00:00Z", "u-f", "sess-f", "File named subagents")],
        );
        let out = collect(&cfg_for(tmp.path()), &window()).unwrap();
        assert_eq!(out.events.len(), 1);
        assert_eq!(out.events[0].payload()["is_subagent"], false);
    }

    #[test]
    fn event_ids_are_deterministic() {
        let tmp = tempfile::tempdir().unwrap();
        let sid = "sess-det";
        write_jsonl(
            tmp.path(),
            "proj/sess-det.jsonl",
            &[
                user_line("2026-01-15T10:00:00Z", "uuid-det-1", sid, "Prompt"),
                assistant_line(
                    "2026-01-15T10:00:01Z",
                    "uuid-det-2",
                    sid,
                    json!([
                        {"type": "thinking", "thinking": "x"},
                        {"type": "tool_use", "id": "call_1", "name": "Read", "input": {"file_path": "/repo/x.rs"}},
                        {"type": "text", "text": "Done"}
                    ]),
                ),
            ],
        );

        let cfg = cfg_for(tmp.path());
        let first = collect(&cfg, &window()).unwrap();
        let second = collect(&cfg, &window()).unwrap();
        let ids1: Vec<_> = first.events.iter().map(|e| e.id.clone()).collect();
        let ids2: Vec<_> = second.events.iter().map(|e| e.id.clone()).collect();
        assert_eq!(ids1, ids2);

        let expected_prompt = format!("evt_{}", &sha256_hex(&format!("claude_code|{sid}|uuid-det-1|0"))[..16]);
        let expected_read = format!("evt_{}", &sha256_hex(&format!("claude_code|{sid}|uuid-det-2|1"))[..16]);
        let expected_text = format!("evt_{}", &sha256_hex(&format!("claude_code|{sid}|uuid-det-2|2"))[..16]);
        assert_eq!(ids1, vec![expected_prompt, expected_read, expected_text]);
        for id in &ids1 {
            assert!(id.starts_with("evt_"));
            assert_eq!(id.len(), 4 + 16);
        }
    }

    #[test]
    fn block_index_counts_all_blocks() {
        let tmp = tempfile::tempdir().unwrap();
        let sid = "sess-idx";
        write_jsonl(
            tmp.path(),
            "proj/idx.jsonl",
            &[assistant_line(
                "2026-01-15T10:00:00Z",
                "uuid-idx",
                sid,
                json!([
                    {"type": "thinking", "thinking": "skip me"},
                    {"type": "tool_use", "id": "call_idx", "name": "Bash", "input": {"command": "ls"}}
                ]),
            )],
        );
        let out = collect(&cfg_for(tmp.path()), &window()).unwrap();
        assert_eq!(out.events.len(), 1);
        let expected = format!("evt_{}", &sha256_hex(&format!("claude_code|{sid}|uuid-idx|1"))[..16]);
        assert_eq!(out.events[0].id, expected);
    }

    #[test]
    fn redacts_secrets_everywhere() {
        let tmp = tempfile::tempdir().unwrap();
        let sid = "sess-secret";
        let secret = "sk-test1234567890abcdefghijklmnop";
        let lines = vec![
            user_line(
                "2026-01-15T10:00:00Z",
                "u-sec-1",
                sid,
                &format!("Use key {secret} to call the API"),
            ),
            assistant_line(
                "2026-01-15T10:00:01Z",
                "a-sec-2",
                sid,
                json!([
                    {"type": "tool_use", "id": "call_bash", "name": "Bash",
                     "input": {"command": format!("curl -H 'Authorization: Bearer {secret}' https://example.com")}},
                    {"type": "tool_use", "id": "call_grep", "name": "Grep",
                     "input": {"pattern": secret}}
                ]),
            ),
            user_blocks(
                "2026-01-15T10:00:02Z",
                "u-sec-3",
                sid,
                json!([{
                    "type": "tool_result",
                    "tool_use_id": "call_bash",
                    "is_error": true,
                    "content": format!("auth failed with token {secret}")
                }]),
            ),
        ];
        write_jsonl(tmp.path(), "proj/sec.jsonl", &lines);

        let out = collect(&cfg_for(tmp.path()), &window()).unwrap();
        assert_eq!(out.events.len(), 4);
        for ev in &out.events {
            let title = ev.title.clone().unwrap_or_default();
            assert!(!title.contains(secret), "secret leaked in title: {title}");
            assert!(!ev.payload_json.contains(secret), "secret leaked in payload: {}", ev.payload_json);
        }
        assert_eq!(
            out.events[0].title.as_deref(),
            Some("Use key [REDACTED] to call the API")
        );
        assert!(out.events[0].payload()["text"]
            .as_str()
            .unwrap()
            .contains("[REDACTED]"));
    }

    #[test]
    fn missing_root_returns_error() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("does-not-exist");
        let err = collect(&cfg_for(&missing), &window()).unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("not found"), "unexpected error: {msg}");
        assert!(msg.contains("does-not-exist"));

        // A regular file where a directory is expected is also an error.
        let file = tmp.path().join("a-file");
        fs::write(&file, "nope").unwrap();
        assert!(collect(&cfg_for(&file), &window()).is_err());
    }

    #[test]
    fn fallback_session_id_and_uuid_are_deterministic() {
        let tmp = tempfile::tempdir().unwrap();
        let lines = vec![
            json!({
                "type": "user",
                "timestamp": "2026-01-15T10:00:00Z",
                "message": {"role": "user", "content": "No session or uuid"}
            })
            .to_string(),
            json!({
                "type": "user",
                "timestamp": "2026-01-15T10:00:05Z",
                "message": {"role": "user", "content": "Second line, still none"}
            })
            .to_string(),
        ];
        write_jsonl(tmp.path(), "proj/fallback-stem.jsonl", &lines);

        let cfg = cfg_for(tmp.path());
        let first = collect(&cfg, &window()).unwrap();
        let second = collect(&cfg, &window()).unwrap();
        assert_eq!(first.events.len(), 2);
        assert_eq!(
            first.events.iter().map(|e| &e.id).collect::<Vec<_>>(),
            second.events.iter().map(|e| &e.id).collect::<Vec<_>>()
        );
        assert_ne!(first.events[0].id, first.events[1].id);
        assert_eq!(first.events[0].payload()["session_id"], "fallback-stem");

        let expected0 = format!(
            "evt_{}",
            &sha256_hex("claude_code|fallback-stem|fallback-stem#L0|0")[..16]
        );
        let expected1 = format!(
            "evt_{}",
            &sha256_hex("claude_code|fallback-stem|fallback-stem#L1|0")[..16]
        );
        assert_eq!(first.events[0].id, expected0);
        assert_eq!(first.events[1].id, expected1);
    }

    #[test]
    fn events_are_sorted_and_cursor_is_latest() {
        let tmp = tempfile::tempdir().unwrap();
        let sid = "sess-sort";
        write_jsonl(
            tmp.path(),
            "proj/b.jsonl",
            &[user_line("2026-01-15T15:00:00Z", "u-late", sid, "late")],
        );
        write_jsonl(
            tmp.path(),
            "proj/a.jsonl",
            &[
                user_line("2026-01-15T09:00:00Z", "u-early", sid, "early"),
                user_line("2026-01-15T12:00:00Z", "u-mid", sid, "mid"),
            ],
        );

        let out = collect(&cfg_for(tmp.path()), &window()).unwrap();
        let started: Vec<_> = out.events.iter().map(|e| e.started_at.as_str()).collect();
        assert_eq!(
            started,
            vec![
                "2026-01-15T09:00:00Z",
                "2026-01-15T12:00:00Z",
                "2026-01-15T15:00:00Z"
            ]
        );
        assert_eq!(out.cursor.as_deref(), Some("2026-01-15T15:00:00Z"));
    }

    #[test]
    fn empty_root_yields_no_events() {
        let tmp = tempfile::tempdir().unwrap();
        let out = collect(&cfg_for(tmp.path()), &window()).unwrap();
        assert!(out.events.is_empty());
        assert!(out.warnings.is_empty());
        assert!(out.cursor.is_none());
    }

    #[test]
    fn long_titles_are_truncated() {
        let tmp = tempfile::tempdir().unwrap();
        let sid = "sess-long";
        let long_prompt = "p".repeat(400);
        let long_path = format!("/repo/{}", "d/".repeat(100));
        let long_cmd = "c".repeat(400);
        let long_text = "t".repeat(400);
        write_jsonl(
            tmp.path(),
            "proj/long.jsonl",
            &[
                user_line("2026-01-15T10:00:00Z", "u-long", sid, &long_prompt),
                assistant_line(
                    "2026-01-15T10:00:01Z",
                    "a-long",
                    sid,
                    json!([
                        {"type": "tool_use", "id": "c1", "name": "Read", "input": {"file_path": long_path}},
                        {"type": "tool_use", "id": "c2", "name": "Bash", "input": {"command": long_cmd}},
                        {"type": "text", "text": long_text}
                    ]),
                ),
            ],
        );

        let out = collect(&cfg_for(tmp.path()), &window()).unwrap();
        assert_eq!(out.events.len(), 4);
        let prompt = by_kind(&out.events, "prompt")[0];
        assert!(prompt.title.as_deref().unwrap().chars().count() <= 200);
        let read = by_kind(&out.events, "file_read")[0];
        assert!(read.title.as_deref().unwrap().chars().count() <= 120);
        let cmd = by_kind(&out.events, "command")[0];
        assert!(cmd.title.as_deref().unwrap().chars().count() <= 120);
        let text = by_kind(&out.events, "assistant_text")[0];
        assert!(text.title.as_deref().unwrap().chars().count() <= 280);
        assert!(text.payload()["text"].as_str().unwrap().chars().count() <= 280);
    }

    #[test]
    fn non_jsonl_files_and_nested_dirs_are_handled() {
        let tmp = tempfile::tempdir().unwrap();
        let sid = "sess-files";
        fs::create_dir_all(tmp.path().join("proj")).unwrap();
        fs::write(tmp.path().join("proj/notes.txt"), "not a transcript\n").unwrap();
        fs::write(tmp.path().join("proj/readme.json"), "{}").unwrap();
        write_jsonl(
            tmp.path(),
            "proj/deep/nested/sess-files.jsonl",
            &[user_line("2026-01-15T10:00:00Z", "u-files", sid, "Nested prompt")],
        );

        let out = collect(&cfg_for(tmp.path()), &window()).unwrap();
        assert_eq!(out.events.len(), 1);
        assert_eq!(out.events[0].title.as_deref(), Some("Nested prompt"));
    }

    #[test]
    fn prompt_payload_does_not_truncate_but_title_does_single_line() {
        let tmp = tempfile::tempdir().unwrap();
        let prompt = "Line one\n\nLine   two\twith tabs";
        write_jsonl(
            tmp.path(),
            "proj/ws.jsonl",
            &[user_line("2026-01-15T10:00:00Z", "u-ws", "sess-ws", prompt)],
        );
        let out = collect(&cfg_for(tmp.path()), &window()).unwrap();
        assert_eq!(out.events.len(), 1);
        assert_eq!(out.events[0].title.as_deref(), Some("Line one Line two with tabs"));
        assert_eq!(out.events[0].payload()["text"], prompt);
    }
}
