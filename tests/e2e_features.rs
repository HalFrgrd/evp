mod common;

use std::path::PathBuf;
use std::process::Command;

use evp::{ChildExitStatus, RenderOptions, SvgOptions};

fn temp_file(prefix: &str, ext: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "evp-e2e-{prefix}-{}-{}.{ext}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

fn evp_bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_evp"))
}

#[test]
fn resize_triggers_sigwinch_and_renders_json_gif_svg() {
    // Spawn sh running a small script that prints its tty dimensions initially
    // and again whenever SIGWINCH arrives (`sleep 1 & wait $!` ensures the
    // shell delivers the WINCH trap immediately instead of deferring it).
    let script_path = temp_file("resize-script", "sh");
    std::fs::write(
        &script_path,
        r#"#!/bin/sh
trap 'printf "WINCH:%s\n" "$(stty size)"' WINCH
printf 'INIT:%s\n' "$(stty size)"
while :; do
    sleep 1 &
    wait $!
done
"#,
    )
    .unwrap();

    let tape = format!(
        r#"
Output out.json
Set Cols 80
Set Rows 24
Set Framerate 20
Set TypingSpeed 1ms
Set Shell /bin/sh {}
Wait+Screen@3s /INIT:24 80/
Resize 50 15
Wait+Screen@3s /WINCH:15 50/
Sleep 100ms
Resize 95 28
Wait+Screen@3s /WINCH:28 95/
Sleep 100ms
"#,
        script_path.display()
    );

    let script = evp::parse_script(&tape).expect("parse resize tape");
    let out = evp::run_and_return_recording(&script).expect("run resize tape");
    let _ = std::fs::remove_file(&script_path);
    assert_eq!(out.stats.wait_timeouts, 0, "all Wait directives must match");
    assert_eq!(
        out.stats.child_exit_status,
        Some(ChildExitStatus::KilledByEvp),
        "resize helper shell should stay alive until tape completes"
    );

    let rec = common::json_round_trip(&out.recording);
    let dims: Vec<(u16, u16)> = rec
        .reconstruct_iter()
        .map(|f| {
            let f = f.expect("reconstruct resized frame");
            (f.cols, f.rows)
        })
        .collect();
    assert!(dims.contains(&(80, 24)), "missing initial 80x24 frame");
    assert!(dims.contains(&(50, 15)), "missing shrunk 50x15 frame");
    assert!(dims.contains(&(95, 28)), "missing grown 95x28 frame");

    let haystack = common::full_haystack(&rec);
    assert!(haystack.contains("INIT:24 80"), "haystack: {haystack}");
    assert!(haystack.contains("WINCH:15 50"), "haystack: {haystack}");
    assert!(haystack.contains("WINCH:28 95"), "haystack: {haystack}");

    // Ensure both GIF and SVG render cleanly across both shrink and grow resizes.
    let gif_path = temp_file("resize", "gif");
    evp::render_gif(&rec, &RenderOptions::default(), &gif_path).expect("render resized gif");
    assert!(std::fs::metadata(&gif_path).unwrap().len() > 0);
    let _ = std::fs::remove_file(&gif_path);

    let svg = evp::render_svg::render_svg_to_string(&rec, &SvgOptions::default())
        .expect("render resized svg");
    assert!(svg.contains("<svg") && svg.contains("WINCH:28 95"));
}

