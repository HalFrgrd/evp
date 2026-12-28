//! Glyph, cell, mouse cursor, and braille rasterisation into the indexed GIF canvas.

use std::collections::HashMap;

use ab_glyph::{Font, Glyph, GlyphId, PxScale, ScaleFont};
use unicode_width::UnicodeWidthStr;

use crate::{
    font::FontSet,
    recording::{CellSnap, ImageData, ImageLayer, ImagePlacement, RawFrame, style_flags},
    render_common::{ViewportConfig, is_box_drawing, is_braille},
};

use super::{
    TRANSPARENT_COLOR_INDEX,
    chrome::{
        draw_window_bar_idx, draw_window_rim_idx, draw_window_shadow_idx, inside_rounded_rect,
        margin_pixel_idx, mask_outside_rounded_rect_idx,
    },
    palette::{PaletteLookup, blend_rgb, dim_color},
};

const MOUSE_POINTER_WIDTH: u32 = 12;
const MOUSE_POINTER_HEIGHT: u32 = 19;

const MOUSE_RIPPLE_CLICK_RADIUS: u32 = 16;
const MOUSE_RIPPLE_DRAG_RADIUS: u32 = 32;
const MOUSE_RIPPLE_MAX_RADIUS: i32 = 48; // Bounding box padding for mouse updates

/// Cache key identifying a rasterised glyph outline.
#[derive(Hash, Eq, PartialEq)]
pub(super) struct GlyphCacheKey {
    /// Index into [`FontSet::fonts`].
    font_idx: u16,
    /// ab_glyph glyph identifier within the face.
    glyph_id: u16,
    /// Uniform px-scale as `f32` bits (we only use uniform scales).
    scale_bits_x: u32,
    scale_bits_y: u32,
}

/// Colour-independent coverage mask for one rasterised glyph.
///
/// Storing coverage separately from colour lets the same cached bitmap be
/// blended with any foreground colour without re-rasterising.
pub(super) struct GlyphBitmap {
    /// Horizontal pixel offset from the pen position to the bitmap's left
    /// edge (equal to `px_bounds().min.x` rounded to integer).
    offset_x: i32,
    /// Vertical pixel offset from the baseline to the bitmap's top edge
    /// (equal to `px_bounds().min.y` rounded to integer).
    offset_y: i32,
    width: u32,
    height: u32,
    /// Per-pixel coverage quantized to `0..=255` in row-major order [height × width].
    pixels: Vec<u8>,
}

/// Half-open pixel rectangle `[min_x, max_x) × [min_y, max_y)`.
#[derive(Clone, Copy, Debug)]
pub(super) struct PixelRect {
    pub(super) min_x: u32,
    pub(super) min_y: u32,
    pub(super) max_x: u32,
    pub(super) max_y: u32,
}

impl PixelRect {
    #[inline]
    fn union_into(dst: &mut Option<Self>, x: u32, y: u32, w: u32, h: u32, cw: u32, ch: u32) {
        if w == 0 || h == 0 || x >= cw || y >= ch {
            return;
        }
        let max_x = x.saturating_add(w).min(cw);
        let max_y = y.saturating_add(h).min(ch);
        if max_x <= x || max_y <= y {
            return;
        }
        match dst {
            Some(r) => {
                r.min_x = r.min_x.min(x);
                r.min_y = r.min_y.min(y);
                r.max_x = r.max_x.max(max_x);
                r.max_y = r.max_y.max(max_y);
            }
            None => {
                *dst = Some(Self {
                    min_x: x,
                    min_y: y,
                    max_x,
                    max_y,
                });
            }
        }
    }
}

/// O(1) direct-indexed glyph cache for printable ASCII (`0x20..=0x7E`) across the
/// 4 bold/italic primary style combinations, bypassing `select_for_char` and `HashMap`
/// hashing for the common case.
pub(super) struct AsciiGlyphCache {
    /// `[style_bucket][ascii - 0x20]`: `None` = not yet populated, `Some(bm_opt)` = cached.
    entries: [[Option<Option<GlyphBitmap>>; 95]; 4],
}

impl AsciiGlyphCache {
    pub(super) fn new() -> Self {
        Self {
            entries: std::array::from_fn(|_| std::array::from_fn(|_| None)),
        }
    }

    #[inline]
    fn get_or_insert(
        &mut self,
        style_bucket: usize,
        ascii_byte: u8,
        flags: u8,
        font_set: &FontSet,
        scale: PxScale,
    ) -> Option<&GlyphBitmap> {
        let slot = &mut self.entries[style_bucket][(ascii_byte - 0x20) as usize];
        if slot.is_none() {
            let ch = ascii_byte as char;
            let (_, font) = font_set.select_for_char(flags, ch);
            let glyph_id = font.glyph_id(ch);
            let glyph: Glyph = glyph_id.with_scale(scale);
            *slot = Some(font.outline_glyph(glyph).map(|outline| {
                let bounds = outline.px_bounds();
                let w = bounds.width().round() as u32;
                let h = bounds.height().round() as u32;
                let mut pixels = vec![0u8; (w * h) as usize];
                outline.draw(|gx, gy, coverage| {
                    let i = (gy * w + gx) as usize;
                    if i < pixels.len() {
                        let q = (coverage * 5.0 + 0.5).clamp(0.0, 5.0) as u8;
                        pixels[i] = q * 51;
                    }
                });
                GlyphBitmap {
                    offset_x: bounds.min.x.round() as i32,
                    offset_y: bounds.min.y.round() as i32,
                    width: w,
                    height: h,
                    pixels,
                }
            }));
        }
        slot.as_ref().and_then(|opt| opt.as_ref())
    }
}

/// Per-session glyph rasterisation cache.
///
/// Maps a `(font_idx, glyph_id, scale)` key to either `None` (the glyph has
/// no visible outline — e.g. space) or `Some(bitmap)` with coverage data that
/// can be blended with any foreground colour.
pub(super) type GlyphCache = HashMap<GlyphCacheKey, Option<GlyphBitmap>>;

fn cell_is_wide(cell: &CellSnap) -> bool {
    !cell.text.is_empty() && !cell.text.is_ascii() && UnicodeWidthStr::width(cell.text.as_str()) > 1
}

