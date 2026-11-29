//! Tooltip rendering for hovered elements with a `title` attribute.

use crate::layout::measure_text;
use crate::render::core::RenderState;
use crate::render::text::draw_text_ab_glyph;
use pwb_core::spec::Color;
use tiny_skia::{Color as SkiaColor, Paint, Pixmap, Rect};

/// Tooltip font size in CSS pixels. Browser chrome keeps a constant size on
/// every display; only the device-pixel ratio scales it.
const FONT_SIZE_CSS: f32 = 13.0;

/// Draw a small tooltip box near the mouse when the hovered element has a
/// `title` attribute.  Renders last (on top of everything).
pub fn draw_tooltip(
    pixmap: &mut Pixmap,
    title: &str,
    mx: f32,
    my: f32,
    viewport_w: u32,
    viewport_h: u32,
) {
    if title.is_empty() {
        return;
    }
    // The tooltip is browser chrome: a constant CSS size that is rasterized at
    // the display scale, so it stays crisp and the same physical size on a
    // laptop panel and a 4K monitor instead of growing with the viewport.
    let font_size = crate::dpi::px(FONT_SIZE_CSS);
    let text_w = measure_text(title, font_size);
    let pad = font_size * 0.5;
    // Keep the box inside the viewport, but never let the cap go negative (a
    // window narrower than the horizontal margin still needs a valid rect).
    let max_w = (viewport_w as f32 - crate::dpi::px(20.0)).max(font_size);
    let tip_w = (text_w + pad * 2.0).min(max_w);
    let tip_h = font_size + pad * 2.0;
    // Position below and to the right of the cursor, clamped to the viewport.
    let mut tip_x = mx + crate::dpi::px(12.0);
    let mut tip_y = my + crate::dpi::px(20.0);
    let margin = crate::dpi::px(4.0);
    if tip_x + tip_w > viewport_w as f32 - margin {
        tip_x = (viewport_w as f32 - tip_w - margin).max(margin);
    }
    if tip_y + tip_h > viewport_h as f32 - margin {
        tip_y = (my - tip_h - margin).max(margin);
    }
    let tip_rect = Rect::from_xywh(tip_x, tip_y, tip_w, tip_h).unwrap();
    // Background.
    {
        let mut paint = Paint::default();
        paint.set_color(SkiaColor::from_rgba8(40, 40, 40, 240));
        pixmap.fill_rect(tip_rect, &paint, tiny_skia::Transform::identity(), None);
    }
    // Border (four 1px rects — tiny_skia Paint has no stroke mode).
    {
        let mut paint = Paint::default();
        paint.set_color(SkiaColor::from_rgba8(80, 80, 80, 255));
        let t = 1.0;
        // top
        if let Some(r) = Rect::from_xywh(tip_x, tip_y, tip_w, t) {
            pixmap.fill_rect(r, &paint, tiny_skia::Transform::identity(), None);
        }
        // bottom
        if let Some(r) = Rect::from_xywh(tip_x, tip_y + tip_h - t, tip_w, t) {
            pixmap.fill_rect(r, &paint, tiny_skia::Transform::identity(), None);
        }
        // left
        if let Some(r) = Rect::from_xywh(tip_x, tip_y, t, tip_h) {
            pixmap.fill_rect(r, &paint, tiny_skia::Transform::identity(), None);
        }
        // right
        if let Some(r) = Rect::from_xywh(tip_x + tip_w - t, tip_y, t, tip_h) {
            pixmap.fill_rect(r, &paint, tiny_skia::Transform::identity(), None);
        }
    }
    // Text.
    draw_text_ab_glyph(
        pixmap,
        title,
        tip_x + pad,
        tip_y + pad,
        font_size,
        Color {
            r: 230,
            g: 230,
            b: 230,
            a: 255,
        },
        0,
        &crate::render::TextSelection::default(),
        RenderState::identity(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Painted tooltip extent `(width, height)` for a viewport.
    fn tooltip_extent(viewport_w: u32, viewport_h: u32) -> (u32, u32) {
        let mut pixmap = Pixmap::new(viewport_w, viewport_h).unwrap();
        draw_tooltip(&mut pixmap, "Hello tip", 10.0, 10.0, viewport_w, viewport_h);
        let (mut min_x, mut min_y) = (u32::MAX, u32::MAX);
        let (mut max_x, mut max_y) = (0, 0);
        for y in 0..viewport_h {
            for x in 0..viewport_w {
                if pixmap.pixel(x, y).is_some_and(|p| p.alpha() > 0) {
                    min_x = min_x.min(x);
                    min_y = min_y.min(y);
                    max_x = max_x.max(x);
                    max_y = max_y.max(y);
                }
            }
        }
        (max_x - min_x + 1, max_y - min_y + 1)
    }

    #[test]
    fn tooltip_is_viewport_independent() {
        // Same CSS size on a small window and a 4K-sized viewport at 1x.
        assert_eq!(tooltip_extent(400, 300), tooltip_extent(3840, 2160));
    }

    #[test]
    fn tooltip_scales_with_device_pixel_ratio() {
        let original = crate::dpi::scale();
        let base = tooltip_extent(800, 600);
        crate::dpi::set_scale(2.0);
        let hidpi = tooltip_extent(1600, 1200);
        crate::dpi::set_scale(original);

        // Rasterized glyph bounds can be off by a pixel, but the box as a whole
        // must double at 2x instead of staying fixed or quadrupling.
        let close = |a: u32, b: u32| (a as i64 - b as i64).abs() <= 2;
        assert!(
            close(hidpi.0, base.0 * 2) && close(hidpi.1, base.1 * 2),
            "1x {:?} should map to 2x {:?}",
            base,
            hidpi
        );
    }
}
