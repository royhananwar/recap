//! `recap llm connect|status|disconnect` (M5 commands).
//!
//! `connect` validates an OpenCode Go API key against the usage endpoint,
//! verifies the chosen model against the live model list, stores the key, and
//! patches `[summarizer]` in `config.toml` at the text level so comments and
//! unrelated sections survive. `status` is read-only and never fails on a
//! unavailable endpoint. `disconnect` deletes the stored key and switches the
//! provider back to `deterministic`.

use crate::config::{self, Config};
use crate::summarize::llm;
use anyhow::{anyhow, bail, Context, Result};
use std::io::{IsTerminal, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};

/// Default model written by `recap llm connect` when `--model` is not given.
const DEFAULT_MODEL: &str = llm::OPENCODE_GO_DEFAULT_MODEL;

/// Extract the first non-empty, trimmed line from piped stdin.
fn first_line_secret(text: &str) -> String {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("")
        .to_string()
}

/// Reject empty keys and keys containing whitespace (they are single tokens).
fn validate_key(key: &str) -> Result<String> {
    if key.is_empty() {
        bail!("no API key provided");
    }
    if key.chars().any(char::is_whitespace) {
        bail!("OpenCode Go API key must be a single token without whitespace");
    }
    Ok(key.to_string())
}

/// Read an API key without echoing it.
///
/// On a terminal: print the prompt, turn echo off via `stty`, read one line,
/// then always restore echo. When stdin is piped: use the first non-empty line.
fn read_secret(prompt: &str) -> Result<String> {
    if std::io::stdin().is_terminal() {
        eprint!("{prompt}");
        let _ = std::io::stderr().flush();
        // `stty` inherits stdin, so this operates on the controlling terminal.
        let echo_off = Command::new("stty")
            .arg("-echo")
            .stdin(Stdio::inherit())
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        let mut line = String::new();
        let read_result = std::io::stdin().read_line(&mut line);
        if echo_off {
            let _ = Command::new("stty")
                .arg("echo")
                .stdin(Stdio::inherit())
                .status();
        }
        eprintln!();
        read_result.context("failed to read API key from terminal")?;
        validate_key(line.trim())
    } else {
        let mut text = String::new();
        std::io::stdin()
            .read_to_string(&mut text)
            .context("failed to read API key from stdin")?;
        validate_key(&first_line_secret(&text))
    }
}

/// Whether `trimmed` is a `key = ...` / `key=...` assignment line for `key`.
fn is_key_line(trimmed: &str, key: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix(key) else {
        return false;
    };
    rest.trim_start().starts_with('=')
}

/// Patch `[summarizer]` keys in `text` at the line level, preserving every
/// other line (comments, other sections) byte-for-byte.
fn patch_summarizer_text(text: &str, updates: &[(&str, &str)]) -> String {
    let header_idx = text
        .lines()
        .position(|line| line.trim() == "[summarizer]");
    let Some(header_idx) = header_idx else {
        let mut out = text.to_string();
        if !out.is_empty() {
            if !out.ends_with('\n') {
                out.push('\n');
            }
            out.push('\n');
        }
        out.push_str("[summarizer]\n");
        for (key, value) in updates {
            out.push_str(&format!("{key} = \"{value}\"\n"));
        }
        return out;
    };

    let had_trailing_newline = text.ends_with('\n');
    let mut lines: Vec<String> = text.lines().map(str::to_string).collect();

    // Section runs from the line after the header to the next table header.
    let section_end = lines
        .iter()
        .enumerate()
        .skip(header_idx + 1)
        .find(|(_, line)| line.trim_start().starts_with('['))
        .map(|(idx, _)| idx)
        .unwrap_or(lines.len());

    let mut missing: Vec<(&str, &str)> = updates.to_vec();
    for line in lines
        .iter_mut()
        .take(section_end)
        .skip(header_idx + 1)
    {
        let trimmed = line.trim_start();
        for (key, value) in updates {
            if is_key_line(trimmed, key) {
                *line = format!("{key} = \"{value}\"");
                missing.retain(|(k, _)| k != key);
                break;
            }
        }
    }

    if !missing.is_empty() {
        // Insert after the section's last non-blank line, or right after the header.
        let insert_at = lines[header_idx + 1..section_end]
            .iter()
            .rposition(|line| !line.trim().is_empty())
            .map(|rel| header_idx + 1 + rel + 1)
            .unwrap_or(header_idx + 1);
        let new_lines: Vec<String> = missing
            .iter()
            .map(|(key, value)| format!("{key} = \"{value}\""))
            .collect();
        lines.splice(insert_at..insert_at, new_lines);
    }

    let mut out = lines.join("\n");
    if had_trailing_newline {
        out.push('\n');
    }
    out
}

