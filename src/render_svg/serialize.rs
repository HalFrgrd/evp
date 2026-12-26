//! SVG intermediate representation and XML/SMIL serialization.

use std::{
    collections::{BTreeMap, HashMap},
    fmt::Write as _,
    hash::{Hash, Hasher},
};

use crate::{font::load_font_family, style::rgb_hex};

use super::box_drawing::{
    BoxIntervalMap, render_box_drawing_shape_group, write_coalesced_box_group,
    write_scrolling_text_element_coalesced,
};

#[derive(Clone)]
pub struct MouseSpan {
    pub cx: f32,
    pub cy: f32,
    pub state: crate::recording::MouseState,
    pub start_ms: u32,
    pub end_ms: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StyleKeyframe {
    pub start_ms: u32,
    pub fg: [u8; 3],
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikethrough: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum AnimatedProperty {
    Fg(Vec<(u32, [u8; 3])>),
    FontWeight(Vec<(u32, bool)>),
    FontStyle(Vec<(u32, bool)>),
    TextDecoration(Vec<(u32, (bool, bool))>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct StyleAnimation {
    pub begin_ms: u32,
    pub dur_ms: u32,
    pub property: AnimatedProperty,
}

impl StyleAnimation {
    fn to_svg_string(&self, color_classes: &HashMap<[u8; 3], String>, is_hidden: bool) -> String {
        let (attr_name, values): (&str, Vec<String>) = match &self.property {
            AnimatedProperty::Fg(keyframes) => {
                let use_class = keyframes
                    .iter()
                    .all(|(_, color)| color_classes.contains_key(color));
                if use_class {
                    let vals = keyframes
                        .iter()
                        .map(|(_, color)| color_classes.get(color).cloned().unwrap_or_default())
                        .collect();
                    ("class", vals)
                } else {
                    let vals = keyframes.iter().map(|(_, color)| rgb_hex(*color)).collect();
                    ("fill", vals)
                }
            }
            AnimatedProperty::FontWeight(keyframes) => {
                let vals = keyframes
                    .iter()
                    .map(|(_, bold)| {
                        if *bold {
                            "bold".to_string()
                        } else {
                            "normal".to_string()
                        }
                    })
                    .collect();
                ("font-weight", vals)
            }
            AnimatedProperty::FontStyle(keyframes) => {
                let vals = keyframes
                    .iter()
                    .map(|(_, italic)| {
                        if *italic {
                            "italic".to_string()
                        } else {
                            "normal".to_string()
                        }
                    })
                    .collect();
                ("font-style", vals)
            }
            AnimatedProperty::TextDecoration(keyframes) => {
                let vals = keyframes
                    .iter()
                    .map(|(_, (u, s))| {
                        if *u && *s {
                            "underline line-through".to_string()
                        } else if *u {
                            "underline".to_string()
                        } else if *s {
                            "line-through".to_string()
                        } else {
                            "none".to_string()
                        }
                    })
                    .collect();
                ("text-decoration", vals)
            }
        };

        let key_times_str = match &self.property {
            AnimatedProperty::Fg(kf) => kf
                .iter()
                .map(|(t, _)| format_key_time((*t - self.begin_ms) as f32 / self.dur_ms as f32))
                .collect::<Vec<_>>()
                .join(";"),
            AnimatedProperty::FontWeight(kf) => kf
                .iter()
                .map(|(t, _)| format_key_time((*t - self.begin_ms) as f32 / self.dur_ms as f32))
                .collect::<Vec<_>>()
                .join(";"),
            AnimatedProperty::FontStyle(kf) => kf
                .iter()
                .map(|(t, _)| format_key_time((*t - self.begin_ms) as f32 / self.dur_ms as f32))
                .collect::<Vec<_>>()
                .join(";"),
            AnimatedProperty::TextDecoration(kf) => kf
                .iter()
                .map(|(t, _)| format_key_time((*t - self.begin_ms) as f32 / self.dur_ms as f32))
                .collect::<Vec<_>>()
                .join(";"),
        };

        let values_str = values.join(";");
        let fill_freeze = if is_hidden { "" } else { r#" fill="freeze""# };

        format!(
            r#"<animate attributeName="{attr}" calcMode="discrete" values="{values}" keyTimes="{key_times}" dur="{dur}" begin="{begin}"{freeze} />"#,
            attr = attr_name,
            values = values_str,
            key_times = key_times_str,
            dur = format_time(self.dur_ms),
            begin = format_begin(self.begin_ms),
            freeze = fill_freeze,
        )
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TSpan {
    pub x_coords: Vec<f32>,
    pub text: String,
    pub fg: [u8; 3],
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikethrough: bool,
    pub is_box: bool,
    pub scale_y: f32,
    pub cell_center_y_offset: f32,
    pub char_center_y_offset: f32,
    pub cell_w: u32,
    pub cell_h: u32,
    pub baseline: u32,
    pub letter_spacing: f32,
    pub start_ms: u32,
    pub end_ms: u32,
    pub style_animations: Vec<StyleAnimation>,
    pub style_history: Vec<StyleKeyframe>,
}

impl TSpan {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn write_svg(
        &self,
        out: &mut String,
        color_classes: &HashMap<[u8; 3], String>,
        parent_start_ms: u32,
        parent_end_ms: u32,
        total_ms: u32,
        default_letter_spacing: f32,
        default_fg: Option<[u8; 3]>,
        make_transparent: bool,
    ) {
        out.push_str(r#"<tspan x=""#);
        for (idx, &x) in self.x_coords.iter().enumerate() {
            if idx > 0 {
                out.push(' ');
            }
            write_trimmed_f32_2(out, x);
        }
        out.push('"');

        let is_tspan_static = is_static(self.start_ms, self.end_ms, total_ms);
        let matches_parent = self.start_ms <= parent_start_ms && self.end_ms >= parent_end_ms;
        let is_hidden = !is_tspan_static && !matches_parent;

        let color_cls = color_classes.get(&self.fg);
        if color_cls.is_none() && Some(self.fg) != default_fg {
            out.push_str(r#" fill=""#);
            write_rgb_hex(out, self.fg);
            out.push('"');
        }

        let has_class = self.bold
            || self.italic
            || self.underline
            || self.strikethrough
            || is_hidden
            || color_cls.is_some();
        if has_class {
            out.push_str(r#" class=""#);
            let mut first = true;
            let mut push_cls = |out: &mut String, cls: &str| {
                if !first {
                    out.push(' ');
                }
                first = false;
                out.push_str(cls);
            };
            if self.bold {
                push_cls(out, "b");
            }
            if self.italic {
                push_cls(out, "i");
            }
            if self.underline && self.strikethrough {
                push_cls(out, "us");
            } else if self.underline {
                push_cls(out, "u");
            } else if self.strikethrough {
                push_cls(out, "s");
            }
            if is_hidden {
                push_cls(out, "h");
            }
            if let Some(cls) = color_cls {
                push_cls(out, cls);
            }
            out.push('"');
        }

        let has_ls = (self.letter_spacing - default_letter_spacing).abs() >= 1e-5;
        if has_ls || make_transparent {
            out.push_str(r#" style=""#);
            if has_ls {
                out.push_str("letter-spacing: ");
                write_seconds(out, self.letter_spacing);
                out.push_str("px");
                if make_transparent {
                    out.push_str("; ");
                }
            }
            if make_transparent {
                out.push_str("fill-opacity: 0");
            }
            out.push('"');
        }

        out.push('>');

        if is_hidden {
            write_visibility_set(out, self.start_ms, self.end_ms, total_ms);
        }

        for anim in &self.style_animations {
            out.push_str(&anim.to_svg_string(color_classes, is_hidden));
        }

        write_escape_text(out, &self.text);
        out.push_str("</tspan>");
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct YAnimation {
    pub begin_ms: u32,
    pub segments: Vec<(u32, u32)>, // (y_value, start_ms_of_segment)
    pub dur_ms: u32,
}

impl YAnimation {
    pub(super) fn write_svg(&self, out: &mut String) {
        out.push_str(r#"<animate attributeName="y" calcMode="discrete" values=""#);
        for (idx, &(y, _)) in self.segments.iter().enumerate() {
            if idx > 0 {
                out.push(';');
            }
            let _ = write!(out, "{y}");
        }
        out.push_str(r#"" keyTimes=""#);
        let dur_f = self.dur_ms as f32;
        for (idx, &(_, start)) in self.segments.iter().enumerate() {
            if idx > 0 {
                out.push(';');
            }
            write_key_time(out, (start - self.begin_ms) as f32 / dur_f);
        }
        out.push_str(r#"" dur=""#);
        write_time(out, self.dur_ms);
        out.push_str(r#"" begin=""#);
        write_begin(out, self.begin_ms);
        out.push_str(r#"" fill="freeze"/>"#);
    }

    pub(super) fn to_svg_transform_animation(&self, cell_x: f32, baseline: u32) -> String {
        let values_str = self
            .segments
            .iter()
            .map(|(y, _)| format!("{lx},{ly}", lx = cell_x, ly = *y as f32 - baseline as f32))
            .collect::<Vec<_>>()
            .join(";");
        let key_times_str = self
            .segments
            .iter()
            .map(|(_, start)| format_key_time((start - self.begin_ms) as f32 / self.dur_ms as f32))
            .collect::<Vec<_>>()
            .join(";");
        format!(
            r#"<animateTransform attributeName="transform" type="translate" calcMode="discrete" values="{values}" keyTimes="{key_times}" dur="{dur}" begin="{begin}" fill="freeze"/>"#,
            values = values_str,
            key_times = key_times_str,
            dur = format_time(self.dur_ms),
            begin = format_begin(self.begin_ms),
        )
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct TextElement {
    pub y: u32,
    pub y_animation: Option<YAnimation>,
    pub start_ms: u32,
    pub end_ms: u32,
    pub tspans: Vec<TSpan>,
}

impl TextElement {
    pub(super) fn content_hash(&self) -> u64 {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        self.tspans.len().hash(&mut h);
        for t in &self.tspans {
            t.x_coords.len().hash(&mut h);
            for &x in &t.x_coords {
                x.to_bits().hash(&mut h);
            }
            t.text.hash(&mut h);
            t.fg.hash(&mut h);
            let flags = (t.bold as u8)
                | ((t.italic as u8) << 1)
                | ((t.underline as u8) << 2)
                | ((t.strikethrough as u8) << 3)
                | ((t.is_box as u8) << 4);
            flags.hash(&mut h);
            t.scale_y.to_bits().hash(&mut h);
            t.letter_spacing.to_bits().hash(&mut h);
        }
        h.finish()
    }

    pub fn content_equals(&self, other: &Self) -> bool {
        if self.tspans.len() != other.tspans.len() {
            return false;
        }
        for (a, b) in self.tspans.iter().zip(other.tspans.iter()) {
            if a.x_coords != b.x_coords
                || a.text != b.text
                || a.fg != b.fg
                || a.bold != b.bold
                || a.italic != b.italic
                || a.underline != b.underline
                || a.strikethrough != b.strikethrough
                || a.is_box != b.is_box
                || a.scale_y != b.scale_y
                || a.letter_spacing != b.letter_spacing
            {
                return false;
            }
        }
        true
    }

    pub fn to_svg_string(
        &self,
        color_classes: &HashMap<[u8; 3], String>,
        total_ms: u32,
        default_letter_spacing: f32,
        default_fg: Option<[u8; 3]>,
    ) -> String {
        let mut out = String::new();
        self.write_svg(
            &mut out,
            color_classes,
            total_ms,
            default_letter_spacing,
            default_fg,
        );
        out
    }

    pub fn write_svg(
        &self,
        out: &mut String,
        color_classes: &HashMap<[u8; 3], String>,
        total_ms: u32,
        default_letter_spacing: f32,
        default_fg: Option<[u8; 3]>,
    ) {
        let parent_start = self.start_ms;
        let parent_end = self.end_ms;
        let is_el_static = is_static(self.start_ms, self.end_ms, total_ms);

        // Fast path: no box-drawing tspans (99%+ of elements) — stream directly into `out`.
        if !self.tspans.iter().any(|t| t.is_box) {
            if self.tspans.is_empty() {
                return;
            }
            let _ = write!(out, r#"<text y="{}""#, self.y);
            if !is_el_static {
                out.push_str(r#" class="h">"#);
                write_visibility_set(out, self.start_ms, self.end_ms, total_ms);
            } else {
                out.push('>');
            }
            if let Some(ref anim) = self.y_animation {
                anim.write_svg(out);
            }
            for tspan in &self.tspans {
                tspan.write_svg(
                    out,
                    color_classes,
                    parent_start,
                    parent_end,
                    total_ms,
                    default_letter_spacing,
                    default_fg,
                    false,
                );
            }
            out.push_str("</text>");
            return;
        }

        let mut text_tags = Vec::new();
        let mut current_non_box: Vec<&TSpan> = Vec::new();

        let flush_non_box = |non_box: &mut Vec<&TSpan>, tags: &mut Vec<String>| {
            if non_box.is_empty() {
                return;
            }
            let mut s = String::new();
            let _ = write!(s, r#"<text y="{}">"#, self.y);
            if let Some(ref anim) = self.y_animation {
                anim.write_svg(&mut s);
            }
            for tspan in non_box.iter() {
                tspan.write_svg(
                    &mut s,
                    color_classes,
                    parent_start,
                    parent_end,
                    total_ms,
                    default_letter_spacing,
                    default_fg,
                    false,
                );
            }
            s.push_str("</text>");
            tags.push(s);
            non_box.clear();
        };

        for tspan in &self.tspans {
            if tspan.is_box {
                flush_non_box(&mut current_non_box, &mut text_tags);

                let shapes_opt = render_box_drawing_shape_group(
                    tspan,
                    self.y,
                    &self.y_animation,
                    total_ms,
                    parent_start,
                    parent_end,
                );
                if let Some(ref shapes_svg) = shapes_opt {
                    text_tags.push(shapes_svg.clone());
                }

                let mut text_length = String::new();
                if let (Some(&first_x), Some(&last_x)) =
                    (tspan.x_coords.first(), tspan.x_coords.last())
                {
                    write_trimmed_f32_2(&mut text_length, (last_x - first_x) + tspan.cell_w as f32);
                } else {
                    let _ = write!(text_length, "{}", tspan.cell_w);
                }
                let scale_y = tspan.scale_y;
                let y = self.y;
                let transform = if scale_y > 1.0 {
                    let cy = y as f32 + tspan.cell_center_y_offset;
                    let char_center_y = y as f32 + tspan.char_center_y_offset;
                    format!(
                        r#" transform="translate(0, {cy}) scale(1, {scale_y}) translate(0, -{char_center_y})""#,
                        cy = cy,
                        char_center_y = char_center_y,
                        scale_y = scale_y
                    )
                } else {
                    String::new()
                };

                let mut s = String::new();
                let _ = write!(
                    s,
                    r#"<text x="{x}" y="{y}"{transform} textLength="{text_length}" lengthAdjust="spacingAndGlyphs">"#,
                    x = tspan.x_coords[0],
                    y = y,
                    transform = transform,
                    text_length = text_length,
                );
                if let Some(ref anim) = self.y_animation {
                    anim.write_svg(&mut s);
                }
                tspan.write_svg(
                    &mut s,
                    color_classes,
                    parent_start,
                    parent_end,
                    total_ms,
                    default_letter_spacing,
                    default_fg,
                    shapes_opt.is_some(),
                );
                s.push_str("</text>");
                text_tags.push(s);
            } else {
                current_non_box.push(tspan);
            }
        }
        flush_non_box(&mut current_non_box, &mut text_tags);

        if is_el_static {
            for tag in &text_tags {
                out.push_str(tag);
            }
        } else if text_tags.len() == 1 {
            let tag = &text_tags[0];
            if let Some(idx) = tag.find('>') {
                out.push_str(&tag[..idx]);
                out.push_str(r#" class="h">"#);
                write_visibility_set(out, self.start_ms, self.end_ms, total_ms);
                out.push_str(&tag[idx + 1..]);
            } else {
                out.push_str(tag);
            }
        } else {
            out.push_str(r#"<g class="h">"#);
            write_visibility_set(out, self.start_ms, self.end_ms, total_ms);
            for tag in &text_tags {
                out.push_str(tag);
            }
            out.push_str("</g>");
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct BgRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub fill: [u8; 3],
    pub start_ms: u32,
    pub end_ms: u32,
    pub clip_path: Option<String>,
    pub y_animation: Option<YAnimation>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct CursorRect {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub fill: [u8; 3],
    pub start_ms: u32,
    pub end_ms: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WindowBarCircle {
    pub cx: u32,
    pub cy: u32,
    pub r: u32,
    pub fill: Option<[u8; 3]>,
    pub stroke: Option<[u8; 3]>,
}

impl WindowBarCircle {
    fn to_svg_string(&self) -> String {
        if let Some(fill) = self.fill {
            format!(
                r#"<circle cx="{cx}" cy="{cy}" r="{r}" fill="{fill}"/>"#,
                cx = self.cx,
                cy = self.cy,
                r = self.r,
                fill = rgb_hex(fill),
            )
        } else if let Some(stroke) = self.stroke {
            format!(
                r#"<circle cx="{cx}" cy="{cy}" r="{r}" fill="none" stroke="{stroke}" stroke-width="2"/>"#,
                cx = self.cx,
                cy = self.cy,
                r = self.r,
                stroke = rgb_hex(stroke),
            )
        } else {
            String::new()
        }
    }
}

#[derive(Debug, Clone)]
pub struct TitleSegment {
    pub title: String,
    pub start_ms: u32,
    pub end_ms: u32,
}

/// Deduplicated PNG image asset placed inside SVG `<defs>` for Kitty graphics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SvgImageDef {
    pub id: String,
    pub width_px: u32,
    pub height_px: u32,
    pub png_base64: String,
}

/// One timed Kitty graphics placement rendered via `<use href="#..."/>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SvgImageSpan {
    pub def_id: String,
    pub layer: crate::recording::ImageLayer,
    pub z: i32,
    pub x: i32,
    pub y: i32,
    pub start_ms: u32,
    pub end_ms: u32,
}

pub struct SvgDoc {
    pub canvas_w: u32,
    pub canvas_h: u32,
    pub font_family: String,
    pub font_size: f32,
    pub letter_spacing: f32,
    pub style_block: String,
    pub canvas_bg: [u8; 3],
    pub frame_bg_x: u32,
    pub frame_bg_y: u32,
    pub frame_bg_w: u32,
    pub frame_bg_h: u32,
    pub frame_bg_fill: [u8; 3],
    pub frame_clip_path: Option<(u32, u32, u32, u32, u32)>, // x, y, w, h, radius
    pub viewport_rect: (u32, u32, u32, u32),                // x, y, w, h
    pub window_shadow: bool,
    pub window_bar_circles: Vec<WindowBarCircle>,
    pub master_timer_dur: f32,
    pub bg_rects: Vec<BgRect>,
    pub text_elements: Vec<TextElement>,
    pub cursor_rects: Vec<CursorRect>,
    pub mouse_spans: Vec<MouseSpan>,
    pub image_defs: Vec<SvgImageDef>,
    pub image_spans: Vec<SvgImageSpan>,
    pub is_static: bool,
    pub bar_h: u32,
    pub title_segments: Vec<TitleSegment>,
    pub window_bar_font_family: Option<String>,
    pub window_bar_font_size: Option<f32>,
    pub cols: u32,
    pub rows: u32,
    pub framerate: u32,
    pub total_frames: usize,
    pub render_time_ms: u128,
}

pub(super) fn is_static(start_ms: u32, end_ms: u32, total_ms: u32) -> bool {
    start_ms <= 40 && (end_ms >= total_ms || total_ms.saturating_sub(end_ms) <= 200)
}

#[inline]
pub(super) fn write_rgb_hex(out: &mut String, rgb: [u8; 3]) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.push('#');
    if (rgb[0] >> 4) == (rgb[0] & 0x0f)
        && (rgb[1] >> 4) == (rgb[1] & 0x0f)
        && (rgb[2] >> 4) == (rgb[2] & 0x0f)
    {
        out.push(HEX[(rgb[0] & 0x0f) as usize] as char);
        out.push(HEX[(rgb[1] & 0x0f) as usize] as char);
        out.push(HEX[(rgb[2] & 0x0f) as usize] as char);
    } else {
        for b in rgb {
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
}

pub(super) fn compact_rgb_hex(rgb: [u8; 3]) -> String {
    let mut s = String::with_capacity(7);
    write_rgb_hex(&mut s, rgb);
    s
}

#[inline]
pub(super) fn write_trimmed_f32_2(out: &mut String, val: f32) {
    let rounded = (val * 100.0).round() as i64;
    if rounded % 100 == 0 {
        let _ = write!(out, "{}", rounded / 100);
        return;
    }
    let start = out.len();
    let _ = write!(out, "{val:.2}");
    while out.len() > start && out.ends_with('0') {
        out.pop();
    }
    if out.len() > start && out.ends_with('.') {
        out.pop();
    }
}

#[inline]
pub(super) fn write_seconds(out: &mut String, s: f32) {
    let start = out.len();
    let _ = write!(out, "{s:.3}");
    while out.len() > start && out.ends_with('0') {
        out.pop();
    }
    if out.len() > start && out.ends_with('.') {
        out.pop();
    }
}

#[inline]
pub(super) fn write_key_time(out: &mut String, s: f32) {
    let start = out.len();
    let _ = write!(out, "{s:.4}");
    while out.len() > start && out.ends_with('0') {
        out.pop();
    }
    if out.len() > start && out.ends_with('.') {
        out.pop();
    }
    if out.len() == start {
        out.push('0');
    }
}

#[inline]
pub(super) fn write_time(out: &mut String, ms: u32) {
    write_seconds(out, ms as f32 / 1000.0);
}

#[inline]
pub(super) fn write_begin(out: &mut String, ms: u32) {
    if ms <= 40 {
        out.push_str("t.begin");
    } else {
        out.push_str("t.begin+");
        write_time(out, ms);
    }
}

#[inline]
pub(super) fn write_visibility_set(out: &mut String, start_ms: u32, end_ms: u32, total_ms: u32) {
    out.push_str(r#"<set attributeName="visibility" to="visible" begin=""#);
    write_begin(out, start_ms);
    out.push_str(r#"" end=""#);
    if end_ms >= total_ms {
        out.push_str("t.end");
    } else {
        out.push_str("t.begin+");
        write_time(out, end_ms);
    }
    out.push_str(r#""/>"#);
}

#[inline]
pub(super) fn write_escape_text(out: &mut String, s: &str) {
    let bytes = s.as_bytes();
    if !bytes.iter().any(|&b| b == b'&' || b == b'<' || b == b'>') {
        out.push_str(s);
        return;
    }
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
}

pub(super) fn format_seconds(s: f32) -> String {
    let mut out = String::with_capacity(12);
    write_seconds(&mut out, s);
    out
}

pub(super) fn format_key_time(s: f32) -> String {
    let mut out = String::with_capacity(12);
    write_key_time(&mut out, s);
    out
}

pub(super) fn format_time(ms: u32) -> String {
    format_seconds(ms as f32 / 1000.0)
}

pub(super) fn format_begin(ms: u32) -> String {
    let mut out = String::with_capacity(16);
    write_begin(&mut out, ms);
    out
}

pub(super) fn visibility_set(start_ms: u32, end_ms: u32, total_ms: u32) -> String {
    let mut out = String::with_capacity(96);
    write_visibility_set(&mut out, start_ms, end_ms, total_ms);
    out
}

fn simplify_discrete_animation<T: PartialEq + Clone>(
    key_times: &[f32],
    values: &[T],
) -> (Vec<f32>, Vec<T>) {
    if key_times.is_empty() {
        return (Vec::new(), Vec::new());
    }
    let mut simplified_kt = vec![key_times[0]];
    let mut simplified_vals = vec![values[0].clone()];
    for i in 1..values.len() {
        if values[i] != values[i - 1] {
            simplified_kt.push(key_times[i]);
            simplified_vals.push(values[i].clone());
        }
    }
    (simplified_kt, simplified_vals)
}

fn format_key_time_list(kt: &[f32]) -> String {
    kt.iter()
        .map(|&k| format_key_time(k))
        .collect::<Vec<_>>()
        .join(";")
}

fn format_val_list<T: std::fmt::Display>(vals: &[T]) -> String {
    vals.iter()
        .map(|v| v.to_string())
        .collect::<Vec<_>>()
        .join(";")
}

fn serialize_cursor_rects(cursors: &[CursorRect], total_ms: u32) -> String {
    if cursors.is_empty() {
        return String::new();
    }

    let mut groups: HashMap<(u32, u32, [u8; 3]), Vec<CursorRect>> = HashMap::new();
    for c in cursors {
        groups
            .entry((c.w, c.h, c.fill))
            .or_default()
            .push(c.clone());
    }

    let mut s = String::new();
    for ((w, h, fill), mut list) in groups {
        list.sort_by_key(|c| c.start_ms);

        let mut boundaries = vec![0, total_ms];
        for c in &list {
            boundaries.push(c.start_ms);
            boundaries.push(c.end_ms);
        }
        boundaries.sort_unstable();
        boundaries.dedup();

        let mut key_times_f32 = Vec::new();
        let mut x_vals = Vec::new();
        let mut y_vals = Vec::new();
        let mut vis_vals = Vec::new();

        let mut last_x = list.first().map(|c| c.x).unwrap_or(0);
        let mut last_y = list.first().map(|c| c.y).unwrap_or(0);
        let mut active_idx = 0usize;

        for i in 0..(boundaries.len() - 1) {
            let start = boundaries[i];
            let end = boundaries[i + 1];
            let k = start as f32 / total_ms as f32;
            key_times_f32.push(k);

            while active_idx < list.len() && list[active_idx].end_ms <= start {
                active_idx += 1;
            }
            let active = list[active_idx..]
                .iter()
                .take_while(|c| c.start_ms <= start)
                .find(|c| c.end_ms >= end);
            if let Some(c) = active {
                x_vals.push(c.x);
                y_vals.push(c.y);
                vis_vals.push("visible");
                last_x = c.x;
                last_y = c.y;
            } else {
                x_vals.push(last_x);
                y_vals.push(last_y);
                vis_vals.push("hidden");
            }
        }

        if key_times_f32.len() == 1 && vis_vals[0] == "visible" {
            s.push_str(&format!(
                r#"<rect x="{x}" y="{y}" width="{w}" height="{h}" fill="{c}" fill-opacity="0.7"/>"#,
                x = x_vals[0],
                y = y_vals[0],
                w = w,
                h = h,
                c = rgb_hex(fill),
            ));
        } else {
            let mut x_attr = String::new();
            let mut y_attr = String::new();
            let mut class_attr = r#" class="h""#.to_string();

            let mut animates = Vec::new();

            let (kt_x, vals_x) = simplify_discrete_animation(&key_times_f32, &x_vals);
            if vals_x.len() == 1 {
                x_attr = format!(r#" x="{}""#, vals_x[0]);
            } else {
                let kt_str = format_key_time_list(&kt_x);
                let val_str = format_val_list(&vals_x);
                animates.push(format!(
                    r#"  <animate attributeName="x" calcMode="discrete" values="{val_str}" keyTimes="{kt_str}" dur="{dur}" begin="t.begin" fill="freeze"/>"#,
                    val_str = val_str,
                    kt_str = kt_str,
                    dur = format_time(total_ms)
                ));
            }

            let (kt_y, vals_y) = simplify_discrete_animation(&key_times_f32, &y_vals);
            if vals_y.len() == 1 {
                y_attr = format!(r#" y="{}""#, vals_y[0]);
            } else {
                let kt_str = format_key_time_list(&kt_y);
                let val_str = format_val_list(&vals_y);
                animates.push(format!(
                    r#"  <animate attributeName="y" calcMode="discrete" values="{val_str}" keyTimes="{kt_str}" dur="{dur}" begin="t.begin" fill="freeze"/>"#,
                    val_str = val_str,
                    kt_str = kt_str,
                    dur = format_time(total_ms)
                ));
            }

            let (kt_vis, vals_vis) = simplify_discrete_animation(&key_times_f32, &vis_vals);
            if vals_vis.len() == 1 {
                if vals_vis[0] == "visible" {
                    class_attr = String::new();
                }
            } else {
                let kt_str = format_key_time_list(&kt_vis);
                let val_str = format_val_list(&vals_vis);
                animates.push(format!(
                    r#"  <animate attributeName="visibility" calcMode="discrete" values="{val_str}" keyTimes="{kt_str}" dur="{dur}" begin="t.begin" fill="freeze"/>"#,
                    val_str = val_str,
                    kt_str = kt_str,
                    dur = format_time(total_ms)
                ));
            }

            if animates.is_empty() {
                s.push_str(&format!(
                    r#"<rect{x_attr}{y_attr} width="{w}" height="{h}" fill="{c}" fill-opacity="0.7"{class_attr}/>"#,
                    x_attr = x_attr,
                    y_attr = y_attr,
                    w = w,
                    h = h,
                    c = rgb_hex(fill),
                    class_attr = class_attr,
                ));
            } else {
                s.push_str(&format!(
                    r#"<rect{x_attr}{y_attr} width="{w}" height="{h}" fill="{c}" fill-opacity="0.7"{class_attr}>
{animates}
</rect>
"#,
                    x_attr = x_attr,
                    y_attr = y_attr,
                    w = w,
                    h = h,
                    c = rgb_hex(fill),
                    class_attr = class_attr,
                    animates = animates.join("\n"),
                ));
            }
        }
    }
    s
}

fn serialize_mouse_elements(mouse_spans: &[MouseSpan], total_ms: u32) -> String {
    if mouse_spans.is_empty() {
        return String::new();
    }

    let mut boundaries = vec![0, total_ms];
    for s in mouse_spans {
        boundaries.push(s.start_ms);
        boundaries.push(s.end_ms);
    }
    boundaries.sort_unstable();
    boundaries.dedup();

    let mut key_times_f32 = Vec::new();
    let mut translate_vals = Vec::new();
    let mut pointer_vis_vals = Vec::new();
    let mut click_vis_vals = Vec::new();
    let mut drag_vis_vals = Vec::new();

    let mut last_cx = 0.0;
    let mut last_cy = 0.0;

    for i in 0..(boundaries.len() - 1) {
        let start = boundaries[i];
        let end = boundaries[i + 1];
        let k = start as f32 / total_ms as f32;
        key_times_f32.push(k);

        let active = mouse_spans
            .iter()
            .find(|s| s.start_ms <= start && s.end_ms >= end);
        if let Some(s) = active {
            translate_vals.push(format!("{},{}", s.cx, s.cy));
            pointer_vis_vals.push("visible".to_string());
            if s.state == crate::recording::MouseState::Clicking {
                click_vis_vals.push("visible".to_string());
            } else {
                click_vis_vals.push("hidden".to_string());
            }
            if s.state == crate::recording::MouseState::Dragging {
                drag_vis_vals.push("visible".to_string());
            } else {
                drag_vis_vals.push("hidden".to_string());
            }
            last_cx = s.cx;
            last_cy = s.cy;
        } else {
            translate_vals.push(format!("{},{}", last_cx, last_cy));
            pointer_vis_vals.push("hidden".to_string());
            click_vis_vals.push("hidden".to_string());
            drag_vis_vals.push("hidden".to_string());
        }
    }

    let (kt_trans, vals_trans) = simplify_discrete_animation(&key_times_f32, &translate_vals);
    let (kt_ptr_vis, vals_ptr_vis) = simplify_discrete_animation(&key_times_f32, &pointer_vis_vals);
    let (kt_click_vis, vals_click_vis) =
        simplify_discrete_animation(&key_times_f32, &click_vis_vals);
    let (kt_drag_vis, vals_drag_vis) = simplify_discrete_animation(&key_times_f32, &drag_vis_vals);

    let mut g_attrs = Vec::new();
    let mut g_anims = Vec::new();

    let dur = format_time(total_ms);

    // Translation
    if vals_trans.len() == 1 {
        g_attrs.push(format!(r#"transform="translate({})""#, vals_trans[0]));
    } else {
        g_attrs.push(format!(r#"transform="translate({})""#, vals_trans[0]));
        let kt_str = format_key_time_list(&kt_trans);
        let val_str = vals_trans.join(";");
        g_anims.push(format!(
            r#"  <animateTransform attributeName="transform" type="translate" calcMode="discrete" values="{}" keyTimes="{}" dur="{}" begin="t.begin" fill="freeze"/>"#,
            val_str, kt_str, dur
        ));
    }

    // Pointer Visibility
    if vals_ptr_vis.len() == 1 {
        if vals_ptr_vis[0] == "hidden" {
            g_attrs.push(r#"class="h""#.to_string());
        }
    } else {
        g_attrs.push(r#"class="h""#.to_string());
        let kt_str = format_key_time_list(&kt_ptr_vis);
        let val_str = format_val_list(&vals_ptr_vis);
        g_anims.push(format!(
            r#"  <animate attributeName="visibility" calcMode="discrete" values="{}" keyTimes="{}" dur="{}" begin="t.begin" fill="freeze"/>"#,
            val_str, kt_str, dur
        ));
    }

    // Click Ripple Circle
    let mut click_attrs = Vec::new();
    let mut click_anims = Vec::new();
    if vals_click_vis.len() == 1 {
        if vals_click_vis[0] == "hidden" {
            click_attrs.push(r#"class="h""#.to_string());
        }
    } else {
        click_attrs.push(r#"class="h""#.to_string());
        let kt_str = format_key_time_list(&kt_click_vis);
        let val_str = format_val_list(&vals_click_vis);
        click_anims.push(format!(
            r#"  <animate attributeName="visibility" calcMode="discrete" values="{}" keyTimes="{}" dur="{}" begin="t.begin" fill="freeze"/>"#,
            val_str, kt_str, dur
        ));
    }

    let click_inner = if click_anims.is_empty() {
        let class_str = if click_attrs.is_empty() {
            "".to_string()
        } else {
            format!(" {}", click_attrs.join(" "))
        };
        format!(
            r##"<circle cx="0" cy="0" r="16" fill="#ff0000" fill-opacity="0.5"{}/>"##,
            class_str
        )
    } else {
        let class_str = if click_attrs.is_empty() {
            "".to_string()
        } else {
            format!(" {}", click_attrs.join(" "))
        };
        format!(
            r##"<circle cx="0" cy="0" r="16" fill="#ff0000" fill-opacity="0.5"{}>
{}
</circle>"##,
            class_str,
            click_anims.join("\n")
        )
    };

    // Drag Ripple Circle
    let mut drag_attrs = Vec::new();
    let mut drag_anims = Vec::new();
    if vals_drag_vis.len() == 1 {
        if vals_drag_vis[0] == "hidden" {
            drag_attrs.push(r#"class="h""#.to_string());
        }
    } else {
        drag_attrs.push(r#"class="h""#.to_string());
        let kt_str = format_key_time_list(&kt_drag_vis);
        let val_str = format_val_list(&vals_drag_vis);
        drag_anims.push(format!(
            r#"  <animate attributeName="visibility" calcMode="discrete" values="{}" keyTimes="{}" dur="{}" begin="t.begin" fill="freeze"/>"#,
            val_str, kt_str, dur
        ));
    }

    let drag_inner = if drag_anims.is_empty() {
        let class_str = if drag_attrs.is_empty() {
            "".to_string()
        } else {
            format!(" {}", drag_attrs.join(" "))
        };
        format!(
            r##"<circle cx="0" cy="0" r="16" fill="#ed61d7" fill-opacity="0.5"{}/>"##,
            class_str
        )
    } else {
        let class_str = if drag_attrs.is_empty() {
            "".to_string()
        } else {
            format!(" {}", drag_attrs.join(" "))
        };
        format!(
            r##"<circle cx="0" cy="0" r="16" fill="#ed61d7" fill-opacity="0.5"{}>
{}
</circle>"##,
            class_str,
            drag_anims.join("\n")
        )
    };

    let anims_str = if g_anims.is_empty() {
        String::new()
    } else {
        format!("{}\n", g_anims.join("\n"))
    };

    format!(
        r#"<g {}>
{}{}
  {}
  <path d="M0,0 L0,30 L8,22 L14,36 L18,34 L12,20 L20,20 Z" fill="white" stroke="black" stroke-width="2"/>
</g>
"#,
        g_attrs.join(" "),
        anims_str,
        click_inner,
        drag_inner
    )
}

impl SvgDoc {
    pub fn to_svg(&self) -> String {
        let total_ms = (self.master_timer_dur * 1000.0).round() as u32;
        // 1. Gather color classes and track which style utility classes are actually used.
        let mut text_color_counts: HashMap<[u8; 3], usize> = HashMap::new();
        let mut uses_bold = false;
        let mut uses_italic = false;
        let mut uses_underline = false;
        let mut uses_strike = false;
        let mut uses_us = false;
        for te in &self.text_elements {
            for tspan in &te.tspans {
                *text_color_counts.entry(tspan.fg).or_default() += 1;
                if tspan.bold {
                    uses_bold = true;
                }
                if tspan.italic {
                    uses_italic = true;
                }
                if tspan.underline && tspan.strikethrough {
                    uses_us = true;
                } else if tspan.underline {
                    uses_underline = true;
                } else if tspan.strikethrough {
                    uses_strike = true;
                }
            }
        }
        let most_common_text_color = text_color_counts
            .iter()
            .max_by_key(|&(_, count)| count)
            .map(|(&color, _)| color);

        let mut color_counts: HashMap<[u8; 3], usize> = HashMap::new();
        for bg in &self.bg_rects {
            *color_counts.entry(bg.fill).or_default() += 1;
        }
        for te in &self.text_elements {
            for tspan in &te.tspans {
                *color_counts.entry(tspan.fg).or_default() += 1;
            }
        }

        let mut color_classes: HashMap<[u8; 3], String> = HashMap::new();
        let mut class_id = 0;
        let mut sorted_colors: Vec<_> = color_counts.keys().cloned().collect();
        sorted_colors.sort();
        for color in sorted_colors {
            if Some(color) == most_common_text_color {
                continue;
            }
            if color_counts[&color] >= 3 {
                color_classes.insert(color, format!("c{}", class_id));
                class_id += 1;
            }
        }

        // 2. Assemble style block (compact CSS, omitting unused style utility rules).
        let mut style = self.style_block.clone();
        let mut extra_css = String::new();
        if !self.is_static {
            extra_css.push_str(".h{visibility:hidden}\n");
        }
        if uses_bold {
            extra_css.push_str(".b{font-weight:bold}\n");
        }
        if uses_italic {
            extra_css.push_str(".i{font-style:italic}\n");
        }
        if uses_underline {
            extra_css.push_str(".u{text-decoration:underline}\n");
        }
        if uses_strike {
            extra_css.push_str(".s{text-decoration:line-through}\n");
        }
        if uses_us {
            extra_css.push_str(".us{text-decoration:underline line-through}\n");
        }
        extra_css.push_str(
            "text,tspan{font-kerning:none;font-variant-ligatures:none;text-rendering:geometricPrecision}\n",
        );
        let letter_spacing_style = if self.letter_spacing != 0.0 {
            format!("letter-spacing:{}px;", format_seconds(self.letter_spacing))
        } else {
            String::new()
        };
        let fill_style = if let Some(default_fg) = most_common_text_color {
            format!("fill:{};", compact_rgb_hex(default_fg))
        } else {
            String::new()
        };
        if !letter_spacing_style.is_empty() || !fill_style.is_empty() {
            let _ = writeln!(extra_css, "text{{{letter_spacing_style}{fill_style}}}");
        }
        let mut sorted_entries: Vec<_> = color_classes.iter().collect();
        sorted_entries.sort_by_key(|(_, class_name)| class_name[1..].parse::<usize>().unwrap_or(0));
        for (color, class_name) in sorted_entries {
            let _ = writeln!(
                extra_css,
                ".{class_name}{{fill:{}}}",
                compact_rgb_hex(*color)
            );
        }

        if style.ends_with("</style>\n") {
            style.truncate(style.len() - 10);
            style.push_str(&extra_css);
            style.push_str("</style>\n");
        } else {
            style.push_str("<style>\n");
            style.push_str(&extra_css);
            style.push_str("</style>\n");
        }

        let est_cap = 64 * 1024 + self.bg_rects.len() * 64 + self.text_elements.len() * 256;
        let mut s = String::with_capacity(est_cap);
        s.push_str(&format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!-- Created with EVP v{evp_ver} (sha: {sha}, frames: {frames}, cols: {cols}, rows: {rows}, fps: {fps}, render_time: {render_time}ms) -->
<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {w} {h}" width="{w}" height="{h}" font-family="{font}" font-size="{fs}" xml:space="preserve">
{style}"#,
            evp_ver = env!("CARGO_PKG_VERSION"),
            sha = env!("VERGEN_GIT_SHA"),
            frames = self.total_frames,
            cols = self.cols,
            rows = self.rows,
            fps = self.framerate,
            render_time = self.render_time_ms,
            w = self.canvas_w,
            h = self.canvas_h,
            font = escape_attr(&self.font_family),
            fs = self.font_size,
            style = style,
        ));

        // Canvas/Frame background optimization
        let needs_canvas_bg = self.frame_clip_path.is_some()
            || self.window_shadow
            || self.frame_bg_x != 0
            || self.frame_bg_y != 0
            || self.frame_bg_w != self.canvas_w
            || self.frame_bg_h != self.canvas_h
            || self.frame_bg_fill != self.canvas_bg;

        if needs_canvas_bg {
            s.push_str(&format!(
                r#"<rect width="{w}" height="{h}" fill="{bg}"/>
"#,
                w = self.canvas_w,
                h = self.canvas_h,
                bg = rgb_hex(self.canvas_bg),
            ));
        }

        // Defs (clip path, floating drop shadow filter, and deduplicated Kitty image assets)
        if self.frame_clip_path.is_some() || self.window_shadow || !self.image_defs.is_empty() {
            s.push_str("<defs>");
            if let Some((x, y, w, h, r)) = self.frame_clip_path {
                s.push_str(&format!(
                    r#"<clipPath id="frame-clip"><rect x="{x}" y="{y}" width="{w}" height="{h}" rx="{r}" ry="{r}"/></clipPath>"#,
                ));
            }
            if !self.image_defs.is_empty() {
                let (vx, vy, vw, vh) = self.viewport_rect;
                let _ = write!(
                    s,
                    r#"<clipPath id="vp-clip"><rect x="{vx}" y="{vy}" width="{vw}" height="{vh}"/></clipPath>"#,
                );
                for def in &self.image_defs {
                    let _ = write!(
                        s,
                        r#"<image id="{id}" width="{w}" height="{h}" preserveAspectRatio="none" href="data:image/png;base64,{b64}"/>"#,
                        id = def.id,
                        w = def.width_px,
                        h = def.height_px,
                        b64 = def.png_base64,
                    );
                }
            }
            if self.window_shadow {
                s.push_str(
                    r##"<filter id="window-shadow" x="-20%" y="-20%" width="140%" height="140%"><feDropShadow dx="0" dy="10" stdDeviation="12" flood-color="#000000" flood-opacity="0.45"/></filter>"##,
                );
            }
            s.push_str("</defs>");
        }

        // Frame background (formatted dynamically to omit x=0 and y=0 if they are zero)
        let mut frame_bg_attrs = Vec::new();
        if self.frame_bg_x != 0 {
            frame_bg_attrs.push(format!(r#"x="{}""#, self.frame_bg_x));
        }
        if self.frame_bg_y != 0 {
            frame_bg_attrs.push(format!(r#"y="{}""#, self.frame_bg_y));
        }
        frame_bg_attrs.push(format!(r#"width="{}""#, self.frame_bg_w));
        frame_bg_attrs.push(format!(r#"height="{}""#, self.frame_bg_h));
        if let Some((_, _, _, _, r)) = self.frame_clip_path {
            frame_bg_attrs.push(format!(r#"rx="{r}" ry="{r}""#));
        }
        frame_bg_attrs.push(format!(r#"fill="{}""#, rgb_hex(self.frame_bg_fill)));
        if self.window_shadow {
            frame_bg_attrs.push(r#"filter="url(#window-shadow)""#.to_string());
        } else if self.frame_clip_path.is_some() {
            frame_bg_attrs.push(r#"clip-path="url(#frame-clip)""#.to_string());
        }
        s.push_str(&format!("<rect {}/>\n", frame_bg_attrs.join(" ")));

        if self.window_shadow {
            let rx_attr = self
                .frame_clip_path
                .map(|(_, _, _, _, r)| format!(r#" rx="{r}" ry="{r}""#))
                .unwrap_or_default();
            let rx_x = self.frame_bg_x as f32 + 0.5;
            let rx_y = self.frame_bg_y as f32 + 0.5;
            let rx_w = (self.frame_bg_w as f32 - 1.0).max(0.0);
            let rx_h = (self.frame_bg_h as f32 - 1.0).max(0.0);
            s.push_str(&format!(
                r##"<rect x="{rx_x}" y="{rx_y}" width="{rx_w}" height="{rx_h}"{rx_attr} fill="none" stroke="#ffffff" stroke-opacity="0.14" stroke-width="1"/>
"##
            ));
        }

        // Window bar circles
        for circle in &self.window_bar_circles {
            s.push_str(&circle.to_svg_string());
        }

        // Window bar title
        if !self.window_bar_circles.is_empty() && self.bar_h > 0 {
            let cx = self.frame_bg_x + self.frame_bg_w / 2;
            let cy = self.frame_bg_y + self.bar_h / 2;
            let title_fs = self
                .window_bar_font_size
                .unwrap_or_else(|| (self.bar_h as f32 * 0.535).max(12.0));
            let ff_attr = if let Some(ref ff) = self.window_bar_font_family {
                let resolved = load_font_family(Some(ff))
                    .ok()
                    .map(|l| l.font_set.fonts[l.font_set.regular[0]].family_name.clone());
                let stack = match resolved {
                    Some(name) if !name.eq_ignore_ascii_case(ff) => {
                        format!("'{name}', '{ff}', ui-monospace, monospace")
                    }
                    _ => format!("'{ff}', ui-monospace, monospace"),
                };
                format!(r#" font-family="{}""#, escape_attr(&stack))
            } else {
                String::new()
            };
            for segment in &self.title_segments {
                let escaped_title = escape_text(&segment.title);
                if self.is_static || is_static(segment.start_ms, segment.end_ms, total_ms) {
                    s.push_str(&format!(
                        r##"<text x="{cx}" y="{cy}" fill="#626268" text-anchor="middle" dominant-baseline="central" font-size="{title_fs}"{ff_attr} font-weight="normal">{escaped_title}</text>
"##,
                        cx = cx,
                        cy = cy,
                        title_fs = format_seconds(title_fs),
                        ff_attr = ff_attr,
                        escaped_title = escaped_title,
                    ));
                } else {
                    let set_str = visibility_set(segment.start_ms, segment.end_ms, total_ms);
                    s.push_str(&format!(
                        r##"<text x="{cx}" y="{cy}" fill="#626268" text-anchor="middle" dominant-baseline="central" font-size="{title_fs}"{ff_attr} font-weight="normal" class="h">{set_str}{escaped_title}</text>
"##,
                        cx = cx,
                        cy = cy,
                        title_fs = format_seconds(title_fs),
                        ff_attr = ff_attr,
                        set_str = set_str,
                        escaped_title = escaped_title,
                    ));
                }
            }
        }

        // Master timer - rendered directly as an animate element under the svg root
        if !self.is_static {
            s.push_str(&format!(
                r#"<animate id="t" attributeName="x" from="0" to="0" dur="{dur}" begin="0s;t.end"/>
"#,
                dur = format_seconds(self.master_timer_dur)
            ));
        }

        let has_frame_clip = self.frame_clip_path.is_some();

        // Kitty graphics layer 1: below cell backgrounds
        write_image_layer(
            &mut s,
            &self.image_spans,
            crate::recording::ImageLayer::BelowBackground,
            total_ms,
            self.is_static,
            has_frame_clip,
        );

        // Background rects: hoist shared `clip-path` once and group non-scrolling rects
        // sharing identical `(start_ms, end_ms)` into one `<g class="h"><set .../>`.
        if !self.bg_rects.is_empty() {
            let shared_clip = self.bg_rects[0].clip_path.as_deref().filter(|first| {
                self.bg_rects
                    .iter()
                    .all(|r| r.clip_path.as_deref() == Some(*first))
            });
            if let Some(clip_id) = shared_clip {
                let _ = write!(s, r#"<g clip-path="url(#{clip_id})">"#);
            }

            let write_bg_rect_open =
                |out: &mut String, rect: &BgRect, add_hidden_cls: bool, emit_clip: bool| {
                    let _ = write!(
                        out,
                        r#"<rect x="{}" y="{}" width="{}" height="{}""#,
                        rect.x, rect.y, rect.w, rect.h
                    );
                    if let Some(cls) = color_classes.get(&rect.fill) {
                        if add_hidden_cls {
                            let _ = write!(out, r#" class="{cls} h""#);
                        } else {
                            let _ = write!(out, r#" class="{cls}""#);
                        }
                    } else {
                        out.push_str(r#" fill=""#);
                        write_rgb_hex(out, rect.fill);
                        if add_hidden_cls {
                            out.push_str(r#"" class="h""#);
                        } else {
                            out.push('"');
                        }
                    }
                    if emit_clip && let Some(ref path) = rect.clip_path {
                        let _ = write!(out, r#" clip-path="url(#{path})""#);
                    }
                };

            let emit_clip = shared_clip.is_none();
            let mut bg_by_interval: BTreeMap<(u32, u32), Vec<&BgRect>> = BTreeMap::new();
            let mut bg_direct: Vec<&BgRect> = Vec::new();

            for rect in &self.bg_rects {
                let is_bg_static = is_static(rect.start_ms, rect.end_ms, total_ms);
                if is_bg_static || rect.y_animation.is_some() {
                    bg_direct.push(rect);
                } else {
                    bg_by_interval
                        .entry((rect.start_ms, rect.end_ms))
                        .or_default()
                        .push(rect);
                }
            }

            for rect in bg_direct {
                let is_bg_static = is_static(rect.start_ms, rect.end_ms, total_ms);
                write_bg_rect_open(&mut s, rect, !is_bg_static, emit_clip);
                if is_bg_static {
                    s.push_str("/>");
                } else {
                    s.push('>');
                    write_visibility_set(&mut s, rect.start_ms, rect.end_ms, total_ms);
                    if let Some(ref anim) = rect.y_animation {
                        anim.write_svg(&mut s);
                    }
                    s.push_str("</rect>");
                }
            }

            for ((start_ms, end_ms), rects) in bg_by_interval {
                if rects.len() == 1 {
                    let rect = rects[0];
                    write_bg_rect_open(&mut s, rect, true, emit_clip);
                    s.push('>');
                    write_visibility_set(&mut s, start_ms, end_ms, total_ms);
                    s.push_str("</rect>");
                } else {
                    s.push_str(r#"<g class="h">"#);
                    write_visibility_set(&mut s, start_ms, end_ms, total_ms);
                    for rect in rects {
                        write_bg_rect_open(&mut s, rect, false, emit_clip);
                        s.push_str("/>");
                    }
                    s.push_str("</g>");
                }
            }

            if shared_clip.is_some() {
                s.push_str("</g>");
            }
        }

        // Kitty graphics layer 2: above cell backgrounds and below text
        write_image_layer(
            &mut s,
            &self.image_spans,
            crate::recording::ImageLayer::BelowText,
            total_ms,
            self.is_static,
            has_frame_clip,
        );

        // Text elements: partition non-scrolling non-box tspans by `(start_ms, end_ms)`
        // so spans sharing an interval share one `<g class="h"><set .../>`. Coalesce
        // box-drawing shapes (both static/interval and scrolling rows) so repeated borders
        // emit shared `<g>` wrappers and merged horizontal/vertical `<path>` strokes.
        let mut interval_counts: HashMap<(u32, u32), usize> = HashMap::new();
        for te in &self.text_elements {
            if te.y_animation.is_some() {
                continue;
            }
            for tspan in &te.tspans {
                if !tspan.is_box && !is_static(tspan.start_ms, tspan.end_ms, total_ms) {
                    *interval_counts
                        .entry((tspan.start_ms, tspan.end_ms))
                        .or_default() += 1;
                }
            }
        }

        let mut static_by_y: BTreeMap<u32, Vec<&TSpan>> = BTreeMap::new();
        let mut singleton_by_y: BTreeMap<u32, Vec<&TSpan>> = BTreeMap::new();
        let mut grouped_by_interval: BTreeMap<(u32, u32), BTreeMap<u32, Vec<&TSpan>>> =
            BTreeMap::new();
        // Non-scrolling box tspans grouped by `(is_static, start_ms, end_ms)` -> `(y, &TSpan)`.
        let mut box_by_interval: BoxIntervalMap<'_> = BTreeMap::new();
        let mut scrolling_text_elements: Vec<&TextElement> = Vec::new();

        for te in &self.text_elements {
            if te.y_animation.is_some() {
                scrolling_text_elements.push(te);
                continue;
            }
            for tspan in &te.tspans {
                if tspan.is_box {
                    let st = is_static(tspan.start_ms, tspan.end_ms, total_ms);
                    let key = if st {
                        (true, 0, total_ms)
                    } else {
                        (false, tspan.start_ms, tspan.end_ms)
                    };
                    box_by_interval.entry(key).or_default().push((te.y, tspan));
                } else if is_static(tspan.start_ms, tspan.end_ms, total_ms) {
                    static_by_y.entry(te.y).or_default().push(tspan);
                } else if interval_counts
                    .get(&(tspan.start_ms, tspan.end_ms))
                    .copied()
                    .unwrap_or(0)
                    >= 2
                {
                    grouped_by_interval
                        .entry((tspan.start_ms, tspan.end_ms))
                        .or_default()
                        .entry(te.y)
                        .or_default()
                        .push(tspan);
                } else {
                    singleton_by_y.entry(te.y).or_default().push(tspan);
                }
            }
        }

        for (y, mut tspans) in static_by_y {
            tspans.sort_by(|a, b| {
                a.x_coords[0]
                    .partial_cmp(&b.x_coords[0])
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            let _ = write!(s, r#"<text y="{y}">"#);
            for tspan in tspans {
                tspan.write_svg(
                    &mut s,
                    &color_classes,
                    0,
                    total_ms,
                    total_ms,
                    self.letter_spacing,
                    most_common_text_color,
                    false,
                );
            }
            s.push_str("</text>");
        }

        for (y, mut tspans) in singleton_by_y {
            tspans.sort_by(|a, b| {
                a.x_coords[0]
                    .partial_cmp(&b.x_coords[0])
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            if tspans.len() == 1 {
                let t = tspans[0];
                let _ = write!(s, r#"<text y="{y}" class="h">"#);
                write_visibility_set(&mut s, t.start_ms, t.end_ms, total_ms);
                t.write_svg(
                    &mut s,
                    &color_classes,
                    t.start_ms,
                    t.end_ms,
                    total_ms,
                    self.letter_spacing,
                    most_common_text_color,
                    false,
                );
                s.push_str("</text>");
            } else {
                let _ = write!(s, r#"<text y="{y}">"#);
                for tspan in tspans {
                    tspan.write_svg(
                        &mut s,
                        &color_classes,
                        0,
                        total_ms,
                        total_ms,
                        self.letter_spacing,
                        most_common_text_color,
                        false,
                    );
                }
                s.push_str("</text>");
            }
        }

        for ((start_ms, end_ms), rows_map) in grouped_by_interval {
            s.push_str(r#"<g class="h">"#);
            write_visibility_set(&mut s, start_ms, end_ms, total_ms);
            for (y, mut tspans) in rows_map {
                tspans.sort_by(|a, b| {
                    a.x_coords[0]
                        .partial_cmp(&b.x_coords[0])
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
                let _ = write!(s, r#"<text y="{y}">"#);
                for tspan in tspans {
                    tspan.write_svg(
                        &mut s,
                        &color_classes,
                        start_ms,
                        end_ms,
                        total_ms,
                        self.letter_spacing,
                        most_common_text_color,
                        false,
                    );
                }
                s.push_str("</text>");
            }
            s.push_str("</g>");
        }

        // Emit coalesced non-scrolling box-drawing groups.
        for ((is_st, start_ms, end_ms), items) in box_by_interval {
            write_coalesced_box_group(
                &mut s,
                &items,
                is_st,
                start_ms,
                end_ms,
                total_ms,
                &color_classes,
                self.letter_spacing,
                most_common_text_color,
            );
        }

        // Emit scrolling text elements (coalescing box shapes per scrolling row when present).
        for te in scrolling_text_elements {
            if te.tspans.iter().any(|t| t.is_box) {
                write_scrolling_text_element_coalesced(
                    &mut s,
                    te,
                    &color_classes,
                    total_ms,
                    self.letter_spacing,
                    most_common_text_color,
                );
            } else {
                te.write_svg(
                    &mut s,
                    &color_classes,
                    total_ms,
                    self.letter_spacing,
                    most_common_text_color,
                );
            }
        }

        // Cursor rects
        s.push_str(&serialize_cursor_rects(&self.cursor_rects, total_ms));

        // Kitty graphics layer 3: above text
        write_image_layer(
            &mut s,
            &self.image_spans,
            crate::recording::ImageLayer::AboveText,
            total_ms,
            self.is_static,
            has_frame_clip,
        );

        // Mouse elements
        s.push_str(&serialize_mouse_elements(&self.mouse_spans, total_ms));

        s.push_str("\n</svg>\n");
        s
    }
}

fn write_image_layer(
    out: &mut String,
    spans: &[SvgImageSpan],
    layer: crate::recording::ImageLayer,
    total_ms: u32,
    is_static_doc: bool,
    has_frame_clip: bool,
) {
    let layer_spans: Vec<&SvgImageSpan> = spans.iter().filter(|sp| sp.layer == layer).collect();
    if layer_spans.is_empty() {
        return;
    }
    if has_frame_clip {
        out.push_str(r#"<g clip-path="url(#frame-clip)">"#);
    }
    out.push_str(r#"<g clip-path="url(#vp-clip)">"#);
    for sp in layer_spans {
        let static_span = is_static_doc || is_static(sp.start_ms, sp.end_ms, total_ms);
        if static_span {
            let _ = write!(
                out,
                r##"<use href="#{id}" x="{x}" y="{y}"/>"##,
                id = sp.def_id,
                x = sp.x,
                y = sp.y
            );
        } else {
            let _ = write!(
                out,
                r##"<use href="#{id}" x="{x}" y="{y}" class="h">"##,
                id = sp.def_id,
                x = sp.x,
                y = sp.y
            );
            write_visibility_set(out, sp.start_ms, sp.end_ms, total_ms);
            out.push_str("</use>");
        }
    }
    out.push_str("</g>");
    if has_frame_clip {
        out.push_str("</g>");
    }
}

/// Escape a string for use as an XML attribute value.
pub(super) fn escape_attr(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Escape a string for use as XML text content. Spaces are kept verbatim
/// because we set `xml:space="preserve"` on the root `<svg>`.
pub(super) fn escape_text(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}
