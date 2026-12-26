//! Window chrome rasterisation for GIF output: analytical Gaussian drop shadow,
//! glass rim highlight, rounded-corner masking, and macOS-style window bar controls.

use crate::{
    render_common::ViewportConfig,
    style::{WINDOW_BAR_COLORS, WindowBarStyle, window_bar_dot_inset, window_bar_dot_metrics},
};

use super::{
    TRANSPARENT_COLOR_INDEX,
    palette::{PaletteLookup, blend_rgb},
    raster::{draw_aa_circle_idx, draw_aa_ring_idx},
};

fn rounded_rect_sdf(px: u32, py: u32, x: f32, y: f32, w: f32, h: f32, r: f32) -> f32 {
    let cx = x + w * 0.5;
    let cy = y + h * 0.5;
    let hw = w * 0.5;
    let hh = h * 0.5;
    let qx = (px as f32 + 0.5 - cx).abs() - (hw - r);
    let qy = (py as f32 + 0.5 - cy).abs() - (hh - r);
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
}

/// Abramowitz & Stegun 7.1.26 approximation to `erf(x)` (max error < 1.5e-7).
fn erf_approx(x: f32) -> f32 {
    let sign = if x < 0.0 { -1.0 } else { 1.0 };
    let x = x.abs();
    let t = 1.0 / (1.0 + 0.3275911 * x);
    let y = 1.0
        - (((((1.061_405_4 * t - 1.453_152) * t) + 1.421_413_8) * t - 0.284_496_72) * t
            + 0.254_829_6)
            * t
            * (-x * x).exp();
    sign * y
}

/// Analytical 2D Gaussian drop-shadow alpha matching SVG's
/// `<feDropShadow dx="0" dy="10" stdDeviation="12" flood-opacity="0.45"/>`.
fn window_shadow_alpha(px: u32, py: u32, cfg: ViewportConfig) -> f32 {
    let margin = cfg.frame_style.margin_px as f32;
    let dy = (margin * 0.22).clamp(4.0, 10.0);
    let sigma = (margin * 0.26).clamp(4.0, 12.0);
    let inv_denom = 1.0 / (std::f32::consts::SQRT_2 * sigma);

    let r = cfg
        .frame_style
        .border_radius_px
        .min(cfg.frame_w / 2)
        .min(cfg.frame_h / 2) as f32;
    let corner_inset = (r * 0.15).min(2.5);

    let x0 = cfg.frame_x as f32 + corner_inset;
    let x1 = (cfg.frame_x + cfg.frame_w) as f32 - corner_inset;
    let y0 = cfg.frame_y as f32 + dy + corner_inset;
    let y1 = (cfg.frame_y + cfg.frame_h) as f32 + dy - corner_inset;

    let x = px as f32 + 0.5;
    let y = py as f32 + 0.5;

    let gx = 0.5 * (erf_approx((x1 - x) * inv_denom) - erf_approx((x0 - x) * inv_denom));
    let gy = 0.5 * (erf_approx((y1 - y) * inv_denom) - erf_approx((y0 - y) * inv_denom));
    (0.45 * gx * gy).clamp(0.0, 0.45)
}

pub(super) fn margin_pixel_idx(
    px: u32,
    py: u32,
    cfg: ViewportConfig,
    margin_idx: u8,
    palette_lookup: &mut PaletteLookup,
) -> u8 {
    if !cfg.frame_style.window_shadow || cfg.frame_style.margin_px == 0 {
        return margin_idx;
    }
    let alpha = window_shadow_alpha(px, py, cfg);
    if alpha < 0.008 {
        return margin_idx;
    }
    let rgb = blend_rgb([0, 0, 0], cfg.frame_style.margin_fill, alpha);
    palette_lookup.find(rgb)
}

