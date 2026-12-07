//! Search and "largest files" queries over the in-memory index.

use crate::index::FileEntry;
use rayon::prelude::*;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Case-insensitive substring search over file names. Results are ranked with
/// prefix matches first, then by descending size, and truncated to `limit`.
pub fn search(entries: &[FileEntry], query: &str, limit: usize) -> Vec<FileEntry> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Vec::new();
    }

    let mut matches: Vec<&FileEntry> = entries
        .par_iter()
        .filter(|e| e.path.parent().is_some() && e.name_lower.contains(&q))
        .collect();

    best_first(&mut matches, limit, |a, b| {
        let a_prefix = a.name_lower.starts_with(&q);
        let b_prefix = b.name_lower.starts_with(&q);
        b_prefix.cmp(&a_prefix).then_with(|| by_size(a, b))
    });

    matches.into_iter().take(limit).cloned().collect()
}

/// The `limit` largest files (directories excluded), descending by size.
pub fn largest(entries: &[FileEntry], limit: usize) -> Vec<FileEntry> {
    let mut files: Vec<&FileEntry> = entries.par_iter().filter(|e| !e.is_dir).collect();
    best_first(&mut files, limit, by_size);
    files.into_iter().take(limit).cloned().collect()
}

fn by_size(a: &FileEntry, b: &FileEntry) -> Ordering {
    b.size.cmp(&a.size).then_with(|| a.path.cmp(&b.path))
}

fn best_first(
    files: &mut Vec<&FileEntry>,
    limit: usize,
    order: impl Fn(&FileEntry, &FileEntry) -> Ordering,
) {
    if files.len() > limit {
        files.select_nth_unstable_by(limit, |a, b| order(a, b));
        files.truncate(limit);
    }
    files.sort_unstable_by(|a, b| order(a, b));
}

#[derive(Clone, Default)]
pub struct FolderFilters {
    pub extensions: String,
    pub min_mib: u64,
    pub modified_within_days: u64,
}

pub struct FolderRow {
    pub path: PathBuf,
    pub bytes: u64,
    pub file_count: usize,
}

pub struct FolderListing {
    pub folders: Vec<FolderRow>,
    pub files: Vec<FileEntry>,
    pub direct_file_count: usize,
    pub file_count: usize,
    pub bytes: u64,
}