#[allow(clippy::too_many_arguments)]
pub(super) fn rasterize_raw_frame_idx(
    buf: &mut [u8],
    prev_buf: Option<&[u8]>,
    curr: &RawFrame,
    prev: Option<&RawFrame>,
    font_set: &FontSet,
    title_font_set: &FontSet,
    scale: PxScale,
    baseline: u32,
    cfg: ViewportConfig,
    glyph_cache: &mut GlyphCache,
    ascii_cache: &mut AsciiGlyphCache,
    palette_lookup: &mut PaletteLookup,
    dirty: &mut Vec<bool>,
    fallback_scales: &mut Vec<Option<PxScale>>,
    custom_title: Option<&str>,
    custom_title_fs: Option<f32>,
) -> Option<PixelRect> {
    let cell_w = cfg.cell_width_px.max(1);
    let cell_h = cfg.cell_height_px.max(1);

    let default_bg_idx = palette_lookup.find(curr.default_bg);
    let margin_idx = palette_lookup.find(cfg.frame_style.margin_fill);

    let mut dirty_rect: Option<PixelRect> = None;

    if prev.is_none() {
        fill_rect_idx(
            buf,
            cfg.canvas_w,
            0,
            0,
            cfg.canvas_w,
            cfg.canvas_h,
            margin_idx,
        );
        if cfg.frame_style.window_shadow && cfg.frame_style.margin_px > 0 {
            draw_window_shadow_idx(buf, cfg, margin_idx, palette_lookup);
        }
        fill_rect_idx(
            buf,
            cfg.canvas_w,
            cfg.frame_x,
            cfg.frame_y,
            cfg.frame_w,
            cfg.frame_h,
            default_bg_idx,
        );
        dirty_rect = Some(PixelRect {
            min_x: 0,
            min_y: 0,
            max_x: cfg.canvas_w,
            max_y: cfg.canvas_h,
        });
    }

    // Precompute mouse bounding boxes once per frame (0, 1, or 2 rects).
    let mut mouse_rects = [(0i32, 0i32, 0i32, 0i32); 2];
    let mut mouse_rect_count = 0usize;
    for (m_col, m_row, _) in [curr.mouse_cursor, prev.and_then(|p| p.mouse_cursor)]
        .into_iter()
        .flatten()
    {
        let cx = (cfg.content_x as f32 + m_col * cell_w as f32 + cell_w as f32 / 2.0) as i32;
        let cy = (cfg.content_y as f32 + m_row * cell_h as f32 + cell_h as f32 / 2.0) as i32;
        mouse_rects[mouse_rect_count] = (
            cx - MOUSE_RIPPLE_MAX_RADIUS,
            cx + MOUSE_RIPPLE_MAX_RADIUS,
            cy - MOUSE_RIPPLE_MAX_RADIUS,
            cy + MOUSE_RIPPLE_MAX_RADIUS,
        );
        mouse_rect_count += 1;
    }

    // Restore margin/border/padding pixels under the mouse cursor areas (current and previous)
    // to erase any pointer/ripple artifacts overlapping the margins or borders/padding.
    // We do this before rendering cells and the window bar so that we don't accidentally
    // overwrite newly rendered cells or window bar elements.
    if prev.is_some() && mouse_rect_count > 0 {
        let radius = cfg
            .frame_style
            .border_radius_px
            .min(cfg.frame_w / 2)
            .min(cfg.frame_h / 2) as i64;

        for &(rx_min, rx_max, ry_min, ry_max) in &mouse_rects[..mouse_rect_count] {
            let x_min = rx_min.max(0) as u32;
            let x_max = rx_max.min(cfg.canvas_w as i32 - 1).max(0) as u32;
            let y_min = ry_min.max(0) as u32;
            let y_max = ry_max.min(cfg.canvas_h as i32 - 1).max(0) as u32;
            PixelRect::union_into(
                &mut dirty_rect,
                x_min,
                y_min,
                x_max.saturating_sub(x_min) + 1,
                y_max.saturating_sub(y_min) + 1,
                cfg.canvas_w,
                cfg.canvas_h,
            );

            for py in y_min..=y_max {
                for px in x_min..=x_max {
                    let in_frame = px >= cfg.frame_x
                        && px < cfg.frame_x + cfg.frame_w
                        && py >= cfg.frame_y
                        && py < cfg.frame_y + cfg.frame_h;

                    let is_margin = if !in_frame {
                        true
                    } else if radius > 0 {
                        !inside_rounded_rect(px, py, cfg, radius)
                    } else {
                        false
                    };

                    let i = (py * cfg.canvas_w + px) as usize;
                    if i < buf.len() {
                        if is_margin {
                            buf[i] = margin_pixel_idx(px, py, cfg, margin_idx, palette_lookup);
                        } else {
                            let in_cells = px >= cfg.content_x
                                && px < cfg.content_x + curr.cols as u32 * cell_w
                                && py >= cfg.content_y
                                && py < cfg.content_y + curr.rows as u32 * cell_h;

                            if !in_cells {
                                buf[i] = default_bg_idx;
                            }
                        }
                    }
                }
            }
        }
    }

    let title = custom_title.or(curr.title.as_deref());
    let prev_title = custom_title.or(prev.and_then(|p| p.title.as_deref()));
    let mut title_changed = prev.is_none() || title != prev_title;
    if !title_changed && cfg.frame_style.window_bar.enabled() && mouse_rect_count > 0 {
        for &(_, _, ry_min, _) in &mouse_rects[..mouse_rect_count] {
            if ry_min < (cfg.frame_y + cfg.bar_h) as i32 {
                title_changed = true;
                break;
            }
        }
    }
    if title_changed && cfg.frame_style.window_bar.enabled() {
        fill_rect_idx(
            buf,
            cfg.canvas_w,
            cfg.frame_x,
            cfg.frame_y,
            cfg.frame_w,
            cfg.bar_h,
            default_bg_idx,
        );
        PixelRect::union_into(
            &mut dirty_rect,
            0,
            cfg.frame_y,
            cfg.canvas_w,
            cfg.bar_h + 4,
            cfg.canvas_w,
            cfg.canvas_h,
        );
        draw_window_bar_idx(buf, prev_buf, cfg, palette_lookup, curr.default_bg);
        if let Some(t) = title
            && !t.is_empty()
        {
            let title_fs = custom_title_fs.unwrap_or_else(|| (cfg.bar_h as f32 * 0.765).max(17.0));
            let title_scale = PxScale::from(title_fs);
            let text_w = string_width(t, title_font_set, title_scale);

            let cx = cfg.frame_x as f32 + cfg.frame_w as f32 / 2.0;
            let start_x = (cx - text_w / 2.0).max(cfg.frame_x as f32);

            let cy = cfg.frame_y as f32 + cfg.bar_h as f32 / 2.0;
            let (_, font) = title_font_set.select_for_char(0, 'M');
            let scaled = font.as_scaled(title_scale);
            let baseline_y = cy + (scaled.ascent() + scaled.descent()) / 2.0;

            draw_string_idx(
                buf,
                prev_buf,
                palette_lookup,
                cfg.canvas_w,
                cfg.canvas_h,
                start_x as u32,
                baseline_y as u32,
                t,
                title_font_set,
                title_scale,
                [142, 142, 147],
                glyph_cache,
                curr.default_bg,
            );
        }
    }

    let rows = curr.rows as usize;
    let cols = curr.cols as usize;
    let max_render_cols =
        ((cfg.frame_x + cfg.frame_w).saturating_sub(cfg.content_x) / cell_w) as usize;
    let max_render_rows =
        ((cfg.frame_y + cfg.frame_h).saturating_sub(cfg.content_y) / cell_h) as usize;
    let render_cols = cols.min(max_render_cols);
    let render_rows = rows.min(max_render_rows);
    let num_cells = rows * cols;
    dirty.clear();
    dirty.resize(num_cells, false);

    match prev {
        None => {
            dirty[..num_cells.min(curr.cells.len())].fill(true);
        }
        Some(prev) => {
            let same_grid = prev.cols == curr.cols && prev.rows == curr.rows;
            let prev_len = prev.cells.len();
            let curr_len = curr.cells.len();

            if same_grid && prev_len >= num_cells && curr_len >= num_cells {
                for idx in 0..num_cells {
                    if curr.cells[idx] != prev.cells[idx] {
                        dirty[idx] = true;
                    }
                }
            } else {
                // Grid dimensions changed (mid-session `Resize`): clear the
                // content interior to the terminal background so any shrunk
                // columns/rows don't leave ghost cells behind, then repaint all
                // visible cells.
                let clear_w = (cfg.frame_x + cfg.frame_w)
                    .saturating_sub(cfg.frame_style.padding_px)
                    .saturating_sub(cfg.content_x);
                let clear_h = (cfg.frame_y + cfg.frame_h)
                    .saturating_sub(cfg.frame_style.padding_px)
                    .saturating_sub(cfg.content_y);
                fill_rect_idx(
                    buf,
                    cfg.canvas_w,
                    cfg.content_x,
                    cfg.content_y,
                    clear_w,
                    clear_h,
                    default_bg_idx,
                );
                PixelRect::union_into(
                    &mut dirty_rect,
                    cfg.content_x,
                    cfg.content_y,
                    clear_w,
                    clear_h,
                    cfg.canvas_w,
                    cfg.canvas_h,
                );
                dirty[..num_cells.min(curr_len)].fill(true);
            }

            if curr.cursor != prev.cursor {
                for cursor in [curr.cursor, prev.cursor].into_iter().flatten() {
                    let (cc, cr) = (cursor.0 as usize, cursor.1 as usize);
                    if cr < rows && cc < cols {
                        let idx = cr * cols + cc;
                        if idx < curr_len {
                            dirty[idx] = true;
                        }
                    }
                }
            }

            if mouse_rect_count > 0 {
                for &(x_min, x_max, y_min, y_max) in &mouse_rects[..mouse_rect_count] {
                    let c0 = ((x_min - cfg.content_x as i32).max(0) as u32 / cell_w) as usize;
                    let c1 = ((x_max - cfg.content_x as i32).max(0) as u32)
                        .div_ceil(cell_w)
                        .min(cols as u32) as usize;
                    let r0 = ((y_min - cfg.content_y as i32).max(0) as u32 / cell_h) as usize;
                    let r1 = ((y_max - cfg.content_y as i32).max(0) as u32)
                        .div_ceil(cell_h)
                        .min(rows as u32) as usize;
                    for row in r0..r1 {
                        for col in c0..c1 {
                            let idx = row * cols + col;
                            if idx < curr_len {
                                dirty[idx] = true;
                            }
                        }
                    }
                }
            }

            // Mark cells intersecting changed/moved/removed Kitty image placements dirty.
            let images_changed = prev.image_placements != curr.image_placements;
            if images_changed {
                let mark_placements = |placements: &[ImagePlacement], dirty: &mut [bool]| {
                    for pl in placements {
                        let c0 = (pl.x_px.max(0) as u32 / cell_w) as usize;
                        let c1 = (pl.x_px.saturating_add(pl.width_px as i32).max(0) as u32)
                            .div_ceil(cell_w)
                            .min(cols as u32) as usize;
                        let r0 = (pl.y_px.max(0) as u32 / cell_h) as usize;
                        let r1 = (pl.y_px.saturating_add(pl.height_px as i32).max(0) as u32)
                            .div_ceil(cell_h)
                            .min(rows as u32) as usize;
                        for row in r0..r1 {
                            for col in c0..c1 {
                                let idx = row * cols + col;
                                if idx < curr_len {
                                    dirty[idx] = true;
                                }
                            }
                        }
                    }
                };
                mark_placements(&prev.image_placements, dirty);
                mark_placements(&curr.image_placements, dirty);
            }

            // If a cell overlapped by a BelowBackground/BelowText image is dirty,
            // mark the image's full cell footprint dirty so re-blitting the image
            // cleanly repaints all text/backgrounds stacked above it.
            for pl in &curr.image_placements {
                if pl.layer == ImageLayer::AboveText {
                    continue;
                }
                let c0 = (pl.x_px.max(0) as u32 / cell_w) as usize;
                let c1 = (pl.x_px.saturating_add(pl.width_px as i32).max(0) as u32)
                    .div_ceil(cell_w)
                    .min(cols as u32) as usize;
                let r0 = (pl.y_px.max(0) as u32 / cell_h) as usize;
                let r1 = (pl.y_px.saturating_add(pl.height_px as i32).max(0) as u32)
                    .div_ceil(cell_h)
                    .min(rows as u32) as usize;
                let mut any_dirty = false;
                'scan: for row in r0..r1 {
                    for col in c0..c1 {
                        let idx = row * cols + col;
                        if idx < curr_len && dirty[idx] {
                            any_dirty = true;
                            break 'scan;
                        }
                    }
                }
                if any_dirty {
                    for row in r0..r1 {
                        for col in c0..c1 {
                            let idx = row * cols + col;
                            if idx < curr_len {
                                dirty[idx] = true;
                            }
                        }
                    }
                }
            }

            // Wide glyphs at `col` spill into `col + 1`; keep wide pairs dirty together
            // so redrawing `col + 1` re-rasters the wide glyph at `col` as well.
            for row in 0..rows {
                let row_off = row * cols;
                let prev_row_off = row * prev.cols as usize;
                for col in 0..cols.saturating_sub(1) {
                    let idx = row_off + col;
                    if !dirty[idx] && !dirty[idx + 1] {
                        continue;
                    }
                    let curr_wide = idx < curr_len && cell_is_wide(&curr.cells[idx]);
                    let prev_wide = {
                        let p_idx = prev_row_off + col;
                        p_idx < prev_len && cell_is_wide(&prev.cells[p_idx])
                    };
                    if curr_wide || prev_wide {
                        dirty[idx] = true;
                        dirty[idx + 1] = true;
                    }
                }
            }
        }
    }

    let resolve_cell_colors = |col: usize, row: usize, cell: &CellSnap| -> ([u8; 3], [u8; 3]) {
        let (mut fg, mut bg) = (cell.fg, cell.bg);
        if cell.flags & style_flags::INVERSE != 0 {
            std::mem::swap(&mut fg, &mut bg);
        }
        if cell.flags & style_flags::DIM != 0 {
            fg = dim_color(fg, bg);
        }
        if curr.cursor == Some((col as u16, row as u16)) {
            bg = curr.cursor_color.unwrap_or(curr.default_fg);
            fg = curr.cursor_accent.unwrap_or(curr.default_bg);
        }
        (fg, bg)
    };

    let primary_reg = font_set.regular.first().copied();
    let primary_bold = font_set.bold.first().copied();
    let primary_italic = font_set.italic.first().copied();
    let primary_bi = font_set.bold_italic.first().copied();
    let ref_h = {
        let (_, font_ref) = font_set.select_for_char(0, 'M');
        let scaled_ref = font_ref.as_scaled(scale);
        scaled_ref.ascent() - scaled_ref.descent()
    };

    // Determine which Kitty placements need blitting on this frame (zero work
    // on frames without images).
    let images_changed = prev.is_none_or(|p| p.image_placements != curr.image_placements);
    let placement_needs_blit = |pl: &ImagePlacement| -> bool {
        if images_changed {
            return true;
        }
        let c0 = (pl.x_px.max(0) as u32 / cell_w) as usize;
        let c1 = (pl.x_px.saturating_add(pl.width_px as i32).max(0) as u32)
            .div_ceil(cell_w)
            .min(cols as u32) as usize;
        let r0 = (pl.y_px.max(0) as u32 / cell_h) as usize;
        let r1 = (pl.y_px.saturating_add(pl.height_px as i32).max(0) as u32)
            .div_ceil(cell_h)
            .min(rows as u32) as usize;
        for row in r0..r1 {
            for col in c0..c1 {
                let idx = row * cols + col;
                if idx < dirty.len() && dirty[idx] {
                    return true;
                }
            }
        }
        false
    };

    let has_below_bg = curr
        .image_placements
        .iter()
        .any(|p| p.layer == ImageLayer::BelowBackground);
    let has_below_text = curr
        .image_placements
        .iter()
        .any(|p| p.layer == ImageLayer::BelowText);
    let has_above_text = curr
        .image_placements
        .iter()
        .any(|p| p.layer == ImageLayer::AboveText);

    // Pass 0 + Pass 1: paint dirty cell backgrounds (with BelowBackground Kitty
    // images sandwiched between default terminal background and explicit cell bg).
    let mut cell_min_col = usize::MAX;
    let mut cell_max_col = 0usize;
    let mut cell_min_row = usize::MAX;
    let mut cell_max_row = 0usize;

    if has_below_bg {
        for row in 0..render_rows {
            let row_off = row * cols;
            let y = cfg.content_y + row as u32 * cell_h;
            for col in 0..render_cols {
                let idx = row_off + col;
                if idx >= curr.cells.len() || !dirty[idx] {
                    continue;
                }
                let x = cfg.content_x + col as u32 * cell_w;
                fill_rect_idx(buf, cfg.canvas_w, x, y, cell_w, cell_h, default_bg_idx);
            }
        }
        draw_kitty_images_layer_idx(
            buf,
            prev_buf,
            curr,
            cfg,
            palette_lookup,
            ImageLayer::BelowBackground,
            &placement_needs_blit,
            &mut dirty_rect,
        );
    }

    for row in 0..render_rows {
        let row_off = row * cols;
        let y = cfg.content_y + row as u32 * cell_h;
        for col in 0..render_cols {
            let idx = row_off + col;
            if idx >= curr.cells.len() || !dirty[idx] {
                continue;
            }
            if col < cell_min_col {
                cell_min_col = col;
            }
            if col > cell_max_col {
                cell_max_col = col;
            }
            if row < cell_min_row {
                cell_min_row = row;
            }
            if row > cell_max_row {
                cell_max_row = row;
            }
            let x = cfg.content_x + col as u32 * cell_w;
            let (_, bg) = resolve_cell_colors(col, row, &curr.cells[idx]);
            if has_below_bg
                && bg == curr.default_bg
                && curr.cursor != Some((col as u16, row as u16))
            {
                continue;
            }
            let bg_idx = palette_lookup.find(bg);
            fill_rect_idx(buf, cfg.canvas_w, x, y, cell_w, cell_h, bg_idx);
        }
    }

    if has_below_text {
        draw_kitty_images_layer_idx(
            buf,
            prev_buf,
            curr,
            cfg,
            palette_lookup,
            ImageLayer::BelowText,
            &placement_needs_blit,
            &mut dirty_rect,
        );
    }

    if cell_min_col <= cell_max_col {
        PixelRect::union_into(
            &mut dirty_rect,
            cfg.content_x + cell_min_col as u32 * cell_w,
            cfg.content_y + cell_min_row as u32 * cell_h,
            (cell_max_col - cell_min_col + 1) as u32 * cell_w,
            (cell_max_row - cell_min_row + 1) as u32 * cell_h,
            cfg.canvas_w,
            cfg.canvas_h,
        );
    }

    // Pass 2: draw foreground glyphs and text decorations over painted backgrounds.
    let content_x_end = (cfg.content_x + render_cols as u32 * cell_w).min(cfg.canvas_w);
    let content_y_end = (cfg.content_y + render_rows as u32 * cell_h).min(cfg.canvas_h);
    let letter_spacing_half = (cfg.letter_spacing / 2.0).floor();

    if cell_min_col <= cell_max_col {
        for row in cell_min_row..=cell_max_row {
            let row_off = row * cols;
            let y = cfg.content_y + row as u32 * cell_h;
            let clip_y_min = y as i32;
            let clip_y_max = (y + cell_h).min(content_y_end) as i32;
            let pen_y_baseline = y as i32 + baseline as i32;

            for col in cell_min_col..=cell_max_col {
                let idx = row_off + col;
                if idx >= curr.cells.len() || !dirty[idx] {
                    continue;
                }
                let x = cfg.content_x + col as u32 * cell_w;
                let cell = &curr.cells[idx];
                let (fg, _) = resolve_cell_colors(col, row, cell);
                let fg_idx = palette_lookup.find(fg);

                if !cell.text.is_empty() {
                    let bytes = cell.text.as_bytes();
                    if bytes.len() == 1 && bytes[0] >= 0x20 && bytes[0] <= 0x7E {
                        if bytes[0] != b' ' {
                            let style_bucket = ((cell.flags & style_flags::BOLD != 0) as usize)
                                | (((cell.flags & style_flags::ITALIC != 0) as usize) << 1);
                            if let Some(bm) = ascii_cache.get_or_insert(
                                style_bucket,
                                bytes[0],
                                cell.flags,
                                font_set,
                                scale,
                            ) {
                                let clip_x_min = x as i32;
                                let clip_x_max = (x + cell_w).min(content_x_end) as i32;
                                let base_px = (x as f32 + letter_spacing_half) as i32 + bm.offset_x;
                                let base_py = pen_y_baseline + bm.offset_y;
                                let cw_i32 = cfg.canvas_w as i32;
                                let ch_i32 = cfg.canvas_h as i32;
                                let gx_start = (clip_x_min.max(0) - base_px).max(0) as u32;
                                let gx_end = (clip_x_max.min(cw_i32) - base_px)
                                    .clamp(0, bm.width as i32)
                                    as u32;
                                let gy_start = (clip_y_min.max(0) - base_py).max(0) as u32;
                                let gy_end = (clip_y_max.min(ch_i32) - base_py)
                                    .clamp(0, bm.height as i32)
                                    as u32;

                                for gy in gy_start..gy_end {
                                    let py = (base_py + gy as i32) as u32;
                                    let bm_row = (gy * bm.width) as usize;
                                    let dst_row = (py * cfg.canvas_w) as usize;
                                    for gx in gx_start..gx_end {
                                        let alpha = bm.pixels[bm_row + gx as usize];
                                        if alpha == 0 {
                                            continue;
                                        }
                                        let px = (base_px + gx as i32) as u32;
                                        let dst_idx = dst_row + px as usize;
                                        if alpha == 255 {
                                            buf[dst_idx] = fg_idx;
                                        } else {
                                            blend_pixel_u8(
                                                buf,
                                                prev_buf,
                                                palette_lookup,
                                                dst_idx,
                                                fg,
                                                fg_idx,
                                                alpha,
                                                curr.default_bg,
                                            );
                                        }
                                    }
                                }
                            }
                        }
                    } else {
                        let cell_span = if cell_is_wide(cell) { 2 } else { 1 };
                        let clip_x_min = x as i32;
                        let clip_x_max = (x + cell_span * cell_w).min(content_x_end) as i32;

                        let mut pen_x = x as f32;
                        for ch in cell.text.chars() {
                            if is_braille(ch) {
                                draw_braille_cell_idx(
                                    buf,
                                    prev_buf,
                                    palette_lookup,
                                    cfg.canvas_w,
                                    cfg.canvas_h,
                                    pen_x as u32,
                                    y,
                                    cell_w,
                                    cell_h,
                                    ch,
                                    fg,
                                    fg_idx,
                                    curr.default_bg,
                                );
                                pen_x += cell_w as f32;
                                continue;
                            }

                            let (font_idx, font) = font_set.select_for_char(cell.flags, ch);
                            let glyph_id: GlyphId = font.glyph_id(ch);

                            let is_primary = Some(font_idx) == primary_reg
                                || Some(font_idx) == primary_bold
                                || Some(font_idx) == primary_italic
                                || Some(font_idx) == primary_bi;

                            let mut glyph_scale = if is_primary {
                                scale
                            } else {
                                if font_idx >= fallback_scales.len() {
                                    fallback_scales.resize(font_idx + 1, None);
                                }
                                *fallback_scales[font_idx].get_or_insert_with(|| {
                                    let font_scaled = font.as_scaled(scale);
                                    let glyph_h =
                                        (font_scaled.ascent() - font_scaled.descent()).max(1.0);
                                    let scale_factor = ref_h / glyph_h;
                                    PxScale::from(scale.x * scale_factor)
                                })
                            };

                            let mut char_baseline = if is_primary {
                                pen_y_baseline
                            } else {
                                let font_scaled = font.as_scaled(glyph_scale);
                                let cell_center_y = y as f32 + cell_h as f32 / 2.0;
                                let glyph_center_y =
                                    (font_scaled.ascent() + font_scaled.descent()) / 2.0;
                                (cell_center_y + glyph_center_y) as i32
                            };

                            let box_char = is_box_drawing(ch);
                            if box_char {
                                let scaled = font.as_scaled(scale);
                                let advance = scaled.h_advance(glyph_id);
                                let bbox_w = cell_w as f32;
                                let bbox_h = cell_h as f32;

                                let glyph_w = advance.max(1.0);
                                let glyph_h = (scaled.ascent() - scaled.descent()).max(1.0);

                                glyph_scale.x = scale.x * (bbox_w / glyph_w);
                                glyph_scale.y = scale.y * (bbox_h / glyph_h);

                                let stretched_scaled = font.as_scaled(glyph_scale);
                                char_baseline =
                                    (y as f32 + stretched_scaled.ascent()).round() as i32;
                            }

                            let cache_key = GlyphCacheKey {
                                font_idx: font_idx as u16,
                                glyph_id: glyph_id.0,
                                scale_bits_x: glyph_scale.x.to_bits(),
                                scale_bits_y: glyph_scale.y.to_bits(),
                            };
                            let bitmap = glyph_cache.entry(cache_key).or_insert_with(|| {
                                let glyph: Glyph = glyph_id.with_scale(glyph_scale);
                                font.outline_glyph(glyph).map(|outline| {
                                    let bounds = outline.px_bounds();
                                    let w = bounds.width().round() as u32;
                                    let h = bounds.height().round() as u32;
                                    let mut pixels = vec![0u8; (w * h) as usize];
                                    outline.draw(|gx, gy, coverage| {
                                        let i = (gy * w + gx) as usize;
                                        if i < pixels.len() {
                                            let q = (coverage * 5.0 + 0.5).clamp(0.0, 5.0) as u8;
                                            pixels[i] = q * 51;
                                        }
                                    });
                                    GlyphBitmap {
                                        offset_x: bounds.min.x.round() as i32,
                                        offset_y: bounds.min.y.round() as i32,
                                        width: w,
                                        height: h,
                                        pixels,
                                    }
                                })
                            });

                            if let Some(bm) = bitmap.as_ref() {
                                let mut draw_pen_x = pen_x;
                                if !box_char {
                                    draw_pen_x += letter_spacing_half;
                                }
                                let base_px = draw_pen_x as i32 + bm.offset_x;
                                let base_py = char_baseline + bm.offset_y;
                                let cw_i32 = cfg.canvas_w as i32;
                                let ch_i32 = cfg.canvas_h as i32;
                                let gx_start = (clip_x_min.max(0) - base_px).max(0) as u32;
                                let gx_end = (clip_x_max.min(cw_i32) - base_px)
                                    .clamp(0, bm.width as i32)
                                    as u32;
                                let gy_start = (clip_y_min.max(0) - base_py).max(0) as u32;
                                let gy_end = (clip_y_max.min(ch_i32) - base_py)
                                    .clamp(0, bm.height as i32)
                                    as u32;

                                for gy in gy_start..gy_end {
                                    let py = (base_py + gy as i32) as u32;
                                    let bm_row = (gy * bm.width) as usize;
                                    let dst_row = (py * cfg.canvas_w) as usize;
                                    for gx in gx_start..gx_end {
                                        let alpha = bm.pixels[bm_row + gx as usize];
                                        if alpha == 0 {
                                            continue;
                                        }
                                        let px = (base_px + gx as i32) as u32;
                                        let dst_idx = dst_row + px as usize;
                                        if alpha == 255 {
                                            buf[dst_idx] = fg_idx;
                                        } else {
                                            blend_pixel_u8(
                                                buf,
                                                prev_buf,
                                                palette_lookup,
                                                dst_idx,
                                                fg,
                                                fg_idx,
                                                alpha,
                                                curr.default_bg,
                                            );
                                        }
                                    }
                                }
                            }

                            if cell.text.len() > ch.len_utf8() {
                                let scaled = font.as_scaled(scale);
                                pen_x += scaled.h_advance(glyph_id);
                            }
                        }
                    }
                }

                if cell.flags & style_flags::UNDERLINE != 0 {
                    let uy = y + cell_h.saturating_sub(2);
                    fill_rect_idx(buf, cfg.canvas_w, x, uy, cell_w, 1, fg_idx);
                }
                if cell.flags & style_flags::STRIKETHROUGH != 0 {
                    let sy = y + cell_h / 2;
                    fill_rect_idx(buf, cfg.canvas_w, x, sy, cell_w, 1, fg_idx);
                }
            }
        }
    }

    if has_above_text {
        draw_kitty_images_layer_idx(
            buf,
            prev_buf,
            curr,
            cfg,
            palette_lookup,
            ImageLayer::AboveText,
            &placement_needs_blit,
            &mut dirty_rect,
        );
    }

    if let Some((m_col, m_row, m_state)) = curr.mouse_cursor {
        use crate::recording::MouseState;
        let cx = (cfg.content_x as f32 + m_col * cell_w as f32 + cell_w as f32 / 2.0) as i32;
        let cy = (cfg.content_y as f32 + m_row * cell_h as f32 + cell_h as f32 / 2.0) as i32;

        match m_state {
            MouseState::Clicking => {
                draw_circle_idx(
                    buf,
                    prev_buf,
                    palette_lookup,
                    cfg.canvas_w,
                    cfg.canvas_h,
                    cx,
                    cy,
                    MOUSE_RIPPLE_CLICK_RADIUS,
                    [255, 0, 0],
                    0.5,
                    curr.default_bg,
                );
            }
            MouseState::Dragging => {
                draw_circle_idx(
                    buf,
                    prev_buf,
                    palette_lookup,
                    cfg.canvas_w,
                    cfg.canvas_h,
                    cx,
                    cy,
                    MOUSE_RIPPLE_DRAG_RADIUS,
                    [237, 97, 215],
                    0.5,
                    curr.default_bg,
                );
            }
            MouseState::Moving => {}
        }

        let white_idx = palette_lookup.find([255, 255, 255]);
        let black_idx = palette_lookup.find([0, 0, 0]);
        for dy in 0..MOUSE_POINTER_HEIGHT {
            for dx in 0..MOUSE_POINTER_WIDTH {
                let val = CURSOR_BITMAP[(dy * MOUSE_POINTER_WIDTH + dx) as usize];
                if val == 0 {
                    continue;
                }
                let color_idx = if val == 1 { white_idx } else { black_idx };
                for sy in 0..2 {
                    for sx in 0..2 {
                        let px = cx + (dx as i32 * 2) + sx;
                        let py = cy + (dy as i32 * 2) + sy;
                        if px >= 0
                            && px < cfg.canvas_w as i32
                            && py >= 0
                            && py < cfg.canvas_h as i32
                        {
                            buf[(py as u32 * cfg.canvas_w + px as u32) as usize] = color_idx;
                        }
                    }
                }
            }
        }
    }

    if cfg.frame_style.border_radius_px > 0 {
        mask_outside_rounded_rect_idx(
            buf,
            cfg.canvas_w,
            cfg,
            cfg.frame_style.border_radius_px,
            margin_idx,
            palette_lookup,
            prev.is_some(),
        );
    }

    if cfg.frame_style.window_shadow && prev.is_none() {
        draw_window_rim_idx(buf, cfg, curr.default_bg, palette_lookup);
    }

    dirty_rect
}