pub(super) fn draw_window_shadow_idx(
    buf: &mut [u8],
    cfg: ViewportConfig,
    margin_idx: u8,
    palette_lookup: &mut PaletteLookup,
) {
    let margin = cfg.frame_style.margin_px as f32;
    let dy = (margin * 0.22).clamp(4.0, 10.0);
    let sigma = (margin * 0.26).clamp(4.0, 12.0);
    let reach = sigma * 3.5;
    let x0 = ((cfg.frame_x as f32 - reach).floor().max(0.0)) as u32;
    let x1 =
        ((cfg.frame_x as f32 + cfg.frame_w as f32 + reach).ceil()).min(cfg.canvas_w as f32) as u32;
    let y0 = ((cfg.frame_y as f32 + dy - reach).floor().max(0.0)) as u32;
    let y1 = ((cfg.frame_y as f32 + cfg.frame_h as f32 + dy + reach).ceil())
        .min(cfg.canvas_h as f32) as u32;

    for py in y0..y1 {
        for px in x0..x1 {
            // Skip interior of frame rect (painted immediately after).
            if px >= cfg.frame_x
                && px < cfg.frame_x + cfg.frame_w
                && py >= cfg.frame_y
                && py < cfg.frame_y + cfg.frame_h
            {
                continue;
            }
            let idx = (py * cfg.canvas_w + px) as usize;
            if idx < buf.len() {
                buf[idx] = margin_pixel_idx(px, py, cfg, margin_idx, palette_lookup);
            }
        }
    }
}

pub(super) fn draw_window_rim_idx(
    buf: &mut [u8],
    cfg: ViewportConfig,
    default_bg: [u8; 3],
    palette_lookup: &mut PaletteLookup,
) {
    let r = cfg
        .frame_style
        .border_radius_px
        .min(cfg.frame_w / 2)
        .min(cfg.frame_h / 2) as f32;
    let rim_idx = palette_lookup.find(blend_rgb([255, 255, 255], default_bg, 0.15));
    let x0 = cfg.frame_x;
    let x1 = cfg.frame_x + cfg.frame_w;
    let y0 = cfg.frame_y;
    let y1 = cfg.frame_y + cfg.frame_h;
    let r_u = r.ceil() as u32;

    // Straight edge segments (top, bottom, left, right).
    for x in (x0 + r_u)..x1.saturating_sub(r_u) {
        for y in [y0, y1.saturating_sub(1)] {
            let i = (y * cfg.canvas_w + x) as usize;
            if i < buf.len() {
                buf[i] = rim_idx;
            }
        }
    }
    for y in (y0 + r_u)..y1.saturating_sub(r_u) {
        for x in [x0, x1.saturating_sub(1)] {
            let i = (y * cfg.canvas_w + x) as usize;
            if i < buf.len() {
                buf[i] = rim_idx;
            }
        }
    }

    // Rounded corner rim arcs.
    if r_u > 0 {
        let x_left = (x0, (x0 + r_u + 1).min(x1));
        let x_right = (x1.saturating_sub(r_u + 1), x1);
        let y_top = (y0, (y0 + r_u + 1).min(y1));
        let y_bottom = (y1.saturating_sub(r_u + 1), y1);
        for (cy0, cy1) in [y_top, y_bottom] {
            for (cx0, cx1) in [x_left, x_right] {
                for py in cy0..cy1 {
                    for px in cx0..cx1 {
                        let d = rounded_rect_sdf(
                            px,
                            py,
                            cfg.frame_x as f32,
                            cfg.frame_y as f32,
                            cfg.frame_w as f32,
                            cfg.frame_h as f32,
                            r,
                        );
                        if (-1.15..=0.0).contains(&d) {
                            let i = (py * cfg.canvas_w + px) as usize;
                            if i < buf.len() {
                                buf[i] = rim_idx;
                            }
                        }
                    }
                }
            }
        }
    }
}

