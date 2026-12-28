use std::collections::HashMap;

use super::{
    serialize::{escape_attr, escape_text},
    *,
};
use crate::{
    FrameStyle,
    recording::{CellSnap, Frame},
};

fn synth_recording() -> Recording {
    let blank = CellSnap::blank([255, 255, 255], [0, 0, 0]);
    let mut cells = vec![blank.clone(); 8];
    cells[0] = CellSnap {
        text: "h".into(),
        fg: [255, 255, 255],
        bg: [0, 0, 0],
        flags: 0,
    };
    cells[1] = CellSnap {
        text: "i".into(),
        fg: [255, 255, 255],
        bg: [0, 0, 0],
        flags: 0,
    };
    Recording {
        cols: 4,
        rows: 2,
        framerate: 10,
        cell_width_px: 8,
        cell_height_px: 16,
        // Plausible metrics for JetBrains Mono at the SVG default font_size
        // of 16px: bbox_h ≈ 19px, ascent ≈ 15px.
        font_size_px: 16.0,
        char_height_px: 19,
        ascent_px: 15,
        letter_spacing: 1.0,
        frame_style: FrameStyle {
            padding_px: 4,
            ..FrameStyle::default()
        },
        render_settings: None,
        images: Vec::new(),
        child_exit_status: None,
        wait_timeouts: 0,
        frames: vec![Frame::Key {
            t_ms: 0,
            cols: None,
            rows: None,
            cursor: Some((2, 0)),
            default_fg: [255, 255, 255],
            default_bg: [0, 0, 0],
            cursor_color: None,
            cursor_accent: None,
            mouse_cursor: None,
            title: None,
            image_placements: Vec::new(),
            cells,
        }],
    }
}

