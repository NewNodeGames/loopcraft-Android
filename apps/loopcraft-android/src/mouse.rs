//! Translates Android `MotionEvent` mouse/trackpad/scroll events into `egui::Event`s and maps
//! `egui::CursorIcon` values onto Android `PointerIcon.TYPE_*` constants.
//!
//! `winit` 0.30 on Android (`GameActivity`) drops hover moves, mouse buttons, wheel scrolls and
//! cursor icon updates (`// TODO mouse events`, empty `set_cursor`). `MainActivity` therefore
//! intercepts mouse-like `MotionEvent`s before `GameActivity` sees them and forwards them here so
//! desktop interactions work identically on Android: hover previews, right/middle/back/forward
//! buttons, wheel scrolling, `Ctrl+Wheel` zoom, `Shift+Wheel` horizontal scroll, modifier keys,
//! and live cursor icon changes (resize handles on notes/clips, grab, crosshair, text, custom
//! tool cursors via `TYPE_NULL`, etc.).

use egui::{CursorIcon, Event, Modifiers, MouseWheelSource, MouseWheelUnit, PointerButton, Pos2, TouchPhase, vec2};

// Android `MotionEvent.ACTION_*` constants (API 23+).
pub const ACTION_DOWN: i32 = 0;
pub const ACTION_UP: i32 = 1;
pub const ACTION_MOVE: i32 = 2;
pub const ACTION_CANCEL: i32 = 3;
pub const ACTION_HOVER_MOVE: i32 = 7;
pub const ACTION_SCROLL: i32 = 8;
pub const ACTION_HOVER_ENTER: i32 = 9;
pub const ACTION_HOVER_EXIT: i32 = 10;
pub const ACTION_BUTTON_PRESS: i32 = 11;
pub const ACTION_BUTTON_RELEASE: i32 = 12;

// Android `MotionEvent.BUTTON_*` constants.
pub const BUTTON_PRIMARY: i32 = 1;
pub const BUTTON_SECONDARY: i32 = 1 << 1;
pub const BUTTON_TERTIARY: i32 = 1 << 2;
pub const BUTTON_BACK: i32 = 1 << 3;
pub const BUTTON_FORWARD: i32 = 1 << 4;
pub const BUTTON_STYLUS_PRIMARY: i32 = 1 << 5;
pub const BUTTON_STYLUS_SECONDARY: i32 = 1 << 6;

// Android `KeyEvent.META_*` flags relevant to LoopCraft shortcuts.
pub const META_ALT_ON: i32 = 0x02;
pub const META_SHIFT_ON: i32 = 0x01;
pub const META_CTRL_ON: i32 = 0x1000;

// Normalized internal 5-button mask aligned with `egui::PointerButton`.
const MASK_PRIMARY: i32 = 1 << 0;
const MASK_SECONDARY: i32 = 1 << 1;
const MASK_MIDDLE: i32 = 1 << 2;
const MASK_EXTRA1: i32 = 1 << 3;
const MASK_EXTRA2: i32 = 1 << 4;

const BUTTON_ORDER: [(i32, PointerButton); 5] = [
    (MASK_PRIMARY, PointerButton::Primary),
    (MASK_SECONDARY, PointerButton::Secondary),
    (MASK_MIDDLE, PointerButton::Middle),
    (MASK_EXTRA1, PointerButton::Extra1),
    (MASK_EXTRA2, PointerButton::Extra2),
];

/// Raw Android mouse event payload forwarded over JNI from `MainActivity`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RawMouseEvent {
    pub action: i32,
    pub x: f32,
    pub y: f32,
    pub action_button: i32,
    pub button_state: i32,
    pub scroll_x: f32,
    pub scroll_y: f32,
    pub meta_state: i32,
}

impl RawMouseEvent {
    /// Returns true if two move events can be safely coalesced into `self` (the newer one).
    pub fn can_coalesce_with(&self, older: &RawMouseEvent) -> bool {
        matches!(self.action, ACTION_HOVER_MOVE | ACTION_MOVE)
            && self.action == older.action
            && self.button_state == older.button_state
            && self.meta_state == older.meta_state
    }
}

