//! VHS `.tape` script parsing and serialization.

use easing_function::easings::StandardEasing;
use std::path::Path;
use std::time::Duration;

pub mod ast;
pub mod parser;

pub use ast::{
    Event, KeyAction, KeySpec, ModSet, MouseAction, MouseButton, NamedKey, Script, ScrollDirection,
    Settings, WaitScope,
};
pub use parser::{parse, parse_path};

pub const REF_SCRIPT: &str = include_str!(concat!(env!("OUT_DIR"), "/ref_script.tape"));

/// Generates the standard commented-out reference tape header block.
pub fn write_reference_header() -> String {
    let mut header = String::new();
    header.push_str("# This is a reference tape to help you write your tape files.\n");
    header.push_str("# We recommend viewing this tape using the Elixir language type for syntax highlighting.\n");
    header.push_str("#\n");
    for line in REF_SCRIPT.lines() {
        header.push_str(&format!("# {line}\n"));
    }
    header
}

fn format_mouse_cmd(name: &str, delay: Duration, easing: Option<StandardEasing>) -> String {
    let mut cmd = name.to_string();
    if delay != Duration::from_millis(50) {
        cmd.push_str(&format!("@{}ms", delay.as_millis()));
    }
    if let Some(e) = easing {
        cmd.push('@');
        cmd.push_str(ast::easing_to_name(e));
    }
    cmd
}

fn format_mods_prefix(mods: ModSet) -> String {
    let mut parts = Vec::new();
    if mods.ctrl {
        parts.push("Ctrl");
    }
    if mods.alt {
        parts.push("Alt");
    }
    if mods.shift {
        parts.push("Shift");
    }
    if mods.super_key {
        parts.push("Super");
    }
    if parts.is_empty() {
        String::new()
    } else {
        format!("{}+", parts.join("+"))
    }
}

fn format_arg_if_needed(raw: &str) -> String {
    if raw.is_empty()
        || raw.chars().any(char::is_whitespace)
        || raw.contains('#')
        || raw.contains('"')
        || raw.contains('\'')
        || raw.contains('`')
    {
        format!("\"{}\"", escape_double_quoted(raw))
    } else {
        raw.to_string()
    }
}