/// Update keys in the `[summarizer]` table of `config.toml`, creating the file,
/// parent directories, or the table when absent. All values are TOML strings.
pub(crate) fn patch_summarizer_keys(path: &Path, updates: &[(&str, &str)]) -> Result<()> {
    let existed = path.exists();
    let text = if existed {
        std::fs::read_to_string(path)
            .with_context(|| format!("failed to read config at {}", path.display()))?
    } else {
        String::new()
    };
    let patched = patch_summarizer_text(&text, updates);

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("failed to create config directory {}", parent.display()))?;
        }
    }
    if !existed || patched != text {
        std::fs::write(path, &patched)
            .with_context(|| format!("failed to write config at {}", path.display()))?;
        if !existed {
            config::set_file_permissions(path);
        }
    }
    Ok(())
}

/// Join model ids with `, ` and cap the result at about `max_chars` characters.
fn join_ids_capped(ids: &[String], max_chars: usize) -> String {
    let mut out = String::new();
    for id in ids {
        let sep = if out.is_empty() { 0 } else { 2 };
        if !out.is_empty() && out.chars().count() + sep + id.chars().count() > max_chars {
            out.push_str(", …");
            break;
        }
        if !out.is_empty() {
            out.push_str(", ");
        }
        out.push_str(id);
    }
    if out.chars().count() > max_chars {
        let mut truncated: String = out.chars().take(max_chars).collect();
        truncated.push('…');
        return truncated;
    }
    out
}

/// Pick the model to write: explicit `--model` if given, else the default.
/// Never substitutes another model: if the live list lacks the chosen id we
/// error with the available chat models so the user can pick one.
pub(crate) fn choose_model(requested: Option<&str>, models: &[llm::ModelInfo]) -> Result<String> {
    let requested = requested.map(str::trim).filter(|m| !m.is_empty());
    let chosen = requested.unwrap_or(DEFAULT_MODEL).to_string();

    if models.is_empty() {
        if requested.is_some() {
            return Ok(chosen);
        }
        bail!("could not list OpenCode Go models; re-run with `recap llm connect --model <id>`");
    }

    if models.iter().any(|m| m.id == chosen) {
        return Ok(chosen);
    }

    let mut chat_ids: Vec<String> = models
        .iter()
        .filter(|m| m.kind.trim().eq_ignore_ascii_case("chat"))
        .map(|m| m.id.clone())
        .collect();
    if chat_ids.is_empty() {
        chat_ids = models.iter().map(|m| m.id.clone()).collect();
    }
    let list = join_ids_capped(&chat_ids, 300);
    let list = if list.is_empty() {
        "(none listed)".to_string()
    } else {
        list
    };
    bail!(
        "model '{chosen}' is not offered by your OpenCode Go account; available chat models: {list}. Re-run with `recap llm connect --model <id>` or edit [summarizer] model in config.toml."
    );
}

/// `recap llm connect [--model ID]`: validate and store a Go API key, then
/// enable phrased summaries in `config.toml`.
pub async fn connect(_cfg: &Config, cfg_path: &Path, model: Option<String>) -> Result<()> {
    let key = read_secret("Paste your OpenCode Go API key: ")?;
    let base = llm::opencode_go_base();
    let usage = llm::fetch_usage(&base, &key)
        .await
        .map_err(|err| anyhow!("OpenCode Go rejected the API key: {err:#}"))?;
    let models = llm::fetch_models(&base, Some(&key))
        .await
        .unwrap_or_default();
    // Validate the model before storing anything, so a bad choice stores no key.
    let chosen = choose_model(model.as_deref(), &models)?;
    let source = llm::store_opencode_go_key(&key)?;
    patch_summarizer_keys(
        cfg_path,
        &[
            ("provider", "opencode-go"),
            ("endpoint", llm::OPENCODE_GO_DEFAULT_ENDPOINT),
            ("model", &chosen),
            ("fallback", "deterministic"),
        ],
    )?;

    println!("Connected to OpenCode Go");
    println!("  key:      {}", source.label());
    println!("  model:    {chosen}   (change with --model or [summarizer] model in config.toml)");
    println!("  endpoint: {}", llm::OPENCODE_GO_DEFAULT_ENDPOINT);
    println!(
        "  usage:    rolling {}% · weekly {}% · monthly {}%",
        usage.rolling.percent, usage.weekly.percent, usage.monthly.percent
    );
    println!(
        "Phrased summaries are now on for `recap today`; deterministic fallback stays active, and `--no-llm` forces deterministic output."
    );
    Ok(())
}

