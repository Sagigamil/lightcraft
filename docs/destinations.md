# Destination-backed albums

Implements the local-first, destination-backed library in
`LightCraft_NAS_Plan_v2.md`: an album can be copied, verified and edited on a
user-chosen destination folder (UGREEN NAS via UGREENlink, or a local folder via
Android's Storage Access Framework), while the originals stay on the SD card
while it is available.

`UGREENlink` passed a live proof of concept (login, OTP, relay listing, upload,
download, SHA-256 and recycle-bin trash) and is supported on Android. A host
without the NAS backend (for example the desktop local-folder backend) refuses
it at storage time; there is **no WebDAV or protocol fallback**.

## Portable album folder

```text
<chosen root>/<album folder>/
  album.json                 bootstrap manifest (the current head)
  commits/<sha256>.json      immutable {parent, manifest} commits
  originals/<photo-uuid>-<hash16>.<ext>
  edits/<photo-uuid>-r<n>.json
  thumbnails/<photo-uuid>-<hash16>.jpg
```

- `albumId` and each photo `id` are UUIDs. The catalog's numeric ids are
  device-local and never leave the device.
- Files are content-addressed or revisioned and are **never overwritten**. A
  retry reuses an object only after hashing it again.
- `thumbnails/<stem>.jpg` is the **unedited** small image (long edge 512) for its
  original. The name is derived from the original's name, so editing a photo
  never changes or re-uploads it, and no manifest field is needed. The app
  renders the current develop settings on top of it for grid tiles when the
  original is not on this device; a missing thumbnail (an older album) falls back
  to the whole original. Thumbnails are a cache: they are not verified with the
  album and may be regenerated.
- Per-photo edit documents contain the real `Photo` representation (develop
  settings, masks, history, ratings, metadata) with the numeric id, source and
  fallback scrubbed.
- The device-local SAF tree URI or filesystem root is stored in
  `destinations.json` beside the catalog, not in the portable album. Device
  paths and credentials never appear in `album.json` or edit files.
- `album.json` is the bootstrap manifest. Every later commit is an immutable
  `commits/<sha256>.json` whose `parent` points at the previous commit. A fork
  (two tips) is a conflict, never an unconditional last-writer-wins.

## Sync semantics

`destination.sync`:

1. Reads every catalog original (from the SD source, else its verified
   destination fallback) — except photos whose committed binding is unchanged:
   those are already uploaded and verified, so the run skips them and only
   checks that the objects are still on the destination (one listing per
   folder). A photo that changed, or whose object vanished, takes the full path.
   A retried job (the host retries after a transport error) also skips the
   photos its failed attempt already verified, so a flaky link makes progress
   instead of starting the album again from photo 0.
   While a job runs it saves those verified bindings as
   `destination-progress-<album>.json` beside the catalog (at most every ten
   seconds). If Android kills the app — screen off, low memory, swiped away —
   the next session reads the checkpoint: those photos keep their cloud badge,
   and the next attempt resumes from them. The checkpoint is deleted when the
   album commits, when its destination folder changes, or when the album is
   deleted.
2. Streams it to a new destination object. A path the job's folder listing says is
   absent is written without an existence probe and without a readback: the
   upload protocol confirms each 1 MiB slice, and step 4 re-checks the whole
   object set (one listing per folder) before committing. A destination that
   cannot report sizes still gets the full readback.
3. Writes the photo's edit document under a new revision path when its portable
   state changed.
4. Publishes a new manifest commit only after the manifest's originals are on
   the destination at the expected size and every edit document verifies, with
   the previous commit as parent. The check is one listing per folder, not one
   request per photo. Edit documents are not downloaded again when the sync can
   vouch for them: it hashed the exact bytes it wrote, or the photo's committed
   binding is unchanged and its document is still in the listing. On a
   thousand-photo album the old readback (a folder listing plus a download per
   document) left the bar at 100 % for many minutes after the upload had
   finished. Only documents with no vouched hash are read back and validated.
5. Records the verified token/revision in the durable ledger and sets each
   photo's fallback to the destination document URI. When the SD source is
   gone, rendering, previews, merge and export read the fallback.

A photo whose original cannot be read from anywhere (no local file and no
verified copy in any album) does **not** fail the album: it is skipped, the
other photos sync and publish as usual, the name is reported back in the
result (`skipped`), and the record keeps it in `unreadable` so the grid and the
loupe draw its cloud **red** across restarts. A later sync that can read the
file clears the mark, and the file is then uploaded normally.

The album dot is derived from the persisted ledger and the album's portable
fingerprint:

| Dot | Meaning |
|---|---|
| Grey | no sync started / no destination configured |
| Orange | copying, verifying, unsynced edit, queued work, failure, conflict, paused, or destination unavailable |
| Green | every original, edit document and the manifest commit verified; destination available; fingerprint unchanged |

Any rating, develop, mask, metadata or membership change makes the album orange
on the next command. It is green again only after a successful verified sync.
`destination.release` is blocked unless the album is green and the destination
is reachable; it removes app-managed `Originals/` copies only. Deleting SD-card
files is a separate destructive action and is **not** enabled.

## Commands

| Command | Purpose |
|---|---|
| `destination.configure` | bind an album to `{kind, root, path}`; keeps the UUID and ledger when unchanged |
| `destination.status` | persisted dot, label, progress, revisions, availability, error |
| `destination.refresh` | ask the destination whether it is reachable (separate from green) |
| `destination.sync` | verified copy and manifest commit (`resume: true` clears a per-album pause) |
| `destination.pause` | persist a per-album pause/resume (`{id, paused}`); auto-sync and the queue skip a paused album |
| `destination.release` | gated removal of app-managed copies |
| `destination.discover` | list album manifests below a root |
| `destination.addExisting` | restore an album, its edits and photo list from a destination by `albumId` |

## Source resolution

`Photo.fallback` (catalog format v14) is the verified destination source. The
media layer, preview loader, merge and export read it when the primary source is
known to be offline; `Missing Photos` reports a photo only when **both** its
source and fallback are gone. This is what makes an ejected SD card continue to
work without rewriting the catalog's source paths.

A render (grid tile, loupe, variant) always tries the photo's local original
first and keeps the destination copy as its fallback; the copy is read only
after the local read actually fails. An Android `content://` original is tried
first even when the existence cache says it is gone: opening a missing document
fails at once, and a stale or wrong answer (a provider that failed one check, a
document that came back) must never make a render read the NAS while the file is
on the device. A filesystem original that is known to be missing goes straight
to the destination copy, so every thumbnail does not re-open a sleeping network
share. A failed existence check is *unknown*, never "missing"; the last known
answer is kept until a check succeeds.

`Photo.fallback` is only a hint: with the originals deleted from the device the
render reads the verified copy, and when the local file is back the next render
uses it again without a resync.

## Android

The Java bridge resolves a relative path below the persisted destination tree one
display-name component at a time (`destList`, `destRead`, `destWrite`,
`destExists`, `destUri`, `destHash`). Rust's `SafDestinationIo` streams writes
through an app-private temp file; reads materialize a temp file and delete it
when the reader is dropped. The toolbar adds **Sync Album** (picks the
destination root, creates a safe album folder and syncs the open album) and
**Add Album from Destination** (discovers `album.json` files and offers them).

## UGREENlink probe

`crates/ugreen` contains the UGOS client (HTTPS through `ureq`/rustls) and a local probe:

```text
LIGHTCRAFT_UGREEN_ALIAS=myalias \
LIGHTCRAFT_UGREEN_USER=probe \
LIGHTCRAFT_UGREEN_PASS=... \
LIGHTCRAFT_UGREEN_PATH=/PhotoBackup \
cargo run -p lightcraft-ugreen --bin ugreen-probe
```

Run it from an interactive PowerShell/terminal: missing values are prompted for
and the password/OTP are hidden. For scripts, set `LIGHTCRAFT_UGREEN_URL`
instead of the alias and `LIGHTCRAFT_UGREEN_OTP=123456` when OTP is required. The probe
logs in, checks the session, lists the folder, uploads and downloads a small
test file, verifies SHA-256 and trashes it. Its final JSON report contains no
password, token, session id or RSA key. A live run passed against a UGREEN NAS over
the public relay (`gamilnas.aar4.ug.link`), including a standard user writing to a
shared folder.

### Android

On Android, open **UGREEN → UGREEN Settings** at the end of the top menu bar.
**Sync to UGREEN**, **Retry sync** and **Pause all** are in the same menu.
The progress strip stays visible during sync.

- UGREENlink ID or direct URL, UGOS username, password (hidden), OTP.
- On success it stores only the keepalive session, AES-GCM encrypted with a key in
  Android Keystore; the password is cleared and never persisted.
- The session is restored on the next launch without asking for the password again.
- Choose the shared destination folder from the discovered roots, then **Sync to
  UGREEN** creates `<folder>/<album name>` on the NAS, configures the album and runs
  the same verified sync.
- **Sync edits automatically** is on by default in UGREEN Settings. After an edit,
  rating, flag, metadata change or import, the app waits 5 seconds of quiet, then
  syncs the stale album on a worker thread. An album whose last error was
  retryable (network, TLS, read/write, checksum) is retried automatically;
  identity, configuration, authentication, permission, disk-space and conflict
  errors wait for the user and keep the dot orange.
  Metered-network detection is not implemented yet.
- `Photo.fallback` for those albums is a `ugreen://<alias>/<absolute NAS path>` source;
  the image loader, availability probe, merge and export read it when the SD card is
  gone. This is outside-LAN access through UGREENlink, with no LAN URL or WebDAV.

The manifest now requests `android.permission.INTERNET`.

## Known limits in this build

- UGREEN connect and sync run on worker threads. The detached `DestinationJob` copies and
  verifies without touching the session; the UI applies the result and persists the fallback
  ops. A sync already running refuses a second one. Automatic sync uses a 5-second
  catalog-revision debounce and skips albums whose ledger error is permanent.
- Each synced photo also writes a small **unedited** JPEG (`thumbnails/`, long edge 512,
  ~30-60 KB). When the original is not on this device, the grid reads that image
  instead of the whole original and renders the current edits on top of it; it is
  cached in the app's private preview cache (`thumbs/`), never in the user's
  folders. Opening a photo reads the original. An album synced before this change
  has no thumbnails and falls back to the original per tile.
- The grid and the loupe file name carry a **device icon** while the photo's own
  file is on this device and a **cloud icon** when a verified destination copy
  exists (both at once when the file is local and synced). While a sync worker is
  actually processing a photo (reading, uploading, verifying it — not while it
  waits in the queue) that photo's cloud is drawn **orange**. A photo whose
  original could not be read on the last sync keeps a **red** cloud until a sync
  reads it again; the album itself stays synced and the error is listed in the
  notices.
- UGREENlink uploads are sliced at 1 MiB using the protocol's `begin_size` /
  `current_size` resume fields. The relay closes a single request that grows past
  roughly 1–1.5 MiB from a slow uplink; a 19.6 MB RW2 syncs and verifies in about
  2–3 minutes on the tablet.
- Different photos upload four at a time; slices within one photo stay ordered. On
  the tablet this measured 0.17 MiB/s with one worker vs 0.44 MiB/s with four.
  Destination photo IDs derive from the album UUID and catalog photo id, so a
  retry after a failed publish reuses the already-uploaded originals and edits
  (`write_verified` hashes an existing object instead of re-uploading it).
- Each running album gets a fair share (`workers / albums`) of the shared upload
  pool, so a large album cannot starve a small one: a one-photo album finished and
  verified while a 2.1 GB album kept uploading with two workers.
- A failed album job is retried in the worker itself, not only in the UI: the first
  retry waits 1 s, then 2 s, 3 s… capped at 30 s, up to 1000 attempts. The counter
  resets whenever the job makes progress, so an overnight sync keeps recovering
  from disconnects. A per-album pause also stops the retry loop; pressing Sync on
  that album starts a fresh job.
  Identity, destination, configuration, authentication, permission, disk-space and
  concurrent-manifest errors are permanent and wait for the user.
- Requests time out after 15 s to connect, 60 s without a read or write, and 120 s
  per request, so a dead relay path fails into that retry loop in about a minute
  instead of hanging for ten minutes on a half-open TCP connection.
- The Android sync strip shows a live upload rate (`↑ MB/s`) next to the progress
  bar. It measures successful 1 MiB slices, so it falls to 0 while the readback
  SHA-256 verification is downloading the files.
- The relay occasionally closes a large verification download without a TLS
  `close_notify`; downloads now stream into a buffer and resume the remaining
  bytes with an HTTP `Range` request (falling back to a full retry if the server
  ignores Range). Pre-upload handshakes are also retried four times.
- An album's folder is always derived from the shared base and its **current**
  name. A renamed or recreated album gets its own folder instead of reusing the
  old album's `album.json` (which would fail the identity check).
- A running sync owns an Android `dataSync` foreground service with a partial wake
  lock and a high-performance Wi-Fi lock, plus an ongoing notification with the
  album, progress and upload rate. The sync therefore continues with the screen
  locked or the app in the background. The service stops when the last worker
  finishes. A process kill still loses the in-memory result (retry reuses the
  uploaded objects); Android 15 caps `dataSync` foreground services at six hours
  per day.
- Several albums can sync at once (1–4, default 2). A single **shared** upload
  pool (1–16 workers, default 4) caps concurrent photos across all albums; extra
  albums wait in the queue. Both values persist with the UGREENlink session and
  are in the UGREEN settings.
- **Pause sync** in an album's *Destination* menu stops **that album only**, and the
  flag is persisted in its ledger, so it stays paused across restarts until the user
  presses **Sync** (or **Resume sync**) on that album. Automatic sync and the queue
  skip a paused album, and a running job stops before its next photo (releasing that
  job's hold on the wake/Wi-Fi locks). A pause also stops that album's retry loop.
  A newly added album is not synced until the user presses Sync on it.
  **Pause all** (sync strip and UGREEN settings) is only a shortcut that calls the
  same per-album pause for every album. There is **no Sync All** and no session-wide
  pause: each album is started individually, and resuming one album never resumes
  another. The queue and active jobs are in memory, so a process restart starts
  fresh (paused albums stay paused).
- Deleting an album drops its destination binding and pause from
  `destinations.json`, but never deletes anything on the destination: the remote
  folder and its manifest stay until the user removes them.
- The Android destination readback path is capped at 512 MiB per stream (the
  same materialization cap as source reads); a larger video cannot sync yet.
- An interrupted write leaves a partial object at an immutable path; the next
  sync removes and rewrites it. A backend that cannot delete refuses instead of
  overwriting silently.
- A crash between the first commit and `album.json` is recovered by adopting
  the single orphan root as the parent. Genuine concurrent forks are reported
  as conflicts, never resolved by choosing a writer.
- The 1k/10k/50k-photo and real NAS/cellular benchmarks in the plan's acceptance
  matrix require hardware and data that this change does not claim to have run.

## Tests

- `crates/catalog/src/destination/tests.rs`: path traversal, future schema,
  checksum mismatch, immutable commits, forks, release gating, ledger
  serialization.
- `crates/engine/src/destinations/tests.rs`: green only after verification, any
  edit turns orange, corrupt readback never green, fresh-install restore by
  album UUID, reopening a library keeps the ledger and binding, and a local host
  refusing a UGREENlink album.
- `crates/engine/src/tests_import.rs`: destination fallback keeps a photo out
  of `Missing Photos`; Android `content://` probe regression.
- `a_v14_library_keeps_every_format_field`: `Photo.fallback` and
  `Op::SetFallback` round-trip.
