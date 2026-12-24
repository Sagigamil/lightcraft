//! UGREENlink as an Android destination: session handling, the NAS storage backend and the
//! `ugreen://` source scheme used after the SD card is gone.
#![forbid(unsafe_code)]

use std::io::{Cursor, Read};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use lightcraft_catalog::destination::{DestinationKind, DestinationStorage, Error as DestError};
use lightcraft_engine::destinations::DestinationIo;
use lightcraft_ugreen::{Client, Entry, Error, Login, Session};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::destinations::SafDestinationIo;
use super::platform::Bridge;

const SESSION_KEY: &str = "ugreen-session";

/// The last photo file read over UGREENlink, so the settings window can show that a photo really
/// came from the NAS rather than from the preview cache.
#[derive(Clone, Debug)]
pub struct LastRead {
    pub path: String,
    pub bytes: usize,
    pub seconds: f64,
}

static LAST_READ: Mutex<Option<LastRead>> = Mutex::new(None);
static READS: AtomicU64 = AtomicU64::new(0);
static READ_BYTES: AtomicU64 = AtomicU64::new(0);

pub fn last_read() -> Option<LastRead> {
    LAST_READ.lock().ok().and_then(|slot| slot.clone())
}

/// Photos read from the NAS since the app started: (count, bytes).
pub fn read_stats() -> (u64, u64) {
    (READS.load(Ordering::Relaxed), READ_BYTES.load(Ordering::Relaxed))
}

#[derive(Clone)]
pub struct Connection {
    /// Logical identity used in `ugreen://` URIs (an alias, or a sanitized direct host).
    pub alias: String,
    pub base: String,
    pub root_type: u32,
    pub client: Arc<Client>,
}

#[derive(Clone, Default)]
pub struct UgreenState {
    inner: Arc<Mutex<Option<Connection>>>,
    /// Shared base folder on the NAS; every album gets its own folder below it.
    folder: Arc<Mutex<String>>,
    /// Total photo uploads shared across all albums (0 = default 4).
    workers: Arc<Mutex<usize>>,
    /// How many albums may run at once (0 = default 2).
    albums_at_once: Arc<Mutex<usize>>,
}

pub struct Connected {
    pub alias: String,
    pub uid: u64,
    pub roots: Vec<Entry>,
}

pub enum Connect {
    Done(Connected),
    CodeRequired { token_id: String, urgent_email: Option<String> },
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SavedSession {
    alias: String,
    base: String,
    root_type: u32,
    #[serde(default)]
    folder: String,
    #[serde(default)]
    workers: usize,
    #[serde(default)]
    albums_at_once: usize,
    session: Session,
}

impl UgreenState {
    pub fn connection(&self) -> Option<Connection> {
        self.inner.lock().ok().and_then(|slot| slot.clone())
    }

    pub fn is_connected(&self) -> bool {
        self.connection().is_some()
    }

    pub fn alias(&self) -> Option<String> {
        self.connection().map(|c| c.alias)
    }

    pub fn root_type(&self) -> u32 {
        self.connection().map_or(3, |c| c.root_type)
    }

    /// The shared base folder (every album is a subfolder of it).
    pub fn folder(&self) -> String {
        self.folder.lock().map(|f| f.clone()).unwrap_or_default()
    }

    pub fn set_folder(&self, folder: &str) {
        if let Ok(mut slot) = self.folder.lock() {
            *slot = folder.trim().to_string();
        }
    }

    pub fn workers(&self) -> usize {
        self.workers.lock().map(|n| if *n == 0 { 4 } else { *n }).unwrap_or(4)
    }

    pub fn set_workers(&self, workers: usize) {
        if let Ok(mut slot) = self.workers.lock() {
            *slot = workers.clamp(1, 32);
        }
        lightcraft_engine::destinations::set_upload_workers(self.workers());
    }

    pub fn albums_at_once(&self) -> usize {
        self.albums_at_once.lock().map(|n| if *n == 0 { 2 } else { *n }).unwrap_or(2)
    }

