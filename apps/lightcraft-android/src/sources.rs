//! URI source adapters shared between Android and provider contract tests.
#![forbid(unsafe_code)]
use lightcraft_engine::{Session, merge::ByteReader};
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};
pub type Names = Arc<Mutex<HashMap<String, String>>>;

/// The small unedited image stored for a `ugreen://` original:
/// `ugreen://<alias>/…/originals/<stem>.<ext>` → `ugreen://<alias>/…/thumbnails/<stem>.jpg`.
/// The name is derived from the original (which carries its content hash), so an edit never
/// changes it. `None` for anything that is not a remote original.
pub fn thumb_uri(uri: &str) -> Option<String> {
    let rest = uri.strip_prefix("ugreen://")?;
    let (dir_path, file) = rest.rsplit_once('/')?;
    let (album, dir) = dir_path.rsplit_once('/')?;
    if dir != "originals" {
        return None;
    }
    let stem = file.rsplit_once('.').map(|(s, _)| s).unwrap_or(file);
    if stem.is_empty() || stem == "." || stem == ".." {
        return None;
    }
    Some(format!("ugreen://{album}/thumbnails/{stem}.jpg"))
}

pub fn configure(session: &mut Session, read: ByteReader, names: Names) {
    // Bound simultaneous decode/probe allocations independently of Rayon's thread count.
    let gate = Arc::new(Mutex::new(()));
    let (reader, serial) = (read.clone(), gate.clone());
    let thumb_edge = lightcraft_engine::media::THUMB_SIZES[lightcraft_engine::media::THUMB_SIZES.len() - 1];
    session.media.file_loader = Some(Arc::new(move |uri, edge, with| {
        // The mutex limits memory only. A failed decoder has no shared state to corrupt.
        let _lease = serial.lock().unwrap_or_else(|e| e.into_inner());
        // Thumbnails of a destination original read the small unedited image the sync wrote
        // beside it (a few tens of KB) instead of the whole original. An album without one
        // (older, or a failed generation) falls back to the original.
        if edge <= thumb_edge
            && let Some(thumb) = thumb_uri(uri)
            && let Ok(bytes) = reader(&thumb)
            && let Ok(image) = lightcraft_engine::files::load_vec(bytes, edge, with)
        {
            return Ok(image);
        }
        lightcraft_engine::files::load_vec(reader(uri)?, edge, with)
    }));
    let (reader, serial) = (read.clone(), gate.clone());
    session.media.file_probe = Some(Arc::new(move |uri| {
        let _lease = serial.lock().unwrap_or_else(|e| e.into_inner());
        let name = names.lock().map_err(|_| "Document index lock failed")?.get(uri).cloned().unwrap_or_else(|| uri.into());
        lightcraft_engine::files::probe_bytes(&name, &reader(uri)?)
    }));
    let reader = read.clone();
    session.media.preview_loader = Some(Arc::new(move |uri, edge| {
        let _lease = gate.lock().unwrap_or_else(|e| e.into_inner());
        lightcraft_engine::files::embedded_preview_srgb(&reader(uri).ok()?, edge)
    }));
    session.media.file_bytes = Some(read);
}

/// Recover a pre-upgrade album's tree grants from its document URIs. Never fall back
/// to another album's last-picked folder or treat a destination original as a source.
pub fn album_folders(session: &Session, album: u64) -> std::collections::BTreeSet<&str> {
    session
        .catalog
        .album(lightcraft_catalog::AlbumId(album))
        .into_iter()
        .flat_map(|a| &a.photos)
        .filter_map(|id| {
            let photo = session.catalog.photo(*id)?;
            let lightcraft_catalog::Source::File { path } = &photo.source else { return None };
            let (tree, _) = path.split_once("/document/")?;
            (tree.starts_with("content://") && tree.contains("/tree/")).then_some(tree)
        })
        .collect()
}