/// Sample one RGBA pixel from `img` for destination offset `(local_x, local_y)`
/// inside `pl`, using direct lookup at 1:1 scale and premultiplied bilinear
/// filtering when scaling.
pub(super) fn sample_kitty_image_rgba(
    img: &ImageData,
    pl: &ImagePlacement,
    local_x: i32,
    local_y: i32,
) -> [u8; 4] {
    if img.width == 0 || img.height == 0 || pl.src_w == 0 || pl.src_h == 0 {
        return [0, 0, 0, 0];
    }
    let max_x = img.width.saturating_sub(1);
    let max_y = img.height.saturating_sub(1);
    let src_x_end = pl
        .src_x
        .saturating_add(pl.src_w)
        .saturating_sub(1)
        .min(max_x);
    let src_y_end = pl
        .src_y
        .saturating_add(pl.src_h)
        .saturating_sub(1)
        .min(max_y);

    let read_px = |x: u32, y: u32| -> [u8; 4] {
        let off = (y as usize * img.width as usize + x as usize) * 4;
        if off + 3 < img.rgba.len() {
            [
                img.rgba[off],
                img.rgba[off + 1],
                img.rgba[off + 2],
                img.rgba[off + 3],
            ]
        } else {
            [0, 0, 0, 0]
        }
    };

    if pl.src_w == pl.width_px && pl.src_h == pl.height_px {
        let sx = pl
            .src_x
            .saturating_add(local_x.max(0) as u32)
            .min(src_x_end);
        let sy = pl
            .src_y
            .saturating_add(local_y.max(0) as u32)
            .min(src_y_end);
        return read_px(sx, sy);
    }

    let fx = (pl.src_x as f32
        + ((local_x as f32 + 0.5) * pl.src_w as f32 / pl.width_px.max(1) as f32)
        - 0.5)
        .clamp(pl.src_x as f32, src_x_end as f32);
    let fy = (pl.src_y as f32
        + ((local_y as f32 + 0.5) * pl.src_h as f32 / pl.height_px.max(1) as f32)
        - 0.5)
        .clamp(pl.src_y as f32, src_y_end as f32);

    let x0 = fx.floor() as u32;
    let y0 = fy.floor() as u32;
    let x1 = (x0 + 1).min(src_x_end);
    let y1 = (y0 + 1).min(src_y_end);
    let tx = fx - x0 as f32;
    let ty = fy - y0 as f32;

    let c00 = read_px(x0, y0);
    let c10 = read_px(x1, y0);
    let c01 = read_px(x0, y1);
    let c11 = read_px(x1, y1);

    let w00 = (1.0 - tx) * (1.0 - ty);
    let w10 = tx * (1.0 - ty);
    let w01 = (1.0 - tx) * ty;
    let w11 = tx * ty;

    let a00 = c00[3] as f32 * w00;
    let a10 = c10[3] as f32 * w10;
    let a01 = c01[3] as f32 * w01;
    let a11 = c11[3] as f32 * w11;
    let a_sum = a00 + a10 + a01 + a11;
    if a_sum <= 0.5 {
        return [0, 0, 0, 0];
    }

    let r = (c00[0] as f32 * a00 + c10[0] as f32 * a10 + c01[0] as f32 * a01 + c11[0] as f32 * a11)
        / a_sum;
    let g = (c00[1] as f32 * a00 + c10[1] as f32 * a10 + c01[1] as f32 * a01 + c11[1] as f32 * a11)
        / a_sum;
    let b = (c00[2] as f32 * a00 + c10[2] as f32 * a10 + c01[2] as f32 * a01 + c11[2] as f32 * a11)
        / a_sum;

    [
        r.round().clamp(0.0, 255.0) as u8,
        g.round().clamp(0.0, 255.0) as u8,
        b.round().clamp(0.0, 255.0) as u8,
        a_sum.round().clamp(0.0, 255.0) as u8,
    ]
}

