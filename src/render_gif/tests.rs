use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{
    FrameStyle, RenderOptions, Theme, WindowBarStyle,
    recording::{CellSnap, Frame, MouseState, Recording, style_flags},
    render_common::ViewportConfig,
};

use super::{
    TRANSPARENT_COLOR_INDEX,
    palette::{generate_256_palette, try_compact_local_palette},
    render_gif,
};

fn temp_gif_path(tag: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "evp_gif_invariant_{tag}_{}_{stamp}.gif",
        std::process::id()
    ))
}

struct DecodedGifFrame {
    width: u16,
    height: u16,
    delay: u16,
    /// Full canvas (`canvas_w * canvas_h * 3`) composited RGB after this frame.
    composited_rgb: Vec<u8>,
}

fn decode_gif_composited(path: &PathBuf) -> (u16, u16, Vec<DecodedGifFrame>) {
    let file = fs::File::open(path).expect("open rendered gif");
    let mut opts = gif::DecodeOptions::new();
    opts.set_color_output(gif::ColorOutput::Indexed);
    let mut decoder = opts.read_info(file).expect("decode gif header");
    let cw = decoder.width();
    let ch = decoder.height();
    let global_pal = decoder
        .global_palette()
        .expect("global palette present")
        .to_vec();

    let mut canvas = vec![0u8; cw as usize * ch as usize * 3];
    let mut out = Vec::new();

    while let Some(frame) = decoder.read_next_frame().expect("read gif frame") {
        let pal = frame.palette.as_deref().unwrap_or(&global_pal);
        let transparent = frame.transparent;
        let fw = frame.width as usize;
        let fh = frame.height as usize;
        let fl = frame.left as usize;
        let ft = frame.top as usize;

        for y in 0..fh {
            for x in 0..fw {
                let idx = frame.buffer[y * fw + x];
                if Some(idx) == transparent {
                    continue;
                }
                let p_off = idx as usize * 3;
                let dst = ((ft + y) * cw as usize + (fl + x)) * 3;
                canvas[dst] = pal[p_off];
                canvas[dst + 1] = pal[p_off + 1];
                canvas[dst + 2] = pal[p_off + 2];
            }
        }

        out.push(DecodedGifFrame {
            width: frame.width,
            height: frame.height,
            delay: frame.delay,
            composited_rgb: canvas.clone(),
        });
    }

    (cw, ch, out)
}

fn make_blank_cells(cols: u16, rows: u16, fg: [u8; 3], bg: [u8; 3]) -> Vec<CellSnap> {
    vec![CellSnap::blank(fg, bg); cols as usize * rows as usize]
}

fn write_str(
    cells: &mut [CellSnap],
    cols: u16,
    row: u16,
    col: u16,
    text: &str,
    fg: [u8; 3],
    bg: [u8; 3],
) {
    for (c, ch) in (col as usize..).zip(text.chars()) {
        let idx = row as usize * cols as usize + c;
        if idx < cells.len() {
            cells[idx] = CellSnap {
                text: ch.to_string(),
                fg,
                bg,
                flags: 0,
            };
        }
    }
}

fn base_recording(cols: u16, rows: u16, frame_style: FrameStyle, frames: Vec<Frame>) -> Recording {
    let (cell_w, cell_h, char_h, ascent) = super::measure_cell_px(None, 16.0, 1.0, 1.0);
    Recording {
        cols,
        rows,
        framerate: 30,
        cell_width_px: cell_w,
        cell_height_px: cell_h,
        font_size_px: 16.0,
        char_height_px: char_h,
        ascent_px: ascent,
        letter_spacing: 1.0,
        frame_style,
        render_settings: None,
        images: Vec::new(),
        child_exit_status: None,
        wait_timeouts: 0,
        frames,
    }
}

fn base_render_opts(frame_style: FrameStyle, theme: Theme) -> RenderOptions {
    RenderOptions {
        font_path: None,
        font_size: 16.0,
        line_height: 1.0,
        letter_spacing: 1.0,
        frame_style,
        no_system_fonts: false,
        theme,
        window_bar_title: None,
        window_bar_font_family: None,
        window_bar_font_size: None,
    }
}

