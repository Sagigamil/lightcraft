#![forbid(unsafe_code)]
use super::platform::Bridge;
use eframe::egui;
use lightcraft_catalog::{FsStore, Store};
use lightcraft_engine::{
    Session,
    import::{ImportJob, ImportOptions, Prepared, commit_prepared},
};
use lightcraft_ui_egui::panels::notices::{NOT_IMPORTED, Notice, SETTINGS_FILE_PROBLEM, SYNC_PROBLEM};
use lightcraft_ui_egui::{LightcraftApp, Services, UiState};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{Receiver, TryRecvError, channel},
    },
    time::{Duration, Instant},
};

use super::sources::Names;

#[cfg(all(feature = "sam3", feature = "mobilesam"))]
compile_error!("enable exactly one AI engine: `sam3` or `mobilesam` (or neither for the Lite build)");

struct ImportResult {
    prepared: Prepared,
    options: ImportOptions,
    now: String,
    /// The album the photos also go to (an album's Add Photos from Folderג€¦).
    album: Option<u64>,
}

/// Upload rate for the progress strip.
fn speed_text(bytes_per_sec: f64) -> String {
    if bytes_per_sec >= 1_000_000.0 {
        format!("{:.1} MB/s", bytes_per_sec / 1_000_000.0)
    } else if bytes_per_sec >= 1_000.0 {
        format!("{:.0} KB/s", bytes_per_sec / 1_000.0)
    } else {
        "0 KB/s".into()
    }
}

/// Remaining upload time at the current rate, e.g. `1h 05m`. `None` until the rate is known or
/// when only verification is left.
fn eta_text(remaining: u64, bytes_per_sec: f64) -> Option<String> {
    if remaining == 0 || bytes_per_sec < 1.0 {
        return None;
    }
    let secs = (remaining as f64 / bytes_per_sec).ceil() as u64;
    Some(match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m {:02}s", secs / 60, secs % 60),
        3600..=86399 => format!("{}h {:02}m", secs / 3600, (secs % 3600) / 60),
        _ => format!("{}d {}h", secs / 86400, (secs % 86400) / 3600),
    })
}

fn size_text(bytes: u64) -> String {
    if bytes >= 1_000_000_000 {
        format!("{:.1} GB", bytes as f64 / 1_000_000_000.0)
    } else if bytes >= 1_000_000 {
        format!("{:.1} MB", bytes as f64 / 1_000_000.0)
    } else if bytes >= 1_000 {
        format!("{:.0} KB", bytes as f64 / 1_000.0)
    } else {
        format!("{bytes} B")
    }
}

/// Append one line to the library's `sync-log.txt`, so a run that stops with the screen locked can
/// be diagnosed afterwards (the app's settings window shows the tail). Keeps the file bounded.
fn log_sync(path: &Option<std::path::PathBuf>, line: &str) {
    let Some(path) = path else { return };
    use std::io::Write;
    let stamp = lightcraft_catalog::rules::now();
    let clock = stamp.get(11..19).unwrap_or(stamp.as_str());
    if let Ok(meta) = std::fs::metadata(path)
        && meta.len() > 128 * 1024
        && let Ok(text) = std::fs::read_to_string(path)
    {
        // Keep the newest lines; the file would otherwise grow without bound.
        let tail: Vec<&str> = text.lines().rev().take(300).collect();
        let body = tail.into_iter().rev().collect::<Vec<_>>().join("\n");
        let _ = std::fs::write(path, format!("{body}\n"));
    }
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "[{clock}] {line}");
    }
}

/// What the next album-destination folder pick is for.
enum DestinationPick {
    Sync(u64),
    Add,
}

/// The parent folder shared by every configured album, used when an older session has no saved
/// base folder. Returns empty when the albums live under different parents.
fn common_album_base(records: &[lightcraft_engine::destinations::DestinationRecord]) -> String {
    let mut base: Option<String> = None;
    for record in records {
        let path = record.config.path.trim_end_matches('/');
        let Some((parent, _)) = path.rsplit_once('/') else { return String::new() };
        if parent.is_empty() {
            return String::new();
        }
        match &base {
            Some(existing) if !existing.eq_ignore_ascii_case(parent) => return String::new(),
            _ => base = Some(parent.to_string()),
        }
    }
    base.unwrap_or_default()
}

struct SyncOutcome {
    album: u64,
    result: Result<lightcraft_engine::destinations::DestinationJobResult, String>,
}

#[derive(Default)]
struct SyncProgress {
    completed: AtomicU64,
    total: AtomicU64,
    files: AtomicU64,
    total_files: AtomicU64,
    stage: AtomicU64,
    retrying: AtomicU64,
}

struct SyncJob {
    album: u64,
    name: String,
    rx: Receiver<SyncOutcome>,
    progress: Arc<SyncProgress>,
}

#[derive(Default)]
struct NotifySample {
    bytes: u64,
    at: Option<Instant>,
    rate: f64,
}

#[derive(Default)]
struct UgreenUi {
    open: bool,
    alias: String,
    user: String,
    password: String,
    otp: String,
    token_id: Option<String>,
    folder: String,
    /// Total upload workers shared by all running albums.
    workers: usize,
    /// How many albums may sync concurrently.
    albums_at_once: usize,
    roots: Vec<lightcraft_ugreen::Entry>,
    status: String,
    error: Option<String>,
    auto_sync: bool,
}

struct App {
    inner: LightcraftApp,
    bridge: Arc<Bridge>,
    ugreen: super::ugreen::UgreenState,
    ugreen_ui: UgreenUi,
    connect_rx: Option<Receiver<Result<super::ugreen::Connect, String>>>,
    /// Album jobs running concurrently; the engine's shared upload gate caps their total workers.
    sync_jobs: Vec<SyncJob>,
    /// Albums waiting for a free job slot.
    sync_queue: VecDeque<u64>,
    /// Upload-rate sample: bytes at `speed_at`, smoothed bytes/second.
    speed_bytes: u64,
    /// Verified bytes at `speed_at`, the second basis for the rate (see [`Self::poll`]).
    speed_verified: u64,
    speed_at: Instant,
    speed: f64,
    /// When the current batch of sync jobs started; the ETA uses the average progress since then,
    /// so it also advances while a photo is being verified (the readback download).
    sync_started: Instant,
    /// Last soft-keyboard state sent to Android; `None` forces one sync on the first frame.
    ime_wanted: Option<bool>,
    /// How much of the window the soft keyboard covers, in points, and when it was last asked.
    /// Android does not resize the window for the IME, so the app ends its viewport above it.
    keyboard_inset: f32,
    keyboard_inset_at: f64,
    /// Android's battery-optimization exemption: `None` until asked. Without it several OEM builds
    /// stop a foreground service soon after the screen locks.
    battery_exempt: Option<bool>,
    pending_uploads: super::auto_sync::Pending,
    destination_pick: Option<DestinationPick>,
    /// Albums found by `destination.discover`, offered in a small window.
    destination_albums: Vec<Value>,
    destination_root: Option<String>,
    store: FsStore,
    saved: Vec<u8>,
    last_save: Instant,
    last_poll: Instant,
    recursive: bool,
    names: Names,
    importing: Option<Receiver<ImportResult>>,
    cancel: Arc<AtomicBool>,
    gesture: super::gestures::ViewerGesture,
    touches: usize,
    /// Where each finger that is down began, so a press that travels is a scroll, not a tap.
    touch_origins: Vec<(egui::TouchId, egui::Pos2)>,
    /// A finger has travelled since the first one went down: the touches are a drag, not a tap.
    touches_moved: bool,
    /// Where the finger is now: a long press needs it still (a drag is not a menu).
    touch_at: egui::Pos2,
    /// The last quick tap of a single finger (when, where): a second one near it is a double tap,
    /// which the framework's press machine (0.3 s, a mouse's speed) never counts.
    last_tap: Option<(f64, egui::Pos2)>,
    panel_touch: lightcraft_ui_egui::PanelTouch,
    /// A single finger held still: when it went down, where, and whether its menu already fired.
    long_press: Option<(f64, egui::Pos2, bool)>,
    /// Two fingers down together: when the second went down, where the first is, and whether the
    /// menu already fired (a two-finger tap stands for a right-click).
    two_finger: Option<(f64, egui::Pos2, bool)>,
    /// Moves the finger of the current gesture has made (diagnostics: `ui.inspect` → `hostDiag`).
    touch_moves: usize,
    /// Until when a two-finger gesture owns its clicks: its first finger's release becomes a click
    /// (which would zoom the loupe or open a grid photo) that the input may deliver a frame or two
    /// after the last finger lifted, so the flag outlives the touches by a moment.
    multi_touch_until: f64,
    original_before: Option<lightcraft_ui_egui::state::BeforeAfter>,
    /// When the touch in a focused text field started (a long press opens its edit menu).
    ime_press: Option<(f64, egui::Pos2)>,
    /// Where the text field's Paste/Select all menu is shown.
    ime_menu: Option<egui::Pos2>,
    /// Last soft-keyboard model sent to Android: (caret, selection start, selection end), in chars.
    ime_model: Option<(usize, usize, usize)>,
    /// Events from the text-field menu, delivered at the start of the next frame (the menu is
    /// drawn after the fields have already handled this frame's input).
    ime_pending: Vec<egui::Event>,
    /// Renders that stay on the window's GPU (see `screen`), installed once the engine has adopted
    /// the window's device: until then renders come back as pixels, as they always did.
    screen_textures: Option<Box<dyn lightcraft_ui_egui::render::ScreenTextures>>,
    /// An AI model extraction failure to show once (the copy runs off the UI thread).
    model_error: Arc<std::sync::Mutex<Option<String>>>,
}

/// SAM 3's vision backbone on the Hexagon NPU (the SAM 3 edition's QNN chain).
///
/// The Rust worker hands over the preprocessed image; Java extracts the context binaries once
/// and `libqnn_chain.so` runs stem + two 16-block chunks on the HTP, returning the token
/// tensor. The neck and decoder stay in the Rust engine, and any failure falls back to the
/// CPU backbone in the worker.
#[cfg(all(feature = "sam3", not(feature = "mobilesam"), target_os = "android"))]
struct NpuEncoder {
    bridge: Arc<Bridge>,
    dir: std::path::PathBuf,
    input: std::path::PathBuf,
    output: std::path::PathBuf,
}

#[cfg(all(feature = "sam3", not(feature = "mobilesam"), target_os = "android"))]
impl lightcraft_engine::segment::BackboneEncoder for NpuEncoder {
    fn encode(&self, pixels: &[f32]) -> std::result::Result<Vec<f32>, String> {
        const GRID: usize = 72;
        const HIDDEN: usize = 1024;
        let n = GRID * GRID * HIDDEN;
        let fail = |what: &str, e: &dyn std::fmt::Display| format!("Hexagon NPU {what}: {e}");
        std::fs::create_dir_all(&self.dir).map_err(|e| fail("folder", &e))?;
        // The Java side reads the raw f32 tensor; Android is little-endian (aarch64).
        let mut bytes = Vec::with_capacity(pixels.len() * 4);
        for v in pixels {
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        std::fs::write(&self.input, &bytes).map_err(|e| fail("input", &e))?;
        let reply = self.bridge.call(json!({
            "op": "qnnEncode",
            "input": self.input.to_string_lossy(),
            "output": self.output.to_string_lossy(),
        }))?;
        let ms = reply.get("ms").and_then(Value::as_u64).unwrap_or(0);
        let raw = std::fs::read(&self.output).map_err(|e| fail("output", &e))?;
        if raw.len() != n * 4 {
            return Err(format!("Hexagon NPU returned {} bytes, expected {}", raw.len(), n * 4));
        }
        // NHWC (the graph's layout) to NCHW (what the neck expects).
        let mut tokens = vec![0f32; n];
        for (i, px) in raw.chunks_exact(4 * HIDDEN).enumerate() {
            for c in 0..HIDDEN {
                let b = &px[c * 4..c * 4 + 4];
                tokens[c * GRID * GRID + i] = f32::from_le_bytes([b[0], b[1], b[2], b[3]]);
            }
        }
        log::info!("SAM 3 vision backbone on the Hexagon NPU: {ms} ms");
        Ok(tokens)
    }
}

/// MobileSAM on the device: the encoder on the Hexagon HTP, the prompt decoder on the QNN CPU
/// backend. Java extracts the two contexts on first use; Rust writes the image and prompt tensors
/// and reads the embeddings and mask back. The masking UI and the mask representation are the
/// same as with SAM 3.
#[cfg(all(feature = "mobilesam", target_os = "android"))]
struct MobileSamQnn {
    bridge: Arc<Bridge>,
    dir: std::path::PathBuf,
    image: std::path::PathBuf,
    embeddings: std::path::PathBuf,
    points: std::path::PathBuf,
    labels: std::path::PathBuf,
    mask: std::path::PathBuf,
    score: std::path::PathBuf,
}

#[cfg(all(feature = "mobilesam", target_os = "android"))]
fn f32_bytes(values: &[f32]) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(values.len() * 4);
    for v in values {
        bytes.extend_from_slice(&v.to_le_bytes());
    }
    bytes
}

#[cfg(all(feature = "mobilesam", target_os = "android"))]
fn f32_values(bytes: &[u8]) -> Vec<f32> {
    bytes.chunks_exact(4).map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])).collect()
}

#[cfg(all(feature = "mobilesam", target_os = "android"))]
impl lightcraft_engine::segment::MobileSamRuntime for MobileSamQnn {
    fn encode(&self, image: &[f32]) -> std::result::Result<Vec<f32>, String> {
        const N: usize = 64 * 64 * 256;
        std::fs::create_dir_all(&self.dir).map_err(|e| format!("MobileSAM folder: {e}"))?;
        std::fs::write(&self.image, f32_bytes(image)).map_err(|e| format!("MobileSAM image: {e}"))?;
        let reply = self.bridge.call(json!({
            "op": "mobileSamEncode",
            "input": self.image.to_string_lossy(),
            "output": self.embeddings.to_string_lossy(),
        }))?;
        let ms = reply.get("ms").and_then(Value::as_u64).unwrap_or(0);
        let raw = std::fs::read(&self.embeddings).map_err(|e| format!("MobileSAM embeddings: {e}"))?;
        if raw.len() != N * 4 {
            return Err(format!("MobileSAM returned {} embedding bytes, expected {}", raw.len(), N * 4));
        }
        log::info!("MobileSAM encoder: {ms} ms");
        Ok(f32_values(&raw))
    }