/// `recap llm status`: show provider, model, endpoint, key source and usage.
/// Always succeeds (exit 0); an unreachable usage endpoint is reported inline.
pub async fn status(cfg: &Config) -> Result<()> {
    let provider = cfg.summarizer.provider.trim();
    let provider_display = if provider.is_empty() {
        "deterministic"
    } else {
        provider
    };
    let model = cfg
        .summarizer
        .model
        .clone()
        .map(|m| m.trim().to_string())
        .filter(|m| !m.is_empty())
        .unwrap_or_else(|| llm::OPENCODE_GO_DEFAULT_MODEL.to_string());
    let is_go = provider_display.eq_ignore_ascii_case("opencode-go");
    let endpoint = if is_go {
        llm::opencode_go_base()
    } else {
        cfg.summarizer
            .endpoint
            .clone()
            .map(|e| e.trim().to_string())
            .filter(|e| !e.is_empty())
            .unwrap_or_else(|| "(none)".to_string())
    };
    let key = llm::resolve_api_key(cfg);

    println!("LLM phrasing");
    println!("  provider: {provider_display}");
    println!("  model:    {model}");
    println!("  endpoint: {endpoint}");
    println!(
        "  api key:  {}",
        key.as_ref()
            .map(|info| info.source.label())
            .unwrap_or_else(|| "not found".to_string())
    );

    match (is_go, key) {
        (true, Some(info)) => {
            match llm::fetch_usage(&llm::opencode_go_base(), &info.key).await {
                Ok(usage) => {
                    println!(
                        "  usage:    rolling {}% ({}, resets {}) · weekly {}% ({}) · monthly {}% ({})",
                        usage.rolling.percent,
                        usage.rolling.status,
                        usage.rolling.resets_at,
                        usage.weekly.percent,
                        usage.weekly.resets_at,
                        usage.monthly.percent,
                        usage.monthly.resets_at
                    );
                }
                Err(err) => println!("  usage:    unavailable ({err:#})"),
            }
        }
        (true, None) => {
            println!("  usage:    unavailable (no API key — run `recap llm connect`)");
        }
        (false, _) => {
            println!(
                "  hint:     run `recap llm connect` to paste an OpenCode Go API key and enable phrased summaries."
            );
        }
    }
    Ok(())
}