#[test]
fn focus_events_respect_dec_mode_1004() {
    // Enable mode 1004, read 6 raw bytes (CSI I + CSI O), disable mode 1004,
    // send FocusIn/FocusOut again followed by 'X', and confirm the next byte
    // read is 'X' (0x58) rather than ESC (0x1b).
    let script_path = temp_file("focus-script", "sh");
    std::fs::write(
        &script_path,
        r#"#!/bin/sh
stty raw -echo
printf '\033[?1004hREADY_ON\r\n'
dd bs=1 count=6 2>/dev/null | od -An -tx1 | tr -s ' \n' ' ' | sed 's/^/GOT1:/'
printf '\r\n\033[?1004lREADY_OFF\r\n'
dd bs=1 count=1 2>/dev/null | od -An -tx1 | tr -s ' \n' ' ' | sed 's/^/GOT2:/'
printf '\r\nDONE\r\n'
stty sane
sleep 0.2
"#,
    )
    .unwrap();

    let tape = format!(
        r#"
Output out.json
Set Cols 80
Set Rows 24
Set Framerate 20
Set TypingSpeed 1ms
Set Shell /bin/sh {}
Wait+Screen@3s /READY_ON/
FocusIn
FocusOut
Wait+Screen@3s /READY_OFF/
FocusIn
FocusOut
Type "X"
Wait+Screen@3s /DONE/
Sleep 100ms
"#,
        script_path.display()
    );

    let script = evp::parse_script(&tape).expect("parse focus tape");
    let out = evp::run_and_return_recording(&script).expect("run focus tape");
    let _ = std::fs::remove_file(&script_path);
    assert_eq!(out.stats.wait_timeouts, 0);

    let haystack = common::full_haystack(&out.recording);
    // `\x1b[I` = 1b 5b 49, `\x1b[O` = 1b 5b 4f
    assert!(
        haystack.contains("1b 5b 49 1b 5b 4f"),
        "expected CSI I followed by CSI O while mode 1004 enabled, got:\n{haystack}"
    );
    // 'X' = 0x58 — proves FocusIn/FocusOut were suppressed once mode 1004 was disabled
    assert!(
        haystack.contains("GOT2: 58") || haystack.contains("GOT2:58"),
        "expected 'X' (0x58) with no stray focus bytes after mode 1004 disabled, got:\n{haystack}"
    );
}

#[test]
fn captures_child_exit_codes_and_signals() {
    // 1. Clean exit 0
    let tape_ok = r#"
Output out.json
Set Cols 40
Set Rows 10
Set Framerate 20
Set Shell /bin/sh -c "printf OK_EXIT\n; exit 0"
Sleep 300ms
"#;
    let out_ok = evp::run_and_return_recording(&evp::parse_script(tape_ok).unwrap()).unwrap();
    assert_eq!(
        out_ok.stats.child_exit_status,
        Some(ChildExitStatus::Exited { code: 0 })
    );
    assert_eq!(
        out_ok.recording.child_exit_status,
        Some(ChildExitStatus::Exited { code: 0 })
    );

    // 2. Non-zero exit 42
    let tape_42 = r#"
Output out.json
Set Cols 40
Set Rows 10
Set Framerate 20
Set Shell /bin/sh -c "printf ERR_EXIT\n; exit 42"
Sleep 300ms
"#;
    let out_42 = evp::run_and_return_recording(&evp::parse_script(tape_42).unwrap()).unwrap();
    assert_eq!(
        out_42.stats.child_exit_status,
        Some(ChildExitStatus::Exited { code: 42 })
    );

    // 3. Signal termination (SIGSEGV = 11)
    let tape_segv = r#"
Output out.json
Set Cols 40
Set Rows 10
Set Framerate 20
Set Shell /bin/sh -c "kill -SEGV $$"
Sleep 300ms
"#;
    let out_segv = evp::run_and_return_recording(&evp::parse_script(tape_segv).unwrap()).unwrap();
    assert_eq!(
        out_segv.stats.child_exit_status,
        Some(ChildExitStatus::Signaled { signal: 11 })
    );
    assert_eq!(
        out_segv.recording.child_exit_status,
        Some(ChildExitStatus::Signaled { signal: 11 })
    );
    assert!(
        !out_segv.recording.frames.is_empty(),
        "early crash must still capture at least one frame"
    );
}

