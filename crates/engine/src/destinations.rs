//! Destination-backed albums: a portable album folder on a user-chosen UGREEN NAS or local
//! folder, verified originals, per-photo edit documents and a durable sync ledger.
//!
//! The catalog's numeric [`AlbumId`] is device-local. A destination album has an immutable UUID
//! (its portable identity) and one [`BoundPhoto`] per catalog photo, recording the UUID, verified
//! SHA-256s and revision of the destination assets. The device-local SAF/NAS locator lives in
//! `destinations.json` beside the catalog; it is never written into `album.json` or an edit file.
//!
//! The storage half is a [`DestinationIo`] supplied by the host: Android maps the folder to a
//! persisted `content://` tree through the ContentResolver, while native builds can use a local
//! directory. UGREENlink stays unsupported until its authentication, OTP and streaming proof of
//! concept passes; there is no protocol fallback.
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// Shared upload gate: at most `limit` photos are processed at once across every album job. Each
/// running job gets a fair share `limit / jobs` so one huge album cannot starve a small one.
/// `paused_albums` holds the per-album pauses the user set (persisted in `destinations.json`);
/// a paused album's job stops instead of waiting, so the service and its locks are released.
struct UploadGate {
    limit: usize,
    in_use: usize,
    jobs: BTreeSet<u64>,
    per_job: BTreeMap<u64, usize>,
    paused_albums: BTreeSet<u64>,
}

static UPLOAD_GATE: Mutex<UploadGate> =
    Mutex::new(UploadGate { limit: 4, in_use: 0, jobs: BTreeSet::new(), per_job: BTreeMap::new(), paused_albums: BTreeSet::new() });
static UPLOAD_CV: Condvar = Condvar::new();

fn upload_gate() -> std::sync::MutexGuard<'static, UploadGate> {
    UPLOAD_GATE.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Set the total number of concurrent photo uploads shared by all albums (1..=32).
pub fn set_upload_workers(workers: usize) {
    upload_gate().limit = workers.clamp(1, 32);
    UPLOAD_CV.notify_all();
}

pub fn upload_workers() -> usize {
    upload_gate().limit
}

/// The engine's stop reason for a job whose album the user paused. It is not a failure: the host
/// keeps the ledger's `paused` flag and shows "Paused" instead of an error.
pub const PAUSED: &str = "Paused by the user";

/// Pause or resume one album. The caller persists the flag (`destination.pause`); the gate makes a
/// running job for that album stop before its next photo.
pub fn set_album_paused(album: u64, paused: bool) {
    let mut gate = upload_gate();
    if paused {
        gate.paused_albums.insert(album);
    } else {
        gate.paused_albums.remove(&album);
    }
    drop(gate);
    UPLOAD_CV.notify_all();
}

pub fn album_paused(album: u64) -> bool {
    upload_gate().paused_albums.contains(&album)
}

/// Replace the paused set from a library's ledger (called when a library opens, so pauses survive
/// a restart). Albums are device-local ids; a different library replaces them.
pub fn seed_paused_albums(albums: impl IntoIterator<Item = u64>) {
    let mut gate = upload_gate();
    gate.paused_albums = albums.into_iter().collect();
    drop(gate);
    UPLOAD_CV.notify_all();
}

/// Photos whose worker is inside the per-photo stage right now (reading, uploading, verifying).
/// The UI draws their cloud badge orange. Refcounted: one photo can be in two albums' jobs.
static UPLOADING: Mutex<BTreeMap<PhotoId, usize>> = Mutex::new(BTreeMap::new());

pub fn photo_uploading(id: PhotoId) -> bool {
    UPLOADING.lock().map(|m| m.get(&id).is_some_and(|n| *n > 0)).unwrap_or(false)
}

struct UploadingGuard(PhotoId);

fn begin_photo_upload(id: PhotoId) -> UploadingGuard {
    if let Ok(mut m) = UPLOADING.lock() {
        *m.entry(id).or_insert(0) += 1;
    }
    UploadingGuard(id)
}

impl Drop for UploadingGuard {
    fn drop(&mut self) {
        if let Ok(mut m) = UPLOADING.lock()
            && let Some(n) = m.get_mut(&self.0)
        {
            *n = n.saturating_sub(1);
            if *n == 0 {
                m.remove(&self.0);
            }
        }
    }
}

/// Photos a running job has already uploaded and verified, before its manifest commit lands.
/// The cloud badge and the storage filter answer "on the destination" from the committed record,
/// so without this a long first sync showed 40/1132 files on the strip and an empty cloud filter
/// until the album published.
static UPLOADED_IN_RUN: Mutex<BTreeSet<PhotoId>> = Mutex::new(BTreeSet::new());
/// Bumped when [`UPLOADED_IN_RUN`] changes, so the filter's view key notices new photos.
static UPLOADED_IN_RUN_GEN: AtomicU64 = AtomicU64::new(0);

/// Did a sync already upload and verify this photo, even though its album has not committed yet?
pub fn photo_uploaded_in_run(id: PhotoId) -> bool {
    UPLOADED_IN_RUN.lock().map(|s| s.contains(&id)).unwrap_or(false)
}

pub fn uploaded_in_run_generation() -> u64 {
    UPLOADED_IN_RUN_GEN.load(Ordering::Relaxed)
}

fn mark_uploaded_in_run(id: PhotoId) {
    if let Ok(mut s) = UPLOADED_IN_RUN.lock()
        && s.insert(id)
    {
        UPLOADED_IN_RUN_GEN.fetch_add(1, Ordering::Relaxed);
    }
}

