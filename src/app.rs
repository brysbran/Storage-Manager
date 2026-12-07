//! egui front-end: drive picker, search, largest-files view, and delete flow.

use crate::engine::{self, Command, EngineHandle, Event};
use crate::format::human_size;
use crate::group::{self, Group};
use crate::index::FileEntry;
use crate::{drives, ops};
use eframe::egui;
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

const SEARCH_DEBOUNCE: Duration = Duration::from_millis(150);
const LARGEST_LIMIT: usize = 1000;
const TOAST_TTL: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, PartialEq, Eq)]
enum View {
    Search,
    Largest,
}

pub struct App {
    engine: EngineHandle,
    drives: Vec<String>,
    selected_drive: String,
    view: View,

    // Index status
    scanning: bool,
    scan_count: usize,
    total_indexed: usize,
    built_at: u64,
    status: String,

    // Search state
    query: String,
    last_sent_query: String,
    last_edit: Option<Instant>,
    search_generation: u64,
    search_results: Vec<FileEntry>,

    // Largest-files state
    largest_results: Vec<FileEntry>,
    largest_loaded: bool,

    // Selection (path -> entry) so totals/labels work across both views.
    selected: BTreeMap<PathBuf, FileEntry>,

    // Group-by-folder state
    group_by_folder: bool,
    group_depth: usize,
    cached_groups: Vec<Group>,
    expanded: HashSet<PathBuf>,
    group_dirty: bool,

    // Pending delete confirmation.
    confirm_delete: Option<Vec<FileEntry>>,

    toast: Option<(String, Instant)>,
}

impl App {
    pub fn new(_cc: &eframe::CreationContext<'_>) -> Self {
        let engine = engine::spawn();
        let drives = drives::list_drives();
        let selected_drive = drives::default_drive(&drives).unwrap_or_default();

        if !selected_drive.is_empty() {
            let _ = engine.tx.send(Command::SetDrive(selected_drive.clone()));
        }

        Self {
            engine,
            drives,
            selected_drive,
            view: View::Largest,
            scanning: false,
            scan_count: 0,
            total_indexed: 0,
            built_at: 0,
            status: "Loading…".to_owned(),
            query: String::new(),
            last_sent_query: String::new(),
            last_edit: None,
            search_generation: 0,
            search_results: Vec::new(),
            largest_results: Vec::new(),
            largest_loaded: false,
            selected: BTreeMap::new(),
            group_by_folder: false,
            group_depth: 3,
            cached_groups: Vec::new(),
            expanded: HashSet::new(),
            group_dirty: false,
            confirm_delete: None,
            toast: None,
        }
    }

    fn set_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    fn switch_drive(&mut self, drive: String) {
        if drive == self.selected_drive {
            return;
        }
        self.selected_drive = drive.clone();
        self.engine.cancel.store(true, Ordering::Relaxed);
        self.search_results.clear();
        self.largest_results.clear();
        self.largest_loaded = false;
        self.selected.clear();
        self.status = "Loading…".to_owned();
        let _ = self.engine.tx.send(Command::SetDrive(drive));
    }

    fn rescan(&mut self) {
        self.engine.cancel.store(true, Ordering::Relaxed);
        self.largest_loaded = false;
        let _ = self
            .engine
            .tx
            .send(Command::Rescan(self.selected_drive.clone()));
    }

    fn request_largest(&mut self) {
        let _ = self.engine.tx.send(Command::Largest {
            limit: LARGEST_LIMIT,
        });
    }