    pub fn set_albums_at_once(&self, albums: usize) {
        if let Ok(mut slot) = self.albums_at_once.lock() {
            *slot = albums.clamp(1, 4);
        }
    }

    pub fn set_root_type(&self, kind: u32) {
        if let Ok(mut slot) = self.inner.lock()
            && let Some(connection) = slot.as_mut()
        {
            connection.root_type = kind;
        }
    }

    /// Resolve the alias/URL, log in and store the keepalive session. When OTP is required and
    /// `otp` is absent, returns the challenge; the caller asks for the code and calls `verify`.
    pub fn connect(&self, target: &str, username: &str, password: &str, otp: Option<&str>) -> Result<Connect, String> {
        let target = target.trim();
        if target.is_empty() || username.trim().is_empty() || password.is_empty() {
            return Err("Alias, username and password are required".into());
        }
        let is_url = target.starts_with("http://") || target.starts_with("https://") || target.contains('.') || target.contains(':');
        let (alias, base) = if is_url {
            (logical_alias(target), target.to_string())
        } else {
            let base = Client::resolve_alias(target).map_err(|e| e.to_string())?;
            (logical_alias(target), base)
        };
        let mut client = Client::new(&base).map_err(|e| e.to_string())?;
        let mut login = client.login(username, password, true).map_err(|e| e.to_string())?;
        if let Login::CodeRequired { token_id, urgent_email, .. } = &login {
            let Some(code) = otp.filter(|c| !c.trim().is_empty()) else {
                return Ok(Connect::CodeRequired { token_id: token_id.clone(), urgent_email: urgent_email.clone() });
            };
            // Do not add this device to the NAS's trusted-device list by default.
            login = client.verify_code(token_id, code.trim(), false).map_err(|e| e.to_string())?;
        }
        let session = match login {
            Login::Success(session) => session,
            Login::CodeRequired { token_id, urgent_email, .. } => {
                return Ok(Connect::CodeRequired { token_id, urgent_email });
            }
        };
        let client = Arc::new(client);
        let connection = Connection { alias, base, root_type: 3, client: client.clone() };
        let roots = roots_of(client.as_ref(), 3).or_else(|_| roots_of(client.as_ref(), 4)).unwrap_or_default();
        if let Ok(mut slot) = self.inner.lock() {
            *slot = Some(connection);
        }
        Ok(Connect::Done(Connected { alias: self.alias().unwrap_or_default(), uid: session.uid, roots }))
    }

    pub fn save(&self, bridge: &Bridge) -> Result<(), String> {
        let Some(connection) = self.connection() else { return Ok(()) };
        let Some(session) = connection.client.session().cloned() else { return Ok(()) };
        let saved = SavedSession {
            alias: connection.alias,
            base: connection.base,
            root_type: connection.root_type,
            folder: self.folder(),
            workers: self.workers(),
            albums_at_once: self.albums_at_once(),
            session,
        };
        let value = serde_json::to_string(&saved).map_err(|e| e.to_string())?;
        bridge.call(json!({"op":"secureSet", "key":SESSION_KEY, "value":value})).map(|_| ())
    }

    pub fn load(&self, bridge: &Bridge) -> Result<bool, String> {
        let reply = bridge.call(json!({"op":"secureGet", "key":SESSION_KEY}))?;
        let Some(value) = reply.get("value").and_then(Value::as_str) else { return Ok(false) };
        let saved: SavedSession = serde_json::from_str(value).map_err(|e| e.to_string())?;
        let mut client = Client::new(&saved.base).map_err(|e| e.to_string())?;
        client.restore(saved.session);
        if let Ok(mut slot) = self.inner.lock() {
            *slot = Some(Connection { alias: saved.alias, base: saved.base, root_type: saved.root_type, client: Arc::new(client) });
        }
        self.set_folder(&saved.folder);
        self.set_workers(if saved.workers == 0 { 4 } else { saved.workers });
        self.set_albums_at_once(if saved.albums_at_once == 0 { 2 } else { saved.albums_at_once });
        Ok(true)
    }

