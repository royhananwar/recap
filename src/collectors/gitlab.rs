//! GitLab activity collector via the `glab` CLI.
//!
//! Calls `glab api` for the events feed, resolves project paths once per
//! project id, and normalizes GitLab events into `gitlab_*` events.

use super::{CollectOutcome, CollectRequest};
use crate::config::Config;
use crate::models::Event;
use crate::trace::{trace, trace_timed};
use crate::util::{
    clean_title, format_rfc3339, now_rfc3339, one_line, parse_rfc3339, redact_secrets, sha256_hex,
};
use anyhow::{anyhow, Result};
use chrono::{DateTime, Duration, Utc};
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Instant;

const PER_PAGE: usize = 100;
const MAX_PAGES: usize = 5;
const TITLE_MAX: usize = 160;
const STDERR_MAX: usize = 300;
/// Cap project lookups so we do not hammer `glab`/the network.
const MAX_PROJECT_LOOKUP_WORKERS: usize = 4;

pub fn collect(cfg: &Config, req: &CollectRequest) -> Result<CollectOutcome> {
    let items = fetch_events(cfg, req)?;
    let fetched_total = items.len();

    // Keep only events inside the exact half-open window `[start, end)`.
    let mut raw_events: Vec<RawEvent> = Vec::new();
    for item in items {
        let Some(event_id) = item.get("id").and_then(event_id_string) else {
            continue;
        };
        let Some(created_raw) = item.get("created_at").and_then(Value::as_str) else {
            continue;
        };
        let Some(created_at) = parse_rfc3339(created_raw) else {
            continue;
        };
        if created_at < req.start || created_at >= req.end {
            continue;
        }
        raw_events.push(RawEvent {
            event_id,
            created_at,
            value: item,
        });
    }

    trace(
        "glab",
        format!(
            "events: {} item(s) fetched, {} in window",
            fetched_total,
            raw_events.len()
        ),
    );

    // Resolve distinct project ids in deterministic (BTreeSet) order.
    let mut project_ids = BTreeSet::new();
    for raw in &raw_events {
        if let Some(pid) = project_id_of(&raw.value) {
            project_ids.insert(pid);
        }
    }
    let mut warnings = Vec::new();
    let projects = resolve_projects(cfg, &project_ids, &mut warnings);
    let distinct = project_ids.len();
    let resolved = projects.values().filter(|info| info.is_some()).count();
    let fallbacks = distinct.saturating_sub(resolved);
    trace(
        "glab",
        format!(
            "projects: {distinct} distinct id(s), {resolved} resolved, {fallbacks} fallback"
        ),
    );

    let mut events: Vec<Event> = raw_events
        .iter()
        .map(|raw| {
            let project = project_id_of(&raw.value)
                .and_then(|pid| projects.get(&pid).and_then(|info| info.as_ref()));
            normalize(raw, project)
        })
        .collect();
    events.sort_by(|a, b| {
        a.started_at
            .cmp(&b.started_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    let cursor = events.last().map(|e| e.started_at.clone());
    trace("glab", format!("collect: {} event(s)", events.len()));

    Ok(CollectOutcome {
        events,
        cursor,
        warnings,
    })
}

struct RawEvent {
    event_id: String,
    created_at: DateTime<Utc>,
    value: Value,
}

struct ProjectInfo {
    path: String,
    web_url: String,
}

fn run_glab(cfg: &Config, endpoint: &str) -> Result<Value> {
    let gitlab = &cfg.collectors.gitlab;
    let binary = gitlab.binary.as_str();
    let host = gitlab
        .host
        .as_deref()
        .map(str::trim)
        .filter(|h| !h.is_empty());
    let host_prefix = host.map(|h| format!("--hostname {h} ")).unwrap_or_default();
    trace("glab", format!("{binary} api {host_prefix}{endpoint}"));
    let started = Instant::now();
    let mut cmd = Command::new(binary);
    cmd.arg("api");
    if let Some(host) = host {
        cmd.arg("--hostname").arg(host);
    }
    cmd.arg(endpoint);
    cmd.env("GLAB_CHECK_UPDATE", "false")
        .env("NO_COLOR", "1")
        .env("GIT_TERMINAL_PROMPT", "0");

    let output = match cmd.output() {
        Ok(output) => output,
        Err(e) => {
            let msg = format!("failed to run '{}': {e}", binary);
            trace_timed(
                "glab",
                format!("{endpoint} failed: {msg}"),
                started.elapsed(),
            );
            return Err(anyhow!("gitlab: {msg}"));
        }
    };
    if !output.status.success() {
        let raw_stderr = String::from_utf8_lossy(&output.stderr);
        let mut stderr = clean_title(raw_stderr.as_ref(), STDERR_MAX);
        if stderr.is_empty() {
            stderr = format!("exit status {}", output.status);
        }
        trace_timed(
            "glab",
            format!("{endpoint} failed: {stderr}"),
            started.elapsed(),
        );
        return Err(anyhow!("gitlab: '{binary} api' failed: {stderr}"));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let trimmed = stdout.trim();
    let parsed = match serde_json::from_str(trimmed) {
        Ok(value) => value,
        Err(e) => {
            let msg = format!("failed to parse JSON from '{endpoint}': {e}");
            trace_timed(
                "glab",
                format!("{endpoint} failed: {msg}"),
                started.elapsed(),
            );
            return Err(anyhow!("gitlab: {msg}"));
        }
    };
    trace_timed(
        "glab",
        format!("{endpoint} → {} byte(s)", output.stdout.len()),
        started.elapsed(),
    );
    Ok(parsed)
}

fn fetch_events(cfg: &Config, req: &CollectRequest) -> Result<Vec<Value>> {
    let after = (req.start - Duration::days(1)).format("%Y-%m-%d").to_string();
    let before = (req.end + Duration::days(1)).format("%Y-%m-%d").to_string();
    let mut items = Vec::new();
    for page in 1..=MAX_PAGES {
        let endpoint =
            format!("events?after={after}&before={before}&per_page={PER_PAGE}&page={page}");
        let value = run_glab(cfg, &endpoint)?;
        let Some(arr) = value.as_array() else {
            return Err(anyhow!(
                "gitlab: events response for page {page} is not a JSON array"
            ));
        };
        let count = arr.len();
        items.extend(arr.iter().cloned());
        if count < PER_PAGE {
            break;
        }
    }
    Ok(items)
}

fn resolve_projects(
    cfg: &Config,
    ids: &BTreeSet<i64>,
    warnings: &mut Vec<String>,
) -> HashMap<i64, Option<ProjectInfo>> {
    let ids: Vec<i64> = ids.iter().copied().collect();
    let resolved: Mutex<HashMap<i64, Option<ProjectInfo>>> = Mutex::new(HashMap::new());
    if !ids.is_empty() {
        // `ids` is sorted (from a BTreeSet) and workers pull indices from a
        // shared counter, so each distinct id is looked up exactly once.
        let next = AtomicUsize::new(0);
        let workers = ids.len().min(MAX_PROJECT_LOOKUP_WORKERS);
        std::thread::scope(|scope| {
            for _ in 0..workers {
                scope.spawn(|| loop {
                    let idx = next.fetch_add(1, Ordering::Relaxed);
                    if idx >= ids.len() {
                        break;
                    }
                    let id = ids[idx];
                    let info = lookup_project(cfg, id);
                    resolved.lock().unwrap().insert(id, info);
                });
            }
        });
    }
    let mut resolved = resolved.into_inner().unwrap_or_else(|e| e.into_inner());
    // Build warnings in sorted id order regardless of lookup completion order.
    let mut cache = HashMap::new();
    for id in ids {
        let info = resolved.remove(&id).flatten();
        if info.is_none() {
            warnings.push(format!("gitlab: could not resolve project {id}"));
        }
        cache.insert(id, info);
    }
    cache
}

fn lookup_project(cfg: &Config, id: i64) -> Option<ProjectInfo> {
    let endpoint = format!("projects/{id}");
    let value = run_glab(cfg, &endpoint).ok()?;
    let path = value
        .get("path_with_namespace")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)?;
    let web_url = value
        .get("web_url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)?;
    Some(ProjectInfo { path, web_url })
}

fn event_id_string(v: &Value) -> Option<String> {
    match v {
        Value::Number(n) => n.as_u64().map(|u| u.to_string()),
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_string()),
        _ => None,
    }
}

fn json_i64(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::Number(n) => n.as_i64().or_else(|| n.as_u64().map(|u| u as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
}

fn project_id_of(value: &Value) -> Option<i64> {
    json_i64(value.get("project_id"))
}

fn action_slug(action_name: &str) -> String {
    action_name
        .split_whitespace()
        .collect::<Vec<_>>()
        .join("_")
}

fn insert_opt(map: &mut Map<String, Value>, key: &str, value: Option<String>) {
    if let Some(v) = value {
        map.insert(key.to_string(), Value::String(v));
    }
}

fn insert_project_keys(
    map: &mut Map<String, Value>,
    project_id: Option<i64>,
    project_path: &str,
    project_name: &str,
) {
    map.insert("project_id".to_string(), json!(project_id));
    map.insert(
        "project_path".to_string(),
        Value::String(project_path.to_string()),
    );
    map.insert(
        "project_name".to_string(),
        Value::String(project_name.to_string()),
    );
}

fn normalize(raw: &RawEvent, project: Option<&ProjectInfo>) -> Event {
    let value = &raw.value;
    let action_name = value
        .get("action_name")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let target_type = value
        .get("target_type")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim();
    let target_title_raw = value
        .get("target_title")
        .and_then(Value::as_str)
        .unwrap_or("");
    let target_title = redact_secrets(target_title_raw);
    let project_id = project_id_of(value);

    let (project_path, project_web) = match project {
        Some(info) => (
            redact_secrets(info.path.trim()),
            Some(redact_secrets(info.web_url.trim().trim_end_matches('/'))).filter(|u| !u.is_empty()),
        ),
        None => (redact_secrets(target_title_raw.trim()), None),
    };
    let project_name = target_title.clone();
    let action = action_slug(action_name);

    let (kind, raw_title, payload): (&str, String, Map<String, Value>) =
        if matches!(action_name, "pushed to" | "pushed new") && target_type == "Project" {
            let push = value.get("push_data").cloned().unwrap_or(Value::Null);
            let ref_name = push
                .get("ref")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("HEAD");
            let ref_name = redact_secrets(ref_name);
            let commit_count = json_i64(push.get("commit_count")).unwrap_or(0);
            let commit_title = redact_secrets(
                push.get("commit_title")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim(),
            );
            let commit_to = redact_secrets(
                push.get("commit_to")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim(),
            );
            let action = if action_name == "pushed new" {
                "pushed_new"
            } else {
                "pushed_to"
            };
            let url = match (&project_web, commit_to.is_empty()) {
                (Some(web), false) => Some(format!("{web}/-/commit/{commit_to}")),
                (Some(web), true) => Some(web.clone()),
                (None, _) => None,
            };
            let mut p = Map::new();
            p.insert("action".to_string(), json!(action));
            insert_project_keys(&mut p, project_id, &project_path, &project_name);
            p.insert("ref".to_string(), Value::String(ref_name.clone()));
            p.insert("commit_count".to_string(), json!(commit_count));
            p.insert("commit_title".to_string(), Value::String(commit_title.clone()));
            p.insert("commit_to".to_string(), Value::String(commit_to));
            insert_opt(&mut p, "url", url);
            let push_title = if commit_title.trim().is_empty() {
                format!("pushed to {project_path}:{ref_name}")
            } else {
                format!("pushed to {project_path}:{ref_name} — {}", one_line(&commit_title))
            };
            ("gitlab_push", push_title, p)
        } else if target_type == "MergeRequest" {
            let iid = json_i64(value.get("target_iid"))
                .or_else(|| json_i64(value.get("target_id")))
                .unwrap_or(0);
            let raw_title = if target_title_raw.trim().is_empty() {
                format!("{action_name} MR !{iid}")
            } else {
                format!("{action_name} MR !{iid}: {target_title_raw}")
            };
            let url = project_web
                .as_ref()
                .map(|web| format!("{web}/-/merge_requests/{iid}"));
            let mut p = Map::new();
            p.insert("action".to_string(), Value::String(action));
            p.insert("iid".to_string(), json!(iid));
            insert_project_keys(&mut p, project_id, &project_path, &project_name);
            insert_opt(&mut p, "url", url);
            ("gitlab_mr", raw_title, p)
        } else if target_type == "Issue" {
            let iid = json_i64(value.get("target_iid"))
                .or_else(|| json_i64(value.get("target_id")))
                .unwrap_or(0);
            let raw_title = if target_title_raw.trim().is_empty() {
                format!("{action_name} issue #{iid}")
            } else {
                format!("{action_name} issue #{iid}: {target_title_raw}")
            };
            let url = project_web
                .as_ref()
                .map(|web| format!("{web}/-/issues/{iid}"));
            let mut p = Map::new();
            p.insert("action".to_string(), Value::String(action));
            p.insert("iid".to_string(), json!(iid));
            insert_project_keys(&mut p, project_id, &project_path, &project_name);
            insert_opt(&mut p, "url", url);
            ("gitlab_issue", raw_title, p)
        } else if target_type.contains("Note") || action_name.starts_with("commented") {
            let raw_title = if target_title_raw.trim().is_empty() {
                format!("commented on {target_type}")
            } else {
                format!("commented on {target_type}: {target_title_raw}")
            };
            let mut p = Map::new();
            p.insert("action".to_string(), Value::String(action));
            p.insert(
                "noteable_type".to_string(),
                Value::String(target_type.to_string()),
            );
            insert_project_keys(&mut p, project_id, &project_path, &project_name);
            insert_opt(&mut p, "url", project_web.clone());
            ("gitlab_comment", raw_title, p)
        } else {
            let raw_title = format!("{action_name} {target_type}: {target_title_raw}");
            let mut p = Map::new();
            p.insert("action".to_string(), Value::String(action));
            p.insert(
                "target_type".to_string(),
                Value::String(target_type.to_string()),
            );
            p.insert(
                "target_id".to_string(),
                value.get("target_id").cloned().unwrap_or(Value::Null),
            );
            p.insert("target_title".to_string(), Value::String(target_title));
            insert_project_keys(&mut p, project_id, &project_path, &project_name);
            ("gitlab_other", raw_title, p)
        };

    let id_source = format!("gitlab|{}", raw.event_id);
    let id = format!("evt_{}", &sha256_hex(&id_source)[..16]);

    Event {
        id,
        source: "gitlab".to_string(),
        kind: kind.to_string(),
        started_at: format_rfc3339(raw.created_at),
        ended_at: None,
        project_id: None,
        title: Some(clean_title(&raw_title, TITLE_MAX)),
        payload_json: Value::Object(payload).to_string(),
        confidence: 0.0,
        created_at: now_rfc3339(),
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use serde_json::json;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};

    struct Shim {
        _dir: tempfile::TempDir,
        bin: PathBuf,
        log: PathBuf,
        fixtures: PathBuf,
    }

    fn sh_quote(s: &str) -> String {
        format!("'{}'", s.replace('\'', "'\\''"))
    }

    fn write_script(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
        let fixtures = dir.join("fixtures");
        fs::create_dir_all(&fixtures).unwrap();
        let log = dir.join("calls.log");
        let bin = dir.join("glab.sh");
        let script = format!(
            r#"#!/bin/sh
endpoint=""
for arg in "$@"; do
  endpoint="$arg"
done
printf '%s\n' "$*" >> {log}
case "$endpoint" in
  events*)
    case "$endpoint" in
      *page=1)
        if [ -f {fix}/events_p1.json ]; then cat {fix}/events_p1.json; else echo "api error: 401 Unauthorized" >&2; exit 1; fi
        ;;
      *page=2)
        if [ -f {fix}/events_p2.json ]; then cat {fix}/events_p2.json; else printf '[]\n'; fi
        ;;
      *)
        if [ -f {fix}/events_p3.json ]; then cat {fix}/events_p3.json; else printf '[]\n'; fi
        ;;
    esac
    ;;
  projects/*)
    if [ -f {fix}/slow_projects ]; then
      touch {fix}/active_$$
      sleep 0.3
      ls {fix}/active_* 2>/dev/null | wc -l | tr -d ' ' >> {fix}/overlap.log
      rm -f {fix}/active_$$
    fi
    pid="${{endpoint#projects/}}"
    pid="${{pid%%\?*}}"
    if [ -f {fix}/project_"$pid".json ]; then
      cat {fix}/project_"$pid".json
    else
      echo "404 Project Not Found" >&2
      exit 1
    fi
    ;;
  *)
    echo "unexpected endpoint: $endpoint" >&2
    exit 1
    ;;
esac
"#,
            log = sh_quote(&log.to_string_lossy()),
            fix = sh_quote(&fixtures.to_string_lossy()),
        );
        fs::write(&bin, script).unwrap();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
        (bin, log, fixtures)
    }

    fn new_shim() -> Shim {
        let dir = tempfile::tempdir().unwrap();
        let (bin, log, fixtures) = write_script(dir.path());
        Shim {
            _dir: dir,
            bin,
            log,
            fixtures,
        }
    }

    impl Shim {
        fn write_fixture(&self, name: &str, value: &Value) {
            fs::write(self.fixtures.join(name), value.to_string()).unwrap();
        }

        fn write_raw_fixture(&self, name: &str, content: &str) {
            fs::write(self.fixtures.join(name), content).unwrap();
        }

        fn calls(&self) -> Vec<String> {
            fs::read_to_string(&self.log)
                .unwrap_or_default()
                .lines()
                .map(str::to_string)
                .collect()
        }
    }

    fn cfg_with(bin: &Path) -> Config {
        let mut cfg = Config::default();
        cfg.collectors.gitlab.binary = bin.to_string_lossy().into_owned();
        cfg
    }

    fn day_req() -> CollectRequest {
        let start = Utc.with_ymd_and_hms(2026, 12, 25, 0, 0, 0).unwrap();
        let end = Utc.with_ymd_and_hms(2026, 12, 26, 0, 0, 0).unwrap();
        CollectRequest { start, end }
    }

    fn project_fixture(path: &str, web: &str) -> Value {
        json!({ "path_with_namespace": path, "web_url": web })
    }

    fn by_kind<'a>(events: &'a [Event], kind: &str) -> Vec<&'a Event> {
        events.iter().filter(|e| e.kind == kind).collect()
    }

    #[test]
    fn maps_every_event_kind_and_filters_window() {
        let shim = new_shim();
        shim.write_fixture(
            "project_42.json",
            &project_fixture(
                "royhananwar/recap",
                "https://gitlab.com/royhananwar/recap",
            ),
        );
        shim.write_fixture(
            "events_p1.json",
            &json!([
                {
                    "id": 9001,
                    "action_name": "pushed to",
                    "target_type": "Project",
                    "target_title": "recap",
                    "project_id": 42,
                    "created_at": "2026-12-25T09:00:00.000Z",
                    "push_data": {
                        "commit_count": 2,
                        "ref": "main",
                        "commit_title": "feat: gitlab collector",
                        "commit_to": "abc123def",
                        "ref_type": "branch",
                        "action": "pushed"
                    }
                },
                {
                    "id": 9002,
                    "action_name": "pushed new",
                    "target_type": "Project",
                    "target_title": "recap",
                    "project_id": 42,
                    "created_at": "2026-12-25T09:05:00.000Z",
                    "push_data": {
                        "commit_count": 1,
                        "commit_title": "initial",
                        "commit_to": "def456",
                        "ref_type": "branch",
                        "action": "created"
                    }
                },
                {
                    "id": 9003,
                    "action_name": "opened",
                    "target_type": "MergeRequest",
                    "target_id": 700,
                    "target_iid": 7,
                    "target_title": "Add gitlab collector",
                    "project_id": 42,
                    "created_at": "2026-12-25T09:10:00.000Z"
                },
                {
                    "id": 9004,
                    "action_name": "accepted",
                    "target_type": "MergeRequest",
                    "target_id": 700,
                    "target_iid": 7,
                    "target_title": "Add gitlab collector",
                    "project_id": 42,
                    "created_at": "2026-12-25T09:15:00.000Z"
                },
                {
                    "id": 9005,
                    "action_name": "closed",
                    "target_type": "MergeRequest",
                    "target_id": 701,
                    "target_iid": 8,
                    "target_title": "   ",
                    "project_id": 42,
                    "created_at": "2026-12-25T09:20:00.000Z"
                },
                {
                    "id": 9006,
                    "action_name": "opened",
                    "target_type": "Issue",
                    "target_id": 800,
                    "target_iid": 12,
                    "target_title": "Bug in report",
                    "project_id": 42,
                    "created_at": "2026-12-25T09:30:00.000Z"
                },
                {
                    "id": 9007,
                    "action_name": "commented on",
                    "target_type": "Note",
                    "target_id": 900,
                    "target_iid": 3,
                    "target_title": "Looks good to me",
                    "project_id": 42,
                    "created_at": "2026-12-25T09:40:00.000Z"
                },
                {
                    "id": 9008,
                    "action_name": "commented",
                    "target_type": "DiffNote",
                    "target_title": "nit: rename",
                    "project_id": 42,
                    "created_at": "2026-12-25T09:45:00.000Z"
                },
                {
                    "id": 9009,
                    "action_name": "created",
                    "target_type": "Project",
                    "target_id": 42,
                    "target_title": "recap",
                    "project_id": 42,
                    "created_at": "2026-12-25T09:50:00.000Z"
                },
                {
                    "id": 9013,
                    "action_name": "created",
                    "target_type": "Project",
                    "target_id": 42,
                    "target_title": "recap",
                    "project_id": 42,
                    "created_at": "2026-12-25T00:00:00.000Z"
                },
                {
                    "id": 9010,
                    "action_name": "pushed to",
                    "target_type": "Project",
                    "target_title": "recap",
                    "project_id": 42,
                    "created_at": "2026-12-24T23:59:59.000Z",
                    "push_data": { "commit_count": 1, "ref": "main", "commit_to": "aaa" }
                },
                {
                    "id": 9011,
                    "action_name": "opened",
                    "target_type": "Issue",
                    "target_iid": 13,
                    "target_title": "late",
                    "project_id": 42,
                    "created_at": "2026-12-26T00:00:00.000Z"
                },
                {
                    "action_name": "opened",
                    "target_type": "Issue",
                    "target_iid": 14,
                    "target_title": "no id",
                    "project_id": 42,
                    "created_at": "2026-12-25T10:00:00.000Z"
                },
                {
                    "id": 9012,
                    "action_name": "opened",
                    "target_type": "Issue",
                    "target_iid": 15,
                    "target_title": "no time",
                    "project_id": 42
                }
            ]),
        );

        let cfg = cfg_with(&shim.bin);
        let req = day_req();
        let outcome = collect(&cfg, &req).unwrap();
        let events = &outcome.events;

        assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
        assert_eq!(events.len(), 10);
        let times: Vec<&str> = events.iter().map(|e| e.started_at.as_str()).collect();
        let mut sorted = times.clone();
        sorted.sort();
        assert_eq!(times, sorted);
        assert_eq!(
            outcome.cursor.as_deref(),
            Some("2026-12-25T09:50:00Z")
        );
        assert_eq!(events[0].started_at, "2026-12-25T00:00:00Z");

        // Common event fields + deterministic ids.
        for e in events {
            assert_eq!(e.source, "gitlab");
            assert_eq!(e.ended_at, None);
            assert_eq!(e.project_id, None);
            assert_eq!(e.confidence, 0.0);
            assert!(e.id.starts_with("evt_"));
            assert_eq!(e.id.len(), 20);
            assert!(!e.created_at.is_empty());
        }
        let mut ids: Vec<&str> = events.iter().map(|e| e.id.as_str()).collect();
        ids.sort();
        ids.dedup();
        assert_eq!(ids.len(), 10);

        // Window filter: excluded events never appear.
        assert!(!events.iter().any(|e| {
            let t = e.title.as_deref().unwrap_or("");
            t.contains("late") || t.contains("no id") || t.contains("no time")
        }));

        // Push events.
        let pushes = by_kind(events, "gitlab_push");
        assert_eq!(pushes.len(), 2);
        let pushed_to = pushes
            .iter()
            .find(|e| e.payload_str("action").as_deref() == Some("pushed_to"))
            .unwrap();
        assert_eq!(
            pushed_to.title.as_deref(),
            Some("pushed to royhananwar/recap:main — feat: gitlab collector")
        );
        let p = pushed_to.payload();
        assert_eq!(p["project_id"], 42);
        assert_eq!(p["project_path"], "royhananwar/recap");
        assert_eq!(p["project_name"], "recap");
        assert_eq!(p["ref"], "main");
        assert_eq!(p["commit_count"], 2);
        assert_eq!(p["commit_title"], "feat: gitlab collector");
        assert_eq!(p["commit_to"], "abc123def");
        assert_eq!(
            p["url"],
            "https://gitlab.com/royhananwar/recap/-/commit/abc123def"
        );
        assert_eq!(pushed_to.started_at, "2026-12-25T09:00:00Z");

        let pushed_new = pushes
            .iter()
            .find(|e| e.payload_str("action").as_deref() == Some("pushed_new"))
            .unwrap();
        assert_eq!(
            pushed_new.title.as_deref(),
            Some("pushed to royhananwar/recap:HEAD — initial")
        );
        let p = pushed_new.payload();
        assert_eq!(p["ref"], "HEAD");
        assert_eq!(p["commit_count"], 1);
        assert_eq!(
            p["url"],
            "https://gitlab.com/royhananwar/recap/-/commit/def456"
        );

        // Merge request events.
        let mrs = by_kind(events, "gitlab_mr");
        assert_eq!(mrs.len(), 3);
        let opened = mrs
            .iter()
            .find(|e| e.payload_str("action").as_deref() == Some("opened"))
            .unwrap();
        assert_eq!(
            opened.title.as_deref(),
            Some("opened MR !7: Add gitlab collector")
        );
        assert_eq!(opened.payload()["iid"], 7);
        assert_eq!(opened.payload()["project_path"], "royhananwar/recap");
        assert_eq!(
            opened.payload()["url"],
            "https://gitlab.com/royhananwar/recap/-/merge_requests/7"
        );
        assert!(mrs
            .iter()
            .any(|e| e.payload_str("action").as_deref() == Some("accepted")));
        let closed = mrs
            .iter()
            .find(|e| e.payload_str("action").as_deref() == Some("closed"))
            .unwrap();
        assert_eq!(closed.title.as_deref(), Some("closed MR !8"));
        assert_eq!(closed.payload()["iid"], 8);

        // Issue event.
        let issues = by_kind(events, "gitlab_issue");
        assert_eq!(issues.len(), 1);
        let issue = issues[0];
        assert_eq!(
            issue.title.as_deref(),
            Some("opened issue #12: Bug in report")
        );
        assert_eq!(issue.payload()["iid"], 12);
        assert_eq!(issue.payload()["action"], "opened");
        assert_eq!(
            issue.payload()["url"],
            "https://gitlab.com/royhananwar/recap/-/issues/12"
        );

        // Comment events.
        let comments = by_kind(events, "gitlab_comment");
        assert_eq!(comments.len(), 2);
        let note = comments
            .iter()
            .find(|e| e.payload_str("noteable_type").as_deref() == Some("Note"))
            .unwrap();
        assert_eq!(
            note.title.as_deref(),
            Some("commented on Note: Looks good to me")
        );
        assert_eq!(note.payload()["action"], "commented_on");
        assert_eq!(note.payload()["project_path"], "royhananwar/recap");
        let diff_note = comments
            .iter()
            .find(|e| e.payload_str("noteable_type").as_deref() == Some("DiffNote"))
            .unwrap();
        assert_eq!(
            diff_note.title.as_deref(),
            Some("commented on DiffNote: nit: rename")
        );
        assert_eq!(diff_note.payload()["action"], "commented");

        // Other events.
        let others = by_kind(events, "gitlab_other");
        assert_eq!(others.len(), 2);
        for other in &others {
            assert_eq!(other.title.as_deref(), Some("created Project: recap"));
            let p = other.payload();
            assert_eq!(p["action"], "created");
            assert_eq!(p["target_type"], "Project");
            assert_eq!(p["target_id"], 42);
            assert_eq!(p["target_title"], "recap");
            assert_eq!(p["project_path"], "royhananwar/recap");
            assert_eq!(p["project_name"], "recap");
        }

        // Deterministic rerun.
        let again = collect(&cfg, &req).unwrap();
        let ids_a: Vec<&str> = events.iter().map(|e| e.id.as_str()).collect();
        let ids_b: Vec<&str> = again.events.iter().map(|e| e.id.as_str()).collect();
        assert_eq!(ids_a, ids_b);
    }

    #[test]
    fn paginates_until_short_page_and_uses_widened_dates() {
        let shim = new_shim();
        let mut page1 = Vec::new();
        for i in 0..100u64 {
            page1.push(json!({
                "id": 1000 + i,
                "action_name": "created",
                "target_type": "Project",
                "target_title": format!("p{i}"),
                "created_at": format!("2026-12-25T10:{:02}:{:02}.000Z", i / 60 % 60, i % 60)
            }));
        }
        let page2: Vec<Value> = (0..3u64)
            .map(|i| {
                json!({
                    "id": 2000 + i,
                    "action_name": "created",
                    "target_type": "Project",
                    "target_title": format!("q{i}"),
                    "created_at": "2026-12-25T11:00:00.000Z"
                })
            })
            .collect();
        shim.write_fixture("events_p1.json", &Value::Array(page1));
        shim.write_fixture("events_p2.json", &Value::Array(page2));
        // Page 3 would return 500 items, so any request for it would show up
        // in the log; the collector must stop after page 2.
        let page3: Vec<Value> = (0..500u64)
            .map(|i| {
                json!({
                    "id": 3000 + i,
                    "action_name": "created",
                    "target_type": "Project",
                    "target_title": "p3",
                    "created_at": "2026-12-25T12:00:00.000Z"
                })
            })
            .collect();
        shim.write_fixture("events_p3.json", &Value::Array(page3));

        let outcome = collect(&cfg_with(&shim.bin), &day_req()).unwrap();
        assert_eq!(outcome.events.len(), 103);

        let calls = shim.calls();
        let event_calls: Vec<&String> = calls
            .iter()
            .filter(|c| c.contains("events?"))
            .collect();
        assert_eq!(event_calls.len(), 2, "calls: {:?}", calls);
        assert!(event_calls[0].contains("page=1"));
        assert!(event_calls[1].contains("page=2"));
        assert!(event_calls
            .iter()
            .all(|c| c.contains("after=2026-12-24&before=2026-12-27&per_page=100")));
        assert!(!calls.iter().any(|c| c.contains("page=3")));
        // No project ids in these fixtures → no project resolution calls.
        assert!(!calls.iter().any(|c| c.contains("projects/")));
    }

    #[test]
    fn resolves_each_project_once_and_uses_project_urls() {
        let shim = new_shim();
        shim.write_fixture(
            "project_42.json",
            &project_fixture("group/app", "https://gitlab.example.com/group/app"),
        );
        shim.write_fixture(
            "project_43.json",
            &project_fixture("group/other", "https://gitlab.example.com/group/other/"),
        );
        shim.write_fixture(
            "events_p1.json",
            &json!([
                {
                    "id": 1, "action_name": "opened", "target_type": "MergeRequest",
                    "target_iid": 1, "target_title": "First", "project_id": 42,
                    "created_at": "2026-12-25T09:00:00.000Z"
                },
                {
                    "id": 2, "action_name": "accepted", "target_type": "MergeRequest",
                    "target_iid": 1, "target_title": "First", "project_id": 42,
                    "created_at": "2026-12-25T09:05:00.000Z"
                },
                {
                    "id": 3, "action_name": "pushed to", "target_type": "Project",
                    "target_title": "app", "project_id": 42,
                    "created_at": "2026-12-25T09:10:00.000Z",
                    "push_data": { "commit_count": 1, "ref": "main", "commit_to": "c0ffee" }
                },
                {
                    "id": 4, "action_name": "opened", "target_type": "Issue",
                    "target_iid": 3, "target_title": "Second project issue", "project_id": 43,
                    "created_at": "2026-12-25T09:15:00.000Z"
                }
            ]),
        );

        let outcome = collect(&cfg_with(&shim.bin), &day_req()).unwrap();
        assert!(outcome.warnings.is_empty());
        assert_eq!(outcome.events.len(), 4);

        let calls = shim.calls();
        assert_eq!(calls.iter().filter(|c| c.contains("projects/42")).count(), 1);
        assert_eq!(calls.iter().filter(|c| c.contains("projects/43")).count(), 1);

        let mr = outcome
            .events
            .iter()
            .find(|e| e.kind == "gitlab_mr" && e.payload_str("action").as_deref() == Some("opened"))
            .unwrap();
        assert_eq!(
            mr.payload()["url"],
            "https://gitlab.example.com/group/app/-/merge_requests/1"
        );
        assert_eq!(mr.payload()["project_path"], "group/app");
        let push = outcome
            .events
            .iter()
            .find(|e| e.kind == "gitlab_push")
            .unwrap();
        assert_eq!(
            push.payload()["url"],
            "https://gitlab.example.com/group/app/-/commit/c0ffee"
        );
        let issue = outcome
            .events
            .iter()
            .find(|e| e.kind == "gitlab_issue")
            .unwrap();
        assert_eq!(
            issue.payload()["url"],
            "https://gitlab.example.com/group/other/-/issues/3"
        );
        assert_eq!(issue.payload()["project_path"], "group/other");
    }

    #[test]
    fn project_resolution_failure_warns_once_and_falls_back_to_target_title() {
        let shim = new_shim();
        // No project_99.json fixture → shim exits 1 for projects/99.
        shim.write_fixture(
            "events_p1.json",
            &json!([
                {
                    "id": 11, "action_name": "opened", "target_type": "MergeRequest",
                    "target_iid": 4, "target_title": "Fallback MR", "project_id": 99,
                    "created_at": "2026-12-25T09:00:00.000Z"
                },
                {
                    "id": 12, "action_name": "closed", "target_type": "MergeRequest",
                    "target_iid": 4, "target_title": "Fallback MR", "project_id": 99,
                    "created_at": "2026-12-25T09:10:00.000Z"
                }
            ]),
        );

        let outcome = collect(&cfg_with(&shim.bin), &day_req()).unwrap();
        assert_eq!(outcome.events.len(), 2);
        assert_eq!(
            outcome.warnings,
            vec!["gitlab: could not resolve project 99".to_string()]
        );
        let calls = shim.calls();
        assert_eq!(calls.iter().filter(|c| c.contains("projects/99")).count(), 1);

        for e in &outcome.events {
            let p = e.payload();
            assert_eq!(p["project_path"], "Fallback MR");
            assert_eq!(p["project_name"], "Fallback MR");
            assert!(p.get("url").map_or(true, |v| v.is_null()));
        }
        let opened = outcome
            .events
            .iter()
            .find(|e| e.payload_str("action").as_deref() == Some("opened"))
            .unwrap();
        assert_eq!(opened.title.as_deref(), Some("opened MR !4: Fallback MR"));
    }

    #[test]
    fn resolves_distinct_projects_concurrently_with_deterministic_results() {
        let shim = new_shim();
        let ids = [7i64, 42, 43, 44];
        let events: Vec<Value> = ids
            .iter()
            .map(|pid| {
                shim.write_fixture(
                    &format!("project_{pid}.json"),
                    &project_fixture(
                        &format!("group/p{pid}"),
                        &format!("https://gitlab.example.com/group/p{pid}"),
                    ),
                );
                json!({
                    "id": 100 + *pid as u64,
                    "action_name": "opened",
                    "target_type": "Issue",
                    "target_iid": pid,
                    "target_title": format!("Issue for {pid}"),
                    "project_id": pid,
                    "created_at": format!("2026-12-25T09:{:02}:00.000Z", pid)
                })
            })
            .collect();
        shim.write_fixture("events_p1.json", &Value::Array(events));
        shim.write_raw_fixture("slow_projects", "slow");

        let outcome = collect(&cfg_with(&shim.bin), &day_req()).unwrap();

        assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
        assert_eq!(outcome.events.len(), 4);
        for pid in ids {
            let ev = outcome
                .events
                .iter()
                .find(|e| e.payload()["project_id"].as_i64() == Some(pid))
                .unwrap_or_else(|| panic!("missing event for project {pid}"));
            assert_eq!(ev.payload()["project_path"], format!("group/p{pid}"));
            assert_eq!(
                ev.payload()["url"],
                format!("https://gitlab.example.com/group/p{pid}/-/issues/{pid}")
            );
        }
        let calls = shim.calls();
        for pid in ids {
            assert_eq!(
                calls
                    .iter()
                    .filter(|c| c.contains(&format!("projects/{pid}")))
                    .count(),
                1,
                "calls: {:?}",
                calls
            );
        }
        // Each lookup records how many project lookups were in flight after its
        // sleep. Sequential lookups would always see 1; with parallel workers
        // at least two overlap. This is timing-noise-proof under a loaded test
        // runner (a wall-clock upper bound flakes when the suite runs in
        // parallel).
        let overlap_log = shim.fixtures.join("overlap.log");
        let overlap_counts: Vec<usize> = fs::read_to_string(&overlap_log)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.trim().parse().ok())
            .collect();
        assert_eq!(overlap_counts.len(), ids.len(), "overlap log: {:?}", overlap_counts);
        assert!(
            overlap_counts.iter().copied().max().unwrap_or(0) >= 2,
            "project lookups did not overlap (all sequential?): {:?}",
            overlap_counts
        );
    }

    #[test]
    fn unresolved_projects_warn_in_sorted_id_order() {
        let shim = new_shim();
        shim.write_fixture(
            "events_p1.json",
            &json!([
                {
                    "id": 21, "action_name": "opened", "target_type": "Issue",
                    "target_iid": 1, "target_title": "Big id", "project_id": 99,
                    "created_at": "2026-12-25T09:00:00.000Z"
                },
                {
                    "id": 22, "action_name": "opened", "target_type": "Issue",
                    "target_iid": 2, "target_title": "Small id", "project_id": 7,
                    "created_at": "2026-12-25T09:10:00.000Z"
                }
            ]),
        );

        let outcome = collect(&cfg_with(&shim.bin), &day_req()).unwrap();
        assert_eq!(outcome.events.len(), 2);
        assert_eq!(
            outcome.warnings,
            vec![
                "gitlab: could not resolve project 7".to_string(),
                "gitlab: could not resolve project 99".to_string(),
            ]
        );
    }

    #[test]
    fn non_zero_exit_returns_error_with_stderr() {
        let shim = new_shim();
        // No events fixture → shim prints an auth error to stderr and exits 1.
        let cfg = cfg_with(&shim.bin);
        let err = collect(&cfg, &day_req()).unwrap_err().to_string();
        assert!(err.contains("401 Unauthorized"), "err: {err}");
        assert!(err.contains("api' failed:"), "err: {err}");
    }

    #[test]
    fn missing_binary_returns_error() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("no-such-glab");
        let cfg = cfg_with(&missing);
        let err = collect(&cfg, &day_req()).unwrap_err().to_string();
        assert!(err.contains("gitlab: failed to run"), "err: {err}");
        assert!(err.contains("no-such-glab"), "err: {err}");
    }

    #[test]
    fn host_flag_is_passed_before_endpoint_only_when_configured() {
        let shim = new_shim();
        shim.write_fixture("events_p1.json", &json!([]));

        let mut cfg = cfg_with(&shim.bin);
        cfg.collectors.gitlab.host = Some("gitlab.com".to_string());
        let outcome = collect(&cfg, &day_req()).unwrap();
        assert!(outcome.events.is_empty());
        assert!(outcome.cursor.is_none());
        let calls = shim.calls();
        assert_eq!(calls.len(), 1);
        let tokens: Vec<&str> = calls[0].split_whitespace().collect();
        let host_idx = tokens.iter().position(|t| *t == "--hostname").unwrap();
        let endpoint_idx = tokens
            .iter()
            .position(|t| t.starts_with("events?"))
            .unwrap();
        assert!(host_idx < endpoint_idx);
        assert_eq!(tokens[host_idx + 1], "gitlab.com");
        assert_eq!(tokens[0], "api");

        // Host None → no --hostname flag.
        let shim_none = new_shim();
        shim_none.write_fixture("events_p1.json", &json!([]));
        let cfg_none = cfg_with(&shim_none.bin);
        collect(&cfg_none, &day_req()).unwrap();
        let calls = shim_none.calls();
        assert_eq!(calls.len(), 1);
        assert!(!calls[0].contains("--hostname"), "calls: {:?}", calls);

        // Whitespace-only host is treated as unset.
        let shim_blank = new_shim();
        shim_blank.write_fixture("events_p1.json", &json!([]));
        let mut cfg_blank = cfg_with(&shim_blank.bin);
        cfg_blank.collectors.gitlab.host = Some("   ".to_string());
        collect(&cfg_blank, &day_req()).unwrap();
        assert!(!shim_blank.calls()[0].contains("--hostname"));
    }

    #[test]
    fn non_array_events_response_is_an_error() {
        let shim = new_shim();
        shim.write_fixture("events_p1.json", &json!({ "message": "401 Unauthorized" }));
        let err = collect(&cfg_with(&shim.bin), &day_req())
            .unwrap_err()
            .to_string();
        assert!(err.contains("not a JSON array"), "err: {err}");
    }

    #[test]
    fn invalid_json_is_an_error() {
        let shim = new_shim();
        shim.write_raw_fixture("events_p1.json", "not json at all");
        let err = collect(&cfg_with(&shim.bin), &day_req())
            .unwrap_err()
            .to_string();
        assert!(err.contains("failed to parse JSON"), "err: {err}");
    }
}
