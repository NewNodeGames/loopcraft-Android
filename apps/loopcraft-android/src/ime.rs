//! Translates `GameActivity`'s `GameTextInput` buffer into `egui` keyboard/text events.
//!
//! `winit` 0.30 on `GameActivity` does not forward soft-keyboard composing edits from
//! `AndroidApp::text_input_state()` to `egui`. We mirror the previous buffer and diff it by
//! Unicode scalar values (`char`), emitting `Key::Backspace` for removed suffixes and
//! `Event::Text` / `Key::Enter` / `Key::Tab` for inserted characters.

use egui::{Event, Key, Modifiers};

/// Tracks the mirrored `GameTextInput` buffer across frames.
#[derive(Debug, Default)]
pub struct ImeBridge {
    buffer: Vec<char>,
    showing: bool,
}

impl ImeBridge {
    pub fn is_showing(&self) -> bool {
        self.showing
    }

    /// Updates keyboard visibility transition tracking. Returns `Some(true)` to show the soft
    /// keyboard, `Some(false)` to hide it, or `None` when unchanged.
    pub fn want_keyboard(&mut self, wants_input: bool) -> Option<bool> {
        if wants_input == self.showing {
            return None;
        }
        self.showing = wants_input;
        if !wants_input {
            self.buffer.clear();
        }
        Some(wants_input)
    }

    /// Resets the mirrored buffer (for example when clearing `GameTextInput` after hiding IME).
    pub fn reset(&mut self) {
        self.buffer.clear();
    }

    /// Diffs the latest `GameTextInput` buffer against the previous mirror and emits `egui` events.
    /// Returns `true` if `GameTextInput` should be cleared afterward (for example after Enter).
    pub fn diff(&mut self, latest: &str) -> (Vec<Event>, bool) {
        let next: Vec<char> = latest.chars().collect();
        let common = self.buffer.iter().zip(next.iter()).take_while(|(a, b)| a == b).count();
        let removed = self.buffer.len().saturating_sub(common);
        let added = next.get(common..).unwrap_or(&[]);

        let mut events = Vec::new();
        for _ in 0..removed {
            events.push(Event::Key {
                key: Key::Backspace,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            });
            events.push(Event::Key {
                key: Key::Backspace,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: Modifiers::NONE,
            });
        }

        let mut clear = false;
        let mut text_chunk = String::new();
        for &ch in added {
            match ch {
                '\n' | '\r' => {
                    flush_text(&mut text_chunk, &mut events);
                    push_tap(&mut events, Key::Enter);
                    clear = true;
                }
                '\t' => {
                    flush_text(&mut text_chunk, &mut events);
                    push_tap(&mut events, Key::Tab);
                    clear = true;
                }
                '\u{001b}' => {
                    flush_text(&mut text_chunk, &mut events);
                    push_tap(&mut events, Key::Escape);
                    clear = true;
                }
                '\u{0008}' | '\u{007f}' => {
                    flush_text(&mut text_chunk, &mut events);
                    push_tap(&mut events, Key::Backspace);
                }
                c if !c.is_control() => text_chunk.push(c),
                _ => {}
            }
        }
        flush_text(&mut text_chunk, &mut events);

        if clear {
            self.buffer.clear();
        } else {
            self.buffer = next;
        }
        (events, clear)
    }
}

fn flush_text(chunk: &mut String, events: &mut Vec<Event>) {
    if !chunk.is_empty() {
        events.push(Event::Text(std::mem::take(chunk)));
    }
}

fn push_tap(events: &mut Vec<Event>, key: Key) {
    events.push(Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers: Modifiers::NONE });
    events.push(Event::Key { key, physical_key: None, pressed: false, repeat: false, modifiers: Modifiers::NONE });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn diffs_insertions_deletions_and_utf8() {
        let mut ime = ImeBridge::default();
        let (ev, clear) = ime.diff("café");
        assert!(!clear);
        assert!(matches!(ev.as_slice(), [Event::Text(s)] if s == "café"));

        // Replace last accented char with ASCII 'e'.
        let (ev, clear) = ime.diff("cafe");
        assert!(!clear);
        assert_eq!(ev.len(), 3);
        assert!(matches!(ev[0], Event::Key { key: Key::Backspace, pressed: true, .. }));
        assert!(matches!(ev[1], Event::Key { key: Key::Backspace, pressed: false, .. }));
        assert!(matches!(&ev[2], Event::Text(s) if s == "e"));
    }

    #[test]
    fn newline_and_tab_emit_keys_and_request_clear() {
        let mut ime = ImeBridge::default();
        let (ev, clear) = ime.diff("Beat 1\n");
        assert!(clear);
        assert!(matches!(&ev[0], Event::Text(s) if s == "Beat 1"));
        assert!(matches!(ev[1], Event::Key { key: Key::Enter, pressed: true, .. }));
        assert!(matches!(ev[2], Event::Key { key: Key::Enter, pressed: false, .. }));
        // After clear the next character starts from an empty mirror.
        let (ev2, clear2) = ime.diff("A");
        assert!(!clear2);
        assert!(matches!(ev2.as_slice(), [Event::Text(s)] if s == "A"));
    }

    #[test]
    fn keyboard_visibility_transitions_once() {
        let mut ime = ImeBridge::default();
        assert_eq!(ime.want_keyboard(false), None);
        assert_eq!(ime.want_keyboard(true), Some(true));
        assert_eq!(ime.want_keyboard(true), None);
        let _ = ime.diff("abc");
        assert_eq!(ime.want_keyboard(false), Some(false));
        let (ev, _) = ime.diff("x");
        assert!(matches!(ev.as_slice(), [Event::Text(s)] if s == "x"));
    }
}
