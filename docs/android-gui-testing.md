# Testing the Android GUI

Every APK we hand over is preceded by the same short, scripted run (on a build of the same code,
with the automation channel compiled in), and the APK itself gets the raw-input and hand checks
below. The deeper panel sweep runs before a build that touches the shell, panels, touch or text.
The two bugs that keep coming back (Edit sliders, Backspace) get an exact procedure here, so
"fixed" is a measurement rather than an impression.

The rule from [android-architecture.md](android-architecture.md) still holds: **no device, no
pass** — an unreachable tablet or a missing emulator records the run as *unverified*, never as
green.

## 1. The four layers, and what each one can prove

| Layer | What it is | Proves | Cannot see |
|---|---|---|---|
| **A. Rust headless** | `crates/ui-egui` tests on `Headless` / `HeadlessView`; `cargo test -p lightcraft-ui-egui` | panel logic, layout, widget ids, dialogs, slider maths, text editing *inside egui* | Android host, real finger, real keyboard, SAF, GPU surface |
| **B. Control channel** | the app's loopback JSON-lines server (`feature = "control"`), reached through `adb forward` | the real APK's real panels, addressed by **widget id**; state read-back; screenshots | finger physics and IME delivery (it injects egui events, not OS input) |
| **C. Raw input** | `adb shell input tap / swipe / keyevent` | the Android touch + keyboard pipeline: slop, long press, one finger per swipe | widget identity (screen coordinates only), multi-touch |
| **D. Eyes on the tablet** | screenshots + the device in hand | colour, cloud badges, NAS speed, AI masks, how a drag *feels* | — |

The current two bugs live in the Android host (layer 2 of the app: touch translation in
`apps/lightcraft-android/src/app.rs`, keyboard delivery in `ImeView.java` + `android_ime`), so
layer C is the only one that can prove them fixed. Layers A and B make sure we do not break the
other 90 % while chasing them.

## 2. One-time setup

### 2.1 adb

`adb` is installed but not on `PATH`:

```powershell
$env:ANDROID_HOME = "$env:LOCALAPPDATA\Android\Sdk"
$env:PATH = "$env:ANDROID_HOME\platform-tools;$env:PATH"
adb devices -l
```

### 2.2 The virtual tablet (recommended home of the scripted suite)

The SDK here has `platform-tools`, the NDK and platforms, but **no emulator and no system image**,
and the shipped APK is **arm64 only** (QNN/Hexagon), which an x86_64 AVD cannot run. So the
emulator lane uses a **Lite x86_64 build of the same code** (`-Edition Lite -Abi x86_64`); the
`x86_64-linux-android` Rust target and a working hypervisor are already present, so this is a
download, not a port.

```powershell
$sdk = "$env:LOCALAPPDATA\Android\Sdk"
# command-line tools (the only piece missing today)
Invoke-WebRequest "https://dl.google.com/android/repository/commandlinetools-win-11076708_latest.zip" -OutFile "$env:TEMP\clt.zip"
Expand-Archive "$env:TEMP\clt.zip" "$sdk\cmdline-tools" -Force
Move-Item "$sdk\cmdline-tools\cmdline-tools" "$sdk\cmdline-tools\latest" -Force
$sm = "$sdk\cmdline-tools\latest\bin\sdkmanager.bat"
("y`n" * 20) | & $sm --licenses | Out-Null
& $sm --install "emulator" "platform-tools" "system-images;android-35;default;x86_64"
# the AVD: a 10.95" tablet (2560x1600, 320 dpi); any tablet profile will do, list them with
# avdmanager list device
& "$sdk\cmdline-tools\latest\bin\avdmanager.bat" create avd -n lc-tablet `
    -k "system-images;android-35;default;x86_64" -d pixel_tablet
```

Boot it from a second shell (or `-Background` once `gui.ps1` grows that switch):

```powershell
& "$sdk\emulator\emulator.exe" -avd lc-tablet -no-snapshot -no-audio -no-boot-anim `
    -gpu host -memory 4096