fn clear_uploaded_in_run(ids: impl IntoIterator<Item = PhotoId>) {
    if let Ok(mut s) = UPLOADED_IN_RUN.lock() {
        let mut changed = false;
        for id in ids {
            changed |= s.remove(&id);
        }
        if changed {
            UPLOADED_IN_RUN_GEN.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Albums whose sync job is running right now, in any stage: reading the destination, uploading,
/// verifying the copy and publishing the commit. The album badge's orange dot means exactly this
/// (`destination.sync`), and nothing else: an album that needs a sync but is idle has no mark.
///
/// Keyed by the portable destination identity (a UUID), not the device-local album id: two
/// libraries' numeric ids collide, and a test process or a batch tool may hold several sessions.
static SYNCING: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

fn sync_key(album_id: &str, album: u64) -> String {
    if album_id.is_empty() { format!("album:{album}") } else { format!("dest:{album_id}") }
}

pub fn album_syncing(album_id: &str, album: u64) -> bool {
    let key = sync_key(album_id, album);
    SYNCING.lock().map(|s| s.contains(&key)).unwrap_or(false)
}

/// Some album has a sync job running (the app keeps the screen awake only while this is true).
pub fn any_album_syncing() -> bool {
    SYNCING.lock().map(|s| !s.is_empty()).unwrap_or(false)
}

struct SyncingGuard(String);

fn begin_album_sync(album_id: &str, album: u64) -> SyncingGuard {
    let key = sync_key(album_id, album);
    if let Ok(mut s) = SYNCING.lock() {
        s.insert(key.clone());
    }
    SyncingGuard(key)
}

impl Drop for SyncingGuard {
    fn drop(&mut self) {
        if let Ok(mut s) = SYNCING.lock() {
            s.remove(&self.0);
        }
    }
}

struct UploadJobGuard(u64);

fn begin_upload_job(job: u64) -> UploadJobGuard {
    let mut gate = upload_gate();
    gate.jobs.insert(job);
    gate.per_job.entry(job).or_insert(0);
    drop(gate);
    UPLOAD_CV.notify_all();
    UploadJobGuard(job)
}

impl Drop for UploadJobGuard {
    fn drop(&mut self) {
        let mut gate = upload_gate();
        gate.jobs.remove(&self.0);
        gate.per_job.remove(&self.0);
        drop(gate);
        UPLOAD_CV.notify_all();
    }
}

struct UploadPermit {
    job: u64,
}

/// Take one of this job's share of the pool. `None` means the user paused this album: the job
/// ends (the host keeps the ledger's paused flag) instead of holding a thread and the lock.
fn acquire_upload_permit(job: u64) -> Option<UploadPermit> {
    let mut gate = upload_gate();
    loop {
        if gate.paused_albums.contains(&job) {
            return None;
        }
        let cap = (gate.limit / gate.jobs.len().max(1)).max(1);
        let used = gate.per_job.get(&job).copied().unwrap_or(0);
        if gate.in_use < gate.limit && used < cap {
            gate.in_use += 1;
            *gate.per_job.entry(job).or_insert(0) += 1;
            return Some(UploadPermit { job });
        }
        gate = UPLOAD_CV.wait(gate).unwrap_or_else(|poisoned| poisoned.into_inner());
    }
}

impl Drop for UploadPermit {
    fn drop(&mut self) {
        let mut gate = upload_gate();
        gate.in_use = gate.in_use.saturating_sub(1);
        if let Some(used) = gate.per_job.get_mut(&self.job) {
            *used = used.saturating_sub(1);
        }
        drop(gate);
        UPLOAD_CV.notify_all();
    }
}

/// Whether an album job error is worth retrying automatically. Configuration, identity,
/// authentication, permissions and disk-space failures need the user; transport, TLS, read/write
/// and checksum failures are retried (with backoff) by the worker.
pub fn retryable_error(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    const PERMANENT: &[&str] = &[
        "different identity",
        "no destination",
        "choose the shared destination",
        "no such album",
        "not logged in",
        "unauthorized",
        "ugos api 1003",
        "ugos api 1010",
        "session expired",
        "permission denied",
        "no space",
        "unsupported album schema",
        "invalid album identity",
        "concurrent manifest revisions",
        "cannot replace an interrupted object",
        "paused by the user",
        // A photo with no local file and no verified destination copy: retrying cannot help until
        // the file is restored or the photo is removed from the album. The worker skips just that
        // photo (the album still syncs) and the grid marks it with a red cloud.
        "can't read the original",
    ];
    !PERMANENT.iter().any(|reason| lower.contains(reason))
}

use lightcraft_catalog::destination::{self, DestinationKind, DestinationStorage, EditDocument, Ledger, Manifest, PortablePhoto, SyncDot};
use lightcraft_catalog::{AlbumId, Op, Photo, PhotoId, Source};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{EngineError, Result, Session};

/// Device-local destination bindings (`destinations.json` in the library).
pub const STORE_FILE: &str = "destinations.json";

/// Where one album lives in the chosen destination. `root` is the device-local folder (an Android
/// SAF tree URI), `path` the album's relative directory below it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DestinationConfig {
    pub kind: DestinationKind,
    pub root: String,
    pub path: String,
}

impl DestinationConfig {
    pub fn validate(&self) -> std::result::Result<(), String> {
        self.kind.supported().map_err(|e| e.to_string())?;
        if self.root.trim().is_empty() || self.root.len() > 8192 {
            return Err("Choose a destination folder".into());
        }
        // A local path is relative to its SAF/filesystem root; a UGREEN path is absolute on the NAS.
        // An empty path means the chosen root is the album folder itself.
        if self.kind == DestinationKind::UgreenLink {
            if self.path.is_empty()
                || !self.path.starts_with('/')
                || self.path.len() > 4096
                || self.path.split('/').any(|part| part == "..")
                || self.path.chars().any(char::is_control)
            {
                return Err("A NAS album path must be an absolute path without `..`".into());
            }
        } else if !self.path.is_empty() {
            destination::validate_path(&self.path).map_err(|e| e.to_string())?;
        }
        Ok(())
    }
}

/// One catalog photo's verified destination assets.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BoundPhoto {
    pub catalog_id: PhotoId,
    /// The immutable portable identity (`album.json` `photos[].id`).
    pub photo_id: String,
    pub original_path: String,
    pub edit_path: String,
    pub sha256: String,
    pub edit_sha256: String,
    pub byte_size: u64,
    /// Revision of the edit document, raised only when the photo's portable state changes.
    pub edit_revision: u64,
    /// Fingerprint of the catalog photo's portable state at that revision.
    pub fingerprint: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct DestinationRecord {
    /// The device-local catalog album this record belongs to.
    pub album: AlbumId,
    pub config: DestinationConfig,
    /// The immutable album UUID shared by every destination copy.
    pub album_id: String,
    pub ledger: Ledger,
    pub photos: Vec<BoundPhoto>,
    /// Fingerprint of the album's portable state; a mismatch means unsynced changes.
    pub fingerprint: u64,
    pub verified_fingerprint: Option<u64>,
    pub last_sync: Option<String>,
    /// Photos last examined without any readable original (no local file and no verified copy in
    /// any album). The sync skips them instead of failing the whole album, and the grid shows a
    /// red cloud so the lost file stays visible. A later sync that reads the photo clears it.
    pub unreadable: Vec<PhotoId>,
}

impl Default for DestinationRecord {
    fn default() -> Self {
        Self {
            album: AlbumId(0),
            config: DestinationConfig { kind: DestinationKind::LocalFolder, root: String::new(), path: String::new() },
            album_id: String::new(),
            ledger: Ledger::default(),
            photos: Vec::new(),
            fingerprint: 0,
            verified_fingerprint: None,
            last_sync: None,
            unreadable: Vec::new(),
        }
    }
}

/// Device-local destination bookkeeping. Rebuildable from destination manifests, except pending
/// unsynced changes in the catalog.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Destinations {
    pub records: Vec<DestinationRecord>,
}

impl Destinations {
    pub fn record(&self, id: AlbumId) -> Option<&DestinationRecord> {
        self.records.iter().find(|r| r.album == id)
    }
    pub fn record_mut(&mut self, id: AlbumId) -> Option<&mut DestinationRecord> {
        self.records.iter_mut().find(|r| r.album == id)
    }
    pub fn by_album_uuid(&self, album_id: &str) -> Option<&DestinationRecord> {
        self.records.iter().find(|r| r.album_id == album_id)
    }
    pub fn upsert(&mut self, album: AlbumId, mut record: DestinationRecord) {
        record.album = album;
        match self.records.iter_mut().find(|r| r.album == album) {
            Some(slot) => *slot = record,
            None => self.records.push(record),
        }
    }
    pub fn remove(&mut self, album: AlbumId) {
        self.records.retain(|r| r.album != album);
    }
}

/// Storage operations the host performs for a destination.
///
/// `root`/`path` are passed separately so discovery can list a root before an album folder is
/// chosen. Implementations must never overwrite an existing object: the catalog's
/// [`DestinationStorage`] relies on that for immutable, checksum-addressed commits.
pub trait DestinationIo: Send + Sync {
    fn storage(&self, kind: DestinationKind, root: &str, path: &str) -> std::result::Result<Box<dyn DestinationStorage>, String>;
    /// Read a photo's original (the source URI/path the catalog holds).
    fn read_source(&self, path: &str) -> std::result::Result<Vec<u8>, String>;
    /// A device-local source path for a destination object (an Android document URI, or a file
    /// path): stored as the photo's fallback so it is read when the SD card is gone.
    fn uri_for(&self, kind: DestinationKind, root: &str, path: &str, relative: &str) -> std::result::Result<String, String>;
}

/// The native backend: destination folders are ordinary directories.
#[cfg(not(target_arch = "wasm32"))]
pub struct LocalDestinationIo;

#[cfg(not(target_arch = "wasm32"))]
impl DestinationIo for LocalDestinationIo {
    fn storage(&self, kind: DestinationKind, root: &str, path: &str) -> std::result::Result<Box<dyn DestinationStorage>, String> {
        if kind != DestinationKind::LocalFolder {
            return Err("This host only supports local-folder destinations".into());
        }
        let base = safe_join(Path::new(root), path)?;
        Ok(Box::new(LocalStorage { base }))
    }
    fn read_source(&self, path: &str) -> std::result::Result<Vec<u8>, String> {
        std::fs::read(path).map_err(|e| format!("{path}: {e}"))
    }
    fn uri_for(&self, kind: DestinationKind, root: &str, path: &str, relative: &str) -> std::result::Result<String, String> {
        if kind != DestinationKind::LocalFolder {
            return Err("This host only supports local-folder destinations".into());
        }
        let base = safe_join(Path::new(root), path)?;
        let joined = safe_join(&base, relative)?;
        Ok(joined.to_string_lossy().to_string())
    }
}

/// Join `path` below `base`, refusing absolute or escaping components. Never used on untrusted
/// manifest paths alone: `destination::validate_path` checks those first.
#[cfg(not(target_arch = "wasm32"))]
fn safe_join(base: &Path, path: &str) -> std::result::Result<PathBuf, String> {
    let mut out = base.to_path_buf();
    if path.is_empty() {
        return Ok(out);
    }
    destination::validate_path(path).map_err(|e| e.to_string())?;
    for part in path.split('/') {
        if part.is_empty() {
            return Err("Empty destination path component".into());
        }
        out.push(part);
    }
    if out.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err("Unsafe destination path".into());
    }
    Ok(out)
}

#[cfg(not(target_arch = "wasm32"))]
struct LocalStorage {
    base: PathBuf,
}

#[cfg(not(target_arch = "wasm32"))]
impl LocalStorage {
    fn path(&self, path: &str) -> std::result::Result<PathBuf, destination::Error> {
        safe_join(&self.base, path).map_err(destination::Error::Invalid)
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl DestinationStorage for LocalStorage {
    fn list(&self, path: &str) -> std::result::Result<Vec<String>, destination::Error> {
        let dir = self.path(path)?;
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(destination::Error::Io(e)),
        };
        let mut names = Vec::new();
        for entry in entries {
            let entry = entry?;
            if let Some(name) = entry.file_name().to_str() {
                names.push(name.to_string());
            }
        }
        names.sort();
        Ok(names)
    }
    fn read(&self, path: &str) -> std::result::Result<Box<dyn Read + Send>, destination::Error> {
        let target = self.path(path)?;
        match std::fs::File::open(&target) {
            Ok(file) => Ok(Box::new(std::io::BufReader::new(file))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(destination::Error::Missing(path.into())),
            Err(e) => Err(destination::Error::Io(e)),
        }
    }
    fn write_new(&mut self, path: &str, source: &mut dyn Read) -> std::result::Result<(), destination::Error> {
        let target = self.path(path)?;
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&target)?;
        std::io::copy(source, &mut file)?;
        file.sync_all()?;
        Ok(())
    }
    fn remove(&mut self, path: &str) -> std::result::Result<(), destination::Error> {
        match std::fs::remove_file(self.path(path)?) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Err(destination::Error::Missing(path.into())),
            Err(e) => Err(destination::Error::Io(e)),
        }
    }
    fn size_of(&self, path: &str) -> std::result::Result<Option<u64>, destination::Error> {
        match std::fs::metadata(self.path(path)?) {
            Ok(meta) => Ok(Some(meta.len())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(destination::Error::Io(e)),
        }
    }
    fn list_sized(&self, path: &str) -> std::result::Result<Vec<(String, u64)>, destination::Error> {
        let dir = self.path(path)?;
        let entries = match std::fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(destination::Error::Io(e)),
        };
        let mut out = Vec::new();
        for entry in entries {
            let entry = entry?;
            if let Some(name) = entry.file_name().to_str() {
                out.push((name.to_string(), entry.metadata().map(|m| m.len()).unwrap_or(0)));
            }
        }
        out.sort();
        Ok(out)
    }
}

