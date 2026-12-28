//! Animated SVG renderer for [`Recording`].
//!
//! ## Why SVG?
//!
//! - Vector text: the rendered glyphs stay sharp at any zoom level and
//!   are selectable / searchable in the browser.
//! - Tiny diff-friendly artifact: identical-to-previous frames are
//!   skipped entirely; per-frame data is rectangles + text runs rather
//!   than rasterised pixels.
//! - Plays in any browser (and on github.com when embedded as `<img>`)
//!   via SMIL animations — no JS required.
//!
//! ## Animation model
//!
//! We use a **cell-based** animation model. Instead of showing/hiding
//! entire frame groups (which causes characters to flash briefly then
//! disappear), we track each cell position across frames and emit one
//! SVG element per "span" — the time interval during which a cell has
//! identical visual content (text, fg, bg, style). Each element uses a
//! `<set>` to be visible only for its span duration.
//!
//! A single dummy `<animate id="t">` provides a synchronised global
//! timer of `total_duration` seconds with `repeatCount="indefinite"`.
//! Each cell-span element references this timer so the animation loops.
//!
//! ## Style mapping
//!
//! - Cell background  → `<rect fill="#rrggbb">` (only emitted when not
//!   the canvas default).
//! - Cell text        → `<text>`; runs of cells with identical
//!   foreground/style are coalesced into a single `<text>` element.
//! - Bold / italic    → `font-weight` / `font-style` attributes.
//! - Underline        → a 1-pixel `<rect>` at the cell baseline.
//! - Inverse          → the cell's bg/fg are swapped before emission.
//! - Cursor           → an inverted-fill rect over the cell, sourced from
//!   the recorded cursor position.

mod box_drawing;
mod fonts;
mod optimize;
mod serialize;
#[cfg(test)]
mod tests;

use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::Write,
    path::{Path, PathBuf},
    thread::{self, JoinHandle},
};

use anyhow::{Context, Result, anyhow};
use crossbeam_channel::{Receiver, Sender, bounded};
use flate2::Compression;
use flate2::write::GzEncoder;
use unicode_width::UnicodeWidthChar;

use crate::{
    font::load_font_family,
    recording::{RawFrame, Recording, style_flags},
    render_common::{
        RAW_FRAME_CONSUMER_CHANNEL_CAPACITY, ViewportConfig, is_box_drawing, is_braille,
    },
    style::{WINDOW_BAR_COLORS, window_bar_dot_inset, window_bar_dot_metrics},
};

use self::fonts::generate_style_block;

pub use self::optimize::{
    append_newlines_to_final_tspans, group_text_elements_by_row_and_time,
    group_text_elements_final, optimize_bg_rect_scroll, optimize_bg_rects, optimize_rows,
    optimize_tspans,
};
pub use self::serialize::{
    AnimatedProperty, BgRect, CursorRect, MouseSpan, StyleAnimation, StyleKeyframe, SvgDoc,
    SvgImageDef, SvgImageSpan, TSpan, TextElement, TitleSegment, WindowBarCircle, YAnimation,
};

/// Tunables for the SVG renderer.
#[derive(Debug, Clone)]
pub struct SvgOptions {
    /// Optional path to a custom TTF font file.
    pub font_path: Option<String>,
    /// CSS `font-family` value applied to every `<text>` element.
    /// Defaults to a stack of common monospace families.
    pub font_family: String,
    /// `font-size` (CSS px) for the rendered glyphs. The recording's
    /// `cell_width_px` / `cell_height_px` are *layout* metrics — we
    /// honour them as cell sizes regardless, but `font_size` is what
    /// actually controls glyph height in the browser.
    pub font_size: f32,
    /// Whether to embed base64-encoded subset font data in the SVG.
    /// If false, relies entirely on system fonts.
    pub embed_fonts: bool,
    /// Whether to exclude system fonts from the font-family stack.
    pub no_system_fonts: bool,
    /// Whether this is a static screenshot (disables all animation/SMIL elements).
    pub is_screenshot: bool,
    pub window_bar_title: Option<String>,
    pub window_bar_font_family: Option<String>,
    pub window_bar_font_size: Option<f32>,
}

pub struct SvgStreamHandle {
    pub tx: Sender<RawFrame>,
    join: JoinHandle<Result<()>>,
}

impl SvgStreamHandle {
    pub fn join(self) -> Result<()> {
        drop(self.tx);
        self.join.join().expect("svg stream worker panicked")
    }
}

pub fn spawn_svg_stream(
    cfg: ViewportConfig,
    opts: SvgOptions,
    output: PathBuf,
) -> Result<SvgStreamHandle> {
    let _timer = crate::telemetry::ScopeTimer::new("spawn_svg_stream_setup");
    let (tx, rx): (Sender<RawFrame>, Receiver<RawFrame>) =
        bounded(RAW_FRAME_CONSUMER_CHANNEL_CAPACITY);
    let join = thread::Builder::new()
        .name("evp-svg-stream".into())
        .spawn(move || run_svg_stream_worker(rx, cfg, opts, output))
        .expect("failed to spawn svg stream worker");
    Ok(SvgStreamHandle { tx, join })
}