    fn decode(&self, embeddings: &[f32], points: &[(f32, f32, bool)]) -> std::result::Result<Vec<(Vec<f32>, f32)>, String> {
        const M: usize = 256 * 256;
        const N: usize = 4; // SAM's single-mask token plus three multimask outputs
        let mut coords = Vec::with_capacity(points.len() * 2);
        let mut labels = Vec::with_capacity(points.len());
        for (x, y, positive) in points {
            coords.push(*x);
            coords.push(*y);
            labels.push(if *positive { 1.0 } else { 0.0 });
        }
        std::fs::write(&self.embeddings, f32_bytes(embeddings)).map_err(|e| format!("MobileSAM embeddings: {e}"))?;
        std::fs::write(&self.points, f32_bytes(&coords)).map_err(|e| format!("MobileSAM points: {e}"))?;
        std::fs::write(&self.labels, f32_bytes(&labels)).map_err(|e| format!("MobileSAM labels: {e}"))?;
        let reply = self.bridge.call(json!({
            "op": "mobileSamDecode",
            "embeddings": self.embeddings.to_string_lossy(),
            "points": self.points.to_string_lossy(),
            "labels": self.labels.to_string_lossy(),
            "mask": self.mask.to_string_lossy(),
            "score": self.score.to_string_lossy(),
        }))?;
        let ms = reply.get("ms").and_then(Value::as_u64).unwrap_or(0);
        let raw = std::fs::read(&self.mask).map_err(|e| format!("MobileSAM mask: {e}"))?;
        if raw.len() != N * M * 4 {
            return Err(format!("MobileSAM returned {} mask bytes, expected {}", raw.len(), N * M * 4));
        }
        let score_bytes = std::fs::read(&self.score).map_err(|e| format!("MobileSAM score: {e}"))?;
        if score_bytes.len() != N * 4 {
            return Err("MobileSAM returned no scores".into());
        }
        let masks = f32_values(&raw);
        let scores = f32_values(&score_bytes);
        log::info!("MobileSAM decoder: {ms} ms");
        Ok((0..N).map(|i| (masks[i * M..(i + 1) * M].to_vec(), scores[i])).collect())
    }
}

pub fn run(android: android_activity::AndroidApp) -> Result<(), String> {
    let dir = android.internal_data_path().ok_or("Android internal data directory is unavailable")?;
    let bridge = Bridge::new(android.clone())?;
    lightcraft_engine::memory::set_budget(512 << 20);
    let mut session = Session::new().with_system_clock();
    session.open_library(dir.join("library"), false).map_err(|e| e.to_string())?;
    // AI masks. The SAM 3 flavor embeds the point-prompt checkpoint and the chained QNN
    // contexts; the MobileSAM flavor embeds its encoder/decoder contexts. Both are extracted
    // into app-private storage on first use; nothing is downloaded and no network permission
    // is needed. The Lite flavor compiles no AI engine at all.
    let model_error: Arc<std::sync::Mutex<Option<String>>> = Arc::default();
    #[cfg(feature = "sam")]
    {
        #[cfg(all(feature = "sam3", not(feature = "mobilesam")))]
        {
            let model_dir = dir.join("models").join("sam3");
            session.segmenter.dir = Some(model_dir.clone());
            session.segmenter.embedded = true;
            #[cfg(target_os = "android")]
            {
                // The NPU chain's contexts live beside the checkpoint (extracted on first use).
                let qnn = model_dir.join("qnn");
                session.segmenter.npu = Some(Arc::new(NpuEncoder {
                    bridge: bridge.clone(),
                    dir: qnn.clone(),
                    input: qnn.join("input.raw"),
                    output: qnn.join("tokens.raw"),
                }));
            }
            let b = bridge.clone();
            let error = model_error.clone();
            std::thread::Builder::new()
                .name("sam3-assets".into())
                .spawn(move || match b.call(json!({"op":"extractModel"})) {
                    Ok(v) => log::info!("AI model assets ready: {v}"),
                    Err(e) => {
                        log::error!("AI model asset extraction failed: {e}");
                        if let Ok(mut slot) = error.lock() {
                            *slot = Some(format!("The AI model could not be prepared: {e}"));
                        }
                    }
                })
                .map_err(|e| format!("could not start AI model extraction: {e}"))?;
        }
        #[cfg(feature = "mobilesam")]
        {
            let model_dir = dir.join("models").join("mobilesam");
            session.segmenter.dir = Some(model_dir.clone());
            session.segmenter.embedded = true;
            #[cfg(target_os = "android")]
            {
                session.segmenter.mobile = Some(Arc::new(MobileSamQnn {
                    bridge: bridge.clone(),
                    dir: model_dir.clone(),
                    image: model_dir.join("image.raw"),
                    embeddings: model_dir.join("embeddings.raw"),
                    points: model_dir.join("points.raw"),
                    labels: model_dir.join("labels.raw"),
                    mask: model_dir.join("mask.raw"),
                    score: model_dir.join("score.raw"),
                }));
            }
        }
    }
    let names: Names = Arc::default();
    // A saved keepalive UGREENlink session is restored without asking for the password again.
    let ugreen = super::ugreen::UgreenState::default();
    if let Ok(true) = ugreen.load(&bridge) {
        log::info!("UGREENlink session restored");
    }
    let b = bridge.clone();
    let u = ugreen.clone();
    let read: lightcraft_engine::merge::ByteReader = Arc::new(move |uri| if uri.starts_with("ugreen://") { u.read_uri(uri) } else { b.read(uri) });
    super::sources::configure(&mut session, read, names.clone());
    let b = bridge.clone();
    let u = ugreen.clone();
    session.media.availability.set_probe(Arc::new(move |uri| {
        if uri.starts_with("ugreen://") {
            u.exists_uri(uri)
        } else {
            // A failed bridge call is "couldn't check", never "gone": the render worker and the
            // grid must keep assuming a `content://` original is there and open it themselves.
            b.call(json!({"op":"exists", "uri":uri})).ok().and_then(|v| v.get("exists").and_then(Value::as_bool))
        }
    }));
    // Destination-backed albums: SAF documents or UGREENlink, never a raw Path::exists or File read.
    let staging = dir.join("destination-staging");
    let saf = Arc::new(super::destinations::SafDestinationIo::new(bridge.clone(), staging));
    session.set_destination_io(Arc::new(super::ugreen::AndroidDestinationIo { saf, ugreen: ugreen.clone() }));
    let b = bridge.clone();
    let staging = dir.join("exports");
    std::fs::create_dir_all(&staging).map_err(|e| e.to_string())?;
    let sequence = AtomicU64::new(0);
    let writer: lightcraft_ui_egui::SharedWrite = Arc::new(move |path, bytes| {
        let name = super::storage::export_name(path)?;
        let file = staging.join(format!("export-{}", sequence.fetch_add(1, Ordering::Relaxed)));
        std::fs::write(&file, bytes).map_err(|e| e.to_string())?;
        let result = b.call(json!({"op":"export", "path":file, "name":name})).map(|_| ());
        let _ = std::fs::remove_file(file);
        result
    });
    let sync_writer = writer.clone();
    let b = bridge.clone();
    let presets = bridge.clone();
    let keywords = bridge.clone();
    let save_keywords = bridge.clone();
    let browser = bridge.clone();
    let locate_bridge = bridge.clone();
    let destination_bridge = bridge.clone();
    let services = Services {
        pick_preset_files: Some(Box::new(move || {
            let _ = presets.call(json!({"op":"pickPresets"}));
            Vec::new()
        })),
        pick_keyword_list: Some(Box::new(move || {
            let _ = keywords.call(json!({"op":"pickKeywords"}));
            Vec::new()
        })),
        save_keyword_list: Some(Box::new(move |_| {
            let _ = save_keywords.call(json!({"op":"keywordDestination"}));
            None
        })),
        open_url: Some(Box::new(move |url| browser.call(json!({"op":"browser", "url":url})).map(|_| ()))),
        pick_export_folder: Some(Box::new(move || {
            let _ = destination_bridge.call(json!({"op":"destination"}));
            None
        })),
        write_shared: Some(writer),
        write: Some(Box::new(move |p, bytes| sync_writer(p, bytes))),
        pick_files: Some(Box::new(move || {
            let _ = b.call(json!({"op":"open"}));
            vec![]
        })),
        // an album's Add Photos from Folder… comes back to us (`request_folder_import`): SAF picks
        locate_document: Some(Box::new(move |id| locate_bridge.call(json!({"op":"locate", "id":id})).map(|_| ()))),
        host_folder_import: true,
        // Sync Now / Resume sync ask for `request_sync`, and we start the background job.
        host_sync: true,
        ..Default::default()
    };
    let mut inner = LightcraftApp::new(session, services);
    inner.renderer = lightcraft_ui_egui::render::Renderer::with_worker_threads(2);
    let mut store = FsStore::open(&dir).map_err(|e| e.to_string())?;
    let auto_sync = store.read("ugreen-auto-sync").map_err(|e| e.to_string())?.as_deref() != Some(b"off");
    let saved = store.read("ui.json").map_err(|e| e.to_string())?.unwrap_or_default();
    let mut tablet_previews = false;
    if !saved.is_empty() {
        // The tablet did not go through the desktop's settings migration, so an arrangement
        // saved before the current docking generation (a Presets column of its own, wider than
        // the screen) has to be dropped here or it is never rebuilt.
        let loaded: Result<UiState, String> = match serde_json::from_slice::<Value>(&saved) {
            Ok(Value::Object(mut fields)) => {
                tablet_previews = fields.get("tabletPreviewDefaults").and_then(Value::as_bool).unwrap_or(false);
                lightcraft_ui_egui::docking::drop_outdated(&mut fields);
                serde_json::from_value(Value::Object(fields)).map_err(|e| e.to_string())
            }
            Ok(_) => Err("the saved settings are not an object".into()),
            Err(e) => Err(e.to_string()),
        };
        match loaded {
            Ok(ui) => inner.ui = ui.sanitized(),
            Err(e) => {
                store.write_atomic("ui.corrupt.json", &saved).map_err(|e| e.to_string())?;
                inner.notices.push(Notice::new(SETTINGS_FILE_PROBLEM, format!("Saved layout could not be read; preserved ui.corrupt.json: {e}")));
            }
        }
    } else {
        inner.ui.settings.memory_mb = 512;
        inner.ui.settings.preview_limit = 1600;
    }
    // a tablet cannot hover: show the eye on every Edit section header
    inner.ui.touch_ui = true;
    super::storage::init_previews(&mut inner.ui, tablet_previews);
    // The tablet is narrow: Presets shares the Tools column as a tab (never a second column,
    // which ran off the screen). Show that tab so presets stay one tap away.
    inner.ui.presets = true;
    inner.ui.left_width = 200.0;
    inner.ui.right_width = 300.0;
    if matches!(inner.ui.view, lightcraft_ui_egui::state::ViewMode::Detail) {
        inner.ui.left_panel = false;
    }
    let destination = bridge.call(json!({"op":"exportDestination"}))?;
    super::storage::set_export_destination(&mut inner, destination.get("value").and_then(Value::as_str).unwrap_or_default());
    // Several OEM builds stop a foreground service shortly after the screen locks unless the app
    // is exempt from battery optimization; ask once on the first sync (and from the settings).
    let battery_exempt = bridge.call(json!({"op":"batteryExempt"})).ok().and_then(|value| value.get("value").and_then(Value::as_bool));
    let mut options = eframe::NativeOptions { android_app: Some(android), ..Default::default() };
    if let eframe::egui_wgpu::WgpuSetup::CreateNew(setup) = &mut options.wgpu_options.wgpu_setup {
        setup.device_descriptor = Arc::new(|adapter| eframe::wgpu::DeviceDescriptor {
            label: Some("LightCraft Android UI"),
            required_limits: eframe::wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits()),
            ..Default::default()
        });
    }
    bridge.call(json!({"op":"refresh", "recursive":false}))?;
    eframe::run_native(
        "LightCraft",
        options,
        Box::new(move |cc| {
            #[cfg(any(debug_assertions, feature = "control"))]
            {
                inner = inner.with_control(crate::control_server::start(7980, cc.egui_ctx.clone()));
            }
            let ctx = cc.egui_ctx.clone();
            // The framework runtime must be installed before this context's first pass: it routes
            // pointer and touch input to the dialog layers and mounts the app shell (the desktop
            // and web hosts do the same). Without it the UI draws but nothing is clickable.
            inner.try_install_framework(&cc.egui_ctx)?;
            let wake: Arc<dyn Fn() + Send + Sync> = Arc::new(move || ctx.request_repaint());
            inner.session.media.availability.run_in_background(wake.clone());
            inner.session.media.smart_availability.run_in_background(wake);
            let mut folder = ugreen.folder();
            if folder.is_empty() {
                // Upgrade path: older sessions stored no base, but every album already has a
                // folder under the same NAS parent (e.g. /volume1/LightCraft/<album>).
                folder = common_album_base(&inner.session.destinations.records);
                if !folder.is_empty() {
                    ugreen.set_folder(&folder);
                }
            }
            let ugreen_ui = UgreenUi {
                alias: ugreen.alias().unwrap_or_default(),
                folder,
                workers: ugreen.workers(),
                albums_at_once: ugreen.albums_at_once(),
                status: if ugreen.is_connected() { "Connected".into() } else { "Not connected".into() },
                auto_sync,
                ..Default::default()
            };
            // Renders on the window's GPU instead of a second Vulkan device whose results are
            // copied back pixel by pixel (see `screen`). The engine adopts the device on its own
            // thread; `ui` installs the texture sink once it has.
            let screen_textures = cc.wgpu_render_state.as_ref().map(|rs| super::screen::adopt_window_device(rs, &cc.egui_ctx));
            Ok(Box::new(App {
                inner,
                screen_textures,
                bridge,
                ugreen,
                ugreen_ui,
                connect_rx: None,
                sync_jobs: Vec::new(),
                sync_queue: VecDeque::new(),
                speed_bytes: 0,
                speed_verified: 0,
                speed_at: Instant::now(),
                speed: 0.0,
                sync_started: Instant::now(),
                ime_wanted: None,
                keyboard_inset: 0.0,
                keyboard_inset_at: 0.0,
                battery_exempt,
                pending_uploads: Default::default(),
                destination_pick: None,
                destination_albums: Vec::new(),
                destination_root: None,
                store,
                saved,
                last_save: Instant::now(),
                last_poll: Instant::now(),
                recursive: false,
                names,
                importing: None,
                cancel: Arc::new(AtomicBool::new(false)),
                gesture: Default::default(),
                touches: 0,
                touch_origins: Vec::new(),
                touches_moved: false,
                touch_at: egui::Pos2::ZERO,
                last_tap: None,
                panel_touch: Default::default(),
                long_press: None,
                two_finger: None,
                multi_touch_until: 0.0,
                touch_moves: 0,
                original_before: None,
                ime_press: None,
                ime_menu: None,
                ime_model: None,
                ime_pending: Vec::new(),
                model_error,
            }))
        }),
    )
    .map_err(|e| e.to_string())
}

