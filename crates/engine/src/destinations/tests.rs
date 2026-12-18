use std::collections::BTreeMap;
use std::io::{Cursor, Read};
use std::sync::{Arc, Mutex};

use lightcraft_catalog::destination::{self, DestinationStorage};
use lightcraft_catalog::{Album, AlbumId, Op, Photo, PhotoId, Source};
use serde_json::json;

use super::*;

#[derive(Clone, Default)]
struct Memory {
    files: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    sources: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    uris: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
    /// Every object read, in order (tests assert what a sync does not download again).
    reads: Arc<Mutex<Vec<String>>>,
}

/// The worker retries transport, TLS, read/write and checksum failures with backoff, but stops for
/// failures only the user can fix (identity, configuration, authentication, permissions, space,
/// conflicting manifest revisions).
#[test]
fn permanent_errors_are_not_retried_automatically() {
    for message in [
        "The destination album has a different identity; refusing to overwrite it",
        "No destination is configured for this album",
        "Choose the shared destination folder in UGREEN settings",
        "not logged in",
        "UGOS API 1003: the account or password was rejected",
        "permission denied",
        "No space left on the destination",
        "unsupported album schema 9",
        "Concurrent manifest revisions; preserve and resolve both versions",
        "Can't read the original of P1130518.RW2",
        PAUSED,
    ] {
        assert!(!retryable_error(message), "{message:?} must wait for the user");
    }
    for message in [
        "Storage: upload: upload pre-upload: io: Peer disconnected",
        "Storage: read: io: peer closed connection without sending TLS close_notify",
        "download made no progress after retries",
        "checksum mismatch for originals/x.jpg",
        "io: An existing connection was forcibly closed by the remote host. (os error 10054)",
    ] {
        assert!(retryable_error(message), "{message:?} must be retried");
    }
}

#[test]
fn stable_photo_ids_are_unique_per_album_and_photo() {
    let a = stable_photo_id("album-a", PhotoId(1));
    assert_eq!(a, stable_photo_id("album-a", PhotoId(1)));
    assert_ne!(a, stable_photo_id("album-a", PhotoId(2)));
    assert_ne!(a, stable_photo_id("album-b", PhotoId(1)));
    assert_eq!(a.len(), 36);
    assert_eq!(a.matches('-').count(), 4);
    assert!(a.chars().all(|c| c.is_ascii_hexdigit() || c == '-'));
}

impl Memory {
    fn put_source(&self, path: &str, bytes: &[u8]) {
        self.sources.lock().unwrap().insert(path.into(), bytes.to_vec());
    }
    fn files(&self) -> BTreeMap<String, Vec<u8>> {
        self.files.lock().unwrap().clone()
    }
    fn remove_file(&self, path: &str) {
        self.files.lock().unwrap().remove(path);
    }
}

struct MemoryStorage {
    memory: Memory,
}

impl DestinationStorage for MemoryStorage {
    fn list(&self, path: &str) -> std::result::Result<Vec<String>, destination::Error> {
        let prefix = if path.is_empty() { String::new() } else { format!("{path}/") };
        let mut names: Vec<String> =
            self.memory.files().keys().filter_map(|k| k.strip_prefix(&prefix)).filter(|k| !k.contains('/')).map(str::to_owned).collect();
        names.sort();
        names.dedup();
        Ok(names)
    }
    fn read(&self, path: &str) -> std::result::Result<Box<dyn Read + Send>, destination::Error> {
        self.memory.reads.lock().unwrap().push(path.to_string());
        let bytes = self.memory.files().get(path).cloned().ok_or_else(|| destination::Error::Missing(path.into()))?;
        Ok(Box::new(Cursor::new(bytes)))
    }
    fn write_new(&mut self, path: &str, source: &mut dyn Read) -> std::result::Result<(), destination::Error> {
        if self.memory.files().contains_key(path) {
            return Err(destination::Error::Conflict(format!("{path} exists")));
        }
        let mut bytes = Vec::new();
        source.read_to_end(&mut bytes)?;
        self.memory.files.lock().unwrap().insert(path.into(), bytes);
        Ok(())
    }
    fn size_of(&self, path: &str) -> std::result::Result<Option<u64>, destination::Error> {
        Ok(self.memory.files().get(path).map(|bytes| bytes.len() as u64))
    }
    fn list_sized(&self, path: &str) -> std::result::Result<Vec<(String, u64)>, destination::Error> {
        let files = self.memory.files();
        let prefix = if path.is_empty() { String::new() } else { format!("{path}/") };
        let mut out: Vec<(String, u64)> = files
            .iter()
            .filter_map(|(k, bytes)| k.strip_prefix(&prefix).filter(|k| !k.contains('/')).map(|k| (k.to_owned(), bytes.len() as u64)))
            .collect();
        out.sort();
        Ok(out)
    }
}

struct MemoryIo {
    memory: Memory,
}

impl DestinationIo for MemoryIo {
    fn storage(&self, kind: DestinationKind, _root: &str, _path: &str) -> std::result::Result<Box<dyn DestinationStorage>, String> {
        if kind != DestinationKind::LocalFolder {
            return Err("The memory backend only supports local folders".into());
        }
        Ok(Box::new(MemoryStorage { memory: self.memory.clone() }))
    }
    fn read_source(&self, path: &str) -> std::result::Result<Vec<u8>, String> {
        if let Some(bytes) = self.memory.uris.lock().unwrap().get(path) {
            return Ok(bytes.clone());
        }
        self.memory.sources.lock().unwrap().get(path).cloned().ok_or_else(|| format!("{path}: no source"))
    }
    fn uri_for(&self, _kind: DestinationKind, root: &str, path: &str, relative: &str) -> std::result::Result<String, String> {
        let key = relative.to_string();
        let uri = format!("mem://{root}/{path}/{key}");
        if let Some(bytes) = self.memory.files().get(&key) {
            self.memory.uris.lock().unwrap().insert(uri.clone(), bytes.clone());
        }
        Ok(uri)
    }
}

