use std::{
    io::{Read, Write, stdout},
    time::Duration,
};

use crossterm::{
    cursor,
    event::{
        self, Event, KeyCode, KeyModifiers, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
        PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{self, ClearType},
};

fn main() -> std::io::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let mode = if args.len() < 2 {
        "key"
    } else {
        args[1].as_str()
    };

    match mode {
        "key" => run_key_mode(),
        "mouse" => run_mouse_mode(),
        "mouse-pixels" => run_mouse_pixels_mode(),
        "kitty-demo" => run_kitty_demo_mode(),
        "kitty-test" => run_kitty_test_mode(),
        "stress-test-program" | "stress_test_program" => run_stress_test_program(),
        "grid" => run_grid_mode(),
        "resize" => run_resize_mode(),
        _ => {
            eprintln!(
                "Usage: {} [key|mouse|mouse-pixels|kitty-demo|kitty-test|stress-test-program|grid|resize]",
                args[0]
            );
            std::process::exit(1);
        }
    }
}

fn run_key_mode() -> std::io::Result<()> {
    let mut out = stdout();
    terminal::enable_raw_mode()?;
    execute!(
        out,
        terminal::Clear(ClearType::All),
        cursor::MoveTo(0, 0),
        PushKeyboardEnhancementFlags(
            KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
                | KeyboardEnhancementFlags::REPORT_ALTERNATE_KEYS
                | KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
        )
    )?;

    const BASE_TEXT: &str = "Press any key sequence (q to quit)...";

    writeln!(out, "{}\r", BASE_TEXT)?;
    out.flush()?;

    let mut seen = 0usize;
    loop {
        if !event::poll(Duration::from_secs(5))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };

        if key.code == KeyCode::Char('q') && key.modifiers == KeyModifiers::NONE {
            break;
        }

        seen += 1;
        execute!(out, terminal::Clear(ClearType::All), cursor::MoveTo(0, 0))?;
        writeln!(out, "{}\r", BASE_TEXT)?;
        writeln!(out, "counter={seen} key={key:?}\r")?;
        out.flush()?;
    }

    execute!(out, PopKeyboardEnhancementFlags)?;
    terminal::disable_raw_mode()
}

