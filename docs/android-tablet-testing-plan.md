# Android tablet GUI automated testing plan

Goal: catch tablet input bugs — mouse-vs-finger scrolling differences, typing/IME,
long-press menus, pinch/rotation — automatically, headless, in the background on
every merge to `develop` and at other sensible timings. No emulator window ever
appears in CI.

Status: plan only; no repo changes yet. Surveyed 2026-12-19 (commit on clean `main`).

## Facts established by inspection

- The Android GUI is Rust/egui over JNI in a `NativeActivity`
  (`apps/lightcraft-android`, `android/app`). Touch handling lives in
  `apps/lightcraft-android/src/app.rs`: `egui::Event::Touch` handler (~line 1751),
  `touch_ui = true` (~line 515), IME/repaint logic (~line 1738), long-press edit
  menu (~lines 1569–1576). Mouse and touch take **distinct egui event paths**
  (`PointerButton`/wheel vs `Event::Touch`) — this is the structural source of
  the bug class we want to trap.
- `android/app/build.gradle.kts` line 12: `abiFilters += providers.gradleProperty("androidAbi").getOrElse("arm64-v8a")`
  → CI can build an x86_64 emulator APK with `-PandroidAbi=x86_64`, no Gradle edit.
- `android/app/src/{lite,mobilesam,sam3}/jniLibs` contain **only arm64-v8a**. The
  x86_64 `.so` must be compiled on CI (target `x86_64-linux-android`) before
  emulator tests. No prebuilt x86_64 exists.
- `android/app/build.gradle.kts` has **no test dependencies / androidTest runner**;
  none of the 16 workflow files has a test job. Everything below is net-new.
- Headless input simulation already has a working pattern in-repo:
  `crates/ui-egui/tests/it/` (egui_kittest 0.37):
  `Harness::builder().with_size(vec2(...)).with_context_setup(...)`,
  `.allow_missing_glyphs()`, `h.run_steps(n)`,
  `h.state_mut().run("dialog.export", json)`, accesskit `Queryable`/`node.focus()`.
  See `export_dropdown_keys.rs` for the canonical input/keyboard simulation.
- GitHub-hosted `ubuntu-latest` runners expose `/dev/kvm`, so a headless x86_64
  emulator runs at full speed there.
- **`develop` does not exist** on origin (checked: no local or remote branch).
  Trigger design includes an explicit decision point below.

## Test strategy: two layers

### Layer 1 — egui_kittest headless input simulation (fast gate)

Runs on the host, no emulator, seconds per test. Lives in
`crates/ui-egui/tests/it/` following the one-binary-per-crate `tests/it/main.rs`
convention (AGENTS.md rule 32). This is where the *logic* divergence between the
mouse path and the touch path gets caught: same action, both event paths, asserted
to produce equivalent state.

New test modules (each earns its place per rule 27):

1. `scroll_parity.rs` — for every `ScrollArea` in the shared UI (library grid,
   toolbar strip at `app.rs:2115`): scroll by wheel event, then by synthetic touch
   drag; assert the *relation* "same logical scroll → same clamped offset",
   fling-vs-drag stopping rules, and edge rubber-band behavior. Assert relations,
   not pixel-exact offsets (rule 28).
2. `touch_gestures_android.rs` — drive the `Event::Touch` phase machine
   (`Down`/`Move`/`Up`/`Cancel`, the `touches` counter, `gesture.move_to`) against
   the viewer: single-finger pan, long-press → edit menu (the logic at
   `app.rs:1569–1576`), two-finger tap, cancel-mid-gesture. Complements the pure
   unit tests already in `apps/lightcraft-android/src/gestures.rs`.
3. `typing.rs` — focus a text field (accesskit `node.focus()`), inject key
   sequences incl. IME-style commits (`Event::Text`), backspace, and
   focus-retention across repaints; mirrors `export_dropdown_keys.rs` patterns.

These join the existing CI test shards (`xtask/src/ci.rs` already runs
`TEST_TARGETS = ["--lib", "--bins", "--tests"]`), so **no workflow change is
needed for Layer 1** beyond whatever makes the ui-egui shard visible in the gate.

### Layer 2 — instrumented Espresso/UiAutomator on headless x86_64 emulator (real input stack)

Catches what kittest cannot: the actual Android `MotionEvent` → JNI → egui
translation, insets, rotation, soft-keyboard behavior, and whether the app even
survives a cold start on an emulator.

- Sources: `android/app/src/androidTest/java/...` (new). Add
  `androidx.test:runner`, `androidx.test.espresso`, `androidx.test.uiautomator`
  to `build.gradle.kts` (`androidTestImplementation`).
- Run task: `connectedLiteDebugAndroidTest` (Lite flavor — fastest, no AI weights)
  with `-PandroidAbi=x86_64`, API 35 emulator on `ubuntu-latest`.
- Emulator config: headless AVD, `-no-window -no-audio -gpu swiftshader_indirect`,
  snapshot-save for fast reuse between steps. KVM available → near-native speed.