fn session_with_album(memory: &Memory, album: AlbumId, photos: &[(PhotoId, &str, &[u8])]) -> Session {
    memory.sources.lock().unwrap().clear();
    let mut s = Session::new();
    s.set_destination_io(Arc::new(MemoryIo { memory: memory.clone() }));
    let mut ops = Vec::new();
    for (id, path, bytes) in photos {
        memory.put_source(path, bytes);
        let mut p = Photo::new(*id, Source::File { path: (*path).into() }, &format!("{}.jpg", id.0), "JPEG", 8, 8, "2026-11-15");
        p.file_size = bytes.len() as u64;
        ops.push(Op::AddPhoto { photo: Box::new(p) });
    }
    ops.push(Op::AddAlbum { album: Album::new(album, "Vietnam — Hanoi") });
    ops.push(Op::SetAlbumPhotos { id: album, photos: photos.iter().map(|(id, _, _)| *id).collect() });
    s.commit("Add", Op::Batch { ops }).unwrap();
    s.refresh_destination_fingerprints();
    s
}

fn status(s: &Session, album: AlbumId) -> serde_json::Value {
    s.destination_status_value(&json!({ "id": album.0 })).unwrap()
}

#[test]
fn green_only_after_verified_originals_and_a_committed_manifest() {
    let memory = Memory::default();
    let album = AlbumId(1);
    let mut s = session_with_album(&memory, album, &[(PhotoId(1), "content://source/1", b"first"), (PhotoId(2), "content://source/2", b"second")]);
    let configured = s.execute("destination.configure", &json!({"id": 1, "kind": "localFolder", "root": "tree", "path": "Vietnam — Hanoi"})).unwrap();
    assert_eq!(configured["dot"], "grey");

    let synced = s.execute("destination.sync", &json!({"id": 1})).unwrap();
    assert_eq!(synced["dot"], "green", "{synced}");
    assert_eq!(synced["files"], 2);
    let files = memory.files();
    assert!(files.contains_key("album.json"));
    assert!(files.keys().any(|k| k.starts_with("originals/")), "{files:?}");
    assert!(files.keys().any(|k| k.starts_with("edits/")), "{files:?}");
    assert!(files.keys().any(|k| k.starts_with("commits/")), "{files:?}");
    assert_eq!(status(&s, album)["dot"], "green");

    // The verified original is now the photo's fallback when the source is gone.
    for id in [PhotoId(1), PhotoId(2)] {
        let p = s.catalog.photo(id).unwrap();
        assert!(matches!(p.fallback, Some(Source::File { ref path }) if path.starts_with("mem://tree/")), "{:?}", p.fallback);
    }
}

#[test]
fn an_album_is_orange_only_while_its_job_runs() {
    use std::sync::Condvar;
    struct BlockingIo {
        memory: Memory,
        started: Arc<(Mutex<bool>, Condvar)>,
        release: Arc<(Mutex<bool>, Condvar)>,
    }
    impl DestinationIo for BlockingIo {
        fn storage(&self, kind: DestinationKind, root: &str, path: &str) -> std::result::Result<Box<dyn DestinationStorage>, String> {
            *self.started.0.lock().unwrap() = true;
            self.started.1.notify_all();
            let (held, cv) = &*self.release;
            let mut go = held.lock().unwrap();
            while !*go {
                go = cv.wait(go).unwrap();
            }
            drop(go);
            MemoryIo { memory: self.memory.clone() }.storage(kind, root, path)
        }
        fn read_source(&self, path: &str) -> std::result::Result<Vec<u8>, String> {
            MemoryIo { memory: self.memory.clone() }.read_source(path)
        }
        fn uri_for(&self, kind: DestinationKind, root: &str, path: &str, relative: &str) -> std::result::Result<String, String> {
            MemoryIo { memory: self.memory.clone() }.uri_for(kind, root, path, relative)
        }
    }
    let memory = Memory::default();
    // A device-local id no other test uses: the running set is process-wide like the gate.
    let album = AlbumId(909_771);
    let mut s = session_with_album(&memory, album, &[(PhotoId(1), "content://source/1", b"first")]);
    s.execute("destination.configure", &json!({"id": album.0, "root": "tree", "path": "Trip"})).unwrap();
    let job = s.destination_job(album).unwrap();
    let io = Arc::new(BlockingIo {
        memory: memory.clone(),
        started: Arc::new((Mutex::new(false), Condvar::new())),
        release: Arc::new((Mutex::new(false), Condvar::new())),
    });
    let running_io: Arc<dyn DestinationIo> = io.clone();
    let handle = std::thread::spawn(move || job.run(&running_io));
    {
        let (held, cv) = &*io.started;
        let mut begun = held.lock().unwrap();
        while !*begun {
            begun = cv.wait(begun).unwrap();
        }
    }
    let running = status(&s, album);
    assert_eq!(running["dot"], "orange", "a job is running for this album: {running}");
    assert_eq!(running["label"], "Syncing", "{running}");
    *io.release.0.lock().unwrap() = true;
    io.release.1.notify_all();
    let result = handle.join().unwrap().expect("the job succeeds");
    assert_eq!(status(&s, album)["dot"], "grey", "the result is not applied yet: never green early");
    s.destination_apply(album, result).unwrap();
    assert_eq!(status(&s, album)["dot"], "green", "verified and committed: green");
}

#[test]
fn any_edit_leaves_a_green_album_unmarked_until_resynced() {
    let memory = Memory::default();
    let album = AlbumId(1);
    let mut s = session_with_album(&memory, album, &[(PhotoId(1), "content://source/1", b"first")]);
    s.execute("destination.configure", &json!({"id": 1, "root": "tree", "path": "Trip"})).unwrap();
    s.execute("destination.sync", &json!({"id": 1})).unwrap();
    assert_eq!(status(&s, album)["dot"], "green");

    s.selection = crate::Selection::single(PhotoId(1));
    s.execute("photo.rate", &json!({"rating": 5})).unwrap();
    let stale = status(&s, album);
    assert_eq!(stale["dot"], "grey", "an idle album with changes waiting has no mark: {stale}");
    assert!(s.execute("destination.release", &json!({"id": 1, "deleteAppCopies": true})).is_err());

    let again = s.execute("destination.sync", &json!({"id": 1})).unwrap();
    assert_eq!(again["dot"], "green");
    assert_eq!(again["revision"], 2);
    let files = memory.files();
    let manifest: serde_json::Value = serde_json::from_slice(files.get("album.json").unwrap()).unwrap();
    assert_eq!(manifest["photos"].as_array().map(Vec::len), Some(1));
    assert_eq!(status(&s, album)["dot"], "green");
}

