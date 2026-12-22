# LoopCraft on Android

`apps/loopcraft-android` runs the same pure-Rust engine and `egui` UI (`LoopcraftApp`) as the
desktop and web apps on Android, hosted by `GameActivity` (`android-activity 0.6.1`), rendered with
`wgpu` (Vulkan, with GLES 3 fallback), and outputting audio through `cpal` (AAudio, API 26+).
The Gradle project lives in `android/`.

## Desktop vs. Android

| Area | Desktop | Android |
|---|---|---|
| Window / entry | `apps/loopcraft` (`eframe` native) | `apps/loopcraft-android` (`GameActivity` + `AndroidShell`) |
| GPU backend | `wgpu` (Vulkan / Metal / DX12) | `wgpu` (Vulkan / GLES 3) |
| Audio output | `cpal` (ALSA / WASAPI / CoreAudio / PulseAudio) | `cpal` (AAudio, pauses on background & audio focus loss) |
| File dialogs | `rfd` native dialogs | Android Storage Access Framework (`SafBridge.kt` staging + write-back) |
| Context menus | Right-click | Physical mouse right-click, or long press (450 ms stationary touch) |
| Mouse / trackpad | Hover, wheel, zoom, cursor icons | Forwarded via `MainActivity` + `src/mouse.rs` (hover, left/right/middle/back/forward buttons, wheel scroll, `Ctrl+Wheel` zoom, `Shift+Wheel` horizontal scroll, modifiers, and live `PointerIcon` incl. note/clip resize arrows and custom tool cursors) |
| Mixer tracks | Wheel / scroll bar | One-finger swipe across the strips pans them sideways (faders, knobs and slots keep their own drags) |
| Text input | OS keyboard events | `GameTextInput` soft-keyboard diffing (`src/ime.rs`) |
| Back button | — | Dismisses open dialog/popup/menu via `Escape`, else autosaves & backgrounds |
| Layout / scaling | Desktop window (min 1024×600) | Landscape-first (`sensorLandscape`), cutout/IME insets, adaptive phone scaling |
| Crash recovery | `autosave.loopproj` in user data dir | `autosave.loopproj` in app-private `filesDir`, flushed on `onPause` |
| Audio recording | `audio_in.rs` (`cpal` input) | Not included in this core port (no `RECORD_AUDIO` permission) |
| MIDI hardware | `midir` | Not included in this core port |
| CLAP / VST3 plugins | `loopcraft-plugins` | Not applicable on Android |
| Self-updater | `craft-update` | Disabled on Android |
| Control channel / MCP | `--control <port>` / `loopcraft-cli` | Not applicable |

## Prerequisites

- **Rust 1.95+** with target `aarch64-linux-android` (and `x86_64-linux-android` for emulators):
  ```sh
  rustup target add aarch64-linux-android
  cargo install cargo-ndk --locked
  ```
- **Android SDK** (API 35 platform, Build-Tools 35.0.0) and **Android NDK r27+**
  (`ANDROID_HOME` and `ANDROID_NDK_HOME` set).
- **JDK 17 or 21** (`android/gradlew` and `gradle-wrapper.jar` are included for Gradle 8.11.1).

## Build and run

```sh
chmod +x packaging/android/build.sh
packaging/android/build.sh debug           # builds arm64-v8a debug APK
packaging/android/build.sh release         # builds arm64-v8a release APK (debug-signed unless keystore env vars set)

# Include x86_64 for emulators:
LOOPCRAFT_ANDROID_ABIS=arm64-v8a,x86_64 packaging/android/build.sh debug

# Install on a connected device:
adb install -r android/app/build/outputs/apk/debug/app-debug.apk
adb logcat -s LoopCraft LoopCraftSAF
```

Release signing reads `LOOPCRAFT_KEYSTORE`, `LOOPCRAFT_KEYSTORE_PASS`, `LOOPCRAFT_KEY_ALIAS`, and
`LOOPCRAFT_KEY_PASS`.

### Fast verification commands

```sh
# Unit-test the pure-Rust Android shell logic (IME diff, mouse/cursor, long press, insets/scaling, SAF routing) on host:
cargo test -p loopcraft-android

# Type-check the Android cdylib crate for arm64-v8a:
cargo check --target aarch64-linux-android -p loopcraft-android
```

## Architecture notes

- **`android-activity 0.6.1` / `games-activity 4.4.0` coupling:** `android/app/build.gradle.kts`
  explicitly sets `prefab = false` and pins `androidx.games:games-activity:4.4.0`. Do not enable
  prefab or bump `games-activity` without updating `android-activity` to match.
- **No deadlock on SAF pickers:** `android_main` runs off the Java main thread, so `bridge::pick_file`
  can wait for `MainActivity.onActivityResult` while lifecycle/inset/back JNI callbacks only touch
  atomics and short leaf mutexes.
- **SAF write-back:** `LoopcraftApp::with_file_saved_hook` fires for synchronous saves/exports
  (including `result["path"]`, `result["files"]`, and `file.exportData`'s `result["copied"]`) as
  well as finished background render jobs (`jobs.rs`), streaming each local staging file (or
  directory recursively) back to the chosen `content://` document or tree URI via
  `SafBridge.writeBack`. The staging-path → URI registry is persisted to `saf-registry.json` in
  the data dir, so a project reopened from File ▸ Recent still writes back after a restart; a
  staging name without an extension resolves both before and after the engine appends
  `.loopproj`, and the created document is renamed to carry the extension when the save sheet
  cleared it. Write-back failures surface as a toast instead of only a logcat line.
- **Browser folders:** `FileDialog::AddFolder` (the browser's *Add folder*) imports the picked
  SAF tree into an app-private staging folder (capped at 4000 files / 512 MiB, toast when cut
  short) so the Files tab lists real files; `FileDialog::ExportFolder` keeps an empty staging
  folder for exports to be written into and streamed back out.
- **Single event loop per process:** `winit` allows only one event loop per process; `android_main`
  calls `std::process::exit(0)` once `eframe::run_native` returns so relaunching the app starts
  cleanly.
