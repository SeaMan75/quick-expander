//! Main GUI entry point for `quick-expander` built on `eframe` / `egui`.
//!
//! Provides:
//! - Three-pane snippet & folder manager with trigger and application filter editing.
//! - Modal popup prompt when a matched snippet contains `{{form:...}}` placeholders.
//! - Multi-clip clipboard history overlay (`Ctrl+Shift+V`) for merging and pasting multiple clips.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context, Result};
use domain::{
    ClipboardEntry, ClipboardEntryId, EngineCommand, EngineEvent, Folder, FolderId, FormField,
    FormFieldKind, Snippet, SnippetId, SnippetKind, SnippetOptions, UpsertSnippet,
};
use eframe::egui;
use storage::Database;
use win_hook::{start_windows_engine, WindowsEngineHandle};

use tray_icon::menu::{Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem};
use tray_icon::{Icon, MouseButton, TrayIcon, TrayIconBuilder, TrayIconEvent};

/// Separator choices for merging multiple clipboard items in the paste overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PasteSeparator {
    Newline,
    Space,
    CommaSpace,
    None,
}

impl PasteSeparator {
    fn label(self) -> &'static str {
        match self {
            Self::Newline => "Newline (\n)",
            Self::Space => "Space",
            Self::CommaSpace => "Comma (, )",
            Self::None => "None",
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Newline => "\n",
            Self::Space => " ",
            Self::CommaSpace => ", ",
            Self::None => "",
        }
    }
}

/// Active modal state for searching and inserting any snippet via global hotkey (`Ctrl+Space+Up`).
struct SnippetSearchState {
    target_hwnd: isize,
    query: String,
    results: Vec<Snippet>,
    selected_idx: usize,
    focus_initialized: bool,
}

/// Active modal state when multiple snippets share the same trigger.
struct SnippetPickerState {
    trigger: String,
    candidates: Vec<Snippet>,
    selected_idx: usize,
    target_hwnd: isize,
    focus_initialized: bool,
}

/// Active modal state for filling out a `{{form:...}}` snippet prompt.
struct ActiveFormModal {
    snippet_id: SnippetId,
    title: String,
    fields: Vec<FormField>,
    values: HashMap<String, String>,
    target_hwnd: isize,
    focus_initialized: bool,
}

/// Active overlay state for selecting and concatenating multiple clipboard entries.
struct ClipboardOverlayState {
    target_hwnd: isize,
    search_query: String,
    entries: Vec<ClipboardEntry>,
    /// Ordered list of selected entry IDs (preserves selection sequence `[#1]`, `[#2]`, ...).
    selected_ids: Vec<ClipboardEntryId>,
    separator: PasteSeparator,
    focus_initialized: bool,
}

/// Editable draft state for the snippet currently open in the right-hand editor pane.
#[derive(Clone)]
struct SnippetDraft {
    id: Option<SnippetId>,
    folder_id: Option<FolderId>,
    title: String,
    trigger: String,
    content: String,
    kind: SnippetKind,
    case_sensitive: bool,
    word_boundary: bool,
    restore_clipboard: bool,
    allowed_apps_csv: String,
    excluded_apps_csv: String,
    is_enabled: bool,
}

impl Default for SnippetDraft {
    fn default() -> Self {
        Self {
            id: None,
            folder_id: None,
            title: "New Snippet".into(),
            trigger: String::new(),
            content: String::new(),
            kind: SnippetKind::PlainText,
            case_sensitive: false,
            word_boundary: true,
            restore_clipboard: true,
            allowed_apps_csv: String::new(),
            excluded_apps_csv: String::new(),
            is_enabled: true,
        }
    }
}

impl From<&Snippet> for SnippetDraft {
    fn from(s: &Snippet) -> Self {
        Self {
            id: Some(s.id),
            folder_id: s.folder_id,
            title: s.title.clone(),
            trigger: s.trigger.clone().unwrap_or_default(),
            content: s.content.clone(),
            kind: s.kind,
            case_sensitive: s.options.case_sensitive,
            word_boundary: s.options.word_boundary,
            restore_clipboard: s.options.restore_clipboard,
            allowed_apps_csv: s.options.allowed_apps.join(", "),
            excluded_apps_csv: s.options.excluded_apps.join(", "),
            is_enabled: s.is_enabled,
        }
    }
}

struct TrayState {
    _tray_icon: TrayIcon,
    show_id: MenuId,
    pause_item: MenuItem,
    pause_id: MenuId,
    exit_id: MenuId,
}

/// Main `eframe::App` state container.
struct QuickExpanderApp {
    db: Database,
    engine: WindowsEngineHandle,
    is_paused: bool,

    // Folder state
    folders: Vec<Folder>,
    selected_folder_filter: Option<FolderId>,
    new_folder_name: String,

