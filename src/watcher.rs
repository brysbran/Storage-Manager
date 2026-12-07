//! Filesystem notifications for the active drive.

use crate::engine::{Command, Drive, PathChange};
use notify::event::{ModifyKind, RenameMode};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use std::path::Path;
use std::sync::mpsc::Sender;

pub fn watch(drive: Drive, tx: Sender<Command>) -> notify::Result<RecommendedWatcher> {
    let root = drive.root.clone();
    let mut watcher = notify::recommended_watcher(move |result: notify::Result<notify::Event>| {
        let event = match result {
            Ok(event) if !event.need_rescan() => event,
            _ => {
                let _ = tx.send(Command::WatchGap(drive.clone()));
                return;
            }
        };
        let changes = match event.kind {
            EventKind::Access(_) => return,
            EventKind::Modify(ModifyKind::Name(RenameMode::Both)) if event.paths.len() == 2 => {
                vec![
                    (event.paths[0].clone(), PathChange::Removed),
                    (event.paths[1].clone(), PathChange::Added),
                ]
            }
            kind => {
                let change = match kind {
                    EventKind::Remove(_)
                    | EventKind::Modify(ModifyKind::Name(RenameMode::From)) => PathChange::Removed,
                    EventKind::Create(_) | EventKind::Modify(ModifyKind::Name(_)) => {
                        PathChange::Added
                    }
                    _ => PathChange::Changed,
                };
                event.paths.into_iter().map(|path| (path, change)).collect()
            }
        };
        if !changes.is_empty() {
            let _ = tx.send(Command::FsEvents(drive.clone(), changes));
        }
    })?;
    watcher.watch(Path::new(&root), RecursiveMode::Recursive)?;
    Ok(watcher)
}