- Touch injection via UiAutomator `GestureDescription` (real `MotionEvent`s hit
  the native path, unlike kittest). Since egui renders into one SurfaceView,
  Java-side assertions are: app-process-alive (no native crash), screenshot
  pixel/region checks (e.g. library grid scrolled N rows), and any small JVM
  bridge the app exposes for test state. Where no bridge exists, prefer screenshot
  relation checks over adding production code paths.
- Typing tests use Espresso `UiDevice`/ADB key events through the real IME path,
  covering the soft-keyboard open/close + repaint logic (`ime_wanted`, ~`app.rs:1738`).

## CI trigger design

| Trigger | What runs | Where |
|---|---|---|
| PR to main / merge queue | Layer 1 (kittest) | existing CI gate (`ci.yml` via shared `gate.yml`) — no new workflow |
| Push to `develop` + merges into it | Layer 1 + Layer 2 smoke (emulator boot, app launch, one scroll, one type) | new job in `android-ci.yml` or a dedicated `android-gui-tests.yml` |
| Nightly, 04:00 UTC cron + dispatch | full Layer 2 (scroll parity matrix, typing suite, gesture fuzz with random input), longer soak | extend `nightly.yml` pattern (guarded by `github.repository == 'storytold/lightcraft'`, main-branch checks) |
| Manual `workflow_dispatch` | anything, on demand | same dispatch inputs as nightly |

**Decision point — `develop` branch.** It does not exist. Options:

- **A (default): create `develop` from `main` when this lands.** Then the
  merge-to-develop trigger is real. Until then the "every merge" guarantee rides on
  the main PR gate + main push.
- B: skip `develop`; wire triggers to `main` pushes/PRs only.
- C: use an existing long-lived integration branch if one appears later.

Default is A; nothing blocks on it (Layer 1 works either way).

**Decision point — x86_64 `.so` build.** The repo's jniLibs carry only arm64.
The new job must `cargo build -p lightcraft-android --target x86_64-linux-android`
(or the existing native build step retargeted) into the lite flavor's jniLibs before
`assembleLiteDebug`. This is additive; arm64 release flow in `android-ci.yml`
untouched.

## Headless runner configuration (the "no window" requirement)

- `actions/runner` ubuntu-latest: KVM enabled (`/dev/kvm`), so run the emulator
  natively headless: `emulator -avd lc35 -no-window -no-audio -no-boot-anim
  -gpu swiftshader_indirect -wipe-data`.
- Wait for boot with `adb wait-for-device` +
  `sys.boot_completed=1` poll (bounded timeout, per rule 28 — fail fast, not hang).
- Cache: Gradle (~/.gradle), cargo registry + target (sccache/ccache), and the AVD
  snapshot after first boot.
- On failure: upload `adb logcat`, emulator screenshots, and the kittest/CI report
  (`target/ci/report.json` + `summary.md` pattern from `xtask/src/ci.rs`).

## Bug-tracking checklist (what these tests must catch)

Each row maps a suspected tablet bug class → the test that traps it. Checked as
tests land; each test asserts a *relation* (rule 28), never exact timings/values.

- [ ] Wheel scroll vs finger-drag scroll: same logical gesture on library grid and
      toolbar ScrollArea → equivalent clamped offsets, same direction semantics
      (natural vs inverted scrolling consistency between the two paths).
- [ ] Touch phase machine: `Down`/`Move`/`Up`/`Cancel` sequences, multi-touch counter
      drift, `Up` after app-backgrounding mid-drag does not leave a stuck gesture.
- [ ] Long-press threshold + cancel-on-move for the edit menu (`app.rs:1569–1576`).
- [ ] Two-finger tap menu does not also fire the single-tap handler (touch_ui path).
- [ ] Typing: characters committed through the soft IME land in the focused field;
      backspace/delete work; focus survives a repaint triggered by `ime_wanted`.
- [ ] Text field editing while a scroll fling is in flight (concurrent event paths).
- [ ] Rotation and insets: scroll offsets and hit-test coordinates correct after
      configuration change (emulator Layer 2 only).
- [ ] Scroll while keyboard is open: content not clipped by inset mismatch.
- [ ] Stylus pressure / palm rejection — **not automatable headless**; stays in
      `docs/android-parity.md` manual-validation list.

## Rollout phases

- [ ] 1. Decision on `develop` (A/B/C above); confirm no blocking objections.
- [ ] 2. Layer 1: kittest modules `scroll_parity.rs`, `touch_gestures_android.rs`,
       `typing.rs` wired into existing test shards. (No workflow change needed.)
- [ ] 3. Gradle androidTest deps + x86_64 build step; headless emulator smoke job
       (boot → launch → screenshot) on push to develop/main.
- [ ] 4. Layer 2 scroll parity matrix + typing suite on develop merges.
- [ ] 5. Nightly deep suite + gesture fuzz; bug-tracking checklist rows ticked as
       covered.

## Repo-convention compliance

- AGENTS.md rule 17: CI/workflow changes go in their own PR (step 3+ is one such PR;
  Layer 1 tests ride the normal UI PR).
- Rules 27–32: every test above names the bug class it traps; assertions are
  relations; integration tests use the `tests/it/main.rs` one-binary convention.
- `docs/android-parity.md` remains the source of truth for what is
  device-validated vs merely CI-covered; this plan's checklist rows feed it.
