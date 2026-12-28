//! Recording artifact: a sequence of terminal frames captured at a fixed
//! framerate.
//!
//! The runner produces dense [`RawFrame`]s at the target framerate. Consumers
//! that need the intermediate format fold those raw frames into a [`Recording`]
//! which keeps the first frame in full and subsequent frames as **cell diffs**
//! against the prior one. This dramatically shrinks JSON serialisation while
//! still being a lossless representation of the captured terminal state.

use std::{collections::HashMap, sync::Arc};

use serde::{Deserialize, Serialize};

use crate::{
    FrameStyle, Theme,
    kitty::{decode_png_base64_to_rgba, encode_rgba_crop_to_png_base64},
    pty::ChildExitStatus,
    render_common::{RenderOptions, ViewportConfig},
};

fn is_zero_u64(v: &u64) -> bool {
    *v == 0
}

/// A single colored cell.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CellSnap {
    /// UTF‑8 grapheme cluster sitting in this cell. Empty string means the
    /// cell was either blank or is a continuation of a wide character to
    /// its left (a wide char occupies two cells; the second is empty here).
    pub text: String,
    /// Foreground RGB.
    pub fg: [u8; 3],
    /// Background RGB.
    pub bg: [u8; 3],
    /// Packed style flags – see [`StyleFlags`].
    pub flags: u8,
}

/// Bit positions for [`CellSnap::flags`].
pub mod style_flags {
    pub const BOLD: u8 = 1 << 0;
    pub const ITALIC: u8 = 1 << 1;
    pub const UNDERLINE: u8 = 1 << 2;
    pub const INVERSE: u8 = 1 << 3;
    pub const STRIKETHROUGH: u8 = 1 << 4;
    /// SGR 2 – faint/dim: foreground blended 50% toward the background.
    pub const DIM: u8 = 1 << 5;
}

impl CellSnap {
    pub fn blank(default_fg: [u8; 3], default_bg: [u8; 3]) -> Self {
        Self {
            text: String::new(),
            fg: default_fg,
            bg: default_bg,
            flags: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum MouseState {
    Moving,
    Clicking,
    Dragging,
}

/// Stacking layer for a terminal graphics placement (Kitty graphics protocol).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageLayer {
    /// Drawn beneath cell backgrounds (`z < i32::MIN / 2`).
    BelowBackground,
    /// Drawn above cell backgrounds and below text (`i32::MIN / 2 <= z < 0`).
    BelowText,
    /// Drawn above text (`z >= 0`).
    AboveText,
}

/// Decoded packed 8-bit RGBA image buffer shared across frames via [`Arc`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageData {
    pub width: u32,
    pub height: u32,
    /// Row-major 8-bit RGBA pixels (`width * height * 4` bytes).
    pub rgba: Vec<u8>,
}

/// One visible terminal graphics placement on a frame, positioned in pixels
/// relative to the viewport content origin (`content_x`, `content_y`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImagePlacement {
    /// Stable cache key referencing an entry in [`RawFrame::images`] / [`Recording::images`].
    pub image_key: u64,
    pub layer: ImageLayer,
    pub z: i32,
    /// Destination top-left X in pixels relative to `content_x` (may be negative).
    pub x_px: i32,
    /// Destination top-left Y in pixels relative to `content_y` (may be negative).
    pub y_px: i32,
    /// Destination width in pixels.
    pub width_px: u32,
    /// Destination height in pixels.
    pub height_px: u32,
    /// Source crop X in image pixels.
    pub src_x: u32,
    /// Source crop Y in image pixels.
    pub src_y: u32,
    /// Source crop width in image pixels.
    pub src_w: u32,
    /// Source crop height in image pixels.
    pub src_h: u32,
}

/// Deduplicated PNG-encoded image stored in a serialisable [`Recording`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedImage {
    pub key: u64,
    pub width: u32,
    pub height: u32,
    pub png_base64: String,
}

