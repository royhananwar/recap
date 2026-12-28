//! Git history collector.
//! `git_root_for` and `discover_repos` are shared discovery helpers;
//! `collect` turns commit history and dirty working trees into events.
//! It never fails as a whole — per-repo git errors become warnings.

use super::{CollectOutcome, CollectRequest};
use crate::config::Config;
use crate::models::Event;
use crate::trace::trace;
use crate::util::{
    clean_title, format_rfc3339, normalize_path, now_rfc3339, parse_rfc3339, redact_secrets,
    sha256_hex, truncate_chars,
};
use chrono::Duration;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

/// Cap parallel repo scans so large scan roots do not spawn unbounded git work.
const MAX_GIT_WORKERS: usize = 8;

/// Collect `git_commit` events (plus one `git_status` per dirty repo) for the
/// window `[req.start, req.end)` across the given repository roots.
///
/// Roots that are missing, not directories, or have no `.git` entry are
/// skipped silently. Genuine git failures (spawn error, non-zero exit) are
/// reported through `outcome.warnings`; this function never returns `Err`.
/// `touched` lists repositories the user actually worked in during the window
/// (derived from agent activity). A dirty-tree snapshot (`git_status`) is only
/// emitted for touched repos, or for repos with commits inside the window.
pub fn collect(
    cfg: &Config,
    req: &CollectRequest,
    roots: &[PathBuf],
    touched: &[PathBuf],
) -> CollectOutcome {
    let _ = cfg;
    let window_end = format_rfc3339(req.end);
    let now = now_rfc3339();
    let now_utc = chrono::Utc::now();
    // The dirty working tree only reflects "now", so a status snapshot is
    // emitted only when the requested window actually contains the present.
    // Historical windows never get a fabricated dirty-tree event.
    let now_in_window = now_utc >= req.start && now_utc < req.end;
    let status_stamp = format_rfc3339(now_utc);
    let touched_canon: BTreeSet<PathBuf> = touched
        .iter()
        .filter(|r| r.is_dir())
        .map(|r| canonical_repo_root(r).unwrap_or_else(|| normalize_path(r)))
        .collect();

    // Dedupe by real path (keeping the first spelling, which matches the
    // seeded project root); silently drop roots that are not repos.
    let mut seen_roots: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
    let unique_roots: Vec<PathBuf> = roots
        .iter()
        .map(|r| normalize_path(r))
        .filter(|r| r.is_dir() && r.join(".git").exists())
        .filter(|r| seen_roots.insert(std::fs::canonicalize(r).unwrap_or_else(|_| r.clone())))
        .collect();

    // `git log` filters by committer date, so widen the server-side bounds by a
    // day on each side and apply the exact author-date window filter ourselves.
    let since_arg = format!("--since={}", format_rfc3339(req.start - Duration::days(1)));
    let until_arg = format!("--until={}", format_rfc3339(req.end + Duration::days(1)));
    // Leading \x1e opens each record; trailing \x1f closes the body field so
    // multiline bodies stay distinct from the `--name-only` file list.
    let format_arg =
        "--format=%x1e%H%x1f%h%x1f%aI%x1f%cI%x1f%D%x1f%an%x1f%s%x1f%b%x1f".to_string();

    let scan = RootScan {
        req,
        touched_canon: &touched_canon,
        now_in_window,
        status_stamp: &status_stamp,
        now: &now,
        window_end: &window_end,
        since_arg: &since_arg,
        until_arg: &until_arg,
        format_arg: &format_arg,
    };

    // Scan candidate repos concurrently, each into its own fragment. Results
    // are merged afterwards in the original root order so commit dedupe,
    // warnings and events stay deterministic regardless of completion order.
    let fragments: Vec<RootFragment> = {
        let slots: Mutex<Vec<Option<RootFragment>>> =
            Mutex::new((0..unique_roots.len()).map(|_| None).collect());
        if !unique_roots.is_empty() {
            let next = AtomicUsize::new(0);
            let workers = unique_roots.len().min(MAX_GIT_WORKERS);
            std::thread::scope(|scope| {
                for _ in 0..workers {
                    scope.spawn(|| loop {
                        let idx = next.fetch_add(1, Ordering::Relaxed);
                        if idx >= unique_roots.len() {
                            break;
                        }
                        let fragment = collect_root(&unique_roots[idx], &scan);
                        slots.lock().unwrap()[idx] = Some(fragment);
                    });
                }
            });
        }
        let slots = slots.into_inner().unwrap_or_else(|e| e.into_inner());
        slots.into_iter().flatten().collect()
    };

    let mut outcome = CollectOutcome::default();
    let mut seen_commits: std::collections::HashSet<String> = std::collections::HashSet::new();
    for fragment in fragments {
        for (hash, event) in fragment.commits {
            if seen_commits.insert(hash) {
                outcome.events.push(event);
            }
        }
        outcome.events.extend(fragment.statuses);
        outcome.warnings.extend(fragment.warnings);
    }

    outcome
        .events
        .sort_by(|a, b| a.started_at.cmp(&b.started_at).then_with(|| a.id.cmp(&b.id)));
    outcome.cursor = outcome.events.last().map(|e| e.started_at.clone());
    outcome
}

