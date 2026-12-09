#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod file_dialog;
mod i18n;
mod patch_window;
mod prefs;
mod rc_batch;
mod theme;
mod worker;

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, TryRecvError},
        Arc,
    },
    time::Duration,
};

use converter::rc_policy::resolve_physicalize;
use eframe::egui::{
    self, Align2, Color32, ComboBox, Grid, Id, Modal, ProgressBar, RichText, ScrollArea, Sense,
    Stroke, TextEdit, TextureHandle, ViewportBuilder,
};
use file_dialog::{
    choose_file_open, choose_file_save, choose_files_multi, choose_folder, choose_rc_executable,
};
use i18n::{fill, Language, Strings};
use patch_window::{PatchAction, PatchWindow};
use prefs::{embedded_texture_directory, AppPreferences};
use texproc::{
    load_texture_settings, save_texture_settings, ArmOrder, DiffFormat, FailedGroup,
    OutputResolution, ScanEntry, ScanGroup, ScanResult, Severity, SuffixTable, TextureSettings,
};
use texproc_gui::{
    axes_parallel, compose_forward_up, helper_node_count, parse_forward_up, ReviewDocument,
    ASSIGNABLE_SOURCE_TYPES, AXIS_TOKENS,
};
use worker::{
    BatchExportEvent, DdsSummary, ModelEvent, ModelExportEvent, ModelJob, ModelReview,
    PreviewEvent, ProcessEvent, ProcessJob, RcExportOutcome, ScanEvent,
};

const APP_TITLE: &str = "CryEngine Texture Processor";
const PHYSICALIZE_VALUES: [&str; 5] = ["no", "default", "obstruct", "no_collide", "proxy_only"];
/// Legal `unit_size` values for the Conversion Settings Unit dropdown. The RC
/// import schema (output_formats/rc_import_schema.py) accepts unit_size as a
/// free string; this mirrors the CryEngine Sandbox FBX-import unit choices,
/// with `file` (use the FBX's own unit) as the native-car default.
const UNIT_SIZE_VALUES: [&str; 6] = ["file", "mm", "cm", "m", "inch", "foot"];
/// GUI default physicalize seed for every material (the practical golden flow is
/// all `no`). Seeded as explicit metadata; a loaded manifest still wins.
const DEFAULT_PHYSICALIZE: &str = "no";

/// Apply a click to a row-index multi-selection (shared by the texture list and
/// the material table): plain = select only, Ctrl = toggle, Shift = range from
/// the anchor.
fn apply_click_selection(
    selected: &mut BTreeSet<usize>,
    anchor: &mut Option<usize>,
    index: usize,
    ctrl: bool,
    shift: bool,
) {
    if shift {
        if let Some(start) = *anchor {
            let (low, high) = (start.min(index), start.max(index));
            *selected = (low..=high).collect();
            return;
        }
    } else if ctrl {
        if !selected.remove(&index) {
            selected.insert(index);
        }
        *anchor = Some(index);
        return;
    }
    *selected = BTreeSet::from([index]);
    *anchor = Some(index);
}

/// Seed explicit `no` physicalize for every material name (item 1 default). Used
/// on model load so an export sends `no` even if the material table is never
/// opened.
fn seed_default_physicalize<'a>(
    names: impl IntoIterator<Item = &'a str>,
) -> BTreeMap<String, String> {
    names
        .into_iter()
        .map(|name| (name.to_owned(), DEFAULT_PHYSICALIZE.to_owned()))
        .collect()
}

/// A labeled ±X/±Y/±Z axis dropdown bound to `token`.
fn axis_dropdown(ui: &mut egui::Ui, label: &str, id: &str, token: &mut String) {
    ui.horizontal(|ui| {
        ui.label(label);
        egui::ComboBox::from_id_salt(id)
            .selected_text(token.as_str())
            .show_ui(ui, |ui| {
                for value in AXIS_TOKENS {
                    ui.selectable_value(token, value.to_owned(), value);
                }
            });
    });
}

/// Bulk-set physicalize for the selected material rows in one action.
fn apply_bulk_physicalize(
    overrides: &mut BTreeMap<String, String>,
    names: &[&str],
    selected: &BTreeSet<usize>,
    value: &str,
) {
    for &index in selected {
        if let Some(name) = names.get(index) {
            overrides.insert((*name).to_owned(), value.to_owned());
        }
    }
}
/// Map-type columns shown in the groups table (source type, header). Ordered to
/// match the demo3 blueprint's primary columns, then the remaining tracked types.
const GROUP_COLUMNS: [(&str, &str); 12] = [
    ("diffuse", "Color"),
    ("normal", "Normal"),
    ("specular", "Spec"),
    ("glossiness", "Gloss"),
    ("roughness", "Rough"),
    ("metallic", "Metal"),
    ("displacement", "Height"),
    ("ao", "AO"),
    ("alpha", "Alpha"),
    ("emissive", "Emiss"),
    ("sss", "SSS"),
    ("arm", "ARM"),
];
const GROUP_CELL_W: f32 = 32.0;
const GROUP_UNKNOWN_W: f32 = 120.0;
const GROUP_PATCH_W: f32 = 46.0;
const GROUP_ROW_H: f32 = 26.0;
const GROUP_CHEVRON_W: f32 = 18.0;
const GROUP_CELL_GAP: f32 = 2.0;
/// Drawer layout: thumbnails per row, thumbnail edge, label strip, preview height.
const DRAWER_PER_ROW: usize = 6;
const DRAWER_THUMB: f32 = 92.0;
const DRAWER_LABEL_H: f32 = 20.0;
const DRAWER_PREVIEW: f32 = 240.0;
const DRAWER_PAD: f32 = 12.0;
/// The drawer's large preview never gets narrower than this.
const DRAWER_PREVIEW_MIN_W: f32 = 200.0;
/// Narrowest the type cells / name / Unassigned may get before the table scrolls.
const GROUP_CELL_MIN: f32 = 24.0;
const GROUP_NAME_MIN: f32 = 150.0;
const GROUP_UNKNOWN_MIN: f32 = 96.0;
/// Header labels for narrow type cells (same order as GROUP_COLUMNS).
const GROUP_SHORT_LABELS: [&str; 12] =
    ["Col", "Nrm", "Spc", "Gls", "Rgh", "Mtl", "Hgt", "AO", "A", "Em", "SSS", "ARM"];
const IMAGE_FILTER: &str = "Images (png, jpg, jpeg, tif, tiff, exr, hdr, tga, bmp, webp)\0*.png;*.jpg;*.jpeg;*.tif;*.tiff;*.exr;*.hdr;*.tga;*.bmp;*.webp\0All files (*.*)\0*.*\0";
const FBX_FILTER: &str = "FBX models (*.fbx)\0*.fbx\0All files (*.*)\0*.*\0";
const JSON_FILTER: &str = "JSON files (*.json)\0*.json\0All files (*.*)\0*.*\0";

// Wait out a memory shortage instead of aborting mid-batch.
#[global_allocator]
static ALLOC: texproc::alloc_guard::PatientAlloc = texproc::alloc_guard::PatientAlloc;

fn main() -> eframe::Result {
    install_crash_logger();
    // Synthetic-panic trigger: a GUI has no console, so this lets us verify the
    // crash.log mechanism end to end (set TEXPROC_GUI_TEST_PANIC=1 and launch).
    if std::env::var_os("TEXPROC_GUI_TEST_PANIC").is_some() {
        panic!("synthetic crash-log test panic");
    }
    // Any number of paths may be passed (textures, folders, and/or FBX files) —
    // FBX args load as separate model-list entries (batch import / screenshots).
    let initial_paths = std::env::args_os().skip(1).map(PathBuf::from).collect();
    // Test hook: TEXPROC_GUI_SCREENSHOT_SIZE=<w>x<h> (logical points) simulates
    // a small or highly scaled screen, e.g. 1280x720 = 1920x1080 at 150 %.
    let inner_size = std::env::var("TEXPROC_GUI_SCREENSHOT_SIZE")
        .ok()
        .and_then(|value| {
            let (width, height) = value.split_once('x')?;
            Some([width.trim().parse().ok()?, height.trim().parse().ok()?])
        })
        .unwrap_or([1440.0, 900.0]);
    let options = eframe::NativeOptions {
        viewport: ViewportBuilder::default()
            .with_inner_size(inner_size)
            .with_min_inner_size([900.0, 560.0])
            // The top bar is the title bar (drag, min/max/close); edges resize
            // through `resize_edges`.
            .with_decorations(false),
        ..Default::default()
    };
    eframe::run_native(
        APP_TITLE,
        options,
        Box::new(move |creation| {
            install_cjk_font(&creation.egui_ctx);
            theme::apply(&creation.egui_ctx);
            Ok(Box::new(WorkflowApp::new(initial_paths)))
        }),
    )
}

/// System font used as a CJK fallback so zh-cn text renders. Not embedded in the
/// binary (licensing + size); loaded from disk at startup.
const CJK_FONT_PATH: &str = r"C:\Windows\Fonts\msyh.ttc";

/// Register a CJK fallback font so Simplified Chinese glyphs render. Loaded
/// unconditionally (it only adds fallback glyphs; English is unaffected). A
/// missing/unreadable font file is a graceful no-op — never a panic.
fn install_cjk_font(context: &egui::Context) {
    let mut fonts = load_cjk_fonts(Path::new(CJK_FONT_PATH)).unwrap_or_default();
    // Redesign: Segoe UI as the primary UI face (same disk-load policy as the CJK
    // font). egui's bundled fonts stay behind it for symbols/emoji, CJK last.
    if let Ok(data) = fs::read(UI_FONT_PATH) {
        fonts.font_data.insert(
            "ui_font".to_owned(),
            std::sync::Arc::new(egui::FontData::from_owned(data)),
        );
        fonts
            .families
            .entry(egui::FontFamily::Proportional)
            .or_default()
            .insert(0, "ui_font".to_owned());
    }
    context.set_fonts(fonts);
}

/// Primary UI font, loaded from disk like the CJK fallback (missing = egui default).
const UI_FONT_PATH: &str = r"C:\Windows\Fonts\segoeui.ttf";

/// Build `FontDefinitions` with `path` appended as a fallback on both the
/// proportional and monospace families. Returns `None` when the file cannot be
/// read, so the caller keeps egui's defaults. Structured this way so the
/// fallback path is unit-testable with a bogus path (never panics).
fn load_cjk_fonts(path: &Path) -> Option<egui::FontDefinitions> {
    let data = fs::read(path).ok()?;
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "cjk_fallback".to_owned(),
        std::sync::Arc::new(egui::FontData::from_owned(data)),
    );
    for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
        fonts
            .families
            .entry(family)
            .or_default()
            .push("cjk_fallback".to_owned());
    }
    Some(fonts)
}

/// crash.log lives next to the executable so a windowed build (no console) still
/// leaves a trace when it aborts or panics.
fn crash_log_path() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .map(|exe| exe.with_file_name("crash.log"))
}

/// Install a panic hook that appends a timestamped panic message + backtrace to
/// crash.log, then chains to the default hook. Caught batch panics are logged
/// too. Running out of memory aborts without a panic, so the allocator's
/// failure hook records that case.
fn install_crash_logger() {
    texproc::alloc_guard::set_failure_hook(|bytes| {
        append_crash_log(&format!(
            "out of memory: an allocation of {bytes} bytes still failed after waiting; the program will now abort"
        ));
    });
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let backtrace = std::backtrace::Backtrace::force_capture();
        append_crash_log(&format!("{info}\n{backtrace}"));
        previous(info);
    }));
}

/// Append one timestamped record to crash.log. Kept separate from the hook so it
/// can be unit-tested without triggering a real panic.
fn append_crash_log(message: &str) {
    if let Some(path) = crash_log_path() {
        append_crash_log_to(&path, message);
    }
}

fn append_crash_log_to(path: &Path, message: &str) {
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|since| since.as_secs())
        .unwrap_or(0);
    let record = format!("[epoch {seconds}] {message}\n\n");
    use std::io::Write;
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = file.write_all(record.as_bytes());
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WorkflowTab {
    Textures,
    Model,
}

#[derive(Default)]
struct TextureState {
    roots: Vec<PathBuf>,
    files: Vec<PathBuf>,
    document: Option<ReviewDocument>,
    scan_receiver: Option<Receiver<ScanEvent>>,
    /// Multi-selection into `files` (click / Ctrl+click / Shift+click).
    selected_files: BTreeSet<usize>,
    /// Anchor for Shift-range selection.
    selection_anchor: Option<usize>,
    selected_group: Option<usize>,
    group_search: String,
    review_only: bool,
    /// Set when a scan was triggered by auto-ingesting an FBX's textures, so the
    /// scan-complete status can honestly report the FBX import.
    pending_fbx_import: Option<(usize, usize)>,
    /// Overrides the scan-complete status line for one scan (Remove Selected /
    /// Add Related), so their message survives the regroup that follows.
    pending_import_status: Option<String>,
    /// Group keys that had unknowns at scan time — lets the Unassigned column
    /// show "✓ Assigned" (all resolved) versus "—" (never had unknowns).
    ever_unknown: BTreeSet<String>,
    /// T-019 node window for one group (opened from the group drawer).
    patch_window: Option<PatchWindow>,
    /// Imported-texture row to scroll into view on the next frame.
    scroll_to_file: Option<usize>,
    /// Thumbnails of the expanded group's textures (drawer).
    thumbs: BTreeMap<PathBuf, Thumb>,
    /// Rename field of the expanded group: (group key, edited name).
    rename: Option<(String, String)>,
}

/// One drawer thumbnail: still decoding, ready, or failed.
enum Thumb {
    Loading(Receiver<PreviewEvent>),
    Ready(TextureHandle),
    Failed,
}

#[derive(Default)]
struct PreviewState {
    receiver: Option<Receiver<PreviewEvent>>,
    requested_path: Option<PathBuf>,
    loaded_path: Option<PathBuf>,
    texture: Option<TextureHandle>,
    dimensions: Option<(u32, u32)>,
    source_type: String,
    error: Option<String>,
}

struct ProcessState {
    job: ProcessJob,
    completed: usize,
    total: usize,
    current_group: String,
    written: usize,
    group_names: Vec<String>,
    completed_groups: BTreeSet<String>,
    dds_active: bool,
    dds_completed: usize,
    dds_total: usize,
    dds_current: String,
    dds_workers: usize,
}

struct ProcessSummary {
    written: usize,
    groups: usize,
    cancelled: bool,
    elapsed_seconds: f64,
    output_directory: PathBuf,
    dds: Option<DdsSummary>,
    /// Groups that errored or panicked during the batch (batch continued).
    failed: Vec<FailedGroup>,
    texture_failures: Vec<String>,
}

/// One line in the status-bar diagnostics popover.
struct DiagItem {
    severity: &'static str,
    title: String,
    message: String,
}

/// One imported FBX in the model list. All per-model state lives here so
/// switching the selected model never leaks edits (physicalize, axis overrides)
/// between models.
struct ModelEntry {
    review: ModelReview,
    physicalize_overrides: BTreeMap<String, String>,
    conversion: ConversionSettings,
    selected_material: Option<usize>,
    selected_materials: BTreeSet<usize>,
    material_selection_anchor: Option<usize>,
    bulk_physicalize: String,
    /// Meshless non-root scene nodes (RC helper/anchor nodes).
    helper_nodes: usize,
    /// Lowercased absolute paths of textures ingested from this FBX — the origin
    /// set that "Export associated textures with model" processes for this model.
    fbx_ingested: BTreeSet<String>,
}

#[derive(Default)]
struct ModelState {
    /// Pending FBX loads (multi-select import loads N files at once).
    load_receivers: Vec<Receiver<ModelEvent>>,
    entries: Vec<ModelEntry>,
    /// Multi-selection into `entries`; exactly one selection drives the center.
    selected: BTreeSet<usize>,
    selection_anchor: Option<usize>,
    // Single-model export (Export CE Model on the selected model).
    export_receiver: Option<Receiver<ModelExportEvent>>,
    export_summary: Option<String>,
    export_modal_open: bool,
    export_stage: String,
    export_cgf: Option<PathBuf>,
    rc_missing_warning: bool,
    // Batch export (Export All).
    batch: Option<BatchState>,
}

/// Export All progress/summary state.
struct BatchState {
    receiver: Receiver<BatchExportEvent>,
    cancel: Arc<AtomicBool>,
    total: usize,
    current: usize,
    current_name: String,
    stage: String,
    /// `Some` while the texture stage (before the first model) is running.
    texture_fraction: Option<f32>,
    succeeded: Vec<String>,
    failed: Vec<(String, String)>,
    done: bool,
    modal_open: bool,
}

/// Conversion Settings panel state (R9 item 2), Sandbox-mirror. Unit/Scale come
/// from prefs and persist; Forward/Up re-detect per loaded FBX and never persist.
#[derive(Default)]
struct ConversionSettings {
    /// RC `forward_up_axes` token as auto-detected from the FBX (for the
    /// "Detected: …" caption and override highlight).
    detected_forward: String,
    detected_up: String,
    forward: String,
    up: String,
    merge_all_nodes: bool,
    scene_origin: bool,
}

struct WorkflowApp {
    tab: WorkflowTab,
    preferences: AppPreferences,
    settings: TextureSettings,
    texture: TextureState,
    preview: PreviewState,
    process: Option<ProcessState>,
    process_summary: Option<ProcessSummary>,
    process_modal_open: bool,
    show_diagnostics: bool,
    /// Settings window (set-once options: language, folders, CE export, RC).
    show_settings: bool,
    /// Whether the first-frame "window larger than monitor" check ran.
    fitted_to_monitor: bool,
    /// One-shot open/close request for the Advanced section (screenshot hook).
    force_advanced_open: Option<bool>,
    /// Test hook: `TEXPROC_GUI_SCREENSHOT=<png>` saves one frame once loading
    /// settles, then closes the window (verification without a visible desktop).
    screenshot: Option<ScreenshotHook>,
    model: ModelState,
    status: String,
}

impl WorkflowApp {
    fn new(initial_paths: Vec<PathBuf>) -> Self {
        let preferences = AppPreferences::load();
        let settings = load_texture_settings(Path::new(&preferences.settings_path))
            .unwrap_or_else(|_| TextureSettings::default());
        let mut app = Self {
            tab: WorkflowTab::Textures,
            preferences,
            settings,
            texture: TextureState::default(),
            preview: PreviewState::default(),
            process: None,
            process_summary: None,
            process_modal_open: false,
            show_diagnostics: false,
            show_settings: false,
            fitted_to_monitor: false,
            force_advanced_open: None,
            screenshot: ScreenshotHook::from_env(),
            model: ModelState::default(),
            status: String::new(),
        };
        app.status = app.t().status_ready.to_owned();
        if !initial_paths.is_empty() {
            app.receive_paths(initial_paths);
        }
        app
    }