#[test]
fn a_corrupt_readback_never_reports_green() {
    let memory = Memory::default();
    let album = AlbumId(1);
    let mut s = session_with_album(&memory, album, &[(PhotoId(1), "content://source/1", b"first")]);
    s.execute("destination.configure", &json!({"id": 1, "root": "tree", "path": "Trip"})).unwrap();
    // Backend that flips a byte on the way out: the copy cannot verify.
    struct Corrupt(MemoryStorage);
    impl DestinationStorage for Corrupt {
        fn list(&self, path: &str) -> std::result::Result<Vec<String>, destination::Error> {
            self.0.list(path)
        }
        fn read(&self, path: &str) -> std::result::Result<Box<dyn Read + Send>, destination::Error> {
            let mut bytes = Vec::new();
            self.0.read(path)?.read_to_end(&mut bytes)?;
            if let Some(last) = bytes.last_mut() {
                *last ^= 0xff;
            }
            Ok(Box::new(Cursor::new(bytes)))
        }
        fn write_new(&mut self, path: &str, source: &mut dyn Read) -> std::result::Result<(), destination::Error> {
            self.0.write_new(path, source)
        }
    }
    struct CorruptIo(Memory);
    impl DestinationIo for CorruptIo {
        fn storage(&self, _: DestinationKind, _: &str, _: &str) -> std::result::Result<Box<dyn DestinationStorage>, String> {
            Ok(Box::new(Corrupt(MemoryStorage { memory: self.0.clone() })))
        }
        fn read_source(&self, path: &str) -> std::result::Result<Vec<u8>, String> {
            self.0.sources.lock().unwrap().get(path).cloned().ok_or_else(|| "no source".into())
        }
        fn uri_for(&self, _: DestinationKind, _: &str, _: &str, _: &str) -> std::result::Result<String, String> {
            Ok(String::new())
        }
    }
    s.set_destination_io(Arc::new(CorruptIo(memory.clone())));
    assert!(s.execute("destination.sync", &json!({"id": 1})).is_err());
    let s2 = status(&s, album);
    assert_eq!(s2["dot"], "grey", "a failed album that is not running has no mark: {s2}");
    assert!(s2["error"].as_str().is_some_and(|e| e.contains("Checksum")), "{s2}");
}

#[test]
fn a_fresh_install_restores_the_album_and_edits_from_the_destination() {
    let memory = Memory::default();
    let album = AlbumId(1);
    let mut source = session_with_album(&memory, album, &[(PhotoId(1), "content://source/1", b"first")]);
    source.execute("destination.configure", &json!({"id": 1, "root": "tree", "path": "Trip"})).unwrap();
    source.selection = crate::Selection::single(PhotoId(1));
    source.execute("photo.rate", &json!({"rating": 4})).unwrap();
    source.execute("destination.sync", &json!({"id": 1})).unwrap();

    let mut restored = Session::new();
    restored.set_destination_io(Arc::new(MemoryIo { memory: memory.clone() }));
    let added = restored.execute("destination.addExisting", &json!({"root": "tree", "path": "Trip"})).unwrap();
    assert_eq!(added["photos"], 1, "{added}");
    let album_id = AlbumId(added["album"].as_u64().unwrap());
    let photos = restored.catalog.album_photos(album_id);
    assert_eq!(photos.len(), 1);
    let p = restored.catalog.photo(photos[0]).unwrap();
    assert_eq!(p.rating, 4, "the destination edit document is authoritative");
    assert!(matches!(&p.source, Source::File { path } if path.starts_with("mem://tree/Trip/originals/")));
    assert_eq!(status(&restored, album_id)["dot"], "green");
}