/// Shared read-only inputs for one repo scan.
struct RootScan<'a> {
    req: &'a CollectRequest,
    touched_canon: &'a BTreeSet<PathBuf>,
    now_in_window: bool,
    status_stamp: &'a str,
    now: &'a str,
    window_end: &'a str,
    since_arg: &'a str,
    until_arg: &'a str,
    format_arg: &'a str,
}

/// Per-root result: commits keep the repo's own log order (for cross-root
/// dedupe), status events and warnings are merged in root order.
struct RootFragment {
    commits: Vec<(String, Event)>,
    statuses: Vec<Event>,
    warnings: Vec<String>,
}

fn collect_root(root: &Path, scan: &RootScan<'_>) -> RootFragment {
    let req = scan.req;
    let mut fragment = RootFragment {
        commits: Vec::new(),
        statuses: Vec::new(),
        warnings: Vec::new(),
    };
    // Linked worktrees belong to the main repository's project; commits are
    // read from the passed root (so its checked-out branch is included) but
    // attributed to the canonical repository root.
    let canonical = canonical_repo_root(root).unwrap_or_else(|| root.to_path_buf());
    let repo_root = canonical.to_string_lossy().into_owned();
    // Remote URLs may embed credentials (https://user:token@host/...).
    let remote_url = redact_secrets(&detect_remote(&canonical));
    let root_key = root.to_string_lossy().into_owned();
    let mut window_commits = 0usize;

    match run_git(
        root,
        &[
            "log",
            scan.since_arg,
            scan.until_arg,
            scan.format_arg,
            "--name-only",
        ],
    ) {
        Ok(stdout) => {
            for record in stdout.split('\x1e') {
                let Some(commit) = parse_commit_record(record) else {
                    continue;
                };
                let Some(author_dt) = parse_rfc3339(commit.author_date.trim()) else {
                    continue;
                };
                if author_dt < req.start || author_dt >= req.end {
                    continue;
                }
                window_commits += 1;
                let hash_key = commit.hash.clone();
                let title = clean_title(&commit.subject, 120);
                let body = truncate_chars(&redact_secrets(commit.body.trim()), 1000);
                let branch = branch_from_decorations(&commit.decorations);
                let id = format!(
                    "evt_{}",
                    &sha256_hex(&format!("git|commit|{}", commit.hash))[..16]
                );
                let payload = serde_json::json!({
                    "hash": commit.hash,
                    "short_hash": commit.short_hash,
                    "message": title,
                    "body": body,
                    "branch": branch,
                    "files": commit.files,
                    "repo_root": repo_root,
                    "remote_url": remote_url,
                    "author": commit.author,
                });
                fragment.commits.push((
                    hash_key,
                    Event {
                        id,
                        source: "git".to_string(),
                        kind: "git_commit".to_string(),
                        started_at: format_rfc3339(author_dt),
                        ended_at: None,
                        project_id: None,
                        title: Some(title),
                        payload_json: payload.to_string(),
                        confidence: 0.0,
                        created_at: scan.now.to_string(),
                    },
                ));
            }
        }
        Err(err) => {
            trace("git", format!("{repo_root}: git log failed: {err}"));
            fragment
                .warnings
                .push(format!("git collector: {repo_root}: {err}"));
        }
    }

    // Only repos with in-window commits or real agent activity get a
    // dirty-tree snapshot; untouched scan-root repos stay out of the report.
    let repo_touched = scan.touched_canon.contains(&canonical);
    let mut status_desc = "status skipped".to_string();
    if scan.now_in_window && (repo_touched || window_commits > 0) {
        match run_git(root, &["status", "--porcelain"]) {
            Ok(stdout) => {
                let lines: Vec<&str> = stdout
                    .lines()
                    .filter(|line| !line.trim().is_empty())
                    .collect();
                if lines.is_empty() {
                    status_desc = "clean".to_string();
                } else {
                    status_desc = format!("dirty ({} file(s))", lines.len());
                    let files: Vec<String> = lines
                        .iter()
                        .map(|line| {
                            let rest = line.get(3..).unwrap_or("").trim();
                            // Renames are rendered as "old -> new"; keep the first path.
                            rest.split(" -> ").next().unwrap_or(rest).trim().to_string()
                        })
                        .collect();
                    // Stable per repo + window (so a day's snapshot id is stable),
                    // stamped at collection time so it falls inside the window.
                    let id = format!(
                        "evt_{}",
                        &sha256_hex(&format!("git|status|{root_key}|{}", scan.window_end))[..16]
                    );
                    let payload = serde_json::json!({
                        "files": files,
                        "repo_root": repo_root,
                    });
                    let file_count = lines.len();
                    let status_title = if file_count == 1 {
                        "Uncommitted changes in 1 file".to_string()
                    } else {
                        format!("Uncommitted changes in {file_count} files")
                    };
                    fragment.statuses.push(Event {
                        id,
                        source: "git".to_string(),
                        kind: "git_status".to_string(),
                        started_at: scan.status_stamp.to_string(),
                        ended_at: None,
                        project_id: None,
                        title: Some(status_title),
                        payload_json: payload.to_string(),
                        confidence: 0.0,
                        created_at: scan.now.to_string(),
                    });
                }
            }
            Err(err) => {
                status_desc = format!("status failed: {err}");
                fragment
                    .warnings
                    .push(format!("git collector: {repo_root}: {err}"));
            }
        }
    }
    trace(
        "git",
        format!("{repo_root}: {window_commits} commit(s) in window, {status_desc}"),
    );
    fragment
}

