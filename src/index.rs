//! In-memory file index and on-disk cache.

use serde::{Deserialize, Serialize};
use std::fs::{self, Metadata, OpenOptions};
use std::io::{self, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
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

impl FileEntry {
    pub fn from_metadata(path: PathBuf, meta: &Metadata) -> Self {
        let name = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy()
            .into_owned();
        Self {
            path,
            name_lower: name.to_lowercase(),
            name,
            size: if meta.is_dir() { 0 } else { meta.len() },
            modified: meta.modified().ok().and_then(system_time_to_secs),
            is_dir: meta.is_dir(),
        }
    }

    pub fn has_same_metadata(&self, other: &Self) -> bool {
        self.is_dir == other.is_dir && self.size == other.size && self.modified == other.modified
    }
}

#[derive(Default, Serialize, Deserialize)]
pub struct Index {
    pub root: String,
    pub entries: Vec<FileEntry>,
    /// When this index was built, seconds since the Unix epoch.
    pub built_at: Option<u64>,
}

pub fn cache_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA").map(|base| PathBuf::from(base).join("storage_manager"))
}

impl Index {
    fn cache_path(cache: &Path, root: &str) -> PathBuf {
        let tag: String = root.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        cache.join(format!("index_{tag}.bin"))
    }

    pub fn load(cache: &Path, root: &str) -> Option<Self> {
        let reader = BufReader::new(fs::File::open(Self::cache_path(cache, root)).ok()?);
        let mut index: Self = bincode::deserialize_from(reader).ok()?;
        if index.root != root {
            return None;
        }
        let root = Path::new(root);
        index
            .entries
            .retain(|entry| entry.path.starts_with(root) && !entry.path.starts_with(cache));
        Some(index)
    }

    pub fn save(&self, cache: &Path) -> io::Result<()> {
        static NEXT_FILE: AtomicU64 = AtomicU64::new(0);
        fs::create_dir_all(cache)?;
        let path = Self::cache_path(cache, &self.root);
        let id = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
        let temp = path.with_extension(format!("{}.{}.tmp", std::process::id(), id));
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        let write_result = (|| {
            let mut writer = BufWriter::new(file);
            bincode::serialize_into(&mut writer, self).map_err(io::Error::other)?;
            writer.flush()?;
            writer.get_ref().sync_all()?;
            drop(writer);
            fs::rename(&temp, path)
        })();
        if write_result.is_err() {
            let _ = fs::remove_file(temp);
        }
        write_result
    }
}

pub fn is_reparse_point(meta: &Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

pub fn now_secs() -> u64 {
    system_time_to_secs(SystemTime::now()).unwrap_or(0)
}

pub fn system_time_to_secs(t: SystemTime) -> Option<u64> {
    t.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs())
}
