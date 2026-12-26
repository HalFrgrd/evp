mod common;

use common::record;

#[test]
fn test_mouse_events_in_helper_tool() {
    let helper_bin = common::get_helper_bin_path();
    let tape = format!(
        r#"
Output out.gif
Set Width 800
Set Height 600
Set FontSize 20
Set Framerate 30
Set Shell {helper_bin} mouse
Sleep 200ms
Shift+Click 5 5
Sleep 100ms
Ctrl+RightClick 10 10
Sleep 100ms
MouseMove 1 1 3 1
Sleep 100ms
MouseDrag 15 15 17 15
Sleep 100ms
Press q
Sleep 200ms
"#
    );

    let rec = record(&tape);

    // Get the final frame index
    let final_frame_idx = rec.frames.len() - 1;
    let final_frame = rec
        .reconstruct(final_frame_idx)
        .expect("reconstruct final frame");
    let cols = final_frame.cols as usize;

    // Helper to get cell at (col, row)
    let get_cell = |c: usize, r: usize| -> &evp::CellSnap { &final_frame.cells[r * cols + c] };

    // Expected Colors from Theme Constants (support both normal and bright variants):
    // Red (Left Click): normal [215, 78, 111], bright [254, 95, 134]
    let is_red = |bg: [u8; 3]| bg == [215, 78, 111] || bg == [254, 95, 134];
    // Yellow (Shift + Left Click): normal [211, 229, 97], bright [235, 255, 113]
    let is_yellow = |bg: [u8; 3]| bg == [211, 229, 97] || bg == [235, 255, 113];
    // Blue (Ctrl + Right Click): normal [128, 86, 255], bright [155, 121, 255]
    let is_blue = |bg: [u8; 3]| bg == [128, 86, 255] || bg == [155, 121, 255];
    // Purple/Magenta (Drag): normal [237, 97, 215], bright [255, 122, 234]
    let is_purple = |bg: [u8; 3]| bg == [237, 97, 215] || bg == [255, 122, 234];
    // Light Blue (Move truecolor): [173, 216, 230]
    let expected_light_blue = [173, 216, 230];

    // Assert Click at (5, 5) turns Yellow (Shift + Left Click)
    let cell_click = get_cell(5, 5);
    assert!(
        is_yellow(cell_click.bg),
        "expected cell (5,5) to be Yellow/Bright Yellow: {:?}",
        cell_click
    );

    // Assert RightClick at (10, 10) turns Blue (Ctrl + Right Click)
    let cell_rclick = get_cell(10, 10);
    assert!(
        is_blue(cell_rclick.bg),
        "expected cell (10,10) to be Blue/Bright Blue: {:?}",
        cell_rclick
    );

    // Assert MouseMove path (1, 1) to (3, 1) turns Light Blue
    for c in 1..=3 {
        let cell_move = get_cell(c, 1);
        assert_eq!(
            cell_move.bg, expected_light_blue,
            "expected cell ({},1) to be Light Blue: {:?}",
            c, cell_move
        );
    }

    // Assert MouseDrag starts at (15, 15) with Red (Click), then (16, 15) and (17, 15) with Purple (Drag)
    let cell_drag_start = get_cell(15, 15);
    assert!(
        is_red(cell_drag_start.bg),
        "expected cell (15,15) to be Red/Bright Red: {:?}",
        cell_drag_start
    );

    let cell_drag_mid = get_cell(16, 15);
    assert!(
        is_purple(cell_drag_mid.bg),
        "expected cell (16,15) to be Purple/Bright Purple: {:?}",
        cell_drag_mid
    );

    let cell_drag_end = get_cell(17, 15);
    assert!(
        is_purple(cell_drag_end.bg),
        "expected cell (17,15) to be Purple/Bright Purple: {:?}",
        cell_drag_end
    );

    // Render to SVG string and assert mouse rendering exists in SVG
    let svg_opts = evp::render_svg::SvgOptions::default();
    let svg_str =
        evp::render_svg::render_svg_to_string(&rec, &svg_opts).expect("render svg to string");

    assert!(
        svg_str.contains(
            "<animateTransform attributeName=\"transform\" type=\"translate\" calcMode=\"discrete\""
        ),
        "expected SVG to contain discrete translate animation for mouse pointer"
    );
    assert!(
        svg_str.contains("fill=\"#ff0000\" fill-opacity=\"0.5\""),
        "expected SVG to contain red clicking ripple circle"
    );
    assert!(
        svg_str.contains("fill=\"#ed61d7\" fill-opacity=\"0.5\""),
        "expected SVG to contain purple dragging ripple circle"
    );
    assert!(
        svg_str.contains("<path d=\"M0,0 L0,30 L8,22 L14,36 L18,34 L12,20 L20,20 Z\""),
        "expected SVG to contain the cursor vector path"
    );
}

#[test]
fn test_sgr_pixels_mouse_events_and_cell_size_query() {
    let helper_bin = common::get_helper_bin_path();
    let tape = format!(
        r#"
Output out.gif
Set Width 800
Set Height 600
Set FontSize 20
Set Framerate 30
Set Shell {helper_bin} mouse-pixels
Sleep 200ms
Click 4 3
Sleep 100ms
MouseMove 1 2 3 2
Sleep 150ms
Press q
Sleep 150ms
"#
    );

    let rec = record(&tape);
    let haystack = common::full_haystack(&rec);

    let cw = rec.cell_width_px;
    let ch = rec.cell_height_px;
    // 1. Verify XTWINOPS CSI 16t cell pixel size response arrived via OnSize.
    let expected_cell_reply = format!("CSI:6;{ch};{cw}t");
    assert!(
        haystack.contains(&expected_cell_reply),
        "expected CSI 16t cell size reply `{expected_cell_reply}` in output:\n{haystack}"
    );

    // 2. Verify Click 4 3 delivered exact SGR-Pixels press & release at cell center.
    let click_px_x = (4.0 * cw as f32 + cw as f32 / 2.0).round() as u32;
    let click_px_y = (3.0 * ch as f32 + ch as f32 / 2.0).round() as u32;
    let expected_press = format!("CSI:<0;{click_px_x};{click_px_y}M");
    let expected_release = format!("CSI:<0;{click_px_x};{click_px_y}m");
    assert!(
        haystack.contains(&expected_press),
        "expected SGR-Pixels press `{expected_press}` in output:\n{haystack}"
    );
    assert!(
        haystack.contains(&expected_release),
        "expected SGR-Pixels release `{expected_release}` in output:\n{haystack}"
    );

    // 3. Verify MouseMove 1 2 3 2 delivered multiple distinct sub-cell pixel coordinates
    //    within the moved range (more than just the 3 cell centers!).
    let mut distinct_motion_x = std::collections::BTreeSet::new();
    for line in haystack.lines() {
        if let Some(rest) = line.trim().strip_prefix("CSI:<35;")
            && let Some(body) = rest.strip_suffix('M')
            && let Some((x_str, _y_str)) = body.split_once(';')
            && let Ok(px_x) = x_str.parse::<u32>()
        {
            distinct_motion_x.insert(px_x);
        }
    }
    assert!(
        distinct_motion_x.len() > 3,
        "expected >3 distinct sub-cell pixel X positions along MouseMove 1 2 3 2, got {:?}\nhaystack:\n{haystack}",
        distinct_motion_x
    );
}