    /// The active language's string table. `&'static` — never borrows `self`, so
    /// it can be called and held while `self` is mutated in the same statement.
    fn t(&self) -> &'static Strings {
        Language::from_code(&self.preferences.language).strings()
    }

    fn receive_paths(&mut self, paths: Vec<PathBuf>) {
        let mut texture_paths = Vec::new();
        let mut fbx_paths = Vec::new();
        for path in paths {
            if is_fbx(&path) {
                fbx_paths.push(path);
            } else {
                texture_paths.push(path);
            }
        }
        if !fbx_paths.is_empty() {
            self.load_model_files(fbx_paths);
        }
        if !texture_paths.is_empty() {
            self.add_texture_roots(texture_paths);
        }
    }

    fn add_texture_roots(&mut self, roots: Vec<PathBuf>) {
        let mut seen = self
            .texture
            .roots
            .iter()
            .map(|path| path.to_string_lossy().to_lowercase())
            .collect::<BTreeSet<_>>();
        for root in roots {
            if root.exists() && seen.insert(root.to_string_lossy().to_lowercase()) {
                self.texture.roots.push(root);
            }
        }
        if self.texture.roots.is_empty() {
            self.status = self.t().no_texture_files_found.to_owned();
            return;
        }
        self.tab = WorkflowTab::Textures;
        self.texture.scan_receiver = Some(worker::start_scan(self.texture.roots.clone()));
        self.status = self.t().scanning_grouping.to_owned();
    }

    fn clear_textures(&mut self) {
        self.texture = TextureState::default();
        self.preview = PreviewState::default();
        self.process_summary = None;
        self.status = self.t().cleared_textures.to_owned();
    }

    /// Start loading one or more FBX files; each completes into its own model-list
    /// entry (batch import). Existing entries are kept.
    fn load_model_files(&mut self, paths: Vec<PathBuf>) {
        let mut started = 0;
        for path in paths {
            if !path.is_file() {
                self.status = fill(self.t().fbx_not_exist, &[&path.display().to_string()]);
                continue;
            }
            self.preferences.model_path = path.to_string_lossy().into_owned();
            self.model
                .load_receivers
                .push(worker::start_model_load(path));
            started += 1;
        }
        if started == 0 {
            return;
        }
        self.tab = WorkflowTab::Model;
        self.status = fill(self.t().loading_fbx, &[&started.to_string()]);
        self.save_preferences();
    }

    /// Index of the single selected model, or `None` when 0 or >1 are selected.
    fn selected_entry_index(&self) -> Option<usize> {
        (self.model.selected.len() == 1)
            .then(|| self.model.selected.iter().next().copied())
            .flatten()
    }

    fn clear_models(&mut self) {
        self.model.entries.clear();
        self.model.selected.clear();
        self.model.selection_anchor = None;
        self.status = self.t().cleared_models.to_owned();
    }

    /// Multi-select removal from the model list, mirroring Remove Selected on the
    /// texture list. Selection indices become stale after removal, so clear them.
    fn remove_selected_models(&mut self) {
        if self.model.selected.is_empty() {
            return;
        }
        let selected = std::mem::take(&mut self.model.selected);
        let removed = selected.len();
        let mut index = 0;
        self.model.entries.retain(|_| {
            let keep = !selected.contains(&index);
            index += 1;
            keep
        });
        self.model.selection_anchor = None;
        self.status = fill(self.t().removed_models, &[&removed.to_string()]);
    }

    fn request_preview(&mut self, path: PathBuf, source_type: impl Into<String>) {
        if self.preview.requested_path.as_ref() == Some(&path)
            || self.preview.loaded_path.as_ref() == Some(&path)
        {
            return;
        }
        self.preview = PreviewState {
            receiver: Some(worker::start_preview(path.clone())),
            requested_path: Some(path),
            source_type: source_type.into(),
            ..PreviewState::default()
        };
    }

    fn start_texture_process(&mut self) {
        let Some(document) = &self.texture.document else {
            self.status = self.t().no_textures_ready.to_owned();
            return;
        };
        let output = PathBuf::from(self.preferences.texture_output_directory.trim());
        if output.as_os_str().is_empty() {
            self.status = self.t().set_texture_output_first.to_owned();
            return;
        }
        if let Err(error) = fs::create_dir_all(&output) {
            self.status = fill(self.t().create_texture_output_fail, &[&error.to_string()]);
            return;
        }

        let scan = document.scan().clone();
        let total = scan.groups.len();
        let group_names = scan
            .groups
            .iter()
            .map(|group| group.base_name.clone())
            .collect();
        let rc_exe = self
            .preferences
            .generate_dds
            .then(|| resolve_rc_path(&self.preferences.rc_path).path)
            .flatten();
        self.process = Some(ProcessState {
            job: worker::start_process(
                scan,
                self.settings.clone(),
                output,
                rc_exe,
                self.preferences.delete_tif_after_dds,
            ),
            completed: 0,
            total,
            current_group: "Preparing".to_owned(),
            written: 0,
            group_names,
            completed_groups: BTreeSet::new(),
            dds_active: false,
            dds_completed: 0,
            dds_total: 0,
            dds_current: String::new(),
            dds_workers: 0,
        });
        self.process_summary = None;
        self.process_modal_open = true;
        self.status = fill(self.t().processing_n_groups, &[&total.to_string()]);
    }

    /// Build the export job for one model-list entry, shared by single Export CE
    /// Model and batch Export All. Errors on illegal (parallel) axes so a bad
    /// model can't be sent to RC.
    fn build_model_job(&self, entry_index: usize) -> Result<ModelJob, String> {
        let entry = &self.model.entries[entry_index];
        let name = entry_name(entry);
        if axes_parallel(&entry.conversion.forward, &entry.conversion.up) {
            return Err(fill(self.t().job_axes_error, &[&name]));
        }
        let conversion = converter::request::ConversionOverrides {
            unit_size: Some(self.preferences.conversion_unit.clone()),
            scale: Some(self.preferences.conversion_scale),
            forward_up_axes: Some(compose_forward_up(
                &entry.conversion.forward,
                &entry.conversion.up,
            )),
            merge_all_nodes: Some(entry.conversion.merge_all_nodes),
            scene_origin: Some(entry.conversion.scene_origin),
        };
        // Item 4: when enabled, process this model's FBX-ingested texture groups
        // into the texture output directory and point MTL resolution there.
        let (associated, texture_dir) = if self.preferences.export_associated_textures {
            match self.build_associated_textures(entry_index)? {
                Some(associated) => {
                    let dir = Some(associated.output_dir.clone());
                    (Some(associated), dir)
                }
                None => (
                    None,
                    optional_path(&self.preferences.texture_output_directory),
                ),
            }
        } else {
            (
                None,
                optional_path(&self.preferences.texture_output_directory),
            )
        };
        Ok(ModelJob {
            name,
            input: entry.review.path.clone(),
            manifest: optional_path(&self.preferences.manifest_path),
            overrides: optional_path(&self.preferences.overrides_path),
            texture_dir,
            physicalize_overrides: entry.physicalize_overrides.clone(),
            conversion,
            associated,
        })
    }

    fn start_model_export(&mut self) {
        let Some(index) = self.selected_entry_index() else {
            self.status = self.t().select_single_export.to_owned();
            return;
        };
        let output = PathBuf::from(self.preferences.model_output_directory.trim());
        if output.as_os_str().is_empty() {
            self.status = self.t().set_model_output_first.to_owned();
            return;
        }
        if let Err(error) = fs::create_dir_all(&output) {
            self.status = fill(self.t().create_model_output_fail, &[&error.to_string()]);
            return;
        }
        let job = match self.build_model_job(index) {
            Ok(job) => job,
            Err(error) => {
                self.status = error;
                return;
            }
        };
        if self.preferences.export_associated_textures && job.associated.is_none() {
            self.status = self.t().no_ingested_export_model_only.to_owned();
        }
        let rc_resolution = resolve_rc_path(&self.preferences.rc_path);
        self.model.rc_missing_warning = rc_resolution.path.is_none();
        self.model.export_receiver = Some(worker::start_model_export(
            job,
            rc_resolution.path,
            output,
            self.preferences.delete_request_json,
        ));
        self.model.export_summary = None;
        self.model.export_cgf = None;
        self.model.export_modal_open = true;
        self.model.export_stage = self.t().preparing_export.to_owned();
        self.status = self.t().exporting_intermediates.to_owned();
    }

    /// Export All Models: every loaded model, sequentially in one worker. With
    /// "export textures with model" on, the models' material texture groups are
    /// processed first, each group once even when several models share it.
    fn start_batch_export(&mut self) {
        if self.model.entries.is_empty() {
            self.status = self.t().load_fbx_first.to_owned();
            return;
        }
        let output = PathBuf::from(self.preferences.model_output_directory.trim());
        if output.as_os_str().is_empty() {
            self.status = self.t().set_model_output_first.to_owned();
            return;
        }
        if let Err(error) = fs::create_dir_all(&output) {
            self.status = fill(self.t().create_model_output_fail, &[&error.to_string()]);
            return;
        }
        // Texture stage: the groups holding any texture a loaded model's
        // materials reference (the same per-model rule as Export CE Model).
        let groups = match &self.texture.document {
            Some(document) if self.preferences.export_associated_textures => document
                .scan()
                .groups
                .iter()
                .filter(|group| {
                    !group.slots.is_empty()
                        && self
                            .model
                            .entries
                            .iter()
                            .any(|entry| group_contains_ingested(group, &entry.fbx_ingested))
                })
                .cloned()
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        };
        let textures = match groups.is_empty() {
            false => {
                let output_dir = PathBuf::from(self.preferences.texture_output_directory.trim());
                if output_dir.as_os_str().is_empty() {
                    self.status = self.t().set_texture_output_first.to_owned();
                    return;
                }
                if let Err(error) = fs::create_dir_all(&output_dir) {
                    self.status = fill(self.t().create_texture_output_fail, &[&error.to_string()]);
                    return;
                }
                Some(worker::AssociatedTextures {
                    scan: ScanResult {
                        version: 1,
                        groups,
                        diagnostics: Vec::new(),
                    },
                    settings: self.settings.clone(),
                    output_dir,
                    generate_dds: self.preferences.generate_dds,
                    delete_tif: self.preferences.delete_tif_after_dds,
                })
            }
            true => None,
        };
        let mut jobs = Vec::with_capacity(self.model.entries.len());
        for index in 0..self.model.entries.len() {
            match self.build_model_job(index) {
                Ok(mut job) => {
                    // The texture stage above already covers every model's
                    // groups, so a model must not process its own a second time.
                    job.associated = None;
                    job.texture_dir = optional_path(&self.preferences.texture_output_directory);
                    jobs.push(job);
                }
                Err(error) => {
                    self.status = error;
                    return;
                }
            }
        }
        let total = jobs.len();
        let rc_resolution = resolve_rc_path(&self.preferences.rc_path);
        self.model.rc_missing_warning = rc_resolution.path.is_none();
        let job = worker::start_batch_export(
            textures,
            jobs,
            rc_resolution.path,
            output,
            self.preferences.delete_request_json,
        );
        self.model.batch = Some(BatchState {
            receiver: job.receiver,
            cancel: job.cancel,
            total,
            current: 0,
            current_name: String::new(),
            stage: self.t().preparing.to_owned(),
            texture_fraction: None,
            succeeded: Vec::new(),
            failed: Vec::new(),
            done: false,
            modal_open: true,
        });
        self.status = fill(self.t().exporting_n_models, &[&total.to_string()]);
    }

    /// Build the associated-texture set for item 4: the current groups that
    /// contain at least one file ingested from this model's FBX (and have
    /// processable slots). `Ok(None)` means there is nothing to process.
    fn build_associated_textures(
        &self,
        entry_index: usize,
    ) -> Result<Option<worker::AssociatedTextures>, String> {
        let Some(document) = &self.texture.document else {
            return Ok(None);
        };
        let ingested = &self.model.entries[entry_index].fbx_ingested;
        if ingested.is_empty() {
            return Ok(None);
        }
        let groups = document
            .scan()
            .groups
            .iter()
            .filter(|group| !group.slots.is_empty() && group_contains_ingested(group, ingested))
            .cloned()
            .collect::<Vec<_>>();
        if groups.is_empty() {
            return Ok(None);
        }
        let output_dir = PathBuf::from(self.preferences.texture_output_directory.trim());
        if output_dir.as_os_str().is_empty() {
            return Err(self.t().set_texture_output_before_assoc.to_owned());
        }
        fs::create_dir_all(&output_dir)
            .map_err(|error| fill(self.t().create_texture_output_fail, &[&error.to_string()]))?;
        Ok(Some(worker::AssociatedTextures {
            scan: ScanResult {
                version: 1,
                groups,
                diagnostics: Vec::new(),
            },
            settings: self.settings.clone(),
            output_dir,
            generate_dds: self.preferences.generate_dds,
            delete_tif: self.preferences.delete_tif_after_dds,
        }))
    }

    /// Apply a click on an imported-texture row to the multi-selection.
    fn apply_selection_click(&mut self, index: usize, ctrl: bool, shift: bool) {
        apply_click_selection(
            &mut self.texture.selected_files,
            &mut self.texture.selection_anchor,
            index,
            ctrl,
            shift,
        );
    }

    /// Multi-select: remove the selected imported textures and regroup. Roots are
    /// flattened to the surviving file paths so folder inputs cannot re-add the
    /// removed files on the next scan.
    fn remove_selected_textures(&mut self) {
        if self.texture.selected_files.is_empty() {
            return;
        }
        let removed = self.texture.selected_files.len();
        let remaining = self
            .texture
            .files
            .iter()
            .enumerate()
            .filter(|(index, _)| !self.texture.selected_files.contains(index))
            .map(|(_, path)| path.clone())
            .collect::<Vec<_>>();
        if remaining.is_empty() {
            self.clear_textures();
            self.status = fill(self.t().removed_textures_empty, &[&removed.to_string()]);
            return;
        }
        self.texture.roots = remaining;
        self.texture.selected_files.clear();
        self.texture.selection_anchor = None;
        self.texture.pending_import_status =
            Some(fill(self.t().removed_textures, &[&removed.to_string()]));
        self.texture.scan_receiver = Some(worker::start_scan(self.texture.roots.clone()));
        self.status = self.t().regrouping.to_owned();
    }

    /// Add Related: for the selected texture(s), pull in sibling textures of the
    /// same group from disk. Each unique directory is read exactly once and
    /// candidates are matched by filename only — no image decode at candidate
    /// stage (owner's performance red line).
    fn add_related_textures(&mut self) {
        let selected = self
            .texture
            .selected_files
            .iter()
            .filter_map(|&index| self.texture.files.get(index).cloned())
            .collect::<Vec<_>>();
        self.add_related_for(selected);
    }

    /// The not-yet-imported sibling maps (same folder, same base name) of
    /// `selected`, plus how many folders were listed. Filenames only.
    fn find_related(&self, selected: &[PathBuf], suffixes: &SuffixTable) -> (Vec<PathBuf>, usize) {
        let wanted = texproc_gui::related_wanted_bases(selected, suffixes);
        let already = self
            .texture
            .files
            .iter()
            .chain(selected)
            .map(|path| path.to_string_lossy().to_lowercase())
            .collect::<BTreeSet<_>>();
        let mut to_add = Vec::new();
        let mut dirs_scanned = 0;
        for (directory, bases) in &wanted {
            let Ok(entries) = fs::read_dir(directory) else {
                continue;
            };
            dirs_scanned += 1;
            let filenames = entries
                .filter_map(|entry| entry.ok())
                .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
                .collect::<Vec<_>>();
            to_add.extend(texproc_gui::related_matches_in_dir(
                directory, &filenames, bases, &already, suffixes,
            ));
        }
        (to_add, dirs_scanned)
    }

    /// Add Related for explicit textures (the import-list selection, or every
    /// texture of a group from its drawer).
    fn add_related_for(&mut self, selected: Vec<PathBuf>) {
        if selected.is_empty() {
            self.status = self.t().select_textures_first.to_owned();
            return;
        }
        let suffixes = match SuffixTable::embedded() {
            Ok(value) => value,
            Err(error) => {
                self.status = error.to_string();
                return;
            }
        };
        let (to_add, dirs_scanned) = self.find_related(&selected, &suffixes);
        let added = to_add.len();
        if added == 0 {
            self.status = fill(self.t().no_related_found, &[&dirs_scanned.to_string()]);
            return;
        }
        self.texture.pending_import_status = Some(fill(
            self.t().added_related,
            &[&added.to_string(), &dirs_scanned.to_string()],
        ));
        self.add_texture_roots(to_add);
    }

    /// Pull referenced + embedded textures out of the loaded FBX and feed them
    /// into the texture groups. Shared by automatic ingestion on FBX load and
    /// the manual re-send button. Keeps the caller's tab; the scan-complete
    /// status honestly reports the FBX import via `pending_fbx_import`.
    fn ingest_entry_textures(&mut self, entry_index: usize) {
        let ingest = {
            let review = &self.model.entries[entry_index].review;
            extract_model_texture_paths(review)
        };
        match ingest {
            Ok(ingest) if ingest.paths.is_empty() => {
                self.status = self.t().no_textures_in_fbx.to_owned();
            }
            Ok(mut ingest) => {
                // An FBX usually references only some maps of a material
                // (base colour, normal, roughness). Bring in the rest of each
                // material's texture group — metallic, AO, height… — so the
                // group is complete without a manual Add Related.
                if let Ok(suffixes) = SuffixTable::embedded() {
                    let (related, _) = self.find_related(&ingest.paths, &suffixes);
                    ingest.paths.extend(related);
                }
                let tab = self.tab;
                self.texture.pending_fbx_import = Some((ingest.paths.len(), ingest.embedded));
                // Record ingestion origin (on this model's entry) so "Export
                // associated textures with model" can pick out exactly its groups.
                self.model.entries[entry_index].fbx_ingested.extend(
                    ingest.paths.iter().map(|path| ingested_path_key(path)),
                );
                self.add_texture_roots(ingest.paths);
                self.tab = tab;
            }
            Err(error) => {
                self.status = error;
            }
        }
    }

    fn poll_workers(&mut self, context: &egui::Context) {
        self.poll_scan();
        self.poll_preview(context);
        self.poll_process();
        self.poll_model();
        self.poll_model_export();
        self.poll_batch_export();
        if self.texture.scan_receiver.is_some()
            || self.preview.receiver.is_some()
            || self.process.is_some()
            || !self.model.load_receivers.is_empty()
            || self.model.export_receiver.is_some()
            || self.model.batch.as_ref().is_some_and(|batch| !batch.done)
        {
            context.request_repaint_after(Duration::from_millis(80));
        }
    }

    fn poll_scan(&mut self) {
        let event =
            self.texture
                .scan_receiver
                .as_ref()
                .and_then(|receiver| match receiver.try_recv() {
                    Ok(event) => Some(event),
                    Err(TryRecvError::Empty) => None,
                    Err(TryRecvError::Disconnected) => {
                        Some(ScanEvent::Failed(self.t().scan_worker_stopped.to_owned()))
                    }
                });
        let Some(event) = event else {
            return;
        };
        self.texture.scan_receiver = None;
        match event {
            ScanEvent::Completed { scan, input_files } => {
                let groups = scan.groups.len();
                let unknown = scan
                    .groups
                    .iter()
                    .map(|group| group.unknown.len())
                    .sum::<usize>();
                self.texture.files = input_files;
                // File indices changed; drop any stale multi-selection.
                self.texture.selected_files.clear();
                self.texture.selection_anchor = None;
                self.texture.ever_unknown = scan
                    .groups
                    .iter()
                    .filter(|group| !group.unknown.is_empty())
                    .map(|group| group.key.clone())
                    .collect();
                let selected_group = scan
                    .groups
                    .iter()
                    .position(|group| !group.unknown.is_empty())
                    .or((groups > 0).then_some(0));
                self.texture.selected_group = selected_group;
                let preview_request = selected_group
                    .and_then(|index| first_group_entry(&scan.groups[index]))
                    .map(|entry| (PathBuf::from(&entry.path), entry.source_type.clone()));
                self.texture.review_only = unknown > 0;
                // T-019: per-group patches survive a re-scan, matched by group key.
                let carried_routing = self
                    .texture
                    .document
                    .as_ref()
                    .map(ReviewDocument::routing_by_key)
                    .unwrap_or_default();
                // Group renames survive a re-scan the same way.
                let carried_names = self
                    .texture
                    .document
                    .as_ref()
                    .map(ReviewDocument::names_by_key)
                    .unwrap_or_default();
                self.texture.document = ReviewDocument::from_scan(PathBuf::new(), scan)
                    .map_or_else(
                        |error| {
                            self.status = error;
                            None
                        },
                        |mut document| {
                            document.restore_routing(&carried_routing);
                            document.restore_names(&carried_names);
                            Some(document)
                        },
                    );
                self.status = if let Some(message) = self.texture.pending_import_status.take() {
                    message
                } else if let Some((count, embedded)) = self.texture.pending_fbx_import.take() {
                    fill(
                        self.t().imported_from_fbx,
                        &[
                            &count.to_string(),
                            &embedded.to_string(),
                            &groups.to_string(),
                            &unknown.to_string(),
                        ],
                    )
                } else {
                    fill(
                        self.t().imported_textures_status,
                        &[
                            &self.texture.files.len().to_string(),
                            &groups.to_string(),
                            &unknown.to_string(),
                        ],
                    )
                };
                if let Some((path, source_type)) = preview_request {
                    self.request_preview(path, source_type);
                }
            }
            ScanEvent::Failed(error) => {
                self.status = fill(self.t().scan_failed, &[&error]);
            }
        }
    }

    /// Collect finished drawer thumbnails (decoded on worker threads).
    fn poll_thumbs(&mut self, context: &egui::Context) {
        let mut pending = false;
        for (path, thumb) in self.texture.thumbs.iter_mut() {
            let Thumb::Loading(receiver) = thumb else {
                continue;
            };
            match receiver.try_recv() {
                Ok(PreviewEvent::Completed(image)) => {
                    let name = format!("thumb:{}", path.display());
                    *thumb = Thumb::Ready(context.load_texture(name, image.color, egui::TextureOptions::LINEAR));
                }
                Ok(PreviewEvent::Failed { .. }) | Err(TryRecvError::Disconnected) => *thumb = Thumb::Failed,
                Err(TryRecvError::Empty) => pending = true,
            }
        }
        if pending {
            context.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn poll_preview(&mut self, context: &egui::Context) {
        let event = self
            .preview
            .receiver
            .as_ref()
            .and_then(|receiver| receiver.try_recv().ok());
        let Some(event) = event else {
            return;
        };
        self.preview.receiver = None;
        match event {
            PreviewEvent::Completed(image)
                if self.preview.requested_path.as_ref() == Some(&image.path) =>
            {
                self.preview.texture = Some(context.load_texture(
                    "texture_preview",
                    image.color,
                    egui::TextureOptions::LINEAR,
                ));
                self.preview.loaded_path = Some(image.path);
                self.preview.dimensions = Some((image.width, image.height));
                self.preview.error = None;
            }
            PreviewEvent::Failed { path, error }
                if self.preview.requested_path.as_ref() == Some(&path) =>
            {
                self.preview.error = Some(error);
                self.preview.loaded_path = Some(path);
            }
            _ => {}
        }
    }

    fn poll_process(&mut self) {
        // Captured before the &mut self.process borrow below (t() needs &self).
        let strings = self.t();
        let Some(process) = &mut self.process else {
            return;
        };
        let mut finished = None;
        let mut worker_note = None;
        loop {
            match process.job.receiver.try_recv() {
                Ok(ProcessEvent::Progress {
                    completed,
                    total,
                    group,
                    written,
                }) => {
                    process.completed = completed;
                    process.total = total;
                    process.completed_groups.insert(group.clone());
                    process.current_group = group;
                    process.written += written;
                }
                Ok(ProcessEvent::DdsProgress {
                    completed,
                    total,
                    name,
                }) => {
                    process.dds_active = true;
                    process.dds_completed = completed;
                    process.dds_total = total;
                    process.dds_current = name;
                }
                Ok(ProcessEvent::DdsWorkers { from, to }) => {
                    process.dds_workers = to;
                    if from > 0 {
                        worker_note =
                            Some(fill(strings.rc_workers_note, &[&from.to_string(), &to.to_string()]));
                    }
                }
                Ok(ProcessEvent::Finished(result)) => {
                    finished = Some(result);
                    break;
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    finished = Some(Err(strings.process_worker_stopped.to_owned()));
                    break;
                }
            }
        }
        if let Some(note) = worker_note {
            self.status = note;
        }
        let Some(result) = finished else {
            return;
        };
        let output = PathBuf::from(&self.preferences.texture_output_directory);
        match result {
            Ok(complete) => {
                let report = complete.report;
                let dds = complete.dds;
                let written: usize = report.groups.iter().map(|group| group.written.len()).sum();
                let dds_note = dds.as_ref().map_or_else(String::new, |dds| {
                    let mut trajectory = dds
                        .n_trajectory
                        .iter()
                        .map(usize::to_string)
                        .collect::<Vec<_>>()
                        .join("→");
                    if let Some(mode) = dds.batch_mode {
                        trajectory = format!("{mode} batch, {trajectory}");
                    }
                    fill(
                        strings.dds_status_note,
                        &[&dds.succeeded.to_string(), &dds.total.to_string(), &trajectory],
                    )
                });
                let failed = report.failed.clone();
                let texture_failures = report.groups.iter().flat_map(|group| {
                    group.failures.iter().map(|failure| format!("{}: {failure}", group.base_name))
                }).collect::<Vec<_>>();
                let mut failed_note = if failed.is_empty() {
                    String::new()
                } else {
                    fill(strings.status_failed_note, &[&failed.len().to_string()])
                };
                if !texture_failures.is_empty() {
                    failed_note.push_str(&fill(strings.texture_failures_note, &[&texture_failures.len().to_string()]));
                }
                let budget_mb = report.memory_budget_bytes / (1024 * 1024);
                self.status = if report.cancelled {
                    fill(
                        strings.processing_cancelled_status,
                        &[&report.groups.len().to_string()],
                    )
                } else {
                    fill(
                        strings.processing_complete_status,
                        &[
                            &report.groups.len().to_string(),
                            &written.to_string(),
                            &dds_note,
                            &failed_note,
                            &budget_mb.to_string(),
                            &report.waves.to_string(),
                        ],
                    )
                };
                self.process_summary = Some(ProcessSummary {
                    written,
                    groups: report.groups.len(),
                    cancelled: report.cancelled,
                    elapsed_seconds: report.elapsed_seconds,
                    output_directory: output,
                    dds,
                    failed,
                    texture_failures,
                });
            }
            Err(error) => {
                self.status = fill(strings.processing_failed, &[&error]);
            }
        }
        self.process = None;
    }

    fn poll_model(&mut self) {
        if self.model.load_receivers.is_empty() {
            return;
        }
        // Drain any loads that finished this frame; keep the rest pending.
        let mut pending = Vec::new();
        let mut completed = Vec::new();
        for receiver in std::mem::take(&mut self.model.load_receivers) {
            match receiver.try_recv() {
                Ok(event) => completed.push(event),
                Err(TryRecvError::Empty) => pending.push(receiver),
                Err(TryRecvError::Disconnected) => {}
            }
        }
        self.model.load_receivers = pending;
        for event in completed {
            match event {
                ModelEvent::Completed(review) => self.add_model_entry(*review),
                ModelEvent::Failed(error) => {
                    self.status = fill(self.t().fbx_load_failed, &[&error]);
                }
            }
        }
    }

    /// Push a freshly loaded model into the list, running the per-file behaviors:
    /// physicalize seed "no" (R8), Forward/Up detection (R9), helper-node count,
    /// then auto-ingest its textures (R3).
    fn add_model_entry(&mut self, review: ModelReview) {
        let materials = review.material_slots.len();
        let references = review
            .model
            .materials
            .iter()
            .map(|material| material.textures.len())
            .sum::<usize>();
        // Seed explicit "no" physicalize for every material (item 1 default). A
        // configured manifest still wins, so only seed when no manifest is loaded.
        let physicalize_overrides = if self.preferences.manifest_path.trim().is_empty() {
            seed_default_physicalize(review.material_slots.iter().map(|s| s.name.as_str()))
        } else {
            BTreeMap::new()
        };
        // Re-detect Forward/Up per FBX (never persisted).
        let (forward, up) = parse_forward_up(&review.model.axes.forward_up_axes)
            .unwrap_or_else(|| ("-Z".to_owned(), "+Y".to_owned()));
        let conversion = ConversionSettings {
            detected_forward: forward.clone(),
            detected_up: up.clone(),
            forward,
            up,
            merge_all_nodes: false,
            scene_origin: false,
        };
        let helper_nodes = helper_node_count(&review.model);
        let index = self.model.entries.len();
        self.model.entries.push(ModelEntry {
            review,
            physicalize_overrides,
            conversion,
            selected_material: (materials > 0).then_some(0),
            selected_materials: BTreeSet::new(),
            material_selection_anchor: None,
            bulk_physicalize: DEFAULT_PHYSICALIZE.to_owned(),
            helper_nodes,
            fbx_ingested: BTreeSet::new(),
        });
        // Select the newly added model so it drives the center panel.
        self.model.selected = BTreeSet::from([index]);
        self.model.selection_anchor = Some(index);
        self.tab = WorkflowTab::Model;
        self.status = fill(
            self.t().fbx_loaded,
            &[&materials.to_string(), &references.to_string()],
        );
        // Auto-ingest this FBX's referenced + embedded textures into the groups.
        self.ingest_entry_textures(index);
    }

    fn poll_model_export(&mut self) {
        let Some(receiver) = self.model.export_receiver.as_ref() else {
            return;
        };
        let event = match receiver.try_recv() {
            Ok(event) => event,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                self.model.export_receiver = None;
                return;
            }
        };
        match event {
            ModelExportEvent::Stage(stage) => {
                self.model.export_stage = stage;
            }
            ModelExportEvent::Completed(report) => {
                self.model.export_receiver = None;
                let strings = self.t();
                let rc_summary = match &report.rc {
                    RcExportOutcome::NotConfigured => {
                        self.model.rc_missing_warning = true;
                        self.status = strings.rc_not_configured_exported.to_owned();
                        strings.cgf_not_exported.to_owned()
                    }
                    RcExportOutcome::Succeeded { cgf, return_code } => {
                        self.model.rc_missing_warning = false;
                        self.model.export_cgf = Some(cgf.clone());
                        self.status =
                            fill(strings.ce_export_completed, &[&cgf.display().to_string()]);
                        fill(
                            strings.cgf_rc_exit,
                            &[&cgf.display().to_string(), &return_code.to_string()],
                        )
                    }
                    RcExportOutcome::Failed { error, return_code } => {
                        self.model.rc_missing_warning = false;
                        self.status = fill(strings.rc_export_failed_status, &[error]);
                        return_code.map_or_else(
                            || fill(strings.cgf_export_failed, &[error]),
                            |code| {
                                fill(strings.cgf_export_failed_code, &[&code.to_string(), error])
                            },
                        )
                    }
                };
                // Item 3a: the worker deletes the request JSON on full success (RC
                // produced a CGF); .mtl and .mtl.cryasset are kept.
                let request_line = if report.request_deleted {
                    strings.request_deleted.to_owned()
                } else {
                    fill(strings.request_path, &[&report.outputs.request.display().to_string()])
                };
                let textures_line = match &report.textures {
                    Some(textures) => {
                        let mut dds = textures.dds.as_ref().map_or_else(String::new, |dds| {
                            fill(
                                strings.assoc_dds_note,
                                &[&dds.succeeded.to_string(), &dds.total.to_string()],
                            )
                        });
                        if !textures.failures.is_empty() {
                            dds.push_str(&fill(strings.texture_failures_note, &[&textures.failures.len().to_string()]));
                            dds.push('\n');
                            dds.push_str(&textures.failures.join("\n"));
                        }
                        fill(
                            strings.assoc_textures_line,
                            &[&textures.groups.to_string(), &textures.written.to_string(), &dds],
                        )
                    }
                    None => String::new(),
                };
                let mut summary = fill(
                    strings.export_summary_template,
                    &[
                        &report.outputs.mtl.display().to_string(),
                        &request_line,
                        &rc_summary,
                        &textures_line,
                        &report.outputs.material_diagnostics.len().to_string(),
                    ],
                );
                for diagnostic in &report.outputs.material_diagnostics {
                    if diagnostic.severity != "info" {
                        summary.push_str(&format!("\n{}: {}", diagnostic.material, diagnostic.message));
                    }
                }
                self.model.export_summary = Some(summary);
            }
            ModelExportEvent::Failed(error) => {
                self.model.export_receiver = None;
                self.model.export_summary = Some(fill(self.t().export_failed, &[&error]));
                self.status = fill(self.t().ce_export_failed, &[&error]);
            }
        }
    }

    fn poll_batch_export(&mut self) {
        let mut finished = None;
        {
            let Some(batch) = self.model.batch.as_mut() else {
                return;
            };
            loop {
                match batch.receiver.try_recv() {
                    Ok(BatchExportEvent::Progress {
                        index,
                        total,
                        name,
                        stage,
                    }) => {
                        batch.current = index;
                        batch.total = total;
                        batch.current_name = name;
                        batch.stage = stage;
                        batch.texture_fraction = None;
                    }
                    Ok(BatchExportEvent::Textures { stage, fraction }) => {
                        batch.stage = stage;
                        batch.texture_fraction = Some(fraction);
                    }
                    Ok(BatchExportEvent::ModelDone { name, ok, detail }) => {
                        if ok {
                            batch.succeeded.push(format!("{name} — {detail}"));
                        } else {
                            batch.failed.push((name, detail));
                        }
                    }
                    Ok(BatchExportEvent::Finished) => {
                        batch.done = true;
                        finished = Some((batch.succeeded.len(), batch.failed.len()));
                        break;
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        batch.done = true;
                        finished = Some((batch.succeeded.len(), batch.failed.len()));
                        break;
                    }
                }
            }
        }
        if let Some((succeeded, failed)) = finished {
            self.status = fill(
                self.t().batch_complete_status,
                &[&succeeded.to_string(), &failed.to_string()],
            );
        }
    }

    fn save_preferences(&mut self) {
        if let Err(error) = self.preferences.save() {
            self.status = error;
        }
    }

    /// Unwrap a single-selection dialog result, surfacing API errors in the
    /// status area. User cancel (`Ok(None)`) is a silent no-op.
    fn dialog_result(&mut self, result: Result<Option<PathBuf>, String>) -> Option<PathBuf> {
        match result {
            Ok(value) => value,
            Err(error) => {
                self.status = error;
                None
            }
        }
    }

    fn save_settings(&mut self) {
        let path = PathBuf::from(self.preferences.settings_path.trim());
        match save_texture_settings(&path, &self.settings) {
            Ok(()) => {
                self.save_preferences();
                self.status = fill(self.t().settings_saved, &[&path.display().to_string()]);
            }
            Err(error) => self.status = error.to_string(),
        }
    }

    fn load_settings(&mut self) {
        let path = PathBuf::from(self.preferences.settings_path.trim());
        match load_texture_settings(&path) {
            Ok(settings) => {
                self.settings = settings;
                self.save_preferences();
                self.status = fill(self.t().settings_loaded, &[&path.display().to_string()]);
            }
            Err(error) => self.status = error.to_string(),
        }
    }

    fn top_bar(&mut self, context: &egui::Context) {
        let t = self.t();
        egui::TopBottomPanel::top("top_bar")
            .frame(
                egui::Frame::new()
                    .fill(theme::PANEL2)
                    .inner_margin(egui::Margin { left: 14, right: 0, top: 0, bottom: 0 })
                    .stroke(Stroke::new(1.0, theme::BORDER)),
            )
            .show(context, |ui| {
                // Empty bar space acts as the window title bar. Registered before
                // the widgets so buttons on top of it still get their clicks.
                let drag = ui.interact(ui.max_rect(), Id::new("title_bar_drag"), Sense::click_and_drag());
                let maximized = context.input(|input| input.viewport().maximized.unwrap_or(false));
                if drag.double_clicked() {
                    context.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
                } else if drag.drag_started_by(egui::PointerButton::Primary) {
                    context.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                }
                ui.horizontal(|ui| {
                    ui.set_min_height(TITLE_BAR_H);
                    ui.label(RichText::new(APP_TITLE).strong().size(14.0).color(theme::INK));
                    ui.label(
                        RichText::new(concat!("v", env!("CARGO_PKG_VERSION")))
                            .size(11.5)
                            .color(theme::MUTED2),
                    );
                    if !self.model.entries.is_empty() {
                        ui.label(
                            RichText::new(fill(
                                t.models_loaded,
                                &[&self.model.entries.len().to_string()],
                            ))
                            .size(11.5)
                            .color(theme::MUTED2),
                        );
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        if window_button(ui, WindowButton::Close).clicked() {
                            context.send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                        let toggle = if maximized { WindowButton::Restore } else { WindowButton::Maximize };
                        if window_button(ui, toggle).clicked() {
                            context.send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
                        }
                        if window_button(ui, WindowButton::Minimize).clicked() {
                            context.send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                        }
                        ui.add_space(10.0);
                        ui.spacing_mut().item_spacing.x = 8.0;
                        let label = format!("\u{2699} {}", t.settings_btn);
                        if ui.selectable_label(self.show_settings, label).clicked() {
                            self.show_settings = !self.show_settings;
                        }
                        ui.label(RichText::new(t.drop_hint).size(11.5).color(theme::MUTED));
                    });
                });
            });
    }

    fn status_bar(&mut self, context: &egui::Context) {
        let t = self.t();
        egui::TopBottomPanel::bottom("status_bar").show(context, |ui| {
            ui.horizontal(|ui| {
                ui.label(&self.status);
                if self.texture.scan_receiver.is_some()
                    || !self.model.load_receivers.is_empty()
                    || self.model.export_receiver.is_some()
                    || self.model.batch.as_ref().is_some_and(|batch| !batch.done)
                    || self.process.is_some()
                {
                    ui.spinner();
                }
                // Right-aligned clickable diagnostics chip → popover.
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let count = self.diagnostics().len();
                    let (color, text) = if count > 0 {
                        (
                            Color32::from_rgb(200, 130, 40),
                            fill(t.diag_chip_some, &[&count.to_string()]),
                        )
                    } else {
                        (Color32::from_rgb(70, 165, 95), t.diag_chip_none.to_owned())
                    };
                    if ui
                        .add(egui::Button::new(RichText::new(text).color(color)).frame(false))
                        .on_hover_text(t.show_diagnostics_hover)
                        .clicked()
                    {
                        self.show_diagnostics = !self.show_diagnostics;
                    }
                });
            });
        });
    }

    /// Transient diagnostics surfaced in the status-bar popover: unresolved
    /// texture unknowns, group conflict notes (DEF-19), RC fallback state, and
    /// FBX material-slot diagnostics.
    fn diagnostics(&self) -> Vec<DiagItem> {
        let t = self.t();
        let mut items = Vec::new();
        if let Some(document) = &self.texture.document {
            for group in &document.scan().groups {
                for entry in &group.unknown {
                    items.push(DiagItem {
                        severity: "Warning",
                        title: fill(t.diag_unknown_map_title, &[&group.base_name]),
                        message: fill(t.diag_unknown_map_msg, &[&entry.filename]),
                    });
                }
                for diagnostic in &group.diagnostics {
                    items.push(DiagItem {
                        severity: severity_label(diagnostic.severity),
                        title: format!("{} · {}", diagnostic.code, group.base_name),
                        message: diagnostic.message.clone(),
                    });
                }
            }
        }
        if let Some(review) = self
            .selected_entry_index()
            .map(|index| &self.model.entries[index].review)
        {
            let resolution = resolve_rc_path(&self.preferences.rc_path);
            if resolution.path.is_none() {
                items.push(DiagItem {
                    severity: "Warning",
                    title: t.diag_rc_not_configured_title.to_owned(),
                    message: t.rc_keep_intermediate.to_owned(),
                });
            } else if resolution.configured_invalid {
                items.push(DiagItem {
                    severity: "Warning",
                    title: t.diag_rc_invalid_title.to_owned(),
                    message: fill(t.diag_rc_invalid_msg, &[resolution.source]),
                });
            }
            for diagnostic in &review.diagnostics {
                items.push(DiagItem {
                    severity: "Info",
                    title: fill(t.diag_material_title, &[&diagnostic.material]),
                    message: diagnostic.message.clone(),
                });
            }
        }
        if let Some(summary) = self.process_summary.as_ref() {
            for failure in &summary.texture_failures {
                items.push(DiagItem {
                    severity: "Error", title: failure.clone(), message: String::new(),
                });
            }
            for failed in &summary.failed {
                items.push(DiagItem {
                    severity: "Error",
                    title: fill(t.diag_group_failed_title, &[&failed.base_name]),
                    message: failed.message.clone(),
                });
            }
            if let Some(dds) = summary.dds.as_ref() {
                for failure in &dds.failures {
                    items.push(DiagItem {
                        severity: "Error",
                        title: t.diag_dds_failed_title.to_owned(),
                        message: failure.clone(),
                    });
                }
            }
        }
        if let Some(batch) = self.model.batch.as_ref() {
            for (name, detail) in &batch.failed {
                items.push(DiagItem {
                    severity: "Error",
                    title: fill(t.diag_model_failed_title, &[name]),
                    message: detail.clone(),
                });
            }
        }
        items
    }

    fn diagnostics_popover(&mut self, context: &egui::Context) {
        if !self.show_diagnostics {
            return;
        }
        let t = self.t();
        let items = self.diagnostics();
        let mut open = true;
        egui::Window::new(t.diagnostics_title)
            .anchor(Align2::RIGHT_BOTTOM, [-8.0, -34.0])
            .resizable(false)
            .collapsible(false)
            .open(&mut open)
            .default_width(420.0)
            .show(context, |ui| {
                if items.is_empty() {
                    ui.colored_label(Color32::from_rgb(70, 165, 95), t.no_diagnostics);
                    return;
                }
                ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
                    for item in &items {
                        ui.horizontal_top(|ui| {
                            let color = match item.severity {
                                "Error" => Color32::from_rgb(210, 70, 65),
                                "Warning" => Color32::from_rgb(200, 130, 40),
                                _ => Color32::from_rgb(53, 87, 183),
                            };
                            ui.label(RichText::new(item.severity).small().strong().color(color));
                            ui.vertical(|ui| {
                                ui.strong(&item.title);
                                ui.label(&item.message);
                            });
                        });
                        ui.separator();
                    }
                });
            });
        self.show_diagnostics = open;
    }

    fn process_modal(&mut self, context: &egui::Context) {
        if !self.process_modal_open {
            return;
        }
        let t = self.t();
        let mut cancel = false;
        let mut close = false;
        Modal::new(Id::new("process_modal")).show(context, |ui| {
            ui.set_width(520.0);
            if let Some(process) = &self.process {
                ui.heading(t.processing_textures_heading);
                ui.label(fill(
                    t.processing_progress,
                    &[
                        &process.completed.to_string(),
                        &process.total.to_string(),
                        &process.current_group,
                    ],
                ));
                let progress = if process.total == 0 {
                    0.0
                } else {
                    process.completed as f32 / process.total as f32
                };
                ui.add(ProgressBar::new(progress).show_percentage());
                if process.dds_active {
                    ui.add_space(6.0);
                    ui.label(fill(
                        t.dds_compiling,
                        &[
                            &process.dds_completed.to_string(),
                            &process.dds_total.to_string(),
                            &process.dds_current,
                            &process.dds_workers.to_string(),
                        ],
                    ));
                    let dds_progress = if process.dds_total == 0 {
                        0.0
                    } else {
                        process.dds_completed as f32 / process.dds_total as f32
                    };
                    ui.add(ProgressBar::new(dds_progress).show_percentage());
                }
                ui.add_space(6.0);
                ScrollArea::vertical()
                    .max_height(280.0)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        for name in &process.group_names {
                            ui.horizontal(|ui| {
                                if process.completed_groups.contains(name) {
                                    ui.colored_label(Color32::from_rgb(70, 165, 95), "✓");
                                    ui.label(name);
                                } else {
                                    ui.weak("•");
                                    ui.weak(name);
                                }
                            });
                        }
                    });
                ui.add_space(8.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    cancel = ui.button(t.cancel).clicked();
                });
            } else if let Some(summary) = &self.process_summary {
                ui.heading(if summary.cancelled {
                    t.processing_cancelled_heading
                } else {
                    t.processing_complete_heading
                });
                ui.label(fill(
                    t.processing_summary,
                    &[
                        &summary.groups.to_string(),
                        &summary.written.to_string(),
                        &format!("{:.2}", summary.elapsed_seconds),
                    ],
                ));
                if !summary.failed.is_empty() {
                    ui.colored_label(
                        Color32::from_rgb(210, 70, 65),
                        fill(t.groups_failed_summary, &[&summary.failed.len().to_string()]),
                    );
                }
                if !summary.texture_failures.is_empty() {
                    ui.colored_label(Color32::from_rgb(200, 130, 40),
                        fill(t.texture_failures_note, &[&summary.texture_failures.len().to_string()]));
                }
                if let Some(dds) = &summary.dds {
                    let color = if dds.failures.is_empty() {
                        Color32::from_rgb(70, 165, 95)
                    } else {
                        Color32::from_rgb(200, 130, 40)
                    };
                    ui.colored_label(
                        color,
                        fill(
                            t.dds_compiled_summary,
                            &[&dds.succeeded.to_string(), &dds.total.to_string()],
                        ),
                    );
                    if !dds.failures.is_empty() {
                        ui.label(fill(t.dds_failed_note, &[&dds.failures.len().to_string()]));
                    }
                }
                ui.add_space(6.0);
                open_folder_link(ui, t.open_output_folder, &summary.output_directory);
                ui.add_space(8.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    close = ui.button(t.close).clicked();
                });
            } else {
                close = true;
            }
        });
        if cancel {
            if let Some(process) = &self.process {
                process.job.cancel.store(true, Ordering::Relaxed);
                self.status = t.cancelling_process.to_owned();
            }
        }
        if close {
            self.process_modal_open = false;
        }
    }

    fn export_modal(&mut self, context: &egui::Context) {
        if !self.model.export_modal_open {
            return;
        }
        let t = self.t();
        let running = self.model.export_receiver.is_some();
        let mut close = false;
        Modal::new(Id::new("export_modal")).show(context, |ui| {
            ui.set_width(520.0);
            if running {
                ui.heading(t.exporting_ce_model_heading);
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(&self.model.export_stage);
                });
                ui.add_space(6.0);
                if self.preferences.export_associated_textures {
                    ui.weak(t.export_pipeline_with_textures);
                } else {
                    ui.weak(t.export_pipeline);
                }
            } else if let Some(summary) = &self.model.export_summary {
                ui.heading(t.ce_model_export);
                ui.label(summary);
                ui.add_space(6.0);
                if let Some(cgf) = &self.model.export_cgf {
                    ui.label(format!("CGF: {}", cgf.display()));
                }
                open_folder_link(ui, t.open_output_folder, Path::new(&self.preferences.model_output_directory));
                ui.add_space(8.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    close = ui.button(t.close).clicked();
                });
            } else {
                close = true;
            }
        });
        if close {
            self.model.export_modal_open = false;
        }
    }

    fn batch_modal(&mut self, context: &egui::Context) {
        let t = self.t();
        let Some(batch) = self.model.batch.as_ref() else {
            return;
        };
        if !batch.modal_open {
            return;
        }
        let mut cancel = false;
        let mut close = false;
        let model_output = self.preferences.model_output_directory.clone();
        Modal::new(Id::new("batch_modal")).show(context, |ui| {
            ui.set_width(560.0);
            if !batch.done {
                ui.heading(t.exporting_models_heading);
                if batch.texture_fraction.is_some() {
                    ui.label(t.batch_textures_step);
                } else {
                    ui.label(fill(
                        t.batch_model_progress,
                        &[
                            &batch.current.max(1).to_string(),
                            &batch.total.to_string(),
                            &batch.current_name,
                        ],
                    ));
                }
                ui.label(&batch.stage);
                let progress = if let Some(fraction) = batch.texture_fraction {
                    fraction
                } else if batch.total == 0 {
                    0.0
                } else {
                    batch.current.saturating_sub(1) as f32 / batch.total as f32
                };
                ui.add(ProgressBar::new(progress).show_percentage());
                ui.add_space(6.0);
                ui.label(fill(
                    t.batch_done_failed,
                    &[&batch.succeeded.len().to_string(), &batch.failed.len().to_string()],
                ));
                ui.add_space(8.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    cancel = ui.button(t.cancel).clicked();
                });
            } else {
                ui.heading(t.export_all_complete_heading);
                ui.label(fill(
                    t.succeeded_failed,
                    &[&batch.succeeded.len().to_string(), &batch.failed.len().to_string()],
                ));
                ui.add_space(6.0);
                ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
                    for ok in &batch.succeeded {
                        ui.horizontal(|ui| {
                            ui.colored_label(Color32::from_rgb(70, 165, 95), "✓");
                            ui.label(ok);
                        });
                    }
                    for (name, detail) in &batch.failed {
                        ui.horizontal_top(|ui| {
                            ui.colored_label(Color32::from_rgb(210, 70, 65), "✗");
                            ui.label(format!("{name}: {detail}"));
                        });
                    }
                });
                ui.add_space(6.0);
                open_folder_link(ui, t.open_output_folder, Path::new(&model_output));
                ui.add_space(8.0);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    close = ui.button(t.close).clicked();
                });
            }
        });
        if cancel {
            if let Some(batch) = self.model.batch.as_ref() {
                batch.cancel.store(true, Ordering::Relaxed);
            }
            self.status = t.cancelling_batch.to_owned();
        }
        if close {
            if let Some(batch) = self.model.batch.as_mut() {
                batch.modal_open = false;
            }
        }
    }

    fn left_panel(&mut self, context: &egui::Context) {
        egui::SidePanel::left("imports")
            .resizable(true)
            .default_width((context.content_rect().width() * 0.2).clamp(230.0, 300.0))
            .min_width(220.0)
            .max_width(430.0)
            .show(context, |ui| {
                let t = self.t();
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    if ui.button(t.add_files).clicked() {
                        match choose_files_multi(t.dlg_select_texture_files, IMAGE_FILTER) {
                            Ok(files) if !files.is_empty() => self.add_texture_roots(files),
                            Ok(_) => {}
                            Err(error) => self.status = error,
                        }
                    }
                    if ui.button(t.add_folder).clicked() {
                        let initial = self.preferences.import_path.clone();
                        if let Some(folder) =
                            self.dialog_result(choose_folder(t.dlg_select_texture_folder, &initial))
                        {
                            self.add_texture_roots(vec![folder]);
                        }
                    }
                    if ui.button(t.add_fbx).clicked() {
                        match choose_files_multi(t.dlg_select_fbx_files, FBX_FILTER) {
                            Ok(files) if !files.is_empty() => self.load_model_files(files),
                            Ok(_) => {}
                            Err(error) => self.status = error,
                        }
                    }
                });
                ui.add_space(4.0);
                let texture_count = self.texture.files.len().to_string();
                if self.nav_section_header(ui, t.nav_textures, &texture_count, WorkflowTab::Textures) {
                    self.texture_import_panel(ui);
                }
                let model_count = self.model.entries.len().to_string();
                if self.nav_section_header(ui, t.nav_models, &model_count, WorkflowTab::Model) {
                    self.model_import_panel(ui);
                }
            });
    }

    /// Navigator section header. Clicking it switches the workspace; only the
    /// active section is expanded. Returns whether this section is open.
    fn nav_section_header(
        &mut self,
        ui: &mut egui::Ui,
        label: &str,
        count: &str,
        tab: WorkflowTab,
    ) -> bool {
        let open = self.tab == tab;
        let (fill, ink) = if open {
            (theme::ACCENT_WEAK, theme::ACCENT_INK)
        } else {
            (theme::PANEL2, theme::MUTED)
        };
        let text = format!("{} {}", if open { "\u{23F7}" } else { "\u{23F5}" }, label.to_uppercase());
        let response = ui.add(
            egui::Button::new(RichText::new(text).size(11.5).strong().color(ink))
                .fill(fill)
                .stroke(Stroke::NONE)
                .min_size(egui::vec2(ui.available_width(), 30.0)),
        );
        ui.painter().text(
            response.rect.right_center() - egui::vec2(10.0, 0.0),
            Align2::RIGHT_CENTER,
            count,
            egui::FontId::proportional(11.5),
            theme::MUTED2,
        );
        if response.clicked() {
            self.tab = tab;
        }
        open
    }

    fn texture_import_panel(&mut self, ui: &mut egui::Ui) {
        let t = self.t();
        ui.add_space(4.0);
        ui.add(
            TextEdit::singleline(&mut self.preferences.import_path).desired_width(f32::INFINITY),
        );
        ui.horizontal_wrapped(|ui| {
            if ui.button(t.add_path).clicked() {
                let paths = split_paths(&self.preferences.import_path)
                    .into_iter()
                    .filter(|path| path.exists())
                    .collect::<Vec<_>>();
                self.add_texture_roots(paths);
            }
            if ui.button(t.clear_all).clicked() {
                self.clear_textures();
            }
            let has_selection = !self.texture.selected_files.is_empty();
            if ui
                .add_enabled(has_selection, egui::Button::new(t.remove_selected))
                .clicked()
            {
                self.remove_selected_textures();
            }
            if ui
                .add_enabled(has_selection, egui::Button::new(t.add_related))
                .on_hover_text(t.add_related_hover)
                .clicked()
            {
                self.add_related_textures();
            }
        });
        if self.texture.scan_receiver.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(t.scanning);
            });
        }
        ui.add_space(8.0);
        ui.group(|ui| {
            ui.set_width(ui.available_width());
            ui.strong(fill(
                t.imported_textures_count,
                &[
                    &self.texture.files.len().to_string(),
                    &self.texture.selected_files.len().to_string(),
                ],
            ));
            ui.weak(t.multi_select_hint);
            ui.separator();
            let modifiers = ui.input(|input| input.modifiers);
            let mut clicked = None;
            ScrollArea::vertical()
                .id_salt("imported_texture_list")
                .max_height(ui.available_height() - 60.0)
                .show(ui, |ui| {
                    let scroll_to = self.texture.scroll_to_file.take();
                    for (index, path) in self.texture.files.iter().enumerate() {
                        let label = path
                            .file_name()
                            .and_then(|name| name.to_str())
                            .unwrap_or_default();
                        let row = ui
                            .selectable_label(self.texture.selected_files.contains(&index), label)
                            .on_hover_text(path.display().to_string());
                        if scroll_to == Some(index) {
                            row.scroll_to_me(Some(egui::Align::Center));
                        }
                        if row.clicked() {
                            clicked = Some((index, path.clone()));
                        }
                    }
                });
            if let Some((index, path)) = clicked {
                self.apply_selection_click(index, modifiers.ctrl, modifiers.shift);
                let source_type = source_type_for_path(self.texture.document.as_ref(), &path);
                self.request_preview(path, source_type);
            }
        });
    }

    fn model_import_panel(&mut self, ui: &mut egui::Ui) {
        let t = self.t();
        ui.add_space(4.0);
        ui.label(RichText::new(t.model_import_desc).size(11.5).color(theme::MUTED2));
        ui.add(
            TextEdit::singleline(&mut self.preferences.model_path).desired_width(f32::INFINITY),
        );
        ui.horizontal_wrapped(|ui| {
            if ui.button(t.add_path).clicked() {
                let paths = split_paths(&self.preferences.model_path)
                    .into_iter()
                    .filter(|path| path.exists())
                    .collect::<Vec<_>>();
                if paths.is_empty() {
                    self.status = t.enter_fbx_path_first.to_owned();
                } else {
                    self.load_model_files(paths);
                }
            }
            if ui.button(t.clear_all).clicked() {
                self.clear_models();
            }
            let has_selection = !self.model.selected.is_empty();
            if ui
                .add_enabled(has_selection, egui::Button::new(t.remove_selected))
                .clicked()
            {
                self.remove_selected_models();
            }
        });
        if !self.model.load_receivers.is_empty() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(fill(
                    t.loading_models,
                    &[&self.model.load_receivers.len().to_string()],
                ));
            });
        }
        ui.add_space(8.0);
        // Model list — same visual pattern as the Imported Textures list.
        ui.group(|ui| {
            ui.set_width(ui.available_width());
            ui.strong(fill(
                t.loaded_models_count,
                &[
                    &self.model.entries.len().to_string(),
                    &self.model.selected.len().to_string(),
                ],
            ));
            ui.weak(t.multi_select_hint);
            ui.separator();
            let modifiers = ui.input(|input| input.modifiers);
            let mut clicked = None;
            ScrollArea::vertical()
                .id_salt("model_list")
                .max_height((ui.available_height() - 20.0).max(120.0))
                .show(ui, |ui| {
                    for (index, entry) in self.model.entries.iter().enumerate() {
                        let name = entry
                            .review
                            .path
                            .file_name()
                            .and_then(|value| value.to_str())
                            .unwrap_or("FBX");
                        if ui
                            .selectable_label(self.model.selected.contains(&index), name)
                            .on_hover_text(entry.review.path.display().to_string())
                            .clicked()
                        {
                            clicked = Some(index);
                        }
                        let diagnostics = entry.review.diagnostics.len();
                        ui.horizontal(|ui| {
                            ui.add_space(4.0);
                            badge(
                                ui,
                                fill(t.badge_mat, &[&entry.review.material_slots.len().to_string()]),
                                theme::ACCENT_INK,
                            );
                            badge(
                                ui,
                                fill(t.badge_diag, &[&diagnostics.to_string()]),
                                if diagnostics > 0 { theme::WARN } else { theme::MUTED },
                            );
                            badge(
                                ui,
                                fill(t.badge_helper, &[&entry.helper_nodes.to_string()]),
                                theme::MUTED,
                            );
                        });
                    }
                });
            if let Some(index) = clicked {
                apply_click_selection(
                    &mut self.model.selected,
                    &mut self.model.selection_anchor,
                    index,
                    modifiers.ctrl,
                    modifiers.shift,
                );
            }
        });
        if self.model.entries.is_empty() {
            ui.add_space(6.0);
            ui.weak(t.no_models_loaded);
        }
    }

    /// Per-model summary shown under the list for the single selected model.
    fn model_summary(&self, ui: &mut egui::Ui, index: usize) {
        let t = self.t();
        let entry = &self.model.entries[index];
        let review = &entry.review;
        ui.group(|ui| {
            ui.set_width(ui.available_width());
            ui.strong(
                review
                    .path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or("FBX"),
            );
            ui.label(fill(t.summary_material_slots, &[&review.material_slots.len().to_string()]));
            ui.label(fill(t.summary_meshes, &[&review.model.meshes.len().to_string()]));
            ui.label(fill(t.summary_nodes, &[&review.model.node_count.to_string()]));
            ui.label(fill(t.summary_helper_nodes, &[&entry.helper_nodes.to_string()]));
            ui.label(fill(t.summary_diagnostics, &[&review.diagnostics.len().to_string()]));
            let axes = &review.model.axes;
            if axes.declared {
                ui.label(axes.summary());
            } else {
                ui.colored_label(Color32::from_rgb(0xE0, 0xA0, 0x30), axes.summary())
                    .on_hover_text(t.axes_undeclared_hover);
            }
        });
    }

    /// Conversion Settings panel (R9 item 2): Sandbox-mirror RC import fields for
    /// the selected model. Forward/Up are per-model; Unit/Scale stay global prefs.
    /// Manual values win over auto-detection when the request is built.
    fn conversion_settings(&mut self, ui: &mut egui::Ui, index: usize) {
        // Take the entry's conversion out so we can freely touch self.preferences
        // (Unit/Scale + save) without a borrow conflict, then write it back.
        let mut conv = std::mem::take(&mut self.model.entries[index].conversion);
        let t = self.t();
        ui.group(|ui| {
            ui.set_width(ui.available_width());
            ui.strong(t.conversion_settings_heading);

            // Unit (persisted) + Scale (persisted).
            ui.horizontal(|ui| {
                ui.label(t.unit_label);
                let mut unit_changed = false;
                egui::ComboBox::from_id_salt("conversion_unit")
                    .selected_text(&self.preferences.conversion_unit)
                    .show_ui(ui, |ui| {
                        for value in UNIT_SIZE_VALUES {
                            if ui
                                .selectable_value(
                                    &mut self.preferences.conversion_unit,
                                    value.to_owned(),
                                    value,
                                )
                                .changed()
                            {
                                unit_changed = true;
                            }
                        }
                    });
                if unit_changed {
                    self.save_preferences();
                }
            });
            ui.horizontal(|ui| {
                ui.label(t.scale_label);
                if ui
                    .add(
                        egui::DragValue::new(&mut self.preferences.conversion_scale)
                            .speed(0.01)
                            .range(0.0001..=100_000.0),
                    )
                    .changed()
                {
                    self.save_preferences();
                }
            });

            // Forward / Up (re-detected per FBX, not persisted). A value that
            // differs from detection is marked as an override.
            let detected = compose_forward_up(&conv.detected_forward, &conv.detected_up);
            axis_dropdown(ui, t.forward_label, "conversion_forward", &mut conv.forward);
            axis_dropdown(ui, t.up_label, "conversion_up", &mut conv.up);
            let current = compose_forward_up(&conv.forward, &conv.up);
            ui.horizontal(|ui| {
                ui.weak(fill(t.detected_axes, &[&detected]));
                if current != detected {
                    ui.colored_label(
                        Color32::from_rgb(0xE0, 0xA0, 0x30),
                        fill(t.axis_override, &[&current]),
                    );
                }
            });
            if axes_parallel(&conv.forward, &conv.up) {
                ui.colored_label(Color32::from_rgb(210, 70, 65), t.axes_parallel_warning);
            }

            ui.checkbox(&mut conv.merge_all_nodes, t.merge_all_nodes);
            ui.checkbox(&mut conv.scene_origin, t.scene_origin);
        });
        self.model.entries[index].conversion = conv;
    }

    fn right_panel(&mut self, context: &egui::Context) {
        egui::SidePanel::right("inspector")
            .resizable(true)
            .default_width((context.content_rect().width() * 0.24).clamp(290.0, 350.0))
            .min_width(270.0)
            .max_width(460.0)
            .show(context, |ui| {
                // Batch actions stay pinned at the bottom; the inspector scrolls above.
                egui::TopBottomPanel::bottom("right_actions")
                    .frame(
                        egui::Frame::new()
                            .fill(theme::PANEL2)
                            .inner_margin(egui::Margin::same(12))
                            .stroke(Stroke::new(1.0, theme::BORDER)),
                    )
                    .show_inside(ui, |ui| self.right_actions(ui));
                egui::CentralPanel::default().show_inside(ui, |ui| {
                    let t = self.t();
                    let scope = match self.tab {
                        WorkflowTab::Textures => t.inspector_all_groups,
                        WorkflowTab::Model => t.inspector_model,
                    };
                    ui.add_space(4.0);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(t.inspector_heading).color(theme::MUTED));
                        ui.label(RichText::new(scope).strong().color(theme::INK));
                    });
                    ui.separator();
                    let mut scroll = ScrollArea::vertical();
                    if self.force_advanced_open.is_some() {
                        // Screenshot hook: show the Advanced section.
                        scroll = scroll.vertical_scroll_offset(10_000.0);
                    }
                    scroll.show(ui, |ui| {
                        // Output folders change per batch, so they stay in the main window.
                        theme::section_label(ui, t.inspector_output);
                        self.output_directory_fields(ui);
                        ui.separator();
                        self.inspector_body(ui);
                    });
                });
            });
    }

    fn inspector_body(&mut self, ui: &mut egui::Ui) {
        let t = self.t();
        match self.tab {
            WorkflowTab::Textures => {
                self.output_type_toggles(ui);
                ui.separator();
                theme::section_label(ui, t.inspector_conversion);
                self.common_settings(ui);
                ui.add_space(4.0);
                self.rc_status_line(ui);
                ui.separator();
                self.advanced_settings(ui);
            }
            WorkflowTab::Model => self.model_inspector(ui),
        }
    }

    fn right_actions(&mut self, ui: &mut egui::Ui) {
        self.texture_actions(ui);
        ui.add_space(6.0);
        self.model_export_action(ui);
    }

    /// One-line RC state in the inspector; the RC path itself lives in Settings.
    fn rc_status_line(&mut self, ui: &mut egui::Ui) {
        let t = self.t();
        let resolution = resolve_rc_path(&self.preferences.rc_path);
        let (color, text) = if resolution.path.is_some() && !resolution.configured_invalid {
            (theme::OK, t.rc_ready_hint)
        } else {
            (theme::WARN, t.rc_missing_hint)
        };
        if ui
            .add(egui::Button::new(RichText::new(format!("\u{25CF} {text}")).size(11.5).color(color)).frame(false))
            .clicked()
        {
            self.show_settings = true;
        }
    }

    /// Inspector for the Model page: summary + conversion settings of the single
    /// selected model (moved here from the import list).
    fn model_inspector(&mut self, ui: &mut egui::Ui) {
        let t = self.t();
        if let Some(index) = self.selected_entry_index() {
            self.model_summary(ui, index);
            ui.add_space(8.0);
            self.conversion_settings(ui, index);
            ui.add_space(8.0);
            if ui.button(t.resend_textures).clicked() {
                self.ingest_entry_textures(index);
            }
            ui.add_space(6.0);
            ui.label(RichText::new(t.model_settings_hint).size(11.5).color(theme::MUTED2));
        } else if self.model.entries.is_empty() {
            ui.weak(t.no_models_loaded);
        } else {
            ui.weak(t.select_single_model);
        }
    }

    /// Settings window: options set once and rarely touched again.
    fn settings_window(&mut self, context: &egui::Context) {
        if !self.show_settings {
            return;
        }
        let t = self.t();
        let mut open = true;
        let mut done = false;
        egui::Window::new(t.settings_window_title)
            .id(Id::new("settings_window"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .fixed_size([
                640.0_f32.min(context.content_rect().width() - 40.0),
                600.0_f32.min(context.content_rect().height() - 90.0),
            ])
            .anchor(Align2::CENTER_CENTER, [0.0, 0.0])
            .show(context, |ui| {
                let body_h = (context.content_rect().height() - 150.0).clamp(200.0, 540.0);
                ScrollArea::vertical().max_height(body_h).show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    theme::section_label(ui, t.settings_general);
                    self.language_selector(ui);
                    ui.add_space(4.0);
                    self.settings_file_inputs(ui);
                    ui.horizontal(|ui| {
                        if ui.button(t.save_settings_btn).clicked() {
                            self.save_settings();
                        }
                        if ui.button(t.load_settings_btn).clicked() {
                            self.load_settings();
                        }
                    });
                    ui.separator();
                    theme::section_label(ui, t.ce_model_export);
                    self.model_export_inputs(ui);
                    ui.separator();
                    theme::section_label(ui, t.settings_rc);
                    self.rc_path_field(ui);
                    ui.label(RichText::new(t.rc_batch_hint).size(11.0).color(theme::MUTED2));
                });
                ui.separator();
                ui.horizontal(|ui| {
                    ui.label(RichText::new(t.settings_footer).size(11.5).color(theme::MUTED2));
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if ui.add(theme::primary_button(t.settings_done, 26.0)).clicked() {
                            done = true;
                        }
                    });
                });
            });
        if !open || done {
            self.show_settings = false;
            self.save_preferences();
        }
    }

    /// Language combo. egui is immediate-mode, so a switch re-renders the whole
    /// UI with the new strings on the next frame.
    fn language_selector(&mut self, ui: &mut egui::Ui) {
        let t = self.t();
        let current = Language::from_code(&self.preferences.language);
        ui.horizontal(|ui| {
            ui.label(t.language_label);
            ComboBox::from_id_salt("language")
                .selected_text(current.endonym())
                .show_ui(ui, |ui| {
                    for language in [Language::En, Language::ZhCn] {
                        if ui
                            .selectable_label(language == current, language.endonym())
                            .clicked()
                        {
                            self.preferences.language = language.code().to_owned();
                            self.save_preferences();
                        }
                    }
                });
        });
    }

    fn output_directory_fields(&mut self, ui: &mut egui::Ui) {
        let t = self.t();
        ui.strong(t.texture_output_dir);
        let (mut changed, browse) = path_row(
            ui,
            "texture_output",
            &mut self.preferences.texture_output_directory,
            t.browse,
        );
        if browse {
            let initial = self.preferences.texture_output_directory.clone();
            if let Some(folder) =
                self.dialog_result(choose_folder(t.dlg_select_texture_output, &initial))
            {
                self.preferences.texture_output_directory = folder.to_string_lossy().into_owned();
                changed = true;
            }
        }
        if changed {
            self.save_preferences();
        }
        ui.add_space(5.0);
        ui.strong(t.model_output_dir);
        let (mut changed, browse) = path_row(
            ui,
            "model_output",
            &mut self.preferences.model_output_directory,
            t.browse,
        );
        if browse {
            let initial = self.preferences.model_output_directory.clone();
            if let Some(folder) =
                self.dialog_result(choose_folder(t.dlg_select_model_output, &initial))
            {
                self.preferences.model_output_directory = folder.to_string_lossy().into_owned();
                changed = true;
            }
        }
        if changed {
            self.save_preferences();
        }
    }

    fn common_settings(&mut self, ui: &mut egui::Ui) {
        let t = self.t();
        Grid::new("primary_texture_settings")
            .num_columns(2)
            .max_col_width((ui.available_width() * 0.6).max(110.0))
            .spacing([12.0, 6.0])
            .show(ui, |ui| {
                ui.add(egui::Label::new(t.output_resolution_label).wrap());
                ComboBox::from_id_salt("resolution")
                    .selected_text(resolution_label(self.settings.output_resolution))
                    .show_ui(ui, |ui| {
                        for (label, value) in [
                            ("Original", OutputResolution::Original),
                            ("4096", OutputResolution::Max(4096)),
                            ("2048", OutputResolution::Max(2048)),
                            ("1024", OutputResolution::Max(1024)),
                            ("512", OutputResolution::Max(512)),
                            ("256", OutputResolution::Max(256)),
                        ] {
                            ui.selectable_value(&mut self.settings.output_resolution, value, label);
                        }
                    });
                ui.end_row();
                ui.add(egui::Label::new(t.diffuse_format_label).wrap());
                ComboBox::from_id_salt("diff_format")
                    .selected_text(match self.settings.diff_format {
                        DiffFormat::Albedo => "albedo",
                        DiffFormat::DiffuseAo => "diffuse_ao",
                    })
                    .show_ui(ui, |ui| {
                        ui.selectable_value(
                            &mut self.settings.diff_format,
                            DiffFormat::Albedo,
                            "albedo",
                        );
                        ui.selectable_value(
                            &mut self.settings.diff_format,
                            DiffFormat::DiffuseAo,
                            "diffuse_ao",
                        );
                    });
                ui.end_row();
            });
        ui.checkbox(&mut self.settings.normal_flip_green, t.flip_normal_green);
        ui.checkbox(&mut self.settings.process_metallic, t.convert_metallic);
        ui.checkbox(&mut self.settings.generate_missing_spec, t.generate_missing_spec);
        let rc_available = resolve_rc_path(&self.preferences.rc_path).path.is_some();
        if rc_available {
            if ui
                .checkbox(&mut self.preferences.generate_dds, t.generate_dds)
                .changed()
            {
                self.save_preferences();
            }
        } else {
            self.preferences.generate_dds = false;
            ui.add_enabled_ui(false, |ui| {
                let mut off = false;
                ui.checkbox(&mut off, t.generate_dds);
            })
            .response
            .on_hover_text(t.rc_not_configured);
        }
        if ui
            .checkbox(&mut self.preferences.delete_tif_after_dds, t.delete_tif)
            .on_hover_text(t.delete_tif_hover)
            .changed()
        {
            self.save_preferences();
        }
    }

    /// Which CryEngine outputs to write; its own inspector section (it was
    /// inside Advanced, but it changes per batch).
    fn output_type_toggles(&mut self, ui: &mut egui::Ui) {
        let t = self.t();
        theme::section_label(ui, t.output_texture_types);
        let types = &mut self.settings.texture_types;
        ui.horizontal_wrapped(|ui| {
            ui.checkbox(&mut types.diff, t.tt_diff);
            ui.checkbox(&mut types.spec, t.tt_spec);
            ui.checkbox(&mut types.ddna, t.tt_ddna);
            ui.checkbox(&mut types.displ, t.tt_displ);
            ui.checkbox(&mut types.emissive, t.tt_emissive);
            ui.checkbox(&mut types.sss, t.tt_sss);
        });
    }

    fn advanced_settings(&mut self, ui: &mut egui::Ui) {
        let t = self.t();
        egui::CollapsingHeader::new(t.advanced_heading)
            .open(self.force_advanced_open.take())
            .show(ui, |ui| {
            ui.checkbox(&mut self.settings.normalize_height, t.normalize_height);
            ui.checkbox(&mut self.settings.dither, t.dither);
            ui.checkbox(
                &mut self.settings.generate_missing_emissive,
                t.generate_missing_emissive,
            );
            ui.checkbox(&mut self.settings.generate_missing_sss, t.generate_missing_sss);
            ui.checkbox(
                &mut self.settings.generate_sss_from_diffuse,
                t.generate_sss_from_diffuse,
            );
            ui.add_space(6.0);
            // "Metal Gate" is a proper feature name — untranslated per policy.
            ui.checkbox(&mut self.settings.metal_gate, "Metal Gate")
                .on_hover_text(t.metal_gate_hover);
            Grid::new("advanced_texture_settings")
                .num_columns(2)
                .max_col_width((ui.available_width() * 0.62).max(110.0))
                .show(ui, |ui| {
                    ui.add(egui::Label::new(t.arm_order_label).wrap());
                    ComboBox::from_id_salt("arm_order")
                        .width(72.0)
                        .selected_text(match self.settings.arm_order {
                            ArmOrder::Arm => "ARM",
                            ArmOrder::Orm => "ORM",
                            ArmOrder::Rma => "RMA",
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.settings.arm_order, ArmOrder::Arm, "ARM");
                            ui.selectable_value(&mut self.settings.arm_order, ArmOrder::Orm, "ORM");
                            ui.selectable_value(&mut self.settings.arm_order, ArmOrder::Rma, "RMA");
                        });
                    ui.end_row();
                    ui.add(egui::Label::new(t.height_normal_strength).wrap());
                    ui.add(
                        egui::DragValue::new(&mut self.settings.normal_from_height_strength)
                            .speed(0.1)
                            .range(0.0..=100.0),
                    );
                    ui.end_row();
                    ui.add(egui::Label::new(t.emissive_brightness_label).wrap());
                    ui.add(
                        egui::DragValue::new(&mut self.settings.emissive_brightness)
                            .speed(0.05)
                            .range(0.0..=20.0),
                    );
                    ui.end_row();
                    ui.add(egui::Label::new(t.sss_intensity_label).wrap());
                    ui.add(
                        egui::DragValue::new(&mut self.settings.sss_intensity)
                            .speed(0.05)
                            .range(0.0..=20.0),
                    );
                    ui.end_row();
                    ui.add(egui::Label::new(t.sss_contrast_label).wrap());
                    ui.add(
                        egui::DragValue::new(&mut self.settings.sss_contrast)
                            .speed(0.05)
                            .range(0.0..=5.0),
                    );
                    ui.end_row();

                    // Metal Gate rows live in the same grid so every label lines up;
                    // they grey out while Metal Gate is off.
                    let gate = self.settings.metal_gate;
                    for (label, value, max) in [
                        (t.mg_metallic_cut, &mut self.settings.metal_gate_metallic_cut, 1.0),
                        (t.mg_spec_min, &mut self.settings.metal_gate_spec_min, 1.0),
                        (t.mg_gloss_cut, &mut self.settings.metal_gate_gloss_cut, 1.0),
                        (t.mg_transition, &mut self.settings.metal_gate_transition, 0.5),
                    ] {
                        ui.add_enabled(gate, egui::Label::new(label).wrap());
                        ui.add_enabled(gate, egui::DragValue::new(value).speed(0.01).range(0.0..=max));
                        ui.end_row();
                    }
                });
        });
    }

    fn settings_file_inputs(&mut self, ui: &mut egui::Ui) {
        let t = self.t();
        ui.strong(t.settings_file_label);
        let (_, browse) = path_row(
            ui,
            "settings_path",
            &mut self.preferences.settings_path,
            t.browse,
        );
        if browse {
            let initial = self.preferences.settings_path.clone();
            if let Some(path) = self.dialog_result(choose_file_open(
                t.dlg_select_settings,
                JSON_FILTER,
                &initial,
            )) {
                self.preferences.settings_path = path.to_string_lossy().into_owned();
                self.load_settings();
            }
        }
        if ui.button(t.save_as).clicked() {
            let default_name = Path::new(self.preferences.settings_path.trim())
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("texproc-settings.json")
                .to_owned();
            if let Some(path) = self.dialog_result(choose_file_save(
                t.dlg_save_settings_as,
                JSON_FILTER,
                &default_name,
            )) {
                self.preferences.settings_path = path.to_string_lossy().into_owned();
                self.save_settings();
            }
        }
    }

    fn texture_actions(&mut self, ui: &mut egui::Ui) {
        let group_count = self
            .texture
            .document
            .as_ref()
            .map_or(0, |document| document.scan().groups.len());
        let unknown = self
            .texture
            .document
            .as_ref()
            .map_or(0, ReviewDocument::unresolved_unknown_count);
        let t = self.t();
        ui.label(fill(
            t.groups_unknown_count,
            &[&group_count.to_string(), &unknown.to_string()],
        ));
        let processing = self.process.is_some();
        if ui
            .add_enabled(
                !processing && group_count > 0,
                action_button(t.process_textures_btn, self.tab == WorkflowTab::Textures, ui.available_width(), action_height(ui, 42.0)),
            )
            .clicked()
        {
            self.start_texture_process();
        }
        if processing && ui.button(t.show_progress).clicked() {
            self.process_modal_open = true;
        }
        if let Some(summary) = &self.process_summary {
            if !self.process_modal_open {
                open_folder_link(ui, t.open_output_folder, &summary.output_directory);
            }
        }
    }

    fn model_export_inputs(&mut self, ui: &mut egui::Ui) {
        let t = self.t();
        ui.label(t.optional_manifest);
        let (mut changed, browse) = path_row(
            ui,
            "manifest_path",
            &mut self.preferences.manifest_path,
            t.browse,
        );
        if browse {
            let initial = self.preferences.manifest_path.clone();
            if let Some(path) = self.dialog_result(choose_file_open(
                t.dlg_select_manifest,
                JSON_FILTER,
                &initial,
            )) {
                self.preferences.manifest_path = path.to_string_lossy().into_owned();
                changed = true;
            }
        }
        ui.label(t.optional_overrides);
        let (overrides_changed, overrides_browse) = path_row(
            ui,
            "overrides_path",
            &mut self.preferences.overrides_path,
            t.browse,
        );
        changed |= overrides_changed;
        if overrides_browse {
            let initial = self.preferences.overrides_path.clone();
            if let Some(path) = self.dialog_result(choose_file_open(
                t.dlg_select_overrides,
                JSON_FILTER,
                &initial,
            )) {
                self.preferences.overrides_path = path.to_string_lossy().into_owned();
                changed = true;
            }
        }
        if changed {
            self.save_preferences();
        }
        if ui
            .checkbox(&mut self.preferences.delete_request_json, t.delete_request_json)
            .on_hover_text(t.delete_request_hover)
            .changed()
        {
            self.save_preferences();
        }
    }

    fn model_export_action(&mut self, ui: &mut egui::Ui) {
        let single_ok = self.selected_entry_index().is_some_and(|index| {
            let conv = &self.model.entries[index].conversion;
            !axes_parallel(&conv.forward, &conv.up)
        });
        let exporting = self.model.export_receiver.is_some()
            || self.model.batch.as_ref().is_some_and(|batch| !batch.done);
        let t = self.t();
        // Applies to both export buttons below: whether a model's material
        // texture groups are processed along with it.
        if ui
            .checkbox(&mut self.preferences.export_associated_textures, t.export_associated)
            .on_hover_text(t.export_associated_hover)
            .changed()
        {
            self.save_preferences();
        }
        if ui
            .add_enabled(
                single_ok && !exporting,
                action_button(t.export_ce_model_btn, self.tab == WorkflowTab::Model, ui.available_width(), action_height(ui, 36.0)),
            )
            .on_hover_text(t.export_ce_model_hover)
            .clicked()
        {
            self.save_preferences();
            self.start_model_export();
        }
        if ui
            .add_enabled(
                !self.model.entries.is_empty() && !exporting,
                action_button(t.export_all_btn, false, ui.available_width(), action_height(ui, 34.0)),
            )
            .on_hover_text(t.export_all_hover)
            .clicked()
        {
            self.save_preferences();
            self.start_batch_export();
        }
        if self.model.export_receiver.is_some() && ui.button(t.show_export_progress).clicked() {
            self.model.export_modal_open = true;
        }
        if self.model.batch.is_some() && ui.button(t.show_batch_progress).clicked() {
            if let Some(batch) = self.model.batch.as_mut() {
                batch.modal_open = true;
            }
        }
    }

    fn rc_path_field(&mut self, ui: &mut egui::Ui) {
        let t = self.t();
        ui.label(t.rc_path_label);
        let resolution = resolve_rc_path(&self.preferences.rc_path);
        let invalid = resolution.configured_invalid || resolution.path.is_none();
        // An empty field shows the auto-detected rc.exe (greyed) instead of an example.
        let detected = resolution
            .path
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_default();
        let stroke = if invalid {
            Stroke::new(1.5, Color32::from_rgb(210, 70, 65))
        } else {
            ui.visuals().widgets.inactive.bg_stroke
        };
        let mut changed = false;
        let mut browse = false;
        ui.horizontal(|ui| {
            egui::Frame::new()
                .stroke(stroke)
                .inner_margin(egui::Margin::same(2))
                .show(ui, |ui| {
                    changed = ui
                        .add(
                            TextEdit::singleline(&mut self.preferences.rc_path)
                                .desired_width((ui.available_width() - 74.0).max(120.0))
                                .hint_text(detected.as_str()),
                        )
                        .changed();
                });
            browse = ui.button(t.browse).clicked();
        });
        if browse {
            match choose_rc_executable(&self.preferences.rc_path) {
                Ok(Some(path)) => {
                    self.preferences.rc_path = path.to_string_lossy().into_owned();
                    changed = true;
                }
                Ok(None) => {}
                Err(error) => {
                    self.status = error;
                }
            }
        }
        if changed {
            self.save_preferences();
        }

        let resolution = resolve_rc_path(&self.preferences.rc_path);
        if resolution.configured_invalid {
            ui.label(
                RichText::new(match (&resolution.path, resolution.source) {
                    (Some(path), source) => fill(
                        t.rc_invalid_using,
                        &[rc_source_label(source), &path.display().to_string()],
                    ),
                    (None, _) => t.rc_not_configured_full.to_owned(),
                })
                .color(Color32::from_rgb(210, 70, 65)),
            );
        } else if resolution.path.is_some() {
            if resolution.source == converter::rc_locate::SOURCE_CONFIGURED {
                ui.weak(t.rc_using_configured);
            } else {
                ui.weak(fill(t.rc_using, &[rc_source_label(resolution.source)]));
            }
        } else {
            ui.label(RichText::new(t.rc_not_configured_full).color(Color32::from_rgb(210, 70, 65)));
        }
    }

    fn central_panel(&mut self, context: &egui::Context) {
        egui::CentralPanel::default().show(context, |ui| match self.tab {
            // Texture page: the preview lives inside the expanded group drawer.
            WorkflowTab::Textures => self.groups_panel(ui),
            // The model page never requests texture previews, so no preview pane.
            WorkflowTab::Model => self.model_workspace(ui),
        });
    }

    fn groups_panel(&mut self, ui: &mut egui::Ui) {
        let t = self.t();
        let Some(document) = &self.texture.document else {
            ui.centered_and_justified(|ui| {
                ui.weak(t.groups_empty);
            });
            return;
        };
        let groups = document.scan().groups.clone();
        let query = self.texture.group_search.trim().to_lowercase();
        let unknown_groups = groups.iter().filter(|g| !g.unknown.is_empty()).count();
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new(t.detected_groups_heading).strong().size(15.0).color(theme::INK));
            ui.label(RichText::new(fill(t.groups_paren_count, &[&groups.len().to_string()])).color(theme::MUTED));
            if unknown_groups > 0 {
                ui.colored_label(theme::WARN, fill(t.to_assign, &[&unknown_groups.to_string()]));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.checkbox(&mut self.texture.review_only, t.unknown_only);
                ui.add(
                    TextEdit::singleline(&mut self.texture.group_search)
                        .desired_width(160.0)
                        .hint_text(t.search_groups_hint),
                );
            });
        });
        ui.add_space(4.0);

        let visible = groups
            .iter()
            .enumerate()
            .filter(|(_, group)| !(self.texture.review_only && group.unknown.is_empty()))
            .filter(|(_, group)| {
                query.is_empty() || group.base_name.to_lowercase().contains(&query)
            })
            .map(|(index, _)| index)
            .collect::<Vec<_>>();

        // Single-expand accordion. Every row is laid out from fixed-width
        // cells, so columns line up without a Grid, and an expanded group can
        // insert its full-width drawer right under its own row.
        // Responsive columns: on a narrow centre (small or 150 % scaled screen)
        // the type cells and Unassigned shrink before the name does, and the
        // headers switch to short labels.
        let available = ui.available_width() - 24.0;
        let fixed = GROUP_CHEVRON_W + GROUP_PATCH_W + GROUP_CELL_GAP * (GROUP_COLUMNS.len() as f32 + 4.0);
        let cell_w = ((available - fixed - GROUP_NAME_MIN - GROUP_UNKNOWN_W) / GROUP_COLUMNS.len() as f32)
            .clamp(GROUP_CELL_MIN, GROUP_CELL_W);
        let unknown_w = if cell_w < GROUP_CELL_W { GROUP_UNKNOWN_MIN } else { GROUP_UNKNOWN_W };
        let type_total = cell_w * GROUP_COLUMNS.len() as f32;
        let name_w = (available - fixed - type_total - unknown_w).clamp(GROUP_NAME_MIN, 260.0);
        let row_w = fixed + name_w + type_total + unknown_w;
        let widths = GroupWidths { name: name_w, cell: cell_w, unknown: unknown_w, row: row_w };

        let mut actions = GroupActions::default();
        ScrollArea::both()
            .id_salt("group_table")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                ui.spacing_mut().item_spacing = egui::vec2(GROUP_CELL_GAP, 3.0);
                // Header row.
                ui.horizontal(|ui| {
                    fixed_cell(ui, GROUP_CHEVRON_W, GROUP_ROW_H, egui::Align::LEFT, |_| {});
                    fixed_cell(ui, name_w, GROUP_ROW_H, egui::Align::LEFT, |ui| {
                        theme::section_label(ui, t.group_col);
                    });
                    for ((_, label), short) in GROUP_COLUMNS.iter().zip(GROUP_SHORT_LABELS) {
                        fixed_cell(ui, cell_w, GROUP_ROW_H, egui::Align::Center, |ui| {
                            let text = if cell_w < GROUP_CELL_W { short } else { label };
                            ui.label(RichText::new(text).size(10.0).color(theme::MUTED)).on_hover_text(*label);
                        });
                    }
                    fixed_cell(ui, unknown_w, GROUP_ROW_H, egui::Align::LEFT, |ui| {
                        theme::section_label(ui, t.unassigned_col);
                    });
                    fixed_cell(ui, GROUP_PATCH_W, GROUP_ROW_H, egui::Align::Center, |ui| {
                        theme::section_label(ui, t.patch_col);
                    });
                });
                for &index in &visible {
                    let open = self.texture.selected_group == Some(index);
                    self.group_row(ui, t, &groups[index], index, open, &widths, &mut actions);
                    if open {
                        self.group_drawer(ui, t, &groups[index], index, &widths, &mut actions);
                    }
                }
            });
        self.apply_group_actions(ui.ctx(), &groups, actions);
    }

    /// One collapsed accordion row (the classic groups-table row). Clicking
    /// anywhere that is not a widget toggles the group's drawer.
    #[allow(clippy::too_many_arguments)]
    fn group_row(
        &self,
        ui: &mut egui::Ui,
        t: &'static Strings,
        group: &ScanGroup,
        index: usize,
        open: bool,
        widths: &GroupWidths,
        actions: &mut GroupActions,
    ) {
        let (name_w, row_w) = (widths.name, widths.row);
        let has_unknown = !group.unknown.is_empty();
        let was_unknown = self.texture.ever_unknown.contains(&group.key);
        // A renamed group gets a second line with its original (scanned) name.
        let original = original_group_name(group);
        let renamed = original != group.base_name;
        let row_h = if renamed { GROUP_ROW_H + 14.0 } else { GROUP_ROW_H };
        // Allocate the whole row first so cell widgets (added later) win clicks.
        let (row_rect, row) = ui.allocate_exact_size(egui::vec2(row_w, row_h), Sense::click());
        let row_fill = match (open, has_unknown, row.hovered()) {
            (true, _, _) => theme::ACCENT_WEAK,
            (false, true, _) => theme::WARN_WEAK,
            (false, false, true) => theme::PANEL2,
            (false, false, false) => Color32::TRANSPARENT,
        };
        let radius = if open {
            egui::CornerRadius { nw: 6, ne: 6, sw: 0, se: 0 }
        } else {
            egui::CornerRadius::same(6)
        };
        ui.painter().rect_filled(row_rect, radius, row_fill);
        if row.clicked() {
            actions.toggle = Some(index);
        }
        let mut cells = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(row_rect)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
        );
        let ui = &mut cells;
        fixed_cell(ui, GROUP_CHEVRON_W, GROUP_ROW_H, egui::Align::Center, |ui| {
            let chevron = if open { "\u{23F7}" } else { "\u{23F5}" };
            ui.label(RichText::new(chevron).size(11.0).color(theme::MUTED2));
        });
        fixed_cell(ui, name_w, row_h, egui::Align::LEFT, |ui| {
            let color = if open { theme::ACCENT_INK } else { theme::INK_SOFT };
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 0.0;
                let name = ui.add(
                    egui::Label::new(RichText::new(&group.base_name).strong().color(color))
                        .truncate()
                        .selectable(false),
                );
                if renamed {
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("\u{2190} {original}")).size(11.0).color(theme::MUTED),
                        )
                        .truncate()
                        .selectable(false),
                    );
                    name.on_hover_text(format!("{} \u{2192} {}", original, group.base_name));
                }
            });
        });
        for (source_type, _) in GROUP_COLUMNS {
            fixed_cell(ui, widths.cell, GROUP_ROW_H, egui::Align::Center, |ui| {
                let entry = group.slots.get(source_type);
                let sense = if entry.is_some() { Sense::click() } else { Sense::hover() };
                let (rect, response) = ui.allocate_exact_size([13.0, 13.0].into(), sense);
                let color = if entry.is_some() { theme::OK } else { theme::SLOT_EMPTY };
                ui.painter().rect_filled(rect, 3.0, color);
                if let Some(entry) = entry {
                    if response.on_hover_text(source_type).clicked() {
                        actions.show = Some((index, entry.path.clone(), source_type.to_owned()));
                    }
                }
            });
        }
        fixed_cell(ui, widths.unknown, GROUP_ROW_H, egui::Align::LEFT, |ui| {
            if has_unknown {
                let mut pick = String::new();
                ComboBox::from_id_salt(("assign", index))
                    .width(widths.unknown - 10.0)
                    .selected_text(
                        RichText::new(fill(t.assign_combo, &[&group.unknown.len().to_string()]))
                            .color(theme::WARN),
                    )
                    .show_ui(ui, |ui| {
                        for source_type in ASSIGNABLE_SOURCE_TYPES {
                            let occupied = group.slots.contains_key(source_type);
                            ui.add_enabled_ui(!occupied, |ui| {
                                ui.selectable_value(&mut pick, source_type.to_owned(), source_type)
                                    .on_disabled_hover_text(t.def19_hover);
                            });
                        }
                    });
                if !pick.is_empty() {
                    actions.assign = Some((index, pick));
                }
            } else if was_unknown {
                ui.colored_label(theme::OK, t.assigned_check);
            } else {
                ui.label(RichText::new("—").color(theme::MUTED2));
            }
        });
        fixed_cell(ui, GROUP_PATCH_W, GROUP_ROW_H, egui::Align::Center, |ui| {
            if group.routing.is_empty() {
                ui.label(RichText::new("—").color(theme::MUTED2));
            } else {
                let lines = group
                    .routing
                    .iter()
                    .map(|(slot, route)| format!("{} ← {route}", slot.key()))
                    .collect::<Vec<_>>()
                    .join("\n");
                ui.colored_label(theme::ACCENT_INK, group.routing.len().to_string())
                    .on_hover_text(lines);
            }
        });
    }

    /// The expanded group's drawer: map thumbnails (max six per row) on the
    /// left, the clicked texture large on the right, rename + patch below the
    /// thumbnails. Clicking empty drawer space collapses it.
    fn group_drawer(
        &mut self,
        ui: &mut egui::Ui,
        t: &'static Strings,
        group: &ScanGroup,
        index: usize,
        widths: &GroupWidths,
        actions: &mut GroupActions,
    ) {
        // The drawer spans what is visible, not the (possibly scrolled) table.
        let row_w = widths.row.min(ui.clip_rect().width() - 8.0).max(360.0);
        let per_row = (((row_w - 2.0 * DRAWER_PAD - DRAWER_PREVIEW_MIN_W) / (DRAWER_THUMB + 8.0)) as usize)
            .clamp(2, DRAWER_PER_ROW);
        let entries = drawer_entries(group);
        // Start decoding thumbnails we do not have yet.
        for (path, _) in &entries {
            let path = PathBuf::from(path);
            if !self.texture.thumbs.contains_key(&path) {
                self.texture.thumbs.insert(path.clone(), Thumb::Loading(worker::start_preview(path)));
            }
        }
        if self.texture.rename.as_ref().map(|(key, _)| key) != Some(&group.key) {
            self.texture.rename = Some((group.key.clone(), group.base_name.clone()));
        }

        let rows = entries.len().div_ceil(per_row).max(1) as f32;
        let thumbs_h = rows * (DRAWER_THUMB + DRAWER_LABEL_H + 8.0);
        let controls_h = 2.0 * (ui.spacing().interact_size.y + 8.0) + 20.0;
        let preview = DRAWER_PREVIEW;
        let body_h = (thumbs_h + controls_h).max(preview + 22.0) + 2.0 * DRAWER_PAD;
        let (body_rect, body) = ui.allocate_exact_size(egui::vec2(row_w, body_h), Sense::click());
        ui.painter().rect(
            body_rect,
            egui::CornerRadius { nw: 0, ne: 0, sw: 6, se: 6 },
            theme::PANEL,
            Stroke::new(1.0, theme::ACCENT_LINE),
            egui::StrokeKind::Inside,
        );
        if body.clicked() {
            actions.toggle = Some(index);
        }
        let inner = body_rect.shrink(DRAWER_PAD);
        let mut content = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(inner)
                .layout(egui::Layout::left_to_right(egui::Align::Min)),
        );
        let ui = &mut content;
        let shown = self.preview.requested_path.clone().or_else(|| self.preview.loaded_path.clone());

        // Left: thumbnails + controls.
        let left_w = per_row as f32 * (DRAWER_THUMB + 8.0);
        ui.allocate_ui_with_layout(
            egui::vec2(left_w, inner.height()),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                for chunk in entries.chunks(per_row) {
                    ui.horizontal(|ui| {
                        for (path, source_type) in chunk {
                            let selected = shown.as_deref() == Some(Path::new(path));
                            if self.drawer_thumb(ui, path, source_type, selected).clicked() {
                                actions.show = Some((index, path.clone(), source_type.clone()));
                            }
                        }
                    });
                }
                ui.add_space(4.0);
                let original = original_group_name(group);
                if original != group.base_name {
                    ui.label(
                        RichText::new(fill(t.original_name_label, &[original]))
                            .size(11.5)
                            .color(theme::MUTED),
                    );
                }
                ui.horizontal(|ui| {
                    ui.label(RichText::new(t.group_name_label).color(theme::MUTED));
                    let mut submit = false;
                    if let Some((_, name)) = self.texture.rename.as_mut() {
                        let field = ui.add(TextEdit::singleline(name).desired_width(220.0));
                        submit = field.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
                    }
                    let changed = self
                        .texture
                        .rename
                        .as_ref()
                        .is_some_and(|(_, name)| name.trim() != group.base_name);
                    if ui.add_enabled(changed, egui::Button::new(t.rename_btn)).clicked() || (submit && changed) {
                        if let Some((_, name)) = &self.texture.rename {
                            actions.rename = Some((index, name.clone()));
                        }
                    }
                });
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(!group.slots.is_empty(), egui::Button::new(t.open_patch_window))
                        .on_hover_text(t.patch_col_hover)
                        .clicked()
                    {
                        actions.patch = Some(index);
                    }
                    if ui
                        .button(t.add_related)
                        .on_hover_text(t.add_related_hover)
                        .clicked()
                    {
                        actions.related = Some(index);
                    }
                    ui.label(RichText::new(t.collapse_hint).size(11.0).color(theme::MUTED2));
                });
            },
        );

        // Right: large preview of the clicked thumbnail.
        ui.allocate_ui_with_layout(
            egui::vec2(ui.available_width(), inner.height()),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                let size = egui::vec2(ui.available_width(), preview);
                let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
                ui.painter().rect_filled(rect, 8.0, theme::BG);
                if let Some(texture) = &self.preview.texture {
                    let source = texture.size_vec2();
                    let scale = (rect.width() / source.x).min(rect.height() / source.y).min(1.0);
                    let image_rect = egui::Rect::from_center_size(rect.center(), source * scale);
                    ui.painter().image(
                        texture.id(),
                        image_rect,
                        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        Color32::WHITE,
                    );
                } else if let Some(error) = &self.preview.error {
                    ui.painter().text(
                        rect.center(),
                        Align2::CENTER_CENTER,
                        fill(t.preview_unavailable, &[error]),
                        egui::FontId::proportional(12.0),
                        theme::HAZARD,
                    );
                } else if self.preview.receiver.is_some() {
                    ui.put(rect, egui::Spinner::new());
                }
                let caption = match (&shown, self.preview.dimensions) {
                    (Some(path), Some((width, height))) => format!(
                        "{} · {} · {width} × {height}",
                        path.file_name().and_then(|name| name.to_str()).unwrap_or_default(),
                        self.preview.source_type
                    ),
                    (Some(path), None) => path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or_default()
                        .to_owned(),
                    _ => t.select_group_preview.to_owned(),
                };
                ui.add(egui::Label::new(RichText::new(caption).size(11.0).color(theme::MUTED)).truncate());
            },
        );
    }

    /// One clickable thumbnail tile in the drawer.
    fn drawer_thumb(&self, ui: &mut egui::Ui, path: &str, source_type: &str, selected: bool) -> egui::Response {
        let size = egui::vec2(DRAWER_THUMB, DRAWER_THUMB + DRAWER_LABEL_H);
        let (rect, response) = ui.allocate_exact_size(size, Sense::click());
        let unknown = source_type == "unknown";
        let stroke = if selected {
            Stroke::new(2.0, theme::ACCENT)
        } else if unknown {
            Stroke::new(1.0, theme::WARN_LINE)
        } else if response.hovered() {
            Stroke::new(1.0, theme::BORDER_STRONG)
        } else {
            Stroke::new(1.0, theme::BORDER)
        };
        let painter = ui.painter();
        painter.rect_filled(rect, 6.0, theme::PANEL2);
        let image_rect = egui::Rect::from_min_size(rect.min, egui::vec2(DRAWER_THUMB, DRAWER_THUMB)).shrink(3.0);
        match self.texture.thumbs.get(Path::new(path)) {
            Some(Thumb::Ready(texture)) => {
                let source = texture.size_vec2();
                let scale = (image_rect.width() / source.x).min(image_rect.height() / source.y);
                let fitted = egui::Rect::from_center_size(image_rect.center(), source * scale);
                painter.image(
                    texture.id(),
                    fitted,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    Color32::WHITE,
                );
            }
            Some(Thumb::Failed) => {
                painter.text(image_rect.center(), Align2::CENTER_CENTER, "?", egui::FontId::proportional(18.0), theme::HAZARD);
            }
            _ => {
                painter.rect_filled(image_rect, 4.0, theme::PANEL3);
            }
        }
        let label = GROUP_COLUMNS
            .iter()
            .find(|(key, _)| *key == source_type)
            .map_or(source_type, |(_, label)| *label);
        painter.text(
            egui::pos2(rect.left() + 6.0, rect.bottom() - DRAWER_LABEL_H / 2.0),
            Align2::LEFT_CENTER,
            label,
            egui::FontId::proportional(11.0),
            if unknown { theme::WARN } else if selected { theme::ACCENT_INK } else { theme::INK_SOFT },
        );
        painter.rect_stroke(rect, 6.0, stroke, egui::StrokeKind::Inside);
        response.on_hover_text(path)
    }

    /// Apply what the accordion asked for after drawing (no borrow of groups).
    fn apply_group_actions(&mut self, context: &egui::Context, groups: &[ScanGroup], actions: GroupActions) {
        if let Some(index) = actions.toggle {
            if self.texture.selected_group == Some(index) {
                self.texture.selected_group = None;
            } else {
                self.open_group(index, groups);
            }
        }
        if let Some((index, path, source_type)) = actions.show {
            if self.texture.selected_group != Some(index) {
                self.open_group(index, groups);
            }
            self.select_imported_file(&path);
            self.request_preview(PathBuf::from(&path), source_type);
            // The texture list (left panel) was already drawn this frame.
            context.request_repaint();
        }
        if let Some((index, source_type)) = actions.assign {
            self.assign_group_unknown(index, &source_type);
        }
        if let Some((index, name)) = actions.rename {
            if let Some(document) = self.texture.document.as_mut() {
                self.status = match document.rename_group(index, &name) {
                    Ok(()) => fill(self.t().renamed_status, &[name.trim()]),
                    Err(error) => error,
                };
                self.texture.rename = None;
            }
        }
        if let Some(index) = actions.patch {
            self.texture.patch_window = Some(PatchWindow::open(context, &groups[index]));
        }
        if let Some(index) = actions.related {
            let paths = drawer_entries(&groups[index])
                .into_iter()
                .map(|(path, _)| PathBuf::from(path))
                .collect();
            self.add_related_for(paths);
        }
    }

    /// Expand group `index`: drop the previous drawer's thumbnails and show
    /// its first texture large.
    fn open_group(&mut self, index: usize, groups: &[ScanGroup]) {
        self.texture.selected_group = Some(index);
        self.texture.thumbs.clear();
        self.texture.rename = None;
        // Show the first drawer tile (Color first, like the table columns).
        if let Some((path, source_type)) = groups.get(index).and_then(|group| drawer_entries(group).into_iter().next()) {
            self.request_preview(PathBuf::from(path), source_type);
        }
    }

    /// Select (only) the imported-texture row for `path` and scroll it into
    /// view; used when a slot square in the groups table is clicked.
    fn select_imported_file(&mut self, path: &str) {
        let wanted = normalized_path_key(path);
        let Some(index) = self
            .texture
            .files
            .iter()
            .position(|file| normalized_path_key(&file.to_string_lossy()) == wanted)
        else {
            return;
        };
        self.texture.selected_files = BTreeSet::from([index]);
        self.texture.selection_anchor = Some(index);
        self.texture.scroll_to_file = Some(index);
    }

    /// Draw the T-019 node window, if open, and apply what it asks for.
    fn patch_window_ui(&mut self, context: &egui::Context) {
        let t = self.t();
        let (Some(window), Some(document)) =
            (self.texture.patch_window.as_mut(), self.texture.document.as_mut())
        else {
            self.texture.patch_window = None;
            return;
        };
        let Some(index) = document
            .scan()
            .groups
            .iter()
            .position(|group| group.key == window.group_key)
        else {
            // The group vanished in a re-scan.
            self.texture.patch_window = None;
            return;
        };
        let group = document.scan().groups[index].clone();
        let actions = window.show(context, t, &group, &self.settings, &self.preferences.routing_presets);
        let mut close = false;
        let mut save_preferences = false;
        for action in actions {
            match action {
                PatchAction::Commit(routing) => {
                    if let Err(error) = document.set_group_routing(index, routing) {
                        self.status = error;
                    }
                    close = true;
                }
                PatchAction::Cancel => close = true,
                PatchAction::ApplyAll(routing) => {
                    let changed = document.set_all_group_routing(&routing);
                    self.status = fill(t.patch_applied_all, &[&changed.to_string()]);
                }
                PatchAction::SavePreset(name, routing) => {
                    self.status = fill(t.patch_preset_saved, &[&name]);
                    self.preferences.routing_presets.insert(name, routing);
                    save_preferences = true;
                }
                PatchAction::DeletePreset(name) => {
                    self.preferences.routing_presets.remove(&name);
                    save_preferences = true;
                }
            }
        }
        if close {
            self.texture.patch_window = None;
        }
        if save_preferences {
            self.save_preferences();
        }
    }

    /// Inline assignment from the groups table: assign the group's first
    /// unknown to `source_type`, updating the transient diagnostics count.
    fn assign_group_unknown(&mut self, group_index: usize, source_type: &str) {
        let Some(document) = &mut self.texture.document else {
            return;
        };
        let assigned_path = document
            .scan()
            .groups
            .get(group_index)
            .and_then(|group| group.unknown.first())
            .map(|entry| entry.path.clone());
        self.status = match document.assign_unknown(group_index, 0, source_type) {
            Ok(()) => {
                self.texture.selected_group = document.scan().groups.iter().position(|group| {
                    group.slots.values().any(|entry| Some(&entry.path) == assigned_path.as_ref())
                });
                let base_name = self.texture.selected_group
                    .map(|index| document.scan().groups[index].base_name.clone())
                    .unwrap_or_default();
                fill(self.t().assigned_status, &[source_type, &base_name])
            }
            Err(error) => error,
        };
    }

    fn model_workspace(&mut self, ui: &mut egui::Ui) {
        let t = self.t();
        let Some(index) = self.selected_entry_index() else {
            ui.centered_and_justified(|ui| {
                ui.vertical_centered(|ui| {
                    ui.heading(t.fbx_material_review_heading);
                    if self.model.entries.is_empty() {
                        ui.label(t.add_fbx_left);
                    } else {
                        ui.label(t.select_single_model_left);
                    }
                });
            });
            return;
        };
        let manifest_configured = !self.preferences.manifest_path.trim().is_empty();
        let modifiers = ui.input(|input| input.modifiers);
        // Take the entry's mutable working state out so we can borrow `review`
        // immutably for the whole render without a self.model borrow conflict.
        let mut phys = std::mem::take(&mut self.model.entries[index].physicalize_overrides);
        let mut selected_material = self.model.entries[index].selected_material;
        let mut selected_materials =
            std::mem::take(&mut self.model.entries[index].selected_materials);
        let mut selection_anchor = self.model.entries[index].material_selection_anchor;
        let mut bulk = std::mem::take(&mut self.model.entries[index].bulk_physicalize);
        {
            let review = &self.model.entries[index].review;
            ui.horizontal(|ui| {
                ui.heading(
                    review
                        .path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("FBX"),
                );
                ui.separator();
                ui.label(fill(t.material_slots_count, &[&review.material_slots.len().to_string()]));
                ui.separator();
                ui.label(fill(t.diagnostics_count, &[&review.diagnostics.len().to_string()]));
            });
            ui.separator();
            ScrollArea::vertical().show(ui, |ui| {
                ui.group(|ui| {
                    ui.set_width(ui.available_width());
                    ui.strong(t.rc_material_slots);
                    ui.weak(t.multi_select_fbx_hint);
                    let selected_count = selected_materials.len();
                    if selected_count > 0 {
                        ui.horizontal(|ui| {
                            ComboBox::from_id_salt("bulk_physicalize")
                                .selected_text(&bulk)
                                .show_ui(ui, |ui| {
                                    for value in PHYSICALIZE_VALUES {
                                        ui.selectable_value(&mut bulk, value.to_owned(), value);
                                    }
                                });
                            if ui
                                .button(fill(t.set_physicalize_btn, &[&selected_count.to_string()]))
                                .clicked()
                            {
                                let names: Vec<&str> = review
                                    .material_slots
                                    .iter()
                                    .map(|slot| slot.name.as_str())
                                    .collect();
                                apply_bulk_physicalize(
                                    &mut phys,
                                    &names,
                                    &selected_materials,
                                    &bulk,
                                );
                            }
                        });
                    }
                    Grid::new("model_materials")
                        .num_columns(6)
                        .striped(true)
                        .spacing([12.0, 5.0])
                        .show(ui, |ui| {
                            // "FBX" and "Physicalize" are proper terms — untranslated.
                            ui.strong("FBX");
                            ui.strong(t.col_sub);
                            ui.strong(t.col_material);
                            ui.strong("Physicalize");
                            ui.strong(t.col_polygons);
                            ui.strong(t.col_textures);
                            ui.end_row();
                            for (row, slot) in review.material_slots.iter().enumerate() {
                                let selected = selected_materials.contains(&row);
                                if ui
                                    .selectable_label(
                                        selected,
                                        slot.fbx_material_id
                                            .and_then(|id| id.checked_sub(1))
                                            .map_or_else(
                                                || "—".to_owned(),
                                                |value| value.to_string(),
                                            ),
                                    )
                                    .clicked()
                                {
                                    apply_click_selection(
                                        &mut selected_materials,
                                        &mut selection_anchor,
                                        row,
                                        modifiers.ctrl,
                                        modifiers.shift,
                                    );
                                    selected_material = Some(row);
                                }
                                ui.label(slot.sub_index.to_string());
                                ui.label(&slot.name);
                                // Default physicalize is "no" (item 1). A configured
                                // manifest still wins, so with a manifest the default
                                // is the policy-inferred value and only user changes
                                // become overrides; without a manifest every material
                                // carries an explicit seeded value.
                                let default_value = if manifest_configured {
                                    resolve_physicalize(
                                        slot.physicalize
                                            .as_deref()
                                            .map(|value| ("physicalize", value)),
                                        &slot.name,
                                    )
                                    .value
                                    .as_str()
                                    .to_owned()
                                } else {
                                    DEFAULT_PHYSICALIZE.to_owned()
                                };
                                let mut physicalize = phys
                                    .get(&slot.name)
                                    .cloned()
                                    .unwrap_or_else(|| default_value.clone());
                                ComboBox::from_id_salt(("physicalize", row))
                                    .selected_text(&physicalize)
                                    .show_ui(ui, |ui| {
                                        for value in PHYSICALIZE_VALUES {
                                            ui.selectable_value(
                                                &mut physicalize,
                                                value.to_owned(),
                                                value,
                                            );
                                        }
                                    });
                                if manifest_configured && physicalize == default_value {
                                    phys.remove(&slot.name);
                                } else {
                                    phys.insert(slot.name.clone(), physicalize);
                                }
                                let assignment = slot.source_order.and_then(|source_order| {
                                    review
                                        .assignments
                                        .iter()
                                        .find(|assignment| assignment.source_order == source_order)
                                });
                                ui.label(
                                    assignment
                                        .and_then(|assignment| assignment.polygon_count)
                                        .unwrap_or(0)
                                        .to_string(),
                                );
                                let textures = slot
                                    .source_order
                                    .and_then(|source_order| {
                                        review.model.materials.get(source_order)
                                    })
                                    .map_or(0, |material| material.textures.len());
                                ui.label(textures.to_string());
                                ui.end_row();
                            }
                        });
                });
                ui.add_space(8.0);
                if let Some(selected) = selected_material {
                    if let Some(slot) = review.material_slots.get(selected) {
                        ui.group(|ui| {
                            ui.set_width(ui.available_width());
                            ui.strong(fill(t.material_details, &[&slot.name]));
                            ui.label(fill(
                                t.assignment_source,
                                &[slot.assignment_reason.as_deref().unwrap_or("slot projection")],
                            ));
                            if let Some(material) = slot
                                .source_order
                                .and_then(|source_order| review.model.materials.get(source_order))
                            {
                                if material.textures.is_empty() {
                                    ui.weak(t.no_texture_references);
                                }
                                for texture in &material.textures {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(RichText::new(&texture.shader_prop).strong());
                                        ui.label(if texture.embedded {
                                            fill(
                                                t.embedded_texture,
                                                &[
                                                    &texture.filename,
                                                    &texture.content_size.to_string(),
                                                ],
                                            )
                                        } else {
                                            texture.absolute_filename.clone()
                                        });
                                    });
                                }
                            }
                        });
                    }
                }
                ui.add_space(8.0);
                ui.group(|ui| {
                    ui.set_width(ui.available_width());
                    ui.strong(t.material_slot_diagnostics);
                    if review.diagnostics.is_empty() {
                        ui.label(
                            RichText::new(t.no_material_diagnostics)
                                .color(Color32::from_rgb(70, 165, 95)),
                        );
                    }
                    for diagnostic in &review.diagnostics {
                        ui.label(format!(
                            "[{}] {} · {}",
                            diagnostic.severity, diagnostic.material, diagnostic.message
                        ));
                    }
                });
            });
        }
        let entry = &mut self.model.entries[index];
        entry.physicalize_overrides = phys;
        entry.selected_material = selected_material;
        entry.selected_materials = selected_materials;
        entry.material_selection_anchor = selection_anchor;
        entry.bulk_physicalize = bulk;
    }
}

