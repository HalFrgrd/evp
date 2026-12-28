//! Main loop: drive libghostty + the PTY, schedule events, and ship
//! captured frames to raw-frame consumer threads.
//!
//! ## Threading model
//!
//! - **Main thread**: owns the [`Terminal`], the PTY and the [`KeyTranslator`] /
//!   [`MouseTranslator`]. It drains the PTY into the terminal each iteration,
//!   executes the next scripted event when its scheduled time arrives, and
//!   grabs a screen snapshot at every framerate tick.
//! - **Raw-frame consumer threads**: optionally receive dense raw frames
//!   directly from the runner via bounded non-blocking channels.

use easing_function::easings::StandardEasing;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{
    Arc,
    atomic::{AtomicU16, Ordering},
};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossbeam_channel::{Sender, TrySendError};
use libghostty_vt::{
    Error as GhosttyError, Terminal,
    color::Rgb,
    effect,
    focus::Event as FocusEvent,
    key::KittyKeyFlags,
    mode::Mode,
    point::{Coordinate, Point},
    render::{CellIterator, RenderState, RowIterator},
    report::SizeReportSize,
    screen::CellWide,
};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use regex::Regex;
use tracing::{debug, info, trace, warn};
use unicode_width::UnicodeWidthChar;

use crate::{
    FrameStyle,
    keys::{KeyTranslator, MouseEncodeRequest, MouseTranslator},
    kitty::{KittyCaptureState, configure_kitty_graphics, ensure_png_decoder_installed},
    pty::{ChildExitStatus, Pty, PtyError, PtySize},
    recording::{CellSnap, MouseState, RawFrame, RecordedImage, style_flags},
    render_common::ViewportConfig,
    render_gif::measure_cell_px,
    script::{
        Event, KeyAction, ModSet, MouseAction, MouseButton, NamedKey, Script, Settings, WaitScope,
    },
};

/// Shared mutable `(cols, rows)` cell dimensions updated on `Event::Resize` so
/// libghostty's `OnSize` effect callback always reports the live grid size.
#[derive(Clone)]
pub(crate) struct SharedTerminalSize {
    cols: Arc<AtomicU16>,
    rows: Arc<AtomicU16>,
}

impl SharedTerminalSize {
    pub(crate) fn new(cols: u16, rows: u16) -> Self {
        Self {
            cols: Arc::new(AtomicU16::new(cols)),
            rows: Arc::new(AtomicU16::new(rows)),
        }
    }

    pub(crate) fn set(&self, cols: u16, rows: u16) {
        self.cols.store(cols, Ordering::Relaxed);
        self.rows.store(rows, Ordering::Relaxed);
    }

    pub(crate) fn get(&self) -> (u16, u16) {
        (
            self.cols.load(Ordering::Relaxed),
            self.rows.load(Ordering::Relaxed),
        )
    }
}

/// Shared libghostty-vt effect handler that forwards PTY write-backs, answers
/// XTWINOPS / mode-2048 pixel and cell size queries, and logs window title changes.
pub(crate) struct TerminalEffectHandler {
    pty: Pty,
    size: SharedTerminalSize,
    cell_width_px: u32,
    cell_height_px: u32,
}

impl TerminalEffectHandler {
    pub(crate) fn new(
        pty: Pty,
        size: SharedTerminalSize,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> Self {
        Self {
            pty,
            size,
            cell_width_px,
            cell_height_px,
        }
    }
}

impl effect::OnPtyWrite for TerminalEffectHandler {
    fn on_pty_write(&mut self, _terminal: &Terminal<'_>, data: &[u8]) {
        self.pty.write(data);
    }
}

impl effect::OnSize for TerminalEffectHandler {
    fn on_size(&mut self, _terminal: &Terminal<'_>) -> Option<SizeReportSize> {
        let (cols, rows) = self.size.get();
        Some(SizeReportSize {
            rows,
            columns: cols,
            cell_width: self.cell_width_px,
            cell_height: self.cell_height_px,
        })
    }
}

impl effect::OnTitleChanged for TerminalEffectHandler {
    fn on_title_changed(&mut self, terminal: &Terminal<'_>) {
        if let Ok(title) = terminal.title() {
            let title_str = String::from_utf8_lossy(title);
            info!("Program changed window title to: {:?}", title_str);
        }
    }
}

/// Initialize a `libghostty-vt` [`Terminal`] with standard scrollback, pixel
/// metrics, PTY effect callbacks, theme, and an initial [`TerminalStateTracker`].
pub(crate) fn init_terminal(
    cols: u16,
    rows: u16,
    cell_width_px: u32,
    cell_height_px: u32,
    pty_clone: Pty,
    theme: &crate::Theme,
) -> Result<(Terminal<'static>, TerminalStateTracker, SharedTerminalSize)> {
    ensure_png_decoder_installed();
    let shared_size = SharedTerminalSize::new(cols, rows);
    let mut terminal = Terminal::new(cols, rows)?;
    terminal.set_scrollback_max_lines(1000)?;
    terminal.resize(cols, rows, cell_width_px, cell_height_px)?;
    configure_kitty_graphics(&mut terminal);
    terminal
        .register_effects(TerminalEffectHandler::new(
            pty_clone,
            shared_size.clone(),
            cell_width_px,
            cell_height_px,
        ))?
        .with_on_pty_write()?
        .with_on_size()?
        .with_on_title_changed()?;

    let mut state_tracker = TerminalStateTracker::new();
    state_tracker.update_and_log(&terminal);
    apply_theme(&mut terminal, theme)?;
    Ok((terminal, state_tracker, shared_size))
}

/// Output of [`crate::run_and_return_recording`].
pub struct RunOutput {
    pub recording: crate::recording::Recording,
    /// Pipeline-health counters captured during the run.
    pub stats: RunStats,
}

/// Pipeline-health counters captured by a single run.
#[derive(Debug, Default, Clone, Copy)]
pub struct RunStats {
    pub expected_frames: u64,
    pub captured_frames: u64,
    pub raw_frame_consumer_count: usize,
    pub max_raw_frame_consumer_queue_len: usize,
    pub raw_frame_consumer_dropped_frames: u64,
    /// Number of `Wait` events whose deadline elapsed before matching.
    pub wait_timeouts: u64,
    /// Termination status of the spawned PTY child shell.
    pub child_exit_status: Option<ChildExitStatus>,
}

impl RunStats {
    pub fn missed_capture_fraction(&self) -> f64 {
        if self.expected_frames == 0 {
            0.0
        } else {
            self.expected_frames.saturating_sub(self.captured_frames) as f64
                / self.expected_frames as f64
        }
    }

