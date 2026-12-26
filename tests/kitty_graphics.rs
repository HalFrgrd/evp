mod common;

use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use common::{json_round_trip, record};
use evp::{ImageLayer, RenderOptions, SvgOptions};

fn temp_path(tag: &str, ext: &str) -> PathBuf {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    std::env::temp_dir().join(format!(
        "evp_kitty_{tag}_{}_{stamp}.{ext}",
        std::process::id()
    ))
}

fn decode_gif_frames(path: &PathBuf) -> (u16, u16, Vec<Vec<u8>>) {
    let file = fs::File::open(path).expect("open gif");
    let mut opts = gif::DecodeOptions::new();
    opts.set_color_output(gif::ColorOutput::Indexed);
    let mut decoder = opts.read_info(file).expect("decode gif");
    let cw = decoder.width();
    let ch = decoder.height();
    let global_pal = decoder.global_palette().expect("global palette").to_vec();
    let mut canvas = vec![0u8; cw as usize * ch as usize * 3];
    let mut out = Vec::new();
    while let Some(frame) = decoder.read_next_frame().expect("read frame") {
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
        out.push(canvas.clone());
    }
    (cw, ch, out)
}

#[test]
fn kitty_graphics_renders_across_gif_png_svg_and_json_round_trip() {
    let helper_bin = common::get_helper_bin_path();
    let tape = format!(
        r#"
Output out.gif
Set Width 640
Set Height 360
Set FontSize 20
Set Framerate 20
Set CursorBlink false
Set Shell {helper_bin} kitty-test
Sleep 300ms
Type "c"
Sleep 250ms
Type "q"
Sleep 100ms
"#
    );

    let rec = record(&tape);

    // 1. Verify deduplicated images and both layers were captured.
    assert!(
        rec.images.len() >= 2,
        "expected >= 2 deduplicated Kitty images in Recording, got {}",
        rec.images.len()
    );
    let first_with_images = (0..rec.frames.len())
        .find_map(|i| {
            let f = rec.reconstruct(i)?;
            (f.image_placements.len() == 2).then_some(f)
        })
        .expect("expected a frame with both Kitty placements");
    assert_eq!(
        first_with_images.image_placements[0].layer,
        ImageLayer::BelowText
    );
    assert_eq!(
        first_with_images.image_placements[1].layer,
        ImageLayer::AboveText
    );

    // Final frame after pressing 'c' (`a=d,d=a`) must have zero placements.
    let final_frame = rec
        .reconstruct(rec.frames.len() - 1)
        .expect("reconstruct final frame");
    assert!(
        final_frame.image_placements.is_empty(),
        "expected Kitty images to be deleted after a=d,d=a"
    );

    // 2. Verify lossless JSON round-trip preserves images and placements.
    let parsed = json_round_trip(&rec);
    assert_eq!(parsed.images, rec.images);
    let parsed_img_frame = parsed
        .reconstruct_iter()
        .flatten()
        .find(|f| f.image_placements.len() == 2)
        .expect("reconstructed JSON frame should retain Kitty placements");
    assert_eq!(parsed_img_frame.images.len(), 2);

    let cfg = evp::ViewportConfig::new(
        parsed.cols,
        parsed.rows,
        parsed.framerate,
        parsed.cell_width_px,
        parsed.cell_height_px,
        parsed.frame_style,
        parsed.font_size_px,
        parsed.char_height_px,
        parsed.ascent_px,
        parsed.letter_spacing,
    );

    // 3. Render GIF and verify AboveText red pixels, BelowText blue + white text,
    //    and clean zero-ghost erase after deletion.
    let gif_path = temp_path("e2e", "gif");
    let render_opts = parsed.to_render_options(false);
    evp::render_gif(&parsed, &render_opts, &gif_path).expect("render gif");
    let (cw, _ch, gif_frames) = decode_gif_frames(&gif_path);
    fs::remove_file(&gif_path).ok();
    assert!(gif_frames.len() >= 2, "expected multiple GIF frames");

    let px_at = |rgb: &[u8], x: u32, y: u32| -> [u8; 3] {
        let i = (y as usize * cw as usize + x as usize) * 3;
        [rgb[i], rgb[i + 1], rgb[i + 2]]
    };

    // Center of red AboveText image at (col 2..6, row 1..3).
    let red_cx = cfg.content_x + 4 * cfg.cell_width_px;
    let red_cy = cfg.content_y + 2 * cfg.cell_height_px;
    // Find a GIF frame showing the red block (mapped through the theme's 256-color
    // palette with 4x4 Bayer dithering).
    let active_gif = gif_frames
        .iter()
        .find(|f| {
            let p = px_at(f, red_cx, red_cy);
            p[0] > 150 && p[0] > p[1].saturating_add(70) && p[0] > p[2].saturating_add(50)
        })
        .unwrap_or_else(|| {
            let samples: Vec<[u8; 3]> = gif_frames
                .iter()
                .map(|f| px_at(f, red_cx, red_cy))
                .collect();
            panic!(
                "expected GIF frame to render red AboveText Kitty image at ({red_cx},{red_cy}); placements={:?}, samples={samples:?}",
                first_with_images.image_placements
            )
        });

    // Inside the BelowText blue region at (col 2..8, row 4..6): must contain BOTH
    // bright blue image pixels AND bright white glyph pixels from "OVER" on top!
    let mut blue_pixels = 0usize;
    let mut white_text_pixels = 0usize;
    let bx0 = cfg.content_x + 2 * cfg.cell_width_px;
    let bx1 = cfg.content_x + 6 * cfg.cell_width_px;
    let by0 = cfg.content_y + 4 * cfg.cell_height_px;
    let by1 = cfg.content_y + 5 * cfg.cell_height_px;
    for y in by0..by1 {
        for x in bx0..bx1 {
            let p = px_at(active_gif, x, y);
            if p[2] > 180 && p[0] < 90 {
                blue_pixels += 1;
            }
            if p[0] > 200 && p[1] > 200 && p[2] > 200 {
                white_text_pixels += 1;
            }
        }
    }
    assert!(
        blue_pixels > 50,
        "expected BelowText blue Kitty image pixels, got {blue_pixels}"
    );
    assert!(
        white_text_pixels > 20,
        "expected white 'OVER' text glyphs rendered above BelowText image, got {white_text_pixels}"
    );

    // Final GIF frame after clear must restore pure terminal background with zero ghost pixels.
    let last_gif = gif_frames.last().unwrap();
    let cleared_px = px_at(last_gif, red_cx, red_cy);
    assert!(
        cleared_px[0] < 45 && cleared_px[1] < 45 && cleared_px[2] < 45,
        "expected cleared Kitty image region to return to dark bg, got {cleared_px:?}"
    );

    // 4. Render SVG and verify deduplicated `<defs>` PNGs, viewport clip, layer order, and `<set>`.
    let svg_opts = SvgOptions {
        embed_fonts: false,
        ..SvgOptions::default()
    };
    let svg = evp::render_svg::render_svg_to_string(&parsed, &svg_opts).expect("render svg");
    assert!(
        svg.contains(r#"<clipPath id="vp-clip">"#),
        "expected SVG viewport clip path"
    );
    assert_eq!(
        svg.matches(r#"href="data:image/png;base64,"#).count(),
        2,
        "expected exactly 2 deduplicated PNG <image> defs in SVG"
    );
    let below_idx = svg
        .find(r##"<use href="#ki-0""##)
        .expect("BelowText <use> present");
    let text_idx = svg.find("OVER").expect("OVER text present");
    let above_idx = svg
        .find(r##"<use href="#ki-1""##)
        .expect("AboveText <use> present");
    assert!(
        below_idx < text_idx && text_idx < above_idx,
        "expected SVG layer order BelowText ({below_idx}) < text ({text_idx}) < AboveText ({above_idx})"
    );

    // 5. Render PNG screenshot and verify lossless 24-bit RGB on the AboveText image (`[250, 40, 20]`).
    let png_path = temp_path("shot", "png");
    let png_opts = RenderOptions {
        frame_style: parsed.frame_style,
        font_size: parsed.font_size_px,
        ..render_opts
    };
    evp::render_gif::render_png_frame(&first_with_images, &png_opts, &png_path)
        .expect("render png screenshot");
    let bmp = lodepng::decode24_file(&png_path).expect("decode png screenshot");
    fs::remove_file(&png_path).ok();
    let p_idx = red_cy as usize * bmp.width + red_cx as usize;
    let rgb = bmp.buffer[p_idx];
    assert_eq!(
        [rgb.r, rgb.g, rgb.b],
        [250, 40, 20],
        "expected exact lossless 24-bit RGB [250, 40, 20] in PNG screenshot"
    );
}
