//! Live reload: watch the project for code changes and tell the server which
//! files changed, in batches.

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use tokio::sync::mpsc;

/// Folders that change by themselves (VCS, caches, uploads, compiled views,
/// our own annotations) or hold dependencies: never a reason to reload.
/// A name counts wherever it is in the path, with one exception, see `relevant`.
const IGNORED_DIRS: &[&str] = &[
    ".git",
    ".annotate",
    ".idea",
    ".vscode",
    "node_modules",
    "vendor",
    "target",
    "uploads",
    "cache",
    "storage",
];

/// Files a browser shows the effect of. Blade views end in .php.
const WATCHED_EXTENSIONS: &[&str] = &[
    "css", "php", "html", "htm", "js", "mjs", "json", "twig", "svg",
];

/// Whether a change to `path` (inside `root`) should update the page.
pub fn relevant(root: &Path, path: &Path) -> bool {
    let rel = path.strip_prefix(root).unwrap_or(path);
    let names: Vec<&str> = rel
        .components()
        .filter_map(|c| c.as_os_str().to_str())
        .collect();
    let in_ignored_dir = names.iter().enumerate().any(|(i, name)| {
        // Not every vendor folder holds dependencies: under resources/ Laravel
        // keeps the project's own versions of package views and translations.
        IGNORED_DIRS.contains(name) && !(*name == "vendor" && names[..i].contains(&"resources"))
    });
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    !in_ignored_dir && WATCHED_EXTENSIONS.contains(&ext)
}

pub fn is_css(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "css")
}

/// Watches `root` recursively. Each batch holds the relevant files that changed
/// within 300 ms of each other. Keep the returned watcher alive while watching.
pub fn watch(
    root: &Path,
) -> notify::Result<(RecommendedWatcher, mpsc::UnboundedReceiver<Vec<PathBuf>>)> {
    let (raw_tx, mut raw_rx) = mpsc::unbounded_channel::<PathBuf>();
    let filter_root = root.to_path_buf();
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
        if let Ok(event) = res
            && matches!(
                event.kind,
                EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
            )
        {
            // Filtered here, before the quiet period: a busy ignored folder
            // (npm install, a cache) must not hold a reload back.
            for path in event.paths {
                if relevant(&filter_root, &path) {
                    let _ = raw_tx.send(path);
                }
            }
        }
    })?;
    watcher.watch(root, RecursiveMode::Recursive)?;

    let (batch_tx, batch_rx) = mpsc::unbounded_channel();
    tokio::spawn(async move {
        while let Some(first) = raw_rx.recv().await {
            let mut batch = vec![first];
            // Editors save in bursts (temp file, rename, chmod): wait for quiet.
            while let Ok(Some(path)) =
                tokio::time::timeout(Duration::from_millis(300), raw_rx.recv()).await
            {
                batch.push(path);
            }
            batch.sort();
            batch.dedup();
            if batch_tx.send(batch).is_err() {
                break;
            }
        }
    });
    Ok((watcher, batch_rx))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn theme_and_view_files_count() {
        let root = Path::new("/site");
        assert!(relevant(
            root,
            Path::new("/site/public/wp-content/themes/acme/style.css")
        ));
        assert!(relevant(
            root,
            Path::new("/site/public/wp-content/themes/acme/theme.json")
        ));
        assert!(relevant(
            root,
            Path::new("/site/resources/views/welcome.blade.php")
        ));
    }

    #[test]
    fn caches_dependencies_and_logs_do_not() {
        let root = Path::new("/site");
        assert!(!relevant(
            root,
            Path::new("/site/storage/framework/views/abc.php")
        ));
        assert!(!relevant(
            root,
            Path::new("/site/vendor/laravel/framework/src/x.php")
        ));
        assert!(!relevant(
            root,
            Path::new("/site/public/wp-content/uploads/2026/12/x.svg")
        ));
        assert!(!relevant(root, Path::new("/site/.annotate/a-1.json")));
        assert!(!relevant(
            root,
            Path::new("/site/public/wp-content/debug.log")
        ));
    }

    #[test]
    fn a_folder_name_alone_does_not_hide_code() {
        let root = Path::new("/site");
        // Laravel: a project's own versions of package views, and its setup file.
        assert!(relevant(
            root,
            Path::new("/site/resources/views/vendor/mail/html/button.blade.php")
        ));
        assert!(relevant(root, Path::new("/site/bootstrap/app.php")));
        // Still dependencies and caches.
        assert!(!relevant(
            root,
            Path::new("/site/bootstrap/cache/packages.php")
        ));
        assert!(!relevant(
            root,
            Path::new("/site/public/wp-content/plugins/shop/vendor/autoload.php")
        ));
    }

    #[test]
    fn only_css_counts_as_css() {
        assert!(is_css(Path::new("a/style.css")));
        assert!(!is_css(Path::new("a/style.scss")));
    }
}
