//! Project seeding (from events and git scan roots) and per-event project inference.
//!
//! Scoring follows PRD §8.3 weights:
//! source folder/cwd 5, git repo root 5, git remote 4, edited file path 4,
//! branch 3, page title 3, search query 2, doc domain 1.
//! Confidence is `top / (top + runner_up)`; an event is assigned only when the
//! confidence reaches [`ASSIGN_THRESHOLD`].

use crate::collectors::git::{
    canonical_repo_root, discover_repos, git_root_for, origin_project_path,
};
use crate::config::Config;
use crate::db::Db;
use crate::models::{Event, Project};
use crate::util::{basename, home_dir, is_ancestor_of, is_path_under, normalize_path, slugify};
use anyhow::Result;
use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Source project folder / cwd (agent collectors).
pub const W_CWD: f64 = 5.0;
/// Git repository root (`git_commit.repo_root`).
pub const W_GIT_ROOT: f64 = 5.0;
/// Git remote URL alongside a matching repo root.
pub const W_GIT_REMOTE: f64 = 4.0;
/// GitLab project path (`project_path`) matches a project name/alias.
pub const W_GITLAB_PROJECT: f64 = 5.0;
/// Edited / read file path under a project root.
pub const W_FILE_PATH: f64 = 4.0;
/// Git branch mentions a project alias.
pub const W_BRANCH: f64 = 3.0;
/// Event title mentions a project alias.
pub const W_TITLE: f64 = 3.0;
/// Search query mentions a project alias (hooks, not emitted yet).
pub const W_SEARCH_QUERY: f64 = 2.0;
/// Document domain matches a project alias (hooks, not emitted yet).
pub const W_DOMAIN: f64 = 1.0;

/// Minimum confidence required to assign an event to its top-scoring project.
pub const ASSIGN_THRESHOLD: f64 = 0.6;

/// Share of the total score held by the best project.
///
/// `0.0` when there is no positive signal at all; `1.0` when there is no
/// competing runner-up; `0.5` on a tie.
pub fn confidence(top: f64, runner_up: f64) -> f64 {
    if top <= 0.0 {
        0.0
    } else {
        top / (top + runner_up.max(0.0))
    }
}

/// Seed projects from event payload paths and from git repositories discovered
/// under the configured scan roots. Returns every project in the database.
pub fn seed_projects(db: &Db, events: &[Event], cfg: &Config) -> Result<Vec<Project>> {
    let mut candidates: BTreeSet<PathBuf> = BTreeSet::new();
    // Working-directory signals only. File paths are too noisy to seed plain
    // (non-git) projects from (they point into ~/.cargo, ~/.nvm, temp dirs, ...).
    let mut dir_candidates: BTreeSet<PathBuf> = BTreeSet::new();
    for event in events {
        let payload: serde_json::Value =
            serde_json::from_str(&event.payload_json).unwrap_or(serde_json::Value::Null);
        for key in ["file_path", "cwd", "directory", "project_dir", "repo_root"] {
            if let Some(raw) = payload.get(key).and_then(|v| v.as_str()) {
                let raw = raw.trim();
                if raw.is_empty() {
                    continue;
                }
                let path = Path::new(raw);
                if path.is_absolute() {
                    let normalized = normalize_path(path);
                    candidates.insert(normalized.clone());
                    if matches!(key, "cwd" | "directory" | "project_dir") {
                        dir_candidates.insert(normalized);
                    }
                }
            }
        }
    }
    if cfg.collectors.git.enabled {
        for repo in discover_repos(&cfg.git_scan_roots()) {
            candidates.insert(normalize_path(&repo));
        }
    }

    // Compare paths after `canonicalize` so case-insensitive filesystems
    // (`~/projects` vs `~/Projects`) and symlinks compare equal.
    let canon = |p: &Path| -> PathBuf {
        std::fs::canonicalize(p)
            .map(|c| normalize_path(&c))
            .unwrap_or_else(|_| normalize_path(p))
    };
    let home = canon(&home_dir());
    let tmp_dir = canon(&std::env::temp_dir());
    let is_noise_dir = |dir: &Path| -> bool {
        // Hidden folders and Library/Downloads under the home directory.
        if let Ok(rel) = dir.strip_prefix(&home) {
            if let Some(first) = rel.components().next() {
                let first = first.as_os_str().to_string_lossy().to_lowercase();
                if first == "library" || first == "downloads" {
                    return true;
                }
            }
            if rel
                .components()
                .any(|c| c.as_os_str().to_string_lossy().starts_with('.'))
            {
                return true;
            }
        }
        // Scratch folders the OpenCode tool creates under the system temp dir
        // (e.g. /var/folders/.../T/opencode/e2e) are not work projects. Other
        // temp locations are left alone (test sandboxes and scratch repos).
        is_path_under(dir, &tmp_dir.join("opencode"))
    };

    // Pass 1: anything that lives inside (or is) a git repository seeds that
    // repository's root. `upsert_project_by_root` reuses existing projects, so
    // renames and aliases survive re-seeding. Resolve the distinct repo roots
    // first so worktree canonicalization runs once per repo, not per file.
    let mut repo_roots: BTreeSet<PathBuf> = BTreeSet::new();
    for path in &candidates {
        if let Some(root) = git_root_for(path) {
            repo_roots.insert(root);
        }
    }
    for root in repo_roots {
        // Linked worktrees collapse into the main repository's project.
        let root = canonical_repo_root(&root).unwrap_or(root);
        let root = normalize_path(&root);
        // Tool-managed repos under dotfiles (e.g. ~/.nvm, ~/.config/...) are
        // never work projects, even though they are real git repositories.
        if is_noise_dir(&root) {
            continue;
        }
        let project = db.upsert_project_by_root(&root.to_string_lossy(), &basename(&root))?;
        // Learn the repo's remote path (e.g. "group/project") as an alias so
        // GitLab activity carrying that project_path resolves to this project.
        if let Some(remote_path) = origin_project_path(&root) {
            let _ = db.add_alias(&project.id, &remote_path);
        }
    }

    let mut existing_roots: Vec<PathBuf> = db
        .list_projects()?
        .iter()
        .filter_map(|p| {
            p.root_path
                .as_deref()
                .map(str::trim)
                .filter(|r| !r.is_empty())
                .map(|r| canon(Path::new(r)))
        })
        .collect();

    // Pass 2: plain (non-git) project folders referenced as a working directory.
    for path in &dir_candidates {
        if !path.is_dir() {
            continue;
        }
        let dir = canon(path);
        if dir == Path::new("/") || dir == home || !dir.is_absolute() {
            continue;
        }
        if is_noise_dir(&dir) {
            continue;
        }
        if git_root_for(&dir).is_some() {
            continue;
        }
        // Skip folders that contain a seeded repo (a plain parent container),
        // are equal to a seeded root, or live inside one.
        let overlaps = existing_roots
            .iter()
            .any(|root| is_path_under(&dir, root) || is_ancestor_of(&dir, root));
        if overlaps {
            continue;
        }
        let root_str = path.to_string_lossy().into_owned();
        db.upsert_project_by_root(&root_str, &basename(&dir))?;
        existing_roots.push(dir);
    }

    db.list_projects()
}