    // Snippet list & editor state
    search_query: String,
    snippets: Vec<Snippet>,
    draft: SnippetDraft,
    status_message: Option<String>,

    // Popups / Overlays
    snippet_search: Option<SnippetSearchState>,
    snippet_picker: Option<SnippetPickerState>,
    form_modal: Option<ActiveFormModal>,
    clipboard_overlay: Option<ClipboardOverlayState>,

    should_quit: bool,
    tray: Option<TrayState>,
}

impl QuickExpanderApp {
    /// Initializes SQLite storage, seeds starter snippets on first run, and starts `win-hook`.

    fn new(cc: &eframe::CreationContext<'_>, db_path: PathBuf) -> Result<Self> {
        let db = Database::open(&db_path)?;
        seed_initial_data(&db)?;

        let wake_ctx = cc.egui_ctx.clone();
        let engine = start_windows_engine(db_path, move || {
            wake_ctx.request_repaint();
        })?;

        let tray = setup_system_tray(&cc.egui_ctx).ok();

        let folders = db.list_folders()?;

        let snippets = db.search_snippets("", None)?;
        let draft = snippets.first().map(SnippetDraft::from).unwrap_or_default();

        Ok(Self {
            db,
            engine,
            is_paused: false,
            folders,
            selected_folder_filter: None,
            new_folder_name: String::new(),
            search_query: String::new(),
            snippets,
            draft,
            status_message: None,
            snippet_search: None,
            snippet_picker: None,
            form_modal: None,
            clipboard_overlay: None,

            should_quit: false,
            tray,
        })
    }

    fn show_main_window(ctx: &egui::Context) {
        win_hook::show_main_window_os();
        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
    }

    fn toggle_paused(&mut self) {
        self.is_paused = !self.is_paused;
        let _ = self
            .engine
            .cmd_tx
            .send(EngineCommand::SetPaused(self.is_paused));

        if let Some(tray) = &self.tray {
            tray.pause_item.set_text(if self.is_paused {
                "Resume Expansion"
            } else {
                "Pause Expansion"
            });
        }
    }

    fn poll_tray_events(&mut self, ctx: &egui::Context) {
        while let Ok(event) = TrayIconEvent::receiver().try_recv() {
            if matches!(
                event,
                TrayIconEvent::Click {
                    button: MouseButton::Left,
                    ..
                } | TrayIconEvent::DoubleClick {
                    button: MouseButton::Left,
                    ..
                }
            ) {
                Self::show_main_window(ctx);
            }
        }

        let (mut show_req, mut pause_req, mut exit_req) = (false, false, false);
        if let Some(tray) = &self.tray {
            while let Ok(event) = MenuEvent::receiver().try_recv() {
                if event.id == tray.show_id {
                    show_req = true;
                } else if event.id == tray.pause_id {
                    pause_req = true;
                } else if event.id == tray.exit_id {
                    exit_req = true;
                }
            }
        }

        if show_req {
            Self::show_main_window(ctx);
        }
        if pause_req {
            self.toggle_paused();
        }
        if exit_req {
            self.should_quit = true;
            self.tray.take();
            self.engine.shutdown();
            std::process::exit(0);
        }
    }

    /// Reloads folders and filtered snippets from SQLite.
    fn refresh_data(&mut self) {
        if let Ok(folders) = self.db.list_folders() {
            self.folders = folders;
        }
        if let Ok(snippets) = self
            .db
            .search_snippets(&self.search_query, self.selected_folder_filter)
        {
            self.snippets = snippets;
        }
    }

    /// Saves the current [`SnippetDraft`] into SQLite and notifies `engine` to rebuild triggers.
    fn save_current_draft(&mut self) {
        let parse_csv = |raw: &str| -> Vec<String> {
            raw.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect()
        };

        let dto = UpsertSnippet {
            id: self.draft.id,
            folder_id: self.draft.folder_id,
            title: if self.draft.title.trim().is_empty() {
                "Untitled".into()
            } else {
                self.draft.title.trim().to_string()
            },
            trigger: if self.draft.trigger.trim().is_empty() {
                None
            } else {
                Some(self.draft.trigger.trim().to_string())
            },
            content: self.draft.content.clone(),
            kind: self.draft.kind,
            options: SnippetOptions {
                case_sensitive: self.draft.case_sensitive,
                word_boundary: self.draft.word_boundary,
                allowed_apps: parse_csv(&self.draft.allowed_apps_csv),
                excluded_apps: parse_csv(&self.draft.excluded_apps_csv),
                restore_clipboard: self.draft.restore_clipboard,
            },
            is_enabled: self.draft.is_enabled,
        };

        match self.db.upsert_snippet(&dto) {
            Ok(saved_id) => {
                self.draft.id = Some(saved_id);
                let _ = self.engine.cmd_tx.send(EngineCommand::ReloadSnippets);
                self.refresh_data();
                self.status_message = Some("Snippet saved and active.".into());
            }
            Err(err) => {
                self.status_message = Some(format!("Save failed: {err}"));
            }
        }
    }

