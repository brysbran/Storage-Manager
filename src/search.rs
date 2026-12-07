//! Search and "largest files" queries over the in-memory index.

use crate::index::FileEntry;
use rayon::prelude::*;

/// Case-insensitive substring search over file names. Results are ranked with
/// prefix matches first, then by descending size, and truncated to `limit`.
pub fn search(entries: &[FileEntry], query: &str, limit: usize) -> Vec<FileEntry> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Vec::new();
    }

    let mut matches: Vec<&FileEntry> = entries
        .par_iter()
        .filter(|e| e.name_lower.contains(&q))
        .collect();

    matches.par_sort_unstable_by(|a, b| {
        let a_prefix = a.name_lower.starts_with(&q);
        let b_prefix = b.name_lower.starts_with(&q);
        b_prefix.cmp(&a_prefix).then_with(|| b.size.cmp(&a.size))
    });

    matches.into_iter().take(limit).cloned().collect()
}

/// The `limit` largest files (directories excluded), descending by size.
pub fn largest(entries: &[FileEntry], limit: usize) -> Vec<FileEntry> {
    let mut files: Vec<&FileEntry> = entries.par_iter().filter(|e| !e.is_dir).collect();
    files.par_sort_unstable_by(|a, b| b.size.cmp(&a.size));
    files.into_iter().take(limit).cloned().collect()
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
        let entries: Vec<FileEntry> =
            (0..50).map(|i| fe(&format!("f{i}"), i, false)).collect();
        assert_eq!(largest(&entries, 5).len(), 5);
    }
}
