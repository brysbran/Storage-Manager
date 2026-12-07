//! Drive views, query controls, file selection, and Recycle Bin dialogs.

use crate::drives;
use crate::engine::{self, Command, Drive, EngineHandle, Event, EventKind, Query, Rows};
use crate::format::human_size;
use crate::group::{self, Group};
use crate::index::FileEntry;
use crate::ops::{self, DeleteItem, DeleteOutcome};
use crate::search::{FolderFilters, FolderListing};
use eframe::egui;
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const DEBOUNCE: Duration = Duration::from_millis(150);
const PAGE_SIZE: usize = 1000;

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Search,
    Largest,
    Folders,
}

pub struct App {
    engine: EngineHandle,
    drives: Vec<String>,
    drive: Drive,
    view: View,

    scanning: bool,
    scan_count: usize,
    indexed: Option<usize>,
    cached: bool,
    verified: bool,
    skipped: usize,
    scan_message: Option<String>,
    notice: Option<String>,

    query: String,
    query_at: Option<Instant>,
    request: u64,
    loading: bool,
    refresh_pending: bool,
    files: Vec<FileEntry>,

    folder: PathBuf,
    filters: FolderFilters,
    folder_limit: usize,
    folder_listing: Option<FolderListing>,

    selected: BTreeMap<PathBuf, FileEntry>,
    group_by_folder: bool,
    group_depth: usize,
    groups: Vec<Group>,
    expanded: HashSet<PathBuf>,

