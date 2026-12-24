//! One quiet period per destination album. Catalog housekeeping and a busy second
//! album must never keep resetting the clock for a finished edit.
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

const QUIET: Duration = Duration::from_secs(5);
const RETRY: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(crate) struct Pending {
    due: BTreeMap<u64, (u64, Instant)>,
}

impl Pending {
    pub(crate) fn next(&mut self, session: &lightcraft_engine::Session, now: Instant, alias: &str, busy: impl Fn(u64) -> bool) -> Option<u64> {
        use lightcraft_catalog::destination::DestinationKind;
        let candidates = session.destinations.records.iter().filter_map(|record| {
            let id = record.album.0;
            (record.config.kind == DestinationKind::UgreenLink
                && record.config.root.eq_ignore_ascii_case(alias)
                && !busy(id)
                && session.destination_needs_sync(record.album))
            .then_some((id, record.fingerprint))
        });
        self.observe(now, candidates)
    }

    /// Only eligible albums are supplied. Losing eligibility also drops the timer
    /// (paused, already uploading, verified, disconnected or in conflict).
    pub(crate) fn observe(&mut self, now: Instant, albums: impl Iterator<Item = (u64, u64)>) -> Option<u64> {
        let mut next = BTreeMap::new();
        let mut ready = None;
        for (id, fingerprint) in albums {
            let deadline = match self.due.get(&id) {
                Some(&(previous, deadline)) if previous == fingerprint => deadline,
                _ => now + QUIET,
            };
            next.insert(id, (fingerprint, deadline));
            if now >= deadline && ready.is_none_or(|(first, _)| deadline < first) {
                ready = Some((deadline, id));
            }
        }
        self.due = next;
        ready.map(|(_, id)| id)
    }

    pub(crate) fn failed(&mut self, id: u64, now: Instant) {
        if let Some((_, at)) = self.due.get_mut(&id) {
            *at = now + RETRY;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_verified_photo_edit_uploads_once_after_idle_to_the_same_binding() {
        use lightcraft_catalog::{
            AlbumId,
            destination::{DestinationKind, DestinationStorage},
        };
        use lightcraft_engine::{
            Session,
            destinations::{DestinationIo, LocalDestinationIo},
            export::{ExportOptions, encode_image},
        };
        use serde_json::json;
        use std::sync::Arc;
        // Exercise the real snapshot, verification and commit against an isolated directory.
        struct Nas(String);
        impl DestinationIo for Nas {
            fn storage(&self, kind: DestinationKind, root: &str, path: &str) -> Result<Box<dyn DestinationStorage>, String> {
                assert_eq!(kind, DestinationKind::UgreenLink);
                assert_eq!((root, path), ("testnas", "/volume1/photos/Trip"));
                LocalDestinationIo.storage(DestinationKind::LocalFolder, &self.0, "Trip")
            }
            fn read_source(&self, path: &str) -> Result<Vec<u8>, String> {
                LocalDestinationIo.read_source(path)
            }
            fn uri_for(&self, _: DestinationKind, _: &str, _: &str, relative: &str) -> Result<String, String> {
                LocalDestinationIo.uri_for(DestinationKind::LocalFolder, &self.0, "Trip", relative)
            }
        }
        let dir = std::env::temp_dir().join(format!("lightcraft-auto-upload-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let file = dir.join("one.jpg");
        let image = lightcraft_raster::Rgba8::new(96, 64);
        std::fs::write(&file, encode_image(&image, &ExportOptions::default()).unwrap()).unwrap();
        let io: Arc<dyn DestinationIo> = Arc::new(Nas(dir.to_string_lossy().into_owned()));
        let mut s = Session::new().with_fs();
        s.set_destination_io(io.clone());
        let id = s.execute("album.create", &json!({"name":"Trip"})).unwrap()["id"].as_u64().unwrap();
        let album = AlbumId(id);
        let imported = s.execute("library.import", &json!({"paths":[file],"album":id})).unwrap();
        let photo = imported["imported"][0].as_u64().unwrap();
        s.execute("destination.configure", &json!({"id":id, "kind":"ugreenLink", "root":"testnas", "path":"/volume1/photos/Trip"})).unwrap();
        s.execute("destination.sync", &json!({"id":id})).unwrap();
        assert!(!s.destination_needs_sync(album));
        s.execute("library.select", &json!({"ids":[photo]})).unwrap();
        s.execute("develop.set", &json!({"control":"light.exposure","value":1.0})).unwrap();
        assert!(s.destination_needs_sync(album));
        let mut pending = Pending::default();
        let t = Instant::now();
        assert_eq!(pending.next(&s, t, "another", |_| false), None);
        assert_eq!(pending.next(&s, t, "TESTNAS", |_| false), None);
        assert_eq!(pending.next(&s, t + Duration::from_secs(4), "testnas", |_| false), None);
        assert_eq!(pending.next(&s, t + QUIET, "testnas", |_| false), Some(id));
        let job = s.destination_job(album).unwrap();
        s.destination_start(album);
        assert_eq!(pending.next(&s, t + QUIET, "testnas", |running| running == id), None);
        let result = job.run(&io).unwrap();
        assert_eq!(result.revision, 2);
        s.destination_apply(album, result).unwrap();
        assert!(!s.destination_needs_sync(album));
        assert_eq!(pending.next(&s, t + RETRY, "testnas", |_| false), None);
        assert_eq!(std::fs::read_dir(dir.join("Trip/originals")).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn a_later_edit_restarts_only_its_own_clock() {
        let mut pending = Pending::default();
        let now = Instant::now();
        let at = |secs| now + Duration::from_secs(secs);
        assert_eq!(pending.observe(now, [(1, 10), (2, 21)].into_iter()), None);
        assert_eq!(pending.observe(at(4), [(1, 11), (2, 21)].into_iter()), None);
        assert_eq!(pending.observe(at(5), [(1, 11), (2, 21)].into_iter()), Some(2));
        assert_eq!(pending.observe(at(8), [(1, 11)].into_iter()), None);
        assert_eq!(pending.observe(at(9), [(1, 11)].into_iter()), Some(1));
        pending.failed(1, at(9));
        assert_eq!(pending.observe(at(10), [(1, 11)].into_iter()), None);
        assert_eq!(pending.observe(at(39), [(1, 11)].into_iter()), Some(1));
        assert_eq!(pending.observe(at(40), std::iter::empty()), None);
        assert_eq!(pending.observe(at(60), [(1, 12)].into_iter()), None);
    }
}