/// Give unassigned ambient events (e.g. prose replies from an OpenCode session
/// launched outside a repo) the project that most of their native session's
/// events belong to. Returns the number of events changed.
///
/// Grouping is by the OpenCode payload `session_id` across the whole slice (a
/// native session may span several Recap time-sessions). Only a strict majority
/// of assigned events (`top * 2 > assigned_total`) decides the project; ties
/// leave the gaps unassigned.
pub fn inherit_session_projects(db: &Db, events: &mut [Event]) -> Result<usize> {
    let mut sessions: std::collections::BTreeMap<String, Vec<usize>> =
        std::collections::BTreeMap::new();
    for (idx, event) in events.iter().enumerate() {
        if event.source != "opencode" {
            continue;
        }
        let payload: serde_json::Value =
            serde_json::from_str(&event.payload_json).unwrap_or(serde_json::Value::Null);
        let Some(session_id) = payload_str(&payload, "session_id") else {
            continue;
        };
        sessions
            .entry(session_id.to_string())
            .or_default()
            .push(idx);
    }

    let mut changed = 0usize;
    for indices in sessions.values() {
        let mut counts: std::collections::BTreeMap<String, usize> =
            std::collections::BTreeMap::new();
        let mut assigned_total = 0usize;
        for &idx in indices {
            if let Some(project_id) = events[idx].project_id.as_deref() {
                assigned_total += 1;
                *counts.entry(project_id.to_string()).or_default() += 1;
            }
        }
        if assigned_total == 0 {
            continue;
        }
        let Some((dominant_id, top_count)) = counts
            .iter()
            .max_by_key(|(_, count)| **count)
            .map(|(id, count)| (id.clone(), *count))
        else {
            continue;
        };
        if top_count * 2 <= assigned_total {
            continue;
        }
        for &idx in indices {
            if events[idx].project_id.is_some() {
                continue;
            }
            events[idx].project_id = Some(dominant_id.clone());
            events[idx].confidence = 0.6;
            db.update_event_project(&events[idx].id, Some(&dominant_id), 0.6)?;
            changed += 1;
        }
    }
    Ok(changed)
}

/// Project roots that still exist on disk and contain a `.git` entry.
#[allow(dead_code)]
pub fn git_roots_of_projects(projects: &[Project]) -> Vec<PathBuf> {
    let mut roots: BTreeSet<PathBuf> = BTreeSet::new();
    for project in projects {
        let Some(raw) = project
            .root_path
            .as_deref()
            .map(str::trim)
            .filter(|r| !r.is_empty())
        else {
            continue;
        };
        let root = normalize_path(Path::new(raw));
        if root.is_dir() && root.join(".git").exists() {
            roots.insert(root);
        }
    }
    roots.into_iter().collect()
}

/// Assign each event to its most likely project.
///
/// Returns `(event_id, project_id, confidence)` in input order. Events below
/// [`ASSIGN_THRESHOLD`] get `project_id = None` and `confidence = 0.0`.
pub fn infer_projects(db: &Db, events: &mut [Event]) -> Result<Vec<(String, Option<String>, f64)>> {
    let projects = db.list_projects()?;
    let mut results = Vec::with_capacity(events.len());
    for event in events.iter_mut() {
        let (project_id, conf) = if projects.is_empty() {
            (None, 0.0)
        } else {
            let scored = score_event(event, &projects);
            let top = scored.first().map(|(_, s)| *s).unwrap_or(0.0);
            let runner_up = scored.get(1).map(|(_, s)| *s).unwrap_or(0.0);
            let conf = confidence(top, runner_up);
            if top > 0.0 && conf >= ASSIGN_THRESHOLD {
                (Some(scored[0].0.clone()), conf)
            } else {
                (None, 0.0)
            }
        };
        event.project_id = project_id.clone();
        event.confidence = conf;
        db.update_event_project(&event.id, project_id.as_deref(), conf)?;
        results.push((event.id.clone(), project_id, conf));
    }
    Ok(results)
}

fn payload_str<'a>(payload: &'a serde_json::Value, key: &str) -> Option<&'a str> {
    payload
        .get(key)
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Deepest (most specific) project whose root contains `path`.
fn deepest_project_for_path(path: &Path, roots: &[Option<PathBuf>]) -> Option<usize> {
    if !path.is_absolute() {
        return None;
    }
    roots
        .iter()
        .enumerate()
        .filter_map(|(idx, root)| {
            let root = root.as_ref()?;
            if is_path_under(path, root) {
                Some((idx, root.components().count(), root.as_os_str().len()))
            } else {
                None
            }
        })
        .max_by_key(|&(_, depth, len)| (depth, len))
        .map(|(idx, _, _)| idx)
}

/// Project name plus aliases.
fn project_terms(project: &Project) -> impl Iterator<Item = &str> {
    std::iter::once(project.name.as_str()).chain(project.aliases.iter().map(String::as_str))
}

/// Case-insensitive substring match whose edges fall on non-alphanumeric
/// boundaries (start/end of text count as boundaries).
fn contains_bounded(haystack: &str, needle: &str) -> bool {
    let hay = haystack.to_lowercase();
    let needle = needle.trim().to_lowercase();
    if needle.is_empty() {
        return false;
    }
    for (idx, _) in hay.match_indices(&needle) {
        let before_ok = hay[..idx]
            .chars()
            .next_back()
            .map_or(true, |c| !c.is_alphanumeric());
        let after_ok = hay[idx + needle.len()..]
            .chars()
            .next()
            .map_or(true, |c| !c.is_alphanumeric());
        if before_ok && after_ok {
            return true;
        }
    }
    false
}

/// Whether `branch` mentions `term` as a token (split on `-`, `_`, `/`, `.`)
/// or as a separator-bounded slug run. Terms shorter than 2 chars never match.
fn branch_matches_term(term: &str, branch: &str) -> bool {
    let term = term.trim().to_lowercase();
    if term.chars().count() < 2 {
        return false;
    }
    let term_slug = slugify(&term);
    if term_slug.is_empty() {
        return false;
    }
    let branch_slug = slugify(branch);
    if format!("-{branch_slug}-").contains(&format!("-{term_slug}-")) {
        return true;
    }
    branch
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .any(|t| t.to_lowercase() == term)
}

fn domain_matches_project(project: &Project, domain: &str) -> bool {
    let domain = domain.trim().to_lowercase();
    if domain.is_empty() {
        return false;
    }
    let label = domain.split('.').next().unwrap_or("");
    project_terms(project).any(|term| {
        let term = term.trim().to_lowercase();
        if term.chars().count() < 2 {
            return false;
        }
        if domain == term || label == term {
            return true;
        }
        let term_slug = slugify(&term);
        !term_slug.is_empty() && (slugify(label) == term_slug || slugify(&domain) == term_slug)
    })
}