    /// Drains pending [`EngineEvent`]s emitted by the background Windows hook worker.
    /// Executes a snippet chosen from the search palette or disambiguation picker,
    /// opening its `{{form:...}}` dialog if needed.
    fn trigger_snippet_execution(&mut self, snip: Snippet, target_hwnd: isize) {
        if snip.kind == SnippetKind::RichTemplate && snip.content.contains("{{form:") {
            if let Ok(engine::RenderOutcome::RequiresForm { fields }) =
                engine::evaluate_snippet(&snip, None, |_| None)
            {
                let mut values = HashMap::new();
                for f in &fields {
                    let initial = match &f.kind {
                        FormFieldKind::Text { default_value } => {
                            default_value.clone().unwrap_or_default()
                        }
                        FormFieldKind::Select { options } => {
                            options.first().cloned().unwrap_or_default()
                        }
                    };
                    values.insert(f.name.clone(), initial);
                }
                self.form_modal = Some(ActiveFormModal {
                    snippet_id: snip.id,
                    title: snip.title,
                    fields,
                    values,
                    target_hwnd,
                    focus_initialized: false,
                });
                return;
            }
        }

        let _ = self.engine.cmd_tx.send(EngineCommand::ExecuteSnippet {
            snippet_id: snip.id,
            target_hwnd,
        });
    }

    fn poll_engine_events(&mut self, ctx: &egui::Context) {
        while let Ok(event) = self.engine.event_rx.try_recv() {
            match event {
                EngineEvent::OpenSnippetSearch { target_hwnd } => {
                    let results = self.db.search_snippets("", None).unwrap_or_default();
                    self.snippet_search = Some(SnippetSearchState {
                        target_hwnd,
                        query: String::new(),
                        results,
                        selected_idx: 0,
                        focus_initialized: false,
                    });
                    Self::show_main_window(ctx);
                }
                EngineEvent::OpenSnippetPicker {
                    trigger,
                    candidates,
                    target_hwnd,
                } => {
                    self.snippet_picker = Some(SnippetPickerState {
                        trigger,
                        candidates,
                        selected_idx: 0,
                        target_hwnd,
                        focus_initialized: false,
                    });
                    Self::show_main_window(ctx);
                }
                EngineEvent::OpenFormPrompt {
                    snippet_id,
                    title,
                    fields,
                    target_hwnd,
                } => {
                    let mut values = HashMap::new();
                    for f in &fields {
                        let initial = match &f.kind {
                            FormFieldKind::Text { default_value } => {
                                default_value.clone().unwrap_or_default()
                            }
                            FormFieldKind::Select { options } => {
                                options.first().cloned().unwrap_or_default()
                            }
                        };
                        values.insert(f.name.clone(), initial);
                    }

                    self.form_modal = Some(ActiveFormModal {
                        snippet_id,
                        title,
                        fields,
                        values,
                        target_hwnd,
                        focus_initialized: false,
                    });

                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                EngineEvent::OpenClipboardOverlay { target_hwnd } => {
                    let entries = self.db.list_clipboard_history("", 100).unwrap_or_default();
                    self.clipboard_overlay = Some(ClipboardOverlayState {
                        target_hwnd,
                        search_query: String::new(),
                        entries,
                        selected_ids: Vec::new(),
                        separator: PasteSeparator::Newline,
                        focus_initialized: false,
                    });

                    ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                EngineEvent::ClipboardUpdated(_) => {
                    if let Some(overlay) = &mut self.clipboard_overlay {
                        overlay.entries = self
                            .db
                            .list_clipboard_history(&overlay.search_query, 100)
                            .unwrap_or_default();
                    }
                }
            }
        }
    }

    /// Renders the quick snippet search palette (`Ctrl+Space+Up`).
    fn render_snippet_search(&mut self, ctx: &egui::Context) {
        let Some(search) = &mut self.snippet_search else {
            return;
        };

        let mut chosen_snippet: Option<Snippet> = None;
        let mut should_close = false;

        egui::Window::new("Quick Snippet Search (Ctrl+Shift+Down)")
            .collapsible(false)
            .resizable(true)
            .default_width(500.0)
            .default_height(380.0)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Search:");
                    let input_resp = ui.add(
                        egui::TextEdit::singleline(&mut search.query)
                            .hint_text("Type title, trigger, or content...")
                            .desired_width(f32::INFINITY),
                    );
                    if !search.focus_initialized {
                        input_resp.request_focus();
                        search.focus_initialized = true;
                    }
                    if input_resp.changed() {
                        search.results = self
                            .db
                            .search_snippets(&search.query, None)
                            .unwrap_or_default();
                        search.selected_idx = 0;
                    }
                });

                if ui.input(|i| i.key_pressed(egui::Key::ArrowDown)) && !search.results.is_empty() {
                    search.selected_idx = (search.selected_idx + 1) % search.results.len();
                }
                if ui.input(|i| i.key_pressed(egui::Key::ArrowUp)) && !search.results.is_empty() {
                    search.selected_idx = if search.selected_idx == 0 {
                        search.results.len() - 1
                    } else {
                        search.selected_idx - 1
                    };
                }

                ui.separator();

                egui::ScrollArea::vertical()
                    .max_height(260.0)
                    .show(ui, |ui| {
                        for (idx, snip) in search.results.iter().enumerate() {
                            let trig = snip
                                .trigger
                                .as_deref()
                                .map(|t| format!(" [{t}]"))
                                .unwrap_or_default();
                            let preview: String = snip
                                .content
                                .chars()
                                .take(65)
                                .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
                                .collect();
                            let label = format!("{}{} — {}", snip.title, trig, preview);

                            if ui
                                .selectable_label(search.selected_idx == idx, label)
                                .clicked()
                            {
                                chosen_snippet = Some(snip.clone());
                            }
                        }
                    });

                if ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    chosen_snippet = search.results.get(search.selected_idx).cloned();
                }

