# Destination-backed albums implementation

Spec: C:/Users/sagig/Downloads/LightCraft_NAS_Plan_v2.md
Branch: feat/destination-backed-albums; baseline 0fad75ccf.

## Architecture and decisions
- Extend catalog with portable format/sync policy; engine integrates catalog journal, commands and status; Android provides SAF streams and worker dispatch. Existing bounded render caches remain in use.
- Stable UUIDs are separate from device-local numeric catalog IDs. Serialized edit documents use the real Photo/develop representation, with source references and local identities scrubbed.
- SAF has no conditional atomic replace: publish immutable hash-named revision records with parent tokens, retain prior revisions, detect divergent heads. album.json bootstraps discovery; later commits are in commits/. No destructive destination operations.
- UGREENlink is explicitly unsupported until actual NAS/OTP/mobile-network/streaming tests pass. No WebDAV or protocol fallback. ug-file is MIT TypeScript, not an Android Rust implementation.
- Existing plan/ local guidance and per-crate READMEs are absent. Follow AGENTS.md and current APIs.

## Tasks and shared interfaces
1. Portable format, strict validation, immutable commit storage, verified streaming copy, persisted sync ledger. Tests: malicious paths/schema, corrupt readback, interrupted commit, retry, forks, safe release.
2. Engine binding/journal and commands. Consume portable manifests and ledger; expose status to UI and worker jobs. Tests: edits immediately invalidate green, restore UUID mapping without originals, pending edits survive reopen, stale worker completion cannot clear edits.
3. Android SAF adapter and import/discovery/sync controls. Consume engine jobs; streams stay off UI thread, grants/source overlap checked, NAS gated. Compile Android Rust and Java; provider tests if hardware available.
4. Status dots beside album names/header, details and conflict controls; documentation and acceptance matrix. Run focused tests, cargo xtask ci, UI snapshot, fresh-context final review.

## Verification limits
Physical SD disconnect/reconnect, NAS cellular/OTP and 1k/10k/50k real RAW benchmarks require hardware/data. Do not claim these passed from synthetic tests.

## Progress
- Audited existing SAF import, media callbacks, catalog durable journal and UI.
- Baseline Android contract tests started.
- Catalog: portable album manifest/edit documents, immutable content-addressed commits, verified
  readback, path traversal/schema/checksum/conflict tests. Catalog format v14 adds
  `Photo.fallback` + `Op::SetFallback`.
- Engine: `destinations.json` ledger and bindings, fingerprint invalidation, `destination.*`
  commands, source fallback in media/preview/merge/export, Missing Photos checks both sources.
- Tests: green only after verification; edit turns orange; corrupt readback never green; fresh
  install restores by album UUID; ledger/binding survive reopen; UGREENlink refused; fallback
  missing regression.
- Android: SAF destination backend (`destList/read/write/exists/uri/hash`), Sync Album and Add
  Album from Destination toolbar flows. Rust Android target and the MobileSAM release APK build.
- UI: grey/orange/green dot beside every album name and in the album grid header, hover label,
  album menu with sync/refresh/release.
- Docs: `docs/destinations.md`. Remaining: UGREENlink proof of concept, background Android sync,
  destination thumbnails, real hardware/data acceptance runs.
- UGREENlink: added the pure-Rust `lightcraft-ugreen` client (UGOS RSA login, OTP, keepalive
  session, list, three-step upload, download, trash) and `ugreen-probe`. A live probe passed over
  the public relay, including a standard user writing to a shared folder.
- Android: INTERNET permission; Keystore-backed keepalive session; UGREEN Settings dialog;
  `UgreenLinkIo` storage backend; `Sync to UGREEN`; `ugreen://` routing in the file loader,
  availability probe, merge and export. UGREEN connect and sync run on worker threads via the
  detached `DestinationJob`; auto-sync debounces catalog changes by 5 s and leaves error/conflict
  albums for manual retry. Remaining: metered-network policy, NAS thumbnails and the
  tablet/acceptance runs.
