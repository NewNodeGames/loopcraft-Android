//! LoopCraft on Android (`GameActivity` + `wgpu`/GLES + `cpal` AAudio + Storage Access Framework).
//!
//! Runs the same [`loopcraft_ui_egui::LoopcraftApp`] and pure-Rust engine as the desktop app,
//! packaged inside an Android Gradle project under `android/`.

#[cfg(target_os = "android")]
mod audio_out;
#[cfg(target_os = "android")]
mod bridge;
pub mod ime;
pub mod insets;
pub mod mouse;
pub mod saf;
#[cfg(target_os = "android")]
mod shell;
pub mod touch;

/// Android native entry point invoked by `android-activity`'s `GameActivity` glue.
#[cfg(target_os = "android")]
#[allow(unsafe_code)]
#[unsafe(no_mangle)]
pub fn android_main(app: android_activity::AndroidApp) {
    android_logger::init_once(
        android_logger::Config::default()
            .with_max_level(log::LevelFilter::Info)
            .with_tag("LoopCraft"),
    );
    log::info!("Starting LoopCraft {} on Android", env!("CARGO_PKG_VERSION"));

    bridge::init(&app);

    let data_dir = app.internal_data_path();
    if let Some(dir) = &data_dir {
        let _ = std::fs::create_dir_all(dir);
        loopcraft_engine::autosave::set_data_dir(dir.clone());
        // The staging → `content://` mapping outlives the process: reopening a saved project
        // from File ▸ Recent must still write back to the document it was saved to.
        bridge::set_registry_file(dir.join("saf-registry.json"));
    }

    let mut session = loopcraft_engine::Session::default();
    session.keep_recent = true;
    // Start with the demo song on first launch if no autosave recovery is waiting, or show welcome.
    let has_recovery = loopcraft_engine::autosave::recovery().is_some();
    session.view.welcome = !has_recovery;
    if !has_recovery {
        if let Err(err) = session.execute("file.openDemo", &serde_json::json!({})) {
            log::warn!("failed to load default demo song: {err}");
        }
    }

    let lifecycle = audio_out::AudioLifecycle::default();
    let audio_host = std::sync::Arc::new(std::sync::Mutex::new(audio_out::AndroidAudioHost::new(session.renderer.clone(), lifecycle.clone())));

    let options = eframe::NativeOptions {
        android_app: Some(app.clone()),
        ..Default::default()
    };

    let result = eframe::run_native(
        "LoopCraft",
        options,
        Box::new(move |cc| {
            bridge::set_waker(cc.egui_ctx.clone());
            let mut inner = loopcraft_ui_egui::LoopcraftApp::new(session)
                .with_file_picker(Box::new(bridge::pick_file))
                .with_file_saved_hook(Box::new(bridge::sync_saved_file))
                .with_audio_settings(Box::new(AudioLifecycleHost(audio_host.clone())))
                .with_system_settings(Box::new(shell::AndroidSystemSettings::new(cc.egui_ctx.clone())))
                .with_context(&cc.egui_ctx)
                .with_recovery();
            // One-time migration for upgrades from earlier APKs whose saved prefs.json stored Tiled.
            if let Some(dir) = &data_dir {
                let marker = dir.join(".android-windows-default-v1");
                if !marker.exists() {
                    if let Err(err) = inner.session.execute("view.layout", &serde_json::json!({"tiled": false})) {
                        log::warn!("failed to default layout to windows: {err}");
                    }
                    let _ = std::fs::write(&marker, b"1");
                }
            }
            Ok(Box::new(shell::AndroidShell::new(inner, app, lifecycle, audio_host)))
        }),
    );

    if let Err(err) = result {
        log::error!("LoopCraft exited with error: {err:?}");
        std::process::exit(2);
    }
    // `winit` allows only one event loop per process; exiting cleanly guarantees a fresh relaunch.
    std::process::exit(0);
}

/// Shared adapter exposing `AndroidAudioHost` to `LoopcraftApp` while `AndroidShell::logic`
/// drives immediate pause/resume transitions on every frame.
#[cfg(target_os = "android")]
struct AudioLifecycleHost(std::sync::Arc<std::sync::Mutex<audio_out::AndroidAudioHost>>);

#[cfg(target_os = "android")]
impl loopcraft_ui_egui::AudioSettingsHost for AudioLifecycleHost {
    fn outputs(&self) -> Vec<String> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).outputs()
    }

    fn inputs(&self) -> Vec<String> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).inputs()
    }

    fn apply(&mut self, prefs: &loopcraft_engine::prefs::Prefs) -> Result<String, String> {
        let mut host = self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let res = host.apply(prefs);
        host.sync_lifecycle();
        res
    }

    fn start_apply(&mut self, prefs: &loopcraft_engine::prefs::Prefs) -> Option<Result<String, String>> {
        Some(self.apply(prefs))
    }

    fn poll(&mut self) -> Option<Result<String, String>> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).sync_lifecycle();
        None
    }

    fn latency(&self) -> Option<loopcraft_ui_egui::Latency> {
        self.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner).latency()
    }
}
