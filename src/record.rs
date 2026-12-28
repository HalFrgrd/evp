use std::fs::{File, OpenOptions};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use libghostty_vt::render::{CellIterator, RenderState, RowIterator};
use nix::sys::termios::{self, SetArg, Termios};
use ratatui::{
    Terminal as RatatuiTerminal,
    backend::TerminaBackend,
    layout::{Constraint, Direction, Layout},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::Paragraph,
};
use tracing::{info, warn};
use unicode_width::UnicodeWidthChar;

use crate::keys::{KeyTranslator, MouseEncodeRequest, MouseTranslator};
use crate::pty::{Pty, PtySize};
use crate::recording::{MouseState, RawFrame, style_flags};
use crate::render_common::RenderOptions;
use crate::renderer;
use crate::runner::{capture, derive_options, encode_paste_bytes, init_terminal};
use crate::script::{
    Event, KeyAction, KeySpec, ModSet, MouseAction, MouseButton, NamedKey, ScrollDirection,
    Settings,
};
use crate::style::Theme;

fn map_termina_key(event: termina::event::KeyEvent) -> Option<(NamedKey, ModSet)> {
    let key = match event.code {
        termina::event::KeyCode::Char(c) => NamedKey::Char(c),
        termina::event::KeyCode::Enter => NamedKey::Enter,
        termina::event::KeyCode::Tab => NamedKey::Tab,
        termina::event::KeyCode::Backspace => NamedKey::Backspace,
        termina::event::KeyCode::Delete => NamedKey::Delete,
        termina::event::KeyCode::Insert => NamedKey::Insert,
        termina::event::KeyCode::Escape => NamedKey::Escape,
        termina::event::KeyCode::Up => NamedKey::Up,
        termina::event::KeyCode::Down => NamedKey::Down,
        termina::event::KeyCode::Left => NamedKey::Left,
        termina::event::KeyCode::Right => NamedKey::Right,
        termina::event::KeyCode::PageUp => NamedKey::PageUp,
        termina::event::KeyCode::PageDown => NamedKey::PageDown,
        termina::event::KeyCode::Home => NamedKey::Home,
        termina::event::KeyCode::End => NamedKey::End,
        termina::event::KeyCode::Function(1) => NamedKey::F1,
        termina::event::KeyCode::Function(2) => NamedKey::F2,
        termina::event::KeyCode::Function(3) => NamedKey::F3,
        termina::event::KeyCode::Function(4) => NamedKey::F4,
        termina::event::KeyCode::Function(5) => NamedKey::F5,
        termina::event::KeyCode::Function(6) => NamedKey::F6,
        termina::event::KeyCode::Function(7) => NamedKey::F7,
        termina::event::KeyCode::Function(8) => NamedKey::F8,
        termina::event::KeyCode::Function(9) => NamedKey::F9,
        termina::event::KeyCode::Function(10) => NamedKey::F10,
        termina::event::KeyCode::Function(11) => NamedKey::F11,
        termina::event::KeyCode::Function(12) => NamedKey::F12,
        termina::event::KeyCode::Modifier(m) => match m {
            termina::event::ModifierKeyCode::LeftShift
            | termina::event::ModifierKeyCode::RightShift => NamedKey::Shift,
            termina::event::ModifierKeyCode::LeftControl
            | termina::event::ModifierKeyCode::RightControl => NamedKey::Control,
            termina::event::ModifierKeyCode::LeftAlt
            | termina::event::ModifierKeyCode::RightAlt => NamedKey::Alt,
            termina::event::ModifierKeyCode::LeftSuper
            | termina::event::ModifierKeyCode::RightSuper => NamedKey::Super,
            _ => return None,
        },
        _ => return None,
    };

    let mods = ModSet {
        ctrl: event.modifiers.contains(termina::event::Modifiers::CONTROL),
        alt: event.modifiers.contains(termina::event::Modifiers::ALT),
        shift: event.modifiers.contains(termina::event::Modifiers::SHIFT),
        super_key: event.modifiers.contains(termina::event::Modifiers::SUPER),
    };

    Some((key, mods))
}

fn is_bare_modifier(key: NamedKey) -> bool {
    matches!(
        key,
        NamedKey::Shift | NamedKey::Control | NamedKey::Alt | NamedKey::Super
    )
}

fn map_termina_mods(modifiers: termina::event::Modifiers) -> ModSet {
    ModSet {
        ctrl: modifiers.contains(termina::event::Modifiers::CONTROL),
        alt: modifiers.contains(termina::event::Modifiers::ALT),
        shift: modifiers.contains(termina::event::Modifiers::SHIFT),
        super_key: modifiers.contains(termina::event::Modifiers::SUPER),
    }
}

fn map_termina_mouse(
    kind: termina::event::MouseEventKind,
) -> Option<(MouseAction, Option<MouseButton>)> {
    match kind {
        termina::event::MouseEventKind::Down(btn) => {
            Some((MouseAction::Press, map_mouse_button(btn)))
        }
        termina::event::MouseEventKind::Up(btn) => {
            Some((MouseAction::Release, map_mouse_button(btn)))
        }
        termina::event::MouseEventKind::Drag(btn) => {
            Some((MouseAction::Motion, map_mouse_button(btn)))
        }
        termina::event::MouseEventKind::Moved => Some((MouseAction::Motion, None)),
        termina::event::MouseEventKind::ScrollUp => {
            Some((MouseAction::Press, Some(MouseButton::WheelUp)))
        }
        termina::event::MouseEventKind::ScrollDown => {
            Some((MouseAction::Press, Some(MouseButton::WheelDown)))
        }
        termina::event::MouseEventKind::ScrollLeft
        | termina::event::MouseEventKind::ScrollRight => None,
    }
}

fn map_mouse_button(btn: termina::event::MouseButton) -> Option<MouseButton> {
    match btn {
        termina::event::MouseButton::Left => Some(MouseButton::Left),
        termina::event::MouseButton::Right => Some(MouseButton::Right),
        termina::event::MouseButton::Middle => Some(MouseButton::Middle),
    }
}

fn is_simple_char(key: NamedKey, mods: ModSet) -> bool {
    matches!(key, NamedKey::Char(_)) && !mods.ctrl && !mods.alt && !mods.super_key
}

fn flush_char_buffer(
    char_buffer: &mut String,
    recorded_events: &mut Vec<Event>,
    last_event_time: &mut Instant,
) {
    if !char_buffer.is_empty() {
        recorded_events.push(Event::Type {
            text: std::mem::take(char_buffer),
            delay: Duration::from_millis(50),
        });
        *last_event_time = Instant::now();
    }
}