#[test]
fn cli_writes_raw_output_and_enforces_strict_mode() {
    let tape_path = temp_file("raw-strict", "tape");
    let json_path = temp_file("raw-strict", "json");
    let raw_path = temp_file("raw-strict", "raw");
    let stats_path = temp_file("raw-strict", "stats");

    // 1. Clean run with --strict + .json + .raw + .stats
    std::fs::write(
        &tape_path,
        r#"
Set Cols 60
Set Rows 12
Set Framerate 20
Set Shell /bin/sh -c "printf '\033[31mRAW_MARKER\033[0m\n'; exit 0"
Wait+Screen@2s /RAW_MARKER/
"#,
    )
    .unwrap();

    let status = Command::new(evp_bin_path())
        .arg(&tape_path)
        .arg("--strict")
        .arg("--output")
        .arg(&json_path)
        .arg("--output")
        .arg(&raw_path)
        .arg("--output")
        .arg(&stats_path)
        .status()
        .expect("run evp binary");
    assert!(status.success(), "clean --strict run should succeed");

    let raw_bytes = std::fs::read(&raw_path).expect("read .raw output");
    assert!(
        raw_bytes
            .windows(b"\x1b[31mRAW_MARKER\x1b[0m".len())
            .any(|w| w == b"\x1b[31mRAW_MARKER\x1b[0m"),
        "expected raw ANSI sequence in .raw output, got {:?}",
        String::from_utf8_lossy(&raw_bytes)
    );
    let rec = evp::recording_from_json(&std::fs::read(&json_path).unwrap()).unwrap();
    assert_eq!(rec.wait_timeouts, 0);
    assert_eq!(
        rec.child_exit_status,
        Some(ChildExitStatus::Exited { code: 0 })
    );
    let stats_json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&stats_path).unwrap()).unwrap();
    assert_eq!(stats_json["wait_timeouts"], 0);
    assert_eq!(stats_json["child_exit_status"]["kind"], "exited");
    assert_eq!(stats_json["child_exit_status"]["code"], 0);

    // 2. Wait timeout under --strict fails non-zero AND still writes outputs
    std::fs::write(
        &tape_path,
        r#"
Set Cols 40
Set Rows 10
Set Framerate 20
Set Shell /bin/sh -c "printf HELLO\n; sleep 2"
Wait+Screen@150ms /NEVER_MATCHES/
"#,
    )
    .unwrap();

    let _ = std::fs::remove_file(&json_path);
    let _ = std::fs::remove_file(&stats_path);
    let status = Command::new(evp_bin_path())
        .arg(&tape_path)
        .arg("--strict")
        .arg("--output")
        .arg(&json_path)
        .arg("--output")
        .arg(&stats_path)
        .status()
        .expect("run evp binary on wait timeout");
    assert!(!status.success(), "--strict must fail on Wait timeout");
    let rec = evp::recording_from_json(&std::fs::read(&json_path).unwrap()).unwrap();
    assert_eq!(rec.wait_timeouts, 1);

    // 3. Shell SIGSEGV under --strict fails non-zero AND still writes outputs
    std::fs::write(
        &tape_path,
        r#"
Set Cols 40
Set Rows 10
Set Framerate 20
Set Shell /bin/sh -c "kill -SEGV $$"
Sleep 300ms
"#,
    )
    .unwrap();

    let _ = std::fs::remove_file(&json_path);
    let _ = std::fs::remove_file(&stats_path);
    let status = Command::new(evp_bin_path())
        .arg(&tape_path)
        .arg("--strict")
        .arg("--output")
        .arg(&json_path)
        .arg("--output")
        .arg(&stats_path)
        .status()
        .expect("run evp binary on segv");
    assert!(!status.success(), "--strict must fail on child SIGSEGV");
    let rec = evp::recording_from_json(&std::fs::read(&json_path).unwrap()).unwrap();
    assert_eq!(
        rec.child_exit_status,
        Some(ChildExitStatus::Signaled { signal: 11 })
    );

    let _ = std::fs::remove_file(&tape_path);
    let _ = std::fs::remove_file(&json_path);
    let _ = std::fs::remove_file(&raw_path);
    let _ = std::fs::remove_file(&stats_path);
}
