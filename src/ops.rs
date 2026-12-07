//! Validated Recycle Bin operations and Explorer integration.

use crate::index::{is_reparse_point, FileEntry};
use std::collections::{HashMap, HashSet};
use std::fs::{self, Metadata};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

pub struct DeleteItem {
    pub entry: FileEntry,
    pub bytes: u64,
    pub descendants: usize,
    snapshot: Result<Snapshot, String>,
}

impl DeleteItem {
    pub fn blocked_reason(&self) -> Option<&str> {
        self.snapshot.as_ref().err().map(String::as_str)
    }
}

#[derive(PartialEq, Eq)]
struct Snapshot {
    created: Option<SystemTime>,
    modified: Option<SystemTime>,
    size: u64,
    is_dir: bool,
}

impl Snapshot {
    fn of(meta: &Metadata) -> Self {
        Self {
            created: meta.created().ok(),
            modified: meta.modified().ok(),
            size: meta.len(),
            is_dir: meta.is_dir(),
        }
    }
}

pub struct DeleteOutcome {
    pub path: PathBuf,
    pub result: Result<u64, String>,
}

pub fn preview_delete(
    root: &Path,
    selected: Vec<FileEntry>,
    indexed: &[FileEntry],
) -> Vec<DeleteItem> {
    let selected_folders: HashSet<_> = selected
        .iter()
        .filter(|entry| entry.is_dir && entry.path != root)
        .map(|entry| entry.path.clone())
        .collect();
    let mut totals = HashMap::<&Path, (u64, usize)>::new();
    if !selected_folders.is_empty() {
        for entry in indexed.iter().filter(|entry| entry.path != root) {
            for folder in entry.path.ancestors().skip(1) {
                if selected_folders.contains(folder) {
                    let (bytes, count) = totals.entry(folder).or_default();
                    *bytes = bytes.saturating_add(entry.size);
                    *count += 1;
                }
            }
        }
    }

    selected
        .into_iter()
        .filter(|entry| {
            !entry
                .path
                .ancestors()
                .skip(1)
                .any(|ancestor| selected_folders.contains(ancestor))
        })
        .map(|entry| {
            let (bytes, descendants) = if entry.is_dir {
                totals
                    .get(entry.path.as_path())
                    .copied()
                    .unwrap_or_default()
            } else {
                (entry.size, 0)
            };
            let snapshot = validated_metadata(root, &entry.path).and_then(|meta| {
                let current = FileEntry::from_metadata(entry.path.clone(), &meta);
                if !current.has_same_metadata(&entry) {
                    return Err("Changed on disk. Refresh the selection and try again.".into());
                }
                Ok(Snapshot::of(&meta))
            });
            DeleteItem {
                entry,
                bytes,
                descendants,
                snapshot,
            }
        })
        .collect()
}

pub fn delete_to_trash(root: &Path, items: Vec<DeleteItem>) -> Vec<DeleteOutcome> {
    let recycler = RecycleBin::open(root);
    execute_delete(root, items, |path| {
        recycler.as_ref().map_err(Clone::clone)?.send(path)
    })
}

fn execute_delete(
    root: &Path,
    items: Vec<DeleteItem>,
    mut recycle: impl FnMut(&Path) -> Result<(), String>,
) -> Vec<DeleteOutcome> {
    items
        .into_iter()
        .map(|item| {
            let path = item.entry.path;
            let result = item.snapshot.and_then(|snapshot| {
                let current = validated_metadata(root, &path)?;
                if Snapshot::of(&current) != snapshot {
                    return Err("Changed on disk since confirmation. Review it again.".into());
                }
                recycle(&path)?;
                Ok(item.bytes)
            });
            DeleteOutcome { path, result }
        })
        .collect()
}

