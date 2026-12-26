//! Vector path generation and stroke coalescing for Unicode box-drawing and
//! braille characters in SVG output.

use std::{
    collections::{BTreeMap, HashMap},
    fmt::Write as _,
};

use crate::{render_common::is_braille, style::rgb_hex};

use super::serialize::{
    TSpan, TextElement, YAnimation, is_static, visibility_set, write_begin, write_escape_text,
    write_key_time, write_rgb_hex, write_time, write_trimmed_f32_2, write_visibility_set,
};

pub(super) fn get_box_drawing_path(
    ch: char,
    cell_w: f32,
    cell_h: f32,
    lw: f32,
    hw: f32,
    d_off: f32,
    r: f32,
) -> Option<String> {
    let cx = cell_w / 2.0;
    let cy = cell_h / 2.0;
    let rx = cell_w;
    let by = cell_h;

    match ch {
        // --- Single lines ---
        '─' => Some(format!(
            r#"<path d="M 0 {cy} H {rx}" fill="none" stroke-width="{lw}" stroke-linecap="butt"/>"#
        )),
        '━' => Some(format!(
            r#"<path d="M 0 {cy} H {rx}" fill="none" stroke-width="{hw}" stroke-linecap="butt"/>"#
        )),
        '│' => Some(format!(
            r#"<path d="M {cx} 0 V {by}" fill="none" stroke-width="{lw}" stroke-linecap="butt"/>"#
        )),
        '┃' => Some(format!(
            r#"<path d="M {cx} 0 V {by}" fill="none" stroke-width="{hw}" stroke-linecap="butt"/>"#
        )),

        // --- Dashed lines ---
        '┄' => Some(format!(
            r#"<path d="M 0 {cy} H {rx}" fill="none" stroke-width="{lw}" stroke-dasharray="3,3" stroke-linecap="butt"/>"#
        )),
        '┅' => Some(format!(
            r#"<path d="M 0 {cy} H {rx}" fill="none" stroke-width="{hw}" stroke-dasharray="3,3" stroke-linecap="butt"/>"#
        )),
        '┆' => Some(format!(
            r#"<path d="M {cx} 0 V {by}" fill="none" stroke-width="{lw}" stroke-dasharray="3,3" stroke-linecap="butt"/>"#
        )),
        '┇' => Some(format!(
            r#"<path d="M {cx} 0 V {by}" fill="none" stroke-width="{hw}" stroke-dasharray="3,3" stroke-linecap="butt"/>"#
        )),
        '┈' => Some(format!(
            r#"<path d="M 0 {cy} H {rx}" fill="none" stroke-width="{lw}" stroke-dasharray="2,2" stroke-linecap="butt"/>"#
        )),
        '┉' => Some(format!(
            r#"<path d="M 0 {cy} H {rx}" fill="none" stroke-width="{hw}" stroke-dasharray="2,2" stroke-linecap="butt"/>"#
        )),
        '┊' => Some(format!(
            r#"<path d="M {cx} 0 V {by}" fill="none" stroke-width="{lw}" stroke-dasharray="2,2" stroke-linecap="butt"/>"#
        )),
        '┋' => Some(format!(
            r#"<path d="M {cx} 0 V {by}" fill="none" stroke-width="{hw}" stroke-dasharray="2,2" stroke-linecap="butt"/>"#
        )),

        // --- Corners (Light) ---
        '┌' => Some(format!(
            r#"<path d="M {rx} {cy} H {cx} V {by}" fill="none" stroke-width="{lw}" stroke-linejoin="miter"/>"#
        )),
        '┐' => Some(format!(
            r#"<path d="M 0 {cy} H {cx} V {by}" fill="none" stroke-width="{lw}" stroke-linejoin="miter"/>"#
        )),
        '└' => Some(format!(
            r#"<path d="M {rx} {cy} H {cx} V 0" fill="none" stroke-width="{lw}" stroke-linejoin="miter"/>"#
        )),
        '┘' => Some(format!(
            r#"<path d="M 0 {cy} H {cx} V 0" fill="none" stroke-width="{lw}" stroke-linejoin="miter"/>"#
        )),

        // --- Corners (Heavy) ---
        '┏' => Some(format!(
            r#"<path d="M {rx} {cy} H {cx} V {by}" fill="none" stroke-width="{hw}" stroke-linejoin="miter"/>"#
        )),
        '┓' => Some(format!(
            r#"<path d="M 0 {cy} H {cx} V {by}" fill="none" stroke-width="{hw}" stroke-linejoin="miter"/>"#
        )),
        '┗' => Some(format!(
            r#"<path d="M {rx} {cy} H {cx} V 0" fill="none" stroke-width="{hw}" stroke-linejoin="miter"/>"#
        )),
        '┛' => Some(format!(
            r#"<path d="M 0 {cy} H {cx} V 0" fill="none" stroke-width="{hw}" stroke-linejoin="miter"/>"#
        )),

        // --- Corners (Mixed Down/Right) ---
        '┍' => Some(format!(
            r#"<path d="M {rx} {cy} H {cx}" fill="none" stroke-width="{hw}"/>
               <path d="M {cx} {cy} V {by}" fill="none" stroke-width="{lw}"/>"#
        )),
        '┎' => Some(format!(
            r#"<path d="M {rx} {cy} H {cx}" fill="none" stroke-width="{lw}"/>
               <path d="M {cx} {cy} V {by}" fill="none" stroke-width="{hw}"/>"#
        )),
        // --- Corners (Mixed Down/Left) ---
        '┑' => Some(format!(
            r#"<path d="M 0 {cy} H {cx}" fill="none" stroke-width="{hw}"/>
               <path d="M {cx} {cy} V {by}" fill="none" stroke-width="{lw}"/>"#
        )),
        '┒' => Some(format!(
            r#"<path d="M 0 {cy} H {cx}" fill="none" stroke-width="{lw}"/>
               <path d="M {cx} {cy} V {by}" fill="none" stroke-width="{hw}"/>"#
        )),
        // --- Corners (Mixed Up/Right) ---
        '┕' => Some(format!(
            r#"<path d="M {rx} {cy} H {cx}" fill="none" stroke-width="{hw}"/>
               <path d="M {cx} {cy} V 0" fill="none" stroke-width="{lw}"/>"#
        )),
        '┖' => Some(format!(
            r#"<path d="M {rx} {cy} H {cx}" fill="none" stroke-width="{lw}"/>
               <path d="M {cx} {cy} V 0" fill="none" stroke-width="{hw}"/>"#
        )),
        // --- Corners (Mixed Up/Left) ---
        '┙' => Some(format!(
            r#"<path d="M 0 {cy} H {cx}" fill="none" stroke-width="{hw}"/>
               <path d="M {cx} {cy} V 0" fill="none" stroke-width="{lw}"/>"#
        )),
        '┚' => Some(format!(
            r#"<path d="M 0 {cy} H {cx}" fill="none" stroke-width="{lw}"/>
               <path d="M {cx} {cy} V 0" fill="none" stroke-width="{hw}"/>"#
        )),

        // --- Rounded Corners ---
        '╭' => Some(format!(
            r#"<path d="M {rx} {cy} H {cx_r} Q {cx} {cy} {cx} {cy_r} V {by}" fill="none" stroke-width="{lw}" stroke-linejoin="round"/>"#,
            cx_r = cx + r,
            cy_r = cy + r
        )),
        '╮' => Some(format!(
            r#"<path d="M 0 {cy} H {cx_r} Q {cx} {cy} {cx} {cy_r} V {by}" fill="none" stroke-width="{lw}" stroke-linejoin="round"/>"#,
            cx_r = cx - r,
            cy_r = cy + r
        )),
        '╯' => Some(format!(
            r#"<path d="M 0 {cy} H {cx_r} Q {cx} {cy} {cx} {cy_r} V 0" fill="none" stroke-width="{lw}" stroke-linejoin="round"/>"#,
            cx_r = cx - r,
            cy_r = cy - r
        )),
        '╰' => Some(format!(
            r#"<path d="M {rx} {cy} H {cx_r} Q {cx} {cy} {cx} {cy_r} V 0" fill="none" stroke-width="{lw}" stroke-linejoin="round"/>"#,
            cx_r = cx + r,
            cy_r = cy - r
        )),

        // --- Tees (Light) ---
        '├' => Some(format!(
            r#"<path d="M {cx} 0 V {by} M {cx} {cy} H {rx}" fill="none" stroke-width="{lw}"/>"#
        )),
        '┤' => Some(format!(
            r#"<path d="M {cx} 0 V {by} M {cx} {cy} H 0" fill="none" stroke-width="{lw}"/>"#
        )),
        '┬' => Some(format!(
            r#"<path d="M 0 {cy} H {rx} M {cx} {cy} V {by}" fill="none" stroke-width="{lw}"/>"#
        )),
        '┴' => Some(format!(
            r#"<path d="M 0 {cy} H {rx} M {cx} {cy} V 0" fill="none" stroke-width="{lw}"/>"#
        )),
        '┼' => Some(format!(
            r#"<path d="M 0 {cy} H {rx} M {cx} 0 V {by}" fill="none" stroke-width="{lw}"/>"#
        )),

        // --- Tees (Heavy) ---
        '┣' => Some(format!(
            r#"<path d="M {cx} 0 V {by} M {cx} {cy} H {rx}" fill="none" stroke-width="{hw}"/>"#
        )),
        '┫' => Some(format!(
            r#"<path d="M {cx} 0 V {by} M {cx} {cy} H 0" fill="none" stroke-width="{hw}"/>"#
        )),
        '┳' => Some(format!(
            r#"<path d="M 0 {cy} H {rx} M {cx} {cy} V {by}" fill="none" stroke-width="{hw}"/>"#
        )),
        '┻' => Some(format!(
            r#"<path d="M 0 {cy} H {rx} M {cx} {cy} V 0" fill="none" stroke-width="{hw}"/>"#
        )),
        '╋' => Some(format!(
            r#"<path d="M 0 {cy} H {rx} M {cx} 0 V {by}" fill="none" stroke-width="{hw}"/>"#
        )),

        // --- Mixed Tees (Light/Heavy/Vertical/Horizontal) ---
        '┠' => Some(format!(
            r#"<path d="M {cx} 0 V {by}" fill="none" stroke-width="{hw}"/>
               <path d="M {cx} {cy} H {rx}" fill="none" stroke-width="{lw}"/>"#
        )),
        '┨' => Some(format!(
            r#"<path d="M {cx} 0 V {by}" fill="none" stroke-width="{hw}"/>
               <path d="M {cx} {cy} H 0" fill="none" stroke-width="{lw}"/>"#
        )),
        '┰' => Some(format!(
            r#"<path d="M 0 {cy} H {rx}" fill="none" stroke-width="{hw}"/>
               <path d="M {cx} {cy} V {by}" fill="none" stroke-width="{lw}"/>"#
        )),
        '┸' => Some(format!(
            r#"<path d="M 0 {cy} H {rx}" fill="none" stroke-width="{hw}"/>
               <path d="M {cx} {cy} V 0" fill="none" stroke-width="{lw}"/>"#
        )),

        '┝' => Some(format!(
            r#"<path d="M {cx} 0 V {by}" fill="none" stroke-width="{lw}"/>
               <path d="M {cx} {cy} H {rx}" fill="none" stroke-width="{hw}"/>"#
        )),
        '┥' => Some(format!(
            r#"<path d="M {cx} 0 V {by}" fill="none" stroke-width="{lw}"/>
               <path d="M {cx} {cy} H 0" fill="none" stroke-width="{hw}"/>"#
        )),
        '┯' => Some(format!(
            r#"<path d="M 0 {cy} H {rx}" fill="none" stroke-width="{lw}"/>
               <path d="M {cx} {cy} V {by}" fill="none" stroke-width="{hw}"/>"#
        )),
        '┷' => Some(format!(
            r#"<path d="M 0 {cy} H {rx}" fill="none" stroke-width="{lw}"/>
               <path d="M {cx} {cy} V 0" fill="none" stroke-width="{hw}"/>"#
        )),

        // --- Double lines ---
        '═' => Some(format!(
            r#"<path d="M 0 {y1} H {rx} M 0 {y2} H {rx}" fill="none" stroke-width="{lw}"/>"#,
            y1 = cy - d_off,
            y2 = cy + d_off,
        )),
        '║' => Some(format!(
            r#"<path d="M {x1} 0 V {by} M {x2} 0 V {by}" fill="none" stroke-width="{lw}"/>"#,
            x1 = cx - d_off,
            x2 = cx + d_off,
        )),
        '╔' => Some(format!(
            r#"<path d="M {rx} {y1} H {x1} V {by}" fill="none" stroke-width="{lw}"/>
               <path d="M {rx} {y2} H {x2} V {by}" fill="none" stroke-width="{lw}"/>"#,
            y1 = cy - d_off,
            y2 = cy + d_off,
            x1 = cx - d_off,
            x2 = cx + d_off,
        )),
        '╗' => Some(format!(
            r#"<path d="M 0 {y1} H {x2} V {by}" fill="none" stroke-width="{lw}"/>
               <path d="M 0 {y2} H {x1} V {by}" fill="none" stroke-width="{lw}"/>"#,
            y1 = cy - d_off,
            y2 = cy + d_off,
            x1 = cx - d_off,
            x2 = cx + d_off,
        )),
        '╚' => Some(format!(
            r#"<path d="M {rx} {y2} H {x1} V 0" fill="none" stroke-width="{lw}"/>
               <path d="M {rx} {y1} H {x2} V 0" fill="none" stroke-width="{lw}"/>"#,
            y1 = cy - d_off,
            y2 = cy + d_off,
            x1 = cx - d_off,
            x2 = cx + d_off,
        )),
        '╝' => Some(format!(
            r#"<path d="M 0 {y2} H {x2} V 0" fill="none" stroke-width="{lw}"/>
               <path d="M 0 {y1} H {x1} V 0" fill="none" stroke-width="{lw}"/>"#,
            y1 = cy - d_off,
            y2 = cy + d_off,
            x1 = cx - d_off,
            x2 = cx + d_off,
        )),
        '╠' => Some(format!(
            r#"<path d="M {x1} 0 V {by}" fill="none" stroke-width="{lw}"/>
               <path d="M {x2} 0 V {y1} H {rx}" fill="none" stroke-width="{lw}"/>
               <path d="M {x2} {by} V {y2} H {rx}" fill="none" stroke-width="{lw}"/>"#,
            y1 = cy - d_off,
            y2 = cy + d_off,
            x1 = cx - d_off,
            x2 = cx + d_off,
        )),
        '╣' => Some(format!(
            r#"<path d="M {x2} 0 V {by}" fill="none" stroke-width="{lw}"/>
               <path d="M {x1} 0 V {y1} H 0" fill="none" stroke-width="{lw}"/>
               <path d="M {x1} {by} V {y2} H 0" fill="none" stroke-width="{lw}"/>"#,
            y1 = cy - d_off,
            y2 = cy + d_off,
            x1 = cx - d_off,
            x2 = cx + d_off,
        )),
        '╦' => Some(format!(
            r#"<path d="M 0 {y1} H {rx}" fill="none" stroke-width="{lw}"/>
               <path d="M 0 {y2} H {x1} V {by}" fill="none" stroke-width="{lw}"/>
               <path d="M {rx} {y2} H {x2} V {by}" fill="none" stroke-width="{lw}"/>"#,
            y1 = cy - d_off,
            y2 = cy + d_off,
            x1 = cx - d_off,
            x2 = cx + d_off,
        )),
        '╩' => Some(format!(
            r#"<path d="M 0 {y2} H {rx}" fill="none" stroke-width="{lw}"/>
               <path d="M 0 {y1} H {x1} V 0" fill="none" stroke-width="{lw}"/>
               <path d="M {rx} {y1} H {x2} V 0" fill="none" stroke-width="{lw}"/>"#,
            y1 = cy - d_off,
            y2 = cy + d_off,
            x1 = cx - d_off,
            x2 = cx + d_off,
        )),
        '╬' => Some(format!(
            r#"<path d="M 0 {y1} H {x1} V 0" fill="none" stroke-width="{lw}"/>
               <path d="M {rx} {y1} H {x2} V 0" fill="none" stroke-width="{lw}"/>
               <path d="M 0 {y2} H {x1} V {by}" fill="none" stroke-width="{lw}"/>
               <path d="M {rx} {y2} H {x2} V {by}" fill="none" stroke-width="{lw}"/>"#,
            y1 = cy - d_off,
            y2 = cy + d_off,
            x1 = cx - d_off,
            x2 = cx + d_off,
        )),

        // --- Block Elements ---
        '█' => Some(format!(
            r#"<rect x="0" y="0" width="{cell_w}" height="{cell_h}" stroke="none"/>"#
        )),
        '▀' => Some(format!(
            r#"<rect x="0" y="0" width="{cell_w}" height="{y_half}" stroke="none"/>"#,
            y_half = cell_h / 2.0
        )),
        '▄' => Some(format!(
            r#"<rect x="0" y="{y_half}" width="{cell_w}" height="{y_half}" stroke="none"/>"#,
            y_half = cell_h / 2.0
        )),
        '▌' => Some(format!(
            r#"<rect x="0" y="0" width="{x_half}" height="{cell_h}" stroke="none"/>"#,
            x_half = cell_w / 2.0
        )),
        '▐' => Some(format!(
            r#"<rect x="{x_half}" y="0" width="{x_half}" height="{cell_h}" stroke="none"/>"#,
            x_half = cell_w / 2.0
        )),

        // Fractional blocks (Lower)
        '▁' => Some(format!(
            r#"<rect x="0" y="{y}" width="{cell_w}" height="{h}" stroke="none"/>"#,
            y = cell_h - cell_h / 8.0,
            h = cell_h / 8.0
        )),
        '▂' => Some(format!(
            r#"<rect x="0" y="{y}" width="{cell_w}" height="{h}" stroke="none"/>"#,
            y = cell_h - cell_h / 4.0,
            h = cell_h / 4.0
        )),
        '▃' => Some(format!(
            r#"<rect x="0" y="{y}" width="{cell_w}" height="{h}" stroke="none"/>"#,
            y = cell_h - 3.0 * cell_h / 8.0,
            h = 3.0 * cell_h / 8.0
        )),
        '▅' => Some(format!(
            r#"<rect x="0" y="{y}" width="{cell_w}" height="{h}" stroke="none"/>"#,
            y = cell_h - 5.0 * cell_h / 8.0,
            h = 5.0 * cell_h / 8.0
        )),
        '▆' => Some(format!(
            r#"<rect x="0" y="{y}" width="{cell_w}" height="{h}" stroke="none"/>"#,
            y = cell_h - 3.0 * cell_h / 4.0,
            h = 3.0 * cell_h / 4.0
        )),
        '▇' => Some(format!(
            r#"<rect x="0" y="{y}" width="{cell_w}" height="{h}" stroke="none"/>"#,
            y = cell_h - 7.0 * cell_h / 8.0,
            h = 7.0 * cell_h / 8.0
        )),

        // Fractional blocks (Left)
        '▏' => Some(format!(
            r#"<rect x="0" y="0" width="{w}" height="{cell_h}" stroke="none"/>"#,
            w = cell_w / 8.0
        )),
        '▎' => Some(format!(
            r#"<rect x="0" y="0" width="{w}" height="{cell_h}" stroke="none"/>"#,
            w = cell_w / 4.0
        )),
        '▍' => Some(format!(
            r#"<rect x="0" y="0" width="{w}" height="{cell_h}" stroke="none"/>"#,
            w = 3.0 * cell_w / 8.0
        )),
        '▋' => Some(format!(
            r#"<rect x="0" y="0" width="{w}" height="{cell_h}" stroke="none"/>"#,
            w = 5.0 * cell_w / 8.0
        )),
        '▊' => Some(format!(
            r#"<rect x="0" y="0" width="{w}" height="{cell_h}" stroke="none"/>"#,
            w = 3.0 * cell_w / 4.0
        )),
        '▉' => Some(format!(
            r#"<rect x="0" y="0" width="{w}" height="{cell_h}" stroke="none"/>"#,
            w = 7.0 * cell_w / 8.0
        )),

        // Upper fractional
        '▔' => Some(format!(
            r#"<rect x="0" y="0" width="{cell_w}" height="{h}" stroke="none"/>"#,
            h = cell_h / 8.0
        )),

        // Right fractional
        '▕' => Some(format!(
            r#"<rect x="{x}" y="0" width="{w}" height="{cell_h}" stroke="none"/>"#,
            x = cell_w - cell_w / 8.0,
            w = cell_w / 8.0
        )),

        // Quadrants
        '▖' => Some(format!(
            r#"<rect x="0" y="{cy}" width="{cx}" height="{cy}" stroke="none"/>"#
        )),
        '▗' => Some(format!(
            r#"<rect x="{cx}" y="{cy}" width="{cx}" height="{cy}" stroke="none"/>"#
        )),
        '▘' => Some(format!(
            r#"<rect x="0" y="0" width="{cx}" height="{cy}" stroke="none"/>"#
        )),
        '▝' => Some(format!(
            r#"<rect x="{cx}" y="0" width="{cx}" height="{cy}" stroke="none"/>"#
        )),
        '▙' => Some(format!(
            r#"<rect x="0" y="0" width="{cx}" height="{cy}" stroke="none"/>
               <rect x="0" y="{cy}" width="{cell_w}" height="{cy}" stroke="none"/>"#
        )),
        '▚' => Some(format!(
            r#"<rect x="0" y="0" width="{cx}" height="{cy}" stroke="none"/>
               <rect x="{cx}" y="{cy}" width="{cx}" height="{cy}" stroke="none"/>"#
        )),
        '▛' => Some(format!(
            r#"<rect x="0" y="0" width="{cell_w}" height="{cy}" stroke="none"/>
               <rect x="0" y="{cy}" width="{cx}" height="{cy}" stroke="none"/>"#
        )),
        '▜' => Some(format!(
            r#"<rect x="0" y="0" width="{cell_w}" height="{cy}" stroke="none"/>
               <rect x="{cx}" y="{cy}" width="{cx}" height="{cy}" stroke="none"/>"#
        )),
        '▞' => Some(format!(
            r#"<rect x="{cx}" y="0" width="{cx}" height="{cy}" stroke="none"/>
               <rect x="0" y="{cy}" width="{cx}" height="{cy}" stroke="none"/>"#
        )),
        '▟' => Some(format!(
            r#"<rect x="{cx}" y="0" width="{cx}" height="{cy}" stroke="none"/>
               <rect x="0" y="{cy}" width="{cell_w}" height="{cy}" stroke="none"/>"#
        )),

        // Shades
        '░' => Some(format!(
            r#"<rect x="0" y="0" width="{cell_w}" height="{cell_h}" fill-opacity="0.25" stroke="none"/>"#
        )),
        '▒' => Some(format!(
            r#"<rect x="0" y="0" width="{cell_w}" height="{cell_h}" fill-opacity="0.5" stroke="none"/>"#
        )),
        '▓' => Some(format!(
            r#"<rect x="0" y="0" width="{cell_w}" height="{cell_h}" fill-opacity="0.75" stroke="none"/>"#
        )),

        // Braille Patterns (U+2800..=U+28FF)
        ch if is_braille(ch) => {
            let mask = (ch as u32 - 0x2800) as u8;
            if mask == 0 {
                Some(String::new())
            } else {
                let cx0 = cell_w * 0.30;
                let cx1 = cell_w * 0.70;
                let cy0 = cell_h * 0.20;
                let cy1 = cell_h * 0.40;
                let cy2 = cell_h * 0.60;
                let cy3 = cell_h * 0.80;
                let dot_r = (cell_w * 0.12).min(cell_h * 0.07).max(1.2);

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

                let mut svg = String::new();
                for (bit, cx, cy) in dot_positions {
                    if mask & bit != 0 {
                        svg.push_str(&format!(
                            r#"<circle cx="{cx:.2}" cy="{cy:.2}" r="{dot_r:.2}" stroke="none"/>"#
                        ));
                    }
                }
                Some(svg)
            }
        }

        _ => None,
    }
}

