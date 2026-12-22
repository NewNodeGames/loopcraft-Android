//! Android host wrapper around [`LoopcraftApp`].
//!
//! Layers mobile concerns cleanly outside the shared desktop/web UI crate:
//! - Safe-area cutout, system bar and IME soft-keyboard insets
//! - Adaptive landscape DPI scaling for tablets and phones
//! - `GameTextInput` soft-keyboard show/hide and text diffing
//! - Physical mouse/trackpad hover, right/middle/extra buttons, wheel scroll and live cursor icons
//! - Stationary long-press -> right-click context menu synthesis (touch only)
//! - Android Back button -> dismiss modal/popup via `Escape`, else autosave and background task
//! - `onPause`/`onResume` + audio focus -> immediate autosave and AAudio pause/resume
//! - Incoming `ACTION_VIEW` intents (`.loopproj`, `.zip`, `.mid`, audio files)
//! - System bar icon polarity tracking LoopCraft's active theme

use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use android_activity::AndroidApp;
use android_activity::input::{TextInputState, TextSpan};
use egui::{CursorIcon, Event, Key, Modifiers};
use loopcraft_engine::Theme;
use loopcraft_ui_egui::{LoopcraftApp, SystemSettingsHost, SystemSight};
use serde_json::json;

use crate::audio_out::{AndroidAudioHost, AudioLifecycle};
use crate::bridge;
use crate::ime::ImeBridge;
use crate::insets::recommended_scale;
use crate::mouse::{MouseTranslator, cursor_icon_to_android};
use crate::saf::open_command_for;
use crate::touch::LongPressDetector;

/// Provides Android accessibility & adaptive landscape scale readings to `LoopcraftApp`.
pub struct AndroidSystemSettings {
    ctx: egui::Context,
    last: Option<SystemSight>,
    last_poll: Instant,
}

impl AndroidSystemSettings {
    pub fn new(ctx: egui::Context) -> Self {
        Self { ctx, last: None, last_poll: Instant::now() - Duration::from_secs(10) }
    }
}

impl SystemSettingsHost for AndroidSystemSettings {
    fn poll(&mut self) -> Option<SystemSight> {
        let now = Instant::now();
        if self.last.is_some() && now.duration_since(self.last_poll) < Duration::from_secs(3) {
            return None;
        }
        self.last_poll = now;
        let (font_scale, reduce_motion) = bridge::read_system_prefs();
        let px = bridge::display_size_px();
        let ppp = self.ctx.native_pixels_per_point().unwrap_or(1.0);
        let sight = SystemSight {
            high_contrast: None,
            text_scale: Some(recommended_scale(px, ppp, font_scale)),
            text_scale_in_window: false,
            reduce_motion: Some(reduce_motion),
        };
        if self.last == Some(sight) {
            return None;
        }
        self.last = Some(sight);
        Some(sight)
    }
}

pub struct AndroidShell {
    inner: LoopcraftApp,
    android_app: AndroidApp,
    lifecycle: AudioLifecycle,
    audio: Arc<Mutex<AndroidAudioHost>>,
    ime: ImeBridge,
    mouse: MouseTranslator,
    long_press: LongPressDetector,
    started_at: Instant,
    last_light_bars: Option<bool>,
    last_cursor_icon: Option<CursorIcon>,
}

impl AndroidShell {
    pub fn new(inner: LoopcraftApp, android_app: AndroidApp, lifecycle: AudioLifecycle, audio: Arc<Mutex<AndroidAudioHost>>) -> Self {
        Self {
            inner,
            android_app,
            lifecycle,
            audio,
            ime: ImeBridge::default(),
            mouse: MouseTranslator::default(),
            long_press: LongPressDetector::default(),
            started_at: Instant::now(),
            last_light_bars: None,
            last_cursor_icon: None,
        }
    }

    fn process_pending_back(&mut self, ctx: &egui::Context, events: &mut Vec<Event>) {
        if !bridge::take_back_pressed() {
            return;
        }
        if self.inner.has_dismissible_overlay(ctx) {
            events.push(Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            });
            events.push(Event::Key {
                key: Key::Escape,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: Modifiers::NONE,
            });
            ctx.request_repaint();
        } else {
            if let Err(err) = self.inner.request_autosave() {
                log::warn!("autosave on back failed: {err}");
            }
            bridge::move_task_to_back();
        }
    }

    fn process_incoming_intents(&mut self) {
        for (local_path, saf_uri) in bridge::drain_open_intents() {
            if !saf_uri.is_empty() {
                bridge::register_saf_path(local_path.clone(), saf_uri, false);
            }
            if let Some((cmd, key)) = open_command_for(&local_path) {
                if let Err(err) = self.inner.session.execute(cmd, &json!({ key: local_path })) {
                    log::warn!("open intent {cmd} failed: {err}");
                }
            }
        }
    }

    fn sync_ime_visibility(&mut self, ctx: &egui::Context) {
        // Only show the soft keyboard when a TextEdit actually has focus — `egui_wants_keyboard_input`
        // returns true for any focused widget (mixer slots, strips, buttons, sliders, etc.).
        let wants = ctx.text_edit_focused();
        match self.ime.want_keyboard(wants) {
            Some(true) => {
                self.android_app.set_text_input_state(TextInputState {
                    text: String::new(),
                    selection: TextSpan { start: 0, end: 0 },
                    compose_region: None,
                });
                self.android_app.show_soft_input(true);
            }
            Some(false) => {
                self.android_app.hide_soft_input(true);
                self.ime.reset();
            }
            None => {}
        }
    }

    fn sync_system_bar_theme(&mut self) {
        let light = self.inner.session.view.theme == Theme::Light;
        if self.last_light_bars != Some(light) {
            self.last_light_bars = Some(light);
            bridge::set_system_bar_light(light);
        }
    }
}