    pub fn dropped_consumer_fraction(&self) -> f64 {
        let expected_consumer_frames = self.expected_frames * self.raw_frame_consumer_count as u64;
        if expected_consumer_frames == 0 {
            0.0
        } else {
            self.raw_frame_consumer_dropped_frames as f64 / expected_consumer_frames as f64
        }
    }
}

pub fn derive_options(s: &Settings) -> ViewportConfig {
    let (cell_w_px, cell_h_px, char_height_px, ascent_px) = measure_cell_px(
        s.font_family.as_deref(),
        s.font_size,
        s.line_height,
        s.letter_spacing,
    );
    let canvas_width_px = s.resolved_canvas_width();
    let canvas_height_px = s.resolved_canvas_height();
    let frame_style = FrameStyle {
        canvas_width_px,
        canvas_height_px,
        padding_px: s.padding,
        margin_px: s.margin,
        margin_fill: s.margin_fill,
        window_bar: s.window_bar,
        window_bar_size_px: s.window_bar_size,
        border_radius_px: s.border_radius,
        window_shadow: s.window_shadow,
    };
    let inner_w = canvas_width_px
        .unwrap_or(1200)
        .saturating_sub((frame_style.padding_px + frame_style.margin_px) * 2);
    let inner_h = canvas_height_px
        .unwrap_or(600)
        .saturating_sub((frame_style.padding_px + frame_style.margin_px) * 2)
        .saturating_sub(if frame_style.window_bar.enabled() {
            frame_style.window_bar_size_px
        } else {
            0
        });
    let cols = s
        .cols
        .unwrap_or_else(|| (inner_w / cell_w_px.max(1)).max(2) as u16);
    let rows = s
        .rows
        .unwrap_or_else(|| (inner_h / cell_h_px.max(1)).max(2) as u16);
    ViewportConfig::new(
        cols,
        rows,
        s.framerate.max(1),
        cell_w_px,
        cell_h_px,
        frame_style,
        s.font_size,
        char_height_px,
        ascent_px,
        s.letter_spacing,
    )
}

#[derive(Clone, Debug)]
pub struct MouseSegment {
    pub start_time: Duration,
    pub end_time: Duration,
    pub start_col: f32,
    pub start_row: f32,
    pub end_col: f32,
    pub end_row: f32,
    pub state: MouseState,
}

pub(crate) fn resolve_mouse_position(
    timeline_at: Duration,
    segments: &[MouseSegment],
) -> Option<(f32, f32, MouseState)> {
    if segments.is_empty() {
        return None;
    }

    let active = segments
        .iter()
        .find(|s| s.start_time <= timeline_at && timeline_at <= s.end_time);
    if let Some(s) = active {
        let duration = s.end_time.saturating_sub(s.start_time);
        if duration.is_zero() {
            return Some((s.end_col, s.end_row, s.state));
        }
        let elapsed = timeline_at.saturating_sub(s.start_time);
        let f = (elapsed.as_secs_f32() / duration.as_secs_f32()).clamp(0.0, 1.0);
        let col = s.start_col + f * (s.end_col - s.start_col);
        let row = s.start_row + f * (s.end_row - s.start_row);
        Some((col, row, s.state))
    } else {
        let last_before = segments
            .iter()
            .filter(|s| s.end_time <= timeline_at)
            .max_by_key(|s| s.end_time);
        if let Some(s) = last_before {
            if timeline_at.saturating_sub(s.end_time) > Duration::from_secs(3) {
                None
            } else {
                Some((s.end_col, s.end_row, MouseState::Moving))
            }
        } else {
            let first = &segments[0];
            if first.start_time.saturating_sub(timeline_at) > Duration::from_secs(3) {
                None
            } else {
                Some((first.start_col, first.start_row, MouseState::Moving))
            }
        }
    }
}

/// Run the script end-to-end. Returns only pipeline stats.
pub fn run(script: &Script) -> Result<RunStats> {
    run_with_raw_frame_consumers(script, Vec::new())
}

/// Run the script and optionally mirror dense raw frames into a raw-frame consumer.
pub fn run_with_raw_frame_consumer(
    script: &Script,
    raw_frame_consumer: Option<Sender<RawFrame>>,
) -> Result<RunStats> {
    run_with_raw_frame_consumers(script, raw_frame_consumer.into_iter().collect())
}

/// Run the script and mirror dense raw frames into zero or more raw-frame consumers.
pub fn run_with_raw_frame_consumers(
    script: &Script,
    raw_frame_consumers: Vec<Sender<RawFrame>>,
) -> Result<RunStats> {
    run_with_options(script, raw_frame_consumers, None)
}

/// Run the script, mirroring dense raw frames into `raw_frame_consumers` and
/// optionally teeing all raw PTY output bytes into `raw_pty_writer`.
pub fn run_with_options(
    script: &Script,
    raw_frame_consumers: Vec<Sender<RawFrame>>,
    mut raw_pty_writer: Option<&mut dyn Write>,
) -> Result<RunStats> {
    let _timer = crate::telemetry::ScopeTimer::new("runner_execution");
    {
        let _timer_req = crate::telemetry::ScopeTimer::new("enforce_require");
        enforce_require(&script.require)?;
    }
    let opts = {
        let _timer_derive = crate::telemetry::ScopeTimer::new("derive_options_runner");
        derive_options(&script.settings)
    };
    let mut current_cols = opts.cols;
    let mut current_rows = opts.rows;
    let pty_size = PtySize {
        cols: current_cols,
        rows: current_rows,
        px_w: u32::from(current_cols)
            .saturating_mul(opts.cell_width_px)
            .min(u32::from(u16::MAX)) as u16,
        px_h: u32::from(current_rows)
            .saturating_mul(opts.cell_height_px)
            .min(u32::from(u16::MAX)) as u16,
    };

    info!(cols = current_cols, rows = current_rows, "spawning pty");
    let (pty, mut child) = Pty::spawn(
        script.settings.shell.as_deref(),
        &script.env,
        pty_size,
        script.settings.mimic_vhs,
    )
    .context("spawning pty")?;

    let (mut terminal, mut state_tracker, shared_size) = init_terminal(
        current_cols,
        current_rows,
        opts.cell_width_px,
        opts.cell_height_px,
        pty.try_clone()?,
        &script.settings.theme,
    )?;

    let mut translator = KeyTranslator::new()?;
    let mut mouse_translator = MouseTranslator::new()?;

    let (mut timeline, mut mouse_segments, timeline_end) = build_timeline(
        &script.events,
        &script.settings,
        opts.cell_width_px,
        opts.cell_height_px,
    );

    let fps = script.settings.framerate.max(1);
    let frame_interval = Duration::from_secs_f64(1.0 / f64::from(fps));
    let mut total_duration = timeline_end + frame_interval * 4;
    let mut expected_total = timeline_end;

    let mut render_state = RenderState::new()?;
    let mut row_it = RowIterator::new()?;
    let mut cell_it = CellIterator::new()?;
    let mut kitty_capture = KittyCaptureState::new()?;

    let start = Instant::now();
    let mut next_frame_at = Duration::ZERO;
    let mut event_idx = 0usize;
    let mut hidden = false;
    let mut hidden_started_at: Option<Duration> = None;
    let mut skipped_recording_time = Duration::ZERO;
    let mut clipboard = String::new();
    let mut pending_screenshots: Vec<PathBuf> = Vec::new();

    let mut last_cursor_moved_at: Option<Duration> = None;
    let mut prev_cursor_pos: Option<(u16, u16)> = None;
    let mut wait_state: Option<WaitState> = None;

    let mut expected_frames: u64 = 0;
    let mut captured_frames: u64 = 0;
    let mut max_raw_frame_consumer_queue_len: usize = 0;
    let mut raw_frame_consumer_dropped_frames: u64 = 0;
    let mut wait_timeouts: u64 = 0;
    let mut pty_eof = false;

    let total_actions = timeline.len();
    let mut next_decile: u32 = 10;
    info!(
        "timeline built: {total_actions} expanded actions, ~{expected:.1}s expected wall-clock (assuming `Wait` statements are instant)",
        expected = expected_total.as_secs_f64(),
    );

    loop {
        // 1. Drain available PTY output.
        match pty.drain_into_with_tap(
            &mut terminal,
            raw_pty_writer.as_mut().map(|w| &mut **w as &mut dyn Write),
        ) {
            Ok(()) => {}
            Err(PtyError::EndOfStream) => {
                debug!("pty closed");
                pty_eof = true;
                break;
            }
            Err(e) => return Err(anyhow::anyhow!(e)),
        }

        state_tracker.update_and_log(&terminal);

        let now = start.elapsed();

        // 2. Resolve waits and shift all subsequent scheduled events & mouse segments
        //    by the actual wait duration so post-Wait sleeps/typing preserve timing.
        if let Some(w) = &wait_state {
            let resolved = if matches_wait(&terminal, w)? {
                true
            } else if now >= w.deadline {
                warn!(pattern = %w.pattern, "wait timed out");
                wait_timeouts += 1;
                true
            } else {
                false
            };

            if resolved {
                let elapsed_wait = now.saturating_sub(w.started_at);
                let wait_origin = w.started_at;
                total_duration += elapsed_wait;
                expected_total += elapsed_wait;
                for scheduled in &mut timeline[event_idx..] {
                    scheduled.at += elapsed_wait;
                }
                for seg in &mut mouse_segments {
                    if seg.end_time >= wait_origin {
                        if seg.start_time >= wait_origin {
                            seg.start_time += elapsed_wait;
                        }
                        seg.end_time += elapsed_wait;
                    }
                }
                wait_state = None;
            }
        }

        // 3 & 4. Process events and capture frames chronologically up to `now`.
        loop {
            let next_event_at = if wait_state.is_none()
                && event_idx < timeline.len()
                && timeline[event_idx].at <= now
            {
                Some(timeline[event_idx].at)
            } else {
                None
            };

            let next_frame_due =
                next_frame_at <= now && (next_frame_at <= total_duration || wait_state.is_some());

            let process_event = match (next_event_at, next_frame_due) {
                (Some(event_at), true) => event_at <= next_frame_at,
                (Some(_), false) => true,
                (None, true) => false,
                (None, false) => break,
            };

            if process_event {
                let scheduled = &timeline[event_idx];
                event_idx += 1;
                trace!(
                    event_idx,
                    at_ms = scheduled.at.as_millis(),
                    now_ms = now.as_millis(),
                    event = ?scheduled.event,
                    "dispatching scheduled event"
                );

                let was_hidden = hidden;
                let mut ctx = ExecuteContext {
                    pty: &pty,
                    translator: &mut translator,
                    mouse_translator: &mut mouse_translator,
                    terminal: &mut terminal,
                    opts: &opts,
                    current_cols: &mut current_cols,
                    current_rows: &mut current_rows,
                    shared_size: &shared_size,
                    hidden: &mut hidden,
                    wait_state: &mut wait_state,
                    clipboard: &mut clipboard,
                    pending_screenshots: &mut pending_screenshots,
                    start,
                };
                execute_event(&scheduled.event, &mut ctx)?;

                if !was_hidden && hidden {
                    hidden_started_at = Some(now);
                }
                if was_hidden
                    && !hidden
                    && let Some(hidden_start) = hidden_started_at.take()
                {
                    skipped_recording_time += now.saturating_sub(hidden_start);
                }
            } else {
                if !hidden || !pending_screenshots.is_empty() {
                    let recorded_at = next_frame_at.saturating_sub(skipped_recording_time);
                    let (mut frame, _raw_cursor_pos) = capture(
                        &mut render_state,
                        &mut row_it,
                        &mut cell_it,
                        &mut kitty_capture,
                        &mut terminal,
                        recorded_at,
                        current_cols,
                        current_rows,
                        opts.cell_width_px,
                        opts.cell_height_px,
                        script.settings.cursor_blink,
                        &mut last_cursor_moved_at,
                        &mut prev_cursor_pos,
                        script.settings.theme.cursor_accent_rgb().ok().flatten(),
                    )?;
                    // Query mouse segments using timeline time (`next_frame_at`) so
                    // `Hide`/`Show` skipped time never desynchronizes mouse overlays.
                    frame.mouse_cursor = resolve_mouse_position(next_frame_at, &mouse_segments);
                    if !pending_screenshots.is_empty() {
                        let shots = std::mem::take(&mut pending_screenshots);
                        for path in shots {
                            write_screenshot(&frame, script, &path)?;
                        }
                    }
                    if hidden {
                        next_frame_at += frame_interval;
                        continue;
                    }
                    expected_frames += 1;
                    captured_frames += 1;
                    for consumer in &raw_frame_consumers {
                        let consumer_len = consumer.len();
                        if consumer_len > max_raw_frame_consumer_queue_len {
                            max_raw_frame_consumer_queue_len = consumer_len;
                        }
                        match consumer.try_send(frame.clone()) {
                            Ok(()) => {}
                            Err(TrySendError::Full(_)) => {
                                raw_frame_consumer_dropped_frames += 1;
                            }
                            Err(TrySendError::Disconnected(_)) => {}
                        }
                    }
                }
                next_frame_at += frame_interval;
            }
        }

        // 3b. Decile progress logging.
        let expected_secs = expected_total.as_secs_f64();
        if expected_secs > 0.0 {
            let elapsed_pct = (now.as_secs_f64() * 100.0) / expected_secs;
            while next_decile <= 100 && elapsed_pct >= f64::from(next_decile) {
                info!(
                    "progress {pct}% ({elapsed:.1}s/{expected:.1}s expected, actions {done}/{total})",
                    pct = next_decile,
                    elapsed = now.as_secs_f64(),
                    expected = expected_secs,
                    done = event_idx,
                    total = total_actions,
                );
                next_decile += 10;
            }
        }

        // 5. Exit when both the script and the recording window are done.
        if event_idx >= timeline.len() && wait_state.is_none() && next_frame_at > total_duration {
            break;
        }

        // 6. Sleep until the next deadline, waking early if PTY data arrives.
        let next_deadline = compute_next_deadline(
            now,
            wait_state.as_ref(),
            timeline.get(event_idx),
            next_frame_at,
            total_duration,
        );
        if next_deadline > now {
            let timeout_ms = (next_deadline - now).as_millis().min(1000) as u16;
            let timeout = PollTimeout::from(timeout_ms);
            let mut fds = [PollFd::new(pty.as_fd(), PollFlags::POLLIN)];
            let _ = poll(&mut fds, timeout);
        }
    }

    // If the PTY closed before a single frame deadline elapsed (e.g. shell
    // exited or crashed during startup), emit one snapshot so JSON/GIF/SVG
    // renderers still receive a valid recording instead of zero frames.
    if pty_eof && !hidden && captured_frames == 0 {
        let recorded_at = start.elapsed().saturating_sub(skipped_recording_time);
        if let Ok((mut frame, _)) = capture(
            &mut render_state,
            &mut row_it,
            &mut cell_it,
            &mut kitty_capture,
            &mut terminal,
            recorded_at,
            current_cols,
            current_rows,
            opts.cell_width_px,
            opts.cell_height_px,
            script.settings.cursor_blink,
            &mut last_cursor_moved_at,
            &mut prev_cursor_pos,
            script.settings.theme.cursor_accent_rgb().ok().flatten(),
        ) {
            frame.mouse_cursor = resolve_mouse_position(start.elapsed(), &mouse_segments);
            expected_frames += 1;
            captured_frames += 1;
            for consumer in &raw_frame_consumers {
                let consumer_len = consumer.len();
                if consumer_len > max_raw_frame_consumer_queue_len {
                    max_raw_frame_consumer_queue_len = consumer_len;
                }
                match consumer.try_send(frame.clone()) {
                    Ok(()) => {}
                    Err(TrySendError::Full(_)) => {
                        raw_frame_consumer_dropped_frames += 1;
                    }
                    Err(TrySendError::Disconnected(_)) => {}
                }
            }
        }
    }

    if let Some(tap) = raw_pty_writer.as_mut() {
        let _ = tap.flush();
    }

    let child_exit_status = if pty_eof {
        Some(child.reap_after_eof(Duration::from_millis(250)))
    } else {
        Some(child.kill_and_reap())
    };

    let raw_frame_consumer_count = raw_frame_consumers.len();
    drop(raw_frame_consumers);
    let stats = RunStats {
        expected_frames,
        captured_frames,
        raw_frame_consumer_count,
        max_raw_frame_consumer_queue_len,
        raw_frame_consumer_dropped_frames,
        wait_timeouts,
        child_exit_status,
    };
    if raw_frame_consumer_dropped_frames > 0 {
        warn!(
            raw_frame_consumer_dropped_frames,
            "raw-frame consumer queue was full; dropped frames to keep terminal loop non-blocking"
        );
    }
    debug!(
        expected_frames,
        captured_frames,
        raw_frame_consumer_count,
        max_raw_frame_consumer_queue_len = stats.max_raw_frame_consumer_queue_len,
        raw_frame_consumer_dropped_frames = stats.raw_frame_consumer_dropped_frames,
        wait_timeouts = stats.wait_timeouts,
        child_exit_status = ?stats.child_exit_status,
        "pipeline stats"
    );
    info!("runner thread finished");
    Ok(stats)
}

// ---------------------------------------------------------------------------
// `Require` enforcement
// ---------------------------------------------------------------------------

fn enforce_require(required: &[String]) -> Result<()> {
    if required.is_empty() {
        return Ok(());
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dirs: Vec<std::path::PathBuf> = std::env::split_paths(&path).collect();
    let mut missing: Vec<&str> = Vec::new();
    for prog in required {
        if !is_program_on_path(prog, &dirs) {
            missing.push(prog.as_str());
        }
    }
    if !missing.is_empty() {
        anyhow::bail!(
            "the following `Require`d program(s) were not found on $PATH: {}. \
             Install them or remove the `Require` directive(s) from the tape.",
            missing.join(", ")
        );
    }
    info!(programs = ?required, "all `Require`d programs are present on PATH");
    Ok(())
}

fn is_executable_file(path: &std::path::Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn is_program_on_path(prog: &str, dirs: &[std::path::PathBuf]) -> bool {
    let candidate = std::path::Path::new(prog);
    if candidate.is_absolute() || prog.chars().any(std::path::is_separator) {
        return is_executable_file(candidate);
    }
    dirs.iter().any(|dir| is_executable_file(&dir.join(prog)))
}

pub fn apply_theme(terminal: &mut Terminal<'_>, theme: &crate::Theme) -> Result<()> {
    for (idx, rgb) in theme.palette_rgb()?.iter().enumerate() {
        let seq = format!(
            "\x1b]4;{idx};rgb:{:02x}/{:02x}/{:02x}\x1b\\",
            rgb[0], rgb[1], rgb[2]
        );
        terminal.vt_write(seq.as_bytes());
    }

    let fg_rgb = theme.foreground_rgb()?;
    let fg = format!(
        "\x1b]10;rgb:{:02x}/{:02x}/{:02x}\x1b\\",
        fg_rgb[0], fg_rgb[1], fg_rgb[2]
    );
    terminal.vt_write(fg.as_bytes());

    let bg_rgb = theme.background_rgb()?;
    let bg = format!(
        "\x1b]11;rgb:{:02x}/{:02x}/{:02x}\x1b\\",
        bg_rgb[0], bg_rgb[1], bg_rgb[2]
    );
    terminal.vt_write(bg.as_bytes());

    let cursor_rgb = theme.cursor_rgb()?;
    let cursor = format!(
        "\x1b]12;rgb:{:02x}/{:02x}/{:02x}\x1b\\",
        cursor_rgb[0], cursor_rgb[1], cursor_rgb[2]
    );
    terminal.vt_write(cursor.as_bytes());

    if let Some(selection_rgb) = theme.selection_rgb()? {
        let selection_seq = format!(
            "\x1b]17;rgb:{:02x}/{:02x}/{:02x}\x1b\\",
            selection_rgb[0], selection_rgb[1], selection_rgb[2]
        );
        terminal.vt_write(selection_seq.as_bytes());
    }

    info!(theme = ?theme.name, "applied terminal theme");
    Ok(())
}

// ---------------------------------------------------------------------------
// Timeline construction
// ---------------------------------------------------------------------------

pub(crate) struct Scheduled {
    pub(crate) at: Duration,
    pub(crate) event: Event,
}

pub(crate) fn build_timeline(
    events: &[Event],
    settings: &Settings,
    cell_width_px: u32,
    cell_height_px: u32,
) -> (Vec<Scheduled>, Vec<MouseSegment>, Duration) {
    let mut out = Vec::new();
    let mut mouse_segments = Vec::new();
    let mut cursor = Duration::ZERO;
    let speed = settings.playback_speed.max(0.01);
    let scale = |d: Duration| Duration::from_secs_f64(d.as_secs_f64() / f64::from(speed));

    for ev in events {
        match ev {
            Event::Type { text, delay } => {
                let per = scale(*delay);
                for (i, ch) in text.chars().enumerate() {
                    if i > 0 {
                        cursor += per;
                    }
                    out.push(Scheduled {
                        at: cursor,
                        event: Event::Type {
                            text: ch.to_string(),
                            delay: Duration::ZERO,
                        },
                    });
                }
                if !text.is_empty() {
                    cursor += per;
                }
            }
            Event::Sleep(d) => cursor += scale(*d),
            Event::Key {
                key,
                action,
                count,
                delay,
            } => {
                let per = scale(*delay);
                for i in 0..(*count).max(1) {
                    if i > 0 {
                        cursor += per;
                    }
                    out.push(Scheduled {
                        at: cursor,
                        event: Event::Key {
                            key: key.clone(),
                            action: *action,
                            count: 1,
                            delay: Duration::ZERO,
                        },
                    });
                }
            }
            Event::Click {
                col,
                row,
                mods,
                delay,
            } => {
                schedule_click(
                    &mut out,
                    &mut mouse_segments,
                    &mut cursor,
                    MouseButton::Left,
                    *col,
                    *row,
                    *mods,
                    scale(*delay),
                );
            }
            Event::RightClick {
                col,
                row,
                mods,
                delay,
            } => {
                schedule_click(
                    &mut out,
                    &mut mouse_segments,
                    &mut cursor,
                    MouseButton::Right,
                    *col,
                    *row,
                    *mods,
                    scale(*delay),
                );
            }
            Event::DoubleClick {
                col,
                row,
                mods,
                delay,
            } => {
                let per = scale(*delay);
                for i in 0..2 {
                    if i > 0 {
                        cursor += per;
                    }
                    schedule_click(
                        &mut out,
                        &mut mouse_segments,
                        &mut cursor,
                        MouseButton::Left,
                        *col,
                        *row,
                        *mods,
                        per,
                    );
                }
            }
            Event::MouseScroll {
                col,
                row,
                direction,
                mods,
                delay,
            } => {
                let per = scale(*delay);
                let btn = match direction {
                    crate::script::ScrollDirection::Up => MouseButton::WheelUp,
                    crate::script::ScrollDirection::Down => MouseButton::WheelDown,
                };
                mouse_segments.push(MouseSegment {
                    start_time: cursor,
                    end_time: cursor + per,
                    start_col: f32::from(*col),
                    start_row: f32::from(*row),
                    end_col: f32::from(*col),
                    end_row: f32::from(*row),
                    state: MouseState::Moving,
                });
                // Terminal mouse protocols emit only `Press` for scroll wheel ticks.
                out.push(Scheduled {
                    at: cursor,
                    event: Event::MouseInput {
                        action: MouseAction::Press,
                        button: Some(btn),
                        col: *col,
                        row: *row,
                        pixel_coords: None,
                        mods: *mods,
                    },
                });
                cursor += per;
            }
            Event::MouseDrag {
                coords,
                mods,
                delay,
                easing,
            } => {
                schedule_mouse_path(
                    &mut out,
                    &mut mouse_segments,
                    &mut cursor,
                    coords,
                    *mods,
                    *delay,
                    *easing,
                    true,
                    settings,
                    cell_width_px,
                    cell_height_px,
                    &scale,
                );
            }
            Event::MouseMove {
                coords,
                mods,
                delay,
                easing,
            } => {
                schedule_mouse_path(
                    &mut out,
                    &mut mouse_segments,
                    &mut cursor,
                    coords,
                    *mods,
                    *delay,
                    *easing,
                    false,
                    settings,
                    cell_width_px,
                    cell_height_px,
                    &scale,
                );
            }
            Event::MouseInput { .. }
            | Event::Wait { .. }
            | Event::Screenshot(_)
            | Event::Copy(_)
            | Event::Paste
            | Event::Hide
            | Event::Show
            | Event::Resize { .. }
            | Event::FocusIn
            | Event::FocusOut => out.push(Scheduled {
                at: cursor,
                event: ev.clone(),
            }),
        }
    }
    (out, mouse_segments, cursor)
}

#[allow(clippy::too_many_arguments)]
fn schedule_click(
    out: &mut Vec<Scheduled>,
    mouse_segments: &mut Vec<MouseSegment>,
    cursor: &mut Duration,
    button: MouseButton,
    col: u16,
    row: u16,
    mods: ModSet,
    per: Duration,
) {
    mouse_segments.push(MouseSegment {
        start_time: *cursor,
        end_time: *cursor + per,
        start_col: f32::from(col),
        start_row: f32::from(row),
        end_col: f32::from(col),
        end_row: f32::from(row),
        state: MouseState::Clicking,
    });
    out.push(Scheduled {
        at: *cursor,
        event: Event::MouseInput {
            action: MouseAction::Press,
            button: Some(button),
            col,
            row,
            pixel_coords: None,
            mods,
        },
    });
    *cursor += per;
    out.push(Scheduled {
        at: *cursor,
        event: Event::MouseInput {
            action: MouseAction::Release,
            button: Some(button),
            col,
            row,
            pixel_coords: None,
            mods,
        },
    });
}

#[allow(clippy::too_many_arguments)]
fn schedule_mouse_path(
    out: &mut Vec<Scheduled>,
    mouse_segments: &mut Vec<MouseSegment>,
    cursor: &mut Duration,
    coords: &[(u16, u16)],
    mods: ModSet,
    delay: Duration,
    easing: Option<StandardEasing>,
    is_drag: bool,
    settings: &Settings,
    cell_width_px: u32,
    cell_height_px: u32,
    scale: &impl Fn(Duration) -> Duration,
) {
    let spline = generate_spline_points_f32(coords);
    if spline.is_empty() {
        return;
    }

    let total_dist: f32 = coords
        .windows(2)
        .map(|w| {
            ((f32::from(w[1].0) - f32::from(w[0].0)).powi(2)
                + (f32::from(w[1].1) - f32::from(w[0].1)).powi(2))
            .sqrt()
        })
        .sum();
    let per = scale(delay);
    let is_custom_delay = delay != settings.typing_speed;
    let total_dur = if is_custom_delay {
        per
    } else {
        per * total_dist.ceil().max(1.0) as u32
    };
    let start_cursor = *cursor;

    // Build cumulative arc-length table along `spline` so we can sample
    // uniformly in monotonic *time* `t ∈ [0, 1]` and evaluate `u = ease(t)`.
    // Sampling in time prevents `Duration::mul_f32` panics on negative
    // overshooting easings (`InBack`, `InOutElastic`) and ensures timestamps
    // are strictly non-decreasing.
    let mut cum_len = Vec::with_capacity(spline.len());
    cum_len.push(0.0f32);
    for w in spline.windows(2) {
        let seg_len = ((w[1].0 - w[0].0).powi(2) + (w[1].1 - w[0].1).powi(2)).sqrt();
        cum_len.push(cum_len.last().copied().unwrap_or(0.0) + seg_len);
    }
    let arc_total = cum_len.last().copied().unwrap_or(0.0);

    let sample_at = |u_raw: f32| -> (f32, f32) {
        let u = u_raw.clamp(0.0, 1.0);
        if arc_total <= f32::EPSILON || spline.len() == 1 {
            return spline[0];
        }
        let target = u * arc_total;
        let idx = cum_len
            .partition_point(|&d| d < target)
            .clamp(1, spline.len() - 1);
        let d0 = cum_len[idx - 1];
        let d1 = cum_len[idx];
        let frac = if (d1 - d0) > f32::EPSILON {
            ((target - d0) / (d1 - d0)).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let (x0, y0) = spline[idx - 1];
        let (x1, y1) = spline[idx];
        (
            (x0 + frac * (x1 - x0)).max(0.0),
            (y0 + frac * (y1 - y0)).max(0.0),
        )
    };

    use easing_function::Easing;
    let ease_func = easing.unwrap_or(StandardEasing::InOutCubic);
    let steps = spline.len().saturating_sub(1).max(1);

    let mut samples = Vec::with_capacity(steps + 1);
    for step in 0..=steps {
        let t = step as f32 / steps as f32;
        let at = start_cursor + total_dur.mul_f32(t);
        let pos = sample_at(ease_func.ease(t));
        samples.push((at, pos));
    }

    let cw = cell_width_px.max(1) as f32;
    let ch = cell_height_px.max(1) as f32;
    // Map fractional cell coordinates `(fx, fy)` to pixel coordinates such that
    // integer `(col, row)` maps to the cell center and `px / cell_w == fx.round()`.
    let cell_to_px = |fx: f32, fy: f32| -> (u16, u16) {
        let px = (fx * cw + cw * 0.5).floor().clamp(0.0, f32::from(u16::MAX)) as u16;
        let py = (fy * ch + ch * 0.5).floor().clamp(0.0, f32::from(u16::MAX)) as u16;
        (px, py)
    };

    let (x0, y0) = samples[0].1;
    let col0 = x0.round() as u16;
    let row0 = y0.round() as u16;
    let px0 = cell_to_px(x0, y0);
    let button = if is_drag {
        Some(MouseButton::Left)
    } else {
        None
    };

    out.push(Scheduled {
        at: start_cursor,
        event: Event::MouseInput {
            action: if is_drag {
                MouseAction::Press
            } else {
                MouseAction::Motion
            },
            button,
            col: col0,
            row: row0,
            pixel_coords: Some(px0),
            mods,
        },
    });

    let seg_state = if is_drag {
        MouseState::Dragging
    } else {
        MouseState::Moving
    };
    for w in samples.windows(2) {
        mouse_segments.push(MouseSegment {
            start_time: w[0].0,
            end_time: w[1].0,
            start_col: w[0].1.0,
            start_row: w[0].1.1,
            end_col: w[1].1.0,
            end_row: w[1].1.1,
            state: seg_state,
        });
    }

    // Emit sub-cell pixel motion steps whenever the pixel position changes.
    // `MouseTranslator` enables `track_last_cell(true)`, so cell-based mouse
    // modes (SGR 1006, X10, etc.) automatically suppress duplicate same-cell
    // motions while SGR-Pixels (mode 1016) receives smooth pixel trajectories.
    let mut last_scheduled_px = px0;
    for &(at, (x, y)) in samples.iter().skip(1) {
        let px = cell_to_px(x, y);
        if px != last_scheduled_px {
            let col = x.round() as u16;
            let row = y.round() as u16;
            out.push(Scheduled {
                at,
                event: Event::MouseInput {
                    action: MouseAction::Motion,
                    button,
                    col,
                    row,
                    pixel_coords: Some(px),
                    mods,
                },
            });
            last_scheduled_px = px;
        }
    }

    let (t_last, (x_last, y_last)) = *samples.last().unwrap();
    if is_drag {
        mouse_segments.push(MouseSegment {
            start_time: t_last,
            end_time: t_last + per,
            start_col: x_last,
            start_row: y_last,
            end_col: x_last,
            end_row: y_last,
            state: MouseState::Clicking,
        });
        *cursor = t_last + per;
        out.push(Scheduled {
            at: *cursor,
            event: Event::MouseInput {
                action: MouseAction::Release,
                button: Some(MouseButton::Left),
                col: x_last.round() as u16,
                row: y_last.round() as u16,
                pixel_coords: Some(cell_to_px(x_last, y_last)),
                mods,
            },
        });
    } else {
        *cursor = t_last;
    }
}

fn generate_spline_points_f32(coords: &[(u16, u16)]) -> Vec<(f32, f32)> {
    if coords.is_empty() {
        return Vec::new();
    }
    if coords.len() == 1 {
        return vec![(f32::from(coords[0].0), f32::from(coords[0].1))];
    }

    let mut out = Vec::new();
    let m = coords.len();

    for i in 0..m - 1 {
        let p1 = (f32::from(coords[i].0), f32::from(coords[i].1));
        let p2 = (f32::from(coords[i + 1].0), f32::from(coords[i + 1].1));
        let p0 = if i == 0 {
            p1
        } else {
            (f32::from(coords[i - 1].0), f32::from(coords[i - 1].1))
        };
        let p3 = if i + 2 >= m {
            p2
        } else {
            (f32::from(coords[i + 2].0), f32::from(coords[i + 2].1))
        };

        let dist = ((p2.0 - p1.0).powi(2) + (p2.1 - p1.1).powi(2)).sqrt();
        let steps = (dist * 4.0).ceil() as usize;
        let steps = steps.max(10);

        for step in 0..steps {
            let u = step as f32 / steps as f32;

            let x = 0.5
                * ((2.0 * p1.0)
                    + (-p0.0 + p2.0) * u
                    + (2.0 * p0.0 - 5.0 * p1.0 + 4.0 * p2.0 - p3.0) * u.powi(2)
                    + (-p0.0 + 3.0 * p1.0 - 3.0 * p2.0 + p3.0) * u.powi(3));
            let y = 0.5
                * ((2.0 * p1.1)
                    + (-p0.1 + p2.1) * u
                    + (2.0 * p0.1 - 5.0 * p1.1 + 4.0 * p2.1 - p3.1) * u.powi(2)
                    + (-p0.1 + 3.0 * p1.1 - 3.0 * p2.1 + p3.1) * u.powi(3));

            out.push((x.max(0.0), y.max(0.0)));
        }
    }

    let final_pt = (f32::from(coords[m - 1].0), f32::from(coords[m - 1].1));
    out.push(final_pt);
    out
}

// ---------------------------------------------------------------------------
// Event execution
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct WaitState {
    scope: WaitScope,
    pattern: String,
    deadline: Duration,
    started_at: Duration,
    re: Regex,
}

struct ExecuteContext<'a, 't> {
    pty: &'a Pty,
    translator: &'a mut KeyTranslator<'t>,
    mouse_translator: &'a mut MouseTranslator<'t>,
    terminal: &'a mut Terminal<'t>,
    opts: &'a ViewportConfig,
    current_cols: &'a mut u16,
    current_rows: &'a mut u16,
    shared_size: &'a SharedTerminalSize,
    hidden: &'a mut bool,
    wait_state: &'a mut Option<WaitState>,
    clipboard: &'a mut String,
    pending_screenshots: &'a mut Vec<PathBuf>,
    start: Instant,
}

pub(crate) fn encode_paste_bytes(text: &str, terminal: &Terminal<'_>) -> Vec<u8> {
    let bracketed = terminal.mode(Mode::BRACKETED_PASTE).unwrap_or(false);
    if bracketed {
        let sanitized = text.replace("\x1b[201~", "");
        let mut out = Vec::with_capacity(sanitized.len() + 12);
        out.extend_from_slice(b"\x1b[200~");
        out.extend_from_slice(sanitized.as_bytes());
        out.extend_from_slice(b"\x1b[201~");
        out
    } else {
        text.replace("\r\n", "\r").replace('\n', "\r").into_bytes()
    }
}

fn execute_event(event: &Event, ctx: &mut ExecuteContext<'_, '_>) -> Result<()> {
    match event {
        Event::Type { text, .. } => {
            ctx.pty.write(text.as_bytes());
        }
        Event::Key { key, action, .. } => {
            warn_if_kitty_extended_required(key, *action, ctx.terminal)?;
            let bytes = ctx.translator.encode(key, *action, ctx.terminal)?;
            if !bytes.is_empty() {
                ctx.pty.write(bytes);
            } else if let NamedKey::Space = key.key {
                ctx.pty.write(b" ");
            }
        }
        Event::Sleep(_) => {}
        Event::Wait {
            scope,
            timeout,
            pattern,
        } => {
            let now = ctx.start.elapsed();
            let re =
                Regex::new(pattern).with_context(|| format!("invalid Wait regex `{pattern}`"))?;
            *ctx.wait_state = Some(WaitState {
                scope: *scope,
                pattern: pattern.clone(),
                deadline: now + *timeout,
                started_at: now,
                re,
            });
        }
        Event::Screenshot(path) => {
            ctx.pending_screenshots.push(PathBuf::from(path));
        }
        Event::Copy(text) => *ctx.clipboard = text.clone(),
        Event::Paste => {
            let payload = encode_paste_bytes(ctx.clipboard, ctx.terminal);
            ctx.pty.write(&payload);
        }
        Event::Hide => *ctx.hidden = true,
        Event::Show => *ctx.hidden = false,
        Event::Resize { cols, rows } => {
            let cols = *cols;
            let rows = *rows;
            *ctx.current_cols = cols;
            *ctx.current_rows = rows;
            ctx.shared_size.set(cols, rows);
            ctx.terminal
                .resize(cols, rows, ctx.opts.cell_width_px, ctx.opts.cell_height_px)
                .context("resizing libghostty terminal")?;
            let px_w = u32::from(cols)
                .saturating_mul(ctx.opts.cell_width_px)
                .min(u32::from(u16::MAX)) as u16;
            let px_h = u32::from(rows)
                .saturating_mul(ctx.opts.cell_height_px)
                .min(u32::from(u16::MAX)) as u16;
            ctx.pty.resize(PtySize {
                cols,
                rows,
                px_w,
                px_h,
            });
            debug!(cols, rows, px_w, px_h, "resized terminal and pty");
        }
        Event::FocusIn | Event::FocusOut => {
            if ctx.terminal.mode(Mode::FOCUS_EVENT).unwrap_or(false) {
                let fe = if matches!(event, Event::FocusIn) {
                    FocusEvent::Gained
                } else {
                    FocusEvent::Lost
                };
                let mut buf = [0u8; 8];
                let n = fe.encode(&mut buf)?;
                ctx.pty.write(&buf[..n]);
            } else {
                debug!(
                    ?event,
                    "focus reporting (mode 1004) disabled; skipping focus event"
                );
            }
        }
        Event::MouseInput {
            action,
            button,
            col,
            row,
            pixel_coords,
            mods,
        } => {
            let bytes = ctx.mouse_translator.encode(
                MouseEncodeRequest {
                    action: *action,
                    button: *button,
                    col: *col,
                    row: *row,
                    pixel_coords: *pixel_coords,
                    mods: *mods,
                    cols: *ctx.current_cols,
                    rows: *ctx.current_rows,
                    cell_width_px: ctx.opts.cell_width_px,
                    cell_height_px: ctx.opts.cell_height_px,
                },
                ctx.terminal,
            )?;
            if !bytes.is_empty() {
                ctx.pty.write(bytes);
            }
        }
        Event::Click { .. }
        | Event::RightClick { .. }
        | Event::DoubleClick { .. }
        | Event::MouseDrag { .. }
        | Event::MouseMove { .. }
        | Event::MouseScroll { .. } => {
            // Expanded in timeline construction.
        }
    }
    Ok(())
}

fn key_requires_kitty_extended(spec: &crate::script::KeySpec, action: KeyAction) -> bool {
    action == KeyAction::Release || spec.mods.super_key
}

fn warn_if_kitty_extended_required(
    spec: &crate::script::KeySpec,
    action: KeyAction,
    terminal: &Terminal<'_>,
) -> Result<()> {
    if !key_requires_kitty_extended(spec, action) {
        return Ok(());
    }
    let kitty_flags = terminal.kitty_keyboard_flags()?;
    if kitty_flags.is_empty() || kitty_flags == KittyKeyFlags::DISABLED {
        warn!(
            ?spec,
            ?action,
            "key event likely requires kitty extended keyboard protocol, but kitty mode is disabled"
        );
    }
    Ok(())
}

fn write_screenshot(frame: &RawFrame, script: &Script, path: &std::path::Path) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating screenshot directory {}", parent.display()))?;
    }

    let ext = path.extension().and_then(|ext| ext.to_str()).unwrap_or("");
    if ext.eq_ignore_ascii_case("png") {
        let render_opts = crate::RenderOptions {
            font_path: script.settings.font_family.clone(),
            font_size: script.settings.font_size,
            line_height: script.settings.line_height,
            letter_spacing: script.settings.letter_spacing,
            frame_style: FrameStyle {
                canvas_width_px: script.settings.resolved_canvas_width(),
                canvas_height_px: script.settings.resolved_canvas_height(),
                padding_px: script.settings.padding,
                margin_px: script.settings.margin,
                margin_fill: script.settings.margin_fill,
                window_bar: script.settings.window_bar,
                window_bar_size_px: script.settings.window_bar_size,
                border_radius_px: script.settings.border_radius,
                window_shadow: script.settings.window_shadow,
            },
            no_system_fonts: false,
            theme: script.settings.theme.clone(),
            window_bar_title: script.settings.window_bar_title.clone(),
            window_bar_font_family: script.settings.window_bar_font_family.clone(),
            window_bar_font_size: script.settings.window_bar_font_size,
        };
        crate::render_gif::render_png_frame(frame, &render_opts, path)
            .with_context(|| format!("writing screenshot {}", path.display()))
    } else if ext.eq_ignore_ascii_case("svg") || ext.eq_ignore_ascii_case("svgz") {
        let cfg = derive_options(&script.settings);
        let svg_opts = crate::render_svg::SvgOptions {
            font_path: script.settings.font_family.clone(),
            font_size: script.settings.font_size,
            is_screenshot: true,
            window_bar_title: script.settings.window_bar_title.clone(),
            window_bar_font_family: script.settings.window_bar_font_family.clone(),
            window_bar_font_size: script.settings.window_bar_font_size,
            ..Default::default()
        };
        let s = crate::render_svg::render_svg_frame_to_string(frame, cfg, &svg_opts)?;
        let is_svgz = ext.eq_ignore_ascii_case("svgz");
        let file =
            std::fs::File::create(path).with_context(|| format!("create {}", path.display()))?;
        if is_svgz {
            use flate2::Compression;
            use flate2::write::GzEncoder;
            use std::io::Write;
            let mut encoder = GzEncoder::new(file, Compression::best());
            encoder
                .write_all(s.as_bytes())
                .with_context(|| format!("writing gzipped {}", path.display()))?;
            encoder.finish().context("finalising gzip compression")?;
        } else {
            use std::io::Write;
            let mut writer = std::io::BufWriter::new(file);
            writer
                .write_all(s.as_bytes())
                .with_context(|| format!("writing {}", path.display()))?;
        }
        Ok(())
    } else if ext.eq_ignore_ascii_case("json") {
        let cfg = derive_options(&script.settings);
        let mut images = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for pl in &frame.image_placements {
            if seen.insert(pl.image_key)
                && let Some(img) = frame.images.get(&pl.image_key)
                && let Ok(png_base64) =
                    crate::kitty::encode_rgba_crop_to_png_base64(img, 0, 0, img.width, img.height)
            {
                images.push(RecordedImage {
                    key: pl.image_key,
                    width: img.width,
                    height: img.height,
                    png_base64,
                });
            }
        }
        let rec = crate::recording::Recording {
            cols: frame.cols,
            rows: frame.rows,
            framerate: script.settings.framerate,
            cell_width_px: cfg.cell_width_px,
            cell_height_px: cfg.cell_height_px,
            font_size_px: cfg.font_size_px,
            char_height_px: cfg.char_height_px,
            ascent_px: cfg.ascent_px,
            letter_spacing: cfg.letter_spacing,
            frame_style: cfg.frame_style,
            render_settings: Some(crate::recording::RecordingRenderSettings::from_settings(
                &script.settings,
            )),
            images,
            child_exit_status: None,
            wait_timeouts: 0,
            frames: vec![crate::recording::Frame::Key {
                t_ms: 0,
                cols: None,
                rows: None,
                cursor: frame.cursor,
                default_fg: frame.default_fg,
                default_bg: frame.default_bg,
                cursor_color: frame.cursor_color,
                cursor_accent: frame.cursor_accent,
                mouse_cursor: frame.mouse_cursor,
                title: frame.title.clone(),
                image_placements: frame.image_placements.clone(),
                cells: frame.cells.clone(),
            }],
        };
        let s = serde_json::to_string_pretty(&rec)
            .context("serializing screenshot recording to JSON")?;
        std::fs::write(path, s.as_bytes())
            .with_context(|| format!("writing screenshot {}", path.display()))?;
        Ok(())
    } else if ext.eq_ignore_ascii_case("txt") || ext.eq_ignore_ascii_case("ascii") {
        let cols = frame.cols as usize;
        let rows = frame.rows as usize;
        let mut content = String::new();

        for r in 0..rows {
            let mut last_active = None;
            for c in (0..cols).rev() {
                if !frame.cells[r * cols + c].text.is_empty() {
                    last_active = Some(c);
                    break;
                }
            }

            if let Some(limit) = last_active {
                for c in 0..=limit {
                    let cell = &frame.cells[r * cols + c];
                    if !cell.text.is_empty() {
                        content.push_str(&cell.text);
                    } else {
                        let prev_is_wide = if c > 0 {
                            let prev_cell = &frame.cells[r * cols + (c - 1)];
                            prev_cell
                                .text
                                .chars()
                                .next()
                                .is_some_and(|ch| ch.width() == Some(2))
                        } else {
                            false
                        };
                        if !prev_is_wide {
                            content.push(' ');
                        }
                    }
                }
            }
            content.push('\n');
        }

        std::fs::write(path, content.as_bytes())
            .with_context(|| format!("writing screenshot {}", path.display()))?;
        Ok(())
    } else {
        anyhow::bail!("Unsupported screenshot extension: {ext}");
    }
}

fn matches_wait(term: &Terminal<'_>, w: &WaitState) -> Result<bool> {
    let text = read_screen_text(term, w.scope)?;
    Ok(w.re.is_match(&text))
}

fn read_screen_text(term: &Terminal<'_>, scope: WaitScope) -> Result<String> {
    // Use grid_ref for direct cell access so we do not perturb the main
    // RenderState's dirty tracking during Wait polling.
    let rows = u32::from(term.rows()?);
    let cols = term.cols()?;
    let mut last_line = String::new();
    let mut all = String::new();
    let mut line = String::new();
    let mut buf = vec!['\0'; 16];

    for row in 0..rows {
        line.clear();
        for col in 0..cols {
            let gref = term.grid_ref(Point::Viewport(Coordinate { x: col, y: row }))?;
            if let Ok(cell) = gref.cell()
                && matches!(cell.wide(), Ok(CellWide::SpacerTail))
            {
                // Continuation cell of a 2-column wide character — do not emit an extra space.
                continue;
            }

            loop {
                match gref.graphemes(&mut buf) {
                    Ok(0) => {
                        line.push(' ');
                        break;
                    }
                    Ok(n) => {
                        for &ch in &buf[..n] {
                            line.push(ch);
                        }
                        break;
                    }
                    Err(GhosttyError::OutOfSpace { required }) => {
                        buf.resize(required.max(buf.len() * 2), '\0');
                    }
                    Err(_) => {
                        line.push(' ');
                        break;
                    }
                }
            }
        }
        let trimmed = line.trim_end();
        if !trimmed.is_empty() {
            last_line = trimmed.to_string();
        }
        all.push_str(trimmed);
        all.push('\n');
    }
    Ok(match scope {
        WaitScope::Line => last_line,
        WaitScope::Screen => all,
    })
}

// ---------------------------------------------------------------------------
// Frame capture
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
pub fn capture<'a>(
    render_state: &mut RenderState<'a>,
    row_it: &mut RowIterator<'a>,
    cell_it: &mut CellIterator<'a>,
    kitty_capture: &mut KittyCaptureState<'a>,
    terminal: &mut Terminal<'a>,
    at: Duration,
    cols: u16,
    rows: u16,
    cell_width_px: u32,
    cell_height_px: u32,
    cursor_blink: bool,
    last_cursor_moved_at: &mut Option<Duration>,
    prev_cursor_pos: &mut Option<(u16, u16)>,
    cursor_accent: Option<[u8; 3]>,
) -> Result<(RawFrame, Option<(u16, u16)>)> {
    if let Ok(mut graphics) = terminal.kitty_graphics() {
        let _ = graphics.tick_animation(at.as_millis() as u64);
    }
    let snap = render_state.update(terminal)?;
    let (image_placements, images) =
        kitty_capture.capture_placements(terminal, &snap, cell_width_px, cell_height_px)?;
    let colors = snap.colors()?;
    let default_fg = rgb_to_arr(colors.foreground);
    let default_bg = rgb_to_arr(colors.background);
    let cursor_color = colors.cursor.map(rgb_to_arr);

    let total = (cols as usize) * (rows as usize);
    let mut cells: Vec<CellSnap> = Vec::with_capacity(total);
    cells.resize_with(total, || CellSnap::blank(default_fg, default_bg));

    let mut row_iter = row_it.update(&snap)?;
    let mut row = 0u16;
    while let Some(rowit) = row_iter.next() {
        if row >= rows {
            break;
        }
        let mut cell_iter = cell_it.update(rowit)?;
        let mut col = 0u16;
        while let Some(cell) = cell_iter.next() {
            if col >= cols {
                break;
            }
            let idx = (row as usize) * (cols as usize) + (col as usize);
            let glen = cell.graphemes_len()?;
            let text = if glen > 0 {
                let mut s = String::new();
                cell.graphemes_utf8(&mut s)?;
                s
            } else {
                String::new()
            };
            let fg = cell.fg_color()?.map(rgb_to_arr).unwrap_or(default_fg);
            let bg = cell.bg_color()?.map(rgb_to_arr).unwrap_or(default_bg);
            let style = cell.style()?;
            let mut flags = 0u8;
            if style.bold {
                flags |= style_flags::BOLD;
            }
            if style.italic {
                flags |= style_flags::ITALIC;
            }
            if style.inverse {
                flags |= style_flags::INVERSE;
            }
            if style.strikethrough {
                flags |= style_flags::STRIKETHROUGH;
            }
            if style.faint {
                flags |= style_flags::DIM;
            }
            if !matches!(style.underline, libghostty_vt::style::Underline::None) {
                flags |= style_flags::UNDERLINE;
            }
            cells[idx] = CellSnap {
                text,
                fg,
                bg,
                flags,
            };
            col += 1;
        }
        row += 1;
    }

    let raw_cursor_pos = if snap.cursor_visible()? {
        snap.cursor_viewport()?.map(|vp| (vp.x, vp.y))
    } else {
        None
    };

    if let Some(pos) = raw_cursor_pos {
        if *prev_cursor_pos != Some(pos) {
            *last_cursor_moved_at = Some(at);
        }
        *prev_cursor_pos = Some(pos);
    } else {
        *prev_cursor_pos = None;
    }

    let cursor = if let Some(pos) = raw_cursor_pos {
        if !cursor_blink {
            Some(pos)
        } else {
            match *last_cursor_moved_at {
                None => cursor_visible_at(at).then_some(pos),
                Some(moved_at) => {
                    let time_since_move = at.saturating_sub(moved_at);
                    if time_since_move < CURSOR_BLINK_RESTART_DELAY {
                        Some(pos)
                    } else {
                        let blink_t = time_since_move - CURSOR_BLINK_RESTART_DELAY;
                        cursor_visible_at(blink_t).then_some(pos)
                    }
                }
            }
        }
    } else {
        None
    };

    let title = terminal
        .title()
        .ok()
        .map(|s| String::from_utf8_lossy(s).into_owned());

    Ok((
        RawFrame {
            t_ms: at.as_millis() as u32,
            cols,
            rows,
            cells,
            cursor,
            default_fg,
            default_bg,
            cursor_color,
            cursor_accent,
            mouse_cursor: None,
            title,
            image_placements,
            images,
        },
        raw_cursor_pos,
    ))
}

const CURSOR_BLINK_RESTART_DELAY: Duration = Duration::from_millis(300);

fn cursor_visible_at(at: Duration) -> bool {
    const CURSOR_BLINK_HALF_PERIOD_MS: u128 = 300;
    (at.as_millis() / CURSOR_BLINK_HALF_PERIOD_MS).is_multiple_of(2)
}

fn rgb_to_arr(c: Rgb) -> [u8; 3] {
    [c.r, c.g, c.b]
}

// ---------------------------------------------------------------------------
// Scheduling helpers
// ---------------------------------------------------------------------------

fn compute_next_deadline(
    now: Duration,
    wait: Option<&WaitState>,
    next_event: Option<&Scheduled>,
    next_frame: Duration,
    total: Duration,
) -> Duration {
    let mut next = next_frame;
    if wait.is_none() {
        next = next.min(total + Duration::from_millis(1));
    }
    if let Some(w) = wait {
        next = next.min(w.deadline);
    } else if let Some(ev) = next_event {
        next = next.min(ev.at);
    }
    next.max(now)
}

// ---------------------------------------------------------------------------
// Terminal mode & state transition logging
// ---------------------------------------------------------------------------

pub fn format_kitty_flags(flags: KittyKeyFlags) -> String {
    if flags.is_empty() || flags == KittyKeyFlags::DISABLED {
        return "disabled".to_string();
    }
    let mut parts = Vec::new();
    if flags.contains(KittyKeyFlags::DISAMBIGUATE) {
        parts.push("DISAMBIGUATE");
    }
    if flags.contains(KittyKeyFlags::REPORT_EVENTS) {
        parts.push("REPORT_EVENTS");
    }
    if flags.contains(KittyKeyFlags::REPORT_ALTERNATES) {
        parts.push("REPORT_ALTERNATES");
    }
    if flags.contains(KittyKeyFlags::REPORT_ALL) {
        parts.push("REPORT_ALL");
    }
    if flags.contains(KittyKeyFlags::REPORT_ASSOCIATED) {
        parts.push("REPORT_ASSOCIATED");
    }
    if parts.is_empty() {
        parts.push("UNKNOWN");
    }
    parts.join("+")
}

#[derive(Default)]
pub struct TerminalStateTracker {
    prev_mouse_capture: Option<String>,
    prev_kitty_flags: Option<KittyKeyFlags>,
    prev_mouse_shape: Option<libghostty_vt::mouse::Shape>,
    prev_screen: Option<libghostty_vt::screen::Screen>,
    prev_bracketed_paste: Option<bool>,
    prev_focus_reporting: Option<bool>,
    prev_cursor_visible: Option<bool>,
}

impl TerminalStateTracker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn update_and_log(&mut self, terminal: &Terminal<'_>) {
        // 1. Mouse capture
        let x10 = terminal.mode(Mode::X10_MOUSE).unwrap_or(false);
        let normal = terminal.mode(Mode::NORMAL_MOUSE).unwrap_or(false);
        let button = terminal.mode(Mode::BUTTON_MOUSE).unwrap_or(false);
        let any = terminal.mode(Mode::ANY_MOUSE).unwrap_or(false);

        let base_mode = if any {
            "Click+Drag+Move+Scroll"
        } else if button {
            "Click+Drag+Scroll"
        } else if normal {
            "Click+Scroll"
        } else if x10 {
            "Click (X10)"
        } else {
            "disabled"
        };

        let mouse_capture = if base_mode != "disabled" {
            let format = if terminal.mode(Mode::SGR_PIXELS_MOUSE).unwrap_or(false) {
                Some("Pixel Coords")
            } else if terminal.mode(Mode::SGR_MOUSE).unwrap_or(false) {
                Some("SGR Coords")
            } else if terminal.mode(Mode::URXVT_MOUSE).unwrap_or(false) {
                Some("URXVT Coords")
            } else if terminal.mode(Mode::UTF8_MOUSE).unwrap_or(false) {
                Some("UTF-8 Coords")
            } else {
                None
            };

            if let Some(fmt) = format {
                format!("{base_mode} ({fmt}) events")
            } else {
                format!("{base_mode} events")
            }
        } else {
            "disabled".to_string()
        };

        if self.prev_mouse_capture.as_ref() != Some(&mouse_capture) {
            if self.prev_mouse_capture.is_some() || mouse_capture != "disabled" {
                info!("Program changed mouse capture to: {mouse_capture}");
            }
            self.prev_mouse_capture = Some(mouse_capture);
        }

        // 2. Kitty keyboard protocol flags
        if let Ok(flags) = terminal.kitty_keyboard_flags()
            && self.prev_kitty_flags != Some(flags)
        {
            if self.prev_kitty_flags.is_some() {
                if flags.is_empty() || flags == KittyKeyFlags::DISABLED {
                    info!("Program disabled kitty keyboard protocol");
                } else {
                    info!(
                        "Program enabled kitty keyboard protocol: {}",
                        format_kitty_flags(flags)
                    );
                }
            } else if !flags.is_empty() && flags != KittyKeyFlags::DISABLED {
                info!(
                    "Program enabled kitty keyboard protocol: {}",
                    format_kitty_flags(flags)
                );
            }
            self.prev_kitty_flags = Some(flags);
        }

        // 3. Mouse pointer shape (OSC 22 tracked natively by libghostty-vt)
        if let Ok(shape) = terminal.mouse_shape()
            && self.prev_mouse_shape != Some(shape)
        {
            if self.prev_mouse_shape.is_some() {
                info!("Program changed mouse pointer shape to: {shape:?}");
            }
            self.prev_mouse_shape = Some(shape);
        }

        // 4. Screen buffer
        if let Ok(screen) = terminal.active_screen()
            && self.prev_screen != Some(screen)
        {
            if self.prev_screen.is_some() {
                let screen_name = match screen {
                    libghostty_vt::screen::Screen::Primary => "Primary Screen",
                    libghostty_vt::screen::Screen::Alternate => "Alternate Screen",
                };
                info!("Program changed screen buffer to: {screen_name}");
            }
            self.prev_screen = Some(screen);
        }

        // 5. Bracketed paste
        let bracketed_paste = terminal.mode(Mode::BRACKETED_PASTE).unwrap_or(false);
        if self.prev_bracketed_paste != Some(bracketed_paste) {
            if self.prev_bracketed_paste.is_some() {
                info!(
                    "Program changed bracketed paste mode to: {}",
                    if bracketed_paste {
                        "enabled"
                    } else {
                        "disabled"
                    }
                );
            }
            self.prev_bracketed_paste = Some(bracketed_paste);
        }

        // 6. Focus reporting (mode 1004)
        let focus_reporting = terminal.mode(Mode::FOCUS_EVENT).unwrap_or(false);
        if self.prev_focus_reporting != Some(focus_reporting) {
            if self.prev_focus_reporting.is_some() {
                info!(
                    "Program changed focus reporting mode to: {}",
                    if focus_reporting {
                        "enabled"
                    } else {
                        "disabled"
                    }
                );
            }
            self.prev_focus_reporting = Some(focus_reporting);
        }

        // 7. Cursor visible
        if let Ok(visible) = terminal.is_cursor_visible()
            && self.prev_cursor_visible != Some(visible)
        {
            if self.prev_cursor_visible.is_some() {
                info!(
                    "Program changed cursor visibility to: {}",
                    if visible { "visible" } else { "hidden" }
                );
            }
            self.prev_cursor_visible = Some(visible);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io,
        sync::{Arc, Mutex},
        time::Duration,
    };

    use easing_function::easings::StandardEasing;
    use libghostty_vt::Terminal;
    use tracing_subscriber::fmt::MakeWriter;

    use crate::script::{Event, KeySpec, ModSet, NamedKey, Settings};

    use super::{
        KeyAction, build_timeline, derive_options, key_requires_kitty_extended,
        warn_if_kitty_extended_required,
    };

    #[derive(Clone, Default)]
    struct SharedLogBuffer(Arc<Mutex<Vec<u8>>>);

    impl SharedLogBuffer {
        fn snapshot(&self) -> String {
            String::from_utf8(self.0.lock().expect("lock log buffer").clone())
                .expect("utf8 log buffer")
        }
    }

    struct SharedLogWriter(Arc<Mutex<Vec<u8>>>);

    impl io::Write for SharedLogWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .expect("lock log buffer")
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeWriter<'a> for SharedLogBuffer {
        type Writer = SharedLogWriter;

        fn make_writer(&'a self) -> Self::Writer {
            SharedLogWriter(self.0.clone())
        }
    }