```

Then pin the device down so coordinates and screenshots are stable:

```powershell
adb shell wm size 2560x1600     # `wm size reset` undoes it
adb shell wm density 320
adb shell settings put system accelerometer_rotation 0
adb shell settings put system user_rotation 0
adb shell settings put global window_animation_scale 0
adb shell settings put global transition_animation_scale 0
adb shell settings put global animator_duration_scale 0
adb shell svc power stayon true
```

Sanity checks before trusting the lane (all of these were true on the first boot here, 2026-12-20):

- `adb shell getprop sys.boot_completed` returns `1`.
- `-no-window -gpu host` draws (the compositor reports the host's GPU through the emulator's
  Vulkan/GLES translator), and `adb shell screencap -p` gives a real picture, not a black frame.
  A black window means wgpu found no Vulkan; retry with `-gpu swiftshader_indirect` and say so.
- `adb shell ime list -s` shows `com.android.inputmethod.latin` (the AOSP keyboard §4.4 needs).
- **The emulator cannot test MobileSAM** (no Hexagon HTP, wrong ABI). That stays on the tablet.

What the first run also showed, and `gui.ps1` now handles for you:

- The first launch sits behind the system *"Allow LightCraft to send you notifications?"* dialog
  and the app never draws. `adb shell pm grant com.lightcraft.android
  android.permission.POST_NOTIFICATIONS` (the script's `Grant-Permissions`) clears it.
- A fresh install opens on the Welcome card, and this image adds a *"library could not be
  locked"* notice: an app on the emulator cannot `flock` its `catalog.lock` (the adb shell can,
  the sandboxed app cannot), so the library opens unprotected. Harmless for tests — the script
  dismisses Welcome and every notice (`button:welcomeSkip`, `button:noticeOk`).
- The emulator starts empty. Import fixtures once (the AVD keeps them between runs):

  ```powershell
  .\android\test\fixtures.ps1 -Serial emulator-5554
  # then, in the app: Open Folder -> Pictures -> lc-fixtures -> USE THIS FOLDER -> ALLOW
  ```

  The app scans the folder and the grid fills. `gui.ps1` also needs the app in the grid, which is
  what its first checks do.

### 2.3 The real tablet over Wi-Fi

Tablet: Settings → Developer options → Wireless debugging → *Pair device with pairing code*.

```powershell
adb pair 192.168.1.241:<pair-port>      # the code shown on the tablet, typed here
adb connect 192.168.1.241:5555
adb devices -l
adb forward tcp:7980 tcp:7980           # redo after every reconnect/reboot
```

Also once: keep the screen awake for tests (`svc power stayon true`), and put the tablet on the
same fixed orientation you expect (landscape, usually).

### 2.4 Builds: the two-APK rule

The shipped APK must never contain the control server (it is an unauthenticated loopback port), so
we build two artefacts from one tree:

```powershell
# 1. automation build — control channel on, NOT served
.\android\build.ps1 -Edition Lite      -Abi x86_64  -Control                     # emulator
.\android\build.ps1 -Edition MobileSAM -Abi arm64-v8a -Control -SkipNative       # tablet, if needed

# 2. the APK we hand over — control channel off
.\android\build.ps1 -Edition MobileSAM -Abi arm64-v8a -SkipNative
```

`-Control` builds are named `dist/Lightcraft-<edition>-test.apk` and are never copied to the
served file. Installing a `-test` APK over the release APK (same `applicationId`, same signing
key) keeps the app's data, so library, albums and sync state carry over.

## 3. Running the suite

```powershell
# the harness checks itself with no device behind it (mock control server)
.\android\test\gui.ps1 -SelfTest

# basic suite on the emulator (control build installed)
.\android\test\gui.ps1 -Suite Smoke -Target Emulator

# panels sweep
.\android\test\gui.ps1 -Suite Panels -Target Emulator

# raw touch + keyboard on the tablet (needs the control build: it takes the widget rects from it)
.\android\test\gui.ps1 -Suite Touch -Target Tablet -Serial 192.168.1.241:5555

# everything, one report
.\android\test\gui.ps1 -Suite All