/// Status shown by `destination.status`, the sidebar dot and album details.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DestinationStatus {
    pub album: AlbumId,
    pub dot: SyncDot,
    pub label: String,
    pub kind: DestinationKind,
    pub path: String,
    /// `completed_bytes / total_bytes` when known.
    pub progress: f64,
    pub completed_bytes: u64,
    pub total_bytes: u64,
    pub verified_files: usize,
    pub revision: u64,
    pub verified_revision: Option<u64>,
    /// Destination availability, separate from the last verified sync state.
    pub available: Option<bool>,
    pub paused: bool,
    pub conflict: bool,
    pub error: Option<String>,
    pub last_sync: Option<String>,
    /// The album's portable-state fingerprint now, and the one the destination was verified at:
    /// a mismatch is what keeps a started album from being green.
    pub fingerprint: u64,
    pub verified_fingerprint: Option<u64>,
    /// The last sync published its manifest commit (a missing one also keeps it from green).
    pub committed: bool,
    /// Photos whose portable state differs from their bound copy (the album needs a sync), up to
    /// a readable number: diagnostics for "why is this album not green".
    pub changed_photos: Vec<u64>,
}

/// A running job's verified bindings, saved beside the catalog. Android can kill the app while a
/// long sync runs (screen off, low memory); the next attempt then starts from this checkpoint
/// instead of photo 0, and the cloud badges survive the restart.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct JobCheckpoint {
    album: u64,
    photos: Vec<BoundPhoto>,
}

fn checkpoint_path(dir: &Path, album: AlbumId) -> PathBuf {
    dir.join(format!("destination-progress-{}.json", album.0))
}

/// Bindings a previous attempt of this album saved before it was interrupted.
fn load_checkpoint(dir: Option<&Path>, album: AlbumId) -> Vec<BoundPhoto> {
    let Some(dir) = dir else { return Vec::new() };
    let Ok(bytes) = std::fs::read(checkpoint_path(dir, album)) else { return Vec::new() };
    serde_json::from_slice::<JobCheckpoint>(&bytes).map(|checkpoint| checkpoint.photos).unwrap_or_default()
}

fn write_checkpoint(path: &Path, album: AlbumId, photos: &[BoundPhoto]) {
    let Ok(body) = serde_json::to_vec(&JobCheckpoint { album: album.0, photos: photos.to_vec() }) else { return };
    let temporary = path.with_extension("json.tmp");
    if std::fs::write(&temporary, &body).is_ok() && std::fs::rename(&temporary, path).is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
}

/// Drop an album's checkpoint: its bindings are part of the committed record now (or the album is
/// gone).
pub(crate) fn clear_checkpoint(dir: Option<&Path>, album: AlbumId) {
    if let Some(dir) = dir {
        let _ = std::fs::remove_file(checkpoint_path(dir, album));
    }
}

/// A detached sync snapshot: enough to copy and verify an album on a worker thread without
/// touching [`Session`]. Build it on the UI thread with [`Session::destination_job`], run it with
/// the host's [`DestinationIo`], then apply the result with [`Session::destination_apply`].
#[derive(Clone, Debug)]
pub struct DestinationJob {
    pub album: AlbumId,
    pub album_id: String,
    pub name: String,
    pub config: DestinationConfig,
    pub record: DestinationRecord,
    /// Verified copies of photos from **any** album (photo → URI), so a photo whose local file is
    /// gone and whose single `Photo.fallback` is stale can still be read from the destination.
    pub copies: BTreeMap<PhotoId, String>,
    pub photos: Vec<Photo>,
    pub now: String,
    /// Bindings this job verified before a failed attempt. The host retries the same job object
    /// after a transport error, so a retry continues from here instead of re-reading every photo
    /// it already uploaded (which made a flaky link restart the album from photo 0 every time).
    pub verified: Arc<Mutex<Vec<BoundPhoto>>>,
    /// Where the run saves [`Self::verified`] so a restarted process resumes instead of starting
    /// over. `None` when the session has no library on disk (in-memory catalogs, tests).
    pub checkpoint: Option<PathBuf>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct DestinationProgress {
    pub completed_bytes: u64,
    pub total_bytes: u64,
    pub files: u64,
    pub total_files: u64,
    /// Coarse stage: 2 destination opened, 3 manifest read, 4 reading a photo, 5 photo read,
    /// 6 original written, 7 edit written, 8 checking the whole copy and committing, 9 done.
    pub stage: u8,
}

#[derive(Clone, Debug)]
pub struct DestinationJobResult {
    pub record: DestinationRecord,
    pub revision: u64,
    pub token: String,
    pub files: usize,
    pub bytes: u64,
    pub fingerprint: u64,
    /// File names of the photos this run had to skip because no readable original existed. The
    /// rest of the album is synced and published as usual.
    pub skipped: Vec<String>,
}

impl DestinationJob {
    /// Copy, verify and publish; no `Session`, catalog or UI access. Returns the record to apply.
    pub fn run(&self, io: &Arc<dyn DestinationIo>) -> std::result::Result<DestinationJobResult, String> {
        self.run_with_progress(io, &|_| {})
    }