impl App {
    /// Record one line of what this host saw of its own input, for `ui.inspect` → `hostDiag`
    /// (only the last few stay).
    fn diag(&mut self, line: String) {
        const KEEP: usize = 24;
        if self.inner.host_diag.len() >= KEEP {
            self.inner.host_diag.remove(0);
        }
        self.inner.host_diag.push(line);
    }

    /// Where the sync log lives (the library's folder), when the library is on disk.
    fn sync_log_path(&self) -> Option<std::path::PathBuf> {
        self.inner.session.library.as_ref().map(|library| library.dir.join("sync-log.txt"))
    }

    fn save(&mut self) -> Result<(), String> {
        self.inner.session.persist().map_err(|e| e.to_string())?;
        self.inner.session.save_view();
        self.inner.sync_settings_at_exit();
        let bytes = super::storage::ui_bytes(&self.inner.ui)?;
        if bytes != self.saved {
            self.store.write_atomic("ui.json", &bytes).map_err(|e| e.to_string())?;
            self.saved = bytes;
        }
        self.last_save = Instant::now();
        Ok(())
    }
    fn request(&mut self, ctx: &egui::Context, value: Value) {
        if let Err(e) = self.bridge.call(value) {
            self.inner.toast_error(ctx, e);
        }
    }
    fn import(&mut self, files: &[Value], album: Option<u64>, ctx: &egui::Context) -> Result<(), String> {
        if self.importing.is_some() {
            return Err("An import is already in progress. Cancel it or wait before rescanning.".into());
        }
        let mut paths = Vec::new();
        {
            let mut names = self.names.lock().map_err(|_| "Document index lock failed")?;
            for file in files {
                let uri = file.get("uri").and_then(Value::as_str).ok_or("Missing document URI")?;
                super::storage::validate_uri(uri)?;
                let name = file.get("name").and_then(Value::as_str).ok_or("Missing document name")?;
                names.insert(uri.into(), name.into());
                paths.push(uri.to_owned());
            }
        }
        let options = ImportOptions::default();
        let mut job = ImportJob::new(&mut self.inner.session, options.clone()).map_err(|e| e.to_string())?;
        let now = job.now().to_owned();
        self.cancel = Arc::new(AtomicBool::new(false));
        let cancel = self.cancel.clone();
        let (tx, rx) = channel();
        let ctx = ctx.clone();
        std::thread::Builder::new()
            .name("saf-import".into())
            .spawn(move || {
                let prepared = job.prepare_files(paths, &cancel);
                let _ = tx.send(ImportResult { prepared, options, now, album });
                ctx.request_repaint();
            })
            .map_err(|e| e.to_string())?;
        self.importing = Some(rx);
        Ok(())
    }
    /// The album-destination folder picker returned: configure and sync, or discover albums.
    fn handle_album_destination(&mut self, ctx: &egui::Context, root: &str) {
        match self.destination_pick.take() {
            Some(DestinationPick::Sync(id)) => {
                let name =
                    self.inner.session.catalog.album(lightcraft_catalog::AlbumId(id)).map(|a| a.name.clone()).unwrap_or_else(|| "Album".into());
                let path = lightcraft_engine::destinations::safe_folder_name(&name);
                if let Err(e) =
                    self.inner.run("destination.configure", json!({"id": id, "kind": "localFolder", "root": root, "path": path, "name": name}))
                {
                    self.inner.toast_error(ctx, e);
                    return;
                }
                self.inner.toast(ctx, format!("Syncing \"{name}\" to the destination…"));
                match self.inner.run("destination.sync", json!({"id": id, "resume": true})) {
                    Ok(v) => self.inner.toast(
                        ctx,
                        format!(
                            "Synced \"{name}\": {} verified file(s), {} bytes",
                            v.get("files").and_then(Value::as_u64).unwrap_or(0),
                            v.get("bytes").and_then(Value::as_u64).unwrap_or(0)
                        ),
                    ),
                    Err(e) => self.inner.toast_error(ctx, e),
                }
            }
            Some(DestinationPick::Add) => match self.inner.run("destination.discover", json!({"kind": "localFolder", "root": root})) {
                Ok(Value::Array(items)) if items.is_empty() => {
                    self.inner.toast_error(ctx, "No LightCraft album (album.json) was found in that folder");
                }
                Ok(Value::Array(items)) => {
                    self.destination_albums = items;
                    self.destination_root = Some(root.to_string());
                }
                Ok(_) => self.inner.toast_error(ctx, "The destination returned an unexpected answer"),
                Err(e) => self.inner.toast_error(ctx, e),
            },
            None => {}
        }
    }

    /// Connect on a worker thread with the values in the settings window; stores only the session.
    fn connect_ugreen(&mut self) {
        if self.connect_rx.is_some() {
            return;
        }
        let otp = (!self.ugreen_ui.otp.trim().is_empty()).then(|| self.ugreen_ui.otp.trim().to_string());
        let alias = self.ugreen_ui.alias.trim().to_string();
        let user = self.ugreen_ui.user.trim().to_string();
        let password = self.ugreen_ui.password.clone();
        let state = self.ugreen.clone();
        let (tx, rx) = channel();
        let spawned = std::thread::Builder::new().name("ugreen-connect".into()).spawn(move || {
            let _ = tx.send(state.connect(&alias, &user, &password, otp.as_deref()));
        });
        match spawned {
            Ok(_) => {
                self.connect_rx = Some(rx);
                self.ugreen_ui.status = "Connecting…".into();
                self.ugreen_ui.error = None;
            }
            Err(e) => {
                self.ugreen_ui.error = Some(format!("Could not start the connection: {e}"));
                self.ugreen_ui.status = "Not connected".into();
            }
        }
    }

    fn finish_connect(&mut self, result: Result<super::ugreen::Connect, String>) {
        match result {
            Ok(super::ugreen::Connect::Done(connected)) => {
                self.ugreen_ui.status = format!("Connected as {} (uid {})", connected.alias, connected.uid);
                self.ugreen_ui.error = None;
                self.ugreen_ui.token_id = None;
                self.ugreen_ui.password.clear();
                self.ugreen_ui.otp.clear();
                self.ugreen_ui.roots = connected.roots;
                if self.ugreen_ui.folder.trim().is_empty()
                    && let Some(root) = self.ugreen_ui.roots.first()
                {
                    self.ugreen_ui.folder = root.path.clone();
                }
                self.ugreen.set_folder(&self.ugreen_ui.folder);
                self.ugreen.set_workers(self.ugreen_ui.workers);
                self.ugreen.set_albums_at_once(self.ugreen_ui.albums_at_once);
                if let Err(e) = self.ugreen.save(&self.bridge) {
                    self.ugreen_ui.error = Some(format!("Session was not saved: {e}"));
                }
            }
            Ok(super::ugreen::Connect::CodeRequired { token_id, urgent_email }) => {
                self.ugreen_ui.token_id = Some(token_id);
                self.ugreen_ui.status = format!(
                    "OTP required (sent to {}) — enter the code and press Connect again",
                    urgent_email.as_deref().unwrap_or("the configured device")
                );
                self.ugreen_ui.error = None;
            }
            Err(e) => {
                self.ugreen_ui.error = Some(e);
                self.ugreen_ui.status = "Not connected".into();
            }
        }
    }

    /// An explicit sync request (Sync Now, Sync to UGREEN) clears that album's pause and starts its
    /// job. Automatic sync and the queue skip a paused album instead, so the pause survives until
    /// the user presses Sync on that album.
    fn resume_album(&mut self, id: u64) -> Result<(), String> {
        // The queue may still hold it from an earlier pause: start it directly instead.
        self.sync_queue.retain(|queued| *queued != id);
        if self.inner.session.destination_record(lightcraft_catalog::AlbumId(id)).is_some_and(|r| r.ledger.paused) {
            self.inner.run("destination.pause", json!({"id": id, "paused": false}))?;
        }
        self.sync_album_to_ugreen(id)
    }

    /// Pause every album at once: exactly what tapping "Pause sync" on each one does, persisted in
    /// each ledger. Nothing is resumed globally; an album restarts from its own Sync/Resume.
    fn pause_all_albums(&mut self) {
        self.sync_queue.clear();
        let albums: Vec<u64> = self.inner.session.destinations.records.iter().map(|r| r.album.0).collect();
        for album in albums {
            let _ = self.inner.run("destination.pause", json!({"id": album, "paused": true}));
        }
        // Release the wake/Wi-Fi locks at once; the in-flight photos finish, then the paused
        // albums' workers stop and the service closes.
        let _ = self.bridge.call(json!({"op": "syncServicePause", "paused": true}));
        let _ = self.bridge.call(json!({"op": "syncServiceUpdate", "title": "Sync paused", "completed": 0, "total": 0, "speed": 0}));
    }

    /// Create `<selected shared folder>/<album name>` and sync the album through UGREENlink.
    fn sync_album_to_ugreen(&mut self, id: u64) -> Result<(), String> {
        let capacity = usize::try_from(self.ugreen_ui.albums_at_once).unwrap_or(1).max(1);
        if self.sync_jobs.iter().any(|job| job.album == id) || self.sync_queue.contains(&id) {
            return Ok(());
        }
        // A paused album is only started through `resume_album`; never by the queue or automatic
        // sync, which filter it out but must not clear the flag as a side effect either.
        if self.inner.session.destination_record(lightcraft_catalog::AlbumId(id)).is_some_and(|r| r.ledger.paused) {
            return Ok(());
        }
        if self.sync_jobs.len() >= capacity {
            // No free album slot: queue it instead of losing the request.
            if !self.sync_queue.contains(&id) {
                self.sync_queue.push_back(id);
                let name =
                    self.inner.session.catalog.album(lightcraft_catalog::AlbumId(id)).map(|a| a.name.clone()).unwrap_or_else(|| "Album".into());
                self.ugreen_ui.status = format!("Queued \"{name}\" for sync");
            }
            return Ok(());
        }
        let connection = self.ugreen.connection().ok_or("Connect UGREENlink in the UGREEN settings first")?;
        let mut folder = self.ugreen_ui.folder.trim().to_string();
        if folder.is_empty() {
            folder = self.ugreen.folder();
        }
        let name = self.inner.session.catalog.album(lightcraft_catalog::AlbumId(id)).map(|a| a.name.clone()).ok_or("No such album")?;
        let record_path = self
            .inner
            .session
            .destination_record(lightcraft_catalog::AlbumId(id))
            .map(|record| record.config.path.clone())
            .filter(|path| !path.is_empty());
        // One base folder for every album, and the current album name is the subfolder. When the
        // base is not saved yet, derive it from the existing record's parent so a renamed album
        // gets a fresh folder instead of reusing (and colliding with) the old album's identity.
        let base = if !folder.is_empty() {
            self.ugreen.resolve_folder(&folder)?
        } else {
            record_path.as_deref().and_then(|path| path.rsplit_once('/')).map(|(parent, _)| parent.to_string()).unwrap_or_default()
        };
        let path = if base.is_empty() {
            record_path.ok_or("Choose the shared destination folder in UGREEN settings")?
        } else {
            self.ugreen_ui.folder = base.clone();
            self.ugreen.set_folder(&base);
            if self.ugreen.is_connected() {
                let _ = self.ugreen.save(&self.bridge);
            }
            format!("{}/{}", base.trim_end_matches('/'), lightcraft_engine::destinations::safe_folder_name(&name))
        };
        self.inner.run("destination.configure", json!({"id": id, "kind": "ugreenLink", "root": connection.alias, "path": path, "name": name}))?;
        self.start_sync_job(id, &name)
    }

