use super::*;
use std::{
    collections::BTreeMap,
    io::{Cursor, Read},
};

#[derive(Default)]
struct Memory {
    files: BTreeMap<String, Vec<u8>>,
    corrupt: bool,
    reads: std::sync::Mutex<Vec<String>>,
}
impl DestinationStorage for Memory {
    fn list(&self, path: &str) -> Result<Vec<String>> {
        let prefix = format!("{path}/");
        Ok(self.files.keys().filter_map(|k| k.strip_prefix(&prefix)).filter(|k| !k.contains('/')).map(str::to_owned).collect())
    }
    fn read(&self, path: &str) -> Result<Box<dyn Read + Send>> {
        self.reads.lock().unwrap().push(path.to_string());
        Ok(Box::new(Cursor::new(self.files.get(path).ok_or_else(|| Error::Missing(path.into()))?.clone())))
    }
    fn write_new(&mut self, path: &str, reader: &mut dyn Read) -> Result<()> {
        if self.files.contains_key(path) {
            return Err(Error::Conflict("exists".into()));
        }
        let mut data = Vec::new();
        reader.read_to_end(&mut data)?;
        if self.corrupt {
            data.push(0);
        }
        self.files.insert(path.into(), data);
        Ok(())
    }
    fn remove(&mut self, path: &str) -> Result<()> {
        self.files.remove(path).map(|_| ()).ok_or_else(|| Error::Missing(path.into()))
    }
}
fn photo() -> crate::Photo {
    crate::Photo::new(crate::PhotoId(1), crate::Source::File { path: "content://source/private".into() }, "photo.jpg", "jpeg", 10, 10, "2026-11-15")
}
#[test]
fn portable_snapshot_never_leaks_device_source() {
    let p = PortablePhoto::from_photo(&photo());
    let text = serde_json::to_string(&p).unwrap();
    assert!(!text.contains("content://"));
    assert_ne!(p.id, PortablePhoto::from_photo(&photo()).id);
}
#[test]
fn paths_and_future_schemas_are_rejected() {
    for path in ["../secret", "/root", "a/../b", "a\\b", "a//b", "a:b", "a/%2e%2e", ""] {
        assert!(validate_path(path).is_err(), "{path}");
    }
    let mut m = Manifest::new("Hanoi", "2026-11-15T00:00:00Z");
    m.schema_version = 999;
    assert!(m.validate().is_err());
}
#[test]
fn copy_is_not_verified_on_size_or_write_success() {
    let mut d = Memory { corrupt: true, ..Default::default() };
    assert!(copy_verified(&mut d, "originals/photo.jpg", &mut Cursor::new(b"abc")).is_err());
}
/// A document the sync already hashed is not downloaded again before the commit; a document the
/// caller cannot vouch for is still read and checked.
#[test]
fn publish_skips_the_edit_documents_the_sync_already_verified() {
    let photo = photo();
    let mut p = PortablePhoto::from_photo(&photo);
    let original = b"original".to_vec();
    p.sha256 = sha256(&original);
    p.byte_size = original.len() as u64;
    p.original_path = format!("originals/{}-{}.jpg", p.id, &p.sha256[..16]);
    p.edit_path = format!("edits/{}-r1.json", p.id);
    let doc = EditDocument { schema_version: 1, photo_id: p.id.clone(), revision: 1, base_revision: 0, photo: portable_snapshot(&photo) };
    let edit = serde_json::to_vec_pretty(&doc).unwrap();
    p.edit_sha256 = sha256(&edit);
    let mut m = Manifest::new("Hanoi", "2026-11-15T00:00:00Z");
    m.photos.push(p.clone());
    let mut d = Memory::default();
    d.files.insert(p.original_path.clone(), original);
    d.files.insert(p.edit_path.clone(), edit);

    verify_assets(&d, &m).unwrap();
    assert!(d.reads.lock().unwrap().iter().any(|path| path == &p.edit_path), "without a vouched hash the document is read");

    d.reads.lock().unwrap().clear();
    let verified = BTreeMap::from([(p.edit_path.clone(), p.edit_sha256.clone())]);
    verify_assets_with(&d, &m, &verified).unwrap();
    assert!(!d.reads.lock().unwrap().iter().any(|path| path == &p.edit_path), "a vouched document is not downloaded again");
}
#[test]
fn immutable_commits_restore_and_detect_concurrent_edits() {
    let mut d = Memory::default();
    let mut m = Manifest::new("Hanoi", "2026-11-15T00:00:00Z");
    let first = publish(&mut d, &m, None).unwrap();
    assert_eq!(read_head(&d).unwrap().token, first.token);
    m.revision += 1;
    m.name = "Moved album".into();
    let second = publish(&mut d, &m, Some(&first.token)).unwrap();
    assert_eq!(read_head(&d).unwrap().manifest.name, "Moved album");
    assert!(publish(&mut d, &m, Some(&first.token)).is_err());
    assert_eq!(read_head(&d).unwrap().token, second.token);
}
/// An interrupted write leaves a different object at an immutable path; a retry replaces it
/// instead of blocking on the old partial bytes.
#[test]
fn an_interrupted_object_is_replaced_on_retry() {
    let mut d = Memory::default();
    d.files.insert("originals/photo-abc.jpg".into(), b"partial".to_vec());
    write_verified(&mut d, "originals/photo-abc.jpg", b"complete original").unwrap();
    assert_eq!(d.files.get("originals/photo-abc.jpg").map(Vec::as_slice), Some(&b"complete original"[..]));
    write_verified(&mut d, "originals/photo-abc.jpg", b"complete original").unwrap();
}

