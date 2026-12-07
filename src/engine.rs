//! The background engine owns the active index and serves UI requests.

use crate::index::{cache_dir, is_reparse_point, now_secs, FileEntry, Index};
use crate::ops::{self, DeleteItem, DeleteOutcome};
use crate::scanner::{self, ScanResult};
use crate::search::{self, FolderFilters, FolderListing};
use crate::watcher;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

const FS_FLUSH_INTERVAL: Duration = Duration::from_millis(400);
const SAVE_INTERVAL: Duration = Duration::from_secs(15);
const MAX_PENDING_PATHS: usize = 25_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Drive {
    pub root: String,
    pub generation: u64,
}

pub enum Query {
    Search(String),
    Largest,
    Folders {
        path: PathBuf,
        filters: FolderFilters,
    },
}

pub enum Rows {
    Files(Vec<FileEntry>),
    Folders(FolderListing),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum PathChange {
    Changed,
    Added,
    Removed,
}

pub enum Command {
    SetDrive(Drive),
    Rescan(Drive),
    CancelScan(Drive),
    Query(Drive, u64, Query, usize),
    PreviewDelete(Drive, Vec<FileEntry>),
    Delete(Drive, Vec<DeleteItem>),
    FsEvents(Drive, Vec<(PathBuf, PathChange)>),
    WatchGap(Drive),
    ScanProgress(Drive, u64, usize),
    ScanFinished(Drive, u64, io::Result<ScanResult>),
    Shutdown,
}

impl Command {
    fn drive(&self) -> Option<&Drive> {
        match self {
            Self::SetDrive(drive)
            | Self::Rescan(drive)
            | Self::CancelScan(drive)
            | Self::Query(drive, ..)
            | Self::PreviewDelete(drive, ..)
            | Self::Delete(drive, ..)
            | Self::FsEvents(drive, ..)
            | Self::WatchGap(drive)
            | Self::ScanProgress(drive, ..)
            | Self::ScanFinished(drive, ..) => Some(drive),
            Self::Shutdown => None,
        }
    }
}

pub struct Event {
    pub drive: Drive,
    pub kind: EventKind,
}

pub enum EventKind {
    ScanStarted,
    ScanProgress(usize),
    ScanStopped(Option<String>),
    IndexChanged {
        total: usize,
        cached: bool,
        verified: bool,
        skipped: usize,
        scan_finished: bool,
    },
    Results {
        request: u64,
        rows: Rows,
    },
    DeletePreview(Vec<DeleteItem>),
    Deleted(Vec<DeleteOutcome>),
    Notice(String),
}

pub struct EngineHandle {
    pub tx: Sender<Command>,
    pub rx: Receiver<Event>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl Drop for EngineHandle {
    fn drop(&mut self) {
        let _ = self.tx.send(Command::Shutdown);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub fn spawn(repaint: impl Fn() + Send + 'static) -> EngineHandle {
    spawn_with_cache(repaint, cache_dir())
}

fn spawn_with_cache(repaint: impl Fn() + Send + 'static, cache: Option<PathBuf>) -> EngineHandle {
    let (tx, commands) = channel();
    let (events, rx) = channel();
    let worker_tx = tx.clone();
    let worker = std::thread::spawn(move || {
        run_engine(commands, worker_tx, cache, |event| {
            if events.send(event).is_ok() {
                repaint();
            }
        });
    });
    EngineHandle {
        tx,
        rx,
        worker: Some(worker),
    }
}

struct ScanJob {
    id: u64,
    cancel: Arc<AtomicBool>,
}

struct ActiveDrive {
    drive: Drive,
    index: Index,
    verified: bool,
    skipped: usize,
    scan: Option<ScanJob>,
    next_scan: u64,
    _watcher: Option<notify::RecommendedWatcher>,
    pending: HashMap<PathBuf, PathChange>,
    refresh_required: bool,
    last_flush: Instant,
    last_save: Instant,
    cache_dirty: bool,
}

impl ActiveDrive {
    fn new(
        drive: Drive,
        index: Option<Index>,
        watcher: Option<notify::RecommendedWatcher>,
    ) -> Self {
        Self {
            index: index.unwrap_or_else(|| Index {
                root: drive.root.clone(),
                ..Index::default()
            }),
            drive,
            verified: false,
            skipped: 0,
            scan: None,
            next_scan: 0,
            _watcher: watcher,
            pending: HashMap::new(),
            refresh_required: false,
            last_flush: Instant::now(),
            last_save: Instant::now(),
            cache_dirty: false,
        }
    }

    fn publish(&self, emit: &impl Fn(Event), scan_finished: bool) {
        self.emit(
            emit,
            EventKind::IndexChanged {
                total: self.index.entries.len(),
                cached: !self.verified && self.index.built_at.is_some(),
                verified: self.verified,
                skipped: self.skipped,
                scan_finished,
            },
        );
    }

    fn emit(&self, emit: &impl Fn(Event), kind: EventKind) {
        emit(Event {
            drive: self.drive.clone(),
            kind,
        });
    }

    fn start_scan(&mut self, tx: &Sender<Command>, cache: Option<&Path>, emit: &impl Fn(Event)) {
        self.cancel_scan();
        self.next_scan += 1;
        let id = self.next_scan;
        let cancel = Arc::new(AtomicBool::new(false));
        self.scan = Some(ScanJob {
            id,
            cancel: cancel.clone(),
        });
        let drive = self.drive.clone();
        let cache = cache.map(Path::to_owned);
        let worker_tx = tx.clone();
        self.emit(emit, EventKind::ScanStarted);
        std::thread::spawn(move || {
            let result =
                scanner::scan(Path::new(&drive.root), cache.as_deref(), &cancel, |count| {
                    let _ = worker_tx.send(Command::ScanProgress(drive.clone(), id, count));
                });
            let _ = worker_tx.send(Command::ScanFinished(drive, id, result));
        });
    }

    fn cancel_scan(&mut self) -> bool {
        if let Some(job) = self.scan.take() {
            job.cancel.store(true, Ordering::Relaxed);
            return true;
        }
        false
    }

    fn queue(&mut self, changes: Vec<(PathBuf, PathChange)>, cache: Option<&Path>) {
        let root = Path::new(&self.drive.root);
        for (path, change) in changes {
            if !path.starts_with(root)
                || path == root
                || cache.is_some_and(|cache| path.starts_with(cache))
            {
                continue;
            }
            self.pending
                .entry(path)
                .and_modify(|prior| {
                    if change != PathChange::Changed {
                        *prior = change;
                    }
                })
                .or_insert(change);
        }
        if self.pending.len() > MAX_PENDING_PATHS {
            self.pending.clear();
            self.refresh_required = true;
        }
    }

    fn reconcile(&mut self, cache: Option<&Path>) -> bool {
        let changes = std::mem::take(&mut self.pending);
        self.last_flush = Instant::now();
        let dirty = apply_fs_events(&mut self.index, changes, cache);
        self.cache_dirty |= dirty && self.verified;
        dirty
    }

    fn save(&mut self, cache: Option<&Path>) {
        if self.cache_dirty {
            if let Some(cache) = cache {
                // The in-memory index remains usable when the cache cannot be written.
                let _ = self.index.save(cache);
            }
            self.cache_dirty = false;
            self.last_save = Instant::now();
        }
    }
}

fn run_engine(
    commands: Receiver<Command>,
    tx: Sender<Command>,
    cache: Option<PathBuf>,
    emit: impl Fn(Event),
) {
    let cache = cache.as_deref();
    let mut active: Option<ActiveDrive> = None;
    loop {
        let command = match commands.recv_timeout(FS_FLUSH_INTERVAL) {
            Ok(command) => Some(command),
            Err(RecvTimeoutError::Timeout) => None,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        match command {
            Some(Command::Shutdown) => break,
            Some(Command::SetDrive(drive)) => {
                if let Some(previous) = active.as_mut() {
                    previous.cancel_scan();
                    previous.save(cache);
                }
                let watcher = watcher::watch(drive.clone(), tx.clone());
                let watch_error = watcher.as_ref().err().map(ToString::to_string);
                let index = cache.and_then(|cache| Index::load(cache, &drive.root));
                let mut current = ActiveDrive::new(drive, index, watcher.ok());
                if current.index.built_at.is_some() {
                    current.publish(&emit, false);
                }
                if let Some(error) = watch_error {
                    current.emit(
                        &emit,
                        EventKind::Notice(format!("Live updates unavailable: {error}")),
                    );
                }
                current.start_scan(&tx, cache, &emit);
                active = Some(current);
            }
            Some(command) => {
                if let Some(current) = active
                    .as_mut()
                    .filter(|drive| command.drive() == Some(&drive.drive))
                {
                    handle_command(current, command, &tx, cache, &emit);
                }
            }
            None => {}
        }
        if let Some(current) = active.as_mut() {
            if current.scan.is_none() && current.last_flush.elapsed() >= FS_FLUSH_INTERVAL {
                if current.refresh_required {
                    current.refresh_required = false;
                    current.start_scan(&tx, cache, &emit);
                } else if !current.pending.is_empty() && current.reconcile(cache) {
                    current.publish(&emit, false);
                }
            }
            if current.last_save.elapsed() >= SAVE_INTERVAL {
                current.save(cache);
            }
        }
    }
    if let Some(current) = active.as_mut() {
        current.cancel_scan();
        current.save(cache);
    }
}

fn handle_command(
    current: &mut ActiveDrive,
    command: Command,
    tx: &Sender<Command>,
    cache: Option<&Path>,
    emit: &impl Fn(Event),
) {
    match command {
        Command::Rescan(_) => {
            current.refresh_required = false;
            current.start_scan(tx, cache, emit);
        }
        Command::CancelScan(_) => {
            current.refresh_required = false;
            if current.cancel_scan() {
                current.emit(emit, EventKind::ScanStopped(None));
            }
        }
        Command::Query(_, request, query, limit) => {
            let entries = &current.index.entries;
            let rows = match query {
                Query::Search(query) => Rows::Files(search::search(entries, &query, limit)),
                Query::Largest => Rows::Files(search::largest(entries, limit)),
                Query::Folders { path, filters } => {
                    Rows::Folders(search::folders(entries, &path, &filters, now_secs(), limit))
                }
            };
            current.emit(emit, EventKind::Results { request, rows });
        }
        Command::PreviewDelete(_, items) => {
            let plan = if current.verified {
                ops::preview_delete(
                    Path::new(&current.drive.root),
                    items,
                    &current.index.entries,
                )
            } else {
                Vec::new()
            };
            current.emit(emit, EventKind::DeletePreview(plan));
        }
        Command::Delete(_, plan) => {
            let outcomes = ops::delete_to_trash(Path::new(&current.drive.root), plan);
            let changes: Vec<_> = outcomes
                .iter()
                .filter(|outcome| outcome.result.is_ok())
                .map(|outcome| (outcome.path.clone(), PathChange::Removed))
                .collect();
            if !changes.is_empty() {
                current.queue(changes, cache);
                // Replay notifications after the in-progress scan replaces the snapshot.
                let replay = current.scan.is_some().then(|| current.pending.clone());
                if current.reconcile(cache) {
                    current.publish(emit, false);
                }
                if let Some(pending) = replay {
                    current.pending = pending;
                }
            }
            current.emit(emit, EventKind::Deleted(outcomes));
        }
        Command::FsEvents(_, changes) => current.queue(changes, cache),
        Command::WatchGap(_) => current.refresh_required = true,
        Command::ScanProgress(_, id, count) => {
            if current.scan.as_ref().is_some_and(|job| job.id == id) {
                current.emit(emit, EventKind::ScanProgress(count));
            }
        }
        Command::ScanFinished(_, id, result) => {
            if !current.scan.as_ref().is_some_and(|job| job.id == id) {
                return;
            }
            current.scan = None;
            match result {
                Ok(ScanResult { entries, skipped }) => {
                    current.index.entries = entries;
                    current.index.built_at = Some(now_secs());
                    current.verified = true;
                    current.skipped = skipped;
                    current.reconcile(cache);
                    current.cache_dirty = true;
                    current.publish(emit, true);
                }
                Err(error) => {
                    current.emit(
                        emit,
                        EventKind::ScanStopped(Some(format!("Scan failed: {error}"))),
                    );
                }
            }
        }
        Command::SetDrive(_) | Command::Shutdown => unreachable!(),
    }
}

fn apply_fs_events(
    index: &mut Index,
    changed: HashMap<PathBuf, PathChange>,
    cache: Option<&Path>,
) -> bool {
    if changed.is_empty() {
        return false;
    }
    let known: HashMap<_, _> = index
        .entries
        .iter()
        .filter(|entry| changed.contains_key(&entry.path))
        .map(|entry| (entry.path.as_path(), entry))
        .collect();
    let mut ordered: Vec<_> = changed.into_iter().collect();
    ordered.sort_unstable_by_key(|(path, _)| path.components().count());
    let mut replace_paths = HashSet::new();
    let mut replace_trees = HashSet::new();
    let mut additions = Vec::new();

    for (path, change) in ordered {
        if path
            .ancestors()
            .skip(1)
            .any(|parent| replace_trees.contains(parent))
        {
            continue;
        }
        let prior = known.get(path.as_path());
        let metadata = if change == PathChange::Removed {
            Err(io::ErrorKind::NotFound.into())
        } else {
            fs::symlink_metadata(&path)
        };
        match metadata {
            Ok(meta)
                if !is_reparse_point(&meta)
                    && meta.is_dir()
                    && (change == PathChange::Added
                        || !prior.is_some_and(|entry| entry.is_dir)) =>
            {
                if let Ok(scan) = scanner::scan(&path, cache, &AtomicBool::new(false), |_| {}) {
                    additions.extend(scan.entries);
                    replace_trees.insert(path);
                }
            }
            Ok(meta) if !is_reparse_point(&meta) => {
                let entry = FileEntry::from_metadata(path.clone(), &meta);
                if prior.is_some_and(|previous| previous.has_same_metadata(&entry)) {
                    continue;
                }
                if prior.is_some_and(|previous| previous.is_dir) && !entry.is_dir {
                    replace_trees.insert(path);
                } else {
                    replace_paths.insert(path);
                }
                additions.push(entry);
            }
            _ if metadata
                .as_ref()
                .map_or_else(|error| error.kind() == io::ErrorKind::NotFound, |_| true) =>
            {
                if prior.is_some_and(|entry| !entry.is_dir) {
                    replace_paths.insert(path);
                } else {
                    replace_trees.insert(path);
                }
            }
            _ => {}
        }
    }

    let original_count = index.entries.len();
    index.entries.retain(|entry| {
        !replace_paths.contains(&entry.path)
            && (replace_trees.is_empty()
                || !entry
                    .path
                    .ancestors()
                    .any(|path| replace_trees.contains(path)))
    });
    let changed = !additions.is_empty() || original_count != index.entries.len();
    index.entries.extend(additions);
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::TempDir;

    #[test]
    fn folder_rename_and_removal_reconcile_all_descendants() {
        let root = TempDir::new();
        let old = root.0.join("old");
        let new = root.0.join("new");
        fs::create_dir_all(old.join("deep")).unwrap();
        fs::write(old.join("deep").join("a.txt"), b"hello").unwrap();
        let mut index = Index {
            root: root.0.to_string_lossy().into_owned(),
            entries: scanner::scan(&root.0, None, &AtomicBool::new(false), |_| {})
                .unwrap()
                .entries,
            built_at: Some(0),
        };
        fs::rename(&old, &new).unwrap();
        assert!(apply_fs_events(
            &mut index,
            HashMap::from([
                (old.clone(), PathChange::Removed),
                (new.clone(), PathChange::Added)
            ]),
            None
        ));
        assert!(!index
            .entries
            .iter()
            .any(|entry| entry.path.starts_with(&old)));
        assert!(index
            .entries
            .iter()
            .any(|entry| entry.path == new.join("deep").join("a.txt")));
        fs::remove_dir_all(&new).unwrap();
        assert!(apply_fs_events(
            &mut index,
            HashMap::from([(new.clone(), PathChange::Removed)]),
            None
        ));
        assert!(!index
            .entries
            .iter()
            .any(|entry| entry.path.starts_with(&new)));
    }

    #[test]
    fn fs_events_add_update_and_remove_files() {
        let root = TempDir::new();
        let path = root.0.join("file.txt");
        let mut index = Index::default();
        for value in [b"a".as_slice(), b"abcd".as_slice()] {
            fs::write(&path, value).unwrap();
            assert!(apply_fs_events(
                &mut index,
                HashMap::from([(path.clone(), PathChange::Changed)]),
                None
            ));
            assert_eq!(index.entries.len(), 1);
            assert_eq!(index.entries[0].size, value.len() as u64);
        }
        fs::remove_file(&path).unwrap();
        assert!(apply_fs_events(
            &mut index,
            HashMap::from([(path.clone(), PathChange::Removed)]),
            None
        ));
        assert!(index.entries.is_empty());
    }

    #[test]
    fn rapid_drive_switch_rejects_work_for_prior_visit_to_same_drive() {
        let first = TempDir::new();
        let second = TempDir::new();
        let cache = TempDir::new();
        fs::write(first.0.join("first.txt"), b"first").unwrap();
        fs::write(second.0.join("second.txt"), b"second").unwrap();
        let first_drive = Drive {
            root: first.0.to_string_lossy().into_owned(),
            generation: 1,
        };
        let second_drive = Drive {
            root: second.0.to_string_lossy().into_owned(),
            generation: 2,
        };
        let active = Drive {
            generation: 3,
            ..first_drive.clone()
        };
        let engine = spawn_with_cache(|| {}, Some(cache.0.clone()));
        for drive in [first_drive.clone(), second_drive, active.clone()] {
            engine.tx.send(Command::SetDrive(drive)).unwrap();
        }
        engine
            .tx
            .send(Command::Query(first_drive, 11, Query::Largest, 10))
            .unwrap();
        loop {
            let event = engine.rx.recv_timeout(Duration::from_secs(5)).unwrap();
            assert!(!matches!(
                event.kind,
                EventKind::Results { request: 11, .. }
            ));
            if event.drive == active
                && matches!(event.kind, EventKind::IndexChanged { verified: true, .. })
            {
                break;
            }
        }
        engine
            .tx
            .send(Command::Query(active.clone(), 12, Query::Largest, 10))
            .unwrap();
        loop {
            let event = engine.rx.recv_timeout(Duration::from_secs(5)).unwrap();
            if let EventKind::Results {
                request,
                rows: Rows::Files(entries),
            } = event.kind
            {
                assert_eq!(request, 12);
                assert_eq!(event.drive, active);
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].name, "first.txt");
                break;
            }
        }
    }

    #[test]
    fn cached_results_are_refreshed_and_live_changes_are_indexed() {
        let root = TempDir::new();
        let cache = TempDir::new();
        let old = root.0.join("old.txt");
        fs::write(&old, b"cached").unwrap();
        let drive = Drive {
            root: root.0.to_string_lossy().into_owned(),
            generation: 1,
        };
        Index {
            root: drive.root.clone(),
            entries: vec![FileEntry::from_metadata(
                old.clone(),
                &fs::metadata(&old).unwrap(),
            )],
            built_at: Some(1),
        }
        .save(&cache.0)
        .unwrap();
        fs::remove_file(old).unwrap();
        let fresh = root.0.join("fresh.txt");
        fs::write(&fresh, b"fresh").unwrap();

        let engine = spawn_with_cache(|| {}, Some(cache.0.clone()));
        engine.tx.send(Command::SetDrive(drive.clone())).unwrap();
        assert!(matches!(
            engine.rx.recv_timeout(Duration::from_secs(5)).unwrap().kind,
            EventKind::IndexChanged { cached: true, .. }
        ));
        loop {
            let event = engine.rx.recv_timeout(Duration::from_secs(5)).unwrap();
            if matches!(event.kind, EventKind::IndexChanged { verified: true, .. }) {
                break;
            }
        }
        let live = root.0.join("live.txt");
        fs::write(&live, b"new").unwrap();
        loop {
            let event = engine.rx.recv_timeout(Duration::from_secs(5)).unwrap();
            if matches!(event.kind, EventKind::IndexChanged { total: 3, .. }) {
                break;
            }
        }
        engine
            .tx
            .send(Command::Query(drive, 1, Query::Largest, 10))
            .unwrap();
        loop {
            let event = engine.rx.recv_timeout(Duration::from_secs(5)).unwrap();
            if let EventKind::Results {
                rows: Rows::Files(entries),
                ..
            } = event.kind
            {
                assert_eq!(
                    entries
                        .into_iter()
                        .map(|entry| entry.path)
                        .collect::<Vec<_>>(),
                    [fresh, live]
                );
                break;
            }
        }
    }
}