/// Converts Android `KeyEvent.META_*` flags to `egui::Modifiers`.
pub fn modifiers_from_meta(meta: i32) -> Modifiers {
    let ctrl = (meta & META_CTRL_ON) != 0;
    let shift = (meta & META_SHIFT_ON) != 0;
    let alt = (meta & META_ALT_ON) != 0;
    Modifiers {
        alt,
        ctrl,
        shift,
        mac_cmd: false,
        command: ctrl,
    }
}

fn normalize_buttons(android_mask: i32) -> i32 {
    let mut out = 0;
    if (android_mask & BUTTON_PRIMARY) != 0 {
        out |= MASK_PRIMARY;
    }
    if (android_mask & (BUTTON_SECONDARY | BUTTON_STYLUS_PRIMARY)) != 0 {
        out |= MASK_SECONDARY;
    }
    if (android_mask & (BUTTON_TERTIARY | BUTTON_STYLUS_SECONDARY)) != 0 {
        out |= MASK_MIDDLE;
    }
    if (android_mask & BUTTON_BACK) != 0 {
        out |= MASK_EXTRA1;
    }
    if (android_mask & BUTTON_FORWARD) != 0 {
        out |= MASK_EXTRA2;
    }
    out
}

/// Tracks physical mouse state across frames and emits clean `egui::Event`s.
#[derive(Debug, Default)]
pub struct MouseTranslator {
    pressed_buttons: i32,
    last_pos: Option<Pos2>,
    active: bool,
    hover_exited: bool,
    last_meta_applied: i32,
}

impl MouseTranslator {
    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn is_button_down(&self) -> bool {
        self.pressed_buttons != 0
    }

    /// Clears mouse-active mode when finger touch resumes (unless a mouse button is still held).
    pub fn on_touch_seen(&mut self) {
        if self.pressed_buttons == 0 {
            self.active = false;
            self.last_pos = None;
        }
    }

    /// Returns true once after `ACTION_HOVER_EXIT` cleared hover so the host resets cursor icon.
    pub fn take_hover_exited(&mut self) -> bool {
        std::mem::take(&mut self.hover_exited)
    }

    fn emit_move(&mut self, pos: Pos2, out: &mut Vec<Event>) {
        if self.last_pos != Some(pos) {
            self.last_pos = Some(pos);
            out.push(Event::PointerMoved(pos));
        }
    }

    fn diff_buttons(&mut self, next: i32, pos: Pos2, modifiers: Modifiers, out: &mut Vec<Event>) {
        let added = next & !self.pressed_buttons;
        let removed = self.pressed_buttons & !next;
        for (bit, button) in BUTTON_ORDER {
            if (added & bit) != 0 {
                out.push(Event::PointerButton { pos, button, pressed: true, modifiers });
            }
            if (removed & bit) != 0 {
                out.push(Event::PointerButton { pos, button, pressed: false, modifiers });
            }
        }
        self.pressed_buttons = next;
    }