impl eframe::App for WorkflowApp {
    fn update(&mut self, context: &egui::Context, _frame: &mut eframe::Frame) {
        let dropped = context.input(|input| input.raw.dropped_files.clone());
        let paths = dropped
            .into_iter()
            .filter_map(|file| file.path)
            .collect::<Vec<_>>();
        if !paths.is_empty() {
            self.receive_paths(paths);
        }
        if !self.fitted_to_monitor {
            self.fitted_to_monitor = true;
            // A 1440x900 window does not fit e.g. 1920x1080 at 150 % scaling.
            let (inner, monitor) = context.input(|input| {
                let viewport = input.viewport();
                (viewport.inner_rect, viewport.monitor_size)
            });
            if let (Some(inner), Some(monitor)) = (inner, monitor) {
                if inner.width() > monitor.x || inner.height() > monitor.y - 40.0 {
                    context.send_viewport_cmd(egui::ViewportCommand::Maximized(true));
                }
            }
        }
        self.poll_workers(context);
        self.poll_thumbs(context);
        // A minimized window is 0x0. Laying the panels out in it clamps the side
        // panels to nothing, and egui remembers that as their new width, so the
        // widths the user dragged would be gone after restoring the window.
        let hidden = context.input(|input| input.viewport().minimized == Some(true))
            || context.content_rect().width() < 100.0;
        if hidden {
            context.request_repaint_after(std::time::Duration::from_millis(200));
            self.screenshot_hook(context);
            return;
        }
        self.top_bar(context);
        self.status_bar(context);
        self.left_panel(context);
        self.right_panel(context);
        self.central_panel(context);
        self.patch_window_ui(context);
        self.settings_window(context);
        self.diagnostics_popover(context);
        self.process_modal(context);
        self.export_modal(context);
        self.batch_modal(context);
        self.screenshot_hook(context);
        resize_edges(context);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        let _ = self.preferences.save();
    }
}

