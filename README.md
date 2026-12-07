# Storage Manager

Storage Manager is a native Windows app built with Rust and egui. It indexes drives so you can find files, see what takes up space, and move selected items to the Recycle Bin.

- **Search** matches file and folder names, with prefix matches ranked first.
- **Largest files** shows the biggest indexed files on the selected drive. Grouping in Search and Largest files summarizes the displayed results.
- **Largest folders** totals all indexed files beneath each immediate subfolder. Open a folder to drill down or use the extension, minimum size, and modified-date filters. A modified-date value of 0 includes all dates.
- **Indexing** shows cached results while refreshing in the background. The active view updates as files change. **Rescan** and **Cancel scan** control the drive scan.
- **Recycle Bin** previews selected items and identifies whole folders. The app checks paths again before acting and reports the result for each item. Indexed sizes are estimates of the data moved.
- **Reveal** shows a file or folder in File Explorer.

## Build and run

Use the Rust MSVC toolchain on Windows.

~~~powershell
cargo build --release --locked
cargo run --release --locked
cargo test --locked
~~~

The release app is at target/release/storage_manager.exe. The index cache is stored per drive at %LOCALAPPDATA%\storage_manager. Files Windows does not let the app read may be missing from the index. Scanning does not follow links or junctions.