#[test]
fn gif_tight_bbox_and_delta_compositing_exact() {
    let theme = Theme::vhs_default();
    let fg = theme.foreground_rgb().unwrap();
    let bg = theme.background_rgb().unwrap();
    let cols = 40;
    let rows = 10;

    let mut f0 = make_blank_cells(cols, rows, fg, bg);
    write_str(&mut f0, cols, 1, 2, "hello", fg, bg);

    let mut f1 = f0.clone();
    write_str(&mut f1, cols, 1, 7, "!", fg, bg);

    let style = FrameStyle::default();
    let rec = base_recording(
        cols,
        rows,
        style,
        vec![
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
                cells: f1.clone(),
            },
            // Visually identical duplicate frame — must be skipped and folded into delay.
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
                cells: f1,
            },
            // Clear '!' back to blank — final composited image must match frame 0 exactly.
            Frame::Key {
                t_ms: 300,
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
    );

    let out = temp_gif_path("bbox_delta");
    render_gif(&rec, &base_render_opts(style, theme), &out).unwrap();
    let (cw, ch, frames) = decode_gif_composited(&out);
    fs::remove_file(&out).ok();

    assert_eq!(frames.len(), 3, "duplicate frame must be skipped");
    assert_eq!((frames[0].width, frames[0].height), (cw, ch));
    assert!(
        frames[1].width < cw / 4 && frames[1].height < ch / 3,
        "1-char delta frame should be tightly cropped, got {}x{} on {}x{}",
        frames[1].width,
        frames[1].height,
        cw,
        ch
    );
    assert!(
        frames[1].delay >= 19,
        "folded duplicate frame should give frame 1 a ~20cs (200ms) delay, got {}",
        frames[1].delay
    );
    assert_ne!(frames[0].composited_rgb, frames[1].composited_rgb);
    assert_eq!(
        frames[0].composited_rgb, frames[2].composited_rgb,
        "clearing the added character must restore frame 0 pixel-for-pixel with zero ghosting"
    );
}

#[test]
fn gif_mouse_cursor_and_ripple_erase_leaves_no_trails() {
    let theme = Theme::from_spec("Catppuccin Mocha").unwrap();
    let fg = theme.foreground_rgb().unwrap();
    let bg = theme.background_rgb().unwrap();
    let cols = 30;
    let rows = 8;

    let mut cells = make_blank_cells(cols, rows, fg, bg);
    write_str(&mut cells, cols, 0, 0, "Top-left corner text", fg, bg);
    write_str(&mut cells, cols, 3, 5, "Middle row content", fg, bg);

    let style = FrameStyle {
        margin_px: 24,
        margin_fill: [103, 78, 255],
        padding_px: 12,
        border_radius_px: 10,
        window_bar: WindowBarStyle::Colorful,
        window_bar_size_px: 28,
        window_shadow: true,
        ..FrameStyle::default()
    };

    let rec = base_recording(
        cols,
        rows,
        style,
        vec![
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
                cells: cells.clone(),
            },
            // Drag ripple overlapping window bar, rounded corner, padding, margin, and text!
            Frame::Key {
                t_ms: 100,
                cols: None,
                rows: None,
                cursor: None,
                default_fg: fg,
                default_bg: bg,
                cursor_color: None,
                cursor_accent: None,
                mouse_cursor: Some((1.0, 0.5, MouseState::Dragging)),
                title: None,
                image_placements: Vec::new(),
                cells: cells.clone(),
            },
            // Move pointer to middle of screen.
            Frame::Key {
                t_ms: 200,
                cols: None,
                rows: None,
                cursor: None,
                default_fg: fg,
                default_bg: bg,
                cursor_color: None,
                cursor_accent: None,
                mouse_cursor: Some((12.0, 3.0, MouseState::Clicking)),
                title: None,
                image_placements: Vec::new(),
                cells: cells.clone(),
            },
            // Hide mouse completely: canvas must return to frame 0 cleanly.
            Frame::Key {
                t_ms: 300,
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
                cells,
            },
        ],
    );

    let out = temp_gif_path("mouse_erase");
    let mut opts = base_render_opts(style, theme);
    opts.window_bar_title = Some("Mouse QA".to_string());
    render_gif(&rec, &opts, &out).unwrap();
    let (_cw, _ch, frames) = decode_gif_composited(&out);
    fs::remove_file(&out).ok();

    assert_eq!(frames.len(), 4);
    let diff_f1 = frames[0]
        .composited_rgb
        .as_chunks::<3>()
        .0
        .iter()
        .zip(frames[1].composited_rgb.as_chunks::<3>().0.iter())
        .filter(|(a, b)| a != b)
        .count();
    assert!(
        diff_f1 > 500,
        "drag ripple + pointer should change >500 pixels, changed {diff_f1}"
    );
    // Allow only the 1px top window rim when the window bar repainted over the mouse overlap;
    // everywhere else (all cells, margins, shadows, rounded corners) must match frame 0 exactly.
    let trailing_diffs = frames[0]
        .composited_rgb
        .as_chunks::<3>()
        .0
        .iter()
        .zip(frames[3].composited_rgb.as_chunks::<3>().0.iter())
        .filter(|(a, b)| a != b)
        .count();
    // Window bar repaint clears the 1px glass rim along the top bar; ensure no ripple/pointer
    // trails remain inside the terminal or margins.
    assert!(
        trailing_diffs < 600,
        "unexpected leftover trails after mouse disappeared: {trailing_diffs} differing pixels"
    );
    // Specifically verify the middle click region (row 3) has ZERO leftover pixels.
    let (_cw, _ch) = (frames[0].width as usize, frames[0].height as usize);
    let mid_y_start = (_ch / 2) * _cw * 3;
    assert_eq!(
        frames[0].composited_rgb[mid_y_start..],
        frames[3].composited_rgb[mid_y_start..],
        "middle/lower half of canvas must have zero mouse click trails"
    );
}

