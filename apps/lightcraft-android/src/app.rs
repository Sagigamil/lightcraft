#![forbid(unsafe_code)]
use super::platform::Bridge;
use eframe::egui;
use lightcraft_catalog::{FsStore, Store};
use lightcraft_engine::{
    Session,
    import::{ImportJob, ImportOptions, Prepared, commit_prepared},
};
use lightcraft_ui_egui::{LightcraftApp, Services, UiState};
use serde_json::{Value, json};
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc::{Receiver, channel},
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

/// What the next album-destination folder pick is for.
enum DestinationPick {
    Sync(u64),
    Add,
}

struct App {
    inner: LightcraftApp,
    bridge: Arc<Bridge>,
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
    original_before: Option<lightcraft_ui_egui::state::BeforeAfter>,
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
    let b = bridge.clone();
    super::sources::configure(&mut session, Arc::new(move |uri| b.read(uri)), names.clone());
    let b = bridge.clone();
    session.media.availability.set_probe(Arc::new(move |uri| {
        b.call(json!({"op":"exists", "uri":uri})).ok().and_then(|v| v.get("exists").and_then(Value::as_bool)).unwrap_or(false)
    }));
    // Destination-backed albums: SAF documents, never a raw Path::exists or File read.
    let staging = dir.join("destination-staging");
    session.set_destination_io(Arc::new(super::destinations::SafDestinationIo::new(bridge.clone(), staging)));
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
    let destination_bridge = bridge.clone();
    let exists_bridge = bridge.clone();
    let services = Services {
        export_exists: Some(Arc::new(move |path| {
            exists_bridge
                .call(json!({"op":"exportExists", "name":super::storage::export_name(path).unwrap_or("")}))
                .ok()
                .and_then(|v| v.get("exists").and_then(Value::as_bool))
                .unwrap_or(false)
        })),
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
        // an album's Add Photos from Folderג€¦ comes back to us (`request_folder_import`): SAF picks
        host_folder_import: true,
        ..Default::default()
    };
    let mut inner = LightcraftApp::new(session, services);
    inner.renderer = lightcraft_ui_egui::render::Renderer::with_worker_threads(2);
    let mut store = FsStore::open(&dir).map_err(|e| e.to_string())?;
    let saved = store.read("ui.json").map_err(|e| e.to_string())?.unwrap_or_default();
    if !saved.is_empty() {
        match serde_json::from_slice::<UiState>(&saved) {
            Ok(ui) => inner.ui = ui.sanitized(),
            Err(e) => {
                store.write_atomic("ui.corrupt.json", &saved).map_err(|e| e.to_string())?;
                inner.notices.push(format!("Saved layout could not be read; preserved ui.corrupt.json: {e}"));
            }
        }
    } else {
        inner.ui.settings.memory_mb = 512;
        inner.ui.settings.preview_edge = 2048;
    }
    // a tablet cannot hover: show the eye on every Edit section header
    inner.ui.touch_ui = true;
    let destination = bridge.call(json!({"op":"exportDestination"}))?;
    super::storage::set_export_destination(&mut inner, destination.get("value").and_then(Value::as_str).unwrap_or_default());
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
            inner.session.media.availability.run_in_background(Arc::new(move || ctx.request_repaint()));
            Ok(Box::new(App {
                inner,
                bridge,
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
                original_before: None,
                model_error,
            }))
        }),
    )
    .map_err(|e| e.to_string())
}