fn validated_metadata(root: &Path, path: &Path) -> Result<Metadata, String> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| "Item is outside the selected drive.".to_owned())?;
    if relative.as_os_str().is_empty() {
        return Err("A drive root cannot be sent to the Recycle Bin.".into());
    }
    if !root.is_absolute()
        || !relative
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
    {
        return Err("Invalid path on the selected drive.".into());
    }
    if relative
        .components()
        .next()
        .is_some_and(|part| part.as_os_str().eq_ignore_ascii_case("$Recycle.Bin"))
        || crate::index::cache_dir().is_some_and(|cache| path.starts_with(cache))
    {
        return Err("This folder is managed by Windows or Storage Manager.".into());
    }

    let target = fs::symlink_metadata(path).map_err(|error| error.to_string())?;
    for ancestor in path.ancestors().take_while(|ancestor| *ancestor != root) {
        let meta = if ancestor == path {
            target.clone()
        } else {
            fs::symlink_metadata(ancestor).map_err(|error| error.to_string())?
        };
        if is_reparse_point(&meta) {
            return Err("Links, junctions, and other reparse points are protected.".into());
        }
    }
    Ok(target)
}

#[cfg(windows)]
struct RecycleBin;

#[cfg(windows)]
fn recycle_bin_info(root: &Path) -> Result<windows::Win32::UI::Shell::SHQUERYRBINFO, String> {
    use windows::Win32::UI::Shell::{SHQueryRecycleBinW, SHQUERYRBINFO};

    let root = wide_path(root);
    let mut info = SHQUERYRBINFO {
        cbSize: std::mem::size_of::<SHQUERYRBINFO>() as u32,
        ..Default::default()
    };
    // The root string and size-tagged output buffer live through the Shell call.
    unsafe { SHQueryRecycleBinW(windows::core::PCWSTR(root.as_ptr()), &mut info) }
        .map_err(|error| format!("Recycle Bin is unavailable for this drive: {error}"))?;
    Ok(info)
}

#[cfg(windows)]
impl RecycleBin {
    fn open(root: &Path) -> Result<Self, String> {
        recycle_bin_info(root)?;
        Ok(Self)
    }

    fn send(&self, path: &Path) -> Result<(), String> {
        use windows::core::PCWSTR;
        use windows::Win32::System::Com::{
            CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
            COINIT_APARTMENTTHREADED,
        };
        use windows::Win32::UI::Shell::{
            FileOperation, IFileOperation, IFileOperationProgressSink, IShellItem,
            SHCreateItemFromParsingName, FOFX_ADDUNDORECORD, FOFX_RECYCLEONDELETE, FOF_ALLOWUNDO,
            FOF_NOERRORUI, FOF_SILENT, FOF_WANTNUKEWARNING,
        };

        struct Apartment;
        impl Drop for Apartment {
            fn drop(&mut self) {
                // This guard is only created after successful initialization on this thread.
                unsafe { CoUninitialize() };
            }
        }

        let wide = wide_path(path);
        // COM interfaces and the nul-terminated path stay on this thread for the operation.
        let (performed, aborted) = unsafe {
            CoInitializeEx(None, COINIT_APARTMENTTHREADED).map_err(|error| error.to_string())?;
            let _apartment = Apartment;
            let operation: IFileOperation =
                CoCreateInstance(&FileOperation, None, CLSCTX_INPROC_SERVER)
                    .map_err(|error| error.to_string())?;
            operation
                .SetOperationFlags(
                    FOFX_RECYCLEONDELETE
                        | FOFX_ADDUNDORECORD
                        | FOF_ALLOWUNDO
                        | FOF_WANTNUKEWARNING
                        | FOF_NOERRORUI
                        | FOF_SILENT,
                )
                .map_err(|error| error.to_string())?;
            let item: IShellItem = SHCreateItemFromParsingName(PCWSTR(wide.as_ptr()), None)
                .map_err(|error| error.to_string())?;
            operation
                .DeleteItem(&item, None::<&IFileOperationProgressSink>)
                .map_err(|error| error.to_string())?;
            (
                operation.PerformOperations(),
                operation.GetAnyOperationsAborted(),
            )
        };
        performed.map_err(|error| error.to_string())?;
        if aborted.map_err(|error| error.to_string())?.as_bool() {
            return Err("Windows cancelled the operation or could not recycle this item.".into());
        }
        match fs::symlink_metadata(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Ok(_) => Err("Windows left the item at its original path.".into()),
            Err(error) => Err(format!("Could not verify the outcome: {error}")),
        }
    }
}

