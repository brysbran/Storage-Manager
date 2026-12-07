//! Filesystem change watching. Forwards change notifications to the engine as
//! `Command::FsEvents` so the index can be updated incrementally.

use crate::engine::Command;
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use std::path::Path;
use std::sync::mpsc::Sender;

/// Start watching `root` recursively. The returned watcher must be kept alive;
/// dropping it stops watching. Returns `None` if a watcher can't be created.
pub fn watch(root: &str, cmd_tx: Sender<Command>) -> Option<RecommendedWatcher> {
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        if let Ok(event) = res {
            if !event.paths.is_empty() {
                let _ = cmd_tx.send(Command::FsEvents(event.paths));
            }
        }
    })
    .ok()?;

    watcher
        .watch(Path::new(root), RecursiveMode::Recursive)
        .ok()?;
    Some(watcher)
}
