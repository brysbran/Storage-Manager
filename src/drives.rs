//! Enumerate available Windows drive letters by probing `A:\`..`Z:\`.

use std::path::Path;

/// Returns the roots of all mounted drives, e.g. `["C:\\", "D:\\"]`.
pub fn list_drives() -> Vec<String> {
    let mut drives = Vec::new();
    for letter in b'A'..=b'Z' {
        let root = format!("{}:\\", letter as char);
        if Path::new(&root).exists() {
            drives.push(root);
        }
    }
    drives
}

/// Pick a sensible default drive (prefer the system drive `C:\`).
pub fn default_drive(drives: &[String]) -> Option<String> {
    drives
        .iter()
        .find(|d| d.starts_with('C'))
        .or_else(|| drives.first())
        .cloned()
}
