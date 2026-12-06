//! Full-viewport engineering data grid backdrop and zoom scaling utilities.
//!
//! Draws a crisp technical blueprint coordinate grid (minor grid, major grid,
//! intersection crosshairs, atmospheric zenith sheen, and four corner
//! registration brackets) that scales smoothly with the active layout zoom.

use ely_gpui_component::theme::Mode;
use gpui::{
    AnyElement, Bounds, Hsla, IntoElement, PathBuilder, Pixels, Styled, canvas, point, px, rgba,
    size,
};

/// Supported global layout zoom steps (percentage).
pub const ZOOM_STEPS: &[u32] = &[75, 85, 90, 100, 110, 125, 140, 150];

/// Minimum and maximum interactive topology canvas zoom multipliers.
pub const CANVAS_ZOOM_MIN: f32 = 0.55;
pub const CANVAS_ZOOM_MAX: f32 = 2.80;

/// Step the global layout zoom percentage up (`delta > 0`) or down (`delta < 0`).
pub fn step_zoom(current: u32, delta: isize) -> u32 {
    let idx = ZOOM_STEPS
        .iter()
        .position(|&step| step >= current)
        .unwrap_or(ZOOM_STEPS.len().saturating_sub(1));
    let next = (idx as isize + delta).clamp(0, ZOOM_STEPS.len() as isize - 1) as usize;
    ZOOM_STEPS[next]
}

/// Clamp the interactive canvas zoom multiplier into a safe legible range.
pub fn clamp_canvas_zoom(zoom: f32) -> f32 {
    if !zoom.is_finite() {
        return 1.0;
    }
    zoom.clamp(CANVAS_ZOOM_MIN, CANVAS_ZOOM_MAX)
}

/// Convert a design pixel value at 100% into a scaled pixel value at `zoom_percent`.
pub fn scaled(base_px: f32, zoom_percent: u32) -> Pixels {
    px(base_px * (zoom_percent as f32 / 100.0))
}

