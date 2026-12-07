//! Parallel filesystem walk that builds the index.

use crate::index::{system_time_to_secs, FileEntry};
use jwalk::WalkDir;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Walk `root` and collect every file/dir into `FileEntry`s.
///
/// `progress` is called periodically with the running count. The walk aborts
/// early (returning whatever was collected) if `cancel` is set.
pub fn scan(
    root: &str,
    cancel: &Arc<AtomicBool>,
    mut progress: impl FnMut(usize),
) -> Vec<FileEntry> {
    let mut entries = Vec::new();
    let mut count = 0usize;

    for entry in WalkDir::new(root).skip_hidden(false).follow_links(false) {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let Ok(entry) = entry else { continue };
        let Ok(meta) = entry.metadata() else { continue };

        let is_dir = meta.is_dir();
        let name = entry.file_name().to_string_lossy().into_owned();
        entries.push(FileEntry {
            path: entry.path(),
            name_lower: name.to_lowercase(),
            name,
            size: if is_dir { 0 } else { meta.len() },
            modified: meta.modified().ok().and_then(system_time_to_secs),
            is_dir,
        });

        count += 1;
        if count % 5000 == 0 {
            progress(count);
        }
    }

    progress(count);
    entries
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn scan_collects_files_with_sizes() {
        let dir = std::env::temp_dir().join(format!("sm_scan_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("sub")).unwrap();
        fs::write(dir.join("a.txt"), b"hello").unwrap(); // 5 bytes
        fs::write(dir.join("sub").join("b.txt"), b"world!!").unwrap(); // 7 bytes

        let cancel = Arc::new(AtomicBool::new(false));
        let entries = scan(dir.to_str().unwrap(), &cancel, |_| {});

        let a = entries.iter().find(|e| e.name == "a.txt").expect("a.txt");
        assert_eq!(a.size, 5);
        assert!(!a.is_dir);
        assert!(entries.iter().any(|e| e.name == "b.txt" && e.size == 7));
        assert!(entries.iter().any(|e| e.name == "sub" && e.is_dir));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn scan_aborts_when_cancelled() {
        let dir = std::env::temp_dir().join(format!("sm_cancel_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cancel = Arc::new(AtomicBool::new(true)); // already cancelled
        let entries = scan(dir.to_str().unwrap(), &cancel, |_| {});
        assert!(entries.is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