    /// [`DestinationJob::run`] reporting one update after each photo is copied and its edit
    /// document is written. The closure runs on the worker thread.
    pub fn run_with_progress(
        &self,
        io: &Arc<dyn DestinationIo>,
        progress: &(dyn Fn(DestinationProgress) + Sync),
    ) -> std::result::Result<DestinationJobResult, String> {
        self.config.validate()?;
        // The album badge is orange for exactly this window: a sync job is running for it.
        let _syncing = begin_album_sync(&self.album_id, self.album.0);
        let total_bytes = self.photos.iter().filter(|p| p.in_library()).map(|p| p.file_size).sum();
        let total_files = self.photos.iter().filter(|p| p.in_library()).count() as u64;
        progress(DestinationProgress { total_bytes, total_files, ..Default::default() });
        let mut record = self.record.clone();
        record.config = self.config.clone();
        record.album_id = self.album_id.clone();
        let mut storage = io.storage(self.config.kind, &self.config.root, &self.config.path)?;
        storage.prepare().map_err(|e| e.to_string())?;
        progress(DestinationProgress { total_bytes, total_files, stage: 2, ..Default::default() });

        let head = match destination::read_head(storage.as_ref()) {
            Ok(head) => Some(head),
            Err(destination::Error::Missing(_)) => None,
            Err(e) => return Err(e.to_string()),
        };
        if let Some(head) = &head
            && head.manifest.album_id != record.album_id
        {
            return Err("The destination album has a different identity; refusing to overwrite it".into());
        }
        progress(DestinationProgress { total_bytes, total_files, stage: 3, ..Default::default() });
        // What the destination already holds, listed once (a folder at a time): the re-check for
        // photos an earlier run uploaded and verified. Anything missing or the wrong size below is
        // uploaded again instead of being trusted.
        let present = destination_presence(storage.as_mut());
        // This run's own uploads are not "already uploaded" yet: start from a clean slate for this
        // album's photos so the badge cannot claim a copy from an interrupted earlier run.
        clear_uploaded_in_run(self.photos.iter().map(|photo| photo.id));
        let mut manifest = match &head {
            Some(head) => head.manifest.clone(),
            None => {
                let mut manifest = Manifest::new(&self.name, &self.now);
                manifest.album_id = record.album_id.clone();
                manifest
            }
        };
        manifest.name = self.name.clone();
        manifest.revision =
            if head.is_some() { manifest.revision.checked_add(1).ok_or_else(|| "Album revision limit reached".to_string())? } else { 1 };
        manifest.photos.clear();

        // Upload different photos concurrently. The shared gate caps the total across all albums,
        // and its pause flag stops workers before they start the next photo.
        let queue: Vec<usize> = self.photos.iter().enumerate().filter(|(_, p)| p.in_library()).map(|(i, _)| i).collect();
        // Spawn enough threads for the largest setting; the shared gate decides how many actually
        // run, so changing the worker count takes effect on running jobs too.
        let worker_count = queue.len().min(16).max(1);
        let next = AtomicUsize::new(0);
        let completed = AtomicU64::new(0);
        let files_done = AtomicU64::new(0);
        let failure: Mutex<Option<String>> = Mutex::new(None);
        let finished: Mutex<Vec<(usize, BoundPhoto, PortablePhoto, Option<(String, String)>)>> = Mutex::new(Vec::new());
        // Photos whose original could not be read from any source. One lost file must not stop the
        // album: record it, keep the rest syncing, and let the UI mark it red.
        let skipped: Mutex<Vec<(usize, PhotoId)>> = Mutex::new(Vec::new());
        // Write the resume checkpoint at most this often: it grows with the album.
        let checkpointed = Mutex::new(Instant::now());
        // One photo's outcome. A missing original is a per-photo skip; anything else fails the job
        // (transport and checksum errors are retried by the host, the rest need the user).
        enum Stage {
            /// The photo, and its edit document when this run can vouch for it (path, SHA-256).
            Synced(BoundPhoto, PortablePhoto, Option<(String, String)>),
            Unreadable,
        }
        // Register this album so the shared gate reserves a fair share for it, and drop the
        // registration as soon as the photo stage ends so publishing is not counted as uploading.
        let job_guard = begin_upload_job(self.album.0);
        std::thread::scope(|scope| {
            for _ in 0..worker_count {
                scope.spawn(|| {
                    let mut storage = match io.storage(self.config.kind, &self.config.root, &self.config.path) {
                        Ok(storage) => storage,
                        Err(e) => {
                            if let Ok(mut slot) = failure.lock()
                                && slot.is_none()
                            {
                                *slot = Some(e);
                            }
                            return;
                        }
                    };
                    loop {
                        if failure.lock().map(|f| f.is_some()).unwrap_or(true) {
                            break;
                        }
                        let Some(_permit) = acquire_upload_permit(self.album.0) else {
                            // The user paused this album: stop the run, not an error.
                            if let Ok(mut slot) = failure.lock()
                                && slot.is_none()
                            {
                                *slot = Some(PAUSED.to_string());
                            }
                            break;
                        };
                        if failure.lock().map(|f| f.is_some()).unwrap_or(true) {
                            break;
                        }
                        let slot = next.fetch_add(1, Ordering::Relaxed);
                        let Some(&index) = queue.get(slot) else { break };
                        let photo = &self.photos[index];
                        // The UI shows an orange cloud for the photos actually in this stage (not
                        // the queued ones) while the worker reads, uploads and verifies.
                        let _uploading = begin_photo_upload(photo.id);
                        let stage = |stage: u8| {
                            progress(DestinationProgress {
                                completed_bytes: completed.load(Ordering::Relaxed),
                                total_bytes,
                                files: files_done.load(Ordering::Relaxed),
                                total_files,
                                stage,
                            })
                        };
                        // The committed binding, else one this job verified in an earlier attempt.
                        let old = record
                            .photos
                            .iter()
                            .find(|b| b.catalog_id == photo.id)
                            .cloned()
                            .or_else(|| self.verified.lock().ok().and_then(|list| list.iter().find(|b| b.catalog_id == photo.id).cloned()));
                        let outcome =
                            sync_photo(io, photo, old.as_ref(), &record, &self.copies, storage.as_mut(), &present, &stage).map(
                                |synced| match synced {
                                    Some((bound, portable, edit)) => Stage::Synced(bound, portable, edit),
                                    None => Stage::Unreadable,
                                },
                            );
                        if let Ok(Stage::Synced(bound, _, _)) = &outcome
                            && let Ok(mut list) = self.verified.lock()
                        {
                            list.retain(|b| b.catalog_id != bound.catalog_id);
                            list.push(bound.clone());
                            // A long album must survive the app being killed: save what is verified,
                            // at most every ten seconds (the file grows with the album).
                            if let Some(path) = &self.checkpoint
                                && let Ok(mut last) = checkpointed.lock()
                                && last.elapsed() >= Duration::from_secs(10)
                            {
                                *last = Instant::now();
                                write_checkpoint(path, self.album, &list);
                            }
                        }
                        match outcome {
                            Ok(Stage::Synced(bound, portable, edit)) => {
                                mark_uploaded_in_run(photo.id);
                                if let Ok(mut list) = finished.lock() {
                                    list.push((index, bound, portable, edit));
                                }
                                let done_bytes = completed.fetch_add(photo.file_size, Ordering::Relaxed) + photo.file_size;
                                let done_files = files_done.fetch_add(1, Ordering::Relaxed) + 1;
                                progress(DestinationProgress { completed_bytes: done_bytes, total_bytes, files: done_files, total_files, stage: 7 });
                            }
                            Ok(Stage::Unreadable) => {
                                log::warn!("destination: {}: can't read the original; skipped for this sync", photo.file_name);
                                if let Ok(mut list) = skipped.lock() {
                                    list.push((index, photo.id));
                                }
                            }
                            Err(e) => {
                                if let Ok(mut slot) = failure.lock()
                                    && slot.is_none()
                                {
                                    *slot = Some(e);
                                }
                                break;
                            }
                        }
                    }
                });
            }
        });
        if let Some(e) = failure.into_inner().unwrap_or(None) {
            // Keep the attempt's verified bindings (and their saved checkpoint): the retry — in this
            // process or after a restart — resumes from them.
            if let (Some(path), Ok(list)) = (&self.checkpoint, self.verified.lock()) {
                write_checkpoint(path, self.album, &list);
            }
            return Err(e);
        }
        drop(job_guard);
        // Photos skipped because no readable original existed. The album still publishes; the
        // record keeps the list so the UI can keep marking them red.
        let mut unreadable = skipped.into_inner().unwrap_or_default();
        unreadable.sort_unstable_by_key(|(index, _)| *index);
        let unreadable_names: Vec<String> = unreadable.iter().filter_map(|(index, _)| self.photos.get(*index).map(|p| p.file_name.clone())).collect();
        let unreadable_ids: Vec<PhotoId> = unreadable.iter().map(|(_, id)| *id).collect();
        let mut order = finished.into_inner().unwrap_or_default();
        order.sort_by_key(|(index, _, _, _)| *index);
        let mut bounds = Vec::with_capacity(order.len());
        // Edit documents this run can vouch for: it hashed the exact bytes it wrote, or the photo's
        // committed binding is unchanged and its document is still listed on the destination. The
        // publish step then does not download every document (one request per photo on UGREENlink).
        let mut verified_edits = BTreeMap::new();
        for (_, bound, portable, edit) in order {
            if let Some((path, sha)) = edit {
                verified_edits.insert(path, sha);
            }
            bounds.push(bound);
            manifest.photos.push(portable);
        }
        let total = completed.load(Ordering::Relaxed);

        progress(DestinationProgress { completed_bytes: total, total_bytes, files: bounds.len() as u64, total_files, stage: 8 });
        let parent = head.as_ref().map(|h| h.token.clone());
        let published = destination::publish_with(storage.as_mut(), &manifest, parent.as_deref(), &verified_edits).map_err(|e| e.to_string())?;
        // `publish` may advance the revision when it repairs an interrupted bootstrap; the head is
        // authoritative for the ledger.
        manifest.revision = published.manifest.revision;
        progress(DestinationProgress { completed_bytes: total, total_bytes, files: bounds.len() as u64, total_files, stage: 9 });
        let fingerprint = album_fingerprint_from(&self.photos);
        record.photos = bounds;
        record.fingerprint = fingerprint;
        record.verified_fingerprint = Some(fingerprint);
        record.last_sync = Some(self.now.clone());
        record.ledger.revision = manifest.revision;
        record.ledger.verified_revision = Some(manifest.revision);
        record.ledger.committed_token = Some(published.token.clone());
        record.ledger.completed_bytes = total;
        record.ledger.total_bytes = total;
        record.ledger.verified_files = manifest.photos.len();
        record.ledger.available = Some(true);
        record.ledger.started = true;
        record.ledger.error = None;
        record.ledger.conflict = false;
        record.unreadable = unreadable_ids;
        Ok(DestinationJobResult {
            record,
            revision: manifest.revision,
            token: published.token,
            files: manifest.photos.len(),
            bytes: total,
            fingerprint,
            skipped: unreadable_names,
        })
    }
}

/// A stable, UUID-shaped destination id for a catalog photo in one album. Retries after a failed
/// publish then reuse the same `originals/` and `edits/` paths instead of uploading the whole
/// album again under fresh ids.
fn stable_photo_id(album_id: &str, photo: PhotoId) -> String {
    let hex = destination::sha256(format!("{album_id}:{}", photo.0).as_bytes());
    let mut raw = hex.as_bytes().get(..32).unwrap_or_default().to_vec();
    if raw.len() == 32 {
        raw[12] = b'5';
        raw[16] = b'8';
    }
    let s = String::from_utf8_lossy(&raw).into_owned();
    format!("{}-{}-{}-{}-{}", &s[0..8], &s[8..12], &s[12..16], &s[16..20], &s[20..32])
}

pub fn album_fingerprint_from(photos: &[Photo]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325;
    for photo in photos {
        if !photo.in_library() {
            continue;
        }
        hash = fnv(hash, &photo.id.0.to_le_bytes());
        hash = fnv(hash, &photo_fingerprint(photo).to_le_bytes());
    }
    hash
}

// ------------------------------------------------------------------------- item fingerprints

fn fnv(mut hash: u64, bytes: &[u8]) -> u64 {
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn json_bytes<T: Serialize>(value: &T) -> Vec<u8> {
    serde_json::to_vec(value).unwrap_or_default()
}

/// What a destination copy must match: ratings, flags, labels, metadata, develop settings, masks
/// (through the develop hash) and the file's content identity. Source paths and local flags are
/// excluded: moving a card and reimporting a record must not demand a resync.
pub fn photo_fingerprint(photo: &Photo) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325;
    hash = fnv(hash, photo.file_name.as_bytes());
    hash = fnv(hash, &photo.file_size.to_le_bytes());
    hash = fnv(hash, photo.content_hash.as_deref().unwrap_or("").as_bytes());
    hash = fnv(hash, &[photo.rating]);
    hash = fnv(hash, &json_bytes(&photo.flag));
    hash = fnv(hash, &json_bytes(&photo.label));
    hash = fnv(hash, photo.captured.as_deref().unwrap_or("").as_bytes());
    hash = fnv(hash, photo.edited.as_deref().unwrap_or("").as_bytes());
    hash = fnv(hash, &photo.develop.hash64().to_le_bytes());
    hash = fnv(hash, &json_bytes(&photo.meta));
    hash
}

pub fn album_fingerprint(catalog: &lightcraft_catalog::Catalog, album: AlbumId) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325;
    for id in catalog.album_photos(album) {
        let Some(photo) = catalog.photo(id) else { continue };
        if !photo.in_library() {
            continue;
        }
        hash = fnv(hash, &id.0.to_le_bytes());
        hash = fnv(hash, &photo_fingerprint(photo).to_le_bytes());
    }
    hash
}

// ------------------------------------------------------------------------------- session API