/// State of the `TEXPROC_GUI_SCREENSHOT` test hook.
struct ScreenshotHook {
    path: PathBuf,
    /// `TEXPROC_GUI_SCREENSHOT_VIEW`: `settings`, `model`, or `group:<name>`.
    view: String,
    settled_frames: u32,
    requested: bool,
}

impl ScreenshotHook {
    fn from_env() -> Option<Self> {
        let path = std::env::var_os("TEXPROC_GUI_SCREENSHOT")?;
        Some(Self {
            path: PathBuf::from(path),
            view: std::env::var("TEXPROC_GUI_SCREENSHOT_VIEW").unwrap_or_default(),
            settled_frames: 0,
            requested: false,
        })
    }
}

impl WorkflowApp {
    fn screenshot_hook(&mut self, context: &egui::Context) {
        let Some(hook) = self.screenshot.as_mut() else {
            return;
        };
        let image = context.input(|input| {
            input.events.iter().find_map(|event| match event {
                egui::Event::Screenshot { image, .. } => Some(image.clone()),
                _ => None,
            })
        });
        if let Some(image) = image {
            let [width, height] = image.size;
            let bytes = image.pixels.iter().flat_map(|pixel| pixel.to_array()).collect::<Vec<_>>();
            if let Err(error) =
                image::save_buffer(&hook.path, &bytes, width as u32, height as u32, image::ColorType::Rgba8)
            {
                append_crash_log(&format!("screenshot hook: {error}"));
            }
            context.send_viewport_cmd(egui::ViewportCommand::Close);
            return;
        }
        context.request_repaint();
        let busy = self.texture.scan_receiver.is_some()
            || !self.model.load_receivers.is_empty()
            || self.preview.receiver.is_some()
            || self.texture.thumbs.values().any(|thumb| matches!(thumb, Thumb::Loading(_)));
        if busy || hook.requested {
            return;
        }
        // `minimize`: minimize and restore the window before the screenshot.
        if hook.view == "minimize" && (hook.settled_frames == 0 || hook.settled_frames == 30) {
            context.send_viewport_cmd(egui::ViewportCommand::Minimized(hook.settled_frames == 0));
        }
        if hook.settled_frames == 0 {
            match hook.view.as_str() {
                "settings" => self.show_settings = true,
                "minimize" => {}
                "advanced" => {
                    self.tab = WorkflowTab::Textures;
                    self.force_advanced_open = Some(true);
                }
                "model" => {
                    self.tab = WorkflowTab::Model;
                    if !self.model.entries.is_empty() {
                        self.model.selected = BTreeSet::from([0]);
                    }
                }
                view => {
                    // `group:<name>` expands a group; `group:<name>=<new>` also renames it.
                    if let Some(spec) = view.strip_prefix("group:") {
                        let (name, rename) = spec.split_once('=').unwrap_or((spec, ""));
                        self.tab = WorkflowTab::Textures;
                        let index = self.texture.document.as_ref().and_then(|document| {
                            document.scan().groups.iter().position(|group| group.base_name == name)
                        });
                        if let (Some(index), Some(document)) = (index, self.texture.document.as_mut()) {
                            if !rename.is_empty() {
                                let _ = document.rename_group(index, rename);
                            }
                            let groups = document.scan().groups.clone();
                            self.texture.review_only = false;
                            self.open_group(index, &groups);
                        }
                    }
                }
            }
        }
        let Some(hook) = self.screenshot.as_mut() else {
            return;
        };
        hook.settled_frames += 1;
        if hook.settled_frames >= 60 {
            hook.requested = true;
            context.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::default()));
        }
    }
}