    preview_pending: bool,
    delete_plan: Option<Vec<DeleteItem>>,
    deleting: bool,
    last_delete: Vec<DeleteOutcome>,
    show_report: bool,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let ctx = cc.egui_ctx.clone();
        let engine = engine::spawn(move || ctx.request_repaint());
        let drives = drives::list_drives();
        let root = drives::default_drive(&drives).unwrap_or_default();
        let drive = Drive {
            root: root.clone(),
            generation: 0,
        };
        if !root.is_empty() {
            let _ = engine.tx.send(Command::SetDrive(drive.clone()));
        }
        Self {
            engine,
            drives,
            drive,
            view: View::Largest,
            scanning: !root.is_empty(),
            scan_count: 0,
            indexed: None,
            cached: false,
            verified: false,
            skipped: 0,
            scan_message: None,
            notice: None,
            query: String::new(),
            query_at: None,
            request: 0,
            loading: false,
            refresh_pending: false,
            files: Vec::new(),
            folder: PathBuf::from(root),
            filters: FolderFilters::default(),
            folder_limit: PAGE_SIZE,
            folder_listing: None,
            selected: BTreeMap::new(),
            group_by_folder: false,
            group_depth: 3,
            groups: Vec::new(),
            expanded: HashSet::new(),
            preview_pending: false,
            delete_plan: None,
            deleting: false,
            last_delete: Vec::new(),
            show_report: false,
        }
    }

    fn switch_drive(&mut self, root: String) {
        if root == self.drive.root {
            return;
        }
        self.drive = Drive {
            root: root.clone(),
            generation: self.drive.generation + 1,
        };
        self.folder = PathBuf::from(root);
        self.folder_limit = PAGE_SIZE;
        self.scanning = true;
        self.scan_count = 0;
        self.indexed = None;
        self.cached = false;
        self.verified = false;
        self.skipped = 0;
        self.scan_message = None;
        self.notice = None;
        self.selected.clear();
        self.expanded.clear();
        self.clear_results();
        let _ = self.engine.tx.send(Command::SetDrive(self.drive.clone()));
    }

    fn clear_results(&mut self) {
        self.request += 1;
        self.query_at = None;
        self.loading = false;
        self.refresh_pending = false;
        self.files.clear();
        self.groups.clear();
        self.folder_listing = None;
    }

    fn request_results(&mut self) {
        self.query_at = None;
        self.refresh_pending = false;
        if self.indexed.is_none() || (self.view == View::Search && self.query.trim().is_empty()) {
            self.loading = false;
            return;
        }
        let (query, limit) = match self.view {
            View::Search => (Query::Search(self.query.clone()), PAGE_SIZE),
            View::Largest => (Query::Largest, PAGE_SIZE),
            View::Folders => (
                Query::Folders {
                    path: self.folder.clone(),
                    filters: self.filters.clone(),
                },
                self.folder_limit,
            ),
        };
        self.request += 1;
        self.loading = self
            .engine
            .tx
            .send(Command::Query(
                self.drive.clone(),
                self.request,
                query,
                limit,
            ))
            .is_ok();
    }

    fn edit_query(&mut self) {
        self.clear_results();
        if self.view != View::Search || !self.query.trim().is_empty() {
            self.query_at = Some(Instant::now() + DEBOUNCE);
            self.loading = self.indexed.is_some();
        }
    }

    fn update_groups(&mut self) {
        self.groups = if self.group_by_folder {
            group::group_by_prefix(&self.files, self.group_depth)
        } else {
            Vec::new()
        };
    }

    fn open_folder(&mut self, folder: PathBuf) {
        self.folder = folder;
        self.folder_limit = PAGE_SIZE;
        self.clear_results();
        self.request_results();
    }

    fn handle_event(&mut self, event: Event) {
        if event.drive != self.drive {
            return;
        }
        match event.kind {
            EventKind::ScanStarted => {
                self.scanning = true;
                self.scan_count = 0;
                self.scan_message = None;
            }
            EventKind::ScanProgress(count) => self.scan_count = count,
            EventKind::ScanStopped(error) => {
                self.scanning = false;
                self.scan_message = Some(error.unwrap_or_else(|| "Scan cancelled".to_owned()));
            }
            EventKind::IndexChanged {
                total,
                cached,
                verified,
                skipped,
                scan_finished,
            } => {
                self.indexed = Some(total);
                self.cached = cached;
                self.verified = verified;
                self.skipped = skipped;
                if scan_finished {
                    self.scanning = false;
                    self.scan_message = None;
                }
                if self.query_at.is_none() {
                    if self.loading {
                        self.refresh_pending = true;
                    } else {
                        self.request_results();
                    }
                }
            }
            EventKind::Results { request, rows } if request == self.request => {
                self.loading = false;
                match rows {
                    Rows::Files(files) => {
                        self.files = files;
                        self.update_groups();
                    }
                    Rows::Folders(listing) => self.folder_listing = Some(listing),
                }
                if self.refresh_pending {
                    self.request_results();
                }
            }
            EventKind::Results { .. } => {}
            EventKind::DeletePreview(items) => {
                self.preview_pending = false;
                if items.is_empty() {
                    self.notice = Some(
                        "Finish scanning this drive before moving items to the Recycle Bin.".into(),
                    );
                } else {
                    self.delete_plan = Some(items);
                }
            }
            EventKind::Deleted(outcomes) => {
                self.deleting = false;
                let moved: HashSet<_> = outcomes
                    .iter()
                    .filter(|outcome| outcome.result.is_ok())
                    .map(|outcome| outcome.path.as_path())
                    .collect();
                let remains = |path: &Path| !path.ancestors().any(|parent| moved.contains(parent));
                self.selected.retain(|path, _| remains(path));
                self.files.retain(|entry| remains(&entry.path));
                if let Some(listing) = &mut self.folder_listing {
                    listing.files.retain(|entry| remains(&entry.path));
                    listing.folders.retain(|entry| remains(&entry.path));
                }
                self.update_groups();
                self.last_delete = outcomes;
                self.show_report = true;
                self.request_results();
            }
            EventKind::Notice(message) => self.notice = Some(message),
        }
    }

    fn selected_total(&self) -> u64 {
        self.selected.values().map(|item| item.size).sum()
    }

    fn controls_enabled(&self) -> bool {
        !self.preview_pending && self.delete_plan.is_none() && !self.deleting && !self.show_report
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(event) = self.engine.rx.try_recv() {
            self.handle_event(event);
        }
        if self.deleting && ctx.input(|input| input.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
        }
        if let Some(due) = self.query_at {
            let wait = due.saturating_duration_since(Instant::now());
            if wait.is_zero() {
                self.request_results();
            } else {
                ctx.request_repaint_after(wait);
            }
        }

        self.toolbar(ctx);
        self.status_bar(ctx);
        self.central(ctx);
        self.confirm_window(ctx);
        self.delete_report(ctx);
    }
}

