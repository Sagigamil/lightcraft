use super::{EditDocument, Error, Manifest, Result, valid_hash, validate_path};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    io::{Cursor, Read},
};

pub const MAX_METADATA_BYTES: u64 = 64 * 1024 * 1024;
/// Backends must never overwrite existing objects. A failed write may leave an orphan;
/// only complete checksum-addressed commits are visible. No deletion is required.
pub trait DestinationStorage: Send + Sync {
    /// Immediate child names, not locators. Missing directories return an empty list.
    fn list(&self, path: &str) -> Result<Vec<String>>;
    fn read(&self, path: &str) -> Result<Box<dyn Read + Send>>;
    fn write_new(&mut self, path: &str, source: &mut dyn Read) -> Result<()>;
    /// [`write_new`] for a path the caller's destination listing says is not there. The default
    /// probes like `write_new`; a network backend can skip its existence request, which costs a
    /// listing of the whole folder for every object.
    fn write_new_absent(&mut self, path: &str, source: &mut dyn Read) -> Result<()> {
        self.write_new(path, source)
    }
    /// Create any fixed directories this backend needs before parallel writers start. Doing this
    /// once avoids two workers racing to create the same folder (UGOS answers 1327).
    fn prepare(&mut self) -> Result<()> {
        Ok(())
    }
    /// Remove an object this library wrote and found corrupt/partial, so a retry can replace it.
    /// Backends that cannot delete refuse, and the sync reports the blocked object instead.
    fn remove(&mut self, _path: &str) -> Result<()> {
        Err(Error::Invalid("This destination cannot replace an interrupted object".into()))
    }
    /// Size of an object that already exists, when the backend can report it without reading the
    /// bytes. `None` (the default) means unknown, so the caller reads the object back to verify it.
    fn size_of(&self, _path: &str) -> Result<Option<u64>> {
        Ok(None)
    }
    /// Immediate children with their sizes where the backend knows them (`0` = unknown). One call
    /// per folder lets a resumed sync skip the objects it already verified.
    fn list_sized(&self, path: &str) -> Result<Vec<(String, u64)>> {
        Ok(self.list(path)?.into_iter().map(|name| (name, 0)).collect())
    }
}
fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}
pub fn sha256(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}
pub fn hash_stream(reader: &mut dyn Read) -> Result<(u64, String)> {
    let mut hash = Sha256::new();
    let mut total = 0u64;
    let mut buffer = [0u8; 65536];
    loop {
        let n = reader.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        let bytes = buffer.get(..n).ok_or_else(|| Error::Invalid("Invalid stream read length".into()))?;
        total = total.checked_add(n as u64).ok_or_else(|| Error::Invalid("Object size overflow".into()))?;
        hash.update(bytes);
    }
    Ok((total, hex(&hash.finalize())))
}
pub fn read_metadata(storage: &dyn DestinationStorage, path: &str) -> Result<Vec<u8>> {
    validate_path(path)?;
    let mut data = Vec::new();
    storage.read(path)?.take(MAX_METADATA_BYTES + 1).read_to_end(&mut data)?;
    if data.len() as u64 > MAX_METADATA_BYTES {
        return Err(Error::Invalid("Album metadata exceeds 64 MiB".into()));
    }
    Ok(data)
}
struct HashReader<'a> {
    inner: &'a mut dyn Read,
    hash: Sha256,
    size: u64,
}
impl Read for HashReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        let bytes = buf.get(..n).ok_or_else(|| std::io::Error::other("Invalid stream read length"))?;
        self.hash.update(bytes);
        self.size = self.size.checked_add(n as u64).ok_or_else(|| std::io::Error::other("Object size overflow"))?;
        Ok(n)
    }
}
pub fn copy_verified(storage: &mut dyn DestinationStorage, path: &str, source: &mut dyn Read) -> Result<(u64, String)> {
    validate_path(path)?;
    let mut reader = HashReader { inner: source, hash: Sha256::new(), size: 0 };
    storage.write_new(path, &mut reader)?;
    let expected = (reader.size, hex(&reader.hash.finalize()));
    if hash_stream(storage.read(path)?.as_mut())? != expected {
        return Err(Error::Checksum(path.into()));
    }
    Ok(expected)
}
pub fn write_verified(storage: &mut dyn DestinationStorage, path: &str, bytes: &[u8]) -> Result<()> {
    // Content-addressed data can be reused on retries. Reading every object back over the link
    // cost more than the upload itself, so when the backend reports the size of an object that is
    // already there, treat it as the copy this path names (the path carries the content hash, and
    // a truncated write has a different size). The job re-checks the whole object set when it
    // finishes, and any backend without a cheap size still gets the full readback below.
    if storage.size_of(path)? == Some(bytes.len() as u64) {
        return Ok(());
    }
    match storage.read(path) {
        Ok(mut old) => {
            if hash_stream(old.as_mut())? == (bytes.len() as u64, sha256(bytes)) {
                return Ok(());
            }
            // The path is immutable (content-addressed or revisioned): a different object there is
            // an interrupted write, never a valid one to preserve.
            storage.remove(path)?;
        }
        Err(Error::Missing(_)) => (),
        Err(e) => return Err(e),
    }
    copy_verified(storage, path, &mut Cursor::new(bytes))?;
    Ok(())
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Commit {
    parent: Option<String>,
    manifest: Manifest,
}
#[derive(Clone, Debug)]
pub struct Head {
    pub manifest: Manifest,
    pub token: String,
}
fn parse_commit(bytes: &[u8], token: &str) -> Result<Commit> {
    if sha256(bytes) != token {
        return Err(Error::Checksum("manifest commit".into()));
    }
    let c: Commit = serde_json::from_slice(bytes)?;
    c.manifest.validate()?;
    if c.parent.as_ref().is_some_and(|p| !valid_hash(p)) {
        return Err(Error::Invalid("Invalid parent token".into()));
    }
    Ok(c)
}
/// Read the unique tip. Forks never become last-writer-wins. Incomplete writes are
/// ignored only when their checksum is invalid; valid but unknown schemas are errors.
pub fn read_head(storage: &dyn DestinationStorage) -> Result<Head> {
    // `album.json` is only the bootstrap; a commit chain is authoritative. An interrupted
    // bootstrap write is recovered from the single root commit by `publish`.
    let bootstrap: Manifest = match read_metadata(storage, "album.json") {
        Ok(bytes) => serde_json::from_slice(&bytes)?,
        Err(Error::Missing(_)) | Err(Error::Json(_)) => return Err(Error::Missing("album.json".into())),
        Err(e) => return Err(e),
    };
    bootstrap.validate()?;
    let mut commits = BTreeMap::new();
    for file in storage.list("commits")? {
        let Some(token) = file.strip_suffix(".json").filter(|t| valid_hash(t)) else { continue };
        if commits.len() >= 100_000 {
            return Err(Error::Invalid("Too many manifest revisions".into()));
        }
        let bytes = read_metadata(storage, &format!("commits/{file}"))?;
        if sha256(&bytes) != token {
            continue;
        }
        let c = parse_commit(&bytes, token)?;
        if c.manifest.album_id != bootstrap.album_id {
            return Err(Error::Conflict("Album ID changed in destination".into()));
        }
        commits.insert(token.to_owned(), c);
    }
    if commits.is_empty() {
        return Err(Error::Invalid("Incomplete album: no verified commit".into()));
    }
    let mut parents = HashSet::new();
    let mut roots = 0;
    for c in commits.values() {
        match &c.parent {
            Some(p) => {
                let prior = commits.get(p).ok_or_else(|| Error::Invalid("Broken manifest revision chain".into()))?;
                if c.manifest.revision <= prior.manifest.revision {
                    return Err(Error::Invalid("Non-increasing manifest revision".into()));
                }
                parents.insert(p.clone());
            }
            None => {
                roots += 1;
            }
        }
    }
    let tips: Vec<_> = commits.iter().filter(|(k, _)| !parents.contains(*k)).collect();
    if roots != 1 || tips.len() != 1 {
        return Err(Error::Conflict("Concurrent manifest revisions; preserve and resolve both versions".into()));
    }
    let (token, c) = tips.first().ok_or_else(|| Error::Invalid("Missing manifest head".into()))?;
    Ok(Head { manifest: c.manifest.clone(), token: (*token).clone() })
}
/// A crash between the first commit and `album.json` leaves one valid root commit with no
/// bootstrap. Reuse it as the parent instead of starting a second root (which would be a fork).
fn recover_root(storage: &dyn DestinationStorage) -> Result<Option<Head>> {
    let mut commits = BTreeMap::new();
    for file in storage.list("commits")? {
        let Some(token) = file.strip_suffix(".json").filter(|t| valid_hash(t)) else { continue };
        let bytes = read_metadata(storage, &format!("commits/{file}"))?;
        if sha256(&bytes) != token {
            continue;
        }
        let c = parse_commit(&bytes, token)?;
        commits.insert(token.to_owned(), c);
    }
    let mut roots = Vec::new();
    for (token, c) in &commits {
        match &c.parent {
            Some(p) if !commits.contains_key(p) => return Err(Error::Invalid("Broken manifest revision chain".into())),
            None => roots.push((token.clone(), c.manifest.clone())),
            Some(_) => {}
        }
    }
    match roots.len() {
        0 => Ok(None),
        1 => {
            roots.pop().map(|(token, manifest)| Head { manifest, token }).ok_or_else(|| Error::Invalid("Missing recovered manifest".into())).map(Some)
        }
        _ => Err(Error::Conflict("Concurrent manifest revisions; preserve and resolve both versions".into())),
    }
}

/// Write an object the caller's destination listing says is not there, without reading it back.
/// The publish step re-checks the whole object set (one listing per folder) before committing, so a
/// new photo costs the upload itself rather than an upload plus a full download over the link.
pub fn write_absent(storage: &mut dyn DestinationStorage, path: &str, bytes: &[u8]) -> Result<()> {
    validate_path(path)?;
    storage.write_new_absent(path, &mut Cursor::new(bytes))
}
pub fn verify_assets(storage: &dyn DestinationStorage, manifest: &Manifest) -> Result<()> {
    verify_assets_with(storage, manifest, &BTreeMap::new())
}

/// [`verify_assets`], except that edit documents in `verified` (path → SHA-256) are not read back.
///
/// A sync already hashed the exact bytes of the documents it wrote, and a committed binding's
/// document was hashed when it was committed and must still be in the destination listing. Reading
/// every document again after the upload finished cost one existence listing and one download per
/// photo on UGREENlink: on an album of a thousand photos the bar sat at 100 % for tens of minutes.
pub fn verify_assets_with(storage: &dyn DestinationStorage, manifest: &Manifest, verified: &BTreeMap<String, String>) -> Result<()> {
    manifest.validate()?;
    // One listing per folder: asking for each object's size separately costs a request (a whole
    // folder listing) per photo on a network destination.
    let mut folders: BTreeMap<String, BTreeMap<String, u64>> = BTreeMap::new();
    for p in &manifest.photos {
        let known_size = folder_size(storage, &mut folders, &p.original_path);
        // An original's path carries its content hash, so an object of exactly the expected size is
        // the copy this commit names. Without a listing (or a different size) read it back.
        let size_ok = known_size == Some(p.byte_size);
        if !size_ok && hash_stream(storage.read(&p.original_path)?.as_mut())? != (p.byte_size, p.sha256.clone()) {
            return Err(Error::Checksum(p.original_path.clone()));
        }
        if verified.get(&p.edit_path) == Some(&p.edit_sha256) {
            continue;
        }
        let data = read_metadata(storage, &p.edit_path)?;
        if sha256(&data) != p.edit_sha256 {
            return Err(Error::Checksum(p.edit_path.clone()));
        }
        let doc: EditDocument = serde_json::from_slice(&data)?;
        doc.validate(&p.id)?;
    }
    Ok(())
}

/// Size of `path` from a cached listing of its folder, when the backend reports sizes there.
fn folder_size(storage: &dyn DestinationStorage, folders: &mut BTreeMap<String, BTreeMap<String, u64>>, path: &str) -> Option<u64> {
    let (dir, name) = path.rsplit_once('/')?;
    let listing = folders
        .entry(dir.to_string())
        .or_insert_with(|| storage.list_sized(dir).map(|entries| entries.into_iter().filter(|(_, size)| *size > 0).collect()).unwrap_or_default());
    listing.get(name).copied()
}
pub fn publish(storage: &mut dyn DestinationStorage, manifest: &Manifest, parent: Option<&str>) -> Result<Head> {
    publish_with(storage, manifest, parent, &BTreeMap::new())
}

/// [`publish`], with the edit documents a sync already verified (see [`verify_assets_with`]). The
/// documents are not downloaded again before committing.
pub fn publish_with(
    storage: &mut dyn DestinationStorage,
    manifest: &Manifest,
    parent: Option<&str>,
    verified_edits: &BTreeMap<String, String>,
) -> Result<Head> {
    verify_assets_with(storage, manifest, verified_edits)?;
    let mut manifest = manifest.clone();
    let mut parent = parent.map(str::to_owned);
    let mut bootstrap = parent.is_none();
    match read_head(storage) {
        Ok(head) if parent.as_deref() == Some(head.token.as_str()) && head.manifest.album_id == manifest.album_id => {
            // A retry after the commit landed but the local record was not applied: the manifest
            // still carries the old revision, so advance it instead of colliding with the head.
            if manifest.revision <= head.manifest.revision {
                manifest.revision = head.manifest.revision.saturating_add(1);
            }
        }
        Err(Error::Missing(_)) if parent.is_none() => {
            // A first publish interrupted after its commit but before album.json: adopt that root
            // and commit the current manifest as its child, then write the missing bootstrap.
            match recover_root(storage)? {
                Some(head) if head.manifest.album_id == manifest.album_id => {
                    manifest.revision = head.manifest.revision.saturating_add(1);
                    parent = Some(head.token);
                    bootstrap = true;
                }
                Some(_) => return Err(Error::Conflict("Destination album identity or revision changed".into())),
                None => {}
            }
        }
        Ok(_) => return Err(Error::Conflict("Destination revision changed".into())),
        Err(e) => return Err(e),
    }
    let commit = Commit { parent: parent.clone(), manifest: manifest.clone() };
    let bytes = serde_json::to_vec(&commit)?;
    let token = sha256(&bytes);
    write_verified(storage, &format!("commits/{token}.json"), &bytes)?;
    if bootstrap {
        write_verified(storage, "album.json", &serde_json::to_vec_pretty(&manifest)?)?;
    }
    let head = read_head(storage)?;
    if head.token != token {
        return Err(Error::Conflict("Destination changed while committing".into()));
    }
    Ok(head)
}