    #[test]
    fn default_settings_match_vhs_values() {
        let settings = Settings::default();

        assert_eq!(settings.font_size, 22.0);
        assert_eq!(settings.width, None);
        assert_eq!(settings.height, None);
        assert_eq!(settings.padding, 60);
        assert_eq!(settings.framerate, 50);
    }

    #[test]
    fn vhs_defaults_produce_expected_layout() {
        let opts = derive_options(&Settings::default());

        assert_eq!(opts.cell_width_px, 14);
        assert_eq!(opts.cell_height_px, 30);
        assert_eq!(opts.cols, 77);
        assert_eq!(opts.rows, 16);
        assert_eq!(opts.frame_style.canvas_width_px, Some(1200));
        assert_eq!(opts.frame_style.canvas_height_px, Some(600));
    }

    #[test]
    fn detects_kitty_dependent_key_events() {
        let plain_press = KeySpec {
            key: NamedKey::Enter,
            mods: ModSet::NONE,
        };
        assert!(!key_requires_kitty_extended(&plain_press, KeyAction::Press));

        let release = KeySpec {
            key: NamedKey::Char('k'),
            mods: ModSet::NONE,
        };
        assert!(key_requires_kitty_extended(&release, KeyAction::Release));

        let super_mod = KeySpec {
            key: NamedKey::Right,
            mods: ModSet {
                super_key: true,
                ..ModSet::NONE
            },
        };
        assert!(key_requires_kitty_extended(&super_mod, KeyAction::Press));
    }