fn io_or_error(s: &Session) -> Result<Arc<dyn DestinationIo>> {
    s.destination_io.clone().ok_or_else(|| EngineError::Other("Destination storage is unavailable in this build".into()))
}

fn parse_kind(value: &str) -> Result<DestinationKind> {
    match value {
        "localFolder" | "local" => Ok(DestinationKind::LocalFolder),
        "ugreenLink" | "nas" => Ok(DestinationKind::UgreenLink),
        other => Err(EngineError::Other(format!("Unknown destination kind `{other}`"))),
    }
}

fn album_id_param(p: &Value, cmd: &str) -> Result<AlbumId> {
    p.get("id").and_then(Value::as_u64).map(AlbumId).ok_or_else(|| EngineError::BadParams { cmd: cmd.into(), msg: "missing album `id`".into() })
}

fn config_param(p: &Value) -> Result<DestinationConfig> {
    let kind = parse_kind(p.get("kind").and_then(Value::as_str).unwrap_or("localFolder"))?;
    let root = p.get("root").and_then(Value::as_str).or_else(|| p.get("locator").and_then(Value::as_str)).unwrap_or_default();
    let album = p.get("name").and_then(Value::as_str).unwrap_or("Album");
    let path = p.get("path").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| safe_folder_name(album));
    Ok(DestinationConfig { kind, root: root.to_string(), path })
}

/// A user-friendly but safe destination folder name (`Vietnam — Hanoi` → `Vietnam — Hanoi`; path
/// separators, control characters and a trailing dot/space become `-`).
pub fn safe_folder_name(name: &str) -> String {
    let mut out = String::new();
    for ch in name.trim().chars() {
        let ch = match ch {
            '/' | '\\' | ':' | '%' | '?' | '#' | '*' | '"' | '<' | '>' | '|' => '-',
            c if c.is_control() => '-',
            c => c,
        };
        out.push(ch);
        if out.chars().count() >= 120 {
            break;
        }
    }
    let out = out.trim().trim_end_matches([' ', '.']).to_string();
    if out.is_empty() { "Album".into() } else { out }
}

impl Session {
    pub fn set_destination_io(&mut self, io: Arc<dyn DestinationIo>) {
        self.destination_io = Some(io);
    }

    /// Does this photo have a verified copy at a destination? A copy uploaded by a sync that is
    /// still running counts too (its manifest commit has not landed yet): the grid and the loupe
    /// show a cloud badge for it and the storage filter finds it.
    pub fn photo_on_destination(&self, id: PhotoId) -> bool {
        self.destination_photos.contains(&id) || photo_uploaded_in_run(id)
    }

    /// Did the last sync for one of this photo's albums find no readable original (no local file
    /// and no verified copy anywhere)? The grid shows a red cloud for it; syncing the rest of the
    /// album still succeeded.
    pub fn photo_unreadable(&self, id: PhotoId) -> bool {
        self.destination_unreadable.contains(&id)
    }

    /// Is the photo's own file on this device? A `ugreen://` source is the NAS copy, and an
    /// unknown answer (the background probe has not looked yet) shows nothing rather than guess.
    pub fn photo_on_device(&self, photo: &Photo) -> bool {
        match &photo.source {
            Source::File { path } if !path.starts_with("ugreen://") => self.media.availability.exists(path) == Some(true),
            _ => false,
        }
    }