/// A complete terminal grid plus cursor state, captured at a single point
/// in time. Produced by the runner thread and optionally shipped over channels
/// to raw-frame consumers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RawFrame {
    /// Time relative to recording start, in milliseconds.
    pub t_ms: u32,
    pub cols: u16,
    pub rows: u16,
    /// `cols * rows` cells in row-major order.
    pub cells: Vec<CellSnap>,
    /// Cursor (col, row) in viewport coordinates. `None` when hidden.
    pub cursor: Option<(u16, u16)>,
    /// Terminal default colors (fg, bg) at this point in time.
    pub default_fg: [u8; 3],
    pub default_bg: [u8; 3],
    #[serde(default)]
    pub cursor_color: Option<[u8; 3]>,
    #[serde(default)]
    pub cursor_accent: Option<[u8; 3]>,
    #[serde(default)]
    pub mouse_cursor: Option<(f32, f32, MouseState)>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub title: Option<String>,
    /// Active terminal graphics placements sorted in draw order (`layer`, `z`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub image_placements: Vec<ImagePlacement>,
    /// Decoded RGBA image textures referenced by `image_placements`, shared
    /// via [`Arc`] so cloning frames across renderers copies zero pixel bytes.
    #[serde(skip)]
    pub images: HashMap<u64, Arc<ImageData>>,
}

impl RawFrame {
    pub fn is_visually_identical(&self, other: &RawFrame) -> bool {
        self.cols == other.cols
            && self.rows == other.rows
            && self.cursor == other.cursor
            && self.default_fg == other.default_fg
            && self.default_bg == other.default_bg
            && self.cursor_color == other.cursor_color
            && self.cursor_accent == other.cursor_accent
            && self.title == other.title
            && self.mouse_cursor == other.mouse_cursor
            && self.image_placements == other.image_placements
            && self.cells == other.cells
    }
}

/// A single cell diff entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CellChange {
    /// Linear cell index `row * cols + col`.
    pub idx: u32,
    pub cell: CellSnap,
}

/// A frame in a [`Recording`]. Either a full keyframe or a list of changed
/// cells against the previous frame.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Frame {
    Key {
        t_ms: u32,
        /// Optional grid dimensions for this keyframe when different from
        /// [`Recording::cols`] / [`Recording::rows`] (e.g. after `Resize`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cols: Option<u16>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        rows: Option<u16>,
        cursor: Option<(u16, u16)>,
        default_fg: [u8; 3],
        default_bg: [u8; 3],
        #[serde(skip_serializing_if = "Option::is_none", default)]
        cursor_color: Option<[u8; 3]>,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        cursor_accent: Option<[u8; 3]>,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        mouse_cursor: Option<(f32, f32, MouseState)>,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        image_placements: Vec<ImagePlacement>,
        cells: Vec<CellSnap>,
    },
    Diff {
        t_ms: u32,
        cursor: Option<(u16, u16)>,
        default_fg: [u8; 3],
        default_bg: [u8; 3],
        #[serde(skip_serializing_if = "Option::is_none", default)]
        cursor_color: Option<[u8; 3]>,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        cursor_accent: Option<[u8; 3]>,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        mouse_cursor: Option<(f32, f32, MouseState)>,
        #[serde(skip_serializing_if = "Option::is_none", default)]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        image_placements: Vec<ImagePlacement>,
        changes: Vec<CellChange>,
    },
}

impl Frame {
    pub fn title(&self) -> Option<&str> {
        match self {
            Frame::Key { title, .. } | Frame::Diff { title, .. } => title.as_deref(),
        }
    }

    pub fn t_ms(&self) -> u32 {
        match self {
            Frame::Key { t_ms, .. } | Frame::Diff { t_ms, .. } => *t_ms,
        }
    }

    /// Cursor position recorded with this frame, if visible.
    pub fn cursor(&self) -> Option<(u16, u16)> {
        match self {
            Frame::Key { cursor, .. } | Frame::Diff { cursor, .. } => *cursor,
        }
    }

    pub fn cursor_color(&self) -> Option<[u8; 3]> {
        match self {
            Frame::Key { cursor_color, .. } | Frame::Diff { cursor_color, .. } => *cursor_color,
        }
    }

    pub fn cursor_accent(&self) -> Option<[u8; 3]> {
        match self {
            Frame::Key { cursor_accent, .. } | Frame::Diff { cursor_accent, .. } => *cursor_accent,
        }
    }

    pub fn mouse_cursor(&self) -> Option<(f32, f32, MouseState)> {
        match self {
            Frame::Key { mouse_cursor, .. } | Frame::Diff { mouse_cursor, .. } => *mouse_cursor,
        }
    }
}

/// Optional render-time presentation settings saved alongside a [`Recording`]
/// so re-rendering a `.json` artifact reproduces the original `.tape` visuals
/// (theme, font family, line height, and window bar styling) while remaining
/// backwards-compatible with older `.json` recordings that omit this block.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RecordingRenderSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub theme: Option<Theme>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font_family: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line_height: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_bar_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_bar_font_family: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_bar_font_size: Option<f32>,
}