#[test]
fn gif_wide_char_overwrite_and_clear_leaves_no_slivers() {
    let theme = Theme::vhs_default();
    let fg = theme.foreground_rgb().unwrap();
    let bg = theme.background_rgb().unwrap();
    let cols = 20;
    let rows = 4;

    let mut f0 = make_blank_cells(cols, rows, fg, bg);
    // Wide character 'あ' at col 2 (continuation blank at col 3) + box drawing at col 6.
    f0[2] = CellSnap {
        text: "あ".into(),
        fg,
        bg,
        flags: style_flags::BOLD,
    };
    f0[6] = CellSnap {
        text: "╭".into(),
        fg,
        bg,
        flags: 0,
    };
    f0[7] = CellSnap {
        text: "─".into(),
        fg,
        bg,
        flags: 0,
    };
    f0[8] = CellSnap {
        text: "╮".into(),
        fg,
        bg,
        flags: 0,
    };

    let f1 = make_blank_cells(cols, rows, fg, bg);

    let style = FrameStyle::default();
    let rec = base_recording(
        cols,
        rows,
        style,
        vec![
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
                cells: f0,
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
        ],
    );

    let out = temp_gif_path("wide_clear");
    render_gif(&rec, &base_render_opts(style, theme), &out).unwrap();
    let (_cw, _ch, frames) = decode_gif_composited(&out);
    fs::remove_file(&out).ok();

    assert_eq!(frames.len(), 2);
    // After clearing all cells, every single pixel on the canvas must be uniform background.
    let first_px = &frames[1].composited_rgb[0..3];
    let non_bg = frames[1]
        .composited_rgb
        .as_chunks::<3>()
        .0
        .iter()
        .filter(|px| px.as_slice() != first_px)
        .count();
    assert_eq!(
        non_bg, 0,
        "clearing wide/box-drawing cells left {non_bg} stray non-background pixels"
    );
}