                ui.separator();
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(
                            !search.results.is_empty(),
                            egui::Button::new("Insert (Enter)"),
                        )
                        .clicked()
                    {
                        chosen_snippet = search.results.get(search.selected_idx).cloned();
                    }
                    if ui.button("Close (Esc)").clicked()
                        || ui.input(|i| i.key_pressed(egui::Key::Escape))
                    {
                        should_close = true;
                    }
                });
            });

        if let Some(snip) = chosen_snippet {
            let target_hwnd = search.target_hwnd;
            self.snippet_search = None;
            self.trigger_snippet_execution(snip, target_hwnd);
        } else if should_close {
            self.snippet_search = None;
        }
    }

    /// Renders a disambiguation popup when multiple snippets share the same trigger.
    fn render_snippet_picker(&mut self, ctx: &egui::Context) {
        let Some(picker) = &mut self.snippet_picker else {
            return;
        };

        let mut chosen_snippet: Option<Snippet> = None;
        let mut should_cancel = false;

        egui::Window::new(format!("Choose Snippet for [{}]", picker.trigger))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.set_min_width(380.0);

                if !picker.focus_initialized {
                    ui.memory_mut(|m| m.request_focus(ui.id()));
                    picker.focus_initialized = true;
                }

                if ui.input(|i| i.key_pressed(egui::Key::ArrowDown))
                    && !picker.candidates.is_empty()
                {
                    picker.selected_idx = (picker.selected_idx + 1) % picker.candidates.len();
                }
                if ui.input(|i| i.key_pressed(egui::Key::ArrowUp)) && !picker.candidates.is_empty()
                {
                    picker.selected_idx = if picker.selected_idx == 0 {
                        picker.candidates.len() - 1
                    } else {
                        picker.selected_idx - 1
                    };
                }

                for (idx, snip) in picker.candidates.iter().enumerate() {
                    let preview: String = snip
                        .content
                        .chars()
                        .take(55)
                        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
                        .collect();
                    let label = format!("{}. {} — {}", idx + 1, snip.title, preview);

                    if ui
                        .selectable_label(picker.selected_idx == idx, label)
                        .clicked()
                    {
                        chosen_snippet = Some(snip.clone());
                    }
                }

                if ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    chosen_snippet = picker.candidates.get(picker.selected_idx).cloned();
                }

                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("Insert (Enter)").clicked() {
                        chosen_snippet = picker.candidates.get(picker.selected_idx).cloned();
                    }
                    if ui.button("Cancel (Esc)").clicked()
                        || ui.input(|i| i.key_pressed(egui::Key::Escape))
                    {
                        should_cancel = true;
                    }
                });
            });

        if let Some(snip) = chosen_snippet {
            let target_hwnd = picker.target_hwnd;
            self.snippet_picker = None;

            // If the chosen snippet contains `{{form:...}}`, open its form modal directly.
            if snip.kind == SnippetKind::RichTemplate && snip.content.contains("{{form:") {
                if let Ok(engine::RenderOutcome::RequiresForm { fields }) =
                    engine::evaluate_snippet(&snip, None, |_| None)
                {
                    let mut values = HashMap::new();
                    for f in &fields {
                        let initial = match &f.kind {
                            FormFieldKind::Text { default_value } => {
                                default_value.clone().unwrap_or_default()
                            }
                            FormFieldKind::Select { options } => {
                                options.first().cloned().unwrap_or_default()
                            }
                        };
                        values.insert(f.name.clone(), initial);
                    }
                    self.form_modal = Some(ActiveFormModal {
                        snippet_id: snip.id,
                        title: snip.title,
                        fields,
                        values,
                        target_hwnd,
                        focus_initialized: false,
                    });
                    return;
                }
            }

            let _ = self.engine.cmd_tx.send(EngineCommand::ExecuteSnippet {
                snippet_id: snip.id,
                target_hwnd,
            });
        } else if should_cancel {
            self.snippet_picker = None;
        }
    }

    /// Renders the modal form dialog when a `{{form:...}}` snippet is triggered.
    fn render_form_modal(&mut self, ctx: &egui::Context) {
        let Some(modal) = &mut self.form_modal else {
            return;
        };

        let mut should_submit = false;
        let mut should_cancel = false;

        egui::Window::new(format!("Fill Form: {}", modal.title))
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.set_min_width(360.0);

                for (idx, field) in modal.fields.iter().enumerate() {
                    ui.horizontal(|ui| {
                        ui.label(format!("{}:", field.label));
                        let entry = modal.values.entry(field.name.clone()).or_default();

                        match &field.kind {
                            FormFieldKind::Text { .. } => {
                                let resp =
                                    ui.add(egui::TextEdit::singleline(entry).desired_width(240.0));
                                if idx == 0 && !modal.focus_initialized {
                                    resp.request_focus();
                                    modal.focus_initialized = true;
                                }
                                if resp.lost_focus()
                                    && ui.input(|i| i.key_pressed(egui::Key::Enter))
                                {
                                    should_submit = true;
                                }
                            }
                            FormFieldKind::Select { options } => {
                                egui::ComboBox::from_id_salt(&field.name)
                                    .selected_text(entry.as_str())
                                    .show_ui(ui, |ui| {
                                        for opt in options {
                                            ui.selectable_value(entry, opt.clone(), opt);
                                        }
                                    });
                            }
                        }
                    });
                    ui.add_space(4.0);
                }

                ui.separator();
                ui.horizontal(|ui| {
                    if ui.button("Insert (Enter)").clicked() {
                        should_submit = true;
                    }
                    if ui.button("Cancel (Esc)").clicked()
                        || ui.input(|i| i.key_pressed(egui::Key::Escape))
                    {
                        should_cancel = true;
                    }
                });
            });

        if should_submit {
            if let Some(finished) = self.form_modal.take() {
                let pairs: Vec<(String, String)> = finished.values.into_iter().collect();
                let _ = self.engine.cmd_tx.send(EngineCommand::SubmitForm {
                    snippet_id: finished.snippet_id,
                    values: pairs,
                    target_hwnd: finished.target_hwnd,
                });
            }
        } else if should_cancel {
            self.form_modal = None;
        }
    }

    /// Renders the multi-clip clipboard history overlay (`Ctrl+Shift+V`).
    fn render_clipboard_overlay(&mut self, ctx: &egui::Context) {
        let Some(overlay) = &mut self.clipboard_overlay else {
            return;
        };

        let mut should_paste = false;
        let mut should_close = false;

        egui::Window::new("Clipboard History (Multi-Paste)")
            .collapsible(false)
            .resizable(true)
            .default_width(520.0)
            .default_height(420.0)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.label("Search:");
                    let search_resp = ui.add(
                        egui::TextEdit::singleline(&mut overlay.search_query).desired_width(240.0),
                    );
                    if !overlay.focus_initialized {
                        search_resp.request_focus();
                        overlay.focus_initialized = true;
                    }
                    if search_resp.changed() {
                        overlay.entries = self
                            .db
                            .list_clipboard_history(&overlay.search_query, 100)
                            .unwrap_or_default();
                    }

                    ui.label("Join with:");
                    egui::ComboBox::from_id_salt("clip_sep")
                        .selected_text(overlay.separator.label())
                        .show_ui(ui, |ui| {
                            for sep in [
                                PasteSeparator::Newline,
                                PasteSeparator::Space,
                                PasteSeparator::CommaSpace,
                                PasteSeparator::None,
                            ] {
                                ui.selectable_value(&mut overlay.separator, sep, sep.label());
                            }
                        });
                });

                ui.separator();

                egui::ScrollArea::vertical()
                    .max_height(300.0)
                    .show(ui, |ui| {
                        for entry in &overlay.entries {
                            let text = entry.text_content.as_deref().unwrap_or("<non-text>");
                            let preview: String = text
                                .chars()
                                .take(90)
                                .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
                                .collect();

                            let pos = overlay.selected_ids.iter().position(|&id| id == entry.id);
                            let mut checked = pos.is_some();

                            ui.horizontal(|ui| {
                                if ui.checkbox(&mut checked, "").changed() {
                                    if checked {
                                        overlay.selected_ids.push(entry.id);
                                    } else if let Some(idx) = pos {
                                        overlay.selected_ids.remove(idx);
                                    }
                                }

                                if let Some(order_idx) = pos {
                                    ui.strong(format!("[#{}]", order_idx + 1));
                                }

                                if ui.selectable_label(false, &preview).clicked() {
                                    if overlay.selected_ids.is_empty() {
                                        overlay.selected_ids.push(entry.id);
                                    }
                                    should_paste = true;
                                }
                            });
                        }
                    });

                ui.separator();
                ui.horizontal(|ui| {
                    let count = overlay.selected_ids.len();
                    let btn_label = if count <= 1 {
                        "Paste Selected".to_string()
                    } else {
                        format!("Paste {count} Clips")
                    };

                    if ui
                        .add_enabled(count > 0, egui::Button::new(btn_label))
                        .clicked()
                    {
                        should_paste = true;
                    }

                    if ui.button("Clear Selection").clicked() {
                        overlay.selected_ids.clear();
                    }

                    if ui.button("Close (Esc)").clicked()
                        || ui.input(|i| i.key_pressed(egui::Key::Escape))
                    {
                        should_close = true;
                    }
                });
            });

        if should_paste {
            if let Some(done) = self.clipboard_overlay.take() {
                if !done.selected_ids.is_empty() {
                    let _ = self
                        .engine
                        .cmd_tx
                        .send(EngineCommand::PasteClipboardEntries {
                            entry_ids: done.selected_ids,
                            separator: done.separator.as_str().to_string(),
                            target_hwnd: done.target_hwnd,
                        });
                }
            }
        } else if should_close {
            self.clipboard_overlay = None;
        }
    }
}