    pub fn disconnect(&self, bridge: &Bridge) -> Result<(), String> {
        if let Ok(mut slot) = self.inner.lock() {
            *slot = None;
        }
        self.set_folder("");
        bridge.call(json!({"op":"secureDelete", "key":SESSION_KEY})).map(|_| ())
    }

    /// Root entries, for choosing the shared folder.
    pub fn roots(&self) -> Result<Vec<Entry>, String> {
        let connection = self.connection().ok_or("Connect to UGREENlink first")?;
        roots_of(connection.client.as_ref(), connection.root_type).or_else(|_| roots_of(connection.client.as_ref(), 3)).map_err(|e| e.to_string())
    }

    /// Resolve `/LightCraft` (or a name) to the NAS absolute path (`/volume1/LightCraft`).
    pub fn resolve_folder(&self, folder: &str) -> Result<String, String> {
        let connection = self.connection().ok_or("Connect to UGREENlink first")?;
        let folder = folder.trim();
        if folder.is_empty() {
            return Err("Choose a destination folder".into());
        }
        // Only a real NAS mount path is already absolute; `/LightCraft` is only a root name.
        if folder.starts_with("/volume") || folder.starts_with("/home") {
            return Ok(folder.to_string());
        }
        let wanted = folder.rsplit('/').next().unwrap_or(folder);
        for kind in [connection.root_type, 3, 4] {
            if let Ok(roots) = roots_of(connection.client.as_ref(), kind)
                && let Some(entry) = roots.iter().find(|e| e.name.eq_ignore_ascii_case(wanted))
                && !entry.path.is_empty()
            {
                return Ok(entry.path.clone());
            }
        }
        Ok(folder.to_string())
    }

    /// Read a `ugreen://alias/absolute/path` source (the fallback after the SD card is gone).
    pub fn read_uri(&self, uri: &str) -> Result<Vec<u8>, String> {
        let (alias, path) = parse_uri(uri).ok_or("Malformed ugreen:// source")?;
        let connection = self.connection().ok_or("UGREENlink is not connected")?;
        if !alias.is_empty() && !same_destination(alias, &connection.alias) {
            return Err("The photo belongs to another UGREENlink destination".into());
        }
        let started = std::time::Instant::now();
        let bytes = connection.client.download(&path).map_err(|e| e.to_string())?;
        // Proof of a real NAS read (the settings window shows it), unlike a cached preview.
        READS.fetch_add(1, Ordering::Relaxed);
        READ_BYTES.fetch_add(bytes.len() as u64, Ordering::Relaxed);
        if let Ok(mut slot) = LAST_READ.lock() {
            *slot = Some(LastRead { path, bytes: bytes.len(), seconds: started.elapsed().as_secs_f64() });
        }
        Ok(bytes)
    }

    /// A disconnected NAS or a timeout says nothing about whether the original exists.
    pub fn exists_uri(&self, uri: &str) -> Option<bool> {
        let (alias, path) = parse_uri(uri)?;
        let connection = self.connection()?;
        if !alias.is_empty() && !same_destination(alias, &connection.alias) {
            return None;
        }
        connection.client.exists(&path).ok()
    }

    fn storage(&self, root: &str, path: &str) -> Result<Box<dyn DestinationStorage>, String> {
        let connection = self.connection().ok_or("Connect to UGREENlink first")?;
        if !root.is_empty() && !same_destination(root, &connection.alias) {
            return Err(format!(
                "This album is bound to `{root}`, but the app is connected as `{}`. Reconnect with the same UGREENlink ID, or press Sync to UGREEN once to rebind it.",
                connection.alias
            ));
        }
        Ok(Box::new(UgreenStorage { client: connection.client, base: path.trim_end_matches('/').to_string(), root_type: connection.root_type }))
    }