impl App {
    fn toolbar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("toolbar").show(ctx, |ui| {
            ui.add_enabled_ui(self.controls_enabled(), |ui| {
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.label("Drive");
                    let mut root = self.drive.root.clone();
                    egui::ComboBox::from_id_source("drive")
                        .selected_text(&root)
                        .show_ui(ui, |ui| {
                            for drive in &self.drives {
                                ui.selectable_value(&mut root, drive.clone(), drive);
                            }
                        });
                    self.switch_drive(root);

                    if self.scanning {
                        if ui.button("Cancel scan").clicked() {
                            let _ = self.engine.tx.send(Command::CancelScan(self.drive.clone()));
                        }
                        ui.spinner();
                        ui.label(format!("Scanning · {} entries", self.scan_count));
                    } else {
                        if ui
                            .add_enabled(!self.drive.root.is_empty(), egui::Button::new("Rescan"))
                            .clicked()
                        {
                            let _ = self.engine.tx.send(Command::Rescan(self.drive.clone()));
                        }
                        if let Some(message) = &self.scan_message {
                            ui.label(message);
                        } else if let Some(total) = self.indexed {
                            ui.label(format!("{total} entries"));
                        }
                    }
                    if self.cached {
                        ui.weak("Showing cached results");
                    }
                    if self.skipped > 0 {
                        ui.weak(format!("{} inaccessible entries or folders", self.skipped));
                    }
                });
                ui.horizontal_wrapped(|ui| {
                    let previous = self.view;
                    ui.selectable_value(&mut self.view, View::Search, "Search");
                    ui.selectable_value(&mut self.view, View::Largest, "Largest files");
                    ui.selectable_value(&mut self.view, View::Folders, "Largest folders");
                    if previous != self.view {
                        self.clear_results();
                        self.expanded.clear();
                        self.request_results();
                    }
                    if self.view != View::Folders {
                        ui.separator();
                        if ui
                            .toggle_value(&mut self.group_by_folder, "Group results by folder")
                            .changed()
                        {
                            self.update_groups();
                        }
                        if self.group_by_folder {
                            ui.label("Depth");
                            if ui
                                .add(egui::DragValue::new(&mut self.group_depth).range(1..=8))
                                .changed()
                            {
                                self.expanded.clear();
                                self.update_groups();
                            }
                        }
                    }
                });
                match self.view {
                    View::Search => {
                        if ui
                            .add(
                                egui::TextEdit::singleline(&mut self.query)
                                    .hint_text("Search file and folder names")
                                    .desired_width(420.0),
                            )
                            .changed()
                        {
                            self.edit_query();
                        }
                    }
                    View::Folders => self.folder_controls(ui),
                    View::Largest => {}
                }
                ui.add_space(4.0);
            });
        });
    }

    fn folder_controls(&mut self, ui: &mut egui::Ui) {
        ui.horizontal_wrapped(|ui| {
            if let Some(parent) = self
                .folder
                .parent()
                .filter(|parent| parent.starts_with(&self.drive.root))
                .map(Path::to_owned)
            {
                if ui.button("Up one level").clicked() {
                    self.open_folder(parent);
                }
            }
            if self.folder != Path::new(&self.drive.root) && ui.button("Drive root").clicked() {
                self.open_folder(PathBuf::from(&self.drive.root));
            }
            ui.label(self.folder.to_string_lossy());
        });
        ui.horizontal_wrapped(|ui| {
            ui.label("Extensions");
            let extensions = ui
                .add(
                    egui::TextEdit::singleline(&mut self.filters.extensions)
                        .hint_text("e.g. mp4, zip")
                        .desired_width(120.0),
                )
                .changed();
            ui.label("Minimum size");
            let size = ui
                .add(
                    egui::DragValue::new(&mut self.filters.min_mib)
                        .range(0..=u64::MAX / (1024 * 1024))
                        .suffix(" MiB"),
                )
                .changed();
            ui.label("Modified in last");
            let date = ui
                .add(
                    egui::DragValue::new(&mut self.filters.modified_within_days)
                        .range(0..=36500)
                        .suffix(" days"),
                )
                .on_hover_text("0 includes all dates")
                .changed();
            if extensions || size || date {
                self.folder_limit = PAGE_SIZE;
                self.edit_query();
            }
        });
    }

    fn status_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            ui.add_enabled_ui(self.controls_enabled(), |ui| {
                ui.horizontal_wrapped(|ui| {
                    let count = self.selected.len();
                    if count == 0 {
                        ui.label("0 selected");
                    } else {
                        let amount = human_size(self.selected_total());
                        let detail = if self.selected.values().any(|entry| entry.is_dir) {
                            format!("{count} selected · {amount} in individually selected files")
                        } else {
                            format!("{count} selected · {amount}")
                        };
                        ui.label(detail);
                        if ui
                            .add_enabled(self.verified, egui::Button::new("Review for Recycle Bin"))
                            .on_disabled_hover_text("Complete a drive scan to verify these paths.")
                            .clicked()
                        {
                            self.preview_pending = self
                                .engine
                                .tx
                                .send(Command::PreviewDelete(
                                    self.drive.clone(),
                                    self.selected.values().cloned().collect(),
                                ))
                                .is_ok();
                        }
                        if ui.button("Clear selection").clicked() {
                            self.selected.clear();
                        }
                    }
                    if !self.last_delete.is_empty() && ui.button("Last delete").clicked() {
                        self.show_report = true;
                    }
                });
            });
            if self.preview_pending {
                ui.label("Checking selected items…");
            }
            if self.deleting {
                ui.label("Sending items to the Recycle Bin…");
            }
            if let Some(notice) = &self.notice {
                ui.colored_label(ui.visuals().warn_fg_color, notice);
            }
        });
    }

    fn central(&mut self, ctx: &egui::Context) {
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.add_enabled_ui(self.controls_enabled(), |ui| {
                if self.view == View::Folders && self.folder_listing.is_some() {
                    self.show_folder_results(ui);
                } else if self.view != View::Folders && !self.files.is_empty() {
                    let reveal = if self.group_by_folder {
                        render_groups(ui, &self.groups, &mut self.selected, &mut self.expanded)
                    } else {
                        file_table(ui, &self.files, &mut self.selected)
                    };
                    self.reveal(reveal);
                } else {
                    let message = match self.view {
                        View::Search if self.query.trim().is_empty() => {
                            "Type a file or folder name to search."
                        }
                        _ if self.drive.root.is_empty() => "No drives available.",
                        _ if self.loading => "Loading results…",
                        _ if self.scanning => "Waiting for the first scan…",
                        _ if self.indexed.is_none() => "Choose Rescan to build the index.",
                        View::Search => "No matches.",
                        View::Folders => "No matching items in this folder.",
                        View::Largest => "No files indexed yet.",
                    };
                    ui.centered_and_justified(|ui| {
                        ui.weak(message);
                    });
                }
            });
        });
    }

    fn reveal(&mut self, path: Option<PathBuf>) {
        if let Some(path) = path {
            if let Err(error) = ops::reveal_in_explorer(&path) {
                self.notice = Some(format!("Could not open File Explorer: {error}"));
            }
        }
    }
}

