//! In-memory file index and on-disk cache.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Serialize, Deserialize)]
pub struct FileEntry {
    pub path: PathBuf,
    pub name: String,
    /// Lowercased file name, precomputed for fast case-insensitive search.
    pub name_lower: String,
    pub size: u64,
    /// Last-modified time as seconds since the Unix epoch.
    pub modified: Option<u64>,
    pub is_dir: bool,
}

#[derive(Default, Serialize, Deserialize)]
pub struct Index {
    pub root: String,
    pub entries: Vec<FileEntry>,
    /// When this index was built, seconds since the Unix epoch.
    pub built_at: Option<u64>,
}

impl Index {
    /// Cache file location, e.g. `%LOCALAPPDATA%\storage_manager\index_C.bin`.
    fn cache_path(root: &str) -> Option<PathBuf> {
        let base = std::env::var("LOCALAPPDATA").ok()?;
        let mut path = PathBuf::from(base);
        path.push("storage_manager");
        std::fs::create_dir_all(&path).ok()?;
        let tag: String = root.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        path.push(format!("index_{tag}.bin"));
        Some(path)
    }

    pub fn load(root: &str) -> Option<Index> {
        let path = Self::cache_path(root)?;
        let data = std::fs::read(path).ok()?;
        bincode::deserialize(&data).ok()
    }

    pub fn save(&self) -> std::io::Result<()> {
        let Some(path) = Self::cache_path(&self.root) else {
            return Ok(());
        };
        let data = bincode::serialize(self).map_err(std::io::Error::other)?;
        std::fs::write(path, data)
    }
}

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

pub fn system_time_to_secs(t: SystemTime) -> Option<u64> {
    t.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs())
}
