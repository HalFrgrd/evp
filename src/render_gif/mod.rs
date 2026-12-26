//! Render a [`Recording`] to an animated GIF using a streaming 256-color
//! delta encoder.
//!
//! We build a cohesive 256-color global palette from the active terminal theme
//! (interpolated in CIE Lab space, reserving index 255 for transparency),
//! rasterise only changed cells per frame using cached `ab_glyph` coverage
//! bitmaps, and stream tightly-cropped frames directly into [`gif::Encoder`]
//! with [`gif::DisposalMethod::Keep`].

mod chrome;
mod palette;
mod raster;
#[cfg(test)]
mod tests;

use std::{
    cell::RefCell,
    io::{BufWriter, Write as _},
    path::{Path, PathBuf},
    rc::Rc,
    thread::{self, JoinHandle},
};

use ab_glyph::{Font, FontArc, PxScale, ScaleFont};
use anyhow::{Context, Result, anyhow};
use crossbeam_channel::{Receiver, Sender, bounded};
use tracing::{debug, warn};

use crate::{
    font::{FontSet, load_font_family},
    recording::{RawFrame, Recording},
    render_common::{
        RAW_FRAME_CONSUMER_CHANNEL_CAPACITY, RenderOptions, ViewportConfig, is_box_drawing,
        is_braille,
    },
};

use self::{
    palette::{PaletteLookup, generate_256_palette, try_compact_local_palette},
    raster::{AsciiGlyphCache, GlyphCache, PixelRect, rasterize_raw_frame_idx},
};

const TRANSPARENT_COLOR_INDEX: u8 = 255;

/// Single-threaded handle to a [`BufWriter`] so `gif::Encoder` batches 255-byte LZW
/// sub-blocks in RAM while still letting the worker flush once per completed frame
/// (keeping live file size visible during `evp record`).
#[derive(Clone)]
struct SharedBufWriter(Rc<RefCell<BufWriter<std::fs::File>>>);

impl std::io::Write for SharedBufWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.borrow_mut().flush()
    }
}

/// Cropped GIF sub-frame buffered until the next distinct frame determines its delay.
struct PendingGifFrame {
    left: u16,
    top: u16,
    width: u16,
    height: u16,
    pixels: Vec<u8>,
    t_ms: u32,
    transparent: Option<u8>,
    local_palette: Option<Vec<u8>>,
}

pub struct GifStreamHandle {
    pub tx: Sender<RawFrame>,
    join: JoinHandle<Result<()>>,
}

impl GifStreamHandle {
    pub fn join(self) -> Result<()> {
        drop(self.tx);
        self.join.join().expect("gif stream worker panicked")
    }
}

/// Compute cell metrics that mirror VHS / xterm.js CSS semantics.
fn css_cell_metrics(
    font: &FontArc,
    font_size: f32,
    line_height: f32,
    letter_spacing: f32,
) -> (PxScale, u32, u32, u32, u32, u32) {
    let upem = font
        .units_per_em()
        .unwrap_or_else(|| font.height_unscaled());
    let height_units = font.height_unscaled().max(1.0);
    let px_scale = font_size * height_units / upem;
    let scale = PxScale::from(px_scale);
    let scaled = font.as_scaled(scale);
    let cell_w = (scaled.h_advance(font.glyph_id('M')) + letter_spacing)
        .round()
        .max(1.0) as u32;
    let bbox_h = scaled.ascent() - scaled.descent();
    let cell_h = (bbox_h * line_height).ceil().max(1.0) as u32;
    let char_height_px = bbox_h.round().max(0.0) as u32;
    let raw_ascent = scaled.ascent().round().max(0.0) as u32;
    let extra = (cell_h as f32 - bbox_h).max(0.0);
    let baseline = (scaled.ascent() + extra / 2.0).round().max(0.0) as u32;
    (scale, cell_w, cell_h, baseline, char_height_px, raw_ascent)
}

