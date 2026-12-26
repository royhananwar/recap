//! OpenCode Go / OpenAI-compatible LLM phrasing provider (M5).
//!
//! The deterministic summarizer always runs first; this provider only rephrases
//! its text through an OpenAI-compatible Chat Completions endpoint. Every
//! failure falls back to the deterministic text (with one warning per category
//! per run) so phrasing never blocks a command and never invents content.

use super::deterministic::{summarize_session_rule, truncate_words};
use super::{ReportInput, SessionInput, Summarizer};
use crate::commands::standup::{BlockerItem, DaySection, StandupReport};
use crate::config::{config_dir, set_dir_permissions, set_file_permissions, Config};
use crate::models::{DailyReport, Event, ReportBullet, SessionSummary};
use crate::report::weekly::{NextItem, RecurringBlocker, WeekReport};
use crate::util::{one_line, redact_secrets, sha256_hex, truncate_chars};
use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Default OpenAI-compatible base URL for OpenCode Go.
pub const OPENCODE_GO_DEFAULT_ENDPOINT: &str = "https://opencode.ai/inference/go/openai/v1";
/// Model Recap uses unless `[summarizer] model` says otherwise.
pub const OPENCODE_GO_DEFAULT_MODEL: &str = "deepseek-v4.1-flash";
/// macOS Keychain service name for the stored Go API key.
pub const OPENCODE_GO_KEYCHAIN_SERVICE: &str = "recap-opencode-go";
/// Environment variable checked first for the Go API key.
pub const OPENCODE_GO_DEFAULT_ENV: &str = "OPENCODE_API_KEY";

const USER_AGENT: &str = concat!("recap/", env!("CARGO_PKG_VERSION"));
const KEY_FILE_NAME: &str = "opencode-go.key";
const CHAT_TIMEOUT_SECS: u64 = 30;
const CONNECT_TIMEOUT_SECS: u64 = 5;

/// Base URL for Go calls: `RECAP_OPENCODE_GO_BASE` (tests/proxies) or the default Go endpoint.
pub fn opencode_go_base() -> String {
    std::env::var("RECAP_OPENCODE_GO_BASE")
        .ok()
        .map(|s| s.trim().trim_end_matches('/').to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| OPENCODE_GO_DEFAULT_ENDPOINT.to_string())
}

// ---------------------------------------------------------------------------
// Endpoint derivation
// ---------------------------------------------------------------------------

/// Root of the Go API: the base with a trailing `/openai/v1` stripped and no
/// trailing slash (`.../go/openai/v1` and `.../go` both give `.../go`).
#[allow(dead_code)] // used by commands::llm / doctor (Task C)
fn go_root(base: &str) -> String {
    let trimmed = base.trim().trim_end_matches('/');
    trimmed
        .strip_suffix("/openai/v1")
        .unwrap_or(trimmed)
        .trim_end_matches('/')
        .to_string()
}

fn chat_url(base: &str) -> String {
    format!("{}/chat/completions", base.trim().trim_end_matches('/'))
}

#[allow(dead_code)]
fn models_url(base: &str) -> String {
    format!("{}/v1/models", go_root(base))
}

#[allow(dead_code)]
fn usage_url(base: &str) -> String {
    format!("{}/v1/usage", go_root(base))
}

// ---------------------------------------------------------------------------
// Key handling (env → macOS Keychain → 0600 key file)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeySource {
    Env(String),
    Keychain,
    KeyFile,
}

impl KeySource {
    #[allow(dead_code)] // used by commands::llm / doctor (Task C)
    pub fn label(&self) -> String {
        match self {
            KeySource::Env(name) => format!("env {name}"),
            KeySource::Keychain => {
                format!("macOS Keychain (service {OPENCODE_GO_KEYCHAIN_SERVICE})")
            }
            KeySource::KeyFile => "key file ~/.config/recap/opencode-go.key".to_string(),
        }
    }
}

#[derive(Debug, Clone)]
#[allow(dead_code)] // used by commands::llm / doctor (Task C)
pub struct KeyInfo {
    pub key: String,
    pub source: KeySource,
}

fn keychain_disabled() -> bool {
    std::env::var("RECAP_KEYCHAIN_DISABLE")
        .map(|v| v.trim() == "1")
        .unwrap_or(false)
}

fn keychain_available() -> bool {
    cfg!(target_os = "macos") && !keychain_disabled()
}

fn keychain_account() -> String {
    std::env::var("USER")
        .ok()
        .map(|u| u.trim().to_string())
        .filter(|u| !u.is_empty())
        .unwrap_or_else(|| "recap".to_string())
}

fn keychain_find_key() -> Option<String> {
    let output = std::process::Command::new("security")
        .args([
            "find-generic-password",
            "-s",
            OPENCODE_GO_KEYCHAIN_SERVICE,
            "-a",
            &keychain_account(),
            "-w",
        ])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let key = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if key.is_empty() {
        None
    } else {
        Some(key)
    }
}

#[allow(dead_code)] // used via store_opencode_go_key by commands::llm (Task C)
fn keychain_store_key(key: &str) -> bool {
    std::process::Command::new("security")
        .args([
            "add-generic-password",
            "-U",
            "-s",
            OPENCODE_GO_KEYCHAIN_SERVICE,
            "-a",
            &keychain_account(),
            "-w",
            key,
        ])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

#[allow(dead_code)] // used via delete_opencode_go_key by commands::llm (Task C)
fn keychain_delete_key() -> bool {
    std::process::Command::new("security")
        .args([
            "delete-generic-password",
            "-s",
            OPENCODE_GO_KEYCHAIN_SERVICE,
            "-a",
            &keychain_account(),
        ])
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn key_file_path() -> std::path::PathBuf {
    config_dir().join(KEY_FILE_NAME)
}

/// Resolve the configured API key: env var first, then (for `opencode-go` only)
/// macOS Keychain, then the 0600 key file.
pub fn resolve_api_key(cfg: &Config) -> Option<KeyInfo> {
    let provider = cfg.summarizer.provider.trim().to_ascii_lowercase();
    let env_name = cfg
        .summarizer
        .api_key_env
        .as_deref()
        .map(str::trim)
        .filter(|n| !n.is_empty())
        .map(str::to_string)
        .or_else(|| {
            if provider == "opencode-go" {
                Some(OPENCODE_GO_DEFAULT_ENV.to_string())
            } else {
                None
            }
        });

    if let Some(name) = env_name {
        if let Ok(value) = std::env::var(&name) {
            let key = value.trim().to_string();
            if !key.is_empty() {
                return Some(KeyInfo {
                    key,
                    source: KeySource::Env(name),
                });
            }
        }
    }

    if provider == "opencode-go" {
        if keychain_available() {
            if let Some(key) = keychain_find_key() {
                return Some(KeyInfo {
                    key,
                    source: KeySource::Keychain,
                });
            }
        }
        if let Ok(text) = std::fs::read_to_string(key_file_path()) {
            let key = text.trim().to_string();
            if !key.is_empty() {
                return Some(KeyInfo {
                    key,
                    source: KeySource::KeyFile,
                });
            }
        }
    }

    None
}

/// Store the OpenCode Go key: macOS Keychain when available, else a 0600 key
/// file under the recap config directory.
#[allow(dead_code)] // used by commands::llm (Task C)
pub fn store_opencode_go_key(key: &str) -> Result<KeySource> {
    let key = key.trim();
    if key.is_empty() {
        bail!("API key must not be empty");
    }
    if keychain_available() && keychain_store_key(key) {
        return Ok(KeySource::Keychain);
    }
    let dir = config_dir();
    std::fs::create_dir_all(&dir)
        .with_context(|| format!("failed to create config directory {}", dir.display()))?;
    set_dir_permissions(&dir);
    let path = dir.join(KEY_FILE_NAME);
    std::fs::write(&path, key)
        .with_context(|| format!("failed to write key file {}", path.display()))?;
    set_file_permissions(&path);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .with_context(|| format!("failed to set permissions on {}", path.display()))?;
    }
    Ok(KeySource::KeyFile)
}

/// Delete the stored OpenCode Go key from Keychain (when available) and the key
/// file. Returns true when something was removed.
#[allow(dead_code)] // used by commands::llm (Task C)
pub fn delete_opencode_go_key() -> Result<bool> {
    let mut removed = false;
    if keychain_available() && keychain_delete_key() {
        removed = true;
    }
    let path = key_file_path();
    match std::fs::remove_file(&path) {
        Ok(()) => removed = true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            return Err(anyhow!(
                "failed to remove key file {}: {e}",
                path.display()
            ));
        }
    }
    Ok(removed)
}

// ---------------------------------------------------------------------------
// HTTP plumbing
// ---------------------------------------------------------------------------

fn build_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(CHAT_TIMEOUT_SECS))
        .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
        .user_agent(USER_AGENT)
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// Extract the human-readable message from an error response body.
fn extract_error_message(body: &str) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        if let Some(m) = v
            .pointer("/error/message")
            .and_then(|m| m.as_str())
            .map(str::trim)
            .filter(|m| !m.is_empty())
        {
            return m.to_string();
        }
        if let Some(m) = v
            .get("error")
            .and_then(|m| m.as_str())
            .map(str::trim)
            .filter(|m| !m.is_empty())
        {
            return m.to_string();
        }
        if let Some(m) = v
            .get("message")
            .and_then(|m| m.as_str())
            .map(str::trim)
            .filter(|m| !m.is_empty())
        {
            return m.to_string();
        }
    }
    body.trim().to_string()
}

fn format_http_error(status: u16, body: &str) -> String {
    let raw = extract_error_message(body);
    let cleaned = one_line(&redact_secrets(&raw));
    let msg = truncate_chars(&cleaned, 200);
    truncate_chars(&format!("HTTP {status}: {msg}"), 240)
}

fn format_request_error(e: &reqwest::Error) -> String {
    let cleaned = one_line(&redact_secrets(&e.to_string()));
    truncate_chars(&format!("request failed: {cleaned}"), 240)
}

async fn request_text(
    client: &reqwest::Client,
    method: reqwest::Method,
    url: &str,
    api_key: Option<&str>,
    session_id: Option<&str>,
    body: Option<&Value>,
) -> Result<String> {
    let mut req = client.request(method, url);
    if let Some(key) = api_key {
        req = req.bearer_auth(key);
    }
    if let Some(sid) = session_id {
        req = req.header("x-opencode-session", sid);
    }
    if let Some(b) = body {
        req = req.json(b);
    }
    let resp = req
        .send()
        .await
        .map_err(|e| anyhow!("{}", format_request_error(&e)))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| anyhow!("{}", format_request_error(&e)))?;
    if !status.is_success() {
        bail!("{}", format_http_error(status.as_u16(), &text));
    }
    Ok(text)
}

// ---------------------------------------------------------------------------
// Chat usage (tokens / cost) reporting
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Default)]
struct ChatUsage {
    prompt_tokens: u64,
    completion_tokens: u64,
    total_tokens: Option<u64>,
    cached_tokens: Option<u64>,
    reasoning_tokens: Option<u64>,
    cost_usd: Option<f64>,
    list_cost_usd: Option<f64>,
    allowance_usd: Option<f64>,
    billing_source: Option<String>,
}

/// JSON token counts may be integers or floats depending on the server.
fn usage_u64(v: Option<&Value>) -> Option<u64> {
    let v = v?;
    if let Some(n) = v.as_u64() {
        return Some(n);
    }
    let f = v.as_f64()?;
    (f.is_finite() && f >= 0.0).then(|| f.round() as u64)
}

fn usage_f64(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64).filter(|f| f.is_finite())
}