    /// Start the detached job for an already configured destination. Used by the manual button
    /// and by the automatic debounce.
    fn start_sync_job(&mut self, id: u64, name: &str) -> Result<(), String> {
        let job = match self.inner.session.destination_job(lightcraft_catalog::AlbumId(id)) {
            Ok(job) => job,
            Err(e) => {
                return Err(e.to_string());
            }
        };
        // A new attempt clears the previous error at once: the strip then shows live progress
        // instead of the old failure, which looked like the new attempt had already failed.
        self.inner.session.destination_start(lightcraft_catalog::AlbumId(id));
        let io = self.inner.session.destination_io.clone().ok_or("Destination storage is unavailable")?;
        // Keep the process alive while the screen is locked or the app is backgrounded. The
        // service only provides lifetime/locks and the notification; the Rust worker does the work.
        let total: u64 = job.photos.iter().map(|p| p.file_size).sum();
        let service_title = format!("Syncing {name}");
        let log = self.inner.session.library.as_ref().map(|library| library.dir.join("sync-log.txt"));
        log_sync(&log, &format!("start \"{name}\": {} photo(s), {total} bytes", job.photos.len()));
        // Ask Android to exempt the app while a sync is planned: otherwise several OEM builds stop
        // the foreground service a while after the screen locks.
        if self.battery_exempt == Some(false) {
            if let Ok(value) = self.bridge.call(json!({"op":"batteryExempt","request": true})) {
                self.battery_exempt = value.get("value").and_then(Value::as_bool);
            }
        }
        // A job always needs the wake/Wi-Fi locks, even if "Pause all" released them earlier.
        let _ = self.bridge.call(json!({"op":"syncServicePause", "paused": false}));
        let _ = self.bridge.call(json!({"op":"syncServiceStart", "title": service_title.clone(), "total": total}));
        let notify_bridge = self.bridge.clone();
        let notify_title = service_title;
        let album_name = name.to_string();
        let heartbeat = Arc::new(std::sync::Mutex::new(Instant::now()));
        let notify_sample = Arc::new(std::sync::Mutex::new(NotifySample::default()));
        let progress = Arc::new(SyncProgress::default());
        let worker_progress = progress.clone();
        let (tx, rx) = channel();
        std::thread::Builder::new()
            .name("ugreen-sync".into())
            .spawn(move || {
                let service_stop = notify_bridge.clone();
                let report = |p: lightcraft_engine::destinations::DestinationProgress| {
                    worker_progress.completed.store(p.completed_bytes, Ordering::Relaxed);
                    worker_progress.total.store(p.total_bytes, Ordering::Relaxed);
                    worker_progress.files.store(p.files, Ordering::Relaxed);
                    worker_progress.total_files.store(p.total_files, Ordering::Relaxed);
                    worker_progress.stage.store(u64::from(p.stage), Ordering::Relaxed);
                    // One notification update per second, with the upload rate.
                    let Ok(mut sample) = notify_sample.lock() else { return };
                    let now = Instant::now();
                    let uploaded = lightcraft_ugreen::upload_bytes();
                    let mut update = false;
                    match sample.at {
                        // The first report only establishes the baseline; without setting it here
                        // `elapsed` stays 0 forever and the rate never leaves 0 KB/s.
                        None => {
                            sample.bytes = uploaded;
                            sample.at = Some(now);
                            update = true;
                        }
                        Some(at) => {
                            let elapsed = now.duration_since(at).as_secs_f64();
                            if elapsed >= 1.0 {
                                let instant = uploaded.saturating_sub(sample.bytes) as f64 / elapsed;
                                sample.rate = if sample.rate <= 0.0 { instant } else { sample.rate * 0.4 + instant * 0.6 };
                                sample.bytes = uploaded;
                                sample.at = Some(now);
                                update = true;
                            }
                        }
                    }
                    let rate = sample.rate;
                    drop(sample);
                    if update {
                        let _ = notify_bridge.call(json!({
                            "op": "syncServiceUpdate",
                            // The upload is over at stage 8: the notification says what is still
                            // happening instead of showing "Syncing" at 100 %.
                            "title": if p.stage >= 8 { format!("Verifying {album_name}") } else { notify_title.clone() },
                            "completed": p.completed_bytes,
                            "total": p.total_bytes,
                            "speed": rate
                        }));
                    }
                    // A line a minute: if the run dies silently, the log's last line says when it
                    // was still alive and what it was doing.
                    if let Ok(mut last) = heartbeat.lock()
                        && last.elapsed() >= Duration::from_secs(60)
                    {
                        *last = Instant::now();
                        log_sync(
                            &log,
                            &format!(
                                "alive \"{album_name}\": {}/{} file(s), {} / {} bytes, stage {}",
                                p.files,
                                p.total_files,
                                size_text(p.completed_bytes),
                                size_text(p.total_bytes),
                                p.stage
                            ),
                        );
                    }
                };
                let retry_title = notify_title.strip_prefix("Syncing ").map(|name| format!("Retrying {name}")).unwrap_or_else(|| "Retrying".into());
                let mut attempt = 0u32;
                let result = loop {
                    // Pausing this album also stops its retries; pressing Sync again starts a new job.
                    if lightcraft_engine::destinations::album_paused(id) {
                        break Err(lightcraft_engine::destinations::PAUSED.to_string());
                    }
                    worker_progress.retrying.store(0, Ordering::Relaxed);
                    match job.run_with_progress(&io, &report) {
                        Ok(result) => break Ok(result),
                        Err(e) => {
                            // The engine's progress counters start at 0 for every attempt, so any
                            // completed byte means this attempt got past a cold start: keep the
                            // next retry at the 1 s delay instead of backing off to 30 s.
                            let completed = worker_progress.completed.load(Ordering::Relaxed);
                            attempt = if completed == 0 { attempt.saturating_add(1) } else { 1 };
                            if !lightcraft_engine::destinations::retryable_error(&e) || attempt > 1000 {
                                break Err(e);
                            }
                            worker_progress.retrying.store(1, Ordering::Relaxed);
                            let _ = notify_bridge.call(json!({
                                "op": "syncServiceUpdate",
                                "title": retry_title.clone(),
                                "completed": completed,
                                "total": worker_progress.total.load(Ordering::Relaxed),
                                "speed": 0
                            }));
                            // First retry after 1s, then 2s, 3s... capped at 30s.
                            log_sync(&log, &format!("retry {attempt} for \"{album_name}\": {e}"));
                            std::thread::sleep(Duration::from_secs((attempt as u64).min(30)));
                        }
                    }
                };
                match &result {
                    Ok(done) => log_sync(
                        &log,
                        &format!("done \"{album_name}\": {} file(s), {} bytes, {} skipped", done.files, size_text(done.bytes), done.skipped.len()),
                    ),
                    Err(e) if e == lightcraft_engine::destinations::PAUSED => log_sync(&log, &format!("paused \"{album_name}\"")),
                    Err(e) => log_sync(&log, &format!("failed \"{album_name}\": {e}")),
                }
                let _ = service_stop.call(json!({"op":"syncServiceStop"}));
                let _ = tx.send(SyncOutcome { album: id, result });
            })
            .map_err(|e| {
                let _ = self.bridge.call(json!({"op":"syncServiceStop"}));
                e.to_string()
            })?;
        self.sync_jobs.push(SyncJob { album: id, name: name.to_string(), rx, progress });
        if self.sync_jobs.len() == 1 {
            self.speed_bytes = lightcraft_ugreen::upload_bytes();
            self.speed_verified = 0;
            self.speed_at = Instant::now();
            self.speed = 0.0;
            self.sync_started = Instant::now();
        }
        self.ugreen_ui.status = format!("Syncing {} album(s)", self.sync_jobs.len());
        Ok(())
    }

    /// Start queued albums while there is a free album slot. Paused albums never start.
    fn start_pending_jobs(&mut self, ctx: &egui::Context) {
        let capacity = usize::try_from(self.ugreen_ui.albums_at_once).unwrap_or(1).max(1);
        while self.sync_jobs.len() < capacity {
            let Some(id) = self.sync_queue.pop_front() else { break };
            // A paused album never starts from the queue; Resume starts it explicitly.
            if self.inner.session.destination_record(lightcraft_catalog::AlbumId(id)).is_some_and(|r| r.ledger.paused) {
                continue;
            }
            let name = self.inner.session.catalog.album(lightcraft_catalog::AlbumId(id)).map(|a| a.name.clone()).unwrap_or_else(|| "Album".into());
            if let Err(e) = self.sync_album_to_ugreen(id) {
                self.inner.toast_error(ctx, format!("{name}: {e}"));
            }
        }
    }

    /// Debug-only throughput benchmark: four 2 MiB files, 1/2 MiB slices, 1/4 workers.
    #[cfg(debug_assertions)]
    fn run_upload_bench(&mut self) {
        let Some(connection) = self.ugreen.connection() else { return };
        let Some(library) = self.inner.session.library.as_ref() else { return };
        let log = library.dir.join("upload-bench.txt");
        let client = connection.client.clone();
        std::thread::Builder::new()
            .name("upload-bench".into())
            .spawn(move || {
                let base = "/volume1/LightCraft/bench";
                if let Err(e) = client.mkdir(base, true) {
                    let _ = std::fs::write(&log, format!("mkdir: {e}\n"));
                    return;
                }
                let files: Vec<Vec<u8>> = (0..16)
                    .map(|i| {
                        let mut data = vec![0u8; 2 << 20];
                        for (j, byte) in data.iter_mut().enumerate() {
                            *byte = j.wrapping_add(i * 7919).to_le_bytes()[0];
                        }
                        data
                    })
                    .collect();
                let mut report = String::new();
                for (workers, slice) in [(4usize, 1 << 20), (8, 1 << 20), (16, 1 << 20)] {
                    let names: Vec<String> = (0..files.len()).map(|i| format!("{base}/bench-{workers}w-{}k-{i}.bin", slice >> 10)).collect();
                    let started = Instant::now();
                    let mut error = None;
                    if workers == 1 {
                        for (name, data) in names.iter().zip(&files) {
                            if let Err(e) = client.upload_sliced(name, data, &|_| {}, slice) {
                                error = Some(e.to_string());
                                break;
                            }
                        }
                    } else {
                        let next = AtomicUsize::new(0);
                        let failure = std::sync::Mutex::new(None);
                        std::thread::scope(|scope| {
                            for _ in 0..workers {
                                scope.spawn(|| {
                                    loop {
                                        let i = next.fetch_add(1, Ordering::Relaxed);
                                        if i >= files.len() {
                                            break;
                                        }
                                        if let Err(e) = client.upload_sliced(&names[i], &files[i], &|_| {}, slice) {
                                            if let Ok(mut slot) = failure.lock()
                                                && slot.is_none()
                                            {
                                                *slot = Some(e.to_string());
                                            }
                                            break;
                                        }
                                    }
                                });
                            }
                        });
                        error = failure.into_inner().ok().flatten();
                    }
                    let seconds = started.elapsed().as_secs_f64();
                    let bytes = files.len() * files[0].len();
                    report.push_str(&format!(
                        "workers={workers} slice={}KiB bytes={bytes} secs={seconds:.1} MiB/s={:.2} {}\n",
                        slice >> 10,
                        bytes as f64 / (1024.0 * 1024.0) / seconds.max(0.001),
                        error.as_deref().unwrap_or("ok")
                    ));
                    for name in &names {
                        let _ = client.trash(name);
                    }
                }
                let _ = std::fs::write(&log, report);
            })
            .ok();
    }

    fn poll_automatic_uploads(&mut self, ctx: &egui::Context) {
        if !self.ugreen_ui.auto_sync || self.connect_rx.is_some() || !self.ugreen.is_connected() {
            self.pending_uploads = Default::default();
            return;
        }
        if self.inner.session.interaction.is_some() || self.inner.ui.dragging_control.is_some() {
            return;
        }
        let now = Instant::now();
        let alias = self.ugreen.alias().unwrap_or_default();
        let session = &self.inner.session;
        let Some(id) =
            self.pending_uploads.next(session, now, &alias, |id| self.sync_jobs.iter().any(|job| job.album == id) || self.sync_queue.contains(&id))
        else {
            return;
        };
        if self.sync_jobs.len() >= self.ugreen_ui.albums_at_once.max(1) as usize {
            return;
        }
        let Some(album) = session.catalog.album(lightcraft_catalog::AlbumId(id)) else { return };
        let name = album.name.clone();
        // An automatic upload must always use the album's verified binding. The manual
        // command can deliberately choose a different folder or bind another NAS.
        if let Err(error) = self.start_sync_job(id, &name) {
            self.pending_uploads.failed(id, now);
            self.inner.toast_error(ctx, format!("Could not start automatic sync for {name}: {error}"));
        }
    }

