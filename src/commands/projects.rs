//! `recap projects`, `recap project alias`, `recap project rename`.

use crate::config::Config;
use crate::db::Db;
use crate::util::{basename, expand_tilde, normalize_path};
use anyhow::Result;

pub fn list_projects(db: &Db, json: bool) -> Result<()> {
    let projects = db.list_projects()?;
    if json {
        println!("{}", serde_json::to_string_pretty(&projects)?);
        return Ok(());
    }
    if projects.is_empty() {
        println!("No projects yet. Run `recap today` or `recap reindex` first.");
        return Ok(());
    }
    for project in projects {
        let aliases = if project.aliases.is_empty() {
            "-".to_string()
        } else {
            project.aliases.join(", ")
        };
        println!(
            "{}  {}  {}  aliases: {}",
            project.name,
            project.id,
            project.root_path.as_deref().unwrap_or("-"),
            aliases
        );
    }
    Ok(())
}

pub fn alias(db: &Db, _cfg: &Config, project_ref: &str, alias: &str) -> Result<()> {
    let trimmed = alias.trim();
    if trimmed.is_empty() {
        anyhow::bail!("alias must not be empty");
    }

    let project = match db.find_project(project_ref)? {
        Some(project) => project,
        None => {
            // A bare path that exists on disk is treated as a new project root.
            let expanded = expand_tilde(project_ref);
            let absolute = if expanded.is_absolute() {
                expanded
            } else {
                std::env::current_dir()
                    .map(|cwd| cwd.join(&expanded))
                    .unwrap_or(expanded)
            };
            let candidate = normalize_path(&absolute);
            if candidate.is_dir() {
                let root = candidate.to_string_lossy().into_owned();
                let base = basename(&candidate);
                let name = if base.is_empty() { root.clone() } else { base };
                db.upsert_project_by_root(&root, &name)?
            } else {
                anyhow::bail!("project '{project_ref}' not found (try `recap projects`)");
            }
        }
    };

    let already = project.name.eq_ignore_ascii_case(trimmed)
        || project
            .aliases
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(trimmed));

    let updated = db.add_alias(&project.id, trimmed)?;
    if already {
        println!(
            "Alias '{trimmed}' already present on project '{}' ({})",
            updated.name, updated.id
        );
    } else {
        println!(
            "Added alias '{trimmed}' to project '{}' ({})",
            updated.name, updated.id
        );
    }
    Ok(())
}

pub fn rename(db: &Db, project_ref: &str, new_name: &str) -> Result<()> {
    let project = db.rename_project(project_ref, new_name)?;
    println!("Renamed project {} to '{}'", project.id, project.name);
    Ok(())
}