/// Extract token/cost usage from a Chat Completions response body. Pure function
/// so it is easy to unit-test; `None` when the provider sends no usable `usage`.
fn parse_chat_usage(response: &Value) -> Option<ChatUsage> {
    let usage = response.get("usage")?.as_object()?;
    let prompt_tokens = usage_u64(usage.get("prompt_tokens"));
    let completion_tokens = usage_u64(usage.get("completion_tokens"));
    if prompt_tokens.is_none() && completion_tokens.is_none() {
        return None;
    }
    let opencode = usage.get("opencode").and_then(Value::as_object);
    let billing_source = opencode
        .and_then(|o| o.get("billing_source"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Some(ChatUsage {
        prompt_tokens: prompt_tokens.unwrap_or(0),
        completion_tokens: completion_tokens.unwrap_or(0),
        total_tokens: usage_u64(usage.get("total_tokens")),
        cached_tokens: usage_u64(
            usage
                .get("prompt_tokens_details")
                .and_then(|d| d.get("cached_tokens")),
        ),
        reasoning_tokens: usage_u64(
            usage
                .get("completion_tokens_details")
                .and_then(|d| d.get("reasoning_tokens")),
        ),
        cost_usd: usage_f64(usage.get("cost")),
        list_cost_usd: usage_f64(opencode.and_then(|o| o.get("list_cost"))),
        allowance_usd: usage_f64(opencode.and_then(|o| o.get("allowance"))),
        billing_source,
    })
}

/// Thousands separators: `1876` → `"1,876"`.
fn fmt_thousands(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// One-line human summary of a call's usage for verbose logs.
fn format_token_usage(u: &ChatUsage) -> String {
    let mut out = format!(
        "{} in · {} out",
        fmt_thousands(u.prompt_tokens),
        fmt_thousands(u.completion_tokens)
    );
    let cached = u.cached_tokens.unwrap_or(0);
    let reasoning = u.reasoning_tokens.unwrap_or(0);
    if cached > 0 || reasoning > 0 {
        out.push_str(&format!(
            " (cached {}, reasoning {})",
            fmt_thousands(cached),
            fmt_thousands(reasoning)
        ));
    }
    if let Some(cost) = u.cost_usd {
        out.push_str(&format!(" · cost ${cost:.6}"));
    }
    if let Some(allowance) = u.allowance_usd {
        out.push_str(&format!(" · Go allowance ${allowance:.6}"));
    }
    if let Some(list) = u.list_cost_usd {
        // Avoid duplicating the allowance when both carry the same amount.
        let duplicates_allowance = u
            .allowance_usd
            .is_some_and(|a| (a - list).abs() <= 1e-9);
        if !duplicates_allowance {
            out.push_str(&format!(" · list ${list:.6}"));
        }
    }
    if let Some(src) = u
        .billing_source
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push_str(&format!(" · billing {src}"));
    }
    out
}

// ---------------------------------------------------------------------------
// Usage + models endpoints (used by `recap llm connect|status` and doctor)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // used by commands::llm / doctor (Task C)
pub struct Meter {
    pub status: String,
    pub percent: u32,
    pub resets_at: String,
}

#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // used by commands::llm / doctor (Task C)
pub struct Usage {
    pub rolling: Meter,
    pub weekly: Meter,
    pub monthly: Meter,
}

#[derive(Deserialize)]
#[allow(dead_code)]
struct UsageWire {
    usage: Option<UsageMetersWire>,
}

#[derive(Deserialize)]
#[allow(dead_code)]
struct UsageMetersWire {
    rolling: Option<MeterWire>,
    weekly: Option<MeterWire>,
    monthly: Option<MeterWire>,
}

#[derive(Deserialize)]
#[allow(dead_code)]
struct MeterWire {
    status: Option<String>,
    percent: Option<f64>,
    #[serde(rename = "resetsAt")]
    resets_at: Option<String>,
}

#[allow(dead_code)]
fn convert_meter(wire: Option<MeterWire>) -> Option<Meter> {
    wire.map(|m| Meter {
        status: m.status.unwrap_or_default(),
        percent: m.percent.unwrap_or(0.0).max(0.0).round() as u32,
        resets_at: m.resets_at.unwrap_or_default(),
    })
}

#[allow(dead_code)]
fn missing_usage() -> anyhow::Error {
    anyhow!("usage response missing rolling/weekly/monthly")
}

#[allow(dead_code)] // used by commands::llm / doctor (Task C)
pub async fn fetch_usage(base: &str, api_key: &str) -> Result<Usage> {
    let client = build_http_client();
    let text = request_text(
        &client,
        reqwest::Method::GET,
        &usage_url(base),
        Some(api_key),
        None,
        None,
    )
    .await?;
    let wire: UsageWire = serde_json::from_str(&text)
        .map_err(|e| anyhow!("invalid usage response: {}", one_line(&redact_secrets(&e.to_string()))))?;
    let meters = wire.usage.ok_or_else(missing_usage)?;
    let rolling = convert_meter(meters.rolling).ok_or_else(missing_usage)?;
    let weekly = convert_meter(meters.weekly).ok_or_else(missing_usage)?;
    let monthly = convert_meter(meters.monthly).ok_or_else(missing_usage)?;
    Ok(Usage {
        rolling,
        weekly,
        monthly,
    })
}

#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // used by commands::llm / doctor (Task C)
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub zdr: Option<bool>,
    pub training: Option<bool>,
}

#[allow(dead_code)] // used by commands::llm / doctor (Task C)
pub async fn fetch_models(base: &str, api_key: Option<&str>) -> Result<Vec<ModelInfo>> {
    let client = build_http_client();
    let text = request_text(
        &client,
        reqwest::Method::GET,
        &models_url(base),
        api_key,
        None,
        None,
    )
    .await?;
    let value: Value = serde_json::from_str(&text)
        .map_err(|e| anyhow!("invalid models response: {}", one_line(&redact_secrets(&e.to_string()))))?;
    let data = value
        .get("data")
        .and_then(|d| d.as_array())
        .ok_or_else(|| anyhow!("models response missing data list"))?;
    let mut out = Vec::with_capacity(data.len());
    for item in data {
        let Some(id) = item
            .get("id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let name = item
            .get("name")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(id)
            .to_string();
        let kind = item
            .get("type")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let go = item.get("go");
        let zdr = go.and_then(|g| g.get("zdr")).and_then(|v| v.as_bool());
        let training = go.and_then(|g| g.get("training")).and_then(|v| v.as_bool());
        out.push(ModelInfo {
            id: id.to_string(),
            name,
            kind,
            zdr,
            training,
        });
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// Prompts and reply parsing
// ---------------------------------------------------------------------------

#[allow(dead_code)] // kept for the optional per-session phrasing path (production composes at report level)
const SESSION_SYSTEM_PROMPT: &str = r#"You rephrase work-session summaries for a developer's daily recap. Reply with ONLY a JSON object with exactly two string keys: "goal" and "outcome". Preserve the meaning, language, names, numbers, file names, commit hashes and ticket IDs. Do not invent facts. goal: at most 90 characters, one line. outcome: at most 160 characters, at most two sentences."#;

#[allow(dead_code)] // kept for the optional per-session phrasing path (production composes at report level)
const SESSION_REPAIR_PROMPT: &str = r#"Your previous reply was not a valid JSON object with string keys "goal" and "outcome". Reply again with ONLY that JSON object — no markdown fences, no commentary."#;

const REPORT_SYSTEM_PROMPT: &str = r#"You polish bullet text for a developer's daily recap. You receive a JSON object {"bullets":[{"i":0,"text":"..."}]}. Reply with ONLY a JSON object of the same shape containing exactly one entry per input id (same ids, same count). Each text must be a concise single line (max 180 characters) that preserves the meaning, language, names, numbers, file names, commit hashes and ticket IDs; do not invent facts and do not add markdown."#;

const REPORT_REPAIR_PROMPT: &str = r#"Your previous reply did not match the required JSON shape {"bullets":[{"i":0,"text":"..."}]} with exactly one entry for each input id. Reply again with ONLY that JSON object — no markdown fences, no commentary."#;

const COMPOSE_SYSTEM_PROMPT: &str = r#"You write a developer's daily recap from structured activity facts. You receive one JSON object {"date":"YYYY-MM-DD","timezone":"...","projects":[{"project":"name","sessions":[{"session":"5114d1c5","time":"06:27–07:15","goal":"...","outcome":"...","commit_count":19,"commits":["subject",...],"files_touched":["llm.rs",...],"commands_run":["cargo test",...],"activity":["pushed to ...","accepted MR !7: ..."],"blockers":["..."],"open_questions":["..."],"discussion_only":false,"prompts":["user ask or follow-up",...],"last_reply":"..."}]}]}.

Write the recap as a teammate would say it in standup: for each project, 1 to 4 short bullets (each at most 160 characters, one line, plain text, no markdown) that COLLATE and SUMMARISE what was actually accomplished, what is still in progress and what is blocked. Group related commits, files and activity into themes instead of listing them one by one; you may mention a commit count, a key file, a command, an MR or issue when it helps. Use ONLY facts present in the input — never invent numbers, names, files, tickets or outcomes; keep names, numbers and ticket/MR IDs accurate. Mention every blocker and open question in a bullet. If a project's sessions are unrelated, one bullet per session or theme is fine.

Sessions with "discussion_only": true (no commits, file edits or tool activity) are still real work: questions asked, research, plans and decisions. Never drop them just because "commit_count" is 0 or "commits"/"files_touched" are empty — write a bullet that captures what was asked and concluded. When "prompts" or "last_reply" shows a decision or preference from the user (e.g. "let's go with X", "add config for Y", "skip Z"), include that decision explicitly in a bullet (e.g. "Decided to …", "Discussed … and chose …").

Reply with ONLY a JSON object: {"projects":[{"project":"<exact project name>","bullets":[{"text":"...","sessions":["<session id>", ...]}]}]} containing one entry for every input project, each bullet citing the session id(s) its facts came from (ids exactly as given in "session"). No markdown fences, no commentary."#;
const COMPOSE_REPAIR_PROMPT: &str = r#"Your previous reply was not a valid recap JSON object of the shape {"projects":[{"project":"<name>","bullets":[{"text":"...","sessions":["<session id>"]}]}]}. Reply again with ONLY that JSON object, one entry per input project, bullets as non-empty single-line strings citing valid session ids from the input — no markdown fences, no commentary."#;

const WEEK_SYSTEM_PROMPT: &str = r#"You write a developer's weekly recap from structured activity facts. You receive one JSON object {"range_start":"YYYY-MM-DD","range_end":"YYYY-MM-DD","timezone":"...","projects":[{"project":"recap","sessions":[{"date":"2026-12-24","session":"5114d1c5","time":"06:27–07:15","goal":"...","outcome":"...","commit_count":3,"commits":["subject",...],"files_touched":["llm.rs",...],"commands_run":["cargo test",...],"activity":["pushed to ...","accepted MR !7: ..."],"blockers":["..."],"open_questions":["..."],"discussion_only":false,"prompts":["user ask or follow-up",...],"last_reply":"..."}]}]}.

For each project write the weekly outcome as 1 to 4 standup-style bullets (each at most 160 characters, one line, plain text, no markdown) that COLLATE the week's sessions: group related commits, files and activity into themes, mention counts, names, files, commits or ticket/MR IDs only when accurate, and never invent facts. Also set a short theme phrase per project. List recurring blockers (at most 4; only ones present in the facts; omit or [] if none) and next-week items (at most 5; "continue" for unfinished or in-progress work, "follow_up" for open questions). Bullets must cite the session id(s) their facts came from, using the ids exactly as given in "session".

Sessions with "discussion_only": true (no commits, file edits or tool activity) are still real work: questions asked, research, plans and decisions. Never drop them just because "commit_count" is 0 or "commits"/"files_touched" are empty — surface what was asked and concluded in the project's weekly outcomes or themes rather than letting them disappear. When "prompts" or "last_reply" shows a decision or preference from the user (e.g. "let's go with X", "add config for Y", "skip Z"), include that decision explicitly in a bullet (e.g. "Decided to …", "Discussed … and chose …").

Reply with ONLY a JSON object: {"projects":[{"project":"<exact name>","theme":"<short theme phrase, max 70 chars>","bullets":[{"text":"...","sessions":["<session id>"]}]}],"recurring_blockers":["..."],"next_week":[{"text":"...","kind":"continue"|"follow_up"}]} with one entry per input project. No markdown, no commentary."#;

const WEEK_REPAIR_PROMPT: &str = r#"Your previous reply was not a valid weekly recap JSON object of the shape {"projects":[{"project":"<exact name>","theme":"<short theme phrase>","bullets":[{"text":"...","sessions":["<session id>"]}]}],"recurring_blockers":["..."],"next_week":[{"text":"...","kind":"continue"|"follow_up"}]}. Reply again with ONLY that JSON object, one entry per input project, bullets as non-empty single-line strings citing valid session ids from the input — no markdown fences, no commentary."#;

const STANDUP_SYSTEM_PROMPT: &str = r#"You write a developer's standup update from structured activity facts. You receive one JSON object {"date":"YYYY-MM-DD","timezone":"...","yesterday":{"date":"YYYY-MM-DD","projects":[{"project":"name","sessions":[{"date":"2026-12-24","session":"5114d1c5","time":"06:27–07:15","goal":"...","outcome":"...","commit_count":3,"commits":["subject",...],"files_touched":["llm.rs",...],"commands_run":["cargo test",...],"activity":["pushed to ...","accepted MR !7: ..."],"blockers":["..."],"open_questions":["..."],"discussion_only":false,"prompts":["user ask or follow-up",...],"last_reply":"..."}]}]},"today":{"date":"YYYY-MM-DD","projects":[...]},"blockers":[{"project":"...","text":"..."}]}.

For yesterday and today write 1 to 3 short standup-style bullets per project (each at most 140 characters, one line, plain text, no markdown) summarising what was done or is in progress, grouping related commits, files and activity into themes; omit a project's entry only if it had nothing meaningful. For blockers, mention each real blocker or open question (at most 5), phrased naturally, with the project it belongs to and the session ids it came from; if none, return an empty blockers array. Use ONLY the facts; never invent numbers, names, or ticket IDs; keep names and IDs accurate.

Sessions with "discussion_only": true (no commits, file edits or tool activity) are still real work for yesterday and today: questions asked, research, plans and decisions count as standup content. Never drop them just because "commit_count" is 0 or "commits"/"files_touched" are empty — write a bullet that captures what was asked and concluded. When "prompts" or "last_reply" shows a decision or preference from the user (e.g. "let's go with X", "add config for Y", "skip Z"), include that decision explicitly in a bullet (e.g. "Decided to …", "Discussed … and chose …").

Reply with ONLY a JSON object: {"yesterday":[{"project":"<exact name>","bullets":[{"text":"...","sessions":["<session id>"]}]}],"today":[{"project":"<exact name>","bullets":[{"text":"...","sessions":["<session id>"]}]}],"blockers":[{"text":"...","project":"<exact name>","sessions":["<session id>"]}]}. Bullet/blocker citations must use session ids exactly as given in "session". No markdown, no commentary."#;

const STANDUP_REPAIR_PROMPT: &str = r#"Your previous reply was not a valid standup JSON object of the shape {"yesterday":[{"project":"<exact name>","bullets":[{"text":"...","sessions":["<session id>"]}]}],"today":[...],"blockers":[{"text":"...","project":"<exact name>","sessions":["<session id>"]}]}. Reply again with ONLY that JSON object, one entry per relevant project per day, bullets/blockers as non-empty single-line strings citing valid session ids from the input — no markdown fences, no commentary."#;

const COMPOSE_MAX_SESSIONS_PER_PROJECT: usize = 24;
const COMPOSE_WEEK_MAX_SESSIONS_PER_PROJECT: usize = 28;
const COMPOSE_MAX_COMMITS: usize = 12;
const COMPOSE_MAX_BULLETS_PER_PROJECT: usize = 6;
const COMPOSE_MAX_WEEK_BLOCKERS: usize = 5;
const COMPOSE_MAX_NEXT_ITEMS: usize = 6;
const COMPOSE_MAX_STANDUP_BLOCKERS: usize = 6;

#[derive(Debug, Clone, Serialize)]
struct Message {
    role: String,
    content: String,
}

impl Message {
    fn new(role: &str, content: impl Into<String>) -> Self {
        Message {
            role: role.to_string(),
            content: content.into(),
        }
    }
}

#[derive(Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: &'a [Message],
    temperature: f64,
    max_tokens: u32,
    stream: bool,
    /// OpenCode Go's `deepseek-v4.1-flash` is a reasoning model that otherwise
    /// spends the whole token budget thinking and returns an empty `content`.
    /// `"none"` turns reasoning off for these short phrasing calls.
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'static str>,
}

/// Output budget for OpenCode Go phrasing calls (reasoning disabled, so this is
/// all visible JSON; generous enough for the 40-bullet report cap).
const GO_CHAT_MAX_TOKENS: u32 = 3000;
/// Output budget for generic OpenAI-compatible (`local`) endpoints.
const LOCAL_CHAT_MAX_TOKENS: u32 = 1500;
/// Output budget for OpenCode Go compose calls (daily, weekly, standup): the
/// model writes every project's human-language recap in one reply.
const GO_COMPOSE_MAX_TOKENS: u32 = 8000;
/// Output budget for `local` / `openai-compatible` compose calls.
const LOCAL_COMPOSE_MAX_TOKENS: u32 = 3000;

#[allow(dead_code)] // kept for the optional per-session phrasing path (production composes at report level)
fn session_user_prompt(summary: &SessionSummary) -> String {
    let files: Vec<&String> = summary.files_touched.iter().take(8).collect();
    let commands: Vec<&String> = summary.commands_run.iter().take(5).collect();
    json!({
        "goal": summary.goal.as_str(),
        "outcome": summary.outcome.as_str(),
        "project": summary.project.as_str(),
        "files_touched": files,
        "commands_run": commands,
        "blockers": &summary.blockers,
        "open_questions": &summary.open_questions,
    })
    .to_string()
}

#[allow(dead_code)] // kept for the optional per-session phrasing path (production composes at report level)
fn session_request_messages(summary: &SessionSummary) -> Vec<Message> {
    vec![
        Message::new("system", SESSION_SYSTEM_PROMPT),
        Message::new("user", session_user_prompt(summary)),
    ]
}

#[allow(dead_code)] // kept for the optional per-session phrasing path (production composes at report level)
fn session_repair_request_messages(summary: &SessionSummary, previous_reply: &str) -> Vec<Message> {
    let mut messages = session_request_messages(summary);
    messages.push(Message::new(
        "assistant",
        truncate_chars(previous_reply, 2000),
    ));
    messages.push(Message::new("user", SESSION_REPAIR_PROMPT));
    messages
}

fn report_user_prompt(texts: &[String]) -> String {
    let bullets: Vec<Value> = texts
        .iter()
        .enumerate()
        .map(|(i, text)| json!({ "i": i, "text": text }))
        .collect();
    json!({ "bullets": bullets }).to_string()
}

fn report_request_messages(texts: &[String]) -> Vec<Message> {
    vec![
        Message::new("system", REPORT_SYSTEM_PROMPT),
        Message::new("user", report_user_prompt(texts)),
    ]
}

fn report_repair_request_messages(texts: &[String], previous_reply: &str) -> Vec<Message> {
    let mut messages = report_request_messages(texts);
    messages.push(Message::new(
        "assistant",
        truncate_chars(previous_reply, 4000),
    ));
    messages.push(Message::new("user", REPORT_REPAIR_PROMPT));
    messages
}

/// Strip whitespace and optional markdown fences, then take the first `{` to
/// the last `}` inclusive.
fn json_object_slice(content: &str) -> Option<&str> {
    let trimmed = content.trim();
    let unfenced = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```JSON"))
        .or_else(|| trimmed.strip_prefix("```"))
        .unwrap_or(trimmed);
    let unfenced = unfenced.strip_suffix("```").unwrap_or(unfenced);
    let start = unfenced.find('{')?;
    let end = unfenced.rfind('}')?;
    (end >= start).then(|| &unfenced[start..=end])
}

#[derive(Deserialize)]
#[allow(dead_code)] // kept for the optional per-session phrasing path (production composes at report level)
struct SessionReply {
    goal: String,
    outcome: String,
}

#[allow(dead_code)] // kept for the optional per-session phrasing path (production composes at report level)
fn parse_session_rephrase(content: &str) -> Result<(String, String)> {
    let slice = json_object_slice(content).ok_or_else(|| anyhow!("reply is not a JSON object"))?;
    let reply: SessionReply = serde_json::from_str(slice)
        .map_err(|e| anyhow!("reply is not a JSON object with goal/outcome strings: {e}"))?;
    let goal = one_line(&redact_secrets(&reply.goal));
    let outcome = one_line(&redact_secrets(&reply.outcome));
    if goal.is_empty() || goal.chars().count() > 200 {
        bail!("rephrase reply has an empty or overlong goal");
    }
    if outcome.is_empty() || outcome.chars().count() > 240 {
        bail!("rephrase reply has an empty or overlong outcome");
    }
    Ok((goal, outcome))
}

#[derive(Deserialize)]
struct ReportReply {
    bullets: Vec<ReportBulletReply>,
}

#[derive(Deserialize)]
struct ReportBulletReply {
    i: usize,
    text: String,
}

fn parse_report_rephrase(content: &str, expected: usize) -> Result<Vec<String>> {
    let slice = json_object_slice(content).ok_or_else(|| anyhow!("reply is not a JSON object"))?;
    let reply: ReportReply = serde_json::from_str(slice)
        .map_err(|e| anyhow!("reply is not a bullets JSON object: {e}"))?;
    if reply.bullets.len() != expected {
        bail!(
            "reply had {} bullets but {expected} were expected",
            reply.bullets.len()
        );
    }
    let mut slots: Vec<Option<String>> = vec![None; expected];
    for bullet in reply.bullets {
        if bullet.i >= expected {
            bail!("bullet index {} is out of range (expected 0..{expected})", bullet.i);
        }
        if slots[bullet.i].is_some() {
            bail!("bullet index {} appears more than once", bullet.i);
        }
        let text = one_line(&redact_secrets(&bullet.text));
        if text.is_empty() || text.chars().count() > 400 {
            bail!("bullet index {} has an empty or overlong text", bullet.i);
        }
        slots[bullet.i] = Some(text);
    }
    slots
        .into_iter()
        .enumerate()
        .map(|(i, slot)| slot.ok_or_else(|| anyhow!("reply is missing bullet index {i}")))
        .collect()
}

// ---------------------------------------------------------------------------
// LlmSummarizer
// ---------------------------------------------------------------------------

fn fact(s: &str, max: usize) -> String {
    truncate_chars(&one_line(&redact_secrets(s)), max)
}

/// Events that ground a composed recap bullet for one session: prompts,
/// commits, tool activity, errors and assistant text (no raw tool payloads).
fn evidence_event_ids(input: &SessionInput) -> Vec<String> {
    use crate::summarize::deterministic::{is_subagent_event, is_tool_activity};
    input
        .events
        .iter()
        .filter(|e| {
            matches!(e.kind.as_str(), "git_commit" | "git_status" | "tool_error" | "assistant_text")
                || is_tool_activity(e)
                || (e.kind == "prompt" && !is_subagent_event(e))
        })
        .map(|e| e.id.clone())
        .collect()
}

/// Cap on the number of top-level user prompt excerpts in a digest.
const DIGEST_MAX_PROMPTS: usize = 4;
/// Max chars for each digest prompt excerpt.
const DIGEST_PROMPT_MAX_CHARS: usize = 160;
/// Max chars for the digest's last assistant reply excerpt.
const DIGEST_LAST_REPLY_MAX_CHARS: usize = 400;

/// Chronological, deduped top-level (non-subagent) user prompts, each redacted
/// and single-line. When more than `DIGEST_MAX_PROMPTS`, keeps the first
/// prompt and the most recent follow-ups.
fn digest_prompts(events: &[Event]) -> Vec<String> {
    use crate::summarize::deterministic::is_subagent_event;
    let mut seen = HashSet::new();
    let mut all: Vec<String> = Vec::new();
    for e in events
        .iter()
        .filter(|e| e.kind == "prompt" && !is_subagent_event(e))
    {
        let Some(title) = e.title.as_deref() else {
            continue;
        };
        let text = fact(title, DIGEST_PROMPT_MAX_CHARS);
        if !text.is_empty() && seen.insert(text.clone()) {
            all.push(text);
        }
    }
    if all.len() <= DIGEST_MAX_PROMPTS {
        return all;
    }
    let keep_from = all.len() - (DIGEST_MAX_PROMPTS - 1);
    let mut capped = vec![all[0].clone()];
    capped.extend(all[keep_from..].iter().cloned());
    capped
}

/// Last non-empty assistant text title, redacted and single-line (empty when
/// the session has no assistant reply).
fn digest_last_reply(events: &[Event]) -> String {
    events
        .iter()
        .rev()
        .filter(|e| e.kind == "assistant_text")
        .filter_map(|e| e.title.as_deref())
        .map(|t| fact(t, DIGEST_LAST_REPLY_MAX_CHARS))
        .find(|t| !t.is_empty())
        .unwrap_or_default()
}

/// Compact, redacted facts for one session, handed to the composing model.
fn session_digest(input: &SessionInput, tz: chrono_tz::Tz) -> Value {
    use crate::summarize::deterministic::{is_discussion_only, is_tool_activity};
    let sum = input.session.summary.clone().unwrap_or_default();
    let discussion_only = is_discussion_only(&input.events);
    let prompts = digest_prompts(&input.events);
    let last_reply = digest_last_reply(&input.events);
    let commits_all: Vec<&Event> = input.events.iter().filter(|e| e.kind == "git_commit").collect();
    let commits: Vec<String> = commits_all
        .iter()
        .filter_map(|e| e.title.as_deref())
        .map(|t| fact(t, 90))
        .filter(|t| !t.is_empty())
        .take(COMPOSE_MAX_COMMITS)
        .collect();
    let activity: Vec<String> = input
        .events
        .iter()
        .filter(|e| is_tool_activity(e))
        .filter_map(|e| e.title.as_deref())
        .map(|t| fact(t, 110))
        .filter(|t| !t.is_empty())
        .take(8)
        .collect();
    let files: Vec<String> = sum
        .files_touched
        .iter()
        .map(|p| crate::util::basename(std::path::Path::new(p)))
        .filter(|f| !f.is_empty())
        .take(10)
        .collect();
    let commands: Vec<String> = sum
        .commands_run
        .iter()
        .map(|c| fact(c, 60))
        .filter(|c| !c.is_empty())
        .take(5)
        .collect();
    let blockers: Vec<String> = sum.blockers.iter().map(|b| fact(b, 110)).filter(|b| !b.is_empty()).take(3).collect();
    let questions: Vec<String> = sum.open_questions.iter().map(|q| fact(q, 110)).filter(|q| !q.is_empty()).take(3).collect();
    json!({
        "session": crate::util::short_id(&input.session.id),
        "time": format!(
            "{}–{}",
            crate::util::local_hhmm(&input.session.started_at, tz),
            crate::util::local_hhmm(&input.session.ended_at, tz)
        ),
        "goal": fact(&sum.goal, 120),
        "outcome": fact(&sum.outcome, 200),
        "commit_count": commits_all.len(),
        "commits": commits,
        "files_touched": files,
        "commands_run": commands,
        "activity": activity,
        "blockers": blockers,
        "open_questions": questions,
        "discussion_only": discussion_only,
        "prompts": prompts,
        "last_reply": last_reply,
    })
}

struct DigestSession {
    short: String,
    full: String,
    evidence: Vec<String>,
}

struct ProjectDigest {
    name: String,
    sessions: Vec<DigestSession>,
}

/// Collate every session of the report into the JSON facts digest the model
/// composes from, keeping per-project session id (short/full) mappings for
/// validating citations and attaching evidence ids afterwards.
fn build_digest(report: &DailyReport, inputs: &[SessionInput]) -> (Value, Vec<ProjectDigest>) {
    let tz = crate::util::parse_tz(&report.timezone).unwrap_or(chrono_tz::Tz::UTC);
    let mut projects_json: Vec<Value> = Vec::new();
    let mut projects: Vec<ProjectDigest> = Vec::new();
    for p in &report.projects {
        let mut ds: Vec<DigestSession> = Vec::new();
        let mut sessions_json: Vec<Value> = Vec::new();
        for input in inputs {
            let name = input
                .session
                .summary
                .as_ref()
                .map(|s| s.project.trim().to_string())
                .unwrap_or_default();
            let name = if name.is_empty() && input.session.project_id.is_none() {
                "Unassigned".to_string()
            } else {
                name
            };
            if !name.eq_ignore_ascii_case(&p.project) {
                continue;
            }
            if ds.len() >= COMPOSE_MAX_SESSIONS_PER_PROJECT {
                break;
            }
            ds.push(DigestSession {
                short: crate::util::short_id(&input.session.id),
                full: input.session.id.clone(),
                evidence: evidence_event_ids(input),
            });
            sessions_json.push(session_digest(input, tz));
        }
        if ds.is_empty() {
            continue;
        }
        projects_json.push(json!({ "project": p.project, "sessions": sessions_json }));
        projects.push(ProjectDigest {
            name: p.project.clone(),
            sessions: ds,
        });
    }
    let digest = json!({
        "date": report.date,
        "timezone": report.timezone,
        "projects": projects_json,
    });
    (digest, projects)
}

fn compose_request_messages(digest: &Value) -> Vec<Message> {
    vec![
        Message::new("system", COMPOSE_SYSTEM_PROMPT),
        Message::new("user", digest.to_string()),
    ]
}

fn compose_repair_request_messages(digest: &Value, previous_reply: &str) -> Vec<Message> {
    let mut messages = compose_request_messages(digest);
    messages.push(Message::new(
        "assistant",
        truncate_chars(previous_reply, 4000),
    ));
    messages.push(Message::new("user", COMPOSE_REPAIR_PROMPT));
    messages
}

#[derive(Deserialize)]
struct NarrationReplyWire {
    projects: Vec<NarrationProjectWire>,
}

#[derive(Deserialize)]
struct NarrationProjectWire {
    project: String,
    #[serde(default)]
    bullets: Vec<NarrationBulletWire>,
}

#[derive(Deserialize)]
struct NarrationBulletWire {
    #[serde(default)]
    text: String,
    #[serde(default)]
    sessions: Vec<String>,
}

struct NarrationBullet {
    text: String,
    sessions: Vec<String>,
}

struct NarrationProject {
    project: String,
    bullets: Vec<NarrationBullet>,
}

/// Parse and validate the model's composed recap. Malformed JSON, a missing
/// projects array or zero usable bullets is an error (triggering one repair
/// retry, then deterministic fallback).
fn parse_narration(content: &str) -> Result<Vec<NarrationProject>> {
    let body = json_object_slice(content).ok_or_else(|| anyhow!("reply is not a JSON object"))?;
    let wire: NarrationReplyWire =
        serde_json::from_str(body).map_err(|e| anyhow!("reply is not a valid recap JSON object: {e}"))?;
    let mut out: Vec<NarrationProject> = Vec::new();
    let mut total_bullets = 0usize;
    for p in wire.projects {
        let name = one_line(&redact_secrets(&p.project));
        if name.is_empty() {
            continue;
        }
        let mut bullets: Vec<NarrationBullet> = Vec::new();
        for b in p.bullets.into_iter().take(COMPOSE_MAX_BULLETS_PER_PROJECT) {
            let text = one_line(&redact_secrets(&b.text));
            if text.is_empty() || text.chars().count() > 400 {
                continue;
            }
            let sessions: Vec<String> = b
                .sessions
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            bullets.push(NarrationBullet { text, sessions });
            total_bullets += 1;
        }
        if !bullets.is_empty() {
            out.push(NarrationProject {
                project: name,
                bullets,
            });
        }
    }
    if out.is_empty() || total_bullets == 0 {
        bail!("reply contained no usable recap bullets");
    }
    Ok(out)
}

/// Resolve model bullets into evidence-bearing report bullets. Session
/// citations are validated against `sessions`: unknown ids are dropped, and if
/// none remain, every session of the project is cited. Event ids are the union
/// of the cited sessions' evidence ids, deduped in order.
fn resolve_cited_bullets(bullets: &[NarrationBullet], sessions: &[DigestSession]) -> Vec<ReportBullet> {
    let mut out: Vec<ReportBullet> = Vec::new();
    for b in bullets {
        let mut refs: Vec<&DigestSession> = Vec::new();
        for cited in &b.sessions {
            if let Some(ds) = sessions.iter().find(|d| d.short == *cited) {
                if !refs.iter().any(|r| r.full == ds.full) {
                    refs.push(ds);
                }
            }
        }
        if refs.is_empty() {
            refs = sessions.iter().collect();
        }
        let mut session_ids: Vec<String> = Vec::new();
        let mut event_ids: Vec<String> = Vec::new();
        for ds in refs {
            if !session_ids.contains(&ds.full) {
                session_ids.push(ds.full.clone());
            }
            for ev in &ds.evidence {
                if !event_ids.contains(ev) {
                    event_ids.push(ev.clone());
                }
            }
        }
        out.push(ReportBullet {
            text: truncate_words(&b.text, 180),
            session_ids,
            event_ids,
        });
    }
    out
}

/// Replace each project's deterministic bullets with the model's composed
/// bullets. Session citations are validated against the digest's session ids
/// for that project (unknown ids are dropped; if none remain, every session of
/// the project is cited). Projects the model omitted keep deterministic text.
/// Returns `(projects rewritten, bullets written)`.
fn apply_narration(
    report: &mut DailyReport,
    projects: &[ProjectDigest],
    narration: Vec<NarrationProject>,
) -> (usize, usize) {
    let mut rewritten = 0usize;
    let mut bullet_total = 0usize;
    for p in report.projects.iter_mut() {
        let Some(digest_proj) = projects.iter().find(|d| d.name.eq_ignore_ascii_case(&p.project)) else {
            continue;
        };
        let Some(narr) = narration.iter().find(|n| n.project.eq_ignore_ascii_case(&p.project)) else {
            continue;
        };
        let bullets_out = resolve_cited_bullets(&narr.bullets, &digest_proj.sessions);
        if bullets_out.is_empty() {
            continue;
        }
        bullet_total += bullets_out.len();
        p.completed = bullets_out;
        p.in_progress.clear();
        p.loose_ends.clear();
        rewritten += 1;
    }
    (rewritten, bullet_total)
}

// ---------------------------------------------------------------------------
// Weekly and standup composition: one call over collated facts per report
// ---------------------------------------------------------------------------

fn configured_provider_is_llm(cfg: &Config) -> bool {
    matches!(
        cfg.summarizer.provider.trim().to_ascii_lowercase().as_str(),
        "opencode-go" | "local" | "openai-compatible"
    )
}

fn clean_text(s: &str, max_chars: usize) -> Option<String> {
    let t = one_line(&redact_secrets(s));
    if t.is_empty() || t.chars().count() > max_chars {
        None
    } else {
        Some(t)
    }
}

fn input_project(input: &SessionInput) -> String {
    input
        .session
        .summary
        .as_ref()
        .map(|s| s.project.trim().to_string())
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| "Unassigned".to_string())
}

/// Local `YYYY-MM-DD` of an ISO timestamp in `tz`, falling back to `fallback`
/// when the timestamp cannot be parsed.
fn input_local_date(ts: &str, tz: chrono_tz::Tz, fallback: &str) -> String {
    chrono::DateTime::parse_from_rfc3339(ts)
        .ok()
        .map(|dt| dt.with_timezone(&tz).format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| fallback.to_string())
}

/// Build per-project digest entries (JSON facts + session id/evidence mappings)
/// for the given project names, pulling the matching inputs per project. Inputs
/// are matched on the session summary's project (case-insensitive, "Unassigned"
/// when empty). Each project is capped at 28 sessions — the most recent ones
/// (tail of the chronological input list) so the end of the week/day is kept.
fn digest_projects_for(
    project_names: &[String],
    fallback_date: &str,
    tz: chrono_tz::Tz,
    inputs: &[SessionInput],
) -> (Vec<Value>, Vec<ProjectDigest>) {
    let mut projects_json: Vec<Value> = Vec::new();
    let mut projects: Vec<ProjectDigest> = Vec::new();
    for name in project_names {
        let matches: Vec<&SessionInput> = inputs
            .iter()
            .filter(|i| input_project(i).eq_ignore_ascii_case(name))
            .collect();
        if matches.is_empty() {
            continue;
        }
        let skip = matches
            .len()
            .saturating_sub(COMPOSE_WEEK_MAX_SESSIONS_PER_PROJECT);
        let mut ds: Vec<DigestSession> = Vec::new();
        let mut sessions_json: Vec<Value> = Vec::new();
        for input in &matches[skip..] {
            ds.push(DigestSession {
                short: crate::util::short_id(&input.session.id),
                full: input.session.id.clone(),
                evidence: evidence_event_ids(input),
            });
            let date = input_local_date(&input.session.started_at, tz, fallback_date);
            let mut digest = session_digest(input, tz);
            if let Value::Object(map) = &mut digest {
                map.insert("date".to_string(), Value::String(date));
            }
            sessions_json.push(digest);
        }
        if ds.is_empty() {
            continue;
        }
        projects_json.push(json!({ "project": name, "sessions": sessions_json }));
        projects.push(ProjectDigest {
            name: name.clone(),
            sessions: ds,
        });
    }
    (projects_json, projects)
}

fn build_week_digest(week: &WeekReport, inputs: &[SessionInput]) -> (Value, Vec<ProjectDigest>) {
    let tz = crate::util::parse_tz(&week.timezone).unwrap_or(chrono_tz::Tz::UTC);
    let names: Vec<String> = week.projects.iter().map(|p| p.project.clone()).collect();
    let (projects_json, projects) =
        digest_projects_for(&names, &week.range_end, tz, inputs);
    let digest = json!({
        "range_start": week.range_start,
        "range_end": week.range_end,
        "timezone": week.timezone,
        "projects": projects_json,
    });
    (digest, projects)
}

fn week_compose_request_messages(digest: &Value) -> Vec<Message> {
    vec![
        Message::new("system", WEEK_SYSTEM_PROMPT),
        Message::new("user", digest.to_string()),
    ]
}

fn week_repair_request_messages(digest: &Value, previous_reply: &str) -> Vec<Message> {
    let mut messages = week_compose_request_messages(digest);
    messages.push(Message::new(
        "assistant",
        truncate_chars(previous_reply, 4000),
    ));
    messages.push(Message::new("user", WEEK_REPAIR_PROMPT));
    messages
}

struct WeekNarrationProject {
    project: String,
    theme: Option<String>,
    bullets: Vec<NarrationBullet>,
}

struct WeekNarration {
    projects: Vec<WeekNarrationProject>,
    recurring_blockers: Option<Vec<String>>,
    next_week: Option<Vec<NextItem>>,
}

fn parse_narration_bullets(items: &[Value]) -> Vec<NarrationBullet> {
    let mut out = Vec::new();
    for item in items.iter().take(COMPOSE_MAX_BULLETS_PER_PROJECT) {
        let Some(obj) = item.as_object() else {
            continue;
        };
        let Some(text) = obj
            .get("text")
            .and_then(Value::as_str)
            .and_then(|t| clean_text(t, 400))
        else {
            continue;
        };
        let sessions = obj
            .get("sessions")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();
        out.push(NarrationBullet { text, sessions });
    }
    out
}

/// Parse and validate a weekly compose reply. Malformed JSON, a missing
/// projects array or zero usable bullets across all projects is an error
/// (triggering one repair retry, then deterministic fallback). Invalid
/// individual items are skipped leniently.
fn parse_week_narration(content: &str) -> Result<WeekNarration> {
    let body = json_object_slice(content).ok_or_else(|| anyhow!("reply is not a JSON object"))?;
    let val: Value = serde_json::from_str(body)
        .map_err(|e| anyhow!("reply is not a valid weekly recap JSON object: {e}"))?;
    let obj = val
        .as_object()
        .ok_or_else(|| anyhow!("reply is not a JSON object"))?;
    let projects_v = obj
        .get("projects")
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("reply had no projects array"))?;
    let mut projects: Vec<WeekNarrationProject> = Vec::new();
    let mut total_bullets = 0usize;
    for entry in projects_v {
        let Some(p) = entry.as_object() else {
            continue;
        };
        let Some(name) = p
            .get("project")
            .and_then(Value::as_str)
            .map(|s| one_line(&redact_secrets(s)))
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let theme = p
            .get("theme")
            .and_then(Value::as_str)
            .and_then(|t| clean_text(t, 120));
        let bullets = p
            .get("bullets")
            .and_then(Value::as_array)
            .map(|arr| parse_narration_bullets(arr))
            .unwrap_or_default();
        total_bullets += bullets.len();
        if theme.is_none() && bullets.is_empty() {
            continue;
        }
        projects.push(WeekNarrationProject {
            project: name,
            theme,
            bullets,
        });
    }
    if projects.is_empty() || total_bullets == 0 {
        bail!("reply contained no usable weekly recap bullets");
    }
    let recurring_blockers = obj
        .get("recurring_blockers")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .filter_map(|s| clean_text(s, 160))
                .take(COMPOSE_MAX_WEEK_BLOCKERS)
                .collect::<Vec<_>>()
        });
    let next_week = obj.get("next_week").and_then(Value::as_array).map(|arr| {
        arr.iter()
            .take(COMPOSE_MAX_NEXT_ITEMS)
            .filter_map(|item| {
                let o = item.as_object()?;
                let text = clean_text(o.get("text")?.as_str()?, 160)?;
                let kind = match o.get("kind").and_then(Value::as_str) {
                    Some("follow_up") => "follow_up",
                    _ => "continue",
                };
                Some(NextItem {
                    text,
                    kind: kind.to_string(),
                })
            })
            .collect::<Vec<_>>()
    });
    Ok(WeekNarration {
        projects,
        recurring_blockers,
        next_week,
    })
}