/// A single-line path field with a trailing `Browse…` button.
/// Returns `(text_changed, browse_clicked)`.
fn path_row(
    ui: &mut egui::Ui,
    salt: &str,
    value: &mut String,
    browse_label: &str,
) -> (bool, bool) {
    let mut changed = false;
    let mut browse = false;
    ui.push_id(salt, |ui| {
        // Right-to-left: the button takes its natural width, the field the rest.
        let row = egui::vec2(ui.available_width(), ui.spacing().interact_size.y);
        ui.allocate_ui_with_layout(row, egui::Layout::right_to_left(egui::Align::Center), |ui| {
            browse = ui.button(browse_label).clicked();
            changed = ui
                .add(
                    TextEdit::singleline(value).desired_width(ui.available_width().max(120.0)),
                )
                .changed();
        });
    });
    (changed, browse)
}

/// A fixed-width, vertically centred grid cell so the groups-table header and
/// rows line up column-for-column regardless of content. Width is clamped
/// (min == max) so a long label truncates instead of expanding the cell and
/// pushing later columns out of alignment. Returns the allocated cell rect so
/// the caller can paint a full-row background behind the whole row.
fn fixed_cell(
    ui: &mut egui::Ui,
    width: f32,
    height: f32,
    main_align: egui::Align,
    add: impl FnOnce(&mut egui::Ui),
) -> egui::Rect {
    let layout = egui::Layout::left_to_right(egui::Align::Center).with_main_align(main_align);
    ui.allocate_ui_with_layout(egui::vec2(width, height), layout, |ui| {
        ui.set_min_width(width);
        ui.set_max_width(width);
        ui.set_min_height(height);
        add(ui);
    })
    .response
    .rect
}

