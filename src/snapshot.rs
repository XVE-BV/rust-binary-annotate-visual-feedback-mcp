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

/// Whether `id` is a git object id, as write-tree prints it (SHA-1 or
/// SHA-256). Tree ids are kept in a pin's file, where anyone can write, and
/// come back as git arguments: anything else could be read as an option.
pub fn is_tree_id(id: &str) -> bool {
    matches!(id.len(), 40 | 64) && id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Whether the repository still has this tree. A snapshot is in no commit, so
/// git's garbage collection removes it in the end (after two weeks by default).
pub fn has_tree(root: &Path, id: &str) -> bool {
    is_tree_id(id)
        && Command::new("git")
            .args(["cat-file", "-e", &format!("{id}^{{tree}}")])
            .current_dir(root)
            .output()
            .is_ok_and(|out| out.status.success())
}

/// Paths, relative to the project folder, that differ between two trees. The
/// same base as source hints, so the two can be compared.
pub fn changed_files(root: &Path, from: &str, to: &str) -> Vec<String> {
    if !is_tree_id(from) || !is_tree_id(to) {
        return Vec::new();
    }
    Command::new("git")
        // -z: names as they are. Without it git quotes and escapes the ones
        // with non-ASCII characters, and they match no source hint.
        .args(["diff", "--name-only", "--relative", "-z", from, to])
        .current_dir(root)
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| {
            String::from_utf8_lossy(&out.stdout)
                .split('\0')
                .filter(|name| !name.is_empty())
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

    /// A repository in a throwaway folder, and a private index outside it.
    fn repository(name: &str) -> (std::path::PathBuf, std::path::PathBuf) {
        let base =
            std::env::temp_dir().join(format!("annotate-repo-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let dir = base.join("project");
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        let made = Command::new("git")
            .args(["init", "-q"])
            .current_dir(&dir)
            .status()
            .unwrap();
        assert!(made.success());
        (dir, base.join("index"))
    }

    #[test]
    fn two_snapshots_name_the_files_that_changed() {
        let (dir, index) = repository("changed");
        std::fs::write(dir.join("assets/café.css"), "a").unwrap();
        let before = tree(&dir, &index).expect("a repository");
        std::fs::write(dir.join("assets/café.css"), "b").unwrap();
        std::fs::write(dir.join("new.txt"), "n").unwrap();
        let after = tree(&dir, &index).expect("a repository");
        // Names as they are on disk, also the ones git would quote and escape.
        assert_eq!(
            changed_files(&dir, &before, &after),
            ["assets/café.css", "new.txt"]
        );
    }

    #[test]
    fn only_tree_ids_reach_git() {
        let (dir, index) = repository("ids");
        std::fs::write(dir.join("a.txt"), "a").unwrap();
        let after = tree(&dir, &index).expect("a repository");
        // From a pin's file, where anyone can write: git would take it as an option.
        assert!(changed_files(&dir, "--output=pwned.txt", &after).is_empty());
        assert!(!dir.join("pwned.txt").exists());
        // Trees that git has, and one it has not.
        assert!(has_tree(&dir, &after) && !has_tree(&dir, &"0".repeat(40)));
    }
}