#[allow(clippy::too_many_arguments)]
fn draw_kitty_images_layer_idx(
    buf: &mut [u8],
    prev_buf: Option<&[u8]>,
    curr: &RawFrame,
    cfg: ViewportConfig,
    palette_lookup: &mut PaletteLookup,
    layer: ImageLayer,
    needs_blit: &impl Fn(&ImagePlacement) -> bool,
    dirty_rect: &mut Option<PixelRect>,
) {
    let cell_w = cfg.cell_width_px.max(1);
    let cell_h = cfg.cell_height_px.max(1);
    let vp_x0 = cfg.content_x as i32;
    let vp_y0 = cfg.content_y as i32;
    let vp_x1 = (cfg.content_x + curr.cols as u32 * cell_w).min(cfg.canvas_w) as i32;
    let vp_y1 = (cfg.content_y + curr.rows as u32 * cell_h).min(cfg.canvas_h) as i32;

    for pl in &curr.image_placements {
        if pl.layer != layer || !needs_blit(pl) {
            continue;
        }
        let Some(img) = curr.images.get(&pl.image_key) else {
            continue;
        };

        let dst_x0 = vp_x0.saturating_add(pl.x_px);
        let dst_y0 = vp_y0.saturating_add(pl.y_px);
        let dst_x1 = dst_x0.saturating_add(pl.width_px as i32);
        let dst_y1 = dst_y0.saturating_add(pl.height_px as i32);

        let clip_x0 = dst_x0.max(vp_x0).max(0);
        let clip_y0 = dst_y0.max(vp_y0).max(0);
        let clip_x1 = dst_x1.min(vp_x1).min(cfg.canvas_w as i32);
        let clip_y1 = dst_y1.min(vp_y1).min(cfg.canvas_h as i32);
        if clip_x0 >= clip_x1 || clip_y0 >= clip_y1 {
            continue;
        }

        PixelRect::union_into(
            dirty_rect,
            clip_x0 as u32,
            clip_y0 as u32,
            (clip_x1 - clip_x0) as u32,
            (clip_y1 - clip_y0) as u32,
            cfg.canvas_w,
            cfg.canvas_h,
        );

        // 4x4 Bayer ordered dither matrix normalized to [-15, +15] so smooth
        // 24-bit Kitty image gradients quantize cleanly into the 256-color GIF
        // palette without temporal shimmer between delta frames.
        const BAYER4: [[i16; 4]; 4] = [
            [-15, 1, -11, 5],
            [9, -7, 13, -3],
            [-9, 7, -13, 3],
            [15, -1, 11, -5],
        ];
        let dither = |rgb: [u8; 3], px: i32, py: i32| -> [u8; 3] {
            let delta = BAYER4[(py & 3) as usize][(px & 3) as usize];
            [
                (rgb[0] as i16 + delta).clamp(0, 255) as u8,
                (rgb[1] as i16 + delta).clamp(0, 255) as u8,
                (rgb[2] as i16 + delta).clamp(0, 255) as u8,
            ]
        };

        for py in clip_y0..clip_y1 {
            let local_y = py - dst_y0;
            let row_off = py as usize * cfg.canvas_w as usize;
            for px in clip_x0..clip_x1 {
                let local_x = px - dst_x0;
                let [r, g, b, a] = sample_kitty_image_rgba(img, pl, local_x, local_y);
                if a == 0 {
                    continue;
                }
                let dst_idx = row_off + px as usize;
                let final_rgb = if a == 255 {
                    [r, g, b]
                } else {
                    let existing = buf[dst_idx];
                    let bg_rgb = if existing != TRANSPARENT_COLOR_INDEX {
                        palette_lookup.palette[existing as usize]
                    } else if let Some(prev) = prev_buf {
                        let p = prev[dst_idx];
                        if p != TRANSPARENT_COLOR_INDEX {
                            palette_lookup.palette[p as usize]
                        } else {
                            curr.default_bg
                        }
                    } else {
                        curr.default_bg
                    };
                    blend_rgb([r, g, b], bg_rgb, a as f32 / 255.0)
                };
                buf[dst_idx] = palette_lookup.find(dither(final_rgb, px, py));
            }
        }
    }
}