impl eframe::App for QuickExpanderApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if ctx.input(|i| i.viewport().focused) == Some(true) {
            win_hook::register_main_window_hwnd(win_hook::current_foreground_hwnd());
        }
        self.poll_engine_events(ctx);

        self.poll_tray_events(ctx);

        if ctx.input(|i| i.viewport().close_requested()) && !self.should_quit {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
        }

        // Top status & global action bar
        egui::TopBottomPanel::top("top_bar").show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.heading("Quick Expander");
                ui.separator();

                let pause_label = if self.is_paused {
                    "Resume Expansion"
                } else {
                    "Pause Expansion"
                };
                if ui.button(pause_label).clicked() {
                    self.toggle_paused();
                }

                if ui.button("Clipboard History (Ctrl+Space+Down)").clicked() {
                    let entries = self.db.list_clipboard_history("", 100).unwrap_or_default();
                    self.clipboard_overlay = Some(ClipboardOverlayState {
                        target_hwnd: 0,
                        search_query: String::new(),
                        entries,
                        selected_ids: Vec::new(),
                        separator: PasteSeparator::Newline,
                        focus_initialized: false,
                    });
                }

                if ui.button("Exit").clicked() {
                    std::process::exit(0);
                }

                if let Some(msg) = &self.status_message {
                    ui.separator();
                    ui.label(msg);
                }
            });
        });

        // Left pane: Folder tree & creation
        egui::SidePanel::left("folders_panel")
            .default_width(180.0)
            .show(ctx, |ui| {
                ui.heading("Folders");
                ui.separator();

                if ui
                    .selectable_label(self.selected_folder_filter.is_none(), "All Snippets")
                    .clicked()
                {
                    self.selected_folder_filter = None;
                    self.refresh_data();
                }

                let folders_snapshot = self.folders.clone();
                for folder in folders_snapshot {
                    ui.horizontal(|ui| {
                        let is_selected = self.selected_folder_filter == Some(folder.id);
                        if ui.selectable_label(is_selected, &folder.name).clicked() {
                            self.selected_folder_filter = Some(folder.id);
                            self.refresh_data();
                        }
                        if ui.small_button("x").clicked() {
                            let _ = self.db.delete_folder(folder.id);
                            if self.selected_folder_filter == Some(folder.id) {
                                self.selected_folder_filter = None;
                            }
                            self.refresh_data();
                        }
                    });
                }

                ui.separator();
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.new_folder_name)
                            .hint_text("Folder name")
                            .desired_width(110.0),
                    );
                    if ui.button("+").clicked() && !self.new_folder_name.trim().is_empty() {
                        let _ = self.db.create_folder(self.new_folder_name.trim(), None, 0);
                        self.new_folder_name.clear();
                        self.refresh_data();
                    }
                });
            });

        // Middle pane: Searchable snippet list
        egui::SidePanel::left("snippets_list_panel")
            .default_width(240.0)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.heading("Snippets");
                    if ui.button("+ New").clicked() {
                        self.draft = SnippetDraft {
                            folder_id: self.selected_folder_filter,
                            ..Default::default()
                        };
                    }
                });

                if ui
                    .add(
                        egui::TextEdit::singleline(&mut self.search_query)
                            .hint_text("Search title, trigger, text..."),
                    )
                    .changed()
                {
                    self.refresh_data();
                }

                ui.separator();

                egui::ScrollArea::vertical().show(ui, |ui| {
                    for snip in &self.snippets {
                        let is_selected = self.draft.id == Some(snip.id);
                        let trig_badge = snip
                            .trigger
                            .as_deref()
                            .map(|t| format!(" [{t}]"))
                            .unwrap_or_default();
                        let label = format!("{}{}", snip.title, trig_badge);

                        if ui.selectable_label(is_selected, label).clicked() {
                            self.draft = SnippetDraft::from(snip);
                            self.status_message = None;
                        }
                    }
                });
            });

        // Central pane: Snippet editor
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("Snippet Editor");
            ui.separator();

            egui::Grid::new("editor_grid")
                .num_columns(2)
                .spacing([12.0, 8.0])
                .show(ui, |ui| {
                    ui.label("Title:");
                    ui.add(egui::TextEdit::singleline(&mut self.draft.title).desired_width(320.0));
                    ui.end_row();

                    ui.label("Trigger:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.draft.trigger)
                            .hint_text("e.g. ;py|жзн")
                            .desired_width(240.0),
                    );
                    ui.end_row();

                    ui.label("Folder:");
                    let selected_folder_name = self
                        .draft
                        .folder_id
                        .and_then(|fid| self.folders.iter().find(|f| f.id == fid))
                        .map(|f| f.name.as_str())
                        .unwrap_or("(None)");
                    egui::ComboBox::from_id_salt("draft_folder")
                        .selected_text(selected_folder_name)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.draft.folder_id, None, "(None)");
                            for f in &self.folders {
                                ui.selectable_value(&mut self.draft.folder_id, Some(f.id), &f.name);
                            }
                        });
                    ui.end_row();

                    ui.label("Mode:");
                    ui.horizontal(|ui| {
                        ui.selectable_value(
                            &mut self.draft.kind,
                            SnippetKind::PlainText,
                            "Plain Text",
                        );
                        ui.selectable_value(
                            &mut self.draft.kind,
                            SnippetKind::RichTemplate,
                            "Rich Template ({{...}})",
                        );
                        ui.selectable_value(
                            &mut self.draft.kind,
                            SnippetKind::Keystrokes,
                            "Keystrokes ({Tab})",
                        );
                    });
                    ui.end_row();

                    ui.label("Flags:");
                    ui.horizontal(|ui| {
                        ui.checkbox(&mut self.draft.is_enabled, "Enabled");
                        ui.checkbox(&mut self.draft.word_boundary, "Word boundary");
                        ui.checkbox(&mut self.draft.case_sensitive, "Case sensitive");
                        ui.checkbox(&mut self.draft.restore_clipboard, "Restore clipboard");
                    });
                    ui.end_row();

                    ui.label("Allowed EXEs:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.draft.allowed_apps_csv)
                            .hint_text("Optional: notepad.exe, code.exe")
                            .desired_width(320.0),
                    );
                    ui.end_row();

                    ui.label("Excluded EXEs:");
                    ui.add(
                        egui::TextEdit::singleline(&mut self.draft.excluded_apps_csv)
                            .hint_text("Optional: keepass.exe")
                            .desired_width(320.0),
                    );
                    ui.end_row();
                });

            ui.add_space(8.0);
            ui.label("Content / Template:");
            ui.add(
                egui::TextEdit::multiline(&mut self.draft.content)
                    .desired_rows(10)
                    .desired_width(f32::INFINITY)
                    .code_editor(),
            );

            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Save Snippet").clicked() {
                    self.save_current_draft();
                }

                if let Some(existing_id) = self.draft.id {
                    if ui.button("Delete").clicked() {
                        let _ = self.db.delete_snippet(existing_id);
                        let _ = self.engine.cmd_tx.send(EngineCommand::ReloadSnippets);
                        self.draft = SnippetDraft::default();
                        self.refresh_data();
                        self.status_message = Some("Snippet deleted.".into());
                    }
                }
            });
        });

        self.render_snippet_search(ctx);
        self.render_snippet_picker(ctx);
        self.render_form_modal(ctx);
        self.render_clipboard_overlay(ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.tray.take();
        self.engine.shutdown();
    }
}