#[test]
fn the_ledger_and_binding_survive_reopening_the_library() {
    let memory = Memory::default();
    let album = AlbumId(1);
    let dir = std::env::temp_dir().join(format!("lc-dest-persist-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut s = Session::new();
    s.open_library(&dir, false).unwrap();
    s.set_destination_io(Arc::new(MemoryIo { memory: memory.clone() }));
    s.execute_fn("test.setup", |s| {
        let mut ops = Vec::new();
        for id in [1u64, 2] {
            let path = format!("content://source/{id}");
            memory.put_source(&path, format!("photo {id}").as_bytes());
            let mut p = Photo::new(PhotoId(id), Source::File { path }, &format!("{id}.jpg"), "JPEG", 8, 8, "2026-11-15");
            p.file_size = format!("photo {id}").len() as u64;
            ops.push(Op::AddPhoto { photo: Box::new(p) });
        }
        ops.push(Op::AddAlbum { album: Album::new(AlbumId(1), "Trip") });
        ops.push(Op::SetAlbumPhotos { id: AlbumId(1), photos: vec![PhotoId(1), PhotoId(2)] });
        s.commit("Add", Op::Batch { ops })?;
        Ok(json!({}))
    })
    .unwrap();
    s.execute("destination.configure", &json!({"id": 1, "root": "tree", "path": "Trip"})).unwrap();
    s.execute("destination.sync", &json!({"id": 1})).unwrap();
    assert_eq!(status(&s, album)["dot"], "green");
    let uuid = s.destination_record(album).map(|r| r.album_id.clone());

    // Reopen the same library: the ledger and the portable UUID mapping are in destinations.json.
    s.open_library(&dir, false).unwrap();
    s.set_destination_io(Arc::new(MemoryIo { memory: memory.clone() }));
    let reopened = status(&s, album);
    assert_eq!(reopened["dot"], "green", "{reopened}");
    assert_eq!(s.destination_record(album).map(|r| r.photos.len()), Some(2));
    assert_eq!(s.destination_record(album).map(|r| r.album_id.clone()), uuid);

    s.selection = crate::Selection::single(PhotoId(1));
    s.execute("photo.rate", &json!({"rating": 2})).unwrap();
    assert_eq!(status(&s, album)["dot"], "grey");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A synced photo carries the small unedited image the grid uses when the original is remote.
#[test]
fn a_synced_photo_carries_a_small_unedited_image() {
    let img = lightcraft_raster::Rgba8::new(640, 480);
    let png =
        crate::export::encode_image(&img, &crate::export::ExportOptions { format: crate::export::ExportFormat::Png, ..Default::default() }).unwrap();
    let memory = Memory::default();
    let album = AlbumId(90_006);
    let mut s = session_with_album(&memory, album, &[(PhotoId(90_006), "content://source/png", &png)]);
    s.execute("destination.configure", &json!({"id": album.0, "root": "tree", "path": "Thumbs"})).unwrap();
    s.execute("destination.sync", &json!({"id": album.0})).unwrap();
    let files = memory.files();
    let (path, thumb) = files.iter().find(|(k, _)| k.starts_with("thumbnails/")).expect("a thumbnail object");
    assert!(path.ends_with(".jpg"), "{path}");
    let decoded = lightcraft_preview::decode_jpeg(thumb).expect("a readable small JPEG");
    assert!(decoded.width.max(decoded.height) <= 512);
}

/// A photo can be in several albums: a job carries the verified copies of every album, so a photo
/// whose local file is gone (and whose single fallback is stale) can still be read.
#[test]
fn a_job_reads_a_copy_verified_by_another_album() {
    let memory = Memory::default();
    let a = AlbumId(90_010);
    let photo = PhotoId(90_010);
    let mut s = session_with_album(&memory, a, &[(photo, "content://source/shared", b"shared")]);
    let b = AlbumId(s.execute("album.create", &json!({"name": "B"})).unwrap()["id"].as_u64().unwrap());
    s.execute_fn("test.b", |s| {
        s.commit("Add to B", Op::SetAlbumPhotos { id: b, photos: vec![photo] })?;
        Ok(json!({}))
    })
    .unwrap();
    s.execute("destination.configure", &json!({"id": a.0, "root": "tree", "path": "A"})).unwrap();
    s.execute("destination.sync", &json!({"id": a.0})).unwrap();
    // The local original is gone and the single fallback is stale: only A's copy can be read.
    memory.sources.lock().unwrap().remove("content://source/shared");
    s.execute_fn("test.stale", |s| {
        s.commit("stale fallback", Op::SetFallback { id: photo, source: Some(Source::File { path: "mem://stale/gone".into() }) })?;
        Ok(json!({}))
    })
    .unwrap();
    s.execute("destination.configure", &json!({"id": b.0, "root": "tree", "path": "B"})).unwrap();
    let job = s.destination_job(b).unwrap();
    assert!(job.copies[&photo].starts_with("mem://tree/A/originals/"), "{:?}", job.copies);
    let io: Arc<dyn DestinationIo> = Arc::new(MemoryIo { memory: memory.clone() });
    let current = s.catalog.photo(photo).unwrap().clone();
    let bytes = read_photo_bytes(&io, &current, &job.record, &job.copies).unwrap();
    assert_eq!(bytes, b"shared");
}

/// Re-syncing a photo whose local file is gone (and whose single `Photo.fallback` was overwritten
/// by another album) reads the album's own verified copy.
#[test]
fn resyncing_reuses_the_albums_own_verified_copy() {
    let memory = Memory::default();
    let album = AlbumId(90_007);
    let photo = PhotoId(90_007);
    let mut s = session_with_album(&memory, album, &[(photo, "content://source/gone", b"the original")]);
    s.execute("destination.configure", &json!({"id": album.0, "root": "tree", "path": "Kept"})).unwrap();
    s.execute("destination.sync", &json!({"id": album.0})).unwrap();
    memory.sources.lock().unwrap().remove("content://source/gone");
    s.execute_fn("test.stale", |s| {
        s.commit("stale fallback", Op::SetFallback { id: photo, source: Some(Source::File { path: "mem://stale/gone".into() }) })?;
        Ok(json!({}))
    })
    .unwrap();
    let again = s.execute("destination.sync", &json!({"id": album.0})).unwrap();
    assert_eq!(again["dot"], "green", "{again}");
    assert_eq!(again["revision"], 2);
}

/// Only the photo a worker is actually processing (not the queued ones) carries the uploading
/// mark; it is refcounted so two albums can hold it at once.
#[test]
fn a_photo_in_the_upload_stage_is_marked_uploading() {
    let id = PhotoId(90_009);
    assert!(!photo_uploading(id));
    let first = begin_photo_upload(id);
    let second = begin_photo_upload(id);
    assert!(photo_uploading(id), "two albums can upload the same photo");
    drop(first);
    assert!(photo_uploading(id), "still one worker");
    drop(second);
    assert!(!photo_uploading(id));
}

/// The filter bar's storage toggles are answered by the engine: "on the cloud" from the
/// destination index, "on this device" from the availability cache (unknown counts as present, so
/// the list does not flash empty while the probes run).
#[test]
fn the_storage_filter_selects_device_and_destination_photos() {
    let memory = Memory::default();
    let album = AlbumId(90_012);
    let one = PhotoId(90_012);
    let two = PhotoId(90_013);
    let mut s = session_with_album(&memory, album, &[(one, "content://source/one", b"one"), (two, "content://source/two", b"two")]);
    s.execute("destination.configure", &json!({"id": album.0, "root": "tree", "path": "Storage"})).unwrap();
    s.execute("destination.sync", &json!({"id": album.0})).unwrap();
    // a photo added after the sync is on this device only
    let three = PhotoId(90_014);
    memory.put_source("content://source/three", b"three");
    s.execute_fn("test.three", |s| {
        let mut p = Photo::new(three, Source::File { path: "content://source/three".into() }, "three.jpg", "JPEG", 8, 8, "2026-11-15");
        p.file_size = 5;
        s.commit(
            "Add",
            Op::Batch { ops: vec![Op::AddPhoto { photo: Box::new(p) }, Op::SetAlbumPhotos { id: album, photos: vec![one, two, three] }] },
        )?;
        Ok(json!({}))
    })
    .unwrap();
    // one and three exist on this device, two was deleted
    s.media.availability.set_probe(Arc::new(|path: &str| Some(path != "content://source/two")));
    let sorted = |v: &[PhotoId]| {
        let mut v = v.to_vec();
        v.sort();
        v
    };
    s.filter.on_cloud = true;
    assert_eq!(sorted(s.visible()), vec![one, two], "verified copies");
    s.filter.on_cloud = false;
    s.filter.on_device = true;
    assert_eq!(sorted(s.visible()), vec![one, three], "two is gone from this device");
    s.filter.on_cloud = true;
    assert_eq!(sorted(s.visible()), vec![one], "on the device and on the cloud");
}

/// The cloud badge and the storage filter also see a photo a sync uploaded in the run that is
/// still going: its manifest commit has not landed yet, but the copy is verified on the
/// destination. The committed index (or removing the album) takes the mark over.
#[test]
fn a_photo_uploaded_by_a_running_sync_counts_as_on_the_destination() {
    let memory = Memory::default();
    let album = AlbumId(90_040);
    let photo = PhotoId(90_041);
    let mut s = session_with_album(&memory, album, &[(photo, "content://source/run", b"run")]);
    s.execute("destination.configure", &json!({"id": album.0, "root": "tree", "path": "Run"})).unwrap();
    assert!(!s.photo_on_destination(photo));
    mark_uploaded_in_run(photo);
    assert!(s.photo_on_destination(photo), "a verified upload counts before the commit");
    s.filter.on_cloud = true;
    assert_eq!(s.visible(), &[photo], "the storage filter finds it while the sync runs");

    s.execute("destination.sync", &json!({"id": album.0})).unwrap();
    assert!(s.photo_on_destination(photo), "the committed index takes over");
    s.execute("album.delete", &json!({"id": album.0})).unwrap();
    assert!(!s.photo_on_destination(photo), "deleting the album drops both marks");
}

/// A per-album pause stops that album's job from taking another upload slot, while every other
/// album keeps uploading ("Pause all" is just this called for every album).
#[test]
fn a_paused_album_stops_taking_upload_slots() {
    let album = 90_015;
    let other = 90_016;
    set_album_paused(album, false);
    set_album_paused(other, false);
    assert!(acquire_upload_permit(album).is_some());
    set_album_paused(album, true);
    assert!(album_paused(album));
    assert!(!album_paused(other), "pausing one album leaves the others alone");
    assert!(acquire_upload_permit(album).is_none(), "a paused album starts no new photo");
    assert!(acquire_upload_permit(other).is_some());
    set_album_paused(album, false);
    assert!(acquire_upload_permit(album).is_some(), "Sync/Resume lets it start again");
}

/// The UI's storage badges: a photo is "on destination" once a sync verified its copy, and "on
/// device" while its own file is present.
#[test]
fn synced_photos_are_marked_on_destination_and_on_device() {
    let memory = Memory::default();
    let album = AlbumId(90_008);
    let photo = PhotoId(90_008);
    let mut s = session_with_album(&memory, album, &[(photo, "content://source/marks", b"marks")]);
    assert!(!s.photo_on_destination(photo));
    s.execute("destination.configure", &json!({"id": album.0, "root": "tree", "path": "Marks"})).unwrap();
    assert!(!s.photo_on_destination(photo), "configuring alone verifies nothing");
    s.execute("destination.sync", &json!({"id": album.0})).unwrap();
    assert!(s.photo_on_destination(photo));

    s.media.availability.set_probe(Arc::new(|path: &str| Some(path == "content://source/marks")));
    let on_device = s.catalog.photo(photo).unwrap().clone();
    assert!(s.photo_on_device(&on_device));
    let mut nas = (*on_device).clone();
    nas.source = Source::File { path: "ugreen://nas/volume1/LightCraft/Marks/a.jpg".into() };
    assert!(!s.photo_on_device(&nas), "a ugreen:// source is the NAS copy, not this device");

    s.execute("album.delete", &json!({"id": album.0})).unwrap();
    assert!(!s.photo_on_destination(photo), "deleting the album drops the badge");
}

/// A photo whose original is gone (no local file and no verified copy in any album) is skipped
/// instead of failing the album: the rest still syncs, the lost photo is recorded as unreadable so
/// the grid can mark it red, and its name comes back in the result so the host can report it.
#[test]
fn an_unreadable_original_is_skipped_and_kept_visible() {
    let memory = Memory::default();
    let album = AlbumId(90_010);
    let (readable, missing) = (PhotoId(90_050), PhotoId(90_051));
    let mut s = session_with_album(
        &memory,
        album,
        &[(readable, "content://source/readable", b"readable"), (missing, "content://source/missing", b"missing")],
    );
    s.execute("destination.configure", &json!({"id": album.0, "root": "tree", "path": "Missing"})).unwrap();
    // The local original vanished and no destination holds a copy of it.
    memory.sources.lock().unwrap().remove("content://source/missing");

    let synced = s.execute("destination.sync", &json!({"id": album.0})).unwrap();
    assert_eq!(synced["files"], 1, "{synced}");
    assert_eq!(synced["skipped"], json!(["90051.jpg"]), "{synced}");
    assert_eq!(synced["dot"], "green", "the readable photos are verified: {synced}");
    assert!(s.photo_on_destination(readable));
    assert!(!s.photo_on_destination(missing));
    assert!(!s.photo_unreadable(readable));
    assert!(s.photo_unreadable(missing), "the lost original stays marked");

    // The mark is part of the record, so it survives reloading `destinations.json`.
    s.destination_unreadable.clear();
    s.rebuild_destination_photos();
    assert!(s.photo_unreadable(missing));

    // A new attempt clears the previous error instead of showing it next to live progress.
    s.destination_fail(album, "Can't read the original of 90051.jpg");
    assert_eq!(status(&s, album)["error"], "Can't read the original of 90051.jpg");
    s.destination_start(album);
    assert!(status(&s, album)["error"].is_null(), "starting clears the old failure");
    assert_eq!(status(&s, album)["dot"], "green", "the last verified state still stands");

    // Restoring the file clears the mark on the next sync.
    memory.put_source("content://source/missing", b"missing");
    let again = s.execute("destination.sync", &json!({"id": album.0})).unwrap();
    assert_eq!(again["skipped"], json!([]), "{again}");
    assert_eq!(again["files"], 2, "{again}");
    assert!(!s.photo_unreadable(missing));
    assert!(s.photo_on_destination(missing));
}

/// A backend that refuses to read uploaded originals again, so a test can prove a run never
/// re-downloads a copy it already verified.
struct StrictStorage(MemoryStorage);
impl DestinationStorage for StrictStorage {
    fn list(&self, path: &str) -> std::result::Result<Vec<String>, destination::Error> {
        self.0.list(path)
    }
    fn list_sized(&self, path: &str) -> std::result::Result<Vec<(String, u64)>, destination::Error> {
        self.0.list_sized(path)
    }
    fn size_of(&self, path: &str) -> std::result::Result<Option<u64>, destination::Error> {
        self.0.size_of(path)
    }
    fn read(&self, path: &str) -> std::result::Result<Box<dyn Read + Send>, destination::Error> {
        if path.starts_with("originals/") {
            return Err(destination::Error::Invalid(format!("{path} must not be read again")));
        }
        self.0.read(path)
    }
    fn write_new(&mut self, path: &str, source: &mut dyn Read) -> std::result::Result<(), destination::Error> {
        self.0.write_new(path, source)
    }
}

/// The same memory backend with no readable sources and unreadable originals.
struct StrictIo(Memory);
impl DestinationIo for StrictIo {
    fn storage(&self, _: DestinationKind, _: &str, _: &str) -> std::result::Result<Box<dyn DestinationStorage>, String> {
        Ok(Box::new(StrictStorage(MemoryStorage { memory: self.0.clone() })))
    }
    fn read_source(&self, path: &str) -> std::result::Result<Vec<u8>, String> {
        Err(format!("{path}: the card is gone"))
    }
    fn uri_for(&self, _: DestinationKind, _: &str, _: &str, _: &str) -> std::result::Result<String, String> {
        Err("no copy".into())
    }
}

/// A resumed sync does not read the photos (or their destination copies) an earlier run already
/// uploaded and verified: with the sources gone and every read of an uploaded object failing, the
/// second sync still succeeds and publishes a new commit.
#[test]
fn a_resumed_sync_skips_photos_it_already_verified() {
    let memory = Memory::default();
    let album = AlbumId(90_020);
    let mut s =
        session_with_album(&memory, album, &[(PhotoId(90_021), "content://source/one", b"one"), (PhotoId(90_022), "content://source/two", b"two")]);
    s.execute("destination.configure", &json!({"id": album.0, "root": "tree", "path": "Skip"})).unwrap();
    let first = s.execute("destination.sync", &json!({"id": album.0})).unwrap();
    assert_eq!(first["files"], 2, "{first}");

    // The originals are gone and reading any uploaded object would fail: only the reuse path can
    // finish this run.
    memory.sources.lock().unwrap().clear();
    memory.uris.lock().unwrap().clear();
    s.set_destination_io(Arc::new(StrictIo(memory.clone())));
    let again = s.execute("destination.sync", &json!({"id": album.0})).unwrap();
    assert_eq!(again["files"], 2, "{again}");
    assert_eq!(again["skipped"], json!([]), "{again}");
    assert_eq!(again["revision"], 2, "a new commit is still published: {again}");
    assert_eq!(status(&s, album)["dot"], "green");
}

/// The host retries the same job object after a transport failure. A retry continues from the
/// photos the failed attempt verified instead of reading the album again from photo 0.
#[test]
fn a_retried_job_continues_where_it_stopped() {
    let memory = Memory::default();
    let album = AlbumId(90_060);
    let mut s = session_with_album(&memory, album, &[(PhotoId(90_061), "content://source/a", b"a"), (PhotoId(90_062), "content://source/b", b"b")]);
    s.execute("destination.configure", &json!({"id": album.0, "root": "tree", "path": "Retry"})).unwrap();
    let job = s.destination_job(album).unwrap();
    let io = s.destination_io.clone().unwrap();
    job.run_with_progress(&io, &|_| {}).unwrap();
    assert_eq!(job.verified.lock().unwrap().len(), 2, "the attempt remembers what it verified");

    // Second attempt on the same job: no sources, no original may be read.
    memory.sources.lock().unwrap().clear();
    memory.uris.lock().unwrap().clear();
    let strict: Arc<dyn DestinationIo> = Arc::new(StrictIo(memory.clone()));
    let again = job.run_with_progress(&strict, &|_| {}).unwrap();
    assert_eq!(again.files, 2, "the retry finished from the verified bindings");
    assert_eq!(again.skipped.len(), 0);
}

/// Skipping is only for objects that are still there: one removed from the destination is uploaded
/// and verified again in the same run.
#[test]
fn a_destination_object_that_vanished_is_uploaded_again() {
    let memory = Memory::default();
    let album = AlbumId(90_030);
    let photo = PhotoId(90_031);
    let mut s = session_with_album(&memory, album, &[(photo, "content://source/back", b"back")]);
    s.execute("destination.configure", &json!({"id": album.0, "root": "tree", "path": "Back"})).unwrap();
    s.execute("destination.sync", &json!({"id": album.0})).unwrap();
    let original = s.destination_record(album).unwrap().photos[0].original_path.clone();
    memory.remove_file(&original);

    let again = s.execute("destination.sync", &json!({"id": album.0})).unwrap();
    assert_eq!(again["files"], 1, "{again}");
    assert_eq!(again["skipped"], json!([]), "{again}");
    assert!(memory.files().contains_key(&original), "the missing original was uploaded again");
}

/// Deleting an album drops its destination binding (but never deletes anything on the
/// destination), so no orphan record is left for auto-sync to keep examining.
#[test]
fn deleting_an_album_forgets_its_destination() {
    let memory = Memory::default();
    let album = AlbumId(90_003);
    let mut s = session_with_album(&memory, album, &[(PhotoId(90_003), "content://source/gone", b"gone")]);
    s.execute("destination.configure", &json!({"id": album.0, "root": "tree", "path": "Gone"})).unwrap();
    assert!(s.destination_record(album).is_some());
    s.execute("album.delete", &json!({"id": album.0})).unwrap();
    assert!(s.destination_record(album).is_none());
    assert!(s.destination_status(album).is_none());
}

/// A per-album pause is in `destinations.json`: reopening the library keeps the album stopped
#[test]
fn a_pause_survives_reopening_the_library() {
    let memory = Memory::default();
    // Unique ids: the paused set is process-wide, and tests run in parallel.
    let album = AlbumId(90_002);
    let photo = PhotoId(90_002);
    let dir = std::env::temp_dir().join(format!("lc-dest-pause-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut s = Session::new();
    s.open_library(&dir, false).unwrap();
    s.set_destination_io(Arc::new(MemoryIo { memory: memory.clone() }));
    s.execute_fn("test.setup", |s| {
        let path = "content://source/paused";
        memory.put_source(path, b"paused");
        let mut p = Photo::new(photo, Source::File { path: path.into() }, "paused.jpg", "JPEG", 8, 8, "2026-11-15");
        p.file_size = 6;
        s.commit(
            "Add",
            Op::Batch {
                ops: vec![
                    Op::AddPhoto { photo: Box::new(p) },
                    Op::AddAlbum { album: Album::new(album, "Paused") },
                    Op::SetAlbumPhotos { id: album, photos: vec![photo] },
                ],
            },
        )?;
        Ok(json!({}))
    })
    .unwrap();
    s.execute("destination.configure", &json!({"id": album.0, "root": "tree", "path": "Paused"})).unwrap();
    s.execute("destination.sync", &json!({"id": album.0})).unwrap();
    assert_eq!(status(&s, album)["dot"], "green");

    let paused = s.execute("destination.pause", &json!({"id": album.0})).unwrap();
    assert_eq!(paused["paused"], true);
    let stopped = status(&s, album);
    assert_eq!(stopped["paused"], true, "{stopped}");
    assert_eq!(stopped["label"], "Paused");
    assert_eq!(stopped["dot"], "green", "pausing does not unsync what is already verified: the label says Paused, the copy is still uploaded");

    // Reopen: the flag comes back from destinations.json.
    s.open_library(&dir, false).unwrap();
    s.set_destination_io(Arc::new(MemoryIo { memory: memory.clone() }));
    let reopened = status(&s, album);
    assert_eq!(reopened["paused"], true, "{reopened}");
    assert_eq!(reopened["label"], "Paused");

    // An explicit sync refuses while paused; resuming clears it and syncs.
    assert!(s.execute("destination.sync", &json!({"id": album.0})).is_err());
    let resumed = s.execute("destination.sync", &json!({"id": album.0, "resume": true})).unwrap();
    assert_eq!(resumed["dot"], "green");
    assert_eq!(status(&s, album)["paused"], false);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A run that Android kills leaves its verified bindings in a checkpoint beside the catalog: the
/// reopened library still shows those photos on the cloud, and the next attempt resumes from them
/// instead of starting at photo 0.
#[test]
fn an_interrupted_run_resumes_from_its_checkpoint() {
    let memory = Memory::default();
    let album = AlbumId(90_080);
    let photo = PhotoId(90_081);
    let dir = std::env::temp_dir().join(format!("lc-dest-checkpoint-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut s = Session::new();
    s.open_library(&dir, false).unwrap();
    s.set_destination_io(Arc::new(MemoryIo { memory: memory.clone() }));
    s.execute_fn("test.setup", |s| {
        let path = "content://source/checkpoint";
        memory.put_source(path, b"checkpoint");
        let mut p = Photo::new(photo, Source::File { path: path.into() }, "checkpoint.jpg", "JPEG", 8, 8, "2026-11-15");
        p.file_size = 10;
        s.commit(
            "Add",
            Op::Batch {
                ops: vec![
                    Op::AddPhoto { photo: Box::new(p) },
                    Op::AddAlbum { album: Album::new(album, "Checkpoint") },
                    Op::SetAlbumPhotos { id: album, photos: vec![photo] },
                ],
            },
        )?;
        Ok(json!({}))
    })
    .unwrap();
    s.execute("destination.configure", &json!({"id": album.0, "root": "tree", "path": "Checkpoint"})).unwrap();

    let job = s.destination_job(album).unwrap();
    let checkpoint = job.checkpoint.clone().expect("a library on disk has a checkpoint path");
    let io = s.destination_io.clone().unwrap();
    let synced = job.run_with_progress(&io, &|_| {}).unwrap();
    assert_eq!(synced.files, 1);
    // The worker saves this while it runs; here the process is killed before the job is applied.
    write_checkpoint(&checkpoint, album, &job.verified.lock().unwrap().clone());
    s.destination_photos.clear();
    s.rebuild_destination_photos();
    assert!(s.photo_on_destination(photo), "the checkpoint keeps the cloud badge");

    // Reopening the library keeps the badge, and the next attempt resumes from the checkpoint.
    s.open_library(&dir, false).unwrap();
    s.set_destination_io(Arc::new(MemoryIo { memory: memory.clone() }));
    assert!(s.photo_on_destination(photo), "the reopened index reads the checkpoint");
    memory.sources.lock().unwrap().clear();
    memory.uris.lock().unwrap().clear();
    let resumed = s.destination_job(album).unwrap();
    assert_eq!(resumed.verified.lock().unwrap().len(), 1, "a new attempt starts from the checkpoint");
    let strict: Arc<dyn DestinationIo> = Arc::new(StrictIo(memory.clone()));
    let done = resumed.run_with_progress(&strict, &|_| {}).unwrap();
    assert_eq!(done.files, 1, "the restarted sync finished without the local originals");
    let _ = std::fs::remove_dir_all(&dir);
}

/// An unchanged album is re-checked without downloading its edit documents: a publish used to read
/// every document back after the upload had finished, which on a thousand-photo album over
/// UGREENlink was thousands of requests at "100%" (one listing plus one download per photo).
#[test]
fn a_sync_that_rechecks_unchanged_photos_does_not_download_the_edit_documents() {
    let memory = Memory::default();
    let album = AlbumId(90_012);
    let photo = PhotoId(90_012);
    let mut s = session_with_album(&memory, album, &[(photo, "content://source/keep", b"keep")]);
    s.execute("destination.configure", &json!({"id": album.0, "root": "tree", "path": "Keep"})).unwrap();
    s.execute("destination.sync", &json!({"id": album.0})).unwrap();
    memory.reads.lock().unwrap().clear();
    // Nothing changed: every photo is skipped, and its document is already verified.
    let again = s.execute("destination.sync", &json!({"id": album.0})).unwrap();
    assert_eq!(again["dot"], "green", "{again}");
    let reads = memory.reads.lock().unwrap().clone();
    assert!(!reads.iter().any(|path| path.starts_with("edits/")), "edit documents were downloaded again: {reads:?}");
}

/// A photo's single `fallback` can point at another album's folder that is now gone (each sync of
/// an album the photo is in overwrites it). Reading the photo in its album follows the album's
/// verified record instead.
#[test]
fn a_stale_photo_fallback_yields_to_the_viewed_albums_verified_copy() {
    let memory = Memory::default();
    let album = AlbumId(90_005);
    let photo = PhotoId(90_005);
    let mut s = session_with_album(&memory, album, &[(photo, "content://source/gone", b"gone")]);
    s.execute("destination.configure", &json!({"id": album.0, "root": "tree", "path": "Live"})).unwrap();
    s.execute("destination.sync", &json!({"id": album.0})).unwrap();
    // The local original is deleted (and another album's folder, which once wrote the fallback,
    // no longer exists).
    memory.sources.lock().unwrap().remove("content://source/gone");
    s.execute_fn("test.stale", |s| {
        s.commit("stale fallback", Op::SetFallback { id: photo, source: Some(Source::File { path: "mem://stale/gone".into() }) })?;
        Ok(json!({}))
    })
    .unwrap();
    s.source = crate::LibrarySource::Album(album);
    let job = s.render_job(photo, 64, 64, false, true).unwrap();
    // The local original is tried first (a `content://` document is cheap to open, and the
    // existence answer may be stale), but a failed read must land on the album's live copy —
    // never on the stale single fallback.
    match &job.source {
        crate::media::SourceRef::File { path, alternate, .. } => {
            assert_eq!(path, "content://source/gone");
            let (alternate, _) = alternate.as_ref().expect("the album's verified copy");
            assert!(alternate.starts_with("mem://tree/Live/"), "{alternate}");
        }
        _ => panic!("a file source expected"),
    }
}

/// The native backend writes real files below `root/path` and reads them back byte for byte.
#[cfg(not(target_arch = "wasm32"))]
#[test]
fn a_local_folder_destination_writes_and_verifies_real_files() {
    let base = std::env::temp_dir().join(format!("lc-dest-fs-{}", std::process::id()));
    let (src, dest) = (base.join("source"), base.join("destination"));
    let _ = std::fs::remove_dir_all(&base);
    std::fs::create_dir_all(&src).unwrap();
    let a = src.join("IMG_1.jpg");
    let b = src.join("IMG_2.jpg");
    std::fs::write(&a, b"first original").unwrap();
    std::fs::write(&b, b"second original").unwrap();
    let mut s = Session::new();
    s.set_destination_io(Arc::new(LocalDestinationIo));
    let album = AlbumId(1);
    s.execute_fn("test.setup", |s| {
        s.commit(
            "Add",
            Op::Batch {
                ops: vec![
                    Op::AddPhoto {
                        photo: Box::new(Photo::new(
                            PhotoId(1),
                            Source::File { path: a.to_string_lossy().to_string() },
                            "IMG_1.jpg",
                            "JPEG",
                            8,
                            8,
                            "2026-11-15",
                        )),
                    },
                    Op::AddPhoto {
                        photo: Box::new(Photo::new(
                            PhotoId(2),
                            Source::File { path: b.to_string_lossy().to_string() },
                            "IMG_2.jpg",
                            "JPEG",
                            8,
                            8,
                            "2026-11-15",
                        )),
                    },
                    Op::AddAlbum { album: Album::new(album, "Trip") },
                    Op::SetAlbumPhotos { id: album, photos: vec![PhotoId(1), PhotoId(2)] },
                ],
            },
        )?;
        Ok(json!({}))
    })
    .unwrap();
    s.execute("destination.configure", &json!({"id": 1, "kind": "localFolder", "root": dest.to_string_lossy(), "path": "Trip"})).unwrap();
    let synced = s.execute("destination.sync", &json!({"id": 1})).unwrap();
    assert_eq!(synced["dot"], "green", "{synced}");
    let album_dir = dest.join("Trip");
    assert!(album_dir.join("album.json").is_file());
    assert!(album_dir.join("commits").is_dir());
    assert!(album_dir.join("originals").is_dir());
    assert_eq!(s.destination_record(album).map(|r| r.photos.len()), Some(2));
    for bound in &s.destination_record(album).unwrap().photos {
        let bytes = std::fs::read(album_dir.join(&bound.original_path)).unwrap();
        assert_eq!(lightcraft_catalog::destination::sha256(&bytes), bound.sha256);
    }
    // A traversal in a manifest is never joined onto the destination path.
    assert!(
        DestinationConfig { kind: DestinationKind::LocalFolder, root: dest.to_string_lossy().to_string(), path: "../escape".into() }
            .validate()
            .is_err()
    );
    let _ = std::fs::remove_dir_all(&base);
}

/// The portable format accepts UGREENlink now that the live probe passed; a host without the
/// NAS backend still refuses to sync it instead of silently writing somewhere else.
#[test]
fn ugreenlink_is_configured_but_a_local_host_refuses_to_sync_it() {
    let memory = Memory::default();
    let album = AlbumId(1);
    let mut s = session_with_album(&memory, album, &[(PhotoId(1), "content://source/1", b"first")]);
    let configured =
        s.execute("destination.configure", &json!({"id": 1, "kind": "ugreenLink", "root": "gamilnas", "path": "/volume1/LightCraft"})).unwrap();
    assert_eq!(configured["dot"], "grey");
    assert!(DestinationConfig { kind: DestinationKind::UgreenLink, root: "gamilnas".into(), path: "/volume1/LightCraft".into() }.validate().is_ok());
    assert!(DestinationConfig { kind: DestinationKind::UgreenLink, root: "gamilnas".into(), path: "LightCraft".into() }.validate().is_err());
    let e = s.execute("destination.sync", &json!({"id": 1})).unwrap_err();
    assert!(e.to_string().contains("only supports local folders"), "{e}");
}