const CURSOR_BITMAP: [u8; MOUSE_POINTER_WIDTH as usize * MOUSE_POINTER_HEIGHT as usize] = [
    2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 1, 2, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 2, 1, 1, 2, 0, 0, 0, 0, 0, 0, 0, 0, 2, 1, 1, 1, 2, 0, 0, 0, 0, 0, 0, 0, 2, 1, 1, 1,
    1, 2, 0, 0, 0, 0, 0, 0, 2, 1, 1, 1, 1, 1, 2, 0, 0, 0, 0, 0, 2, 1, 1, 1, 1, 1, 1, 2, 0, 0, 0, 0,
    2, 1, 1, 1, 1, 1, 1, 1, 2, 0, 0, 0, 2, 1, 1, 1, 1, 1, 1, 1, 1, 2, 0, 0, 2, 1, 1, 1, 1, 1, 2, 2,
    2, 2, 2, 0, 2, 1, 1, 2, 1, 1, 2, 0, 0, 0, 0, 0, 2, 1, 2, 0, 2, 1, 1, 2, 0, 0, 0, 0, 2, 2, 0, 0,
    2, 1, 1, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 1, 1, 2, 0, 0, 0, 0, 0, 0, 0, 0, 2, 1, 1, 2, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 2, 2, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0,
];