pub fn measure_cell_px(
    font_path: Option<&str>,
    font_size: f32,
    line_height: f32,
    letter_spacing: f32,
) -> (u32, u32, u32, u32) {
    let font_set = {
        let _timer = crate::telemetry::ScopeTimer::new("measure_cell_px_font_load");
        match load_font_family(font_path) {
            Ok(loaded) => loaded.font_set,
            Err(err) => {
                warn!(
                    font = ?font_path,
                    error = %err,
                    "failed to load requested font for cell metrics; falling back to embedded default"
                );
                load_font_family(None)
                    .expect("embedded default font family must always load")
                    .font_set
            }
        }
    };
    let _timer_metrics = crate::telemetry::ScopeTimer::new("measure_cell_px_metrics");
    let primary = &font_set.fonts[font_set.regular[0]];
    let (_scale, cell_w, cell_h, _baseline, char_height_px, ascent_px) =
        css_cell_metrics(primary.get_font(), font_size, line_height, letter_spacing);
    (cell_w, cell_h, char_height_px, ascent_px)
}

pub fn spawn_gif_stream(
    cfg: ViewportConfig,
    opts: RenderOptions,
    output: PathBuf,
) -> Result<GifStreamHandle> {
    let loaded = {
        let _timer = crate::telemetry::ScopeTimer::new("spawn_gif_stream_font_load");
        load_font_family(opts.font_path.as_deref())?
    };
    debug!(font = %loaded.description, "using font for gif streaming");

    let _timer_setup = crate::telemetry::ScopeTimer::new("spawn_gif_stream_setup");
    let font_set = loaded.font_set;
    let primary = &font_set.fonts[font_set.regular[0]];
    let (scale, _, _, baseline, char_height_px, ascent_px) = css_cell_metrics(
        primary.get_font(),
        opts.font_size,
        opts.line_height,
        opts.letter_spacing,
    );
    let mut cfg = cfg;
    cfg.font_size_px = opts.font_size;
    cfg.char_height_px = char_height_px;
    cfg.ascent_px = ascent_px;

    let (tx, rx): (Sender<RawFrame>, Receiver<RawFrame>) =
        bounded(RAW_FRAME_CONSUMER_CHANNEL_CAPACITY);
    let opts_clone = opts.clone();
    let join = thread::Builder::new()
        .name("evp-gif-stream".into())
        .spawn(move || {
            run_gif_stream_worker(rx, output, font_set, scale, baseline, cfg, opts_clone)
        })
        .expect("failed to spawn gif stream worker");

    Ok(GifStreamHandle { tx, join })
}

pub fn render_gif(rec: &Recording, opts: &RenderOptions, out: &Path) -> Result<()> {
    let stream = spawn_gif_stream(
        ViewportConfig::new(
            rec.cols,
            rec.rows,
            rec.framerate,
            rec.cell_width_px,
            rec.cell_height_px,
            rec.frame_style,
            rec.font_size_px,
            rec.char_height_px,
            rec.ascent_px,
            rec.letter_spacing,
        ),
        opts.clone(),
        out.to_path_buf(),
    )?;

    for (i, frame) in rec.reconstruct_iter().enumerate() {
        let frame = frame.ok_or_else(|| anyhow!("failed to reconstruct frame {i}"))?;
        if stream.tx.send(frame).is_err() {
            break;
        }
    }

    stream.join()
}