/// Action-bar button height: compact on short (small or highly scaled) screens.
fn action_height(ui: &egui::Ui, height: f32) -> f32 {
    if ui.ctx().content_rect().height() < 820.0 { 28.0 } else { height }
}

/// Bottom-bar action button; the active page's main action is accent-filled.
fn action_button(text: &str, primary: bool, width: f32, height: f32) -> egui::Button<'static> {
    if primary {
        theme::primary_button(text, height).min_size(egui::vec2(width, height))
    } else {
        egui::Button::new(RichText::new(text.to_owned()).strong().size(14.0))
            .min_size(egui::vec2(width, height))
    }
}

/// Column widths of the groups accordion for the current frame.
struct GroupWidths {
    name: f32,
    cell: f32,
    unknown: f32,
    row: f32,
}

/// What one frame of the group accordion asked for; applied after drawing.
#[derive(Default)]
struct GroupActions {
    toggle: Option<usize>,
    /// (group, texture path, source type) to show large.
    show: Option<(usize, String, String)>,
    assign: Option<(usize, String)>,
    rename: Option<(usize, String)>,
    patch: Option<usize>,
    /// Add Related for this group's textures.
    related: Option<usize>,
}

/// The group's scanned (pre-rename) name: every entry keeps the base name it
/// was grouped under, so this survives renames and re-scans.
fn original_group_name(group: &ScanGroup) -> &str {
    group
        .slots
        .values()
        .chain(group.unknown.iter())
        .map(|entry| entry.base_name.as_str())
        .next()
        .unwrap_or(&group.base_name)
}

