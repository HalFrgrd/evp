//! Render a [`Recording`] to an animated GIF using a streaming 256-color
//! delta encoder.
//!
//! We build a cohesive 256-color global palette from the active terminal theme
//! (interpolated in CIE Lab space, reserving index 255 for transparency),
//! rasterise only changed cells per frame using cached `ab_glyph` coverage
//! bitmaps, and stream frames directly into [`gif::Encoder`] with
//! [`gif::DisposalMethod::Keep`].

use std::{
    cell::RefCell,
    collections::HashMap,
    io::{BufWriter, Write as _},
    path::{Path, PathBuf},
    rc::Rc,
    thread::{self, JoinHandle},
};

use ab_glyph::{Font, FontArc, Glyph, GlyphId, PxScale, ScaleFont};
use anyhow::{Context, Result, anyhow};
use unicode_width::UnicodeWidthStr;

use crate::font::{FontSet, load_font_family};
use crate::render_common::{is_box_drawing, is_braille};
use crossbeam_channel::{Receiver, Sender, bounded};
use tracing::{debug, warn};

use crate::{
    recording::{CellSnap, RawFrame, Recording, style_flags},
    render_common::{RAW_FRAME_CONSUMER_CHANNEL_CAPACITY, RenderOptions, ViewportConfig},
    style::{WINDOW_BAR_COLORS, WindowBarStyle, window_bar_dot_inset, window_bar_dot_metrics},
};

const TRANSPARENT_COLOR_INDEX: u8 = 255;

const MOUSE_POINTER_WIDTH: u32 = 12;
const MOUSE_POINTER_HEIGHT: u32 = 19;

const MOUSE_RIPPLE_CLICK_RADIUS: u32 = 16;
const MOUSE_RIPPLE_DRAG_RADIUS: u32 = 32;
const MOUSE_RIPPLE_MAX_RADIUS: i32 = 48; // Bounding box padding for mouse updates