pub(super) fn render_box_drawing_shape_group(
    tspan: &TSpan,
    baseline_y: u32,
    y_animation: &Option<YAnimation>,
    total_ms: u32,
    parent_start: u32,
    parent_end: u32,
) -> Option<String> {
    let cell_w = tspan.cell_w as f32;
    let cell_h = tspan.cell_h as f32;

    // thickness scale
    let lw = (cell_w * 0.08).max(1.0);
    let hw = lw * 2.5;
    let d_off = (lw * 1.5).max(1.2);
    let r = (cell_w * 0.45).min(cell_h * 0.45);

    let mut shapes = Vec::new();
    let mut coord_idx = 0;
    for ch in tspan.text.chars() {
        if ch == '\n' || ch == '\r' {
            continue;
        }
        let shape_xml = get_box_drawing_path(ch, cell_w, cell_h, lw, hw, d_off, r)?;
        shapes.push((coord_idx, shape_xml));
        coord_idx += 1;
    }

    let is_tspan_static = is_static(tspan.start_ms, tspan.end_ms, total_ms);
    let matches_parent = tspan.start_ms <= parent_start && tspan.end_ms >= parent_end;
    let is_hidden = !is_tspan_static && !matches_parent;

    let set_str = if is_hidden {
        visibility_set(tspan.start_ms, tspan.end_ms, total_ms)
    } else {
        String::new()
    };

    let visibility_attr = if is_hidden {
        r#" visibility="hidden""#
    } else {
        ""
    };

    let mut result = String::new();
    for (i, shape_xml) in shapes {
        let cell_x = tspan.x_coords[i];
        let cell_y = baseline_y as f32 - tspan.baseline as f32;

        let anim_str = if let Some(anim) = y_animation {
            anim.to_svg_transform_animation(cell_x, tspan.baseline)
        } else {
            String::new()
        };

        let fg_hex = rgb_hex(tspan.fg);
        result.push_str(&format!(
            r#"<g transform="translate({cell_x}, {cell_y})"{visibility} fill="{fg}" stroke="{fg}">{set}{anim}{shape}</g>"#,
            cell_x = cell_x,
            cell_y = cell_y,
            visibility = visibility_attr,
            fg = fg_hex,
            set = set_str,
            anim = anim_str,
            shape = shape_xml,
        ));
    }

    Some(result)
}