/// A group's textures for the drawer: slots in table-column order, then any
/// other slot types, then unknowns.
fn drawer_entries(group: &ScanGroup) -> Vec<(String, String)> {
    let mut entries = Vec::new();
    for (source_type, _) in GROUP_COLUMNS {
        if let Some(entry) = group.slots.get(source_type) {
            entries.push((entry.path.clone(), source_type.to_owned()));
        }
    }
    for (source_type, entry) in &group.slots {
        if !GROUP_COLUMNS.iter().any(|(key, _)| key == source_type) {
            entries.push((entry.path.clone(), source_type.clone()));
        }
    }
    for entry in &group.unknown {
        entries.push((entry.path.clone(), "unknown".to_owned()));
    }
    entries
}

/// Comparable form of a Windows path: no `\\?\` prefix, backslashes,
/// lowercase. Scan entries may be canonicalized while the import list is not.
fn normalized_path_key(path: &str) -> String {
    path.strip_prefix(r"\\?\")
        .unwrap_or(path)
        .replace('/', "\\")
        .to_lowercase()
}

fn is_fbx(path: &Path) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("fbx"))
}

fn entry_name(entry: &ModelEntry) -> String {
    entry
        .review
        .path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("FBX")
        .to_owned()
}

/// A small colored pill label, matching the badges used for texture map types.
fn badge(ui: &mut egui::Ui, text: impl Into<String>, color: Color32) {
    ui.label(
        RichText::new(text.into())
            .small()
            .strong()
            .color(color)
            .background_color(color.linear_multiply(0.16)),
    );
}