impl App {
    fn show_folder_results(&mut self, ui: &mut egui::Ui) {
        let listing = self
            .folder_listing
            .as_ref()
            .expect("folder results are available");
        ui.label(format!(
            "{} across {} indexed files",
            human_size(listing.bytes),
            listing.file_count
        ));
        if listing.folders.is_empty() && listing.files.is_empty() {
            ui.weak("No matching items in this folder.");
            return;
        }

        let mut open = None;
        if !listing.folders.is_empty() {
            use egui_extras::{Column, TableBuilder};
            let has_files = !listing.files.is_empty();
            let table_height = if has_files {
                (ui.available_height() * 0.48).max(64.0)
            } else {
                ui.available_height()
            };
            ui.push_id("folder_results", |ui| {
                TableBuilder::new(ui)
                    .striped(true)
                    .max_scroll_height(table_height)
                    .column(Column::remainder().at_least(120.0).clip(true))
                    .column(Column::initial(110.0))
                    .column(Column::initial(100.0))
                    .header(22.0, |mut header| {
                        header.col(|ui| {
                            ui.strong("Folder");
                        });
                        header.col(|ui| {
                            ui.strong("Indexed size");
                        });
                        header.col(|ui| {
                            ui.strong("Files");
                        });
                    })
                    .body(|body| {
                        body.rows(22.0, listing.folders.len(), |mut row| {
                            let item = &listing.folders[row.index()];
                            row.col(|ui| {
                                let name = item
                                    .path
                                    .file_name()
                                    .unwrap_or(item.path.as_os_str())
                                    .to_string_lossy();
                                if ui
                                    .link(name)
                                    .on_hover_text(item.path.to_string_lossy())
                                    .clicked()
                                {
                                    open = Some(item.path.clone());
                                }
                            });
                            row.col(|ui| {
                                ui.monospace(human_size(item.bytes));
                            });
                            row.col(|ui| {
                                ui.label(item.file_count.to_string());
                            });
                        });
                    })
            });
        }
        if let Some(path) = open {
            self.open_folder(path);
            return;
        }
        if !listing.files.is_empty() {
            ui.separator();
            let mut show_more = false;
            ui.horizontal_wrapped(|ui| {
                ui.label(format!(
                    "Files directly in this folder · {} of {}",
                    listing.files.len(),
                    listing.direct_file_count
                ));
                show_more = listing.files.len() < listing.direct_file_count
                    && ui.button("Show more").clicked();
            });
            let reveal = ui
                .push_id("folder_files", |ui| {
                    file_table(ui, &listing.files, &mut self.selected)
                })
                .inner;
            self.reveal(reveal);
            if show_more {
                self.folder_limit += PAGE_SIZE;
                self.request_results();
            }
        }
    }