    fn handle_event(&mut self, evt: Event) {
        match evt {
            Event::ScanStarted => {
                self.scanning = true;
                self.scan_count = 0;
                self.status = "Scanning…".to_owned();
            }
            Event::ScanProgress { count } => {
                self.scan_count = count;
            }
            Event::ScanDone {
                total,
                built_at,
                from_cache,
            } => {
                self.scanning = false;
                self.total_indexed = total;
                self.built_at = built_at;
                self.status = if from_cache {
                    format!("{total} files (cached)")
                } else {
                    format!("{total} files indexed")
                };
                self.request_largest();
                if !self.query.trim().is_empty() {
                    self.send_search();
                }
            }
            Event::SearchResults {
                generation,
                results,
            } => {
                if generation == self.search_generation {
                    self.search_results = results;
                    self.group_dirty = true;
                }
            }
            Event::LargestResults { results } => {
                self.largest_results = results;
                self.largest_loaded = true;
                self.group_dirty = true;
            }
            Event::Deleted { paths, freed } => {
                let gone: std::collections::HashSet<&PathBuf> = paths.iter().collect();
                self.search_results.retain(|e| !gone.contains(&e.path));
                self.largest_results.retain(|e| !gone.contains(&e.path));
                for p in &paths {
                    self.selected.remove(p);
                }
                self.total_indexed = self.total_indexed.saturating_sub(paths.len());
                self.group_dirty = true;
                self.set_toast(format!(
                    "Sent {} item(s) to Recycle Bin · freed {}",
                    paths.len(),
                    human_size(freed)
                ));
            }
            Event::IndexUpdated { total } => {
                self.total_indexed = total;
                if !self.scanning {
                    self.status = format!("{total} files indexed");
                }
            }
            Event::Error(e) => {
                self.set_toast(e);
            }
        }
    }

    fn send_search(&mut self) {
        self.search_generation += 1;
        self.last_sent_query = self.query.clone();
        let _ = self.engine.tx.send(Command::Search {
            query: self.query.clone(),
            generation: self.search_generation,
        });
    }

    /// Debounced search-as-you-type. Returns a repaint hint deadline if waiting.
    fn poll_search(&mut self, ctx: &egui::Context) {
        if self.query == self.last_sent_query {
            return;
        }
        if self.query.trim().is_empty() {
            self.search_results.clear();
            self.last_sent_query = self.query.clone();
            return;
        }
        match self.last_edit {
            Some(t) if t.elapsed() >= SEARCH_DEBOUNCE => self.send_search(),
            _ => ctx.request_repaint_after(SEARCH_DEBOUNCE),
        }
    }

    fn selected_total(&self) -> u64 {
        self.selected.values().map(|e| e.size).sum()
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(evt) = self.engine.rx.try_recv() {
            self.handle_event(evt);
        }
        self.poll_search(ctx);
        if self.scanning {
            ctx.request_repaint();
        }
        if let Some((_, t)) = &self.toast {
            if t.elapsed() > TOAST_TTL {
                self.toast = None;
            }
        }

        self.top_bar(ctx);
        self.status_bar(ctx);
        self.central(ctx);
        self.confirm_window(ctx);
    }
}

impl App {
    fn top_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::top("top").show(ctx, |ui| {
            ui.add_space(4.0);
            let mut new_drive: Option<String> = None;
            let mut do_rescan = false;

            ui.horizontal(|ui| {
                ui.label("Drive:");
                egui::ComboBox::from_id_source("drive")
                    .selected_text(self.selected_drive.clone())
                    .show_ui(ui, |ui| {
                        for d in &self.drives {
                            if ui.selectable_label(*d == self.selected_drive, d).clicked() {
                                new_drive = Some(d.clone());
                            }
                        }
                    });

                if ui.button("⟳ Rescan").clicked() {
                    do_rescan = true;
                }

                ui.separator();
                let prev_view = self.view;
                ui.selectable_value(&mut self.view, View::Search, "🔍 Search");
                ui.selectable_value(&mut self.view, View::Largest, "📊 Largest files");
                if self.view != prev_view {
                    self.group_dirty = true;
                }

                ui.separator();
                if ui
                    .toggle_value(&mut self.group_by_folder, "🗂 Group by folder")
                    .changed()
                {
                    self.group_dirty = true;
                }
                if self.group_by_folder {
                    ui.label("depth:");
                    if ui
                        .add(egui::DragValue::new(&mut self.group_depth).range(1..=8))
                        .changed()
                    {
                        self.group_dirty = true;
                        self.expanded.clear();
                    }
                }

                ui.separator();
                if self.scanning {
                    ui.spinner();
                    ui.label(format!("Scanning… {} files", self.scan_count));
                } else {
                    ui.label(&self.status);
                }
            });

            if self.view == View::Search {
                ui.add_space(2.0);
                ui.horizontal(|ui| {
                    ui.label("🔍");
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut self.query)
                            .hint_text("type a file name…")
                            .desired_width(420.0),
                    );
                    if resp.changed() {
                        self.last_edit = Some(Instant::now());
                    }
                });
            }
            ui.add_space(4.0);