/// Apply a parsed weekly narration to a clone of `week`. Returns the updated
/// report, the number of projects rewritten (theme and/or outcomes), and the
/// number of bullets written. Projects the model omitted keep deterministic
/// text; an absent/empty blockers or next-week list keeps deterministic items.
fn apply_week_narration(
    week: &WeekReport,
    digest_projects: &[ProjectDigest],
    narration: &WeekNarration,
) -> (WeekReport, usize, usize) {
    let mut updated = week.clone();
    let mut rewritten = 0usize;
    let mut bullet_total = 0usize;
    let mut themes: Vec<String> = Vec::with_capacity(updated.projects.len());
    for (idx, p) in updated.projects.iter_mut().enumerate() {
        let narr = narration
            .projects
            .iter()
            .find(|n| n.project.eq_ignore_ascii_case(&p.project));
        let mut touched = false;
        let theme_line = match narr.and_then(|n| n.theme.as_ref()) {
            Some(theme) => {
                touched = true;
                format!("{}: {}", p.project, theme)
            }
            None => week.themes.get(idx).cloned().unwrap_or_else(|| {
                format!(
                    "{}: {} session(s), {} commit(s) across {} day(s)",
                    p.project, p.sessions, p.commits, p.days
                )
            }),
        };
        themes.push(theme_line);
        if let Some(n) = narr {
            if !n.bullets.is_empty() {
                if let Some(dp) = digest_projects
                    .iter()
                    .find(|d| d.name.eq_ignore_ascii_case(&p.project))
                {
                    let bullets_out = resolve_cited_bullets(&n.bullets, &dp.sessions);
                    if !bullets_out.is_empty() {
                        bullet_total += bullets_out.len();
                        p.outcomes = bullets_out;
                        touched = true;
                    }
                }
            }
        }
        if touched {
            rewritten += 1;
        }
    }
    updated.themes = themes;

    if let Some(list) = &narration.recurring_blockers {
        if !list.is_empty() {
            updated.recurring_blockers = list
                .iter()
                .map(|text| {
                    let days = week
                        .recurring_blockers
                        .iter()
                        .find(|b| b.text.eq_ignore_ascii_case(text))
                        .map(|b| b.days)
                        .unwrap_or(1);
                    RecurringBlocker {
                        text: text.clone(),
                        days,
                    }
                })
                .collect();
        }
    }
    if let Some(list) = &narration.next_week {
        if !list.is_empty() {
            updated.next_week = list.clone();
        }
    }
    (updated, rewritten, bullet_total)
}

/// LLM-compose the human-language weekly report from the week's collated facts
/// (one call). Rewrites `week.themes`, `week.projects[..].outcomes`,
/// `week.recurring_blockers`, `week.next_week` and `week.markdown` in place on
/// success; returns false (deterministic report untouched) when the provider is
/// not an LLM provider, lacks config, or fails.
pub async fn compose_week(
    cfg: &Config,
    week: &mut WeekReport,
    inputs: &[SessionInput],
    verbose: bool,
) -> bool {
    if !configured_provider_is_llm(cfg) {
        return false;
    }
    let (digest, projects) = build_week_digest(week, inputs);
    if projects.is_empty() {
        return false;
    }
    let llm = LlmSummarizer::from_config_verbose(cfg, verbose);
    llm.vintro();
    let session_total: usize = projects.iter().map(|p| p.sessions.len()).sum();
    llm.vlog(&format!(
        "compose: week {}→{}: {} project(s), {session_total} session(s) of facts for the weekly recap",
        week.range_start,
        week.range_end,
        projects.len()
    ));
    if let Some(reason) = llm.missing_config_reason() {
        llm.warn_once("config", &reason);
        llm.vlog(&format!("compose skipped: {reason} → deterministic report"));
        return false;
    }
    let budget = llm.compose_max_tokens();
    let started = Instant::now();
    let messages = week_compose_request_messages(&digest);
    let reply = match llm.chat_with_budget(&messages, budget).await {
        Ok(r) => r,
        Err(e) => {
            llm.vlog(&format!(
                "compose request failed in {:.2}s: {e} → deterministic report",
                started.elapsed().as_secs_f64()
            ));
            llm.warn_once("compose", &e.to_string());
            return false;
        }
    };
    let mut repaired = false;
    let parsed = match parse_week_narration(&reply) {
        Ok(v) => Ok(v),
        Err(_) => {
            repaired = true;
            llm.vlog("compose reply was not the expected weekly recap JSON → repair retry");
            let repair = week_repair_request_messages(&digest, &reply);
            match llm.chat_with_budget(&repair, budget).await {
                Ok(reply2) => parse_week_narration(&reply2)
                    .map_err(|_| anyhow!("invalid JSON reply after retry")),
                Err(e) => Err(e),
            }
        }
    };
    match parsed {
        Ok(narration) => {
            let (mut updated, rewritten, bullet_total) =
                apply_week_narration(week, &projects, &narration);
            if rewritten == 0 {
                llm.vlog(&format!(
                    "compose reply matched no known project in {:.2}s → deterministic report",
                    started.elapsed().as_secs_f64()
                ));
                llm.warn_once("compose", "compose reply matched no known project");
                return false;
            }
            updated.markdown = crate::report::weekly::render_week_plain(&updated);
            let kept = projects.len().saturating_sub(rewritten);
            if kept > 0 {
                llm.vlog(&format!(
                    "compose kept deterministic text for {kept} project(s)"
                ));
            }
            let after = if repaired { " (after repair)" } else { "" };
            llm.vlog(&format!(
                "compose ok{after} in {:.2}s ({} project(s), {bullet_total} bullet(s), human-language weekly recap)",
                started.elapsed().as_secs_f64(),
                rewritten
            ));
            *week = updated;
            true
        }
        Err(e) => {
            llm.vlog(&format!(
                "compose failed in {:.2}s: {e} → deterministic report",
                started.elapsed().as_secs_f64()
            ));
            llm.warn_once("compose", &e.to_string());
            false
        }
    }
}

struct StandupDigest {
    value: Value,
    yesterday: Vec<ProjectDigest>,
    today: Vec<ProjectDigest>,
}

fn build_standup_digest(
    report: &StandupReport,
    yesterday_inputs: &[SessionInput],
    today_inputs: &[SessionInput],
) -> StandupDigest {
    let tz = crate::util::parse_tz(&report.timezone).unwrap_or(chrono_tz::Tz::UTC);
    let y_names: Vec<String> = report
        .yesterday
        .projects
        .iter()
        .map(|p| p.project.clone())
        .collect();
    let t_names: Vec<String> = report
        .today
        .projects
        .iter()
        .map(|p| p.project.clone())
        .collect();
    let (y_json, yesterday) =
        digest_projects_for(&y_names, &report.yesterday.date, tz, yesterday_inputs);
    let (t_json, today) =
        digest_projects_for(&t_names, &report.today.date, tz, today_inputs);
    let blockers_json: Vec<Value> = report
        .blockers
        .iter()
        .map(|b| json!({ "project": b.project, "text": b.text }))
        .collect();
    let value = json!({
        "date": report.date,
        "timezone": report.timezone,
        "yesterday": { "date": report.yesterday.date, "projects": y_json },
        "today": { "date": report.today.date, "projects": t_json },
        "blockers": blockers_json,
    });
    StandupDigest {
        value,
        yesterday,
        today,
    }
}

fn standup_compose_request_messages(digest: &Value) -> Vec<Message> {
    vec![
        Message::new("system", STANDUP_SYSTEM_PROMPT),
        Message::new("user", digest.to_string()),
    ]
}

fn standup_repair_request_messages(digest: &Value, previous_reply: &str) -> Vec<Message> {
    let mut messages = standup_compose_request_messages(digest);
    messages.push(Message::new(
        "assistant",
        truncate_chars(previous_reply, 4000),
    ));
    messages.push(Message::new("user", STANDUP_REPAIR_PROMPT));
    messages
}

struct StandupBlockerReply {
    text: String,
    project: String,
    sessions: Vec<String>,
}

struct StandupNarration {
    yesterday: Vec<NarrationProject>,
    today: Vec<NarrationProject>,
    blockers: Option<Vec<StandupBlockerReply>>,
}

fn parse_standup_section(obj: &serde_json::Map<String, Value>, key: &str) -> Result<Vec<NarrationProject>> {
    let items = match obj.get(key) {
        None | Some(Value::Null) => return Ok(Vec::new()),
        Some(Value::Array(arr)) => arr,
        Some(_) => bail!("\"{key}\" was not an array"),
    };
    let mut out: Vec<NarrationProject> = Vec::new();
    for entry in items {
        let Some(p) = entry.as_object() else {
            continue;
        };
        let Some(name) = p
            .get("project")
            .and_then(Value::as_str)
            .map(|s| one_line(&redact_secrets(s)))
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let bullets = p
            .get("bullets")
            .and_then(Value::as_array)
            .map(|arr| parse_narration_bullets(arr))
            .unwrap_or_default();
        if bullets.is_empty() {
            continue;
        }
        out.push(NarrationProject {
            project: name,
            bullets,
        });
    }
    Ok(out)
}

/// Parse and validate a standup compose reply. Malformed JSON or a reply with
/// no usable section entry and no `blockers` array is an error (one repair
/// retry, then deterministic fallback). Invalid items are skipped leniently.
fn parse_standup_narration(content: &str) -> Result<StandupNarration> {
    let body = json_object_slice(content).ok_or_else(|| anyhow!("reply is not a JSON object"))?;
    let val: Value = serde_json::from_str(body)
        .map_err(|e| anyhow!("reply is not a valid standup JSON object: {e}"))?;
    let obj = val
        .as_object()
        .ok_or_else(|| anyhow!("reply is not a JSON object"))?;
    let yesterday = parse_standup_section(obj, "yesterday")?;
    let today = parse_standup_section(obj, "today")?;
    let blockers = match obj.get("blockers") {
        Some(Value::Array(arr)) => {
            let mut out: Vec<StandupBlockerReply> = Vec::new();
            for item in arr.iter().take(COMPOSE_MAX_STANDUP_BLOCKERS) {
                let Some(b) = item.as_object() else {
                    continue;
                };
                let Some(text) = b
                    .get("text")
                    .and_then(Value::as_str)
                    .and_then(|t| clean_text(t, 160))
                else {
                    continue;
                };
                let project = b
                    .get("project")
                    .and_then(Value::as_str)
                    .map(|p| one_line(&redact_secrets(p)))
                    .unwrap_or_default();
                let sessions = b
                    .get("sessions")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(|s| s.trim().to_string())
                            .filter(|s| !s.is_empty())
                            .collect()
                    })
                    .unwrap_or_default();
                out.push(StandupBlockerReply {
                    text,
                    project,
                    sessions,
                });
            }
            Some(out)
        }
        // Absent or non-array: keep deterministic blockers.
        _ => None,
    };
    if yesterday.is_empty() && today.is_empty() && blockers.is_none() {
        bail!("reply contained no usable standup recap");
    }
    Ok(StandupNarration {
        yesterday,
        today,
        blockers,
    })
}

fn apply_standup_section(
    section: &mut DaySection,
    digest_projects: &[ProjectDigest],
    narrations: &[NarrationProject],
) -> (usize, usize) {
    let mut rewritten = 0usize;
    let mut bullet_total = 0usize;
    for p in section.projects.iter_mut() {
        let Some(narr) = narrations
            .iter()
            .find(|n| n.project.eq_ignore_ascii_case(&p.project))
        else {
            continue;
        };
        let Some(dp) = digest_projects
            .iter()
            .find(|d| d.name.eq_ignore_ascii_case(&p.project))
        else {
            continue;
        };
        if narr.bullets.is_empty() || dp.sessions.is_empty() {
            continue;
        }
        let bullets_out = resolve_cited_bullets(&narr.bullets, &dp.sessions);
        if bullets_out.is_empty() {
            continue;
        }
        bullet_total += bullets_out.len();
        p.completed = bullets_out;
        p.in_progress.clear();
        p.loose_ends.clear();
        rewritten += 1;
    }
    (rewritten, bullet_total)
}

