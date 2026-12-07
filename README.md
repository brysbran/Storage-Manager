# Storage Manager

A fast, native Windows storage manager with a simple GUI (Rust + egui).
Search files instantly, see the largest files on any drive, and delete them to
the Recycle Bin.

## Features

- **Drive picker** — switch between any mounted drive (`C:`, `D:`, …).
- **Background index** — a parallel walk builds an in-memory index, cached to
  disk so restarts are instant. A filesystem watcher keeps it fresh as files
  change; **Rescan** forces a full refresh.
- **Search-as-you-type** — case-insensitive, debounced, prefix matches first.
- **Largest files** — the biggest files on the selected drive, descending.
- **Group by folder** — collapse results into groups that share a path prefix
  (adjustable folder depth), sorted by total size. One checkbox selects the
  whole group for **mass delete**.
- **Safe delete** — multi-select, confirmation dialog with reclaimable size,
  sends items to the Windows Recycle Bin (recoverable).
- **Reveal in Explorer** — jump to any file in its folder.

## Build & run

Requires the Rust toolchain (MSVC target). From this directory:

```sh
cargo build --release       # produces target/release/storage_manager.exe
cargo run --release         # build and launch
cargo test                  # run the unit tests
```

The release `.exe` is self-contained — double-click it or copy it anywhere.

## How it works

| Module        | Responsibility                                               |
|---------------|-------------------------------------------------------------|
| `main.rs`     | eframe bootstrap / window setup                             |
| `app.rs`      | egui UI: drive picker, search, largest view, delete dialog |
| `engine.rs`   | background thread; owns the index, handles commands/events |
| `scanner.rs`  | parallel filesystem walk (`jwalk`)                         |
| `watcher.rs`  | incremental updates via `notify` (ReadDirectoryChangesW)   |
| `search.rs`   | search ranking + largest-files queries (`rayon`)           |
| `group.rs`    | group files by shared path prefix for bulk selection       |
| `index.rs`    | `FileEntry`, in-memory index, bincode disk cache           |
| `ops.rs`      | delete-to-Recycle-Bin (`trash`), reveal-in-Explorer        |
| `drives.rs`   | enumerate drive letters                                    |
| `format.rs`   | human-readable sizes                                       |

The UI thread only renders; all scanning/searching happens on the engine thread
and communicates over channels, so the window never blocks.

The on-disk index cache lives at
`%LOCALAPPDATA%\storage_manager\index_<drive>.bin`.