impl eframe::App for AndroidShell {
    fn on_exit(&mut self) {
        self.inner.on_exit();
    }

    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        // 1. Android Back button -> Escape when a dialog/popup is open, else background task.
        self.process_pending_back(ctx, &mut raw_input.events);

        // 2. GameTextInput soft-keyboard buffer diffing when a text field is focused.
        if self.ime.is_showing() {
            let state = self.android_app.text_input_state();
            let (ime_events, clear) = self.ime.diff(&state.text);
            raw_input.events.extend(ime_events);
            if clear {
                self.android_app.set_text_input_state(TextInputState {
                    text: String::new(),
                    selection: TextSpan { start: 0, end: 0 },
                    compose_region: None,
                });
            }
        }

        // 3. Physical mouse / trackpad hover, buttons, wheel scroll and live keyboard modifiers.
        let mouse_events = bridge::drain_mouse_events();
        let had_mouse_events = !mouse_events.is_empty();
        if had_mouse_events {
            let ppp = ctx.pixels_per_point();
            let mut scrolled = false;
            for ev in mouse_events {
                if ev.action == crate::mouse::ACTION_SCROLL {
                    scrolled = true;
                }
                self.mouse.translate(ev, ppp, &mut raw_input.events);
            }
            if scrolled {
                ctx.request_repaint();
            }
            if self.mouse.take_hover_exited() {
                self.last_cursor_icon = Some(CursorIcon::Default);
                bridge::set_pointer_icon(cursor_icon_to_android(CursorIcon::Default));
            }
        } else if raw_input.events.iter().any(|e| matches!(e, Event::Touch { .. })) {
            self.mouse.on_touch_seen();
            if !self.mouse.is_active() && self.last_cursor_icon.take().is_some() {
                bridge::set_pointer_icon(cursor_icon_to_android(CursorIcon::Default));
            }
        }

        // 4. Tell grid editors whether the user is currently on finger touch (vs physical mouse),
        // and turn stationary long-press into a right-click context menu for touch only.
        self.inner.set_touch_mode(!self.mouse.is_active());
        if self.mouse.is_active() || had_mouse_events {
            self.long_press.cancel();
        } else {
            let now = self.started_at.elapsed().as_secs_f64();
            if let Some(wait_secs) = self.long_press.process(&mut raw_input.events, now) {
                ctx.request_repaint_after(Duration::from_secs_f64(wait_secs));
            }
        }

        // 5. Delegate to shared LoopCraft input hook (clipboard/synthetic).
        self.inner.raw_input_hook(ctx, raw_input);
    }

    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        if bridge::take_pause() {
            self.lifecycle.set_lifecycle_paused(true);
            if let Err(err) = self.inner.request_autosave() {
                log::warn!("autosave on pause failed: {err}");
            }
        }
        if bridge::take_resume() {
            self.lifecycle.set_lifecycle_paused(false);
        }
        self.lifecycle.set_focus_paused(bridge::focus_paused());
        // Apply pause/resume/focus transitions immediately rather than waiting for settings apply.
        self.audio.lock().unwrap_or_else(PoisonError::into_inner).sync_lifecycle();

        self.process_incoming_intents();
        self.sync_ime_visibility(ctx);
        self.sync_system_bar_theme();
        self.inner.logic(ctx, frame);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let full = ui.max_rect();
        let ppp = ui.ctx().pixels_per_point();
        let safe = bridge::insets().safe_rect(full, ppp);
        if safe != full {
            // Paint cutout / system-bar / IME margins with LoopCraft's active desk shade.
            ui.painter().rect_filled(full, 0.0, loopcraft_ui_egui::theme::WORKSPACE());
            let mut child = ui.new_child(egui::UiBuilder::new().max_rect(safe));
            self.inner.ui(&mut child, frame);
        } else {
            self.inner.ui(ui, frame);
        }

        // Forward LoopCraft's requested cursor icon (resize arrows, grab, crosshair, text,
        // or hidden cursor when drawing custom tool icons) to Android's `PointerIcon`.
        if self.mouse.is_active() {
            let icon = ui.ctx().output(|o| o.cursor_icon);
            if self.last_cursor_icon != Some(icon) {
                self.last_cursor_icon = Some(icon);
                bridge::set_pointer_icon(cursor_icon_to_android(icon));
            }
        }
    }
}
