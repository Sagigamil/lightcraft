//! Android SAF backend for destination-backed albums.
//!
//! The Java [`super::platform::Bridge`] resolves one relative path component at a time below the
//! persisted destination tree with the ContentResolver. Writes are streamed from a temp file into
//! a new document; reads are streamed into a temp file and removed when the reader is dropped.
//! Nothing here trusts a successful write: the engine reads every object back and compares SHA-256.
#![forbid(unsafe_code)]

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use lightcraft_catalog::destination::{DestinationKind, DestinationStorage, Error};
use lightcraft_engine::destinations::DestinationIo;
use serde_json::{Value, json};

use super::platform::Bridge;

pub struct SafDestinationIo {
    bridge: Arc<Bridge>,
    staging: PathBuf,
    sequence: Arc<AtomicU64>,
}

impl SafDestinationIo {
    pub fn new(bridge: Arc<Bridge>, staging: PathBuf) -> Self {
        Self { bridge, staging, sequence: Arc::default() }
    }
}

impl DestinationIo for SafDestinationIo {
    fn storage(&self, kind: DestinationKind, root: &str, path: &str) -> Result<Box<dyn DestinationStorage>, String> {
        if kind != DestinationKind::LocalFolder {
            return Err("Use the UGREENlink backend for a NAS destination".into());
        }
        Ok(Box::new(SafStorage {
            bridge: self.bridge.clone(),
            staging: self.staging.clone(),
            sequence: self.sequence.clone(),
            root: root.to_string(),
            path: path.to_string(),
        }))
    }

    fn read_source(&self, path: &str) -> Result<Vec<u8>, String> {
        if path.starts_with("content://") { self.bridge.read(path) } else { std::fs::read(path).map_err(|e| format!("{path}: {e}")) }
    }

    fn uri_for(&self, kind: DestinationKind, root: &str, path: &str, relative: &str) -> Result<String, String> {
        if kind != DestinationKind::LocalFolder {
            return Err("Use the UGREENlink backend for a NAS destination".into());
        }
        let full = join(path, relative);
        let reply = self.bridge.call(json!({"op":"destUri", "tree":root, "path":full}))?;
        reply.get("uri").and_then(Value::as_str).map(str::to_string).ok_or_else(|| "Android returned no destination URI".into())
    }
}

struct SafStorage {
    bridge: Arc<Bridge>,
    staging: PathBuf,
    sequence: Arc<AtomicU64>,
    root: String,
    path: String,
}

impl SafStorage {
    fn full(&self, path: &str) -> String {
        join(&self.path, path)
    }

    fn exists(&self, path: &str) -> Result<bool, Error> {
        let reply = self.bridge.call(json!({"op":"destExists", "tree":self.root, "path":self.full(path)})).map_err(io)?;
        Ok(reply.get("exists").and_then(Value::as_bool).unwrap_or(false))
    }
}

impl DestinationStorage for SafStorage {
    fn list(&self, path: &str) -> Result<Vec<String>, Error> {
        if !self.exists(path)? {
            return Ok(Vec::new());
        }
        let reply = self.bridge.call(json!({"op":"destList", "tree":self.root, "path":self.full(path)})).map_err(io)?;
        let mut names: Vec<String> = reply
            .get("names")
            .and_then(Value::as_array)
            .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
            .unwrap_or_default();
        names.sort();
        Ok(names)
    }

    fn read(&self, path: &str) -> Result<Box<dyn Read + Send>, Error> {
        if !self.exists(path)? {
            return Err(Error::Missing(path.into()));
        }
        let reply = self.bridge.call(json!({"op":"destRead", "tree":self.root, "path":self.full(path)})).map_err(io)?;
        let temp = reply.get("path").and_then(Value::as_str).map(PathBuf::from).ok_or_else(|| io("Android returned no destination file"))?;
        let file = std::fs::File::open(&temp)?;
        Ok(Box::new(TempReader { file, path: temp }))
    }

    fn write_new(&mut self, path: &str, source: &mut dyn Read) -> Result<(), Error> {
        std::fs::create_dir_all(&self.staging)?;
        let temp = self.staging.join(format!("dest-{}-{}", std::process::id(), self.sequence.fetch_add(1, Ordering::Relaxed)));
        {
            let mut file = std::fs::File::create(&temp)?;
            std::io::copy(source, &mut file)?;
            file.flush()?;
            file.sync_all()?;
        }
        let result = self.bridge.call(json!({
            "op":"destWrite",
            "tree":self.root,
            "path":self.full(path),
            "source":temp.to_string_lossy(),
        }));
        let _ = std::fs::remove_file(&temp);
        match result {
            Ok(_) => Ok(()),
            Err(e) if e.contains("already exists") => Err(Error::Conflict(path.into())),
            Err(e) => Err(io(e)),
        }
    }

    fn remove(&mut self, path: &str) -> Result<(), Error> {
        if !self.exists(path)? {
            return Err(Error::Missing(path.into()));
        }
        self.bridge.call(json!({"op":"destDelete", "tree":self.root, "path":self.full(path)})).map_err(io)?;
        Ok(())
    }
}

struct TempReader {
    file: std::fs::File,
    path: PathBuf,
}

impl Read for TempReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.file.read(buf)
    }
}

impl Drop for TempReader {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

fn io(message: impl Into<String>) -> Error {
    Error::Io(std::io::Error::other(message.into()))
}

fn join(path: &str, relative: &str) -> String {
    if path.is_empty() {
        relative.to_string()
    } else if relative.is_empty() {
        path.to_string()
    } else {
        format!("{path}/{relative}")
    }
}
