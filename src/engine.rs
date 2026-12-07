//! Background engine thread. Owns the index; the UI talks to it over channels.

use crate::index::{now_secs, system_time_to_secs, FileEntry, Index};
use crate::{ops, scanner, search, watcher};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How often coalesced filesystem changes are applied to the index.
const FS_FLUSH_INTERVAL: Duration = Duration::from_millis(1200);
/// Minimum spacing between cache saves triggered by live changes.
const SAVE_INTERVAL: Duration = Duration::from_secs(15);

/// Requests sent from the UI to the engine.
pub enum Command {
    /// Switch to a drive: load its cache if present, otherwise scan.
    SetDrive(String),
    /// Force a fresh scan of the given drive.
    Rescan(String),
    Search {
        query: String,
        generation: u64,
    },
    Largest {
        limit: usize,
    },
    Delete {
        paths: Vec<PathBuf>,
    },
    /// Paths reported changed by the filesystem watcher.
    FsEvents(Vec<PathBuf>),
}

/// Events sent from the engine back to the UI.
pub enum Event {
    ScanStarted,
    ScanProgress {
        count: usize,
    },
    ScanDone {
        total: usize,
        built_at: u64,
        from_cache: bool,
    },
    SearchResults {
        generation: u64,
        results: Vec<FileEntry>,
    },
    LargestResults {
        results: Vec<FileEntry>,
    },
    Deleted {
        paths: Vec<PathBuf>,
        freed: u64,
    },
    IndexUpdated {
        total: usize,
    },
    Error(String),
}

pub struct EngineHandle {
    pub tx: Sender<Command>,
    pub rx: Receiver<Event>,
    /// Set by the UI to abort an in-progress scan.
    pub cancel: Arc<AtomicBool>,
}

pub fn spawn() -> EngineHandle {
    let (cmd_tx, cmd_rx) = channel::<Command>();
    let (evt_tx, evt_rx) = channel::<Event>();
    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_worker = cancel.clone();
    let watch_tx = cmd_tx.clone();

    std::thread::spawn(move || engine_loop(cmd_rx, evt_tx, cancel_worker, watch_tx));

    EngineHandle {
        tx: cmd_tx,
        rx: evt_rx,
        cancel,
    }
}