/// Inserts two sample snippets on first run when the database is empty.
fn seed_initial_data(db: &Database) -> Result<()> {
    if !db.search_snippets("", None)?.is_empty() {
        return Ok(());
    }

    let folder_id = db.create_folder("General", None, 0)?;

    db.upsert_snippet(&UpsertSnippet {
        id: None,
        folder_id: Some(folder_id),
        title: "Current Date".into(),
        trigger: Some(";date".into()),
        content: "{{date:%d.%m.%Y}}".into(),
        kind: SnippetKind::RichTemplate,
        options: SnippetOptions::default(),
        is_enabled: true,
    })?;

    db.upsert_snippet(&UpsertSnippet {
        id: None,
        folder_id: Some(folder_id),
        title: "Quick Form Greeting".into(),
        trigger: Some(";reply".into()),
        content: "Hello, {{form:Name|Recipient Name|text:Alex}}!
Topic: {{form:Topic|select:Support,Sales,General}}
Date: {{date:%d.%m.%Y}}"
            .into(),
        kind: SnippetKind::RichTemplate,
        options: SnippetOptions::default(),
        is_enabled: true,
    })?;

    Ok(())
}

/// Resolves the SQLite database path next to the executable (or falls back to current directory).
fn resolve_db_path() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|dir| dir.join("quick_expander.db")))
        .unwrap_or_else(|| PathBuf::from("quick_expander.db"))
}