/// A rescan also finds photos already in the library. Add the full set to this album,
/// without moving the selection if the user has navigated away while the scan ran.
pub fn add_to_album(session: &mut Session, album: u64, report: &lightcraft_engine::import::ImportReport) -> Result<u64, String> {
    let ids = lightcraft_engine::cmd::library::import_album_members(session, report);
    if ids.is_empty() {
        return Ok(0);
    }
    let result = session.execute("album.addPhotos", &serde_json::json!({"id":album, "ids":ids})).map_err(|e| e.to_string())?;
    result["added"].as_u64().ok_or_else(|| "Album did not report the number of added photos".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use lightcraft_engine::{
        export::{ExportOptions, encode_image},
        import::{ImportJob, ImportOptions, commit_prepared},
    };
    use serde_json::json;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn a_remote_original_maps_to_its_small_destination_image() {
        assert_eq!(
            thumb_uri("ugreen://gamilnas/volume1/LightCraft/Trip/originals/abc-123.RW2"),
            Some("ugreen://gamilnas/volume1/LightCraft/Trip/thumbnails/abc-123.jpg".into())
        );
        assert_eq!(thumb_uri("ugreen://gamilnas/volume1/LightCraft/Trip/edits/abc-r1.json"), None);
        assert_eq!(thumb_uri("ugreen://gamilnas/volume1/LightCraft/Trip/thumbnails/abc.jpg"), None);
        assert_eq!(thumb_uri("content://com.android.externalstorage/originals/a.jpg"), None);
    }

    #[test]
    fn a_broken_destination_thumbnail_falls_back_to_the_original() {
        let original = encode_image(&lightcraft_raster::Rgba8::new(96, 64), &ExportOptions::default()).unwrap();
        let mut s = Session::new();
        let reader: ByteReader = Arc::new(move |key| Ok(if key.contains("/thumbnails/") { vec![0, 1, 2] } else { original.clone() }));
        configure(&mut s, reader, Names::default());
        let load = s.media.file_loader.as_ref().unwrap();
        assert!(load("ugreen://nas/Trip/originals/a.jpg", 128, Default::default()).is_ok());
    }

    #[test]
    fn relink_document_preserves_identity_and_rejects_unreadable_replacements() {
        let mut s = Session::new();
        let image = lightcraft_raster::Rgba8::new(96, 64);
        let bytes = encode_image(&image, &ExportOptions::default()).unwrap();
        let old = "content://provider/document/old.jpg";
        let new = "content://provider/document/new.jpg";
        let reader = move |uri: &str| if uri == old || uri == new { Ok(bytes.clone()) } else { Err("offline".into()) };
        configure(&mut s, Arc::new(reader), Names::default());
        let opts = ImportOptions::default();
        let mut job = ImportJob::new(&mut s, opts.clone()).unwrap();
        let now = job.now().to_owned();
        let prepared = job.prepare_files(vec![old.into()], &AtomicBool::new(false));
        let report = commit_prepared(&mut s, &opts, &now, prepared).unwrap();
        let id = lightcraft_catalog::PhotoId(report.imported[0]);
        s.execute("photo.relink", &json!({"id":id.0, "path":new})).unwrap();
        assert!(s.execute("photo.relink", &json!({"id":id.0, "path":"content://provider/bad.jpg"})).is_err());
        assert!(matches!(&s.catalog.photo(id).unwrap().source, lightcraft_catalog::Source::File { path } if path == new));
    }

    #[test]
    fn refreshing_an_album_adds_existing_and_new_photos_once_and_persists() {
        let dir = std::env::temp_dir().join(format!("lightcraft-android-album-{}", std::process::id()));
        let mut s = Session::new().with_system_clock();
        s.open_library(&dir, false).unwrap();
        let names = Names::default();
        let mut bytes = HashMap::new();
        let paths = ["a", "b"].map(|name| format!("content://provider/tree/photos/document/{name}"));
        for (i, uri) in paths.iter().enumerate() {
            names.lock().unwrap().insert(uri.clone(), format!("{i}.jpg"));
            let mut image = lightcraft_raster::Rgba8::new(96, 64);
            image.data.fill([40, 80 + 100 * i as u8, 90, 255]);
            bytes.insert(uri.clone(), encode_image(&image, &ExportOptions::default()).unwrap());
        }
        configure(&mut s, Arc::new(move |uri| Ok(bytes[uri].clone())), names);
        let import = |s: &mut Session, paths: &[String]| {
            let options = ImportOptions::default();
            let mut job = ImportJob::new(s, options.clone()).unwrap();
            let now = job.now().to_owned();
            let prepared = job.prepare_files(paths.to_vec(), &AtomicBool::new(false));
            let report = commit_prepared(s, &options, &now, prepared).unwrap();
            assert!(report.failed.is_empty(), "{:?}", report.failed);
            report
        };
        import(&mut s, &paths[..1]);
        let album = s.execute("album.create", &json!({"name":"Trip"})).unwrap()["id"].as_u64().unwrap();
        s.execute("library.source", &json!({"kind":"album","id":album})).unwrap();
        for (count, added) in [(1, 1), (2, 1), (2, 0)] {
            let report = import(&mut s, &paths[..count]);
            assert_eq!(add_to_album(&mut s, album, &report).unwrap(), added);
            assert_eq!(s.visible_cloned().len(), count);
        }
        s.close_library().unwrap();
        drop(s);
        let mut s = Session::new();
        s.open_library(&dir, false).unwrap();
        assert_eq!(s.catalog.album(lightcraft_catalog::AlbumId(album)).unwrap().photos.len(), 2);
        assert_eq!(s.catalog.photos().count(), 2);
        assert_eq!(album_folders(&s, album).into_iter().collect::<Vec<_>>(), ["content://provider/tree/photos"]);
        s.close_library().unwrap();
        drop(s);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn filmstrip_reuses_a_grid_thumbnail_after_the_provider_goes_offline() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let mut image = lightcraft_raster::Rgba8::new(640, 480);
        image.data.fill([55, 120, 200, 255]);
        let original = encode_image(&image, &ExportOptions::default()).unwrap();
        let uri = "content://test.documents/tree/photos/document/grid";
        let names: Names = Arc::new(Mutex::new(HashMap::from([(uri.into(), "grid.jpg".into())])));
        let mut s = Session::new();
        configure(&mut s, Arc::new(move |_| Ok(original.clone())), names.clone());
        let opts = ImportOptions::default();
        let mut job = ImportJob::new(&mut s, opts.clone()).unwrap();
        let now = job.now().to_owned();
        let prepared = job.prepare_files(vec![uri.into()], &AtomicBool::new(false));
        let report = commit_prepared(&mut s, &opts, &now, prepared).unwrap();
        let id = lightcraft_catalog::PhotoId(report.imported[0]);
        let grid = s.thumb_job(id, 512).unwrap().run();
        assert!(grid.rendered.is_ok());
        s.media.clear_sources();
        let reads = Arc::new(AtomicUsize::new(0));
        let count = reads.clone();
        configure(
            &mut s,
            Arc::new(move |_| {
                count.fetch_add(1, Ordering::Relaxed);
                Err("provider offline".into())
            }),
            names,
        );
        let strip = s.thumb_job(id, 256).unwrap().run();
        let image = strip.rendered.expect("the larger thumbnail is already cached").image;
        assert!(image.width <= 256 && image.width > 0);
        assert_eq!(reads.load(Ordering::Relaxed), 0);
        s.execute("library.select", &json!({"ids":[id.0]})).unwrap();
        s.execute("develop.set", &json!({"control":"light.exposure","value":1.0})).unwrap();
        assert!(s.thumb_job(id, 256).unwrap().run().rendered.is_err(), "an old look must not stand in for the edit");
    }

    #[test]
    fn uri_photo_edits_render_persist_and_export_without_changing_original() {
        let mut image = lightcraft_raster::Rgba8::new(96, 64);
        for (i, p) in image.data.iter_mut().enumerate() {
            *p = [40 + (i % 96) as u8, 80, 90, 255];
        }
        let original = Arc::new(encode_image(&image, &ExportOptions::default()).unwrap());
        let before_bytes = (*original).clone();
        let uri = "content://test.documents/tree/photos/document/opaque%3A42";
        let names: Names = Arc::new(Mutex::new(HashMap::from([(uri.into(), "camera.jpg".into())])));
        let reader: ByteReader = Arc::new(move |key| {
            assert_eq!(key, uri);
            Ok((*original).clone())
        });
        let dir = std::env::temp_dir().join(format!("lightcraft-android-contract-{}", std::process::id()));
        let mut s = Session::new().with_system_clock();
        s.open_library(&dir, false).unwrap();
        configure(&mut s, reader.clone(), names.clone());
        let opts = ImportOptions::default();
        let mut job = ImportJob::new(&mut s, opts.clone()).unwrap();
        let now = job.now().to_owned();
        let prepared = job.prepare_files(vec![uri.into()], &AtomicBool::new(false));
        let report = commit_prepared(&mut s, &opts, &now, prepared).unwrap();
        assert!(report.failed.is_empty(), "{:?}", report.failed);
        let id = report.imported[0];
        s.execute("library.select", &json!({"ids":[id], "active":id})).unwrap();
        let before = s.render_now(s.active().unwrap(), 96, 64).unwrap().image;
        s.execute("develop.set", &json!({"control":"light.exposure", "value":1.0})).unwrap();
        let after = s.render_now(s.active().unwrap(), 96, 64).unwrap().image;
        assert_ne!(before.data, after.data, "exposure must change pixels");
        s.execute("develop.set", &json!({"control":"color.vibrance", "value":30})).unwrap();
        s.execute("crop.aspect", &json!({"aspect":"1x1"})).unwrap();
        s.execute("mask.add", &json!({"kind":"radial", "center":[0.5,0.5]})).unwrap();
        s.execute("mask.adjust", &json!({"values":{"exposure":0.3}})).unwrap();
        let settings = s.develop_of(s.active().unwrap()).unwrap().clone();
        s.close_library().unwrap();
        drop(s);
        let mut reopened = Session::new();
        reopened.open_library(&dir, false).unwrap();
        configure(&mut reopened, reader.clone(), names);
        assert_eq!(reopened.develop_of(lightcraft_catalog::PhotoId(id)).unwrap(), settings);
        let mut job = ImportJob::new(&mut reopened, opts.clone()).unwrap();
        let now = job.now().to_owned();
        let prepared = job.prepare_files(vec![uri.into()], &AtomicBool::new(false));
        let repeated = commit_prepared(&mut reopened, &opts, &now, prepared).unwrap();
        assert!(repeated.imported.is_empty(), "reopening the same URI must not duplicate it");
        let rendered = reopened.render_now(lightcraft_catalog::PhotoId(id), 96, 96).unwrap();
        assert_eq!(rendered.image.width, rendered.image.height);
        assert!(!encode_image(&rendered.image, &ExportOptions::default()).unwrap().is_empty());
        assert_eq!(reader(uri).unwrap(), before_bytes);
        reopened.close_library().unwrap();
        drop(reopened);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