/// Apply a parsed standup narration to a clone of `report`. Returns the
/// updated report, the number of projects rewritten across both sections, the
/// number of bullets written, and whether the blockers list was rewritten.
fn apply_standup_narration(
    report: &StandupReport,
    digest: &StandupDigest,
    narration: &StandupNarration,
) -> (StandupReport, usize, usize, bool) {
    let mut updated = report.clone();
    let (y_rewritten, y_bullets) = apply_standup_section(
        &mut updated.yesterday,
        &digest.yesterday,
        &narration.yesterday,
    );
    let (t_rewritten, t_bullets) = apply_standup_section(
        &mut updated.today,
        &digest.today,
        &narration.today,
    );

    let mut blockers_rewritten = false;
    if let Some(list) = &narration.blockers {
        blockers_rewritten = true;
        let mut project_names: Vec<String> = Vec::new();
        for p in updated
            .yesterday
            .projects
            .iter()
            .chain(updated.today.projects.iter())
        {
            if !project_names.iter().any(|n| n.eq_ignore_ascii_case(&p.project)) {
                project_names.push(p.project.clone());
            }
        }
        let all_sessions: Vec<&DigestSession> = digest
            .yesterday
            .iter()
            .chain(digest.today.iter())
            .flat_map(|d| d.sessions.iter())
            .collect();
        let mut out: Vec<BlockerItem> = Vec::new();
        for b in list.iter().take(COMPOSE_MAX_STANDUP_BLOCKERS) {
            let project = project_names
                .iter()
                .find(|n| n.eq_ignore_ascii_case(&b.project))
                .cloned()
                .unwrap_or_else(|| "Unassigned".to_string());
            let candidates: Vec<&DigestSession> = digest
                .yesterday
                .iter()
                .chain(digest.today.iter())
                .filter(|d| d.name.eq_ignore_ascii_case(&project))
                .flat_map(|d| d.sessions.iter())
                .collect();
            let lookup_pool: &[&DigestSession] = if candidates.is_empty() {
                &all_sessions
            } else {
                &candidates
            };
            let mut refs: Vec<&DigestSession> = Vec::new();
            for cited in &b.sessions {
                if let Some(ds) = lookup_pool.iter().find(|d| d.short == *cited) {
                    if !refs.iter().any(|r| r.full == ds.full) {
                        refs.push(ds);
                    }
                }
            }
            if refs.is_empty() && !candidates.is_empty() {
                refs = candidates.clone();
            }
            let mut session_ids: Vec<String> = Vec::new();
            let mut event_ids: Vec<String> = Vec::new();
            for ds in refs {
                if !session_ids.contains(&ds.full) {
                    session_ids.push(ds.full.clone());
                }
                for ev in &ds.evidence {
                    if !event_ids.contains(ev) {
                        event_ids.push(ev.clone());
                    }
                }
            }
            out.push(BlockerItem {
                project,
                text: b.text.clone(),
                session_ids,
                event_ids,
            });
        }
        updated.blockers = out;
    }
    (
        updated,
        y_rewritten + t_rewritten,
        y_bullets + t_bullets,
        blockers_rewritten,
    )
}

/// LLM-compose the standup update from both days' collated facts (one call).
/// Rewrites the day sections' composed bullets and the blockers list in place
/// on success; returns false (deterministic report untouched) when the
/// provider is not an LLM provider, lacks config, or fails.
pub async fn compose_standup(
    cfg: &Config,
    report: &mut StandupReport,
    yesterday_inputs: &[SessionInput],
    today_inputs: &[SessionInput],
    verbose: bool,
) -> bool {
    if !configured_provider_is_llm(cfg) {
        return false;
    }
    let digest = build_standup_digest(report, yesterday_inputs, today_inputs);
    if digest.yesterday.is_empty() && digest.today.is_empty() {
        return false;
    }
    let llm = LlmSummarizer::from_config_verbose(cfg, verbose);
    llm.vintro();
    let y_sessions: usize = digest.yesterday.iter().map(|p| p.sessions.len()).sum();
    let t_sessions: usize = digest.today.iter().map(|p| p.sessions.len()).sum();
    llm.vlog(&format!(
        "compose: standup {}: yesterday {y_sessions} session(s), today {t_sessions} session(s) of facts for the standup recap",
        report.date
    ));
    if let Some(reason) = llm.missing_config_reason() {
        llm.warn_once("config", &reason);
        llm.vlog(&format!("compose skipped: {reason} → deterministic report"));
        return false;
    }
    let budget = llm.compose_max_tokens();
    let started = Instant::now();
    let messages = standup_compose_request_messages(&digest.value);
    let reply = match llm.chat_with_budget(&messages, budget).await {
        Ok(r) => r,
        Err(e) => {
            llm.vlog(&format!(
                "compose request failed in {:.2}s: {e} → deterministic report",
                started.elapsed().as_secs_f64()
            ));
            llm.warn_once("compose", &e.to_string());
            return false;
        }
    };
    let mut repaired = false;
    let parsed = match parse_standup_narration(&reply) {
        Ok(v) => Ok(v),
        Err(_) => {
            repaired = true;
            llm.vlog("compose reply was not the expected standup JSON → repair retry");
            let repair = standup_repair_request_messages(&digest.value, &reply);
            match llm.chat_with_budget(&repair, budget).await {
                Ok(reply2) => parse_standup_narration(&reply2)
                    .map_err(|_| anyhow!("invalid JSON reply after retry")),
                Err(e) => Err(e),
            }
        }
    };
    match parsed {
        Ok(narration) => {
            let (updated, rewritten_projects, bullet_total, blockers_rewritten) =
                apply_standup_narration(report, &digest, &narration);
            if rewritten_projects == 0 && !blockers_rewritten {
                llm.vlog(&format!(
                    "compose reply matched no known project in {:.2}s → deterministic report",
                    started.elapsed().as_secs_f64()
                ));
                llm.warn_once("compose", "compose reply matched no known project");
                return false;
            }
            let after = if repaired { " (after repair)" } else { "" };
            llm.vlog(&format!(
                "compose ok{after} in {:.2}s ({} project(s), {bullet_total} bullet(s), human-language standup)",
                started.elapsed().as_secs_f64(),
                rewritten_projects
            ));
            *report = updated;
            true
        }
        Err(e) => {
            llm.vlog(&format!(
                "compose failed in {:.2}s: {e} → deterministic report",
                started.elapsed().as_secs_f64()
            ));
            llm.warn_once("compose", &e.to_string());
            false
        }
    }
}

fn daily_session_id() -> String {
    let day = Utc::now().date_naive();
    let digest = sha256_hex(&format!("recap|{day}"));
    format!("ses_recap_{}", &digest[..16])
}

fn bullets_in_order(report: &DailyReport) -> Vec<&ReportBullet> {
    let mut out = Vec::new();
    for project in &report.projects {
        out.extend(project.completed.iter());
        out.extend(project.in_progress.iter());
        out.extend(project.loose_ends.iter());
    }
    out
}

fn bullets_in_order_mut(report: &mut DailyReport) -> Vec<&mut ReportBullet> {
    let mut out = Vec::new();
    for project in &mut report.projects {
        out.extend(project.completed.iter_mut());
        out.extend(project.in_progress.iter_mut());
        out.extend(project.loose_ends.iter_mut());
    }
    out
}

pub struct LlmSummarizer {
    provider: String,
    endpoint: String,
    model: String,
    api_key: Option<String>,
    session_id: String,
    warned: Mutex<HashSet<String>>,
    client: reqwest::Client,
    /// `--verbose`: log each LLM request/outcome to stderr.
    verbose: bool,
    intro_done: AtomicBool,
}

impl LlmSummarizer {
    fn build(
        provider: String,
        endpoint: String,
        model: String,
        api_key: Option<String>,
        verbose: bool,
    ) -> Self {
        LlmSummarizer {
            provider,
            endpoint,
            model,
            api_key,
            session_id: daily_session_id(),
            warned: Mutex::new(HashSet::new()),
            client: build_http_client(),
            verbose,
            intro_done: AtomicBool::new(false),
        }
    }

    /// Provider from `[summarizer]` without verbose activity logging.
    #[allow(dead_code)] // convenience wrapper; the CLI uses `from_config_verbose`
    pub fn from_config(cfg: &Config) -> Self {
        Self::from_config_verbose(cfg, false)
    }

    /// Provider from `[summarizer]`; with `verbose`, each LLM call and outcome
    /// is logged to stderr (prefixed `llm:`).
    pub fn from_config_verbose(cfg: &Config, verbose: bool) -> Self {
        let provider = cfg.summarizer.provider.trim().to_ascii_lowercase();
        let endpoint = if provider == "opencode-go" {
            opencode_go_base()
        } else {
            cfg.summarizer
                .endpoint
                .as_deref()
                .unwrap_or("")
                .trim()
                .trim_end_matches('/')
                .to_string()
        };
        let model = cfg
            .summarizer
            .model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| OPENCODE_GO_DEFAULT_MODEL.to_string());
        let api_key = resolve_api_key(cfg).map(|k| k.key);
        Self::build(provider, endpoint, model, api_key, verbose)
    }

    #[cfg(test)]
    fn for_test(provider: &str, endpoint: &str, model: &str, api_key: Option<&str>) -> Self {
        Self::build(
            provider.trim().to_ascii_lowercase(),
            endpoint.trim().trim_end_matches('/').to_string(),
            model.trim().to_string(),
            api_key.map(str::to_string),
            false,
        )
    }

    fn warn_once(&self, key: &str, msg: &str) {
        if let Ok(mut seen) = self.warned.lock() {
            if seen.insert(key.to_string()) {
                eprintln!("warning: llm: {msg} — using deterministic text");
            }
        }
    }

    /// `--verbose` activity line (stderr, never stdout so reports stay pipeable).
    fn vlog(&self, msg: &str) {
        if self.verbose {
            eprintln!("llm: {msg}");
        }
    }

    /// One-time verbose header describing what provider/model is called.
    fn vintro(&self) {
        if !self.verbose || self.intro_done.swap(true, Ordering::Relaxed) {
            return;
        }
        let reasoning = if self.provider == "opencode-go" {
            " · reasoning off"
        } else {
            ""
        };
        eprintln!(
            "llm: provider {} · model {} · endpoint {}{}",
            self.provider, self.model, self.endpoint, reasoning
        );
    }

    fn missing_config_reason(&self) -> Option<String> {
        if self.provider == "opencode-go" {
            if self.api_key.is_none() {
                return Some("no API key configured (run `recap llm connect`)".to_string());
            }
            None
        } else if self.endpoint.is_empty() {
            Some("no endpoint configured for the local summarizer".to_string())
        } else {
            None
        }
    }

    fn chat_body(
        &self,
        messages: &[Message],
        max_tokens: u32,
        reasoning_effort: Option<&'static str>,
    ) -> Result<Value> {
        let body = ChatRequest {
            model: &self.model,
            messages,
            temperature: 0.2,
            max_tokens,
            stream: false,
            reasoning_effort,
        };
        serde_json::to_value(&body).map_err(|e| anyhow!("failed to encode chat request: {e}"))
    }

    /// Output budget for compose calls (daily, weekly, standup).
    fn compose_max_tokens(&self) -> u32 {
        if self.provider == "opencode-go" {
            GO_COMPOSE_MAX_TOKENS
        } else {
            LOCAL_COMPOSE_MAX_TOKENS
        }
    }

    async fn chat(&self, messages: &[Message]) -> Result<String> {
        let max_tokens = if self.provider == "opencode-go" {
            GO_CHAT_MAX_TOKENS
        } else {
            LOCAL_CHAT_MAX_TOKENS
        };
        self.chat_with_budget(messages, max_tokens).await
    }

    async fn chat_with_budget(&self, messages: &[Message], max_tokens: u32) -> Result<String> {
        let is_go = self.provider == "opencode-go";
        let mut reasoning_effort = if is_go { Some("none") } else { None };
        let url = chat_url(&self.endpoint);
        let mut body = self.chat_body(messages, max_tokens, reasoning_effort)?;
        let text = match request_text(
            &self.client,
            reqwest::Method::POST,
            &url,
            self.api_key.as_deref(),
            Some(&self.session_id),
            Some(&body),
        )
        .await
        {
            Ok(text) => text,
            Err(e) => {
                // If an OpenAI-compatible gateway rejects the `reasoning_effort`
                // field itself, retry once without it.
                let msg = e.to_string();
                if reasoning_effort.is_some()
                    && msg.contains("HTTP 400")
                    && msg.to_ascii_lowercase().contains("reasoning")
                {
                    reasoning_effort = None;
                    body = self.chat_body(messages, max_tokens, reasoning_effort)?;
                    request_text(
                        &self.client,
                        reqwest::Method::POST,
                        &url,
                        self.api_key.as_deref(),
                        Some(&self.session_id),
                        Some(&body),
                    )
                    .await?
                } else {
                    return Err(e);
                }
            }
        };
        let value: Value = serde_json::from_str(&text)
            .map_err(|_| anyhow!("response missing choices[0].message.content"))?;
        if let Some(u) = parse_chat_usage(&value) {
            self.vlog(&format!("tokens: {}", format_token_usage(&u)));
        }
        let content = value
            .pointer("/choices/0/message/content")
            .and_then(|c| c.as_str())
            .map(str::trim)
            .filter(|c| !c.is_empty());
        match content {
            Some(c) => Ok(c.to_string()),
            None => {
                // Surface an informative hint when the model stopped on the token
                // limit (e.g. a reasoning model with no visible content left).
                let finish = value
                    .pointer("/choices/0/finish_reason")
                    .and_then(|f| f.as_str())
                    .unwrap_or("");
                if !finish.is_empty() && finish != "stop" {
                    bail!("response missing choices[0].message.content (finish_reason={finish})");
                }
                bail!("response missing choices[0].message.content")
            }
        }
    }
}

#[async_trait]
impl Summarizer for LlmSummarizer {
    async fn summarize_session(&self, input: SessionInput) -> Result<SessionSummary> {
        // Per-session summaries stay deterministic (the LLM's leverage is the
        // collated, human-language daily recap in `compose_report` below, which
        // sees all sessions of the day at once).
        let project = input
            .session
            .summary
            .as_ref()
            .map(|s| s.project.trim().to_string())
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| "Unassigned".to_string());
        Ok(summarize_session_rule(&input.session, &input.events, &project))
    }

    /// M5 core: hand the model every session's collated facts for the day and
    /// let it write the recap in human language (one call), replacing the
    /// deterministic bullets per project while keeping evidence ids attached.
    /// Any failure (no key, HTTP error, unusable JSON twice) leaves the
    /// deterministic report untouched.
    async fn compose_report(&self, report: &mut DailyReport, inputs: &[SessionInput]) -> Result<bool> {
        let (digest, projects) = build_digest(report, inputs);
        if projects.is_empty() {
            return Ok(false);
        }
        self.vintro();
        let session_total: usize = projects.iter().map(|p| p.sessions.len()).sum();
        self.vlog(&format!(
            "compose: {} project(s), {session_total} session(s) of facts for the daily recap",
            projects.len()
        ));
        if let Some(reason) = self.missing_config_reason() {
            self.warn_once("config", &reason);
            self.vlog(&format!("compose skipped: {reason} → deterministic report"));
            return Ok(false);
        }
        let started = Instant::now();
        let budget = self.compose_max_tokens();
        let messages = compose_request_messages(&digest);
        let reply = match self.chat_with_budget(&messages, budget).await {
            Ok(r) => r,
            Err(e) => {
                self.vlog(&format!(
                    "compose request failed in {:.2}s: {e} → deterministic report",
                    started.elapsed().as_secs_f64()
                ));
                self.warn_once("compose", &e.to_string());
                return Ok(false);
            }
        };
        let mut repaired = false;
        let parsed = match parse_narration(&reply) {
            Ok(v) => Ok(v),
            Err(_) => {
                repaired = true;
                self.vlog("compose reply was not the expected recap JSON → repair retry");
                let repair = compose_repair_request_messages(&digest, &reply);
                match self.chat_with_budget(&repair, budget).await {
                    Ok(reply2) => parse_narration(&reply2)
                        .map_err(|_| anyhow!("invalid JSON reply after retry")),
                    Err(e) => Err(e),
                }
            }
        };
        match parsed {
            Ok(narration) => {
                let (rewritten, bullet_total) = apply_narration(report, &projects, narration);
                if rewritten == 0 {
                    self.vlog(&format!(
                        "compose reply matched no known project in {:.2}s → deterministic report",
                        started.elapsed().as_secs_f64()
                    ));
                    self.warn_once("compose", "compose reply matched no known project");
                    return Ok(false);
                }
                report.markdown = crate::report::daily::render_plain(report);
                let kept = projects.len().saturating_sub(rewritten);
                if kept > 0 {
                    self.vlog(&format!(
                        "compose kept deterministic bullets for {kept} project(s)"
                    ));
                }
                let after = if repaired { " (after repair)" } else { "" };
                self.vlog(&format!(
                    "compose ok{after} in {:.2}s ({} project(s), {bullet_total} bullet(s), human-language recap)",
                    started.elapsed().as_secs_f64(),
                    rewritten
                ));
                Ok(true)
            }
            Err(e) => {
                self.vlog(&format!(
                    "compose failed in {:.2}s: {e} → deterministic report",
                    started.elapsed().as_secs_f64()
                ));
                self.warn_once("compose", &e.to_string());
                Ok(false)
            }
        }
    }
    async fn summarize_report(&self, input: ReportInput) -> Result<String> {
        let mut report =
            crate::report::daily::build_daily_report(&input.date, &input.timezone, &input.sessions);
        let _ = self.compose_report(&mut report, &input.sessions).await;
        Ok(report.markdown)
    }

    async fn phrase_report(&self, report: &mut DailyReport) -> Result<bool> {
        let count = bullets_in_order(report).len();
        if count == 0 {
            return Ok(false);
        }
        self.vintro();
        self.vlog(&format!("report phrasing {count} bullet(s)"));
        if let Some(reason) = self.missing_config_reason() {
            self.warn_once("config", &reason);
            self.vlog(&format!("report skipped: {reason} → deterministic"));
            return Ok(false);
        }
        let limit = count.min(40);
        let texts: Vec<String> = bullets_in_order(report)
            .into_iter()
            .take(limit)
            .map(|b| b.text.clone())
            .collect();

        let started = Instant::now();
        let messages = report_request_messages(&texts);
        let reply = match self.chat(&messages).await {
            Ok(r) => r,
            Err(e) => {
                self.vlog(&format!(
                    "report request failed in {:.2}s: {e} → deterministic fallback",
                    started.elapsed().as_secs_f64()
                ));
                self.warn_once("report", &e.to_string());
                return Ok(false);
            }
        };
        let mut repaired = false;
        let new_texts = match parse_report_rephrase(&reply, limit) {
            Ok(v) => v,
            Err(_) => {
                repaired = true;
                self.vlog("report reply was not valid JSON → repair retry");
                let repair = report_repair_request_messages(&texts, &reply);
                match self.chat(&repair).await {
                    Ok(reply2) => match parse_report_rephrase(&reply2, limit) {
                        Ok(v) => v,
                        Err(_) => {
                            self.vlog(&format!(
                                "report failed in {:.2}s: invalid JSON reply after retry → deterministic fallback",
                                started.elapsed().as_secs_f64()
                            ));
                            self.warn_once("report", "invalid JSON reply after retry");
                            return Ok(false);
                        }
                    },
                    Err(e) => {
                        self.vlog(&format!(
                            "report repair request failed in {:.2}s: {e} → deterministic fallback",
                            started.elapsed().as_secs_f64()
                        ));
                        self.warn_once("report", &e.to_string());
                        return Ok(false);
                    }
                }
            }
        };

        for (bullet, text) in bullets_in_order_mut(report)
            .into_iter()
            .take(limit)
            .zip(new_texts.iter())
        {
            bullet.text = truncate_words(text, 180);
        }
        report.markdown = crate::report::daily::render_plain(report);
        let after = if repaired { " (after repair)" } else { "" };
        self.vlog(&format!(
            "report ok{after} in {:.2}s ({limit}/{count} bullets rephrased)",
            started.elapsed().as_secs_f64()
        ));
        Ok(true)
    }
}

