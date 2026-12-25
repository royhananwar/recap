//! Configuration loading, defaults and path resolution.

use crate::util::{expand_tilde, home_dir, parse_tz, system_timezone_name};
use anyhow::{Context, Result};
use chrono_tz::Tz;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const DEFAULT_CONFIG_TOML: &str = r#"# Recap configuration
# Location: ~/.config/recap/config.toml

[general]
# IANA timezone name. Omit to use the system timezone.
# timezone = "Asia/Jakarta"
session_gap_minutes = 25
merge_same_project_minutes = 10
chrome_lookback_days = 14

[collectors.claude_code]
enabled = true
# path = "~/.claude/projects"

[collectors.opencode]
enabled = true
# path = "~/.local/share/opencode/opencode.db"

[collectors.gitlab]
# GitLab activity via the glab CLI (uses your existing glab login; opt-in network access).
enabled = false
# host = "gitlab.com"     # omit to use glab's default host
# binary = "glab"

[collectors.chrome]
# Work-only Chrome collection arrives in M3. Settings are kept for forward compatibility.
enabled = true
profile = "Default"
work_only = true
work_domains = ["github.com", "mail.google.com", "docs.google.com"]
exclude_domains = ["localhost", "127.0.0.1"]
work_hours_only = false

[collectors.git]
enabled = true
scan_roots = ["~/Code", "~/Projects"]

[summarizer]
# deterministic | disabled | opencode-go | local (any OpenAI-compatible endpoint)
provider = "deterministic"
# `recap llm connect` sets provider/endpoint/model for OpenCode Go for you.
endpoint = "https://opencode.ai/inference/go/openai/v1"
model = "deepseek-v4.1-flash"
fallback = "deterministic"
# api_key_env = "OPENCODE_API_KEY"
"#;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Config {
    pub general: GeneralConfig,
    pub collectors: CollectorsConfig,
    pub summarizer: SummarizerConfig,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            general: GeneralConfig::default(),
            collectors: CollectorsConfig::default(),
            summarizer: SummarizerConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct GeneralConfig {
    pub timezone: Option<String>,
    pub session_gap_minutes: u32,
    pub merge_same_project_minutes: u32,
    pub chrome_lookback_days: u32,
}

impl Default for GeneralConfig {
    fn default() -> Self {
        Self {
            timezone: None,
            session_gap_minutes: 25,
            merge_same_project_minutes: 10,
            chrome_lookback_days: 14,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(default)]
pub struct CollectorsConfig {
    pub claude_code: ClaudeCodeConfig,
    pub opencode: OpencodeConfig,
    pub gitlab: GitlabConfig,
    pub chrome: ChromeConfig,
    pub git: GitConfig,
}

/// GitLab activity via the `glab` CLI. Opt-in because it performs network calls.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct GitlabConfig {
    pub enabled: bool,
    pub binary: String,
    /// Hostname passed to `glab api --hostname`; `None` uses glab's default host.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
}

impl Default for GitlabConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            binary: "glab".to_string(),
            host: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ClaudeCodeConfig {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

impl Default for ClaudeCodeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            path: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct OpencodeConfig {
    pub enabled: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

impl Default for OpencodeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            path: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ChromeConfig {
    pub enabled: bool,
    pub profile: String,
    pub work_only: bool,
    pub work_domains: Vec<String>,
    pub exclude_domains: Vec<String>,
    pub work_hours_only: bool,
}

impl Default for ChromeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            profile: "Default".to_string(),
            work_only: true,
            work_domains: vec![
                "github.com".to_string(),
                "mail.google.com".to_string(),
                "docs.google.com".to_string(),
            ],
            exclude_domains: vec!["localhost".to_string(), "127.0.0.1".to_string()],
            work_hours_only: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct GitConfig {
    pub enabled: bool,
    pub scan_roots: Vec<String>,
}

impl Default for GitConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            scan_roots: vec!["~/Code".to_string(), "~/Projects".to_string()],
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct SummarizerConfig {
    pub provider: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub fallback: String,
    /// Env var holding the API key for `opencode-go` / `local` (defaults to `OPENCODE_API_KEY` for Go).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub api_key_env: Option<String>,
}

impl Default for SummarizerConfig {
    fn default() -> Self {
        Self {
            provider: "deterministic".to_string(),
            endpoint: Some("https://opencode.ai/inference/go/openai/v1".to_string()),
            model: Some("deepseek-v4.1-flash".to_string()),
            fallback: "deterministic".to_string(),
            api_key_env: None,
        }
    }
}

/// Directory holding config.toml. Overridable with `RECAP_CONFIG_DIR`.
pub fn config_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("RECAP_CONFIG_DIR") {
        return PathBuf::from(dir);
    }
    home_dir().join(".config").join("recap")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.toml")
}

/// Directory holding recap.db. Overridable with `RECAP_DATA_DIR`.
pub fn data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os("RECAP_DATA_DIR") {
        return PathBuf::from(dir);
    }
    home_dir().join(".local").join("share").join("recap")
}

pub fn db_path() -> PathBuf {
    data_dir().join("recap.db")
}

/// Load configuration, creating a documented default file on first run.
/// Returns `(config, path, created)`.
pub fn load() -> Result<(Config, PathBuf, bool)> {
    let path = config_path();
    if path.exists() {
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("failed to read config at {}", path.display()))?;
        let cfg: Config = toml::from_str(&text)
            .with_context(|| format!("failed to parse config at {}", path.display()))?;
        cfg.validate()?;
        return Ok((cfg, path, false));
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create config directory {}", parent.display()))?;
        set_dir_permissions(parent);
    }
    let cfg: Config = toml::from_str(DEFAULT_CONFIG_TOML).context("default config is invalid")?;
    std::fs::write(&path, DEFAULT_CONFIG_TOML)
        .with_context(|| format!("failed to write default config at {}", path.display()))?;
    set_file_permissions(&path);
    Ok((cfg, path, true))
}