fn run_mouse_mode() -> std::io::Result<()> {
    use crossterm::{
        QueueableCommand,
        event::MouseEventKind,
        style::{self, Color},
        terminal::{EnterAlternateScreen, LeaveAlternateScreen},
    };

    let mut out = stdout();
    terminal::enable_raw_mode()?;
    execute!(
        out,
        EnterAlternateScreen,
        event::EnableMouseCapture,
        cursor::Hide
    )?;

    let (mut cols, mut rows) = terminal::size()?;
    let mut grid = vec![Color::Reset; (cols as usize) * (rows as usize)];

    // Helper to get character at (col, row)
    let get_char = |c: u16, r: u16, c_cols: u16, c_rows: u16| -> char {
        let legend = "L: Red | R: Green | Drag: Purple | Move: L.Blue | q: Exit";
        let legend_chars: Vec<char> = legend.chars().collect();
        let legend_len = legend_chars.len() as u16;
        if r == c_rows / 2 && c_cols >= legend_len {
            let start = (c_cols - legend_len) / 2;
            if c >= start && c < start + legend_len {
                return legend_chars[(c - start) as usize];
            }
        }
        ' '
    };

    // Helper to draw the entire grid
    let draw_all = |out: &mut std::io::Stdout,
                    grid: &[Color],
                    c_cols: u16,
                    c_rows: u16|
     -> std::io::Result<()> {
        for r in 0..c_rows {
            out.queue(cursor::MoveTo(0, r))?;
            for c in 0..c_cols {
                let color = grid[(r * c_cols + c) as usize];
                out.queue(style::SetBackgroundColor(color))?;
                let ch = get_char(c, r, c_cols, c_rows);
                out.queue(style::Print(ch))?;
            }
        }
        out.queue(style::ResetColor)?;
        out.flush()?;
        Ok(())
    };

    draw_all(&mut out, &grid, cols, rows)?;

    loop {
        let event = event::read()?;
        match event {
            Event::Key(key) => {
                if key.code == KeyCode::Char('q') {
                    break;
                }
            }
            Event::Resize(new_cols, new_rows) => {
                if new_cols != cols || new_rows != rows {
                    let mut new_grid =
                        vec![Color::Reset; (new_cols as usize) * (new_rows as usize)];
                    for r in 0..(rows.min(new_rows)) {
                        for c in 0..(cols.min(new_cols)) {
                            new_grid[(r * new_cols + c) as usize] = grid[(r * cols + c) as usize];
                        }
                    }
                    grid = new_grid;
                    cols = new_cols;
                    rows = new_rows;
                    draw_all(&mut out, &grid, cols, rows)?;
                }
            }
            Event::Mouse(mouse_event) => {
                let col = mouse_event.column;
                let row = mouse_event.row;
                if col < cols && row < rows {
                    let new_color = match mouse_event.kind {
                        MouseEventKind::Down(crossterm::event::MouseButton::Left) => {
                            if mouse_event
                                .modifiers
                                .contains(crossterm::event::KeyModifiers::SHIFT)
                            {
                                Some(Color::Yellow)
                            } else {
                                Some(Color::Red)
                            }
                        }
                        MouseEventKind::Down(crossterm::event::MouseButton::Right) => {
                            if mouse_event
                                .modifiers
                                .contains(crossterm::event::KeyModifiers::CONTROL)
                            {
                                Some(Color::Blue)
                            } else {
                                Some(Color::Green)
                            }
                        }
                        MouseEventKind::Drag(_) => Some(Color::Magenta),
                        MouseEventKind::Moved => Some(Color::Rgb {
                            r: 173,
                            g: 216,
                            b: 230,
                        }),
                        _ => None,
                    };
                    if let Some(color) = new_color {
                        let idx = (row * cols + col) as usize;
                        if grid[idx] != color {
                            grid[idx] = color;
                            out.queue(cursor::MoveTo(col, row))?;
                            out.queue(style::SetBackgroundColor(color))?;
                            let ch = get_char(col, row, cols, rows);
                            out.queue(style::Print(ch))?;
                            out.queue(style::ResetColor)?;
                            out.flush()?;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    execute!(
        out,
        event::DisableMouseCapture,
        LeaveAlternateScreen,
        cursor::Show
    )?;
    terminal::disable_raw_mode()?;
    Ok(())
}

/// Enable DECSET 1003 + 1016 (SGR-Pixels) and query CSI 16t (cell pixel size),
/// echoing each received CSI response / pixel mouse sequence on its own line
/// until `'q'` is pressed.
fn run_mouse_pixels_mode() -> std::io::Result<()> {
    let mut out = stdout();
    terminal::enable_raw_mode()?;
    // Enable any-event mouse tracking (1003) + SGR-Pixels (1016) and query cell pixel size (CSI 16t).
    out.write_all(b"\x1b[?1003;1016h\x1b[16t")?;
    out.flush()?;

    let mut stdin = std::io::stdin();
    let mut buf = [0u8; 256];
    let mut acc = Vec::new();
    let mut quit = false;

    while !quit {
        let n = stdin.read(&mut buf)?;
        if n == 0 {
            break;
        }
        for &b in &buf[..n] {
            if b == b'q' {
                quit = true;
                break;
            }
            acc.push(b);
            // Flush complete CSI sequences (`...t`, `...M`, `...m`) as printable lines.
            if matches!(b, b't' | b'M' | b'm') && acc.starts_with(b"\x1b[") {
                let body = String::from_utf8_lossy(&acc[2..]);
                write!(out, "CSI:{body}\r\n")?;
                out.flush()?;
                acc.clear();
            }
        }
    }

    out.write_all(b"\x1b[?1016;1003l")?;
    out.flush()?;
    terminal::disable_raw_mode()
}

struct SimpleRng {
    state: u64,
}

impl SimpleRng {
    fn new(seed: u64) -> Self {
        let state = if seed == 0 { 0xEEA } else { seed };
        Self { state }
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.state = x;
        x
    }

    fn gen_range(&mut self, min: u32, max: u32) -> u32 {
        let range = (max - min + 1) as u64;
        min + (self.next_u64() % range) as u32
    }
}

fn run_stress_test_program() -> std::io::Result<()> {
    let (t_cols, t_rows) = terminal::size().unwrap_or((100, 30));
    let cols = if t_cols == 0 { 100 } else { t_cols as usize };
    let rows = if t_rows == 0 { 30 } else { t_rows as usize };
    let seed = 0xEEA;

    let mut rng = SimpleRng::new(seed);
    let mut out = stdout();

    let render_frame = |rng: &mut SimpleRng, out: &mut std::io::Stdout| -> std::io::Result<()> {
        let mut buffer = String::new();
        // Reset, hide cursor, home
        buffer.push_str("\x1b[0m\x1b[?25l\x1b[H");
        for r in 1..=rows {
            buffer.push_str(&format!("\x1b[{r};1H"));
            for _c in 0..cols {
                let ch = char::from_u32(rng.gen_range(0x21, 0x7E)).unwrap_or(' ');
                let fg_r = rng.gen_range(0, 255);
                let fg_g = rng.gen_range(0, 255);
                let fg_b = rng.gen_range(0, 255);
                let bg_r = rng.gen_range(0, 255);
                let bg_g = rng.gen_range(0, 255);
                let bg_b = rng.gen_range(0, 255);

                let mut sgr = String::from("\x1b[0");
                if rng.gen_range(0, 1) == 1 {
                    sgr.push_str(";1");
                }
                if rng.gen_range(0, 1) == 1 {
                    sgr.push_str(";3");
                }
                if rng.gen_range(0, 1) == 1 {
                    sgr.push_str(";4");
                }
                if rng.gen_range(0, 1) == 1 {
                    sgr.push_str(";7");
                }
                sgr.push_str(&format!(
                    ";38;2;{fg_r};{fg_g};{fg_b};48;2;{bg_r};{bg_g};{bg_b}m"
                ));

                buffer.push_str(&sgr);
                buffer.push(ch);
            }
        }
        buffer.push_str("\x1b[0m");
        out.write_all(buffer.as_bytes())?;
        out.flush()?;
        Ok(())
    };

    // Initial paint
    if let Err(e) = render_frame(&mut rng, &mut out) {
        if e.kind() == std::io::ErrorKind::BrokenPipe {
            return Ok(());
        }
        return Err(e);
    }

    use std::io::IsTerminal;
    let is_tty = std::io::stdin().is_terminal();
    if is_tty {
        terminal::enable_raw_mode()?;
    }

    let mut stdin = std::io::stdin();
    let mut buf = [0u8; 1];
    loop {
        match stdin.read(&mut buf) {
            Ok(0) => break, // EOF
            Ok(_) => {
                if buf[0] == b'q' {
                    break;
                }
                if let Err(e) = render_frame(&mut rng, &mut out) {
                    if e.kind() == std::io::ErrorKind::BrokenPipe {
                        break;
                    }
                    if is_tty {
                        let _ = terminal::disable_raw_mode();
                    }
                    return Err(e);
                }
            }
            Err(e) => {
                if e.kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
        }
    }

    if is_tty {
        terminal::disable_raw_mode()?;
    }

    // Restore cursor and clear SGR on exit so host shell isn't left in a weird state
    if let Err(e) = out.write_all(b"\x1b[0m\x1b[?25h\n") {
        if e.kind() != std::io::ErrorKind::BrokenPipe {
            return Err(e);
        }
    } else {
        let _ = out.flush();
    }

    Ok(())
}

fn run_grid_mode() -> std::io::Result<()> {
    let mut out = stdout();
    terminal::enable_raw_mode()?;
    execute!(
        out,
        terminal::Clear(terminal::ClearType::All),
        cursor::MoveTo(0, 0),
        cursor::Hide
    )?;

    let (cols, rows) = terminal::size()?;
    for r in 0..rows {
        execute!(out, cursor::MoveTo(0, r))?;
        for c in 0..cols {
            let ch = if c == 0 {
                char::from_digit((r % 10) as u32, 10).unwrap_or(' ')
            } else {
                char::from_digit((c % 10) as u32, 10).unwrap_or(' ')
            };
            out.write_all(&[ch as u8])?;
        }
    }
    out.flush()?;

    // Wait for any keypress to exit
    loop {
        if event::poll(Duration::from_millis(500))?
            && let event::Event::Key(_) = event::read()?
        {
            break;
        }
    }

    execute!(out, cursor::Show)?;
    terminal::disable_raw_mode()?;
    Ok(())
}

/// Interactive/scriptable responsive TUI showcasing mid-session `Resize`
/// (`SIGWINCH`) events. Draws a full-viewport rounded box with a live size
/// readout, width ruler, and adaptive 2-column / 1-column layout.
fn run_resize_mode() -> std::io::Result<()> {
    use crossterm::{
        QueueableCommand,
        style::{self, Attribute, Color},
        terminal::{EnterAlternateScreen, LeaveAlternateScreen},
    };

    const TEXT_LAVENDER: Color = Color::Rgb {
        r: 180,
        g: 190,
        b: 254,
    };
    const TEXT_SUBTEXT: Color = Color::Rgb {
        r: 166,
        g: 173,
        b: 200,
    };
    const TEXT_BRIGHT: Color = Color::Rgb {
        r: 205,
        g: 214,
        b: 244,
    };
    const ACCENT_GREEN: Color = Color::Rgb {
        r: 166,
        g: 227,
        b: 161,
    };
    const ACCENT_PEACH: Color = Color::Rgb {
        r: 250,
        g: 179,
        b: 135,
    };
    const ACCENT_SKY: Color = Color::Rgb {
        r: 137,
        g: 220,
        b: 235,
    };
    const ACCENT_MAUVE: Color = Color::Rgb {
        r: 203,
        g: 166,
        b: 247,
    };
    const SURFACE_DIM: Color = Color::Rgb {
        r: 88,
        g: 91,
        b: 112,
    };

    fn wrap_words(text: &str, max_width: usize) -> Vec<String> {
        if max_width == 0 {
            return Vec::new();
        }
        let mut lines = Vec::new();
        let mut cur = String::new();
        for word in text.split_whitespace() {
            if cur.is_empty() {
                if word.len() > max_width {
                    cur.push_str(&word[..max_width]);
                } else {
                    cur.push_str(word);
                }
            } else if cur.len() + 1 + word.len() <= max_width {
                cur.push(' ');
                cur.push_str(word);
            } else {
                lines.push(std::mem::take(&mut cur));
                if word.len() > max_width {
                    cur.push_str(&word[..max_width]);
                } else {
                    cur.push_str(word);
                }
            }
        }
        if !cur.is_empty() {
            lines.push(cur);
        }
        lines
    }

    fn draw_resize_ui(
        out: &mut std::io::Stdout,
        cols: u16,
        rows: u16,
        resizes: usize,
    ) -> std::io::Result<()> {
        let w = cols as usize;
        let h = rows as usize;
        out.queue(terminal::Clear(ClearType::All))?;
        if w < 10 || h < 5 {
            out.queue(cursor::MoveTo(0, 0))?;
            out.queue(style::Print(format!("{cols}x{rows}")))?;
            out.flush()?;
            return Ok(());
        }

        let inner_w = w - 2;
        let (mode_label, mode_color) = if w >= 64 && h >= 15 {
            ("WIDE", ACCENT_GREEN)
        } else if w >= 48 {
            ("MEDIUM", ACCENT_PEACH)
        } else {
            ("COMPACT", ACCENT_MAUVE)
        };

        // Top border with embedded title
        let title = format!(" evp Resize Demo · {cols}×{rows} ");
        let title_len = title.chars().count();
        let top_dash = inner_w.saturating_sub(title_len + 1);
        out.queue(cursor::MoveTo(0, 0))?;
        out.queue(style::SetForegroundColor(TEXT_LAVENDER))?;
        out.queue(style::Print("╭─"))?;
        out.queue(style::SetAttribute(Attribute::Bold))?;
        out.queue(style::SetForegroundColor(TEXT_BRIGHT))?;
        out.queue(style::Print(&title))?;
        out.queue(style::SetAttribute(Attribute::Reset))?;
        out.queue(style::SetForegroundColor(TEXT_LAVENDER))?;
        out.queue(style::Print("─".repeat(top_dash)))?;
        out.queue(style::Print("╮"))?;

        // Side borders for every interior row
        for r in 1..h - 1 {
            out.queue(cursor::MoveTo(0, r as u16))?;
            out.queue(style::SetForegroundColor(TEXT_LAVENDER))?;
            out.queue(style::Print("│"))?;
            out.queue(cursor::MoveTo((w - 1) as u16, r as u16))?;
            out.queue(style::Print("│"))?;
        }

        // Bottom border with hint
        let footer = if inner_w >= 26 {
            format!(" {cols} cols × {rows} rows · q quit ")
        } else {
            format!(" {cols}×{rows} ")
        };
        let footer_len = footer.chars().count();
        let bot_dash = inner_w.saturating_sub(footer_len + 1);
        out.queue(cursor::MoveTo(0, (h - 1) as u16))?;
        out.queue(style::SetForegroundColor(TEXT_LAVENDER))?;
        out.queue(style::Print("╰"))?;
        out.queue(style::Print("─".repeat(bot_dash)))?;
        out.queue(style::SetForegroundColor(TEXT_SUBTEXT))?;
        out.queue(style::Print(&footer))?;
        out.queue(style::SetForegroundColor(TEXT_LAVENDER))?;
        out.queue(style::Print("─╯"))?;

        // Row 1: live stats bar
        if h >= 6 {
            out.queue(cursor::MoveTo(2, 1))?;
            out.queue(style::SetAttribute(Attribute::Bold))?;
            out.queue(style::SetForegroundColor(ACCENT_SKY))?;
            out.queue(style::Print(format!("{cols}×{rows}")))?;
            out.queue(style::SetAttribute(Attribute::Reset))?;
            out.queue(style::SetForegroundColor(SURFACE_DIM))?;
            out.queue(style::Print("  │  "))?;
            out.queue(style::SetForegroundColor(TEXT_SUBTEXT))?;
            out.queue(style::Print("Layout: "))?;
            out.queue(style::SetAttribute(Attribute::Bold))?;
            out.queue(style::SetForegroundColor(mode_color))?;
            out.queue(style::Print(mode_label))?;
            out.queue(style::SetAttribute(Attribute::Reset))?;
            if inner_w >= 44 {
                out.queue(style::SetForegroundColor(SURFACE_DIM))?;
                out.queue(style::Print("  │  "))?;
                out.queue(style::SetForegroundColor(TEXT_SUBTEXT))?;
                out.queue(style::Print("SIGWINCH: "))?;
                out.queue(style::SetAttribute(Attribute::Bold))?;
                out.queue(style::SetForegroundColor(ACCENT_PEACH))?;
                out.queue(style::Print(format!("#{resizes}")))?;
                out.queue(style::SetAttribute(Attribute::Reset))?;
            }
        }

        // Row 2: horizontal divider
        if h >= 7 {
            out.queue(cursor::MoveTo(0, 2))?;
            out.queue(style::SetForegroundColor(SURFACE_DIM))?;
            out.queue(style::Print("├"))?;
            out.queue(style::Print("─".repeat(inner_w)))?;
            out.queue(style::Print("┤"))?;
        }

        // Row 3: live width ruler bar
        if h >= 8 && inner_w >= 12 {
            let content_w = inner_w - 2;
            let mut ruler = String::with_capacity(content_w);
            for c in 0..content_w {
                let col_num = c + 1;
                if col_num % 10 == 0 {
                    ruler.push('┼');
                } else if col_num % 5 == 0 {
                    ruler.push('┬');
                } else {
                    ruler.push('─');
                }
            }
            out.queue(cursor::MoveTo(2, 3))?;
            out.queue(style::SetForegroundColor(ACCENT_SKY))?;
            out.queue(style::Print(&ruler))?;
        }

        // Body content starting at row 5
        let body_top = 5usize;
        let body_bottom = h.saturating_sub(2);
        if body_top < body_bottom && inner_w >= 16 {
            let content_w = inner_w - 2;
            let blurb = "Resize <cols> <rows> updates both the PTY winsize (SIGWINCH) and the libghostty-vt grid mid-recording, letting TUIs reflow cleanly.";

            if w >= 64 && h >= 15 {
                // Wide two-column layout
                let left_w = (content_w * 58) / 100;
                let gap = 3;
                let right_x = 2 + left_w + gap;
                let right_w = content_w.saturating_sub(left_w + gap);

                out.queue(cursor::MoveTo(2, body_top as u16))?;
                out.queue(style::SetAttribute(Attribute::Bold))?;
                out.queue(style::SetForegroundColor(ACCENT_GREEN))?;
                out.queue(style::Print("Responsive Reflow"))?;
                out.queue(style::SetAttribute(Attribute::Reset))?;

                let wrapped = wrap_words(blurb, left_w);
                for (i, line) in wrapped.iter().enumerate() {
                    let y = body_top + 2 + i;
                    if y >= body_bottom {
                        break;
                    }
                    out.queue(cursor::MoveTo(2, y as u16))?;
                    out.queue(style::SetForegroundColor(TEXT_BRIGHT))?;
                    out.queue(style::Print(line))?;
                }

                // Vertical separator between columns
                for y in body_top..body_bottom {
                    out.queue(cursor::MoveTo((2 + left_w + 1) as u16, y as u16))?;
                    out.queue(style::SetForegroundColor(SURFACE_DIM))?;
                    out.queue(style::Print("│"))?;
                }

                // Right column: live metrics
                if right_w >= 16 {
                    out.queue(cursor::MoveTo(right_x as u16, body_top as u16))?;
                    out.queue(style::SetAttribute(Attribute::Bold))?;
                    out.queue(style::SetForegroundColor(ACCENT_MAUVE))?;
                    out.queue(style::Print("Viewport Metrics"))?;
                    out.queue(style::SetAttribute(Attribute::Reset))?;

                    let metrics = [
                        ("Columns", format!("{cols}")),
                        ("Rows", format!("{rows}")),
                        ("Cells", format!("{}", u32::from(cols) * u32::from(rows))),
                        ("Resizes", format!("{resizes}")),
                    ];
                    for (i, (label, val)) in metrics.iter().enumerate() {
                        let y = body_top + 2 + i;
                        if y >= body_bottom {
                            break;
                        }
                        out.queue(cursor::MoveTo(right_x as u16, y as u16))?;
                        out.queue(style::SetForegroundColor(TEXT_SUBTEXT))?;
                        out.queue(style::Print(format!("{label:<9}")))?;
                        out.queue(style::SetAttribute(Attribute::Bold))?;
                        out.queue(style::SetForegroundColor(ACCENT_SKY))?;
                        out.queue(style::Print(val))?;
                        out.queue(style::SetAttribute(Attribute::Reset))?;
                    }
                }
            } else {
                // Single-column stacked layout for medium / compact viewports
                out.queue(cursor::MoveTo(2, body_top as u16))?;
                out.queue(style::SetAttribute(Attribute::Bold))?;
                out.queue(style::SetForegroundColor(mode_color))?;
                out.queue(style::Print(format!("Single-Column ({mode_label})")))?;
                out.queue(style::SetAttribute(Attribute::Reset))?;

                let wrapped = wrap_words(blurb, content_w);
                for (i, line) in wrapped.iter().enumerate() {
                    let y = body_top + 2 + i;
                    if y >= body_bottom {
                        break;
                    }
                    out.queue(cursor::MoveTo(2, y as u16))?;
                    out.queue(style::SetForegroundColor(TEXT_BRIGHT))?;
                    out.queue(style::Print(line))?;
                }
            }
        }

        out.queue(style::ResetColor)?;
        out.flush()?;
        Ok(())
    }

    let mut out = stdout();
    terminal::enable_raw_mode()?;
    execute!(out, EnterAlternateScreen, cursor::Hide)?;

    let (mut cols, mut rows) = terminal::size()?;
    let mut resizes = 0usize;
    draw_resize_ui(&mut out, cols, rows, resizes)?;

    loop {
        match event::read()? {
            Event::Resize(new_cols, new_rows) => {
                if new_cols != cols || new_rows != rows {
                    cols = new_cols;
                    rows = new_rows;
                    resizes += 1;
                    draw_resize_ui(&mut out, cols, rows, resizes)?;
                }
            }
            Event::Key(key)
                if key.code == KeyCode::Char('q')
                    || (key.code == KeyCode::Char('c')
                        && key.modifiers.contains(KeyModifiers::CONTROL)) =>
            {
                break;
            }
            _ => {}
        }
    }

    execute!(out, LeaveAlternateScreen, cursor::Show)?;
    terminal::disable_raw_mode()?;
    Ok(())
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut i = 0;
    while i + 3 <= input.len() {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8) | (input[i + 2] as u32);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push(TABLE[(n & 63) as usize] as char);
        i += 3;
    }
    let rem = input.len() - i;
    if rem == 1 {
        let n = (input[i] as u32) << 16;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push('=');
        out.push('=');
    } else if rem == 2 {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8);
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(TABLE[((n >> 6) & 63) as usize] as char);
        out.push('=');
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn send_kitty_rgba(
    out: &mut std::io::Stdout,
    id: u32,
    width: u32,
    height: u32,
    cols: u32,
    rows: u32,
    z: i32,
    rgba: &[u8],
) -> std::io::Result<()> {
    let encoded = base64_encode(rgba);
    let bytes = encoded.as_bytes();
    const CHUNK: usize = 4096;
    let mut offset = 0;
    while offset < bytes.len() {
        let end = (offset + CHUNK).min(bytes.len());
        let more = usize::from(end < bytes.len());
        if offset == 0 {
            write!(
                out,
                "\x1b_Ga=T,f=32,s={width},v={height},i={id},c={cols},r={rows},z={z},C=1,q=2,m={more};"
            )?;
        } else {
            write!(out, "\x1b_Gm={more},q=2;")?;
        }
        out.write_all(&bytes[offset..end])?;
        out.write_all(b"\x1b\\")?;
        offset = end;
    }
    out.flush()
}

fn lerp_u8(a: u8, b: u8, t: f32) -> u8 {
    (a as f32 + (b as f32 - a as f32) * t.clamp(0.0, 1.0)).round() as u8
}

/// Interactive/scriptable visual showcase of the Kitty graphics protocol:
/// - `z=-1` (`BelowText`) translucent gradient header banner with bold text on top
/// - `z=0` (`AboveText`) alpha-blended circular aurora emblem
/// - Animated multi-frame waveform plot replacing in place cleanly
fn run_kitty_demo_mode() -> std::io::Result<()> {
    let mut out = stdout();
    terminal::enable_raw_mode()?;
    write!(out, "\x1b[2J\x1b[H\x1b[?25l")?;
    out.flush()?;

    // 1. BelowText (z=-1) translucent rounded gradient banner at row 2, col 4 (62x2 cells).
    let bw = 310u32;
    let bh = 46u32;
    let mut banner = vec![0u8; (bw * bh * 4) as usize];
    let rad = 12.0f32;
    for y in 0..bh {
        for x in 0..bw {
            let tx = x as f32 / (bw - 1) as f32;
            let ty = y as f32 / (bh - 1) as f32;
            // Rounded-rect SDF for smooth anti-aliased corners.
            let qx = (x as f32 - (bw as f32 - 1.0) * 0.5).abs() - (bw as f32 * 0.5 - rad);
            let qy = (y as f32 - (bh as f32 - 1.0) * 0.5).abs() - (bh as f32 * 0.5 - rad);
            let dist = (qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0)) - rad;
            let cov = (0.5 - dist).clamp(0.0, 1.0);
            let alpha = (cov * 225.0).round() as u8;
            let (r, g, b) = if tx < 0.5 {
                let u = tx * 2.0;
                (
                    lerp_u8(54, 114, u),
                    lerp_u8(64, 78, u),
                    lerp_u8(128, 162, u),
                )
            } else {
                let u = (tx - 0.5) * 2.0;
                (
                    lerp_u8(114, 168, u),
                    lerp_u8(78, 72, u),
                    lerp_u8(162, 134, u),
                )
            };
            let sheen = ((1.0 - ty) * 18.0) as u8;
            let off = ((y * bw + x) * 4) as usize;
            banner[off] = r.saturating_add(sheen);
            banner[off + 1] = g.saturating_add(sheen / 2);
            banner[off + 2] = b.saturating_add(sheen / 2);
            banner[off + 3] = alpha;
        }
    }
    write!(out, "\x1b[2;4H")?;
    send_kitty_rgba(&mut out, 1, bw, bh, 62, 2, -1, &banner)?;
    // Text drawn ON TOP of the BelowText (z=-1) image!
    write!(
        out,
        "\x1b[2;6H\x1b[1;38;2;255;255;255m✦ Kitty Graphics Protocol\x1b[0m   \x1b[38;2;226;218;250m(z=-1 banner behind text)"
    )?;
    write!(
        out,
        "\x1b[3;6H\x1b[38;2;218;224;248mNative RGBA32 & PNG rendering in GIF, 24-bit PNG & SVG\x1b[0m"
    )?;
    out.flush()?;
    std::thread::sleep(Duration::from_millis(450));

    // 2. AboveText (z=0) circular anti-aliased RGBA aurora emblem at row 5, col 5 (12x6 square!).
    let ow = 144u32;
    let oh = 144u32;
    let mut orb = vec![0u8; (ow * oh * 4) as usize];
    let cx = (ow as f32 - 1.0) * 0.5;
    let cy = (oh as f32 - 1.0) * 0.5;
    let r_outer = ow as f32 * 0.45;
    for y in 0..oh {
        for x in 0..ow {
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            let d = dx.hypot(dy);
            let cov = (r_outer + 0.5 - d).clamp(0.0, 1.0);
            if cov <= 0.0 {
                continue;
            }
            let nx = dx / r_outer;
            let ny = dy / r_outer;
            // Subtle 3D shading + vibrant cyan/violet/coral aurora swirl.
            let wave = ((nx * 3.2 + ny * 2.1).sin() * 0.5 + 0.5).clamp(0.0, 1.0);
            let light = (1.0 - ((nx + 0.35).hypot(ny + 0.35)) * 0.72).clamp(0.22, 1.0);
            let r = (lerp_u8(56, 245, wave) as f32 * light) as u8;
            let g = (lerp_u8(189, 130, (ny * 0.5 + 0.5).clamp(0.0, 1.0)) as f32 * light) as u8;
            let b = (lerp_u8(248, 175, wave) as f32 * light) as u8;
            // Crisp specular highlight ring near rim.
            let ring = (1.0 - ((d - (r_outer - 3.5)).abs() / 2.2)).clamp(0.0, 1.0);
            let off = ((y * ow + x) * 4) as usize;
            orb[off] = r.saturating_add((ring * 70.0) as u8);
            orb[off + 1] = g.saturating_add((ring * 70.0) as u8);
            orb[off + 2] = b.saturating_add((ring * 80.0) as u8);
            orb[off + 3] = (cov * 255.0).round() as u8;
        }
    }
    write!(out, "\x1b[5;5H")?;
    send_kitty_rgba(&mut out, 2, ow, oh, 12, 6, 0, &orb)?;
    write!(out, "\x1b[11;4H\x1b[38;2;166;173;200mAlpha RGBA Orb\x1b[0m")?;
    out.flush()?;
    std::thread::sleep(Duration::from_millis(350));

    // 3. Animated live spectral wave chart at row 5, col 21 (45x6 cells), updating in-place!
    let cw = 320u32;
    let ch = 132u32;
    let mut chart = vec![0u8; (cw * ch * 4) as usize];
    write!(
        out,
        "\x1b[11;27H\x1b[38;2;166;173;200mLive In-Place Kitty Frame Updates\x1b[0m"
    )?;
    write!(
        out,
        "\x1b[13;4H\x1b[38;2;166;227;161m✓\x1b[0m Direct RGBA & PNG (f=100)  \x1b[38;2;166;227;161m✓\x1b[0m Z-index layering  \x1b[38;2;166;227;161m✓\x1b[0m GIF, PNG & SVG"
    )?;
    out.flush()?;

    for step in 0..5u32 {
        let phase = step as f32 * 0.85;
        for y in 0..ch {
            for x in 0..cw {
                let tx = x as f32 / (cw - 1) as f32;
                let ty = y as f32 / (ch - 1) as f32;
                let off = ((y * cw + x) * 4) as usize;
                // Dark card background with subtle gridlines.
                let mut r = 24u8;
                let mut g = 24u8;
                let mut b = 37u8;
                if x % 32 == 0 || y % 26 == 0 {
                    r = 49;
                    g = 50;
                    b = 68;
                }
                // Two smooth glowing sine waves with vertical area fill.
                let y1 = 0.5 + 0.30 * (tx * 9.0 + phase).sin() * (tx * std::f32::consts::PI).sin();
                let y2 = 0.5 + 0.24 * (tx * 6.5 - phase * 1.2).cos();
                let d1 = (ty - y1).abs();
                let d2 = (ty - y2).abs();
                if ty > y1 && ty < 0.96 {
                    let fill = (1.0 - (ty - y1) * 1.4).clamp(0.0, 1.0) * 0.35;
                    r = lerp_u8(r, 137, fill);
                    g = lerp_u8(g, 180, fill);
                    b = lerp_u8(b, 250, fill);
                }
                if d1 < 0.028 {
                    let glow = (1.0 - d1 / 0.028).clamp(0.0, 1.0);
                    r = lerp_u8(r, 137, glow);
                    g = lerp_u8(g, 220, glow);
                    b = lerp_u8(b, 235, glow);
                }
                if d2 < 0.024 {
                    let glow = (1.0 - d2 / 0.024).clamp(0.0, 1.0);
                    r = lerp_u8(r, 245, glow);
                    g = lerp_u8(g, 194, glow);
                    b = lerp_u8(b, 231, glow);
                }
                // 1px border
                if x == 0 || y == 0 || x + 1 == cw || y + 1 == ch {
                    r = 88;
                    g = 91;
                    b = 112;
                }
                chart[off] = r;
                chart[off + 1] = g;
                chart[off + 2] = b;
                chart[off + 3] = 255;
            }
        }
        write!(out, "\x1b[5;21H")?;
        send_kitty_rgba(&mut out, 3, cw, ch, 45, 6, 0, &chart)?;
        std::thread::sleep(Duration::from_millis(260));
    }

    std::thread::sleep(Duration::from_millis(700));
    write!(out, "\x1b[?25h")?;
    out.flush()?;
    terminal::disable_raw_mode()
}

/// Deterministic Kitty graphics fixture used by integration tests:
/// - Places an opaque bright red AboveText (`z=0`) image at (col 2, row 1), 4x2 cells
/// - Places a bright blue BelowText (`z=-1`) image at (col 2, row 4), 6x2 cells
///   with bright white `"OVER"` text printed on top of it
/// - Pressing `'c'` deletes all Kitty images (`a=d,d=a`); `'q'` exits.
fn run_kitty_test_mode() -> std::io::Result<()> {
    let mut out = stdout();
    terminal::enable_raw_mode()?;
    write!(out, "\x1b[2J\x1b[H\x1b[?25l")?;
    out.flush()?;

    // 4x4 pure red RGBA image at col 2, row 1 (1-based: row 2, col 3), AboveText (z=0).
    let red_rgba = [250u8, 40, 20, 255].repeat(16);
    write!(out, "\x1b[2;3H")?;
    send_kitty_rgba(&mut out, 10, 4, 4, 4, 2, 0, &red_rgba)?;

    // 4x4 pure blue RGBA image at col 2, row 4 (1-based: row 5, col 3), BelowText (z=-1).
    let blue_rgba = [20u8, 120, 250, 255].repeat(16);
    write!(out, "\x1b[5;3H")?;
    send_kitty_rgba(&mut out, 11, 4, 4, 6, 2, -1, &blue_rgba)?;
    write!(out, "\x1b[5;3H\x1b[1;38;2;255;255;255mOVER\x1b[0m")?;
    out.flush()?;

    let mut stdin = std::io::stdin();
    let mut buf = [0u8; 16];
    loop {
        let n = stdin.read(&mut buf)?;
        if n == 0 {
            break;
        }
        let mut quit = false;
        for &b in &buf[..n] {
            if b == b'c' {
                write!(out, "\x1b_Ga=d,d=a,q=2;\x1b\\\x1b[2J\x1b[H")?;
                out.flush()?;
            } else if b == b'q' {
                quit = true;
                break;
            }
        }
        if quit {
            break;
        }
    }

    write!(out, "\x1b[?25h")?;
    out.flush()?;
    terminal::disable_raw_mode()
}