# the build we actually hand over: the control channel must stay closed
.\android\test\gui.ps1 -Target Tablet -NoInstall -ExpectNoControl
```

Each run writes `android\dist\gui-runs\<yyyyMMdd-HHmmss>-<suite>\`:

```
report.md          one line per check: PASS / FAIL / SKIP, duration, first error
control.log        every request and reply (no credentials: the channel has none)
logcat.txt         logcat captured from before launch to the end of the run
NN-<check>.png     screenshot after each visual check (and always on failure)
```

Exit code `0` only when every non-skipped check passed; the release step in §6 keys off it.

## 4. Test catalogue

> Rows marked **script** run in `gui.ps1`; the rest are done with the device in hand. The release
> gate (§6) names which of them block a hand-over.

### 4.1 Basic — every APK (blocking, ~8 minutes, scripted apart from B12)

| # | Check | How | Pass |
|---|---|---|---|
| B1 | Installs and starts | `adb install -r`, `am start -n com.lightcraft.android/.MainActivity` | process alive after 10 s |
| B2 | Host bar and insets | screenshot, `ui.widgets` | library starts **below** the host bar; no control under the status bar |
| B3 | Library drawn | `ui.widgets {"filter":"thumb:"}` | ≥ 1 cell with a sane rect |
| B4 | Tap opens Detail | `ui.clickWidget` first `thumb:<id>` | `inspect.view == "detail"`, `loupe.photo == id` |
| B5 | Back to the grid | `ui.set {"view":"grid"}` | view is grid, no dialog left open |
| B6 | Sidebar selects an album | click `source:album:<id>` | active album changes, grid filter follows |
| B7 | Presets apply on tap | click a `presetGroup:` / preset row | `develop.get` changes, no dialog |
| B8 | Slider follows the pointer | drag `sliderThumb:<control>` to 72 % of its track | `develop.controls` value lands there (±15 % of range) |
| B9 | Slider track tap jumps once | click `slider:<control>` at 0.75 | value lands near 75 %, not near the old value, not double-moved |
| B10 | Text field edits | dialog text field: type `abcdef`, 6 × `ui.key Backspace` | one character removed per press, field ends empty |
| B11 | Dialogs open and close | `dialog.newAlbum` / `dialog.rename` / `dialog.captureTime`, then `ui.dialog.cancel` (scripted); one New Album committed by hand in the same pass | dialog gone each time; the committed album exists |
| B12 | Sync badge states | screenshot of the album row before / during / after a sync | none → orange → green; no arrow while idle |
| B13 | No crash, no ANR | `pidof`, `logcat` from the start of the run | no `FATAL EXCEPTION`, no `signal 11`, no ANR, idle `perf.fps` > 20 |
| B14 | Screenshots archived | always | run folder complete (§3) |

### 4.2 Panels — before a feature release (~25 minutes)

Work down the panels with the device in hand; every row is one tap plus one assertion on
`ui.inspect` / `develop.*` where the build has the automation channel, and on the screenshot
where it does not.

| Panel | Checks |
|---|---|
| Grid | 30 pt swipe scrolls without opening a photo; tap opens; checkbox tap toggles selection only; grid-size slider changes columns; scrollbar drags; empty album says so |
| Sidebar | album / folder / keyword rows select; drag scrolls the list (not a row activation); section chevrons collapse and stay collapsed after restart; width drag handle moves the split; cloud badge per album matches §4.5 |
| Presets | tap applies; drag over the list scrolls and applies *nothing*; group headers open/close; favourites star |
| Edit (right) | every section header opens/closes once per tap; each slider: drag follows, track tap jumps once, dragging a slider never scrolls the panel; value field: tap, type, Enter commits, Escape reverts; reset arrow restores the default; histogram and clipping toggle |
| Crop / Masking | tool enters and leaves; handles drag; aspect presets; mask list add/rename/delete; brush strokes with one finger only |
| Detail (loupe) | spinner until the render lands, then the image; double tap zooms, drag pans, swipe changes photo at Fit; filmstrip tap changes photo; filename overlay; Before/After |
| Dialogs | primary/secondary buttons; Escape / Back closes; checkbox rows; tabs; long lists scroll inside the dialog only |
| Settings | pages switch; text fields accept edits (§4.4); sliders (`settings:…`) follow; import/export destination rows |
| Import / Export | folder picker opens and returns; progress cancels; export writes and the row reports it |
| Keywords / metadata | chips add and remove; completion list taps; keyword filter narrows the grid |

### 4.3 Touch physics (raw input, layer C)

Thresholds the host actually implements (`app.rs`): **tap slop 12 pt**, **long press 0.55 s with
≤ 6 pt drift**, **two-finger tap < 0.4 s**. A press that travels past the slop is a scroll, never
an activation.

| Gesture | Command shape | Must happen |
|---|---|---|
| Tap a thumb | `input tap x y` | photo opens |
| 5 pt jitter then lift | `input swipe x y x+5 y 120` | still a tap (opens) |
| 30 pt swipe on the grid | `input swipe x y x y-30 250` | scrolls, opens nothing |
| Hold 0.8 s on a thumb | `input swipe x y x y 800` | context menu opens, photo does not |
| Hold 0.8 s on a slider | same, on the thumb | **no menu**; the slider keeps the finger |
| Drag a slider | `input swipe thumbX thumbY x2 y 900` | value follows, panel does not scroll |
| Drag empty panel background | vertical swipe > 10 pt | panel scrolls, no slider changes |
| Start a vertical drag on Exposure | swipe up along the slider row | panel scrolls and Exposure stays unchanged |
| Swipe left then right across the canvas margin | two quick swipes while at Fit | next photo then original photo, still at Fit |
| Tap File, dismiss, then tap UGREEN | raw taps on the first and last titles | both menus open, UGREEN lists sync, retry, pause and settings |
| Double tap a curve point | `input tap x y; sleep 0.25; input tap x y` | the point is deleted, no context menu |
| Two-finger tap | not possible with `input` | cover in layer A (`android_host_probe`) + by hand |

The framework's press machine counts two clicks only 0.3 s apart (a mouse's speed), which a finger
never reaches. The host therefore recognises a double tap itself - two quick taps (< 0.45 s down
each) within 1.0 s and 30 pt of each other, neither of them a drag, a hold or a two-finger gesture
- and hands it to the panel under the second tap (`LightcraftApp::double_tap`; the tone curve's
point delete takes it).

`input swipe` interpolates, so a 900 ms swipe is a good stand-in for a slow finger; `input
draganddrop` and `input motionevent` are available as well but no more faithful.

### 4.4 Text fields and the keyboard

Keyboard behaviour is layer C/D only: the control channel can type, but it cannot prove what
Gboard does with the delete key. Fields to cover: New Album / Rename Album, batch Rename
template, search, keyword entry, slider value fields, Settings paths, mask names.

| Case | Expected |
|---|---|
| Focus a field | keyboard appears, caret in the field, no second field focused |
| Tap a non-field control | keyboard closes, the control acts |
| Type 10 characters, then 10 single Backspaces | exactly one character removed per press, ends empty |
| Backspace at the start | nothing deleted, no jump to another field |
| Select all, Backspace | the selection goes, nothing else goes |
| Hold Backspace | repeats, stops at empty |
| Delete in the middle | only the character before the caret goes |
| Type and delete quickly (< 150 ms apart) | still exactly one character per press |
| Paste | inserts once, at the caret; paste into a slider field parses or is refused, never half-applied |
| Enter | commits or closes as the dialog promises; Escape reverts |
| Leave and return to a field | caret still valid; the first Backspace deletes one character |

On the emulator the AOSP keyboard is the honest driver: tap its delete key (coordinates recorded
once per keyboard in the run folder as `keyboard.png`), which goes through the same
`InputConnection` path Gboard uses.

### 4.5 Storage, sync and badges

| Check | Expected |
|---|---|
| New album | not synced until the user presses Sync; no badge before that |
| Press Sync on one album | that album only; badge orange while `album_syncing`, green once verified |
| Pause one album, restart the app | still paused; badge unchanged |
| Pause all | every album paused; no "Sync All" button anywhere |
| Remote-only album | small NAS thumbnails appear fast; tapping a photo renders from the NAS |
| Local + remote album | thumbnails and the loupe come from local storage |
| Tiny images (< 16 KB) | survive an app restart and a library rescan |
| Missing photo | counts as *unknown* when the probe fails, never as "missing" |

### 4.6 AI — MobileSAM only (tablet, by hand)

| Check | Expected |
|---|---|
| Object Select in Edit | enters, tap a subject, mask appears in a couple of seconds |
| Engine placement | the log says the encoder ran on Hexagon HTP (not a CPU fallback) and the decoder on QNN CPU |
| Mask list | mask added with a thumbnail, delete removes it, mode resets |
| Repeat | a second subject in the same session works (no context reload crash) |

## 5. The two open bugs: exact procedures

### 5.1 Sliders (Edit panel)

1. Open a photo → Edit → **Light**, the Exposure slider.
2. Record `develop.controls` (`{"command":"develop.controls","params":{"section":"light"}}`) and a
   screenshot.
3. `input swipe` from the thumb centre to +40 % of the track, 900 ms.
4. Expected: the thumb stays under the finger for the whole gesture, the value moves smoothly
   with it, the section does not scroll, no context menu, and the value after the gesture matches
   the release position (not the start, not the end of the track).
5. Then tap the track at 75 %: the value goes to ~75 % **once** (no second jump a frame later).
6. Then drag vertically on the panel background between two sliders: the panel scrolls and no
   slider changes.

Evidence to keep: the two screenshots, `develop.controls` before/after, `perf.fps` during the
gesture, and the logcat slice. If it fails, attach `report.md` and the PNGs — the coordinates are
in them.

### 5.2 Backspace

Run §4.4 top to bottom on the tablet with Gboard, and on the emulator with the AOSP keyboard.
Anything other than "one press = one character, always" fails the build. The useful captures are
the field's text after each press (visible in the screenshot) plus the logcat slice around the
presses: the host turns each keyboard event into a `Backspace` for egui, so a double delete shows
up as two of them for one press.

## 6. Release gate (copy-paste)

```powershell
git status --short      # tree clean

