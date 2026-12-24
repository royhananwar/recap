//! `recap doctor`: inspect config, source paths and database status.

use crate::config::{self, Config};
use crate::db::Db;
use anyhow::Result;
use std::path::Path;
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