/// Canonical repository roots touched by a slice of events (agent working
/// directories, edited/read files, git roots). Missing paths are ignored.
pub fn touched_repo_roots(events: &[crate::models::Event]) -> Vec<PathBuf> {
    let mut roots: BTreeSet<PathBuf> = BTreeSet::new();
    for event in events {
        if event.source == "git" {
            continue;
        }
        let payload = event.payload();
        for key in ["cwd", "directory", "project_dir", "file_path"] {
            let Some(raw) = payload.get(key).and_then(|v| v.as_str()) else {
                continue;
            };
            let raw = raw.trim();
            if raw.is_empty() {
                continue;
            }
            let path = Path::new(raw);
            if !path.is_absolute() {
                continue;
            }
            if let Some(root) = git_root_for(path) {
                let canonical = canonical_repo_root(&root).unwrap_or(root);
                roots.insert(normalize_path(&canonical));
            }
        }
    }
    roots.into_iter().collect()
}

struct ParsedCommit {
    hash: String,
    short_hash: String,
    author_date: String,
    decorations: String,
    author: String,
    subject: String,
    body: String,
    files: Vec<String>,
}

/// Parse one `git log` record produced by the collector's `--format` string.
fn parse_commit_record(record: &str) -> Option<ParsedCommit> {
    let record = record.trim_start_matches(['\r', '\n']);
    if record.trim().is_empty() {
        return None;
    }
    let mut fields = record.splitn(9, '\x1f');
    let hash = fields.next()?.trim().to_string();
    if hash.is_empty() {
        return None;
    }
    let short_hash = fields.next()?.trim().to_string();
    let author_date = fields.next()?.trim().to_string();
    let _commit_date = fields.next()?;
    let decorations = fields.next()?.to_string();
    let author = fields.next()?.trim().to_string();
    let subject = fields.next()?.to_string();
    let body = fields.next()?.to_string();
    let files_part = fields.next().unwrap_or("");

    let files = files_part
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect();

    Some(ParsedCommit {
        hash,
        short_hash,
        author_date,
        decorations,
        author,
        subject,
        body,
        files,
    })
}

/// Extract the branch name from git's `%D` decoration list.
fn branch_from_decorations(decorations: &str) -> String {
    let parts: Vec<&str> = decorations
        .split(',')
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect();
    for part in &parts {
        if let Some(rest) = part.strip_prefix("HEAD -> ") {
            let branch = rest.trim();
            if !branch.is_empty() {
                return branch.to_string();
            }
        }
    }
    if let Some(first) = parts.first() {
        let mut name = first.trim();
        if let Some(rest) = name.strip_prefix("HEAD -> ") {
            name = rest.trim();
        }
        if let Some(rest) = name.strip_prefix("tag: ") {
            name = rest.trim();
        }
        if let Some(rest) = name.strip_prefix("origin/") {
            name = rest.trim();
        }
        if !name.is_empty() {
            return name.to_string();
        }
    }
    "HEAD".to_string()
}