    fn confirm_window(&mut self, ctx: &egui::Context) {
        let Some(items) = self.delete_plan.as_ref() else {
            return;
        };
        let mut close = false;
        let mut confirm = false;
        egui::Window::new("Review items for the Recycle Bin")
            .collapsible(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .default_width(560.0)
            .show(ctx, |ui| {
                let ready = items
                    .iter()
                    .filter(|item| item.blocked_reason().is_none())
                    .count();
                let estimated: u64 = items
                    .iter()
                    .filter(|item| item.blocked_reason().is_none())
                    .map(|item| item.bytes)
                    .sum();
                ui.label(format!(
                    "{ready} of {} items ready · {} indexed size",
                    items.len(),
                    human_size(estimated)
                ));
                if items.iter().any(|item| item.entry.is_dir) {
                    ui.strong("Selected folders include everything inside them.");
                    ui.weak("Folder counts and sizes are based on entries indexed so far.");
                }
                egui::ScrollArea::vertical()
                    .max_height(240.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        for item in items {
                            ui.label(item.entry.path.to_string_lossy());
                            if let Some(reason) = item.blocked_reason() {
                                ui.colored_label(ui.visuals().warn_fg_color, reason);
                            } else if item.entry.is_dir {
                                ui.weak(format!(
                                    "Whole folder · {} indexed items · {}",
                                    item.descendants,
                                    human_size(item.bytes)
                                ));
                            }
                        }
                    });
                ui.separator();
                ui.horizontal(|ui| {
                    close = ui.button("Cancel").clicked()
                        || ui.input(|input| input.key_pressed(egui::Key::Escape));
                    confirm = ui
                        .add_enabled(ready != 0, egui::Button::new("Send to Recycle Bin"))
                        .clicked();
                });
            });
        if close {
            self.delete_plan = None;
        } else if confirm {
            if let Some(items) = self.delete_plan.take() {
                self.deleting = self
                    .engine
                    .tx
                    .send(Command::Delete(self.drive.clone(), items))
                    .is_ok();
            }
        }
    }

