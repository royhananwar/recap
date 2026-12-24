//! Git history collector.
//! `git_root_for` and `discover_repos` are part of the foundation;
//! `collect` is implemented by Task 4.

use super::{CollectOutcome, CollectRequest};
use crate::config::Config;
use crate::util::normalize_path;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

pub fn collect(_cfg: &Config, _req: &CollectRequest, _roots: &[PathBuf]) -> CollectOutcome {
    CollectOutcome::default()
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
}
