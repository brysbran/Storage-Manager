//! Parallel filesystem walk that builds the index.

use crate::index::{is_reparse_point, FileEntry};
use jwalk::WalkDirGeneric;
use std::fs::{self, Metadata};
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

pub struct ScanResult {
    pub entries: Vec<FileEntry>,
    pub skipped: usize,
}

/// Walk a directory without crossing links or descending into the app's cache.
pub fn scan(
    root: &Path,
    excluded: Option<&Path>,
    cancel: &AtomicBool,
    mut progress: impl FnMut(usize),
) -> io::Result<ScanResult> {
    let root_meta = fs::symlink_metadata(root)?;
    if !root_meta.is_dir() || is_reparse_point(&root_meta) {
        return Err(io::Error::other("Scan root is not a regular directory"));
    }
    // Detect an inaccessible root before replacing a usable cached index.
    fs::read_dir(root)?;
    let excluded = excluded.map(Path::to_owned);
    let walker = WalkDirGeneric::<((), Option<io::Result<Metadata>>)>::new(root)
        .skip_hidden(false)
        .follow_links(false)
        .process_read_dir(move |_, _, _, children| {
            children.retain_mut(|child| {
                let Ok(child) = child else { return true };
                let path = child.path();
                if excluded.as_ref().is_some_and(|dir| path == *dir) {
                    return false;
                }
                if child.read_children_path.is_some() {
                    let metadata = fs::symlink_metadata(&path);
                    if !matches!(&metadata, Ok(meta) if !is_reparse_point(meta)) {
                        child.read_children_path = None;
                    }
                    child.client_state = Some(metadata);
                }
                true
            });
        });
    let mut result = ScanResult {
        entries: Vec::new(),
        skipped: 0,
    };
    for item in walker {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let Ok(item) = item else {
            result.skipped += 1;
            continue;
        };
        if item.read_children_error.is_some() {
            result.skipped += 1;
        }
        let path = item.path();
        let meta = item
            .client_state
            .unwrap_or_else(|| fs::symlink_metadata(&path));
        let Ok(meta) = meta else {
            result.skipped += 1;
            continue;
        };
        if !is_reparse_point(&meta) {
            result.entries.push(FileEntry::from_metadata(path, &meta));
            if result.entries.len() % 5000 == 0 {
                progress(result.entries.len());
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_collects_files_with_sizes() {
        let dir = crate::tests::TempDir::new();
        fs::create_dir_all(dir.0.join("sub")).unwrap();
        fs::write(dir.0.join("a.txt"), b"hello").unwrap();
        fs::write(dir.0.join("sub").join("b.txt"), b"world!!").unwrap();
        let results = scan(&dir.0, None, &AtomicBool::new(false), |_| {}).unwrap();
        let a = results.entries.iter().find(|e| e.name == "a.txt").unwrap();
        assert_eq!(a.size, 5);
        assert!(!a.is_dir);
        assert!(results
            .entries
            .iter()
            .any(|e| e.name == "b.txt" && e.size == 7));
        assert!(results.entries.iter().any(|e| e.name == "sub" && e.is_dir));
    }

    #[test]
    fn scan_aborts_when_cancelled() {
        let dir = crate::tests::TempDir::new();
        let results = scan(&dir.0, None, &AtomicBool::new(true), |_| {}).unwrap();
        assert!(results.entries.is_empty());
    }

    #[test]
    fn scan_excludes_its_cache_tree() {
        let dir = crate::tests::TempDir::new();
        let cache = dir.0.join("cache");
        fs::create_dir(&cache).unwrap();
        fs::write(cache.join("index.bin"), b"cache").unwrap();
        let results = scan(&dir.0, Some(&cache), &AtomicBool::new(false), |_| {}).unwrap();
        assert_eq!(results.entries.len(), 1);
        assert_eq!(results.entries[0].path, dir.0);
    }
}