fn split_paths(text: &str) -> Vec<PathBuf> {
    text.split(['\n', ';'])
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| PathBuf::from(value.trim_matches('"')))
        .collect()
}

fn optional_path(text: &str) -> Option<PathBuf> {
    let path = PathBuf::from(text.trim());
    (!path.as_os_str().is_empty()).then_some(path)
}

fn source_type_for_path(document: Option<&ReviewDocument>, path: &Path) -> String {
    let key = path.to_string_lossy();
    // A color map with an alpha channel sits in both `diffuse` and `alpha`;
    // report its own type rather than the derived alpha slot.
    let matches = document
        .into_iter()
        .flat_map(|document| &document.scan().groups)
        .flat_map(|group| group.slots.values().chain(group.unknown.iter()))
        .filter(|entry| entry.path.eq_ignore_ascii_case(&key))
        .collect::<Vec<_>>();
    matches
        .iter()
        .find(|entry| entry.source_type != "alpha")
        .or(matches.first())
        .map_or_else(|| "unknown".to_owned(), |entry| entry.source_type.clone())
}

/// Key of an FBX-ingested texture, in the same form as a scan entry's path.
/// The scan canonicalizes its paths, so the FBX's own spelling (relative `..`
/// parts, forward slashes, no verbatim prefix) must be canonicalized too.
fn ingested_path_key(path: &Path) -> String {
    let canonical = fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    normalized_path_key(&canonical.to_string_lossy())
}

/// True when any of the group's textures (slots or unknown) is in the
/// FBX-ingested origin set (`ingested` holds `ingested_path_key` values).
fn group_contains_ingested(group: &ScanGroup, ingested: &BTreeSet<String>) -> bool {
    group
        .slots
        .values()
        .chain(group.unknown.iter())
        .any(|entry| ingested.contains(&normalized_path_key(&entry.path)))
}

fn first_group_entry(group: &ScanGroup) -> Option<&ScanEntry> {
    group
        .slots
        .values()
        .next()
        .or_else(|| group.unknown.first())
}

fn severity_label(severity: Severity) -> &'static str {
    match severity {
        Severity::Warning => "Warning",
        Severity::Error => "Error",
    }
}

fn resolution_label(value: OutputResolution) -> String {
    match value {
        OutputResolution::Original => "Original".to_owned(),
        OutputResolution::Max(maximum) => maximum.to_string(),
    }
}

/// A link that opens `path` in Windows Explorer (not the web browser, which is
/// what a `file:///` hyperlink would do).
fn open_folder_link(ui: &mut egui::Ui, text: &str, path: &Path) {
    if ui.link(text).on_hover_text(path.display().to_string()).clicked() {
        let folder = path.to_string_lossy().replace('/', "\\");
        // explorer.exe exits non-zero even on success, so its status is ignored.
        let _ = std::process::Command::new("explorer").arg(folder).spawn();
    }
}

/// Referenced (on-disk) + embedded (extracted to a cache dir) textures pulled
/// from a loaded FBX, deduplicated by absolute path.
struct TextureIngest {
    paths: Vec<PathBuf>,
    embedded: usize,
}

fn extract_model_texture_paths(review: &ModelReview) -> Result<TextureIngest, String> {
    let model_directory = review.path.parent().unwrap_or_else(|| Path::new("."));
    let embedded_directory = embedded_texture_directory(&review.path);
    collect_model_textures(
        &review.model.materials,
        model_directory,
        &embedded_directory,
    )
}

fn collect_model_textures(
    materials: &[converter::model::MaterialRecord],
    model_directory: &Path,
    embedded_directory: &Path,
) -> Result<TextureIngest, String> {
    let mut seen = BTreeSet::new();
    let mut paths = Vec::new();
    let mut embedded = 0;
    for (index, texture) in materials
        .iter()
        .flat_map(|material| material.textures.iter())
        .enumerate()
    {
        let external = [
            PathBuf::from(&texture.absolute_filename),
            model_directory.join(&texture.relative_filename),
            model_directory.join(&texture.filename),
        ]
        .into_iter()
        .find(|path| path.is_file());
        let (path, is_embedded) = if let Some(path) = external {
            (path, false)
        } else if texture.embedded && !texture.content.is_empty() {
            fs::create_dir_all(embedded_directory).map_err(|error| {
                format!(
                    "Could not create embedded texture cache {}: {error}",
                    embedded_directory.display()
                )
            })?;
            let filename = Path::new(&texture.filename)
                .file_name()
                .filter(|name| !name.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(format!("embedded_{index}.png")));
            let path = embedded_directory.join(filename);
            fs::write(&path, &texture.content).map_err(|error| {
                format!(
                    "Could not write embedded texture {}: {error}",
                    path.display()
                )
            })?;
            (path, true)
        } else {
            continue;
        };
        let key = path.to_string_lossy().to_lowercase();
        if seen.insert(key) {
            if is_embedded {
                embedded += 1;
            }
            paths.push(path);
        }
    }
    Ok(TextureIngest { paths, embedded })
}

struct RcPathResolution {
    path: Option<PathBuf>,
    source: &'static str,
    configured_invalid: bool,
}

/// Height of the combined title / top bar.
const TITLE_BAR_H: f32 = 36.0;
/// Width of the invisible resize band along the undecorated window's edges.
const RESIZE_BAND: f32 = 5.0;

#[derive(Clone, Copy, PartialEq)]
enum WindowButton {
    Minimize,
    Maximize,
    Restore,
    Close,
}

/// A caption button (minimize / maximize / restore / close) drawn with plain
/// strokes, sized like the Windows ones; Close turns red on hover.
fn window_button(ui: &mut egui::Ui, kind: WindowButton) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(46.0, TITLE_BAR_H), Sense::click());
    let hovered = response.hovered();
    if hovered {
        let fill = if kind == WindowButton::Close {
            Color32::from_rgb(0xc4, 0x2b, 0x1c)
        } else {
            theme::PANEL3
        };
        ui.painter().rect_filled(rect, 0.0, fill);
    }
    let ink = if hovered { Color32::WHITE } else { theme::INK_SOFT };
    let stroke = Stroke::new(1.0, ink);
    let c = rect.center();
    let painter = ui.painter();
    match kind {
        WindowButton::Minimize => {
            painter.line_segment([c + egui::vec2(-5.0, 0.0), c + egui::vec2(5.0, 0.0)], stroke);
        }
        WindowButton::Maximize => {
            painter.rect_stroke(egui::Rect::from_center_size(c, egui::vec2(10.0, 10.0)), 0.0, stroke, egui::StrokeKind::Inside);
        }
        WindowButton::Restore => {
            let back = egui::Rect::from_center_size(c + egui::vec2(2.0, -2.0), egui::vec2(8.0, 8.0));
            let front = egui::Rect::from_center_size(c + egui::vec2(-1.0, 1.0), egui::vec2(8.0, 8.0));
            painter.rect_stroke(back, 0.0, stroke, egui::StrokeKind::Inside);
            painter.rect_filled(front, 0.0, if hovered { theme::PANEL3 } else { theme::PANEL2 });
            painter.rect_stroke(front, 0.0, stroke, egui::StrokeKind::Inside);
        }
        WindowButton::Close => {
            painter.line_segment([c + egui::vec2(-5.0, -5.0), c + egui::vec2(5.0, 5.0)], stroke);
            painter.line_segment([c + egui::vec2(-5.0, 5.0), c + egui::vec2(5.0, -5.0)], stroke);
        }
    }
    response
}

/// Edge resizing for the undecorated window: a thin band along each edge
/// shows the resize cursor and starts an OS resize on press. Also draws a 1 px
/// frame so the window stays distinguishable from what is behind it.
fn resize_edges(context: &egui::Context) {
    let maximized = context.input(|input| input.viewport().maximized.unwrap_or(false));
    if maximized {
        return;
    }
    let rect = context.content_rect();
    context
        .layer_painter(egui::LayerId::new(egui::Order::Foreground, Id::new("window_frame")))
        .rect_stroke(rect, 0.0, Stroke::new(1.0, theme::BORDER_STRONG), egui::StrokeKind::Inside);
    let Some(pointer) = context.input(|input| input.pointer.hover_pos()) else {
        return;
    };
    let west = pointer.x - rect.left() <= RESIZE_BAND;
    let east = rect.right() - pointer.x <= RESIZE_BAND;
    let north = pointer.y - rect.top() <= RESIZE_BAND;
    let south = rect.bottom() - pointer.y <= RESIZE_BAND;
    use egui::{CursorIcon, ResizeDirection};
    let (direction, cursor) = match (north, south, west, east) {
        (true, _, true, _) => (ResizeDirection::NorthWest, CursorIcon::ResizeNorthWest),
        (true, _, _, true) => (ResizeDirection::NorthEast, CursorIcon::ResizeNorthEast),
        (_, true, true, _) => (ResizeDirection::SouthWest, CursorIcon::ResizeSouthWest),
        (_, true, _, true) => (ResizeDirection::SouthEast, CursorIcon::ResizeSouthEast),
        (true, ..) => (ResizeDirection::North, CursorIcon::ResizeNorth),
        (_, true, ..) => (ResizeDirection::South, CursorIcon::ResizeSouth),
        (_, _, true, _) => (ResizeDirection::West, CursorIcon::ResizeWest),
        (_, _, _, true) => (ResizeDirection::East, CursorIcon::ResizeEast),
        _ => return,
    };
    context.set_cursor_icon(cursor);
    if context.input(|input| input.pointer.primary_pressed()) {
        context.send_viewport_cmd(egui::ViewportCommand::BeginResize(direction));
    }
}

/// Short name of where rc.exe was found, for "Using <source> CryEngine path".
fn rc_source_label(source: &str) -> &str {
    use converter::rc_locate::*;
    match source {
        SOURCE_REGISTRY => "registry",
        SOURCE_ENGINE_LIST => "cryengine.json",
        SOURCE_LAUNCHER => "Launcher",
        SOURCE_LEGACY => "default",
        other => other,
    }
}

/// rc.exe search, shared with `converter locate-rc`: configured path,
/// `CE_RC_EXE`, registry `ENG_RootPath`, `cryengine.json`, the Launcher's
/// `enginesDir`, then the legacy default (see `converter::rc_locate`).
fn resolve_rc_path(configured: &str) -> RcPathResolution {
    let configured = configured.trim();
    let configured = (!configured.is_empty()).then(|| Path::new(configured));
    RcPathResolution::from(converter::rc_locate::locate(configured))
}

impl From<converter::rc_locate::RcLocation> for RcPathResolution {
    fn from(location: converter::rc_locate::RcLocation) -> Self {
        Self {
            path: location.path,
            source: location.source,
            configured_invalid: location.configured_invalid,
        }
    }
}

#[cfg(test)]
fn resolve_rc_path_candidates(
    configured: &str,
    environment: Option<&Path>,
    default: &Path,
) -> RcPathResolution {
    let configured = configured.trim();
    let configured = (!configured.is_empty()).then(|| Path::new(configured));
    let installed = [(converter::rc_locate::SOURCE_LEGACY, default.to_path_buf())];
    RcPathResolution::from(converter::rc_locate::locate_among(configured, environment, &installed))
}

#[cfg(test)]
mod ingest_tests {
    use super::*;
    use converter::model::{MaterialRecord, TextureRef};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn texture(filename: &str, absolute: &str, embedded: bool, content: &[u8]) -> TextureRef {
        TextureRef {
            material_prop: "prop".to_owned(),
            shader_prop: "Diffuse".to_owned(),
            filename: filename.to_owned(),
            absolute_filename: absolute.to_owned(),
            relative_filename: filename.to_owned(),
            embedded,
            content_size: content.len(),
            content: content.to_vec(),
        }
    }

    fn material(textures: Vec<TextureRef>) -> MaterialRecord {
        MaterialRecord {
            name: "Mat".to_owned(),
            typed_id: 0,
            element_id: 0,
            textures,
        }
    }

    #[test]
    fn collect_dedups_references_and_counts_embedded() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("texproc-gui-ingest-{}-{nonce}", std::process::id()));
        let embedded_dir = dir.join("embedded");
        fs::create_dir_all(&dir).unwrap();
        let on_disk = dir.join("wood_diffuse.png");
        fs::write(&on_disk, b"png").unwrap();
        let on_disk_str = on_disk.to_string_lossy().into_owned();

        let materials = vec![
            material(vec![
                texture("wood_diffuse.png", &on_disk_str, false, b""),
                // Duplicate reference to the same file → deduped.
                texture("wood_diffuse.png", &on_disk_str, false, b""),
                // Missing on disk, not embedded → skipped entirely.
                texture("gone_normal.png", r"D:\missing\gone_normal.png", false, b""),
            ]),
            material(vec![
                // Embedded blob → extracted to the cache dir, counted.
                texture("emb_spec.png", "", true, b"embedded-bytes"),
            ]),
        ];

        let ingest = collect_model_textures(&materials, &dir, &embedded_dir).unwrap();
        assert_eq!(ingest.paths.len(), 2, "one referenced + one embedded");
        assert_eq!(ingest.embedded, 1);
        assert!(embedded_dir.join("emb_spec.png").is_file());

        fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
mod physicalize_tests {
    use super::*;

    #[test]
    fn seed_defaults_every_material_to_no() {
        let seeded = seed_default_physicalize(["Body", "Glass", "Body"]);
        assert_eq!(seeded.len(), 2, "deduped by name");
        assert_eq!(seeded.get("Body").map(String::as_str), Some("no"));
        assert_eq!(seeded.get("Glass").map(String::as_str), Some("no"));
    }

    #[test]
    fn bulk_apply_sets_only_selected_rows() {
        let mut overrides = seed_default_physicalize(["A", "B", "C"]);
        let names = ["A", "B", "C"];
        let selected = BTreeSet::from([0usize, 2]);
        apply_bulk_physicalize(&mut overrides, &names, &selected, "proxy_only");
        assert_eq!(overrides.get("A").map(String::as_str), Some("proxy_only"));
        assert_eq!(
            overrides.get("B").map(String::as_str),
            Some("no"),
            "unselected untouched"
        );
        assert_eq!(overrides.get("C").map(String::as_str), Some("proxy_only"));
    }

    #[test]
    fn bulk_apply_ignores_out_of_range_indices() {
        let mut overrides = BTreeMap::new();
        let names = ["A"];
        apply_bulk_physicalize(
            &mut overrides,
            &names,
            &BTreeSet::from([0usize, 5]),
            "obstruct",
        );
        assert_eq!(overrides.len(), 1);
        assert_eq!(overrides.get("A").map(String::as_str), Some("obstruct"));
    }

    #[test]
    fn per_model_physicalize_edits_do_not_leak_between_models() {
        // Each model-list entry owns its own physicalize map (R10 per-model state
        // isolation). Editing one model's map must never touch another's.
        let mut model_a = seed_default_physicalize(["Body", "Glass"]);
        let model_b = seed_default_physicalize(["Body", "Glass"]);
        apply_bulk_physicalize(
            &mut model_a,
            &["Body", "Glass"],
            &BTreeSet::from([0usize]),
            "proxy_only",
        );
        assert_eq!(model_a.get("Body").map(String::as_str), Some("proxy_only"));
        assert_eq!(
            model_b.get("Body").map(String::as_str),
            Some("no"),
            "the other model's physicalize is untouched"
        );
    }
}

#[cfg(test)]
mod selection_tests {
    use super::*;

    /// v2.5.0 regression: the scan canonicalizes its paths (verbatim prefix),
    /// so a raw lowercased FBX path never matched and "Export associated
    /// textures with model" silently exported the model alone.
    #[test]
    fn ingested_fbx_texture_matches_its_scanned_group() {
        let dir = std::env::temp_dir().join(format!("texproc-gui-ingest-{}", std::process::id()));
        fs::create_dir_all(dir.join("model")).unwrap();
        fs::write(dir.join("Wall_diffuse.png"), b"").unwrap();
        // As an FBX spells it: relative to the model folder, forward slashes.
        let from_fbx = dir.join("model").join("../Wall_diffuse.png");
        let scan = texproc::scan_inputs(
            &[dir.join("Wall_diffuse.png")],
            &texproc::SuffixTable::embedded().unwrap(),
        )
        .unwrap();
        let ingested = BTreeSet::from([ingested_path_key(&from_fbx)]);
        assert!(group_contains_ingested(&scan.groups[0], &ingested));
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn slot_click_path_matching_ignores_verbatim_prefix_case_and_slashes() {
        assert_eq!(
            normalized_path_key(r"\\?\C:\Tex\Atlas_ARM.png"),
            normalized_path_key("c:/tex/atlas_arm.png")
        );
        assert_ne!(
            normalized_path_key(r"C:\Tex\Atlas_arm.png"),
            normalized_path_key(r"C:\Tex\Atlas_normal.png")
        );
    }

    #[test]
    fn plain_ctrl_and_shift_clicks_match_convention() {
        let mut selected = BTreeSet::new();
        let mut anchor = None;
        // Plain click selects only.
        apply_click_selection(&mut selected, &mut anchor, 2, false, false);
        assert_eq!(selected, BTreeSet::from([2]));
        assert_eq!(anchor, Some(2));
        // Ctrl+click toggles additional rows.
        apply_click_selection(&mut selected, &mut anchor, 4, true, false);
        assert_eq!(selected, BTreeSet::from([2, 4]));
        // Ctrl+click again toggles off.
        apply_click_selection(&mut selected, &mut anchor, 2, true, false);
        assert_eq!(selected, BTreeSet::from([4]));
        // Shift+click selects the range from the anchor (last was 2).
        apply_click_selection(&mut selected, &mut anchor, 0, false, false);
        apply_click_selection(&mut selected, &mut anchor, 3, false, true);
        assert_eq!(selected, BTreeSet::from([0, 1, 2, 3]));
    }
}

#[cfg(test)]
mod rc_path_tests {
    use super::*;

    fn existing_file() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml")
    }

    #[test]
    fn configured_rc_path_has_highest_priority() {
        let configured = existing_file();
        let environment = existing_file();
        let default = existing_file();
        let resolution =
            resolve_rc_path_candidates(&configured.to_string_lossy(), Some(&environment), &default);

        assert_eq!(resolution.path.as_deref(), Some(configured.as_path()));
        assert_eq!(resolution.source, "RC Path");
        assert!(!resolution.configured_invalid);
    }

    #[test]
    fn invalid_configured_path_falls_back_to_environment() {
        let environment = existing_file();
        let default = existing_file();
        let resolution =
            resolve_rc_path_candidates("missing-configured-rc.exe", Some(&environment), &default);

        assert_eq!(resolution.path.as_deref(), Some(environment.as_path()));
        assert_eq!(resolution.source, "CE_RC_EXE");
        assert!(resolution.configured_invalid);
    }

    #[test]
    fn missing_all_rc_candidates_is_explicit() {
        let resolution = resolve_rc_path_candidates(
            "missing-configured-rc.exe",
            Some(Path::new("missing-environment-rc.exe")),
            Path::new("missing-default-rc.exe"),
        );

        assert!(resolution.path.is_none());
        assert_eq!(resolution.source, "");
        assert!(resolution.configured_invalid);
    }

    #[test]
    fn crash_log_appends_timestamped_records() {
        let path = std::env::temp_dir().join(format!(
            "texproc-gui-crashlog-{}-{}.log",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        append_crash_log_to(&path, "first panic");
        append_crash_log_to(&path, "second panic");
        let contents = fs::read_to_string(&path).unwrap();
        assert!(contents.contains("first panic"));
        assert!(contents.contains("second panic"));
        assert!(contents.contains("[epoch "));
        // Two records appended, not overwritten.
        assert_eq!(contents.matches("[epoch ").count(), 2);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn missing_cjk_font_is_graceful_none_not_panic() {
        // A bogus path must yield None (English stays usable), never a panic.
        assert!(load_cjk_fonts(Path::new("Z:\\no-such-font.ttc")).is_none());
    }

    #[test]
    fn present_cjk_font_registers_fallback() {
        // Only asserts when the system font exists (it does on Windows CI/dev);
        // otherwise the graceful-None path above already covers correctness.
        if Path::new(CJK_FONT_PATH).is_file() {
            let fonts = load_cjk_fonts(Path::new(CJK_FONT_PATH)).expect("font loads");
            assert!(fonts.font_data.contains_key("cjk_fallback"));
            assert!(fonts.families[&egui::FontFamily::Proportional]
                .iter()
                .any(|name| name == "cjk_fallback"));
        }
    }
}
