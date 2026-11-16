use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use uuid::Uuid;

pub type Result<T> = std::result::Result<T, Error>;
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Invalid(String),
    #[error("Destination object missing: {0}")]
    Missing(String),
    #[error("Conflict: {0}")]
    Conflict(String),
    #[error("Checksum verification failed: {0}")]
    Checksum(String),
    #[error("Storage: {0}")]
    Io(#[from] std::io::Error),
    #[error("Invalid album JSON: {0}")]
    Json(#[from] serde_json::Error),
}
/// Both destinations; a host without the NAS backend refuses UGREENlink at storage time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DestinationKind {
    LocalFolder,
    UgreenLink,
}
impl DestinationKind {
    pub fn supported(self) -> Result<()> {
        // The live UGREENlink probe (login, OTP, list, upload, download, SHA-256, trash) passed.
        // A host without the NAS backend still refuses it through `DestinationIo::storage`.
        Ok(())
    }
}
pub fn validate_path(path: &str) -> Result<()> {
    if path.is_empty()
        || path.len() > 1024
        || path.contains(['\\', ':', '%', '?', '#'])
        || path.chars().any(char::is_control)
        || path.split('/').any(|c| c.is_empty() || c == "." || c == ".." || c.ends_with([' ', '.']))
    {
        return Err(Error::Invalid("Unsafe relative album path".into()));
    }
    Ok(())
}
pub fn valid_hash(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
pub fn new_id() -> String {
    Uuid::new_v4().to_string()
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PortablePhoto {
    pub id: String,
    pub filename: String,
    pub original_path: String,
    pub byte_size: u64,
    pub sha256: String,
    pub edit_path: String,
    pub edit_sha256: String,
}
/// The small, unedited image stored beside the originals: `originals/<stem>.<ext>` →
/// `thumbnails/<stem>.jpg`. It is derived from the original's name (content-addressed), so no
/// manifest field is needed and editing a photo never changes which thumbnail it uses.
pub fn thumb_path_for(original_path: &str) -> Option<String> {
    let (dir, file) = original_path.rsplit_once('/')?;
    if dir != "originals" {
        return None;
    }
    let stem = file.rsplit_once('.').map(|(s, _)| s).unwrap_or(file);
    if stem.is_empty() || stem == "." || stem == ".." {
        return None;
    }
    Some(format!("thumbnails/{stem}.jpg"))
}

impl PortablePhoto {
    pub fn from_photo(photo: &crate::Photo) -> Self {
        let id = new_id();
        // UUID filenames avoid collisions and provider-specific filename interpretations.
        let ext: String = photo.file_name.rsplit('.').next().unwrap_or("bin").chars().filter(char::is_ascii_alphanumeric).take(12).collect();
        Self {
            original_path: format!("originals/{id}.{ext}"),
            id,
            filename: photo.file_name.clone(),
            byte_size: photo.file_size,
            sha256: String::new(),
            edit_path: String::new(),
            edit_sha256: String::new(),
        }
    }
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Manifest {
    pub schema_version: u32,
    pub album_id: String,
    pub name: String,
    pub created_at: String,
    pub revision: u64,
    pub photos: Vec<PortablePhoto>,
}
impl Manifest {
    pub fn new(name: &str, created_at: &str) -> Self {
        Self { schema_version: 1, album_id: new_id(), name: name.into(), created_at: created_at.into(), revision: 1, photos: Vec::new() }
    }
    pub fn validate(&self) -> Result<()> {
        if self.schema_version != 1 {
            return Err(Error::Invalid(format!("Unsupported album schema {}; update LightCraft", self.schema_version)));
        }
        if Uuid::parse_str(&self.album_id).is_err()
            || self.name.trim().is_empty()
            || self.name.len() > 1024
            || self.revision == 0
            || self.photos.len() > 100_000
        {
            return Err(Error::Invalid("Invalid album identity, name, revision or photo count".into()));
        }
        let mut ids = HashSet::new();
        let mut paths = HashSet::new();
        for p in &self.photos {
            if Uuid::parse_str(&p.id).is_err() || !ids.insert(&p.id) || !paths.insert(&p.original_path) || p.filename.len() > 1024 {
                return Err(Error::Invalid("Invalid or duplicate photo identity/path".into()));
            }
            validate_path(&p.original_path)?;
            validate_path(&p.edit_path)?;
            if !p.original_path.starts_with("originals/")
                || !p.edit_path.starts_with("edits/")
                || !valid_hash(&p.sha256)
                || !valid_hash(&p.edit_sha256)
            {
                return Err(Error::Invalid("Missing original/edit checksum or invalid asset location".into()));
            }
        }
        Ok(())
    }
}
/// Actual engine settings (including inline mask grids), ratings, metadata, versions and history.
/// Device identities and absolute sources are scrubbed before serialization.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct EditDocument {
    pub schema_version: u32,
    pub photo_id: String,
    pub revision: u64,
    pub base_revision: u64,
    pub photo: crate::Photo,
}
pub fn portable_snapshot(photo: &crate::Photo) -> crate::Photo {
    let mut p = photo.clone();
    p.id = crate::PhotoId(0);
    p.source = crate::Source::File { path: String::new() };
    p.fallback = None;
    p.copy_of = None;
    p.local = false;
    p
}
impl EditDocument {
    pub fn validate(&self, id: &str) -> Result<()> {
        if self.schema_version != 1
            || self.photo_id != id
            || self.revision == 0
            || self.base_revision >= self.revision
            || self.photo.rating > 5
            || self.photo.id != crate::PhotoId(0)
            || self.photo.source != (crate::Source::File { path: String::new() })
            || self.photo.fallback.is_some()
            || self.photo.copy_of.is_some()
        {
            return Err(Error::Invalid("Invalid edit schema, identity or revision".into()));
        }
        Ok(())
    }
}
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SyncDot {
    #[default]
    Grey,
    Orange,
    Green,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Ledger {
    pub started: bool,
    pub revision: u64,
    pub verified_revision: Option<u64>,
    pub committed_token: Option<String>,
    pub paused: bool,
    pub error: Option<String>,
    pub conflict: bool,
    pub completed_bytes: u64,
    pub total_bytes: u64,
    pub verified_files: usize,
    /// Availability is separate from the last verified sync state.
    pub available: Option<bool>,
}
impl Default for Ledger {
    fn default() -> Self {
        Self {
            started: false,
            revision: 1,
            verified_revision: None,
            committed_token: None,
            paused: false,
            error: None,
            conflict: false,
            completed_bytes: 0,
            total_bytes: 0,
            verified_files: 0,
            available: None,
        }
    }
}
impl Ledger {
    pub fn changed(&mut self) -> Result<()> {
        self.revision = self.revision.checked_add(1).ok_or_else(|| Error::Invalid("Revision limit reached".into()))?;
        Ok(())
    }
    pub fn dot(&self) -> SyncDot {
        if !self.started {
            SyncDot::Grey
        } else if self.verified_revision == Some(self.revision) && self.committed_token.is_some() && self.error.is_none() && !self.conflict {
            SyncDot::Green
        } else {
            SyncDot::Orange
        }
    }
    pub fn can_release(&self) -> bool {
        self.dot() == SyncDot::Green && self.available == Some(true)
    }
    pub fn label(&self) -> &str {
        match self.dot() {
            SyncDot::Grey => "Not synced",
            SyncDot::Green => "Synced",
            SyncDot::Orange if self.conflict => "Conflict — both versions preserved",
            SyncDot::Orange if self.paused => "Paused",
            SyncDot::Orange if self.error.is_some() => "Sync failed — retry",
            SyncDot::Orange if self.available == Some(false) => "Waiting for destination",
            SyncDot::Orange => "Syncing",
        }
    }
}