impl RecordingRenderSettings {
    pub fn from_render_options(opts: &RenderOptions) -> Self {
        Self {
            theme: Some(opts.theme.clone()),
            font_family: opts.font_path.clone(),
            line_height: Some(opts.line_height),
            window_bar_title: opts.window_bar_title.clone(),
            window_bar_font_family: opts.window_bar_font_family.clone(),
            window_bar_font_size: opts.window_bar_font_size,
        }
    }

    pub fn from_settings(settings: &crate::script::Settings) -> Self {
        Self {
            theme: Some(settings.theme.clone()),
            font_family: settings.font_family.clone(),
            line_height: Some(settings.line_height),
            window_bar_title: settings.window_bar_title.clone(),
            window_bar_font_family: settings.window_bar_font_family.clone(),
            window_bar_font_size: settings.window_bar_font_size,
        }
    }
}

/// The full recording artifact (de)serialisable to JSON.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Recording {
    pub cols: u16,
    pub rows: u16,
    pub framerate: u32,
    pub cell_width_px: u32,
    pub cell_height_px: u32,
    /// CSS em-square size used when the GIF renderer measured font metrics.
    /// Zero for recordings produced before this field was introduced.
    #[serde(default)]
    pub font_size_px: f32,
    /// Raw font bbox height (ascent − descent) at `font_size_px`, without the
    /// `line_height` multiplier.  Zero when unavailable.
    #[serde(default)]
    pub char_height_px: u32,
    /// Raw scaled font ascent at `font_size_px` (before centering).
    /// Zero when unavailable.
    #[serde(default)]
    pub ascent_px: u32,
    /// Additive pixels added to each cell's width.
    #[serde(default)]
    pub letter_spacing: f32,
    pub frame_style: FrameStyle,
    /// Optional render-time presentation metadata for lossless `.json` re-rendering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub render_settings: Option<RecordingRenderSettings>,
    /// Deduplicated terminal graphics images referenced by frame `image_placements`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<RecordedImage>,
    /// Termination status of the spawned PTY child shell (if known).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub child_exit_status: Option<ChildExitStatus>,
    /// Number of `Wait` directives that timed out during the run.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub wait_timeouts: u64,
    pub frames: Vec<Frame>,
}

/// Configuration constants used while folding dense [`RawFrame`]s into a
/// diff-compressed [`Recording`].
#[derive(Debug, Clone)]
pub struct RecordingConfig {
    pub viewport: ViewportConfig,
    pub keyframe_interval: u32,
    pub render_settings: Option<RecordingRenderSettings>,
}

/// Incrementally folds dense [`RawFrame`]s into a diff-compressed
/// [`Recording`].
pub struct RecordingBuilder {
    cfg: RecordingConfig,
    frames: Vec<Frame>,
    images: Vec<RecordedImage>,
    seen_image_keys: std::collections::HashSet<u64>,
    last_dense: Option<RawFrame>,
    frames_since_key: u32,
}

impl RecordingBuilder {
    pub fn new(cfg: RecordingConfig) -> Self {
        Self {
            cfg,
            frames: Vec::new(),
            images: Vec::new(),
            seen_image_keys: std::collections::HashSet::new(),
            last_dense: None,
            frames_since_key: 0,
        }
    }