pub fn render_png_frame(frame: &RawFrame, opts: &RenderOptions, out: &Path) -> Result<()> {
    let loaded = load_font_family(opts.font_path.as_deref())?;
    let font_set = loaded.font_set;
    let primary = &font_set.fonts[font_set.regular[0]];
    let (scale, cell_w, cell_h, baseline, char_height_px, ascent_px) = css_cell_metrics(
        primary.get_font(),
        opts.font_size,
        opts.line_height,
        opts.letter_spacing,
    );
    let cfg = ViewportConfig::new(
        frame.cols,
        frame.rows,
        0,
        cell_w,
        cell_h,
        opts.frame_style,
        opts.font_size,
        char_height_px,
        ascent_px,
        opts.letter_spacing,
    );
    let mut glyph_cache = GlyphCache::new();
    let mut ascii_cache = AsciiGlyphCache::new();
    if opts.no_system_fonts {
        for cell in &frame.cells {
            for ch in cell.text.chars() {
                if is_box_drawing(ch) || is_braille(ch) {
                    continue;
                }
                let (_, font) = font_set.select_for_char(cell.flags, ch);
                if font.glyph_id(ch).0 == 0 {
                    return Err(anyhow!(
                        "Glyph not found in embedded fonts for character '{}' (U+{:04X})",
                        ch,
                        ch as u32
                    ));
                }
            }
        }
    }
    let palette = generate_256_palette(
        opts.theme.palette_rgb()?,
        opts.theme.background_rgb()?,
        opts.theme.foreground_rgb()?,
        opts.frame_style.margin_fill,
        opts.frame_style.window_bar,
        opts.frame_style.window_shadow,
    );
    let mut palette_lookup = PaletteLookup::new(palette);
    let mut dirty = Vec::new();
    let mut fallback_scales = vec![None; font_set.fonts.len()];
    let title_font_set = if let Some(ref path) = opts.window_bar_font_family {
        load_font_family(Some(path))
            .map(|l| l.font_set)
            .unwrap_or_else(|_| font_set.clone())
    } else {
        font_set.clone()
    };
    let mut index_buf = vec![TRANSPARENT_COLOR_INDEX; (cfg.canvas_w * cfg.canvas_h) as usize];
    let _ = rasterize_raw_frame_idx(
        &mut index_buf,
        None,
        frame,
        None,
        &font_set,
        &title_font_set,
        scale,
        baseline,
        cfg,
        &mut glyph_cache,
        &mut ascii_cache,
        &mut palette_lookup,
        &mut dirty,
        &mut fallback_scales,
        opts.window_bar_title.as_deref(),
        opts.window_bar_font_size,
    );
    let mut rgb_buf = vec![0u8; (cfg.canvas_w * cfg.canvas_h * 3) as usize];
    for (i, &idx) in index_buf.iter().enumerate() {
        let color = if idx == TRANSPARENT_COLOR_INDEX {
            frame.default_bg
        } else {
            palette[idx as usize]
        };
        rgb_buf[i * 3] = color[0];
        rgb_buf[i * 3 + 1] = color[1];
        rgb_buf[i * 3 + 2] = color[2];
    }

    // For PNG screenshots with no overlapping mouse pointer, composite AboveText
    // Kitty images directly in full 24-bit RGB so screenshots avoid 256-color quantization.
    if frame.mouse_cursor.is_none()
        && frame
            .image_placements
            .iter()
            .any(|p| p.layer == crate::recording::ImageLayer::AboveText)
    {
        let vp_x0 = cfg.content_x as i32;
        let vp_y0 = cfg.content_y as i32;
        let vp_x1 = (cfg.content_x + frame.cols as u32 * cell_w).min(cfg.canvas_w) as i32;
        let vp_y1 = (cfg.content_y + frame.rows as u32 * cell_h).min(cfg.canvas_h) as i32;
        let radius = cfg
            .frame_style
            .border_radius_px
            .min(cfg.frame_w / 2)
            .min(cfg.frame_h / 2) as i64;
        for pl in &frame.image_placements {
            if pl.layer != crate::recording::ImageLayer::AboveText {
                continue;
            }
            let Some(img) = frame.images.get(&pl.image_key) else {
                continue;
            };
            let dst_x0 = vp_x0.saturating_add(pl.x_px);
            let dst_y0 = vp_y0.saturating_add(pl.y_px);
            let clip_x0 = dst_x0.max(vp_x0).max(0);
            let clip_y0 = dst_y0.max(vp_y0).max(0);
            let clip_x1 = dst_x0
                .saturating_add(pl.width_px as i32)
                .min(vp_x1)
                .min(cfg.canvas_w as i32);
            let clip_y1 = dst_y0
                .saturating_add(pl.height_px as i32)
                .min(vp_y1)
                .min(cfg.canvas_h as i32);
            for py in clip_y0..clip_y1 {
                for px in clip_x0..clip_x1 {
                    if radius > 0 && !chrome::inside_rounded_rect(px as u32, py as u32, cfg, radius)
                    {
                        continue;
                    }
                    let [r, g, b, a] =
                        raster::sample_kitty_image_rgba(img, pl, px - dst_x0, py - dst_y0);
                    if a == 0 {
                        continue;
                    }
                    let off = (py as usize * cfg.canvas_w as usize + px as usize) * 3;
                    if a == 255 {
                        rgb_buf[off] = r;
                        rgb_buf[off + 1] = g;
                        rgb_buf[off + 2] = b;
                    } else {
                        let bg = [rgb_buf[off], rgb_buf[off + 1], rgb_buf[off + 2]];
                        let blended = palette::blend_rgb([r, g, b], bg, a as f32 / 255.0);
                        rgb_buf[off] = blended[0];
                        rgb_buf[off + 1] = blended[1];
                        rgb_buf[off + 2] = blended[2];
                    }
                }
            }
        }
    }

    if let Some(parent) = out.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating parent directory for {}", out.display()))?;
    }
    lodepng::encode24_file(out, &rgb_buf, cfg.canvas_w as usize, cfg.canvas_h as usize)
        .with_context(|| format!("encoding {}", out.display()))
}

