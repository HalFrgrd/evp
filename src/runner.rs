//! Main loop: drive libghostty + the PTY, schedule events, and ship
//! captured frames to raw-frame consumer threads.
//!
//! ## Threading model
//!
//! - **Main thread**: owns the [`Terminal`], the PTY and the [`KeyTranslator`].
//!   It drains the PTY into the terminal each iteration, executes the next
//!   scripted event when its scheduled time arrives, and grabs a screen
//!   snapshot at every framerate tick.
//! - **Raw-frame consumer threads**: optionally receive the same dense raw
//!   frames directly from the runner.
//!
//! Time is computed up‑front: each event in the parsed script gets an
//! absolute deadline. The loop sleeps until the next interesting deadline
//! (event or frame) using `poll(2)` on the PTY fd so any incoming output
//! also wakes us early.

use easing_function::easings::StandardEasing;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use crossbeam_channel::{Sender, TrySendError};
use libghostty_vt::{
    Terminal,
    color::Rgb,
    effect,
    key::KittyKeyFlags,
    point::{Coordinate, Point},
    render::{CellIterator, RenderState, RowIterator},
};
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use regex::Regex;
use tracing::{debug, info, trace, warn};

use unicode_width::UnicodeWidthChar;

use crate::{
    FrameStyle,
    keys::KeyTranslator,
    pty::{Pty, PtyError, PtySize},
    recording::{CellSnap, RawFrame, style_flags},
    render_common::ViewportConfig,
    render_gif::measure_cell_px,
    script::{Event, KeyAction, NamedKey, Script, Settings, WaitScope},
};

/// Shared libghostty-vt effect handler that forwards PTY write-backs and logs
/// window title changes.
pub(crate) struct TerminalEffectHandler {
    pty: Pty,
}

impl TerminalEffectHandler {
    pub(crate) fn new(pty: Pty) -> Self {
        Self { pty }
    }
}