            if let Some(d) = new_drive {
                self.switch_drive(d);
            }
            if do_rescan {
                self.rescan();
            }
        });
    }

    fn status_bar(&mut self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            ui.add_space(2.0);
            ui.horizontal(|ui| {
                let count = self.selected.len();
                ui.label(format!(
                    "{count} selected · {}",
                    human_size(self.selected_total())
                ));
                if count > 0 {
                    if ui.button("🗑 Delete selected").clicked() {
                        self.confirm_delete = Some(self.selected.values().cloned().collect());
                    }
                    if ui.button("Clear").clicked() {
                        self.selected.clear();
                    }
                }
                if let Some((msg, _)) = &self.toast {
                    ui.separator();
                    ui.colored_label(ui.visuals().warn_fg_color, msg);
                }
            });
            ui.add_space(2.0);
        });
    }

    fn central(&mut self, ctx: &egui::Context) {
        // Lazily load the largest view the first time it is shown.
        if self.view == View::Largest && !self.largest_loaded && !self.scanning {
            self.request_largest();
            self.largest_loaded = true;
        }

        // Recompute folder groups only when the inputs change.
        if self.group_by_folder && self.group_dirty {
            let rows: &[FileEntry] = match self.view {
                View::Search => &self.search_results,
                View::Largest => &self.largest_results,
            };
            self.cached_groups = group::group_by_prefix(rows, self.group_depth);
            self.group_dirty = false;
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            let empty = match self.view {
                View::Search => self.search_results.is_empty(),
                View::Largest => self.largest_results.is_empty(),
            };
            if empty {
                let hint = match self.view {
                    View::Search if self.query.trim().is_empty() => {
                        "Type in the search box above to find files."
                    }
                    View::Search => "No matches.",
                    View::Largest if self.scanning => "Scanning…",
                    View::Largest => "No files indexed yet.",
                };
                ui.centered_and_justified(|ui| {
                    ui.weak(hint);
                });
                return;
            }

            let reveal = if self.group_by_folder {
                render_groups(ui, &self.cached_groups, &mut self.selected, &mut self.expanded)
            } else {
                let rows: &[FileEntry] = match self.view {
                    View::Search => &self.search_results,
                    View::Largest => &self.largest_results,
                };
                file_table(ui, rows, &mut self.selected)
            };
            if let Some(p) = reveal {
                ops::reveal_in_explorer(&p);
            }
        });
    }

    fn confirm_window(&mut self, ctx: &egui::Context) {
        let Some(items) = self.confirm_delete.clone() else {
            return;
        };
        let mut close = false;
        let mut confirm = false;

        egui::Window::new("Confirm delete")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                let total: u64 = items.iter().map(|e| e.size).sum();
                ui.label(format!("Send {} item(s) to the Recycle Bin?", items.len()));
                ui.label(format!("This reclaims {}.", human_size(total)));
                ui.add_space(6.0);
                egui::ScrollArea::vertical()
                    .max_height(220.0)
                    .show(ui, |ui| {
                        for e in &items {
                            ui.label(e.path.to_string_lossy());
                        }
                    });
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("🗑 Delete").clicked() {
                        confirm = true;
                    }
                    if ui.button("Cancel").clicked() {
                        close = true;
                    }
                });
            });

        if confirm {
            let paths: Vec<PathBuf> = items.iter().map(|e| e.path.clone()).collect();
            let _ = self.engine.tx.send(Command::Delete { paths });
            self.confirm_delete = None;
        } else if close {
            self.confirm_delete = None;
        }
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
                let all_selected =
                    group.files.iter().all(|f| selected.contains_key(&f.path));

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
                    ui.weak(format!("· {} files", group.files.len()));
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