fn fill_rect_idx(buf: &mut [u8], w: u32, x: u32, y: u32, width: u32, height: u32, idx: u8) {
    for row in y..y + height {
        let start = (row * w + x) as usize;
        if start + width as usize <= buf.len() {
            buf[start..start + width as usize].fill(idx);
        }
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn blend_pixel_u8(
    buf: &mut [u8],
    prev_buf: Option<&[u8]>,
    palette_lookup: &mut PaletteLookup,
    idx: usize,
    color: [u8; 3],
    color_idx: u8,
    alpha: u8,
    default_bg: [u8; 3],
) {
    if idx >= buf.len() || alpha == 0 {
        return;
    }
    if alpha == 255 {
        buf[idx] = color_idx;
        return;
    }
    let mut bg_idx = buf[idx];
    if bg_idx == TRANSPARENT_COLOR_INDEX
        && let Some(prev) = prev_buf
        && idx < prev.len()
    {
        bg_idx = prev[idx];
    }
    let bg = if bg_idx == TRANSPARENT_COLOR_INDEX {
        default_bg
    } else {
        palette_lookup.palette[bg_idx as usize]
    };
    let a = alpha as u32;
    let inv = 255 - a;
    let blended = [
        ((color[0] as u32 * a + bg[0] as u32 * inv + 127) / 255) as u8,
        ((color[1] as u32 * a + bg[1] as u32 * inv + 127) / 255) as u8,
        ((color[2] as u32 * a + bg[2] as u32 * inv + 127) / 255) as u8,
    ];
    buf[idx] = palette_lookup.find_blended(blended);
}

#[allow(clippy::too_many_arguments)]
fn blend_pixel_idx(
    buf: &mut [u8],
    prev_buf: Option<&[u8]>,
    palette_lookup: &mut PaletteLookup,
    w: u32,
    x: u32,
    y: u32,
    color: [u8; 3],
    color_idx: u8,
    alpha: f32,
    default_bg: [u8; 3],
) {
    let a = (alpha * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
    blend_pixel_u8(
        buf,
        prev_buf,
        palette_lookup,
        (y * w + x) as usize,
        color,
        color_idx,
        a,
        default_bg,
    );
}

fn string_width(text: &str, font_set: &FontSet, scale: PxScale) -> f32 {
    let mut w = 0.0;
    for ch in text.chars() {
        let (_, font) = font_set.select_for_char(0, ch);
        let glyph_id = font.glyph_id(ch);
        let scaled = font.as_scaled(scale);
        w += scaled.h_advance(glyph_id);
    }
    w
}

#[allow(clippy::too_many_arguments)]
fn draw_string_idx(
    buf: &mut [u8],
    prev_buf: Option<&[u8]>,
    palette_lookup: &mut PaletteLookup,
    w: u32,
    h: u32,
    x: u32,
    y: u32,
    text: &str,
    font_set: &FontSet,
    scale: PxScale,
    color: [u8; 3],
    glyph_cache: &mut GlyphCache,
    default_bg: [u8; 3],
) {
    let color_idx = palette_lookup.find(color);
    let mut pen_x = x as f32;
    for ch in text.chars() {
        let (font_idx, font) = font_set.select_for_char(0, ch);
        let glyph_id = font.glyph_id(ch);
        let scaled = font.as_scaled(scale);

        let cache_key = GlyphCacheKey {
            font_idx: font_idx as u16,
            glyph_id: glyph_id.0,
            scale_bits_x: scale.x.to_bits(),
            scale_bits_y: scale.y.to_bits(),
        };

        let bitmap = glyph_cache.entry(cache_key).or_insert_with(|| {
            let glyph = glyph_id.with_scale(scale);
            font.outline_glyph(glyph).map(|outline| {
                let bounds = outline.px_bounds();
                let width = bounds.width().round() as u32;
                let height = bounds.height().round() as u32;
                let mut pixels = vec![0u8; (width * height) as usize];
                outline.draw(|x, y, c| {
                    let idx = (y * width + x) as usize;
                    if idx < pixels.len() {
                        pixels[idx] = (c * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
                    }
                });
                GlyphBitmap {
                    offset_x: bounds.min.x.round() as i32,
                    offset_y: bounds.min.y.round() as i32,
                    width,
                    height,
                    pixels,
                }
            })
        });

        if let Some(bm) = bitmap.as_ref() {
            for gy in 0..bm.height {
                for gx in 0..bm.width {
                    let alpha = bm.pixels[(gy * bm.width + gx) as usize];
                    if alpha == 0 {
                        continue;
                    }
                    let px = pen_x.round() as i32 + bm.offset_x + gx as i32;
                    let py = y as i32 + bm.offset_y + gy as i32;
                    if px < 0 || py < 0 {
                        continue;
                    }
                    let (px, py) = (px as u32, py as u32);
                    if px >= w || py >= h {
                        continue;
                    }
                    blend_pixel_u8(
                        buf,
                        prev_buf,
                        palette_lookup,
                        (py * w + px) as usize,
                        color,
                        color_idx,
                        alpha,
                        default_bg,
                    );
                }
            }
        }

        pen_x += scaled.h_advance(glyph_id);
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_circle_idx(
    buf: &mut [u8],
    prev_buf: Option<&[u8]>,
    palette_lookup: &mut PaletteLookup,
    w: u32,
    h: u32,
    cx: i32,
    cy: i32,
    radius: u32,
    color: [u8; 3],
    opacity: f32,
    default_bg: [u8; 3],
) {
    let color_idx = palette_lookup.find(color);
    let r = radius as i32;
    for y in (cy - r)..=(cy + r) {
        for x in (cx - r)..=(cx + r) {
            let dx = x - cx;
            let dy = y - cy;
            let dist_sq = dx * dx + dy * dy;
            let r_sq = r * r;

            if dist_sq <= r_sq {
                let dist = (dist_sq as f32).sqrt();
                let border_dist = r as f32 - dist;
                let mut alpha = 1.0;
                if border_dist < 1.0 {
                    alpha = border_dist;
                }
                alpha *= opacity;

                if x >= 0 && x < w as i32 && y >= 0 && y < h as i32 {
                    blend_pixel_idx(
                        buf,
                        prev_buf,
                        palette_lookup,
                        w,
                        x as u32,
                        y as u32,
                        color,
                        color_idx,
                        alpha,
                        default_bg,
                    );
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_aa_ring_idx(
    buf: &mut [u8],
    prev_buf: Option<&[u8]>,
    palette_lookup: &mut PaletteLookup,
    w: u32,
    h: u32,
    cx: f32,
    cy: f32,
    r: f32,
    stroke_w: f32,
    color: [u8; 3],
    color_idx: u8,
    default_bg: [u8; 3],
) {
    let half_w = stroke_w * 0.5;
    let outer_edge = r + half_w;
    let inner_edge = (r - half_w).max(0.0);
    let min_x = (cx - outer_edge - 1.5).floor().max(0.0) as i32;
    let max_x = (cx + outer_edge + 1.5).ceil().min((w - 1) as f32) as i32;
    let min_y = (cy - outer_edge - 1.5).floor().max(0.0) as i32;
    let max_y = (cy + outer_edge + 1.5).ceil().min((h - 1) as f32) as i32;

    for y in min_y..=max_y {
        for x in min_x..=max_x {
            let dx = (x as f32 + 0.5) - cx;
            let dy = (y as f32 + 0.5) - cy;
            let dist = (dx * dx + dy * dy).sqrt();
            let outer_cov = (outer_edge + 0.5 - dist).clamp(0.0, 1.0);
            let inner_cov = (dist - (inner_edge - 0.5)).clamp(0.0, 1.0);
            let coverage = outer_cov.min(inner_cov);
            if coverage > 0.0 {
                blend_pixel_idx(
                    buf,
                    prev_buf,
                    palette_lookup,
                    w,
                    x as u32,
                    y as u32,
                    color,
                    color_idx,
                    coverage,
                    default_bg,
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_braille_cell_idx(
    buf: &mut [u8],
    prev_buf: Option<&[u8]>,
    palette_lookup: &mut PaletteLookup,
    canvas_w: u32,
    canvas_h: u32,
    cell_x: u32,
    cell_y: u32,
    cell_w: u32,
    cell_h: u32,
    ch: char,
    fg: [u8; 3],
    fg_idx: u8,
    default_bg: [u8; 3],
) {
    let mask = (ch as u32 - 0x2800) as u8;
    if mask == 0 {
        return;
    }
    let cell_w_f = cell_w as f32;
    let cell_h_f = cell_h as f32;
    let cx0 = cell_x as f32 + cell_w_f * 0.30;
    let cx1 = cell_x as f32 + cell_w_f * 0.70;
    let cy0 = cell_y as f32 + cell_h_f * 0.20;
    let cy1 = cell_y as f32 + cell_h_f * 0.40;
    let cy2 = cell_y as f32 + cell_h_f * 0.60;
    let cy3 = cell_y as f32 + cell_h_f * 0.80;
    let dot_r = (cell_w_f * 0.12).min(cell_h_f * 0.07).max(1.2);

    let dot_positions = [
        (0x01, cx0, cy0),
        (0x02, cx0, cy1),
        (0x04, cx0, cy2),
        (0x08, cx1, cy0),
        (0x10, cx1, cy1),
        (0x20, cx1, cy2),
        (0x40, cx0, cy3),
        (0x80, cx1, cy3),
    ];

    for (bit, cx, cy) in dot_positions {
        if mask & bit != 0 {
            draw_aa_circle_idx(
                buf,
                prev_buf,
                palette_lookup,
                canvas_w,
                canvas_h,
                cx,
                cy,
                dot_r,
                fg,
                fg_idx,
                default_bg,
            );
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn draw_aa_circle_idx(
    buf: &mut [u8],
    prev_buf: Option<&[u8]>,
    palette_lookup: &mut PaletteLookup,
    w: u32,
    h: u32,
    cx: f32,
    cy: f32,
    r: f32,
    color: [u8; 3],
    color_idx: u8,
    default_bg: [u8; 3],
) {
    let min_x = (cx - r - 1.0).floor().max(0.0) as i32;
    let max_x = (cx + r + 1.0).ceil().min((w - 1) as f32) as i32;
    let min_y = (cy - r - 1.0).floor().max(0.0) as i32;
    let max_y = (cy + r + 1.0).ceil().min((h - 1) as f32) as i32;

    for y in min_y..=max_y {
        for x in min_x..=max_x {
            let dx = (x as f32 + 0.5) - cx;
            let dy = (y as f32 + 0.5) - cy;
            let dist_sq = dx * dx + dy * dy;
            let outer_r = r + 0.5;
            if dist_sq <= outer_r * outer_r {
                let dist = dist_sq.sqrt();
                let coverage = (outer_r - dist).clamp(0.0, 1.0);
                if coverage > 0.0 {
                    blend_pixel_idx(
                        buf,
                        prev_buf,
                        palette_lookup,
                        w,
                        x as u32,
                        y as u32,
                        color,
                        color_idx,
                        coverage,
                        default_bg,
                    );
                }
            }
        }
    }
}
