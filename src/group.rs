//! Group files by a shared path prefix so similar items can be selected and
//! deleted in bulk.

use crate::index::FileEntry;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub struct Group {
    /// The shared path prefix, e.g. `C:\Users\bcbra\AppData`.
    pub key: PathBuf,
    pub total_size: u64,
    pub files: Vec<FileEntry>,
}

/// Group `entries` by the prefix made of the drive plus the first `depth`
/// folder components of each file's *parent* directory. Returns groups sorted
/// by total size descending (largest space hogs first).
pub fn group_by_prefix(entries: &[FileEntry], depth: usize) -> Vec<Group> {
    let mut map: HashMap<PathBuf, Vec<FileEntry>> = HashMap::new();
    for entry in entries {
        let parent = entry.path.parent().unwrap_or(&entry.path);
        map.entry(prefix(parent, depth)).or_default().push(entry.clone());
    }

    let mut groups: Vec<Group> = map
        .into_iter()
        .map(|(key, files)| Group {
            total_size: files.iter().map(|f| f.size).sum(),
            key,
            files,
        })
        .collect();

    groups.sort_unstable_by(|a, b| {
        b.total_size
            .cmp(&a.total_size)
            .then_with(|| a.key.cmp(&b.key))
    });
    groups
}

/// The prefix of `path`: the drive/root plus its first `depth` folder names.
fn prefix(path: &Path, depth: usize) -> PathBuf {
    let text = path.to_string_lossy();
    let mut segments = text.split('\\');
    let mut out = String::new();

    if let Some(drive) = segments.next() {
        out.push_str(drive); // e.g. "C:"
    }
    for segment in segments.filter(|s| !s.is_empty()).take(depth) {
        out.push('\\');
        out.push_str(segment);
    }

    PathBuf::from(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fe(path: &str, size: u64) -> FileEntry {
        let name = path.rsplit('\\').next().unwrap_or(path).to_owned();
        FileEntry {
            path: PathBuf::from(path),
            name_lower: name.to_lowercase(),
            name,
            size,
            modified: None,
            is_dir: false,
        }
    }

    #[test]
    fn groups_share_prefix_and_sum_sizes() {
        let entries = vec![
            fe(r"C:\Users\bob\AppData\App1\a.dll", 100),
            fe(r"C:\Users\bob\AppData\App1\b.dll", 50),
            fe(r"C:\Users\bob\Downloads\big.iso", 1000),
        ];
        // depth 3 -> C:\Users\bob\AppData  and  C:\Users\bob\Downloads
        let groups = group_by_prefix(&entries, 3);
        assert_eq!(groups.len(), 2);
        // Largest group first.
        assert_eq!(groups[0].key, PathBuf::from(r"C:\Users\bob\Downloads"));
        assert_eq!(groups[0].total_size, 1000);
        assert_eq!(groups[1].key, PathBuf::from(r"C:\Users\bob\AppData"));
        assert_eq!(groups[1].total_size, 150);
        assert_eq!(groups[1].files.len(), 2);
    }

    #[test]
    fn shallower_depth_merges_more() {
        let entries = vec![
            fe(r"C:\Games\A\x.pak", 10),
            fe(r"C:\Games\B\y.pak", 20),
        ];
        // depth 1 -> both collapse under C:\Games
        let groups = group_by_prefix(&entries, 1);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].key, PathBuf::from(r"C:\Games"));
        assert_eq!(groups[0].total_size, 30);
    }
}