    #[test]
    fn emits_warning_for_kitty_dependent_keys_when_kitty_disabled() {
        crate::kitty::ensure_png_decoder_installed();
        let mut terminal = Terminal::new(80, 24).expect("terminal");
        terminal.set_scrollback_max_lines(100).expect("scrollback");

        let spec = KeySpec {
            key: NamedKey::Right,
            mods: ModSet {
                super_key: true,
                ..ModSet::NONE
            },
        };

        let logs = SharedLogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_ansi(false)
            .without_time()
            .finish();

        tracing::subscriber::with_default(subscriber, || {
            warn_if_kitty_extended_required(&spec, KeyAction::Press, &terminal)
                .expect("warn check");
        });

        assert!(
            logs.snapshot()
                .contains("key event likely requires kitty extended keyboard protocol"),
            "expected kitty warning to be emitted"
        );
    }

    #[test]
    fn type_preserves_gap_before_following_event() {
        let events = vec![
            Event::Type {
                text: "ab".to_string(),
                delay: Duration::from_millis(40),
            },
            Event::Key {
                key: KeySpec {
                    key: NamedKey::Enter,
                    mods: ModSet::NONE,
                },
                action: KeyAction::Press,
                count: 1,
                delay: Duration::ZERO,
            },
        ];

        let (timeline, _, end) = build_timeline(&events, &Settings::default(), 10, 20);
        assert_eq!(timeline.len(), 3);
        assert_eq!(timeline[0].at, Duration::from_millis(0));
        assert_eq!(timeline[1].at, Duration::from_millis(40));
        assert_eq!(timeline[2].at, Duration::from_millis(80));
        assert_eq!(end, Duration::from_millis(80));
    }