    fn delete_report(&mut self, ctx: &egui::Context) {
        if !self.show_report {
            return;
        }
        let mut close = false;
        egui::Window::new("Recycle Bin results")
            .collapsible(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .default_width(560.0)
            .show(ctx, |ui| {
                let moved = self
                    .last_delete
                    .iter()
                    .filter(|item| item.result.is_ok())
                    .count();
                let bytes: u64 = self
                    .last_delete
                    .iter()
                    .filter_map(|item| item.result.as_ref().ok().copied())
                    .sum();
                ui.label(format!(
                    "{moved} moved · {} failed · {} indexed size moved",
                    self.last_delete.len() - moved,
                    human_size(bytes)
                ));
                egui::ScrollArea::vertical()
                    .max_height(240.0)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        for item in &self.last_delete {
                            ui.label(item.path.to_string_lossy());
                            match &item.result {
                                Ok(_) => {
                                    ui.weak("Moved to Recycle Bin");
                                }
                                Err(reason) => {
                                    ui.colored_label(ui.visuals().warn_fg_color, reason);
                                }
                            }
                        }
                    });
                ui.separator();
                close = ui.button("Done").clicked()
                    || ui.input(|input| input.key_pressed(egui::Key::Escape));
            });
        self.show_report = !close;
    }
}
/// Render a virtualized table of files with a selection checkbox column.
/// Returns a path to reveal in Explorer if the user clicked "Reveal".
fn file_table(
    ui: &mut egui::Ui,
    rows: &[FileEntry],
    selected: &mut BTreeMap<PathBuf, FileEntry>,
) -> Option<PathBuf> {
    use egui_extras::{Column, TableBuilder};

    let mut reveal = None;
    TableBuilder::new(ui)
        .striped(true)
        .resizable(true)
        .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
        .column(Column::auto()) // checkbox
        .column(Column::initial(260.0).at_least(120.0).clip(true)) // name
        .column(Column::initial(100.0)) // size
        .column(Column::remainder().at_least(200.0).clip(true)) // path
        .column(Column::auto()) // actions
        .header(22.0, |mut header| {
            header.col(|_| {});
            header.col(|ui| {
                ui.strong("Name");
            });
            header.col(|ui| {
                ui.strong("Size");
            });
            header.col(|ui| {
                ui.strong("Path");
            });
            header.col(|_| {});
        })
        .body(|body| {
            body.rows(20.0, rows.len(), |mut row| {
                let entry = &rows[row.index()];
                row.col(|ui| {
                    let mut checked = selected.contains_key(&entry.path);
                    if ui.checkbox(&mut checked, "").changed() {
                        if checked {
                            selected.insert(entry.path.clone(), entry.clone());
                        } else {
                            selected.remove(&entry.path);
                        }
                    }
                });
                row.col(|ui| {
                    let icon = if entry.is_dir { "📁 " } else { "" };
                    ui.label(format!("{icon}{}", entry.name));
                });
                row.col(|ui| {
                    ui.monospace(human_size(entry.size));
                });
                row.col(|ui| {
                    ui.label(entry.path.to_string_lossy())
                        .on_hover_text(entry.path.to_string_lossy());
                });
                row.col(|ui| {
                    if ui.small_button("Reveal").clicked() {
                        reveal = Some(entry.path.clone());
                    }
                });
            });
        });

    reveal
}

/// Render result files grouped by shared folder prefix. Each group header has a
/// checkbox that selects/deselects every file in the group (for mass delete),
/// and expands to show its members. Returns a path to reveal, if requested.
fn render_groups(
    ui: &mut egui::Ui,
    groups: &[Group],
    selected: &mut BTreeMap<PathBuf, FileEntry>,
    expanded: &mut HashSet<PathBuf>,
) -> Option<PathBuf> {
    let mut reveal = None;
    egui::ScrollArea::vertical()
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for group in groups {
                let all_selected = group.files.iter().all(|f| selected.contains_key(&f.path));

                ui.horizontal(|ui| {
                    let mut checked = all_selected;
                    if ui.checkbox(&mut checked, "").changed() {
                        for f in &group.files {
                            if checked {
                                selected.insert(f.path.clone(), f.clone());
                            } else {
                                selected.remove(&f.path);
                            }
                        }
                    }

                    let is_open = expanded.contains(&group.key);
                    let arrow = if is_open { "▼" } else { "▶" };
                    if ui
                        .button(format!("{arrow}  {}", group.key.to_string_lossy()))
                        .clicked()
                    {
                        if is_open {
                            expanded.remove(&group.key);
                        } else {
                            expanded.insert(group.key.clone());
                        }
                    }

                    ui.monospace(human_size(group.total_size));
                    ui.weak(format!("· {} items in results", group.files.len()));
                });

                if expanded.contains(&group.key) {
                    ui.indent(&group.key, |ui| {
                        for f in &group.files {
                            ui.horizontal(|ui| {
                                let mut fc = selected.contains_key(&f.path);
                                if ui.checkbox(&mut fc, "").changed() {
                                    if fc {
                                        selected.insert(f.path.clone(), f.clone());
                                    } else {
                                        selected.remove(&f.path);
                                    }
                                }
                                ui.monospace(human_size(f.size));
                                if ui.small_button("Reveal").clicked() {
                                    reveal = Some(f.path.clone());
                                }
                                ui.label(f.path.to_string_lossy());
                            });
                        }
                    });
                }

                ui.separator();
            }
        });
    reveal
}
