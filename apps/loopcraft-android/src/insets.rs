//! Safe-area insets (display cutouts, status bar, navigation bar, IME keyboard) and adaptive
//! landscape scaling for Android tablets and phones.

use egui::{Rect, pos2};

/// Raw Android window insets in physical pixels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PhysicalInsets {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
    pub ime_bottom: i32,
}

impl PhysicalInsets {
    pub fn clamped(left: i32, top: i32, right: i32, bottom: i32, ime_bottom: i32) -> Self {
        Self {
            left: left.max(0),
            top: top.max(0),
            right: right.max(0),
            bottom: bottom.max(0),
            ime_bottom: ime_bottom.max(0),
        }
    }

    /// Computes the safe content rect inside `full` (in logical points) given the active
    /// `pixels_per_point`. Guarantees a positive usable area even when the IME is tall.
    pub fn safe_rect(self, full: Rect, pixels_per_point: f32) -> Rect {
        let ppp = if pixels_per_point.is_finite() && pixels_per_point > 0.1 { pixels_per_point } else { 1.0 };
        let bottom_px = self.bottom.max(self.ime_bottom);
        let left = (self.left as f32 / ppp).clamp(0.0, (full.width() * 0.25).max(0.0));
        let right = (self.right as f32 / ppp).clamp(0.0, (full.width() * 0.25).max(0.0));
        let top = (self.top as f32 / ppp).clamp(0.0, (full.height() * 0.25).max(0.0));
        // Reserve up to 55% height for the soft keyboard so dialogs stay usable without collapsing to zero.
        let bottom = (bottom_px as f32 / ppp).clamp(0.0, (full.height() * 0.55).max(0.0));

        let min_x = full.left() + left;
        let min_y = full.top() + top;
        let max_x = (full.right() - right).max(min_x + 1.0);
        let max_y = (full.bottom() - bottom).max(min_y + 1.0);
        Rect::from_min_max(pos2(min_x, min_y), pos2(max_x, max_y))
    }
}

/// Logical desktop workspace dimensions LoopCraft is tuned for.
const TARGET_LOGICAL_WIDTH: f64 = 1080.0;
const TARGET_LOGICAL_HEIGHT: f64 = 600.0;

/// Suggests a default interface scale (`SystemSight::text_scale`) for landscape tablets and phones.
///
/// On wide tablets, respects the user's Android font scale (clamped to readable bounds).
/// On compact landscape phones where native density leaves fewer than ~1080×600 logical points,
/// scales down gracefully (down to 0.55) so the toolbar, rack, playlist and mixer fit on screen
/// without clipping. Users can always override this in LoopCraft's Settings ▸ General.
pub fn recommended_scale(screen_px: (u32, u32), native_ppp: f32, font_scale: f32) -> f64 {
    let ppp = if native_ppp.is_finite() && native_ppp > 0.1 { f64::from(native_ppp) } else { 1.0 };
    let font = if font_scale.is_finite() && font_scale > 0.1 { f64::from(font_scale).clamp(0.85, 1.35) } else { 1.0 };
    let (w_px, h_px) = (f64::from(screen_px.0), f64::from(screen_px.1));
    if w_px <= 0.0 || h_px <= 0.0 {
        return font;
    }
    let logical_w = w_px / ppp;
    let logical_h = h_px / ppp;
    let fit_w = logical_w / TARGET_LOGICAL_WIDTH;
    let fit_h = logical_h / TARGET_LOGICAL_HEIGHT;
    let fit = fit_w.min(fit_h);
    if fit < 1.0 {
        fit.clamp(0.55, 1.0)
    } else {
        font
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::vec2;

    #[test]
    fn safe_rect_respects_cutouts_and_ime_without_collapsing() {
        let full = Rect::from_min_size(pos2(0.0, 0.0), vec2(1080.0, 540.0));
        let insets = PhysicalInsets::clamped(96, 48, 0, 24, 520);
        let safe = insets.safe_rect(full, 2.0);
        assert!((safe.left() - 48.0).abs() < 0.01);
        assert!((safe.top() - 24.0).abs() < 0.01);
        assert!((safe.right() - 1080.0).abs() < 0.01);
        // IME 520px / 2.0 = 260pt <= 55% of 540pt (297pt)
        assert!((safe.bottom() - 280.0).abs() < 0.01);

        // Huge bogus IME value is clamped cleanly.
        let extreme = PhysicalInsets::clamped(5000, 5000, 5000, 5000, 9000);
        let clamped = extreme.safe_rect(full, 1.0);
        assert!(clamped.width() >= 1.0 && clamped.height() >= 1.0);
    }

    #[test]
    fn landscape_phone_scales_down_while_tablet_keeps_font_scale() {
        // Phone: 2400x1080 at 2.75x (~873x393 dp)
        let phone = recommended_scale((2400, 1080), 2.75, 1.0);
        assert!(phone < 0.8 && phone >= 0.55, "phone scale: {phone}");

        // Tablet: 2560x1600 at 2.0x (1280x800 dp)
        let tablet = recommended_scale((2560, 1600), 2.0, 1.15);
        assert!((tablet - 1.15).abs() < 0.01, "tablet scale: {tablet}");
    }
}
