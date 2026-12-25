//! `recap doctor`: inspect config, source paths and database status.

use crate::config::{self, Config};
use crate::db::Db;
use anyhow::Result;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

fn count_jsonl_files(dir: &Path) -> usize {
    if !dir.is_dir() {
        return 0;
    }
    WalkDir::new(dir)
        .into_iter()
        .filter_map(|entry| entry.ok())
        .filter(|entry| {
            entry.file_type().is_file()
                && entry.path().extension().and_then(|s| s.to_str()) == Some("jsonl")
        })
        .count()
}

/// Locate an executable named `binary` on `$PATH`. Returns the first match.
fn resolve_on_path(binary: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(binary))
        .find(|candidate| is_executable(candidate))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// Resolve the configured GitLab binary: explicit paths are used as-is,
/// bare names are searched on `$PATH`.
fn resolve_binary(binary: &str) -> Option<PathBuf> {
    if binary.contains('/') {
        let path = PathBuf::from(binary);
        if is_executable(&path) {
            Some(path)
        } else {
            None
        }
    } else {
        resolve_on_path(binary)
    }
}

/// First line of `<binary> --version`, trimmed and capped at 80 characters.
fn binary_version(path: &Path) -> Option<String> {
    let out = std::process::Command::new(path).arg("--version").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let first = stdout.lines().next().unwrap_or("").trim();
    if first.is_empty() {
        return None;
    }
    Some(first.chars().take(80).collect())
}

fn git_version() -> String {
    match std::process::Command::new("git").arg("--version").output() {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            let first = stdout.lines().next().unwrap_or("").trim();
            if first.is_empty() {
                "not found".to_string()
            } else {
                first.to_string()
            }
        }
        _ => "not found".to_string(),
    }
}

pub fn run(cfg: &Config, cfg_path: &Path, cfg_created: bool, db: &Db) -> Result<()> {
    println!("recap {}", env!("CARGO_PKG_VERSION"));
    println!(
        "config: {} ({})",
        cfg_path.display(),
        if cfg_created { "created default" } else { "existing" }
    );
    let schema = db.schema_version().unwrap_or(0);
    println!(
        "database: {} (schema v{schema})",
        config::db_path().display()
    );

    println!();
    println!("Claude Code:");
    let claude_dir = cfg.claude_projects_dir();
    println!("  enabled: {}", cfg.collectors.claude_code.enabled);
    println!("  path: {}", claude_dir.display());
    println!("  exists: {}", claude_dir.is_dir());
    println!("  jsonl files: {}", count_jsonl_files(&claude_dir));

    println!();
    println!("OpenCode:");
    println!("  enabled: {}", cfg.collectors.opencode.enabled);
    match cfg.opencode_db_path() {
        Some(path) => {
            let bytes = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            println!("  db: {}", path.display());
            println!(
                "  exists: true ({:.1} MB)",
                bytes as f64 / (1024.0 * 1024.0)
            );
        }
        None => println!("  db: not found"),
    }

    println!();
    println!("GitLab:");
    let gitlab = &cfg.collectors.gitlab;
    println!("  enabled: {}", gitlab.enabled);
    let resolved = resolve_binary(&gitlab.binary);
    match &resolved {
        Some(path) => match binary_version(path) {
            Some(version) => {
                println!(
                    "  binary: {} -> {} ({version})",
                    gitlab.binary,
                    path.display()
                );
            }
            None => println!("  binary: {} -> {}", gitlab.binary, path.display()),
        },
        None => println!("  binary: {} -> not found", gitlab.binary),
    }
    println!(
        "  host: {}",
        gitlab
            .host
            .as_deref()
            .filter(|h| !h.trim().is_empty())
            .unwrap_or("glab default")
    );
    if gitlab.enabled && resolved.is_none() {
        println!("  note: run 'glab auth login' or fix collectors.gitlab.binary");
    }

    println!();
    println!("Git:");
    println!("  enabled: {}", cfg.collectors.git.enabled);
    println!("  version: {}", git_version());
    let roots = cfg.git_scan_roots();
    let roots_display = if roots.is_empty() {
        "(none)".to_string()
    } else {
        roots
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    };
    println!("  scan roots: {roots_display}");
    let repos = crate::collectors::git::discover_repos(&roots);
    println!("  repos: {}", repos.len());

    println!();
    println!("Chrome:");
    println!("  collector not implemented in this build (planned for M3)");
    println!("  history path: {}", cfg.chrome_history_path().display());

    println!();
    println!("LLM summarizer:");
    let provider = cfg.summarizer.provider.trim();
    println!(
        "  provider: {}",
        if provider.is_empty() {
            "deterministic"
        } else {
            provider
        }
    );
    let model = cfg
        .summarizer
        .model
        .clone()
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| crate::summarize::llm::OPENCODE_GO_DEFAULT_MODEL.to_string());
    println!("  model: {model}");
    let key_label = crate::summarize::llm::resolve_api_key(cfg)
        .map(|info| info.source.label())
        .unwrap_or_else(|| "not found (deterministic fallback)".to_string());
    println!("  api key: {key_label}");

    println!();
    println!("Collector state:");
    let states = db.collector_states()?;
    if states.is_empty() {
        println!("  (none)");
    }
    for (source, cursor, last_run_at) in states {
        println!(
            "  {source}: {} ({})",
            last_run_at.as_deref().unwrap_or("-"),
            cursor.as_deref().unwrap_or("-")
        );
    }

    println!();
    println!("Events by source:");
    let counts = db.count_events_by_source()?;
    if counts.is_empty() {
        println!("  (none)");
    }
    for (source, count) in counts {
        println!("  {source}: {count}");
    }

    Ok(())
}
