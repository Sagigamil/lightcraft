//! Destination-backed album commands: bind an album to a NAS or local folder, sync verified
//! originals and edit documents, inspect the sync ledger, discover albums and release local copies.
use super::{CommandSpec, always, cmd};

pub fn specs() -> Vec<CommandSpec> {
    vec![
        cmd!(
            "destination.configure",
            "Choose Album Destination…",
            [],
            None,
            "{id (album), kind?: localFolder|ugreenLink (default localFolder), root: chosen folder (SAF tree URI or path), path?: album folder below it (default: the album name), locator?: alias for root} → status (dot grey until synced); ugreenLink is refused until its NAS proof of concept passes",
            always,
            |s, p| s.destination_configure(p)
        ),
        cmd!(
            query "destination.status",
            "Album Sync Status",
            [],
            None,
            "{id (album)} → {dot: grey|orange|green, label, kind, path, progress, completedBytes, totalBytes, verifiedFiles, revision, verifiedRevision, available, paused, conflict, error, lastSync}",
            always,
            |s, p| s.destination_status_value(p)
        ),
        cmd!(
            "destination.refresh",
            "Check Album Destination",
            [],
            None,
            "{id (album)} → status; asks the destination whether it is reachable, separate from the last verified sync state",
            always,
            |s, p| s.destination_refresh(p)
        ),
        cmd!(
            "destination.pause",
            "Pause Album Sync",
            [],
            None,
            "{id (album), paused?: bool (default true)} → {album, paused, status}; the pause is persisted with the album's ledger, stops a running job before its next photo, and keeps automatic sync, Sync All and the queue off that album until it is resumed",
            always,
            |s, p| s.destination_pause(p)
        ),
        cmd!(
            "destination.sync",
            "Sync Album to Destination",
            [],
            None,
            "{id (album), resume?: bool (clear a per-album pause first)} → {album, albumId, revision, commit, files, bytes, dot, label}; copies and verifies every original and edit document, then publishes the manifest commit",
            always,
            |s, p| s.destination_sync(p)
        ),
        cmd!(
            "destination.release",
            "Release Local Copies",
            [],
            None,
            "{id (album), deleteAppCopies?: bool (remove app-managed Originals/ copies and read from the verified destination), deleteSource?: bool (refused: SD deletion is a separate explicit action)} → {released, failed, removed}; blocked unless the album is green and the destination is available",
            always,
            |s, p| s.destination_release(p)
        ),
        cmd!(
            query "destination.discover",
            "Discover Destination Albums",
            [],
            None,
            "{kind?: localFolder|ugreenLink, root: destination folder} → [{path, albumId, name, photos, revision}] for folders below it that hold a valid album.json",
            always,
            |s, p| s.destination_discover(p)
        ),
        cmd!(
            "destination.addExisting",
            "Add Album from Destination…",
            [],
            None,
            "{kind?: localFolder|ugreenLink, root, path: album folder, locator?: alias for root} → {album, albumId, photos, revision}; restores the album and its edits, with photos read from the destination, without copying originals",
            always,
            |s, p| s.destination_add_existing(p)
        ),
    ]
}
