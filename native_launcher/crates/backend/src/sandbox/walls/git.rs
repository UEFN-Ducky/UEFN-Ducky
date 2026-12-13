//! Git rules for a sandbox's worktrees (S3.2): git inside the walls reaches only what a
//! commit needs in the person's repo, and nothing that later runs outside the walls.
//!
//! For each worktree the sandbox recorded that checks out (`gitops::checked_worktrees`):
//! read-write `<repo>/.git/{objects,refs,logs,lfs}` and that worktree's own
//! `<repo>/.git/worktrees/<name>`; read-only the rest of `<repo>/.git` (`config`, `hooks`,
//! `info`, `modules`, `packed-refs`, other worktrees). `packed-refs.lock` can't be made, so
//! deleting a packed branch, `git pack-refs` and `git gc` belong in the project (S8.1).
//! Touches the disk: call it from `spawn_blocking`.

use std::path::{Path, PathBuf};

use super::super::gitops;

/// Folders of the shared `.git` a worktree's commits write. Missing ones (`lfs` without
/// git-lfs) are left out: a rule for a path that isn't there is not granted.
const SHARED_RW: [&str; 4] = ["objects", "refs", "logs", "lfs"];

/// What a sandbox's worktrees add to its [`super::Policy`]: `rw` to `Policy.rw`, `ro` to `Policy.ro`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GitPaths {
    pub rw: Vec<PathBuf>,
    pub ro: Vec<PathBuf>,
}

/// The git paths `sandbox`'s recorded worktrees may use; rows that don't check out grant nothing.
pub fn git_paths(sandbox: &Path) -> GitPaths {
    let mut out = GitPaths::default();
    for gitops::Checked { git_dir, entry } in gitops::checked_worktrees(sandbox) {
        let shared = SHARED_RW.iter().map(|part| git_dir.join(part)).filter(|dir| dir.is_dir());
        for dir in shared.chain([entry]) {
            if !out.rw.contains(&dir) {
                out.rw.push(dir);
            }
        }
        if !out.ro.contains(&git_dir) {
            out.ro.push(git_dir);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::gitops::tests::{record_rows, repo_with_worktree, run_git};
    use crate::sandbox::paths;

    struct Setup {
        base: PathBuf,
        repo: PathBuf,
        sandbox: PathBuf,
        tree: PathBuf,
    }

    impl Setup {
        fn new() -> Self {
            let base = std::env::temp_dir().join(format!("ducky-wall-git-{}", crate::api::uuid4()));
            let (repo, sandbox, tree) = repo_with_worktree(&base);
            Setup { base, repo, sandbox, tree }
        }

        fn rows(&self, rows: &[(&Path, &Path)]) -> GitPaths {
            record_rows(&self.sandbox, rows);
            git_paths(&self.sandbox)
        }

        fn git(&self, part: &str) -> PathBuf {
            paths::norm(&self.repo.join(".git").join(part))
        }
    }

    impl Drop for Setup {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.base);
        }
    }

    fn writable(grants: &GitPaths, path: &Path) -> bool {
        grants.rw.iter().any(|dir| path.starts_with(dir))
    }

    fn readable(grants: &GitPaths, path: &Path) -> bool {
        writable(grants, path) || grants.ro.iter().any(|dir| path.starts_with(dir))
    }

    #[test]
    fn a_worktrees_objects_refs_and_logs_are_writable() {
        let s = Setup::new();
        let grants = s.rows(&[(&s.repo, &s.tree)]);
        for part in ["objects", "refs", "logs", "objects/pack", "refs/heads/main"] {
            assert!(writable(&grants, &s.git(part)), "{part} should be writable: {grants:?}");
        }
    }

    #[test]
    fn hooks_config_info_and_modules_are_read_only() {
        let s = Setup::new();
        let grants = s.rows(&[(&s.repo, &s.tree)]);
        for part in ["hooks/pre-commit", "config", "info/exclude", "modules/sub", "packed-refs", "packed-refs.lock", "HEAD"] {
            assert!(!writable(&grants, &s.git(part)), "{part} must not be writable: {grants:?}");
            assert!(readable(&grants, &s.git(part)), "{part} should stay readable: {grants:?}");
        }
    }

    #[test]
    fn only_this_worktrees_own_entry_is_writable() {
        let s = Setup::new();
        let other = s.base.join("elsewhere");
        run_git(&["worktree", "add", "-q", "--detach", &other.to_string_lossy(), "HEAD"], &s.repo);
        let grants = s.rows(&[(&s.repo, &s.tree)]);
        let own: Vec<_> = grants.rw.iter().filter(|dir| dir.starts_with(s.git("worktrees"))).collect();
        assert_eq!(own.len(), 1, "{grants:?}");
        assert!(writable(&grants, &own[0].join("index")));
        assert!(!writable(&grants, &s.git("worktrees/elsewhere/index")), "{grants:?}");
        assert!(readable(&grants, &s.git("worktrees/elsewhere/index")));
    }

    #[test]
    fn a_row_naming_a_repo_without_that_worktree_grants_nothing() {
        let s = Setup::new();
        let stranger = s.base.join("stranger");
        std::fs::create_dir_all(&stranger).unwrap();
        run_git(&["init", "-q"], &stranger);
        assert_eq!(s.rows(&[(&stranger, &s.tree)]), GitPaths::default());
    }

    #[test]
    fn a_row_whose_path_is_outside_the_sandbox_grants_nothing() {
        let s = Setup::new();
        let outside = s.base.join("outside");
        run_git(&["worktree", "add", "-q", "--detach", &outside.to_string_lossy(), "HEAD"], &s.repo);
        assert_eq!(s.rows(&[(&s.repo, &outside)]), GitPaths::default());
        assert_eq!(s.rows(&[(&s.repo, &s.sandbox)]), GitPaths::default());
    }
}