    fn uri_for(&self, root: &str, path: &str, relative: &str) -> Result<String, String> {
        let connection = self.connection().ok_or("Connect to UGREENlink first")?;
        if !root.is_empty() && !same_destination(root, &connection.alias) {
            return Err(format!("This album is bound to `{root}`, but the app is connected as `{}`.", connection.alias));
        }
        let full = join(path, relative);
        Ok(format!("ugreen://{}{}", connection.alias, if full.starts_with('/') { full } else { format!("/{full}") }))
    }
}

fn logical_alias(target: &str) -> String {
    let stripped = target.trim().trim_start_matches("https://").trim_start_matches("http://");
    let alias: String = stripped
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') { c } else { '-' })
        .collect::<String>()
        .to_ascii_lowercase();
    if alias.is_empty() { "ugreen".into() } else { alias }
}

/// UGREENlink IDs are case-insensitive; a record saved as `gamilNAS` must still match a later
/// connection entered as `gamilnas`.
fn same_destination(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn parse_uri(uri: &str) -> Option<(&str, String)> {
    let rest = uri.strip_prefix("ugreen://")?;
    match rest.split_once('/') {
        Some((alias, path)) => Some((alias, format!("/{path}"))),
        None => Some((rest, "/".into())),
    }
}

fn roots_of(client: &Client, root_type: u32) -> Result<Vec<Entry>, Error> {
    let mut roots = client.list_dir("", root_type)?;
    // The root may also be listed at `/`; merge without duplicates.
    if let Ok(more) = client.list_dir("/", root_type) {
        for entry in more {
            if !roots.iter().any(|e| e.path == entry.path) {
                roots.push(entry);
            }
        }
    }
    Ok(roots)
}

struct UgreenStorage {
    client: Arc<Client>,
    base: String,
    root_type: u32,
}

impl UgreenStorage {
    fn full(&self, path: &str) -> String {
        join(&self.base, path)
    }
    fn exists(&self, path: &str) -> Result<bool, DestError> {
        self.client.exists(&self.full(path)).map_err(|e| io_at("exists", e))
    }
}

impl DestinationStorage for UgreenStorage {
    fn prepare(&mut self) -> Result<(), DestError> {
        for dir in ["originals", "edits", "thumbnails"] {
            let full = self.full(dir);
            if !self.client.exists(&full).map_err(|e| io_at("prepare exists", e))? {
                self.client.mkdir(&full, true).map_err(|e| io_at("prepare mkdir", e))?;
            }
        }
        Ok(())
    }
    fn list(&self, path: &str) -> Result<Vec<String>, DestError> {
        if !self.exists(path)? {
            return Ok(Vec::new());
        }
        let entries = self.client.list_dir(&self.full(path), self.root_type).map_err(|e| io_at("list", e))?;
        Ok(entries.into_iter().map(|e| e.name).collect())
    }
    fn read(&self, path: &str) -> Result<Box<dyn Read + Send>, DestError> {
        if !self.exists(path)? {
            return Err(DestError::Missing(path.into()));
        }
        let bytes = self.client.download(&self.full(path)).map_err(|e| io_at("read", e))?;
        Ok(Box::new(Cursor::new(bytes)))
    }
    fn write_new(&mut self, path: &str, source: &mut dyn Read) -> Result<(), DestError> {
        let full = self.full(path);
        if self.client.exists(&full).map_err(|e| io_at("write exists", e))? {
            return Err(DestError::Conflict(format!("{path} exists")));
        }
        if let Some(parent) = full.rsplit_once('/').map(|(dir, _)| dir)
            && !parent.is_empty()
            && parent != "/"
            && !self.client.exists(parent).map_err(|e| io_at("write parent", e))?
        {
            self.client.mkdir(parent, true).map_err(|e| io_at("mkdir", e))?;
        }
        let mut bytes = Vec::new();
        source.read_to_end(&mut bytes)?;
        self.client.upload(&full, &bytes).map_err(|e| io_at("upload", e))
    }
    /// The job's listing already said this path is absent: skip the existence probes (each one
    /// lists the whole folder, twice for the two root types) and upload straight. `prepare` created
    /// the folders the album needs, and the publish step re-checks every object's size before
    /// committing.
    fn write_new_absent(&mut self, path: &str, source: &mut dyn Read) -> Result<(), DestError> {
        let mut bytes = Vec::new();
        source.read_to_end(&mut bytes)?;
        self.client.upload(&self.full(path), &bytes).map_err(|e| io_at("upload", e))
    }
    fn remove(&mut self, path: &str) -> Result<(), DestError> {
        if !self.exists(path)? {
            return Err(DestError::Missing(path.into()));
        }
        self.client.trash(&self.full(path)).map_err(|e| io_at("remove", e))
    }
    /// One parent listing gives the size, so an object already on the NAS is not downloaded again
    /// just to re-hash it on a resumed sync.
    fn size_of(&self, path: &str) -> Result<Option<u64>, DestError> {
        Ok(self.client.stat(&self.full(path)).map_err(|e| io_at("stat", e))?.map(|entry| entry.size))
    }
    fn list_sized(&self, path: &str) -> Result<Vec<(String, u64)>, DestError> {
        let full = self.full(path);
        // The album lives under one root type; try the configured one first, then the other (the
        // same fallback `exists` makes, without paying for both on every call).
        let other = if self.root_type == 3 { 4 } else { 3 };
        for kind in [self.root_type, other] {
            if let Ok(entries) = self.client.list_dir(&full, kind)
                && !entries.is_empty()
            {
                return Ok(entries.into_iter().filter(|e| !e.is_dir).map(|e| (e.name, e.size)).collect());
            }
        }
        Ok(Vec::new())
    }
}

fn join(base: &str, relative: &str) -> String {
    if relative.is_empty() {
        base.to_string()
    } else if base.is_empty() || base == "/" {
        format!("/{relative}")
    } else {
        format!("{}/{}", base.trim_end_matches('/'), relative)
    }
}

fn io_at(what: &str, error: Error) -> DestError {
    DestError::Io(std::io::Error::other(format!("{what}: {error}")))
}

/// Android's destination host: local SAF folders and UGREENlink.
pub struct AndroidDestinationIo {
    pub saf: Arc<SafDestinationIo>,
    pub ugreen: UgreenState,
}

impl DestinationIo for AndroidDestinationIo {
    fn storage(&self, kind: DestinationKind, root: &str, path: &str) -> Result<Box<dyn DestinationStorage>, String> {
        match kind {
            DestinationKind::LocalFolder => self.saf.storage(kind, root, path),
            DestinationKind::UgreenLink => self.ugreen.storage(root, path),
        }
    }

    fn read_source(&self, path: &str) -> Result<Vec<u8>, String> {
        if path.starts_with("ugreen://") { self.ugreen.read_uri(path) } else { self.saf.read_source(path) }
    }

    fn uri_for(&self, kind: DestinationKind, root: &str, path: &str, relative: &str) -> Result<String, String> {
        match kind {
            DestinationKind::LocalFolder => self.saf.uri_for(kind, root, path, relative),
            DestinationKind::UgreenLink => self.ugreen.uri_for(root, path, relative),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uris_round_trip_and_reject_foreign_aliases() {
        assert_eq!(
            parse_uri("ugreen://gamilnas/volume1/LightCraft/originals/a.jpg"),
            Some(("gamilnas", "/volume1/LightCraft/originals/a.jpg".into()))
        );
        assert_eq!(parse_uri("ugreen://gamilnas"), Some(("gamilnas", "/".into())));
        assert_eq!(parse_uri("content://x"), None);
    }

    #[test]
    fn friendly_and_direct_targets_get_a_safe_alias() {
        assert_eq!(logical_alias("gamilnas"), "gamilnas");
        assert_eq!(logical_alias("https://gamilnas.aar4.ug.link"), "gamilnas.aar4.ug.link");
        assert_eq!(logical_alias("https://192.168.1.2:9443"), "192.168.1.2-9443");
    }

    #[test]
    fn joins_absolute_and_relative_paths() {
        assert_eq!(join("/volume1/LightCraft", "originals/a.jpg"), "/volume1/LightCraft/originals/a.jpg");
        assert_eq!(join("/", "album.json"), "/album.json");
        assert_eq!(join("/volume1/LightCraft", ""), "/volume1/LightCraft");
    }
}