impl Config {
    pub fn validate(&self) -> Result<()> {
        if self.general.session_gap_minutes == 0 {
            anyhow::bail!("general.session_gap_minutes must be at least 1");
        }
        if let Some(host) = &self.collectors.gitlab.host {
            let h = host.trim();
            if h.starts_with('-') || h.contains(char::is_whitespace) {
                anyhow::bail!(
                    "collectors.gitlab.host must be a bare hostname such as \"gitlab.com\" (got '{host}')"
                );
            }
        }
        Ok(())
    }

    /// Configured timezone name, falling back to the system timezone.
    pub fn resolved_timezone_name(&self) -> String {
        self.general
            .timezone
            .clone()
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(system_timezone_name)
    }

    pub fn resolved_timezone(&self) -> Result<Tz> {
        parse_tz(&self.resolved_timezone_name()).map_err(|e| anyhow::anyhow!(e))
    }

    /// Resolved Claude Code projects directory.
    pub fn claude_projects_dir(&self) -> PathBuf {
        if let Some(p) = &self.collectors.claude_code.path {
            return expand_tilde(p);
        }
        if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR") {
            if !dir.is_empty() {
                return PathBuf::from(dir).join("projects");
            }
        }
        home_dir().join(".claude").join("projects")
    }

    /// Resolved OpenCode database path (first existing candidate).
    pub fn opencode_db_path(&self) -> Option<PathBuf> {
        let mut candidates: Vec<PathBuf> = Vec::new();
        if let Ok(p) = std::env::var("OPENCODE_DB") {
            if !p.is_empty() {
                candidates.push(expand_tilde(&p));
            }
        }
        if let Some(p) = &self.collectors.opencode.path {
            candidates.push(expand_tilde(p));
        }
        if let Ok(xdg) = std::env::var("XDG_DATA_HOME") {
            if !xdg.is_empty() {
                candidates.push(PathBuf::from(xdg).join("opencode").join("opencode.db"));
            }
        }
        candidates.push(home_dir().join(".local/share/opencode/opencode.db"));
        candidates.push(
            home_dir()
                .join("Library/Application Support/opencode/opencode.db"),
        );
        candidates.push(
            home_dir()
                .join("Library/Application Support/com.opencode.opencode/opencode.db"),
        );
        candidates.into_iter().find(|p| p.is_file())
    }

    /// Resolved Chrome History database path (collector arrives in M3).
    #[allow(dead_code)]
    pub fn chrome_history_path(&self) -> PathBuf {
        home_dir()
            .join("Library/Application Support/Google/Chrome")
            .join(&self.collectors.chrome.profile)
            .join("History")
    }

    pub fn git_scan_roots(&self) -> Vec<PathBuf> {
        self.collectors
            .git
            .scan_roots
            .iter()
            .map(|p| expand_tilde(p))
            .filter(|p| p.is_dir())
            .collect()
    }
}

#[cfg(unix)]
pub fn set_dir_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700));
}

#[cfg(not(unix))]
pub fn set_dir_permissions(_path: &Path) {}

#[cfg(unix)]
pub fn set_file_permissions(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}

#[cfg(not(unix))]
pub fn set_file_permissions(_path: &Path) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_template_parses_and_matches_defaults() {
        let from_template: Config = toml::from_str(DEFAULT_CONFIG_TOML).unwrap();
        let defaults = Config::default();
        assert_eq!(from_template.general, defaults.general);
        assert_eq!(from_template.collectors, defaults.collectors);
        assert_eq!(from_template.summarizer, defaults.summarizer);
        assert!(from_template.validate().is_ok());
    }

    #[test]
    fn partial_config_uses_defaults() {
        let cfg: Config = toml::from_str("[general]\nsession_gap_minutes = 40\n").unwrap();
        assert_eq!(cfg.general.session_gap_minutes, 40);
        assert!(cfg.general.timezone.is_none());
        assert!(cfg.collectors.claude_code.enabled);
        assert_eq!(cfg.summarizer.provider, "deterministic");
        assert!(!cfg.collectors.chrome.work_hours_only);
        // GitLab access is opt-in (it makes network calls).
        assert!(!cfg.collectors.gitlab.enabled);
        assert_eq!(cfg.collectors.gitlab.binary, "glab");
        assert!(cfg.collectors.gitlab.host.is_none());
    }

    #[test]
    fn rejects_zero_gap() {
        let cfg: Config = toml::from_str("[general]\nsession_gap_minutes = 0\n").unwrap();
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn gitlab_host_must_be_a_bare_hostname() {
        let mut cfg = Config::default();
        cfg.collectors.gitlab.host = Some("gitlab.com".into());
        assert!(cfg.validate().is_ok());
        cfg.collectors.gitlab.host = Some("--help".into());
        assert!(cfg.validate().is_err());
        cfg.collectors.gitlab.host = Some("gitlab.com --evil".into());
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn effective_toml_roundtrips() {
        let cfg = Config::default();
        let text = toml::to_string_pretty(&cfg).unwrap();
        let back: Config = toml::from_str(&text).unwrap();
        assert_eq!(cfg, back);
    }

    #[test]
    fn timezone_resolution_prefers_config() {
        let mut cfg = Config::default();
        cfg.general.timezone = Some("Asia/Jakarta".into());
        assert_eq!(cfg.resolved_timezone_name(), "Asia/Jakarta");
        assert!(cfg.resolved_timezone().is_ok());
    }
}