    #[test]
    fn elastic_and_back_easings_do_not_panic_and_keep_monotonic_timestamps() {
        for easing in [
            StandardEasing::InBack,
            StandardEasing::OutBack,
            StandardEasing::InOutBack,
            StandardEasing::InElastic,
            StandardEasing::OutElastic,
            StandardEasing::InOutElastic,
        ] {
            let events = vec![Event::MouseDrag {
                coords: vec![(5, 5), (25, 15)],
                mods: ModSet::NONE,
                delay: Duration::from_millis(120),
                easing: Some(easing),
            }];
            let (timeline, segments, _) = build_timeline(&events, &Settings::default(), 10, 20);
            assert!(!timeline.is_empty());
            for pair in timeline.windows(2) {
                assert!(pair[0].at <= pair[1].at);
            }
            for seg in &segments {
                assert!(seg.start_time <= seg.end_time);
            }
        }
    }

    #[test]
    fn mouse_path_emits_subcell_pixel_coords_aligned_with_cells() {
        let events = vec![Event::MouseMove {
            coords: vec![(1, 2), (3, 2)],
            mods: ModSet::NONE,
            delay: Duration::from_millis(100),
            easing: Some(StandardEasing::Linear),
        }];
        let cell_w = 14u32;
        let cell_h = 30u32;
        let (timeline, _, _) = build_timeline(&events, &Settings::default(), cell_w, cell_h);

        let pixel_points: Vec<(u16, u16, u16, u16)> = timeline
            .iter()
            .filter_map(|s| match s.event {
                Event::MouseInput {
                    col,
                    row,
                    pixel_coords: Some((px, py)),
                    ..
                } => Some((col, row, px, py)),
                _ => None,
            })
            .collect();

        // Moving across 2 cells emits more than 3 points (sub-cell granularity).
        assert!(
            pixel_points.len() > 3,
            "expected sub-cell pixel events, got only {}",
            pixel_points.len()
        );
        // Start & end land on exact cell centers.
        assert_eq!(pixel_points.first().unwrap().2, cell_w as u16 + 7);
        assert_eq!(pixel_points.last().unwrap().2, 3 * cell_w as u16 + 7);
        // Every emitted pixel coordinate maps back to its declared cell.
        for &(col, row, px, py) in &pixel_points {
            assert_eq!(px / cell_w as u16, col);
            assert_eq!(py / cell_h as u16, row);
        }
    }