#[allow(clippy::too_many_arguments)]
fn run_gif_stream_worker(
    rx: Receiver<RawFrame>,
    out: PathBuf,
    font_set: FontSet,
    scale: PxScale,
    baseline: u32,
    cfg: ViewportConfig,
    opts: RenderOptions,
) -> Result<()> {
    let _worker_timer = crate::telemetry::ScopeTimer::new("gif_worker_total");
    let start_time = std::time::Instant::now();

    let no_system_fonts = opts.no_system_fonts;
    let theme = opts.theme.clone();

    let base16 = theme.palette_rgb()?;
    let bg = theme.background_rgb()?;
    let fg = theme.foreground_rgb()?;
    let palette = generate_256_palette(
        base16,
        bg,
        fg,
        cfg.frame_style.margin_fill,
        cfg.frame_style.window_bar,
        cfg.frame_style.window_shadow,
    );

    let mut palette_lookup = PaletteLookup::new(palette);

    let mut flattened_palette = [0u8; 768];
    for (i, rgb) in palette.iter().enumerate() {
        flattened_palette[i * 3] = rgb[0];
        flattened_palette[i * 3 + 1] = rgb[1];
        flattened_palette[i * 3 + 2] = rgb[2];
    }

    let title_font_set = if let Some(ref path) = opts.window_bar_font_family {
        load_font_family(Some(path))
            .map(|l| l.font_set)
            .unwrap_or_else(|_| font_set.clone())
    } else {
        font_set.clone()
    };

    let mut encoder: Option<(gif::Encoder<SharedBufWriter>, SharedBufWriter)> = None;

    let mut glyph_cache = GlyphCache::new();
    let mut ascii_cache = AsciiGlyphCache::new();
    let mut dirty = Vec::new();
    let mut fallback_scales = vec![None; font_set.fonts.len()];
    let mut last_seen_t_ms = 0u32;
    let mut pending_frame: Option<PendingGifFrame> = None;
    let mut prev_frame: Option<RawFrame> = None;
    let mut prev_dirty_rect: Option<PixelRect> = None;
    let mut frame_index = 0usize;

    let pixel_count = (cfg.canvas_w * cfg.canvas_h) as usize;
    let mut canvas_buf = vec![TRANSPARENT_COLOR_INDEX; pixel_count];
    let mut composited_buf = vec![TRANSPARENT_COLOR_INDEX; pixel_count];
    let cw = cfg.canvas_w as usize;

    while let Ok(frame) = rx.recv() {
        if let Some(ref prev) = prev_frame
            && frame.is_visually_identical(prev)
        {
            last_seen_t_ms = frame.t_ms;
            continue;
        }

        if no_system_fonts {
            for cell in &frame.cells {
                for ch in cell.text.chars() {
                    if is_box_drawing(ch) || is_braille(ch) {
                        continue;
                    }
                    let (_, font) = font_set.select_for_char(cell.flags, ch);
                    if font.glyph_id(ch).0 == 0 {
                        return Err(anyhow!(
                            "Glyph not found in embedded fonts for character '{}' (U+{:04X})",
                            ch,
                            ch as u32
                        ));
                    }
                }
            }
        }

        if prev_frame.is_some()
            && let Some(r) = prev_dirty_rect
        {
            let row_w = (r.max_x - r.min_x) as usize;
            for y in r.min_y..r.max_y {
                let start = y as usize * cw + r.min_x as usize;
                canvas_buf[start..start + row_w].fill(TRANSPARENT_COLOR_INDEX);
            }
        }

        let is_first_frame = prev_frame.is_none();
        let prev_composited = (!is_first_frame).then_some(composited_buf.as_slice());

        let dirty_rect = {
            let _rast_timer = crate::telemetry::ScopeTimer::new("gif_rasterize_frame");
            rasterize_raw_frame_idx(
                &mut canvas_buf,
                prev_composited,
                &frame,
                prev_frame.as_ref(),
                &font_set,
                &title_font_set,
                scale,
                baseline,
                cfg,
                &mut glyph_cache,
                &mut ascii_cache,
                &mut palette_lookup,
                &mut dirty,
                &mut fallback_scales,
                opts.window_bar_title.as_deref(),
                opts.window_bar_font_size,
            )
        };
        prev_dirty_rect = dirty_rect;

        last_seen_t_ms = frame.t_ms;

        let next_pending = if is_first_frame {
            composited_buf.copy_from_slice(&canvas_buf);
            let mut first_pixels = canvas_buf.clone();
            let (local_palette, transparent) =
                try_compact_local_palette(&mut first_pixels, false, &palette_lookup.palette);
            Some(PendingGifFrame {
                left: 0,
                top: 0,
                width: cfg.canvas_w as u16,
                height: cfg.canvas_h as u16,
                pixels: first_pixels,
                t_ms: frame.t_ms,
                transparent,
                local_palette,
            })
        } else if let Some(dr) = dirty_rect {
            const MIN_TRANSPARENT_RUN: usize = 16;
            const MIN_ADJ_TRANSPARENT_RUN: usize = 8;

            let mut min_x = u32::MAX;
            let mut min_y = u32::MAX;
            let mut max_x = 0u32;
            let mut max_y = 0u32;

            for y in dr.min_y..dr.max_y {
                let row_off = y as usize * cw;
                let src_row =
                    &mut canvas_buf[row_off + dr.min_x as usize..row_off + dr.max_x as usize];
                let dst_row =
                    &mut composited_buf[row_off + dr.min_x as usize..row_off + dr.max_x as usize];

                // Track runs of unchanged opaque pixels (`src == dst`) so we only replace
                // long unchanged runs (or runs adjacent to existing transparency) with
                // `TRANSPARENT_COLOR_INDEX`, avoiding LZW fragmentation inside glyphs.
                let mut same_start: Option<usize> = None;
                let mut touched_trans_before = false;
                let row_len = src_row.len();

                for dx in 0..row_len {
                    let src = src_row[dx];
                    if src == TRANSPARENT_COLOR_INDEX {
                        if let Some(start) = same_start.take()
                            && dx - start >= MIN_ADJ_TRANSPARENT_RUN
                        {
                            src_row[start..dx].fill(TRANSPARENT_COLOR_INDEX);
                        }
                        touched_trans_before = true;
                        continue;
                    }
                    let dst = dst_row[dx];
                    if src == dst {
                        if same_start.is_none() {
                            same_start = Some(dx);
                        }
                    } else {
                        if let Some(start) = same_start.take() {
                            let threshold = if touched_trans_before {
                                MIN_ADJ_TRANSPARENT_RUN
                            } else {
                                MIN_TRANSPARENT_RUN
                            };
                            if dx - start >= threshold {
                                src_row[start..dx].fill(TRANSPARENT_COLOR_INDEX);
                            }
                        }
                        touched_trans_before = false;
                        dst_row[dx] = src;
                        let x = dr.min_x + dx as u32;
                        if x < min_x {
                            min_x = x;
                        }
                        if x > max_x {
                            max_x = x;
                        }
                        if y < min_y {
                            min_y = y;
                        }
                        if y > max_y {
                            max_y = y;
                        }
                    }
                }
                if let Some(start) = same_start {
                    let threshold = if touched_trans_before {
                        MIN_ADJ_TRANSPARENT_RUN
                    } else {
                        MIN_TRANSPARENT_RUN
                    };
                    if row_len - start >= threshold {
                        src_row[start..row_len].fill(TRANSPARENT_COLOR_INDEX);
                    }
                }
            }

            if min_x <= max_x {
                let sub_w = (max_x - min_x + 1) as usize;
                let sub_h = (max_y - min_y + 1) as usize;
                let mut sub_pixels = Vec::with_capacity(sub_w * sub_h);
                for y in min_y..=max_y {
                    let start = y as usize * cw + min_x as usize;
                    sub_pixels.extend_from_slice(&canvas_buf[start..start + sub_w]);
                }
                let (local_palette, transparent) =
                    try_compact_local_palette(&mut sub_pixels, true, &palette_lookup.palette);
                Some(PendingGifFrame {
                    left: min_x as u16,
                    top: min_y as u16,
                    width: sub_w as u16,
                    height: sub_h as u16,
                    pixels: sub_pixels,
                    t_ms: frame.t_ms,
                    transparent,
                    local_palette,
                })
            } else {
                None
            }
        } else {
            None
        };

        prev_frame = Some(frame);

        let Some(next_sub) = next_pending else {
            continue;
        };

        if let Some(pending) = pending_frame.take() {
            let (enc, writer) = ensure_gif_encoder(&mut encoder, &out, cfg, &flattened_palette)?;
            let delay_ms = next_sub.t_ms.saturating_sub(pending.t_ms);
            {
                let _write_timer = crate::telemetry::ScopeTimer::new("gif_write_frame");
                write_gif_frame(enc, pending, delay_ms)?;
                writer.flush().context("flush gif frame")?;
            }
            frame_index += 1;
        }

        pending_frame = Some(next_sub);
    }

    if let Some(pending) = pending_frame.take() {
        let (enc, writer) = ensure_gif_encoder(&mut encoder, &out, cfg, &flattened_palette)?;
        let delay_ms = last_seen_t_ms.saturating_sub(pending.t_ms).max(33);
        {
            let _write_timer = crate::telemetry::ScopeTimer::new("gif_write_frame");
            write_gif_frame(enc, pending, delay_ms)?;
            writer.flush().context("flush gif frame")?;
        }
        frame_index += 1;
    }

    if frame_index == 0 {
        return Err(anyhow!("gif renderer received no frames"));
    }

    if let Some((mut enc, mut writer)) = encoder.take() {
        let _finalize_timer = crate::telemetry::ScopeTimer::new("gif_finalize_comment");
        let elapsed_ms = start_time.elapsed().as_millis();
        let comment_str = format!("Created by evp | elapsed_ms={elapsed_ms} frames={frame_index}");
        let comment_bytes = comment_str.as_bytes();
        let len = comment_bytes.len().min(255);
        let _ = enc.write_raw_extension(gif::Extension::Comment.into(), &[&comment_bytes[..len]]);
        drop(enc); // Emits GIF trailer (`0x3B`) into `writer`.
        writer.flush().context("flush gif trailer")?;
    }

    Ok(())
}