    pub fn push_raw(&mut self, frame: RawFrame) {
        for placement in &frame.image_placements {
            if self.seen_image_keys.insert(placement.image_key)
                && let Some(img) = frame.images.get(&placement.image_key)
                && let Ok(png_base64) =
                    encode_rgba_crop_to_png_base64(img, 0, 0, img.width, img.height)
            {
                self.images.push(RecordedImage {
                    key: placement.image_key,
                    width: img.width,
                    height: img.height,
                    png_base64,
                });
            }
        }

        let is_key = match &self.last_dense {
            None => true,
            Some(prev) => {
                prev.cols != frame.cols
                    || prev.rows != frame.rows
                    || self.frames_since_key >= self.cfg.keyframe_interval
            }
        };

        if is_key {
            self.frames.push(Frame::Key {
                t_ms: frame.t_ms,
                cols: (frame.cols != self.cfg.viewport.cols).then_some(frame.cols),
                rows: (frame.rows != self.cfg.viewport.rows).then_some(frame.rows),
                cursor: frame.cursor,
                default_fg: frame.default_fg,
                default_bg: frame.default_bg,
                cursor_color: frame.cursor_color,
                cursor_accent: frame.cursor_accent,
                mouse_cursor: frame.mouse_cursor,
                title: frame.title.clone(),
                image_placements: frame.image_placements.clone(),
                cells: frame.cells.clone(),
            });
            self.frames_since_key = 0;
        } else {
            let prev = self.last_dense.as_ref().unwrap();
            let mut changes: Vec<CellChange> = Vec::new();
            for (idx, (a, b)) in prev.cells.iter().zip(frame.cells.iter()).enumerate() {
                if a != b {
                    changes.push(CellChange {
                        idx: idx as u32,
                        cell: b.clone(),
                    });
                }
            }
            self.frames.push(Frame::Diff {
                t_ms: frame.t_ms,
                cursor: frame.cursor,
                default_fg: frame.default_fg,
                default_bg: frame.default_bg,
                cursor_color: frame.cursor_color,
                cursor_accent: frame.cursor_accent,
                mouse_cursor: frame.mouse_cursor,
                title: frame.title.clone(),
                image_placements: frame.image_placements.clone(),
                changes,
            });
            self.frames_since_key += 1;
        }

        self.last_dense = Some(frame);
    }

    pub fn finish(self) -> Recording {
        Recording {
            cols: self.cfg.viewport.cols,
            rows: self.cfg.viewport.rows,
            framerate: self.cfg.viewport.framerate,
            cell_width_px: self.cfg.viewport.cell_width_px,
            cell_height_px: self.cfg.viewport.cell_height_px,
            font_size_px: self.cfg.viewport.font_size_px,
            char_height_px: self.cfg.viewport.char_height_px,
            ascent_px: self.cfg.viewport.ascent_px,
            letter_spacing: self.cfg.viewport.letter_spacing,
            frame_style: self.cfg.viewport.frame_style,
            render_settings: self.cfg.render_settings,
            images: self.images,
            child_exit_status: None,
            wait_timeouts: 0,
            frames: self.frames,
        }
    }
}