    /// Rebuild the per-photo destination index after the records change.
    pub(crate) fn rebuild_destination_photos(&mut self) {
        self.destination_photos =
            self.destinations.records.iter().flat_map(|r| r.photos.iter().filter(|b| !b.original_path.is_empty()).map(|b| b.catalog_id)).collect();
        self.destination_unreadable = self.destinations.records.iter().flat_map(|r| r.unreadable.iter().copied()).collect();
        // A run that was interrupted (Android killed the app, or the user closed it) left its
        // verified bindings in a checkpoint beside the catalog: those photos are on the
        // destination, so their cloud badge and the storage filter must not forget them.
        if let Some(dir) = self.library.as_ref().map(|library| library.dir.clone())
            && let Ok(entries) = std::fs::read_dir(&dir)
        {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !name.starts_with("destination-progress-") || !name.ends_with(".json") {
                    continue;
                }
                if let Ok(bytes) = std::fs::read(entry.path())
                    && let Ok(checkpoint) = serde_json::from_slice::<JobCheckpoint>(&bytes)
                {
                    self.destination_photos.extend(checkpoint.photos.iter().filter(|b| !b.original_path.is_empty()).map(|b| b.catalog_id));
                }
            }
        }
        self.destination_revision = self.destination_revision.wrapping_add(1);
    }

    pub fn destination_record(&self, id: AlbumId) -> Option<&DestinationRecord> {
        self.destinations.record(id)
    }

    /// The album's dot, or `None` when it has no destination. Cheap: no destination I/O.
    pub fn destination_dot(&self, id: AlbumId) -> Option<SyncDot> {
        self.destination_record(id).map(|r| self.destination_dot_of(r))
    }

    fn destination_dot_of(&self, record: &DestinationRecord) -> SyncDot {
        // Orange is a job in progress, green is a verified copy of what the album holds now, and
        // no mark is everything else: never started, changes waiting, paused or failed.
        if album_syncing(&record.album_id, record.album.0) {
            SyncDot::Orange
        } else if self.destination_current(record) {
            SyncDot::Green
        } else {
            SyncDot::Grey
        }
    }

    /// Every original and edit document the album holds now is verified at the destination and the
    /// manifest is committed for that same content.
    fn destination_current(&self, record: &DestinationRecord) -> bool {
        let ledger = &record.ledger;
        ledger.verified_revision == Some(ledger.revision)
            && ledger.committed_token.is_some()
            && ledger.error.is_none()
            && !ledger.conflict
            && record.verified_fingerprint == Some(record.fingerprint)
    }

    /// The album had a sync before, is not paused or failed for good, and its content changed since
    /// (or the last attempt did not finish): automatic sync may pick it up again. A never-started
    /// album is not stale: the user presses Sync on it first.
    pub fn destination_needs_sync(&self, id: AlbumId) -> bool {
        let Some(record) = self.destination_record(id) else { return false };
        record.ledger.started
            && !record.ledger.paused
            && !record.ledger.conflict
            && !self.destination_current(record)
            && record.ledger.error.as_deref().is_none_or(retryable_error)
    }

    fn destination_label(&self, record: &DestinationRecord) -> String {
        let label = |dot: SyncDot| match dot {
            // (a started album that is not current has changes after its last sync: say so, or a
            // paused album just says "Paused" and nothing shows that it wants a sync)
            SyncDot::Grey if record.ledger.started => "Not synced - changes since the last sync",
            SyncDot::Grey => "Not synced",
            SyncDot::Green => "Synced",
            SyncDot::Orange => "Syncing",
        };
        if album_syncing(&record.album_id, record.album.0) {
            let ledger = &record.ledger;
            if ledger.total_bytes > 0 && ledger.completed_bytes < ledger.total_bytes {
                let percent = ledger.completed_bytes.saturating_mul(100) / ledger.total_bytes;
                return format!("Syncing {percent}%");
            }
            return label(SyncDot::Orange).into();
        }
        if record.ledger.paused {
            return if self.destination_current(record) { "Paused".into() } else { "Paused - changes since the last sync".into() };
        }
        if record.ledger.conflict {
            return "Conflict — both versions preserved".into();
        }
        if record.ledger.error.is_some() {
            return "Sync failed — retry".into();
        }
        if record.ledger.available == Some(false) {
            return "Waiting for destination".into();
        }
        label(self.destination_dot_of(record)).into()
    }

    pub fn destination_status(&self, id: AlbumId) -> Option<DestinationStatus> {
        let record = self.destination_record(id)?;
        let ledger = &record.ledger;
        let progress = if ledger.total_bytes == 0 { 0.0 } else { (ledger.completed_bytes as f64 / ledger.total_bytes as f64).clamp(0.0, 1.0) };
        Some(DestinationStatus {
            album: id,
            dot: self.destination_dot_of(record),
            label: self.destination_label(record),
            kind: record.config.kind,
            path: record.config.path.clone(),
            progress,
            completed_bytes: ledger.completed_bytes,
            total_bytes: ledger.total_bytes,
            verified_files: ledger.verified_files,
            revision: ledger.revision,
            verified_revision: ledger.verified_revision,
            available: ledger.available,
            paused: ledger.paused,
            conflict: ledger.conflict,
            error: ledger.error.clone(),
            last_sync: record.last_sync.clone(),
            fingerprint: record.fingerprint,
            verified_fingerprint: record.verified_fingerprint,
            committed: ledger.committed_token.is_some(),
            changed_photos: {
                let mut changed = Vec::new();
                for bound in &record.photos {
                    let same = self.catalog.photo(bound.catalog_id).is_some_and(|p| photo_fingerprint(p) == bound.fingerprint);
                    if !same {
                        changed.push(bound.catalog_id.0);
                        if changed.len() >= 64 {
                            break;
                        }
                    }
                }
                changed
            },
        })
    }

    /// Recompute each destination album's fingerprint and turn a green album orange as soon as an
    /// edit, rating, metadata change or membership change makes the destination stale. Cheap: only
    /// destination albums are walked, and only their binding list.
    pub fn refresh_destination_fingerprints(&mut self) {
        let mut dirty = false;
        let albums: Vec<AlbumId> = self.destinations.records.iter().map(|r| r.album).collect();
        for album in albums {
            let fingerprint = album_fingerprint(&self.catalog, album);
            if let Some(record) = self.destinations.record_mut(album)
                && record.fingerprint != fingerprint
            {
                record.fingerprint = fingerprint;
                dirty = true;
            }
        }
        if dirty {
            if let Err(e) = self.save_destinations() {
                log::error!("destinations: {e}");
            }
            // The sidebar and album views cache by catalog revision; the dot is read directly.
            self.catalog.revision = self.catalog.revision.wrapping_add(1);
        }
    }

    pub fn save_destinations(&mut self) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(&self.destinations).map_err(|e| EngineError::Other(format!("destinations: {e}")))?;
        let Some(lib) = self.library.as_mut() else { return Ok(()) };
        if lib.blocked.contains(&STORE_FILE) {
            return Err(EngineError::Other(format!("destinations: {STORE_FILE} couldn't be read when the library opened, so it isn't overwritten")));
        }
        lib.files.write_atomic(STORE_FILE, &bytes).map_err(|e| EngineError::Other(format!("destinations: {e}")))
    }

    /// `destination.configure`: bind an album to a destination folder. Keeps the portable identity
    /// and verified revision when the same folder is chosen again.
    pub fn destination_configure(&mut self, p: &Value) -> Result<Value> {
        let cmd = "destination.configure";
        let id = album_id_param(p, cmd)?;
        let album = self.catalog.album(id).ok_or_else(|| EngineError::Other("No such album".into()))?;
        if album.folder || album.is_smart() {
            return Err(EngineError::Other("Only a regular album can sync to a destination".into()));
        }
        let config = config_param(p)?;
        config.validate().map_err(EngineError::Other)?;
        let fingerprint = album_fingerprint(&self.catalog, id);
        let existing = self.destination_record(id).cloned();
        let changed = existing.as_ref().is_none_or(|r| r.config != config);
        let record = match existing {
            Some(mut r) => {
                if changed {
                    r.config = config;
                    r.ledger.started = false;
                    r.ledger.verified_revision = None;
                    r.ledger.committed_token = None;
                    r.verified_fingerprint = None;
                    // A different folder: an interrupted attempt's checkpoint names objects in the
                    // old one.
                    clear_checkpoint(self.library.as_ref().map(|library| library.dir.as_path()), id);
                }
                r
            }
            None => {
                let mut r = DestinationRecord { config, album_id: destination::new_id(), ..Default::default() };
                r.ledger.revision = 1;
                r
            }
        };
        let record = DestinationRecord { fingerprint, ..record };
        let mut stored = record.clone();
        if stored.album_id.is_empty() {
            stored.album_id = destination::new_id();
        }
        self.destinations.upsert(id, stored.clone());
        self.rebuild_destination_photos();
        self.save_destinations()?;
        Ok(self.destination_status(id).map(|s| serde_json::to_value(s).unwrap_or(Value::Null)).unwrap_or(Value::Null))
    }

    /// Clear a previous failure as soon as a new attempt starts, so the status strip shows live
    /// progress instead of the error from the last run. The rest of the ledger is untouched.
    pub fn destination_start(&mut self, id: AlbumId) {
        let Some(record) = self.destinations.record_mut(id) else { return };
        record.ledger.started = true;
        record.ledger.error = None;
        record.ledger.conflict = false;
        if let Err(e) = self.save_destinations() {
            log::error!("destinations: {e}");
        }
    }

    /// `destination.pause`: stop (or resume) this album only. The flag lives in the ledger, so the
    /// album stays paused across restarts until the user resumes it; automatic sync and the queue
    /// skip paused albums, and a running job stops before its next photo.
    pub fn destination_pause(&mut self, p: &Value) -> Result<Value> {
        let id = album_id_param(p, "destination.pause")?;
        let paused = p.get("paused").and_then(Value::as_bool).unwrap_or(true);
        let record = self.destinations.record_mut(id).ok_or_else(|| EngineError::Other("This album has no destination".into()))?;
        record.ledger.paused = paused;
        self.save_destinations()?;
        set_album_paused(id.0, paused);
        Ok(json!({
            "album": id.0,
            "paused": paused,
            "status": self.destination_status(id).map(|s| serde_json::to_value(s).unwrap_or(Value::Null)).unwrap_or(Value::Null),
        }))
    }

    /// `destination.status`: the persisted sync ledger (no destination I/O).
    pub fn destination_status_value(&self, p: &Value) -> Result<Value> {
        let id = album_id_param(p, "destination.status")?;
        self.destination_status(id)
            .map(|s| serde_json::to_value(s).unwrap_or(Value::Null))
            .ok_or_else(|| EngineError::Other("This album has no destination".into()))
    }

    /// `destination.refresh`: ask the destination whether the album is available, keeping that
    /// answer separate from the last verified sync state.
    pub fn destination_refresh(&mut self, p: &Value) -> Result<Value> {
        let id = album_id_param(p, "destination.refresh")?;
        let record = self.destination_record(id).cloned().ok_or_else(|| EngineError::Other("This album has no destination".into()))?;
        let available = destination_available(&io_or_error(self)?, &record.config);
        if let Some(record) = self.destinations.record_mut(id) {
            record.ledger.available = Some(available);
        }
        self.save_destinations()?;
        self.destination_status_value(p)
    }

    /// `destination.sync`: write every original and edit document to immutable destination paths,
    /// verify them by readback SHA-256, then publish the manifest commit. Green only after all of
    /// that, and no pending work.
    pub fn destination_sync(&mut self, p: &Value) -> Result<Value> {
        let id = album_id_param(p, "destination.sync")?;
        let result = self.destination_sync_inner(id, p);
        if let Err(e) = &result {
            if let Some(record) = self.destinations.record_mut(id) {
                record.ledger.started = true;
                record.ledger.error = Some(e.to_string());
                record.ledger.conflict = e.to_string().contains("Concurrent manifest");
                record.ledger.available = Some(false);
            }
            if let Err(save) = self.save_destinations() {
                log::error!("destinations: {save}");
            }
        }
        result
    }

    /// Build the detached sync snapshot on this thread (the catalog is only read here).
    pub fn destination_job(&self, id: AlbumId) -> Result<DestinationJob> {
        let record = self.destination_record(id).cloned().ok_or_else(|| EngineError::Other("Configure a destination for this album first".into()))?;
        record.config.validate().map_err(EngineError::Other)?;
        let album = self.catalog.album(id).cloned().ok_or_else(|| EngineError::Other("No such album".into()))?;
        let photos: Vec<Photo> =
            self.catalog.album_photos(id).into_iter().filter_map(|photo| self.catalog.photo(photo).map(|p| (**p).clone())).collect();
        let album_id = if record.album_id.is_empty() { destination::new_id() } else { record.album_id.clone() };
        // Every album's verified copies, so a deleted local file can be read from any album that
        // still holds it (the content hash makes them interchangeable).
        let mut copies = BTreeMap::new();
        if let Some(io) = &self.destination_io {
            for r in &self.destinations.records {
                for b in &r.photos {
                    if b.original_path.is_empty() || copies.contains_key(&b.catalog_id) {
                        continue;
                    }
                    if let Ok(uri) = io.uri_for(r.config.kind, &r.config.root, &r.config.path, &b.original_path) {
                        copies.insert(b.catalog_id, uri);
                    }
                }
            }
        }
        Ok(DestinationJob {
            album: id,
            album_id,
            name: album.name.clone(),
            config: record.config.clone(),
            record,
            copies,
            photos,
            now: (self.clock)(),
            // An interrupted attempt leaves its verified bindings next to the catalog: pick them up
            // so a restart (or Android killing the process) continues instead of starting over.
            verified: Arc::new(Mutex::new(load_checkpoint(self.library.as_ref().map(|library| library.dir.as_path()), id))),
            checkpoint: self.library.as_ref().map(|library| checkpoint_path(&library.dir, id)),
        })
    }

    /// Apply a worker's verified result. An edit made while the worker ran leaves the album
    /// orange rather than claiming the old revision is still current.
    pub fn destination_apply(&mut self, id: AlbumId, result: DestinationJobResult) -> Result<Value> {
        let io = io_or_error(self)?;
        let mut record = result.record;
        let current = album_fingerprint(&self.catalog, id);
        if current != result.fingerprint {
            record.fingerprint = current;
            record.verified_fingerprint = None;
        }
        let mut ops = Vec::new();
        for bound in &record.photos {
            if let Ok(uri) = io.uri_for(record.config.kind, &record.config.root, &record.config.path, &bound.original_path) {
                ops.push(Op::SetFallback { id: bound.catalog_id, source: Some(Source::File { path: uri }) });
            }
        }
        // The committed bindings now answer for these photos; drop this run's provisional marks
        // and its resume checkpoint (the record is the durable answer from here on).
        clear_uploaded_in_run(record.photos.iter().map(|bound| bound.catalog_id));
        clear_checkpoint(self.library.as_ref().map(|library| library.dir.as_path()), id);
        if !ops.is_empty() {
            self.commit("Sync Album to Destination", Op::Batch { ops })?;
        }
        self.destinations.upsert(id, record.clone());
        self.rebuild_destination_photos();
        self.save_destinations()?;
        let dot = self.destination_dot_of(&record);
        let label = self.destination_label(&record);
        Ok(json!({
            "album": id.0,
            "albumId": record.album_id,
            "revision": result.revision,
            "commit": result.token,
            "files": result.files,
            "bytes": result.bytes,
            "skipped": result.skipped,
            "dot": dot,
            "label": label,
        }))
    }

    /// Record a worker failure without touching the catalog. A per-album pause stops the job on
    /// purpose, so it is never recorded as an error.
    pub fn destination_fail(&mut self, id: AlbumId, error: impl Into<String>) {
        let error = error.into();
        if error == PAUSED {
            return;
        }
        if let Some(record) = self.destinations.record_mut(id) {
            record.ledger.started = true;
            record.ledger.error = Some(error.clone());
            record.ledger.conflict = error.contains("Concurrent manifest");
            record.ledger.available = Some(false);
        }
        if let Err(e) = self.save_destinations() {
            log::error!("destinations: {e}");
        }
    }

    fn destination_sync_inner(&mut self, id: AlbumId, p: &Value) -> Result<Value> {
        let io = io_or_error(self)?;
        if self.destination_record(id).is_some_and(|r| r.ledger.paused) {
            if p.get("resume").and_then(Value::as_bool).unwrap_or(false) {
                self.destination_pause(&json!({"id": id.0, "paused": false}))?;
            } else {
                return Err(EngineError::Other("This album's sync is paused; resume it before syncing".into()));
            }
        }
        let job = self.destination_job(id)?;
        let result = job.run(&io).map_err(EngineError::Other)?;
        self.destination_apply(id, result)
    }

    /// Drop an album's destination binding (and its per-album pause) when the album itself is
    /// deleted, so `destinations.json` does not keep an orphan record that auto-sync keeps
    /// re-examining. The remote folder is left alone: nothing is deleted from the destination.
    pub fn forget_destination(&mut self, id: AlbumId) {
        let Some(record) = self.destinations.record(id) else {
            return;
        };
        clear_uploaded_in_run(record.photos.iter().map(|bound| bound.catalog_id));
        clear_checkpoint(self.library.as_ref().map(|library| library.dir.as_path()), id);
        self.destinations.remove(id);
        self.rebuild_destination_photos();
        set_album_paused(id.0, false);
        if let Err(e) = self.save_destinations() {
            log::error!("destinations: {e}");
        }
    }

    /// `destination.release`: only when the album is green and available, and never against the
    /// destination. App-managed copies inside the library's `Originals/` can be removed once the
    /// photo reads from its verified destination fallback; SD-card files are never deleted here.
    pub fn destination_release(&mut self, p: &Value) -> Result<Value> {
        let id = album_id_param(p, "destination.release")?;
        if p.get("deleteSource").and_then(Value::as_bool).unwrap_or(false) {
            return Err(EngineError::Other("Deleting SD-card files is a separate destructive action and is not enabled in this build".into()));
        }
        let record = self.destination_record(id).cloned().ok_or_else(|| EngineError::Other("This album has no destination".into()))?;
        if self.destination_dot_of(&record) != SyncDot::Green || record.ledger.available != Some(true) {
            return Err(EngineError::Other("Release is blocked until every original and edit is verified at the destination".into()));
        }
        if !p.get("deleteAppCopies").and_then(Value::as_bool).unwrap_or(false) {
            return Ok(json!({ "released": [], "removed": 0 }));
        }
        let Some(lib) = self.library.as_ref().filter(|l| l.on_disk) else {
            return Ok(json!({ "released": [], "removed": 0 }));
        };
        let originals = lib.originals_dir();
        let mut ops = Vec::new();
        let mut remove = Vec::new();
        let mut failed = Vec::new();
        for bound in &record.photos {
            let Some(photo) = self.catalog.photo(bound.catalog_id).cloned() else { continue };
            let Source::File { path } = &photo.source else { continue };
            let file = Path::new(path);
            if !file.starts_with(&originals) {
                continue;
            }
            let Some(Source::File { path: fallback }) = &photo.fallback else {
                failed.push(json!({"id": bound.catalog_id.0, "reason": "no verified destination fallback"}));
                continue;
            };
            ops.push(Op::Relink {
                id: bound.catalog_id,
                file_name: photo.file_name.clone(),
                source: Source::File { path: fallback.clone() },
                format: None,
                kind: None,
            });
            ops.push(Op::SetFallback { id: bound.catalog_id, source: None });
            remove.push((bound.catalog_id.0, file.to_path_buf()));
        }
        // Point the catalog at the destination first: a failed save must never leave records on
        // files that no longer exist.
        if !ops.is_empty() {
            self.commit("Release Local Copies", Op::Batch { ops })?;
        }
        let mut released = Vec::new();
        for (id, file) in remove {
            match std::fs::remove_file(&file) {
                Ok(()) => released.push(id),
                Err(e) => failed.push(json!({"id": id, "reason": e.to_string()})),
            }
        }
        Ok(json!({ "released": released, "failed": failed, "removed": released.len() }))
    }

    /// `destination.discover`: album manifests directly below a destination root.
    pub fn destination_discover(&self, p: &Value) -> Result<Value> {
        let kind = parse_kind(p.get("kind").and_then(Value::as_str).unwrap_or("localFolder"))?;
        kind.supported().map_err(|e| EngineError::Other(e.to_string()))?;
        let root = p.get("root").and_then(Value::as_str).or_else(|| p.get("locator").and_then(Value::as_str)).unwrap_or_default();
        if root.trim().is_empty() {
            return Err(EngineError::Other("Choose a destination folder".into()));
        }
        let io = io_or_error(self)?;
        let storage = io.storage(kind, root, "").map_err(EngineError::Other)?;
        let mut found = Vec::new();
        let mut names = storage.list("").map_err(|e| EngineError::Other(e.to_string()))?;
        // an album folder may be the root itself
        names.insert(0, String::new());
        for name in names {
            let path = if name.is_empty() { "album.json".to_string() } else { format!("{name}/album.json") };
            let Ok(bytes) = destination::read_metadata(storage.as_ref(), &path) else { continue };
            let Ok(manifest) = serde_json::from_slice::<Manifest>(&bytes) else { continue };
            if manifest.validate().is_err() {
                continue;
            }
            found.push(json!({
                "path": if name.is_empty() { "" } else { name.as_str() },
                "albumId": manifest.album_id,
                "name": manifest.name,
                "photos": manifest.photos.len(),
                "revision": manifest.revision,
            }));
            if found.len() >= 10_000 {
                break;
            }
        }
        Ok(Value::Array(found))
    }

    /// `destination.addExisting`: restore an album from its destination manifest and edit
    /// documents without copying originals into app storage. Photos read from the destination.
    pub fn destination_add_existing(&mut self, p: &Value) -> Result<Value> {
        let io = io_or_error(self)?;
        let config = config_param(p)?;
        config.validate().map_err(EngineError::Other)?;
        let storage = io.storage(config.kind, &config.root, &config.path).map_err(EngineError::Other)?;
        let head = destination::read_head(storage.as_ref()).map_err(|e| EngineError::Other(e.to_string()))?;
        destination::verify_assets(storage.as_ref(), &head.manifest).map_err(|e| EngineError::Other(e.to_string()))?;
        let album_uuid = head.manifest.album_id.clone();

        // Upsert by portable album identity, never by name or path.
        let existing_album =
            self.destinations.records.iter().find(|r| r.album_id == album_uuid).map(|r| r.album).filter(|id| self.catalog.album(*id).is_some());
        let album_id = existing_album.unwrap_or_else(|| self.catalog.alloc_album_id());
        let mut ops: Vec<Op> = Vec::new();
        if existing_album.is_none() {
            ops.push(Op::AddAlbum { album: lightcraft_catalog::Album::new(album_id, head.manifest.name.clone()) });
        }
        let existing_binding = self.destinations.by_album_uuid(&album_uuid).map(|r| r.photos.clone()).unwrap_or_default();
        let existing_photos: Vec<PhotoId> = self.catalog.album_photos(album_id);
        let mut photos = Vec::new();
        for portable in &head.manifest.photos {
            // Upsert by the portable photo identity: re-adding an album must not duplicate photos.
            if let Some(bound) = existing_binding.iter().find(|b| b.photo_id == portable.id)
                && let Some(old) = self.catalog.photo(bound.catalog_id)
                && existing_photos.contains(&old.id)
            {
                photos.push(old.id);
                continue;
            }
            let doc_bytes = destination::read_metadata(storage.as_ref(), &portable.edit_path).map_err(|e| EngineError::Other(e.to_string()))?;
            let doc: EditDocument = serde_json::from_slice(&doc_bytes).map_err(|e| EngineError::Other(format!("edit document: {e}")))?;
            doc.validate(&portable.id).map_err(|e| EngineError::Other(e.to_string()))?;
            let source = io.uri_for(config.kind, &config.root, &config.path, &portable.original_path).map_err(EngineError::Other)?;
            let id = self.catalog.alloc_photo_id();
            let mut photo = doc.photo;
            photo.id = id;
            photo.source = Source::File { path: source };
            photo.fallback = None;
            photo.file_name = portable.filename.clone();
            photo.file_size = portable.byte_size;
            photo.local = false;
            photos.push(id);
            ops.push(Op::AddPhoto { photo: Box::new(photo) });
        }
        ops.push(Op::SetAlbumPhotos { id: album_id, photos: photos.clone() });
        if !ops.is_empty() {
            self.commit("Add Album from Destination", Op::Batch { ops })?;
        }
        let fingerprint = album_fingerprint(&self.catalog, album_id);
        let mut record = DestinationRecord {
            config,
            album_id: album_uuid.clone(),
            photos: head
                .manifest
                .photos
                .iter()
                .zip(&photos)
                .map(|(p, catalog_id)| BoundPhoto {
                    catalog_id: *catalog_id,
                    photo_id: p.id.clone(),
                    original_path: p.original_path.clone(),
                    edit_path: p.edit_path.clone(),
                    sha256: p.sha256.clone(),
                    edit_sha256: p.edit_sha256.clone(),
                    byte_size: p.byte_size,
                    edit_revision: 1,
                    fingerprint: self.catalog.photo(*catalog_id).map(|p| photo_fingerprint(p)).unwrap_or(fingerprint),
                })
                .collect(),
            fingerprint,
            verified_fingerprint: Some(fingerprint),
            last_sync: Some((self.clock)()),
            ..Default::default()
        };
        record.ledger.started = true;
        record.ledger.revision = head.manifest.revision;
        record.ledger.verified_revision = Some(head.manifest.revision);
        record.ledger.committed_token = Some(head.token);
        record.ledger.total_bytes = head.manifest.photos.iter().map(|p| p.byte_size).sum();
        record.ledger.completed_bytes = record.ledger.total_bytes;
        record.ledger.verified_files = head.manifest.photos.len();
        record.ledger.available = Some(true);
        self.destinations.upsert(album_id, record);
        self.rebuild_destination_photos();
        self.save_destinations()?;
        Ok(json!({ "album": album_id.0, "albumId": album_uuid, "photos": photos.len(), "revision": head.manifest.revision }))
    }
}

