//! Filesystem operations: delete-to-Recycle-Bin and reveal-in-Explorer.

use std::path::{Path, PathBuf};

/// Send the given paths to the Windows Recycle Bin (recoverable).
pub fn delete_to_trash(paths: &[PathBuf]) -> Result<(), String> {
    trash::delete_all(paths).map_err(|e| e.to_string())
}

/// Open Explorer with the given path selected.
pub fn reveal_in_explorer(path: &Path) {
    let _ = std::process::Command::new("explorer.exe")
        .arg("/select,")
        .arg(path)
        .spawn();
}