/// Score every project for `event`, sorted by score descending (ties: id ascending).
///
/// Pure counterpart of [`infer_projects`] so scoring can be tested directly.
pub fn score_event(event: &Event, projects: &[Project]) -> Vec<(String, f64)> {
    let payload: serde_json::Value =
        serde_json::from_str(&event.payload_json).unwrap_or(serde_json::Value::Null);
    let roots: Vec<Option<PathBuf>> = projects
        .iter()
        .map(|p| {
            p.root_path
                .as_deref()
                .map(str::trim)
                .filter(|r| !r.is_empty())
                .map(|r| normalize_path(Path::new(r)))
        })
        .collect();
    let mut scores = vec![0.0f64; projects.len()];

    // Source folder / cwd signal comes from the agent collectors only and is
    // worth W_CWD once per event. OpenCode payloads repeat the same directory
    // under `cwd`, `directory` and `project_dir`; award the weight once to the
    // deepest matching project across those fields.
    if event.source == "claude_code" || event.source == "opencode" {
        let mut best: Option<(usize, usize)> = None;
        for key in ["cwd", "directory", "project_dir"] {
            if let Some(raw) = payload_str(&payload, key) {
                if let Some(idx) = deepest_project_for_path(Path::new(raw), &roots) {
                    let depth = normalize_path(Path::new(raw)).components().count();
                    if best.map(|(d, _)| depth > d).unwrap_or(true) {
                        best = Some((depth, idx));
                    }
                }
            }
        }
        if let Some((_, idx)) = best {
            scores[idx] += W_CWD;
        }
    }

    // Git repo root (exact root match), plus remote URL as a reinforcing signal.
    let mut repo_root_idx = None;
    if let Some(raw) = payload_str(&payload, "repo_root") {
        let repo_root = normalize_path(Path::new(raw));
        if let Some(idx) = roots
            .iter()
            .position(|r| r.as_deref() == Some(repo_root.as_path()))
        {
            scores[idx] += W_GIT_ROOT;
            repo_root_idx = Some(idx);
        }
    }
    if let (Some(idx), Some(_remote)) = (repo_root_idx, payload_str(&payload, "remote_url")) {
        scores[idx] += W_GIT_REMOTE;
    }

    // GitLab project path: the full `group/sub/project` path or its last
    // segment matches a project name/alias after slugifying (case-insensitive).
    // Awarded once per project even if several terms match.
    if let Some(raw) = payload_str(&payload, "project_path") {
        let full_slug = slugify(raw);
        let last_segment = raw
            .split('/')
            .map(str::trim)
            .rev()
            .find(|s| !s.is_empty())
            .unwrap_or("");
        let last_slug = slugify(last_segment);
        if !full_slug.is_empty() || !last_slug.is_empty() {
            for (idx, project) in projects.iter().enumerate() {
                let matched = project_terms(project).any(|term| {
                    let term_slug = slugify(term);
                    if term_slug.is_empty() {
                        return false;
                    }
                    (!full_slug.is_empty() && full_slug == term_slug)
                        || (!last_slug.is_empty() && last_slug == term_slug)
                });
                if matched {
                    scores[idx] += W_GITLAB_PROJECT;
                }
            }
        }
    }

    // Edited / read file path: deepest project root containing it.
    if let Some(raw) = payload_str(&payload, "file_path") {
        if let Some(idx) = deepest_project_for_path(Path::new(raw), &roots) {
            scores[idx] += W_FILE_PATH;
        }
    }

    // Branch tokens matching a project alias/name.
    let branches: Vec<&str> = ["git_branch", "branch"]
        .iter()
        .filter_map(|k| payload_str(&payload, k))
        .collect();
    if !branches.is_empty() {
        for (idx, project) in projects.iter().enumerate() {
            if project_terms(project)
                .any(|term| branches.iter().any(|branch| branch_matches_term(term, branch)))
            {
                scores[idx] += W_BRANCH;
            }
        }
    }

    // Title mentioning a project alias/name as a bounded word (>= 3 chars).
    if let Some(title) = event
        .title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
    {
        for (idx, project) in projects.iter().enumerate() {
            if project_terms(project).any(|term| {
                let term = term.trim();
                term.chars().count() >= 3 && contains_bounded(title, term)
            }) {
                scores[idx] += W_TITLE;
            }
        }
    }

    // Hooks (not emitted by any collector yet): search query and doc domain.
    if let Some(query) = payload_str(&payload, "search_query") {
        for (idx, project) in projects.iter().enumerate() {
            if project_terms(project).any(|term| {
                let term = term.trim();
                term.chars().count() >= 3 && contains_bounded(query, term)
            }) {
                scores[idx] += W_SEARCH_QUERY;
            }
        }
    }
    if let Some(domain) = payload_str(&payload, "domain") {
        for (idx, project) in projects.iter().enumerate() {
            if domain_matches_project(project, domain) {
                scores[idx] += W_DOMAIN;
            }
        }
    }

    let mut scored: Vec<(String, f64)> = projects
        .iter()
        .zip(scores)
        .map(|(project, score)| (project.id.clone(), score))
        .collect();
    scored.sort_by(|a, b| {
        b.1.partial_cmp(&a.1)
            .unwrap_or(Ordering::Equal)
            .then_with(|| a.0.cmp(&b.0))
    });
    scored
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::{now_rfc3339, parse_rfc3339};
    use serde_json::json;
    use std::fs;

    fn touch_git(dir: &Path) {
        fs::create_dir_all(dir.join(".git")).unwrap();
    }

    fn path_str(path: &Path) -> String {
        path.to_string_lossy().into_owned()
    }

    /// Temporary work directory under `$HOME` (non-hidden) so it is not
    /// treated as tool-managed noise by project seeding. Cleaned up on drop.
    struct TestWorkDir(PathBuf);
    impl TestWorkDir {
        fn new() -> Self {
            let unique = format!(
                "recap-test-work-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            );
            let dir = home_dir().join(unique);
            fs::create_dir_all(&dir).unwrap();
            TestWorkDir(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TestWorkDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn make_event(
        id: &str,
        source: &str,
        kind: &str,
        title: Option<&str>,
        payload: serde_json::Value,
    ) -> Event {
        Event {
            id: id.to_string(),
            source: source.to_string(),
            kind: kind.to_string(),
            started_at: "2026-12-25T01:00:00Z".to_string(),
            ended_at: None,
            project_id: None,
            title: title.map(str::to_string),
            payload_json: payload.to_string(),
            confidence: 0.0,
            created_at: now_rfc3339(),
        }
    }

    fn cfg_without_scan() -> Config {
        let mut cfg = Config::default();
        cfg.collectors.git.enabled = false;
        cfg.collectors.git.scan_roots = Vec::new();
        cfg
    }

    fn project_at(id: &str, name: &str, root: &str, aliases: &[&str]) -> Project {
        Project {
            id: id.to_string(),
            name: name.to_string(),
            root_path: Some(root.to_string()),
            aliases: aliases.iter().map(|a| a.to_string()).collect(),
            created_at: now_rfc3339(),
        }
    }

    fn roots_of(projects: &[Project]) -> Vec<String> {
        projects
            .iter()
            .filter_map(|p| p.root_path.clone())
            .collect()
    }

    // ----------------------------------------------------------- seed_projects

    #[test]
    fn seeds_git_repo_root_from_nested_cwd_and_file() {
        let tmp = TestWorkDir::new();
        let repo = tmp.path().join("repo");
        touch_git(&repo);
        let deep = repo.join("src").join("deep");
        fs::create_dir_all(&deep).unwrap();
        let file = deep.join("main.rs");
        fs::write(&file, "fn main() {}").unwrap();

        let db = Db::open_in_memory().unwrap();
        let ev = make_event(
            "evt_1",
            "claude_code",
            "prompt",
            Some("hi"),
            json!({
                "cwd": path_str(&deep),
                "file_path": path_str(&file),
                "directory": path_str(&deep),
                "project_dir": path_str(&repo),
            }),
        );
        let projects = seed_projects(&db, &[ev], &cfg_without_scan()).unwrap();
        assert_eq!(projects.len(), 1);
        let expected_root = path_str(&normalize_path(&repo));
        assert_eq!(projects[0].root_path.as_deref(), Some(expected_root.as_str()));
        assert_eq!(projects[0].name, "repo");
        assert!(projects[0].id.starts_with("proj_"));
        assert!(!roots_of(&projects).iter().any(|r| r.ends_with("/src")));
        assert!(!roots_of(&projects).iter().any(|r| r.ends_with("/deep")));
    }

    #[test]
    fn seeds_repos_from_git_scan_roots_without_events() {
        let tmp = TestWorkDir::new();
        let scan = tmp.path().join("code");
        let alpha = scan.join("alpha");
        let beta = scan.join("group").join("beta");
        touch_git(&alpha);
        touch_git(&beta);

        let mut cfg = cfg_without_scan();
        cfg.collectors.git.enabled = true;
        cfg.collectors.git.scan_roots = vec![path_str(&scan)];

        let db = Db::open_in_memory().unwrap();
        let projects = seed_projects(&db, &[], &cfg).unwrap();
        let roots = roots_of(&projects);
        assert_eq!(roots.len(), 2);
        assert!(roots.contains(&path_str(&normalize_path(&alpha))));
        assert!(roots.contains(&path_str(&normalize_path(&beta))));
        assert!(!roots.iter().any(|r| r.ends_with("/group")));
    }

    #[test]
    fn does_not_seed_parent_folder_holding_repos() {
        let tmp = TestWorkDir::new();
        let parent = tmp.path().join("projects");
        let alpha = parent.join("alpha");
        let beta = parent.join("beta");
        touch_git(&alpha);
        touch_git(&beta);

        let mut cfg = cfg_without_scan();
        cfg.collectors.git.enabled = true;
        cfg.collectors.git.scan_roots = vec![path_str(&parent)];

        let db = Db::open_in_memory().unwrap();
        let ev = make_event(
            "evt_1",
            "claude_code",
            "prompt",
            None,
            json!({ "cwd": path_str(&parent) }),
        );
        let projects = seed_projects(&db, &[ev], &cfg).unwrap();
        let roots = roots_of(&projects);
        assert_eq!(roots.len(), 2);
        assert!(roots.contains(&path_str(&normalize_path(&alpha))));
        assert!(roots.contains(&path_str(&normalize_path(&beta))));
        assert!(!roots.contains(&path_str(&normalize_path(&parent))));
    }

    #[test]
    fn does_not_seed_home_or_filesystem_root() {
        let db = Db::open_in_memory().unwrap();
        let events = vec![
            make_event(
                "evt_home",
                "claude_code",
                "prompt",
                None,
                json!({ "cwd": path_str(&home_dir()) }),
            ),
            make_event(
                "evt_root",
                "claude_code",
                "prompt",
                None,
                json!({ "cwd": "/" }),
            ),
        ];
        let projects = seed_projects(&db, &events, &cfg_without_scan()).unwrap();
        assert!(projects.is_empty());
    }

    #[test]
    fn seeds_plain_non_git_project_folder_without_children() {
        struct Cleanup(PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        // Plain (non-git) work folders live under the home directory in real
        // usage; temp dirs are intentionally ignored as noise, so this test
        // creates a uniquely named folder under $HOME and cleans it up.
        let unique = format!(
            "recap-test-plain-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        );
        let holder = home_dir().join(unique);
        let plain = holder.join("plain");
        let _cleanup = Cleanup(holder);
        let src = plain.join("src");
        fs::create_dir_all(&src).unwrap();
        let file = src.join("main.rs");
        fs::write(&file, "fn main() {}").unwrap();

        let db = Db::open_in_memory().unwrap();
        let ev = make_event(
            "evt_1",
            "opencode",
            "file_read",
            None,
            json!({
                "cwd": path_str(&plain),
                "directory": path_str(&plain),
                "file_path": path_str(&file),
            }),
        );
        let projects = seed_projects(&db, &[ev], &cfg_without_scan()).unwrap();
        assert_eq!(projects.len(), 1);
        assert_eq!(
            projects[0].root_path.as_deref(),
            Some(path_str(&normalize_path(&plain)).as_str())
        );
        assert_eq!(projects[0].name, "plain");
    }

    #[test]
    fn ignores_relative_and_missing_candidates() {
        let db = Db::open_in_memory().unwrap();
        let ev = make_event(
            "evt_1",
            "claude_code",
            "prompt",
            None,
            json!({
                "cwd": "relative/path",
                "file_path": "/definitely/not/here/file.rs",
            }),
        );
        let projects = seed_projects(&db, &[ev], &cfg_without_scan()).unwrap();
        assert!(projects.is_empty());
    }

    #[test]
    fn reseed_preserves_renamed_project_and_aliases() {
        let tmp = TestWorkDir::new();
        let repo = tmp.path().join("repo");
        touch_git(&repo);
        let db = Db::open_in_memory().unwrap();
        let ev = make_event(
            "evt_1",
            "claude_code",
            "prompt",
            None,
            json!({ "cwd": path_str(&repo) }),
        );
        let first = seed_projects(&db, &[ev.clone()], &cfg_without_scan()).unwrap();
        assert_eq!(first.len(), 1);
        db.rename_project(&first[0].id, "Recap Tool").unwrap();
        db.add_alias(&first[0].id, "recap-cli").unwrap();

        let again = seed_projects(&db, &[ev], &cfg_without_scan()).unwrap();
        assert_eq!(again.len(), 1);
        assert_eq!(again[0].id, first[0].id);
        assert_eq!(again[0].name, "Recap Tool");
        assert!(again[0].aliases.contains(&"recap-cli".to_string()));
        assert_eq!(
            again[0].root_path.as_deref(),
            Some(path_str(&normalize_path(&repo)).as_str())
        );
    }

    #[test]
    fn seeded_projects_have_parseable_timestamps() {
        let tmp = TestWorkDir::new();
        let repo = tmp.path().join("repo");
        touch_git(&repo);
        let db = Db::open_in_memory().unwrap();
        let ev = make_event(
            "evt_1",
            "git",
            "git_commit",
            None,
            json!({ "repo_root": path_str(&repo) }),
        );
        let projects = seed_projects(&db, &[ev], &cfg_without_scan()).unwrap();
        assert_eq!(projects.len(), 1);
        assert!(parse_rfc3339(&projects[0].created_at).is_some());
    }

    // --------------------------------------------------- git_roots_of_projects

    #[test]
    fn git_roots_of_projects_keeps_only_existing_git_repos() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        touch_git(&repo);
        let plain = tmp.path().join("plain");
        fs::create_dir_all(&plain).unwrap();
        let missing = tmp.path().join("missing");
        let projects = vec![
            project_at("p1", "repo", &path_str(&repo), &[]),
            project_at("p2", "plain", &path_str(&plain), &[]),
            project_at("p3", "missing", &path_str(&missing), &[]),
            project_at("p4", "dup", &path_str(&repo), &[]),
            project_at("p5", "none", "", &[]),
        ];
        let roots = git_roots_of_projects(&projects);
        assert_eq!(roots, vec![normalize_path(&repo)]);
    }

    // ---------------------------------------------------------------- confidence

    #[test]
    fn confidence_helper_cases() {
        assert_eq!(confidence(0.0, 0.0), 0.0);
        assert_eq!(confidence(0.0, 5.0), 0.0);
        assert_eq!(confidence(-1.0, 2.0), 0.0);
        assert_eq!(confidence(5.0, 0.0), 1.0);
        assert_eq!(confidence(5.0, -1.0), 1.0);
        assert!((confidence(5.0, 4.0) - 5.0 / 9.0).abs() < 1e-12);
        assert_eq!(confidence(5.0, 5.0), 0.5);
        assert!((confidence(3.0, 2.0) - ASSIGN_THRESHOLD).abs() < 1e-12);
    }

    // -------------------------------------------------------------- score_event

    #[test]
    fn scores_cwd_and_file_for_the_same_project() {
        let projects = vec![project_at("proj_a", "alpha", "/work/alpha", &[])];
        let ev = make_event(
            "evt_1",
            "claude_code",
            "file_read",
            None,
            json!({
                "cwd": "/work/alpha/src",
                "file_path": "/work/alpha/src/main.rs",
            }),
        );
        assert_eq!(
            score_event(&ev, &projects),
            vec![("proj_a".to_string(), W_CWD + W_FILE_PATH)]
        );
    }

    #[test]
    fn nested_roots_only_deepest_project_scores() {
        let projects = vec![
            project_at("proj_parent", "work", "/work", &[]),
            project_at("proj_child", "child", "/work/child", &[]),
        ];
        let ev = make_event(
            "evt_1",
            "claude_code",
            "file_write",
            None,
            json!({
                "cwd": "/work/child/src",
                "file_path": "/work/child/src/lib.rs",
            }),
        );
        let scored = score_event(&ev, &projects);
        assert_eq!(scored[0], ("proj_child".to_string(), 9.0));
        assert_eq!(scored[1], ("proj_parent".to_string(), 0.0));
    }

    #[test]
    fn git_commit_scores_repo_root_and_remote() {
        let projects = vec![project_at("proj_a", "alpha", "/work/alpha", &[])];
        let ev = make_event(
            "evt_1",
            "git",
            "git_commit",
            Some("Fix retry loop"),
            json!({
                "repo_root": "/work/alpha/",
                "remote_url": "git@github.com:acme/alpha.git",
            }),
        );
        assert_eq!(
            score_event(&ev, &projects),
            vec![("proj_a".to_string(), W_GIT_ROOT + W_GIT_REMOTE)]
        );
    }

    #[test]
    fn opencode_repeated_directory_fields_score_cwd_once() {
        // OpenCode payloads carry cwd == directory and a project_dir worktree.
        let projects = vec![
            project_at("proj_a", "alpha", "/work/alpha", &[]),
            project_at("proj_b", "beta", "/work/beta", &[]),
        ];
        let ev = make_event(
            "evt_1",
            "opencode",
            "prompt",
            Some("unrelated title"),
            json!({
                "cwd": "/work/alpha/src",
                "directory": "/work/alpha/src",
                "project_dir": "/work/alpha",
            }),
        );
        let scored = score_event(&ev, &projects);
        assert_eq!(scored[0], ("proj_a".to_string(), W_CWD));
        assert_eq!(scored[1], ("proj_b".to_string(), 0.0));
    }

    #[test]
    fn git_events_ignore_cwd_signal() {
        let projects = vec![project_at("proj_a", "alpha", "/work/alpha", &[])];
        let ev = make_event(
            "evt_1",
            "git",
            "git_status",
            None,
            json!({ "cwd": "/work/alpha/src" }),
        );
        assert_eq!(
            score_event(&ev, &projects),
            vec![("proj_a".to_string(), 0.0)]
        );
    }

    #[test]
    fn branch_and_title_alias_match_once_per_project() {
        let projects = vec![project_at(
            "proj_bill",
            "Billing API",
            "/work/billing",
            &["billing-api", "acme"],
        )];
        let ev = make_event(
            "evt_1",
            "claude_code",
            "prompt",
            Some("Fix billing-api retry loop"),
            json!({ "git_branch": "feature/billing-api-v2" }),
        );
        assert_eq!(
            score_event(&ev, &projects),
            vec![("proj_bill".to_string(), W_BRANCH + W_TITLE)]
        );
    }

    #[test]
    fn branch_token_match_by_alias_and_separators() {
        let projects = vec![project_at("proj_go", "go", "/work/go", &[])];
        for branch in ["fix/go-cleanup", "go_rewrite", "release/go.1", "refs/go"] {
            let ev = make_event(
                "evt_1",
                "claude_code",
                "prompt",
                None,
                json!({ "branch": branch }),
            );
            assert_eq!(
                score_event(&ev, &projects),
                vec![("proj_go".to_string(), W_BRANCH)],
                "branch {branch} should match"
            );
        }
        let ev = make_event(
            "evt_1",
            "claude_code",
            "prompt",
            None,
            json!({ "git_branch": "feature/gone" }),
        );
        assert_eq!(
            score_event(&ev, &projects),
            vec![("proj_go".to_string(), 0.0)]
        );
    }

    #[test]
    fn title_alias_requires_boundaries_and_min_length() {
        let projects = vec![
            project_at("proj_a", "alpha", "/work/alpha", &[]),
            project_at("proj_b", "go", "/work/go", &[]),
        ];
        let ev = make_event(
            "evt_1",
            "claude_code",
            "prompt",
            Some("alphabet soup and golang"),
            json!({}),
        );
        assert_eq!(
            score_event(&ev, &projects),
            vec![("proj_a".to_string(), 0.0), ("proj_b".to_string(), 0.0)]
        );

        let ev = make_event(
            "evt_2",
            "claude_code",
            "prompt",
            Some("Update alpha and go"),
            json!({}),
        );
        assert_eq!(
            score_event(&ev, &projects),
            vec![("proj_a".to_string(), W_TITLE), ("proj_b".to_string(), 0.0)]
        );
    }

    #[test]
    fn search_query_and_domain_hooks_score() {
        let projects = vec![project_at(
            "proj_a",
            "Billing API",
            "/work/billing",
            &["billing-api"],
        )];
        let ev = make_event(
            "evt_1",
            "chrome",
            "search",
            None,
            json!({
                "search_query": "billing-api timeout",
                "domain": "billing-api",
            }),
        );
        assert_eq!(
            score_event(&ev, &projects),
            vec![("proj_a".to_string(), W_SEARCH_QUERY + W_DOMAIN)]
        );
    }

    #[test]
    fn relative_and_unmatched_paths_score_zero() {
        let projects = vec![project_at("proj_a", "alpha", "/work/alpha", &[])];
        let ev = make_event(
            "evt_1",
            "claude_code",
            "prompt",
            None,
            json!({
                "cwd": "relative/alpha",
                "file_path": "/elsewhere/alpha/src/main.rs",
            }),
        );
        assert_eq!(
            score_event(&ev, &projects),
            vec![("proj_a".to_string(), 0.0)]
        );
    }

    // -------------------------------------------------------- gitlab project_path

    #[test]
    fn gitlab_project_path_matches_last_segment() {
        let projects = vec![project_at("proj_l", "ledgerly", "/work/ledgerly", &[])];
        let ev = make_event(
            "evt_1",
            "gitlab",
            "gitlab_push",
            Some("pushed to main"),
            json!({ "project_path": "royhananwar/ledgerly" }),
        );
        assert_eq!(
            score_event(&ev, &projects),
            vec![("proj_l".to_string(), W_GITLAB_PROJECT)]
        );
    }

    #[test]
    fn gitlab_project_path_full_alias_match() {
        let projects = vec![project_at(
            "proj_b",
            "Billing API",
            "/work/billing",
            &["acme/billing"],
        )];
        let ev = make_event(
            "evt_1",
            "gitlab",
            "gitlab_other",
            Some("pushed to main"),
            json!({ "project_path": "acme/billing" }),
        );
        // Full path slug matches the alias slug once; "Billing API" slug
        // ("billing-api") does not equal either path slug.
        assert_eq!(
            score_event(&ev, &projects),
            vec![("proj_b".to_string(), W_GITLAB_PROJECT)]
        );
    }

    #[test]
    fn gitlab_project_path_subgroup_matches_last_segment() {
        let projects = vec![project_at("proj_l", "ledgerly", "/work/ledgerly", &[])];
        let ev = make_event(
            "evt_1",
            "gitlab",
            "gitlab_push",
            Some("pushed to main"),
            json!({ "project_path": "group/sub/ledgerly" }),
        );
        assert_eq!(
            score_event(&ev, &projects),
            vec![("proj_l".to_string(), W_GITLAB_PROJECT)]
        );
    }

    #[test]
    fn gitlab_project_path_match_is_case_insensitive() {
        let projects = vec![project_at("proj_l", "Ledgerly", "/work/ledgerly", &[])];
        let ev = make_event(
            "evt_1",
            "gitlab",
            "gitlab_push",
            Some("pushed to main"),
            json!({ "project_path": "royhananwar/ledgerly" }),
        );
        assert_eq!(
            score_event(&ev, &projects),
            vec![("proj_l".to_string(), W_GITLAB_PROJECT)]
        );
    }

    #[test]
    fn gitlab_project_path_unknown_scores_zero() {
        let projects = vec![project_at("proj_l", "ledgerly", "/work/ledgerly", &[])];
        let ev = make_event(
            "evt_1",
            "gitlab",
            "gitlab_push",
            Some("pushed to main"),
            json!({ "project_path": "royhananwar/unrelated" }),
        );
        assert_eq!(
            score_event(&ev, &projects),
            vec![("proj_l".to_string(), 0.0)]
        );
    }

    #[test]
    fn gitlab_push_title_and_project_path_both_score() {
        let projects = vec![project_at("proj_l", "ledgerly", "/work/ledgerly", &[])];
        let ev = make_event(
            "evt_1",
            "gitlab",
            "gitlab_push",
            Some("pushed to royhananwar/ledgerly:main"),
            json!({ "project_path": "royhananwar/ledgerly" }),
        );
        assert_eq!(
            score_event(&ev, &projects),
            vec![("proj_l".to_string(), W_GITLAB_PROJECT + W_TITLE)]
        );
    }

    #[test]
    fn gitlab_event_without_project_path_scores_zero() {
        let projects = vec![project_at("proj_l", "ledgerly", "/work/ledgerly", &[])];
        let ev = make_event(
            "evt_1",
            "gitlab",
            "gitlab_other",
            Some("closed something"),
            json!({}),
        );
        assert_eq!(
            score_event(&ev, &projects),
            vec![("proj_l".to_string(), 0.0)]
        );
    }

    // ------------------------------------------------------------ infer_projects

    #[test]
    fn no_projects_leaves_every_event_unassigned_and_clears_db() {
        let db = Db::open_in_memory().unwrap();
        let mut ev = make_event("evt_1", "claude_code", "prompt", None, json!({}));
        ev.project_id = Some("proj_old".to_string());
        ev.confidence = 0.9;
        db.upsert_event(&ev).unwrap();

        let mut events = vec![ev];
        let out = infer_projects(&db, &mut events).unwrap();
        assert_eq!(out, vec![("evt_1".to_string(), None, 0.0)]);
        assert!(events[0].project_id.is_none());
        assert_eq!(events[0].confidence, 0.0);
        let row = db.get_event("evt_1").unwrap().unwrap();
        assert!(row.project_id.is_none());
        assert_eq!(row.confidence, 0.0);
    }

    #[test]
    fn cwd_and_file_assign_project_and_persist() {
        let db = Db::open_in_memory().unwrap();
        let a = db.upsert_project_by_root("/work/alpha", "alpha").unwrap();
        let ev = make_event(
            "evt_1",
            "claude_code",
            "file_read",
            None,
            json!({
                "cwd": "/work/alpha/src",
                "file_path": "/work/alpha/src/main.rs",
            }),
        );
        db.upsert_event(&ev).unwrap();

        let mut events = vec![ev];
        let out = infer_projects(&db, &mut events).unwrap();
        assert_eq!(out, vec![("evt_1".to_string(), Some(a.id.clone()), 1.0)]);
        assert_eq!(events[0].project_id.as_deref(), Some(a.id.as_str()));
        assert_eq!(events[0].confidence, 1.0);
        let row = db.get_event("evt_1").unwrap().unwrap();
        assert_eq!(row.project_id.as_deref(), Some(a.id.as_str()));
        assert_eq!(row.confidence, 1.0);
    }

    #[test]
    fn nested_roots_choose_deepest_project() {
        let db = Db::open_in_memory().unwrap();
        db.upsert_project_by_root("/work", "work").unwrap();
        let child = db.upsert_project_by_root("/work/child", "child").unwrap();
        let mut events = vec![make_event(
            "evt_1",
            "claude_code",
            "prompt",
            None,
            json!({
                "cwd": "/work/child/src",
                "file_path": "/work/child/src/lib.rs",
            }),
        )];
        let out = infer_projects(&db, &mut events).unwrap();
        assert_eq!(out[0].1.as_deref(), Some(child.id.as_str()));
        assert_eq!(out[0].2, 1.0);
    }

    #[test]
    fn git_commit_repo_root_assigns_project() {
        let db = Db::open_in_memory().unwrap();
        let a = db.upsert_project_by_root("/work/alpha", "alpha").unwrap();
        let ev = make_event(
            "evt_1",
            "git",
            "git_commit",
            Some("Fix retry loop"),
            json!({
                "repo_root": "/work/alpha",
                "remote_url": "git@github.com:acme/alpha.git",
            }),
        );
        db.upsert_event(&ev).unwrap();
        let mut events = vec![ev];
        let out = infer_projects(&db, &mut events).unwrap();
        assert_eq!(out[0].1.as_deref(), Some(a.id.as_str()));
        assert_eq!(out[0].2, 1.0);
        let row = db.get_event("evt_1").unwrap().unwrap();
        assert_eq!(row.project_id.as_deref(), Some(a.id.as_str()));
        assert_eq!(row.confidence, 1.0);
    }

    #[test]
    fn branch_and_title_assign_via_aliases() {
        let db = Db::open_in_memory().unwrap();
        let p = db.upsert_project_by_root("/work/billing", "billing-api").unwrap();
        let renamed = db.rename_project(&p.id, "Billing API").unwrap();
        assert!(renamed.aliases.contains(&"billing-api".to_string()));

        let ev = make_event(
            "evt_1",
            "claude_code",
            "prompt",
            Some("Fix billing-api retry loop"),
            json!({ "git_branch": "feature/billing-api-v2" }),
        );
        db.upsert_event(&ev).unwrap();
        let mut events = vec![ev];
        let out = infer_projects(&db, &mut events).unwrap();
        assert_eq!(out[0].1.as_deref(), Some(p.id.as_str()));
        assert_eq!(out[0].2, 1.0);
        assert!((events[0].confidence - 1.0).abs() < 1e-12);
    }

    #[test]
    fn conflicting_signals_below_threshold_stay_unassigned() {
        let db = Db::open_in_memory().unwrap();
        db.upsert_project_by_root("/work/alpha", "alpha").unwrap();
        db.upsert_project_by_root("/work/beta", "beta").unwrap();
        let ev = make_event(
            "evt_1",
            "claude_code",
            "prompt",
            None,
            json!({
                "cwd": "/work/alpha/src",
                "file_path": "/work/beta/src/main.rs",
            }),
        );
        db.upsert_event(&ev).unwrap();

        // 5 vs 4 -> 5/9 ≈ 0.556 < 0.6
        let mut events = vec![ev];
        let out = infer_projects(&db, &mut events).unwrap();
        assert_eq!(out, vec![("evt_1".to_string(), None, 0.0)]);
        assert!(events[0].project_id.is_none());
        assert_eq!(events[0].confidence, 0.0);
        let row = db.get_event("evt_1").unwrap().unwrap();
        assert!(row.project_id.is_none());
        assert_eq!(row.confidence, 0.0);
    }

    #[test]
    fn confidence_exactly_at_threshold_assigns_top_project() {
        let db = Db::open_in_memory().unwrap();
        let a = db.upsert_project_by_root("/work/alpha", "alpha").unwrap();
        db.upsert_project_by_root("/work/beta", "beta").unwrap();
        // Branch +3 (alpha) vs search query +2 (beta) -> 3 / 5 = 0.6
        let ev = make_event(
            "evt_1",
            "claude_code",
            "prompt",
            None,
            json!({
                "git_branch": "feature/alpha-thing",
                "search_query": "beta docs",
            }),
        );
        db.upsert_event(&ev).unwrap();
        let mut events = vec![ev];
        let out = infer_projects(&db, &mut events).unwrap();
        assert_eq!(out[0].1.as_deref(), Some(a.id.as_str()));
        assert!((out[0].2 - ASSIGN_THRESHOLD).abs() < 1e-12);
    }

    #[test]
    fn equal_scores_tie_and_are_unassigned() {
        let db = Db::open_in_memory().unwrap();
        db.upsert_project_by_root("/work/alpha", "alpha").unwrap();
        db.upsert_project_by_root("/work/beta", "beta").unwrap();
        let ev = make_event(
            "evt_1",
            "claude_code",
            "prompt",
            Some("Compare alpha and beta"),
            json!({}),
        );
        db.upsert_event(&ev).unwrap();
        let mut events = vec![ev];
        let out = infer_projects(&db, &mut events).unwrap();
        assert_eq!(out, vec![("evt_1".to_string(), None, 0.0)]);
    }

    #[test]
    fn no_signals_stay_unassigned() {
        let db = Db::open_in_memory().unwrap();
        db.upsert_project_by_root("/work/alpha", "alpha").unwrap();
        let ev = make_event(
            "evt_1",
            "claude_code",
            "prompt",
            Some("unrelated words"),
            json!({ "cwd": "/some/other/place" }),
        );
        db.upsert_event(&ev).unwrap();
        let mut events = vec![ev];
        let out = infer_projects(&db, &mut events).unwrap();
        assert_eq!(out, vec![("evt_1".to_string(), None, 0.0)]);
        let row = db.get_event("evt_1").unwrap().unwrap();
        assert!(row.project_id.is_none());
        assert_eq!(row.confidence, 0.0);
    }

    #[test]
    fn results_preserve_input_order_for_mixed_events() {
        let db = Db::open_in_memory().unwrap();
        let a = db.upsert_project_by_root("/work/alpha", "alpha").unwrap();
        let events = vec![
            make_event("evt_a", "claude_code", "prompt", None, json!({})),
            make_event(
                "evt_b",
                "claude_code",
                "prompt",
                None,
                json!({ "cwd": "/work/alpha" }),
            ),
            make_event("evt_c", "git", "git_commit", None, json!({})),
        ];
        let mut events = events;
        let out = infer_projects(&db, &mut events).unwrap();
        assert_eq!(out.len(), 3);
        assert_eq!(out[0], ("evt_a".to_string(), None, 0.0));
        assert_eq!(out[1], ("evt_b".to_string(), Some(a.id.clone()), 1.0));
        assert_eq!(out[2], ("evt_c".to_string(), None, 0.0));
    }

    // ------------------------------------------------- inherit_session_projects

    fn opencode_event(id: &str, session_id: Option<&str>, project_id: Option<&str>) -> Event {
        let payload = match session_id {
            Some(sid) => json!({ "session_id": sid }),
            None => json!({}),
        };
        let mut ev = make_event(id, "opencode", "assistant_text", Some("text"), payload);
        ev.project_id = project_id.map(str::to_string);
        ev.confidence = if project_id.is_some() { 1.0 } else { 0.0 };
        ev
    }

    fn seed_opencode_db(db: &Db, events: &[Event]) {
        for ev in events {
            db.upsert_event(ev).unwrap();
        }
    }

    #[test]
    fn inherit_assigns_ambient_gap_and_persists() {
        let db = Db::open_in_memory().unwrap();
        let a = db.upsert_project_by_root("/work/alpha", "alpha").unwrap();
        let events = vec![
            opencode_event("evt_assigned", Some("s1"), Some(&a.id)),
            opencode_event("evt_gap", Some("s1"), None),
        ];
        seed_opencode_db(&db, &events);

        let mut events = events;
        let changed = inherit_session_projects(&db, &mut events).unwrap();
        assert_eq!(changed, 1);
        assert_eq!(events[0].project_id.as_deref(), Some(a.id.as_str()));
        assert_eq!(events[0].confidence, 1.0);
        assert_eq!(events[1].project_id.as_deref(), Some(a.id.as_str()));
        assert_eq!(events[1].confidence, 0.6);

        let row = db.get_event("evt_gap").unwrap().unwrap();
        assert_eq!(row.project_id.as_deref(), Some(a.id.as_str()));
        assert_eq!(row.confidence, 0.6);
    }

    #[test]
    fn inherit_leaves_already_assigned_events_untouched() {
        let db = Db::open_in_memory().unwrap();
        let a = db.upsert_project_by_root("/work/alpha", "alpha").unwrap();
        let b = db.upsert_project_by_root("/work/beta", "beta").unwrap();
        let events = vec![
            opencode_event("evt_a1", Some("s1"), Some(&a.id)),
            opencode_event("evt_a2", Some("s1"), Some(&a.id)),
            opencode_event("evt_b1", Some("s1"), Some(&b.id)),
        ];
        seed_opencode_db(&db, &events);

        let mut events = events;
        let changed = inherit_session_projects(&db, &mut events).unwrap();
        assert_eq!(changed, 0);
        assert_eq!(events[0].project_id.as_deref(), Some(a.id.as_str()));
        assert_eq!(events[0].confidence, 1.0);
        assert_eq!(events[2].project_id.as_deref(), Some(b.id.as_str()));
        assert_eq!(events[2].confidence, 1.0);
    }

    #[test]
    fn inherit_tie_leaves_gaps_unassigned() {
        let db = Db::open_in_memory().unwrap();
        let a = db.upsert_project_by_root("/work/alpha", "alpha").unwrap();
        let b = db.upsert_project_by_root("/work/beta", "beta").unwrap();
        let events = vec![
            opencode_event("evt_a1", Some("s1"), Some(&a.id)),
            opencode_event("evt_a2", Some("s1"), Some(&a.id)),
            opencode_event("evt_b1", Some("s1"), Some(&b.id)),
            opencode_event("evt_b2", Some("s1"), Some(&b.id)),
            opencode_event("evt_gap", Some("s1"), None),
        ];
        seed_opencode_db(&db, &events);

        let mut events = events;
        let changed = inherit_session_projects(&db, &mut events).unwrap();
        assert_eq!(changed, 0);
        assert!(events[4].project_id.is_none());
        assert_eq!(events[4].confidence, 0.0);
        let row = db.get_event("evt_gap").unwrap().unwrap();
        assert!(row.project_id.is_none());
    }

    #[test]
    fn inherit_two_to_one_majority_wins() {
        let db = Db::open_in_memory().unwrap();
        let a = db.upsert_project_by_root("/work/alpha", "alpha").unwrap();
        let b = db.upsert_project_by_root("/work/beta", "beta").unwrap();
        let events = vec![
            opencode_event("evt_a1", Some("s1"), Some(&a.id)),
            opencode_event("evt_a2", Some("s1"), Some(&a.id)),
            opencode_event("evt_b1", Some("s1"), Some(&b.id)),
            opencode_event("evt_gap", Some("s1"), None),
        ];
        seed_opencode_db(&db, &events);

        let mut events = events;
        let changed = inherit_session_projects(&db, &mut events).unwrap();
        assert_eq!(changed, 1);
        assert_eq!(events[3].project_id.as_deref(), Some(a.id.as_str()));
        assert_eq!(events[3].confidence, 0.6);
        let row = db.get_event("evt_gap").unwrap().unwrap();
        assert_eq!(row.project_id.as_deref(), Some(a.id.as_str()));
        assert_eq!(row.confidence, 0.6);
    }

    #[test]
    fn inherit_single_assigned_event_is_a_majority() {
        let db = Db::open_in_memory().unwrap();
        let a = db.upsert_project_by_root("/work/alpha", "alpha").unwrap();
        let events = vec![
            opencode_event("evt_assigned", Some("s1"), Some(&a.id)),
            opencode_event("evt_gap", Some("s1"), None),
        ];
        seed_opencode_db(&db, &events);

        let mut events = events;
        let changed = inherit_session_projects(&db, &mut events).unwrap();
        assert_eq!(changed, 1);
        assert_eq!(events[1].project_id.as_deref(), Some(a.id.as_str()));
        assert_eq!(events[1].confidence, 0.6);
        let row = db.get_event("evt_gap").unwrap().unwrap();
        assert_eq!(row.project_id.as_deref(), Some(a.id.as_str()));
        assert_eq!(row.confidence, 0.6);
    }

    #[test]
    fn inherit_no_assigned_events_changes_nothing() {
        let db = Db::open_in_memory().unwrap();
        db.upsert_project_by_root("/work/alpha", "alpha").unwrap();
        let events = vec![
            opencode_event("evt_1", Some("s1"), None),
            opencode_event("evt_2", Some("s1"), None),
        ];
        seed_opencode_db(&db, &events);

        let mut events = events;
        let changed = inherit_session_projects(&db, &mut events).unwrap();
        assert_eq!(changed, 0);
        assert!(events.iter().all(|e| e.project_id.is_none()));
    }

    #[test]
    fn inherit_ignores_non_opencode_and_missing_session_ids() {
        let db = Db::open_in_memory().unwrap();
        let a = db.upsert_project_by_root("/work/alpha", "alpha").unwrap();
        let mut claude_assigned = opencode_event("evt_c_assigned", Some("s1"), Some(&a.id));
        claude_assigned.source = "claude_code".to_string();
        let mut claude_gap = opencode_event("evt_c_gap", Some("s1"), None);
        claude_gap.source = "claude_code".to_string();
        let events = vec![
            claude_assigned,
            claude_gap,
            // OpenCode event assigned but without a session_id cannot seed a group.
            opencode_event("evt_no_session_assigned", None, Some(&a.id)),
            opencode_event("evt_no_session_gap", None, None),
        ];
        seed_opencode_db(&db, &events);

        let mut events = events;
        let changed = inherit_session_projects(&db, &mut events).unwrap();
        assert_eq!(changed, 0);
        assert!(events[1].project_id.is_none());
        assert!(events[3].project_id.is_none());
    }

    #[test]
    fn inherit_groups_by_native_session_id_across_events() {
        let db = Db::open_in_memory().unwrap();
        let a = db.upsert_project_by_root("/work/alpha", "alpha").unwrap();
        let b = db.upsert_project_by_root("/work/beta", "beta").unwrap();
        let events = vec![
            opencode_event("evt_s1_a", Some("s1"), Some(&a.id)),
            opencode_event("evt_s2_b", Some("s2"), Some(&b.id)),
            opencode_event("evt_s1_gap", Some("s1"), None),
            opencode_event("evt_s2_gap", Some("s2"), None),
        ];
        seed_opencode_db(&db, &events);

        let mut events = events;
        let changed = inherit_session_projects(&db, &mut events).unwrap();
        assert_eq!(changed, 2);
        assert_eq!(events[2].project_id.as_deref(), Some(a.id.as_str()));
        assert_eq!(events[3].project_id.as_deref(), Some(b.id.as_str()));
    }
}