impl Default for SvgOptions {
    fn default() -> Self {
        Self {
            font_path: None,
            font_family: "'JetBrainsMono Nerd Font Mono', 'Noto Sans Mono', 'Noto Emoji', 'Noto Sans Symbols 2', 'Noto Sans Mono CJK JP', 'unifont_upper', 'unifont_csur', ui-monospace, Menlo, Consolas, 'DejaVu Sans Mono', monospace".to_string(),
            font_size: 16.0,
            embed_fonts: true,
            no_system_fonts: false,
            is_screenshot: false,
            window_bar_title: None,
            window_bar_font_family: None,
            window_bar_font_size: None,
        }
    }
}

/// Render `rec` as an animated SVG written to `out`.
pub fn render_svg(rec: &Recording, opts: &SvgOptions, out: &Path) -> Result<()> {
    let stream = spawn_svg_stream(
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

/// Same as [`render_svg`] but returns the document as a `String` —
/// useful for tests and for callers embedding the SVG inline.
pub fn render_svg_to_string(rec: &Recording, opts: &SvgOptions) -> Result<String> {
    let start_time = std::time::Instant::now();
    let cfg = ViewportConfig::new(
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
    );

    // Reconstruct every frame incrementally in O(N).
    let mut frames: Vec<RawFrame> = Vec::with_capacity(rec.frames.len());
    for (i, f) in rec.reconstruct_iter().enumerate() {
        let f = f.ok_or_else(|| anyhow!("failed to reconstruct frame {i}"))?;
        frames.push(f);
    }

    render_from_frames(&frames, cfg, opts, start_time)
}

/// Render a single [`RawFrame`] as a static SVG document returned as a `String`.
pub fn render_svg_frame_to_string(
    frame: &RawFrame,
    cfg: ViewportConfig,
    opts: &SvgOptions,
) -> Result<String> {
    let start_time = std::time::Instant::now();
    render_from_frames(std::slice::from_ref(frame), cfg, opts, start_time)
}

// ---------------------------------------------------------------------------
// Core rendering logic shared by both paths
// ---------------------------------------------------------------------------

/// Visual state of a single cell, used for diffing across frames.
#[derive(Clone, PartialEq, Eq)]
struct CellVisual {
    text: String,
    fg: [u8; 3],
    bg: [u8; 3],
    flags: u8,
}

impl CellVisual {
    fn from_snap(cell: &crate::recording::CellSnap) -> Self {
        let (fg, bg) = effective_colors(cell);
        Self {
            text: cell.text.clone(),
            fg,
            bg,
            flags: cell.flags,
        }
    }

    fn is_blank(&self, default_bg: [u8; 3]) -> bool {
        self.text.is_empty() && self.bg == default_bg
    }
}

fn is_wide_char(ch: char) -> bool {
    ch.width() == Some(2)
}

fn get_frame_visuals(frame: &RawFrame) -> Vec<CellVisual> {
    let cols = frame.cols as usize;
    let rows = frame.rows as usize;
    let default_bg = frame.default_bg;
    let mut visuals = Vec::with_capacity(frame.cells.len());

    for r in 0..rows {
        let mut last_active = None;
        for c in (0..cols).rev() {
            let idx = r * cols + c;
            let cell = &frame.cells[idx];
            if !cell.text.is_empty() || cell.bg != default_bg {
                last_active = Some(c);
                break;
            }
        }

        for c in 0..cols {
            let idx = r * cols + c;
            let cell = &frame.cells[idx];
            let mut visual = CellVisual::from_snap(cell);

            let prev_is_wide = if c > 0 {
                let prev_idx = r * cols + (c - 1);
                let prev_cell = &frame.cells[prev_idx];
                prev_cell
                    .text
                    .chars()
                    .next()
                    .map(is_wide_char)
                    .unwrap_or(false)
            } else {
                false
            };

            if visual.text.is_empty()
                && last_active.is_some()
                && c <= last_active.unwrap()
                && !prev_is_wide
            {
                visual.text = " ".to_string();
            }
            visuals.push(visual);
        }
    }
    visuals
}

/// A time span during which a cell has a particular visual state.
#[derive(Clone)]
struct CellSpan {
    row: u16,
    col: u16,
    start_ms: u32,
    end_ms: u32,
    visual: CellVisual,
    default_bg: [u8; 3],
}

/// A time span during which the cursor is at a particular position.
struct CursorSpan {
    col: u16,
    row: u16,
    start_ms: u32,
    end_ms: u32,
    color: [u8; 3],
}

fn render_from_frames(
    frames: &[RawFrame],
    cfg: ViewportConfig,
    opts: &SvgOptions,
    start_time: std::time::Instant,
) -> Result<String> {
    render_from_frames_with_meta(frames, frames.len(), None, cfg, opts, start_time)
}

fn render_from_frames_with_meta(
    frames: &[RawFrame],
    reported_total_frames: usize,
    last_t_ms_override: Option<u32>,
    cfg: ViewportConfig,
    opts: &SvgOptions,
    start_time: std::time::Instant,
) -> Result<String> {
    let mut cfg = cfg;
    if !frames.is_empty() {
        let max_cols = frames.iter().map(|f| f.cols).max().unwrap_or(cfg.cols);
        let max_rows = frames.iter().map(|f| f.rows).max().unwrap_or(cfg.rows);
        if max_cols > cfg.cols || max_rows > cfg.rows {
            cfg = ViewportConfig::new(
                max_cols.max(cfg.cols),
                max_rows.max(cfg.rows),
                cfg.framerate,
                cfg.cell_width_px,
                cfg.cell_height_px,
                cfg.frame_style,
                cfg.font_size_px,
                cfg.char_height_px,
                cfg.ascent_px,
                cfg.letter_spacing,
            );
        }
    }
    let canvas_w = cfg.canvas_w;
    let canvas_h = cfg.canvas_h;

    if frames.is_empty() {
        return Ok(format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!-- Created with EVP v{evp_ver} (sha: {sha}, empty recording) -->
<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {w} {h}" width="{w}" height="{h}">
</svg>
"#,
            evp_ver = env!("CARGO_PKG_VERSION"),
            sha = env!("VERGEN_GIT_SHA"),
            w = canvas_w,
            h = canvas_h,
        ));
    }

    let frames_buf;
    let frames = if opts.is_screenshot && frames.len() == 1 {
        let mut f = frames[0].clone();
        f.t_ms = 0;
        frames_buf = vec![f];
        &frames_buf[..]
    } else {
        frames
    };

    // Total animation duration (preserve exact duration even if trailing frames were deduplicated).
    let last_t_ms =
        last_t_ms_override.unwrap_or_else(|| frames.last().map(|f| f.t_ms).unwrap_or(0));
    let frame_ms = if cfg.framerate > 0 {
        1000 / cfg.framerate.max(1)
    } else {
        33
    };
    let total_ms = (last_t_ms + frame_ms).max(1);
    let total_s = total_ms as f32 / 1000.0;

    // Deduplicate consecutive visually-identical frames so neither cell diffing nor font
    // scanning wastes work on idle periods.
    let mut unique_frames: Vec<&RawFrame> = Vec::with_capacity(frames.len());
    for frame in frames {
        if let Some(&prev) = unique_frames.last()
            && frame.is_visually_identical(prev)
        {
            continue;
        }
        unique_frames.push(frame);
    }

    let cols = unique_frames
        .iter()
        .map(|f| f.cols)
        .max()
        .unwrap_or(cfg.cols);
    let rows = unique_frames
        .iter()
        .map(|f| f.rows)
        .max()
        .unwrap_or(cfg.rows);
    let cols_usize = cols as usize;
    let rows_usize = rows as usize;
    let num_cells = cols_usize * rows_usize;

    // Build cell spans: track when each cell changes across frames without allocating
    // per-frame `Vec<CellVisual>` copies for unchanged cells.
    let mut cell_spans: Vec<CellSpan> = Vec::new();
    let mut current: Vec<(CellVisual, u32, [u8; 3])> = Vec::with_capacity(num_cells);

    // Initialize with first frame, padding any cells outside its initial grid
    // (when a later `Resize` grows the viewport) as blank.
    let first = unique_frames[0];
    let first_visuals = get_frame_visuals(first);
    let first_cols = first.cols as usize;
    let first_rows = first.rows as usize;
    for r in 0..rows_usize {
        for c in 0..cols_usize {
            let visual = if r < first_rows && c < first_cols {
                first_visuals[r * first_cols + c].clone()
            } else {
                CellVisual {
                    text: String::new(),
                    fg: first.default_fg,
                    bg: first.default_bg,
                    flags: 0,
                }
            };
            current.push((visual, first.t_ms, first.default_bg));
        }
    }

    // Process subsequent visually distinct frames in-place.
    for &frame in unique_frames.iter().skip(1) {
        let default_bg = frame.default_bg;
        let f_cols = frame.cols as usize;
        let f_rows = frame.rows as usize;
        for r in 0..rows_usize {
            let row_off = r * cols_usize;
            let mut last_active: Option<usize> = None;
            if r < f_rows {
                let f_row_off = r * f_cols;
                for c in (0..f_cols).rev() {
                    let cell = &frame.cells[f_row_off + c];
                    if !cell.text.is_empty() || cell.bg != default_bg {
                        last_active = Some(c);
                        break;
                    }
                }
            }

            let mut prev_is_wide = false;
            for c in 0..cols_usize {
                let idx = row_off + c;
                let (fg, bg, flags, eff_text) = if r < f_rows && c < f_cols {
                    let cell = &frame.cells[r * f_cols + c];
                    let (fg, bg) = effective_colors(cell);
                    let eff_text: &str = if cell.text.is_empty()
                        && last_active.is_some_and(|la| c <= la)
                        && !prev_is_wide
                    {
                        " "
                    } else {
                        cell.text.as_str()
                    };
                    prev_is_wide = !cell.text.is_ascii()
                        && cell.text.chars().next().map(is_wide_char).unwrap_or(false);
                    (fg, bg, cell.flags, eff_text)
                } else {
                    prev_is_wide = false;
                    (frame.default_fg, default_bg, 0u8, "")
                };

                let (ref old_visual, start_ms, old_default_bg) = current[idx];
                let visual_changed = old_visual.fg != fg
                    || old_visual.bg != bg
                    || old_visual.flags != flags
                    || old_visual.text.as_str() != eff_text;
                let default_bg_changed = old_visual.bg == old_default_bg
                    && bg == default_bg
                    && old_default_bg != default_bg;

                if visual_changed || default_bg_changed {
                    let new_visual = CellVisual {
                        text: eff_text.to_string(),
                        fg,
                        bg,
                        flags,
                    };
                    let (old_visual, _, _) =
                        std::mem::replace(&mut current[idx], (new_visual, frame.t_ms, default_bg));
                    if !old_visual.is_blank(old_default_bg) {
                        cell_spans.push(CellSpan {
                            row: r as u16,
                            col: c as u16,
                            start_ms,
                            end_ms: frame.t_ms,
                            visual: old_visual,
                            default_bg: old_default_bg,
                        });
                    }
                }
            }
        }
    }

    // Flush remaining spans (move out of `current` instead of cloning).
    for (idx, (visual, start_ms, default_bg)) in current.into_iter().enumerate().take(num_cells) {
        if !visual.is_blank(default_bg) {
            let row = (idx / cols_usize) as u16;
            let col = (idx % cols_usize) as u16;
            cell_spans.push(CellSpan {
                row,
                col,
                start_ms,
                end_ms: total_ms,
                visual,
                default_bg,
            });
        }
    }

    cell_spans.retain(|s| s.start_ms != s.end_ms);

    // Split cell spans row-by-row to align typing transitions and avoid overlapping lifetimes.
    let mut by_row: Vec<Vec<CellSpan>> = (0..rows_usize).map(|_| Vec::new()).collect();
    for span in cell_spans {
        if (span.row as usize) < rows_usize {
            by_row[span.row as usize].push(span);
        }
    }

    let mut split_cell_spans = Vec::new();
    for mut row_spans in by_row {
        if row_spans.is_empty() {
            continue;
        }
        row_spans.sort_by_key(|s| s.end_ms);

        // Drain row_spans in end_ms groups in-place with minimal clones.
        let mut iter = row_spans.into_iter().peekable();
        let mut group = Vec::new();
        while let Some(first) = iter.next() {
            let end = first.end_ms;
            let mut max_start = first.start_ms;
            group.clear();
            group.push(first);
            while let Some(next) = iter.peek() {
                if next.end_ms != end {
                    break;
                }
                let s = iter.next().unwrap();
                if s.start_ms > max_start {
                    max_start = s.start_ms;
                }
                group.push(s);
            }
            for span in group.drain(..) {
                if span.start_ms < max_start {
                    split_cell_spans.push(CellSpan {
                        row: span.row,
                        col: span.col,
                        start_ms: span.start_ms,
                        end_ms: max_start,
                        visual: span.visual.clone(),
                        default_bg: span.default_bg,
                    });
                    split_cell_spans.push(CellSpan {
                        row: span.row,
                        col: span.col,
                        start_ms: max_start,
                        end_ms: span.end_ms,
                        visual: span.visual,
                        default_bg: span.default_bg,
                    });
                } else {
                    split_cell_spans.push(span);
                }
            }
        }
    }
    cell_spans = split_cell_spans;

    // Build cursor spans.
    let mut cursor_spans: Vec<CursorSpan> = Vec::new();
    let mut cur_cursor: Option<(u16, u16, u32, [u8; 3])> = None;

    for &frame in &unique_frames {
        let cc = frame.cursor_color.unwrap_or(frame.default_fg);
        match (cur_cursor, frame.cursor) {
            (None, Some((cx, cy))) => {
                cur_cursor = Some((cx, cy, frame.t_ms, cc));
            }
            (Some((ocx, ocy, start, color)), Some((cx, cy))) => {
                if ocx != cx || ocy != cy || color != cc {
                    cursor_spans.push(CursorSpan {
                        col: ocx,
                        row: ocy,
                        start_ms: start,
                        end_ms: frame.t_ms,
                        color,
                    });
                    cur_cursor = Some((cx, cy, frame.t_ms, cc));
                }
            }
            (Some((ocx, ocy, start, color)), None) => {
                cursor_spans.push(CursorSpan {
                    col: ocx,
                    row: ocy,
                    start_ms: start,
                    end_ms: frame.t_ms,
                    color,
                });
                cur_cursor = None;
            }
            (None, None) => {}
        }
    }
    if let Some((cx, cy, start, color)) = cur_cursor {
        cursor_spans.push(CursorSpan {
            col: cx,
            row: cy,
            start_ms: start,
            end_ms: total_ms,
            color,
        });
    }

    // Build mouse spans.
    let cell_w = cfg.cell_width_px.max(1);
    let cell_h = cfg.cell_height_px.max(1);

    let mut mouse_spans: Vec<MouseSpan> = Vec::new();
    let mut cur_mouse: Option<(f32, f32, crate::recording::MouseState, u32)> = None;

    for &frame in &unique_frames {
        match (cur_mouse, frame.mouse_cursor) {
            (None, Some((col, row, state))) => {
                cur_mouse = Some((col, row, state, frame.t_ms));
            }
            (Some((ocol, orow, ostate, start)), Some((col, row, state))) => {
                if ocol != col || orow != row || ostate != state {
                    let cx = cfg.content_x as f32 + ocol * cell_w as f32 + cell_w as f32 / 2.0;
                    let cy = cfg.content_y as f32 + orow * cell_h as f32 + cell_h as f32 / 2.0;
                    mouse_spans.push(MouseSpan {
                        cx,
                        cy,
                        state: ostate,
                        start_ms: start,
                        end_ms: frame.t_ms,
                    });
                    cur_mouse = Some((col, row, state, frame.t_ms));
                }
            }
            (Some((ocol, orow, ostate, start)), None) => {
                let cx = cfg.content_x as f32 + ocol * cell_w as f32 + cell_w as f32 / 2.0;
                let cy = cfg.content_y as f32 + orow * cell_h as f32 + cell_h as f32 / 2.0;
                mouse_spans.push(MouseSpan {
                    cx,
                    cy,
                    state: ostate,
                    start_ms: start,
                    end_ms: frame.t_ms,
                });
                cur_mouse = None;
            }
            (None, None) => {}
        }
    }
    if let Some((col, row, state, start)) = cur_mouse {
        let cx = cfg.content_x as f32 + col * cell_w as f32 + cell_w as f32 / 2.0;
        let cy = cfg.content_y as f32 + row * cell_h as f32 + cell_h as f32 / 2.0;
        mouse_spans.push(MouseSpan {
            cx,
            cy,
            state,
            start_ms: start,
            end_ms: total_ms,
        });
    }

    // Now emit SVG.
    let mut font_family = if opts.no_system_fonts {
        const SYSTEM_FONTS: &[&str] = &[
            "ui-monospace",
            "Menlo",
            "Consolas",
            "'DejaVu Sans Mono'",
            "\"DejaVu Sans Mono\"",
            "monospace",
        ];
        opts.font_family
            .split(',')
            .map(|s| s.trim())
            .filter(|&s| !SYSTEM_FONTS.iter().any(|&sys| s.eq_ignore_ascii_case(sys)))
            .collect::<Vec<_>>()
            .join(", ")
    } else {
        opts.font_family.clone()
    };

    if let Some(ref path) = opts.font_path
        && let Ok(loaded) = load_font_family(Some(path))
    {
        let primary = &loaded.font_set.fonts[loaded.font_set.regular[0]];
        let primary_quoted = format!("'{}'", primary.family_name);
        let already_first = font_family
            .split(',')
            .next()
            .is_some_and(|first| first.trim().eq_ignore_ascii_case(&primary_quoted));
        if !already_first {
            font_family = format!("{}, {}", primary_quoted, font_family);
        }
    }

    let cell_w = cfg.cell_width_px.max(1);
    let cell_h = cfg.cell_height_px.max(1);

    assert!(
        cfg.char_height_px > 0 && cfg.font_size_px > 0.0,
        "font metrics are always required"
    );
    let scale = opts.font_size / cfg.font_size_px;
    let letter_spacing_svg = cfg.letter_spacing * scale;
    let offset_x_svg = (letter_spacing_svg / 2.0).floor();

    let baseline = {
        let char_h_svg = cfg.char_height_px as f32 * scale;
        let ascent_svg = cfg.ascent_px as f32 * scale;
        let extra = (cell_h as f32 - char_h_svg).max(0.0);
        (ascent_svg + extra / 2.0).round() as u32
    };

    // Construct SVG Doc structures
    let mut bg_rects = Vec::new();
    for span in &cell_spans {
        if span.start_ms == span.end_ms {
            continue;
        }
        if span.visual.bg == span.default_bg {
            continue;
        }
        let x = cfg.content_x + span.col as u32 * cell_w;
        let y = cfg.content_y + span.row as u32 * cell_h;
        bg_rects.push(BgRect {
            x,
            y,
            w: cell_w,
            h: cell_h,
            fill: span.visual.bg,
            start_ms: span.start_ms,
            end_ms: span.end_ms,
            clip_path: if cfg.frame_style.border_radius_px > 0 {
                Some("frame-clip".to_string())
            } else {
                None
            },
            y_animation: None,
        });
    }

    let mut text_elements = Vec::new();
    for span in &cell_spans {
        if span.start_ms == span.end_ms {
            continue;
        }
        if span.visual.text.is_empty() {
            continue;
        }
        let x = cfg.content_x + span.col as u32 * cell_w;
        let y = cfg.content_y + span.row as u32 * cell_h + baseline;

        let is_box = span
            .visual
            .text
            .chars()
            .any(|c| is_box_drawing(c) || is_braille(c));
        let mut scale_y = 1.0;
        let mut cell_center_y_offset = 0.0;
        let mut char_center_y_offset = 0.0;

        if is_box {
            let scale_font = opts.font_size / cfg.font_size_px;
            let char_h_svg = cfg.char_height_px as f32 * scale_font;
            let ascent_svg = cfg.ascent_px as f32 * scale_font;
            scale_y = (cell_h as f32 / char_h_svg).max(1.0);

            cell_center_y_offset = -(baseline as f32) + (cell_h as f32 / 2.0);
            char_center_y_offset = -ascent_svg + (char_h_svg / 2.0);
        }

        let draw_x = if is_box {
            x as f32
        } else {
            x as f32 + offset_x_svg
        };

        let char_count = span.visual.text.chars().count();
        let mut x_coords = Vec::with_capacity(char_count);
        x_coords.push(draw_x);
        for i in 1..char_count {
            x_coords.push(draw_x + (i as f32 * cell_w as f32 / char_count as f32));
        }

        let tspan = TSpan {
            x_coords,
            text: span.visual.text.clone(),
            fg: span.visual.fg,
            bold: span.visual.flags & style_flags::BOLD != 0,
            italic: span.visual.flags & style_flags::ITALIC != 0,
            underline: span.visual.flags & style_flags::UNDERLINE != 0,
            strikethrough: span.visual.flags & style_flags::STRIKETHROUGH != 0,
            is_box,
            scale_y,
            cell_center_y_offset,
            char_center_y_offset,
            cell_w,
            cell_h,
            baseline,
            letter_spacing: if is_box { 0.0 } else { letter_spacing_svg },
            start_ms: span.start_ms,
            end_ms: span.end_ms,
            style_animations: Vec::new(),
            style_history: Vec::new(),
        };

        text_elements.push(TextElement {
            y,
            y_animation: None,
            start_ms: span.start_ms,
            end_ms: span.end_ms,
            tspans: vec![tspan],
        });
    }

    let mut cursor_rects = Vec::new();
    for span in &cursor_spans {
        if span.start_ms == span.end_ms {
            continue;
        }
        let x = cfg.content_x + span.col as u32 * cell_w;
        let y = cfg.content_y + span.row as u32 * cell_h;
        cursor_rects.push(CursorRect {
            x,
            y,
            w: cell_w,
            h: cell_h,
            fill: span.color,
            start_ms: span.start_ms,
            end_ms: span.end_ms,
        });
    }

    group_text_elements_by_row_and_time(&mut text_elements);
    optimize_tspans(&mut text_elements);
    optimize_bg_rects(&mut bg_rects);
    optimize_bg_rect_scroll(&mut bg_rects);
    optimize_rows(&mut text_elements);
    group_text_elements_final(&mut text_elements);
    optimize_tspans(&mut text_elements);

    // Append newline characters at the end of the final tspan block for each row/interval.
    append_newlines_to_final_tspans(&mut text_elements);

    // Clean up redundant y_animations that don't change y coordinate
    for te in &mut text_elements {
        if let Some(ref anim) = te.y_animation {
            let first_y = anim.segments[0].0;
            if anim.segments.iter().all(|(y, _)| *y == first_y) {
                te.y_animation = None;
            }
        }
    }
    for rect in &mut bg_rects {
        if let Some(ref anim) = rect.y_animation {
            let first_y = anim.segments[0].0;
            if anim.segments.iter().all(|(y, _)| *y == first_y) {
                rect.y_animation = None;
            }
        }
    }

    let mut window_bar_circles = Vec::new();
    if cfg.frame_style.window_bar.enabled() {
        let style = cfg.frame_style.window_bar;
        let (radius, gap) = window_bar_dot_metrics(cfg.bar_h);
        let inset = window_bar_dot_inset(cfg.bar_h, radius, cfg.frame_style.border_radius_px);
        let dots_w = radius * 2 * 3 + gap * 2;
        let start_x = if style.align_right() {
            cfg.frame_x + cfg.frame_w.saturating_sub(dots_w + inset)
        } else {
            cfg.frame_x + inset
        };
        let is_rings = matches!(
            style,
            crate::style::WindowBarStyle::Rings | crate::style::WindowBarStyle::RingsRight
        );
        let cy = cfg.frame_y + cfg.bar_h / 2;
        for (idx, color) in WINDOW_BAR_COLORS.iter().enumerate() {
            let cx = start_x + idx as u32 * (radius * 2 + gap) + radius;
            window_bar_circles.push(WindowBarCircle {
                cx,
                cy,
                r: radius,
                fill: if is_rings { None } else { Some(*color) },
                stroke: if is_rings { Some(*color) } else { None },
            });
        }
    }

    let mut title_segments = Vec::new();
    let total_ms = (total_s * 1000.0).round() as u32;
    if let Some(ref custom_title) = opts.window_bar_title {
        title_segments.push(TitleSegment {
            title: custom_title.clone(),
            start_ms: 0,
            end_ms: total_ms,
        });
    } else if !unique_frames.is_empty() {
        let mut current_title = unique_frames[0].title.as_deref().map(|s| s.to_string());
        let mut start_ms = 0u32;
        for &frame in unique_frames.iter().skip(1) {
            let frame_title = frame.title.as_deref().map(|s| s.to_string());
            if frame_title != current_title {
                let end_ms = frame.t_ms;
                if let Some(ref title) = current_title
                    && !title.is_empty()
                {
                    title_segments.push(TitleSegment {
                        title: title.clone(),
                        start_ms,
                        end_ms,
                    });
                }
                current_title = frame_title;
                start_ms = end_ms;
            }
        }
        let end_ms = total_ms;
        if let Some(ref title) = current_title
            && !title.is_empty()
        {
            title_segments.push(TitleSegment {
                title: title.clone(),
                start_ms,
                end_ms,
            });
        }
    }

    type ImageDefKey = (u64, u32, u32, u32, u32, u32, u32);
    let mut image_defs: Vec<SvgImageDef> = Vec::new();
    let mut image_def_map: HashMap<ImageDefKey, String> = HashMap::new();
    let mut image_spans: Vec<SvgImageSpan> = Vec::new();

    // Active Kitty placements tracked by `(def_id, layer, z, abs_x, abs_y)` -> `start_ms`
    // so persistent images coalesce into a single timed `<use>` span across frames.
    type ActiveImgKey = (String, crate::recording::ImageLayer, i32, i32, i32);
    let mut active_images: HashMap<ActiveImgKey, u32> = HashMap::new();

    for (frame_idx, &frame) in unique_frames.iter().enumerate() {
        let frame_t = frame.t_ms;
        let mut next_keys: HashSet<ActiveImgKey> =
            HashSet::with_capacity(frame.image_placements.len());

        for pl in &frame.image_placements {
            let def_key = (
                pl.image_key,
                pl.src_x,
                pl.src_y,
                pl.src_w,
                pl.src_h,
                pl.width_px,
                pl.height_px,
            );
            let def_id = if let Some(existing) = image_def_map.get(&def_key) {
                existing.clone()
            } else {
                let Some(img) = frame.images.get(&pl.image_key) else {
                    continue;
                };
                let png_base64 = crate::kitty::encode_rgba_crop_to_png_base64(
                    img, pl.src_x, pl.src_y, pl.src_w, pl.src_h,
                )?;
                let id = format!("ki-{}", image_defs.len());
                image_defs.push(SvgImageDef {
                    id: id.clone(),
                    width_px: pl.width_px,
                    height_px: pl.height_px,
                    png_base64,
                });
                image_def_map.insert(def_key, id.clone());
                id
            };

            let abs_x = cfg.content_x as i32 + pl.x_px;
            let abs_y = cfg.content_y as i32 + pl.y_px;
            let active_key = (def_id, pl.layer, pl.z, abs_x, abs_y);
            active_images.entry(active_key.clone()).or_insert(frame_t);
            next_keys.insert(active_key);
        }

        // Flush any placement that disappeared or moved before this frame.
        active_images.retain(|key, start_ms| {
            if next_keys.contains(key) {
                true
            } else {
                if *start_ms < frame_t {
                    image_spans.push(SvgImageSpan {
                        def_id: key.0.clone(),
                        layer: key.1,
                        z: key.2,
                        x: key.3,
                        y: key.4,
                        start_ms: *start_ms,
                        end_ms: frame_t,
                    });
                }
                false
            }
        });

        // On the final frame, flush all remaining active placements through `total_ms`.
        if frame_idx + 1 == unique_frames.len() {
            for (key, start_ms) in active_images.drain() {
                image_spans.push(SvgImageSpan {
                    def_id: key.0,
                    layer: key.1,
                    z: key.2,
                    x: key.3,
                    y: key.4,
                    start_ms,
                    end_ms: total_ms,
                });
            }
        }
    }
    image_spans.sort_by(|a, b| {
        (a.layer, a.z, a.start_ms, &a.def_id, a.x, a.y)
            .cmp(&(b.layer, b.z, b.start_ms, &b.def_id, b.x, b.y))
    });

    let doc = SvgDoc {
        canvas_w,
        canvas_h,
        font_family,
        font_size: opts.font_size,
        letter_spacing: letter_spacing_svg,
        style_block: generate_style_block(&unique_frames, opts)?,
        canvas_bg: cfg.frame_style.margin_fill,
        frame_bg_x: cfg.frame_x,
        frame_bg_y: cfg.frame_y,
        frame_bg_w: cfg.frame_w,
        frame_bg_h: cfg.frame_h,
        frame_bg_fill: unique_frames[0].default_bg,
        frame_clip_path: if cfg.frame_style.border_radius_px > 0 {
            Some((
                cfg.frame_x,
                cfg.frame_y,
                cfg.frame_w,
                cfg.frame_h,
                cfg.frame_style
                    .border_radius_px
                    .min(cfg.frame_w / 2)
                    .min(cfg.frame_h / 2),
            ))
        } else {
            None
        },
        viewport_rect: (
            cfg.content_x,
            cfg.content_y,
            cols as u32 * cell_w,
            rows as u32 * cell_h,
        ),
        window_shadow: cfg.frame_style.window_shadow,
        window_bar_circles,
        master_timer_dur: total_s,
        cols: cols as u32,
        rows: rows as u32,
        framerate: cfg.framerate,
        total_frames: reported_total_frames,
        render_time_ms: start_time.elapsed().as_millis(),
        bg_rects,
        text_elements,
        cursor_rects,
        mouse_spans,
        image_defs,
        image_spans,
        is_static: opts.is_screenshot,
        bar_h: cfg.bar_h,
        title_segments,
        window_bar_font_family: opts.window_bar_font_family.clone(),
        window_bar_font_size: opts.window_bar_font_size,
    };

    Ok(doc.to_svg())
}

fn run_svg_stream_worker(
    rx: Receiver<RawFrame>,
    cfg: ViewportConfig,
    opts: SvgOptions,
    out: PathBuf,
) -> Result<()> {
    let start_time = std::time::Instant::now();
    let mut frames: Vec<RawFrame> = Vec::new();
    let mut total_received = 0usize;
    let mut last_t_ms = 0u32;
    while let Ok(frame) = rx.recv() {
        total_received += 1;
        last_t_ms = frame.t_ms;
        if let Some(prev) = frames.last()
            && frame.is_visually_identical(prev)
        {
            continue;
        }
        frames.push(frame);
    }

    let s = render_from_frames_with_meta(
        &frames,
        total_received,
        (total_received > 0).then_some(last_t_ms),
        cfg,
        &opts,
        start_time,
    )?;

    let is_svgz = out
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("svgz"));

    if let Some(parent) = out.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating parent directory for {}", out.display()))?;
    }
    let mut file = File::create(&out).with_context(|| format!("create {}", out.display()))?;
    if is_svgz {
        let mut encoder = GzEncoder::new(file, Compression::default());
        encoder
            .write_all(s.as_bytes())
            .with_context(|| format!("writing gzipped {}", out.display()))?;
        encoder.finish().context("finalising gzip compression")?;
    } else {
        file.write_all(s.as_bytes())
            .with_context(|| format!("writing {}", out.display()))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn effective_colors(cell: &crate::recording::CellSnap) -> ([u8; 3], [u8; 3]) {
    let (mut fg, bg) = if cell.flags & style_flags::INVERSE != 0 {
        (cell.bg, cell.fg)
    } else {
        (cell.fg, cell.bg)
    };
    // SGR 2 dim: blend fg 50% toward bg (equivalent to opacity 0.5).
    if cell.flags & style_flags::DIM != 0 {
        fg = dim_color(fg, bg);
    }
    (fg, bg)
}

/// SGR 2 dim: blend foreground 50% toward background (opacity 0.5 equivalent).
fn dim_color(fg: [u8; 3], bg: [u8; 3]) -> [u8; 3] {
    [
        ((fg[0] as u16 + bg[0] as u16) / 2) as u8,
        ((fg[1] as u16 + bg[1] as u16) / 2) as u8,
        ((fg[2] as u16 + bg[2] as u16) / 2) as u8,
    ]
}