    /// Translates one raw Android mouse event into `egui::Event`s (including `ModifiersChanged`
    /// when live keyboard modifier state on the event changes).
    pub fn translate(
        &mut self,
        raw: RawMouseEvent,
        pixels_per_point: f32,
        out: &mut Vec<Event>,
    ) {
        let ppp = pixels_per_point.max(0.1);
        let pos = Pos2::new(raw.x / ppp, raw.y / ppp);
        let modifiers = modifiers_from_meta(raw.meta_state);
        self.active = true;

        // Sync live physical keyboard modifier state carried by `MotionEvent.getMetaState()`
        // without clobbering `winit` modifiers when none were set by us.
        if raw.meta_state != self.last_meta_applied {
            out.push(Event::ModifiersChanged(modifiers));
            self.last_meta_applied = raw.meta_state;
        }

        match raw.action {
            ACTION_HOVER_ENTER | ACTION_HOVER_MOVE | ACTION_MOVE => {
                self.emit_move(pos, out);
                let next = normalize_buttons(raw.button_state);
                // Some OEMs send `ACTION_MOVE` without updating `buttonState` during a drag;
                // only treat a change to 0 on `ACTION_HOVER_MOVE` as a guaranteed release.
                if raw.action == ACTION_HOVER_MOVE || next != self.pressed_buttons {
                    self.diff_buttons(next, pos, modifiers, out);
                }
            }
            ACTION_DOWN => {
                self.emit_move(pos, out);
                let mut next = normalize_buttons(raw.button_state);
                if next == 0 {
                    next = normalize_buttons(raw.action_button);
                }
                if next == 0 {
                    // Fallback for virtual/emulated mice that omit `buttonState` on ACTION_DOWN.
                    next = MASK_PRIMARY;
                }
                self.diff_buttons(next, pos, modifiers, out);
            }
            ACTION_BUTTON_PRESS => {
                self.emit_move(pos, out);
                // Trust the live `button_state` + `action_button` rather than OR'ing stale
                // `pressed_buttons` so a fallback Primary from `ACTION_DOWN(buttonState=0)`
                // does not stay stuck when a real `ACTION_BUTTON_PRESS(SECONDARY)` follows.
                let next = normalize_buttons(raw.button_state) | normalize_buttons(raw.action_button);
                self.diff_buttons(next, pos, modifiers, out);
            }
            ACTION_BUTTON_RELEASE => {
                self.emit_move(pos, out);
                let mut next = normalize_buttons(raw.button_state);
                if raw.action_button != 0 {
                    next &= !normalize_buttons(raw.action_button);
                }
                self.diff_buttons(next, pos, modifiers, out);
            }
            ACTION_UP => {
                self.emit_move(pos, out);
                let next = normalize_buttons(raw.button_state);
                self.diff_buttons(next, pos, modifiers, out);
            }
            ACTION_CANCEL => {
                let release_pos = self.last_pos.unwrap_or(pos);
                self.diff_buttons(0, release_pos, modifiers, out);
                self.last_pos = None;
                self.hover_exited = true;
                out.push(Event::PointerGone);
            }
            ACTION_HOVER_EXIT => {
                // Android emits `ACTION_HOVER_EXIT` right before `ACTION_DOWN` when starting a
                // click; only clear hover when idle so we do not flicker the cursor mid-click.
                if self.pressed_buttons == 0 {
                    self.last_pos = None;
                    self.hover_exited = true;
                    out.push(Event::PointerGone);
                }
            }
            ACTION_SCROLL => {
                self.emit_move(pos, out);
                if raw.scroll_x != 0.0 || raw.scroll_y != 0.0 {
                    // Android reports positive `AXIS_HSCROLL` for scrolling right and positive
                    // `AXIS_VSCROLL` for scrolling up. LoopCraft's timeline uses `scroll - delta.x`
                    // (matching winit), so negate `scroll_x` while keeping `scroll_y` positive-up.
                    out.push(Event::MouseWheel {
                        unit: MouseWheelUnit::Line,
                        delta: vec2(-raw.scroll_x, raw.scroll_y),
                        phase: TouchPhase::Move,
                        source: MouseWheelSource::Wheel,
                        modifiers,
                    });
                }
            }
            _ => {}
        }
    }
}

