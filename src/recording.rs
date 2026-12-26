//! Recording artifact: a sequence of terminal frames captured at a fixed
//! framerate.
//!
//! The runner produces dense [`RawFrame`]s at the target framerate. Consumers
//! that need the intermediate format fold those raw frames into a [`Recording`]
//! which keeps the first frame in full and subsequent frames as **cell diffs**
//! against the prior one. This dramatically shrinks JSON serialisation while
//! still being a lossless representation of the captured terminal state.

use serde::{Deserialize, Serialize};

use crate::{
    FrameStyle, Theme,
    render_common::{RenderOptions, ViewportConfig},
};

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
    last_dense: Option<RawFrame>,
    frames_since_key: u32,
}

impl RecordingBuilder {
    pub fn new(cfg: RecordingConfig) -> Self {
        Self {
            cfg,
            frames: Vec::new(),
            last_dense: None,
            frames_since_key: 0,
        }
    }

    pub fn push_raw(&mut self, frame: RawFrame) {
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
                cursor: frame.cursor,
                default_fg: frame.default_fg,
                default_bg: frame.default_bg,
                cursor_color: frame.cursor_color,
                cursor_accent: frame.cursor_accent,
                mouse_cursor: frame.mouse_cursor,
                title: frame.title.clone(),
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
        let total = (self.cols as usize) * (self.rows as usize);
        // Find most recent keyframe.
        let mut keyframe_idx = None;
        for i in (0..=index).rev() {
            if matches!(self.frames.get(i)?, Frame::Key { .. }) {
                keyframe_idx = Some(i);
                break;
            }
        }
        let key_i = keyframe_idx?;
        let mut cells: Vec<CellSnap>;
        let mut t_ms;
        let mut cursor;
        let mut default_fg;
        let mut default_bg;
        let mut cursor_color;
        let mut cursor_accent;
        let mut mouse_cursor;
        let mut title;
        match &self.frames[key_i] {
            Frame::Key {
                t_ms: t,
                cursor: c,
                default_fg: dfg,
                default_bg: dbg,
                cursor_color: cc,
                cursor_accent: ca,
                mouse_cursor: mc,
                title: ttl,
                cells: cs,
            } => {
                cells = cs.clone();
                t_ms = *t;
                cursor = *c;
                default_fg = *dfg;
                default_bg = *dbg;
                cursor_color = *cc;
                cursor_accent = *ca;
                mouse_cursor = *mc;
                title = ttl.clone();
            }
            Frame::Diff { .. } => unreachable!(),
        }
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
                    for ch in changes {
                        if let Some(slot) = cells.get_mut(ch.idx as usize) {
                            *slot = ch.cell.clone();
                        }
                    }
                }
                Frame::Key { .. } => unreachable!(),
            }
        }
        Some(RawFrame {
            t_ms,
            cols: self.cols,
            rows: self.rows,
            cells,
            cursor,
            default_fg,
            default_bg,
            cursor_color,
            cursor_accent,
            mouse_cursor,
            title,
        })
    }

    /// Incrementally reconstruct every frame in `0..self.frames.len()` in O(N) time
    /// instead of replaying diffs from the previous keyframe on every index.
    pub fn reconstruct_iter(&self) -> ReconstructIter<'_> {
        ReconstructIter {
            rec: self,
            idx: 0,
            total: (self.cols as usize) * (self.rows as usize),
            state: None,
        }
    }
}

/// Incremental O(N) frame iterator returned by [`Recording::reconstruct_iter`].
pub struct ReconstructIter<'a> {
    rec: &'a Recording,
    idx: usize,
    total: usize,
    state: Option<RawFrame>,
}

impl Iterator for ReconstructIter<'_> {
    type Item = Option<RawFrame>;

    fn next(&mut self) -> Option<Self::Item> {
        let frame = self.rec.frames.get(self.idx)?;
        self.idx += 1;

        match frame {
            Frame::Key {
                t_ms,
                cursor,
                default_fg,
                default_bg,
                cursor_color,
                cursor_accent,
                mouse_cursor,
                title,
                cells,
            } => {
                if cells.len() != self.total {
                    self.state = None;
                    return Some(None);
                }
                let raw = RawFrame {
                    t_ms: *t_ms,
                    cols: self.rec.cols,
                    rows: self.rec.rows,
                    cells: cells.clone(),
                    cursor: *cursor,
                    default_fg: *default_fg,
                    default_bg: *default_bg,
                    cursor_color: *cursor_color,
                    cursor_accent: *cursor_accent,
                    mouse_cursor: *mouse_cursor,
                    title: title.clone(),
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
                changes,
            } => {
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