/// Best-effort remote URL for a repo: `origin` URL, else first `remote -v` line.
/// Project path (e.g. `group/project`) of a repository's `origin` remote, if parseable.
pub fn origin_project_path(root: &Path) -> Option<String> {
    let url = run_git(root, &["remote", "get-url", "origin"]).ok()?;
    remote_path_from_url(url.trim())
}

/// Extract `group/project` from an HTTPS or scp-style git remote URL.
pub fn remote_path_from_url(url: &str) -> Option<String> {
    let url = url.trim();
    if url.is_empty() {
        return None;
    }
    let rest = if let Some(idx) = url.find("://") {
        url[idx + 3..].split_once('/')?.1
    } else if let Some((_, after)) = url.split_once(':') {
        // scp-like syntax: git@host:group/project.git
        after
    } else {
        return None;
    };
    let rest = rest
        .trim_matches('/')
        .trim_end_matches(".git")
        .trim_end_matches('/');
    if rest.is_empty() || !rest.contains('/') || rest.contains(char::is_whitespace) {
        return None;
    }
    Some(rest.to_string())
}

fn detect_remote(root: &Path) -> String {
    if let Ok(out) = run_git(root, &["remote", "get-url", "origin"]) {
        let url = out.trim();
        if !url.is_empty() {
            return url.to_string();
        }
    }
    if let Ok(out) = run_git(root, &["remote", "-v"]) {
        if let Some(line) = out.lines().map(str::trim).find(|l| !l.is_empty()) {
            return line.to_string();
        }
    }
    String::new()
}