// ---------------------------------------------------------------------------
// Tests: local mock TCP server (no real network), parsing, key handling
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{Event, ProjectReport, Session};
    use std::collections::{HashMap, VecDeque};
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, MutexGuard, OnceLock};

    // ---- test environment isolation -------------------------------------

    fn env_lock() -> MutexGuard<'static, ()> {
        static LOCK: OnceLock<std::sync::Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    /// Restores process environment variables when dropped.
    struct EnvRestore {
        saved: Vec<(String, Option<String>)>,
    }

    impl EnvRestore {
        fn new() -> Self {
            EnvRestore { saved: Vec::new() }
        }

        fn remember(&mut self, key: &str) {
            if !self.saved.iter().any(|(k, _)| k == key) {
                self.saved.push((key.to_string(), std::env::var(key).ok()));
            }
        }

        fn set(&mut self, key: &str, value: &str) {
            self.remember(key);
            std::env::set_var(key, value);
        }

        fn unset(&mut self, key: &str) {
            self.remember(key);
            std::env::remove_var(key);
        }
    }

    impl Drop for EnvRestore {
        fn drop(&mut self) {
            for (key, value) in self.saved.drain(..) {
                match value {
                    Some(v) => std::env::set_var(&key, v),
                    None => std::env::remove_var(&key),
                }
            }
        }
    }

    // ---- mock server -----------------------------------------------------

    #[derive(Debug, Clone)]
    struct Recorded {
        method: String,
        path: String,
        headers: HashMap<String, String>,
        body: String,
    }

    #[derive(Debug, Clone)]
    struct MockResponse {
        status: u16,
        body: String,
    }

    fn json_response(status: u16, body: &str) -> MockResponse {
        MockResponse {
            status,
            body: body.to_string(),
        }
    }

    fn chat_ok(content: &str) -> MockResponse {
        let body = json!({
            "id": "chatcmpl-test",
            "object": "chat.completion",
            "choices": [{
                "index": 0,
                "message": { "role": "assistant", "content": content },
                "finish_reason": "stop"
            }]
        })
        .to_string();
        MockResponse { status: 200, body }
    }

    fn find_header_end(buf: &[u8]) -> Option<usize> {
        buf.windows(4).position(|w| w == b"\r\n\r\n")
    }

    fn read_request(stream: &mut TcpStream) -> Option<Recorded> {
        let mut buf: Vec<u8> = Vec::new();
        let mut tmp = [0u8; 4096];
        let header_end = loop {
            if let Some(pos) = find_header_end(&buf) {
                break pos;
            }
            match stream.read(&mut tmp) {
                Ok(0) => return None,
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                Err(_) => return None,
            }
        };
        let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
        let mut lines = head.split("\r\n");
        let request_line = lines.next().unwrap_or("");
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or("").to_string();
        let path = parts.next().unwrap_or("").to_string();
        let mut headers = HashMap::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }
        let content_length: usize = headers
            .get("content-length")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let body_start = header_end + 4;
        while buf.len() < body_start + content_length {
            match stream.read(&mut tmp) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&tmp[..n]),
                Err(_) => break,
            }
        }
        let body_end = (body_start + content_length).min(buf.len());
        let body = String::from_utf8_lossy(&buf[body_start..body_end]).to_string();
        Some(Recorded {
            method,
            path,
            headers,
            body,
        })
    }

    struct MockServer {
        port: u16,
        recorded: Arc<Mutex<Vec<Recorded>>>,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl MockServer {
        fn start(responses: Vec<MockResponse>) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
            let port = listener.local_addr().expect("mock addr").port();
            listener.set_nonblocking(true).expect("nonblocking listener");
            let recorded = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let queue: Arc<Mutex<VecDeque<MockResponse>>> =
                Arc::new(Mutex::new(VecDeque::from(responses)));
            let recorded_thread = Arc::clone(&recorded);
            let stop_thread = Arc::clone(&stop);
            let handle = std::thread::spawn(move || loop {
                if stop_thread.load(Ordering::SeqCst) {
                    break;
                }
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                        if let Some(req) = read_request(&mut stream) {
                            recorded_thread.lock().unwrap().push(req);
                        }
                        let response = queue.lock().unwrap().pop_front().unwrap_or_else(|| {
                            json_response(500, r#"{"error":{"message":"unexpected request"}}"#)
                        });
                        let reason = match response.status {
                            200 => "OK",
                            401 => "Unauthorized",
                            403 => "Forbidden",
                            429 => "Too Many Requests",
                            500 => "Internal Server Error",
                            _ => "Error",
                        };
                        let wire = format!(
                            "HTTP/1.1 {} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            response.status,
                            reason,
                            response.body.len(),
                            response.body
                        );
                        let _ = stream.write_all(wire.as_bytes());
                        let _ = stream.flush();
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            });
            MockServer {
                port,
                recorded,
                stop,
                handle: Some(handle),
            }
        }

        /// Base URL shaped like the Go endpoint: `http://127.0.0.1:PORT/openai/v1`.
        fn url(&self) -> String {
            format!("http://127.0.0.1:{}/openai/v1", self.port)
        }

        fn requests(&self) -> Vec<Recorded> {
            self.recorded.lock().unwrap().clone()
        }
    }

    impl Drop for MockServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    // ---- sample inputs ---------------------------------------------------

    fn test_summarizer(server: &MockServer, model: &str) -> LlmSummarizer {
        LlmSummarizer::for_test("opencode-go", &server.url(), model, Some("test-key"))
    }

    fn event(id: &str, kind: &str, title: &str, payload: Value) -> Event {
        Event {
            id: id.to_string(),
            source: "test".to_string(),
            kind: kind.to_string(),
            started_at: "2026-12-25T02:00:00Z".to_string(),
            ended_at: None,
            project_id: Some("proj_1".to_string()),
            title: Some(title.to_string()),
            payload_json: payload.to_string(),
            confidence: 1.0,
            created_at: "2026-12-25T02:00:00Z".to_string(),
        }
    }

    fn session(id: &str, summary: SessionSummary) -> Session {
        Session {
            id: id.to_string(),
            started_at: "2026-12-25T02:00:00Z".to_string(),
            ended_at: "2026-12-25T03:00:00Z".to_string(),
            project_id: Some("proj_1".to_string()),
            summary: Some(summary),
            created_at: "2026-12-25T02:00:00Z".to_string(),
            event_ids: Vec::new(),
        }
    }

    #[allow(dead_code)]
    fn sample_session_input() -> SessionInput {
        let summary = SessionSummary {
            project: "billing-api".to_string(),
            ..Default::default()
        };
        let events = vec![
            event(
                "evt_prompt_1",
                "prompt",
                "Fix login timeout bug",
                json!({"payload_marker_xyz": "raw payload secret marker", "text": "raw prompt text marker"}),
            ),
            event(
                "evt_file_1",
                "file_write",
                "/repo/src/auth.rs",
                json!({"file_path": "/repo/src/auth.rs"}),
            ),
            event(
                "evt_cmd_1",
                "command",
                "cargo test",
                json!({"command": "cargo test"}),
            ),
            event("evt_err_1", "tool_error", "tests failed", json!({"error": "tests failed"})),
        ];
        SessionInput {
            session: session("ses_aaaaaaaa1111", summary),
            events,
        }
    }

    fn report_session_inputs() -> Vec<SessionInput> {
        let billing_summary = SessionSummary {
            goal: "Fix login timeout".to_string(),
            outcome: "Committed 1: Handle session expiry".to_string(),
            project: "billing-api".to_string(),
            open_questions: vec!["Should retries use backoff?".to_string()],
            ..Default::default()
        };
        let billing = SessionInput {
            session: session("ses_aaaaaaaa1111", billing_summary),
            events: vec![
                event(
                    "evt_a1",
                    "prompt",
                    "Fix login timeout",
                    json!({"payload_marker_report": "not sent"}),
                ),
                event(
                    "evt_a2",
                    "git_commit",
                    "Handle session expiry in auth",
                    json!({}),
                ),
                event(
                    "evt_a3",
                    "file_write",
                    "/repo/src/auth.rs",
                    json!({"file_path": "/repo/src/auth.rs"}),
                ),
            ],
        };
        let web_summary = SessionSummary {
            goal: "Refactor nav bar".to_string(),
            project: "web-app".to_string(),
            ..Default::default()
        };
        let web = SessionInput {
            session: session("ses_bbbbbbbb2222", web_summary),
            events: vec![
                event("evt_b1", "prompt", "Refactor nav bar", json!({})),
                event(
                    "evt_b2",
                    "file_write",
                    "/repo/web/nav.rs",
                    json!({"file_path": "/repo/web/nav.rs"}),
                ),
            ],
        };
        vec![billing, web]
    }

    // ---- digest fields for discussion-only sessions -----------------------

    fn discussion_input(events: Vec<Event>) -> SessionInput {
        let summary = SessionSummary {
            goal: "Should we add config for retries?".to_string(),
            outcome: "Config is more flexible.".to_string(),
            project: "billing-api".to_string(),
            ..Default::default()
        };
        SessionInput {
            session: session("ses_dd0000001111", summary),
            events,
        }
    }

    #[test]
    fn digest_marks_discussion_only_and_carries_prompts_and_last_reply() {
        let input = discussion_input(vec![
            event("evt_p1", "prompt", "Should we add config for retries?", json!({})),
            event(
                "evt_sub",
                "prompt",
                "subagent task prompt",
                json!({"is_subagent": true}),
            ),
            event("evt_r1", "assistant_text", "Config is more flexible.", json!({})),
            event("evt_p2", "prompt", "let's go with config", json!({})),
            event(
                "evt_r2",
                "assistant_text",
                "Done — plan updated.\nSecond line",
                json!({}),
            ),
        ]);
        let digest = session_digest(&input, chrono_tz::Tz::UTC);
        assert_eq!(digest["discussion_only"], true);
        assert_eq!(
            digest["prompts"],
            json!(["Should we add config for retries?", "let's go with config"])
        );
        assert_eq!(digest["last_reply"], "Done — plan updated. Second line");
        assert_eq!(digest["commit_count"], 0);
        // Existing fields stay intact.
        assert_eq!(digest["outcome"], "Config is more flexible.");
    }

    #[test]
    fn digest_prompts_redact_dedupe_and_skip_subagent_and_empty() {
        let input = discussion_input(vec![
            event(
                "evt_p1",
                "prompt",
                "Use API_KEY=supersecretvalue123 for the call",
                json!({}),
            ),
            event("evt_p2", "prompt", "   ", json!({})),
            event("evt_p3", "prompt", "Use API_KEY=supersecretvalue123 for the call", json!({})),
            event(
                "evt_sub",
                "prompt",
                "subagent secret question",
                json!({"is_subagent": true}),
            ),
            event("evt_p4", "prompt", "use config instead", json!({})),
        ]);
        let digest = session_digest(&input, chrono_tz::Tz::UTC);
        let prompts = digest["prompts"].as_array().unwrap();
        assert_eq!(prompts.len(), 2, "{prompts:?}");
        let first = prompts[0].as_str().unwrap();
        assert!(!first.contains("supersecretvalue123"), "{first}");
        assert!(first.contains("[REDACTED]"), "{first}");
        assert_eq!(prompts[1], "use config instead");
        // No assistant reply in this session.
        assert_eq!(digest["last_reply"], "");
        assert_eq!(digest["discussion_only"], true);
    }

    #[test]
    fn digest_prompts_cap_keeps_first_and_last_three() {
        let input = discussion_input(vec![
            event("evt_p1", "prompt", "First ask", json!({})),
            event("evt_p2", "prompt", "Second ask", json!({})),
            event("evt_p3", "prompt", "Third ask", json!({})),
            event("evt_p4", "prompt", "Fourth ask", json!({})),
            event("evt_p5", "prompt", "Fifth ask", json!({})),
            event("evt_p6", "prompt", "Sixth ask", json!({})),
        ]);
        let digest = session_digest(&input, chrono_tz::Tz::UTC);
        assert_eq!(
            digest["prompts"],
            json!(["First ask", "Fourth ask", "Fifth ask", "Sixth ask"])
        );
        // A long prompt is bounded to 160 chars (with an ellipsis when cut).
        let long_prompt = "word ".repeat(80);
        let input = discussion_input(vec![event("evt_l", "prompt", long_prompt.trim(), json!({}))]);
        let digest = session_digest(&input, chrono_tz::Tz::UTC);
        let p = digest["prompts"][0].as_str().unwrap();
        assert_eq!(p.chars().count(), 160, "{p}");
        assert!(p.ends_with('…'), "{p}");
    }

    #[test]
    fn digest_last_reply_is_capped_and_redacted() {
        let long_reply = format!("sk-abcdefghijklmnopqrstuvwxyz123456 {}", "word ".repeat(120));
        let input = discussion_input(vec![
            event("evt_p1", "prompt", "Explain", json!({})),
            event("evt_r1", "assistant_text", &long_reply, json!({})),
        ]);
        let digest = session_digest(&input, chrono_tz::Tz::UTC);
        let reply = digest["last_reply"].as_str().unwrap();
        assert_eq!(reply.chars().count(), 400, "{reply}");
        assert!(!reply.contains("sk-abcdefghijklmnopqrstuvwxyz123456"), "{reply}");
        assert!(reply.starts_with("[REDACTED]"), "{reply}");
    }

    #[test]
    fn digest_commit_and_write_sessions_are_not_discussion_only() {
        let commit_input = SessionInput {
            session: session(
                "ses_cc0000001111",
                SessionSummary {
                    project: "billing-api".to_string(),
                    ..Default::default()
                },
            ),
            events: vec![
                event("evt_p1", "prompt", "Fix login", json!({})),
                event("evt_c1", "git_commit", "fix: login", json!({})),
            ],
        };
        let digest = session_digest(&commit_input, chrono_tz::Tz::UTC);
        assert_eq!(digest["discussion_only"], false);
        // Prompt excerpts are still included for work sessions.
        assert_eq!(digest["prompts"], json!(["Fix login"]));

        for work in [
            event("evt_w", "file_write", "/repo/src/a.rs", json!({"file_path": "/repo/src/a.rs"})),
            event("evt_w", "git_status", "Uncommitted changes", json!({})),
            event("evt_w", "gitlab_push", "pushed to acme/repo:main", json!({})),
        ] {
            let input = SessionInput {
                session: session("ses_ww00001111", SessionSummary::default()),
                events: vec![event("evt_p1", "prompt", "Do the work", json!({})), work],
            };
            let digest = session_digest(&input, chrono_tz::Tz::UTC);
            assert_eq!(digest["discussion_only"], false);
        }

        // Reads, commands and assistant replies alone stay discussion-only.
        let read_only = SessionInput {
            session: session("ses_rr00001111", SessionSummary::default()),
            events: vec![
                event("evt_p1", "prompt", "How does it work?", json!({})),
                event("evt_f1", "file_read", "/repo/src/a.rs", json!({"file_path": "/repo/src/a.rs"})),
                event("evt_cmd", "command", "rg foo", json!({"command": "rg foo"})),
                event("evt_r1", "assistant_text", "It works like this.", json!({})),
            ],
        };
        let digest = session_digest(&read_only, chrono_tz::Tz::UTC);
        assert_eq!(digest["discussion_only"], true);
    }

    #[test]
    fn compose_prompts_require_discussion_only_and_decision_coverage() {
        for prompt in [COMPOSE_SYSTEM_PROMPT, WEEK_SYSTEM_PROMPT, STANDUP_SYSTEM_PROMPT] {
            assert!(prompt.contains("\"discussion_only\": true"), "{prompt}");
            assert!(prompt.contains("\"prompts\""), "{prompt}");
            assert!(prompt.contains("\"last_reply\""), "{prompt}");
            assert!(prompt.contains("Never drop them"), "{prompt}");
            assert!(prompt.contains("Decided to"), "{prompt}");
        }
    }

    // ---- constants / labels / endpoints ---------------------------------

    #[test]
    fn key_source_labels_match_contract() {
        assert_eq!(
            KeySource::Env("OPENCODE_API_KEY".to_string()).label(),
            "env OPENCODE_API_KEY"
        );
        assert_eq!(
            KeySource::Keychain.label(),
            "macOS Keychain (service recap-opencode-go)"
        );
        assert_eq!(
            KeySource::KeyFile.label(),
            "key file ~/.config/recap/opencode-go.key"
        );
        assert_eq!(OPENCODE_GO_DEFAULT_MODEL, "deepseek-v4.1-flash");
    }

    #[test]
    fn endpoint_urls_strip_openai_v1_for_root() {
        for base in [
            "https://opencode.ai/inference/go/openai/v1",
            "https://opencode.ai/inference/go/openai/v1/",
            "https://opencode.ai/inference/go",
            "https://opencode.ai/inference/go/",
        ] {
            assert_eq!(
                models_url(base),
                "https://opencode.ai/inference/go/v1/models"
            );
            assert_eq!(
                usage_url(base),
                "https://opencode.ai/inference/go/v1/usage"
            );
        }
        assert_eq!(
            chat_url("https://opencode.ai/inference/go/openai/v1"),
            "https://opencode.ai/inference/go/openai/v1/chat/completions"
        );
        assert_eq!(
            chat_url("https://opencode.ai/inference/go/openai/v1/"),
            "https://opencode.ai/inference/go/openai/v1/chat/completions"
        );
        assert_eq!(
            chat_url("https://opencode.ai/inference/go"),
            "https://opencode.ai/inference/go/chat/completions"
        );
        assert_eq!(
            chat_url("http://127.0.0.1:9999/openai/v1"),
            "http://127.0.0.1:9999/openai/v1/chat/completions"
        );
        assert_eq!(
            models_url("http://127.0.0.1:9999/openai/v1"),
            "http://127.0.0.1:9999/v1/models"
        );
        assert_eq!(
            usage_url("http://127.0.0.1:9999/openai/v1/"),
            "http://127.0.0.1:9999/v1/usage"
        );
    }

    #[test]
    fn opencode_go_base_env_override() {
        let _lock = env_lock();
        let mut env = EnvRestore::new();
        env.set("RECAP_OPENCODE_GO_BASE", "  http://127.0.0.1:9999/openai/v1/  ");
        assert_eq!(opencode_go_base(), "http://127.0.0.1:9999/openai/v1");
        env.set("RECAP_OPENCODE_GO_BASE", "   ");
        assert_eq!(opencode_go_base(), OPENCODE_GO_DEFAULT_ENDPOINT);
        env.unset("RECAP_OPENCODE_GO_BASE");
        assert_eq!(opencode_go_base(), OPENCODE_GO_DEFAULT_ENDPOINT);
    }

    // ---- from_config ------------------------------------------------------

    #[test]
    fn from_config_defaults_model_and_trims_local_endpoint() {
        let mut cfg = Config::default();
        cfg.summarizer.provider = " Local ".to_string();
        cfg.summarizer.endpoint = Some(" http://127.0.0.1:11434/v1/ ".to_string());
        cfg.summarizer.model = None;
        let s = LlmSummarizer::from_config(&cfg);
        assert_eq!(s.provider, "local");
        assert_eq!(s.endpoint, "http://127.0.0.1:11434/v1");
        assert_eq!(s.model, OPENCODE_GO_DEFAULT_MODEL);
        assert!(s.api_key.is_none());
        assert!(s.session_id.starts_with("ses_recap_"));
        assert_eq!(s.session_id.len(), "ses_recap_".len() + 16);
        assert!(s.missing_config_reason().is_none());

        cfg.summarizer.model = Some("   ".to_string());
        assert_eq!(
            LlmSummarizer::from_config(&cfg).model,
            OPENCODE_GO_DEFAULT_MODEL
        );

        cfg.summarizer.model = Some(" other-model ".to_string());
        assert_eq!(LlmSummarizer::from_config(&cfg).model, "other-model");

        cfg.summarizer.endpoint = None;
        let s = LlmSummarizer::from_config(&cfg);
        assert_eq!(s.endpoint, "");
        assert_eq!(
            s.missing_config_reason().as_deref(),
            Some("no endpoint configured for the local summarizer")
        );
    }

    #[test]
    fn from_config_opencode_go_uses_base_override_and_stored_key() {
        let _lock = env_lock();
        let tmp = tempfile::tempdir().unwrap();
        let mut env = EnvRestore::new();
        env.set("RECAP_KEYCHAIN_DISABLE", "1");
        env.set("RECAP_CONFIG_DIR", tmp.path().to_str().unwrap());
        env.set("RECAP_OPENCODE_GO_BASE", "http://127.0.0.1:9999/openai/v1/");
        env.unset("OPENCODE_API_KEY");

        let mut cfg = Config::default();
        cfg.summarizer.provider = "opencode-go".to_string();
        cfg.summarizer.endpoint = Some("https://ignored.example/v1".to_string());
        cfg.summarizer.model = None;

        let s = LlmSummarizer::from_config(&cfg);
        assert_eq!(s.endpoint, "http://127.0.0.1:9999/openai/v1");
        assert_eq!(s.model, OPENCODE_GO_DEFAULT_MODEL);
        assert!(s.api_key.is_none());
        assert_eq!(
            s.missing_config_reason().as_deref(),
            Some("no API key configured (run `recap llm connect`)")
        );

        store_opencode_go_key("oc_sk_stored_key").unwrap();
        let s = LlmSummarizer::from_config(&cfg);
        assert_eq!(s.api_key.as_deref(), Some("oc_sk_stored_key"));
        assert!(s.missing_config_reason().is_none());
    }

    // ---- key file store / resolve / delete --------------------------------

    #[test]
    fn key_file_store_resolve_delete_flow() {
        let _lock = env_lock();
        let tmp = tempfile::tempdir().unwrap();
        let mut env = EnvRestore::new();
        env.set("RECAP_KEYCHAIN_DISABLE", "1");
        env.set("RECAP_CONFIG_DIR", tmp.path().to_str().unwrap());
        env.unset("RECAP_TEST_GO_KEY_A");
        env.unset("OPENCODE_API_KEY");

        assert!(store_opencode_go_key("   ").is_err());

        let source = store_opencode_go_key("  oc_sk_test_key_12345  ").unwrap();
        assert_eq!(source, KeySource::KeyFile);
        let path = config_dir().join("opencode-go.key");
        assert!(path.is_file());
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "oc_sk_test_key_12345"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "key file must be 0600");
        }

        let mut cfg = Config::default();
        cfg.summarizer.provider = "opencode-go".to_string();
        cfg.summarizer.api_key_env = Some("RECAP_TEST_GO_KEY_A".to_string());

        let info = resolve_api_key(&cfg).expect("key file resolves");
        assert_eq!(info.key, "oc_sk_test_key_12345");
        assert_eq!(info.source, KeySource::KeyFile);

        // Environment variable takes precedence over the key file.
        env.set("RECAP_TEST_GO_KEY_A", "oc_sk_env_key");
        let info = resolve_api_key(&cfg).expect("env resolves");
        assert_eq!(info.key, "oc_sk_env_key");
        assert_eq!(info.source, KeySource::Env("RECAP_TEST_GO_KEY_A".to_string()));
        env.unset("RECAP_TEST_GO_KEY_A");
        assert_eq!(resolve_api_key(&cfg).unwrap().source, KeySource::KeyFile);

        // The local provider never reads the Go key file or default Go env var.
        let mut local = cfg.clone();
        local.summarizer.provider = "local".to_string();
        local.summarizer.api_key_env = None;
        assert!(resolve_api_key(&local).is_none());

        // opencode-go without api_key_env falls back to OPENCODE_API_KEY.
        let mut go_default_env = cfg.clone();
        go_default_env.summarizer.api_key_env = None;
        assert_eq!(
            resolve_api_key(&go_default_env).unwrap().source,
            KeySource::KeyFile
        );
        env.set("OPENCODE_API_KEY", "oc_sk_default_env");
        let info = resolve_api_key(&go_default_env).unwrap();
        assert_eq!(info.key, "oc_sk_default_env");
        assert_eq!(info.source, KeySource::Env("OPENCODE_API_KEY".to_string()));
        env.unset("OPENCODE_API_KEY");

        assert!(delete_opencode_go_key().unwrap());
        assert!(!path.exists());
        assert!(resolve_api_key(&cfg).is_none());
        assert!(!delete_opencode_go_key().unwrap());
    }

    // ---- fetch_usage ------------------------------------------------------

    #[tokio::test]
    async fn fetch_usage_parses_document_example() {
        let body = r#"{"usage":{"rolling":{"status":"ok","percent":30,"resetsAt":"2026-11-21T15:00:00.000Z"},"weekly":{"status":"ok","percent":10,"resetsAt":"2026-11-24T00:00:00.000Z"},"monthly":{"status":"limit_reached","percent":100,"resetsAt":"2026-12-01T00:00:00.000Z"}}}"#;
        let server = MockServer::start(vec![json_response(200, body)]);
        let usage = fetch_usage(&server.url(), "test-key").await.unwrap();
        assert_eq!(
            usage.rolling,
            Meter {
                status: "ok".to_string(),
                percent: 30,
                resets_at: "2026-11-21T15:00:00.000Z".to_string(),
            }
        );
        assert_eq!(usage.weekly.percent, 10);
        assert_eq!(usage.weekly.resets_at, "2026-11-24T00:00:00.000Z");
        assert_eq!(usage.monthly.status, "limit_reached");
        assert_eq!(usage.monthly.percent, 100);
        let reqs = server.requests();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].method, "GET");
        assert_eq!(reqs[0].path, "/v1/usage");
        assert_eq!(
            reqs[0].headers.get("authorization").map(String::as_str),
            Some("Bearer test-key")
        );
        let expected_ua = format!("recap/{}", env!("CARGO_PKG_VERSION"));
        assert_eq!(
            reqs[0].headers.get("user-agent").map(String::as_str),
            Some(expected_ua.as_str())
        );
    }

    #[tokio::test]
    async fn fetch_usage_errors_on_401_and_missing_meters() {
        let server = MockServer::start(vec![
            json_response(
                401,
                r#"{"error":{"type":"authentication_error","message":"invalid api key"}}"#,
            ),
            json_response(
                200,
                r#"{"usage":{"rolling":{"status":"ok","percent":1,"resetsAt":"x"}}}"#,
            ),
            json_response(200, "{}"),
        ]);
        let err = fetch_usage(&server.url(), "bad-key")
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(err, "HTTP 401: invalid api key");
        let err = fetch_usage(&server.url(), "k").await.unwrap_err().to_string();
        assert_eq!(err, "usage response missing rolling/weekly/monthly");
        let err = fetch_usage(&server.url(), "k").await.unwrap_err().to_string();
        assert_eq!(err, "usage response missing rolling/weekly/monthly");
        assert_eq!(server.requests().len(), 3);
    }

    // ---- fetch_models -----------------------------------------------------

    #[tokio::test]
    async fn fetch_models_parses_go_flags_and_auth_is_optional() {
        let body = r#"{"object":"list","data":[
            {"id":"deepseek-v4.1-flash","name":"DeepSeek V4.1 Flash 1214","type":"chat","go":{"zdr":true,"training":false,"monthly_usage":0}},
            {"id":"glm-5.4","type":"chat","go":{"zdr":false,"training":true}},
            {"id":"embed-1","name":"Embed","type":"embedding"}
        ]}"#;
        let server = MockServer::start(vec![
            json_response(200, body),
            json_response(200, body),
        ]);
        let models = fetch_models(&server.url(), Some("test-key"))
            .await
            .unwrap();
        assert_eq!(
            models,
            vec![
                ModelInfo {
                    id: "deepseek-v4.1-flash".to_string(),
                    name: "DeepSeek V4.1 Flash 1214".to_string(),
                    kind: "chat".to_string(),
                    zdr: Some(true),
                    training: Some(false),
                },
                ModelInfo {
                    id: "glm-5.4".to_string(),
                    name: "glm-5.4".to_string(),
                    kind: "chat".to_string(),
                    zdr: Some(false),
                    training: Some(true),
                },
                ModelInfo {
                    id: "embed-1".to_string(),
                    name: "Embed".to_string(),
                    kind: "embedding".to_string(),
                    zdr: None,
                    training: None,
                },
            ]
        );
        let _ = fetch_models(&server.url(), None).await.unwrap();
        let reqs = server.requests();
        assert_eq!(reqs.len(), 2);
        assert_eq!(reqs[0].method, "GET");
        assert_eq!(reqs[0].path, "/v1/models");
        assert_eq!(
            reqs[0].headers.get("authorization").map(String::as_str),
            Some("Bearer test-key")
        );
        assert!(reqs[1].headers.get("authorization").is_none());
    }

    #[tokio::test]
    async fn fetch_models_rejects_non_list_response() {
        let server = MockServer::start(vec![
            json_response(200, r#"{"object":"list"}"#),
            json_response(200, r#"{"data":{"id":"x"}}"#),
            json_response(200, "nope"),
        ]);
        for _ in 0..3 {
            let err = fetch_models(&server.url(), None)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("models response"), "{err}");
        }
        let err = fetch_models(&server.url(), None)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("HTTP 500: "), "{err}");
    }

    // ---- chat error formatting --------------------------------------------

    #[tokio::test]
    async fn chat_error_messages_are_parsed_redacted_and_capped() {
        let cases: Vec<(u16, &str, &str)> = vec![
            (
                401,
                r#"{"error":{"type":"authentication_error","message":"invalid api key"}}"#,
                "HTTP 401: invalid api key",
            ),
            (
                403,
                r#"{"error":"no go subscription"}"#,
                "HTTP 403: no go subscription",
            ),
            (429, r#"{"message":"rate limited"}"#, "HTTP 429: rate limited"),
            (500, "gateway\n   down", "HTTP 500: gateway down"),
        ];
        for (status, body, expected) in cases {
            let server = MockServer::start(vec![json_response(status, body)]);
            let s = test_summarizer(&server, "test-model-1");
            let err = s
                .chat(&[Message::new("user", "hi")])
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(err, expected);
            assert_eq!(server.requests().len(), 1);
        }

        let server = MockServer::start(vec![json_response(
            401,
            r#"{"error":{"message":"bad key sk-abcdefghijklmnopqrstuvwxyz123456"}}"#,
        )]);
        let s = test_summarizer(&server, "test-model-1");
        let err = s
            .chat(&[Message::new("user", "hi")])
            .await
            .unwrap_err()
            .to_string();
        assert!(!err.contains("sk-abcdefghijklmnopqrstuvwxyz123456"), "{err}");
        assert!(err.contains("[REDACTED]"), "{err}");
        assert!(err.chars().count() <= 240);

        let long = "x".repeat(500);
        let body = format!("{{\"error\":{{\"message\":\"{long}\"}}}}");
        let server = MockServer::start(vec![json_response(500, &body)]);
        let s = test_summarizer(&server, "test-model-1");
        let err = s
            .chat(&[Message::new("user", "hi")])
            .await
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("HTTP 500: "), "{err}");
        assert!(err.chars().count() <= 240, "{}", err.chars().count());
    }

    #[tokio::test]
    async fn chat_missing_content_is_error() {
        let server = MockServer::start(vec![
            json_response(200, r#"{"choices":[]}"#),
            json_response(200, r#"{"choices":[{"message":{"content":""}}]}"#),
            json_response(200, "not json"),
        ]);
        let s = test_summarizer(&server, "test-model-1");
        for _ in 0..3 {
            let err = s
                .chat(&[Message::new("user", "hi")])
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(err, "response missing choices[0].message.content");
        }
        assert_eq!(server.requests().len(), 3);
    }

    #[tokio::test]
    async fn empty_content_with_length_finish_reports_finish_reason() {
        let server = MockServer::start(vec![json_response(
            200,
            r#"{"choices":[{"finish_reason":"length","message":{"role":"assistant","content":"","reasoning_content":"thinking..."}}]}"#,
        )]);
        let s = test_summarizer(&server, "deepseek-v4.1-flash");
        let err = s
            .chat(&[Message::new("user", "hi")])
            .await
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "response missing choices[0].message.content (finish_reason=length)"
        );
    }

    #[tokio::test]
    async fn local_provider_omits_reasoning_effort_and_uses_smaller_budget() {
        let server = MockServer::start(vec![json_response(
            200,
            r#"{"choices":[{"message":{"role":"assistant","content":"ok"}}]}"#,
        )]);
        let s = LlmSummarizer::for_test("local", &server.url(), "qwen", None);
        assert_eq!(s.chat(&[Message::new("user", "hi")]).await.unwrap(), "ok");
        let req = &server.requests()[0];
        let body: Value = serde_json::from_str(&req.body).unwrap();
        assert_eq!(body["max_tokens"], 1500);
        assert!(body.get("reasoning_effort").is_none(), "local calls omit reasoning_effort: {body}");
    }

    #[tokio::test]
    async fn reasoning_effort_rejected_with_400_is_retried_without_it() {
        let ok = r#"{"choices":[{"message":{"role":"assistant","content":"ok"}}]}"#;
        let server = MockServer::start(vec![
            json_response(400, r#"{"error":{"message":"unknown field reasoning_effort"}}"#),
            json_response(200, ok),
        ]);
        let s = test_summarizer(&server, "deepseek-v4.1-flash");
        assert_eq!(s.chat(&[Message::new("user", "hi")]).await.unwrap(), "ok");
        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        let first: Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(first["reasoning_effort"], "none");
        let second: Value = serde_json::from_str(&requests[1].body).unwrap();
        assert!(second.get("reasoning_effort").is_none(), "retry must omit reasoning_effort: {second}");
    }

    #[tokio::test]
    async fn network_error_is_redacted_and_prefixed() {
        let s = LlmSummarizer::for_test(
            "opencode-go",
            "http://127.0.0.1:1/openai/v1",
            "m",
            Some("secret-key-value"),
        );
        let err = s
            .chat(&[Message::new("user", "hi")])
            .await
            .unwrap_err()
            .to_string();
        assert!(err.starts_with("request failed: "), "{err}");
        assert!(!err.contains("secret-key-value"), "{err}");
        assert!(err.chars().count() <= 240);
        let out = s.summarize_session(sample_session_input()).await.unwrap();
        assert_eq!(out.goal, "Fix login timeout bug");
        assert_eq!(out.outcome, "Modified 1 files: auth.rs");
    }

    // ---- chat usage parsing / formatting ----------------------------------

    const GO_USAGE_JSON: &str = r#"{
        "choices": [{"message": {"role": "assistant", "content": "ok"}}],
        "usage": {
            "prompt_tokens": 1876, "completion_tokens": 412, "total_tokens": 2288,
            "prompt_tokens_details": { "cached_tokens": 256 },
            "completion_tokens_details": { "reasoning_tokens": 0 },
            "cost": 0,
            "opencode": {
                "billing_source": "go", "list_cost": 0.00052, "allowance": 0.00052,
                "tokens": { "input": 1876, "output": 412, "reasoning": 0, "cache_read": 256, "cache_write_5m": 0, "cache_write_1h": 0 }
            }
        }
    }"#;

    #[test]
    fn parse_chat_usage_reads_go_usage_block() {
        let value: Value = serde_json::from_str(GO_USAGE_JSON).unwrap();
        let u = parse_chat_usage(&value).expect("usage parsed");
        assert_eq!(u.prompt_tokens, 1876);
        assert_eq!(u.completion_tokens, 412);
        assert_eq!(u.total_tokens, Some(2288));
        assert_eq!(u.cached_tokens, Some(256));
        assert_eq!(u.reasoning_tokens, Some(0));
        assert_eq!(u.cost_usd, Some(0.0));
        assert_eq!(u.list_cost_usd, Some(0.00052));
        assert_eq!(u.allowance_usd, Some(0.00052));
        assert_eq!(u.billing_source.as_deref(), Some("go"));
    }

    #[test]
    fn parse_chat_usage_plain_openai_and_missing() {
        let plain: Value = serde_json::from_str(
            r#"{"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}"#,
        )
        .unwrap();
        let u = parse_chat_usage(&plain).expect("plain usage parsed");
        assert_eq!(u.prompt_tokens, 10);
        assert_eq!(u.completion_tokens, 5);
        assert_eq!(u.total_tokens, Some(15));
        assert_eq!(u.cached_tokens, None);
        assert_eq!(u.reasoning_tokens, None);
        assert_eq!(u.cost_usd, None);
        assert_eq!(u.list_cost_usd, None);
        assert_eq!(u.allowance_usd, None);
        assert_eq!(u.billing_source, None);

        let no_usage: Value = serde_json::from_str(r#"{"choices":[]}"#).unwrap();
        assert!(parse_chat_usage(&no_usage).is_none());
        let empty: Value = serde_json::from_str(r#"{"usage":{}}"#).unwrap();
        assert!(parse_chat_usage(&empty).is_none());
        let non_numeric: Value = serde_json::from_str(
            r#"{"usage":{"prompt_tokens":"1876","completion_tokens":"412"}}"#,
        )
        .unwrap();
        assert!(parse_chat_usage(&non_numeric).is_none());

        let floats: Value = serde_json::from_str(
            r#"{"usage":{"prompt_tokens":10.6,"completion_tokens":4.4,"total_tokens":15.4,"cost":0.5}}"#,
        )
        .unwrap();
        let u = parse_chat_usage(&floats).expect("float tokens parsed");
        assert_eq!(u.prompt_tokens, 11);
        assert_eq!(u.completion_tokens, 4);
        assert_eq!(u.total_tokens, Some(15));
        assert_eq!(u.cost_usd, Some(0.5));
    }

    #[test]
    fn format_token_usage_full_go_example() {
        let value: Value = serde_json::from_str(GO_USAGE_JSON).unwrap();
        let u = parse_chat_usage(&value).unwrap();
        // Allowance == list_cost here, so the list price is not duplicated.
        assert_eq!(
            format_token_usage(&u),
            "1,876 in · 412 out (cached 256, reasoning 0) · cost $0.000000 · Go allowance $0.000520 · billing go"
        );

        // When list_cost differs from allowance, the list price is shown.
        let mut differing = u.clone();
        differing.list_cost_usd = Some(0.0009);
        differing.allowance_usd = Some(0.00052);
        assert_eq!(
            format_token_usage(&differing),
            "1,876 in · 412 out (cached 256, reasoning 0) · cost $0.000000 · Go allowance $0.000520 · list $0.000900 · billing go"
        );
    }

    #[test]
    fn format_token_usage_minimal_and_equal_costs() {
        let minimal = ChatUsage {
            prompt_tokens: 900,
            completion_tokens: 300,
            ..Default::default()
        };
        assert_eq!(format_token_usage(&minimal), "900 in · 300 out");

        let equal_costs = ChatUsage {
            prompt_tokens: 1000,
            completion_tokens: 500,
            allowance_usd: Some(0.00052),
            list_cost_usd: Some(0.00052),
            ..Default::default()
        };
        assert_eq!(
            format_token_usage(&equal_costs),
            "1,000 in · 500 out · Go allowance $0.000520"
        );

        let cost_only = ChatUsage {
            prompt_tokens: 1000,
            completion_tokens: 500,
            cost_usd: Some(0.00125),
            ..Default::default()
        };
        assert_eq!(
            format_token_usage(&cost_only),
            "1,000 in · 500 out · cost $0.001250"
        );
    }

    #[test]
    fn fmt_thousands_cases() {
        assert_eq!(fmt_thousands(0), "0");
        assert_eq!(fmt_thousands(999), "999");
        assert_eq!(fmt_thousands(1000), "1,000");
        assert_eq!(fmt_thousands(1876), "1,876");
        assert_eq!(fmt_thousands(1234567), "1,234,567");
    }

    #[tokio::test]
    async fn chat_response_without_usage_still_succeeds() {
        let server = MockServer::start(vec![chat_ok("ok")]);
        let s = test_summarizer(&server, "test-model-1");
        assert_eq!(s.chat(&[Message::new("user", "hi")]).await.unwrap(), "ok");
    }

    #[tokio::test]
    async fn chat_response_with_go_usage_still_returns_content() {
        let server = MockServer::start(vec![json_response(200, GO_USAGE_JSON)]);
        let s = test_summarizer(&server, "test-model-1");
        assert_eq!(s.chat(&[Message::new("user", "hi")]).await.unwrap(), "ok");
    }

    // ---- parse helpers ----------------------------------------------------

    #[test]
    fn parse_session_rephrase_validates_and_cleans() {
        let (goal, outcome) = parse_session_rephrase(
            "```json\n{\"goal\":\"  Fix\\n  login  \",\"outcome\":\"Done sk-abcdefghijklmnopqrstuvwxyz123456\"}\n```",
        )
        .unwrap();
        assert_eq!(goal, "Fix login");
        assert!(outcome.starts_with("Done [REDACTED]"), "{outcome}");
        let (goal, outcome) =
            parse_session_rephrase("Here you go: {\"goal\":\"G\",\"outcome\":\"O\"} thanks").unwrap();
        assert_eq!((goal.as_str(), outcome.as_str()), ("G", "O"));

        assert!(parse_session_rephrase("not json").is_err());
        assert!(parse_session_rephrase(r#"{"goal":"g"}"#).is_err());
        assert!(parse_session_rephrase(r#"{"goal":1,"outcome":"o"}"#).is_err());
        assert!(parse_session_rephrase(r#"{"goal":"","outcome":"o"}"#).is_err());
        assert!(parse_session_rephrase(r#"{"goal":"g","outcome":"   "}"#).is_err());

        let long_goal = "g".repeat(201);
        assert!(parse_session_rephrase(&format!(
            "{{\"goal\":\"{long_goal}\",\"outcome\":\"o\"}}"
        ))
        .is_err());
        let long_outcome = "o".repeat(241);
        assert!(parse_session_rephrase(&format!(
            "{{\"goal\":\"g\",\"outcome\":\"{long_outcome}\"}}"
        ))
        .is_err());
        let ok_goal = "g".repeat(200);
        assert!(parse_session_rephrase(&format!(
            "{{\"goal\":\"{ok_goal}\",\"outcome\":\"o\"}}"
        ))
        .is_ok());
        let ok_outcome = "o".repeat(240);
        assert!(parse_session_rephrase(&format!(
            "{{\"goal\":\"g\",\"outcome\":\"{ok_outcome}\"}}"
        ))
        .is_ok());
    }

    #[test]
    fn parse_report_rephrase_validates_shape_indices_and_text() {
        let out = parse_report_rephrase(
            "```json\n{\"bullets\":[{\"i\":1,\"text\":\"Second\"},{\"i\":0,\"text\":\"First\\ntext\"}]}\n```",
            2,
        )
        .unwrap();
        assert_eq!(out, vec!["First text".to_string(), "Second".to_string()]);

        assert!(parse_report_rephrase("{\"bullets\":[{\"i\":0,\"text\":\"Only one\"}]}", 2).is_err());
        assert!(parse_report_rephrase(
            "{\"bullets\":[{\"i\":0,\"text\":\"a\"},{\"i\":0,\"text\":\"b\"}]}",
            2
        )
        .is_err());
        assert!(parse_report_rephrase(
            "{\"bullets\":[{\"i\":0,\"text\":\"a\"},{\"i\":2,\"text\":\"b\"}]}",
            2
        )
        .is_err());
        assert!(parse_report_rephrase(
            "{\"bullets\":[{\"i\":0,\"text\":\"\"},{\"i\":1,\"text\":\"b\"}]}",
            2
        )
        .is_err());
        assert!(parse_report_rephrase(
            "{\"bullets\":[{\"i\":0,\"text\":\"   \"},{\"i\":1,\"text\":\"b\"}]}",
            2
        )
        .is_err());
        let long = "x".repeat(401);
        assert!(parse_report_rephrase(
            &format!("{{\"bullets\":[{{\"i\":0,\"text\":\"{long}\"}},{{\"i\":1,\"text\":\"b\"}}]}}"),
            2
        )
        .is_err());
        let ok_long = "x".repeat(400);
        let out = parse_report_rephrase(
            &format!("{{\"bullets\":[{{\"i\":0,\"text\":\"{ok_long}\"}},{{\"i\":1,\"text\":\"b\"}}]}}"),
            2,
        )
        .unwrap();
        assert_eq!(out[0].chars().count(), 400);
        assert!(parse_report_rephrase("nope", 1).is_err());
        assert!(parse_report_rephrase("{\"bullets\":{}}", 1).is_err());
        assert!(parse_report_rephrase("{\"bullets\":[{\"i\":0}]}", 1).is_err());
    }

    // ---- phrase_report behaviours -----------------------------------------

    #[tokio::test]
    async fn phrase_report_empty_report_is_noop() {
        let server = MockServer::start(Vec::new());
        let s = test_summarizer(&server, "test-model-1");
        let mut report = DailyReport {
            date: "2026-12-25".to_string(),
            timezone: "UTC".to_string(),
            generated_at: "2026-12-25T00:00:00Z".to_string(),
            projects: Vec::new(),
            markdown: String::new(),
        };
        assert!(!s.phrase_report(&mut report).await.unwrap());
        assert!(server.requests().is_empty());
    }

    #[tokio::test]
    async fn report_phrasing_updates_texts_and_preserves_evidence() {
        let mut report =
            crate::report::daily::build_daily_report("2026-12-25", "UTC", &report_session_inputs());
        let orig: Vec<(String, Vec<String>, Vec<String>)> = bullets_in_order(&report)
            .iter()
            .map(|b| (b.text.clone(), b.session_ids.clone(), b.event_ids.clone()))
            .collect();
        assert_eq!(
            orig.len(),
            3,
            "expected 3 deterministic bullets, got {:?}",
            orig.iter().map(|b| &b.0).collect::<Vec<_>>()
        );
        let polished: Vec<String> = (0..orig.len())
            .map(|i| format!("Polished bullet {i} with auth flow details."))
            .collect();
        let reply = json!({
            "bullets": polished
                .iter()
                .enumerate()
                .map(|(i, t)| json!({"i": i, "text": t}))
                .collect::<Vec<_>>()
        })
        .to_string();
        let server = MockServer::start(vec![chat_ok(&reply)]);
        let s = test_summarizer(&server, "test-model-1");
        assert!(s.phrase_report(&mut report).await.unwrap());

        let after: Vec<(String, Vec<String>, Vec<String>)> = bullets_in_order(&report)
            .iter()
            .map(|b| (b.text.clone(), b.session_ids.clone(), b.event_ids.clone()))
            .collect();
        for (i, (text, session_ids, event_ids)) in after.iter().enumerate() {
            assert_eq!(text, &polished[i]);
            assert_eq!(session_ids, &orig[i].1);
            assert_eq!(event_ids, &orig[i].2);
        }
        assert_eq!(
            report
                .projects
                .iter()
                .map(|p| p.project.clone())
                .collect::<Vec<_>>(),
            vec!["billing-api".to_string(), "web-app".to_string()]
        );

        for i in 0..after.len() {
            assert!(
                report.markdown.contains(&polished[i]),
                "markdown missing polished bullet {i}: {}",
                report.markdown
            );
            assert!(
                !report.markdown.contains(&orig[i].0),
                "markdown still has old bullet {i}"
            );
        }
        let billing_short = crate::util::short_id("ses_aaaaaaaa1111");
        let web_short = crate::util::short_id("ses_bbbbbbbb2222");
        assert!(
            report
                .markdown
                .contains(&format!("- {} [{}]", polished[0], billing_short)),
            "{}",
            report.markdown
        );
        assert!(
            report
                .markdown
                .contains(&format!("- {} [{}]", polished[2], web_short)),
            "{}",
            report.markdown
        );

        let reqs = server.requests();
        assert_eq!(reqs.len(), 1);
        assert_eq!(reqs[0].path, "/openai/v1/chat/completions");
        let body: Value = serde_json::from_str(&reqs[0].body).unwrap();
        assert_eq!(body["model"], "test-model-1");
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "system");
        assert_eq!(messages[1]["role"], "user");
        let user: Value = serde_json::from_str(messages[1]["content"].as_str().unwrap()).unwrap();
        let bullets = user["bullets"].as_array().unwrap();
        assert_eq!(bullets.len(), orig.len());
        for (i, bullet) in bullets.iter().enumerate() {
            assert_eq!(bullet["i"].as_u64(), Some(i as u64));
            assert_eq!(bullet["text"].as_str(), Some(orig[i].0.as_str()));
        }
        assert!(!reqs[0].body.contains("payload_marker_report"));
    }

    #[tokio::test]
    async fn report_phrasing_invalid_reply_retries_then_falls_back() {
        let mut report =
            crate::report::daily::build_daily_report("2026-12-25", "UTC", &report_session_inputs());
        let before = report.clone();
        let bad1 = r#"{"bullets":[{"i":0,"text":"One"}]}"#;
        let bad2 = r#"{"bullets":[{"i":1,"text":"a"},{"i":1,"text":"b"},{"i":2,"text":"c"}]}"#;
        let server = MockServer::start(vec![chat_ok(bad1), chat_ok(bad2)]);
        let s = test_summarizer(&server, "test-model-1");
        assert!(!s.phrase_report(&mut report).await.unwrap());
        assert_eq!(report, before);

        let reqs = server.requests();
        assert_eq!(reqs.len(), 2);
        let second: Value = serde_json::from_str(&reqs[1].body).unwrap();
        let messages = second["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[2]["role"], "assistant");
        assert_eq!(messages[2]["content"], bad1);
        assert_eq!(messages[3]["role"], "user");
        assert!(messages[3]["content"]
            .as_str()
            .unwrap()
            .contains("Your previous reply did not match the required JSON shape"));
    }

    #[tokio::test]
    async fn report_phrasing_http_error_returns_false() {
        let mut report =
            crate::report::daily::build_daily_report("2026-12-25", "UTC", &report_session_inputs());
        let before = report.clone();
        let server = MockServer::start(vec![json_response(
            401,
            r#"{"error":{"type":"authentication_error","message":"invalid api key"}}"#,
        )]);
        let s = test_summarizer(&server, "test-model-1");
        assert!(!s.phrase_report(&mut report).await.unwrap());
        assert_eq!(report, before);
        assert_eq!(server.requests().len(), 1);
    }

    #[tokio::test]
    async fn report_phrasing_caps_at_40_bullets() {
        let bullets: Vec<ReportBullet> = (0..45)
            .map(|i| ReportBullet {
                text: format!("Deterministic bullet {i}"),
                session_ids: vec!["ses_aaaaaaaa1111".to_string()],
                event_ids: vec![format!("evt_{i}")],
            })
            .collect();
        let orig_last5: Vec<String> = bullets[40..].iter().map(|b| b.text.clone()).collect();
        let mut report = DailyReport {
            date: "2026-12-25".to_string(),
            timezone: "UTC".to_string(),
            generated_at: "2026-12-25T00:00:00Z".to_string(),
            projects: vec![ProjectReport {
                project: "big".to_string(),
                completed: bullets,
                in_progress: Vec::new(),
                loose_ends: Vec::new(),
            }],
            markdown: String::new(),
        };
        report.markdown = crate::report::daily::render_plain(&report);
        let reply = json!({
            "bullets": (0..40)
                .map(|i| json!({"i": i, "text": format!("Phrased bullet {i}")}))
                .collect::<Vec<_>>()
        })
        .to_string();
        let server = MockServer::start(vec![chat_ok(&reply)]);
        let s = test_summarizer(&server, "test-model-1");
        assert!(s.phrase_report(&mut report).await.unwrap());

        let items = &report.projects[0].completed;
        assert_eq!(items.len(), 45);
        for (i, item) in items.iter().take(40).enumerate() {
            assert_eq!(item.text, format!("Phrased bullet {i}"));
            assert_eq!(item.event_ids, vec![format!("evt_{i}")]);
        }
        for (j, i) in (40..45).enumerate() {
            assert_eq!(items[i].text, orig_last5[j]);
            assert_eq!(items[i].event_ids, vec![format!("evt_{i}")]);
        }
        let body: Value = serde_json::from_str(&server.requests()[0].body).unwrap();
        let sent: Value = serde_json::from_str(body["messages"][1]["content"].as_str().unwrap()).unwrap();
        let sent_bullets = sent["bullets"].as_array().unwrap();
        assert_eq!(sent_bullets.len(), 40);
        assert_eq!(sent_bullets[0]["text"], "Deterministic bullet 0");
        assert_eq!(sent_bullets[39]["text"], "Deterministic bullet 39");
    }

    // ---- compose_report behaviours (LLM collates all facts into a recap) ----

    fn compose_inputs() -> Vec<SessionInput> {
        let billing_summary = SessionSummary {
            goal: "Fix login timeout".to_string(),
            outcome: "Committed 2: Handle session expiry in auth; Add login retry".to_string(),
            project: "billing-api".to_string(),
            files_touched: vec![
                "/repo/src/auth.rs".to_string(),
                "/repo/src/session.rs".to_string(),
            ],
            commands_run: vec!["cargo test".to_string()],
            open_questions: vec!["Should retries use backoff?".to_string()],
            confidence: 1.0,
            ..Default::default()
        };
        let billing = SessionInput {
            session: session("ses_aaaaaaaa1111", billing_summary),
            events: vec![
                event(
                    "evt_a1",
                    "prompt",
                    "Fix login timeout",
                    json!({"payload_marker_report": "not sent", "text": "raw prompt marker"}),
                ),
                event("evt_a2", "git_commit", "Handle session expiry in auth", json!({})),
                event("evt_a3", "git_commit", "Add login retry", json!({})),
                event(
                    "evt_a4",
                    "file_write",
                    "/repo/src/auth.rs",
                    json!({"file_path": "/repo/src/auth.rs"}),
                ),
                event(
                    "evt_a5",
                    "gitlab_mr",
                    "accepted MR !7: Fix login timeout",
                    json!({"project_path": "acme/billing-api"}),
                ),
            ],
        };
        let web_summary = SessionSummary {
            goal: "Refactor nav bar".to_string(),
            outcome: "Modified 1 files: nav.rs".to_string(),
            project: "web-app".to_string(),
            files_touched: vec!["/repo/web/nav.rs".to_string()],
            ..Default::default()
        };
        let web = SessionInput {
            session: session("ses_bbbbbbbb2222", web_summary),
            events: vec![
                event("evt_b1", "prompt", "Refactor nav bar", json!({})),
                event(
                    "evt_b2",
                    "file_write",
                    "/repo/web/nav.rs",
                    json!({"file_path": "/repo/web/nav.rs"}),
                ),
            ],
        };
        vec![billing, web]
    }

    fn narration_reply() -> String {
        json!({
            "projects": [
                {
                    "project": "billing-api",
                    "bullets": [
                        {"text": "Fixed the login timeout: shipped session expiry + retry (2 commits) and merged MR !7.", "sessions": ["aaaaaaaa", "bbbbbbbb"]},
                        {"text": "Open question: should retries use backoff?", "sessions": ["aaaaaaaa"]}
                    ]
                },
                {
                    "project": "web-app",
                    "bullets": [
                        {"text": "Started refactoring the nav bar in nav.rs.", "sessions": ["bbbbbbbb"]}
                    ]
                }
            ]
        })
        .to_string()
    }

    #[tokio::test]
    async fn compose_applies_narration_and_preserves_evidence() {
        let inputs = compose_inputs();
        let mut report = crate::report::daily::build_daily_report("2026-12-25", "UTC", &inputs);
        let server = MockServer::start(vec![chat_ok(&narration_reply())]);
        let s = test_summarizer(&server, "deepseek-v4.1-flash");

        assert!(s.compose_report(&mut report, &inputs).await.unwrap());
        assert_eq!(server.requests().len(), 1);

        // Request: one call with ALL sessions collated as facts, no raw payloads.
        let req = &server.requests()[0];
        let body: Value = serde_json::from_str(&req.body).unwrap();
        assert_eq!(body["model"], "deepseek-v4.1-flash");
        let user_content = body["messages"][1]["content"].as_str().unwrap();
        let digest: Value = serde_json::from_str(user_content).unwrap();
        assert_eq!(digest["projects"].as_array().unwrap().len(), 2);
        let billing = &digest["projects"][0];
        assert_eq!(billing["project"], "billing-api");
        let sess = &billing["sessions"][0];
        assert_eq!(sess["session"], "aaaaaaaa");
        assert_eq!(sess["commit_count"], 2);
        assert_eq!(
            sess["commits"],
            json!(["Handle session expiry in auth", "Add login retry"])
        );
        assert_eq!(sess["files_touched"], json!(["auth.rs", "session.rs"]));
        assert_eq!(sess["commands_run"], json!(["cargo test"]));
        assert_eq!(sess["activity"], json!(["accepted MR !7: Fix login timeout"]));
        assert_eq!(sess["open_questions"], json!(["Should retries use backoff?"]));
        assert!(sess["time"].as_str().unwrap().contains('–'));
        assert!(!req.body.contains("payload_marker_report"));
        assert!(!req.body.contains("raw prompt marker"));
        // Both projects are in the single request.
        assert_eq!(digest["projects"][1]["project"], "web-app");

        // Report rewritten from composed bullets; evidence ids attached per cited session.
        let p = &report.projects[0];
        assert_eq!(p.project, "billing-api");
        assert_eq!(p.in_progress.len() + p.loose_ends.len(), 0);
        assert_eq!(
            p.completed[0].text,
            "Fixed the login timeout: shipped session expiry + retry (2 commits) and merged MR !7."
        );
        // Unknown citation (bbbbbbbb is not a billing-api session) was dropped;
        // the valid citation aaaaaaaa remains.
        assert_eq!(p.completed[0].session_ids, vec!["ses_aaaaaaaa1111"]);
        for id in ["evt_a1", "evt_a2", "evt_a3", "evt_a5"] {
            assert!(p.completed[0].event_ids.contains(&id.to_string()), "missing evidence {id}");
        }
        assert!(!p.completed[0].event_ids.contains(&"evt_a4".to_string()));
        assert_eq!(p.completed[1].text, "Open question: should retries use backoff?");
        assert_eq!(p.completed[1].session_ids, vec!["ses_aaaaaaaa1111"]);

        let web = &report.projects[1];
        assert_eq!(web.project, "web-app");
        assert_eq!(web.completed[0].text, "Started refactoring the nav bar in nav.rs.");
        assert_eq!(web.completed[0].session_ids, vec!["ses_bbbbbbbb2222"]);
        assert_eq!(web.completed[0].event_ids, vec!["evt_b1"]);
        assert!(web.in_progress.is_empty());

        // Markdown is re-rendered with the human recap and session tags.
        assert!(report.markdown.contains("Fixed the login timeout: shipped session expiry"), "{}", report.markdown);
        assert!(report.markdown.contains("[aaaaaaaa]"), "{}", report.markdown);
        assert!(report.markdown.contains("## web-app"), "{}", report.markdown);
        assert!(!report.markdown.contains("committed 2:"), "{}", report.markdown);
    }

    #[tokio::test]
    async fn compose_invalid_reply_repairs_once_and_keeps_omitted_projects() {
        let inputs = compose_inputs();
        let mut report = crate::report::daily::build_daily_report("2026-12-25", "UTC", &inputs);
        let web_before = report.projects[1].clone();
        // First reply is not usable; the repair reply covers only billing-api
        // with an unknown session id (→ all sessions of the project are cited).
        let partial = json!({
            "projects": [{
                "project": "billing-api",
                "bullets": [{"text": "Fixed login timeout and merged MR !7.", "sessions": ["zzzz"]}]
            }]
        })
        .to_string();
        let server = MockServer::start(vec![chat_ok("not json at all"), chat_ok(&partial)]);
        let s = test_summarizer(&server, "deepseek-v4.1-flash");

        assert!(s.compose_report(&mut report, &inputs).await.unwrap());
        let requests = server.requests();
        assert_eq!(requests.len(), 2);
        let retry_body: Value = serde_json::from_str(&requests[1].body).unwrap();
        let retry_msgs = retry_body["messages"].as_array().unwrap();
        assert_eq!(retry_msgs.len(), 4);
        assert_eq!(retry_msgs[2]["role"], "assistant");
        assert!(retry_msgs[3]["content"].as_str().unwrap().contains("not a valid recap JSON"));

        // billing-api replaced; omitted web-app keeps its deterministic bullets.
        let billing = &report.projects[0];
        assert_eq!(billing.completed.len(), 1);
        assert_eq!(billing.completed[0].text, "Fixed login timeout and merged MR !7.");
        assert_eq!(billing.completed[0].session_ids, vec!["ses_aaaaaaaa1111"]);
        let web = &report.projects[1];
        assert_eq!(web.completed, web_before.completed);
        assert_eq!(web.in_progress, web_before.in_progress);
        assert!(report.markdown.contains("Fixed login timeout and merged MR !7."));
        assert!(report.markdown.contains("In progress: Refactor nav bar"), "{}", report.markdown);
    }

    #[tokio::test]
    async fn compose_invalid_twice_keeps_deterministic_report() {
        let inputs = compose_inputs();
        let mut report = crate::report::daily::build_daily_report("2026-12-25", "UTC", &inputs);
        let before = report.clone();
        let server = MockServer::start(vec![chat_ok(r#"{"projects": []}"#), chat_ok("still not json")]);
        let s = test_summarizer(&server, "deepseek-v4.1-flash");

        assert!(!s.compose_report(&mut report, &inputs).await.unwrap());
        assert_eq!(server.requests().len(), 2);
        assert_eq!(report.projects, before.projects);
        assert_eq!(report.markdown, before.markdown);
    }

    #[tokio::test]
    async fn compose_http_error_falls_back_without_retry() {
        let inputs = compose_inputs();
        let mut report = crate::report::daily::build_daily_report("2026-12-25", "UTC", &inputs);
        let before = report.clone();
        let server = MockServer::start(vec![json_response(500, r#"{"error":{"message":"boom"}}"#)]);
        let s = test_summarizer(&server, "deepseek-v4.1-flash");

        assert!(!s.compose_report(&mut report, &inputs).await.unwrap());
        assert_eq!(server.requests().len(), 1);
        assert_eq!(report.markdown, before.markdown);
    }

    #[tokio::test]
    async fn compose_unknown_project_only_is_rejected() {
        let inputs = compose_inputs();
        let mut report = crate::report::daily::build_daily_report("2026-12-25", "UTC", &inputs);
        let before = report.clone();
        let ghost = json!({"projects": [{"project": "ghost", "bullets": [{"text": "Nothing real.", "sessions": []}]}]}).to_string();
        let server = MockServer::start(vec![chat_ok(&ghost)]);
        let s = test_summarizer(&server, "deepseek-v4.1-flash");

        assert!(!s.compose_report(&mut report, &inputs).await.unwrap());
        assert_eq!(server.requests().len(), 1);
        assert_eq!(report.projects, before.projects);
    }

    #[tokio::test]
    async fn compose_missing_config_skips_network_for_go_and_local() {
        let server = MockServer::start(Vec::new());
        let go = LlmSummarizer::for_test("opencode-go", &server.url(), "m", None);
        assert_eq!(
            go.missing_config_reason().as_deref(),
            Some("no API key configured (run `recap llm connect`)")
        );
        let local = LlmSummarizer::for_test("local", "", "m", None);
        assert_eq!(
            local.missing_config_reason().as_deref(),
            Some("no endpoint configured for the local summarizer")
        );
        // Session summaries no longer call the network at all.
        let out = go.summarize_session(sample_session_input()).await.unwrap();
        assert_eq!(out.goal, "Fix login timeout bug");
        assert_eq!(out.outcome, "Modified 1 files: auth.rs");
        // Report composition degrades without a request.
        let inputs = compose_inputs();
        let mut report = crate::report::daily::build_daily_report("2026-12-25", "UTC", &inputs);
        let before = report.clone();
        assert!(!go.compose_report(&mut report, &inputs).await.unwrap());
        assert!(!local.compose_report(&mut report, &inputs).await.unwrap());
        assert!(server.requests().is_empty());
        assert_eq!(report.markdown, before.markdown);
    }

    #[tokio::test]
    async fn summarize_report_uses_composed_recap() {
        let inputs = compose_inputs();
        let server = MockServer::start(vec![chat_ok(&narration_reply())]);
        let s = test_summarizer(&server, "deepseek-v4.1-flash");
        let md = s
            .summarize_report(ReportInput {
                date: "2026-12-25".to_string(),
                timezone: "UTC".to_string(),
                period_start: "2026-12-24T17:00:00Z".to_string(),
                period_end: "2026-12-25T17:00:00Z".to_string(),
                projects: Vec::new(),
                sessions: inputs,
            })
            .await
            .unwrap();
        assert!(md.contains("Fixed the login timeout: shipped session expiry"), "{md}");
        assert!(md.contains("## web-app"), "{md}");
        assert!(md.contains("[aaaaaaaa]"), "{md}");
        assert!(!md.contains("committed 2:"), "{md}");
        assert_eq!(server.requests().len(), 1);
    }

    // ---- weekly / standup composition -------------------------------------

    struct ComposeTestEnv {
        _env: EnvRestore,
        _tmp: tempfile::TempDir,
        cfg: Config,
    }

    fn go_compose_env(server: &MockServer) -> ComposeTestEnv {
        let tmp = tempfile::tempdir().unwrap();
        let mut env = EnvRestore::new();
        env.set("RECAP_KEYCHAIN_DISABLE", "1");
        env.set("RECAP_CONFIG_DIR", tmp.path().to_str().unwrap());
        env.set("RECAP_OPENCODE_GO_BASE", &server.url());
        env.set("OPENCODE_API_KEY", "oc_sk_compose_test");
        let mut cfg = Config::default();
        cfg.general.timezone = Some("UTC".to_string());
        cfg.summarizer.provider = "opencode-go".to_string();
        cfg.summarizer.model = Some("deepseek-v4.1-flash".to_string());
        cfg.summarizer.endpoint = None;
        ComposeTestEnv {
            _env: env,
            _tmp: tmp,
            cfg,
        }
    }

    fn session_at(
        id: &str,
        summary: SessionSummary,
        started_at: &str,
        ended_at: &str,
    ) -> Session {
        Session {
            id: id.to_string(),
            started_at: started_at.to_string(),
            ended_at: ended_at.to_string(),
            project_id: Some("proj_1".to_string()),
            summary: Some(summary),
            created_at: started_at.to_string(),
            event_ids: Vec::new(),
        }
    }

    fn week_fixture() -> (WeekReport, Vec<SessionInput>) {
        use crate::report::weekly::{render_week_plain, WeekProject};
        let billing_summary = SessionSummary {
            goal: "Fix login timeout".to_string(),
            outcome: "Committed 2: Handle session expiry in auth; Add login retry".to_string(),
            project: "billing-api".to_string(),
            files_touched: vec!["/repo/src/auth.rs".to_string()],
            commands_run: vec!["cargo test".to_string()],
            open_questions: vec!["Should retries use backoff?".to_string()],
            ..Default::default()
        };
        let billing1 = SessionInput {
            session: session_at(
                "ses_aaaaaaaa1111",
                billing_summary,
                "2026-12-24T02:00:00Z",
                "2026-12-24T03:00:00Z",
            ),
            events: vec![
                event("evt_a1", "prompt", "Fix login timeout", json!({})),
                event("evt_a2", "git_commit", "Handle session expiry in auth", json!({})),
                event("evt_a3", "git_commit", "Add login retry", json!({})),
                event("evt_a5", "gitlab_mr", "accepted MR !7: Fix login timeout", json!({})),
            ],
        };
        let billing2_summary = SessionSummary {
            goal: "Tune retry backoff".to_string(),
            outcome: "Committed 1: Add exponential backoff".to_string(),
            project: "billing-api".to_string(),
            ..Default::default()
        };
        let billing2 = SessionInput {
            session: session_at(
                "ses_cccccccc4444",
                billing2_summary,
                "2026-12-25T04:00:00Z",
                "2026-12-25T05:00:00Z",
            ),
            events: vec![
                event("evt_c1", "prompt", "Tune retry backoff", json!({})),
                event("evt_c2", "git_commit", "Add exponential backoff", json!({})),
            ],
        };
        let web_summary = SessionSummary {
            goal: "Refactor nav bar".to_string(),
            outcome: "Modified 1 files: nav.rs".to_string(),
            project: "web-app".to_string(),
            ..Default::default()
        };
        let web = SessionInput {
            session: session_at(
                "ses_bbbbbbbb2222",
                web_summary,
                "2026-12-25T06:00:00Z",
                "2026-12-25T07:00:00Z",
            ),
            events: vec![
                event("evt_b1", "prompt", "Refactor nav bar", json!({})),
                event(
                    "evt_b2",
                    "file_write",
                    "/repo/web/nav.rs",
                    json!({"file_path": "/repo/web/nav.rs"}),
                ),
            ],
        };
        let mut report = WeekReport {
            range_start: "2026-12-21".to_string(),
            range_end: "2026-12-27".to_string(),
            timezone: "UTC".to_string(),
            themes: vec![
                "billing-api: 2 session(s), 2 commit(s) across 2 day(s)".to_string(),
                "web-app: 1 session(s), 0 commit(s) across 1 day(s)".to_string(),
            ],
            projects: vec![
                WeekProject {
                    project: "billing-api".to_string(),
                    sessions: 2,
                    commits: 2,
                    days: 2,
                    outcomes: vec![ReportBullet {
                        text: "Deterministic billing outcome".to_string(),
                        session_ids: vec!["ses_aaaaaaaa1111".to_string()],
                        event_ids: vec!["evt_a2".to_string()],
                    }],
                },
                WeekProject {
                    project: "web-app".to_string(),
                    sessions: 1,
                    commits: 0,
                    days: 1,
                    outcomes: vec![ReportBullet {
                        text: "Deterministic web outcome".to_string(),
                        session_ids: vec!["ses_bbbbbbbb2222".to_string()],
                        event_ids: vec!["evt_b1".to_string()],
                    }],
                },
            ],
            recurring_blockers: vec![RecurringBlocker {
                text: "Blocked: CI flake".to_string(),
                days: 3,
            }],
            next_week: vec![NextItem {
                text: "Continue deterministic".to_string(),
                kind: "continue".to_string(),
            }],
            markdown: String::new(),
        };
        report.markdown = render_week_plain(&report);
        (report, vec![billing1, billing2, web])
    }

    fn weekly_reply() -> String {
        json!({
            "projects": [
                {
                    "project": "billing-api",
                    "theme": "Auth stability",
                    "bullets": [
                        {"text": "Shipped login timeout fixes across 2 sessions (2 commits) and merged MR !7.", "sessions": ["aaaaaaaa"]},
                        {"text": "Added exponential backoff after a session citing an unknown id.", "sessions": ["zzzz"]}
                    ]
                },
                {"project": "ghost", "theme": "", "bullets": [{"text": "   ", "sessions": []}]},
                {"project": "", "theme": "Missing name", "bullets": [{"text": "Invalid project name", "sessions": []}]}
            ],
            "recurring_blockers": [],
            "next_week": [
                {"text": "Verify retry backoff in staging", "kind": "continue"},
                {"text": "Decide retry tuning", "kind": "follow_up"}
            ]
        })
        .to_string()
    }

    #[tokio::test]
    async fn compose_week_applies_narration_and_preserves_evidence() {
        let _lock = env_lock();
        let (mut report, inputs) = week_fixture();
        let server = MockServer::start(vec![chat_ok(&weekly_reply())]);
        let ctx = go_compose_env(&server);

        assert!(compose_week(&ctx.cfg, &mut report, &inputs, false).await);
        let reqs = server.requests();
        assert_eq!(reqs.len(), 1);
        let req = &reqs[0];
        assert_eq!(
            req.headers.get("authorization").map(String::as_str),
            Some("Bearer oc_sk_compose_test")
        );
        let session = req
            .headers
            .get("x-opencode-session")
            .expect("x-opencode-session header");
        assert!(session.starts_with("ses_recap_"), "session header: {session}");
        let ua = req.headers.get("user-agent").expect("user-agent header");
        assert!(ua.starts_with("recap/"), "user-agent: {ua}");

        let body: Value = serde_json::from_str(&req.body).unwrap();
        assert_eq!(body["max_tokens"], 8000);
        assert_eq!(body["reasoning_effort"], "none");
        let user_content = body["messages"][1]["content"].as_str().unwrap();
        let digest: Value = serde_json::from_str(user_content).unwrap();
        assert_eq!(digest["range_start"], "2026-12-21");
        assert_eq!(digest["range_end"], "2026-12-27");
        assert_eq!(digest["timezone"], "UTC");
        let projects = digest["projects"].as_array().unwrap();
        assert_eq!(projects.len(), 2);
        assert_eq!(projects[0]["project"], "billing-api");
        let sessions = projects[0]["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0]["date"], "2026-12-24");
        assert_eq!(sessions[0]["session"], "aaaaaaaa");
        assert_eq!(sessions[0]["commit_count"], 2);
        assert_eq!(
            sessions[0]["commits"],
            json!(["Handle session expiry in auth", "Add login retry"])
        );
        assert_eq!(sessions[1]["date"], "2026-12-25");
        assert_eq!(sessions[1]["session"], "cccccccc");
        assert_eq!(projects[1]["project"], "web-app");

        let billing = &report.projects[0];
        assert_eq!(billing.outcomes.len(), 2);
        assert_eq!(
            billing.outcomes[0].text,
            "Shipped login timeout fixes across 2 sessions (2 commits) and merged MR !7."
        );
        assert_eq!(billing.outcomes[0].session_ids, vec!["ses_aaaaaaaa1111"]);
        for id in ["evt_a1", "evt_a2", "evt_a3", "evt_a5"] {
            assert!(
                billing.outcomes[0].event_ids.contains(&id.to_string()),
                "missing evidence {id}"
            );
        }
        assert!(!billing.outcomes[0].event_ids.contains(&"evt_c2".to_string()));
        // Unknown citation fell back to every session of the project.
        assert_eq!(
            billing.outcomes[1].session_ids,
            vec!["ses_aaaaaaaa1111", "ses_cccccccc4444"]
        );
        for id in ["evt_a1", "evt_a2", "evt_a3", "evt_a5", "evt_c1", "evt_c2"] {
            assert!(
                billing.outcomes[1].event_ids.contains(&id.to_string()),
                "missing wide evidence {id}"
            );
        }

        // Theme rewritten only for the returned project; omitted project keeps
        // its deterministic theme line and outcome.
        assert_eq!(report.themes[0], "billing-api: Auth stability");
        assert_eq!(
            report.themes[1],
            "web-app: 1 session(s), 0 commit(s) across 1 day(s)"
        );
        let web = &report.projects[1];
        assert_eq!(web.outcomes.len(), 1);
        assert_eq!(web.outcomes[0].text, "Deterministic web outcome");

        // `recurring_blockers: []` keeps deterministic blockers; next_week replaced.
        assert_eq!(
            report.recurring_blockers,
            vec![RecurringBlocker {
                text: "Blocked: CI flake".to_string(),
                days: 3,
            }]
        );
        assert_eq!(
            report.next_week,
            vec![
                NextItem {
                    text: "Verify retry backoff in staging".to_string(),
                    kind: "continue".to_string(),
                },
                NextItem {
                    text: "Decide retry tuning".to_string(),
                    kind: "follow_up".to_string(),
                },
            ]
        );

        // Markdown re-rendered from the composed content.
        assert!(report.markdown.contains("billing-api: Auth stability"));
        assert!(report.markdown.contains("Shipped login timeout fixes"));
        assert!(report.markdown.contains("Deterministic web outcome"));
        assert!(report.markdown.contains("Continue: Verify retry backoff in staging"));
        assert!(report.markdown.contains("Blocked: CI flake (3 days)"));
        assert!(!report.markdown.contains("Continue deterministic"));
    }

    #[tokio::test]
    async fn compose_week_invalid_retries_then_falls_back() {
        let _lock = env_lock();
        let (mut report, inputs) = week_fixture();
        let before = report.clone();
        let partial = json!({
            "projects": [{
                "project": "billing-api",
                "theme": "Auth stability",
                "bullets": [{"text": "Repaired weekly summary for billing.", "sessions": ["zzzz"]}]
            }],
            "recurring_blockers": [],
            "next_week": []
        })
        .to_string();
        let server = MockServer::start(vec![chat_ok("not json at all"), chat_ok(&partial)]);
        let ctx = go_compose_env(&server);

        assert!(compose_week(&ctx.cfg, &mut report, &inputs, false).await);
        let reqs = server.requests();
        assert_eq!(reqs.len(), 2);
        let retry_body: Value = serde_json::from_str(&reqs[1].body).unwrap();
        let retry_msgs = retry_body["messages"].as_array().unwrap();
        assert_eq!(retry_msgs.len(), 4);
        assert_eq!(retry_msgs[2]["role"], "assistant");
        assert!(retry_msgs[3]["content"]
            .as_str()
            .unwrap()
            .contains("weekly recap JSON"));
        assert_eq!(
            report.projects[0].outcomes[0].text,
            "Repaired weekly summary for billing."
        );
        assert_eq!(
            report.projects[0].outcomes[0].session_ids,
            vec!["ses_aaaaaaaa1111", "ses_cccccccc4444"]
        );
        assert_eq!(report.projects[1].outcomes, before.projects[1].outcomes);
        assert_eq!(report.next_week, before.next_week);

        // Invalid twice: deterministic report untouched, 2 requests.
        let (mut report2, inputs2) = week_fixture();
        let before2 = report2.clone();
        let server2 = MockServer::start(vec![chat_ok("nope"), chat_ok("still nope")]);
        let ctx2 = go_compose_env(&server2);
        assert!(!compose_week(&ctx2.cfg, &mut report2, &inputs2, false).await);
        assert_eq!(server2.requests().len(), 2);
        assert_eq!(report2, before2);
    }

    #[tokio::test]
    async fn compose_week_http_error_and_non_llm_provider_do_not_call() {
        let _lock = env_lock();
        let server = MockServer::start(vec![json_response(
            500,
            r#"{"error":{"message":"boom"}}"#,
        )]);
        let ctx = go_compose_env(&server);
        let (mut report, inputs) = week_fixture();
        let before = report.clone();
        assert!(!compose_week(&ctx.cfg, &mut report, &inputs, false).await);
        assert_eq!(server.requests().len(), 1);
        assert_eq!(report, before);

        let server2 = MockServer::start(Vec::new());
        let mut cfg = ctx.cfg.clone();
        cfg.summarizer.provider = "deterministic".to_string();
        let (mut report2, inputs2) = week_fixture();
        let before2 = report2.clone();
        assert!(!compose_week(&cfg, &mut report2, &inputs2, false).await);
        assert!(server2.requests().is_empty());
        assert_eq!(report2, before2);
    }

    fn standup_fixture() -> (StandupReport, Vec<SessionInput>, Vec<SessionInput>) {
        let y_summary = SessionSummary {
            goal: "Fix login timeout".to_string(),
            outcome: "Committed 1: Handle session expiry".to_string(),
            project: "billing-api".to_string(),
            ..Default::default()
        };
        let y = SessionInput {
            session: session_at(
                "ses_aaaaaaaa1111",
                y_summary,
                "2026-12-24T02:00:00Z",
                "2026-12-24T03:00:00Z",
            ),
            events: vec![
                event("evt_a1", "prompt", "Fix login timeout", json!({})),
                event("evt_a2", "git_commit", "Handle session expiry in auth", json!({})),
                event("evt_err", "tool_error", "CI flake failed", json!({})),
            ],
        };
        let t_summary = SessionSummary {
            goal: "Refactor nav bar".to_string(),
            outcome: "Committed 1: Fix nav layout".to_string(),
            project: "web-app".to_string(),
            ..Default::default()
        };
        let t = SessionInput {
            session: session_at(
                "ses_bbbbbbbb2222",
                t_summary,
                "2026-12-25T06:00:00Z",
                "2026-12-25T07:00:00Z",
            ),
            events: vec![
                event("evt_b1", "prompt", "Refactor nav bar", json!({})),
                event("evt_b2", "git_commit", "Fix nav layout", json!({})),
            ],
        };
        let report = StandupReport {
            date: "2026-12-25".to_string(),
            timezone: "UTC".to_string(),
            yesterday: DaySection {
                date: "2026-12-24".to_string(),
                projects: vec![ProjectReport {
                    project: "billing-api".to_string(),
                    completed: vec![ReportBullet {
                        text: "Deterministic billing".to_string(),
                        session_ids: vec!["ses_aaaaaaaa1111".to_string()],
                        event_ids: vec!["evt_a2".to_string()],
                    }],
                    in_progress: vec![ReportBullet {
                        text: "In progress billing".to_string(),
                        session_ids: vec![],
                        event_ids: vec![],
                    }],
                    loose_ends: vec![ReportBullet {
                        text: "Blocked: CI flake".to_string(),
                        session_ids: vec!["ses_aaaaaaaa1111".to_string()],
                        event_ids: vec!["evt_err".to_string()],
                    }],
                }],
            },
            today: DaySection {
                date: "2026-12-25".to_string(),
                projects: vec![ProjectReport {
                    project: "web-app".to_string(),
                    completed: vec![ReportBullet {
                        text: "Deterministic web".to_string(),
                        session_ids: vec!["ses_bbbbbbbb2222".to_string()],
                        event_ids: vec!["evt_b2".to_string()],
                    }],
                    in_progress: vec![],
                    loose_ends: vec![],
                }],
            },
            blockers: vec![BlockerItem {
                project: "billing-api".to_string(),
                text: "Blocked: CI flake".to_string(),
                session_ids: vec!["ses_aaaaaaaa1111".to_string()],
                event_ids: vec!["evt_err".to_string()],
            }],
        };
        (report, vec![y], vec![t])
    }

    fn standup_reply() -> String {
        json!({
            "yesterday": [{
                "project": "billing-api",
                "bullets": [{"text": "Finished login timeout work and shipped session expiry.", "sessions": ["aaaaaaaa"]}]
            }],
            "today": [{
                "project": "web-app",
                "bullets": [{"text": "Refactored nav bar layout.", "sessions": ["zzzz"]}]
            }],
            "blockers": [{
                "text": "CI flake is blocking billing verification",
                "project": "billing-api",
                "sessions": ["aaaaaaaa"]
            }]
        })
        .to_string()
    }

    #[tokio::test]
    async fn compose_standup_applies_narration_and_preserves_evidence() {
        let _lock = env_lock();
        let (mut report, y_inputs, t_inputs) = standup_fixture();
        let server = MockServer::start(vec![chat_ok(&standup_reply())]);
        let ctx = go_compose_env(&server);

        assert!(compose_standup(&ctx.cfg, &mut report, &y_inputs, &t_inputs, false).await);
        let reqs = server.requests();
        assert_eq!(reqs.len(), 1);
        let body: Value = serde_json::from_str(&reqs[0].body).unwrap();
        assert_eq!(body["max_tokens"], 8000);
        assert_eq!(body["reasoning_effort"], "none");
        let user_content = body["messages"][1]["content"].as_str().unwrap();
        let digest: Value = serde_json::from_str(user_content).unwrap();
        assert_eq!(digest["date"], "2026-12-25");
        assert_eq!(digest["timezone"], "UTC");
        assert_eq!(digest["yesterday"]["date"], "2026-12-24");
        assert_eq!(digest["today"]["date"], "2026-12-25");
        assert_eq!(digest["yesterday"]["projects"][0]["project"], "billing-api");
        assert_eq!(
            digest["yesterday"]["projects"][0]["sessions"][0]["date"],
            "2026-12-24"
        );
        assert_eq!(
            digest["yesterday"]["projects"][0]["sessions"][0]["session"],
            "aaaaaaaa"
        );
        assert_eq!(digest["today"]["projects"][0]["project"], "web-app");
        assert_eq!(digest["blockers"][0]["project"], "billing-api");
        assert_eq!(digest["blockers"][0]["text"], "Blocked: CI flake");

        let y = &report.yesterday.projects[0];
        assert_eq!(y.completed.len(), 1);
        assert_eq!(
            y.completed[0].text,
            "Finished login timeout work and shipped session expiry."
        );
        assert!(y.in_progress.is_empty());
        assert!(y.loose_ends.is_empty());
        assert_eq!(y.completed[0].session_ids, vec!["ses_aaaaaaaa1111"]);
        for id in ["evt_a1", "evt_a2", "evt_err"] {
            assert!(
                y.completed[0].event_ids.contains(&id.to_string()),
                "missing yesterday evidence {id}"
            );
        }

        let t = &report.today.projects[0];
        assert_eq!(t.completed.len(), 1);
        assert_eq!(t.completed[0].text, "Refactored nav bar layout.");
        assert_eq!(t.completed[0].session_ids, vec!["ses_bbbbbbbb2222"]);
        for id in ["evt_b1", "evt_b2"] {
            assert!(
                t.completed[0].event_ids.contains(&id.to_string()),
                "missing today evidence {id}"
            );
        }

        assert_eq!(report.blockers.len(), 1);
        assert_eq!(report.blockers[0].project, "billing-api");
        assert_eq!(
            report.blockers[0].text,
            "CI flake is blocking billing verification"
        );
        assert_eq!(report.blockers[0].session_ids, vec!["ses_aaaaaaaa1111"]);
        for id in ["evt_a1", "evt_a2", "evt_err"] {
            assert!(
                report.blockers[0].event_ids.contains(&id.to_string()),
                "missing blocker evidence {id}"
            );
        }

        let md = crate::commands::standup::render_standup_plain(&report);
        assert!(md.contains("Finished login timeout work and shipped session expiry."));
        assert!(md.contains("Refactored nav bar layout."));
        assert!(md.contains("- [billing-api] CI flake is blocking billing verification [aaaaaaaa]"));
        assert!(!md.contains("Deterministic billing"));
    }

    #[tokio::test]
    async fn compose_standup_empty_blockers_clears_and_absent_blockers_keeps() {
        let _lock = env_lock();
        let clear_reply = json!({
            "yesterday": [{"project": "billing-api", "bullets": [{"text": "Yesterday standup.", "sessions": ["aaaaaaaa"]}]}],
            "today": [{"project": "web-app", "bullets": [{"text": "Today standup.", "sessions": ["bbbbbbbb"]}]}],
            "blockers": []
        })
        .to_string();
        let keep_reply = json!({
            "yesterday": [{"project": "billing-api", "bullets": [{"text": "Yesterday standup.", "sessions": ["aaaaaaaa"]}]}],
            "today": [{"project": "web-app", "bullets": [{"text": "Today standup.", "sessions": ["bbbbbbbb"]}]}]
        })
        .to_string();
        let server = MockServer::start(vec![chat_ok(&clear_reply), chat_ok(&keep_reply)]);
        let ctx = go_compose_env(&server);

        let (mut r1, y1, t1) = standup_fixture();
        assert!(compose_standup(&ctx.cfg, &mut r1, &y1, &t1, false).await);
        assert!(r1.blockers.is_empty());
        assert_eq!(r1.yesterday.projects[0].completed[0].text, "Yesterday standup.");
        assert_eq!(r1.today.projects[0].completed[0].text, "Today standup.");

        let (mut r2, y2, t2) = standup_fixture();
        let blocker_before = r2.blockers.clone();
        assert!(compose_standup(&ctx.cfg, &mut r2, &y2, &t2, false).await);
        assert_eq!(r2.blockers, blocker_before);
        assert_eq!(r2.today.projects[0].completed[0].text, "Today standup.");
        assert_eq!(server.requests().len(), 2);
    }

    #[tokio::test]
    async fn compose_standup_invalid_twice_falls_back_untouched() {
        let _lock = env_lock();
        let server = MockServer::start(vec![chat_ok("nope"), chat_ok("still nope")]);
        let ctx = go_compose_env(&server);
        let (mut report, y_inputs, t_inputs) = standup_fixture();
        let before = report.clone();
        assert!(!compose_standup(&ctx.cfg, &mut report, &y_inputs, &t_inputs, false).await);
        assert_eq!(server.requests().len(), 2);
        assert_eq!(report, before);

        let server2 = MockServer::start(Vec::new());
        let mut cfg = ctx.cfg.clone();
        cfg.summarizer.provider = "deterministic".to_string();
        let (mut report2, y2, t2) = standup_fixture();
        let before2 = report2.clone();
        assert!(!compose_standup(&cfg, &mut report2, &y2, &t2, false).await);
        assert!(server2.requests().is_empty());
        assert_eq!(report2, before2);
    }
}