// `_watch_guard` is reassigned but never read; holding it is what keeps the
// active filesystem watcher alive (dropping/replacing it stops the old watch).
#[allow(unused_assignments)]
fn engine_loop(
    cmd_rx: Receiver<Command>,
    evt_tx: Sender<Event>,
    cancel_worker: Arc<AtomicBool>,
    watch_tx: Sender<Command>,
) {
    let mut index = Index::default();
    let mut _watch_guard = None; // keeps the active watcher alive
    let mut pending: HashSet<PathBuf> = HashSet::new();
    let mut last_flush = Instant::now();
    let mut last_save = Instant::now();

    loop {
        match cmd_rx.recv_timeout(FS_FLUSH_INTERVAL) {
            Ok(Command::SetDrive(root)) => {
                cancel_worker.store(false, Ordering::Relaxed);
                if let Some(loaded) = Index::load(&root) {
                    let built = loaded.built_at.unwrap_or(0);
                    let total = loaded.entries.len();
                    index = loaded;
                    let _ = evt_tx.send(Event::ScanDone {
                        total,
                        built_at: built,
                        from_cache: true,
                    });
                } else {
                    run_scan(&root, &cancel_worker, &evt_tx, &mut index);
                }
                _watch_guard = watcher::watch(&root, watch_tx.clone());
                pending.clear();
            }
            Ok(Command::Rescan(root)) => {
                cancel_worker.store(false, Ordering::Relaxed);
                run_scan(&root, &cancel_worker, &evt_tx, &mut index);
                _watch_guard = watcher::watch(&root, watch_tx.clone());
                pending.clear();
            }
            Ok(Command::Search { query, generation }) => {
                let results = search::search(&index.entries, &query, 1000);
                let _ = evt_tx.send(Event::SearchResults {
                    generation,
                    results,
                });
            }
            Ok(Command::Largest { limit }) => {
                let results = search::largest(&index.entries, limit);
                let _ = evt_tx.send(Event::LargestResults { results });
            }
            Ok(Command::Delete { paths }) => match ops::delete_to_trash(&paths) {
                Ok(()) => {
                    let set: HashSet<&PathBuf> = paths.iter().collect();
                    let mut freed = 0u64;
                    index.entries.retain(|e| {
                        if set.contains(&e.path) {
                            freed += e.size;
                            false
                        } else {
                            true
                        }
                    });
                    let _ = index.save();
                    let _ = evt_tx.send(Event::Deleted { paths, freed });
                }
                Err(e) => {
                    let _ = evt_tx.send(Event::Error(format!("Delete failed: {e}")));
                }
            },
            Ok(Command::FsEvents(paths)) => {
                pending.extend(paths);
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }

        // Apply coalesced filesystem changes on a throttled cadence.
        if !pending.is_empty() && last_flush.elapsed() >= FS_FLUSH_INTERVAL {
            let batch: Vec<PathBuf> = pending.drain().collect();
            if apply_fs_events(&mut index, batch) {
                let _ = evt_tx.send(Event::IndexUpdated {
                    total: index.entries.len(),
                });
                if last_save.elapsed() >= SAVE_INTERVAL {
                    let _ = index.save();
                    last_save = Instant::now();
                }
            }
            last_flush = Instant::now();
        }
    }
}

fn run_scan(root: &str, cancel: &Arc<AtomicBool>, evt_tx: &Sender<Event>, index: &mut Index) {
    let _ = evt_tx.send(Event::ScanStarted);
    let entries = scanner::scan(root, cancel, |count| {
        let _ = evt_tx.send(Event::ScanProgress { count });
    });

    // Aborted scans leave the previous index untouched.
    if cancel.load(Ordering::Relaxed) {
        return;
    }

    index.root = root.to_string();
    index.entries = entries;
    index.built_at = Some(now_secs());
    let _ = index.save();
    let _ = evt_tx.send(Event::ScanDone {
        total: index.entries.len(),
        built_at: index.built_at.unwrap_or(0),
        from_cache: false,
    });
}

/// Apply a batch of changed paths to the index: update existing entries,
/// drop deleted ones, and add newly created ones. Returns whether anything
/// actually changed.
fn apply_fs_events(index: &mut Index, paths: Vec<PathBuf>) -> bool {
    let changed: HashSet<PathBuf> = paths.into_iter().collect();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut dirty = false;

    index.entries.retain_mut(|e| {
        if !changed.contains(&e.path) {
            return true;
        }
        seen.insert(e.path.clone());
        match std::fs::symlink_metadata(&e.path) {
            Ok(meta) => {
                let is_dir = meta.is_dir();
                e.is_dir = is_dir;
                e.size = if is_dir { 0 } else { meta.len() };
                e.modified = meta.modified().ok().and_then(system_time_to_secs);
                dirty = true;
                true
            }
            Err(_) => {
                dirty = true; // path was deleted
                false
            }
        }
    });

    for path in &changed {
        if seen.contains(path) {
            continue;
        }
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            let is_dir = meta.is_dir();
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            index.entries.push(FileEntry {
                path: path.clone(),
                name_lower: name.to_lowercase(),
                name,
                size: if is_dir { 0 } else { meta.len() },
                modified: meta.modified().ok().and_then(system_time_to_secs),
                is_dir,
            });
            dirty = true;
        }
    }

    dirty
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn fs_events_add_update_and_remove() {
        let dir = std::env::temp_dir().join(format!("sm_engine_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("x.bin");
        fs::write(&file, b"abc").unwrap(); // 3 bytes

        let mut index = Index::default();

        // Newly created file is added.
        assert!(apply_fs_events(&mut index, vec![file.clone()]));
        let e = index.entries.iter().find(|e| e.path == file).expect("added");
        assert_eq!(e.size, 3);

        // Grown file updates its size in place (no duplicate entry).
        fs::write(&file, b"abcdefgh").unwrap(); // 8 bytes
        assert!(apply_fs_events(&mut index, vec![file.clone()]));
        assert_eq!(index.entries.iter().filter(|e| e.path == file).count(), 1);
        assert_eq!(index.entries.iter().find(|e| e.path == file).unwrap().size, 8);

        // Deleted file is removed.
        fs::remove_file(&file).unwrap();
        assert!(apply_fs_events(&mut index, vec![file.clone()]));
        assert!(!index.entries.iter().any(|e| e.path == file));

        let _ = fs::remove_dir_all(&dir);
    }
}