fn destination_available(io: &Arc<dyn DestinationIo>, config: &DestinationConfig) -> bool {
    io.storage(config.kind, &config.root, &config.path).is_ok_and(|s| s.list("").is_ok())
}

/// Sizes of the objects a job can already find on the destination: one listing per folder, so a
/// resumed sync does not spend a request per photo to discover that they are all there.
fn destination_presence(storage: &mut dyn DestinationStorage) -> BTreeMap<String, u64> {
    let mut present = BTreeMap::new();
    for dir in ["originals", "edits", "thumbnails"] {
        let Ok(entries) = storage.list_sized(dir) else { continue };
        for (name, size) in entries {
            present.insert(format!("{dir}/{name}"), size);
        }
    }
    present
}

/// Is this committed binding still exactly what the album would upload now, with both objects on
/// the destination? Then the earlier run's verification still stands and the photo can be skipped.
fn binding_is_current(bound: &BoundPhoto, fingerprint: u64, present: &BTreeMap<String, u64>) -> bool {
    bound.edit_revision > 0
        && bound.fingerprint == fingerprint
        && !bound.sha256.is_empty()
        && bound.byte_size > 0
        && !bound.original_path.is_empty()
        && !bound.edit_path.is_empty()
        && present.get(&bound.original_path).is_some_and(|size| *size == bound.byte_size)
        && present.contains_key(&bound.edit_path)
}