pub(super) fn inside_rounded_rect(x: u32, y: u32, cfg: ViewportConfig, radius: i64) -> bool {
    if radius == 0 {
        return true;
    }
    let x = x as i64;
    let y = y as i64;
    let left = cfg.frame_x as i64;
    let top = cfg.frame_y as i64;
    let right = (cfg.frame_x + cfg.frame_w - 1) as i64;
    let bottom = (cfg.frame_y + cfg.frame_h - 1) as i64;
    if (x >= left + radius && x <= right - radius) || (y >= top + radius && y <= bottom - radius) {
        return true;
    }
    let (cx, cy) = if x < left + radius && y < top + radius {
        (left + radius, top + radius)
    } else if x > right - radius && y < top + radius {
        (right - radius, top + radius)
    } else if x < left + radius && y > bottom - radius {
        (left + radius, bottom - radius)
    } else {
        (right - radius, bottom - radius)
    };
    let dx = x - cx;
    let dy = y - cy;
    dx * dx + dy * dy <= radius * radius
}

pub(super) fn draw_window_bar_idx(
    buf: &mut [u8],
    prev_buf: Option<&[u8]>,
    cfg: ViewportConfig,
    palette_lookup: &mut PaletteLookup,
    default_bg: [u8; 3],
) {
    let bar_h = cfg.bar_h;
    let (radius, gap) = window_bar_dot_metrics(bar_h);
    let inset = window_bar_dot_inset(bar_h, radius, cfg.frame_style.border_radius_px);
    let dots_w = radius * 2 * 3 + gap * 2;
    let style = cfg.frame_style.window_bar;
    let is_rings = matches!(style, WindowBarStyle::Rings | WindowBarStyle::RingsRight);
    let start_x = if style.align_right() {
        cfg.frame_x + cfg.frame_w.saturating_sub(dots_w + inset)
    } else {
        cfg.frame_x + inset
    };
    let cy = cfg.frame_y as f32 + bar_h as f32 / 2.0;
    for (idx, color) in WINDOW_BAR_COLORS.iter().enumerate() {
        let cx = (start_x + idx as u32 * (radius * 2 + gap) + radius) as f32;
        let color_idx = palette_lookup.find(*color);
        if is_rings {
            draw_aa_ring_idx(
                buf,
                prev_buf,
                palette_lookup,
                cfg.canvas_w,
                cfg.canvas_h,
                cx,
                cy,
                radius as f32,
                2.2,
                *color,
                color_idx,
                default_bg,
            );
        } else {
            draw_aa_circle_idx(
                buf,
                prev_buf,
                palette_lookup,
                cfg.canvas_w,
                cfg.canvas_h,
                cx,
                cy,
                radius as f32,
                *color,
                color_idx,
                default_bg,
            );
        }
    }
}

pub(super) fn mask_outside_rounded_rect_idx(
    buf: &mut [u8],
    w: u32,
    cfg: ViewportConfig,
    radius: u32,
    margin_idx: u8,
    palette_lookup: &mut PaletteLookup,
    only_modified: bool,
) {
    let r = radius.min(cfg.frame_w / 2).min(cfg.frame_h / 2);
    if r == 0 {
        return;
    }
    let radius_i64 = r as i64;
    let x_left = (cfg.frame_x, cfg.frame_x + r);
    let x_right = (cfg.frame_x + cfg.frame_w - r, cfg.frame_x + cfg.frame_w);
    let y_top = (cfg.frame_y, cfg.frame_y + r);
    let y_bottom = (cfg.frame_y + cfg.frame_h - r, cfg.frame_y + cfg.frame_h);

    for (y0, y1) in [y_top, y_bottom] {
        for (x0, x1) in [x_left, x_right] {
            for y in y0..y1 {
                for x in x0..x1 {
                    if !inside_rounded_rect(x, y, cfg, radius_i64) {
                        let i = (y * w + x) as usize;
                        if i < buf.len() && (!only_modified || buf[i] != TRANSPARENT_COLOR_INDEX) {
                            buf[i] = margin_pixel_idx(x, y, cfg, margin_idx, palette_lookup);
                        }
                    }
                }
            }
        }
    }
}