/// Cache key identifying a rasterised glyph outline.
#[derive(Hash, Eq, PartialEq)]
struct GlyphCacheKey {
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
struct GlyphBitmap {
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
struct PixelRect {
    min_x: u32,
    min_y: u32,
    max_x: u32,
    max_y: u32,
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

/// O(1) direct-indexed glyph cache for printable ASCII (`0x20..=0x7E`) across the
/// 4 bold/italic primary style combinations, bypassing `select_for_char` and `HashMap`
/// hashing for the common case.
struct AsciiGlyphCache {
    /// `[style_bucket][ascii - 0x20]`: `None` = not yet populated, `Some(bm_opt)` = cached.
    entries: [[Option<Option<GlyphBitmap>>; 95]; 4],
}

impl AsciiGlyphCache {
    fn new() -> Self {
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

/// If `pixels` uses at most 128 distinct palette entries (including transparency) and is
/// large enough that the smaller LZW `min_code_size` outweighs the local color table bytes,
/// remaps `pixels` in-place and returns `(Some(local_palette), remapped_transparent_idx)`.
fn try_compact_local_palette(
    pixels: &mut [u8],
    has_transparent_flag: bool,
    global_palette: &[[u8; 3]; 256],
) -> (Option<Vec<u8>>, Option<u8>) {
    // Smallest possible LCT (4 colors, saved_bits=6) needs at least (4 * 400) / 6 = 266 pixels.
    if pixels.len() < 266 {
        return (
            None,
            has_transparent_flag.then_some(TRANSPARENT_COLOR_INDEX),
        );
    }

    let mut remap = [u8::MAX; 256];
    let mut local_rgb = [0u8; 128 * 3];
    let mut unique = 0usize;
    let mut saw_transparent = false;

    for &px in pixels.iter() {
        if has_transparent_flag && px == TRANSPARENT_COLOR_INDEX {
            saw_transparent = true;
            continue;
        }
        let slot = &mut remap[px as usize];
        if *slot == u8::MAX {
            if unique >= 128 {
                return (
                    None,
                    has_transparent_flag.then_some(TRANSPARENT_COLOR_INDEX),
                );
            }
            *slot = unique as u8;
            let rgb = global_palette[px as usize];
            local_rgb[unique * 3] = rgb[0];
            local_rgb[unique * 3 + 1] = rgb[1];
            local_rgb[unique * 3 + 2] = rgb[2];
            unique += 1;
        }
    }

    let total_slots = unique + usize::from(saw_transparent);
    if total_slots == 0 || total_slots > 128 {
        return (
            None,
            has_transparent_flag.then_some(TRANSPARENT_COLOR_INDEX),
        );
    }

    let table_len = total_slots.next_power_of_two().max(4);
    let bits = table_len.trailing_zeros() as usize; // 2..=7
    let saved_bits = 8 - bits;
    let min_pixels = (table_len * 400) / saved_bits;
    if pixels.len() < min_pixels {
        return (
            None,
            has_transparent_flag.then_some(TRANSPARENT_COLOR_INDEX),
        );
    }

    let trans_idx = saw_transparent.then_some(unique as u8);
    if let Some(t_idx) = trans_idx {
        for p in pixels.iter_mut() {
            *p = if *p == TRANSPARENT_COLOR_INDEX {
                t_idx
            } else {
                remap[*p as usize]
            };
        }
    } else {
        for p in pixels.iter_mut() {
            *p = remap[*p as usize];
        }
    }

    let mut pal = vec![0u8; table_len * 3];
    pal[..unique * 3].copy_from_slice(&local_rgb[..unique * 3]);
    (Some(pal), trans_idx)
}

/// Direct-mapped L2-resident exact cache + lazy 6-bit-per-channel (`64×64×64`) blend LUT
/// in front of SIMD-friendly 255-entry Euclidean RGB matching.
///
/// - [`find`] is 100% bit-exact for solid cell colours, theme colours, shadows, and window bars.
/// - [`find_blended`] uses the lazy `64×64×64` LUT (max channel quantization ±1.5/255, far
///   finer than a 256-colour palette step) for O(1) anti-aliased edge pixel blending without
///   cache thrashing on truecolour stress workloads.
struct PaletteLookup {
    palette: [[u8; 3]; 256],
    /// Structure-of-Arrays channel tables (entry 255 padded to far-away sentinel) for
    /// auto-vectorized nearest-colour scans on cache misses.
    pr: [i16; 256],
    pg: [i16; 256],
    pb: [i16; 256],
    keys: Vec<u32>,
    vals: Vec<u8>,
    /// Lazy 64×64×64 RGB lookup table (`u8::MAX` = unpopulated) for anti-aliased blending.
    lut6: Vec<u8>,
}

impl PaletteLookup {
    const CACHE_LEN: usize = 16384;
    const CACHE_MASK: usize = Self::CACHE_LEN - 1;

    fn new(palette: [[u8; 3]; 256]) -> Self {
        let mut pr = [0i16; 256];
        let mut pg = [0i16; 256];
        let mut pb = [0i16; 256];
        for i in 0..TRANSPARENT_COLOR_INDEX as usize {
            pr[i] = palette[i][0] as i16;
            pg[i] = palette[i][1] as i16;
            pb[i] = palette[i][2] as i16;
        }
        // Index 255 is transparency; place far away so a fixed 256-lane SIMD loop never picks it.
        pr[TRANSPARENT_COLOR_INDEX as usize] = 10000;
        pg[TRANSPARENT_COLOR_INDEX as usize] = 10000;
        pb[TRANSPARENT_COLOR_INDEX as usize] = 10000;
        Self {
            palette,
            pr,
            pg,
            pb,
            keys: vec![u32::MAX; Self::CACHE_LEN],
            vals: vec![0; Self::CACHE_LEN],
            lut6: vec![u8::MAX; 64 * 64 * 64],
        }
    }

    #[inline]
    fn find(&mut self, color: [u8; 3]) -> u8 {
        let key = ((color[0] as u32) << 16) | ((color[1] as u32) << 8) | (color[2] as u32);
        let slot = ((key.wrapping_mul(0x9E37_79B1)) >> 18) as usize & Self::CACHE_MASK;
        if self.keys[slot] == key {
            return self.vals[slot];
        }
        let best = self.find_uncached(color);
        self.keys[slot] = key;
        self.vals[slot] = best;
        best
    }

    #[inline]
    fn find_blended(&mut self, color: [u8; 3]) -> u8 {
        let r6 = (color[0] >> 2) as usize;
        let g6 = (color[1] >> 2) as usize;
        let b6 = (color[2] >> 2) as usize;
        let idx = (r6 << 12) | (g6 << 6) | b6;
        let cached = self.lut6[idx];
        if cached != u8::MAX {
            return cached;
        }
        let center = [
            ((r6 as u8) << 2) | 2,
            ((g6 as u8) << 2) | 2,
            ((b6 as u8) << 2) | 2,
        ];
        let best = self.find_uncached(center);
        self.lut6[idx] = best;
        best
    }

    #[inline(never)]
    fn find_uncached(&self, color: [u8; 3]) -> u8 {
        let cr = color[0] as i32;
        let cg = color[1] as i32;
        let cb = color[2] as i32;

        // Compute all 256 squared distances into a stack array so LLVM auto-vectorizes
        // the arithmetic loop cleanly with NEON/SSE/AVX, then pick the first minimum.
        let mut dists = [u32::MAX; 256];
        for i in 0..256 {
            let dr = cr - self.pr[i] as i32;
            let dg = cg - self.pg[i] as i32;
            let db = cb - self.pb[i] as i32;
            dists[i] = (dr * dr + dg * dg + db * db) as u32;
        }
        let mut min_dist = u32::MAX;
        let mut best_idx = 0usize;
        for (i, &d) in dists
            .iter()
            .enumerate()
            .take(TRANSPARENT_COLOR_INDEX as usize)
        {
            if d < min_dist {
                min_dist = d;
                best_idx = i;
            }
        }
        best_idx as u8
    }
}

/// Per-session glyph rasterisation cache.
///
/// Maps a `(font_idx, glyph_id, scale)` key to either `None` (the glyph has
/// no visible outline — e.g. space) or `Some(bitmap)` with coverage data that
/// can be blended with any foreground colour.
type GlyphCache = HashMap<GlyphCacheKey, Option<GlyphBitmap>>;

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

fn cell_is_wide(cell: &CellSnap) -> bool {
    !cell.text.is_empty() && !cell.text.is_ascii() && UnicodeWidthStr::width(cell.text.as_str()) > 1
}

#[allow(clippy::too_many_arguments)]
fn rasterize_raw_frame_idx(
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
                for row in 0..rows {
                    for col in 0..cols {
                        let idx = row * cols + col;
                        let prev_idx = row * prev.cols as usize + col;
                        if idx < curr_len
                            && (prev_idx >= prev_len || curr.cells[idx] != prev.cells[prev_idx])
                        {
                            dirty[idx] = true;
                        }
                    }
                }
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

    // Pass 1: paint dirty cell backgrounds so adjacent cell backgrounds never
    // overwrite the right half of wide characters or overhanging ascenders/descenders.
    let mut cell_min_col = usize::MAX;
    let mut cell_max_col = 0usize;
    let mut cell_min_row = usize::MAX;
    let mut cell_max_row = 0usize;

    for row in 0..rows {
        let row_off = row * cols;
        let y = cfg.content_y + row as u32 * cell_h;
        for col in 0..cols {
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
            let bg_idx = palette_lookup.find(bg);
            fill_rect_idx(buf, cfg.canvas_w, x, y, cell_w, cell_h, bg_idx);
        }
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
    let content_x_end = cfg.content_x + cols as u32 * cell_w;
    let content_y_end = cfg.content_y + rows as u32 * cell_h;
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

fn blend_rgb(fg: [u8; 3], bg: [u8; 3], alpha: f32) -> [u8; 3] {
    [
        (fg[0] as f32 * alpha + bg[0] as f32 * (1.0 - alpha))
            .round()
            .clamp(0.0, 255.0) as u8,
        (fg[1] as f32 * alpha + bg[1] as f32 * (1.0 - alpha))
            .round()
            .clamp(0.0, 255.0) as u8,
        (fg[2] as f32 * alpha + bg[2] as f32 * (1.0 - alpha))
            .round()
            .clamp(0.0, 255.0) as u8,
    ]
}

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

fn margin_pixel_idx(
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

fn draw_window_shadow_idx(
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

fn draw_window_rim_idx(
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

fn dim_color(fg: [u8; 3], bg: [u8; 3]) -> [u8; 3] {
    [
        ((fg[0] as u16 + bg[0] as u16) / 2) as u8,
        ((fg[1] as u16 + bg[1] as u16) / 2) as u8,
        ((fg[2] as u16 + bg[2] as u16) / 2) as u8,
    ]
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

fn inside_rounded_rect(x: u32, y: u32, cfg: ViewportConfig, radius: i64) -> bool {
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

fn draw_window_bar_idx(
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

#[allow(clippy::too_many_arguments)]
fn draw_aa_ring_idx(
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
fn draw_aa_circle_idx(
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

fn mask_outside_rounded_rect_idx(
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

fn clamp(low: f32, high: f32, n: f32) -> f32 {
    n.clamp(low, high)
}

fn rgb_to_lab(rgb: [u8; 3]) -> [f32; 3] {
    let r_val = rgb[0] as f32 / 255.0;
    let g_val = rgb[1] as f32 / 255.0;
    let b_val = rgb[2] as f32 / 255.0;

    let r = if r_val <= 0.04045 {
        r_val / 12.92
    } else {
        ((r_val + 0.055) / 1.055).powf(2.4)
    };
    let g = if g_val <= 0.04045 {
        g_val / 12.92
    } else {
        ((g_val + 0.055) / 1.055).powf(2.4)
    };
    let b = if b_val <= 0.04045 {
        b_val / 12.92
    } else {
        ((b_val + 0.055) / 1.055).powf(2.4)
    };

    let x = (r * 0.4124 + g * 0.3576 + b * 0.1805) / 0.95047;
    let y = r * 0.2126 + g * 0.7152 + b * 0.0722;
    let z = (r * 0.0193 + g * 0.1192 + b * 0.9505) / 1.08883;

    let fx = if x > 0.008856 {
        x.powf(1.0 / 3.0)
    } else {
        7.787 * x + 16.0 / 116.0
    };
    let fy = if y > 0.008856 {
        y.powf(1.0 / 3.0)
    } else {
        7.787 * y + 16.0 / 116.0
    };
    let fz = if z > 0.008856 {
        z.powf(1.0 / 3.0)
    } else {
        7.787 * z + 16.0 / 116.0
    };

    [116.0 * fy - 16.0, 500.0 * (fx - fy), 200.0 * (fy - fz)]
}

fn lab_to_rgb(lab: [f32; 3]) -> [u8; 3] {
    let l = lab[0];
    let a = lab[1];
    let b = lab[2];

    let fy = (l + 16.0) / 116.0;
    let fx = a / 500.0 + fy;
    let fz = fy - b / 200.0;

    let fx3 = fx * fx * fx;
    let fy3 = fy * fy * fy;
    let fz3 = fz * fz * fz;

    let x = if fx3 > 0.008856 {
        fx3
    } else {
        (fx - 16.0 / 116.0) / 7.787
    };
    let y = if fy3 > 0.008856 {
        fy3
    } else {
        (fy - 16.0 / 116.0) / 7.787
    };
    let z = if fz3 > 0.008856 {
        fz3
    } else {
        (fz - 16.0 / 116.0) / 7.787
    };

    let x = x * 0.95047;
    let z = z * 1.08883;

    let r_lin = x * 3.2406 + y * -1.5372 + z * -0.4986;
    let g_lin = x * -0.9689 + y * 1.8758 + z * 0.0415;
    let b_lin = x * 0.0557 + y * -0.2040 + z * 1.0570;

    let r = if r_lin <= 0.0031308 {
        12.92 * r_lin
    } else {
        1.055 * r_lin.powf(1.0 / 2.4) - 0.055
    };
    let g = if g_lin <= 0.0031308 {
        12.92 * g_lin
    } else {
        1.055 * g_lin.powf(1.0 / 2.4) - 0.055
    };
    let b = if b_lin <= 0.0031308 {
        12.92 * b_lin
    } else {
        1.055 * b_lin.powf(1.0 / 2.4) - 0.055
    };

    [
        clamp(0.0, 255.0, r * 255.0 + 0.5) as u8,
        clamp(0.0, 255.0, g * 255.0 + 0.5) as u8,
        clamp(0.0, 255.0, b * 255.0 + 0.5) as u8,
    ]
}

fn lerp_lab(t: f32, lab1: [f32; 3], lab2: [f32; 3]) -> [f32; 3] {
    [
        lab1[0] + t * (lab2[0] - lab1[0]),
        lab1[1] + t * (lab2[1] - lab1[1]),
        lab1[2] + t * (lab2[2] - lab1[2]),
    ]
}

/// Generates a cohesive 256-color palette based on the active terminal theme.
fn generate_256_palette(
    base16: [[u8; 3]; 16],
    bg: [u8; 3],
    fg: [u8; 3],
    margin_fill: [u8; 3],
    window_bar: WindowBarStyle,
    window_shadow: bool,
) -> [[u8; 3]; 256] {
    let bg_lab = rgb_to_lab(bg);
    let fg_lab = rgb_to_lab(fg);

    let base8_lab = [
        bg_lab,
        rgb_to_lab(base16[1]),
        rgb_to_lab(base16[2]),
        rgb_to_lab(base16[3]),
        rgb_to_lab(base16[4]),
        rgb_to_lab(base16[5]),
        rgb_to_lab(base16[6]),
        fg_lab,
    ];

    let mut palette = [[0u8; 3]; 256];
    palette[..16].copy_from_slice(&base16);

    let mut idx = 16;
    for r in 0..6 {
        let c0 = lerp_lab(r as f32 / 5.0, base8_lab[0], base8_lab[1]);
        let c1 = lerp_lab(r as f32 / 5.0, base8_lab[2], base8_lab[3]);
        let c2 = lerp_lab(r as f32 / 5.0, base8_lab[4], base8_lab[5]);
        let c3 = lerp_lab(r as f32 / 5.0, base8_lab[6], base8_lab[7]);
        for g in 0..6 {
            let c4 = lerp_lab(g as f32 / 5.0, c0, c1);
            let c5 = lerp_lab(g as f32 / 5.0, c2, c3);
            for b in 0..6 {
                let c6 = lerp_lab(b as f32 / 5.0, c4, c5);
                if idx < 232 {
                    palette[idx] = lab_to_rgb(c6);
                    idx += 1;
                }
            }
        }
    }

    // Reserve dedicated slots from index 254 downward for exact margin_fill,
    // window-bar traffic lights + AA midpoints, and floating shadow ramp + rim.
    let mut reserved_start = 254usize;
    palette[254] = margin_fill;

    if window_bar.enabled() {
        reserved_start -= 6;
        for (i, &c) in WINDOW_BAR_COLORS.iter().enumerate() {
            palette[reserved_start + i] = dim_color(c, bg);
            palette[reserved_start + 3 + i] = c;
        }
    }

    if window_shadow {
        // Reserve 12 smooth shadow opacity steps across 0.02..0.38 plus 1 rim
        // highlight slot so the Gaussian drop shadow renders without banding or stipple.
        const SHADOW_STEPS: usize = 12;
        reserved_start -= SHADOW_STEPS + 1;
        for i in 0..SHADOW_STEPS {
            let alpha = 0.02 + (i as f32 / (SHADOW_STEPS - 1) as f32) * 0.36;
            palette[reserved_start + i] = blend_rgb([0, 0, 0], margin_fill, alpha);
        }
        palette[reserved_start + SHADOW_STEPS] = blend_rgb([255, 255, 255], bg, 0.15);
    }

    let gray_steps = reserved_start.saturating_sub(idx);
    for i in 0..gray_steps {
        let t = (i as f32 + 1.0) / (gray_steps as f32 + 1.0);
        let lab = lerp_lab(t, base8_lab[0], base8_lab[7]);
        palette[idx] = lab_to_rgb(lab);
        idx += 1;
    }

    palette[TRANSPARENT_COLOR_INDEX as usize] = [0, 0, 0];

    palette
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