impl effect::OnPtyWrite for TerminalEffectHandler {
    fn on_pty_write(&mut self, _terminal: &Terminal<'_>, data: &[u8]) {
        self.pty.write(data);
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

/// Output of [`crate::run_and_return_recording`].
pub struct RunOutput {
    pub recording: crate::recording::Recording,
    /// Pipeline-health counters captured during the run.
    pub stats: RunStats,
}

/// Pipeline-health counters captured by a single run. All fields are
/// monotonic counters or high-water marks; none of them affect the
/// recording itself.
#[derive(Debug, Default, Clone, Copy)]
pub struct RunStats {
    /// Number of frames the runner intended to capture (one per frame
    /// deadline, including any that were ultimately dropped).
    pub expected_frames: u64,
    /// Number of frames captured by the runner.
    pub captured_frames: u64,
    /// Number of raw-frame consumer channels attached to the run.
    pub raw_frame_consumer_count: usize,
    /// Highest observed `len()` of any runner → raw-frame consumer queue.
    /// Zero when no consumer was attached.
    pub max_raw_frame_consumer_queue_len: usize,
    /// Number of frames the runner couldn't forward to raw-frame consumers
    /// because consumer queues were full.
    pub raw_frame_consumer_dropped_frames: u64,
}

impl RunStats {
    /// Fraction of expected frames that were not captured. Returns 0.0 when no
    /// frames were expected.
    pub fn missed_capture_fraction(&self) -> f64 {
        if self.expected_frames == 0 {
            0.0
        } else {
            self.expected_frames.saturating_sub(self.captured_frames) as f64
                / self.expected_frames as f64
        }
    }

    /// Fraction of raw-frame consumer sends that were dropped. Returns 0.0 when
    /// no consumer frames were expected.
    pub fn dropped_consumer_fraction(&self) -> f64 {
        let expected_consumer_frames = self.expected_frames * self.raw_frame_consumer_count as u64;
        if expected_consumer_frames == 0 {
            0.0
        } else {
            self.raw_frame_consumer_dropped_frames as f64 / expected_consumer_frames as f64
        }
    }
}

/// Total run options derived from the parsed script and CLI overrides.
pub struct RunOptions {
    /// Cell grid size used for the terminal. Derived from
    /// `Settings::{cols, rows}` if set, else from `width/height/font_size`.
    pub cols: u16,
    pub rows: u16,
    /// Per‑cell pixel size used by the GIF renderer (also reported to
    /// libghostty so that pixel‑based queries don't divide by zero).
    pub cell_w_px: u32,
    pub cell_h_px: u32,
    pub frame_style: FrameStyle,
}

pub fn derive_options(s: &Settings) -> ViewportConfig {
    // Measure cell dimensions from the actual font using the same CSS
    // em-square semantics as the GIF/SVG renderers, so the cols/rows we
    // report to libghostty match the grid the renderer will draw.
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
        .unwrap_or_else(|| (inner_w / cell_w_px).max(2) as u16);
    let rows = s
        .rows
        .unwrap_or_else(|| (inner_h / cell_h_px).max(2) as u16);
    ViewportConfig::new(
        cols,
        rows,
        s.framerate,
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
    pub state: crate::recording::MouseState,
    pub easing: Option<StandardEasing>,
}

pub(crate) fn resolve_mouse_position(
    recorded_at: Duration,
    segments: &[MouseSegment],
) -> Option<(f32, f32, crate::recording::MouseState)> {
    if segments.is_empty() {
        return None;
    }

    let active = segments
        .iter()
        .find(|s| s.start_time <= recorded_at && recorded_at <= s.end_time);
    if let Some(s) = active {
        let duration = s.end_time.saturating_sub(s.start_time);
        if duration == Duration::ZERO {
            return Some((s.end_col, s.end_row, s.state));
        }
        let elapsed = recorded_at.saturating_sub(s.start_time);
        let f = elapsed.as_secs_f32() / duration.as_secs_f32();
        let f = f.clamp(0.0, 1.0);

        use easing_function::Easing;
        let easing = s.easing.unwrap_or(StandardEasing::InOutCubic);
        let f_eased = easing.ease(f);

        let col = s.start_col + f_eased * (s.end_col - s.start_col);
        let row = s.start_row + f_eased * (s.end_row - s.start_row);

        Some((col, row, s.state))
    } else {
        let last_before = segments
            .iter()
            .filter(|s| s.end_time <= recorded_at)
            .max_by_key(|s| s.end_time);
        if let Some(s) = last_before {
            if recorded_at.saturating_sub(s.end_time) > Duration::from_secs(3) {
                None
            } else {
                Some((s.end_col, s.end_row, crate::recording::MouseState::Moving))
            }
        } else {
            let first = &segments[0];
            if first.start_time.saturating_sub(recorded_at) > Duration::from_secs(3) {
                None
            } else {
                Some((
                    first.start_col,
                    first.start_row,
                    crate::recording::MouseState::Moving,
                ))
            }
        }
    }
}

/// Run the script end-to-end. Returns only pipeline stats.
pub fn run(script: &Script) -> Result<RunStats> {
    run_with_raw_frame_consumers(script, Vec::new())
}

/// Run the script and optionally mirror dense raw frames into a raw-frame consumer.
///
/// The consumer is attached directly to the terminal-driving thread. Sends are
/// non-blocking, so a slow consumer cannot stall the PTY loop.
pub fn run_with_raw_frame_consumer(
    script: &Script,
    raw_frame_consumer: Option<Sender<RawFrame>>,
) -> Result<RunStats> {
    run_with_raw_frame_consumers(script, raw_frame_consumer.into_iter().collect())
}

/// Run the script and mirror dense raw frames into zero or more raw-frame consumers.
///
/// Each consumer receives frames directly from the terminal-driving thread via
/// `try_send`; full or disconnected consumer queues do not block capture.
pub fn run_with_raw_frame_consumers(
    script: &Script,
    raw_frame_consumers: Vec<Sender<RawFrame>>,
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
    let pty_size = PtySize {
        cols: opts.cols,
        rows: opts.rows,
        px_w: (opts.cols as u32 * opts.cell_width_px) as u16,
        px_h: (opts.rows as u32 * opts.cell_height_px) as u16,
    };

    info!(cols = opts.cols, rows = opts.rows, "spawning pty");
    let (pty, _child) = Pty::spawn(
        script.settings.shell.as_deref(),
        &script.env,
        pty_size,
        script.settings.mimic_vhs,
    )
    .context("spawning pty")?;

    let mut terminal = Terminal::new(opts.cols, opts.rows)?;
    terminal.set_scrollback_max_lines(1000)?;
    terminal.resize(
        opts.cols,
        opts.rows,
        opts.cell_width_px,
        opts.cell_height_px,
    )?;
    // Programs query terminal capabilities at startup. Without this hook,
    // those queries are dropped and applications such as vim/tmux can hang
    // waiting for a response.
    terminal
        .register_effects(TerminalEffectHandler::new(pty.try_clone()?))?
        .with_on_pty_write()?
        .with_on_title_changed()?;

    let mut osc_22_parser = Osc22Parser::new();
    let mut state_tracker = TerminalStateTracker::new();
    state_tracker.update_and_log(&terminal);

    apply_theme(&mut terminal, &script.settings.theme)?;

    let mut translator = KeyTranslator::new()?;

    let (timeline, mouse_segments, timeline_end) = build_timeline(&script.events, &script.settings);

    // The recording continues for one full frame interval after the last
    // event so the final state is always captured.
    let frame_interval = Duration::from_secs_f64(1.0 / script.settings.framerate as f64);
    // `total_duration` is mutable: it is extended when a `Wait` takes
    // longer than the pre-computed timeline so the recording window always
    // covers the full elapsed time plus the post-Wait tail.
    let mut total_duration = timeline_end + frame_interval * 4;

    // Expected wall-clock duration assuming `Wait` events resolve
    // instantly (i.e. just the sum of `Sleep` + typing/key delays).
    // This is the final timeline cursor from `build_timeline`, so it
    // includes trailing `Sleep` even when no event follows it. `Wait`
    // does not advance the cursor. Used by the decile-progress log lines
    // below so users can eyeball "we're 30 % through, ~12 s expected
    // total" while a tape is rendering.
    let expected_total = timeline_end;

    // Snapshot scratch state.
    let mut render_state = RenderState::new()?;
    let mut row_it = RowIterator::new()?;
    let mut cell_it = CellIterator::new()?;

    let start = Instant::now();
    let mut next_frame_at = Duration::ZERO;
    let mut event_idx = 0usize;
    let mut hidden = false;
    let mut hidden_started_at: Option<Duration> = None;
    let mut skipped_recording_time = Duration::ZERO;
    let mut clipboard = String::new();
    let mut pending_screenshots: Vec<PathBuf> = Vec::new();

    // Cursor-blink state: track when the cursor last changed screen position
    // so we can suppress blinking while (and briefly after) it is moving.
    // `None` = first frame not yet seen; `Some(None)` = cursor was hidden;
    // `Some(Some(pos))` = cursor was visible at `pos`.
    let mut last_cursor_moved_at: Option<Duration> = None;
    let mut prev_cursor_pos: Option<(u16, u16)> = None;

    // Wait‑for state. When we're inside a `Wait`, all later events stall
    // until the regex matches or the timeout elapses.
    let mut wait_state: Option<WaitState> = None;
    let mut expected_frames: u64 = 0;
    let mut captured_frames: u64 = 0;
    let mut max_raw_frame_consumer_queue_len: usize = 0;
    let mut raw_frame_consumer_dropped_frames: u64 = 0;

    // Decile progress tracking based on elapsed wall-clock time vs expected
    // timeline duration. We emit once when elapsed crosses each 10 % bucket.
    let total_actions = timeline.len();
    let mut next_decile: u32 = 10;
    info!(
        "timeline built: {total_actions} expanded actions, ~{expected:.1}s expected wall-clock (assuming `Wait` statements are instant)",
        expected = expected_total.as_secs_f64(),
    );

    loop {
        // 1. Drain everything currently available from the PTY.
        let mut pty_data_handler = |data: &[u8]| {
            for &b in data {
                osc_22_parser.feed(b, |shape| {
                    info!("Program changed mouse pointer shape to: {:?}", shape);
                });
            }
        };
        match pty.drain_into(&mut terminal, &mut pty_data_handler) {
            Ok(()) => {}
            Err(PtyError::EndOfStream) => {
                debug!("pty closed");
                break;
            }
            Err(e) => return Err(anyhow::anyhow!(e)),
        }

        state_tracker.update_and_log(&terminal);

        let now = start.elapsed();

        // 2. Resolve waits.
        if let Some(w) = &wait_state {
            if matches_wait(&terminal, w)? {
                // Extend the recording window by however long the Wait
                // actually took. Without this, `total_duration` (computed
                // before the run) would be in the past and the loop would
                // exit before the post-Wait tail (e.g. a `Sleep`) is shown.
                total_duration += now.saturating_sub(w.started_at);
                wait_state = None;
            } else if now >= w.deadline {
                warn!(pattern = %w.pattern, "wait timed out");
                total_duration += now.saturating_sub(w.started_at);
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
                // Execute event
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
                execute_event(
                    &scheduled.event,
                    &pty,
                    &mut translator,
                    &terminal,
                    &opts,
                    &mut hidden,
                    &mut wait_state,
                    &mut clipboard,
                    &mut pending_screenshots,
                    start,
                )?;

                if !was_hidden && hidden {
                    hidden_started_at = Some(now);
                }
                if was_hidden && !hidden {
                    if let Some(hidden_start) = hidden_started_at.take() {
                        skipped_recording_time += now.saturating_sub(hidden_start);
                    }
                }
            } else {
                // Capture frame
                if !hidden || !pending_screenshots.is_empty() {
                    let recorded_at = next_frame_at.saturating_sub(skipped_recording_time);
                    let (mut frame, _raw_cursor_pos) = capture(
                        &mut render_state,
                        &mut row_it,
                        &mut cell_it,
                        &mut terminal,
                        recorded_at,
                        opts.cols,
                        opts.rows,
                        script.settings.cursor_blink,
                        &mut last_cursor_moved_at,
                        &mut prev_cursor_pos,
                        script.settings.theme.cursor_accent_rgb().ok().flatten(),
                    )?;
                    frame.mouse_cursor = resolve_mouse_position(recorded_at, &mouse_segments);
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

        // 3b. Decile progress logging. Emits one info line each time
        //     elapsed wall-clock crosses a multiple of 10 % of expected
        //     wall-clock duration.
        let expected_secs = expected_total.as_secs_f64();
        if expected_secs > 0.0 {
            let elapsed_pct = (now.as_secs_f64() * 100.0) / expected_secs;
            while next_decile <= 100 && elapsed_pct >= next_decile as f64 {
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

        // 6. Sleep until the next deadline, but wake up early if PTY data
        //    arrives.
        let next_deadline = compute_next_deadline(
            now,
            wait_state.as_ref(),
            timeline.get(event_idx),
            next_frame_at,
            total_duration,
        );
        if next_deadline > now {
            let timeout_ms = (next_deadline - now).as_millis().min(1000) as u16;
            let timeout = PollTimeout::try_from(timeout_ms).unwrap_or(PollTimeout::ZERO);
            let mut fds = [PollFd::new(
                unsafe { borrow_fd(pty.fd()) },
                PollFlags::POLLIN,
            )];
            let _ = poll(&mut fds, timeout);
        }
    }

    let raw_frame_consumer_count = raw_frame_consumers.len();
    drop(raw_frame_consumers);
    let stats = RunStats {
        expected_frames,
        captured_frames,
        raw_frame_consumer_count,
        max_raw_frame_consumer_queue_len,
        raw_frame_consumer_dropped_frames,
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
        "pipeline stats"
    );
    info!("runner thread finished");
    Ok(stats)
}

// ---------------------------------------------------------------------------
// `Require` enforcement
// ---------------------------------------------------------------------------

/// Verify each `Require <prog>` directive resolves on `$PATH`. Bails with a
/// clear, actionable error listing every program that's missing. Mirrors
/// VHS's behaviour of failing fast before recording starts.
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

fn is_program_on_path(prog: &str, dirs: &[std::path::PathBuf]) -> bool {
    // Treat anything containing a path separator as a literal path. Use
    // `std::path::is_separator` so both `/` and `\` count on Windows.
    let candidate = std::path::Path::new(prog);
    if candidate.is_absolute() || prog.chars().any(std::path::is_separator) {
        return std::fs::metadata(candidate).is_ok_and(|m| m.is_file());
    }
    for dir in dirs {
        let p = dir.join(prog);
        if std::fs::metadata(&p).is_ok_and(|m| m.is_file()) {
            return true;
        }
    }
    false
}

pub fn apply_theme(terminal: &mut Terminal<'_>, theme: &crate::Theme) -> Result<()> {
    // OSC 4 controls indexed palette entries, OSC 10/11/12 control
    // foreground/background/cursor color. Using ST terminator keeps the
    // sequences unambiguous for the VT parser.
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
) -> (Vec<Scheduled>, Vec<MouseSegment>, Duration) {
    let mut out = Vec::new();
    let mut mouse_segments = Vec::new();
    let mut cursor = Duration::ZERO;
    let speed = settings.playback_speed.max(0.01);
    let scale = |d: Duration| Duration::from_secs_f64(d.as_secs_f64() / speed as f64);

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
                let per = scale(*delay);
                mouse_segments.push(MouseSegment {
                    start_time: cursor,
                    end_time: cursor + per,
                    start_col: *col as f32,
                    start_row: *row as f32,
                    end_col: *col as f32,
                    end_row: *row as f32,
                    state: crate::recording::MouseState::Clicking,
                    easing: None,
                });
                out.push(Scheduled {
                    at: cursor,
                    event: Event::MouseInput {
                        action: crate::script::MouseAction::Press,
                        button: Some(crate::script::MouseButton::Left),
                        col: *col,
                        row: *row,
                        pixel_coords: None,
                        mods: *mods,
                    },
                });
                cursor += per;
                out.push(Scheduled {
                    at: cursor,
                    event: Event::MouseInput {
                        action: crate::script::MouseAction::Release,
                        button: Some(crate::script::MouseButton::Left),
                        col: *col,
                        row: *row,
                        pixel_coords: None,
                        mods: *mods,
                    },
                });
            }
            Event::RightClick {
                col,
                row,
                mods,
                delay,
            } => {
                let per = scale(*delay);
                mouse_segments.push(MouseSegment {
                    start_time: cursor,
                    end_time: cursor + per,
                    start_col: *col as f32,
                    start_row: *row as f32,
                    end_col: *col as f32,
                    end_row: *row as f32,
                    state: crate::recording::MouseState::Clicking,
                    easing: None,
                });
                out.push(Scheduled {
                    at: cursor,
                    event: Event::MouseInput {
                        action: crate::script::MouseAction::Press,
                        button: Some(crate::script::MouseButton::Right),
                        col: *col,
                        row: *row,
                        pixel_coords: None,
                        mods: *mods,
                    },
                });
                cursor += per;
                out.push(Scheduled {
                    at: cursor,
                    event: Event::MouseInput {
                        action: crate::script::MouseAction::Release,
                        button: Some(crate::script::MouseButton::Right),
                        col: *col,
                        row: *row,
                        pixel_coords: None,
                        mods: *mods,
                    },
                });
            }
            Event::DoubleClick {
                col,
                row,
                mods,
                delay,
            } => {
                let per = scale(*delay);
                mouse_segments.push(MouseSegment {
                    start_time: cursor,
                    end_time: cursor + per,
                    start_col: *col as f32,
                    start_row: *row as f32,
                    end_col: *col as f32,
                    end_row: *row as f32,
                    state: crate::recording::MouseState::Clicking,
                    easing: None,
                });
                mouse_segments.push(MouseSegment {
                    start_time: cursor + per,
                    end_time: cursor + 2 * per,
                    start_col: *col as f32,
                    start_row: *row as f32,
                    end_col: *col as f32,
                    end_row: *row as f32,
                    state: crate::recording::MouseState::Clicking,
                    easing: None,
                });
                for _ in 0..2 {
                    out.push(Scheduled {
                        at: cursor,
                        event: Event::MouseInput {
                            action: crate::script::MouseAction::Press,
                            button: Some(crate::script::MouseButton::Left),
                            col: *col,
                            row: *row,
                            pixel_coords: None,
                            mods: *mods,
                        },
                    });
                    cursor += per;
                    out.push(Scheduled {
                        at: cursor,
                        event: Event::MouseInput {
                            action: crate::script::MouseAction::Release,
                            button: Some(crate::script::MouseButton::Left),
                            col: *col,
                            row: *row,
                            pixel_coords: None,
                            mods: *mods,
                        },
                    });
                    cursor += per;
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
                    crate::script::ScrollDirection::Up => crate::script::MouseButton::WheelUp,
                    crate::script::ScrollDirection::Down => crate::script::MouseButton::WheelDown,
                };
                out.push(Scheduled {
                    at: cursor,
                    event: Event::MouseInput {
                        action: crate::script::MouseAction::Press,
                        button: Some(btn),
                        col: *col,
                        row: *row,
                        pixel_coords: None,
                        mods: *mods,
                    },
                });
                cursor += per;
                out.push(Scheduled {
                    at: cursor,
                    event: Event::MouseInput {
                        action: crate::script::MouseAction::Release,
                        button: Some(btn),
                        col: *col,
                        row: *row,
                        pixel_coords: None,
                        mods: *mods,
                    },
                });
            }
            Event::MouseDrag {
                coords,
                mods,
                delay,
                easing,
            } => {
                let per = scale(*delay);
                let points = generate_spline_points_f32(coords);
                if !points.is_empty() {
                    let total_dist: f32 = coords
                        .windows(2)
                        .map(|w| {
                            ((w[1].0 as f32 - w[0].0 as f32).powi(2)
                                + (w[1].1 as f32 - w[0].1 as f32).powi(2))
                            .sqrt()
                        })
                        .sum();
                    let is_custom_delay = *delay != settings.typing_speed;
                    let total_dur = if is_custom_delay {
                        scale(*delay)
                    } else {
                        scale(*delay) * total_dist.ceil().max(1.0) as u32
                    };
                    let start_cursor = cursor;

                    use easing_function::Easing;
                    let ease_func = easing.unwrap_or(StandardEasing::InOutCubic);

                    let mut times = Vec::with_capacity(points.len());
                    for j in 0..points.len() {
                        let f = j as f32 / (points.len() - 1) as f32;
                        let f_eased = ease_func.ease(f);
                        let t_offset = total_dur.mul_f32(f_eased);
                        times.push(start_cursor + t_offset);
                    }

                    let (x0, y0) = points[0];
                    let col0 = x0.round() as u16;
                    let row0 = y0.round() as u16;
                    out.push(Scheduled {
                        at: start_cursor,
                        event: Event::MouseInput {
                            action: crate::script::MouseAction::Press,
                            button: Some(crate::script::MouseButton::Left),
                            col: col0,
                            row: row0,
                            pixel_coords: None,
                            mods: *mods,
                        },
                    });

                    for j in 0..points.len() - 1 {
                        let (sx, sy) = points[j];
                        let (ex, ey) = points[j + 1];
                        mouse_segments.push(MouseSegment {
                            start_time: times[j],
                            end_time: times[j + 1],
                            start_col: sx,
                            start_row: sy,
                            end_col: ex,
                            end_row: ey,
                            state: crate::recording::MouseState::Dragging,
                            easing: None,
                        });
                    }

                    let t_last = *times.last().unwrap();
                    let (x_last, y_last) = *points.last().unwrap();
                    mouse_segments.push(MouseSegment {
                        start_time: t_last,
                        end_time: t_last + per,
                        start_col: x_last,
                        start_row: y_last,
                        end_col: x_last,
                        end_row: y_last,
                        state: crate::recording::MouseState::Clicking,
                        easing: None,
                    });

                    let mut last_scheduled_cell = (col0, row0);
                    for (j, &(x, y)) in points.iter().enumerate().skip(1) {
                        let col = x.round() as u16;
                        let row = y.round() as u16;
                        if (col, row) != last_scheduled_cell {
                            out.push(Scheduled {
                                at: times[j],
                                event: Event::MouseInput {
                                    action: crate::script::MouseAction::Motion,
                                    button: Some(crate::script::MouseButton::Left),
                                    col,
                                    row,
                                    pixel_coords: None,
                                    mods: *mods,
                                },
                            });
                            last_scheduled_cell = (col, row);
                        }
                    }

                    cursor = t_last + per;
                    let final_col = x_last.round() as u16;
                    let final_row = y_last.round() as u16;
                    out.push(Scheduled {
                        at: cursor,
                        event: Event::MouseInput {
                            action: crate::script::MouseAction::Release,
                            button: Some(crate::script::MouseButton::Left),
                            col: final_col,
                            row: final_row,
                            pixel_coords: None,
                            mods: *mods,
                        },
                    });
                }
            }
            Event::MouseMove {
                coords,
                mods,
                delay,
                easing,
            } => {
                let points = generate_spline_points_f32(coords);
                if !points.is_empty() {
                    let total_dist: f32 = coords
                        .windows(2)
                        .map(|w| {
                            ((w[1].0 as f32 - w[0].0 as f32).powi(2)
                                + (w[1].1 as f32 - w[0].1 as f32).powi(2))
                            .sqrt()
                        })
                        .sum();
                    let is_custom_delay = *delay != settings.typing_speed;
                    let total_dur = if is_custom_delay {
                        scale(*delay)
                    } else {
                        scale(*delay) * total_dist.ceil().max(1.0) as u32
                    };
                    let start_cursor = cursor;

                    use easing_function::Easing;
                    let ease_func = easing.unwrap_or(StandardEasing::InOutCubic);

                    let mut times = Vec::with_capacity(points.len());
                    for j in 0..points.len() {
                        let f = j as f32 / (points.len() - 1) as f32;
                        let f_eased = ease_func.ease(f);
                        let t_offset = total_dur.mul_f32(f_eased);
                        times.push(start_cursor + t_offset);
                    }

                    let (x0, y0) = points[0];
                    let col0 = x0.round() as u16;
                    let row0 = y0.round() as u16;
                    out.push(Scheduled {
                        at: start_cursor,
                        event: Event::MouseInput {
                            action: crate::script::MouseAction::Motion,
                            button: None,
                            col: col0,
                            row: row0,
                            pixel_coords: None,
                            mods: *mods,
                        },
                    });

                    for j in 0..points.len() - 1 {
                        let (sx, sy) = points[j];
                        let (ex, ey) = points[j + 1];
                        mouse_segments.push(MouseSegment {
                            start_time: times[j],
                            end_time: times[j + 1],
                            start_col: sx,
                            start_row: sy,
                            end_col: ex,
                            end_row: ey,
                            state: crate::recording::MouseState::Moving,
                            easing: None,
                        });
                    }

                    let mut last_scheduled_cell = (col0, row0);
                    for (j, &(x, y)) in points.iter().enumerate().skip(1) {
                        let col = x.round() as u16;
                        let row = y.round() as u16;
                        if (col, row) != last_scheduled_cell {
                            out.push(Scheduled {
                                at: times[j],
                                event: Event::MouseInput {
                                    action: crate::script::MouseAction::Motion,
                                    button: None,
                                    col,
                                    row,
                                    pixel_coords: None,
                                    mods: *mods,
                                },
                            });
                            last_scheduled_cell = (col, row);
                        }
                    }

                    cursor = *times.last().unwrap();
                }
            }
            Event::MouseInput { .. }
            | Event::Wait { .. }
            | Event::Screenshot(_)
            | Event::Copy(_)
            | Event::Paste
            | Event::Hide
            | Event::Show => out.push(Scheduled {
                at: cursor,
                event: ev.clone(),
            }),
        }
    }
    (out, mouse_segments, cursor)
}

fn generate_spline_points_f32(coords: &[(u16, u16)]) -> Vec<(f32, f32)> {
    if coords.is_empty() {
        return Vec::new();
    }
    if coords.len() == 1 {
        return vec![(coords[0].0 as f32, coords[0].1 as f32)];
    }

    let mut out = Vec::new();
    let m = coords.len();

    for i in 0..m - 1 {
        let p1 = (coords[i].0 as f32, coords[i].1 as f32);
        let p2 = (coords[i + 1].0 as f32, coords[i + 1].1 as f32);
        let p0 = if i == 0 {
            p1
        } else {
            (coords[i - 1].0 as f32, coords[i - 1].1 as f32)
        };
        let p3 = if i == m - 2 {
            p2
        } else {
            (coords[i + 2].0 as f32, coords[i + 2].1 as f32)
        };

        let dx = p2.0 - p1.0;
        let dy = p2.1 - p1.1;
        let dist = (dx * dx + dy * dy).sqrt();
        let steps = (dist * 10.0).ceil() as usize;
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

            out.push((x, y));
        }
    }

    let final_pt = (coords[m - 1].0 as f32, coords[m - 1].1 as f32);
    out.push(final_pt);

    out
}

fn map_mods_to_ghostty(mods: crate::script::ModSet) -> libghostty_vt::key::Mods {
    let mut g_mods = libghostty_vt::key::Mods::empty();
    if mods.shift {
        g_mods |= libghostty_vt::key::Mods::SHIFT;
    }
    if mods.alt {
        g_mods |= libghostty_vt::key::Mods::ALT;
    }
    if mods.ctrl {
        g_mods |= libghostty_vt::key::Mods::CTRL;
    }
    if mods.super_key {
        g_mods |= libghostty_vt::key::Mods::SUPER;
    }
    g_mods
}

// ---------------------------------------------------------------------------
// Event execution
// ---------------------------------------------------------------------------

struct WaitState {
    scope: WaitScope,
    pattern: String,
    deadline: Duration,
    /// Wall-clock time when this Wait was dispatched. Used to extend
    /// `total_duration` when the Wait resolves after the pre-computed
    /// timeline end, so frames captured during the Wait period remain
    /// visible in the output.
    started_at: Duration,
    re: Regex,
}

fn execute_event(
    event: &Event,
    pty: &Pty,
    translator: &mut KeyTranslator,
    terminal: &Terminal<'_>,
    opts: &ViewportConfig,
    hidden: &mut bool,
    wait_state: &mut Option<WaitState>,
    clipboard: &mut String,
    pending_screenshots: &mut Vec<PathBuf>,
    start: Instant,
) -> Result<()> {
    match event {
        Event::Type { text, .. } => {
            // Each character is one expanded event – just send it.
            pty.write(text.as_bytes());
        }
        Event::Key { key, action, .. } => {
            warn_if_kitty_extended_required(key, *action, terminal)?;
            let bytes = translator.encode(key, *action, terminal)?;
            // The `Space` key shouldn't be sent through the encoder when
            // we're inside `Type` semantics, but for top‑level Space presses
            // a literal " " is the right thing.
            if !bytes.is_empty() {
                pty.write(bytes);
            } else if let NamedKey::Space = key.key {
                pty.write(b" ");
            }
        }
        Event::Sleep(_) => {
            // Sleep is materialised as a gap in the timeline; nothing to do
            // when we hit the (zero‑width) marker.
        }
        Event::Wait {
            scope,
            timeout,
            pattern,
        } => {
            let now = start.elapsed();
            let re =
                Regex::new(pattern).with_context(|| format!("invalid Wait regex `{pattern}`"))?;
            *wait_state = Some(WaitState {
                scope: *scope,
                pattern: pattern.clone(),
                deadline: now + *timeout,
                started_at: now,
                re,
            });
        }
        Event::Screenshot(path) => {
            pending_screenshots.push(resolve_output_path(path));
        }
        Event::Copy(text) => *clipboard = text.clone(),
        Event::Paste => pty.write(clipboard.as_bytes()),
        Event::Hide => *hidden = true,
        Event::Show => *hidden = false,
        Event::MouseInput {
            action,
            button,
            col,
            row,
            pixel_coords,
            mods,
        } => {
            let pos = if let Some((x_px, y_px)) = pixel_coords {
                libghostty_vt::mouse::Position {
                    x: *x_px as f32,
                    y: *y_px as f32,
                }
            } else {
                let x =
                    (*col as f32 * opts.cell_width_px as f32) + (opts.cell_width_px as f32 / 2.0);
                let y =
                    (*row as f32 * opts.cell_height_px as f32) + (opts.cell_height_px as f32 / 2.0);
                libghostty_vt::mouse::Position { x, y }
            };

            let mut encoder = libghostty_vt::mouse::Encoder::new()?;
            encoder.set_options_from_terminal(terminal);

            let size = libghostty_vt::mouse::EncoderSize {
                screen_width: opts.cols as u32 * opts.cell_width_px,
                screen_height: opts.rows as u32 * opts.cell_height_px,
                cell_width: opts.cell_width_px,
                cell_height: opts.cell_height_px,
                padding_top: 0,
                padding_bottom: 0,
                padding_right: 0,
                padding_left: 0,
            };
            encoder.set_size(size)?;

            let any_pressed = match action {
                crate::script::MouseAction::Press => true,
                crate::script::MouseAction::Release => false,
                crate::script::MouseAction::Motion => button.is_some(),
            };
            encoder.set_any_button_pressed(any_pressed);

            let mut mouse_event = libghostty_vt::mouse::Event::new()?;
            mouse_event.set_action(match action {
                crate::script::MouseAction::Press => libghostty_vt::mouse::Action::Press,
                crate::script::MouseAction::Release => libghostty_vt::mouse::Action::Release,
                crate::script::MouseAction::Motion => libghostty_vt::mouse::Action::Motion,
            });
            mouse_event.set_button(button.map(|b| match b {
                crate::script::MouseButton::Left => libghostty_vt::mouse::Button::Left,
                crate::script::MouseButton::Right => libghostty_vt::mouse::Button::Right,
                crate::script::MouseButton::Middle => libghostty_vt::mouse::Button::Middle,
                crate::script::MouseButton::WheelUp => libghostty_vt::mouse::Button::Four,
                crate::script::MouseButton::WheelDown => libghostty_vt::mouse::Button::Five,
            }));
            mouse_event.set_position(pos);
            mouse_event.set_mods(map_mods_to_ghostty(*mods));

            let mut buf = vec![0u8; 64];
            let len = encoder.encode(&mouse_event, &mut buf)?;
            if len > 0 {
                pty.write(&buf[..len]);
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

fn resolve_output_path(path: &str) -> PathBuf {
    PathBuf::from(path)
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
            frames: vec![crate::recording::Frame::Key {
                t_ms: 0,
                cursor: frame.cursor,
                default_fg: frame.default_fg,
                default_bg: frame.default_bg,
                cursor_color: frame.cursor_color,
                cursor_accent: frame.cursor_accent,
                mouse_cursor: frame.mouse_cursor,
                title: frame.title.clone(),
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
                                .map(|ch| ch.width() == Some(2))
                                .unwrap_or(false)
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
        anyhow::bail!("Unsupported screenshot extension: {}", ext);
    }
}

fn matches_wait(term: &Terminal<'_>, w: &WaitState) -> Result<bool> {
    let text = read_screen_text(term, w.scope)?;
    Ok(w.re.is_match(&text))
}

fn read_screen_text(term: &Terminal<'_>, scope: WaitScope) -> Result<String> {
    // Use grid_ref for direct cell access. A temporary RenderState snapshot
    // would update the terminal's render-dirty tracking and cause the main
    // render_state (used in `capture`) to miss subsequent cell changes,
    // resulting in stale frames during long Wait periods.
    let rows = term.rows()? as u32;
    let cols = term.cols()? as u16;
    let mut last_line = String::new();
    let mut all = String::new();
    let mut line = String::new();
    let mut buf = ['\0'; 8];

    for row in 0..rows {
        line.clear();
        for col in 0..cols {
            let gref = term.grid_ref(Point::Viewport(Coordinate { x: col, y: row }))?;
            match gref.graphemes(&mut buf) {
                Ok(0) => line.push(' '),
                Ok(n) => {
                    for &ch in &buf[..n] {
                        line.push(ch);
                    }
                }
                Err(_) => line.push(' '),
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

pub fn capture<'a>(
    render_state: &mut RenderState<'a>,
    row_it: &mut RowIterator<'a>,
    cell_it: &mut CellIterator<'a>,
    terminal: &mut Terminal<'a>,
    at: Duration,
    cols: u16,
    rows: u16,
    cursor_blink: bool,
    last_cursor_moved_at: &mut Option<Duration>,
    prev_cursor_pos: &mut Option<(u16, u16)>,
    cursor_accent: Option<[u8; 3]>,
) -> Result<(RawFrame, Option<(u16, u16)>)> {
    let snap = render_state.update(terminal)?;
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
                cell.graphemes()?.into_iter().collect::<String>()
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
            // Underline is an enum (None/Single/Double/...) – treat anything
            // non‑None as a generic underline for now.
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

    // Raw cursor position from the terminal (before blink logic).
    let raw_cursor_pos = if snap.cursor_visible()? {
        snap.cursor_viewport()?.map(|vp| (vp.x, vp.y))
    } else {
        None
    };

    if let Some(pos) = raw_cursor_pos {
        if let Some(prev) = *prev_cursor_pos {
            if pos != prev {
                *last_cursor_moved_at = Some(at);
            }
        } else {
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
                None => {
                    // Cursor has not moved since recording started; use
                    // absolute-time blink so initial frames animate normally.
                    if cursor_visible_at(at) {
                        Some(pos)
                    } else {
                        None
                    }
                }
                Some(moved_at) => {
                    let time_since_move = at.saturating_sub(moved_at);
                    if time_since_move < CURSOR_BLINK_RESTART_DELAY {
                        // Cursor moved recently — keep it solid.
                        Some(pos)
                    } else {
                        // Cursor has been stationary long enough; blink from
                        // the moment it became stationary.
                        let blink_t = time_since_move - CURSOR_BLINK_RESTART_DELAY;
                        if cursor_visible_at(blink_t) {
                            Some(pos)
                        } else {
                            None
                        }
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
        },
        raw_cursor_pos,
    ))
}

/// After the cursor has been stationary for this long, blinking resumes.
/// Equals one blink half-period (same value as `CURSOR_BLINK_HALF_PERIOD_MS`
/// inside `cursor_visible_at`), which is 0.5 × the full 600 ms blink cycle.
const CURSOR_BLINK_RESTART_DELAY: Duration = Duration::from_millis(300);

fn cursor_visible_at(at: Duration) -> bool {
    const CURSOR_BLINK_HALF_PERIOD_MS: u128 = 300;
    // Match a simple block cursor blink: 300ms visible, 300ms hidden.
    (at.as_millis() / CURSOR_BLINK_HALF_PERIOD_MS) % 2 == 0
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

/// Borrow a raw fd as a `BorrowedFd` for use with `nix::poll`. The caller
/// guarantees the fd outlives the returned borrow.
unsafe fn borrow_fd(fd: std::os::fd::RawFd) -> std::os::fd::BorrowedFd<'static> {
    unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) }
}

// Suppress unused field warnings on WaitState fields used only via Debug.
impl std::fmt::Debug for WaitState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WaitState")
            .field("scope", &self.scope)
            .field("pattern", &self.pattern)
            .field("started_at", &self.started_at)
            .field("deadline", &self.deadline)
            .finish()
    }
}

// `_re` is used at runtime through `matches_wait`.
fn _silence_warnings(w: &WaitState) -> &Regex {
    &w.re
}

// ---------------------------------------------------------------------------
// Escape sequence and terminal mode logging helpers
// ---------------------------------------------------------------------------

#[derive(Debug, Default, Clone)]
pub struct Osc22Parser {
    state: ParserState,
    buffer: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum ParserState {
    #[default]
    Ground,
    Esc,
    Osc,
    Osc2,
    Osc22,
    Osc22Semi,
    CollectEsc,
}

impl Osc22Parser {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn feed(&mut self, byte: u8, mut on_shape: impl FnMut(String)) {
        match self.state {
            ParserState::Ground => {
                if byte == 0x1b {
                    self.state = ParserState::Esc;
                } else if byte == 0x9d {
                    self.state = ParserState::Osc;
                }
            }
            ParserState::Esc => {
                if byte == b']' {
                    self.state = ParserState::Osc;
                } else {
                    self.state = ParserState::Ground;
                }
            }
            ParserState::Osc => {
                if byte == b'2' {
                    self.state = ParserState::Osc2;
                } else {
                    self.state = ParserState::Ground;
                }
            }
            ParserState::Osc2 => {
                if byte == b'2' {
                    self.state = ParserState::Osc22;
                } else {
                    self.state = ParserState::Ground;
                }
            }
            ParserState::Osc22 => {
                if byte == b';' {
                    self.state = ParserState::Osc22Semi;
                    self.buffer.clear();
                } else {
                    self.state = ParserState::Ground;
                }
            }
            ParserState::Osc22Semi => {
                if byte == 0x07 {
                    if let Ok(shape) = String::from_utf8(self.buffer.clone()) {
                        on_shape(shape);
                    }
                    self.state = ParserState::Ground;
                } else if byte == 0x1b {
                    self.state = ParserState::CollectEsc;
                } else {
                    self.buffer.push(byte);
                }
            }
            ParserState::CollectEsc => {
                if byte == b'\\' {
                    if let Ok(shape) = String::from_utf8(self.buffer.clone()) {
                        on_shape(shape);
                    }
                    self.state = ParserState::Ground;
                } else {
                    self.buffer.push(0x1b);
                    if byte == 0x1b {
                        // stay in CollectEsc
                    } else {
                        self.buffer.push(byte);
                        self.state = ParserState::Osc22Semi;
                    }
                }
            }
        }
    }
}

pub fn format_kitty_flags(flags: libghostty_vt::key::KittyKeyFlags) -> String {
    if flags.is_empty() || flags == libghostty_vt::key::KittyKeyFlags::DISABLED {
        return "disabled".to_string();
    }
    let mut parts = Vec::new();
    if flags.contains(libghostty_vt::key::KittyKeyFlags::DISAMBIGUATE) {
        parts.push("DISAMBIGUATE");
    }
    if flags.contains(libghostty_vt::key::KittyKeyFlags::REPORT_EVENTS) {
        parts.push("REPORT_EVENTS");
    }
    if flags.contains(libghostty_vt::key::KittyKeyFlags::REPORT_ALTERNATES) {
        parts.push("REPORT_ALTERNATES");
    }
    if flags.contains(libghostty_vt::key::KittyKeyFlags::REPORT_ALL) {
        parts.push("REPORT_ALL");
    }
    if flags.contains(libghostty_vt::key::KittyKeyFlags::REPORT_ASSOCIATED) {
        parts.push("REPORT_ASSOCIATED");
    }
    if parts.is_empty() {
        parts.push("UNKNOWN");
    }
    parts.join("+")
}

pub struct TerminalStateTracker {
    prev_mouse_capture: Option<String>,
    prev_kitty_flags: Option<libghostty_vt::key::KittyKeyFlags>,
    prev_title: Option<String>,
    prev_screen: Option<libghostty_vt::screen::Screen>,
    prev_bracketed_paste: Option<bool>,
    prev_cursor_visible: Option<bool>,
}

impl TerminalStateTracker {
    pub fn new() -> Self {
        Self {
            prev_mouse_capture: None,
            prev_kitty_flags: None,
            prev_title: None,
            prev_screen: None,
            prev_bracketed_paste: None,
            prev_cursor_visible: None,
        }
    }

    pub fn update_and_log(&mut self, terminal: &libghostty_vt::Terminal<'_>) {
        use libghostty_vt::mode::Mode;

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
            let mut format = None;
            if terminal.mode(Mode::SGR_PIXELS_MOUSE).unwrap_or(false) {
                format = Some("Pixel Coords");
            } else if terminal.mode(Mode::SGR_MOUSE).unwrap_or(false) {
                format = Some("SGR Coords");
            } else if terminal.mode(Mode::URXVT_MOUSE).unwrap_or(false) {
                format = Some("URXVT Coords");
            } else if terminal.mode(Mode::UTF8_MOUSE).unwrap_or(false) {
                format = Some("UTF-8 Coords");
            }

            if let Some(fmt) = format {
                format!("{} ({}) events", base_mode, fmt)
            } else {
                format!("{} events", base_mode)
            }
        } else {
            "disabled".to_string()
        };

        if self.prev_mouse_capture.as_ref() != Some(&mouse_capture) {
            if self.prev_mouse_capture.is_some() {
                info!("Program changed mouse capture to: {}", mouse_capture);
            } else if mouse_capture != "disabled" {
                info!("Program changed mouse capture to: {}", mouse_capture);
            }
            self.prev_mouse_capture = Some(mouse_capture);
        }

        // 2. Kitty keyboard protocol flags
        if let Ok(flags) = terminal.kitty_keyboard_flags() {
            if self.prev_kitty_flags != Some(flags) {
                if self.prev_kitty_flags.is_some() {
                    if flags.is_empty() || flags == libghostty_vt::key::KittyKeyFlags::DISABLED {
                        info!("Program disabled kitty keyboard protocol");
                    } else {
                        info!(
                            "Program enabled kitty keyboard protocol: {}",
                            format_kitty_flags(flags)
                        );
                    }
                } else if !flags.is_empty() && flags != libghostty_vt::key::KittyKeyFlags::DISABLED
                {
                    info!(
                        "Program enabled kitty keyboard protocol: {}",
                        format_kitty_flags(flags)
                    );
                }
                self.prev_kitty_flags = Some(flags);
            }
        }

        // 3. Window title
        if let Ok(title) = terminal.title() {
            let title_str = String::from_utf8_lossy(title).into_owned();
            if self.prev_title.as_ref() != Some(&title_str) {
                if self.prev_title.is_some() {
                    info!("Program changed window title to: {:?}", title_str);
                }
                self.prev_title = Some(title_str);
            }
        }

        // 4. Screen buffer
        if let Ok(screen) = terminal.active_screen() {
            if self.prev_screen != Some(screen) {
                if self.prev_screen.is_some() {
                    let screen_name = match screen {
                        libghostty_vt::screen::Screen::Primary => "Primary Screen",
                        libghostty_vt::screen::Screen::Alternate => "Alternate Screen",
                    };
                    info!("Program changed screen buffer to: {}", screen_name);
                }
                self.prev_screen = Some(screen);
            }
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

        // 6. Cursor visible
        if let Ok(visible) = terminal.is_cursor_visible() {
            if self.prev_cursor_visible != Some(visible) {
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
}

#[cfg(test)]
mod tests {
    use std::{
        io,
        sync::{Arc, Mutex},
        time::Duration,
    };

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

        // JetBrains Mono at 22px, letterSpacing=1.0, lineHeight=1.0:
        //   char_advance ≈ 13.2 → cell_w = round(13.2 + 1.0) = 14
        //   bbox_h (ascent - descent) ≈ 29.x → cell_h = ceil(29.x * 1.0) = 30
        //   cols = floor(1080 / 14) = 77
        //   rows = floor(480  / 30) = 16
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
                delay: Duration::from_millis(0),
            },
        ];

        let (timeline, _, end) = build_timeline(&events, &Settings::default());
        assert_eq!(timeline.len(), 3);
        assert_eq!(timeline[0].at, Duration::from_millis(0));
        assert_eq!(timeline[1].at, Duration::from_millis(40));
        assert_eq!(timeline[2].at, Duration::from_millis(80));
        assert_eq!(end, Duration::from_millis(80));
    }
}

#[allow(unsafe_code)]
mod _unsafe_marker {
    // The `borrow_fd` helper above is `unsafe fn` so we tag the wrapper
    // module to keep `#![deny(unsafe_code)]` localised if we ever add it.
}