impl Recording {
    /// Hydrate [`RenderOptions`] from this recording's persisted geometry and
    /// optional [`RecordingRenderSettings`], falling back cleanly to VHS
    /// defaults for older `.json` files that predate `render_settings`.
    pub fn to_render_options(&self, no_system_fonts: bool) -> RenderOptions {
        let font_size = if self.font_size_px > 0.0 {
            self.font_size_px
        } else {
            16.0
        };
        let rs = self.render_settings.as_ref();
        RenderOptions {
            font_path: rs.and_then(|s| s.font_family.clone()),
            font_size,
            line_height: rs.and_then(|s| s.line_height).unwrap_or(1.0),
            letter_spacing: self.letter_spacing,
            frame_style: self.frame_style,
            no_system_fonts,
            theme: rs
                .and_then(|s| s.theme.clone())
                .unwrap_or_else(Theme::vhs_default),
            window_bar_title: rs.and_then(|s| s.window_bar_title.clone()),
            window_bar_font_family: rs.and_then(|s| s.window_bar_font_family.clone()),
            window_bar_font_size: rs.and_then(|s| s.window_bar_font_size),
        }
    }
    /// Reconstruct a dense [`RawFrame`] for `index` by replaying diffs from
    /// the most recent keyframe at or before it. Used by the renderer.
    pub fn reconstruct(&self, index: usize) -> Option<RawFrame> {
        // Find most recent keyframe.
        let mut keyframe_idx = None;
        for i in (0..=index).rev() {
            if matches!(self.frames.get(i)?, Frame::Key { .. }) {
                keyframe_idx = Some(i);
                break;
            }
        }
        let key_i = keyframe_idx?;
        let key_cols;
        let key_rows;
        let mut cells: Vec<CellSnap>;
        let mut t_ms;
        let mut cursor;
        let mut default_fg;
        let mut default_bg;
        let mut cursor_color;
        let mut cursor_accent;
        let mut mouse_cursor;
        let mut title;
        let mut image_placements;
        match &self.frames[key_i] {
            Frame::Key {
                t_ms: t,
                cols: c_opt,
                rows: r_opt,
                cursor: c,
                default_fg: dfg,
                default_bg: dbg,
                cursor_color: cc,
                cursor_accent: ca,
                mouse_cursor: mc,
                title: ttl,
                image_placements: imgs,
                cells: cs,
            } => {
                key_cols = c_opt.unwrap_or(self.cols);
                key_rows = r_opt.unwrap_or(self.rows);
                cells = cs.clone();
                t_ms = *t;
                cursor = *c;
                default_fg = *dfg;
                default_bg = *dbg;
                cursor_color = *cc;
                cursor_accent = *ca;
                mouse_cursor = *mc;
                title = ttl.clone();
                image_placements = imgs.clone();
            }
            Frame::Diff { .. } => unreachable!(),
        }
        let total = (key_cols as usize) * (key_rows as usize);
        if cells.len() != total {
            return None;
        }
        for f in &self.frames[key_i + 1..=index] {
            match f {
                Frame::Diff {
                    t_ms: t,
                    cursor: c,
                    default_fg: dfg,
                    default_bg: dbg,
                    cursor_color: cc,
                    cursor_accent: ca,
                    mouse_cursor: mc,
                    title: ttl,
                    image_placements: imgs,
                    changes,
                } => {
                    t_ms = *t;
                    cursor = *c;
                    default_fg = *dfg;
                    default_bg = *dbg;
                    cursor_color = *cc;
                    cursor_accent = *ca;
                    mouse_cursor = *mc;
                    title = ttl.clone();
                    image_placements = imgs.clone();
                    for ch in changes {
                        if let Some(slot) = cells.get_mut(ch.idx as usize) {
                            *slot = ch.cell.clone();
                        }
                    }
                }
                Frame::Key { .. } => unreachable!(),
            }
        }
        let mut images = HashMap::new();
        if !image_placements.is_empty() && !self.images.is_empty() {
            for pl in &image_placements {
                if !images.contains_key(&pl.image_key)
                    && let Some(rec_img) = self.images.iter().find(|im| im.key == pl.image_key)
                    && let Ok(decoded) = decode_png_base64_to_rgba(&rec_img.png_base64)
                {
                    images.insert(pl.image_key, Arc::new(decoded));
                }
            }
        }
        Some(RawFrame {
            t_ms,
            cols: key_cols,
            rows: key_rows,
            cells,
            cursor,
            default_fg,
            default_bg,
            cursor_color,
            cursor_accent,
            mouse_cursor,
            title,
            image_placements,
            images,
        })
    }

    /// Incrementally reconstruct every frame in `0..self.frames.len()` in O(N) time
    /// instead of replaying diffs from the previous keyframe on every index.
    pub fn reconstruct_iter(&self) -> ReconstructIter<'_> {
        let mut decoded_images = HashMap::new();
        for rec_img in &self.images {
            if let Ok(decoded) = decode_png_base64_to_rgba(&rec_img.png_base64) {
                decoded_images.insert(rec_img.key, Arc::new(decoded));
            }
        }
        ReconstructIter {
            rec: self,
            idx: 0,
            decoded_images,
            state: None,
        }
    }
}

/// Incremental O(N) frame iterator returned by [`Recording::reconstruct_iter`].
pub struct ReconstructIter<'a> {
    rec: &'a Recording,
    idx: usize,
    decoded_images: HashMap<u64, Arc<ImageData>>,
    state: Option<RawFrame>,
}

impl ReconstructIter<'_> {
    fn frame_images_for(&self, placements: &[ImagePlacement]) -> HashMap<u64, Arc<ImageData>> {
        let mut map = HashMap::new();
        for pl in placements {
            if let Some(arc) = self.decoded_images.get(&pl.image_key) {
                map.entry(pl.image_key).or_insert_with(|| Arc::clone(arc));
            }
        }
        map
    }
}

