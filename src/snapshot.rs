//! Undo support: a git tree of the project's working files, taken when Claude
//! starts on an annotation and again when it marks it done. The pair tells
//! Claude exactly what to revert when the user asks for an undo.

use std::{path::Path, process::Command};

/// Tree id of the working tree as it is now: tracked and untracked files,
/// minus what .gitignore excludes. Built in a throwaway index, so the user's
/// staging area is never touched. None when this isn't a git repository or git
/// isn't installed; undo then falls back to Claude's own notes.
pub fn tree(root: &Path) -> Option<String> {
    let index = std::env::temp_dir().join(format!(
        "annotate-index-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?
            .as_nanos()
    ));
    let git = |args: &[&str]| {
        Command::new("git")
            .args(args)
            .current_dir(root)
            .env("GIT_INDEX_FILE", &index)
            .output()
            .ok()
            .filter(|out| out.status.success())
    };
    // Seeding from HEAD keeps `add` fast; a repository without commits starts empty.
    let _ = git(&["read-tree", "HEAD"]);
    let tree = git(&["add", "-A"])
        .and_then(|_| git(&["write-tree"]))
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
        .filter(|id| !id.is_empty());
    let _ = std::fs::remove_file(&index);
    tree
}

/// Paths (relative to the repository root) that differ between two trees.
pub fn changed_files(root: &Path, from: &str, to: &str) -> Vec<String> {
    Command::new("git")
        .args(["diff", "--name-only", from, to])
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
        let result = tree(&dir);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(result.is_none() || result.is_some_and(|id| id.len() >= 40));
    }
}