/// A crash after the first commit but before `album.json` is recovered as the parent, not a fork.
#[test]
fn an_interrupted_bootstrap_is_recovered_as_one_chain() {
    let mut d = Memory::default();
    let mut m = Manifest::new("Hanoi", "2026-11-15T00:00:00Z");
    let first = publish(&mut d, &m, None).unwrap();
    d.files.remove("album.json");
    assert!(matches!(read_head(&d), Err(Error::Missing(_))));
    m.revision += 1;
    let second = publish(&mut d, &m, None).unwrap();
    assert_ne!(first.token, second.token);
    let head = read_head(&d).unwrap();
    assert_eq!(head.token, second.token);
    let snap: serde_json::Value = serde_json::from_slice(d.files.get("album.json").unwrap()).unwrap();
    assert_eq!(snap["revision"], 2);
}

#[test]
fn a_retry_that_still_carries_the_committed_revision_advances_the_head() {
    let mut d = Memory::default();
    let m = Manifest::new("Hanoi", "2026-11-15T00:00:00Z");
    let first = publish(&mut d, &m, None).unwrap();
    // The local record was not applied after the publish, so the next job still says revision 1.
    let second = publish(&mut d, &m, Some(&first.token)).unwrap();
    assert_eq!(second.manifest.revision, 2);
    let head = read_head(&d).unwrap();
    assert_eq!(head.manifest.revision, 2);
}

#[test]
fn pending_or_failed_work_never_allows_release() {
    let mut ledger = Ledger::default();
    assert_eq!(ledger.dot(), SyncDot::Grey);
    ledger.started = true;
    assert_eq!(ledger.dot(), SyncDot::Orange);
    ledger.verified_revision = Some(ledger.revision);
    ledger.committed_token = Some("a".repeat(64));
    assert_eq!(ledger.dot(), SyncDot::Green);
    ledger.changed().unwrap();
    assert_eq!(ledger.dot(), SyncDot::Orange);
    assert!(!ledger.can_release());
    let restored: Ledger = serde_json::from_slice(&serde_json::to_vec(&ledger).unwrap()).unwrap();
    assert_eq!(restored.dot(), SyncDot::Orange);
}