/// Rank immediate subfolders by the sum of matching files anywhere beneath them.
pub fn folders(
    entries: &[FileEntry],
    folder: &Path,
    filters: &FolderFilters,
    now: u64,
    limit: usize,
) -> FolderListing {
    let extensions: Vec<_> = filters
        .extensions
        .split(',')
        .map(|s| s.trim().trim_start_matches('.'))
        .filter(|s| !s.is_empty())
        .collect();
    let min_size = filters.min_mib.saturating_mul(1024 * 1024);
    let modified_after = now.saturating_sub(filters.modified_within_days.saturating_mul(86_400));
    let filtered = !extensions.is_empty() || min_size > 0 || filters.modified_within_days > 0;
    let mut folders = HashMap::<&OsStr, (u64, usize)>::new();
    let mut direct_files = Vec::new();
    let mut file_count = 0;
    let mut bytes = 0u64;

    for entry in entries {
        let Ok(relative) = entry.path.strip_prefix(folder) else {
            continue;
        };
        let mut parts = relative.components();
        let Some(top) = parts.next() else { continue };
        let direct = parts.next().is_none();
        if entry.is_dir {
            if direct && !filtered {
                folders.entry(top.as_os_str()).or_default();
            }
            continue;
        }
        if entry.size < min_size
            || (!extensions.is_empty()
                && !entry
                    .path
                    .extension()
                    .and_then(|ext| ext.to_str())
                    .is_some_and(|ext| {
                        extensions
                            .iter()
                            .any(|filter| ext.eq_ignore_ascii_case(filter))
                    }))
            || (filters.modified_within_days > 0
                && !entry.modified.is_some_and(|date| date >= modified_after))
        {
            continue;
        }
        file_count += 1;
        bytes = bytes.saturating_add(entry.size);
        if direct {
            direct_files.push(entry);
        } else {
            let (size, count) = folders.entry(top.as_os_str()).or_default();
            *size = size.saturating_add(entry.size);
            *count += 1;
        }
    }

    let direct_file_count = direct_files.len();
    best_first(&mut direct_files, limit, by_size);
    let mut folders: Vec<_> = folders
        .into_iter()
        .map(|(name, (bytes, file_count))| FolderRow {
            path: folder.join(name),
            bytes,
            file_count,
        })
        .collect();
    folders.sort_unstable_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.path.cmp(&b.path)));
    FolderListing {
        folders,
        files: direct_files.into_iter().cloned().collect(),
        direct_file_count,
        file_count,
        bytes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn fe(name: &str, size: u64, is_dir: bool) -> FileEntry {
        FileEntry {
            path: PathBuf::from(format!("C:/{name}")),
            name: name.to_owned(),
            name_lower: name.to_lowercase(),
            size,
            modified: None,
            is_dir,
        }
    }

    #[test]
    fn search_is_case_insensitive_and_ranks_prefix_first() {
        let entries = vec![
            fe("my_report.txt", 10, false),
            fe("REPORT_final.txt", 5, false),
            fe("notes.txt", 100, false),
        ];
        let results = search(&entries, "report", 10);
        let names: Vec<&str> = results.iter().map(|e| e.name.as_str()).collect();
        // Both "report" matches returned, prefix match ranked first.
        assert_eq!(names, vec!["REPORT_final.txt", "my_report.txt"]);
    }

    #[test]
    fn empty_query_returns_nothing() {
        let entries = vec![fe("a.txt", 1, false)];
        assert!(search(&entries, "   ", 10).is_empty());
    }

    #[test]
    fn largest_excludes_dirs_and_sorts_descending() {
        let entries = vec![
            fe("small", 10, false),
            fe("folder", 9_999, true),
            fe("big", 5000, false),
            fe("mid", 500, false),
        ];
        let results = largest(&entries, 10);
        let names: Vec<&str> = results.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, vec!["big", "mid", "small"]);
    }

    #[test]
    fn largest_respects_limit() {
        let entries: Vec<FileEntry> = (0..50).map(|i| fe(&format!("f{i}"), i, false)).collect();
        assert_eq!(largest(&entries, 5).len(), 5);
    }

    #[test]
    fn folders_use_the_entire_index_and_honor_drilldown_filters() {
        let root = Path::new(r"C:\");
        let video = root.join("Videos");
        let mut entries: Vec<_> = (0..1200)
            .map(|i| fe(&format!("Videos/Nested/a{i}.MP4"), 2 * 1024 * 1024, false))
            .collect();
        entries.push(fe("Videos/Nested/tiny.mp4", 1, false));
        entries.push(fe("Videos/notes.txt", 2 * 1024 * 1024, false));
        entries.push(fe("root.mp4", 2 * 1024 * 1024, false));
        for entry in &mut entries {
            entry.modified = Some(2_000_000);
        }
        entries.last_mut().unwrap().modified = Some(1_000_000);
        let filters = FolderFilters {
            extensions: ".mp4".into(),
            min_mib: 1,
            modified_within_days: 2,
        };
        let listing = folders(&entries, root, &filters, 2_000_000, 5);
        assert_eq!(listing.file_count, 1200);
        assert_eq!(listing.folders[0].path, video);
        assert_eq!(listing.folders[0].bytes, 1200 * 2 * 1024 * 1024);
        assert_eq!(listing.direct_file_count, 0);
        let drilldown = folders(&entries, &video.join("Nested"), &filters, 2_000_000, 5);
        assert_eq!(drilldown.direct_file_count, 1200);
        assert_eq!(drilldown.files.len(), 5);
    }
}