fn portable_of(photo: &Photo, bound: &BoundPhoto) -> PortablePhoto {
    PortablePhoto {
        id: bound.photo_id.clone(),
        filename: photo.file_name.clone(),
        original_path: bound.original_path.clone(),
        byte_size: bound.byte_size,
        sha256: bound.sha256.clone(),
        edit_path: bound.edit_path.clone(),
        edit_sha256: bound.edit_sha256.clone(),
    }
}

/// Write one destination object. A path this job's listing does not know is uploaded straight: no
/// existence probe and no readback, because the publish step re-checks the whole set. A path that
/// is already there is kept when its size matches and replaced otherwise.
fn write_object(storage: &mut dyn DestinationStorage, present: &BTreeMap<String, u64>, path: &str, bytes: &[u8]) -> std::result::Result<(), String> {
    if present.contains_key(path) {
        return destination::write_verified(storage, path, bytes).map_err(|e| e.to_string());
    }
    match destination::write_absent(storage, path, bytes) {
        Ok(()) => Ok(()),
        // The listing was stale or another worker got there first: fall back to the careful path.
        Err(destination::Error::Conflict(_)) => destination::write_verified(storage, path, bytes).map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    }
}

/// Read one photo, upload and verify its original and edit document. `old` is the album's committed
/// binding; when it is still current the photo is skipped entirely (`present` is the destination
/// listing that re-checks those objects). `None` means no readable original, which the caller
/// turns into a red cloud rather than a failed album. `stage` reports the coarse progress stages.
fn sync_photo(
    io: &Arc<dyn DestinationIo>,
    photo: &Photo,
    old: Option<&BoundPhoto>,
    record: &DestinationRecord,
    copies: &BTreeMap<PhotoId, String>,
    storage: &mut dyn DestinationStorage,
    present: &BTreeMap<String, u64>,
    stage: &dyn Fn(u8),
) -> std::result::Result<Option<(BoundPhoto, PortablePhoto, Option<(String, String)>)>, String> {
    let fingerprint = photo_fingerprint(photo);
    let mut bound = match old {
        Some(b) => b.clone(),
        None => BoundPhoto {
            catalog_id: photo.id,
            photo_id: stable_photo_id(&record.album_id, photo.id),
            original_path: String::new(),
            edit_path: String::new(),
            sha256: String::new(),
            edit_sha256: String::new(),
            byte_size: 0,
            edit_revision: 0,
            fingerprint: 0,
        },
    };
    // Already uploaded and verified by an earlier run, and nothing about the photo changed since.
    if binding_is_current(&bound, fingerprint, present) {
        let portable = portable_of(photo, &bound);
        // `binding_is_current` also required the edit document in the destination listing: the
        // publish step does not have to download it again.
        let edit = Some((bound.edit_path.clone(), bound.edit_sha256.clone()));
        return Ok(Some((bound, portable, edit)));
    }
    stage(4);
    let bytes = match read_photo_bytes(io, photo, record, copies) {
        Ok(bytes) => bytes,
        // No local file and no verified copy in any album: nothing to upload, and retrying
        // cannot help until the file is restored. Skip this photo so the rest still syncs.
        Err(e) if !retryable_error(&e) => return Ok(None),
        Err(e) => return Err(e),
    };
    stage(5);
    let hash = destination::sha256(&bytes);
    let size = bytes.len() as u64;
    if bound.sha256 != hash || bound.byte_size != size || bound.original_path.is_empty() {
        let ext: String = photo.file_name.rsplit('.').next().unwrap_or("bin").chars().filter(char::is_ascii_alphanumeric).take(12).collect();
        bound.original_path = format!("originals/{}-{}.{}", bound.photo_id, &hash[..16.min(hash.len())], ext);
        bound.sha256 = hash;
        bound.byte_size = size;
    }
    write_object(storage, present, &bound.original_path, &bytes)?;
    // The small unedited image for the grid (the app renders the current edits on top of it). It
    // is content-addressed by the original, so an edit never rewrites or re-uploads it; without
    // it the reader falls back to the original.
    if let Some(thumb_path) = destination::thumb_path_for(&bound.original_path)
        && let Some(thumb) = crate::files::destination_thumb(&bytes, 512)
        && let Err(e) = write_object(storage, present, &thumb_path, &thumb)
    {
        // A thumbnail is a cache: never fail an otherwise verified photo.
        log::warn!("destination: thumbnail {thumb_path}: {e}");
    }
    stage(6);
    let edit = EditDocument {
        schema_version: 1,
        photo_id: bound.photo_id.clone(),
        revision: 1,
        base_revision: 0,
        photo: destination::portable_snapshot(photo),
    };
    let mut edit_changed = false;
    if bound.edit_revision == 0 {
        bound.edit_revision = 1;
        bound.fingerprint = fingerprint;
        edit_changed = true;
    } else if bound.fingerprint != fingerprint || bound.edit_sha256.is_empty() {
        bound.edit_revision = bound.edit_revision.saturating_add(1).max(2);
        bound.fingerprint = fingerprint;
        edit_changed = true;
    }
    if edit_changed || bound.edit_path.is_empty() {
        bound.edit_path = format!("edits/{}-r{}.json", bound.photo_id, bound.edit_revision);
    }
    let doc = EditDocument { revision: bound.edit_revision, base_revision: bound.edit_revision.saturating_sub(1), ..edit };
    let edit_bytes = serde_json::to_vec_pretty(&doc).map_err(|e| format!("edit document: {e}"))?;
    write_object(storage, present, &bound.edit_path, &edit_bytes)?;
    bound.edit_sha256 = destination::sha256(&edit_bytes);
    let portable = portable_of(photo, &bound);
    // The document was written (and accepted) by this run from these exact bytes.
    Ok(Some((bound.clone(), portable, Some((bound.edit_path, bound.edit_sha256)))))
}

/// Read the photo's original from its source, else from its verified destination fallback.
fn read_photo_bytes(
    io: &Arc<dyn DestinationIo>,
    photo: &Photo,
    record: &DestinationRecord,
    copies: &BTreeMap<PhotoId, String>,
) -> std::result::Result<Vec<u8>, String> {
    if let Source::File { path } = &photo.source
        && let Ok(bytes) = io.read_source(path)
    {
        return Ok(bytes);
    }
    // The album's own verified copy wins over `Photo.fallback`: a single slot that another album
    // the photo is in may have overwritten, possibly with a folder that is gone.
    if let Some(bound) = record.photos.iter().find(|b| b.catalog_id == photo.id)
        && let Ok(uri) = io.uri_for(record.config.kind, &record.config.root, &record.config.path, &bound.original_path)
        && let Ok(bytes) = io.read_source(&uri)
    {
        return Ok(bytes);
    }
    // Any other album's verified copy (the same original, content-addressed).
    if let Some(uri) = copies.get(&photo.id)
        && let Ok(bytes) = io.read_source(uri)
    {
        return Ok(bytes);
    }
    if let Some(Source::File { path }) = &photo.fallback
        && let Ok(bytes) = io.read_source(path)
    {
        return Ok(bytes);
    }
    Err(format!("Can't read the original of {}", photo.file_name))
}

/// Exposed for `destinations.json` loading in [`crate::library`].
pub(crate) type StoredDestinations = Destinations;

/// A read-only view used by tests and hosts to list configured albums.
pub fn destination_records(session: &Session) -> BTreeMap<AlbumId, DestinationRecord> {
    session.destinations.records.iter().map(|r| (r.album, r.clone())).collect()
}

#[cfg(test)]
mod tests;
