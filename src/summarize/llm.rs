//! OpenCode Go / OpenAI-compatible LLM phrasing provider (M5).
//!
//! The deterministic summarizer always runs first; this provider only rephrases
//! its text through an OpenAI-compatible Chat Completions endpoint. Every
//! failure falls back to the deterministic text (with one warning per category
//! per run) so phrasing never blocks a command and never invents content.

use super::deterministic::{summarize_session_rule, truncate_words};
use super::{ReportInput, SessionInput, Summarizer};
use crate::config::{config_dir, set_dir_permissions, set_file_permissions, Config};
use crate::models::{DailyReport, ReportBullet, SessionSummary};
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

const SESSION_SYSTEM_PROMPT: &str = r#"You rephrase work-session summaries for a developer's daily recap. Reply with ONLY a JSON object with exactly two string keys: "goal" and "outcome". Preserve the meaning, language, names, numbers, file names, commit hashes and ticket IDs. Do not invent facts. goal: at most 90 characters, one line. outcome: at most 160 characters, at most two sentences."#;

const SESSION_REPAIR_PROMPT: &str = r#"Your previous reply was not a valid JSON object with string keys "goal" and "outcome". Reply again with ONLY that JSON object — no markdown fences, no commentary."#;

const REPORT_SYSTEM_PROMPT: &str = r#"You polish bullet text for a developer's daily recap. You receive a JSON object {"bullets":[{"i":0,"text":"..."}]}. Reply with ONLY a JSON object of the same shape containing exactly one entry per input id (same ids, same count). Each text must be a concise single line (max 180 characters) that preserves the meaning, language, names, numbers, file names, commit hashes and ticket IDs; do not invent facts and do not add markdown."#;

const REPORT_REPAIR_PROMPT: &str = r#"Your previous reply did not match the required JSON shape {"bullets":[{"i":0,"text":"..."}]} with exactly one entry for each input id. Reply again with ONLY that JSON object — no markdown fences, no commentary."#;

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