#[test]
fn renders_well_formed_svg() {
    let rec = synth_recording();
    let svg = render_svg_to_string(&rec, &SvgOptions::default()).unwrap();
    assert!(svg.starts_with("<?xml"));
    assert!(svg.contains("<svg"));
    assert!(svg.ends_with("</svg>\n"));
    // Text content present (now includes trailing newline).
    assert!(svg.contains(">h\n<") || svg.contains(">hi\n<"));
    // Master timer.
    assert!(svg.contains(r#"id="t""#));
}

#[test]
fn explicit_canvas_size_controls_svg_dimensions() {
    let mut rec = synth_recording();
    rec.frame_style.canvas_width_px = Some(1200);
    rec.frame_style.canvas_height_px = Some(600);
    let svg = render_svg_to_string(&rec, &SvgOptions::default()).unwrap();
    assert!(svg.contains(
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1200 600" width="1200" height="600""#
    ));
    assert!(svg.contains(r#"<rect width="1200" height="600""#));
}

#[test]
fn escapes_xml_special_chars() {
    assert_eq!(escape_text("<&>"), "&lt;&amp;&gt;");
    assert_eq!(escape_attr("\"<&>'"), "&quot;&lt;&amp;&gt;&apos;");
}

#[test]
fn test_render_svg_and_svgz() {
    let rec = synth_recording();
    let temp_dir = std::env::temp_dir();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis();
    let svg_path = temp_dir.join(format!("evp_test_{}.svg", stamp));
    let svgz_path = temp_dir.join(format!("evp_test_{}.svgz", stamp));

    render_svg(&rec, &SvgOptions::default(), &svg_path).unwrap();
    render_svg(&rec, &SvgOptions::default(), &svgz_path).unwrap();

    assert!(svg_path.exists());
    assert!(svgz_path.exists());

    let svg_bytes = std::fs::read(&svg_path).unwrap();
    let svgz_bytes = std::fs::read(&svgz_path).unwrap();

    // Gzipped data has 0x1f 0x8b magic number at start.
    assert!(svgz_bytes.len() < svg_bytes.len());
    assert_eq!(svgz_bytes[0], 0x1f);
    assert_eq!(svgz_bytes[1], 0x8b);

    std::fs::remove_file(svg_path).ok();
    std::fs::remove_file(svgz_path).ok();
}

#[test]
fn test_font_subset_on_checked_in_cjk_subset() {
    let mut rec = synth_recording();
    // Insert a CJK character to trigger the Noto Sans Mono CJK JP fallback font.
    if let Frame::Key { cells, .. } = &mut rec.frames[0] {
        cells[2] = CellSnap {
            text: "あ".into(),
            fg: [255, 255, 255],
            bg: [0, 0, 0],
            flags: 0,
        };
    }

    let result = render_svg_to_string(&rec, &SvgOptions::default());
    assert!(
        result.is_ok(),
        "Rendering SVG with CJK characters should succeed via the checked-in subset"
    );
    let svg = result.unwrap();
    assert!(svg.contains("font-family: 'Noto Sans Mono CJK JP'"));
    assert!(svg.contains("url(data:font/woff2;base64,"));
    assert!(!svg.contains(
        "Font subsetting failed for 'Noto Sans Mono CJK JP'; embedding the full font data in this SVG."
    ));
}

#[test]
fn test_noto_emoji_is_embedded_when_used() {
    let mut rec = synth_recording();
    if let Frame::Key { cells, .. } = &mut rec.frames[0] {
        cells[2] = CellSnap {
            text: "🚀".into(),
            fg: [255, 255, 255],
            bg: [0, 0, 0],
            flags: 0,
        };
    }

    let svg = render_svg_to_string(&rec, &SvgOptions::default()).unwrap();
    assert!(svg.contains("font-family: 'Noto Emoji'"));
}

#[test]
fn late_non_static_text_keeps_exact_end_time() {
    let te = TextElement {
        y: 20,
        y_animation: None,
        start_ms: 600,
        end_ms: 950,
        tspans: vec![TSpan {
            x_coords: vec![10.0],
            text: "loop".to_string(),
            fg: [255, 255, 255],
            bold: false,
            italic: false,
            underline: false,
            strikethrough: false,
            is_box: false,
            scale_y: 1.0,
            cell_center_y_offset: 0.0,
            char_center_y_offset: 0.0,
            cell_w: 10,
            cell_h: 20,
            baseline: 15,
            letter_spacing: 0.0,
            start_ms: 600,
            end_ms: 950,
            style_animations: Vec::new(),
            style_history: Vec::new(),
        }],
    };

    let svg = te.to_svg_string(&HashMap::new(), 1000, 0.0, None);
    assert!(svg.contains(r#"begin="t.begin+0.6" end="t.begin+0.95""#));
}

#[test]
fn test_no_system_fonts_validation() {
    let mut rec = synth_recording();
    let opts = SvgOptions {
        no_system_fonts: true,
        ..SvgOptions::default()
    };
    let result = render_svg_to_string(&rec, &opts);
    assert!(result.is_ok());
    let svg = result.unwrap();
    assert!(!svg.contains("ui-monospace"));
    assert!(!svg.contains("Menlo"));

    if let Frame::Key { cells, .. } = &mut rec.frames[0] {
        cells[2] = CellSnap {
            text: "\u{10FFFF}".into(),
            fg: [255, 255, 255],
            bg: [0, 0, 0],
            flags: 0,
        };
    }
    let result_failed = render_svg_to_string(&rec, &opts);
    assert!(result_failed.is_err());
    let err_msg = result_failed.unwrap_err().to_string();
    assert!(err_msg.contains("Glyph not found in embedded fonts for character"));
}

#[test]
fn test_box_drawing_svg_rendering() {
    let mut te = TextElement {
        y: 20,
        y_animation: None,
        start_ms: 0,
        end_ms: 1000,
        tspans: vec![
            TSpan {
                x_coords: vec![100.0],
                text: "╭".to_string(),
                fg: [255, 255, 255],
                bold: false,
                italic: false,
                underline: false,
                strikethrough: false,
                is_box: true,
                scale_y: 1.0,
                cell_center_y_offset: 0.0,
                char_center_y_offset: 0.0,
                cell_w: 10,
                cell_h: 20,
                baseline: 15,
                letter_spacing: 0.0,
                start_ms: 0,
                end_ms: 1000,
                style_animations: Vec::new(),
                style_history: Vec::new(),
            },
            TSpan {
                x_coords: vec![110.0],
                text: "─".to_string(),
                fg: [255, 255, 255],
                bold: false,
                italic: false,
                underline: false,
                strikethrough: false,
                is_box: true,
                scale_y: 1.0,
                cell_center_y_offset: 0.0,
                char_center_y_offset: 0.0,
                cell_w: 10,
                cell_h: 20,
                baseline: 15,
                letter_spacing: 0.0,
                start_ms: 0,
                end_ms: 1000,
                style_animations: Vec::new(),
                style_history: Vec::new(),
            },
            TSpan {
                x_coords: vec![120.0],
                text: "╮".to_string(),
                fg: [255, 255, 255],
                bold: false,
                italic: false,
                underline: false,
                strikethrough: false,
                is_box: true,
                scale_y: 1.0,
                cell_center_y_offset: 0.0,
                char_center_y_offset: 0.0,
                cell_w: 10,
                cell_h: 20,
                baseline: 15,
                letter_spacing: 0.0,
                start_ms: 0,
                end_ms: 1000,
                style_animations: Vec::new(),
                style_history: Vec::new(),
            },
        ],
    };

    // First, verify that optimize_tspans does NOT merge box drawing characters
    optimize_tspans(std::slice::from_mut(&mut te));
    assert_eq!(te.tspans.len(), 3);
    assert_eq!(te.tspans[0].text, "╭");
    assert_eq!(te.tspans[1].text, "─");
    assert_eq!(te.tspans[2].text, "╮");

    // Next, render to SVG string and inspect it
    let svg = te.to_svg_string(&HashMap::new(), 1000, 0.0, None);

    // The SVG should contain three individual text tags, each with textLength="10" and style="fill-opacity: 0"
    assert!(
        svg.contains(r#"x="100" y="20""#)
            && svg.contains(r#"textLength="10""#)
            && svg.contains(r#"style="fill-opacity: 0""#),
        "SVG does not contain correct transparent text tag for col 0: {}",
        svg
    );
    assert!(
        svg.contains(r#"x="110" y="20""#)
            && svg.contains(r#"textLength="10""#)
            && svg.contains(r#"style="fill-opacity: 0""#),
        "SVG does not contain correct transparent text tag for col 1: {}",
        svg
    );
    assert!(
        svg.contains(r#"x="120" y="20""#)
            && svg.contains(r#"textLength="10""#)
            && svg.contains(r#"style="fill-opacity: 0""#),
        "SVG does not contain correct transparent text tag for col 2: {}",
        svg
    );

    // The SVG should also contain the vector shape groups translated to the cell coordinates
    assert!(
        svg.contains(r#"<g transform="translate(100, 5)""#)
            && svg.contains("stroke-linejoin=\"round\""),
        "SVG does not contain vector shapes for col 0: {}",
        svg
    );
    assert!(
        svg.contains(r#"<g transform="translate(110, 5)""#)
            && svg.contains("stroke-linecap=\"butt\""),
        "SVG does not contain vector shapes for col 1: {}",
        svg
    );
    assert!(
        svg.contains(r#"<g transform="translate(120, 5)""#)
            && svg.contains("stroke-linejoin=\"round\""),
        "SVG does not contain vector shapes for col 2: {}",
        svg
    );
}

#[test]
fn test_optimize_tspans() {
    let mut te = TextElement {
        y: 20,
        y_animation: None,
        start_ms: 0,
        end_ms: 1000,
        tspans: vec![
            TSpan {
                x_coords: vec![10.0],
                text: "a".to_string(),
                fg: [255, 0, 0],
                bold: false,
                italic: false,
                underline: false,
                strikethrough: false,
                is_box: false,
                scale_y: 1.0,
                cell_center_y_offset: 0.0,
                char_center_y_offset: 0.0,
                cell_w: 10,
                cell_h: 20,
                baseline: 15,
                letter_spacing: 0.0,
                start_ms: 0,
                end_ms: 1000,
                style_animations: Vec::new(),
                style_history: Vec::new(),
            },
            TSpan {
                x_coords: vec![20.0],
                text: "b".to_string(),
                fg: [255, 0, 0],
                bold: false,
                italic: false,
                underline: false,
                strikethrough: false,
                is_box: false,
                scale_y: 1.0,
                cell_center_y_offset: 0.0,
                char_center_y_offset: 0.0,
                cell_w: 10,
                cell_h: 20,
                baseline: 15,
                letter_spacing: 0.0,
                start_ms: 0,
                end_ms: 1000,
                style_animations: Vec::new(),
                style_history: Vec::new(),
            },
        ],
    };
    optimize_tspans(std::slice::from_mut(&mut te));
    assert_eq!(te.tspans.len(), 1);
    assert_eq!(te.tspans[0].text, "ab");
    assert_eq!(te.tspans[0].x_coords, vec![10.0, 20.0]);
}

#[test]
fn test_optimize_tspans_temporal_merge() {
    let mut te = TextElement {
        y: 20,
        y_animation: None,
        start_ms: 0,
        end_ms: 200,
        tspans: vec![
            TSpan {
                x_coords: vec![10.0],
                text: "a".to_string(),
                fg: [255, 0, 0],
                bold: false,
                italic: false,
                underline: false,
                strikethrough: false,
                is_box: false,
                scale_y: 1.0,
                cell_center_y_offset: 0.0,
                char_center_y_offset: 0.0,
                cell_w: 10,
                cell_h: 20,
                baseline: 15,
                letter_spacing: 0.0,
                start_ms: 0,
                end_ms: 100,
                style_animations: Vec::new(),
                style_history: Vec::new(),
            },
            TSpan {
                x_coords: vec![10.0],
                text: "a".to_string(),
                fg: [0, 255, 0],
                bold: false,
                italic: false,
                underline: false,
                strikethrough: false,
                is_box: false,
                scale_y: 1.0,
                cell_center_y_offset: 0.0,
                char_center_y_offset: 0.0,
                cell_w: 10,
                cell_h: 20,
                baseline: 15,
                letter_spacing: 0.0,
                start_ms: 100,
                end_ms: 200,
                style_animations: Vec::new(),
                style_history: Vec::new(),
            },
        ],
    };
    optimize_tspans(std::slice::from_mut(&mut te));
    assert_eq!(te.tspans.len(), 1);
    assert_eq!(te.tspans[0].text, "a");
    assert_eq!(te.tspans[0].x_coords, vec![10.0]);
    assert_eq!(te.tspans[0].style_animations.len(), 1);
    let anim = &te.tspans[0].style_animations[0];
    assert_eq!(anim.begin_ms, 0);
    assert_eq!(anim.dur_ms, 200);
    match &anim.property {
        AnimatedProperty::Fg(kf) => {
            assert_eq!(kf, &vec![(0, [255, 0, 0]), (100, [0, 255, 0])]);
        }
        _ => panic!("Expected Fg animation"),
    }
}

#[test]
fn test_optimize_tspans_dont_merge_style_history_horizontally() {
    let mut te = TextElement {
        y: 20,
        y_animation: None,
        start_ms: 20,
        end_ms: 200,
        tspans: vec![
            TSpan {
                x_coords: vec![20.0],
                text: "-".to_string(),
                fg: [255, 255, 255],
                bold: false,
                italic: false,
                underline: false,
                strikethrough: false,
                is_box: false,
                scale_y: 1.0,
                cell_center_y_offset: 0.0,
                char_center_y_offset: 0.0,
                cell_w: 10,
                cell_h: 20,
                baseline: 15,
                letter_spacing: 0.0,
                start_ms: 20,
                end_ms: 200,
                style_animations: Vec::new(),
                style_history: vec![
                    StyleKeyframe {
                        start_ms: 20,
                        fg: [255, 255, 255],
                        bold: false,
                        italic: false,
                        underline: false,
                        strikethrough: false,
                    },
                    StyleKeyframe {
                        start_ms: 100,
                        fg: [255, 255, 255],
                        bold: true,
                        italic: false,
                        underline: true,
                        strikethrough: false,
                    },
                ],
            },
            TSpan {
                x_coords: vec![30.0],
                text: "b".to_string(),
                fg: [255, 255, 255],
                bold: false,
                italic: false,
                underline: false,
                strikethrough: false,
                is_box: false,
                scale_y: 1.0,
                cell_center_y_offset: 0.0,
                char_center_y_offset: 0.0,
                cell_w: 10,
                cell_h: 20,
                baseline: 15,
                letter_spacing: 0.0,
                start_ms: 20,
                end_ms: 200,
                style_animations: Vec::new(),
                style_history: Vec::new(),
            },
        ],
    };
    optimize_tspans(std::slice::from_mut(&mut te));
    // Under the corrected logic, they should not be horizontally merged.
    assert_eq!(te.tspans.len(), 2);
    assert_eq!(te.tspans[0].text, "-");
    assert_eq!(te.tspans[1].text, "b");
}

#[test]
fn test_optimize_tspans_skips_surrogate_pairs() {
    let mut te = TextElement {
        y: 20,
        y_animation: None,
        start_ms: 0,
        end_ms: 1000,
        tspans: vec![
            TSpan {
                x_coords: vec![10.0],
                text: "🯁".to_string(),
                fg: [255, 0, 0],
                bold: false,
                italic: false,
                underline: false,
                strikethrough: false,
                is_box: false,
                scale_y: 1.0,
                cell_center_y_offset: 0.0,
                char_center_y_offset: 0.0,
                cell_w: 10,
                cell_h: 20,
                baseline: 15,
                letter_spacing: 0.0,
                start_ms: 0,
                end_ms: 1000,
                style_animations: Vec::new(),
                style_history: Vec::new(),
            },
            TSpan {
                x_coords: vec![20.0],
                text: "🯂".to_string(),
                fg: [255, 0, 0],
                bold: false,
                italic: false,
                underline: false,
                strikethrough: false,
                is_box: false,
                scale_y: 1.0,
                cell_center_y_offset: 0.0,
                char_center_y_offset: 0.0,
                cell_w: 10,
                cell_h: 20,
                baseline: 15,
                letter_spacing: 0.0,
                start_ms: 0,
                end_ms: 1000,
                style_animations: Vec::new(),
                style_history: Vec::new(),
            },
        ],
    };
    optimize_tspans(std::slice::from_mut(&mut te));
    // Should not be merged because they contain surrogate pairs (code points > 0xFFFF)
    assert_eq!(te.tspans.len(), 2);
    assert_eq!(te.tspans[0].text, "🯁");
    assert_eq!(te.tspans[1].text, "🯂");
}

#[test]
fn test_optimize_bg_rects() {
    let mut rects = vec![
        BgRect {
            x: 10,
            y: 20,
            w: 10,
            h: 20,
            fill: [255, 0, 0],
            start_ms: 0,
            end_ms: 1000,
            clip_path: None,
            y_animation: None,
        },
        BgRect {
            x: 20,
            y: 20,
            w: 10,
            h: 20,
            fill: [255, 0, 0],
            start_ms: 0,
            end_ms: 1000,
            clip_path: None,
            y_animation: None,
        },
    ];
    optimize_bg_rects(&mut rects);
    assert_eq!(rects.len(), 1);
    assert_eq!(rects[0].x, 10);
    assert_eq!(rects[0].w, 20);
}

#[test]
fn test_optimize_bg_rect_scroll() {
    let mut rects = vec![
        BgRect {
            x: 10,
            y: 20,
            w: 10,
            h: 20,
            fill: [255, 0, 0],
            start_ms: 0,
            end_ms: 500,
            clip_path: None,
            y_animation: None,
        },
        BgRect {
            x: 10,
            y: 40,
            w: 10,
            h: 20,
            fill: [255, 0, 0],
            start_ms: 500,
            end_ms: 1000,
            clip_path: None,
            y_animation: None,
        },
    ];
    optimize_bg_rect_scroll(&mut rects);
    assert_eq!(rects.len(), 1);
    assert_eq!(rects[0].start_ms, 0);
    assert_eq!(rects[0].end_ms, 1000);
    let anim = rects[0].y_animation.as_ref().unwrap();
    assert_eq!(anim.begin_ms, 0);
    assert_eq!(anim.dur_ms, 1000);
    assert_eq!(anim.segments, vec![(20, 0), (40, 500)]);
}

#[test]
fn test_optimize_rows() {
    let mut te_list = vec![
        TextElement {
            y: 20,
            y_animation: None,
            start_ms: 0,
            end_ms: 500,
            tspans: vec![TSpan {
                x_coords: vec![10.0],
                text: "hello".to_string(),
                fg: [255, 0, 0],
                bold: false,
                italic: false,
                underline: false,
                strikethrough: false,
                is_box: false,
                scale_y: 1.0,
                cell_center_y_offset: 0.0,
                char_center_y_offset: 0.0,
                cell_w: 10,
                cell_h: 20,
                baseline: 15,
                letter_spacing: 0.0,
                start_ms: 0,
                end_ms: 500,
                style_animations: Vec::new(),
                style_history: Vec::new(),
            }],
        },
        TextElement {
            y: 40,
            y_animation: None,
            start_ms: 500,
            end_ms: 1000,
            tspans: vec![TSpan {
                x_coords: vec![10.0],
                text: "hello".to_string(),
                fg: [255, 0, 0],
                bold: false,
                italic: false,
                underline: false,
                strikethrough: false,
                is_box: false,
                scale_y: 1.0,
                cell_center_y_offset: 0.0,
                char_center_y_offset: 0.0,
                cell_w: 10,
                cell_h: 20,
                baseline: 15,
                letter_spacing: 0.0,
                start_ms: 500,
                end_ms: 1000,
                style_animations: Vec::new(),
                style_history: Vec::new(),
            }],
        },
    ];
    optimize_rows(&mut te_list);
    assert_eq!(te_list.len(), 1);
    assert_eq!(te_list[0].start_ms, 0);
    assert_eq!(te_list[0].end_ms, 1000);
    let anim = te_list[0].y_animation.as_ref().unwrap();
    assert_eq!(anim.begin_ms, 0);
    assert_eq!(anim.dur_ms, 1000);
    assert_eq!(anim.segments, vec![(20, 0), (40, 500)]);
}

#[test]
fn test_group_text_elements_by_row_and_time() {
    let mut elements = vec![
        TextElement {
            y: 20,
            y_animation: None,
            start_ms: 100,
            end_ms: 200,
            tspans: vec![TSpan {
                x_coords: vec![10.0],
                text: "a".to_string(),
                fg: [255, 0, 0],
                bold: false,
                italic: false,
                underline: false,
                strikethrough: false,
                is_box: false,
                scale_y: 1.0,
                cell_center_y_offset: 0.0,
                char_center_y_offset: 0.0,
                cell_w: 10,
                cell_h: 20,
                baseline: 15,
                letter_spacing: 0.0,
                start_ms: 100,
                end_ms: 200,
                style_animations: Vec::new(),
                style_history: Vec::new(),
            }],
        },
        TextElement {
            y: 20,
            y_animation: None,
            start_ms: 100,
            end_ms: 200,
            tspans: vec![TSpan {
                x_coords: vec![20.0],
                text: "b".to_string(),
                fg: [255, 0, 0],
                bold: false,
                italic: false,
                underline: false,
                strikethrough: false,
                is_box: false,
                scale_y: 1.0,
                cell_center_y_offset: 0.0,
                char_center_y_offset: 0.0,
                cell_w: 10,
                cell_h: 20,
                baseline: 15,
                letter_spacing: 0.0,
                start_ms: 100,
                end_ms: 200,
                style_animations: Vec::new(),
                style_history: Vec::new(),
            }],
        },
        TextElement {
            y: 40,
            y_animation: None,
            start_ms: 100,
            end_ms: 200,
            tspans: vec![TSpan {
                x_coords: vec![10.0],
                text: "c".to_string(),
                fg: [255, 0, 0],
                bold: false,
                italic: false,
                underline: false,
                strikethrough: false,
                is_box: false,
                scale_y: 1.0,
                cell_center_y_offset: 0.0,
                char_center_y_offset: 0.0,
                cell_w: 10,
                cell_h: 20,
                baseline: 15,
                letter_spacing: 0.0,
                start_ms: 100,
                end_ms: 200,
                style_animations: Vec::new(),
                style_history: Vec::new(),
            }],
        },
    ];

    group_text_elements_by_row_and_time(&mut elements);
    assert_eq!(elements.len(), 2);

    // Element at y=20 (a and b should be merged)
    assert_eq!(elements[0].y, 20);
    assert_eq!(elements[0].start_ms, 100);
    assert_eq!(elements[0].end_ms, 200);
    assert_eq!(elements[0].tspans.len(), 2);
    assert_eq!(elements[0].tspans[0].text, "a");
    assert_eq!(elements[0].tspans[1].text, "b");

    // Element at y=40 (c should remain separate)
    assert_eq!(elements[1].y, 40);
    assert_eq!(elements[1].tspans.len(), 1);
    assert_eq!(elements[1].tspans[0].text, "c");
}

#[test]
fn test_group_text_elements_final() {
    let mut elements = vec![
        TextElement {
            y: 20,
            y_animation: None,
            start_ms: 100,
            end_ms: 200,
            tspans: vec![TSpan {
                x_coords: vec![10.0],
                text: "a".to_string(),
                fg: [255, 0, 0],
                bold: false,
                italic: false,
                underline: false,
                strikethrough: false,
                is_box: false,
                scale_y: 1.0,
                cell_center_y_offset: 0.0,
                char_center_y_offset: 0.0,
                cell_w: 10,
                cell_h: 20,
                baseline: 15,
                letter_spacing: 0.0,
                start_ms: 100,
                end_ms: 200,
                style_animations: Vec::new(),
                style_history: Vec::new(),
            }],
        },
        TextElement {
            y: 20,
            y_animation: None,
            start_ms: 300,
            end_ms: 400,
            tspans: vec![TSpan {
                x_coords: vec![20.0],
                text: "b".to_string(),
                fg: [255, 0, 0],
                bold: false,
                italic: false,
                underline: false,
                strikethrough: false,
                is_box: false,
                scale_y: 1.0,
                cell_center_y_offset: 0.0,
                char_center_y_offset: 0.0,
                cell_w: 10,
                cell_h: 20,
                baseline: 15,
                letter_spacing: 0.0,
                start_ms: 300,
                end_ms: 400,
                style_animations: Vec::new(),
                style_history: Vec::new(),
            }],
        },
    ];

    group_text_elements_final(&mut elements);
    assert_eq!(elements.len(), 1);
    assert_eq!(elements[0].y, 20);
    assert_eq!(elements[0].start_ms, 100);
    assert_eq!(elements[0].end_ms, 400);
    assert_eq!(elements[0].tspans.len(), 2);
    assert_eq!(elements[0].tspans[0].text, "a");
    assert_eq!(elements[0].tspans[1].text, "b");
}

#[test]
fn test_append_newlines_to_final_tspans() {
    let mut te = TextElement {
        y: 20,
        y_animation: None,
        start_ms: 0,
        end_ms: 200,
        tspans: vec![
            TSpan {
                x_coords: vec![10.0],
                text: "hello".to_string(),
                fg: [255, 0, 0],
                bold: false,
                italic: false,
                underline: false,
                strikethrough: false,
                is_box: false,
                scale_y: 1.0,
                cell_center_y_offset: 0.0,
                char_center_y_offset: 0.0,
                cell_w: 10,
                cell_h: 20,
                baseline: 15,
                letter_spacing: 0.0,
                start_ms: 0,
                end_ms: 100,
                style_animations: Vec::new(),
                style_history: Vec::new(),
            },
            TSpan {
                x_coords: vec![10.0],
                text: "hello".to_string(),
                fg: [0, 255, 0],
                bold: false,
                italic: false,
                underline: false,
                strikethrough: false,
                is_box: false,
                scale_y: 1.0,
                cell_center_y_offset: 0.0,
                char_center_y_offset: 0.0,
                cell_w: 10,
                cell_h: 20,
                baseline: 15,
                letter_spacing: 0.0,
                start_ms: 100,
                end_ms: 200,
                style_animations: Vec::new(),
                style_history: Vec::new(),
            },
            TSpan {
                x_coords: vec![20.0],
                text: "world".to_string(),
                fg: [0, 255, 0],
                bold: false,
                italic: false,
                underline: false,
                strikethrough: false,
                is_box: false,
                scale_y: 1.0,
                cell_center_y_offset: 0.0,
                char_center_y_offset: 0.0,
                cell_w: 10,
                cell_h: 20,
                baseline: 15,
                letter_spacing: 0.0,
                start_ms: 100,
                end_ms: 200,
                style_animations: Vec::new(),
                style_history: Vec::new(),
            },
        ],
    };

    // Sort them just like they would be in render_from_frames
    te.tspans.sort_by(|a, b| {
        a.x_coords[0]
            .partial_cmp(&b.x_coords[0])
            .unwrap_or(std::cmp::Ordering::Equal)
            .then(a.start_ms.cmp(&b.start_ms))
    });

    append_newlines_to_final_tspans(std::slice::from_mut(&mut te));

    assert_eq!(te.tspans[0].text, "hello\n");
    assert_eq!(te.tspans[1].text, "hello");
    assert_eq!(te.tspans[2].text, "world\n");
}

#[test]
fn svg_interval_grouping_box_coalescing_and_hoisted_clip_invariants() {
    let cols = 12u16;
    let rows = 4u16;
    let fg = [205, 214, 244];
    let bg = [30, 30, 46];
    let hl = [69, 71, 90];

    let mut f0 = vec![CellSnap::blank(fg, bg); (cols * rows) as usize];
    // Frame 0: blank prompt.
    f0[0] = CellSnap {
        text: ">".into(),
        fg,
        bg,
        flags: 0,
    };

    // Frame 1 (t=100..200): box border + two colored background rows sharing identical interval.
    let mut f1 = f0.clone();
    for (c, ch) in "╭────╮".chars().enumerate() {
        f1[cols as usize + c] = CellSnap {
            text: ch.to_string(),
            fg,
            bg,
            flags: 0,
        };
    }
    for c in 0..4 {
        f1[2 * cols as usize + c] = CellSnap {
            text: ((b'A' + c as u8) as char).to_string(),
            fg,
            bg: hl,
            flags: 0,
        };
        f1[3 * cols as usize + c] = CellSnap {
            text: ((b'1' + c as u8) as char).to_string(),
            fg,
            bg: hl,
            flags: 0,
        };
    }

    // Frame 2 (t=200..): revert back to f0 so frame 1 is a bounded non-static interval [100, 200].
    let rec = Recording {
        cols,
        rows,
        framerate: 30,
        cell_width_px: 10,
        cell_height_px: 20,
        font_size_px: 16.0,
        char_height_px: 16,
        ascent_px: 13,
        letter_spacing: 1.0,
        frame_style: FrameStyle {
            margin_px: 20,
            margin_fill: [103, 78, 255],
            padding_px: 10,
            border_radius_px: 12,
            window_bar: crate::WindowBarStyle::Rings,
            window_bar_size_px: 30,
            window_shadow: true,
            ..FrameStyle::default()
        },
        render_settings: None,
        images: Vec::new(),
        child_exit_status: None,
        wait_timeouts: 0,
        frames: vec![
            Frame::Key {
                t_ms: 0,
                cols: None,
                rows: None,
                cursor: None,
                default_fg: fg,
                default_bg: bg,
                cursor_color: None,
                cursor_accent: None,
                mouse_cursor: None,
                title: None,
                image_placements: Vec::new(),
                cells: f0.clone(),
            },
            Frame::Key {
                t_ms: 100,
                cols: None,
                rows: None,
                cursor: None,
                default_fg: fg,
                default_bg: bg,
                cursor_color: None,
                cursor_accent: None,
                mouse_cursor: None,
                title: None,
                image_placements: Vec::new(),
                cells: f1,
            },
            Frame::Key {
                t_ms: 200,
                cols: None,
                rows: None,
                cursor: None,
                default_fg: fg,
                default_bg: bg,
                cursor_color: None,
                cursor_accent: None,
                mouse_cursor: None,
                title: None,
                image_placements: Vec::new(),
                cells: f0,
            },
        ],
    };

    let opts = SvgOptions {
        embed_fonts: false,
        window_bar_title: Some("Static Title".to_string()),
        ..SvgOptions::default()
    };

    let svg = render_svg_to_string(&rec, &opts).unwrap();

    // 1. Shared `clip-path="url(#frame-clip)"` is hoisted to a single `<g>` around bg rects.
    assert_eq!(
        svg.matches(r#"clip-path="url(#frame-clip)""#).count(),
        1,
        "clip-path should be hoisted once onto a shared <g>: {svg}"
    );

    // 2. Static window bar title omits redundant visibility `<set>`.
    assert!(
        svg.contains(r#">Static Title</text>"#) && !svg.contains(r#"/>Static Title</text>"#),
        "static window bar title should not emit a <set> animation"
    );

    // 3. The 4 contiguous `─` box chars coalesce into ONE horizontal `<path>` (M30 ..H70),
    //    and transparent copy-paste text preserves all box characters.
    assert!(
        svg.contains("M40 ") && svg.contains("H80"),
        "expected merged 40px horizontal box path M40 .. H80 in svg: {svg}"
    );
    assert!(
        svg.contains("╭────╮"),
        "transparent copy-paste text must preserve box drawing characters"
    );

    // 4. Shared interval [100, 200] groups both bg rects and both text rows into `<g class="h">`.
    assert!(
        svg.contains(r#"<g class="h"><set attributeName="visibility" to="visible" begin="t.begin+0.1" end="t.begin+0.2"/>"#),
        "shared [100, 200] spans should group under a shared <g class=\"h\"><set .../>"
    );
}

#[test]
fn svg_optimize_rows_skips_tiny_coincidental_elements() {
    let mk_single = |y: u32, start_ms: u32, end_ms: u32| TextElement {
        y,
        y_animation: None,
        start_ms,
        end_ms,
        tspans: vec![TSpan {
            x_coords: vec![10.0],
            text: "0".to_string(),
            fg: [255, 255, 255],
            bold: false,
            italic: false,
            underline: false,
            strikethrough: false,
            is_box: false,
            scale_y: 1.0,
            cell_center_y_offset: 0.0,
            char_center_y_offset: 0.0,
            cell_w: 10,
            cell_h: 20,
            baseline: 15,
            letter_spacing: 0.0,
            start_ms,
            end_ms,
            style_animations: Vec::new(),
            style_history: Vec::new(),
        }],
    };
    let mut els = vec![mk_single(20, 0, 100), mk_single(40, 100, 200)];
    optimize_rows(&mut els);
    assert_eq!(
        els.len(),
        2,
        "1-char coincidental elements should not be chained into a bloated y_animation"
    );
    assert!(els.iter().all(|e| e.y_animation.is_none()));
}

#[test]
fn svg_duplicate_trailing_frames_preserve_exact_duration() {
    let mut rec = synth_recording();
    // Append 5 identical trailing frames up to t_ms=500.
    let first = rec.frames[0].clone();
    for step in 1..=5u32 {
        let mut f = first.clone();
        if let Frame::Key { ref mut t_ms, .. } = f {
            *t_ms = step * 100;
        }
        rec.frames.push(f);
    }

    let opts = SvgOptions {
        embed_fonts: false,
        ..SvgOptions::default()
    };
    let svg = render_svg_to_string(&rec, &opts).unwrap();
    // 500ms + frame_ms (1000 / 10 = 100ms) = 600ms = 0.6s.
    assert!(
        svg.contains(r#"dur="0.6""#),
        "deduplicating identical trailing frames must preserve exact master timer dur=0.6: {svg}"
    );
}
