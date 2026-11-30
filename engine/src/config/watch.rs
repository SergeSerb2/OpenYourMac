//! Watch pathnames with native OS file events (`FSEvents` on macOS), including
//! atomic replacement files and symlink targets, with zero idle polling.
use std::path::{Path, absolute};

use notify::{Event, EventHandler, EventKind, RecursiveMode, Watcher, event::ModifyKind};

use crate::errors::{Error, Result};

pub fn watch_path(watcher: &mut dyn Watcher, path: &Path) -> Result<()> {
    let path = absolute(path)?;
    let parent = path
        .parent()
        .ok_or_else(|| Error::InvalidConfig("config path must name a file".into()))?;
    // Native OS watcher on the parent directory: handles atomic temp-file
    // renames, direct edits, creation/removal, and symlink retargeting without
    // waking up every second to hash the directory. Keep watching when the file
    // disappears; never unwatch on Remove.
    watcher.watch(parent, RecursiveMode::NonRecursive)?;
    if let Some(target) = crate::util::symlink_target(&path) {
        tracing::debug!(
            "watching config symlink {} -> {}",
            path.display(),
            target.display()
        );
        // Watch the target's parent directory, or its nearest existing ancestor
        // when the target directory does not exist yet. As missing directories
        // are created, `affects()` matches via `starts_with` and `rewatch_configs`
        // advances the watch down to the target parent.
        if let Some(watch_dir) = target.ancestors().skip(1).find(|dir| dir.exists())
            && watch_dir != parent
            && let Err(err) = watcher.watch(watch_dir, RecursiveMode::NonRecursive)
        {
            tracing::warn!(
                "watching config symlink target dir '{}': {err}",
                watch_dir.display()
            );
        }
    }
    Ok(())
}

pub fn setup(path: &Path, handler: impl EventHandler) -> Result<Box<dyn Watcher>> {
    let mut watcher = notify::recommended_watcher(handler)?;
    watch_path(&mut watcher, path)?;
    Ok(Box::new(watcher))
}

pub fn affects(event: &Event, path: &Path) -> bool {
    if !matches!(
        event.kind,
        EventKind::Any
            | EventKind::Create(_)
            | EventKind::Remove(_)
            | EventKind::Modify(
                ModifyKind::Any | ModifyKind::Data(_) | ModifyKind::Name(_) | ModifyKind::Other
            )
    ) {
        return false;
    }
    let Ok(path) = absolute(path) else {
        return false;
    };
    let canonical = std::fs::canonicalize(&path)
        .ok()
        .or_else(|| crate::util::symlink_target(&path));
    event.paths.iter().any(|changed| {
        let Ok(changed) = absolute(changed) else {
            return false;
        };
        if path == changed || path.starts_with(&changed) {
            return true;
        }
        let changed_canonical = std::fs::canonicalize(&changed).ok();
        canonical.as_ref().is_some_and(|canon| {
            canon == &changed
                || canon.starts_with(&changed)
                || changed_canonical
                    .as_ref()
                    .is_some_and(|c| canon == c || canon.starts_with(c))
        })
    })
}