/// Maps every `egui::CursorIcon` variant onto its Android `PointerIcon.TYPE_*` constant (API 24+).
pub fn cursor_icon_to_android(icon: CursorIcon) -> i32 {
    match icon {
        CursorIcon::Default => 1000,          // TYPE_ARROW
        CursorIcon::None => 0,                // TYPE_NULL (LoopCraft draws its own tool glyph)
        CursorIcon::ContextMenu => 1001,      // TYPE_CONTEXT_MENU
        CursorIcon::PointingHand => 1002,     // TYPE_HAND
        CursorIcon::Help => 1003,             // TYPE_HELP
        CursorIcon::Progress | CursorIcon::Wait => 1004, // TYPE_WAIT
        CursorIcon::Cell => 1006,             // TYPE_CELL
        CursorIcon::Crosshair => 1007,        // TYPE_CROSSHAIR
        CursorIcon::Text => 1008,             // TYPE_TEXT
        CursorIcon::VerticalText => 1009,     // TYPE_VERTICAL_TEXT
        CursorIcon::Alias => 1010,            // TYPE_ALIAS
        CursorIcon::Copy => 1011,             // TYPE_COPY
        CursorIcon::NoDrop | CursorIcon::NotAllowed => 1012, // TYPE_NO_DROP
        CursorIcon::Move | CursorIcon::AllScroll => 1013, // TYPE_ALL_SCROLL
        CursorIcon::ResizeHorizontal
        | CursorIcon::ResizeEast
        | CursorIcon::ResizeWest
        | CursorIcon::ResizeColumn => 1014,   // TYPE_HORIZONTAL_DOUBLE_ARROW
        CursorIcon::ResizeVertical
        | CursorIcon::ResizeNorth
        | CursorIcon::ResizeSouth
        | CursorIcon::ResizeRow => 1015,      // TYPE_VERTICAL_DOUBLE_ARROW
        CursorIcon::ResizeNeSw
        | CursorIcon::ResizeNorthEast
        | CursorIcon::ResizeSouthWest => 1016, // TYPE_TOP_RIGHT_DIAGONAL_DOUBLE_ARROW
        CursorIcon::ResizeNwSe
        | CursorIcon::ResizeNorthWest
        | CursorIcon::ResizeSouthEast => 1017, // TYPE_TOP_LEFT_DIAGONAL_DOUBLE_ARROW
        CursorIcon::ZoomIn => 1018,           // TYPE_ZOOM_IN
        CursorIcon::ZoomOut => 1019,          // TYPE_ZOOM_OUT
        CursorIcon::Grab => 1020,             // TYPE_GRAB
        CursorIcon::Grabbing => 1021,         // TYPE_GRABBING
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(action: i32, x: f32, y: f32) -> RawMouseEvent {
        RawMouseEvent { action, x, y, action_button: 0, button_state: 0, scroll_x: 0.0, scroll_y: 0.0, meta_state: 0 }
    }

    #[test]
    fn right_click_emits_single_press_and_release_without_duplicates() {
        let mut t = MouseTranslator::default();
        let mut events = Vec::new();

        let mut down = raw(ACTION_DOWN, 200.0, 100.0);
        down.button_state = BUTTON_SECONDARY;
        t.translate(down, 2.0, &mut events);

        let mut bp = raw(ACTION_BUTTON_PRESS, 200.0, 100.0);
        bp.action_button = BUTTON_SECONDARY;
        bp.button_state = BUTTON_SECONDARY;
        t.translate(bp, 2.0, &mut events);

        let mut br = raw(ACTION_BUTTON_RELEASE, 200.0, 100.0);
        br.action_button = BUTTON_SECONDARY;
        t.translate(br, 2.0, &mut events);

        t.translate(raw(ACTION_UP, 200.0, 100.0), 2.0, &mut events);

        let buttons: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                Event::PointerButton { pos, button, pressed, .. } => Some((*pos, *button, *pressed)),
                _ => None,
            })
            .collect();
        assert_eq!(
            buttons,
            vec![
                (Pos2::new(100.0, 50.0), PointerButton::Secondary, true),
                (Pos2::new(100.0, 50.0), PointerButton::Secondary, false),
            ]
        );
    }

    #[test]
    fn wheel_scroll_preserves_axis_signs_and_modifiers() {
        let mut t = MouseTranslator::default();
        let mut events = Vec::new();

        let mut wheel = raw(ACTION_SCROLL, 300.0, 150.0);
        wheel.scroll_x = 1.0; // tilt wheel right
        wheel.scroll_y = 2.0; // roll wheel up
        wheel.meta_state = META_CTRL_ON | META_SHIFT_ON;
        t.translate(wheel, 1.5, &mut events);

        assert!(events.iter().any(|e| matches!(
            e,
            Event::ModifiersChanged(m) if m.ctrl && m.shift && m.command && !m.alt
        )));
        assert!(events.iter().any(|e| matches!(e, Event::PointerMoved(p) if *p == Pos2::new(200.0, 100.0))));
        assert!(events.iter().any(|e| matches!(
            e,
            Event::MouseWheel { unit: MouseWheelUnit::Line, delta, modifiers, .. }
                if *delta == vec2(-1.0, 2.0) && modifiers.ctrl && modifiers.shift
        )));
    }

    #[test]
    fn hover_moves_track_position_and_exit_only_clears_when_idle() {
        let mut t = MouseTranslator::default();
        let mut events = Vec::new();

        t.translate(raw(ACTION_HOVER_MOVE, 100.0, 60.0), 2.0, &mut events);
        assert!(events.iter().any(|e| matches!(e, Event::PointerMoved(p) if *p == Pos2::new(50.0, 30.0))));

        events.clear();
        t.translate(raw(ACTION_HOVER_EXIT, 100.0, 60.0), 2.0, &mut events);
        assert!(events.contains(&Event::PointerGone));
        assert!(t.take_hover_exited());

        events.clear();
        let mut down = raw(ACTION_DOWN, 100.0, 60.0);
        down.button_state = BUTTON_PRIMARY;
        t.translate(down, 2.0, &mut events);
        events.clear();
        t.translate(raw(ACTION_HOVER_EXIT, 100.0, 60.0), 2.0, &mut events);
        assert!(!events.contains(&Event::PointerGone));
        assert!(!t.take_hover_exited());
    }

    #[test]
    fn cursor_icon_mapping_covers_loopcraft_icons() {
        assert_eq!(cursor_icon_to_android(CursorIcon::Default), 1000);
        assert_eq!(cursor_icon_to_android(CursorIcon::None), 0);
        assert_eq!(cursor_icon_to_android(CursorIcon::PointingHand), 1002);
        assert_eq!(cursor_icon_to_android(CursorIcon::Crosshair), 1007);
        assert_eq!(cursor_icon_to_android(CursorIcon::Text), 1008);
        assert_eq!(cursor_icon_to_android(CursorIcon::NoDrop), 1012);
        assert_eq!(cursor_icon_to_android(CursorIcon::ResizeHorizontal), 1014);
        assert_eq!(cursor_icon_to_android(CursorIcon::ResizeVertical), 1015);
        assert_eq!(cursor_icon_to_android(CursorIcon::ResizeNeSw), 1016);
        assert_eq!(cursor_icon_to_android(CursorIcon::ResizeNwSe), 1017);
        assert_eq!(cursor_icon_to_android(CursorIcon::Grab), 1020);
        assert_eq!(cursor_icon_to_android(CursorIcon::Grabbing), 1021);
    }

    #[test]
    fn down_without_button_state_falls_back_to_primary() {
        let mut t = MouseTranslator::default();
        let mut events = Vec::new();

        t.translate(raw(ACTION_DOWN, 40.0, 40.0), 1.0, &mut events);
        t.translate(raw(ACTION_UP, 40.0, 40.0), 1.0, &mut events);

        let buttons: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                Event::PointerButton { button, pressed, .. } => Some((*button, *pressed)),
                _ => None,
            })
            .collect();
        assert_eq!(buttons, vec![(PointerButton::Primary, true), (PointerButton::Primary, false)]);
    }

    #[test]
    fn button_press_secondary_replaces_fallback_primary() {
        let mut t = MouseTranslator::default();
        let mut events = Vec::new();

        // OEM omits buttonState on ACTION_DOWN, then reports BUTTON_SECONDARY on ACTION_BUTTON_PRESS.
        t.translate(raw(ACTION_DOWN, 50.0, 50.0), 1.0, &mut events);
        let mut bp = raw(ACTION_BUTTON_PRESS, 50.0, 50.0);
        bp.action_button = BUTTON_SECONDARY;
        bp.button_state = BUTTON_SECONDARY;
        t.translate(bp, 1.0, &mut events);

        let buttons: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                Event::PointerButton { button, pressed, .. } => Some((*button, *pressed)),
                _ => None,
            })
            .collect();
        assert_eq!(
            buttons,
            vec![
                (PointerButton::Primary, true),
                (PointerButton::Primary, false),
                (PointerButton::Secondary, true),
            ]
        );
    }

    #[test]
    fn touch_handoff_clears_active_only_when_no_button_is_down() {
        let mut t = MouseTranslator::default();
        let mut events = Vec::new();

        t.translate(raw(ACTION_HOVER_MOVE, 10.0, 10.0), 1.0, &mut events);
        assert!(t.is_active());
        t.on_touch_seen();
        assert!(!t.is_active());

        let mut down = raw(ACTION_DOWN, 10.0, 10.0);
        down.button_state = BUTTON_PRIMARY;
        t.translate(down, 1.0, &mut events);
        t.on_touch_seen();
        assert!(t.is_active());
    }
}
