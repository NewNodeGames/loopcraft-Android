//! Touch ergonomics helper: turns a stationary long press into a right-click (`Secondary`)
//! so LoopCraft's context menus across the channel rack, piano roll, playlist, mixer and knobs
//! are reachable without a mouse.

use egui::{Event, Modifiers, PointerButton, Pos2, TouchId, TouchPhase};

/// Hold duration before a stationary touch opens a context menu.
pub const LONG_PRESS_SECS: f64 = 0.45;
/// Maximum pointer drift (in logical points) that still counts as stationary.
pub const MOVE_SLOP_PT: f32 = 12.0;

#[derive(Debug, Clone, Copy)]
struct ActivePress {
    origin: Pos2,
    latest: Pos2,
    started_at: f64,
    cancelled: bool,
    fired: bool,
}

/// Detects primary touch holds and synthesizes secondary-click events.
#[derive(Debug, Default)]
pub struct LongPressDetector {
    active: Option<ActivePress>,
    active_touches: Vec<TouchId>,
}

impl LongPressDetector {
    /// Cancels any in-progress touch hold (for example while a physical mouse is active).
    pub fn cancel(&mut self) {
        self.active = None;
        self.active_touches.clear();
    }

    /// Inspects incoming raw input events for this frame and returns synthetic events to append
    /// when a long press triggers, plus whether another frame should be scheduled soon.
    pub fn process(&mut self, events: &mut Vec<Event>, now: f64) -> Option<f64> {
        // Track active touch IDs across frames so a second finger landing on a later frame
        // (pinch zoom / two-finger pan) still cancels any pending long-press context menu.
        let mut multi_touch = self.active_touches.len() > 1;
        for event in events.iter() {
            if let Event::Touch { id, phase, .. } = *event {
                match phase {
                    TouchPhase::Start | TouchPhase::Move => {
                        if !self.active_touches.contains(&id) {
                            self.active_touches.push(id);
                        }
                    }
                    TouchPhase::End | TouchPhase::Cancel => {
                        self.active_touches.retain(|t| *t != id);
                    }
                }
                if self.active_touches.len() > 1 {
                    multi_touch = true;
                }
            }
        }
        if multi_touch
            && let Some(active) = self.active.as_mut()
        {
            active.cancelled = true;
        }

        let mut suppress_primary_release = false;
        for event in events.iter() {
            match *event {
                Event::PointerButton { pos, button: PointerButton::Primary, pressed: true, .. } => {
                    self.active = Some(ActivePress { origin: pos, latest: pos, started_at: now, cancelled: multi_touch, fired: false });
                }
                Event::PointerMoved(pos) => {
                    if let Some(active) = self.active.as_mut() {
                        active.latest = pos;
                        if active.origin.distance(pos) > MOVE_SLOP_PT {
                            active.cancelled = true;
                        }
                    }
                }
                Event::PointerButton { button: PointerButton::Primary, pressed: false, .. } | Event::PointerGone => {
                    if let Some(active) = self.active.take()
                        && active.fired
                    {
                        // Swallow the matching primary release so it does not immediately click or
                        // dismiss the context menu that just opened.
                        suppress_primary_release = true;
                    }
                }
                Event::Zoom(_) | Event::MouseWheel { .. } => {
                    if let Some(active) = self.active.as_mut() {
                        active.cancelled = true;
                    }
                }
                _ => {}
            }
        }

        if suppress_primary_release {
            events.retain(|e| !matches!(e, Event::PointerButton { button: PointerButton::Primary, pressed: false, .. }));
        }

        let Some(active) = self.active.as_mut() else {
            return None;
        };
        if active.cancelled || active.fired {
            return None;
        }
        let elapsed = now - active.started_at;
        if elapsed >= LONG_PRESS_SECS {
            active.fired = true;
            let pos = active.latest;
            events.push(Event::PointerButton { pos, button: PointerButton::Primary, pressed: false, modifiers: Modifiers::NONE });
            events.push(Event::PointerButton { pos, button: PointerButton::Secondary, pressed: true, modifiers: Modifiers::NONE });
            events.push(Event::PointerButton { pos, button: PointerButton::Secondary, pressed: false, modifiers: Modifiers::NONE });
            return None;
        }
        Some((LONG_PRESS_SECS - elapsed).max(0.016))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn primary(pos: Pos2, pressed: bool) -> Event {
        Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE }
    }

    #[test]
    fn stationary_hold_emits_secondary_click_and_suppresses_release() {
        let mut d = LongPressDetector::default();
        let p = Pos2::new(100.0, 80.0);
        let mut frame1 = vec![primary(p, true)];
        let wait = d.process(&mut frame1, 1.0);
        assert!(wait.is_some());

        let mut frame2 = Vec::new();
        assert!(d.process(&mut frame2, 1.5).is_none());
        assert!(frame2.iter().any(|e| matches!(e, Event::PointerButton { button: PointerButton::Secondary, pressed: true, .. })));
        assert!(frame2.iter().any(|e| matches!(e, Event::PointerButton { button: PointerButton::Secondary, pressed: false, .. })));

        let mut frame3 = vec![primary(p, false)];
        let _ = d.process(&mut frame3, 1.6);
        assert!(frame3.is_empty());
    }

    #[test]
    fn drag_cancels_long_press() {
        let mut d = LongPressDetector::default();
        let mut frame1 = vec![primary(Pos2::new(20.0, 20.0), true)];
        let _ = d.process(&mut frame1, 0.0);

        let mut frame2 = vec![Event::PointerMoved(Pos2::new(60.0, 20.0))];
        assert!(d.process(&mut frame2, 0.1).is_none());

        let mut frame3 = Vec::new();
        assert!(d.process(&mut frame3, 1.0).is_none());
        assert!(frame3.is_empty());
    }

    #[test]
    fn two_finger_touch_across_frames_cancels_long_press() {
        let mut d = LongPressDetector::default();
        let touch = |id: u64, phase: TouchPhase, pos: Pos2| Event::Touch {
            device_id: egui::TouchDeviceId(0),
            id: TouchId(id),
            phase,
            pos,
            force: None,
        };
        let p = Pos2::new(100.0, 80.0);
        let mut frame1 = vec![touch(0, TouchPhase::Start, p), primary(p, true)];
        let _ = d.process(&mut frame1, 0.0);

        let mut frame2 = vec![touch(1, TouchPhase::Start, Pos2::new(180.0, 80.0))];
        assert!(d.process(&mut frame2, 0.1).is_none());

        let mut frame3 = Vec::new();
        assert!(d.process(&mut frame3, 1.0).is_none());
        assert!(frame3.is_empty());
    }
}