fn session_request_messages(summary: &SessionSummary) -> Vec<Message> {
    vec![
        Message::new("system", SESSION_SYSTEM_PROMPT),
        Message::new("user", session_user_prompt(summary)),
    ]
}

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
struct SessionReply {
    goal: String,
    outcome: String,
}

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

    async fn chat(&self, messages: &[Message]) -> Result<String> {
        let is_go = self.provider == "opencode-go";
        let max_tokens = if is_go {
            GO_CHAT_MAX_TOKENS
        } else {
            LOCAL_CHAT_MAX_TOKENS
        };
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
        let project = input
            .session
            .summary
            .as_ref()
            .map(|s| s.project.trim().to_string())
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| "Unassigned".to_string());
        let mut det = summarize_session_rule(&input.session, &input.events, &project);
        let sid = crate::util::short_id(&input.session.id);

        self.vintro();
        self.vlog(&format!(
            "session {sid} [{project}] phrasing: \"{}\"",
            truncate_chars(&det.goal, 60)
        ));

        if let Some(reason) = self.missing_config_reason() {
            self.warn_once("config", &reason);
            self.vlog(&format!("session {sid} skipped: {reason} → deterministic"));
            return Ok(det);
        }

        let started = Instant::now();
        let messages = session_request_messages(&det);
        let reply = match self.chat(&messages).await {
            Ok(r) => r,
            Err(e) => {
                self.vlog(&format!(
                    "session {sid} request failed in {:.2}s: {e} → deterministic fallback",
                    started.elapsed().as_secs_f64()
                ));
                self.warn_once("session", &e.to_string());
                return Ok(det);
            }
        };
        let mut repaired = false;
        let parsed = match parse_session_rephrase(&reply) {
            Ok(pair) => Ok(pair),
            Err(_) => {
                repaired = true;
                self.vlog(&format!(
                    "session {sid} reply was not valid JSON → repair retry"
                ));
                let repair = session_repair_request_messages(&det, &reply);
                match self.chat(&repair).await {
                    Ok(reply2) => parse_session_rephrase(&reply2)
                        .map_err(|_| anyhow!("invalid JSON reply after retry")),
                    Err(e) => Err(e),
                }
            }
        };
        match parsed {
            Ok((goal, outcome)) => {
                det.goal = goal;
                det.outcome = outcome;
                let after = if repaired { " (after repair)" } else { "" };
                self.vlog(&format!(
                    "session {sid} ok{after} in {:.2}s → goal \"{}\"",
                    started.elapsed().as_secs_f64(),
                    truncate_chars(&det.goal, 70)
                ));
                Ok(det)
            }
            Err(e) => {
                self.vlog(&format!(
                    "session {sid} failed in {:.2}s: {e} → deterministic fallback",
                    started.elapsed().as_secs_f64()
                ));
                self.warn_once("session", &e.to_string());
                Ok(det)
            }
        }
    }
    async fn summarize_report(&self, input: ReportInput) -> Result<String> {
        let mut report =
            crate::report::daily::build_daily_report(&input.date, &input.timezone, &input.sessions);
        let _ = self.phrase_report(&mut report).await;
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

    // ---- summarize_session behaviours -------------------------------------

    #[tokio::test]
    async fn session_rephrase_applies_and_request_shape() {
        let server = MockServer::start(vec![chat_ok(
            r#"{"goal":"Fix login timeout bug in auth","outcome":"Updated auth.rs and verified with cargo test."}"#,
        )]);
        let s = test_summarizer(&server, "test-model-1");
        let out = s.summarize_session(sample_session_input()).await.unwrap();
        assert_eq!(out.goal, "Fix login timeout bug in auth");
        assert_eq!(out.outcome, "Updated auth.rs and verified with cargo test.");
        assert_eq!(out.project, "billing-api");
        assert_eq!(out.files_touched, vec!["/repo/src/auth.rs".to_string()]);
        assert_eq!(out.commands_run, vec!["cargo test".to_string()]);
        assert_eq!(out.blockers, vec!["tests failed".to_string()]);
        assert!(out.open_questions.is_empty());
        assert_eq!(out.confidence, 1.0);

        let reqs = server.requests();
        assert_eq!(reqs.len(), 1);
        let req = &reqs[0];
        assert_eq!(req.method, "POST");
        assert_eq!(req.path, "/openai/v1/chat/completions");
        assert_eq!(
            req.headers.get("authorization").map(String::as_str),
            Some("Bearer test-key")
        );
        let session_header = req
            .headers
            .get("x-opencode-session")
            .expect("x-opencode-session header");
        assert!(session_header.starts_with("ses_recap_"), "{session_header}");
        assert_eq!(session_header.len(), "ses_recap_".len() + 16);
        let expected_ua = format!("recap/{}", env!("CARGO_PKG_VERSION"));
        assert_eq!(
            req.headers.get("user-agent").map(String::as_str),
            Some(expected_ua.as_str())
        );

        let body: Value = serde_json::from_str(&req.body).unwrap();
        assert_eq!(body["model"], "test-model-1");
        assert_eq!(body["temperature"], 0.2);
        // OpenCode Go: reasoning disabled so the reasoning model does not spend
        // the whole budget on hidden thinking, with room for the reply JSON.
        assert_eq!(body["max_tokens"], 3000);
        assert_eq!(body["reasoning_effort"], "none");
        assert_eq!(body["stream"], false);
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 2);
        assert_eq!(messages[0]["role"], "system");
        assert!(messages[0]["content"].as_str().unwrap().contains("\"goal\""));
        assert_eq!(messages[1]["role"], "user");
        let user_content = messages[1]["content"].as_str().unwrap();
        assert!(user_content.contains("Fix login timeout bug"), "{user_content}");
        assert!(user_content.contains("Modified 1 files: auth.rs"), "{user_content}");
        let payload: Value = serde_json::from_str(user_content).unwrap();
        assert_eq!(payload["goal"], "Fix login timeout bug");
        assert_eq!(payload["outcome"], "Modified 1 files: auth.rs");
        assert_eq!(payload["project"], "billing-api");
        assert_eq!(payload["files_touched"], json!(["/repo/src/auth.rs"]));
        assert_eq!(payload["commands_run"], json!(["cargo test"]));
        assert_eq!(payload["blockers"], json!(["tests failed"]));
        assert_eq!(payload["open_questions"], json!([]));
        assert!(!req.body.contains("payload_marker_xyz"));
        assert!(!req.body.contains("raw prompt text marker"));
    }

    #[tokio::test]
    async fn session_repair_retry_succeeds() {
        let server = MockServer::start(vec![
            chat_ok("not json at all"),
            chat_ok("```json\n{\"goal\":\"Rephrased goal\",\"outcome\":\"Rephrased outcome.\"}\n```"),
        ]);
        let s = test_summarizer(&server, "test-model-1");
        let out = s.summarize_session(sample_session_input()).await.unwrap();
        assert_eq!(out.goal, "Rephrased goal");
        assert_eq!(out.outcome, "Rephrased outcome.");

        let reqs = server.requests();
        assert_eq!(reqs.len(), 2);
        let second: Value = serde_json::from_str(&reqs[1].body).unwrap();
        let messages = second["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[2]["role"], "assistant");
        assert_eq!(messages[2]["content"], "not json at all");
        assert_eq!(messages[3]["role"], "user");
        assert!(messages[3]["content"]
            .as_str()
            .unwrap()
            .contains("Reply again with ONLY that JSON object"));
    }

    #[tokio::test]
    async fn session_invalid_twice_falls_back_to_deterministic() {
        let server = MockServer::start(vec![
            chat_ok("nope"),
            chat_ok("{\"goal\":\"\",\"outcome\":\"x\"}"),
        ]);
        let s = test_summarizer(&server, "test-model-1");
        let out = s.summarize_session(sample_session_input()).await.unwrap();
        assert_eq!(out.goal, "Fix login timeout bug");
        assert_eq!(out.outcome, "Modified 1 files: auth.rs");
        assert_eq!(server.requests().len(), 2);
    }

    #[tokio::test]
    async fn session_http_500_falls_back_after_one_request() {
        let server = MockServer::start(vec![json_response(500, r#"{"error":{"message":"boom"}}"#)]);
        let s = test_summarizer(&server, "test-model-1");
        let out = s.summarize_session(sample_session_input()).await.unwrap();
        assert_eq!(out.goal, "Fix login timeout bug");
        assert_eq!(out.outcome, "Modified 1 files: auth.rs");
        assert_eq!(server.requests().len(), 1);
    }

    #[tokio::test]
    async fn missing_config_skips_network_for_go_and_local() {
        let server = MockServer::start(Vec::new());
        let go = LlmSummarizer::for_test("opencode-go", &server.url(), "m", None);
        assert_eq!(
            go.missing_config_reason().as_deref(),
            Some("no API key configured (run `recap llm connect`)")
        );
        let out = go.summarize_session(sample_session_input()).await.unwrap();
        assert_eq!(out.goal, "Fix login timeout bug");
        let mut report =
            crate::report::daily::build_daily_report("2026-12-25", "UTC", &[sample_session_input()]);
        let before = report.markdown.clone();
        assert!(!go.phrase_report(&mut report).await.unwrap());
        assert_eq!(report.markdown, before);

        let local = LlmSummarizer::for_test("local", "", "m", None);
        assert_eq!(
            local.missing_config_reason().as_deref(),
            Some("no endpoint configured for the local summarizer")
        );
        let out = local.summarize_session(sample_session_input()).await.unwrap();
        assert_eq!(out.goal, "Fix login timeout bug");
        assert!(server.requests().is_empty());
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

    #[tokio::test]
    async fn summarize_report_applies_phrasing_to_markdown() {
        let inputs = report_session_inputs();
        let tmp_report =
            crate::report::daily::build_daily_report("2026-12-25", "UTC", &inputs);
        let count = bullets_in_order(&tmp_report).len();
        let reply = json!({
            "bullets": (0..count)
                .map(|i| json!({"i": i, "text": format!("Rephrased report line {i}")}))
                .collect::<Vec<_>>()
        })
        .to_string();
        let server = MockServer::start(vec![chat_ok(&reply)]);
        let s = test_summarizer(&server, "test-model-1");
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
        assert!(md.contains("Rephrased report line 0"), "{md}");
        assert!(md.contains("## billing-api"), "{md}");
        assert!(md.contains("## web-app"), "{md}");
        assert!(md.contains("[aaaaaaaa]"), "{md}");
        assert!(!md.contains("Fix login timeout — committed"), "{md}");
        assert_eq!(server.requests().len(), 1);
    }
}