/// Paint the continuous engineering data grid behind the entire desktop window.
pub fn engineering_grid_backdrop(mode: Mode, zoom_percent: u32) -> AnyElement {
    let dark = matches!(mode, Mode::Dark);
    let scale = (zoom_percent as f32 / 100.0).clamp(0.75, 1.5);

    canvas(
        |_, _, _| {},
        move |bounds: Bounds<Pixels>, _, window, _| {
            let origin_x = f32::from(bounds.origin.x);
            let origin_y = f32::from(bounds.origin.y);
            let width = f32::from(bounds.size.width);
            let height = f32::from(bounds.size.height);
            if width <= 1.0 || height <= 1.0 {
                return;
            }

            let (base_bg, sheen_outer, sheen_inner, minor_line, major_line, cross_color, bracket) =
                if dark {
                    (
                        Hsla::from(rgba(0x091e42ff)),
                        Hsla::from(rgba(0x11367040)),
                        Hsla::from(rgba(0x194b9436)),
                        Hsla::from(rgba(0x78b8ff11)),
                        Hsla::from(rgba(0x78b8ff22)),
                        Hsla::from(rgba(0x98ccff38)),
                        Hsla::from(rgba(0x88bef855)),
                    )
                } else {
                    (
                        Hsla::from(rgba(0xecf3faff)),
                        Hsla::from(rgba(0x0046a80a)),
                        Hsla::from(rgba(0x2990ff0e)),
                        Hsla::from(rgba(0x0046a810)),
                        Hsla::from(rgba(0x0046a820)),
                        Hsla::from(rgba(0x0046a836)),
                        Hsla::from(rgba(0x0046a855)),
                    )
                };

            // 1. Base blueprint canvas fill.
            window.paint_quad(gpui::fill(bounds, base_bg));

            // 2. Subtle atmospheric zenith glow centered on the upper-right stage.
            let glow_w = width * 0.72;
            let glow_h = height * 0.56;
            let glow_x = origin_x + width * 0.24;
            let glow_y = origin_y - height * 0.06;
            window.paint_quad(
                gpui::fill(
                    Bounds::new(point(px(glow_x), px(glow_y)), size(px(glow_w), px(glow_h))),
                    sheen_outer,
                )
                .corner_radii(px(glow_h * 0.5)),
            );
            let inner_w = width * 0.44;
            let inner_h = height * 0.34;
            window.paint_quad(
                gpui::fill(
                    Bounds::new(
                        point(px(origin_x + width * 0.38), px(origin_y + height * 0.04)),
                        size(px(inner_w), px(inner_h)),
                    ),
                    sheen_inner,
                )
                .corner_radii(px(inner_h * 0.5)),
            );

            // 3. Engineering minor & major coordinate grid.
            let minor_step = (24.0 * scale).max(14.0);
            let major_every = 4usize;

            let cols = (width / minor_step).ceil() as usize;
            let rows = (height / minor_step).ceil() as usize;

            for col in 0..=cols {
                let x = origin_x + col as f32 * minor_step;
                let is_major = col % major_every == 0;
                window.paint_quad(gpui::fill(
                    Bounds::new(point(px(x), px(origin_y)), size(px(1.0), px(height))),
                    if is_major { major_line } else { minor_line },
                ));
            }
            for row in 0..=rows {
                let y = origin_y + row as f32 * minor_step;
                let is_major = row % major_every == 0;
                window.paint_quad(gpui::fill(
                    Bounds::new(point(px(origin_x), px(y)), size(px(width), px(1.0))),
                    if is_major { major_line } else { minor_line },
                ));
            }

            // 4. Precision `+` ticks at major grid intersections.
            let arm = (3.5 * scale).max(2.5);
            let mut col = major_every;
            while col < cols {
                let x = origin_x + col as f32 * minor_step;
                let mut row = major_every;
                while row < rows {
                    let y = origin_y + row as f32 * minor_step;
                    window.paint_quad(gpui::fill(
                        Bounds::new(
                            point(px(x - arm), px(y)),
                            size(px(arm * 2.0 + 1.0), px(1.0)),
                        ),
                        cross_color,
                    ));
                    window.paint_quad(gpui::fill(
                        Bounds::new(
                            point(px(x), px(y - arm)),
                            size(px(1.0), px(arm * 2.0 + 1.0)),
                        ),
                        cross_color,
                    ));
                    row += major_every;
                }
                col += major_every;
            }

            // 5. Four corner L-shaped precision registration brackets (┌ ┐ └ ┘).
            let inset = 8.0 * scale;
            let leg = 10.0 * scale;
            let corners = [
                (origin_x + inset, origin_y + inset, 1.0_f32, 1.0_f32),
                (origin_x + width - inset, origin_y + inset, -1.0, 1.0),
                (origin_x + inset, origin_y + height - inset, 1.0, -1.0),
                (
                    origin_x + width - inset,
                    origin_y + height - inset,
                    -1.0,
                    -1.0,
                ),
            ];
            for (cx, cy, dx, dy) in corners {
                let mut path = PathBuilder::stroke(px(1.2));
                path.move_to(point(px(cx + dx * leg), px(cy)));
                path.line_to(point(px(cx), px(cy)));
                path.line_to(point(px(cx), px(cy + dy * leg)));
                if let Ok(built) = path.build() {
                    window.paint_path(built, bracket);
                }
            }
        },
    )
    .absolute()
    .inset_0()
    .size_full()
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::{CANVAS_ZOOM_MAX, CANVAS_ZOOM_MIN, clamp_canvas_zoom, step_zoom};

    #[test]
    fn zoom_steps_clamp_at_bounds() {
        assert_eq!(step_zoom(100, 1), 110);
        assert_eq!(step_zoom(100, -1), 90);
        assert_eq!(step_zoom(75, -1), 75);
        assert_eq!(step_zoom(150, 1), 150);
    }

    #[test]
    fn canvas_zoom_clamps_invalid_and_extreme_values() {
        assert_eq!(clamp_canvas_zoom(f32::NAN), 1.0);
        assert_eq!(clamp_canvas_zoom(0.1), CANVAS_ZOOM_MIN);
        assert_eq!(clamp_canvas_zoom(9.0), CANVAS_ZOOM_MAX);
        assert!((clamp_canvas_zoom(1.4) - 1.4).abs() < f32::EPSILON);
    }
}