fn ensure_gif_encoder<'a>(
    encoder: &'a mut Option<(gif::Encoder<SharedBufWriter>, SharedBufWriter)>,
    out: &Path,
    cfg: ViewportConfig,
    flattened_palette: &[u8; 768],
) -> Result<&'a mut (gif::Encoder<SharedBufWriter>, SharedBufWriter)> {
    if encoder.is_none() {
        if let Some(parent) = out.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating parent directory for {}", out.display()))?;
        }
        let file =
            std::fs::File::create(out).with_context(|| format!("create {}", out.display()))?;
        let writer = SharedBufWriter(Rc::new(RefCell::new(BufWriter::with_capacity(
            256 * 1024,
            file,
        ))));
        let mut enc = gif::Encoder::new(
            writer.clone(),
            cfg.canvas_w as u16,
            cfg.canvas_h as u16,
            flattened_palette,
        )
        .context("initialize gif encoder")?;
        enc.set_repeat(gif::Repeat::Infinite)
            .context("set gif repeat")?;
        *encoder = Some((enc, writer));
    }
    Ok(encoder.as_mut().expect("encoder initialized"))
}

fn write_gif_frame<W: std::io::Write>(
    encoder: &mut gif::Encoder<W>,
    frame: PendingGifFrame,
    delay_ms: u32,
) -> Result<()> {
    let gif_frame = gif::Frame {
        width: frame.width,
        height: frame.height,
        left: frame.left,
        top: frame.top,
        delay: ((delay_ms + 5) / 10).max(1) as u16,
        transparent: frame.transparent,
        dispose: gif::DisposalMethod::Keep,
        palette: frame.local_palette,
        buffer: std::borrow::Cow::Owned(frame.pixels),
        ..Default::default()
    };

    encoder.write_frame(&gif_frame).context("write gif frame")?;
    Ok(())
}