/// `recap llm disconnect`: delete the stored key and switch the provider back
/// to deterministic summaries.
pub fn disconnect(cfg_path: &Path) -> Result<()> {
    let removed = llm::delete_opencode_go_key()?;
    patch_summarizer_keys(cfg_path, &[("provider", "deterministic")])?;
    if removed {
        println!("Disconnected: removed the stored OpenCode Go key. Summaries are deterministic again.");
    } else {
        println!("Disconnected: no stored key was found. Summaries are deterministic again.");
    }
    println!("Run `recap llm connect` to reconnect phrased summaries.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model_info(id: &str, kind: &str) -> llm::ModelInfo {
        llm::ModelInfo {
            id: id.to_string(),
            name: id.to_string(),
            kind: kind.to_string(),
            zdr: None,
            training: None,
        }
    }

    #[test]
    fn first_line_secret_takes_first_non_empty_trimmed_line() {
        assert_eq!(first_line_secret("oc_sk_abc\nsecond\n"), "oc_sk_abc");
        assert_eq!(first_line_secret("\n  \n  oc_sk_trim  \n"), "oc_sk_trim");
        assert_eq!(first_line_secret("   \n\t\n"), "");
        assert_eq!(first_line_secret(""), "");
    }

    #[test]
    fn validate_key_rejects_empty_and_whitespace() {
        assert!(validate_key("").is_err());
        assert!(validate_key("oc_sk_has space").is_err());
        assert_eq!(validate_key("oc_sk_ok").unwrap(), "oc_sk_ok");
    }

    #[test]
    fn patch_replaces_keys_and_preserves_comments() {
        let input = "\
# top comment
[general]
session_gap_minutes = 25

[summarizer]
# keep this comment
provider = \"deterministic\"
endpoint = \"https://old.example/v1\"
model = \"old-model\"
fallback = \"deterministic\"

# collectors comment
[collectors.git]
enabled = true
";
        let out = patch_summarizer_text(
            input,
            &[
                ("provider", "opencode-go"),
                ("endpoint", llm::OPENCODE_GO_DEFAULT_ENDPOINT),
                ("model", "deepseek-v4.1-flash"),
                ("fallback", "deterministic"),
            ],
        );
        let expected = "\
# top comment
[general]
session_gap_minutes = 25

[summarizer]
# keep this comment
provider = \"opencode-go\"
endpoint = \"https://opencode.ai/inference/go/openai/v1\"
model = \"deepseek-v4.1-flash\"
fallback = \"deterministic\"

# collectors comment
[collectors.git]
enabled = true
";
        assert_eq!(out, expected);
    }

    #[test]
    fn patch_inserts_missing_keys_after_last_content_line() {
        let input = "\
[summarizer]
provider = \"deterministic\"

[general]
timezone = \"Asia/Jakarta\"
";
        let out = patch_summarizer_text(input, &[("model", "deepseek-v4.1-flash"), ("fallback", "deterministic")]);
        let expected = "\
[summarizer]
provider = \"deterministic\"
model = \"deepseek-v4.1-flash\"
fallback = \"deterministic\"

[general]
timezone = \"Asia/Jakarta\"
";
        assert_eq!(out, expected);
    }

    #[test]
    fn patch_creates_summarizer_section_when_absent() {
        let input = "# cfg\n[general]\ntimezone = \"UTC\"\n";
        let out = patch_summarizer_text(input, &[("provider", "opencode-go"), ("model", "m")]);
        let expected = "\
# cfg
[general]
timezone = \"UTC\"

[summarizer]
provider = \"opencode-go\"
model = \"m\"
";
        assert_eq!(out, expected);
    }

    #[test]
    fn patch_leaves_other_sections_untouched_and_is_idempotent() {
        let input = "[general]\ntimezone = \"UTC\"\n\n[summarizer]\nprovider = \"deterministic\"\n";
        let updates = [
            ("provider", "opencode-go"),
            ("endpoint", llm::OPENCODE_GO_DEFAULT_ENDPOINT),
            ("model", "deepseek-v4.1-flash"),
            ("fallback", "deterministic"),
        ];
        let once = patch_summarizer_text(input, &updates);
        let twice = patch_summarizer_text(&once, &updates);
        assert_eq!(once, twice);
        assert!(once.starts_with("[general]\ntimezone = \"UTC\"\n\n[summarizer]\n"));
        assert!(once.contains("provider = \"opencode-go\"\n"));
    }

    #[test]
    fn patch_file_creates_missing_file_and_parents() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("config.toml");
        patch_summarizer_keys(&path, &[("provider", "opencode-go"), ("model", "m")]).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text, "[summarizer]\nprovider = \"opencode-go\"\nmodel = \"m\"\n");
        // Apply again: file unchanged, idempotent.
        patch_summarizer_keys(&path, &[("provider", "opencode-go"), ("model", "m")]).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }

    #[test]
    fn choose_model_uses_default_when_listed() {
        let models = vec![
            model_info("glm-5.4", "chat"),
            model_info("deepseek-v4.1-flash", "chat"),
        ];
        assert_eq!(choose_model(None, &models).unwrap(), "deepseek-v4.1-flash");
        assert_eq!(choose_model(Some("  "), &models).unwrap(), "deepseek-v4.1-flash");
    }

    #[test]
    fn choose_model_errors_when_default_missing_from_list() {
        let models = vec![model_info("glm-5.4", "chat"), model_info("kimi-k3", "chat")];
        let err = choose_model(None, &models).unwrap_err().to_string();
        assert!(err.contains("deepseek-v4.1-flash"), "unexpected: {err}");
        assert!(err.contains("glm-5.4, kimi-k3"), "unexpected: {err}");
        assert!(err.contains("--model"), "unexpected: {err}");
    }

    #[test]
    fn choose_model_honors_requested_when_listed() {
        let models = vec![model_info("glm-5.4", "chat"), model_info("deepseek-v4.1-flash", "chat")];
        assert_eq!(choose_model(Some("glm-5.4"), &models).unwrap(), "glm-5.4");
    }

    #[test]
    fn choose_model_errors_when_requested_missing_from_list() {
        let models = vec![model_info("glm-5.4", "chat")];
        let err = choose_model(Some("nope-model"), &models).unwrap_err().to_string();
        assert!(err.contains("'nope-model'"), "unexpected: {err}");
        assert!(err.contains("glm-5.4"), "unexpected: {err}");
    }

    #[test]
    fn choose_model_empty_list_requires_requested() {
        assert!(choose_model(None, &[]).is_err());
        assert_eq!(choose_model(Some("my-model"), &[]).unwrap(), "my-model");
    }

    #[test]
    fn join_ids_capped_truncates_long_lists() {
        let ids: Vec<String> = (0..100).map(|i| format!("model-{i:02}")).collect();
        let joined = join_ids_capped(&ids, 40);
        assert!(joined.chars().count() <= 42, "too long: {joined}");
        assert!(joined.ends_with('…'), "not truncated: {joined}");
    }
}