fn main() -> Result<()> {
    let db_path = resolve_db_path();
    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([960.0, 620.0])
            .with_min_inner_size([720.0, 480.0]),
        ..Default::default()
    };

    eframe::run_native(
        "Quick Expander",
        native_options,
        Box::new(move |cc| {
            let app =
                QuickExpanderApp::new(cc, db_path).expect("Failed to initialize QuickExpanderApp");
            Ok(Box::new(app))
        }),
    )
    .map_err(|err| anyhow::anyhow!("eframe failed: {err}"))
    .context("Application terminated unexpectedly")
}

fn setup_system_tray(egui_ctx: &egui::Context) -> Result<TrayState> {
    let menu = Menu::new();
    let show_item = MenuItem::new("Show Quick Expander", true, None);
    let pause_item = MenuItem::new("Pause Expansion", true, None);
    let exit_item = MenuItem::new("Exit", true, None);

    let show_id = show_item.id().clone();
    let pause_id = pause_item.id().clone();
    let exit_id = exit_item.id().clone();

    menu.append(&show_item)?;
    menu.append(&pause_item)?;
    menu.append(&PredefinedMenuItem::separator())?;
    menu.append(&exit_item)?;

    let wake_icon = egui_ctx.clone();
    TrayIconEvent::set_event_handler(Some(move |event: TrayIconEvent| {
        if matches!(
            event,
            TrayIconEvent::Click {
                button: MouseButton::Left,
                ..
            } | TrayIconEvent::DoubleClick {
                button: MouseButton::Left,
                ..
            }
        ) {
            win_hook::show_main_window_os();
            wake_icon.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            wake_icon.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        wake_icon.request_repaint();
    }));

    let wake_menu = egui_ctx.clone();
    let show_id_immediate = show_id.clone();
    let exit_id_immediate = exit_id.clone();
    MenuEvent::set_event_handler(Some(move |event: MenuEvent| {
        if event.id == exit_id_immediate {
            std::process::exit(0);
        }
        if event.id == show_id_immediate {
            win_hook::show_main_window_os();
            wake_menu.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            wake_menu.send_viewport_cmd(egui::ViewportCommand::Focus);
        }
        wake_menu.request_repaint();
    }));

    let size = 32usize;
    let mut rgba = vec![0u8; size * size * 4];
    for y in 0..size {
        for x in 0..size {
            let idx = (y * size + x) * 4;
            let dist = (x as f32 - 15.5).hypot(y as f32 - 15.5);

            if dist <= 14.5 {
                let is_q = (6.0..=9.2).contains(&dist)
                    || (x >= 17
                        && y >= 17
                        && x <= 25
                        && y <= 25
                        && (x as i32 - y as i32).abs() <= 1);
                let (r, g, b) = if is_q {
                    (255, 255, 255)
                } else {
                    (43, 108, 176)
                };
                rgba[idx..idx + 4].copy_from_slice(&[r, g, b, 255]);
            }
        }
    }
    let icon = Icon::from_rgba(rgba, size as u32, size as u32)
        .map_err(|e| anyhow::anyhow!("Icon error: {e}"))?;

    let tray_icon = TrayIconBuilder::new()
        .with_menu(Box::new(menu))
        .with_tooltip("Quick Expander")
        .with_icon(icon)
        .build()?;

    Ok(TrayState {
        _tray_icon: tray_icon,
        show_id,
        pause_item,
        pause_id,
        exit_id,
    })
}