    fn poll(&mut self, ctx: &egui::Context) {
        if self.last_poll.elapsed() < Duration::from_millis(100) {
            return;
        }
        self.last_poll = Instant::now();
        if !self.sync_jobs.is_empty() {
            // Keep painting while a sync runs: the per-photo "uploading" cloud, the strip's rate
            // and the progress all come from worker state.
            ctx.request_repaint_after(Duration::from_millis(250));
            let now = Instant::now();
            let elapsed = now.duration_since(self.speed_at).as_secs_f64();
            if elapsed >= 1.0 {
                // Two live measures: bytes accepted by the NAS (per upload slice) and bytes the
                // job has verified (a photo's original plus its edit). Use whichever moved most:
                // during verification reads, and when a resumed sync only re-checks objects that
                // are already uploaded, the slice counter legitimately stays flat while the job
                // still makes progress — showing 0 KB/s there looked like a stall.
                let uploaded = lightcraft_ugreen::upload_bytes();
                let verified: u64 = self.sync_jobs.iter().map(|job| job.progress.completed.load(Ordering::Relaxed)).sum();
                let delta = uploaded.saturating_sub(self.speed_bytes).max(verified.saturating_sub(self.speed_verified));
                let instant = delta as f64 / elapsed;
                self.speed = if self.speed <= 0.0 { instant } else { self.speed * 0.4 + instant * 0.6 };
                self.speed_bytes = uploaded;
                self.speed_verified = verified;
                self.speed_at = now;
            }
        } else {
            self.speed = 0.0;
        }
        #[cfg(debug_assertions)]
        if let Some(library) = self.inner.session.library.as_ref() {
            let dir = library.dir.clone();
            let trigger = dir.join("sync-all-now");
            if trigger.exists() {
                let _ = std::fs::remove_file(&trigger);
                let mut albums: Vec<(usize, u64)> =
                    self.inner.session.catalog.albums().filter(|a| !a.folder && !a.photos.is_empty()).map(|a| (a.photos.len(), a.id.0)).collect();
                albums.sort_unstable();
                self.sync_queue.clear();
                self.sync_queue.extend(albums.into_iter().map(|(_, id)| id));
                self.start_pending_jobs(ctx);
            }
            let one = dir.join("sync-album-now");
            if one.exists() {
                let requested = std::fs::read_to_string(&one).ok().and_then(|s| s.trim().parse::<u64>().ok());
                let _ = std::fs::remove_file(&one);
                let error_path = dir.join("sync-error.txt");
                let _ = std::fs::remove_file(&error_path);
                if let Some(id) = requested
                    && let Err(e) = self.resume_album(id)
                {
                    let _ = std::fs::write(error_path, e);
                }
            }
            let bench = dir.join("upload-bench");
            if bench.exists() {
                let _ = std::fs::remove_file(&bench);
                self.run_upload_bench();
            }
            let ls = dir.join("dest-ls-now");
            if ls.exists() {
                let path = std::fs::read_to_string(&ls).unwrap_or_default().trim().to_string();
                let _ = std::fs::remove_file(&ls);
                let text = match self.ugreen.connection() {
                    Some(connection) => match connection.client.list_dir(&path, 3) {
                        Ok(entries) => entries
                            .into_iter()
                            .map(|e| format!("{} {} {}", if e.is_dir { "d" } else { "f" }, e.size, e.name))
                            .collect::<Vec<_>>()
                            .join("\n"),
                        Err(e) => format!("error {e}"),
                    },
                    None => "not connected".into(),
                };
                let _ = std::fs::write(dir.join("dest-ls.txt"), text);
            }
            let speed = dir.join("speed-now");
            if speed.exists() {
                let _ = std::fs::remove_file(&speed);
                let _ = std::fs::write(dir.join("speed.txt"), format!("{} bytes/s -> {}", self.speed, speed_text(self.speed)));
            }
            let reads_now = dir.join("nas-reads-now");
            if reads_now.exists() {
                let _ = std::fs::remove_file(&reads_now);
                let (reads, bytes) = super::ugreen::read_stats();
                let last =
                    super::ugreen::last_read().map(|r| format!("{} {} bytes {:.2}s", r.path, r.bytes, r.seconds)).unwrap_or_else(|| "none".into());
                let _ = std::fs::write(dir.join("nas-reads.txt"), format!("{reads} reads {bytes} bytes\nlast: {last}"));
            }
            let jobs_now = dir.join("sync-jobs-now");
            if jobs_now.exists() {
                let _ = std::fs::remove_file(&jobs_now);
                let text = self
                    .sync_jobs
                    .iter()
                    .map(|job| {
                        format!(
                            "album={} name={} completed={} total={} files={}/{} stage={} retrying={} queued={:?}",
                            job.album,
                            job.name,
                            job.progress.completed.load(Ordering::Relaxed),
                            job.progress.total.load(Ordering::Relaxed),
                            job.progress.files.load(Ordering::Relaxed),
                            job.progress.total_files.load(Ordering::Relaxed),
                            job.progress.stage.load(Ordering::Relaxed),
                            job.progress.retrying.load(Ordering::Relaxed),
                            self.sync_queue
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                let _ = std::fs::write(dir.join("sync-jobs.txt"), text);
            }
            let download_test = dir.join("download-test");
            if download_test.exists() {
                let path = std::fs::read_to_string(&download_test).unwrap_or_default().trim().to_string();
                let _ = std::fs::remove_file(&download_test);
                if let Some(connection) = self.ugreen.connection() {
                    let client = connection.client.clone();
                    let log = dir.join("download-test.txt");
                    std::thread::Builder::new()
                        .name("download-test".into())
                        .spawn(move || {
                            let started = Instant::now();
                            let text = match client.download(&path) {
                                Ok(bytes) => format!("ok {} bytes in {:.1}s", bytes.len(), started.elapsed().as_secs_f64()),
                                Err(e) => format!("error after {:.1}s: {e}", started.elapsed().as_secs_f64()),
                            };
                            let _ = std::fs::write(log, text);
                        })
                        .ok();
                }
            }
            // One-shot cleanup: empty a folder on the destination. No content (or whitespace) means
            // the configured shared folder; anything else is that absolute path, so one test album
            // can be cleared without touching the others. Runs on a worker because a dozen relay
            // round-trips take a while.
            let clear = dir.join("dest-clear-now");
            if clear.exists() {
                let requested = std::fs::read_to_string(&clear).unwrap_or_default().trim().to_string();
                let _ = std::fs::remove_file(&clear);
                let log = dir.join("dest-clear.txt");
                let configured = self.ugreen_ui.folder.trim().to_string();
                // An explicit path is a one-off folder (a test album): clear it and remove the
                // folder itself. No path means the shared base, which must stay in place.
                let remove_self = !requested.is_empty();
                let base = if remove_self {
                    requested
                } else if configured.is_empty() {
                    self.ugreen.folder()
                } else {
                    configured
                };
                let text = match self.ugreen.connection() {
                    None => "not connected".to_string(),
                    Some(_) if base.is_empty() => "no shared folder configured".to_string(),
                    Some(connection) => {
                        let client = connection.client.clone();
                        let root_type = connection.root_type;
                        let log = log.clone();
                        std::thread::Builder::new()
                            .name("dest-clear".into())
                            .spawn(move || {
                                let text = match client.list_dir(&base, root_type) {
                                    Err(e) => format!("list {base}: {e}"),
                                    Ok(entries) => {
                                        let mut out = Vec::new();
                                        for entry in entries {
                                            let path = if entry.path.is_empty() {
                                                format!("{}/{}", base.trim_end_matches('/'), entry.name)
                                            } else {
                                                entry.path.clone()
                                            };
                                            match client.delete_forever(&path) {
                                                Ok(()) => out.push(format!("deleted {path}")),
                                                Err(e) => out.push(format!("FAILED {path}: {e}")),
                                            }
                                        }
                                        if remove_self {
                                            match client.delete_forever(&base) {
                                                Ok(()) => out.push(format!("removed folder {base}")),
                                                Err(e) => out.push(format!("FAILED remove folder {base}: {e}")),
                                            }
                                        }
                                        if out.is_empty() { "already empty".to_string() } else { out.join("\n") }
                                    }
                                };
                                let _ = std::fs::write(log, text);
                            })
                            .ok();
                        "started".to_string()
                    }
                };
                if text != "started" {
                    let _ = std::fs::write(log, text);
                }
            }
        }
        // Worker results: connect and sync never touch the UI thread while the network runs.
        let connected = self.connect_rx.as_ref().and_then(|rx| rx.try_recv().ok());
        if let Some(result) = connected {
            self.connect_rx = None;
            self.finish_connect(result);
        }
        let mut finished = Vec::new();
        let mut index = 0;
        while index < self.sync_jobs.len() {
            match self.sync_jobs[index].rx.try_recv() {
                Ok(outcome) => {
                    let job = self.sync_jobs.remove(index);
                    finished.push((job, outcome));
                }
                Err(TryRecvError::Disconnected) => {
                    let job = self.sync_jobs.remove(index);
                    let _ = self.bridge.call(json!({"op":"syncServiceStop"}));
                    self.inner.toast_error(ctx, format!("{}: the sync worker stopped unexpectedly; retry the sync", job.name));
                }
                Err(TryRecvError::Empty) => index += 1,
            }
        }
        for (job, outcome) in finished {
            match outcome.result {
                Ok(result) => match self.inner.session.destination_apply(lightcraft_catalog::AlbumId(outcome.album), result) {
                    Ok(v) => {
                        // The apply is outside a command: persist the fallback ops now.
                        if let Err(e) = self.inner.session.persist() {
                            self.inner.toast_error(ctx, e.to_string());
                        } else {
                            let files = v.get("files").and_then(Value::as_u64).unwrap_or(0);
                            let bytes = v.get("bytes").and_then(Value::as_u64).unwrap_or(0);
                            let skipped: Vec<String> = v
                                .get("skipped")
                                .and_then(Value::as_array)
                                .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
                                .unwrap_or_default();
                            if skipped.is_empty() {
                                self.inner.toast(ctx, format!("Synced \"{}\": {files} verified file(s), {bytes} bytes", job.name));
                            } else {
                                // The album synced; only these originals could not be read. Keep
                                // the error visible (red cloud + the notice list) rather than
                                // failing the whole album.
                                self.inner.toast(
                                    ctx,
                                    format!(
                                        "Synced \"{}\": {files} verified file(s), {bytes} bytes; {} original(s) can't be read",
                                        job.name,
                                        skipped.len()
                                    ),
                                );
                                for name in skipped {
                                    self.inner.notices.push(Notice::new(SYNC_PROBLEM, format!("Can't read the original of {name}")));
                                }
                            }
                        }
                    }
                    Err(e) => {
                        self.inner.toast_error(ctx, e.to_string());
                    }
                },
                Err(e) if e == lightcraft_engine::destinations::PAUSED => {
                    // The album was paused: the ledger already says Paused, and this is not a
                    // failure, so no error is recorded and no toast is shown.
                }
                Err(e) => {
                    self.inner.session.destination_fail(lightcraft_catalog::AlbumId(outcome.album), e.clone());
                    self.inner.toast_error(ctx, format!("{}: {e}", job.name));
                }
            }
        }
        self.start_pending_jobs(ctx);
        self.poll_automatic_uploads(ctx);
        // an AI model extraction failure (a background copy) is reported once
        if let Ok(mut slot) = self.model_error.lock()
            && let Some(e) = slot.take()
        {
            self.inner.toast_error(ctx, e);
        }
        match self.bridge.call(json!({"op":"poll"})) {
            Ok(reply) => {
                for event in reply.get("events").and_then(Value::as_array).into_iter().flatten() {
                    match event.get("kind").and_then(Value::as_str).unwrap_or_default() {
                        "presets" | "keywords" => {
                            let Some(paths) = event["paths"].as_array().filter(|v| !v.is_empty()) else { continue };
                            let result = if event["kind"] == "presets" {
                                self.inner.run("file.importPresets", json!({"paths":paths}))
                            } else {
                                self.inner.run("file.importKeywords", json!({"path":paths[0]}))
                            };
                            // The Android bridge supplied private copies, never the selected originals.
                            for path in paths.iter().filter_map(Value::as_str).map(std::path::Path::new) {
                                if let Some(dir) = path.parent()
                                    && dir.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("import-"))
                                {
                                    let _ = std::fs::remove_file(path);
                                    let _ = std::fs::remove_dir(dir);
                                }
                            }
                            if let Err(e) = result {
                                self.inner.toast_error(ctx, e);
                            }
                        }
                        "keywordTarget" => {
                            let result = self.inner.run("keyword.export", json!({})).and_then(|list| {
                                let text = list["text"].as_str().ok_or("No keyword list returned")?;
                                self.bridge.call(json!({"op":"writeKeywords", "uri":event["value"], "text":text}))
                            });
                            if let Err(e) = result {
                                self.inner.toast_error(ctx, e);
                            }
                        }
                        "relink" => {
                            let result = (|| -> Result<(), String> {
                                let id = event["id"].as_u64().ok_or("Missing photo id")?;
                                let uri = event["uri"].as_str().ok_or("Missing document URI")?;
                                super::storage::validate_uri(uri)?;
                                let name = event["name"].as_str().ok_or("Missing document name")?;
                                self.names.lock().map_err(|_| "Document index lock failed")?.insert(uri.into(), name.into());
                                self.inner.run("photo.relink", json!({"id":id, "path":uri}))?;
                                Ok(())
                            })();
                            match result {
                                Ok(()) => self.inner.toast(ctx, "Original photo reconnected"),
                                Err(e) => self.inner.toast_error(ctx, e),
                            }
                        }
                        "files" => {
                            // Use the album captured at pick/refresh time even if the user switched albums.
                            let album = event.get("album").and_then(Value::as_u64);
                            if let Some(files) = event.get("files").and_then(Value::as_array)
                                && let Err(e) = self.import(files, album, ctx)
                            {
                                self.inner.toast_error(ctx, e);
                            }
                        }
                        "error" => self.inner.toast_error(ctx, event.get("value").and_then(Value::as_str).unwrap_or("Android operation failed")),
                        "save" => {
                            log_sync(&self.sync_log_path(), "app paused (screen off or background)");
                            if let Err(e) = self.save() {
                                self.inner.toast_error(ctx, e);
                            }
                        }
                        "resume" => log_sync(&self.sync_log_path(), "app resumed"),
                        "memory" => {
                            self.inner.session.media.clear_sources();
                            // the AI model holds several GB; load it again on the next selection
                            self.inner.session.segmenter.release_model();
                        }
                        "back" => {
                            let _ = self.inner.run("view.back", json!({}));
                        }
                        // Soft-keyboard edits (ImeView): text, Backspace/Delete and Enter reach
                        // egui directly, not as synthetic key events that some keyboards lose.
                        "ime" => {
                            if let Some(payload) = event.get("value").and_then(Value::as_str)
                                && let Ok(op) = serde_json::from_str::<Value>(payload)
                            {
                                android_ime(ctx, &op);
                                // The keyboard waits for the next frame per key: keep the
                                // background pumps (a fifth of a second here) out of it.
                                let until = self.inner.tick_now() + 0.45;
                                self.inner.typing_until = until;
                            }
                        }
                        "albumDestination" => {
                            let root = event.get("value").and_then(Value::as_str).unwrap_or_default().to_string();
                            self.handle_album_destination(ctx, &root);
                        }
                        "destination" => {
                            super::storage::set_export_destination(&mut self.inner, event.get("value").and_then(Value::as_str).unwrap_or_default());
                        }
                        _ => self.inner.toast(ctx, event.get("value").and_then(Value::as_str).unwrap_or_default()),
                    }
                }
            }
            Err(e) => self.inner.toast_error(ctx, e),
        }
        let result = match self.importing.as_ref().map(|rx| rx.try_recv()) {
            Some(Ok(result)) => Some(result),
            Some(Err(TryRecvError::Disconnected)) => {
                self.importing = None;
                self.inner.toast_error(ctx, "The import stopped unexpectedly. Refresh to retry.");
                None
            }
            _ => None,
        };
        if let Some(result) = result {
            self.importing = None;
            match commit_prepared(&mut self.inner.session, &result.options, &result.now, result.prepared) {
                Ok(report) => {
                    // Only new records can need a provider display name. A single journal entry
                    // avoids one catalog invalidation per photo and a full-library scan on Refresh.
                    if let Ok(names) = self.names.lock() {
                        let ops: Vec<_> = report
                            .imported
                            .iter()
                            .chain(&report.restored)
                            .filter_map(|id| {
                                let p = self.inner.session.catalog.photo(lightcraft_catalog::PhotoId(*id))?;
                                let lightcraft_catalog::Source::File { path } = &p.source else { return None };
                                let name = names.get(path)?;
                                (name != &p.file_name).then(|| lightcraft_catalog::Op::Relink {
                                    id: p.id,
                                    file_name: name.clone(),
                                    source: p.source.clone(),
                                    format: None,
                                    kind: None,
                                })
                            })
                            .collect();
                        if !ops.is_empty()
                            && let Err(e) = self.inner.session.commit("Document names", lightcraft_catalog::Op::Batch { ops })
                        {
                            self.inner.toast_error(ctx, e.to_string());
                        }
                    }
                    let summary = format!("{} new, {} restored, {} failed", report.imported.len(), report.restored.len(), report.failed.len());
                    if let Some(album) = result.album {
                        match super::sources::add_to_album(&mut self.inner.session, album, &report) {
                            Ok(added) => self.inner.toast(ctx, format!("{added} added to album ({summary})")),
                            Err(e) => self.inner.toast_error(ctx, format!("Could not add photos to the album: {e} ({summary})")),
                        }
                    } else {
                        self.inner.toast(ctx, format!("Folder scanned: {summary}"));
                    }
                    for (_, error) in report.failed {
                        self.inner.notices.push(Notice::new(NOT_IMPORTED, error));
                    }
                    if let Err(e) = self.save() {
                        self.inner.toast_error(ctx, e);
                    }
                }
                Err(e) => self.inner.toast_error(ctx, e.to_string()),
            }
        }
    }

    /// Keep Android's soft keyboard tied to egui's real focus. The IME view only claims to be a
    /// text editor while a field has focus, so the system cannot reopen the keyboard on its own at
    /// launch or after the app resumes. A tap inside the IME field also brings it back after the
    /// user dismissed it with Back.
    fn sync_soft_keyboard(&mut self, ctx: &egui::Context) {
        let (wanted, ime_rect) = ctx.output(|o| {
            let ime = o.ime.as_ref();
            (ime.is_some(), ime.map(|ime| ime.rect))
        });
        let tapped_inside = wanted
            && ctx.input(|i| i.pointer.any_pressed() && i.pointer.interact_pos().is_some_and(|pos| ime_rect.is_some_and(|rect| rect.contains(pos))));
        // The cursor before the keyboard: the keyboard cannot read the field (the text lives in
        // egui), and a keyboard that believes the field is empty sends no (or zero) deletes. Give
        // it the caret position so Backspace and word-delete see text of the right length.
        let model = wanted.then(|| text_field_model(ctx)).flatten();
        // While the keyboard is up the model goes out every frame: ImeView drops an update that
        // arrives mid-composition (`applyModel` returns while the keyboard composes), so a model
        // sent only on change left its buffer stale once the composition ended, and the next
        // Backspace then deleted nothing ("it works only sometimes"). With the keyboard down, only
        // the change that hides it is sent.
        let changed = self.ime_wanted != Some(wanted) || tapped_inside || model != self.ime_model;
        if changed || wanted {
            self.ime_wanted = Some(wanted);
            self.ime_model = model;
            let mut request = json!({"op": "keyboard", "visible": wanted});
            if let Some((caret, start, end)) = model {
                request["caret"] = json!(caret);
                request["selStart"] = json!(start);
                request["selEnd"] = json!(end);
            }
            let _ = self.bridge.call(request);
        }
        self.text_field_menu(ctx, wanted.then_some(ime_rect).flatten());
    }

    /// A long press inside the focused text field opens Android-style Paste / Select all (egui has
    /// no context menu of its own on touch, and Android's own view never sees these taps).
    fn text_field_menu(&mut self, ctx: &egui::Context, field: Option<egui::Rect>) {
        let Some(rect) = field else {
            self.ime_press = None;
            self.ime_menu = None;
            return;
        };
        let (down, pos, now) = ctx.input(|i| (i.pointer.any_down(), i.pointer.interact_pos(), i.time));
        if down {
            if let Some(p) = pos.filter(|p| rect.contains(*p)) {
                match self.ime_press {
                    Some((started, _)) if now - started >= 0.5 => {
                        self.ime_menu = Some(p);
                        self.ime_press = None;
                    }
                    Some((_, from)) if from.distance(p) > 16.0 => self.ime_press = Some((now, p)),
                    Some(_) => {}
                    None => self.ime_press = Some((now, p)),
                }
            } else {
                self.ime_press = None;
            }
        } else {
            self.ime_press = None;
        }
        let Some(anchor) = self.ime_menu else { return };
        let mut close = false;
        let area = egui::Area::new(egui::Id::new("android-text-menu")).order(egui::Order::Foreground).fixed_pos(anchor).show(ctx, |ui| {
            egui::Frame::popup(ui.style()).show(ui, |ui| {
                ui.set_min_width(150.0);
                if ui.button("Paste").clicked() {
                    if let Ok(reply) = self.bridge.call(json!({"op": "clipboardGet"})) {
                        let text = reply.get("text").and_then(Value::as_str).unwrap_or_default().to_string();
                        if !text.is_empty() {
                            self.ime_pending.push(egui::Event::Paste(text));
                        }
                    }
                    close = true;
                }
                if ui.button("Select all").clicked() {
                    self.ime_pending.push(egui::Event::Key {
                        key: egui::Key::A,
                        physical_key: Some(egui::Key::A),
                        pressed: true,
                        repeat: false,
                        modifiers: egui::Modifiers::COMMAND,
                    });
                    close = true;
                }
                // A guaranteed way to empty a field when a keyboard's own Backspace does nothing
                // (a pre-filled name, a keyboard that will not delete at all).
                if ui.button("Clear").clicked() {
                    self.ime_pending.push(egui::Event::Key {
                        key: egui::Key::A,
                        physical_key: Some(egui::Key::A),
                        pressed: true,
                        repeat: false,
                        modifiers: egui::Modifiers::COMMAND,
                    });
                    self.ime_pending.push(egui::Event::Key {
                        key: egui::Key::Backspace,
                        physical_key: Some(egui::Key::Backspace),
                        pressed: true,
                        repeat: false,
                        modifiers: egui::Modifiers::NONE,
                    });
                    close = true;
                }
            });
        });
        if close || ctx.input(|i| i.pointer.any_pressed()) && ctx.input(|i| i.pointer.interact_pos().is_none_or(|p| !area.response.rect.contains(p)))
        {
            self.ime_menu = None;
        }
    }
}

/// The focused text field's caret and selection (characters), for the soft keyboard's buffer model.
/// The keyboard cannot read the field (the text lives in egui), and one that believes the field is
/// empty sends no (or zero) deletes; this gives it text of the right length before the caret.
fn text_field_model(ctx: &egui::Context) -> Option<(usize, usize, usize)> {
    let id = ctx.memory(|m| m.focused())?;
    let state = egui::text_edit::TextEditState::load(ctx, id)?;
    let range = state.cursor.char_range()?;
    let (a, b) = (range.primary.index.0, range.secondary.index.0);
    Some((a, a.min(b), a.max(b)))
}

/// Feed one soft-keyboard edit into egui. `replace` is the composition already in the field; the
/// keyboard cannot see the text (it lives in Rust), so it sends counts and text rather than the
/// resulting field contents. Enter is the keyboard's Done/newline key.
fn android_ime(ctx: &egui::Context, op: &Value) {
    let count = |key: &str| op.get(key).and_then(Value::as_u64).unwrap_or(0).min(4096) as usize;
    let key_event =
        |key: egui::Key, modifiers: egui::Modifiers| egui::Event::Key { key, physical_key: Some(key), pressed: true, repeat: false, modifiers };
    let mut events = Vec::new();
    for _ in 0..count("replace").saturating_add(count("before")) {
        events.push(key_event(egui::Key::Backspace, egui::Modifiers::NONE));
    }
    for _ in 0..count("after") {
        events.push(key_event(egui::Key::Delete, egui::Modifiers::NONE));
    }
    if let Some(text) = op.get("text").and_then(Value::as_str)
        && !text.is_empty()
    {
        events.push(egui::Event::Text(text.to_string()));
    }
    if op.get("enter").and_then(Value::as_bool).unwrap_or(false) {
        events.push(key_event(egui::Key::Enter, egui::Modifiers::NONE));
    }
    if !events.is_empty() {
        ctx.input_mut(|i| i.events.extend(events));
        ctx.request_repaint();
    }
}

/// Turn a touch gesture into the right-click a context menu opens from: release the primary press
/// far away, so what it began on is not clicked, then click the secondary button where the finger
/// was. Both go into this frame's input, so the menu opens in the same pass.
/// How much of the window the soft keyboard covers, in points (`0` when it is down). The bridge is a
/// JNI round trip, so it is asked four times a second rather than every frame.
fn keyboard_inset(app: &mut App, ctx: &egui::Context) -> f32 {
    let now = ctx.input(|i| i.time);
    if now - app.keyboard_inset_at < 0.25 {
        return app.keyboard_inset;
    }
    app.keyboard_inset_at = now;
    let pixels = app.bridge.call(json!({"op": "keyboardInset"})).ok().and_then(|reply| reply.get("value").and_then(Value::as_f64)).unwrap_or(0.0);
    app.keyboard_inset = (pixels as f32) / ctx.pixels_per_point().max(0.5);
    app.keyboard_inset
}

fn inject_context_menu(raw: &mut egui::RawInput, at: egui::Pos2) {
    let away = at + egui::vec2(5000.0, 5000.0);
    for (pos, button, pressed) in
        [(away, egui::PointerButton::Primary, false), (at, egui::PointerButton::Secondary, true), (at, egui::PointerButton::Secondary, false)]
    {
        if pressed {
            raw.events.push(egui::Event::PointerMoved(pos));
        }
        raw.events.push(egui::Event::PointerButton { pos, button, pressed, modifiers: egui::Modifiers::NONE });
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.poll(ctx);
        // The text-field menu's Paste/Select all were clicked after the fields handled last
        // frame's input; deliver them now, before the UI runs.
        if !self.ime_pending.is_empty() {
            let events = std::mem::take(&mut self.ime_pending);
            ctx.input_mut(|i| i.events.extend(events));
        }
        let original = self.gesture.original(ctx.input(|i| i.time));
        if original && self.original_before.is_none() {
            self.original_before = Some(self.inner.ui.before_after);
            self.inner.ui.before_after = lightcraft_ui_egui::state::BeforeAfter::Original;
        } else if !original && let Some(before) = self.original_before.take() {
            self.inner.ui.before_after = before;
        }
        self.inner.logic(ctx);
        // an album's Add Photos from Folderג€¦: the system folder picker, the album riding along
        if let Some(request) = self.inner.ui.request_folder_import.take() {
            let album = request.album;
            if self.importing.is_some() {
                self.inner.toast_error(ctx, "An import is already in progress. Cancel it or wait before adding photos.");
            } else {
                let op = if request.individual { "photos" } else { "open" };
                self.request(ctx, json!({"op":op, "recursive":self.recursive, "album":album}));
            }
        }
        // Sync Now / Resume sync from an album's destination menu: start our background job.
        if let Some(album) = self.inner.ui.request_sync.take() {
            match self.resume_album(album) {
                Ok(()) => {
                    let name = self
                        .inner
                        .session
                        .catalog
                        .album(lightcraft_catalog::AlbumId(album))
                        .map(|a| a.name.clone())
                        .unwrap_or_else(|| "Album".into());
                    if self.sync_queue.contains(&album) {
                        self.inner.toast(ctx, format!("\"{name}\" is queued for sync"));
                    }
                }
                Err(e) => self.inner.toast_error(ctx, e),
            }
        }
        // Writing the state file is cheap, but it still lands in a frame: on a tablet that is a
        // hitch under the finger, once a second. Save when the screen is still (three seconds is
        // plenty of work to lose), and never in the middle of a touch.
        if self.touches == 0
            && !self.panel_touch.active()
            && self.last_save.elapsed() >= Duration::from_secs(3)
            && let Err(e) = self.save()
        {
            self.inner.toast_error(ctx, e);
            self.last_save = Instant::now();
        }
        ctx.request_repaint_after(if self.ime_wanted == Some(true) || self.touches > 0 || self.panel_touch.active() {
            // The soft keyboard's edits arrive as events polled once per frame, and a finger that
            // is down wants the next frame now: a display frame rate keeps both responsive.
            Duration::from_millis(16)
        } else {
            // Idle, a few wakes a second are enough to keep activity and sync progress current.
            // Repainting at a display frame rate while nothing moves kept the tablet hot, and a
            // hot device throttles every gesture.
            Duration::from_millis(250)
        });
    }
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        /// How far a finger may travel and still be a tap, in points.
        const TAP_SLOP: f32 = 12.0;
        /// How long a still finger must be held for its menu.
        const LONG_PRESS: f64 = 0.55;
        // The keyboard covers the bottom of the window and Android does not resize the surface for it:
        // end the app's viewport above the keyboard, so a dialog's field stays where it is typed.
        if let Some(screen) = raw.screen_rect {
            let inset = keyboard_inset(self, ctx);
            if inset > 1.0 {
                let bottom = (screen.max.y - inset).max(screen.min.y + 160.0);
                raw.screen_rect = Some(egui::Rect::from_min_max(screen.min, egui::pos2(screen.max.x, bottom)));
            }
        }
        let now = raw.time.unwrap_or_else(|| ctx.input(|i| i.time));
        // A control request's fingers (`ui.touch`, the emulator's two-finger tap) join this frame's
        // events ahead of the host's own, so the bookkeeping below counts them as it counts a hand.
        if !self.inner.synthetic_touches.is_empty() {
            let scripted: Vec<egui::Event> = self.inner.synthetic_touches.drain(..).collect();
            raw.events.splice(..0, scripted);
        }
        // A double tap is this frame's news: one from an earlier frame was not taken by any panel
        // drawing, and a panel opened later must not act on it.
        self.inner.double_tap = None;
        // A two-finger gesture owns its clicks from the second finger's landing until a moment
        // after its last release: the first finger's release arrives as a click, and the input
        // may deliver it a frame or two later (a deferred batch), when no touch is left to say so.
        // A new gesture's first finger starts clean, and an idle frame past the deadline clears it
        // (so a scripted click, or the host's own, is a click again).
        if self.touches == 0 && now >= self.multi_touch_until {
            self.inner.multi_touch = false;
        }
        // A context menu opens from a right-click, which a tablet has no way to make: a finger held
        // still, and a tap with two fingers, both stand for it (as they do on a phone). The one
        // place a long press means something else is the loupe's photo, whose hold shows the
        // Original; there it is left alone.
        let mut menu_at: Option<egui::Pos2> = None;
        self.panel_touch.filter(&mut self.inner, ctx, raw, self.touches);
        if !raw.focused || raw.events.iter().any(|e| matches!(e, egui::Event::WindowFocused(false))) {
            self.gesture.cancel();
            self.touches = 0;
            self.touch_origins.clear();
            self.long_press = None;
            self.two_finger = None;
            self.inner.multi_touch = false;
        }
        for event in &raw.events {
            if let egui::Event::Touch { id, phase, pos, .. } = event {
                match phase {
                    egui::TouchPhase::Start => {
                        self.touches = self.touches.saturating_add(1);
                        // From the second finger on this is a two-finger gesture: the first finger's
                        // release arrives as a click that would zoom the loupe or open a grid photo,
                        // and a two-finger tap means its context menu only (set here, before the
                        // panels draw in this frame, and held a moment after the hand leaves).
                        if self.touches >= 2 {
                            self.inner.multi_touch = true;
                            self.multi_touch_until = now + 0.5;
                        } else {
                            // a new gesture's first finger: its tap is a tap
                            self.inner.multi_touch = false;
                            self.multi_touch_until = 0.0;
                        }
                        let viewer = !self.ugreen_ui.open
                            && self.inner.ui.tool.is_empty()
                            && self.inner.ui.view == lightcraft_ui_egui::state::ViewMode::Detail
                            && !matches!(
                                self.inner.ui.right,
                                lightcraft_ui_egui::state::RightPanel::Crop | lightcraft_ui_egui::state::RightPanel::Masking
                            )
                            && self.inner.ui.dialog.is_none()
                            && self.inner.canvas_rect.is_some_and(|r| r.contains(*pos));
                        if self.touches == 1 {
                            self.gesture.start(now, [pos.x, pos.y], viewer);
                            self.touch_origins.clear();
                            self.touches_moved = false;
                            self.touch_moves = 0;
                            self.long_press = Some((now, *pos, false));
                            self.touch_at = *pos;
                            self.two_finger = None;
                        } else {
                            self.gesture.cancel();
                            if self.touches == 2
                                && let Some((_, at, _)) = self.long_press
                            {
                                self.two_finger = Some((now, at, false));
                            } else {
                                self.two_finger = None;
                            }
                        }
                        self.touch_origins.push((*id, *pos));
                        let line = format!(
                            "start id={} pos=({:.0},{:.0}) touches={} viewer={} tool={:?} view={:?} right={:?} onImage={}",
                            id.0,
                            pos.x,
                            pos.y,
                            self.touches,
                            viewer,
                            self.inner.ui.tool,
                            self.inner.ui.view,
                            self.inner.ui.right,
                            self.inner.image_rect.is_some_and(|r| r.contains(*pos)),
                        );
                        self.diag(line);
                    }
                    egui::TouchPhase::Move => {
                        self.touch_at = *pos;
                        self.touch_moves += 1;
                        self.gesture.move_to([pos.x, pos.y]);
                        if let Some((_, start)) = self.touch_origins.iter().find(|(t, _)| t == id)
                            && start.distance(*pos) > TAP_SLOP
                        {
                            self.touches_moved = true;
                        }
                    }
                    egui::TouchPhase::End => {
                        self.touches = self.touches.saturating_sub(1);
                        let origin = self.touch_origins.iter().find(|(t, _)| t == id).map(|(_, p)| *p);
                        self.touch_origins.retain(|(t, _)| t != id);
                        let fit = matches!(self.inner.ui.zoom, lightcraft_ui_egui::state::Zoom::Fit);
                        let direction = self.gesture.end([pos.x, pos.y], fit);
                        let (dx, dy) = origin.map(|o| (pos.x - o.x, pos.y - o.y)).unwrap_or((0.0, 0.0));
                        let line = format!(
                            "end id={} pos=({:.0},{:.0}) d=({:.0},{:.0}) moves={} fit={} dir={} touches={}",
                            id.0, pos.x, pos.y, dx, dy, self.touch_moves, fit, direction, self.touches
                        );
                        self.diag(line);
                        if direction != 0 {
                            // The deferred pointer release belongs to the swipe. A click here
                            // would zoom the new photo and disable the next swipe.
                            self.inner.multi_touch = true;
                            self.multi_touch_until = now + 0.5;
                            let command = if direction > 0 { "library.next" } else { "library.previous" };
                            if let Err(error) = self.inner.run(command, json!({})) {
                                self.inner.toast_error(ctx, error);
                            }
                        }
                        // both fingers lifted together, quickly and still: a two-finger tap
                        let two = self.two_finger;
                        if self.touches == 0
                            && !self.touches_moved
                            && let Some((started, at, false)) = two
                            && now - started < 0.4
                        {
                            self.two_finger = Some((started, at, true));
                            menu_at = Some(at);
                        }
                        // A finger's double tap: a second quick tap in about the same spot within a
                        // second. The framework counts a mouse's clicks only 0.3 s apart, so a
                        // finger's second tap never reaches it as one; the panel under it takes it
                        // here (the tone curve's point delete).
                        if self.touches == 0 {
                            let tap = !self.touches_moved
                                && direction == 0
                                && self.two_finger.is_none()
                                && self.long_press.is_none_or(|(started, _, fired)| !fired && now - started < 0.45);
                            if tap {
                                let double = self.last_tap.is_some_and(|(when, at)| now - when <= 1.0 && at.distance(*pos) <= 30.0);
                                self.last_tap = (!double).then_some((now, *pos));
                                if double {
                                    self.inner.double_tap = Some(*pos);
                                }
                            } else {
                                // a drag, a hold or a two-finger tap is not half of a double tap
                                self.last_tap = None;
                            }
                        }
                        if self.touches == 0 {
                            self.long_press = None;
                        }
                    }
                    egui::TouchPhase::Cancel => {
                        self.touches = self.touches.saturating_sub(1);
                        self.touch_origins.retain(|(t, _)| t != id);
                        self.gesture.cancel();
                        let line = format!("cancel id={} pos=({:.0},{:.0}) moves={} touches={}", id.0, pos.x, pos.y, self.touch_moves, self.touches);
                        self.diag(line);
                        if self.touches == 0 {
                            self.long_press = None;
                            self.two_finger = None;
                        }
                    }
                }
            }
        }
        if let Some((started, at, fired)) = self.long_press
            && !fired
            && self.touches == 1
            && now - started >= LONG_PRESS
            // a finger that drifted is dragging something, not asking for a menu
            && self.touch_at.distance(at) <= 6.0
        {
            self.long_press = Some((started, at, true));
            // (the loupe's photo keeps its long press for the Original, a text field its
            // press-and-hold paste menu, and the Edit panel's sliders and curve their drags: a
            // press held on one of those must never be turned into a menu)
            // The last loupe rectangle can outlive a switch back to the grid.
            let on_photo = self.inner.ui.view == lightcraft_ui_egui::state::ViewMode::Detail && self.inner.image_rect.is_some_and(|r| r.contains(at));
            // Only where a menu has something to act on: a photo in the grid or the filmstrip, or a
            // sidebar row. The right panel's sliders and curve take the finger as a drag of their own.
            let target = self.inner.widget_at(at);
            let on_row = target.is_some_and(|name| name.starts_with("thumb:") || name.starts_with("film:") || name.starts_with("source:"));
            if on_row && !on_photo && !self.inner.text_focus {
                menu_at = Some(at);
            }
        }
        if let Some(at) = menu_at {
            inject_context_menu(raw, at);
        }
        // Tell the app a finger is on the glass: a touch never presses egui's pointer, and the app
        // pauses its background preparation for motion — one preview prepared under the finger cost the
        // tablet a third of a second a frame, so a slider could not follow it.
        self.inner.touch_down = self.touches > 0 || self.panel_touch.active();
        self.inner.raw_input_hook(ctx, raw);
    }
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        // The frame-rate readout's "UI CPU": what this host spent on the frame, measured by
        // eframe as the desktop host measures it.
        self.inner.perf.host_frame_ms = frame.info().cpu_usage.map(|s| f64::from(s) * 1000.0);
        // A GPU renderer that adopted the window's device hands its textures to the window's
        // renderer once, instead of copying every finished view back as pixels.
        if lightcraft_engine::gpu::on_window_device()
            && let Some(textures) = self.screen_textures.take()
        {
            self.inner.renderer.set_screen_textures(textures);
        }
        let ctx = ui.ctx().clone();
        egui::Panel::top("android-storage").show(ui, |ui| {
            // NativeActivity may composite the status bar over the surface even
            // when decor fitting is enabled. Reserve its inset here so the
            // toolbar is visible and receives taps at the same coordinates; the
            // app's own window takes what is left below it (see `shell::show`).
            let inset = (ctx.content_rect().top() - ctx.viewport_rect().top()).max(0.0);
            ui.add_space(inset.max(28.0));
            ui.horizontal_wrapped(|ui| {
                let album = match self.inner.session.source {
                    lightcraft_engine::LibrarySource::Album(id)
                        if self.inner.session.catalog.album(id).is_some_and(|a| !a.folder && !a.is_smart()) =>
                    {
                        Some(id.0)
                    }
                    _ => None,
                };
                for (label, op) in [("Open Folder", "open"), ("Refresh", "refresh")] {
                    let button = ui.add_enabled(self.importing.is_none(), egui::Button::new(label));
                    lightcraft_ui_egui::widgets::register(ui, format!("button:{op}"), button.rect);
                    if button.clicked() {
                        let folders = album.filter(|_| op == "refresh").map(|id| super::sources::album_folders(&self.inner.session, id));
                        self.request(&ctx, json!({"op":op, "recursive":self.recursive, "album":album, "folders":folders}));
                    }
                }
                ui.checkbox(&mut self.recursive, "Subfolders");
                // The window's own top bar hides under a narrow tablet layout and its sidebar
                // toggle is a small target: give the two side panels a plain way in and out.
                if ui.button("Albums").clicked() && !self.inner.ui.left_panel {
                    let _ = self.inner.run("view.leftPanel", json!({}));
                }
                let right_closed = self.inner.ui.right == lightcraft_ui_egui::state::RightPanel::None;
                if ui.button("Edit Panel").clicked() && right_closed {
                    let _ = self.inner.run("view.rightPanel", json!({}));
                }
                if ui.button("Sync Album").clicked() {
                    if let lightcraft_engine::LibrarySource::Album(id) = self.inner.session.source {
                        self.destination_pick = Some(DestinationPick::Sync(id.0));
                        self.request(&ctx, json!({"op":"albumDestination"}));
                    } else {
                        self.inner.toast_error(&ctx, "Open an album first");
                    }
                }
                // Check the LAN build server for a newer APK; the host downloads it and asks the
                // system to install it over this build (same signing key).
                let update_button = ui.button("Update");
                lightcraft_ui_egui::widgets::register(ui, "button:update", update_button.rect);
                if update_button.clicked() {
                    let _ = self.bridge.call(json!({"op": "update"}));
                }
                if ui.button("Add Album from Destination").clicked() {
                    self.destination_pick = Some(DestinationPick::Add);
                    self.request(&ctx, json!({"op":"albumDestination"}));
                }
                if ui.button("Choose Export Folder").clicked() {
                    self.request(&ctx, json!({"op":"destination"}));
                }
                if ui.button("Use Source Folder").clicked() {
                    self.request(&ctx, json!({"op":"sourceDestination"}));
                }
                if ui.button("Use Save As").clicked() {
                    self.request(&ctx, json!({"op":"documentMode"}));
                }
                if ui.button("Share Export").clicked() {
                    self.request(&ctx, json!({"op":"share"}));
                }
                if ui.button(if self.inner.ui.fullscreen { "Restore Panels" } else { "Fullscreen" }).clicked() {
                    self.inner.ui.fullscreen = !self.inner.ui.fullscreen;
                }
                // Debug ▸ Frame Rate: the frame time split between the UI thread and the wait for
                // the display, to tell a slow layout from a slow surface on this device.
                if ui.button("FPS").clicked() {
                    let _ = self.inner.run("view.frameRate", json!({}));
                }
                if self.importing.is_some() {
                    ui.spinner();
                    if ui.button("Cancel Import").clicked() {
                        self.cancel.store(true, Ordering::Relaxed);
                    }
                }
            });
        });
        // Destination progress for the album on screen: the dot is the summary, this is the detail.
        let mut retry_album = None;
        let status_album = match self.inner.session.source {
            lightcraft_engine::LibrarySource::Album(id) => Some(id),
            _ => None,
        };
        if let Some(album) = status_album
            && let Some(status) = self.inner.session.destination_status(album)
        {
            let job = self.sync_jobs.iter().find(|job| job.album == album.0);
            let live = job.is_some();
            let (files, completed, total) = job.map_or((status.verified_files, status.completed_bytes, status.total_bytes), |job| {
                (
                    usize::try_from(job.progress.files.load(Ordering::Relaxed)).unwrap_or(usize::MAX),
                    job.progress.completed.load(Ordering::Relaxed),
                    job.progress.total.load(Ordering::Relaxed),
                )
            });
            let total_files = job.map(|job| usize::try_from(job.progress.total_files.load(Ordering::Relaxed)).unwrap_or(0)).unwrap_or(files);
            let stage = job.map_or(0, |job| job.progress.stage.load(Ordering::Relaxed));
            let retrying = job.is_some_and(|job| job.progress.retrying.load(Ordering::Relaxed) != 0);
            let label = if live && status.paused {
                "Paused".to_string()
            } else if live && retrying {
                "Retrying".to_string()
            } else if live && stage >= 9 {
                "Finishing".to_string()
            } else if live && stage == 8 {
                // The upload is done; this is the whole-set check and the commit. Saying "Syncing"
                // with an unchanged 100 % looks like a stall.
                "Verifying".to_string()
            } else if live {
                "Syncing".to_string()
            } else {
                status.label.clone()
            };
            if !live && status.error.is_some() {
                retry_album = Some(album.0);
            }
            egui::Panel::top("destination-status").show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    // The strip is only shown for an album with a destination: orange while its
                    // job runs, green when the copy is verified, grey when it is idle.
                    let color = if live {
                        egui::Color32::from_rgb(230, 145, 35)
                    } else {
                        match status.dot {
                            lightcraft_catalog::destination::SyncDot::Green => egui::Color32::from_rgb(52, 170, 85),
                            _ => egui::Color32::from_rgb(150, 150, 150),
                        }
                    };
                    ui.colored_label(color, "*");
                    ui.label(format!("{label} - {files}/{total_files} file(s), {completed} / {total} bytes"));
                    let progress = if total == 0 { 0.0 } else { completed as f32 / total as f32 };
                    ui.add(egui::ProgressBar::new(progress).desired_width(140.0).show_percentage());
                    if live {
                        if stage == 8 {
                            ui.label("checking the copy");
                        } else if stage >= 9 {
                            ui.label("committing");
                        } else {
                            ui.label(format!("↑ {}", speed_text(self.speed)));
                        }
                    }
                });
                if !live && let Some(error) = &status.error {
                    ui.colored_label(egui::Color32::LIGHT_RED, error);
                }
                // Originals this album syncs around instead of failing: the tiles carry a red
                // cloud, so say why here too.
                if !live
                    && let Some(record) = self.inner.session.destination_record(album)
                    && !record.unreadable.is_empty()
                {
                    let text = if record.unreadable.len() == 1 {
                        "1 original can't be read (red cloud)".to_string()
                    } else {
                        format!("{} originals can't be read (red cloud)", record.unreadable.len())
                    };
                    ui.colored_label(lightcraft_ui_egui::theme::Tokens::get(ui.ctx()).caution, text);
                }
            });
        }
        // Keep progress visible while the controls live together in the UGREEN menu.
        if !self.sync_jobs.is_empty() {
            let active = self.sync_jobs.len();
            let completed: u64 = self.sync_jobs.iter().map(|job| job.progress.completed.load(Ordering::Relaxed)).sum();
            let total: u64 = self.sync_jobs.iter().map(|job| job.progress.total.load(Ordering::Relaxed)).sum();
            let eta = eta_text(total.saturating_sub(completed), completed as f64 / self.sync_started.elapsed().as_secs_f64().max(1.0))
                .map(|eta| format!(" · ~{eta} left"))
                .unwrap_or_default();
            egui::Panel::top("sync-summary").show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.label(format!("{active} album(s) · {} / {} · ↑ {}{eta}", size_text(completed), size_text(total), speed_text(self.speed)));
                });
            });
        }
        self.inner.services.host_menu = Some(lightcraft_ui_egui::menubar::HostMenu {
            title: "UGREEN",
            items: vec![
                ("ugreen.sync", "Sync to UGREEN", status_album.is_some()),
                ("ugreen.retry", "Retry sync", retry_album.is_some()),
                ("ugreen.pause", "Pause all", !self.sync_jobs.is_empty()),
                ("ugreen.settings", "UGREEN Settings", true),
            ],
            selected: None,
        });
        self.inner.ui(ui);
        let action = self.inner.services.host_menu.as_mut().and_then(|menu| menu.selected.take());
        match action {
            Some("ugreen.settings") => self.ugreen_ui.open = true,
            Some("ugreen.pause") => self.pause_all_albums(),
            Some("ugreen.retry") => {
                if let Some(album) = retry_album
                    && let Err(e) = self.sync_album_to_ugreen(album)
                {
                    self.inner.toast_error(&ctx, e);
                }
            }
            _ => {}
        }
        if action == Some("ugreen.sync") {
            if let lightcraft_engine::LibrarySource::Album(id) = self.inner.session.source {
                match self.resume_album(id.0) {
                    Ok(()) => {
                        let active = self.sync_jobs.iter().any(|job| job.album == id.0);
                        let queued = self.sync_queue.contains(&id.0);
                        self.inner.toast(
                            &ctx,
                            if active {
                                "Already syncing"
                            } else if queued {
                                "Sync queued"
                            } else {
                                "Sync started"
                            },
                        );
                    }
                    Err(e) => self.inner.toast_error(&ctx, e),
                }
            } else {
                self.inner.toast_error(&ctx, "Open an album first");
            }
        }
        // UGREENlink settings: only the keepalive session is saved, never the password.
        if self.ugreen_ui.open {
            let mut open = true;
            let status = self.ugreen_ui.status.clone();
            let error = self.ugreen_ui.error.clone();
            let roots = self.ugreen_ui.roots.clone();
            let mut root_kind = self.ugreen.root_type();
            let mut refresh_roots = false;
            let mut request_exempt = false;
            let mut connect = false;
            let mut disconnect = false;
            let mut chosen: Option<String> = None;
            // content_rect already excludes the keyboard. Keep the title and Close
            // control fixed while the form, sync log and all visible roots scroll.
            let available = ctx.content_rect().size();
            egui::Window::new("UGREENlink destination")
                .open(&mut open)
                .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
                .collapsible(false)
                .default_width(430.0)
                .default_height(580.0)
                .max_width((available.x - 32.0).max(220.0))
                .max_height((available.y - 80.0).max(72.0))
                .vscroll(true)
                .show(&ctx, |ui| {
                    ui.label(status);
                    if let Some(error) = error {
                        ui.colored_label(egui::Color32::LIGHT_RED, error);
                    }
                    egui::Grid::new("ugreen-grid").num_columns(2).show(ui, |ui| {
                        ui.label("UGREENlink ID or URL");
                        ui.text_edit_singleline(&mut self.ugreen_ui.alias);
                        ui.end_row();
                        ui.label("UGOS username");
                        ui.text_edit_singleline(&mut self.ugreen_ui.user);
                        ui.end_row();
                        ui.label("Password");
                        ui.add(egui::TextEdit::singleline(&mut self.ugreen_ui.password).password(true));
                        ui.end_row();
                        ui.label("OTP (if required)");
                        ui.add(egui::TextEdit::singleline(&mut self.ugreen_ui.otp).password(true));
                        ui.end_row();
                    });
                    ui.horizontal_wrapped(|ui| {
                        if ui.button("Connect").clicked() {
                            connect = true;
                        }
                        if ui.button("Disconnect").clicked() {
                            disconnect = true;
                        }
                        if ui.checkbox(&mut self.ugreen_ui.auto_sync, "Sync edits automatically").changed() {
                            let value: &[u8] = if self.ugreen_ui.auto_sync { b"on" } else { b"off" };
                            if let Err(error) = self.store.write_atomic("ugreen-auto-sync", value) {
                                self.inner.toast_error(&ctx, format!("Could not save the automatic sync setting: {error}"));
                            }
                        }
                    });
                    ui.separator();
                    ui.label("Shared destination folder (an album folder is created below it):");
                    ui.text_edit_singleline(&mut self.ugreen_ui.folder);
                    ui.label("Shared upload workers (all albums):");
                    let mut workers = self.ugreen_ui.workers as u32;
                    if ui.add(egui::Slider::new(&mut workers, 1..=16).text("workers")).changed() {
                        self.ugreen_ui.workers = workers as usize;
                        self.ugreen.set_workers(workers as usize);
                        if self.ugreen.is_connected() {
                            let _ = self.ugreen.save(&self.bridge);
                        }
                    }
                    let mut albums_at_once = self.ugreen_ui.albums_at_once as u32;
                    if ui.add(egui::Slider::new(&mut albums_at_once, 1..=4).text("albums at once")).changed() {
                        self.ugreen_ui.albums_at_once = albums_at_once as usize;
                        self.ugreen.set_albums_at_once(albums_at_once as usize);
                        if self.ugreen.is_connected() {
                            let _ = self.ugreen.save(&self.bridge);
                        }
                        self.start_pending_jobs(ui.ctx());
                    }
                    if ui.button("Pause all albums").clicked() {
                        self.pause_all_albums();
                    }
                    ui.separator();
                    // Proof that a photo was read from the NAS (a cached preview never counts).
                    let (reads, bytes) = super::ugreen::read_stats();
                    match super::ugreen::last_read() {
                        Some(read) => {
                            let name = read.path.rsplit('/').next().unwrap_or(&read.path);
                            let rate = if read.seconds > 0.0 { read.bytes as f64 / read.seconds } else { 0.0 };
                            ui.label(format!("Last photo read from the NAS: {name} · {} · {}", size_text(read.bytes as u64), speed_text(rate)));
                        }
                        None => {
                            ui.label("No photo has been read from the NAS yet this session.");
                        }
                    }
                    ui.label(format!("Photos read from the NAS this session: {reads} ({} total)", size_text(bytes)));
                    ui.separator();
                    match self.battery_exempt {
                        Some(true) => {
                            ui.label("Background sync: allowed (this app is exempt from battery optimization).");
                        }
                        Some(false) => {
                            ui.colored_label(egui::Color32::LIGHT_RED, "Android can stop the sync after the screen locks.");
                            if ui.button("Allow background sync").clicked() {
                                request_exempt = true;
                            }
                        }
                        None => {
                            ui.label("Background sync: battery exemption unknown.");
                            if ui.button("Check background sync").clicked() {
                                request_exempt = true;
                            }
                        }
                    }
                    ui.collapsing("Sync log", |ui| {
                        let text = self.sync_log_path().and_then(|path| std::fs::read_to_string(path).ok()).unwrap_or_default();
                        if text.is_empty() {
                            ui.label("No sync has run in this library yet.");
                            return;
                        }
                        let body = text.lines().rev().take(40).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n");
                        if ui.button("Copy log").clicked() {
                            ui.ctx().copy_text(body.clone());
                        }
                        egui::ScrollArea::vertical().max_height(180.0).show(ui, |ui| {
                            ui.add(egui::Label::new(egui::RichText::new(body).monospace().size(10.0)).wrap());
                        });
                    });
                    ui.horizontal_wrapped(|ui| {
                        ui.label("Root type:");
                        ui.selectable_value(&mut root_kind, 3, "Shared");
                        ui.selectable_value(&mut root_kind, 4, "Personal");
                        if ui.button("Refresh roots").clicked() {
                            refresh_roots = true;
                        }
                    });
                    if !roots.is_empty() {
                        ui.label("Visible roots:");
                        for root in &roots {
                            if ui.button(format!("{}  {}", root.name, root.path)).clicked() {
                                chosen = Some(root.path.clone());
                            }
                        }
                    }
                });
            self.ugreen_ui.open = open;
            if root_kind != self.ugreen.root_type() {
                self.ugreen.set_root_type(root_kind);
            }
            if refresh_roots && let Ok(roots) = self.ugreen.roots() {
                self.ugreen_ui.roots = roots;
            }
            if request_exempt && let Ok(value) = self.bridge.call(json!({"op":"batteryExempt","request": true})) {
                self.battery_exempt = value.get("value").and_then(Value::as_bool);
            }
            if let Some(path) = chosen {
                self.ugreen_ui.folder = path;
                self.ugreen.set_folder(&self.ugreen_ui.folder);
                if self.ugreen.is_connected() {
                    let _ = self.ugreen.save(&self.bridge);
                }
            }
            if disconnect {
                if let Err(e) = self.ugreen.disconnect(&self.bridge) {
                    self.ugreen_ui.error = Some(e);
                } else {
                    self.ugreen_ui.status = "Not connected".into();
                    self.ugreen_ui.roots.clear();
                    self.ugreen_ui.folder.clear();
                }
            }
            if connect {
                self.connect_ugreen();
            }
        }
        // Albums found in the chosen destination: adding one restores its edits without
        // copying originals into app storage.
        if !self.destination_albums.is_empty() {
            let albums = std::mem::take(&mut self.destination_albums);
            let root = self.destination_root.clone().unwrap_or_default();
            let mut chosen: Option<String> = None;
            let mut cancelled = false;
            egui::Window::new("Add Album from Destination").collapsible(false).resizable(false).show(&ctx, |ui| {
                ui.label("Choose an album that is already on the destination:");
                for album in &albums {
                    let name = album.get("name").and_then(Value::as_str).unwrap_or("Album");
                    let path = album.get("path").and_then(Value::as_str).unwrap_or_default();
                    let photos = album.get("photos").and_then(Value::as_u64).unwrap_or(0);
                    if ui.button(format!("{name} ({photos} photos)")).clicked() {
                        chosen = Some(path.to_string());
                    }
                }
                if ui.button("Cancel").clicked() {
                    cancelled = true;
                }
            });
            if let Some(path) = chosen {
                match self.inner.run("destination.addExisting", json!({"kind": "localFolder", "root": root, "path": path})) {
                    Ok(v) => self.inner.toast(&ctx, format!("Added album: {} photo(s)", v.get("photos").and_then(Value::as_u64).unwrap_or(0))),
                    Err(e) => self.inner.toast_error(&ctx, e),
                }
            } else if !cancelled {
                self.destination_albums = albums;
            }
        }
        self.sync_soft_keyboard(&ctx);
    }
    fn on_exit(&mut self) {
        if let Err(e) = self.save() {
            log::error!("{e}");
        }
        if let Err(e) = self.inner.session.close_library() {
            log::error!("{e}");
        }
    }
}