fn escape_double_quoted(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

fn write_type_line(out: &mut String, text: &str, delay: Duration) {
    let escaped = escape_double_quoted(text);
    if delay == Duration::from_millis(50) {
        out.push_str(&format!("Type \"{escaped}\"\n"));
    } else {
        out.push_str(&format!("Type@{}ms \"{escaped}\"\n", delay.as_millis()));
    }
}

fn format_sleep(duration: Duration) -> String {
    let ms = duration.as_millis();
    if ms >= 1000 && ms.is_multiple_of(1000) {
        format!("Sleep {}s\n", ms / 1000)
    } else if ms >= 1000 && ms.is_multiple_of(100) {
        format!("Sleep {}.{}s\n", ms / 1000, (ms % 1000) / 100)
    } else {
        format!("Sleep {ms}ms\n")
    }
}

/// Formats a list of recorded events and configurations into a complete, valid `.tape` script string.
pub fn write_tape_script(
    events: &[Event],
    out_path: &Path,
    shell: Option<&str>,
    cols: u16,
    rows: u16,
    theme: Option<&str>,
) -> String {
    let mut tape_content = write_reference_header();
    tape_content.push('\n');

    let out_str = out_path.to_string_lossy();
    tape_content.push_str(&format!("Output {}\n", format_arg_if_needed(&out_str)));
    if let Some(sh) = shell {
        tape_content.push_str(&format!("Set Shell {}\n", format_arg_if_needed(sh)));
    }
    tape_content.push_str(&format!("Set Cols {cols}\n"));
    tape_content.push_str(&format!("Set Rows {rows}\n"));
    tape_content.push_str("Set FontSize 20\n");
    if let Some(theme_name) = theme {
        tape_content.push_str(&format!(
            "Set Theme \"{}\"\n",
            escape_double_quoted(theme_name)
        ));
    }
    tape_content.push('\n');

    for event in events {
        match event {
            Event::Type { text, delay } => {
                // Split multi-line strings (e.g. from bracketed paste) so we never
                // emit raw literal newlines inside a line-oriented `Type "..."`.
                let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
                let mut segments = normalized.split('\n').peekable();
                while let Some(seg) = segments.next() {
                    if !seg.is_empty() {
                        write_type_line(&mut tape_content, seg, *delay);
                    }
                    if segments.peek().is_some() {
                        tape_content.push_str("Enter\n");
                    }
                }
            }
            Event::Sleep(duration) => {
                tape_content.push_str(&format_sleep(*duration));
            }
            Event::Key {
                key,
                action,
                count,
                delay,
            } => {
                // If an unmodified special character key would collide with `.tape`
                // syntax (`+`, `@`, `#`, quotes), emit `Type` for press events.
                if *action == KeyAction::Press
                    && !key.mods.any()
                    && let NamedKey::Char(c) = key.key
                    && (matches!(c, '+' | '@' | '#' | '"' | '\'' | '`') || c.is_whitespace())
                {
                    let repeated: String =
                        std::iter::repeat_n(c, (*count).max(1) as usize).collect();
                    write_type_line(&mut tape_content, &repeated, Duration::from_millis(50));
                    continue;
                }

                let mut spec_parts = Vec::new();
                if key.mods.ctrl {
                    spec_parts.push("Ctrl");
                }
                if key.mods.alt {
                    spec_parts.push("Alt");
                }
                if key.mods.shift {
                    spec_parts.push("Shift");
                }
                if key.mods.super_key {
                    spec_parts.push("Super");
                }

                let key_name = match key.key {
                    NamedKey::Enter => "Enter".to_string(),
                    NamedKey::Escape => "Escape".to_string(),
                    NamedKey::Tab => "Tab".to_string(),
                    NamedKey::Backspace => "Backspace".to_string(),
                    NamedKey::Delete => "Delete".to_string(),
                    NamedKey::Insert => "Insert".to_string(),
                    NamedKey::Space => "Space".to_string(),
                    NamedKey::Up => "Up".to_string(),
                    NamedKey::Down => "Down".to_string(),
                    NamedKey::Left => "Left".to_string(),
                    NamedKey::Right => "Right".to_string(),
                    NamedKey::PageUp => "PageUp".to_string(),
                    NamedKey::PageDown => "PageDown".to_string(),
                    NamedKey::Home => "Home".to_string(),
                    NamedKey::End => "End".to_string(),
                    NamedKey::F1 => "F1".to_string(),
                    NamedKey::F2 => "F2".to_string(),
                    NamedKey::F3 => "F3".to_string(),
                    NamedKey::F4 => "F4".to_string(),
                    NamedKey::F5 => "F5".to_string(),
                    NamedKey::F6 => "F6".to_string(),
                    NamedKey::F7 => "F7".to_string(),
                    NamedKey::F8 => "F8".to_string(),
                    NamedKey::F9 => "F9".to_string(),
                    NamedKey::F10 => "F10".to_string(),
                    NamedKey::F11 => "F11".to_string(),
                    NamedKey::F12 => "F12".to_string(),
                    NamedKey::Shift => "Shift".to_string(),
                    NamedKey::Control => "Ctrl".to_string(),
                    NamedKey::Alt => "Alt".to_string(),
                    NamedKey::Super => "Super".to_string(),
                    NamedKey::ScrollUp => "ScrollUp".to_string(),
                    NamedKey::ScrollDown => "ScrollDown".to_string(),
                    NamedKey::Char(c) => {
                        if c.is_ascii_alphabetic() {
                            c.to_ascii_uppercase().to_string()
                        } else {
                            c.to_string()
                        }
                    }
                };

                let mut cmd = spec_parts.join("+");
                if !cmd.is_empty() {
                    if (cmd == "Ctrl" && key_name == "Ctrl")
                        || (cmd == "Alt" && key_name == "Alt")
                        || (cmd == "Shift" && key_name == "Shift")
                        || (cmd == "Super" && key_name == "Super")
                    {
                        cmd = key_name;
                    } else {
                        cmd.push('+');
                        cmd.push_str(&key_name);
                    }
                } else {
                    cmd = key_name;
                }

                if !delay.is_zero() && *delay != Duration::from_millis(50) {
                    cmd.push_str(&format!("@{}ms", delay.as_millis()));
                }

                let needs_quote = cmd.contains('#')
                    || cmd.contains('"')
                    || cmd.contains('\'')
                    || cmd.contains('`');

                if *action == KeyAction::Release {
                    let arg = if needs_quote {
                        format!("\"{}\"", escape_double_quoted(&cmd))
                    } else {
                        cmd
                    };
                    if *count > 1 {
                        tape_content.push_str(&format!("Release {arg} {count}\n"));
                    } else {
                        tape_content.push_str(&format!("Release {arg}\n"));
                    }
                } else if needs_quote {
                    let arg = format!("\"{}\"", escape_double_quoted(&cmd));
                    if *count > 1 {
                        tape_content.push_str(&format!("Press {arg} {count}\n"));
                    } else {
                        tape_content.push_str(&format!("Press {arg}\n"));
                    }
                } else if *count > 1 {
                    tape_content.push_str(&format!("{cmd} {count}\n"));
                } else {
                    tape_content.push_str(&format!("{cmd}\n"));
                }
            }
            Event::Click { col, row, mods, .. } => {
                tape_content
                    .push_str(&format!("{}Click {col} {row}\n", format_mods_prefix(*mods),));
            }
            Event::RightClick { col, row, mods, .. } => {
                tape_content.push_str(&format!(
                    "{}RightClick {col} {row}\n",
                    format_mods_prefix(*mods),
                ));
            }
            Event::DoubleClick { col, row, mods, .. } => {
                tape_content.push_str(&format!(
                    "{}DoubleClick {col} {row}\n",
                    format_mods_prefix(*mods),
                ));
            }
            Event::MouseDrag {
                coords,
                mods,
                delay,
                easing,
            } => {
                let coords_str = coords
                    .iter()
                    .map(|(c, r)| format!("{c} {r}"))
                    .collect::<Vec<_>>()
                    .join(" ");
                tape_content.push_str(&format!(
                    "{}{} {coords_str}\n",
                    format_mods_prefix(*mods),
                    format_mouse_cmd("MouseDrag", *delay, *easing),
                ));
            }
            Event::MouseMove {
                coords,
                mods,
                delay,
                easing,
            } => {
                let coords_str = coords
                    .iter()
                    .map(|(c, r)| format!("{c} {r}"))
                    .collect::<Vec<_>>()
                    .join(" ");
                tape_content.push_str(&format!(
                    "{}{} {coords_str}\n",
                    format_mods_prefix(*mods),
                    format_mouse_cmd("MouseMove", *delay, *easing),
                ));
            }
            Event::MouseScroll {
                col,
                row,
                direction,
                mods,
                ..
            } => {
                let dir_str = match direction {
                    ScrollDirection::Up => "Up",
                    ScrollDirection::Down => "Down",
                };
                tape_content.push_str(&format!(
                    "{}MouseScroll {col} {row} {dir_str}\n",
                    format_mods_prefix(*mods),
                ));
            }
            Event::Hide => tape_content.push_str("Hide\n"),
            Event::Show => tape_content.push_str("Show\n"),
            Event::Resize { cols, rows } => {
                tape_content.push_str(&format!("Resize {cols} {rows}\n"));
            }
            Event::FocusIn => tape_content.push_str("FocusIn\n"),
            Event::FocusOut => tape_content.push_str("FocusOut\n"),
            Event::Copy(text) => {
                tape_content.push_str(&format!("Copy \"{}\"\n", escape_double_quoted(text)));
            }
            Event::Paste => tape_content.push_str("Paste\n"),
            Event::Screenshot(path) => {
                tape_content.push_str(&format!("Screenshot {}\n", format_arg_if_needed(path)));
            }
            Event::Wait {
                scope,
                timeout,
                pattern,
            } => {
                let cmd = match scope {
                    WaitScope::Line => "Wait+Line",
                    WaitScope::Screen => "Wait+Screen",
                };
                tape_content.push_str(&format!("{cmd}@{}ms /{}/\n", timeout.as_millis(), pattern));
            }
            Event::MouseInput { .. } => {}
        }
    }
    tape_content
}
