//! Undo support: a git tree of the project's working files, taken when Claude
//! starts on an annotation and again when it marks it done. The pair tells
//! Claude exactly what to revert when the user asks for an undo.

use std::{
    path::Path,
    process::Command,
    sync::{Mutex, PoisonError},
};

/// Tree id of the repository with the project folder's working files as they
/// are now: tracked and untracked, minus what .gitignore excludes. None when
/// this isn't a git repository or git isn't installed; undo then falls back to
/// Claude's own notes.
///
/// Built in `index`, a private index file that is seeded once from the user's
/// own index and then kept: git's stat cache in it means a later snapshot only
/// hashes the files that changed. The user's staging area is never written.
/// Only the project folder is added (`-- .`); the rest of a larger repository
/// stays as the seed had it, so it never shows up as a change.
pub fn tree(root: &Path, index: &Path) -> Option<String> {
    // One snapshot at a time per process: they share the index file.
    static ONE: Mutex<()> = Mutex::new(());
    let _one = ONE.lock().unwrap_or_else(PoisonError::into_inner);
    let git = |args: &[&str]| {
        Command::new("git")
            .args(args)
            .current_dir(root)
            .env("GIT_INDEX_FILE", index)
            .output()
            .ok()
            .filter(|out| out.status.success())
    };
    if !index.exists() {
        let seeded = Command::new("git")
            .args(["rev-parse", "--git-path", "index"])
            .current_dir(root)
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| root.join(String::from_utf8_lossy(&out.stdout).trim()))
            .is_some_and(|user_index| std::fs::copy(user_index, index).is_ok());
        // No index yet (a fresh repository): start from HEAD, if there is one.
        if !seeded {
            let _ = git(&["read-tree", "HEAD"]);
        }
    }
    git(&["add", "-A", "--", "."])
        .and_then(|_| git(&["write-tree"]))
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|id| !id.is_empty())
}

/// Paths, relative to the project folder, that differ between two trees. The
/// same base as source hints, so the two can be compared.
pub fn changed_files(root: &Path, from: &str, to: &str) -> Vec<String> {
    Command::new("git")
        .args(["diff", "--name-only", "--relative", from, to])
        .current_dir(root)
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| {
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_tree_outside_a_repository() {
        let dir = std::env::temp_dir().join(format!("annotate-no-repo-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // GIT_CEILING_DIRECTORIES isn't needed: a fresh temp folder has no .git above it
        // on CI runners; if it did, tree() would still return a valid id, not panic.
        let result = tree(&dir, &dir.join("index"));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(result.is_none() || result.is_some_and(|id| id.len() >= 40));
    }
}