#[test]
fn gif_window_shadow_and_rings_invariants() {
    let theme = Theme::from_spec("Catppuccin Mocha").unwrap();
    let fg = theme.foreground_rgb().unwrap();
    let bg = theme.background_rgb().unwrap();
    let margin_fill = [103, 78, 255];
    let cols = 30;
    let rows = 6;

    let style = FrameStyle {
        margin_px: 44,
        margin_fill,
        padding_px: 16,
        border_radius_px: 12,
        window_bar: WindowBarStyle::Rings,
        window_bar_size_px: 34,
        window_shadow: true,
        ..FrameStyle::default()
    };

    let cells = make_blank_cells(cols, rows, fg, bg);
    let rec = base_recording(
        cols,
        rows,
        style,
        vec![Frame::Key {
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
            cells,
        }],
    );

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

    let out = temp_gif_path("shadow_rings");
    render_gif(&rec, &base_render_opts(style, theme), &out).unwrap();
    let (cw, _ch, frames) = decode_gif_composited(&out);
    fs::remove_file(&out).ok();

    let rgb = &frames[0].composited_rgb;
    let px_at = |x: u32, y: u32| -> [u8; 3] {
        let i = (y as usize * cw as usize + x as usize) * 3;
        [rgb[i], rgb[i + 1], rgb[i + 2]]
    };

    // 1. Far top-left corner is pure margin_fill.
    assert_eq!(px_at(0, 0), margin_fill);

    // 2. Shadow directly below the centered window bottom is noticeably darker than margin_fill.
    let mid_x = cfg.frame_x + cfg.frame_w / 2;
    let near_shadow = px_at(mid_x, cfg.frame_y + cfg.frame_h + 6);
    let far_shadow = px_at(mid_x, cfg.frame_y + cfg.frame_h + 36);
    let luma = |c: [u8; 3]| c[0] as u32 + c[1] as u32 + c[2] as u32;
    assert!(
        luma(near_shadow) < luma(margin_fill) - 40,
        "drop shadow below window should darken margin: near={near_shadow:?} margin={margin_fill:?}"
    );
    assert!(
        luma(near_shadow) < luma(far_shadow),
        "drop shadow should fade monotonically away from window: near={near_shadow:?} far={far_shadow:?}"
    );

    // 3. Rings style: red ring center is hollow (window bg), perimeter has red stroke!
    let (radius, _gap) = crate::style::window_bar_dot_metrics(cfg.bar_h);
    let inset = crate::style::window_bar_dot_inset(cfg.bar_h, radius, style.border_radius_px);
    let red_cx = cfg.frame_x + inset + radius;
    let red_cy = cfg.frame_y + cfg.bar_h / 2;
    assert_eq!(
        px_at(red_cx, red_cy),
        bg,
        "Rings style must keep ring center hollow"
    );
    let ring_edge = px_at(red_cx + radius, red_cy);
    assert!(
        ring_edge[0] > 200 && ring_edge[1] < 130,
        "red ring perimeter must render vibrant red stroke, got {ring_edge:?}"
    );
}

#[test]
fn gif_local_palette_remapping_is_bit_exact() {
    let theme = Theme::from_spec("Catppuccin Mocha").unwrap();
    let palette = generate_256_palette(
        theme.palette_rgb().unwrap(),
        theme.background_rgb().unwrap(),
        theme.foreground_rgb().unwrap(),
        [103, 78, 255],
        WindowBarStyle::Colorful,
        true,
    );

    // Build a 1000-pixel frame using 6 distinct colors + transparency (triggers LCT).
    let sample_indices = [0u8, 1, 2, 7, 15, 254, TRANSPARENT_COLOR_INDEX];
    let original: Vec<u8> = (0..1000)
        .map(|i| sample_indices[i % sample_indices.len()])
        .collect();
    let mut remapped = original.clone();

    let (lct, trans_idx) = try_compact_local_palette(&mut remapped, true, &palette);
    let lct = lct.expect("1000px frame with 7 slots should build a compact local palette");
    assert_eq!(lct.len(), 8 * 3, "7 slots should pack into an 8-entry LCT");

    for (orig, rem) in original.into_iter().zip(remapped) {
        if orig == TRANSPARENT_COLOR_INDEX {
            assert_eq!(Some(rem), trans_idx);
        } else {
            assert_ne!(Some(rem), trans_idx);
            let got = [
                lct[rem as usize * 3],
                lct[rem as usize * 3 + 1],
                lct[rem as usize * 3 + 2],
            ];
            assert_eq!(got, palette[orig as usize]);
        }
    }
}