    #[test]
    fn terminal_answers_xtwinops_pixel_size_queries() {
        crate::kitty::ensure_png_decoder_installed();
        let mut terminal = Terminal::new(80, 24).expect("terminal");
        terminal.resize(80, 24, 14, 30).expect("resize");

        let replies = Arc::new(Mutex::new(Vec::<u8>::new()));
        struct CaptureHandler {
            replies: Arc<Mutex<Vec<u8>>>,
        }
        impl libghostty_vt::effect::OnPtyWrite for CaptureHandler {
            fn on_pty_write(&mut self, _t: &Terminal<'_>, data: &[u8]) {
                self.replies.lock().unwrap().extend_from_slice(data);
            }
        }
        impl libghostty_vt::effect::OnSize for CaptureHandler {
            fn on_size(
                &mut self,
                _t: &Terminal<'_>,
            ) -> Option<libghostty_vt::report::SizeReportSize> {
                Some(libghostty_vt::report::SizeReportSize {
                    rows: 24,
                    columns: 80,
                    cell_width: 14,
                    cell_height: 30,
                })
            }
        }
        terminal
            .register_effects(CaptureHandler {
                replies: replies.clone(),
            })
            .expect("register effects")
            .with_on_pty_write()
            .expect("on_pty_write")
            .with_on_size()
            .expect("on_size");

        // Query cell size (CSI 16 t) and text area pixel size (CSI 14 t).
        terminal.vt_write(b"\x1b[16t\x1b[14t");
        let out = String::from_utf8(replies.lock().unwrap().clone()).unwrap();
        assert_eq!(out, "\x1b[6;30;14t\x1b[4;720;1120t");
    }
}
