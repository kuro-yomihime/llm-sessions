//! Workspace identity: canonicalize a recorded cwd, then roll it up to the
//! repository it belongs to.
//!
//! Never decode an agent's directory-name encoding here. Every encoding in use
//! (`-home-user-x`, `--abs--`, …) replaces `/` with `-` and is therefore
//! irreversible: `/tmp/a-b` and `/tmp/a/b` both encode to `-tmp-a-b`. Callers
//! pass the path the agent *recorded*; decoding survives only as a display
//! fallback tagged [`crate::model::PathTrust::Decoded`].

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};

/// Caches repo-root lookups; one scan touches the same directories repeatedly.
#[derive(Debug, Default)]
pub struct Resolver {
    recorded: HashMap<OsString, (PathBuf, PathBuf)>,
    roots: HashMap<PathBuf, Option<PathBuf>>,
}

impl Resolver {
    pub fn new() -> Self {
        Self::default()
    }

    /// Canonical workspace root for a recorded cwd.
    ///
    /// Resolves symlinks when the path still exists, walks up to the nearest
    /// enclosing repository, and maps a linked worktree onto its main
    /// worktree. Falls back to the literal path when the directory is gone.
    pub fn resolve(&mut self, recorded: &Path) -> PathBuf {
        self.resolve_with_cwd(recorded).1.to_path_buf()
    }

    /// Keep the exact cwd for live attribution alongside the rolled-up workspace.
    pub(crate) fn resolve_with_cwd(&mut self, recorded: &Path) -> (&Path, &Path) {
        let key = recorded.as_os_str();
        if !self.recorded.contains_key(key) {
            let canonical = fs::canonicalize(recorded).unwrap_or_else(|_| recorded.to_path_buf());
            let workspace = self
                .repo_root(&canonical)
                .unwrap_or_else(|| canonical.clone());
            self.recorded.insert(key.to_owned(), (canonical, workspace));
        }
        let (cwd, workspace) = &self.recorded[key];
        (cwd, workspace)
    }

    /// Cache misses too, but never use a non-repository ancestor as a workspace.
    fn repo_root(&mut self, start: &Path) -> Option<PathBuf> {
        let mut visited = 0;
        let mut root = None;
        for dir in start.ancestors() {
            if let Some(cached) = self.roots.get(dir) {
                root.clone_from(cached);
                break;
            }
            visited += 1;
            let dot_git = dir.join(".git");
            if let Ok(meta) = fs::metadata(&dot_git) {
                // A .git file means a linked worktree or submodule.
                if !meta.is_dir() {
                    root = main_worktree(&dot_git);
                }
                root.get_or_insert_with(|| dir.to_path_buf());
                break;
            }
        }
        for dir in start.ancestors().take(visited) {
            self.roots.insert(dir.to_path_buf(), root.clone());
        }
        root
    }
}

/// `.git` file -> `gitdir: <main>/.git/worktrees/<name>` -> `<main>`.
///
/// `commondir` inside the worktree admin directory points at the shared `.git`
/// directory; its parent is the main worktree.
fn main_worktree(dot_git_file: &Path) -> Option<PathBuf> {
    let text = fs::read_to_string(dot_git_file).ok()?;
    let gitdir = text.strip_prefix("gitdir:")?.trim();
    let admin = resolve_relative(dot_git_file.parent()?, Path::new(gitdir));

    let common = fs::read_to_string(admin.join("commondir")).ok()?;
    let common = resolve_relative(&admin, Path::new(common.trim()));
    let common = fs::canonicalize(&common).unwrap_or(common);
    // `<main>/.git` -> `<main>`; a bare repo has no worktree to roll up to.
    common.parent().map(Path::to_path_buf)
}

fn resolve_relative(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

/// `~`-shortened display form.
pub fn display(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn recorded_symlink_is_canonicalized_once_per_scan() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("target");
        let alias = tmp.path().join("alias");
        fs::create_dir(&target).unwrap();
        std::os::unix::fs::symlink(&target, &alias).unwrap();
        let mut resolver = Resolver::new();
        let canonical = fs::canonicalize(&target).unwrap();
        assert_eq!(resolver.resolve(&alias), canonical);
        fs::remove_file(&alias).unwrap();
        assert_eq!(resolver.resolve(&alias), canonical);
        assert_eq!(Resolver::new().resolve(&alias), alias);
    }

    #[test]
    fn repeated_cwds_and_siblings_reuse_the_scan_snapshot() {
        let tmp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(tmp.path()).unwrap();
        let shared = root.join("src");
        let first = shared.join("first");
        let second = shared.join("second");
        fs::create_dir(root.join(".git")).unwrap();
        fs::create_dir_all(&first).unwrap();
        fs::create_dir(&second).unwrap();
        let mut resolver = Resolver::new();
        assert_eq!(resolver.resolve(&first), root);
        fs::create_dir(shared.join(".git")).unwrap();
        assert_eq!(resolver.resolve(&second), root);
        assert_eq!(Resolver::new().resolve(&second), shared);
        assert_eq!(resolver.resolve(&first), root);
    }

    #[test]
    fn linked_worktree_rolls_up_to_main_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let main = tmp.path().join("repo");
        let admin = main.join(".git/worktrees/feature");
        fs::create_dir_all(&admin).unwrap();
        // Real git writes a relative `../..` here.
        fs::write(admin.join("commondir"), "../..\n").unwrap();

        let linked = tmp.path().join("wt/feature");
        fs::create_dir_all(&linked).unwrap();
        fs::write(
            linked.join(".git"),
            format!("gitdir: {}\n", admin.display()),
        )
        .unwrap();

        let resolved = Resolver::new().resolve(&linked);
        assert_eq!(resolved, fs::canonicalize(&main).unwrap());
    }

    #[test]
    fn subdirectory_rolls_up_to_repo_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("repo");
        fs::create_dir_all(root.join(".git")).unwrap();
        let deep = root.join("src/inner");
        fs::create_dir_all(&deep).unwrap();

        assert_eq!(
            Resolver::new().resolve(&deep),
            fs::canonicalize(&root).unwrap()
        );
    }

    #[test]
    fn vanished_directory_keeps_its_literal_path() {
        let gone = Path::new("/nonexistent-llm-sessions-test/project");
        assert_eq!(Resolver::new().resolve(gone), gone.to_path_buf());
    }
}