#[cfg(windows)]
fn wide_path(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

#[cfg(not(windows))]
struct RecycleBin;

#[cfg(not(windows))]
impl RecycleBin {
    fn open(_: &Path) -> Result<Self, String> {
        Err("The Windows Recycle Bin is unavailable on this platform.".into())
    }

    fn send(&self, _: &Path) -> Result<(), String> {
        unreachable!()
    }
}

pub fn reveal_in_explorer(path: &Path) -> io::Result<()> {
    std::process::Command::new("explorer.exe")
        .arg("/select,")
        .arg(path)
        .spawn()
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: PathBuf) -> FileEntry {
        FileEntry::from_metadata(path.clone(), &fs::symlink_metadata(&path).unwrap())
    }

    #[test]
    fn reports_partial_delete_and_rejects_changed_items_and_drive_root() {
        let root = crate::tests::TempDir::new();
        let good = root.0.join("a.txt");
        let blocked = root.0.join("b.txt");
        let changed = root.0.join("c.txt");
        for path in [&good, &blocked, &changed] {
            fs::write(path, b"test").unwrap();
        }
        let selected = [
            good.clone(),
            blocked.clone(),
            changed.clone(),
            root.0.clone(),
        ]
        .into_iter()
        .map(entry)
        .collect();
        let plan = preview_delete(&root.0, selected, &[]);
        fs::write(&changed, b"changed since confirmation").unwrap();
        let outcomes = execute_delete(&root.0, plan, |path| {
            if path == good {
                Ok(())
            } else if path == blocked {
                Err("Access denied".into())
            } else {
                panic!("Unvalidated item reached the Recycle Bin")
            }
        });
        assert_eq!(outcomes[0].result, Ok(4));
        assert_eq!(outcomes[1].result, Err("Access denied".into()));
        assert!(outcomes[2]
            .result
            .as_ref()
            .unwrap_err()
            .contains("since confirmation"));
        assert!(outcomes[3]
            .result
            .as_ref()
            .unwrap_err()
            .contains("drive root"));
    }

    #[test]
    fn folder_preview_counts_descendants_once() {
        let root = crate::tests::TempDir::new();
        let folder = root.0.join("folder");
        fs::create_dir(&folder).unwrap();
        let file = folder.join("a.txt");
        fs::write(&file, b"test").unwrap();
        let folder = entry(folder);
        let file = entry(file);
        let plan = preview_delete(&root.0, vec![folder.clone(), file.clone()], &[folder, file]);
        assert_eq!(plan.len(), 1);
        assert!(plan[0].entry.is_dir);
        assert_eq!(plan[0].descendants, 1);
        assert_eq!(plan[0].bytes, 4);
    }

    #[cfg(windows)]
    #[test]
    #[ignore = "requires the Windows Recycle Bin and recycles a disposable test folder"]
    fn windows_recycles_a_whole_folder() {
        let temp = crate::tests::TempDir::new();
        let name = format!("{}-folder", temp.0.file_name().unwrap().to_string_lossy());
        let folder = temp.0.join(&name);
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("child.txt"), b"disposable").unwrap();
        let drive = temp.0.ancestors().last().unwrap();
        let before = recycle_bin_info(drive).unwrap().i64NumItems;
        RecycleBin::open(drive).unwrap().send(&folder).unwrap();
        assert!(!folder.exists());
        let after = recycle_bin_info(drive).unwrap().i64NumItems;
        assert_eq!(
            after,
            before + 1,
            "Windows should recycle the folder as one item"
        );
    }
}
