//! Watch pathnames with native OS file events (`FSEvents` on macOS), including
//! atomic replacement files and symlink targets, with zero idle polling.
use std::path::{Path, PathBuf, absolute};

use notify::{Event, EventHandler, EventKind, RecursiveMode, Watcher, event::ModifyKind};

use crate::errors::{Error, Result};

fn resolved_target(path: &Path) -> Option<PathBuf> {
    let target = crate::util::symlink_target(path)?;
    let joined = if target.is_absolute() {
        target
    } else {
        path.parent()?.join(target)
    };
    std::fs::canonicalize(&joined)
        .ok()
        .or_else(|| absolute(&joined).ok())
}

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
    if let Some(target) = resolved_target(&path) {
        tracing::debug!(
            "watching config symlink {} -> {}",
            path.display(),
            target.display()
        );
        if let Some(target_parent) = target.parent()
            && target_parent != parent
            && target_parent.exists()
            && let Err(err) = watcher.watch(target_parent, RecursiveMode::NonRecursive)
        {
            tracing::warn!(
                "watching config symlink target dir '{}': {err}",
                target_parent.display()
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
    let canonical = std::fs::canonicalize(&path).ok();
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