impl Iterator for ReconstructIter<'_> {
    type Item = Option<RawFrame>;

    fn next(&mut self) -> Option<Self::Item> {
        let frame = self.rec.frames.get(self.idx)?;
        self.idx += 1;

        match frame {
            Frame::Key {
                t_ms,
                cols,
                rows,
                cursor,
                default_fg,
                default_bg,
                cursor_color,
                cursor_accent,
                mouse_cursor,
                title,
                image_placements,
                cells,
            } => {
                let key_cols = cols.unwrap_or(self.rec.cols);
                let key_rows = rows.unwrap_or(self.rec.rows);
                let total = (key_cols as usize) * (key_rows as usize);
                if cells.len() != total {
                    self.state = None;
                    return Some(None);
                }
                let images = self.frame_images_for(image_placements);
                let raw = RawFrame {
                    t_ms: *t_ms,
                    cols: key_cols,
                    rows: key_rows,
                    cells: cells.clone(),
                    cursor: *cursor,
                    default_fg: *default_fg,
                    default_bg: *default_bg,
                    cursor_color: *cursor_color,
                    cursor_accent: *cursor_accent,
                    mouse_cursor: *mouse_cursor,
                    title: title.clone(),
                    image_placements: image_placements.clone(),
                    images,
                };
                self.state = Some(raw.clone());
                Some(Some(raw))
            }
            Frame::Diff {
                t_ms,
                cursor,
                default_fg,
                default_bg,
                cursor_color,
                cursor_accent,
                mouse_cursor,
                title,
                image_placements,
                changes,
            } => {
                let images = self.frame_images_for(image_placements);
                let Some(state) = self.state.as_mut() else {
                    return Some(None);
                };
                state.t_ms = *t_ms;
                state.cursor = *cursor;
                state.default_fg = *default_fg;
                state.default_bg = *default_bg;
                state.cursor_color = *cursor_color;
                state.cursor_accent = *cursor_accent;
                state.mouse_cursor = *mouse_cursor;
                state.title = title.clone();
                state.image_placements = image_placements.clone();
                state.images = images;
                for ch in changes {
                    if let Some(slot) = state.cells.get_mut(ch.idx as usize) {
                        *slot = ch.cell.clone();
                    }
                }
                Some(Some(state.clone()))
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let rem = self.rec.frames.len().saturating_sub(self.idx);
        (rem, Some(rem))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_raw(t_ms: u32, cols: u16, rows: u16, label: &str) -> RawFrame {
        let fg = [255, 255, 255];
        let bg = [0, 0, 0];
        let mut cells = vec![CellSnap::blank(fg, bg); cols as usize * rows as usize];
        for (i, ch) in label.chars().enumerate() {
            if i < cells.len() {
                cells[i].text = ch.to_string();
            }
        }
        RawFrame {
            t_ms,
            cols,
            rows,
            cells,
            cursor: Some((0, 0)),
            default_fg: fg,
            default_bg: bg,
            cursor_color: None,
            cursor_accent: None,
            mouse_cursor: None,
            title: None,
            image_placements: Vec::new(),
            images: HashMap::new(),
        }
    }

    #[test]
    fn recording_round_trips_mid_stream_resize_keyframes() {
        let cfg = RecordingConfig {
            viewport: ViewportConfig::new(
                10,
                4,
                30,
                8,
                16,
                FrameStyle::default(),
                16.0,
                16,
                12,
                0.0,
            ),
            keyframe_interval: 100,
            render_settings: None,
        };
        let mut builder = RecordingBuilder::new(cfg);
        builder.push_raw(make_raw(0, 10, 4, "INIT"));
        builder.push_raw(make_raw(33, 10, 4, "INIT2"));
        builder.push_raw(make_raw(66, 6, 3, "SHRINK"));
        builder.push_raw(make_raw(99, 6, 3, "SHRNK2"));
        builder.push_raw(make_raw(132, 14, 6, "GROWN"));

        let mut rec = builder.finish();
        rec.child_exit_status = Some(ChildExitStatus::Exited { code: 0 });
        rec.wait_timeouts = 1;

        let json = serde_json::to_vec(&rec).unwrap();
        let decoded: Recording = serde_json::from_slice(&json).unwrap();
        assert_eq!(
            decoded.child_exit_status,
            Some(ChildExitStatus::Exited { code: 0 })
        );
        assert_eq!(decoded.wait_timeouts, 1);

        let expected_dims = [(10, 4), (10, 4), (6, 3), (6, 3), (14, 6)];
        for (i, (ec, er)) in expected_dims.iter().enumerate() {
            let f = decoded.reconstruct(i).expect("reconstruct frame");
            assert_eq!((f.cols, f.rows), (*ec, *er), "reconstruct({i})");
            assert_eq!(f.cells.len(), (*ec as usize) * (*er as usize));
        }

        let iter_dims: Vec<(u16, u16)> = decoded
            .reconstruct_iter()
            .map(|f| {
                let f = f.expect("reconstruct_iter frame");
                (f.cols, f.rows)
            })
            .collect();
        assert_eq!(iter_dims, expected_dims);
    }
}