# 0. the automation APK: same code, control channel on (never served)
.\android\build.ps1 -Edition MobileSAM -Abi arm64-v8a -SkipNative -Control
.\android\test\gui.ps1 -Suite All -Target Tablet        # installs it; must exit 0

# 1. the APK we hand over: control off, installed on top (same data)
.\android\build.ps1 -Edition MobileSAM -Abi arm64-v8a -SkipNative
.\android\test\gui.ps1 -Target Tablet -ExpectNoControl  # installs it, then proves the port is closed
```

- [ ] Layer A is green in CI (`cargo test -p lightcraft-ui-egui`) apart from the three known
      credits/AccessKit bidi failures on this Hebrew-locale machine.
- [ ] `-Suite All` exits 0 on the tablet (or on the emulator, plus the tablet for §4.3/§4.4 —
      say which in the report).
- [ ] §5.1 and §5.2 pass on the tablet with the **release** APK installed: real finger, Gboard.
- [ ] §4.6 AI Object Select works on the tablet.
- [ ] `-ExpectNoControl` passes on the release APK (no control server in what we serve).
- [ ] `report.md` and the screenshots from the final run are archived under `gui-runs/`; the
      SHA-256 of the served APK goes in the hand-over message.

## 7. When a check fails

1. Keep the run folder; do not rebuild over it.
2. Reproduce once by hand from the steps in the failing row — if the script is wrong, fix the
   script in the same branch as the app change.
3. If it is a real regression: file it with the run folder attached, keep the previous APK
   served, and do not hand over the new one.
4. When it is fixed, add the missing assertion to the row that should have caught it (or a layer
   A test if the bug was panel logic, which is cheaper to keep green).

## 8. Keeping the harness honest

- Test by **widget id** (`ui.widgets`), never by pixel. The ids the catalogue uses:
  `thumb:<photo>`, `film:<photo>`, `source:album:<id>`, `source:local:<path>`, `slider:<control>`,
  `sliderThumb:<control>`, `sliderField:<control>`, `field:<name>` (a dialog's text field, e.g.
  `field:albumName`; settings fields are `text:<name>`), `button:<name>`, `dialog:window`,
  `button:dialogOk` / `button:dialogCancel`, `canvas:image`, `badge:<kind>:<id>`.
- Views are `photoGrid`, `squareGrid`, `detail`, `compare`, `survey`, `reference`, `people`,
  `map` — `ui.set {"view": "grid"}` is refused, and the error lists them.
- A dialog is not in `ui.inspect`'s `ui.dialog` by the time a request is answered (the framework's
  overlay stack owns it): look for `dialog:window` instead.
- On a touch build a single tap opens a photo; a mouse needs a double click. A harness that
  switches views with `ui.set` used to turn touch mode off and break that — fixed in
  `ui-egui::control` (see `tests/control_set_touch_mode.rs`).
- If an id disappears, that is a finding: either the control was removed or the automation hook was.
- New touch rule → one test in layer A (`android_host_probe` style) plus one row in §4.3.
- New text field → add it to the §4.4 list; the list is the field inventory.
- Keep the suite under ~10 minutes; anything slower belongs in `Panels`.

## 9. Status of this harness (2026-12-20)

The emulator (`lc-tablet`, x86_64 Android 35) is installed and the Lite x86_64 `-Control` build
runs on it. Measured on that setup:

- **Layer A**: the Android host probe tests already existed; `tests/control_set_touch_mode.rs` is
  new, and `cargo test -p lightcraft-ui-egui` still needs one cold host compile to run here.
- **Layer B**: `Smoke` 10 PASS + 1 SKIP (no album rows in a folder-imported library) in ~20 s of
  checks; `Panels` 4 PASS. `-SelfTest` passes.
- **Layer C**: five of seven raw checks pass — a finger tap opens a photo, a swipe on the panel
  background scrolls it and leaves the sliders alone, a tap on the track jumps once, a held press
  on a slider is not a menu, and the hardware Backspace deletes exactly one character per press.
- **Fixed: the develop slider follows a finger again.** The 2026-12-19 sync replaced LightCraft's own
  slider row with the framework's `SliderField`, whose touch gesture took the release at the end of the
  track (a tap stayed right, any drag jumped to +5). The host now withholds a finger's touches while it is
  on a develop slider (`slider_at`) and sets the value from where the finger is (`touch_slider`: begin,
  the value at each move, the released value at the end), before the panels draw; everything else keeps its
  touches, so the panel still scrolls and a photo's long press still opens its menu. The withheld finger
  also asks for a 16 ms repaint (the host's touch count never sees it), so the thumb follows at display
  rate: measured ~50 fps and value 2.1 for a 70 % drag. `-Suite Touch` 7/7, `-Suite Smoke` 10 pass + 1 skip.
- **Fixed and verified: a finger's double tap deletes a curve point.** The framework's press machine
  counts two clicks only 0.3 s apart, so the delete never fired from a finger. The host now
  recognises the double tap from the raw touches and hands it to the panel under the second tap
  (`LightcraftApp::double_tap`). On the tablet (`HA2KZ3QK`) with raw `input tap`: one tap left the
  point at 0.701/0.843 alone, two taps 0.15 s and 0.5 s apart deleted it, no popup opened, and a
  single tap on empty graph still adds a point only through a drag.
- **Fixed and verified: the soft keyboard covered a dialog's field.** Android does not resize the window
  for the IME (the app stayed 1280×800 points), so the Create Album field sat at y≈350 while the
  keyboard began at y≈290. The host now asks Android for the IME inset
  (`bridge.call {"op":"keyboardInset"}`, a `WindowInsets.Type.ime()` height, four times a second) and
  ends the egui viewport above it: the window measured 1280×386 with the keyboard up and the field moved
  to y≈166, above the keys.
- Fixed along the way: `ui.set` used to reset `touch_ui` (a phone became a mouse: a tap only
  selected); the harness's preflight now grants notifications and dismisses Welcome/notices
  (§2.2), and `android/test/fixtures.ps1` seeds a library.

Known limits: no multi-touch from `adb shell input` (§4.3), no MobileSAM on the emulator (§4.6),
and the emulator's library cannot take its `catalog.lock` (§2.2).