impl App {
    fn save(&mut self) -> Result<(), String> {
        self.inner.session.persist().map_err(|e| e.to_string())?;
        self.inner.session.save_view();
        let bytes = serde_json::to_vec(&self.inner.ui).map_err(|e| e.to_string())?;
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
                match self.inner.run("destination.sync", json!({"id": id})) {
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

    fn poll(&mut self, ctx: &egui::Context) {
        if self.last_poll.elapsed() < Duration::from_millis(100) {
            return;
        }
        self.last_poll = Instant::now();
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
                        "files" => {
                            // the folder picked for an album's Add Photos from Folderג€¦ names it
                            // (Java echoes the `album` of the "open" request; Refresh has none)
                            let album = event.get("album").and_then(Value::as_u64);
                            if let Some(files) = event.get("files").and_then(Value::as_array)
                                && let Err(e) = self.import(files, album, ctx)
                            {
                                self.inner.toast_error(ctx, e);
                            }
                        }
                        "save" => {
                            if let Err(e) = self.save() {
                                self.inner.toast_error(ctx, e);
                            }
                        }
                        "memory" => {
                            self.inner.session.media.clear_sources();
                            // the AI model holds several GB; load it again on the next selection
                            self.inner.session.segmenter.release_model();
                        }
                        "back" => {
                            let _ = self.inner.run("view.back", json!({}));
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
        if let Some(result) = self.importing.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.importing = None;
            match commit_prepared(&mut self.inner.session, &result.options, &result.now, result.prepared) {
                Ok(report) => {
                    // URI remains the identity; provider display names are catalog metadata.
                    let names = self.names.lock().map(|g| g.clone()).unwrap_or_default();
                    let ops: Vec<_> = self
                        .inner
                        .session
                        .catalog
                        .photos()
                        .filter_map(|p| {
                            let lightcraft_catalog::Source::File { path } = &p.source else { return None };
                            let name = names.get(path)?;
                            (name != &p.file_name).then(|| lightcraft_catalog::Op::Relink {
                                id: p.id,
                                file_name: name.clone(),
                                source: p.source.clone(),
                                format: None,
                            })
                        })
                        .collect();
                    for op in ops {
                        if let Err(e) = self.inner.session.commit("Document name", op) {
                            self.inner.toast_error(ctx, e.to_string());
                        }
                    }
                    // into the album too: the new photos and those the library already had
                    let mut in_album = None;
                    if let Some(album) = result.album {
                        match lightcraft_engine::cmd::library::import_batch_done(&mut self.inner.session, report.clone(), Some(album), None) {
                            Ok(_) => in_album = Some(lightcraft_engine::cmd::library::import_album_members(&self.inner.session, &report).len()),
                            Err(e) => self.inner.toast_error(ctx, e.to_string()),
                        }
                    }
                    let text = match in_album {
                        Some(n) => format!("Imported {} photos; {} failed; {n} in the album", report.imported.len(), report.failed.len()),
                        None => format!("Imported {} photos; {} failed", report.imported.len(), report.failed.len()),
                    };
                    self.inner.toast(ctx, text);
                    for (_, error) in report.failed {
                        self.inner.notices.push(error);
                    }
                    if let Err(e) = self.save() {
                        self.inner.toast_error(ctx, e);
                    }
                }
                Err(e) => self.inner.toast_error(ctx, e.to_string()),
            }
        }
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        self.poll(ctx);
        let original = self.gesture.original(ctx.input(|i| i.time));
        if original && self.original_before.is_none() {
            self.original_before = Some(self.inner.ui.before_after);
            self.inner.ui.before_after = lightcraft_ui_egui::state::BeforeAfter::Original;
        } else if !original && let Some(before) = self.original_before.take() {
            self.inner.ui.before_after = before;
        }
        self.inner.logic(ctx);
        // an album's Add Photos from Folderג€¦: the system folder picker, the album riding along
        if let Some(album) = self.inner.ui.request_folder_import.take() {
            if self.importing.is_some() {
                self.inner.toast_error(ctx, "An import is already in progress. Cancel it or wait before adding photos.");
            } else {
                self.request(ctx, json!({"op":"open", "recursive":self.recursive, "album":album}));
            }
        }
        if self.last_save.elapsed() >= Duration::from_secs(1)
            && let Err(e) = self.save()
        {
            self.inner.toast_error(ctx, e);
            self.last_save = Instant::now();
        }
        ctx.request_repaint_after(Duration::from_millis(100));
    }
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw: &mut egui::RawInput) {
        for event in &raw.events {
            if let egui::Event::Touch { phase, pos, .. } = event {
                match phase {
                    egui::TouchPhase::Start => {
                        self.touches = self.touches.saturating_add(1);
                        let viewer = self.inner.ui.tool.is_empty()
                            && self.inner.ui.view == lightcraft_ui_egui::state::ViewMode::Detail
                            && !matches!(
                                self.inner.ui.right,
                                lightcraft_ui_egui::state::RightPanel::Crop | lightcraft_ui_egui::state::RightPanel::Masking
                            )
                            && self.inner.image_rect.is_some_and(|r| r.contains(*pos));
                        if self.touches == 1 {
                            self.gesture.start(raw.time.unwrap_or_else(|| ctx.input(|i| i.time)), [pos.x, pos.y], viewer);
                        } else {
                            self.gesture.cancel();
                        }
                    }
                    egui::TouchPhase::Move => self.gesture.move_to([pos.x, pos.y]),
                    egui::TouchPhase::End => {
                        self.touches = self.touches.saturating_sub(1);
                        let direction = self.gesture.end([pos.x, pos.y], matches!(self.inner.ui.zoom, lightcraft_ui_egui::state::Zoom::Fit));
                        if direction != 0 {
                            let _ = self.inner.run(if direction > 0 { "library.next" } else { "library.previous" }, json!({}));
                        }
                    }
                    egui::TouchPhase::Cancel => {
                        self.touches = self.touches.saturating_sub(1);
                        self.gesture.cancel();
                    }
                }
            }
        }
        self.inner.raw_input_hook(raw);
    }
    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        egui::Panel::top("android-storage").show(ui, |ui| {
            // NativeActivity may composite the status bar over the surface even
            // when decor fitting is enabled. Reserve its typical inset here so
            // the toolbar is visible and receives taps at the same coordinates.
            ui.add_space(28.0);
            ui.horizontal_wrapped(|ui| {
                if ui.button("Open Folder").clicked() {
                    self.request(&ctx, json!({"op":"open", "recursive":self.recursive}));
                }
                if ui.button("Refresh").clicked() {
                    self.request(&ctx, json!({"op":"refresh", "recursive":self.recursive}));
                }
                ui.checkbox(&mut self.recursive, "Subfolders");
                if ui.button("Sync Album").clicked() {
                    if let lightcraft_engine::LibrarySource::Album(id) = self.inner.session.source {
                        self.destination_pick = Some(DestinationPick::Sync(id.0));
                        self.request(&ctx, json!({"op":"albumDestination"}));
                    } else {
                        self.inner.toast_error(&ctx, "Open an album first");
                    }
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
                if self.importing.is_some() {
                    ui.spinner();
                    if ui.button("Cancel Import").clicked() {
                        self.cancel.store(true, Ordering::Relaxed);
                    }
                }
            });
        });
        self.inner.ui(ui);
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