pub(super) type PositionedTSpans<'a> = Vec<(u32, &'a TSpan)>;
pub(super) type BoxIntervalMap<'a> = BTreeMap<(bool, u32, u32), PositionedTSpans<'a>>;

/// Emit coalesced vector box-drawing shapes for a set of `(baseline_y, &TSpan)` items that
/// already share their enclosing visibility/transform `<g>`.
///
/// Merges abutting horizontal (`─`, `━`) and vertical (`│`, `┃`) line segments into compact
/// multi-segment `<path>` elements and groups shapes by `fg` colour. Returns the list of
/// `(baseline_y, &TSpan)` entries that did NOT have a vector path (and thus need visible
/// text fallback).
pub(super) fn write_box_shapes_inner<'a>(
    out: &mut String,
    items: &[(u32, &'a TSpan)],
) -> (PositionedTSpans<'a>, PositionedTSpans<'a>) {
    // Group vector-backed cells by fg color.
    // (h_segs: (y_line_bits, sw_bits, x0, x1), v_segs: (x_line_bits, sw_bits, y0, y1), other: (cx, cy, xml))
    struct FgShapes {
        h_segs: Vec<(u32, u32, f32, f32)>,
        v_segs: Vec<(u32, u32, f32, f32)>,
        other: Vec<(f32, f32, String)>,
    }

    let mut by_fg: BTreeMap<[u8; 3], FgShapes> = BTreeMap::new();
    let mut vector_tspans: Vec<(u32, &'a TSpan)> = Vec::new();
    let mut fallback_tspans: Vec<(u32, &'a TSpan)> = Vec::new();

    for &(baseline_y, tspan) in items {
        let cell_w = tspan.cell_w as f32;
        let cell_h = tspan.cell_h as f32;
        let lw = (cell_w * 0.08).max(1.0);
        let hw = lw * 2.5;
        let d_off = (lw * 1.5).max(1.2);
        let r = (cell_w * 0.45).min(cell_h * 0.45);
        let cell_y = baseline_y as f32 - tspan.baseline as f32;

        // First verify every non-newline char in this tspan has a vector path.
        let mut char_paths: Vec<(usize, char, Option<String>)> = Vec::new();
        let mut all_vector = true;
        let mut coord_idx = 0usize;
        for ch in tspan.text.chars() {
            if ch == '\n' || ch == '\r' {
                continue;
            }
            match ch {
                '─' | '━' | '│' | '┃' => char_paths.push((coord_idx, ch, None)),
                _ => {
                    if let Some(xml) = get_box_drawing_path(ch, cell_w, cell_h, lw, hw, d_off, r) {
                        char_paths.push((coord_idx, ch, Some(xml)));
                    } else {
                        all_vector = false;
                        break;
                    }
                }
            }
            coord_idx += 1;
        }

        if !all_vector || char_paths.is_empty() {
            fallback_tspans.push((baseline_y, tspan));
            continue;
        }

        vector_tspans.push((baseline_y, tspan));
        let entry = by_fg.entry(tspan.fg).or_insert_with(|| FgShapes {
            h_segs: Vec::new(),
            v_segs: Vec::new(),
            other: Vec::new(),
        });

        for (i, ch, xml_opt) in char_paths {
            let cell_x = tspan.x_coords[i];
            match ch {
                '─' => {
                    let y_line = cell_y + cell_h * 0.5;
                    entry
                        .h_segs
                        .push((y_line.to_bits(), lw.to_bits(), cell_x, cell_x + cell_w));
                }
                '━' => {
                    let y_line = cell_y + cell_h * 0.5;
                    entry
                        .h_segs
                        .push((y_line.to_bits(), hw.to_bits(), cell_x, cell_x + cell_w));
                }
                '│' => {
                    let x_line = cell_x + cell_w * 0.5;
                    entry
                        .v_segs
                        .push((x_line.to_bits(), lw.to_bits(), cell_y, cell_y + cell_h));
                }
                '┃' => {
                    let x_line = cell_x + cell_w * 0.5;
                    entry
                        .v_segs
                        .push((x_line.to_bits(), hw.to_bits(), cell_y, cell_y + cell_h));
                }
                _ => {
                    if let Some(xml) = xml_opt {
                        entry.other.push((cell_x, cell_y, xml));
                    }
                }
            }
        }
    }

    for (fg, mut shapes) in by_fg {
        out.push_str(r#"<g fill=""#);
        write_rgb_hex(out, fg);
        out.push_str(r#"" stroke=""#);
        write_rgb_hex(out, fg);
        out.push_str(r#"">"#);

        // Merge and emit horizontal runs grouped by stroke width.
        if !shapes.h_segs.is_empty() {
            shapes.h_segs.sort_by(|a, b| {
                a.1.cmp(&b.1)
                    .then(a.0.cmp(&b.0))
                    .then(a.2.partial_cmp(&b.2).unwrap_or(std::cmp::Ordering::Equal))
            });
            let mut by_sw: BTreeMap<u32, Vec<(f32, f32, f32)>> = BTreeMap::new();
            for (y_bits, sw_bits, x0, x1) in shapes.h_segs {
                let y = f32::from_bits(y_bits);
                let list = by_sw.entry(sw_bits).or_default();
                if let Some(last) = list.last_mut()
                    && (last.0 - y).abs() < 0.01
                    && (x0 - last.2).abs() < 0.05
                {
                    last.2 = x1;
                } else {
                    list.push((y, x0, x1));
                }
            }
            for (sw_bits, segs) in by_sw {
                let sw = f32::from_bits(sw_bits);
                out.push_str(r#"<path d=""#);
                for (i, (y, x0, x1)) in segs.into_iter().enumerate() {
                    if i > 0 {
                        out.push(' ');
                    }
                    out.push('M');
                    write_trimmed_f32_2(out, x0);
                    out.push(' ');
                    write_trimmed_f32_2(out, y);
                    out.push('H');
                    write_trimmed_f32_2(out, x1);
                }
                out.push_str(r#"" fill="none" stroke-width=""#);
                write_trimmed_f32_2(out, sw);
                out.push_str(r#"" stroke-linecap="butt"/>"#);
            }
        }

        // Merge and emit vertical runs grouped by stroke width.
        if !shapes.v_segs.is_empty() {
            shapes.v_segs.sort_by(|a, b| {
                a.1.cmp(&b.1)
                    .then(a.0.cmp(&b.0))
                    .then(a.2.partial_cmp(&b.2).unwrap_or(std::cmp::Ordering::Equal))
            });
            let mut by_sw: BTreeMap<u32, Vec<(f32, f32, f32)>> = BTreeMap::new();
            for (x_bits, sw_bits, y0, y1) in shapes.v_segs {
                let x = f32::from_bits(x_bits);
                let list = by_sw.entry(sw_bits).or_default();
                if let Some(last) = list.last_mut()
                    && (last.0 - x).abs() < 0.01
                    && (y0 - last.2).abs() < 0.05
                {
                    last.2 = y1;
                } else {
                    list.push((x, y0, y1));
                }
            }
            for (sw_bits, segs) in by_sw {
                let sw = f32::from_bits(sw_bits);
                out.push_str(r#"<path d=""#);
                for (i, (x, y0, y1)) in segs.into_iter().enumerate() {
                    if i > 0 {
                        out.push(' ');
                    }
                    out.push('M');
                    write_trimmed_f32_2(out, x);
                    out.push(' ');
                    write_trimmed_f32_2(out, y0);
                    out.push('V');
                    write_trimmed_f32_2(out, y1);
                }
                out.push_str(r#"" fill="none" stroke-width=""#);
                write_trimmed_f32_2(out, sw);
                out.push_str(r#"" stroke-linecap="butt"/>"#);
            }
        }

        for (cx, cy, xml) in shapes.other {
            out.push_str(r#"<g transform="translate("#);
            write_trimmed_f32_2(out, cx);
            out.push(',');
            write_trimmed_f32_2(out, cy);
            out.push_str(r#")">"#);
            out.push_str(&xml);
            out.push_str("</g>");
        }

        out.push_str("</g>");
    }

    (vector_tspans, fallback_tspans)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn write_coalesced_box_group(
    out: &mut String,
    items: &[(u32, &TSpan)],
    is_st: bool,
    start_ms: u32,
    end_ms: u32,
    total_ms: u32,
    color_classes: &HashMap<[u8; 3], String>,
    default_letter_spacing: f32,
    default_fg: Option<[u8; 3]>,
) {
    if !is_st {
        out.push_str(r#"<g class="h">"#);
        write_visibility_set(out, start_ms, end_ms, total_ms);
    }

    let (vector_tspans, fallback_tspans) = write_box_shapes_inner(out, items);

    // Emit compact transparent copy-paste text grouped by row `y` for vector-backed box chars.
    if !vector_tspans.is_empty() {
        let mut by_y: BTreeMap<u32, Vec<&TSpan>> = BTreeMap::new();
        for (y, t) in vector_tspans {
            by_y.entry(y).or_default().push(t);
        }
        for (y, mut tspans) in by_y {
            tspans.sort_by(|a, b| {
                a.x_coords[0]
                    .partial_cmp(&b.x_coords[0])
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            let _ = write!(out, r#"<text y="{y}" fill-opacity="0"><tspan x=""#);
            let mut first = true;
            for t in &tspans {
                for &x in &t.x_coords {
                    if !first {
                        out.push(' ');
                    }
                    first = false;
                    write_trimmed_f32_2(out, x);
                }
            }
            out.push_str(r#"">"#);
            for t in &tspans {
                write_escape_text(out, &t.text);
            }
            out.push_str("</tspan></text>");
        }
    }

    // Fallback visible text for any box-drawing chars without vector paths.
    for (y, tspan) in fallback_tspans {
        let _ = write!(out, r#"<text y="{y}">"#);
        tspan.write_svg(
            out,
            color_classes,
            start_ms,
            end_ms,
            total_ms,
            default_letter_spacing,
            default_fg,
            false,
        );
        out.push_str("</text>");
    }

    if !is_st {
        out.push_str("</g>");
    }
}

pub(super) fn write_scrolling_text_element_coalesced(
    out: &mut String,
    te: &TextElement,
    color_classes: &HashMap<[u8; 3], String>,
    total_ms: u32,
    default_letter_spacing: f32,
    default_fg: Option<[u8; 3]>,
) {
    let Some(ref anim) = te.y_animation else {
        te.write_svg(
            out,
            color_classes,
            total_ms,
            default_letter_spacing,
            default_fg,
        );
        return;
    };

    let is_el_static = is_static(te.start_ms, te.end_ms, total_ms);
    let mut non_box: Vec<&TSpan> = Vec::new();
    let mut box_by_interval: BoxIntervalMap<'_> = BTreeMap::new();

    for t in &te.tspans {
        if t.is_box {
            let matches_parent = t.start_ms <= te.start_ms && t.end_ms >= te.end_ms;
            let st = matches_parent || is_static(t.start_ms, t.end_ms, total_ms);
            let key = if st {
                (true, te.start_ms, te.end_ms)
            } else {
                (false, t.start_ms, t.end_ms)
            };
            box_by_interval.entry(key).or_default().push((te.y, t));
        } else {
            non_box.push(t);
        }
    }

    if !is_el_static {
        out.push_str(r#"<g class="h">"#);
        write_visibility_set(out, te.start_ms, te.end_ms, total_ms);
    }

    // Emit all non-box tspans on this scrolling row with a single `<animate attributeName="y"/>`.
    if !non_box.is_empty() {
        let _ = write!(out, r#"<text y="{}">"#, te.y);
        anim.write_svg(out);
        for t in non_box {
            t.write_svg(
                out,
                color_classes,
                te.start_ms,
                te.end_ms,
                total_ms,
                default_letter_spacing,
                default_fg,
                false,
            );
        }
        out.push_str("</text>");
    }

    // Emit all vector box shapes on this scrolling row inside ONE relative `<animateTransform>`.
    if !box_by_interval.is_empty() {
        let base_y = te.y as i64;
        out.push_str(r#"<g><animateTransform attributeName="transform" type="translate" calcMode="discrete" values=""#);
        for (i, &(seg_y, _)) in anim.segments.iter().enumerate() {
            if i > 0 {
                out.push(';');
            }
            let _ = write!(out, "0,{}", seg_y as i64 - base_y);
        }
        out.push_str(r#"" keyTimes=""#);
        let dur_f = anim.dur_ms as f32;
        for (i, &(_, start)) in anim.segments.iter().enumerate() {
            if i > 0 {
                out.push(';');
            }
            write_key_time(out, (start - anim.begin_ms) as f32 / dur_f);
        }
        out.push_str(r#"" dur=""#);
        write_time(out, anim.dur_ms);
        out.push_str(r#"" begin=""#);
        write_begin(out, anim.begin_ms);
        out.push_str(r#"" fill="freeze"/>"#);

        let mut all_vector: Vec<(bool, u32, u32, Vec<&TSpan>)> = Vec::new();
        let mut all_fallback: Vec<&TSpan> = Vec::new();

        for ((is_st, s_ms, e_ms), items) in box_by_interval {
            if !is_st {
                out.push_str(r#"<g class="h">"#);
                write_visibility_set(out, s_ms, e_ms, total_ms);
            }
            let (vec_ts, fb_ts) = write_box_shapes_inner(out, &items);
            if !is_st {
                out.push_str("</g>");
            }
            if !vec_ts.is_empty() {
                all_vector.push((
                    is_st,
                    s_ms,
                    e_ms,
                    vec_ts.into_iter().map(|(_, t)| t).collect(),
                ));
            }
            for (_, t) in fb_ts {
                all_fallback.push(t);
            }
        }
        out.push_str("</g>");

        // Transparent copy-paste text for scrolling vector-backed box chars.
        if !all_vector.is_empty() {
            let _ = write!(out, r#"<text y="{}" fill-opacity="0">"#, te.y);
            anim.write_svg(out);
            for (is_st, s_ms, e_ms, mut tspans) in all_vector {
                tspans.sort_by(|a, b| {
                    a.x_coords[0]
                        .partial_cmp(&b.x_coords[0])
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
                out.push_str(r#"<tspan x=""#);
                let mut first = true;
                for t in &tspans {
                    for &x in &t.x_coords {
                        if !first {
                            out.push(' ');
                        }
                        first = false;
                        write_trimmed_f32_2(out, x);
                    }
                }
                if !is_st {
                    out.push_str(r#"" class="h">"#);
                    write_visibility_set(out, s_ms, e_ms, total_ms);
                } else {
                    out.push_str(r#"">"#);
                }
                for t in &tspans {
                    write_escape_text(out, &t.text);
                }
                out.push_str("</tspan>");
            }
            out.push_str("</text>");
        }

        if !all_fallback.is_empty() {
            let _ = write!(out, r#"<text y="{}">"#, te.y);
            anim.write_svg(out);
            for t in all_fallback {
                t.write_svg(
                    out,
                    color_classes,
                    te.start_ms,
                    te.end_ms,
                    total_ms,
                    default_letter_spacing,
                    default_fg,
                    false,
                );
            }
            out.push_str("</text>");
        }
    }

    if !is_el_static {
        out.push_str("</g>");
    }
}