fn format_size(bytes: u64) -> String {
    if bytes == 0 {
        return "0B".to_string();
    }
    let units = ["B", "kB", "MB", "GB", "TB", "PB"];
    let mut bytes_f = bytes as f64;
    let mut i = 0;
    while bytes_f >= 1000.0 && i < units.len() - 1 {
        bytes_f /= 1000.0;
        i += 1;
    }

    let formatted = if bytes_f >= 99.95 {
        format!("{bytes_f:.0}")
    } else if bytes_f >= 9.995 {
        format!("{bytes_f:.1}")
    } else {
        format!("{bytes_f:.2}")
    };

    if formatted.starts_with("1000") && i < units.len() - 1 {
        format!("1.00{}", units[i + 1])
    } else {
        format!("{formatted}{}", units[i])
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OutputStatus {
    /// Streaming output whose on-disk file size grows live during capture (`.gif`).
    LiveBytes(u64),
    /// Output format that buffers frames in memory until stop (`.svg`, `.svgz`, `.json`).
    Buffered { frames: u64 },
}

impl OutputStatus {
    fn is_buffered_path(path: &std::path::Path) -> bool {
        !path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("gif"))
    }

    fn format_label(self) -> String {
        match self {
            Self::LiveBytes(bytes) => format_size(bytes),
            Self::Buffered { frames: 0 } => "buffered".to_string(),
            Self::Buffered { frames } => format!("buffered, {frames}f"),
        }
    }
}

struct HeaderLayoutResult {
    height: u16,
    click_cells: Vec<(u16, u16)>,
}

fn layout_header(
    mut buf: Option<&mut ratatui::buffer::Buffer>,
    area: ratatui::layout::Rect,
    elapsed: Duration,
    show_dot: bool,
    is_hovered: bool,
    out_filename: &str,
    out_status: OutputStatus,
) -> HeaderLayoutResult {
    let mut click_cells = Vec::new();
    let mut x = area.x;
    let mut y = area.y;
    let width = area.width;

    if width == 0 {
        return HeaderLayoutResult {
            height: 0,
            click_cells,
        };
    }

    let dot_style = Style::default().fg(Color::Green);
    let normal_style = Style::default();
    let mut click_style = Style::default().add_modifier(Modifier::UNDERLINED);
    if is_hovered {
        click_style = click_style.add_modifier(Modifier::REVERSED);
    }

    let dot_text = if show_dot { "●" } else { " " };
    let seconds_str = format!("{}s", elapsed.as_secs());
    let status_str = out_status.format_label();
    let prefix_text = format!(
        " evp recording active ({seconds_str}) [{out_filename}: {status_str}]. To stop recording, exit the program or "
    );
    let click_text = "click here";
    let suffix_text = ".";

    let parts = [
        (dot_text, dot_style, false),
        (prefix_text.as_str(), normal_style, false),
        (click_text, click_style, true),
        (suffix_text, normal_style, false),
    ];

    for (text, style, is_click) in parts {
        for c in text.chars() {
            let cw = (c.width().unwrap_or(1) as u16).max(1);
            if x + cw > area.x + width {
                x = area.x;
                y += 1;
            }
            if let Some(ref mut b) = buf
                && y < area.y + area.height
            {
                let cell = &mut b[(x, y)];
                cell.set_char(c);
                cell.set_style(style);
            }
            if is_click {
                for offset in 0..cw {
                    click_cells.push((x + offset, y));
                }
            }
            x += cw;
        }
    }

    HeaderLayoutResult {
        height: (y - area.y) + 1,
        click_cells,
    }
}

fn draw_terminal_state(
    ratatui_term: &mut RatatuiTerminal<TerminaBackend<termina::PlatformTerminal>>,
    frame: &RawFrame,
    elapsed: Duration,
    host_mouse_pos: Option<(u16, u16)>,
    out_filename: &str,
    out_status: OutputStatus,
) -> Result<(u16, Vec<(u16, u16)>)> {
    let mut click_cells = Vec::new();
    let mut header_height = 1u16;

    ratatui_term.draw(|f| {
        let show_dot = (elapsed.as_millis() % 1000) < 500;

        let is_hovered = if let Some((m_col, m_row)) = host_mouse_pos {
            let dry_run = layout_header(
                None,
                f.area(),
                elapsed,
                show_dot,
                false,
                out_filename,
                out_status,
            );
            dry_run.click_cells.contains(&(m_col, m_row))
        } else {
            false
        };

        let dry_run = layout_header(
            None,
            f.area(),
            elapsed,
            show_dot,
            is_hovered,
            out_filename,
            out_status,
        );
        header_height = dry_run.height;

        let show_logs = f.area().height >= header_height + 1 + frame.rows + 1 + 3;
        let constraints = if show_logs {
            vec![
                Constraint::Length(header_height),
                Constraint::Length(1),
                Constraint::Length(frame.rows),
                Constraint::Length(1),
                Constraint::Min(0),
            ]
        } else {
            vec![
                Constraint::Length(header_height),
                Constraint::Length(1),
                Constraint::Min(0),
            ]
        };

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints(constraints)
            .split(f.area());

        let layout_res = layout_header(
            Some(f.buffer_mut()),
            chunks[0],
            elapsed,
            show_dot,
            is_hovered,
            out_filename,
            out_status,
        );
        click_cells = layout_res.click_cells;

        let divider_line = "─".repeat(chunks[1].width as usize);
        f.render_widget(Paragraph::new(divider_line), chunks[1]);

        let mut lines = Vec::with_capacity(frame.rows as usize);
        let cols = frame.cols as usize;

        for r in 0..(frame.rows as usize) {
            let mut spans = Vec::with_capacity(cols);
            let mut prev_is_wide = false;

            for c in 0..cols {
                let idx = r * cols + c;
                if idx >= frame.cells.len() {
                    break;
                }
                let cell = &frame.cells[idx];

                if prev_is_wide {
                    prev_is_wide = false;
                    continue;
                }

                prev_is_wide = cell
                    .text
                    .chars()
                    .next()
                    .is_some_and(|ch| ch.width() == Some(2));

                let mut style = Style::default()
                    .fg(Color::Rgb(cell.fg[0], cell.fg[1], cell.fg[2]))
                    .bg(Color::Rgb(cell.bg[0], cell.bg[1], cell.bg[2]));

                if cell.flags & style_flags::BOLD != 0 {
                    style = style.add_modifier(Modifier::BOLD);
                }
                if cell.flags & style_flags::ITALIC != 0 {
                    style = style.add_modifier(Modifier::ITALIC);
                }
                if cell.flags & style_flags::UNDERLINE != 0 {
                    style = style.add_modifier(Modifier::UNDERLINED);
                }
                if cell.flags & style_flags::INVERSE != 0 {
                    style = style.add_modifier(Modifier::REVERSED);
                }
                if cell.flags & style_flags::STRIKETHROUGH != 0 {
                    style = style.add_modifier(Modifier::CROSSED_OUT);
                }
                if cell.flags & style_flags::DIM != 0 {
                    style = style.add_modifier(Modifier::DIM);
                }

                let text = if cell.text.is_empty() {
                    " "
                } else {
                    &cell.text
                };
                spans.push(Span::styled(text.to_string(), style));
            }
            lines.push(Line::from(spans));
        }
        f.render_widget(Paragraph::new(lines), chunks[2]);

        if show_logs {
            let divider_line2 = "─".repeat(chunks[3].width as usize);
            f.render_widget(Paragraph::new(divider_line2), chunks[3]);

            let log_text = if let Ok(logs) = crate::telemetry::RECORDING_LOGS.lock() {
                let max_lines = chunks[4].height as usize;
                let start_idx = logs.len().saturating_sub(max_lines);
                let joined = logs[start_idx..].join("\n");
                use ansi_to_tui::IntoText;
                joined
                    .into_text()
                    .unwrap_or_else(|_| ratatui::text::Text::raw(joined))
            } else {
                ratatui::text::Text::raw("")
            };
            f.render_widget(Paragraph::new(log_text), chunks[4]);
        }

        if let Some((ccol, crow)) = frame.cursor
            && ccol < frame.cols
            && crow < frame.rows
        {
            f.set_cursor_position((ccol, crow + header_height + 1));
        }
    })?;

    Ok((header_height, click_cells))
}

fn perpendicular_distance(p: (u16, u16), line_start: (u16, u16), line_end: (u16, u16)) -> f32 {
    let dx = f32::from(line_end.0) - f32::from(line_start.0);
    let dy = f32::from(line_end.1) - f32::from(line_start.1);
    let len_sq = dx * dx + dy * dy;
    if len_sq < 0.01 {
        let diff_x = f32::from(p.0) - f32::from(line_start.0);
        let diff_y = f32::from(p.1) - f32::from(line_start.1);
        return (diff_x * diff_x + diff_y * diff_y).sqrt();
    }
    let num = (dy * f32::from(p.0) - dx * f32::from(p.1)
        + f32::from(line_end.0) * f32::from(line_start.1)
        - f32::from(line_end.1) * f32::from(line_start.0))
    .abs();
    num / len_sq.sqrt()
}

fn rdp_simplify(points: &[(u16, u16, Instant)], epsilon: f32) -> Vec<(u16, u16, Instant)> {
    if points.len() < 3 {
        return points.to_vec();
    }

    let mut dmax = 0.0;
    let mut index = 0;
    let end = points.len() - 1;
    let line_start = (points[0].0, points[0].1);
    let line_end = (points[end].0, points[end].1);

    for (i, pt) in points.iter().enumerate().take(end).skip(1) {
        let dist = perpendicular_distance((pt.0, pt.1), line_start, line_end);
        if dist > dmax {
            index = i;
            dmax = dist;
        }
    }

    if dmax > epsilon {
        let mut results1 = rdp_simplify(&points[0..=index], epsilon);
        let results2 = rdp_simplify(&points[index..], epsilon);
        results1.pop();
        results1.extend(results2);
        results1
    } else {
        vec![points[0], points[end]]
    }
}

/// Accumulates continuous mouse motion/drag points and flushes a simplified
/// `MouseMove` or `MouseDrag` event when paused >500ms or interrupted.
struct MouseSegmentTracker {
    points: Vec<(u16, u16, Instant)>,
    is_drag: bool,
    mods: ModSet,
}

impl MouseSegmentTracker {
    fn new(is_drag: bool, mods: ModSet) -> Self {
        Self {
            points: Vec::new(),
            is_drag,
            mods,
        }
    }

    fn add_point(&mut self, col: u16, row: u16, now: Instant) -> Option<Event> {
        if let Some(&last_point) = self.points.last() {
            if now.duration_since(last_point.2) > Duration::from_millis(500) {
                let ev = self.flush();
                self.points.push((col, row, now));
                return ev;
            }
            if last_point.0 == col && last_point.1 == row {
                *self.points.last_mut().unwrap() = (col, row, now);
                return None;
            }
        }
        self.points.push((col, row, now));
        None
    }

    fn flush(&mut self) -> Option<Event> {
        if self.points.len() < 2 {
            self.points.clear();
            return None;
        }

        let simplified = rdp_simplify(&self.points, 1.5);
        if simplified.len() < 2 {
            self.points.clear();
            return None;
        }

        let start = simplified.first().unwrap();
        let end = simplified.last().unwrap();
        let duration = end.2.duration_since(start.2);
        let delay = duration.max(Duration::from_millis(50));
        let coords: Vec<(u16, u16)> = simplified.iter().map(|p| (p.0, p.1)).collect();

        let ev = if self.is_drag {
            Some(Event::MouseDrag {
                coords,
                mods: self.mods,
                delay,
                easing: None,
            })
        } else {
            Some(Event::MouseMove {
                coords,
                mods: self.mods,
                delay,
                easing: None,
            })
        };

        self.points.clear();
        ev
    }
}

/// Restores terminal modes, alternate screen, original `termios`, and buffered
/// log output on drop (including early error returns and unwinds).
struct TerminalCapabilityGuard {
    tty: Option<(File, Termios)>,
    pushed_kitty_flags: bool,
}

impl TerminalCapabilityGuard {
    fn snapshot_before_raw_mode() -> Self {
        let tty = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/tty")
            .ok()
            .and_then(|file| {
                let orig = termios::tcgetattr(&file).ok()?;
                Some((file, orig))
            });
        Self {
            tty,
            pushed_kitty_flags: false,
        }
    }
}

impl Drop for TerminalCapabilityGuard {
    fn drop(&mut self) {
        use std::io::Write;
        use termina::escape::csi::{Csi, DecPrivateMode, DecPrivateModeCode, Keyboard, Mode};

        let write_reset_sequences = |w: &mut dyn Write, pushed_kitty: bool| {
            if pushed_kitty {
                let _ = write!(w, "{}", Csi::Keyboard(Keyboard::PopFlags(1)));
            }
            for code in [
                DecPrivateModeCode::BracketedPaste,
                DecPrivateModeCode::MouseTracking,
                DecPrivateModeCode::ButtonEventMouse,
                DecPrivateModeCode::AnyEventMouse,
                DecPrivateModeCode::SGRPixelsMouse,
                DecPrivateModeCode::SGRMouse,
                DecPrivateModeCode::ClearAndEnableAlternateScreen,
            ] {
                let _ = write!(
                    w,
                    "{}",
                    Csi::Mode(Mode::ResetDecPrivateMode(DecPrivateMode::Code(code)))
                );
            }
            let _ = w.flush();
        };

        if let Some((ref mut tty_file, ref orig_termios)) = self.tty {
            write_reset_sequences(tty_file, self.pushed_kitty_flags);
            let _ = termios::tcsetattr(tty_file, SetArg::TCSANOW, orig_termios);
        } else {
            let mut stdout = std::io::stdout();
            write_reset_sequences(&mut stdout, self.pushed_kitty_flags);
        }

        crate::telemetry::SUSPEND_LOGGING.store(false, std::sync::atomic::Ordering::SeqCst);
        if let Ok(mut logs) = crate::telemetry::RECORDING_LOGS.lock() {
            for log_line in logs.drain(..) {
                eprintln!("{log_line}");
            }
        }
    }
}

/// Host terminal cell dimensions in pixels used to translate DEC 1016
/// SGR-Pixels coordinates into host cells and scaled guest surface pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
struct HostPixelGeometry {
    cell_width: f32,
    cell_height: f32,
}

impl HostPixelGeometry {
    fn from_cell_size(width: f32, height: f32) -> Option<Self> {
        if width.is_finite() && height.is_finite() && width >= 1.0 && height >= 1.0 {
            Some(Self {
                cell_width: width,
                cell_height: height,
            })
        } else {
            None
        }
    }

    fn from_window_size(ws: termina::WindowSize) -> Option<Self> {
        let px_w = ws.pixel_width.filter(|&w| w > 0)?;
        let px_h = ws.pixel_height.filter(|&h| h > 0)?;
        if ws.cols == 0 || ws.rows == 0 {
            return None;
        }
        Self::from_cell_size(
            f32::from(px_w) / f32::from(ws.cols),
            f32::from(px_h) / f32::from(ws.rows),
        )
    }
}

/// Resolve host cell pixel geometry from probe responses and `TIOCGWINSZ`,
/// returning `None` unless the host terminal confirmed DEC mode 1016 support
/// AND valid non-zero cell pixel dimensions were determined.
fn resolve_host_pixel_geometry(
    supports_sgr_pixels: bool,
    cell_size_report: Option<(f32, f32)>,
    text_area_report: Option<(f32, f32)>,
    ws: termina::WindowSize,
) -> Option<HostPixelGeometry> {
    if !supports_sgr_pixels {
        return None;
    }
    if let Some((cw, ch)) = cell_size_report
        && let Some(geom) = HostPixelGeometry::from_cell_size(cw, ch)
    {
        return Some(geom);
    }
    if let Some((tw, th)) = text_area_report
        && ws.cols > 0
        && ws.rows > 0
        && let Some(geom) =
            HostPixelGeometry::from_cell_size(tw / f32::from(ws.cols), th / f32::from(ws.rows))
    {
        return Some(geom);
    }
    HostPixelGeometry::from_window_size(ws)
}

/// Probe the host terminal for DEC mode 1016 (SGR-Pixels) support and cell
/// pixel dimensions using `termina`'s own `EventReader` with a `DA1` fence so
/// no response bytes leak into the recording loop and user input stays buffered.
fn probe_host_sgr_pixels(
    host_terminal: &mut termina::PlatformTerminal,
    ws: termina::WindowSize,
) -> Option<HostPixelGeometry> {
    use std::io::Write;
    use termina::Terminal as TerminaTerminalTrait;
    use termina::escape::csi::{
        Csi, DecModeSetting, DecPrivateMode, DecPrivateModeCode, Device, Mode, Window,
    };

    let write_ok = write!(
        host_terminal,
        "{}{}{}{}",
        Csi::Mode(Mode::QueryDecPrivateMode(DecPrivateMode::Code(
            DecPrivateModeCode::SGRPixelsMouse
        ))),
        Csi::Window(Box::new(Window::ReportCellSizePixels)),
        Csi::Window(Box::new(Window::ReportTextAreaSizePixels)),
        Csi::Device(Device::RequestPrimaryDeviceAttributes),
    )
    .is_ok()
        && host_terminal.flush().is_ok();

    if !write_ok {
        return None;
    }

    let deadline = Instant::now() + Duration::from_millis(150);
    let mut supports_sgr_pixels = false;
    let mut cell_size_report: Option<(f32, f32)> = None;
    let mut text_area_report: Option<(f32, f32)> = None;

    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        if remaining.is_zero() {
            break;
        }
        match host_terminal.poll(|ev| ev.is_escape(), Some(remaining)) {
            Ok(true) => match host_terminal.read(|ev| ev.is_escape()) {
                Ok(termina::Event::Csi(Csi::Mode(Mode::ReportDecPrivateMode {
                    mode: DecPrivateMode::Code(DecPrivateModeCode::SGRPixelsMouse),
                    setting,
                }))) => {
                    supports_sgr_pixels = matches!(
                        setting,
                        DecModeSetting::Set
                            | DecModeSetting::Reset
                            | DecModeSetting::PermanentlySet
                    );
                }
                Ok(termina::Event::Csi(Csi::Window(win))) => match *win {
                    Window::ReportCellSizePixelsResponse {
                        width: Some(w),
                        height: Some(h),
                    } if w > 0 && h > 0 => {
                        cell_size_report = Some((w as f32, h as f32));
                    }
                    Window::ReportTextAreaSizePixelsResponse {
                        width: Some(w),
                        height: Some(h),
                    } if w > 0 && h > 0 => {
                        text_area_report = Some((w as f32, h as f32));
                    }
                    _ => {}
                },
                Ok(termina::Event::Csi(Csi::Device(Device::DeviceAttributes(_)))) => {
                    break;
                }
                Ok(_) => {}
                Err(_) => break,
            },
            _ => break,
        }
    }

    resolve_host_pixel_geometry(supports_sgr_pixels, cell_size_report, text_area_report, ws)
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct TranslatedHostMouse {
    host_col: u16,
    host_row: u16,
    pty_row: u16,
    /// Visual mouse position in cell-center coordinates for GIF/SVG overlay.
    visual_pos: (f32, f32),
    /// Scaled pixel coordinates in the guest PTY surface (`None` in cell mode).
    guest_pixel_coords: Option<(u16, u16)>,
}

/// Translate a `termina::event::MouseEvent`'s `(column, row)` from either
/// cell coordinates (SGR 1006) or 0-based host pixels (SGR-Pixels 1016) into
/// host cell coordinates, guest PTY cell coordinates, visual cursor position,
/// and guest surface pixels.
#[allow(clippy::too_many_arguments)]
fn translate_host_mouse(
    raw_x: u16,
    raw_y: u16,
    pixel_geom: Option<HostPixelGeometry>,
    header_height: u16,
    guest_cols: u16,
    guest_rows: u16,
    guest_cell_w: u32,
    guest_cell_h: u32,
) -> TranslatedHostMouse {
    let header_rows = header_height + 1;
    let Some(geom) = pixel_geom else {
        let pty_row = raw_y.saturating_sub(header_rows);
        return TranslatedHostMouse {
            host_col: raw_x,
            host_row: raw_y,
            pty_row,
            visual_pos: (f32::from(raw_x), f32::from(pty_row)),
            guest_pixel_coords: None,
        };
    };

    let frac_host_col = f32::from(raw_x) / geom.cell_width;
    let frac_host_row = f32::from(raw_y) / geom.cell_height;
    let host_col = frac_host_col.floor().max(0.0) as u16;
    let host_row = frac_host_row.floor().max(0.0) as u16;
    let pty_row = host_row.saturating_sub(header_rows);

    let max_col = f32::from(guest_cols.max(1));
    let max_row = f32::from(guest_rows.max(1));
    let pty_frac_col = frac_host_col.clamp(0.0, max_col);
    let pty_frac_row = (frac_host_row - f32::from(header_rows)).clamp(0.0, max_row);

    let surface_w = u32::from(guest_cols)
        .saturating_mul(guest_cell_w.max(1))
        .saturating_sub(1);
    let surface_h = u32::from(guest_rows)
        .saturating_mul(guest_cell_h.max(1))
        .saturating_sub(1);
    let guest_px_x = (pty_frac_col * guest_cell_w.max(1) as f32)
        .floor()
        .clamp(0.0, surface_w as f32) as u16;
    let guest_px_y = (pty_frac_row * guest_cell_h.max(1) as f32)
        .floor()
        .clamp(0.0, surface_h as f32) as u16;

    // Renderers add `+ 0.5 * cell` to `mouse_cursor`, so subtract `0.5` here
    // to map surface-edge fractional cells onto exact pixel positions.
    let visual_pos = (pty_frac_col - 0.5, pty_frac_row - 0.5);

    TranslatedHostMouse {
        host_col,
        host_row,
        pty_row,
        visual_pos,
        guest_pixel_coords: Some((guest_px_x, guest_px_y)),
    }
}

/// Interactive PTY multiplexer that records inputs to a `.tape` file and streams
/// captured frames to a background GIF/SVG/JSON renderer.
pub fn record(
    tape_path: PathBuf,
    shell: Option<String>,
    override_cols: Option<u16>,
    override_rows: Option<u16>,
    theme_name: Option<String>,
    output_override: Option<PathBuf>,
    fps: u64,
) -> Result<()> {
    use std::io::Write;
    use termina::Terminal as TerminaTerminalTrait;
    use termina::escape::csi::{
        Csi, DecPrivateMode, DecPrivateModeCode, Keyboard, KittyKeyboardFlags, Mode,
    };

    let mut host_terminal =
        termina::PlatformTerminal::new().context("creating PlatformTerminal")?;
    let ws = host_terminal
        .get_dimensions()
        .context("getting host terminal size")?;

    let cols = override_cols.unwrap_or(ws.cols);
    let rows = override_rows.unwrap_or(ws.rows.saturating_sub(2));
    if cols == 0 || rows == 0 {
        bail!("terminal dimensions are too small for evp recording");
    }

    // Snapshot original cooked termios BEFORE entering raw mode so `Drop`
    // restores the genuine pre-recording terminal state on any error path.
    let mut guard = TerminalCapabilityGuard::snapshot_before_raw_mode();
    crate::telemetry::SUSPEND_LOGGING.store(true, std::sync::atomic::Ordering::SeqCst);
    host_terminal
        .enter_raw_mode()
        .context("entering raw mode")?;

    let mut host_pixel_geom = probe_host_sgr_pixels(&mut host_terminal, ws);
    let mouse_coord_mode = if host_pixel_geom.is_some() {
        DecPrivateModeCode::SGRPixelsMouse
    } else {
        DecPrivateModeCode::SGRMouse
    };
    info!(
        sgr_pixels = host_pixel_geom.is_some(),
        ?host_pixel_geom,
        "configured host terminal mouse coordinate mode"
    );

    for code in [
        DecPrivateModeCode::ClearAndEnableAlternateScreen,
        DecPrivateModeCode::MouseTracking,
        DecPrivateModeCode::ButtonEventMouse,
        DecPrivateModeCode::AnyEventMouse,
        mouse_coord_mode,
        DecPrivateModeCode::BracketedPaste,
    ] {
        write!(
            host_terminal,
            "{}",
            Csi::Mode(Mode::SetDecPrivateMode(DecPrivateMode::Code(code)))
        )?;
    }

    // Disambiguate escape codes and alternate keys without requesting
    // standalone modifier key-events (`REPORT_ALL_KEYS_AS_ESCAPE_CODES`),
    // avoiding spurious `Shift`/`Ctrl` commands in recorded `.tape` scripts.
    let flags =
        KittyKeyboardFlags::DISAMBIGUATE_ESCAPE_CODES | KittyKeyboardFlags::REPORT_ALTERNATE_KEYS;
    write!(
        host_terminal,
        "{}",
        Csi::Keyboard(Keyboard::PushFlags(flags))
    )?;
    host_terminal.flush()?;
    guard.pushed_kitty_flags = true;

    let fps_clamped = fps.max(1);
    let mut settings = Settings {
        cols: Some(cols),
        rows: Some(rows),
        framerate: fps_clamped.min(u64::from(u32::MAX)) as u32,
        shell: shell.clone(),
        ..Settings::default()
    };
    if let Some(ref t_name) = theme_name
        && let Ok(theme) = Theme::from_spec(t_name)
    {
        settings.theme = theme;
    }

    let cfg = derive_options(&settings);
    let pty_size = PtySize {
        cols,
        rows,
        px_w: u32::from(cols)
            .saturating_mul(cfg.cell_width_px)
            .min(u32::from(u16::MAX)) as u16,
        px_h: u32::from(rows)
            .saturating_mul(cfg.cell_height_px)
            .min(u32::from(u16::MAX)) as u16,
    };

    info!(cols, rows, ?shell, "starting interactive recording");
    let (pty, mut child) = Pty::spawn(shell.as_deref(), &[], pty_size, false)
        .context("spawning PTY for record session")?;

    let (mut terminal, mut state_tracker, _shared_size) = init_terminal(
        cols,
        rows,
        cfg.cell_width_px,
        cfg.cell_height_px,
        pty.try_clone()?,
        &settings.theme,
    )?;

    let mut translator = KeyTranslator::new()?;
    let mut mouse_translator = MouseTranslator::new()?;

    let out_path = output_override.unwrap_or_else(|| tape_path.with_extension("gif"));
    let render_opts = RenderOptions {
        font_path: settings.font_family.clone(),
        font_size: settings.font_size,
        line_height: settings.line_height,
        letter_spacing: settings.letter_spacing,
        frame_style: cfg.frame_style,
        no_system_fonts: false,
        theme: settings.theme.clone(),
        window_bar_title: settings.window_bar_title.clone(),
        window_bar_font_family: settings.window_bar_font_family.clone(),
        window_bar_font_size: settings.window_bar_font_size,
    };
    let backend = renderer::RendererBackend::for_path(&out_path, &render_opts, true, false)?;

    let renderer_handle = renderer::spawn_renderer(cfg, backend, out_path.clone())
        .context("spawning background renderer")?;
    let renderer_tx = renderer_handle.tx.clone();

    let reader = host_terminal.event_reader();
    let (event_tx, event_rx) = crossbeam_channel::bounded(1024);
    std::thread::spawn(move || {
        while let Ok(event) = reader.read(|_| true) {
            if event_tx.send(event).is_err() {
                break;
            }
        }
    });

    let pty_read_clone = pty.try_clone().context("cloning pty for read thread")?;
    let (pty_tx, pty_rx) = crossbeam_channel::bounded(1024);
    std::thread::spawn(move || {
        use nix::errno::Errno;
        use nix::poll::{PollFd, PollFlags};
        let mut buf = [0u8; 8192];
        loop {
            let mut poll_fds = [PollFd::new(
                pty_read_clone.as_fd(),
                PollFlags::POLLIN | PollFlags::POLLHUP,
            )];
            match nix::poll::poll(&mut poll_fds, Option::<u16>::None) {
                Ok(0) => continue,
                Err(Errno::EINTR) => continue,
                Err(_) => {
                    let _ = pty_tx.send(vec![]);
                    break;
                }
                Ok(_) => {
                    let saw_hup = poll_fds[0]
                        .revents()
                        .is_some_and(|r| r.contains(PollFlags::POLLHUP));
                    match nix::unistd::read(pty_read_clone.as_fd(), &mut buf) {
                        Ok(0) => {
                            let _ = pty_tx.send(vec![]);
                            break;
                        }
                        Ok(n) => {
                            if pty_tx.send(buf[..n].to_vec()).is_err() {
                                break;
                            }
                        }
                        Err(Errno::EINTR) => continue,
                        Err(Errno::EAGAIN) if !saw_hup => continue,
                        Err(_) => {
                            let _ = pty_tx.send(vec![]);
                            break;
                        }
                    }
                }
            }
        }
    });

    let ticker = crossbeam_channel::tick(Duration::from_secs_f64(1.0 / fps_clamped as f64));

    let mut recorded_events = Vec::new();
    let start_time = Instant::now();
    let mut last_event_time = start_time;
    let mut char_buffer = String::new();
    let mut active_tracker: Option<MouseSegmentTracker> = None;

    {
        let backend = TerminaBackend::new(host_terminal);
        let mut ratatui_term = RatatuiTerminal::new(backend)?;
        ratatui_term.draw(|_| {})?;

        let out_filename = out_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("output.gif");
        let is_buffered_output = OutputStatus::is_buffered_path(&out_path);
        let cursor_accent = settings.theme.cursor_accent_rgb().ok().flatten();
        let mut current_mouse_col = 0u16;
        let mut current_mouse_row = 0u16;
        let mut is_dragging = false;
        let mut drag_start_col = 0u16;
        let mut drag_start_row = 0u16;
        let mut current_mouse_pos: Option<(f32, f32, MouseState)> = None;
        let mut last_mouse_move_time = start_time;
        let mut host_mouse_pos: Option<(u16, u16)> = None;
        let mut click_here_cells: Vec<(u16, u16)> = Vec::new();
        let mut header_height = 1u16;
        let mut last_rendered_frame: Option<RawFrame> = None;
        let mut captured_frames = 0u64;
        let mut cached_out_status = if is_buffered_output {
            OutputStatus::Buffered { frames: 0 }
        } else {
            OutputStatus::LiveBytes(0)
        };

        let mut render_state = RenderState::new()?;
        let mut row_it = RowIterator::new()?;
        let mut cell_it = CellIterator::new()?;
        let mut kitty_capture = crate::kitty::KittyCaptureState::new()?;
        let mut last_cursor_moved_at = None;
        let mut prev_cursor_pos = None;

        loop {
            crossbeam_channel::select! {
                recv(pty_rx) -> res => {
                    match res {
                        Ok(data) => {
                            if data.is_empty() {
                                break;
                            }
                            terminal.vt_write(&data);
                            state_tracker.update_and_log(&terminal);
                        }
                        Err(_) => break,
                    }
                }
                recv(event_rx) -> res => {
                    let Ok(event) = res else { break };
                    match event {
                        termina::Event::Key(key_event) => {
                            if key_event.kind == termina::event::KeyEventKind::Release {
                                continue;
                            }
                            let Some((named_key, mods)) = map_termina_key(key_event) else {
                                continue;
                            };
                            if is_bare_modifier(named_key) {
                                continue;
                            }

                            if let Some(mut tracker) = active_tracker.take()
                                && let Some(ev) = tracker.flush()
                            {
                                recorded_events.push(ev);
                            }

                            let key_spec = KeySpec { key: named_key, mods };
                            let now = Instant::now();
                            let idle_duration = now.duration_since(last_event_time);

                            if idle_duration > Duration::from_secs(1) || !is_simple_char(named_key, mods) {
                                flush_char_buffer(&mut char_buffer, &mut recorded_events, &mut last_event_time);
                            }

                            let current_idle = now.duration_since(last_event_time);
                            if current_idle > Duration::from_millis(50) && char_buffer.is_empty() {
                                recorded_events.push(Event::Sleep(current_idle));
                                last_event_time = now;
                            }

                            if is_simple_char(named_key, mods) {
                                if let NamedKey::Char(c) = named_key {
                                    char_buffer.push(c);
                                }
                            } else {
                                recorded_events.push(Event::Key {
                                    key: key_spec.clone(),
                                    action: KeyAction::Press,
                                    count: 1,
                                    delay: Duration::from_millis(50),
                                });
                                last_event_time = now;
                            }

                            if let Ok(bytes) = translator.encode(&key_spec, KeyAction::Press, &terminal) {
                                pty.write(bytes);
                            }
                        }
                        termina::Event::Mouse(mouse_event) => {
                            let translated = translate_host_mouse(
                                mouse_event.column,
                                mouse_event.row,
                                host_pixel_geom,
                                header_height,
                                cols,
                                rows,
                                cfg.cell_width_px,
                                cfg.cell_height_px,
                            );
                            let col = translated.host_col;
                            let row = translated.host_row;
                            host_mouse_pos = Some((col, row));

                            let is_click_here = click_here_cells.contains(&(col, row));
                            if is_click_here
                                && matches!(
                                    mouse_event.kind,
                                    termina::event::MouseEventKind::Down(termina::event::MouseButton::Left)
                                )
                            {
                                child.kill_and_reap();
                                break;
                            }

                            // Redraw header immediately when hovering over the header/divider bar.
                            if is_click_here || row < header_height + 1 {
                                if let Some(ref frame) = last_rendered_frame
                                    && let Ok((height, cells)) = draw_terminal_state(
                                        &mut ratatui_term,
                                        frame,
                                        start_time.elapsed(),
                                        host_mouse_pos,
                                        out_filename,
                                        cached_out_status,
                                    )
                                {
                                    header_height = height;
                                    click_here_cells = cells;
                                }
                                continue;
                            }

                            let Some((action, button)) = map_termina_mouse(mouse_event.kind) else {
                                continue;
                            };
                            let pty_row = translated.pty_row;
                            if col >= cols || pty_row >= rows {
                                continue;
                            }

                            let now = Instant::now();
                            last_mouse_move_time = now;
                            flush_char_buffer(&mut char_buffer, &mut recorded_events, &mut last_event_time);

                            match action {
                                MouseAction::Press if button == Some(MouseButton::Left) => {
                                    is_dragging = true;
                                }
                                MouseAction::Release if button == Some(MouseButton::Left) => {
                                    is_dragging = false;
                                }
                                _ => {}
                            }

                            let mouse_state = if is_dragging {
                                MouseState::Dragging
                            } else if action == MouseAction::Press {
                                MouseState::Clicking
                            } else {
                                MouseState::Moving
                            };
                            current_mouse_pos = Some((
                                translated.visual_pos.0,
                                translated.visual_pos.1,
                                mouse_state,
                            ));

                            let is_drag = action == MouseAction::Motion && is_dragging;
                            let is_move = action == MouseAction::Motion && !is_dragging;
                            let ev_mods = map_termina_mods(mouse_event.modifiers);

                            if is_drag || is_move {
                                let start_new = match active_tracker {
                                    Some(ref mut tracker) if tracker.is_drag != is_drag => {
                                        if let Some(ev) = tracker.flush() {
                                            recorded_events.push(ev);
                                        }
                                        true
                                    }
                                    None => true,
                                    Some(_) => false,
                                };

                                if start_new {
                                    let mut tracker = MouseSegmentTracker::new(is_drag, ev_mods);
                                    tracker.points.push((current_mouse_col, current_mouse_row, last_event_time));
                                    active_tracker = Some(tracker);
                                }

                                if let Some(ref mut tracker) = active_tracker
                                    && let Some(ev) = tracker.add_point(col, pty_row, now)
                                {
                                    recorded_events.push(ev);
                                }
                                current_mouse_col = col;
                                current_mouse_row = pty_row;
                                last_event_time = now;
                            } else {
                                let mut flushed_drag = false;
                                if let Some(mut tracker) = active_tracker.take() {
                                    let was_drag = tracker.is_drag;
                                    if let Some(ev) = tracker.flush() {
                                        flushed_drag = was_drag;
                                        recorded_events.push(ev);
                                    }
                                }

                                let current_idle = now.duration_since(last_event_time);
                                if current_idle > Duration::from_millis(50) {
                                    recorded_events.push(Event::Sleep(current_idle));
                                }

                                match action {
                                    MouseAction::Press => {
                                        if button == Some(MouseButton::Left) {
                                            drag_start_col = col;
                                            drag_start_row = pty_row;
                                        } else if button == Some(MouseButton::WheelUp) {
                                            recorded_events.push(Event::MouseScroll {
                                                col,
                                                row: pty_row,
                                                direction: ScrollDirection::Up,
                                                mods: ev_mods,
                                                delay: Duration::from_millis(50),
                                            });
                                        } else if button == Some(MouseButton::WheelDown) {
                                            recorded_events.push(Event::MouseScroll {
                                                col,
                                                row: pty_row,
                                                direction: ScrollDirection::Down,
                                                mods: ev_mods,
                                                delay: Duration::from_millis(50),
                                            });
                                        }
                                        current_mouse_col = col;
                                        current_mouse_row = pty_row;
                                    }
                                    MouseAction::Release => {
                                        if button == Some(MouseButton::Left) {
                                            if col == drag_start_col && pty_row == drag_start_row {
                                                recorded_events.push(Event::Click {
                                                    col,
                                                    row: pty_row,
                                                    mods: ev_mods,
                                                    delay: Duration::from_millis(50),
                                                });
                                            } else if !flushed_drag {
                                                recorded_events.push(Event::MouseDrag {
                                                    coords: vec![(drag_start_col, drag_start_row), (col, pty_row)],
                                                    mods: ev_mods,
                                                    delay: Duration::from_millis(50),
                                                    easing: None,
                                                });
                                            }
                                        } else if button == Some(MouseButton::Right) {
                                            recorded_events.push(Event::RightClick {
                                                col,
                                                row: pty_row,
                                                mods: ev_mods,
                                                delay: Duration::from_millis(50),
                                            });
                                        }
                                        current_mouse_col = col;
                                        current_mouse_row = pty_row;
                                    }
                                    MouseAction::Motion => {}
                                }
                                last_event_time = now;
                            }

                            if let Ok(bytes) = mouse_translator.encode(
                                MouseEncodeRequest {
                                    action,
                                    button,
                                    col,
                                    row: pty_row,
                                    pixel_coords: translated.guest_pixel_coords,
                                    mods: ev_mods,
                                    cols,
                                    rows,
                                    cell_width_px: cfg.cell_width_px,
                                    cell_height_px: cfg.cell_height_px,
                                },
                                &terminal,
                            ) && !bytes.is_empty()
                            {
                                pty.write(bytes);
                            }
                        }
                        termina::Event::Paste(text) => {
                            flush_char_buffer(&mut char_buffer, &mut recorded_events, &mut last_event_time);
                            let now = Instant::now();
                            let idle_duration = now.duration_since(last_event_time);
                            if idle_duration > Duration::from_millis(50) {
                                recorded_events.push(Event::Sleep(idle_duration));
                            }
                            recorded_events.push(Event::Type {
                                text: text.clone(),
                                delay: Duration::from_millis(50),
                            });
                            last_event_time = now;
                            let payload = encode_paste_bytes(&text, &terminal);
                            pty.write(&payload);
                        }
                        termina::Event::WindowResized(ws) => {
                            // Keep pixel-to-cell ratio in sync if the host terminal font
                            // or DPI changed while in SGR-Pixels mode.
                            if host_pixel_geom.is_some()
                                && let Some(updated) = HostPixelGeometry::from_window_size(ws)
                            {
                                host_pixel_geom = Some(updated);
                            }
                            // Resize only the host Ratatui viewport; keep the recorded
                            // guest PTY & libghostty dimensions locked so fixed-dimension
                            // GIF/SVG/JSON output streams remain valid.
                            let _ = ratatui_term.resize(ratatui::prelude::Rect::new(0, 0, ws.cols, ws.rows));
                        }
                        _ => {}
                    }
                }
                recv(ticker) -> _ => {
                    let _loop_timer = crate::telemetry::ScopeTimer::new("record_tick_total");
                    let elapsed = start_time.elapsed();
                    let capture_res = {
                        let _cap_timer = crate::telemetry::ScopeTimer::new("record_capture");
                        capture(
                            &mut render_state,
                            &mut row_it,
                            &mut cell_it,
                            &mut kitty_capture,
                            &mut terminal,
                            elapsed,
                            cols,
                            rows,
                            cfg.cell_width_px,
                            cfg.cell_height_px,
                            settings.cursor_blink,
                            &mut last_cursor_moved_at,
                            &mut prev_cursor_pos,
                            cursor_accent,
                        )
                    };
                    if let Ok((mut frame, _)) = capture_res {
                        if Instant::now().duration_since(last_mouse_move_time) > Duration::from_secs(3) {
                            current_mouse_pos = None;
                        }
                        frame.mouse_cursor = current_mouse_pos;

                        captured_frames += 1;
                        cached_out_status = if is_buffered_output {
                            OutputStatus::Buffered {
                                frames: captured_frames,
                            }
                        } else {
                            OutputStatus::LiveBytes(
                                std::fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0),
                            )
                        };
                        let draw_res = {
                            let _draw_timer = crate::telemetry::ScopeTimer::new("record_draw_terminal_state");
                            draw_terminal_state(
                                &mut ratatui_term,
                                &frame,
                                elapsed,
                                host_mouse_pos,
                                out_filename,
                                cached_out_status,
                            )
                        };
                        if let Ok((height, cells)) = draw_res {
                            header_height = height;
                            click_here_cells = cells;
                        }

                        last_rendered_frame = Some(frame.clone());
                        let _send_timer = crate::telemetry::ScopeTimer::new("record_send_frame");
                        let _ = renderer_tx.try_send(frame);
                    }
                }
            }
        }

        while event_rx.try_recv().is_ok() {}
    }

    drop(guard);

    info!("interactive session finished; compiling recording in background...");

    if let Some(mut tracker) = active_tracker.take()
        && let Some(ev) = tracker.flush()
    {
        recorded_events.push(ev);
    }
    flush_char_buffer(&mut char_buffer, &mut recorded_events, &mut last_event_time);

    let tape_content = crate::script::write_tape_script(
        &recorded_events,
        &out_path,
        shell.as_deref(),
        cols,
        rows,
        theme_name.as_deref(),
    );

    std::fs::write(&tape_path, tape_content)
        .with_context(|| format!("writing tape file to {}", tape_path.display()))?;

    if let Err(e) = crate::script::parse_path(&tape_path) {
        warn!(
            "Generated tape file `{}` is invalid: {e:#}",
            tape_path.display()
        );
    }

    drop(renderer_tx);
    renderer_handle
        .join()
        .context("awaiting background renderer compilation")?;

    child.kill_and_reap();
    info!(
        tape = %tape_path.display(),
        output = %out_path.display(),
        "recording completed successfully"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use ratatui::{buffer::Buffer, layout::Rect};

    use super::{
        HostPixelGeometry, OutputStatus, format_size, layout_header, resolve_host_pixel_geometry,
        translate_host_mouse,
    };

    #[test]
    fn test_format_size() {
        assert_eq!(format_size(0), "0B");
        assert_eq!(format_size(999), "999B");
        assert_eq!(format_size(1000), "1.00kB");
        assert_eq!(format_size(1050), "1.05kB");
        assert_eq!(format_size(9880), "9.88kB");
        assert_eq!(format_size(34600), "34.6kB");
        assert_eq!(format_size(105000), "105kB");
        assert_eq!(format_size(999000), "999kB");
        assert_eq!(format_size(999900), "1.00MB");
        assert_eq!(format_size(1000000), "1.00MB");
        assert_eq!(format_size(34600000), "34.6MB");
    }

    #[test]
    fn output_status_distinguishes_streaming_gif_from_buffered_formats() {
        assert!(!OutputStatus::is_buffered_path(Path::new("demo.gif")));
        assert!(!OutputStatus::is_buffered_path(Path::new("DEMO.GIF")));
        assert!(OutputStatus::is_buffered_path(Path::new("demo.svg")));
        assert!(OutputStatus::is_buffered_path(Path::new("demo.svgz")));
        assert!(OutputStatus::is_buffered_path(Path::new("demo.json")));

        assert_eq!(OutputStatus::LiveBytes(0).format_label(), "0B");
        assert_eq!(OutputStatus::LiveBytes(14_300).format_label(), "14.3kB");
        assert_eq!(
            OutputStatus::Buffered { frames: 0 }.format_label(),
            "buffered"
        );
        assert_eq!(
            OutputStatus::Buffered { frames: 42 }.format_label(),
            "buffered, 42f"
        );
    }

    #[test]
    fn layout_header_renders_buffered_status_and_tracks_click_target() {
        let area = Rect::new(0, 0, 60, 4);
        let mut buf = Buffer::empty(area);
        let res = layout_header(
            Some(&mut buf),
            area,
            Duration::from_secs(7),
            true,
            false,
            "demo.svg",
            OutputStatus::Buffered { frames: 120 },
        );
        assert_eq!(res.height, 2);

        let rendered: String = (0..res.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("");
        assert!(rendered.contains("evp recording active (7s) [demo.svg: buffered, 120f]."));

        let clicked_text: String = res
            .click_cells
            .iter()
            .map(|&(x, y)| buf[(x, y)].symbol())
            .collect();
        assert_eq!(clicked_text, "click here");
    }

    #[test]
    fn host_pixel_geometry_precedence_and_fallback() {
        let ws = termina::WindowSize {
            cols: 80,
            rows: 24,
            pixel_width: Some(800),
            pixel_height: Some(480),
        };

        // Disabled when mode 1016 is unsupported.
        assert_eq!(
            resolve_host_pixel_geometry(false, Some((10.0, 20.0)), Some((800.0, 480.0)), ws),
            None
        );
        // Prefers CSI 16t cell report over CSI 14t and winsize.
        assert_eq!(
            resolve_host_pixel_geometry(true, Some((12.0, 24.0)), Some((800.0, 480.0)), ws),
            Some(HostPixelGeometry {
                cell_width: 12.0,
                cell_height: 24.0,
            })
        );
        // Falls back to CSI 14t text area divided by cols/rows.
        assert_eq!(
            resolve_host_pixel_geometry(true, None, Some((960.0, 576.0)), ws),
            Some(HostPixelGeometry {
                cell_width: 12.0,
                cell_height: 24.0,
            })
        );
        // Falls back to TIOCGWINSZ pixel dimensions.
        assert_eq!(
            resolve_host_pixel_geometry(true, None, None, ws),
            Some(HostPixelGeometry {
                cell_width: 10.0,
                cell_height: 20.0,
            })
        );
        // Returns None if no source has non-zero pixel dimensions.
        let zero_ws = termina::WindowSize {
            cols: 80,
            rows: 24,
            pixel_width: Some(0),
            pixel_height: Some(0),
        };
        assert_eq!(resolve_host_pixel_geometry(true, None, None, zero_ws), None);
    }

    #[test]
    fn translate_host_mouse_scales_pixels_and_offsets_header() {
        // Host cells are 10x20, guest rendered cells are 14x30, header_height=1 (2 rows total).
        let geom = Some(HostPixelGeometry {
            cell_width: 10.0,
            cell_height: 20.0,
        });
        // Click at exact center of host cell (3, 5) => pty cell (3, 3):
        // px = (3.5 * 10, 5.5 * 20) = (35, 110).
        let t = translate_host_mouse(35, 110, geom, 1, 80, 24, 14, 30);
        assert_eq!(t.host_col, 3);
        assert_eq!(t.host_row, 5);
        assert_eq!(t.pty_row, 3);
        // Visual cursor aligns cleanly on cell center (3.0, 3.0).
        assert!((t.visual_pos.0 - 3.0).abs() < 1e-4);
        assert!((t.visual_pos.1 - 3.0).abs() < 1e-4);
        // Guest pixels scale cleanly: (3.5 * 14 = 49, 3.5 * 30 = 105).
        assert_eq!(t.guest_pixel_coords, Some((49, 105)));

        // Sub-cell pixel offset (top-left quarter of cell (3, 3)):
        // host px = (32, 105) => frac (3.2, 3.25) => guest px = (44, 97).
        let t_sub = translate_host_mouse(32, 105, geom, 1, 80, 24, 14, 30);
        assert_eq!(t_sub.host_col, 3);
        assert_eq!(t_sub.pty_row, 3);
        assert_eq!(t_sub.guest_pixel_coords, Some((44, 97)));

        // Standard SGR 1006 mode passes cells directly without pixel coords.
        let t_cell = translate_host_mouse(3, 5, None, 1, 80, 24, 14, 30);
        assert_eq!(t_cell.host_col, 3);
        assert_eq!(t_cell.pty_row, 3);
        assert_eq!(t_cell.visual_pos, (3.0, 3.0));
        assert_eq!(t_cell.guest_pixel_coords, None);
    }
}