/// Run `git -C <root> <args...>` with separate argv entries (no shell).
/// Returns trimmed stdout on success, or a human-readable error string.
fn run_git(root: &Path, args: &[&str]) -> Result<String, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        // Do not let an ambient repository context override `-C`.
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .map_err(|e| format!("failed to spawn git: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let detail = stderr.trim();
        let sub = args.first().copied().unwrap_or("command");
        return Err(if detail.is_empty() {
            format!("git {sub} exited with status {}", output.status)
        } else {
            format!("git {sub} failed: {detail}")
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Nearest ancestor of `path` (or `path` itself) that contains a `.git` entry.
pub fn git_root_for(path: &Path) -> Option<PathBuf> {
    let start = if path.is_dir() {
        path.to_path_buf()
    } else {
        path.parent()?.to_path_buf()
    };
    let mut cur = normalize_path(&start);
    loop {
        if cur.join(".git").exists() {
            return Some(cur);
        }
        match cur.parent() {
            Some(parent) if parent != cur => cur = parent.to_path_buf(),
            _ => return None,
        }
    }
}

/// Canonical repository root for `path`: resolves linked git worktrees to the
/// main worktree root (`--git-common-dir`'s parent). Falls back to the plain
/// `git_root_for` result when git cannot be queried.
pub fn canonical_repo_root(path: &Path) -> Option<PathBuf> {
    let top = git_root_for(path)?;
    // Normal repositories have a `.git` directory and are already canonical.
    // Only linked worktrees (and submodules) use a `.git` file and need git.
    if top.join(".git").is_dir() {
        return Some(top);
    }
    match run_git(&top, &["rev-parse", "--git-common-dir"]) {
        Ok(common) => {
            let common = common.trim();
            if common.is_empty() {
                return Some(top);
            }
            let p = Path::new(common);
            let abs = if p.is_absolute() {
                normalize_path(p)
            } else {
                normalize_path(&top.join(p))
            };
            if abs.file_name().map(|n| n == ".git").unwrap_or(false) {
                if let Some(main_root) = abs.parent() {
                    return Some(main_root.to_path_buf());
                }
            }
            Some(top)
        }
        Err(_) => Some(top),
    }
}

fn walk_repos(dir: &Path, depth: usize, max_depth: usize, out: &mut BTreeSet<PathBuf>) {
    if dir.join(".git").exists() {
        out.insert(normalize_path(dir));
        return;
    }
    if depth >= max_depth {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        if path.is_dir() {
            walk_repos(&path, depth + 1, max_depth, out);
        }
    }
}

/// Find git repositories under the given scan roots (depth-limited, skips hidden dirs).
pub fn discover_repos(scan_roots: &[PathBuf]) -> Vec<PathBuf> {
    let mut found: BTreeSet<PathBuf> = BTreeSet::new();
    for root in scan_roots {
        if root.is_dir() {
            walk_repos(root, 0, 3, &mut found);
        }
    }
    found.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::parse_rfc3339;
    use std::process::{Command, Output};

    fn git_cmd(dir: &Path) -> Command {
        let mut cmd = Command::new("git");
        cmd.current_dir(dir)
            .args([
                "-c",
                "user.name=Recap Test",
                "-c",
                "user.email=recap-test@example.com",
            ])
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE");
        cmd
    }

    fn run_ok(cmd: &mut Command) -> Output {
        let out = cmd.output().expect("git should be installed");
        assert!(
            out.status.success(),
            "git failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    fn init_repo(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        run_ok(git_cmd(dir).args(["init", "-b", "main"]));
    }

    fn commit_files(repo: &Path, files: &[(&str, &str)], message: &str, date: &str) {
        for (name, content) in files {
            let path = repo.join(name);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(path, content).unwrap();
        }
        run_ok(git_cmd(repo).args(["add", "-A"]));
        run_ok(
            git_cmd(repo)
                .args(["commit", "-m", message])
                .env("GIT_AUTHOR_DATE", date)
                .env("GIT_COMMITTER_DATE", date),
        );
    }

    fn req(start: &str, end: &str) -> CollectRequest {
        CollectRequest {
            start: parse_rfc3339(start).unwrap(),
            end: parse_rfc3339(end).unwrap(),
        }
    }

    fn touch_git(dir: &Path) {
        std::fs::create_dir_all(dir.join(".git")).unwrap();
    }

    #[test]
    fn git_root_lookup_walks_up() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        touch_git(&repo);
        let nested = repo.join("src").join("deep");
        std::fs::create_dir_all(&nested).unwrap();
        assert_eq!(git_root_for(&nested), Some(normalize_path(&repo)));
        assert_eq!(git_root_for(&repo.join("src/main.rs")), Some(normalize_path(&repo)));
        assert_eq!(git_root_for(tmp.path()), None);
    }

    #[test]
    fn remote_project_path_is_parsed_from_common_urls() {
        assert_eq!(
            remote_path_from_url("https://gitlab.com/royhananwar/calendar-weather-service.git").as_deref(),
            Some("royhananwar/calendar-weather-service")
        );
        assert_eq!(
            remote_path_from_url("git@gitlab.com:group/sub/project.git").as_deref(),
            Some("group/sub/project")
        );
        assert_eq!(
            remote_path_from_url("ssh://git@gitlab.com/group/proj.git").as_deref(),
            Some("group/proj")
        );
        assert_eq!(
            remote_path_from_url("https://user:token@gitlab.com/group/proj").as_deref(),
            Some("group/proj")
        );
        assert_eq!(remote_path_from_url(""), None);
        assert_eq!(remote_path_from_url("/local/path/repo"), None);
        assert_eq!(remote_path_from_url("not a url"), None);
    }

    #[test]
    fn canonical_root_collapses_linked_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let main_repo = tmp.path().join("main-repo");
        init_repo(&main_repo);
        commit_files(
            &main_repo,
            &[("README.md", "hi\n")],
            "init",
            "2026-12-25T01:00:00Z",
        );
        let wt = tmp.path().join("wt-feature");
        run_ok(git_cmd(&main_repo).args([
            "worktree",
            "add",
            "-b",
            "feature",
            wt.to_str().unwrap(),
        ]));
        assert!(wt.join(".git").is_file(), "linked worktree has a .git file");
        let canonical_wt = canonical_repo_root(&wt).unwrap().canonicalize().unwrap();
        let canonical_main = normalize_path(&main_repo).canonicalize().unwrap();
        assert_eq!(canonical_wt, canonical_main);
        assert_eq!(
            canonical_repo_root(&main_repo).unwrap().canonicalize().unwrap(),
            canonical_main
        );
        assert_eq!(canonical_repo_root(tmp.path()), None);
    }

    #[test]
    fn discover_repos_finds_nested_and_skips_hidden() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("alpha");
        let b = tmp.path().join("group").join("beta");
        let hidden = tmp.path().join(".hidden").join("gamma");
        touch_git(&a);
        touch_git(&b);
        touch_git(&hidden);
        std::fs::create_dir_all(a.join("src")).unwrap();
        let repos = discover_repos(&[tmp.path().to_path_buf()]);
        assert_eq!(repos, vec![normalize_path(&a), normalize_path(&b)]);
    }

    // ---- collect() tests ----

    #[test]
    fn window_filters_commits_and_maps_fields() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        commit_files(
            &repo,
            &[("old.txt", "old")],
            "older work",
            "2026-12-24T10:00:00Z",
        );
        commit_files(
            &repo,
            &[("src/a.txt", "a"), ("b.txt", "b")],
            "second commit",
            "2026-12-25T11:30:00Z",
        );

        let cfg = Config::default();
        let outcome = collect(
            &cfg,
            &req("2026-12-25T00:00:00Z", "2026-12-26T00:00:00Z"),
            &[repo.clone()], &[]);

        assert!(outcome.warnings.is_empty(), "warnings: {:?}", outcome.warnings);
        assert_eq!(outcome.events.len(), 1, "events: {:?}", outcome.events);
        let ev = &outcome.events[0];
        assert_eq!(ev.source, "git");
        assert_eq!(ev.kind, "git_commit");
        assert_eq!(ev.started_at, "2026-12-25T11:30:00Z");
        assert_eq!(ev.ended_at, None);
        assert_eq!(ev.project_id, None);
        assert_eq!(ev.confidence, 0.0);
        assert!(!ev.created_at.is_empty());
        assert_eq!(ev.title.as_deref(), Some("second commit"));

        let payload = ev.payload();
        let hash = payload["hash"].as_str().unwrap();
        assert_eq!(hash.len(), 40);
        assert_eq!(payload["short_hash"].as_str().unwrap(), &hash[..7]);
        assert_eq!(payload["message"].as_str().unwrap(), "second commit");
        assert_eq!(payload["body"].as_str().unwrap(), "");
        assert_eq!(payload["branch"].as_str().unwrap(), "main");
        assert_eq!(
            payload["files"],
            serde_json::json!(["b.txt", "src/a.txt"])
        );
        assert_eq!(
            payload["repo_root"].as_str().unwrap(),
            normalize_path(&repo).to_string_lossy()
        );
        assert_eq!(payload["remote_url"].as_str().unwrap(), "");
        assert_eq!(payload["author"].as_str().unwrap(), "Recap Test");

        let expected_id = format!("evt_{}", &sha256_hex(&format!("git|commit|{hash}"))[..16]);
        assert_eq!(ev.id, expected_id);
        assert_eq!(outcome.cursor.as_deref(), Some("2026-12-25T11:30:00Z"));
    }

    #[test]
    fn multiline_commit_body_is_not_confused_with_files() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        std::fs::write(repo.join("a.txt"), "a").unwrap();
        run_ok(git_cmd(&repo).args(["add", "-A"]));
        run_ok(
            git_cmd(&repo)
                .args(["commit", "-m", "subject line", "-m", "first body\nsecond body"])
                .env("GIT_AUTHOR_DATE", "2026-12-25T09:00:00Z")
                .env("GIT_COMMITTER_DATE", "2026-12-25T09:00:00Z"),
        );

        let outcome = collect(
            &Config::default(),
            &req("2026-12-25T00:00:00Z", "2026-12-26T00:00:00Z"),
            &[repo], &[]);
        assert_eq!(outcome.events.len(), 1);
        let payload = outcome.events[0].payload();
        assert_eq!(payload["message"].as_str().unwrap(), "subject line");
        assert_eq!(
            payload["body"].as_str().unwrap(),
            "first body\nsecond body"
        );
        assert_eq!(payload["files"], serde_json::json!(["a.txt"]));
    }

    #[test]
    fn redacts_secrets_in_commit_message_and_body() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        std::fs::write(repo.join("a.txt"), "a").unwrap();
        run_ok(git_cmd(&repo).args(["add", "-A"]));
        run_ok(
            git_cmd(&repo)
                .args([
                    "commit",
                    "-m",
                    "use token ghp_abcdefghijklmnopqrstuvwxyz0123456789",
                    "-m",
                    "export API_KEY=supersecretvalue123",
                ])
                .env("GIT_AUTHOR_DATE", "2026-12-25T09:00:00Z")
                .env("GIT_COMMITTER_DATE", "2026-12-25T09:00:00Z"),
        );

        let outcome = collect(
            &Config::default(),
            &req("2026-12-25T00:00:00Z", "2026-12-26T00:00:00Z"),
            &[repo], &[]);
        assert_eq!(outcome.events.len(), 1);
        let ev = &outcome.events[0];
        let title = ev.title.as_deref().unwrap();
        assert!(!title.contains("ghp_abcdefghijklmnopqrstuvwxyz0123456789"));
        assert!(title.contains("[REDACTED]"));
        let payload = ev.payload();
        let body = payload["body"].as_str().unwrap();
        assert!(!body.contains("supersecretvalue123"));
        assert!(body.contains("[REDACTED]"));
    }

    #[test]
    fn dirty_tree_emits_one_stable_status_event() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        let now = chrono::Utc::now();
        let commit_date = format_rfc3339(now - Duration::hours(1));
        commit_files(&repo, &[("a.txt", "a")], "initial", &commit_date);
        std::fs::write(repo.join("dirty.txt"), "uncommitted").unwrap();

        let cfg = Config::default();
        // The dirty tree reflects "now", so the snapshot is only emitted for a
        // window that contains the present.
        let request = CollectRequest {
            start: now - Duration::hours(6),
            end: now + Duration::hours(6),
        };
        let window_end = format_rfc3339(request.end);
        let first = collect(&cfg, &request, &[repo.clone()], &[]);
        let second = collect(&cfg, &request, &[repo.clone()], &[]);

        assert!(first.warnings.is_empty());
        let statuses: Vec<&Event> = first
            .events
            .iter()
            .filter(|e| e.kind == "git_status")
            .collect();
        assert_eq!(statuses.len(), 1, "events: {:?}", first.events);
        let status = statuses[0];
        assert_eq!(status.source, "git");
        let stamp = parse_rfc3339(&status.started_at).unwrap();
        assert!(stamp >= request.start && stamp < request.end);
        assert!(stamp >= now - Duration::seconds(1));
        assert_eq!(status.ended_at, None);
        assert_eq!(
            status.title.as_deref(),
            Some("Uncommitted changes in 1 file")
        );

        let repo_root = normalize_path(&repo).to_string_lossy().into_owned();
        let expected_id = format!(
            "evt_{}",
            &sha256_hex(&format!("git|status|{repo_root}|{window_end}"))[..16]
        );
        assert_eq!(status.id, expected_id);
        let payload = status.payload();
        assert_eq!(payload["files"], serde_json::json!(["dirty.txt"]));
        assert_eq!(payload["repo_root"].as_str().unwrap(), repo_root);

        // Same window -> identical status event id (no per-day duplication).
        let second_status = second
            .events
            .iter()
            .find(|e| e.kind == "git_status")
            .expect("second collect should emit git_status");
        assert_eq!(second_status.id, status.id);

        // Commit (an hour ago) comes before the status snapshot (now).
        assert_eq!(first.events.len(), 2);
        assert_eq!(first.events[0].kind, "git_commit");
        assert_eq!(first.events[1].kind, "git_status");
        assert_eq!(first.cursor.as_deref(), Some(status.started_at.as_str()));
    }

    #[test]
    fn dirty_tree_title_pluralizes_multiple_files() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        commit_files(&repo, &[("a.txt", "a")], "initial", "2026-12-20T10:00:00Z");
        std::fs::write(repo.join("dirty-one.txt"), "x").unwrap();
        std::fs::write(repo.join("dirty-two.txt"), "y").unwrap();

        let now = chrono::Utc::now();
        let request = CollectRequest {
            start: now - Duration::hours(6),
            end: now + Duration::hours(6),
        };
        // Mark the repo touched so a dirty snapshot is emitted without in-window commits.
        let outcome = collect(&Config::default(), &request, &[repo.clone()], &[repo]);
        let status = outcome
            .events
            .iter()
            .find(|e| e.kind == "git_status")
            .expect("dirty repo should emit git_status");
        assert_eq!(
            status.title.as_deref(),
            Some("Uncommitted changes in 2 files")
        );
    }

    #[test]
    fn untouched_dirty_repo_gets_status_only_when_touched() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        commit_files(&repo, &[("a.txt", "a")], "old commit", "2026-12-20T10:00:00Z");
        std::fs::write(repo.join("dirty.txt"), "uncommitted").unwrap();

        let now = chrono::Utc::now();
        let request = CollectRequest {
            start: now - Duration::hours(6),
            end: now + Duration::hours(6),
        };
        // No commits in window, repo not touched by agent activity -> no snapshot.
        let untouched = collect(&Config::default(), &request, &[repo.clone()], &[]);
        assert!(untouched.events.is_empty(), "events: {:?}", untouched.events);

        // Touched by agent activity -> dirty snapshot is included.
        let touched = collect(&Config::default(), &request, &[repo.clone()], &[repo]);
        assert_eq!(touched.events.len(), 1);
        assert_eq!(touched.events[0].kind, "git_status");
    }

    #[test]
    fn historical_window_never_emits_status_event() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        commit_files(&repo, &[("a.txt", "a")], "initial", "2026-12-20T10:00:00Z");
        std::fs::write(repo.join("dirty.txt"), "uncommitted").unwrap();

        let outcome = collect(
            &Config::default(),
            &req("2026-12-20T00:00:00Z", "2026-12-21T00:00:00Z"),
            &[repo], &[]);
        assert!(outcome.warnings.is_empty());
        assert!(outcome.events.iter().all(|e| e.kind != "git_status"));
        assert_eq!(outcome.events.len(), 1);
        assert_eq!(outcome.events[0].kind, "git_commit");
    }

    #[test]
    fn clean_tree_emits_no_status_event() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        commit_files(&repo, &[("a.txt", "a")], "initial", "2026-12-24T10:00:00Z");

        let outcome = collect(
            &Config::default(),
            &req("2026-12-24T00:00:00Z", "2026-12-25T00:00:00Z"),
            &[repo], &[]);
        assert!(outcome.warnings.is_empty());
        assert_eq!(outcome.events.len(), 1);
        assert_eq!(outcome.events[0].kind, "git_commit");
        assert!(outcome.events.iter().all(|e| e.kind != "git_status"));
    }

    #[test]
    fn non_repo_and_missing_roots_are_skipped_silently() {
        let tmp = tempfile::tempdir().unwrap();
        let plain = tmp.path().join("plain");
        std::fs::create_dir_all(&plain).unwrap();
        let missing = tmp.path().join("does-not-exist");

        let outcome = collect(
            &Config::default(),
            &req("2026-12-24T00:00:00Z", "2026-12-25T00:00:00Z"),
            &[plain, missing], &[]);
        assert!(outcome.events.is_empty());
        assert!(outcome.warnings.is_empty(), "warnings: {:?}", outcome.warnings);
        assert_eq!(outcome.cursor, None);
    }

    #[test]
    fn empty_roots_yield_empty_outcome() {
        let outcome = collect(
            &Config::default(),
            &req("2026-12-24T00:00:00Z", "2026-12-25T00:00:00Z"),
            &[], &[]);
        assert!(outcome.events.is_empty());
        assert!(outcome.warnings.is_empty());
        assert_eq!(outcome.cursor, None);
    }

    #[test]
    fn multiple_roots_are_merged_chronologically_and_deduped() {
        let tmp = tempfile::tempdir().unwrap();
        let alpha = tmp.path().join("alpha");
        let beta = tmp.path().join("beta");
        init_repo(&alpha);
        init_repo(&beta);
        commit_files(&alpha, &[("a.txt", "a")], "alpha work", "2026-12-24T09:00:00Z");
        commit_files(&beta, &[("b.txt", "b")], "beta work", "2026-12-24T12:00:00Z");

        let outcome = collect(
            &Config::default(),
            &req("2026-12-24T00:00:00Z", "2026-12-25T00:00:00Z"),
            &[
                beta.clone(),
                alpha.clone(),
                alpha.join("."),
                beta.clone(),
            ], &[]);

        assert!(outcome.warnings.is_empty(), "warnings: {:?}", outcome.warnings);
        assert_eq!(outcome.events.len(), 2, "events: {:?}", outcome.events);
        assert_eq!(outcome.events[0].title.as_deref(), Some("alpha work"));
        assert_eq!(outcome.events[1].title.as_deref(), Some("beta work"));
        assert!(outcome.events[0].started_at < outcome.events[1].started_at);
        assert_eq!(outcome.cursor.as_deref(), Some("2026-12-24T12:00:00Z"));
    }

    #[test]
    fn remote_url_is_recorded_when_origin_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        init_repo(&repo);
        run_ok(git_cmd(&repo).args([
            "remote",
            "add",
            "origin",
            "https://example.com/acme/recap.git",
        ]));
        commit_files(&repo, &[("a.txt", "a")], "initial", "2026-12-24T10:00:00Z");

        let outcome = collect(
            &Config::default(),
            &req("2026-12-24T00:00:00Z", "2026-12-25T00:00:00Z"),
            &[repo], &[]);
        assert_eq!(outcome.events.len(), 1);
        let payload = outcome.events[0].payload();
        assert_eq!(
            payload["remote_url"].as_str().unwrap(),
            "https://example.com/acme/recap.git"
        );
    }

    #[test]
    fn branch_from_decorations_handles_common_forms() {
        assert_eq!(branch_from_decorations("HEAD -> main, origin/main"), "main");
        assert_eq!(
            branch_from_decorations("HEAD -> feature/x, tag: v1, origin/feature/x"),
            "feature/x"
        );
        assert_eq!(
            branch_from_decorations("origin/develop, tag: v2"),
            "develop"
        );
        assert_eq!(branch_from_decorations("tag: v1.0"), "v1.0");
        assert_eq!(branch_from_decorations(""), "HEAD");
        assert_eq!(branch_from_decorations("HEAD"), "HEAD");
    }
}
